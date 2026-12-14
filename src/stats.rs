use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde::Serialize;

use crate::error::AppResult;

pub const ALL_DATASETS: &str = "__ALL__";
const WATERMARK: &str = "tile_stats";
const PRUNE_BATCH: i64 = 50_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Period {
    Daily,
    Weekly,
    Monthly,
}

impl Period {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "daily" | "day" => Some(Self::Daily),
            "weekly" | "week" => Some(Self::Weekly),
            "monthly" | "month" => Some(Self::Monthly),
            _ => None,
        }
    }

    pub fn table(self) -> &'static str {
        match self {
            Self::Daily => "tile_stats_daily",
            Self::Weekly => "tile_stats_weekly",
            Self::Monthly => "tile_stats_monthly",
        }
    }

    /// SQLite expression producing the period key from `ts` (UTC).
    pub fn key_expr(self) -> &'static str {
        match self {
            Self::Daily => "date(ts)",
            Self::Weekly => "strftime('%Y-W%W', ts)",
            Self::Monthly => "strftime('%Y-%m', ts)",
        }
    }

    pub const ALL: [Self; 3] = [Self::Daily, Self::Weekly, Self::Monthly];
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RollupResult {
    pub rows: i64,
    pub from_id: i64,
    pub to_id: i64,
}

pub fn watermark(conn: &Connection) -> AppResult<i64> {
    Ok(conn
        .query_row(
            "SELECT last_id FROM rollup_state WHERE name = ?1",
            [WATERMARK],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0))
}

/// Aggregate access-log rows added since the last run into the daily/weekly/monthly tables.
///
/// The original implementation re-aggregated the last two days every hour and *added* the result
/// to the totals, counting each row up to ~48 times. Here an id watermark guarantees every log row
/// is aggregated exactly once, so the rollup is safe to run at any frequency.
pub fn rollup(conn: &mut Connection) -> AppResult<RollupResult> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let from_id = watermark(&tx)?;
    let to_id: i64 = tx.query_row(
        "SELECT COALESCE(MAX(id), 0) FROM tile_access_log",
        [],
        |row| row.get(0),
    )?;
    if to_id <= from_id {
        return Ok(RollupResult {
            rows: 0,
            from_id,
            to_id: from_id,
        });
    }
    let rows: i64 = tx.query_row(
        "SELECT COUNT(*) FROM tile_access_log WHERE id > ?1 AND id <= ?2",
        [from_id, to_id],
        |row| row.get(0),
    )?;
    for period in Period::ALL {
        let table = period.table();
        let key = period.key_expr();
        for dataset_expr in ["dataset_id", "?3"] {
            let sql = format!(
                "INSERT INTO {table} (period_key, dataset_id, tile_count, bytes_total)
                 SELECT {key}, {dataset_expr}, COUNT(*), COALESCE(SUM(bytes), 0)
                 FROM tile_access_log
                 WHERE id > ?1 AND id <= ?2 AND ts IS NOT NULL
                 GROUP BY 1, 2
                 ON CONFLICT(period_key, dataset_id) DO UPDATE SET
                   tile_count  = tile_count  + excluded.tile_count,
                   bytes_total = bytes_total + excluded.bytes_total"
            );
            if dataset_expr == "?3" {
                tx.execute(&sql, rusqlite::params![from_id, to_id, ALL_DATASETS])?;
            } else {
                tx.execute(&sql, rusqlite::params![from_id, to_id])?;
            }
        }
    }
    tx.execute(
        "INSERT INTO rollup_state (name, last_id, updated_at) VALUES (?1, ?2, datetime('now'))
         ON CONFLICT(name) DO UPDATE SET last_id = excluded.last_id, updated_at = excluded.updated_at",
        rusqlite::params![WATERMARK, to_id],
    )?;
    tx.commit()?;
    Ok(RollupResult {
        rows,
        from_id,
        to_id,
    })
}

/// Delete raw tile log rows older than `days` that have already been rolled up, plus old WFS
/// log rows. Runs in batches to keep write locks short. Returns `(tile_rows, wfs_rows)` deleted.
pub fn prune_logs(conn: &mut Connection, days: u32) -> AppResult<(u64, u64)> {
    let cutoff = format!("-{days} days");
    let mut tile_deleted = 0u64;
    loop {
        let mark = watermark(conn)?;
        let n = conn.execute(
            "DELETE FROM tile_access_log WHERE id IN (
               SELECT id FROM tile_access_log
               WHERE id <= ?1 AND ts < datetime('now', ?2)
               LIMIT ?3)",
            rusqlite::params![mark, cutoff, PRUNE_BATCH],
        )?;
        tile_deleted += n as u64;
        if (n as i64) < PRUNE_BATCH {
            break;
        }
    }
    let mut wfs_deleted = 0u64;
    loop {
        let n = conn.execute(
            "DELETE FROM wfs_access_log WHERE id IN (
               SELECT id FROM wfs_access_log WHERE ts < datetime('now', ?1) LIMIT ?2)",
            rusqlite::params![cutoff, PRUNE_BATCH],
        )?;
        wfs_deleted += n as u64;
        if (n as i64) < PRUNE_BATCH {
            break;
        }
    }
    Ok((tile_deleted, wfs_deleted))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    fn insert(conn: &Connection, dataset: &str, bytes: i64, ts: &str) {
        conn.execute(
            "INSERT INTO tile_access_log (dataset_id, filename, ip, bytes, zoom, ts) VALUES (?1, 'f', '1.1.1.1', ?2, 1, ?3)",
            rusqlite::params![dataset, bytes, ts],
        )
        .unwrap();
    }

    fn daily(conn: &Connection, key: &str, dataset: &str) -> (i64, i64) {
        conn.query_row(
            "SELECT tile_count, bytes_total FROM tile_stats_daily WHERE period_key = ?1 AND dataset_id = ?2",
            [key, dataset],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    }

    #[test]
    fn rollup_counts_each_row_exactly_once() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("app.db")).unwrap();
        db.with_conn(|conn| {
            insert(conn, "a", 100, "2024-03-04 10:00:00");
            insert(conn, "a", 50, "2024-03-04 23:59:59");
            insert(conn, "b", 7, "2024-03-05 00:00:01");
            let first = rollup(conn)?;
            assert_eq!(first.rows, 3);
            // A second run with no new rows must not change any totals.
            assert_eq!(rollup(conn)?.rows, 0);
            insert(conn, "a", 1, "2024-03-04 12:00:00");
            assert_eq!(rollup(conn)?.rows, 1);

            assert_eq!(daily(conn, "2024-03-04", "a"), (3, 151));
            assert_eq!(daily(conn, "2024-03-05", "b"), (1, 7));
            assert_eq!(daily(conn, "2024-03-04", ALL_DATASETS), (3, 151));
            let monthly: (i64, i64) = conn.query_row(
                "SELECT tile_count, bytes_total FROM tile_stats_monthly WHERE period_key = '2024-03' AND dataset_id = '__ALL__'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(monthly, (4, 158));
            let weekly: String = conn.query_row(
                "SELECT period_key FROM tile_stats_weekly WHERE dataset_id = 'b'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(weekly, "2024-W10");
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn prune_keeps_rows_not_yet_rolled_up() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("app.db")).unwrap();
        db.with_conn(|conn| {
            insert(conn, "a", 1, "2000-01-01 00:00:00");
            assert_eq!(prune_logs(conn, 30)?.0, 0);
            rollup(conn)?;
            insert(conn, "a", 1, "2000-01-02 00:00:00");
            assert_eq!(prune_logs(conn, 30)?.0, 1);
            let left: i64 =
                conn.query_row("SELECT COUNT(*) FROM tile_access_log", [], |row| row.get(0))?;
            assert_eq!(left, 1);
            Ok(())
        })
        .unwrap();
    }
}
