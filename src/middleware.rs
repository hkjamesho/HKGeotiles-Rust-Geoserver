use std::net::SocketAddr;

use axum::{
    extract::{ConnectInfo, Request, State},
    http::{HeaderValue, Method, header},
    middleware::Next,
    response::{IntoResponse, Response},
};

use crate::{
    auth::{AuthManager, Credential, bearer},
    error::AppError,
    logwriter::LogEvent,
    state::{AppState, LiveEvent},
    util::{ClientIp, KvParams, now_ms, resolve_client_ip, truncate},
};

/// Resolve the client address once per request (honouring `server.trust_proxy`).
pub async fn client_ip(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0);
    let ip = resolve_client_ip(req.headers(), peer, state.config.server.trust_proxy);
    req.extensions_mut().insert(ClientIp(ip));
    next.run(req).await
}

pub async fn security_headers(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let path = req.uri().path().to_owned();
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    headers.insert(
        header::X_FRAME_OPTIONS,
        HeaderValue::from_static("SAMEORIGIN"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    );
    if state.config.server.hsts {
        headers.insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static("max-age=31536000; includeSubDomains"),
        );
    }
    if path == "/admin" || path.starts_with("/admin/") {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(
                "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
                 img-src 'self' data: blob: https:; connect-src 'self'; frame-ancestors 'self'; \
                 base-uri 'self'; form-action 'self'",
            ),
        );
    }
    if path.starts_with("/api/admin") && !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

/// Paths the UA guard never blocks: OGC endpoints (desktop GIS clients send unusual UAs),
/// health checks, and the admin panel/API (so a bad pattern cannot lock administrators out).
pub fn ua_exempt(path: &str) -> bool {
    path == "/health"
        || path == "/api/wfs"
        || path.starts_with("/api/wfs/")
        || path == "/api/wmts"
        || path.starts_with("/api/wmts/")
        || path == "/api/wms"
        || path.starts_with("/api/wms/")
        || path.starts_with("/api/tiles/dataset/")
        || path == "/admin"
        || path.starts_with("/admin/")
        || path.starts_with("/api/admin")
}

/// User-agent blocking (spec §5.4) plus the admin live request stream.
pub async fn ua_guard(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let path = req.uri().path().to_owned();
    if path.starts_with("/api/admin") || path == "/admin" || path.starts_with("/admin/") {
        return next.run(req).await;
    }
    let ip = req
        .extensions()
        .get::<ClientIp>()
        .map(|c| c.0)
        .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
    let ua = req
        .headers()
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(|v| truncate(v, 512).to_owned())
        .unwrap_or_default();
    let method = req.method().to_string();
    let blocked = !ua_exempt(&path) && state.ua.matching_pattern(&ua).is_some();
    let response = if blocked {
        let now = now_ms();
        if state.ua.should_record_incident(ip, &ua, now) {
            state.logs.send(LogEvent::UaIncident {
                ip: ip.to_string(),
                user_agent: ua.clone(),
                path: truncate(&path, 512).to_owned(),
                ts: now,
            });
        }
        AppError::Forbidden("forbidden".to_owned()).into_response()
    } else {
        next.run(req).await
    };
    if state.live.receiver_count() > 0 {
        let _ = state.live.send(LiveEvent {
            ts: now_ms(),
            ip: ip.to_string(),
            method,
            path: truncate(&path, 256).to_owned(),
            ua,
            blocked,
            status: response.status().as_u16(),
        });
    }
    response
}

/// Require admin credentials: `Authorization: Bearer <session token | admin password>`.
/// The SSE live stream may pass a session token as `?token=` because `EventSource` cannot set
/// headers.
pub async fn admin_auth(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let ip = req
        .extensions()
        .get::<ClientIp>()
        .map(|c| c.0)
        .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
    let header_value = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let mut credential = bearer(header_value.as_deref()).map(str::to_owned);
    if credential.is_none() && req.uri().path().ends_with("/ua-live") {
        let pairs: Vec<(String, String)> = req
            .uri()
            .query()
            .map(|q| {
                serde_urlencoded_pairs(q)
                    .into_iter()
                    .filter(|(k, _)| k == "token")
                    .collect()
            })
            .unwrap_or_default();
        credential = KvParams::new(pairs)
            .get("token")
            .filter(|t| t.starts_with(crate::auth::TOKEN_PREFIX))
            .map(str::to_owned);
    }
    let Some(credential) = credential else {
        return unauthorized("missing admin credentials");
    };
    match AuthManager::classify(&credential) {
        Credential::Session(token) => {
            if !state.auth.check_session(token) {
                return unauthorized("session expired or invalid");
            }
        }
        Credential::Password(password) => {
            if let Err(err) = state.auth.verify_password(ip, password).await {
                return err.into_response();
            }
        }
    }
    let changing_password = req.method() == Method::PUT
        && (req.uri().path() == "/auth/password" || req.uri().path().ends_with("/auth/password"));
    if state.auth.must_change_password() && !changing_password {
        return AppError::Forbidden(
            "change the initial administrator password before using the admin panel".to_owned(),
        )
        .into_response();
    }
    next.run(req).await
}

fn unauthorized(message: &str) -> Response {
    let mut response = AppError::Unauthorized(message.to_owned()).into_response();
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Bearer realm=\"hkgeotiles-admin\""),
    );
    response
}

/// Decode an `application/x-www-form-urlencoded` string into pairs.
pub fn serde_urlencoded_pairs(input: &str) -> Vec<(String, String)> {
    input
        .split('&')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (k, v) = part.split_once('=').unwrap_or((part, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(byte) => {
                        out.push(byte);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub async fn not_found_fallback() -> Response {
    AppError::not_found("not found").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_form_pairs() {
        assert_eq!(
            serde_urlencoded_pairs("a=1+2&token=hkgt_x%2Fy&empty&bad=%zz&end=%4"),
            vec![
                ("a".into(), "1 2".into()),
                ("token".into(), "hkgt_x/y".into()),
                ("empty".into(), "".into()),
                ("bad".into(), "%zz".into()),
                ("end".into(), "%4".into()),
            ]
        );
    }

    #[test]
    fn ogc_and_admin_paths_are_exempt() {
        assert!(ua_exempt("/api/wfs"));
        assert!(ua_exempt("/api/wmts/layer/1/2/3.png"));
        assert!(ua_exempt("/api/wms"));
        assert!(ua_exempt("/api/tiles/dataset/map/1/2/3.png"));
        assert!(ua_exempt("/api/admin/datasets"));
        assert!(!ua_exempt("/api/tiles/a.mbtiles/1/2/3"));
        assert!(!ua_exempt("/api/wfsx"));
    }
}
