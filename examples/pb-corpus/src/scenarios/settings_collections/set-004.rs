// id: set-004
// source: pedrozadotdev/pocketblocks
//   https://github.com/pedrozadotdev/pocketblocks/blob/690785eba0f0386dbb419a8b6bbc84f2e13ad694/server/core/hooks.go#L187-L203
//   (AGPL-3.0-only, 690785eba0f0386dbb419a8b6bbc84f2e13ad694)
// go: AGPL source — behaviour summary only, never quoted code.
//   PocketBlocks binds `OnCollectionBeforeUpdateRequest`. For every field of the
//   schema it looks up the submitted replacement
//   (`e.Collection.Schema.GetFieldById`); when an existing field is marked
//   `field.System` and was dropped, renamed or retyped, the handler returns
//   `apis.NewBadRequestError(...)` and the update never reaches the save.
//
// v0.22- → v0.42.3 mapping:
//   `app.OnCollectionBeforeUpdateRequest().Add` →
//     `hooks.on_collection_update_request.bind` (Ferrobase triggers it after the
//     PATCH body was bound/merged onto the loaded collection and before the
//     validating save — the same stage, so `event.collection` is the merged
//     result PocketBlocks inspects).
//   `e.Collection.Schema.GetFieldById(id)` → `Collection::field_by_id(id)`.
//   `apis.NewBadRequestError(message, nil)` → `Error::api(400, message, json!({}))`.
//
// The built-in schema validator also rejects a system-field change, but it runs
// *after* this hook and answers with its nested `validation_system_field_change`
// envelope. This scenario asserts the hook's own message instead, which is how
// the extension is observable, and that the collection stayed untouched.

use ferrobase_core::{ChainEvent, Error, hooks::hook_error};
use ferrobase_schema::Field;
use serde_json::json;

use super::{Corpus, Log, read_collection, take};
use crate::create_base;

const COLLECTION: &str = "set004_posts";

#[tokio::test]
async fn collection_update_request_protects_system_fields() {
    // (submitted collection name, system fields the request would remove)
    let seen: Log<(String, Vec<String>)> = Log::default();
    let log = std::sync::Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collection_update_request.bind(move |event| {
            let submitted = event.collection.clone();
            let app = event.app.as_ref().and_then(|handle| handle.upgrade());
            let log = std::sync::Arc::clone(&log);
            Box::pin(async move {
                let Some(submitted) = submitted else {
                    return Err(hook_error("the update request must address a collection"));
                };
                let Some(app) = app else {
                    return Err(hook_error("the update hook needs a live app handle"));
                };
                // The event carries the merged result; the persisted collection
                // is the baseline PocketBlocks compares field flags against.
                let Some(stored) = app.collection(&submitted.id) else {
                    return Err(hook_error("the addressed collection no longer exists"));
                };
                let mut removed = Vec::new();
                for field in &stored.fields {
                    if !field.system {
                        continue;
                    }
                    match submitted.field_by_id(&field.id) {
                        Some(replacement) if replacement.name == field.name => {}
                        _ => removed.push(field.name.clone()),
                    }
                }
                log.lock()
                    .expect("collection update log")
                    .push((submitted.name.clone(), removed.clone()));
                if !removed.is_empty() {
                    return Err(Error::api(
                        400,
                        "System fields cannot be deleted or renamed.",
                        json!({}),
                    ));
                }
                event.next().await?;
                Ok(())
            })
        });
    })
    .await;

    create_base(&corpus.app, COLLECTION, vec![Field::text("title")]).await;
    // Baseline: the system fields the rejected patch must not be able to drop.
    let before = read_collection(&corpus, COLLECTION).await;
    let system_fields: Vec<String> = before["fields"]
        .as_array()
        .expect("fields array")
        .iter()
        .filter(|field| field["system"] == true)
        .filter_map(|field| field["name"].as_str().map(str::to_owned))
        .collect();
    assert!(
        system_fields.contains(&"id".to_owned()),
        "every collection carries the system id field: {before}"
    );

    // The patch replaces `fields` with only the user field: every system field
    // disappears, which is exactly what the hook refuses.
    let reply = corpus
        .patch(
            &format!("/api/collections/{COLLECTION}"),
            json!({"fields": [{"name": "title", "type": "text"}]}),
        )
        .await;
    assert_eq!(reply.status, 400, "system-field patch: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["status"], 400);
    assert_eq!(
        body["message"], "System fields cannot be deleted or renamed.",
        "the hook's typed error wins over the schema validator's envelope: {body}"
    );
    assert_eq!(body["data"], json!({}));
    assert!(
        body.get("data")
            .and_then(|data| data.get("fields"))
            .is_none(),
        "the response must not be the validator's nested envelope: {body}"
    );

    let after = read_collection(&corpus, COLLECTION).await;
    assert_eq!(
        after["fields"], before["fields"],
        "the rejected patch must leave the schema untouched"
    );
    assert!(
        after["fields"]
            .as_array()
            .expect("fields array")
            .iter()
            .any(|field| field["name"] == "title"),
        "the user field is still there too: {after}"
    );

    // A normal update is unaffected: real fields (and rules) still change.
    let reply = corpus
        .patch(
            &format!("/api/collections/{COLLECTION}"),
            json!({"listRule": "id != ''"}),
        )
        .await;
    assert_eq!(reply.status, 200, "allowed patch: {}", reply.text());
    assert_eq!(reply.json()["listRule"], "id != ''");

    let seen = take(&seen);
    assert_eq!(seen.len(), 2, "one update request, one event");
    assert_eq!(seen[0].0, COLLECTION);
    assert_eq!(
        seen[0].1, system_fields,
        "the hook names every system field the patch dropped"
    );
    assert_eq!(seen[1].0, COLLECTION);
    assert!(seen[1].1.is_empty(), "the allowed update drops no field");
}
