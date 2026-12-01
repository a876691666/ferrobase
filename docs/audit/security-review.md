# Ferrobase security review — attack surface, evidence and fixes

- **Date:** 2026-12-01 (Asia/Shanghai)
- **Target:** `ferrobase` release/debug builds of this working tree
  (`rustc 1.97.1`), live on `127.0.0.1:18080` with a fresh
  `/tmp/fb-sec/data` directory.
- **Scope:** authentication and sessions, authorization and rules, file
  uploads/storage, S3 integration, SSRF/outbound requests, CORS and security
  headers, rate limiting, secret storage, backup-restore safety, TLS/CLI
  defaults. Mapping to code is listed per finding.
- **Method:** source reading with `file:line` citations, plus live probes
  against a real server (curl / python3 stdlib) and the existing unit and
  integration suites. No differential testing against the Go oracle was
  required for the findings below, but the Go v0.42.3 source tree was read to
  confirm which behaviors are intentional upstream parity and which are
  Ferrobase-specific gaps. Dependency CVEs were **not** checked (no advisory DB
  access is guaranteed in this environment).
- **Read-only on history:** no git commit/checkout/reset/stash was performed.
  The only file changed by this review is
  `crates/ferrobase-api/src/files.rs` (plus this report and the index entry).

## Verdict

| | |
|---|---|
| **Critical** | 0 |
| **High** | 1 (fixed in this review, with regression tests) |
| **Medium** | 0 |
| **Low** | 3 (open, documented) |
| **Info** | 6 (open, accepted upstream-parity behavior) |

**No open high or critical issue remains.** The one high finding (unbounded
lazy thumbnail generation, an unauthenticated memory-exhaustion vector) is
fixed and covered by four new tests. The remaining low/info items are
either upstream-parity behavior or deployment hardening the operator owns;
none of them is an authentication, authorization or file-containment bypass.

Every other control this review probed held: ZIP-slip and archive traversal
are rejected with a logged error and no file is written outside the data
directory, superuser-only endpoints reject guest and regular-user tokens,
deleted records' tokens are rejected, path traversal is impossible on the
backups/records/files routes, CORS never combines a wildcard with
credentials, and settings secrets are redacted from API responses.

## Findings

| ID | Severity | Area | Location | Impact | Status |
|---|---|---|---|---|---|
| F1 | **High** | Files / thumbnails | `crates/ferrobase-api/src/files.rs:401-422` (fix), `crates/ferrobase-files/src/storage.rs:683-690`, `crates/ferrobase-files/src/async_storage.rs:60`, `crates/ferrobase-files/src/thumbs.rs:246` | Unauthenticated `?thumb=` burst decodes the source image once **per request** (up to 100 MP per decode) and can OOM the process | **Fixed** |
| F2 | Low | Backup restore | `crates/ferrobase-jobs/src/backup/mod.rs:903-905`, `:232-240`, `crates/ferrobase-jobs/src/backup/archive.rs:44-47` | Restore extracts with unlimited entries/bytes although a bounded `ExtractLimits::UPLOAD` profile exists (superuser only) | Open |
| F3 | Low | Secret storage / ops | `crates/ferrobase-db/src/lib.rs:428`, `crates/ferrobase-core/src/app.rs:152` | `pb_data` and its databases are created with the process umask (0755/0644 on a default host), so password hashes and token keys are readable by other local users | Open |
| F4 | Low | Rate limits | `crates/ferrobase-core/src/settings.rs:386` | `rateLimits.enabled` defaults to `false`, so login/OAuth brute force is unthrottled on a fresh install (OTP attempts are still limited) | Open |
| F5 | Info | Secret storage / logs | `crates/ferrobase-api/src/request_log.rs:508` | The request log stores the full URL, including a protected file's `?token=` JWT | Open (accepted) |
| F6 | Info | Auth / file tokens | `crates/ferrobase-auth/src/file_token.rs:12-24` | A file token is bound to the *record*, not to a file: it opens any protected file that record may view | Open (accepted) |
| F7 | Info | CORS / headers | `crates/ferrobase-ui/src/router.rs:37` | Dashboard CSP allows `script-src 'self' http://127.0.0.1:*` (upstream `apis/serve.go:25`) | Open (accepted) |
| F8 | Info | TLS / CLI | `crates/ferrobase-cli/src/tls.rs:10-16` | `--https` with an IP/local name serves a generated self-signed certificate (a documented deviation from Go) | Open (accepted) |
| F9 | Info | Robustness | `crates/ferrobase-api/src/router.rs:196-222` | No global panic-recovery middleware: an unexpected handler panic drops the connection instead of answering `500` (462 malformed probes produced none) | Open (accepted) |
| F10 | Info | Auth surface | `crates/ferrobase-auth/src/totp.rs:1-6` | TOTP helpers are a library extension with no API route; no attack surface and no coverage | Open (accepted) |

### F1 — Unbounded lazy thumbnail generation (High, fixed)

**What it is.** Thumbnails are generated lazily on the first `?thumb=` request
for an image file. Each request reads the original, decodes it and re-encodes
the scaled version (`crates/ferrobase-files/src/storage.rs:683-690`) inside one
`spawn_blocking` call (`crates/ferrobase-files/src/async_storage.rs:56-64`).
Before the fix there was no coalescing and no concurrency bound, so *N*
simultaneous requests for the same thumbnail performed *N* full decodes.

Two facts make this an availability attack rather than a curiosity:

- the only per-request bound is `DEFAULT_MAX_SOURCE_PIXELS = 100 << 20`
  (`crates/ferrobase-files/src/thumbs.rs:78-79`, enforced at `:246`), i.e.
  100 MP per decode — roughly 400 MiB of RGBA for one decode, plus transient
  copies;
- the download route for a **non-protected** file field never requires
  authentication (`crates/ferrobase-api/src/files.rs:261-320`), so an
  unauthenticated attacker who knows (or can enumerate) a single image URL can
  trigger the burst. Uploading the image is cheap: PNG compresses a flat
  9 MP image to 135 137 bytes, well inside the 5 MiB default file-field limit
  (`crates/ferrobase-schema/src/field.rs:165`).

PocketBase bounds this with `thumbGenSem` (`runtime.NumCPU()+2` permits,
`PB_THUMBS_MAX_WORKERS`) and coalesces identical requests with a
`singleflight` group (`apis/file.go:36-47,218-243`). Ferrobase had neither.

**Evidence (pre-fix).** `target/release/ferrobase` (built 2026-12-01T11:59:45,
before any edit of this review) on port 18080, fresh data dir, a 3000×3000
(9 MP) PNG uploaded as the `avatar` of a `protected: false` file field
(response 200, 418-byte thumbnail body):

```console
$ python3 mem2.py     # 16 concurrent GET ...?thumb=100x100, no Authorization header
pid=78500 baseline= 15328KB
single request: 200 418B 0.033219s
after 1 request: 115152KB
16 concurrent: 0.129 s, sizes {418}
after 16 concurrent: 1508 MB
```

CPU time on the server grew by ~0.24 s for 8 concurrent requests (~30 ms each),
confirming that each request ran its own decode rather than sharing one:

```console
cpu before:   0:01.07
elapsed 0.036 sizes [418, 418, 418, 418, 418, 418, 418, 418]
cpu after:    0:01.31
```

Extrapolating to the allowed 100 MP source, one decode is ~400 MiB and a
16-request burst is multiple GiB, which an unprivileged remote client can
repeat to OOM-kill the server.

**Fix.** `crates/ferrobase-api/src/files.rs` now gates every lazy thumbnail
generation through `ThumbWorkerGate` (`:57-117`) acquired at the handler
(`:401-422`):

- a per-key async mutex implements PocketBase's `singleflight`: concurrent
  requests for the same `collection/record/filename/size` queue behind the
  leader, then find the stored thumbnail through the existing attribute
  lookup instead of decoding again;
- a semaphore with `PB_THUMBS_MAX_WORKERS` (`NumCPU()+2`, override honoured,
  `:167-190`) bounds *distinct* concurrent decodes;
- a 60 s wait cap (`PB_THUMBS_MAX_WAIT`) falls back to serving the original
  file, exactly like Go's failed `createThumb`;
- the singleflight map entry is dropped when the last waiter leaves, so the
  map stays bounded by the number of in-flight thumbnails.

**Evidence (post-fix).** `target/debug/ferrobase` (built 2026-12-01T15:49:40,
after the change), same image, same 16 concurrent unauthenticated requests,
thumbnails deleted before the run:

```console
thumbs dir before: ['big_zb8qlu8yum.png', 'big_zb8qlu8yum.png.attrs']
N 16 elapsed 1.25 s
baseline 25 MB peak 132 MB delta 107 MB
responses [(200, 418)]
```

One decode instead of sixteen (≈107 MB transient, matching the single-request
measurement of the unpatched release build, so the release/debug difference
does not explain the result), all 16 clients still receive the 418-byte
thumbnail. The 100 MP worst case is now bounded by `NumCPU()+2` decode slots
and collapses to one decode per file/size for bursts.

**Regression tests** (`crates/ferrobase-api/src/files.rs`):

- `thumb_worker_gate_bounds_concurrent_decodes` (`:3403`) — 8 distinct keys
  with 2 permits never exceed 2 concurrent holders, and the singleflight map
  is empty afterwards.
- `thumb_worker_gate_coalesces_identical_requests` (`:3448`) — 8 concurrent
  requests for one key cause exactly **one** decode; without the per-key lock
  all eight would observe "not generated yet".
- `thumb_worker_gate_releases_its_slots` (`:3487`) — permits and map entries
  are released and reusable.
- `thumb_worker_limit_follows_pocketbase` (`:3384`) — `PB_THUMBS_MAX_WORKERS`
  parsing (`0`/negative/garbage fall back to `NumCPU()+2`).

**Recommendation (follow-up).** Consider also lowering the default
`DEFAULT_MAX_SOURCE_PIXELS` for untrusted files, or rejecting a thumb request
whose decode budget exceeds a per-process memory cap; the current bound is
upstream-compatible but still allows `NumCPU()+2` large decodes.

### F2 — Restore uses unlimited extraction limits (Low, open)

`BackupManager::stage_restore_reserved` (the entry point used by
`POST /api/backups/{key}/restore`) passes `RestoreOptions::default()`
(`crates/ferrobase-jobs/src/backup/mod.rs:903-905`), whose `limits` is
`ExtractLimits::default()` — "unlimited" (`:207-230`). A bounded
`ExtractLimits::UPLOAD` profile (10 000 entries, 20 GiB uncompressed,
`crates/ferrobase-jobs/src/backup/archive.rs:44-47`) and a
`RestoreOptions::uploaded()` constructor exist (`:232-240`) but are only used
by a test.

Live confirmation: an archive with `data.db` plus 10 001 tiny entries was
accepted and restored — the data directory afterwards contained `f0` …
`f10000` (10 007 entries):

```console
$ curl -s -o /dev/null -w "upload many.zip: %{http_code}\n" -X POST \
    http://127.0.0.1:18080/api/backups/upload -H "Authorization: $TOKEN" \
    -F "file=@/tmp/fb-sec/many.zip;type=application/zip"
upload many.zip: 204
$ curl -s -o /dev/null -w "restore many.zip: %{http_code}\n" -X POST \
    http://127.0.0.1:18080/api/backups/many.zip/restore -H "Authorization: $TOKEN"
restore many.zip: 204
$ ls /tmp/fb-sec/data | wc -l
10007
```

This is superuser-only, and PocketBase's own `archive.Extract` is unbounded
too, so the current behavior matches upstream; the risk is a superuser (or a
stolen superuser token) filling the data volume. **Proposal:** use
`RestoreOptions::uploaded()` for archives restored through the API when the
archive came from `POST /api/backups/upload` (or always add a disk-space
precheck), and add a test that a 10 001-entry archive is refused while a real
backup still restores. Left open because it changes an upstream-parity limit
and needs a product decision on large legitimate archives.

### F3 — Data directory and databases use the process umask (Low, open)

`crates/ferrobase-db/src/lib.rs:428` and `crates/ferrobase-core/src/app.rs:152`
create the data directory and databases with default permissions, so a fresh
install is `drwxr-xr-x` / `-rw-r--r--`:

```console
$ stat -f '%Lp %N' /tmp/fb-sec/data/data.db /tmp/fb-sec/data
644 /tmp/fb-sec/data/data.db
755 /tmp/fb-sec/data
```

The directory holds bcrypt hashes, `tokenKey` values and the collection token
secrets. `docs/production.md` already instructs operators to use mode 0700
and `UMask=0077`; the binary does not enforce it (PocketBase does not either).
**Proposal:** create the data dir with 0700 and `data.db`/`auxiliary.db` with
0600 on first creation (and only when the process created them), so a
multi-user host is safe regardless of the service umask. Not fixed here
because it changes on-disk permissions that other agents' data-dir
compatibility work depends on.

### F4 — Rate limiting is disabled by default (Low, open)

`RateLimitsConfig::default()` sets `enabled: false`
(`crates/ferrobase-core/src/settings.rs:386`), matching PocketBase's own
"@todo once tested enough enable by default" default. Confirmed live:
`GET /api/settings` reports `"enabled": false`. The OTP attempt limiter is
unaffected because it is evaluated inline and bypasses the global switch
(`crates/ferrobase-api/src/rate_limit.rs:233-240`, covered by
`otp_attempt_limiter_allows_five_and_blocks_the_sixth_per_record_and_ip` at
`:740`), so OTP guessing stays bounded; password and OAuth2 logins are not
throttled on a fresh install.

**Proposal:** document this prominently in `docs/production.md` (security
note) and consider enabling `*:auth` by default in a follow-up release,
since the OTP limiter already proves the mechanism. Not fixed here because it
changes default settings data written to `_params`, which is upstream-parity
behaviour owned by the compatibility work.

### F5 — Protected-file tokens are persisted in the request log (Info)

`RequestMeta::into_entry` stores `self.uri` verbatim
(`crates/ferrobase-api/src/request_log.rs:508`). A protected download URL is
`/api/files/{collection}/{record}/{file}?token=<file JWT>`, so the token is
written to `auxiliary.db` (readable only by superusers through `/api/logs`).
PocketBase logs the same `url` field, and the token is single-purpose,
short-lived (default 180 s) and record-scoped, so this is accepted behaviour;
operators who consider logs sensitive should treat them like the data
directory.

### F6 — File tokens are record-scoped, not file-scoped (Info)

`crates/ferrobase-auth/src/file_token.rs:12-24` documents the upstream design:
the JWT names the auth record and the download handler evaluates the target
collection's `viewRule` with that record as `@request.auth`. A token therefore
opens any protected file its record may view, for its lifetime. Verified live:
a superuser file token cannot be used as an `Authorization` bearer
(`401 Missing or invalid authentication`), and the protected-file path also
re-checks the superuser IP allow-list (`crates/ferrobase-api/src/files.rs`).

### F7 — Dashboard CSP allows scripts from `http://127.0.0.1:*` (Info)

`DEFAULT_CSP` (`crates/ferrobase-ui/src/router.rs:37`) is byte-identical to
Go's `defaultCSP` (`apis/serve.go:25`) and includes
`script-src 'self' http://127.0.0.1:*` for the local installer/map widgets.
Any process listening on a local port could serve a script the dashboard would
execute if the page were made to load it. This is upstream behaviour and
tightening it would break the dashboard; noted for operators who run the
dashboard on a shared host.

### F8 — Self-signed TLS for IP/local-name hosts (Info)

`crates/ferrobase-cli/src/tls.rs:10-16` deliberately improves on Go (which
hands IP hosts to ACME and fails): it generates and caches a self-signed
certificate. Operationally that means `--https 10.0.0.5:8443` serves an
untrusted certificate, which trains users to click through browser warnings —
the classic MITM enabler. Documented as a deviation; recommend a prominent
`docs/production.md` note that TLS on a bare IP is for local development and
that production should use a DNS name (ACME) or a reverse proxy with a real
certificate.

### F9 — No global panic-recovery middleware (Info)

Axum has no equivalent of Go's router recovery hook, so a panic inside a
handler aborts that connection instead of returning `500` and logging
`[PANIC RECOVER]` (Ferrobase emulates the Go *response* only for the settings
`null` case, `crates/ferrobase-api/src/settings_api.rs:158-161`). A
462-probe malformed-input sweep (bad filters/sorts/expands/pages, NUL bytes,
`..`, 300-byte identifiers, invalid JSON, bad SQL, bad backup keys, malformed
batch bodies, wrong content types) produced **no 5xx and no dropped
connection**:

```console
$ python3 fuzz2.py
462 cases; 0 errors/5xx
```

**Proposal:** add a `tower_http::catch_panic` layer (or `axum` middleware
wrapping `catch_unwind`) that answers the PocketBase 500 envelope, for
defence in depth.

### F10 — TOTP helper is unreachable from the API (Info)

`crates/ferrobase-auth/src/totp.rs` implements RFC 6238 helpers but no route
references them (`grep -rn "totp" crates/ferrobase-api/src` returns nothing).
It is therefore not an attack surface today; it is also not covered by
endpoint-level tests. Replay protection is left to future callers
(`verify_code_step`), which is worth re-reviewing when an authenticator-app
route is added.

## What was verified as holding

Each item was checked live against `127.0.0.1:18080` unless noted; commands
are the ones actually run.

**Backup restore path traversal (the critical item on the brief).** A zip
containing `data.db` and an entry named `../../escape.txt` was uploaded
(`204`) and restored; the restore refused the archive, logged the refusal and
the process kept serving. No `escape.txt` was created anywhere:

```console
$ curl -s -o /dev/null -w '%{http_code}\n' -X POST \
    http://127.0.0.1:18080/api/backups/slip.zip/restore -H "Authorization: $TOKEN"
204
$ cat /tmp/fb-sec/server.log
2026-12-01T07:28:16.440448Z ERROR Failed to restore backup backup=slip.zip \
  error=path traversal detected in archive entry "../../escape.txt"
$ find /tmp -maxdepth 3 -name escape.txt
$ 
```

The validator behind it, `safe_entry_path`
(`crates/ferrobase-jobs/src/backup/archive.rs:79-115`), rejects absolute
paths, `..` components, Windows drive prefixes and NUL bytes, treats `\` as a
separator, and symlink entries are skipped (`:340-344`); it is unit-tested at
`:439-457`.

**Path traversal on the other file routes.** Encoded/absolute/backslash/NUL
variants were rejected on all three routes (`403`/`400`/`404`, never bytes
outside the intended object):

```console
GET /api/backups/..%2f..%2fdata.db      -> 400  (invalid backup key)
GET /api/backups/%2e%2e%2f%2e%2e%2fdata.db -> 400
GET /api/backups/..%5c..%5cdata.db      -> 400
GET /api/files/_pb_users_auth_/<id>/..%2f..%2f..%2fdata.db -> 404
GET /api/files/_pb_users_auth_/<id>/%2e%2e%2f%2e%2e%2fdata.db -> 404
GET /api/files/_pb_users_auth_/<id>/<name>%00.png -> 404
GET /api/files/_pb_users_auth_/<id>/..%5c..%5cdata.db -> 404
```

Backup keys are additionally constrained by `validate_backup_key`
(`crates/ferrobase-jobs/src/backup/mod.rs:1183-1208`: no `/`, `\`, NUL, `.` or
`..`, ≤255 bytes) and record-file names must exactly match a stored value in
the record's file field (`crates/ferrobase-api/src/files.rs:308-316`).

**Superuser-only endpoints.** With a valid `users` token (not a superuser)
all privileged routes answer `403`, and guests get `401`:

```console
/api/settings -> 403   /api/logs -> 403   /api/backups -> 403
/api/crons -> 403      /api/sql (POST) -> 403   /api/collections -> 403
POST /api/backups/slip.zip/restore (user token) -> 403
POST /api/backups/upload (no token) -> 401
```

**Token integrity.** A `file` token used as an `Authorization` bearer is
rejected; a token from another collection cannot refresh a `_superusers`
session; and a deleted record's token stops working immediately:

```console
file token as bearer            -> 401 {"message":"Missing or invalid authentication."}
users token on _superusers/auth-refresh -> 403 "The request requires auth record from users collection."
record read after record delete -> 401
auth-refresh after record delete -> 401
```

**CORS.** The default wildcard answers preflight with
`access-control-allow-origin: *` and **no** `access-control-allow-credentials`
(the code never sets credentials, `crates/ferrobase-api/src/router.rs:429-470`):

```console
$ curl -s -D - -o /dev/null -X OPTIONS .../auth-with-password -H 'Origin: https://evil.example' \
    -H 'Access-Control-Request-Method: POST' -H 'Access-Control-Request-Headers: authorization,content-type'
vary: Origin
access-control-allow-origin: *
access-control-allow-methods: GET,HEAD,PUT,PATCH,DELETE
access-control-allow-headers: authorization,content-type
```

**Secret redaction.** `GET /api/settings` omits `smtp.password`, `s3.secret`
and `backups.s3.secret` (`crates/ferrobase-api/src/settings_api.rs:465-483`);
collection exports clear `authToken.secret` and every OAuth2 `clientSecret`
(`crates/ferrobase-schema/src/options.rs:413-441`). `S3Config`'s `Debug` impl
redacts `secret_key` (`crates/ferrobase-files/src/object_store.rs:941-954`).

**Served-file headers / stored XSS.** Responses carry
`Content-Security-Policy: default-src 'none'; media-src 'self'; style-src
'unsafe-inline'; sandbox`, `X-Content-Type-Options: nosniff`,
`X-XSS-Protection` and a quoted `Content-Disposition`
(`crates/ferrobase-api/src/files.rs:1056-1076`); only an image/audio/video/pdf
allow-list is served `inline`, so `.svg`, `.html`, `.js` and `.css` uploads are
`attachment` with `sandbox` and cannot execute in the dashboard origin:

```console
$ curl -s -D - -o /dev/null http://127.0.0.1:18080/api/files/_pb_users_auth_/<id>/<png>
content-type: image/png
content-disposition: inline; filename="<name>.png"
cache-control: max-age=2592000, stale-while-revalidate=86400
content-security-policy: default-src 'none'; media-src 'self'; style-src 'unsafe-inline'; sandbox
x-content-type-options: nosniff
```

**Auth primitives.** JWT signing is HS256-only with `exp` required and
manually enforced (`crates/ferrobase-auth/src/jwt.rs`), tokens are signed with
`record.tokenKey + collection.<type>.secret` and verified against the loaded
row, so a revoked/rotated key invalidates immediately; bcrypt cost 10 with the
Go `$2a$` prefix and a 72-byte cap (`crates/ferrobase-auth/src/password.rs`);
password change rotates `tokenKey` (`crates/ferrobase-api/src/records.rs:1286-1318`);
plain-text passwords are hashed before every write and an error aborts the
request instead of persisting plain text
(`crates/ferrobase-api/src/records.rs:2804-2851`); OTP rows are bcrypt-hashed,
single-use, deleted on delivery failure, and attempt-limited per record+IP
(`crates/ferrobase-api/src/otp_api.rs:318-345`); OIDC `id_token` claims are
never trusted without signature/audience/expiry validation and provider
emails are gated behind a verified flag
(`crates/ferrobase-api/src/oauth2_api.rs:810-1330`); the OAuth2 redirect relay
re-validates the client, its subscription and the IP cross-check before
relaying `code`/`state` (`:262-357`).

**SSRF.** The only outbound requests are OAuth2/OIDC metadata, avatars and S3.
Avatar/JWKS fetches go through `safe_file_from_url`/`safe_fetch_bytes`
(`crates/ferrobase-api/src/avatar_download.rs`): http(s) only, every redirect
hop re-validated, loopback/private/link-local/multicast rejected at connect
time by a custom DNS resolver, 10 s timeout, 10 MiB (avatar) / 1 MiB
(metadata) body caps, magic-byte image check. S3 endpoints are
superuser-configured and parsed with a scheme allow-list
(`crates/ferrobase-files/src/s3.rs:1707-1730`); SigV4 canonicalises the URI
with a strict unreserved-character encoder and signs only `host`,
`content-type` and `x-amz-*` (`:1244-1345`, `:1543-1602`), and TLS
verification is never disabled anywhere in the tree (`danger_accept_invalid*`
has no hits).

**Rules / SQL injection.** Filters and collection rules are parsed into an AST
and rendered with bound parameters; the only raw-SQL constructor
`Expr::raw` is `doc(hidden)` and has no production call site
(`crates/ferrobase-filter/src/lib.rs:117-125`). Identifiers are backtick-quoted
with inner backticks doubled (`crates/ferrobase-schema/src/sync.rs:281-283`).
`/api/sql` is superuser-only and intentionally runs arbitrary SQLite, matching
`apis/sql.go`. 462 malformed-input probes produced no 5xx (see F9).

## Residual risks and review limitations

1. **Not an external penetration test.** This review combined source reading
   with targeted live probes; it did not run a full black-box pentest, browser
   exploit chains, or long-duration soak/concurrency tests.
2. **No real vendor integrations.** OAuth2 providers, SMTP relays, S3
   endpoints and ACME/ACME-like CAs were exercised only through mocks, local
   servers, MinIO-style endpoints or not at all. A malicious or compromised
   provider/SMTP/S3 endpoint is covered by code review of the guards, not by a
   live test against a hostile vendor.
3. **Dependency CVEs are out of scope** (no guaranteed advisory database
   access). `cargo deny`/`cargo audit` should run in CI.
4. **Default settings are upstream parity.** Rate limiting disabled by
   default (F4) and the 100 MP thumbnail decode bound (F1) are PocketBase
   defaults; a hardened deployment should enable rate limits and set
   `PB_THUMBS_MAX_WORKERS` explicitly.
5. **Thumbnail memory is still bounded per slot, not per process.** After F1
   the worst case is `NumCPU()+2` concurrent decodes; on a large host with
   large images this is still substantial (roughly `(NumCPU()+2) × 400 MiB` at
   the 100 MP limit). A per-process decode-memory budget would be the next
   step.
6. **Pre-existing lint noise.** `cargo clippy -p ferrobase-api --all-targets
   -- -D warnings` fails on four lints in untouched files
   (`collections.rs:1735`, `records.rs:3232`, `view_query.rs:48`,
   `request_log.rs:812`) and `ferrobase-files` has 31 pre-existing lints under
   `rustc 1.97.1`; the files this review changed are clean. See the
   verification section of the hand-off message for the exact commands.
7. **Live probes shared the machine with other agents' servers.** Resource
   measurements were taken from `ps` RSS of the specific PID; CPU/RSS numbers
   are indicative, not a microbenchmark.