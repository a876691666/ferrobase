# Final independent verification

Target: **PocketBase v0.42.3** (`022d53e`) · Ferrobase final alignment branch
(`2e9519e` + this document) · 2026-12-01.

This file reports **independent** probes and fuzzers, not the curated
compatibility suite. JavaScript hooks, JSVM, `pb_hooks` and JS migration
execution are **excluded by design**, so their probes are not part of the score.

Remaining release work and open decisions: [todo.md](../todo.md). Release
verdict and checklist: [release-readiness.md](../release-readiness.md).

## Scoreboard

| Surface | Result | Notes |
|---|---:|---|
| Curated differential suite | **537 / 537** | `npm run compat:oracle` |
| Workspace test suite | **1,786 / 0 failed** | `cargo test --workspace` (3 ignored slow runs) |
| Integrity / cross-module matrix | **92 / 92** | schema, JWT, bcrypt, files, logs, settings |
| Records matrix | **311 / 311 semantic** | raw 296/311; all 15 raw diffs are two uncanonicalised random record ids |
| Query fuzz | **10,900 / 10,900 semantic** | 6 order-insensitive: 5 Go plan-dependent multi-relation representative rows (Ferrobase deterministic, base-`id` tiebreaker) + 1 `@random`; 0 status/meta/value diffs |
| Schema fuzz | **19,947 / 19,947 semantic** | Fresh connection per request + two Go-random message normalizations; 0 status/body diffs. Strict historical score 19,940/19,941 had one transport reset. |
| Files / storage | **103 pass · 3 caveat · 0 fail** of 106 | 324/324 thumbnail bodies byte-identical per arch; real MinIO verified |
| Realtime SSE | **76 / 76 semantic** | Go's cross-topic fan-out order is random; both reset on unsupported 64 KiB+ bodies |
| Auth / OAuth2 security | **42 / 42 effective** | no security-negative case returns 200; one planningcenter case is a Go-side parse bug |
| Admin settings | **54 / 54** | logs list 23/23; details 15/16 (panic stack only, accepted below) |
| Admin logs retention / backups / SPA | **4/4 · 26/26 · 28/28** | archive layout 16/16 |
| Admin browser suite | **23 / 23** | Playwright, real Chromium (Ferrobase-branded build) |
| Ops / CLI (non-JS) | **53 / 53** | 5 JS-migration probes excluded |
| Official JS SDK | **46 / 46** | `pocketbase@0.29.0`, two rounds, **0 diffs** |
| Go ↔ Rust data-dir interop | **0 deterministic diffs** | 747 records, 181/181 files byte-identical, backup 415,492 B both, cross restores clean |
| Coverage gap suite | **273 checkpoints, 1 timing diff** | 42/42 Go-parity paths exercised live |

The admin UI is the Ferrobase-branded build described in
[../branding.md](../branding.md): 97 files / 3,042,573 bytes, indigo/cream
light+dark theme, new iron-box “F” logo and favicons. Its bytes are
intentionally **not** identical to PocketBase's `ui/dist`; routes, API calls
and the 23/23 Playwright result are unchanged. Branding is a presentation-layer
divergence, not a compatibility defect.

## What was closed in this round

- **Release archives (P0.2).** `tools/release/package.mjs` built and verified
  four targets — `x86_64-unknown-linux-gnu` (11,079,037 B, sha256 `a318bced…`),
  `aarch64-unknown-linux-gnu` (10,548,557 B, `91dc138e…`),
  `aarch64-apple-darwin` (9,839,690 B, `a7a12013…`) and
  `x86_64-apple-darwin` (10,492,911 B, `15dc8e00…`). Every archive passed
  checksum, member, payload, extracted `--version`, `/api/health` and `/_/`
  smoke. Full matrix and reproduction commands:
  [../release-archives.md](../release-archives.md).
- **W11 collection create/update binding.** `POST`/`PATCH /api/collections` now
  decode like Go's `RequestEvent.BindBody`: exact-case JSON (including Go's
  duplicate/ambiguous-member rejection and trailing-byte tolerance),
  `application/x-www-form-urlencoded` and `multipart/form-data` with Go's typed
  form rules, `@jsonPayload`, and lowercase content-type prefix dispatch.
  15/15 cases in `zz_125_collection_bind.json`.
- **W14 Apple client secret.** Header and claims are byte-identical to Go
  (`alg,kid,typ`; `iss,sub,aud,exp,iat`; array `aud`; integer dates; Go's
  HTML/U+2028 escaping; unpadded base64url; 64-byte `r‖s` signature). The full
  token signature still differs in the ECDSA nonce because Go signs with
  `crypto/rand`; two Go runs differ too, and both signatures verify.
- **W20 MIME.** Binary signatures are hand-ported from `mimetype` v1.4.16
  instead of delegated to `infer`; the 6,240-case replay corpus has 0
  mismatches and the 57 fixture payloads pass. Text-subtree truncation is the
  remaining verification stream (below).
- **P1.5 ZIP64 backup layout.** The Go 1.27 `archive/zip` writer is ported
  exactly; 4 GiB and 65,535-entry archives are now **byte-identical**, and
  normal archives are unchanged.
- **SMTP security**: cleartext credentials to a non-localhost server without
  STARTTLS are refused exactly like Go (`400 unencrypted connection.`, no AUTH
  bytes). AUTH mechanism, EHLO, MIME framing, private CA and native roots were
  also aligned.
- **Backup restore availability**: the archive is now downloaded/validated
  before quiescing; an S3 `GET 500` returns 204 and the server keeps serving
  instead of re-execing.
- **Thumbnails**: Go 1.27 deflate / PNG / GIF / JPEG decoders ported; PNG, GIF,
  JPEG and alpha thumbnails are **byte-identical** (not just pixel-identical),
  including EXIF orientations 1–8, on both arm64 and x86_64.
- **Backup ZIP**: Go `fastEncL1` port gives byte-identical normal archives
  (79/79 entries; 415,489 B and same sha256 in the controlled fixture).
- **S3 downloads stream**: 64 MiB read peak RSS dropped from ~193 MiB to
  ~5.9 MiB; Range/HEAD/304/416 and response bytes unchanged.
- **Schema validation**: all deterministic mismatches resolved;
  19,947/19,947 semantic comparisons match; the older strict run's one
  transport reset is documented in [schema-fuzz-semantic.md](schema-fuzz-semantic.md).
- **Bootstrap**: `.notify/` and the `__pbinstaller@example.com` placeholder now
  match, including deletion on first real superuser.
- **API gaps**: collection-list `filter`/`skipTotal`/paging validation,
  impersonate body validation, `/api/logs/stats` method gating, method-specific
  404s, Apple client secret and OAuth2 `redirect_uri`; Ferrobase-only
  `auth-request-otp` alias removed.
- **Dropped `data.details` diffs**: jsontext EOF diagnostics, raw password
  casing and realtime unsupported-body reset now match.
- **EXIF orientation** for JPEG thumbnails, all 8 cases, byte-exact.

## What is still different

### Functional / data

1. **Multi-relation sort + filter on the same relation (5 of 10,900 queries).**
   Same status, `totalItems`, full id set and item values; only the
   implementation-selected representative related row differs. Go's
   `DISTINCT … ORDER BY joined.col` representative is SQLite-plan-dependent:
   adding an index on the joined table plus `ANALYZE` changed Go's own order on
   all five, so no single Ferrobase order can match Go across plan states and
   no stable Go page order exists to copy. Ferrobase closes the pagination hazard instead: every
   multiple/back-relation sort that does not already end in a unique key gets
   the base `id ASC` appended, so every page walk returns each record exactly
   once in the same order for every page size. This is a deterministic superset,
   not byte/page parity with Go. See
   [query-fuzz-semantic.md](query-fuzz-semantic.md).
2. **`@random` (1 of 10,900 queries).** Inherently random on both servers; the
   semantic harness compares pagination metadata and page cardinality, not an
   exact id sequence.
3. **One schema-fuzz transport reset (1 of 19,941 comparisons).** The harness
   reused a keep-alive connection the server had closed; GET/DELETE are retried,
   PATCH reports `BrokenPipeError` (`status 0` is the harness sentinel, not an
   HTTP status). No status or body divergence. A 2026-12-01 single-case retest
   with an equivalent recreated collection ran 1,000 `requests` sequences plus
   5,000 raw HTTP/1.1 keep-alive sequences (4 requests each) with **0 errors**;
   a 1,000-sequence Go control also had 0 errors. Not reproduced.
4. **SMTP text-only errors — accepted.** Go's TLS “not trusted” text names the
   leaf CN (macOS platform verifier) or says “certificate signed by unknown
   authority”; rustls reports both as `UnknownIssuer` without exposing the peer
   certificate. Go's reset text carries a per-connection socket pair that even
   two Go runs print differently. The stable suffix, status and envelope match;
   reset tests exist at the mailer and API level. MIME for all 5 templates + 3
   real flows is byte-identical after normalising Date/Message-ID/boundary/token
   values.
5. **Panic log details — accepted.** Both return 500 with the same
   `[PANIC RECOVER] … nil pointer dereference` prefix. Go appends a
   non-deterministic `runtime.Stack` snapshot (goroutine ids, PCs, build paths);
   Ferrobase logs the stable prefix. The release profile is `panic = "abort"`
   and the path never panics, so there is no Rust backtrace to attach without
   changing the crash policy.
6. **Apple client-secret signature encoding.** Header/claims are byte-identical;
   the full token signature differs only by the ECDSA nonce, which is random in
   Go as well. Both signatures verify. **Full-token byte equality is not
   claimed.**
7. **S3 wire shape — accepted.** Multipart failure-path request counts now match
   Go (at most `MaxConcurrency` failed part uploads before abort). Remaining
   differences are deliberate: Rust issues fewer GET/HEAD/thumbnail requests
   than Go's `http.ServeContent`/`blob.Reader` full-ranged-read shape, with
   identical status, headers and bytes. Concurrent `UploadPart` wire order is
   scheduling-dependent on both sides; the complete XML is sorted like Go's.
8. **Record-dir cleanup timing — accepted.** Go removes the empty record
   directory through `FireAndForget` after the response (locally measured at
   0.03–0.4 ms, not 25–30 ms); Ferrobase removes it synchronously before the
   `204`. The record row is already gone, so no HTTP client can observe the
   window, and the synchronous order avoids Go's delete/recreate race. Final
   state is identical.
9. **WAL/SHM side files — fixed/accepted.** Post-backup
   `PRAGMA wal_checkpoint(TRUNCATE)` now runs on the live and auxiliary
   connections after the `VACUUM INTO` snapshots, so `data.db-wal` matches the
   oracle. Runtime sidecar presence still depends on SQLite journal state
   (accepted; no logical data difference), and backups never include
   `-wal`/`-shm`.
10. **Text MIME truncation — verification in progress.** Binary MIME signatures
    replay 6,240/6,240 cases with 0 mismatches and no `infer` content detection;
    a separate stream is closing 245 text-subtree truncation cases. Until that
    lands, text MIME is **not** claimed fully exact (binary MIME is).

### Operational

11. **JS migrations are refused loudly.** A stock Go deployment whose sibling
    `pb_migrations/` contains `.js`/`.ts` cannot boot Ferrobase; it is redirected
    to port the migration or run PocketBase once. Deliberate, excluded from the
    non-JS score, but the main day-one friction for existing projects.
12. **Public external integrations are not certified.** Public CA/ACME, real
    OAuth providers and real SMTP relays were exercised with mocks/private CAs
    and MinIO, not production vendors. S3 5xx/403 injection used a proxy. This
    is GA blocker **P0.3**.
13. **72-hour soak not run.** Only 95 s (Node harness) and 300 s (historical
    Python prototype) smoke runs exist; slow leaks, WAL growth and disk
    exhaustion over three days are unproven. This is GA blocker **P0.4**.
14. **Docker clean-CI build unverified.** The image was built and smoke-tested
    locally (uid 1000, health/dashboard/license files, create/read/restart), but
    the official release workflow has not produced it; the first local attempt
    failed fetching the `docker.io` frontend. **P0.1**.
15. **Installer launch.** Ferrobase creates the installer row and `.notify/` but
    does not open a browser URL (PocketBase's installer convenience).
16. **`--automigrate`/`migrate collections`/`history-sync`/`update`** remain
    unimplemented (JS migration or online self-update surfaces).
17. **Admin UI branding.** The dashboard is a rebranded copy of the v0.42.3
    bundle (strings, docs URLs, SDK examples, logo/favicons, inline theme).
    Routes and API calls are unchanged, so byte-identical asset parity no longer
    applies. The SDK default store is `ferrobase_auth`; the dashboard superuser
    store stays `__pb_superusers__/<mount>`, so existing sessions survive. This
    is intentional and excluded from the compatibility score.

## Verdict

- **Audited non-JS observable parity: ~99.5 %.**
- **Strict byte/contract parity (non-UI): ~99.5 %** — remaining differences are
  the 5 order-only queries whose Go order is SQLite-plan-dependent (Ferrobase
  is a deterministic superset with exact pagination), 1 `@random`, SMTP text,
  panic-stack details and the Apple signature nonce. ZIP64 and the phantom-cache
  statuses are now exact; text MIME truncation is still being verified. The
  admin UI is intentionally branded, as noted above.
- **Release readiness: RC possible; GA blocked.** The four release archives and
  the local Docker smoke pass, and the security/restore evidence is complete,
  but real vendor certification (**P0.3**), the 72-hour soak (**P0.4**) and the
  clean-CI Docker build (**P0.1**) are not done. See
  [release-readiness.md](../release-readiness.md).

Do not quote 100 %: the residuals above are reproducible and intentionally
listed.