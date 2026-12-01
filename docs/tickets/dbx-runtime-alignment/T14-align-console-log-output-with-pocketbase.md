# T14 — Align console log output with PocketBase

- **Status:** todo
- **Blocked by:** none
- **Blocks:** T15

## Context

PB uses a colored slog printer with INFO/DEBUG prefixes and a request tree; Ferrobase uses tracing fmt with target disabled and warn default. Log-scraping differs.

## Scope

- Decide the exact console format to reproduce (level, timestamp, request tree).
- Keep structured logs available via env/config; change only the console layer.
- Add snapshot tests for one request and one error.

## Acceptance

- Console output matches the agreed PB format in snapshot tests.
- JSON/structured logging remains available.
- No log-level regression in normal startup.

## Tests

- Console snapshot tests.

## Files

- `crates/ferrobase-cli/src/main.rs`
- `crates/ferrobase-api/src/request_log.rs`
