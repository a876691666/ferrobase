// id: js-022
// source: benallfree/pocketpages
//         https://github.com/benallfree/pocketpages/blob/084cfa3d5cced7c7d04f993c97b5341577854af9/packages/starters/auth/pb_hooks/pages/account/+middleware.js#L1-L9
//         (MIT, 084cfa3d5cced7c7d04f993c97b5341577854af9)
// go:
//   module.exports = (api, next) => {
//     const { auth, redirect } = api
//     if (!auth) {
//       return redirect('/auth/login', {
//         message: 'You must be logged in to access this page',
//       })
//     }
//     next()
//   }
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: the page middleware is a route layer for a page path.
// `api.auth` → `RouteContext::auth()` (loaded by the global auth middleware);
// `redirect(path, query)` → `Response::redirect` with the query string the JS
// helper appends; `next()` → continuing to the page handler (the Ferrobase
// handler runs only after the guard returns `Ok`).
//
// Deviation: `+middleware.js` is a directory-scoped pocketpages convention and
// `routerUse`/`Route::layer` are not reachable from this package (see js-008), so
// the guard is the first statement of the page handler; the observable contract
// (302 + message for anonymous, page for a record session) is identical.

use super::*;

/// The page the guard protects (`GET /pages/account`).
async fn account_page(context: RouteContext) -> Result<Response, ApiError> {
    match context.auth() {
        Some(auth) => Ok(Response::json(json!({
            "page": "account",
            "userId": auth.record.id,
            "collection": auth.record.collection_name,
        }))),
        // `return redirect('/auth/login', { message: ... })`
        None => Ok(Response::redirect(
            "/auth/login?message=You+must+be+logged+in+to+access+this+page",
        )),
    }
}

#[tokio::test]
async fn js_022_page_middleware_redirects_anonymous_visitors() {
    let mut test = RouteTest::boot().await;
    create_auth_collection_with(test.test_app(), "accounts", vec![]).await;
    seed_auth_user(
        test.test_app(),
        "accounts",
        "usr_js022",
        "js022@corpus.local",
    )
    .await;

    test.start(|table| {
        table
            .get("/pages/account", account_page)
            .with_auth(RouteAuth::Optional);
    })
    .await;

    // Anonymous: the middleware's redirect, not the page.
    let reply = test.get("/pages/account").await;
    assert_eq!(reply.status, StatusCode::FOUND, "body: {}", reply.text());
    assert_eq!(
        reply.header("location"),
        Some("/auth/login?message=You+must+be+logged+in+to+access+this+page")
    );
    assert!(reply.body.is_empty(), "a redirect renders no page body");

    // Record session: `next()` runs the page.
    let token = test
        .login("accounts", "js022@corpus.local", CORPUS_PASSWORD)
        .await;
    let reply = test.get_as("/pages/account", &token).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.json(),
        json!({ "page": "account", "userId": "usr_js022", "collection": "accounts" })
    );

    test.shutdown().await;
}
