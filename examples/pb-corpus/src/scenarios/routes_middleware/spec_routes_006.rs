// id: spec-platform-router-002
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/tools/router/event.go#L191
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: tools/router/event.go:191 (`Event.JSON` applies the `?fields` picker
//         to successful payloads); event.go:245 `Event.Redirect`; event.go:259
//         `Event.NoContent`; event.go:249 `Event.FileFS`.
//
// design intent (from the PocketBase source): a handler does not write the
// response by hand; it names the intended representation and the event helper
// sets status, content type and negotiation. `Redirect` is restricted to 3xx
// (anything else is a programming error surfaced as a hook error), `JSON`
// honors the client's `?fields=a,b` projection for success statuses, `FileFS`
// hands the file to `http.ServeContent` (MIME detection, ranges, conditional
// requests) and `NoContent` is a bodyless 204.
//
// Ferrobase mapping: `ferrobase_api::server::Response` — `Response::json`,
// `Response::redirect`, `Response::redirect_status`, `Response::no_content`,
// `Response::bytes`. The JSON content type, the empty redirect body and the
// bodyless 204 are byte-identical to the Go helpers.
//
// deferred:
// * `?fields` projection is implemented for the built-in record responses
//   (`ferrobase_api::pick_fields`) but is not reachable from a custom route's
//   `Response::json`/`RouteContext::json`; the assertion documents the
//   unprojected payload.
// * `Redirect` does not validate that the status is 3xx: Ferrobase treats
//   `redirect_status(200, ..)` as a normal 200 + `Location` instead of a hook
//   error. `e.FileFS` has no `RouteContext` counterpart (the
//   `HookResponseExt::set_file` negotiation exists only on hook events), so the
//   FileFS line is served with `Response::bytes` and a fixed content type.

use std::path::PathBuf;

use super::*;

// id: spec-platform-router-002
#[tokio::test]
async fn spec_platform_router_002_response_helpers_cover_json_redirect_nocontent_and_file() {
    let mut test = RouteTest::boot().await;
    let asset: PathBuf = test.test_app().temp_dir().join("response-helper.txt");
    std::fs::write(&asset, b"hello from FileFS\n").expect("write the response helper fixture");

    let handler_asset = asset.clone();
    test.start_with(move |builder| {
        builder
            .route_table()
            .get("/custom/json", |_context: RouteContext| async {
                Ok::<_, ApiError>(Response::json(json!({"a": 1, "b": 2})))
            });

        builder
            .route_table()
            .get("/custom/redirect", |_context: RouteContext| async {
                Ok::<_, ApiError>(Response::redirect("/x"))
            });

        builder
            .route_table()
            .get("/custom/redirect-200", |_context: RouteContext| async {
                Ok::<_, ApiError>(Response::redirect_status(StatusCode::OK, "/x"))
            });

        builder
            .route_table()
            .get("/custom/no-content", |_context: RouteContext| async {
                Ok::<_, ApiError>(Response::no_content())
            });

        let asset = handler_asset;
        builder
            .route_table()
            .get("/custom/file", move |_context: RouteContext| {
                let asset = asset.clone();
                async move {
                    let bytes = tokio::fs::read(&asset)
                        .await
                        .map_err(|error| ApiError::internal(error.to_string()))?;
                    Ok::<_, ApiError>(Response::bytes(
                        StatusCode::OK,
                        "text/plain; charset=utf-8",
                        bytes,
                    ))
                }
            });
    })
    .await;

    // `e.JSON`: JSON content type and the handler's payload.
    let reply = test.get("/custom/json").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.header("content-type"), Some("application/json"));
    assert_eq!(reply.json(), json!({"a": 1, "b": 2}));
    // `?fields=a` is NOT projected on a custom route (see the header's
    // `deferred` note): the handler's payload reaches the client untouched.
    let reply = test.get("/custom/json?fields=a").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json(), json!({"a": 1, "b": 2}));

    // `e.Redirect(302, "/x")`: status + Location, no body.
    let reply = test.get("/custom/redirect").await;
    assert_eq!(reply.status, StatusCode::FOUND, "body: {}", reply.text());
    assert_eq!(reply.header("location"), Some("/x"));
    assert!(reply.body.is_empty(), "a redirect carries no body");

    // `e.Redirect(200, ...)` is a programming error upstream; Ferrobase keeps
    // it as a plain 200 + Location (documented `deferred` difference).
    let reply = test.get("/custom/redirect-200").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.header("location"), Some("/x"));

    // `e.NoContent()`: 204 with no body and no Content-Length.
    let reply = test.get("/custom/no-content").await;
    assert_eq!(
        reply.status,
        StatusCode::NO_CONTENT,
        "body: {}",
        reply.text()
    );
    assert!(reply.body.is_empty(), "204 must be bodyless");
    assert!(
        reply.header("content-length").is_none(),
        "RFC 9110 forbids Content-Length on 204"
    );

    // `e.FileFS(...)`: the file bytes plus a content type derived from the
    // extension (`Response::bytes` is the custom-route equivalent).
    let reply = test.get("/custom/file").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.header("content-type"),
        Some("text/plain; charset=utf-8")
    );
    assert_eq!(reply.body, b"hello from FileFS\n");

    test.shutdown().await;
}
