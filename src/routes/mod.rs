pub mod admin;
pub mod datasets;
pub mod patch;
pub mod tiles;

use std::net::IpAddr;

use axum::{
    Json, Router,
    extract::{FromRequest, Request, State},
    http::{HeaderMap, HeaderValue, Method, header},
    middleware::from_fn_with_state,
    response::{Html, IntoResponse, Redirect, Response},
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
    logwriter::LogEvent,
    middleware,
    quota::{Decision, QuotaScope},
    state::{AppState, SETTING_SEO},
    util::{now_ms, xml_escape},
    wfs, wmts,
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
        .route(
            "/api/wmts/{layer}/{matrix}/{row}/{col}",
            get(wmts::rest_tile),
        )
        .route("/api/wfs", get(wfs::get_handler).post(wfs::post_handler))
        .route("/api/wfs/layers", get(wfs::layers))
        .route("/api/datasets", get(datasets::list))
        .route("/api/datasets/available", get(datasets::available))
        .route("/api/datasets/featured", get(datasets::featured))
        .route("/api/datasets/view", axum::routing::post(datasets::view))
        .route("/api/datasets/like", axum::routing::post(datasets::like))
        .route("/api/mbtiles/index", get(datasets::mbtiles_index))
        .route(
            "/api/mbtiles/tilejson/{dataset_id}",
            get(datasets::tilejson),
        )
        .route("/api/csdi/layers", get(datasets::csdi_layers))
        .route("/api/geojson", get(datasets::geojson))
        .layer(cors);

    Router::new()
        .route("/", get(landing))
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

async fn landing(State(state): State<AppState>) -> Response {
    let seo = state
        .db
        .call(|conn| crate::db::get_setting(conn, SETTING_SEO))
        .await
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .unwrap_or_default();
    let text = |key: &str, fallback: &str| {
        xml_escape(
            seo.get(key)
                .and_then(|v| v.as_str())
                .filter(|v| !v.is_empty())
                .unwrap_or(fallback),
        )
    };
    let title = text("siteTitle", &state.config.ogc.service_title);
    let description = text("siteDescription", &state.config.ogc.service_abstract);
    Html(format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>{title}</title><meta name="description" content="{description}">
<style>body{{font-family:system-ui,sans-serif;max-width:46rem;margin:3rem auto;padding:0 1rem;line-height:1.5;color:#1f2933}}code{{background:#f1f5f9;padding:.1rem .3rem;border-radius:4px}}</style>
</head><body><h1>{title}</h1><p>{description}</p>
<ul>
<li>Datasets: <a href="/api/datasets"><code>/api/datasets</code></a></li>
<li>XYZ tiles: <code>/api/tiles/dataset/&lt;datasetId&gt;/{{z}}/{{x}}/{{y}}</code></li>
<li>WMTS: <a href="/api/wmts?SERVICE=WMTS&amp;REQUEST=GetCapabilities"><code>/api/wmts?SERVICE=WMTS&amp;REQUEST=GetCapabilities</code></a></li>
<li>WFS: <a href="/api/wfs?SERVICE=WFS&amp;REQUEST=GetCapabilities"><code>/api/wfs?SERVICE=WFS&amp;REQUEST=GetCapabilities</code></a></li>
<li>Admin panel: <a href="/admin/"><code>/admin/</code></a></li>
</ul></body></html>"#
    ))
    .into_response()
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
