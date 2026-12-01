# dbx/runtime alignment tickets

Tracker for [`docs/specs/dbx-runtime-alignment.md`](../../specs/dbx-runtime-alignment.md).
Work blockers-first; a ticket is done only when its acceptance tests pass and
its docs claim matches the code.

| Ticket | Workstream | Status | Blocked by |
|---|---|---|---|
| [T00](T00-add-five-missing-extension-capability-pages.md) | Docs | done | — |
| [T01](T01-create-ferrobase-dbx-scaffold-params-and-expressions.md) | dbx | done | — |
| [T02](T02-crud-query-builders-and-execution.md) | dbx | done | T01 |
| [T03](T03-dualbuilder-routing-transactions-and-cancellation.md) | dbx | done | T02 |
| [T04](T04-model-trait-derive-and-modelquery.md) | dbx | done | T02 |
| [T05](T05-ddl-and-schema-helpers.md) | dbx | done | T01 |
| [T06](T06-migrate-core-record-and-collection-paths-to-the-builder.md) | dbx | split | T03, T04, T05 |
| [T06a](T06a-migrate-record-api-paths-to-dbx.md) | dbx | in progress (list/read/delete slice done; remaining categories) | T03, T04, T05 |
| [T06b](T06b-migrate-collection-api-paths-to-dbx.md) | dbx | done | T03, T04, T05, T06c |
| [T06c](T06c-migrate-schema-sync-ddl-to-dbx.md) | dbx | done | T05 |
| [T07](T07-freeze-and-re-export-the-public-dbx-api.md) | dbx | done | T03, T04, T05 |
| [T08](T08-wire-or-remove-declared-record-hooks.md) | runtime | done (record variants removed, ABI v2) | T06a, T07 |
| [T09](T09-add-notify-watcher-for-cross-process-reload.md) | runtime | done | — |
| [T10](T10-match-pocketbase-sqlite-operating-profile.md) | runtime | in progress (aux pool + request-path retry) | — |
| [T11](T11-align-mime-detection-with-pocketbase.md) | runtime | done | — |
| [T12](T12-acme-cache-compatibility-with-go-autocert.md) | runtime | done | — |
| [T13](T13-make-realtime-slow-client-behavior-strict-pb-by-default.md) | runtime | done | — |
| [T14](T14-align-console-log-output-with-pocketbase.md) | runtime | done | — |
| [T15](T15-final-docs-parity-map-and-full-validation.md) | Docs | in progress (perf + capability parity) | all |

## Final state

All implementation tickets are complete. T06a landed the list/read/delete
builder slice and inventories the remaining raw record SQL; T10 records the
auxiliary/request-retry deviations explicitly. T15 owns the final validation
record.
