//! OGC WMS 1.1.1 / 1.3.0 GetCapabilities and GetMap for published raster MBTiles.
//!
//! `/api/wmts?SERVICE=WMS` stays a WMTS capabilities probe for QGIS. Real WMS
//! lives here so that probe is not replaced.

use std::{fmt::Write as _, io::Cursor};

use axum::{
    extract::{RawQuery, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use image::{DynamicImage, RgbaImage, imageops::FilterType};

use crate::{
    error::AppResult,
    logwriter::LogEvent,
    mbtiles::{TileFormat, is_png_jpeg_format},
    middleware::serde_urlencoded_pairs,
    ogc::{CrsKind, classify_crs},
    quota::QuotaScope,
    routes::{datasets::merged_meta, enforce_quota, tiles::overzoom_raster_tile, user_agent},
    state::AppState,
    util::{ClientIp, KvParams, base_url, now_ms, xml_escape, xyz_to_tms_y},
};

const ORIGIN: f64 = 20_037_508.342_789_2;
const EARTH_RADIUS: f64 = 6_378_137.0;
const TILE: u32 = 256;
const MAX_ZOOM: u32 = 22;
const MAX_EDGE: u32 = 2048;
const MAX_PIXELS: u32 = 2048 * 2048;
const MAX_SOURCE_TILES: u32 = 36;
const MAX_LAYERS: usize = 4;
const MAX_LAT: f64 = 85.051_128_78;

struct WmsLayer {
    id: String,
    title: String,
    abstract_: String,
    bounds: [f64; 4],
    files: Vec<String>,
    zoom_min: u32,
    zoom_max: u32,
}

/// `GET /api/wms?SERVICE=WMS&REQUEST=GetCapabilities|GetMap`
pub async fn handler(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    let params = KvParams::new(serde_urlencoded_pairs(query.as_deref().unwrap_or("")));
    if let Some(service) = params.get("SERVICE")
        && !service.eq_ignore_ascii_case("WMS")
    {
        return wms_exception("InvalidParameterValue", "SERVICE must be WMS", "1.3.0");
    }
    let version = params
        .get("VERSION")
        .filter(|v| v.starts_with("1.1") || v.starts_with("1.3"))
        .unwrap_or("1.3.0");
    let request = params.get("REQUEST").unwrap_or("GetCapabilities");
    if let Err(err) = enforce_quota(&state, QuotaScope::Tile, ip) {
        return wms_exception("OperationProcessingFailed", err.message(), version);
    }
    if request.eq_ignore_ascii_case("GetCapabilities") {
        return match capabilities(&state, &headers, version).await {
            Ok(xml) => {
                let mut response = crate::routes::xml_response(xml);
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("public, max-age=300"),
                );
                response
            }
            Err(err) => wms_exception("NoApplicableCode", err.message(), version),
        };
    }
    if request.eq_ignore_ascii_case("GetMap") {
        return match get_map(&state, ip, &headers, &params, version).await {
            Ok(response) => response,
            Err(err) => wms_exception(err.0, &err.1, version),
        };
    }
    wms_exception(
        "OperationNotSupported",
        "only GetCapabilities and GetMap are supported",
        version,
    )
}

fn wms_exception(code: &str, text: &str, version: &str) -> Response {
    let body = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<ServiceExceptionReport version="{version}" xmlns="http://www.opengis.net/ogc">
  <ServiceException code="{code}">{}</ServiceException>
</ServiceExceptionReport>
"#,
        xml_escape(text)
    );
    (
        StatusCode::BAD_REQUEST,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/vnd.ogc.se_xml; charset=utf-8"),
        )],
        body,
    )
        .into_response()
}

async fn published_layers(state: &AppState) -> AppResult<Vec<WmsLayer>> {
    let ids: Vec<String> = state
        .db
        .call(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT id FROM datasets
                 WHERE wmts_enabled = 1 AND is_hidden = 0
                 ORDER BY sort_order, name_en COLLATE NOCASE",
            )?;
            let rows = stmt.query_map([], |row| row.get(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .await?;
    let mut layers = Vec::new();
    for id in ids {
        let runtime = state.catalog.get(&id).await?;
        if !runtime.exists || runtime.is_hidden || !runtime.wmts_enabled {
            continue;
        }
        let Some((zoom_min, zoom_max)) = runtime.zoom_range() else {
            continue;
        };
        let meta = merged_meta(state, &runtime.segments).await;
        if !is_png_jpeg_format(meta.format.as_deref()) {
            continue;
        }
        let dataset = state
            .db
            .call({
                let id = id.clone();
                move |conn| crate::routes::datasets::get_dataset(conn, &id)
            })
            .await?;
        let Some(dataset) = dataset else { continue };
        let title = match (dataset.name_en.is_empty(), dataset.name_zh.is_empty()) {
            (false, false) => format!("{} / {}", dataset.name_en, dataset.name_zh),
            (false, true) => dataset.name_en,
            (true, false) => dataset.name_zh,
            (true, true) => id.clone(),
        };
        layers.push(WmsLayer {
            id,
            title,
            abstract_: dataset.description,
            bounds: meta.bounds.unwrap_or([113.8, 22.1, 114.5, 22.6]),
            files: runtime
                .segments
                .iter()
                .map(|s| s.filename.clone())
                .collect(),
            zoom_min,
            zoom_max: zoom_max.min(MAX_ZOOM),
        });
    }
    Ok(layers)
}

fn wms_image_format(value: Option<&str>) -> Result<bool, (&'static str, String)> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(false);
    };
    let format = value.to_ascii_lowercase();
    if format == "image/png" || format == "png" {
        return Ok(false);
    }
    if matches!(format.as_str(), "image/jpeg" | "image/jpg" | "jpeg" | "jpg") {
        return Ok(true);
    }
    Err((
        "InvalidParameterValue",
        "FORMAT must be image/png or image/jpeg".into(),
    ))
}

async fn capabilities(state: &AppState, headers: &HeaderMap, version: &str) -> AppResult<String> {
    let layers = published_layers(state).await?;
    let base = base_url(&state.config, headers);
    let v11 = version.starts_with("1.1");
    Ok(if v11 {
        capabilities_111(
            &state.config.ogc.service_title,
            &state.config.ogc.service_abstract,
            &base,
            &layers,
        )
    } else {
        capabilities_130(
            &state.config.ogc.service_title,
            &state.config.ogc.service_abstract,
            &base,
            &layers,
        )
    })
}

fn layer_geographic(layer: &WmsLayer) -> String {
    let [minx, miny, maxx, maxy] = layer.bounds;
    format!(
        r#"      <EX_GeographicBoundingBox>
        <westBoundLongitude>{minx}</westBoundLongitude>
        <eastBoundLongitude>{maxx}</eastBoundLongitude>
        <southBoundLatitude>{miny}</southBoundLatitude>
        <northBoundLatitude>{maxy}</northBoundLatitude>
      </EX_GeographicBoundingBox>"#
    )
}

fn capabilities_130(title: &str, abstract_: &str, base: &str, layers: &[WmsLayer]) -> String {
    let base_x = xml_escape(base);
    let mut xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<WMS_Capabilities version="1.3.0" xmlns="http://www.opengis.net/wms" xmlns:xlink="http://www.w3.org/1999/xlink" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:schemaLocation="http://www.opengis.net/wms http://schemas.opengis.net/wms/1.3.0/capabilities_1_3_0.xsd">
  <Service>
    <Name>WMS</Name>
    <Title>{title}</Title>
    <Abstract>{abstract_}</Abstract>
    <OnlineResource xlink:href="{base_x}/api/wms?"/>
  </Service>
  <Capability>
    <Request>
      <GetCapabilities>
        <Format>text/xml</Format>
        <DCPType><HTTP><Get><OnlineResource xlink:href="{base_x}/api/wms?"/></Get></HTTP></DCPType>
      </GetCapabilities>
      <GetMap>
        <Format>image/png<PNG and JPEG MBTiles layers. GetMap accepts image/png and image/jpeg. Views past the stored max zoom are resampled from the parent tile
        <Format>image/jpeg</Format>
        <DCPType><HTTP><Get><OnlineResource xlink:href="{base_x}/api/wms?"/></Get></HTTP></DCPType>
      </GetMap>
    </Request>
    <Exception>
      <Format>XML</Format>
    </Exception>
    <Layer>
      <Title>{title}</Title>
      <Abstract>Published MBTiles raster layers. EPSG:3857 is metres. WMS 1.3.0 EPSG:4326 is latitude, longitude.</Abstract>
      <CRS>EPSG:3857</CRS>
      <CRS>EPSG:4326</CRS>
      <CRS>CRS:84</CRS>
      <EX_GeographicBoundingBox>
        <westBoundLongitude>-180</westBoundLongitude>
        <eastBoundLongitude>180</eastBoundLongitude>
        <southBoundLatitude>-85.05112878</southBoundLatitude>
        <northBoundLatitude>85.05112878</northBoundLatitude>
      </EX_GeographicBoundingBox>
      <BoundingBox CRS="EPSG:3857" minx="-{ORIGIN}" miny="-{ORIGIN}" maxx="{ORIGIN}" maxy="{ORIGIN}"/>
      <BoundingBox CRS="EPSG:4326" minx="-85.05112878" miny="-180" maxx="85.05112878" maxy="180"/>
      <MaxWidth>{MAX_EDGE}</MaxWidth>
      <MaxHeight>{MAX_EDGE}</MaxHeight>
"#,
        title = xml_escape(title),
        abstract_ = xml_escape(abstract_),
    );
    for layer in layers {
        let [minx, miny, maxx, maxy] = layer.bounds;
        let _ = write!(
            xml,
            r#"      <Layer queryable="0" opaque="0">
        <Name>{id}</Name>
        <Title>{title}</Title>
        <Abstract>{abstract_}</Abstract>
        <CRS>EPSG:3857</CRS>
        <CRS>EPSG:4326</CRS>
        <CRS>CRS:84</CRS>
{geo}
        <BoundingBox CRS="EPSG:4326" minx="{miny}" miny="{minx}" maxx="{maxy}" maxy="{maxx}"/>
        <BoundingBox CRS="CRS:84" minx="{minx}" miny="{miny}" maxx="{maxx}" maxy="{maxy}"/>
        <MinScaleDenominator>1</MinScaleDenominator>
      </Layer>
"#,
            id = xml_escape(&layer.id),
            title = xml_escape(&layer.title),
            abstract_ = xml_escape(&layer.abstract_),
            geo = layer_geographic(layer),
        );
    }
    xml.push_str("    </Layer>\n  </Capability>\n</WMS_Capabilities>\n");
    xml
}

fn capabilities_111(title: &str, abstract_: &str, base: &str, layers: &[WmsLayer]) -> String {
    let base_x = xml_escape(base);
    let mut xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<WMT_MS_Capabilities version="1.1.1">
  <Service>
    <Name>OGC:WMS</Name>
    <Title>{title}</Title>
    <Abstract>{abstract_}</Abstract>
    <OnlineResource xmlns:xlink="http://www.w3.org/1999/xlink" xlink:href="{base_x}/api/wms?"/>
  </Service>
  <Capability>
    <Request>
      <GetCapabilities>
        <Format>application/vnd.ogc.wms_xml</Format>
        <DCPType><HTTP><Get><OnlineResource xmlns:xlink="http://www.w3.org/1999/xlink" xlink:href="{base_x}/api/wms?"/></Get></HTTP></DCPType>
      </GetCapabilities>
      <GetMap>
        <Format>image/png</Format>
        <Format>image/jpeg</Format>
        <DCPType><HTTP><Get><OnlineResource xmlns:xlink="http://www.w3.org/1999/xlink" xlink:href="{base_x}/api/wms?"/></Get></HTTP></DCPType>
      </GetMap>
    </Request>
    <Exception><Format>application/vnd.ogc.se_xml</Format></Exception>
    <Layer>
      <Title>{title}</Title>
      <SRS>EPSG:3857</SRS>
      <SRS>EPSG:4326</SRS>
      <LatLonBoundingBox minx="-180" miny="-85.05112878" maxx="180" maxy="85.05112878"/>
"#,
        title = xml_escape(title),
        abstract_ = xml_escape(abstract_),
    );
    for layer in layers {
        let [minx, miny, maxx, maxy] = layer.bounds;
        let _ = write!(
            xml,
            r#"      <Layer queryable="0">
        <Name>{id}</Name>
        <Title>{title}</Title>
        <Abstract>{abstract_}</Abstract>
        <SRS>EPSG:3857</SRS>
        <SRS>EPSG:4326</SRS>
        <LatLonBoundingBox minx="{minx}" miny="{miny}" maxx="{maxx}" maxy="{maxy}"/>
        <BoundingBox SRS="EPSG:4326" minx="{minx}" miny="{miny}" maxx="{maxx}" maxy="{maxy}"/>
      </Layer>
"#,
            id = xml_escape(&layer.id),
            title = xml_escape(&layer.title),
            abstract_ = xml_escape(&layer.abstract_),
        );
    }
    xml.push_str("    </Layer>\n  </Capability>\n</WMT_MS_Capabilities>\n");
    xml
}

async fn get_map(
    state: &AppState,
    ip: std::net::IpAddr,
    headers: &HeaderMap,
    params: &KvParams,
    version: &str,
) -> Result<Response, (&'static str, String)> {
    let names = params
        .get("LAYERS")
        .or_else(|| params.get("LAYER"))
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .take(MAX_LAYERS + 1)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if names.is_empty() {
        return Err(("MissingParameterValue", "LAYERS is required".into()));
    }
    if names.len() > MAX_LAYERS {
        return Err((
            "InvalidParameterValue",
            format!("at most {MAX_LAYERS} layers can be drawn in one GetMap"),
        ));
    }
    let (width, height) = parse_size(params)?;
    let crs = params
        .get("CRS")
        .or_else(|| params.get("SRS"))
        .unwrap_or("EPSG:4326");
    let bbox = parse_bbox(params.get("BBOX").unwrap_or(""))?;
    let mercator = request_bbox_to_mercator(bbox, version, crs)
        .map_err(|text| ("InvalidParameterValue", text))?;
    let mercator = clip_mercator(mercator).map_err(|text| ("InvalidParameterValue", text))?;
    let jpeg = wms_image_format(params.get("FORMAT"))?;
    let transparent = params
        .get("TRANSPARENT")
        .is_some_and(|value| value.eq_ignore_ascii_case("true") || value == "1");
    let published = published_layers(state)
        .await
        .map_err(|err| ("NoApplicableCode", err.message().to_owned()))?;
    let mut selected = Vec::new();
    for name in &names {
        let Some(layer) = published.iter().find(|layer| layer.id == *name) else {
            return Err(("LayerNotDefined", format!("unknown layer {name}")));
        };
        selected.push(layer);
    }
    let zoom_min = selected
        .iter()
        .map(|layer| layer.zoom_min)
        .max()
        .unwrap_or(0);
    let zoom_max = selected
        .iter()
        .map(|layer| layer.zoom_max)
        .min()
        .unwrap_or(MAX_ZOOM)
        .min(MAX_ZOOM);
    let (zoom_min, zoom_max) = if zoom_min > zoom_max {
        (0, MAX_ZOOM)
    } else {
        (zoom_min, zoom_max)
    };
    let zoom = choose_zoom(mercator, width, height, zoom_min, zoom_max);
    let mut tiles = Vec::new();
    for layer in &selected {
        collect_tiles(state, layer, zoom, mercator, &mut tiles).await?;
    }
    let image = tokio::task::spawn_blocking(move || {
        compose(width, height, mercator, zoom, tiles, jpeg, transparent)
    })
    .await
    .map_err(|err| ("NoApplicableCode", err.to_string()))?
    .map_err(|err| ("NoApplicableCode", err))?;
    let bytes = image.len() as u64;
    state.logs.send(LogEvent::Tile {
        dataset_id: names.join(","),
        filename: "wms".to_owned(),
        ip: ip.to_string(),
        bytes,
        status: 200,
        zoom,
        user_agent: user_agent(headers),
        referer: headers
            .get(header::REFERER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
        ts: now_ms(),
    });
    let content_type = if jpeg { "image/jpeg" } else { "image/png" };
    Ok((
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=60"),
            ),
        ],
        image,
    )
        .into_response())
}

struct PlacedTile {
    data: Vec<u8>,
    col: u32,
    row: u32,
}

async fn collect_tiles(
    state: &AppState,
    layer: &WmsLayer,
    zoom: u32,
    mercator: [f64; 4],
    out: &mut Vec<PlacedTile>,
) -> Result<(), (&'static str, String)> {
    let (min_col, max_col, min_row, max_row) = tile_range(mercator, zoom);
    let span = (max_col - min_col + 1).saturating_mul(max_row - min_row + 1);
    if span > MAX_SOURCE_TILES {
        return Err((
            "InvalidParameterValue",
            "requested map covers too many source tiles".into(),
        ));
    }
    for row in min_row..=max_row {
        for col in min_col..=max_col {
            let tms_y = xyz_to_tms_y(zoom, row);
            let mut placed = None;
            for filename in &layer.files {
                let fetched = state
                    .mbtiles
                    .tile(filename, zoom, col, tms_y)
                    .await
                    .map_err(|err| ("NoApplicableCode", err.message().to_owned()))?;
                let Some((_, data)) = fetched else { continue };
                let Some(data) = data.filter(|data| !data.is_empty()) else {
                    continue;
                };
                if matches!(
                    TileFormat::detect(&data),
                    TileFormat::Png | TileFormat::Jpeg
                ) {
                    placed = Some(data);
                    break;
                }
            }
            if placed.is_none() {
                placed = overzoom_raster_tile(state, &layer.files, zoom, col, row)
                    .await
                    .map_err(|err| ("NoApplicableCode", err.message().to_owned()))?;
            }
            if let Some(data) = placed {
                out.push(PlacedTile { data, col, row });
            }
        }
    }
    Ok(())
}

fn compose(
    width: u32,
    height: u32,
    mercator: [f64; 4],
    zoom: u32,
    tiles: Vec<PlacedTile>,
    jpeg: bool,
    transparent: bool,
) -> Result<Vec<u8>, String> {
    let mut canvas = RgbaImage::new(width, height);
    let n = (1u32 << zoom) as f64;
    let world = ORIGIN * 2.0;
    let tile_world = world / n;
    let px = (mercator[2] - mercator[0]).abs() / f64::from(width);
    let py = (mercator[3] - mercator[1]).abs() / f64::from(height);
    for tile in tiles {
        let Ok(image) = image::load_from_memory(&tile.data) else {
            continue;
        };
        let left = -ORIGIN + f64::from(tile.col) * tile_world;
        let top = ORIGIN - f64::from(tile.row) * tile_world;
        let dest_x = ((left - mercator[0]) / px).round() as i64;
        let dest_y = ((mercator[3] - top) / py).round() as i64;
        let dest_w = (tile_world / px).round().clamp(1.0, 4096.0) as u32;
        let dest_h = (tile_world / py).round().clamp(1.0, 4096.0) as u32;
        let resized = image.resize_exact(dest_w, dest_h, FilterType::Triangle);
        image::imageops::overlay(&mut canvas, &resized, dest_x, dest_y);
    }
    let mut encoded = Cursor::new(Vec::new());
    if jpeg {
        flatten_white(&canvas)
            .write_to(&mut encoded, image::ImageFormat::Jpeg)
            .map_err(|err| err.to_string())?;
    } else if transparent {
        DynamicImage::ImageRgba8(canvas)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .map_err(|err| err.to_string())?;
    } else {
        DynamicImage::ImageRgba8(flatten_onto_white(&canvas))
            .write_to(&mut encoded, image::ImageFormat::Png)
            .map_err(|err| err.to_string())?;
    }
    Ok(encoded.into_inner())
}

fn flatten_white(image: &RgbaImage) -> image::RgbImage {
    let mut out = image::RgbImage::new(image.width(), image.height());
    for (x, y, pixel) in image.enumerate_pixels() {
        let alpha = f32::from(pixel[3]) / 255.0;
        let blend =
            |channel: u8| (f32::from(channel) * alpha + 255.0 * (1.0 - alpha)).round() as u8;
        out.put_pixel(
            x,
            y,
            image::Rgb([blend(pixel[0]), blend(pixel[1]), blend(pixel[2])]),
        );
    }
    out
}

fn flatten_onto_white(image: &RgbaImage) -> RgbaImage {
    DynamicImage::ImageRgb8(flatten_white(image)).to_rgba8()
}

fn parse_size(params: &KvParams) -> Result<(u32, u32), (&'static str, String)> {
    let width = parse_positive(params.get("WIDTH").unwrap_or(""), "WIDTH")?;
    let height = parse_positive(params.get("HEIGHT").unwrap_or(""), "HEIGHT")?;
    if width > MAX_EDGE || height > MAX_EDGE || width.saturating_mul(height) > MAX_PIXELS {
        return Err((
            "InvalidParameterValue",
            format!("WIDTH and HEIGHT must be 1..={MAX_EDGE}"),
        ));
    }
    Ok((width, height))
}

fn parse_positive(value: &str, name: &str) -> Result<u32, (&'static str, String)> {
    let parsed = value
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite() && *n >= 1.0);
    let Some(parsed) = parsed else {
        return Err(("MissingParameterValue", format!("{name} is required")));
    };
    let rounded = parsed.round() as u32;
    if rounded < 1 {
        return Err(("InvalidParameterValue", format!("{name} is too small")));
    }
    Ok(rounded)
}

fn parse_bbox(value: &str) -> Result<[f64; 4], (&'static str, String)> {
    let parts: Vec<f64> = value
        .split(',')
        .filter_map(|part| part.trim().parse::<f64>().ok())
        .collect();
    if parts.len() != 4 || parts.iter().any(|n| !n.is_finite()) {
        return Err((
            "MissingParameterValue",
            "BBOX must contain four numbers".into(),
        ));
    }
    Ok([parts[0], parts[1], parts[2], parts[3]])
}

/// Convert a WMS BBOX to Web Mercator metres `[minx, miny, maxx, maxy]`.
///
/// WMS 1.3.0 `EPSG:4326` is latitude, longitude. WMS 1.1.1 and `CRS:84` are longitude, latitude.
pub fn request_bbox_to_mercator(
    bbox: [f64; 4],
    version: &str,
    crs: &str,
) -> Result<[f64; 4], String> {
    match classify_crs(crs) {
        CrsKind::WebMercator => Ok(normalize_xy(bbox)),
        CrsKind::LonLat | CrsKind::LatLon => {
            let lat_first = axis_lat_first(version, crs);
            let (min_lon, min_lat, max_lon, max_lat) = if lat_first {
                (bbox[1], bbox[0], bbox[3], bbox[2])
            } else {
                (bbox[0], bbox[1], bbox[2], bbox[3])
            };
            let (min_lon, max_lon) = (min_lon.min(max_lon), min_lon.max(max_lon));
            let (min_lat, max_lat) = (min_lat.min(max_lat), min_lat.max(max_lat));
            if !(-180.0..=180.0).contains(&min_lon) || !(-180.0..=180.0).contains(&max_lon) {
                return Err("geographic longitude is outside -180..180".into());
            }
            if !(-90.0..=90.0).contains(&min_lat) || !(-90.0..=90.0).contains(&max_lat) {
                return Err("geographic latitude is outside -90..90".into());
            }
            let (x1, y1) = lonlat_to_mercator(min_lon, min_lat);
            let (x2, y2) = lonlat_to_mercator(max_lon, max_lat);
            Ok([x1.min(x2), y1.min(y2), x1.max(x2), y1.max(y2)])
        }
        CrsKind::Unsupported => Err(format!(
            "unsupported CRS {crs}; use EPSG:3857, EPSG:4326 or CRS:84"
        )),
    }
}

pub fn axis_lat_first(version: &str, crs: &str) -> bool {
    if !version.starts_with("1.3") {
        return false;
    }
    let lower = crs.trim().to_ascii_lowercase();
    if lower.contains("crs:84") || lower.contains("crs84") {
        return false;
    }
    match classify_crs(crs) {
        CrsKind::LatLon => true,
        CrsKind::LonLat => lower.contains("4326"),
        _ => false,
    }
}

fn lonlat_to_mercator(lon: f64, lat: f64) -> (f64, f64) {
    let lat = lat.clamp(-MAX_LAT, MAX_LAT);
    let x = lon.to_radians() * EARTH_RADIUS;
    let y = EARTH_RADIUS
        * (std::f64::consts::FRAC_PI_4 + lat.to_radians() / 2.0)
            .tan()
            .ln();
    (x, y)
}

fn normalize_xy(bbox: [f64; 4]) -> [f64; 4] {
    [
        bbox[0].min(bbox[2]),
        bbox[1].min(bbox[3]),
        bbox[0].max(bbox[2]),
        bbox[1].max(bbox[3]),
    ]
}

fn clip_mercator(bbox: [f64; 4]) -> Result<[f64; 4], String> {
    let minx = bbox[0].clamp(-ORIGIN, ORIGIN);
    let miny = bbox[1].clamp(-ORIGIN, ORIGIN);
    let maxx = bbox[2].clamp(-ORIGIN, ORIGIN);
    let maxy = bbox[3].clamp(-ORIGIN, ORIGIN);
    if maxx - minx < 1.0 || maxy - miny < 1.0 {
        return Err("BBOX does not intersect EPSG:3857".into());
    }
    Ok([minx, miny, maxx, maxy])
}

/// Pick a zoom whose source-tile grid covers the map without exceeding [`MAX_SOURCE_TILES`].
pub fn choose_zoom(
    mercator: [f64; 4],
    width: u32,
    height: u32,
    zoom_min: u32,
    zoom_max: u32,
) -> u32 {
    let span_x = (mercator[2] - mercator[0]).abs().max(1.0);
    let span_y = (mercator[3] - mercator[1]).abs().max(1.0);
    let target = (span_x / f64::from(width.max(1))).max(span_y / f64::from(height.max(1)));
    let resolution0 = (ORIGIN * 2.0) / f64::from(TILE);
    let mut zoom = (resolution0 / target).log2().round() as i32;
    let zoom_min = zoom_min.min(MAX_ZOOM) as i32;
    let zoom_max = zoom_max.min(MAX_ZOOM) as i32;
    zoom = zoom.clamp(zoom_min, zoom_max.max(zoom_min));
    while zoom > zoom_min {
        let (min_col, max_col, min_row, max_row) = tile_range(mercator, zoom as u32);
        let span = (max_col - min_col + 1).saturating_mul(max_row - min_row + 1);
        if span <= MAX_SOURCE_TILES {
            break;
        }
        zoom -= 1;
    }
    zoom as u32
}

fn tile_range(mercator: [f64; 4], zoom: u32) -> (u32, u32, u32, u32) {
    let n = (1u32 << zoom.min(MAX_ZOOM)) as f64;
    let world = ORIGIN * 2.0;
    let col = |x: f64| (((x + ORIGIN) / world) * n).floor().clamp(0.0, n - 1.0) as u32;
    let row = |y: f64| (((ORIGIN - y) / world) * n).floor().clamp(0.0, n - 1.0) as u32;
    let min_col = col(mercator[0]);
    let max_col = col(mercator[2]);
    let min_row = row(mercator[3]);
    let max_row = row(mercator[1]);
    (
        min_col.min(max_col),
        min_col.max(max_col),
        min_row.min(max_row),
        min_row.max(max_row),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wms_13_epsg4326_is_latitude_first() {
        let mercator =
            request_bbox_to_mercator([22.2, 114.1, 22.3, 114.2], "1.3.0", "EPSG:4326").unwrap();
        let swapped =
            request_bbox_to_mercator([114.1, 22.2, 114.2, 22.3], "1.1.1", "EPSG:4326").unwrap();
        assert!((mercator[0] - swapped[0]).abs() < 1.0);
        assert!(axis_lat_first("1.3.0", "EPSG:4326"));
        assert!(!axis_lat_first("1.1.1", "EPSG:4326"));
        assert!(!axis_lat_first("1.3.0", "CRS:84"));
    }

    #[test]
    fn get_map_accepts_only_png_and_jpeg() {
        assert!(!wms_image_format(None).unwrap());
        assert!(!wms_image_format(Some("image/png")).unwrap());
        assert!(wms_image_format(Some("image/jpeg")).unwrap());
        assert!(wms_image_format(Some("IMAGE/JPG")).unwrap());
        assert!(wms_image_format(Some("image/webp")).is_err());
    }

    #[test]
    fn world_map_uses_one_source_tile() {
        let world =
            request_bbox_to_mercator([-180.0, -85.0, 180.0, 85.0], "1.1.1", "EPSG:4326").unwrap();
        assert_eq!(choose_zoom(world, 256, 256, 0, 22), 0);
        assert_eq!(tile_range(world, 0), (0, 0, 0, 0));
    }
}
