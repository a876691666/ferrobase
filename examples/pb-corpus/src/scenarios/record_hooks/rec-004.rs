// id: rec-004
// source: spinspire/pocketbase-sveltekit-starter
//   https://github.com/spinspire/pocketbase-sveltekit-starter/blob/66f6dee6a22f5a604e5376848ea0f5408be1a344/pb/auditlog/auditlog.go#L64-L98
//   (MIT, 66f6dee6a22f5a604e5376848ea0f5408be1a344)
// go:
//     func doAudit(app *pocketbase.PocketBase, event string, request *core.RecordRequestEvent) error {
//         record := request.Record
//         auth := request.Auth
//         collection := record.Collection().Name
//         if collection != "auditlog" && slices.Contains(collections, collection) {
//             auditlog := core.NewRecord(target)
//             auditlog.Set("collection", collection)
//             auditlog.Set("record", record.Id)
//             auditlog.Set("event", event)
//             auditlog.Set("user", user)
//             auditlog.Set("admin", admin)
//             // detect changes
//             original := record.Original().PublicExport()
//             recordExport := record.PublicExport()
//             for k, v := range original {
//                 if !diff(v, recordExport[k]) { // unmodified, then remove
//                     delete(original, k)
//                 }
//             }
//             auditlog.Set("data", recordExport)
//             auditlog.Set("original", original)
//             return app.Save(auditlog)
//         }
//         return nil
//     }
//
// rust: `request.Record`/`request.Auth` → the request event's target record id
// and `event.actor`; `record.PublicExport()` → `Record::json()`; the original
// snapshot is read through `RecordService::find_by_id` in the request hook
// (PocketBase's event carries the eager-loaded record, Ferrobase's update
// request event carries only the target id — see the group docs). The changed
// fields are the stored values that differ from the written row; the autodate
// `created`/`updated` columns are excluded because they change on every write
// and would otherwise always appear as a "change". The scenario drives an
// update and asserts the stored audit row: full `data`, and `original` limited
// to the field that actually changed.

use ferrobase_api::hook_registry::{AppInstallExt, Selector};
use ferrobase_core::Error;
use ferrobase_core::events::RecordRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;
use serde_json::Map;

/// `diff`: the stored value for every field the write changed.
fn changed_fields(stored: &Value, written: &Value) -> Map<String, Value> {
    let mut changed = Map::new();
    let Some(stored) = stored.as_object() else {
        return changed;
    };
    let written = written.as_object().cloned().unwrap_or_default();
    for (field, value) in stored {
        if matches!(
            field.as_str(),
            "created" | "updated" | "collectionId" | "collectionName"
        ) {
            continue;
        }
        if written.get(field) != Some(value) {
            changed.insert(field.clone(), value.clone());
        }
    }
    changed
}

/// Writes the audit row from the request hook, before and after the default.
///
/// Stateless, so `default` installs it by selector without a caller-built
/// instance.
#[derive(Default)]
struct AuditUpdateHook;

#[ferrobase_hook_derive::hook(
    module = "posts",
    RecordUpdateRequest,
    tags = ["posts"],
    default
)]
impl Hook<RecordRequestEvent> for AuditUpdateHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordRequestEvent>) -> Result<(), Error> {
        // Request events are router-fired, so the handle is present; obtaining
        // it first keeps the event borrow short enough to call `ctx.next()`.
        let app = ctx.app()?;
        let (id, collection, actor) = {
            let event = ctx.event_mut();
            (
                event
                    .record
                    .as_ref()
                    .map(|record| record.id().to_owned())
                    .unwrap_or_default(),
                event.collection.clone(),
                event.actor.clone(),
            )
        };
        // `record.Original().PublicExport()`: the row before the write.
        let stored = app
            .record_service()
            .find_by_id(&collection, &id)
            .await
            .ok()
            .flatten()
            .map(|record| record.json());
        let result = ctx.next().await;
        let written = app
            .record_service()
            .find_by_id(&collection, &id)
            .await
            .ok()
            .flatten()
            .map(|record| record.json());
        if let (Some(stored), Some(written)) = (stored, written) {
            let original = changed_fields(&stored, &written);
            if !original.is_empty() {
                let user = actor
                    .as_ref()
                    .map(|actor| actor.id.clone())
                    .unwrap_or_default();
                let admin = if actor.as_ref().is_some_and(|actor| actor.is_superuser) {
                    "1"
                } else {
                    "0"
                };
                let data = written.to_string();
                let original = Value::Object(original).to_string();
                let collection_name = collection.name.clone();
                app.db()
                    .with_write(|conn| {
                        conn.execute(
                            "INSERT INTO `auditlog`
                                (`event`, `collection`, `record`, `user`, `admin`, `data`, `original`)
                             VALUES ('update', ?1, ?2, ?3, ?4, ?5, ?6)",
                            [
                                collection_name.as_str(),
                                id.as_str(),
                                user.as_str(),
                                admin,
                                data.as_str(),
                                original.as_str(),
                            ],
                        )
                        .map(|_| ())
                    })
                    .await
                    .expect("write the audit row");
            }
        }
        result
    }
}

#[tokio::test]
async fn rec_004_write_an_audit_record_from_the_request_hook() {
    let app = boot_with_app(move |app| {
        app.install_hooks(
            &[&AUDIT_UPDATE_HOOK_RECORD_UPDATE_REQUEST_DECL],
            &Selector::module("posts"),
        );
    })
    .await;
    create_base(
        &app,
        "posts",
        vec![Field::text("title"), Field::text("body")],
    )
    .await;
    create_base(
        &app,
        "auditlog",
        vec![
            Field::text("event"),
            Field::text("collection"),
            Field::text("record"),
            Field::text("user"),
            Field::bool("admin"),
            Field::json("data"),
            Field::json("original"),
        ],
    )
    .await;

    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({"title": "first", "body": "alpha"}),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    let id = reply.json()["id"].as_str().expect("created id").to_owned();

    create_auth_collection(&app, "accounts", vec![Field::text("name")]).await;
    let editor = "usr_rec004";
    seed_auth_user(&app, "accounts", editor, "editor@corpus.local").await;
    let token = login(&app, "accounts", "editor@corpus.local").await;

    let reply = patch_json(
        &app,
        &format!("/api/collections/posts/records/{id}"),
        json!({"title": "second"}),
        Some(&token),
    )
    .await;
    assert_eq!(reply.status, 200, "update response: {}", reply.text());
    assert_eq!(reply.json()["title"], "second");

    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `auditlog`").await,
        1,
        "the request hook wrote exactly one audit row"
    );
    assert_eq!(
        db_first_string(&app, "SELECT `event` FROM `auditlog`")
            .await
            .as_deref(),
        Some("update")
    );
    assert_eq!(
        db_first_string(&app, "SELECT `collection` FROM `auditlog`")
            .await
            .as_deref(),
        Some("posts")
    );
    assert_eq!(
        db_first_string(&app, "SELECT `record` FROM `auditlog`")
            .await
            .as_deref(),
        Some(id.as_str())
    );
    assert_eq!(
        db_first_string(&app, "SELECT `user` FROM `auditlog`")
            .await
            .as_deref(),
        Some(editor),
        "`request.Auth` becomes the audit row's user"
    );
    assert_eq!(
        db_first_i64(&app, "SELECT `admin` FROM `auditlog`").await,
        0,
        "a record actor is not an admin"
    );

    let data: Value = serde_json::from_str(
        &db_first_string(&app, "SELECT `data` FROM `auditlog`")
            .await
            .expect("audit data column"),
    )
    .expect("audit data is JSON");
    assert_eq!(data["title"], "second");
    assert_eq!(
        data["body"], "alpha",
        "`data` is the full record export, unchanged fields included"
    );

    let original: Value = serde_json::from_str(
        &db_first_string(&app, "SELECT `original` FROM `auditlog`")
            .await
            .expect("audit original column"),
    )
    .expect("audit original is JSON");
    assert_eq!(
        original,
        json!({"title": "first"}),
        "`original` keeps only the field the write changed"
    );
}
