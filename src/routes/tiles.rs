use std::io::Cursor;

use axum::{
    extract::{Path, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
};

use crate::{
    error::{AppError, AppResult},
    logwriter::LogEvent,
    mbtiles::{empty_tile_response, tile_not_found_response, tile_response_with},
    quota::QuotaScope,
    routes::{enforce_quota, referer, user_agent},
    state::AppState,
    tilepreload::{preload_key, source_stamp},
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
        parse_tile_coord(strip_tile_extension(y)),
    );
    match coords {
        (Some(z), Some(x), Some(y)) if validate_tile(z, x, y) => Ok((z, x, y)),
        _ => Err(AppError::bad_request("invalid tile coordinates")),
    }
}

fn strip_tile_extension(value: &str) -> &str {
    let Some((stem, extension)) = value.rsplit_once('.') else {
        return value;
    };
    if matches!(
        extension.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "webp"
    ) {
        stem
    } else {
        value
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
    let _ = require_wmts;
    if !runtime.exists || runtime.is_hidden || !runtime.wmts_enabled {
        return Ok(tile_not_found_response("dataset not found"));
    }
    let files: Vec<String> = runtime
        .segments_for(z)
        .map(|segment| segment.filename.clone())
        .collect();
    let files = if files.is_empty() {
        runtime
            .zoom_range()
            .and_then(|(_, max_zoom)| {
                if z > max_zoom {
                    let mut segments: Vec<_> = runtime
                        .segments
                        .iter()
                        .filter(|segment| segment.zoom_max == max_zoom)
                        .collect();
                    segments.sort_by_key(|segment| segment.zoom_min);
                    Some(
                        segments
                            .into_iter()
                            .map(|segment| segment.filename.clone())
                            .collect(),
                    )
                } else {
                    None
                }
            })
            .unwrap_or_default()
    } else {
        files
    };
    if files.is_empty() {
        return Ok(tile_not_found_response(
            "zoom level not available for this dataset",
        ));
    }
    serve_from_files(state, ip, headers, dataset_id, &files, (z, x, y)).await
}

async fn raster_fallback(
    state: &AppState,
    files: &[String],
    z: u32,
    x: u32,
    y: u32,
) -> AppResult<Option<Vec<u8>>> {
    let mut candidates = Vec::new();
    for filename in files {
        let Some(extents) = state.mbtiles.zoom_extents(filename).await? else {
            continue;
        };
        for extent in extents.into_iter().filter(|extent| extent.zoom < z).rev() {
            let shift = z - extent.zoom;
            let fallback_x = x >> shift;
            let fallback_y = y >> shift;
            if extent.min_col <= fallback_x
                && fallback_x <= extent.max_col
                && extent.min_row <= fallback_y
                && fallback_y <= extent.max_row
            {
                candidates.push((extent.zoom, filename, fallback_x, fallback_y));
            }
        }
    }
    candidates.sort_by_key(|(zoom, _, _, _)| std::cmp::Reverse(*zoom));
    candidates.truncate(8);

    for (fallback_z, filename, fallback_x, fallback_y) in candidates {
        let shift = z - fallback_z;
        let scale = 1u64.checked_shl(shift).unwrap_or(u64::MAX);
        let fallback_tms_y = xyz_to_tms_y(fallback_z, fallback_y);
        let Some((_, data)) = state
            .mbtiles
            .tile(filename, fallback_z, fallback_x, fallback_tms_y)
            .await?
        else {
            continue;
        };
        let Some(data) = data.filter(|d| !d.is_empty()) else {
            continue;
        };
        let Ok(mut image) = image::load_from_memory(&data) else {
            continue;
        };

        let scale = u32::try_from(scale).unwrap_or(u32::MAX);
        if scale <= 1 {
            continue;
        }
        let crop_size = 256u32.div_ceil(scale).clamp(1, 256);
        let local_x = (u64::from(x) % u64::from(scale)) * 256 / u64::from(scale);
        let local_y = (u64::from(y) % u64::from(scale)) * 256 / u64::from(scale);
        let local_x = local_x as u32;
        let local_y = local_y as u32;
        let local_x = local_x.min(256 - crop_size);
        let local_y = local_y.min(256 - crop_size);
        image = image.crop_imm(local_x, local_y, crop_size, crop_size);
        image = image.resize_exact(256, 256, image::imageops::FilterType::Lanczos3);

        let mut png = Cursor::new(Vec::new());
        if image.write_to(&mut png, image::ImageFormat::Png).is_ok() {
            return Ok(Some(png.into_inner()));
        }
    }

    Ok(None)
}

fn preload_coords((z, x, y): (u32, u32, u32)) -> Vec<(u32, u32, u32)> {
    let mut coords = Vec::with_capacity(13);
    if z < 30 {
        for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
            coords.push((z + 1, x * 2 + dx, y * 2 + dy));
        }
    }
    for (dx, dy) in [
        (-1, 0),
        (0, -1),
        (1, 0),
        (0, 1),
        (-1, -1),
        (1, -1),
        (-1, 1),
        (1, 1),
    ] {
        let neighbor_x = i64::from(x) + dx;
        let neighbor_y = i64::from(y) + dy;
        if neighbor_x >= 0
            && neighbor_y >= 0
            && validate_tile(z, neighbor_x as u32, neighbor_y as u32)
        {
            coords.push((z, neighbor_x as u32, neighbor_y as u32));
        }
    }
    if z > 0 {
        coords.push((z - 1, x / 2, y / 2));
    }
    coords
}

fn schedule_tile_preload(
    state: &AppState,
    dataset_label: &str,
    files: &[String],
    center: (u32, u32, u32),
) {
    let state = state.clone();
    let dataset_label = dataset_label.to_owned();
    let files = files.to_vec();
    tokio::spawn(async move {
        tokio::task::yield_now().await;
        let stamps: Vec<String> = files
            .iter()
            .filter_map(|filename| {
                state
                    .mbtiles
                    .path_for(filename)
                    .ok()
                    .map(|path| source_stamp(filename, &path))
            })
            .collect();
        for (z, x, y) in preload_coords(center) {
            let key = preload_key(&dataset_label, z, x, y, &stamps);
            let Ok(queue_slot) = state.tile_preloader.reserve(&key) else {
                continue;
            };
            let worker_state = state.clone();
            let worker_label = dataset_label.clone();
            let worker_files = files.clone();
            tokio::spawn(async move {
                let _worker = worker_state.tile_preloader.worker().await;
                let result = preload_tile(&worker_state, &worker_files, (z, x, y)).await;
                worker_state.tile_preloader.release(&key);
                drop(queue_slot);
                if let Err(error) = result {
                    tracing::debug!(%error, dataset = worker_label, z, x, y, "tile preload failed");
                }
            });
        }
    });
}

async fn preload_tile(
    state: &AppState,
    files: &[String],
    (z, x, y): (u32, u32, u32),
) -> AppResult<()> {
    let tms_y = xyz_to_tms_y(z, y);
    for filename in files {
        let Some((_, data)) = state.mbtiles.tile(filename, z, x, tms_y).await? else {
            continue;
        };
        if data.is_some_and(|data| !data.is_empty()) {
            return Ok(());
        }
    }
    Ok(())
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
        let response = finish_tile(state, ip, headers, dataset_label, filename, z, data, false);
        schedule_tile_preload(state, dataset_label, files, (z, x, y));
        return Ok(response);
    }
    if let Some(data) = raster_fallback(state, files, z, x, y).await? {
        let response = finish_tile(
            state,
            ip,
            headers,
            dataset_label,
            files.first().map(String::as_str).unwrap_or_default(),
            z,
            data,
            true,
        );
        schedule_tile_preload(state, dataset_label, files, (z, x, y));
        return Ok(response);
    }
    if any_file {
        Ok(empty_tile_response())
    } else {
        Ok(tile_not_found_response("tileset not found"))
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_tile(
    state: &AppState,
    ip: std::net::IpAddr,
    headers: &HeaderMap,
    dataset_label: &str,
    filename: &str,
    z: u32,
    data: Vec<u8>,
    generated: bool,
) -> Response {
    let (response, bytes) = tile_response_with(data, headers, generated);
    let status = response.status().as_u16();
    let now = now_ms();
    state.tile_quota.record(ip, bytes, now);
    state.logs.send(LogEvent::Tile {
        dataset_id: dataset_label.to_owned(),
        filename: filename.to_owned(),
        ip: ip.to_string(),
        bytes,
        status,
        zoom: z,
        user_agent: user_agent(headers),
        referer: referer(headers),
        ts: now,
    });
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preload_prioritizes_children_then_center_and_parent() {
        let coords = preload_coords((12, 100, 80));
        assert_eq!(
            coords[0..4],
            [
                (13, 200, 160),
                (13, 201, 160),
                (13, 200, 161),
                (13, 201, 161)
            ]
        );
        assert_eq!(coords[4], (12, 99, 80));
        assert_eq!(coords[12], (11, 50, 40));
        assert!(coords.iter().all(|&(z, x, y)| validate_tile(z, x, y)));
    }

    #[test]
    fn preload_stays_inside_zoom_bounds_at_viewport_edges() {
        let coords = preload_coords((2, 0, 0));
        assert!(coords.iter().all(|&(z, x, y)| validate_tile(z, x, y)));
        assert!(coords.iter().all(|&(z, x, y)| (z, x, y) != (2, 0, 0)));
    }
}
