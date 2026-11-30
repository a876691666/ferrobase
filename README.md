# Ferrobase · 铁盒

A **drop-in, PocketBase-compatible BaaS written in Rust** — same `pb_data`
directory, same REST/SSE contract, same admin UI, **without the JavaScript hook
runtime**.

- Compatibility target: **PocketBase v0.42.3** (`022d53e` in the reference tree)
- License: MIT
- Status: **M0 complete** (bootstrap + `/api/health` wire parity + typed hooks).
  Not yet usable as a BaaS; see the roadmap.

## Why

PocketBase is a superb single-binary BaaS, but its extension model is a Go/JS
runtime. Ferrobase keeps the operational and wire compatibility that makes
PocketBase pleasant (one binary, SQLite file, instant REST API, embedded admin
UI) and replaces the extension surface with compile-time Rust plugins.

**Non-goals**: goja, `pb_hooks/*.js`, Go plugin ABI, a second scripting runtime.
The admin UI itself stays JavaScript — that is a browser asset, not a server
hook runtime.

## Quick start

```bash
cargo run -p ferrobase-cli -- serve --http 127.0.0.1:8090 --dir pb_data
curl -s http://127.0.0.1:8090/api/health
# {"message":"API is healthy.","code":200,"data":{}}
```

CLI flags mirror PocketBase where they still apply:

```text
ferrobase serve --http=127.0.0.1:8090 --dir=pb_data --dev
```

## Settings encryption

`--encryptionEnv` is a global flag that names an environment variable, exactly
like PocketBase. When that variable holds a 32-character key, the `_params`
`settings` row is stored as a Go-compatible AES-256-GCM value
(`base64(nonce || ciphertext || tag)`); when the variable is unset or empty the
row stays plain JSON. Plain JSON is always tried first on load, so adding the
flag to an existing unencrypted data directory keeps working.

```bash
export FERROBASE_SETTINGS_KEY=0123456789abcdef0123456789abcdef
ferrobase serve --encryptionEnv FERROBASE_SETTINGS_KEY
```

The flag is global, so it also works with `superuser` commands:
`ferrobase --encryptionEnv FERROBASE_SETTINGS_KEY superuser create ...`.

`--hooksDir` is rejected on purpose:

```text
--hooksDir=... is not supported: Ferrobase has no JavaScript hooks;
compile a Rust Plugin into the binary instead
```

## Migrations

Migrations are Rust functions compiled into the binary (there is no JavaScript
migration loader), recorded in `_migrations` with PocketBase's file naming:

```text
ferrobase migrate up                  # apply pending migrations
ferrobase migrate down [steps]        # revert the last registered migrations (default 1)
ferrobase migrate history             # list the `_migrations` rows
ferrobase migrate create add_widgets  # write a Rust stub to pb_migrations/
```

`--dir` is global, so `ferrobase migrate up --dir pb_data` and
`ferrobase --dir pb_data migrate up` both work. `ferrobase migrate` without an
action runs `up`, matching PocketBase.

`migrate create` generates `<unix>_<name>.rs` under `--migrationsDir`
(default `pb_migrations`), mirroring PocketBase's template. The stub is inert
until it is registered in `crates/ferrobase-cli/src/migrations.rs` and the
binary is rebuilt — that is the documented boundary of compile-time Rust
migrations. Existing files are never overwritten.

Because migration bodies live in the binary, `down` only reverts migrations the
binary knows about. Go system migrations found in a real PocketBase `pb_data`
(for example `1640988000_init.go`) are listed by `history` and reported by
`down` instead of being faked.

## Workspace

```text
crates/
  ferrobase-core        App lifecycle, config, typed hooks, plugin trait
  ferrobase-db          SQLite pool, pragmas, bootstrap schema
  ferrobase-filter      PocketBase filter DSL (parser lands in M2)
  ferrobase-api         axum router, middlewares, ApiError envelope
  ferrobase-plugin-api  Stable compile-time plugin/hook boundary
  ferrobase-cli         `ferrobase` binary
docs/
  architecture.md       Design and request pipeline
  compat-matrix.md      What “1:1” means and the current checklist
  generated/            Go-derived inventories (methods, hooks, routes, fields)
scripts/
  gen_compat_matrix.py  Rebuild docs/generated from the Go tree
  oracle.sh             Start Go PocketBase + Ferrobase and diff them
```

## Roadmap

| Phase | Scope | Status |
|---|---|---|
| M0 | Bootstrap, config, `_params/_collections/_migrations`, health/CORS/security headers, typed hooks, oracle harness | ✅ |
| M1 | Collection models + physical table sync, settings, superuser CLI, embedded admin UI, dual SQLite pools | ⏳ |
| M2 | Records CRUD, filter/sort/expand/fields, rules, view collections, batch, files | ⏳ |
| M3 | Password/OTP/OAuth2/MFA auth, JWT, refresh, impersonation, rate limits | ⏳ |
| M4 | Realtime SSE, logs, cron, backups, mailer, SQL endpoint | ⏳ |
| M5 | S3, thumbnails, long-tail parity, performance | ⏳ |
| M6 | Full differential/UI/benchmark hardening | ⏳ |

## Compatibility contract

Ferrobase is verified against the Go implementation, not against prose:

- byte-level HTTP body parity for contract endpoints;
- schema dump parity for the SQLite data directory;
- the official `pocketbase` JS SDK running unchanged;
- the shipped admin UI (`ui/dist`) driven by Playwright.

See [docs/compat-matrix.md](docs/compat-matrix.md) for the current status and
[docs/architecture.md](docs/architecture.md) for the design.

## Develop

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
python3 scripts/gen_compat_matrix.py
./scripts/oracle.sh          # requires Go and the PocketBase source tree
```

The oracle script builds the Go reference binary from `../pocketbase`
(override with `PB_ROOT`), starts both servers on temporary data directories,
and diffs health, 404 and CORS responses.

## Extension model

```rust
use ferrobase_core::{App, Plugin, Result};

struct DeptScope;

impl Plugin for DeptScope {
    fn name(&self) -> &'static str { "dept-scope" }

    fn register(&self, app: &mut App) -> Result<()> {
        // M2+: bind typed record/query hooks here.
        app.hooks_mut().on_bootstrap.bind(|_| Ok(()));
        Ok(())
    }
}
```

Plugins are compiled into the binary. `ferrobase-plugin-api` isolates the event
and `Expr` types so a future out-of-process/WASM host can be added without
changing core semantics.