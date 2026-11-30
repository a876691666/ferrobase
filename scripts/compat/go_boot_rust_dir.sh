#!/usr/bin/env bash
#
# Manual compatibility check: can PocketBase (Go) boot and serve a data
# directory created and modified by Ferrobase?
#
# This is the reverse direction that `scripts/compat/oracle.sh` does not cover
# (that harness always starts each server on its own fresh data dir). It catches
# the `_migrations` regression where Go replayed `1640988000_init.go` and died
# with "table '_params' already exists".
#
# Flow:
#   1. Ferrobase creates a fresh pb_data and a superuser.
#   2. Ferrobase serves it; the script creates a collection + record and
#      changes a setting through the real HTTP API.
#   3. Ferrobase stops.
#   4. `_migrations` must contain exactly the eight PocketBase v0.42.3 built-ins
#      (captured in tests/fixtures/pocketbase_v0_42_3_migrations.txt).
#   5. Go PocketBase serves the same directory: health, superuser auth, the
#      record and the changed setting must all come back, and Go must not
#      change the migration history.
#
# Usage:
#   ./scripts/compat/go_boot_rust_dir.sh
#   KEEP=1 ./scripts/compat/go_boot_rust_dir.sh        # keep dirs + logs
#   SKIP_BUILD=1 GO_BIN=/path/to/pocketbase-go ./scripts/compat/go_boot_rust_dir.sh
#
# Environment:
#   FERROBASE_BIN   Rust binary (default: target/debug/ferrobase)
#   GO_BIN          Go PocketBase oracle (default: target/oracle/pocketbase-go)
#   SKIP_BUILD=1    reuse existing binaries instead of `cargo build`
#   KEEP=1          keep the temp data dirs and server logs
#   TIMEOUT         seconds to wait for each server health check (default 30)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

FERROBASE_BIN="${FERROBASE_BIN:-$ROOT/target/debug/ferrobase}"
GO_BIN="${GO_BIN:-$ROOT/target/oracle/pocketbase-go}"
SKIP_BUILD="${SKIP_BUILD:-0}"
KEEP="${KEEP:-0}"
TIMEOUT="${TIMEOUT:-30}"
SUPERUSER_EMAIL="${SUPERUSER_EMAIL:-go-oracle@example.com}"
SUPERUSER_PASSWORD="${SUPERUSER_PASSWORD:-oracle-pass-123}"
FIXTURE="${MIGRATIONS_FIXTURE:-$ROOT/tests/fixtures/pocketbase_v0_42_3_migrations.txt}"

RUST_PID=""
GO_PID=""
TMP_DIR=""
PORT=""
RUST_URL=""
GO_URL=""

log() { printf '==> %s\n' "$*"; }
warn() { printf 'warning: %s\n' "$*" >&2; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

[[ -f "$FIXTURE" ]] || die "missing migration fixture: $FIXTURE"
command -v python3 >/dev/null 2>&1 || die "python3 is required"
command -v curl >/dev/null 2>&1 || die "curl is required"

free_port() {
    python3 - <<'PY'
import socket
sock = socket.socket()
sock.bind(("127.0.0.1", 0))
print(sock.getsockname()[1])
sock.close()
PY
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
            kill -0 "$pid" 2>/dev/null && kill -9 "$pid" 2>/dev/null
        fi
        wait "$pid" 2>/dev/null
    done
    if [[ -n "$TMP_DIR" ]]; then
        if [[ "$KEEP" == "1" ]]; then
            printf '==> KEEP=1: kept %s\n' "$TMP_DIR"
            [[ -f "$TMP_DIR/rust.log" ]] && printf '    Rust log: %s\n' "$TMP_DIR/rust.log"
            [[ -f "$TMP_DIR/go.log" ]] && printf '    Go log:   %s\n' "$TMP_DIR/go.log"
        else
            rm -rf "$TMP_DIR"
        fi
    fi
    exit "$status"
}

wait_for_health() {
    local label="$1" url="$2" pid="$3" log_file="$4"
    local deadline=$((SECONDS + TIMEOUT))
    while (( SECONDS < deadline )); do
        if ! kill -0 "$pid" 2>/dev/null; then
            printf -- '--- %s log (last 40 lines): %s ---\n' "$label" "$log_file" >&2
            tail -n 40 "$log_file" >&2 || true
            die "$label exited before becoming healthy"
        fi
        if curl -fsS --max-time 1 -o /dev/null "$url/api/health" 2>/dev/null; then
            log "$label is healthy at $url"
            return 0
        fi
        sleep 0.2
    done
    printf -- '--- %s log (last 40 lines): %s ---\n' "$label" "$log_file" >&2
    tail -n 40 "$log_file" >&2 || true
    die "$label did not become healthy within ${TIMEOUT}s"
}

# Runs the embedded HTTP probe in "seed" or "verify" mode.
run_probe() {
    local mode="$1" url="$2"
    python3 - "$mode" "$url" "$SUPERUSER_EMAIL" "$SUPERUSER_PASSWORD" <<'PY'
import json
import sys
import urllib.error
import urllib.request

mode, base, email, password = sys.argv[1:5]
COLLECTION = "oracle_probe"
TITLE = "hello-from-ferrobase"
APP_NAME = "ferrobase-oracle-probe"
BACKUP = "oracle_probe.zip"


def request(method, path, body=None, token=None):
    data = None if body is None else json.dumps(body).encode()
    req = urllib.request.Request(base + path, data=data, method=method)
    if data is not None:
        req.add_header("Content-Type", "application/json")
    if token:
        req.add_header("Authorization", "Bearer " + token)
    try:
        with urllib.request.urlopen(req) as resp:
            payload = resp.read()
            return resp.status, json.loads(payload) if payload else {}
    except urllib.error.HTTPError as err:
        payload = err.read()
        try:
            parsed = json.loads(payload) if payload else {}
        except json.JSONDecodeError:
            parsed = {"raw": payload.decode(errors="replace")}
        return err.code, parsed


def login():
    status, body = request(
        "POST",
        "/api/collections/_superusers/auth-with-password",
        {"identity": email, "password": password},
    )
    assert status == 200, f"superuser auth failed: {status} {body}"
    return body["token"]


def seed():
    token = login()
    # Cleanup makes reruns safe against a kept data dir.
    request("DELETE", f"/api/collections/{COLLECTION}", token=token)
    status, body = request(
        "POST",
        "/api/collections",
        {
            "name": COLLECTION,
            "type": "base",
            "fields": [{"name": "title", "type": "text"}],
        },
        token,
    )
    assert status == 200, f"create collection failed: {status} {body}"
    status, body = request(
        "POST", f"/api/collections/{COLLECTION}/records", {"title": TITLE}, token
    )
    assert status == 200, f"create record failed: {status} {body}"
    status, body = request("PATCH", "/api/settings", {"meta": {"appName": APP_NAME}}, token)
    assert status == 200, f"update settings failed: {status} {body}"
    # A backup created after the fix must carry the Go-compatible history too.
    status, body = request("POST", "/api/backups", {"name": BACKUP}, token)
    assert status in (200, 204), f"create backup failed: {status} {body}"
    print(f"seeded {COLLECTION} + record + appName={APP_NAME} + backup {BACKUP}")


def restore():
    token = login()
    status, body = request("POST", f"/api/backups/{BACKUP}/restore", {}, token)
    assert status in (200, 204), f"restore failed: {status} {body}"
    print(f"restore of {BACKUP} returned {status}")


def verify():
    token = login()
    status, body = request(
        "GET", f"/api/collections/{COLLECTION}/records?perPage=1", token=token
    )
    assert status == 200, f"list records failed: {status} {body}"
    items = body.get("items") or []
    assert items, f"record missing after Go boot: {body}"
    assert items[0].get("title") == TITLE, f"unexpected record: {items[0]}"
    status, body = request("GET", "/api/settings", token=token)
    assert status == 200, f"read settings failed: {status} {body}"
    assert body.get("meta", {}).get("appName") == APP_NAME, f"setting was not persisted: {body}"
    print("verified record + settings through Go")


if mode == "seed":
    seed()
elif mode == "restore":
    restore()
elif mode == "verify":
    verify()
else:
    raise SystemExit(f"unknown probe mode: {mode}")
PY
}

check_migration_rows() {
    local db="$1" phase="$2"
    python3 - "$db" "$FIXTURE" "$phase" <<'PY'
import sqlite3
import sys

db_path, fixture, phase = sys.argv[1:4]
expected = [
    line.split("|", 1)[0]
    for line in open(fixture, encoding="utf-8")
    if line.strip()
]
con = sqlite3.connect(db_path)
rows = list(con.execute("SELECT file, applied FROM _migrations ORDER BY applied, file"))
con.close()
files = [row[0] for row in rows]
assert files == expected, (
    f"{phase}: `_migrations` mismatch\n expected={expected}\n      got={files}"
)
assert all(
    applied >= 1_000_000_000_000_000 for _, applied in rows
), f"{phase}: applied timestamps are not Unix microseconds: {rows}"
assert all(
    rows[i - 1][1] < rows[i][1] for i in range(1, len(rows))
), f"{phase}: migration rows are not in Go apply order: {rows}"
print(f"{phase}: {len(rows)} Go-compatible `_migrations` rows")
PY
}

# --- preflight ---------------------------------------------------------------
if [[ "$SKIP_BUILD" != "1" ]]; then
    command -v cargo >/dev/null 2>&1 || die "cargo is required (or set SKIP_BUILD=1)"
    log "Building ferrobase-cli"
    (cd "$ROOT" && cargo build -p ferrobase-cli)
fi
[[ -x "$FERROBASE_BIN" ]] || die "Ferrobase binary not found: $FERROBASE_BIN"
[[ -x "$GO_BIN" ]] || die "Go PocketBase binary not found: $GO_BIN (set GO_BIN)"

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/ferrobase-go-boot.XXXXXX")"
DATA="$TMP_DIR/pb_data"
RUST_CWD="$TMP_DIR/rust-cwd"
GO_CWD="$TMP_DIR/go-cwd"
mkdir -p "$RUST_CWD" "$GO_CWD"

trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

PORT="$(free_port)"
RUST_URL="http://127.0.0.1:$PORT"

log "Creating fresh data dir with Ferrobase: $DATA"
"$FERROBASE_BIN" superuser create "$SUPERUSER_EMAIL" "$SUPERUSER_PASSWORD" --dir "$DATA"

log "Starting Ferrobase on $RUST_URL"
(
    cd "$RUST_CWD"
    exec "$FERROBASE_BIN" serve --http "127.0.0.1:$PORT" --dir "$DATA"
) >"$TMP_DIR/rust.log" 2>&1 &
RUST_PID=$!

wait_for_health "Ferrobase" "$RUST_URL" "$RUST_PID" "$TMP_DIR/rust.log"
run_probe seed "$RUST_URL"

log "Stopping Ferrobase"
kill "$RUST_PID"
wait "$RUST_PID" 2>/dev/null || true
RUST_PID=""

check_migration_rows "$DATA/data.db" "before Go"

PORT="$(free_port)"
GO_URL="http://127.0.0.1:$PORT"

log "Starting Go PocketBase on the Ferrobase-created dir ($GO_URL)"
(
    cd "$GO_CWD"
    exec "$GO_BIN" serve --http "127.0.0.1:$PORT" --dir "$DATA"
) >"$TMP_DIR/go.log" 2>&1 &
GO_PID=$!

wait_for_health "Go PocketBase" "$GO_URL" "$GO_PID" "$TMP_DIR/go.log"
run_probe verify "$GO_URL"
check_migration_rows "$DATA/data.db" "after Go"

# B1b consequence: a Ferrobase backup restored into Go must survive the
# in-process restart instead of dying while replaying init.
BACKUP_ZIP="$DATA/backups/oracle_probe.zip"
[[ -f "$BACKUP_ZIP" ]] || die "Ferrobase backup was not created: $BACKUP_ZIP"

kill "$GO_PID"
wait "$GO_PID" 2>/dev/null || true
GO_PID=""

RESTORE_DATA="$TMP_DIR/go-restore-data"
mkdir -p "$RESTORE_DATA/backups"
cp "$BACKUP_ZIP" "$RESTORE_DATA/backups/oracle_probe.zip"
# The restore endpoint requires a superuser on the target instance. Disposable
# credentials are fine: the restore replaces this database.
"$GO_BIN" superuser create "$SUPERUSER_EMAIL" "$SUPERUSER_PASSWORD" --dir "$RESTORE_DATA" >/dev/null

PORT="$(free_port)"
GO_URL="http://127.0.0.1:$PORT"

log "Starting Go PocketBase on a fresh dir and restoring the Ferrobase backup"
(
    cd "$GO_CWD"
    exec "$GO_BIN" serve --http "127.0.0.1:$PORT" --dir "$RESTORE_DATA"
) >"$TMP_DIR/go-restore.log" 2>&1 &
GO_PID=$!

wait_for_health "Go PocketBase (restore target)" "$GO_URL" "$GO_PID" "$TMP_DIR/go-restore.log"
run_probe restore "$GO_URL"

# The restore restarts the app in-process after ~1s; poll until it is serving
# the restored data again. A process exit is the pre-fix failure mode and is
# reported by wait_for_health.
sleep 2
wait_for_health "Go PocketBase (restored)" "$GO_URL" "$GO_PID" "$TMP_DIR/go-restore.log"
run_probe verify "$GO_URL"
check_migration_rows "$RESTORE_DATA/data.db" "after Go restore"

log "PASS: Go PocketBase booted, served, authenticated and restored a Ferrobase data dir"