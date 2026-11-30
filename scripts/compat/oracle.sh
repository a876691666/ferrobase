#!/usr/bin/env bash
#
# Differential compatibility harness for Ferrobase.
#
# Builds (if needed) the Go PocketBase oracle and the Rust CLI, starts both on
# isolated temporary data directories, waits for /api/health, runs the
# differential cases in tests/compat/cases and cleans up afterwards.
#
# Usage:
#   ./scripts/compat/oracle.sh                         # normal parity run
#   ./scripts/compat/oracle.sh --verbose               # unified body diffs
#   CAPTURE_GOLDEN=1 ./scripts/compat/oracle.sh        # refresh golden files
#   KEEP=1 ./scripts/compat/oracle.sh                  # keep temp dirs + logs
#
# Environment:
#   PB_ROOT        PocketBase checkout (default: ../pocketbase)
#   GO_BIN         Go oracle binary (default: target/oracle/pocketbase-go)
#   RUST_BIN       Ferrobase binary (default: target/debug/ferrobase)
#   GO_PORT        Go oracle port (default: 18090)
#   RUST_PORT      Ferrobase port (default: 18091)
#   HEALTH_TIMEOUT seconds to wait per server (default: 30)
#   KEEP=1         keep the temp data dirs/logs instead of deleting them
#   STRICT_PORTS=1 fail instead of shifting to a free port when one is busy
#   SKIP_BUILD=1   reuse existing binaries without running cargo/go build
#   CAPTURE_GOLDEN=1 capture the Go responses into tests/compat/golden first
#   RUST_DEV=1     start the Rust server with --dev
#   ORACLE_LABEL   label stored in golden files
#   COMPAT_SU_EMAIL / COMPAT_SU_PASSWORD
#                  superuser seeded into both fresh data dirs and exposed to the
#                  fixtures as ${su_email}/${su_password}
#                  (defaults: compat@example.com / compat-pass-123)
#
# The script owns only the processes it starts; an already-running server on a
# configured port is never killed, it is bypassed by choosing the next free
# port (unless STRICT_PORTS=1).

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

PB_ROOT="${PB_ROOT:-$ROOT/../pocketbase}"
GO_BIN="${GO_BIN:-$ROOT/target/oracle/pocketbase-go}"
RUST_BIN="${RUST_BIN:-$ROOT/target/debug/ferrobase}"
GO_PORT="${GO_PORT:-18090}"
RUST_PORT="${RUST_PORT:-18091}"
HEALTH_TIMEOUT="${HEALTH_TIMEOUT:-30}"
KEEP="${KEEP:-0}"
STRICT_PORTS="${STRICT_PORTS:-0}"
SKIP_BUILD="${SKIP_BUILD:-0}"
CAPTURE_GOLDEN="${CAPTURE_GOLDEN:-0}"
RUST_DEV="${RUST_DEV:-0}"
ORACLE_LABEL="${ORACLE_LABEL:-}"
COMPAT_SU_EMAIL="${COMPAT_SU_EMAIL:-compat@example.com}"
COMPAT_SU_PASSWORD="${COMPAT_SU_PASSWORD:-compat-pass-123}"

# Relative overrides are resolved against the project root.
if [[ "$GO_BIN" != /* ]]; then
    GO_BIN="$ROOT/$GO_BIN"
fi
if [[ "$RUST_BIN" != /* ]]; then
    RUST_BIN="$ROOT/$RUST_BIN"
fi
if [[ -d "$PB_ROOT" ]]; then
    PB_ROOT="$(cd "$PB_ROOT" && pwd)"
fi

GO_PID=""
RUST_PID=""
TMP_DIR=""
GO_DATA=""
RUST_DATA=""
GO_LOG=""
RUST_LOG=""

log() {
    printf '==> %s\n' "$*"
}

warn() {
    printf 'warning: %s\n' "$*" >&2
}

die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

require_cmd() {
    command -v "$1" >/dev/null 2>&1 || die "required command not found: $1"
}

print_log_tail() {
    local label="$1"
    local log_file="$2"
    if [[ -s "$log_file" ]]; then
        printf -- '--- %s log (last 40 lines): %s ---\n' "$label" "$log_file" >&2
        tail -n 40 "$log_file" >&2 || true
    else
        printf -- '--- %s log is empty: %s ---\n' "$label" "$log_file" >&2
    fi
}

# Returns 0 when something is listening on (or holding) 127.0.0.1:$1.
port_is_busy() {
    python3 - "$1" <<'PY'
import socket
import sys

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
try:
    sock.bind(("127.0.0.1", int(sys.argv[1])))
except OSError:
    sys.exit(0)  # busy
finally:
    sock.close()
sys.exit(1)  # free
PY
}

# Resolves a free port into RESOLVED_PORT. Existing servers are never killed.
resolve_port() {
    local requested="$1"
    local label="$2"
    local env_name="$3"
    local avoid="${4:-}"
    local port="$requested"
    local attempts=0

    if [[ -n "$avoid" && "$port" -eq "$avoid" ]]; then
        port=$((port + 1))
    fi

    while (( attempts < 50 )); do
        attempts=$((attempts + 1))
        if [[ -n "$avoid" && "$port" -eq "$avoid" ]]; then
            port=$((port + 1))
            continue
        fi
        if ! port_is_busy "$port"; then
            if [[ "$port" -ne "$requested" ]]; then
                warn "$label port $requested is busy; using $port instead (set $env_name=N, or STRICT_PORTS=1 to fail)"
            fi
            RESOLVED_PORT="$port"
            return 0
        fi
        if [[ "$STRICT_PORTS" == "1" ]]; then
            die "$label port $port is already in use; stop that process or set $env_name (running with STRICT_PORTS=1)"
        fi
        port=$((port + 1))
    done

    die "could not find a free port for $label (tried $requested..$((requested + 50)))"
}

cleanup() {
    local status=$?
    trap - EXIT INT TERM
    set +e

    local pid
    for pid in "$RUST_PID" "$GO_PID"; do
        [[ -n "$pid" ]] || continue
        if kill -0 "$pid" 2>/dev/null; then
            kill "$pid" 2>/dev/null
            local waited=0
            while kill -0 "$pid" 2>/dev/null && (( waited < 50 )); do
                sleep 0.1
                waited=$((waited + 1))
            done
            if kill -0 "$pid" 2>/dev/null; then
                kill -9 "$pid" 2>/dev/null
            fi
        fi
        wait "$pid" 2>/dev/null
    done

    if [[ -n "$TMP_DIR" ]]; then
        if [[ "$KEEP" == "1" ]]; then
            printf '==> KEEP=1: temp dir kept at %s\n' "$TMP_DIR"
            [[ -f "$GO_LOG" ]] && printf '    Go log:   %s\n' "$GO_LOG"
            [[ -f "$RUST_LOG" ]] && printf '    Rust log: %s\n' "$RUST_LOG"
        else
            rm -rf "$TMP_DIR"
        fi
    fi

    exit "$status"
}

wait_for_health() {
    local label="$1"
    local url="$2"
    local pid="$3"
    local log_file="$4"
    local deadline=$((SECONDS + HEALTH_TIMEOUT))

    while (( SECONDS < deadline )); do
        if ! kill -0 "$pid" 2>/dev/null; then
            warn "$label exited before becoming healthy"
            print_log_tail "$label" "$log_file"
            return 1
        fi
        if curl -fsS --max-time 1 -o /dev/null "$url" 2>/dev/null; then
            log "$label is healthy at $url"
            return 0
        fi
        sleep 0.2
    done

    warn "$label did not become healthy within ${HEALTH_TIMEOUT}s ($url)"
    print_log_tail "$label" "$log_file"
    return 1
}

build_go_oracle() {
    if [[ -x "$GO_BIN" ]]; then
        log "Using Go oracle: $GO_BIN"
        return 0
    fi

    [[ -d "$PB_ROOT/examples/base" ]] || die \
        "Go oracle not found at $GO_BIN and $PB_ROOT/examples/base does not exist; set PB_ROOT and/or GO_BIN"

    require_cmd go
    log "Building Go oracle from $PB_ROOT/examples/base"
    mkdir -p "$(dirname "$GO_BIN")"
    if ! (cd "$PB_ROOT/examples/base" && go build -o "$GO_BIN" .); then
        die "failed to build the Go oracle; set GO_BIN=/tmp/pb-oracle to reuse an existing binary"
    fi
    [[ -x "$GO_BIN" ]] || die "go build did not produce an executable at $GO_BIN"
}

build_rust_bin() {
    if [[ "$SKIP_BUILD" != "1" ]]; then
        require_cmd cargo
        log "Building ferrobase-cli (cargo build -p ferrobase-cli)"
        if ! (cd "$ROOT" && cargo build -p ferrobase-cli); then
            die "cargo build -p ferrobase-cli failed"
        fi
    fi
    [[ -x "$RUST_BIN" ]] || die \
        "Rust binary not found at $RUST_BIN; run cargo build -p ferrobase-cli or set RUST_BIN"
}

seed_superusers() {
    [[ -n "$COMPAT_SU_EMAIL" ]] || die "COMPAT_SU_EMAIL must not be empty"
    [[ -n "$COMPAT_SU_PASSWORD" ]] || die "COMPAT_SU_PASSWORD must not be empty"

    log "Seeding superuser $COMPAT_SU_EMAIL into the Go data dir"
    if ! "$GO_BIN" superuser upsert "$COMPAT_SU_EMAIL" "$COMPAT_SU_PASSWORD" --dir "$GO_DATA"; then
        die "failed to seed the Go oracle superuser"
    fi

    log "Seeding superuser $COMPAT_SU_EMAIL into the Rust data dir"
    if ! "$RUST_BIN" superuser --dir "$RUST_DATA" upsert "$COMPAT_SU_EMAIL" "$COMPAT_SU_PASSWORD"; then
        die "failed to seed the Ferrobase superuser"
    fi
}

oracle_label() {
    local describe=""
    local version=""

    if command -v git >/dev/null 2>&1 \
        && git -C "$PB_ROOT" describe --tags --always >/dev/null 2>&1; then
        describe="$(git -C "$PB_ROOT" describe --tags --always)"
    fi
    if [[ -x "$GO_BIN" ]]; then
        version="$("$GO_BIN" --version 2>/dev/null | head -n 1 || true)"
    fi

    if [[ -n "$describe" ]]; then
        printf 'PocketBase %s' "$describe"
    elif [[ -n "$version" ]]; then
        printf '%s' "$version"
    else
        printf 'PocketBase Go oracle'
    fi
}

require_cmd python3
require_cmd curl
[[ -f "$ROOT/tests/compat/diff_api.py" ]] || die "missing $ROOT/tests/compat/diff_api.py"

for number_var in GO_PORT RUST_PORT HEALTH_TIMEOUT; do
    if [[ ! "${!number_var}" =~ ^[0-9]+$ ]]; then
        die "$number_var must be a non-negative integer (got ${!number_var})"
    fi
done

# Resolve ports before starting anything, so a port conflict cannot leave a
# half-started harness behind.
resolve_port "$GO_PORT" "Go" "GO_PORT"
GO_PORT="$RESOLVED_PORT"
resolve_port "$RUST_PORT" "Rust" "RUST_PORT" "$GO_PORT"
RUST_PORT="$RESOLVED_PORT"

build_go_oracle
build_rust_bin

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/ferrobase-compat.XXXXXX")"
mkdir -p "$TMP_DIR/go/data" "$TMP_DIR/go/cwd" \
    "$TMP_DIR/rust/data" "$TMP_DIR/rust/cwd"

GO_DATA="$TMP_DIR/go/data"
RUST_DATA="$TMP_DIR/rust/data"
GO_LOG="$TMP_DIR/go/server.log"
RUST_LOG="$TMP_DIR/rust/server.log"

trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

log "Go data dir:   $GO_DATA"
log "Rust data dir: $RUST_DATA"

seed_superusers

log "Starting Go oracle on http://127.0.0.1:$GO_PORT"
(
    cd "$TMP_DIR/go/cwd"
    exec "$GO_BIN" serve --http="127.0.0.1:$GO_PORT" --dir="$GO_DATA"
) >"$GO_LOG" 2>&1 &
GO_PID=$!
disown "$GO_PID" 2>/dev/null || true

wait_for_health "Go oracle" "http://127.0.0.1:$GO_PORT/api/health" "$GO_PID" "$GO_LOG"

rust_args=(serve --http "127.0.0.1:$RUST_PORT" --dir "$RUST_DATA")
if [[ "$RUST_DEV" == "1" ]]; then
    rust_args+=(--dev)
fi

log "Starting Ferrobase on http://127.0.0.1:$RUST_PORT"
(
    cd "$TMP_DIR/rust/cwd"
    exec "$RUST_BIN" "${rust_args[@]}"
) >"$RUST_LOG" 2>&1 &
RUST_PID=$!
disown "$RUST_PID" 2>/dev/null || true

wait_for_health "Ferrobase" "http://127.0.0.1:$RUST_PORT/api/health" "$RUST_PID" "$RUST_LOG"

GO_URL="http://127.0.0.1:$GO_PORT"
RUST_URL="http://127.0.0.1:$RUST_PORT"
LABEL="${ORACLE_LABEL:-$(oracle_label)}"

if [[ "$CAPTURE_GOLDEN" == "1" ]]; then
    # Single process: capture the oracle responses, then compare Ferrobase
    # against those captured responses. Capturing and replaying in two
    # processes would execute the stateful fixtures twice, and fixture setups
    # such as "create this fixed user" are intentionally not idempotent.
    log "Capturing Go goldens and comparing Ferrobase against them"
    set +e
    python3 "$ROOT/tests/compat/diff_api.py" \
        --go "$GO_URL" \
        --rust "$RUST_URL" \
        --capture-golden "$ROOT/tests/compat/golden" \
        --oracle-label "$LABEL" \
        --superuser-email "$COMPAT_SU_EMAIL" \
        --superuser-password "$COMPAT_SU_PASSWORD" \
        "$@"
    status=$?
    set -e
else
    log "Running differential cases (oracle=$GO_URL, ferrobase=$RUST_URL)"
    set +e
    python3 "$ROOT/tests/compat/diff_api.py" \
        --go "$GO_URL" \
        --rust "$RUST_URL" \
        --superuser-email "$COMPAT_SU_EMAIL" \
        --superuser-password "$COMPAT_SU_PASSWORD" \
        "$@"
    status=$?
    set -e
fi

if (( status != 0 )); then
    print_log_tail "Go oracle" "$GO_LOG"
    print_log_tail "Ferrobase" "$RUST_LOG"
fi

exit "$status"