# RFC 0004 — Extension surfaces: templates, CLI, migrations and data semantics

- **Status:** Accepted design (2026-12-02); foundations implemented, remaining
  integration in progress (updated 2026-12-02).
- **Baseline:** Ferrobase `feat/core-docs`; PocketBase v0.42.3.
- **Related:** [RFC 0002](0002-core-server-lifecycle.md),
  [RFC 0003](0003-record-service-and-proxy.md),
  [`../REMAINING_ALIGNMENT.md`](../REMAINING_ALIGNMENT.md),
  [`../PARITY_STATUS.md`](../PARITY_STATUS.md),
  [`../DOCS_PARITY.md`](../DOCS_PARITY.md).
- **Scope:** design record plus an implementation status note. This RFC is not a
  completion claim.

## Implementation status (2026-12-02)

- **Landed:** the Rust `text/template` subset crate (`ferrobase-template`, with
  registry/renderer/tests); the collection-delete relation reference pre-scan
  with named references; truncate via the record delete/cascade path inside one
  transaction. Coverage lives in `crates/ferrobase-template/tests/rendering.rs`,
  `crates/ferrobase-core/src/collections.rs` and
  `crates/ferrobase-api/src/cascade.rs`.
- **Not landed:** wiring the template subset into the fixed mail layout/auth
  mails (`mail_templates.rs` still does literal placeholder substitution), the
  two-phase CLI command registry, and the `serve` startup-migration/CLI wiring.
  JavaScript migrations stay rejected and the product boundaries below are
  unchanged.

PocketBase references are `path:line` in the v0.42.3 tree. Ferrobase
references are the current worktree.

## Decision summary

1. **Templates.** Per-collection email bodies are **not** Go templates; they
   are placeholder substitution. The fixed HTML layout is a small
   `text/template` program. Ferrobase executes it with a Rust-native
   `text/template` subset, not `html/template` contextual autoescaping. The
   wire contract does not change.
2. **CLI.** PocketBase v0.42.3 has no `OnConsole`; commands are added by
   mutating `RootCmd` before `Execute`. Ferrobase uses a two-phase command
   registry (collect, then build/validate/dispatch once). There is no dynamic
   plugin ABI and no command added after dispatch.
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

Ferrobase currently reproduces the bytes with a `format!` concatenation of a
hardcoded head/body/tail (`crates/ferrobase-api/src/mail_templates.rs:13`,
`:18-96`). That is byte-correct today but is not a layout interpreter, so it
cannot follow the fixed layout program and duplicates the Go template by hand.

### Decision

Add a Rust-native `text/template` subset used only for the fixed mail layout:

- supported: literal text, `{{define "name"}}…{{end}}`,
  `{{template "name" .}}`, `{{.Field}}`, `{{.}}` and `{{/* comment */}}`;
- `HTMLContent` is a distinct `RawHtml` value inserted verbatim; there is no
  contextual escaping and no `html/template` port;
- unsupported actions (`if`, `range`, `with`, pipelines, function calls,
  `{{block}}`, `{{printf}}`, …) are a **parse error at startup**, not a
  runtime surprise;
- the parsed template set is compiled once (`OnceLock`) and shared; rendering
  is pure and allocation-light;
- per-collection bodies remain placeholder substitution and are still
  inserted as raw HTML, exactly as `template.HTML` does in Go.

No public plugin template API is added. The subset is an implementation detail
of the mail layout; exposing a general renderer would be a larger, separately
versioned extension surface.

### Acceptance

- Byte-identical MIME for verification, password reset, email change, OTP and
  auth-alert mails, plus `/api/settings/test/email`; compare against captured
  Go output.
- `unsupported_template_action_is_a_startup_error`.
- `html_content_is_not_contextually_escaped` — a body containing `<script>`
  and `&` renders unchanged, matching `template.HTML`.
- `placeholder_substitution_is_unchanged` — existing `{RECORD:*}` and
  `{TOKEN}` cases keep their exact bytes.
- No new dependency; no `html/template`-style escaping code.

### Explicit limits

- Not a general template engine for plugins.
- No loops, conditionals, pipelines, functions or nested data traversal.
- No context-sensitive escaping, no automatic URL/JS/CSS sanitization.
- The layout source is fixed; user input never becomes a template.

## 2. CLI command registry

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

Use a **two-phase registry**, not a dynamic ABI:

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

Ferrobase today:

- `serve` bootstraps but never applies `system_migrations()`
  (`crates/ferrobase-cli/src/main.rs:505-506`);
- the registry is intentionally empty and documents that migrations are
  opt-in (`crates/ferrobase-cli/src/migrations.rs:1-57`);
- `migrate up|down|history|create` already runs that registry manually
  (`crates/ferrobase-cli/src/migrate.rs`);
- every schema-applying command rejects `.js`/`.ts` files loudly
  (`migrate.rs:69`, used by `serve` at `main.rs:491`).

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
  transaction per migration, `crates/ferrobase-db/src/lib.rs:1639-1672`).
  PocketBase wraps the pending set in one transaction; Ferrobase does not
  claim that all-or-nothing behavior. The observable failure contract is
  "serve does not listen and exits non-zero", which both provide.
- JS/TS files remain rejected; no JS→Rust runner, no `--automigrate`,
  `migrate collections` or `history-sync`.

### Acceptance

- `serve_applies_registered_migrations_before_listen` — a test registry with
  one migration: the table/data exists before the first request, and
  `_migrations` has exactly one new row.
- `second_serve_does_not_reapply` — idempotent, no duplicate history.
- `migration_failure_aborts_before_listen` — injected failure; no socket, exit
  non-zero, no partial server.
- `go_builtin_history_is_not_replayed` — `npm run compat:go-boot` PASS.
- `js_migrations_are_still_rejected` — `serve`/`migrate` exit 1 with the
  existing message.
- `migrate_up_and_serve_share_one_registry`.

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

Ferrobase today drops the table and `_collections` row in one transaction
(`crates/ferrobase-core/src/collections.rs:248-276`) but does **not** scan
references, and the API returns the bare
`Failed to delete collection` (`crates/ferrobase-api/src/collections.rs:886-891`).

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

Ferrobase today calls `truncate_table` (bare `DELETE FROM`) in
`crates/ferrobase-core/src/collections.rs:279-289`; the API wraps errors with
PB's message (`crates/ferrobase-api/src/collections.rs:122-128`). Files,
cascade effects and realtime events are therefore skipped.

Decision: implement truncate through the record delete/cascade path from RFC
0003:

- one `with_write_transaction`;
- page records (500, matching PB) and delete each through
  `RecordService::delete`/the cascade path;
- return the deleted count; emit the same delete effects in the same order;
- rollback on the first error (no partial truncate);
- keep the view rejection and the existing HTTP error text.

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

- `cargo test --workspace`: **1,790 passed / 0 failed**.
- `SKIP_BUILD=1 npm run compat:oracle`: **537/537 exact**, 0 tracked xfail.
- `SKIP_BUILD=1 npm run compat:go-boot`: PASS.
- `npm run drill:backup`: 72/72.
- New focused tests for templates, CLI registry, startup migrations, delete
  pre-scan and truncate cascade/atomicity.
- `git diff --check` clean; no code changes in this RFC.