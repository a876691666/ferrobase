// id: spec-platform-collections-010
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/collection.go#L262-L262
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/collection.go:262
// go: `POST /api/collections/meta/dry-run-view` runs a view's SELECT with a
//     10-row sample, derives the resulting field list and validates it: the id
//     column must exist and the rows must have unique, non-empty ids. It returns
//     `{fields, sample}` without persisting anything; invalid SQL and empty
//     queries are `400`s, and the endpoint is superuser-only.
//
// Design intent: the view editor previews a query before saving the collection.
// The scenario asserts the successful preview shape (derived `id`/`title` fields
// and a bounded sample), then the three rejection paths the editor surfaces and
// the guest gate.

use serde_json::json;

use super::Corpus;
use crate::create_base;

const SOURCE: &str = "pcc30_posts";

#[tokio::test]
async fn spec_collections_030() {
    let corpus = Corpus::boot(|_| {}).await;
    create_base(
        &corpus.app,
        SOURCE,
        vec![ferrobase_schema::Field::text("title")],
    )
    .await;
    let reply = corpus
        .post(
            &format!("/api/collections/{SOURCE}/records"),
            json!({"title": "first"}),
        )
        .await;
    assert_eq!(reply.status, 200, "seed record: {}", reply.text());

    // A valid query: derived fields plus a bounded sample.
    let reply = corpus
        .post(
            "/api/collections/meta/dry-run-view",
            json!({"query": format!("SELECT id, title FROM {SOURCE}")}),
        )
        .await;
    assert_eq!(reply.status, 200, "dry run: {}", reply.text());
    let body = reply.json();
    let fields = body["fields"].as_array().expect("fields array");
    let names: Vec<&str> = fields
        .iter()
        .map(|field| field["name"].as_str().expect("field name"))
        .collect();
    assert!(names.contains(&"id"), "{names:?}");
    assert!(names.contains(&"title"), "{names:?}");
    let id_field = fields
        .iter()
        .find(|field| field["name"] == "id")
        .expect("id field");
    assert_eq!(id_field["type"], "text");
    assert_eq!(id_field["primaryKey"], true, "{id_field}");
    let sample = body["sample"].as_array().expect("sample array");
    assert!(sample.len() <= 10, "the sample is capped at 10 rows");
    assert_eq!(sample.len(), 1, "the seeded row is sampled");
    assert_eq!(sample[0]["title"], "first");

    // No id column.
    let reply = corpus
        .post(
            "/api/collections/meta/dry-run-view",
            json!({"query": "SELECT 1 AS foo"}),
        )
        .await;
    assert_eq!(reply.status, 400, "missing id: {}", reply.text());
    assert!(
        reply.json()["message"]
            .as_str()
            .is_some_and(|message| message.contains("missing required id column")),
        "{}",
        reply.text()
    );

    // Duplicate ids: a self-join returns the same id more than once.
    let reply = corpus
        .post(
            &format!("/api/collections/{SOURCE}/records"),
            json!({"title": "second"}),
        )
        .await;
    assert_eq!(reply.status, 200, "second seed record: {}", reply.text());
    let reply = corpus
        .post(
            "/api/collections/meta/dry-run-view",
            json!({
                "query": format!(
                    "SELECT a.id, a.title FROM {SOURCE} AS a, {SOURCE} AS b"
                ),
            }),
        )
        .await;
    assert_eq!(reply.status, 400, "duplicate ids: {}", reply.text());
    assert!(
        reply.json()["message"]
            .as_str()
            .is_some_and(|message| message.contains("non-unique ids")),
        "{}",
        reply.text()
    );

    // Invalid SQL.
    let reply = corpus
        .post(
            "/api/collections/meta/dry-run-view",
            json!({"query": "SELECT id FROM pcc30_missing_table"}),
        )
        .await;
    assert_eq!(reply.status, 400, "invalid query: {}", reply.text());
    assert!(
        reply.json()["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("Invalid view query. Raw error: \n")),
        "{}",
        reply.text()
    );

    // Empty query: required validation.
    let reply = corpus
        .post("/api/collections/meta/dry-run-view", json!({"query": ""}))
        .await;
    assert_eq!(reply.status, 400, "empty query: {}", reply.text());
    assert_eq!(reply.json()["data"]["query"]["code"], "validation_required");

    // Guest: superuser-only.
    let reply = crate::post_json(
        &corpus.app,
        "/api/collections/meta/dry-run-view",
        json!({"query": "SELECT 1 AS id"}),
    )
    .await;
    assert_eq!(reply.status, 401, "guest dry run: {}", reply.text());
}
