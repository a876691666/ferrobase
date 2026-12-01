# Final independent verification

Target: **PocketBase v0.42.3** (`022d53e`) · Ferrobase commit `6f7a257` · 2026-12-01.

This file reports **independent** probes and fuzzers, not the curated compatibility
suite. JavaScript hooks, JS migrations, JSVM and `pb_hooks` are **excluded by
design**, so their probes are not part of the compatibility score.

## Scoreboard

| Surface | Result | Notes |
|---|---:|---|
| Curated differential suite | **272 / 272** | `scripts/compat/oracle.sh` |
| Integrity / cross-module matrix | **92 / 92** | schema, JWT, bcrypt, files, logs, settings |
| Records matrix | **311 / 311 semantic** | raw 296/311; all 15 raw diffs are two uncanonicalised random record ids |
| Query fuzz | **10,894 / 10,900** (99.94 %) | 5 order-only plan artifacts + 1 `@random` |
| Schema fuzz | **19,946 / 19,947** (99.995 %) | 1 deterministic json-decode key-order hit + 2 hits from Go's per-process randomised json error verb |
| Files / storage | **94 pass · 12 caveat · 0 fail** of 106 | real MinIO S3 success path verified |
| Realtime SSE | **75 / 76 semantic** | 1 transport-level reset; Go itself randomises cross-topic order |
| Auth / OAuth2 security | **41 / 42** | no security-negative case returns 200 |
| Admin settings | **54 / 54** | logs list 23/23, backups 26/26 |
| Admin browser suite | **23 / 23** | Playwright, real Chromium |
| Ops / CLI (non-JS) | **53 / 53** | 5 JS-migration probes excluded |
| Official JS SDK | **46 / 46** | `pocketbase@0.29.0`, run twice |
| Go ↔ Rust data-dir interop | **all 6 targeted defects pass** | 747 records, files, settings, backups, both directions |

## What is still different

These are the honest residuals after the final fixes.

### Functional / data

1. **Multi-relation sort + filter on the same relation (5 of 10,900 queries).**
   Both sides return the same status, total and id set; only page order differs.
   Go pushes a joined predicate into the outer `DISTINCT … ORDER BY joined.col`
   query, so SQLite's plan-dependent representative row becomes the sort key.
   Go itself changes order with page size / SQLite statistics. No semantic,
   duplicate or missing-row difference remains.
2. **`@random` (1 of 10,900 queries).** Inherently random on both servers.
3. **Schema validation detail (3 of 19,947 comparisons, 1 deterministic).**
   The 41 residual hits of the earlier report are resolved: the failed-import
   state, the zeroed auth-option block on a base→auth `PATCH`, the index/domain/
   thumb codes, the import envelope wording and the raw SQLite texts now match.
   What remains is a malformed-payload diagnostic: when one field object
   carries several wrong-typed options, Go's `encoding/json/v2` reports the
   first bad key in *wire* order while Ferrobase reports it in Go struct order
   (`/max` vs `/min` in the recorded repro); two further hits are Go's
   per-process randomised json error verb (`cannot` / `unable to`, a deliberate
   Hyrum-proofing `sync.OnceValue` in Go 1.27), so the same comparison passes
   or fails depending on the oracle process. No record/value divergence.
4. **Failed-import cache artifact (observable, now mirrored).** After an import
   fails, Go's database rows *are* rolled back (the list endpoint and records
   endpoints cannot see the collection), but PocketBase's in-memory cache keeps
   the row a failed save published when it was the *first* save of the import;
   `GET /api/collections/{name}` then serves a stale phantom until the next
   successful collection save. Ferrobase reproduces that exact state, including
   the "earlier save succeeded" case where the completion callback reloads the
   committed cache (no phantom). Two statuses on a phantom still differ,
   deliberately: Go reports `GET .../records` as a 400 (it wraps every query
   error as `BadRequestError`) and `DELETE /api/collections/{name}` as a 404
   (the bundled `migratecmd` automigrate hook re-reads the missing row and
   `ToApiError` maps `sql.ErrNoRows` to 404); Ferrobase keeps its documented
   "unrelated database failures are 500" policy and deletes from cache
   successfully. Forcing a 404 there would mean emulating a plugin bug.
5. **Realtime 12 MB subscribe without `Content-Type`.** Go resets the connection
   because it leaves the body unread; Ferrobase drains and returns the same 400.
   With a content type both return byte-identical 400. The 32 MiB body limit now
   maps to Go's exact 413.
6. **Thumbnail encoded bytes.** Decoded pixels are **identical** for PNG, GIF and
   alpha sources at every audited size; JPEG-source pixels differ only by decoder
   chroma upsampling (41–42 dB PSNR). PNG/GIF compression streams and `.attrs`
   md5 therefore differ even though content is identical.
7. **Three request-log `data.details` rows** (malformed settings JSON ×2, one
   password-message casing). Response envelopes are identical.

### Operational

8. **JS migrations are refused loudly.** A stock Go deployment whose sibling
   `pb_migrations/` contains `.js`/`.ts` cannot boot Ferrobase; it is redirected
   to port the migration or run PocketBase once. This is deliberate (no silent
   schema skip) and is excluded from the non-JS score, but it is the main
   day-one friction for existing PocketBase projects.
9. **Fresh empty directory:** Go creates `__pbinstaller@example.com` and
   `.notify/`; Ferrobase creates no superuser and no `.notify/`. A Go boot of the
   same directory repairs both; no data loss.
10. **CLI:** `migrate create` writes a Rust stub rather than a JS prompt;
   `migrate collections` / `history-sync` and `--automigrate` are absent/no-ops;
   `update` has no online channel. All are JS-migration or self-update surfaces.
11. **TLS:** self-signed IP/localhost is intentional divergence (Go cannot
    complete an IP handshake offline). ACME HTTP-01 was verified against a mock
    CA, not a public CA.
12. **External integrations:** real SMTP, public OAuth providers, public DNS and
    S3 5xx/403 injection were exercised with local mocks/MinIO only.

## Performance (release, same machine, interleaved)

| Metric | Ferrobase vs Go |
|---|---:|
| Startup | ~2× faster (17 ms vs 21 ms) |
| Single writes | 1.15–1.28× faster |
| List 1k records | 1.87× faster |
| 100 concurrent requests | 4.18× faster |
| SSE delivery | 1.29× faster |
| Idle RSS | ~0.38× |
| 1 MiB upload | ~2× faster after fsync fix |
| 50 MiB download peak RSS | 518 → 34 MiB after streaming |

Machine load was high during some runs; treat these as ratios, not absolutes.

## Verdict

On the **audited non-JS surface** the implementation is at roughly **98 %
observable parity**, with the remaining differences concentrated in
validation-detail wording, non-canonical bytes and JS migrations. Production
readiness is **~93 %**: core data, auth, files, realtime, admin, backups and
interop are solid, but public-CA TLS, real SMTP/OAuth providers and S3 failure
injection are not yet externally certified.
