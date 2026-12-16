use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

use crate::{
    db::Db,
    error::AppResult,
    quota::{Ban, QuotaScope},
    util::sql_ts,
};

const CHANNEL_CAPACITY: usize = 50_000;
const BATCH_SIZE: usize = 1_000;
const FLUSH_INTERVAL: Duration = Duration::from_secs(2);

pub fn client_type(user_agent: Option<&str>) -> &'static str {
    let value = user_agent.unwrap_or("").to_ascii_lowercase();
    if value.is_empty() {
        "Unknown"
    } else if ["qgis", "gdal", "ogr", "arcgis", "mapinfo", "fme"]
        .iter()
        .any(|v| value.contains(v))
    {
        "GIS"
    } else if ["bot", "crawler", "spider", "bingpreview", "headless"]
        .iter()
        .any(|v| value.contains(v))
    {
        "Bot"
    } else if [
        "curl/",
        "wget/",
        "python-",
        "httpx/",
        "go-http-client",
        "postman",
        "java/",
    ]
    .iter()
    .any(|v| value.contains(v))
    {
        "Script"
    } else if [
        "mozilla/", "chrome/", "safari/", "firefox/", "edg/", "opera/",
    ]
    .iter()
    .any(|v| value.contains(v))
    {
        "Browser"
    } else {
        "Unknown"
    }
}

#[derive(Debug)]
pub enum LogEvent {
    Tile {
        dataset_id: String,
        filename: String,
        ip: String,
        bytes: u64,
        status: u16,
        zoom: u32,
        user_agent: Option<String>,
        referer: Option<String>,
        ts: u64,
    },
    Wfs {
        ip: String,
        request_type: String,
        type_names: String,
        output_format: String,
        status: u16,
        bytes: u64,
        user_agent: Option<String>,
        referer: Option<String>,
        ts: u64,
        /// Layers whose `request_count` / `last_requested` should be bumped.
        layer_ids: Vec<String>,
    },
    Ban {
        scope: QuotaScope,
        ip: String,
        ban: Ban,
    },
    UaIncident {
        ip: String,
        user_agent: String,
        path: String,
        ts: u64,
    },
}

/// Non-blocking producer side of the access-log pipeline. Events are dropped (and counted)
/// rather than slowing down request handling when the queue is full.
#[derive(Clone)]
pub struct LogWriter {
    tx: mpsc::Sender<LogEvent>,
    dropped: Arc<AtomicU64>,
    written: Arc<AtomicU64>,
}

pub struct LogWriterHandle {
    stop: oneshot::Sender<()>,
    join: JoinHandle<()>,
}

impl LogWriterHandle {
    /// Flush everything queued so far and stop the background task.
    pub async fn shutdown(self) {
        let _ = self.stop.send(());
        let _ = self.join.await;
    }
}

impl LogWriter {
    pub fn spawn(db: Db) -> (Self, LogWriterHandle) {
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (stop_tx, stop_rx) = oneshot::channel();
        let written = Arc::new(AtomicU64::new(0));
        let join = tokio::spawn(run(db, rx, stop_rx, written.clone()));
        (
            Self {
                tx,
                dropped: Arc::new(AtomicU64::new(0)),
                written,
            },
            LogWriterHandle {
                stop: stop_tx,
                join,
            },
        )
    }

    pub fn send(&self, event: LogEvent) {
        if self.tx.try_send(event).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn written(&self) -> u64 {
        self.written.load(Ordering::Relaxed)
    }

    pub fn queued(&self) -> usize {
        CHANNEL_CAPACITY - self.tx.capacity()
    }
}

async fn run(
    db: Db,
    mut rx: mpsc::Receiver<LogEvent>,
    mut stop: oneshot::Receiver<()>,
    written: Arc<AtomicU64>,
) {
    let mut buffer = Vec::with_capacity(BATCH_SIZE);
    let mut ticker = tokio::time::interval(FLUSH_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = &mut stop => break,
            event = rx.recv() => match event {
                Some(event) => {
                    buffer.push(event);
                    if buffer.len() >= BATCH_SIZE {
                        flush(&db, &mut buffer, &written).await;
                    }
                }
                None => break,
            },
            _ = ticker.tick() => flush(&db, &mut buffer, &written).await,
        }
    }
    while let Ok(event) = rx.try_recv() {
        buffer.push(event);
        if buffer.len() >= BATCH_SIZE {
            flush(&db, &mut buffer, &written).await;
        }
    }
    flush(&db, &mut buffer, &written).await;
}

async fn flush(db: &Db, buffer: &mut Vec<LogEvent>, written: &AtomicU64) {
    if buffer.is_empty() {
        return;
    }
    let batch = std::mem::take(buffer);
    let count = batch.len() as u64;
    match db.call(move |conn| write_batch(conn, &batch)).await {
        Ok(()) => {
            written.fetch_add(count, Ordering::Relaxed);
        }
        Err(err) => tracing::error!("failed to write {count} log events: {err}"),
    }
}

pub fn write_batch(conn: &mut rusqlite::Connection, batch: &[LogEvent]) -> AppResult<()> {
    let tx = conn.transaction()?;
    {
        let mut tile = tx.prepare_cached(
            "INSERT INTO tile_access_log (dataset_id, filename, ip, bytes, status_code, zoom, user_agent, referer, ts)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        let mut wfs = tx.prepare_cached(
            "INSERT INTO wfs_access_log (ip, request_type, type_names, output_format, status_code, bytes, user_agent, referer, ts)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        let mut layer = tx.prepare_cached(
            "UPDATE wfs_layers SET request_count = request_count + 1, last_requested = ?2 WHERE id = ?1",
        )?;
        let mut ban_stmt = tx.prepare_cached(
            "INSERT INTO ip_quota_bans (scope, ip, ban_type, bytes_used, banned_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        let mut incident = tx.prepare_cached(
            "INSERT INTO ua_incidents (ip, user_agent, path, status, created_at) VALUES (?1, ?2, ?3, 'new', ?4)",
        )?;
        for event in batch {
            match event {
                LogEvent::Tile {
                    dataset_id,
                    filename,
                    ip,
                    bytes,
                    status,
                    zoom,
                    user_agent,
                    referer,
                    ts,
                } => {
                    tile.execute(rusqlite::params![
                        dataset_id,
                        filename,
                        ip,
                        *bytes as i64,
                        status,
                        zoom,
                        user_agent,
                        referer,
                        sql_ts(*ts)
                    ])?;
                }
                LogEvent::Wfs {
                    ip,
                    request_type,
                    type_names,
                    output_format,
                    status,
                    bytes,
                    user_agent,
                    referer,
                    ts,
                    layer_ids,
                } => {
                    let ts = sql_ts(*ts);
                    wfs.execute(rusqlite::params![
                        ip,
                        request_type,
                        type_names,
                        output_format,
                        status,
                        *bytes as i64,
                        user_agent,
                        referer,
                        ts
                    ])?;
                    for id in layer_ids {
                        layer.execute(rusqlite::params![id, ts])?;
                    }
                }
                LogEvent::Ban { scope, ip, ban } => {
                    ban_stmt.execute(rusqlite::params![
                        scope.as_str(),
                        ip,
                        ban.ban_type.as_str(),
                        ban.bytes_used as i64,
                        sql_ts(ban.banned_at),
                        sql_ts(ban.expires_at)
                    ])?;
                }
                LogEvent::UaIncident {
                    ip,
                    user_agent,
                    path,
                    ts,
                } => {
                    incident.execute(rusqlite::params![ip, user_agent, path, sql_ts(*ts)])?;
                }
            }
        }
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{quota::BanType, util::now_ms};

    #[tokio::test]
    async fn shutdown_flushes_pending_events() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("app.db")).unwrap();
        let (writer, handle) = LogWriter::spawn(db.clone());
        let now = now_ms();
        for i in 0..5 {
            writer.send(LogEvent::Tile {
                dataset_id: "d".into(),
                filename: "d.mbtiles".into(),
                ip: "192.0.2.1".into(),
                bytes: 10 + i,
                status: 200,
                zoom: 3,
                user_agent: None,
                referer: None,
                ts: now,
            });
        }
        writer.send(LogEvent::Ban {
            scope: QuotaScope::Wfs,
            ip: "192.0.2.1".into(),
            ban: Ban {
                ban_type: BanType::Daily,
                bytes_used: 5,
                banned_at: now,
                expires_at: now + 1000,
            },
        });
        handle.shutdown().await;
        let (tiles, bytes, bans): (i64, i64, i64) = db
            .call(|conn| {
                Ok(conn.query_row(
                    "SELECT (SELECT COUNT(*) FROM tile_access_log), (SELECT SUM(bytes) FROM tile_access_log),
                            (SELECT COUNT(*) FROM ip_quota_bans WHERE scope = 'wfs')",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?)
            })
            .await
            .unwrap();
        assert_eq!((tiles, bytes, bans), (5, 60, 1));
        assert_eq!(writer.written(), 6);
    }
}
