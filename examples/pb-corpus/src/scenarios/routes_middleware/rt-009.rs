//! rt-009 — redirect unauthenticated visitors to the login page (pocketbase-htmx).
//!
//! source: gobeli/pocketbase-htmx
//!         https://github.com/gobeli/pocketbase-htmx/blob/a9b7109bccec303cc3d0abb6dbc9620251106359/middleware/auth.go#L35-L45
//!         (MIT, a9b7109bccec303cc3d0abb6dbc9620251106359)
//!         api_generation: v0.22- (echo middleware)
//! go: `AuthGuard` reads the authenticated record from the echo context and,
//!     when it is nil, answers `c.Redirect(302, "/auth/login")`; otherwise it
//!     calls the next handler.
//!
//! Forward mapping to the v0.42.3 API: the echo middleware and
//! `c.Get(apis.ContextAuthRecordKey)` become a route middleware reading
//! `e.Auth`, and `c.Redirect(302, ...)` becomes the route's redirect response.
//! In Ferrobase the global auth middleware already loads `AuthContext` for
//! `RouteAuth::Optional`, so the handler reads `RouteContext::auth` and answers
//! `Response::redirect`. (A `RouteAuth::Record` guard would answer the JSON 401
//! envelope instead of the extension's HTML redirect, so it is not used here.)

use super::*;

async fn profile(context: RouteContext) -> Result<Response, ApiError> {
    if context.auth().is_none() {
        return Ok(Response::redirect("/auth/login"));
    }
    Ok(Response::json(json!({ "page": "profile" })))
}

// id: rt-009
#[tokio::test]
async fn rt_009_redirect_unauthenticated_visitors_to_login() {
    let mut test = RouteTest::boot().await;
    create_auth_collection(test.test_app(), "accounts").await;
    seed_auth_user(
        test.test_app(),
        "accounts",
        "usr_rt009",
        "rt009@corpus.local",
    )
    .await;

    test.start(|table| {
        table
            .get("/app/profile", profile)
            .with_auth(RouteAuth::Optional);
    })
    .await;

    // The guard redirects a guest to the HTML login page; no JSON envelope.
    let reply = test.get("/app/profile").await;
    assert_eq!(reply.status, StatusCode::FOUND);
    assert_eq!(reply.header("location"), Some("/auth/login"));
    assert!(
        reply.body.is_empty(),
        "a redirect carries no body: {}",
        reply.text()
    );

    // An authenticated visitor reaches the handler.
    let token = test
        .login("accounts", "rt009@corpus.local", CORPUS_PASSWORD)
        .await;
    let reply = test.get_as("/app/profile", &token).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["page"], "profile");

    test.shutdown().await;
}
