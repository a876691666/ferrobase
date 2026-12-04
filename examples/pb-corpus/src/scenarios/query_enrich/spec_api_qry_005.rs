// id: qry-005
// source: pocketbase/pocketbase
//         https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/core/app.go#L1000-L1017
//         (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// license: MIT, commit 7f2773ec234b62d0b80ca47c508397cb3d0da3ea
// pb_ref: core/app.go:1000-1017 (`app.OnRecordEnrich("posts").BindFunc(func(e) {
//         e.Record.Hide("role"); if e.RequestInfo.Auth != nil &&
//         e.RequestInfo.Auth.Collection().Name == "users" {
//         e.Record.WithCustomData(true); e.Record.Set("computedScore",
//         e.Record.GetInt("score") * e.RequestInfo.Auth.GetInt("baseScore")) };
//         return e.Next() })`).
//
// design intent (from the PocketBase source): the enrich hook is the response
// redaction/injection point. It always hides `role` (the key disappears from
// the JSON while the row keeps it), and for an authenticated `users` viewer it
// enables custom data and adds a computed score derived from the viewer's
// profile. Anonymous viewers get neither the hidden field nor the computed one;
// the stored row is untouched.
//
// Ferrobase mapping: `Record::hide` now writes PocketBase's per-record
// visibility map (the field is omitted from `json`/`to_api_map`, the stored
// value is kept), and `Record::with_custom_data(true)` enables the custom map
// the same way PocketBase does. The hook reads the viewer from
// `event.actor` (Ferrobase's `RequestInfo.Auth` equivalent) and loads the
// viewer's profile through the record service to multiply by `baseScore`.
//
// deferred: none — per-viewer hiding, the computed custom field, the
// anonymous shape and the untouched stored row are all asserted.

use ferrobase_api::hook_registry::{AppInstallExt, Selector};
use ferrobase_api::record_service::RecordAppExt;
use ferrobase_core::Error;
use ferrobase_core::events::RecordEnrichEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot_with_app, create_base, get};

use super::{create_auth_collection, get_authorized, login_token, seed_auth_user};

/// Hides `role` and injects the viewer-specific `computedScore`.
///
/// Stateless, so `default` installs it by selector without a caller-built
/// instance.
#[derive(Default)]
struct ViewerScoreEnrichHook;

#[ferrobase_hook_derive::hook(
    module = "spec-api-qry-005",
    RecordEnrich,
    tags = ["posts"],
    default
)]
impl Hook<RecordEnrichEvent> for ViewerScoreEnrichHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEnrichEvent>) -> Result<(), Error> {
        // `e.Record.Hide("role")` — the field disappears from this response
        // only.
        ctx.event_mut().record.hide("role");
        let actor = ctx.event().actor.clone();
        let Some(actor) = actor.filter(|actor| actor.collection == "members") else {
            return Ok(());
        };
        let Ok(app) = ctx.app() else {
            return Ok(());
        };
        let Some(members) = app.collection("members") else {
            return Ok(());
        };
        let viewer = app
            .record_service()
            .find_by_id(&members, &actor.id)
            .await
            .ok()
            .flatten();
        let base = viewer
            .as_ref()
            .and_then(|viewer| viewer.get("baseScore").as_i64())
            .unwrap_or(0);
        let event = ctx.event_mut();
        let score = event.record.get("score").as_i64().unwrap_or(0);
        // `e.Record.WithCustomData(true)` + `e.Record.Set(...)`.
        event.record.with_custom_data(true);
        event
            .record
            .set_custom("computedScore", json!(score * base));
        // No chain cursor on the enrich slot.
        Ok(())
    }
}

#[tokio::test]
async fn qry_005_enrich_hides_a_field_and_adds_custom_data_per_viewer() {
    let app = boot_with_app(|app| {
        app.install_hooks(
            &[&VIEWER_SCORE_ENRICH_HOOK_RECORD_ENRICH_DECL],
            &Selector::module("spec-api-qry-005"),
        );
    })
    .await;

    // `posts` carries the redacted `role` and the `score` input.
    create_base(
        &app,
        "posts",
        vec![Field::text("role"), Field::number("score")],
    )
    .await;
    let first = crate::post_json(
        &app,
        "/api/collections/posts/records",
        json!({"id": "post00000000001", "role": "admin", "score": 7}),
    )
    .await;
    assert_eq!(first.status, http::StatusCode::OK, "{}", first.text());
    let second = crate::post_json(
        &app,
        "/api/collections/posts/records",
        json!({"id": "post00000000002", "role": "editor", "score": 3}),
    )
    .await;
    assert_eq!(second.status, http::StatusCode::OK, "{}", second.text());

    // The viewer is a `members` auth record with `baseScore = 10`.
    let mut members = (*create_auth_collection(&app, "members").await).clone();
    let old = members.clone();
    members.add_field(Field::number("baseScore"));
    app.app()
        .save_collection(&mut members, Some(&old))
        .await
        .expect("add the baseScore field");
    seed_auth_user(&app, "members", "mem_qry005", "qry005@corpus.local").await;
    app.app()
        .db()
        .with_write(|conn| {
            conn.execute(
                "UPDATE `members` SET baseScore = 10 WHERE id = 'mem_qry005'",
                [],
            )
        })
        .await
        .expect("seed the viewer base score");
    let token = login_token(&app, "members", "qry005@corpus.local").await;

    // Anonymous list: `role` is hidden, no computed field is exported.
    let reply = get(&app, "/api/collections/posts/records?sort=id").await;
    assert_eq!(reply.status, http::StatusCode::OK, "body: {}", reply.text());
    let items = reply.json()["items"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(items.len(), 2);
    for item in &items {
        assert!(
            item.get("role").is_none(),
            "`Hide(\"role\")` must omit the key: {item}"
        );
        assert!(
            item.get("computedScore").is_none(),
            "anonymous viewers must not receive the computed field: {item}"
        );
        let expected = if item["id"] == "post00000000001" {
            7
        } else {
            3
        };
        assert_eq!(item["score"], json!(expected));
    }

    // Authenticated member: hidden field still omitted, computed field added
    // with the viewer-specific multiplier (score * baseScore).
    let reply = get_authorized(&app, "/api/collections/posts/records?sort=id", &token).await;
    assert_eq!(reply.status, http::StatusCode::OK, "body: {}", reply.text());
    let items = reply.json()["items"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["computedScore"], json!(70));
    assert_eq!(items[1]["computedScore"], json!(30));
    for item in &items {
        assert!(item.get("role").is_none(), "{item}");
    }

    // A view response is enriched the same way.
    let reply = get_authorized(
        &app,
        "/api/collections/posts/records/post00000000001",
        &token,
    )
    .await;
    assert_eq!(reply.status, http::StatusCode::OK, "body: {}", reply.text());
    assert!(reply.json().get("role").is_none());
    assert_eq!(reply.json()["computedScore"], json!(70));

    // The masking is response-only: the stored row still has its role.
    let stored: String = app
        .app()
        .db()
        .with_conn(|conn| {
            conn.query_row(
                "SELECT role FROM `posts` WHERE id = 'post00000000001'",
                [],
                |row| row.get(0),
            )
        })
        .await
        .expect("read the stored role");
    assert_eq!(stored, "admin");
}
