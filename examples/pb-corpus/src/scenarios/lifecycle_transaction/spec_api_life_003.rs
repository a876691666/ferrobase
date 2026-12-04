// id: life-003
// source: seriousm4x/UpSnap
//         https://github.com/seriousm4x/UpSnap/blob/14b9e031d5a97728820fd978dac2fd78fc457005/backend/migrations/1737069556_url_to_string_devices.go#L8-L56
//         (MIT, 14b9e031d5a97728820fd978dac2fd78fc457005)
// license: MIT, commit 14b9e031d5a97728820fd978dac2fd78fc457005
// pb_ref: backend/migrations/1737069556_url_to_string_devices.go:8-56
//         (`m.Register(func(app core.App) error { return
//         app.RunInTransaction(func(txApp core.App) error { ...
//         txApp.FindCollectionByNameOrId, collection.Fields.AddAt(6, newField),
//         txApp.Save(collection), txApp.FindAllRecords, record.Set,
//         txApp.Save(record), collection.Fields.RemoveByName,
//         renamedField.SetName ... }) })`).
//
// design intent (from the PocketBase source): the UpSnap migration rewrites the
// `devices` schema and its rows in one transaction: add a text field, copy the
// old `url` value into it for every existing row through the record model, then
// remove the retired field and rename the new one to `url`. `m.Register` hands
// the migration an `app`, so the whole body uses the collection/record API
// inside `RunInTransaction`; `down` reverses it.
//
// Ferrobase mapping: `ferrobase_core::app::AppMigration` gives the body an
// `Arc<App>` bound to the migration's data transaction (the `txApp`
// equivalent), and `AppMigrations` records it in the shared `_migrations`
// history. The body uses `save_collection_without_cache` (the transaction-safe
// collection write), `record_service().find_by_id` + `Record::set` +
// `RecordService::save` for the row rewrite, then reloads the cache once the
// migration committed.
//
// deferred: none — the schema change, the row rewrite, the history row and the
// `down` reversal are all observable.

use std::sync::Arc;

use ferrobase_api::record_service::RecordAppExt;
use ferrobase_core::app::{AppMigration, AppMigrationFuture, AppMigrations};
use ferrobase_core::{App, Error};

use http::StatusCode;
use serde_json::json;

use crate::post_json;

const COLLECTION: &str = "devices";

/// `up`: add `new_field`, copy `url` into it for every row, then drop `url` and
/// rename `new_field` to `url`.
fn up(app: Arc<App>) -> AppMigrationFuture {
    Box::pin(async move {
        assert!(
            app.is_transactional(),
            "the migration body is transactional"
        );
        let mut collection = (*app
            .collection(COLLECTION)
            .expect("devices collection is cached"))
        .clone();
        let original = collection.clone();

        // `collection.Fields.AddAt(6, newField)`: insert the text field at the
        // documented slot (after the default columns).
        let mut new_field = ferrobase_schema::Field::text("new_field");
        new_field.id = "newfield0000001".to_owned();
        let position = 6.min(collection.fields.len());
        collection.fields.insert(position, new_field);
        app.save_collection_without_cache(&mut collection, Some(&original))
            .await?;

        // `txApp.FindAllRecords` + `record.Set("new_field", url)` +
        // `txApp.Save(record)` through the real record pipeline.
        let ids: Vec<String> = app
            .db()
            .with_conn(|conn| {
                let mut statement = conn.prepare("SELECT id FROM `devices` ORDER BY id")?;
                let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
                rows.collect()
            })
            .await?;
        for id in ids {
            let mut record = app
                .record_service()
                .find_by_id(&collection, &id)
                .await
                .map_err(|error| Error::Hook(format!("{error:?}")))?
                .expect("seeded device row");
            let url = record.get_str("url");
            record.set("new_field", url);
            app.record_service()
                .save(&mut record, None)
                .await
                .map_err(|error| Error::Hook(format!("{error:?}")))?;
        }

        // `collection.Fields.RemoveByName("url")` + `renamedField.SetName("url")`.
        let mut renamed = collection.clone();
        renamed.remove_field("url");
        let field = renamed
            .field_mut("new_field")
            .expect("the migration added new_field");
        field.name = "url".to_owned();
        app.save_collection_without_cache(&mut renamed, Some(&collection))
            .await?;
        Ok(())
    })
}

/// `down`: restore the old `url` field, copy the value back and drop the
/// replacement field.
fn down(app: Arc<App>) -> AppMigrationFuture {
    Box::pin(async move {
        let mut collection = (*app
            .collection(COLLECTION)
            .expect("devices collection is cached"))
        .clone();
        let original = collection.clone();

        // Restore the retired `url` column under a temporary name (the current
        // `url` is the text replacement the Up step installed).
        let mut restored = ferrobase_schema::Field::url("legacy_url");
        restored.id = "restoredurl0001".to_owned();
        let position = 6.min(collection.fields.len());
        collection.fields.insert(position, restored);
        app.save_collection_without_cache(&mut collection, Some(&original))
            .await?;

        let ids: Vec<String> = app
            .db()
            .with_conn(|conn| {
                let mut statement = conn.prepare("SELECT id FROM `devices` ORDER BY id")?;
                let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
                rows.collect()
            })
            .await?;
        for id in ids {
            let mut record = app
                .record_service()
                .find_by_id(&collection, &id)
                .await
                .map_err(|error| Error::Hook(format!("{error:?}")))?
                .expect("seeded device row");
            let value = record.get_str("url");
            record.set("legacy_url", value);
            app.record_service()
                .save(&mut record, None)
                .await
                .map_err(|error| Error::Hook(format!("{error:?}")))?;
        }

        // Rename the restored column back to `url` and drop the text column.
        let mut final_collection = collection.clone();
        final_collection.remove_field("url");
        let field = final_collection
            .field_mut("legacy_url")
            .expect("the restored url field");
        field.name = "url".to_owned();
        app.save_collection_without_cache(&mut final_collection, Some(&collection))
            .await?;
        Ok(())
    })
}

/// Reads the `field_names` of the cached `devices` collection.
fn field_names(app: &App) -> Vec<String> {
    app.collection(COLLECTION)
        .expect("devices collection")
        .field_names()
        .into_iter()
        .map(str::to_owned)
        .collect()
}

#[tokio::test]
async fn life_003_app_aware_migration_rewrites_devices_schema_and_rows() {
    let app = crate::boot().await;
    let mut devices = ferrobase_schema::Collection::new_base(COLLECTION);
    devices.add_field(ferrobase_schema::Field::url("url"));
    devices.add_field(ferrobase_schema::Field::text("label"));
    devices.create_rule = Some(String::new());
    devices.update_rule = Some(String::new());
    devices.list_rule = Some(String::new());
    devices.view_rule = Some(String::new());
    app.app()
        .save_collection(&mut devices, None)
        .await
        .expect("create the devices collection");
    for (id, url, label) in [
        ("dev000000000001", "https://one.example", "one"),
        ("dev000000000002", "https://two.example", "two"),
    ] {
        post_json(
            &app,
            "/api/collections/devices/records",
            json!({"id": id, "url": url, "label": label}),
        )
        .await
        .status
        .is_success()
        .then_some(())
        .expect("seed a device row");
    }

    let mut registry = AppMigrations::new();
    registry.register(AppMigration {
        file: "1737069556_url_to_string_devices.go",
        up,
        down,
    });

    // Before: the old `url` field, no `new_field`.
    assert!(field_names(app.app()).contains(&"url".to_owned()));
    assert!(!field_names(app.app()).contains(&"new_field".to_owned()));

    assert_eq!(
        registry.up(&app.app_arc()).await.expect("apply migration"),
        ["1737069556_url_to_string_devices.go"]
    );
    // The transaction-bound body wrote through the cache-safe collection API;
    // publish the committed schema to the in-memory cache.
    app.app().reload_collections().await.expect("reload schema");

    // After: `url` is a text field, the replacement column is gone, and the
    // values were carried over row by row.
    let collection = app.app().collection(COLLECTION).expect("devices");
    assert_eq!(
        collection.field("url").map(|field| field.field_type),
        Some(ferrobase_schema::FieldType::Text),
        "the url field type changed from url to text"
    );
    assert!(
        collection.field("new_field").is_none(),
        "the temporary field was renamed away"
    );
    let reply = crate::get(&app, "/api/collections/devices/records?sort=id").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    let items = reply.json()["items"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["url"], "https://one.example");
    assert_eq!(items[1]["url"], "https://two.example");
    assert!(items[0].get("new_field").is_none());

    // The migration is recorded once and is a no-op on the second run.
    assert!(
        registry
            .pending(&app.app_arc())
            .await
            .expect("pending")
            .is_empty()
    );
    assert!(
        registry
            .up(&app.app_arc())
            .await
            .expect("re-apply")
            .is_empty(),
        "an applied migration is skipped, like `_migrations` in Go"
    );

    // `down` restores the url field and the rows.
    assert_eq!(
        registry.down(&app.app_arc(), 1).await.expect("revert"),
        ["1737069556_url_to_string_devices.go"]
    );
    app.app().reload_collections().await.expect("reload schema");
    let collection = app.app().collection(COLLECTION).expect("devices");
    assert_eq!(
        collection.field("url").map(|field| field.field_type),
        Some(ferrobase_schema::FieldType::Url)
    );
    assert!(collection.field("new_field").is_none());
    let reply = crate::get(&app, "/api/collections/devices/records?sort=id").await;
    assert_eq!(reply.json()["items"][0]["url"], "https://one.example");
}
