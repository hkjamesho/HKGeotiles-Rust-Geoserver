use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use dashmap::DashMap;
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;

use crate::{db::Db, error::AppResult, mbtiles, util::is_valid_mbtiles_filename};

const TTL: Duration = Duration::from_secs(300);
const MAX_ENTRIES: usize = 20_000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Segment {
    pub id: String,
    pub filename: String,
    pub zoom_min: u32,
    pub zoom_max: u32,
}

#[derive(Debug)]
pub struct DatasetRuntime {
    pub exists: bool,
    pub wmts_enabled: bool,
    pub is_hidden: bool,
    pub segments: Vec<Segment>,
    loaded_at: Instant,
}

impl DatasetRuntime {
    /// Segments covering `zoom`, narrowest zoom range first.
    pub fn segments_for(&self, zoom: u32) -> impl Iterator<Item = &Segment> {
        let mut matching: Vec<&Segment> = self
            .segments
            .iter()
            .filter(|s| s.zoom_min <= zoom && zoom <= s.zoom_max)
            .collect();
        matching.sort_by_key(|s| (s.zoom_max - s.zoom_min, std::cmp::Reverse(s.zoom_min)));
        matching.into_iter()
    }

    pub fn zoom_range(&self) -> Option<(u32, u32)> {
        let min = self.segments.iter().map(|s| s.zoom_min).min()?;
        let max = self.segments.iter().map(|s| s.zoom_max).max()?;
        Some((min, max))
    }
}

/// Per-dataset routing info cached in memory so the tile hot path never queries the database.
pub struct Catalog {
    db: Db,
    mbtiles_dir: std::path::PathBuf,
    cache: DashMap<String, Arc<DatasetRuntime>>,
}

impl Catalog {
    pub fn new(db: Db, mbtiles_dir: std::path::PathBuf) -> Self {
        Self {
            db,
            mbtiles_dir,
            cache: DashMap::new(),
        }
    }

    pub async fn get(&self, dataset_id: &str) -> AppResult<Arc<DatasetRuntime>> {
        if let Some(entry) = self.cache.get(dataset_id)
            && entry.loaded_at.elapsed() < TTL
        {
            return Ok(entry.clone());
        }
        let id = dataset_id.to_owned();
        let dir = self.mbtiles_dir.clone();
        let runtime = self
            .db
            .call(move |conn| load_runtime(conn, &dir, &id))
            .await?;
        let runtime = Arc::new(runtime);
        if self.cache.len() >= MAX_ENTRIES {
            self.prune();
            if self.cache.len() >= MAX_ENTRIES {
                self.cache.retain(|_, entry| entry.exists);
            }
        }
        self.cache.insert(dataset_id.to_owned(), runtime.clone());
        Ok(runtime)
    }

    pub fn invalidate(&self, dataset_id: &str) {
        self.cache.remove(dataset_id);
    }

    pub fn invalidate_all(&self) -> usize {
        let count = self.cache.len();
        self.cache.clear();
        count
    }

    pub fn prune(&self) {
        self.cache
            .retain(|_, entry| entry.loaded_at.elapsed() < TTL);
    }

    pub fn len(&self) -> usize {
        self.cache.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cache.is_empty()
    }
}

fn load_runtime(conn: &mut Connection, dir: &Path, dataset_id: &str) -> AppResult<DatasetRuntime> {
    let row: Option<(bool, bool, Option<String>, i64, i64)> = conn
        .query_row(
            "SELECT wmts_enabled, is_hidden, mbtiles_filename, zoom_min, zoom_max FROM datasets WHERE id = ?1",
            [dataset_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .optional()?;
    let Some((wmts_enabled, is_hidden, legacy_file, zoom_min, zoom_max)) = row else {
        return Ok(DatasetRuntime {
            exists: false,
            wmts_enabled: false,
            is_hidden: false,
            segments: Vec::new(),
            loaded_at: Instant::now(),
        });
    };
    let mut segments = load_segments(conn, dataset_id)?;
    if segments.is_empty() {
        let repaired = auto_repair(
            conn,
            dir,
            dataset_id,
            legacy_file.as_deref(),
            (zoom_min, zoom_max),
        )?;
        if repaired > 0 {
            tracing::info!(
                dataset_id,
                repaired,
                "auto-registered MBTiles segments from disk"
            );
            segments = load_segments(conn, dataset_id)?;
        }
    }
    Ok(DatasetRuntime {
        exists: true,
        wmts_enabled,
        is_hidden,
        segments,
        loaded_at: Instant::now(),
    })
}

pub fn load_segments(conn: &Connection, dataset_id: &str) -> AppResult<Vec<Segment>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, mbtiles_filename, zoom_min, zoom_max FROM dataset_mbtiles
         WHERE dataset_id = ?1 ORDER BY zoom_min, zoom_max",
    )?;
    let rows = stmt.query_map([dataset_id], |row| {
        Ok(Segment {
            id: row.get(0)?,
            filename: row.get(1)?,
            zoom_min: row.get::<_, i64>(2)?.clamp(0, 30) as u32,
            zoom_max: row.get::<_, i64>(3)?.clamp(0, 30) as u32,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Parse `<datasetId>_z<min>-<max>.mbtiles` or `<datasetId>_z<zoom>.mbtiles`.
pub fn parse_segment_filename(dataset_id: &str, filename: &str) -> Option<(u32, u32)> {
    let stem = filename
        .get(..filename.len().checked_sub(".mbtiles".len())?)
        .filter(|_| filename.to_ascii_lowercase().ends_with(".mbtiles"))?;
    let rest = stem.strip_prefix(dataset_id)?.strip_prefix("_z")?;
    let (min, max) = match rest.split_once('-') {
        Some((min, max)) => (min.parse().ok()?, max.parse().ok()?),
        None => {
            let z = rest.parse().ok()?;
            (z, z)
        }
    };
    (min <= max && max <= 30).then_some((min, max))
}

/// Register MBTiles files on disk for a dataset that has no segment rows (spec §5.2 step 3).
fn auto_repair(
    conn: &Connection,
    dir: &Path,
    dataset_id: &str,
    legacy_file: Option<&str>,
    dataset_zoom: (i64, i64),
) -> AppResult<usize> {
    let mut found: Vec<(String, u32, u32)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_valid_mbtiles_filename(&name) {
                continue;
            }
            if let Some((min, max)) = parse_segment_filename(dataset_id, &name) {
                found.push((name, min, max));
            }
        }
    }
    if found.is_empty()
        && let Some(file) = legacy_file.filter(|f| is_valid_mbtiles_filename(f))
        && dir.join(file).is_file()
    {
        let (min, max) = segment_zoom_from_file(&dir.join(file)).unwrap_or((
            dataset_zoom.0.clamp(0, 30) as u32,
            if dataset_zoom.1 > 0 {
                dataset_zoom.1.clamp(0, 30) as u32
            } else {
                22
            },
        ));
        found.push((file.to_owned(), min, max));
    }
    let mut inserted = 0;
    for (filename, min, max) in found {
        let size = std::fs::metadata(dir.join(&filename))
            .map(|m| m.len() as i64)
            .unwrap_or(0);
        inserted += conn.execute(
            "INSERT OR IGNORE INTO dataset_mbtiles (id, dataset_id, mbtiles_filename, zoom_min, zoom_max, file_size)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                uuid::Uuid::new_v4().to_string(),
                dataset_id,
                filename,
                min,
                max,
                size
            ],
        )?;
    }
    Ok(inserted)
}

fn segment_zoom_from_file(path: &Path) -> Option<(u32, u32)> {
    let conn =
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let meta = mbtiles::read_metadata(&conn).ok()?;
    let min = meta.get("minzoom")?.trim().parse::<u32>().ok()?;
    let max = meta.get("maxzoom")?.trim().parse::<u32>().ok()?;
    (min <= max && max <= 30).then_some((min, max))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mbtiles::test_support::{PNG, create_mbtiles};

    #[test]
    fn parses_segment_names() {
        assert_eq!(
            parse_segment_filename("hk", "hk_z0-12.mbtiles"),
            Some((0, 12))
        );
        assert_eq!(
            parse_segment_filename("hk", "hk_z14.mbtiles"),
            Some((14, 14))
        );
        assert_eq!(parse_segment_filename("hk", "hk2_z0-12.mbtiles"), None);
        assert_eq!(parse_segment_filename("hk", "hk_z12-3.mbtiles"), None);
        assert_eq!(parse_segment_filename("hk", "hk_z0-12.db"), None);
    }

    #[tokio::test]
    async fn auto_repairs_missing_segments_and_selects_by_zoom() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("app.db")).unwrap();
        let tiles = dir.path().join("tiles");
        std::fs::create_dir(&tiles).unwrap();
        create_mbtiles(&tiles.join("hk_z0-10.mbtiles"), "png", &[(0, 0, 0, PNG)]);
        create_mbtiles(&tiles.join("hk_z11-16.mbtiles"), "png", &[]);
        create_mbtiles(&tiles.join("other_z0-5.mbtiles"), "png", &[]);
        db.with_conn(|conn| {
            conn.execute("INSERT INTO datasets (id, name_en) VALUES ('hk', 'HK')", [])?;
            Ok(())
        })
        .unwrap();
        let catalog = Catalog::new(db.clone(), tiles);
        let runtime = catalog.get("hk").await.unwrap();
        assert!(runtime.exists);
        assert_eq!(runtime.segments.len(), 2);
        assert_eq!(
            runtime.segments_for(12).next().unwrap().filename,
            "hk_z11-16.mbtiles"
        );
        assert!(runtime.segments_for(17).next().is_none());
        assert_eq!(runtime.zoom_range(), Some((0, 16)));
        assert!(!catalog.get("missing").await.unwrap().exists);
    }
}
