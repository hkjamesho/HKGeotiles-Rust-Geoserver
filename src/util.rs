use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    extract::FromRequestParts,
    http::{HeaderMap, request::Parts},
};
use chrono::{DateTime, Utc};

use crate::config::Config;

pub const HOUR_MS: u64 = 3_600_000;
pub const DAY_MS: u64 = 86_400_000;
const HKT_OFFSET_MS: u64 = 8 * HOUR_MS;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// SQLite `datetime('now')`-compatible UTC timestamp for a Unix-ms instant.
pub fn sql_ts(ms: u64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms as i64)
        .unwrap_or_default()
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

pub fn sql_now() -> String {
    sql_ts(now_ms())
}

/// Parse a SQLite `YYYY-MM-DD HH:MM:SS` UTC timestamp into Unix ms.
pub fn parse_sql_ts(value: &str) -> Option<u64> {
    chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|dt| dt.and_utc().timestamp_millis().max(0) as u64)
}

/// Unix ms of the most recent 00:00 Hong Kong time (UTC+8, no DST) at or before `now`.
pub fn hkt_day_start(now: u64) -> u64 {
    ((now + HKT_OFFSET_MS) / DAY_MS) * DAY_MS - HKT_OFFSET_MS
}

/// Client address as resolved by the client-IP middleware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClientIp(pub IpAddr);

impl<S: Send + Sync> FromRequestParts<S> for ClientIp {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(parts
            .extensions
            .get::<ClientIp>()
            .copied()
            .unwrap_or(ClientIp(IpAddr::V4(Ipv4Addr::UNSPECIFIED))))
    }
}

/// Resolve the client IP the way Express' numeric `trust proxy` setting does: with `trust_proxy`
/// = N, the Nth address from the right of `X-Forwarded-For` (clamped to the leftmost entry) is
/// the client. With N = 0 the socket peer is used and `X-Forwarded-For` is ignored entirely.
pub fn resolve_client_ip(
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    trust_proxy: usize,
) -> IpAddr {
    let peer_ip = peer
        .map(|addr| addr.ip().to_canonical())
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    if trust_proxy == 0 {
        return peer_ip;
    }
    let hops: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect();
    if hops.is_empty() {
        return peer_ip;
    }
    let index = hops.len().saturating_sub(trust_proxy);
    parse_forwarded_ip(hops[index])
        .map(|ip| ip.to_canonical())
        .unwrap_or(peer_ip)
}

fn parse_forwarded_ip(entry: &str) -> Option<IpAddr> {
    if let Ok(ip) = entry.parse::<IpAddr>() {
        return Some(ip);
    }
    if let Ok(addr) = entry.parse::<SocketAddr>() {
        return Some(addr.ip());
    }
    entry
        .trim_start_matches('[')
        .split(']')
        .next()
        .and_then(|inner| inner.parse().ok())
}

pub fn header_str(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(|value| truncate(value, 512).to_owned())
}

pub fn truncate(value: &str, max: usize) -> &str {
    if value.len() <= max {
        return value;
    }
    let mut end = max;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

/// `[\w\-. ]+\.mbtiles` (case-insensitive) without leading dots or path separators.
pub fn is_valid_mbtiles_filename(name: &str) -> bool {
    has_extension(name, ".mbtiles") && is_safe_file_name(name)
}

pub fn is_valid_geojson_filename(name: &str) -> bool {
    (has_extension(name, ".geojson") || has_extension(name, ".json")) && is_safe_file_name(name)
}

fn has_extension(name: &str, ext: &str) -> bool {
    name.len() > ext.len()
        && name
            .get(name.len() - ext.len()..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(ext))
}

fn is_safe_file_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && !name.starts_with('.')
        && !name.starts_with(' ')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ' '))
}

/// Identifier used for datasets, layers, uploads and segments.
pub fn is_valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('.')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// Escape text for XML element content and attribute values, dropping characters XML 1.0
/// cannot represent.
pub fn xml_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(c),
            c if (c as u32) < 0x20 || c == '\u{FFFE}' || c == '\u{FFFF}' => {}
            c => out.push(c),
        }
    }
    out
}

/// Case-insensitive view over query-string parameters (OGC KVP keys are case-insensitive).
#[derive(Clone, Debug, Default)]
pub struct KvParams(Vec<(String, String)>);

impl KvParams {
    pub fn new(pairs: Vec<(String, String)>) -> Self {
        Self(pairs)
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
    }

    pub fn get_any(&self, keys: &[&str]) -> Option<&str> {
        keys.iter().find_map(|key| self.get(key))
    }

    pub fn extend(&mut self, pairs: Vec<(String, String)>) {
        self.0.extend(pairs);
    }
}

/// Public base URL (no trailing slash) for absolute links in OGC documents and TileJSON.
pub fn base_url(config: &Config, headers: &HeaderMap) -> String {
    if let Some(url) = config.server.public_url.as_deref()
        && !url.is_empty()
    {
        return url.trim_end_matches('/').to_owned();
    }
    let host = headers
        .get("host")
        .and_then(|value| value.to_str().ok())
        .filter(|host| {
            !host.is_empty()
                && host.len() <= 255
                && host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
        })
        .unwrap_or("localhost");
    let scheme = if config.server.trust_proxy > 0 {
        headers
            .get("x-forwarded-proto")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(',').next())
            .map(str::trim)
            .filter(|proto| *proto == "https" || *proto == "http")
            .unwrap_or("http")
    } else {
        "http"
    };
    format!("{scheme}://{host}")
}

/// Parse a tile coordinate path segment, tolerating a trailing image extension (`12.png`).
pub fn parse_tile_coord(segment: &str) -> Option<u32> {
    let digits = segment.split_once('.').map_or(segment, |(head, _)| head);
    if digits.is_empty() || digits.len() > 10 {
        return None;
    }
    digits.parse().ok()
}

pub fn validate_tile(z: u32, x: u32, y: u32) -> bool {
    if z > 30 {
        return false;
    }
    let max = 1u64 << z;
    u64::from(x) < max && u64::from(y) < max
}

/// XYZ (top-left origin) row to the TMS (bottom-left origin) row stored in MBTiles.
pub fn xyz_to_tms_y(z: u32, y: u32) -> u32 {
    ((1u64 << z) - 1 - u64::from(y)) as u32
}

pub fn accepts_gzip(headers: &HeaderMap) -> bool {
    headers
        .get_all("accept-encoding")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|token| {
            let mut parts = token.trim().split(';');
            let coding = parts.next().unwrap_or("").trim();
            let rejected = parts.any(|param| {
                let param = param.trim().replace(' ', "");
                param == "q=0" || param == "q=0.0" || param == "q=0.00" || param == "q=0.000"
            });
            (coding.eq_ignore_ascii_case("gzip") || coding == "*") && !rejected
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(xff: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_str(xff).unwrap());
        headers
    }

    #[test]
    fn client_ip_follows_trust_proxy_hops() {
        let peer = Some("10.0.0.1:5000".parse().unwrap());
        let h = headers("203.0.113.9, 198.51.100.7");
        assert_eq!(resolve_client_ip(&h, peer, 0).to_string(), "10.0.0.1");
        assert_eq!(resolve_client_ip(&h, peer, 1).to_string(), "198.51.100.7");
        assert_eq!(resolve_client_ip(&h, peer, 2).to_string(), "203.0.113.9");
        assert_eq!(resolve_client_ip(&h, peer, 9).to_string(), "203.0.113.9");
        assert_eq!(
            resolve_client_ip(&headers("garbage"), peer, 1).to_string(),
            "10.0.0.1"
        );
        let mapped = Some("[::ffff:192.0.2.4]:80".parse().unwrap());
        assert_eq!(
            resolve_client_ip(&HeaderMap::new(), mapped, 0).to_string(),
            "192.0.2.4"
        );
    }

    #[test]
    fn hkt_midnight_is_16_utc() {
        // 2024-01-01T15:59:59Z is 23:59:59 HKT, so the HKT day started 2023-12-31T16:00Z.
        let ms = 1_704_124_799_000;
        assert_eq!(sql_ts(hkt_day_start(ms)), "2023-12-31 16:00:00");
        assert_eq!(sql_ts(hkt_day_start(ms + 1000)), "2024-01-01 16:00:00");
    }

    #[test]
    fn validates_filenames() {
        assert!(is_valid_mbtiles_filename("hk-1963_z10-16.mbtiles"));
        assert!(is_valid_mbtiles_filename("Aerial Photo 1963.MBTiles"));
        assert!(!is_valid_mbtiles_filename("../secret.mbtiles"));
        assert!(!is_valid_mbtiles_filename(".hidden.mbtiles"));
        assert!(!is_valid_mbtiles_filename("a/b.mbtiles"));
        assert!(!is_valid_mbtiles_filename(".mbtiles"));
        assert!(!is_valid_mbtiles_filename("tiles.db"));
        assert!(is_valid_geojson_filename("roads.geojson"));
        assert!(!is_valid_geojson_filename("..\\roads.geojson"));
    }

    #[test]
    fn tile_helpers() {
        assert_eq!(parse_tile_coord("12.png"), Some(12));
        assert_eq!(parse_tile_coord("x12"), None);
        assert_eq!(xyz_to_tms_y(1, 0), 1);
        assert_eq!(xyz_to_tms_y(3, 2), 5);
        assert!(validate_tile(2, 3, 3));
        assert!(!validate_tile(2, 4, 0));
    }

    #[test]
    fn xml_escape_strips_control_chars() {
        assert_eq!(xml_escape("a<b>&\"'\u{1}c"), "a&lt;b&gt;&amp;&quot;&apos;c");
    }

    #[test]
    fn accept_encoding_parsing() {
        let mut h = HeaderMap::new();
        h.insert(
            "accept-encoding",
            HeaderValue::from_static("br, gzip;q=0.8"),
        );
        assert!(accepts_gzip(&h));
        h.insert("accept-encoding", HeaderValue::from_static("gzip;q=0, br"));
        assert!(!accepts_gzip(&h));
        assert!(!accepts_gzip(&HeaderMap::new()));
    }
}
