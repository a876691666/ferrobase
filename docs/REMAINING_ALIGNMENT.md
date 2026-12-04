# Remaining alignment work — strict backlog

> Target: **PocketBase v0.42.3** (`022d53e`), assessed 2026-12-01 and
> rescoped 2026-12-02.
> Structure follows the ask-matt main flow: spec → work items, with explicit
> blocking edges and acceptance tests. A work item is closed only by evidence,
> not by a ticket status.
>
> Baseline at assessment: 1,663 workspace tests, 283/283 differential cases,
> Go↔Ferrobase data-dir boot, 72/72 backup checks. The merged branches below
> added the W6/W7/W8/W10/W11 differential cases; the **historical merged-tree
> gate is 1,790 workspace tests and 537/537 differential cases** (recorded at
> the bottom of this page). Those numbers are kept as the baseline of record.
> The later `integration/pb-core-alignment` branch, after the record, mailer,
> file, realtime and auto-backup hook merges, reported **2,016 workspace tests
> passed / 0 failed / 8 ignored**; the request-hooks commit adds **9** more
> tests, and the curated oracle was reported at **537/537 exact** at that
> commit (historical). A `cargo test --workspace` re-run in the docs5 worktree passed
> **2,026 / 0 failed / 8 ignored**, the staged-upload commit `10f64bc` passed
> **2,047 / 0 failed / 9 ignored**, the TLS/HTTPS `OnServe` commit
> `be6fcc9` passed **2,048 / 0 failed / 9 ignored**, the HTML text-context
> autoescaping commit `7ed76f4` passed **2,051 / 0 failed / 9 ignored**, the
> model-hooks-for-`_logs` commit `98b14c4` passed **2,052 / 0 failed / 9
> ignored**, the declarative host `RouteSpec` commit `75e102e` passed
> **2,053 / 0 failed / 9 ignored**, the HTML attribute/script context commit
> `b014b00` passed **2,055 / 0 failed / 9 ignored**, the API-level
> `RoutePlugin` commit `61430e4` passed **2,056 / 0 failed / 9 ignored**, the
> CSS-context/URL-scheme commit `45b7aad` passed **2,057 / 0 failed / 9
> ignored**, and the generic other-model write pipeline commit `20370af`
> passes **2,059 / 0 failed / 9 ignored**. At `20370af` the curated oracle's
> first run reported **536/537** — only `import.unknown_field_type` body length
> 341 vs 338, the known nondeterministic map-error text — and an immediate
> rerun reported **537/537 exact** (historical). Those are reported/re-run
> evidence, not a new certification. **Current merged tree (`c5be33f`,
> 2026-12-02), final combined gate — all gates pass:** `cargo test --workspace`
> **2,186 passed / 0 failed / 10 ignored**; `cargo test -p ferrobase-template`
> **154 passed / 0 failed**; strict Go context corpus **196 cases = 193 pass +
> 3 P4 gaps**; curated oracle **537/537 on both runs** (run1 and run2
> identical; 0 failed, 0 xfail, 0 skipped); clippy **exit 0 / 0 warnings**;
> `fmt --check` **exit 0 / no diff**; site build **40 HTML pages OK**. One
> standalone TLS test flake
> (`tls_listener_matches_plain_abort_and_keep_alive_rules`, 1 of 7 standalone
> executions, future never woken) is tracked as a test-level flake, not a gate
> failure. The `2a16bfe` docs pass **2,186 / 0 / 10**, the last pre-P3W full
> count **2,092 / 0 / 10** at `1dc43e5`/`3bda5b4`, the previous docs baselines
> **2,083 / 0 / 10** at `3c92f9b` and **2,075 / 0 / 10** at `034215a`, and the
> `20370af` figures below are **historical**.
>
> **2026-12-02 rescope — W22/W23 are no longer non-goals.** The approved core
> alignment moves the public record pipeline (W22) and the dynamic record proxy
> (W23) **into scope**; W23 overrides the prior product boundary. The router /
> lifecycle / plugin bridge and the template / CLI / migration / data-semantics
> decisions are recorded in [RFC 0002](rfc/0002-core-server-lifecycle.md),
> [RFC 0003](rfc/0003-record-service-and-proxy.md) and
> [RFC 0004](rfc/0004-extension-surfaces.md).
>
> **What has actually landed (2026-12-02, `integration/pb-core-alignment`
> `8596d68`).**
> Record model/proxy, public `RecordService` (find/save/delete), record hooks
> wired from the shared pipeline for **both HTTP create/update/delete and
> `RecordService`** (`crates/ferrobase-api/src/record_hooks.rs`, 8 tests), the
> mailer (`on_mailer_send`, `App::send_mail` as the production send path), file
> (`on_file_download`, `on_file_token`) and realtime
> (`on_realtime_connect`/`_subscribe`/`_message`) hooks, automatic-backup
> `on_backup_create` through the `Weak<App>` cron bridge, the five
> request-level `OnRecord*Request` hooks on the HTTP path, `ABI_VERSION = 3`
> with 36 `HookKind` variants, the host `ServerBuilder` lifecycle
> (bind → OnServe → freeze → accept → terminate) with `ServeEvent`/
> `ServeTls`/`ServeError`, the expanded `RouteContext`/`Response`/`RouteTable`
> API, the fixed mail layout rendered through `ferrobase-template`,
> startup-applied compiled Rust migrations (one transaction per migration,
> JavaScript still rejected), collection-delete reference pre-scan,
> truncate-via-cascade, the record-pipeline model hooks (records, collection
> writes and `_logs` request-activity rows), the W23
> `RecordProxy` derive and staged file uploads in `RecordService`.
> A later commit (`be6fcc9`) added the HTTPS CLI adoption: the CLI builds
> `ServeTls::Local`/`Acme`, binds the HTTPS listener, calls
> `ServerBuilder::prepare_with_listener` (which runs `OnServe` with the real
> listener and TLS metadata, then freezes the router) and hands the prepared
> router plus listener to `serve_tls`; TLS/ACME termination stays in the CLI.
> A later commit (`7ed76f4`) added `TemplateKind::Html` text-context
> autoescaping: every action result is escaped with the Go-compatible
> `& < > " '` set unless it is `Value::Html`; `raw` and `html` produce
> `Value::Html`, with `html` returning already-escaped output so it is not
> escaped twice.
> A later commit (`75e102e`) added the declarative **host** `RouteSpec`:
> `ferrobase_api::server::RouteSpec` with `get`/`post`/`put`/`patch`/`delete`
> and `route(MethodSet, …)` constructors plus `with_auth`/`named`/`body_limit`
> builders, installed through `ServerBuilder::route_spec`/`route_specs` into
> the same custom route table, validation, global layers and manifest. The
> spec type-erases the axum handler in an installer closure, so compiled
> plugins/embedders can build `Vec<RouteSpec>` without borrowing the builder.
> A later commit (`b014b00`) extended `TemplateKind::Html` to a minimal HTML
> state (text, tag, quoted/unquoted attribute value, comment, `<script>`/
> `<style>` raw body) and selects the escaper by context: text/attribute values
> use `html.EscapeString`; `on*` event attributes and `<script>` bodies use the
> JS escaper; `<style>` bodies use HTML escaping (no CSS parser); URL
> attributes (`href`, `src`, `action`, `formaction`, `poster`, `cite`,
> `background`, `data`, `srcset`) replace `javascript:`/`vbscript:` (after
> removing ASCII whitespace/control chars) with exactly `#ZgotmplZ`, otherwise
> HTML-escape. `Value::Html` stays verbatim and the `html` builtin stays
> escaped-once.
> A later commit (`45b7aad`) replaced the style/URL handling: `<style>` bodies
> and `style` attributes then used a minimal `escape_css` — ASCII alphanumerics,
> space/tab, `-`, `_`, `.`, `#` and `%` pass through; every other character is
> emitted as a CSS hex escape (`\XX `), so `red;}</style><script>` cannot break
> out into markup — and URL attributes use a scheme allowlist: relative values
> (`""`, `/`, `./`, `../`, `#`, `?`) and `http`, `https`, `mailto`, `tel`, `ftp`
> are HTML-escaped, while any other scheme (including `javascript:`,
> `vbscript:`, `data:`) becomes exactly `#ZgotmplZ`. At that commit this was
> **not** Go's full analyzer (no CSS/JS parser, conservative normalization, no
> contextual URL-in-CSS handling); `c8fb860` and `187dbef` later added the CSS
> `url(...)` context, URL normalization and CSS string/value escaping.
> A later commit (`61430e4`) added the **API-level** `RoutePlugin` extension
> trait: `ferrobase_api::server::RoutePlugin` (`Send + Sync + 'static`) declares
> `name()`, `routes() -> Vec<RouteSpec>` (default empty) and
> `on_serve(&self, &mut ServeEvent<'_>) -> Result<(), ApiError>` (default
> `Ok`). `ServerBuilder::route_plugin(plugin)` installs `routes()` immediately
> through the existing `route_specs` path and appends `on_serve` to the same
> startup pipeline (after bind, before freeze; registration order at
> `61430e4`, since superseded by `e7b1a06` priority ordering), moving the
> plugin into the hook; routes and `on_serve` go through the same validation,
> global middleware and manifest. Coverage:
> `route_plugin_installs_routes_and_runs_on_serve` in
> `crates/ferrobase-api/tests/route_plugin.rs` (pre-bind `/plugin/ping` returns
> `pong`; `OnServe` asserts a bound local address, registers
> `/plugin/on-serve`; both `200`). This is **compile-time API-level** Rust, not
> Go's dynamic plugin ABI and not JS; `ferrobase_core::Plugin` remains
> registration-only (`name`/`register`), and a plugin may implement both.
> A later commit (`20370af`) added the **generic other-model write pipeline**:
> `App::write_other_model(table, value, action, write)` takes a caller-owned
> `FnOnce() -> Future<Output = Result<()>>` SQL write, fires the action's
> PocketBase-ordered before hooks (create/update/delete →
> `on_model_validate` → `on_model_*_execute`), awaits the write, then fires
> `on_model_after_*_success` or `on_model_after_*_error` (message =
> `error.to_string()`); a before-hook error aborts without running the write.
> Public `trigger_other_model_update`/`_delete` now sit alongside
> `trigger_other_model_create`; custom write-boundary callers can compose them,
> and the create success/error wrappers are unchanged. `_logs` request rows
> remain one consumer of the same slots. Coverage:
> `crates/ferrobase-core/tests/other_model_pipeline.rs` (exact update phase
> order on `widgets`; update-error text `hook error: boom`; a rejecting delete
> before hook skips the write entirely).
> A later commit (`8096261`) added the `ferrobase_api::plugin_api` facade:
> it re-exports `Record`, `RecordService` and `RecordAppExt` so a compiled
> extension does not import internal module paths. The frozen
> `ferrobase-plugin-api` crate cannot depend on core/api without a dependency
> cycle, so `ferrobase_api` is the stable facade; no new plugin ABI version is
> claimed (hook kinds stay ABI v3).
> A later commit (`caa4437`) added the public `RecordService::transaction`:
> `BEGIN IMMEDIATE` plus the database layer's task-local scope, so every record
> operation awaited inside the future uses the same connection. Multiple saves
> commit together or roll back together, nested record calls reuse the
> surrounding scope, and the test
> `transaction_rolls_back_all_record_writes_on_error` asserts that a failed
> second save rolls back the first insert. **The transaction handle is closed;
> a separate batch handle is not needed because one transaction is the unit.**
> A later commit (`e7b1a06`) added `OnServe` priority ordering:
> `ServerBuilder::on_serve_with_priority(priority, hook)` and
> `RoutePlugin::on_serve_priority()` sort hooks by ascending priority with a
> stable tie order, matching PocketBase's `hook.Priority` (`-99` file cleanup,
> `999` cron start); plain `on_serve` is priority `0`. The lifecycle test
> `on_serve_hooks_run_by_priority_then_registration_order` covers the order.
> A later commit (`c8fb860`) added the CSS `url(...)` context: an action inside
> a CSS `url()` value uses the URL filter (scheme allowlist) instead of CSS
> escaping. The normalizer landed later in `187dbef`; CSS `url(...)` still does
> not use it (a documented limit).
> A later commit (`5707442`) hardened JavaScript and HTML contexts: value
> position is JSON-encoded, quoted strings, template literals and
> `//`/`/* */` comments are tracked, a one-token heuristic classifies `/` as
> regexp-open vs division, unquoted attribute values use no-space escaping, and
> `srcset` is filtered candidate by candidate. It adds nine tests
> (`html_kind_js_quoted_strings_cannot_break_out`,
> `html_kind_js_template_literal_cannot_break_out`,
> `html_kind_js_line_comment_cannot_break_out`,
> `html_kind_js_block_comment_cannot_break_out`,
> `html_kind_js_regexp_cannot_break_out`,
> `html_kind_js_value_context_json_encodes`,
> `html_kind_js_state_resets_after_script_and_stays_outside_strings`,
> `html_kind_unquoted_attribute_values_use_no_space_escaping`,
> `html_kind_srcset_filters_each_candidate`); at `5707442` the template package
> had 71 tests.
> A later commit (`187dbef`) normalized URL attributes and escaped CSS strings
> and values like Go. URL attributes now run `urlFilter` then Go's
> `urlNormalizer`: spaces, quotes and each non-ASCII/non-URL byte are
> percent-encoded as lowercase hex, existing `%XX` escapes are preserved, `&`
> is preserved and then HTML-escaped, and unquoted values are normalized before
> no-space escaping (no double escaping). Inside `<style>`/`style`, quoted CSS
> strings use Go's `cssEscaper` (`\22`, `\27`, `\3c`, ...), while bare values
> use Go's `cssValueFilter` after CSS-escape decoding: token separators such as
> `red;}` and `expression(...)`/`-moz-binding` become `ZgotmplZ`, safe values
> pass through. Coverage: 73 template tests (25 lib + 46 integration + 2
> doctests; +2 integration tests). **Still not Go's full CSS/URL analyzer:** CSS
> `url(...)` is filter+HTML-escaped but not URL-normalized, there is no
> URL-part tracking after `?`/`#`, `+` is not emitted as `&#43;`, and there is
> no full CSS parser or comment removal.
> A later commit (`3c92f9b`) closed the **W23 read-path hydration**: HTTP
> record reads now decode a SQL row in `row_to_record`, hydrate through
> `Record::from_data`, and convert with the new `Record::to_api_map()` only at
> the HTTP boundary (list/view/update/delete/expand). `query_one_map`/the
> unchanged `query_one_by_id` keep non-HTTP consumers (auth lookups, file/view
> probes, `RecordService`) on the map shape; wire output is unchanged and the
> oracle stayed 537/537 (wire risk **LOW**). At that commit W23 was still
> **partial** for the create/update pipelines (which then assembled/merged
> `Map<String, Value>`, including the auth password/tokenKey merge) and for
> post-hydration read processing (expand/visibility/fields still run on maps);
> no byte-level purity is claimed. The create/update half was addressed by the
> W23-T1..T6 batch below.
> A later commit (`3bda5b4`) closed the remaining URL/CSS gaps. URL
> attributes and CSS `url(...)` values now track Go's `urlPart`: a value after
> `?`/`#` uses `urlEscaper` (`&`, `=`, `%XX`, spaces and non-ASCII are all
> percent-encoded), the scheme/authority/path part uses only the normalizer
> (no URL filter), and the start of the URL keeps filter+normalizer. CSS
> `url(...)` is normalized instead of HTML-escaped in all three quoting forms;
> `<style>` body output is not HTML-escaped while `style` attributes still get
> the attribute escaper; CSS strings follow Go's URL-part-dependent escaper
> selection. Quoted attribute values use Go's `attrEscaper` table, so `+`
> becomes `&#43;` and NUL becomes U+FFFD; text nodes deliberately keep `+`
> unescaped. The commit adds 9 integration tests (82 template tests = 25 lib +
> 55 integration + 2 doctests); a 700-vector Go differential (20 templates ×
> 35 values) differs only on text-context `+` (intentional) and the
> pre-existing JS string-escaper spelling. Remaining limits: no full CSS
> parser or CSS comment removal; URL-part tracking is character-based (CSS
> `\` escapes and HTML character references are not decoded before choosing
> the part) and renders ambiguous cross-branch parts instead of returning
> `ErrAmbigContext`; the committed part persists across URLs in a `<style>`
> body exactly like Go's analyzer artifact.
> A later batch (`177bd26`, `f702d9c`, `01e0955`, `c353a41`, `03b2124`,
> `2a16bfe`/`2a16bfe`) closed **W23-T1..T6**: internal create and update hydrate
> one `Record` for the validation/hook payload (`177bd26`, `f702d9c`), one
> `merge_auth_record` helper owns PocketBase's auth password/tokenKey merge for
> the internal and HTTP create/update paths (`01e0955`, `c353a41`, `03b2124`),
> and record/model before+validate hook payloads now carry the bcrypt password
> hash and final tokenKey, matching PB's `forms.RecordUpsert` submit-time
> hashing (`2a16bfe`). The **storage/validation/SQL params and response
> boundary remain `Map<String, Value>`**, and post-hydration read processing
> (expand/visibility/fields) still runs on maps: that is an **architectural
> boundary residual, not a behavioral parity gap** — wire/HTTP behavior is
> unchanged and no byte-level `Record` purity is claimed.
> A later batch (`f28dd4e`, `6ae43ca`, `2a2aa91`, `7e1ff02`, `72ccc39`, with
> B1–B4 `6905e1b`/`dddaccb`/`0d9697a`/`b3cff34` and the P0 corpus `e048057`)
> landed **PARSER-P3E/P3W**: the Go `html/template` escape pass now runs at
> load time for `TemplateKind::Html` (`context.rs`, `transition.rs`,
> `escapers.rs`, `escape.rs`), the runtime `HtmlState`/`JsState`/`CssState`
> tracker is **deleted** (`render.rs` 2,704 → 659 lines), and text rewriting,
> pipeline rewriting, branch joins and `ErrEndContext`/`ErrBranchEnd`/
> `ErrAmbigContext`/`ErrPredefinedEscaper`/`ErrPartialCharset` are real.
> `Value::Html` follows Go content types (**H2**, RFC 0005 §3.6): trusted in
> text/RCDATA, tag-stripped in attributes, URL-filtered/JSON-escaped in URL/JS;
> H1 (unconditional pass-through) was rejected because it keeps G19 open.
> Strict Go corpus **196 = 193 pass + 3 P4 gaps**; template package **154
> tests**; `Text` output stays byte-identical.
> **Not landed:** **P4 named-template specialization** (the 3 corpus rows:
> `template/call-attr`, `template/call-text`, `template/call-text-context`; a
> reachable `{{template}}` returns `ErrOutputContext` meanwhile), the
> **documented entity/HTML approximations** (`unescape_html` decodes numeric +
> XML named entities only; `srcset` comma split; no HTML5 tree construction;
> `on*` entity decoding only on the node-rest path; regexp-vs-division
> heuristic) and **Go error text/columns** (`EscapeCode` + line + template, not
> Go's `file:line:col`/`context.String()` message). Still open too: the W23
> storage/validation/SQL map boundary and post-hydration read processing, a
> caller-supplied TLS configuration (mTLS, custom certificate sources), P0.3
> real vendor certification, P0.4 72-hour soak and the manual P0.2
> upload/rebuild (`r5j` is stale and the `r5k` macOS archives are being
> rebuilt). Event-hook `Hook`/`AsyncHook` priority
> ordering is implemented (priority ascending, stable registration order); the
> CLI-command registry is **N/A / not a PocketBase contract**. Do not describe
> the program as complete.

## Scope rule

Included: every observable, runtime, performance, verification or
non-intentional architecture gap, plus the approved core-alignment work:

- **W22/W23** — public Rust record pipeline (`RecordService`) and dynamic
  Rust-native record proxy; model, proxy, service and HTTP/service record hooks
  landed plus the request-level hooks on the HTTP path, the typed
  `RecordProxy` derive, staged file uploads in `save`, the
  `ferrobase_api::plugin_api` re-export, `RecordService::transaction`, the
  HTTP read-path hydration through `Record` (`3c92f9b`) and the W23-T1..T6
  create/update Record-awareness (hooks + auth merge). The remaining W23 work
  is the **storage/validation/SQL map boundary** and post-hydration read
  processing (expand/visibility/fields): an internal architectural boundary,
  not a wire/behavior gap (RFC 0003).
- Router/lifecycle/plugin route bridge (RFC 0002): route table, host lifecycle
  and request/response API landed on both plain HTTP and HTTPS (the CLI adopts
  `prepare_with_listener`), including the declarative host `RouteSpec`
  (`route_spec`/`route_specs` into the same table, validation, layers and
  manifest) and the **API-level** compile-time `RoutePlugin` trait
  (`name`/`routes`/`on_serve`/`on_serve_priority`, installed with
  `ServerBuilder::route_plugin`; core `Plugin` stays registration-only).
  `OnServe` priority ordering matches PocketBase (`on_serve_with_priority`,
  stable ties). A caller-supplied TLS configuration remains. Event-hook
  `Hook`/`AsyncHook` priority ordering is implemented. Templates/CLI/migrations/
  data semantics (RFC 0004): template mail layout, the **load-time Go
  `html/template` escape engine** (`context.rs`/`transition.rs`/`escapers.rs`/
  `escape.rs`; runtime tracker deleted; text rewrite, escaper-chain selection,
  branch joins and escape-error codes), startup migrations, delete pre-scan and
  truncate-via-cascade landed. Remaining template limits are only **P4
  named-template specialization** (3 strict-corpus rows), the **documented
  entity/HTML approximations** (`unescape_html` numeric + XML named set,
  `srcset` comma split, no HTML5 tree construction, `on*` node-rest entity
  decoding, regexp heuristic) and **Go error text/columns**; the CLI-command
  registry is **N/A / not a PocketBase contract**.
  P0.3, P0.4 and the manual P0.2 upload/rebuild also remain.

Excluded as **product boundaries** (not bugs, not work items unless the
product changes):

- JavaScript runtime, `pb_hooks`, goja and JS/TS migrations (ADR 0002/0005).
- Go plugin ABI and dynamic plugin loading.
- Admin UI branding/assets being Ferrobase-specific (ADR 0004).
- `ferrobase update` / online self-update, and `migrate down` for Go's built-in
  JS migrations (compile-time Rust migration model).
- `--automigrate`, `migrate collections` and `migrate history-sync`.
- Windows build/service integration.
- Installer auto-opening a browser URL.
- Hosted demo / custom domains.
- `ferrobase_plugin_api::dbx` not re-exporting internal `BuildContext` helpers.

Accepted **non-byte-alignable residuals** are evidence, not work items: P1.1,
P1.3, P1.4, P1.8, W14's ECDSA nonce and `@random` (see the disposition table
and RFC 0004 §5).

Everything else is a work item.

---

## P0 — runtime and failure semantics

| ID | Gap / current evidence | Acceptance | Blocked by |
|---|---|---|---|
| **W1** ✅ closed | Production writes use the retry helpers. **2026-12-01 (`w1-retry-work`):** record create/update and standalone delete use `with_write_transaction` / a retried delete scope; core collection save/delete/truncate, settings, OTP/MFA, `_authOrigins`/`_externalAuths` and auth-record updates use the single-statement or transaction retry. **2026-12-01 (`w1b-batch-work`):** `POST /api/batch` now retries the complete unit (open scope → all items → commit) with the 12-try 100ms→1s schedule; failed attempts roll back and discard realtime effects, and item handlers flag lock contention instead of retrying inside the scope. Evidence: `transient_external_lock_retries_the_whole_batch_once`, `persistent_external_lock_returns_pb_envelope_and_rolls_back`, `item_lock_retries_whole_batch_without_partial_apply`. | Transient external write lock: create/update/delete succeeds within 12-attempt budget; persistent lock returns PB-compatible envelope; multi-statement unit retried atomically via transaction, not a partially retried statement. | — |
| **W2** ✅ closed | `Database::transaction` now takes the same fair gate as `begin_transaction_scope` (gate → writer lock everywhere); nested transaction inside a scope becomes a savepoint, avoiding deadlock. Evidence: db gate/savepoint/reuse tests + API concurrent `/api/sql` INSERT + DELETE + collection save with zero `SQLITE_BUSY`. | Concurrent `/api/sql` write + record DELETE + collection save serializes on one writer, no `SQLITE_BUSY` leak, no deadlock; rollback tests unchanged. | — |
| **W3** ✅ closed | `with_conn_retry` now covers collection list/filter/item probes, collection-cache load, auth lookups, files record/view-file lookups, OTP/MFA/OAuth2/email reads and settings load (42 call sites across core/API, 29 outside `records.rs`); moved-value closures borrow/clone so retries can re-run. Evidence: `crates/ferrobase-api/tests/write_retry_contention.rs` drives an HTTP `auth-with-password` lookup plus the `_authOrigins` side-row write under an external `BEGIN IMMEDIATE` writer, alongside the record create/update contention cases. | Transient lock on collection list and auth lookup succeeds; at least one non-record live contention integration test. | — |
| **W4** ✅ closed | Request-log writer, backup aux `VACUUM INTO`, cron log cleanup and `PRAGMA optimize` now use `App::aux_db()` / pooled `acquire_conn()`; no private non-test `Connection::open(auxiliary.db)` remains. Evidence: 593 API, 100 core, 20 db and 19 backup tests; acquisition-counter tests assert pool use and size 20. | All non-exclusive aux operations use `App::aux_db()`; exclusive `VACUUM`/one-shot maintenance documented; test asserts aux pool size/profile. | — |
| **W5** ✅ closed | Standalone DELETE reused a newly opened/configured connection and its file cleanup walked the entire storage root. Fixed by the warm transaction-connection pool (cap 4) and by scoping local `list(prefix)` to the prefix directory. Evidence: 3-round DELETE ratios **1.48×/1.64×/1.70×** (c=1/8/32, 0 errors, before 0.54/0.27/0.32); with ~3,500 stored files, DELETE 0.12 ms / 7,342 req/s vs Go 0.16 ms / 5,281. | Reuse writer/transaction connection or warm transaction pool; 3-round c=8/c=32 ≥0.8× Go, or residual gap accepted with profiling evidence. | W2 |
| **W5b** ✅ closed | File cleanup regression found by W25: local `ObjectStore::list(prefix)` walked every file under the storage root, so DELETE degraded with total file count (312 files → 17 ms). `list` now resolves and descends only the prefix directory, preserving flat-prefix semantics, symlink/traversal rejection and backup `list("")`. Evidence: 5,000 unrelated dirs microbench 196 ms → 60 µs (list) and 256 ms → 278 µs (delete_prefix); full files/API tests pass. | Prefix-scoped traversal; unrelated directories unreadable must not affect list/delete; missing/unsafe prefixes handled; tests. | W5 |

## P1 — observable contract items (open unless marked ✅ closed)

| ID | Gap / current evidence | Acceptance | Blocked by |
|---|---|---|---|
| **W6** ✅ closed | Batch now accepts `application/x-www-form-urlencoded` bodies with Go's `@jsonPayload`/ParseForm merge rules (query wins for urlencoded, body wins for multipart), charset and malformed-body envelopes. Premise correction: Go v0.42.3 **rejects** duplicate values covered by a full unique index inside one batch; both roll back. Real deltas fixed: empty-value unique errors now carry `data.<field>.validation_not_unique`, and partial unique indexes defer to SQLite predicate semantics. Evidence: 14 new Go-oracle cases (307/307 at merge), 37 batch tests. | Go-oracle differential cases for form batch with `@jsonPayload`, files, limits, and duplicate-unique semantics; 3/3 or explicit documented decision. | — |
| **W7** ✅ closed | Filter relation joins: joined `listRule` applied as Go's extra constraint in filters and dotted sorts (`nil` still gates); SQL-function relation-path args supported; `:each` all-match and `:length` non-multi verification. Evidence: 291/291 differential cases at merge (8 new), live-SQL schema and HTTP API tests. | Differential filter/sort cases for each item, including multi-valued relations and forbidden joins; no xfail. | — |
| **W8** ✅ closed | OAuth2: redirect/auth and provider user-info matrix are differentially covered, including the two malformed-provider deltas. **Closed 2026-12-01 (`w8b-oauth-work`):** OIDC claims are type-checked like Go's typed struct (`sub`, `name`, `preferred_username`, `picture` and `email` must be strings; `email_verified` stays `any`), so a numeric OIDC `sub` answers Go's `400 Failed to fetch OAuth2 user.` instead of being stringified into a login. A missing provider user id is no longer a user-fetch error: it flows to the external-auth save, whose required `_externalAuths.providerId` schema field yields `data.providerId` (`validation_required`) under `Failed to authenticate.`; the row is validated before Ferrobase's non-transactional record write so nothing is persisted (Go rolls the just-created record back inside its transaction). GitHub integer ids and every conforming provider mapping are unchanged. Evidence: `110_oauth2_provider_matrix.json` 27/27 exact (0 xfail), full suite 537/537 at the final gate, unit tests `fetch_user_rejects_non_string_oidc_claims` and `auth_with_oauth2_missing_provider_id_reaches_external_auth_validation`. | Close both xfail deltas or explicitly classify non-conforming-provider payloads as out of contract. | — |
| **W9** ✅ closed | MFA password flow: full `401 {mfaId}` → second factor → token state machine, including wrong/expired/mismatched factors, consumed sessions and `?mfaId=`. Evidence: 18 differential cases, 0 failure. | Differential case for `401 {mfaId}` → second factor → token, including wrong/expired factors. | — |
| **W10** ✅ closed | `POST /api/sql`: 32/32 differential cases (CRUD, multi-statement read/write, rollback, row/column caps, DDL `changes()`, error/auth/method/content-type/form envelopes). | Differential cases for SELECT/INSERT/UPDATE/DELETE, multi-statement, transaction and error envelopes; remove 🟡 or document delta. | — |
| **W11** ✅ closed | View collections: 25/25 cases (materialized fields, CRUD/list/filter/sort/nested views, errors, deletion). **Residual closed 2026-12-01 (`w11-bind-work`).** `POST`/`PATCH /api/collections` now decode bodies like Go's `RequestEvent.BindBody`: `application/json`, `application/x-www-form-urlencoded` and `multipart/form-data` with Go's case-sensitive lowercase prefix dispatch (other content types fail the first bind). The form binder reproduces the observed typed-struct rules: only exact `form`-tagged keys bind, scalars take the first value, `fields.*` is ignored (Go does not populate a slice of structs; a literal `fields=` value panics Go into a 500 and is tracked as a non-gap), `@jsonPayload` is unmarshalled over the form, and every `*string` rule materializes as `""` (form-created view collections therefore fail `validation_nil`). `json.MatchCaseInsensitiveNames` applies only to `collectionCreate`'s `{type,name}` pre-bind — `Name`/`NAME` seed the scaffold while `Fields`/`ListRule`, nested field members and every update payload stay exact-case — and `encoding/json` v2 duplicate/ambiguous member rejection plus the decoder's trailing-byte tolerance are matched. Evidence: 36-case oracle probe matrix, `tests/compat/cases/zz_125_collection_bind.json` (15/15), full suite 537/537 at the final gate, unit tests `collection_create_form_*` / `collection_create_json_*` / `collection_update_form_*`. Kept non-gap: auth options accumulate the cross-field MFA error where Go early-returns after the struct-level rule error (identical with exact-case JSON; unchanged by this work). | Go/Rust cases for materialized fields, sample rows, dry-run and deletion; remove 🟡 or document delta. | — |
| **W12** ✅ closed | Collection import: 32/32 cases (upsert/merge, `deleteMissing`, view regeneration, exact validation text, JSON/form/empty/null binding). | Import fixture with view collection comparing fields, indexes, rules and `_collections` rows; exact match or documented delta. | — |
| **W13** ✅ closed | Dry-run view: 18/18 cases (fields + sample with masked temp ids, errors, binding, auth, GET fallback). | Differential dry-run response for fields/sample/errors. | — |
| **W14** ✅ closed | Settings tests: 25/25 response cases + 9/9 side-effect checks (recording SMTP, SigV4 S3 probe, Apple ES256). **JOSE order residual closed 2026-12-01 (`w14-apple-work`):** the Apple client-secret JWT is now emitted with Go's exact `encoding/json` bytes — header `alg,kid,typ`; claims `iss,sub,aud,exp,iat` with `aud` as an array and integer numeric dates; Go's HTML/U+2028 escaping for claim strings; unpadded base64url and a 64-byte `r‖s` ES256 signature — locked by an oracle vector at a fixed key/time. Full-token bytes differ from a captured Go token only in the ECDSA nonce (Go signs with `crypto/rand`, so two Go runs differ too; both signatures verify): header/claims are byte-identical. **Not claimed:** full-token byte equality. | Each response and side effect compared to Go, including failure modes. | — |
| **W15** ✅ | **Closed 2026-12-01 (`w15-rate-work`).** Invalid/expired tokens are now loaded as guests (`auth::load_auth` marker) and rejected by `auth::reject_unknown_token`, which is layered after the rate limiter and the body limit but before the handlers (Go priorities `loadAuthToken` -1020 → `rateLimit` -1000 → `bodyLimit` -990 → route middlewares 0 → `rejectUnknownToken` 9999). Routes with a priority-0 auth middleware (settings/collections/logs/crons/sql/backups/files-token/auth-refresh/request-email-change/impersonate) still delegate to their handler so the route-specific 401/403/404 wins; this also fixes `PATCH /api/settings` with an expired token (was the generic message). Batch sub-requests now run Go’s inline `checkCollectionRateLimit` (`RateLimitState::check_batch_item`: `collection:action` + `*:action` + the synthetic `METHOD path`/`path` labels, superuser/excluded-IP skip, limiter id `collectionId+action+audience`) inside the batch transaction, so a max-1 bucket fails the second item with the nested `data.requests.N.response` 429 and rolls back. A settings save now also unbinds `__pbRateLimitersCleanup__` eagerly like `OnSettingsReload` (the next rate-limited request re-creates it). Evidence: `tests/compat/cases/104_w15_token_limiter_order.json`, `105_w15_batch_rate_limit.json`, rust unit tests for invalid-token ordering/no-write/route-specific 401, batch collection+path rules, superuser skip and concurrent batches; live Go-oracle probes matched byte-for-byte. | Differential tests for token-expiry/limiter order and concurrent batch sub-requests. | — |
| **W16** ✅ | **Closed 2026-12-01 (`w15-rate-work`); the v0.42.3 behaviour differs from the backlog note.** `apis/record_auth_otp_request.go` has no resend window at all — only `request-verification`/`request-password-reset` use `@limit…Email_` store keys (already implemented in `email_api.rs`) — so two immediate `request-otp` calls legitimately create and email two codes (verified live against the oracle). The actual internal limiter is the inline `checkRateLimit(e, "@pb_otp_"+record.Id, {5,180})` in `record_auth_with_otp.go`; it was already ported and is now locked by `tests/compat/cases/106_w16_otp_reuse.json` (five attempts allowed across every OTP id of the record, sixth is 429 even with a correct code, unknown id never reaches the counter, exact Go message). Real delta found and fixed: Go guards the “>9 non-expired OTPs → reuse `otps[0]`” creation limit with `if !e.App.IsDev()`, while Rust applied it in dev mode too; dev now always creates a fresh code. Evidence: existing `101_auth_otp_limits.json`, new `106_w16_otp_reuse.json`, Rust tests for prod reuse/dev always-new/no-resend window. | OTP resend windows and lockout behavior match Go, including concurrent requests. | — |
| **W17** ✅ | **Closed 2026-12-01 (`w15-rate-work`); UTC is PocketBase's schedule semantics.** `tools/cron.New()` sets `timezone: time.UTC` and v0.42.3 never calls `SetTimezone` (no `time.Local` use in the non-test tree; the oracle’s `go test ./tools/cron` passes its `TestCron`/`TestSchedule` default-timezone assertions), so Ferrobase’s UTC default is correct rather than a deviation. `Schedule::is_due_at` renders each tick in the target `chrono_tz` zone exactly like Go’s `runDue`+`NewMoment`; new focused tests assert the UTC default, the spring-forward gap never firing and the fall-back overlap firing twice, and `tests/compat/cases/107_w17_cron.json` locks `/api/crons` expression normalization, `__pb*` ordering and the `__pbAutoBackup__` add/remove lifecycle. Residual: none observed (DST evaluation is time-based, so the HTTP differential only covers registration/normalization; the evaluation evidence is the focused unit suite plus the oracle source/unit tests). | Cron timezone/DST differential test. | — |

| **W18** ✅ closed | Backup restore's S3 download cap was a hard-coded 20 GiB `RestoreOptions` default. It is now runtime config (`Config::backup_max_download_bytes`, env `FERROBASE_BACKUP_MAX_DOWNLOAD_BYTES`, `0` = unlimited) wired through `BackupManager::with_restore_options`; the API applies it to both the `HEAD Object` pre-check and the streamed `GET` budget. Go's own `core/backup_restore.go` copies with an unbounded `io.Copy`, so 20 GiB remains an intentional Ferrobase `pb_data` volume guard (the same allowance as `ExtractLimits::UPLOAD`). Evidence: `ferrobase-jobs` S3 restore tests (manager-configured limit, `0` = unlimited, pre-check leaves data untouched) and `backups_restore_s3_respects_the_configured_download_cap_before_streaming` (204, no `GET`, no temp archive). | Go-compatible cap setting/behavior and test. | — |
| **W19** ✅ closed | **Closed 2026-12-01 (`w19-outbox-work`).** Realtime delivery is now Go's fire-and-forget per client. Each `Client` has an unbounded `tokio::sync::mpsc` outbox; `Client::send` appends and returns immediately, so a stalled SSE consumer can never block a record mutation or another client. The connection task is the single consumer of its outbox, so frames stay in FIFO order (Go's one-goroutine-per-message `Send` does not even guarantee that). `Broker::broadcast`/`broadcast_message`/`deliver_many` are synchronous and enqueue-only; the 64-slot bounded buffer, `SlowClientPolicy` (`Wait`/`Drop`/`Disconnect`), the opt-in wait deadline and the concurrent `join_all` fan-out were removed as no longer needed. `send_record_events` and the OAuth2 redirect relay are fire-and-forget too. Evidence: rewritten `crates/ferrobase-realtime/tests/slow_client_backpressure.rs` (256-message stalled-consumer bursts return immediately and drain in order, 200-frame SSE envelope/`PB_CONNECT` order, per-client isolation, discarded client reported as `failed`), new API test `records::realtime_tests::stalled_realtime_consumer_does_not_block_record_mutations` (80 sequential HTTP creates with an unpolled receiver, all 80 events then drained in order), and the previously hanging `batch::tests::rolled_back_batches_emit_no_realtime_events` / `records::cascade_tests::cascade_emits_post_order_delete_events_and_update_events` now pass. | Slow-client differential test; prove buffer unobservable or remove it. | — |
| **W20** ✅ closed | **Closed 2026-12-01 (`w20-mime-work`, `w20b-mime-work`).** The stored `Content-Type` is a port of `mimetype` v1.4.16's tree for the documented formats. Ported: OLE2 subtypes (msi/msg/pub/doc/xls/ppt plus generic OLE) including the full `internal/cdf` `SummaryInformation`/`DocumentSummaryInformation` `NameOfApplication` fallback (VT_LPSTR/VT_LPWSTR properties, short and long property streams, root-name scan, and the present-but-unrecognized short-circuit), the XML subtree (RSS/Atom/KML/GPX/XLIFF/COLLADA/GML/X3D/TCX/AMF/3MF/XFDF/OWL/CycloneDX), the JSON subtrees (GeoJSON/glTF/CycloneDX; HAR stores `application/json`), Netpbm, RFC 822 and GEDCOM. **Binary signatures are hand-ported (`w20-mime-work`):** the matcher no longer delegates content detection to `infer`; a 6,242-case replay corpus (211 binary seed payloads — every binary node of `mimetype`'s tree plus the octet-stream fallback — with full/truncated/zero-appended/xor-mutated variants) has 0 mismatches, and the 57 fixture payloads in `tests/fixtures/mime/` pass. Infer-only formats (PAR2, LZ4, bzip3, DSF, LLVM bitcode, QCOW2, `.Z`, DER X.509, DEX) fall back to `application/octet-stream` like Go; CR2 maps to `image/tiff` and Unix `ar` to `application/x-archive`. **Verification complete:** 6,242 binary + 3,148 text = 9,390/9,390 exact corpus replays, plus 57 fixtures; OLE2 mutated-CDF regressions included. | `crates/ferrobase-files/tests/fixtures/mime/` corpus (**57 payloads**, all 52 original fixtures unchanged) + `expected.json` captured from the Go oracle, `tests/mime_parity.rs`, and the 6,242-case `tests/mime_signature_corpus.rs` replay; focused OLE parser unit tests; `cargo test -p ferrobase-files`. | — |
| **W21** | ✅ **closed 2026-12-01 (`w20-mime-work`):** interop is explicit and testable. `GoCompatibleDirCache::migration_report()` returns `GoCertAction::Reuse` / `Reissue { files, reason }` and `GoAccountAction`; startup logs are derived from that decision. Merging is impossible (Go stores one key per host file, rustls-acme one `CertifiedKey` for all hosts), so per-host PocketBase caches import the host-independent account key and order exactly one new certificate; the reason is carried in `GO_PER_HOST_REISSUE_REASON`, logged with `reissue=true`, documented in [`tls.md`](tls.md) and asserted by normal/per-host fixture-directory tests. | `crates/ferrobase-cli` TLS tests `acme_cache_round_trip_through_go_dir_cache_does_not_reissue` and `per_host_go_cache_is_explicitly_reissued_and_becomes_compatible`; `cargo test -p ferrobase-cli --bin ferrobase` (the crate has no lib target). | — |

### W8/W9 evidence (2026-12-01)

Commit `Implement W8/W9 OAuth2 and MFA parity evidence` on branch
`w8-oauth-work` (base `05fede4`), closing W9. The two remaining W8
malformed-provider deltas were closed on branch `w8b-oauth-work` (base
`1aa772c`); W8 is now fully closed. Evidence is executable Go-oracle
differential cases; no external network is used.

**W8 — OAuth2 redirect/auth/user-info envelope**

- `tests/compat/fake-oauth2-provider.mjs` is an in-process loopback provider
  (token + per-provider user-info endpoints, Basic client authentication
  asserted, required `Notion-Version`/`Client-Id` headers asserted, failure
  profiles for token 400/500/empty/error-body and user-info 401/non-JSON).
  `tests/compat/diff-api.mjs` starts it on an ephemeral port only when a case
  references `${oauth2_base}` and masks the per-call state/PKCE values with the
  new `mask_oauth2` normalizer.
- `109_oauth2_redirect_and_dispatch.json` (11 cases): GET 307 / POST 303
  redirect envelopes for missing/unknown state and undecodable bodies; disabled
  and missing collection envelopes; GET/PUT/OPTIONS dispatch.
- `110_oauth2_provider_matrix.json` (27 cases): `/auth-methods` provider
  envelope (state/PKCE/authUrl/authProviders masked where random); OIDC
  (verified/unverified/invalid/string `email_verified`, avatar-download
  failure), Google, GitHub (integer id + verified-primary `/emails` re-fetch and
  the no-verified-email failure), Notion (`bot.owner.user`), Twitch (`data[0]`
  and empty data), Microsoft (Graph `mail`); token responses as JSON,
  `application/x-www-form-urlencoded`, numeric-string `expires_in`, missing
  `expires_in` (empty `meta.expiry`), plus 400 token/user-info envelopes and
  form-validation errors.
- Narrow parity fixes found by those cases: `TokenResponse` accepts a numeric
  string `expires_in` (form-encoded and JSON), and the OAuth2 `meta` always
  carries Go's empty-string `expiry` when the token has no lifetime.

The two W8 deltas that used to be tracked as `xfail` in
`110_oauth2_provider_matrix.json` are closed (2026-12-01, `w8b-oauth-work`);
malformed-provider payloads now match Go exactly:

1. OIDC `sub` as a JSON number: Go decodes into a typed `string` and answers
   `400 Failed to fetch OAuth2 user.`. Ferrobase now rejects a non-string value
   for every OIDC string claim (`sub`, `name`, `preferred_username`, `picture`,
   `email`) before mapping, so the numeric `sub` is never stringified into a
   login. `email_verified` stays `any` (`cast.ToBool`), and non-OIDC providers
   (GitHub's `int64` `id`, ...) keep their own typed mappings.
2. Missing provider user id: both answer 400 from the transactional
   external-auth save's required `providerId` validation —
   `{"data":{"providerId":{"code":"validation_required","message":"Cannot be blank."}},"message":"Failed to authenticate.","status":400}`.
   The empty id reaches that path, the `_externalAuths` row is validated with
   the same collection-schema required rule Go's `txApp.Save` runs, and
   Ferrobase validates it before its non-transactional record write so no
   record/link survives (Go rolls the record back inside its transaction).

Fixture limitations (documented, not gaps): a successful
`/api/oauth2-redirect` relay needs a live SSE subscription client, so it is
covered by `crates/ferrobase-api` unit tests rather than the HTTP runner; an
avatar served from loopback is refused by Ferrobase's SSRF guard, so only the
avatar-download failure branch is compared locally (provider avatars are public
HTTPS in production).

**W9 — MFA password flow**

`111_mfa_password_flow.json` (18 cases) seeds `_mfas`/`_otps` through
`/api/sql` and compares the full state machine: `401 {mfaId}` with no token or
record; same-method reuse rejected without consuming the session; OTP second
factor issues the regular `{record,token}` envelope and consumes the session and
OTP row; unknown, expired (2000-01-01 created, 300 s duration) and
other-record sessions rejected with Go's exact messages and cleanup; wrong OTP
code keeps both session and OTP alive, then the correct code completes;
`?mfaId=` query-string path; a failed first-factor password does not consume the
session; numeric `mfaId` binding error; `/auth-methods` MFA/OTP state. The file
restores the collection's MFA/OTP flags at the end so later auth case files are
unaffected.


## P2 — extension/API and internal architecture

| ID | Gap / current evidence | Acceptance | Blocked by |
|---|---|---|---|
| **W22** ✅ closed (RFC 0003) | The public `RecordService` (`find_by_id`, `find_by_id_with_expand`, `save`, `delete`, `transaction`) is implemented in `ferrobase-api` over the shared HTTP pipeline, so validation/rules/realtime match HTTP. Record hooks (`on_record_*` before/success/error) fire from the shared pipeline for **both HTTP create/update/delete and the service** (`record_hooks.rs`, 8 tests) and are in ABI v3; the five request-level `OnRecord*Request` hooks fire at the start of the HTTP REST handlers (`request_hooks.rs`, 9 tests). `save` accepts staged files with bytes and runs the same selection/validation/storage as multipart HTTP (13 service tests), rejecting metadata-only staged files with `400`. `ferrobase_api::plugin_api` re-exports `Record`/`RecordService`/`RecordAppExt` (`8096261`) and `RecordService::transaction` (`caa4437`, `BEGIN IMMEDIATE` + task-local scope, atomic multi-save commit/rollback) closes the transaction handle. A batch handle is not needed: one record-service transaction is the unit. No JS-style save interception and no dynamic plugin host. | A plugin can create/update/delete through `RecordService` with PocketBase validation, rules, files and realtime effects; hooks fire in PB order; HTTP stays byte-identical. | W23 |
| **W23** ✅ behavior landed; storage boundary residual (RFC 0003) | `ferrobase-record` owns the authoritative `Record` (`RecordData`, typed accessors, original snapshot, expand, staged-file metadata plus optional bytes via `StagedFile::with_bytes`) plus the Rust-native `RecordProxy` trait and `ProxyRecord` wrapper. There is no Go reflection and no `interface{}` dispatch. `RecordService` saves hydrate through the same pipeline; `find_by_id` bypasses `viewRule` like Go; `save` stores staged file bytes through the shared upload pipeline on create/update (metadata-only files return `400`) and does not persist custom data. **Read path closed (`3c92f9b`).** **W23-T1..T6 closed the create/update Record-awareness** (`177bd26`, `f702d9c`, `01e0955`, `c353a41`, `03b2124`, `2a16bfe`/`2a16bfe`): internal create/update hydrate one `Record` for the validation/hook payload, one `merge_auth_record` helper owns the auth password/tokenKey merge for all four paths, and record/model before+validate hook payloads see the bcrypt hash + final tokenKey like PB's `forms.RecordUpsert`. What remains is **architectural, not behavioral**: the storage/validation/SQL params and response boundary still assemble/merge `Map<String, Value>`, and post-hydration read processing (expand/visibility/fields) still runs on maps. **No byte-level `Record` purity is claimed**, and this is not a wire/HTTP parity gap. **W23 is in scope** and overrides the prior non-goal. | Staged extraction (model → read path → write path → RecordService → public proxy / ABI v3), each stage gated by 537/537 and the workspace suite; no reflection; HTTP byte-identical. | — |
| **W24** ✅ closed | **Closed 2026-12-01 (`w24-sql-work`, `w20b-mime-work`).** Record/cascade skeletons render through dbx `ListQuery`/`Join`, `Query::exists`/`count_row`/`record_no_op_update`, `SelectQuery::to_count_sql` and `json_each_exists`; the installer INSERT+DELETE stays one documented two-statement transaction. `view_query.rs` now renders the view sample through `Query::sample_subquery`, the single file-field probe through `SelectQuery`, and the multi-value `INNER JOIN json_each` probe through `ListQuery`/`Join::inner` with `json_each_source`; trusted identifiers stay quoted and filenames/limits are bound. **Residual:** intentional `RawExpr` wrappers for filter/resolver fragments and test/seed helpers, by design. | Every site represented by a dbx expression/helper; no value interpolation; focused tests pin rendered SQL/params and SQLite error text is unchanged. | — |


## P3 — verification gaps

| ID | Gap / current evidence | Acceptance | Blocked by |
|---|---|---|---|
| **W25** ✅ closed | Harness now supports `--seed-records 10000/100000`, bounded-memory seeding, a multipart `upload` workload, external HTTP/HTTPS endpoints (`--go-url`/`--rust-url`), soak sampling of peak RSS/WAL, and histogram-based latency for long runs. Evidence: 10k all-workload smoke (0 errors), 100k list/filter proof, external Go+Rust TLS run, 3 s soak. | Add those scenarios, report memory/WAL growth and paired ratios. | W5 |
| **W26** ✅ closed | `crates/ferrobase-api/tests/write_retry_contention.rs` holds a real external `BEGIN IMMEDIATE` with a 20 ms app `busy_timeout`: transient lock → HTTP record create 200 and exactly one row; persistent lock → PocketBase `400 {"data":{},"message":"Failed to create record.","status":400}` with zero rows; a concurrent collection read and `auth-with-password` stay live. WAL does not block readers behind a writer, so the read half proves liveness; forced read `SQLITE_BUSY` remains covered by the db busy-injection test. | HTTP contention tests for write and read, asserting retry success and PB-compatible failures. | W1, W3 |

## P1 residuals — final disposition (2026-12-01)

These are the `todo.md` P1 items; each is fixed or accepted with evidence.

| Item | Outcome |
|---|---|
| **P1.1** multi-relation sort | **Deterministic superset, not exact Go page parity.** Same status, `totalItems`, id set and item bodies. Go's representative joined row is SQLite-plan-dependent (adding indexes + `ANALYZE` changed Go's own order on all five cases); Ferrobase appends the base `id` as the final `ORDER BY` key for multiple/back-relation sorts without a unique key, so every page walk returns each record exactly once in a stable order. |
| **P1.2** phantom-cache statuses | **Fixed to Go's observable behavior.** After a failed first import save: list-records `400` generic; record view/PATCH/DELETE and collection PATCH/DELETE `404` generic (collection cache kept); truncate/create `400` with Go's messages. Locked by `phantom_collection_endpoints_match_go_after_failed_first_import`. |
| **P1.3** SMTP text-only errors | **Accepted.** Go names the leaf CN or says “certificate signed by unknown authority”; rustls reports `UnknownIssuer` without the peer certificate, and reset text carries a per-connection socket pair that even two Go runs print differently. Status, envelope and stable suffix match; MIME is byte-identical after normalising volatile values. |
| **P1.4** panic stack | **Accepted.** Same `500` and stable `[PANIC RECOVER] …` prefix; Go appends a non-deterministic `runtime.Stack` snapshot (goroutine ids/PCs/build paths), and the release binary is `panic = "abort"` with no Rust backtrace on that path. |
| **P1.5** ZIP64 layout | **Fixed, byte-identical to Go 1.27.** Go's `archive/zip` writer is ported (zip64 extras, sentinel/version rules, 64-bit descriptors, end record + locator); verified against 4 GiB and 65,535-entry archives, normal archives unchanged. |
| **P1.6** S3 wire shape | **Accepted.** Multipart failure-path request counts match Go (at most `MaxConcurrency` failed part uploads); Rust issues fewer GET/HEAD/thumbnail requests with identical status/headers/bytes; concurrent part order is scheduling-dependent on both sides and the complete XML is sorted. |
| **P1.7** record-dir cleanup timing | **Accepted.** Go's deferred cleanup window is sub-millisecond locally (0.03–0.4 ms) and unobservable over HTTP (the row is already deleted); Ferrobase keeps it awaited before `204`, avoiding Go's delete/recreate race. |
| **P1.8** WAL/SHM side files | **Fixed/accepted.** Post-backup `PRAGMA wal_checkpoint(TRUNCATE)` now runs on the live and auxiliary connections after the `VACUUM INTO` snapshots; runtime sidecar presence still follows SQLite journal state (accepted). Backups never include `-wal`/`-shm`. |

## Status after the parallel wave (2026-12-01; rescoped 2026-12-02)

Closed with evidence: W1–W21 and W24–W26. W20's binary signatures are
hand-ported and replay **6,242/6,242** cases with no `infer` content detection;
with 3,148 text cases the combined corpus replays 9,390/9,390 exact, including
the OLE2 mutated-CDF regressions. W24's only residual is intentional `RawExpr`
wrappers and test helpers.

**W22 is closed; W23's behavior is landed and only its storage/validation/SQL
map boundary remains.** What landed:
`ferrobase-record` owns the authoritative `Record` plus the Rust-native
`RecordProxy`/`ProxyRecord`; the public `RecordService` find/save/delete facade
runs over the shared HTTP pipeline; `RecordService::transaction` provides an
atomic `BEGIN IMMEDIATE` scope; `ferrobase_api::plugin_api` re-exports
`Record`/`RecordService`/`RecordAppExt`; record hooks are triggered from that
pipeline for both HTTP and the service and are in `ABI_VERSION = 3`; W23-T1..T6
made the create/update hook/validation payloads and the auth password/tokenKey
merge `Record`-aware (`177bd26`, `f702d9c`, `01e0955`, `c353a41`, `03b2124`,
`2a16bfe`/`2a16bfe`); the
mailer/file/realtime hooks and the automatic-backup `on_backup_create` bridge
are wired; `App::write_other_model` wraps an arbitrary table's SQL write with
the full model-hook phase order (`_logs` is one consumer); the host
`ServerBuilder` lifecycle
(bind → OnServe → freeze → accept → terminate) and the expanded
`RouteContext`/`Response`/`RouteTable` API are implemented, with `OnServe`
priority ordering (`on_serve_with_priority`, stable ties; PocketBase `-99`/`999`
bands); the fixed mail layout renders through `ferrobase-template`; `serve`
applies compiled Rust migrations after bootstrap and before listen;
collection-delete reference pre-scan and truncate-via-cascade are in place
([RFC 0002](rfc/0002-core-server-lifecycle.md),
[RFC 0003](rfc/0003-record-service-and-proxy.md),
[RFC 0004](rfc/0004-extension-surfaces.md)).

Still open — do not overclaim: the W23 **storage/validation/SQL boundary** is
still `Map<String, Value>` and post-hydration read processing
(expand/visibility/fields) still runs on maps. The read path and the
create/update hook/auth-merge pipeline now use `Record` (`row_to_record` →
`Record::from_data`, `to_api_map` at the boundary, `3c92f9b` plus W23-T1..T6),
and the oracle stayed 537/537; this is an **architectural boundary residual,
not a behavioral parity gap**, and **no byte-level purity** is claimed. Also
open: **P4 named-template specialization** (the 3 strict-corpus rows:
`template/call-attr`, `template/call-text`, `template/call-text-context`; a
reachable `{{template}}` returns `ErrOutputContext` meanwhile), the
**documented entity/HTML approximations** (`unescape_html` numeric + XML named
set only; `srcset` comma split; no HTML5 tree construction; `on*` node-rest
entity decoding; regexp heuristic), and **Go error text/columns**
(`EscapeCode` + line + template, not Go's `file:line:col` message). Also open:
a caller-supplied TLS configuration (mTLS, custom certificate sources). P0.3 real vendor
certification, P0.4 72-hour soak and the manual P0.2 upload/rebuild also
remain. Event-hook
`Hook`/`AsyncHook` priority ordering is implemented (priority ascending, stable
registration order); the CLI-command registry is **N/A / not a PocketBase
contract**. The W23 `RecordProxy` derive macro, staged file uploads in `save`,
the five request-level `OnRecord*Request` hooks, the model hooks (records,
collection writes, `_logs` rows, and arbitrary tables via
`App::write_other_model`), HTTPS `OnServe`, the **load-time HTML escape
engine** (including CSS `url(...)`, URL normalization and URL-part tracking),
the declarative host `RouteSpec` and the
**API-level** `RoutePlugin` trait (compile-time routes + priority-ordered
`on_serve`; core `Plugin` stays registration-only, so this is not Go's dynamic
plugin ABI) have landed. `OnServe` callbacks are no longer registration-order
only.

Gates: **1,790 passed / 0 failed** and **537/537 exact** remain the historical
merged-tree gates. **Current merged tree `c5be33f` (2026-12-02), final combined
gate — all gates pass:** `cargo test --workspace` **2,186 passed / 0 failed / 10
ignored**; `cargo test -p ferrobase-template` **154 passed**; strict Go
context corpus **196 = 193 + 3 P4**; curated oracle **537/537 on both runs**
(run1 and run2 identical; 0 failed, 0 xfail, 0 skipped); clippy **exit 0 / 0
warnings**; `fmt --check` **exit 0 / no diff**; site build **40 HTML pages
OK**. One standalone TLS test flake
(`tls_listener_matches_plain_abort_and_keep_alive_rules`, 1 of 7 standalone
executions) is tracked as a test-level flake, not a gate failure. The previous
docs baseline **2,083 / 0 / 10** at `3c92f9b`, **2,075 / 0 / 10** at `034215a`,
the `2a16bfe` docs pass **2,186 / 0 / 10**, and the last pre-P3W count
**2,092 / 0 / 10**
at `1dc43e5`/`3bda5b4`, are historical. Earlier figures stay historical: the
integration branch reported
**2,016 / 0 / 8 ignored**, the request-hooks commit adds **9** tests, the docs5
worktree re-run passed **2,026 / 0 / 8 ignored**, the master run before the
staged-upload commit reported **2,045 / 0 / 9**, the staged-upload commit
`10f64bc` reported **2,047 / 0 / 9**, TLS `OnServe` at `be6fcc9` reported
**2,048 / 0 / 9**, HTML autoescaping at `7ed76f4` reported **2,051 / 0 / 9**,
model hooks for `_logs` at `98b14c4` reported **2,052 / 0 / 9**, the host
`RouteSpec` at `75e102e` reported **2,053 / 0 / 9**, HTML attribute/script
context at `b014b00` reported **2,055 / 0 / 9**, the API-level `RoutePlugin`
at `61430e4` reported **2,056 / 0 / 9**, the CSS-context/URL-scheme commit
`45b7aad` reported **2,057 / 0 / 9**, and the generic other-model write
pipeline at `20370af` reported **2,059 / 0 / 9**. These are evidence, not a new
release certification. Clippy/fmt and the site build are separate gates; see
[`release-readiness.md`](release-readiness.md). The `r5j` release archives are
**stale**: they were built at `20370af` and predate the
`8096261`/`c8fb860`/`caa4437`/`e7b1a06`/`5707442` batch plus
`187dbef`/`3c92f9b`; the `r5k` macOS pair was rebuilt from `3c92f9b` and
verified (10,057,468 bytes / 10,737,476 bytes), while the two Linux targets are
not built because the Docker daemon is unavailable, so P0.2 remains open. The Docker image is locally verified but its clean-CI build is
not (P0.1). GA is still blocked by P0.3/P0.4 — see [`todo.md`](todo.md) and
[`release-readiness.md`](release-readiness.md).

## Suggested order

W1–W22 and W24–W26 are closed. The following work is open (landed pieces noted;
remaining stages are not complete):

1. **W23** — finish the **storage/validation/SQL map boundary** and move
   post-hydration read processing (expand/visibility/fields) off maps. The
   read-path hydration, the create/update hook + auth-merge Record-awareness
   (W23-T1..T6), staged file uploads in `save`, the plugin facade and the
   transaction scope have landed; keep 537/537 and the workspace suite green at
   every stage. This is an internal **architectural boundary residual, not a
   public capability or behavioral gap**.
2. **RFC 0002** — a caller-supplied TLS configuration (mTLS, custom certificate
   sources) remains. The host lifecycle, declarative `RouteSpec`,
   API-level `RoutePlugin` and `OnServe` priority ordering are implemented;
   event-hook `Hook`/`AsyncHook` priority ordering is implemented.
3. **RFC 0004** — **P4 named-template specialization** (3 strict-corpus rows),
   the **documented entity/HTML approximations** and **Go error text/columns**
   remain (RFC 0005 Appendix D), while the CLI-command registry is **N/A / not
   a PocketBase contract**. P0–P3E/P3W are landed.
4. **P0.3** — real ACME/OAuth2/SMTP/S3 vendor certification (GA blocker).
5. **P0.4** — 72-hour soak on a dedicated host (GA blocker).
6. **P0.1** — clean-CI Docker build and image-digest record.
7. **P0.2** — finish the `r5k` rebuild (the macOS pair was rebuilt from
   `3c92f9b` and verified; Linux targets remain blocked by the unavailable
   Docker daemon) and publish all four once a tag exists (manual); the `r5j`
   set at `20370af` is stale.

Reopen a closed W item only if the product scope or the Go target changes.

## Mapping to the contract matrix

Every remaining non-intentional row in
[`compat-matrix.md`](compat-matrix.md) maps to a work item: batch → W6; filter →
W7; SQL/view/import/dry-run/settings-test → W10–W14 (OAuth2/MFA → W8–W9,
closed); rate limit/OTP/
cron → W15–W17; backup → W18; realtime → W19; MIME → W20; ACME → W21;
record/plugin API → W22 (closed) / W23 (behavior landed; storage/validation/SQL
map boundary + post-processing residual);
internal SQL → W24.
Router/lifecycle → RFC 0002; templates/CLI/migrations/data semantics →
RFC 0004. The product boundaries and accepted residuals are listed at the top.
## Hook DX wave 4 — the last 1:1 gaps closed (2026-12-03)

Seven residuals from wave 3 are closed against PocketBase v0.42.3:

1. **`set_file`** now serves through `http.ServeContent` semantics: a directory
   falls back to `index.html`, `Range` answers `206` + `Content-Range` (and
   `multipart/byteranges` for multiple ranges), `If-*` preconditions answer
   `304`/`412`, `HEAD` has no body, and `Content-Type` is sniffed when the
   extension is unknown (`tools/router/event.go:249-282`).
2. **`set_stream`** is one entry over `StreamBody`: an `AsyncRead` goes through
   `ReaderBody` (`tokio_util::io::ReaderStream`, Go's `io.Copy`) and a
   `Stream<Item = Result<Bytes, E>>` passes straight through. `set_file(path)`
   always answers `200` like `e.FileFS`; `set_file_with_status` is documented as
   a Ferrobase extension.
3. **`set_xml(status, root, &value)`** encodes like Go's `encoding/xml`:
   `xml.Header`, `@`-prefixed keys as attributes, `None` omitted (Go's
   `omitempty`), repeated elements for sequences, sorted map keys, Go's
   `EscapeText` and `'g'` float formatting. The explicit `root` is the single
   documented difference: Rust has no type-name reflection for Go's implicit
   root element.
4. **Request identity** is split the way PocketBase splits it:
   `request().remote_ip()` is the connection address (IPv6 rendered expanded,
   `netip.Addr.StringExpanded`) and never a forwarded header;
   `request().real_ip(&settings.trusted_proxy)` (plus `event.real_ip()`) reads
   the configured trusted-proxy headers with `use_leftmost_ip`
   (`tools/router/event.go:94-98`, `core/event_request.go:31-60`).
5. **`find_uploaded_files(field)`** matches the multipart field name
   (`UploadDescriptor::field`), and batch rewrites preserve it
   (`tools/router/event.go:100-120`). A missing field answers an empty list
   where PocketBase returns `http.ErrMissingFile`.
6. **after-error inside the transaction**: record and collection write failures
   fire the after-error slots inside `transaction_scoped`, before the rollback
   decision, so the handler sees the transaction-bound app and the uncommitted
   row; its error never masks the original failure (`core/db.go:337-372`).
7. **`skip_default` is gone**: `event.next()` is the only switch and
   `HookOutcome::skip_default` is a derived value. `skip_send` stays
   (PocketBase has `SkipSend`).

Also closed in this wave: the last eleven `#[allow(clippy::too_many_arguments)]`
sites (including `ferrobase-template`'s renderer) were replaced by parameter
objects — `grep -rn "too_many_arguments" crates/` is empty — and the hook test
suites share one bootstrap module instead of twenty copies.

## Hook parity — 88/88 closed (2026-12-02)

PocketBase v0.42.3 exposes **88** runtime hooks. All 88 are now wired: 87
`AppHooks` slots plus `OnServe` on `ServerBuilder`. The 45 hooks that were
missing (collection validate/execute/after-success/after-error and collection
request families; record validate/execute/enrich/query; the five record mailer
flows; the twelve auth hooks; settings list/update; batch request) were added
with the same tag/priority/error semantics as the existing ones. The
`ferrobase-plugin-api::HookKind` enum grew **additively** from 36 to 89 kinds
(88 `AppHooks` slots plus the host-only `Serve`); `ABI_VERSION` stays 3 and
`AppHooks::is_bound`/`bound_kinds` report the taken slots.

Evidence (shared working tree, 2026-12-02):

- `cargo test --workspace`: **2,267 passed / 0 failed / 10 ignored** (+81 tests
  over the 2,186 baseline, all hook suites included).
- `cargo clippy --workspace --all-targets -- -D warnings`: clean.
- `cargo fmt --all -- --check`: clean.
- `npm run compat:oracle`: **537/537 exact** (0 xfail, 0 skipped).

New suites: `tests/collection_lifecycle_hooks` (in `app.rs`),
`collection_request_hooks`, `auth_hooks`, `auth_email_hooks`,
`mailer_record_hooks`, `settings_hooks`, `batch_hooks`, `record_query_hooks`,
`record_enrich_hooks`, plus the extended `record_hooks`.

Accepted residuals (updated 2026-12-02; `.scratch/hook-parity/SPEC.md` §3.3 and
`.scratch/hook-dx/SPEC.md` remain the detailed sources):

1. **Hook-error HTTP envelope — aligned.** PocketBase's `firstApiError`/`ToApiError`
   render plain handler errors as `400`; Ferrobase now does the same: record
   before/validate/execute aborts use `Failed to create/update/delete record.`,
   collection write aborts use `Failed to … collection. Raw error: \n…`,
   request/auth/batch/settings/file/realtime aborts use the generic
   `Something went wrong while processing your request.`, enrich stays `500`
   and single-record query hooks stay `404`.
2. **Collection write order — aligned on the HTTP path.** PocketBase runs
   `OnModelCreate` → `OnCollectionCreate` → validation → execute
   (`core/db.go:252-310`). The `POST/PATCH /api/collections` handlers now call
   `App::prepare_collection_save` (before hooks) → the existing schema/rule
   validation → `App::finish_collection_save` (validate → execute → SQL), and a
   validation failure fires the after-error slots once before returning the
   unchanged `Failed to create/update collection.` envelope. The public
   `App::save_collection` (and `save_collection_with_validation`) now runs the
   same `create → validate → execute` order, so a Go hook that calls
   `app.Save(collection)` directly sees the HTTP order too.
3. **`BatchItem.uploads` — aligned.** `Vec<UploadDescriptor>` keeps
   `name`/`size`/`mime`/`temp_path` and now exposes `set_bytes()`: a hook writes
   replacement bytes to a temp file, points the descriptor at it (updating
   `size`), and `apply_batch_items` matches the descriptor by name and persists
   the new content. Delete/reorder still drops/reorders, as in Go.
4. **Query hooks — aligned, with a documented superset.** The list/record query
   events carry the built `ferrobase_dbx::SelectQuery` and expose PocketBase's
   builder names (`and_where`, `or_where`, `set_sort`, `set_page`,
   `set_per_page`, `set_skip_total`, each returning `&mut Self`); `query_mut()`
   hands out `Option<&mut SelectQuery>` directly, and `resolver()` returns
   `ResolveResult { identifier, params, joins }` with `field()` registration.
   Paging follows `search.Provider` exactly: providers seed the event with the
   raw request values, `Exec`-time normalization applies `page<=0→1`,
   `per_page<=0→30`, `>1000→1000`, `LIMIT=perPage`, `OFFSET=perPage*(page-1)`
   and `totalPages=ceil(total/perPage)`, `skipTotal` keeps `-1/-1`. Exposing the
   raw SQL builder is a Ferrobase extension (PocketBase hides its
   `*dbx.SelectQuery`); the rule clause stays baked into the handle for
   view/update/delete, and the pipeline re-checks it as defense in depth.
5. **`e.Written()` — aligned.** Request/auth/import events expose a response
   slot plus the full `router.Event` helper set: `set_json` (now returning
   `Result`), `set_text`, `set_html`, `set_xml`, `set_blob`, `set_stream`,
   `set_file`, `set_no_content` and `set_redirect`. The API downcasts the slot
   and short-circuits the default handler; a slot value wins over a later chain
   error, like Go's already-written response. The slot stays type-erased
   (`HookResponse`) because core does not depend on axum.
6. **`e.App = txApp` — aligned.** `App` now carries an optional transaction
   scope: `App::scoped(scope)` shallow-clones the app (same hooks/settings/
   collections/store/storage/mailer/realtime) with a transaction-bound database
   view, and `App::transaction_scoped` runs a closure inside such a view.
   Record create/update execute hooks, collection save/delete and batch run in
   the scoped app, so `event.app()` inside those hooks reads and writes the
   same transaction. `App::transaction` keeps its contract. The after-error
   slots of a rolled-back record/collection write fire inside that transaction,
   before the rollback decision (record slot first, then model), so they see the
   uncommitted state; a hook error there never masks the original failure.
   PocketBase's `forms.RecordUpsert` also wraps create/update in
   `RunInTransaction` (`forms/record_upsert.go:232`), so a post-`next()` error
   rolls the write back there too; its after-success fires after commit with
   `txInfo.parent`.
7. **`e.Next()` — aligned.** Handlers now form a real chain: registered
   handlers run first and the default logic is the terminal element
   (`AsyncHook::trigger_chain*`, mirroring `tools/hook/hook.go:153-174`), and
   every request/model/query/mailer/file/realtime event exposes
   `event.next().await`. Calling it runs the default and the rest of the chain;
   not calling it skips the default (`200` empty body, no write/send), which is
   Go's behaviour for a handler that returns without writing. `next()` executes
   once. Mutations made before `next()` reach the default; mutations after it do
   not, matching Go's order. Model/collection stages whose default body borrows
   the caller snapshot the event at `next()` and execute the snapshot afterwards
   (same observable order). A written response no longer suppresses the
   default body: like Go's `net/http`, the first `WriteHeader` wins and later
   `Write` calls append the bytes, so `set_json(200)` followed by `next()`
   returns the hook JSON plus the default body. A streaming first response
   (`set_stream`/`set_file`) keeps the stream and drops the appended bytes.
8. **Model/DB error payloads — aligned.** Error events expose `error` (the
   pipeline message, e.g. `Failed to create record.`) **and** `raw` (the driver
   text, e.g. `UNIQUE constraint failed: …`), and the request log keeps the raw
   text in `details`. Hook aborts without a driver error keep `raw = None` and
   encode the hook text in the envelope, so the two never mix.
9. **Collection list `Result`**: page/per_page/total_items/total_pages
   (i64; `-1` when `skipTotal`).
10. **WithPassword identity mutation — aligned.** The identity is resolved once
    before the hook and never re-resolved afterwards, so a hook that rewrites
    `identity` cannot switch accounts (`apis/record_auth_with_password.go:37-93`).
11. **Enrich is not fired for auth/OAuth2 responses** — PocketBase does not fire
    `OnRecordEnrich` there either (only `apis.EnrichRecord(s)` in record CRUD).
12. **JS runtime hooks** (`pb_hooks/*.js`, goja) are a product boundary, not a
    missing capability: see `docs/adr/0007-runtime-hook-scripting.md`.

## Developer-experience round (DX, 2026-12-03)

### Landed
- **Declarative hooks**: `ferrobase-hook-derive` attributes
  (`#[on_record_create]`, `#[on_record_update]`, `#[on_record_delete]`,
  `#[on_records_list_query]`, `#[on_record_view_query]`, `#[on_mailer_send]`)
  expand to `inventory` registrations installed by
  `ferrobase_api::decl::install_all`; the runtime stays the normal `AsyncHook`
  chain. `EventExt` adds `request_result()`/`json_reply()`.
- **`e.Written()` readable**: `ResponseSlot::written()` / `response()` and
  `HookResponseRead::{status,headers,body_bytes,view}` (import the trait from
  `ferrobase_api::hook_response`; `status()` is `Option` because the slot is
  `Any`).
- **PB-style registration**: `Handler{id,priority,func}` + `bind_handler`,
  `tagged(tag).bind()`, `trigger_oneoff`.
- **`record_service` facade**: `find_first_by_filter`, `find_many`, `count`,
  `trusted_save`, `trusted_delete` (superuser channel, PB `app.Save`/`Delete`),
  plus `From<ValidationError>/<serde_json::Error>/<RecordError>/<ApiError>`.
- **testkit**: `Fixture` builder (collection/auth_collection/user/superuser/run),
  `SseClient`, `Multipart` (byte-identical to Go's `mime/multipart.Writer`),
  `superuser_token`/`login_token`.
- **Stack budget**: record-stage futures are boxed at every boundary
  (`records.rs`) so a nested transaction with sequential saves fits the 2 MiB
  test-thread stack (save future 40,096 -> 7,600 B).

### Known residuals (unchanged semantics, documented)
1. **Closed 2026-12-03 (F1).** `on_model_validate`'s `event.model` is now
   synced with the final record after the validate default body
   (`record_hooks::sync_model_event_record` in the four write paths), so a
   handler with priority > -99 that calls `next()` sees an `OnRecordValidate`
   repair, like PocketBase's `syncModelEventWithRecordEvent`
   (`core/record_model.go:60-73`). Before `next()` the event still carries the
   submitted snapshot, and a handler that does not call `next()` never runs the
   default body. Evidence: `model_hooks` 35 + `record_hooks` 58.
2. **Closed 2026-12-03 (F2).** Realtime effects (broadcast, client detach and
   the cascade effect vector) are deferred to the outermost commit when the
   write runs inside an app-owned transaction: `Committed` dispatches them once
   in registration order, `RolledBack` drops them. Single-level writes and the
   batch endpoint (which owns its effect queue) are unchanged, so effects are
   never queued twice. Evidence: six `records::realtime_tests` cases (nested
   commit/rollback, two-level nesting, create+update order, single-level,
   delete detach).
3. A deferred rollback fires the after-error slots with a fixed rollback marker
   instead of the real `txErr` (the scoped error type is generic and cannot be
   stringified losslessly).
4. **Closed 2026-12-03 (F3 + F4).** A generic `OnMailerSend` handler that
   rewrites `To` is reflected in an OTP row's `sentTo`: PocketBase's mailer
   client wraps every send in `OnMailerSend` (`core/base.go:684-700`) and reads
   `e.Message.To[0]` after `Send` returns (`mails/record.go:85-118`), so
   take-over and `skip_send` still write `sentTo` while the transport does not
   run. `App::send_mail_returning` returns that final message; the verified
   upgrade still requires `sentTo == record.email`
   (`apis/record_auth_with_otp.go:73-76`), so an external redirect moves
   `sentTo` without verifying.
5. Declarative attributes currently cover six slots (with or without a
   `collection`, and the priority is honoured through `bind_handler`); the
   remaining `AppHooks` slots use the raw `bind`/`bind_tagged` API.
7. **Streaming first response cannot be appended to.** When a handler writes a
   streaming response (`set_file`/`set_stream`/a hand-written stream) and then
   calls `next()`, the default body is dropped: a stream cannot be concatenated.
   Go's `net/http` would append at the byte level. Status and headers still come
   from the written response; every non-streaming write follows the append
   order, and `1xx/204/304` drop bodies like `bodyAllowedForStatus`.
8. **Record-auth side effects still run after a written response.** The
   record-auth terminal returns the written response instead of the token JSON
   (`apis/record_helpers.go:72`), but the non-response work the default performs
   (MFA check, enrich, login alert) still runs, whereas Go returns `nil` early.
   The response bytes match PB.
9. **`on_filesystem_create` is a Ferrobase extension**, not a PocketBase
   v0.42.3 slot: the hook and `FilesystemKind`/`FilesystemCreateEvent` come from
   the pocketone fork's `createFilesystem`. It fires at the settings publication
   points (`bootstrap`/`reload_settings`/`save_settings`) because `App::storage`
   is synchronous.
10. **OAuth2 provider names are validated at the API save/import boundary**
    (`validation_missing_provider`, PB `core/collection_model_auth_options.go`).
    Core `App::save_collection` (plugins and in-process migrations) has no
    validation stage, so a direct core write can still store an unregistered
    name; the run-time behaviour is unchanged (`auth-methods` skips it,
    `auth-with-oauth2` answers `validation_invalid_provider`).
6. Seven corpus rows are `product-boundary` (MCP x2, in-process restart, ACME,
   ghupdate/update, pprof): PocketBase plugin/ops features, not core hooks. Its
   serving layer (process supervisor, TLS terminator, tracing/metrics) replaces
   them; see `docs/parity-corpus.md`.
