use axum::{
    Json,
    extract::{Multipart, Query, State},
};
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{body_id, valid_id};
use crate::{
    error::{AppError, AppResult},
    routes::{
        JsonBody, ok,
        patch::{self, FieldKind, field},
    },
    state::AppState,
    util::is_valid_geojson_filename,
    wfs::{WfsLayer, query_layers, spatial::summarize_geojson},
};

const WFS_FIELDS: &[patch::Field] = &[
    field("typeName", "type_name", FieldKind::Text),
    field("titleEn", "title_en", FieldKind::Text),
    field("titleZh", "title_zh", FieldKind::Text),
    field("abstract", "abstract", FieldKind::Text),
    field("originalName", "original_name", FieldKind::Text),
    field("geometryType", "geometry_type", FieldKind::Text),
    field("crs", "crs", FieldKind::Text),
    field("color", "color", FieldKind::Text),
    field("category", "category", FieldKind::Text),
    field("isActive", "is_active", FieldKind::Bool),
];

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ListQuery {
    sort: Option<String>,
    category: Option<String>,
}

pub async fn list(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> AppResult<Json<Vec<WfsLayer>>> {
    let sort = query.sort.as_deref().unwrap_or("category");
    if !matches!(sort, "category" | "name" | "recent") {
        return Err(AppError::bad_request(
            "sort must be category, name, or recent",
        ));
    }
    let mut layers = state
        .db
        .call(|conn| query_layers(conn, "ORDER BY created_at DESC, type_name COLLATE NOCASE"))
        .await?;
    if let Some(category) = query.category.as_deref().filter(|value| !value.is_empty()) {
        layers.retain(|layer| layer.category.eq_ignore_ascii_case(category));
    }
    match sort {
        "name" => layers.sort_by_cached_key(|layer| layer.title_en.to_lowercase()),
        "category" => layers.sort_by_cached_key(|layer| {
            (layer.category.to_lowercase(), layer.title_en.to_lowercase())
        }),
        _ => layers.sort_by_cached_key(|layer| std::cmp::Reverse(layer.created_at.clone())),
    }
    Ok(Json(layers))
}

pub(super) fn valid_type_name(value: &str) -> bool {
    value.len() <= 64
        && !value.is_empty()
        && value.chars().enumerate().all(|(i, c)| {
            if i == 0 {
                c.is_ascii_alphabetic() || c == '_'
            } else {
                c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')
            }
        })
}

pub async fn upload(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> AppResult<Json<Value>> {
    let mut fields = serde_json::Map::new();
    let mut file_bytes = None;
    let mut original_filename = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::bad_request(format!("invalid multipart upload: {e}")))?
    {
        let name = field.name().unwrap_or_default().to_owned();
        if name == "file" {
            original_filename = field.file_name().map(str::to_owned);
            let bytes = field
                .bytes()
                .await
                .map_err(|e| AppError::bad_request(format!("cannot read GeoJSON upload: {e}")))?;
            file_bytes = Some(bytes);
        } else {
            let value = field
                .text()
                .await
                .map_err(|e| AppError::bad_request(format!("invalid form field: {e}")))?;
            fields.insert(name, Value::String(value));
        }
    }
    let bytes =
        file_bytes.ok_or_else(|| AppError::bad_request("multipart field `file` is required"))?;
    let summary = summarize_geojson(&bytes)?;
    let type_name = fields
        .get("typeName")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if !valid_type_name(&type_name) {
        return Err(AppError::bad_request(
            "typeName must be a valid NCName of at most 64 characters",
        ));
    }
    let title_en = fields
        .get("titleEn")
        .and_then(Value::as_str)
        .unwrap_or(&type_name)
        .trim()
        .to_owned();
    if title_en.is_empty() {
        return Err(AppError::bad_request("titleEn is required"));
    }
    let title_zh = fields
        .get("titleZh")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let abstract_text = fields
        .get("abstract")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let color = fields
        .get("color")
        .and_then(Value::as_str)
        .unwrap_or("#2196F3")
        .trim()
        .to_owned();
    let category = fields
        .get("category")
        .and_then(Value::as_str)
        .unwrap_or("general")
        .trim()
        .to_owned();
    let replace_id = fields
        .get("replaceId")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .map(|id| valid_id(Some(id)))
        .transpose()?;
    let id = uuid::Uuid::new_v4().to_string();
    let filename = format!("{id}.geojson");
    if !is_valid_geojson_filename(&filename) {
        return Err(AppError::internal("generated an invalid GeoJSON filename"));
    }
    let bbox = summary.bbox.unwrap_or([113.8, 22.1, 114.5, 22.6]);
    let path = state.config.storage.geojson_dir.join(&filename);
    tokio::fs::write(&path, &bytes).await?;
    let size = i64::try_from(bytes.len()).unwrap_or(i64::MAX);
    let original_name = original_filename.unwrap_or_else(|| "upload.geojson".to_owned());
    let result = state
        .db
        .call({
            let id = id.clone();
            let filename = filename.clone();
            let type_name = type_name.clone();
            let title_en = title_en.clone();
            let title_zh = title_zh.clone();
            let abstract_text = abstract_text.clone();
            let geometry_type = summary.geometry_type.clone();
            let original_name = original_name.clone();
            move |conn| {
                let tx = conn.unchecked_transaction()?;
                let replace_layer = if let Some(replace_id) = &replace_id {
                    tx.query_row(
                        "SELECT id, filename FROM wfs_layers WHERE id = ?1",
                        [replace_id],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                    )
                    .optional()?
                } else {
                    None
                };
                let exists: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM wfs_layers WHERE type_name = ?1 AND (?2 IS NULL OR id != ?2))",
                    rusqlite::params![type_name, replace_id],
                    |row| row.get(0),
                )?;
                if exists {
                    return Err(AppError::conflict("typeName is already in use"));
                }
                if let Some((old_id, _)) = &replace_layer {
                    tx.execute("DELETE FROM wfs_layers WHERE id = ?1", [old_id])?;
                }
                tx.execute(
                    "INSERT INTO wfs_layers
                     (id, type_name, title_en, title_zh, abstract, filename, original_name,
                      file_size, feature_count, geometry_type, bbox_min_lon, bbox_min_lat,
                      bbox_max_lon, bbox_max_lat, crs, color, category, is_active)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, 'EPSG:4326', ?15, ?16, 1)",
                    rusqlite::params![
                        id,
                        type_name,
                        title_en,
                        title_zh,
                        abstract_text,
                        filename,
                        original_name,
                        size,
                        summary.feature_count as i64,
                        geometry_type,
                        bbox[0].to_string(),
                        bbox[1].to_string(),
                        bbox[2].to_string(),
                        bbox[3].to_string(),
                        color,
                        category,
                    ],
                )?;
                tx.commit()?;
                Ok(replace_layer)
            }
        })
        .await;
    match result {
        Ok(old) => {
            if let Some((old_id, old_filename)) = old {
                state.forget_wfs_layer(&old_id);
                if is_valid_geojson_filename(&old_filename) && old_filename != filename {
                    let _ =
                        tokio::fs::remove_file(state.config.storage.geojson_dir.join(old_filename))
                            .await;
                }
            }
            Ok(Json(json!({
                "ok": true,
                "id": id,
                "typeName": type_name,
                "filename": filename,
                "featureCount": summary.feature_count,
                "geometryType": summary.geometry_type,
            })))
        }
        Err(error) => {
            let _ = tokio::fs::remove_file(path).await;
            Err(error)
        }
    }
}

pub async fn update(
    State(state): State<AppState>,
    JsonBody(body): JsonBody<serde_json::Map<String, Value>>,
) -> AppResult<Json<Value>> {
    let id = body_id(&body, &["id"])?;
    if let Some(name) = body.get("typeName").and_then(Value::as_str)
        && !valid_type_name(name.trim())
    {
        return Err(AppError::bad_request(
            "typeName must be a valid NCName of at most 64 characters",
        ));
    }
    let values = patch::collect(WFS_FIELDS, &body)?;
    let key = id.clone();
    let changed = state
        .db
        .call(move |conn| patch::update(conn, "wfs_layers", "id", &key, &values, true))
        .await?;
    if changed == 0 {
        return Err(AppError::not_found("WFS layer not found"));
    }
    state.forget_wfs_layer(&id);
    Ok(Json(json!({"ok": true, "id": id})))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteQuery {
    id: Option<String>,
}

pub async fn remove(
    State(state): State<AppState>,
    Query(query): Query<DeleteQuery>,
) -> AppResult<Json<Value>> {
    let id = valid_id(query.id)?;
    let key = id.clone();
    let layer = state
        .db
        .call(move |conn| {
            let layer: Option<(String, String)> = conn
                .query_row(
                    "SELECT id, filename FROM wfs_layers WHERE id = ?1",
                    [&key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if layer.is_some() {
                conn.execute("DELETE FROM wfs_layers WHERE id = ?1", [&key])?;
            }
            Ok(layer)
        })
        .await?
        .ok_or_else(|| AppError::not_found("WFS layer not found"))?;
    state.forget_wfs_layer(&id);
    if is_valid_geojson_filename(&layer.1) {
        match tokio::fs::remove_file(state.config.storage.geojson_dir.join(&layer.1)).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(ok())
}

#[derive(Deserialize)]
pub struct BandwidthQuery {
    days: Option<u32>,
}

pub async fn bandwidth(
    State(state): State<AppState>,
    Query(query): Query<BandwidthQuery>,
) -> AppResult<Json<Value>> {
    let days = query.days.unwrap_or(30).clamp(1, 365);
    let data = state
        .db
        .call(move |conn| {
            let cutoff = format!("-{days} days");
            let mut daily = conn.prepare(
                "SELECT date(ts), COUNT(*), COALESCE(SUM(bytes), 0)
                 FROM wfs_access_log WHERE ts >= datetime('now', ?1)
                 GROUP BY date(ts) ORDER BY date(ts)",
            )?;
            let daily = daily
                .query_map([cutoff.as_str()], |row| {
                    Ok(json!({
                        "date": row.get::<_, String>(0)?,
                        "requests": row.get::<_, i64>(1)?,
                        "bytes": row.get::<_, i64>(2)?,
                    }))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let mut by_layer = conn.prepare(
                "SELECT type_names, COUNT(*), COALESCE(SUM(bytes), 0)
                 FROM wfs_access_log WHERE ts >= datetime('now', ?1)
                 GROUP BY type_names ORDER BY SUM(bytes) DESC LIMIT 100",
            )?;
            let by_layer = by_layer
                .query_map([cutoff.as_str()], |row| {
                    Ok(json!({
                        "typeNames": row.get::<_, String>(0)?,
                        "requests": row.get::<_, i64>(1)?,
                        "bytes": row.get::<_, i64>(2)?,
                    }))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let mut top_ips = conn.prepare(
                "SELECT ip, COUNT(*), COALESCE(SUM(bytes), 0)
                 FROM wfs_access_log WHERE ts >= datetime('now', ?1)
                 GROUP BY ip ORDER BY SUM(bytes) DESC LIMIT 50",
            )?;
            let top_ips = top_ips
                .query_map([cutoff.as_str()], |row| {
                    Ok(json!({
                        "ip": row.get::<_, String>(0)?,
                        "requests": row.get::<_, i64>(1)?,
                        "bytes": row.get::<_, i64>(2)?,
                    }))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(json!({"days": days, "daily": daily, "byLayer": by_layer, "topIps": top_ips}))
        })
        .await?;
    Ok(Json(data))
}
