use std::{
    collections::HashSet,
    net::IpAddr,
    ops::Deref,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use dashmap::DashMap;
use serde::Serialize;
use tokio::{
    sync::{broadcast, watch},
    task::JoinHandle,
};

use crate::{
    auth::{AuthManager, hash_initial_password, hash_password},
    catalog::Catalog,
    config::Config,
    db::{self, Db},
    error::{AppError, AppResult},
    logwriter::{LogWriter, LogWriterHandle},
    mbtiles::MbtilesCache,
    quota::{Ban, BanType, BlockList, QuotaLimits, QuotaScope, QuotaTracker},
    stats,
    tilepreload::TilePreloader,
    util::{now_ms, parse_sql_ts},
    wfs::spatial::SpatialCache,
};

pub const SETTING_PASSWORD_HASH: &str = "admin_password_hash";
pub const SETTING_PASSWORD_MUST_CHANGE: &str = "admin_password_must_change";
pub const SETTING_UA_ENABLED: &str = "ua_blocking_enabled";
pub const SETTING_SEO: &str = "seo";
pub const SETTING_CSDI_DEPT_VISIBILITY: &str = "csdi_dept_visibility";

const HOUSEKEEPING_INTERVAL: Duration = Duration::from_secs(300);
const STALE_CHUNK_AGE: Duration = Duration::from_secs(24 * 3600);
const INCIDENT_DEDUPE_MS: u64 = 60_000;

/// One request as shown on the admin "live" UA stream.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveEvent {
    pub ts: u64,
    pub ip: String,
    pub method: String,
    pub path: String,
    pub ua: String,
    pub blocked: bool,
    pub status: u16,
}

/// User-agent substring blocklist (lower-cased patterns).
pub struct UaFilter {
    enabled: AtomicBool,
    patterns: RwLock<Arc<Vec<String>>>,
    recent_incidents: DashMap<(IpAddr, String), u64>,
}

impl UaFilter {
    fn new() -> Self {
        Self {
            enabled: AtomicBool::new(true),
            patterns: RwLock::new(Arc::new(Vec::new())),
            recent_incidents: DashMap::new(),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn set_patterns(&self, patterns: Vec<String>) {
        let patterns = patterns
            .into_iter()
            .map(|p| p.trim().to_lowercase())
            .filter(|p| !p.is_empty())
            .collect();
        *self.patterns.write().expect("ua lock poisoned") = Arc::new(patterns);
    }

    pub fn patterns(&self) -> Arc<Vec<String>> {
        self.patterns.read().expect("ua lock poisoned").clone()
    }

    /// The first blocking pattern contained in `ua`, if blocking is enabled.
    pub fn matching_pattern(&self, ua: &str) -> Option<String> {
        if !self.enabled() {
            return None;
        }
        let ua = ua.to_lowercase();
        self.patterns()
            .iter()
            .find(|p| ua.contains(p.as_str()))
            .cloned()
    }

    /// Whether an incident for this (ip, ua) should be recorded (deduplicated per minute).
    pub fn should_record_incident(&self, ip: IpAddr, ua: &str, now: u64) -> bool {
        let key = (ip, ua.to_owned());
        match self.recent_incidents.get(&key).map(|ts| *ts) {
            Some(ts) if now.saturating_sub(ts) < INCIDENT_DEDUPE_MS => false,
            _ => {
                self.recent_incidents.insert(key, now);
                true
            }
        }
    }

    fn prune(&self, now: u64) {
        self.recent_incidents
            .retain(|_, ts| now.saturating_sub(*ts) < INCIDENT_DEDUPE_MS);
    }
}

#[derive(Clone)]
pub struct AppState(Arc<AppInner>);

impl Deref for AppState {
    type Target = AppInner;

    fn deref(&self) -> &AppInner {
        &self.0
    }
}

pub struct AppInner {
    pub config: Config,
    pub db: Db,
    pub mbtiles: MbtilesCache,
    pub catalog: Catalog,
    pub tile_quota: QuotaTracker,
    pub wfs_quota: QuotaTracker,
    pub blocks: BlockList,
    pub ua: UaFilter,
    pub live: broadcast::Sender<LiveEvent>,
    pub logs: LogWriter,
    pub auth: AuthManager,
    pub spatial: SpatialCache,
    pub tile_preloader: TilePreloader,
    /// `kind:ip:dataset` → expiry (Unix ms) for view/like de-duplication.
    pub engagement: DashMap<String, u64>,
    uploads_in_progress: Mutex<HashSet<String>>,
    shutdown: watch::Sender<bool>,
    pub started_at: Instant,
}

/// Background tasks owned by the server; stop them with [`Background::shutdown`].
pub struct Background {
    logs: LogWriterHandle,
    maintenance: JoinHandle<()>,
}

impl Background {
    pub async fn shutdown(self, state: &AppState) {
        state.trigger_shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(10), self.maintenance).await;
        if tokio::time::timeout(Duration::from_secs(30), self.logs.shutdown())
            .await
            .is_err()
        {
            tracing::warn!("timed out flushing access logs");
        }
    }
}

/// Exclusive claim on an upload id or target file name; released on drop.
pub struct UploadClaim {
    state: AppState,
    keys: Vec<String>,
}

impl Drop for UploadClaim {
    fn drop(&mut self) {
        if let Ok(mut set) = self.state.uploads_in_progress.lock() {
            for key in &self.keys {
                set.remove(key);
            }
        }
    }
}

impl AppState {
    /// Open the database, prepare storage directories, load runtime state and start background
    /// tasks (must be called inside a tokio runtime).
    pub fn build(config: Config) -> AppResult<(Self, Background)> {
        for dir in [
            &config.storage.mbtiles_dir,
            &config.storage.geojson_dir,
            &config.storage.chunks_dir(),
        ] {
            std::fs::create_dir_all(dir)
                .map_err(|e| AppError::internal(format!("cannot create {}: {e}", dir.display())))?;
        }
        let db = Db::open(&config.storage.db_path)?;
        let existing_password_hash =
            db.with_conn(|conn| db::get_setting(conn, SETTING_PASSWORD_HASH))?;
        let mut must_change_password = db.with_conn(|conn| {
            Ok(db::get_setting(conn, SETTING_PASSWORD_MUST_CHANGE)?.as_deref() == Some("1"))
        })?;
        if existing_password_hash
            .as_deref()
            .filter(|hash| !hash.trim().is_empty())
            .is_none()
        {
            let (bootstrap_hash, initial) =
                if let Some(hash) = config.auth.admin_password_hash.clone() {
                    (hash, false)
                } else if let Some(password) = config.auth.admin_password.as_deref() {
                    (hash_password(password)?, false)
                } else {
                    (hash_initial_password()?, true)
                };
            db.with_conn(|conn| {
                db::set_setting(conn, SETTING_PASSWORD_HASH, &bootstrap_hash)?;
                if initial {
                    db::set_setting(conn, SETTING_PASSWORD_MUST_CHANGE, "1")?;
                }
                Ok(())
            })?;
            if initial {
                must_change_password = true;
            }
        }
        let defaults = config.quota.clone();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT OR IGNORE INTO ip_quota_config
                   (id, hourly_limit_bytes, daily_limit_bytes, per_minute_limit,
                    wfs_hourly_limit_bytes, wfs_daily_limit_bytes, wfs_per_minute_limit)
                 VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    defaults.hourly_limit_bytes as i64,
                    defaults.daily_limit_bytes as i64,
                    defaults.per_minute_limit,
                    defaults.wfs_hourly_limit_bytes as i64,
                    defaults.wfs_daily_limit_bytes as i64,
                    defaults.wfs_per_minute_limit
                ],
            )?;
            // Installs created before the schema defaults were applied stored an
            // all-zero row, which disables every limit. Leave a partial zero
            // alone: a single 0 still means that one window is unlimited.
            conn.execute(
                "UPDATE ip_quota_config
                 SET hourly_limit_bytes = ?1,
                     daily_limit_bytes = ?2,
                     per_minute_limit = ?3,
                     wfs_hourly_limit_bytes = ?4,
                     wfs_daily_limit_bytes = ?5,
                     wfs_per_minute_limit = ?6,
                     updated_at = datetime('now')
                 WHERE id = 1
                   AND hourly_limit_bytes = 0
                   AND daily_limit_bytes = 0
                   AND per_minute_limit = 0
                   AND wfs_hourly_limit_bytes = 0
                   AND wfs_daily_limit_bytes = 0
                   AND wfs_per_minute_limit = 0",
                rusqlite::params![
                    defaults.hourly_limit_bytes as i64,
                    defaults.daily_limit_bytes as i64,
                    defaults.per_minute_limit,
                    defaults.wfs_hourly_limit_bytes as i64,
                    defaults.wfs_daily_limit_bytes as i64,
                    defaults.wfs_per_minute_limit
                ],
            )?;
            Ok(())
        })?;
        let (logs, logs_handle) = LogWriter::spawn(db.clone());
        let (live, _) = broadcast::channel(512);
        let (shutdown, _) = watch::channel(false);
        let inner = AppInner {
            mbtiles: MbtilesCache::new(config.storage.mbtiles_dir.clone()),
            catalog: Catalog::new(db.clone(), config.storage.mbtiles_dir.clone()),
            tile_quota: QuotaTracker::new(QuotaScope::Tile, config.quota.tile()),
            wfs_quota: QuotaTracker::new(QuotaScope::Wfs, config.quota.wfs()),
            blocks: BlockList::default(),
            ua: UaFilter::new(),
            live,
            logs,
            auth: AuthManager::new(
                config.auth.admin_password_hash.clone(),
                config.auth.session_ttl_secs,
                must_change_password,
            ),
            tile_preloader: TilePreloader::new(4),
            spatial: SpatialCache::default(),
            engagement: DashMap::new(),
            uploads_in_progress: Mutex::new(HashSet::new()),
            shutdown,
            started_at: Instant::now(),
            db,
            config,
        };
        let state = Self(Arc::new(inner));
        state.reload_runtime_blocking()?;
        let maintenance = tokio::spawn(maintenance_loop(state.clone()));
        Ok((
            state,
            Background {
                logs: logs_handle,
                maintenance,
            },
        ))
    }

    pub fn quota(&self, scope: QuotaScope) -> &QuotaTracker {
        match scope {
            QuotaScope::Tile => &self.tile_quota,
            QuotaScope::Wfs => &self.wfs_quota,
        }
    }

    pub fn shutdown_signal(&self) -> watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    /// Drop open MBTiles handles for a replaced or removed file.
    pub fn evict_tileset(&self, filename: &str) {
        self.mbtiles.evict(filename);
    }

    /// Drop a WFS layer index.
    pub fn forget_wfs_layer(&self, layer_id: &str) {
        self.spatial.invalidate(layer_id);
    }
    pub fn trigger_shutdown(&self) {
        let _ = self.shutdown.send(true);
    }

    pub fn claim_uploads(&self, keys: &[String]) -> AppResult<UploadClaim> {
        let mut set = self
            .uploads_in_progress
            .lock()
            .map_err(|_| AppError::internal("upload lock poisoned"))?;
        if keys.iter().any(|key| set.contains(key)) {
            return Err(AppError::conflict(
                "another upload for the same file or upload id is in progress",
            ));
        }
        for key in keys {
            set.insert(key.clone());
        }
        Ok(UploadClaim {
            state: self.clone(),
            keys: keys.to_vec(),
        })
    }

    /// Reload quota limits, active bans, manual blocks, UA rules and the admin password override
    /// from the database.
    pub async fn reload_runtime(&self) -> AppResult<()> {
        let state = self.clone();
        tokio::task::spawn_blocking(move || state.reload_runtime_blocking()).await?
    }

    fn reload_runtime_blocking(&self) -> AppResult<()> {
        let snapshot = self.db.with_conn(load_runtime_snapshot)?;
        self.tile_quota.set_limits(snapshot.tile_limits);
        self.wfs_quota.set_limits(snapshot.wfs_limits);
        for (scope, ip, ban) in snapshot.bans {
            self.quota(scope).restore_ban(ip, ban);
        }
        let invalid = self.blocks.replace(&snapshot.blocks);
        for entry in invalid {
            tracing::warn!(entry, "ignoring invalid IP block entry");
        }
        self.ua.set_patterns(snapshot.ua_patterns);
        self.ua.set_enabled(snapshot.ua_enabled);
        if let Some(hash) = snapshot.password_hash {
            self.auth.set_password_hash(hash);
        }
        self.auth.set_must_change(snapshot.must_change_password);
        Ok(())
    }
}

struct RuntimeSnapshot {
    tile_limits: QuotaLimits,
    wfs_limits: QuotaLimits,
    bans: Vec<(QuotaScope, IpAddr, Ban)>,
    blocks: Vec<String>,
    ua_patterns: Vec<String>,
    ua_enabled: bool,
    password_hash: Option<String>,
    must_change_password: bool,
}

pub fn load_quota_limits(conn: &rusqlite::Connection) -> AppResult<(QuotaLimits, QuotaLimits)> {
    Ok(conn.query_row(
        "SELECT hourly_limit_bytes, daily_limit_bytes, per_minute_limit,
                wfs_hourly_limit_bytes, wfs_daily_limit_bytes, wfs_per_minute_limit
         FROM ip_quota_config WHERE id = 1",
        [],
        |row| {
            let u = |i: usize| row.get::<_, i64>(i).map(|v| v.max(0) as u64);
            Ok((
                QuotaLimits {
                    hourly_limit_bytes: u(0)?,
                    daily_limit_bytes: u(1)?,
                    per_minute_limit: u(2)?.min(u64::from(u32::MAX)) as u32,
                },
                QuotaLimits {
                    hourly_limit_bytes: u(3)?,
                    daily_limit_bytes: u(4)?,
                    per_minute_limit: u(5)?.min(u64::from(u32::MAX)) as u32,
                },
            ))
        },
    )?)
}

fn load_runtime_snapshot(conn: &mut rusqlite::Connection) -> AppResult<RuntimeSnapshot> {
    let (tile_limits, wfs_limits) = load_quota_limits(conn)?;
    let mut bans = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT scope, ip, ban_type, bytes_used, banned_at, expires_at FROM ip_quota_bans
             WHERE released_at IS NULL AND expires_at > datetime('now')",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
            ))
        })?;
        for row in rows {
            let (scope, ip, ban_type, bytes_used, banned_at, expires_at) = row?;
            let scope = if scope == "wfs" {
                QuotaScope::Wfs
            } else {
                QuotaScope::Tile
            };
            let (Ok(ip), Some(ban_type), Some(expires_at)) = (
                ip.parse::<IpAddr>(),
                BanType::parse(&ban_type),
                parse_sql_ts(&expires_at),
            ) else {
                continue;
            };
            bans.push((
                scope,
                ip.to_canonical(),
                Ban {
                    ban_type,
                    bytes_used: bytes_used.max(0) as u64,
                    banned_at: banned_at.as_deref().and_then(parse_sql_ts).unwrap_or(0),
                    expires_at,
                },
            ));
        }
    }
    let blocks = conn
        .prepare("SELECT cidr FROM ip_manual_blocks WHERE deleted_at IS NULL")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let ua_patterns = conn
        .prepare("SELECT pattern FROM ua_blocks WHERE deleted_at IS NULL")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let ua_enabled = db::get_setting(conn, SETTING_UA_ENABLED)?
        .map(|v| v != "0" && v != "false")
        .unwrap_or(true);
    let password_hash =
        db::get_setting(conn, SETTING_PASSWORD_HASH)?.filter(|h| !h.trim().is_empty());
    let must_change_password =
        db::get_setting(conn, SETTING_PASSWORD_MUST_CHANGE)?.as_deref() == Some("1");
    Ok(RuntimeSnapshot {
        tile_limits,
        wfs_limits,
        bans,
        blocks,
        ua_patterns,
        ua_enabled,
        password_hash,
        must_change_password,
    })
}

/// Hourly stats rollup, log pruning, and runtime bookkeeping.
async fn maintenance_loop(state: AppState) {
    let mut shutdown = state.shutdown_signal();
    let rollup_cfg = state.config.rollup.clone();
    let first = tokio::time::Instant::now() + Duration::from_secs(rollup_cfg.first_run_secs);
    let mut rollup_tick =
        tokio::time::interval_at(first, Duration::from_secs(rollup_cfg.interval_secs.max(60)));
    rollup_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut housekeeping = tokio::time::interval_at(
        tokio::time::Instant::now() + HOUSEKEEPING_INTERVAL,
        HOUSEKEEPING_INTERVAL,
    );
    housekeeping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = rollup_tick.tick() => run_rollup(&state).await,
            _ = housekeeping.tick() => run_housekeeping(&state).await,
        }
    }
}

pub async fn run_rollup(state: &AppState) {
    let retention = state.config.rollup.log_retention_days;
    let result = state
        .db
        .call(move |conn| {
            let rolled = stats::rollup(conn)?;
            let pruned = if retention > 0 {
                stats::prune_logs(conn, retention)?
            } else {
                (0, 0)
            };
            Ok((rolled, pruned))
        })
        .await;
    match result {
        Ok((rolled, pruned)) => tracing::info!(
            rows = rolled.rows,
            watermark = rolled.to_id,
            pruned_tile_rows = pruned.0,
            pruned_wfs_rows = pruned.1,
            "tile stats rollup complete"
        ),
        Err(err) => tracing::error!("tile stats rollup failed: {err}"),
    }
}

async fn run_housekeeping(state: &AppState) {
    let now = now_ms();
    let evicted = state.tile_quota.evict(now) + state.wfs_quota.evict(now);
    state.auth.prune();
    state.ua.prune(now);
    state.engagement.retain(|_, expires| *expires > now);
    state.mbtiles.prune_missing();
    state.catalog.prune();
    let chunks_dir = state.config.storage.chunks_dir();
    let removed = tokio::task::spawn_blocking(move || remove_stale_chunk_dirs(&chunks_dir))
        .await
        .unwrap_or(0);
    tracing::debug!(
        evicted,
        removed_chunk_dirs = removed,
        "housekeeping complete"
    );
}

/// Remove abandoned chunked uploads older than 24 hours.
pub fn remove_stale_chunk_dirs(dir: &std::path::Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        let stale = meta
            .modified()
            .ok()
            .and_then(|m| m.elapsed().ok())
            .is_some_and(|age| age > STALE_CHUNK_AGE);
        if !stale {
            continue;
        }
        let result = if meta.is_dir() {
            std::fs::remove_dir_all(entry.path())
        } else {
            std::fs::remove_file(entry.path())
        };
        if result.is_ok() {
            removed += 1;
        }
    }
    removed
}
