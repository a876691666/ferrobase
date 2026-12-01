# T07 — Freeze and re-export the public dbx API

- **Status:** todo
- **Blocked by:** T03, T04, T05
- **Blocks:** T08, T15

## Context

Plugins should get a stable query API, not raw SQL. Freeze the subset now; later changes are breaking.

## Scope

- Decide and document the stable subset (expressions, Builder, Query, Model, ModelQuery, DDL, error).
- Re-export it from `ferrobase-plugin-api`; keep internal-only APIs out.
- Add a plugin example that queries a collection and scans into a model.
- Document Go dbx name ↔ Rust name for every public item.

## Acceptance

- `ferrobase-plugin-api` compiles with the re-exports; a plugin example builds.
- Public items have rustdoc and a Go-name mapping.
- No internal `ferrobase-dbx` type leaks without documentation.

## Tests

- Example build + rustdoc/link check.

## Files

- `crates/ferrobase-plugin-api/src/lib.rs`
- `crates/ferrobase-plugin-api/examples/query.rs`
- `docs/rfc/0001-dbx-layer.md`
