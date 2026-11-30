# Progress log

Short, evidence-based entries. The chat brief mirrors the latest entry.

## 2026-11-30 — M0 baseline

- Rust workspace (12 crates), bootstrap, SQLite bootstrap schema, typed hooks.
- `/api/health`, 404 and CORS responses byte-identical to PocketBase v0.42.3.
- Compat matrix generator + generated checklists (199 App methods, 88 hooks,
  58 routes, 14 field types).
- Verification: `cargo test --workspace` green; Go oracle diff; commit `db973d1`.

## 2026-11-30 — M1 foundation

- `ferrobase-db`: serialized writer + read pool, transactions, `MigrationsRunner`
  with `_migrations` bookkeeping and rollback tests.
- `ferrobase-core`: PocketBase-shaped `Settings` (9 top-level keys) with
  defaults captured from a real v0.42.3 instance; `_params` load/create/save;
  `App` holds an `ArcSwap` snapshot.
- `ferrobase-api`: admin UI mounted at `/_/`; production uses PocketBase cache
  policy, `--dev` uses development cache policy.
- Verification: core 10 tests, db 3 tests, api 7 tests, UI 17 integration tests;
  `/_/`, `/_`, `/_/index.html` and an asset compared against Go.
- Commit `65148ae`.

## Open items

- `Accept-Ranges`/`Range`/`ETag` for UI assets (M5).
- Collections/system tables + settings/collections API (M1 wave 2).
- 8 lane reports: filter, schema, auth, realtime, files, jobs, UI (done),
  differential harness.
