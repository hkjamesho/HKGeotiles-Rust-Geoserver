use std::convert::Infallible;

use axum::{
    Json,
    extract::{Query, State},
    response::sse::{Event, KeepAlive, Sse},
};
use futures_util::{Stream, StreamExt};
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio_stream::wrappers::BroadcastStream;

use super::int_id;
use crate::{
    error::{AppError, AppResult},
    routes::{JsonBody, ok},
    state::AppState,
    util::sql_now,
};

pub async fn list_blocks(State(state): State<AppState>) -> AppResult<Json<Value>> {
    let rows = state
        .db
        .call(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, pattern, note, created_at FROM ua_blocks
                 WHERE deleted_at IS NULL ORDER BY created_at DESC, id DESC",
            )?;
            Ok(stmt
                .query_map([], |row| {
                    Ok(json!({
                        "id": row.get::<_, i64>(0)?,
                        "pattern": row.get::<_, String>(1)?,
                        "note": row.get::<_, Option<String>>(2)?,
                        "createdAt": row.get::<_, Option<String>>(3)?,
                    }))
                })?
                .collect::<Result<Vec<_>, _>>()?)
        })
        .await?;
    Ok(Json(json!({"blocks": rows, "enabled": state.ua.enabled()})))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UaBlockBody {
    pattern: String,
    note: Option<String>,
}

pub async fn add_block(
    State(state): State<AppState>,
    JsonBody(body): JsonBody<UaBlockBody>,
) -> AppResult<Json<Value>> {
    let pattern = body.pattern.trim().to_owned();
    if pattern.is_empty() || pattern.len() > 512 {
        return Err(AppError::bad_request(
            "pattern must contain 1 to 512 characters",
        ));
    }
    let lower = pattern.to_lowercase();
    let note = body.note.map(|value| value.trim().to_owned());
    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO ua_blocks (pattern, note) VALUES (?1, ?2)",
                rusqlite::params![lower, note],
            )?;
            Ok(())
        })
        .await?;
    state.reload_runtime().await?;
    Ok(ok())
}

#[derive(Deserialize)]
pub struct BlockQuery {
    id: Option<i64>,
}

pub async fn delete_block(
    State(state): State<AppState>,
    Query(query): Query<BlockQuery>,
) -> AppResult<Json<Value>> {
    let id = query
        .id
        .filter(|value| *value > 0)
        .ok_or_else(|| AppError::bad_request("valid block id is required"))?;
    let deleted = state
        .db
        .call(move |conn| {
            Ok(conn.execute(
                "UPDATE ua_blocks SET deleted_at = ?1 WHERE id = ?2 AND deleted_at IS NULL",
                rusqlite::params![sql_now(), id],
            )?)
        })
        .await?;
    if deleted == 0 {
        return Err(AppError::not_found("user-agent block not found"));
    }
    state.reload_runtime().await?;
    Ok(ok())
}

pub async fn get_toggle(State(state): State<AppState>) -> Json<Value> {
    Json(json!({"enabled": state.ua.enabled()}))
}

#[derive(Deserialize)]
pub struct ToggleBody {
    enabled: bool,
}

pub async fn set_toggle(
    State(state): State<AppState>,
    JsonBody(body): JsonBody<ToggleBody>,
) -> AppResult<Json<Value>> {
    let enabled = body.enabled;
    state
        .db
        .call(move |conn| {
            crate::db::set_setting(
                conn,
                crate::state::SETTING_UA_ENABLED,
                if enabled { "1" } else { "0" },
            )
        })
        .await?;
    state.ua.set_enabled(enabled);
    Ok(Json(json!({"ok": true, "enabled": enabled})))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IncidentsQuery {
    status: Option<String>,
    limit: Option<u32>,
    offset: Option<u32>,
}

pub async fn list_incidents(
    State(state): State<AppState>,
    Query(query): Query<IncidentsQuery>,
) -> AppResult<Json<Value>> {
    let status = query.status.filter(|s| s != "all");
    if status
        .as_deref()
        .is_some_and(|s| !matches!(s, "new" | "reviewed" | "ignored" | "blocked"))
    {
        return Err(AppError::bad_request("invalid incident status"));
    }
    let limit = query.limit.unwrap_or(100).clamp(1, 1000);
    let offset = query.offset.unwrap_or(0);
    let data = state
        .db
        .call(move |conn| {
            let (sql, params): (&str, Vec<rusqlite::types::Value>) = match &status {
                Some(status) => (
                    "SELECT id, ip, user_agent, path, status, created_at FROM ua_incidents
                     WHERE status = ?1 ORDER BY created_at DESC, id DESC LIMIT ?2 OFFSET ?3",
                    vec![
                        status.clone().into(),
                        i64::from(limit).into(),
                        i64::from(offset).into(),
                    ],
                ),
                None => (
                    "SELECT id, ip, user_agent, path, status, created_at FROM ua_incidents
                     ORDER BY created_at DESC, id DESC LIMIT ?1 OFFSET ?2",
                    vec![i64::from(limit).into(), i64::from(offset).into()],
                ),
            };
            let mut stmt = conn.prepare(sql)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(params), |row| {
                    Ok(json!({
                        "id": row.get::<_, i64>(0)?,
                        "ip": row.get::<_, String>(1)?,
                        "userAgent": row.get::<_, String>(2)?,
                        "path": row.get::<_, String>(3)?,
                        "status": row.get::<_, String>(4)?,
                        "createdAt": row.get::<_, Option<String>>(5)?,
                    }))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let mut counts = serde_json::Map::new();
            for value in ["new", "reviewed", "ignored", "blocked"] {
                let count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM ua_incidents WHERE status = ?1",
                    [value],
                    |row| row.get(0),
                )?;
                counts.insert(value.to_owned(), json!(count));
            }
            Ok((rows, counts))
        })
        .await?;
    Ok(Json(
        json!({"incidents": data.0, "counts": data.1, "limit": limit, "offset": offset}),
    ))
}

fn incident_status(value: Option<&Value>) -> AppResult<String> {
    let status = value
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| AppError::bad_request("status is required"))?;
    if !matches!(status.as_str(), "new" | "reviewed" | "ignored" | "blocked") {
        return Err(AppError::bad_request("invalid incident status"));
    }
    Ok(status)
}

pub async fn update_incidents(
    State(state): State<AppState>,
    JsonBody(body): JsonBody<Map<String, Value>>,
) -> AppResult<Json<Value>> {
    let status = incident_status(body.get("status"))?;
    let ids: Vec<i64> = if let Some(array) = body.get("ids").and_then(Value::as_array) {
        array
            .iter()
            .map(|value| int_id(Some(value)))
            .collect::<AppResult<_>>()?
    } else {
        vec![int_id(body.get("id"))?]
    };
    let updated = state
        .db
        .call(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let mut changed = 0usize;
            for id in ids {
                changed += tx.execute(
                    "UPDATE ua_incidents SET status = ?1 WHERE id = ?2",
                    rusqlite::params![status, id],
                )?;
            }
            tx.commit()?;
            Ok(changed)
        })
        .await?;
    Ok(Json(json!({"ok": true, "updated": updated})))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteIncidentsQuery {
    id: Option<i64>,
    status: Option<String>,
    all: Option<String>,
}

pub async fn delete_incidents(
    State(state): State<AppState>,
    Query(query): Query<DeleteIncidentsQuery>,
) -> AppResult<Json<Value>> {
    let deleted = state
        .db
        .call(move |conn| {
            let changed = if let Some(id) = query.id.filter(|id| *id > 0) {
                conn.execute("DELETE FROM ua_incidents WHERE id = ?1", [id])?
            } else if let Some(status) = query.status {
                if !matches!(status.as_str(), "new" | "reviewed" | "ignored" | "blocked") {
                    return Err(AppError::bad_request("invalid incident status"));
                }
                conn.execute("DELETE FROM ua_incidents WHERE status = ?1", [status])?
            } else if query.all.as_deref() == Some("true") || query.all.as_deref() == Some("1") {
                conn.execute("DELETE FROM ua_incidents", [])?
            } else {
                return Err(AppError::bad_request("id, status, or all=true is required"));
            };
            Ok(changed)
        })
        .await?;
    Ok(Json(json!({"ok": true, "deleted": deleted})))
}

pub async fn block_from_incident(
    State(state): State<AppState>,
    JsonBody(body): JsonBody<Map<String, Value>>,
) -> AppResult<Json<Value>> {
    let id = int_id(body.get("id"))?;
    let pattern_override = body
        .get("pattern")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let incident: Option<(String, String)> = state
        .db
        .call(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT ip, user_agent FROM ua_incidents WHERE id = ?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?)
        })
        .await?;
    let (ip, user_agent) = incident.ok_or_else(|| AppError::not_found("incident not found"))?;
    let pattern = pattern_override.unwrap_or(user_agent);
    if pattern.is_empty() || pattern.len() > 512 {
        return Err(AppError::bad_request(
            "pattern must contain 1 to 512 characters",
        ));
    }
    let lower = pattern.to_lowercase();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT INTO ua_blocks (pattern, note) VALUES (?1, ?2)",
                rusqlite::params![lower, format!("incident {id} ({ip})")],
            )?;
            conn.execute(
                "UPDATE ua_incidents SET status = 'blocked' WHERE id = ?1",
                [id],
            )?;
            Ok(())
        })
        .await?;
    state.reload_runtime().await?;
    Ok(Json(json!({"ok": true, "pattern": pattern})))
}

pub async fn live(
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let stream = BroadcastStream::new(state.live.subscribe()).filter_map(|event| async move {
        match event {
            Ok(event) => serde_json::to_string(&event)
                .ok()
                .map(|data| Ok(Event::default().data(data))),
            Err(_) => None,
        }
    });
    let shutdown = state.shutdown_signal();
    let stream = Box::pin(stream);
    let stream = futures_util::stream::unfold(
        (stream, shutdown),
        |(mut stream, mut shutdown)| async move {
            tokio::select! {
                item = stream.next() => item.map(|item| (item, (stream, shutdown))),
                _ = shutdown.changed() => None,
            }
        },
    );
    Sse::new(stream).keep_alive(KeepAlive::default())
}
