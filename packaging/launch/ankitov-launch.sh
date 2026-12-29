#!/bin/sh
# AnkiTov launcher — the "download → run" entry point (T-123 Phase 1 packaging).
#
# Starts the AnkiTov backend in production mode with:
#   * a per-user data directory (SQLite database lives there; no external DB)
#   * a generated JWT secret persisted on first run (mode 0600)
#   * HTTP on the configured port (default 5150)
#
# Usage:
#   ankitov-launch start    start in background, wait for readiness, open the
#                           browser (default; used by the macOS .app and the
#                           Linux .desktop entry)
#   ankitov-launch run      run in the foreground (Ctrl-C stops) — best from a
#                           terminal
#   ankitov-launch classroom  run in the foreground bound to the LAN so students
#                           on the same network/hotspot can join; prints the
#                           student join URL
#   ankitov-launch stop     stop a background instance
#   ankitov-launch status   report whether AnkiTov is running
#
# Environment overrides:
#   ANKITOV_DATA_DIR    data directory (default: per-OS application-data dir)
#   ANKITOV_PORT        HTTP port (default 5150)
#   ANKITOV_NO_BROWSER  set to 1 to skip opening the browser (used by smoke tests)
#
# The backend binary must sit next to this script (name: `backend`).

set -eu

APP_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
BACKEND="$APP_DIR/backend"

# Flatpak-aware self reference: inside the sandbox $0 is /app/bin/ankitov-launch,
# a path that does not exist on the host — surface the flatpak command instead.
if [ -n "${FLATPAK_ID:-}" ]; then
  SELF="flatpak run $FLATPAK_ID"
else
  SELF="$0"
fi
# Primary LAN IP. Inside the flatpak the network namespace is shared with the
# host, so this is the address students on the same network can reach.
# hostname -I is GNU-specific (missing on e.g. Solus) and iproute2 may be absent
# in the runtime — the python UDP-connect trick works everywhere python3 does.
LAN_IP=$(hostname -I 2>/dev/null | awk '{print $1}')
[ -n "$LAN_IP" ] || LAN_IP=$(python3 -c "import socket; s=socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.connect(('8.8.8.8', 80)); print(s.getsockname()[0])" 2>/dev/null)
[ -n "$LAN_IP" ] || LAN_IP=$(ip -4 route get 1.1.1.1 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p' | head -n1)

case "$(uname -s)" in
  Darwin) DATA_DEFAULT="$HOME/Library/Application Support/AnkiTov" ;;
  *)      DATA_DEFAULT="${XDG_DATA_HOME:-$HOME/.local/share}/ankitov" ;;
esac
DATA_DIR="${ANKITOV_DATA_DIR:-$DATA_DEFAULT}"
PORT="${ANKITOV_PORT:-5150}"
PID_FILE="$DATA_DIR/ankitov.pid"
LOG_FILE="$DATA_DIR/ankitov.log"
SECRET_FILE="$DATA_DIR/secret"
URL="http://localhost:$PORT"

die() { printf 'ankitov-launch: %s\n' "$1" >&2; exit 1; }

[ -x "$BACKEND" ] || die "backend binary not found next to the launcher ($BACKEND)"
mkdir -p "$DATA_DIR" 2>/dev/null || die "cannot create data directory $DATA_DIR"

# --- JWT secret: generate once, persist 0600, reuse on every later run --------
if [ ! -s "$SECRET_FILE" ]; then
  SECRET=$(
    if command -v openssl >/dev/null 2>&1; then
      openssl rand -hex 32
    else
      od -An -N32 -tx1 /dev/urandom | tr -d ' \n'
    fi
  ) || die "cannot generate JWT secret"
  [ -n "$SECRET" ] || die "cannot generate JWT secret"
  (umask 077 && printf '%s' "$SECRET" > "$SECRET_FILE") || die "cannot persist secret"
fi
SECRET=$(cat "$SECRET_FILE")
[ -n "$SECRET" ] || die "secret file $SECRET_FILE is empty"

# --- Seed deck packs ----------------------------------------------------------
# Seed packs (content/seed/packages/*.apkg) ship inside the artifact so the
# Solo Web Reviewer's import-seed endpoint works with zero external setup.
# The backend runs with CWD = $DATA_DIR, so its relative default cannot see
# them — export the artifact-relative path when the packs are present.
if [ -d "$APP_DIR/content/seed" ]; then
  ANKITOV_SEED_DIR="$APP_DIR/content/seed"
  export ANKITOV_SEED_DIR
fi

# --- Config bootstrap ---------------------------------------------------------
# Loco resolves its config folder relative to the process CWD (no env override
# in loco 0.11), and the launcher runs the server with CWD = $DATA_DIR so the
# SQLite URL can stay relative (spaces in the macOS data path would otherwise
# corrupt the sqlite:// URL). So: ship config/production.yaml inside the
# artifact next to this script and copy it into the data dir on first run.
# Copy-if-missing keeps user edits to the data-dir copy across upgrades.
CONFIG_SRC="$APP_DIR/config/production.yaml"
if [ -f "$CONFIG_SRC" ]; then
  mkdir -p "$DATA_DIR/config" 2>/dev/null || die "cannot create $DATA_DIR/config"
  if [ ! -f "$DATA_DIR/config/production.yaml" ]; then
    cp "$CONFIG_SRC" "$DATA_DIR/config/production.yaml" || die "cannot install config"
  fi
fi

# The database URL is relative to the data dir: we cd into it before starting,
# which sidesteps URL-encoding (macOS "Application Support") and Windows
# drive-letter quirks in sqlite:// URLs alike.
is_running() {
  [ -f "$PID_FILE" ] || return 1
  pid=$(cat "$PID_FILE" 2>/dev/null) || return 1
  [ -n "$pid" ] || return 1
  # The recorded pid is PID-namespace-relative: under flatpak every `flatpak
  # run` gets a fresh namespace where low pids (including this very launcher,
  # typically pid 2) are reused, so a bare `kill -0` false-positives across
  # sandboxes ("already running (pid 2)" with nothing listening). Only trust
  # the pid when /proc says it is really our backend in THIS namespace.
  # (macOS has no /proc — no pid namespaces either — so keep plain kill -0.)
  if [ -d /proc ]; then
    [ "$(cat "/proc/$pid/comm" 2>/dev/null)" = "backend" ] || return 1
  fi
  kill -0 "$pid" 2>/dev/null
}

# True when something already listens on $PORT. The backend binds whichever
# address ANKITOV_BIND names (default 127.0.0.1; classroom passes 0.0.0.0), so
# BOTH are probed: busy when either bind fails. With SO_REUSEADDR on both
# sides, macOS lets a specific bind succeed while a wildcard holder exists
# (and vice versa) — probing one address could false-report "free", and the
# launcher would then exec the backend straight into the raw error:
#   Error: IO(Os { code: 48, kind: AddrInUse, "Address already in use" })
port_busy() {
  command -v python3 >/dev/null 2>&1 || return 1
  python3 - "$PORT" <<'PY' 2>/dev/null
import socket, sys
port = int(sys.argv[1])

def bind_ok(host):
    s = socket.socket()
    # SO_REUSEADDR matches the backend's own bind semantics — without it,
    # TIME_WAIT leftovers from recent connections false-positive the check.
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    try:
        s.bind((host, port))
    except OSError:
        return False
    finally:
        s.close()
    return True

busy = not (bind_ok('127.0.0.1') and bind_ok('0.0.0.0'))
sys.exit(0 if busy else 1)   # 0 = busy, 1 = free
PY
}

# Prints a friendly message and returns 0 when something (any server) answers
# HTTP on $URL — the most common holder is an already-running AnkiTov.
already_serving() {
  command -v curl >/dev/null 2>&1 || return 1
  code=$(curl -s -o /dev/null -w '%{http_code}' --max-time 2 "$URL/" 2>/dev/null || true)
  [ -n "$code" ] && [ "$code" != "000" ] || return 1
  printf 'AnkiTov is already serving at %s (HTTP %s) — open it in your browser.\n' "$URL" "$code"
  printf '  To replace this instance, run `%s stop` first.\n' "$SELF"
  return 0
}

wait_ready() {  # $1 = max seconds
  i=0
  while [ "$i" -lt "$1" ]; do
    if command -v curl >/dev/null 2>&1; then
      code=$(curl -s -o /dev/null -w '%{http_code}' "$URL/" 2>/dev/null || true)
      [ "$code" = "200" ] && return 0
    elif command -v nc >/dev/null 2>&1; then
      nc -z localhost "$PORT" 2>/dev/null && return 0
    fi
    sleep 1
    i=$((i + 1))
  done
  return 1
}

open_browser() {
  [ "${ANKITOV_NO_BROWSER:-0}" = "1" ] && return 0
  case "$(uname -s)" in
    Darwin) open "$URL" >/dev/null 2>&1 || true ;;
    *) command -v xdg-open >/dev/null 2>&1 && xdg-open "$URL" >/dev/null 2>&1 || true ;;
  esac
}

cmd_start() {
  if is_running; then
    printf 'AnkiTov is already running (pid %s) at %s\n' "$(cat "$PID_FILE")" "$URL"
    open_browser
    exit 0
  fi
  cd "$DATA_DIR"
  if port_busy; then
    # A GUI launch (Terminal=false) shows nothing when we die here — and the
    # most common reason the port is held is that AnkiTov is ALREADY running
    # (icon clicked twice, or an instance from another sandbox/terminal).
    # If something answers HTTP on the URL, treat it as "already running":
    # say so and open the browser instead of failing invisibly.
    if already_serving; then
      open_browser
      exit 0
    fi
    if [ -n "${FLATPAK_ID:-}" ]; then
      die "port $PORT is held by another AnkiTov instance (another flatpak
  sandbox — its pid cannot be signalled from here). From a host terminal run:
    flatpak kill $FLATPAK_ID
  or choose another port: ANKITOV_PORT=<port> $SELF start"
    fi
    die "port $PORT is already in use by another program (another AnkiTov
  install or a different app). Stop that first, or choose another port:
    ANKITOV_PORT=<port> $SELF start"
  fi
  ANKITOV_JWT_SECRET="$SECRET" ANKITOV_PORT="$PORT" \
  DATABASE_URL="sqlite://ankitov.db?mode=rwc" \
    nohup "$BACKEND" start -e production >> "$LOG_FILE" 2>&1 &
  echo $! > "$PID_FILE"
  if wait_ready 30; then
    if [ -n "${FLATPAK_ID:-}" ]; then
      # `… stop` runs in a fresh sandbox whose pid namespace cannot signal the
      # running instance — the sandbox itself must be killed from the host.
      printf 'AnkiTov is running at %s\n  data: %s\n  log:  %s\n  stop: flatpak kill %s\n' \
        "$URL" "$DATA_DIR" "$LOG_FILE" "$FLATPAK_ID"
    else
      printf 'AnkiTov is running at %s\n  data: %s\n  log:  %s\n  stop: %s stop\n' \
        "$URL" "$DATA_DIR" "$LOG_FILE" "$SELF"
    fi
    if [ "${ANKITOV_BIND:-127.0.0.1}" != "127.0.0.1" ] && [ -n "$LAN_IP" ]; then
      printf '  students (same network): http://%s:%s/reviewer\n' "$LAN_IP" "$PORT"
    else
      printf '  classroom (students on this network): %s classroom\n' "$SELF"
    fi
    open_browser
  else
    printf 'ankitov-launch: server did not become ready within 30s — log tail:\n' >&2
    tail -n 20 "$LOG_FILE" >&2 2>/dev/null || true
    exit 1
  fi
}

cmd_run() {
  printf 'AnkiTov starting in the foreground at %s (Ctrl-C stops)\n' "$URL"
  cd "$DATA_DIR"
  if port_busy; then
    if already_serving; then
      exit 0
    fi
    die "port $PORT is already in use by another program (another AnkiTov
  install or a different app). Stop that first, or choose another port:
    ANKITOV_PORT=<port> $SELF run"
  fi
  exec env ANKITOV_JWT_SECRET="$SECRET" ANKITOV_PORT="$PORT" \
    DATABASE_URL="sqlite://ankitov.db?mode=rwc" \
    "$BACKEND" start -e production
}

cmd_classroom() {
  # Classroom mode: bind all interfaces so students on the same network
  # (school Wi-Fi without client isolation, or a hotspot run on this laptop)
  # can reach the reviewer. Prints the exact URL to share.
  if is_running; then
    printf 'AnkiTov is already running — stopping it first (switching to classroom mode)...\n'
    cmd_stop
  fi
  export ANKITOV_BIND="${ANKITOV_BIND:-0.0.0.0}"
  if port_busy; then
    if already_serving; then
      exit 0
    fi
    die "port $PORT is already in use by another program — likely a non-flatpak
  AnkiTov install (native/deb) or a different app on this machine.
  Stop that first, or run classroom on another port:
    ANKITOV_PORT=5151 $SELF classroom"
  fi
  printf 'AnkiTov CLASSROOM mode\n'
  if [ -n "$LAN_IP" ]; then
    printf '  students on this network join at:  http://%s:%s/reviewer\n' "$LAN_IP" "$PORT"
  else
    printf '  students join at:  http://<this-laptop-ip>:%s/reviewer\n' "$PORT"
  fi
  printf '  teacher (this laptop):             %s\n' "$URL"
  printf '  Ctrl-C stops. If students cannot connect: run a hotspot on this\n'
  printf '  laptop (then the IP above is stable), and allow port %s in the\n' "$PORT"
  printf '  firewall.\n'
  cd "$DATA_DIR"
  # Record our pid (exec keeps it) so `stop` can manage a classroom instance.
  printf '%s\n' "$$" > "$PID_FILE" 2>/dev/null || true
  exec env ANKITOV_JWT_SECRET="$SECRET" ANKITOV_PORT="$PORT" ANKITOV_BIND="$ANKITOV_BIND" \
    DATABASE_URL="sqlite://ankitov.db?mode=rwc" \
    "$BACKEND" start -e production
}

cmd_stop() {
  if ! is_running; then
    rm -f "$PID_FILE"
    if [ -n "${FLATPAK_ID:-}" ] && port_busy; then
      die "An AnkiTov instance is running in another flatpak sandbox — its pid
  cannot be signalled from here. From a host terminal run:
    flatpak kill $FLATPAK_ID"
    fi
    printf 'AnkiTov is not running\n'
    exit 0
  fi
  pid=$(cat "$PID_FILE")
  kill "$pid" 2>/dev/null || true
  i=0
  while [ "$i" -lt 10 ] && kill -0 "$pid" 2>/dev/null; do
    sleep 1
    i=$((i + 1))
  done
  if kill -0 "$pid" 2>/dev/null; then
    kill -9 "$pid" 2>/dev/null || true
  fi
  rm -f "$PID_FILE"
  printf 'AnkiTov stopped\n'
}

cmd_status() {
  if is_running; then
    printf 'AnkiTov is running (pid %s) at %s\n' "$(cat "$PID_FILE")" "$URL"
  elif [ -n "${FLATPAK_ID:-}" ] && port_busy; then
    printf 'AnkiTov is running in another flatpak sandbox at %s\n  stop: flatpak kill %s\n' \
      "$URL" "$FLATPAK_ID"
  else
    printf 'AnkiTov is not running\n'
    exit 1
  fi
}

case "${1:-start}" in
  start)     cmd_start ;;
  run)       cmd_run ;;
  classroom) cmd_classroom ;;
  stop)      cmd_stop ;;
  status)    cmd_status ;;
  *) die "unknown command '$1' (use: start | run | classroom | stop | status)" ;;
esac
