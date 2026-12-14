use std::env;

use axum::{Router, extract::Path, http::StatusCode, response::IntoResponse, routing::get};

async fn health() -> &'static str {
    "OK"
}

async fn tile(Path((z, x, y)): Path<(u32, u32, u32)>) -> impl IntoResponse {
    if z > 30 {
        return (StatusCode::BAD_REQUEST, "zoom level must be 30 or less").into_response();
    }

    let max = 1_u32.checked_shl(z).unwrap_or(u32::MAX);
    if x >= max || y >= max {
        return (
            StatusCode::BAD_REQUEST,
            "tile coordinates are outside the tile grid",
        )
            .into_response();
    }

    (
        StatusCode::NOT_IMPLEMENTED,
        "tile rendering is not implemented yet",
    )
        .into_response()
}

#[tokio::main]
async fn main() {
    let port = env::var("PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(8080);
    let address = format!("0.0.0.0:{port}");

    let app = Router::new()
        .route("/health", get(health))
        .route("/tiles/{z}/{x}/{y}", get(tile));

    let listener = tokio::net::TcpListener::bind(&address)
        .await
        .expect("failed to bind server");

    println!("HKGeotiles listening on http://{address}");
    axum::serve(listener, app).await.expect("server failed");
}
