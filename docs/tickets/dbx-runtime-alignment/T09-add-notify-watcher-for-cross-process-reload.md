# T09 — Add .notify watcher for cross-process reload

- **Status:** todo
- **Blocked by:** none
- **Blocks:** T15

## Context

PB watches <dataDir>/.notify/; Ferrobase creates the directory but never watches it. A running server misses settings/collections written by another process.

## Scope

- Add a filesystem watcher (Rust crate or polling fallback) on `<dataDir>/.notify/`.
- Reload settings and collections through the existing App methods; keep in-process reload behavior.
- Test: start server, run `ferrobase superuser create` or write a settings file from another process, assert reload.

## Acceptance

- Cross-process change is picked up within a bounded interval.
- No busy loop; watcher shuts down cleanly.
- Existing startup/reload tests pass.

## Tests

- Cross-process integration test.

## Files

- `crates/ferrobase-core/src/app.rs`
- `crates/ferrobase-cli/src/main.rs`
- `Cargo.toml`
