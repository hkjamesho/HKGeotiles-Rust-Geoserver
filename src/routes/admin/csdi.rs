use std::collections::HashMap;

use axum::{Json, extract::State};
use rusqlite::{OptionalExtension, types::Value as SqlValue};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::body_id;
use crate::{
    db,
    error::{AppError, AppResult},
    routes::{
        JsonBody,
        datasets::{CSDI_COLUMNS, CsdiLayer, dept_visibility},
        patch::{self, FieldKind, field},
    },
    state::{AppState, SETTING_CSDI_DEPT_VISIBILITY},
};

const CSDI_FIELDS: &[patch::Field] = &[
    field("sourceId", "source_id", FieldKind::OptText),
    field("dept", "dept", FieldKind::Text),
    field("titleEn", "title_en", FieldKind::Text),
    field("titleZh", "title_zh", FieldKind::Text),
    field("description", "description", FieldKind::Text),
    field("serviceUrl", "service_url", FieldKind::Text),
    field("serviceType", "service_type", FieldKind::Text),
    field("category", "category", FieldKind::Text),
    field("featureCount", "feature_count", FieldKind::OptInt),
    field("isActive", "is_active", FieldKind::Bool),
    field("sortOrder", "sort_order", FieldKind::Int),
];

fn query_layers(conn: &rusqlite::Connection) -> AppResult<Vec<CsdiLayer>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {CSDI_COLUMNS} FROM csdi_layers ORDER BY dept, sort_order, title_en"
    ))?;
    Ok(stmt
        .query_map([], CsdiLayer::from_row)?
        .collect::<Result<Vec<_>, _>>()?)
}

pub async fn list(State(state): State<AppState>) -> AppResult<Json<Vec<CsdiLayer>>> {
    Ok(Json(state.db.call(|conn| query_layers(conn)).await?))
}

fn create_layer(conn: &rusqlite::Connection, body: &Map<String, Value>) -> AppResult<String> {
    let id = body
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|id| crate::util::is_valid_id(id))
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let values = patch::collect(CSDI_FIELDS, body)?;
    let required = values.iter().any(|(column, _)| *column == "service_url");
    if !required {
        return Err(AppError::bad_request("serviceUrl is required"));
    }
    let mut columns = vec!["id"];
    columns.extend(values.iter().map(|(column, _)| *column));
    let placeholders: Vec<_> = (1..=columns.len()).map(|i| format!("?{i}")).collect();
    let sql = format!(
        "INSERT INTO csdi_layers ({}) VALUES ({})",
        columns.join(", "),
        placeholders.join(", ")
    );
    let mut params = vec![SqlValue::Text(id.clone())];
    params.extend(values.into_iter().map(|(_, value)| value));
    conn.execute(&sql, rusqlite::params_from_iter(params))?;
    Ok(id)
}

pub async fn create(
    State(state): State<AppState>,
    JsonBody(body): JsonBody<Map<String, Value>>,
) -> AppResult<Json<Value>> {
    let id = state.db.call(move |conn| create_layer(conn, &body)).await?;
    Ok(Json(json!({"ok": true, "id": id})))
}

pub async fn update(
    State(state): State<AppState>,
    JsonBody(body): JsonBody<Map<String, Value>>,
) -> AppResult<Json<Value>> {
    let id = body_id(&body, &["id"])?;
    let values = patch::collect(CSDI_FIELDS, &body)?;
    let key = id.clone();
    let updated = state
        .db
        .call(move |conn| patch::update(conn, "csdi_layers", "id", &key, &values, true))
        .await?;
    if updated == 0 {
        return Err(AppError::not_found("CSDI layer not found"));
    }
    Ok(Json(json!({"ok": true, "id": id})))
}

pub async fn remove(
    State(state): State<AppState>,
    JsonBody(body): JsonBody<Map<String, Value>>,
) -> AppResult<Json<Value>> {
    let id = body_id(&body, &["id"])?;
    let rows = state
        .db
        .call(move |conn| Ok(conn.execute("DELETE FROM csdi_layers WHERE id = ?1", [&id])?))
        .await?;
    if rows == 0 {
        return Err(AppError::not_found("CSDI layer not found"));
    }
    Ok(Json(json!({"ok": true})))
}

fn normalize_key(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| value.get(*key))
        .and_then(|v| v.as_str().map(str::to_owned))
}

fn import_values(item: &Value) -> AppResult<Map<String, Value>> {
    let mut map = Map::new();
    let candidates: &[(&str, &[&str])] = &[
        (
            "sourceId",
            &["sourceId", "source_id", "id", "objectid", "OBJECTID"],
        ),
        (
            "dept",
            &["dept", "department", "departmentName", "department_name"],
        ),
        (
            "titleEn",
            &["titleEn", "title_en", "nameEn", "name_en", "title", "name"],
        ),
        ("titleZh", &["titleZh", "title_zh", "nameZh", "name_zh"]),
        ("description", &["description", "abstract", "summary"]),
        ("serviceUrl", &["serviceUrl", "service_url", "url", "URL"]),
        ("serviceType", &["serviceType", "service_type", "type"]),
        ("category", &["category", "theme"]),
    ];
    for (field, keys) in candidates {
        if let Some(value) = normalize_key(item, keys) {
            map.insert((*field).to_owned(), Value::String(value));
        }
    }
    if !map.contains_key("serviceUrl") {
        return Err(AppError::bad_request(
            "each catalogue item must include a service URL",
        ));
    }
    Ok(map)
}

pub async fn catalogue_import(
    State(state): State<AppState>,
    JsonBody(value): JsonBody<Value>,
) -> AppResult<Json<Value>> {
    let items = value
        .as_array()
        .or_else(|| value.get("layers").and_then(Value::as_array))
        .ok_or_else(|| AppError::bad_request("expected an array or an object with a layers array"))?
        .clone();
    if items.len() > 20_000 {
        return Err(AppError::PayloadTooLarge(
            "catalogue contains too many rows".to_owned(),
        ));
    }
    let imported = state
        .db
        .call(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let mut inserted = 0usize;
            let mut skipped = 0usize;
            for item in &items {
                let map = match import_values(item) {
                    Ok(map) => map,
                    Err(_) => {
                        skipped += 1;
                        continue;
                    }
                };
                let service_url = map
                    .get("serviceUrl")
                    .and_then(Value::as_str)
                    .expect("validated service URL")
                    .trim()
                    .to_owned();
                let source_id = map
                    .get("sourceId")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let existing: Option<String> = if let Some(source_id) = &source_id {
                    tx.query_row(
                        "SELECT id FROM csdi_layers WHERE source_id = ?1 LIMIT 1",
                        [source_id],
                        |row| row.get(0),
                    )
                    .optional()?
                } else {
                    None
                }
                .or(tx
                    .query_row(
                        "SELECT id FROM csdi_layers WHERE service_url = ?1 LIMIT 1",
                        [&service_url],
                        |row| row.get(0),
                    )
                    .optional()?);
                if let Some(id) = existing {
                    let values = patch::collect(CSDI_FIELDS, &map)?;
                    patch::update(&tx, "csdi_layers", "id", &id, &values, true)?;
                } else {
                    create_layer(&tx, &map)?;
                }
                inserted += 1;
            }
            tx.commit()?;
            Ok(json!({"processed": inserted, "skipped": skipped}))
        })
        .await?;
    Ok(Json(json!({"ok": true, "result": imported})))
}

pub async fn dedup(State(state): State<AppState>) -> AppResult<Json<Value>> {
    let removed = state
        .db
        .call(|conn| {
            Ok(conn.execute(
                "DELETE FROM csdi_layers WHERE rowid NOT IN (
                   SELECT MIN(rowid) FROM csdi_layers
                   WHERE trim(service_url) != ''
                   GROUP BY lower(rtrim(trim(service_url), '/'))
                 )",
                [],
            )?)
        })
        .await?;
    Ok(Json(json!({"ok": true, "removed": removed})))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeBody {
    limit: Option<usize>,
}

pub async fn probe_counts(
    State(state): State<AppState>,
    JsonBody(body): JsonBody<ProbeBody>,
) -> AppResult<Json<Value>> {
    let limit = body.limit.unwrap_or(500).clamp(1, 500);
    let layers = state
        .db
        .call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, service_url FROM csdi_layers WHERE service_type LIKE '%arcgis%'
                 ORDER BY id LIMIT ?1",
            )?;
            Ok(stmt
                .query_map([limit as i64], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?)
        })
        .await?;
    let client = state.http.clone();
    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(6));
    let mut tasks = tokio::task::JoinSet::new();
    for (id, url) in layers {
        let client = client.clone();
        let permit = semaphore.clone();
        tasks.spawn(async move {
            let result = async {
                let _permit = permit
                    .acquire_owned()
                    .await
                    .map_err(|error| error.to_string())?;
                let mut endpoint = url.trim_end_matches('/').to_owned();
                if !endpoint.ends_with("/query") {
                    endpoint.push_str("/query");
                }
                let parsed = reqwest::Url::parse(&endpoint).map_err(|error| error.to_string())?;
                if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                    return Err("service URL must use HTTP or HTTPS".to_owned());
                }
                let response = client
                    .get(parsed)
                    .query(&[("where", "1=1"), ("returnCountOnly", "true"), ("f", "json")])
                    .send()
                    .await
                    .map_err(|error| error.to_string())?
                    .error_for_status()
                    .map_err(|error| error.to_string())?;
                let value: Value = response.json().await.map_err(|error| error.to_string())?;
                value.get("count").and_then(Value::as_i64).ok_or_else(|| {
                    "FeatureServer response did not contain an integer count".to_owned()
                })
            }
            .await;
            (id, result)
        });
    }
    let mut results = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        let (id, result) = joined.map_err(AppError::internal)?;
        match result {
            Ok(count) => {
                let key = id.clone();
                state
                    .db
                    .call(move |conn| {
                        conn.execute(
                            "UPDATE csdi_layers SET feature_count = ?1, count_checked_at = datetime('now')
                             WHERE id = ?2",
                            rusqlite::params![count, key],
                        )?;
                        Ok(())
                    })
                    .await?;
                results.push(json!({"id": id, "featureCount": count}));
            }
            Err(error) => results.push(json!({"id": id, "error": error})),
        }
    }
    Ok(Json(json!({"checked": results.len(), "results": results})))
}

pub async fn get_visibility(State(state): State<AppState>) -> AppResult<Json<Value>> {
    let visibility = state.db.call(|conn| dept_visibility(conn)).await?;
    Ok(Json(json!({"visibility": visibility})))
}

pub async fn patch_visibility(
    State(state): State<AppState>,
    JsonBody(body): JsonBody<HashMap<String, bool>>,
) -> AppResult<Json<Value>> {
    let changes = body;
    let result = state
        .db
        .call(move |conn| {
            let mut merged = dept_visibility(conn)?;
            merged.extend(changes);
            db::set_setting(
                conn,
                SETTING_CSDI_DEPT_VISIBILITY,
                &serde_json::to_string(&merged)?,
            )?;
            Ok(merged)
        })
        .await?;
    Ok(Json(json!({"ok": true, "visibility": result})))
}
