#!/usr/bin/env bash
#
# Starts a freshly built Ferrobase server in a unique temporary data directory
# on a free loopback port, creates the superuser the suite logs in with, runs
# the Playwright suite against it, and tears everything down again.
#
# Usage:
#   ./run-local.sh                 # build, start server, run all tests
#   ./run-local.sh admin-records   # pass a file/filter through to `playwright test`
#   KEEP=1 ./run-local.sh          # keep the temp data dir and server log
#
# Environment:
#   FERROBASE_BIN              Existing ferrobase binary (default: target/debug/ferrobase)
#   CHROMIUM_PATH              Chrome/Chrome-for-Testing binary (auto-detected on macOS)
#   FERROBASE_SUPERUSER_EMAIL  Superuser identity (default: ui@example.com)
#   FERROBASE_SUPERUSER_PASSWORD
#   KEEP                       1 keeps the temp dir after the run
#
# The script never starts another npm install and never downloads a browser;
# run `npm install` once in this directory first.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
bin="${FERROBASE_BIN:-$repo/target/debug/ferrobase}"
keep="${KEEP:-0}"

superuser_email="${FERROBASE_SUPERUSER_EMAIL:-ui@example.com}"
superuser_password="${FERROBASE_SUPERUSER_PASSWORD:-ui-pass-123}"

if [[ ! -d "$here/node_modules/@playwright/test" ]]; then
  echo "error: tests/playwright dependencies are missing; run 'npm install' in $here" >&2
  exit 1
fi

if [[ -z "${FERROBASE_BIN:-}" ]]; then
  # Always rebuild so the suite never runs against a stale test binary.
  echo "building ferrobase-cli"
  (cd "$repo" && cargo build -p ferrobase-cli)
fi
if [[ ! -x "$bin" ]]; then
  echo "error: ferrobase binary not found or not executable: $bin" >&2
  exit 1
fi

tmp_root="${TMPDIR:-/tmp}"
tmp_root="${tmp_root%/}"
data_dir="$(mktemp -d "$tmp_root/ferrobase-pw2.XXXXXX")"
server_log="$data_dir/server.log"
port="$(python3 - <<'PY'
import socket
sock = socket.socket()
sock.bind(("127.0.0.1", 0))
print(sock.getsockname()[1])
sock.close()
PY
)"

server_pid=""
cleanup() {
  status=$?
  trap - EXIT INT TERM
  if [[ -n "$server_pid" ]] && kill -0 "$server_pid" 2>/dev/null; then
    kill "$server_pid" 2>/dev/null || true
    wait "$server_pid" 2>/dev/null || true
  fi
  if [[ "$keep" == "1" ]]; then
    echo "kept data dir: $data_dir" >&2
  else
    rm -rf "$data_dir"
  fi
  exit "$status"
}
trap cleanup EXIT INT TERM

"$bin" superuser --dir "$data_dir" upsert "$superuser_email" "$superuser_password" >/dev/null
"$bin" serve --http "127.0.0.1:$port" --dir "$data_dir" >"$server_log" 2>&1 &
server_pid=$!

healthy=0
for ((attempt = 0; attempt < 150; attempt++)); do
  if curl -fsS "http://127.0.0.1:$port/api/health" >/dev/null 2>&1; then
    healthy=1
    break
  fi
  if ! kill -0 "$server_pid" 2>/dev/null; then
    break
  fi
  sleep 0.1
done
if [[ "$healthy" != "1" ]]; then
  echo "error: ferrobase did not become healthy; server log:" >&2
  cat "$server_log" >&2 || true
  exit 1
fi

if [[ -z "${CHROMIUM_PATH:-}" ]]; then
  # Reuse a cached Playwright Chromium when the installed @playwright/test
  # revision does not exactly match it (CHROMIUM_PATH passes executablePath).
  candidate="$(find "$HOME/Library/Caches/ms-playwright" \
    -maxdepth 6 -type f -path '*chrome-mac*' -name 'Google Chrome for Testing' \
    2>/dev/null | head -1 || true)"
  if [[ -n "$candidate" ]]; then
    export CHROMIUM_PATH="$candidate"
  fi
fi

echo "ferrobase: http://127.0.0.1:$port (data dir: $data_dir)"
cd "$here"
FERROBASE_URL="http://127.0.0.1:$port" \
FERROBASE_SUPERUSER_EMAIL="$superuser_email" \
FERROBASE_SUPERUSER_PASSWORD="$superuser_password" \
npx playwright test "$@"