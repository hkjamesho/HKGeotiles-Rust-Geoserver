use std::{collections::HashSet, net::IpAddr, sync::RwLock};

use dashmap::DashMap;
use ipnet::IpNet;
use serde::{Deserialize, Serialize};

use crate::util::{DAY_MS, HOUR_MS, hkt_day_start};

const MINUTE_MS: u64 = 60_000;
/// Windows idle for longer than this are evicted (spec: 25 hours).
const IDLE_EVICT_MS: u64 = 25 * HOUR_MS;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaLimits {
    /// Bytes per rolling hour window (0 = unlimited).
    pub hourly_limit_bytes: u64,
    /// Bytes per Hong Kong calendar day (0 = unlimited).
    pub daily_limit_bytes: u64,
    /// Requests per minute (0 = unlimited).
    pub per_minute_limit: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum QuotaScope {
    Tile,
    Wfs,
}

impl QuotaScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tile => "tile",
            Self::Wfs => "wfs",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BanType {
    Hourly,
    Daily,
}

impl BanType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hourly => "hourly",
            Self::Daily => "daily",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "hourly" => Some(Self::Hourly),
            "daily" => Some(Self::Daily),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct IpWindow {
    pub hour_bytes: u64,
    pub day_bytes: u64,
    pub hour_start: u64,
    pub day_start: u64,
    pub min_reqs: u32,
    pub min_start: u64,
    pub last_seen: u64,
}

impl IpWindow {
    fn new(now: u64) -> Self {
        Self {
            hour_bytes: 0,
            day_bytes: 0,
            hour_start: now,
            day_start: hkt_day_start(now),
            min_reqs: 0,
            min_start: now,
            last_seen: now,
        }
    }

    fn roll(&mut self, now: u64) {
        if now.saturating_sub(self.hour_start) >= HOUR_MS {
            self.hour_start = now;
            self.hour_bytes = 0;
        }
        if now >= self.day_start + DAY_MS {
            self.day_start = hkt_day_start(now);
            self.day_bytes = 0;
        }
        if now.saturating_sub(self.min_start) >= MINUTE_MS {
            self.min_start = now;
            self.min_reqs = 0;
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Ban {
    pub ban_type: BanType,
    pub bytes_used: u64,
    pub banned_at: u64,
    pub expires_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// Manually blocked IP or CIDR.
    Blocked,
    /// Existing quota ban.
    Banned {
        retry_after_secs: u64,
    },
    /// Per-minute request limit hit (no ban is recorded).
    RateLimited {
        retry_after_secs: u64,
    },
    /// Byte quota exceeded on this request; the caller should persist the ban.
    NewBan {
        retry_after_secs: u64,
    },
}

impl Decision {
    pub fn retry_after(self) -> u64 {
        match self {
            Self::Allow => 0,
            Self::Blocked => 3600,
            Self::Banned { retry_after_secs }
            | Self::RateLimited { retry_after_secs }
            | Self::NewBan { retry_after_secs } => retry_after_secs.max(1),
        }
    }
}

/// In-memory per-IP usage windows and bans for one scope (tiles or WFS). Nothing on the hot path
/// touches the database; bans are persisted asynchronously by the caller.
pub struct QuotaTracker {
    scope: QuotaScope,
    limits: RwLock<QuotaLimits>,
    windows: DashMap<IpAddr, IpWindow>,
    bans: DashMap<IpAddr, Ban>,
}

impl QuotaTracker {
    pub fn new(scope: QuotaScope, limits: QuotaLimits) -> Self {
        Self {
            scope,
            limits: RwLock::new(limits),
            windows: DashMap::new(),
            bans: DashMap::new(),
        }
    }

    pub fn scope(&self) -> QuotaScope {
        self.scope
    }

    pub fn limits(&self) -> QuotaLimits {
        *self.limits.read().expect("quota lock poisoned")
    }

    pub fn set_limits(&self, limits: QuotaLimits) {
        *self.limits.write().expect("quota lock poisoned") = limits;
    }

    /// Check (and count) one request from `ip`. Returns the decision and, for `NewBan`, the ban.
    pub fn check(&self, ip: IpAddr, now: u64) -> (Decision, Option<Ban>) {
        let expired_ban = match self.bans.get(&ip) {
            Some(ban) if ban.expires_at > now => {
                let retry = (ban.expires_at - now).div_ceil(1000);
                return (
                    Decision::Banned {
                        retry_after_secs: retry,
                    },
                    None,
                );
            }
            Some(_) => true,
            None => false,
        };
        if expired_ban {
            self.bans.remove(&ip);
        }

        let limits = self.limits();
        let mut window = self.windows.entry(ip).or_insert_with(|| IpWindow::new(now));
        window.roll(now);
        window.last_seen = now;

        if limits.per_minute_limit > 0 && window.min_reqs >= limits.per_minute_limit {
            let retry = (window.min_start + MINUTE_MS)
                .saturating_sub(now)
                .div_ceil(1000);
            return (
                Decision::RateLimited {
                    retry_after_secs: retry,
                },
                None,
            );
        }
        let ban = if limits.hourly_limit_bytes > 0 && window.hour_bytes >= limits.hourly_limit_bytes
        {
            Some(Ban {
                ban_type: BanType::Hourly,
                bytes_used: window.hour_bytes,
                banned_at: now,
                expires_at: window.hour_start + HOUR_MS,
            })
        } else if limits.daily_limit_bytes > 0 && window.day_bytes >= limits.daily_limit_bytes {
            Some(Ban {
                ban_type: BanType::Daily,
                bytes_used: window.day_bytes,
                banned_at: now,
                expires_at: window.day_start + DAY_MS,
            })
        } else {
            None
        };
        if let Some(ban) = ban {
            drop(window);
            self.bans.insert(ip, ban);
            let retry = (ban.expires_at - now).div_ceil(1000);
            return (
                Decision::NewBan {
                    retry_after_secs: retry,
                },
                Some(ban),
            );
        }
        window.min_reqs += 1;
        (Decision::Allow, None)
    }

    /// Add served bytes to the IP's hour and day windows.
    pub fn record(&self, ip: IpAddr, bytes: u64, now: u64) {
        if bytes == 0 {
            return;
        }
        let mut window = self.windows.entry(ip).or_insert_with(|| IpWindow::new(now));
        window.roll(now);
        window.hour_bytes = window.hour_bytes.saturating_add(bytes);
        window.day_bytes = window.day_bytes.saturating_add(bytes);
        window.last_seen = now;
    }

    /// Restore a persisted ban (startup).
    pub fn restore_ban(&self, ip: IpAddr, ban: Ban) {
        self.bans.insert(ip, ban);
    }

    /// Lift a ban and reset the byte windows so the IP is not re-banned on its next request.
    pub fn release(&self, ip: IpAddr) -> bool {
        let released = self.bans.remove(&ip).is_some();
        if let Some(mut window) = self.windows.get_mut(&ip) {
            window.hour_bytes = 0;
            window.day_bytes = 0;
        }
        released
    }

    pub fn active_bans(&self, now: u64) -> Vec<(IpAddr, Ban)> {
        let mut bans: Vec<_> = self
            .bans
            .iter()
            .filter(|entry| entry.expires_at > now)
            .map(|entry| (*entry.key(), *entry.value()))
            .collect();
        bans.sort_by_key(|a| std::cmp::Reverse(a.1.banned_at));
        bans
    }

    /// Top IPs by bytes in the current day window.
    pub fn top_usage(&self, now: u64, limit: usize) -> Vec<(IpAddr, IpWindow)> {
        let mut usage: Vec<_> = self
            .windows
            .iter()
            .map(|entry| {
                let mut window = *entry.value();
                window.roll(now);
                (*entry.key(), window)
            })
            .filter(|(_, w)| w.day_bytes > 0 || w.hour_bytes > 0 || w.min_reqs > 0)
            .collect();
        usage.sort_by_key(|a| std::cmp::Reverse(a.1.day_bytes));
        usage.truncate(limit);
        usage
    }

    /// Evict idle windows and expired bans.
    pub fn evict(&self, now: u64) -> usize {
        let before = self.windows.len();
        self.windows
            .retain(|_, window| now.saturating_sub(window.last_seen) < IDLE_EVICT_MS);
        self.bans.retain(|_, ban| ban.expires_at > now);
        before - self.windows.len()
    }

    pub fn tracked_ips(&self) -> usize {
        self.windows.len()
    }
}

/// Manually blocked addresses: exact IPs in a set, networks in a list.
#[derive(Default)]
pub struct BlockList {
    exact: RwLock<HashSet<IpAddr>>,
    networks: RwLock<Vec<IpNet>>,
}

impl BlockList {
    /// Replace the list with `entries` (IP or CIDR strings); returns the entries that failed to parse.
    pub fn replace(&self, entries: &[String]) -> Vec<String> {
        let mut exact = HashSet::new();
        let mut networks = Vec::new();
        let mut invalid = Vec::new();
        for entry in entries {
            match parse_block_entry(entry) {
                Some(BlockEntry::Ip(ip)) => {
                    exact.insert(ip);
                }
                Some(BlockEntry::Net(net)) => networks.push(net),
                None => invalid.push(entry.clone()),
            }
        }
        *self.exact.write().expect("block lock poisoned") = exact;
        *self.networks.write().expect("block lock poisoned") = networks;
        invalid
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        if self
            .exact
            .read()
            .expect("block lock poisoned")
            .contains(&ip)
        {
            return true;
        }
        self.networks
            .read()
            .expect("block lock poisoned")
            .iter()
            .any(|net| net.contains(&ip))
    }

    pub fn len(&self) -> usize {
        self.exact.read().map(|e| e.len()).unwrap_or(0)
            + self.networks.read().map(|n| n.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

pub enum BlockEntry {
    Ip(IpAddr),
    Net(IpNet),
}

/// Parse an IP (`203.0.113.7`) or CIDR (`203.0.113.0/24`, `2001:db8::/32`) block entry.
pub fn parse_block_entry(entry: &str) -> Option<BlockEntry> {
    let entry = entry.trim();
    if entry.contains('/') {
        let net: IpNet = entry.parse().ok()?;
        let net = match net {
            IpNet::V6(v6) if v6.addr().to_ipv4_mapped().is_some() && v6.prefix_len() >= 96 => {
                let v4 = v6.addr().to_ipv4_mapped()?;
                IpNet::new(IpAddr::V4(v4), v6.prefix_len() - 96).ok()?
            }
            other => other,
        };
        Some(BlockEntry::Net(net.trunc()))
    } else {
        entry
            .parse::<IpAddr>()
            .ok()
            .map(|ip| BlockEntry::Ip(ip.to_canonical()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    const T0: u64 = 1_700_000_000_000;

    #[test]
    fn per_minute_limit_resets_after_a_minute() {
        let q = QuotaTracker::new(
            QuotaScope::Tile,
            QuotaLimits {
                hourly_limit_bytes: 0,
                daily_limit_bytes: 0,
                per_minute_limit: 2,
            },
        );
        let a = ip("192.0.2.1");
        assert_eq!(q.check(a, T0).0, Decision::Allow);
        assert_eq!(q.check(a, T0 + 1).0, Decision::Allow);
        assert_eq!(
            q.check(a, T0 + 2).0,
            Decision::RateLimited {
                retry_after_secs: 60
            }
        );
        assert_eq!(q.check(ip("192.0.2.2"), T0 + 2).0, Decision::Allow);
        assert_eq!(q.check(a, T0 + MINUTE_MS).0, Decision::Allow);
    }

    #[test]
    fn hourly_quota_bans_until_window_end_and_release_resets() {
        let q = QuotaTracker::new(
            QuotaScope::Tile,
            QuotaLimits {
                hourly_limit_bytes: 100,
                daily_limit_bytes: 1000,
                per_minute_limit: 0,
            },
        );
        let a = ip("192.0.2.1");
        assert_eq!(q.check(a, T0).0, Decision::Allow);
        q.record(a, 150, T0);
        let (decision, ban) = q.check(a, T0 + 10 * MINUTE_MS);
        assert_eq!(
            decision,
            Decision::NewBan {
                retry_after_secs: 50 * 60
            }
        );
        let ban = ban.unwrap();
        assert_eq!(ban.ban_type, BanType::Hourly);
        assert_eq!(ban.expires_at, T0 + HOUR_MS);
        assert!(matches!(
            q.check(a, T0 + 11 * MINUTE_MS).0,
            Decision::Banned { .. }
        ));
        assert_eq!(q.active_bans(T0).len(), 1);
        // Ban expires with the hour window and the window resets.
        assert_eq!(q.check(a, T0 + HOUR_MS).0, Decision::Allow);

        q.record(a, 200, T0 + HOUR_MS);
        assert!(matches!(
            q.check(a, T0 + HOUR_MS + 1).0,
            Decision::NewBan { .. }
        ));
        assert!(q.release(a));
        assert_eq!(q.check(a, T0 + HOUR_MS + 2).0, Decision::Allow);
    }

    #[test]
    fn daily_quota_bans_until_hkt_midnight() {
        let q = QuotaTracker::new(
            QuotaScope::Wfs,
            QuotaLimits {
                hourly_limit_bytes: 0,
                daily_limit_bytes: 100,
                per_minute_limit: 0,
            },
        );
        let a = ip("2001:db8::1");
        q.record(a, 100, T0);
        let (_, ban) = q.check(a, T0 + 1);
        let ban = ban.unwrap();
        assert_eq!(ban.ban_type, BanType::Daily);
        assert_eq!(ban.expires_at, hkt_day_start(T0) + DAY_MS);
    }

    #[test]
    fn eviction_drops_idle_windows() {
        let q = QuotaTracker::new(
            QuotaScope::Tile,
            QuotaLimits {
                hourly_limit_bytes: 0,
                daily_limit_bytes: 0,
                per_minute_limit: 10,
            },
        );
        q.check(ip("192.0.2.1"), T0);
        q.check(ip("192.0.2.2"), T0 + IDLE_EVICT_MS);
        assert_eq!(q.evict(T0 + IDLE_EVICT_MS + 1), 1);
        assert_eq!(q.tracked_ips(), 1);
    }

    #[test]
    fn block_list_matches_ips_and_networks() {
        let blocks = BlockList::default();
        let invalid = blocks.replace(&[
            "198.51.100.7".into(),
            "203.0.113.0/24".into(),
            "2001:db8::/32".into(),
            "::ffff:192.0.2.0/120".into(),
            "nonsense".into(),
        ]);
        assert_eq!(invalid, vec!["nonsense".to_owned()]);
        assert!(blocks.contains(ip("198.51.100.7")));
        assert!(blocks.contains(ip("::ffff:198.51.100.7")));
        assert!(blocks.contains(ip("203.0.113.200")));
        assert!(!blocks.contains(ip("203.0.114.1")));
        assert!(blocks.contains(ip("2001:db8:1::5")));
        assert!(blocks.contains(ip("192.0.2.77")));
        assert!(!blocks.contains(ip("2001:db9::1")));
        let blocks_all = BlockList::default();
        blocks_all.replace(&["0.0.0.0/0".into()]);
        assert!(blocks_all.contains(ip("8.8.8.8")));
    }
}
