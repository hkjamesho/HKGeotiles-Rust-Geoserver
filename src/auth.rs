use std::{
    net::IpAddr,
    sync::{
        RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use dashmap::DashMap;

use crate::error::{AppError, AppResult};

pub const TOKEN_PREFIX: &str = "hkgt_";
pub const MIN_PASSWORD_LEN: usize = 10;
pub const BCRYPT_COST: u32 = 12;
/// Known first-run credential. It is accepted only until the administrator replaces it.
pub const INITIAL_ADMIN_PASSWORD: &str = "password";
const MAX_FAILURES: u32 = 10;
const LOCKOUT: Duration = Duration::from_secs(15 * 60);
const MAX_SESSIONS: usize = 1_000;

/// Admin authentication: a single bcrypt-hashed password plus opaque session tokens so the
/// admin UI does not have to keep the password in browser storage.
pub struct AuthManager {
    password_hash: RwLock<Option<String>>,
    must_change: AtomicBool,
    sessions: DashMap<String, Instant>,
    failures: DashMap<IpAddr, (u32, Instant)>,
    session_ttl: Duration,
}

pub enum Credential<'a> {
    Session(&'a str),
    Password(&'a str),
}

impl AuthManager {
    pub fn new(password_hash: Option<String>, session_ttl_secs: u64, must_change: bool) -> Self {
        Self {
            password_hash: RwLock::new(password_hash.filter(|h| !h.trim().is_empty())),
            must_change: AtomicBool::new(must_change),
            sessions: DashMap::new(),
            failures: DashMap::new(),
            session_ttl: Duration::from_secs(session_ttl_secs.max(60)),
        }
    }

    pub fn is_configured(&self) -> bool {
        self.password_hash
            .read()
            .map(|hash| hash.is_some())
            .unwrap_or(false)
    }

    pub fn must_change_password(&self) -> bool {
        self.must_change.load(Ordering::Relaxed)
    }

    pub fn set_must_change(&self, must_change: bool) {
        self.must_change.store(must_change, Ordering::Relaxed);
    }

    /// Install a new password hash; existing sessions are revoked when the hash changes.
    pub fn set_password_hash(&self, hash: String) {
        let mut current = self.password_hash.write().expect("auth lock poisoned");
        if current.as_deref() == Some(hash.as_str()) {
            return;
        }
        *current = Some(hash);
        drop(current);
        self.sessions.clear();
    }

    pub fn session_ttl(&self) -> Duration {
        self.session_ttl
    }

    pub fn classify(value: &str) -> Credential<'_> {
        if value.starts_with(TOKEN_PREFIX) {
            Credential::Session(value)
        } else {
            Credential::Password(value)
        }
    }

    pub fn check_session(&self, token: &str) -> bool {
        match self.sessions.get(token).map(|expires| *expires) {
            Some(expires) if expires > Instant::now() => true,
            Some(_) => {
                self.sessions.remove(token);
                false
            }
            None => false,
        }
    }

    pub fn ensure_not_locked(&self, ip: IpAddr) -> AppResult<()> {
        if let Some((count, since)) = self.failures.get(&ip).map(|entry| *entry)
            && count >= MAX_FAILURES
        {
            let elapsed = since.elapsed();
            if elapsed < LOCKOUT {
                return Err(AppError::TooManyRequests {
                    message: "too many failed login attempts".to_owned(),
                    retry_after: (LOCKOUT - elapsed).as_secs().max(1),
                });
            }
            self.failures.remove(&ip);
        }
        Ok(())
    }

    /// Verify a password (bcrypt runs on the blocking pool). Failures count towards the lockout.
    pub async fn verify_password(&self, ip: IpAddr, password: &str) -> AppResult<()> {
        self.ensure_not_locked(ip)?;
        let hash = self
            .password_hash
            .read()
            .expect("auth lock poisoned")
            .clone()
            .ok_or_else(|| {
                AppError::ServiceUnavailable(
                    "admin password is not configured; run `hkgeotiles-server set-admin-password`"
                        .to_owned(),
                )
            })?;
        let candidate = password.to_owned();
        let ok =
            tokio::task::spawn_blocking(move || bcrypt::verify(candidate, &hash).unwrap_or(false))
                .await?;
        if ok {
            self.failures.remove(&ip);
            Ok(())
        } else {
            let mut entry = self.failures.entry(ip).or_insert((0, Instant::now()));
            if entry.1.elapsed() >= LOCKOUT {
                *entry = (0, Instant::now());
            }
            entry.0 += 1;
            Err(AppError::Unauthorized("invalid credentials".to_owned()))
        }
    }

    pub fn create_session(&self) -> String {
        if self.sessions.len() >= MAX_SESSIONS {
            self.prune();
        }
        let token = format!(
            "{TOKEN_PREFIX}{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        self.sessions
            .insert(token.clone(), Instant::now() + self.session_ttl);
        token
    }

    pub fn revoke(&self, token: &str) {
        self.sessions.remove(token);
    }

    pub fn prune(&self) {
        let now = Instant::now();
        self.sessions.retain(|_, expires| *expires > now);
        self.failures
            .retain(|_, (_, since)| since.elapsed() < LOCKOUT);
    }

    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }
}

pub fn hash_password(password: &str) -> AppResult<String> {
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Err(AppError::bad_request(format!(
            "password must be at least {MIN_PASSWORD_LEN} characters"
        )));
    }
    hash_password_raw(password)
}

/// Hash the known first-run password. The length rule applies only to passwords an
/// administrator chooses.
pub fn hash_initial_password() -> AppResult<String> {
    hash_password_raw(INITIAL_ADMIN_PASSWORD)
}

fn hash_password_raw(password: &str) -> AppResult<String> {
    bcrypt::hash(password, BCRYPT_COST).map_err(AppError::internal)
}

/// Extract the bearer credential from an `Authorization` header value.
pub fn bearer(value: Option<&str>) -> Option<&str> {
    let value = value?.trim();
    let (scheme, token) = value.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| token.trim())
        .filter(|token| !token.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn password_sessions_and_lockout() {
        let hash = bcrypt::hash("correct horse", 4).unwrap();
        let auth = AuthManager::new(Some(hash), 3600, false);
        let ip: IpAddr = "192.0.2.1".parse().unwrap();
        auth.verify_password(ip, "correct horse").await.unwrap();
        let token = auth.create_session();
        assert!(auth.check_session(&token));
        auth.revoke(&token);
        assert!(!auth.check_session(&token));

        for _ in 0..MAX_FAILURES {
            assert!(matches!(
                auth.verify_password(ip, "nope").await,
                Err(AppError::Unauthorized(_))
            ));
        }
        assert!(matches!(
            auth.verify_password(ip, "correct horse").await,
            Err(AppError::TooManyRequests { .. })
        ));
        let other: IpAddr = "192.0.2.2".parse().unwrap();
        auth.verify_password(other, "correct horse").await.unwrap();
    }

    #[test]
    fn parses_bearer_header() {
        assert_eq!(bearer(Some("Bearer abc")), Some("abc"));
        assert_eq!(bearer(Some("bearer  abc ")), Some("abc"));
        assert_eq!(bearer(Some("Basic abc")), None);
        assert_eq!(bearer(None), None);
    }

    #[tokio::test]
    async fn unconfigured_password_is_unavailable() {
        let auth = AuthManager::new(None, 3600, false);
        assert!(matches!(
            auth.verify_password("192.0.2.1".parse().unwrap(), "whatever")
                .await,
            Err(AppError::ServiceUnavailable(_))
        ));
    }
}
