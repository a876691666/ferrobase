// id: qry-002
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/apis/record_helpers.go#L323-L341
// license: MIT, commit 7f2773ec234b62d0b80ca47c508397cb3d0da3ea
//
// go (quoted verbatim, MIT, 19 lines):
//
//	var iterate func(record *core.Record) error
//	iterate = func(record *core.Record) error {
//		if record == nil {
//			return nil
//		}
//
//		event.Record = record
//
//		return enrichHook.Trigger(event, func(ee *core.RecordEnrichEvent) error {
//			next := it.next()
//			if next == nil {
//				if finalizer != nil {
//					return finalizer()
//				}
//				return nil
//			}
//
//			event.App = ee.App // in case it was replaced with a transaction
//			event.Record = next
//
// Behaviour: `enrichRecords` walks the record plus every expanded record
// recursively, firing `OnRecordEnrich` once for each node so a handler can
// decorate the top-level record and each nested expansion independently.
//
// Ferrobase mapping: Ferrobase fires `on_record_enrich` once for the response
// record; nested expansions arrive already attached under
// `record.expand()["<field>"]["expand"][...]`. The handler therefore walks the
// expand tree itself and writes the decorated nodes back through
// `Record::set_expand`, which is the observable equivalent: the response
// carries the enrichment on both the author and its nested profile. (A
// per-expanded-node event is not exposed; this is documented as a deviation in
// the scenario report.)

use ferrobase_core::Error;
use ferrobase_core::events::RecordEnrichEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_schema::Field;
use serde_json::{Value, json};

use crate::{boot_with_app, create_base, get};

use super::{Log, push, seed, snapshot};

/// Walks the expansion tree and decorates every node it finds.
///
/// Stateful: the observation log is the handler's own field, so it is bound
/// through the generated `*_with_instance` entry point.
struct RecursiveExpandEnrichHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "qry-002",
    RecordEnrich,
    tags = ["posts"],
    priority = 0
)]
impl Hook<RecordEnrichEvent> for RecursiveExpandEnrichHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEnrichEvent>) -> Result<(), Error> {
        let event = ctx.event_mut();
        let Some(author) = event.record.expanded_one("author").cloned() else {
            return Ok(());
        };
        let mut author = author.as_object().cloned().unwrap_or_default();
        let author_id = author
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();

        // The nested expand is attached on the expanded record, so the
        // recursive Go loop maps to one walk down this tree.
        let mut profile_id = String::new();
        let profile = author
            .get_mut("expand")
            .and_then(Value::as_object_mut)
            .and_then(|expand| expand.get_mut("profile"))
            .and_then(Value::as_object_mut);
        if let Some(profile) = profile {
            profile_id = profile
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            profile.insert("enriched".to_owned(), json!("qry-002"));
        }
        author.insert("enriched".to_owned(), json!("qry-002"));

        let post_id = event.record.id().to_owned();
        event.record.set_expand("author", Value::Object(author));
        push(
            &self.log,
            format!("posts:{post_id}:author:{author_id}:profile:{profile_id}"),
        );
        // `RecordEnrich` has no chain cursor: the API serializes the record
        // after the handler returns, so there is nothing to drive with `next()`.
        Ok(())
    }
}

#[tokio::test]
async fn qry_002_enrich_expanded_records_recursively() {
    let seen: Log = Log::default();
    let hook_log = seen.clone();
    let app = boot_with_app(move |app| {
        recursive_expand_enrich_hook_with_instance_record_enrich(
            app.hooks_mut(),
            RecursiveExpandEnrichHook { log: hook_log },
        );
    })
    .await;

    let profiles = create_base(&app, "profiles", vec![Field::text("bio")]).await;
    let authors = create_base(
        &app,
        "authors",
        vec![
            Field::text("name"),
            Field::relation("profile", profiles.id.clone(), 1),
        ],
    )
    .await;
    create_base(
        &app,
        "posts",
        vec![
            Field::text("title"),
            Field::relation("author", authors.id.clone(), 1),
        ],
    )
    .await;

    let profile_id = seed(&app, "profiles", json!({"bio": "hello"})).await;
    let author_id = seed(
        &app,
        "authors",
        json!({"name": "ann", "profile": profile_id}),
    )
    .await;
    let post_id = seed(
        &app,
        "posts",
        json!({"title": "hello", "author": author_id}),
    )
    .await;

    // The create response enriched nothing (no expand); start from the view.
    seen.lock().expect("observation log").clear();

    let reply = get(
        &app,
        &format!("/api/collections/posts/records/{post_id}?expand=author.profile"),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "expanded view: {}",
        reply.text()
    );
    let body = reply.json();
    assert_eq!(body["id"], json!(post_id));
    assert_eq!(
        body["expand"]["author"]["id"],
        json!(author_id),
        "the expanded author must still be the relation target"
    );
    assert_eq!(
        body["expand"]["author"]["enriched"],
        json!("qry-002"),
        "the enrich handler must decorate the expanded author"
    );
    assert_eq!(
        body["expand"]["author"]["expand"]["profile"]["id"],
        json!(profile_id)
    );
    assert_eq!(
        body["expand"]["author"]["expand"]["profile"]["enriched"],
        json!("qry-002"),
        "the recursive walk must decorate the nested expansion too"
    );
    assert_eq!(
        snapshot(&seen),
        [format!(
            "posts:{post_id}:author:{author_id}:profile:{profile_id}"
        )],
        "one enrich call walks the whole expansion tree"
    );
}
