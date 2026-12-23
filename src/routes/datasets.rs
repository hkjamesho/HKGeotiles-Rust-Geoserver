use std::collections::{HashMap, HashSet};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, header},
    response::{IntoResponse, Response},
};
use rusqlite::{Connection, Row};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::{
    catalog::{self, Segment},
    db,
    error::{AppError, AppResult},
    mbtiles::TileMeta,
    quota::QuotaScope,
    routes::{
        JsonBody, enforce_quota,
        patch::{Field, FieldKind, field},
    },
    state::{AppState, SETTING_CSDI_DEPT_VISIBILITY},
    util::{ClientIp, base_url, is_valid_geojson_filename, is_valid_id, now_ms},
};

pub const DATASET_COLUMNS: &str = "id, category_id, name_zh, name_en, category, description, resolution, \
    zoom_min, zoom_max, updated, format, size_gb, tile_count, crs, license, status, tile_url, source_type, \
    mbtiles_filename, data_gov_url, geojson_url, sheet_count, tags, map_year, sort_order, is_featured, \
    featured_order, is_hidden, cover_image, view_count, like_count, wmts_enabled, created_at, updated_at";

/// Admin-editable dataset fields (JSON camelCase → column).
pub const DATASET_FIELDS: &[Field] = &[
    field("categoryId", "category_id", FieldKind::Text),
    field("nameZh", "name_zh", FieldKind::Text),
    field("nameEn", "name_en", FieldKind::Text),
    field("category", "category", FieldKind::Text),
    field("description", "description", FieldKind::Text),
    field("resolution", "resolution", FieldKind::Text),
    field("zoomMin", "zoom_min", FieldKind::Int),
    field("zoomMax", "zoom_max", FieldKind::Int),
    field("updated", "updated", FieldKind::Text),
    field("format", "format", FieldKind::Text),
    field("sizeGb", "size_gb", FieldKind::Text),
    field("tileCount", "tile_count", FieldKind::Text),
    field("crs", "crs", FieldKind::Text),
    field("license", "license", FieldKind::Text),
    field("status", "status", FieldKind::Text),
    field("tileUrl", "tile_url", FieldKind::Text),
    field("sourceType", "source_type", FieldKind::Text),
    field("mbtilesFilename", "mbtiles_filename", FieldKind::OptText),
    field("dataGovUrl", "data_gov_url", FieldKind::Text),
    field("geojsonUrl", "geojson_url", FieldKind::Text),
    field("sheetCount", "sheet_count", FieldKind::Text),
    field("tags", "tags", FieldKind::JsonArray),
    field("mapYear", "map_year", FieldKind::OptInt),
    field("sortOrder", "sort_order", FieldKind::Int),
    field("isFeatured", "is_featured", FieldKind::Bool),
    field("featuredOrder", "featured_order", FieldKind::Int),
    field("isHidden", "is_hidden", FieldKind::Bool),
    field("coverImage", "cover_image", FieldKind::OptText),
    field("wmtsEnabled", "wmts_enabled", FieldKind::Bool),
];

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Dataset {
    pub id: String,
    pub category_id: String,
    pub name_zh: String,
    pub name_en: String,
    pub category: String,
    pub description: String,
    pub resolution: String,
    pub zoom_min: i64,
    pub zoom_max: i64,
    pub updated: String,
    pub format: String,
    pub size_gb: String,
    pub tile_count: String,
    pub crs: String,
    pub license: String,
    pub status: String,
    pub tile_url: String,
    pub source_type: String,
    pub mbtiles_filename: Option<String>,
    pub data_gov_url: String,
    pub geojson_url: String,
    pub sheet_count: String,
    pub tags: Value,
    pub map_year: Option<i64>,
    pub sort_order: i64,
    pub is_featured: bool,
    pub featured_order: i64,
    pub is_hidden: bool,
    pub cover_image: Option<String>,
    pub view_count: i64,
    pub like_count: i64,
    pub wmts_enabled: bool,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
}

impl Dataset {
    pub fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        let tags: String = row.get(22)?;
        Ok(Self {
            id: row.get(0)?,
            category_id: row.get(1)?,
            name_zh: row.get(2)?,
            name_en: row.get(3)?,
            category: row.get(4)?,
            description: row.get(5)?,
            resolution: row.get(6)?,
            zoom_min: row.get(7)?,
            zoom_max: row.get(8)?,
            updated: row.get(9)?,
            format: row.get(10)?,
            size_gb: row.get(11)?,
            tile_count: row.get(12)?,
            crs: row.get(13)?,
            license: row.get(14)?,
            status: row.get(15)?,
            tile_url: row.get(16)?,
            source_type: row.get(17)?,
            mbtiles_filename: row.get(18)?,
            data_gov_url: row.get(19)?,
            geojson_url: row.get(20)?,
            sheet_count: row.get(21)?,
            tags: serde_json::from_str(&tags).unwrap_or_else(|_| json!([])),
            map_year: row.get(23)?,
            sort_order: row.get(24)?,
            is_featured: row.get(25)?,
            featured_order: row.get(26)?,
            is_hidden: row.get(27)?,
            cover_image: row.get(28)?,
            view_count: row.get(29)?,
            like_count: row.get(30)?,
            wmts_enabled: row.get(31)?,
            created_at: row.get(32)?,
            updated_at: row.get(33)?,
        })
    }
}

pub fn query_datasets(conn: &Connection, filter: &str) -> AppResult<Vec<Dataset>> {
    let sql = format!("SELECT {DATASET_COLUMNS} FROM datasets {filter}");
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map([], Dataset::from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn get_dataset(conn: &Connection, id: &str) -> AppResult<Option<Dataset>> {
    use rusqlite::OptionalExtension;
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {DATASET_COLUMNS} FROM datasets WHERE id = ?1"
    ))?;
    Ok(stmt.query_row([id], Dataset::from_row).optional()?)
}

fn redact_unpublished_storage(mut dataset: Dataset) -> Dataset {
    if dataset.wmts_enabled {
        return dataset;
    }
    dataset.mbtiles_filename = None;
    if dataset.tile_url.contains("/api/tiles/") {
        dataset.tile_url.clear();
    }
    dataset
}

pub async fn list(State(state): State<AppState>) -> AppResult<Json<Vec<Dataset>>> {
    let datasets = state
        .db
        .call(|conn| {
            query_datasets(
                conn,
                "WHERE is_hidden = 0 ORDER BY sort_order, name_en COLLATE NOCASE",
            )
        })
        .await?
        .into_iter()
        .map(redact_unpublished_storage)
        .collect();
    Ok(Json(datasets))
}

const PUBLISHED_MBTILES_SQL: &str = "SELECT m.mbtiles_filename FROM dataset_mbtiles m
     JOIN datasets d ON d.id = m.dataset_id
     WHERE d.wmts_enabled = 1 AND d.is_hidden = 0
     UNION
     SELECT mbtiles_filename FROM datasets
     WHERE wmts_enabled = 1 AND is_hidden = 0
       AND mbtiles_filename IS NOT NULL AND mbtiles_filename != ''";

pub fn published_mbtiles_names(conn: &Connection) -> AppResult<HashSet<String>> {
    let mut stmt = conn.prepare_cached(PUBLISHED_MBTILES_SQL)?;
    let rows = stmt.query_map([], |row| row.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub async fn is_published_mbtiles_file(state: &AppState, filename: &str) -> AppResult<bool> {
    let filename = filename.to_owned();
    state
        .db
        .call(move |conn| {
            use rusqlite::OptionalExtension;
            let found: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM dataset_mbtiles m
                     JOIN datasets d ON d.id = m.dataset_id
                     WHERE m.mbtiles_filename = ?1 AND d.wmts_enabled = 1 AND d.is_hidden = 0
                     UNION
                     SELECT 1 FROM datasets
                     WHERE mbtiles_filename = ?1 AND wmts_enabled = 1 AND is_hidden = 0
                     LIMIT 1",
                    [&filename],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(found.is_some())
        })
        .await
}

pub async fn featured(State(state): State<AppState>) -> AppResult<Json<Vec<Dataset>>> {
    let datasets = state
        .db
        .call(|conn| {
            query_datasets(
                conn,
                "WHERE is_hidden = 0 AND is_featured = 1 ORDER BY featured_order, sort_order",
            )
        })
        .await?
        .into_iter()
        .map(redact_unpublished_storage)
        .collect();
    Ok(Json(datasets))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AvailableDataset {
    #[serde(flatten)]
    dataset: Dataset,
    segments: Vec<Segment>,
    tile_json_url: String,
    xyz_url: String,
    xyz_url_png: String,
    wmts_capabilities_url: String,
    wms_capabilities_url: String,
    wmts_rest_template: String,
}

/// MBTiles-backed datasets with their zoom segments and ready-to-use URLs.
pub async fn available(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> AppResult<Json<Vec<Value>>> {
    let base = base_url(&state.config, &headers);
    let rows = state
        .db
        .call(|conn| {
            let datasets = query_datasets(
                conn,
                "WHERE is_hidden = 0 AND wmts_enabled = 1 AND (source_type = 'mbtiles'
                   OR EXISTS (SELECT 1 FROM dataset_mbtiles m WHERE m.dataset_id = datasets.id))
                 ORDER BY sort_order, name_en COLLATE NOCASE",
            )?;
            let mut out = Vec::with_capacity(datasets.len());
            for dataset in datasets {
                let segments = catalog::load_segments(conn, &dataset.id)?;
                out.push((dataset, segments));
            }
            Ok(out)
        })
        .await?;
    let list = rows
        .into_iter()
        .map(|(dataset, segments)| {
            let id = dataset.id.clone();
            serde_json::to_value(AvailableDataset {
                tile_json_url: format!("{base}/api/mbtiles/tilejson/{id}"),
                xyz_url: format!("{base}/api/tiles/dataset/{id}/{{z}}/{{x}}/{{y}}"),
                xyz_url_png: format!("{base}/api/tiles/dataset/{id}/{{z}}/{{x}}/{{y}}.png"),
                wmts_capabilities_url: format!(
                    "{base}/api/wmts?SERVICE=WMTS&REQUEST=GetCapabilities"
                ),
                wms_capabilities_url: format!("{base}/api/wms?SERVICE=WMS&REQUEST=GetCapabilities"),
                wmts_rest_template: format!(
                    "{base}/api/wmts/{id}/{{TileMatrix}}/{{TileRow}}/{{TileCol}}.png"
                ),
                dataset,
                segments,
            })
            .unwrap_or(Value::Null)
        })
        .collect();
    Ok(Json(list))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngagementBody {
    id: Option<String>,
    dataset_id: Option<String>,
}

pub async fn view(
    state: State<AppState>,
    ip: ClientIp,
    body: JsonBody<EngagementBody>,
) -> AppResult<Json<Value>> {
    engagement(state, ip, body, "view", "view_count", 10 * 60 * 1000).await
}

pub async fn like(
    state: State<AppState>,
    ip: ClientIp,
    body: JsonBody<EngagementBody>,
) -> AppResult<Json<Value>> {
    engagement(state, ip, body, "like", "like_count", 24 * 3600 * 1000).await
}

/// Increment a counter at most once per IP per window so refreshes and scripts cannot inflate it.
async fn engagement(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    JsonBody(body): JsonBody<EngagementBody>,
    kind: &'static str,
    column: &'static str,
    window_ms: u64,
) -> AppResult<Json<Value>> {
    let id = body
        .id
        .or(body.dataset_id)
        .filter(|id| is_valid_id(id))
        .ok_or_else(|| AppError::bad_request("id is required"))?;
    let key = format!("{kind}:{ip}:{id}");
    let now = now_ms();
    let counted = match state.engagement.get(&key).map(|e| *e) {
        Some(expires) if expires > now => false,
        _ => {
            state.engagement.insert(key, now + window_ms);
            true
        }
    };
    let id_owned = id.clone();
    let count: Option<i64> = state
        .db
        .call(move |conn| {
            use rusqlite::OptionalExtension;
            if counted {
                conn.execute(
                    &format!("UPDATE datasets SET {column} = {column} + 1 WHERE id = ?1"),
                    [&id_owned],
                )?;
            }
            Ok(conn
                .query_row(
                    &format!("SELECT {column} FROM datasets WHERE id = ?1"),
                    [&id_owned],
                    |row| row.get(0),
                )
                .optional()?)
        })
        .await?;
    let count = count.ok_or_else(|| AppError::not_found("dataset not found"))?;
    Ok(Json(
        json!({ "ok": true, "id": id, "counted": counted, "count": count }),
    ))
}

/// `.mbtiles` files present in the storage directory.
pub async fn mbtiles_index(State(state): State<AppState>) -> AppResult<Json<Value>> {
    let published = state.db.call(|conn| published_mbtiles_names(conn)).await?;
    let dir = state.config.storage.mbtiles_dir.clone();
    let mut files = tokio::task::spawn_blocking(move || list_mbtiles_files(&dir)).await??;
    files.retain(|file| published.contains(&file.filename));
    Ok(Json(json!({ "files": files })))
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskFile {
    pub filename: String,
    pub size_bytes: u64,
    pub modified: Option<String>,
}

pub fn list_mbtiles_files(dir: &std::path::Path) -> AppResult<Vec<DiskFile>> {
    let mut files = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(files),
        Err(err) => return Err(err.into()),
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !crate::util::is_valid_mbtiles_filename(&name) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let modified = meta
            .modified()
            .ok()
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| crate::util::sql_ts(d.as_millis() as u64));
        files.push(DiskFile {
            filename: name,
            size_bytes: meta.len(),
            modified,
        });
    }
    files.sort_by(|a, b| a.filename.cmp(&b.filename));
    Ok(files)
}

/// TileJSON 2.2.0 for a dataset, merging metadata across its segments.
pub async fn tilejson(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(dataset_id): Path<String>,
) -> AppResult<Response> {
    if !is_valid_id(&dataset_id) {
        return Err(AppError::bad_request("invalid dataset id"));
    }
    let id = dataset_id.clone();
    let dataset = state
        .db
        .call(move |conn| get_dataset(conn, &id))
        .await?
        .ok_or_else(|| AppError::not_found("dataset not found"))?;
    let runtime = state.catalog.get(&dataset_id).await?;
    if !runtime.exists || runtime.is_hidden || !runtime.wmts_enabled || runtime.segments.is_empty()
    {
        return Err(AppError::not_found(
            "dataset has no published MBTiles segments",
        ));
    }
    let meta = merged_meta(&state, &runtime.segments).await;
    let (min_zoom, native_max) = runtime.zoom_range().unwrap_or((0, 22));
    let max_zoom = if crate::mbtiles::is_png_jpeg_format(meta.format.as_deref()) {
        native_max.max(22)
    } else {
        native_max
    };
    let base = base_url(&state.config, &headers);
    let bounds = meta.bounds.unwrap_or([113.8, 22.1, 114.5, 22.6]);
    let center = meta.center.unwrap_or([
        (bounds[0] + bounds[2]) / 2.0,
        (bounds[1] + bounds[3]) / 2.0,
        f64::from(min_zoom.max(10).min(native_max)),
    ]);
    let mut doc = json!({
        "tilejson": "2.2.0",
        "name": if dataset.name_en.is_empty() { &dataset.id } else { &dataset.name_en },
        "description": dataset.description,
        "version": "1.0.0",
        "attribution": meta.attribution.clone().unwrap_or_else(|| dataset.license.clone()),
        "scheme": "xyz",
        "tiles": [format!("{base}/api/tiles/dataset/{}/{{z}}/{{x}}/{{y}}", dataset.id)],
        "minzoom": min_zoom,
        "maxzoom": max_zoom,
        "bounds": bounds,
        "center": center,
        "format": meta.format.clone().unwrap_or_else(|| "png".to_owned()),
    });
    if let Some(layers) = meta.vector_layers {
        doc["vector_layers"] = layers;
    }
    let mut response = Json(doc).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=300"),
    );
    Ok(response)
}

/// Combine metadata from all segment files: union of bounds, first non-empty value otherwise.
pub async fn merged_meta(state: &AppState, segments: &[Segment]) -> TileMeta {
    let mut merged = TileMeta::default();
    for segment in segments {
        let Ok(Some(source)) = state.mbtiles.get(&segment.filename).await else {
            continue;
        };
        let meta = &source.meta;
        merged.bounds = match (merged.bounds, meta.bounds) {
            (Some(a), Some(b)) => Some([
                a[0].min(b[0]),
                a[1].min(b[1]),
                a[2].max(b[2]),
                a[3].max(b[3]),
            ]),
            (a, b) => a.or(b),
        };
        merged.format = merged.format.or_else(|| meta.format.clone());
        merged.attribution = merged.attribution.or_else(|| meta.attribution.clone());
        merged.center = merged.center.or(meta.center);
        merged.vector_layers = merged.vector_layers.or_else(|| meta.vector_layers.clone());
    }
    merged
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CsdiLayer {
    pub id: String,
    pub source_id: Option<String>,
    pub dept: String,
    pub title_en: String,
    pub title_zh: String,
    pub description: String,
    pub service_url: String,
    pub service_type: String,
    pub category: String,
    pub type_name: String,
    pub feature_count: Option<i64>,
    pub count_checked_at: Option<String>,
    pub is_active: bool,
    pub sort_order: i64,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
}

pub const CSDI_COLUMNS: &str = "id, source_id, dept, title_en, title_zh, description, service_url, \
    service_type, category, type_name, feature_count, count_checked_at, is_active, sort_order, created_at, updated_at";

impl CsdiLayer {
    pub fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            source_id: row.get(1)?,
            dept: row.get(2)?,
            title_en: row.get(3)?,
            title_zh: row.get(4)?,
            description: row.get(5)?,
            service_url: row.get(6)?,
            service_type: row.get(7)?,
            category: row.get(8)?,
            type_name: row.get(9)?,
            feature_count: row.get(10)?,
            count_checked_at: row.get(11)?,
            is_active: row.get(12)?,
            sort_order: row.get(13)?,
            created_at: row.get(14)?,
            updated_at: row.get(15)?,
        })
    }
}

pub fn dept_visibility(conn: &Connection) -> AppResult<HashMap<String, bool>> {
    Ok(db::get_setting(conn, SETTING_CSDI_DEPT_VISIBILITY)?
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default())
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CsdiListQuery {
    sort: Option<String>,
    department: Option<String>,
    category: Option<String>,
}

/// Active CSDI layers whose department is visible.
pub async fn csdi_layers(
    State(state): State<AppState>,
    Query(query): Query<CsdiListQuery>,
) -> AppResult<Json<Vec<CsdiLayer>>> {
    let sort = query.sort.as_deref().unwrap_or("department");
    if !matches!(sort, "department" | "category" | "name" | "order") {
        return Err(AppError::bad_request(
            "sort must be department, category, name, or order",
        ));
    }
    let mut layers = state
        .db
        .call(|conn| {
            let visibility = dept_visibility(conn)?;
            let mut stmt = conn.prepare_cached(&format!(
                "SELECT {CSDI_COLUMNS} FROM csdi_layers WHERE is_active = 1 ORDER BY dept, sort_order, title_en"
            ))?;
            let rows = stmt.query_map([], CsdiLayer::from_row)?;
            let mut out = Vec::new();
            for row in rows {
                let layer = row?;
                if visibility.get(&layer.dept).copied().unwrap_or(true) {
                    out.push(layer);
                }
            }
            Ok(out)
        })
        .await?;
    if let Some(department) = query
        .department
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        layers.retain(|layer| layer.dept.eq_ignore_ascii_case(department));
    }
    if let Some(category) = query.category.as_deref().filter(|value| !value.is_empty()) {
        layers.retain(|layer| layer.category.eq_ignore_ascii_case(category));
    }
    match sort {
        "category" => layers.sort_by_cached_key(|layer| {
            (
                layer.category.to_lowercase(),
                layer.dept.to_lowercase(),
                layer.sort_order,
                layer.title_en.to_lowercase(),
            )
        }),
        "name" => layers.sort_by_cached_key(|layer| layer.title_en.to_lowercase()),
        "order" => layers.sort_by_key(|layer| layer.sort_order),
        _ => layers.sort_by_cached_key(|layer| {
            (
                layer.dept.to_lowercase(),
                layer.category.to_lowercase(),
                layer.sort_order,
                layer.title_en.to_lowercase(),
            )
        }),
    }
    Ok(Json(layers))
}

#[derive(Deserialize)]
pub struct GeoJsonQuery {
    file: Option<String>,
}

/// `GET /api/geojson?file=<name>` — raw GeoJSON download (counts against the WFS quota).
pub async fn geojson(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    headers: HeaderMap,
    Query(query): Query<GeoJsonQuery>,
) -> AppResult<Response> {
    let file = query
        .file
        .filter(|f| is_valid_geojson_filename(f))
        .ok_or_else(|| AppError::bad_request("a valid ?file= GeoJSON name is required"))?;
    let filename = file.clone();
    let active = state
        .db
        .call(move |conn| {
            use rusqlite::OptionalExtension;
            let found: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM wfs_layers WHERE filename = ?1 AND is_active = 1 LIMIT 1",
                    [&filename],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(found.is_some())
        })
        .await?;
    if !active {
        return Err(AppError::not_found("file not found"));
    }
    enforce_quota(&state, QuotaScope::Wfs, ip)?;
    let path = state.config.storage.geojson_dir.join(&file);
    let size = tokio::fs::metadata(&path)
        .await
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .ok_or_else(|| AppError::not_found("file not found"))?;
    let mut request = axum::http::Request::new(axum::body::Body::empty());
    *request.headers_mut() = headers.clone();
    let response = tower_http::services::ServeFile::new_with_mime(&path, &mime_geojson())
        .oneshot(request)
        .await
        .map_err(AppError::internal)?;
    let status = response.status();
    let mut response = response.into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3600"),
    );
    if status.is_success() {
        let bytes = if status == axum::http::StatusCode::PARTIAL_CONTENT {
            response
                .headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse().ok())
                .unwrap_or(size)
        } else {
            size
        };
        let now = now_ms();
        state.wfs_quota.record(ip, bytes, now);
        state.logs.send(crate::logwriter::LogEvent::Wfs {
            ip: ip.to_string(),
            request_type: "GeoJSON".to_owned(),
            type_names: file,
            output_format: "application/geo+json".to_owned(),
            status: status.as_u16(),
            bytes,
            user_agent: crate::routes::user_agent(&headers),
            referer: crate::routes::referer(&headers),
            ts: now,
            layer_ids: Vec::new(),
        });
    }
    Ok(response)
}

fn mime_geojson() -> mime_guess::mime::Mime {
    "application/geo+json"
        .parse()
        .unwrap_or(mime_guess::mime::APPLICATION_JSON)
}
