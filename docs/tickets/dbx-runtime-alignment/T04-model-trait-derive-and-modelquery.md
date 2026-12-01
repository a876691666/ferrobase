# T04 — Model trait, derive and ModelQuery

- **Status:** todo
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

## Files

- `crates/ferrobase-dbx/src/model.rs`
- `crates/ferrobase-dbx-derive/src/lib.rs`
- `crates/ferrobase-dbx/tests/model.rs`
- `Cargo.toml`
