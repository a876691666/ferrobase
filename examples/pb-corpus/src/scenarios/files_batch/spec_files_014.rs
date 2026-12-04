// id: spec-platform-filesystem-002
// pb_ref: S3 object store and thumbnail pipeline — tools/filesystem/filesystem.go:620
// design intent: S3 storage mirrors the local key layout behind the same
// object-store trait, so an upload lands at
// `{collectionId}/{recordId}/{filename}` and a thumbnail at
// `thumbs_<filename>/<size>_<filename>`. Thumbnails use the
// `WxH`/`WxHt`/`WxHb`/`WxHf` grammar, the output format follows the source
// type (JPEG stays JPEG, GIF stays GIF), and a corrupt/unsupported image falls
// back to the original bytes.
//
// 场景摘要：S3 mock: PutObject/GetObject/DeleteObject round-trip with the exact
// key; `100x100t` crops from the top and `100x100f` fits; a GIF stays GIF; a
// corrupt JPEG returns an error and the caller serves the original bytes.

use http::{HeaderMap, Method};
use serde_json::json;

use super::{
    CORRUPT_JPEG, GIF_8X8, JPEG_400X300, MockS3, create_uploads_collection, enable_s3,
    gif_dimensions, jpeg_dimensions, start_server, upload_record,
};

// id: spec-platform-filesystem-002
#[tokio::test]
async fn spec_files_014_s3_storage_keeps_the_key_layout_and_thumbnail_pipeline() {
    let mock = MockS3::start().await;
    let app = crate::boot().await;
    enable_s3(&app, mock.endpoint()).await;
    let collection = create_uploads_collection(
        &app,
        "shots",
        ferrobase_schema::Field::file("photo", 0)
            .with_option("thumbs", json!(["100x100t", "100x100f"])),
    )
    .await;
    let server = start_server(&app).await;

    // 1. PutObject: the upload lands at the exact layout key.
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
    let record_id = created["id"].as_str().expect("record id").to_owned();
    let filename = created["photo"]
        .as_str()
        .expect("stored filename")
        .to_owned();
    let key = format!("{}/{record_id}/{filename}", collection.id);
    assert_eq!(
        mock.object(&key).as_deref(),
        Some(JPEG_400X300),
        "the upload is a PutObject at {key}"
    );
    assert_eq!(
        mock.content_type(&key).as_deref(),
        Some("image/jpeg"),
        "S3 stores the detected content type"
    );

    // 2. GetObject: the served bytes and headers come from the object store.
    let path = format!("/api/files/shots/{record_id}/{filename}");
    let reply = server
        .request(Method::GET, &path, None, HeaderMap::new())
        .await;
    assert_eq!(reply.status, 200, "download response: {}", reply.text());
    assert_eq!(reply.body, JPEG_400X300);
    assert_eq!(reply.header("content-type"), Some("image/jpeg"));

    // 3. Thumbnails are written under `thumbs_<filename>/<size>_<filename>` and
    //    the grammar's anchor variants are honored.
    for (size, expected) in [("100x100t", (100, 100)), ("100x100f", (100, 75))] {
        let reply = server
            .request(
                Method::GET,
                &format!("{path}?thumb={size}"),
                None,
                HeaderMap::new(),
            )
            .await;
        assert_eq!(reply.status, 200, "{size} response: {}", reply.text());
        assert_eq!(
            jpeg_dimensions(&reply.body),
            Some(expected),
            "{size} produces the documented viewbox"
        );
        let thumb_key = format!(
            "{}/{record_id}/thumbs_{filename}/{size}_{filename}",
            collection.id
        );
        assert!(
            mock.object(&thumb_key).is_some(),
            "{size} is a PutObject at {thumb_key}: {:?}",
            mock.keys()
        );
        assert_eq!(
            mock.content_type(&thumb_key).as_deref(),
            Some("image/jpeg"),
            "a JPEG source keeps the JPEG output format"
        );
    }

    // 4. A GIF source keeps the GIF output format.
    let reply = upload_record(
        &server,
        "shots",
        &[("title", "animated")],
        "photo",
        "tiny.gif",
        GIF_8X8,
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "gif upload: {}", reply.text());
    let created = reply.json();
    let gif_record = created["id"].as_str().expect("record id").to_owned();
    let gif_name = created["photo"]
        .as_str()
        .expect("stored filename")
        .to_owned();
    let gif_path = format!("/api/files/shots/{gif_record}/{gif_name}");
    let reply = server
        .request(
            Method::GET,
            &format!("{gif_path}?thumb=100x100"),
            None,
            HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "gif thumb: {}", reply.text());
    assert_eq!(reply.header("content-type"), Some("image/gif"));
    assert!(reply.body.starts_with(b"GIF8"), "the thumbnail stays a GIF");
    assert_eq!(gif_dimensions(&reply.body), Some((100, 100)));
    let gif_thumb_key = format!(
        "{}/{gif_record}/thumbs_{gif_name}/100x100_{gif_name}",
        collection.id
    );
    assert_eq!(
        mock.content_type(&gif_thumb_key).as_deref(),
        Some("image/gif"),
        "the object metadata records the GIF type"
    );

    // 5. A corrupt JPEG fails thumbnail generation and the handler serves the
    //    original object bytes instead of a 404.
    let reply = upload_record(
        &server,
        "shots",
        &[("title", "broken")],
        "photo",
        "broken.jpg",
        CORRUPT_JPEG,
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "corrupt upload: {}", reply.text());
    let created = reply.json();
    let broken_record = created["id"].as_str().expect("record id").to_owned();
    let broken_name = created["photo"]
        .as_str()
        .expect("stored filename")
        .to_owned();
    let reply = server
        .request(
            Method::GET,
            &format!("/api/files/shots/{broken_record}/{broken_name}?thumb=100x100"),
            None,
            HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "corrupt fallback: {}", reply.text());
    assert_eq!(
        reply.body, CORRUPT_JPEG,
        "an undecodable image falls back to the original bytes"
    );
    assert!(
        mock.keys()
            .iter()
            .all(|key| !key.starts_with(&format!("{}/{broken_record}/thumbs_", collection.id))),
        "no thumbnail object was stored for the corrupt image"
    );

    // 6. DeleteObject: deleting the record removes its whole object prefix,
    //    thumbnails included.
    let reply = server
        .request(
            Method::DELETE,
            &format!("/api/collections/shots/records/{record_id}"),
            None,
            HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 204, "delete response: {}", reply.text());
    let prefix = format!("{}/{record_id}/", collection.id);
    assert!(
        mock.keys().iter().all(|key| !key.starts_with(&prefix)),
        "the record prefix and its thumbnails are deleted: {:?}",
        mock.keys()
    );

    server.shutdown().await;
}
