pub mod admin;
pub mod datasets;
pub mod patch;
pub mod tiles;

use std::{collections::HashMap, net::IpAddr};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequest, Request, State},
    http::{HeaderMap, HeaderValue, Method, header},
    middleware::from_fn_with_state,
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use serde::de::DeserializeOwned;
use serde_json::json;
use tower_http::{
    cors::{Any, CorsLayer},
    trace::TraceLayer,
};

use crate::{
    admin_ui,
    error::{AppError, AppResult},
    logwriter::{LogEvent, client_type},
    middleware,
    quota::{Decision, QuotaScope},
    state::AppState,
    util::now_ms,
    wfs, wms, wmts,
};

/// Assemble the full application router.
pub fn router(state: AppState) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers(Any)
        .expose_headers([header::CONTENT_ENCODING, header::CONTENT_LENGTH]);

    let public = Router::new()
        .route(
            "/api/tiles/dataset/{dataset_id}/{z}/{x}/{y}",
            get(tiles::dataset_tile),
        )
        .route("/api/tiles/{filename}/{z}/{x}/{y}", get(tiles::file_tile))
        .route("/api/wmts", get(wmts::kvp))
        .route("/api/wms", get(wms::handler))
        .route(
            "/api/wmts/{layer}/{matrix}/{row}/{col}",
            get(wmts::rest_tile),
        )
        .route(
            "/api/wfs",
            get(wfs::get_handler)
                .post(wfs::post_handler)
                .layer(DefaultBodyLimit::max(2 * 1024 * 1024)),
        )
        .route("/api/wfs/layers", get(wfs::layers))
        .route("/api/datasets", get(datasets::list))
        .route("/api/datasets/available", get(datasets::available))
        .route("/api/datasets/featured", get(datasets::featured))
        .route("/api/datasets/view", axum::routing::post(datasets::view))
        .route("/api/datasets/like", axum::routing::post(datasets::like))
        .route("/api/status", get(status))
        .route("/api/mbtiles/index", get(datasets::mbtiles_index))
        .route(
            "/api/mbtiles/tilejson/{dataset_id}",
            get(datasets::tilejson),
        )
        .route("/api/csdi/layers", get(datasets::csdi_layers))
        .route("/api/geojson", get(datasets::geojson))
        .layer(cors);

    Router::new()
        .route("/", get(crate::public_ui::index))
        .route("/public/{*path}", get(crate::public_ui::asset))
        .route("/health", get(health))
        .merge(public)
        .nest("/api/admin", admin::router(state.clone()))
        .route("/admin", get(|| async { Redirect::permanent("/admin/") }))
        .route("/admin/", get(admin_ui::index))
        .route("/admin/{*path}", get(admin_ui::asset))
        .fallback(middleware::not_found_fallback)
        .layer(from_fn_with_state(state.clone(), middleware::ua_guard))
        .layer(from_fn_with_state(
            state.clone(),
            middleware::security_headers,
        ))
        .layer(from_fn_with_state(state.clone(), middleware::client_ip))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn health(State(state): State<AppState>) -> Response {
    let db_ok = state
        .db
        .call(|conn| Ok(conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))?))
        .await
        .is_ok();
    let body = Json(json!({
        "status": if db_ok { "ok" } else { "degraded" },
        "version": env!("CARGO_PKG_VERSION"),
        "uptimeSecs": state.started_at.elapsed().as_secs(),
    }));
    if db_ok {
        body.into_response()
    } else {
        (axum::http::StatusCode::SERVICE_UNAVAILABLE, body).into_response()
    }
}

async fn status(State(state): State<AppState>) -> AppResult<Json<serde_json::Value>> {
    let open_mbtiles = state.mbtiles.open_count();
    let (preload_workers, preload_active, preload_queued, preload_capacity) =
        state.tile_preloader.stats();
    let uptime_secs = state.started_at.elapsed().as_secs();
    let mbtiles_dir = state.config.storage.mbtiles_dir.clone();
    let files = tokio::task::spawn_blocking({
        let mbtiles_dir = mbtiles_dir.clone();
        move || datasets::list_mbtiles_files(&mbtiles_dir)
    })
    .await??;
    let metrics = state
        .db
        .call(|conn| {
            let scalar = |sql: &str| -> rusqlite::Result<i64> {
                conn.query_row(sql, [], |row| row.get(0))
            };
            let tile_24h = conn.query_row(
                "SELECT COUNT(*), COALESCE(SUM(bytes), 0) FROM tile_access_log
                 WHERE ts >= datetime('now', '-24 hours')",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )?;
            let wfs_24h = conn.query_row(
                "SELECT COUNT(*), COALESCE(SUM(bytes), 0) FROM wfs_access_log
                 WHERE ts >= datetime('now', '-24 hours')",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )?;
            let mut client_types = HashMap::<String, i64>::new();
            for table in ["tile_access_log", "wfs_access_log"] {
                let mut stmt = conn.prepare(&format!(
                    "SELECT ip, user_agent FROM {table} WHERE ts >= datetime('now', '-24 hours')"
                ))?;
                for row in stmt.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                })? {
                    let (_, user_agent) = row?;
                    *client_types
                        .entry(client_type(user_agent.as_deref()).to_owned())
                        .or_default() += 1;
                }
            }
            let unique_clients: i64 = conn.query_row(
                "SELECT COUNT(*) FROM (
                   SELECT ip FROM tile_access_log WHERE ts >= datetime('now', '-24 hours')
                   UNION
                   SELECT ip FROM wfs_access_log WHERE ts >= datetime('now', '-24 hours')
                 )",
                [],
                |row| row.get(0),
            )?;
            Ok((
                scalar("SELECT COUNT(*) FROM datasets")?,
                scalar("SELECT COUNT(*) FROM datasets WHERE is_hidden = 0 AND (wmts_enabled = 1 OR source_type = 'mbtiles')")?,
                scalar("SELECT COUNT(*) FROM dataset_mbtiles")?,
                scalar("SELECT COALESCE(SUM(tile_count), 0) FROM dataset_mbtiles")?,
                scalar("SELECT COUNT(*) FROM wfs_layers")?,
                scalar("SELECT COUNT(*) FROM wfs_layers WHERE is_active = 1")?,
                scalar("SELECT COALESCE(SUM(feature_count), 0) FROM wfs_layers")?,
                scalar("SELECT COUNT(*) FROM tile_access_log")?,
                scalar("SELECT COALESCE(SUM(bytes), 0) FROM tile_access_log")?,
                scalar("SELECT COUNT(*) FROM wfs_access_log")?,
                scalar("SELECT COALESCE(SUM(bytes), 0) FROM wfs_access_log")?,
                json!({
                    "tileRequests": tile_24h.0,
                    "tileBytes": tile_24h.1,
                    "wfsRequests": wfs_24h.0,
                    "wfsBytes": wfs_24h.1,
                    "uniqueClients": unique_clients,
                    "byClientType": client_types,
                }),
            ))
        })
        .await?;
    Ok(Json(json!({
        "status": "operational",
        "version": env!("CARGO_PKG_VERSION"),
        "uptimeSecs": uptime_secs,
        "datasets": {"total": metrics.0, "published": metrics.1},
        "mbtiles": {
            "segments": metrics.2,
            "tiles": metrics.3,
            "files": files.len(),
            "bytes": files.iter().map(|file| file.size_bytes).sum::<u64>(),
            "openFiles": open_mbtiles
        },
        "wfs": {"layers": metrics.4, "activeLayers": metrics.5, "features": metrics.6},
        "requests": {
            "tiles": metrics.7,
            "tileBytes": metrics.8,
            "wfs": metrics.9,
            "wfsBytes": metrics.10
        },
        "usage24h": metrics.11,
        "preload": {
            "workers": preload_workers,
            "active": preload_active,
            "queued": preload_queued,
            "capacity": preload_capacity
        },
        "storage": {
            "availableBytes": fs4::available_space(&mbtiles_dir).ok(),
            "totalBytes": fs4::total_space(&mbtiles_dir).ok()
        }
    })))
}

/// Apply manual blocks and the scope's quota to one request; persists new bans asynchronously.
pub fn enforce_quota(state: &AppState, scope: QuotaScope, ip: IpAddr) -> AppResult<()> {
    if state.blocks.contains(ip) {
        return Err(AppError::TooManyRequests {
            message: "access from this address is blocked".to_owned(),
            retry_after: Decision::Blocked.retry_after(),
        });
    }
    let (decision, ban) = state.quota(scope).check(ip, now_ms());
    if let Some(ban) = ban {
        tracing::warn!(
            %ip,
            scope = scope.as_str(),
            ban_type = ban.ban_type.as_str(),
            bytes = ban.bytes_used,
            "IP exceeded bandwidth quota"
        );
        state.logs.send(LogEvent::Ban {
            scope,
            ip: ip.to_string(),
            ban,
        });
    }
    match decision {
        Decision::Allow => Ok(()),
        Decision::RateLimited { .. } => Err(AppError::TooManyRequests {
            message: "too many requests; slow down".to_owned(),
            retry_after: decision.retry_after(),
        }),
        _ => Err(AppError::TooManyRequests {
            message: "bandwidth quota exceeded".to_owned(),
            retry_after: decision.retry_after(),
        }),
    }
}

/// JSON body extractor whose rejections use the API's `{ "error": ... }` format.
pub struct JsonBody<T>(pub T);

impl<S, T> FromRequest<S> for JsonBody<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = AppError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => Err(AppError::BadRequest(rejection.body_text())),
        }
    }
}

pub fn user_agent(headers: &HeaderMap) -> Option<String> {
    crate::util::header_str(headers, "user-agent")
}

pub fn referer(headers: &HeaderMap) -> Option<String> {
    crate::util::header_str(headers, "referer")
}

pub fn xml_response(body: String) -> Response {
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/xml; charset=utf-8"),
        )],
        body,
    )
        .into_response()
}

pub fn ok() -> Json<serde_json::Value> {
    Json(json!({ "ok": true }))
}
