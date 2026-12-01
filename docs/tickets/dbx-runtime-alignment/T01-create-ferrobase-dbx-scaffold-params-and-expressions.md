# T01 — Create ferrobase-dbx scaffold, Params and expressions

- **Status:** done (2026-12-01)
- **Blocked by:** none
- **Blocks:** T02, T05

## Context

There is no query builder. Start with the pure value layer: ordered params, expressions, named placeholder parsing, identifier quoting. This ticket must not touch core call sites.

## Scope

- Add workspace member `crates/ferrobase-dbx` with `Cargo.toml` and `src/lib.rs`.
- Implement `Params` (ordered map, JSON values), `Expression` trait, `HashExp`, `NewExp`, `SqlExpr { sql, params }`, `and/or/not`, `in_/not_in`, `like/or_like/not_like/or_not_like`, `exists/not_exists`, `between/not_between`.
- Implement named `{:name}` parsing, single-bind reuse, `?N` placeholder generation, identifier quoting (`"..."`, escaped quotes).
- Unit tests for placeholder numbering, repeated names, quoting, empty params, NULL, booleans and JSON values.

## Validation

- `cargo test -p ferrobase-dbx`: 11 integration tests + 1 doctest pass.
- `cargo clippy -p ferrobase-dbx --all-targets -- -D warnings` passes.
- `cargo fmt --all` applied.
- API covers `Params`, `Expression`, `HashExp`, `NewExp`, `And`/`Or`/`Not`, `is_in`/`not_in`, `like`/`not_like`, `between`/`not_between`, `exists`/`not_exists`, quoting and `?N` placeholders.

## Acceptance

- `cargo test -p ferrobase-dbx` passes.
- No `format!` interpolation of values; all values bound.
- Public API compiles with a small doctest/example.

## Tests

- Unit tests for expressions/placeholders/quoting.

## Files

- `Cargo.toml`
- `Cargo.lock`
- `crates/ferrobase-dbx/Cargo.toml`
- `crates/ferrobase-dbx/src/lib.rs`
- `crates/ferrobase-dbx/src/params.rs`
- `crates/ferrobase-dbx/src/expression.rs`
