# HK GeoTiles Rust Geoserver

Version 1.2.0. Standalone Axum server for MBTiles, OGC WMTS 1.0, WMS 1.3.0 and WFS 2.0,
with a SQLite catalogue, an embedded public operations page, and an embedded
administrator interface. The server stores its application database, uploaded
MBTiles and WFS GeoJSON in configurable local directories. It does not require
MySQL or Node.js.

`/` is the public operations page. It shows live health, published datasets,
WFS layers, MBTiles files, and copyable service addresses. It does not link to
the administrator. `/admin/` is the administrator application.

Local data under `private/` and the host `config.toml` are runtime files.
They are not part of the published source tree.

## Install

Prebuilt binaries are published for Linux (x86_64/aarch64, glibc), macOS
(Apple silicon/Intel) and Windows (x64) when a `v*` tag is pushed. The tag
must match `version` in `Cargo.toml` (`v1.2.0` for this tree). The installers
verify the SHA-256 checksum, write a starter config with absolute paths, and
prompt for the admin password.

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

Options: `--version v1.2.0` / `-Version`, `--service` / `-Service`,
`--from-source` / `-FromSource` (needs Rust), `--port`, `--host`,
`--no-password` / `-NoPassword`, `--prefix` / `-InstallDir`, and
`--uninstall [--purge]` / `-Uninstall [-Purge]`. Re-running the installer
upgrades the binary, keeps the config and database, and restarts a running
service. Both scripts are plain text; read them before piping to a shell.

Releases are built by `.github/workflows/release.yml`: bump `version` in
`Cargo.toml`, then push a matching tag (`git tag v1.2.0 && git push origin v1.2.0`).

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
`ADMIN_PASSWORD` can bootstrap a first-run credential, but it is hashed
immediately and only the bcrypt hash is stored in SQLite.
`ADMIN_PASSWORD_HASH` takes precedence for bootstrap. SQLite migrations run at
startup.

A new database starts with the initial administrator password `password`.
Signing in with it opens a required password change; the admin panel and its
API stay unavailable until that password is replaced with one of at least 10
characters. `ADMIN_PASSWORD` or `ADMIN_PASSWORD_HASH` still bootstrap a chosen
credential instead, and that credential does not require the first-login
change. An existing stored password is left unchanged. The password can also
be set before exposing the service:

```sh
./target/release/hkgeotiles-server --config config.toml set-admin-password
```

The password is bcrypt-hashed and stored in the application database. The
`hash-password` command prints a bcrypt hash for use in a protected config
management system; `migrate` applies pending schema migrations. Passwords must
be at least 10 characters. Sessions last 12 hours by default
(`auth.session_ttl_secs`). `RUST_LOG` controls tracing output.

For systemd deployments, see [`deploy/hkgeotiles.service`](deploy/hkgeotiles.service).
Run the binary as an unprivileged user and ensure its data directories are
writable by that account.

A local release archive for the current host can be built with
`deploy/package.sh` after `cargo build --release --locked`.

## Railway deployment

Railway builds the repository with the included `Dockerfile` and checks
`/health` for readiness. Deploy from this repository as a Docker service.

1. Create a persistent Railway volume mounted at `/data`.
2. Set `ADMIN_PASSWORD` to an initial password of at least 10 characters.
3. Set `PUBLIC_URL` to the service's public HTTPS URL.
4. Optionally set `TRUST_PROXY=1` (the Docker default) for Railway's reverse proxy.

The container stores the SQLite database and uploaded data under `/data`:

| Variable | Default |
|---|---|
| `MBTILES_DIR` | `/data/mbtiles` |
| `GEOJSON_DIR` | `/data/geojson` |
| `DB_PATH` | `/data/hkgeotiles.db` |
| `CHUNKS_DIR` | `<MBTILES_DIR>/chunks` |

Railway provides `PORT`; the server binds to `0.0.0.0` and overrides the
configured port from that environment variable. Keep the volume mounted so
catalogue data and uploaded files survive redeploys.

## Interfaces

The public page at `/` refreshes server status, catalogue counts, preload
activity, storage, and privacy-safe 24-hour tile/WFS usage. It shows aggregate
request bytes, unique-client count, and client-type totals, but not IP
addresses or raw user-agent strings. Service addresses copy on click. They do
not navigate, and the page does not mention `/admin`.

The administrator application at `/admin/` has these sections:

| Section | What it manages |
|---|---|
| Overview | Catalogue counts, uptime, log writer, and live user-agent events |
| Datasets | Public catalogue metadata, visibility, featured flag, and tile publication |
| MBTiles | Segments, chunked upload, orphan files, and disk usage |
| WFS | GeoJSON layer upload, metadata, and publication |
| Quotas | Tile and WFS byte/request limits, CIDR blocks, and bans |
| UA incidents | User-agent patterns, the blocking switch, and incident review |
| Access logs | Recent tile/WFS records by UTC time, IP, target, usage, status, client type, and user agent; filtering and pruning |
| System | Password, SEO JSON, cache reload, migrations, rollup, and diagnostics |

There is no CSDI management screen. Existing CSDI catalogue rows remain
readable at `GET /api/csdi/layers`, filtered by the stored
`csdi_dept_visibility` setting.

## Services

| Method | Path | Description |
|---|---|---|
| GET | `/` | Public operations page |
| GET | `/health` | Readiness check, including SQLite, version, and uptime |
| GET | `/api/status` | Public runtime counts: datasets, tiles, WFS, preload, and storage |
| GET | `/api/tiles/{filename}/{z}/{x}/{y}` | XYZ tile from a published dataset's MBTiles file |
| GET | `/api/tiles/dataset/{dataset_id}/{z}/{x}/{y}` | Tile from the matching dataset zoom segment |
| GET | `/api/datasets` | Public, non-hidden catalogue |
| GET | `/api/datasets/available` | Public MBTiles datasets, segments, and ready-to-use URLs |
| GET | `/api/datasets/featured` | Public featured datasets, ordered by `featured_order` |
| POST | `/api/datasets/view`, `/api/datasets/like` | Increment engagement counts |
| GET | `/api/mbtiles/index` | Published MBTiles files |
| GET | `/api/mbtiles/tilejson/{dataset_id}` | TileJSON for a dataset |
| GET | `/api/csdi/layers` | Active CSDI catalogue entries already stored in SQLite |
| GET | `/api/geojson?file=...` | GeoJSON for an active WFS layer |
| GET | `/api/wms` | WMS 1.1.1 / 1.3.0 GetCapabilities and GetMap for published raster layers |
| GET | `/api/wmts` | WMTS capabilities or KVP GetTile |
| GET | `/api/wmts/{layer}/{matrix}/{row}/{col}[.ext]` | WMTS REST tile; extension is optional |
| GET/POST | `/api/wfs` | WFS capabilities, schema and feature requests |
| GET | `/api/wfs/layers` | Active WFS layer catalogue |
| GET | `/admin/` | Embedded admin application |

Tile coordinates in requests are XYZ and are flipped to TMS for MBTiles lookup.
Tile responses are content-sniffed, cached for one day, and return `204` for
empty tiles. Vector tile gzip encoding is negotiated with the client. Dataset
tile requests also schedule a small in-memory preload of nearby tiles. That
preload is not a disk tile cache.

### QGIS WMTS

Uploading an MBTiles file publishes it to WMTS, WMS, and XYZ. Hide the dataset
or turn publication off to remove it from those services.
In QGIS, create a **WMS/WMTS** connection using
`https://your-server/api/wmts?SERVICE=WMTS&REQUEST=GetCapabilities`, then
connect and add a layer. The bare `/api/wmts` URL also works with QGIS.
For WMS, use `https://your-server/api/wms?SERVICE=WMS&REQUEST=GetCapabilities`
(1.3.0 `EPSG:4326` is latitude, longitude; `EPSG:3857` is metres).
For XYZ, use `https://your-server/api/tiles/dataset/{id}/{z}/{x}/{y}.png`.
WMS GetMap accepts only `image/png` and `image/jpeg`. PNG and JPEG layers
overzoom on WMS and XYZ. WMTS overzooms PNG, JPEG, and WebP: requests past
the stored max zoom are resampled from the parent tile instead of returning
an empty tile. Vector tiles are not resampled.
Capabilities can be cached for up to five minutes after changing a dataset.
QGIS's WMS/WMTS raster provider needs raster tiles; vector (PBF/MVT) tiles
require a compatible vector-tile client and styling.

For deployments behind HTTPS or a reverse proxy, set `server.public_url` (or
`PUBLIC_URL`) to the externally accessible base URL so advertised tile links
are reachable from QGIS.

### Administrator API

All `/api/admin/*` routes except `/api/admin/auth` and `/api/admin/auth/setup`
require `Authorization: Bearer <session-token-or-admin-password>`. Login with
`POST /api/admin/auth` and `{ "password": "…" }`; the response contains a
session token. The first password can be created with
`POST /api/admin/auth/setup` only while no password is configured. The live
event stream accepts a session token, not the password, through
`/api/admin/ua-live?token=…`. Password change is
`PUT /api/admin/auth/password` and revokes existing sessions.

The admin API provides:

* Dataset catalogue CRUD and featured ordering (`/datasets`,
  `/datasets/featured`).
* MBTiles dataset, segment, orphan and disk management (`/mbtiles`,
  `/mbtiles/segments`, `/mbtiles/orphans`, `/disk-usage`).
* Single multipart and chunked MBTiles upload (`/mbtiles/upload`,
  `/mbtiles/upload-chunk`, `/mbtiles/upload-assemble`); chunk requests use a
  raw binary request body with `uploadId`, `chunkIndex` and `totalChunks`
  query parameters. The admin UI uploads in chunks and does not resume a
  partial upload.
* WFS GeoJSON upload, layer CRUD, bandwidth, and WFS quota management
  (`/wfs/*`).
* Tile and WFS quotas, active bans, and CIDR blocks (`/mbtiles/quota`,
  `/wfs/quota`). A limit of `0` means unlimited. New databases start at
  512 MiB/hour and 10 GiB/day for tiles, 60 tile requests/minute, 500 MiB/hour
  and 2 GiB/day for WFS, and 30 WFS requests/minute. WFS GetFeature defaults
  to 10,000 features.
* User-agent block patterns, toggle, incident review, and SSE stream
  (`/ua-blocks`, `/ua-incidents`, `/ua-live`). OGC, health, and admin paths
  are exempt from user-agent blocking.
* Tile/WFS access-log search and summaries (`/access-logs`), tile bandwidth
  rollups, log pruning, diagnostics, stats, SEO settings, runtime reload, and
  cache management. Raw IP and user-agent detail is admin-only; the public
  status endpoint exposes aggregate usage only. Aggregate daily tile rollups
  are retained when raw rows are pruned. A 30-90 day operational window is a
  practical default for raw logs; increase it only where incident analysis or
  a legal retention policy requires it.

## Storage and configuration

Defaults: `private/mbtiles/`, `private/geotiff/static/`,
`private/mbtiles/chunks/`, and `private/hkgeotiles.db`. The example upload
limits are a 5 MiB chunk size and a 100 GiB single-upload ceiling. The app
database uses SQLite WAL mode and foreign keys. MBTiles files are
schema-validated before registration and normalized to DELETE journal mode for
serving.

The server trusts no forwarded IP headers by default. Set `server.trust_proxy`
to the number of known proxy hops only when requests actually pass through
those proxies. Never expose the admin password or database to clients. Use
TLS at a trusted reverse proxy for public deployments; enable `server.hsts`
only when the endpoint is HTTPS.

Responses set `X-Frame-Options`, `X-Content-Type-Options`, and
`Referrer-Policy`. The admin UI also sets a Content Security Policy that allows
only same-origin scripts. Admin API responses are `no-store`.

## Implementation notes

* Tokio, Axum, and a pooled `rusqlite` connection layer replace the Node/Express
  and MySQL stack.
* MBTiles connections, segment metadata, quotas, and WFS spatial indexes are
  cached in memory. Access logs are written asynchronously in batches.
* Dataset tile reads use four preload workers and a bounded in-memory queue.
  Repeated requests for the same tile are deduplicated. Tile responses include
  an ETag and can return `304`.
* The rollup uses a persistent log-row watermark, so rerunning it does not
  count prior log rows again. Period keys are UTC. Raw access logs older than
  `rollup.log_retention_days` are pruned after rollup (`0` keeps them).
* The public and admin UIs are embedded vanilla-JavaScript pages, compiled into
  the binary. HTML, CSS, and JavaScript changes are not visible until the
  server is rebuilt and restarted. The admin UI keeps the bearer token in
  tab-scoped session storage.
* Chunk upload currently accepts raw binary chunks; multipart chunk
  submission is not implemented.

## Development checks

```sh
cargo fmt --all -- --check
cargo test --all-targets
cargo clippy --all-targets -- -D warnings
node --check admin-ui/app.js
node --check public-ui/app.js
```
