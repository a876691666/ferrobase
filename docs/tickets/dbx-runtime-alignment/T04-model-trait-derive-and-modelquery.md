# T04 — Model trait, derive and ModelQuery

- **Status:** done (2026-12-01)
- **Blocked by:** T02
- **Blocks:** T06, T07

## Context

Go dbx uses reflection for Model. Rust gets an explicit trait plus derive. ModelQuery reads a table and scans rows into the model; no runtime schema inference.

## Scope

- Add `Model` trait (`table_name`, `primary_key`, `db_export`, `db_load`).
- Add `ferrobase-dbx-derive` proc-macro or a `derive` feature that generates the trait from field attributes.
- Add `ModelQuery` with `one`, `all`, filters, ordering and paging.
- Tests: manual impl, derive impl, NULL/JSON fields, unknown columns.

## Acceptance

- ModelQuery reads and writes a typed struct against SQLite.
- Derive output is checked against a `Collection` field list in a test.
- No reflection or `serde_json::Value`-only model path is required.

## Tests

- Derive/unit/integration tests.

## Implementation notes

- `Model` follows the RFC signature (`table_name`, `primary_key`,
  `db_export`, `db_load`). Documented deviations: `Row` owns its values, so
  `db_load` takes `&Row` (the RFC sketch shows `Row<'_>`); `ModelQuery::one`
  returns an owned model built from `Default::default()` + `db_load` instead of
  mutating a `&mut M`, and `all` uses the same factory. A model used with
  `ModelQuery` therefore also implements `Default`.
- `ModelQuery` wraps `SelectQuery`: `one`, `all`, `where_`, `and_where`,
  `or_where`, `order_by`, `limit`, `offset`, plus `select_query`/`to_sql` for
  inspection. It selects `*` from the model table, so a renamed/skipped model
  never changes the SQL column list; unknown columns in the table are ignored.
- `Builder::model` resolves a `ModelQuery` from a model instance (Go
  `Builder.Model`). It is generic with a `where Self: Sized` bound so `Builder`
  stays object safe for the T03 routing builder.
- `ferrobase-dbx-derive` is a workspace proc-macro crate (`syn`, `quote`,
  `proc-macro2`), re-exported by `ferrobase-dbx` through the default `derive`
  feature. `#[derive(Model)]` supports `#[dbx(table = "...", primary_key =
  "...")]` (table required; primary key defaults to `"id"`) and field
  `#[dbx(rename = "...", skip)]`; default column names are the Rust field
  names. It rejects generics, tuple/unit structs, duplicate columns, `skip` +
  `rename`, unknown attributes and empty names with compile errors.
- `#[derive(Model)]` also generates `FromRow` so the same struct works with
  `SelectQuery::one`/`all` and `Query::one`. Skipped fields are filled with
  `Default::default()` in that impl; do not hand-write `FromRow` for a derived
  model.
- Value conversion is the explicit `FromValue`/`ToValue` pair; `ToValue` is
  fallible so a value that cannot be represented is reported. Because `Row`
  exposes SQLite's storage shape (TEXT stays text), `value: Value` fields see a
  JSON column as a string. `Json<T>` is the opt-in wrapper that serializes to
  JSON text on export and parses it on load, with
  `DbxError::InvalidJson` for malformed documents.
- `ferrobase-schema` is a dev-dependency only; the parity test compares the
  derived table name and column set with a `Collection` field list.

## Validation

- `cargo fmt --all` — clean (`--check` passes).
- `cargo test -p ferrobase-dbx` — 14 unit tests, 9 `tests/crud.rs`, 10
  `tests/ddl.rs`, 11 `tests/expressions.rs`, 10 new `tests/model.rs` and 12
  doctests pass (66 total).
- `cargo test -p ferrobase-dbx-derive` — 10 derive unit tests pass (attribute
  parsing, expansion, duplicate-column/generic/tuple/rename+skip errors).
- `cargo clippy -p ferrobase-dbx --all-targets -- -D warnings` and
  `cargo clippy -p ferrobase-dbx-derive --all-targets -- -D warnings` — clean.
- `cargo check -p ferrobase-dbx --no-default-features` — clean (derive feature
  really is optional).
- `RUSTDOCFLAGS="-D warnings" cargo doc -p ferrobase-dbx-derive --no-deps` —
  clean. The same command for `ferrobase-dbx` still reports three pre-existing
  T02 intra-doc links (`crate::and`/`crate::or` in `query.rs`, the `RawExpr`
  module self-link); T04 adds no new doc warnings.
- ModelQuery write/read path is exercised end to end: `db_export` →
  `Builder::insert` → `ModelQuery::one`/`all` and derive-generated `FromRow`
  against a temporary SQLite database, including NULL, JSON, renamed, skipped
  and unknown columns.

## Files

- `crates/ferrobase-dbx/src/model.rs`
- `crates/ferrobase-dbx/src/query.rs`
- `crates/ferrobase-dbx/src/builder.rs`
- `crates/ferrobase-dbx/src/error.rs`
- `crates/ferrobase-dbx/src/lib.rs`
- `crates/ferrobase-dbx/Cargo.toml`
- `crates/ferrobase-dbx-derive/Cargo.toml`
- `crates/ferrobase-dbx-derive/src/lib.rs`
- `crates/ferrobase-dbx/tests/model.rs`
- `Cargo.toml`, `Cargo.lock`