//! rt-030 — controller registration and status routes (opensoho, AGPL).
//!
//! source: rubenbe/opensoho
//!         https://github.com/rubenbe/opensoho (AGPL-3.0-only, aec0b6bfba6ce2fb1f1b5b82afb2d3fb9babb664)
//!         opensoho.go#L3577-L3600
//! go (behaviour summary only, AGPL): the controller registers custom
//!     `Router.POST`/`Router.GET` routes; some answers are JSON objects and the
//!     binary/status answers use `e.Blob`, which sets the content type and
//!     writes the raw bytes.
//!
//! Mapping: `RouteTable::post/get` for registration; `e.Blob` becomes
//! `Response::bytes(status, content_type, body)` and `e.JSON` becomes
//! `Response::json`.

use super::*;

async fn controller_blob(context: RouteContext) -> Result<Response, ApiError> {
    let action = context.param("action")?;
    Ok(Response::bytes(
        StatusCode::OK,
        "application/octet-stream",
        format!("controller:{action}"),
    ))
}

async fn controller_status(context: RouteContext) -> Result<Response, ApiError> {
    Ok(Response::json(json!({
        "action": context.param("action")?,
        "method": context.method().as_str(),
        "ok": true,
    })))
}

// id: rt-030
#[tokio::test]
async fn rt_030_controller_routes_return_blob_and_json() {
    let mut test = RouteTest::boot().await;
    test.start(|table| {
        table.post("/api/controller/{action}", controller_blob);
        table.get("/api/controller/{action}", controller_status);
    })
    .await;

    // `e.Blob` writes the exact bytes with an explicit content type.
    let reply = test.post_json("/api/controller/start", json!({})).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.header("content-type"),
        Some("application/octet-stream")
    );
    assert_eq!(reply.body, b"controller:start");

    // The status route answers JSON and reads the path parameter.
    let reply = test.get("/api/controller/status").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["action"], "status");
    assert_eq!(reply.json()["method"], "GET");
    assert_eq!(reply.json()["ok"], true);

    test.shutdown().await;
}
