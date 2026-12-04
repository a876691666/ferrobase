// id: spec-platform-files-002
// pb_ref: GET /api/files/{collection}/{record}/{filename} — apis/file.go:85
// design intent: stored files are served through Go's `http.ServeContent`, so
// the response carries an exact `Content-Type`, a `Content-Disposition`
// (`inline` for the safe image/media/document types, `attachment` otherwise), a
// 30-day `Cache-Control` with one-day background revalidation, a sandbox CSP,
// and no `X-Frame-Options`.
//
// 场景摘要：GET an uploaded PNG → 200, `Content-Type: image/png`,
// `Content-Disposition: inline; filename="..."`,
// `Cache-Control: max-age=2592000, stale-while-revalidate=86400`, CSP sandbox,
// body bytes equal the upload; a text upload stays `attachment`.

use http::{HeaderMap, Method};

use super::{PNG_8X8, create_file_collection, start_server, upload_record};

const SERVED_CACHE_CONTROL: &str = "max-age=2592000, stale-while-revalidate=86400";
const SERVED_CSP: &str = "default-src 'none'; media-src 'self'; style-src 'unsafe-inline'; sandbox";

// id: spec-platform-files-002
#[tokio::test]
async fn spec_files_007_stored_files_carry_go_serve_content_headers() {
    let app = crate::boot().await;
    create_file_collection(&app, "gallery").await;
    let server = start_server(&app).await;

    let reply = upload_record(
        &server,
        "gallery",
        &[("title", "photo")],
        "files",
        "photo.png",
        PNG_8X8,
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "upload response: {}", reply.text());
    let created = reply.json();
    let record_id = created["id"].as_str().expect("record id");
    let filename = created["files"][0].as_str().expect("stored filename");
    let path = format!("/api/files/gallery/{record_id}/{filename}");

    let reply = server
        .request(Method::GET, &path, None, HeaderMap::new())
        .await;
    assert_eq!(reply.status, 200, "download response: {}", reply.text());
    assert_eq!(reply.header("content-type"), Some("image/png"));
    assert_eq!(
        reply.header("content-disposition"),
        Some(format!("inline; filename=\"{filename}\"").as_str())
    );
    assert_eq!(reply.header("cache-control"), Some(SERVED_CACHE_CONTROL));
    assert_eq!(reply.header("content-security-policy"), Some(SERVED_CSP));
    assert_eq!(
        reply.header("x-frame-options"),
        None,
        "a served file must not carry the global X-Frame-Options header"
    );
    assert_eq!(
        reply.header("content-length"),
        Some(PNG_8X8.len().to_string().as_str())
    );
    assert_eq!(reply.header("accept-ranges"), Some("bytes"));
    assert_eq!(reply.body, PNG_8X8, "the exact uploaded bytes are served");

    // A non-inline type keeps the attachment disposition.
    let reply = upload_record(
        &server,
        "gallery",
        &[("title", "notes")],
        "files",
        "notes.txt",
        b"hello corpus\n",
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "upload response: {}", reply.text());
    let created = reply.json();
    let text_record = created["id"].as_str().expect("record id");
    let text_name = created["files"][0].as_str().expect("stored filename");
    let reply = server
        .request(
            Method::GET,
            &format!("/api/files/gallery/{text_record}/{text_name}"),
            None,
            HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "download response: {}", reply.text());
    assert_eq!(
        reply.header("content-type"),
        Some("text/plain; charset=utf-8")
    );
    assert_eq!(
        reply.header("content-disposition"),
        Some(format!("attachment; filename=\"{text_name}\"").as_str())
    );
    assert_eq!(reply.body, b"hello corpus\n");

    server.shutdown().await;
}
