use axum::{
    Json,
    extract::State,
    http::{HeaderMap, header},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    auth::{
        AuthManager, Credential, INITIAL_ADMIN_PASSWORD, MIN_PASSWORD_LEN, bearer, hash_password,
    },
    db,
    error::{AppError, AppResult},
    routes::{JsonBody, ok},
    state::{AppState, SETTING_PASSWORD_HASH, SETTING_PASSWORD_MUST_CHANGE},
    util::ClientIp,
};

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    bearer(Some(value)).map(str::to_owned)
}

/// Session check used by the admin UI on load. Only session tokens are accepted here so the
/// endpoint cannot be used to probe passwords.
pub async fn status(State(state): State<AppState>, headers: HeaderMap) -> Json<Value> {
    let authenticated = bearer_token(&headers).is_some_and(|token| {
        matches!(AuthManager::classify(&token), Credential::Session(t) if state.auth.check_session(t))
    });
    Json(json!({
        "configured": state.auth.is_configured(),
        "authenticated": authenticated,
        "mustChangePassword": state.auth.must_change_password(),
    }))
}

#[derive(Deserialize)]
pub struct LoginBody {
    password: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupPasswordBody {
    password: String,
    confirm_password: String,
}

pub async fn setup_password(
    State(state): State<AppState>,
    JsonBody(body): JsonBody<SetupPasswordBody>,
) -> AppResult<Json<Value>> {
    if state.auth.is_configured() {
        return Err(AppError::bad_request(
            "admin password is already configured",
        ));
    }
    if body.password != body.confirm_password {
        return Err(AppError::bad_request(
            "password confirmation does not match",
        ));
    }
    if body.password.chars().count() < MIN_PASSWORD_LEN {
        return Err(AppError::bad_request(format!(
            "password must be at least {MIN_PASSWORD_LEN} characters"
        )));
    }

    let password = body.password;
    let hash = tokio::task::spawn_blocking(move || hash_password(&password)).await??;
    state
        .db
        .call({
            let stored = hash.clone();
            move |conn| db::set_setting(conn, SETTING_PASSWORD_HASH, &stored)
        })
        .await?;
    state.auth.set_password_hash(hash);

    let token = state.auth.create_session();
    Ok(Json(json!({
        "token": token,
        "expiresInSecs": state.auth.session_ttl().as_secs(),
    })))
}

pub async fn login(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    JsonBody(body): JsonBody<LoginBody>,
) -> AppResult<Json<Value>> {
    state.auth.verify_password(ip, &body.password).await?;
    let token = state.auth.create_session();
    tracing::info!(%ip, "admin login");
    Ok(Json(json!({
        "token": token,
        "expiresInSecs": state.auth.session_ttl().as_secs(),
        "mustChangePassword": state.auth.must_change_password(),
    })))
}

pub async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Json<Value> {
    if let Some(token) = bearer_token(&headers) {
        state.auth.revoke(&token);
    }
    ok()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PasswordBody {
    current_password: String,
    new_password: String,
}

/// Change the admin password (stored as a bcrypt hash in `settings`, overriding the config file).
/// All sessions are revoked; a fresh session token is returned.
pub async fn change_password(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    JsonBody(body): JsonBody<PasswordBody>,
) -> AppResult<Json<Value>> {
    state
        .auth
        .verify_password(ip, &body.current_password)
        .await?;
    if body.new_password.chars().count() < MIN_PASSWORD_LEN {
        return Err(AppError::bad_request(format!(
            "the new password must be at least {MIN_PASSWORD_LEN} characters"
        )));
    }
    if body
        .new_password
        .eq_ignore_ascii_case(INITIAL_ADMIN_PASSWORD)
        || body.new_password == body.current_password
    {
        return Err(AppError::bad_request(
            "choose a different password; the initial password cannot be kept",
        ));
    }
    let password = body.new_password;
    let hash = tokio::task::spawn_blocking(move || hash_password(&password)).await??;
    let stored = hash.clone();
    state
        .db
        .call(move |conn| {
            db::set_setting(conn, SETTING_PASSWORD_HASH, &stored)?;
            db::set_setting(conn, SETTING_PASSWORD_MUST_CHANGE, "0")?;
            Ok(())
        })
        .await?;
    state.auth.set_must_change(false);
    state.auth.set_password_hash(hash);
    let token = state.auth.create_session();
    tracing::warn!(%ip, "admin password changed");
    Ok(Json(json!({ "ok": true, "token": token })))
}
