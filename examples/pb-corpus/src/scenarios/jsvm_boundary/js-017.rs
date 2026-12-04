// id: js-017
// source: secanis/stjorna
//         https://github.com/secanis/stjorna/blob/c26cab0dc681fe82e912d1b3d875128806bde58d/pocketbase/pb_hooks/oidc_groups.pb.js#L222-L234
//         (AGPL-3.0-only, c26cab0dc681fe82e912d1b3d875128806bde58d)
// go: behaviour summary only (AGPL source: no code text). Inside an OAuth2 auth
//     request hook the module looks the provider's group claim up with
//     `$app.findRecordsByFilter("groups", "slug = {:slug}")` and writes the
//     matched group id onto the auth record with `$app.save(record)`.
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: `onRecordAuthWithOAuth2Request` → `hooks.on_record_auth_with_oauth2_
// request`; `$app.findRecordsByFilter` → a bound query on `App::db()`;
// `$app.save(record)` → `RecordService::save` (the same record pipeline the HTTP
// API uses). The scenario runs the real `/auth-with-oauth2` endpoint against a
// loopback provider fixture: the first login creates the account (the hook sees
// `e.Record == nil`), the second resolves the linked record, which is the branch
// the JS hook syncs. No synthetic event is constructed.

use crate::boot_with_app;
use ferrobase_api::hook_registry::{AppInstallExt, Selector};
use ferrobase_api::plugin_api::Record;
use ferrobase_api::record_service::RecordAppExt;
use ferrobase_core::Error;
use ferrobase_core::events::RecordAuthWithOAuth2RequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// The hook body: resolve the group claim and persist the relation.
///
/// Stateless — every input comes off the event — so `default` installs it by
/// selector without a caller-built instance.
#[derive(Default)]
struct GroupSyncHook;

#[ferrobase_hook_derive::hook(
    module = "jsvm-boundary",
    RecordAuthWithOauth2Request,
    tags = ["users"],
    default
)]
impl Hook<RecordAuthWithOAuth2RequestEvent> for GroupSyncHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordAuthWithOAuth2RequestEvent>) -> Result<(), Error> {
        // The provider user JSON is PocketBase's `auth.AuthUser`, whose raw
        // provider response lives under `rawUser` (the event's `OAuth2User`
        // equivalent); the group claim is on that map.
        let slug = ctx
            .event()
            .meta
            .get("rawUser")
            .and_then(|raw| raw.get("groups"))
            .and_then(Value::as_array)
            .and_then(|groups| groups.first())
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let app = ctx.app()?;

        // `$app.findRecordsByFilter("groups", "slug = {:slug}")`
        let group_id = app
            .db()
            .with_conn(move |connection| {
                let mut statement =
                    connection.prepare("SELECT `id` FROM `groups` WHERE `slug` = ?1 LIMIT 1")?;
                let mut rows = statement.query([slug.as_str()])?;
                match rows.next()? {
                    Some(row) => Ok(Some(row.get::<_, String>(0)?)),
                    None => Ok(None),
                }
            })
            .await
            .map_err(|error| Error::Hook(format!("query groups: {error}")))?;

        // The linked-record branch: a new OAuth2 signup arrives without a
        // record (the flow creates it after the hook), so there is nothing for
        // the JS sync to write yet.
        let Some(mut record) = ctx.event().record.clone() else {
            return ctx.next().await;
        };
        let Some(group_id) = group_id else {
            return ctx.next().await;
        };

        // `$app.save(record)`: PocketBase's `app.Save` is server-side and does
        // not evaluate the collection's API rules, so the equivalent service
        // call runs with app (superuser) authority rather than the anonymous
        // request actor.
        record.set("group", group_id);
        let app_actor = ferrobase_api::auth::AuthContext {
            record: ferrobase_api::auth::AuthRecord {
                id: SUPERUSER_ID.to_owned(),
                collection_id: "_superusers".to_owned(),
                collection_name: "_superusers".to_owned(),
            },
            token: String::new(),
        };
        app.record_service()
            .save(&mut record, Some(&app_actor))
            .await
            .map_err(|error| Error::Hook(format!("save the user: {error:?}")))?;
        ctx.event_mut().record = Some(record);
        ctx.next().await
    }
}

/// Loads one record from a collection after the request.
async fn stored_record(app: &TestApp, collection: &str, id: &str) -> Record {
    let collection = app.app().collection(collection).expect("collection cached");
    app.app()
        .record_service()
        .find_by_id(&collection, id)
        .await
        .expect("load the record")
        .expect("the record exists")
}

#[tokio::test]
async fn js_017_oauth2_hook_finds_the_group_and_saves_the_record() {
    let provider = MockOAuth2Provider::start(None).await;
    let app = boot_with_app(|app| {
        app.install_hooks(
            &[&GROUP_SYNC_HOOK_RECORD_AUTH_WITH_OAUTH2_REQUEST_DECL],
            &Selector::module("jsvm-boundary"),
        );
    })
    .await;
    configure_users(&app, |options| {
        options.oauth2.enabled = true;
        options.oauth2.providers = Some(vec![provider.provider_config_with_groups()]);
    })
    .await;
    add_field(&app, "users", Field::text("group")).await;
    create_base(&app, "groups", vec![Field::text("slug")]).await;

    // The group row the filter resolves.
    let reply = crate::post_json(
        &app,
        "/api/collections/groups/records",
        json!({ "slug": "admins" }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    let group_id = reply.json()["id"].as_str().expect("group id").to_owned();

    // First provider login: new account, no record on the event yet.
    let reply = crate::post_json(
        &app,
        "/api/collections/users/auth-with-oauth2",
        json!({ "provider": "facebook", "code": "corpus-code" }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    let user_id = reply.json()["record"]["id"]
        .as_str()
        .expect("oauth2 record id")
        .to_owned();
    assert_eq!(
        reply.json()["record"]["group"],
        json!(""),
        "the new-signup branch has no record to sync"
    );

    // Second login: the linked record is resolved, the hook writes the group.
    let reply = crate::post_json(
        &app,
        "/api/collections/users/auth-with-oauth2",
        json!({ "provider": "facebook", "code": "corpus-code" }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.json()["record"]["group"],
        json!(group_id),
        "the hook's save is what the auth response returns"
    );

    // ...and the save reached SQLite through the shared record pipeline.
    let stored = stored_record(&app, "users", &user_id).await;
    assert_eq!(stored.get_str("group"), group_id);
    assert_eq!(
        find_first_string(
            app.app(),
            "SELECT `group` FROM `users` WHERE `id` = ?1",
            &user_id
        )
        .await
        .as_deref(),
        Some(group_id.as_str())
    );
}
