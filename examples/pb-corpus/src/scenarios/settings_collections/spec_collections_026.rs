// id: spec-platform-collections-006
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/collection.go#L183-L183
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/collection.go:183
// go: `DELETE /api/collections/{collection}/truncate` deletes every record of a
//     collection (and their stored files), keeps the schema, and answers `204`.
//     It is superuser-only; an unknown collection is a `404`.
//
// Design intent: the dashboard's "empty this collection" action must be
// repeatable and must not force a schema re-creation. The scenario seeds three
// records (one with an uploaded file), truncates, and asserts the rows and
// stored files are gone, the schema still creates records, and an unknown name
// is `404`.

use serde_json::json;

use super::Corpus;
use super::spec_collections_support::{row_count, table_present};
use super::spec_settings_support::{PNG_1X1, create_file_collection, post_multipart, start_server};

const COLLECTION: &str = "pcc26_files";

#[tokio::test]
async fn spec_collections_026() {
    let corpus = Corpus::boot(|_| {}).await;
    let collection = create_file_collection(&corpus.app, COLLECTION).await;
    let collection_id = collection.id.clone();

    // One uploaded file plus two plain records.
    let server = start_server(&corpus.app).await;
    let reply = post_multipart(
        &server,
        &format!("/api/collections/{COLLECTION}/records"),
        "pcc26boundary",
        &[("title", "upload")],
        &[("files", "pixel.png", PNG_1X1)],
        Some(corpus.token()),
    )
    .await;
    assert_eq!(reply.status, 200, "upload record: {}", reply.text());
    assert!(
        reply.json()["files"].is_string(),
        "the single uploaded file is stored by name: {}",
        reply.text()
    );

    for index in 0..2 {
        let reply = corpus
            .post(
                &format!("/api/collections/{COLLECTION}/records"),
                json!({"title": format!("plain-{index}")}),
            )
            .await;
        assert_eq!(reply.status, 200, "plain record: {}", reply.text());
    }
    assert_eq!(row_count(corpus.app.app(), COLLECTION).await, 3);

    let record_dirs = corpus.app.data_dir().join("storage").join(&collection_id);
    assert!(
        record_dirs.is_dir(),
        "the upload created a storage directory"
    );
    assert!(
        std::fs::read_dir(&record_dirs)
            .expect("read storage dir")
            .next()
            .is_some(),
        "the storage directory holds the record files"
    );

    let reply = corpus
        .delete(&format!("/api/collections/{COLLECTION}/truncate"))
        .await;
    assert_eq!(reply.status, 204, "truncate: {}", reply.text());

    assert_eq!(
        row_count(corpus.app.app(), COLLECTION).await,
        0,
        "every record is gone"
    );
    assert!(
        table_present(corpus.app.app(), COLLECTION).await,
        "the schema (and its table) survive the truncate"
    );
    let reply = corpus.get(&format!("/api/collections/{COLLECTION}")).await;
    assert_eq!(reply.status, 200, "the schema is still served");
    assert!(
        std::fs::read_dir(&record_dirs)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(true),
        "the stored files were removed"
    );

    // The collection is still usable.
    let reply = corpus
        .post(
            &format!("/api/collections/{COLLECTION}/records"),
            json!({"title": "after-truncate"}),
        )
        .await;
    assert_eq!(reply.status, 200, "create after truncate: {}", reply.text());
    assert_eq!(row_count(corpus.app.app(), COLLECTION).await, 1);

    // Unknown collection: the row 404.
    let reply = corpus
        .delete("/api/collections/pcc26_missing/truncate")
        .await;
    assert_eq!(reply.status, 404, "missing truncate: {}", reply.text());
}
