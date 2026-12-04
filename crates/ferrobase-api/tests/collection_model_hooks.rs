//! Collection-backed model hook tests.
//!
//! Ferrobase has no generic reflected `core.Model`; collection writes are the
//! second model family after records. These tests bind the PocketBase-named
//! `on_model_*` slots directly and drive the public `App::save_collection` /
//! `App::delete_collection` paths, including the pre-write abort mapping.
//!
//! `App::save_collection` runs PocketBase's `Save` order
//! (`core/db.go:252-310`): the create/update before hooks, then the validate
//! slots, then the execute slots and the write. The direct-call tests below pin
//! that order instead of the historical `validate -> create -> execute` one.

mod common;

use common::unique_dir;

use std::sync::{Arc, Mutex};

use ferrobase_core::{App, ChainEvent, Config, Error, ModelErrorEvent, ModelEvent, ModelValue};
use ferrobase_schema::{Collection, Field};

#[derive(Clone, Debug)]
struct Seen {
    phase: &'static str,
    collection: String,
    is_collection: bool,
    error: Option<String>,
}

type Log = Arc<Mutex<Vec<Seen>>>;

fn capture(event: &ModelEvent, phase: &'static str) -> Seen {
    Seen {
        phase,
        collection: event.table_name().to_owned(),
        is_collection: event.model.as_collection().is_some(),
        error: None,
    }
}

fn capture_error(event: &ModelErrorEvent, phase: &'static str) -> Seen {
    Seen {
        phase,
        collection: event.table_name().to_owned(),
        is_collection: event.model.as_collection().is_some(),
        error: Some(event.error.clone()),
    }
}

/// Binds an observer to a model slot. Every model slot is a PocketBase chain,
/// so the recorder continues it with `event.next()`; otherwise the save body
/// (validation/execute/SQL/after-success) would be skipped.
macro_rules! bind_event {
    ($app:expr, $log:expr, $hook:ident, $phase:expr) => {{
        let log = Arc::clone(&$log);
        $app.hooks_mut().$hook.bind(move |event| {
            let log = Arc::clone(&log);
            let seen = capture(event, $phase);
            Box::pin(async move {
                log.lock().unwrap().push(seen);
                event.next().await
            })
        });
    }};
}

macro_rules! bind_error {
    ($app:expr, $log:expr, $hook:ident, $phase:expr) => {{
        let log = Arc::clone(&$log);
        $app.hooks_mut().$hook.bind(move |event| {
            let log = Arc::clone(&log);
            let seen = capture_error(event, $phase);
            Box::pin(async move {
                log.lock().unwrap().push(seen);
                Ok(())
            })
        });
    }};
}

fn bind_all(app: &mut App, log: &Log) {
    bind_event!(app, log, on_model_validate, "validate");
    bind_event!(app, log, on_model_create, "create");
    bind_event!(app, log, on_model_create_execute, "create-execute");
    bind_event!(app, log, on_model_after_create_success, "create-success");
    bind_error!(app, log, on_model_after_create_error, "create-error");
    bind_event!(app, log, on_model_update, "update");
    bind_event!(app, log, on_model_update_execute, "update-execute");
    bind_event!(app, log, on_model_after_update_success, "update-success");
    bind_error!(app, log, on_model_after_update_error, "update-error");
    bind_event!(app, log, on_model_delete, "delete");
    bind_event!(app, log, on_model_delete_execute, "delete-execute");
    bind_event!(app, log, on_model_after_delete_success, "delete-success");
    bind_error!(app, log, on_model_after_delete_error, "delete-error");
}

async fn boot(log: &Log) -> App {
    let dir = unique_dir("app");
    let config = Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
    let mut app = App::new(config);
    bind_all(&mut app, log);
    app.bootstrap().await.unwrap();
    app
}

#[test]
fn collection_writes_fire_the_model_set_in_order() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let mut app = boot(&log).await;

        let mut collection = Collection::new_base("model_posts");
        collection.add_field(Field::text("title"));
        app.save_collection(&mut collection, None)
            .await
            .expect("create collection");

        let phases: Vec<_> = log.lock().unwrap().iter().map(|seen| seen.phase).collect();
        assert_eq!(
            phases,
            vec!["create", "validate", "create-execute", "create-success"],
            "the create hook must fire before the validate slot"
        );
        assert!(log.lock().unwrap().iter().all(|seen| seen.is_collection));
        assert_eq!(log.lock().unwrap()[0].collection, "model_posts");

        log.lock().unwrap().clear();
        let old = collection.clone();
        collection.add_field(Field::text("body"));
        app.save_collection(&mut collection, Some(&old))
            .await
            .expect("update collection");
        let phases: Vec<_> = log.lock().unwrap().iter().map(|seen| seen.phase).collect();
        assert_eq!(
            phases,
            vec!["update", "validate", "update-execute", "update-success"],
            "the update hook must fire before the validate slot"
        );

        log.lock().unwrap().clear();
        app.delete_collection(&collection)
            .await
            .expect("delete collection");
        let phases: Vec<_> = log.lock().unwrap().iter().map(|seen| seen.phase).collect();
        assert_eq!(phases, vec!["delete", "delete-execute", "delete-success"]);
        assert!(app.collection("model_posts").is_none());
        app.shutdown();
    });
}

#[test]
fn pre_write_hook_aborts_and_fires_the_error_slot() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let mut app = boot(&log).await;
        app.hooks_mut().on_model_create.bind(|_event| {
            Box::pin(async move { Err(Error::Hook("blocked collection".to_owned())) })
        });

        let mut collection = Collection::new_base("blocked_posts");
        collection.add_field(Field::text("title"));
        let error = app
            .save_collection(&mut collection, None)
            .await
            .expect_err("pre-write hook must abort");
        assert!(matches!(error, Error::Hook(message) if message == "blocked collection"));
        assert!(app.collection("blocked_posts").is_none());

        let phases: Vec<_> = log.lock().unwrap().iter().map(|seen| seen.phase).collect();
        assert_eq!(
            phases,
            vec!["create", "create-error"],
            "a before-hook abort never reaches the validate slot"
        );
        assert!(
            log.lock().unwrap()[1]
                .error
                .as_deref()
                .is_some_and(|message| message.contains("blocked collection"))
        );
        app.shutdown();
    });
}

/// The full collection lifecycle order for a **direct** `App::save_collection`
/// caller (no HTTP): every before hook fires before the validate slots, and the
/// execute slots run after them, like PocketBase's `Save`.
#[test]
fn collection_before_hooks_run_ahead_of_the_validate_slots() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let mut app = boot(&log).await;

        type Order = Arc<Mutex<Vec<&'static str>>>;
        let order: Order = Arc::new(Mutex::new(Vec::new()));
        // Model slots are chains and must continue with `next()`; the
        // collection lifecycle slots are observe-only, where it is a no-op.
        macro_rules! record {
            ($hook:ident, $phase:literal) => {{
                let order = Arc::clone(&order);
                app.hooks_mut().$hook.bind(move |event| {
                    let order = Arc::clone(&order);
                    Box::pin(async move {
                        order.lock().unwrap().push($phase);
                        event.next().await
                    })
                });
            }};
        }
        record!(on_collection_create, "collection-create");
        record!(on_model_create, "model-create");
        record!(on_collection_validate, "collection-validate");
        record!(on_model_validate, "model-validate");
        record!(on_model_create_execute, "model-create-execute");
        record!(on_collection_create_execute, "collection-create-execute");

        let mut collection = Collection::new_base("direct_order");
        collection.add_field(Field::text("title"));
        app.save_collection(&mut collection, None)
            .await
            .expect("create collection");

        assert_eq!(
            *order.lock().unwrap(),
            vec![
                "collection-create",
                "model-create",
                "collection-validate",
                "model-validate",
                "model-create-execute",
                "collection-create-execute",
            ],
            "App::save_collection must run prepare (before hooks) -> validate -> execute"
        );
        app.shutdown();
    });
}

/// A before hook that breaks the collection is rejected by the validate hook,
/// and the failed save fires the after-error slot exactly once.
#[test]
fn validate_hook_rejects_a_broken_before_hook_mutation() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let mut app = boot(&log).await;

        type Order = Arc<Mutex<Vec<&'static str>>>;
        let order: Order = Arc::new(Mutex::new(Vec::new()));
        // The create hook runs first and leaves the collection unusable.
        let created = Arc::clone(&order);
        app.hooks_mut().on_collection_create.bind(move |event| {
            let created = Arc::clone(&created);
            event.collection.name = String::new();
            Box::pin(async move {
                created.lock().unwrap().push("create");
                Ok(())
            })
        });
        // The validate hook is the one that sees (and rejects) that mutation.
        let validated = Arc::clone(&order);
        app.hooks_mut().on_collection_validate.bind(move |event| {
            let validated = Arc::clone(&validated);
            let name = event.collection.name.clone();
            Box::pin(async move {
                validated.lock().unwrap().push("validate");
                if name.is_empty() {
                    return Err(Error::Hook("collection name is required".to_owned()));
                }
                Ok(())
            })
        });

        let mut collection = Collection::new_base("broken_by_create");
        collection.add_field(Field::text("title"));
        let error = app
            .save_collection(&mut collection, None)
            .await
            .expect_err("the validate hook must reject the create-hook mutation");
        assert!(
            matches!(error, Error::Hook(ref message) if message == "collection name is required"),
            "unexpected error: {error:?}"
        );
        assert_eq!(
            *order.lock().unwrap(),
            vec!["create", "validate"],
            "the validate hook must see the mutation made by the create hook"
        );

        let phases: Vec<_> = log.lock().unwrap().iter().map(|seen| seen.phase).collect();
        assert_eq!(
            phases,
            vec!["create", "create-error"],
            "the rejected save must fire the after-error slot exactly once"
        );
        assert!(
            log.lock().unwrap()[1]
                .error
                .as_deref()
                .is_some_and(|message| message.contains("collection name is required")),
            "the after-error event must carry the validation failure"
        );
        assert!(app.collection("broken_by_create").is_none());
        app.shutdown();
    });
}

/// `on_model_create` is the save's chain root: a handler that calls `next()`
/// runs PocketBase's one-off default (validate → execute → SQL → after-success).
#[test]
fn model_create_next_runs_the_write() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let mut app = boot(&log).await;

        let chain = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let before = Arc::clone(&chain);
        app.hooks_mut()
            .on_model_create
            .bind_tagged("chain_create", 0, move |event| {
                let before = Arc::clone(&before);
                Box::pin(async move {
                    before.lock().unwrap().push("before");
                    event.next().await?;
                    before.lock().unwrap().push("after");
                    Ok(())
                })
            });

        let mut collection = Collection::new_base("chain_create");
        collection.add_field(Field::text("title"));
        app.save_collection(&mut collection, None)
            .await
            .expect("the model chain must let the create run");

        assert!(
            !collection.id.is_empty(),
            "the default write assigns the collection id"
        );
        assert!(
            app.collection("chain_create").is_some(),
            "next() must run the SQL write"
        );
        assert_eq!(
            *chain.lock().unwrap(),
            vec!["before", "after"],
            "the handler must resume after the default ran"
        );
        // `boot` bound untagged recorders for every model slot; they continue
        // the chain too, so the default body fires validate → execute → SQL →
        // after-success after the tagged handler's `next()`.
        let phases: Vec<_> = log
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| seen.collection == "chain_create")
            .map(|seen| seen.phase)
            .collect();
        assert_eq!(
            phases,
            vec!["create", "validate", "create-execute", "create-success"],
            "next() runs the whole PocketBase default body"
        );
        app.shutdown();
    });
}

/// A handler that returns without `next()` skips the whole save body: no
/// validation, no execute slot, no SQL and no after-success (the ticket's
/// "默认闭包内跑校验/execute/SQL/after-success" contract).
#[test]
fn model_create_without_next_skips_the_write() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let mut app = boot(&log).await;

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        app.hooks_mut()
            .on_model_create
            .bind_tagged("chain_skip", 0, move |_event| {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // No `event.next()`: the default never runs.
                Box::pin(async { Ok(()) })
            });

        let mut collection = Collection::new_base("chain_skip");
        collection.add_field(Field::text("title"));
        app.save_collection(&mut collection, None)
            .await
            .expect("a stopped chain still reports success, like Go's nil save");

        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the handler ran once"
        );
        assert!(
            app.collection("chain_skip").is_none(),
            "no next() must skip the SQL write"
        );
        // The untagged `boot` recorder fired first (and continued the chain);
        // the tagged handler stopped it, so the save body never ran. PocketBase
        // still runs the success hooks: the trigger returned `nil`, so `Save`
        // reports success even though nothing was written (`core/db.go:337`).
        let phases: Vec<_> = log.lock().unwrap().iter().map(|seen| seen.phase).collect();
        assert_eq!(
            phases,
            vec!["create", "create-success"],
            "no next(): the body (validate/execute/SQL) is skipped, after-success still fires"
        );
        app.shutdown();
    });
}

/// PocketBase runs the save default *inside* `e.Next()`, so a handler mutation
/// made after `next()` must not reach the write.
#[test]
fn model_create_next_freezes_the_write_snapshot() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let mut app = boot(&log).await;

        app.hooks_mut()
            .on_model_create
            .bind_tagged("chain_frozen", 0, |event| {
                Box::pin(async move {
                    event.next().await?;
                    // A post-`next()` mutation: Go's default already ran, so
                    // this must never be persisted.
                    if let ModelValue::Collection(collection) = &mut event.model
                        && let Some(title) = collection
                            .fields
                            .iter_mut()
                            .find(|field| field.name == "title")
                    {
                        title.name = "mutated_after_next".to_owned();
                    }
                    Ok(())
                })
            });

        let mut collection = Collection::new_base("chain_frozen");
        collection.add_field(Field::text("title"));
        app.save_collection(&mut collection, None)
            .await
            .expect("the frozen save must succeed");

        let stored = app.collection("chain_frozen").expect("collection stored");
        assert!(
            stored.fields.iter().any(|field| field.name == "title"),
            "a mutation made after next() must not reach the SQL: {:?}",
            stored.fields
        );
        assert!(
            !stored
                .fields
                .iter()
                .any(|field| field.name == "mutated_after_next"),
            "the post-next() field name must not be persisted"
        );
        app.shutdown();
    });
}

/// A handler error raised *after* `next()` does not cancel the write: Go's
/// one-off default already committed it, and the error surfaces afterwards.
#[test]
fn model_create_next_error_still_commits() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let mut app = boot(&log).await;

        app.hooks_mut()
            .on_model_create
            .bind_tagged("chain_commit_then_error", 0, |event| {
                Box::pin(async move {
                    event.next().await?;
                    Err(Error::Hook("handler failed after next".to_owned()))
                })
            });

        let mut collection = Collection::new_base("chain_commit_then_error");
        collection.add_field(Field::text("title"));
        let error = app
            .save_collection(&mut collection, None)
            .await
            .expect_err("the handler error must be reported");
        assert!(
            matches!(error, Error::Hook(ref message) if message == "handler failed after next"),
            "unexpected error: {error:?}"
        );
        assert!(
            app.collection("chain_commit_then_error").is_some(),
            "the reached default committed the row before the handler failed"
        );
        let phases: Vec<_> = log.lock().unwrap().iter().map(|seen| seen.phase).collect();
        assert!(
            phases.contains(&"create-error"),
            "a handler error after next() must fire the after-error slot, got {phases:?}"
        );
        assert!(
            !phases.contains(&"create-success"),
            "the success slot must not fire when the chain failed, got {phases:?}"
        );
        app.shutdown();
    });
}

/// PocketBase runs the save default inside `e.Next()`, so the write error is
/// what the handler's `next().await?` returns (`core/db.go:268-272`).
#[test]
fn model_create_next_returns_the_write_error() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let mut app = boot(&log).await;
        let mut taken = Collection::new_base("chain_taken");
        taken.add_field(Field::text("title"));
        app.save_collection(&mut taken, None)
            .await
            .expect("seed collection");

        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::clone(&seen);
        app.hooks_mut()
            .on_model_create
            .bind_tagged("chain_taken", 0, move |event| {
                let recorder = Arc::clone(&recorder);
                Box::pin(async move {
                    // The one-off default (validation + SQL) runs here, so its
                    // error reaches this handler.
                    let error = event.next().await.expect_err("duplicate name must fail");
                    recorder.lock().unwrap().push(error.to_string());
                    Err(error)
                })
            });

        let mut duplicate = Collection::new_base("chain_taken");
        duplicate.add_field(Field::text("title"));
        let error = app
            .save_collection(&mut duplicate, None)
            .await
            .expect_err("the save must fail");
        assert!(
            error.to_string().contains("already exists"),
            "the write error must surface: {error:?}"
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "the handler saw the default's error");
        assert!(
            seen[0].contains("already exists"),
            "next() returned the default's write error, got {:?}",
            seen[0]
        );
        app.shutdown();
    });
}

/// A collection write failure fires the after-error slots inside the write
/// transaction: `event.app()` is transactional, it sees the uncommitted
/// `_collections` row, and the rollback removes it (the pooled app and the cache
/// never observe it).
#[test]
fn collection_write_error_sees_the_transaction_and_rolls_back() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let mut app = boot(&log).await;

        #[derive(Debug, Default)]
        struct Observed {
            transactional: bool,
            row: Option<String>,
            error: Option<String>,
        }
        let observed: Arc<Mutex<Observed>> = Arc::new(Mutex::new(Observed::default()));

        let seen = Arc::clone(&observed);
        app.hooks_mut()
            .on_model_after_create_error
            .bind(move |event| {
                if event.table_name() != "tx_uncommitted_collection" {
                    return Box::pin(async { Ok(()) });
                }
                let after_app = event.app().expect("after-error app");
                let seen = Arc::clone(&seen);
                let error = event.error.clone();
                Box::pin(async move {
                    // The `_collections` row was upserted inside the open
                    // transaction before the physical table sync failed: the
                    // scoped app sees it while the pooled app cannot.
                    let row = after_app
                        .db()
                        .with_conn(|conn| {
                            conn.query_row(
                                "SELECT name FROM _collections \
                                 WHERE name = 'tx_uncommitted_collection'",
                                [],
                                |row| row.get::<_, String>(0),
                            )
                        })
                        .await
                        .ok();
                    let mut observed = seen.lock().unwrap();
                    observed.transactional = after_app.is_transactional();
                    observed.row = row;
                    observed.error = Some(error);
                    Ok(())
                })
            });

        let mut collection = Collection::new_base("tx_uncommitted_collection");
        collection.add_field(Field::text("title"));
        // The `_collections` upsert succeeds; creating this index fails, so the
        // write fails *after* the uncommitted row exists.
        collection.add_index("idx_tx_broken", false, "missing_column", "");
        let error = app
            .save_collection(&mut collection, None)
            .await
            .expect_err("the broken index must fail the physical table sync");
        assert!(!error.to_string().is_empty());

        let (transactional, row, text) = {
            let observed = observed.lock().unwrap();
            (
                observed.transactional,
                observed.row.clone(),
                observed.error.clone().unwrap_or_default(),
            )
        };
        assert!(
            transactional,
            "the collection after-error slot must receive the transaction-bound app"
        );
        assert_eq!(
            row.as_deref(),
            Some("tx_uncommitted_collection"),
            "after-error must see the uncommitted _collections row"
        );
        assert!(
            text.contains("missing_column") || text.contains("no such column"),
            "the after-error event carries the write failure, got {text:?}"
        );

        let remaining: i64 = app
            .db()
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM _collections \
                     WHERE name = 'tx_uncommitted_collection'",
                    [],
                    |row| row.get(0),
                )
            })
            .await
            .expect("count _collections rows");
        assert_eq!(
            remaining, 0,
            "the failed collection save must roll back the _collections row"
        );
        assert!(
            app.collection("tx_uncommitted_collection").is_none(),
            "the cache must not publish a schema whose write rolled back"
        );
        app.shutdown();
    });
}

/// A collection delete failure fires the after-error slots inside the delete
/// transaction (`event.app()` is the scoped app) and the failed drop leaves the
/// collection cache untouched.
#[test]
fn collection_delete_error_fires_inside_the_delete_transaction() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let mut app = boot(&log).await;
        let system = app.collection("_superusers").expect("system collection");

        let transactional: Arc<Mutex<Option<bool>>> = Arc::new(Mutex::new(None));
        let seen = Arc::clone(&transactional);
        app.hooks_mut()
            .on_model_after_delete_error
            .bind(move |event| {
                if event.table_name() != "_superusers" {
                    return Box::pin(async { Ok(()) });
                }
                let after_app = event.app().expect("after-error app");
                let seen = Arc::clone(&seen);
                let error = event.error.clone();
                Box::pin(async move {
                    *seen.lock().unwrap() = Some(after_app.is_transactional());
                    assert!(
                        error.contains("system collections cannot be deleted"),
                        "the after-error event carries the drop failure, got {error:?}"
                    );
                    Ok(())
                })
            });

        let error = app
            .delete_collection(&system)
            .await
            .expect_err("a system collection cannot be dropped");
        assert!(
            error
                .to_string()
                .contains("system collections cannot be deleted"),
            "unexpected error: {error:?}"
        );
        assert_eq!(
            *transactional.lock().unwrap(),
            Some(true),
            "the delete failure must fire the after-error slot inside the transaction"
        );
        assert!(
            app.collection("_superusers").is_some(),
            "the failed drop must not remove the cached collection"
        );
        app.shutdown();
    });
}
