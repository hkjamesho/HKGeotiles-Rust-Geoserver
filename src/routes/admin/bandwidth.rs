use std::collections::{HashMap, HashSet};

use axum::{
    Json,
    extract::{Query, State},
};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    error::{AppError, AppResult},
    logwriter::client_type,
    state::AppState,
    stats::{self, Period},
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BandwidthQuery {
    period: Option<String>,
    limit: Option<u32>,
    dataset_id: Option<String>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct StatRow {
    period_key: String,
    dataset_id: String,
    tile_count: i64,
    bytes_total: i64,
}

fn series(
    conn: &Connection,
    period: Period,
    limit: usize,
    dataset_filter: Option<&str>,
) -> AppResult<Vec<StatRow>> {
    let table = period.table();
    let watermark = stats::watermark(conn)?;
    let mut keys = Vec::new();
    if let Some(dataset_id) = dataset_filter {
        let mut stmt = conn.prepare(&format!(
            "SELECT period_key, dataset_id, tile_count, bytes_total FROM {table}
             WHERE dataset_id = ?1 ORDER BY period_key DESC LIMIT ?2"
        ))?;
        keys.extend(
            stmt.query_map(rusqlite::params![dataset_id, limit as i64], |row| {
                Ok(StatRow {
                    period_key: row.get(0)?,
                    dataset_id: row.get(1)?,
                    tile_count: row.get(2)?,
                    bytes_total: row.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?,
        );
        if watermark < 0 {
            return Err(AppError::internal("invalid stats watermark"));
        }
        let pending = pending_rows(conn, period, Some(dataset_id))?;
        for row in pending {
            merge(&mut keys, row);
        }
    } else {
        let mut stmt = conn.prepare(&format!(
            "SELECT period_key, dataset_id, tile_count, bytes_total FROM {table}
             WHERE dataset_id = ?1 ORDER BY period_key DESC LIMIT ?2"
        ))?;
        keys.extend(
            stmt.query_map(
                rusqlite::params![stats::ALL_DATASETS, limit as i64],
                |row| {
                    Ok(StatRow {
                        period_key: row.get(0)?,
                        dataset_id: row.get(1)?,
                        tile_count: row.get(2)?,
                        bytes_total: row.get(3)?,
                    })
                },
            )?
            .collect::<Result<Vec<_>, _>>()?,
        );
        for row in pending_rows(conn, period, None)? {
            merge(&mut keys, row);
        }
    }
    keys.sort_by(|a, b| b.period_key.cmp(&a.period_key));
    keys.truncate(limit);
    Ok(keys)
}

fn pending_rows(
    conn: &Connection,
    period: Period,
    dataset_filter: Option<&str>,
) -> AppResult<Vec<StatRow>> {
    let watermark = stats::watermark(conn)?;
    let key = period.key_expr();
    let sql = if let Some(dataset_id) = dataset_filter {
        let sql = format!(
            "SELECT {key}, dataset_id, COUNT(*), COALESCE(SUM(bytes), 0)
             FROM tile_access_log WHERE id > ?1 AND dataset_id = ?2 AND ts IS NOT NULL
             GROUP BY 1, 2"
        );
        let mut stmt = conn.prepare(&sql)?;
        return Ok(stmt
            .query_map(rusqlite::params![watermark, dataset_id], |row| {
                Ok(StatRow {
                    period_key: row.get(0)?,
                    dataset_id: row.get(1)?,
                    tile_count: row.get(2)?,
                    bytes_total: row.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?);
    } else {
        format!(
            "SELECT {key}, ?2, COUNT(*), COALESCE(SUM(bytes), 0)
             FROM tile_access_log WHERE id > ?1 AND ts IS NOT NULL GROUP BY 1"
        )
    };
    let mut stmt = conn.prepare(&sql)?;
    Ok(stmt
        .query_map(rusqlite::params![watermark, stats::ALL_DATASETS], |row| {
            Ok(StatRow {
                period_key: row.get(0)?,
                dataset_id: row.get(1)?,
                tile_count: row.get(2)?,
                bytes_total: row.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?)
}

fn merge(rows: &mut Vec<StatRow>, pending: StatRow) {
    if let Some(row) = rows
        .iter_mut()
        .find(|row| row.period_key == pending.period_key && row.dataset_id == pending.dataset_id)
    {
        row.tile_count += pending.tile_count;
        row.bytes_total += pending.bytes_total;
    } else {
        rows.push(pending);
    }
}

pub async fn tile_bandwidth(
    State(state): State<AppState>,
    Query(query): Query<BandwidthQuery>,
) -> AppResult<Json<Value>> {
    let period = Period::parse(query.period.as_deref().unwrap_or("daily"))
        .ok_or_else(|| AppError::bad_request("period must be daily, weekly, or monthly"))?;
    let limit = query.limit.unwrap_or(90).clamp(1, 1000) as usize;
    let dataset = query.dataset_id;
    let (rows, by_dataset) = state
        .db
        .call(move |conn| {
            let rows = series(conn, period, limit, dataset.as_deref())?;
            let by_dataset = if dataset.is_some() {
                Vec::new()
            } else {
                let table = period.table();
                let sql = format!(
                    "SELECT dataset_id, SUM(tile_count), SUM(bytes_total) FROM {table}
                     WHERE dataset_id != ?1 GROUP BY dataset_id ORDER BY SUM(bytes_total) DESC LIMIT 100"
                );
                let mut stmt = conn.prepare(&sql)?;
                let stored: Vec<Value> = stmt
                    .query_map([stats::ALL_DATASETS], |row| {
                        Ok(json!({
                            "datasetId": row.get::<_, String>(0)?,
                            "tileCount": row.get::<_, i64>(1)?,
                            "bytes": row.get::<_, i64>(2)?,
                        }))
                    })?
                    .collect::<Result<_, _>>()?;
                stored
            };
            Ok((rows, by_dataset))
        })
        .await?;
    Ok(Json(json!({
        "period": query.period.unwrap_or_else(|| "daily".to_owned()),
        "series": rows,
        "byDataset": by_dataset,
    })))
}

#[derive(Deserialize)]
pub struct PruneQuery {
    days: Option<u32>,
}

pub async fn prune(
    State(state): State<AppState>,
    Query(query): Query<PruneQuery>,
) -> AppResult<Json<Value>> {
    let days = query
        .days
        .unwrap_or(state.config.rollup.log_retention_days)
        .clamp(1, 3650);
    let (tile_rows, wfs_rows) = state
        .db
        .call(move |conn| stats::prune_logs(conn, days))
        .await?;
    Ok(Json(
        json!({"ok": true, "tileRows": tile_rows, "wfsRows": wfs_rows}),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessLogQuery {
    service: Option<String>,
    days: Option<u32>,
    limit: Option<usize>,
    ip: Option<String>,
    client_type: Option<String>,
}

pub async fn access_logs(
    State(state): State<AppState>,
    Query(query): Query<AccessLogQuery>,
) -> AppResult<Json<Value>> {
    let service = query.service.unwrap_or_else(|| "all".to_owned());
    if !matches!(service.as_str(), "all" | "tile" | "wfs") {
        return Err(AppError::bad_request("service must be all, tile, or wfs"));
    }
    let days = query.days.unwrap_or(7).clamp(1, 365);
    let limit = query.limit.unwrap_or(200).clamp(1, 1000);
    let requested_client_type = query.client_type.unwrap_or_default();
    let ip_filter = query.ip.unwrap_or_default().trim().to_ascii_lowercase();
    let data = state
        .db
        .call(move |conn| {
            let cutoff = format!("-{days} days");
            let mut log_stmt = conn.prepare(
                "SELECT id, service, ts, ip, target, request_type, status_code, bytes,
                        user_agent, referer, zoom
                 FROM (
                   SELECT id, 'tile' AS service, ts, ip,
                          dataset_id || ':' || filename AS target,
                          'GetTile' AS request_type, status_code, bytes,
                          user_agent, referer, zoom
                   FROM tile_access_log
                   UNION ALL
                   SELECT id, 'wfs' AS service, ts, ip, type_names AS target,
                          request_type, status_code, bytes, user_agent, referer, NULL AS zoom
                   FROM wfs_access_log
                 )
                 WHERE ts >= datetime('now', ?1) AND (?2 = 'all' OR service = ?2)
                 ORDER BY ts DESC, id DESC
                 LIMIT ?3",
            )?;
            let raw = log_stmt
                .query_map(
                    rusqlite::params![cutoff, service, (limit * 5).min(5000) as i64],
                    |row| {
                        let user_agent = row.get::<_, Option<String>>(8)?;
                        Ok(json!({
                            "id": row.get::<_, i64>(0)?,
                            "service": row.get::<_, String>(1)?,
                            "ts": row.get::<_, Option<String>>(2)?,
                            "ip": row.get::<_, String>(3)?,
                            "target": row.get::<_, String>(4)?,
                            "requestType": row.get::<_, String>(5)?,
                            "statusCode": row.get::<_, i64>(6)?,
                            "bytes": row.get::<_, i64>(7)?,
                            "userAgent": user_agent,
                            "referer": row.get::<_, Option<String>>(9)?,
                            "zoom": row.get::<_, Option<i64>>(10)?,
                        }))
                    },
                )?
                .collect::<Result<Vec<_>, _>>()?;
            let logs = raw
                .into_iter()
                .filter_map(|mut row| {
                    let kind = client_type(row["userAgent"].as_str());
                    if !requested_client_type.is_empty()
                        && !kind.eq_ignore_ascii_case(&requested_client_type)
                    {
                        return None;
                    }
                    if !ip_filter.is_empty()
                        && !row["ip"]
                            .as_str()
                            .unwrap_or_default()
                            .to_ascii_lowercase()
                            .contains(&ip_filter)
                    {
                        return None;
                    }
                    row["clientType"] = Value::String(kind.to_owned());
                    Some(row)
                })
                .take(limit)
                .collect::<Vec<_>>();

            let mut service_summary: HashMap<String, (i64, i64, HashSet<String>)> = HashMap::new();
            let mut clients: HashMap<String, i64> = HashMap::new();
            for (table, name) in [("tile_access_log", "tile"), ("wfs_access_log", "wfs")] {
                if service != "all" && service != name {
                    continue;
                }
                let sql = format!(
                    "SELECT ip, bytes, user_agent FROM {table} WHERE ts >= datetime('now', ?1)"
                );
                let mut stmt = conn.prepare(&sql)?;
                let mut rows = stmt.query([cutoff.as_str()])?;
                let mut ips = HashSet::new();
                let mut count = 0i64;
                let mut bytes = 0i64;
                while let Some(row) = rows.next()? {
                    let ip: String = row.get(0)?;
                    let used: i64 = row.get(1)?;
                    let user_agent: Option<String> = row.get(2)?;
                    ips.insert(ip);
                    count += 1;
                    bytes += used;
                    *clients
                        .entry(client_type(user_agent.as_deref()).to_owned())
                        .or_default() += 1;
                }
                service_summary.insert(name.to_owned(), (count, bytes, ips));
            }
            let total_requests: i64 = service_summary.values().map(|v| v.0).sum();
            let total_bytes: i64 = service_summary.values().map(|v| v.1).sum();
            let unique_ips = service_summary
                .values()
                .flat_map(|v| v.2.iter().cloned())
                .collect::<HashSet<_>>()
                .len();
            let by_service = service_summary
                .into_iter()
                .map(|(name, (requests, bytes, ips))| {
                    (
                        name,
                        json!({"requests": requests, "bytes": bytes, "uniqueIps": ips.len()}),
                    )
                })
                .collect::<serde_json::Map<_, _>>();
            Ok(json!({
                "days": days,
                "logs": logs,
                "summary": {
                    "requests": total_requests,
                    "bytes": total_bytes,
                    "uniqueIps": unique_ips,
                    "byService": by_service,
                    "byClientType": clients,
                }
            }))
        })
        .await?;
    Ok(Json(data))
}

pub async fn diag(State(state): State<AppState>) -> AppResult<Json<Value>> {
    let data = state
        .db
        .call(|conn| {
            let tile: i64 =
                conn.query_row("SELECT COUNT(*) FROM tile_access_log", [], |row| row.get(0))?;
            let wfs: i64 =
                conn.query_row("SELECT COUNT(*) FROM wfs_access_log", [], |row| row.get(0))?;
            let mut stmt = conn.prepare(
                "SELECT dataset_id, COUNT(*), COALESCE(SUM(bytes), 0)
                 FROM tile_access_log GROUP BY dataset_id ORDER BY COUNT(*) DESC LIMIT 100",
            )?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(json!({
                        "datasetId": row.get::<_, String>(0)?,
                        "rows": row.get::<_, i64>(1)?,
                        "bytes": row.get::<_, i64>(2)?,
                    }))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(json!({"tileRows": tile, "wfsRows": wfs, "byDataset": rows}))
        })
        .await?;
    Ok(Json(data))
}

pub async fn dataset_stats(State(state): State<AppState>) -> AppResult<Json<Value>> {
    let dir = state.config.storage.mbtiles_dir.clone();
    let result = state
        .db
        .call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT d.id, d.name_en, COUNT(m.id), COALESCE(SUM(m.file_size), 0),
                        COALESCE(SUM(m.tile_count), 0)
                 FROM datasets d LEFT JOIN dataset_mbtiles m ON m.dataset_id = d.id
                 WHERE d.source_type = 'mbtiles' OR m.id IS NOT NULL
                 GROUP BY d.id ORDER BY d.sort_order, d.name_en COLLATE NOCASE",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })?;
            let mut data = Vec::new();
            for row in rows {
                let (id, name, segments, file_bytes, tile_count) = row?;
                let mut file_stmt = conn.prepare(
                    "SELECT mbtiles_filename FROM dataset_mbtiles WHERE dataset_id = ?1",
                )?;
                let filenames = file_stmt
                    .query_map([&id], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                let disk_bytes: u64 = filenames
                    .iter()
                    .filter_map(|f| std::fs::metadata(dir.join(f)).ok())
                    .map(|m| m.len())
                    .sum();
                data.push(json!({
                    "datasetId": id,
                    "nameEn": name,
                    "segments": segments,
                    "fileBytes": file_bytes,
                    "diskBytes": disk_bytes,
                    "tileCount": tile_count,
                }));
            }
            Ok(data)
        })
        .await?;
    Ok(Json(json!({"datasets": result})))
}

pub async fn run_rollup_now(State(state): State<AppState>) -> AppResult<Json<Value>> {
    let result = state.db.call(stats::rollup).await?;
    Ok(Json(json!({"ok": true, "result": result})))
}
