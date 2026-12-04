//! files-001 — issue a file token through the token hook.
//!
//! source: pocketbase/pocketbase
//!         https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/apis/file.go#L62-L83
//!         (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
//!         api_generation: v0.23+
//! go: `POST /api/files/token` signs the auth record's short-lived file token and
//!     passes it through `OnFileTokenRequest`, where a handler may replace it:
//!
//!     if e.Auth == nil {
//!         return e.UnauthorizedError("Missing auth context.", nil)
//!     }
//!     token, err := e.Auth.NewFileToken()
//!     ...
//!     event := new(core.FileTokenRequestEvent)
//!     event.Record = e.Auth
//!     event.Token = token
//!     return e.App.OnFileTokenRequest().Trigger(event, func(e *core.FileTokenRequestEvent) error {
//!         return e.JSON(http.StatusOK, map[string]string{"token": e.Token})
//!     })
//!
//! rust: `on_file_token` fires after `sign_file_token` and before the
//!     `{"token": ...}` response; `FileEvent::token` is the signed value and a
//!     handler may replace it. The scenario pins both halves: the replacement
//!     is the response token, and the *signed* token authorizes a protected file
//!     (`?token=`), while a guest or an invalid token gets PocketBase's hiding
//!     `404`. The token endpoint itself answers the `401` envelope without auth.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ferrobase_core::ChainEvent;
use ferrobase_schema::{Collection, Field};
use http::{HeaderMap, HeaderValue, Method, header};
use serde_json::json;

use super::{assert_envelope, login_token, post_multipart, register_user, start_server};

// id: files-001
#[tokio::test]
async fn files_001_file_token_hook_can_replace_the_signed_token() {
    // (record id, collection name, signed token) for every token request.
    let seen: Arc<Mutex<Vec<(String, String, String)>>> = Arc::default();
    // First request: replace the token; second: keep the signed value so the
    // scenario can prove a real file token authorizes the protected download.
    let replace = Arc::new(AtomicBool::new(true));
    let log = Arc::clone(&seen);
    let replace_token = Arc::clone(&replace);
    let app = crate::boot_with(move |hooks| {
        hooks.on_file_token.bind(move |event| {
            let log = Arc::clone(&log);
            let replace_token = Arc::clone(&replace_token);
            Box::pin(async move {
                let token = event
                    .token
                    .clone()
                    .expect("the token is signed before the hook");
                log.lock().expect("file token log").push((
                    event
                        .record
                        .as_ref()
                        .map(|record| record.id().to_owned())
                        .unwrap_or_default(),
                    event.file.collection_name.clone(),
                    token,
                ));
                // PocketBase's `event.Token` is mutable: the replacement is what
                // the `{"token": ...}` response carries.
                if replace_token.load(Ordering::SeqCst) {
                    event.token = Some("hooked-file-token".to_owned());
                }
                event.next().await
            })
        });
    })
    .await;

    let user_id = register_user(&app, "files-token@corpus.local").await;
    let auth_token = login_token(&app, "files-token@corpus.local").await;
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&auth_token).expect("auth token header"),
    );

    let server = start_server(&app).await;

    let reply = server
        .request(Method::POST, "/api/files/token", None, headers.clone())
        .await;
    assert_eq!(reply.status, 200, "token response: {}", reply.text());
    assert_eq!(
        reply.json(),
        json!({ "token": "hooked-file-token" }),
        "the hook's replacement is the response token"
    );

    let seen = seen.lock().expect("file token log").clone();
    assert_eq!(seen.len(), 1, "the token hook fires once per request");
    assert_eq!(seen[0].0, user_id, "event.Record is the auth record");
    assert_eq!(
        seen[0].1, "users",
        "the event carries the owning collection"
    );
    assert!(
        seen[0].2.split('.').count() == 3 && seen[0].2 != "hooked-file-token",
        "the hook saw the signed JWT before replacing it: {:?}",
        seen[0].2
    );

    // No auth: PocketBase's 401 envelope, and the hook never runs.
    let reply = server
        .request(Method::POST, "/api/files/token", None, HeaderMap::new())
        .await;
    assert_envelope(
        &reply,
        401,
        "The request requires valid record authorization token.",
    );
    assert_eq!(seen.len(), 1, "an anonymous request never reaches the hook");

    // Second token request: the hook keeps the signed JWT, which is the value a
    // protected download accepts through `?token=`.
    replace.store(false, Ordering::SeqCst);
    let reply = server
        .request(Method::POST, "/api/files/token", None, headers.clone())
        .await;
    assert_eq!(reply.status, 200, "token response: {}", reply.text());
    let file_token = reply.json()["token"]
        .as_str()
        .expect("the second response carries the signed token")
        .to_owned();
    assert_ne!(file_token, "hooked-file-token");

    // A protected file: invisible to guests, served to a valid file token.
    let mut collection = Collection::new_base("docs");
    collection.add_field(Field::text("title").with_required(true));
    collection.add_field(Field::file("doc", 0).with_option("protected", serde_json::json!(true)));
    collection.create_rule = Some(String::new());
    collection.view_rule = Some("@request.auth.id != \"\"".to_owned());
    app.app()
        .save_collection(&mut collection, None)
        .await
        .expect("save the protected file collection");

    let reply = post_multipart(
        &server,
        "/api/collections/docs/records",
        "files-001-boundary",
        &[("title", "confidential")],
        &[("doc", "secret.txt", b"top secret\n")],
        None,
    )
    .await;
    assert_eq!(reply.status, 200, "record create: {}", reply.text());
    let created = reply.json();
    let record_id = created["id"].as_str().expect("record id");
    // PocketBase serializes a lone file as a string: `Field::file` leaves
    // `maxSelect` at its default 1, so the record value is not an array.
    let filename = created["doc"]
        .as_str()
        .expect("the record stored the uploaded file");
    let path = format!("/api/files/docs/{record_id}/{filename}");

    // PocketBase hides a protected file from a guest: generic 404, no 403.
    let reply = server
        .request(Method::GET, &path, None, HeaderMap::new())
        .await;
    assert_envelope(&reply, 404, "The requested resource wasn't found.");

    // An invalid file token is hidden the same way.
    let reply = server
        .request(
            Method::GET,
            &format!("{path}?token=not-a-token"),
            None,
            HeaderMap::new(),
        )
        .await;
    assert_envelope(&reply, 404, "The requested resource wasn't found.");

    // The signed token from the hook's second request authorizes the download.
    let reply = server
        .request(
            Method::GET,
            &format!("{path}?token={file_token}"),
            None,
            HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "authorized download: {}", reply.text());
    assert_eq!(reply.body, b"top secret\n");

    server.shutdown().await;
}
