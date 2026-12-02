# RFC 0004 — Extension surfaces: templates, CLI, migrations and data semantics

- **Status:** Accepted design (2026-12-02); template mail layout, the
  **load-time Go `html/template` escape engine** (PARSER-P0/P1/P2/P3E/P3W,
  [RFC 0005](0005-template-context-parser.md)), startup migrations and data
  semantics implemented. Remaining template limits: **P4 named-template
  specialization** (3 strict-corpus rows), the documented entity/HTML
  approximations and Go error text/columns; the CLI-command registry is N/A /
  not a PocketBase contract; the separate API-level `RoutePlugin` HTTP
  extension point is recorded in [RFC 0002](0002-core-server-lifecycle.md)
  (updated 2026-12-02).
- **Baseline:** Ferrobase merged tree `392fddd` (the design was accepted at
  `3bdcfaa`); PocketBase v0.42.3.
- **Related:** [RFC 0002](0002-core-server-lifecycle.md),
  [RFC 0003](0003-record-service-and-proxy.md),
  [`../REMAINING_ALIGNMENT.md`](../REMAINING_ALIGNMENT.md),
  [`../PARITY_STATUS.md`](../PARITY_STATUS.md),
  [`../DOCS_PARITY.md`](../DOCS_PARITY.md).
- **Scope:** design record plus an implementation status note. This RFC is not a
  completion claim.

## Implementation status (2026-12-02)

- **Landed — PARSER-P0/P1/P2/P3E/P3W (supersedes the per-commit template notes
  below; read those as history).** `TemplateKind::Html` now runs Go's
  **load-time whole-tree escape pass** from
  [RFC 0005](0005-template-context-parser.md): `context.rs`/`transition.rs`/
  `escapers.rs`/`escape.rs` rewrite literal text (comment deletion, `<`
  escaping, JS/CSS comment handling, JS-literal defanging) and attach Go's
  ordered escaper chain to every action (`attrTypeMap` dispatch,
  `attrEscaper`/no-space tables, `cssEscaper`/`cssValueFilter`, RCDATA,
  `srcset`, meta-content/name/comment filters, `urlFilter`→`urlNormalizer`→
  `urlEscaper` by URL part). The runtime `HtmlState`/`JsState`/`CssState`
  tracker is deleted; `registry.rs` stores the plan or a deferred
  `TemplateError::Escape`; `TemplateKind::Text` output is byte-identical.
  `Value::Html` follows Go content types (**H2**; H1 rejected because it keeps
  G19 open). Strict Go corpus **196 = 193 pass + 3 P4 gaps**; template package
  **154 tests**. Remaining: **P4 named-template specialization** (a reachable
  `{{template}}` returns `ErrOutputContext`), the documented entity/HTML
  approximations (`unescape_html` numeric + XML named set only; `srcset` comma
  split; no HTML5 tree construction; `on*` node-rest entity decoding; regexp
  heuristic) and Go error text/columns.
- **Landed — templates:** the fixed PocketBase mail layout is now rendered
  through the Rust `ferrobase-template` `text/template` subset
  (`crates/ferrobase-api/src/mail_templates.rs`). Five golden fixtures
  (`layout_empty.html`, `layout_unicode.html`, `layout_html.html`,
  `layout_braces.html`, `layout_multiline.html`, plus `layout_source.html`) keep
  the output byte-identical to PocketBase. Per-collection subject/body remain
  literal placeholder substitution and are inserted as raw HTML. There is still
  no general `App::render`; `TemplateKind::Html` now uses the load-time engine
  above (the pre-P3W notes in this section describe the superseded runtime
  tracker).
- **Landed — HTML text-context autoescaping (`a121979`):**
  `TemplateKind::Html` escapes every action result with the existing
  Go-compatible `html.EscapeString` set (`& < > " '`) unless the value is
  `Value::Html`. `Value::Html` (from `raw` or the `html` builtin) is emitted
  verbatim; `html` returns `Value::Html(escaped)`, so it is escaped exactly
  once. `TemplateKind::Text` keeps verbatim interpolation. `raw` is an explicit
  opt-out and must only wrap trusted markup.
- **Landed — HTML attribute/script context escaping (`efa77ed`):**
  `TemplateKind::Html` now tracks a minimal HTML state (text, tag,
  quoted/unquoted attribute value, comment, `<script>`/`<style>` raw body) and
  selects the escaper by context:
  - text and attribute values → `html.EscapeString` (`& < > " '`);
  - `on*` event attributes and `<script>` bodies → the existing JS escaper
    (`escape_js`, e.g. `</script><b>` becomes `\u003C/script\u003E\u003Cb\u003E`);
  - `<style>` bodies initially used HTML escaping and URL attributes initially
    rejected only `javascript:`/`vbscript:`; `0df86e2` supersedes both with the
    CSS escaper and scheme allowlist below.
  `Value::Html` remains verbatim; the `html` builtin remains escaped-once.
- **Landed — CSS contexts and URL scheme allowlist (`0df86e2`; superseded by
  `c594595`):** `<style>` bodies and `style` attributes used a minimal
  `escape_css` at that commit: ASCII alphanumerics, space/tab, `-`, `_`, `.`,
  `#` and `%` passed through; every other character became a CSS hex escape
  (`\XX `), so `red;}</style><script>` could not break out into markup. It was
  **not** a CSS parser. `c594595` replaced it with Go's `cssEscaper`/
  `cssValueFilter` (below). URL attributes (`href`, `src`, `action`, `formaction`,
  `poster`, `cite`, `background`, `data`, `srcset`) use a scheme allowlist:
  relative values (`""`, `/`, `./`, `../`, `#`, `?`) and `http`, `https`,
  `mailto`, `tel`, `ftp` are HTML-escaped; any other scheme (including
  `javascript:`, `vbscript:`, `data:`) becomes exactly `#ZgotmplZ`. Whitespace
  and control characters are still stripped for the scheme check only.
  Test: `html_kind_escapes_css_contexts_and_url_schemes` asserts the style
  injection is escaped (no literal `</style>`), `data:` → `#ZgotmplZ`, and
  `https://example.com/a?b=1` preserved. JS/event/script behavior from
  `efa77ed` is unchanged.
- **Landed — CSS `url(...)` context (`4507629`):** a minimal, non-tokenizing
  tracker recognises the case-insensitive `url(` function (including quotes and
  whitespace between `url` and `(`) and routes an action inside it through the
  URL filter (`safe_url`) instead of CSS escaping. `c594595` later added URL
  normalization for URL attributes, but CSS `url(...)` still uses filter + HTML
  escape only, not the normalizer. There is still no CSS parser.
- **Landed — JS context tracking and attribute hardening (`0aa9329`):**
  `<script>` bodies and `on*` attributes track value position (JSON-encoded,
  like Go's `jsValEscaper`, so lists/maps become JSON values), `'`/`"` quoted
  strings, template literals including `${...}`, `//` line comments,
  `/* */` block comments and `/.../` regexp literals with a one-token
  lookbehind for regexp-vs-division. Comments are neutralized (line
  terminators, `<`/`>` escaped in `//`; `*`/`/` escaped in `/* */`) so a value
  cannot close them. Unquoted attribute values use no-space escaping
  (`htmlNospaceEscaper` equivalent) and `srcset` is filtered candidate by
  candidate (`filter_srcset`, URL-filter + descriptor check). Nine tests in
  `crates/ferrobase-template/tests/rendering.rs`; the template package had 71
  tests at that commit (73 after `c594595`). Limits: this is not a JS parser (the regexp heuristic can misclassify
  `if (ok) /re/`), character references in `on*` attributes are not decoded
  before tracking, top-level `Value::Html` stays verbatim, and `srcset` is
  split on commas.
- **Landed — URL normalization and CSS string/value escaping (`c594595`):**
  URL attributes now run `urlFilter` then Go's `urlNormalizer`: spaces, quotes
  and each non-ASCII/non-URL byte are percent-encoded as lowercase hex,
  existing `%XX` escapes are preserved, `&` is preserved and then HTML-escaped,
  and unquoted values are normalized before no-space escaping (escaped once, no
  double escaping). Inside `<style>`/`style`, quoted CSS strings use Go's
  `cssEscaper` (`\22`, `\27`, `\3c`, `\3e`, `\2f`, `\3b`, `\7d`, `\26`,
  whitespace, etc.), while bare values use Go's `cssValueFilter` after
  CSS-escape decoding: token separators such as `red;}` and
  `expression(...)`/`-moz-binding` become `ZgotmplZ`, and safe values pass
  through decoded. The URL filter runs before `cssEscaper` inside CSS strings.
  Coverage: 73 template tests (25 lib + 46 integration + 2 doctests; +2
  integration tests). Remaining CSS/URL limits: CSS `url(...)` is
  filter+HTML-escaped but not URL-normalized, there is no URL-part tracking
  after `?`/`#`, `+` is not emitted as `&#43;`, and there is no full CSS parser
  or comment removal.
- **Landed — generic other-model write pipeline (`3bdcfaa`, extension
  surface):** `App::write_other_model(table, value, action, write)` takes a
  caller-owned `FnOnce() -> Future<Output = Result<()>>` SQL write, fires the
  action's model before hooks in PocketBase order (create/update/delete →
  `on_model_validate` → `on_model_*_execute`), awaits the write, then fires
  `on_model_after_*_success` or `on_model_after_*_error` (message =
  `error.to_string()`). A before-hook error aborts without running `write`.
  `trigger_other_model_update`/`_delete` join the existing
  `trigger_other_model_create`, so custom write-boundary callers can compose
  them; the create success/error wrappers are unchanged. `_logs` request rows
  are one consumer of the same slots. Coverage:
  `crates/ferrobase-core/tests/other_model_pipeline.rs`.
- **Landed — migrations:** `serve` applies the compiled Rust migration registry
  after `App::bootstrap()` and before binding, via
  `crates/ferrobase-cli/src/migrations_startup.rs`; migrations are applied one
  transaction per migration (`MigrationsRunner::up`), and a failure aborts
  startup before the listener exists. JavaScript/TypeScript migrations stay
  rejected by `migrate::reject_user_js_migrations` **before** bootstrap.
  `Database::transaction_immediate` backs the per-migration unit of work
  (migration DDL + `_migrations` row), so two concurrent runners cannot apply
  the same migration twice.
- **Landed — data semantics:** the collection-delete relation reference
  pre-scan names the referencing collections (`Failed to delete collection
  probably due to existing reference in …`) and truncate deletes through the
  record delete/cascade path inside one transaction.
- **Not landed:** **P4 named-template specialization** (the 3 strict-corpus
  rows `template/call-attr`/`call-text`/`call-text-context`; a reachable
  `{{template}}` returns `ErrOutputContext` meanwhile), the documented
  entity/HTML approximations (`unescape_html` numeric + XML named set only;
  `srcset` comma split; no HTML5 tree construction; `on*` node-rest entity
  decoding; regexp heuristic) and Go error text/columns; any
  template API for plugins. The four CSS/URL gaps listed by earlier drafts are
  **closed** by `f52032e`/`3bda5b4`. The
  CLI-command registry is **N/A / not a PocketBase contract**: v0.42.3 exposes
  no `OnConsole`/CLI-command extension point, the fixed clap CLI covers the
  supported commands, and no dynamic registry exists. JavaScript migrations and
  the product boundaries below are unchanged.
- **Evidence:** `crates/ferrobase-api/src/mail_templates.rs` (golden tests),
  `crates/ferrobase-template/tests/rendering.rs` (the package is now
  **154 tests**: lib 84 + rendering 66 + context vectors 2 + doctests 2; the
  historical vectors below still pass, including
  `html_kind_escapes_actions_but_not_safe_html`,
  `html_kind_html_builtin_is_not_double_escaped`,
  `text_kind_keeps_verbatim_interpolation`,
  `html_kind_escapes_attribute_and_event_contexts` (title quote/`&`,
  `javascript:` URL, `onclick` JS),
  `html_kind_script_body_uses_javascript_escaping` (`</script><b>` becomes
  `\u003C/script\u003E\u003Cb\u003E`),
  `html_kind_escapes_css_contexts_and_url_schemes` (style injection CSS-escaped,
  `data:` → `#ZgotmplZ`, `https://example.com/a?b=1` preserved) and the nine
  `0aa9329` tests: `html_kind_js_quoted_strings_cannot_break_out`,
  `html_kind_js_template_literal_cannot_break_out`,
  `html_kind_js_line_comment_cannot_break_out`,
  `html_kind_js_block_comment_cannot_break_out`,
  `html_kind_js_regexp_cannot_break_out`,
  `html_kind_js_value_context_json_encodes`,
  `html_kind_js_state_resets_after_script_and_stays_outside_strings`,
  `html_kind_unquoted_attribute_values_use_no_space_escaping` and
  `html_kind_srcset_filters_each_candidate`),
  `crates/ferrobase-api/tests/collection_semantics.rs` (delete pre-scan,
  truncate cascade/rollback) and the CLI `migrate` tests
  (`up_is_idempotent_and_down_reverts`,
  `explicit_js_migration_dir_names_the_flag_and_files`).
  **Current merged tree `392fddd` (final combined gate, 2026-12-02):** workspace
  **2,186 passed / 0 failed / 10 ignored**, `cargo test -p ferrobase-template`
  **154 passed**, strict context corpus **196 = 193 + 3 P4**, curated oracle
  **537/537 on both runs** (run1 and run2 identical; 0 failed, 0 xfail, 0
  skipped), clippy **exit 0, 0 warnings**, `fmt --check` **exit 0, no diff**,
  site build **40 HTML pages OK**. One standalone TLS test flake is tracked in
  `PARITY_STATUS.md` (test-level, not a gate failure). The previous trees
  `18034a4` (same workspace count) and `1d8bf0f` (2,083 tests, clean combined
  run) are historical. Earlier figures are historical
  (integration
  branch **2,016 / 0 / 8**, request-hooks +9, docs5 **2,026 / 0 / 8**, and
  per-commit counts through `3bdcfaa`'s **2,059 / 0 / 9**). There is
  **no
  dedicated `serve`-startup migration test yet**, so the startup ordering below
  is implementation evidence, not a pinned test.

PocketBase references are `path:line` in the v0.42.3 tree. Ferrobase
references are the current worktree.

## Decision summary

1. **Templates.** Per-collection email bodies are **not** Go templates; they
   are placeholder substitution. The fixed HTML layout is a small
   `text/template` program. Ferrobase executes it with a Rust-native
   `text/template` subset; `TemplateKind::Html` selects HTML/JS escaping for
   text, attributes, `on*`/`<script>` and `<style>` positions plus script-URL
   rejection, but there is no `html/template` contextual analyzer. The
   wire contract does not change.
2. **CLI.** PocketBase v0.42.3 has no `OnConsole`; commands are added by
   mutating `RootCmd` before `Execute`. Because that is a Go/Cobra-specific
   embedder surface rather than a supported PocketBase extension contract, the
   CLI-command registry is **N/A / not a PocketBase contract**. The two-phase
   registry below is a design-only option, not shipped parity; Ferrobase's fixed
   clap CLI covers the supported commands. There is no dynamic plugin ABI and no
   command added after dispatch.
3. **Migrations.** `serve` applies the compiled Rust migration registry after
   bootstrap and before listening. JavaScript migrations stay rejected. The
   unsupported `--automigrate` / `migrate collections` / `history-sync`
   surfaces remain product boundaries.
4. **Data semantics.** Collection delete pre-scans relation references and
   names them in the error. Truncate deletes records through the record
   delete/cascade path inside one transaction; it is not a bare `DELETE FROM`.
5. **Explicit limits.** JavaScript runtime/JSVM/`pb_hooks`, Go plugin ABI,
   admin UI branding, self-update, Windows, installer browser, hosted demo and
   the migration automation surfaces stay out of scope.
6. **Accepted residuals.** The non-byte-alignable items (P1.1, P1.3, P1.4,
   P1.8, W14 ECDSA nonce, `@random`) are accepted with semantic evidence, not
   byte equality.

## 1. Templates

### Evidence

PocketBase uses two different mechanisms, and conflating them is the source of
the old documentation gap:

- **Per-collection subject/body: plain placeholder substitution.**
  `EmailTemplate.Resolve` loops over placeholders and calls
  `strings.ReplaceAll` on both subject and body
  (`core/collection_model_auth_options.go:255-271`). The tokens are constants
  such as `{APP_NAME}`, `{APP_URL}`, `{TOKEN}`, `{OTP}`, `{OTP_ID}` and
  `{ALERT_INFO}` (`core/collection_model_auth_templates.go:4-10`); record
  fields become `{RECORD:<field>}` and are HTML-escaped except for
  autodate/date/bool/number (`mails/record.go:244-249`, `:269-289`). There is
  no template parse step for a collection body.
- **Fixed layout: `text/template`.** `mails/base.go:10-32` parses the inline
  layout and body with `text/template`; `mails/templates/layout.go:3` is the
  layout constant with `{{template "content" .}}`;
  `mails/templates/html_content.go:7` defines
  `{{define "content"}}{{.HTMLContent}}{{end}}`; `mails/record.go:291-300`
  passes `template.HTML(rawBody)` as `HTMLContent` and executes. The
  `html/template` import in `mails/record.go` is only for the `template.HTML`
  type; this path has **no contextual autoescaping**.

Before this pass Ferrobase reproduced the bytes with a `format!` concatenation
of a hardcoded head/body/tail: byte-correct but not a layout interpreter, so it
could not follow the fixed layout program and duplicated the Go template by
hand. The landed implementation parses the layout source with
`ferrobase-template` and renders it; the golden fixtures keep the bytes
identical.

### Decision

Add a Rust-native `text/template` subset used only for the fixed mail layout:

- supported by the crate: literal text, <code>{{define "name"}}…{{end}}</code>,
  `{{template "name" .}}`, `{{.Field}}`, `{{.}}`, `{{/* comment */}}` and (for
  embedder use) `if`/`range`/`with`, pipelines and the documented built-ins;
- `HTMLContent` is a distinct `RawHtml` value inserted verbatim; that raw body
  is not context-reparsed and there is no `html/template` port;
- `TemplateKind::Html` enables contextual autoescaping: text and
  attribute values are escaped with the Go-compatible `html.EscapeString` set
  (no-space escaping when the attribute is unquoted); `on*` event attributes
  and `<script>` bodies track JS value/string/template-literal/comment/regexp
  contexts (value position JSON-encoded); quoted `<style>`/`style` CSS strings
  use Go's `cssEscaper`, bare values use Go's `cssValueFilter`, and `url(...)`
  values are routed through the URL filter; URL attributes replace
  non-navigational schemes with exactly `#ZgotmplZ`, otherwise normalize like
  Go's `urlNormalizer` and HTML-escape, and `srcset` is filtered per
  candidate. Already-safe `Value::Html`
  values are emitted verbatim: `raw` and `html` yield `Value::Html`; `html`
  escapes once, so the HTML kind does not escape it again.
  `TemplateKind::Text` keeps verbatim interpolation;
- the layout itself only needs `define`/`template`/field access; its source is
  fixed and compiled once (`OnceLock`), so a parse failure there is a
  programming error, not user input. It is not a startup-validated registry;
- rendering is pure and allocation-light;
- per-collection bodies remain placeholder substitution and are still
  inserted as raw HTML, exactly as `template.HTML` does in Go.

No public plugin template API is added. The subset is an implementation detail
of the mail layout; exposing a general renderer would be a larger, separately
versioned extension surface.

### Acceptance

- Byte-identical MIME for verification, password reset, email change, OTP and
  auth-alert mails, plus `/api/settings/test/email`; compare against captured
  Go output.
- Landed evidence: `layout_source_matches_captured_pocketbase_bytes`,
  `rendered_layout_matches_golden_bytes`,
  `body_is_injected_raw_and_never_evaluated`,
  `html_content_marks_the_body_as_raw`,
  `per_collection_placeholder_body_is_injected_raw` and
  `record_placeholders_skip_hidden_and_escape_values`
  (`crates/ferrobase-api/src/mail_templates.rs`). There is no
  `unsupported_template_action_is_a_startup_error` test because the layout is
  not parsed from user input.
- Contextual-escaping evidence (`efa77ed`):
  `html_kind_escapes_attribute_and_event_contexts` (title quote/`&`,
  `javascript:` URL → `#ZgotmplZ`, `onclick` JS) and
  `html_kind_script_body_uses_javascript_escaping` (`</script><b>` becomes
  `\u003C/script\u003E\u003Cb\u003E`) run alongside the earlier
  `html_kind_escapes_actions_but_not_safe_html`,
  `html_kind_html_builtin_is_not_double_escaped` and
  `text_kind_keeps_verbatim_interpolation`
  (`crates/ferrobase-template/tests/rendering.rs`, 44 tests at that commit).
  That pre-P3W shape (minimal HTML/CSS/JS state trackers) was superseded by the
  load-time engine; the current package has **154 tests** (see the first
  implementation-status bullet).

### Explicit limits

- Not a general template engine for plugins.
- No loops, conditionals, pipelines, functions or nested data traversal.
- Contextual escaping is now the full load-time Go escape pass (P3E/P3W), not a
  runtime tracker: text is rewritten and each action carries Go's escaper
  chain. Remaining limits: P4 named-template specialization (3 corpus rows;
  `ErrOutputContext` meanwhile), the documented entity/HTML approximations
  (`unescape_html` numeric + XML named set only; `srcset` comma split; no HTML5
  tree construction; `on*` node-rest entity decoding; regexp heuristic) and Go
  error text/columns. `raw` is an explicit opt-out for trusted markup; prefer
  `Value::Html` only for trusted markup because H2 makes it follow Go content
  types (tag-stripped in attributes, filtered in URL/JS).
- The layout source is fixed; user input never becomes a template.

## 2. CLI command registry

> **Status: N/A / not a PocketBase contract.** PocketBase v0.42.3 exposes no
> `OnConsole` or other CLI-command extension point; mutating `RootCmd` is a
> Go/Cobra embedder detail, not a supported extension contract. Ferrobase's
> fixed clap CLI covers the supported commands and no dynamic registry exists.
> The two-phase design below is therefore **design-only**, not a parity gap and
> not shipped behavior.

### Evidence

PocketBase v0.42.3 has **no `OnConsole` hook** (there is no such symbol in the
tree). Commands are added by mutating the Cobra root command before
`RootCmd.Execute()`:

- system commands in `PocketBase.Start` (`pocketbase.go:167-172`);
- `migrate` in `plugins/migratecmd/migratecmd.go:60-79`;
- `update` in `plugins/update/update.go:129` and
  `plugins/ghupdate/ghupdate.go:108`;
- `superuser` subcommands in `cmd/superuser.go:22-27`.

Ferrobase currently has a static clap `Cli`/`Command` enum
(`crates/ferrobase-cli/src/main.rs:38`, `:149-184`) dispatched by a `match`
(`:322-345`). A compile-time plugin cannot contribute a command.

### Decision

If ever pursued as an optional extension (it is not required for parity), use a
**two-phase registry**, not a dynamic ABI:

**Phase A (during plugin registration, before parsing).** A plugin calls
`registry.command(CommandSpec { … })`. `CommandSpec` is axum/clap-free and
lives in `ferrobase-plugin-api`:

```rust
pub struct CommandSpec {
    pub name: &'static str,
    pub aliases: Vec<&'static str>,
    pub about: String,
    pub needs_bootstrap: bool,     // default true, like PB's skipBootstrap
    pub args: Vec<ArgSpec>,        // name, short, long, help, required, value
    pub subcommands: Vec<CommandSpec>,
    pub handler: Arc<dyn CommandHandler>,
}
```

**Phase B (once, before dispatch).** `ferrobase-cli` builds the clap `Command`
from built-ins + specs, validates names/aliases, then parses and dispatches.
The registry is consumed; no code path can add a command afterwards.

Rules:

- built-in commands and aliases always win; a plugin collision is a startup
  error naming both;
- plugin commands are emitted in name order for stable help, matching Cobra's
  default command sorting;
- `needs_bootstrap = false` is reserved for help/version-like commands; a
  command that touches the app or DB must bootstrap (PB's `skipBootstrap`
  logic is the analogue, `pocketbase.go:259-290`);
- `CommandHandler` receives parsed args plus a narrow context (stdout/stderr,
  cwd, data dir). App/DB access is a later, versioned facade, consistent with
  the route bridge in RFC 0002; the first increment does not leak `Arc<App>`;
- nested subcommands are supported because `superuser`/`migrate` need them,
  but a plugin command cannot replace a built-in subtree.

No native dylib, WASM or subprocess loader is introduced. The registry is
populated by compiled Rust code, exactly like `Plugin::register`.

### Acceptance

> Design-only; none of these tests exists because the registry is not shipped
> and is not a parity requirement. The fixed CLI's own help/dispatch tests are
> the shipped coverage.

- `ferrobase --help` and `ferrobase <cmd> --help` output stays stable for the
  built-ins.
- `plugin_command_is_listed_and_runs` — a test plugin contributes a command
  and it executes.
- `duplicate_or_reserved_command_is_rejected_at_startup`.
- `command_added_after_dispatch_is_impossible` — the registry is consumed.
- `command_bootstrap_policy_matches_declaration`.
- `cargo tree -p ferrobase-plugin-api` has no clap/cobra-like runtime ABI.

### Explicit limits

- No dynamic command loading (no dylib/WASM/subprocess).
- No post-startup command registration.
- `--automigrate`, `migrate collections` and `migrate history-sync` remain
  unsupported (see §3).
- `update` remains a documented non-command (no self-update channel).

## 3. Migrations

### Evidence

PocketBase:

- `serve` calls `app.RunAllMigrations()` **before** building the router and
  binding (`apis/serve.go:66-72`);
- `Bootstrap` itself runs only system migrations (`core/base.go:439`);
- `MigrationsRunner.Up` runs the pending list inside a transaction and records
  each file in `_migrations` (`core/migrations_runner.go:122-173`);
- JS/Go migration files are loaded by the migratecmd/jsvm plugins
  (`plugins/migratecmd/migratecmd.go`), which Ferrobase does not have.

Ferrobase before this pass:

- `serve` bootstrapped but never applied `system_migrations()`;
- the registry was intentionally empty and documented that migrations are
  opt-in (`crates/ferrobase-cli/src/migrations.rs`);
- `migrate up|down|history|create` already ran that registry manually
  (`crates/ferrobase-cli/src/migrate.rs`);
- every schema-applying command rejected `.js`/`.ts` files loudly
  (`migrate.rs`), used by `serve` before bootstrap.

Landed: `serve` now bootstraps, applies the compiled registry through
`crates/ferrobase-cli/src/migrations_startup.rs`, and only then binds. The
registry is still empty by default, so a no-op startup is unchanged, and each
migration (DDL + `_migrations` row) commits in its own
`transaction_immediate` transaction.

### Decision

Add one startup step after bootstrap and before bind:

```text
App::bootstrap()
→ system_migrations().up(app.db())      // compiled Rust migrations
→ bind / OnServe / freeze / serve
```

- Empty registry is a no-op, so existing data directories are unaffected.
- Applied names are logged; `_migrations` identity is unchanged (file name
  verbatim, PocketBase Go history is never replayed or rewritten).
- A migration failure aborts startup before the listener exists; the process
  exits non-zero.
- `migrate up|down|history|create` keep using the same registry; there is no
  second list.
- Transaction scope: keep the existing `MigrationsRunner::up` semantics (one
  `BEGIN IMMEDIATE` transaction per migration, `crates/ferrobase-db/src/lib.rs`
  `transaction_immediate` / `up`). PocketBase wraps the pending set in one
  transaction; Ferrobase does not claim that all-or-nothing behavior. The
  observable failure contract is "serve does not listen and exits non-zero",
  which both provide.
- JS/TS files remain rejected; no JS→Rust runner, no `--automigrate`,
  `migrate collections` or `history-sync`.

### Acceptance

Design gates; **none of the first three is pinned by a test today** — the
startup step exists and is exercised by the CLI path, but no test asserts the
ordering or the no-listen-on-failure behavior yet:

- `serve_applies_registered_migrations_before_listen` — a test registry with
  one migration: the table/data exists before the first request, and
  `_migrations` has exactly one new row.
- `second_serve_does_not_reapply` — idempotent, no duplicate history.
- `migration_failure_aborts_before_listen` — injected failure; no socket, exit
  non-zero, no partial server.
- `go_builtin_history_is_not_replayed` — `npm run compat:go-boot` PASS.
- `js_migrations_are_still_rejected` — `serve`/`migrate` exit 1 with the
  existing message; covered by
  `explicit_js_migration_dir_names_the_flag_and_files`.
- `migrate_up_and_serve_share_one_registry` — true by construction
  (`system_migrations()` is used by both), not a separate test.

### Explicit limits

- No JavaScript/TypeScript migrations, no goja, no JS→Rust converter.
- No `--automigrate`, `migrate collections`, `migrate history-sync` or Go
  migration rollback.
- No migration file watching or hot reload.
- Per-migration, not per-set, transaction semantics (documented above).

## 4. Data semantics

### 4.1 Collection delete

PocketBase:

- pre-scans relation references **outside** the write transaction and returns
  their collection names (`core/collection_model.go:698-712`; the comment at
  `:700` explains the `SQLITE_LOCKED` reason);
- drops the view/record table and resaves dependent views inside a
  transaction (`:716-739`);
- rejects system collections (`:688-690`);
- the HTTP handler appends `probably due to existing reference in <names>` to
  the generic message (`apis/collection.go:150-180`).

Before this pass Ferrobase dropped the table and `_collections` row in one
transaction but did **not** scan references, and the API returned the bare
`Failed to delete collection`. Landed: the pre-scan runs outside the write
transaction, names the referencing collections in the API message
(`Failed to delete collection probably due to existing reference in …`) and the
delete still runs in one transaction with the cache reloaded after commit.

Decision:

1. Before the write transaction, call the existing collection-reference query
   equivalent (relation fields whose `collectionId` targets the collection,
   self-references included only when not excluded).
2. If references exist, fail with the reference names in the API message,
   matching PB's wording and ordering.
3. Otherwise delete in one transaction, resave dependent views, reload the
   collection cache only after commit.
4. Keep the system-collection and view-dependency errors.

### 4.2 Truncate

PocketBase's `TruncateCollection` (`core/collection_query.go:214-243`):

- rejects views (`:222-224`);
- runs one transaction;
- pages `RecordQuery(collection).Limit(500)` and calls `txApp.Delete(record)`
  for each record (`:229-244`), so cascade deletes, file cleanup and realtime
  effects run exactly as for a normal delete.

Before this pass Ferrobase called `truncate_table` (a bare `DELETE FROM`), so
files, cascade effects and realtime events were skipped. Landed: truncate pages
records (500, matching PocketBase) and deletes each through the record
delete/cascade path inside one `with_write_transaction`, returning the deleted
count and emitting the same delete effects; the first error rolls the whole
truncate back. The view rejection and the existing HTTP error text are kept.

### Acceptance

- `collection_delete_names_referencing_collections` — exact message suffix and
  reference order.
- `collection_delete_rolls_back_on_failure` — injected failure leaves table,
  row and cache untouched.
- `truncate_cascades_relations_and_files` — child rows and stored files are
  removed, matching a sequence of record deletes.
- `truncate_is_atomic` — failure mid-page leaves all records and files.
- `truncate_view_and_system_collections_match_pb`.
- `truncate_emits_delete_realtime_events` — count/order matches PB.
- Differential cases for both endpoints; 537/537 and 1,790 tests stay green.

## 5. Explicit product boundaries and accepted residuals

### Out of scope (product decisions)

| Surface | Reason |
|---|---|
| JavaScript runtime, JSVM, `pb_hooks`, `.js`/`.ts` migrations | ADR 0002 / ADR 0005; no goja |
| Go plugin ABI / dynamic loading | compile-time Rust `Plugin` only |
| Admin UI branding/assets | Ferrobase-branded dashboard is intentional (ADR 0004) |
| `ferrobase update` / self-update | no online update channel |
| Windows build/service integration | not a supported target |
| Installer auto-opening a browser | installer row/`.notify/` exist; browser launch does not |
| Hosted demo / custom domains | static site only |
| `--automigrate`, `migrate collections`, `history-sync`, Go migration rollback | compile-time migration model |
| `ferrobase_plugin_api::dbx` re-exporting internal `BuildContext` helpers | frozen public subset |

These are **not** work items. Reopening one is a new product decision, not a
gap in the current alignment.

### Accepted non-byte-alignable residuals

These are agreed with semantic evidence; they do not block the alignment
work and must not be re-opened as unexplained failures:

| Item | Accepted evidence |
|---|---|
| P1.1 multi-relation order | deterministic superset: same status/`totalItems`/id set/bodies, stable base-`id` tiebreaker (`REMAINING_ALIGNMENT.md` P1.1) |
| P1.3 SMTP text | status/envelope/stable suffix; MIME byte-identical after volatile-value normalization (`REMAINING_ALIGNMENT.md` P1.3) |
| P1.4 panic stack | same `500` and `[PANIC RECOVER]` prefix; Go's stack is non-deterministic (`REMAINING_ALIGNMENT.md` P1.4) |
| P1.8 WAL/SHM sidecar | runtime sidecar presence follows SQLite journal state; backups never include them (`REMAINING_ALIGNMENT.md` P1.8) |
| W14 ECDSA nonce | header/claims byte-identical; signature differs only by the random nonce, and both verify (`REMAINING_ALIGNMENT.md` W14) |
| `@random` | inherently random on both sides; compare metadata and page cardinality only (`docs/audit/query-fuzz-semantic.md:23`) |

## 6. Risks

1. **Template subset creep.** A "small" engine grows into `if`/`range` and
   then contextual escaping. Keep the accepted action set closed and fail
   closed; the fixed layout only needs define/template/field.
2. **CLI ordering/help drift.** Built-in help and exit codes are observable.
   Adding plugin commands must not reorder the built-ins.
3. **Startup migration ordering.** Applying migrations after bootstrap but
   before bind is a lifecycle change; a slow/failing migration delays or
   aborts startup. Keep it observable (log applied names, non-zero exit).
4. **Collection delete lock behavior.** The pre-scan must stay outside the
   write transaction, as PB notes, or WAL/SQLite lock errors reappear.
5. **Truncate volume.** Deleting 500 records at a time triggers hooks and
   realtime for every record; large collections become slower than a bare
   `DELETE`. This is the required semantics, not a regression to optimize
   away without evidence.
6. **Residual drift.** Accepted residuals are narrow; a new byte diff in one
   of them is a regression, not an extension of the acceptance.

## 7. Verification gates

- **Current merged tree `392fddd` (final combined gate, 2026-12-02):**
  `cargo test --workspace` **2,186
  passed / 0 failed / 10 ignored**;
  `cargo test -p ferrobase-template` **154 passed**; strict Go context corpus
  **196 = 193 pass + 3 P4 gaps**; `SKIP_BUILD=1
  PB_ROOT=/Users/zhangjingshi/Documents/projects/pocketbase npm run
  compat:oracle` **537/537 on both runs** (run1 and run2 identical; 0 failed,
  0 xfail, 0 skipped); clippy **exit 0, 0 warnings**; `fmt --check` **exit 0,
  no diff**; site build **40 pages PASS**. One standalone TLS test flake is
  tracked in `PARITY_STATUS.md` (test-level, not a gate failure). The previous
  trees `18034a4` (same workspace count) and `1d8bf0f` (2,083 tests, clean
  combined run) are historical.
- `cargo test --workspace`: historical merged-tree gate **1,790 passed / 0
  failed** (3 ignored); after the record/mailer/file/realtime/auto-backup hook
  merges, the integration branch reported **2,016 passed / 0 failed / 8
  ignored**, and the request-hooks commit adds **9** tests. The docs5 worktree
  re-ran the suite at **2,026 passed / 0 failed / 8 ignored**; the HTML
  text-context autoescaping commit `a121979` passed **2,051 / 0 / 9 ignored**,
  `122f1f8` passed **2,052 / 0 / 9 ignored**, `dd2b313` passed **2,053 / 0 / 9
  ignored**, the HTML attribute/script context commit `efa77ed` passed
  **2,055 / 0 / 9 ignored**, the API-level `RoutePlugin` commit `2221f4d`
  passed **2,056 / 0 / 9 ignored**, the CSS-context/URL-scheme commit
  `0df86e2` passed **2,057 / 0 / 9 ignored**, and the generic other-model write
  pipeline commit `3bdcfaa` passed **2,059 / 0 / 9 ignored**. Those are
  historical.
- `SKIP_BUILD=1 npm run compat:oracle`: **537/537 exact** on the immediate rerun
  at `3bdcfaa` (first run 536/537, only `import.unknown_field_type` body length
  341 vs 338, the known nondeterministic map-error text), 0 tracked xfail; also
  reported at `0df86e2`, `2221f4d`, `efa77ed`, `a121979`, `122f1f8`,
  `dd2b313` and the request-hooks commit.
- `SKIP_BUILD=1 npm run compat:go-boot`: PASS.
- `npm run drill:backup`: 72/72.
- Landed focused tests: mail-layout golden fixtures
  (`crates/ferrobase-api/src/mail_templates.rs`), template crate rendering
  (lib 84 + rendering 66 + context vectors 2 + doctests 2 = 154, including the
  load-time escape-engine suites, the Go corpus and the pre-P3W JS/CSS/URL
  regression tests), delete pre-scan
  (`collection_semantics.rs` reference
  messages) and truncate cascade/rollback
  (`truncate_pages_cascades_children_files_and_realtime`,
  `truncate_required_reference_rolls_back_everything`). The CLI `migrate` tests
  cover the shared registry, but **serve-startup migration
  ordering has no dedicated test**.
- Still open: **P4 named-template specialization** (3 corpus rows), the
  documented entity/HTML approximations and Go error text/columns (RFC 0005
  Appendix D), the W23 **storage/validation/SQL map boundary** and
  post-hydration map processing (the read path and create/update hooks
  themselves now use `Record`, `1d8bf0f` plus W23-T1..T6; architectural
  residual, not behavioral),
  caller-supplied TLS configuration, P0.3, P0.4 and the manual P0.2 `r5k`
  completeness/upload (`r5j` at `3bdcfaa` is stale; the macOS `r5k` pair is
  rebuilt from `1d8bf0f`, Linux still blocked). The API-level `RoutePlugin` HTTP
  extension point is
  recorded in [RFC 0002](0002-core-server-lifecycle.md), and the CLI-command
  registry is **N/A / not a PocketBase contract**, so it is not on the remaining
  list.
- `git diff --check` clean; docs and site content only in this pass.