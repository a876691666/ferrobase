// id: rec-005
// source: pedrozadotdev/pocketblocks
//   https://github.com/pedrozadotdev/pocketblocks/blob/690785eba0f0386dbb419a8b6bbc84f2e13ad694/server/core/hooks.go#L143-L157
//   (AGPL-3.0-only, 690785eba0f0386dbb419a8b6bbc84f2e13ad694)
// go: behaviour summary (AGPL source: no code quoted). The extension registers
//     the request-scoped `OnRecordAfterCreateRequest("users")` hook. When the
//     instance has no SMTP configured (`app.Settings().Smtp.Enabled == false`)
//     it loads the user row it was just handed by id, sets `verified = true`
//     and saves it through the DAO, so accounts created while mail is disabled
//     do not stay pending behind a verification mail that can never be sent.
//     Source: https://github.com/pedrozadotdev/pocketblocks/blob/690785eba0f0386dbb419a8b6bbc84f2e13ad694/server/core/hooks.go#L143-L157
//
// mapping: v0.22- `OnRecordAfterCreateRequest` forward-maps to v0.42's
//     `OnRecordCreateSuccess`, which Ferrobase exposes as
//     `hooks.on_record_create_success` (the fire point moved from the request
//     layer to the committed record; the observable "created, then verified" is
//     the same). The follow-up save goes through `RecordService::save`: it is an
//     update, so it does not re-enter the create-success slot and needs no
//     recursion guard. The scenario pins the exact timing: the create response
//     is built from the pre-hook row, and the stored row is verified.

use ferrobase_core::Error;
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// Marks a freshly created user verified when SMTP is disabled.
///
/// Stateful (it owns the auto-verify log), so it is bound through the generated
/// `*_with_instance` function instead of a `default` install.
struct AutoVerifyHook {
    /// The ids of the users this hook verified.
    log: Log<String>,
}

#[ferrobase_hook_derive::hook(
    module = "users",
    RecordCreateSuccess,
    tags = ["users"]
)]
impl Hook<RecordEvent> for AutoVerifyHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        let app = ctx.app()?;
        let (id, collection) = {
            let event = ctx.event();
            (
                event.record.id().to_owned(),
                event.record.collection_arc().clone(),
            )
        };
        // `e.App.Settings().Smtp.Enabled`
        if app.settings().smtp.enabled {
            return Ok(());
        }
        let Some(mut record) = app
            .record_service()
            .find_by_id(&collection, &id)
            .await
            .ok()
            .flatten()
        else {
            return Ok(());
        };
        record.set("verified", true);
        // `e.App.Dao().SaveRecord(record)` is PocketBase's trusted
        // server-side save: it has no HTTP form, so `verified` is not
        // held to the self-service "values don't match" check.
        // Ferrobase's `RecordService::save` evaluates the same rules
        // and auth form as the HTTP endpoint (see its docs), so the
        // equivalent save runs with superuser/app authority.
        app.record_service()
            .save(
                &mut record,
                Some(&ferrobase_api::auth::AuthContext {
                    record: ferrobase_api::auth::AuthRecord {
                        id: "system".to_owned(),
                        collection_id: "_superusers".to_owned(),
                        collection_name: "_superusers".to_owned(),
                    },
                    token: String::new(),
                }),
            )
            .await
            .map_err(|error| Error::Hook(format!("auto-verify the created user: {error:?}")))?;
        self.log.lock().expect("auto-verify log").push(id);
        Ok(())
    }
}

#[tokio::test]
async fn rec_005_auto_verify_users_when_smtp_is_disabled() {
    let auto_verified: Log<String> = Arc::default();
    let log = Arc::clone(&auto_verified);
    let app = boot_with_app(move |app| {
        skip_outgoing_mail(app.hooks_mut());
        auto_verify_hook_with_instance_record_create_success(
            app.hooks_mut(),
            AutoVerifyHook { log },
        );
    })
    .await;
    open_users_collection(&app, vec![]).await;

    let reply = post_json(
        &app,
        "/api/collections/users/records",
        json!({
            "email": "alice@corpus.local",
            "password": "corpus-pass-1",
            "passwordConfirm": "corpus-pass-1",
            "name": "Alice",
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    let created = reply.json();
    let id = created["id"].as_str().expect("created user id").to_owned();
    // The create response is serialized from the row the pipeline produced
    // before the after-success hook ran, so it still reports the submitted
    // (unverified) state; the hook's save is what the next read sees.
    assert!(
        !created
            .get("verified")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        "the create response predates the after-success verification"
    );
    assert_eq!(
        db_i64(&app, "SELECT verified FROM users WHERE id = ?1", &id).await,
        1,
        "the after-create hook must persist verified = true"
    );
    assert_eq!(
        take(&auto_verified),
        vec![id.clone()],
        "the hook must run once for the created user"
    );

    let token = superuser_token(&app).await;
    let reply = get_as(
        &app,
        &format!("/api/collections/users/records/{id}"),
        Some(&token),
    )
    .await;
    assert_eq!(reply.status, 200, "view response: {}", reply.text());
    assert_eq!(reply.json()["verified"], json!(true));

    // A later update must not re-enter the create path.
    let reply = patch_json(
        &app,
        &format!("/api/collections/users/records/{id}"),
        json!({"name": "Alice Smith"}),
        Some(&token),
    )
    .await;
    assert_eq!(reply.status, 200, "update response: {}", reply.text());
    assert_eq!(reply.json()["name"], "Alice Smith");
    assert_eq!(
        take(&auto_verified),
        vec![id],
        "only the create success slot auto-verifies"
    );
}
