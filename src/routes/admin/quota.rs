use std::net::IpAddr;

use axum::{
    Json,
    extract::{Path, Query, State},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    error::{AppError, AppResult},
    quota::{Ban, QuotaLimits, QuotaScope, parse_block_entry},
    routes::{JsonBody, ok},
    state::AppState,
    util::{now_ms, parse_sql_ts, sql_now, sql_ts},
};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Quotas {
    tile: QuotaLimits,
    wfs: QuotaLimits,
}

async fn get_limits(state: &AppState) -> AppResult<Quotas> {
    let (tile, wfs) = state
        .db
        .call(|conn| crate::state::load_quota_limits(conn))
        .await?;
    Ok(Quotas { tile, wfs })
}

pub async fn get_tile_quota(State(state): State<AppState>) -> AppResult<Json<QuotaLimits>> {
    Ok(Json(get_limits(&state).await?.tile))
}

pub async fn get_wfs_quota(State(state): State<AppState>) -> AppResult<Json<QuotaLimits>> {
    Ok(Json(get_limits(&state).await?.wfs))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaBody {
    hourly_limit_bytes: Option<u64>,
    daily_limit_bytes: Option<u64>,
    per_minute_limit: Option<u32>,
}

async fn put_limits(
    state: &AppState,
    scope: QuotaScope,
    body: QuotaBody,
) -> AppResult<Json<Value>> {
    let current = get_limits(state).await?;
    let limits = match scope {
        QuotaScope::Tile => current.tile,
        QuotaScope::Wfs => current.wfs,
    };
    let next = QuotaLimits {
        hourly_limit_bytes: body.hourly_limit_bytes.unwrap_or(limits.hourly_limit_bytes),
        daily_limit_bytes: body.daily_limit_bytes.unwrap_or(limits.daily_limit_bytes),
        per_minute_limit: body.per_minute_limit.unwrap_or(limits.per_minute_limit),
    };
    let scope_copy = scope;
    state
        .db
        .call(move |conn| {
            let (hourly_col, daily_col, minute_col) = match scope_copy {
                QuotaScope::Tile => (
                    "hourly_limit_bytes",
                    "daily_limit_bytes",
                    "per_minute_limit",
                ),
                QuotaScope::Wfs => (
                    "wfs_hourly_limit_bytes",
                    "wfs_daily_limit_bytes",
                    "wfs_per_minute_limit",
                ),
            };
            let sql = format!(
                "UPDATE ip_quota_config SET {hourly_col} = ?1, {daily_col} = ?2,
                 {minute_col} = ?3, updated_at = datetime('now') WHERE id = 1"
            );
            conn.execute(
                &sql,
                rusqlite::params![
                    next.hourly_limit_bytes.min(i64::MAX as u64) as i64,
                    next.daily_limit_bytes.min(i64::MAX as u64) as i64,
                    next.per_minute_limit
                ],
            )?;
            Ok(())
        })
        .await?;
    state.quota(scope).set_limits(next);
    Ok(Json(json!({"ok": true, "limits": next})))
}

pub async fn put_tile_quota(
    State(state): State<AppState>,
    JsonBody(body): JsonBody<QuotaBody>,
) -> AppResult<Json<Value>> {
    put_limits(&state, QuotaScope::Tile, body).await
}

pub async fn put_wfs_quota(
    State(state): State<AppState>,
    JsonBody(body): JsonBody<QuotaBody>,
) -> AppResult<Json<Value>> {
    put_limits(&state, QuotaScope::Wfs, body).await
}

fn ban_value(ip: IpAddr, ban: Ban) -> Value {
    json!({
        "ip": ip.to_string(),
        "banType": ban.ban_type,
        "bytesUsed": ban.bytes_used,
        "bannedAt": sql_ts(ban.banned_at),
        "expiresAt": sql_ts(ban.expires_at),
    })
}

async fn list_bans(state: &AppState, scope: QuotaScope) -> AppResult<Vec<Value>> {
    let scope_name = scope.as_str().to_owned();
    let persisted = state
        .db
        .call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT ip, ban_type, bytes_used, banned_at, expires_at
                 FROM ip_quota_bans WHERE scope = ?1 AND released_at IS NULL
                   AND expires_at > datetime('now') ORDER BY banned_at DESC",
            )?;
            let rows = stmt.query_map([scope_name], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await?;
    let mut bans = Vec::new();
    for (ip, kind, bytes, start, end) in persisted {
        let (Ok(ip), Some(ban_type), Some(expires_at)) = (
            ip.parse::<IpAddr>(),
            crate::quota::BanType::parse(&kind),
            parse_sql_ts(&end),
        ) else {
            continue;
        };
        let ban = Ban {
            ban_type,
            bytes_used: bytes.max(0) as u64,
            banned_at: start.as_deref().and_then(parse_sql_ts).unwrap_or(0),
            expires_at,
        };
        bans.push(ban_value(ip, ban));
    }
    // Include any just-created in-memory bans not flushed to SQLite yet.
    for (ip, ban) in state.quota(scope).active_bans(now_ms()) {
        if !bans.iter().any(|entry| entry["ip"] == ip.to_string()) {
            bans.push(ban_value(ip, ban));
        }
    }
    Ok(bans)
}

pub async fn tile_bans(State(state): State<AppState>) -> AppResult<Json<Value>> {
    let bans = list_bans(&state, QuotaScope::Tile).await?;
    let usage: Vec<_> = state
        .tile_quota
        .top_usage(now_ms(), 50)
        .into_iter()
        .map(|(ip, window)| {
            json!({
                "ip": ip.to_string(),
                "hourBytes": window.hour_bytes,
                "dayBytes": window.day_bytes,
                "minuteRequests": window.min_reqs,
            })
        })
        .collect();
    Ok(Json(json!({"bans": bans, "topUsage": usage})))
}

pub async fn wfs_bans(State(state): State<AppState>) -> AppResult<Json<Value>> {
    Ok(Json(
        json!({"bans": list_bans(&state, QuotaScope::Wfs).await?}),
    ))
}

async fn release(state: &AppState, scope: QuotaScope, raw_ip: &str) -> AppResult<Json<Value>> {
    let ip: IpAddr = raw_ip
        .parse()
        .map_err(|_| AppError::bad_request("invalid IP address"))?;
    state.quota(scope).release(ip);
    let scope_name = scope.as_str().to_owned();
    let ip_string = ip.to_string();
    let changed = state
        .db
        .call(move |conn| {
            Ok(conn.execute(
                "UPDATE ip_quota_bans SET released_at = ?1
                 WHERE scope = ?2 AND ip = ?3 AND released_at IS NULL",
                rusqlite::params![sql_now(), scope_name, ip_string],
            )?)
        })
        .await?;
    Ok(Json(json!({"ok": true, "released": changed > 0})))
}

pub async fn release_tile_ban(
    State(state): State<AppState>,
    Path(ip): Path<String>,
) -> AppResult<Json<Value>> {
    release(&state, QuotaScope::Tile, &ip).await
}

#[derive(Deserialize)]
pub struct IpQuery {
    ip: Option<String>,
}

pub async fn release_wfs_ban(
    State(state): State<AppState>,
    Query(query): Query<IpQuery>,
) -> AppResult<Json<Value>> {
    let ip = query
        .ip
        .ok_or_else(|| AppError::bad_request("ip is required"))?;
    release(&state, QuotaScope::Wfs, &ip).await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BlockRow {
    id: i64,
    cidr: String,
    note: Option<String>,
    created_at: Option<String>,
}

pub async fn list_blocks(State(state): State<AppState>) -> AppResult<Json<Value>> {
    let rows = state
        .db
        .call(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, cidr, note, created_at FROM ip_manual_blocks
                 WHERE deleted_at IS NULL ORDER BY created_at DESC, id DESC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(BlockRow {
                    id: row.get(0)?,
                    cidr: row.get(1)?,
                    note: row.get(2)?,
                    created_at: row.get(3)?,
                })
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await?;
    Ok(Json(json!({"blocks": rows})))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockBody {
    cidr: String,
    note: Option<String>,
}

pub async fn add_block(
    State(state): State<AppState>,
    JsonBody(body): JsonBody<BlockBody>,
) -> AppResult<Json<Value>> {
    if parse_block_entry(&body.cidr).is_none() {
        return Err(AppError::bad_request(
            "cidr must be a valid IP address or CIDR range",
        ));
    }
    let cidr = body.cidr.trim().to_owned();
    let note = body.note.map(|s| s.trim().to_owned());
    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO ip_manual_blocks (cidr, note) VALUES (?1, ?2)",
                rusqlite::params![cidr, note],
            )?;
            Ok(())
        })
        .await?;
    state.reload_runtime().await?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
pub struct BlockIdQuery {
    id: Option<i64>,
}

pub async fn delete_block(
    State(state): State<AppState>,
    Query(query): Query<BlockIdQuery>,
) -> AppResult<Json<Value>> {
    let id = query
        .id
        .filter(|id| *id > 0)
        .ok_or_else(|| AppError::bad_request("valid block id is required"))?;
    let rows = state
        .db
        .call(move |conn| {
            Ok(conn.execute(
                "UPDATE ip_manual_blocks SET deleted_at = ?1 WHERE id = ?2 AND deleted_at IS NULL",
                rusqlite::params![sql_now(), id],
            )?)
        })
        .await?;
    if rows == 0 {
        return Err(AppError::not_found("IP block not found"));
    }
    state.reload_runtime().await?;
    Ok(ok())
}
