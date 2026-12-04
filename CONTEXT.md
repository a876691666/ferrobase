# Ferrobase context

This file is the shared vocabulary for the dbx/runtime alignment effort. It is
not a changelog and not a specification; the spec is
[`docs/specs/dbx-runtime-alignment.md`](docs/specs/dbx-runtime-alignment.md).

## What Ferrobase is

An independent Rust implementation of the **PocketBase v0.42.3 observable
contract**: the same SQLite data directory, REST/SSE API, JWT formats, file
storage layout and dashboard routes. It is not a Go or JavaScript framework
port, and it is not affiliated with PocketBase.

## Terms

- **PocketBase (PB)** — the reference Go implementation at `022d53e`
  (v0.42.3), used as the compatibility oracle.
- **Observable contract** — HTTP paths, status codes, JSON envelopes, SSE
  frames, SQLite schema/data, file layout, CLI behaviour and on-disk formats.
  Internal Go APIs are not part of it unless they change one of those.
- **dbx** — PocketBase's Go query builder (`dbx v1.13.0`) plus its
  `core/db_builder.go` wrapper (`dualDBBuilder`). "dbx layer" in Ferrobase
  means the planned Rust equivalent, not the Go package itself.
- **Builder / DualBuilder** — the dbx interface for SELECT/INSERT/UPSERT/
  UPDATE/DELETE/DDL and the read/write-routing implementation.
- **Model** — a Rust trait (plus optional derive) that gives typed access to a
  record's table/fields. It replaces Go's reflection-based `dbx.Model`.
- **Record proxy** — a Go-only typed wrapper around `core.Record`; not an HTTP
  proxy, and not implemented in Rust.
- **Strict PB** — default behaviour matches PocketBase. Ferrobase-specific
  improvements are opt-in and must not change default wire/data behaviour.
- **Opt-in extension** — a Ferrobase feature that PocketBase does not have
  (TOTP, `:upper`, self-signed IP TLS, realtime drop policy, S3 retries).
- **EQ / DR / CR / MX** — audit classes: equivalent, direct replacement,
  custom Rust reimplementation, missing. See
  [`docs/audit/low-level-alignment.md`](docs/audit/low-level-alignment.md).
- **Hook** — a typed lifecycle callback. PB exposes 88 `On*` hooks; Ferrobase
  wires all 88 (87 `AppHooks` slots plus `OnServe`), each with PocketBase's
  tag/priority/chain semantics, so a hook may be advertised as usable.
- **Notify watcher** — PB's `fsnotify` watcher on `<dataDir>/.notify/` that
  reloads settings/collections changed by another process. Ferrobase watches
  the same directory through the `notify` crate and writes the same
  `settings@<instance>`/`collections@<instance>` marker files.
- **Silent correctness trap** — an API that compiles but cannot do what it
  claims (for example a declared record hook that never fires). Fix or remove
  before documenting it.
- **Docs parity vs implementation parity** — docs parity means the page map and
  content depth match PB; implementation parity means the underlying library/
  runtime does. They are tracked separately (`docs/DOCS_PARITY.md` vs the
  audit).

## Invariants

- Node.js and Rust only. No JavaScript runtime, no `pb_hooks`, no JS/TS
  migrations.
- The default wire/data contract follows PocketBase v0.42.3.
- No public API or docs claim may get ahead of code and tests.
- New query/builder APIs need unit, integration and compat evidence.
- UI/docs/test tooling is not part of the server-runtime contract.

## Workflow

This effort follows the ask-matt main flow: grill (done) → spec → tickets →
implement (TDD) → review. The design record is
[`docs/rfc/0001-dbx-layer.md`](docs/rfc/0001-dbx-layer.md); the accepted
decision is [`docs/adr/0006-dbx-query-layer.md`](docs/adr/0006-dbx-query-layer.md).
Historical tickets from the dbx-runtime alignment live under
`docs/tickets/dbx-runtime-alignment/` (read-only). Current tickets are
`.scratch/<feature>/issues/` per
[`docs/agents/issue-tracker.md`](docs/agents/issue-tracker.md).
