//! record-hooks scenarios: the `OnRecordCreate*` family.
//!
//! PocketBase's record hooks fire on the model stage for both the HTTP record
//! endpoints and the record service. The two examples here are the smallest
//! runnable shape every later scenario copies: boot the real app, create a
//! collection, drive the router, assert the persisted record.

use std::sync::{Arc, Mutex};

use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot, boot_with, boot_with_app, create_base, get, post_json};
use ferrobase_core::ChainEvent;

/// `POST /api/collections/{name}/records` persists the submitted fields.
///
/// This is the baseline the hook scenarios build on: a plain create with no
/// hook must round-trip the body through the real router, real model pipeline
/// and real SQLite write, and the created record must be readable afterwards.
///
/// Go equivalent (`OnRecordCreate` not registered):
///
/// ```go
/// record, err := app.Save(record) // POST /api/collections/posts/records
/// ```
#[tokio::test]
async fn record_create_persists_submitted_fields() {
    let app = boot().await;
    create_base(&app, "posts", vec![Field::text("title")]).await;

    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({"title": "hello"}),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());

    let created = reply.json();
    assert_eq!(created["title"], "hello");
    assert_eq!(created["collectionName"], "posts");
    let id = created["id"].as_str().expect("created record id");
    assert!(!id.is_empty(), "the create response must carry the new id");

    // The record is not only echoed: a fresh GET reads it back.
    let reply = get(&app, &format!("/api/collections/posts/records/{id}")).await;
    assert_eq!(reply.status, 200, "view response: {}", reply.text());
    assert_eq!(reply.json()["title"], "hello");
}

/// `OnRecordCreate` observes the prepared record; the write-back slot persists
/// the rewrite.
///
/// Go extension shape (the canonical PocketBase "uppercase the title" hook):
///
/// ```go
/// app.OnRecordCreate("posts").BindFunc(func(e *core.RecordEvent) error {
///     e.Record.Set("title", strings.ToUpper(e.Record.GetString("title")))
///     return e.Next()
/// })
/// ```
///
/// PocketBase treats `OnRecordCreate` as a write-back stage. Ferrobase splits
/// the two responsibilities, so the equivalent is registered on **both** slots:
///
/// * `hooks.on_record_create` — the same stage, but observation only. It sees
///   the prepared record (generated id, merged data) and its handler error
///   aborts the create; a mutation there is not written back.
/// * `hooks.on_record_create_execute` — the documented "force a field after
///   validation" slot; its mutated record is what the INSERT writes.
///
/// The test asserts both halves: the observer saw the submitted value, and the
/// uppercase rewrite reached SQLite (not just the response).
#[tokio::test]
async fn record_create_hook_rewrites_a_field_before_insert() {
    let observed: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = Arc::clone(&observed);
    let app = boot_with(move |hooks| {
        hooks
            .on_record_create
            .bind_tagged("posts", 0, move |event| {
                let log = Arc::clone(&log);
                let title = event.record.get_str("title");
                Box::pin(async move {
                    log.lock().expect("observation log").push(title);
                    Ok(())
                })
            });
        hooks
            .on_record_create_execute
            .bind_tagged("posts", 0, |event| {
                let title = event.record.get_str("title");
                event.record.set("title", title.to_uppercase());
                Box::pin(async { Ok(()) })
            });
    })
    .await;
    create_base(&app, "posts", vec![Field::text("title")]).await;

    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({"title": "hello"}),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());

    assert_eq!(
        observed.lock().expect("observation log").as_slice(),
        ["hello"],
        "on_record_create must see the submitted value once"
    );

    let created = reply.json();
    assert_eq!(
        created["title"], "HELLO",
        "the on_record_create_execute mutation must be the written value"
    );
    let id = created["id"].as_str().expect("created record id");

    let reply = get(&app, &format!("/api/collections/posts/records/{id}")).await;
    assert_eq!(reply.status, 200, "view response: {}", reply.text());
    assert_eq!(
        reply.json()["title"],
        "HELLO",
        "the hook mutation must be persisted, not only rendered"
    );
}

// ---------------------------------------------------------------------------
// Group harness
// ---------------------------------------------------------------------------
//
// Every scenario below boots the real app, binds the Rust equivalent of the Go
// extension and drives the real router / record service. The helpers collect
// the setup plumbing the nineteen scenarios share: auth records and their
// tokens (PocketBase's `e.Auth`), the superuser token (`e.HasSuperuserAuth()`),
// direct row reads for the assertions, and the before-write snapshot the
// after-success scenarios need (see [`bind_before_snapshot`]).
//
// # Record event payloads (measured against this tree)
//
// The corpus asserts what the hooks actually receive, so the mapping comments
// can name the difference instead of guessing:
//
// | Slot | `event.record.data()` | `event.record.original()` |
// |---|---|---|
// | `on_record_create` | submitted data + generated id | empty |
// | `on_record_validate` | full submitted data | empty |
// | `on_record_create_execute` | full submitted data | empty |
// | `on_record_create_success` | stored row | stored row (same) |
// | `on_record_update` | stored row + submitted patch | the old row |
// | `on_record_update_execute` | merged values about to be written | empty |
// | `on_record_update_success` | stored row (after the write) | stored row (same) |
// | `on_record_delete` | empty (id only) | empty |
// | `on_record_delete_execute` / `_success` | stored row | stored row (same) |
//
// After-success events additionally expose the pre-write row directly:
// `event.original()`, `event.original_str(field)` and `event.original_json()`
// (update/delete; `None` on create and on paths with no prior load). That is
// the Rust spelling of PocketBase's `e.Record.Original()` — beware that
// `event.record.original()` is **not**: the success record is rebuilt from the
// written row, so its own snapshot holds the new values.
//
// PocketBase hands every slot the very `*core.Record` the save persists, whose
// `Original()` keeps the pre-write snapshot (its `dbx` UPDATE does not re-scan
// the model). Ferrobase's update-before event clones the loaded row and loads
// the patch on top, so `original()` is the old row exactly like Go (P4); the
// before-slot delta is folded into the patch that is written (W15). The
// execute/validate events are hydrated from the values about to be written, so
// they carry no `original()` snapshot. A success scenario reads the old row
// through `event.original_str(field)` / `event.original_json()`: rec-014 uses
// that path. [`bind_before_snapshot`] remains only for the scenarios not yet
// migrated (rec-006, rec-012).

//
// # `e.Next()`
//
// Only the request hooks and query hooks are chains; `event.next().await`
// outside a chain is a no-op. A request hook that returns without `next()`
// skips the endpoint's default work and answers Go's un-written empty `200`.

use std::collections::HashMap;

use ferrobase_api::record_service::RecordAppExt;
use ferrobase_core::{App, AppHooks};
use ferrobase_schema::Collection;
use ferrobase_testkit::{Reply, TestApp};
use http::{HeaderMap, HeaderValue, Method, header};
use serde_json::Value;

/// Plain-text password shared by the seeded superuser and the auth records.
pub(crate) const CORPUS_PASSWORD: &str = "corpus-password";
/// `bcrypt(CORPUS_PASSWORD)`, cost 10, `$2a$` prefix (PocketBase's format).
const CORPUS_PASSWORD_HASH: &str = "$2a$10$Rmw3dN1.ytoo.Vbf9UrlV.QGHUSRDGUisph9zV.SsytP34nedBJEm";
/// Id of the superuser every scenario seeds when it needs `e.HasSuperuserAuth()`.
const SUPERUSER_ID: &str = "su_record_hooks";
/// Login identity of [`SUPERUSER_ID`].
const SUPERUSER_EMAIL: &str = "su-record-hooks@corpus.local";

/// A hook log that scenarios fill from inside handlers.
pub(crate) type Log<T> = Arc<Mutex<Vec<T>>>;
/// Stored rows captured before an update, keyed by record id.
pub(crate) type Snapshots = Arc<Mutex<HashMap<String, Value>>>;

/// Snapshots every logged item.
pub(crate) fn take<T: Clone>(log: &Log<T>) -> Vec<T> {
    log.lock().expect("hook log").clone()
}

/// Pushes one item onto a shared observation log.
pub(crate) fn push<T>(log: &Log<T>, item: T) {
    log.lock().expect("hook log").push(item);
}

/// Sends a JSON request through the real router, with an optional auth token.
pub(crate) async fn send(
    app: &TestApp,
    method: Method,
    path: &str,
    body: Option<Value>,
    token: Option<&str>,
) -> Reply {
    let mut headers = HeaderMap::new();
    if let Some(token) = token {
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(token).expect("the token is a valid header value"),
        );
    }
    app.oneshot(method, path, body, headers).await
}

/// Sends an authenticated (or anonymous) body-less `GET`.
pub(crate) async fn get_as(app: &TestApp, path: &str, token: Option<&str>) -> Reply {
    send(app, Method::GET, path, None, token).await
}

/// Sends an authenticated (or anonymous) JSON `PATCH`.
pub(crate) async fn patch_json(
    app: &TestApp,
    path: &str,
    body: Value,
    token: Option<&str>,
) -> Reply {
    send(app, Method::PATCH, path, Some(body), token).await
}

/// Sends an authenticated (or anonymous) `DELETE`.
pub(crate) async fn delete_as(app: &TestApp, path: &str, token: Option<&str>) -> Reply {
    send(app, Method::DELETE, path, None, token).await
}

/// Creates an auth collection with PocketBase's default auth fields plus
/// `fields`, and public rules so scenarios can drive it with record tokens.
pub(crate) async fn create_auth_collection(
    app: &TestApp,
    name: &str,
    fields: Vec<Field>,
) -> Arc<Collection> {
    let mut collection = Collection::new_auth(name);
    collection.ensure_timestamps();
    for field in fields {
        collection.add_field(field);
    }
    collection.create_rule = Some(String::new());
    collection.update_rule = Some(String::new());
    collection.delete_rule = Some(String::new());
    collection.list_rule = Some(String::new());
    collection.view_rule = Some(String::new());
    if let Ok(options) = collection.options.as_auth_mut() {
        options.auth_rule = Some(String::new());
    }
    app.app()
        .save_collection(&mut collection, None)
        .await
        .expect("save the record-hooks auth collection");
    app.app()
        .collection(name)
        .expect("the saved auth collection is cached")
}

/// Extends PocketBase's built-in `users` auth collection instead of creating one.
///
/// A fresh PocketBase v0.42.3 data directory already contains `users`
/// (non-system) auth collection — see
/// `crates/ferrobase-core/src/system_collections.json`, which `ferrobase-core`
/// bootstraps verbatim — so a scenario that needs that exact name must update
/// the stored row. `_collections.name` is `UNIQUE NOT NULL`, so saving a second
/// `users` collection fails with `UNIQUE constraint failed: _collections.name`.
/// Fields that already exist (the built-in `name`/`avatar`) are left untouched;
/// the rules are opened the same way [`create_auth_collection`] opens them so a
/// record token can drive the collection.
pub(crate) async fn open_users_collection(app: &TestApp, fields: Vec<Field>) -> Arc<Collection> {
    let original = app
        .app()
        .collection("users")
        .expect("the bootstrap ships the built-in `users` collection");
    let mut collection = (*original).clone();
    for field in fields {
        if collection.field(&field.name).is_none() {
            collection.add_field(field);
        }
    }
    collection.create_rule = Some(String::new());
    collection.update_rule = Some(String::new());
    collection.delete_rule = Some(String::new());
    collection.list_rule = Some(String::new());
    collection.view_rule = Some(String::new());
    app.app()
        .save_collection(&mut collection, Some(original.as_ref()))
        .await
        .expect("update the built-in users collection");
    app.app()
        .collection("users")
        .expect("the updated users collection is cached")
}

/// Creates a public base collection with one text field and an index on it.
///
/// A `unique` index is the schema declaration behind PocketBase's
/// `validation_not_unique`, so the error scenarios can provoke a conflict with
/// ordinary field values instead of hand-writing SQL.
pub(crate) async fn create_indexed_base(
    app: &TestApp,
    name: &str,
    field: &str,
    unique: bool,
) -> Arc<Collection> {
    let mut collection = Collection::new_base(name);
    collection.add_field(Field::text(field));
    collection.add_index(
        &format!("idx_{name}_{field}"),
        unique,
        &format!("`{field}`"),
        "",
    );
    collection.create_rule = Some(String::new());
    collection.update_rule = Some(String::new());
    collection.delete_rule = Some(String::new());
    collection.list_rule = Some(String::new());
    collection.view_rule = Some(String::new());
    app.app()
        .save_collection(&mut collection, None)
        .await
        .expect("save the record-hooks indexed collection");
    app.app()
        .collection(name)
        .expect("the saved indexed collection is cached")
}

/// Replaces the cached collection with the result of `edit`.
///
/// The platform-record scenarios change one rule at a time (PocketBase's admin
/// UI does the same through `PATCH /api/collections/{id}`) and read the new
/// state back from the cache, so the router sees the update.
pub(crate) async fn edit_collection(
    app: &TestApp,
    name: &str,
    edit: impl FnOnce(&mut Collection),
) -> Arc<Collection> {
    let original = app
        .app()
        .collection(name)
        .expect("the edited collection is cached");
    let mut collection = (*original).clone();
    edit(&mut collection);
    app.app()
        .save_collection(&mut collection, Some(original.as_ref()))
        .await
        .expect("update the record-hooks collection");
    app.app()
        .collection(name)
        .expect("the updated collection is cached")
}

/// Posts one record and returns its id, asserting the create succeeded.
pub(crate) async fn seed_record(app: &TestApp, collection: &str, body: Value) -> String {
    let reply = post_json(app, &format!("/api/collections/{collection}/records"), body).await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "seed {collection}: {}",
        reply.text()
    );
    reply.json()["id"]
        .as_str()
        .expect("seeded record id")
        .to_owned()
}

/// A deterministic auth `tokenKey` that satisfies PocketBase's schema.
///
/// The built-in `users` collection declares `tokenKey` as `min: 30, max: 60`
/// (`autogeneratePattern: [a-zA-Z0-9]{50}`), so the corpus value is padded to
/// that width instead of using a short `tok_<id>` that a field validation pass
/// would reject.
pub(crate) fn corpus_token_key(id: &str) -> String {
    let mut token_key = format!("tok_{id}");
    token_key.push_str(&"0".repeat(50usize.saturating_sub(token_key.chars().count())));
    token_key
}

/// Inserts a verified auth record with the shared corpus password.
///
/// The row is inserted directly (PocketBase's own tests seed `_superusers` the
/// same way): the auth create flow would send a verification mail, which is not
/// what these scenarios are about. Every later step goes through the router.
///
/// The built-in `users` collection constrains `tokenKey` to 30..=60 characters
/// and `id` to exactly the 15-character autogenerate pattern, so the seeded
/// token key is padded to the 50-character width both schemas accept; callers
/// that update the seeded record itself must pass an id of that shape.
pub(crate) async fn seed_auth_user(app: &TestApp, collection: &str, id: &str, email: &str) {
    let sql = format!(
        "INSERT INTO `{collection}`
            (id, email, password, tokenKey, verified, emailVisibility, created, updated)
         VALUES (?1, ?2, ?3, ?4, 1, 0, '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')"
    );
    let token_key = corpus_token_key(id);
    app.app()
        .db()
        .with_write(|conn| {
            conn.execute(&sql, [id, email, CORPUS_PASSWORD_HASH, token_key.as_str()])
                .map(|_| ())
        })
        .await
        .expect("seed the record-hooks auth record");
}

/// Inserts the single superuser the scenarios log in as.
pub(crate) async fn seed_superuser(app: &TestApp) {
    app.app()
        .db()
        .with_write(|conn| {
            conn.execute(
                "INSERT INTO `_superusers`
                    (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                 VALUES (?1, ?2, 'corpus_token_key_record_hooks_0000000000000000000', ?3, 0, 1,
                         '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                [SUPERUSER_ID, CORPUS_PASSWORD_HASH, SUPERUSER_EMAIL],
            )
            .map(|_| ())
        })
        .await
        .expect("seed the record-hooks superuser");
}

/// Logs `identity` in through the real password-auth endpoint.
pub(crate) async fn login(app: &TestApp, collection: &str, identity: &str) -> String {
    let reply = crate::post_json(
        app,
        &format!("/api/collections/{collection}/auth-with-password"),
        json!({ "identity": identity, "password": CORPUS_PASSWORD }),
    )
    .await;
    assert_eq!(
        reply.status,
        200,
        "password auth for `{collection}`: {}",
        reply.text()
    );
    let token = reply.json()["token"]
        .as_str()
        .expect("the auth response carries a token")
        .to_owned();
    assert!(!token.is_empty(), "the auth token must not be empty");
    token
}

/// Seeds the superuser (idempotent per scenario app) and returns its token.
pub(crate) async fn superuser_token(app: &TestApp) -> String {
    seed_superuser(app).await;
    login(app, "_superusers", SUPERUSER_EMAIL).await
}

/// Reads one persisted value (`None` when the row or column is missing).
pub(crate) async fn db_string(app: &TestApp, sql: &str, param: &str) -> Option<String> {
    app_db_string(app.app(), sql, param).await
}

/// [`db_string`] for a hook handler that already holds the app handle.
pub(crate) async fn app_db_string(app: &App, sql: &str, param: &str) -> Option<String> {
    let sql = sql.to_owned();
    let param = param.to_owned();
    app.db()
        .with_conn(move |conn| {
            conn.query_row(&sql, [param.as_str()], |row| row.get::<_, String>(0))
        })
        .await
        .ok()
}

/// Reads one persisted integer (`0` when the row or column is missing).
pub(crate) async fn db_i64(app: &TestApp, sql: &str, param: &str) -> i64 {
    let sql = sql.to_owned();
    let param = param.to_owned();
    app.app()
        .db()
        .with_conn(move |conn| conn.query_row(&sql, [param.as_str()], |row| row.get::<_, i64>(0)))
        .await
        .unwrap_or(0)
}

/// Counts the rows a query returns.
pub(crate) async fn db_count(app: &TestApp, sql: &str) -> i64 {
    let sql = sql.to_owned();
    app.app()
        .db()
        .with_conn(move |conn| conn.query_row(&sql, [], |row| row.get::<_, i64>(0)))
        .await
        .expect("count rows")
}

/// Reads the first column of the first row of a parameterless query.
pub(crate) async fn db_first_string(app: &TestApp, sql: &str) -> Option<String> {
    let sql = sql.to_owned();
    app.app()
        .db()
        .with_conn(move |conn| conn.query_row(&sql, [], |row| row.get::<_, String>(0)))
        .await
        .ok()
}

/// Reads the first column of every row of a parameterless query.
pub(crate) async fn db_string_rows(app: &TestApp, sql: &str) -> Vec<String> {
    let sql = sql.to_owned();
    app.app()
        .db()
        .with_conn(move |conn| {
            let mut statement = conn.prepare(&sql)?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            let mut values = Vec::new();
            for row in rows {
                values.push(row?);
            }
            Ok(values)
        })
        .await
        .expect("query a string column")
}

/// Reads the first integer of the first row of a parameterless query.
pub(crate) async fn db_first_i64(app: &TestApp, sql: &str) -> i64 {
    let sql = sql.to_owned();
    app.app()
        .db()
        .with_conn(move |conn| conn.query_row(&sql, [], |row| row.get::<_, i64>(0)))
        .await
        .unwrap_or(0)
}

/// Reads one string column of every row a one-parameter query returns, for a
/// hook handler that already holds the app handle.
pub(crate) async fn app_db_string_column(app: &App, sql: &str, param: &str) -> Vec<String> {
    let sql = sql.to_owned();
    let param = param.to_owned();
    app.db()
        .with_conn(move |conn| {
            let mut statement = conn.prepare(&sql)?;
            let rows = statement.query_map([param.as_str()], |row| row.get::<_, String>(0))?;
            let mut values = Vec::new();
            for row in rows {
                values.push(row?);
            }
            Ok(values)
        })
        .await
        .expect("query a string column")
}

/// Runs one `UPDATE`/`INSERT` with a single bound parameter.
pub(crate) async fn db_execute(app: &TestApp, sql: &str, param: &str) {
    app_db_execute(app.app(), sql, param).await
}

/// [`db_execute`] for a hook handler that already holds the app handle.
pub(crate) async fn app_db_execute(app: &App, sql: &str, param: &str) {
    let sql = sql.to_owned();
    let param = param.to_owned();
    app.db()
        .with_write(move |conn| conn.execute(&sql, [param.as_str()]).map(|_| ()))
        .await
        .expect("run a write statement");
}

/// Captures the stored row of an update right before the write.
///
/// Legacy helper kept for scenarios that have not migrated to
/// [`RecordEvent::original_str`] yet (rec-006, rec-012; rec-014 shows the new
/// shape). PocketBase's `OnRecordAfterUpdateSuccess` exposes the pre-write row
/// as `e.Record.Original()`; in Rust that is `event.original_str(field)` /
/// `event.original_json()`, so new scenarios should not need this snapshot.
pub(crate) fn bind_before_snapshot(
    hooks: &mut AppHooks,
    collection_name: &'static str,
    snapshots: Snapshots,
) {
    hooks
        .on_record_update
        .bind_tagged(collection_name, 0, move |event| {
            let snapshots = Arc::clone(&snapshots);
            Box::pin(async move {
                let id = event.record.id().to_owned();
                let collection = event.record.collection_arc().clone();
                let Some(app) = event.app() else {
                    return Ok(());
                };
                if let Ok(Some(stored)) = app.record_service().find_by_id(&collection, &id).await {
                    snapshots
                        .lock()
                        .expect("before snapshot log")
                        .insert(id, stored.json());
                }
                Ok(())
            })
        });
}

/// The snapshot [`bind_before_snapshot`] captured for `id` (`Null` when none).
pub(crate) fn snapshot_of(snapshots: &Snapshots, id: &str) -> Value {
    snapshots
        .lock()
        .expect("before snapshot log")
        .get(id)
        .cloned()
        .unwrap_or(Value::Null)
}

/// Skips the outgoing mail transport (the corpus has no SMTP server).
///
/// PocketBase's `SendInterceptor` chain has the transport as its terminal
/// element; an `on_mailer_send` handler that sets `skip_send` and calls
/// `next()` keeps the documented success path without touching a transport.
pub(crate) fn skip_outgoing_mail(hooks: &mut AppHooks) {
    hooks.on_mailer_send.bind(|event| {
        event.skip_send = true;
        Box::pin(async move { event.next().await })
    });
}

/// A plain `A.B.C.D` subnet mask whose bits are contiguous ones then zeroes.
pub(crate) fn valid_subnet_mask(mask: &str) -> bool {
    let octets = mask.split('.').collect::<Vec<_>>();
    if octets.len() != 4 {
        return false;
    }
    let mut bits = 0_u32;
    for octet in octets {
        let Ok(value) = octet.parse::<u8>() else {
            return false;
        };
        bits = (bits << 8) | u32::from(value);
    }
    // A valid mask is 1...10...0: flipping it gives 0...01...1 and adding one
    // yields a single power of two (or zero for the all-ones mask).
    let inverted = !bits;
    inverted & inverted.wrapping_add(1) == 0
}

#[path = "decl-001.rs"]
mod decl_001;
#[path = "rec-001.rs"]
mod rec_001;
#[path = "rec-002.rs"]
mod rec_002;
#[path = "rec-003.rs"]
mod rec_003;
#[path = "rec-004.rs"]
mod rec_004;
#[path = "rec-005.rs"]
mod rec_005;
#[path = "rec-006.rs"]
mod rec_006;
#[path = "rec-007.rs"]
mod rec_007;
#[path = "rec-008.rs"]
mod rec_008;
#[path = "rec-009.rs"]
mod rec_009;
#[path = "rec-010.rs"]
mod rec_010;
#[path = "rec-011.rs"]
mod rec_011;
#[path = "rec-012.rs"]
mod rec_012;
#[path = "rec-013.rs"]
mod rec_013;
#[path = "rec-014.rs"]
mod rec_014;
#[path = "rec-015.rs"]
mod rec_015;
#[path = "rec-016.rs"]
mod rec_016;
#[path = "rec-017.rs"]
mod rec_017;
#[path = "rec-018.rs"]
mod rec_018;
#[path = "rec-019.rs"]
mod rec_019;
#[path = "spec_crud_001.rs"]
mod spec_crud_001;
#[path = "spec_crud_002.rs"]
mod spec_crud_002;
#[path = "spec_crud_003.rs"]
mod spec_crud_003;
#[path = "spec_crud_004.rs"]
mod spec_crud_004;
#[path = "spec_crud_005.rs"]
mod spec_crud_005;
#[path = "spec_crud_006.rs"]
mod spec_crud_006;
#[path = "spec_platform_records_005.rs"]
mod spec_platform_records_005;
#[path = "spec_platform_records_006.rs"]
mod spec_platform_records_006;
#[path = "spec_platform_records_007.rs"]
mod spec_platform_records_007;
#[path = "spec_platform_records_008.rs"]
mod spec_platform_records_008;
#[path = "spec_record_001.rs"]
mod spec_record_001;
#[path = "spec_record_002.rs"]
mod spec_record_002;
#[path = "spec_record_003.rs"]
mod spec_record_003;
#[path = "spec_record_004.rs"]
mod spec_record_004;
#[path = "spec_record_005.rs"]
mod spec_record_005;
#[path = "spec_record_006.rs"]
mod spec_record_006;
#[path = "spec_record_007.rs"]
mod spec_record_007;
#[path = "spec_record_008.rs"]
mod spec_record_008;
#[path = "spec_record_009.rs"]
mod spec_record_009;
#[path = "spec_record_010.rs"]
mod spec_record_010;
#[path = "spec_record_011.rs"]
mod spec_record_011;
#[path = "spec_record_012.rs"]
mod spec_record_012;
#[path = "spec_record_013.rs"]
mod spec_record_013;
#[path = "spec_record_014.rs"]
mod spec_record_014;

#[path = "dx-fixture-001.rs"]
mod dx_fixture_001;

#[path = "dx-service-001.rs"]
mod dx_service_001;
