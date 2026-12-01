# T15 — Final docs, parity map and full validation

- **Status:** done (2026-12-01) — T06a/T10 complete, benchmark and capability verdict recorded
- **Blocked by:** T00, T06, T07, T08, T09, T10, T11, T12, T13, T14
- **Blocks:** none

> **Historical ticket — current gates are higher.** The tables below record the
> T15 point-in-time results (1,652/1,663 tests, 283/283 differential cases).
> After the later parity wave the final merged tree is **1,786 workspace tests /
> 537/537 differential cases**; see [`docs/PARITY_STATUS.md`](../../PARITY_STATUS.md)
> and [`docs/release-readiness.md`](../../release-readiness.md). The DELETE
> benchmark in this ticket predates W5/W5b and is superseded by
> **1.48×/1.64×/1.70×** (c=1/8/32); see
> [`docs/bench/README.md`](../../bench/README.md#delete-status).

## Context

After the code and pages land, update the docs so they describe reality, not the plan.

## Scope

- Update `rust-overview`, `rust-database`, `DOCS_PARITY`, audit/RFC links.
- Update the five pages from “unsupported” to “supported” where T06/T07/T08 changed the answer.
- Run site build, link checker, workspace tests, compat suite and backup drill.

## Acceptance

- All links valid; site builds.
- No page claims a capability that lacks a test.
- Final validation results recorded in the ticket.

## Tests

- `cargo fmt --all --check`
- `cargo test --workspace`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `npm run site:build` (includes the 40-page link/anchor check)
- Relevant compat suites (`npm run compat:...` if the Go oracle is available)
- `git diff --check`

## Files

- `website/src/lib/content/*`
- `docs/DOCS_PARITY.md`
- `docs/audit/low-level-alignment.md`
- `README.md`

## Final validation (2026-12-01)

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | PASS |
| `cargo test --workspace` | **1652 passed, 0 failed** across 69 test binaries |
| `cargo clippy --workspace --all-targets -- -D warnings` | PASS after targeted lint cleanup |
| `npm run site:build` | PASS — 40 HTML pages, links/anchors/required files OK |
| `SKIP_BUILD=1 npm run compat:oracle` | **283/283 cases passed at T15**, 0 failed, 0 xfail; current final tree **537/537** |
| `SKIP_BUILD=1 npm run compat:go-boot` | PASS — Go v0.42.3 booted/served/authenticated/restored a Ferrobase data dir; `_migrations` 8/8 before/after |
| `npm run drill:backup` | PASS — **72 checks passed**, 0 failed (backup/restore/crash/lock/durability) |
| `git diff --check` | PASS |

## Docs updated in T15

- `website/src/lib/content/rust-database.html` — 120-reader pool, fixed
  `busy_timeout` vs `--queryTimeout`, retry helpers, public `dbx` section.
- `website/src/lib/content/rust-event-hooks.html` — only Bootstrap/Terminate;
  record variants removed in ABI v2.
- `website/src/lib/content/rust-overview.html` — ABI v2, public dbx subset,
  partial record operations, 120-reader database row.
- `website/src/lib/content/rust-record-operations.html` — partial status:
  public dbx Model/query/DDL, no `app.Save` pipeline; record hooks removed.
- `docs/DOCS_PARITY.md` — corrected Record operations and Event hooks status.
- `docs/audit/low-level-alignment.md` — P0/P1 items resolved/annotated
  (hooks, notify, SQLite profile, MIME, ACME, realtime).
- `docs/specs/dbx-runtime-alignment.md` — implemented state.
- `docs/rfc/0001-dbx-layer.md` — frozen public plugin subset table.
- Ticket tracker and READMEs updated.

## Honest remaining boundaries (not claimed as complete)

- **T06a** is a tested list/read/delete migration slice; aggregate/auth/file
  field/expand/batch record SQL remains raw and is inventoried in the T06a
  ticket. Record hydration still uses rusqlite rows (dbx is the renderer).
- **T10** documents two deviations: `auxiliary.db` uses direct connections (no
  20-connection pool), and request-path adoption of the retry helpers is
  incremental (the profile/retry API itself is tested).
- **T08** removes the never-wired record hook variants rather than emulating
  JavaScript `pb_hooks`; plugin ABI is version 2.
- No JavaScript runtime, `pb_hooks`, Go plugin ABI or JS migrations were added;
  this remains the product boundary.

## Final completion pass (2026-12-01, after T06a/T10)

T06a and T10 were completed after the first validation pass; this supersedes the
earlier T15 record.

| Gate | Result |
|---|---|
| `cargo test --workspace` | **1663 passed / 0 failed** (69 test binaries) |
| `cargo clippy --workspace --all-targets -- -D warnings` | PASS |
| `cargo fmt --all -- --check` | PASS |
| `npm run site:build` | PASS — 40 pages, links/anchors/required files OK |
| `SKIP_BUILD=1 npm run compat:oracle` | **283/283 passed at T15**, 0 failed, 0 xfail; current final tree **537/537** |
| `SKIP_BUILD=1 npm run compat:go-boot` | PASS — Go v0.42.3 boot/authenticate/restore of a Ferrobase dir; `_migrations` 8/8 |
| `npm run drill:backup` | PASS — **72 checks passed**, 0 failed |
| `git diff --check` | PASS |

### T06a / T10 closure

- **T06a**: production record and cascade SQL migrated to `ferrobase_dbx`
  rendering (auth columns, existence, rule/count, insert/update, uniqueness,
  OTP cleanup, back-relations, expand, cascade delete/unset/reference/auth
  side rows). 591 API tests pass; trusted structural skeletons (list
  page/count, `sort.join_sql`, `COUNT(*)`/`SELECT 1` wrappers, `json_each`
  EXISTS, no-op update) are listed in the ticket.
- **T10**: `App` opens `auxiliary.db` with the 20-reader profile; logs
  list/stats/delete/item and retention use it; record read paths use
  `with_conn_retry`. The request-log writer, cron/backup one-shots and
  multi-statement writes remain documented direct/exception paths.
- A fair transaction gate plus per-connection `journal_size_limit` improved
  standalone DELETE concurrency at T15; the remaining gap was closed later by
  W5/W5b (current DELETE 1.48×/1.64×/1.70×).

### Performance verdict

Final `npm run bench:compare` (3 rounds, 1/8/32, loopback, same fixtures;
median paired Rust/Go). **This table is superseded**: the DELETE row was
0.54×/0.27×/0.32× at T15 and is now **1.48×/1.64×/1.70×** after the W5/W5b
fixes — see [`docs/bench/README.md`](../../bench/README.md#delete-status).

| Workload | c=1 | c=8 | c=32 |
|---|---:|---:|---:|
| Health | 1.19× | 1.02× | 1.04× |
| List 50 | 2.11× | 2.79× | 2.93× |
| Filter + sort | 1.86× | 2.79× | 2.59× |
| Create | 1.31× | 1.44× | 1.36× |
| Update | 1.61× | 1.75× | 1.69× |
| **Delete** | **0.54×** | **0.27×** | **0.32×** |

Ferrobase is faster for reads/create/update in this workload. At T15 it was
**slower for DELETE**; that gap was later closed by W5 (warm transaction
connection pool) and W5b (prefix-scoped cleanup), so the current DELETE ratios
are all above 1×. Host load was ~9–11, so absolute req/s is machine-specific;
the per-round directions are consistent.

> The 0.54×/0.27×/0.32× row and the “open performance deviation” wording above
> are **historical**. Current values: 1.48×/1.64×/1.70× (Rust faster 3/3 rounds
> at every level).

### Capability verdict

[`docs/PARITY_STATUS.md`](../../PARITY_STATUS.md) now answers the capability
question explicitly:

- **Yes** for the tested PocketBase observable BaaS contract (REST/SSE/JWT/
  files/dashboard/settings/logs/backups, `pb_data` both directions).
- **No, by design** for the Go/JS extension ABI (`pb_hooks`, goja, Go plugins).
- **Partial** for plugin record CRUD: typed `dbx` reads/writes exist, but no
  public `app.Save`/validation/rule/file pipeline or Record proxy.
- **dbx query layer**: frozen public subset in `ferrobase_plugin_api::dbx`.
