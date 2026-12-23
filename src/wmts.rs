use std::{collections::BTreeMap, fmt::Write as _};

use axum::{
    extract::{Path, RawQuery, State},
    http::{HeaderMap, HeaderValue, header},
    response::{IntoResponse, Response},
};

use crate::{
    error::{AppError, AppResult},
    mbtiles::{extension_for_format, is_wmts_overzoom_format, mime_for_format},
    middleware::serde_urlencoded_pairs,
    ogc::OwsError,
    routes::{datasets::merged_meta, tiles::serve_dataset_tile},
    state::AppState,
    util::{ClientIp, KvParams, base_url, parse_tile_coord, validate_tile, xml_escape},
};

pub const TILE_MATRIX_SET: &str = "GoogleMapsCompatible";
const MAX_ZOOM: u32 = 22;
const ORIGIN: f64 = 20_037_508.342_789_2;
/// Scale denominator of zoom 0 for 256px tiles at 0.28mm/pixel (OGC WMTS Annex E.4).
const SCALE_Z0: f64 = 559_082_264.028_717_8;

fn wmts_error(code: &'static str, locator: Option<&str>, text: &str) -> Response {
    OwsError::new(code, locator, text).response("1.0.0")
}

/// `GET /api/wmts?SERVICE=WMTS&REQUEST=GetCapabilities|GetTile...`
pub async fn kvp(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    let params = KvParams::new(serde_urlencoded_pairs(query.as_deref().unwrap_or("")));
    let request = params.get("REQUEST").unwrap_or("GetCapabilities");
    // QGIS sends a WMS GetCapabilities request when given a bare WMTS URL.
    if let Some(service) = params.get("SERVICE")
        && !service.eq_ignore_ascii_case("WMTS")
        && !(service.eq_ignore_ascii_case("WMS")
            && params
                .get("REQUEST")
                .is_some_and(|request| request.eq_ignore_ascii_case("GetCapabilities")))
    {
        return wmts_error(
            "InvalidParameterValue",
            Some("SERVICE"),
            "SERVICE must be WMTS",
        );
    }
    if request.eq_ignore_ascii_case("GetCapabilities") {
        return match capabilities(&state, &headers).await {
            Ok(xml) => {
                let mut response = crate::routes::xml_response(xml);
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("public, max-age=300"),
                );
                response
            }
            Err(err) => err.into_response(),
        };
    }
    if !request.eq_ignore_ascii_case("GetTile") {
        return wmts_error(
            "OperationNotSupported",
            Some("REQUEST"),
            &format!("unsupported request {request}"),
        );
    }
    let Some(layer) = params.get("LAYER") else {
        return wmts_error("MissingParameterValue", Some("LAYER"), "LAYER is required");
    };
    if let Some(set) = params.get("TILEMATRIXSET")
        && !is_supported_matrix_set(set)
    {
        return wmts_error(
            "InvalidParameterValue",
            Some("TILEMATRIXSET"),
            &format!("unknown tile matrix set {set}; use {TILE_MATRIX_SET}"),
        );
    }
    let coords = (
        params.get("TILEMATRIX").and_then(parse_matrix),
        params.get("TILEROW").and_then(parse_tile_coord),
        params.get("TILECOL").and_then(parse_tile_coord),
    );
    let (Some(z), Some(row), Some(col)) = coords else {
        return wmts_error(
            "MissingParameterValue",
            None,
            "TILEMATRIX, TILEROW and TILECOL are required",
        );
    };
    get_tile(&state, ip, &headers, layer, z, row, col).await
}

/// `GET /api/wmts/{layer}/{TileMatrix}/{TileRow}/{TileCol}[.ext]` (RESTful encoding).
pub async fn rest_tile(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    headers: HeaderMap,
    Path((layer, matrix, row, col)): Path<(String, String, String, String)>,
) -> Response {
    let (Some(z), Some(row), Some(col)) = (
        parse_matrix(&matrix),
        parse_tile_coord(&row),
        parse_rest_col(&col),
    ) else {
        return wmts_error(
            "InvalidParameterValue",
            None,
            "invalid TileMatrix/TileRow/TileCol",
        );
    };
    get_tile(&state, ip, &headers, &layer, z, row, col).await
}

fn parse_rest_col(value: &str) -> Option<u32> {
    if let Some((col, extension)) = value.rsplit_once('.') {
        if !matches!(
            extension.to_ascii_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "webp" | "pbf" | "mvt"
        ) {
            return None;
        }
        parse_tile_coord(col)
    } else {
        parse_tile_coord(value)
    }
}

async fn get_tile(
    state: &AppState,
    ip: std::net::IpAddr,
    headers: &HeaderMap,
    layer: &str,
    z: u32,
    row: u32,
    col: u32,
) -> Response {
    if z > MAX_ZOOM || !validate_tile(z, col, row) {
        return wmts_error(
            "TileOutOfRange",
            Some("TILEMATRIX"),
            "tile is outside the tile matrix",
        );
    }
    match serve_dataset_tile(state, ip, headers, layer, (z, col, row), true).await {
        Ok(response) => response,
        Err(AppError::BadRequest(msg)) => wmts_error("InvalidParameterValue", Some("LAYER"), &msg),
        Err(err) => OwsError::from(err).response("1.0.0"),
    }
}

fn is_supported_matrix_set(set: &str) -> bool {
    set.eq_ignore_ascii_case(TILE_MATRIX_SET)
        || set.eq_ignore_ascii_case("EPSG:3857")
        || set.eq_ignore_ascii_case("EPSG:900913")
        || set.eq_ignore_ascii_case("WebMercatorQuad")
}

/// Accept `12`, `EPSG:3857:12` or `GoogleMapsCompatible:12`.
pub fn parse_matrix(value: &str) -> Option<u32> {
    let last = value.rsplit(':').next()?;
    parse_tile_coord(last).filter(|z| *z <= MAX_ZOOM)
}

struct WmtsLayer {
    id: String,
    title: String,
    abstract_: String,
    format: Option<String>,
    bounds: [f64; 4],
    /// `(zoom, min_col, max_col, min_row, max_row)` from stored tiles when available.
    limits: Vec<(u32, u64, u64, u64, u64)>,
}

async fn capabilities(state: &AppState, headers: &HeaderMap) -> AppResult<String> {
    let base = base_url(&state.config, headers);
    let rows: Vec<(String, String, String, String)> = state
        .db
        .call(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT id, name_en, name_zh, description FROM datasets
                 WHERE wmts_enabled = 1 AND is_hidden = 0
                 ORDER BY sort_order, name_en COLLATE NOCASE",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .await?;
    let mut layers = Vec::new();
    for (id, name_en, name_zh, description) in rows {
        let runtime = state.catalog.get(&id).await?;
        let Some(zoom) = runtime.zoom_range() else {
            continue;
        };
        let meta = merged_meta(state, &runtime.segments).await;
        let bounds = meta.bounds.unwrap_or([113.8, 22.1, 114.5, 22.6]);
        let mut limits = matrix_limits(state, &runtime, bounds, zoom).await?;
        if is_wmts_overzoom_format(meta.format.as_deref()) {
            limits = extend_raster_overzoom(limits, MAX_ZOOM);
        }
        let title = match (name_en.is_empty(), name_zh.is_empty()) {
            (false, false) => format!("{name_en} / {name_zh}"),
            (false, true) => name_en,
            (true, false) => name_zh,
            (true, true) => id.clone(),
        };
        layers.push(WmtsLayer {
            id,
            title,
            abstract_: description,
            format: meta.format,
            bounds,
            limits,
        });
    }
    Ok(build_capabilities(state, &base, &layers))
}

fn tile_matrices() -> String {
    let mut xml = String::new();
    for z in 0..=MAX_ZOOM {
        let size = 1u64 << z;
        let scale = SCALE_Z0 / size as f64;
        let _ = writeln!(
            xml,
            "      <TileMatrix><ows:Identifier>{z}</ows:Identifier><ScaleDenominator>{scale}</ScaleDenominator><TopLeftCorner>-{ORIGIN} {ORIGIN}</TopLeftCorner><TileWidth>256</TileWidth><TileHeight>256</TileHeight><MatrixWidth>{size}</MatrixWidth><MatrixHeight>{size}</MatrixHeight></TileMatrix>"
        );
    }
    xml
}

fn build_capabilities(state: &AppState, base: &str, layers: &[WmtsLayer]) -> String {
    let ogc = &state.config.ogc;
    let base_x = xml_escape(base);
    let mut xml = String::with_capacity(16_384);
    let _ = write!(
        xml,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Capabilities xmlns="http://www.opengis.net/wmts/1.0" xmlns:ows="http://www.opengis.net/ows/1.1" xmlns:xlink="http://www.w3.org/1999/xlink" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:gml="http://www.opengis.net/gml" xsi:schemaLocation="http://www.opengis.net/wmts/1.0 http://schemas.opengis.net/wmts/1.0/wmtsGetCapabilities_response.xsd" version="1.0.0">
  <ows:ServiceIdentification>
    <ows:Title>{title}</ows:Title>
    <ows:Abstract>{abstract_}</ows:Abstract>
    <ows:ServiceType>OGC WMTS</ows:ServiceType>
    <ows:ServiceTypeVersion>1.0.0</ows:ServiceTypeVersion>
    <ows:Fees>none</ows:Fees>
    <ows:AccessConstraints>none</ows:AccessConstraints>
  </ows:ServiceIdentification>
  <ows:OperationsMetadata>
"#,
        title = xml_escape(&ogc.service_title),
        abstract_ = xml_escape(&ogc.service_abstract),
    );
    for (operation, rest) in [("GetCapabilities", false), ("GetTile", true)] {
        let _ = write!(
            xml,
            r#"    <ows:Operation name="{operation}">
      <ows:DCP><ows:HTTP>
        <ows:Get xlink:href="{base_x}/api/wmts?"><ows:Constraint name="GetEncoding"><ows:AllowedValues><ows:Value>KVP</ows:Value></ows:AllowedValues></ows:Constraint></ows:Get>
"#
        );
        if rest {
            let _ = writeln!(
                xml,
                r#"        <ows:Get xlink:href="{base_x}/api/wmts/"><ows:Constraint name="GetEncoding"><ows:AllowedValues><ows:Value>RESTful</ows:Value></ows:AllowedValues></ows:Constraint></ows:Get>"#
            );
        }
        xml.push_str("      </ows:HTTP></ows:DCP>\n    </ows:Operation>\n");
    }
    xml.push_str("  </ows:OperationsMetadata>\n  <Contents>\n");
    for layer in layers {
        let mime = mime_for_format(layer.format.as_deref());
        let ext = extension_for_format(layer.format.as_deref());
        let [minx, miny, maxx, maxy] = layer.bounds;
        let id = xml_escape(&layer.id);
        let mut limits = String::new();
        for (z, min_col, max_col, min_row, max_row) in &layer.limits {
            let _ = writeln!(
                limits,
                "          <TileMatrixLimits><TileMatrix>{z}</TileMatrix><MinTileRow>{min_row}</MinTileRow><MaxTileRow>{max_row}</MaxTileRow><MinTileCol>{min_col}</MinTileCol><MaxTileCol>{max_col}</MaxTileCol></TileMatrixLimits>"
            );
        }
        let _ = write!(
            xml,
            r#"    <Layer>
      <ows:Title>{title}</ows:Title>
      <ows:Abstract>{abstract_}</ows:Abstract>
      <ows:Identifier>{id}</ows:Identifier>
      <ows:WGS84BoundingBox>
        <ows:LowerCorner>{minx} {miny}</ows:LowerCorner>
        <ows:UpperCorner>{maxx} {maxy}</ows:UpperCorner>
      </ows:WGS84BoundingBox>
      <Style isDefault="true"><ows:Identifier>default</ows:Identifier></Style>
      <Format>{mime}</Format>
      <TileMatrixSetLink>
        <TileMatrixSet>{TILE_MATRIX_SET}</TileMatrixSet>
        <TileMatrixSetLimits>
{limits}        </TileMatrixSetLimits>
      </TileMatrixSetLink>
      <TileMatrixSetLink>
        <TileMatrixSet>EPSG:3857</TileMatrixSet>
        <TileMatrixSetLimits>
{limits}        </TileMatrixSetLimits>
      </TileMatrixSetLink>
      <ResourceURL format="{mime}" resourceType="tile" template="{base_x}/api/wmts/{id}/{{TileMatrix}}/{{TileRow}}/{{TileCol}}.{ext}"/>
    </Layer>
"#,
            title = xml_escape(&layer.title),
            abstract_ = xml_escape(&layer.abstract_),
            limits = limits,
        );
    }
    let _ = write!(
        xml,
        r#"    <TileMatrixSet>
      <ows:Identifier>{TILE_MATRIX_SET}</ows:Identifier>
      <ows:BoundingBox crs="urn:ogc:def:crs:EPSG::3857">
        <ows:LowerCorner>-{ORIGIN} -{ORIGIN}</ows:LowerCorner>
        <ows:UpperCorner>{ORIGIN} {ORIGIN}</ows:UpperCorner>
      </ows:BoundingBox>
      <ows:SupportedCRS>urn:ogc:def:crs:EPSG::3857</ows:SupportedCRS>
      <WellKnownScaleSet>urn:ogc:def:wkss:OGC:1.0:GoogleMapsCompatible</WellKnownScaleSet>
"#
    );
    let matrices = tile_matrices();
    xml.push_str(&matrices);
    let _ = write!(
        xml,
        r#"    </TileMatrixSet>
    <TileMatrixSet>
      <ows:Identifier>EPSG:3857</ows:Identifier>
      <ows:BoundingBox crs="urn:ogc:def:crs:EPSG::3857">
        <ows:LowerCorner>-{ORIGIN} -{ORIGIN}</ows:LowerCorner>
        <ows:UpperCorner>{ORIGIN} {ORIGIN}</ows:UpperCorner>
      </ows:BoundingBox>
      <ows:SupportedCRS>urn:ogc:def:crs:EPSG::3857</ows:SupportedCRS>
"#
    );
    xml.push_str(&matrices);
    let _ = write!(
        xml,
        r#"    </TileMatrixSet>
  </Contents>
  <ServiceMetadataURL xlink:href="{base_x}/api/wmts?SERVICE=WMTS&amp;REQUEST=GetCapabilities"/>
</Capabilities>
"#
    );
    xml
}

/// Prefer stored tile envelopes. Fall back to the dataset bounding box when a file has no tiles.
async fn matrix_limits(
    state: &AppState,
    runtime: &crate::catalog::DatasetRuntime,
    bounds: [f64; 4],
    zoom: (u32, u32),
) -> AppResult<Vec<(u32, u64, u64, u64, u64)>> {
    let mut stored = BTreeMap::new();
    for segment in &runtime.segments {
        let Ok(Some(extents)) = state.mbtiles.zoom_extents(&segment.filename).await else {
            continue;
        };
        for extent in extents {
            if extent.zoom > MAX_ZOOM {
                continue;
            }
            let next = (
                u64::from(extent.min_col),
                u64::from(extent.max_col),
                u64::from(extent.min_row),
                u64::from(extent.max_row),
            );
            stored
                .entry(extent.zoom)
                .and_modify(|current: &mut (u64, u64, u64, u64)| {
                    current.0 = current.0.min(next.0);
                    current.1 = current.1.max(next.1);
                    current.2 = current.2.min(next.2);
                    current.3 = current.3.max(next.3);
                })
                .or_insert(next);
        }
    }
    if stored.is_empty() {
        return Ok((zoom.0..=zoom.1.min(MAX_ZOOM))
            .map(|z| {
                let (min_col, max_col, min_row, max_row) = tile_limits(bounds, z);
                (z, min_col, max_col, min_row, max_row)
            })
            .collect());
    }
    Ok(stored
        .into_iter()
        .map(|(z, (min_col, max_col, min_row, max_row))| (z, min_col, max_col, min_row, max_row))
        .collect())
}

/// Advertise child tiles above the stored max zoom so clients can overzoom PNG/JPEG layers.
pub fn extend_raster_overzoom(
    mut limits: Vec<(u32, u64, u64, u64, u64)>,
    max_zoom: u32,
) -> Vec<(u32, u64, u64, u64, u64)> {
    let Some(&(zoom, min_col, max_col, min_row, max_row)) = limits.iter().max_by_key(|item| item.0)
    else {
        return limits;
    };
    for z in (zoom + 1)..=max_zoom.min(MAX_ZOOM) {
        let shift = z - zoom;
        if shift >= 31 {
            break;
        }
        let span = (1u64 << z).saturating_sub(1);
        limits.push((
            z,
            (min_col << shift).min(span),
            ((max_col + 1) << shift).saturating_sub(1).min(span),
            (min_row << shift).min(span),
            ((max_row + 1) << shift).saturating_sub(1).min(span),
        ));
    }
    limits
}

/// Column/row range covering `bounds` (lon/lat) at zoom `z`: (min_col, max_col, min_row, max_row).
pub fn tile_limits(bounds: [f64; 4], z: u32) -> (u64, u64, u64, u64) {
    let n = 1u64 << z;
    let max_index = (n - 1) as f64;
    let col = |lon: f64| {
        (((lon + 180.0) / 360.0) * n as f64)
            .floor()
            .clamp(0.0, max_index) as u64
    };
    let row = |lat: f64| {
        let lat = lat.clamp(-85.051_128_78, 85.051_128_78).to_radians();
        let y = (1.0 - (lat.tan() + 1.0 / lat.cos()).ln() / std::f64::consts::PI) / 2.0;
        (y * n as f64).floor().clamp(0.0, max_index) as u64
    };
    let [minx, miny, maxx, maxy] = bounds;
    (col(minx), col(maxx), row(maxy), row(miny))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tile_matrix_identifiers() {
        assert_eq!(parse_matrix("12"), Some(12));
        assert_eq!(parse_matrix("EPSG:3857:7"), Some(7));
        assert_eq!(parse_matrix("23"), None);
    }

    #[test]
    fn parses_rest_tile_columns_with_advertised_formats() {
        for extension in ["png", "jpg", "jpeg", "webp", "pbf", "mvt"] {
            assert_eq!(parse_rest_col(&format!("835.{extension}")), Some(835));
        }
        assert_eq!(parse_rest_col("835.WEBP"), Some(835));
        assert_eq!(parse_rest_col("835.gif"), None);
    }

    #[test]
    fn wmts_overzoom_includes_webp_but_not_vector() {
        assert!(is_wmts_overzoom_format(Some("webp")));
        assert!(is_wmts_overzoom_format(Some("image/webp")));
        assert!(is_wmts_overzoom_format(Some("png")));
        assert!(!is_wmts_overzoom_format(Some("pbf")));
    }

    #[test]
    fn overzoom_limits_scale_the_native_envelope() {
        let limits = extend_raster_overzoom(vec![(10, 835, 837, 445, 447)], 12);
        assert_eq!(limits[1], (11, 1670, 1675, 890, 895));
        assert_eq!(limits[2], (12, 3340, 3351, 1780, 1791));
    }

    #[test]
    fn hong_kong_tile_limits() {
        let hk = [113.8, 22.1, 114.5, 22.6];
        assert_eq!(tile_limits(hk, 0), (0, 0, 0, 0));
        // z10 XYZ tiles covering Hong Kong: x 835..=837, y 445..=447.
        let (min_col, max_col, min_row, max_row) = tile_limits(hk, 10);
        assert_eq!((min_col, max_col), (835, 837));
        assert_eq!((min_row, max_row), (445, 447));
    }
}
