// id: spec-file-003
// pb_ref: OnFileDownloadRequest — apis/file.go:207 (PocketBase v0.42.3)
// design intent: when `?thumb=` cannot be served (unsupported size, non-image
// source, decoder failure) PocketBase first resets `ServedName`/`ServedPath` to
// the original file and records `ThumbError` (`apis/file.go:190`, `:198-200`),
// then fires `OnFileDownloadRequest`. The extension can therefore observe that
// the thumbnail failed and answer with the original bytes instead of a 404.
// A successful generation leaves `ThumbError` empty and points
// `ServedPath`/`ServedName` at `<thumbs_<filename>>/<size>_<filename>`.
//
// 场景摘要：请求不支持的 thumb 尺寸（`?thumb=999x999`）断言 200 且返回原图
// 字节、hook 里 `thumb_error` 为 PB 文案、`served_path` 指回原文件；合法尺寸
// 断言 `thumb_error` 为空且 `served_path`/`served_name` 指向缩略图；再上传一个
// 无法解码的 JPEG 断言解码失败也会填 `thumb_error` 并回退原图。

use std::sync::{Arc, Mutex};

use ferrobase_core::ChainEvent;
use http::{HeaderMap, Method};

use super::{
    CORRUPT_JPEG, JPEG_400X300, create_file_collection, jpeg_dimensions, start_server,
    upload_record,
};

/// The representation the hook observed, before calling `next()`.
#[derive(Debug, Clone)]
struct Seen {
    filename: String,
    served_path: Option<String>,
    served_name: Option<String>,
    thumb_error: Option<String>,
}

// id: spec-file-003
#[tokio::test]
async fn spec_files_003_download_hook_observes_the_thumbnail_failure() {
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let log = Arc::clone(&seen);
    let app = crate::boot_with(move |hooks| {
        hooks.on_file_download.bind(move |event| {
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().expect("download hook log").push(Seen {
                    filename: event.file.filename.clone(),
                    served_path: event.served_path.clone(),
                    served_name: event.served_name.clone(),
                    thumb_error: event.thumb_error.clone(),
                });
                event.next().await
            })
        });
    })
    .await;

    let collection = create_file_collection(&app, "photos").await;
    let server = start_server(&app).await;

    let reply = upload_record(
        &server,
        "photos",
        &[("title", "sunset")],
        "files",
        "sunset.jpg",
        JPEG_400X300,
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "upload response: {}", reply.text());
    let created = reply.json();
    let record_id = created["id"].as_str().expect("record id");
    let filename = created["files"][0]
        .as_str()
        .expect("the record stored the upload");
    let path = format!("/api/files/photos/{record_id}/{filename}");
    let original_key = format!("{}/{record_id}/{filename}", collection.id);
    let thumb_dir = app
        .data_dir()
        .join("storage")
        .join(&collection.id)
        .join(record_id)
        .join(format!("thumbs_{filename}"));

    // 1. An unservable size falls back to the original representation: the hook
    //    sees the fallback `ServedPath`/`ServedName` and PB's `ThumbError`, and
    //    nothing is stored under a `999x999_` name.
    let reply = server
        .request(
            Method::GET,
            &format!("{path}?thumb=999x999"),
            None,
            HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "fallback response: {}", reply.text());
    assert_eq!(
        reply.body, JPEG_400X300,
        "an unsupported thumb size serves the original bytes (no 404)"
    );
    assert_eq!(reply.header("content-type"), Some("image/jpeg"));
    assert_eq!(
        reply.header("content-disposition"),
        Some(format!("inline; filename=\"{filename}\"").as_str())
    );
    assert!(!thumb_dir.exists(), "no thumbnail was generated");

    let events = seen.lock().expect("download hook log").clone();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].filename, filename);
    assert_eq!(
        events[0].served_path.as_deref(),
        Some(original_key.as_str()),
        "the fallback resets ServedPath to the original file"
    );
    assert_eq!(
        events[0].served_name.as_deref(),
        Some(filename),
        "the fallback resets ServedName to the original filename"
    );
    assert_eq!(
        events[0].thumb_error.as_deref(),
        Some("the thumb size \"999x999\" or the original file format are not supported"),
        "PocketBase records why the requested thumbnail was not served"
    );

    // 2. A supported size generates `100x100_<filename>`, which the hook sees
    //    as the served key/name and the response streams back.
    let reply = server
        .request(
            Method::GET,
            &format!("{path}?thumb=100x100"),
            None,
            HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "thumb response: {}", reply.text());
    assert_ne!(reply.body, JPEG_400X300);
    assert_eq!(
        jpeg_dimensions(&reply.body),
        Some((100, 100)),
        "the lazily generated thumbnail is 100x100"
    );
    assert_eq!(reply.header("content-type"), Some("image/jpeg"));
    assert_eq!(
        reply.header("content-disposition"),
        Some(format!("inline; filename=\"100x100_{filename}\"").as_str())
    );
    assert!(
        thumb_dir.join(format!("100x100_{filename}")).exists(),
        "the generated thumbnail is stored under thumbs_<filename>/"
    );

    let events = seen.lock().expect("download hook log").clone();
    assert_eq!(events.len(), 2);
    assert_eq!(
        events[1].served_path.as_deref(),
        Some(
            format!(
                "{}/{record_id}/thumbs_{filename}/100x100_{filename}",
                collection.id
            )
            .as_str()
        ),
        "a successful thumbnail points ServedPath at the stored representation"
    );
    assert_eq!(
        events[1].served_name.as_deref(),
        Some(format!("100x100_{filename}").as_str()),
        "a successful thumbnail points ServedName at <size>_<filename>"
    );
    assert!(
        events[1].thumb_error.is_none(),
        "a successful thumbnail clears the fallback signal"
    );
    assert!(
        !thumb_dir
            .read_dir()
            .expect("thumbnail directory")
            .any(|entry| entry
                .expect("thumbnail entry")
                .file_name()
                .to_string_lossy()
                .starts_with("999x999_")),
        "the unsupported size never produced a stored thumbnail"
    );

    // 3. A decoder failure (a JPEG header with truncated pixel data) is also a
    //    `ThumbError`; the request still answers the original bytes.
    let reply = upload_record(
        &server,
        "photos",
        &[("title", "broken")],
        "files",
        "broken.jpg",
        CORRUPT_JPEG,
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "corrupt upload: {}", reply.text());
    let created = reply.json();
    let broken_record_id = created["id"].as_str().expect("corrupt record id");
    let broken_filename = created["files"][0]
        .as_str()
        .expect("the corrupt upload was stored");
    let reply = server
        .request(
            Method::GET,
            &format!("/api/files/photos/{broken_record_id}/{broken_filename}?thumb=100x100"),
            None,
            HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "corrupt thumb: {}", reply.text());
    assert_eq!(
        reply.body, CORRUPT_JPEG,
        "a decoder failure falls back to the original bytes"
    );

    let events = seen.lock().expect("download hook log").clone();
    assert_eq!(events.len(), 3, "one trigger for the failed generation");
    assert_eq!(
        events[2].served_path.as_deref(),
        Some(format!("{}/{broken_record_id}/{broken_filename}", collection.id).as_str()),
        "a decoder failure resets ServedPath to the original file"
    );
    assert_eq!(events[2].served_name.as_deref(), Some(broken_filename));
    assert!(
        events[2]
            .thumb_error
            .as_deref()
            .is_some_and(|error| !error.is_empty()),
        "a decoder failure fills ThumbError: {:?}",
        events[2].thumb_error
    );

    server.shutdown().await;
}
