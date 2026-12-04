# Ferrobase · 铁盒

A **drop-in, PocketBase-compatible BaaS written in Rust** — same `pb_data`
directory, same REST/SSE contract, a Ferrobase-branded admin dashboard with the
same screens and API contract, **without the JavaScript hook runtime**.

- Compatibility target: **PocketBase v0.42.3** (`022d53e` in the reference tree)
- License: MIT
- Status: **M0–M5 implemented** — REST/SSE, auth/OAuth2/OTP/MFA, collections,
  filters, files (local/S3), backups/restore, rate limits, cron, logs, admin UI.
  Differential oracle: 537/537 ×2; records 311/311 semantic; query fuzz
  10,900/10,900 semantic; official JS SDK 46/46; Playwright 23/23. Current
  merged tree (`c5be33f`) final combined gate: workspace **2,186 passed / 0
  failed / 10 ignored**, differential oracle **537/537 on both runs** (run1 and
  run2 identical; 0 failed, 0 xfail, 0 skipped), clippy and `fmt --check`
  clean, static site **40 pages PASS**. One test-level TLS flake is tracked in
  [`docs/PARITY_STATUS.md`](docs/PARITY_STATUS.md); it did not fail the gate. The
  suite covers the record pipeline (including `RecordService::transaction`),
  the `ferrobase_api::plugin_api` facade, `OnServe` priority ordering, W23
  HTTP read-path hydration plus the W23-T1..T6 Record-aware create/update
  hooks/auth merge, and the **load-time Go `html/template` escape engine**
  (template package **154 tests**; strict Go corpus **196 = 193 pass + 3 P4
  gaps**). Earlier merged-tree
  gates stay historical
  (1,790; integration report 2,016 / 0 / 8; later per-commit counts in
  [`docs/progress.md`](docs/progress.md)). See
  `docs/audit/after.md` for the independent scoreboard
  and the remaining non-JS differences. See
  [`docs/progress.md`](docs/progress.md) and [`docs/compat-matrix.md`](docs/compat-matrix.md).
  Remaining release work and open decisions: [`docs/todo.md`](docs/todo.md);
  release verdict and GA blockers: [`docs/release-readiness.md`](docs/release-readiness.md).
  The `r5j` release archives are stale (built at `20370af`). The `r5k` rebuild
  is partial (2/4): both macOS targets were rebuilt from `3c92f9b` and verified,
  while the Linux targets are not built because the Docker daemon is
  unavailable.

## Why

PocketBase is a superb single-binary BaaS, but its extension model is a Go/JS
runtime. Ferrobase keeps the operational and wire compatibility that makes
PocketBase pleasant (one binary, SQLite file, instant REST API, embedded admin
UI) and replaces the extension surface with compile-time Rust plugins.

**Non-goals**: goja, `pb_hooks/*.js`, Go plugin ABI, a second scripting runtime.
The admin UI itself stays JavaScript — that is a browser asset, not a server
hook runtime. It keeps PocketBase v0.42.3's screens, routes and API calls but
ships Ferrobase branding (indigo/cream light+dark theme, iron-box “F” logo and
favicons); see [docs/branding.md](docs/branding.md).

## Static site

Documentation is published as a static GitHub Pages site — there is no hosted
demo and no demo backend:

- Site: https://a876691666.github.io/ferrobase/
- Source: [`website/`](website/), a SvelteKit app (Node.js), the same stack as
  pocketbase.io
- Build: `npm ci --prefix website && npm run build --prefix website` (static
  output in `website/build/`)
- Deploy: [`.github/workflows/pages.yml`](.github/workflows/pages.yml) on pushes
  to `master` builds the site and uploads `website/build` (enable
  **Settings → Pages → Source: GitHub Actions** once).

The site follows pocketbase.io's page layout and documentation taxonomy
(Introduction · Going to production · Web APIs reference · Extend with Rust)
while keeping the Ferrobase indigo/cream theme, logo and dark mode. The
`Extend with Rust` panel replaces PocketBase's Go/JavaScript tabs, because
Ferrobase has no scripting runtime. Page content lives in
`website/src/lib/content/`, layouts/components in `website/src/lib/components/`
and `website/src/routes/`, and the build is plain SvelteKit + adapter-static.
The repository uses Node.js only for tooling, Playwright and this site; the
server, CLI and tests are Rust.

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

### Default paths

Like PocketBase, the defaults are anchored to the **executable**, not the
current working directory (Go uses `filepath.Dir(os.Args[0])`):

| Flag | Default |
|---|---|
| `--dir` | `<directory of argv[0]>/pb_data` |
| `--publicDir` | `<directory of argv[0]>/pb_public` |
| `--migrationsDir` | `<dir>/../pb_migrations` |

Invoking the binary through `$PATH` (no directory component) falls back to the
working directory, and a symlinked binary uses the symlink's directory, exactly
like Go. An explicit `--dir`/`--publicDir` always wins. A read-only executable
directory is not silently replaced by a working-directory data dir: the command
fails with exit code 1, like PocketBase.

### CLI behavior

- A bare `ferrobase` prints the root help and exits 0 (like PocketBase); use
  `ferrobase serve` to start the server.
- `superuser create|update|upsert` reject invalid emails and passwords outside
  8–71 characters with Go's exact messages, `delete` refuses to remove the last
  superuser, and `ips` rejects invalid IP/CIDR entries before saving.
- `ferrobase update` is rejected with a clear error: Ferrobase has no online
  self-update channel; replace the binary through your package manager/image.

## Settings encryption

`--encryptionEnv` is a global flag that names an environment variable, exactly
like PocketBase. The variable may hold a **16, 24 or 32 character** key
(AES-128/192/256 — Go's `security.Encrypt` passes the raw bytes to
`crypto/aes.NewCipher`). The `_params` `settings` row is then stored as a
Go-compatible AES-GCM value (`base64(nonce || ciphertext || tag)`); when the
variable is unset or empty the row stays plain JSON. Plain JSON is always tried
first on load, so adding the flag to an existing unencrypted data directory
keeps working. Settings written by PocketBase with any of the three key sizes
decrypt in Ferrobase, and vice versa.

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
ferrobase migrate history             # list the `_migrations` rows (Ferrobase extra)
ferrobase migrate create add_widgets  # write a Rust stub to <dir>/../pb_migrations
```

`--dir` is global, so `ferrobase migrate up --dir pb_data` and
`ferrobase --dir pb_data migrate up` both work. `ferrobase migrate` without an
action runs `up`, matching PocketBase. `serve` also applies the registered
migrations after bootstrap and before it binds the listener (one transaction per
migration), so a pending migration never gets served half-applied.

`migrate create` generates `<unix>_<name>.rs` under the global
`--migrationsDir` (default `<dataDir>/../pb_migrations`, matching Go's
`filepath.Join(app.DataDir(), "../pb_migrations")`). The stub is inert until it
is registered in `crates/ferrobase-cli/src/migrations.rs` and the binary is
rebuilt — that is the documented boundary of compile-time Rust migrations.
Existing files are never overwritten.

### JavaScript migrations are rejected, not ignored

PocketBase deployments often keep their schema in `pb_migrations/*.js`. There is
no JavaScript migration loader in Ferrobase, so it refuses to pretend the
migrations ran:

- any command that would apply migrations (`serve`, every `superuser` command,
  `migrate up|down|history`) fails with exit code 1 when `--migrationsDir` is
  non-empty;
- the same commands fail when the default `<dataDir>/../pb_migrations` contains
  `.js` or `.ts` files, naming every offending file;
- `migrate create` is the only command that accepts `--migrationsDir`; it writes
  a Rust stub there and never a JavaScript file.

This is deliberate: silently booting without the JS migrations would serve a
schema that was never applied.

No JS→Rust migration runner is provided or planned
([ADR 0005](docs/adr/0005-no-js-migrations.md)). A project whose schema lives
only in `pb_migrations/*.js` is not adopted as-is: run PocketBase once for that
migration step, then express the schema as compiled Rust migrations before
switching binaries.

Because migration bodies live in the binary, `down` only reverts migrations the
binary knows about. Go system migrations found in a real PocketBase `pb_data`
(for example `1640988000_init.go`) are listed by `history` and reported by
`down` instead of being faked.

Bootstrap also records PocketBase v0.42.3's eight built-in system migrations in
`_migrations` (with Unix-microsecond `applied` values), because Ferrobase
materialises the same schema directly instead of running the Go functions. This
makes a Ferrobase-created `pb_data` — and its backups — openable by the Go
binary; without those rows Go replays `1640988000_init.go` and fails with
`table '_params' already exists`. Existing Go histories are left untouched, and
files under `pb_migrations/` are never marked applied by bootstrap. Verify the
reverse direction with `npm run compat:go-boot`.

## Workspace

```text
crates/
  ferrobase-core        App lifecycle, config, typed hooks, plugin trait
  ferrobase-db          SQLite pool, pragmas, bootstrap schema
  ferrobase-dbx         dbx-style expressions, queries, Model/derive, DDL and cancellation
  ferrobase-filter      PocketBase filter DSL (parser lands in M2)
  ferrobase-api         axum router, middlewares, ApiError envelope
  ferrobase-plugin-api  Stable compile-time plugin boundary (hook ABI v3 + public dbx subset)
  ferrobase-cli         `ferrobase` binary
docs/
  architecture.md       Design and request pipeline
  compat-matrix.md      What “1:1” means and the current checklist
  branding.md           Dashboard palette, logo, scope and upgrade workflow
  generated/            Go-derived inventories (methods, hooks, routes, fields)
  DOCS_PARITY.md        Page-by-page map against the PocketBase documentation
  audit/low-level-alignment.md  PocketBase vs Rust low-level implementation audit
  rfc/0001-dbx-layer.md         Design for the shared dbx-style query layer
  rfc/0002-core-server-lifecycle.md  Design for ServerBuilder/RouteTable/OnServe and plugin routes
  rfc/0003-record-service-and-proxy.md  Design for the authoritative Record model, RecordService and W23
  rfc/0004-extension-surfaces.md  Design for templates, CLI, migrations and data semantics
  adr/0006-dbx-query-layer.md   Accepted dbx-layer decision
  specs/dbx-runtime-alignment.md  Spec and ticket map for the alignment work
  tickets/dbx-runtime-alignment/  Tracer-bullet tickets with blocking edges
CONTEXT.md                    Shared glossary for the alignment effort
tools/ + website/
  npm run compat:matrix   Rebuild docs/generated from the Go tree
  npm run compat:oracle   Start Go PocketBase + Ferrobase and diff them
  npm run site:dev        SvelteKit docs site (http://localhost:5173/ferrobase/)
  npm run site:build      Static build in website/build/
```

## Roadmap

| Phase | Scope | Status |
|---|---|---|
| M0 | Bootstrap, config, `_params/_collections/_migrations`, health/CORS/security headers, typed hooks, oracle harness | ✅ |
| M1 | Collection models + physical table sync, settings, superuser CLI, embedded admin UI, dual SQLite pools | ✅ |
| M2 | Records CRUD, filter/sort/expand/fields, rules, view collections, batch, files | ✅ |
| M3 | Password/OTP/OAuth2/MFA auth, JWT, refresh, impersonation, rate limits | ✅ |
| M4 | Realtime SSE, logs, cron, backups, mailer, SQL endpoint | ✅ |
| M5 | S3, thumbnails, long-tail parity, performance | ✅ |
| M6 | Full differential/UI/benchmark hardening | ✅ (compat 537/537; remaining deviations in audit) |
| Core alignment | Host `ServerBuilder`/OnServe on plain HTTP and HTTPS with PocketBase priority ordering (`on_serve_with_priority`, stable ties), declarative host `RouteSpec` (`route_spec`/`route_specs`, same route table/manifest path), the API-level compile-time `RoutePlugin` trait (`routes()` + `on_serve()`/`on_serve_priority()`, installed with `route_plugin`; core `Plugin` stays registration-only), `RecordService` find/save/delete plus `transaction`, the `ferrobase_api::plugin_api` record facade, record/model/request-level/mailer/file/realtime/auto-backup hooks (ABI v3, 88 kinds; model hooks cover records, collection writes, `_logs` request-activity rows and arbitrary tables through `App::write_other_model`, with the `_logs` request logger as one consumer), typed `RecordProxy` derive, staged file uploads in `save`, the **load-time Go `html/template` escape engine** (template mail layout; text rewrite, `attrTypeMap` dispatch, JS/CSS/URL/RCDATA/srcset escaper chains, `Value::Html` following Go content types via H2), W23-T1..T6 Record-aware create/update hooks and auth password/tokenKey merge, HTTP read-path hydration through `Record`, startup migrations | 🚧 partial — **P4 named-template specialization** (3 strict-corpus rows; a reachable `{{template}}` returns `ErrOutputContext`), the **documented entity/HTML approximations** (`unescape_html` numeric + XML named set only; `srcset` comma split; no HTML5 tree construction; `on*` node-rest entity decoding; regexp heuristic) and **Go error text/columns**, the W23 **storage/validation/SQL map boundary** and post-hydration map processing (architectural residual, not behavioral), caller-supplied TLS configuration, and external P0.3 vendor certification, P0.4 72-hour soak, P0.1 clean CI and P0.2 `r5k` Linux archives/publish remain |

## Compatibility contract

Ferrobase is verified against the Go implementation, not against prose:

- byte-level HTTP body parity for contract endpoints;
- schema dump parity for the SQLite data directory;
- the official `pocketbase` JS SDK running unchanged;
- the embedded, Ferrobase-branded dashboard driven by Playwright (23/23):
  routes and API calls are identical, branding is intentionally not.

See [docs/compat-matrix.md](docs/compat-matrix.md) for the current status and
[docs/architecture.md](docs/architecture.md) for the design. The dashboard's
palette, logo, replacement scope and upgrade workflow are documented in
[docs/branding.md](docs/branding.md).

## Build, test, release, Docker

**Prerequisites:** Rust 1.89+ (edition 2024). A C compiler is enough for the
build — SQLite is vendored through `rusqlite`/`libsqlite3-sys` and TLS is
rustls, so there is no system OpenSSL, Go or Node dependency for the server.

### Build and test

```bash
cargo build --release -p ferrobase-cli    # -> target/release/ferrobase
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace                    # unit, integration and doctests
```

The release profile in `Cargo.toml` is tuned for shipping: `opt-level = 3`,
thin LTO, one codegen unit, `panic = "abort"`, symbols stripped. That tuning
only applies to the `release` profile — `cargo test` builds the dev-derived
`test` profile with unwinding, so it cannot change test behavior. For a
symbolized production backtrace use
`cargo build --release --config 'profile.release.strip=false' -p ferrobase-cli`.

### CI and release artifacts

- `.github/workflows/ci.yml` runs `rustfmt`, `clippy -D warnings` and
  `cargo test --workspace` on every push to `main`/`lane/**` and on pull
  requests. The toolchain is pinned to 1.97.1 so a new stable release cannot
  red the pipeline with newly added lints.
- `.github/workflows/release.yml` builds `ferrobase-cli` for
  `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`,
  `aarch64-apple-darwin` and `x86_64-apple-darwin` (manual dispatch or a `v*`
  tag), uploads `ferrobase-<version>-<target>.tar.gz` plus a `.sha256`
  checksum, and additionally builds the Docker image without pushing it.
- The same archives can be produced locally with
  `node tools/release/package.mjs --dist <dir>`. The 2026-12-01 four-target run
  — sizes, SHA-256 values, clean-dir `--version` and health/dashboard smoke
  evidence — is recorded in [`docs/release-archives.md`](docs/release-archives.md).
  The archives themselves are not committed.
- `.github/workflows/playwright.yml` runs the optional admin-UI suite on
  manual dispatch only; it needs a Chromium download and a live server, so it is
  deliberately not a required check.

Nothing is published automatically: release jobs are read-only and only upload
workflow artifacts. The archives are **not** published; attaching them to a
GitHub release or pushing an image is a manual step.

### Docker

The `Dockerfile` is a two-stage build (`rust:1.97-bookworm` → `debian:bookworm-slim`)
that runs the binary as uid/gid 1000 with `/pb_data` as the only writable path:

> **Verification note (2026-12-01):** the image was built and smoke-tested
> locally (uid 1000, `/api/health`, `/_/`, license files, create/read/restart).
> The official release workflow/clean-CI image build has **not** run — the first
> local attempt failed fetching the `docker.io` frontend — so CI image builds are
> unverified (P0.1 in [`docs/todo.md`](docs/todo.md)).

```bash
docker build -t ferrobase:local .
docker run --rm -p 8090:8090 -v ferrobase_data:/pb_data ferrobase:local
curl -s http://127.0.0.1:8090/api/health
```

The default command is
`ferrobase serve --http 0.0.0.0:8090 --dir /pb_data`. Create a superuser with a
one-off container against the same volume:

```bash
docker run --rm -v ferrobase_data:/pb_data ferrobase:local \
  superuser upsert admin@example.com 'change-me-please'
```

Pass `--encryptionEnv` and the key variable when settings encryption is wanted:

```bash
docker run --rm -p 8090:8090 -v ferrobase_data:/pb_data \
  -e FERROBASE_SETTINGS_KEY=0123456789abcdef0123456789abcdef \
  ferrobase:local serve --http 0.0.0.0:8090 --dir /pb_data \
  --encryptionEnv FERROBASE_SETTINGS_KEY
```

See [docs/production.md](docs/production.md) for the data directory layout,
backups, reverse proxy, systemd and superuser IP allowlists.

### Differential oracle

```bash
npm run compat:matrix
npm run compat:oracle        # requires Go and the PocketBase source tree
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
        // Hooks cover all 88 PocketBase runtime hooks: lifecycle, settings,
        // backups, collections (lifecycle + requests), model, record (pipeline
        // + validate/execute/enrich/query), auth, mailer (generic + per-record
        // flows), settings requests, batch, files and realtime. Use
        // HookKind::ALL / AppHooks::is_bound to inspect them, and
        // ferrobase_plugin_api::dbx for typed record reads/writes.
        app.hooks_mut().on_bootstrap.bind(|_| Ok(()));
        Ok(())
    }
}
```

`ferrobase_core::Plugin` is registration-only (`name`/`register`). A compiled
extension that also needs an HTTP surface implements the API-level
`ferrobase_api::server::RoutePlugin` trait and installs it with
`ServerBuilder::route_plugin`:

```rust
use ferrobase_api::server::{RoutePlugin, RouteSpec, ServeEvent};

struct DeptHttp;

impl RoutePlugin for DeptHttp {
    fn name(&self) -> &str { "dept-http" }

    // Installed before bind through the same route_specs path as host routes.
    fn routes(&self) -> Vec<RouteSpec> {
        vec![RouteSpec::get("/dept/ping", ping)]
    }

    // Runs after bind and before freeze; the listener address is real.
    fn on_serve(&self, event: &mut ServeEvent<'_>) -> Result<(), ferrobase_api::error::ApiError> {
        tracing::info!(addr = ?event.local_addr(), "dept-http ready");
        Ok(())
    }
}

async fn ping() -> &'static str { "pong" }

// builder: ServerBuilder; routes() go through validation, global layers and
// the manifest, and on_serve() joins the startup pipeline in registration order.
builder.route_plugin(DeptHttp);
```

This is an **API-level, compile-time** extension point: the plugin is linked
into the binary, not loaded dynamically, and it is not Go's plugin ABI or a
JavaScript runtime. A plugin may implement both traits: core state with
`Plugin` and HTTP routes with `RoutePlugin`. `ferrobase-plugin-api` isolates the
event and `Expr` types so a future out-of-process/WASM host can be added without
changing core semantics.

## License and attribution

Ferrobase is released under the **MIT License**; see [`LICENSE`](LICENSE).

It is an independent, PocketBase-compatible implementation and is **not**
affiliated with or endorsed by PocketBase. The Go-to-Rust port follows
PocketBase v0.42.3's behavior and data layout; the embedded dashboard is derived
from PocketBase's `ui/dist`, and `types.d.ts` is copied verbatim. Those portions
retain Gani Georgiev's MIT copyright and are listed with their bundled browser
libraries in [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md). Binary release
archives and the Docker image include both license/notice files. See
[`docs/licensing.md`](docs/licensing.md) for extension, fork and release
guidance.

The MIT license does not grant trademark rights. Ferrobase uses its own name and
iron-box “F” logo; “PocketBase-compatible” is a descriptive compatibility
statement, not an official distribution claim.
