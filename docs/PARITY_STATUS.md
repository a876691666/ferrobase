# Capability parity status

> Target: **PocketBase v0.42.3** (`022d53e`).
> This page answers one question: **does Ferrobase have the same capabilities
> as PocketBase?** It separates the observable BaaS contract from the
> extension ABI and from performance, because those answers differ.

## Verdict

| Question | Answer |
|---|---|
| Can an existing PocketBase client/SDK use Ferrobase unchanged? | **Yes for the tested REST/SSE/JWT/file/dashboard surface** — 283/283 differential cases pass. |
| Can PocketBase open a Ferrobase `pb_data`, and vice versa? | **Yes** — schema, settings, `_migrations` baseline, records, auth and backups verified in both directions. |
| Does Ferrobase expose PocketBase's **Go/JS extension ABI**? | **No, by design.** No `pb_hooks`, no goja, no Go plugin ABI; Rust compile-time `Plugin` is the extension model. |
| Does Ferrobase expose a **dbx-style typed query API** to plugins? | **Yes** — frozen `ferrobase_plugin_api::dbx` subset (ABI v2), see T07. |
| Is performance identical? | **Measured, not assumed.** See [`bench/`](bench/) and the summary below; results are machine- and workload-specific. |
| Are all internal Go implementation details identical? | **No.** The contract is replicated; internal library choices differ where they are not observable. |

## Capability matrix (observable contract)

| Capability | PocketBase v0.42.3 | Ferrobase | Evidence |
|---|---|---|---|
| Health, CORS, security headers, error envelope | ✅ | ✅ | `tests/compat/cases/00_*`, `01_*` |
| Collections CRUD/schema/view/import | ✅ | ✅ | `tests/compat/cases/10_*` … `14_*`, `103_collections_api.json` |
| Records CRUD, filters, sort, expand, fields | ✅ | ✅ | `tests/compat/cases/20_*` … `60_*` |
| Auth: password, OTP, OAuth2, MFA, impersonate | ✅ | ✅ | auth/API tests + compat auth cases |
| Realtime SSE: connect, subscribe, rules, filters | ✅ | ✅ | realtime tests + compat cases |
| Files: local/S3, thumbnails, tokens, range | ✅ | ✅ | files tests + compat file cases |
| Logs, cron, backups, settings, SQL endpoint | ✅ | ✅ | jobs/API tests + compat `logs.*`, `backups.*`, `settings.*` |
| Admin dashboard routes/API calls | ✅ | ✅ | branded build, 23/23 Playwright |
| Migrations (`_migrations`, Go history) | ✅ | ✅ Go baseline accepted, Rust migrations compile-time | compat go-boot + CLI tests |
| JS hooks / `pb_hooks` / JS migrations | ✅ (Go) | ❌ intentional product boundary | [ADR 0005](adr/0005-no-js-migrations.md) |
| Go plugin ABI / dynamic loading | ✅ (Go) | ❌ replaced by Rust `Plugin` | [rust-overview](../website/src/lib/content/rust-overview.html) |
| Record CRUD pipeline from plugins (`app.Save`, proxy) | ✅ (Go) | 🟡 typed dbx reads/writes; no full validation/rule/file/realtime pipeline | [T06a](tickets/dbx-runtime-alignment/T06a-migrate-record-api-paths-to-dbx.md) |
| Plugin query API | Go `dbx` (internal) | ✅ frozen `ferrobase_plugin_api::dbx` | [RFC](rfc/0001-dbx-layer.md), [T07](tickets/dbx-runtime-alignment/T07-freeze-and-re-export-the-public-dbx-api.md) |

`🟡` means a deliberately bounded subset, not an untested claim. The exact
remaining record-SQL categories and SQLite auxiliary-pool deviations are listed
in the T06a/T10 tickets.

## Verification gates

| Gate | Command | Current result |
|---|---|---|
| Workspace tests | `cargo test --workspace` | final run after T06a/T10: recorded in [T15](tickets/dbx-runtime-alignment/T15-final-docs-parity-map-and-full-validation.md) |
| Differential oracle | `SKIP_BUILD=1 npm run compat:oracle` | 283/283 passed |
| Go → Ferrobase data dir | `SKIP_BUILD=1 npm run compat:go-boot` | PASS |
| Backup/restore/crash drill | `npm run drill:backup` | 72/72 passed |
| Site/link check | `npm run site:build` | 40 pages OK |
| Clippy | `cargo clippy --workspace --all-targets -- -D warnings` | clean |

## Performance

Performance is **not** implied by compatibility. The benchmark
([`tools/bench/compare.mjs`](../tools/bench/compare.mjs)) starts both servers on
fresh data dirs, seeds identical fixtures and runs the same HTTP workloads
(health, list, filtered list, create, update, delete) with warmups and three
rounds. Full methodology and caveats: [`docs/bench/`](bench/README.md).

Median paired ratio, Rust/Go (3 rounds, 1/8/32 concurrent clients):

| Workload | c=1 | c=8 | c=32 |
|---|---:|---:|---:|
| Health | 1.19× | 1.02× | 1.04× |
| List 50 | 2.11× | 2.79× | 2.93× |
| Filter + sort | 1.86× | 2.79× | 2.59× |
| Create | 1.31× | 1.44× | 1.36× |
| Update | 1.61× | 1.75× | 1.69× |
| Delete | **0.54×** | **0.27×** | **0.32×** |

Reads/create/update are faster in this workload; **DELETE is consistently
slower than Go** and is recorded as an open performance deviation, not hidden.
The machine was loaded (load average ~9–11), so absolute req/s is lower than an
idle host; the per-round directions were consistent. This does not change the
capability verdict above.

## Bottom line

For normal PocketBase use — existing clients, REST/SSE, `pb_data`, dashboard,
files, auth, logs, backups — Ferrobase has the same tested capabilities, with
documented deviations in the audit. For **extending** PocketBase with Go or
JavaScript, it deliberately does not; Rust plugins and the frozen dbx API are
the supported equivalent.