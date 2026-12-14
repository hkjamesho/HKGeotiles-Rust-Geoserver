//! Admin single-page app embedded in the binary (`admin-ui/`).

use axum::{
    extract::Path,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "admin-ui/"]
struct Assets;

fn serve(path: &str) -> Option<Response> {
    let file = Assets::get(path)?;
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let cache = if path == "index.html" {
        "no-cache"
    } else {
        "public, max-age=300"
    };
    let mut response = file.data.into_owned().into_response();
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(mime.as_ref()) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    Some(response)
}

pub async fn index() -> Response {
    serve("index.html")
        .unwrap_or_else(|| (StatusCode::NOT_FOUND, "admin UI not built").into_response())
}

/// Static asset, falling back to `index.html` for client-side routes (paths without an extension).
pub async fn asset(Path(path): Path<String>) -> Response {
    if path.split('/').any(|part| part == "..") {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Some(response) = serve(&path) {
        return response;
    }
    let last = path.rsplit('/').next().unwrap_or("");
    if last.contains('.') {
        StatusCode::NOT_FOUND.into_response()
    } else {
        index().await
    }
}
