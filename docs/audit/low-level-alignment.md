# Low-level library alignment with PocketBase

- **Status:** audit complete, implementation not started.
- **Date:** 2026-12-01.
- **Ferrobase baseline:** `9e75405` (clean tree).
- **PocketBase baseline:** `022d53e` (v0.42.3), checkout at
  `../pocketbase`.
- **Scope:** every functional low-level dependency and every PocketBase
  implementation it replaces. UI assets, the docs build and test tooling are
  recorded separately because they are not shipped in the server runtime.

This audit answers three questions:

1. Which PocketBase low-level implementations have a Ferrobase equivalent?
2. Where Ferrobase uses a different library, is the observable behaviour the
   same?
3. Which differences are internal-only, and which can be seen by clients,
   data directories or operators?

It deliberately does **not** claim that a third-party replacement is
automatically compatible. Each row is evidence-based; statements that rest on
source reading rather than a test are marked.

## Classification

| Code | Meaning |
|---|---|
| **EQ** | Equivalent behaviour, implemented in Rust, matching the PocketBase contract. |
| **DR** | Direct replacement with a third-party Rust crate; behaviour must be verified. |
| **CR** | Custom Rust reimplementation of PocketBase's own code (including ports of Go stdlib behaviour). |
| **MX** | Missing implementation. |
| **UI** | UI/build/test asset; not part of the server runtime contract. |

Exposure: **wire** (HTTP/SSE), **data** (SQLite/files), **ops** (CLI, logs,
ACME, backups), **internal** (not observable by clients).

## Matrix

| # | Area | PocketBase implementation / dependency | Ferrobase implementation / dependency | Class | Exposure | Main gap |
|---:|---|---|---|---|---|---|
| 1 | SQL engine + query builder | `core/db*.go`, `core/db_builder.go`; `dbx v1.13.0`; `modernc.org/sqlite v1.62.0` (SQLite 3.54.1) | `ferrobase-db` (pool, transactions, migrations); `rusqlite 0.43.0` + `libsqlite3-sys 0.40.0` (bundled SQLite 3.54.1), `deadpool 0.13.1` | **DR** engine, **MX** production builder (T01 scaffold) | internal / ops | No dbx analogue; pragma, pool and timeout profile differ |
| 2 | Filter engine | `tools/search/*`; `fexpr v0.7.0` | `ferrobase-filter` (lexer/parser/AST/render/resolver); `ferrobase-schema/src/filter.rs` resolver | **CR** | wire | Custom parser diagnostics; two accepted extensions |
| 3 | Schema / collections / records | `core/*_model.go`, `collection_query.go`, `record_query*.go`, `collection_record_table_sync.go`; `ozzo-validation v4.4.1`; 88 `On*` hooks | `ferrobase-schema`, `ferrobase-core/{collections,system,view_fields}`, `ferrobase-api/{records,collections,cascade,view_query}` | **CR** | wire / data | 88 PB hooks; ABI v3 exposes lifecycle, settings/backup/collection, model, record, mailer, file and realtime kinds (record and model hooks fire from the shared pipeline for HTTP and `RecordService`; model hooks cover records, collection writes and `_logs` request-activity rows, while other arbitrary tables have no generic write pipeline yet); no JSON request/query interception; validation parity asserted, not fully proven |
| 4 | Auth / JWT / crypto / password / OTP / OAuth2 / rate limit | `core/record_tokens.go`, `record_model_auth.go`, `mfa_model.go`, `otp_model.go`; `tools/security/*`; `tools/auth/*`; `golang-jwt/jwt/v5`, `x/crypto` | `ferrobase-auth`, `ferrobase-api/{auth,oauth2,mfa,otp,rate_limit}`, `ferrobase-core/crypto`; `jsonwebtoken 12.0.0`, `bcrypt 0.19.3`, `aes-gcm 0.10.3`, `totp-rs 6.0.0`, `reqwest 0.12.28` | **DR + CR** | wire | JWT string not byte-identical; TOTP is a Ferrobase extension |
| 5 | Files / S3 / thumbnails / MIME | `tools/filesystem/*`, `apis/file.go`; `imaging v1.6.2`, `x/image`, `mimetype v1.4.16` | `ferrobase-files` (storage, S3, object store, thumbs, codecs, deflate, MIME), `ferrobase-api/files.rs`; `image 0.25.10`, `infer 0.22.0`, `mime_guess 2.0.5`, `reqwest` | **CR + DR** | wire / data / ops | content-only MIME ported from mimetype v1.4.16 (documented exotic fallbacks); thumbnail byte identity is Go/arch-bound |
| 6 | Realtime SSE / broker | `apis/realtime.go`, `tools/subscriptions/*` | `ferrobase-realtime`, `ferrobase-api/realtime.rs`; `tokio` channels | **CR** | wire | Slow-client default now blocks like PB (drop is opt-in) |
| 7 | Mail / SMTP / templates | `tools/mailer/*`, `mails/*`, `tools/template/*`; `mailyak/v3`, `x/net` | `ferrobase-jobs/mailer/*`, `ferrobase-api/{mail_templates,record_mails,email_api}`; `lettre 0.11.24` for SMTP primitives | **CR** | wire / ops | Hand-built MIME; no general template engine |
| 8 | Cron / backups / ZIP / logs / settings | `tools/cron/*`, `core/backup*.go`, `tools/archive/*`, `tools/logger/*`, `core/settings_model.go` | `ferrobase-jobs/{cron,backup,logs}`, `ferrobase-core/{cron,backup,restore,settings,store}`, `ferrobase-api/{ops,logs,settings,request_log}`; `zip`, `crc32fast`, `md-5`, `chrono-tz` | **CR** | data / ops | Notify watcher implemented (T09); console format aligned (T14); backup drill pending |
| 9 | TLS / ACME / HTTP middleware / CORS / limits | `apis/serve.go`, `apis/middlewares*.go`; Go `net/http`, `x/crypto/acme/autocert` | `ferrobase-cli/{tls,main}`, `ferrobase-api/{router,body_limit,rate_limit,connection,request_log}`; `axum`, `axum-server`, `rustls`, `rustls-acme`, `rcgen`, `tower-http` | **DR + CR** | wire / ops | Go autocert.DirCache interop implemented (T12); per-host Go cache merge limitation documented; streamed 413 behaviour |
| 10 | CLI / migrations | `cmd/*`, `plugins/migratecmd/*`, `core/migrations_runner.go`; `cobra`, `goja` | `ferrobase-cli/{main,migrate,tls}`, `ferrobase-db` migrations; `clap 4.6.10` | **DR + CR** | data / ops | No JS/TS migrations; `update` refuses by design |
| 11 | Dashboard / UI | PocketBase dashboard (Go `embed`) | `ferrobase-ui` embeds a rebranded PocketBase dashboard | **UI** | wire (static) | Branding only; not a library-parity target |
| 12 | Docs site / test tooling | SvelteKit upstream site; Go tests | `website/` SvelteKit; Node compat harness, Playwright | **UI** | none (not shipped) | Not a server-runtime dependency |

## What is verified aligned

- **SQLite engine version:** both sides bundle SQLite **3.54.1**. JSON1,
  `json_each`, `strftime`, window functions and the SQL dialect are the same.
- **Filter semantics:** 16 time macros, both token functions
  (`strftime`, `geoDistance`), 16 operators including the `?` variants, and
  the `:lower`, `:each`, `:length`, `:isset`, `:changed` modifiers are
  implemented. Query/schema fuzzing previously reached 100% semantic parity.
- **System schema:** the six bootstrap/system collections, the 14 field types,
  the `pbc_…`/`_pb_users_auth_` ids and the 8 built-in `_migrations` rows match.
- **Auth wire format:** JWT claim set, bcrypt `$2a$` cost 10, AES-GCM settings
  envelope, MFA/OTP handshake, 32 OAuth2 provider records and rate-limit
  envelopes are reproduced. JWT header ordering differs, so token strings are
  semantically rather than byte-identical.
- **Files:** storage layout, `.attrs` sidecars, filename normalization, S3
  SigV4/multipart, protected file tokens, range/conditional responses and the
  ZIP/backup layout are Rust reimplementations of PocketBase behaviour.
- **Realtime framing:** SSE frame format, `PB_CONNECT`, topics, subscription
  options, idle/max lifetime are byte-compatible.
- **Settings:** all nine top-level keys and encrypted-secret redaction match.

## Divergences that need action

### P0 — silent correctness traps

1. **Record hooks — re-added in ABI v3 (supersedes the T08 removal).**
   `HookKind` now lists the lifecycle, settings/backup/collection, model,
   record, request-level record, mailer, file and realtime kinds (36 variants);
   `AppHooks` has before/success/error record
   slots plus the five `OnRecord*Request` slots, and `ABI_VERSION = 3`. The
   pipeline record hooks fire from the shared pipeline
   (`record_hooks.rs`) for both HTTP and `RecordService`, and the request-level
   hooks fire at the start of the HTTP REST handlers; model hooks cover
   records, collection writes and `_logs` request-activity rows; no variant is
   a silent no-op. JavaScript `pb_hooks` request/query interception remains
   intentionally unsupported, which is why the generic `OnRecords*Query` kinds
   are still absent.
2. **Notify watcher (resolved by T09).**
   PocketBase watches `<dataDir>/.notify/` and reloads settings/collections
   when another process writes them. Ferrobase now watches the same directory
   with the `notify` crate and writes the matching marker files from
   `save_settings`/collection saves, so out-of-band CLI/API changes are
   hot-reloaded.
3. **SQLite operating profile — resolved at the DB layer (T10).**
   Pragmas (`journal_size_limit(200000000)`, `cache_size(-32000)`,
   `_defensive=1`, WAL), fixed 10-second `busy_timeout` separate from
   `--queryTimeout`, the 12-attempt busy retry API and the 120-connection read
   pool are implemented and tested. The auxiliary database still uses direct
   `rusqlite` connections (no pool); request-path adoption of the retry
   helpers is incremental.

### P1 — observable wire/data differences

4. **MIME detection — resolved for the main formats (T11).** Detection is
   content-only and ports `mimetype v1.4.16`'s ZIP/Ogg/APNG/EOT/TTC/text
   signatures; a documented fallback list covers exotic `infer`-only formats.
   `Content-Type`, `.attrs` and `Content-Disposition` now ignore filename
   extensions and client hints, matching PocketBase.
5. **ACME cache format — resolved with a documented edge (T12).** Go
   `autocert.DirCache` names/contents are read and mirrored; a normal binary
   switch reuses the certificate. A PocketBase cache with separate per-host
   certificates cannot be merged without re-issuance; startup warns
   explicitly instead of silently ignoring it.
6. **Realtime slow clients — resolved (T13/W19).** PocketBase's channel is
   unbuffered, but `apis/realtime.go` dispatches every broadcast with
   `routine.FireAndForget(func() { client.Send(message) })`, so a mutation never
   waits for a slow consumer. Ferrobase now mirrors that with one unbounded
   outbox per client: `Client::send` appends and returns, the connection task is
   the single ordered consumer, and a stalled client only grows its own queue.
   The 64-slot bounded buffer, the `SlowClientPolicy` wait/drop/disconnect
   modes, the opt-in wait deadline and the concurrent `join_all` fan-out were
   removed; see `crates/ferrobase-realtime/src/broker.rs`.
7. **Filter parser diagnostics.** Semantics are covered; exact error text and
   positions are not. `:upper` and `:excerpt` are accepted Ferrobase
   extensions that PocketBase rejects.

### P2 — ops/internal differences

8. **SMTP/MIME.** Hand-built MIME over `lettre` primitives; no fuzzing against
   exotic SMTP servers. `FERROBASE_SMTP_CA_FILE` is an added knob.
9. **Thumbnail byte identity.** Hand-ported codecs and a Go `compress/flate`
   port target byte identity, but the result is bound to Go 1.27 codegen and
   host architecture. Pixel output is equivalent; byte-for-byte output is
   fragile across upgrades.
10. **Console logs.** `tracing-subscriber` output differs from PocketBase's
    coloured `slog` request tree. Log-scraping only.
11. **No JS hooks, `pb_hooks`, JS/TS migrations.** Deliberate product boundary
    (ADR 0002/0005). The audit treats this as an explicit exception, not a
    backlog item; the CLI rejects the files loudly.

## Dependency inventory method

- PocketBase versions were read from `../pocketbase/go.mod`; its internal
  packages were mapped to the Ferrobase modules that replace them.
- Ferrobase versions were read from the workspace `Cargo.lock` (406 resolved
  packages at this baseline). The matrix groups them by functional area rather
  than listing every transitive crate; `cargo tree -p <crate>` remains the
  authoritative per-area list.
- UI, docs and test tooling are separated in rows 11–12. They are not part of
  the server binary and are not compatibility surfaces; changing them cannot
  change the HTTP contract.

## Dependency classes

The workspace resolves 406 crates at this baseline. The table below groups the
ones that implement a PocketBase-facing behaviour; transitive crates are
covered by their parent's row and can be listed with `cargo tree -p <crate>`.

| Class | Ferrobase crates / packages | PocketBase counterpart |
|---|---|---|
| SQL / data | `rusqlite`, `libsqlite3-sys`, `deadpool`, `serde_json`, `zip`, `crc32fast`, `md-5` | `modernc.org/sqlite`, `dbx`, Go `archive/zip`, `compress/flate` |
| Auth / crypto | `jsonwebtoken`, `bcrypt`, `aes-gcm`, `totp-rs`, `rand`, `sha2` | `golang-jwt/jwt/v5`, `x/crypto`, Go `crypto/*` |
| HTTP / TLS | `axum`, `axum-server`, `hyper`, `rustls`, `rustls-acme`, `rcgen`, `tower-http`, `reqwest` | Go `net/http`, `autocert`, `x/oauth2` |
| Files / imaging | `image`, `infer`, `mime_guess`, `reqwest` | `imaging`, `x/image`, `mimetype`, custom S3 |
| Mail | `lettre` (SMTP primitives only) | `mailyak`, `net/smtp` |
| Jobs / time | `chrono`, `chrono-tz` | Go `time`, `tools/cron` |
| UI / docs / tests | PocketBase dashboard assets, SvelteKit, Playwright, Node harness | PocketBase dashboard, SvelteKit docs, Go tests |

The UI/docs/test class is deliberately outside the runtime contract: changing
it cannot change the HTTP/SSE API or the on-disk data model.

## Uncertainties

- Parser error-string parity is not tested end to end.
- ACME cache incompatibility is inferred from the two libraries' formats, not
  exercised by a test.
- The 88-hook count comes from Ferrobase's generated tracker, not a parsed
  PocketBase symbol list; the important fact (36 wired `HookKind` variants,
  including the 13 model kinds and five request-level kinds) is verified in
  code.
- `:upper`/`:excerpt` acceptance is confirmed from the filter crate, not from
  a live API case.
- Thumbnail byte-identity depends on the Go/rustc version and CPU; it is not a
  stable protocol.
- MIME differences are a function of the two signature databases; no
  cross-database fixture exists yet.

## Follow-up

The design decisions for the query layer, strictness and self-implemented
scope are recorded in [`docs/rfc/0001-dbx-layer.md`](../rfc/0001-dbx-layer.md).
