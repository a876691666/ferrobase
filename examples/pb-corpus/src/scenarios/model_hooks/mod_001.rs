// id: mod-001
// source: seriousm4x/UpSnap https://github.com/seriousm4x/UpSnap/blob/14b9e031d5a97728820fd978dac2fd78fc457005/backend/pb/pb.go#L186-L192
// license: MIT, commit 14b9e031d5a97728820fd978dac2fd78fc457005
//
// go (quoted verbatim, MIT, 7 lines):
//
//	app.OnModelAfterDeleteSuccess("_superusers").BindFunc(func(e *core.ModelEvent) error {
//		if err := setSetupCompleted(e.App); err != nil {
//			logging.Logger(e.App).Error("Failed to update setup state", "error", err)
//			return err
//		}
//		return e.Next()
//	})
//
// Behaviour: when the last superuser is removed, the setup wizard becomes
// reachable again, so UpSnap marks the stored setup state as incomplete from
// the model after-delete-success slot of the built-in `_superusers`
// collection. The handler reaches the app through `e.App` and writes settings
// itself.
//
// Ferrobase mapping: the same slot is `on_model_after_delete_success`, tagged
// with the `_superusers` table name (`ModelValue::Record` for a superuser row);
// `e.App` is `event.app()`, and the write uses `App::db()`. Binding with the
// table tag also proves the special-case filter: deleting a normal record must
// not run the handler.

use ferrobase_api::auth::{AuthContext, AuthRecord};
use ferrobase_api::record_service::RecordAppExt;
use ferrobase_core::Error;
use ferrobase_core::ModelEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot_with_app, create_base, get};

use super::{Log, delete, push, seed, snapshot};

/// Marks the setup state incomplete when the last superuser row goes away.
///
/// Stateful: the scenario log is caller-provided state, so it cannot come from
/// `Default`.
struct SetupIncompleteHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(module = "mod_001", ModelAfterDeleteSuccess, tags = ["_superusers"])]
impl Hook<ModelEvent> for SetupIncompleteHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        // UpSnap's `e.Model.(*core.Record)` check: a collection model
        // (e.g. saving a collection) is not a superuser row.
        let Some(record) = ctx.event().model.as_record() else {
            return Ok(());
        };
        let id = record.id().to_owned();
        let Ok(app) = ctx.app() else {
            return Ok(());
        };
        // `setSetupCompleted(e.App)` writes through the app's own database
        // handle, not through the HTTP request.
        app.db()
            .with_write(|conn| conn.execute("UPDATE setup_state SET completed = 1", []))
            .await
            .expect("the hook writes the setup state through App::db()");
        push(&self.log, id);
        Ok(())
    }
}

#[tokio::test]
async fn mod_001_mark_setup_incomplete_after_superuser_delete() {
    let seen: Log = Log::default();
    let hook_log = seen.clone();
    let app = boot_with_app(move |app| {
        setup_incomplete_hook_with_instance_model_after_delete_success(
            app.hooks_mut(),
            SetupIncompleteHook { log: hook_log },
        );
    })
    .await;

    create_base(&app, "setup_state", vec![Field::bool("completed")]).await;
    let state_id = seed(&app, "setup_state", json!({"completed": false})).await;
    create_base(&app, "posts", vec![Field::text("title")]).await;

    // The tag is the table name, so an ordinary record delete must not fire
    // the `_superusers` handler.
    let post_id = seed(&app, "posts", json!({"title": "ordinary"})).await;
    let reply = delete(&app, &format!("/api/collections/posts/records/{post_id}")).await;
    assert_eq!(
        reply.status,
        http::StatusCode::NO_CONTENT,
        "ordinary delete: {}",
        reply.text()
    );
    assert!(
        snapshot(&seen).is_empty(),
        "a non-superuser delete must not run the `_superusers` hook: {:?}",
        snapshot(&seen)
    );

    // Seed a superuser the way the CLI does, then delete it through the shared
    // record pipeline so the model slot fires.
    app.app()
        .db()
        .with_write(|conn| {
            conn.execute(
                "INSERT INTO `_superusers`
                    (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                 VALUES ('su_mod_001', '', 'su_mod_001_token', 'su_mod_001@example.com', 0, 1,
                         '2026-01-01 00:00:00.000Z', '2026-01-01 00:00:00.000Z')",
                [],
            )
        })
        .await
        .expect("seed a superuser");

    let superusers = app
        .app()
        .collection("_superusers")
        .expect("the built-in superusers collection");
    let superuser = app
        .app()
        .record_service()
        .find_by_id(&superusers, "su_mod_001")
        .await
        .expect("load the seeded superuser")
        .expect("the seeded superuser exists");
    app.app()
        .record_service()
        .delete(
            &superuser,
            // `_superusers` has a `nil` delete rule (superusers only). The
            // service path evaluates that rule, so the delete needs the
            // superuser actor the Go code gets from `e.App` implicitly.
            Some(&AuthContext {
                record: AuthRecord {
                    id: "su_mod_001".to_owned(),
                    collection_id: superusers.id.clone(),
                    collection_name: "_superusers".to_owned(),
                },
                token: String::new(),
            }),
        )
        .await
        .expect("delete the superuser");

    assert_eq!(
        snapshot(&seen),
        ["su_mod_001"],
        "the model after-delete-success hook must observe exactly the superuser delete"
    );

    let reply = get(
        &app,
        &format!("/api/collections/setup_state/records/{state_id}"),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "setup state view: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["completed"],
        json!(true),
        "the superuser delete must persist the setup state through App::db()"
    );
}
