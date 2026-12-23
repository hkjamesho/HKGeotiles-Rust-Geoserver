use std::{env, fs, path::PathBuf};

use serde::Deserialize;

use crate::quota::QuotaLimits;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub server: ServerConfig,
    pub storage: StorageConfig,
    pub auth: AuthConfig,
    pub quota: QuotaDefaults,
    pub rollup: RollupConfig,
    pub upload: UploadConfig,
    pub ogc: OgcConfig,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    /// Number of reverse-proxy hops to trust in `X-Forwarded-For` (0 = use the socket peer).
    pub trust_proxy: usize,
    /// Absolute public URL used in OGC capabilities and TileJSON (e.g. `https://tiles.example.com`).
    pub public_url: Option<String>,
    pub hsts: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "0.0.0.0".to_owned(),
            port: 3000,
            trust_proxy: 0,
            public_url: None,
            hsts: false,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StorageConfig {
    pub mbtiles_dir: PathBuf,
    pub geojson_dir: PathBuf,
    /// Defaults to `<mbtiles_dir>/chunks`.
    pub chunks_dir: Option<PathBuf>,
    pub db_path: PathBuf,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            mbtiles_dir: PathBuf::from("private/mbtiles"),
            geojson_dir: PathBuf::from("private/geotiff/static"),
            chunks_dir: None,
            db_path: PathBuf::from("private/hkgeotiles.db"),
        }
    }
}

impl StorageConfig {
    pub fn chunks_dir(&self) -> PathBuf {
        self.chunks_dir
            .clone()
            .unwrap_or_else(|| self.mbtiles_dir.join("chunks"))
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AuthConfig {
    /// bcrypt hash; a hash set from the admin panel (stored in the database) takes precedence.
    pub admin_password_hash: Option<String>,
    /// Bootstrap plaintext password, intended for startup and never stored as plaintext.
    pub admin_password: Option<String>,
    pub session_ttl_secs: u64,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            admin_password_hash: None,
            admin_password: None,
            session_ttl_secs: 12 * 3600,
        }
    }
}

/// Seed values for the `ip_quota_config` row. After first start the database row is authoritative.
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct QuotaDefaults {
    pub hourly_limit_bytes: u64,
    pub daily_limit_bytes: u64,
    pub per_minute_limit: u32,
    pub wfs_hourly_limit_bytes: u64,
    pub wfs_daily_limit_bytes: u64,
    pub wfs_per_minute_limit: u32,
}

impl Default for QuotaDefaults {
    fn default() -> Self {
        Self {
            hourly_limit_bytes: 536_870_912,
            daily_limit_bytes: 10_737_418_240,
            per_minute_limit: 60,
            wfs_hourly_limit_bytes: 524_288_000,
            wfs_daily_limit_bytes: 2_147_483_648,
            wfs_per_minute_limit: 30,
        }
    }
}

impl QuotaDefaults {
    pub fn tile(&self) -> QuotaLimits {
        QuotaLimits {
            hourly_limit_bytes: self.hourly_limit_bytes,
            daily_limit_bytes: self.daily_limit_bytes,
            per_minute_limit: self.per_minute_limit,
        }
    }

    pub fn wfs(&self) -> QuotaLimits {
        QuotaLimits {
            hourly_limit_bytes: self.wfs_hourly_limit_bytes,
            daily_limit_bytes: self.wfs_daily_limit_bytes,
            per_minute_limit: self.wfs_per_minute_limit,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RollupConfig {
    pub interval_secs: u64,
    pub first_run_secs: u64,
    /// Raw access-log rows older than this are pruned after they have been rolled up (0 = keep).
    pub log_retention_days: u32,
}

impl Default for RollupConfig {
    fn default() -> Self {
        Self {
            interval_secs: 3600,
            first_run_secs: 90,
            log_retention_days: 90,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UploadConfig {
    /// Chunk size advertised to the admin UI.
    pub chunk_size_bytes: u64,
    /// Request body limit for single-shot MBTiles and GeoJSON uploads.
    pub max_single_upload_bytes: u64,
    pub max_total_chunks: u32,
}

impl Default for UploadConfig {
    fn default() -> Self {
        Self {
            chunk_size_bytes: 5 * 1024 * 1024,
            max_single_upload_bytes: 100 * 1024 * 1024 * 1024,
            max_total_chunks: 40_000,
        }
    }
}

impl UploadConfig {
    pub fn max_chunk_bytes(&self) -> u64 {
        self.chunk_size_bytes + 1024 * 1024
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OgcConfig {
    pub service_title: String,
    pub service_abstract: String,
    pub namespace_prefix: String,
    pub namespace_uri: String,
    /// Hard cap on features per WFS GetFeature response (0 = unlimited).
    pub wfs_max_features: usize,
}

impl Default for OgcConfig {
    fn default() -> Self {
        Self {
            service_title: "HK GeoTiles".to_owned(),
            service_abstract: "Hong Kong map tiles and vector features".to_owned(),
            namespace_prefix: "hkgeotiles".to_owned(),
            namespace_uri: "urn:hkgeotiles".to_owned(),
            wfs_max_features: 10_000,
        }
    }
}

impl Config {
    pub fn load(path: Option<&PathBuf>) -> Result<Self, String> {
        let mut config = match path {
            Some(path) => {
                let text = fs::read_to_string(path)
                    .map_err(|e| format!("cannot read config {}: {e}", path.display()))?;
                toml::from_str::<Self>(&text)
                    .map_err(|e| format!("invalid config {}: {e}", path.display()))?
            }
            None => Self::default(),
        };
        config.apply_env()?;
        config.validate()?;
        Ok(config)
    }

    fn apply_env(&mut self) -> Result<(), String> {
        let var = |name: &str| env::var(name).ok().filter(|v| !v.is_empty());
        if let Some(v) = var("HOST") {
            self.server.host = v;
        }
        if let Some(v) = var("PORT") {
            self.server.port = v.parse().map_err(|_| format!("invalid PORT: {v}"))?;
        }
        if let Some(v) = var("TRUST_PROXY") {
            self.server.trust_proxy = v.parse().map_err(|_| format!("invalid TRUST_PROXY: {v}"))?;
        }
        if let Some(v) = var("PUBLIC_URL") {
            self.server.public_url = Some(v);
        }
        if let Some(v) = var("MBTILES_DIR") {
            self.storage.mbtiles_dir = PathBuf::from(v);
        }
        if let Some(v) = var("GEOJSON_DIR") {
            self.storage.geojson_dir = PathBuf::from(v);
        }
        if let Some(v) = var("CHUNKS_DIR") {
            self.storage.chunks_dir = Some(PathBuf::from(v));
        }
        if let Some(v) = var("DB_PATH") {
            self.storage.db_path = PathBuf::from(v);
        }
        if let Some(v) = var("ADMIN_PASSWORD_HASH") {
            self.auth.admin_password_hash = Some(v);
        }
        if let Some(v) = var("ADMIN_PASSWORD") {
            self.auth.admin_password = Some(v);
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), String> {
        if let Some(url) = self.server.public_url.as_deref()
            && !url.is_empty()
            && !(url.starts_with("http://") || url.starts_with("https://"))
        {
            return Err("server.public_url must start with http:// or https://".to_owned());
        }
        if self.upload.chunk_size_bytes < 64 * 1024 {
            return Err("upload.chunk_size_bytes must be at least 65536".to_owned());
        }
        if self.ogc.namespace_prefix.is_empty()
            || !self
                .ogc
                .namespace_prefix
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err("ogc.namespace_prefix must be a non-empty identifier".to_owned());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_spec_style_config() {
        let config: Config = toml::from_str(
            r#"
            [server]
            host = "127.0.0.1"
            port = 3100
            trust_proxy = 1

            [storage]
            mbtiles_dir = "/private/mbtiles"
            geojson_dir = "/private/geotiff/static"
            chunks_dir  = "/private/mbtiles/chunks"
            db_path     = "/private/hkgeotiles.db"

            [auth]
            admin_password_hash = "$2b$12$abc"

            [quota]
            per_minute_limit = 10

            [rollup]
            interval_secs = 60
            first_run_secs = 5
            "#,
        )
        .unwrap();
        assert_eq!(config.server.port, 3100);
        assert_eq!(config.server.trust_proxy, 1);
        assert_eq!(config.quota.per_minute_limit, 10);
        assert_eq!(config.quota.daily_limit_bytes, 10_737_418_240);
        assert_eq!(
            config.storage.chunks_dir(),
            PathBuf::from("/private/mbtiles/chunks")
        );
    }

    #[test]
    fn rejects_unknown_keys() {
        assert!(toml::from_str::<Config>("[server]\nprot = 1\n").is_err());
    }
}
