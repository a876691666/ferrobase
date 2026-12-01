# T07 — Freeze and re-export the public dbx API

- **Status:** done (2026-12-01)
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

## Implementation notes

- Frozen subset re-exported as `ferrobase_plugin_api::dbx`; no internal
  `BuildContext`/quoting/placeholder helpers leak.
- Rustdoc module page documents the Go dbx ↔ Rust name mapping and the
  deliberate exclusions.
- `crates/ferrobase-plugin-api/examples/query.rs` opens a temp SQLite DB,
  inserts a row through `SqliteBuilder`, then queries it with
  `Builder::model`/`ModelQuery` and a derived `Model`.
- `ferrobase-dbx` is a direct dependency; `ferrobase-db`/`serde_json`/`tokio`
  are dev-dependencies for the example only.

## Validation

- `cargo check -p ferrobase-plugin-api --examples` — clean.
- `cargo run -p ferrobase-plugin-api --example query` — prints the rendered
  query and succeeds.
- `cargo test -p ferrobase-plugin-api` — passes.
- `RUSTDOCFLAGS="-D warnings" cargo doc -p ferrobase-plugin-api --no-deps` —
  clean.
- `cargo fmt --all -- --check` — clean.
