use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Value};

use crate::error::{AppError, AppResult};

#[derive(Clone, Copy, Debug)]
pub enum FieldKind {
    Text,
    OptText,
    Int,
    OptInt,
    Bool,
    /// JSON array stored as text (e.g. `tags`).
    JsonArray,
}

#[derive(Clone, Copy, Debug)]
pub struct Field {
    pub json: &'static str,
    pub column: &'static str,
    pub kind: FieldKind,
}

pub const fn field(json: &'static str, column: &'static str, kind: FieldKind) -> Field {
    Field { json, column, kind }
}

/// Column/value pairs for the allowlisted keys present in `body` (camelCase or snake_case).
/// Unknown keys are ignored.
pub fn collect(
    fields: &[Field],
    body: &Map<String, Value>,
) -> AppResult<Vec<(&'static str, SqlValue)>> {
    let mut out = Vec::new();
    for f in fields {
        let Some(value) = body.get(f.json).or_else(|| body.get(f.column)) else {
            continue;
        };
        out.push((f.column, convert(f, value)?));
    }
    Ok(out)
}

fn convert(f: &Field, value: &Value) -> AppResult<SqlValue> {
    let bad = || AppError::bad_request(format!("invalid value for {}", f.json));
    Ok(match f.kind {
        FieldKind::Text => match value {
            Value::String(s) => SqlValue::Text(s.trim().to_owned()),
            Value::Number(n) => SqlValue::Text(n.to_string()),
            Value::Bool(b) => SqlValue::Text(b.to_string()),
            _ => return Err(bad()),
        },
        FieldKind::OptText => match value {
            Value::Null => SqlValue::Null,
            Value::String(s) if s.trim().is_empty() => SqlValue::Null,
            Value::String(s) => SqlValue::Text(s.trim().to_owned()),
            Value::Number(n) => SqlValue::Text(n.to_string()),
            _ => return Err(bad()),
        },
        FieldKind::Int | FieldKind::OptInt => match value {
            Value::Null if matches!(f.kind, FieldKind::OptInt) => SqlValue::Null,
            Value::String(s) if s.trim().is_empty() && matches!(f.kind, FieldKind::OptInt) => {
                SqlValue::Null
            }
            Value::Number(n) => SqlValue::Integer(
                n.as_i64()
                    .or_else(|| n.as_f64().map(|v| v as i64))
                    .ok_or_else(bad)?,
            ),
            Value::String(s) => SqlValue::Integer(s.trim().parse().map_err(|_| bad())?),
            Value::Bool(b) => SqlValue::Integer(i64::from(*b)),
            _ => return Err(bad()),
        },
        FieldKind::Bool => SqlValue::Integer(i64::from(as_bool(value).ok_or_else(bad)?)),
        FieldKind::JsonArray => match value {
            Value::Array(_) => SqlValue::Text(value.to_string()),
            Value::String(s) => {
                let trimmed = s.trim();
                if trimmed.starts_with('[') {
                    let parsed: Value = serde_json::from_str(trimmed).map_err(|_| bad())?;
                    if !parsed.is_array() {
                        return Err(bad());
                    }
                    SqlValue::Text(parsed.to_string())
                } else {
                    let items: Vec<Value> = trimmed
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| Value::String(s.to_owned()))
                        .collect();
                    SqlValue::Text(Value::Array(items).to_string())
                }
            }
            Value::Null => SqlValue::Text("[]".to_owned()),
            _ => return Err(bad()),
        },
    })
}

pub fn as_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_i64().map(|v| v != 0),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Some(true),
            "false" | "0" | "no" | "off" | "" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// `UPDATE {table} SET ... WHERE {key} = ?` for the collected values; returns rows changed.
/// `touch_updated_at` also sets `updated_at = datetime('now')`.
pub fn update(
    conn: &rusqlite::Connection,
    table: &str,
    key_column: &str,
    key: &str,
    values: &[(&'static str, SqlValue)],
    touch_updated_at: bool,
) -> AppResult<usize> {
    if values.is_empty() {
        return Err(AppError::bad_request("no updatable fields supplied"));
    }
    let mut sets: Vec<String> = values
        .iter()
        .enumerate()
        .map(|(i, (column, _))| format!("{column} = ?{}", i + 1))
        .collect();
    if touch_updated_at {
        sets.push("updated_at = datetime('now')".to_owned());
    }
    let sql = format!(
        "UPDATE {table} SET {} WHERE {key_column} = ?{}",
        sets.join(", "),
        values.len() + 1
    );
    let mut params: Vec<SqlValue> = values.iter().map(|(_, v)| v.clone()).collect();
    params.push(SqlValue::Text(key.to_owned()));
    Ok(conn.execute(&sql, rusqlite::params_from_iter(params))?)
}

/// `INSERT INTO {table} (key, ...) VALUES (?, ...)`.
pub fn insert(
    conn: &rusqlite::Connection,
    table: &str,
    key_column: &str,
    key: &str,
    values: &[(&'static str, SqlValue)],
) -> AppResult<()> {
    let mut columns = vec![key_column];
    columns.extend(values.iter().map(|(c, _)| *c));
    let placeholders: Vec<String> = (1..=columns.len()).map(|i| format!("?{i}")).collect();
    let sql = format!(
        "INSERT INTO {table} ({}) VALUES ({})",
        columns.join(", "),
        placeholders.join(", ")
    );
    let mut params = vec![SqlValue::Text(key.to_owned())];
    params.extend(values.iter().map(|(_, v)| v.clone()));
    conn.execute(&sql, rusqlite::params_from_iter(params))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FIELDS: &[Field] = &[
        field("nameEn", "name_en", FieldKind::Text),
        field("mapYear", "map_year", FieldKind::OptInt),
        field("isHidden", "is_hidden", FieldKind::Bool),
        field("tags", "tags", FieldKind::JsonArray),
    ];

    #[test]
    fn collects_allowlisted_fields_only() {
        let body = json!({"nameEn": " Map ", "map_year": "", "isHidden": "true", "tags": "a, b", "id": "x", "evil": "1; DROP TABLE"});
        let values = collect(FIELDS, body.as_object().unwrap()).unwrap();
        assert_eq!(
            values,
            vec![
                ("name_en", SqlValue::Text("Map".into())),
                ("map_year", SqlValue::Null),
                ("is_hidden", SqlValue::Integer(1)),
                ("tags", SqlValue::Text(r#"["a","b"]"#.into())),
            ]
        );
        let bad = json!({"mapYear": "nineteen"});
        assert!(collect(FIELDS, bad.as_object().unwrap()).is_err());
    }
}
