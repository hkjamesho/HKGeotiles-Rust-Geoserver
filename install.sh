#!/bin/sh
# HK GeoTiles installer for Linux and macOS.
#
#   curl -fsSL https://raw.githubusercontent.com/hkjamesho/HKGeotiles-Rust-Geoserver/main/install.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/hkjamesho/HKGeotiles-Rust-Geoserver/main/install.sh | sh -s -- --service
#
# Run `install.sh --help` for all options. Windows users: see install.ps1.
set -eu

REPO="${HKGEOTILES_REPO:-hkjamesho/HKGeotiles-Rust-Geoserver}"
BIN="hkgeotiles-server"
SERVICE_NAME="hkgeotiles"
SERVICE_USER="hkgeotiles"
CONFIG_NEW=0
LAUNCHD_LABEL="org.hkgeotiles.server"

VERSION="latest"
WITH_SERVICE=0
FROM_SOURCE=0
UNINSTALL=0
PURGE=0
SET_PASSWORD=1
HOST="127.0.0.1"
PORT="3000"
BIN_DIR_OVERRIDE=""

say() { printf '%s\n' "$*"; }
warn() { printf 'warning: %s\n' "$*" >&2; }
die() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}
have() { command -v "$1" >/dev/null 2>&1; }

usage() {
  cat <<EOF
Install the HK GeoTiles server (${BIN}) on Linux or macOS.

Usage: install.sh [options]

Options:
  --version VERSION   Release tag to install (default: latest), e.g. v1.1.1
  --service           Also install and start a background service
                      (systemd on Linux, launchd on macOS)
  --from-source       Build with cargo instead of downloading a release binary
  --prefix DIR        Directory for the binary (default depends on scope)
  --host ADDRESS      Listen address written to a new config (default: ${HOST})
  --port PORT         Listen port written to a new config (default: ${PORT})
  --no-password       Do not prompt for the admin password
  --uninstall         Remove the binary and service (keeps config and data)
  --purge             With --uninstall, also delete config and data
  -h, --help          Show this help

Scope:
  Linux, as root   binary /usr/local/bin, config /etc/${SERVICE_NAME},
                   data /var/lib/${SERVICE_NAME}, system user '${SERVICE_USER}'
  Linux, non-root  ~/.local/bin, ~/.config/${SERVICE_NAME}, ~/.local/share/${SERVICE_NAME}
  macOS            ~/.local/bin, ~/Library/Application Support/HKGeoTiles
                   (per-user LaunchAgent; do not run as root)
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --version | --prefix | --host | --port)
      [ $# -ge 2 ] || die "$1 requires a value"
      opt="$1"
      val="$2"
      shift 2
      case "$opt" in
        --version) VERSION="$val" ;;
        --prefix) BIN_DIR_OVERRIDE="$val" ;;
        --host) HOST="$val" ;;
        --port) PORT="$val" ;;
      esac
      ;;
    --version=*) VERSION="${1#*=}"; shift ;;
    --prefix=*) BIN_DIR_OVERRIDE="${1#*=}"; shift ;;
    --host=*) HOST="${1#*=}"; shift ;;
    --port=*) PORT="${1#*=}"; shift ;;
    --service) WITH_SERVICE=1; shift ;;
    --from-source) FROM_SOURCE=1; shift ;;
    --no-password) SET_PASSWORD=0; shift ;;
    --uninstall) UNINSTALL=1; shift ;;
    --purge) PURGE=1; shift ;;
    -h | --help) usage; exit 0 ;;
    *) die "unknown option: $1 (see --help)" ;;
  esac
done

case "$PORT" in
  '' | *[!0-9]*) die "invalid --port: $PORT" ;;
esac
[ "$PORT" -ge 1 ] && [ "$PORT" -le 65535 ] || die "invalid --port: $PORT"
case "$HOST" in
  '' | *[!0-9A-Za-z.:_-]*) die "invalid --host: $HOST" ;;
esac
case "$VERSION" in
  latest) ;;
  '' | *[!0-9A-Za-z._+-]*) die "invalid --version: $VERSION" ;;
  v*) ;;
  *) VERSION="v$VERSION" ;;
esac

OS=""
TARGET=""
detect_platform() {
  uname_os=$(uname -s)
  arch=$(uname -m)
  case "$arch" in
    x86_64 | amd64) cpu="x86_64" ;;
    aarch64 | arm64) cpu="aarch64" ;;
    *) die "unsupported CPU architecture: $arch" ;;
  esac
  case "$uname_os" in
    Linux)
      OS="linux"
      TARGET="$cpu-unknown-linux-gnu"
      if have ldd && ldd --version 2>&1 | grep -qi musl; then
        die "prebuilt binaries need glibc; on musl systems such as Alpine use --from-source"
      fi
      ;;
    Darwin)
      OS="macos"
      # A shell running under Rosetta reports x86_64 on Apple silicon.
      if [ "$cpu" = "x86_64" ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" = "1" ]; then
        cpu="aarch64"
      fi
      TARGET="$cpu-apple-darwin"
      ;;
    *) die "unsupported OS: $uname_os (on Windows use install.ps1)" ;;
  esac
}

SCOPE="user"
BIN_DIR=""
CONF_DIR=""
DATA_DIR=""
set_paths() {
  if [ "$(id -u)" -eq 0 ]; then
    [ "$OS" = "macos" ] && die "do not run as root on macOS; the installer installs per user"
    SCOPE="system"
    BIN_DIR="/usr/local/bin"
    CONF_DIR="/etc/$SERVICE_NAME"
    DATA_DIR="/var/lib/$SERVICE_NAME"
  elif [ "$OS" = "macos" ]; then
    BIN_DIR="$HOME/.local/bin"
    CONF_DIR="$HOME/Library/Application Support/HKGeoTiles"
    DATA_DIR="$CONF_DIR/data"
  else
    BIN_DIR="$HOME/.local/bin"
    CONF_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/$SERVICE_NAME"
    DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/$SERVICE_NAME"
  fi
  [ -n "$BIN_DIR_OVERRIDE" ] && BIN_DIR="$BIN_DIR_OVERRIDE"
  CONFIG="$CONF_DIR/config.toml"
  # These paths are written into TOML, XML and systemd files unescaped.
  for p in "$BIN_DIR" "$CONF_DIR" "$DATA_DIR"; do
    case "$p" in
      /*) ;;
      *) die "path must be absolute: $p" ;;
    esac
    case "$p" in
      *[\"\\\&\<\>\$\`]* | *'
'*) die "unsupported character in path: $p" ;;
    esac
  done
}

download() {
  if have curl; then
    curl -fsSL --retry 3 -o "$2" "$1"
  elif have wget; then
    wget -q -O "$2" "$1"
  else
    die "curl or wget is required"
  fi
}

sha256_of() {
  if have sha256sum; then
    sha256sum "$1" | cut -d' ' -f1
  elif have shasum; then
    shasum -a 256 "$1" | cut -d' ' -f1
  else
    die "sha256sum or shasum is required to verify the download"
  fi
}

TMP=""
cleanup() { [ -n "$TMP" ] && rm -rf "$TMP"; }
trap cleanup EXIT INT TERM

SRC_BIN=""
fetch_release() {
  asset="$BIN-$TARGET.tar.gz"
  if [ -n "${HKGEOTILES_DOWNLOAD_BASE:-}" ]; then
    base="$HKGEOTILES_DOWNLOAD_BASE"
  elif [ "$VERSION" = "latest" ]; then
    base="https://github.com/$REPO/releases/latest/download"
  else
    base="https://github.com/$REPO/releases/download/$VERSION"
  fi
  have tar || die "tar is required"
  say "Downloading $asset ($VERSION)"
  download "$base/$asset" "$TMP/$asset" ||
    die "could not download $base/$asset (no release published yet? try --from-source)"
  download "$base/$asset.sha256" "$TMP/$asset.sha256" ||
    die "could not download the checksum for $asset"
  expected=$(head -n 1 "$TMP/$asset.sha256" | cut -d' ' -f1)
  actual=$(sha256_of "$TMP/$asset")
  [ -n "$expected" ] && [ "$expected" = "$actual" ] ||
    die "checksum mismatch for $asset (expected $expected, got $actual)"
  tar -xzf "$TMP/$asset" -C "$TMP"
  SRC_BIN="$TMP/$BIN-$TARGET/$BIN"
  [ -f "$SRC_BIN" ] || die "archive did not contain $BIN-$TARGET/$BIN"
}

build_from_source() {
  have cargo || die "cargo is required for --from-source (https://rustup.rs)"
  script_dir=$(cd "$(dirname "$0")" 2>/dev/null && pwd || true)
  if [ -n "$script_dir" ] && [ -f "$script_dir/Cargo.toml" ] && grep -q "name = \"$BIN\"" "$script_dir/Cargo.toml"; then
    say "Building from $script_dir"
    cargo install --locked --path "$script_dir" --root "$TMP" --bin "$BIN"
  elif [ "$VERSION" = "latest" ]; then
    say "Building the default branch of $REPO"
    cargo install --locked --git "https://github.com/$REPO" --root "$TMP" --bin "$BIN"
  else
    say "Building $REPO $VERSION"
    cargo install --locked --git "https://github.com/$REPO" --tag "$VERSION" --root "$TMP" --bin "$BIN"
  fi
  SRC_BIN="$TMP/bin/$BIN"
}

install_binary() {
  mkdir -p "$BIN_DIR"
  cp "$SRC_BIN" "$BIN_DIR/$BIN.new"
  chmod 0755 "$BIN_DIR/$BIN.new"
  mv -f "$BIN_DIR/$BIN.new" "$BIN_DIR/$BIN"
  say "Installed $BIN_DIR/$BIN"
}

service_user_exists() { id "$SERVICE_USER" >/dev/null 2>&1; }

ensure_service_user() {
  [ "$SCOPE" = "system" ] || return 0
  service_user_exists && return 0
  nologin=$(command -v nologin 2>/dev/null || echo /usr/sbin/nologin)
  if have useradd; then
    useradd --system --home-dir "$DATA_DIR" --no-create-home --shell "$nologin" "$SERVICE_USER"
  elif have adduser; then
    adduser --system --home "$DATA_DIR" --no-create-home --shell "$nologin" --group "$SERVICE_USER"
  else
    die "cannot create the '$SERVICE_USER' user (no useradd or adduser)"
  fi
}

write_config() {
  mkdir -p "$CONF_DIR" "$DATA_DIR/mbtiles" "$DATA_DIR/geojson"
  if [ -e "$CONFIG" ]; then
    say "Keeping existing config $CONFIG"
    CONFIG_NEW=0
  else
    CONFIG_NEW=1
    cat >"$CONFIG" <<EOF
# HK GeoTiles server configuration. See config.example.toml in the repository
# for every option.
[server]
host = "$HOST"
port = $PORT
# Set to the number of reverse proxies in front of this server, if any.
trust_proxy = 0
# public_url = "https://tiles.example.org"

[storage]
mbtiles_dir = "$DATA_DIR/mbtiles"
geojson_dir = "$DATA_DIR/geojson"
chunks_dir = "$DATA_DIR/chunks"
db_path = "$DATA_DIR/hkgeotiles.db"

[upload]
chunk_size_bytes = 5242880
max_single_upload_bytes = 107374182400
max_total_chunks = 40000
EOF
    say "Wrote $CONFIG"
  fi
  if [ "$SCOPE" = "system" ]; then
    chown root:"$SERVICE_USER" "$CONFIG"
    chmod 0640 "$CONFIG"
    chown -R "$SERVICE_USER:$SERVICE_USER" "$DATA_DIR"
    chmod 0750 "$DATA_DIR"
  fi
}

run_server_cli() {
  if [ "$SCOPE" = "system" ]; then
    have runuser || return 127
    runuser -u "$SERVICE_USER" -- "$BIN_DIR/$BIN" --config "$CONFIG" "$@"
  else
    "$BIN_DIR/$BIN" --config "$CONFIG" "$@"
  fi
}

PASSWORD_HINT=""
maybe_set_password() {
  [ "$SET_PASSWORD" = 1 ] || return 0
  if [ -e "$DATA_DIR/hkgeotiles.db" ]; then
    say "Database already exists; keeping the current admin password."
    return 0
  fi
  PASSWORD_HINT="Set the admin password with: ${SCOPE_PREFIX}$BIN_DIR/$BIN --config \"$CONFIG\" set-admin-password"
  # The password prompt reads from the terminal, so it also works with `curl | sh`.
  if ! (: </dev/tty) 2>/dev/null; then
    return 0
  fi
  say ""
  say "Choose an admin password (at least 10 characters)."
  if run_server_cli set-admin-password; then
    PASSWORD_HINT=""
  else
    warn "could not set the admin password"
  fi
}

install_systemd_system() {
  have systemctl || {
    warn "systemctl not found; skipping service installation"
    return 0
  }
  cat >"/etc/systemd/system/$SERVICE_NAME.service" <<EOF
[Unit]
Description=HK GeoTiles Rust map server
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=$SERVICE_USER
Group=$SERVICE_USER
StateDirectory=$SERVICE_NAME
WorkingDirectory=$DATA_DIR
Environment=RUST_LOG=info
ExecStart=$BIN_DIR/$BIN --config $CONFIG serve
Restart=on-failure
RestartSec=3
NoNewPrivileges=true
PrivateTmp=true
ProtectHome=true
ProtectSystem=strict
ReadWritePaths=$DATA_DIR
CapabilityBoundingSet=
LockPersonality=true
MemoryDenyWriteExecute=true
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
RestrictSUIDSGID=true

[Install]
WantedBy=multi-user.target
EOF
  chmod 0644 "/etc/systemd/system/$SERVICE_NAME.service"
  systemctl daemon-reload || warn "systemctl daemon-reload failed"
  systemctl enable "$SERVICE_NAME" || warn "could not enable $SERVICE_NAME"
  systemctl restart "$SERVICE_NAME" || warn "could not start $SERVICE_NAME (see: journalctl -u $SERVICE_NAME)"
  say "Service: systemctl status $SERVICE_NAME"
}

install_systemd_user() {
  have systemctl || {
    warn "systemctl not found; skipping service installation"
    return 0
  }
  unit_dir="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
  mkdir -p "$unit_dir"
  cat >"$unit_dir/$SERVICE_NAME.service" <<EOF
[Unit]
Description=HK GeoTiles Rust map server
After=network-online.target

[Service]
Type=simple
WorkingDirectory=$DATA_DIR
Environment=RUST_LOG=info
ExecStart=$BIN_DIR/$BIN --config $CONFIG serve
Restart=on-failure
RestartSec=3

[Install]
WantedBy=default.target
EOF
  if systemctl --user daemon-reload 2>/dev/null &&
    systemctl --user enable "$SERVICE_NAME" 2>/dev/null &&
    systemctl --user restart "$SERVICE_NAME"; then
    say "Service: systemctl --user status $SERVICE_NAME"
    say "To keep it running after logout: sudo loginctl enable-linger $(id -un)"
  else
    warn "could not start the user service (no user systemd session?)"
    say "Start it manually with: $BIN_DIR/$BIN --config \"$CONFIG\" serve"
  fi
}

install_launchd() {
  have launchctl || die "launchctl not found"
  plist_dir="$HOME/Library/LaunchAgents"
  plist="$plist_dir/$LAUNCHD_LABEL.plist"
  mkdir -p "$plist_dir"
  cat >"$plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$LAUNCHD_LABEL</string>
  <key>ProgramArguments</key>
  <array>
    <string>$BIN_DIR/$BIN</string>
    <string>--config</string>
    <string>$CONFIG</string>
    <string>serve</string>
  </array>
  <key>EnvironmentVariables</key><dict><key>RUST_LOG</key><string>info</string></dict>
  <key>WorkingDirectory</key><string>$DATA_DIR</string>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>$DATA_DIR/hkgeotiles.log</string>
  <key>StandardErrorPath</key><string>$DATA_DIR/hkgeotiles.log</string>
</dict>
</plist>
EOF
  domain="gui/$(id -u)"
  launchctl bootout "$domain/$LAUNCHD_LABEL" 2>/dev/null || true
  if launchctl bootstrap "$domain" "$plist"; then
    launchctl kickstart -k "$domain/$LAUNCHD_LABEL" || true
    say "Service: launchctl print $domain/$LAUNCHD_LABEL   (log: $DATA_DIR/hkgeotiles.log)"
  else
    warn "could not load $plist"
  fi
}

restart_existing_service() {
  # Upgrades should pick up the new binary without requiring --service again.
  case "$OS-$SCOPE" in
    linux-system)
      if have systemctl && systemctl is-active --quiet "$SERVICE_NAME" 2>/dev/null; then
        systemctl restart "$SERVICE_NAME" && say "Restarted $SERVICE_NAME"
      fi
      ;;
    linux-user)
      if have systemctl && systemctl --user is-active --quiet "$SERVICE_NAME" 2>/dev/null; then
        systemctl --user restart "$SERVICE_NAME" && say "Restarted $SERVICE_NAME"
      fi
      ;;
    macos-*)
      if have launchctl && launchctl print "gui/$(id -u)/$LAUNCHD_LABEL" >/dev/null 2>&1; then
        launchctl kickstart -k "gui/$(id -u)/$LAUNCHD_LABEL" && say "Restarted $LAUNCHD_LABEL"
      fi
      ;;
  esac
}

install_service() {
  case "$OS-$SCOPE" in
    linux-system) install_systemd_system ;;
    linux-user) install_systemd_user ;;
    macos-*) install_launchd ;;
  esac
}

do_uninstall() {
  case "$OS-$SCOPE" in
    linux-system)
      if have systemctl; then
        systemctl disable --now "$SERVICE_NAME" 2>/dev/null || true
      fi
      rm -f "/etc/systemd/system/$SERVICE_NAME.service"
      have systemctl && systemctl daemon-reload 2>/dev/null || true
      ;;
    linux-user)
      if have systemctl; then
        systemctl --user disable --now "$SERVICE_NAME" 2>/dev/null || true
      fi
      rm -f "${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/$SERVICE_NAME.service"
      ;;
    macos-*)
      have launchctl && launchctl bootout "gui/$(id -u)/$LAUNCHD_LABEL" 2>/dev/null || true
      rm -f "$HOME/Library/LaunchAgents/$LAUNCHD_LABEL.plist"
      ;;
  esac
  rm -f "$BIN_DIR/$BIN"
  say "Removed $BIN_DIR/$BIN and the background service"
  if [ "$PURGE" = 1 ]; then
    rm -rf "$CONF_DIR" "$DATA_DIR"
    if [ "$SCOPE" = "system" ] && service_user_exists; then
      userdel "$SERVICE_USER" 2>/dev/null || true
    fi
    say "Deleted $CONF_DIR and $DATA_DIR"
  else
    say "Kept config ($CONF_DIR) and data ($DATA_DIR); add --purge to delete them"
  fi
}

main() {
  detect_platform
  set_paths
  if [ "$UNINSTALL" = 1 ]; then
    do_uninstall
    return 0
  fi

  TMP=$(mktemp -d 2>/dev/null || mktemp -d -t hkgeotiles)
  if [ "$FROM_SOURCE" = 1 ]; then
    build_from_source
  else
    fetch_release
  fi

  SCOPE_PREFIX=""
  [ "$SCOPE" = "system" ] && SCOPE_PREFIX="runuser -u $SERVICE_USER -- "
  ensure_service_user
  install_binary
  write_config
  maybe_set_password
  if [ "$WITH_SERVICE" = 1 ]; then
    install_service
  else
    restart_existing_service
  fi

  say ""
  say "HK GeoTiles is installed."
  say "  config: $CONFIG"
  say "  data:   $DATA_DIR"
  [ -n "$PASSWORD_HINT" ] && say "  $PASSWORD_HINT"
  if [ "$WITH_SERVICE" != 1 ]; then
    say "  run:    $BIN_DIR/$BIN --config \"$CONFIG\" serve"
  fi
  if [ "$CONFIG_NEW" = 1 ]; then
    say "  admin:  http://$HOST:$PORT/admin/"
  else
    say "  admin:  /admin/ on the host and port set in the config"
  fi
  case ":$PATH:" in
    *":$BIN_DIR:"*) ;;
    *) say "  note:   add $BIN_DIR to your PATH to run $BIN directly" ;;
  esac
}

main
