//! rt-022 — `apis.RequireAuth` on a custom route.
//!
//! source: pocketbase/pocketbase
//!         https://github.com/pocketbase/pocketbase (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
//!         apis/middlewares.go#L84-L104
//! go: `RequireAuth(optCollectionNames...)` returns a route middleware: with no
//!     `e.Auth` it answers 401 "The request requires valid record authorization
//!     token."; when collection names are supplied it answers 403 unless
//!     `e.Auth.Collection().Name` is one of them; otherwise `e.Next()`.
//!
//! Ferrobase maps the middleware to `RouteAuth::Record`, which the router
//! applies to every method of the path before the handler. The test covers the
//! full contract: unauthenticated 401, any auth collection accepted (because no
//! collection filter is bound), and the superuser accepted too (`RequireAuth`
//! only checks `e.Auth != nil`).

use super::*;

/// Echoes the authenticated record, like a `RequireAuth`-protected handler.
async fn probe(context: RouteContext) -> Result<Response, ApiError> {
    let auth = context.require_auth()?;
    Ok(Response::json(json!({
        "id": auth.record.id,
        "collection": auth.record.collection_name,
    })))
}

// id: rt-022
#[tokio::test]
async fn rt_022_require_auth_accepts_any_auth_collection() {
    let mut test = RouteTest::boot().await;
    create_auth_collection(test.test_app(), "accounts").await;
    create_auth_collection(test.test_app(), "staff").await;
    seed_auth_user(
        test.test_app(),
        "accounts",
        "acc_rt022",
        "acc-rt022@corpus.local",
    )
    .await;
    seed_auth_user(
        test.test_app(),
        "staff",
        "stf_rt022",
        "stf-rt022@corpus.local",
    )
    .await;
    seed_superuser(test.test_app()).await;

    test.start(|table| {
        table.post("/api/probe", probe).with_auth(RouteAuth::Record);
    })
    .await;

    // No Authorization header: the route middleware rejects before the handler.
    let reply = test.post_json("/api/probe", json!({})).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        reply.json(),
        json!({
            "status": 401,
            "message": "The request requires valid record authorization token.",
            "data": {},
        })
    );

    // A record from any auth collection passes: PocketBase's RequireAuth has no
    // collection filter in this shape.
    let accounts = test
        .login("accounts", "acc-rt022@corpus.local", CORPUS_PASSWORD)
        .await;
    let reply = test.post_json_as("/api/probe", json!({}), &accounts).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["id"], "acc_rt022");
    assert_eq!(reply.json()["collection"], "accounts");

    let staff = test
        .login("staff", "stf-rt022@corpus.local", CORPUS_PASSWORD)
        .await;
    let reply = test.post_json_as("/api/probe", json!({}), &staff).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["collection"], "staff");

    // `e.Auth != nil` also covers `_superusers`.
    let superuser = test
        .login("_superusers", SUPERUSER_EMAIL, CORPUS_PASSWORD)
        .await;
    let reply = test.post_json_as("/api/probe", json!({}), &superuser).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["collection"], "_superusers");

    test.shutdown().await;
}
