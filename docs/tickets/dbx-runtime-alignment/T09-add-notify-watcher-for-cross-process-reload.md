# T09 — Add .notify watcher for cross-process reload

- **Status:** done (2026-12-01)
- **Blocked by:** none
- **Blocks:** T15

## Context

PB watches <dataDir>/.notify/; Ferrobase creates the directory but never watches it. A running server misses settings/collections written by another process.

## Scope

- Add a filesystem watcher (Rust crate or polling fallback) on `<dataDir>/.notify/`.
- Reload settings and collections through the existing App methods; keep in-process reload behavior.
- Test: start server, run `ferrobase superuser create` or write a settings file from another process, assert reload.

## Validation

- Native `notify` watcher on `<dataDir>/.notify/`, started by `serve` and
  joined before the app is released. PocketBase's `settings@<instance>` /
  `collections@<instance>` markers, own-instance suffix filtering, `Remove`
  event filtering and the 50 ms debounce are reproduced.
- Markers are written by `save_settings`, `save_collection`,
  `delete_collection` and the transactional collections import, so two
  Ferrobase processes notify each other in both directions.
- `cargo test -p ferrobase-core --test notify_watcher`: 2 tests pass
  (settings + collections both directions; watcher stop/shutdown).
- `cargo test -p ferrobase-cli --test notify_reload_cli`: 1 test passes; a real
  second process (`superuser ips`) changes settings and the running `serve`
  process reloads them.
- `cargo test -p ferrobase-core`: 95 unit tests + the new integration tests
  pass.
- `cargo clippy -p ferrobase-core --all-targets --no-deps -- -D warnings`
  passes. CLI clippy was blocked by in-flight T12 `tls.rs` dead-code lints at
  validation time (unrelated file, not touched by T09).
- `cargo fmt --all -- --check` is clean.

## Acceptance

- Cross-process change is picked up within a bounded interval.
- No busy loop; watcher shuts down cleanly.
- Existing startup/reload tests pass.

## Tests

- Cross-process integration test.

## Files

- `Cargo.toml`
- `Cargo.lock`
- `crates/ferrobase-core/Cargo.toml`
- `crates/ferrobase-core/src/app.rs`
- `crates/ferrobase-core/src/error.rs`
- `crates/ferrobase-core/src/lib.rs`
- `crates/ferrobase-core/src/notify_watcher.rs`
- `crates/ferrobase-core/tests/notify_watcher.rs`
- `crates/ferrobase-api/src/collections.rs` (bulk import publishes one marker)
- `crates/ferrobase-cli/src/main.rs`
- `crates/ferrobase-cli/tests/notify_reload_cli.rs`
- `CONTEXT.md`
