//! Runnable Ferrobase equivalents for real PocketBase extension scenarios.
//!
//! Every scenario in [`scenarios`] is a `#[tokio::test]` that boots the real
//! application (SQLite `pb_data` in a temporary directory) and drives the real
//! router through the in-process [`TestApp::oneshot`] helper. Nothing is mocked
//! at the HTTP, hook or database layer: the point of this package is to show
//! that code an ecosystem project wrote against PocketBase behaves the same
//! when rewritten against Ferrobase.
//!
//! The package is a test column, not a library:
//!
//! * `manifest.json` is the index (one row per scenario; `cargo test -p
//!   pb-corpus` reads it).
//! * `src/scenarios/<group>/` holds the scenarios, grouped by hook family.
//! * `README.md` explains how to read one and the Go↔Rust mapping.
//!
//! `ferrobase-testkit` is a dev-dependency, so the harness and [`scenarios`]
//! are `cfg(test)`-gated: run them with `cargo test -p pb-corpus`. A plain
//! `cargo check` sees an empty library.
//!
//! [`TestApp::oneshot`]: ferrobase_testkit::TestApp::oneshot

#[cfg(test)]
pub mod scenarios;

#[cfg(test)]
use std::sync::Arc;

#[cfg(test)]
use ferrobase_core::{App, AppHooks};
#[cfg(test)]
use ferrobase_schema::{Collection, Field};
#[cfg(test)]
use ferrobase_testkit::{Reply, TestApp};
#[cfg(test)]
use http::{HeaderMap, Method};
#[cfg(test)]
use serde_json::Value;

/// Boots a default app (fresh temporary `pb_data`, development mode).
#[cfg(test)]
pub async fn boot() -> TestApp {
    TestApp::new().await
}

/// Boots an app after `setup` has bound extra hooks on it.
///
/// The setup runs before `bootstrap()`, exactly like a PocketBase
/// `OnBootstrap` registration in `main.go`, so a hook can also observe the
/// bootstrap itself. Use [`TestApp::builder`] directly when the test also needs
/// config knobs.
#[cfg(test)]
pub async fn boot_with(setup: impl FnOnce(&mut AppHooks) + 'static) -> TestApp {
    TestApp::builder()
        .expect("create the pb-corpus temporary directory")
        .with_hook_setup(setup)
        .build()
        .await
        .expect("bootstrap the pb-corpus app")
}

/// Boots an app and runs a setup step against the **whole app**.
///
/// [`boot_with`] hands out `&mut AppHooks`, which is enough for a raw
/// `bind_tagged` but not for declarative installation: `AppInstallExt` needs
/// `&mut App`, and a stateful declaration is bound through its generated
/// `*_with_instance` function against the app's registry. Scenarios that use
/// `#[hook]` / `#[controller]` should start here.
#[cfg(test)]
pub async fn boot_with_app(setup: impl FnOnce(&mut App) + 'static) -> TestApp {
    TestApp::builder()
        .expect("create the pb-corpus temporary directory")
        .with_app_setup(setup)
        .build()
        .await
        .expect("bootstrap the pb-corpus app")
}

/// Creates a public base collection with `fields` and returns the cached one.
///
/// This is the Rust equivalent of a collection created from the admin UI
/// (`POST /api/collections`): every access rule is the empty string, so the
/// record endpoints below are reachable without a superuser token. Scenarios
/// that exercise superuser-only behaviour create the collection themselves.
#[cfg(test)]
pub async fn create_base(app: &TestApp, name: &str, fields: Vec<Field>) -> Arc<Collection> {
    let mut collection = Collection::new_base(name);
    for field in fields {
        collection.add_field(field);
    }
    collection.create_rule = Some(String::new());
    collection.update_rule = Some(String::new());
    collection.delete_rule = Some(String::new());
    collection.list_rule = Some(String::new());
    collection.view_rule = Some(String::new());
    app.app()
        .save_collection(&mut collection, None)
        .await
        .expect("save the pb-corpus collection");
    app.app()
        .collection(name)
        .expect("the saved collection is cached")
}

/// Sends a JSON `POST` through the real router.
#[cfg(test)]
pub async fn post_json(app: &TestApp, path: &str, body: Value) -> Reply {
    app.oneshot(Method::POST, path, Some(body), HeaderMap::new())
        .await
}

/// Sends a body-less `GET` through the real router.
#[cfg(test)]
pub async fn get(app: &TestApp, path: &str) -> Reply {
    app.oneshot(Method::GET, path, None, HeaderMap::new()).await
}
