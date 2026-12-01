# Capability parity status

> Target: **PocketBase v0.42.3** (`022d53e`).
> This page answers one question: **does Ferrobase have the same capabilities
> as PocketBase?** It separates the observable BaaS contract from the
> extension ABI and from performance, because those answers differ.

## Verdict

| Question | Answer |
|---|---|
| Can an existing PocketBase client/SDK use Ferrobase unchanged? | **Yes for the tested REST/SSE/JWT/file/dashboard surface** — 537 differential cases pass (537 exact, 0 tracked xfail). |
| Can PocketBase open a Ferrobase `pb_data`, and vice versa? | **Yes** — schema, settings, `_migrations` baseline, records, auth and backups verified in both directions. |
| Does Ferrobase expose PocketBase's **Go/JS extension ABI**? | **No, by design.** No `pb_hooks`, no goja, no Go plugin ABI; Rust compile-time `Plugin` is the extension model. The public record pipeline/proxy foundation is implemented as a Rust API (W22/W23) but is not yet re-exported through the frozen plugin ABI (ABI v3). |
| Does Ferrobase expose a **dbx-style typed query API** to plugins? | **Yes** — frozen `ferrobase_plugin_api::dbx` subset (ABI v2), see T07. |
| Is performance identical? | **Measured, not assumed.** See [`bench/`](bench/) and the summary below; results are machine- and workload-specific. |
| Are all internal Go implementation details identical? | **No.** The contract is replicated; internal library choices differ where they are not observable. |
| Is it ready for GA? | **Release candidate only.** Real vendor certification (P0.3) and the 72-hour soak (P0.4) are still open; see [`release-readiness.md`](release-readiness.md). |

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
| Record CRUD pipeline from plugins (`app.Save`, proxy) | ✅ (Go) | 🚧 foundation implemented / in progress (W22/W23): `ferrobase-record` `Record`/`RecordProxy`/`ProxyRecord` and public `RecordService` find/save/delete exist in `ferrobase-api`; plugin-ABI re-export, record hooks and staged uploads pending | [W22/W23](REMAINING_ALIGNMENT.md), [RFC 0003](rfc/0003-record-service-and-proxy.md) |
| Plugin query API | Go `dbx` (internal) | ✅ frozen `ferrobase_plugin_api::dbx` | [RFC](rfc/0001-dbx-layer.md), [T07](tickets/dbx-runtime-alignment/T07-freeze-and-re-export-the-public-dbx-api.md) |

`🟡` means a deliberately bounded subset, not an untested claim. The strict,
itemized backlog with acceptance criteria is
[`REMAINING_ALIGNMENT.md`](REMAINING_ALIGNMENT.md).

### Core-alignment design records

Foundations have landed; the remaining staged work is in progress:

- [RFC 0002](rfc/0002-core-server-lifecycle.md) — the
  `ServerBuilder`/`RouteTable` custom-route foundation is implemented; the
  plugin `RouteSpec`, `ServeEvent`/`OnServe` lifecycle and CLI adoption remain.
- [RFC 0003](rfc/0003-record-service-and-proxy.md) — the authoritative
  `ferrobase-record` model and Rust-native proxy (no Go reflection) plus the
  public `RecordService` find/save/delete facade are implemented; record hooks,
  staged uploads and the ABI-v3 re-export remain.
- [RFC 0004](rfc/0004-extension-surfaces.md) — the Rust `text/template` subset,
  collection-delete reference pre-scan and truncate-via-cascade are implemented;
  mail integration and the two-phase CLI registry remain.

## Verification gates

Final gates on the merged tree (`2e9519e`):

| Gate | Command | Current result |
|---|---|---|
| Workspace tests | `cargo test --workspace` | **1,790 passed / 0 failed** (3 `#[ignore]` slow runs: two zip64 archives + a store microbenchmark) |
| Differential oracle | `SKIP_BUILD=1 npm run compat:oracle` | **537/537 exact** (0 failed, 0 tracked xfail) |
| Go → Ferrobase data dir | `SKIP_BUILD=1 npm run compat:go-boot` | PASS |
| Backup/restore/crash drill | `npm run drill:backup` | 72/72 passed |
| Release archives | `node tools/release/package.mjs --verify-only --dist /tmp/fb-release-final` | 4/4 targets PASS (checksum, members, payload, `--version`, health/dashboard smoke) — [release-archives.md](release-archives.md) |
| Docker image | `docker build -t ferrobase:local .` + container smoke | **local PASS; clean CI unverified** (P0.1) |
| Site/link check | `npm run site:build` | 40 HTML pages OK |
| Clippy | `cargo clippy --workspace --all-targets -- -D warnings` | clean |
| Format | `cargo fmt --all -- --check` | clean |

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
| Delete | 1.48× | 1.64× | 1.70× |

**DELETE is no longer slower than Go.** The early benchmark measured
0.54×/0.27×/0.32×; two fixes closed that gap:

- **W5** replaced the per-delete connection open/configure with a warm
  transaction-connection pool (cap 4).
- **W5b** scoped local `ObjectStore::list(prefix)` traversal to the prefix
  directory, so file-cleanup cost no longer grows with the total file count.

A fresh 3-round run on the final merge measured 1.48×/1.64×/1.70× with zero
errors and Rust faster in 3/3 rounds at every level. The raw pre-W5
`docs/bench/compare.md` report is kept as a historical snapshot; the current
table is in [`docs/bench/README.md`](bench/README.md#delete-status). The machine
was loaded (load average ~9–11), so absolute req/s is lower than an idle host;
the per-round directions were consistent. This does not change the capability
verdict above.

## Bottom line

For normal PocketBase use — existing clients, REST/SSE, `pb_data`, dashboard,
files, auth, logs, backups — Ferrobase has the same tested capabilities, with
documented deviations in the audit. For **extending** PocketBase with Go or
JavaScript, it deliberately does not; Rust plugins and the frozen dbx API are
the supported equivalent. The public record model, Rust-native proxy and
find/save/delete service are implemented in `ferrobase-api` (W22/W23,
[RFC 0003](rfc/0003-record-service-and-proxy.md)), but they are not yet
re-exported through the frozen plugin ABI; plugin-ABI record hooks, staged
uploads and lifecycle plumbing are still in progress. Release-readiness is a
separate question: the RC is buildable and smoke-tested, but GA still requires
P0.3/P0.4 — see [`release-readiness.md`](release-readiness.md).