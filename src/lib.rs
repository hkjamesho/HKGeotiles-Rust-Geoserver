//! HK GeoTiles standalone server: MBTiles XYZ tiles, OGC WMTS / WFS and an embedded admin panel.

pub mod admin_ui;
pub mod auth;
pub mod catalog;
pub mod config;
pub mod db;
pub mod error;
pub mod logwriter;
pub mod mbtiles;
pub mod middleware;
pub mod ogc;
pub mod public_ui;
pub mod quota;
pub mod routes;
pub mod state;
pub mod stats;
pub mod tilepreload;
pub mod util;
pub mod wfs;
pub mod wms;
pub mod wmts;

use std::net::SocketAddr;

use axum::Router;

pub use config::Config;
pub use state::{AppState, Background};

/// The complete HTTP application for `state`.
pub fn app(state: AppState) -> Router {
    routes::router(state)
}

/// Bind, serve until `shutdown` resolves, then flush logs and stop background tasks.
pub async fn serve(
    config: Config,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<(), String> {
    let addr = format!("{}:{}", config.server.host, config.server.port);
    let (state, background) = AppState::build(config).map_err(|e| e.to_string())?;
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| format!("cannot bind {addr}: {e}"))?;
    let local = listener.local_addr().map_err(|e| e.to_string())?;
    tracing::info!("listening on http://{local}");
    if state.auth.must_change_password() {
        tracing::warn!(
            "the initial admin password is still active; sign in and change it before using the admin panel"
        );
    } else if !state.auth.is_configured() {
        tracing::warn!(
            "no admin password configured; the admin API is disabled until one is set \
             (run `hkgeotiles-server set-admin-password`)"
        );
    }
    let app = app(state.clone()).into_make_service_with_connect_info::<SocketAddr>();
    let result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
        .map_err(|e| e.to_string());
    tracing::info!("shutting down; flushing access logs");
    background.shutdown(&state).await;
    result
}
