//! OGC WFS 2.0.0 / 1.1.0 server over GeoJSON layers uploaded through the admin panel (spec §5.5).

pub mod output;
pub mod request;
pub mod schema;
pub mod spatial;

use std::{net::IpAddr, sync::Arc};

use axum::{
    Json,
    body::Bytes,
    extract::{RawQuery, State},
    http::{HeaderMap, HeaderValue, header},
    response::{IntoResponse, Response},
};
use rusqlite::{Connection, Row};
use serde::Serialize;

use self::{
    output::{Ctx, Format, Projection, Selection},
    request::{GetFeature, Operation, WfsRequest, WfsVersion, parse_kvp, parse_resource_id},
    schema::{GEOMETRY_ELEMENT, LayerSchema},
    spatial::LayerIndex,
};
use crate::{
    error::{AppError, AppResult},
    logwriter::LogEvent,
    middleware::serde_urlencoded_pairs,
    ogc::OwsError,
    quota::QuotaScope,
    routes::{enforce_quota, referer, user_agent},
    state::AppState,
    util::{ClientIp, KvParams, base_url, is_valid_geojson_filename, now_ms},
};

pub const WFS_LAYER_COLUMNS: &str = "id, type_name, title_en, title_zh, abstract, filename, original_name, \
    file_size, feature_count, geometry_type, bbox_min_lon, bbox_min_lat, bbox_max_lon, bbox_max_lat, crs, \
    color, category, is_active, request_count, last_requested, created_at, updated_at";

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WfsLayer {
    pub id: String,
    pub type_name: String,
    pub title_en: String,
    pub title_zh: String,
    #[serde(rename = "abstract")]
    pub abstract_: String,
    pub filename: String,
    pub original_name: String,
    pub file_size: i64,
    pub feature_count: i64,
    pub geometry_type: String,
    pub bbox_min_lon: String,
    pub bbox_min_lat: String,
    pub bbox_max_lon: String,
    pub bbox_max_lat: String,
    pub crs: String,
    pub color: String,
    pub category: String,
    pub is_active: bool,
    pub request_count: i64,
    pub last_requested: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
}

impl WfsLayer {
    pub fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            type_name: row.get(1)?,
            title_en: row.get(2)?,
            title_zh: row.get(3)?,
            abstract_: row.get(4)?,
            filename: row.get(5)?,
            original_name: row.get(6)?,
            file_size: row.get(7)?,
            feature_count: row.get(8)?,
            geometry_type: row.get(9)?,
            bbox_min_lon: row.get(10)?,
            bbox_min_lat: row.get(11)?,
            bbox_max_lon: row.get(12)?,
            bbox_max_lat: row.get(13)?,
            crs: row.get(14)?,
            color: row.get(15)?,
            category: row.get(16)?,
            is_active: row.get::<_, i64>(17)? != 0,
            request_count: row.get(18)?,
            last_requested: row.get(19)?,
            created_at: row.get(20)?,
            updated_at: row.get(21)?,
        })
    }

    /// `[min_lon, min_lat, max_lon, max_lat]`, falling back to Hong Kong's extent.
    pub fn bbox(&self) -> [f64; 4] {
        let parse = |value: &str, fallback: f64| {
            value
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .unwrap_or(fallback)
        };
        [
            parse(&self.bbox_min_lon, 113.8),
            parse(&self.bbox_min_lat, 22.1),
            parse(&self.bbox_max_lon, 114.5),
            parse(&self.bbox_max_lat, 22.6),
        ]
    }
}

/// Layers matching an SQL suffix such as `WHERE is_active = 1 ORDER BY type_name`.
pub fn query_layers(conn: &Connection, suffix: &str) -> AppResult<Vec<WfsLayer>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {WFS_LAYER_COLUMNS} FROM wfs_layers {suffix}"
    ))?;
    let rows = stmt.query_map([], WfsLayer::from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn active_layers(conn: &Connection) -> AppResult<Vec<WfsLayer>> {
    query_layers(
        conn,
        "WHERE is_active = 1 ORDER BY type_name COLLATE NOCASE",
    )
}

/// A layer's metadata together with its loaded feature index.
pub struct LoadedLayer {
    pub meta: WfsLayer,
    pub index: Arc<LayerIndex>,
}

fn strip_prefix(name: &str) -> &str {
    name.rsplit_once(':')
        .map_or(name, |(_, local)| local)
        .trim()
}

/// Map requested type names onto active layers (order preserved, duplicates removed).
fn select_layers(all: Vec<WfsLayer>, names: &[String]) -> Result<Vec<WfsLayer>, OwsError> {
    let mut selected: Vec<WfsLayer> = Vec::with_capacity(names.len());
    for name in names {
        let local = strip_prefix(name);
        let layer = all
            .iter()
            .find(|l| l.type_name == local)
            .or_else(|| all.iter().find(|l| l.type_name.eq_ignore_ascii_case(local)))
            .ok_or_else(|| {
                OwsError::invalid("typeNames", format!("unknown feature type {name}"))
            })?;
        if !selected.iter().any(|l| l.id == layer.id) {
            selected.push(layer.clone());
        }
    }
    Ok(selected)
}

async fn load_layer(state: &AppState, meta: WfsLayer) -> Result<LoadedLayer, OwsError> {
    if !is_valid_geojson_filename(&meta.filename) {
        return Err(OwsError::from(AppError::internal(format!(
            "WFS layer {} has an invalid filename",
            meta.id
        ))));
    }
    let path = state.config.storage.geojson_dir.join(&meta.filename);
    let index = state.spatial.get(&meta.id, path).await?;
    Ok(LoadedLayer { meta, index })
}

/// Fully rendered WFS response plus what the access log needs.
struct WfsOutput {
    body: String,
    content_type: &'static str,
    cache_control: &'static str,
    format_label: &'static str,
    layer_ids: Vec<String>,
}

impl WfsOutput {
    fn xml(body: String) -> Self {
        Self {
            body,
            content_type: "application/xml; charset=utf-8",
            cache_control: "public, max-age=60",
            format_label: "xml",
            layer_ids: Vec::new(),
        }
    }
}

pub async fn get_handler(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    let params = KvParams::new(serde_urlencoded_pairs(query.as_deref().unwrap_or("")));
    let parsed = parse_kvp(&params);
    handle(state, ip, headers, parsed).await
}

pub async fn post_handler(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> Response {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let body_text = std::str::from_utf8(&body).map(str::trim);
    let parsed = match body_text {
        Err(_) => Err(OwsError::new(
            "OperationParsingFailed",
            None,
            "request body is not valid UTF-8",
        )),
        Ok(text)
            if text.is_empty() || content_type.starts_with("application/x-www-form-urlencoded") =>
        {
            let mut params = KvParams::new(serde_urlencoded_pairs(query.as_deref().unwrap_or("")));
            params.extend(serde_urlencoded_pairs(text));
            parse_kvp(&params)
        }
        Ok(text) => request::parse_xml_request(text),
    };
    handle(state, ip, headers, parsed).await
}

/// Active layers for the web map (internal JSON API).
pub async fn layers(State(state): State<AppState>, headers: HeaderMap) -> AppResult<Response> {
    let layers = state.db.call(|conn| active_layers(conn)).await?;
    let endpoint = format!("{}/api/wfs", base_url(&state.config, &headers));
    let prefix = &state.config.ogc.namespace_prefix;
    let body: Vec<serde_json::Value> = layers
        .into_iter()
        .map(|layer| {
            let get_feature = format!(
                "{endpoint}?SERVICE=WFS&VERSION=2.0.0&REQUEST=GetFeature&TYPENAMES={prefix}:{}&OUTPUTFORMAT=application/json",
                layer.type_name
            );
            serde_json::json!({
                "id": layer.id,
                "typeName": layer.type_name,
                "qualifiedName": format!("{prefix}:{}", layer.type_name),
                "titleEn": layer.title_en,
                "titleZh": layer.title_zh,
                "abstract": layer.abstract_,
                "featureCount": layer.feature_count,
                "geometryType": layer.geometry_type,
                "bbox": layer.bbox(),
                "crs": layer.crs,
                "color": layer.color,
                "category": layer.category,
                "getFeatureUrl": get_feature,
            })
        })
        .collect();
    let mut response = Json(body).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=60"),
    );
    Ok(response)
}

async fn handle(
    state: AppState,
    ip: IpAddr,
    headers: HeaderMap,
    parsed: Result<WfsRequest, OwsError>,
) -> Response {
    let now = now_ms();
    let version = parsed
        .as_ref()
        .map_or(WfsVersion::V200, |req| req.version)
        .as_str();
    let request_type = parsed
        .as_ref()
        .map_or("Invalid", |req| req.op.name())
        .to_owned();
    let type_names = match parsed.as_ref().map(|req| &req.op) {
        Ok(Operation::GetFeature(gf)) => gf.type_names.join(","),
        Ok(Operation::DescribeFeatureType { type_names }) => type_names.join(","),
        _ => String::new(),
    };
    let result = match enforce_quota(&state, QuotaScope::Wfs, ip) {
        Err(err) => Err(OwsError::from(err)),
        Ok(()) => match parsed {
            Ok(req) => execute(&state, &headers, req).await,
            Err(err) => Err(err),
        },
    };
    let (response, status, bytes, format_label, layer_ids) = match result {
        Ok(out) => {
            let bytes = out.body.len() as u64;
            state.wfs_quota.record(ip, bytes, now);
            let mut response = out.body.into_response();
            let h = response.headers_mut();
            h.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static(out.content_type),
            );
            h.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static(out.cache_control),
            );
            h.insert(
                header::ACCESS_CONTROL_ALLOW_ORIGIN,
                HeaderValue::from_static("*"),
            );
            (response, 200, bytes, out.format_label, out.layer_ids)
        }
        Err(err) => {
            let mut response = err.response(version);
            response.headers_mut().insert(
                header::ACCESS_CONTROL_ALLOW_ORIGIN,
                HeaderValue::from_static("*"),
            );
            (response, err.status.as_u16(), 0, "", Vec::new())
        }
    };
    state.logs.send(LogEvent::Wfs {
        ip: ip.to_string(),
        request_type,
        type_names,
        output_format: format_label.to_owned(),
        status,
        bytes,
        user_agent: user_agent(&headers),
        referer: referer(&headers),
        ts: now,
        layer_ids,
    });
    response
}

async fn execute(
    state: &AppState,
    headers: &HeaderMap,
    req: WfsRequest,
) -> Result<WfsOutput, OwsError> {
    let endpoint = format!("{}/api/wfs", base_url(&state.config, headers));
    let version = req.version;
    match req.op {
        Operation::GetCapabilities => {
            let layers = state.db.call(|conn| active_layers(conn)).await?;
            let ogc = &state.config.ogc;
            let ctx = Ctx {
                prefix: &ogc.namespace_prefix,
                ns_uri: &ogc.namespace_uri,
                endpoint: &endpoint,
            };
            Ok(WfsOutput::xml(output::capabilities(
                &ctx,
                version,
                &ogc.service_title,
                &ogc.service_abstract,
                &layers,
                ogc.wfs_max_features,
            )))
        }
        Operation::ListStoredQueries => {
            let layers = state.db.call(|conn| active_layers(conn)).await?;
            let ogc = &state.config.ogc;
            let ctx = Ctx {
                prefix: &ogc.namespace_prefix,
                ns_uri: &ogc.namespace_uri,
                endpoint: &endpoint,
            };
            Ok(WfsOutput::xml(output::list_stored_queries(&ctx, &layers)))
        }
        Operation::DescribeStoredQueries => Ok(WfsOutput::xml(output::describe_stored_queries())),
        Operation::DescribeFeatureType { type_names } => {
            let all = state.db.call(|conn| active_layers(conn)).await?;
            let metas = if type_names.is_empty() {
                all
            } else {
                select_layers(all, &type_names)?
            };
            let gml = output::schema_gml_version(req.output_format.as_deref(), version);
            let loaded = load_all(state, metas).await?;
            let ogc = state.config.ogc.clone();
            let body = tokio::task::spawn_blocking(move || {
                let schemas: Vec<Arc<LayerSchema>> =
                    loaded.iter().map(|l| l.index.schema()).collect();
                let pairs: Vec<(&WfsLayer, &LayerSchema)> = loaded
                    .iter()
                    .zip(&schemas)
                    .map(|(l, s)| (&l.meta, s.as_ref()))
                    .collect();
                let ctx = Ctx {
                    prefix: &ogc.namespace_prefix,
                    ns_uri: &ogc.namespace_uri,
                    endpoint: &endpoint,
                };
                output::describe_feature_type(&ctx, gml, &pairs)
            })
            .await
            .map_err(AppError::from)?;
            Ok(WfsOutput {
                body,
                content_type: gml.content_type(),
                cache_control: "public, max-age=60",
                format_label: "xsd",
                layer_ids: Vec::new(),
            })
        }
        Operation::GetFeature(gf) => {
            let raw_format = gf.output_format.clone().or(req.output_format);
            get_feature(
                state,
                endpoint,
                version,
                req.version_explicit,
                raw_format,
                gf,
            )
            .await
        }
    }
}

async fn load_all(state: &AppState, metas: Vec<WfsLayer>) -> Result<Vec<LoadedLayer>, OwsError> {
    let mut loaded = Vec::with_capacity(metas.len());
    for meta in metas {
        loaded.push(load_layer(state, meta).await?);
    }
    Ok(loaded)
}

async fn get_feature(
    state: &AppState,
    endpoint: String,
    version: WfsVersion,
    version_explicit: bool,
    raw_format: Option<String>,
    gf: GetFeature,
) -> Result<WfsOutput, OwsError> {
    let format = output::resolve_format(raw_format.as_deref(), version, version_explicit)?;
    let srs = output::resolve_srs(gf.srs_name.as_deref())?;

    // Resource ids carry their type name (`type.N`), so typeNames may be omitted.
    let mut wanted_ids: Vec<(String, usize)> = Vec::with_capacity(gf.resource_ids.len());
    for rid in &gf.resource_ids {
        match parse_resource_id(rid) {
            Some((type_name, n)) => wanted_ids.push((strip_prefix(&type_name).to_owned(), n)),
            None if gf.by_id => {
                return Err(OwsError::new(
                    "NotFound",
                    Some("ID"),
                    format!("no feature with id {rid}"),
                ));
            }
            None => {
                return Err(OwsError::invalid(
                    "resourceId",
                    format!("invalid resource id {rid}; expected typeName.N"),
                ));
            }
        }
    }
    let mut type_names = gf.type_names.clone();
    if type_names.is_empty() {
        for (type_name, _) in &wanted_ids {
            if !type_names.contains(type_name) {
                type_names.push(type_name.clone());
            }
        }
    }
    if type_names.is_empty() {
        return Err(OwsError::missing("typeNames"));
    }

    let all = state.db.call(|conn| active_layers(conn)).await?;
    let metas = match select_layers(all, &type_names) {
        Ok(metas) => metas,
        Err(_) if gf.by_id => {
            return Err(OwsError::new(
                "NotFound",
                Some("ID"),
                format!("no feature with id {}", gf.resource_ids.join(",")),
            ));
        }
        Err(err) => return Err(err),
    };
    let loaded = load_all(state, metas).await?;
    let layer_ids: Vec<String> = loaded.iter().map(|l| l.meta.id.clone()).collect();
    let ogc = state.config.ogc.clone();
    let max_features = ogc.wfs_max_features;

    let body = tokio::task::spawn_blocking(move || -> Result<String, OwsError> {
        // Select matching features in layer order, then in file order within each layer.
        let mut selected: Vec<Selection> = Vec::new();
        for (pos, layer) in loaded.iter().enumerate() {
            if wanted_ids.is_empty() {
                selected.extend(layer.index.query(gf.bbox).into_iter().map(|f| (pos, f)));
                continue;
            }
            let mut ids: Vec<usize> = wanted_ids
                .iter()
                .filter(|(type_name, n)| {
                    type_name.eq_ignore_ascii_case(&layer.meta.type_name) && *n < layer.index.len()
                })
                .map(|&(_, n)| n)
                .collect();
            ids.sort_unstable();
            ids.dedup();
            selected.extend(ids.into_iter().map(|f| (pos, f)));
        }
        let matched = selected.len();
        if gf.by_id && matched == 0 {
            return Err(OwsError::new(
                "NotFound",
                Some("ID"),
                format!("no feature with id {}", gf.resource_ids.join(",")),
            ));
        }
        let mut limit = gf.count.unwrap_or(usize::MAX);
        if max_features > 0 {
            limit = limit.min(max_features);
        }
        let page: Vec<Selection> = if gf.hits {
            Vec::new()
        } else {
            selected
                .into_iter()
                .skip(gf.start_index)
                .take(limit)
                .collect()
        };

        let needs_schema = matches!(format, Format::Gml(_)) || gf.property_names.is_some();
        let schemas: Vec<Arc<LayerSchema>> = if needs_schema {
            loaded.iter().map(|l| l.index.schema()).collect()
        } else {
            Vec::new()
        };
        let projections = match &gf.property_names {
            None => Vec::new(),
            Some(names) => projections(&schemas, names)?,
        };
        let timestamp = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let ctx = Ctx {
            prefix: &ogc.namespace_prefix,
            ns_uri: &ogc.namespace_uri,
            endpoint: &endpoint,
        };
        Ok(match format {
            Format::GeoJson(_) if gf.by_id => {
                let (layer, feature) = page.first().copied().ok_or_else(|| {
                    OwsError::new(
                        "NotFound",
                        Some("ID"),
                        format!("no feature with id {}", gf.resource_ids.join(",")),
                    )
                })?;
                output::geojson_feature(
                    &loaded[layer],
                    feature,
                    projections.get(layer).and_then(Option::as_ref),
                )
            }
            Format::GeoJson(_) => {
                output::geojson_collection(&loaded, &page, matched, &projections, &timestamp)
            }
            Format::Gml(gml) => output::gml_collection(
                &ctx,
                gml,
                &loaded,
                &schemas,
                &page,
                matched,
                gf.hits,
                &srs,
                &projections,
                &timestamp,
                gf.by_id,
            ),
        })
    })
    .await
    .map_err(AppError::from)??;

    Ok(WfsOutput {
        body,
        content_type: format.content_type(),
        cache_control: "public, max-age=60",
        format_label: format.label(),
        layer_ids,
    })
}

/// Per-layer properties to keep. Names may be prefixed and may refer to either the GeoJSON key
/// or its XML element name; a name unknown to every requested layer is rejected.
fn projections(
    schemas: &[Arc<LayerSchema>],
    names: &[String],
) -> Result<Vec<Option<Projection>>, OwsError> {
    let mut result: Vec<Projection> = schemas.iter().map(|_| Projection::default()).collect();
    for name in names {
        let local = strip_prefix(name);
        let mut known = false;
        for (schema, projection) in schemas.iter().zip(result.iter_mut()) {
            if local == GEOMETRY_ELEMENT {
                projection.geometry = true;
                known = true;
            } else if let Some(field) = schema.resolve(local) {
                projection.keys.insert(field.key.clone());
                known = true;
            }
        }
        let all_empty = schemas.iter().all(|s| s.fields.is_empty());
        if !known && !all_empty {
            return Err(OwsError::invalid(
                "propertyName",
                format!("unknown property {name}"),
            ));
        }
    }
    Ok(result.into_iter().map(Some).collect())
}
