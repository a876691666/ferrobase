# Capability parity status

> Target: **PocketBase v0.42.3** (`022d53e`).
> This page answers one question: **does Ferrobase have the same capabilities
> as PocketBase?** It separates the observable BaaS contract from the
> extension ABI and from performance, because those answers differ.

## Verdict

| Question | Answer |
|---|---|
| Can an existing PocketBase client/SDK use Ferrobase unchanged? | **Yes for the tested REST/SSE/JWT/file/dashboard surface** — 537 differential cases pass (537 exact, 0 tracked xfail). |
| Can PocketBase open a Ferrobase `pb_data`, and vice versa? | **Yes** — schema, settings, `_migrations` baseline, records, auth and backups verified in both directions. |
| Does Ferrobase expose PocketBase's **Go/JS extension ABI**? | **No, by design.** No `pb_hooks`, no goja, no dynamic/Go plugin ABI; Rust compile-time plugins are the extension model. The API-level `RoutePlugin` trait lets a compiled extension contribute HTTP routes and an `OnServe` hook (ordered by PocketBase priority), while `ferrobase_core::Plugin` stays registration-only (`name`/`register`). The record model/proxy/service (W22/W23) and the record/mailer/file/realtime/auto-backup hooks are implemented as a Rust API, and the hook kinds are in ABI v3. `ferrobase_api::plugin_api` re-exports `Record`, `RecordService` and `RecordAppExt` as the stable compile-time facade (`ferrobase-plugin-api` cannot depend on core/api without a cycle); no new plugin ABI version is claimed. |
| Does Ferrobase expose a **dbx-style typed query API** to plugins? | **Yes** — frozen `ferrobase_plugin_api::dbx` subset (ABI v3), see T07. |
| Is performance identical? | **Measured, not assumed.** See [`bench/`](bench/) and the summary below; results are machine- and workload-specific. |
| Are all internal Go implementation details identical? | **No.** The contract is replicated; internal library choices differ where they are not observable. |
| Is it ready for GA? | **Release candidate only.** Real vendor certification (P0.3) and the 72-hour soak (P0.4) are still open; see [`release-readiness.md`](release-readiness.md). |

## Capability matrix (observable contract)

| Capability | PocketBase v0.42.3 | Ferrobase | Evidence |
|---|---|---|---|
| Health, CORS, security headers, error envelope | ✅ | ✅ | `tests/compat/cases/00_*`, `01_*` |
| Collections CRUD/schema/view/import | ✅ | ✅ | `tests/compat/cases/10_*` … `14_*`, `103_collections_api.json` |
| Records CRUD, filters, sort, expand, fields | ✅ | ✅ | `tests/compat/cases/20_*` … `60_*` |
| Auth: password, OTP, OAuth2, MFA, impersonate | ✅ | ✅ | auth/API tests + compat auth cases |
| Realtime SSE: connect, subscribe, rules, filters | ✅ | ✅ | realtime tests + compat cases |
| Files: local/S3, thumbnails, tokens, range | ✅ | ✅ | files tests + compat file cases |
| Logs, cron, backups, settings, SQL endpoint | ✅ | ✅ | jobs/API tests + compat `logs.*`, `backups.*`, `settings.*` |
| Admin dashboard routes/API calls | ✅ | ✅ | branded build, 23/23 Playwright |
| Migrations (`_migrations`, Go history) | ✅ | ✅ Go baseline accepted, Rust migrations compile-time | compat go-boot + CLI tests |
| JS hooks / `pb_hooks` / JS migrations | ✅ (Go) | ❌ intentional product boundary | [ADR 0005](adr/0005-no-js-migrations.md) |
| Go plugin ABI / dynamic loading | ✅ (Go) | ❌ dynamic ABI replaced by compile-time Rust `Plugin` + API-level `RoutePlugin` | [rust-overview](../website/src/lib/content/rust-overview.html) |
| Plugin HTTP routes and `OnServe` | ✅ (Go) | ✅ API-level compile-time `RoutePlugin` (`routes()` installed through `route_specs`, `on_serve()` appended to the startup pipeline; core `Plugin` stays registration-only) | `crates/ferrobase-api/tests/route_plugin.rs` |
| Record CRUD pipeline from plugins (`app.Save`, proxy) | ✅ (Go) | 🚧 mostly landed (W22/W23): `ferrobase-record` `Record`/`RecordProxy`/`ProxyRecord`, public `RecordService` find/save/delete plus `transaction` (`BEGIN IMMEDIATE` + task-local scope, multiple saves commit or roll back atomically), ABI-v3 record hooks wired for HTTP and the service, the five request-level hooks on the HTTP path, the derive macro and staged file uploads in `save` (shared multipart pipeline; metadata-only files `400`) exist; `ferrobase_api::plugin_api` re-exports `Record`/`RecordService`/`RecordAppExt` (`b13673e`) and the transaction handle is closed (`3ed9843`). A batch handle is not needed: one record-service transaction is the unit. Residual: the create/update write pipelines still assemble/merge `Map<String, Value>` (including the auth password/tokenKey merge) and post-hydration read processing (expand/visibility/fields) still runs on maps; HTTP read-path hydration itself is closed (`1d8bf0f`), and no byte-level purity is claimed | [W22/W23](REMAINING_ALIGNMENT.md), [RFC 0003](rfc/0003-record-service-and-proxy.md) |
| Plugin query API | Go `dbx` (internal) | ✅ frozen `ferrobase_plugin_api::dbx` | [RFC](rfc/0001-dbx-layer.md), [T07](tickets/dbx-runtime-alignment/T07-freeze-and-re-export-the-public-dbx-api.md) |

`🟡` means a deliberately bounded subset, not an untested claim. The strict,
itemized backlog with acceptance criteria is
[`REMAINING_ALIGNMENT.md`](REMAINING_ALIGNMENT.md).

### Core-alignment design records

Landed pieces and remaining work per RFC:

- [RFC 0002](rfc/0002-core-server-lifecycle.md) — the host `ServerBuilder`
  lifecycle (bind → `OnServe` → freeze → accept → terminate), `ServeEvent`/
  `ServeTls`/`ServeError`, `bind_addr`/listener factory and the expanded
  `RouteContext`/`Response`/`RouteTable` API are implemented. The declarative
  **host** `RouteSpec` landed: `get`/`post`/`put`/`patch`/`delete` and
  `route(MethodSet, …)` plus `with_auth`/`named`/`body_limit`, installed with
  `ServerBuilder::route_spec`/`route_specs` into the same custom table,
  validation, global layers and manifest (test
  `route_spec_installs_handler_auth_and_manifest_name`). The plain HTTP
  CLI path uses `ServerBuilder::serve()`; the HTTPS CLI path binds its TLS
  listener, calls `prepare_with_listener` (so `OnServe` runs after bind and
  before accept with `ServeTls` metadata) and hands the prepared router plus
  listener to `serve_tls`, which still owns TLS/ACME termination. The
  **API-level** `RoutePlugin` trait landed at `2221f4d`:
  `ferrobase_api::server::RoutePlugin` (`Send + Sync + 'static`) declares
  `name()`, `routes() -> Vec<RouteSpec>` (default empty) and
  `on_serve(&mut ServeEvent<'_>) -> Result<(), ApiError>` (default `Ok`);
  `ServerBuilder::route_plugin` installs `routes()` immediately through the
  existing `route_specs` path and appends `on_serve` to the same startup
  pipeline (after bind, before freeze), moving the plugin into the hook. Routes
  and `on_serve` use the same validation, global middleware and manifest.
  `OnServe` ordering follows PocketBase: `on_serve_with_priority(priority, …)`
  and `RoutePlugin::on_serve_priority()` sort hooks by ascending priority with a
  stable tie order (`f506cd6`), matching `hook.Priority` (`-99` file cleanup,
  `999` cron start); plain `on_serve` is priority `0`. This is compile-time
  Rust, not Go's dynamic plugin ABI or JS; core `Plugin` stays
  `name`/`register`-only, and a plugin may implement both. A caller-supplied TLS
  configuration (mTLS, custom certificate sources) remains. Event-hook
  `Hook`/`AsyncHook` priority ordering is implemented (priority ascending,
  stable registration order).
- [RFC 0003](rfc/0003-record-service-and-proxy.md) — the authoritative
  `ferrobase-record` model, Rust-native proxy (no Go reflection), the public
  `RecordService` find/save/delete facade and the record hooks (ABI v3) are
  implemented. The record hooks fire from the shared pipeline for HTTP and the
  service; the five request-level hooks fire at the start of the HTTP REST
  handlers, and mailer, file, realtime and automatic-backup hooks are wired too.
  Staged file uploads in `save` are implemented: bytes attached with
  `StagedFile::with_bytes` go through the same select/validate/store pipeline as
  multipart HTTP on create and update; metadata-only staged files return `400`.
  The model hooks (`OnModel*`) cover records, collection writes and `_logs`
  request-activity rows, and arbitrary tables through
  `App::write_other_model` (the `_logs` request logger is one consumer);
  `write_other_model(table, value, action, write)` runs
  create/update/delete → `on_model_validate` → `on_model_*_execute`, awaits the
  caller-owned SQL write, then fires the matching after-success or after-error
  slot, and a before-hook error aborts without running the write. The public
  `trigger_other_model_create`/`_update`/`_delete` helpers remain for custom
  write boundaries (only create has success/error wrappers). The public
  transaction is `RecordService::transaction` (`3ed9843`): the future runs inside
  one `BEGIN IMMEDIATE` scope, nested record calls reuse it, and `Ok` commits
  while `Err` rolls back every record write; `transaction_rolls_back_all_record_writes_on_error`
  covers a create-then-invalid-save rollback. `ferrobase_api::plugin_api`
  re-exports `Record`/`RecordService`/`RecordAppExt` (`b13673e`); the frozen
  `ferrobase-plugin-api` crate cannot depend on core/api (cycle), so the API
  crate is the stable facade. A batch handle is not needed — the record-service
  transaction is the unit. W23 read-path hydration is closed (`1d8bf0f`):
  `row_to_record` hydrates through `Record::from_data`, and list/view/update/
  delete/expand convert with `Record::to_api_map()` only at the HTTP boundary.
  The residual is the create/update write pipeline (still assembling/merging
  `Map<String, Value>`, including the auth password/tokenKey merge) and
  post-hydration read processing (expand/visibility/fields still on maps); no
  byte-level purity is claimed.
- [RFC 0004](rfc/0004-extension-surfaces.md) — the fixed mail layout rendered
  through `ferrobase-template`, `TemplateKind::Html` contextual escaping,
  startup-applied Rust migrations, the collection-delete reference pre-scan and
  truncate-via-cascade are implemented. Escaping tracks text and attribute
  values (Go-compatible `& < > " '` set, no-space escaping in unquoted
  attributes), `<script>` bodies and `on*` event attributes (JS context:
  value position is JSON-encoded; quoted strings, template literals,
  `//`/`/* */` comments and a regexp heuristic are tracked), `<style>` bodies
  and `style` attributes (minimal `escape_css`), and URL attributes (`href`,
  `src`, `action`, `formaction`, `poster`, `cite`, `background`, `data`,
  `srcset`) with a scheme allowlist — relative values (`""`, `/`, `./`, `../`,
  `#`, `?`) and `http`, `https`, `mailto`, `tel`, `ftp` are HTML-escaped, any
  other scheme (including `javascript:`, `vbscript:`, `data:`) becomes exactly
  `#ZgotmplZ`. Quoted CSS strings use Go's `cssEscaper` (`\22`, `\27`, `\3c`,
  ...), while bare CSS values use Go's `cssValueFilter` (a token separator such
  as `red;}` and `expression(...)`/`-moz-binding` become `ZgotmplZ`). URL
  attributes normalize like Go's `urlNormalizer` (spaces, quotes and non-ASCII
  bytes percent-encoded; existing `%XX` preserved; `&` preserved and then
  HTML-escaped; unquoted values are escaped once, not twice). A CSS `url(...)`
  value (quoted, single-quoted or unquoted) is URL-filtered at the start and
  then normalized like Go's `urlNormalizer`; URL attributes and CSS `url(...)`
  values track the RFC 3986 part, so a value after `?`/`#` uses Go's
  `urlEscaper` and the scheme/authority/path part uses only the normalizer
  (no URL filter). A `<style>` body emits URL output unescaped while a `style`
  attribute appends the attribute escaper; quoted attribute values use Go's
  `attrEscaper` (`+` → `&#43;`, NUL → U+FFFD) and text-context escaping keeps
  `+` raw by design. `srcset` is filtered candidate by candidate, `Value::Html`
  is verbatim and `html` escapes once. This is still **not** Go's full
  `html/template`: there is no full JS parser (the regexp-vs-division test is a
  heuristic, comments are neutralized and character references in `on*`
  attributes are not decoded), `Value::Html` is trusted, `srcset` is split on
  commas, and the remaining CSS/URL limits are: there is no full CSS parser or
  CSS comment removal; URL-part tracking is character-based, so CSS `\`
  escapes and HTML character references in literal text are not decoded before
  choosing the part, and an ambiguous cross-branch part renders instead of
  returning Go's `ErrAmbigContext`; the committed part persists across URLs in
  a `<style>` body like Go's analyzer artifact; quoted event-handler strings
  keep this crate's JS escaper spelling; text-context `+` stays unescaped by
  design. See [`rust-templates.html`](../website/src/lib/content/rust-templates.html)
  for the per-context table.
  The CLI-command registry is **N/A / not a PocketBase contract** (v0.42.3 has
  no `OnConsole`); the fixed clap CLI covers the supported commands and no
  dynamic registry exists.

Product boundaries (JS runtime/migrations, Go plugin ABI, self-update, Windows,
hosted demo) and accepted non-byte-alignable residuals are listed in
[REMAINING_ALIGNMENT.md](REMAINING_ALIGNMENT.md) and are not counted as
remaining work.

## Verification gates

### Current verification (2026-12-02)

**Tree:** `master` `1d8bf0f`; the `feat/docs3` worktree branches from it and
changes documentation only. These are the current-tree figures.

| Gate | Command | Result |
|---|---|---|
| Workspace tests | `cargo test --workspace` | **2,083 passed / 0 failed / 10 ignored** |
| Differential oracle | `SKIP_BUILD=1 PB_ROOT=/Users/zhangjingshi/Documents/projects/pocketbase npm run compat:oracle` | **537/537 passed, 0 failed, 0 xfail, 0 skipped** (run on the W23 branch; same source). The first combined run was 536/537 on the known `import.unknown_field_type` wording flake ("unable to unmarshal" vs "cannot unmarshal"); the immediate rerun was 537/537, so the gate PASSES |
| Clippy | `cargo clippy --workspace --all-targets -- -D warnings` | clean (combined run, exit 0) |
| Formatting | `cargo fmt --all -- --check` | clean (combined run, exit 0) |
| Static site | `npm run site:build` | **40 HTML pages checked, PASS** (re-run in this pass) |

Everything below that cites an earlier commit is historical evidence **for that
commit**, not a claim about `1d8bf0f`. The previous docs pass reported
**2,075 / 0 / 10 ignored** at `23db619`, before `c594595`/`1d8bf0f`; that figure
is historical.

### Historical gates

Historical gates on the earlier merged tree (`2e9519e`), kept as the baseline of
record. After the record/mailer/file/realtime/auto-backup hook merges, the
`integration/pb-core-alignment` branch reported **2,016 workspace tests passed /
0 failed / 8 ignored**; the request-hooks commit adds **9** tests, and the
curated oracle was reported **537/537 exact** at that commit. The docs5 worktree
re-run passed **2,026 / 0 / 8 ignored**, and the master tree before the
staged-upload commit passed **2,045 / 0 / 9**. The staged-upload commit
`6e6c39c` passed **2,047 / 0 / 9 ignored**; the TLS/HTTPS `OnServe` commit
`ace4964` passed **2,048 / 0 / 9 ignored**. The HTML text-context autoescaping
commit `a121979` passed **2,051 / 0 / 9 ignored**; the model-hooks-for-`_logs`
commit `122f1f8` passed **2,052 / 0 / 9 ignored**; the declarative host
`RouteSpec` commit `dd2b313` passed **2,053 / 0 / 9 ignored**; the HTML
attribute/script context commit `efa77ed` passed **2,055 / 0 / 9 ignored**; the
API-level `RoutePlugin` commit `2221f4d` passed **2,056 / 0 / 9 ignored**; the
CSS-context/URL-scheme commit `0df86e2` passed **2,057 / 0 / 9 ignored**; the
generic other-model write pipeline commit `3bdcfaa` passed **2,059 / 0 / 9
ignored** (the two `other_model_pipeline.rs` tests). Those numbers predate the
`b13673e`/`4507629`/`3ed9843`/`f506cd6`/`0aa9329` batch and are historical.
Oracle at `3bdcfaa`: the first run reported **536/537** — the only diff was
`import.unknown_field_type` with a body length of 341 vs 338, the known
nondeterministic map-error text — and an immediate rerun reported **537/537
exact**.

| Gate | Command | Recorded result |
|---|---|---|
| Workspace tests (historical) | `cargo test --workspace` | **1,790 passed / 0 failed** (3 `#[ignore]` slow runs: two zip64 archives + a store microbenchmark) |
| Workspace tests (integration report) | `cargo test --workspace` on `integration/pb-core-alignment` | **2,016 passed / 0 failed / 8 ignored** — reported by the integration run after the hook merges; the request-hooks commit adds 9 tests |
| Workspace tests (docs5 re-run) | `cargo test --workspace` in `feat/docs5` | **2,026 passed / 0 failed / 8 ignored** — re-run in that worktree (88 test targets), including the nine request-hook tests |
| Workspace tests (staged uploads) | `cargo test --workspace` at `6e6c39c` | **2,047 passed / 0 failed / 9 ignored** — includes the 13 `record_service.rs` tests (create/update staged uploads) |
| Workspace tests (TLS `OnServe`) | `cargo test --workspace` at `ace4964` | **2,048 passed / 0 failed / 9 ignored** — adds the TLS `OnServe` lifecycle test `prepare_with_listener_runs_tls_on_serve_and_returns_router` (`serve_lifecycle.rs` now has 7 tests) |
| Workspace tests (HTML autoescaping) | `cargo test --workspace` at `a121979` | **2,051 passed / 0 failed / 9 ignored** — adds HTML text-context autoescaping; `ferrobase-template` lib 25 + rendering 28 + doctests |
| Workspace tests (model hooks for `_logs`) | `cargo test --workspace` at `122f1f8` | **2,052 passed / 0 failed / 9 ignored** — adds model hooks for `_logs` request-activity rows (`request_logs_fire_other_model_create_hooks`) |
| Workspace tests (HTML contextual escaping) | `cargo test --workspace` at `efa77ed` | **2,055 passed / 0 failed / 9 ignored** — adds attribute/event/script-body context selection; `html_kind_escapes_attribute_and_event_contexts` (title quote/`&`, `javascript:` URL, `onclick` JS) and `html_kind_script_body_uses_javascript_escaping` (`</script><b>` becomes `\u003C/script\u003E…`) |
| Workspace tests (API `RoutePlugin`) | `cargo test --workspace` at `2221f4d` | **2,056 passed / 0 failed / 9 ignored** — adds `route_plugin_installs_routes_and_runs_on_serve` (`crates/ferrobase-api/tests/route_plugin.rs`): a pre-bind `/plugin/ping` route returns `pong`, and `on_serve` asserts a bound local address, registers `/plugin/on-serve` and returns `200` |
| Workspace tests (CSS contexts/URL schemes) | `cargo test --workspace` at `0df86e2` | **2,057 passed / 0 failed / 9 ignored** — adds `html_kind_escapes_css_contexts_and_url_schemes`: a `red;}</style><script>` `style` attribute is CSS-escaped (no literal `</style>`), a `data:` URL becomes `#ZgotmplZ`, and `https://example.com/a?b=1` is preserved; `ferrobase-template` lib 25 + rendering 31 + doctests |
| Workspace tests (generic other-model pipeline) | `cargo test --workspace` at `3bdcfaa` | **2,059 passed / 0 failed / 9 ignored** — adds `write_other_model_runs_update_hooks_around_the_write` (exact order update → validate → update-execute → update-success on table `widgets`, action `Update`) and `write_other_model_fires_error_and_skips_write_when_a_hook_rejects` (write error fires update-error with `hook error: boom`; a delete before-hook error skips the write) |
| Workspace tests (docs truth pass) | `cargo test --workspace` at `23db619` | **2,075 passed / 0 failed / 10 ignored** — previous docs baseline, before `c594595`/`1d8bf0f`; template package had 71 tests |
| Workspace tests (URL/CSS escaping + W23 hydration) | `cargo test --workspace` at `1d8bf0f` | **2,083 passed / 0 failed / 10 ignored** — adds the URL-normalization/CSS-escaping template tests (`c594595`; 73 template tests = 25 lib + 46 integration + 2 doctests) and the W23 read-path hydration tests (`1d8bf0f`) |
| Workspace tests (URL parts + CSS `url()` + attribute `+`) | `cargo test --workspace` at `3bda5b4` | **2,092 passed / 0 failed / 10 ignored** (96 suites) — current; template package 82 tests = 25 lib + 55 integration + 2 doctests (+9): URL-part tracking for URL attributes and CSS `url(...)` (`?`/`#` use Go's `urlEscaper`; the scheme/authority/path part uses the normalizer without the URL filter), CSS `url(...)` normalization plus style-attribute escaping, and `attrEscaper`'s `+` → `&#43;`; a 700-vector Go differential (20 templates × 35 values) differs only on text-context `+` (intentional) and the pre-existing JS string-escaper spelling |
| Differential oracle (historical) | `SKIP_BUILD=1 npm run compat:oracle` | **537/537 exact** (0 failed, 0 tracked xfail) on the immediate rerun at `3bdcfaa`; the first run reported 536/537, with only `import.unknown_field_type` body length 341 vs 338 (known nondeterministic map-error text). Also reported at `0df86e2`, `2221f4d`, `efa77ed`, `a121979`, `122f1f8`, `dd2b313` and at the request-hooks and TLS `OnServe` commits |
| Go → Ferrobase data dir | `SKIP_BUILD=1 npm run compat:go-boot` | PASS |
| Backup/restore/crash drill | `npm run drill:backup` | 72/72 passed |
| Site/link check (historical) | `npm run site:build` | 40 HTML pages, build + link/anchor check PASS |
| Release archives (`r5j` **stale**; `r5k` **2/4**) | `node tools/release/package.mjs --verify-only --dist /tmp/fb-release-r5j` (and `…/fb-release-r5k`) | `r5j`: 4/4 PASS **at `3bdcfaa`** (checksum, members, payload, extracted `--version`), before the `b13673e`/`4507629`/`3ed9843`/`f506cd6`/`0aa9329` plus `c594595`/`1d8bf0f` work, so it is stale. `r5k` (current tree): **2/4** — both macOS targets rebuilt from `1d8bf0f` and verified, clean-dir smoke `/api/health` + `/_/` `200`: `aarch64-apple-darwin` 10,057,468 bytes `53eeb8f16beb…`, `x86_64-apple-darwin` 10,737,476 bytes `2b7430e1920e…`; the two Linux targets are **not built** (Docker daemon unavailable). No upload/tag — [release-archives.md](release-archives.md) |
| Docker image | `docker build -t ferrobase:local .` + container smoke | **local offline PASS; clean CI unverified** (P0.1 frontend fetch) |
| Clippy (historical) | `cargo clippy --workspace --all-targets -- -D warnings` | reported clean at `3bdcfaa` |
| Format (historical) | `cargo fmt --all -- --check` | reported clean at `3bdcfaa` |

These are compatibility and content gates, not a release certification. GA is
still blocked by P0.3/P0.4 (see [release-readiness.md](release-readiness.md)).

### Remaining work at a glance

| Class | Items |
|---|---|
| **Closed** | W22 public record service + hooks; `ferrobase_api::plugin_api` facade (`b13673e`); `RecordService::transaction` (`3ed9843`; a separate batch handle is not needed); `OnServe` priority ordering (`f506cd6`); CSS `url(...)` (`4507629`); JS/HTML contextual hardening (`0aa9329`); event-hook priority ordering; CSS contexts and the URL scheme allowlist; URL normalization + CSS string/value escaping (`c594595`); URL-part tracking, CSS `url(...)` normalization and the quoted-attribute `+` → `&#43;` table (`3bda5b4`); **W23 HTTP read-path hydration** through `Record` (`1d8bf0f`; oracle 537/537, wire risk LOW) |
| **Accepted residual** | W23 create/update write pipelines still assemble/merge `Map<String, Value>` (including the auth password/tokenKey merge) and post-hydration read processing (expand/visibility/fields) still runs on maps (internal; read-path hydration is closed, no byte-level purity claim); the full Go `html/template` analyzer limits (no full JS parser; regexp heuristic; comments neutralized; `on*` character references not decoded; `Value::Html` trusted; `srcset` comma split; no full CSS parser or CSS comment removal; URL-part tracking is character-based, so CSS `\` escapes and HTML character references in literal text are not decoded before choosing the part, and an ambiguous cross-branch URL part renders instead of Go's `ErrAmbigContext`; `+` stays unescaped in text nodes by design; quoted event-handler strings keep this crate's JS escaper spelling); caller-supplied TLS configuration; the accepted P1.x residuals in [release-readiness.md](release-readiness.md#known-residuals-accepted-not-ga-blockers-by-themselves) |
| **External / not run** | **P0.4** 72-hour soak (**NOT run**; the passed 300 s trend-gate run and bounded backup probes are pre-flight evidence only); **P0.3** real vendor certification (ACME/OAuth2/SMTP/S3); **P0.2** upload/tag and the Linux half of the `r5k` rebuild (2/4: both macOS targets rebuilt from `1d8bf0f` and verified, Linux blocked by the unavailable Docker daemon); **P0.1** clean-CI Docker build |

## Performance

Performance is **not** implied by compatibility. The benchmark
([`tools/bench/compare.mjs`](../tools/bench/compare.mjs)) starts both servers on
fresh data dirs, seeds identical fixtures and runs the same HTTP workloads
(health, list, filtered list, create, update, delete) with warmups and three
rounds. Full methodology and caveats: [`docs/bench/`](bench/README.md).

Median paired ratio, Rust/Go (3 rounds, 1/8/32 concurrent clients):

| Workload | c=1 | c=8 | c=32 |
|---|---:|---:|---:|
| Health | 1.19× | 1.02× | 1.04× |
| List 50 | 2.11× | 2.79× | 2.93× |
| Filter + sort | 1.86× | 2.79× | 2.59× |
| Create | 1.31× | 1.44× | 1.36× |
| Update | 1.61× | 1.75× | 1.69× |
| Delete | 1.48× | 1.64× | 1.70× |

**DELETE is no longer slower than Go.** The early benchmark measured
0.54×/0.27×/0.32×; two fixes closed that gap:

- **W5** replaced the per-delete connection open/configure with a warm
  transaction-connection pool (cap 4).
- **W5b** scoped local `ObjectStore::list(prefix)` traversal to the prefix
  directory, so file-cleanup cost no longer grows with the total file count.

A fresh 3-round run on the final merge measured 1.48×/1.64×/1.70× with zero
errors and Rust faster in 3/3 rounds at every level. The raw pre-W5
`docs/bench/compare.md` report is kept as a historical snapshot; the current
table is in [`docs/bench/README.md`](bench/README.md#delete-status). The machine
was loaded (load average ~9–11), so absolute req/s is lower than an idle host;
the per-round directions were consistent. This does not change the capability
verdict above.

## Bottom line

For normal PocketBase use — existing clients, REST/SSE, `pb_data`, dashboard,
files, auth, logs, backups — Ferrobase has the same tested capabilities, with
documented deviations in the audit. For **extending** PocketBase with Go or
JavaScript, it deliberately does not; Rust plugins and the frozen dbx API are
the supported equivalent. The public record model, Rust-native proxy,
find/save/delete service plus the `RecordService::transaction` scope, the
pipeline record hooks, the five request-level record hooks, the model hooks
(records, collection writes, `_logs` request-activity rows and arbitrary tables
via `App::write_other_model`) and the record/mailer/file/realtime/auto-backup
hooks are implemented, with the hook kinds in ABI v3
([RFC 0003](rfc/0003-record-service-and-proxy.md)); the API-level `RoutePlugin`
trait (compile-time routes + priority-ordered `on_serve`, not a dynamic ABI) is
implemented ([RFC 0002](rfc/0002-core-server-lifecycle.md)), and staged file
uploads in `save` are implemented (create/update through the shared upload
pipeline; metadata-only files return `400`). `ferrobase_api::plugin_api`
re-exports `Record`/`RecordService`/`RecordAppExt`; a batch handle is not needed
because one record-service transaction is the unit. The W23 HTTP read path now
hydrates through `Record` (`row_to_record` → `Record::from_data`, converted with
`to_api_map` at the HTTP boundary); the remaining W23 residual is the
create/update **write** pipeline (still assembling/merging `Map<String, Value>`,
including the auth password/tokenKey merge) and post-hydration read processing
(expand/visibility/fields), and no byte-level purity is claimed. The template
engine now normalizes URL attributes like Go and escapes CSS strings/values
like Go, with four documented CSS/URL limits. Release-readiness is a separate
question: the RC is buildable and smoke-tested, but the `r5j` archives are stale
(built at `3bdcfaa`), the `r5k` set is 2/4 (macOS rebuilt from `1d8bf0f`, Linux
blocked) and GA still requires P0.3/P0.4 — see
[`release-readiness.md`](release-readiness.md).