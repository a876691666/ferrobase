# RFC 0003 — An authoritative Record model, RecordService and the W23 proxy

- **Status:** Accepted design (2026-12-02); model, proxy, `RecordService`,
  record hooks, the request-level `OnRecord*Request` hooks, the typed
  `RecordProxy` derive, the model hooks (records, collection writes, `_logs`
  request-activity rows and arbitrary tables through
  `App::write_other_model`), staged file
  uploads in `save`, the `ferrobase_api::plugin_api` re-export, the public
  `RecordService::transaction` and the HTTP read-path hydration through
  `Record` (`1d8bf0f`) implemented. W22 is closed. W23 behavior is landed:
  read-path hydration and the W23-T1..T6 create/update hook + auth-merge
  Record-awareness (`42b3800`, `fea1dfd`, `0b5853f`, `ba7213a`, `7e57c0f`,
  `18034a4`/`2e5b9d8`). The only W23 residual is **architectural** — the
  storage/validation/SQL params and response boundary still assemble/merge
  `Map<String, Value>`, and post-hydration read processing
  (expand/visibility/fields) still runs on maps; no byte-level `Record` purity
  is claimed (updated 2026-12-02).
- **Baseline:** Ferrobase merged tree `392fddd` (the design was accepted at
  `3bdcfaa`); PocketBase v0.42.3.
- **Related:** [RFC 0002](0002-core-server-lifecycle.md),
  [RFC 0004](0004-extension-surfaces.md),
  [`../REMAINING_ALIGNMENT.md`](../REMAINING_ALIGNMENT.md) W22/W23,
  [`../PARITY_STATUS.md`](../PARITY_STATUS.md).
- **Scope:** design record plus an implementation status note. The design text
  is annotated where the landed implementation deviates; it is not a completion
  claim.

## Implementation status (2026-12-02)

- **Landed — model and proxy:** `ferrobase-record` with `Record`, `RecordData`,
  typed accessors, `RecordProxy` and `ProxyRecord` (Rust-native, no Go
  reflection).
- **Landed — `RecordService`:** public `find_by_id`, `find_by_id_with_expand`,
  `save` and `delete` in `ferrobase-api::record_service`, over the shared HTTP
  pipeline; `save_proxy_record`/`delete_proxy_record` are the proxy helpers.
  `find_by_id` is a raw point read that bypasses `viewRule` (Go's
  `FindRecordById`); custom data is not persisted because `save` serialises
  through `Record::json`.
- **Landed — staged file uploads:** `ferrobase_record::StagedFile` can carry
  bytes (`with_bytes`; `#[serde(skip)]`, `size` kept in sync). `save` feeds
  them through the shared `apply_uploads` selection/validation/storage path used
  by multipart HTTP. On create it assigns an id when needed, stores the selected
  files first and persists the generated names through
  `create_record_internal`; if that later create fails it removes the stored
  files and empty record directories. On update it hands the plain
  `UploadPart`s to `update_record_with_rules`, which keeps the existing row's
  files for `field+`/append semantics and owns cleanup. Metadata-only staged
  files (no bytes) still return `400 "Staged file uploads require bytes."`;
  validation failures use the ordinary nested
  `Failed to create/update record.` envelopes.
- **Landed — hooks and ABI v3, both paths:** `AppHooks` has
  `on_record_create` / `_success` / `_error`, `on_record_update*` and
  `on_record_delete*` (`AsyncHook`). `ferrobase-plugin-api` `ABI_VERSION` is
  **3** and `HookKind` lists exactly: `Bootstrap`, `BootstrapClear`,
  `Terminate`, `SettingsReload`, `BackupCreate`, `BackupRestore`,
  `CollectionCreate`, `CollectionUpdate`, `CollectionDelete`, `RecordCreate`,
  `RecordUpdate`, `RecordDelete`, `RecordCreateRequest`, `RecordUpdateRequest`,
  `RecordDeleteRequest`, `RecordsListRequest`, `RecordViewRequest`,
  `ModelValidate`, `ModelCreate`, `ModelCreateExecute`,
  `ModelAfterCreateSuccess`, `ModelAfterCreateError`, `ModelUpdate`,
  `ModelUpdateExecute`, `ModelAfterUpdateSuccess`, `ModelAfterUpdateError`,
  `ModelDelete`, `ModelDeleteExecute`, `ModelAfterDeleteSuccess`,
  `ModelAfterDeleteError`, `MailerSend`, `FileDownload`, `FileToken`,
  `RealtimeConnect`, `RealtimeSubscribe`, `RealtimeMessageSend` (36 variants).
  `crates/ferrobase-api/src/record_hooks.rs` triggers the pipeline record hooks
  from the
  **shared record pipeline**, so HTTP `POST`/`PATCH`/`DELETE` and
  `RecordService` both fire each slot exactly once.
- **Landed — request-level hooks:** `ferrobase-core::RecordRequestEvent` plus
  `on_record_create_request`, `on_record_update_request`,
  `on_record_delete_request`, `on_records_list_request` and
  `on_record_view_request`. The HTTP REST handlers trigger them before body
  parsing, query parsing or row loading; a handler error maps to PocketBase's
  generic `500`. They are distinct from the pipeline hooks and do not fire for
  `RecordService` calls.
- **Landed — typed projection:** `ferrobase-record-derive` provides
  `#[derive(RecordProxy)]` with explicit `#[pb(collection = "...")]` and
  `#[pb(field = "...")]` attributes; it generates the trait impl plus typed
  `from_record`/`apply_to_record` helpers. Supported field types are `String`,
  `bool`, `i64`, `f64`, `Vec<String>`, `serde_json::Value`,
  `chrono::DateTime<Utc>` and `Option` of those. There is no reflection and no
  schema inference.
- **Landed — plugin facade and transaction (`b13673e`, `3ed9843`):**
  `ferrobase_api::plugin_api` re-exports `Record`, `RecordService` and
  `RecordAppExt`, so a compiled extension uses a stable facade instead of
  internal module paths. The frozen `ferrobase-plugin-api` crate cannot depend
  on core/api without a dependency cycle, so `ferrobase_api` is the facade;
  this is **not** a new plugin ABI version (the hook kinds stay ABI v3).
  `RecordService::transaction` runs a future inside one `BEGIN IMMEDIATE`
  scope using the database layer's task-local transaction routing: nested
  record calls reuse the scope, `Ok` commits and `Err` rolls back every record
  write. Coverage:
  `transaction_rolls_back_all_record_writes_on_error` in
  `crates/ferrobase-api/tests/record_service.rs` (a valid first insert and an
  invalid second save leave zero rows). **The transaction handle is closed; a
  separate batch handle is not needed because one transaction is the unit.**
- **Landed — HTTP read-path hydration (`1d8bf0f`):** `row_to_record` decodes a
  SQL row and hydrates through `Record::from_data`; list/view/update/delete/
  expand convert with the new `Record::to_api_map()` only at the HTTP boundary;
  `query_one_map`/the unchanged `query_one_by_id` keep non-HTTP consumers (auth
  lookups, file/view probes, `RecordService`) on the map shape. Wire output is
  unchanged and the oracle stayed **537/537** (wire risk **LOW**).
- **Still partial:** the create/update **write** pipelines still assemble/merge
  `Map<String, Value>` (including the auth password/tokenKey merge), and
  post-hydration read processing (expand/visibility/fields) still runs on maps;
  **no byte-level purity is claimed**. Event-hook `Hook`/`AsyncHook`
  priority ordering is implemented. The
  record-pipeline model hooks (`OnModel*`) are wired and tested for records,
  collection writes and `_logs` request-activity rows; custom data is
  still not persisted.
- **Evidence:** `crates/ferrobase-api/tests/record_hooks.rs` (eight tests:
  HTTP before/success/error ordering, validation/rule failure, `RecordService`
  parity, collection tagging, and hook-error semantics),
  `crates/ferrobase-api/tests/model_hooks.rs` (nine tests),
  `crates/ferrobase-api/src/request_log.rs` unit tests (including
  `request_logs_fire_other_model_create_hooks`, which binds
  `on_model_create` tagged `_logs` and observes the logger's rows),
  `crates/ferrobase-api/tests/request_hooks.rs` (nine tests: per-operation
  aborts, list/view, tags and coexistence with the pipeline hooks),
  `crates/ferrobase-api/tests/record_service.rs` (14 tests, including
  create-with-bytes, update/replace-with-bytes and the transaction rollback),
  `crates/ferrobase-api/tests/plugin_api.rs` (the facade imports),
  `crates/ferrobase-record/src/tests.rs` and the crate unit tests. **Current
  evidence at the merged tree `392fddd` (final combined gate, 2026-12-02):**
  `cargo test --workspace` **2,186 passed / 0 failed / 10 ignored**;
  `cargo test -p ferrobase-template` **154 passed**; strict context corpus
  **196 = 193 + 3 P4**; curated oracle **537/537 on both runs** (run1 and run2
  identical; 0 failed, 0 xfail, 0 skipped); clippy **exit 0, 0 warnings**;
  `fmt --check` **exit 0, no diff**. One standalone TLS test flake is tracked
  in `PARITY_STATUS.md` (test-level, not a gate failure). The previous tree
  `18034a4` reported the same workspace count (now historical); `1d8bf0f`
  reported 2,083 tests and a clean combined run (historical). The `3bdcfaa`
  numbers
  (**2,059 / 0 / 9**, oracle 536/537 then 537/537) are historical, as are the
  integration branch's **2,016 / 0 / 8 ignored**, the docs5 worktree's
  **2,026 / 0 / 8 ignored**, and the staged-upload commit `6e6c39c`'s
  **2,047 / 0 / 9**.

PocketBase references are `path:line` in the v0.42.3 tree.

## Decision summary

1. **W23 is in scope.** The previous "intentional non-goal" classification is
   superseded by this RFC. W22 (public `app.Save`-equivalent pipeline) follows
   W23 and remains blocked by it.
2. Add `ferrobase-record`, an authoritative record model used by core HTTP
   handlers, jobs and — eventually — the public plugin API.
3. The model is **Rust-native**: explicit traits and compile-time projection.
   It does **not** reproduce Go reflection or `interface{}`-style dynamic
   dispatch.
4. W23's dynamic proxy is a typed Rust wrapper over the authoritative record
   (`RecordProxy`), not a JavaScript object and not a `serde_json::Value`
   alias.
5. `RecordService` centralises validation, rules, hooks, file handling,
   cascade and realtime effects. HTTP handlers become bind/authenticate/
   serialize adapters.
6. The extraction is staged and must keep the HTTP contract byte-identical at
   every stage. No big-bang rewrite.
7. Public plugin record hooks and the pipeline are a later phase and require
   an ABI version bump; hooks are added only when they actually fire. **Landed:**
   ABI v3 and the `RecordCreate`/`RecordUpdate`/`RecordDelete` kinds fire from
   the shared pipeline (HTTP and `RecordService`), and the five
   `OnRecord*Request` kinds fire from the HTTP handlers. The `RecordProxy`
   derive macro landed in `ferrobase-record-derive`. The 13 `Model*` kinds are
   in ABI v3 and fire from the same record pipeline for create/update/delete
   (records, collection writes and `_logs` request-activity rows), and
   `App::write_other_model` covers arbitrary other tables. **Closed:** the
   plugin-facing `Record`/`RecordService` re-export via
   `ferrobase_api::plugin_api` (`b13673e`) and the public transaction
   `RecordService::transaction` (`3ed9843`); a separate batch handle is not
   needed because one record transaction is the unit.

## Context and current state

PocketBase's record path is a real model plus an event pipeline:

| Concern | PocketBase v0.42.3 | Ferrobase today |
|---|---|---|
| Record type | `core/record_model.go:41-53` (`collection`, `originalData`, `data` store, `expand`) | `ferrobase_record::Record` (collection, id, sorted data, original snapshot, expand, staged-file metadata plus optional upload bytes). HTTP reads hydrate `row_to_record` through `Record::from_data` and convert with `to_api_map` at the boundary (`crates/ferrobase-api/src/records.rs`, `1d8bf0f`) |
| Dynamic field access | `Record.Get` / `Record.Set` with field normalization (`core/record_model.go:895-948`) | `Record::get`/`set` with collection-field normalization plus typed accessors; HTTP handlers still use `Map` indexing with per-handler coercion |
| Projection | `RecordQuery` uses `reflect` to fill `*Record` / `RecordProxy` slices (`core/record_query.go:19`, `:95-165`, `:184-190`) | explicit `RecordProxy` trait, generic `ProxyRecord`, and the `#[derive(RecordProxy)]` macro; no reflection; HTTP hydrates through `Record` and still runs expand/visibility/fields on maps |
| Proxy | `core.RecordProxy` / `BaseRecordProxy` (`core/record_proxy.go:8-31`) | `ferrobase_record::{RecordProxy, ProxyRecord, TableName}` |
| Create/update/delete | create/update at `core/db.go:265-448`, delete at `:110-170`: validate → model event → execute → after-success/error; after hooks are delayed to transaction completion (`:343-363`, `:427-447`, delete `:152-168`) | public `RecordService` reuses `create_record_internal`, `update_record_with_rules` and `delete_record_with_rules`/cascade; staged uploads reuse `apply_uploads` (create) and the update pipeline's upload handling, exactly as multipart HTTP does; the HTTP handlers still call those internals directly |
| Hook surface | `OnModel*` plus record-proxy `OnRecord*` (`core/app.go:1025-1120`), bridged at priority `-99` (`core/record_model.go:57-230`) | `AppHooks` has the before/success/error record slots (`AsyncHook`), the five request-level `RecordRequestEvent` slots and the 13 `on_model_*` slots (`ModelEvent`/`ModelErrorEvent`). `HookKind` has `RecordCreate`/`RecordUpdate`/`RecordDelete`, the request kinds and the `Model*` kinds in ABI v3. `record_hooks.rs` fires both the record and model hooks from the shared pipeline, so HTTP and `RecordService` both trigger them; the request hooks fire from the HTTP handlers only. Model hooks cover records, collection writes and `_logs` request-activity rows (`trigger_other_model_create*`, tagged `_logs`), and `App::write_other_model` covers arbitrary other tables |
| Realtime effects | emitted after successful persistence | `PendingRecordEvent` + `RealtimeEffectQueue` (`records.rs:4268-4368`) |

The HTTP implementation is correct but was not reusable: before this work the
model, validation, rules, file handling and realtime effects only existed inside
`ferrobase-api`, and a plugin could not create or save a record with the same
semantics (W22). `RecordService` is the reusable seam. The read path hydrates
through `Record` (`1d8bf0f`), and W23-T1..T6 (`42b3800`, `fea1dfd`,
`0b5853f`, `ba7213a`, `7e57c0f`, `18034a4`/`2e5b9d8`) made the create/update
hook/validation payloads and the auth password/tokenKey merge Record-aware,
with hook payloads carrying the bcrypt hash like PB. The remaining extraction
work is **architectural**: the storage/validation/SQL params and response
boundary still assemble/merge `Map<String, Value>`, and post-hydration read
processing (expand/visibility/fields) still runs on maps. That is not a
behavioral parity gap, and no byte-level `Record` purity is claimed.

## Design

### 1. `ferrobase-record` ownership and layering

```text
ferrobase-schema  (Collection, Field, field types, validation primitives)
      ▲
ferrobase-record  (Record, RecordData, RecordView, RecordDraft,
      ▲            RecordProxy, RecordService, record hooks)
ferrobase-core    (App, settings, transactions, realtime broker)
      ▲
ferrobase-api     (HTTP binding, auth, serialization, route handlers)
      ▲
ferrobase-plugin-api (stable re-export: Record model, proxy, service facade)
```

`ferrobase-record` depends on `ferrobase-schema`, `ferrobase-dbx` and
`ferrobase-core` (for `App`/transactions); it must not depend on
`ferrobase-api`. `ferrobase-plugin-api` re-exports a frozen subset, exactly as
it does for dbx.

### 2. The authoritative model

```rust
pub struct Record {
    collection: Arc<Collection>,
    id: String,
    data: RecordData,        // sorted map: deterministic JSON
    original: RecordData,    // last persisted state
    expand: Option<Map<String, Value>>,
}

pub struct RecordData(BTreeMap<String, Value>);
pub struct RecordView<'a>(&'a Record);   // read-only projection
pub struct RecordDraft { /* staged field changes + validation state */ }
```

Rules:

- **Field metadata wins.** `get`/`set` go through `Collection::field(name)`;
  known fields are normalized by the field implementation used today
  (`records.rs` `json_to_sql` / `row_to_record` / validation paths), unknown
  keys remain raw custom data only where PocketBase allows custom data.
- **Deterministic export.** `serialize` sorts keys, matching Go
  `json.Marshal(..., json.Deterministic(true))` (`core/record_model.go:1330-1342`).
  Field order is therefore not a reason to use an insertion-ordered map.
- **Hidden fields / email visibility.** `public_export()` is the only
  serialization used by HTTP and realtime; it preserves the existing
  `record_visibility.rs` behavior.
- **Original state.** `original` is set after load/save and drives
  `IsNew`, modifiers (`field+`, `field-`) and update diffing
  (`ignoreUnchangedFields`).
- **Typed accessors** (`get_string`, `get_int`, `get_bool`, `get_datetime`,
  `get_json`, `get_relation_ids`, …) mirror `core/record_model.go:950-1015`
  and replace per-handler coercion.
- **No reflection.** Projection uses a trait, not `Any` downcasts or a
  runtime field-name registry:

```rust
pub trait RecordProjection: Sized {
    fn from_view(view: &RecordView<'_>) -> Result<Self>;
    fn apply_to(&self, draft: &mut RecordDraft) -> Result<()>;
}
```

`RecordQuery`-equivalent helpers are generic over `RecordProjection`
(`find_all::<T>()`). PocketBase's `reflect` branch (`core/record_query.go:105-165`)
is intentionally not ported.

### 3. W23 dynamic proxy

PocketBase's `RecordProxy` is a typed Go wrapper embedded in the record model
(`core/record_proxy.go:8-31`). The Rust equivalent:

```rust
pub trait RecordProxy {
    fn record(&self) -> &Record;
    fn set_record(&mut self, record: Record);
}

#[derive(RecordProxy)]
#[record(collection = "users")]
struct UserRecord {
    #[field(name = "email")]
    email: String,
    #[field(name = "name")]
    name: Option<String>,
    #[field(name = "verified")]
    verified: bool,
}
```

- The derive generates `RecordProjection` + `RecordProxy`; it is an explicit
  mapping (`#[field(name = ...)]`), not schema inference.
- Runtime validation compares the declared fields against the actual
  collection on first use and returns a clear error for a renamed/missing
  field. There is no silent fallback.
- Expand access is an explicit method (`record.expand("author")`), not a
  magic property.
- The proxy is available to plugins only after the ABI bump (phase 5). Before
  that it is an internal convenience used by core code.

### 4. `RecordService`

```rust
pub struct RecordService<'a> { app: &'a App }

impl RecordService<'_> {
    pub async fn create(&self, collection: &Collection, draft: RecordDraft) -> Result<Record>;
    pub async fn update(&self, record: Record, draft: RecordDraft) -> Result<Record>;
    pub async fn delete(&self, record: &Record) -> Result<()>;
    pub async fn find_one(&self, collection: &Collection, id: &str) -> Result<Option<Record>>;
    pub async fn find_all(&self, query: RecordQuery) -> Result<Vec<Record>>;
    pub async fn truncate(&self, collection: &Collection) -> Result<usize>;
}
```

The service mirrors PocketBase's ordering:

1. bind/stage fields (modifiers, defaults, autodates);
2. validate (`OnRecordValidate` after the model-level bridge);
3. `OnRecordCreate` / `OnRecordUpdate` + execute;
4. persist inside the caller's transaction (`with_write_transaction`);
5. after-success hooks delayed until commit, after-error hooks immediate;
6. file cleanup / upload promotion and realtime effects only on success.

HTTP handlers keep their binding, auth and error-envelope code; they call the
service instead of duplicating the pipeline. `cascade::delete_record` becomes
a service operation so truncate and collection delete share it (RFC 0004).

### 5. Hooks and ABI (landed for HTTP and `RecordService`)

- **Typed Rust hooks.** `AppHooks` exposes `on_record_create`,
  `on_record_create_success`, `on_record_create_error` and the matching update
  and delete slots as `AsyncHook<RecordEvent>` / `AsyncHook<RecordErrorEvent>`.
  Ordering follows the existing priority + registration-order contract, and the
  first error stops the chain.
- **Trigger seam.** `crates/ferrobase-api/src/record_hooks.rs` owns the trigger
  points and both callers reach them: the HTTP create/update/delete handlers
  and `RecordService`. The before slot runs after the submitted data was
  prepared (and an id assigned) but before the pipeline's rules and validation
  (PocketBase's `OnRecordCreate`/`OnRecordUpdate` stage); the success slot runs
  after the row, expand and realtime broadcast exist; the error slot runs for
  every failure after the before hook. A before-hook error aborts the operation
  and fires the matching error slot; the caller maps it to PocketBase's generic
  `500 Something went wrong while processing your request.` envelope.
  Success/error hook errors are logged only.
- **Public ABI.** `ferrobase-plugin-api` `ABI_VERSION` is **3** and the
  `#[non_exhaustive]` `HookKind` lists the lifecycle, settings/backup,
  collection, model, record, request-level record, mailer, file and realtime
  kinds (36 variants; see the status note above). The record variants are additive;
  the version was bumped
  because a plugin may want to assert the new events exist. The invariant from
  `CONTEXT.md` still applies: no hook is exposed that cannot fire.
- **Request-level hooks.** The five API-layer kinds
  (`RecordCreateRequest`, `RecordUpdateRequest`, `RecordDeleteRequest`,
  `RecordsListRequest`, `RecordViewRequest`) are backed by
  `RecordRequestEvent` and the matching `AppHooks` slots. They fire at the
  start of the HTTP REST handlers, before body parsing, query parsing or row
  loading, are tagged by collection name and map a handler error to the generic
  `500`. They are independent from the pipeline slots above and do not fire for
  `RecordService` calls.
- **Closed (`b13673e`, `3ed9843`):** `ferrobase_api::plugin_api` re-exports
  `Record`/`RecordService`/`RecordAppExt` (the frozen `ferrobase-plugin-api`
  crate cannot depend on core/api without a cycle, so the API crate is the
  stable facade) and `RecordService::transaction` provides the atomic
  `BEGIN IMMEDIATE` scope. A separate batch handle is not needed. The HTTP
  read-path hydration landed in `1d8bf0f`, and **W23-T1..T6 closed the
  create/update Record-awareness**: internal create/update hydrate one `Record`
  for the validation/hook payload, one `merge_auth_record` helper owns the auth
  password/tokenKey merge for all four paths, and before/validate hook payloads
  carry the bcrypt hash + final tokenKey. The remaining W23 item is the
  **storage/validation/SQL map boundary** plus post-hydration map processing
  (architectural, not behavioral). Event-hook
  `Hook`/`AsyncHook` priority ordering is implemented. Staged file uploads in
  `save` landed (see the status note).

### 6. Staged extraction

| Stage | Change | Exit gate | Status |
|---|---|---|---|
| 0 | This RFC | docs accepted | done |
| 1 | Create `ferrobase-record`: `Record`, `RecordData`, typed accessors, `public_export`, projection traits; no call-site changes | crate unit/property tests; workspace green | done |
| 2 | Move read paths: `row_to_record`, list/view/expand/fields, realtime serialization | 537/537 differential; 1,790 tests | done for hydration — `row_to_record` hydrates through `Record::from_data` and HTTP endpoints convert with `to_api_map` (`1d8bf0f`); expand/visibility/fields still process maps |
| 3 | Move write paths: create/update/delete/cascade/validation/file handling | 537/537; 1,790; file/cascade suites | partial-by-design — hook/validation payloads and auth password/tokenKey merge are Record-aware (W23-T1..T6), but storage/validation/SQL params stay `Map<String, Value>`; `RecordService` reuses the shared internals, including staged uploads through `apply_uploads` (create) and the update pipeline's upload handling |
| 4 | Introduce `RecordService`; route handlers call it; internal hooks; truncate via service | new hook/transaction tests; compat unchanged | partial — `RecordService`, the shared hook trigger and the Record-aware create/update hooks landed; handlers still call the internals directly instead of the service facade |
| 5 | Public `Record`/`RecordProxy`/`RecordService` re-export + ABI v3; W22 pipeline | plugin example compiles; ABI docs; compat unchanged | **done** — ABI v3 and the hook kinds landed; `ferrobase_api::plugin_api` re-exports the record types/service (`b13673e`) and `RecordService::transaction` (`3ed9843`) is the transaction unit (no separate batch handle) |
| 6 | Docs: `rust-record-operations`, `rust-record-proxy`, `DOCS_PARITY` | site build | done (this pass: 40 pages PASS) |

A stage is not merged unless the full differential suite is green. The HTTP
contract is the invariant; internal call graphs may change freely.

Status caveat: the gates below are the design's acceptance list. What is
actually pinned today:

- model/proxy: get/set normalization, deterministic export, proxy table
  mismatch and expand access in the `ferrobase-record` unit tests;
- service: `crates/ferrobase-api/tests/record_service.rs` (13 tests) covers
  save, find, delete, rules, staged-file create/update uploads, the
  metadata-only `400`, custom data and the HTTP envelope;
- hooks: `crates/ferrobase-api/tests/record_hooks.rs` (eight tests) covers
  HTTP before/success/error ordering, validation/rule failures, service parity,
  collection tagging and hook-error semantics; the in-module
  `record_hooks_run_before_then_after_success_and_filter_by_collection` and
  `record_create_error_path_fires_the_error_hook_not_success` in
  `record_service.rs` predate the shared trigger and still pass;
- truncate via cascade:
  `truncate_pages_cascades_children_files_and_realtime` and
  `truncate_required_reference_rolls_back_everything`
  (`crates/ferrobase-api/tests/collection_semantics.rs`).

Not pinned by a dedicated named test: `after_success_hooks_fire_only_after_commit`
(an injected-rollback hook test) and `hook_order_matches_pb` as a full
priority-order matrix. Do not read this RFC as evidence that they exist.

## Compatibility invariants

- Byte-identical record JSON for every existing endpoint: keys sorted, nulls
  and zero values preserved, hidden fields omitted, `expand` shape unchanged.
- Identical validation text and `data.<field>.<code>` envelopes.
- Identical realtime event payloads and ordering, including post-commit
  delivery.
- Identical file lifecycle (pending uploads, thumbnails, delete cleanup).
- No new HTTP endpoint and no new public JavaScript/Go surface.

## Acceptance gates

Model and proxy:

- `record_get_set_matches_field_normalization` — every field type, including
  multi-select/relation/file/json, NULL and zero values.
- `public_export_is_sorted_and_hides_expected_fields`.
- `projection_round_trip` — `RecordView → T → RecordDraft` for a struct with
  renamed fields; missing/renamed collection field fails loudly.
- `no_reflection_or_any_downcast_in_projection` — code review + a lint/test
  guard on the record crate.
- `proxy_expand_is_explicit_and_typed`.

Pipeline:

- `create_update_delete_go_through_service` — route handlers contain no direct
  record SQL. **Still open:** the handlers share the pipeline and hooks but do
  not call the `RecordService` facade.
- `after_success_hooks_fire_only_after_commit` — injected rollback test.
- `hook_order_matches_pb` — validate → create → execute → after-success,
  priority `-99` bridge, tags by collection id/name.
- `truncate_uses_record_delete_cascade` (shared with RFC 0004).
- W22 gate: a plugin can create/update/delete through `RecordService` with
  validation, rules, files and realtime; HTTP remains byte-identical.

Compatibility:

- `cargo test --workspace`: current merged tree `392fddd` **2,186 passed / 0
  failed / 10 ignored** (final combined gate); historical merged-tree gate
  **1,790 passed / 0 failed**,
  integration report **2,016 / 0 / 8 ignored**, docs5 re-run **2,026 / 0 / 8**,
  previous baselines **2,075 / 0 / 10**, **2,083 / 0 / 10**, the `18034a4`
  docs pass **2,186 / 0 / 10** and the last
  pre-P3W **2,092 / 0 / 10**.
- `SKIP_BUILD=1 npm run compat:oracle`: **537/537 on both final-gate runs**
  (run1 and run2 identical; 0 failed, 0 xfail, 0 skipped); clippy and
  `fmt --check` are clean on the same tree;
- `SKIP_BUILD=1 npm run compat:go-boot` PASS.
- `npm run drill:backup` 72/72.

## Risks

1. **Byte-identical HTTP is the hard constraint.** Field order is already
   deterministic (sorted), but number formatting, JSON strings, hidden fields,
   expand nesting and empty collections are easy to drift. Stage 2 must be
   diff-driven, not refactor-driven.
2. **Validation order.** Field-level, struct-level, collection-rule and
   unique-index errors have a precise order and message set. The service must
   call the same primitives in the same order, not re-implement them.
3. **Hook semantics.** Delayed after-success, error hooks on rollback,
   transactional app replacement and tags are subtle. A single "call hooks
   after save" shortcut is known to be wrong.
4. **Files.** File fields carry pending/upload state tied to the record save;
   moving the model without moving that state can orphan files or double
   delete them.
5. **Realtime ordering.** Effects are queued and dispatched after commit; the
   service must preserve `RealtimeEffectQueue` semantics (`records.rs:4320`).
6. **Performance.** A schema-aware map and proxy layer add allocations on hot
   list paths. Measure `list 50` / `filter+sort` before/after; no >5%
   regression without justification.
7. **Scope creep.** "Rust-native projection" must not become a general
   reflection/ORM layer. The proxy is explicit and compile-time only.
8. **ABI break.** Re-adding record hooks to `HookKind` is a public contract
   change; bump `ABI_VERSION` and document the migration in the same commit.

## Open questions

1. Should `RecordData` be `BTreeMap` or an insertion-ordered map plus a
   deterministic serializer? Recommendation: `BTreeMap`; PB sorts keys on
   export, so insertion order has no contract value.
2. Should the first public `RecordService` facade expose transactions to
   plugins (`run_in_transaction`) or only single-record operations? Defer to
   W22; single-record first, transaction/batch handle later. **Resolved
   (`3ed9843`):** `RecordService::transaction(future)` exposes the
   `BEGIN IMMEDIATE` scope; no separate batch handle is needed because one
   transaction is the unit.
3. Does `RecordProxy` derive need a compile-time schema source, or is runtime
   field validation enough for v1? Recommendation: runtime validation in
   phase 5; a compile-time source is a separate generator project.
4. Should `truncate` live on `RecordService` or a `CollectionService`?
   Recommendation: `RecordService`, because its semantics are record deletes
   (RFC 0004), and collection delete calls it.

## Out of scope

- JavaScript `Record` objects, `pb_hooks`, `$apis.requestInfo`, goja.
- Go reflection compatibility or `interface{}`-style dynamic models.
- A public ORM/query DSL beyond the frozen dbx subset.
- Automatically deriving a collection schema from a Rust struct.
- Replacing `serde_json::Value` in the HTTP layer; the wire type stays JSON.
- Realtime/SSE changes beyond preserving current effects.