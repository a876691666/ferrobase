//! Shared bootstrap for the `ferrobase-api` integration tests.
//!
//! Each file in `tests/` is compiled as its own crate, so this module is
//! compiled once per test binary and every binary only uses part of it. The
//! module-wide `dead_code` allow below is therefore expected, not a smell.

#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ferrobase_core::{App, Config};
use ferrobase_schema::{Collection, Field};

/// Returns a fresh, process-unique temporary directory for `label`.
///
/// The counter keeps two directories unique even when they are allocated in
/// the same nanosecond, and the process id keeps concurrent test binaries
/// apart.
pub fn unique_dir(label: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "ferrobase-api-{label}-{}-{nanos}-{id}",
        std::process::id()
    ))
}

/// Boots a fresh, bootstrapped [`App`] in its own temporary directory.
pub async fn boot_app(label: &str) -> App {
    boot_app_at(unique_dir(label)).await
}

/// Boots a fresh, bootstrapped [`App`] in `dir`.
///
/// The few tests that need the data directory afterwards (to open the SQLite
/// file or the storage root themselves) allocate it with [`unique_dir`] and
/// hand it to this function, so the boot sequence still lives in one place.
pub async fn boot_app_at(dir: impl Into<PathBuf>) -> App {
    let config = Config::new(dir, "127.0.0.1:0".parse().unwrap(), true);
    let mut app = App::new(config);
    app.bootstrap().await.expect("bootstrap app");
    app
}

/// Creates a base collection with `fields` and every access rule public, then
/// saves it and returns the cached collection.
pub async fn base_collection(app: &App, name: &str, fields: Vec<Field>) -> Arc<Collection> {
    save_base(app, name, fields, true).await
}

/// Creates a base collection with `fields` and **no** access rules (PocketBase
/// treats a missing rule as superuser-only), then saves it and returns the
/// cached collection.
///
/// Tests that assert the stored collection still has `None` rules after an
/// aborted update need this variant; going through [`base_collection`] would
/// turn every rule into `Some("")` and change what they assert.
pub async fn base_collection_restricted(
    app: &App,
    name: &str,
    fields: Vec<Field>,
) -> Arc<Collection> {
    save_base(app, name, fields, false).await
}

async fn save_base(
    app: &App,
    name: &str,
    fields: Vec<Field>,
    public_rules: bool,
) -> Arc<Collection> {
    let mut collection = Collection::new_base(name);
    for field in fields {
        collection.add_field(field);
    }
    if public_rules {
        collection.create_rule = Some(String::new());
        collection.update_rule = Some(String::new());
        collection.delete_rule = Some(String::new());
        collection.list_rule = Some(String::new());
        collection.view_rule = Some(String::new());
    }
    app.save_collection(&mut collection, None)
        .await
        .expect("save collection");
    app.collection(name).expect("cached collection")
}
