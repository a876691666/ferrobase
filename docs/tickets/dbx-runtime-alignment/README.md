# dbx/runtime alignment tickets

Tracker for [`docs/specs/dbx-runtime-alignment.md`](../../specs/dbx-runtime-alignment.md).
Work blockers-first; a ticket is done only when its acceptance tests pass and
its docs claim matches the code.

| Ticket | Workstream | Status | Blocked by |
|---|---|---|---|
| [T00](T00-add-five-missing-extension-capability-pages.md) | Docs | done | — |
| [T01](T01-create-ferrobase-dbx-scaffold-params-and-expressions.md) | dbx | done | — |
| [T02](T02-crud-query-builders-and-execution.md) | dbx | in progress | T01 |
| [T03](T03-dualbuilder-routing-transactions-and-cancellation.md) | dbx | todo | T02 |
| [T04](T04-model-trait-derive-and-modelquery.md) | dbx | todo | T02 |
| [T05](T05-ddl-and-schema-helpers.md) | dbx | in progress (worktree `t05-ddl`) | T01 |
| [T06](T06-migrate-core-record-and-collection-paths-to-the-builder.md) | dbx | split | T03, T04, T05 |
| [T06a](T06a-migrate-record-api-paths-to-dbx.md) | dbx | todo | T03, T04, T05 |
| [T06b](T06b-migrate-collection-api-paths-to-dbx.md) | dbx | todo | T03, T04, T05, T06c |
| [T06c](T06c-migrate-schema-sync-ddl-to-dbx.md) | dbx | todo | T05 |
| [T07](T07-freeze-and-re-export-the-public-dbx-api.md) | dbx | todo | T03, T04, T05 |
| [T08](T08-wire-or-remove-declared-record-hooks.md) | runtime | todo | T06a, T07 |
| [T09](T09-add-notify-watcher-for-cross-process-reload.md) | runtime | in progress | — |
| [T10](T10-match-pocketbase-sqlite-operating-profile.md) | runtime | in progress (db layer) | — |
| [T11](T11-align-mime-detection-with-pocketbase.md) | runtime | in progress | — |
| [T12](T12-acme-cache-compatibility-with-go-autocert.md) | runtime | in progress | — |
| [T13](T13-make-realtime-slow-client-behavior-strict-pb-by-default.md) | runtime | in progress | — |
| [T14](T14-align-console-log-output-with-pocketbase.md) | runtime | todo | — |
| [T15](T15-final-docs-parity-map-and-full-validation.md) | Docs | todo | all |

## Parallel batches

1. **Batch 1:** T02, T09, T11, T12, T13 (disjoint modules).
2. **Batch 2:** T03, T04, T05 after T02; serialize `lib.rs` exports.
3. **Batch 3:** T06, T07 after T03/T04/T05; T10/T14 can run alongside
   T06/T07 once batch 1 CLI/core changes settle.
4. **Batch 4:** T08 after T06/T07.
5. **Final:** T15.

Do not let two agents edit `crates/ferrobase-dbx/src/lib.rs` or
`ferrobase-cli/src/main.rs` at the same time. The parent integrates shared
exports after parallel work.
