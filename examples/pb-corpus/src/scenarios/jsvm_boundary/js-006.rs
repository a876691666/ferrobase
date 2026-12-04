// id: js-006
// source: pocketbase/pocketbase
//         https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/plugins/jsvm/jsvm.go#L294-L303
//         (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// go:
//   absHooksDir, err := filepath.Abs(p.config.HooksDir)
//   if err != nil {
//       return err
//   }
//
//   p.app.OnServe().BindFunc(func(e *core.ServeEvent) error {
//       e.Router.BindFunc(p.normalizeServeExceptions)
//
//       return e.Next()
//   })
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: `normalizeServeExceptions` exists because a goja exception is a
// runtime `panic`-shaped value that has to be turned into an `ApiError` with a
// readable message before `net/http` renders a 500. Rust has no such bridge:
// every handler returns `Result<Response, ApiError>`, and the API layer renders
// exactly one envelope (`status`, `message`, `data`) for it. The scenario binds
// a router-wide equivalent by returning the same `ApiError` from two handlers
// with different causes and asserting identical, JS-exception-free envelopes.
//
// unsupported:jsvm.exception_normalization — no JS runtime, so no exception
// marshalling layer.

use super::*;

/// A rejected webhook: the JS `throw new BadRequestError(...)` shape.
async fn reject_bad_request(_context: RouteContext) -> Result<Response, ApiError> {
    Err(ApiError::bad_request("Invalid webhook signature."))
}

/// An unexpected failure: what a JS `TypeError` used to become.
async fn reject_internal(_context: RouteContext) -> Result<Response, ApiError> {
    Err(ApiError::internal("upstream unavailable"))
}

#[tokio::test]
async fn js_006_handler_errors_render_one_envelope() {
    let mut test = RouteTest::boot().await;
    test.start(|table| {
        table.post("/api/echo", reject_bad_request);
        table.get("/api/explode", reject_internal);
    })
    .await;

    let reply = test.post_json("/api/echo", json!({ "probe": 1 })).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let body = reply.json();
    assert_eq!(body["status"], json!(400));
    assert_eq!(body["message"], json!("Invalid webhook signature."));
    assert_eq!(body["data"], json!({}));

    let reply = test.get("/api/explode").await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    let body = reply.json();
    assert_eq!(body["status"], json!(500));
    assert_eq!(body["data"], json!({}));
    let message = body["message"].as_str().expect("the 500 envelope message");
    assert_eq!(
        message, "Upstream unavailable.",
        "the message is the handler's, sentenized like every PocketBase error"
    );
    for leak in ["TypeError", "goja", "panic", " at "] {
        assert!(
            !message.contains(leak),
            "an exception-normaliser artefact leaked into the envelope: {message:?}"
        );
    }

    test.shutdown().await;
}
