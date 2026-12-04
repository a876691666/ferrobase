// id: rec-012
// source: pockethost/pockethost
//   https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/cmd/pockethost/mothership_user_hooks.go#L49-L63
//   (MIT, f23384696449805a966f1d8c9761d131934c296a)
// go:
//     app.OnRecordUpdate("users").BindFunc(func(e *core.RecordEvent) error {
//         if err := e.Next(); err != nil {
//             return err
//         }
//         if e.Record.GetBool("verified") && !e.Record.Original().GetBool("verified") {
//             if err := notify(e.App, "email", "welcome", e.Record.Id); err != nil {
//                 audit(e.App, "ERROR", err.Error(), map[string]any{"user": e.Record.Id})
//             } else {
//                 e.Record.Set("welcome", types.NowDateTime())
//             }
//         }
//         return nil
//     })
//
// rust: Pint's "after the save" body is mapped to the slot that runs after the
// save in Ferrobase, `hooks.on_record_update_success`; the before slot is not a
// chain there (its `event.next()` is a documented no-op, the write happens
// after the handler returns), so "call next, then compare" becomes
// "success hook + captured before-row". The transition itself is the contract:
// the notification fires exactly when `verified` flips false -> true and never
// on an unrelated update. `e.Record.Set("welcome", ..)` is in-memory only in Go
// ("nothing reads it"); the scenario asserts it does not leak into a response
// or a stored column. The old `verified` comes from
// `bind_before_snapshot` (legacy shape; new scenarios can read
// `event.original_str(...)` directly — see the group docs: the after-success record
// carries the written row as `original()`).

use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Sends a welcome notification on the `verified` false -> true transition.
///
/// Stateful (it owns the notification log and the before-snapshot map), so it
/// is bound through the generated `*_with_instance` function instead of a
/// `default` install.
struct WelcomeNotificationHook {
    /// `(channel, template, user id)` for every notification sent.
    log: Log<(String, String, String)>,
    /// Stored rows captured by `on_record_update` before the write.
    snapshots: Snapshots,
}

#[ferrobase_hook_derive::hook(
    module = "users",
    RecordUpdateSuccess,
    tags = ["users"]
)]
impl Hook<RecordEvent> for WelcomeNotificationHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let event = ctx.event_mut();
        let id = event.record.id().to_owned();
        let verified = event.record.get_bool("verified");
        let before = snapshot_of(&self.snapshots, &id);
        let was_verified = before
            .get("verified")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if verified && !was_verified {
            self.log.lock().expect("notification log").push((
                "email".to_owned(),
                "welcome".to_owned(),
                id.clone(),
            ));
            // Go's in-memory-only `welcome` stamp: the success event
            // is post-commit, so nothing persists this value.
            event
                .record
                .set("welcome", json!("2024-01-01 00:00:00.000Z"));
        }
        Ok(())
    }
}

#[tokio::test]
async fn rec_012_send_a_welcome_notification_when_a_user_becomes_verified() {
    let notifications: Log<(String, String, String)> = Arc::default();
    let asserted = Arc::clone(&notifications);
    let snapshots: Snapshots = Arc::default();
    let app = boot_with_app(move |app| {
        bind_before_snapshot(app.hooks_mut(), "users", Arc::clone(&snapshots));
        welcome_notification_hook_with_instance_record_update_success(
            app.hooks_mut(),
            WelcomeNotificationHook {
                log: Arc::clone(&notifications),
                snapshots: Arc::clone(&snapshots),
            },
        );
    })
    .await;
    open_users_collection(&app, vec![]).await;
    // 15 characters: the built-in `users` id field has a fixed 15-char pattern.
    let id = "usrrec012corpus";
    seed_auth_user(&app, "users", id, "welcome@corpus.local").await;
    let token = superuser_token(&app).await;
    let path = format!("/api/collections/users/records/{id}");

    // verified -> false: no notification.
    let reply = patch_json(&app, &path, json!({"verified": false}), Some(&token)).await;
    assert_eq!(reply.status, 200, "unverify: {}", reply.text());
    assert_eq!(reply.json()["verified"], json!(false));
    assert!(
        take(&asserted).is_empty(),
        "un-verifying must not send a welcome mail"
    );

    // false -> true: exactly one notification, carrying the user id.
    let reply = patch_json(&app, &path, json!({"verified": true}), Some(&token)).await;
    assert_eq!(reply.status, 200, "verify: {}", reply.text());
    assert_eq!(reply.json()["verified"], json!(true));
    assert!(
        !reply
            .json()
            .as_object()
            .is_some_and(|body| body.contains_key("welcome")),
        "the in-memory welcome stamp must not reach the response: {}",
        reply.text()
    );
    assert_eq!(
        take(&asserted),
        vec![("email".to_owned(), "welcome".to_owned(), id.to_owned())],
        "the welcome notification fires only on the false -> true transition"
    );
    assert_eq!(
        db_i64(&app, "SELECT verified FROM users WHERE id = ?1", id).await,
        1
    );
    assert_eq!(
        app_db_string(app.app(), "SELECT welcome FROM users WHERE id = ?1", id).await,
        None,
        "there is no persisted welcome column"
    );

    // An unrelated update while verified does not notify again.
    let reply = patch_json(&app, &path, json!({"name": "Alice"}), Some(&token)).await;
    assert_eq!(reply.status, 200, "rename: {}", reply.text());
    assert_eq!(reply.json()["name"], "Alice");
    assert_eq!(
        take(&asserted).len(),
        1,
        "only the transition launches the notification"
    );

    let reply = get_as(&app, &path, Some(&token)).await;
    assert_eq!(reply.status, 200, "view: {}", reply.text());
    assert_eq!(reply.json()["verified"], json!(true));
    assert!(
        !reply
            .json()
            .as_object()
            .is_some_and(|body| body.contains_key("welcome")),
        "a stored read must not contain the in-memory welcome stamp"
    );
}
