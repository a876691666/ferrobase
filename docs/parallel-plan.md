# Parallel build plan (8 lanes)

> Baseline: M0 (`ferrobase` workspace, health parity, typed hooks).
> Rule: one lane = one crate/directory. No lane edits another lane's files.
>
> **The eight lanes are a roster, not a wave.** Wave size, lane ownership and
> the acceptance command per lane live in `.scratch/<slug>/wave-plan.json` and
> are checked by `node tools/agents/wave.mjs plan <slug>` (AGENTS.md §2.1).
> At most five lanes run at once. This document owns only *who may write which
> paths* and the lane-specific rules.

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
| 8 | harness | `tests/compat/**`, `tools/compat/**`, `tests/playwright/**` | Go-vs-Rust differential runner, normalization, case format, UI smoke skeleton | Go oracle |

Integration (main agent): `ferrobase-core`, `ferrobase-db`, `ferrobase-api`,
`ferrobase-cli`, `ferrobase-plugin-api`, root `Cargo.toml`, root `Cargo.lock`,
`docs/`. A lane boundary must never include an integration path — a lane that
needs a change there reports it instead of editing.

## 3. Hard rules for every lane

1. **Stay inside your owned paths.** Reading anything is fine; writing outside is
   not. If you need a change in `core`, `api`, `db` or the root manifest, report
   it instead of editing.
2. **The root manifest is parent-owned.** Do not edit the root `Cargo.toml` or
   `Cargo.lock`; adding a dependency to your own crate's `Cargo.toml` is
   allowed (and is how lanes get `rusqlite`, `image`, …).
3. **Never run `cargo fmt --all`** (it reformats other lanes). Use
   `cargo fmt -p <your-crate>` or `rustfmt <your files>`.
4. **Never run `cargo test --workspace`, `cargo clippy --workspace` or
   `npm run compat:oracle`.** The lane command is `cargo test -p <your-crate>`.
   Those full-tree commands belong to the single integration gate
   (AGENTS.md §5) and contend on `target/` and `Cargo.lock` when lanes run them
   concurrently. Concurrent cargo invocations can still print “Blocking waiting
   for file lock”; wait and retry.
5. **Do not commit, branch, stash, reset or create worktrees.** The main agent
   reviews and commits (AGENTS.md §3).
6. **No JavaScript runtime**, no goja, no `pb_hooks`.
7. Every public type/function gets rustdoc; every behavior gets a unit test.
8. **Do not depend on `ferrobase-core`** (it is the integration layer). Accept
   `serde_json::Value` or define your own types. `ferrobase-db` may be used if
   really needed; prefer `rusqlite::Connection` directly.
9. **Report to the brief's path** — `.scratch/<slug>/agents/<owner>.md` — with
   the raw output of the lane command, files created, public API summary, known
   gaps and integration notes. The parent's board and reports are checked by
   `npm run agents:check -- <slug>`.

## 4. Shared conventions

- Rust edition 2024, MSRV 1.89, `thiserror` for errors, `serde` for wire types.
- Dynamic record payloads are `serde_json::Value` / `Map<String, Value>`.
- Timestamps use PocketBase's format: `YYYY-MM-DD HH:MM:SS.sssZ` (UTC).
- Errors are typed; no `unwrap()` on user input or IO.
- Tests must be deterministic; use temp dirs and unique names.
- Go reference and oracle binary: resolved by `tools/compat/oracle.mjs`
  (`PB_ROOT`, default `../pocketbase`) — never hard-code the checkout path.
  See AGENTS.md §8.

## 5. Wave 2 (after wave 1 lands)

Integration agents work on:

- collections + settings endpoints (needs schema);
- records CRUD/list/expand/rules (needs schema + filter + auth);
- auth endpoints (needs auth + schema);
- realtime/files/jobs endpoint wiring;
- admin UI mount + superuser CLI + migrations;
- differential expansion and Playwright.

The main agent owns the merge and runs the single integration gate
(AGENTS.md §5) after every wave has landed — not once per wave.

## 6. Definition of done for a lane

- `cargo test -p <crate>` passes (integration tests included).
- `cargo clippy -p <crate> --all-targets -- -D warnings` passes (if clippy is
  available).
- Public API documented; no `TODO` left in the happy path.
- The report exists at the brief's path and quotes the lane command and its
  output (AGENTS.md §4).