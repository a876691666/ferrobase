# Soak testing — harness, smoke evidence and the 72-hour runbook

- **Date:** 2026-12-01 (Asia/Shanghai)
- **Harness:** [`tools/soak/soak.mjs`](../../tools/soak/soak.mjs) with
  [`tools/soak/run-72h.mjs`](../../tools/soak/run-72h.mjs) (Node.js 22 ESM,
  built-in modules only; no `npm install`).
- **Status:** smoke runs **PASS** (95 s with the current Node harness, plus a
  300 s run with the Python prototype that preceded the Node tooling). The
  **72-hour run has not been executed** — it requires a dedicated host and 72
  hours of wall-clock time. This document is the runbook for that run.

## What the harness exercises

`soak.mjs` provisions its own schema and user through the HTTP API as a
superuser, then runs for an arbitrary duration:

- **Record CRUD:** create / view / list with filters, sorts and pagination /
  update / delete, with a rotating retained set per worker.
- **Files:** multipart upload and ranged download, sha256-verified.
- **Auth:** user login and token refresh (failure counts are reported).
- **Realtime:** two SSE clients subscribed to the collection; every
  create/update/delete gets a unique marker and delivery is measured per
  connected window (reconnects start a new window).
- **Scheduled backups:** sets `backups.cron` / `backups.cronMaxKeep`, then
  verifies archives through `GET /api/backups`, downloads and unzips one and
  runs `PRAGMA integrity_check` on the extracted `data.db`.
- **Negative probes:** malformed filters, 404s and 403s at a bounded rate;
  they are excluded from the error-rate budget.
- **Metrics:** JSONL sample every 10 s (RPS, latency histogram, error statuses,
  realtime delivery, bytes, RSS, fds, backup count, disk free) plus a JSON and
  Markdown report with acceptance verdicts.
- **Resume:** `--resume` reads `<jsonl>.state.json`, keeps the run id, and
  counts cumulative wall-clock so a 72-hour run can survive a restart.

## Smoke run A — current Node harness (primary evidence)

| Item | Value |
|---|---|
| Run id | `soak-20261201T080411Z-485f0` |
| Date (UTC) | 2026-12-01T08:04:11Z → 08:05:48Z |
| Duration | 96.8 s (requested 95 s) |
| Environment | macOS arm64, `target/release/ferrobase`, data dir `/tmp/fb-soak-verify/data`, port 18107 |
| Config | 8 workers, 2 realtime clients, 80 req/s target, 0.25 MiB uploads, `backups.cron="* * * * *"`, `cronMaxKeep=2` |

| Metric | Observed |
|---|---:|
| Requests (workload + negative) | 7,674 |
| Non-negative requests | 7,618 |
| Errors / 5xx | 0 / 0 |
| Throughput | ≈ 79 req/s |
| Latency p50 / p95 / p99 (histogram bounds) | 1 / 2 / 3 ms |
| Realtime delivered / expected | 9,024 / 9,024 (100 %, 0 reconnects) |
| Files uploaded / downloaded / sha256 mismatches | 40 / 40 / 0 |
| Records: API / SQLite / expected | 24 / 24 / 24 |
| `PRAGMA integrity_check` | ok (WAL present) |
| Backups | 1 auto archive, zip ok, extracted `data.db` integrity ok, retention ok |
| RSS start / warm / end | 19,728 / 32,064 / 32,192 KiB (+0.40 % warm→end) |
| FDs start / warm / end / peak | 20 / 34 / 33 / 36 |
| Overall | **PASS** (all 12 acceptance criteria) |

Artifacts: `/tmp/fb-soak-verify/run/{metrics.jsonl,report.json,report.md}`.

## Smoke run B — Python prototype (historical, pre-Node-port)

Before the repository moved its tooling to Node.js, a 300 s prototype run used
the same workload against the release binary:

| Item | Value |
|---|---|
| Date (UTC) | 2026-12-01, 300 s run ending 07:54:00Z |
| Requests / errors | 30,190 / 0 |
| Latency p50 / p95 / p99 | 1.5 / 4.0 / 40.0 ms |
| Realtime | 35,686 / 35,686 (100 %, 0 reconnects) |
| Backups | 2 auto archives, verified |
| RSS start / warm / end | 19,632 / 31,680 / 34,032 KiB (+7.42 % warm→end) |
| FDs start / warm / end | 20 / 31 / 29 |
| Records / integrity | 24 = 24 = 24 / ok |
| Overall | **PASS** |

This run is retained as historical evidence; the Python harness it used was
superseded by `tools/soak/soak.mjs`, which produced run A.

## What the smoke runs prove — and what they do not

Proven: the workload stays error-free at ~80 req/s for minutes, realtime
delivery is exact, file bytes round-trip, record counts stay consistent with
SQLite, scheduled backups run and are restorable, and memory/fd growth is
bounded over the measured window.

Not proven by a 1.5–5 minute run:

- **72-hour duration**: slow leaks, WAL growth and disk exhaustion only appear
  over hours.
- **Long-lived SSE reconnects** across network changes, idle proxies and
  server restarts.
- **Cron overlap** across many hours and retention pruning under load.
- **Production-size datasets** (the smoke run uses ~10 MiB of files and a few
  dozen records).
- **Multi-node / HA** behaviour — Ferrobase is single-node by design, like
  PocketBase.
- **Host-level failures** (disk full, OOM killer, power loss); those are
  covered by the failure drills in
  [backup-restore.md](backup-restore.md) and remain operator exercises.

## 72-hour runbook

Run this on a dedicated host (or VM) that can stay up for three days. The
launcher starts a dedicated server on `127.0.0.1:18100`, then a detached
harness; both survive the launcher shell.

```bash
# Host preparation
sudo mkdir -p /var/lib/ferrobase-soak
sudo chown "$USER" /var/lib/ferrobase-soak
ulimit -n 4096                     # or a systemd LimitNOFILE=4096
# at least 10 GiB free for the data dir, backups and logs

# Start (creates the superuser, server, and harness; returns immediately)
node tools/soak/run-72h.mjs --root /var/lib/ferrobase-soak

# It prints: run dir, server/harness pids, log and JSONL paths.
```

Recommended sizing and settings:

| Knob | Recommended | Why |
|---|---|---|
| `--workers` | 8–16 | More concurrency than the smoke run; watch p95 and error rate |
| `--realtime-clients` | 4–8 | Exercises many SSE connections and reconnect paths |
| `--target-rps` | 50–100 | Keep the host well below saturation so latency trends are meaningful |
| `--backup-cron` | `*/15 * * * *` | Frequent enough to catch backup/restore regressions without dominating I/O |
| Disk | ≥ 10 GiB | 72 h × uploads + backups + logs |
| `LimitNOFILE` | 4096 | SSE clients + SQLite + sockets |

Monitor during the run:

```bash
R=/var/lib/ferrobase-soak
tail -f "$R"/server.log "$R"/harness.log
tail -f "$R"/metrics.jsonl            # one sample per 10 s
df -h "$R"; ps -o pid,rss,etime,cmd -p "$(cat "$R"/server.pid)"
```

Resume after an interruption (same run id, cumulative duration):

```bash
node tools/soak/run-72h.mjs --root /var/lib/ferrobase-soak --resume
```

Stop:

```bash
kill "$(cat /var/lib/ferrobase-soak/harness.pid)" \
     "$(cat /var/lib/ferrobase-soak/server.pid)"
```

Acceptance criteria (enforced by the harness, all must pass):

| Criterion | Threshold |
|---|---|
| Error rate (excluding deliberate negative probes) | < 0.1 % |
| Server 5xx / transport failures | 0 |
| Realtime delivery | ≥ 99.9 % |
| SQLite `integrity_check` | `ok` |
| Record count: API == SQLite == expected | exact |
| Backups created and restorable | ≥ 1 archive, zip ok, extracted DB ok |
| Backup retention | ≤ `cronMaxKeep` |
| RSS growth (after warm-up) | < 20 % |
| FD growth | ≤ +8 descriptors |
| Unhandled exceptions | 0 |
| Server healthy at end | HTTP 200 |

At the end, archive `report.json`, `report.md`, `metrics.jsonl`, `server.log`
and the harness log with the run id, and attach the verdict to the release
checklist. If any criterion fails, treat the run as failed, keep the artifacts,
and open a finding rather than re-running until green.

## Follow-up

The 72-hour run is the only remaining action for
[todo.md](../todo.md) P0.4. It is a wall-clock/ops task, not a code change: the
harness, acceptance gates and resume path are in place and have passed the
smoke runs above.