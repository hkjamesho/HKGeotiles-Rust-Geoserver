//! Admin API (`/api/admin/*`). Everything except `/auth` requires a session token or the admin
//! password as `Authorization: Bearer …`.

mod auth;
mod bandwidth;
mod csdi;
mod datasets;
mod mbtiles;
mod misc;
mod quota;
mod ua;
mod upload;
mod wfs;

use axum::{
    Router,
    extract::DefaultBodyLimit,
    middleware::from_fn_with_state,
    routing::{delete, get, post, put},
};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::{
    error::{AppError, AppResult},
    middleware::admin_auth,
    state::AppState,
    util::is_valid_id,
};

const JSON_LIMIT: usize = 32 * 1024 * 1024;

pub fn router(state: AppState) -> Router<AppState> {
    let upload_cfg = &state.config.upload;
    let single_limit = usize::try_from(upload_cfg.max_single_upload_bytes)
        .unwrap_or(usize::MAX)
        .saturating_add(1024 * 1024);
    let chunk_limit = usize::try_from(upload_cfg.max_chunk_bytes())
        .unwrap_or(usize::MAX)
        .saturating_add(64 * 1024);

    let protected = Router::new()
        .route("/overview", get(misc::overview))
        .route("/auth/password", put(auth::change_password))
        // Datasets
        .route(
            "/datasets",
            get(datasets::list)
                .post(datasets::create)
                .put(datasets::upsert)
                .delete(datasets::remove),
        )
        .route(
            "/datasets/featured",
            get(datasets::featured).put(datasets::set_featured),
        )
        // MBTiles
        .route(
            "/mbtiles",
            get(mbtiles::list)
                .delete(mbtiles::remove)
                .patch(mbtiles::update),
        )
        .route(
            "/mbtiles/orphans",
            get(mbtiles::orphans).delete(mbtiles::delete_orphans),
        )
        .route(
            "/mbtiles/segments",
            get(mbtiles::segments)
                .patch(mbtiles::update_segment)
                .delete(mbtiles::delete_segment),
        )
        .route(
            "/mbtiles/upload",
            post(upload::single).layer(DefaultBodyLimit::max(single_limit)),
        )
        .route(
            "/mbtiles/upload-chunk",
            post(upload::chunk)
                .delete(upload::cancel)
                .layer(DefaultBodyLimit::max(chunk_limit)),
        )
        .route("/mbtiles/upload-chunk-status", get(upload::chunk_status))
        .route("/mbtiles/upload-assemble", post(upload::assemble))
        .route("/mbtiles/upload-config", get(upload::config))
        .route("/disk-usage", get(mbtiles::disk_usage))
        // Tile quota, bans and manual blocks
        .route(
            "/mbtiles/quota",
            get(quota::get_tile_quota).put(quota::put_tile_quota),
        )
        .route("/mbtiles/quota/bans", get(quota::tile_bans))
        .route("/mbtiles/quota/bans/{ip}", delete(quota::release_tile_ban))
        .route(
            "/mbtiles/quota/blocks",
            get(quota::list_blocks)
                .post(quota::add_block)
                .delete(quota::delete_block),
        )
        // Bandwidth and stats
        .route(
            "/mbtiles/bandwidth",
            get(bandwidth::tile_bandwidth).delete(bandwidth::prune),
        )
        .route("/mbtiles/bandwidth/diag", get(bandwidth::diag))
        .route("/mbtiles/stats", get(bandwidth::dataset_stats))
        .route("/stats/rollup", post(bandwidth::run_rollup_now))
        // WFS
        .route(
            "/wfs/layers",
            get(wfs::list).patch(wfs::update).delete(wfs::remove),
        )
        .route(
            "/wfs/upload",
            post(wfs::upload).layer(DefaultBodyLimit::max(single_limit)),
        )
        .route("/wfs/bandwidth", get(wfs::bandwidth))
        .route(
            "/wfs/quota",
            get(quota::get_wfs_quota).put(quota::put_wfs_quota),
        )
        .route(
            "/wfs/quota/bans",
            get(quota::wfs_bans).delete(quota::release_wfs_ban),
        )
        // CSDI
        .route(
            "/csdi/layers",
            get(csdi::list)
                .post(csdi::create)
                .patch(csdi::update)
                .delete(csdi::remove),
        )
        .route(
            "/csdi/catalogue-import",
            post(csdi::catalogue_import).layer(DefaultBodyLimit::max(JSON_LIMIT)),
        )
        .route("/csdi/dedup", post(csdi::dedup))
        .route("/csdi/probe-counts", post(csdi::probe_counts))
        .route(
            "/csdi/dept-visibility",
            get(csdi::get_visibility).patch(csdi::patch_visibility),
        )
        // User-agent blocking
        .route(
            "/ua-blocks",
            get(ua::list_blocks)
                .post(ua::add_block)
                .delete(ua::delete_block),
        )
        .route(
            "/ua-blocks/toggle",
            get(ua::get_toggle).post(ua::set_toggle),
        )
        .route(
            "/ua-incidents",
            get(ua::list_incidents)
                .patch(ua::update_incidents)
                .delete(ua::delete_incidents)
                .post(ua::block_from_incident),
        )
        .route("/ua-live", get(ua::live))
        // Misc
        .route(
            "/cache",
            get(misc::cache_info)
                .delete(misc::clear_cache)
                .patch(misc::reload),
        )
        .route("/migrate", post(misc::migrate))
        .route("/seo", get(misc::get_seo).put(misc::put_seo))
        .route_layer(from_fn_with_state(state.clone(), admin_auth));

    Router::new()
        .route(
            "/auth",
            get(auth::status).post(auth::login).delete(auth::logout),
        )
        .merge(protected)
        .fallback(crate::middleware::not_found_fallback)
}

#[derive(Debug, Deserialize)]
pub struct IdQuery {
    pub id: Option<String>,
}

impl IdQuery {
    pub fn require(self) -> AppResult<String> {
        valid_id(self.id)
    }
}

pub fn valid_id(id: Option<String>) -> AppResult<String> {
    id.map(|id| id.trim().to_owned())
        .filter(|id| is_valid_id(id))
        .ok_or_else(|| AppError::bad_request("a valid id is required"))
}

/// `id` from a JSON object body.
pub fn body_id(body: &Map<String, Value>, keys: &[&str]) -> AppResult<String> {
    let id = keys
        .iter()
        .find_map(|k| body.get(*k))
        .and_then(|v| match v {
            Value::String(s) => Some(s.trim().to_owned()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        });
    valid_id(id)
}

/// Boolean-ish query parameter (`1`, `true`, `yes`, `on`).
pub fn flag(value: Option<&str>, default: bool) -> bool {
    match value.map(|v| v.trim().to_ascii_lowercase()) {
        None => default,
        Some(v) => matches!(v.as_str(), "1" | "true" | "yes" | "on"),
    }
}

/// Recursive size of a directory (best effort).
pub fn dir_size(path: &std::path::Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| match entry.metadata() {
            Ok(meta) if meta.is_dir() => dir_size(&entry.path()),
            Ok(meta) => meta.len(),
            Err(_) => 0,
        })
        .sum()
}

/// Integer id from a JSON value or string.
pub fn int_id(value: Option<&Value>) -> AppResult<i64> {
    value
        .and_then(|v| match v {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        })
        .filter(|id| *id > 0)
        .ok_or_else(|| AppError::bad_request("a numeric id is required"))
}
