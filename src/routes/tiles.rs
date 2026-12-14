use axum::{
    extract::{Path, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
};

use crate::{
    error::{AppError, AppResult},
    logwriter::LogEvent,
    mbtiles::{empty_tile_response, tile_not_found_response, tile_response},
    quota::QuotaScope,
    routes::{enforce_quota, referer, user_agent},
    state::AppState,
    util::{ClientIp, is_valid_id, now_ms, parse_tile_coord, validate_tile, xyz_to_tms_y},
};

/// `GET /api/tiles/{filename}/{z}/{x}/{y}` — one named MBTiles file.
pub async fn file_tile(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    headers: HeaderMap,
    Path((filename, z, x, y)): Path<(String, String, String, String)>,
) -> Response {
    let result = async {
        let (z, x, y) = parse_xyz(&z, &x, &y)?;
        state.mbtiles.path_for(&filename)?;
        enforce_quota(&state, QuotaScope::Tile, ip)?;
        serve_from_files(
            &state,
            ip,
            &headers,
            &format!("file:{filename}"),
            std::slice::from_ref(&filename),
            (z, x, y),
        )
        .await
    }
    .await;
    result.unwrap_or_else(IntoResponse::into_response)
}

/// `GET /api/tiles/dataset/{datasetId}/{z}/{x}/{y}` — multi-segment dataset.
pub async fn dataset_tile(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    headers: HeaderMap,
    Path((dataset_id, z, x, y)): Path<(String, String, String, String)>,
) -> Response {
    let result = async {
        let (z, x, y) = parse_xyz(&z, &x, &y)?;
        serve_dataset_tile(&state, ip, &headers, &dataset_id, (z, x, y), false).await
    }
    .await;
    result.unwrap_or_else(IntoResponse::into_response)
}

pub fn parse_xyz(z: &str, x: &str, y: &str) -> AppResult<(u32, u32, u32)> {
    let coords = (
        parse_tile_coord(z),
        parse_tile_coord(x),
        parse_tile_coord(y),
    );
    match coords {
        (Some(z), Some(x), Some(y)) if validate_tile(z, x, y) => Ok((z, x, y)),
        _ => Err(AppError::bad_request("invalid tile coordinates")),
    }
}

/// Shared by the XYZ dataset route and WMTS (`require_wmts`).
pub async fn serve_dataset_tile(
    state: &AppState,
    ip: std::net::IpAddr,
    headers: &HeaderMap,
    dataset_id: &str,
    (z, x, y): (u32, u32, u32),
    require_wmts: bool,
) -> AppResult<Response> {
    if !is_valid_id(dataset_id) {
        return Err(AppError::bad_request("invalid dataset id"));
    }
    enforce_quota(state, QuotaScope::Tile, ip)?;
    let runtime = state.catalog.get(dataset_id).await?;
    if !runtime.exists || (require_wmts && !runtime.wmts_enabled) {
        return Ok(tile_not_found_response("dataset not found"));
    }
    let files: Vec<String> = runtime
        .segments_for(z)
        .map(|segment| segment.filename.clone())
        .collect();
    if files.is_empty() {
        return Ok(tile_not_found_response(
            "zoom level not available for this dataset",
        ));
    }
    serve_from_files(state, ip, headers, dataset_id, &files, (z, x, y)).await
}

/// Try each candidate file in order; the first one containing the tile wins.
async fn serve_from_files(
    state: &AppState,
    ip: std::net::IpAddr,
    headers: &HeaderMap,
    dataset_label: &str,
    files: &[String],
    (z, x, y): (u32, u32, u32),
) -> AppResult<Response> {
    let tms_y = xyz_to_tms_y(z, y);
    let mut any_file = false;
    for filename in files {
        let Some((_, data)) = state.mbtiles.tile(filename, z, x, tms_y).await? else {
            tracing::warn!(
                dataset = dataset_label,
                filename,
                "MBTiles file missing on disk"
            );
            continue;
        };
        any_file = true;
        let Some(data) = data.filter(|d| !d.is_empty()) else {
            continue;
        };
        let (response, bytes) = tile_response(data, headers);
        let now = now_ms();
        state.tile_quota.record(ip, bytes, now);
        state.logs.send(LogEvent::Tile {
            dataset_id: dataset_label.to_owned(),
            filename: filename.clone(),
            ip: ip.to_string(),
            bytes,
            status: 200,
            zoom: z,
            user_agent: user_agent(headers),
            referer: referer(headers),
            ts: now,
        });
        return Ok(response);
    }
    if any_file {
        Ok(empty_tile_response())
    } else {
        Ok(tile_not_found_response("tileset not found"))
    }
}
