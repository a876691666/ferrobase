# pb-corpus — runnable Ferrobase equivalents of PocketBase extensions

This package is the ecosystem evidence column for Ferrobase's PocketBase parity
claim. Each entry pairs a real extension found in a public GitHub project with a
Ferrobase equivalent that **compiles and runs here**: a `#[tokio::test]` that
boots the real application, registers the equivalent hook, route or plugin,
exercises the behaviour and asserts the same observable outcome PocketBase
documents.

The corpus is not a vendored copy of anyone's code. The Go side is a reference
quotation (permissive licenses only) or a behaviour summary (AGPL sources); the
Rust side is written independently against Ferrobase's own API.

```
examples/pb-corpus/
├── Cargo.toml            # publish = false; testkit is a dev-dependency
├── manifest.json         # the index: one row per scenario
├── src/
│   ├── lib.rs            # harness: boot / boot_with / create_base / get / post_json
│   └── scenarios/
│       ├── record_hooks/     # group 1
│       ├── model_hooks/      # group 2
│       ├── query_enrich/     # group 3
│       ├── auth_family/      # group 4
│       ├── mailer_cron/      # group 5
│       ├── routes_middleware/# group 6
│       ├── realtime/         # group 7
│       ├── files_batch/      # group 8
│       ├── settings_collections/ # group 9
│       ├── lifecycle_transaction/# group 10
│       └── jsvm_boundary/    # group 11
└── tests/corpus_meta.rs  # structural checks + the two counting targets
```

## How to read a scenario

A scenario file is named after its manifest `id` and looks like this:

```rust
// source: pocketbase/pocketbase https://github.com/...#L24-L31 (MIT, <commit>)
// go: <the quoted snippet or the behaviour summary + link>
#[tokio::test]
async fn record_create_hook_rewrites_a_field_before_insert() {
    let app = boot_with(|hooks| { /* the Rust equivalent of the Go binding */ }).await;
    create_base(&app, "posts", vec![Field::text("title")]).await;
    let reply = post_json(&app, "/api/collections/posts/records", json!({"title": "hello"})).await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.json()["title"], "HELLO");
}
```

Read it in three steps:

1. **Header** — `source:` names the repo, file link, license and commit the
   snippet was taken from; `go:` is the quoted code (permissive licenses) or a
   behaviour summary with a link (AGPL sources).
2. **Setup** — `boot()` (default app) or `boot_with(setup)` (hooks bound before
   bootstrap, like `main.go`'s `OnBootstrap`). `create_base` builds a public base
   collection without going through the admin API.
3. **Exercise + assertions** — `post_json`/`get` go through the real router, so
   middleware, auth rules, hook order, SQLite writes and the response envelope
   are all under test. The assertions name the PocketBase-observable contract
   (status, record fields, envelope `code`/`message`, side effects).

Because `ferrobase-testkit` is a dev-dependency, the harness and all scenarios
are compiled for the lib test target: `cargo test -p pb-corpus` runs them, a
plain `cargo check` sees an empty library.

## Manifest fields

`manifest.json` is `{"entries": [ ... ]}`. Every row carries:

| Field | Meaning |
|---|---|
| `id` | Stable scenario id, equal to the test function name and (usually) the file stem. |
| `group` | One of the eleven groups in `src/scenarios/`, kebab-case (`record-hooks`). |
| `source.repo` | `owner/name` on GitHub. |
| `source.url` | Permalink to the quoted lines (`.../blob/<commit>/path#Lx-Ly`). |
| `source.commit` | Full commit sha the permalink pins. |
| `source.license` | SPDX id of the source project (`MIT`, `ISC`, `Apache-2.0`, `Unlicense`, `AGPL-3.0-only`, ...). |
| `source.path` | File path inside the source repo. |
| `source.lines` | Line range of the quoted snippet (`"24-31"`), or the summary's anchor line. |
| `source.api_generation` | `v0.23+`, `v0.22-` or `jsvm` — which PocketBase API generation the Go code uses. |
| `pb_api` | The PocketBase API the code calls (`OnRecordCreate`, `$apis.requireRecordAuth`, ...). |
| `ferrobase_api` | The Ferrobase API the Rust equivalent uses (`hooks.on_record_create`, ...). |
| `status` | `aligned` (Rust equivalent runs and passes), `unsupported` (Ferrobase lacks the API; row names the gap and stays visible), `planned` (identified, not written yet). |
| `note` | Free text: the forward-mapping from `v0.22-`, a behaviour difference, or why a row is unsupported. |
| `go_snippet` | Optional, **permissive licenses only** (MIT/ISC/Apache-2.0/Unlicense), ≤25 lines. Never present on an AGPL row. |

`tests/corpus_meta.rs` enforces the required columns, the `status` vocabulary
and the AGPL rule; the two `#[ignore]`d counting tests are the corpus
acceptance target (≥100 `aligned` rows, each with a matching `fn <id>` in
`src/scenarios/`).

## Go ↔ Rust mapping (skeleton)

Filled in group by group; a row here is only kept once a scenario exercises it.
The hook slots are fields on `ferrobase_core::AppHooks`, bound with `bind` or
`bind_tagged(<collection name or id>, priority, handler)`.

| PocketBase (Go) | Ferrobase (Rust) | Notes |
|---|---|---|
| `app.OnRecordCreate().BindFunc(f)` | `hooks.on_record_create.bind(f)` | observe-only stage in Ferrobase; see the note below |
| `e.Record.Set(...)` inside `OnRecordCreate` | `hooks.on_record_create_execute` | the write-back slot: mutations are what the INSERT writes |
| `app.OnRecordAfterCreateSuccess()` | `hooks.on_record_create_success` | after commit |
| `app.OnRecordAfterCreateError()` | `hooks.on_record_create_error` | receives the original error |
| `app.OnRecordUpdate/Delete...` | `on_record_update*`, `on_record_delete*` | same three stages each |
| `app.OnRecordCreateRequest().BindFunc(f)` | `hooks.on_record_create_request` | request chain: call `e.Next()` = `event.next().await` |
| `app.OnRecordEnrich().BindFunc(f)` | `hooks.on_record_enrich` | response-only mutations |
| `app.OnRecordsListQuery()` | `hooks.on_records_list_query` | adjust the query, not the response |
| `app.OnModelCreate/Update/Delete` | `on_model_*`, `on_model_*_execute` | generic model pipeline |
| `app.OnCollectionCreate/Update/Delete` | `on_collection_*`, `on_collection_*_execute` | schema changes |
| `app.OnMailerSend()` | `on_mailer_send` | plus per-template `on_mailer_record_*_send` |
| `app.OnRecordAuthRequest()` | `on_record_auth_request` | auth family, incl. password/OTP/OAuth2 |
| `app.OnSettingsReload()` | `on_settings_reload` | source tells bootstrap/save apart |
| `app.OnBootstrap/Terminate()` | `on_bootstrap`, `on_terminate` | plain (synchronous) `Hook` |

PocketBase's `jsvm` (`pb_hooks/*.js`) has no runtime here (see ADR 0007): those
rows are mapped to the equivalent Rust hook and carry `api_generation: "jsvm"`
plus a `note` saying the boundary is a language boundary, not a 1:1 port.

### One known stage difference

PocketBase's `OnRecordCreate`/`OnRecordUpdate` handlers may write fields back
(`e.Record.Set(...)`) and the write is persisted. In Ferrobase the model-stage
`on_record_create`/`on_record_update` slots are **observe-only** (a mutation is
not written back; a handler error still aborts); the documented write-back slot
is `on_record_create_execute`/`on_record_update_execute` — "force a field after
validation". A scenario whose Go source rewrites a field therefore binds the
equivalent on the `*_execute` slot and says so in its header, while still using
the matching before-slot when the Go code only observes. The `note` column
records this whenever it changes the mapping.

## License policy

- **MIT / ISC / Apache-2.0 / Unlicense** sources: the Go snippet may be quoted
  verbatim, at most **25 lines**, always with `source.repo`, `source.url`,
  `source.commit` and `source.license`. Attribution stays in the file header.
- **AGPL sources** (for example pocketblocks, opensoho, stjorna): **no code
  text**. The scenario carries a behaviour summary plus the link, and
  `tests/corpus_meta.rs` fails if an AGPL row has a `go_snippet`.
- Rust code in `src/scenarios/` is our own; it is never a translation of the Go
  text, only an equivalent written against Ferrobase's API.
- No third-party code is vendored into this repository.

## Running

```bash
cargo test -p pb-corpus                 # every scenario + manifest checks
cargo test -p pb-corpus -- --include-ignored   # also the ≥100 counting targets
cargo clippy -p pb-corpus --all-targets -- -D warnings
```

`pb-corpus` is a workspace member (`examples/pb-corpus`), so plain `-p` works
from the repository root. A single scenario (unit tests live in the lib test
binary) is filtered by name:

```bash
cargo test -p pb-corpus record_create_hook_rewrites_a_field_before_insert
```