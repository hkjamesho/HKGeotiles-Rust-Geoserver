use std::path::Path;

use axum::{
    Json,
    extract::{Query, State},
};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{body_id, dir_size, flag, valid_id};
use crate::{
    catalog::{Segment, load_segments},
    error::{AppError, AppResult},
    routes::{
        JsonBody,
        datasets::{Dataset, list_mbtiles_files, query_datasets},
    },
    state::AppState,
    util::{is_valid_id, is_valid_mbtiles_filename, sql_ts},
};

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SegmentInfo {
    #[serde(flatten)]
    segment: Segment,
    file_exists: bool,
    file_size: u64,
    tile_count: i64,
    created_at: Option<String>,
}

fn segment_rows(conn: &Connection, dir: &Path, dataset_id: &str) -> AppResult<Vec<SegmentInfo>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, mbtiles_filename, zoom_min, zoom_max, tile_count, created_at
         FROM dataset_mbtiles WHERE dataset_id = ?1 ORDER BY zoom_min, zoom_max",
    )?;
    let rows = stmt.query_map([dataset_id], |row| {
        Ok((
            Segment {
                id: row.get(0)?,
                filename: row.get(1)?,
                zoom_min: row.get::<_, i64>(2)?.clamp(0, 30) as u32,
                zoom_max: row.get::<_, i64>(3)?.clamp(0, 30) as u32,
            },
            row.get::<_, i64>(4)?,
            row.get::<_, Option<String>>(5)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (segment, tile_count, created_at) = row?;
        let metadata = is_valid_mbtiles_filename(&segment.filename)
            .then(|| std::fs::metadata(dir.join(&segment.filename)).ok())
            .flatten()
            .filter(|m| m.is_file());
        out.push(SegmentInfo {
            file_exists: metadata.is_some(),
            file_size: metadata.map(|m| m.len()).unwrap_or(0),
            segment,
            tile_count,
            created_at,
        });
    }
    Ok(out)
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct DatasetWithSegments {
    #[serde(flatten)]
    dataset: Dataset,
    segments: Vec<SegmentInfo>,
    total_bytes: u64,
}

pub async fn list(State(state): State<AppState>) -> AppResult<Json<Vec<Value>>> {
    let dir = state.config.storage.mbtiles_dir.clone();
    let rows = state
        .db
        .call(move |conn| {
            let datasets = query_datasets(
                conn,
                "WHERE source_type = 'mbtiles'
                   OR EXISTS (SELECT 1 FROM dataset_mbtiles m WHERE m.dataset_id = datasets.id)
                 ORDER BY sort_order, name_en COLLATE NOCASE",
            )?;
            datasets
                .into_iter()
                .map(|dataset| {
                    let segments = segment_rows(conn, &dir, &dataset.id)?;
                    let total_bytes = segments.iter().map(|s| s.file_size).sum();
                    Ok(DatasetWithSegments {
                        dataset,
                        segments,
                        total_bytes,
                    })
                })
                .collect::<AppResult<Vec<_>>>()
        })
        .await?;
    let rows = rows
        .into_iter()
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Json(rows))
}

fn referenced(conn: &Connection, filename: &str) -> AppResult<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM dataset_mbtiles WHERE mbtiles_filename = ?1
             UNION ALL SELECT 1 FROM datasets WHERE mbtiles_filename = ?1 LIMIT 1",
            [filename],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

fn referenced_files(conn: &Connection) -> AppResult<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT mbtiles_filename FROM dataset_mbtiles
         UNION SELECT mbtiles_filename FROM datasets
         WHERE mbtiles_filename IS NOT NULL AND mbtiles_filename != ''",
    )?;
    Ok(stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<_, _>>()?)
}

/// Evict open handles before removing the file, including SQLite sidecars.
pub async fn delete_mbtiles_file(state: &AppState, filename: &str) -> AppResult<bool> {
    let path = state.mbtiles.path_for(filename)?;
    state.mbtiles.evict(filename);
    tokio::task::spawn_blocking(move || {
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar = path.as_os_str().to_owned();
            sidecar.push(suffix);
            match std::fs::remove_file(sidecar) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(AppError::from(error)),
            }
        }
        match std::fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(AppError::from(error)),
        }
    })
    .await?
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveQuery {
    id: Option<String>,
    delete_files: Option<String>,
}

pub async fn remove(
    State(state): State<AppState>,
    Query(query): Query<RemoveQuery>,
) -> AppResult<Json<Value>> {
    let id = valid_id(query.id)?;
    let delete_files = flag(query.delete_files.as_deref(), true);
    let key = id.clone();
    let (found, files) = state
        .db
        .call(move |conn| {
            let tx = conn.transaction()?;
            let files = {
                let mut stmt = tx.prepare(
                    "SELECT mbtiles_filename FROM dataset_mbtiles WHERE dataset_id = ?1
                     UNION SELECT mbtiles_filename FROM datasets
                     WHERE id = ?1 AND mbtiles_filename IS NOT NULL",
                )?;
                stmt.query_map([&key], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?
            };
            tx.execute("DELETE FROM dataset_mbtiles WHERE dataset_id = ?1", [&key])?;
            let found = tx.execute("DELETE FROM datasets WHERE id = ?1", [&key])? > 0;
            let mut unreferenced = Vec::new();
            for filename in files {
                if is_valid_mbtiles_filename(&filename) && !referenced(&tx, &filename)? {
                    unreferenced.push(filename);
                }
            }
            tx.commit()?;
            Ok((found, unreferenced))
        })
        .await?;
    if !found {
        return Err(AppError::not_found(format!("dataset {id} not found")));
    }
    state.catalog.invalidate(&id);
    let mut deleted = Vec::new();
    for filename in files {
        if delete_files {
            if delete_mbtiles_file(&state, &filename).await? {
                deleted.push(filename);
            }
        } else {
            state.mbtiles.evict(&filename);
        }
    }
    Ok(Json(json!({"ok": true, "id": id, "deletedFiles": deleted})))
}

pub async fn update(
    State(state): State<AppState>,
    JsonBody(body): JsonBody<Map<String, Value>>,
) -> AppResult<Json<Value>> {
    super::datasets::update_existing(&state, body).await
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ChunkDir {
    upload_id: String,
    size_bytes: u64,
    parts: usize,
    modified: Option<String>,
}

fn chunk_dirs(dir: &Path) -> Vec<ChunkDir> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<_> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| {
            let path = entry.path();
            let parts = std::fs::read_dir(&path)
                .map(|entries| {
                    entries
                        .flatten()
                        .filter(|part| part.file_name().to_string_lossy().ends_with(".part"))
                        .count()
                })
                .unwrap_or(0);
            ChunkDir {
                upload_id: entry.file_name().to_string_lossy().into_owned(),
                size_bytes: dir_size(&path),
                parts,
                modified: entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| sql_ts(d.as_millis() as u64)),
            }
        })
        .collect();
    dirs.sort_by(|a, b| a.upload_id.cmp(&b.upload_id));
    dirs
}

pub async fn orphans(State(state): State<AppState>) -> AppResult<Json<Value>> {
    let refs = state.db.call(|conn| referenced_files(conn)).await?;
    let mbtiles_dir = state.config.storage.mbtiles_dir.clone();
    let chunks_dir = state.config.storage.chunks_dir();
    let (files, chunks) = tokio::task::spawn_blocking(move || {
        Ok::<_, AppError>((list_mbtiles_files(&mbtiles_dir)?, chunk_dirs(&chunks_dir)))
    })
    .await??;
    let files: Vec<_> = files
        .into_iter()
        .filter(|file| !refs.contains(&file.filename))
        .collect();
    let total_bytes: u64 = files.iter().map(|file| file.size_bytes).sum();
    Ok(Json(
        json!({"files": files, "totalBytes": total_bytes, "chunkDirs": chunks}),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrphanQuery {
    filename: Option<String>,
    upload_id: Option<String>,
}

pub async fn delete_orphans(
    State(state): State<AppState>,
    Query(query): Query<OrphanQuery>,
) -> AppResult<Json<Value>> {
    let refs = state.db.call(|conn| referenced_files(conn)).await?;
    let chunks_root = state.config.storage.chunks_dir();
    let mut deleted_files = Vec::new();
    let mut deleted_chunks = Vec::new();

    if let Some(upload_id) = query.upload_id {
        let upload_id = valid_id(Some(upload_id))?;
        let _claim = state.claim_uploads(&[format!("upload:{upload_id}")])?;
        let dir = chunks_root.join(&upload_id);
        if !dir.is_dir() {
            return Err(AppError::not_found("upload not found"));
        }
        tokio::fs::remove_dir_all(dir).await?;
        deleted_chunks.push(upload_id);
    } else if let Some(filename) = query.filename {
        if !is_valid_mbtiles_filename(&filename) {
            return Err(AppError::bad_request("invalid filename"));
        }
        if refs.contains(&filename) {
            return Err(AppError::conflict(format!(
                "{filename} is used by a dataset"
            )));
        }
        let _claim = state.claim_uploads(&[format!("file:{filename}")])?;
        if !delete_mbtiles_file(&state, &filename).await? {
            return Err(AppError::not_found(format!("{filename} not found")));
        }
        deleted_files.push(filename);
    } else {
        let dir = state.config.storage.mbtiles_dir.clone();
        let files = tokio::task::spawn_blocking(move || list_mbtiles_files(&dir)).await??;
        for file in files {
            if refs.contains(&file.filename) {
                continue;
            }
            let Ok(_claim) = state.claim_uploads(&[format!("file:{}", file.filename)]) else {
                continue;
            };
            if delete_mbtiles_file(&state, &file.filename).await? {
                deleted_files.push(file.filename);
            }
        }
        let root = chunks_root.clone();
        for chunk in tokio::task::spawn_blocking(move || chunk_dirs(&root)).await? {
            if !is_valid_id(&chunk.upload_id) {
                continue;
            }
            let Ok(_claim) = state.claim_uploads(&[format!("upload:{}", chunk.upload_id)]) else {
                continue;
            };
            match tokio::fs::remove_dir_all(chunks_root.join(&chunk.upload_id)).await {
                Ok(()) => deleted_chunks.push(chunk.upload_id),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(Json(
        json!({"ok": true, "deletedFiles": deleted_files, "deletedChunkDirs": deleted_chunks}),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SegmentsQuery {
    dataset_id: Option<String>,
    id: Option<String>,
}

pub async fn segments(
    State(state): State<AppState>,
    Query(query): Query<SegmentsQuery>,
) -> AppResult<Json<Value>> {
    let dataset_id = valid_id(query.dataset_id.or(query.id))?;
    let dir = state.config.storage.mbtiles_dir.clone();
    let id = dataset_id.clone();
    let segments = state
        .db
        .call(move |conn| segment_rows(conn, &dir, &id))
        .await?;
    Ok(Json(json!({"datasetId": dataset_id, "segments": segments})))
}

pub(super) fn sync_dataset_zoom(conn: &Connection, dataset_id: &str) -> AppResult<()> {
    let segments = load_segments(conn, dataset_id)?;
    if let (Some(min), Some(max)) = (
        segments.iter().map(|s| s.zoom_min).min(),
        segments.iter().map(|s| s.zoom_max).max(),
    ) {
        conn.execute(
            "UPDATE datasets SET zoom_min = ?2, zoom_max = ?3, updated_at = datetime('now') WHERE id = ?1",
            rusqlite::params![dataset_id, min, max],
        )?;
    }
    Ok(())
}

fn optional_zoom(body: &Map<String, Value>, keys: &[&str]) -> AppResult<Option<u32>> {
    let Some(value) = keys.iter().find_map(|key| body.get(*key)) else {
        return Ok(None);
    };
    let zoom = match value {
        Value::Number(number) => number.as_u64(),
        Value::String(value) => value.trim().parse().ok(),
        _ => None,
    };
    match zoom {
        Some(zoom) if zoom <= 30 => Ok(Some(zoom as u32)),
        _ => Err(AppError::bad_request(
            "zoom levels must be integers between 0 and 30",
        )),
    }
}

pub async fn update_segment(
    State(state): State<AppState>,
    JsonBody(body): JsonBody<Map<String, Value>>,
) -> AppResult<Json<Value>> {
    let id = body_id(&body, &["id", "segmentId"])?;
    let min = optional_zoom(&body, &["zoomMin", "zoom_min"])?;
    let max = optional_zoom(&body, &["zoomMax", "zoom_max"])?;
    if min.is_none() && max.is_none() {
        return Err(AppError::bad_request("zoomMin or zoomMax is required"));
    }
    let dataset_id = state
        .db
        .call(move |conn| {
            let tx = conn.transaction()?;
            let row: Option<(String, u32, u32)> = tx
                .query_row(
                    "SELECT dataset_id, zoom_min, zoom_max FROM dataset_mbtiles WHERE id = ?1",
                    [&id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let (dataset_id, old_min, old_max) =
                row.ok_or_else(|| AppError::not_found("segment not found"))?;
            let min = min.unwrap_or(old_min);
            let max = max.unwrap_or(old_max);
            if min > max {
                return Err(AppError::bad_request("zoomMin must not exceed zoomMax"));
            }
            tx.execute(
                "UPDATE dataset_mbtiles SET zoom_min = ?2, zoom_max = ?3 WHERE id = ?1",
                rusqlite::params![id, min, max],
            )?;
            sync_dataset_zoom(&tx, &dataset_id)?;
            tx.commit()?;
            Ok(dataset_id)
        })
        .await?;
    state.catalog.invalidate(&dataset_id);
    Ok(Json(json!({"ok": true, "datasetId": dataset_id})))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteSegmentQuery {
    id: Option<String>,
    delete_file: Option<String>,
}

pub async fn delete_segment(
    State(state): State<AppState>,
    Query(query): Query<DeleteSegmentQuery>,
) -> AppResult<Json<Value>> {
    let id = valid_id(query.id)?;
    let delete_file = flag(query.delete_file.as_deref(), true);
    let (dataset_id, filename, still_used) = state
        .db
        .call(move |conn| {
            let tx = conn.transaction()?;
            let row: Option<(String, String)> = tx
                .query_row(
                    "SELECT dataset_id, mbtiles_filename FROM dataset_mbtiles WHERE id = ?1",
                    [&id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let (dataset_id, filename) =
                row.ok_or_else(|| AppError::not_found("segment not found"))?;
            tx.execute("DELETE FROM dataset_mbtiles WHERE id = ?1", [&id])?;
            tx.execute(
            "UPDATE datasets SET mbtiles_filename = NULL WHERE id = ?1 AND mbtiles_filename = ?2",
            [&dataset_id, &filename],
        )?;
            sync_dataset_zoom(&tx, &dataset_id)?;
            let still_used = referenced(&tx, &filename)?;
            tx.commit()?;
            Ok((dataset_id, filename, still_used))
        })
        .await?;
    state.catalog.invalidate(&dataset_id);
    let file_deleted = if delete_file && !still_used && is_valid_mbtiles_filename(&filename) {
        delete_mbtiles_file(&state, &filename).await?
    } else {
        state.mbtiles.evict(&filename);
        false
    };
    Ok(Json(
        json!({"ok": true, "datasetId": dataset_id, "filename": filename, "fileDeleted": file_deleted}),
    ))
}

pub async fn disk_usage(State(state): State<AppState>) -> AppResult<Json<Value>> {
    let storage = state.config.storage.clone();
    let value = tokio::task::spawn_blocking(move || {
        let files = list_mbtiles_files(&storage.mbtiles_dir)?;
        let chunks = storage.chunks_dir();
        let db_path = storage.db_path.clone().into_os_string();
        let db_size = {
            let mut total = std::fs::metadata(&storage.db_path).map(|m| m.len()).unwrap_or(0);
            for suffix in ["-wal", "-shm"] {
                let mut sidecar = db_path.clone();
                sidecar.push(suffix);
                total += std::fs::metadata(sidecar).map(|m| m.len()).unwrap_or(0);
            }
            total
        };
        let fs_info = |path: &Path| json!({
            "path": path.display().to_string(),
            "availableBytes": fs4::available_space(path).ok(),
            "totalBytes": fs4::total_space(path).ok()
        });
        Ok::<_, AppError>(json!({
            "mbtiles": {
                "path": storage.mbtiles_dir.display().to_string(),
                "bytes": files.iter().map(|f| f.size_bytes).sum::<u64>(),
                "fileCount": files.len()
            },
            "geojson": {"path": storage.geojson_dir.display().to_string(), "bytes": dir_size(&storage.geojson_dir)},
            "chunks": {"path": chunks.display().to_string(), "bytes": dir_size(&chunks)},
            "database": {"path": storage.db_path.display().to_string(), "bytes": db_size},
            "filesystems": {"mbtiles": fs_info(&storage.mbtiles_dir), "geojson": fs_info(&storage.geojson_dir)}
        }))
    }).await??;
    Ok(Json(value))
}
