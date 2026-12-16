use axum::{
    Json,
    extract::{Query, State},
};
use rusqlite::{Connection, OptionalExtension, types::Value as SqlValue};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{IdQuery, body_id};
use crate::{
    error::{AppError, AppResult},
    routes::{
        JsonBody,
        datasets::{DATASET_FIELDS, Dataset, get_dataset, query_datasets},
        patch,
    },
    state::AppState,
};

pub async fn list(State(state): State<AppState>) -> AppResult<Json<Vec<Dataset>>> {
    let datasets = state
        .db
        .call(|conn| query_datasets(conn, "ORDER BY sort_order, name_en COLLATE NOCASE"))
        .await?;
    Ok(Json(datasets))
}

pub async fn featured(State(state): State<AppState>) -> AppResult<Json<Vec<Dataset>>> {
    let datasets = state
        .db
        .call(|conn| {
            query_datasets(
                conn,
                "WHERE is_featured = 1 ORDER BY featured_order, sort_order",
            )
        })
        .await?;
    Ok(Json(datasets))
}

/// Defaults for the NOT NULL columns without SQL defaults.
fn creation_defaults(id: &str) -> Vec<(&'static str, SqlValue)> {
    let text = |s: &str| SqlValue::Text(s.to_owned());
    vec![
        ("category_id", text("general")),
        ("name_zh", text(id)),
        ("name_en", text(id)),
        ("category", text("General")),
        ("description", text("")),
        ("resolution", text("")),
        (
            "updated",
            text(&chrono::Utc::now().format("%Y-%m-%d").to_string()),
        ),
        ("format", text("png")),
        ("size_gb", text("0")),
        ("tile_count", text("0")),
        ("crs", text("EPSG:3857")),
        ("license", text("")),
    ]
}

/// Insert a dataset with `values` overriding the defaults.
pub fn insert_dataset(
    conn: &Connection,
    id: &str,
    values: &[(&'static str, SqlValue)],
) -> AppResult<()> {
    let mut merged = creation_defaults(id);
    for (column, value) in values {
        match merged.iter_mut().find(|(c, _)| c == column) {
            Some(slot) => slot.1 = value.clone(),
            None => merged.push((column, value.clone())),
        }
    }
    patch::insert(conn, "datasets", "id", id, &merged)
}

fn exists(conn: &Connection, id: &str) -> AppResult<bool> {
    Ok(conn
        .query_row("SELECT 1 FROM datasets WHERE id = ?1", [id], |_| Ok(()))
        .optional()?
        .is_some())
}

fn validate_zoom(values: &[(&'static str, SqlValue)]) -> AppResult<()> {
    for (column, value) in values {
        if matches!(*column, "zoom_min" | "zoom_max")
            && let SqlValue::Integer(z) = value
            && !(0..=30).contains(z)
        {
            return Err(AppError::bad_request(format!(
                "{column} must be between 0 and 30"
            )));
        }
    }
    Ok(())
}

async fn save(
    state: &AppState,
    body: Map<String, Value>,
    mode: SaveMode,
) -> AppResult<Json<Value>> {
    let id = body_id(&body, &["id"])?;
    let values = patch::collect(DATASET_FIELDS, &body)?;
    validate_zoom(&values)?;
    let key = id.clone();
    let dataset = state
        .db
        .call(move |conn| {
            let present = exists(conn, &key)?;
            match (mode, present) {
                (SaveMode::Create, true) => {
                    return Err(AppError::conflict(format!("dataset {key} already exists")));
                }
                (SaveMode::Update, false) => {
                    return Err(AppError::not_found(format!("dataset {key} not found")));
                }
                (_, true) => {
                    patch::update(conn, "datasets", "id", &key, &values, true)?;
                }
                (_, false) => insert_dataset(conn, &key, &values)?,
            }
            get_dataset(conn, &key)
        })
        .await?;
    state.catalog.invalidate(&id);
    Ok(Json(json!({ "ok": true, "dataset": dataset })))
}

#[derive(Clone, Copy)]
pub enum SaveMode {
    Create,
    Update,
    Upsert,
}

pub async fn create(
    State(state): State<AppState>,
    JsonBody(body): JsonBody<Map<String, Value>>,
) -> AppResult<Json<Value>> {
    save(&state, body, SaveMode::Create).await
}

/// Update metadata for an existing dataset.
pub async fn update(
    State(state): State<AppState>,
    JsonBody(body): JsonBody<Map<String, Value>>,
) -> AppResult<Json<Value>> {
    update_existing(&state, body).await
}

/// Update an existing dataset, or create it when the id is new.
pub async fn upsert(
    State(state): State<AppState>,
    JsonBody(body): JsonBody<Map<String, Value>>,
) -> AppResult<Json<Value>> {
    save(&state, body, SaveMode::Upsert).await
}

/// Update only (used by `PATCH /api/admin/mbtiles`).
pub async fn update_existing(state: &AppState, body: Map<String, Value>) -> AppResult<Json<Value>> {
    save(state, body, SaveMode::Update).await
}

/// Delete the catalogue entry and its segment rows. MBTiles files are kept on disk (they show up
/// as orphans); use `DELETE /api/admin/mbtiles` to remove files as well.
pub async fn remove(
    State(state): State<AppState>,
    Query(query): Query<IdQuery>,
) -> AppResult<Json<Value>> {
    let id = query.require()?;
    let key = id.clone();
    let deleted = state
        .db
        .call(move |conn| {
            let tx = conn.transaction()?;
            let segments =
                tx.execute("DELETE FROM dataset_mbtiles WHERE dataset_id = ?1", [&key])?;
            let rows = tx.execute("DELETE FROM datasets WHERE id = ?1", [&key])?;
            tx.commit()?;
            Ok((rows, segments))
        })
        .await?;
    if deleted.0 == 0 {
        return Err(AppError::not_found(format!("dataset {id} not found")));
    }
    state.catalog.invalidate(&id);
    Ok(Json(
        json!({ "ok": true, "id": id, "segmentsRemoved": deleted.1 }),
    ))
}

#[derive(Deserialize)]
pub struct FeaturedBody {
    ids: Vec<String>,
}

/// Replace the featured list; `ids` order becomes `featured_order`.
pub async fn set_featured(
    State(state): State<AppState>,
    JsonBody(body): JsonBody<FeaturedBody>,
) -> AppResult<Json<Value>> {
    let ids = body.ids;
    let count = state
        .db
        .call(move |conn| {
            let tx = conn.transaction()?;
            tx.execute(
                "UPDATE datasets SET is_featured = 0, featured_order = 0 WHERE is_featured = 1",
                [],
            )?;
            let mut updated = 0;
            for (order, id) in ids.iter().enumerate() {
                updated += tx.execute(
                    "UPDATE datasets SET is_featured = 1, featured_order = ?2 WHERE id = ?1",
                    rusqlite::params![id, order as i64],
                )?;
            }
            tx.commit()?;
            Ok(updated)
        })
        .await?;
    Ok(Json(json!({ "ok": true, "featured": count })))
}
