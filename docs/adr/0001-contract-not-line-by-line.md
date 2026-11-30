# ADR 0001 — Replicate the contract, not the Go source

## Status

Accepted (M0).

## Context

PocketBase is ~131k lines of Go across `core`, `apis`, `tools`, `plugins` and an
embedded admin UI. A line-by-line Rust translation would inherit Go-specific
shapes (198-method `App` interface, global `BaseApp`, `hook.Hook` with
`e.Next()`, `dbx` query builder) that do not map cleanly to Rust and would slow
delivery without improving compatibility.

## Decision

Treat the **observable contract** as the specification:

- SQLite schema and stored JSON;
- HTTP paths, status codes, headers, JSON envelopes;
- filter/sort/expand/fields semantics;
- JWT claims, bcrypt hashes, SSE messages, file layout;
- the shipped admin UI as an integration test.

The internal architecture is idiomatic Rust. The Go tree is an oracle, not a
template.

## Consequences

- We must maintain a compatibility matrix and differential tests.
- Some public Go API surface (plugins, `core.App`) is intentionally absent.
- Refactors inside Rust are free as long as the contract tests stay green.