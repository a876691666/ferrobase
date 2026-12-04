// id: spec-platform-files-004
// pb_ref: ?thumb=WxH lazy thumbnail generation with fallback — apis/file.go:198
// design intent: `?thumb=` serves a lazily generated representation. The size
// must be `100x100` (the PocketBase default) or configured on the file field;
// unsupported sizes and non-image sources fall back to the original bytes
// instead of a 404, and thumbnail generation is single-flighted behind a
// bounded worker gate so a burst of identical requests is safe.
//
// 场景摘要：Upload a 400x300 JPEG; GET `?thumb=100x100` → 200, body decodes as
// 100x100 JPEG, filename prefix `100x100_`; GET `?thumb=999x999` → 200 original
// bytes; GET `?thumb=100x100` on a PDF → 200 original; 10 concurrent thumb
// requests all succeed.

use http::{HeaderMap, Method};
use serde_json::json;

use super::{
    JPEG_400X300, create_uploads_collection, jpeg_dimensions, start_server, upload_record,
};

/// A minimal PDF: enough for `mimetype` detection, never a decodable image.
const PDF_BYTES: &[u8] =
    b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog >>\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF\n";

// id: spec-platform-files-004
#[tokio::test]
async fn spec_files_009_thumb_serves_configured_sizes_and_falls_back_to_the_original() {
    let app = crate::boot().await;
    let collection = create_uploads_collection(
        &app,
        "shots",
        ferrobase_schema::Field::file("photo", 0)
            .with_option("thumbs", json!(["100x100t", "100x100f"])),
    )
    .await;
    let server = start_server(&app).await;

    let reply = upload_record(
        &server,
        "shots",
        &[("title", "sunset")],
        "photo",
        "sunset.jpg",
        JPEG_400X300,
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "upload response: {}", reply.text());
    let created = reply.json();
    let record_id = created["id"].as_str().expect("record id");
    let filename = created["photo"].as_str().expect("stored filename");
    let path = format!("/api/files/shots/{record_id}/{filename}");
    assert_eq!(jpeg_dimensions(JPEG_400X300), Some((400, 300)));

    // 1. The default size generates a 100x100 JPEG and serves it under the
    //    `100x100_` representation name.
    let reply = server
        .request(
            Method::GET,
            &format!("{path}?thumb=100x100"),
            None,
            HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "thumb response: {}", reply.text());
    assert_eq!(reply.header("content-type"), Some("image/jpeg"));
    assert_eq!(jpeg_dimensions(&reply.body), Some((100, 100)));
    assert_eq!(
        reply.header("content-disposition"),
        Some(format!("inline; filename=\"100x100_{filename}\"").as_str())
    );
    assert!(
        app.data_dir()
            .join("storage")
            .join(&collection.id)
            .join(record_id)
            .join(format!("thumbs_{filename}"))
            .join(format!("100x100_{filename}"))
            .exists(),
        "the generated thumbnail is stored under thumbs_<filename>/"
    );

    // 2. A size that is not servable falls back to the original bytes.
    let reply = server
        .request(
            Method::GET,
            &format!("{path}?thumb=999x999"),
            None,
            HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "fallback response: {}", reply.text());
    assert_eq!(reply.body, JPEG_400X300);
    assert_eq!(jpeg_dimensions(&reply.body), Some((400, 300)));

    // 3. A configured crop/fit anchor is honored.
    let reply = server
        .request(
            Method::GET,
            &format!("{path}?thumb=100x100t"),
            None,
            HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "top-crop response: {}", reply.text());
    assert_eq!(
        jpeg_dimensions(&reply.body),
        Some((100, 100)),
        "100x100t crops to the requested viewbox"
    );
    let reply = server
        .request(
            Method::GET,
            &format!("{path}?thumb=100x100f"),
            None,
            HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "fit response: {}", reply.text());
    assert_eq!(
        jpeg_dimensions(&reply.body),
        Some((100, 75)),
        "100x100f fits the 400x300 source inside the viewbox"
    );

    // 4. A non-image source ignores the thumb and streams the original bytes.
    let reply = upload_record(
        &server,
        "shots",
        &[("title", "document")],
        "photo",
        "document.pdf",
        PDF_BYTES,
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "upload response: {}", reply.text());
    let created = reply.json();
    let pdf_record = created["id"].as_str().expect("record id");
    let pdf_name = created["photo"].as_str().expect("stored filename");
    let reply = server
        .request(
            Method::GET,
            &format!("/api/files/shots/{pdf_record}/{pdf_name}?thumb=100x100"),
            None,
            HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "pdf fallback: {}", reply.text());
    assert_eq!(reply.body, PDF_BYTES);
    assert_eq!(reply.header("content-type"), Some("application/pdf"));

    // 5. A burst of identical thumbnail requests is coalesced behind the worker
    //    gate; every one succeeds with the same representation.
    let base_url = server.base_url().to_owned();
    let thumb_path = format!("{path}?thumb=100x100");
    let mut tasks = Vec::new();
    for _ in 0..10 {
        let base_url = base_url.clone();
        let thumb_path = thumb_path.clone();
        tasks.push(tokio::spawn(async move {
            ferrobase_testkit::request(&base_url, Method::GET, &thumb_path, None, HeaderMap::new())
                .await
        }));
    }
    for task in tasks {
        let reply = task.await.expect("the concurrent thumb request completed");
        assert_eq!(reply.status, 200, "concurrent thumb: {}", reply.text());
        assert_eq!(jpeg_dimensions(&reply.body), Some((100, 100)));
    }

    server.shutdown().await;
}
