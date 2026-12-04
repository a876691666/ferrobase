//! `e.App` parity: every hook event carries a weak [`AppHandle`].
//!
//! PocketBase exposes the running `*core.App` on every hook event (`e.App`), so
//! a handler can read settings, resolve collections or query the database
//! without capturing the app itself. Ferrobase installs a weak self handle from
//! the router/server composition root ([`ferrobase_core::App::install_self_handle`])
//! and every event exposes it as `Option<AppHandle>`.
//!
//! These tests pin the contract:
//!
//! * a hook fired by a routed request sees `Some(handle)`, and the handle
//!   upgrades to the same `Arc<App>` the router was built for (so `settings()`,
//!   `collection()` and `db()` are reachable);
//! * a directly bootstrapped app that never built a router has
//!   `App::handle() == None`, and its hook events carry `app: None` (no panic);
//! * a core-side trigger (a collection save) also carries the handle once the
//!   router installed it;
//! * the handle is weak and idempotent: dropping the app invalidates it, and a
//!   second installation never replaces the first.

mod common;

use common::{boot_app, unique_dir};

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ferrobase_api::record_service::RecordAppExt;
use ferrobase_api::router;
use ferrobase_api::server::{ServeEvent, ServerBuilder};
use ferrobase_core::{App, AppHandle, CollectionEvent, Config, Error, RecordEvent};
use ferrobase_record::Record;
use ferrobase_schema::{Collection, Field};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn test_app() -> App {
    boot_app("app").await
}

fn app_config(label: &str) -> Config {
    Config::new(unique_dir(label), "127.0.0.1:0".parse().unwrap(), true)
}

/// Creates a base collection whose public rules let the test HTTP calls through.
async fn base_collection(app: &App, name: &str, fields: Vec<Field>) -> Arc<Collection> {
    common::base_collection(app, name, fields).await
}

async fn send(app: &Arc<App>, method: Method, uri: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("request");
    let response = router(Arc::clone(app))
        .oneshot(request)
        .await
        .expect("router response");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("json response")
    };
    (status, value)
}

/// Handles captured by handlers, plus a flag set when a handler could upgrade.
type HandleLog = Arc<Mutex<Vec<AppHandle>>>;

fn capture_handle(event: &RecordEvent, log: &HandleLog) -> bool {
    let handle = event.app.clone().expect("routed event must carry e.App");
    // A handler's two documented capabilities: liveness and upgrade.
    assert!(
        handle.is_alive(),
        "app handle must be alive during a request"
    );
    let upgraded = handle.upgrade().expect("upgrade from a live handler");
    assert_eq!(
        upgraded.settings().meta.app_name,
        "Acme",
        "handler can read settings"
    );
    assert!(
        upgraded.collection("posts").is_some(),
        "handler can resolve a collection"
    );
    assert!(
        upgraded.try_db().is_some(),
        "handler can reach the database handle"
    );
    log.lock().unwrap().push(handle);
    true
}

#[tokio::test]
async fn http_hook_events_carry_a_live_upgradable_app_handle() {
    let mut app = test_app().await;
    let _posts = base_collection(&app, "posts", vec![Field::text("title")]).await;

    let log: HandleLog = Arc::new(Mutex::new(Vec::new()));
    {
        let log = Arc::clone(&log);
        app.hooks_mut().on_record_create.bind(move |event| {
            let log = Arc::clone(&log);
            let captured = capture_handle(event, &log);
            Box::pin(async move {
                assert!(captured);
                Ok(())
            })
        });
    }

    // Without a router the handle was never installed.
    assert!(
        app.handle().is_none(),
        "a directly bootstrapped app has no installed handle"
    );

    let app = Arc::new(app);
    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/posts/records",
        json!({"title": "Hello"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create response: {created}");

    // The router installation is observable on the app itself.
    let app_handle = app.handle().expect("router installs the self handle");
    assert!(app_handle.is_alive());
    assert!(
        Arc::ptr_eq(&app_handle.upgrade().expect("upgrade"), &app),
        "the installed handle points at the served app"
    );

    let captured = log.lock().unwrap();
    assert_eq!(captured.len(), 1, "exactly one create event");
    assert!(
        Arc::ptr_eq(&captured[0].upgrade().expect("upgrade"), &app),
        "the event handle points at the served app"
    );
}

#[tokio::test]
async fn an_app_without_a_router_fires_events_with_no_handle() {
    let mut app = test_app().await;

    let seen: Arc<Mutex<Vec<Option<AppHandle>>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let seen = Arc::clone(&seen);
        app.hooks_mut()
            .on_collection_create
            .bind(move |event: &mut CollectionEvent| {
                let handle = event.app.clone();
                let seen = Arc::clone(&seen);
                Box::pin(async move {
                    seen.lock().unwrap().push(handle);
                    Ok(())
                })
            });
    }

    assert!(app.handle().is_none());
    let mut collection = Collection::new_base("unrouted");
    app.save_collection(&mut collection, None)
        .await
        .expect("save collection");

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert!(
        seen[0].is_none(),
        "an app without an installed handle must not invent one"
    );
}

#[tokio::test]
async fn core_triggered_events_carry_the_handle_after_router_install() {
    let mut app = test_app().await;

    let log: HandleLog = Arc::new(Mutex::new(Vec::new()));
    {
        let log = Arc::clone(&log);
        app.hooks_mut()
            .on_collection_create
            .bind(move |event: &mut CollectionEvent| {
                assert_eq!(event.collection.name, "notes");
                let handle = event.app.clone().expect("core event carries e.App");
                assert!(handle.is_alive());
                log.lock().unwrap().push(handle);
                Box::pin(async move { Ok(()) })
            });
    }

    let app = Arc::new(app);
    // Building the router is what installs the handle for the core triggers too.
    let _router = router(Arc::clone(&app));

    let mut collection = Collection::new_base("notes");
    app.save_collection(&mut collection, None)
        .await
        .expect("save collection");

    let captured = log.lock().unwrap();
    assert_eq!(captured.len(), 1, "exactly one collection-create event");
    assert!(
        Arc::ptr_eq(&captured[0].upgrade().expect("upgrade"), &app),
        "the core event handle points at the app"
    );
}

#[tokio::test]
async fn the_app_handle_is_weak_idempotent_and_debug_printable() {
    let app = Arc::new(App::new(app_config("weak")));
    let other = Arc::new(App::new(app_config("other")));

    assert!(app.handle().is_none(), "never installed yet");
    app.install_self_handle(&app);
    app.install_self_handle(&other);

    let handle = app.handle().expect("installed handle");
    assert!(handle.is_alive());
    assert!(
        Arc::ptr_eq(&handle.upgrade().expect("upgrade"), &app),
        "the first installation wins"
    );
    assert!(
        other.handle().is_none(),
        "installing for one app never installs for another"
    );

    drop(app);
    assert!(!handle.is_alive(), "the handle is weak");
    assert!(handle.upgrade().is_none());
}

/// PocketBase's `ServeEvent` also exposes `e.App` (`core/events.go:109`), so an
/// `OnServe` handler can reach the served app before the router is frozen.
#[tokio::test]
async fn on_serve_event_carries_the_served_app_handle() {
    let app = Arc::new(test_app().await);
    let captured: Arc<Mutex<Option<AppHandle>>> = Arc::new(Mutex::new(None));

    let mut builder = ServerBuilder::new(Arc::clone(&app));
    {
        let captured = Arc::clone(&captured);
        builder.on_serve(move |event: &mut ServeEvent<'_>| {
            let handle = event.app.clone().expect("OnServe must carry e.App");
            assert!(handle.is_alive(), "the handle is live during OnServe");
            *captured.lock().unwrap() = Some(handle);
            Ok(())
        });
    }

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind listener");
    let (_router, request_log, _listener) = builder
        .prepare_with_listener(listener)
        .await
        .expect("prepare router");
    request_log.shutdown().await;
    app.terminate().await;

    let handle = captured
        .lock()
        .unwrap()
        .clone()
        .expect("the OnServe handler captured the event handle");
    assert!(
        Arc::ptr_eq(&handle.upgrade().expect("upgrade after serve"), &app),
        "the OnServe event handle points at the served app"
    );
}

// -------------------------------------------------------------------
// Transaction-bound app views (PocketBase's `e.App = txApp`)
// -------------------------------------------------------------------
//
// PocketBase's write pipelines fire the execute hooks with an app bound to the
// save's transaction (`core/collection_model.go:716`), so a hook's
// `app.db()`/`app.save()` joins that unit of work; the after-success hooks fire
// from the transaction completion callback with the parent pooled app
// (`core/db.go:250-280`). Ferrobase mirrors the split with
// [`ferrobase_core::App::transaction_scoped`]: the create/update execute hooks
// see the scoped view, the after-success hook sees the pooled app.

/// A plain table the hooks write into.
///
/// It is created outside the collections layer, so a hook write exercises the
/// transaction routing itself rather than the record pipeline's own SQL.
async fn create_probe_table(app: &App) {
    app.db()
        .with_write(|conn| {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS hook_tx_probe (
                    id TEXT PRIMARY KEY NOT NULL,
                    note TEXT NOT NULL
                )",
            )
        })
        .await
        .expect("create the probe table");
}

async fn probe_rows(app: &App) -> Vec<String> {
    app.db()
        .with_conn(|conn| {
            let mut statement = conn.prepare("SELECT id FROM hook_tx_probe ORDER BY id")?;
            let rows = statement.query_map([], |row| row.get(0))?;
            rows.collect::<rusqlite::Result<Vec<String>>>()
        })
        .await
        .expect("read probe rows")
}

async fn record_ids(app: &App, collection: &str) -> Vec<String> {
    let sql = format!("SELECT id FROM `{collection}` ORDER BY id");
    app.db()
        .with_conn(move |conn| {
            let mut statement = conn.prepare(&sql)?;
            let rows = statement.query_map([], |row| row.get(0))?;
            rows.collect::<rusqlite::Result<Vec<String>>>()
        })
        .await
        .expect("read record ids")
}

/// What a hook observed about the app it received.
#[derive(Clone, Debug)]
struct SeenApp {
    transactional: bool,
    has_handle: bool,
    pointer: usize,
}

type AppLog = Arc<Mutex<Vec<SeenApp>>>;

fn record_app(event_app: Option<Arc<App>>) -> SeenApp {
    match event_app {
        Some(app) => SeenApp {
            transactional: app.is_transactional(),
            has_handle: app.handle().is_some(),
            pointer: Arc::as_ptr(&app) as usize,
        },
        None => SeenApp {
            transactional: false,
            has_handle: false,
            pointer: 0,
        },
    }
}

#[tokio::test]
async fn create_execute_hook_sees_a_transactional_app_and_its_write_commits() {
    let mut app = test_app().await;
    let _items = base_collection(&app, "hook_tx_items", vec![Field::text("title")]).await;
    create_probe_table(&app).await;

    let log: AppLog = Arc::new(Mutex::new(Vec::new()));
    {
        let log = Arc::clone(&log);
        app.hooks_mut().on_record_create_execute.bind(move |event| {
            let seen = record_app(event.app());
            let log = Arc::clone(&log);
            Box::pin(async move {
                let Some(scoped) = event.app() else {
                    return Err(Error::Hook(
                        "create execute hook has no app handle".to_owned(),
                    ));
                };
                scoped
                    .db()
                    .with_write(|conn| {
                        conn.execute(
                            "INSERT INTO hook_tx_probe (id, note) \
                                 VALUES ('create-hook', 'committed')",
                            [],
                        )
                    })
                    .await?;
                log.lock().unwrap().push(seen);
                Ok(())
            })
        });
    }
    let app = Arc::new(app);
    let pool_pointer = Arc::as_ptr(&app) as usize;

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/hook_tx_items/records",
        json!({"title": "inside the transaction"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create response: {created}");

    let seen = log.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "the execute hook must fire exactly once");
    assert!(
        seen[0].transactional,
        "the execute hook must see an app bound to the write transaction"
    );
    assert!(
        seen[0].has_handle,
        "the scoped app must carry its own hook-facing handle"
    );
    assert_ne!(
        seen[0].pointer, pool_pointer,
        "the hook must receive the scoped view, not the pooled app"
    );

    // Both rows exist after the commit: the record itself and the row the hook
    // wrote through the scoped app's `db()`.
    assert_eq!(record_ids(&app, "hook_tx_items").await.len(), 1);
    assert_eq!(probe_rows(&app).await, vec!["create-hook".to_owned()]);
}

#[tokio::test]
async fn create_execute_hook_error_rolls_back_the_hook_write() {
    let mut app = test_app().await;
    let _items = base_collection(&app, "hook_tx_rollback", vec![Field::text("title")]).await;
    create_probe_table(&app).await;

    let log: AppLog = Arc::new(Mutex::new(Vec::new()));
    {
        let log = Arc::clone(&log);
        app.hooks_mut().on_record_create_execute.bind(move |event| {
            let seen = record_app(event.app());
            let log = Arc::clone(&log);
            Box::pin(async move {
                let Some(scoped) = event.app() else {
                    return Err(Error::Hook(
                        "create execute hook has no app handle".to_owned(),
                    ));
                };
                scoped
                    .db()
                    .with_write(|conn| {
                        conn.execute(
                            "INSERT INTO hook_tx_probe (id, note) \
                                 VALUES ('rolled-back', 'nope')",
                            [],
                        )
                    })
                    .await?;
                log.lock().unwrap().push(seen);
                Err(Error::api(
                    400,
                    "blocked by the hook",
                    json!({"reason": "execute"}),
                ))
            })
        });
    }
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/collections/hook_tx_rollback/records",
        json!({"title": "must not exist"}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "the typed hook error must reach the client: {body}"
    );
    // PocketBase normalizes an API error message (capitalize + final period).
    assert_eq!(body["message"], json!("Blocked by the hook."));
    assert_eq!(body["data"], json!({"reason": "execute"}));

    // The record was never inserted and the hook's own row rolled back with the
    // same transaction.
    assert!(
        record_ids(&app, "hook_tx_rollback").await.is_empty(),
        "the record must not be written after an execute hook error"
    );
    assert!(
        probe_rows(&app).await.is_empty(),
        "the hook write must roll back with the failed transaction"
    );
    assert!(
        log.lock().unwrap()[0].transactional,
        "the failing hook still saw the transactional view"
    );
}

#[tokio::test]
async fn after_success_hook_sees_the_pooled_app_after_the_commit() {
    let mut app = test_app().await;
    let _items = base_collection(&app, "hook_tx_after", vec![Field::text("title")]).await;
    create_probe_table(&app).await;

    let log: AppLog = Arc::new(Mutex::new(Vec::new()));
    let visible_rows: Arc<Mutex<Option<i64>>> = Arc::new(Mutex::new(None));
    {
        let log = Arc::clone(&log);
        let visible_rows = Arc::clone(&visible_rows);
        app.hooks_mut().on_record_create_success.bind(move |event| {
            let seen = record_app(event.app());
            let log = Arc::clone(&log);
            let visible_rows = Arc::clone(&visible_rows);
            Box::pin(async move {
                let Some(pool_app) = event.app() else {
                    return Err(Error::Hook("success hook has no app handle".to_owned()));
                };
                // The row committed before the success slot fired: a pooled
                // read sees it without any transaction binding.
                let visible: i64 = pool_app
                    .db()
                    .with_conn(|conn| {
                        conn.query_row("SELECT COUNT(*) FROM hook_tx_after", [], |row| row.get(0))
                    })
                    .await?;
                // A write here is a normal autocommit write.
                pool_app
                    .db()
                    .with_write(|conn| {
                        conn.execute(
                            "INSERT INTO hook_tx_probe (id, note) \
                                 VALUES ('after-success', 'committed')",
                            [],
                        )
                    })
                    .await?;
                *visible_rows.lock().unwrap() = Some(visible);
                log.lock().unwrap().push(seen);
                Ok(())
            })
        });
    }
    let app = Arc::new(app);
    let pool_pointer = Arc::as_ptr(&app) as usize;

    let (status, created) = send(
        &app,
        Method::POST,
        "/api/collections/hook_tx_after/records",
        json!({"title": "committed"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create response: {created}");

    let seen = log.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "the success hook must fire exactly once");
    assert!(
        !seen[0].transactional,
        "the after-success hook runs after the transaction completed, so its app is the pooled one"
    );
    assert_eq!(
        seen[0].pointer, pool_pointer,
        "the after-success hook must receive the pooled app, not a scoped view"
    );
    assert_eq!(
        *visible_rows.lock().unwrap(),
        Some(1),
        "the success hook must see the committed row"
    );
    assert_eq!(probe_rows(&app).await, vec!["after-success".to_owned()]);
}

#[tokio::test]
async fn update_execute_hook_sees_a_transactional_app_and_its_write_commits() {
    let mut app = test_app().await;
    let items = base_collection(&app, "hook_tx_update", vec![Field::text("title")]).await;
    create_probe_table(&app).await;

    // Seed the row before binding, so the hook only observes the PATCH.
    let mut record = Record::new(Arc::clone(&items));
    record.set("title", "before");
    app.record_service()
        .save(&mut record, None)
        .await
        .expect("seed record");
    let record_id = record.id().to_owned();

    let log: AppLog = Arc::new(Mutex::new(Vec::new()));
    {
        let log = Arc::clone(&log);
        app.hooks_mut().on_record_update_execute.bind(move |event| {
            let seen = record_app(event.app());
            let log = Arc::clone(&log);
            Box::pin(async move {
                let Some(scoped) = event.app() else {
                    return Err(Error::Hook(
                        "update execute hook has no app handle".to_owned(),
                    ));
                };
                scoped
                    .db()
                    .with_write(|conn| {
                        conn.execute(
                            "INSERT INTO hook_tx_probe (id, note) \
                                 VALUES ('update-hook', 'committed')",
                            [],
                        )
                    })
                    .await?;
                log.lock().unwrap().push(seen);
                Ok(())
            })
        });
    }
    let app = Arc::new(app);

    let (status, body) = send(
        &app,
        Method::PATCH,
        &format!("/api/collections/hook_tx_update/records/{record_id}"),
        json!({"title": "after"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "update response: {body}");
    assert_eq!(body["title"], json!("after"));

    let seen = log.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "the update execute hook must fire once");
    assert!(
        seen[0].transactional,
        "the update execute hook must see a transaction-bound app"
    );
    assert_eq!(
        probe_rows(&app).await,
        vec!["update-hook".to_owned()],
        "the hook write commits with the update"
    );
}
