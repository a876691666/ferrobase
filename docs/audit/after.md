# Final independent verification

Target: **PocketBase v0.42.3** (`022d53e`) · Ferrobase final alignment branch
(`cd73bf0` + this document) · 2026-12-01.

This file reports **independent** probes and fuzzers, not the curated
compatibility suite. JavaScript hooks, JSVM, `pb_hooks` and JS migration
execution are **excluded by design**, so their probes are not part of the score.

Remaining release work and open decisions: [todo.md](../todo.md).

## Scoreboard

| Surface | Result | Notes |
|---|---:|---|
| Curated differential suite | **272 / 272** | `scripts/compat/oracle.sh` |
| Integrity / cross-module matrix | **92 / 92** | schema, JWT, bcrypt, files, logs, settings |
| Records matrix | **311 / 311 semantic** | raw 296/311; all 15 raw diffs are two uncanonicalised random record ids |
| Query fuzz | **10,900 / 10,900 semantic** | 6 order-insensitive: 5 Go plan-dependent multi-relation representative rows (Ferrobase deterministic, base-`id` tiebreaker) + 1 `@random`; 0 status/meta/value diffs |
| Schema fuzz | **19,947 / 19,947 semantic** | Fresh connection per request + two Go-random message normalizations; 0 status/body diffs. Strict historical score 19,940/19,941 had one transport reset. |
| Files / storage | **103 pass · 3 caveat · 0 fail** of 106 | 324/324 thumbnail bodies byte-identical per arch; real MinIO verified |
| Realtime SSE | **76 / 76 semantic** | Go's cross-topic fan-out order is random; both reset on unsupported 64 KiB+ bodies |
| Auth / OAuth2 security | **42 / 42 effective** | no security-negative case returns 200; one planningcenter case is a Go-side parse bug |
| Admin settings | **54 / 54** | logs list 23/23; details 15/16 (panic stack only) |
| Admin logs retention / backups / SPA | **4/4 · 26/26 · 28/28** | archive layout 16/16 |
| Admin browser suite | **23 / 23** | Playwright, real Chromium (Ferrobase-branded build) |
| Ops / CLI (non-JS) | **53 / 53** | 5 JS-migration probes excluded |
| Official JS SDK | **46 / 46** | `pocketbase@0.29.0`, two rounds, **0 diffs** |
| Go ↔ Rust data-dir interop | **0 deterministic diffs** | 747 records, 181/181 files byte-identical, backup 415,492 B both, cross restores clean |
| Coverage gap suite | **273 checkpoints, 1 timing diff** | 42/42 Go-parity paths exercised live |

The admin UI is the Ferrobase-branded build described in
[../branding.md](../branding.md): 97 files / 3,042,315 bytes, indigo/cream
light+dark theme, new iron-box “F” logo and favicons. Its bytes are
intentionally **not** identical to PocketBase's `ui/dist`; routes, API calls
and the 23/23 Playwright result are unchanged. Branding is a presentation-layer
divergence, not a compatibility defect.

## What was closed in this round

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
4. **Phantom cache-only statuses after a failed import.** The database rolls
   back on both; Go's first-save cache can still expose a phantom collection
   through `GET /api/collections/{name}`. Ferrobase mirrors that cache state.
   Two statuses remain deliberately different: Go returns 400 for
   `GET .../records` and 404 for `DELETE /api/collections/{name}` on the
   phantom; Ferrobase keeps its “unrelated DB failure = 500” policy and deletes
   the cache entry. Matching would mean emulating a plugin bug.
5. **SMTP text-only errors.** TLS “not trusted” names the configured host in
   Rust vs the certificate CN in Go, and connection-reset text omits Go's socket
   addresses. Status and envelope match; MIME for all 5 templates + 3 real flows
   is byte-identical after normalising Date/Message-ID/boundary/token values.
6. **Panic stack in one log row.** Both return 500 with the same
   `[PANIC RECOVER] … nil pointer dereference`; Go appends a goroutine stack,
   Ferrobase stops after the stable message.
7. **Realtime unsupported-body close.** Both implementations now answer the
   generic 400 and close the connection for `Connection: close` bodies of every
   size; a capture client that discards buffered bytes on `ECONNRESET` can still
   report Go as status 0, but response-tolerant clients see 400 on both. The
   dashboard branding is a separate intentional visual divergence.

### Operational

8. **JS migrations are refused loudly.** A stock Go deployment whose sibling
   `pb_migrations/` contains `.js`/`.ts` cannot boot Ferrobase; it is redirected
   to port the migration or run PocketBase once. Deliberate, excluded from the
   non-JS score, but the main day-one friction for existing projects.
9. **Public external integrations are not certified.** Public CA/ACME, real
   OAuth providers and real SMTP relays were exercised with mocks/private CAs
   and MinIO, not production vendors. S3 5xx/403 injection used a proxy.
10. **Zip64 (>4 GiB or >65,535 entries)** archives are valid and verified, but
   the zip64 fallback is not Go's byte layout (normal archives are exact).
11. **S3 wire shape.** Fewer requests in some ranges (Rust ranged GET vs Go
    full+ranged), different thumbnail-read composition, and concurrent part
    order. Status, bytes and cleanup results match.
12. **Async record-dir cleanup.** Go removes the empty record directory ~25–30 ms
    after `204`; Ferrobase does it synchronously. Final state is identical.
13. **Data-dir side files.** `_logs`/auxiliary WAL/SHM file presence depends on
    SQLite journal state; no logical data difference.
14. **Installer launch.** Ferrobase creates the installer row and `.notify/` but
    does not open a browser URL (PocketBase's installer convenience).
15. **`--automigrate`/`migrate collections`/`history-sync`/`update`** remain
    unimplemented (JS migration or online self-update surfaces).
16. **Admin UI branding.** The dashboard is a rebranded copy of the v0.42.3
    bundle (strings, docs URLs, SDK examples, logo/favicons, inline theme).
    Routes and API calls are unchanged, so byte-identical asset parity no longer
    applies. The SDK default store is `ferrobase_auth`; the dashboard superuser
    store stays `__pb_superusers__/<mount>`, so existing sessions survive. This
    is intentional and excluded from the compatibility score.

## Verdict

- **Audited non-JS observable parity: ~99.5 %.**
- **Strict byte/contract parity (non-UI): ~99.5 %** (remaining: 5 order-only
  queries whose Go order is SQLite-plan-dependent — Ferrobase is a deterministic
  superset with exact pagination — plus 1 transport reset, SMTP text, panic
  stack, zip64; the admin UI is intentionally branded, as noted above).
- **Production readiness: ~95 %** (core data/auth/files/realtime/admin/ops are
  solid; external vendor certification and the JS migration boot policy are the
  remaining gates).

Do not quote 100 %: the residuals above are reproducible and intentionally
listed.
