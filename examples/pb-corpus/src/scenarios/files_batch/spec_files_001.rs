// id: spec-file-001
// id: files-002 (served_path/served_name rewrite)
// pb_ref: OnFileDownloadRequest — apis/file.go:207 (PocketBase v0.42.3)
// design intent: every stored-file download fires `OnFileDownloadRequest`
// before PocketBase writes the bytes. The event exposes the resolved
// collection/record/file plus `ServedPath`/`ServedName` (the representation
// actually served: a thumbnail key/name for `?thumb=`, the requested file
// otherwise), so an extension can observe which representation was selected,
// replace `ServedPath`/`ServedName` to serve another file or rename the
// download, mutate response headers, or reject the download by returning an
// error. PocketBase passes the mutable fields straight into
// `fsys.Serve(e.ServedPath, e.ServedName)` after the hook (`apis/file.go:209`),
// so a rewrite is what the client receives.
//
// 场景摘要：绑 OnFileDownloadRequest 记录 `served_path`/`served_name`；先断言
// 普通下载的默认值，再把 `served_name` 改成 "x.png" 断言响应
// `Content-Disposition` 实际用新文件名，再把 `served_path` 指向同一 record 的
// 第二个对象断言响应字节换成新对象的字节（文件名也换成 "x.txt"）。另断言
// `?thumb=100x100` 时 hook 看到带 `100x100_` 前缀的 served_name/缩略图 key，
// 以及 hook 返回错误时下载被 400 拒绝。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::FileEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};

use super::boot_with_app;
use super::{PNG_8X8, assert_envelope, create_file_collection, post_multipart, start_server};

/// The `ServedPath`/`ServedName` rewrite the hook applies to one request.
#[derive(Debug, Clone, Default)]
struct Rewrite {
    served_path: Option<String>,
    served_name: Option<String>,
}

/// What the download hook observed for one request (before any rewrite).
#[derive(Debug, Clone)]
struct Seen {
    collection: String,
    record_id: String,
    field: String,
    filename: String,
    served_path: Option<String>,
    served_name: Option<String>,
    thumb_error: Option<String>,
    had_token: bool,
}

// id: spec-file-001
// id: files-002 (served_path/served_name rewrite)
/// Logs the resolved download defaults and rewrites/denies the response.
struct DownloadHook {
    log: Arc<Mutex<Vec<Seen>>>,
    rewrite: Arc<Mutex<Rewrite>>,
    reject: Arc<AtomicBool>,
}

#[ferrobase_hook_derive::hook(module = "files", FileDownload, tags = ["download"])]
impl Hook<FileEvent> for DownloadHook {
    async fn call(&self, ctx: &mut Ctx<'_, FileEvent>) -> Result<(), Error> {
        let event = ctx.event_mut();
        // Record the defaults PocketBase resolves *before* the hook.
        self.log.lock().expect("download hook log").push(Seen {
            collection: event.file.collection_name.clone(),
            record_id: event.file.record_id.clone(),
            field: event.file.field.clone(),
            filename: event.file.filename.clone(),
            served_path: event.served_path.clone(),
            served_name: event.served_name.clone(),
            thumb_error: event.thumb_error.clone(),
            had_token: event.token.is_some(),
        });
        // PocketBase's `ServedPath`/`ServedName` are mutable fields.
        let rewrite = self.rewrite.lock().expect("download rewrite").clone();
        if let Some(path) = rewrite.served_path {
            event.served_path = Some(path);
        }
        if let Some(name) = rewrite.served_name {
            event.served_name = Some(name);
        }
        if self.reject.load(Ordering::SeqCst) {
            return Err(Error::Hook("download rejected by the extension".to_owned()));
        }
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_files_001_download_hook_reroutes_the_served_path_and_name() {
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let rewrite: Arc<Mutex<Rewrite>> = Arc::default();
    let reject = Arc::new(AtomicBool::new(false));
    let (hook_seen, hook_rewrite, hook_reject) =
        (Arc::clone(&seen), Arc::clone(&rewrite), Arc::clone(&reject));
    let app = boot_with_app(move |app| {
        download_hook_with_instance_file_download(
            app.hooks_mut(),
            DownloadHook {
                log: hook_seen,
                rewrite: hook_rewrite,
                reject: hook_reject,
            },
        );
    })
    .await;

    let collection = create_file_collection(&app, "media").await;
    let server = start_server(&app).await;

    // One record with two stored objects: the requested file and a reroute
    // target with distinct bytes.
    let rerouted_body = b"rerouted body\n";
    let reply = post_multipart(
        &server,
        "/api/collections/media/records",
        "pb-corpus-files-001",
        &[("title", "photo")],
        &[
            ("files", "photo.png", PNG_8X8),
            ("files", "notes.txt", rerouted_body),
        ],
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "upload response: {}", reply.text());
    let created = reply.json();
    let record_id = created["id"].as_str().expect("record id");
    let stored = created["files"]
        .as_array()
        .expect("the record stored both uploads");
    assert_eq!(stored.len(), 2);
    let filename = stored[0].as_str().expect("the first stored file");
    let rerouted_name = stored[1].as_str().expect("the second stored file");
    assert!(
        filename.starts_with("photo_") && rerouted_name.starts_with("notes_"),
        "the upload order is preserved: {stored:?}"
    );
    let path = format!("/api/files/media/{record_id}/{filename}");
    let original_key = format!("{}/{record_id}/{filename}", collection.id);
    let rerouted_key = format!("{}/{record_id}/{rerouted_name}", collection.id);

    // 1. A plain download: the hook fires once with the resolved representation,
    //    and the response streams the original bytes with PocketBase's headers.
    let reply = server
        .request(http::Method::GET, &path, None, http::HeaderMap::new())
        .await;
    reply
        .assert_ok()
        .assert_header("content-type", "image/png")
        .assert_header(
            "cache-control",
            "max-age=2592000, stale-while-revalidate=86400",
        );
    assert_eq!(reply.body, PNG_8X8, "the original bytes are served");
    assert_eq!(
        reply.header("content-disposition"),
        Some(format!("inline; filename=\"{filename}\"").as_str()),
        "no rewrite: ServedName is the requested filename"
    );
    assert!(
        reply.header("content-security-policy").is_some(),
        "stored files carry the sandbox CSP"
    );
    assert_eq!(
        reply.header("x-frame-options"),
        None,
        "PocketBase removes X-Frame-Options once a file is served"
    );

    let events = seen.lock().expect("download hook log").clone();
    assert_eq!(events.len(), 1, "one hook trigger per served request");
    assert_eq!(events[0].collection, collection.name);
    assert_eq!(events[0].record_id, record_id);
    assert_eq!(events[0].field, "files", "the addressed file field");
    assert_eq!(events[0].filename, filename);
    assert_eq!(
        events[0].served_path.as_deref(),
        Some(original_key.as_str()),
        "ServedPath is the storage key of the requested representation"
    );
    assert_eq!(
        events[0].served_name.as_deref(),
        Some(filename),
        "no thumb requested: ServedName is the requested filename"
    );
    assert!(events[0].thumb_error.is_none());
    assert!(!events[0].had_token);

    // 2. Rewriting `ServedName` renames the download: the response uses the
    //    new name (PocketBase's `fsys.Serve(..., e.ServedName)`).
    *rewrite.lock().expect("download rewrite") = Rewrite {
        served_path: None,
        served_name: Some("x.png".to_owned()),
    };
    let reply = server
        .request(http::Method::GET, &path, None, http::HeaderMap::new())
        .await;
    // A rename does not change the bytes, only the served name.
    reply
        .assert_ok()
        .assert_header("content-disposition", "inline; filename=\"x.png\"");
    assert_eq!(reply.body, PNG_8X8, "a rename does not change the bytes");

    // 3. Rewriting `ServedPath` reroutes the response to another stored object,
    //    and its `ServedName` drives the new Content-Disposition.
    *rewrite.lock().expect("download rewrite") = Rewrite {
        served_path: Some(rerouted_key.clone()),
        served_name: Some("x.txt".to_owned()),
    };
    let reply = server
        .request(http::Method::GET, &path, None, http::HeaderMap::new())
        .await;
    reply
        .assert_ok()
        .assert_header("content-disposition", "attachment; filename=\"x.txt\"");
    assert_eq!(
        reply.body, rerouted_body,
        "the hook's ServedPath selects the served bytes"
    );
    assert!(
        reply
            .header("content-type")
            .is_some_and(|value| value.starts_with("text/plain")),
        "the rerouted object's content type is used: {:?}",
        reply.header("content-type")
    );

    // 4. A thumbnail request: the hook sees the generated representation's key
    //    and name, which is the value PocketBase's `?thumb=` branch resolves.
    *rewrite.lock().expect("download rewrite") = Rewrite::default();
    let reply = server
        .request(
            http::Method::GET,
            &format!("{path}?thumb=100x100"),
            None,
            http::HeaderMap::new(),
        )
        .await;
    reply.assert_ok().assert_header(
        "content-disposition",
        &format!("inline; filename=\"100x100_{filename}\""),
    );
    assert!(
        reply.body != PNG_8X8,
        "a generated thumbnail is a different representation"
    );
    let events = seen.lock().expect("download hook log").clone();
    assert_eq!(events.len(), 4);
    let thumb_key = format!(
        "{}/{record_id}/thumbs_{filename}/100x100_{filename}",
        collection.id
    );
    assert_eq!(
        events[3].served_name.as_deref(),
        Some(format!("100x100_{filename}").as_str()),
        "the hook observes the selected representation name"
    );
    assert_eq!(
        events[3].served_path.as_deref(),
        Some(thumb_key.as_str()),
        "the hook observes the thumbnail storage key"
    );
    assert!(
        events[3].thumb_error.is_none(),
        "a generated thumbnail is not a failure"
    );

    // 5. A handler error rejects the download with PocketBase's generic 400.
    reject.store(true, Ordering::SeqCst);
    let reply = server
        .request(http::Method::GET, &path, None, http::HeaderMap::new())
        .await;
    assert_envelope(
        &reply,
        400,
        "Something went wrong while processing your request.",
    );
    assert_eq!(seen.lock().expect("download hook log").len(), 5);

    server.shutdown().await;
}
