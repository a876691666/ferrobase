# Soak harness

Reusable, resumable endurance harness for a running Ferrobase server.
Node.js 22 ESM, built-in modules only (no `npm install`), designed for a
5-minute smoke run and for the 72-hour soak in `docs/todo.md` P0.4.

- `soak.mjs` — workload, metrics, realtime verification, backup/restore checks,
  JSON + Markdown report, `SIGINT` handling and `--resume`.
- `rss-probe.mjs` — idle-backup RSS probe: N manual backups, optional
  concurrent readers, per-snapshot RSS, and a hard warm-up assertion.
- `run-72h.mjs` — launches a dedicated server on `127.0.0.1:18100` and the
  harness with `--duration 259200`, writes pids/logs, prints stop/inspect
  commands, host requirements and the acceptance checklist.
- Full method, measured smoke results and the 72h runbook: this README.

## Quick start (smoke run)

```bash
# 1. dedicated data dir; the superuser is created by the CLI
mkdir -p /tmp/fb-soak/data
./target/release/ferrobase superuser upsert soak-admin@example.com soak-admin-pass-123 \
    --dir /tmp/fb-soak/data

# 2. server
./target/release/ferrobase serve --http 127.0.0.1:18100 --dir /tmp/fb-soak/data \
    > /tmp/fb-soak/server.log 2>&1 &

# 3. harness (300 s, 8 workers, 2 realtime clients, ~100 requests/s)
node tools/soak/soak.mjs \
    --base-url http://127.0.0.1:18100 \
    --duration 300 \
    --workers 8 \
    --realtime-clients 2 \
    --target-rps 100 \
    --admin-email soak-admin@example.com \
    --admin-password soak-admin-pass-123 \
    --jsonl /tmp/fb-soak/run/metrics.jsonl \
    --report /tmp/fb-soak/run/report \
    --data-dir /tmp/fb-soak/data \
    --backup-cron '* * * * *'
```

The report is written as `report.json` and `report.md` next to the JSONL.
The process exits `0` when every acceptance criterion passes, `3` when it ran
but a criterion failed, `1` on setup failure and `130` on a forced second
signal.

The long-lived launcher is the same harness with a dedicated server and run
directory:

```bash
node tools/soak/run-72h.mjs --root /var/lib/ferrobase-soak
```

It prints the run directory, pids, log/JSONL paths and the stop/resume
commands, and returns immediately after the detached harness is running.

## What it exercises

- **Setup over HTTP as superuser**: `soak_items` base collection (`title`
  required text, `n` number, `note` text, `file` file <= 2 MiB, self `parent`
  relation), the default `users` auth collection, a test user, and a locked
  collection used for a deterministic 403. Settings are patched to enable
  `backups.cron` / `backups.cronMaxKeep`, optionally `logs.maxDays`.
- **Per worker loop**: create → get → filtered/sorted/paged list → update →
  delete, with a small rolling retained set per worker. Every 40th iteration
  uploads a file, downloads it and compares SHA-256. Every 60th logs in and
  refreshes the user token. Every 25th sends one bounded negative probe
  (malformed filter 400, missing record 404, user-created locked record 403,
  wrong superuser password 400, missing collection 404).
- **Realtime**: `--realtime-clients` SSE clients connect to `/api/realtime`,
  subscribe to `soak_items`, and match create/update/delete events by unique
  title markers. Delivery ratio, reconnects and unmatched events are reported.
- **Backups**: cron-scheduled archives are polled via `GET /api/backups`; the
  newest archive is downloaded with a short-lived file token, its entries are
  CRC-32 validated, its `data.db` extracted and validated with
  `PRAGMA integrity_check`. If no archive exists (short run), a manual backup is
  created so the download/restore path is still verified.
- **Metrics**: a JSONL row every `--sample-interval` seconds (default 10) with
  timestamp, window/avg RPS, cumulative ok/error counts by status, latency
  p50/p95/p99 (log histogram), realtime delivered/missed, bytes up/down, server
  RSS (`ps -o rss=`), fd count (`lsof -p` or procfs), backup count, disk free
  and data-dir size, transient retries and worker exceptions.
- **End checks**: `sqlite3` CLI `PRAGMA integrity_check` on `<dir>/data.db`,
  WAL presence, record-count consistency (`initial + created - deleted` vs API
  vs SQLite), backup download/extract integrity, RSS/fd growth, no worker
  exceptions, `/api/health`.

## RSS gate, warm-up and the page-cache allowance

PocketBase's own SQLite configuration gives every connection
`PRAGMA cache_size = -32000` (32,000 KiB) and `PRAGMA temp_store = MEMORY`, and
a backup snapshots both databases with `VACUUM INTO` (the same pragma as
PocketBase v0.42.3 `core/db_connect.go:14`). The first large snapshot on a
connection faults the DB into that cache and allocates temp memory, so RSS
steps once and stays high; later backups reuse the warm connection and
plateau. A second such step is possible when a second pooled connection runs a
snapshot (for example with concurrent readers).

The harness now uses a late-run trend gate instead of the old `< 20 %`
warm→end ratio:

- **warm** = first sample after `max(600 s, 6 backup ticks)`; a run too short to
  reach both (e.g. a 300 s smoke) warms at 80 % of its duration (240 s). Warm
  is a reporting anchor.
- **`rss_end`** = the last workload sample. The post-drain probe is stored as
  `rss_teardown_kb` and reported separately.
- **`rss_trend`** fails only when the last workload sample is **> 5 %** above
  the sample at **80 % of the run** **and** RSS rose on **>= 5 consecutive
  samples** in that tail window. A single backup step therefore passes; a
  continuing rise fails.
- **`rss-probe.mjs`** provides the absolute bound for the backup path:
  `RSS(last) - max(RSS(snapshot 1), RSS(snapshot 2)) < 32 MiB`, i.e. no growth
  after the first/second connection warm-up.

The legacy `< 20 %` number is still printed and archived for continuity, but it
is not the pass/fail gate. See
[docs/audit/soak.md](../../docs/audit/soak.md#p04-rss-acceptance-gate--changed-with-beforeafter)
for the 2026-12-02 before/after numbers and the probe evidence.

### RSS probe usage

```bash
# 20 sequential backups against a stable data dir, no readers
node tools/soak/rss-probe.mjs \
    --base-url http://127.0.0.1:18100 \
    --server-pid "$(cat /tmp/fb-soak/server.pid)" \
    --data-dir /tmp/fb-soak/data \
    --admin-email soak-admin@example.com --admin-password soak-admin-pass-123 \
    --backups 20 --json /tmp/fb-soak/run/rss-probe.json

# same with 4 concurrent readers (forces a second pooled connection)
node tools/soak/rss-probe.mjs ... --backups 20 --readers 4
```

Exit code `0` means the assertion passed, `3` means post-warm-up growth was
`>= 32 MiB`, `1` is a setup/API failure and `2` bad arguments. The probe is
pre-flight evidence; it does not replace the 72-hour run.

## Resumability

State is written atomically to `<jsonl>.state.json` after every sample and at
shutdown. `--resume`:

1. reuses the run id and JSONL (appends a new session),
2. restores cumulative counters (requests, records, realtime, histogram),
3. runs only `--duration` minus the already-spent wall-clock seconds.

`SIGINT`/`SIGTERM` stop the workers, drain realtime for ~1.5 s, flush the
JSONL and write a partial report marked `interrupted: true` (overall FAIL by
definition; individual checks are still evaluated).

`run-72h.mjs --resume` restarts the server if needed and points the harness at
the newest run directory under `--root`.

## Exit codes and files

| Code | Meaning |
|---:|---|
| 0 | run completed and all acceptance checks passed |
| 3 | run completed but at least one acceptance check failed |
| 1 | setup/provisioning failed (or launcher error) |
| 2 | bad arguments / missing resume state |
| 130 | second signal forced immediate exit |

Artifacts: the JSONL, `.state.json`, `report.json`, `report.md`, plus stdout
logs. Keep them for the 72h run; they are small (a few tens of MB at a 10 s
sample interval). The harness never writes inside the repository by default
(the default JSONL lives under the system temp dir).

## Requirements

- Node.js 22 or newer. No Python and no third-party packages.
- `sqlite3`, `ps` and `lsof` on `PATH` for the integrity/RSS/fd probes. When a
  probe binary is missing, the corresponding check degrades to "not run" and
  the report says so instead of faking a result.
- The Ferrobase binary and a dedicated data directory (the launcher creates
  the superuser and starts the server for you).

## Safety notes

- Do **not** point a 72h run at a production data directory. Use a dedicated
  host/data dir; the harness creates collections, records and backups.
- `logs.maxDays` is patched only when `--logs-max-days` is given. At 50 req/s
  request logs are the dominant disk consumer; `run-72h.mjs` defaults it to 1
  day. See the runbook for the sizing estimate.
- Negative probes and their 4xx responses are reported separately and excluded
  from the acceptance error rate. Transport failures (status 0) and 5xx are
  never excluded.
- The harness retries only transient network errors (default 2 retries) and
  counts every retry; server 5xx are not retried or hidden.