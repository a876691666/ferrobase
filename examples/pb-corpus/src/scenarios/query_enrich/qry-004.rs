// id: qry-004
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/apis/realtime_test.go#L610-L618
// license: MIT, commit 7f2773ec234b62d0b80ca47c508397cb3d0da3ea
//
// go (quoted verbatim, MIT, 9 lines):
//
//	enrichCalls := map[string]int{}
//	testApp.OnRecordEnrich(testCollection.Name).BindFunc(func(e *core.RecordEnrichEvent) error {
//		var id string
//		if e.RequestInfo.Auth != nil {
//			id = e.RequestInfo.Auth.Id
//		}
//		enrichCalls[id]++
//		return e.Next()
//	})
//
// Behaviour: PocketBase's realtime serializer reuses `OnRecordEnrich`, so the
// hook runs once per serialized record and can read the viewer from
// `e.RequestInfo.Auth`; the extension counts one call per viewer id (empty for
// guests). The same serialized record is therefore enriched differently for an
// authenticated viewer and a guest.
//
// Ferrobase mapping: the HTTP list path fires `on_record_enrich` once per
// record as well; the viewer is `event.actor` (`None` for a guest). This
// scenario marks the response with `Record::set_expand("viewer", ..)` so the
// per-viewer enrichment is visible in the body, and counts the calls per viewer
// like the Go test. Realtime itself is not needed: both paths share the enrich
// slot (see `crates/ferrobase-api/src/record_hooks.rs`), and the slot's actor is
// what the Go code reads from `RequestInfo.Auth`.

use ferrobase_core::Error;
use ferrobase_core::events::RecordEnrichEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot_with_app, create_base, get};

use super::{
    Log, create_auth_collection, get_authorized, login_token, push, seed, seed_auth_user, snapshot,
};

/// Stamps each serialized record with the id of the viewer that asked for it.
///
/// Stateful: the per-viewer call log is the handler's own field, so the
/// declaration omits `default` and the instance is bound explicitly.
struct ViewerEnrichHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "qry-004",
    RecordEnrich,
    tags = ["notes"],
    priority = 0
)]
impl Hook<RecordEnrichEvent> for ViewerEnrichHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEnrichEvent>) -> Result<(), Error> {
        let event = ctx.event_mut();
        let viewer = event
            .actor
            .as_ref()
            .map_or_else(|| "guest".to_owned(), |actor| actor.id.clone());
        let id = event.record.id().to_owned();
        event.record.set_expand("viewer", json!(viewer));
        push(&self.log, format!("{id}:{viewer}"));
        // The enrich slot has no chain cursor; the record is serialized after
        // the handler returns.
        Ok(())
    }
}

#[tokio::test]
async fn qry_004_enrich_records_per_viewer() {
    let seen: Log = Log::default();
    let hook_log = seen.clone();
    let app = boot_with_app(move |app| {
        viewer_enrich_hook_with_instance_record_enrich(
            app.hooks_mut(),
            ViewerEnrichHook { log: hook_log },
        );
    })
    .await;

    create_base(&app, "notes", vec![Field::text("title")]).await;
    create_auth_collection(&app, "members").await;
    seed_auth_user(&app, "members", "member_qry004", "qry004@corpus.local").await;

    let note_one = seed(&app, "notes", json!({"title": "one"})).await;
    let note_two = seed(&app, "notes", json!({"title": "two"})).await;
    let token = login_token(&app, "members", "qry004@corpus.local").await;

    // Authenticated viewer: every serialized record carries that viewer id and
    // the enrich slot fires once per record.
    seen.lock().expect("observation log").clear();
    let reply = get_authorized(&app, "/api/collections/notes/records", &token).await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "authenticated list: {}",
        reply.text()
    );
    let body = reply.json();
    let items = body["items"]
        .as_array()
        .expect("the list body carries items");
    assert_eq!(items.len(), 2);
    for item in items {
        assert_eq!(item["expand"]["viewer"], json!("member_qry004"));
    }
    let mut lines = snapshot(&seen);
    lines.sort();
    let mut expected = [
        format!("{note_one}:member_qry004"),
        format!("{note_two}:member_qry004"),
    ];
    expected.sort();
    assert_eq!(
        lines, expected,
        "one enrich call per record, keyed by the authenticated viewer"
    );

    // Guest viewer: the same records are enriched with the empty/guest id.
    seen.lock().expect("observation log").clear();
    let reply = get(&app, "/api/collections/notes/records").await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "guest list: {}",
        reply.text()
    );
    let body = reply.json();
    let items = body["items"]
        .as_array()
        .expect("the list body carries items");
    assert_eq!(items.len(), 2);
    for item in items {
        assert_eq!(
            item["expand"]["viewer"],
            json!("guest"),
            "an anonymous request must be enriched as a guest"
        );
    }
    let mut lines = snapshot(&seen);
    lines.sort();
    let mut expected = [format!("{note_one}:guest"), format!("{note_two}:guest")];
    expected.sort();
    assert_eq!(
        lines, expected,
        "the enrich slot observes no actor for an anonymous viewer"
    );
}
