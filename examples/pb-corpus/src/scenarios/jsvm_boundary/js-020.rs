// id: js-020
// source: benallfree/pocketbase-presigned-urls
//         https://github.com/benallfree/pocketbase-presigned-urls/blob/575d3bbec1a788dcb3d8dce52104f1a667f798af/src/index.ts#L47-L70
//         (ISC, 575d3bbec1a788dcb3d8dce52104f1a667f798af)
// go:
//   if (is23Api) {
//     onFileDownloadRequest((e) => {
//       return require(
//         `${__hooks}/pocketbase-presigned-urls.pb`
//       ).HandleFileDownloadRequestV23(e)
//     })
//   } else {
//     onFileDownloadRequest((e) => {
//       return require(
//         `${__hooks}/pocketbase-presigned-urls.pb`
//       ).HandleFileDownloadRequestV22(e)
//     })
//   }
//
//   if (is23Api) {
//     routerUse((e) => {
//       return require(
//         `${__hooks}/pocketbase-presigned-urls.pb`
//       ).HandleHeadersV23(e)
//     })
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: `onFileDownloadRequest` → `hooks.on_file_download`. Inside the hook
// `e.file` (collection/record/file identity) and `e.record` are the same values;
// the presigned redirect is written with `HookResponseExt::set_redirect`
// (`e.Redirect` in PocketBase). PocketBase passes `fsys.Serve(...)` as the
// chain's terminal one-off (`apis/file.go:207-217`), so the redirect's `302`
// status and `Location` header survive and the default body is appended to the
// same response (Go's `net/http` write order: one status line, later writes are
// the body). The client therefore sees the `302` **and** the original file
// bytes.
//
// Deviation: the `routerUse` half (globally adding response headers) has no
// per-extension middleware API in this package (see js-008): the redirect is the
// observable behaviour this row pins. The manifest note ("no redirect slot")
// predates the response-slot support this scenario now exercises.

use std::sync::{Arc, Mutex};

use ferrobase_api::HookResponseExt;

use super::*;

/// Media collection used by this row.
const MEDIA: &str = "media";
/// The record that owns the fixture file.
const RECORD: &str = "recjs020";

#[tokio::test]
async fn js_020_file_download_hook_redirects_to_a_presigned_url() {
    let seen: Arc<Mutex<Vec<(String, String, String)>>> = Arc::default();
    let sink = Arc::clone(&seen);
    let app = boot_with(move |hooks| {
        hooks.on_file_download.bind(move |event| {
            let sink = Arc::clone(&sink);
            let file = event.file.clone();
            let presigned = format!(
                "https://cdn.corpus.local/{}/{}/{}?signature=abc123",
                file.collection_name, file.record_id, file.filename
            );
            // `e.Redirect(302, presigned)`
            event
                .set_redirect(StatusCode::FOUND, presigned)
                .expect("the presigned URL is a valid header value");
            Box::pin(async move {
                sink.lock().expect("download log").push((
                    file.collection_name.clone(),
                    file.record_id.clone(),
                    file.filename.clone(),
                ));
                event.next().await
            })
        });
    })
    .await;
    create_base(&app, MEDIA, vec![Field::file("photo", 5 * 1024 * 1024)]).await;
    seed_record_with_file(&app, MEDIA, RECORD, "photo", "pic.png", &png_32x32()).await;

    let reply = crate::get(&app, &format!("/api/files/{MEDIA}/{RECORD}/pic.png")).await;
    assert_eq!(
        reply.status,
        StatusCode::FOUND,
        "the hook's redirect wins over the file stream: {}",
        reply.text()
    );
    assert_eq!(
        reply.header("location"),
        Some(
            format!("https://cdn.corpus.local/{MEDIA}/{RECORD}/pic.png?signature=abc123").as_str()
        )
    );
    // PocketBase's hook chain ends in the `fsys.Serve` one-off
    // (`apis/file.go:207-217`): `e.Redirect` only writes the `302` status and
    // `Location`, then the default body writes the file bytes to the same
    // `http.ResponseWriter` (Go allows a body after an explicit status, so the
    // bytes are not dropped). The response is therefore a `302` whose body is
    // the original file.
    assert_eq!(
        reply.body,
        png_32x32(),
        "the default file body is appended after the hook's redirect, got {} bytes",
        reply.body.len()
    );

    assert_eq!(
        seen.lock().expect("download log").as_slice(),
        [(MEDIA.to_owned(), RECORD.to_owned(), "pic.png".to_owned())],
        "the hook saw the collection, record and filename the request addressed"
    );
}
