use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use axum::{
    Json,
    body::Bytes,
    extract::{Multipart, Query, State},
    http::HeaderMap,
};
use rusqlite::{OptionalExtension, types::Value as SqlValue};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use super::valid_id;
use crate::{
    error::{AppError, AppResult},
    mbtiles::inspect_and_normalize,
    routes::{JsonBody, datasets::get_dataset},
    state::AppState,
    util::is_valid_mbtiles_filename,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadQuery {
    upload_id: Option<String>,
    chunk_index: Option<u32>,
    total_chunks: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadSpec {
    filename: String,
    dataset_id: String,
    zoom_min: Option<u32>,
    zoom_max: Option<u32>,
    overwrite: Option<bool>,
}

fn validate_filename(filename: &str) -> AppResult<()> {
    if !is_valid_mbtiles_filename(filename) {
        return Err(AppError::bad_request(
            "filename must be a safe .mbtiles filename",
        ));
    }
    Ok(())
}

fn validate_zoom(min: Option<u32>, max: Option<u32>) -> AppResult<()> {
    if min.is_some_and(|z| z > 30) || max.is_some_and(|z| z > 30) {
        return Err(AppError::bad_request(
            "zoom levels must be between 0 and 30",
        ));
    }
    if min.zip(max).is_some_and(|(min, max)| min > max) {
        return Err(AppError::bad_request("zoomMin must not exceed zoomMax"));
    }
    Ok(())
}

fn temp_path(dir: &Path) -> PathBuf {
    dir.join(format!(".upload-{}.tmp", uuid::Uuid::new_v4()))
}

async fn write_multipart_file(
    mut multipart: Multipart,
    dir: &Path,
) -> AppResult<(PathBuf, String, HashMap<String, String>)> {
    let mut created = None;
    let result = async {
        let mut path = None;
        let mut filename = None;
        let mut fields = HashMap::new();
        while let Some(field) = multipart
            .next_field()
            .await
            .map_err(|e| AppError::bad_request(format!("invalid multipart upload: {e}")))?
        {
            let name = field.name().unwrap_or_default().to_owned();
            if name == "file" {
                if path.is_some() {
                    return Err(AppError::bad_request(
                        "only one multipart `file` field is allowed",
                    ));
                }
                filename = field.file_name().map(str::to_owned);
                let target = temp_path(dir);
                created = Some(target.clone());
                let mut output = tokio::fs::File::create(&target).await?;
                let mut field = field;
                while let Some(chunk) = field
                    .chunk()
                    .await
                    .map_err(|e| AppError::bad_request(format!("cannot read upload: {e}")))?
                {
                    output.write_all(&chunk).await?;
                }
                output.sync_all().await?;
                path = Some(target);
            } else {
                let value = field
                    .text()
                    .await
                    .map_err(|e| AppError::bad_request(format!("invalid upload field: {e}")))?;
                fields.insert(name, value);
            }
        }
        let path =
            path.ok_or_else(|| AppError::bad_request("multipart field `file` is required"))?;
        let filename = filename.unwrap_or_default();
        Ok((path, filename, fields))
    }
    .await;
    if result.is_err()
        && let Some(path) = created
        && let Err(error) = tokio::fs::remove_file(path).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(%error, "failed to remove partial multipart upload");
    }
    result
}

pub async fn single(State(state): State<AppState>, multipart: Multipart) -> AppResult<Json<Value>> {
    let dir = state.config.storage.mbtiles_dir.clone();
    let (temp, original_filename, fields) = write_multipart_file(multipart, &dir).await?;
    let spec = (|| {
        let field_u32 = |key: &str| -> AppResult<Option<u32>> {
            fields
                .get(key)
                .filter(|value| !value.trim().is_empty())
                .map(|value| {
                    value.trim().parse::<u32>().map_err(|_| {
                        AppError::bad_request(format!("{key} must be a non-negative integer"))
                    })
                })
                .transpose()
        };
        Ok::<_, AppError>(UploadSpec {
            filename: fields.get("filename").cloned().unwrap_or(original_filename),
            dataset_id: fields.get("datasetId").cloned().unwrap_or_default(),
            zoom_min: field_u32("zoomMin")?,
            zoom_max: field_u32("zoomMax")?,
            overwrite: Some(
                fields
                    .get("overwrite")
                    .is_some_and(|value| matches!(value.as_str(), "true" | "1")),
            ),
        })
    })();
    let spec = match spec {
        Ok(spec) => spec,
        Err(error) => {
            let _ = tokio::fs::remove_file(&temp).await;
            return Err(error);
        }
    };
    let result = finish_upload(&state, temp.clone(), spec);
    match result.await {
        Ok(value) => Ok(Json(value)),
        Err(error) => {
            let _ = tokio::fs::remove_file(temp).await;
            Err(error)
        }
    }
}

/// Store one raw binary chunk. Query parameters identify the upload, chunk index and total count.
pub async fn chunk(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<UploadQuery>,
    body: Bytes,
) -> AppResult<Json<Value>> {
    let upload_id = valid_id(query.upload_id)?;
    let index = query
        .chunk_index
        .ok_or_else(|| AppError::bad_request("chunkIndex is required"))?;
    let total = query
        .total_chunks
        .ok_or_else(|| AppError::bad_request("totalChunks is required"))?;
    if total == 0 || total > state.config.upload.max_total_chunks || index >= total {
        return Err(AppError::bad_request("invalid chunkIndex or totalChunks"));
    }
    if body.is_empty() || body.len() as u64 > state.config.upload.max_chunk_bytes() {
        return Err(AppError::PayloadTooLarge(
            "chunk size is empty or exceeds the configured limit".to_owned(),
        ));
    }
    let root = state.config.storage.chunks_dir().join(&upload_id);
    let _claim = state.claim_uploads(&[format!("upload:{upload_id}")])?;
    tokio::fs::create_dir_all(&root).await?;
    let total_path = root.join("total");
    if let Ok(existing) = tokio::fs::read_to_string(&total_path).await
        && existing.trim() != total.to_string()
    {
        return Err(AppError::conflict(
            "totalChunks does not match the existing upload",
        ));
    }
    let temp = root.join(format!(".{index}.part.tmp"));
    let mut file = tokio::fs::File::create(&temp).await?;
    file.write_all(&body).await?;
    file.sync_all().await?;
    let part = root.join(format!("{index}.part"));
    if tokio::fs::try_exists(&part).await? {
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(AppError::conflict(format!(
            "chunk {index} has already been uploaded"
        )));
    }
    tokio::fs::rename(temp, part).await?;
    tokio::fs::write(total_path, total.to_string()).await?;
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream");
    Ok(Json(json!({
        "ok": true,
        "uploadId": upload_id,
        "chunkIndex": index,
        "totalChunks": total,
        "bytes": body.len(),
        "contentType": content_type,
    })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChunkStatusQuery {
    upload_id: Option<String>,
}

pub async fn chunk_status(
    State(state): State<AppState>,
    Query(query): Query<ChunkStatusQuery>,
) -> AppResult<Json<Value>> {
    let upload_id = valid_id(query.upload_id)?;
    let root = state.config.storage.chunks_dir().join(&upload_id);
    let total = tokio::fs::read_to_string(root.join("total"))
        .await
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok());
    let mut chunks = Vec::new();
    if let Ok(mut entries) = tokio::fs::read_dir(&root).await {
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(index) = name
                .strip_suffix(".part")
                .and_then(|s| s.parse::<u32>().ok())
            {
                let bytes = entry.metadata().await.map(|m| m.len()).unwrap_or(0);
                chunks.push(json!({"index": index, "bytes": bytes}));
            }
        }
    }
    chunks.sort_by_key(|v| v["index"].as_u64().unwrap_or(u64::MAX));
    Ok(Json(
        json!({"uploadId": upload_id, "totalChunks": total, "chunks": chunks}),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelQuery {
    upload_id: Option<String>,
}

pub async fn cancel(
    State(state): State<AppState>,
    Query(query): Query<CancelQuery>,
) -> AppResult<Json<Value>> {
    let upload_id = valid_id(query.upload_id)?;
    let _claim = state.claim_uploads(&[format!("upload:{upload_id}")])?;
    let dir = state.config.storage.chunks_dir().join(&upload_id);
    match tokio::fs::remove_dir_all(&dir).await {
        Ok(()) => Ok(Json(json!({"ok": true, "uploadId": upload_id}))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(AppError::not_found("upload not found"))
        }
        Err(error) => Err(error.into()),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssembleBody {
    upload_id: String,
    filename: String,
    dataset_id: String,
    zoom_min: Option<u32>,
    zoom_max: Option<u32>,
    overwrite: Option<bool>,
}

pub async fn assemble(
    State(state): State<AppState>,
    JsonBody(body): JsonBody<AssembleBody>,
) -> AppResult<Json<Value>> {
    let upload_id = valid_id(Some(body.upload_id))?;
    let spec = UploadSpec {
        filename: body.filename,
        dataset_id: valid_id(Some(body.dataset_id))?,
        zoom_min: body.zoom_min,
        zoom_max: body.zoom_max,
        overwrite: body.overwrite,
    };
    validate_filename(&spec.filename)?;
    validate_zoom(spec.zoom_min, spec.zoom_max)?;
    let _claim = state.claim_uploads(&[format!("upload:{upload_id}")])?;
    let root = state.config.storage.chunks_dir().join(&upload_id);
    let total: u32 = tokio::fs::read_to_string(root.join("total"))
        .await
        .map_err(|_| AppError::not_found("upload has no chunk manifest"))?
        .trim()
        .parse()
        .map_err(|_| AppError::bad_request("invalid chunk manifest"))?;
    if total == 0 || total > state.config.upload.max_total_chunks {
        return Err(AppError::bad_request("invalid chunk count"));
    }
    let dir = state.config.storage.mbtiles_dir.clone();
    let temp = temp_path(&dir);
    let required_space: u64 = {
        let mut bytes = 0u64;
        for index in 0..total {
            let size = tokio::fs::metadata(root.join(format!("{index}.part")))
                .await
                .map_err(|_| AppError::bad_request(format!("chunk {index} is missing")))?
                .len();
            bytes = bytes.saturating_add(size);
        }
        bytes
    };
    if required_space > state.config.upload.max_single_upload_bytes {
        return Err(AppError::PayloadTooLarge(format!(
            "assembled upload is {} bytes; the configured maximum is {} bytes",
            required_space, state.config.upload.max_single_upload_bytes
        )));
    }
    let available = fs4::available_space(&dir).map_err(|error| {
        AppError::internal(format!("cannot determine free disk space: {error}"))
    })?;
    if available < required_space {
        return Err(AppError::ServiceUnavailable(
            "not enough free disk space to assemble this upload".to_owned(),
        ));
    }
    let assembly = async {
        let mut output = tokio::fs::File::create(&temp).await?;
        for index in 0..total {
            let part = root.join(format!("{index}.part"));
            let mut input = tokio::fs::File::open(&part)
                .await
                .map_err(|_| AppError::bad_request(format!("chunk {index} is missing")))?;
            tokio::io::copy(&mut input, &mut output).await?;
        }
        output.sync_all().await?;
        Ok::<(), AppError>(())
    }
    .await;
    if let Err(error) = assembly {
        if let Err(cleanup_error) = tokio::fs::remove_file(&temp).await
            && cleanup_error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%cleanup_error, "failed to remove partial MBTiles assembly");
        }
        return Err(error);
    }
    let result = finish_upload(&state, temp.clone(), spec).await;
    match result {
        Ok(value) => {
            if let Err(error) = tokio::fs::remove_dir_all(&root).await
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(%error, upload_id, "uploaded MBTiles but could not remove upload chunks");
            }
            Ok(Json(value))
        }
        Err(error) => {
            if let Err(cleanup_error) = tokio::fs::remove_file(temp).await
                && cleanup_error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(%cleanup_error, "failed to remove temporary MBTiles upload");
            }
            Err(error)
        }
    }
}

pub async fn config(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "chunkSizeBytes": state.config.upload.chunk_size_bytes,
        "maxChunkBytes": state.config.upload.max_chunk_bytes(),
        "maxSingleUploadBytes": state.config.upload.max_single_upload_bytes,
        "maxTotalChunks": state.config.upload.max_total_chunks,
    }))
}

async fn finish_upload(state: &AppState, temp: PathBuf, spec: UploadSpec) -> AppResult<Value> {
    validate_filename(&spec.filename)?;
    let dataset_id = if spec.dataset_id.is_empty() {
        let stem = Path::new(&spec.filename)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        valid_id(Some(stem.to_owned()))?
    } else {
        valid_id(Some(spec.dataset_id))?
    };
    validate_zoom(spec.zoom_min, spec.zoom_max)?;
    let file_claim = state.claim_uploads(&[format!("file:{}", spec.filename)])?;
    let destination = state.mbtiles.path_for(&spec.filename)?;
    if tokio::fs::try_exists(&destination).await? && !spec.overwrite.unwrap_or(false) {
        return Err(AppError::conflict("target MBTiles file already exists"));
    }
    let temp_for_inspect = temp.clone();
    let info =
        tokio::task::spawn_blocking(move || inspect_and_normalize(&temp_for_inspect)).await??;
    let min = spec.zoom_min.or(info.min_zoom.map(u32::from)).unwrap_or(0);
    let max = spec.zoom_max.or(info.max_zoom.map(u32::from)).unwrap_or(22);
    validate_zoom(Some(min), Some(max))?;

    let file_name = spec.filename.clone();
    let dataset_id_for_db = dataset_id.clone();
    let file_for_db = file_name.clone();
    let registered_to_other = state
        .db
        .call(move |conn| {
            let owner: Option<String> = conn
                .query_row(
                    "SELECT dataset_id FROM dataset_mbtiles WHERE mbtiles_filename = ?1
                     UNION SELECT id FROM datasets WHERE mbtiles_filename = ?1 LIMIT 1",
                    [&file_for_db],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(owner.is_some_and(|owner| owner != dataset_id_for_db))
        })
        .await?;
    if registered_to_other {
        return Err(AppError::conflict(
            "MBTiles filename is already registered to another dataset",
        ));
    }

    let file_size = tokio::fs::metadata(&temp).await?.len().min(i64::MAX as u64) as i64;
    let old_destination_exists = tokio::fs::try_exists(&destination).await?;
    let backup = old_destination_exists
        .then(|| temp_path(destination.parent().unwrap_or_else(|| Path::new("."))));
    state.evict_tileset(&file_name);
    if let Some(backup) = &backup {
        tokio::fs::rename(&destination, backup).await?;
    }
    if let Err(error) = tokio::fs::rename(&temp, &destination).await {
        if let Some(backup) = &backup
            && let Err(restore_error) = tokio::fs::rename(backup, &destination).await
        {
            tracing::error!(%restore_error, filename = %file_name, "failed to restore MBTiles backup");
        }
        return Err(error.into());
    }

    let dataset_id_db = dataset_id.clone();
    let filename_db = file_name.clone();
    let tile_count = info.tile_count;
    let format = info.meta.format.clone().unwrap_or_else(|| "pbf".to_owned());
    let dataset_result = state
        .db
        .call(move |conn| {
            let tx = conn.unchecked_transaction()?;
            if get_dataset(&tx, &dataset_id_db)?.is_none() {
                super::datasets::insert_dataset(
                    &tx,
                    &dataset_id_db,
                    &[
                        ("source_type", SqlValue::Text("mbtiles".to_owned())),
                        ("wmts_enabled", SqlValue::Integer(1)),
                        ("status", SqlValue::Text("available".to_owned())),
                        ("format", SqlValue::Text(format)),
                        ("zoom_min", SqlValue::Integer(min as i64)),
                        ("zoom_max", SqlValue::Integer(max as i64)),
                    ],
                )?;
            } else {
                tx.execute(
                    "UPDATE datasets SET source_type = 'mbtiles', wmts_enabled = 1,
                     status = 'available', updated_at = datetime('now') WHERE id = ?1",
                    [&dataset_id_db],
                )?;
            }
            tx.execute(
                "INSERT INTO dataset_mbtiles
                 (id, dataset_id, mbtiles_filename, zoom_min, zoom_max, file_size, tile_count)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(dataset_id, mbtiles_filename) DO UPDATE SET
                   zoom_min = excluded.zoom_min, zoom_max = excluded.zoom_max,
                   file_size = excluded.file_size, tile_count = excluded.tile_count",
                rusqlite::params![
                    uuid::Uuid::new_v4().to_string(),
                    dataset_id_db,
                    filename_db,
                    min,
                    max,
                    file_size,
                    tile_count
                ],
            )?;
            super::mbtiles::sync_dataset_zoom(&tx, &dataset_id_db)?;
            let dataset = get_dataset(&tx, &dataset_id_db)?
                .ok_or_else(|| AppError::internal("uploaded dataset was not persisted"))?;
            tx.commit()?;
            Ok(dataset)
        })
        .await;
    let dataset = match dataset_result {
        Ok(dataset) => dataset,
        Err(error) => {
            if let Err(cleanup_error) = tokio::fs::remove_file(&destination).await
                && cleanup_error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::error!(%cleanup_error, filename = %file_name, "failed to remove unregistered MBTiles replacement");
            }
            if let Some(backup) = &backup
                && let Err(restore_error) = tokio::fs::rename(backup, &destination).await
            {
                tracing::error!(%restore_error, filename = %file_name, "failed to restore MBTiles backup after registration failure");
            }
            state.evict_tileset(&file_name);
            return Err(error);
        }
    };
    if let Some(backup) = backup
        && let Err(error) = tokio::fs::remove_file(backup).await
    {
        tracing::warn!(%error, filename = %file_name, "could not remove replaced MBTiles backup");
    }
    state.catalog.invalidate(&dataset_id);
    drop(file_claim);
    Ok(json!({
        "ok": true,
        "dataset": dataset,
        "filename": file_name,
        "fileSize": file_size,
        "tileCount": info.tile_count,
        "zoomMin": min,
        "zoomMax": max,
        "metadata": info.meta,
    }))
}
