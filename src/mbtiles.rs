use std::{
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use axum::{
    body::Body,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use dashmap::DashMap;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Serialize;

use crate::{
    db::SqlitePool,
    error::{AppError, AppResult},
    util::{accepts_gzip, is_valid_mbtiles_filename},
};

const MISSING_TTL: Duration = Duration::from_secs(30);
const MAX_MISSING_ENTRIES: usize = 10_000;

/// Metadata read from an MBTiles `metadata` table.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TileMeta {
    pub name: Option<String>,
    pub description: Option<String>,
    pub attribution: Option<String>,
    pub format: Option<String>,
    pub bounds: Option<[f64; 4]>,
    pub center: Option<[f64; 3]>,
    pub minzoom: Option<u8>,
    pub maxzoom: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vector_layers: Option<serde_json::Value>,
}

impl TileMeta {
    fn from_map(map: &HashMap<String, String>) -> Self {
        let floats = |key: &str| -> Option<Vec<f64>> {
            map.get(key).and_then(|value| {
                value
                    .split(',')
                    .map(|part| part.trim().parse::<f64>().ok())
                    .collect::<Option<Vec<f64>>>()
            })
        };
        let zoom = |key: &str| {
            map.get(key)
                .and_then(|value| value.trim().parse::<f64>().ok())
                .filter(|value| (0.0..=30.0).contains(value))
                .map(|value| value as u8)
        };
        let text = |key: &str| map.get(key).filter(|v| !v.is_empty()).cloned();
        let vector_layers = map
            .get("json")
            .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
            .and_then(|json| json.get("vector_layers").cloned());
        Self {
            name: text("name"),
            description: text("description"),
            attribution: text("attribution"),
            format: text("format").map(|f| f.to_ascii_lowercase()),
            bounds: floats("bounds").and_then(|b| <[f64; 4]>::try_from(b).ok()),
            center: floats("center").and_then(|c| <[f64; 3]>::try_from(c).ok()),
            minzoom: zoom("minzoom"),
            maxzoom: zoom("maxzoom"),
            vector_layers,
        }
    }

    pub fn is_vector(&self) -> bool {
        matches!(self.format.as_deref(), Some("pbf" | "mvt"))
    }
}

/// An open MBTiles file: a small pool of read-only connections with cached prepared statements.
/// Inclusive XYZ tile envelope for one zoom, derived from stored TMS rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZoomExtent {
    pub zoom: u32,
    pub min_col: u32,
    pub max_col: u32,
    pub min_row: u32,
    pub max_row: u32,
}

pub struct TileSource {
    pub filename: String,
    pub meta: TileMeta,
    pub file_size: u64,
    pool: SqlitePool,
    extents: OnceLock<Vec<ZoomExtent>>,
}

impl TileSource {
    fn open(path: &Path, filename: &str) -> AppResult<Self> {
        let file_size = std::fs::metadata(path)?.len();
        let owned = path.to_path_buf();
        let pool = SqlitePool::new(4, move || open_readonly(&owned))
            .map_err(|e| AppError::internal(format!("cannot open {filename}: {e}")))?;
        let meta = {
            let conn = pool.get()?;
            validate_schema(&conn).map_err(|msg| {
                AppError::ServiceUnavailable(format!("{filename} is not a valid MBTiles: {msg}"))
            })?;
            TileMeta::from_map(&read_metadata(&conn)?)
        };
        Ok(Self {
            filename: filename.to_owned(),
            meta,
            file_size,
            pool,
            extents: OnceLock::new(),
        })
    }

    /// Per-zoom XYZ bounds of tiles that actually exist. Cached after the first scan.
    pub fn zoom_extents(&self) -> AppResult<Vec<ZoomExtent>> {
        if let Some(extents) = self.extents.get() {
            return Ok(extents.clone());
        }
        let conn = self.pool.get()?;
        let extents = read_zoom_extents(&conn)?;
        Ok(self.extents.get_or_init(|| extents).clone())
    }

    /// Blocking lookup of one tile by TMS coordinates.
    pub fn read_tile(&self, z: u32, x: u32, tms_y: u32) -> AppResult<Option<Vec<u8>>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare_cached(
            "SELECT tile_data FROM tiles WHERE zoom_level = ?1 AND tile_column = ?2 AND tile_row = ?3",
        )?;
        Ok(stmt
            .query_row([z, x, tms_y], |row| row.get::<_, Vec<u8>>(0))
            .optional()?)
    }
}

fn open_readonly(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.execute_batch("PRAGMA cache_size=-65536; PRAGMA query_only=ON;")?;
    // Returns the applied size; a failure here only disables mmap.
    let _ = conn.query_row("PRAGMA mmap_size=268435456", [], |row| row.get::<_, i64>(0));
    Ok(conn)
}

/// `tiles` and `metadata` must exist as tables or views (many MBTiles writers expose `tiles`
/// as a view over deduplicated `map`/`images` tables).
pub fn validate_schema(conn: &Connection) -> Result<(), String> {
    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type IN ('table', 'view') AND name IN ('tiles', 'metadata')",
        )
        .map_err(|e| e.to_string())?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    for required in ["tiles", "metadata"] {
        if !names.iter().any(|name| name == required) {
            return Err(format!("missing `{required}` table"));
        }
    }
    Ok(())
}

pub fn read_zoom_extents(conn: &Connection) -> AppResult<Vec<ZoomExtent>> {
    let mut stmt = conn.prepare(
        "SELECT zoom_level, MIN(tile_column), MAX(tile_column), MIN(tile_row), MAX(tile_row)
         FROM tiles GROUP BY zoom_level",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
        ))
    })?;
    let mut extents = Vec::new();
    for row in rows {
        let (zoom, min_col, max_col, min_tms, max_tms) = row?;
        let (Ok(zoom), Ok(min_col), Ok(max_col), Ok(min_tms), Ok(max_tms)) = (
            u32::try_from(zoom),
            u32::try_from(min_col),
            u32::try_from(max_col),
            u32::try_from(min_tms),
            u32::try_from(max_tms),
        ) else {
            continue;
        };
        if zoom > 30 {
            continue;
        }
        let span = (1u32 << zoom).saturating_sub(1);
        extents.push(ZoomExtent {
            zoom,
            min_col,
            max_col,
            min_row: span.saturating_sub(max_tms),
            max_row: span.saturating_sub(min_tms),
        });
    }
    extents.sort_by_key(|extent| extent.zoom);
    Ok(extents)
}

pub fn read_metadata(conn: &Connection) -> AppResult<HashMap<String, String>> {
    let mut stmt = conn.prepare("SELECT name, value FROM metadata")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?.unwrap_or_default(),
        ))
    })?;
    let mut map = HashMap::new();
    for row in rows {
        let (name, value) = row?;
        map.insert(name.to_ascii_lowercase(), value);
    }
    Ok(map)
}

/// Cache of open MBTiles files keyed by filename, with a short negative cache for missing files.
pub struct MbtilesCache {
    dir: PathBuf,
    sources: DashMap<String, Arc<TileSource>>,
    missing: DashMap<String, Instant>,
}

impl MbtilesCache {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            sources: DashMap::new(),
            missing: DashMap::new(),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path_for(&self, filename: &str) -> AppResult<PathBuf> {
        if !is_valid_mbtiles_filename(filename) {
            return Err(AppError::bad_request("invalid MBTiles filename"));
        }
        Ok(self.dir.join(filename))
    }

    /// Get (opening on first use) the tile source for `filename`; `Ok(None)` if the file does
    /// not exist.
    pub async fn get(&self, filename: &str) -> AppResult<Option<Arc<TileSource>>> {
        if let Some(source) = self.sources.get(filename) {
            return Ok(Some(source.clone()));
        }
        let path = self.path_for(filename)?;
        let recently_missing = self
            .missing
            .get(filename)
            .is_some_and(|since| since.elapsed() < MISSING_TTL);
        if recently_missing {
            return Ok(None);
        }
        let name = filename.to_owned();
        let opened = tokio::task::spawn_blocking(move || {
            if !path.is_file() {
                return Ok(None);
            }
            TileSource::open(&path, &name).map(Some)
        })
        .await??;
        match opened {
            Some(source) => {
                self.missing.remove(filename);
                let source = self
                    .sources
                    .entry(filename.to_owned())
                    .or_insert_with(|| Arc::new(source))
                    .clone();
                Ok(Some(source))
            }
            None => {
                if self.missing.len() >= MAX_MISSING_ENTRIES {
                    self.missing.clear();
                }
                self.missing.insert(filename.to_owned(), Instant::now());
                Ok(None)
            }
        }
    }

    /// Fetch one tile (XYZ row converted to TMS by the caller).
    pub async fn tile(
        &self,
        filename: &str,
        z: u32,
        x: u32,
        tms_y: u32,
    ) -> AppResult<Option<(Arc<TileSource>, Option<Vec<u8>>)>> {
        let Some(source) = self.get(filename).await? else {
            return Ok(None);
        };
        let reader = source.clone();
        let data = tokio::task::spawn_blocking(move || reader.read_tile(z, x, tms_y)).await??;
        Ok(Some((source, data)))
    }

    pub async fn zoom_extents(&self, filename: &str) -> AppResult<Option<Vec<ZoomExtent>>> {
        let Some(source) = self.get(filename).await? else {
            return Ok(None);
        };
        let extents = tokio::task::spawn_blocking(move || source.zoom_extents()).await??;
        Ok(Some(extents))
    }

    /// Drop cached handles for a file that was replaced or deleted.
    pub fn evict(&self, filename: &str) {
        self.sources.remove(filename);
        self.missing.remove(filename);
    }

    pub fn clear(&self) -> usize {
        let count = self.sources.len();
        self.sources.clear();
        self.missing.clear();
        count
    }

    pub fn open_count(&self) -> usize {
        self.sources.len()
    }

    pub fn missing_count(&self) -> usize {
        self.missing.len()
    }

    pub fn prune_missing(&self) {
        self.missing
            .retain(|_, since| since.elapsed() < MISSING_TTL);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileFormat {
    Png,
    Jpeg,
    Webp,
    Gif,
    PbfGzip,
    Pbf,
}

impl TileFormat {
    pub fn detect(data: &[u8]) -> Self {
        match data {
            [0x89, 0x50, 0x4E, 0x47, ..] => Self::Png,
            [0xFF, 0xD8, 0xFF, ..] => Self::Jpeg,
            [
                b'R',
                b'I',
                b'F',
                b'F',
                _,
                _,
                _,
                _,
                b'W',
                b'E',
                b'B',
                b'P',
                ..,
            ] => Self::Webp,
            [b'G', b'I', b'F', b'8', ..] => Self::Gif,
            [0x1F, 0x8B, ..] => Self::PbfGzip,
            _ => Self::Pbf,
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
            Self::Gif => "image/gif",
            Self::PbfGzip | Self::Pbf => "application/x-protobuf",
        }
    }
}

/// MIME type advertised for a dataset whose MBTiles metadata declares `format`.
pub fn mime_for_format(format: Option<&str>) -> &'static str {
    match format.map(str::to_ascii_lowercase).as_deref() {
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("pbf" | "mvt") => "application/vnd.mapbox-vector-tile",
        _ => "image/png",
    }
}

pub fn extension_for_format(format: Option<&str>) -> &'static str {
    match format.map(str::to_ascii_lowercase).as_deref() {
        Some("jpg" | "jpeg") => "jpg",
        Some("webp") => "webp",
        Some("pbf" | "mvt") => "pbf",
        _ => "png",
    }
}

/// WMS compositing accepts only PNG and JPEG.
/// Missing metadata is treated as PNG, which is the MBTiles default.
pub fn is_png_jpeg_format(format: Option<&str>) -> bool {
    matches!(
        format.map(str::to_ascii_lowercase).as_deref(),
        None | Some("png" | "jpg" | "jpeg" | "image/png" | "image/jpeg" | "image/jpg")
    )
}

/// WMTS can resample PNG, JPEG, and WebP parents. Vector formats are excluded.
pub fn is_wmts_overzoom_format(format: Option<&str>) -> bool {
    is_png_jpeg_format(format)
        || matches!(
            format.map(str::to_ascii_lowercase).as_deref(),
            Some("webp" | "image/webp")
        )
}

pub const CACHE_HIT: &str = "public, max-age=86400";
pub const CACHE_EMPTY: &str = "public, max-age=3600";

/// Build the HTTP response for tile bytes. Returns the response and the number of body bytes.
pub fn tile_response(data: Vec<u8>, request_headers: &HeaderMap) -> (Response, u64) {
    tile_response_with(data, request_headers, false)
}

/// `generated` uses a shorter HTTP cache lifetime.
pub fn tile_response_with(
    data: Vec<u8>,
    request_headers: &HeaderMap,
    generated: bool,
) -> (Response, u64) {
    let format = TileFormat::detect(&data);
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(format.content_type()),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(if generated {
            "public, max-age=3600"
        } else {
            CACHE_HIT
        }),
    );
    let body = match format {
        TileFormat::PbfGzip => {
            headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
            if accepts_gzip(request_headers) {
                headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
                data
            } else {
                gunzip(&data).unwrap_or(data)
            }
        }
        _ => data,
    };
    let etag = crate::tilepreload::etag_for(&body);
    if let Ok(value) = HeaderValue::from_str(&etag) {
        headers.insert(header::ETAG, value);
    }
    if crate::tilepreload::not_modified(request_headers, &etag) {
        return ((StatusCode::NOT_MODIFIED, headers).into_response(), 0);
    }
    let bytes = body.len() as u64;
    (
        (StatusCode::OK, headers, Body::from(body)).into_response(),
        bytes,
    )
}

pub fn empty_tile_response() -> Response {
    (
        StatusCode::NO_CONTENT,
        [(header::CACHE_CONTROL, CACHE_EMPTY)],
    )
        .into_response()
}

pub fn tile_not_found_response(message: &str) -> Response {
    let mut response = AppError::not_found(message).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static(CACHE_EMPTY));
    response
}

fn gunzip(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len() * 3);
    flate2::read::MultiGzDecoder::new(data)
        .read_to_end(&mut out)
        .ok()?;
    Some(out)
}

/// Summary of an MBTiles file used when registering an uploaded segment.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MbtilesInfo {
    pub tile_count: i64,
    pub min_zoom: Option<u8>,
    pub max_zoom: Option<u8>,
    pub meta: TileMeta,
}

/// Validate a freshly written MBTiles file (blocking) and normalise it for read-only serving:
/// the journal mode is switched from WAL to DELETE so no `-wal`/`-shm` sidecar files are needed.
pub fn inspect_and_normalize(path: &Path) -> AppResult<MbtilesInfo> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| AppError::bad_request(format!("file is not a SQLite database: {e}")))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let invalid = |e: rusqlite::Error| AppError::bad_request(format!("invalid MBTiles: {e}"));
    let _: String = conn
        .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
        .map_err(invalid)?;
    validate_schema(&conn)
        .map_err(|msg| AppError::bad_request(format!("invalid MBTiles: {msg}")))?;
    let meta = TileMeta::from_map(&read_metadata(&conn).map_err(|_| {
        AppError::bad_request("invalid MBTiles: unreadable metadata table".to_owned())
    })?);
    let (tile_count, min_zoom, max_zoom): (i64, Option<i64>, Option<i64>) = conn
        .query_row(
            "SELECT COUNT(*), MIN(zoom_level), MAX(zoom_level) FROM tiles",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(invalid)?;
    let zoom = |z: Option<i64>| z.filter(|z| (0..=30).contains(z)).map(|z| z as u8);
    Ok(MbtilesInfo {
        tile_count,
        min_zoom: zoom(min_zoom),
        max_zoom: zoom(max_zoom),
        meta,
    })
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    pub const PNG: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3];

    /// Create an MBTiles file; tiles are `(z, x, tms_y, data)`.
    pub fn create_mbtiles(path: &Path, format: &str, tiles: &[(u32, u32, u32, &[u8])]) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE metadata (name TEXT, value TEXT);
             CREATE TABLE tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB);
             CREATE UNIQUE INDEX tile_index ON tiles (zoom_level, tile_column, tile_row);",
        )
        .unwrap();
        for (name, value) in [
            ("name", "test"),
            ("format", format),
            ("bounds", "113.8,22.1,114.5,22.6"),
            ("minzoom", "0"),
            ("maxzoom", "5"),
        ] {
            conn.execute("INSERT INTO metadata VALUES (?1, ?2)", [name, value])
                .unwrap();
        }
        for (z, x, y, data) in tiles {
            conn.execute(
                "INSERT INTO tiles VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![z, x, y, data],
            )
            .unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{test_support::*, *};
    use std::io::Write;

    #[test]
    fn detects_formats() {
        assert_eq!(TileFormat::detect(PNG), TileFormat::Png);
        assert_eq!(TileFormat::detect(&[0xFF, 0xD8, 0xFF, 0]), TileFormat::Jpeg);
        assert_eq!(TileFormat::detect(b"RIFF\0\0\0\0WEBPVP8"), TileFormat::Webp);
        assert_eq!(TileFormat::detect(&[0x1F, 0x8B, 8]), TileFormat::PbfGzip);
        assert_eq!(TileFormat::detect(&[0x1A, 0x02]), TileFormat::Pbf);
    }

    #[test]
    fn gzip_tiles_are_decoded_for_clients_without_gzip() {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(b"vector-tile").unwrap();
        let gz = encoder.finish().unwrap();

        let (response, bytes) = tile_response(gz.clone(), &HeaderMap::new());
        assert!(response.headers().get(header::CONTENT_ENCODING).is_none());
        assert_eq!(bytes, 11);

        let mut accepts = HeaderMap::new();
        accepts.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
        let (response, bytes) = tile_response(gz.clone(), &accepts);
        assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(bytes, gz.len() as u64);

        let mut revalidate = accepts.clone();
        revalidate.insert(
            header::IF_NONE_MATCH,
            response.headers()[header::ETAG].clone(),
        );
        let (response, bytes) = tile_response(gz, &revalidate);
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(bytes, 0);
    }

    #[tokio::test]
    async fn cache_opens_reads_and_negative_caches() {
        let dir = tempfile::tempdir().unwrap();
        create_mbtiles(&dir.path().join("a.mbtiles"), "png", &[(1, 0, 1, PNG)]);
        let cache = MbtilesCache::new(dir.path().to_path_buf());
        let (source, data) = cache.tile("a.mbtiles", 1, 0, 1).await.unwrap().unwrap();
        assert_eq!(data.as_deref(), Some(PNG));
        assert_eq!(source.meta.bounds, Some([113.8, 22.1, 114.5, 22.6]));
        assert_eq!(
            cache.zoom_extents("a.mbtiles").await.unwrap().unwrap(),
            vec![ZoomExtent {
                zoom: 1,
                min_col: 0,
                max_col: 0,
                min_row: 0,
                max_row: 0,
            }]
        );
        assert!(
            cache
                .tile("a.mbtiles", 1, 0, 0)
                .await
                .unwrap()
                .unwrap()
                .1
                .is_none()
        );
        assert!(cache.get("b.mbtiles").await.unwrap().is_none());
        assert_eq!(cache.missing_count(), 1);
        assert!(cache.get("../a.mbtiles").await.is_err());
    }

    #[test]
    fn rejects_files_without_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.mbtiles");
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE tiles (zoom_level INTEGER)")
            .unwrap();
        assert!(inspect_and_normalize(&path).is_err());
    }
}
