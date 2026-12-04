// id: set-008
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase
//   (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// path: apis/collection.go:49-58
// go:
//   event := new(core.CollectionsListRequestEvent)
//   event.RequestEvent = e
//   event.Collections = collections
//   event.Result = result
//   return event.App.OnCollectionsListRequest().Trigger(event, func(e *core.CollectionsListRequestEvent) error {
//       return execAfterSuccessTx(true, e.App, func() error {
//           return e.JSON(http.StatusOK, e.Result)
//       })
//   })
//
// Mapping: `event.Collections` / `event.Result` are mutable and the handler
// serializes what is left after the chain, so Ferrobase carries the same
// payload as `CollectionsListRequestEvent::{collections, page, per_page,
// total_items, total_pages}`; the terminal `next()` serializes the page.
// A handler that replaces the list and the paging counters is what the client
// receives (the `execAfterSuccessTx` post-process step).

use std::sync::Arc;

use ferrobase_core::ChainEvent;
use ferrobase_schema::Collection;

use super::{Corpus, Log, take};
use crate::create_base;

const KEPT: &str = "set008_posts";

#[tokio::test]
async fn collections_list_request_post_processes_the_response() {
    // (actor id, method, collection names the endpoint produced)
    let seen: Log<(String, String, Vec<String>)> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collections_list_request.bind(move |event| {
            let entry = (
                event
                    .actor
                    .as_ref()
                    .map(|actor| actor.id.clone())
                    .unwrap_or_default(),
                event.context.method.clone(),
                event
                    .collections
                    .iter()
                    .map(|collection| collection.name.clone())
                    .collect::<Vec<_>>(),
            );
            // PocketBase extensions use this hook to trim the page and rewrite
            // the paging counters before the response is serialized.
            event
                .collections
                .retain(|collection: &Collection| collection.name == KEPT);
            event.page = 7;
            event.per_page = 1;
            event.total_items = 1;
            event.total_pages = 1;
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().expect("collections list log").push(entry);
                event.next().await?;
                Ok(())
            })
        });
    })
    .await;

    create_base(&corpus.app, KEPT, vec![]).await;

    let reply = corpus.get("/api/collections?perPage=100").await;
    assert_eq!(reply.status, 200, "collections list: {}", reply.text());
    let body = reply.json();
    let items = body["items"].as_array().expect("items array");
    assert_eq!(
        items.len(),
        1,
        "the hook's replacement list is what the client receives: {body}"
    );
    assert_eq!(items[0]["name"], KEPT);
    assert_eq!(body["page"], 7, "the hook rewrote the paging counters");
    assert_eq!(body["perPage"], 1);
    assert_eq!(body["totalItems"], 1);
    assert_eq!(body["totalPages"], 1);

    let seen = take(&seen);
    assert_eq!(seen.len(), 1, "one list request, one event");
    assert_eq!(seen[0].0, "corpus_superuser");
    assert_eq!(seen[0].1, "GET");
    assert!(
        seen[0].2.contains(&KEPT.to_owned()),
        "the event carries the page the endpoint built: {:?}",
        seen[0].2
    );
    assert!(
        seen[0].2.len() > 1,
        "the endpoint built a page larger than the replacement: {:?}",
        seen[0].2
    );

    // The list hook is response-only: it never touches the stored schema.
    assert!(corpus.app.app().collection(KEPT).is_some());
    assert!(
        corpus.app.app().collections().len() > 1,
        "the app still knows every collection, the hook only trimmed the page"
    );
}
