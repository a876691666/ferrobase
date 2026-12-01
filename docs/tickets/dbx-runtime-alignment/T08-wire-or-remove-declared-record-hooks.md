# T08 — Wire or remove declared record hooks

- **Status:** todo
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
