// id: rec-003
// source: spinspire/pocketbase-sveltekit-starter
//   https://github.com/spinspire/pocketbase-sveltekit-starter/blob/66f6dee6a22f5a604e5376848ea0f5408be1a344/pb/auditlog/auditlog.go#L16-L38
//   (MIT, 66f6dee6a22f5a604e5376848ea0f5408be1a344)
// go:
//     func Register(app *pocketbase.PocketBase) {
//         app.OnServe().BindFunc(func(se *core.ServeEvent) error {
//             app.OnRecordCreateRequest().BindFunc(func(e *core.RecordRequestEvent) error {
//                 if err := e.Next(); err != nil {
//                     return err
//                 }
//                 return doAudit(app, "insert", e)
//             })
//             app.OnRecordUpdateRequest().BindFunc(func(e *core.RecordRequestEvent) error {
//                 if err := e.Next(); err != nil {
//                     return err
//                 }
//                 return doAudit(app, "update", e)
//             })
//             app.OnRecordDeleteRequest().BindFunc(func(e *core.RecordRequestEvent) error {
//                 if err := e.Next(); err != nil {
//                     return err
//                 }
//                 return doAudit(app, "delete", e)
//             })
//             return se.Next()
//         })
//     }
//
// rust: `core.RecordRequestEvent` → `RecordRequestEvent`, `e.Next()` →
// `event.next().await`, and the audit side effect is an INSERT into the
// `auditlog` collection the extension also creates. The update/delete legs use
// the request hooks exactly like the Go code (their target id is known before
// the default runs). Measured difference on the create leg: PocketBase's
// create-request handler runs after `e.Next()` has submitted the form onto the
// same `*core.Record`, so `e.Record.Id` is the new id; Ferrobase's
// create-request event owns a detached record that stays empty after
// `next().await`, so the insert row is written from
// `on_record_create_success` (the stored record, at the same post-commit point
// in the request). One more approximation, shared with every Ferrobase request
// hook: the default reports a failure through an opaque response slot, so the
// handler cannot tell a failed default from a successful one the way Go's
// `e.Next()` error does; the scenario therefore covers the success path, whose
// audit content is identical.

use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::events::RecordRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// `OnRecordAfterCreateSuccess`: audits the committed create.
///
/// Stateful (it owns the audit log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct AuditCreateHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(module = "audit", RecordCreateSuccess)]
impl Hook<RecordEvent> for AuditCreateHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let app = ctx.app()?;
        let (collection_name, record_id, actor) = {
            let event = ctx.event();
            (
                event.record.collection().name.clone(),
                event.record.id().to_owned(),
                event.actor.clone(),
            )
        };
        if collection_name == "auditlog" {
            return Ok(());
        }
        let user = actor.as_ref().map(|a| a.id.clone()).unwrap_or_default();
        let admin = actor.as_ref().is_some_and(|a| a.is_superuser);
        insert_audit(&app, "insert", &collection_name, &record_id, &user, admin).await;
        self.log
            .lock()
            .expect("audit log")
            .push("insert".to_owned());
        Ok(())
    }
}

/// `OnRecordUpdateRequest`: call `e.Next()`, then audit.
///
/// Stateful (it owns the audit log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct AuditUpdateHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(module = "audit", RecordUpdateRequest)]
impl Hook<RecordRequestEvent> for AuditUpdateHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordRequestEvent>) -> Result<(), Error> {
        let result = ctx.next().await;
        let (collection_name, record_id, actor) = {
            let event = ctx.event();
            (
                event.collection.name.clone(),
                event
                    .record
                    .as_ref()
                    .map(|record| record.id().to_owned())
                    .unwrap_or_default(),
                event.actor.clone(),
            )
        };
        if collection_name != "auditlog"
            && let Ok(app) = ctx.app()
        {
            let user = actor.as_ref().map(|a| a.id.clone()).unwrap_or_default();
            let admin = actor.as_ref().is_some_and(|a| a.is_superuser);
            insert_audit(&app, "update", &collection_name, &record_id, &user, admin).await;
            self.log
                .lock()
                .expect("audit log")
                .push("update".to_owned());
        }
        result
    }
}

/// `OnRecordDeleteRequest`: the same shape as the update leg.
///
/// Stateful (it owns the audit log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct AuditDeleteHook {
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(module = "audit", RecordDeleteRequest)]
impl Hook<RecordRequestEvent> for AuditDeleteHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordRequestEvent>) -> Result<(), Error> {
        let result = ctx.next().await;
        let (collection_name, record_id, actor) = {
            let event = ctx.event();
            (
                event.collection.name.clone(),
                event
                    .record
                    .as_ref()
                    .map(|record| record.id().to_owned())
                    .unwrap_or_default(),
                event.actor.clone(),
            )
        };
        if collection_name != "auditlog"
            && let Ok(app) = ctx.app()
        {
            let user = actor.as_ref().map(|a| a.id.clone()).unwrap_or_default();
            let admin = actor.as_ref().is_some_and(|a| a.is_superuser);
            insert_audit(&app, "delete", &collection_name, &record_id, &user, admin).await;
            self.log
                .lock()
                .expect("audit log")
                .push("delete".to_owned());
        }
        result
    }
}

/// `doAudit`'s storage step: one row in the `auditlog` collection.
async fn insert_audit(
    app: &App,
    event: &str,
    collection_name: &str,
    record_id: &str,
    user: &str,
    admin: bool,
) {
    let admin = if admin { "1" } else { "0" };
    app.db()
        .with_write(|conn| {
            conn.execute(
                "INSERT INTO `auditlog` (`event`, `collection`, `record`, `user`, `admin`)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                [event, collection_name, record_id, user, admin],
            )
            .map(|_| ())
        })
        .await
        .expect("write the audit row");
}

#[tokio::test]
async fn rec_003_audit_record_create_update_delete_requests() {
    let audited: Log<String> = Arc::default();
    let asserted = Arc::clone(&audited);
    let app = boot_with_app(move |app| {
        audit_create_hook_with_instance_record_create_success(
            app.hooks_mut(),
            AuditCreateHook {
                log: Arc::clone(&audited),
            },
        );
        audit_update_hook_with_instance_record_update_request(
            app.hooks_mut(),
            AuditUpdateHook {
                log: Arc::clone(&audited),
            },
        );
        audit_delete_hook_with_instance_record_delete_request(
            app.hooks_mut(),
            AuditDeleteHook {
                log: Arc::clone(&audited),
            },
        );
    })
    .await;
    create_base(&app, "posts", vec![Field::text("title")]).await;
    create_base(
        &app,
        "auditlog",
        vec![
            Field::text("event"),
            Field::text("collection"),
            Field::text("record"),
            Field::text("user"),
            Field::bool("admin"),
        ],
    )
    .await;

    let reply = post_json(
        &app,
        "/api/collections/posts/records",
        json!({"title": "audited"}),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    let id = reply.json()["id"].as_str().expect("created id").to_owned();

    let reply = patch_json(
        &app,
        &format!("/api/collections/posts/records/{id}"),
        json!({"title": "audited twice"}),
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "update response: {}", reply.text());

    let reply = delete_as(&app, &format!("/api/collections/posts/records/{id}"), None).await;
    assert_eq!(reply.status, 204, "delete response: {}", reply.text());

    assert_eq!(
        take(&asserted),
        vec![
            "insert".to_owned(),
            "update".to_owned(),
            "delete".to_owned()
        ],
        "the audit runs after each successful default"
    );
    assert_eq!(
        db_string_rows(&app, "SELECT `event` FROM `auditlog` ORDER BY `rowid`").await,
        vec![
            "insert".to_owned(),
            "update".to_owned(),
            "delete".to_owned()
        ],
        "one audit row per write, in request order"
    );
    assert_eq!(
        db_string_rows(&app, "SELECT `collection` FROM `auditlog` ORDER BY `rowid`").await,
        vec!["posts".to_owned(), "posts".to_owned(), "posts".to_owned()],
        "the audit names the written collection"
    );
    assert_eq!(
        db_string_rows(&app, "SELECT `record` FROM `auditlog` ORDER BY `rowid`").await,
        vec![id.clone(), id.clone(), id.clone()],
        "every audit row references the created record"
    );
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM `auditlog`").await,
        3,
        "the auditlog collection itself is never audited"
    );
}
