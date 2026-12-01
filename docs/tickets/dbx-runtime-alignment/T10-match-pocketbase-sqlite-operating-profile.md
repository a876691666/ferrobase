# T10 — Match PocketBase SQLite operating profile

- **Status:** todo
- **Blocked by:** none
- **Blocks:** T15

## Context

Audit: missing journal_size_limit/cache_size/_defensive; busy_timeout derived from queryTimeout; no SQLITE_BUSY retry; pool 8 vs PB 120/20.

## Scope

- Set `busy_timeout(10000)`, `journal_mode(WAL)`, `journal_size_limit(200000000)`, `synchronous(NORMAL)`, `foreign_keys(ON)`, `temp_store(MEMORY)`, `cache_size(-32000)`, `_defensive=1`.
- Use `--queryTimeout` as a context deadline, not the lock-wait budget.
- Add the PB-style retry loop (12 attempts) for busy/locked.
- Set data/aux pool defaults to 120/20; no override knob in the first cut.

## Acceptance

- Pragma values are asserted in tests.
- Busy retry is covered by a lock-contention test where feasible.
- Pool sizes match the ADR; docs updated.

## Tests

- Pragma/retry/pool tests; backup drill smoke.

## Files

- `crates/ferrobase-db/src/lib.rs`
- `crates/ferrobase-core/src/app.rs`
- `crates/ferrobase-cli/src/main.rs`
