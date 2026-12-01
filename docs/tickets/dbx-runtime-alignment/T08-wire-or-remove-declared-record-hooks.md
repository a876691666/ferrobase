# T08 — Wire or remove declared record hooks

- **Status:** done (2026-12-01)
- **Blocked by:** T06, T07
- **Blocks:** T15

## Context

HookKind declares RecordCreate/Update/Delete/RecordsListQuery, but only bootstrap/terminate are wired. A plugin can compile against a hook that never fires; fix before advertising the API.

## Scope

- Wire record create/update/delete and list-query hooks through the record API paths, or remove the unused variants.
- Add tests that a registered hook fires with the expected record/collection and can veto/modify where PB allows.
- Document hook semantics and ordering.

## Acceptance

- Every public HookKind either fires in a test or is removed.
- No silent no-op hook remains.
- Docs list the supported hook surface accurately.

## Tests

- Hook integration tests; plugin example.

## Files

- `crates/ferrobase-plugin-api/src/lib.rs`
- `crates/ferrobase-core/src/app.rs`
- `crates/ferrobase-api/src/records.rs`

## Implementation notes

Chosen path: **remove the unused variants**, not wire them. Ferrobase's
extension boundary is compile-time Rust and explicitly excludes `pb_hooks` /
JavaScript record interception, so `RecordCreate`, `RecordUpdate`,
`RecordDelete` and `RecordsListQuery` had no trigger and would have compiled a
plugin against a silent no-op. They are removed from
`ferrobase_plugin_api::HookKind`; `Bootstrap` and `Terminate` remain because
`App::bootstrap`/`App::shutdown` trigger them and core tests cover them.

The enum stays `#[non_exhaustive]`, so a future implemented record event can be
added without a breaking change. Because removing variants is a breaking plugin
ABI change, `ABI_VERSION` is bumped from 1 to 2. Plugin authors who need record-side logic use
the Rust API/DB layer directly rather than a fake hook.

## Validation

- `cargo test -p ferrobase-plugin-api` — 1 test passes
  (`only_triggered_lifecycle_hooks_are_exposed`).
- `cargo check -p ferrobase-plugin-api` — compiles.
- No `RecordCreate`/`RecordUpdate`/`RecordDelete`/`RecordsListQuery` references
  remain in `ferrobase-plugin-api`.
- Bootstrap/Terminate wiring remains covered by `ferrobase-core` app tests.
