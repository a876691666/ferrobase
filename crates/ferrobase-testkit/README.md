# ferrobase-testkit

Dev-only test helpers for Ferrobase core APIs. The crate is `publish = false`
and is not used by the server, CLI, or any production crate; only workspace
tests depend on it.

```toml
[dev-dependencies]
ferrobase-testkit = { path = "../ferrobase-testkit" }
```

## What is here

| Helper | Use |
|---|---|
| `TestApp` / `TestAppBuilder` | Bootstraps the real `ferrobase_core::App` in a unique `TempDir`. |
| `TempDir` | Dependency-free RAII temp directory (`FERROBASE_TESTKIT_KEEP=1` keeps it). |
| `free_port` | Ephemeral loopback port when a test cannot use `TestServer`. |
| `TestApp::oneshot` / `oneshot_request` | In-process request through the real router (no socket). |
| `TestServer` | Real loopback server with `base_url`, `request`, `flush_logs`, `shutdown`. |
| `EventLog` / `RecordingHooks` | Append-only hook-ordering recorder. |
| `request` / `request_raw` | Buffered HTTP client helper (`Reply { status, headers, body }`). |
| `assert_envelope` / `assert_json_eq` / `json_pointer_diff` | PocketBase envelope and JSON-pointer diff assertions. |
| `assert_no_open_write_txn` | Fails if a `TransactionScope` or `BEGIN IMMEDIATE` leaked. |

## Example

```rust
use ferrobase_testkit::{TestApp, TestServer, assert_envelope};
use http::{HeaderMap, Method};

#[tokio::test]
async fn health_and_404() {
    let mut app = TestApp::new().await;
    app.events().assert_contains("on_bootstrap");

    let reply = app.oneshot(Method::GET, "/api/health", None, HeaderMap::new()).await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.json()["code"], 200);

    let server = TestServer::start(&app).await.unwrap();
    let reply = server.request(Method::GET, "/api/nope", None, HeaderMap::new()).await;
    assert_envelope(&reply, 404, "File not found.", 404);
    server.shutdown().await;

    assert!(app.shutdown().await);
}
```

## Blocked on unmerged core APIs

* **`ServerBuilder`**: not merged. `TestServer` starts the existing
  `ferrobase_api::router` with `axum::serve` + the production
  `abort_aware_make_service`; switch it in one place when `ServerBuilder` lands.
* **Record/model hooks**: `ferrobase_core::AppHooks` exposes the async
  `on_record_*` slots and the shared record pipeline fires them for both the
  HTTP record endpoints and `ferrobase_api::record_service::RecordService`.
  `RecordingHooks::bind_record_hooks` records them as
  `on_record_{create,update,delete}:{before,success,error}:<collection>`.

## Baseline guard

The compatibility suite is frozen by `tests/baselines/compat-537.json` and

```bash
node tools/contract/verify-baseline.mjs --check
```

See `tests/baselines/README.md`.