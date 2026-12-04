//! files-006 — redirect a file download to an S3 signed URL.
//!
//! source: pocketonehq/pocketone
//!         https://github.com/pocketonehq/pocketone/blob/66e478fac0cc847d05b7ba9c0d5144f033e88096/ext/s3redirect/s3redirect.go#L118-L132
//!         (MIT, 66e478fac0cc847d05b7ba9c0d5144f033e88096)
//!         api_generation: v0.23+
//! go: the extension binds `OnFileDownloadRequest` at a late priority and
//!     answers the request with a redirect instead of the file bytes:
//!
//!     app.OnFileDownloadRequest().Bind(&hook.Handler[*core.FileDownloadRequestEvent]{
//!         Id: HookID,
//!         // run last, after the app's own handlers (JS or Go) had their chance
//!         // to change headers or the served file
//!         Priority: 1000,
//!         Func: func(e *core.FileDownloadRequestEvent) error {
//!             return p.handle(e, ttl)
//!         },
//!     })
//!
//! rust: `on_file_download` exposes the same response slot through
//!     `HookResponseExt` (`e.Redirect` → `set_redirect`). A stored response wins
//!     over the chain's terminal `fsys.Serve` default, so the client sees the
//!     `302` and no file bytes, even though Ferrobase's download handler would
//!     otherwise stream the object. The scenario also pins the other two
//!     short-circuits: a handler that returns without `next()` and without a
//!     response answers the empty `200 OK` (PocketBase's "wrote nothing, called
//!     nothing" case), while a handler that calls `next()` still gets the file.
//!
//! boundary: no S3 presigner is reachable from this package, so the signed URL
//!     is a stand-in string; the observable contract is the redirect response
//!     replacing the default file stream.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

use ferrobase_api::HookResponseExt;
use ferrobase_core::ChainEvent;
use http::{HeaderMap, StatusCode};

use super::{PNG_8X8, create_file_collection, start_server, upload_record};

/// What the hook does for the next download request.
const STREAM: u8 = 0;
const REDIRECT: u8 = 1;
const SKIP: u8 = 2;

// id: files-006
#[tokio::test]
async fn files_006_download_hook_redirect_short_circuits_the_file_stream() {
    let mode = Arc::new(AtomicU8::new(STREAM));
    let fired = Arc::new(AtomicUsize::new(0));
    let mode_slot = Arc::clone(&mode);
    let fire_count = Arc::clone(&fired);
    let app = crate::boot_with(move |hooks| {
        hooks.on_file_download.bind(move |event| {
            let mode = Arc::clone(&mode_slot);
            let fire_count = Arc::clone(&fire_count);
            Box::pin(async move {
                fire_count.fetch_add(1, Ordering::SeqCst);
                match mode.load(Ordering::SeqCst) {
                    REDIRECT => {
                        // `e.Redirect(302, presigned)`; the s3redirect extension
                        // returns right after writing the response, so the
                        // default `fsys.Serve` never runs.
                        let presigned = format!(
                            "https://s3.corpus.local/bucket/{}/{}?X-Amz-Signature=deadbeef",
                            event.file.record_id, event.file.filename
                        );
                        event
                            .set_redirect(StatusCode::FOUND, presigned)
                            .expect("the presigned URL is a valid header value");
                        Ok(())
                    }
                    SKIP => {
                        // Nothing written and no `e.Next()`: PocketBase answers
                        // the empty `200 OK`, not the file bytes.
                        Ok(())
                    }
                    _ => event.next().await,
                }
            })
        });
    })
    .await;

    create_file_collection(&app, "clips").await;
    let server = start_server(&app).await;

    let reply = upload_record(
        &server,
        "clips",
        &[("title", "launch")],
        "files",
        "launch.png",
        PNG_8X8,
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "upload response: {}", reply.text());
    let created = reply.json();
    let record_id = created["id"].as_str().expect("record id");
    let filename = created["files"][0]
        .as_str()
        .expect("the record stored the upload");
    let path = format!("/api/files/clips/{record_id}/{filename}");

    // 0. Control: a handler that reaches `next()` lets the default stream run.
    let reply = server
        .request(http::Method::GET, &path, None, HeaderMap::new())
        .await;
    assert_eq!(reply.status, 200, "control response: {}", reply.text());
    assert_eq!(reply.body, PNG_8X8, "the default stream serves the file");

    // 1. The hook's redirect wins over the file stream: status, Location and an
    //    empty body, with no bytes from the stored object.
    mode.store(REDIRECT, Ordering::SeqCst);
    let reply = server
        .request(http::Method::GET, &path, None, HeaderMap::new())
        .await;
    assert_eq!(
        reply.status,
        StatusCode::FOUND.as_u16(),
        "the hook's redirect status wins: {}",
        reply.text()
    );
    assert_eq!(
        reply.header("location"),
        Some(
            format!(
                "https://s3.corpus.local/bucket/{record_id}/{filename}?X-Amz-Signature=deadbeef"
            )
            .as_str()
        )
    );
    assert!(
        reply.body.is_empty(),
        "a redirect carries no file bytes, got {} bytes",
        reply.body.len()
    );
    assert!(
        reply.header("content-disposition").is_none(),
        "the default `ServeContent` headers must not be added after the hook wrote the response"
    );

    // 2. Returning without a response and without `next()` skips the default
    //    stream too: PocketBase answers the derived empty 200.
    mode.store(SKIP, Ordering::SeqCst);
    let reply = server
        .request(http::Method::GET, &path, None, HeaderMap::new())
        .await;
    assert_eq!(reply.status, 200, "skip response: {}", reply.text());
    assert!(
        reply.body.is_empty(),
        "a handler that neither writes nor calls next() serves nothing, got {} bytes",
        reply.body.len()
    );

    assert_eq!(
        fired.load(Ordering::SeqCst),
        3,
        "one hook trigger per download request"
    );

    server.shutdown().await;
}
