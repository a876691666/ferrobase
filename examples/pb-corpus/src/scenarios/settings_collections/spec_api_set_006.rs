// id: set-006
// source: pedrozadotdev/pocketblocks
//         https://github.com/pedrozadotdev/pocketblocks/blob/690785eba0f0386dbb419a8b6bbc84f2e13ad694/server/migrations/pbl_setup.go#L13-L29
//         (AGPL-3.0-only, 690785eba0f0386dbb419a8b6bbc84f2e13ad694)
// license: AGPL-3.0-only, commit 690785eba0f0386dbb419a8b6bbc84f2e13ad694
// pb_ref: server/migrations/pbl_setup.go:13-29 (`m.Register(func(db
//         dbx.Builder) error { ... dao.FindCollectionByNameOrId(...);
//         usersCollection.System = true; usersCollection.Schema.AddField(
//         &schema.SchemaField{... FieldTypeText ...}); ... })`). AGPL source:
//         behaviour summary only, no quoted code.
//
// design intent (from the PocketBase source; AGPL so summarised, not quoted):
// the setup migration pins the `users` collection as a system collection and
// adds a text field to it. It is an app-aware migration (`m.Register(func(app)`)
// because it edits the collection model, not raw SQL.
//
// Ferrobase mapping: `ferrobase_core::app::AppMigration` runs the body against the
// transaction-bound app, so `App::collection()` + `Collection::add_field` +
// `save_collection_without_cache` express the same schema edit; the history row
// goes into the shared `_migrations` table. `down` restores the previous shape.
//
// deferred: none — the system flag, the added field and the `down` reversal are
// asserted through the cache and the `_collections` row.

use std::sync::Arc;

use ferrobase_core::App;
use ferrobase_core::app::{AppMigration, AppMigrationFuture, AppMigrations};
use ferrobase_schema::{Field, FieldType};
use serde_json::json;

use crate::post_json;

fn up(app: Arc<App>) -> AppMigrationFuture {
    Box::pin(async move {
        assert!(
            app.is_transactional(),
            "the migration body is transactional"
        );
        let mut users = (*app.collection("users").expect("built-in users")).clone();
        let old = users.clone();
        // `usersCollection.System = true`
        users.system = true;
        // `usersCollection.Schema.AddField(&schema.SchemaField{Type:
        // schema.FieldTypeText, Name: "role", ...})`
        users.add_field(Field::text("role"));
        app.save_collection_without_cache(&mut users, Some(&old))
            .await?;
        Ok(())
    })
}

fn down(app: Arc<App>) -> AppMigrationFuture {
    Box::pin(async move {
        let mut users = (*app.collection("users").expect("built-in users")).clone();
        let old = users.clone();
        users.remove_field("role");
        users.system = false;
        app.save_collection_without_cache(&mut users, Some(&old))
            .await?;
        Ok(())
    })
}

#[tokio::test]
async fn set_006_migration_marks_users_system_and_adds_a_text_field() {
    let app = crate::boot().await;
    let before = app
        .app()
        .collection("users")
        .expect("users")
        .as_ref()
        .clone();
    assert!(!before.system, "the stock users collection is not system");
    assert!(before.field("role").is_none());

    let mut registry = AppMigrations::new();
    registry.register(AppMigration {
        file: "pbl_setup.go",
        up,
        down,
    });
    assert_eq!(
        registry.up(&app.app_arc()).await.expect("apply setup"),
        ["pbl_setup.go"]
    );
    app.app().reload_collections().await.expect("reload schema");

    let users = (*app.app().collection("users").expect("users")).clone();
    assert!(users.system, "the users collection is marked system");
    let role = users.field("role").expect("the role field was added");
    assert_eq!(role.field_type, FieldType::Text);

    // The persisted `_collections` row carries both changes.
    let (system, fields): (i64, String) = app
        .app()
        .db()
        .with_conn(|conn| {
            conn.query_row(
                "SELECT system, fields FROM `_collections` WHERE name = 'users'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
        })
        .await
        .expect("read the persisted users collection");
    assert_eq!(system, 1);
    assert!(fields.contains("\"role\""), "{fields}");

    // The new field is live: the public signup endpoint accepts it.
    let reply = post_json(
        &app,
        "/api/collections/users/records",
        json!({
            "email": "set006@corpus.local",
            "password": "corpus-password",
            "passwordConfirm": "corpus-password",
            "role": "editor",
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "signup: {}", reply.text());
    assert_eq!(reply.json()["role"], "editor");

    // `down` restores the stock collection shape.
    assert_eq!(
        registry.down(&app.app_arc(), 1).await.expect("revert"),
        ["pbl_setup.go"]
    );
    app.app().reload_collections().await.expect("reload schema");
    let users = (*app.app().collection("users").expect("users")).clone();
    assert!(!users.system);
    assert!(users.field("role").is_none());
}
