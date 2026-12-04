// id: spec-platform-files-005
// pb_ref: Missing/invalid file and Range support — tools/filesystem/filesystem.go:562
// design intent: unknown collection/record/filename answers PocketBase's generic
// 404 envelope, never a leaked filesystem error. A valid file supports byte
// ranges (`206` + `Content-Range`) and `HEAD` (full metadata, no body), matching
// Go's `http.ServeContent` semantics.
//
// 场景摘要：GET a nonexistent file → 404 envelope; GET with `Range: bytes=0-3`
// → 206, Content-Range `bytes 0-3/<size>`, 4 bytes; HEAD → 200 with
// Content-Length and no body.

use http::{HeaderMap, HeaderValue, Method, header};

use super::{assert_envelope, create_file_collection, start_server, upload_record};

// id: spec-platform-files-005
#[tokio::test]
async fn spec_files_010_missing_files_are_404_and_ranges_match_serve_content() {
    let app = crate::boot().await;
    create_file_collection(&app, "documents").await;
    let server = start_server(&app).await;

    const BODY: &[u8] = b"0123456789abcdef";
    let reply = upload_record(
        &server,
        "documents",
        &[("title", "notes")],
        "files",
        "notes.txt",
        BODY,
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "upload response: {}", reply.text());
    let created = reply.json();
    let record_id = created["id"].as_str().expect("record id");
    let filename = created["files"][0].as_str().expect("stored filename");
    let path = format!("/api/files/documents/{record_id}/{filename}");

    // 1. Unknown collection / record / filename are all the standard envelope.
    let reply = server
        .request(
            Method::GET,
            "/api/files/nope/rec_0000000000000/missing.txt",
            None,
            HeaderMap::new(),
        )
        .await;
    assert_envelope(&reply, 404, "Missing or invalid collection context.");

    let reply = server
        .request(
            Method::GET,
            &format!("/api/files/documents/rec_0000000000000/{filename}"),
            None,
            HeaderMap::new(),
        )
        .await;
    assert_envelope(&reply, 404, "The requested resource wasn't found.");

    let reply = server
        .request(
            Method::GET,
            &format!("/api/files/documents/{record_id}/not_stored.txt"),
            None,
            HeaderMap::new(),
        )
        .await;
    assert_envelope(&reply, 404, "The requested resource wasn't found.");

    // 2. A byte range answers Go's 206 shape.
    let mut headers = HeaderMap::new();
    headers.insert(header::RANGE, HeaderValue::from_static("bytes=0-3"));
    let reply = server.request(Method::GET, &path, None, headers).await;
    assert_eq!(reply.status, 206, "range response: {}", reply.text());
    assert_eq!(
        reply.header("content-range"),
        Some("bytes 0-3/16".to_string().as_str())
    );
    assert_eq!(reply.header("content-length"), Some("4"));
    assert_eq!(reply.header("accept-ranges"), Some("bytes"));
    assert_eq!(reply.body, b"0123");

    // 3. HEAD carries the full metadata and no body.
    let reply = server
        .request(Method::HEAD, &path, None, HeaderMap::new())
        .await;
    assert_eq!(reply.status, 200, "head response: {}", reply.text());
    assert_eq!(reply.header("content-length"), Some("16"));
    assert_eq!(
        reply.header("content-type"),
        Some("text/plain; charset=utf-8")
    );
    assert!(reply.body.is_empty());

    server.shutdown().await;
}
