# Progress log

Short, evidence-based entries. The chat brief mirrors the latest entry.

## 2026-12-02 — Hook DX wave 3 (uncommitted working tree, base `05d5112`)

Third ergonomics pass (`.scratch/hook-dx3/SPEC.md`, tickets 01–17): the eleven
remaining approximations were taken to PocketBase's shape instead of documented
as differences.

- **Chain + `e.Next()`**: `AsyncHook::trigger_chain*` appends the default logic as
  the chain's terminal element (`tools/hook/hook.go:153-174`); every
  request/model/query/mailer/file/realtime event exposes `event.next().await`,
  which runs the default and the remainder exactly once. Not calling it skips
  the default (`200` empty, no write/send). Pre-`next()` mutations reach the
  default; post-`next()` mutations do not. Model/collection stages that borrow
  the caller snapshot the event at `next()` and execute the snapshot.
- **Typed hook errors**: `Error::Api { status, message, data }` renders
  `e.ForbiddenError`-style responses (`403`/`404` + `data`) at every hook site;
  other errors keep the stage envelope. Error events now carry `raw` (driver
  text) next to the pipeline message.
- **Response helpers**: `set_json` (returning `Result`), `set_text`, `set_html`,
  `set_xml`, `set_blob`, `set_stream`, `set_file`, `set_no_content`,
  `set_redirect` cover `router.Event`.
- **Request context**: `RequestContext` (method/path/query/headers/cookies/
  remote IP/body/`json<T>()`/uploads/KV) is attached to the 21 request-domain
  events and exposed through `event.request()`.
- **txApp**: `App` carries an optional transaction scope (`App::scoped`,
  `App::transaction_scoped`); record create/update execute hooks, collection
  save/delete and batch run with a transaction-bound `event.app()`.
- **Paging**: `search.Provider` semantics — raw values visible to handlers,
  `Exec`-time normalization (`1`/`30`/`1000`), `LIMIT`/`OFFSET` derivation,
  `totalPages=ceil(total/perPage)`, `skipTotal` sentinels.
- **Resolver**: `resolve("author.name")` returns
  `ResolveResult { identifier, params, joins }`; `field()` registers custom
  columns; `query_mut()` is a plain `&mut SelectQuery` and `and_where`/`or_where`
  return `&mut Self` (PocketBase's builder names).
- **Uploads / import / order**: `UploadDescriptor::set_bytes` replaces staged
  bytes; the collection import event gained the response slot; the public
  `App::save_collection` runs `create → validate → execute`.
- **WithPassword**: the identity is never re-resolved after the hook
  (`apis/record_auth_with_password.go:37-93`).
- Evidence: `cargo test --workspace` **2,493 passed / 0 failed / 10 ignored**;
  `cargo clippy --workspace --all-targets -- -D warnings` clean; `cargo fmt --all
  -- --check` clean; oracle **537/537**; site build 40 pages.

## 2026-12-02 — Hook DX wave 2 (uncommitted working tree, base `05d5112`)

Second ergonomics pass (`.scratch/hook-dx2/SPEC.md`, tickets 01–08):

- `event.app()` upgrades `AppHandle` in one call on every event (36 structs,
  auth via the macro).
- `set_json`/`set_text` (api extension trait) build override responses the way
  `e.JSON`/`e.String` do.
- `skip_default` on record/collection/list/settings/batch and the 12 auth hooks:
  response slot wins, otherwise the endpoint answers `200` with an empty body and
  skips the default work (Go's "returned without `e.Next()`" behaviour).
- The record query hooks now carry the built `SelectQuery` and the endpoint
  resolver (`query_mut()`/`resolver_mut()`); mutating the handle changes the
  page, the `totalItems` and the row view/update/delete select. `SelectQuery`
  grew joins/distinct/count and `ListQuery` became a thin wrapper.
- Evidence: `cargo test --workspace` **2,3xx passed / 0 failed / 10 ignored**
  (final numbers in the gate run below); oracle **537/537** after each query-path
  change; `site:build` 40 pages.

## 2026-12-02 — Hook DX parity (uncommitted working tree, base `05d5112`)

PocketBase's 88 runtime hooks were already wired; this wave aligned the *writing*
experience (`.scratch/hook-dx/SPEC.md`, tickets 01–18):

- **Aligned**: `HandlerId` + `unbind`/`clear` + `PRIORITY_*` (PB `Handler.Id` +
  `Hook.Unbind`); every event carries `Option<AppHandle>` = PB `e.App`
  (`App::install_self_handle`/`clear_self_handle`, installed by the router and
  `ServerBuilder`); PB's `400` hook-error envelopes with the original messages;
  12 typed auth events (the union `AuthRequestEvent` is gone); batch uploads as
  `Vec<UploadDescriptor>` (delete/reorder); `request-verification` read-back of
  `event.record`; raw hook errors in the record/model error payloads;
  file/realtime envelopes moved from `500` to PB's `400`.
- **Collection write order**: the HTTP create/update handlers now run the
  before hooks → validation → execute → SQL (PocketBase's order), firing the
  after-error slots once when validation fails; the public `App::save_collection`
  keeps its historical order (documented residual).
- **Approximated**: `skip_send` for `e.Next()`; `set_response`/`ResponseSlot` for
  `e.Written()`; `App::transaction` for `e.App = txApp`; query hooks gained a
  `sort` override instead of exposing `dbx.SelectQuery`.
- **Alternative recorded**: [ADR 0007](adr/0007-runtime-hook-scripting.md) — the
  JS-runtime boundary (wasmtime/embedded-script options evaluated, compile-time
  stays the supported path).
- Evidence: `cargo test --workspace` **2,329 passed / 0 failed / 10 ignored**
  (+63 over 2,266); `clippy --workspace --all-targets -D warnings` clean;
  `fmt --all -- --check` clean; oracle **537/537**; `site:build` 40 pages OK.
- Residuals (collection write order, raw `SelectQuery`/`Resolver()`, the three
  approximations' limits, DB/validation text) are listed in
  [REMAINING_ALIGNMENT.md](REMAINING_ALIGNMENT.md).

## 2026-12-02 — Final combined gate on merged tree `c5be33f`

- **Final combined gate (merged tree `c5be33f`, 2026-12-02) — all gates pass:**
  - `cargo test --workspace`: **2,186 passed / 0 failed / 10 ignored**.
  - Curated differential oracle, **run1 and run2 identical**: **537/537 passed,
    0 failed, 0 xfail, 0 skipped**.
  - `cargo clippy --workspace --all-targets -- -D warnings`: **exit 0, 0
    warnings**.
  - `cargo fmt --all -- --check`: **exit 0, no diff**.
  - `cargo test -p ferrobase-template`: **154 passed / 0 failed**.
  - `CONTEXT_VECTORS_STRICT=1 cargo test -p ferrobase-template --test
    context_vectors`: **196 cases, 193 pass, 3 P4 expected gaps, 0 fail**.
  - `npm run site:build`: **40 HTML pages OK**.
- **Residual flake (test-level, honest caveat):** the standalone test
  `tls_listener_matches_plain_abort_and_keep_alive_rules`
  (`crates/ferrobase-api/tests/realtime_transport.rs:746`, the 12 MiB JSON step)
  **hung in 1 of 7 standalone executions** — a future was never woken. The
  `cargo test --workspace` runs passed, and after killing the hung process the
  standalone test passed **3/3**. This is a **test-level flake, not a gate
  failure**, and no product behavior is implicated.
- **Docs updated in this pass (truth sync to `c5be33f`):** `PARITY_STATUS`,
  `release-readiness`, `todo`, this log, `rfc/0003-record-service-and-proxy`
  and `rfc/0004-extension-surfaces` now state the final verified figures
  instead of "final combined gate pending" / "reported by the P3W run".
  Historical notes stay labeled with their commits.

## 2026-12-02 — PARSER-P3W + W23-T1..T6 docs truth pass at `2a16bfe`

- **Verification (then-current tree `2a16bfe`, historical):**
  `cargo test --workspace` **2,186 passed / 0 failed / 10 ignored**;
  `cargo test -p ferrobase-template` **154 passed / 0 failed / 0 ignored**
  (84 lib + 66 integration + 2 context vectors + 2 doctests);
  `CONTEXT_VECTORS_STRICT=1 cargo test -p ferrobase-template --test
  context_vectors` **196 cases, 193 pass, 3 expected P4 gaps, 0 fail**. Curated
  oracle **537/537 reported by the P3W run** (0 failed, 0 xfail, 0 skipped).
  The final combined gate was still pending at the time of that pass; it has
  since run on the merged tree `c5be33f` — see the entry above. Do not
  invent a newer workspace count: 2,092 at
  `1dc43e5`/`3bda5b4` was the last pre-P3W count and is now historical.
- **Landed — PARSER-P3E/P3W (`f28dd4e`, `6ae43ca`, `2a2aa91`, `7e1ff02`,
  `72ccc39`; B1–B4 `6905e1b`/`dddaccb`/`0d9697a`/`b3cff34`; P0 corpus
  `e048057`):** `TemplateKind::Html` is now Go's **load-time whole-tree
  rewrite**, not a runtime tracker. `context.rs`/`transition.rs`/`escapers.rs`/
  `escape.rs` rewrite literal text (comment deletion, `<` escaping, JS/CSS
  comment handling, JS-literal `<!--`/`<script`/`</script` defanging) and
  attach Go's ordered escaper chain to every action; `registry.rs` stores the
  plan or a deferred `TemplateError::Escape`; `render.rs` executes the escaped
  tree and the old `HtmlState`/`JsState`/`CssState`/`html_action_text` tracker
  is deleted (2,704 → 659 lines). `TemplateKind::Text` is untouched.
- **H1 → H2 decision (recorded in RFC 0005 §3.6):** **H2 implemented** —
  `Value::Html` follows Go's content types (trusted in text/RCDATA, not tag-stripped;
  tag-stripped in attributes, URL-filtered/JSON-escaped in URL/JS), closing
  **G19**. **H1 rejected** because unconditional pass-through keeps G19 open.
  The public `Value` enum was not widened; other content types stay internal.
- **P3W residual:** **P4 named-template specialization only**, owning the 3
  strict-corpus rows `template/call-attr`, `template/call-text`,
  `template/call-text-context`; meanwhile a reachable `{{template}}` returns
  `ErrOutputContext` with a "requires P4" message. Also documented as accepted
  limits: entity/HTML approximations (`unescape_html` numeric + XML named set
  only; `srcset` comma split; no HTML5 tree construction; `on*` node-rest
  entity decoding; regexp heuristic) and Go error text/columns.
- **Landed — W23-T1..T6** (`177bd26` internal create hooks hydrate one Record,
  `f702d9c` internal update hooks, `01e0955` one `merge_auth_record` helper,
  `c353a41` HTTP create auth through it, `03b2124` HTTP update auth through it,
  `2a16bfe`/`2a16bfe` bcrypt hash before hook payloads): the create/update
  hook/validation payloads and the auth password/tokenKey merge are
  Record-aware, and before/validate record+model hooks see the bcrypt hash and
  final tokenKey like PB's `forms.RecordUpsert`. The **storage/validation/SQL
  boundary is still `Map<String, Value>`** and post-hydration read processing
  (expand/visibility/fields) still runs on maps: an **architectural boundary
  residual, not a behavioral parity gap**; no byte-level `Record` purity is
  claimed. T1–T6 are closed.
- **Docs updated in this pass:** `rfc/0005-template-context-parser.md` (H2
  decision, phase status, Appendix D), `PARITY_STATUS`, `REMAINING_ALIGNMENT`,
  `DOCS_PARITY`, `todo`, `release-readiness`, this log and `README`. The website
  content pages were **not** re-edited in this pass; `npm run site:build` was
  not re-run.
- **Unchanged (do not overstate):** W23 storage/validation/SQL map boundary +
  post-hydration map processing; caller-supplied TLS configuration; **P0.4
  72-hour soak NOT run**; P0.3 real vendor certification not done; P0.2 `r5k`
  is 2/4 (Linux targets blocked by the unavailable Docker daemon) and `r5j` is
  stale; P0.1 clean-CI Docker build not run.

## 2026-12-02 — Template URL parts, CSS `url()` and attribute `+` at `3bda5b4`

- **Verification (then-current tree `1dc43e5`/`3bda5b4`, historical):**
  `cargo test -p ferrobase-template` **82
  passed / 0 failed / 0 ignored** (25 lib + 55 integration + 2 doctests);
  `cargo test --workspace` **2,092 passed / 0 failed / 10 ignored** (96 suites,
  +9 template tests); `cargo clippy --workspace --all-targets -- -D warnings`
  exit 0; `cargo fmt --all -- --check` exit 0. Differential oracle: a temporary
  700-vector Go-vs-Rust harness (20 templates × 35 values covering URL
  attributes, CSS `url()` quoting forms, style attributes, generic attrs,
  `srcset` and event handlers) had **681/700 exact** matches; the 19 diffs are
  text-context `+` (3, intentional) and the pre-existing JS string-escaper
  spelling in `onclick="x('{{.V}}')"` (16; Go's `jsStrEscaper` writes
  `\u0027`/`\u0022`/`\/`, this crate's `escape_js` writes `\'`/`\"`/`/`).
- **Landed (`3bda5b4`):**
  - URL-part tracking for URL attributes and CSS `url(...)`, following Go's
    `tURL`: `urlFilter`+`urlNormalizer` at the start of the URL, only
    `urlNormalizer` in the scheme/authority/path part, and `urlEscaper` after
    `?`/`#` (so `&`, `=`, `%XX`, spaces and non-ASCII are all percent-encoded;
    `javascript:` becomes `javascript%3a…`, not `#ZgotmplZ`, in a query or
    fragment). Evidence is taken only from literal text since the last action
    and committed at the action boundary, so action output cannot change a
    later action's part.
  - CSS `url(...)` (`url("…")`, `url('…')`, `url(…)`) is URL-filtered then
    normalized instead of HTML-escaped; query/fragment values use
    `urlEscaper`; a `<style>` body emits the URL output unescaped while a
    `style` attribute still appends the attribute escaper; a leading space
    after `url(` is skipped and an unquoted URL ends at CSS whitespace or `)`.
    CSS strings also follow Go's URL-part-dependent escaper selection.
  - `escape_html_attr` (`attrEscaper`'s `htmlReplacementTable`) for quoted
    attribute values: `+` → `&#43;`, NUL → U+FFFD, plus `& < > " '`. Unquoted
    values already used the no-space table. Text-context escaping deliberately
    keeps `+` raw.
- **Tests added (9):** `html_kind_url_attribute_query_and_fragment_parts_use_url_escaper`,
  `html_kind_url_attribute_path_part_normalizes_without_url_filter`,
  `html_kind_url_attribute_start_part_filters_then_normalizes`,
  `html_kind_url_part_ignores_action_output`,
  `html_kind_css_url_matches_go_normalization`,
  `html_kind_css_url_in_style_attribute_gets_attribute_escaper`,
  `html_kind_css_url_parts_select_escaper`,
  `html_kind_css_url_parts_persist_like_go_analyzer`,
  `html_kind_quoted_attributes_escape_plus_like_go`; plus
  `escape_html_attr` unit assertions.
- **Remaining limits (accurate):** no full CSS parser and Go's CSS comment
  removal is not reproduced; URL-part tracking is character-based, so CSS `\`
  escapes and HTML character references in literal text are not decoded before
  choosing the part, and an ambiguous cross-branch part renders instead of
  returning Go's `ErrAmbigContext`; a committed part persists across URLs in a
  `<style>` body exactly like Go's analyzer artifact; quoted event-handler
  strings keep this crate's JS escaper spelling (layered attribute escaping can
  emit `\&#39;` where Go emits `\u0027`); text-context `+` stays unescaped by
  design.
- **Docs updated in this pass:** `PARITY_STATUS`, `REMAINING_ALIGNMENT`,
  `DOCS_PARITY`, `todo`, `release-readiness` and this log. The website
  `rust-templates` page was not re-edited; `npm run site:build` was not re-run.
- **Unchanged:** W23 create/update write pipelines and post-hydration map
  processing, caller-supplied TLS configuration, P0.3/P0.4 and the P0.2
  upload/rebuild still stand.

## 2026-12-02 — Documentation truth pass at `master` `3c92f9b`

- **Verification (then-current tree `3c92f9b`, historical):** `cargo test --workspace` **2,083 passed / 0
  failed / 10 ignored**; `SKIP_BUILD=1
  PB_ROOT=../pocketbase npm run
  compat:oracle` **537/537 passed, 0 failed, 0 xfail** (run on the W23 branch;
  same source; the first combined oracle run was 536/537 on the known
  `import.unknown_field_type` wording flake — "unable to unmarshal" vs "cannot
  unmarshal" — and the immediate rerun was 537/537, so the gate PASSES); clippy
  (`--all-targets -- -D warnings`, exit 0) and `cargo fmt --all -- --check`
  (exit 0) clean on the combined run; `npm run site:build` 40 HTML pages, PASS
  (re-run after the docs edits).
- **Landed since the previous docs pass (`97040ee`):**
  - `187dbef` — template URL normalization and CSS string/value escaping. URL
    attributes run `urlFilter` then Go's `urlNormalizer` (spaces/quotes/
    non-ASCII percent-encoded as lowercase hex, existing `%XX` preserved, `&`
    preserved and then HTML-escaped; unquoted values are escaped once, no
    double escaping). Quoted CSS strings use Go's `cssEscaper` (`\22`, `\27`,
    `\3c`, ...); bare CSS values use Go's `cssValueFilter` (`red;}` and
    `expression(...)`/`-moz-binding` become `ZgotmplZ`; safe values pass
    decoded). 73 template tests (25 lib + 46 integration + 2 doctests; +2
    integration tests). Remaining limits: CSS `url(...)` is filter+HTML-escaped
    but not URL-normalized, there is no URL-part tracking after `?`/`#`, `+`
    is not emitted as `&#43;`, and there is no full CSS parser/comments
    removal.
  - `3c92f9b` — W23 HTTP read-path hydration: `Record::to_api_map()` and
    `row_to_record` hydrating via `Record::from_data`; list/view/update/
    delete/expand convert maps only at the HTTP boundary; `query_one_by_id`
    and `RecordService` are unchanged (still maps, including the auth
    password/tokenKey merge on the write side). The oracle stayed **537/537**
    (wire risk **LOW**).
- **W23 status (exact):** read-path residual **CLOSED**. W23 is still partial
  **only** for the create/update **write** pipelines (still assemble/merge
  `Map<String, Value>`, including the auth password/tokenKey merge) and
  post-hydration read processing (expand/visibility/fields still operate on
  maps). Do not claim W23 fully closed or byte-level purity.
- **Soak (P0.4, do not overstate):** the 300 s trend-gate run and bounded
  backup probes remain pre-flight evidence; the **72-hour soak has NOT run**.
  [audit/soak.md](audit/soak.md) is final and was not edited in this pass.
- **Archives (P0.2):** the `r5k` macOS pair was rebuilt from `3c92f9b` and
  passes clean-dir smoke (`aarch64-apple-darwin` 10,057,468 bytes
  `53eeb8f16beb…`, `x86_64-apple-darwin` 10,737,476 bytes
  `2b7430e1920e…`; `/api/health` and `/_/` `200`). The two Linux targets remain
  **not built** because the Docker daemon is unavailable, so `r5k` is **2/4**;
  `r5j` stays **stale** (built at `20370af`). No upload/tag ran.
- **Docs corrected in this pass:** `PARITY_STATUS`, `REMAINING_ALIGNMENT`,
  `DOCS_PARITY`, `todo`, `release-readiness`, RFC 0003/0004, `README` and the
  website `rust-templates`, `rust-record-operations`, `rust-record-proxy`,
  `rust-overview` and `rust-sending-emails` pages. The stale `2,075` count was
  replaced with `2,083`, the template count `71` with `73`, the "W23 HTTP read
  path still builds `Map`" residual with the narrower write-path/
  post-processing residual, and the old "minimal `escape_css`"/"conservative
  URL normalization" limits with the four documented CSS/URL limits.
- **Remaining (accurate list):** the W23 create/update write pipelines plus
  post-hydration read processing (internal; no byte-level purity claim); full
  Go `html/template` contextual analysis (no full JS parser; regexp heuristic;
  comments neutralized; `on*` character references not decoded; `Value::Html`
  trusted; `srcset` comma split) and the four CSS/URL limits above;
  caller-supplied TLS configuration; external not-run: 72 h soak (P0.4), real
  vendor certification (P0.3), P0.2 upload/final `r5k` rebuild, P0.1 clean CI.

## 2026-12-02 — Documentation truth pass at `master` `034215a`

- **Verification (then-current tree `034215a`, superseded by the entry above):**
  `cargo test --workspace` **2,075 passed / 0
  failed / 10 ignored**, 96 suites; `SKIP_BUILD=1
  PB_ROOT=../pocketbase npm run
  compat:oracle` **537/537 passed, 0 failed, 0 xfail, 0 skipped**; clippy
  (`--all-targets -- -D warnings`) and `cargo fmt --all -- --check` clean;
  `npm run site:build` 40 HTML pages, PASS (re-run after the docs edits).
- **Landed since the docs' `20370af` freeze:**
  - `8096261` — `ferrobase_api::plugin_api` re-exports `Record`,
    `RecordService` and `RecordAppExt`; the frozen `ferrobase-plugin-api` crate
    cannot depend on core/api without a cycle, so `ferrobase_api` is the stable
    facade. No new plugin ABI version is claimed (hook kinds stay ABI v3).
  - `c8fb860` — a CSS `url(...)` value uses the URL filter.
  - `caa4437` — public `RecordService::transaction`: `BEGIN IMMEDIATE` +
    task-local scope; multiple saves commit/roll back atomically; test
    `transaction_rolls_back_all_record_writes_on_error`. The transaction handle
    is closed, and a separate batch handle is not needed (one transaction is
    the unit).
  - `e7b1a06` — `OnServe` priority ordering: `on_serve_with_priority`,
    `RoutePlugin::on_serve_priority`, stable ties, matching PocketBase
    `hook.Priority` (`-99`/`999`).
  - `5707442` — JS/HTML contextual hardening: value-position JSON encoding,
    quoted strings, template literals, line/block comments, regexp heuristic,
    no-space escaping for unquoted attributes, per-candidate `srcset`. Nine new
    rendering tests; the template package had 71 tests at that point (73 after
    `187dbef`).
- **Soak (P0.4, do not overstate):** the 300 s trend-gate run **PASSED**
  (`/tmp/fb-soak-p04e`) and the 20-backup and 4-reader probes are bounded, but
  the **72-hour soak has NOT run — P0.4 is incomplete**. Evidence stays in
  [audit/soak.md](audit/soak.md), which is final and was not edited here.
- **Archives (P0.2, then-current build):** `r5j` verified 4/4 at `20370af` but
  is **stale**; it predates `8096261`/`c8fb860`/`caa4437`/`e7b1a06`/`5707442`.
  The `r5k` rebuild at `034215a` was **2/4**: both macOS targets were built and
  verified in `/tmp/fb-release-r5k` (`aarch64-apple-darwin`
  `7de068597e83…`, `x86_64-apple-darwin` `4824f775a13c…`) and passed clean-dir
  smoke (`/api/health` and `/_/` `200`); the two Linux targets were **not
  built** because the Docker daemon is unavailable. That pair is superseded by
  the `3c92f9b` rebuild in the entry above. No upload/tag ran, and the partial
  set is not publishable.
- **Docs corrected in this pass:** `PARITY_STATUS`, `REMAINING_ALIGNMENT`,
  `DOCS_PARITY`, `todo`, `release-readiness`, `release-archives`, RFC 0002/0003/
  0004, `README` and the website `rust-record-operations`,
  `rust-record-proxy`, `rust-event-hooks`, `rust-overview`, `rust-routing`,
  `rust-templates`, `rust-sending-emails` and `use-as-framework` pages. The
  pages now separate **closed**, **accepted residual** and **external not-run**
  items instead of carrying the old transaction/batch and "no CSS URL context"
  claims.
- **Remaining (list at `034215a`, superseded by the entry above):** the W23
  HTTP read path was still not fully migrated to `Record` (internal residual;
  no byte-level purity claimed); full
  Go `html/template` contextual analysis remains (no full JS/CSS parser; regexp
  heuristic; comments neutralized; `on*` character references not decoded;
  `Value::Html` trusted; `srcset` comma split; conservative URL normalization);
  caller-supplied TLS configuration; external not-run: 72 h soak (P0.4), real
  vendor certification (P0.3), P0.2 upload/`r5k`, P0.1 clean CI.

## 2026-12-02 — Generic other-model write pipeline (`App::write_other_model`)

- **Landed on master `20370af`:** public
  `App::write_other_model(table, value, action, write)` where
  `write: FnOnce() -> Future<Output = Result<()>>` owns the SQL statement. It
  builds a `ModelValue::Other { table, value }` and fires the action's before
  hooks in PocketBase order — create/update/delete →
  `on_model_validate` → `on_model_*_execute` — awaits the caller-owned write,
  then fires `on_model_after_*_success`, or `on_model_after_*_error` with
  `error.to_string()` as the message. A before-hook error aborts without
  running `write`.
- **Triggers:** public `trigger_other_model_update` and
  `trigger_other_model_delete` now sit alongside the existing
  `trigger_other_model_create`; custom write-boundary callers can compose
  them. Only create keeps public success/error wrappers
  (`trigger_other_model_create_success`/`_error`).
- **Docs:** `ModelValue::Other` now points to `App::write_other_model` instead
  of saying generic other-table writes have no pipeline. `_logs` request rows
  remain one consumer of the same slots, not the only table.
- **Tests:** `crates/ferrobase-core/tests/other_model_pipeline.rs` —
  `write_other_model_runs_update_hooks_around_the_write` asserts the exact
  phase order `update → validate → update-execute → update-success` for table
  `widgets` with action `Update`;
  `write_other_model_fires_error_and_skips_write_when_a_hook_rejects` asserts a
  write error fires update-error with `hook error: boom`, and a delete
  before-hook error skips the write entirely (the write flag stays false).
  Targeted re-run in this worktree:
  `cargo test -p ferrobase-core --test other_model_pipeline` → **2 passed, 0
  failed, 0 ignored**.
- **Evidence:** workspace **2,059 passed / 0 failed / 9 ignored** at `20370af`
  (the two tests above over `45b7aad`'s 2,057); clippy/fmt clean. The curated
  oracle's first run reported **536/537** — only
  `import.unknown_field_type` body length 341 vs 338, the known nondeterministic
  map-error text — and an immediate rerun reported **537/537 exact**. Do not
  cite 537/537 as the first-run result.
- **P0.2 archives:** the `r5j` four-target set is **4/4 PASS at `20370af`**;
  current-set clean-dir smoke is **2/4** (`aarch64-apple-darwin` native and
  `x86_64-unknown-linux-gnu` in a `linux/amd64` container, both `/api/health`
  and `/_/` `200`).
- **Docs corrected:** README, `PARITY_STATUS`, `DOCS_PARITY`,
  `REMAINING_ALIGNMENT`, `release-readiness`, `todo`, RFC 0003/RFC 0004,
  `release-archives`, `architecture`, the low-level audit matrix and the
  website `rust-event-hooks`, `rust-database`, `rust-overview`,
  `use-as-framework` and `rust-logging` pages now describe the pipeline and
  remove "generic write pipeline beyond `_logs`" from the remaining list.
- **Remaining (list at `20370af`, superseded by the entry above):** full Go `html/template` contextual analyzer (no
  CSS/JS parser; conservative URL normalization; no CSS URL context), plugin-ABI
  `Record`/`RecordService` re-export plus a transaction/batch handle,
  caller-supplied TLS configuration, P0.3 real vendor certification, P0.4
  72-hour soak and the manual P0.2 upload (plus the pending archive rebuild).

## 2026-12-02 — CSS context escaping and URL scheme allowlist

- **Landed on master `45b7aad`:** `<style>` bodies and `style` attributes now
  use a minimal `escape_css`: ASCII alphanumerics, space/tab, `-`, `_`, `.`, `#`
  and `%` pass through; every other character is emitted as a CSS hex escape
  (`\XX `). This prevents breaking out into markup but is **not** a CSS parser.
- **URL attributes now use a scheme allowlist:** relative values (`""`, `/`,
  `./`, `../`, `#`, `?`) and `http`, `https`, `mailto`, `tel`, `ftp` are
  HTML-escaped; any other scheme (including `javascript:`, `vbscript:`,
  `data:`) becomes exactly `#ZgotmplZ`. JS/event/script behavior from `b014b00`
  is unchanged.
- **Test:** `html_kind_escapes_css_contexts_and_url_schemes` in
  `crates/ferrobase-template/tests/rendering.rs` — a `red;}</style><script>`
  `style` attribute is CSS-escaped (no literal `</style>`), a `data:` URL
  becomes `#ZgotmplZ`, and `https://example.com/a?b=1` is preserved. The crate
  is now lib **25** + rendering **31** + doctests.
- **Still not Go's full `html/template`:** no CSS/JS parser, conservative URL
  normalization and no CSS URL context. Do not claim full
  contextual parity.
- **Evidence:** workspace **2,057 passed / 0 failed / 9 ignored** at `45b7aad`;
  curated oracle **537/537 exact**; clippy/fmt clean. The extra test over
  `61430e4`'s 2,056 is the one above.
- **P0.2 archives:** the `r5i` four-target set is **4/4 PASS at `45b7aad`**;
  current-set clean-dir smoke is **2/4** (`aarch64-apple-darwin` native and
  `x86_64-unknown-linux-gnu` in a `linux/amd64` container, both `/api/health`
  and `/_/` `200`).
- **Docs corrected:** README, `PARITY_STATUS`, `DOCS_PARITY`,
  `REMAINING_ALIGNMENT`, `release-readiness`, `todo`, RFC 0004,
  `release-archives` and the website `rust-templates`, `rust-sending-emails` and
  `rust-overview` pages now describe
  the precise CSS escaping, URL scheme allowlist, limits and current remaining
  list.
- **Remaining (list at `45b7aad`, superseded by the entry above):** full Go
  `html/template` contextual analyzer (no CSS/JS parser; conservative URL
  normalization; no CSS URL context), a
  generic write pipeline beyond `_logs`, plugin-ABI `Record`/`RecordService`
  re-export plus a transaction/batch handle, caller-supplied TLS configuration,
  P0.3 real vendor certification, P0.4 72-hour soak and the manual P0.2 upload.

## 2026-12-02 — API-level `RoutePlugin` route/OnServe extension trait

- **Landed on master `61430e4`:** `ferrobase_api::server::RoutePlugin`
  (`Send + Sync + 'static`) with `name() -> &str`,
  `routes() -> Vec<RouteSpec>` (default empty) and
  `on_serve(&self, &mut ServeEvent<'_>) -> Result<(), ApiError>` (default
  `Ok`).
- **Builder wiring:** `ServerBuilder::route_plugin(plugin)` installs `routes()`
  immediately through the existing `route_specs` path and appends `on_serve` to
  the same startup pipeline (after bind, before freeze, registration order);
  the plugin is moved into the hook. Routes and `on_serve` use the same
  validation, global middleware and manifest as host registrations.
- **Test:** `route_plugin_installs_routes_and_runs_on_serve` in
  `crates/ferrobase-api/tests/route_plugin.rs` — the pre-bind `/plugin/ping`
  route returns `pong`; `OnServe` asserts a bound local address, registers
  `/plugin/on-serve`, and both return `200`. Re-run directly in this worktree:
  `cargo test -p ferrobase-api --test route_plugin` → **1 passed, 0 failed**
  (0 ignored).
- **Scope — API-level and compile-time:** this is not Go's dynamic plugin ABI
  and not JavaScript. `ferrobase_core::Plugin` remains registration-only
  (`name`/`register`); a plugin may implement both (core state with `Plugin`,
  HTTP surface with `RoutePlugin`). Do not claim dynamic plugin loading or core
  `Plugin::routes`. The axum-free `ferrobase-plugin-api` `RouteSpec` design was
  not adopted; the trait uses the host `RouteSpec` in `ferrobase-api`.
- **Evidence:** workspace **2,056 passed / 0 failed / 9 ignored** at `61430e4`;
  curated oracle **537/537 exact**; clippy/fmt clean. The extra test over
  `b014b00`'s 2,055 is the one above.
- **P0.2 archives:** the `r5h` four-target set is **4/4 PASS at `61430e4`**;
  current-set clean-dir smoke is **2/4** (`aarch64-apple-darwin` native and
  `x86_64-unknown-linux-gnu` in a `linux/amd64` container, both `/api/health`
  and `/_/` `200`).
- **Docs corrected:** README, `PARITY_STATUS`, `DOCS_PARITY`,
  `REMAINING_ALIGNMENT`, `release-readiness`, `todo`, RFC 0002/RFC 0004 (plus
  RFC 0003's evidence line), `release-archives` and the website `rust-routing`,
  `use-as-framework` and `rust-overview` pages now describe the API-level trait,
  its boundary and the current remaining list.
- **Remaining (list at `61430e4`, superseded by the entry above):** **full**
  `html/template` contextual analysis
  (CSS contexts, nuanced URL normalization), a generic write pipeline beyond
  `_logs`, plugin-ABI `Record`/`RecordService` re-export plus a
  transaction/batch handle, caller-supplied TLS configuration, P0.3 real vendor
  certification, P0.4 72-hour soak and the manual P0.2 upload.

## 2026-12-02 — HTML attribute and script context escaping landed

- **Landed on master `b014b00`:** `TemplateKind::Html` now tracks a minimal HTML
  state (text, tag, quoted/unquoted attribute value, comment, `<script>`/
  `<style>` raw body) and selects the action escaper by context:
  - text and attribute values → the existing `html.EscapeString` set
    (`& < > " '`);
  - `on*` event attributes and `<script>` bodies → the existing JS escaper
    (`escape_js`; e.g. `</script><b>` becomes
    `\u003C/script\u003E\u003Cb\u003E`);
  - `<style>` bodies → HTML escaping (**no CSS parser**);
  - URL attributes (`href`, `src`, `action`, `formaction`, `poster`, `cite`,
    `background`, `data`, `srcset`) → basic `safe_url`: after removing ASCII
    whitespace/control characters, `javascript:`/`vbscript:` become exactly
    `#ZgotmplZ`; otherwise the value is HTML-escaped. There is no URL
    normalization/sanitization beyond this script-scheme rejection.
  `Value::Html` remains verbatim and the `html` builtin remains escaped-once.
- **Still not Go's full `html/template`:** no CSS context parser, no nuanced
  URL normalization, and no JS/CSS parser. This is basic contextual escaping,
  not full contextual parity.
- **Tests:** `html_kind_escapes_attribute_and_event_contexts` (title quote/`&`,
  `javascript:` URL, `onclick` JS) and
  `html_kind_script_body_uses_javascript_escaping` (`</script><b>` becomes
  `\u003C/script\u003E\u003Cb\u003E`) in
  `crates/ferrobase-template/tests/rendering.rs`, alongside the earlier
  text-context tests (`html_kind_escapes_actions_but_not_safe_html`,
  `html_kind_html_builtin_is_not_double_escaped`,
  `text_kind_keeps_verbatim_interpolation`). The crate is now lib **25** +
  rendering **30** + doctests.
- **Evidence:** workspace **2,055 passed / 0 failed / 9 ignored** at `b014b00`;
  curated oracle **537/537 exact**; clippy/fmt clean. These are reported at
  `b014b00`.
- **P0.2 archives:** the four-target set in `/tmp/fb-release-r5g` is
  **4/4 PASS at `b014b00`** (checksum, members, payload, extracted
  `--version`). Current-set clean-dir smoke also passed for
  `aarch64-apple-darwin` (native) and `x86_64-unknown-linux-gnu` (container):
  fresh data/migrations dirs, `/api/health` and `/_/` both `200`.
- **Docs corrected:** README, `PARITY_STATUS`, `DOCS_PARITY`,
  `REMAINING_ALIGNMENT`, `release-readiness`, `todo`, RFC 0002/RFC 0004,
  `release-archives` and the website `rust-templates`,
  `rust-sending-emails` and `rust-overview` pages now describe the precise
  text/attribute/event/script/style/URL semantics and the remaining limits.
- **Remaining (then-current list, superseded by the entry above):** plugin
  `Plugin::routes`/`Plugin::on_serve` trait ABI (host `RouteSpec` landed),
  **full** `html/template` contextual analysis (CSS contexts, nuanced URL
  normalization), a generic write pipeline beyond `_logs`, plugin-ABI
  `Record`/`RecordService` re-export plus a transaction/batch handle,
  caller-supplied TLS configuration, P0.3 real vendor certification, P0.4
  72-hour soak and the manual P0.2 upload. Do not claim full contextual parity.

## 2026-12-02 — declarative host `RouteSpec` for embedders

- **Landed on master `75e102e`:** `ferrobase_api::server::RouteSpec` with
  constructors `get`, `post`, `put`, `patch`, `delete` and
  `route(MethodSet, path, handler)`, plus the consuming builders
  `with_auth(RouteAuth)`, `named(name)` and `body_limit(n)`.
  `ServerBuilder::route_spec(spec)` and `route_specs(iter)` install specs into
  the **same** custom `RouteTable` used by `route_table()`; validation, global
  layers and the manifest path are unchanged.
- **Why it matters:** the spec keeps its metadata (`auth`, name, body limit) in
  a small `RouteMeta` and type-erases the axum handler inside an installer
  closure (`Box<dyn FnOnce(&mut RouteTable, RouteMeta) + Send>`), so
  `RouteSpec` is one concrete type and compiled plugins/embedders can build a
  `Vec<RouteSpec>` without borrowing the builder.
- **Scope — host API only:** this is the host `RouteSpec` part. There is still
  no `Plugin::routes()`/`Plugin::on_serve` trait integration; `Plugin` has only
  `name()` and `register(&mut App)` (`crates/ferrobase-core/src/app.rs`). Do
  not claim a plugin route registry or plugin ABI.
- **Test:** `route_spec_installs_handler_auth_and_manifest_name` in
  `crates/ferrobase-api/tests/server_router_api.rs` installs
  `RouteSpec::get("/custom/spec", …).with_auth(RouteAuth::None).named("custom.spec")`,
  asserts the manifest entry, then calls the built router and asserts
  `200 OK` with body `from-spec`. Verified in this worktree:
  `cargo test -p ferrobase-api --test server_router_api route_spec_installs_handler_auth_and_manifest_name`
  → **1 passed, 0 failed** (12 filtered out).
- **Evidence:** workspace **2,053 passed / 0 failed / 9 ignored**; curated
  oracle **537/537 exact**; clippy/fmt clean. These are reported at `75e102e`
  (the full workspace suite was not re-run in this docs worktree).
- **P0.2 archives (historical):** the four-target set at `75e102e` was
  verified 4/4; the current post-HTML-context set is recorded above.
- **Docs corrected:** README core-alignment row, `PARITY_STATUS` (RFC 0002
  records and gates), `DOCS_PARITY` (Routing row and rust-overview deviation),
  `REMAINING_ALIGNMENT`, `release-readiness`, `todo`, RFC 0002 (status,
  implementation note, decisions, plugin-integration row, P3 and acceptance
  gates), and the website `rust-routing` / `rust-overview` pages now describe
  the host `RouteSpec` and no longer say "`RouteSpec` pending" in a blanket
  way.
- **Remaining (then-current list, superseded by the entry above):** plugin
  `Plugin::on_serve`/`Plugin::routes`
  trait ABI (host `RouteSpec` landed), full `html/template` contextual
  escaping, a generic write pipeline beyond `_logs`, plugin-ABI `Record`/
  `RecordService` re-export plus a transaction/batch handle, caller-supplied
  TLS configuration (mTLS/custom certificate sources), P0.3 real vendor
  certification, P0.4 72-hour soak and the manual P0.2 upload. Do not claim
  the Plugin ABI.

## 2026-12-02 — model hooks now fire for `_logs` request-activity rows

- **Landed on master `98b14c4`:** `App::trigger_other_model_create(table,
  value)`, `trigger_other_model_create_success(...)` and
  `trigger_other_model_create_error(...)` fire PocketBase's `OnModelCreate` →
  `OnModelValidate` → `OnModelCreateExecute` order for a
  `ModelValue::Other { table, value }`, then
  `OnModelAfterCreateSuccess` / `OnModelAfterCreateError`; the after hooks are
  logged-only because the write already happened.
- **Wiring:** `crates/ferrobase-api/src/request_log.rs::flush_batch` calls the
  pre-write trigger for every queued `_logs` row before the batch INSERT and
  the success/error trigger after it. Hooks fire tagged `_logs`. A pre-hook
  error rejects the batch (warning, rows dropped) like a failed save, while a
  success/error-hook error is logged and never masks the original write error.
- **Scope:** model hooks now cover **records**, **collection writes** and
  **`_logs` request-activity rows**. Other arbitrary tables still have no
  generic write pipeline.
- **Tests:** `request_logs_fire_other_model_create_hooks`
  (`crates/ferrobase-api/src/request_log.rs` unit tests) binds
  `on_model_create` tagged
  `_logs`, makes `/api/health`, waits for the row and asserts the hook saw
  `_logs`. The existing model-hook HTTP order test
  (`crates/ferrobase-api/tests/model_hooks.rs`) now filters `_logs` events
  from its record-only assertion because untagged model hooks legitimately
  observe the logger's rows; the record pipeline itself is unchanged.
- **Evidence:** workspace **2,052 passed / 0 failed / 9 ignored**; curated
  oracle **537/537 exact**; clippy/fmt clean. These are reported at `98b14c4`.
- **P0.2 archives (historical):** this entry's four-target set was verified at
  `98b14c4`; the current post-`RouteSpec` set is recorded above.
- **Docs corrected:** README, `PARITY_STATUS`, `DOCS_PARITY`,
  `REMAINING_ALIGNMENT`, `release-readiness`, `todo`, `architecture`, RFC 0003,
  `release-archives` and the website `rust-event-hooks`, `rust-overview`,
  `rust-logging`, `rust-miscellaneous`, `rust-database` and `use-as-framework`
  pages now describe model hooks as records + collections + `_logs` rows.
- **Remaining (unchanged otherwise):** plugin `RouteSpec`/`Plugin::on_serve`
  Rust ABI, full `html/template` contextual escaping (attributes/JS/CSS/URL), a
  generic write pipeline for arbitrary tables beyond `_logs`, plugin-ABI
  `Record`/`RecordService` re-export plus a transaction/batch handle,
  caller-supplied TLS configuration (mTLS/custom certificate sources), P0.3
  real vendor certification, P0.4 72-hour soak and the manual P0.2 GitHub
  upload. Do not claim any of these.

## 2026-12-02 — HTML text-context autoescaping landed

- **Landed on master `7ed76f4`:**
  `TemplateKind::Html` now applies **text-context autoescaping**: every action
  result is escaped with the existing Go-compatible `html.EscapeString` set
  (`& < > " '`) unless the value is `Value::Html`. `Value::Html` (from `raw` or
  the `html` builtin) is emitted verbatim; `html` now returns
  `Value::Html(escaped)`, so it is escaped exactly once. `TemplateKind::Text`
  is unchanged (verbatim interpolation).
- **Still not implemented:** Go `html/template` contextual analysis for HTML
  attributes, JavaScript, CSS and URL contexts. Values in those contexts need
  explicit `js`/`urlquery`; `raw` is an explicit opt-out and must only wrap
  trusted markup.
- **Tests:** `ferrobase-template` lib **25** + rendering **28** + doctests;
  workspace **2,051 passed / 0 failed / 9 ignored** at `7ed76f4`; curated
  oracle **537/537 exact**; clippy/fmt clean.
- **Residuals closed:** event-hook `Hook`/`AsyncHook` priority ordering is
  implemented and tested (`runs_in_priority_then_registration_order` in
  `hooks.rs` and `async_hooks.rs`), so it is no longer remaining. `OnServe`
  callbacks still run in registration order; that is part of the unlanded
  plugin `on_serve` ABI, not the event-hook priority mechanism. The CLI registry
  is **N/A / not a PocketBase contract**: v0.42.3 has no `OnConsole` or
  CLI-command extension point, and Ferrobase's fixed clap CLI covers the
  supported commands; no dynamic registry exists.
- **Docs corrected:** the stale "no HTML autoescaping / `Html` is an intent
  marker only" claims are replaced in the README, `PARITY_STATUS`,
  `DOCS_PARITY`, `release-readiness`, `todo`, `REMAINING_ALIGNMENT`, RFC 0003
  (status list) and RFC 0004 (status, limits, design and acceptance), plus the
  website `rust-templates` / `rust-sending-emails` pages and the
  console/overview status rows for the CLI N/A note.
- **Remaining (unchanged otherwise):** plugin `RouteSpec`/`Plugin::on_serve`
  Rust ABI plus the RFC 0002 caller-supplied TLS configuration
  (mTLS/custom certificate sources), full `html/template` contextual escaping
  (attributes/JS/CSS/URL), generic arbitrary-table model hooks, plugin-ABI
  `Record`/`RecordService` re-export plus a transaction/batch handle, P0.3 real
  vendor certification, P0.4 72-hour soak and the manual P0.2 GitHub upload. Do
  not claim any of these.

## 2026-12-02 — TLS/HTTPS `OnServe` landed

- **Landed on master `be6fcc9`:**
  `ferrobase-api::server::ServerBuilder::prepare_with_listener(listener) ->
  Result<(Router, RequestLogState, std::net::TcpListener), ServeError>` is the
  TLS/embedder counterpart of `serve`. It reserves built-in routes, validates,
  fires `OnServe` with the bound listener and `ServeTls` metadata, validates
  again, freezes the router and returns a non-blocking caller-owned listener.
  It does **not** terminate TLS; failures tear the app down like `serve`.
- **CLI HTTPS path:** builds `ServeTls::Local` from
  `ensure_local_certificate` (the certificate is generated before the hook, so
  hooks see real cert/key paths) or `ServeTls::Acme`, binds the HTTPS listener,
  calls `prepare_with_listener`, then hands the prepared router plus listener
  to `serve_tls`. `OnServe` now runs on HTTPS after bind and before accept;
  `serve_tls` no longer binds or registers `OnServe` and still owns TLS/ACME
  termination.
- **Plain HTTP:** unchanged, still `ServerBuilder::serve`.
- **Tests:** `crates/ferrobase-api/tests/serve_lifecycle.rs` adds
  `prepare_with_listener_runs_tls_on_serve_and_returns_router` and now has
  **7** tests. Evidence at that commit: `cargo test --workspace` **2,048 passed
  / 0 failed / 9 ignored**; curated oracle **537/537 exact**; clippy/fmt clean.
- **Docs corrected:** the stale "TLS `OnServe` pending / the HTTPS path does not
  run `OnServe`" claims are replaced in the README, `PARITY_STATUS`,
  `DOCS_PARITY`, `release-readiness`, `todo`, `REMAINING_ALIGNMENT`, RFC 0002
  (status and P4) and the website `rust-routing` / `rust-overview` pages.
  `prepare_with_listener` is described as preparation, not TLS termination, and
  plugin ABI/CLI registry claims are unchanged.
- **P0.2 archives at that point (historical):** the TLS-era set was built at
  `d7dd17b` in `/tmp/fb-release-r5c` and verified **4/4 PASS**:
  `x86_64-unknown-linux-gnu` `89abf7c2…`, `aarch64-unknown-linux-gnu`
  `187d6742…`, `aarch64-apple-darwin` `5326908d…`, `x86_64-apple-darwin`
  `06dbc8e1…`; the current post-log-hooks set is recorded above.
- **Remaining at that commit (superseded by the newer entry above):** plugin
  `RouteSpec`/`on_serve` ABI, CLI registry, hook priority ordering,
  `html/template` autoescaping, generic arbitrary-table model hooks,
  plugin-ABI record re-export/transaction, P0.3/P0.4. TLS `OnServe` is no
  longer on the remaining list; a caller-supplied TLS configuration
  (mTLS/custom certificate sources) still is.

## 2026-12-02 — P0.2 re-verified after HTML autoescaping (historical)

- At `7ed76f4`, rebuilt all four targets and verified them with
  `node tools/release/package.mjs --verify-only --dist /tmp/fb-release-r5d`:
  **4/4 PASS** (checksum, exact members, payload, extracted `--version`).
- SHA-256: `x86_64-unknown-linux-gnu` `43eb9b744f96…`, `aarch64-unknown-linux-gnu`
  `4cbfe95f68f9…`, `aarch64-apple-darwin` `a97c8709ac36…`,
  `x86_64-apple-darwin` `cf042841e96f…`. Superseded by the post-log-hooks set
  above; GitHub upload remains manual.

## 2026-12-02 — staged file uploads landed in `RecordService`

- **Landed on master `10f64bc` (`feat/record-staged-files`):**
  `ferrobase_record::StagedFile` now carries optional raw bytes in a
  `#[serde(skip)] pub bytes: Vec<u8>` plus `with_bytes(...)` (which keeps
  `size` in sync); `new`, `with_size` and `with_content_type` are unchanged.
  The record crate still never interprets the bytes.
- **Create path:** `RecordService::save` assigns an id when needed, runs the
  shared `apply_uploads` selection/validation/storage used by multipart HTTP,
  and persists the generated file names through `create_record_internal`. If a
  later create step fails, the stored files and empty record directories are
  cleaned up.
- **Update path:** the staged files become plain `UploadPart`s handed to
  `update_record_with_rules`, which uses the existing row's files (so
  `field+`/append semantics are preserved) and owns upload cleanup.
- **Unchanged behaviour:** metadata-only staged files (no bytes) still return
  `400` `"Staged file uploads require bytes."`; validation failures keep the
  nested `Failed to create/update record.` envelopes; custom data is still not
  persisted; the plugin-ABI re-export and a transaction handle remain open.
- **Tests:** `crates/ferrobase-api/tests/record_service.rs` now has 13 tests,
  including create-with-bytes and update/replace-with-bytes. Current evidence:
  `cargo test --workspace` **2,047 passed / 0 failed / 9 ignored**; curated
  oracle **537/537 exact** at this commit.
- **Docs corrected:** the earlier pending/rejected wording is removed from RFC
  0003, `REMAINING_ALIGNMENT` (W22/W23), `PARITY_STATUS`, `DOCS_PARITY`,
  `todo`, `release-readiness`, the README and the website
  `rust-record-operations`, `rust-record-proxy` and `rust-overview` pages.
  Remaining list at that commit (TLS `OnServe` has since landed; see the entry
  above): plugin ABI, TLS `OnServe`, CLI registry, hook priority ordering,
  `html/template` autoescaping, generic arbitrary-table model hooks, and the GA
  blockers P0.3/P0.4 (P0.2's four archives are 4/4 PASS at `31f9d7b`).

## 2026-12-02 — P0.2 archives rebuilt from the current tree

- Rebuilt all four release targets from `31f9d7b`: native
  `aarch64-apple-darwin`/`x86_64-apple-darwin`, Docker
  `aarch64-unknown-linux-gnu` (`rust:1.97-bookworm`, local cached image) and
  `x86_64-unknown-linux-gnu` (`rust:1-slim-bookworm` amd64, local cached image).
- `node tools/release/package.mjs --verify-only --dist /tmp/fb-release-r5`
  reports **4/4 PASS**: checksum, exact archive members, payload and extracted
  `--version` per target. Publish/upload remains unrun.

## 2026-12-02 — model lifecycle hooks landed for the record pipeline

- **Landed on `feat/model-hooks` (from master `25b62be`):** core `ModelEvent`,
  `ModelErrorEvent`, `ModelValue` (`Record`/`Collection`/`Other` with
  `table_name()`/`model_id()` helpers) and the 13 PocketBase-named
  `AppHooks` model slots (`on_model_validate`, `on_model_create`,
  `on_model_create_execute`, `on_model_after_create_success`/`error`, the
  update set, the delete set). `HookKind` gains the matching 13 variants;
  `ABI_VERSION` stays **3** (additive).
- **Wiring:** `crates/ferrobase-api/src/record_hooks.rs` fires the model slots
  from the shared pipeline; `records.rs` adds the validate/execute/after
  trigger points to HTTP create/update/delete and to the internal create plus
  `RecordService`. Order is deterministic and documented: record-before →
  model-before → model-validate → validation → model-execute → SQL →
  model-after-success → record-success (model-after-error → record-error on
  failure). A before/validate/execute error aborts with PocketBase's generic
  `500` and fires the error slots exactly once.
- **Scope:** model hooks fire for **records** and **collection writes**.
  Collection create/update run validate → create/update → create/update-execute
  → after-success (after-error on failure); collection delete runs delete →
  delete-execute → after-success. Collection writes keep their dedicated
  `on_collection_*` slots as well.
- **Tests:** nine tests in `crates/ferrobase-api/tests/model_hooks.rs` cover all
  13 slots once per success path, HTTP and `RecordService` parity, exact
  record/model ordering, validation/execute/delete failures, generic-500
  aborts for `OnModelValidate`/`OnModelCreate`, collection tags and
  success-hook error logging. Two tests in
  `crates/ferrobase-api/tests/collection_model_hooks.rs` cover the
  collection-backed set and the pre-write abort/error slot.
- **Still not landed (unchanged at this commit):** plugin `RouteSpec`/`on_serve`
  ABI, TLS `OnServe`, CLI registry, hook priority
  ordering, `html/template` autoescaping (staged uploads in `RecordService`
  landed afterwards — see the entry above; the `RouteAuth` split landed
  subsequently: none/optional/guest/record/superuser).
- **Suite evidence on master after merge:** `cargo test --workspace` **2,045
  passed / 0 failed / 9 ignored**; curated oracle **537/537 exact**; clippy and
  fmt clean; `npm run site:build` checks 40 HTML pages. A local offline Docker
  build (cached `rust:1.97-bookworm`/`debian:bookworm-slim`, no BuildKit
  frontend fetch) passed `--version` and `/api/health`; the official frontend
  fetch still returns `docker.io ... EOF`.

## 2026-12-02 — docs5: request-level record hooks landed

- **Landed after docs4** (`cca4a1f`; rebased into this worktree as `549fcca`):
  core `RecordRequestEvent` and `AppHooks::on_record_create_request`,
  `on_record_update_request`, `on_record_delete_request`,
  `on_records_list_request`, `on_record_view_request`. The HTTP REST handlers
  trigger them before body parsing, query parsing or row loading; a handler
  error maps to PocketBase's generic `500`.
- Nine tests in `crates/ferrobase-api/tests/request_hooks.rs` cover per-operation
  aborts, list/view, collection tags and coexistence with the pipeline hooks.
- `HookKind` now has **23** variants (previous 18 + `RecordCreateRequest`,
  `RecordUpdateRequest`, `RecordDeleteRequest`, `RecordsListRequest`,
  `RecordViewRequest`); `ABI_VERSION` stays **3** (additive kinds).
- **Still not landed at that commit:** PocketBase model hooks, plugin
  `RouteSpec`/`on_serve` ABI, TLS `OnServe`, CLI registry, hook priority
  ordering, W23 derive macro, `html/template` autoescaping, staged uploads in
  `RecordService` (all of the record-side items except staged uploads landed
  afterwards; staged uploads landed last — see the entry above; the `RouteAuth`
  split landed subsequently: none/optional/guest/record/superuser).
- **Suite evidence:** `cargo test --workspace` re-run in this worktree:
  **2,026 passed / 0 failed / 8 ignored** (88 test targets), including the nine
  request-hook tests. The earlier integration report was **2,016 / 0 / 8
  ignored**; the curated oracle was **537/537 exact** at the request-hooks
  commit (reported by the implementation agent; not re-run for this docs pass).
- **Site verification:** `npm run site:build` writes 40 HTML pages (37 content
  pages + landing/404) and the link/anchor check passes; the committed
  `website/static/assets/search-index.js` is regenerated (the event-hooks page
  gains a `request-hooks` anchor).
- Files touched: `docs/architecture.md`, `docs/PARITY_STATUS.md`,
  `docs/DOCS_PARITY.md`, `docs/REMAINING_ALIGNMENT.md`, `docs/progress.md`,
  `docs/todo.md`, `docs/release-readiness.md`, `docs/rfc/0002`/`0003`/`0004`,
  `README.md`, `docs/audit/low-level-alignment.md` and the website pages
  (`rust-event-hooks`, `rust-record-operations`, `rust-record-proxy`,
  `rust-overview`, `use-as-framework`).

## 2026-12-02 — docs4: hook landing reflected in RFCs, status docs and site

- **Landed on `integration/pb-core-alignment` after the docs3 pass** (baseline
  `8596d68`):
  - `aeac624` wires the record hooks from the **shared pipeline**
    (`crates/ferrobase-api/src/record_hooks.rs`): HTTP create/update/delete and
    `RecordService` now both fire the before/success/error slots exactly once.
    Eight tests in `crates/ferrobase-api/tests/record_hooks.rs` cover ordering,
    validation/rule failures, service parity, collection tags and hook-error
    semantics.
  - `d895904` adds `on_mailer_send`, `on_file_download` and `on_file_token`.
    `App::send_mail` is the single production send path (all auth/record mails
    go through it) and a mailer-hook error aborts before transport I/O;
    downloads/tokens fire after authorization/signing.
  - `e3645b3` adds `on_realtime_connect`, `on_realtime_subscribe` and
    `on_realtime_message`; the SSE stream applies message rewrites and closes
    the connection on a message-hook error.
  - `8596d68` makes `__pbAutoBackup__` fire `on_backup_create` through a
    `Weak<App>` bridge before retention; the manual `POST /api/backups` path
    still fires it once.
  - `HookKind` had exactly 18 variants at this point (now 23 after the
    request-hooks commit, see the docs5 entry): `Bootstrap`, `BootstrapClear`,
    `Terminate`, `SettingsReload`, `BackupCreate`, `BackupRestore`,
    `CollectionCreate`/`Update`/`Delete`, `RecordCreate`/`Update`/`Delete`,
    `MailerSend`, `FileDownload`, `FileToken`, `RealtimeConnect`,
    `RealtimeSubscribe`, `RealtimeMessageSend`. `ABI_VERSION` stays **3**
    (additive kinds).
- **Docs corrected:** the earlier docs2/docs3 wording that said HTTP record
  hooks, mailer/file/realtime hooks and the auto-backup hook were not landed is
  removed from RFC 0002/0003/0004, `REMAINING_ALIGNMENT`, `PARITY_STATUS`,
  `DOCS_PARITY`, `todo`, `release-readiness`, `architecture`, the README and the
  website pages. Still open at this point: request-level `OnRecord*Request`
  hooks (landed afterwards, see the docs5 entry), model hooks, plugin
  `RouteSpec`/`on_serve` ABI, CLI registry, TLS
  `OnServe`, W23 derive macro, `html/template` autoescaping, staged uploads in
  `RecordService` (landed later — see the latest entry; the `RouteAuth` split
  landed subsequently: none/optional/guest/record/superuser).
- **Suite evidence (reported, not re-run here):** after the hook merges the
  integration branch reported **2,016 workspace tests passed / 0 failed / 8
  ignored**; the curated oracle was **537/537 exact** before the final
  auto-backup commit, and was reported **537/537** again at the request-hooks
  commit (see the docs5 entry). The request-hooks commit adds 9 tests, so the
  latest reported workspace figure is **2,016+ / 0**. Historical merged-tree
  gates remain **1,790 / 0** (3 ignored) and **537/537**. No release
  certification is claimed.
- **Site verification:** `npm run site:build` writes 40 HTML pages (37 content
  pages + landing/404) and the link/anchor check passes; the committed
  `website/static/assets/search-index.js` is regenerated.
- Files touched: `docs/rfc/0002`, `0003`, `0004`,
  [`REMAINING_ALIGNMENT.md`](REMAINING_ALIGNMENT.md),
  [`PARITY_STATUS.md`](PARITY_STATUS.md), [`DOCS_PARITY.md`](DOCS_PARITY.md),
  [`progress.md`](progress.md), [`todo.md`](todo.md),
  [`release-readiness.md`](release-readiness.md),
  [`architecture.md`](architecture.md), [`audit/low-level-alignment.md`](audit/low-level-alignment.md),
  [`audit/realtime.md`](audit/realtime.md), `README.md` and the website pages
  (`rust-event-hooks`, `rust-routing`, `rust-templates`, `rust-console`,
  `rust-record-proxy`, `rust-record-operations`, `rust-overview`,
  `use-as-framework`, `rust-sending-emails`, `rust-realtime`,
  `rust-filesystem`, `rust-miscellaneous`).

## 2026-12-02 — status refresh for the landed core-alignment work

> Superseded for hook status by the docs4 entry above: HTTP record hooks,
> mailer/file/realtime hooks and the auto-backup hook have since landed.

- **Landed on `integration/pb-core-alignment` and now reflected in the RFCs and
  status docs.** `feat/core-serve`: `ServerBuilder` owns
  bind → `OnServe` → freeze → accept → terminate, with `ServeEvent`,
  `ServeTls`, `ServeError`, `on_serve`, a listener factory and `bind_addr`; the
  plain HTTP CLI path uses `ServerBuilder::serve()`, while the HTTPS path kept
  its own TLS listener and **did not run `OnServe`** (`serve_lifecycle.rs`).
  That HTTPS limitation was since closed by `be6fcc9` (see the TLS/HTTPS
  `OnServe` entry above).
  `feat/router-api`: `RouteContext` json/form/query/multipart/path/auth helpers,
  `Response` json/text/bytes/redirect/sse/no_content, `RouteTable`
  any/method-set/`body_limit`/`layer` (tests in `server_router_api.rs`).
- `feat/core-hooks`: `AsyncHook`, settings/backup/collection/record event slots
  and `HookKind` for all of them; `ABI_VERSION = 3`. Record hooks fire **only
  through `RecordService`**; the HTTP handlers still bypass them (separate
  wiring in progress). The auto-backup cron does not fire `on_backup_create`.
- `feat/mail-template`: the fixed mail layout renders through
  `ferrobase-template` with byte-identical golden fixtures; per-collection
  bodies remain literal placeholder substitution. `feat/core-migrate` + CLI:
  `serve` applies compiled Rust migrations after bootstrap and before listen
  (one `transaction_immediate` transaction per migration); JS migrations stay
  rejected. `feat/record-service`: public find/save/delete, W23 `ProxyRecord`,
  staged uploads rejected `400` at that point (implemented later — see the
  latest entry), custom data not persisted, `find_by_id`
  bypasses `viewRule`.
- **Still not complete:** HTTP record hooks, mailer/file/realtime hooks,
  auto-backup hook, CLI command registry, plugin `RouteSpec`/`on_serve` ABI, TLS
  `OnServe`, Go `html/template` autoescaping and the W23 derive macro. Product
  boundaries (JS runtime, Go plugin ABI, self-update, Windows, hosted demo) are
  unchanged and are not work items.
- **Suite evidence (at that time, before the later hook merges):** the
  integration branch reported **1,977 workspace tests passed** and the curated
  oracle **537/537 exact**. Those are reported results, not re-run for this
  docs-only pass; the historical merged-tree gates remain **1,790** and
  **537/537**. No release certification is claimed. The current figures are in
  the docs4 entry above (**2,016 / 0 / 8 ignored**, and the 537/537 oracle was
  reported at the request-hooks commit; the request-hooks commit adds 9 tests).
- **Site verification:** `npm run site:build` passes on the final content —
  40 HTML pages checked for links, anchors and required files, and
  `website/static/assets/search-index.js` regenerated (37 indexed pages,
  including the new `rust-routing` lifecycle/route-api sections and the
  `rust-event-hooks` record-hooks section).
- Files touched: `docs/rfc/0002`, `0003`, `0004`,
  [`REMAINING_ALIGNMENT.md`](REMAINING_ALIGNMENT.md),
  [`PARITY_STATUS.md`](PARITY_STATUS.md), [`DOCS_PARITY.md`](DOCS_PARITY.md),
  [`todo.md`](todo.md), [`release-readiness.md`](release-readiness.md),
  [`architecture.md`](architecture.md),
  [`audit/low-level-alignment.md`](audit/low-level-alignment.md) and the
  website extension pages (`rust-routing`, `rust-event-hooks`,
  `rust-templates`, `rust-console`, `rust-record-proxy`,
  `rust-record-operations`, `rust-overview`, `use-as-framework`,
  `rust-sending-emails`, `rust-migrations`) plus the collection pages
  (`api-collections`, `collections`, `rust-collections`).

## 2026-12-02 — core-alignment foundations landed; W22/W23 in progress

> Superseded in part by the status-refresh entry above: the hook ABI is now v3
> with record/collection/settings/backup kinds, and the host `OnServe`
> lifecycle has landed. The "still in progress" list below is updated there.

- Implementation landed on `integration/pb-core-alignment`:
  `ferrobase-record` with the authoritative `Record`, `RecordProxy` and
  `ProxyRecord` (`ba8fdeb`); a standalone Rust `text/template` subset
  (`cb33aab`); embedder `ServerBuilder`/`RouteTable` custom routes
  (`335ec72`); collection-delete reference pre-scan and truncate via the
  record delete/cascade path (`0a6e22b`); and the public `RecordService`
  find/save/delete facade over the shared record pipeline (`ca9337a`).
- **W23 remains Rust-native, not Go reflection.** `ProxyRecord`/`RecordProxy`
  use explicit Rust traits and schema-checked field access. The stable
  plugin ABI is still v2 (lifecycle hooks only: `Bootstrap`, `BootstrapClear`,
  `Terminate`); re-exporting the
  record types and record hooks is ABI-v3 work.
- **Still in progress, not complete:** plugin `RouteSpec`/`ServeEvent`
  (`OnServe`) and CLI lifecycle adoption (RFC 0002); mail-template
  integration and the two-phase CLI registry (RFC 0004); record hooks,
  staged file uploads and the public proxy/derive surface (RFC 0003).
- Website pages updated: record proxy, record operations, routing, templates,
  console, overview and extension/hook limits now state foundation /
  in-progress status with RFC links instead of "unsupported" or non-goal
  wording. `npm run site:build` writes 40 HTML pages and the link/anchor check
  passes.
- This entry does not claim a new differential run, a 537-case change or
  release certification. The established gates remain the acceptance bar.

## 2026-12-02 — core-alignment designs accepted; W22/W23 rescoped

- Docs-only change on `feat/core-docs`. Added
  [RFC 0002](rfc/0002-core-server-lifecycle.md) (server lifecycle,
  `ServerBuilder`/`RouteTable`/`OnServe` plugin route bridge, explicit
  `RouteAuth`, layer-order and `Arc` shutdown fix),
  [RFC 0003](rfc/0003-record-service-and-proxy.md) (authoritative
  `ferrobase-record` model, Rust-native projection instead of Go reflection,
  staged `RecordService`, W23 proxy and record hooks) and
  [RFC 0004](rfc/0004-extension-surfaces.md) (mail-template subset, two-phase
  CLI registry, startup migrations, collection-delete reference pre-scan,
  truncate via record delete/cascade, explicit limits/residuals).
- **Scope change:** W22/W23 are no longer intentional non-goals. They are in
  scope and planned / in progress per RFC 0003; the earlier
  "W22/W23 ... remain intentional non-goals" statement in the 2026-12-01
  reconciliation entry is superseded. No implementation has landed and the
  **1,790 tests / 537 differential cases** gates are unchanged.
- Reconciled [`REMAINING_ALIGNMENT.md`](REMAINING_ALIGNMENT.md),
  [`PARITY_STATUS.md`](PARITY_STATUS.md), [`DOCS_PARITY.md`](DOCS_PARITY.md),
  [`todo.md`](todo.md), [`release-readiness.md`](release-readiness.md) and the
  README docs index. Product boundaries are listed separately from the accepted
  non-byte-alignable residuals.

## 2026-12-01 — final docs reconciliation: P0.2, W11/W14/W20 and P1 outcomes

- **Final gates re-confirmed:** `cargo test --workspace` **1,790 passed / 0
  failed**; curated differential **537/537 exact, 0 failed, 0 tracked xfail**;
  `cargo fmt --all -- --check` clean; `cargo clippy --workspace --all-targets --
  -D warnings` clean; `npm run site:build` writes 40 HTML pages and the
  link/anchor check passes. The docs now use these numbers everywhere.
- **P0.2 done (`a800c12`):** `tools/release/package.mjs` produced and verified
  all four archives; `docs/release-archives.md` records the matrix. Linux
  x86_64 is 11,065,451 B / `2595e4f6…`, Linux arm64 10,540,437 B / `a48a08d3…`,
  macOS arm64 9,833,497 B / `769bae80…`, macOS x86_64 10,485,664 B /
  `fc80264e…`. All pass extracted `--version` and clean-dir health/dashboard
  smoke. Archives are in `/tmp/fb-release-final`, not committed; the GitHub
  release upload remains the only manual step.
- **P0.1 remains local-only:** the Docker image builds and passes the uid-1000,
  license-file, health/dashboard and create/read/restart smoke locally, after an
  initial failure fetching the `docker.io` frontend. The official release
  workflow/clean-CI build was not run, so it is documented as “local verified,
  CI unverified”, not fully closed.
- **W11 closed (`fc5ed8a`):** collection create/update `BindBody` parity
  (exact-case JSON, urlencoded/multipart, `@jsonPayload`, full form/query merge
  and lowercase content-type dispatch); 15 new cases in
  `zz_125_collection_bind.json`.
- **W14:** the Apple client-secret header/claims are byte-identical to Go; the
  full token signature still differs only by the ECDSA nonce because Go itself
  signs with `crypto/rand`. Docs explicitly do not claim full-token byte
  equality.
- **W20:** binary signatures are hand-ported from `mimetype` v1.4.16 with no
  `infer` content detection; the 6,242-case corpus has 0 mismatches and the 57
  fixture payloads pass. The text corpus adds 3,148/3,148 exact cases
  (9,390/9,390 total), including the OLE2 mutated-CDF regressions.
- **P1 outcomes:** P1.1 is a deterministic superset (base-`id` pagination
  tiebreaker; Go's order is SQLite-plan-dependent), not exact Go page parity;
  P1.2 phantom-cache statuses now match Go; P1.3 SMTP text and P1.4 panic-stack
  detail are accepted with evidence; P1.5 ZIP64 is byte-identical; P1.6 S3
  multipart failure counts are fixed and the remaining request-shape/part-order
  differences accepted; P1.7 cleanup timing is accepted (no HTTP-observable
  difference); P1.8 uses the post-backup `wal_checkpoint(TRUNCATE)` and accepts
  runtime sidecar presence, with archives never containing `-wal`/`-shm`.
- **README/audit/parity/todo/compat-matrix/REMAINING_ALIGNMENT** were
  reconciled to these facts. Added `docs/release-readiness.md` with the RC/GA
  verdict: RC possible, GA still blocked by P0.3 (real vendor certification) and
  P0.4 (72-hour soak), plus the clean-CI Docker build and manual artifact
  upload. W22/W23 and the JS/Go ABI remain intentional non-goals here;
  W22/W23 were later rescoped on 2026-12-02 (see the latest entry).

## 2026-12-01 — P1.1 joined-sort pagination tiebreaker (deterministic superset)

- **P1.1 closed as a deterministic superset, not Go page parity.** The five
  residual query-fuzz cases (multi-relation filter+sort on the same relation)
  keep the same status, `totalItems`, full id set and item bodies, but Go's
  representative related row is SQLite-plan-dependent: on a copy of the Go
  oracle data directory, adding `fz_comments(post)`/`fz_comments(score)` indexes
  plus `ANALYZE` changed Go's own order for all five cases (first diffs moved to
  indices 69/57/1/49/18). There is no single stable Go order to copy.
- **Fix:** `CompiledSortField` now reports whether a sort path traverses a
  multiple relation, a back relation or a multi-value `:each` fan-out. When such
  a key is present and the client sort does not already name `id`/`@rowid`/
  `@random`, the list query appends `"<base>"."id" ASC` as the final `ORDER BY`
  key. Single-valued relation, plain, JSON and multi-select sorts keep Go's exact
  ORDER BY; explicit keys and ASC/DESC are untouched; the count query is
  unchanged.
- **Evidence:** `multi_relation_sort_appends_the_base_id_tiebreaker` (SQL shape
  per key family, explicit `id`/`-id`/`@rowid`/`@random`, single-relation
  control), `joined_sorts_without_explicit_id_paginate_every_record_once`
  (45 base records with 2–3 related rows each; every page at perPage 1/2/7/100
  returns each id exactly once in the same order, filter+sort on the same
  relation, same logical data inserted in reverse produces the identical order —
  this assertion fails without the tiebreaker), and
  `multi_value_sort_paths_are_flagged_for_the_pagination_tiebreaker`. Live
  before/after: old build ordered `sort=tags.label` by insertion order
  (two collections with reversed insertion gave different sequences); new build
  returns `03,04,05,06,01,02` for both.
- Docs updated: `todo.md` P1.1, `audit/after.md`, `audit/query-fuzz-semantic.md`.

## 2026-12-01 — W19 fire-and-forget realtime per-client outbox

- **W19 — Go-style realtime delivery closed.** Each `Client` now owns an
  unbounded `tokio::sync::mpsc` outbox: `Client::send` appends and returns
  immediately, so a stalled SSE consumer can never block a record mutation or
  another client, and the connection task is the single ordered consumer. The
  64-slot bounded buffer, `SlowClientPolicy::Wait`/`Drop`/`Disconnect`, the
  opt-in wait deadline, `Client::with_capacity`/`send_async` and the concurrent
  `join_all` fan-out were removed. Record broadcasts (`send_record_events`) and
  the OAuth2 redirect relay are fire-and-forget like Go's
  `routine.FireAndForget`; a discarded/closed connection is reported as
  `BroadcastReport::failed`.
- **Evidence:** `crates/ferrobase-realtime/tests/slow_client_backpressure.rs`
  (256-message stalled-consumer bursts return immediately and drain in order,
  200-frame SSE envelope with `PB_CONNECT` first, per-client isolation,
  discarded client report) and
  `records::realtime_tests::stalled_realtime_consumer_does_not_block_record_mutations`
  (80 sequential HTTP creates with an unpolled receiver, all events drained in
  order). The previously hanging
  `batch::tests::rolled_back_batches_emit_no_realtime_events` and
  `records::cascade_tests::cascade_emits_post_order_delete_events_and_update_events`
  pass.
- **Validation:** `cargo fmt --all`, `cargo test -p ferrobase-realtime`
  (74+6+5+3), `cargo test -p ferrobase-api --lib` (621), targeted hang tests
  under timeouts, clippy on the touched crates.

## 2026-12-01 — W15/W16/W17 rate limiter, OTP and cron parity

- **W15 (ordering):** split Go's `loadAuthToken` from `rejectUnknownToken`.
  `auth::load_auth` now marks invalid/expired tokens and continues as a guest;
  the new `auth::reject_unknown_token` layer sits after the rate limiter and
  body limit but before the handlers, so the guest bucket is consumed before
  the 401 (Go priorities -1020/-1000/-990/9999). Route-auth-middleware paths
  delegate to their handler, preserving `RequireSuperuserAuth` /
  `RequireSameCollectionContextAuth` 401/403/404 messages (this also fixes
  `PATCH /api/settings`, which previously returned the generic 401). Invalid
  tokens are still rejected before any public write; a test proves zero rows
  are inserted.
- **W15 (batch):** batch actions now run Go’s inline
  `checkCollectionRateLimit` inside the transaction via
  `RateLimitState::check_batch_item`: `collection:action` + `*:action` + the
  synthetic `METHOD path`/`path` labels, superuser/excluded-IP skip, limiter id
  `collectionId+action+audience`. A maxRequests=1 bucket fails the second item
  with the nested `data.requests.N.response` 429 and rolls the batch back;
  concurrent batches share the same bucket (exactly one wins). A settings save
  now unbinds `__pbRateLimitersCleanup__` eagerly (`OnSettingsReload` parity),
  and the next rate-limited request re-creates it.
- **W16 (OTP):** oracle source + live probe confirmed v0.42.3 has **no OTP
  resend window** (only verification/password-reset use `@limit…Email_` keys);
  the inline 5 attempts/180 s `@pb_otp_<recordId>` lockout was already ported
  and is now covered differentially across multiple OTP ids of one record.
  Fixed the dev-mode delta: Go gates the “>9 recent OTPs → reuse newest”
  creation limit on `!IsDev()`; Rust now does too.
- **W17 (cron):** `tools/cron.New()` defaults to `time.UTC` and PocketBase never
  calls `SetTimezone`, so UTC is Go’s schedule semantics — the backlog’s
  “not PocketBase’s semantics” premise was wrong. Kept the UTC default and
  added focused tests for the UTC wall clock, the spring-forward gap (never
  fires) and the fall-back overlap (fires twice), plus a `/api/crons`
  expression/ordering/lifecycle differential case.
- **Evidence:** `cargo test -p ferrobase-api --lib` (600), `-p
  ferrobase-core --lib` (98), `-p ferrobase-jobs --test cron_tests` (9),
  `npm run compat:oracle` **310/310 exact** (27 new cases: 104/105/106/107),
  `cargo clippy -p ferrobase-api -p ferrobase-core --all-targets` clean,
  `cargo fmt --all`. Live Go-oracle probes for token ordering, batch nested
  429 and OTP ids/messages matched exactly.

## 2026-12-01 — W18 backup download cap and W19 slow-client probe

- **W18 — configurable S3 restore cap.** The 20 GiB remote-backup download
  allowance is now runtime config instead of a hard-coded `RestoreOptions`
  default: `Config::backup_max_download_bytes` is populated from
  `FERROBASE_BACKUP_MAX_DOWNLOAD_BYTES` (`0` = unlimited) and wired into every
  API-built `BackupManager` through `with_restore_options`. The `HEAD Object`
  pre-check rejects an oversized archive before any bytes are streamed and the
  `GET` loop still enforces the same budget, so a lying/missing
  `Content-Length` cannot overrun `pb_data`. This is an intentional Ferrobase
  volume guard: Go's `core/backup_restore.go` copies with an unbounded
  `io.Copy`, and keeping it out of `settings.backups` preserves byte-compatible
  settings JSON. Tests: `ferrobase-jobs` S3 suite (manager-configured limit,
  `0` = unlimited, pre-check leaves data/temp untouched) and the API test
  `backups_restore_s3_respects_the_configured_download_cap_before_streaming`
  (204, no `GET`, no temporary archive).
- **W19 — slow-client probe added, buffer removal deferred.** Added
  `slow_sse_consumer_preserves_envelope_and_order` to
  `crates/ferrobase-realtime/tests/slow_client_backpressure.rs` (slow reader,
  exact `id:`/`event:`/`data:` frames, no loss/reorder). Removing the 64-slot
  buffer (Tokio's one-slot minimum) was attempted and reverted: it hangs
  `batch::tests::rolled_back_batches_emit_no_realtime_events` and
  `records::cascade_tests::cascade_emits_post_order_delete_events_and_update_events`
  because several sequential sends to one client fill the single slot before
  the harness drains it. Closing W19 requires Go-style fire-and-forget delivery
  (Go's `routine.FireAndForget` never blocks the mutation) or a per-client
  outbox; the existing buffer/fan-out and SSE/ping/reconnect contract are
  unchanged.
- **Validation:** `cargo fmt --all`, `cargo test -p ferrobase-realtime`,
  `cargo test -p ferrobase-jobs --test backup_s3_tests`, the targeted API cap
  test, `cargo test -p ferrobase-api --lib`, clippy on the touched crates.


## 2026-12-01 — security review, DR drill, soak harness, license bundle and SDK name

- **Security review** ([audit/security-review.md](audit/security-review.md)):
  0 critical, 1 high, 0 medium, 3 low, 6 info. The high finding — unbounded
  lazy thumbnail generation let an unauthenticated `?thumb=` burst decode the
  source image once per request (measured 15 MB → 1508 MB RSS with 16 requests)
  — is fixed in `crates/ferrobase-api/src/files.rs` with PocketBase's
  singleflight + `PB_THUMBS_MAX_WORKERS` gate and four regression tests
  (post-fix 132 MB peak, one decode, all 16 clients served). ZIP-slip restore,
  path traversal, privilege checks, token revocation, CORS and secret
  redaction were probed live and held. No open high/critical issue.
- **Backup/restore and DR drill** ([audit/backup-restore.md](audit/backup-restore.md)):
  72/72 checks pass with `tools/drills/backup-restore.mjs` — clean-directory and
  API restore with byte-identical files, 25/25 records, schema/settings/auth
  parity, RTO 0.50 s (clean dir) / 1.32 s (API) for 232 KB; kill -9 WAL
  recovery, SQLite lock contention, truncated archive (no partial swap), S3 and
  SMTP outages, and a 1-minute cron backup (RPO ≤ 60 s) all observed.
- **Soak harness** ([audit/soak.md](audit/soak.md)): `tools/soak/soak.mjs` and
  the `run-72h.mjs` launcher, resumable with JSONL metrics and acceptance
  gates. Smoke run: 7,674 requests, 0 errors, p95 2 ms, realtime 9,024/9,024,
  records 24 = API = SQLite, backup verified, RSS +0.40 %, fd −1 — PASS. The
  72-hour run itself is pending a dedicated host; the runbook and thresholds
  are recorded.
- **Rust dependency licenses** ([RUST_DEPENDENCIES.md](RUST_DEPENDENCIES.md)):
  406 registry crates, 262 deduplicated license texts, policy PASS (permissive
  families only; `r-efi`'s LGPL branch unused). `--check` gates drift and
  copyleft/unlicensed crates; the bundle ships in release tarballs and the
  Docker image.
- **SDK package name**: decision is to use the upstream `pocketbase` package,
  not an unpublished `ferrobase` one. The dashboard JS/Dart samples were
  restored through `tools/brand-ui.mjs`'s SDK exemption, `website/`, README and
  docs agree, and `tools/check-sdk-package.mjs` plus a CI job forbid the
  unpublished name in examples.
- Tooling note: the repository moved from Python `scripts/`/`site/` to
  Node.js `tools/` and the SvelteKit `website/` in the same window; the
  commands above use the Node paths.

## 2026-12-01 — JS migration decided: not doing

- Product decision recorded in [ADR 0005](adr/0005-no-js-migrations.md):
  Ferrobase ships no JavaScript migration execution **and no JS→Rust migration
  runner or port tool**; only new projects are adopted as-is. A project whose
  schema lives only in `pb_migrations/*.js` runs PocketBase once for that step,
  then keeps the schema as compiled Rust migrations.
- No code change was needed: the CLI already fails with exit 1 and names every
  offending file (`crates/ferrobase-cli/src/migrate.rs`, covered by
  `crates/ferrobase-cli/tests/ops_compat_cli.rs`). This closes the open item as
  a documentation/product-scope decision.
- Updated [todo.md](todo.md) (dropped from the P0 required list, spelled out as
  an explicit P2 exclusion, open-decisions list reduced), README,
  [production.md](production.md) and the generated site (homepage bullet,
  how-to-use, rust-migrations and going-to-production pages).

## 2026-12-01 — Restore stages before quiescing (REPORT.md B1/B2)

- B1 (HIGH, availability): a failed S3 download during
  `POST /api/backups/{key}/restore` used to quiesce the database pools first
  and then re-exec to recover, dropping the listener and any in-flight
  requests (and leaving the server down if the restart itself failed). Restore
  is now split into a non-destructive `stage_restore_reserved` (bounded
  `GET Object`, extraction, `data.db` validation in
  `.pb_temp_to_delete`) and a `commit_staged_restore` swap that runs only
  after `quiesce_for_restore`. Download/extraction/invalid-zip failures answer
  `204` (async, unchanged), log `Failed to restore backup` with the driver
  error, keep the database pools open and do **not** re-exec; the success
  path still swaps and re-execs exactly as before.
- B2 (LOW): S3 per-object failures now carry Go's `[key: <object>]` prefix
  (`blob.Bucket.wrapError`) for `read`/`read_to_writer`/`attributes`/
  `exists`/`delete`, and `delete_prefix` wraps each object delete (settings
  `test/s3` delete errors and restore logs now match Go). List-level failures
  stay unwrapped, like Go.
- Tests: new API regressions assert S3 `GET` `500` → `204`, captured log
  `[key: …]` prefix, no restart handler call, open database pools, healthy
  `/api/health` + `/api/backups`, old data intact and no scratch leftovers;
  invalid local zip takes the same no-restart path. `ferrobase-jobs` covers
  stage-does-not-touch-live-data, uncommitted-stage cleanup and staging
  failure cleanup; `ferrobase-files` covers the key prefix on every
  per-object S3 error.
- Verification: `cargo test -p ferrobase-api -p ferrobase-jobs`,
  `cargo test -p ferrobase-files`, `cargo fmt --all --check`, differential
  272/272.

## 2026-11-30 — M0 baseline

- Rust workspace (12 crates), bootstrap, SQLite bootstrap schema, typed hooks.
- `/api/health`, 404 and CORS responses byte-identical to PocketBase v0.42.3.
- Compat matrix generator + generated checklists (199 App methods, 88 hooks,
  58 routes, 14 field types).
- Verification: `cargo test --workspace` green; Go oracle diff; commit `db973d1`.

## 2026-11-30 — M1 foundation

- `ferrobase-db`: serialized writer + read pool, transactions, `MigrationsRunner`
  with `_migrations` bookkeeping and rollback tests.
- `ferrobase-core`: PocketBase-shaped `Settings` (9 top-level keys) with
  defaults captured from a real v0.42.3 instance; `_params` load/create/save;
  `App` holds an `ArcSwap` snapshot.
- `ferrobase-api`: admin UI mounted at `/_/`; production uses PocketBase cache
  policy, `--dev` uses development cache policy.
- Verification: core 10 tests, db 3 tests, api 7 tests, UI 17 integration tests;
  `/_/`, `/_`, `/_/index.html` and an asset compared against Go.
- Commit `65148ae`.

## Open items

- `Accept-Ranges`/`Range`/`ETag` for UI assets (M5).
- Collections/system tables + settings/collections API (M1 wave 2).
- 8 lane reports: filter, schema, auth, realtime, files, jobs, UI (done),
  differential harness.

## 2026-11-30 — Lane 3 (auth) + Lane 8 (harness)

- Auth primitives: HS256 JWT with PocketBase's exact 5 token types/claims, bcrypt
  `$2a$10$`, OTP/MFA, 32 OAuth2 providers, PKCE/state, file tokens. Go
  cross-checks: Rust hash verifies in Go bcrypt; Rust JWT parses in PocketBase.
  84 tests pass; clippy clean. Commit `6352508`.
- Differential harness: `./scripts/compat/oracle.sh` builds/starts Go + Rust on
  isolated dirs, compares 7 cases, supports goldens/xfail/offline mode.
- Integration fix: unsupported methods (e.g. `POST /api/health`) now return
  PocketBase's 404 envelope instead of axum's 405 + `Allow`; the xfail marker was
  removed and the harness reports **7/7 pass**. Commit `273b695`.

## 2026-11-30 — Lane 4 (realtime)

- `ferrobase-realtime`: broker/client/subscriptions, 40-char CSPRNG ids,
  prefix fan-out, `PB_CONNECT`, Go-exact SSE framing, 5m/30m sessions,
  subscribe-form validation, optional axum SSE adapter.
- Verification: 72 unit + 6 integration + 3 doctests pass; clippy clean.
- Commit `$(git rev-parse --short HEAD)`.

## 2026-11-30 — Lane 2 (schema) + Lane 5 (files) + Lane 1 (filter)

- Schema: all 14 field types, Go-exact DDL sync/add/drop/rename/index,
  flattened API vs DB JSON, validation helpers. 71 tests; commit `e2ad2e1`.
- Files: Go-compatible names/MIME/thumbs/atomic local storage/.attrs sidecars,
  file-token traits, async wrapper. 64 tests + Go bidirectional interop;
  commit `0cb10c9`.
- Filter: fexpr lexer/parser/AST/macros and `Resolver`-driven SQL compiler
  with params/joins. 29 tests; commit `$(git rev-parse --short HEAD)`.

## 2026-11-30 — Lane 6 (jobs) + M1 system bootstrap/realtime

- Jobs: 5-field cron with PocketBase AND semantics, backup zip/VACUUM INTO/
  restore, SMTP mailer, `_logs` store/retention. 108 tests; commit `b866362`.
- System bootstrap: six bootstrap collections parsed from a real v0.42.3
  instance, all tables/indexes created through `ferrobase-schema`; `_collections`
  JSON (fields/indexes/rules/options) compares equal to Go after dropping
  timestamps. 9 tables, `_superusers`/`users` columns match Go order.
- Realtime endpoints: `GET /api/realtime` SSE headers/PB_CONNECT frame and
  `POST /api/realtime` 204/400/404 envelopes match Go; valid subscribe tested
  with a live SSE client. Commit `9c3998c`.
- Full workspace tests pass.

## 2026-11-30 — M1 superuser auth, settings and collections

- Global auth middleware matches PocketBase precedence: invalid token on public
  routes → 401 generic; on protected routes → route-specific 401; non-superuser
  → 403.
- `GET/PATCH /api/settings`: byte-identical guest/invalid errors and settings
  JSON (including secret redaction); partial PATCH merges and persists.
- `/api/collections` list/view/create/update/delete/truncate: superuser only;
  list envelope and all six system collections compare equal to Go (timestamps
  excluded); create/update/delete of a test collection works on both.
- Per-instance auth token secrets are generated on fresh bootstrap instead of
  reusing fixture secrets.
- Commits `1d4779a` (auth/settings) and `7f7456b` (collections).

## 2026-11-30 — M2 records CRUD (basic)

- `/api/collections/{collection}/records` list/create and `/{id}`
  view/update/delete; page/perPage, sort, filter DSL, list/view/update/delete
  rules, superuser bypass, schema value validation, generated ids and
  autodate timestamps.
- Live Go/Rust comparison: create/view/patch/filter/sort/delete envelopes and
  field values matched; guest `users` list returned the same empty envelope;
  list items now include `collectionId`/`collectionName` like PocketBase.
- Full workspace tests pass.
- Known gaps: relation expand, `@request.body` rules, unique/relation checks,
  create/update rule nuances, file fields (next).

## 2026-11-30 — M3 password auth, refresh, methods and superuser CLI

- `POST /api/collections/{collection}/auth-with-password` (email/username
  identity fields, bcrypt verification, validation and generic failure
  messages), `POST /auth-refresh` (refreshable claim, same-collection guard)
  and `GET /auth-methods`.
- Auth response is `{token, record}`; `password`/`tokenKey` are never exposed in
  record JSON.
- `ferrobase superuser create|update|upsert|delete` CLI with PocketBase-style
  bcrypt hashes, 15-char ids and 50-char token keys.
- Live Go/Rust comparison on fresh data dirs: `auth-methods` **deep equal** for
  `_superusers` and `users`; login/refresh/error envelopes and record keys
  equal; only the JWT header key order differs (`alg`/`typ`), which is not
  semantically significant.

## 2026-11-30 — M4 file serving and file tokens

- `POST /api/files/token` issues PocketBase-compatible short-lived `file` JWTs
  (`type=file`, record id/collectionId, default 180s).
- `GET/HEAD /api/files/{collection}/{record}/{filename}` resolves the record
  file field, serves storage bytes with PocketBase checks/content-type/
  disposition/cache-control/CSP headers (including the missing `X-Frame-Options`
  for served files), supports `?download`, and enforces `protected` file fields
  through a file token.
- Fixed `Field` parsing to flatten nested `{"options": {...}}` input, matching
  the flat PocketBase field JSON and making `protected`/`thumbs`/`mimeTypes`
  effective for collections created through the API.
- Live test: unprotected text file `200` with correct headers; missing file
  `404 {"message":"File not found."}`; protected field without a token `403`
  (changed to Go's generic `404` by the conditional-responses pass below).

## 2026-11-30 — file conditional responses (M4)

- `GET/HEAD /api/files/{collection}/{record}/{filename}` now reproduces Go's
  `http.ServeContent` contract end to end: `Last-Modified` from the served
  file's mtime (thumbnail mtime for `?thumb=`), `Accept-Ranges`, `Range`
  (`206`, suffix/open ranges, `multipart/byteranges`, Go's `416` error shape),
  `If-Range`, `If-Match`/`If-Unmodified-Since` (`412`), `If-None-Match` /
  `If-Modified-Since` (bodyless `304` keeping `Last-Modified`, `Cache-Control`,
  `Content-Disposition` and the CSP while dropping `Content-Type` /
  `Content-Length`), and `HEAD` with full metadata but no body. Stored files
  never emit an `ETag`, matching PocketBase.
- `?thumb=` now goes through `Storage::ensure_thumb` + `read_thumb` so the
  lazily stored thumbnail's own sidecar/mtime is served (and its
  `100x100_<name>` filename is used in `Content-Disposition`), instead of
  serving in-memory bytes with the original file's mtime.
- Protected files now answer the generic `404` (Go's `CanAccessRecord`
  failure), not `403`, and the token is verified against the record's
  `tokenKey` read directly (`row_to_record` redacts that hidden field, so the
  previous record-map lookup always failed).
- Verified with a live differential run against the Go v0.42.3 oracle sharing
  the same `pb_data`/storage bytes: **37/37** conditional/range/thumbnail/
  unauthorized cases match on status and headers (only the HTTP/1.1 `416`
  reason phrase differs: hyper's "Range Not Satisfiable" vs Go's "Requested
  Range Not Satisfiable").
- Known gaps: protected files still require a file token even when the
  collection's `viewRule` would grant access (Go evaluates the view rule);
  missing-record/field 404 bodies keep Ferrobase's "File not found." message.

## 2026-11-30 — relations: record `expand`

- List/view/create/update accept `?expand=field` (comma separated, one level and
  nested `rel.sub`): relation ids are replaced by the expanded record(s) under
  `expand`, with `collectionId`/`collectionName` on each child.
- Verified with `authors` ← `posts2.author`: view and list both return the
  PocketBase-shaped `expand.author` object while keeping the raw relation id.
- Known gap at the time: expanded records were not yet filtered by their view rules (fixed in the "expand view rules and nesting" entry below).

## 2026-11-30 — collections meta scaffolds

- `GET /api/collections/meta/scaffolds` (superuser) returns the base/auth/view
  default collection templates used by the dashboard's "New collection" flow.
- Compared to Go: all keys and fields match; auth default indexes differ only
  by their random suffix (functional parity). Email field defaults now use `[]`
  for `exceptDomains`/`onlyDomains`, matching PocketBase's scaffolds.

## 2026-11-30 — auth collection record create/update

- Creating/updating records in `auth` collections now generates a 50-char
  `tokenKey` and bcrypt-hashes `password` (empty update keeps the old hash);
  `passwordConfirm` is discarded. `password`/`tokenKey` stay hidden in JSON.
- Live Go/Rust comparison: create `users` record → `200` with same visible
  fields; `auth-with-password` login for the newly created user succeeds on both.

## 2026-11-30 — record constraint validation

- Before insert/update, unique single-column indexes are pre-checked and
  reported as `validation_not_unique` on the offending field; relation values
  are checked against the target collection and reported as
  `validation_invalid_relation`.
- Go/Rust comparison for a duplicate `users.email`: identical `400` body with
  `data.email.code = validation_not_unique` and `"Value must be unique."`.
- Auth record create now also generates `tokenKey` and hashes `password`
  (creates and updates), so records created through the API can log in.

## 2026-11-30 — multipart record uploads and HTTP range serving

- `POST/PATCH /api/collections/{collection}/records` accept
  `multipart/form-data`: text parts are coerced using the target field type
  (number/bool/json/multi-select) and file parts are stored through
  `ferrobase-files` with the field's `maxSize`/`mimeTypes`; stored names are
  written back to the record. Failed validation/DB writes remove the new files.
- File serving now handles `Range` (`206` + correct `Content-Range`), `HEAD`,
  `Last-Modified`, `If-Modified-Since` (`304`) and advertises `Accept-Ranges`.
- Verified: multipart create/update of `docs.attachment` saves and serves the
  file; `Range: bytes=0-4` returns `206` with `Content-Range: bytes 0-4/15`.

## 2026-11-30 — realtime record broadcasts

- `GET /api/realtime` now binds the connection's auth record (id, collection,
  superuser flag) to the realtime client; `POST /api/realtime` passes the same
  auth to the broker, so switching subscriptions with a different auth matches
  PocketBase's `403` "authorization don't match" behavior.
- Record create/update/delete broadcast `{"record":...,"action":...}` to matching
  exact/wildcard/deprecated topics, gated by the collection view rule per client
  (superusers bypass; anonymous clients only get public rules for the specific
  record).
- Verified live: superuser SSE receives `posts2/*` create; anonymous SSE
  receives `pubnotes/*` create for `viewRule=""`; anonymous SSE gets no event for
  a private `viewRule=null` collection.
- Known gaps at the time: wildcard subscriptions were filtered with the view
  rule (not list rule); `?filter=`/`?expand=`/`?fields=` subscription options
  were not applied. Both are fixed in the "realtime subscription options" entry
  below.

## 2026-11-30 — file lifecycle cleanup

- Updating a record deletes file blobs that are no longer referenced by the new
  field values; deleting a record removes its whole storage directory; deleting
  a collection removes its storage prefix.
- Verified on `docs.attachment`: replacing the file removes the previous blob;
  deleting the record removes the record directory.

## 2026-11-30 — logs, crons and backups endpoints

- `GET /api/logs`, `/api/logs/{id}`, `/api/logs/stats`, `DELETE /api/logs`
  (superuser) backed by `pb_data/auxiliary.db` through `ferrobase-jobs::logs`;
  list envelope, stats dates and truncate verified against a manually inserted
  warning row.
- `GET /api/crons` returns PocketBase's four default cron entries.
- `GET/POST /api/backups`, `GET/DELETE /api/backups/{key}` use
  `ferrobase-jobs::backup::BackupManager`; create/list/download/delete verified
  (zip snapshot of `data.db`).
- No request-log writer or scheduler loop yet; the read APIs operate on whatever
  rows/archives exist.

## 2026-11-30 — auth response expansion and provider metadata

- `auth-with-password` / `auth-refresh` honor `?expand=rel` on the returned
  auth record.
- `GET /api/collections/meta/oauth2-providers` returns the full 32-provider
  metadata list (name/displayName/SVG logo) byte-for-byte equal to Go; guest
  gets PocketBase's `401`.

## 2026-11-30 — byte-identical HS256 JWT headers

- JWT signing now writes `{"alg":"HS256","typ":"JWT"}` in Go's key order instead
  of jsonwebtoken's `typ,alg` order, making emitted tokens byte-identical to
  PocketBase while remaining verify-compatible.

## 2026-11-30 — view collections

- Creating/updating `type=view` collections now materializes fields from
  `viewQuery` before creating the SQLite view; the API response returns the
  stored field list. View collection delete drops the `VIEW` and row; records
  list/read through the view works.
- Verified: `SELECT id, email FROM users` view returned both users and was
  deleted with `204`.

## 2026-11-30 — superuser impersonation

- `POST /api/collections/{collection}/impersonate/{id}` (superuser) issues a
  non-refreshable static auth token with optional `duration` (falling back to
  the collection auth duration) and returns `{token,record}`; `auth-refresh`
  keeps the static token unchanged.

## 2026-11-30 — differential-test regressions fixed

- Superusers now bypass record `listRule` / `viewRule` / `updateRule` /
  `deleteRule` (previously rules were still applied after the superuser check).
- Invalid/expired tokens on mutating requests are rejected before the handler,
  so a 401 can no longer leave a persisted record behind; public GET routes keep
  their route-specific 401 behavior.
- `text/*` file downloads now include `; charset=utf-8` like Go's
  `mime.TypeByExtension`.

## 2026-11-30 — differential suite green

- Merged the expanded differential harness: 16 cases covering health/CORS,
  auth-methods, password login, relation expand, multipart upload + file serve,
  duplicate email validation, and record errors.
- Removed the `text/plain; charset=utf-8` xfail after the MIME fix.
- `./scripts/compat/oracle.sh` → **16 passed, 0 failed, 0 xfail** against
  PocketBase Go on fresh data dirs.

## 2026-11-30 — collections import + dry-run-view

- `PUT /api/collections/import` (superuser) upserts by id/name, supports
  `deleteMissing` while preserving system collections, saves views last, and
  returns Go's `204 No Content`.
- `POST /api/collections/meta/dry-run-view` normalizes the query, infers fields
  (including `id` relation/cast and `count`/`total`/`cast` heuristics), executes
  `LIMIT 10`, and returns `{fields, sample}` with Go's validation messages.
- `delete_table` now also drops view collections, so `deleteMissing` can remove
  imported views; sparse field JSON falls back to PocketBase zero values.
- Verified: 58 `ferrobase-api` tests, workspace tests green, differential
  `./scripts/compat/oracle.sh` **16/16 pass**, live dry-run on the users view.

## 2026-11-30 — superuser health fields

- `GET /api/health` now returns `{canBackup, realIP, possibleProxyHeader}` for
  superuser tokens (guest data stays `{}`), matching Go's healthCheck; realIP
  uses trusted-proxy headers then peer address.

## 2026-11-30 — backup upload & superuser health

- `POST /api/backups/upload` accepts a multipart zip (`backup`/`file` field),
  stores it under `pb_data/backups`, and returns `204`; verified upload then
  list.
- `GET /api/health` now emits `canBackup` / `realIP` / `possibleProxyHeader`
  for superusers, matching Go.

## 2026-11-30 — MFA password auth flow

- Implemented PocketBase v0.42.3's MFA state machine (`apis/record_helpers.go`
  `checkMFA`) in the new `ferrobase-api::mfa_api` module: `mfa.enabled` +
  `mfa.rule` + `mfa.duration` decide whether the first factor creates a
  short-lived `_mfas` row and answers exactly `401 {"mfaId":"..."}`.
- Wired it into `auth-with-password` (method `password`) and `auth-with-otp`
  (method `otp`): a second factor must use a different method, is bound to the
  record/collection, is consumed on success, and is rejected with Go's exact
  messages for unknown/expired/mismatched/same-method ids. `mfaId` is accepted
  from the query string first, then the JSON body.
- `mfa.rule` is evaluated with the existing record rule compiler; evaluation
  failures fail closed with `400 Failed to authenticate.`.
- Verified: 10 new MFA tests (`mfa_api::tests`) cover disabled auth, the exact
  401 body/session row, valid OTP second factor, wrong code, query-string id,
  rule filtering, invalid rule, non-string id, expiry/binding/reuse, and
  auth-methods flags; all 67 `ferrobase-api` tests pass.
- Note: v0.42.3 has no `auth-with-mfa`/TOTP endpoint (TOTP is a Ferrobase-only
  primitive); the compatible flow is a second call to an existing auth method.

## 2026-11-30 — log filters + auth identity

- `GET /api/logs` and `/api/logs/stats` now honor the dashboard's common
  filters: `level`/`level>=`/`level<`/`level<=`, `message~`, `created>=/<=`,
  and `data.auth!='<collection>'`; stats applies the same filter.
- Request logs now record `data.auth` (collection name) and, when
  `logs.logAuthId` is enabled, `data.authId`; the logger layer runs after auth
  loading so the identity is available.
- Verified live: `level>=4` returns only error logs, `data.auth!='_superusers'`
  excludes superuser requests, stats totals match the filtered rows.

## 2026-11-30 — OAuth2 + MFA + Admin UI smoke

- Merged `lane/oauth2`: `GET|POST /api/oauth2-redirect` relay with realtime
  state/subscription/IP checks, `POST /api/collections/{c}/auth-with-oauth2`
  (PKCE, provider config, external-auth link/upsert, `{meta,record,token}`),
  and `/auth-methods` provider metadata. 31 OAuth2 tests; live disabled
  collection returns Go's `403` and redirect falls back to the dashboard.
- Merged `lane/mfa`: v0.42.3's flow is a `401 {"mfaId"}` first factor plus a
  second existing auth method; `_mfas` sessions are bound/consumed with Go's
  error messages.
- Merged `lane/ui`: Playwright logs into the real dashboard, opens collections,
  creates a collection, settings and logs; **7/7 pass** against a fresh dir.
- `ferrobase-api` now has 99 tests; workspace tests and Go differential
  **16/16** remain green.

## 2026-11-30 — auth email verification/reset

- Merged `lane/email`: request/confirm verification, request/confirm password
  reset, request/confirm email change. All confirm endpoints return Go's `204`
  (not `{token,record}`); tokens are JWT claims signed with the collection's
  per-type secrets and the record `tokenKey`.
- Verification sets `verified`; password reset re-hashes with the field cost and
  rotates `tokenKey`; email change validates the new address and rotates
  `tokenKey`. No SMTP: request handlers generate the token but do not send mail.
- Verified: 108 `ferrobase-api` tests, workspace green, Go differential
  **16/16**, live reset/verify/email-change guards.

## 2026-11-30 — realtime subscription options and rules

- `POST /api/realtime` now binds the body like Go's `BindBody`: empty body
  (`Content-Length: 0`) leaves the zero-value form, JSON field names match
  case-insensitively, `application/x-www-form-urlencoded`/`multipart/form-data`
  bind `clientId` + repeated `subscriptions`, and unsupported content types are
  a `400`.
- Broadcast access now follows Go's `subscriptionRuleMap`: exact
  `<collection>/<id>` topics (id or name) use the **view** rule while
  `<collection>/*` and the deprecated `<collection>` topic use the **list**
  rule; superusers bypass the rule, but never their own subscription filter.
- Per-subscription `?options={"query":{...}}` is applied: `filter` is compiled
  with the record filter compiler and AND-ed on the record row, `expand` runs
  before `fields` (a PocketBase picker port with `*`, nested paths and
  `:excerpt(...)`), and an invalid pick falls back to the unpicked record.
- Delete events are prepared (rule-checked/shaped) before the `DELETE` and sent
  only after it succeeds, mirroring Go's dry cache; the previous post-delete
  lookup could no longer match the record.
- 8 new record-broadcast tests (list rule allow/deny, filter exclusion,
  invalid/superuser-only filters, superuser bypass, client auth rules,
  expand/fields shaping, delete dry cache, and an end-to-end SSE test that POSTs
  a subscription with `filter`/`fields` and reads the framed event), plus
  form/picker tests. Required checks green:
  `cargo test -p ferrobase-api -p ferrobase-realtime`,
  `cargo check -p ferrobase-cli`, `cargo fmt --all --check`.
- Known remaining realtime gaps: `expand` does not yet enforce the target
  collection's view rule (Go's `expandFetch`); subscription filters cannot use
  relation joins or `@collection.*` (the shared filter compiler limitation);
  hidden schema fields / auth email visibility are not modeled in record
  serialization (so events always include every stored schema field);
  per-subscription `options.headers` are parsed but rule macros such as
  `@request.headers.x` are not bound yet.

## 2026-11-30 — M4 SMTP mailer and settings test endpoints

- `ferrobase-jobs::mailer`: kept the `lettre` (rustls) SMTP transport, extracted
  the shared message builder and added PocketBase's `sendmail -i -t` fallback
  (`App::mailer` selects SMTP when `settings.smtp.enabled`, otherwise sendmail).
  `App` also exposes a mailer override for tests/offline development.
- `POST /api/settings/test/email`: Go-compatible validation envelopes, all five
  templates (`verification`, `password-reset`, `email-change`, `otp`,
  `login-alert`), synthetic `__pb_test_*` record placeholders, real action
  tokens, layout rendering and 204/400 responses.
- `POST /api/settings/test/s3`: `filesystem` validation, Go's disabled-S3 raw
  error and a 3s TCP reachability probe. Signed upload/delete remains a gap
  (no S3 client in this build).
- `POST /api/settings/apple/generate-client-secret`: Go-compatible validation
  plus ES256 JWT signing with `kid`, `aud`, `sub`, `iss`, `iat` and `exp`.
- Verification: `cargo test -p ferrobase-api` (125 tests),
  `cargo test --workspace`, `cargo check -p ferrobase-cli`,
  `cargo fmt --all --check`.

## 2026-11-30 — batch API

- Implemented `POST /api/batch` (`ferrobase-api::batch`) against
  `apis/batch.go`: superuser-or-guest route (no auth middleware), the four
  record actions (`POST`/`PUT .../records`, `PATCH`/`DELETE .../records/{id}`),
  upsert probing, per-item `headers` (item `Authorization` ignored; base auth
  is inherited), `maxRequests`/`enabled` enforcement with Go's 403, body limit
  (413), indexed per-item validation errors (including ozzo length `params`),
  and the `data.requests.<index>.response` failure envelope.
- Items run sequentially inside one SQLite transaction via a new
  `ferrobase-db::TransactionScope` that routes `with_conn`/`with_write` through
  a dedicated `BEGIN IMMEDIATE` connection (task-local), then commits or rolls
  back; the first failure discards earlier creates/updates/deletes.
- Verified with a live Go v0.42.3 oracle: **22/22 differential scenarios
  match**, including disabled, max exceeded, invalid items, success arrays
  (200/204 + null body), rollback, guest/superuser rules, ignored item auth,
  upsert, body limit, missing collections and method-mismatch 404s.
- Boundaries: JSON request encoding only (Go also accepts
  `multipart/form-data` with `@jsonPayload` and `requests.N.file` uploads);
  no `OnBatchRequest` hook; per-item realtime broadcasts/file writes happen
  before the commit, so a rollback cannot retract them.
- Tests: 14 new batch tests, 122 `ferrobase-api` tests and 4 `ferrobase-db`
  tests green.

## 2026-11-30 — batch and SQL endpoints

- Merged `lane/batch`: `POST /api/batch` with Go's record-only action
  whitelist, per-item rules, `settings.batch` limits, one SQLite transaction
  (`TransactionScope`) and the `data.requests.<index>.response` failure
  envelope; 22/22 live Go scenarios matched.
- Merged `lane/sql`: superuser `POST /api/sql` returning Go's
  `{execTime, affectedRows, columns, rows}` shape (values stringified, Go float
  formatting, declared column types, 1000-row cap, write-vs-read execution and
  SQLite-tokenizer statement splitting); live `SELECT 1 AS n, NULL AS z`
  matches Go byte-for-byte.
- `ferrobase-api` now has **190 tests**; workspace and Go differential
  **16/16** remain green.

## 2026-11-30 — admin UI Range support

- `ferrobase-ui` now honors a single HTTP `Range` for embedded dashboard
  assets: `206` + `Content-Range`/`Accept-Ranges`, suffix/open ranges, and full
  `200` responses advertise `Accept-Ranges: bytes`. Verified
  `/_/libs/shablon/shablon.iife.js` with `bytes=0-9` → `206`, 10 bytes,
  `bytes 0-9/8007`.

## 2026-11-30 — record list `skipTotal`

- `GET .../records?skipTotal=1` now skips the COUNT query and returns Go's
  `totalItems: -1` / `totalPages: -1` while still returning the page items.

## 2026-11-30 — records `fields` projection

- List/view records honor `?fields=...` using the PocketBase picker port
  (`id,email`, nested `expand.*`, `:excerpt`); invalid fields return Go's
  generic `400 Something went wrong while processing your request.`.

## 2026-11-30 — auth email delivery

- New `ferrobase-api::record_mails` (port of `mails/record.go`): renders the
  collection templates (`verificationTemplate`, `resetPasswordTemplate`,
  `confirmEmailChangeTemplate`, `otp.emailTemplate`) with `{APP_NAME}`,
  `{APP_URL}`, `{TOKEN}`, `{OTP}`, `{OTP_ID}` and escaped `{RECORD:*}` values,
  wraps the body in PocketBase's layout and sends through `App::mailer()`
  (SMTP when enabled, sendmail fallback, or the test override).
- `request-verification`, `request-password-reset`, `request-email-change` and
  `request-otp` now deliver synchronously. `request-email-change` returns Go's
  exact `400 Failed to request email change.` transport failure envelope; the
  other three keep Go's background-send response contract (204 / 200) because
  Go itself only logs those failures, but state is still cleaned up: OTP rows
  are deleted on a failed send (Go's `Delete(otp)` path) and `sentTo` is stored
  after delivery.
- Unknown emails / already verified records still answer silently without
  sending. 9 new tests cover the four templates + tokens, the email-change
  failure envelope, unknown/verified skip paths, placeholder escaping, the
  emailed OTP code, OTP sentTo and OTP deletion on failure.
- Verification: `cargo test -p ferrobase-api` (199), `cargo check -p
  ferrobase-cli`, `cargo fmt --all --check`.
- Known gaps at that time: the 2 minute resend limiter (`app.Store()` keys) was
  still not implemented, and the `OnMailer*`/`OnRecord*Request*` hooks were not
  fired (both later landed; see the 2026-12-02 entries).

## 2026-11-30 — open real PocketBase data dirs

- `Settings::load` accepts `_params.value` as either TEXT or BLOB; PocketBase's
  Go SQLite driver writes the JSON column as a BLOB, which previously made
  `serve`/`superuser` fail on a real v0.42 `pb_data`. Added a BLOB round-trip
  test and booted Ferrobase successfully against a copy of a Go-created data
  directory (`/api/health` 200).

## 2026-11-30 — rate limits, cron jobs, auth mail and CLI migrate

- Merged `lane/rate`: fixed-window `settings.rateLimits` middleware with Go's
  rule matching, route tags, trusted-proxy/excluded IP handling and exact
  `429 {"status":429,"message":"Too Many Requests.","data":{}}` (no
  `Retry-After`, matching Go). Live test: custom 1-request rule → second
  `/api/health` returns 429.
- Merged `lane/cron`: `App` owns a scheduler with the four default jobs
  (`__pbDBOptimize__`, `__pbMFACleanup__`, `__pbOTPCleanup__`,
  `__pbLogsCleanup__`), `GET /api/crons` is dynamic, `POST /api/crons/{id}`
  returns 204/Go 404, and `serve` starts/stops the ticker. Live: four jobs
  listed, OTP cleanup run 204, unknown id 404.
- Merged `lane/mail`: auth verification/reset/email-change requests and OTP
  now send rendered PocketBase templates through `App::mailer()` (SMTP or
  sendmail fallback), with the Go 400 envelope only for email-change failures.
- Merged `lane/cli`: `migrate up/down/history/create`, global `--dir`.
- Fixed a real drop-in blocker: PocketBase stores `_params.value` as a BLOB,
  which previously broke `Settings::load`; Ferrobase now boots against a copy
  of a Go v0.42.3 `pb_data` (health 200). `ferrobase-api` is at **218 tests**;
  workspace green; differential **16/16**.

## 2026-11-30 — auth email resend limiter

- New `ferrobase-core::store::ExpiringStore`, owned by `App::store()` (the
  counterpart of Go's `app.Store()`): per-key deadlines, lazy expiry and a
  sweep on insert so the map cannot grow without bound. 6 unit tests.
- `request-verification` and `request-password-reset` now implement
  PocketBase's 2 minute limiter with Go's exact keys
  (`@limitVerificationEmail_<collectionId><recordId>` and
  `@limitPasswordResetEmail_<collectionId><recordId>`). A request inside the
  window still answers the same empty `204` but generates and sends no new
  token, so the first emailed token remains the valid one.
- Failure semantics match Go v0.42.3: verification arms the window even when
  delivery fails (`Store().Set` runs after the logged error); password reset
  arms it only after a successful send because Go returns early on failure.
  Unknown emails and already verified records still answer silently and arm
  nothing.
- 7 new API tests cover the two minute window, expiry (short test TTL),
  per-record isolation, Go key names and both failed-send paths.
- Verification: `cargo test -p ferrobase-api` (225), `cargo test -p
  ferrobase-core` (27), `cargo check -p ferrobase-cli`, `cargo fmt --all
  --check`.
- Known gaps at that time: delivery is synchronous here, so the key is armed
  before the response (Go sets it from the background goroutine after sending,
  which lets two concurrent requests both send); `OnMailer*`/`OnRecord*Request*`
  hooks were not fired (both later landed; see the 2026-12-02 entries) and the
  OTP resend limiter remained unimplemented.

## 2026-11-30 — superuser IP whitelist enforced

- `settings.superuserIPs` is now enforced by the auth middleware for every
  authenticated superuser request (empty list = unrestricted; exact IP/CIDR
  match otherwise), mirroring Go's `superuserIPsWhitelist`. Password login for
  `_superusers` is also rejected on a non-whitelisted IP.
- Live verification: superuser `GET /api/collections` 200 before setting
  `superuserIPs=["10.0.0.0"]`, `403 {"data":{},"message":"","status":403}`
  afterwards.

## 2026-11-30 — M4 batch multipart requests

- `POST /api/batch` now binds `multipart/form-data` like `apis/batch.go`:
  regular batch data as serialized json under `@jsonPayload`; file parts under
  `requests.N.field` and `requests[N].field` are attached to the matching item
  body (out-of-range indexes ignored, exactly like `extractPrefixedFiles`).
- Each item is re-encoded as Go's `multipartDataFromInternalRequest` does:
  regular body fields become a serialized `@jsonPayload` part and uploads
  become file parts, so the existing record create/update handler performs all
  file-field validation, storage, cleanup and realtime work. `records.rs`
  multipart binding also honors `@jsonPayload` now (it previously only used the
  per-field heuristics), matching `router.UnmarshalRequestData`.
- Go parity details: malformed `@jsonPayload`/multipart bodies return Go's
  `400 Failed to read the submitted batch data.`; validation stays under
  `Invalid batch request data.` with indexed field errors; upload names are
  normalized once while reading the outer form (Go's
  `NewFileFromMultipart`), so the stored name carries the same double suffix
  shape as Go.
- Beyond Go's binder, plain `requests.N.method`/`.url`/`.headers`/`.body`
  values overlay a payload-declared item (the documented format remains
  `@jsonPayload`; Go's struct binder ignores those keys).
- Verification: `cargo test -p ferrobase-api` (226 tests, 8 new batch
  multipart tests: create/update success arrays with stored/served files,
  invalid payload, indexed validation, max requests, body limit, item
  headers/auth, scalar overlay), `cargo check -p ferrobase-cli`, `cargo fmt --all --check`, and a
  live Go differential run — 4 new `batch.multipart_*` cases (create with file
  uploads, file serving, invalid payload, max requests) all match, taking the
  full differential suite to **20/20**.
- Boundaries: `application/x-www-form-urlencoded` batch bodies, the
  `OnBatchRequest` hook, and deferring realtime broadcasts/file writes until
  the transaction commits remain unimplemented.

## 2026-11-30 — M5 S3 object storage and signed test

- `ferrobase-files::s3`: new S3-compatible client written from scratch (no AWS
  SDK), using `hmac` + `sha2` for AWS Signature V4. It ports Go's
  `tools/filesystem/internal/s3blob/s3` behaviour: AWS `UriEncode` for paths and
  query values, `host` + `content-type` + `x-amz-*` as the only signed headers,
  `x-amz-content-sha256: UNSIGNED-PAYLOAD`, `Accept-Encoding: identity`, and
  Go's `ResponseError` text (`"<status> <Code>: <Message>\n(RAW: ...)"`).
  Supported requests: `PUT Object`, `GET Object`, `HEAD Object`,
  `DELETE Object`, `CopyObject`, paginated `ListObjectsV2`, and the
  list-then-delete `DeletePrefix`. Endpoints can be path-style
  (`forcePathStyle`) or virtual-hosted, with or without a scheme, and an empty
  endpoint falls back to `https://s3.<region>.amazonaws.com`. Optional
  `x-amz-checksum-sha256` / `Content-MD5` headers are supported on PUT.
- `S3ObjectStore` is no longer a skeleton: it implements every `ObjectStore`
  method (exists/attributes/read/write/delete/delete_prefix/list/copy) with the
  same key validation as the local store. It escapes/unescapes `x-amz-meta-*`
  exactly like Go's `s3blob` driver (`HexEscape(url.PathEscape(...))` for keys,
  `url.PathEscape` for values), so `original-filename` metadata is readable in
  both directions. The blocking trait methods drive the async client on a
  dedicated shared Tokio runtime, which is safe from plain threads and from
  inside an axum handler (no nested `block_on`/runtime drop). S3 `DELETE` is
  treated as idempotent, unlike the local store.
- `POST /api/settings/test/s3` now performs Go's real probe for both
  `filesystem: "storage"` and `"backups"`: a signed `PUT` of `test` to
  `pb_settings_test_<5>/test.txt` (`text/plain; charset=utf-8`) followed by
  `DeletePrefix` (signed list + delete). Success is `204`; failures keep Go's
  envelope (`400`, `"Failed to test the S3 filesystem. Raw error: \n..."`) with
  `"failed to initialize the S3 filesystem: ..."`, `"failed to upload a test
  file: ..."` or `"failed to delete a test file: ..."` prefixes. The
  disabled/validation paths are unchanged.
- Tests (no network/AWS required): a local mock S3 HTTP server verifies the
  independently recomputed SigV4 signature, signed-header set, AWS-encoded
  path/query, body, content type, `x-amz-meta-*`, checksum header, pagination
  continuation token, 404 normalization and Go-style error text; a stateful
  in-memory mock exercises the full `ObjectStore` round trip through the
  blocking bridge. Two fixed reference vectors pin the signer: the AWS
  `get-vanilla` example and a request captured from PocketBase/Go's own
  `s3.S3.SignAndSend` (`20150830T123600Z`, `us-east-1`, service `s3`).
- Verification: `cargo test -p ferrobase-files` (63 unit + 17 integration),
  `cargo test -p ferrobase-api` (221), `cargo check -p ferrobase-cli`,
  `cargo fmt --all --check`.
- Remaining wiring at that point (now done, see the next entry): the API still
  opened local storage unconditionally at
  `crates/ferrobase-api/src/records.rs:1232,1249,1901,1960`,
  `crates/ferrobase-api/src/files.rs:141` and
  `crates/ferrobase-api/src/collections.rs:236`. To enable
  `settings.s3.enabled` for record files: build
  `ferrobase_files::S3ObjectStore::new(config)` (map
  `ferrobase_core::S3Config` → `ferrobase_files::S3Config`) and wrap it with
  `Storage::with_object_store(Arc::new(store))` in one helper, cache that
  `Storage` per settings snapshot (a new client per request would recreate the
  connection pool), invalidate the cache from `App::save_settings`, run the
  synchronous calls through `AsyncStorage`/`spawn_blocking` in the handlers,
  and keep the local store as the fallback when `enabled == false`. The backups
  S3 target is only exercised by the test endpoint; the backup writer is not
  wired. Multipart uploads (>5MB in Go switches at ~6MB) are not implemented —
  every PUT is a single request. CopyObject does not inspect the 200 response
  body for embedded `<Error>` (rare provider behaviour), and there are no
  automatic retries/backoff.

## 2026-11-30 — relations: expand view rules and nesting

- Record `?expand=` now enforces the target collection's `viewRule` before
  returning expanded records, matching Go's `expandFetch`
  (`apis/record_helpers.go`): superusers bypass; a `nil` rule omits the
  expansion unless the auth record is a superuser; an empty rule is public;
  a filter rule is compiled with the target collection and AND-ed into the id
  lookup. Rules run with `@request.context = "expand"`.
- Expansion specs are normalized like Go's `normalizeExpands` (strip spaces and
  edge dots, merge self-containing paths, de-duplicate) and support nested
  `author.profile` / `comments.user` paths up to Go's `maxNestedRels` (6),
  which also bounds self-referencing relation chains. Re-expanding the same
  relation from different paths merges nested branches (`a.b` + `a.c`) instead
  of overwriting them.
- Realtime subscription `?expand=` uses the same enforcement with the
  subscription client's auth, so a non-superuser is never sent an expanded
  record they could not view (nil rules included); the HTTP record endpoints
  and the auth response expansions pass the request/authenticated record.
- Tests: view-rule allow/deny, auth-dependent rule, nil-rule superuser-only,
  superuser bypass, `@request.context`, two-level single/multi expansion,
  `a,a.b` normalization, depth cap/cycle termination, realtime allow/deny plus
  superuser bypass, and end-to-end guest/superuser HTTP list+view.
- Known gaps: target rules that need relation joins
  (`@request.collection...` / dotted relation paths) and auth fields beyond
  `id`/`collectionId` are not resolvable by the current filter resolver, so
  such expansions are omitted (fail-closed); indirect `_via_` expands and
  Go's `autoResolveRecordsFlags` (hidden fields/email visibility for
  superusers) are still unimplemented.

## 2026-11-30 — missing collection response parity

- `/api/collections/{unknown}/records` now returns Go's
  `404 {"data":{},"message":"Missing collection context.","status":404}` instead
  of the generic "requested resource wasn't found" envelope.

## 2026-11-30 — M3 filter relation joins (`lane/rtfilter`)

- `ferrobase-filter` gained relation-path rendering: a resolver can attach a
  `RelationPath` to a resolved field and the renderer emits a correlated
  `LEFT JOIN` product with `EXISTS`/`NOT EXISTS` guards, reproducing
  PocketBase's `core.RecordFieldResolver` semantics (`?` matches any related
  value, every other operator requires all of them, empty relations compare via
  their `NULL`-extended row) without joining the caller's query or producing
  duplicate rows. Resolvers can also supply the guarded JSON-array expression
  used by `:length`/`:each`.
- `ferrobase-schema::filter` is the schema-aware resolver used by all records
  rules, `?filter=` lists/views and realtime subscription filters: dotted
  relation paths, multi-hop paths, back relations
  (`<collection>_via_<field>`), `@collection.<name>[:alias]`, `@request.auth.*`
  relation paths and JSON/geoPoint sub-paths (`JSON_EXTRACT` with Go's
  primitive fallback). Invalid paths, unknown collections, non-relation
  traversals and paths deeper than Go's 6 nested relations are rejected.
- Records list/view now compile rules and filters through that resolver, so
  relation joins work in `listRule`/`viewRule`, client filters and realtime
  subscription filters automatically; a non-superuser client filter referencing
  `@collection.`/`@request.` now returns Go's
  `403 Only superusers can filter by …` before compilation.
- Verification: relation semantics are compared against a live PocketBase
  v0.42.3 oracle (forward/multi-hop/back/`@collection`/auth rules with the same
  fixture) and baked into `crates/ferrobase-schema/tests/filter_relations.rs`
  (8 DB-backed tests, 40+ filters); `crates/ferrobase-filter/tests/relations.rs`
  pins the SQL contract; API tests cover list-rule, client-filter and realtime
  subscription joins. `cargo test -p ferrobase-schema -p ferrobase-api`,
  `cargo check -p ferrobase-cli`, `cargo fmt --all --check` are green; the
  differential harness case `80_filter_relation_joins.json` matches the Go
  oracle.
- Known gaps: joined collections' own `listRule`/hidden fields are not
  enforced, `@request.body.*`/time macros other than `@now` are unresolved,
  and `:each` keeps the crate's any-value semantics. Commit `$(git rev-parse --short HEAD)`.


  `crates/ferrobase-api/src/collections.rs:236`. The backups S3 target is only
  exercised by the test endpoint; the backup writer is not wired. Multipart
  uploads (>5MB in Go switches at ~6MB) are not implemented — every PUT is a
  single request. CopyObject does not inspect the 200 response body for embedded
  `<Error>` (rare provider behaviour), and there are no automatic
  retries/backoff.

## 2026-11-30 — S3 record-file wiring

- `App::storage()` / `App::async_storage()` mirror PocketBase's
  `App.NewFilesystem()`: local storage at `<data_dir>/storage` unless
  `settings.s3.enabled`, in which case the core `S3Config` is mapped to
  `ferrobase_files::S3Config`, `S3ObjectStore::new` is wrapped with
  `Storage::with_object_store`, and invalid configurations fail the call
  (surfaced as `500 Failed to save file.` on upload, `404` on download) instead
  of silently writing locally. The built `Storage` is cached together with the
  settings snapshot `Arc`: `App::save_settings`/`reload_settings`/`bootstrap`
  drop the cache, and the `Arc::ptr_eq` check makes a stale store impossible to
  reuse, so the S3 connection pool survives requests but a settings toggle takes
  effect immediately.
- Every record-file handler now goes through the helper and awaits it via
  `AsyncStorage` (`spawn_blocking`): record create/update/delete and
  `apply_uploads`/cleanup (`records.rs`), file download and thumbnails
  (`files.rs`), collection delete (`collections.rs`) and the OAuth2 avatar
  store/cleanup (`oauth2_api.rs`).
- Thumbnails match Go's `createThumb`: the lazily generated thumb is written to
  the *same* filesystem as the original (S3 included) under
  `thumbs_<filename>/<size>_<filename>`, then served from there; a
  non-image/unavailable/undecodable original falls back to the original file.
  New `Storage::read_thumb`/`AsyncStorage::read_thumb` read the stored thumb.
  This also means local installs now persist thumbs on first request, like
  PocketBase, instead of regenerating them on every request.
- Verification: `cargo test -p ferrobase-files` (63 unit + 17 integration),
  `cargo test -p ferrobase-core` (incl. cache/snapshot tests),
  `cargo test -p ferrobase-api` (259, including a new end-to-end mock-S3 test:
  multipart create → PUT, download → GET, `?thumb=100x100` → thumb PUT/GET,
  record delete → ListObjectsV2 + DELETE, settings endpoint toggle → new
  backend, disable → local writes), `cargo check -p ferrobase-cli`,
  `cargo fmt --all --check`.
- Remaining gaps: S3 object writes are still single `PUT`s (no multipart
  >5MB), there is no retry/backoff, and the backups destination remains
  separate from the record-file filesystem (as in Go).

## 2026-11-30 — M5 superuser ips and otp CLI

- `ferrobase superuser ips [ip/cidr ...]` stores the exact space-separated
  arguments in `settings.superuserIPs` (no arguments clears it) and prints Go's
  success tree (`Successfully updated SuperuserIPs setting:` with `├─`/`└─`
  lines, or `Successfully cleared SuperuserIPs setting!`).
- `ferrobase superuser otp <email>` mirrors `cmd/superuser.go`: validates the
  email with the same `is.EmailFormat` port used by the HTTP auth handlers,
  finds the `_superusers` record, requires `collection.options.otp.enabled`,
  generates `otp.length` digits over Go's `1234567890` alphabet, stores only
  the bcrypt hash in `_otps` (`collectionRef`/`recordRef`/`password`, empty
  `sentTo`, 15-char id) and prints the Go id/pass/valid block. Missing/invalid
  email, unknown superuser, disabled OTP and insert failures exit non-zero with
  Go's wording.
- Diagnostics now go to stderr, so command stdout is exactly the Go success
  output (logs previously polluted stdout for `superuser ...`).
- Verification: `cargo test -p ferrobase-cli` (14 unit + 6 migrate + 4
  superuser integration tests), `cargo check -p ferrobase-cli`, `cargo fmt
  --all --check`; byte-for-byte stdout comparison against a locally built
  PocketBase v0.42.3 binary for `ips` set/clear and `otp` success.
- Known gap: OTP hashes are cost 10 (`ferrobase_auth::otp::hash_otp`, matching
  the existing OTP API lanes) while Go's `_otps` password field uses cost 8;
  bcrypt hashes verify interchangeably, only generation cost differs.

## 2026-11-30 — backups on S3 (`settings.backups.s3`)

- `ferrobase-jobs`: new `backup::filesystem` abstraction (`BackupFilesystem`,
  `LocalBackupFilesystem`, `S3BackupFilesystem`) selected by
  `BackupManager::with_s3`; list/create/upload/download/delete and
  auto-backup retention now run against either `pb_data/backups` or the S3
  bucket root, mirroring `App.NewBackupsFilesystem`.
- S3 keys match Go exactly: `pb_backup_<snake_app>_<UTC ts>.zip` and
  `@auto_pb_backup_<snake_app>_<UTC ts>.zip` at the bucket root, uploaded
  names verbatim; archives carry `Content-Type: application/zip` and
  `original-filename` metadata. Local remains the default and keeps its atomic
  rename path.
- `ferrobase-core`: `backups_manager(data_dir, settings)` and
  `S3Config::to_backup_s3_config()` feed both the API and
  `__pbAutoBackup__`; the cron re-reads settings per run, so toggling S3 or
  `CronMaxKeep` applies without re-registering the job.
- `ferrobase-api`: `/api/backups` list/create/download/delete/upload use the
  settings-selected filesystem. Error envelopes follow Go
  (`Failed to load backups filesystem.`, `Failed to retrieve backup items.
  Raw error: \n...`, `Invalid or already deleted backup file. Raw error:
  \n...`, validation `data.name`/`data.file` details); create now returns
  `204`, validates the optional `{"name":...}` against
  `^[a-z0-9_-]+\.zip$`/1-150/unique, and upload validates the detected
  `application/zip` MIME + unique original name.
- Tests: `ferrobase-jobs` mock-S3 suite (create/list/stat/download/upload/
  delete/retention/failure/restore-gap) and `ferrobase-api` mock-S3 suite
  (upload→list→download→delete, settings local↔S3 toggle, create naming and
  validation, `__pbAutoBackup__` creation + retention, list failure envelope),
  no real AWS.
- Known gap: restore stays local-only. An S3-backed manager returns
  `JobsError::BackupStorage`; download the archive into `pb_data/backups` and
  restore it with a local manager until the S3 download-then-restore flow is
  ported. `/api/backups/{key}/restore` is still unmounted (pre-existing).

## 2026-11-30 — M5 backup restore and cron validation

- `POST /api/backups/{key}/restore`: superuser only, Go `400` envelopes for a
  missing key and for a busy backup/restore slot, `204` then a background
  restore that stops cron, closes the SQLite pools, swaps `pb_data` and
  re-execs the server. Windows returns a documented `400` before touching the
  data directory.
- One process-wide `BackupActivity` now guards API create/restore/delete and
  `__pbAutoBackup__`; deleting the archive a restore is reading answers Go's
  `400`.
- `PATCH /api/settings` validates `backups.cron` like Go's
  `checkCronExpression` (`validation_invalid_cron`, exact sentenized text) and
  leaves the previous schedule and `__pbAutoBackup__` job untouched on failure.
  Cron parser errors now mirror `tools/cron/schedule.go`.
- Tests: missing/busy/auth/method/404 restore envelopes, invalid-cron
  envelopes, live restore on a disposable data dir with an injected restart
  handler, and `Database::close`. Compared against a locally built PocketBase
  v0.42.3 oracle on isolated data dirs: every restore and cron-validation
  status/body is byte-identical (401/403/400/404/204), and the default
  re-exec restart was exercised end-to-end against a running Ferrobase server.
- Known gap left as-is: `POST /api/backups` answers `200` + backup metadata
  where Go answers `204`, and does not accept the optional `name` body.

## 2026-11-30 — M5 CI, release and Docker packaging

- `.github/workflows/ci.yml` runs `cargo fmt --all -- --check`, `cargo clippy
  --workspace --all-targets -- -D warnings` and `cargo test --workspace` on
  pushes to `main`/`lane/**` and pull requests, with the toolchain pinned to
  1.97.1 so new stable lints cannot silently red the pipeline.
- `.github/workflows/release.yml` builds the release binary for
  `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`,
  `aarch64-apple-darwin` and `x86_64-apple-darwin` (the Intel macOS target is
  cross-built on `macos-14` because the Intel runners are being retired),
  packages `ferrobase-<version>-<target>.tar.gz` + `.sha256`, and uploads them
  as workflow artifacts. The same workflow builds the Docker image without
  pushing and smoke-tests `/api/health`. Nothing is published automatically.
- `.github/workflows/playwright.yml` keeps the admin-UI suite manual-only; it
  builds the debug binary, seeds `ui@example.com`, starts the server and
  installs Chromium on the runner.
- `Dockerfile`: two-stage `rust:1.97-bookworm` → `debian:bookworm-slim`, runs as
  uid/gid 1000 with `/pb_data` as the only volume, exposes 8090, default command
  `serve --http 0.0.0.0:8090 --dir /pb_data`, BuildKit cargo cache mounts.
  `.dockerignore` keeps `target/`, tests, docs, local data dirs and git metadata
  out of the context.
- Release profile tuning is documented in `Cargo.toml` (opt-level 3, thin LTO,
  `codegen-units = 1`, `panic = "abort"`, stripped symbols, no debug info);
  `cargo test` uses the separate test profile, so it is unaffected.
- `ferrobase serve` now also treats SIGTERM as a graceful shutdown signal (in
  addition to Ctrl+C), so `docker stop`/`systemctl stop` stop the cron ticker,
  fire `OnTerminate` and release SQLite instead of being killed.
- 15 pre-existing clippy warnings were fixed (if-let chains, needless lifetime,
  useless `format!`, manual char comparison, `question_mark`); the one remaining
  `result_large_err` is allowed at `plan_import` because the error type is axum's
  own `Response`.
- Docs: README "Build, test, release, Docker", `docs/production.md` (data
  directory, backup/restore, `--encryptionEnv`, `superuserIPs`, reverse proxy,
  systemd, Docker, upgrade checklist).
- Verification: `cargo fmt --all -- --check`; clippy with `-D warnings` clean;
  `cargo test --workspace` 881 passed, 0 failed; `cargo build --release -p
  ferrobase-cli` 17 MB; `ferrobase --version` → 0.1.0, `/api/health` and `/_/`
  → 200, SIGTERM exit 0; `docker build` plus container smoke test (uid 1000,
  health 200, `superuser upsert` through a one-off container, superuser login,
  `docker stop` exit 0). Remaining gap: no HTTP backup-restore endpoint and the
  `backups.s3` settings block is not consumed by the backup runner yet (both
  pre-existing, noted in the production guide).

## 2026-11-30 — M2 HTTP request macros and hidden client filters

- HTTP record endpoints now bind the real request to `@request.*` rule macros:
  `@request.method`, `@request.context` (`"default"`, `"expand"` inside
  expansion, `"realtime"` for subscriptions), snake_case-normalized
  `@request.headers.*`, the first value of every `@request.query.*` param and
  (`create`/`update`) the submitted `@request.body.*`. The same `RequestInfo`
  is threaded through list/view/create/update/delete rule checks, client
  filters, relation expansion (target view rules) and record
  visibility/`manageRule` serialization; realtime keeps its mock
  `GET`/`realtime` request with the subscription headers/query.
- Missing static request values resolve to `NULL` like Go's
  `resolveStaticRequestField`, so a rule fails closed instead of failing to
  compile; `@request.body.<relation>.<field>` paths read the raw submitted
  body (no relation join yet).
- Client `?filter=`/`?sort=` parameters are compiled with
  `allowHiddenFields=false` for non-superusers: references to hidden fields
  (base, relation-path or auth) are rejected with Go's generic
  `400 {"data":{}}` envelope, while collection rules still see hidden fields
  and superusers keep full access. `@collection.`/`@request.` client filter
  rejection stays at `403`.
- Tests: `crates/ferrobase-schema/tests/filter_request.rs` (macro binding,
  body values, hidden-field rejection) plus API end-to-end tests for header
  allow/deny, query/method/context macros, update-rule body macros and
  hidden filter/sort rejection for guests/users with superuser access.
- Verification: `cargo test -p ferrobase-api -p ferrobase-schema`,
  `cargo check -p ferrobase-cli`, `cargo fmt --all --check`; differential
  harness green.
- Known gaps: `createRule` is still not evaluated by the Rust create handler
  (pre-existing; the request body is bound ready for it), joined collections'
  own `listRule` restrictions are not enforced when `allowHiddenFields=false`,
  and time macros other than `@now` remain unresolved.

## 2026-11-30 — M5 S3 multipart uploads and retries

- `ferrobase-files::s3` now ports Go's `s3.Uploader` chunked path: payloads at
  or above the 6 MiB `defaultMinPartSize` (Go's switch threshold) use
  `CreateMultipartUpload` (`POST ?uploads`, carrying `Content-Type` and
  `x-amz-meta-*` so the completed object keeps them), `UploadPart`
  (`PUT ?partNumber=N&uploadId=...`, 5 MiB S3 minimum for non-final parts,
  ETag captured per part) and `CompleteMultipartUpload` (sorted
  `<CompleteMultipartUpload><Part><PartNumber/><ETag/></Part>...` XML). Any
  init/part/complete failure triggers a best-effort `AbortMultipartUpload`
  (`DELETE ?uploadId=...`) so an upload never leaves orphaned parts; the
  original error is still returned. Smaller payloads keep the single
  `PUT Object` path. `S3Client::with_multipart_part_size` overrides the part
  size/threshold (clamped to 5 MiB) and `S3Client::multipart_part_size()`
  exposes it.
- Retries: new `S3RetryPolicy` (default 4 attempts, 100 ms base delay,
  doubling to a 2 s cap) retries idempotent requests only — single `PUT`,
  `UploadPart`, `GET`/`HEAD`, `CopyObject`, `DELETE` — for transport errors,
  `408`, `429`, `500`, `502`, `503`, `504` and the `InternalError` /
  `SlowDown` / `ServiceUnavailable` / `RequestTimeout` codes. `4xx` responses
  are permanent and never retried. Multipart initiate/complete are attempted
  once because retrying them is not idempotent (a retried init can orphan an
  upload id, a retried complete answers `NoSuchUpload` after a lost success).
  `S3Error::is_transient()` exposes the classification.
- `CopyObject` (and `CompleteMultipartUpload`) now treat HTTP `200` with an
  embedded `<Error>` XML body as failure with Go's `ResponseError` text
  (`"200 <Code>: <Message>\n(RAW: ...)"`); the complete path is what Go's
  uploader explicitly checks.
- Tests (no AWS/network): the mock S3 server gained multipart support
  (init/parts/complete/abort plus plain PUT) and now covers a 7 MiB multipart
  round trip (6 MiB + 1 MiB parts, content type/metadata on init, ETags in the
  complete XML, every request's SigV4 signature), the default 6 MiB switch
  (5 MiB + 1 B stays a single PUT, 6 MiB becomes a one-part multipart), the
  exact 5 MiB–1 B single PUT / 5 MiB one-part boundary with an overridden part
  size, a `400` part failure that aborts (and is not
  retried), a `200`-with-`<Error>` complete failure that aborts, a `503` part
  retried once then completed, a single `PUT` retried after `503`, `4xx`
  permanent failure with exactly one request, `CopyObject` `200`-with-`<Error>`
  and a normal `200` copy, plus unit tests for backoff/classification/XML
  detection.
- Verification: `cargo test -p ferrobase-files` (76 lib + 17 integration),
  `cargo test -p ferrobase-api` (295; the settings `test/s3` 500 envelope test
  now asserts the 4 retry attempts), `cargo check -p ferrobase-cli`,
  `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --locked
  -- -D warnings`.
- Known gaps: parts are uploaded sequentially (Go uses 5 concurrent workers,
  so large uploads are slower here); interrupted multipart uploads are not
  resumed; multipart init/complete are deliberately not retried; retries are
  fixed exponential backoff without jitter or `Retry-After` support; only
  error paths abort an upload, so a process crash mid-upload relies on bucket
  lifecycle rules to purge the orphaned parts.

## 2026-11-30 — M5 S3 backup restore

- `POST /api/backups/{key}/restore` now works with `backups.s3.enabled`,
  porting `core/backup_restore.go`'s download-then-restore flow: the archive is
  streamed from `GET Object` into a temporary file under
  `pb_data/.pb_temp_to_delete/`, then the existing two-phase local swap and
  restart run unchanged. Local restores keep their in-place extraction.
- Restore keys use the backups filesystem's stat semantics (`HEAD Object` for
  S3, never a local path) and are validated with the same `validate_backup_key`
  rules as list/delete; path traversal still answers Go's
  `400 Missing or invalid backup file.` and the busy slot still wins before the
  existence check. The restore manager is rebuilt from the current settings and
  shares the app's process-wide `BackupActivity`.
- The download is streamed and bounded
  (`RestoreOptions::max_download_bytes`, default 20 GiB, `0` = unlimited)
  through the new `S3Client::get_object_to_writer` /
  `S3ObjectStore::read_to_writer`; the temporary archive is removed on success,
  download failure and extraction/swap failure. A download failure happens
  before anything is moved, so the live `pb_data` (and its old database) is
  kept; the API logs `RestoreOutcome::Failed` and restarts with the old data.
- The blocking download/extract runs on `tokio::task::spawn_blocking` so a slow
  S3 transfer cannot stall the async workers.
- Tests: `ferrobase-jobs` mock-S3 suite (download→swap round trip, missing key,
  bounded download, download failure keeps data + temp cleanup, shared busy
  slot) and `ferrobase-api` suite (S3 restore end-to-end with an injected restart
  handler, missing key including a local-directory decoy, background download
  failure, busy slot). No real AWS.
- Verification: `cargo test -p ferrobase-jobs -p ferrobase-api`,
  `cargo check -p ferrobase-cli`, `cargo fmt --all --check`, clippy on the
  touched crates.

## 2026-11-30 — M2 time macros and client filter errors

- All PocketBase time macros are resolved by the schema filter compiler:
  `@now`, `@yesterday`, `@tomorrow`, `@second`, `@minute`, `@hour`, `@day`,
  `@month`, `@weekday`, `@year`, `@todayStart`, `@todayEnd`, `@monthStart`,
  `@monthEnd`, `@yearStart` and `@yearEnd` evaluate against the compiler's UTC
  "now" (overridable via `with_now`), match Go's `time.Now().UTC()` date
  arithmetic (day/month/year rollover, leap February) and format datetimes as
  `YYYY-MM-DD HH:MM:SS.sssZ` with Go's truncated milliseconds and
  `23:59:59.999Z` end-of-period boundaries. Component macros bind integers and
  `@weekday` uses Go's Sunday=0 numbering. Modifiers on time macros are
  rejected like Go (where `@now:upper` is not a macro), and `@today`/`@week`
  stay invalid because PocketBase does not define them.
- Client `?filter=` errors now always return Go's generic
  `400 {"status":400,"message":"Something went wrong while processing your request.","data":{}}`
  envelope instead of exposing parser text; this covers syntax errors, unknown
  fields, invalid macros/modifiers and unsupported expressions for guests,
  users and superusers. Collection-rule compilation is unchanged.
- Client `?sort=` now mirrors Go's `ParseSortFromString`/`SortField.BuildExpr`:
  `@random`/`@rowid` are supported, comma-separated multi-field sorts are
  applied, and empty names (`sort=,`, `sort=-`), unknown fields, macros and
  other non-column keys fail with the same generic 400. Hidden fields stay
  superuser-only.
- `@request.body.<relation>.<field>` now joins the referenced collection
  against the submitted relation id(s) (string, JSON array or a JSON array
  encoded in a multipart string; empty ids and duplicates dropped) instead of
  reading the raw body, reproducing Go's `processRequestBodyRelationField`,
  including the multi-value all-match rule (`reviewers=[alice,bob]` does not
  satisfy `@request.body.reviewers.name = 'Alice'`).
- Tests: `crates/ferrobase-schema/tests/filter_time.rs` (all macro values,
  UTC/leap/rollover boundaries, macro modifiers, unknown macros) plus additions
  to `filter_request.rs` (body relation joins) and API end-to-end tests for
  macro filters/rules, generic client filter/sort errors and update rules that
  resolve submitted relation fields. A/B probes against the Go oracle matched
  for every macro filter, invalid filter/sort envelope and body-relation rule.
- Verification: `cargo test -p ferrobase-api -p ferrobase-schema` (all green),
  `cargo test --workspace`, `cargo check -p ferrobase-cli`,
  `cargo fmt --all --check`, clippy on the changed crates, and the differential
  harness `SKIP_BUILD=1 ... ./scripts/compat/oracle.sh` → 33/33.
- Known gaps: dotted client sort paths (`sort=author.name`, `sort=data.x`) are
  rejected with the generic 400 instead of joined/resolved like Go; the
  pre-existing `createRule` handling, joined-collection `listRule` enforcement
  and SQL-function relation arguments remain unchanged.

## 2026-11-30 — M2 create rule and joined list rule enforcement

- The record create handler now evaluates `createRule` with Go's
  `recordCreate` semantics: `nil` stays "superusers only" (`403`), `""` is
  public, and a non-empty rule is evaluated before the insert against a
  one-row export of the loaded record (Go's dummy `WITH ... AS (SELECT ...)`
  CTE, `__temp_id__<random>` when no id was submitted and `verified=false` for
  auth collections) with the real `RequestInfo` (`POST`, context `default`,
  body/headers/query). A denied rule is Go's exact
  `400 {"data":{},"message":"Failed to create record."}` and the row is never
  inserted (uploads are cleaned up). Superusers bypass the rule.
- Batch creates go through the same handler. The internal OAuth2 record create
  (Go's `processInternalRequest` -> `recordCreate`) now evaluates the rule too,
  with context `oauth2`, the OAuth2 request headers/query/auth state and the
  payload as `@request.body`, so the default public `users` rule keeps OAuth2
  signups working while a custom `createRule` applies as in Go.
- Non-superuser client `?filter=` compilation now mirrors Go's
  `RecordFieldResolver.registerJoin` gate: traversing a relation, back
  relation, `@collection.*` or `@request.auth.*` join whose collection has a
  `nil` `listRule` fails with the same generic `400 {"data":{}}` envelope as
  hidden fields. Collection rules (`allowHiddenFields=true`) and superusers
  bypass the gate. A non-empty joined `listRule` is still only gated, not
  applied as an extra constraint (pre-existing deviation).
- Tests: schema `filter_request.rs` forward/back/`@collection` nil-listRule
  rejection and defined-rule acceptance; API end-to-end create-rule
  guest/user denial without a row, body/header/method/context/auth macros,
  empty vs nil rule, superuser bypass, and a joined nil-listRule client filter
  rejected while the same relation is allowed for a collection rule and a
  superuser.
- Verification: `cargo test -p ferrobase-api -p ferrobase-schema` (299 + 84
  tests), `cargo check -p ferrobase-cli`, `cargo clippy --all-targets -D
  warnings`, `cargo fmt --all --check`; differential harness 33/33 plus a live
  Go-oracle probe of createRule allow/deny/bypass and the joined-listRule gate.
- Known gaps: batch rules still bind `@request.context = "default"` instead of
  Go's `"batch"`, a joined collection's non-empty `listRule` constraint is not
  applied to client filters, and time macros other than `@now` remain
  unresolved.

## 2026-11-30 — M2 batch context, realtime filter gates and dotted sorts

- Batch items now evaluate their collection rules with Go's
  `@request.context = "batch"` instead of `"default"`: `RequestInfo::from_http`
  reads a request-extension override that `batch.rs` installs on every internal
  request, so create/update/delete rules see the batch context while the REST
  routes keep the default one. `@request.method` remains the internal item
  method (POST for creates, PATCH for updates; verified against the Go oracle,
  where a batch update rule requiring PATCH passes and one requiring POST does
  not) and `@request.body` remains the item payload.
- Realtime subscription `?filter=` now compiles with
  `allowHiddenFields=false`, matching `realtimeCanAccessRecord`'s
  `core.NewRecordFieldResolver(..., false)` for guests **and** superusers: a
  hidden-field reference, or a relation join to a collection with a `nil`
  `listRule`, fails compilation and the event is dropped (Go returns no SSE
  error; the REST client-sort/filter path still returns the generic 400
  envelope). Collection access rules keep `allowHiddenFields=true`, so a
  `viewRule`/`listRule` may still gate on hidden fields.
- Client `?sort=` now mirrors Go's `ParseSortFromString` + `SortField.BuildExpr`
  beyond plain columns: `FilterCompiler::resolve_sort` resolves dotted relation
  paths (`author.name`), multi-value relations and JSON/geoPoint paths
  (`data.x`) with the same resolver as filters, and returns the `LEFT JOIN`s
  Go's `UpdateQuery` would append. The list query appends those joins
  (deduplicated by alias across the whole multi-field sort), selects
  `table.*` so joined columns do not leak, and counts
  `COUNT(DISTINCT table.id)` like Go's provider. `@random`/`@rowid`, multi-field
  order, empty `sort=` and the generic-400 error envelope are unchanged; the
  hidden-field and joined `nil`-`listRule` gates apply to sorts as well.
- Tests: new `ferrobase-schema/tests/filter_sort.rs` (plain/relation/JSON
  resolution, hidden and nil-listRule rejection, invalid macros) plus API tests
  for batch create/update rule context+method+body, dotted relation/JSON sort
  ordering and gating, and realtime hidden-filter, hidden-rule and
  nil-listRule join behavior. `cargo test -p ferrobase-api -p ferrobase-schema`
  green (332 API + 96 schema tests), `cargo check -p ferrobase-cli`,
  `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --locked
  -- -D warnings` clean.
- Verification: differential harness **33/33**; a temporary 13-case A/B run
  against the Go oracle (batch context create/update allow+deny, REST default
  context, dotted relation/JSON/multi-field sorts, hidden relation sorts for
  guest/superuser, nil-listRule join sorts for guest/superuser) passed **13/13**
  with exact bodies, plus live SSE probes of the two realtime filter gates.
- Known gaps: a joined collection's non-empty `listRule` is still only gated
  (not applied as an extra constraint) for client filters/sorts;
  `@collection.*`-style superuser sort keys remain rejected; Go's sort/filter
  expression-length limits are not enforced.

## 2026-11-30 — backup download auth and archive parity

- Verified live against the Go oracle that the admin-UI download path already
  works on current HEAD: `GET/HEAD /api/backups/{key}?token=<superuser file
  token>` returns `200 application/zip`, an invalid/absent token returns Go's
  `403 {"message":"Insufficient permissions to access the resource."}`, and a
  superuser `Authorization` header alone is **not** a download credential
  (`403`, same as Go). No auth change was needed.
- Unknown backup key now answers Go's generic 404 envelope
  `{"message":"The requested resource wasn't found."}` instead of Ferrobase's
  `"Not Found."`.
- `pb_data/types.d.ts`: bootstrap now writes PocketBase's embedded, pregenerated
  declaration file (`ferrobase-core/assets/types.d.ts`, byte-identical to
  `plugins/jsvm/internal/types/generated/types.d.ts` at v0.42.3 / `022d53e`,
  including its `// <timestamp>` line) exactly like `jsvm.refreshTypesFile`:
  the file is rewritten only when the 13-byte timestamp prefix differs. The
  declaration is part of `pb_data`, so backups now contain it.
- Local backups write Go's `<key>.attrs` sidecar next to the archive
  (all `user.*` fields, `original-filename` metadata and the base64 MD5, same
  key order). Sidecars are hidden from list/retention and removed with the
  archive.
- Zip entries are deflated at level 1 (`flate.BestSpeed`), store the DOS
  date/time in UTC and carry the Info-ZIP `0x5455` extended-timestamp field,
  so `unzip`/`zipinfo` render the same instant for Go and Ferrobase archives.
  Entry order is `data.db`, `auxiliary.db`, then the sorted `pb_data` tree
  (`storage/**` including `.attrs`, `types.d.ts`), matching Go's `fs.WalkDir`.
- Tests: API (token 200/HEAD, header-only 403, bad token 403, unknown-key 404
  body, `.attrs` hidden from `GET /api/backups`), jobs (types.d.ts + storage
  `.attrs` entry list/order, sidecar bytes + delete, UTC DOS + `0x5455`
  timestamp), core (`types_decl` write/skip/stale). Differential suite extended
  to **174/174** with five backup-download cases.
- Gaps: Go streams entries with a data descriptor and a byte-different deflate
  implementation, so archive bytes/compressed sizes are not identifiable
  (ordering, entry set, timestamps, permissions and compression level are);
  record-file `.attrs` sidecars are already archived but store Ferrobase's
  trimmed shape (`user.content_type` without `charset`, no MD5), unlike Go's
  `fileblob.xattrs` — outside this lane.
## 2026-11-30 — Upload bodies, validation and cleanup (files lane)

- **M1 urlencoded bodies**: `read_record_body` now decodes
  `application/x-www-form-urlencoded` (Go's `Request.ParseForm` /
  `UnmarshalRequestData` path) with the same repeated-key accumulation,
  field-aware coercion and `@jsonPayload` ordering as multipart, and the auth
  handlers (`auth-with-password`, `impersonate` `duration`,
  `auth-with-oauth2`, OTP/verification/reset/email-change forms) read bodies
  through a shared `request_body::read_object` (JSON, form or multipart).
- **M2 zero-byte uploads**: `Storage::save` no longer rejects empty uploads; an
  empty blob is stored and served with PocketBase's `mimetype` result
  (`text/plain`) and `Content-Length: 0`. Textual detections now persist Go's
  explicit `charset=utf-8` parameter in `.attrs`/S3 metadata (and are served
  verbatim, matching Go's `filesystem.Serve`).
- **M3 dangling filenames**: every `file` field value is checked against the
  files uploaded by the request plus the record's existing files (update).
  Anything else returns Go's `validation_invalid_file` error with the 250-byte
  truncated `params.invalidFiles` list.
- **M4 per-field upload errors**: size and MIME checks run on the selected
  uploads before any byte is written and return PocketBase's exact per-field
  contract (`validation_file_size_limit` with `file`/`maxSize` params,
  `validation_invalid_mime_type` with the generated name, and
  `validation_too_many_files` with `maxSelect` params). `ValidationError`
  gained an optional `params` object.
- **M5 discarded uploads**: parts are resolved with opaque placeholders through
  the `field+`/`+field`/`field-` modifiers and single-value normalization
  before saving, so only the selected parts reach disk/S3. Two plain parts, two
  `field+` parts and part + `field+` on a single-value field leave exactly one
  file (previously the first was orphaned); validation failures write nothing
  and schema failures still delete everything saved for the request.
- **M6 default public dir**: `publicDir` now defaults to PocketBase's
  `<executable dir>/pb_public` (`examples/base/main.go:defaultPublicDir`); an
  explicit `--publicDir` still overrides it, and `<data_dir>/pb_public` is no
  longer served implicitly.
- Tests: new API tests for urlencoded create/update (incl. `field-` and
  `@jsonPayload`), urlencoded auth login, zero-byte store/serve, ghost names on
  create/update, the MIME/size/too-many error shapes, discarded-upload cleanup
  (create + update + validation failure + discarded invalid part) and the
  executable-sibling public dir; new `ferrobase-files` zero-byte test; updated
  core/CLI default-public-dir tests.
- Verification: `cargo test -p ferrobase-api -p ferrobase-files` green
  (346 API + 77/18 files), `cargo check -p ferrobase-cli`, `cargo fmt --all
  --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`
  clean. Differential suite now **174/174** (11 new
  `100_upload_bodies.json` cases: urlencoded record create/update, urlencoded
  auth login/invalid, zero-byte upload + serve, ghost create/update, MIME/size/
  too-many error shapes) with live Go side-by-side probes for existing-file
  allow-listing, on-disk orphan absence and the default/explicit public dirs.
- Known gaps left out of this lane: urlencoded `POST /api/batch` bodies. The
  `.attrs` MD5/empty-`user.*` keys (m1) and static-file
  `If-Match`/`If-Unmodified-Since` (m6) gaps were closed by `lane/fixfiles2`.
## 2026-11-30 — file attrs and static conditionals (`lane/fixfiles2`)

Fixes the confirmed minor file/storage findings from the adversarial audit
(`/tmp/fb-audit-files/audit-report.md`, m1–m8), verified live against the Go
oracle.

- **m1 `.attrs` parity**: local sidecars now serialize Go's `fileblob.xattrs`
  byte-for-byte: all five `user.*` keys (empty `cache_control`,
  `content_disposition`, `content_encoding`, `content_language` included),
  `user.metadata` as `{}` (never `null`/omitted) when a write carries no
  metadata (thumbnails), and the base64 MD5 of the stored bytes. Field order
  matches Go's struct. Text uploads keep the uploads lane's
  `text/plain; charset=utf-8`; zero-byte uploads stay plain `text/plain`.
  Readers accept the legacy `null` metadata form.
- **m6 static conditionals**: the static handler now runs Go's
  `http.ServeContent` precondition pass before serving: a non-matching
  `If-Match` (no ETag is emitted) and an older `If-Unmodified-Since` answer
  `412` with `Content-Length: 0` and `Last-Modified`; `If-Match: *` proceeds.
  `304` responses (GET and HEAD) no longer carry `Content-Length: 0` or
  `Accept-Ranges`, matching `writeNotModified`. `/api/files` was already
  correct and is unchanged semantically (its precondition logic is now shared
  with the static handler through `check_preconditions_for_headers`).
- **m2 empty record dir**: verified Rust already matches Go — clearing a
  record's last file leaves the empty `storage/<cid>/<rid>/` directory, while
  deleting the record removes the directory (Go's prefix cleanup does the
  same). No code change was needed.
- **m4/m5 S3 metadata and wire**: text objects keep the charset `Content-Type`;
  multipart requests now send Go's `?uploads` (bare key) instead of
  `?uploads=`, repeat the object `Content-Type` on part/complete requests like
  Go's `reqOptions`, delete the prefix directory-marker keys after a prefix
  deletion, and the S3 settings probe prefixes upload failures with Go's
  `[key: <key>]`. Plain `/api/files` downloads no longer issue a redundant S3
  `HEAD` (Go only resolves attributes when a `thumb` is requested), and uploads
  no longer pre-flight `HEAD` for a name collision (Go's random suffix is
  authoritative). Retries remain an intentional Ferrobase extension.
- **m7 thumbnails**: not byte-identical (Go `imaging` + `image/png` vs Rust
  `image`); pixels are visually equivalent and byte parity would require
  porting Go's resampler and PNG encoder, so this is documented rather than
  changed.
- Tests: new `ferrobase-files` assertions for the exact sidecar JSON (uploads,
  empty metadata, legacy `null` metadata, thumbnails), plus API tests for static
  `If-Match`/`If-Unmodified-Since` 412 and the GET/HEAD 304 header set.
- Verification: `cargo test -p ferrobase-files -p ferrobase-api` green
  (79 + 19 files, 383 API), `cargo check --workspace`, `cargo fmt --all
  --check`; differential suite **206/206**; live Go side-by-side probes for
  attrs bytes/MD5/charset (upload, zero-byte, thumbnail, backup archive),
  static 412/304 headers, empty record dirs, and local-mock-S3 request shape,
  metadata, dir-marker deletes and error text (S3 evidence is mock-only).
- Remaining partial: S3 evidence is a local SigV4 mock (no real AWS/MinIO);
  multipart part ordering/upload order across fields differs from Go's
  concurrent uploader (same request set, non-observable order).

## 2026-11-30 — file content type and S3 retry parity

- **F2 content-type fallback**: `ferrobase-files::mime` now mirrors Go
  `mimetype` v1.4.16 instead of only classifying valid UTF-8 text:
  - the binary detector rejects exactly `0x00..=0x08`, `0x0B`,
    `0x0E..=0x1A`, `0x1C..=0x1F` in the first 4096 bytes (a BOM always
    counts as text), so high-byte/invalid-UTF-8 payloads are text;
  - `text/plain`/`text/html`/`text/xml` carry Go's charset decision
    (`charset=utf-8`, `utf-16le/be`, `utf-32le/be`, `iso-8859-1`, or
    `windows-1252`; omitted for non-ISO extended-ASCII bytes), and a
    `.txt`/`.html` extension no longer forces a bogus `charset=utf-8`;
  - the Zipflinger "empty local header" quirk reports
    `application/vnd.android.package-archive` like Go, while real
    zips/apks/docx keep their real types;
  - `detect_extension` returns Go's extension for text (`txt`/`html`/
    `xml`/`json`) instead of always `.txt`.
  This fixes `.attrs user.content_type`, the served `Content-Type` and
  the S3 object/part `Content-Type` for the audit's opaque-blob cases.
- **F1 S3 retry policy**: `S3RetryPolicy::default()` is now a single
  attempt, matching PocketBase's custom S3 client (which never retries).
  Idempotent retries stay opt-in via `S3Client::with_retry_policy` or
  `FERROBASE_S3_MAX_ATTEMPTS=N`. Exhausted multipart uploads still abort
  with no orphaned parts. A failed file save now returns Go's generic
  `400 "Failed to create record."`/`"Failed to update record."` envelope
  instead of the Ferrobase-only `"Failed to upload file."`.
- **Multipart part Content-Type**: already repeated the object
  Content-Type on every part/complete request like Go's `reqOptions`; a
  regression assertion now locks it (a 0xAB blob is
  `text/plain; charset=iso-8859-1` on the wire and on the served object).
- Tests: content-type matrix (mime unit + storage integration) and retry
  policy (default one attempt, first-503 abort path, part Content-Type).
- Verification: `cargo test -p ferrobase-files -p ferrobase-api` green
  (85 + 21 files, 419 API), `cargo check --workspace`, `cargo fmt --all
  --check`; full differential **257/257** on dedicated ports. Live
  Go-vs-Rust probes: `[0xAB;64]` under declared `application/octet-stream`
  and `text/plain` both `text/plain; charset=iso-8859-1`; `hello world\n`
  `text/plain; charset=utf-8`; PNG-as-txt, PDF, gzip, zip, docx, mp4,
  malformed Zipflinger blob all identical; S3 two-500 single PUT and
  one-500 multipart part both `400 "Failed to create record."` with one
  PUT attempt (Go adds a cleanup list/delete loop, final state identical).
- Remaining S3 mock-only gaps: Go issues an extra failed-upload
  `ListObjectsV2` + DELETE cleanup loop (Ferrobase cleans only the files
  it knows it wrote; same final bucket/record state), Go uploads
  multipart parts concurrently while Ferrobase is sequential (same
  request set), and thumbnail S3 read counts/bytes remain out of scope.

## 2026-11-30 — streaming file downloads

- **O(size) reads removed**: `ferrobase_files::ObjectStore` gained
  `open(key)`, returning a seekable `ObjectBody` (a real local `File`, or a
  buffered cursor for S3) plus `ObjectAttributes`, and `Storage`/`AsyncStorage`
  expose `open`/`open_thumb` returning `StoredFileReader`. The local backend
  never reads the object to open it, so a 50 MiB download no longer allocates
  50 MiB.
- **Serve rewrite**: `apis/file`'s `serve_content` is now a two-phase
  `plan_content` + `ContentPlan::finish`. Preconditions, range parsing and all
  headers/status codes are negotiated without touching the bytes; only a
  response that actually carries a body opens the file. `HEAD`/`304`/`412`/`416`
  read nothing. A full `GET` streams the file in 64 KiB chunks from a blocking
  task (bounded channel; client disconnect stops it), a single `Range` seeks
  and streams just the slice, and `multipart/byteranges` streams the framing
  and each range from the same handle (no full-file buffer, no double read).
  Bodies at or below 256 KiB are read inline to avoid a thread hop for
  thumbnails/static assets.
- **Applied to every file surface**: `/api/files` originals and `?thumb=`,
  static `--publicDir` files (`serve_file` now opens and streams; content-type
  sniffing reads only the 512-byte prefix after preconditions), and backup
  downloads (`BackupFilesystem::open`/`BackupManager::open`, local file handle
  or S3 bytes).
- **S3**: remote metadata is resolved with a `HEAD` before the body, so
  `HEAD`/`304`/`412` never buffer the object; an unconditional plain download
  still opens first and is a single `GET` like Go. The S3 body itself is the
  remaining buffer (see below).
- Tests: 50 MiB full GET + HEAD + 304 + single/multi range under a counting
  global allocator (live-byte ceiling), 20 parallel 10 MiB downloads, static
  4 MiB stream/range, backup stream, `open` seek/stream unit tests, and an
  exact `multipart_len` vs buffered-body assertion.
- Verification: `cargo test -p ferrobase-api -p ferrobase-files -p
  ferrobase-jobs` green (421 API + 1 stream + 92 files + 23 jobs), `cargo check
  --workspace`, `cargo fmt --all --check`, full differential **257/257**.
- Before/after (release, same machine, fresh data dirs, 50 MiB file):
  full GET 3,910 -> 4,961 MB/s; 10 concurrent 50 MiB GET peak RSS 518.4 ->
  34.1 MiB (15x); idle-after-download RSS 67.4 -> 19.0 MiB; 10-byte `Range`
  p50 3.14 -> 0.36 ms; `HEAD` p50 3.13 -> 0.30 ms; `304` p50 3.29 -> 0.31 ms;
  4 KiB GET p50 0.33 -> 0.32 ms (no small-file regression). Bench:
  `/tmp/fb-bench-download.py` (+ `/tmp/fb-bench-{baseline,after}-final*.json`).
- Residual: S3 downloads still buffer the object in
  `S3ObjectStore::open` (the blocking `ObjectStore` API has no seekable remote
  stream); local storage is the default and fully streams.

## 2026-12-01 — remaining non-JS CLI flag and exit parity

- **Version flags**: `-v`/`--version` now print `<name> version <version>`
  (Go's wording) and exit 0; `-V` prints the root help and exits 0, matching
  Go's ignored-unknown-flag behavior. `version` as a positional remains an
  unknown command (exit 1).
- **Exit codes/wording**: unknown commands report
  `unknown command "<cmd>" for "<binary>"` on stderr with exit 1, and unknown
  `migrate` actions report `unsupported command: "<cmd>"` with exit 1 (both
  were clap's generic exit 2). `migrate collections`/`history-sync` are
  intentionally *not* advertised in help because Ferrobase does not implement
  them (they are JS-migration generators); they fail as unsupported instead.
- **`--migrationsDir`**: no longer rejected wholesale. The selected directory
  (the flag when given, else `<dataDir>/../pb_migrations`) is scanned, and only
  actual `.js`/`.ts` files fail (exit 1, listing them). Empty/missing
  directories and Rust `.rs` stubs are accepted, matching Go's `.js`/`.ts`-only
  loader; `serve` with an empty explicit migrations dir boots.
- **`migrate down`**: mirrors Go's interactive `(y/N)` prompt byte-for-byte and
  cancels with `The command has been cancelled` and exit 0 on EOF; confirming a
  built-in Go migration fails with an explicit "no compiled down migration"
  error instead of faking a reversion. `migrate up`/`history` are unchanged.
- **Startup stderr**: non-`--dev` commands are silent on success (logging
  defaults to `warn`; `--dev` restores debug/info), matching PocketBase.
  `update` still fails with its clear "not supported" message.
- Tests: new `cli_parity_cli` integration suite (version/help/exit-code/stderr
  contract) plus expanded `migrate`/ops tests for the prompt, migrations-dir
  acceptance and JS rejection. `cargo test -p ferrobase-cli` green
  (43 unit + 49 integration), `cargo fmt --all --check`, `cargo check
  --workspace`, `cargo clippy -p ferrobase-cli --all-targets --no-deps
  -- -D warnings`, full differential **272/272**.

## 2026-12-01 — final independent verification

- Differential suite: **272/272**.
- Records matrix: **311/311 semantic** (raw id-canonicalisation only).
- Integrity matrix: **92/92**.
- Query fuzz: **10,900/10,900 semantic** — the six previous misses are
  order-insensitive: five multi-relation representative-row cases and one
  `@random`; status, pagination, membership and item bodies match. See
  [query-fuzz-semantic.md](audit/query-fuzz-semantic.md).
- Schema fuzz: **19,906/19,947 (99.79 %)** — 41 mismatches: 33 deterministic
  validation-detail/envelope differences, 3 Go-random bind strings, 1 transport
  reset and 4 failed-import partial-persistence state cases; no record-value
  divergence.
- Files: **94 pass / 12 caveat / 0 fail**; PNG/GIF/alpha thumbnail pixels are
  byte-for-byte identical after decoding, real MinIO S3 success path verified.
- Realtime: **75/76 semantic**; admin settings 54/54, logs 23/23, backups
  26/26; Playwright **23/23**; JS SDK **46/46**.
- Ops/CLI non-JS: **53/53**; the five JS-migration probes are excluded by
  design and documented as the main day-one friction.
- `/api/logs` now accepts Go's `@rowid`/`@random` sort keys (the admin UI uses
  `-@rowid`); this was the last browser-suite regression.
- See [audit/after.md](audit/after.md) for the full scoreboard, residuals and
  the honest production-readiness estimate (~93 %, audited non-JS parity ~98 %).

## 2026-12-01 — schema residual validation details (41 → 3, 1 deterministic)

Closes the remaining non-JS collection-schema fuzz families from the curated
report (`REPORT_CURATED.md` R1–R10); the fresh 6 × 750 run (seed 20261130) is
**19,946/19,947** (99.995 %).

- **Failed-import state (R1).** Go's failed import *does* roll the database
  back; the 4 state hits came from PocketBase's in-memory cache, not from
  partial rows. `ImportCollections` defers a cache reload on the transaction
  connection (so it sees the uncommitted rows), and the completion callback
  that reloads the committed state only exists after a *successful* save. Net
  rule, now mirrored exactly: a failed **first** save leaves a phantom visible
  through the cache-backed `GET /api/collections/{name}` (list/records/delete
  query the database and cannot see it), while a failure after an earlier
  successful write reloads the committed cache (404). `apply_import` now
  reports a real save failure (no more pre-simulated index errors), keeps the
  uncommitted cache only for the first-write case, and `ImportAbort` carries
  the decision. Covered by
  `failed_first_import_save_leaves_go_cache_phantom` and
  `failed_import_after_a_successful_save_has_no_phantom`.
- **Save ordering (R8, R1b/c/d).** `core::collections::save` now runs inside
  one transaction and upserts the `_collections` row *before* syncing the
  record table for base/auth collections (views keep create-view-then-upsert),
  so a failing import reports Go's ordering; an unknown collection type is
  persisted and its table created, with the validator reporting
  `validation_in_invalid` afterwards. Unknown-type creates keep Go's base
  factory scaffold (`id` field) unless the payload sends `fields`.
- **Raw SQLite text (R1c/d, R10).** Table names are quoted with Go's
  `dbx.QuoteTableName` rules (`foo.` → `unknown database \`foo\``), SQLite
  messages are normalised to the modernc wording, and
  `Failed to create/update collection. Raw error: \n…` plus the import
  `failed to save collection "<name>": …` wrapper now carry the driver text
  (`create_collection_raw_error_matches_go_text`,
  `import_raw_error_matches_go_text`).
- **Import index failures (R1a, R6).** `data.indexes` now comes from the real
  `createCollectionIndexes` call (both index errors collected), and a view with
  indexes returns the single `validation_indexes_not_supported` error without
  parsing any expression.
- **Validation codes/messages (R2, R5, R7, R9).** A base→auth `PATCH` binds the
  patch without auth defaults, reproducing Go's zeroed option block
  (`authToken.secret`, templates, …) next to
  `validation_collection_type_change`; the import validation report keeps ozzo's
  raw lowercase wording (`cannot be blank`); file thumbs use
  `validation_not_in_invalid` / `validation_match_invalid`; domain lists use
  `validation_is_domain` / "Must be a valid domain.".
- **Collection list** now reads `_collections` like Go's `CollectionQuery()`
  instead of serving the cache (a stale entry never shows up there).
- **Legacy field `options` (pre-0.23)** is discarded as a whole: Go v0.42 binds
  the flat field struct, so `{"type":"file","options":{"maxSelect":1}}` stores
  the factory defaults (`legacy_nested_options_are_ignored_like_go_v042`).
- Residual: 1 deterministic hit — with several wrong-typed options on one field
  object, Go's `encoding/json/v2` reports the first bad key in wire order while
  Ferrobase reports Go struct order (`/max` vs `/min`). Two further run hits are
  Go's per-process randomised json error verb (`cannot`/`unable to`,
  Hyrum-proofing), and two phantom-only statuses differ by design (records list
  500 vs Go's blanket 400; deleting a phantom 204 vs the migratecmd hook's 404).
- Tests: `cargo test -p ferrobase-schema -p ferrobase-core -p ferrobase-api`
  (512 + 28 schema parity + API suites), `cargo fmt --all --check`,
  `cargo check --workspace --all-targets`, clippy clean for schema/core, full
  differential **272/272**.

## 2026-12-01 — residual alignment and missing-test round

- **SMTP security**: remote non-localhost cleartext credentials now refuse with
  Go's `unencrypted connection.` and send no AUTH; AUTH/EHLO/MIME/private-CA
  parity added (`docs/smtp.md`).
- **Backup restore**: download/validate before quiescing; S3 GET 500 no longer
  re-execs the server or drops the listener.
- **Thumbnails**: Go 1.27 deflate/PNG/GIF/JPEG ports; **324/324 byte-identical
  bodies per architecture**, EXIF orientations 1–8 exact.
- **Backup ZIP**: Go `fastEncL1` port; normal archives byte-identical
  (controlled 79-entry fixture: 415,489 B, same sha256).
- **S3**: streaming reads (64 MiB peak +193 MiB → +5.9 MiB), ranged GET without
  extra HEAD, failed-create cleanup and retry/part parity.
- **Schema fuzz**: 19,940/19,941; zero deterministic content diffs.
- **Bootstrap**: `.notify/` + `__pbinstaller@example.com` parity.
- **API gaps**: collections list filter/skipTotal/paging, impersonate validation,
  logs/stats methods, method-specific 404s, Apple secret, OAuth2 redirect,
  removal of the Ferrobase-only `auth-request-otp` alias.
- **Gap suite**: 25 scenarios / 273 checkpoints, 1 one-second timing diff.
- **Final probes**: records 311/311 semantic, integrity 92/92, files 103/3/0,
  ops non-JS 53/53, interop 0 deterministic diffs, SDK 46/46, Playwright 23/23,
  curated differential 272/272.

- **Realtime abort boundary**: unsupported/missing Content-Type now follows
  Go's 400 response for unsupported bodies, including `Connection: close`;
  response-tolerant raw clients see the 400 on both sides. The TLS/chunked/
  keep-alive edges were aligned in the follow-up round below.

## 2026-12-01 — realtime keep-alive, chunked and TLS transport edges

- **Keep-alive unsupported bodies**: a rejected `POST /api/realtime` body on an
  HTTP/1.1 connection that was not asked to close follows Go's
  `maxPostHandlerReadBytes` rule. Up to **256 KiB** is drained and the generic
  400 keeps the connection reusable; a larger declared/chunked body gets the
  same 400 with `Connection: close` and the socket is dropped.
- **`Connection: close` bodies**: Go writes the generic 400 and then closes the
  socket even though the payload is unread. Ferrobase now does the same for
  every size (3968 / 4032 / 4 KiB / 28 KiB / 256 KiB / 12 MiB all return
  400/88 + `Connection: close`). The earlier "abort with status 0" observation
  was a capture-client artifact: a client that discards buffered bytes when it
  sees `ECONNRESET` reports no response, while a response-tolerant client (and
  curl) sees Go's 400.
- **Chunked bodies**: Go's chunked request body takes the early-close drain
  path; 4 KiB–2 MiB payloads return the 400 for both keep-alive and close.
- **TLS listener**: both local-certificate and ACME acceptors use the
  abort-aware acceptor. TLS now follows the same 400/keep-alive rules as plain
  HTTP; no status-0 abort remains.
- **Form-urlencoded > 10 MiB**: keep-alive uses `ParseForm`'s 10 MiB + 1 cap
  followed by the 256 KiB post-handler drain; a larger unread remainder closes
  the connection; close requests return the generic 400.
- **Verification**: raw Go/Rust matrix (response-tolerant) matches at
  3968/4032/4096/28672/262144/12 MiB; keep-alive 4K/256K reusable and 256K+1
  closes; chunked 4K/64K/256K/1M/2M match; TLS 4K/64K/256K/1M/12M match.
  `cargo test -p ferrobase-api` green; curated differential 272/272.
- **Residual**: the older 76-scenario harness's S13 capture still classifies
  Go as status 0 because it discards buffered bytes on reset; raw probes show
  both sides return 400.

## 2026-12-01 — Ferrobase dashboard branding

- **Brand layer**: the vendored PocketBase v0.42.3 dashboard is now served as a
  Ferrobase-branded build (97 files / 3,042,315 B). Visible strings, docs URLs
  (`https://a876691666.github.io/ferrobase`) and SDK examples (`ferrobase`) are rewritten by
  `scripts/brand-ui.py`; the SDK default auth store (`ferrobase_auth`) is part
  of the bundle, while the dashboard superuser store keeps
  `__pb_superusers__/<mount>`. The iron-box “F”
  logo/favicons and the inline indigo/cream light+dark theme are tracked
  overrides. `index.html` is 3,767 B with `<title>Ferrobase</title>` (upstream
  656 B).
- **Contract**: routes, JSON/SSE/JWT and dashboard→API calls are unchanged. The
  UI is intentionally no longer byte-identical to upstream; current docs no
  longer claim byte-identical UI assets. Existing PocketBase dashboard sessions
  survive because the dashboard superuser store is unchanged. See
  `docs/branding.md`.
- **Docs**: updated compat matrix, architecture, production notes, audit
  after-action report, README and UI notice/provenance; added the branding
  guide and light/dark/login screenshots.
- **Verification**: `cargo test -p ferrobase-ui` inventory guards (97 files /
  3,042,315 B); Playwright **23/23** on the branded build.

## 2026-12-01 — static GitHub Pages site, no hosted demo

- **Decision**: Ferrobase publishes a **static site only** at
  `https://a876691666.github.io/ferrobase/`. There is no hosted demo, no demo
  backend and no custom domain. The dashboard's docs/API-reference links now
  point at that site (deep links resolve to anchors on `site/docs/index.html`).
- **Site source**: `site/index.html` (landing), `site/docs/index.html` (docs
  hub with anchors for REST, auth/OAuth2/MFA, rules, collections, files,
  realtime, admin, backups, production, migrations, jobs and SDKs),
  `site/assets/` and `site/404.html`. It is responsive at 390 px with no
  horizontal overflow; light/dark follow `prefers-color-scheme`.
- **Deploy**: `.github/workflows/pages.yml` uploads `site/` with
  `actions/upload-pages-artifact` and deploys with `actions/deploy-pages` on
  pushes to `master` (or manual dispatch). One-time repository setting:
  **Settings → Pages → Source: GitHub Actions**.
- **Branding script**: `scripts/brand-ui.py` now maps both upstream
  `pocketbase.io` links and the old `ferrobase.dev` links to the GitHub Pages
  URLs; deep paths map to stable docs anchors. Re-running the script remains
  idempotent (`rebranded 0 file(s)`).
- **UI inventory**: 97 files / **3,042,315 B** after the URL rewrite;
  `cargo test -p ferrobase-ui` passes and Playwright remains **23/23**.
- **Public URL caveat**: the site is ready for GitHub Pages, but Pages must be
  enabled once in the repository settings; until the repository is pushed and
  Pages deploys, the URL returns 404. The `ferrobase` SDK package name remains
  a placeholder; the docs tell users to use the upstream `pocketbase` package
  until it is published.

## 2026-12-01 — license and attribution pass

- **Root license**: added MIT `LICENSE` for Ferrobase's own code (the
  workspace already declared `license = "MIT"` but shipped no root text).
- **Upstream notice**: added `THIRD_PARTY_NOTICES.md` with the PocketBase MIT
  text (© 2022-present Gani Georgiev), the dashboard/`types.d.ts` derivation
  inventory, the bundled browser-library/font table, a Rust dependency note,
  and a trademark disclaimer.
- **Distribution**: release tarballs now copy `LICENSE` and
  `THIRD_PARTY_NOTICES.md`; the Docker runtime image installs them under
  `/usr/share/licenses/ferrobase/`.
- **Extension guidance**: added `docs/licensing.md` covering MIT obligations,
  Rust plugins, forks/rebrands, relicensing, the release checklist and the
  no-trademark-grant rule.
- **Static site**: footer links to the MIT text and third-party notices; docs
  sidebar links the licensing guide.


## 2026-12-01 — schema fuzz transport residual single-case retest

- Recreated the round-3 `collection.update` case (`fz3_2576`, GET record →
  GET auth-methods → POST bad login → PATCH auth settings) on the current
  Ferrobase binary and the Go oracle.
- `requests.Session` (same socket reuse): **1,000 × 4 requests**, 0 transport
  errors, PATCH 200 every time.
- Raw HTTP/1.1 keep-alive client (forces one socket for all four requests):
  **5,000 × 4 requests**, 0 errors, 0 `Connection: close`.
- Go control: **1,000 × 4 requests**, 0 errors.
- Result: the lone 19,941-case `BrokenPipe` remains non-reproducible; it is a
  client/server keep-alive close race in the harness, not a schema validation or
  response-body difference. No deterministic defect was found; the full
  fresh-connection semantic rerun in the next section clears the campaign.


## 2026-12-01 — schema fuzz semantic clear

- Full 6 × 750 schema campaign rerun with one TCP connection per request and
  the two known Go 1.27 JSON error nondeterminisms normalized in `message`
  strings only: **19,947/19,947 semantic, 0 mismatches**.
- The previous 19,940/19,941 strict result is retained as historical evidence;
  its single miss was the keep-alive `BrokenPipe` (0/6,000 in the retest), not a
  schema result.
- Go randomizes `cannot`/`unable to` once per process, and for a field with both
  `min`/`max` invalid reports whichever map key it reaches first (`/min` 30/50
  vs `/max` 20/50); Ferrobase deterministic `/min`. Both are normalized only in
  the error message, with status/code/envelope still strict. See
  [schema-fuzz-semantic.md](audit/schema-fuzz-semantic.md).


## 2026-12-01 — open work recorded in docs/todo.md

- Added [todo.md](todo.md) as the canonical release checklist: P0 Docker/release
  artifacts, public ACME/OAuth/SMTP/S3 certification, JS-migration policy,
  security/soak/restore drills, Rust dependency license bundle and SDK package
  name; P1 compatibility edges; P2 intentional exclusions.
- README, the audit index and the static docs sidebar now link to it.

## 2026-12-02 — full runtime-hook parity (88/88)

- Added the **45 missing PocketBase v0.42.3 runtime hooks**: collection
  validate/create-execute/update-execute/delete-execute/after-*-success/error and
  the six collection request hooks; record validate/create/update/delete execute,
  enrich and the four query hooks; the five record mailer flows; the twelve auth
  hooks; settings list/update; batch request.
- `ferrobase-plugin-api::HookKind` grew **36 → 89** additively (`ABI_VERSION`
  stays 3) with `HookKind::ALL`, `name()`, `pb_name()`, `is_tagged()`;
  `AppHooks` has 88 slots plus `OnServe` [更正 2026-12-04：原文写「36 → 88」与
  「87 slots」，与 `Slot::ALL.len() == 88` / `HookKind::ALL.len() == 89` 矛盾。
  正解：88 个 slot + 无 slot 的 `OnServe` = 89 个 `HookKind`];
  `AppHooks::is_bound`/`bound_kinds`
  report the taken slots, and a `hook_kind_wiring` test binds every slot and
  asserts the kind round-trips.
- 13 new event structs + 2 enums (`RecordEnrichEvent`, `RecordQueryEvent`,
  `RecordsListQueryEvent`, `MailerRecordEvent`, `BatchRequestEvent`,
  `Settings{List,Update}RequestEvent`, `CollectionErrorEvent`,
  `CollectionRequestEvent`, `Collections{List,Import}RequestEvent`,
  `AuthRequestEvent`, later replaced by 12 typed events in the hook-DX wave); `Hook`/`AsyncHook` gained `trigger_tagged_any` for the
  two-tag record/collection semantics.
- Collection create/update/delete hooks moved from the post-commit point to the
  model stage; the post-commit slots are now the `After*Success` hooks (errors
  propagate) and `After*Error` preserves the original failure.
- Evidence: `cargo test --workspace` **2,267 passed / 0 failed / 10 ignored**;
  `cargo clippy --workspace --all-targets -- -D warnings` clean; `cargo fmt --
  --check` clean; `npm run compat:oracle` **537/537 exact**; `npm run
  site:build` 40 pages OK.
- Accepted residuals at the time (hook-error 400-vs-500 envelope, collection
  write order, RequestOTP dummy timing, request-verification surface, batch
  upload count, collection list `Result` fields, WithPassword identity
  re-resolution) are recorded in [REMAINING_ALIGNMENT.md](REMAINING_ALIGNMENT.md)
  and `.scratch/hook-parity/SPEC.md` §3.3. Most were closed by the hook-DX wave
  (see the entry above); collection write order and the JS-runtime boundary
  remain.
