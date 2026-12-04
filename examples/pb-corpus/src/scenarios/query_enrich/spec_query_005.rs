// id: spec-query-005
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/record_helpers.go#L317
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/record_helpers.go:300-350 (`EnrichRecords`: one
//         `OnRecordEnrich` trigger per record, after the expand and before the
//         response body is built), `core/record_enrich_event.go`
//         (`e.Record.Hide(...)`, `e.Record.WithCustomData(true)`).
//
// design intent (from the PocketBase source): every record that reaches a JSON
// response is offered to `OnRecordEnrich` first, so an extension can strip a
// field the schema still stores and inject a computed value, per collection and
// per viewer. The mutation is response-only: it is never persisted.
//
// Ferrobase mapping: `on_record_enrich` fires after the record was hydrated,
// expanded, visibility-filtered and field-picked, immediately before
// serialization, once per serialized record (list: once per item). The
// response is rebuilt from `event.record`, so values written with
// `event.record.set(..)` / `event.record.set_custom(..)` reach the body.
//
// Documented differences:
// * `Record::Hide` has no counterpart: the Rust record model exposes
//   `data()`/`set()`/`set_custom()` but no "omit this key" flag, so the
//   equivalent redacts the value (`internal` becomes the empty string). The
//   security-shaped contract still holds — the stored secret never reaches the
//   response — and the table still stores the original value, which the raw SQL
//   assertion below proves. PocketBase would remove the key entirely.
// * `WithCustomData(true)` is implicit here: `Record::to_api_map` emits the
//   custom map, so `set_custom("computed", ..)` is what injects the computed
//   field (PocketBase needs `WithCustomData(true)` for the same visibility).

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RecordEnrichEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot_with_app, create_base, get};

use super::{create_collection, seed};

/// Redacts `internal` and injects the computed `computed` field.
///
/// Stateful: the observation log is the handler's own field.
struct RedactAndInjectEnrichHook {
    log: Arc<Mutex<Vec<String>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-query-005",
    RecordEnrich,
    tags = ["posts"],
    priority = 0
)]
impl Hook<RecordEnrichEvent> for RedactAndInjectEnrichHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEnrichEvent>) -> Result<(), Error> {
        let event = ctx.event_mut();
        let title = event.record.get_str("title");
        // PocketBase's `e.Record.Hide("internal")`: the stored value must never
        // reach the client. Ferrobase has no hide flag, so the equivalent
        // redacts it.
        event.record.set("internal", json!(""));
        // PocketBase's `e.Record.WithCustomData(true)` + a computed field:
        // Ferrobase's `to_api_map` always emits custom data.
        event
            .record
            .set_custom("computed", json!(title.to_uppercase()));
        self.log
            .lock()
            .expect("enrich observation log")
            .push(format!("{}:{title}", event.record.id()));
        // No chain cursor on the enrich slot: the record is serialized after
        // the handler returns.
        Ok(())
    }
}

#[tokio::test]
async fn spec_query_005_enrich_redacts_and_injects_per_collection() {
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        redact_and_inject_enrich_hook_with_instance_record_enrich(
            app.hooks_mut(),
            RedactAndInjectEnrichHook { log },
        );
    })
    .await;

    create_collection(
        &app,
        "posts",
        vec![Field::text("title"), Field::text("internal")],
        |_| {},
    )
    .await;
    let posts = "posts";
    let first = seed(
        &app,
        posts,
        json!({"title": "alpha", "internal": "top-secret"}),
    )
    .await;
    seed(
        &app,
        posts,
        json!({"title": "beta", "internal": "another-secret"}),
    )
    .await;

    // A second collection proves the tag scopes the handler: `tags` responses
    // are untouched.
    create_base(&app, "tags", vec![Field::text("name")]).await;
    seed(&app, "tags", json!({"name": "red"})).await;

    // The two seed creates also fired the slot; the list count starts clean.
    seen.lock().expect("enrich observation log").clear();
    let reply = get(&app, "/api/collections/posts/records").await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "posts list: {}",
        reply.text()
    );
    let body = reply.json();
    let items = body["items"].as_array().expect("items");
    assert_eq!(items.len(), 2);
    for item in items {
        assert_eq!(
            item["internal"],
            json!(""),
            "the stored secret must not reach the response: {item}"
        );
        assert_eq!(
            item["computed"],
            json!(item["title"].as_str().unwrap().to_uppercase()),
            "the computed custom field must be injected: {item}"
        );
    }
    assert_eq!(
        seen.lock().expect("enrich observation log").len(),
        2,
        "one enrich call per listed record"
    );

    // The redaction is response-only: the row still stores the secret.
    let stored: String = app
        .app()
        .db()
        .with_conn({
            let id = first.clone();
            move |conn| {
                conn.query_row("SELECT internal FROM posts WHERE id = ?1", [id], |row| {
                    row.get(0)
                })
            }
        })
        .await
        .expect("read the stored internal value");
    assert_eq!(
        stored, "top-secret",
        "an enrich mutation must never be persisted"
    );

    // The view response is enriched the same way and the record id survives.
    seen.lock().expect("enrich observation log").clear();
    let reply = get(&app, &format!("/api/collections/posts/records/{first}")).await;
    assert_eq!(reply.status, http::StatusCode::OK, "{}", reply.text());
    let body = reply.json();
    assert_eq!(body["id"], json!(first));
    assert_eq!(body["internal"], json!(""));
    assert_eq!(body["computed"], json!("ALPHA"));

    // `tags` is outside the handler's tag: nothing is injected there.
    let reply = get(&app, "/api/collections/tags/records").await;
    assert_eq!(reply.status, http::StatusCode::OK);
    let body = reply.json();
    let item = &body["items"][0];
    assert_eq!(item["name"], json!("red"));
    assert!(
        item.get("computed").is_none(),
        "a handler tagged to `posts` must not enrich `tags`: {item}"
    );
}
