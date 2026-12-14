-- HK GeoTiles application schema (SQLite port of the MySQL/Drizzle schema).
-- Timestamps are UTC strings in SQLite datetime() format: 'YYYY-MM-DD HH:MM:SS'.

CREATE TABLE IF NOT EXISTS datasets (
  id               TEXT PRIMARY KEY,
  category_id      TEXT NOT NULL DEFAULT '',
  name_zh          TEXT NOT NULL DEFAULT '',
  name_en          TEXT NOT NULL DEFAULT '',
  category         TEXT NOT NULL DEFAULT '',
  description      TEXT NOT NULL DEFAULT '',
  resolution       TEXT NOT NULL DEFAULT '',
  zoom_min         INTEGER NOT NULL DEFAULT 0,
  zoom_max         INTEGER NOT NULL DEFAULT 0,
  updated          TEXT NOT NULL DEFAULT '',
  format           TEXT NOT NULL DEFAULT '',
  size_gb          TEXT NOT NULL DEFAULT '',
  tile_count       TEXT NOT NULL DEFAULT '',
  crs              TEXT NOT NULL DEFAULT 'EPSG:3857',
  license          TEXT NOT NULL DEFAULT '',
  status           TEXT NOT NULL DEFAULT 'coming_soon',
  tile_url         TEXT NOT NULL DEFAULT '',
  source_type      TEXT NOT NULL DEFAULT 'external',
  mbtiles_filename TEXT,
  data_gov_url     TEXT NOT NULL DEFAULT '',
  geojson_url      TEXT NOT NULL DEFAULT '',
  sheet_count      TEXT NOT NULL DEFAULT '—',
  tags             TEXT NOT NULL DEFAULT '[]',
  map_year         INTEGER,
  sort_order       INTEGER NOT NULL DEFAULT 0,
  is_featured      INTEGER NOT NULL DEFAULT 0,
  featured_order   INTEGER NOT NULL DEFAULT 0,
  is_hidden        INTEGER NOT NULL DEFAULT 0,
  cover_image      TEXT,
  view_count       INTEGER NOT NULL DEFAULT 0,
  like_count       INTEGER NOT NULL DEFAULT 0,
  wmts_enabled     INTEGER NOT NULL DEFAULT 0,
  created_at       TEXT DEFAULT (datetime('now')),
  updated_at       TEXT DEFAULT (datetime('now'))
);
CREATE INDEX IF NOT EXISTS idx_datasets_listing ON datasets(is_hidden, sort_order);

CREATE TABLE IF NOT EXISTS dataset_mbtiles (
  id               TEXT PRIMARY KEY,
  dataset_id       TEXT NOT NULL REFERENCES datasets(id) ON DELETE CASCADE,
  mbtiles_filename TEXT NOT NULL,
  zoom_min         INTEGER NOT NULL DEFAULT 0,
  zoom_max         INTEGER NOT NULL DEFAULT 22,
  file_size        INTEGER NOT NULL DEFAULT 0,
  tile_count       INTEGER NOT NULL DEFAULT 0,
  created_at       TEXT DEFAULT (datetime('now'))
);
CREATE INDEX IF NOT EXISTS idx_dm_dataset ON dataset_mbtiles(dataset_id);
CREATE UNIQUE INDEX IF NOT EXISTS idx_dm_dataset_file ON dataset_mbtiles(dataset_id, mbtiles_filename);

CREATE TABLE IF NOT EXISTS tile_access_log (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  dataset_id  TEXT NOT NULL,
  filename    TEXT NOT NULL,
  ip          TEXT NOT NULL,
  bytes       INTEGER NOT NULL DEFAULT 0,
  status_code INTEGER NOT NULL DEFAULT 200,
  zoom        INTEGER NOT NULL DEFAULT 0,
  user_agent  TEXT,
  referer     TEXT,
  ts          TEXT DEFAULT (datetime('now'))
);
CREATE INDEX IF NOT EXISTS idx_tal_ts ON tile_access_log(ts);
CREATE INDEX IF NOT EXISTS idx_tal_dataset ON tile_access_log(dataset_id, ts);

CREATE TABLE IF NOT EXISTS tile_stats_daily (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  period_key  TEXT NOT NULL,
  dataset_id  TEXT NOT NULL,
  tile_count  INTEGER NOT NULL DEFAULT 0,
  bytes_total INTEGER NOT NULL DEFAULT 0,
  UNIQUE(period_key, dataset_id)
);
CREATE TABLE IF NOT EXISTS tile_stats_weekly (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  period_key  TEXT NOT NULL,
  dataset_id  TEXT NOT NULL,
  tile_count  INTEGER NOT NULL DEFAULT 0,
  bytes_total INTEGER NOT NULL DEFAULT 0,
  UNIQUE(period_key, dataset_id)
);
CREATE TABLE IF NOT EXISTS tile_stats_monthly (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  period_key  TEXT NOT NULL,
  dataset_id  TEXT NOT NULL,
  tile_count  INTEGER NOT NULL DEFAULT 0,
  bytes_total INTEGER NOT NULL DEFAULT 0,
  UNIQUE(period_key, dataset_id)
);

-- Watermark for the incremental stats rollup: rows with id <= last_id are aggregated.
CREATE TABLE IF NOT EXISTS rollup_state (
  name       TEXT PRIMARY KEY,
  last_id    INTEGER NOT NULL DEFAULT 0,
  updated_at TEXT DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS wfs_layers (
  id             TEXT PRIMARY KEY,
  type_name      TEXT NOT NULL,
  title_en       TEXT NOT NULL,
  title_zh       TEXT NOT NULL DEFAULT '',
  abstract       TEXT NOT NULL DEFAULT '',
  filename       TEXT NOT NULL,
  original_name  TEXT NOT NULL,
  file_size      INTEGER NOT NULL DEFAULT 0,
  feature_count  INTEGER NOT NULL DEFAULT 0,
  geometry_type  TEXT NOT NULL DEFAULT 'Unknown',
  bbox_min_lon   TEXT NOT NULL DEFAULT '113.8',
  bbox_min_lat   TEXT NOT NULL DEFAULT '22.1',
  bbox_max_lon   TEXT NOT NULL DEFAULT '114.5',
  bbox_max_lat   TEXT NOT NULL DEFAULT '22.6',
  crs            TEXT NOT NULL DEFAULT 'EPSG:4326',
  color          TEXT NOT NULL DEFAULT '#2196F3',
  category       TEXT NOT NULL DEFAULT 'general',
  is_active      INTEGER NOT NULL DEFAULT 1,
  request_count  INTEGER NOT NULL DEFAULT 0,
  last_requested TEXT,
  created_at     TEXT DEFAULT (datetime('now')),
  updated_at     TEXT DEFAULT (datetime('now'))
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_wfs_type_name ON wfs_layers(type_name);

CREATE TABLE IF NOT EXISTS wfs_access_log (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  ip            TEXT NOT NULL,
  request_type  TEXT NOT NULL,
  type_names    TEXT NOT NULL DEFAULT '',
  output_format TEXT NOT NULL DEFAULT '',
  status_code   INTEGER NOT NULL DEFAULT 200,
  bytes         INTEGER NOT NULL DEFAULT 0,
  user_agent    TEXT,
  referer       TEXT,
  ts            TEXT DEFAULT (datetime('now'))
);
CREATE INDEX IF NOT EXISTS idx_wal_ts ON wfs_access_log(ts);

CREATE TABLE IF NOT EXISTS ip_quota_config (
  id                     INTEGER PRIMARY KEY DEFAULT 1 CHECK (id = 1),
  hourly_limit_bytes     INTEGER NOT NULL DEFAULT 536870912,
  daily_limit_bytes      INTEGER NOT NULL DEFAULT 10737418240,
  per_minute_limit       INTEGER NOT NULL DEFAULT 60,
  wfs_hourly_limit_bytes INTEGER NOT NULL DEFAULT 524288000,
  wfs_daily_limit_bytes  INTEGER NOT NULL DEFAULT 2147483648,
  wfs_per_minute_limit   INTEGER NOT NULL DEFAULT 30,
  updated_at             TEXT DEFAULT (datetime('now'))
);

-- `scope` separates tile and WFS bans (the MySQL schema had no way to tell them apart).
CREATE TABLE IF NOT EXISTS ip_quota_bans (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  scope       TEXT NOT NULL DEFAULT 'tile' CHECK (scope IN ('tile', 'wfs')),
  ip          TEXT NOT NULL,
  ban_type    TEXT NOT NULL CHECK (ban_type IN ('hourly', 'daily')),
  bytes_used  INTEGER NOT NULL DEFAULT 0,
  banned_at   TEXT DEFAULT (datetime('now')),
  expires_at  TEXT NOT NULL,
  released_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_bans_ip ON ip_quota_bans(ip, expires_at);
CREATE INDEX IF NOT EXISTS idx_bans_active ON ip_quota_bans(scope, released_at, expires_at);

CREATE TABLE IF NOT EXISTS ip_manual_blocks (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  cidr       TEXT NOT NULL,
  note       TEXT,
  created_at TEXT DEFAULT (datetime('now')),
  deleted_at TEXT
);

CREATE TABLE IF NOT EXISTS ua_blocks (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  pattern    TEXT NOT NULL,
  note       TEXT,
  created_at TEXT DEFAULT (datetime('now')),
  deleted_at TEXT
);
-- Seeded once by this migration so admin deletions are not undone on restart.
INSERT INTO ua_blocks (pattern, note)
  SELECT 'curl/', 'default block' WHERE NOT EXISTS (SELECT 1 FROM ua_blocks WHERE pattern = 'curl/');
INSERT INTO ua_blocks (pattern, note)
  SELECT 'wget/', 'default block' WHERE NOT EXISTS (SELECT 1 FROM ua_blocks WHERE pattern = 'wget/');

CREATE TABLE IF NOT EXISTS ua_incidents (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  ip         TEXT NOT NULL,
  user_agent TEXT NOT NULL,
  path       TEXT NOT NULL,
  status     TEXT NOT NULL DEFAULT 'new' CHECK (status IN ('new', 'reviewed', 'ignored', 'blocked')),
  created_at TEXT DEFAULT (datetime('now'))
);
CREATE INDEX IF NOT EXISTS idx_ua_incidents_created ON ua_incidents(created_at);
CREATE INDEX IF NOT EXISTS idx_ua_incidents_status ON ua_incidents(status);

-- CSDI (Common Spatial Data Infrastructure) external layer catalogue.
CREATE TABLE IF NOT EXISTS csdi_layers (
  id               TEXT PRIMARY KEY,
  source_id        TEXT,
  dept             TEXT NOT NULL DEFAULT '',
  title_en         TEXT NOT NULL DEFAULT '',
  title_zh         TEXT NOT NULL DEFAULT '',
  description      TEXT NOT NULL DEFAULT '',
  service_url      TEXT NOT NULL,
  service_type     TEXT NOT NULL DEFAULT 'arcgis_feature',
  category         TEXT NOT NULL DEFAULT 'general',
  feature_count    INTEGER,
  count_checked_at TEXT,
  is_active        INTEGER NOT NULL DEFAULT 1,
  sort_order       INTEGER NOT NULL DEFAULT 0,
  created_at       TEXT DEFAULT (datetime('now')),
  updated_at       TEXT DEFAULT (datetime('now'))
);
CREATE INDEX IF NOT EXISTS idx_csdi_dept ON csdi_layers(dept);
CREATE INDEX IF NOT EXISTS idx_csdi_source ON csdi_layers(source_id);

-- Runtime settings editable from the admin panel (UA toggle, SEO JSON, password override, ...).
CREATE TABLE IF NOT EXISTS settings (
  key        TEXT PRIMARY KEY,
  value      TEXT NOT NULL,
  updated_at TEXT DEFAULT (datetime('now'))
);
