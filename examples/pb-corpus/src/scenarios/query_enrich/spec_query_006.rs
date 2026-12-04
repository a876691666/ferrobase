// id: spec-query-006
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/record_helpers.go#L317
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/record_helpers.go:300-350 (`EnrichRecords` loops over every
//         record), `apis/realtime.go` (`serializeRecord` also calls
//         `EnrichRecords`, so an SSE broadcast carries the enriched record).
//
// design intent (from the PocketBase source): `OnRecordEnrich` is a *per
// record* slot, not a per request one — listing N records triggers it N times
// with N distinct ids — and PocketBase serializes realtime broadcasts through
// the same path, so a pushed `data` object carries the same enrichment.
//
// Ferrobase mapping: the HTTP list path fires `on_record_enrich` once per
// serialized item, after the expand/visibility/field picking and before the
// body is built; the create path fires it once for the created record, and the
// response body is rebuilt from the event record (`set_custom` injects the
// computed field). The scenario counts the calls and the ids exactly like the
// Go test does, then checks the create response.
//
// Documented difference (realtime): Ferrobase's realtime serializer
// (`prepare_record_broadcast` -> `subscription_record_data` in
// `crates/ferrobase-api/src/records.rs`) applies expand, visibility rules and
// `?fields=` to the subscription payload but does **not** run
// `on_record_enrich`; the enrich slot is bound to the HTTP response layer only.
// PocketBase does enrich the realtime payload. No SSE client is opened here, so
// the scenario does not assert the pushed JSON either way; the per-record
// contract and the create-response enrichment that both implementations share
// are what it pins down.

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RecordEnrichEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot_with_app, create_base, get, post_json};

use super::seed;

/// Stamps every serialized record with a field derived from its own id.
///
/// Stateful: the observation log is the handler's own field.
struct PerRecordEnrichHook {
    log: Arc<Mutex<Vec<String>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-query-006",
    RecordEnrich,
    tags = ["notes"],
    priority = 0
)]
impl Hook<RecordEnrichEvent> for PerRecordEnrichHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEnrichEvent>) -> Result<(), Error> {
        let event = ctx.event_mut();
        let id = event.record.id().to_owned();
        event
            .record
            .set_custom("enriched", json!(format!("note-{id}")));
        self.log.lock().expect("enrich observation log").push(id);
        // No chain cursor on the enrich slot.
        Ok(())
    }
}

#[tokio::test]
async fn spec_query_006_enrich_fires_once_per_serialized_record() {
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let app = boot_with_app(move |app| {
        per_record_enrich_hook_with_instance_record_enrich(
            app.hooks_mut(),
            PerRecordEnrichHook { log },
        );
    })
    .await;

    create_base(&app, "notes", vec![Field::text("title")]).await;
    let mut seeded = Vec::new();
    for title in ["one", "two", "three"] {
        seeded.push(seed(&app, "notes", json!({"title": title})).await);
    }
    seeded.sort();

    // Three rows on one page: three triggers, one per record id. The seed
    // creates fired the slot too, so the list count starts from a clear log.
    seen.lock().expect("enrich observation log").clear();
    let reply = get(&app, "/api/collections/notes/records").await;
    assert_eq!(reply.status, http::StatusCode::OK, "list: {}", reply.text());
    let mut observed = seen.lock().expect("enrich observation log").clone();
    assert_eq!(
        observed.len(),
        3,
        "the slot is per record, not per request: {observed:?}"
    );
    observed.sort();
    observed.dedup();
    assert_eq!(
        observed, seeded,
        "each trigger must carry the id of the record being serialized"
    );

    let body = reply.json();
    let items = body["items"].as_array().expect("items");
    assert_eq!(items.len(), 3);
    for item in items {
        let id = item["id"].as_str().expect("record id");
        assert_eq!(
            item["enriched"],
            json!(format!("note-{id}")),
            "the injected field must match the item's own id: {item}"
        );
    }

    // The create response takes the same path: one more trigger, and the
    // computed field is in the created body too.
    seen.lock().expect("enrich observation log").clear();
    let reply = post_json(
        &app,
        "/api/collections/notes/records",
        json!({"title": "four"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "create: {}",
        reply.text()
    );
    let body = reply.json();
    let created = body["id"].as_str().expect("created id").to_owned();
    assert_eq!(body["enriched"], json!(format!("note-{created}")));
    assert_eq!(
        seen.lock().expect("enrich observation log").as_slice(),
        [created],
        "the create response fires the slot exactly once for the created record"
    );
}
