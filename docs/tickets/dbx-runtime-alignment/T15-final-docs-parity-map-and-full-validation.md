# T15 — Final docs, parity map and full validation

- **Status:** todo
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
