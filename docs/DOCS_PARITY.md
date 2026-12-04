# Documentation parity with PocketBase

This document tracks how the Ferrobase documentation maps to the public
PocketBase documentation and where the content intentionally differs.

- **Ferrobase compatibility target:** PocketBase **v0.42.3** (`022d53e`).
- **PocketBase reference site:** <https://pocketbase.io/docs/> (the upstream
  site currently documents a newer release; newer-only behavior is not copied
  into Ferrobase docs without a matching implementation and test).
- **Capability verdict:** [PARITY_STATUS.md](PARITY_STATUS.md) separates the
  observable PocketBase contract (compatible) from the Go/JS extension ABI
  (intentionally different) and records the benchmark deviations.
- **Parity definition:** same information architecture and the same concepts,
  endpoints, parameters, response envelopes and operational guidance. Prose,
  examples and branding are written for Ferrobase; this is not a verbatim copy
  of the PocketBase documentation.

## Coverage snapshot

The site now carries 37 content pages (40 built HTML pages including the
landing and 404): 1 introduction, 7 How-to guides, 1
production guide, 10 Web API reference pages, 17 Rust extension pages and 1
FAQ. The PocketBase-only Go/JavaScript extension pages are either mapped to a
Rust equivalent or explicitly marked unsupported in the table below; adding a
page that describes an API Ferrobase does not expose would be worse than leaving
it out.

Expanded in December 2026 from the short "contract summary" pages to full
reference/guide depth. The API Records, API Collections, settings, logs,
authentication, files and relations pages are now comparable to their
PocketBase counterparts in section coverage and wire-level detail, while every
claim remains tied to the Rust handlers and the compatibility cases.

Editorial rule: the site pages describe Ferrobase behaviour in place — section
structure, endpoints, parameters, examples and errors. A page carries at most a
short compatibility note that names the target contract and links to the
evidence; side-by-side comparison tables, per-page difference lists and
per-suite coverage counters live in this repository's parity documents, not on
the documentation pages.

## Page map

| PocketBase page | Ferrobase page | Status |
|---|---|---|
| Introduction | [`intro.html`](../website/src/lib/content/intro.html) | Aligned, with a short compatibility section |
| How to use PocketBase | [`how-to-use.html`](../website/src/lib/content/how-to-use.html) | Aligned |
| Collections | [`collections.html`](../website/src/lib/content/collections.html) | Aligned |
| API rules and filters | [`api-rules-and-filters.html`](../website/src/lib/content/api-rules-and-filters.html) | Aligned |
| Authentication | [`authentication.html`](../website/src/lib/content/authentication.html) | Aligned |
| Files upload and handling | [`files-handling.html`](../website/src/lib/content/files-handling.html) | Aligned |
| Working with relations | [`working-with-relations.html`](../website/src/lib/content/working-with-relations.html) | Aligned |
| Extending PocketBase | [`use-as-framework.html`](../website/src/lib/content/use-as-framework.html) | Rust plugin model replaces Go/JS: core `Plugin` for state/hooks plus API-level `RoutePlugin` for HTTP routes and `OnServe` |
| Going to production | [`going-to-production.html`](../website/src/lib/content/going-to-production.html) | Aligned |
| FAQ | [`faq.html`](../website/src/lib/content/faq.html) | Ferrobase-specific |
| API Records | [`api-records.html`](../website/src/lib/content/api-records.html) | Aligned |
| API Realtime | [`api-realtime.html`](../website/src/lib/content/api-realtime.html) | Aligned |
| API Files | [`api-files.html`](../website/src/lib/content/api-files.html) | Aligned |
| API Collections | [`api-collections.html`](../website/src/lib/content/api-collections.html) | Aligned |
| API Settings | [`api-settings.html`](../website/src/lib/content/api-settings.html) | Aligned |
| API Logs | [`api-logs.html`](../website/src/lib/content/api-logs.html) | Aligned |
| API Backups | [`api-backups.html`](../website/src/lib/content/api-backups.html) | Aligned |
| API Crons | [`api-crons.html`](../website/src/lib/content/api-crons.html) | Aligned |
| API SQL | [`api-sql.html`](../website/src/lib/content/api-sql.html) | Aligned |
| API Health | [`api-health.html`](../website/src/lib/content/api-health.html) | Aligned |

## Extension pages

PocketBase ships two extension stacks (Go and JavaScript). Ferrobase has one
compile-time Rust stack, so the page names are not identical.

| PocketBase Go/JS page | Ferrobase Rust page | Status |
|---|---|---|
| Overview | [`rust-overview.html`](../website/src/lib/content/rust-overview.html) | Aligned concept, Rust ABI |
| Event hooks | [`rust-event-hooks.html`](../website/src/lib/content/rust-event-hooks.html) | ABI v3 with **88** `HookKind` variants covering all PocketBase runtime hooks: lifecycle, settings (reload + list/update request), backups, the full collection lifecycle (validate/create/update/delete/execute/after-success/after-error) and collection requests (view/create/update/delete/list/import), model, record (HTTP + `RecordService`), record validate/execute/enrich/query, the five request-level record hooks (HTTP), record mailer flows, the twelve auth hooks, batch request, mailer, file and realtime. Model hooks cover records, collection writes, `_logs` request-activity rows and arbitrary tables through `App::write_other_model` (`_logs` is one consumer; the helper wraps the caller's SQL write with the action's before/validate/execute and after-success/error slots). Auto-backup fires `on_backup_create`; the five `OnRecord*Request` hooks fire at the start of the HTTP REST handlers, before body/query/row work ([RFC 0003](rfc/0003-record-service-and-proxy.md)) |
| Database | [`rust-database.html`](../website/src/lib/content/rust-database.html) | Aligned |
| Record operations | [`rust-record-operations.html`](../website/src/lib/content/rust-record-operations.html) | Public `Record` + `RecordService` find/save/delete in `ferrobase-api`; `ferrobase_api::plugin_api` re-exports `Record`/`RecordService`/`RecordAppExt` and `RecordService::transaction` is the atomic (`BEGIN IMMEDIATE`) multi-save unit (no batch handle needed); record hooks fire from the shared pipeline (HTTP + service) in ABI v3 and request-level hooks fire on the HTTP path; staged file uploads in `save` reuse the multipart selection/validation/storage pipeline and metadata-only files return `400`. The W23 HTTP read path hydrates through `Record` (`3c92f9b`: `row_to_record` → `Record::from_data`, `to_api_map` at the boundary), and W23-T1..T6 made the create/update hook/validation payloads and the auth password/tokenKey merge Record-aware (`177bd26`, `f702d9c`, `01e0955`, `c353a41`, `03b2124`, `2a16bfe`/`2a16bfe`), with hook payloads carrying the bcrypt hash like PocketBase. Residual: the **storage/validation/SQL boundary still assembles/merges `Map<String, Value>`** and post-hydration read processing (expand/visibility/fields) still runs on maps — an **architectural boundary residual, not a behavioral parity gap**; no byte-level `Record` purity ([RFC 0003](rfc/0003-record-service-and-proxy.md)) |
| Collection operations | [`rust-collections.html`](../website/src/lib/content/rust-collections.html) | Aligned |
| Migrations | [`rust-migrations.html`](../website/src/lib/content/rust-migrations.html) | Aligned; JavaScript migrations intentionally unsupported |
| Jobs scheduling | [`rust-jobs-scheduling.html`](../website/src/lib/content/rust-jobs-scheduling.html) | Aligned |
| Sending emails | [`rust-sending-emails.html`](../website/src/lib/content/rust-sending-emails.html) | Aligned; `App::send_mail` fires `on_mailer_send` |
| Routing | [`rust-routing.html`](../website/src/lib/content/rust-routing.html) | Host API implemented: `ServerBuilder` lifecycle (bind → OnServe → freeze → accept → terminate), `ServeEvent`/`ServeTls`, `RouteTable`/`RouteContext`/`Response` and the declarative host `RouteSpec` (`get`/`post`/`put`/`patch`/`delete`/`route(MethodSet, …)` plus `with_auth`/`named`/`body_limit`, installed with `route_spec`/`route_specs` into the same table, validation, layers and manifest); the HTTPS CLI path now uses `prepare_with_listener` so OnServe runs there after bind, while TLS/ACME termination stays in the CLI; the API-level compile-time `RoutePlugin` trait (`name`/`routes`/`on_serve`, installed with `ServerBuilder::route_plugin`) is implemented and core `Plugin` stays registration-only; caller-supplied TLS configuration remains ([RFC 0002](rfc/0002-core-server-lifecycle.md)) |
| Rendering templates | [`rust-templates.html`](../website/src/lib/content/rust-templates.html) | Rust `text/template` subset implemented; fixed mail layout renders through it with byte-identical fixtures; per-collection bodies stay placeholder substitution; `TemplateKind::Html` now runs Go's **load-time escape pass** (PARSER-P3E/P3W; the runtime `HtmlState`/`JsState`/`CssState` tracker is deleted, RFC 0005): literal text is rewritten (comments deleted, `<` escaped, JS/CSS comment handling, JS-literal defanging) and every action carries Go's ordered escaper chain — `attrTypeMap` dispatch, `attrEscaper`/no-space tables, `cssEscaper`/`cssValueFilter`, RCDATA, `srcset`, meta-content/name/comment filters, and `urlFilter`→`urlNormalizer`→`urlEscaper` by URL part. `Value::Html` follows Go's content types (**H2**; H1 rejected because it keeps G19 open): not tag-stripped in text/RCDATA, tag-stripped in attributes, URL-filtered/JSON-escaped in URL/JS. Strict Go corpus **196 cases = 193 pass + 3 P4 gaps**; template package **154 tests**. Remaining limits: **P4 named-template specialization** (a reachable `{{template}}` returns `ErrOutputContext`), the **documented entity/HTML approximations** (`unescape_html` numeric + XML named set only; `srcset` comma split; no HTML5 tree construction; `on*` node-rest entity decoding; regexp heuristic), and **Go error text/columns** (`EscapeCode` + line + template, not `file:line:col`). A general `App::render` remains absent ([RFC 0004](rfc/0004-extension-surfaces.md), [RFC 0005](rfc/0005-template-context-parser.md)) |
| Console commands | [`rust-console.html`](../website/src/lib/content/rust-console.html) | **N/A — not a PocketBase contract**: v0.42.3 exposes no `OnConsole`/CLI-command extension point; Ferrobase's fixed clap CLI covers the supported commands. No dynamic registry exists ([RFC 0004](rfc/0004-extension-surfaces.md)) |
| Realtime messaging | [`rust-realtime.html`](../website/src/lib/content/rust-realtime.html) | Aligned; realtime connect/subscribe/message hooks exposed |
| Filesystem | [`rust-filesystem.html`](../website/src/lib/content/rust-filesystem.html) | Aligned; file download/token hooks exposed |
| Logging | [`rust-logging.html`](../website/src/lib/content/rust-logging.html) | Aligned |
| Testing | [`rust-testing.html`](../website/src/lib/content/rust-testing.html) | Aligned |
| Miscellaneous | [`rust-miscellaneous.html`](../website/src/lib/content/rust-miscellaneous.html) | Aligned |
| Record proxy | [`rust-record-proxy.html`](../website/src/lib/content/rust-record-proxy.html) | Rust-native `RecordProxy`/`ProxyRecord` plus the `#[derive(RecordProxy)]` macro implemented under W23 (no Go reflection); `RecordService` wired and record hooks fire for HTTP + service; W23-T1..T6 made the create/update hooks and auth merge Record-aware; staged file uploads in `save` implemented (create/update via the shared pipeline); `ferrobase_api::plugin_api` re-exports `Record`/`RecordService`/`RecordAppExt`; the W23 HTTP read path hydrates through `Record` (`3c92f9b`) and the remaining internal residual is the **storage/validation/SQL map boundary plus post-hydration map processing** (architectural, not behavioral) ([RFC 0003](rfc/0003-record-service-and-proxy.md)) |
| Sending HTTP requests (JS) | — | JS-only; use a Rust HTTP client such as `reqwest` in your plugin |
| Types reference (JS) | — | JS-only; Rust types are checked at compile time |

## Documented deviations

These are intentional, code-verified differences. Most are described in place
on the relevant page as ordinary behaviour; the list below is the audit trail:

- `api-collections`: collection `?fields=` projection is not applied; a
  bad/expired token on write methods is rejected with
  `Missing or invalid authentication.` (the GET/HEAD path keeps the route
  message).
- `api-files` / `files-handling`: stored files emit no `ETag` (Last-Modified /
  `If-Modified-Since` only); non-protected files are public; a file token
  identifies the viewer and is evaluated against the target record's
  `viewRule`, not scoped to one record.
- `api-realtime`: topics are `<collection>/<recordId>` / `<collection>/*`, not
  `collections/<name>/*`; subscription options are a JSON `options` parameter.
- `api-rules-and-filters`: `:changed` parses but is inert for record rules;
  `:upper` is a Ferrobase extension.
- `api-sql`: SQL can write (not read-only); `execTime` is integer milliseconds;
  multi-statement scripts are accepted.
- `rust-overview`: routing and record operations have real extension APIs
  (`ServerBuilder`, the declarative host `RouteSpec`, the API-level
  `RoutePlugin` trait, `RecordService` with `transaction`, ABI v3 hook kinds,
  mailer/file/realtime/auto-backup hooks, and the `ferrobase_api::plugin_api`
  facade re-exporting `Record`/`RecordService`/`RecordAppExt`). Core
  `ferrobase_core::Plugin` stays registration-only (`name`/`register`); HTTP
  routes come from `ferrobase_api::server::RoutePlugin`, and a plugin may
  implement both. `OnServe` hooks run by PocketBase priority
  (`on_serve_with_priority`/`on_serve_priority`, stable ties). What remains is
  **P4 named-template specialization** (3 strict-corpus rows; a reachable
  `{{template}}` returns `ErrOutputContext`), the **documented entity/HTML
  approximations** (`unescape_html` numeric + XML named entities only;
  `srcset` comma split; no HTML5 tree construction; `on*` node-rest entity
  decoding; regexp heuristic) and **Go error text/columns** (`EscapeCode` +
  line + template, not `file:line:col`); the HTML engine itself is now
  load-time (RFC 0005), not a runtime tracker. Also remaining: the W23
  storage/validation/SQL map boundary and post-hydration map processing (the
  read path and create/update hooks themselves now use `Record`, `3c92f9b` plus
  W23-T1..T6; architectural residual, not behavioral), and caller-supplied TLS
  configuration. The request-level record hooks have landed
  on the HTTP path; model hooks cover records, collection writes, `_logs`
  request-activity rows and arbitrary tables through `App::write_other_model`;
  event-hook `Hook`/`AsyncHook` priority ordering is
  implemented; the CLI-command registry is not a PocketBase contract. The JS
  `$http` and types surfaces are not planned.
- `rust-migrations`: JavaScript/TypeScript migrations are rejected; `serve`
  **does** apply the compiled Rust migration registry after bootstrap and before
  listening (one transaction per migration); `--automigrate` remains a no-op.

## What "aligned" means here

- Every endpoint, query parameter, response envelope and error shape exposed by
  Ferrobase for that area is documented.
- Examples are runnable with `curl` against a local server; client examples use
  the official PocketBase SDKs, not an unpublished Ferrobase package.
- Ferrobase-specific behavior (Rust plugins, no JS runtime, no Go plugin ABI,
  branding, target version) is called out explicitly.
- Claims are checked against `crates/ferrobase-api`, `crates/ferrobase-core`,
  the compatibility cases and the generated inventories in `docs/generated/`.

## Low-level implementation

Content parity is separate from implementation parity. The data-access,
runtime and third-party dependency comparison lives in
[`audit/low-level-alignment.md`](audit/low-level-alignment.md), with the
query-layer design in [`rfc/0001-dbx-layer.md`](rfc/0001-dbx-layer.md). The
in-scope core-alignment records are
[RFC 0002](rfc/0002-core-server-lifecycle.md) (server lifecycle and plugin
routes), [RFC 0003](rfc/0003-record-service-and-proxy.md) (record model,
`RecordService`, W22/W23) and [RFC 0004](rfc/0004-extension-surfaces.md)
(templates, CLI, migrations, data semantics). The host lifecycle, record
service/hooks (HTTP + service), request-level record hooks, model hooks
(records, collection writes, `_logs` request-activity rows and arbitrary tables
through `App::write_other_model`), the `record_service` transaction scope, the
`ferrobase_api::plugin_api` facade, mailer/file/
realtime hooks, auto-backup hook, the **load-time Go `html/template` escape
engine** (text rewriting, comment removal, `attrTypeMap` dispatch, JS/CSS/URL/
RCDATA/srcset escaper chains, branch joins and escape-error codes; the runtime
tracker is deleted), W23-T1..T6 create/update Record-awareness, template
mail layout, HTTP read-path hydration through `Record` (`3c92f9b`), startup
migrations and
delete/truncate semantics have landed, including the API-level compile-time
`RoutePlugin` trait for routes and `OnServe` (core `Plugin` stays
registration-only; `OnServe` hooks run by PocketBase priority). Still open:
**P4 named-template specialization** (3 strict-corpus rows), the **documented
entity/HTML approximations** and **Go error text/columns** (RFC 0005 Appendix
D), the W23 **storage/validation/SQL map boundary** and post-hydration map
processing (architectural, not behavioral), and caller-supplied TLS
configuration; none are described as shipped behavior.
Event-hook `Hook`/`AsyncHook` priority ordering is implemented; the CLI-command
registry is **N/A / not a PocketBase contract**.

## Maintenance

When PocketBase publishes a new release, compare its docs navigation with the
table above, then update the affected pages and the compatibility target. Do
not copy a page only because upstream added it: first verify the behavior in
Ferrobase and add a differential case. The page bodies live in
`website/src/lib/content/`; navigation and ordering live in
`website/src/lib/content/pages.json`, `pages.js` and `website/src/lib/site.js`.
