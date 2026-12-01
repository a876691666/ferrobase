# T15 — Final docs, parity map and full validation

- **Status:** in progress (2026-12-01) — awaiting T06a/T10 completion + Rust vs PB benchmark
- **Blocked by:** T00, T06, T07, T08, T09, T10, T11, T12, T13, T14
- **Blocks:** none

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
| `SKIP_BUILD=1 npm run compat:oracle` | **283/283 cases passed**, 0 failed, 0 xfail |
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
