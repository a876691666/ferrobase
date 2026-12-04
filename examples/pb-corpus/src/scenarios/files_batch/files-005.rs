//! files-005 — collect uploaded files from a record request.
//!
//! source: pocketbase/pocketbase
//!         https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/apis/record_crud.go#L712-L727
//!         (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
//!         api_generation: v0.23+
//! go: the record handlers parse the multipart form before the request hook, so
//!     a handler can collect a record's uploads by field name:
//!
//!     for _, k := range keys {
//!         files, err := re.FindUploadedFiles(k)
//!         if err != nil && !errors.Is(err, http.ErrMissingFile) {
//!             return nil, err
//!         }
//!         if len(files) > 0 {
//!             result[k] = files
//!         }
//!     }
//!
//! rust: `RecordRequestEvent::request()` is the `e.Request` snapshot and
//!     `RequestContext::find_uploaded_files(field)` is `e.FindUploadedFiles`:
//!     it matches the staged parts by their multipart field (PocketBase's
//!     `Request.MultipartForm.File[field]`) in submission order. The scenario
//!     asserts the descriptors the hook sees *and* that the same files reach the
//!     created record and are served back.
//!
//! deviation: PocketBase returns `http.ErrMissingFile` when the field has no
//!     part; Ferrobase's helper has no error channel and returns an empty list
//!     instead (documented on `RequestContext::find_uploaded_files`). The
//!     scenario asserts the empty list for an unknown field.

use std::sync::{Arc, Mutex};

use ferrobase_core::ChainEvent;
use serde_json::json;

use super::{create_file_collection, post_multipart, start_server};

/// What the record-create hook saw for the `files` field.
#[derive(Debug, Clone)]
struct UploadSeen {
    count: usize,
    fields: Vec<Option<String>>,
    names: Vec<String>,
    sizes: Vec<u64>,
    missing_count: usize,
    method: String,
    path: String,
}

// id: files-005
#[tokio::test]
async fn files_005_find_uploaded_files_returns_the_staged_multipart_parts() {
    let seen: Arc<Mutex<Option<UploadSeen>>> = Arc::default();
    let log = Arc::clone(&seen);
    let app = crate::boot_with(move |hooks| {
        hooks.on_record_create_request.bind(move |event| {
            let log = Arc::clone(&log);
            Box::pin(async move {
                // PocketBase's `e.Request` snapshot: the multipart form was
                // parsed before the hook so `FindUploadedFiles` works here.
                let Some(request) = event.request() else {
                    return Err(ferrobase_core::Error::Hook(
                        "the record create request carries no request snapshot".to_owned(),
                    ));
                };
                let files = request.find_uploaded_files("files");
                *log.lock().expect("upload log") = Some(UploadSeen {
                    count: files.len(),
                    fields: files.iter().map(|file| file.field.clone()).collect(),
                    names: files.iter().map(|file| file.name.clone()).collect(),
                    sizes: files.iter().map(|file| file.size).collect(),
                    missing_count: request.find_uploaded_files("does_not_exist").len(),
                    method: request.method().to_owned(),
                    path: request.path().to_owned(),
                });
                event.next().await
            })
        });
    })
    .await;

    create_file_collection(&app, "albums").await;
    let server = start_server(&app).await;

    let reply = post_multipart(
        &server,
        "/api/collections/albums/records",
        "files-005-boundary",
        &[("title", "summer")],
        &[
            ("files", "first.txt", b"first file\n"),
            ("files", "second.txt", b"second file\n"),
        ],
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    let created = reply.json();
    let record_id = created["id"].as_str().expect("record id");
    let stored = created["files"]
        .as_array()
        .expect("the created record carries the files");
    assert_eq!(stored.len(), 2);
    assert!(
        stored[0]
            .as_str()
            .is_some_and(|name| name.starts_with("first_")),
        "the stored names randomize but keep the submitted stem: {stored:?}"
    );
    assert!(
        stored[1]
            .as_str()
            .is_some_and(|name| name.starts_with("second_")),
        "{stored:?}"
    );

    let seen = seen
        .lock()
        .expect("upload log")
        .clone()
        .expect("the create hook fired");
    assert_eq!(seen.count, 2, "both parts of the field are returned");
    assert_eq!(
        seen.fields,
        vec![Some("files".to_owned()), Some("files".to_owned())]
    );
    assert!(
        seen.names[0].starts_with("first_") && seen.names[0].ends_with(".txt"),
        "the descriptor carries the normalized submitted name: {:?}",
        seen.names
    );
    assert!(
        seen.names[1].starts_with("second_") && seen.names[1].ends_with(".txt"),
        "{:?}",
        seen.names
    );
    assert_eq!(seen.sizes, vec![11, 12], "size is the staged byte length");
    assert_eq!(
        seen.missing_count, 0,
        "an unknown field answers an empty list (deviation: no ErrMissingFile)"
    );
    assert_eq!(seen.method, "POST");
    assert_eq!(seen.path, "/api/collections/albums/records");

    // The files the hook saw are the ones the record stores and serves.
    let first = stored[0].as_str().expect("file name");
    let reply = server
        .request(
            http::Method::GET,
            &format!("/api/files/albums/{record_id}/{first}"),
            None,
            http::HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "download: {}", reply.text());
    assert_eq!(reply.body, b"first file\n");

    // And the files field on the record carries exactly the two uploads.
    let reply = server
        .request(
            http::Method::GET,
            &format!("/api/collections/albums/records/{record_id}"),
            None,
            http::HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "view response: {}", reply.text());
    assert_eq!(reply.json()["files"], json!(stored));

    server.shutdown().await;
}
