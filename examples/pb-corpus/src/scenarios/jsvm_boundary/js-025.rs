// id: js-025
// source: pockethost/pockethost
//         https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/mothershipapp/app/pb_hooks/mothership.pb.js#L2-L15
//         (MIT, f23384696449805a966f1d8c9761d131934c296a)
// go:
//   routerAdd("GET", "/api/bulkmail/settings", (e) => require(`${__hooks}/mothership`).HandleBulkMailGetSettings(e), $apis.requireSuperuserAuth());
//   routerAdd("PATCH", "/api/bulkmail/settings", (e) => require(`${__hooks}/mothership`).HandleBulkMailSaveSettings(e), $apis.requireSuperuserAuth());
//   routerAdd("POST", "/api/bulkmail/audience/count", (e) => require(`${__hooks}/mothership`).HandleBulkMailCount(e), $apis.requireSuperuserAuth());
//   routerAdd("POST", "/api/bulkmail/campaigns/{id}/{action}", (e) => require(`${__hooks}/mothership`).HandleBulkMailCampaignAction(e), $apis.requireSuperuserAuth());
//   cronAdd("bulkmail-sender", "* * * * *", () => {
//       require(`${__hooks}/mothership`).runBulkMailSender();
//   });
//   onRecordUpdateRequest((e) => {
//       return require(`${__hooks}/mothership`).HandleBulkMailCampaignUpdateRequest(e);
//   }, "_bulkmail_campaigns");
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: `routerAdd(..., $apis.requireSuperuserAuth())` → `RouteTable` route +
// `RouteAuth::Superuser`; `cronAdd` → `App::cron().add`; `onRecordUpdateRequest
// (handler, collection)` → `hooks.on_record_update_request` bound with
// `bind_tagged(collection, ..)` and calling `event.next()`;
// `require(`${__hooks}/mothership`)` → the handler functions in this compiled
// module.
//
// Deviation: the JS collection is `_bulkmail_campaigns` (a PocketBase
// system-prefixed table); the scenario uses `bulkmail_campaigns`, same schema,
// because the prefix is a PocketBase naming convention, not a behaviour.

use std::sync::Mutex;

use crate::boot_with_app;
use ferrobase_api::hook_registry::{AppInstallExt, Selector};
use ferrobase_core::Error;
use ferrobase_core::events::RecordRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_testkit::request;
use http::{HeaderMap, Method};

use super::*;

/// Bulkmail settings served by the superuser routes.
const SETTINGS: &str = r#"{"batchSize":100,"provider":"smtp"}"#;

/// Campaign ids the cron sender delivered.
static SENT: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// `GET /api/bulkmail/settings`.
async fn get_settings(_context: RouteContext) -> Result<Response, ApiError> {
    let settings: Value = serde_json::from_str(SETTINGS).expect("the settings fixture parses");
    Ok(Response::json(settings))
}

/// Re-queues an edited campaign before the update is applied.
///
/// Stateless — it only rewrites the event's record — so `default` installs it by
/// selector.
#[derive(Default)]
struct RequeueOnEditHook;

#[ferrobase_hook_derive::hook(
    module = "jsvm-boundary",
    RecordUpdateRequest,
    tags = ["bulkmail_campaigns"],
    default
)]
impl Hook<RecordRequestEvent> for RequeueOnEditHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordRequestEvent>) -> Result<(), Error> {
        if let Some(record) = ctx.event_mut().record.as_mut() {
            record.set("status", "queued");
        }
        ctx.next().await
    }
}

/// `POST /api/bulkmail/campaigns/{id}/{action}`.
async fn campaign_action(context: RouteContext) -> Result<Response, ApiError> {
    let id = context.param("id")?.to_owned();
    let action = context.param("action")?.to_owned();
    let status = match action.as_str() {
        "send" => "queued",
        "pause" => "paused",
        other => return Err(ApiError::bad_request(format!("Unknown action {other}."))),
    };
    let sql = "UPDATE `bulkmail_campaigns` SET `status` = ?1 WHERE `id` = ?2";
    let value = status.to_owned();
    let target = id.clone();
    context
        .app()
        .db()
        .with_write(move |connection| {
            connection.execute(sql, [value.as_str(), target.as_str()])?;
            Ok(())
        })
        .await
        .map_err(|error| ApiError::internal(format!("update campaign: {error}")))?;
    Ok(Response::json(json!({ "id": id, "status": status })))
}

#[tokio::test]
async fn js_025_bulkmail_routes_cron_and_update_request_hook() {
    let app = boot_with_app(|app| {
        // `onRecordUpdateRequest(handler, "_bulkmail_campaigns")`: PocketBase's
        // request hook overlays its record mutations onto the submitted patch,
        // so this is the JS "re-queue on edit" behaviour.
        app.install_hooks(
            &[&REQUEUE_ON_EDIT_HOOK_RECORD_UPDATE_REQUEST_DECL],
            &Selector::module("jsvm-boundary"),
        );
    })
    .await;
    create_base(
        &app,
        "bulkmail_campaigns",
        vec![Field::text("name"), Field::text("status")],
    )
    .await;
    seed_superuser(&app).await;

    // `cronAdd("bulkmail-sender", "* * * * *", runBulkMailSender)`: the sender
    // reads the queued campaigns and marks them sent.
    let sender_app = app.app_arc();
    app.app()
        .cron()
        .add("bulkmail-sender", "* * * * *", move || {
            let sender_app = std::sync::Arc::clone(&sender_app);
            async move {
                let queued = sender_app
                    .db()
                    .with_conn(|connection| {
                        let mut statement = connection.prepare(
                            "SELECT `id` FROM `bulkmail_campaigns` WHERE `status` = 'queued'",
                        )?;
                        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
                        Ok(rows.filter_map(Result::ok).collect::<Vec<_>>())
                    })
                    .await
                    .unwrap_or_default();
                for id in &queued {
                    let sql = "UPDATE `bulkmail_campaigns` SET `status` = 'sent' WHERE `id` = ?1";
                    let target = id.clone();
                    let _ = sender_app
                        .db()
                        .with_write(move |connection| {
                            connection.execute(sql, [target.as_str()])?;
                            Ok(())
                        })
                        .await;
                }
                SENT.lock().expect("sender log").extend(queued);
            }
        })
        .expect("the sender job registers");
    assert_eq!(
        app.app()
            .cron()
            .get("bulkmail-sender")
            .expect("sender registered")
            .expression(),
        "* * * * *"
    );

    // Mount the superuser routes on the real serve lifecycle.
    let server = start_server(app.app_arc(), |builder| {
        builder
            .route_table()
            .get("/api/bulkmail/settings", get_settings)
            .with_auth(RouteAuth::Superuser);
        builder
            .route_table()
            .post("/api/bulkmail/campaigns/{id}/{action}", campaign_action)
            .with_auth(RouteAuth::Superuser);
    })
    .await;
    let base_url = server.base_url();

    // Unauthenticated: the route auth refuses before the handler.
    let reply = request(
        &base_url,
        Method::GET,
        "/api/bulkmail/settings",
        None,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);

    let token = login_over_http(&base_url, "_superusers", SUPERUSER_EMAIL, CORPUS_PASSWORD).await;
    let reply = request(
        &base_url,
        Method::GET,
        "/api/bulkmail/settings",
        None,
        auth_header(&token),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["batchSize"], json!(100));

    // Create a campaign through the record API, then drive the action route.
    let reply = crate::post_json(
        &app,
        "/api/collections/bulkmail_campaigns/records",
        json!({ "name": "launch" }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    let campaign_id = reply.json()["id"].as_str().expect("campaign id").to_owned();

    let reply = request(
        &base_url,
        Method::POST,
        &format!("/api/bulkmail/campaigns/{campaign_id}/send"),
        Some(json!({})),
        auth_header(&token),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["status"], json!("queued"));

    // The update-request hook fires on the real PATCH and overlays its record
    // mutation onto the submitted patch.
    let reply = request(
        &base_url,
        Method::PATCH,
        &format!("/api/collections/bulkmail_campaigns/records/{campaign_id}"),
        Some(json!({ "status": "paused" })),
        auth_header(&token),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.json()["status"],
        json!("queued"),
        "the on_record_update_request hook rewrote the submitted status"
    );

    // One cron tick delivers it.
    app.app()
        .cron()
        .run_now("bulkmail-sender")
        .expect("registered job")
        .run()
        .await;
    assert_eq!(
        SENT.lock().expect("sender log").as_slice(),
        std::slice::from_ref(&campaign_id),
        "the sender delivered the queued campaign once"
    );
    assert_eq!(
        find_first_string(
            app.app(),
            "SELECT `status` FROM `bulkmail_campaigns` WHERE `id` = ?1",
            &campaign_id
        )
        .await
        .as_deref(),
        Some("sent")
    );

    server.shutdown().await;
}
