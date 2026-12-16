use std::{
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use rusqlite::{Connection, OpenFlags};

use crate::error::{AppError, AppResult};

type OpenFn = dyn Fn() -> rusqlite::Result<Connection> + Send + Sync;

/// Minimal blocking SQLite connection pool: idle connections are reused, new ones are opened
/// on demand and at most `max_idle` are kept when returned.
pub struct SqlitePool {
    idle: Mutex<Vec<Connection>>,
    open: Box<OpenFn>,
    max_idle: usize,
}

impl SqlitePool {
    pub fn new(
        max_idle: usize,
        open: impl Fn() -> rusqlite::Result<Connection> + Send + Sync + 'static,
    ) -> rusqlite::Result<Self> {
        let first = open()?;
        Ok(Self {
            idle: Mutex::new(vec![first]),
            open: Box::new(open),
            max_idle: max_idle.max(1),
        })
    }

    pub fn get(&self) -> rusqlite::Result<PooledConnection<'_>> {
        let conn = self.idle.lock().expect("pool mutex poisoned").pop();
        let conn = match conn {
            Some(conn) => conn,
            None => (self.open)()?,
        };
        Ok(PooledConnection {
            pool: self,
            conn: Some(conn),
        })
    }

    pub fn idle_count(&self) -> usize {
        self.idle.lock().map(|idle| idle.len()).unwrap_or(0)
    }
}

pub struct PooledConnection<'a> {
    pool: &'a SqlitePool,
    conn: Option<Connection>,
}

impl Deref for PooledConnection<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.conn.as_ref().expect("connection present until drop")
    }
}

impl DerefMut for PooledConnection<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        self.conn.as_mut().expect("connection present until drop")
    }
}

impl Drop for PooledConnection<'_> {
    fn drop(&mut self) {
        let Some(conn) = self.conn.take() else {
            return;
        };
        // Never return a connection stuck inside a transaction (e.g. after a panic).
        if !conn.is_autocommit() {
            return;
        }
        if let Ok(mut idle) = self.pool.idle.lock()
            && idle.len() < self.pool.max_idle
        {
            idle.push(conn);
        }
    }
}

/// Application database (catalogue, logs, quota, settings).
#[derive(Clone)]
pub struct Db {
    pool: Arc<SqlitePool>,
    path: PathBuf,
}

const MIGRATIONS: &[(i64, &str)] = &[
    (1, include_str!("../migrations/001_initial.sql")),
    (2, include_str!("../migrations/002_csdi_type_name.sql")),
];

pub const SCHEMA_VERSION: i64 = 2;

impl Db {
    pub fn open(path: &Path) -> AppResult<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let owned = path.to_path_buf();
        let pool = SqlitePool::new(8, move || open_app_connection(&owned))?;
        let db = Self {
            pool: Arc::new(pool),
            path: path.to_path_buf(),
        };
        db.with_conn(|conn| migrate(conn).map(|_| ()))?;
        Ok(db)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Run a closure on a pooled connection on the current thread (blocking).
    pub fn with_conn<T>(&self, f: impl FnOnce(&mut Connection) -> AppResult<T>) -> AppResult<T> {
        let mut conn = self.pool.get()?;
        f(&mut conn)
    }

    /// Run a closure on a pooled connection on tokio's blocking thread pool.
    pub async fn call<T, F>(&self, f: F) -> AppResult<T>
    where
        F: FnOnce(&mut Connection) -> AppResult<T> + Send + 'static,
        T: Send + 'static,
    {
        let db = self.clone();
        tokio::task::spawn_blocking(move || db.with_conn(f)).await?
    }
}

fn open_app_connection(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_URI,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let _: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
    conn.execute_batch(
        "PRAGMA synchronous=NORMAL;
         PRAGMA foreign_keys=ON;
         PRAGMA cache_size=-16384;
         PRAGMA temp_store=MEMORY;",
    )?;
    Ok(conn)
}

/// Apply pending migrations; returns the resulting schema version.
pub fn migrate(conn: &mut Connection) -> AppResult<i64> {
    let mut version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    for (target, sql) in MIGRATIONS {
        if *target <= version {
            continue;
        }
        let tx = conn.transaction()?;
        tx.execute_batch(sql)
            .map_err(|e| AppError::internal(format!("migration {target} failed: {e}")))?;
        tx.pragma_update(None, "user_version", target)?;
        tx.commit()?;
        tracing::info!(version = target, "applied database migration");
        version = *target;
    }
    Ok(version)
}

pub fn get_setting(conn: &Connection, key: &str) -> AppResult<Option<String>> {
    use rusqlite::OptionalExtension;
    Ok(conn
        .query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .optional()?)
}

pub fn set_setting(conn: &Connection, key: &str, value: &str) -> AppResult<()> {
    conn.execute(
        "INSERT INTO settings (key, value, updated_at) VALUES (?1, ?2, datetime('now'))
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        [key, value],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrations_are_idempotent_and_seed_ua_blocks_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.db");
        let db = Db::open(&path).unwrap();
        drop(db);
        let db = Db::open(&path).unwrap();
        db.with_conn(|conn| {
            let mut conn2 = Connection::open(&path)?;
            assert_eq!(migrate(&mut conn2)?, SCHEMA_VERSION);
            let count: i64 =
                conn.query_row("SELECT COUNT(*) FROM ua_blocks", [], |row| row.get(0))?;
            assert_eq!(count, 2);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn pool_reuses_connections() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("app.db")).unwrap();
        for _ in 0..3 {
            db.with_conn(|conn| {
                conn.execute_batch("SELECT 1")?;
                Ok(())
            })
            .unwrap();
        }
        assert_eq!(db.pool.idle_count(), 1);
    }
}
