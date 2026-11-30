# Parallel build plan (8 lanes)

> Baseline: M0 (`ferrobase` workspace, health parity, typed hooks).
> Rule: one lane = one crate/directory. No lane edits another lane's files.

## 1. Why lanes, not 8 agents editing the API

The eight subsystems are separable **as libraries**. The integration layer
(`ferrobase-core`, `ferrobase-api`, `ferrobase-cli`) is owned by the main agent
and wired after the libraries land. This avoids the classic failure mode of
parallel agents redefining `Collection`, `Record` or `App` in eight places.

## 2. Lanes

| # | Lane | Owned paths | Deliverable | Depends on |
|---:|---|---|---|---|
| 1 | filter | `crates/ferrobase-filter/**` | Lexer/parser/AST + SQL renderer + `Resolver` trait | — |
| 2 | schema | `crates/ferrobase-schema/**` | Collection/Field models (14 types), JSON round-trip, SQLite DDL sync | rusqlite |
| 3 | auth | `crates/ferrobase-auth/**` | JWT HS256 claims, bcrypt `$2a$`, OTP, TOTP/MFA, OAuth2 helpers, file tokens | — |
| 4 | realtime | `crates/ferrobase-realtime/**` | Client registry, subscriptions, SSE messages, idle/max timeout, broker | tokio |
| 5 | files | `crates/ferrobase-files/**` | Local storage layout, atomic writes, path safety, thumbnails, token trait | image |
| 6 | jobs | `crates/ferrobase-jobs/**` | Cron scheduler, backup zip/restore, mailer, log model | rusqlite/zip/lettre |
| 7 | ui | `crates/ferrobase-ui/**` | Embedded `ui/dist`, `/_/` SPA serving, cache headers, tests | axum/rust-embed |
| 8 | harness | `tests/compat/**`, `scripts/compat/**`, `tests/playwright/**` | Go-vs-Rust differential runner, normalization, case format, UI smoke skeleton | Go oracle |

Integration (main agent): `ferrobase-core`, `ferrobase-db`, `ferrobase-api`,
`ferrobase-cli`, `ferrobase-plugin-api`, root `Cargo.toml`, `docs/`.

## 3. Hard rules for every lane

1. **Stay inside your owned paths.** Reading anything is fine; writing outside is
   not. If you need a change in `core`, `api`, `db` or the root manifest, report
   it instead of editing.
2. **Do not edit the root `Cargo.toml`.** Add dependencies to your own crate's
   `Cargo.toml` (direct versions are fine).
3. **Never run `cargo fmt --all`** (it reformats other lanes). Use
   `cargo fmt -p <your-crate>` or `rustfmt <your files>`.
4. **Do not run `cargo test --workspace`.** Use `cargo test -p <your-crate>`.
   Concurrent cargo invocations share `Cargo.lock`; if you see “Blocking waiting
   for file lock”, wait and retry.
5. **Do not commit.** The main agent reviews and commits.
6. **No JavaScript runtime**, no goja, no `pb_hooks`.
7. Every public type/function gets rustdoc; every behavior gets a unit test.
8. **Do not depend on `ferrobase-core`** (it is the integration layer). Accept
   `serde_json::Value` or define your own types. `ferrobase-db` may be used if
   really needed; prefer `rusqlite::Connection` directly.
9. Report back with: files created, test command + result, public API summary,
   known gaps, and integration notes.

## 4. Shared conventions

- Rust edition 2024, MSRV 1.89, `thiserror` for errors, `serde` for wire types.
- Dynamic record payloads are `serde_json::Value` / `Map<String, Value>`.
- Timestamps use PocketBase's format: `YYYY-MM-DD HH:MM:SS.sssZ` (UTC).
- Errors are typed; no `unwrap()` on user input or IO.
- Tests must be deterministic; use temp dirs and unique names.
- Go reference: `/Users/zhangjingshi/Documents/projects/pocketbase`.
- Go oracle binary: `/tmp/pb-oracle` (already built; rebuild from
  `examples/base` if needed).

## 5. Wave 2 (after wave 1 lands)

Integration agents work on:

- collections + settings endpoints (needs schema);
- records CRUD/list/expand/rules (needs schema + filter + auth);
- auth endpoints (needs auth + schema);
- realtime/files/jobs endpoint wiring;
- admin UI mount + superuser CLI + migrations;
- differential expansion and Playwright.

The main agent owns the merge and runs `cargo test --workspace` plus
`scripts/compat/oracle.sh` after every wave.

## 6. Definition of done for a lane

- `cargo test -p <crate>` passes (integration tests included).
- `cargo clippy -p <crate> --all-targets -- -D warnings` passes (if clippy is
  available).
- Public API documented; no `TODO` left in the happy path.
- A short lane report is delivered.