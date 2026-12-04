// id: rec-010
// source: pockethost/pockethost
//   https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/cmd/pockethost/mothership_instance_rules.go#L41-L47
//   (MIT, f23384696449805a966f1d8c9761d131934c296a)
// go:
//     // Moving an instance does not move its data: it stays on the old edge's disk.
//     app.OnRecordUpdateRequest("instances").BindFunc(func(e *core.RecordRequestEvent) error {
//         if !e.HasSuperuserAuth() && e.Record.GetString("edge") != e.Record.Original().GetString("edge") {
//             return apis.NewForbiddenError("Only a superuser can move an instance to another edge.", nil)
//         }
//         return e.Next()
//     })
//
// rust: `e.HasSuperuserAuth()` → `event.actor.is_some_and(|a| a.is_superuser)`
// (`Error::api(403, ..)` is Go's `e.ForbiddenError`). PocketBase's
// update-request event carries the eager-loaded record, so `e.Record` and
// `e.Record.Original()` are the stored row; Ferrobase's update-request event
// carries only the target id, so the equivalent compares the submitted `edge`
// (read from the request body, `event.request().json::<Value>()`) against the
// stored row read with `RecordService::find_by_id`. The observable contract —
// 403 only for a non-superuser edge move, other updates unaffected, superuser
// allowed — is what the scenario asserts.

use ferrobase_api::hook_registry::AppInstallExt;
use ferrobase_core::Error;
use ferrobase_core::events::RecordRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::*;

/// `OnRecordUpdateRequest("instances")`: only a superuser may move an edge.
///
/// Stateless, so `default` installs it by selector without a caller-built
/// instance.
#[derive(Default)]
struct EdgeMoveHook;

#[ferrobase_hook_derive::hook(
    module = "instances",
    RecordUpdateRequest,
    tags = ["instances"],
    default
)]
impl Hook<RecordRequestEvent> for EdgeMoveHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordRequestEvent>) -> Result<(), Error> {
        let requested_edge = ctx
            .event()
            .request()
            .and_then(|request| request.json::<Value>().ok())
            .and_then(|body| body.get("edge").and_then(Value::as_str).map(str::to_owned));
        let Some(requested_edge) = requested_edge else {
            return ctx.next().await;
        };
        let app = ctx.app()?;
        let (id, collection, is_superuser) = {
            let event = ctx.event();
            (
                event
                    .record
                    .as_ref()
                    .map(|record| record.id().to_owned())
                    .unwrap_or_default(),
                event.collection.clone(),
                event.actor.as_ref().is_some_and(|actor| actor.is_superuser),
            )
        };
        let stored_edge = app
            .record_service()
            .find_by_id(&collection, &id)
            .await
            .ok()
            .flatten()
            .map(|record| record.get_str("edge"))
            .unwrap_or_default();
        if stored_edge != requested_edge && !is_superuser {
            return Err(Error::api(
                403,
                "Only a superuser can move an instance to another edge.",
                json!({}),
            ));
        }
        ctx.next().await
    }
}

#[tokio::test]
async fn rec_010_only_superusers_may_move_an_instance_to_another_edge() {
    let app = boot_with_app(move |app| {
        app.install_hooks(
            &[&EDGE_MOVE_HOOK_RECORD_UPDATE_REQUEST_DECL],
            &ferrobase_api::hook_registry::Selector::module("instances"),
        );
    })
    .await;
    create_base(
        &app,
        "instances",
        vec![Field::text("name"), Field::text("edge")],
    )
    .await;
    create_auth_collection(&app, "accounts", vec![Field::text("name")]).await;
    seed_auth_user(&app, "accounts", "usr_alice", "alice@corpus.local").await;
    let alice = login(&app, "accounts", "alice@corpus.local").await;

    let reply = post_json(
        &app,
        "/api/collections/instances/records",
        json!({"name": "blue", "edge": "edge-a"}),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    let id = reply.json()["id"].as_str().expect("created id").to_owned();
    let path = format!("/api/collections/instances/records/{id}");

    let reply = patch_json(&app, &path, json!({"edge": "edge-b"}), Some(&alice)).await;
    assert_eq!(reply.status, 403, "record user move: {}", reply.text());
    assert_eq!(
        reply.json()["message"],
        json!("Only a superuser can move an instance to another edge.")
    );
    assert_eq!(
        db_string(&app, "SELECT edge FROM instances WHERE id = ?1", &id)
            .await
            .as_deref(),
        Some("edge-a"),
        "the forbidden move must not write"
    );

    // Anonymous callers are not superusers either.
    let reply = patch_json(&app, &path, json!({"edge": "edge-b"}), None).await;
    assert_eq!(reply.status, 403, "anonymous move: {}", reply.text());

    // A non-edge update by the same record user is unaffected.
    let reply = patch_json(&app, &path, json!({"name": "green"}), Some(&alice)).await;
    assert_eq!(reply.status, 200, "name update: {}", reply.text());
    assert_eq!(reply.json()["name"], "green");

    // A superuser may move the instance.
    let superuser = superuser_token(&app).await;
    let reply = patch_json(&app, &path, json!({"edge": "edge-b"}), Some(&superuser)).await;
    assert_eq!(reply.status, 200, "superuser move: {}", reply.text());
    assert_eq!(reply.json()["edge"], "edge-b");
    assert_eq!(
        db_string(&app, "SELECT edge FROM instances WHERE id = ?1", &id)
            .await
            .as_deref(),
        Some("edge-b")
    );
}
