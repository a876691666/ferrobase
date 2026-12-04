// id: spec-capi-001
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/collection.go#L54-L54
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/collection.go:54
// go: `OnCollectionsListRequest` fires after the list query ran and before the
//     response is written. The event carries the page (`e.Result`) plus the
//     collections, so a handler can prune the visible set or rewrite the
//     result; the counters the handler leaves in the event are what is sent.
//
// Design intent: a dashboard restricted to user collections hides every system
// schema. The scenario prunes all `system` collections in the handler and pins
// both halves: the response items are only the non-system ones while the raw
// query result the hook was handed did include `_superusers`, and the counters
// are the ones the handler left behind.

use std::sync::Arc;

use ferrobase_core::ChainEvent;

use super::{Corpus, Log, take};

#[tokio::test]
async fn spec_collections_014() {
    // (names the query produced, names left after pruning, totalItems before)
    let seen: Log<(Vec<String>, Vec<String>, i64)> = Log::default();
    let log = Arc::clone(&seen);

    let corpus = Corpus::boot(move |hooks| {
        hooks.on_collections_list_request.bind(move |event| {
            let produced: Vec<String> = event
                .collections
                .iter()
                .map(|collection| collection.name.clone())
                .collect();
            let total = event.total_items;
            event.collections.retain(|collection| !collection.system);
            let remaining: Vec<String> = event
                .collections
                .iter()
                .map(|collection| collection.name.clone())
                .collect();
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock()
                    .expect("collections list log")
                    .push((produced, remaining, total));
                event.next().await?;
                Ok(())
            })
        });
    })
    .await;

    let reply = corpus.get("/api/collections").await;
    assert_eq!(reply.status, 200, "collections list: {}", reply.text());
    let body = reply.json();
    let names: Vec<&str> = body["items"]
        .as_array()
        .expect("items array")
        .iter()
        .map(|item| item["name"].as_str().expect("name"))
        .collect();
    assert_eq!(
        names,
        ["users"],
        "only the non-system collection remains: {body}"
    );
    assert!(
        !names.contains(&"_superusers"),
        "the pruned system collection is gone: {body}"
    );

    let seen = take(&seen);
    assert_eq!(seen.len(), 1);
    assert!(
        seen[0].0.contains(&"_superusers".to_owned()),
        "the hook was handed the unfiltered query result: {:?}",
        seen[0].0
    );
    assert!(seen[0].0.len() > seen[0].1.len());
    assert_eq!(
        seen[0].2, 6,
        "the raw total the query computed, before the pruning"
    );
}
