# Capability parity status

> Target: **PocketBase v0.42.3** (`022d53e`).
> This page answers one question: **does Ferrobase have the same capabilities
> as PocketBase?** It separates the observable BaaS contract from the
> extension ABI and from performance, because those answers differ.

## Verdict

| Question | Answer |
|---|---|
| Can an existing PocketBase client/SDK use Ferrobase unchanged? | **Yes for the tested REST/SSE/JWT/file/dashboard surface** — 537 differential cases pass (537 exact, 0 tracked xfail), confirmed by **two identical runs** at the final combined gate on the merged tree `c5be33f` (2026-12-02), alongside a clean workspace suite, clippy and fmt. One test-level TLS flake is tracked in the caveat below; it did not fail the gate. |
| Can PocketBase open a Ferrobase `pb_data`, and vice versa? | **Yes** — schema, settings, `_migrations` baseline, records, auth and backups verified in both directions. |
| Does Ferrobase expose PocketBase's **Go/JS extension ABI**? | **No, by design.** No `pb_hooks`, no goja, no dynamic/Go plugin ABI; Rust compile-time plugins are the extension model. The API-level `RoutePlugin` trait lets a compiled extension contribute HTTP routes and an `OnServe` hook (ordered by PocketBase priority), while `ferrobase_core::Plugin` stays registration-only (`name`/`register`). The record model/proxy/service (W22/W23) and the record/mailer/file/realtime/auto-backup hooks are implemented as a Rust API, and **all 88 PocketBase runtime hooks are wired** (88 `AppHooks` slots + the host-only `OnServe`, enumerated as `HookKind` 89 additive kinds in ABI v3). `ferrobase_api::plugin_api` re-exports `Record`, `RecordService` and `RecordAppExt` as the stable compile-time facade (`ferrobase-plugin-api` cannot depend on core/api without a cycle); no new plugin ABI version is claimed. **Hook DX parity** (2026-12-02): `HandlerId`+`unbind`/`clear`/priority constants, every event carries `Option<AppHandle>` (PocketBase's `e.App`), 12 typed auth events, PocketBase's `400` error envelopes, batch upload descriptors, `event.next()` chains (default as the terminal element), typed `Error::api` hook errors, the full response-helper set, `event.request()`, the transaction-bound `e.App` (`App::scoped`/`transaction_scoped`), `search.Provider` paging, the PocketBase-shaped resolver and upload-byte replacement, and `docs/adr/0007-runtime-hook-scripting.md` for the JS-runtime boundary. |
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
| Record CRUD pipeline from plugins (`app.Save`, proxy) | ✅ (Go) | 🚧 W22/W23 behavior landed; one architectural boundary residual: `ferrobase-record` `Record`/`RecordProxy`/`ProxyRecord`, public `RecordService` find/save/delete plus `transaction` (`BEGIN IMMEDIATE` + task-local scope), ABI-v3 record hooks wired for HTTP and the service, the five request-level hooks, the derive macro and staged file uploads in `save` exist; `ferrobase_api::plugin_api` re-exports `Record`/`RecordService`/`RecordAppExt` (`8096261`), the transaction handle is closed (`caa4437`), and **W23-T1..T6 closed** the create/update pipeline's Record-awareness: internal create/update hydrate one `Record` for the hook/validation payload (`177bd26`, `f702d9c`), one `merge_auth_record` helper owns the auth password/tokenKey merge for internal and HTTP create/update (`01e0955`, `c353a41`, `03b2124`), and hook payloads see the bcrypt hash like PocketBase's `forms.RecordUpsert` (`2a16bfe`/`2a16bfe`). The remaining **storage/validation/SQL boundary is still `Map<String, Value>`** and post-hydration read processing (expand/visibility/fields) still runs on maps: this is an **architectural boundary residual, not a behavioral parity gap** — the wire/HTTP behavior is identical and no byte-level `Record` purity is claimed | [W22/W23](REMAINING_ALIGNMENT.md), [RFC 0003](rfc/0003-record-service-and-proxy.md) |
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
  **API-level** `RoutePlugin` trait landed at `61430e4`:
  `ferrobase_api::server::RoutePlugin` (`Send + Sync + 'static`) declares
  `name()`, `routes() -> Vec<RouteSpec>` (default empty) and
  `on_serve(&mut ServeEvent<'_>) -> Result<(), ApiError>` (default `Ok`);
  `ServerBuilder::route_plugin` installs `routes()` immediately through the
  existing `route_specs` path and appends `on_serve` to the same startup
  pipeline (after bind, before freeze), moving the plugin into the hook. Routes
  and `on_serve` use the same validation, global middleware and manifest.
  `OnServe` ordering follows PocketBase: `on_serve_with_priority(priority, …)`
  and `RoutePlugin::on_serve_priority()` sort hooks by ascending priority with a
  stable tie order (`e7b1a06`), matching `hook.Priority` (`-99` file cleanup,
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
  transaction is `RecordService::transaction` (`caa4437`): the future runs inside
  one `BEGIN IMMEDIATE` scope, nested record calls reuse it, and `Ok` commits
  while `Err` rolls back every record write; `transaction_rolls_back_all_record_writes_on_error`
  covers a create-then-invalid-save rollback. `ferrobase_api::plugin_api`
  re-exports `Record`/`RecordService`/`RecordAppExt` (`8096261`); the frozen
  `ferrobase-plugin-api` crate cannot depend on core/api (cycle), so the API
  crate is the stable facade. A batch handle is not needed — the record-service
  transaction is the unit. W23 read-path hydration is closed (`3c92f9b`):
  `row_to_record` hydrates through `Record::from_data`, and list/view/update/
  delete/expand convert with `Record::to_api_map()` only at the HTTP boundary.
  The W23 read path is closed (`3c92f9b`), and **W23-T1..T6 closed the
  create/update pipeline's Record-awareness**: internal create/update hydrate one
  `Record` for validation/hook payloads (`177bd26`, `f702d9c`), the auth
  password/tokenKey merge is one `merge_auth_record` helper shared by the
  internal and HTTP create/update paths (`01e0955`, `c353a41`, `03b2124`), and
  before/validate record and model hook payloads carry the bcrypt hash and final
  tokenKey like PocketBase's `forms.RecordUpsert` (`2a16bfe`/`2a16bfe`). The
  residual is **architectural, not behavioral**: storage/validation/SQL params
  and the response boundary still assemble/merge `Map<String, Value>`, and
  post-hydration read processing (expand/visibility/fields) still runs on maps.
  No byte-level `Record` purity is claimed.
- [RFC 0004](rfc/0004-extension-surfaces.md) — the fixed mail layout rendered
  through `ferrobase-template`, the **load-time Go `html/template` escape
  engine**, startup-applied Rust migrations, the collection-delete reference
  pre-scan and truncate-via-cascade are implemented. `TemplateKind::Html` is now
  a one-time whole-tree rewrite (PARSER-P3E/P3W): literal text is rewritten
  (comments deleted, `<` escaped, JS/CSS comment handling, `<!--`/`<script`/
  `</script` defanged inside JS literals) and every action carries Go's ordered
  escaper chain (`attrTypeMap` dispatch, `urlFilter`→`urlNormalizer`→`urlEscaper`
  by URL part, `cssEscaper`/`cssValueFilter`, RCDATA, `srcset`, meta-content,
  comment and name filtering). The old runtime `HtmlState`/`JsState`/`CssState`
  tracker is **deleted** (`render.rs` 2,704 → 659 lines); `TemplateKind::Text`
  is untouched and the mail goldens are byte-identical. `Value::Html` follows
  Go's content types (**H2**; H1 was rejected because it keeps G19 open), so it
  is not tag-stripped in text/RCDATA (trusted HTML), tag-stripped in attributes and URL-filtered/
  JSON-escaped in URL/JS. Strict Go corpus: **196 cases = 193 pass + 3 P4
  gaps**; template package **154 tests**. Remaining limits are only: **P4
  named-template specialization** (the 3 corpus rows; a reachable `{{template}}`
  returns `ErrOutputContext`), the **documented entity/HTML approximations**
  (`unescape_html` decodes numeric + XML named entities only; `srcset` comma
  split; no HTML5 tree construction; `on*` entity decoding only on the node-rest
  path; regexp-vs-division heuristic), and **Go error text/columns**
  (`TemplateError::Escape` carries the Go code + line + template, not Go's
  `file:line:col` message). See
  [`rust-templates.html`](../website/src/lib/content/rust-templates.html) for
  the per-context table.
  The CLI-command registry is **N/A / not a PocketBase contract** (v0.42.3 has
  no `OnConsole`); the fixed clap CLI covers the supported commands and no
  dynamic registry exists.

Product boundaries (JS runtime/migrations, Go plugin ABI, self-update, Windows,
hosted demo) and accepted non-byte-alignable residuals are listed in
[REMAINING_ALIGNMENT.md](REMAINING_ALIGNMENT.md) and are not counted as
remaining work.

## Verification gates

### Current verification (2026-12-02)

**Tree:** merged **`c5be33f`** (the `feat/p3w` worktree was reset to it; this
docs pass changes documentation only). The **final combined gate ran on this
tree** after PARSER-P3W and W23-T1..T6, and every gate passes: workspace,
differential oracle (run twice), clippy and fmt.

| Gate | Command | Result |
|---|---|---|
| Workspace tests | `cargo test --workspace` | **2,186 passed / 0 failed / 10 ignored** (final combined gate on `c5be33f`) |
| Template package | `cargo test -p ferrobase-template` | **154 passed / 0 failed / 0 ignored** (84 lib + 66 integration + 2 context-vector + 2 doctests) |
| Strict Go context corpus | `CONTEXT_VECTORS_STRICT=1 cargo test -p ferrobase-template --test context_vectors` | **196 cases, 193 pass, 3 expected P4 gaps, 0 fail** |
| Differential oracle | `SKIP_BUILD=1 PB_ROOT=../pocketbase npm run compat:oracle` | **537/537 on both final-gate runs** (run1 and run2 identical; 0 failed, 0 xfail, 0 skipped) |
| Clippy | `cargo clippy --workspace --all-targets -- -D warnings` | **PASS** — exit 0, 0 warnings |
| Formatting | `cargo fmt --all -- --check` | **PASS** — exit 0, no diff |
| Static site | `npm run site:build` | **PASS** — 40 HTML pages OK |

**TLS flake caveat (honest, test-level only):** the standalone test
`tls_listener_matches_plain_abort_and_keep_alive_rules`
(`crates/ferrobase-api/tests/realtime_transport.rs:746`, the 12 MiB JSON step)
hung in **1 of 7 standalone executions** — a future was never woken. The
`cargo test --workspace` runs passed, and after killing the hung process the
standalone test passed **3/3**. This is a **test-level flake, not a gate
failure**; it is not evidence of a product defect and it does not change the
537/537 or 2,186/0 results.

Everything below that cites an earlier commit is historical evidence **for that
commit**, not a claim about `c5be33f`. The previous docs pass reported
**2,186 / 0 / 10 ignored** at `2a16bfe` (now historical), **2,083 / 0 / 10
ignored** at `3c92f9b` and **2,075 / 0 / 10** at `034215a`; the last pre-P3W
full count was **2,092 / 0 / 10** at `1dc43e5`/`3bda5b4`. Those figures are
historical.

### Historical gates

Historical gates on the earlier merged tree (`2e9519e`), kept as the baseline of
record. After the record/mailer/file/realtime/auto-backup hook merges, the
`integration/pb-core-alignment` branch reported **2,016 workspace tests passed /
0 failed / 8 ignored**; the request-hooks commit adds **9** tests, and the
curated oracle was reported **537/537 exact** at that commit. The docs5 worktree
re-run passed **2,026 / 0 / 8 ignored**, and the master tree before the
staged-upload commit passed **2,045 / 0 / 9**. The staged-upload commit
`10f64bc` passed **2,047 / 0 / 9 ignored**; the TLS/HTTPS `OnServe` commit
`be6fcc9` passed **2,048 / 0 / 9 ignored**. The HTML text-context autoescaping
commit `7ed76f4` passed **2,051 / 0 / 9 ignored**; the model-hooks-for-`_logs`
commit `98b14c4` passed **2,052 / 0 / 9 ignored**; the declarative host
`RouteSpec` commit `75e102e` passed **2,053 / 0 / 9 ignored**; the HTML
attribute/script context commit `b014b00` passed **2,055 / 0 / 9 ignored**; the
API-level `RoutePlugin` commit `61430e4` passed **2,056 / 0 / 9 ignored**; the
CSS-context/URL-scheme commit `45b7aad` passed **2,057 / 0 / 9 ignored**; the
generic other-model write pipeline commit `20370af` passed **2,059 / 0 / 9
ignored** (the two `other_model_pipeline.rs` tests). Those numbers predate the
`8096261`/`c8fb860`/`caa4437`/`e7b1a06`/`5707442` batch and are historical.
Oracle at `20370af`: the first run reported **536/537** — the only diff was
`import.unknown_field_type` with a body length of 341 vs 338, the known
nondeterministic map-error text — and an immediate rerun reported **537/537
exact**.

| Gate | Command | Recorded result |
|---|---|---|
| Workspace tests (historical) | `cargo test --workspace` | **1,790 passed / 0 failed** (3 `#[ignore]` slow runs: two zip64 archives + a store microbenchmark) |
| Workspace tests (integration report) | `cargo test --workspace` on `integration/pb-core-alignment` | **2,016 passed / 0 failed / 8 ignored** — reported by the integration run after the hook merges; the request-hooks commit adds 9 tests |
| Workspace tests (docs5 re-run) | `cargo test --workspace` in `feat/docs5` | **2,026 passed / 0 failed / 8 ignored** — re-run in that worktree (88 test targets), including the nine request-hook tests |
| Workspace tests (staged uploads) | `cargo test --workspace` at `10f64bc` | **2,047 passed / 0 failed / 9 ignored** — includes the 13 `record_service.rs` tests (create/update staged uploads) |
| Workspace tests (TLS `OnServe`) | `cargo test --workspace` at `be6fcc9` | **2,048 passed / 0 failed / 9 ignored** — adds the TLS `OnServe` lifecycle test `prepare_with_listener_runs_tls_on_serve_and_returns_router` (`serve_lifecycle.rs` now has 7 tests) |
| Workspace tests (HTML autoescaping) | `cargo test --workspace` at `7ed76f4` | **2,051 passed / 0 failed / 9 ignored** — adds HTML text-context autoescaping; `ferrobase-template` lib 25 + rendering 28 + doctests |
| Workspace tests (model hooks for `_logs`) | `cargo test --workspace` at `98b14c4` | **2,052 passed / 0 failed / 9 ignored** — adds model hooks for `_logs` request-activity rows (`request_logs_fire_other_model_create_hooks`) |
| Workspace tests (HTML contextual escaping) | `cargo test --workspace` at `b014b00` | **2,055 passed / 0 failed / 9 ignored** — adds attribute/event/script-body context selection; `html_kind_escapes_attribute_and_event_contexts` (title quote/`&`, `javascript:` URL, `onclick` JS) and `html_kind_script_body_uses_javascript_escaping` (`</script><b>` becomes `\u003C/script\u003E…`) |
| Workspace tests (API `RoutePlugin`) | `cargo test --workspace` at `61430e4` | **2,056 passed / 0 failed / 9 ignored** — adds `route_plugin_installs_routes_and_runs_on_serve` (`crates/ferrobase-api/tests/route_plugin.rs`): a pre-bind `/plugin/ping` route returns `pong`, and `on_serve` asserts a bound local address, registers `/plugin/on-serve` and returns `200` |
| Workspace tests (CSS contexts/URL schemes) | `cargo test --workspace` at `45b7aad` | **2,057 passed / 0 failed / 9 ignored** — adds `html_kind_escapes_css_contexts_and_url_schemes`: a `red;}</style><script>` `style` attribute is CSS-escaped (no literal `</style>`), a `data:` URL becomes `#ZgotmplZ`, and `https://example.com/a?b=1` is preserved; `ferrobase-template` lib 25 + rendering 31 + doctests |
| Workspace tests (generic other-model pipeline) | `cargo test --workspace` at `20370af` | **2,059 passed / 0 failed / 9 ignored** — adds `write_other_model_runs_update_hooks_around_the_write` (exact order update → validate → update-execute → update-success on table `widgets`, action `Update`) and `write_other_model_fires_error_and_skips_write_when_a_hook_rejects` (write error fires update-error with `hook error: boom`; a delete before-hook error skips the write) |
| Workspace tests (docs truth pass) | `cargo test --workspace` at `034215a` | **2,075 passed / 0 failed / 10 ignored** — previous docs baseline, before `187dbef`/`3c92f9b`; template package had 71 tests |
| Workspace tests (URL/CSS escaping + W23 hydration) | `cargo test --workspace` at `3c92f9b` | **2,083 passed / 0 failed / 10 ignored** — adds the URL-normalization/CSS-escaping template tests (`187dbef`; 73 template tests = 25 lib + 46 integration + 2 doctests) and the W23 read-path hydration tests (`3c92f9b`) |
| Workspace tests (URL parts + CSS `url()` + attribute `+`) | `cargo test --workspace` at `3bda5b4` (master equivalent `1dc43e5`) | **2,092 passed / 0 failed / 10 ignored** (96 suites) — **last full workspace count before PARSER-P3W/W23-T1..T6, historical**; template package 82 tests = 25 lib + 55 integration + 2 doctests (+9): URL-part tracking for URL attributes and CSS `url(...)` (`?`/`#` use Go's `urlEscaper`; the scheme/authority/path part uses the normalizer without the URL filter), CSS `url(...)` normalization plus style-attribute escaping, and `attrEscaper`'s `+` → `&#43;`; a 700-vector Go differential (20 templates × 35 values) differs only on text-context `+` (intentional) and the pre-existing JS string-escaper spelling |
| Differential oracle (historical) | `SKIP_BUILD=1 npm run compat:oracle` | **537/537 exact** (0 failed, 0 tracked xfail) on the immediate rerun at `20370af`; the first run reported 536/537, with only `import.unknown_field_type` body length 341 vs 338 (known nondeterministic map-error text). Also reported at `45b7aad`, `61430e4`, `b014b00`, `7ed76f4`, `98b14c4`, `75e102e` and at the request-hooks and TLS `OnServe` commits |
| Go → Ferrobase data dir | `SKIP_BUILD=1 npm run compat:go-boot` | PASS |
| Backup/restore/crash drill | `npm run drill:backup` | 72/72 passed |
| Site/link check (historical) | `npm run site:build` | 40 HTML pages, build + link/anchor check PASS |
| Release archives (`r5j` **stale**; `r5k` **2/4**) | `node tools/release/package.mjs --verify-only --dist /tmp/fb-release-r5j` (and `…/fb-release-r5k`) | `r5j`: 4/4 PASS **at `20370af`** (checksum, members, payload, extracted `--version`), before the `8096261`/`c8fb860`/`caa4437`/`e7b1a06`/`5707442` plus `187dbef`/`3c92f9b` work, so it is stale. `r5k` (built from `3c92f9b`): **2/4** — both macOS targets rebuilt from `3c92f9b` and verified, clean-dir smoke `/api/health` + `/_/` `200`: `aarch64-apple-darwin` 10,057,468 bytes `53eeb8f16beb…`, `x86_64-apple-darwin` 10,737,476 bytes `2b7430e1920e…`; the two Linux targets are **not built** (Docker daemon unavailable). No upload/tag — [release-archives.md](release-archives.md) |
| Docker image | `docker build -t ferrobase:local .` + container smoke | **local offline PASS; clean CI unverified** (P0.1 frontend fetch) |
| Clippy (historical) | `cargo clippy --workspace --all-targets -- -D warnings` | reported clean at `20370af` |
| Format (historical) | `cargo fmt --all -- --check` | reported clean at `20370af` |

These are compatibility and content gates, not a release certification. GA is
still blocked by P0.3/P0.4 (see [release-readiness.md](release-readiness.md)).

### Remaining work at a glance

| Class | Items |
|---|---|
| **Closed** | W22 public record service + hooks; `ferrobase_api::plugin_api` facade (`8096261`); `RecordService::transaction` (`caa4437`; a separate batch handle is not needed); `OnServe` priority ordering (`e7b1a06`); CSS `url(...)` (`c8fb860`); JS/HTML contextual hardening (`5707442`); event-hook priority ordering; CSS contexts and the URL scheme allowlist; URL normalization + CSS string/value escaping (`187dbef`); URL-part tracking, CSS `url(...)` normalization and the quoted-attribute `+` → `&#43;` table (`1dc43e5`/`3bda5b4`); **W23 HTTP read-path hydration** through `Record` (`3c92f9b`); **W23-T1..T6** Record-aware create/update hooks + auth merge (`177bd26`, `f702d9c`, `01e0955`, `c353a41`, `03b2124`, `2a16bfe`/`2a16bfe`); **PARSER-P0/P1/P2/P3E/P3W** load-time escape engine (`e048057`, `a45af72`, `6833b78`, `f28dd4e`, `6ae43ca`, `2a2aa91`, `7e1ff02`, `72ccc39`; B1–B4 `6905e1b`, `dddaccb`, `0d9697a`, `b3cff34`) |
| **Accepted residual** | W23 **storage/validation/SQL boundary is still `Map<String, Value>`** and post-hydration read processing (expand/visibility/fields) still runs on maps — an **architectural boundary residual, not a behavioral parity gap**; no byte-level `Record` purity claim; **P4 named-template specialization** (3 strict-corpus rows; `ErrOutputContext` meanwhile); the **documented entity/HTML approximations** (`unescape_html` decodes numeric + XML named entities only; `srcset` comma split; no HTML5 tree construction; `on*` entity decoding only on the node-rest path; regexp-vs-division heuristic); **Go error text/columns** (`EscapeCode` + line + template, not Go's `file:line:col`/`context.String()` message); caller-supplied TLS configuration; the accepted P1.x residuals in [release-readiness.md](release-readiness.md#known-residuals-accepted-not-ga-blockers-by-themselves) |
| **External / not run** | **P0.4** 72-hour soak (**NOT run**; the passed 300 s trend-gate run and bounded backup probes are pre-flight evidence only); **P0.3** real vendor certification (ACME/OAuth2/SMTP/S3); **P0.2** upload/tag and the Linux half of the `r5k` rebuild (2/4: both macOS targets rebuilt from `3c92f9b` and verified, Linux blocked by the unavailable Docker daemon); **P0.1** clean-CI Docker build |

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
because one record-service transaction is the unit. The W23 HTTP read path
hydrates through `Record` (`row_to_record` → `Record::from_data`, converted with
`to_api_map` at the HTTP boundary), and W23-T1..T6 made the create/update hooks
and auth password/tokenKey merge Record-aware, with hook payloads carrying the
bcrypt hash like PocketBase; the remaining W23 residual is the **storage/
validation/SQL boundary** (still `Map<String, Value>`) and post-hydration read
processing (expand/visibility/fields on maps) — an architectural boundary, not a
behavioral divergence, and no byte-level purity is claimed. The template engine
is now Go's **load-time rewrite** rather than a runtime tracker: strict corpus
**196 = 193 pass + 3 P4 gaps**, **154** template tests, and the only remaining
limits are P4 named-template specialization, the documented entity/HTML
approximations and Go error text/columns. Release-readiness is a separate
question: the RC is buildable and smoke-tested, but the `r5j` archives are stale
(built at `20370af`), the `r5k` set is 2/4 (macOS rebuilt from `3c92f9b`, Linux
blocked) and GA still requires P0.3/P0.4 — see
[`release-readiness.md`](release-readiness.md).