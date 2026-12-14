use axum::{
    Json,
    extract::{Query, State},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    db,
    error::{AppError, AppResult},
    routes::JsonBody,
    state::{AppState, SETTING_SEO},
};

pub async fn overview(State(state): State<AppState>) -> AppResult<Json<Value>> {
    let uptime_secs = state.started_at.elapsed().as_secs();
    let log_queue = state.logs.queued();
    let log_dropped = state.logs.dropped();
    let log_written = state.logs.written();
    let data = state
        .db
        .call(move |conn| {
            let datasets: i64 =
                conn.query_row("SELECT COUNT(*) FROM datasets", [], |row| row.get(0))?;
            let hidden: i64 = conn.query_row(
                "SELECT COUNT(*) FROM datasets WHERE is_hidden = 1",
                [],
                |row| row.get(0),
            )?;
            let segments: i64 =
                conn.query_row("SELECT COUNT(*) FROM dataset_mbtiles", [], |row| row.get(0))?;
            let wfs_layers: i64 =
                conn.query_row("SELECT COUNT(*) FROM wfs_layers", [], |row| row.get(0))?;
            let active_wfs: i64 = conn.query_row(
                "SELECT COUNT(*) FROM wfs_layers WHERE is_active = 1",
                [],
                |row| row.get(0),
            )?;
            let csdi_layers: i64 =
                conn.query_row("SELECT COUNT(*) FROM csdi_layers", [], |row| row.get(0))?;
            let tile_requests: i64 =
                conn.query_row("SELECT COUNT(*) FROM tile_access_log", [], |row| row.get(0))?;
            let wfs_requests: i64 =
                conn.query_row("SELECT COUNT(*) FROM wfs_access_log", [], |row| row.get(0))?;
            let incidents: i64 = conn.query_row(
                "SELECT COUNT(*) FROM ua_incidents WHERE status = 'new'",
                [],
                |row| row.get(0),
            )?;
            Ok(json!({
                "datasets": datasets,
                "hiddenDatasets": hidden,
                "mbtilesSegments": segments,
                "wfsLayers": wfs_layers,
                "activeWfsLayers": active_wfs,
                "csdiLayers": csdi_layers,
                "tileRequestsLogged": tile_requests,
                "wfsRequestsLogged": wfs_requests,
                "newUaIncidents": incidents,
                "uptimeSecs": uptime_secs,
                "logQueue": log_queue,
                "logDropped": log_dropped,
                "logWritten": log_written,
            }))
        })
        .await?;
    Ok(Json(data))
}

pub async fn cache_info(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "ssr": {"supported": false, "entries": 0},
        "mbtiles": {
            "openFiles": state.mbtiles.open_count(),
            "missingFiles": state.mbtiles.missing_count(),
        },
        "catalog": {"entries": state.catalog.len()},
        "spatial": {"entries": state.spatial.len()},
        "uaBlocking": state.ua.enabled(),
    }))
}

#[derive(Deserialize)]
pub struct CacheQuery {
    name: Option<String>,
}

pub async fn clear_cache(
    State(state): State<AppState>,
    Query(query): Query<CacheQuery>,
) -> AppResult<Json<Value>> {
    let name = query.name.as_deref().unwrap_or("all");
    let cleared = match name {
        "all" => {
            let mbtiles = state.mbtiles.clear();
            let catalog = state.catalog.invalidate_all();
            let spatial = state.spatial.clear();
            json!({"mbtiles": mbtiles, "catalog": catalog, "spatial": spatial})
        }
        "mbtiles" => json!({"mbtiles": state.mbtiles.clear()}),
        "catalog" => json!({"catalog": state.catalog.invalidate_all()}),
        "spatial" => json!({"spatial": state.spatial.clear()}),
        _ => {
            return Err(AppError::bad_request(
                "name must be all, mbtiles, catalog, or spatial",
            ));
        }
    };
    Ok(Json(json!({"ok": true, "cleared": cleared})))
}

pub async fn reload(State(state): State<AppState>) -> AppResult<Json<Value>> {
    state.reload_runtime().await?;
    Ok(Json(json!({
        "ok": true,
        "uaBlocking": state.ua.enabled(),
        "manualBlocks": state.blocks.len(),
    })))
}

pub async fn migrate(State(state): State<AppState>) -> AppResult<Json<Value>> {
    let version = state.db.call(db::migrate).await?;
    Ok(Json(json!({"ok": true, "schemaVersion": version})))
}

pub async fn get_seo(State(state): State<AppState>) -> AppResult<Json<Value>> {
    let value = state
        .db
        .call(|conn| match db::get_setting(conn, SETTING_SEO)? {
            Some(raw) => serde_json::from_str::<Value>(&raw).map_err(|error| {
                AppError::internal(format!("stored SEO configuration is invalid: {error}"))
            }),
            None => Ok(json!({})),
        })
        .await?;
    Ok(Json(value))
}

pub async fn put_seo(
    State(state): State<AppState>,
    JsonBody(value): JsonBody<Value>,
) -> AppResult<Json<Value>> {
    if !value.is_object() {
        return Err(AppError::bad_request("SEO settings must be a JSON object"));
    }
    let raw = serde_json::to_string(&value)?;
    if raw.len() > 64 * 1024 {
        return Err(AppError::PayloadTooLarge(
            "SEO settings exceed 64 KiB".to_owned(),
        ));
    }
    state
        .db
        .call(move |conn| db::set_setting(conn, SETTING_SEO, &raw))
        .await?;
    Ok(Json(json!({"ok": true})))
}
