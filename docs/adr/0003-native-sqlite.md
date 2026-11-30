# ADR 0003 — Native SQLite via `rusqlite`

## Status

Accepted (M0).

## Context

PocketBase uses `modernc.org/sqlite` (pure Go). Ferrobase's goal includes
opening an existing `pb_data/data.db` and matching query behavior, plus
PocketBase-specific SQLite features: custom functions (e.g. geo distance),
backup API, `PRAGMA` introspection, and precise transaction/pool semantics.

Options:

1. `rusqlite` + bundled SQLite: C library, exact SQLite behavior, full feature
   access, fast.
2. `sqlx` SQLite: async, pooling, but macro/offline complexity and a thinner
   low-level surface.
3. Pure-Rust SQLite: immature for this compatibility target.

## Decision

Use `rusqlite` with the `bundled` feature (native SQLite, controlled version),
wrapped in a `deadpool` connection pool.

M0 uses one pool (max 8). M1 adds PocketBase's two-pool model:

- a write pool with serialized transactions (`NonconcurrentDB` equivalent);
- a read pool for list/search/view queries;
- `spawn_blocking` around query execution so the async runtime is never blocked.

## Consequences

- Requires a C toolchain to build (clang/cc) and cross-compilation care.
- We control the SQLite version and can expose custom functions.
- All dynamic queries use prepared statements with bound parameters; no ORM.