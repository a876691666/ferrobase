# Ferrobase vs PocketBase v0.42.3 — admin / settings / ops audit

Worktree: `/tmp/fb-audit-admin` (branch `lane/audit-admin`, base `f3155c8`)
Product code was **not modified**; this report is the only added file.

- Go oracle: `/Users/zhangjingshi/Documents/projects/ferrobase/target/oracle/pocketbase-go`
  (built from PocketBase checkout `022d53e`, `git describe` = `v0.42.3-1-g022d53e`)
- Rust: `/Users/zhangjingshi/Documents/projects/ferrobase/target/debug/ferrobase` (0.1.0, `compat="0.42.3"`)
- Live probes only. Default pair: Go `:19092`, Rust `:19093`, production mode, fresh data dirs,
  shared `--publicDir=/tmp/fb-admin-audit/public`. Additional isolated pairs were used for dev mode,
  logs, superuser IPs and restore/backup interop.
- Chromium (Playwright 1.65 + cached Chromium 1234) used for the admin-UI walk. Screenshots and raw
  probe artifacts are in `/tmp/fb-admin-audit/` (`ui-*.png`, `patch_probe2.out`, `logs_probe.py`, ...).

> **Post-branding note (2026-12-01):** this report predates the Ferrobase
> dashboard rebrand. The `/_/` asset-byte findings below (including
> "97/97 files byte-identical") describe the pre-branding v0.42.3 copy; the
> shipped dashboard is now branded and intentionally not byte-identical. See
> [../branding.md](../branding.md).

## Verdict

**Not drop-in for the audited surfaces yet.** The dashboard renders and most admin forms work, but
three blockers and several major contract gaps remain:

| # | Severity | Finding |
|---|---|---|
| B1 | **Blocker** | Settings validation is largely missing. A `PATCH /api/settings` with an invalid `superuserIPs` entry is accepted and immediately locks out **all** superuser API access (403) until the setting is cleared by CLI/DB. 30+ other invalid values that Go rejects are also persisted (blank app name/URL, invalid SMTP host/auth method, negative log sizes, empty rate-limit rules, conflicting rule labels, invalid excluded IPs, ...). |
| B2 | **Blocker** | Superuser backup download is broken in the real admin UI. Rust requires `Authorization` and ignores `?token=`; the shipped UI calls `GET /api/backups/{key}?token=<fileToken>` with no header, gets 401 JSON, and the browser download event is `undefined.json`, not the `.zip`. |
| B3 | **Blocker** | Data-directory interoperability is one-way. A Ferrobase-created `pb_data` has an **empty `_migrations` table**, so the PocketBase binary refuses to boot it (`failed to apply migration 1640988000_init.go ... table _params already exists`). Restoring a Ferrobase backup into PocketBase returns `204`, then the server dies after restart (health `000`). |
| M1 | Major | `PATCH /api/settings` accepts invalid values for `meta`, `logs`, `smtp`, `backups.cronMaxKeep`, `batch`, `rateLimits` and `superuserIPs`; only `backups.cron` and both S3 objects are validated (`crates/ferrobase-core/src/settings.rs` comment admits this). |
| M2 | Major | `/api/logs` list contract differs: `skipTotal=1` ignored; unknown `sort` field returns 200 instead of 400; `perPage=0` returns 1 instead of PB's 30; `perPage>500` is capped at 500 while Go honours it; non-numeric `page`/`perPage` silently default instead of 400; log `details` are nested `{code,message}` objects instead of Go's flattened `{field: "message"}` strings and raw non-validation error details are lost. |
| M3 | Major | Log retention is not applied when settings change. Go's settings-update hook deletes `created <= now-maxDays OR level < minLevel` immediately (and VACUUMs on `maxDays=0`); Rust only applies the new values to future writes until the 6-hourly cleanup runs. Setting `maxDays=0` leaves existing rows visible. |
| M4 | Major | With a `publicDir` containing `index.html`, Go answers **unmatched GET `/api/*` paths** with the public SPA index (200 HTML); Rust always returns the 404 JSON envelope. Default `publicDir` also differs: Go = executable-relative `../pb_public`, Rust = `<data-dir>/pb_public`. |
| M5 | Major | Backup archives are not layout-identical: Go includes `types.d.ts` in the zip and writes local `.attrs` sidecars; Rust never creates `types.d.ts` and writes no `.attrs`. Zip entry timestamps are local time in Go, UTC in Rust. |
| m1 | Minor | `/_/` static validators: Rust adds `ETag`/`Last-Modified` and answers conditional requests with `304`; Go has neither and answers `200`. Rust does not implement multi-range requests (Go: `206 multipart/byteranges`; Rust: `200` full body). |
| m2 | Minor | Path normalisation: `/_//` and `//_/` are 307-redirected by Go; Rust serves 200/404. |
| m3 | Minor | `.md` assets are `text/plain` from Go and `text/markdown` from Rust; gzip streams are both valid but byte-different (JS asset 168,898 vs 162,731 bytes). |
| m4 | Minor | Backup download with an `Authorization` header but unknown key: Go 404 `"The requested resource wasn't found."`; Rust 404 `"Not Found."`. Go rejects header-only download with 403; Rust accepts it (query token ignored). |
| m5 | Minor | Settings body/typing strictness: PATCH with `Content-Type: text/plain` (or no content type) is 400 in Go and 200 in Rust; empty body is 200 no-op in Go and 400 in Rust; `smtp.port=70000` is 200 in Go and 400 in Rust; negative ints that Go reports as field errors are generic "loading the submitted data" 400s in Rust. |
| m6 | Minor | SMTP/S3 test raw error tails differ (connection refused wording, Go AWS SDK host resolution vs Rust "invalid S3 URL"). |
| m7 | Minor | Missing/wrong `encryptionEnv` key: both continue with defaults and health 200, but log text differs (`invalid settings db data or missing encryption key ""` vs `Error: ...`; `cipher: message authentication failed` vs `settings encryption error: failed to decrypt settings: wrong encryption key or corrupted data`). |

## Surface matrix

| Surface | Result | Notes |
|---|---|---|
| `/_/` asset bytes | **PASS** | 97/97 files byte-identical (decoded). 3 `README.md` content-type mismatches only. |
| `/_/` route indexes/redirects | **PASS with minor diffs** | `/_/`, `/_`, `/_/index.html`, `/` 404, missing asset 404, nested 404, traversal 404 all match. Double-slash normalisation differs (m2). |
| `/_/` caching, production | **PASS** | Assets: `Cache-Control: max-age=1209600, stale-while-revalidate=86400`; index: none; dev mode: none — both. |
| `/_/` 304 / ranges | **FAIL (minor)** | Rust adds validators and 304; multi-range unsupported (m1). |
| SPA fallback / public dir | **FAIL (major)** | Unknown `/api/*` served as public index by Go; default dirs differ (M4). |
| Settings GET (9 keys) | **PASS** | Byte-equivalent JSON incl. redaction of `smtp.password`, `s3.secret`, `backups.s3.secret`; secrets absent when empty and after being set. |
| Settings PATCH merge/persist | **PASS for valid input** | Nested JSON merge matches; `_params` plain JSON semantically equal; reload after restart works. |
| Settings validation | **FAIL (blocker)** | 30+ branches missing; see table below. |
| `encryptionEnv` | **PASS (positive)** | Go can decrypt Rust-written AES-256-GCM settings and vice versa (verified by transplanting the `_params.value` into a Go-created DB). Round-trip both ways. |
| `test/email` envelopes | **PASS** | Required/template/collection validation envelopes identical; disabled SMTP returns 204 in both. Raw SMTP error tail differs (m6). |
| `test/s3` envelopes | **PASS** | Missing/invalid filesystem and disabled-filesystem raw error identical (`S3 storage filesystem is not enabled.`). Live-connection raw error tail differs (m6). |
| Auth provider configs (collections) | **PASS (observable)** | Collection edit modal "Options" tab renders identically: Identity/Password, OAuth2, OTP, MFA toggles, mail templates, token options. No console/network errors. OAuth2 flow itself not exercised. |
| Rate limits | **PASS** | Enabled rule yields 200/200/429 with identical envelope; `excludedIPs` bypass works; audience/sorting code paths present. |
| Batch settings | **PASS** | Disabled 403, `maxRequests` validation, transaction failure and `maxBodySize` 413 all identical. |
| Trusted proxy | **PASS** | `X-Forwarded-For` rightmost/leftmost resolution matches (`userIP`, `remoteIP` in logs). |
| Superuser IPs | **FAIL (blocker)** | Valid exact IP/CIDR enforcement matches; invalid values accepted by Rust cause permanent lockout (B1). |
| Logs list/view/stats/truncate | **PASS core / FAIL edge** | 200/200/204/204 and basic filters/stats/truncate match; `skipTotal`, sort validation, pagination coercion and details shape differ (M2). |
| Logs retention | **FAIL (major)** | Save-time purge semantics missing (M3). |
| Backups local list/create/delete/upload | **PASS** | Auto naming matches when `meta.appName` is valid; name regex, duplicate, upload MIME/duplicate envelopes identical. |
| Backups download | **FAIL (blocker)** | Query file-token path broken; UI downloads `undefined.json` (B2). |
| Backups restore validation | **PASS** | Unknown/traversal key 400 `Missing or invalid backup file.`; restore returns 204. Cross-implementation restore is broken by B3. |
| Backups S3 | **PASS envelopes / FAIL raw** | Unreachable endpoint yields same 400 prefix + raw text; detail differs (m6). |
| Cron API | **PASS** | Default jobs, ids, expressions, order, unknown-id 404 and run 204 exactly identical. |
| Cron expression validation | **PASS** | 5-field, macros, 6-field rejection, ranges, `cronMaxKeep` `required`/`min` match Go. Only negative `cronMaxKeep` envelope differs (generic 400). |
| Auto-backup scheduling | **PASS** | `* * * * *` produced `@auto_pb_backup_<app>_<ts>.zip` on both at minute boundaries; `cronMaxKeep=2` retained exactly 2 on both. |
| Admin UI walk | **PARTIAL** | Login, collections, records, settings tabs, logs, backups list/create, crons, collection Options all render with zero console/page errors and identical controls. Backup download fails (B2); invalid settings can be saved silently because the API accepts them. |
| Data dir / restore interop | **FAIL (blocker)** | Go → Rust works; Rust → Go fails at bootstrap (B3). Encryption does not change this. |

## Settings validation gap (exact probes)

All rows are `PATCH /api/settings` with a superuser token; Go = oracle. Bodies are absolute values below.

| Payload | Go | Ferrobase |
|---|---|---|
| `{"meta":{"appName":""}}` | 400 `validation_required` | **200 (persisted)** |
| `{"meta":{"appName":"a"*256}}` | 400 `length_out_of_range` | **200** |
| `{"meta":{"appURL":""}}` | 400 `validation_required` | **200** |
| `{"meta":{"appURL":"foo/bar"}}` | 400 `validation_is_url` | **200** |
| `{"meta":{"accentColor":"red"}}` / `"#GGGGGG"` | 400 length / hex | **200** |
| `{"meta":{"senderAddress":"nope"}}` / `{"senderName":""}` | 400 email / required | **200** |
| `{"logs":{"maxDataSize":-1}}` / `9007199254740992` | 400 min / max | **200** |
| `{"logs":{"maxDays":-1}}` / `9007199254740992` | 400 min / max (field) | **200** / 400 empty `data` |
| `{"smtp":{"enabled":true,"host":"","port":0}}` | 400 host+port required | **200** |
| `{"smtp":{"authMethod":"CRAM-MD5"}}` / `"plain"` | 400 `validation_in_invalid` | **200** |
| `{"smtp":{"host":"bad host"}}` / `{"localName":"bad host"}` | 400 `validation_is_host` | **200** |
| `{"smtp":{"port":-1}}` / `70000` | 400 field / **200** | 400 generic / **400 generic** |
| `{"backups":{"cron":"* * * * *","cronMaxKeep":0}}` | 400 `validation_required` | **200** |
| `{"backups":{"cronMaxKeep":-1}}` | 400 `min` | 400 generic |
| `{"batch":{"enabled":true,"maxRequests":0,"timeout":0}}` | 400 required ×2 | **200** |
| `{"batch":{"timeout":-1}}` / `{"maxBodySize":-1}` | 400 min | **200** |
| `{"batch":{"maxRequests":-1}}` | 400 min | 400 generic |
| `{"rateLimits":{"enabled":true,"rules":[]}}` | 400 `validation_required` | **200** |
| bad rule label / duplicate-conflicting labels | 400 `match` / `conflicting_rate_limit_rule` | **200** |
| rule `duration:0` / `maxRequests:0` / `audience:"bad"` | 400 required / required / in | **200** |
| `{"rateLimits":{"excludedIPs":["bad"]}}` | 400 `validation_invlaid_ip_or_subnet` | **200** |
| `{"rateLimits":{"rules":null}}` | **200** (null → `[]`) | 400 generic |
| `{"superuserIPs":["bad"]}` / `["10.0.0.0/33"]` | 400 IP/CIDR | **200** |
| `{"smtp":null}` / empty body / `null` body | **200** no-op | 400 generic |
| `PATCH` with `Content-Type: text/plain` | 400 loading data | **200** |

Control tests that **passed**: `{"unknown":123}`, `{"meta":{"hideControls":true}}`, `{"superuserIPs":["1.2.3.4","10.0.0.0/8"]}`, `{"trustedProxy":{"headers":["X-Forwarded-For"]}}`, `{"s3":{...enabled...}}`, `{"backups":{"cron":"bad"}}`, S3 disabled/invalid endpoint, empty rate-limit `excludedIPs`, valid no-op `{}`.

## Exact repros

1. **Invalid IP locks the superuser out (B1)**
   ```bash
   T=$(curl -s -X POST http://127.0.0.1:19093/api/collections/_superusers/auth-with-password \
        -H 'Content-Type: application/json' \
        -d '{"identity":"admin@audit.local","password":"Passw0rd123!"}' | jq -r .token)
   curl -s -X PATCH -H "Authorization: $T" -H 'Content-Type: application/json' \
        -d '{"superuserIPs":["bad"]}' http://127.0.0.1:19093/api/settings   # 200
   curl -s -o /dev/null -w '%{http_code}\n' -H "Authorization: $T" \
        http://127.0.0.1:19093/api/settings                                # 403 forever
   # recovery: ./target/debug/ferrobase superuser ips --dir <dir>
   ```
   Same payload against Go is `400` and the whitelist stays empty.

2. **Backup download (B2)**
   ```bash
   FT=$(curl -s -X POST -H "Authorization: $T" http://127.0.0.1:19093/api/files/token | jq -r .token)
   curl -s -o /dev/null -w '%{http_code}\n' "http://127.0.0.1:19093/api/backups/manual_acme.zip?token=$FT"  # 401
   curl -s -o /dev/null -w '%{http_code}\n' "http://127.0.0.1:19092/api/backups/manual_acme.zip?token=$FT"  # 200 (Go)
   ```
   Playwright, Rust UI → Download on `manual_acme.zip`: download event `undefined.json`, no zip.
   With `Authorization:` and no query token Rust returns the zip (Go: 403).

3. **Restore a Ferrobase backup into PocketBase (B3)**
   ```bash
   # fresh Go dir + backup made by Ferrobase; then:
   curl -X POST -H "Authorization: $GO_T" http://127.0.0.1:19102/api/backups/rustsrc.zip/restore   # 204
   sleep 3; curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:19102/api/health             # 000
   # log: failed to apply migration 1640988000_init.go:
   #      _params exec error: SQL logic error: table `_params` already exists (1)
   # reverse direction (Go backup -> Ferrobase) works, files_restored=3
   ```
   Root cause: Ferrobase bootstrap never inserts the PocketBase baseline rows into `_migrations`.

4. **Logs list edge contract (M2)**
   ```bash
   GET /api/logs?perPage=1&skipTotal=1
   # Go:  {"totalItems":-1,"totalPages":-1}
   # Rust:{"totalItems":N,"totalPages":N}
   GET /api/logs?perPage=1&sort=nope        # Go 400, Rust 200
   GET /api/logs?perPage=0                  # Go perPage=30, Rust perPage=1
   GET /api/logs?perPage=1000               # Go perPage=1000, Rust perPage=500
   GET /api/logs?perPage=abc                # Go 400, Rust 200 default
   ```
   `details`: Go `{"identity":"cannot be blank"}` (and a raw string for filter parse errors);
   Rust `{"identity":{"code":"validation_required","message":"Cannot be blank."}}` / `null`.

5. **Log retention on save (M3)**
   ```bash
   PATCH /api/settings {"logs":{"minLevel":8}}
   # Go: existing level-0 rows deleted immediately (source: core/base.go OnSettingsUpdateRequest)
   # Rust: rows remain; only new level-0 writes are skipped
   PATCH /api/settings {"logs":{"maxDays":0}}
   # Go: all rows deleted + VACUUM; Rust: rows remain, new writes disabled
   ```

6. **Static validators / ranges (m1/m2)**
   ```bash
   ET=$(curl -sD- -o/dev/null http://127.0.0.1:19093/_/assets/index-C2y6DcSI.js | grep -i ^etag | cut -d' ' -f2)
   curl -s -o /dev/null -w '%{http_code}\n' -H "If-None-Match: $ET" \
        http://127.0.0.1:19093/_/assets/index-C2y6DcSI.js   # 304
   # same request to Go: 200 (Go sends no ETag/Last-Modified)
   curl -s -o /dev/null -w '%{http_code}\n' -H 'Range: bytes=0-9,20-29' \
        http://127.0.0.1:19093/_/assets/index-C2y6DcSI.js   # 200 (Go: 206 multipart)
   curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:19093/_//   # 200 (Go: 307 /_/)
   ```

7. **Public-dir SPA catches unknown API paths (M4)**
   ```bash
   # start both with --publicDir=<dir containing index.html>
   curl -s -w ' [%{http_code}]\n' http://127.0.0.1:19092/api/nope   # 200 PUBLIC INDEX
   curl -s -w ' [%{http_code}]\n' http://127.0.0.1:19093/api/nope   # 404 {"message":"File not found."}
   ```
   Without any `publicDir`, both return the 404 envelope (the direction the baseline tests covered).

## Backups details

- `POST /api/backups` (no body / `{"name":""}`) → auto name. Go:
  `pb_backup_audit_app_20261130123536.zip`; Rust with the same `meta.appName`:
  `pb_backup_acme_20261130123557.zip` (matches once `appName` is valid). With the invalid empty
  `appName` Rust accepted earlier, Rust emitted `pb_backup__20261130123536.zip`.
- Name regex/duplicate/upload MIME/duplicate errors are byte-identical.
- Local `.attrs`: Go writes `<key>.zip.attrs`; Rust does not. Go can still list/download a Rust-made
  zip copied into its backups dir (verified), so this is cosmetic for Go, but it is a dir-layout difference.
- Zip content: Go = `data.db`, `auxiliary.db`, `types.d.ts`; Rust = `data.db`, `auxiliary.db` only.
  Ferrobase has no `types.d.ts` generator at all (`grep types.d.ts crates` finds no producer).
- Restore of a Go backup by Ferrobase works and restores `types.d.ts` too (`files_restored=3`).
- Concurrent restore: two simultaneous `POST .../restore` both returned `204` against Go (the busy
  flag is set after the 1 s optimistic delay), so the busy-slot protection could not be exercised as a
  divergence; not counted as a finding.

## Cron details

- `GET /api/crons` is byte-identical: `__pbDBOptimize__ 0 0 * * *`, `__pbMFACleanup__ 0 * * * *`,
  `__pbOTPCleanup__ 0 * * * *`, `__pbLogsCleanup__ 0 */6 * * *`, conditional `__pbAutoBackup__`.
- `POST /api/crons/nope` → 404 `Missing or invalid cron job.` both; known job → 204 both.
- Auto backup ran every minute on both and `cronMaxKeep=2` retained exactly 2 auto backups.
- Cron expression matrix (`""`, `* * * * *`, `*/5 ...`, 6 segments, `@daily`, `@every 1m`, bad,
  out-of-range minute, impossible date, doubled spaces) is identical except negative `cronMaxKeep`
  (generic 400 without field data in Rust).

## Stored-but-never-used assessment (requested harshness)

No settings field is literally dead: all nine top-level groups are read somewhere. The real problem is
the inverse — **fields are stored without PocketBase validation and then consumed**:

- `meta.appName` / `appURL` feed backup filenames, mail placeholders and OAuth2 redirects; blank/invalid
  values are persisted and propagate (`pb_backup__...`, malformed mail links).
- `logs.minLevel` / `maxDays` are used for write filtering and the 6-hourly cleanup, but their
  **save-time purge** semantics are missing (M3), so the field looks applied while existing data ignores it.
- `rateLimits.rules` accept labels that can never match (`bad label!`) or duplicate/conflicting rules;
  `find_rule` then silently never fires, so rate limiting can be “enabled” yet ineffective.
- `superuserIPs` accepts unparsable entries; the enforcement path then rejects every request — a
  stored-but-unusable value that bricks access rather than being rejected.
- `smtp.authMethod`/`host`/`localName` are consumed by the mailer, but only when enabled; invalid values
  are accepted while disabled and then fail at send time.
- `batch.timeout`/`maxBodySize`/`maxRequests` are genuinely enforced (verified 413/validation), so not dead.
- `trustedProxy.headers`, `rateLimits.excludedIPs`, `s3.*` (files and backups), `meta.accentColor` and
  `meta.hideControls` (consumed by the reused dashboard JS) are all actually used.

## Test-integrity observations

- `scripts/compat/oracle.sh` reports **140/140**, but `tests/compat/cases/93_settings_validation.json`
  explicitly covers only `backups.cron`, both S3 objects, redaction and `test/s3`. None of the 30+
  failing `meta`/`logs`/`smtp`/`batch`/`rateLimits`/`superuserIPs` branches is a case.
- `91_backups.json` covers list/create/delete/upload/restore-validation but has **no backup download
  case with `?token=`**, which is exactly the UI regression (B2).
- `97_logs.json` claims “full request-log entries … full filter DSL … level sorting … truncate”, but
  does not cover `skipTotal`, invalid `sort`, `perPage=0`/`>500`, `details` shape, or retention-on-save.
- The Rust Playwright suite (`tests/playwright`, 15 tests) is **Rust-only** (no oracle) and its backup
  test creates/lists/deletes but never clicks Download; its settings test only saves a valid app name.
  So a green 15/15 is compatible with both B2 and M1.
- `crates/ferrobase-core/src/settings.rs` documents the intentional limitation (“Mirrors the rules
  that a PATCH /api/settings can realistically break: backups.cron and the two S3 configs”), while
  `docs/compat-matrix.md` claims Settings parity generally — the docs overstate the verified scope.
- `docs/compat-matrix.md` claims “same `pb_data` directory” and “Admin UI byte-identical”; the audit
  shows the data-dir claim fails in the Rust→Go direction and the asset claim is only true for decoded
  bodies (validators/multi-range/gzip differ).
- Positive integrity notes: encryption cross-read/write really is Go-compatible, cron API/scheduling is
  genuinely byte/behaviour-identical, and the asset tree is 97/97 byte-identical — those are credible.

## Subarea scores (0–100 compatibility confidence)

| Subarea | Score | Basis |
|---|---:|---|
| `/_/` assets + static serving | **80** | 97/97 bodies identical, prod/dev cache and redirects match; loses points for validators/304, multi-range, path normalisation, `.md` MIME, gzip bytes. |
| SPA fallback / public dir | **55** | Default dir semantics and unknown-API fallback diverge when `pb_public` exists. |
| Settings GET/PATCH (valid data) | **85** | Exact JSON, merge, redaction, persistence, encryption interop. |
| Settings validation | **20** | 30+ PB branches missing; one is a lockout DoS. |
| Logs API | **55** | Core CRUD/filters/stats/truncate good; skipTotal/sort/pagination/details/retention gaps. |
| Backups | **45** | Local CRUD/upload/validation good and auto naming matches; download auth broken, archive layout differs, cross-restore broken. |
| Cron | **96** | API, jobs, expressions, scheduling and retention all matched. |
| Admin UI functional walk | **65** | Every page/tab rendered, no console/page errors, forms and collection auth/Options identical; backup download broken and invalid settings save silently. |
| Ops/data-dir/encryption | **50** | Encryption cross-compat is excellent; data-dir/restore interop fails one direction. |
| **Overall** | **58 / 100** | Three blockers outweigh strong UI/cron/encryption parity. Audit confidence: **high** (all findings reproduced live with both binaries; no product edits). |

## Not exercised / limits

- OAuth2 provider login flows (config UI only), live S3 credentials, real SMTP delivery, TLS/ACME.
- Busy-slot error text could not be forced deterministically (concurrent restores both returned 204 on
  Go due to the 1 s pre-restore delay); no finding claimed.
- UI “invalid settings” save could not be observed end-to-end because the dashboard form blocks empty
  required fields client-side; the API-level probe is authoritative for M1.
- Data dirs used for probes are under `/tmp/fb-admin-audit`; no PocketBase checkout file was modified.