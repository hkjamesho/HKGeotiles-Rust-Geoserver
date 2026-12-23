use std::io::Cursor;

use axum::{
    extract::{Path, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
};

use crate::{
    error::{AppError, AppResult},
    logwriter::LogEvent,
    mbtiles::{TileFormat, empty_tile_response, tile_not_found_response, tile_response_with},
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
        if !crate::routes::datasets::is_published_mbtiles_file(&state, &filename).await? {
            return Ok(tile_not_found_response("tileset not found"));
        }
        enforce_quota(&state, QuotaScope::Tile, ip)?;
        serve_from_files(
            &state,
            ip,
            &headers,
            &format!("file:{filename}"),
            std::slice::from_ref(&filename),
            (z, x, y),
            false,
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
    let covered = runtime.segments_for(z).next().is_some();
    let has_parent = runtime.segments.iter().any(|segment| segment.zoom_max < z);
    if !covered && !has_parent {
        return Ok(tile_not_found_response(
            "zoom level not available for this dataset",
        ));
    }
    let mut files: Vec<String> = if covered {
        runtime
            .segments_for(z)
            .map(|segment| segment.filename.clone())
            .collect()
    } else {
        let mut parents: Vec<_> = runtime
            .segments
            .iter()
            .filter(|segment| segment.zoom_max < z)
            .collect();
        parents.sort_by_key(|segment| std::cmp::Reverse(segment.zoom_max));
        parents
            .into_iter()
            .map(|segment| segment.filename.clone())
            .collect()
    };
    for segment in &runtime.segments {
        if !files.contains(&segment.filename) {
            files.push(segment.filename.clone());
        }
    }
    serve_from_files(
        state,
        ip,
        headers,
        dataset_id,
        &files,
        (z, x, y),
        require_wmts,
    )
    .await
}

/// Resample a stored PNG or JPEG parent when `z/x/y` is past the tiles that exist.
/// WebP is included only on the WMTS path. Vector tiles are left untouched.
pub async fn overzoom_raster_tile(
    state: &AppState,
    files: &[String],
    z: u32,
    x: u32,
    y: u32,
) -> AppResult<Option<Vec<u8>>> {
    overzoom_from_parents(state, files, z, x, y, false).await
}

async fn overzoom_from_parents(
    state: &AppState,
    files: &[String],
    z: u32,
    x: u32,
    y: u32,
    allow_webp: bool,
) -> AppResult<Option<Vec<u8>>> {
    let mut candidates = Vec::new();
    for filename in files {
        let Some(extents) = state.mbtiles.zoom_extents(filename).await? else {
            continue;
        };
        for extent in extents.into_iter().filter(|extent| extent.zoom < z) {
            let shift = z - extent.zoom;
            if shift == 0 || shift > 24 {
                continue;
            }
            let fallback_x = x >> shift;
            let fallback_y = y >> shift;
            if extent.min_col <= fallback_x
                && fallback_x <= extent.max_col
                && extent.min_row <= fallback_y
                && fallback_y <= extent.max_row
            {
                candidates.push((extent.zoom, filename.clone(), fallback_x, fallback_y));
            }
        }
    }
    candidates.sort_by_key(|(zoom, _, _, _)| std::cmp::Reverse(*zoom));
    candidates.dedup_by(|left, right| left.0 == right.0 && left.2 == right.2 && left.3 == right.3);
    candidates.truncate(4);

    for (fallback_z, filename, fallback_x, fallback_y) in candidates {
        let shift = z - fallback_z;
        let fallback_tms_y = xyz_to_tms_y(fallback_z, fallback_y);
        let Some((_, data)) = state
            .mbtiles
            .tile(&filename, fallback_z, fallback_x, fallback_tms_y)
            .await?
        else {
            continue;
        };
        let Some(data) = data.filter(|d| is_overzoom_source(d, allow_webp)) else {
            continue;
        };
        let Some(tile) = resample_parent(&data, shift, x, y, allow_webp) else {
            continue;
        };
        return Ok(Some(tile));
    }
    Ok(None)
}

fn is_overzoom_source(data: &[u8], allow_webp: bool) -> bool {
    match TileFormat::detect(data) {
        TileFormat::Png | TileFormat::Jpeg => true,
        TileFormat::Webp => allow_webp,
        _ => false,
    }
}

/// Crop the child quadrant out of a parent tile and scale it back to 256px.
/// PNG and JPEG parents are returned as PNG. WebP parents stay WebP.
pub fn resample_parent_png(data: &[u8], shift: u32, child_x: u32, child_y: u32) -> Option<Vec<u8>> {
    resample_parent(data, shift, child_x, child_y, false)
}

fn resample_parent(
    data: &[u8],
    shift: u32,
    child_x: u32,
    child_y: u32,
    allow_webp: bool,
) -> Option<Vec<u8>> {
    if shift == 0 || shift > 24 || !is_overzoom_source(data, allow_webp) {
        return None;
    }
    let image = image::load_from_memory(data).ok()?;
    let scale = 1u32 << shift;
    let width = image.width();
    let height = image.height();
    if width == 0 || height == 0 {
        return None;
    }
    let crop_w = (width / scale).max(1).min(width);
    let crop_h = (height / scale).max(1).min(height);
    let local_x =
        ((u64::from(child_x) % u64::from(scale)) * u64::from(width) / u64::from(scale)) as u32;
    let local_y =
        ((u64::from(child_y) % u64::from(scale)) * u64::from(height) / u64::from(scale)) as u32;
    let local_x = local_x.min(width - crop_w);
    let local_y = local_y.min(height - crop_h);
    let cropped = image
        .crop_imm(local_x, local_y, crop_w, crop_h)
        .resize_exact(256, 256, image::imageops::FilterType::Triangle);
    let format = if matches!(TileFormat::detect(data), TileFormat::Webp) {
        image::ImageFormat::WebP
    } else {
        image::ImageFormat::Png
    };
    let mut encoded = Cursor::new(Vec::new());
    cropped.write_to(&mut encoded, format).ok()?;
    Some(encoded.into_inner())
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
    allow_webp: bool,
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
    if let Some(data) = overzoom_from_parents(state, files, z, x, y, allow_webp).await? {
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

    #[test]
    fn overzoom_crops_the_requested_child_quadrant() {
        let mut parent = image::RgbaImage::new(2, 2);
        parent.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
        parent.put_pixel(1, 0, image::Rgba([0, 255, 0, 255]));
        parent.put_pixel(0, 1, image::Rgba([0, 0, 255, 255]));
        parent.put_pixel(1, 1, image::Rgba([255, 255, 255, 255]));
        let mut encoded = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(parent)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        let png = encoded.into_inner();

        let northwest = image::load_from_memory(&resample_parent_png(&png, 1, 0, 0).unwrap())
            .unwrap()
            .to_rgba8();
        let southeast = image::load_from_memory(&resample_parent_png(&png, 1, 1, 1).unwrap())
            .unwrap()
            .to_rgba8();
        assert_eq!(*northwest.get_pixel(0, 0), image::Rgba([255, 0, 0, 255]));
        assert_eq!(
            *southeast.get_pixel(0, 0),
            image::Rgba([255, 255, 255, 255])
        );
        assert!(resample_parent_png(&[0x1A, 0x02], 1, 0, 0).is_none());
    }

    #[test]
    fn wmts_overzoom_keeps_webp_format_and_quadrant() {
        let mut parent = image::RgbaImage::new(2, 2);
        parent.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
        parent.put_pixel(1, 1, image::Rgba([255, 255, 255, 255]));
        let mut encoded = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(parent)
            .write_to(&mut encoded, image::ImageFormat::WebP)
            .unwrap();
        let webp = encoded.into_inner();

        assert!(resample_parent(&webp, 1, 0, 0, false).is_none());
        let child = resample_parent(&webp, 1, 0, 0, true).unwrap();
        assert_eq!(TileFormat::detect(&child), TileFormat::Webp);
        let pixels = image::load_from_memory(&child).unwrap().to_rgba8();
        assert_eq!(*pixels.get_pixel(0, 0), image::Rgba([255, 0, 0, 255]));
    }
}
