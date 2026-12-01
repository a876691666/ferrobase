# Backup / restore and disaster-recovery drill — 2026-12-01

**Verdict: PASS — 72/72 checks.** A real dated drill against the prebuilt
release binary: a source instance was provisioned, backed up over HTTP, then
restored twice (offline clean directory and live API) with record, file,
schema and settings parity. Five failure drills were exercised on the restored
instance. The script lives at
[`tools/drills/backup-restore.mjs`](../../tools/drills/backup-restore.mjs)
and reproduces this record.

- **Date (UTC):** 2026-12-01T08:00:45Z (2026-12-01 16:00 Asia/Shanghai)
- **Host:** `Darwin 25.4.0 arm64` (macOS 25.4.0), local APFS scratch disk
- **Repo/binary:** `/Users/zhangjingshi/Documents/projects/ferrobase`,
  `target/release/ferrobase` (`ferrobase version 0.1.0`), **not rebuilt** for
  the drill
- **Scratch:** `/tmp/fb-drill`; ports **18200** (source) and **18201**
  (clean-dir / API-restored instance)
- **Command:** `node tools/drills/backup-restore.mjs` (exit 0, wall clock ≈ 2
  minutes, including a 35 s lock-hold and a 1-minute cron wait)
- **Tooling:** Node.js 22.23.0 (built-ins only: native `fetch`/`FormData`,
  `node:crypto` and a `node:zlib` ZIP reader), UnZip 6.00, sqlite3 3.51.0. The
  numbers below were re-measured with the Node port on 2026-12-01T08:00:45Z;
  backup sizes, hashes and crash row counts are time/ID-dependent and therefore
  differ from the earlier Bash/Python prototype run, which exercised the same
  fixture and checks.
- **Artifacts:** `/tmp/fb-drill/artifacts/` — `results.tsv` (72 rows),
  `backup.zip`, `summary.txt`, `environment.txt`, `backup_facts.txt`, every raw
  API response and the per-check results; server stderr in
  `/tmp/fb-drill/logs/`

The script is idempotent and self-cleaning: it wipes `/tmp/fb-drill`, refuses
to touch a non-ferrobase listener on either port, kills every server it starts
and removes the data directories at exit (evidence stays under `artifacts/`).

---

## 1. Provisioned fixture

| Item | Value |
|---|---|
| Superuser | `drill-superuser@example.com` |
| Base collection | `drill_items` (`pbc_1756439151`): `title` text required, `body` text, `file` file (max 1, 10 MiB), rules `""` |
| Auth collection | `drill_users` (password auth, identity = email) |
| Auth user | `drill-user@example.com` / `DrillUserPass123!` (`w5vl6vdgdpdm6mt`) |
| Records | 25 (`Record 01` … `Record 25`), two with an uploaded file |
| File 1 | `file1_bmncz8dipx.bin`, 56 B, sha256 `58bf4735…e351c5e` |
| File 2 | `file2_hli5e3kxev.bin`, 2048 B, sha256 `10fc3c51…a911a08` |
| Settings | `meta.appName = "Ferrobase DR Drill"`, `smtp.host = 127.0.0.1`, `smtp.port = 1`, `smtp.enabled = false` |

All 25 record ids (also in `artifacts/backup_facts.txt`):

```
faxbxya8u50j31q vs6cimz8ohnn7ao r9a9oxjgpjczfvg 6tkuwqhet2bbg3g pu3xzlshi8r05qa
cky6ipsp8ogqjko oc3ks1co8ufxrs5 lctcms11emn24e0 hwhw3cnfb5z3fs0 luaeezz6qihacil
7iczzaw3qrx4vzm bzrzx0obkivumhu n0rhg19t66ody20 z15hva8dfjdo6fd 7d5uep1xm0w45vn
l29fxirrzgoe5r7 3qru48enpypnzsq 2m0zkp315xj1ibe uh4lfwgzfx76xqw stbu4qrsy5nt1c3
4k2uknb250p2euz r6j27rs58lnyton q9s682l149456ri e5usyp5tbw3wsrw ok1cwnpubb4qe3p
```

File-bearing records: `Record 01` = `faxbxya8u50j31q` / `file1_bmncz8dipx.bin`,
`Record 02` = `vs6cimz8ohnn7ao` / `file2_hli5e3kxev.bin`.

## 2. Recorded backup fingerprint

```
POST /api/backups {"name":"drill_backup_20261201080047.zip"}   -> HTTP 204, 15 ms
GET  /api/backups                                              -> key, size 232207 B
GET  /api/backups/<key>?token=<file token>                     -> HTTP 200, 2 ms
sha256(backup.zip) = 73661655cfc173004f382973cff5d8c529fdbf98cb1c39a1268f47d457a0cc88
unzip -t backup.zip -> No errors detected in compressed data
```

Archive layout (as produced by `BackupManager`):

```
data.db
auxiliary.db
storage/pbc_1756439151/faxbxya8u50j31q/file1_bmncz8dipx.bin
storage/pbc_1756439151/faxbxya8u50j31q/file1_bmncz8dipx.bin.attrs
storage/pbc_1756439151/vs6cimz8ohnn7ao/file2_hli5e3kxev.bin
storage/pbc_1756439151/vs6cimz8ohnn7ao/file2_hli5e3kxev.bin.attrs
types.d.ts
```

Downloading a backup with only the superuser `Authorization` header returned
`403` during exploratory probing; the supported (and verified) path is a
short-lived **file token**:

```bash
FILE_TOKEN=$(curl -s -X POST http://127.0.0.1:18200/api/files/token \
  -H "Authorization: $SUPERUSER_TOKEN" \
  | node -e 'let s="";process.stdin.on("data",(d)=>{s+=d}).on("end",()=>console.log(JSON.parse(s).token))')
curl -s -o backup.zip "http://127.0.0.1:18200/api/backups/$KEY?token=$FILE_TOKEN"
```

## 3. Restore A — offline clean-directory restore

```bash
# stop the source server, then restore into a brand-new data directory
kill "$SOURCE_PID"; wait until 127.0.0.1:18200 stops accepting connections
mkdir -p /tmp/fb-drill/clean/pb_data
unzip -q /tmp/fb-drill/artifacts/backup.zip -d /tmp/fb-drill/clean/pb_data
target/release/ferrobase serve --dir /tmp/fb-drill/clean/pb_data --http 127.0.0.1:18201
```

Observed (source stopped 1 ms; extraction 17 ms; healthy 309 ms):

```
[PASS] clean/superuser-login      auth-with-password 200, token 223 bytes
[PASS] clean/collection-schema    collection match: id=pbc_1756439151 name=drill_items fields=4
[PASS] clean/record-count         25
[PASS] clean/records-exact        records match: 25 rows, identical ids/fields
[PASS] clean/file-bytes           2 files byte-identical (sha256)
[PASS] clean/settings             settings match: meta.appName='Ferrobase DR Drill', smtp.host='127.0.0.1', smtp.port=1, smtp.enabled=False, backups.s3.enabled=False
[PASS] clean/auth-user-login      drill_users auth-with-password 200
```

`clean/records-exact` compares `id`, `collectionId`, `title`, `body` and `file`
for all 25 rows under `sort=title` (compared in-process by
`tools/drills/backup-restore.mjs` against `artifacts/source_records.json`); the
schema check compares `id`, `name`, `type`, all rules, indexes and field
definitions. File bytes are downloaded from `/api/files/{collection}/{record}/{file}`
and hashed: both match the provisioning-time sha256.

## 4. Restore B — live API restore on a second clean instance

A fresh data directory was bootstrapped with a *different* superuser
(`bootstrap-only@example.com`), then the archive was uploaded and restored:

```bash
curl -s -X POST http://127.0.0.1:18201/api/backups/upload \
  -H "Authorization: $BOOTSTRAP_TOKEN" \
  -F "backup=@/tmp/fb-drill/artifacts/backup.zip;filename=drill_api_restore.zip"   # 204, 6 ms
curl -s -X POST http://127.0.0.1:18201/api/backups/drill_api_restore.zip/restore \
  -H "Authorization: $BOOTSTRAP_TOKEN"                                            # 204, 4 ms
```

After `POST .../restore` the process stages, quiesces, swaps and re-execs; the
drill polls a **data-backed** endpoint (login + record count), not just
`/api/health`:

```
[PASS] api-restore/serving-restored-data  source superuser + 25 records visible after 1315ms
[PASS] api/superuser-login                auth-with-password 200, token 223 bytes
[PASS] api/collection-schema              collection match: id=pbc_1756439151 name=drill_items fields=4
[PASS] api/record-count                   25
[PASS] api/records-exact                  records match: 25 rows, identical ids/fields
[PASS] api/file-bytes                     2 files byte-identical (sha256)
[PASS] api/settings                       settings match: meta.appName='Ferrobase DR Drill', smtp.host='127.0.0.1', smtp.port=1, smtp.enabled=False, backups.s3.enabled=False
[PASS] api/auth-user-login                drill_users auth-with-password 200
[PASS] api-restore/bootstrap-replaced     pre-restore superuser now rejected (HTTP 400)
```

The bootstrap superuser rejection proves the whole `pb_data` tree was replaced
rather than merged. Upload uses multipart field `backup` and the uploaded file
name becomes the backup key (valid lowercase `.zip`, per
`is_valid_api_backup_name`).

## 5. Failure drills

| # | Drill | Observed result |
|---|---|---|
| 5a | `kill -9` mid-write, restart | 197,792 B of WAL replayed; 46 committed rows present, 0 duplicate ids; `PRAGMA integrity_check=ok`; API write after restart `200` |
| 5b | SQLite lock contention | competing `sqlite3 BEGIN IMMEDIATE` held the lock; API write returned `400` after 31,024 ms (`Failed to create record.`); log showed `database is locked`; post-release write `200` |
| 5c | Truncated archive restore | upload `204`, restore `204`, background `ERROR Failed to restore backup … Could not find EOCD`; live records, `data.db` sha256, and a live file sha256 unchanged; no staging directory left |
| 5d | S3 outage (closed port) | manual backup `400 {"message":"Failed to create backup."}` and `WARN … dial tcp 127.0.0.1:1: connect: connection refused`; S3 secret absent from log; after disabling S3 a local backup succeeds `204` |
| 5e | SMTP outage (127.0.0.1:1) | password-reset returns `204` for known and unknown emails; `WARN failed to send password reset email error=dial tcp 127.0.0.1:1: connect: connection refused`; no SMTP/user/superuser password in the log or response |

### 5a. Process crash and WAL recovery

```bash
# writer loop POSTing records, then:
kill -9 89036
sqlite3 /tmp/fb-drill/api/pb_data/data.db 'PRAGMA integrity_check;'  # ok
sqlite3 /tmp/fb-drill/api/pb_data/data.db 'select count(*) from drill_items;'  # 46
target/release/ferrobase serve --dir /tmp/fb-drill/api/pb_data --http 127.0.0.1:18201
```

```
post-crash: wal=197792B rows=46 dupes=0 integrity=ok
[PASS] crash/records-durable        before=25 after=46 wal=197792B
[PASS] crash/integrity-check        PRAGMA integrity_check=ok with 197792B of WAL replayed
[PASS] crash/no-duplicate-ids       0
[PASS] crash/writable-after-restart HTTP 200
```

The on-disk count after the kill (46) matched the API count after restart (46):
every row that had reached the database survived, with no duplicates or partial
records. The count grew from 25 to 46 because the writer loop committed 21
records before the process died.

### 5b. SQLite lock contention

```bash
( echo "BEGIN IMMEDIATE;"; echo "UPDATE drill_items SET body=body WHERE rowid=1;"; \
  sleep 35; echo "COMMIT;" ) | sqlite3 /tmp/fb-drill/api/pb_data/data.db &
# probe confirmed the lock: sqlite3 -cmd ".timeout 0" ... "BEGIN IMMEDIATE; ROLLBACK;" -> database is locked
curl -s -o /tmp/body -w '%{http_code} %{time_total}\n' -X POST .../drill_items/records ...
```

```
API write under lock: HTTP 400 after 31024ms body={"data":{},"message":"Failed to create record.","status":400}
WARN create record failed error=sqlite error: database is locked
[PASS] lock/recovery-write HTTP 200
```

The write waited out SQLite's 30 s busy-retry budget, then failed cleanly; after
the competing transaction released, the next write succeeded with no restart.

### 5c. Interrupted / corrupt restore (no partial swap)

```bash
node -e 'const fs=require("node:fs");const d=fs.readFileSync("backup.zip");fs.writeFileSync("truncated.zip",d.subarray(0,Math.floor(d.length/2)))'
# upload truncated.zip as drill_corrupt_restore.zip, then POST .../restore
```

```
truncated 232207 -> 116103 bytes
truncated upload: HTTP 204
ERROR Failed to restore backup backup=drill_corrupt_restore.zip error=zip error: invalid Zip archive: Could not find EOCD
[PASS] corrupt/live-records-intact     48
[PASS] corrupt/live-db-unmodified      f496e963a2f74385aa16e7d77419f85e61fbbc5f7e9f296e709c592693e6e071
[PASS] corrupt/live-file-unmodified    10fc3c51…a911a08
[PASS] corrupt/no-partial-swap         0
[PASS] corrupt/server-alive            HTTP 200
```

The handler answers `204` before the background stage (so a bad archive cannot
kill the process); staging rejects the truncated zip, and the live data
directory is untouched.

### 5d. S3 outage

```bash
PATCH /api/settings {"backups":{"s3":{"enabled":true,...,"endpoint":"http://127.0.0.1:1",...}}}
POST  /api/backups {"name":"drill_s3_outage.zip"}
```

```
manual backup with S3 endpoint closed: HTTP 400 body={"data":{},"message":"Failed to create backup.","status":400}
WARN create backup failed error=sqlite error: backup storage error: Put "http://127.0.0.1:1/drill-bucket/drill_s3_outage.zip": dial tcp 127.0.0.1:1: connect: connection refused
[PASS] s3/no-secret-in-log
[PASS] s3/local-backup-recovers HTTP 204   # after {"backups":{"s3":{"enabled":false}}}
```

With S3 enabled the archive is uploaded to the bucket; a failed upload fails the
backup request with a surfaced error (no silent success). Disabling S3 restores
the local path immediately.

### 5e. SMTP outage

```bash
PATCH /api/settings {"smtp":{"enabled":true,"host":"127.0.0.1","port":1,"username":"drill-smtp-user","password":"smtp-secret-DO-NOT-LEAK"}}
POST  /api/collections/drill_users/request-password-reset {"email":"drill-user@example.com"}
```

```
[PASS] smtp/password-reset-accepted   HTTP 204 (empty body)
[PASS] smtp/unknown-email-same-204    HTTP 204 (no account enumeration)
WARN failed to send password reset email error=dial tcp 127.0.0.1:1: connect: connection refused
[PASS] smtp/no-secret-leak            SMTP password, user password and superuser password absent from the error log
```

The client contract stays a sanitized `204`; the transport error appears only in
the server log, without credentials.

## 6. Timings and RPO / RTO

| Metric | Measured |
|---|---|
| Backup create (`POST /api/backups`, 232 KB archive) | **15 ms** |
| Backup download (`GET /api/backups/{key}?token=…`) | 2 ms |
| Clean-dir restore, end to end (stop → verified) | **499 ms** |
| — stop source | 1 ms |
| — `unzip` into new data dir | 17 ms |
| — start → `/api/health` | 309 ms |
| — schema/records/files/settings/auth verification | 171 ms |
| API restore upload | 6 ms |
| API restore `204` response | 4 ms |
| API restore, end to end (restore → verified data) | **1,315 ms** |
| Cron auto-backup observed after enabling `* * * * *` | 30 s (fired at the next minute) |

**RPO.** RPO is the `backups.cron` interval plus the time for the archive to
reach its off-host location. With `* * * * *` the drill observed a valid
`@auto_pb_backup_ferrobase_dr_drill_20261201080200.zip` on the next minute
(RPO ≤ 60 s + ~0.1 s archive build). With the documented example
`0 3 * * *`, RPO ≤ 24 h; a 15-minute cron gives RPO ≤ 15 min. The guarantee
depends on the archive actually leaving the host: with `backups.s3.enabled` a
failed upload fails the backup (drill 5d), so an unavailable bucket directly
extends RPO.

**RTO.** For this 232 KB / 25-record / 2-file dataset, a local clean-directory
restore is ~0.5 s and a live API restore ~1.3 s, dominated by process startup
and verification, not data copying. A production RTO must also budget for host
provisioning, getting the archive onto the host, and a larger `unzip` +
SQLite open; rehearse with a production-sized archive. No off-host/S3 download
was measured (only a closed-port S3 failure was simulated), so cross-host RTO
is **not** covered by this drill.

## 7. Recovery commands (as verified)

Offline, into a clean directory:

```bash
systemctl stop ferrobase
cd /var/lib/ferrobase
mv pb_data pb_data.before-restore
mkdir -m 0700 pb_data
unzip -t /path/to/pb_backup_acme_20260101000000.zip
unzip -q /path/to/pb_backup_acme_20260101000000.zip -d pb_data
chown -R ferrobase:ferrobase pb_data
systemctl start ferrobase
curl -fsS http://127.0.0.1:8090/api/health
# log in with a superuser, then verify the collection schema, record count,
# one file sha256 and the settings before deleting pb_data.before-restore
```

Live, over the API:

```bash
curl -s -o /dev/null -w '%{http_code}\n' -X POST http://127.0.0.1:8090/api/backups/upload \
  -H "Authorization: $SUPERUSER_TOKEN" \
  -F "backup=@pb_backup_acme_20260101000000.zip;filename=drill_api_restore.zip"
curl -s -o /dev/null -w '%{http_code}\n' -X POST \
  http://127.0.0.1:8090/api/backups/drill_api_restore.zip/restore \
  -H "Authorization: $SUPERUSER_TOKEN"
# both answer 204; then poll an authenticated data endpoint until the expected
# collection/record count is visible (health alone is answered by the old process)
```

The same recipes are documented in
[`docs/production.md` §4](../production.md#4-backups). The archive's top level is
the content of `pb_data` (`data.db`, `auxiliary.db`, `storage/`, `types.d.ts`);
never extract it into a nested `pb_data/pb_data`.

## 8. Known limitations / residual gaps

- **Not physically simulated:** power loss, filesystem/fsync loss, disk-full,
  kernel panic, and network partitions. `kill -9` is a process crash; SQLite WAL
  recovery on a power-cut disk was not exercised.
- **Scale:** one local host, APFS, a 232 KB archive, 25 records and 2 files.
  The measured absolute RTO does not extrapolate to GB/TB archives or slow
  disks; only the component breakdown is indicative.
- **Off-host restore:** the S3 path was tested only against a closed port
  (failure mode). No real S3/MinIO download, signature, retention or restore
  was performed (P0.3 remains open).
- **SMTP:** only connection-refused; no STARTTLS/AUTH, relay rejection, bounce
  or rate-limit behavior.
- **Cron:** one run of a 1-minute cron; overlapping runs, missed ticks during a
  long backup, and `cronMaxKeep` pruning under many archives were not tested.
- **Corruption coverage:** truncated ZIP only. A structurally valid archive with
  a corrupt `data.db`, zip-slip paths, or an archive missing `data.db` were not
  exercised (the stage/extract code covers them, but this drill did not).
- **Encryption:** `--encryptionEnv` (encrypted settings) was not used; settings
  were plaintext. An encrypted deployment should add a restore check for a wrong
  key.
- **Cross-engine:** this is Ferrobase→Ferrobase. Restoring a Ferrobase archive
  into PocketBase is a known blocker (`_migrations` is empty; see
  [ops.md](ops.md) B1) and was out of scope.
- **Platform:** macOS only. Windows refuses live restore by design; Linux was
  not run for this record.
- **Download auth:** backup download must use a file token from
  `POST /api/files/token`; the Authorization header alone is rejected (403).
- **Public rules:** the fixture collections are public (`""` rules), so file
  downloads do not exercise rule-protected access.

## 9. Reproduce

```bash
cd /Users/zhangjingshi/Documents/projects/ferrobase
node tools/drills/backup-restore.mjs        # exit 0; ~2 min; uses ports 18200/18201
cat /tmp/fb-drill/artifacts/results.tsv      # 72 PASS rows
cat /tmp/fb-drill/artifacts/summary.txt      # keys, hashes, timings
```

Requirements: Node.js 22 (built-ins only) and a prebuilt
`target/release/ferrobase` (the drill never builds). `unzip` and `sqlite3` are
optional: the archive is still extracted and CRC-checked by the drill's Node
`zlib` reader, and the WAL/lock probes are marked `UNVERIFIED` when `sqlite3`
is absent. The drill refuses to run if either drill port is held by a
non-ferrobase process; stale ferrobase listeners from an interrupted run are
killed. Evidence is kept; data directories are deleted at exit. `--smoke` runs
every drill except the 1-minute scheduled-backup wait.