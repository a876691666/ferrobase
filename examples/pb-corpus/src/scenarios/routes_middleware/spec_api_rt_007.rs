// id: rt-007
// source: gobeli/pocketbase-htmx
//         https://github.com/gobeli/pocketbase-htmx/blob/a9b7109bccec303cc3d0abb6dbc9620251106359/main.go#L19-L29
//         (MIT, a9b7109bccec303cc3d0abb6dbc9620251106359)
// license: MIT, commit a9b7109bccec303cc3d0abb6dbc9620251106359
// source api_generation: v0.22- (echo `Router.Static` + `Router.Group`)
// pb_ref: main.go:19-29 (`e.Router.Static("/public", "public")` and
//         `e.Router.Group("/auth", middleware.LoadAuthContextFromCookie(pb))`).
//
// design intent (from the PocketBase source, forwarded to the v0.42.3 API): the
// extension serves a plain `public/` directory next to an HTML-rendered auth
// group. The group middleware reads the `pb_auth` cookie, resolves it to an
// auth record and sets it on the request context; the login/register HTML
// routes then render for that record.
//
// Ferrobase mapping: `RouteTable::static_dir("/public", dir)` is the
// `e.Router.Static` equivalent (files, `index.html` canonicalization and the
// JSON `File not found.` 404), and the global `auth_token_from_cookie` layer is
// the built-in `LoadAuthContextFromCookie` equivalent: a `pb_auth` cookie is
// lifted into the token loader, so `RouteContext::auth()` sees the record.
// `RouteAuth::Optional` lets the group handler decide what a guest sees (the
// HTML app redirects or renders a login form instead of answering a JSON 401).
//
// deferred: nothing in the observable contract — static 200/404, MIME type and
// cookie-auth context are all asserted.

use http::header::COOKIE;

use super::*;

async fn me(context: RouteContext) -> Result<Response, ApiError> {
    let Some(auth) = context.auth() else {
        // The HTML app redirects a guest to the login form; the JSON probe
        // shape keeps the auth-context assertion observable.
        return Err(ApiError::unauthorized(
            "The request requires valid record authorization token.",
        ));
    };
    Ok(Response::json(json!({
        "id": auth.record.id,
        "collection": auth.record.collection_name,
    })))
}

#[tokio::test]
async fn rt_007_public_dir_and_cookie_authenticated_group() {
    let mut test = RouteTest::boot().await;
    create_auth_collection(test.test_app(), "accounts").await;
    seed_auth_user(
        test.test_app(),
        "accounts",
        "usr_rt007",
        "rt007@corpus.local",
    )
    .await;
    let public = static_tree(
        test.test_app(),
        "public",
        &[
            (
                "index.html",
                "<!doctype html><html><body><h1>webapp</h1></body></html>",
            ),
            ("app.css", "body { color: #111; }\n"),
        ],
    );

    test.start(move |table| {
        table.static_dir("/public", public);
        table
            .group("/auth")
            .get("/me", me)
            .with_auth(RouteAuth::Optional);
    })
    .await;

    // `e.Router.Static("/public", "public")`: a real file is served with its
    // MIME type, the directory root renders `index.html`, `index.html` is
    // canonicalized, and a miss is PocketBase's JSON 404.
    let reply = test.get("/public/app.css").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.header("content-type"),
        Some("text/css; charset=utf-8")
    );
    assert_eq!(reply.text(), "body { color: #111; }\n");

    let reply = test.get("/public/").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert!(reply.text().contains("<h1>webapp</h1>"));

    let reply = test.get("/public/index.html").await;
    assert_eq!(reply.status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(reply.header("location"), Some("/public/"));

    let reply = test.get("/public/missing.css").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(
        reply.json(),
        json!({"status": 404, "message": "File not found.", "data": {}})
    );

    // Without the cookie the group handler sees a guest.
    let reply = test.get("/auth/me").await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);

    // The real login route issues a token; the same token in the `pb_auth`
    // cookie is resolved by the cookie loader, so the group handler sees the
    // record even though no `Authorization` header is sent.
    let token = test
        .login("accounts", "rt007@corpus.local", CORPUS_PASSWORD)
        .await;
    let cookie = format!("pb_auth={token}");
    let reply = test
        .send(
            Method::GET,
            "/auth/me",
            None,
            &[(COOKIE.as_str(), cookie.as_str())],
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["id"], "usr_rt007");
    assert_eq!(reply.json()["collection"], "accounts");

    // An unrelated cookie is not an auth token.
    let reply = test
        .send(
            Method::GET,
            "/auth/me",
            None,
            &[("cookie", "pb_auth=; session=abc")],
        )
        .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);

    test.shutdown().await;
}
