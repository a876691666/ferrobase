# RFC 0003 — An authoritative Record model, RecordService and the W23 proxy

- **Status:** Accepted design (2026-12-02); foundation implemented, staged work
  in progress (updated 2026-12-02).
- **Baseline:** Ferrobase `feat/core-docs`; PocketBase v0.42.3.
- **Related:** [RFC 0002](0002-core-server-lifecycle.md),
  [RFC 0004](0004-extension-surfaces.md),
  [`../REMAINING_ALIGNMENT.md`](../REMAINING_ALIGNMENT.md) W22/W23,
  [`../PARITY_STATUS.md`](../PARITY_STATUS.md).
- **Scope:** design record plus an implementation status note. The design text
  below is unchanged; it is not a completion claim.

## Implementation status (2026-12-02)

- **Landed:** `ferrobase-record` with `Record`, `RecordData`, typed accessors,
  `RecordProxy` and `ProxyRecord` (Rust-native, no Go reflection). The public
  `RecordService` in `ferrobase-api` implements `find_by_id`,
  `find_by_id_with_expand`, `save` and `delete` over the shared HTTP pipeline;
  `save_proxy_record`/`delete_proxy_record` are the proxy helpers.
- **Not landed:** a `RecordProxy` derive macro, staged-file support in `save`,
  public record hooks/`HookKind` variants, the ABI-v3 re-export and a
  transaction/batch handle. Record lifecycle/hooks remain in progress.
- **Evidence:** `crates/ferrobase-api/tests/record_service.rs`,
  `crates/ferrobase-record/src/tests.rs` and the crate unit tests. No new
  differential rerun is claimed by this note.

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
   an ABI version bump; hooks are added only when they actually fire.

## Context and current state

PocketBase's record path is a real model plus an event pipeline:

| Concern | PocketBase v0.42.3 | Ferrobase today |
|---|---|---|
| Record type | `core/record_model.go:41-53` (`collection`, `originalData`, `data` store, `expand`) | no `Record` type; `serde_json::Map<String, Value>` built by `row_to_record` (`crates/ferrobase-api/src/records.rs:3184-3260`) |
| Dynamic field access | `Record.Get` / `Record.Set` with field normalization (`core/record_model.go:895-948`) | ad-hoc `Map` indexing plus per-handler coercion in `records.rs` |
| Projection | `RecordQuery` uses `reflect` to fill `*Record` / `RecordProxy` slices (`core/record_query.go:19`, `:95-165`, `:184-190`) | explicit `row_to_record`; no proxy |
| Proxy | `core.RecordProxy` / `BaseRecordProxy` (`core/record_proxy.go:8-31`) | none |
| Create/update/delete | create/update at `core/db.go:265-448`, delete at `:110-170`: validate → model event → execute → after-success/error; after hooks are delayed to transaction completion (`:343-363`, `:427-447`, delete `:152-168`) | inline functions: `create_record_internal` (`records.rs:1186`), `update_record_internal` (`:1461`), `cascade::delete_record` (`:1760`, `:1822`) |
| Hook surface | `OnModel*` plus record-proxy `OnRecord*` (`core/app.go:1025-1120`), bridged at priority `-99` (`core/record_model.go:57-230`) | `HookKind` is `Bootstrap`/`Terminate` only; record variants were removed in ABI v2 (`crates/ferrobase-plugin-api/src/lib.rs:20-37`) |
| Realtime effects | emitted after successful persistence | `PendingRecordEvent` + `RealtimeEffectQueue` (`records.rs:4268-4368`) |

The current Ferrobase implementation is correct but not reusable: the model,
validation, rules, file handling and realtime effects only exist inside
`ferrobase-api`, and a plugin cannot create or save a record with the same
semantics (W22). Adding a public pipeline on top of `Map<String, Value>` would
create a second, divergent implementation.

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

### 5. Hooks and ABI

- **Internal first.** `ferrobase-record` defines typed Rust hooks with the
  same event payloads (`app`, `record`, `context`, `type`) and collection tags.
  Hook ordering follows the existing `Hook<E>` priority + registration order
  (`crates/ferrobase-core/src/hooks.rs:95-102`).
- **Proxy bridge.** Model events remain the persistence source; record events
  are derived from them at the same point PocketBase does
  (`core/record_model.go:57-230`, priority `-99`). This avoids two pipelines
  that can disagree.
- **After-hook timing.** When inside a transaction, after-success/after-error
  fire on commit/rollback, never before (`core/db.go:343-363`, `:427-447`;
  delete equivalent at `:152-168`). A rollback must emit no after-success
  hook and no realtime event.
- **Public ABI.** `HookKind` gains record variants only in phase 5, with
  `ABI_VERSION` bumped to 3. The invariant from `CONTEXT.md` — never expose a
  hook that cannot fire — applies. The existing v2 enum is `#[non_exhaustive]`
  (`crates/ferrobase-plugin-api/src/lib.rs:30-36`), so adding variants is not
  a source break, but the version/announcement is still required.

### 6. Staged extraction

| Stage | Change | Exit gate |
|---|---|---|
| 0 | This RFC | docs accepted |
| 1 | Create `ferrobase-record`: `Record`, `RecordData`, typed accessors, `public_export`, projection traits; no call-site changes | crate unit/property tests; workspace green |
| 2 | Move read paths: `row_to_record`, list/view/expand/fields, realtime serialization | 537/537 differential; 1,790 tests |
| 3 | Move write paths: create/update/delete/cascade/validation/file handling | 537/537; 1,790; file/cascade suites |
| 4 | Introduce `RecordService`; route handlers call it; internal hooks; truncate via service | new hook/transaction tests; compat unchanged |
| 5 | Public `Record`/`RecordProxy`/`RecordService` re-export + ABI v3; W22 pipeline | plugin example compiles; ABI docs; compat unchanged |
| 6 | Docs: `rust-record-operations`, `rust-record-proxy`, `DOCS_PARITY` | site build |

A stage is not merged unless the full differential suite is green. The HTTP
contract is the invariant; internal call graphs may change freely.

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
  record SQL.
- `after_success_hooks_fire_only_after_commit` — injected rollback test.
- `hook_order_matches_pb` — validate → create → execute → after-success,
  priority `-99` bridge, tags by collection id/name.
- `truncate_uses_record_delete_cascade` (shared with RFC 0004).
- W22 gate: a plugin can create/update/delete through `RecordService` with
  validation, rules, files and realtime; HTTP remains byte-identical.

Compatibility:

- `cargo test --workspace` **1,790 passed / 0 failed**.
- `SKIP_BUILD=1 npm run compat:oracle` **537/537 exact**.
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
   W22; single-record first, transaction handle later.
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