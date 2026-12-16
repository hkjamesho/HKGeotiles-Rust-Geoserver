# HK GeoTiles Rust Geoserver

Standalone Axum server for MBTiles, OGC WMTS 1.0 and WFS 2.0, with a SQLite
catalogue and an embedded administrator interface. The server stores its
application database, uploaded MBTiles and WFS GeoJSON in configurable local
directories; it does not require MySQL or Node.js.

## Install

Prebuilt binaries are published for Linux (x86_64/aarch64, glibc), macOS
(Apple silicon/Intel) and Windows (x64) when a `v*` tag is pushed. The
installers verify the SHA-256 checksum, write a starter config with absolute
paths, and prompt for the admin password.

**Linux / macOS** (run with `sudo sh` on Linux for a system install with a
dedicated `hkgeotiles` user; otherwise it installs per user):

```sh
curl -fsSL https://raw.githubusercontent.com/hkjamesho/HKGeotiles-Rust-Geoserver/main/install.sh | sh
# also install and start a background service (systemd / launchd):
curl -fsSL https://raw.githubusercontent.com/hkjamesho/HKGeotiles-Rust-Geoserver/main/install.sh | sh -s -- --service
```

**Windows** (PowerShell; use an elevated prompt for a machine-wide install):

```powershell
irm https://raw.githubusercontent.com/hkjamesho/HKGeotiles-Rust-Geoserver/main/install.ps1 | iex
# with options:
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/hkjamesho/HKGeotiles-Rust-Geoserver/main/install.ps1))) -Service
```

| | Linux (root) | Linux (user) | macOS | Windows (admin / user) |
|---|---|---|---|---|
| Binary | `/usr/local/bin` | `~/.local/bin` | `~/.local/bin` | `%ProgramFiles%\HKGeoTiles` / `%LOCALAPPDATA%\Programs\HKGeoTiles` |
| Config | `/etc/hkgeotiles` | `~/.config/hkgeotiles` | `~/Library/Application Support/HKGeoTiles` | `<data>\config.toml` |
| Data | `/var/lib/hkgeotiles` | `~/.local/share/hkgeotiles` | `…/HKGeoTiles/data` | `%ProgramData%\HKGeoTiles` / `%LOCALAPPDATA%\HKGeoTiles` |
| Service | systemd unit | systemd `--user` | launchd LaunchAgent | startup task (SYSTEM) / logon Run entry |

Options: `--version v1.0.0` / `-Version`, `--service` / `-Service`,
`--from-source` / `-FromSource` (needs Rust), `--port`, `--host`,
`--no-password` / `-NoPassword`, `--prefix` / `-InstallDir`, and
`--uninstall [--purge]` / `-Uninstall [-Purge]`. Re-running the installer
upgrades the binary, keeps the config and database, and restarts a running
service. Both scripts are plain text; read them before piping to a shell.

Releases are built by `.github/workflows/release.yml`: bump `version` in
`Cargo.toml`, then push a matching lowercase tag (for example,
`git tag v1.0.0 && git push origin v1.0.0`).

## Build and run

```sh
cargo build --release
./target/release/hkgeotiles-server --config config.toml serve
```

The default command is `serve`, so `hkgeotiles-server` also starts the server.
The default listener is `0.0.0.0:3000`. Copy
[`config.example.toml`](config.example.toml) to `config.toml` and set storage
paths and network options for the host. `HOST`, `PORT`, `TRUST_PROXY`,
`PUBLIC_URL`, `MBTILES_DIR`, `GEOJSON_DIR`, `CHUNKS_DIR`, `DB_PATH`, and
`ADMIN_PASSWORD_HASH` environment variables override the matching settings.
`ADMIN_PASSWORD` can bootstrap a first-run credential, but it is hashed immediately
and only the bcrypt hash is stored in SQLite. `ADMIN_PASSWORD_HASH` takes precedence
for bootstrap. SQLite migrations run at startup.

Set the administrator password interactively before exposing the service:

```sh
./target/release/hkgeotiles-server --config config.toml set-admin-password
```

The password is bcrypt-hashed and stored in the application database. The
`hash-password` command prints a bcrypt hash for use in a protected config
management system; `migrate` applies pending schema migrations. Passwords must
be at least 10 characters. `RUST_LOG` controls tracing output.

For systemd deployments, see [`deploy/hkgeotiles.service`](deploy/hkgeotiles.service).
Run the binary as an unprivileged user and ensure its data directories are
writable by that account.

## Services

| Method | Path | Description |
|---|---|---|
| GET | `/health` | Readiness check, including the SQLite connection |
| GET | `/api/tiles/{filename}/{z}/{x}/{y}` | XYZ tile from a named MBTiles file |
| GET | `/api/tiles/dataset/{dataset_id}/{z}/{x}/{y}` | Tile from the matching dataset zoom segment |
| GET | `/api/datasets` | Public, non-hidden catalogue |
| GET | `/api/datasets/available` | Public MBTiles datasets and segments |
| GET | `/api/datasets/featured` | Public featured datasets |
| POST | `/api/datasets/view`, `/api/datasets/like` | Increment engagement counts |
| GET | `/api/mbtiles/index` | Files present in MBTiles storage |
| GET | `/api/mbtiles/tilejson/{dataset_id}` | TileJSON for a dataset |
| GET | `/api/csdi/layers` | Active CSDI catalogue entries |
| GET | `/api/geojson?file=...` | Publicly serve a safe stored GeoJSON file |
| GET | `/api/wmts` | WMTS capabilities or KVP GetTile |
| GET | `/api/wmts/{layer}/{matrix}/{row}/{col}[.ext]` | WMTS REST tile; extension is optional |
| GET/POST | `/api/wfs` | WFS capabilities, schema and feature requests |
| GET | `/api/wfs/layers` | Active WFS layer catalogue |
| GET | `/admin/` | Embedded admin application |

Tile coordinates in requests are XYZ and are flipped to TMS for MBTiles lookup.
Tile responses are content-sniffed, cached for one day, and return `204` for
empty tiles. Vector tile gzip encoding is negotiated with the client.

### QGIS WMTS

In the admin Datasets tab, enable WMTS for each MBTiles dataset to publish.
In QGIS, create a **WMS/WMTS** connection using
`https://your-server/api/wmts?SERVICE=WMTS&REQUEST=GetCapabilities`, then
connect and add a layer. The bare `/api/wmts` URL also works with QGIS.
Capabilities can be cached for up to five minutes after changing a dataset.
QGIS's WMS/WMTS raster provider needs raster tiles; vector (PBF/MVT) tiles
require a compatible vector-tile client and styling.

For deployments behind HTTPS or a reverse proxy, set `server.public_url` (or
`PUBLIC_URL`) to the externally accessible base URL so advertised tile links
are reachable from QGIS.

### Administrator API

All `/api/admin/*` routes except `/api/admin/auth` require
`Authorization: Bearer <session-token-or-admin-password>`. Login with
`POST /api/admin/auth` and `{ "password": "…" }`; the response contains a
session token. The live event stream accepts that session token through
`/api/admin/ua-live?token=…`. Password change is
`PUT /api/admin/auth/password`.

The admin API provides:

* Dataset catalogue CRUD and featured ordering (`/datasets`,
  `/datasets/featured`).
* MBTiles dataset, segment, orphan and disk management (`/mbtiles`,
  `/mbtiles/segments`, `/mbtiles/orphans`, `/disk-usage`).
* Single multipart and chunked MBTiles upload (`/mbtiles/upload`,
  `/mbtiles/upload-chunk`, `/mbtiles/upload-assemble`); chunk requests use a
  raw binary request body with `uploadId`, `chunkIndex` and `totalChunks`
  query parameters.
* WFS GeoJSON upload, layer CRUD, bandwidth and WFS quota management
  (`/wfs/*`).
* CSDI layer CRUD, catalogue import, deduplication, feature-count probing and
  department visibility (`/csdi/*`).
* Tile/WFS quotas, active bans and CIDR blocks (`/mbtiles/quota`,
  `/wfs/quota`).
* User-agent block patterns, toggle, incident review and SSE stream
  (`/ua-blocks`, `/ua-incidents`, `/ua-live`).
* Tile bandwidth rollups, log pruning, diagnostics, stats, SEO settings,
  runtime reload and cache management.

## Storage and configuration

Defaults: `private/mbtiles/`, `private/geotiff/static/`,
`private/mbtiles/chunks/` and `private/hkgeotiles.db`. The app database uses
SQLite WAL mode and foreign keys. MBTiles files are schema-validated before
registration and normalized to DELETE journal mode for serving.

The server trusts no forwarded IP headers by default. Set `server.trust_proxy`
to the number of known proxy hops only when requests actually pass through
those proxies. Never expose the admin password or database to clients. Use
TLS at a trusted reverse proxy for public deployments; enable `server.hsts`
only when the endpoint is HTTPS.

## Implementation notes

* Tokio, Axum and a pooled `rusqlite` connection layer replace the Node/Express
  and MySQL stack.
* MBTiles connections, segment metadata, quotas and WFS spatial indexes are
  cached in memory; access logs are written asynchronously in batches.
* The rollup uses a persistent log-row watermark, so rerunning it does not
  count prior log rows again. Period keys are UTC.
* The admin UI is a small embedded vanilla-JavaScript SPA rather than React.
  It keeps the returned bearer token in tab-scoped session storage and uses no
  inline scripts, complying with the admin Content Security Policy.
* CSDI catalogue probing is limited to 500 records per call and six concurrent
  requests. Chunk upload currently accepts raw binary chunks; multipart chunk
  submission is not implemented.

## Development checks

```sh
cargo fmt --all -- --check
cargo test --all-targets
cargo clippy --all-targets -- -D warnings
node --check admin-ui/app.js
```
