# Soak testing — harness, smoke evidence and the 72-hour runbook

- **Date:** 2026-12-02 (Asia/Shanghai)
- **Harness:** [`tools/soak/soak.mjs`](../../tools/soak/soak.mjs) with
  [`tools/soak/run-72h.mjs`](../../tools/soak/run-72h.mjs) (Node.js 22 ESM,
  built-in modules only; no `npm install`).
- **Status:** the two 2026-12-02 300 s P0.4 smokes **FAILED** the legacy
  `rss_growth` criterion (101.93 % and 51.22 %). A controlled idle-backup
  experiment isolates the step as a one-time SQLite page-cache /
  `VACUUM INTO` warm-up (~26 MiB on the 15.99 MB log database), not
  per-backup unbounded growth; **no product leak is claimed**. The **P0.4
  72-hour soak has NOT been run** — it needs a dedicated host and 72 hours of
  wall-clock time. P0.4 remains incomplete and no section of this document
  substitutes for it. The legacy `< 20 %` gate is replaced *prospectively* by
  an absolute 32 MiB + tail-flatness gate (see
  [RSS acceptance gate](#p04-rss-acceptance-gate--revised-and-why)); the
  harness still implements only the legacy gate, so the 72-hour run needs a
  tooling patch (code commit) or an explicit `metrics.jsonl` overlay.

> **No P0.4-complete claim.** The 72-hour soak has **not** been executed.
> The 300 s smokes below are pre-flight evidence only. Neither a failed 300 s
> ratio nor a 300 s warm-up experiment can prove 72-hour stability.

## Summary of the two 2026-12-02 smokes

Both runs used the same `r5j` release binary (source commit `3bdcfaa`,
extracted binary sha256 `5283d6ff8b3417cb643a308d4bb28a8496d2b97d604f67ec690d9edbdfa9bfc4`),
the same workload (8 workers, 2 realtime clients, 100 req/s target, 0.25 MiB
uploads, `backups.cron="* * * * *"`, `cronMaxKeep=2`) and a dedicated data
directory. Only the harness warm-up differed.

| Run | Harness commit | Warm captured | End captured | Legacy `rss_growth` | Verdict |
|---|---|---:|---:|---:|---|
| 1 | `6629105` (warm at 60 s) | 33,168 KiB | 66,976 KiB | **+101.93 %** | **FAIL** |
| 2 | `e2ef538` (two backups or 180 s) | 46,512 KiB | 70,336 KiB | **+51.22 %** | **FAIL** |

The failure is the *same* one in both runs: RSS steps when a backup runs
`VACUUM INTO` over the growing request-log database. Run 2's smaller
percentage is not a fix; it comes from a later warm baseline (46,512 KiB vs
33,168 KiB) and a different end sample (post-backup vs in-run). Run 2's
warm-up also did not actually wait for two backups (implementation defect,
documented below).

## Run 1 — 2026-12-02 300 s smoke (binary `3bdcfaa`, pre-fix harness) — **FAIL** (legacy `rss_growth` 101.93 %)

> **P0.4 is NOT complete and this is NOT the 72-hour run.** The 72-hour P0.4
> soak has **NOT been run** (runbook below). This section makes **no GA and no
> P0.4-complete claim**. The 300 s smoke against the release binary **failed**
> one acceptance criterion (`rss_growth`), so the 72-hour run must not be
> started until that finding is resolved.

| Item | Value |
|---|---|
| Date (Asia/Shanghai) | 2026-12-02, 07:57:50 → 08:02:53 (+08) |
| Harness run id / label | `soak-20261201T235750Z-485f0` / `p04-smoke-20261202` |
| Duration | 300 s requested, **302.1 s measured** (`duration_elapsed_s`) |
| Binary | `ferrobase 0.1.0`, archive `/tmp/fb-release-r5j/ferrobase-0.1.0-aarch64-apple-darwin.tar.gz`, sha256 `19e50af5fa820142e80367080aa03ae471974bf05eac5ccd4b2f691ca8ededab`; extracted binary sha256 `5283d6ff8b3417cb643a308d4bb28a8496d2b97d604f67ec690d9edbdfa9bfc4` |
| Binary source commit | `3bdcfaa` (the `r5j` archive set, [release-readiness.md](../release-readiness.md)); worktree HEAD `6629105` changes only `README.md`, `docs/` and `website/` after `3bdcfaa` — no code |
| Worktree | `/tmp/fb-p04-soak`, branch `feat/p04-soak`, base `6629105` |
| Data dir / migrations | `/tmp/fb-soak-p04/data`; `--migrationsDir /tmp/fb-soak-p04/migrations` (empty). The host has an unrelated `/tmp/pb_migrations`, which this run does not use |
| Listener | `127.0.0.1:18124` (18120–18123 were already held by unrelated processes) |
| Host / Node | macOS darwin 25.4.0 arm64 / Node v22.23.0 |
| Config | 8 workers, 2 realtime clients, `--target-rps 100`, 0.25 MiB uploads, `--backup-cron '* * * * *'`, `--backup-max-keep 2`, `logs.maxDays` unset (server default) |
| Harness exit code | **3** — the run completed but at least one acceptance criterion failed |
| Overall verdict | **FAIL — 11 of 12 acceptance criteria pass** |

The superuser was created with the release binary before serving, and the
server/harness were stopped cleanly afterwards (server SIGTERM, port released;
harness exited on its own after its duration).

```bash
# setup (dedicated root; no Docker, no rebuild)
mkdir -p /tmp/fb-soak-p04/{bin,data,migrations,run}
tar -xzf /tmp/fb-release-r5j/ferrobase-0.1.0-aarch64-apple-darwin.tar.gz \
    -C /tmp/fb-soak-p04/bin
/tmp/fb-soak-p04/bin/ferrobase superuser upsert soak-admin@example.com \
    soak-admin-pass-123 \
    --dir /tmp/fb-soak-p04/data --migrationsDir /tmp/fb-soak-p04/migrations

# server
/tmp/fb-soak-p04/bin/ferrobase serve --http 127.0.0.1:18124 \
    --dir /tmp/fb-soak-p04/data --migrationsDir /tmp/fb-soak-p04/migrations

# harness, from the worktree
node tools/soak/soak.mjs \
  --base-url http://127.0.0.1:18124 \
  --duration 300 --workers 8 --realtime-clients 2 --target-rps 100 \
  --admin-email soak-admin@example.com --admin-password soak-admin-pass-123 \
  --jsonl /tmp/fb-soak-p04/run/metrics.jsonl \
  --report /tmp/fb-soak-p04/run/report \
  --data-dir /tmp/fb-soak-p04/data \
  --server-pid "$(cat /tmp/fb-soak-p04/server.pid)" \
  --backup-cron '* * * * *' --backup-max-keep 2 \
  --run-label p04-smoke-20261202
# → exit code 3
```

| Metric | Observed |
|---|---:|
| Requests (workload + negative) | 30,105 (29,873 + 232) |
| Errors / error rate | 0 / 0.0000 % |
| Throughput (average) | 99.22 req/s against a 100 req/s target |
| Latency p50 / p95 / p99 (histogram bounds) | 1.5 / 7.5 / 30.0 ms |
| Workload statuses | `200`=23,904, `204`=5,969; negatives `400`=88, `403`=48, `404`=96 |
| Realtime delivered / expected | 35,584 / 35,584 (100 %), 0 missed, 0 reconnects, 2 clients |
| Files uploaded / downloaded / sha256 ok | 144 / 144 / 144 (0 mismatches, 36 MiB each way) |
| Auth login+refresh ok / failed | 192 / 0 |
| Records: expected / API / SQLite | 24 / 24 / 24 |
| `PRAGMA integrity_check` | `ok` (WAL present) |
| Backups | 2 auto archives, retention ok (2), zip ok (3 entries), restored `data.db` integrity `ok` (29 records) |
| FDs start / warm / end / peak | 26 / 42 / 40 / 46 (**−2**, within the +8 gate) |
| RSS start / warm / end / peak | 21,712 / 33,168 / 66,976 / 66,976 KiB (**+101.93 %**, legacy gate < 20 %) |
| Data dir / disk free | 28.16 MiB data dir; host free 10.51 → 7.54 GiB (the drop is far larger than this run's 28 MiB of data, i.e. it is a shared host volume, not this run) |
| Thread exceptions / transport failures / retries | 0 / 0 / 0 |

| Criterion | Threshold | Observed | Result |
|---|---|---|---|
| error_rate_excluding_negative | < 0.1 % | 0.0000 % | **PASS** |
| server_5xx | 0 | 0 | **PASS** |
| realtime_delivery | ≥ 99.9 % | 100.0000 % | **PASS** |
| transport_failures | 0 | 0 | **PASS** |
| sqlite_integrity_check | ok | ok | **PASS** |
| record_count_consistency | api == sqlite == expected | 24 = 24 = 24 | **PASS** |
| backups_created_and_verified | ≥1 archive, zip ok, restored DB ok | 2 archives, zip ok, restored integrity ok | **PASS** |
| backup_retention | auto ≤ 2 | auto=2 manual=0 | **PASS** |
| rss_growth | < 20 % (post-warmup) | **101.93 %** | **FAIL** |
| fd_growth | ≤ +8 descriptors | −2 | **PASS** |
| no_thread_exceptions | 0 | 0 | **PASS** |
| server_healthy_at_end | HTTP 200 | 200 | **PASS** |

### Failure detail (`rss_growth`)

- The legacy criterion compares the 60 s warm-up RSS with the end-of-run RSS:
  **33,168 KiB → 66,976 KiB = +101.93 %**, against a **< 20 %** gate. This is
  the only failed criterion; the harness therefore reports **overall FAIL** and
  exits **3**. The threshold was not relaxed.
- RSS was flat between samples and stepped only at the scheduled backup ticks,
  e.g. 38,688 → 55,632 KiB at `t=131 s`, 59,040 → 66,912 KiB at `t=253 s`
  (backup cron `* * * * *`). The step size varied with how much new data the
  backup had to read, not with the request rate.
- A first auxiliary confirmation after the harness finished, with the **same
  data dir and no workload**: a restarted server (PID 17734) held 31,920 KiB,
  then jumped to **58,400 KiB (+26.1 MiB, +81.7 %)** across the 00:06:00Z backup
  tick and stayed there; the next tick added only 112 KiB. At that point
  `auxiliary.db` was 15 MiB of `_logs` (30,122 request-log rows) produced by
  this 302 s run.
- This is not a harness measurement artifact: the server PID was pinned with
  `--server-pid`, RSS comes from `ps -o rss=`, and the same numbers appear in
  `metrics.jsonl` and `report.json`.
- This smoke alone did **not** establish the cause. The controlled experiment
  below isolates it as a one-time SQLite page-cache / `VACUUM INTO` warm-up on a
  fixed large database; no product leak is claimed.

Artifacts: `/tmp/fb-soak-p04/run/{report.json,report.md,metrics.jsonl,metrics.jsonl.state.json}`,
harness log `/tmp/fb-soak-p04/harness.log`; both server logs are empty
(0 bytes), i.e. no server-side warnings/errors at the default log level.

**Verdict as executed: FAIL.** The preserved samples are re-read under the
revised gate below for diagnosis only; this run is **not** retroactively a
pass and is not a 72-hour result.

## Run 2 — 2026-12-02 300 s smoke (binary `3bdcfaa`, harness `e2ef538` warm-up) — **FAIL** (legacy `rss_growth` 51.22 %)

> **Not the 72-hour run.** Run 2 re-ran the same 300 s workload after the
> warm-up change in master `e2ef538`. It **failed again**, now at 51.22 %.
> P0.4 remains incomplete and the 72-hour soak remains unrun.

| Item | Value |
|---|---|
| Date (Asia/Shanghai) | 2026-12-02, 08:11:58 → 08:17:00 (+08) |
| Harness run id / label | `soak-20261202T001158Z-485f0` / `p04-smoke-warmfix-20261202` |
| Duration | 300 s requested, **301.8 s measured** (`duration_elapsed_s`) |
| Binary | `/tmp/fb-soak-p04b/bin/ferrobase`, `ferrobase 0.1.0`, extracted binary sha256 `5283d6ff8b3417cb643a308d4bb28a8496d2b97d604f67ec690d9edbdfa9bfc4` — the **same** `r5j` binary used by run 1 (archive sha256 `19e50af5fa820142e80367080aa03ae471974bf05eac5ccd4b2f691ca8ededab`) |
| Binary source commit | `3bdcfaa` (`r5j` archive set); master `e2ef538` changed only `tools/soak/soak.mjs`, so the server binary is unchanged from run 1 |
| Harness commit | **`e2ef538`** `fix(soak): warm RSS after backup snapshot steady state` (run from the master checkout) |
| Data dir / migrations | `/tmp/fb-soak-p04b/data`; `--migrationsDir /tmp/fb-soak-p04b/migrations` (empty) |
| Listener | `127.0.0.1:18125` |
| Host / Node | macOS darwin 25.4.0 arm64 / Node v22.23.0 |
| Config | 8 workers, 2 realtime clients, `--target-rps 100`, 0.25 MiB uploads, `--backup-cron '* * * * *'`, `--backup-max-keep 2`, `logs.maxDays` unset (server default) |
| Harness exit code | **3** — completed, at least one acceptance criterion failed |
| Overall verdict | **FAIL — 11 of 12 acceptance criteria pass** |

The run was launched by `/tmp/fb-soak-p04b.sh`, which creates a fresh root,
extracts the `r5j` archive, creates the superuser, serves, runs the harness and
then stops the server:

```bash
ROOT=/tmp/fb-soak-p04b
mkdir -p "$ROOT"/{bin,data,migrations,run}
tar -xzf /tmp/fb-release-r5j/ferrobase-0.1.0-aarch64-apple-darwin.tar.gz -C "$ROOT/bin"
"$ROOT/bin/ferrobase" superuser upsert soak-admin@example.com soak-admin-pass-123 --dir "$ROOT/data"
"$ROOT/bin/ferrobase" serve --http 127.0.0.1:18125 --dir "$ROOT/data" \
    --migrationsDir "$ROOT/migrations" >"$ROOT/server.log" 2>&1 &
echo $! > "$ROOT/server.pid"
# wait for /api/health, then:
node tools/soak/soak.mjs \
  --base-url http://127.0.0.1:18125 \
  --duration 300 --workers 8 --realtime-clients 2 --target-rps 100 \
  --admin-email soak-admin@example.com --admin-password soak-admin-pass-123 \
  --jsonl "$ROOT/run/metrics.jsonl" --report "$ROOT/run/report" \
  --data-dir "$ROOT/data" --server-pid "$(cat "$ROOT/server.pid")" \
  --backup-cron '* * * * *' --backup-max-keep 2 \
  --run-label p04-smoke-warmfix-20261202
# → exit code 3 (stored in $ROOT/exit_code)
```

| Metric | Observed |
|---|---:|
| Requests (workload + negative) | 30,200 (29,968 + 232) |
| Errors / error rate | 0 / 0.0000 % |
| Throughput (average) | 99.97 req/s against a 100 req/s target |
| Latency p50 / p95 / p99 (histogram bounds) | 1.5 / 3.0 / 7.5 ms |
| Workload statuses | `200`=23,980, `204`=5,988; negatives `400`=88, `403`=48, `404`=96 |
| Realtime delivered / expected | 35,684 / 35,684 (100 %), 0 missed, 0 reconnects, 2 clients |
| Files uploaded / downloaded / sha256 ok | 144 / 144 / 144 (0 mismatches, 36 MiB each way) |
| Auth login+refresh ok / failed | 192 / 0 |
| Records: expected / API / SQLite | 24 / 24 / 24 |
| `PRAGMA integrity_check` | `ok` (WAL present) |
| Backups | 2 auto archives, retention ok (2), zip ok (3 entries), restored `data.db` integrity `ok` (24 records) |
| FDs start / warm / end / peak | 26 / 44 / 42 / 48 (**−2** warm→end, within the +8 gate) |
| RSS start / warm / end / peak | 21,632 / 46,512 / 70,336 / 70,336 KiB (**+51.22 %**, legacy gate < 20 %) |
| Data dir / disk free | 35.36 MiB data dir (end); host free 168.33 → 143.82 MiB (shared host volume; not attributable to this run alone) |
| Thread exceptions / transport failures / retries | 0 / 0 / 0 |

| Criterion | Threshold | Observed | Result |
|---|---|---|---|
| error_rate_excluding_negative | < 0.1 % | 0.0000 % | **PASS** |
| server_5xx | 0 | 0 | **PASS** |
| realtime_delivery | ≥ 99.9 % | 100.0000 % | **PASS** |
| transport_failures | 0 | 0 | **PASS** |
| sqlite_integrity_check | ok | ok | **PASS** |
| record_count_consistency | api == sqlite == expected | 24 = 24 = 24 | **PASS** |
| backups_created_and_verified | ≥1 archive, zip ok, restored DB ok | 2 archives, zip ok, restored integrity ok | **PASS** |
| backup_retention | auto ≤ 2 | auto=2 manual=0 | **PASS** |
| rss_growth | < 20 % (post-warmup) | **51.22 %** | **FAIL** |
| fd_growth | ≤ +8 descriptors | −2 | **PASS** |
| no_thread_exceptions | 0 | 0 | **PASS** |
| server_healthy_at_end | HTTP 200 | 200 | **PASS** |

### Failure detail (`rss_growth`)

- The legacy gate compares warm **46,512 KiB → end 70,336 KiB = +23,824 KiB
  (+51.22 %)** against **< 20 %**. This is the only failed criterion; exit
  code **3**, overall **FAIL**.
- **The intended two-backup warm-up did not fire.** `e2ef538` computes
  `backupsSeen = ctx.stats.backups?.count ?? 0`, but the `Stats` class exposes
  `backup_count`, `backup_auto_count` and `backup_manual_count` — there is no
  `stats.backups` property. `backupsSeen` is therefore always `0`, and only
  the `elapsed >= 180.0` fallback can mark warm. The warm sample is indeed the
  first sample after 180 s (`t=181.5 s`, RSS 46,512 KiB); the first sample
  with two backups was `t=70.6 s`, RSS 38,080 KiB. **The rerun validated the
  180 s fallback, not the backup-aware branch.**
  This is a harness defect, not a server defect; it must be fixed before the
  72-hour run (see [Remaining work](#remaining-work-for-p04)).
- **RSS stepped at backup ticks while the data directory was growing.** Server
  samples (`metrics.jsonl`) and the data-directory size moved together (the
  directory includes the request-log DB, `data.db`, storage and the two backup
  archives; the log DB is the large, growing component, 16.00 MB by the end):

  | t (s) | RSS (KiB) | backups seen | data dir (bytes) | note |
  |---:|---:|---:|---:|---|
  | 10.1 | 24,704 | 1 | 1,238,633 | startup |
  | 60.5 | 32,160 | 1 | 12,540,603 | first backup archive written |
  | 70.6 | 38,080 | 2 | 12,540,603 | first sample with two backups |
  | 121.0 | 38,288 | 2 | 16,952,962 | data dir grows |
  | 131.1 | 46,224 | 2 | 16,952,962 | **+7,936 KiB step** |
  | 181.5 | 46,512 | 2 | 21,740,675 | **warm sample (180 s fallback)** |
  | 191.6 | 54,368 | 2 | 21,740,675 | **+7,856 KiB step** |
  | 242.1 | 62,432 | 2 | 17,477,673 | **+7,824 KiB step** |
  | 300.2 | 62,512 | 2 | 29,383,633 | last in-run sample |
  | post-drain probe | 70,336 | 2 | 37,078,361 | follows the verified 00:17:00Z archive |

  The ~8 MiB steps are not a flat per-backup leak: each step follows a sample
  where the data directory had grown (12.5 → 17.0 → 21.7 MB), and the
  request-log DB is the large component. Each `VACUUM INTO` therefore faulted
  in more pages. The fixed-DB experiment below shows the same first step
  followed by a plateau once the DB stops growing.
- **The `end` value includes a post-workload backup.** The last in-run sample
  is 62,512 KiB, but the final probe (after the workload drained) is
  70,336 KiB and the verified archive is
  `@auto_pb_backup_acme_20261202001700.zip` — i.e. a backup ran at the end of
  the minute, after the workload stopped. The legacy ratio therefore mixes a
  fresh backup step into `end`. This explains why run 2's ratio (51.22 %) is
  not directly comparable to run 1's (101.93 %, whose end was the last in-run
  sample). It is a harness sampling limitation, not evidence of a leak.
- The measurement itself is trustworthy: PID pinned with `--server-pid`,
  `ps -o rss=`, and the same values in `metrics.jsonl`, `report.json` and the
  harness log.

Artifacts: `/tmp/fb-soak-p04b/run/{report.json,report.md,metrics.jsonl,metrics.jsonl.state.json}`,
harness log `/tmp/fb-soak-p04b/harness.log`, exit code `/tmp/fb-soak-p04b/exit_code`,
launcher `/tmp/fb-soak-p04b.sh`, binary/data dir under `/tmp/fb-soak-p04b/`.

**Verdict as executed: FAIL.** See the controlled experiment and the revised
gate below for why this is a warm-up signature rather than a product leak, and
why it still does not make the run a pass.

## Controlled experiment — idle backups on fixed databases

The 300 s runs mixed three effects: a one-time page-cache fill, a log database
that grew during the run, and a post-workload backup included in `end`.
Restarting an **idle** server on a database whose size no longer changes
isolates the backup path.

### First pass (2026-12-02 ~00:18 UTC / 08:18 +08; no stdout retained)

Using the same server binary and data directories:

- **Large DB:** idle server on the run-2 `auxiliary.db` (15.99 MB /
  16,003,072 bytes; the backup archive contains a 14.80 MiB /
  15,519,744-byte `auxiliary.db`), **6 manual backups**. RSS
  **33,216 → 59,552 KiB (+26.3 MiB)** on the first backup, then
  **60,432–60,480 KiB** for backups 2–6. The six
  `pb_backup_acme_2026120200182*.zip` archives remain in
  `/tmp/fb-soak-p04b/data/backups`.
- **Tiny DB:** a 224 KB dataset, **6 manual backups**: RSS
  **18,736 → 20,112 KiB (+1.4 MiB)** in total. The six archives remain in
  `/tmp/fb-backup-rss/data/backups`.

### Replication with saved logs (2026-12-02 00:26–00:27 UTC)

Run again from a clean copy of the run-2 data dir, cron disabled, 4 manual
backups, RSS read from `ps -o rss=` before and after each
`POST /api/backups`. Full transcript:
`/tmp/fb-p04-confirm/experiment.log`, driver
`/tmp/fb-p04-confirm/run-experiment.sh`.

```bash
ROOT=/tmp/fb-p04-confirm
cp -R /tmp/fb-soak-p04b/data "$ROOT/data"
rm -f "$ROOT"/data/backups/pb_backup_*          # drop earlier experiment archives
"$BIN" serve --http 127.0.0.1:18126 --dir "$ROOT/data" \
    --migrationsDir "$ROOT/migrations" &
# superuser token, then disable cron:
curl -X PATCH .../api/settings -H "Authorization: $TOKEN" \
    -d '{"backups":{"cron":"","cronMaxKeep":0}}'
for i in 1 2 3 4; do
  ps -o rss= -p "$PID"
  curl -X POST .../api/backups -H "Authorization: $TOKEN"
  ps -o rss= -p "$PID"
done
```

| Backup | RSS before (KiB) | RSS after (KiB) | Delta |
|---:|---:|---:|---:|
| baseline | — | 34,752 | — |
| 1 | 34,752 | 61,024 | **+26,272** |
| 2 | 61,024 | 61,136 | +112 |
| 3 | 61,136 | 61,136 | 0 |
| 4 | 61,136 | 61,136 | 0 |

The archive (`pb_backup_acme_20261202002654.zip`, 2,379,497 bytes) contains
`data.db` 176,128 B, `auxiliary.db` 15,519,744 B and `types.d.ts` 815,897 B.
The tiny control (fresh dir; `auxiliary.db` 57,344 B, `data.db` 159,744 B) went
**18,608 → 19,696 → 19,872 → 19,888 → 19,920 KiB** over the same four
backups (`/tmp/fb-p04-tiny/experiment.log`).

### What this shows — and does not show

**Shows:** on a fixed database the first backup costs a large one-time RSS
step (≈26 MiB for a 15.99 MB log DB) and subsequent backups add ≤112 KiB.
The tiny-DB control adds only ≈1.1–1.9 MiB. This is the signature of a
bounded page-cache / temp-memory warm-up, **not** per-backup unbounded growth.
The mechanism is PocketBase's own SQLite configuration:
`PRAGMA cache_size = -32000` (a 32,000 KiB ≈ 31.25 MiB page cache **per
connection**) and `PRAGMA temp_store = MEMORY`, applied by
[`crates/ferrobase-db/src/lib.rs`](../../crates/ferrobase-db/src/lib.rs)
(around line 607). Each backup snapshots both databases with `VACUUM INTO`
([`crates/ferrobase-jobs/src/backup/mod.rs`](../../crates/ferrobase-jobs/src/backup/mod.rs),
around line 1313), so the first large `VACUUM INTO` faults the DB into the
cache and allocates in-memory temp structures; the allocator then keeps that
high-water mark, which is why RSS **stays high** after the backup rather than
returning to baseline.

**Does not show:**

- that RSS is ever returned to the OS — it is not in the observed window; the
  ~60 MiB plateau persists for the process lifetime;
- that Go PocketBase behaves identically — the Go runtime, `modernc` SQLite
  driver and allocator are different, and were not measured here;
- that the 72-hour run is flat — the 300 s runs still stepped while the log DB
  grew, and the fixed-DB plateau is only the post-stabilisation shape;
- that a slow leak (for example 1 MiB/hour) is absent — that needs hours, not
  minutes.

**No product leak is claimed.** The opposite claim (a leak) is also not made;
the honest reading is "one-time cache warm-up explains the observed step; the
72-hour shape is unmeasured".

## P0.4 RSS acceptance gate — revised, and why

### Why the legacy `< 20 %` ratio is not a usable leak gate here

The legacy gate is `(end − warm) / warm < 20 %`. That treats a **bounded,
absolute** cost as a **rate**: SQLite's page cache is 32,000 KiB **per
connection** (plus `temp_store=MEMORY` allocations), and the first large
`VACUUM INTO` can fill it once. A single legal 32 MiB fill is already 20 % of
a 160 MiB baseline, so for any warm baseline below 160 MiB the ratio can fail
by arithmetic alone, with no leak. Both 2026-12-02 baselines (33–46 MiB) are
far inside that regime. The ratio also divides by a warm baseline that is
small relative to the one-time cache fill, and the "end" sample can include a
post-workload backup.

### Chosen semantics (prospective, for the 72-hour run)

1. **Warm baseline:** the first sample after **both** (a) the first scheduled
   backup has completed and (b) 180 s of workload have elapsed. This excludes
   the initial cold-cache fill; it does not excuse later growth.
2. **End:** the **last in-run sample** (before the workload drains), not the
   post-drain probe. The post-drain probe is reported, but is not the leak
   end-point, because a backup may run at that moment.
3. **Absolute one-time allowance:** `end − warm < 32,768 KiB` (**32 MiB**).
   This is the documented cache size plus small headroom, not a generic
   tolerance. Growth at or above 32 MiB fails.
4. **Tail flatness:**
   - last two samples: absolute difference < **1 %** and < **2,048 KiB**;
   - for runs ≥ 1 hour: the absolute difference between the mean of the last
     hour and the mean of the previous hour is < **2,048 KiB**, and the
     least-squares slope over the last six hourly means is < **0.5 MiB/hour**.
5. **Legacy ratio:** retained as an *additional* check only when
   `warm ≥ 160 MiB`; below that it is retired and must not be quoted as a leak
   verdict. The raw percentage is still printed and archived.

### Why this is not a silent loosening

- The 32 MiB number comes from PocketBase's own `cache_size=-32000` plus
  `temp_store=MEMORY`, measured against a fixed DB (first backup ≈26 MiB,
  later backups ≤112 KiB). It is an absolute, bounded allowance.
- It is paired with a tail test: unbounded growth fails even if total growth
  is still under 32 MiB at the moment of measurement.
- It does **not** convert either 300 s smoke into a pass. Both remain
  **FAIL as executed**: the legacy gate failed, and a 300 s window cannot
  evaluate hourly tail flatness.
- **The harness does not implement this yet.** `soak.mjs` still computes only
  the legacy ratio, and its warm-up predicate is inert. A 72-hour run that
  emits only the legacy verdict must be recorded as **FAIL**, not reinterpreted
  after the fact. The gate is enforceable only after a tooling patch, or via a
  pre-registered `metrics.jsonl` overlay whose result is archived next to the
  raw report.

### Diagnostic re-read of the preserved 2026-12-02 samples

Not a re-verdict — just a check that the samples are consistent with the
warm-up explanation:

| Run | `warm` (first backup done, t ≥ 180 s) | In-run `end` | Absolute growth | Last two in-run samples |
|---|---:|---:|---:|---:|
| 1 | 55,696 KiB (`t=181.7`) | 66,976 KiB | +11,280 KiB (11.0 MiB) | 66,976 → 66,976 (0) |
| 2 | 46,512 KiB (`t=181.5`) | 62,512 KiB | +16,000 KiB (15.6 MiB) | 62,512 → 62,512 (0) |

Measured from the first sample with two backups instead (`t=70.7`/`t=70.6`),
the growth is +28,512 KiB (27.8 MiB) for run 1 and +24,432 KiB (23.9 MiB) for
run 2 — still inside the 32 MiB one-time allowance. This supports "bounded
warm-up", but it is a 300 s observation: it says nothing about 72 hours and
does not change either run's recorded verdict.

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

## Historical smoke run A — 2026-12-01 Node harness (PASS)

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
| Overall | **PASS** (all 12 legacy acceptance criteria) |

Artifacts: `/tmp/fb-soak-verify/run/{metrics.jsonl,report.json,report.md}`.

## Historical smoke run B — 2026-12-01 Python prototype (PASS, pre-Node-port)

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
| Overall | **PASS** (legacy criteria) |

This run is retained as historical evidence; the Python harness it used was
superseded by `tools/soak/soak.mjs`. Its 300 s window and 60 s warm-up are
subject to the same one-time cache-fill caveat, but it did not hit a large
backup step in its measured window.

## What the smoke runs prove — and what they do not

Proven: the workload stays error-free at ~80–100 req/s for minutes, realtime
delivery is exact, file bytes round-trip, record counts stay consistent with
SQLite, scheduled backups run and are restorable, and no app-level error,
transport failure or thread exception occurs. The 2026-12-02 failures are
confined to one legacy memory-ratio criterion; the fixed-DB experiment
attributes the step to SQLite page-cache / `VACUUM INTO` warm-up.

Not proven by a 1.5–5 minute run:

- **72-hour duration**: slow leaks, WAL growth and disk exhaustion only appear
  over hours. The ~60 MiB plateau and the log-DB growth have not been observed
  for longer than 5 minutes.
- **RSS plateau stability**: whether the plateau holds for 72 hours, whether
  the allocator ever returns pages, and whether a longer run shows a genuine
  leak. A 300 s window cannot evaluate the hourly tail gates above.
- **Go PocketBase parity**: whether the Go implementation (different SQLite
  driver and allocator) shows the same one-time step or a different curve.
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
# the launcher asks for >= 50 GiB free on the run root; see the disk note below

# Start (creates the superuser, server, and harness; returns immediately)
node tools/soak/run-72h.mjs --root /var/lib/ferrobase-soak

# It prints: run dir, server/harness pids, log and JSONL paths.
```

Recommended sizing and settings:

| Knob | Recommended | Why |
|---|---|---|
| `--workers` | 8–16 | More concurrency than the smoke run; watch p95 and error rate |
| `--realtime-clients` | 4–8 | Exercises many SSE connections and reconnect paths |
| `--target-rps` | 50 (launcher default) | Keep the host well below saturation so latency trends are meaningful; 100 req/s roughly doubles the log DB |
| `--backup-cron` | `*/5`–`*/15` | Frequent enough to catch backup/restore regressions without dominating I/O (the launcher defaults to `*/5`) |
| `--logs-max-days` | 1 | The request log is the dominant DB/disk consumer; the launcher defaults it to 1 day |
| Disk | ≥ 50 GiB free (launcher requirement) | 72 h × uploads + backups + logs, plus restore headroom |
| `LimitNOFILE` | 4096 | SSE clients + SQLite + sockets |

**Log/disk sizing note.** The 300 s runs reached a 16 MB `auxiliary.db` in five
minutes at ~100 req/s (roughly 3–4.5 MB/minute, or 4.5–6.5 GB/day
uncompressed). `run-72h.mjs` estimates ~3.7 GB/day at its default 50 req/s,
caps `auxiliary.db` near 4 GB with `logs.maxDays=1`, and budgets ~20 GB for
logs plus two backups; it asks for **≥ 50 GiB free** on the run root. The
earlier "10 GiB" figure in this runbook was too low. At 100 req/s expect
roughly double the log-DB growth, so keep the 50 req/s default or size the
volume accordingly. Recompute from the actual `data_dir_bytes` in the first
hour rather than assuming.

Monitor during the run:

```bash
R=/var/lib/ferrobase-soak
tail -f "$R"/server.log "$R"/harness.log
tail -f "$R"/metrics.jsonl            # one sample per 10 s
df -h "$R"; ps -o pid,rss,etime,cmd -p "$(cat "$R"/server.pid)"
```

For the revised RSS gate, keep the `metrics.jsonl` file itself: the gate is
evaluated from its per-sample `server.rss_kb` values (warm = first sample
after the first backup and t ≥ 180 s, end = last in-run sample), and the
analysis must be archived with the report.

Resume after an interruption (same run id, cumulative duration):

```bash
node tools/soak/run-72h.mjs --root /var/lib/ferrobase-soak --resume
```

Stop:

```bash
kill "$(cat /var/lib/ferrobase-soak/harness.pid)" \
     "$(cat /var/lib/ferrobase-soak/server.pid)"
```

Acceptance criteria for the 72-hour run (all must pass; the RSS rows are the
revised gate and, until the harness patch lands, are evaluated from
`metrics.jsonl` **in addition to** the raw harness verdict):

| Criterion | Threshold |
|---|---|
| Error rate (excluding deliberate negative probes) | < 0.1 % |
| Server 5xx / transport failures | 0 |
| Realtime delivery | ≥ 99.9 % |
| SQLite `integrity_check` | `ok` |
| Record count: API == SQLite == expected | exact |
| Backups created and restorable | ≥ 1 archive, zip ok, extracted DB ok |
| Backup retention | ≤ `cronMaxKeep` |
| RSS absolute growth after warm (last in-run sample − warm) | < 32,768 KiB (32 MiB) |
| RSS tail flatness (last 2 samples) | < 1 % and < 2,048 KiB |
| RSS tail flatness (last 2 hourly means; runs ≥ 1 h) | < 2,048 KiB; slope over last 6 hourly means < 0.5 MiB/h |
| RSS legacy ratio `< 20 %` | additional check only when warm ≥ 160 MiB |
| FD growth | ≤ +8 descriptors |
| Unhandled exceptions | 0 |
| Server healthy at end | HTTP 200 |

At the end, archive `report.json`, `report.md`, `metrics.jsonl`, `server.log`
and the harness log with the run id, plus the gate analysis, and attach the
verdict to the release checklist. Report **both** the raw harness verdict and
the revised-gate verdict. If any criterion fails, treat the run as failed,
keep the artifacts, and open a finding rather than re-running until green.

## Remaining work for P0.4

P0.4 is **not complete**; the 72-hour soak has **not been run**. In order:

1. **Patch the harness (code commit, not this docs commit).** Use
   `ctx.stats.backup_count` (or pass the sampler's own `backups` result) so
   the two-backup branch can actually fire; capture `end` at the last in-run
   sample; emit `rss_absolute_growth_kb` (warm → end), `rss_tail_delta_kb`,
   and the hourly means/slope; keep printing the legacy ratio for continuity.
   Alternatively, commit a small analysis script that applies the gate to
   `metrics.jsonl`, so the 72-hour verdict is reproducible instead of manual.
2. **Validate the revised gate and the plateau on a longer pre-soak.** A
   1–2 hour run at the intended rate, with the real `*/15` backup cron and
   `logs.maxDays`, should show a flat tail and the aux DB at steady state.
   This also verifies that the two-backup warm branch fires.
3. **Decide the 72-hour disk/log sizing** from the measured log growth (see
   the note above); keep the launcher's 50 GiB headroom and 50 req/s default,
   or size the volume up for 100 req/s.
4. **Run the 72-hour soak on a dedicated host**, archive all artifacts, and
   evaluate both the raw harness report and the revised gate. Only then can
   P0.4 be marked complete. The 300 s runs and the fixed-DB experiment are
   pre-flight evidence, not a substitute.

The 72-hour run is still the only remaining *action* for
[todo.md](../todo.md) P0.4; the RSS criterion is now explainable and has a
documented gate, but the wall-clock run itself remains a GA blocker.