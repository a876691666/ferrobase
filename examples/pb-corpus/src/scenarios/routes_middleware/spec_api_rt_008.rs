// id: rt-008
// source: gobeli/pocketbase-htmx
//         https://github.com/gobeli/pocketbase-htmx/blob/a9b7109bccec303cc3d0abb6dbc9620251106359/middleware/auth.go#L11-L33
//         (MIT, a9b7109bccec303cc3d0abb6dbc9620251106359)
// license: MIT, commit a9b7109bccec303cc3d0abb6dbc9620251106359
// source api_generation: v0.22- (echo middleware)
// pb_ref: middleware/auth.go:11-33 (`c.Request().Cookie(AuthCookieName)` →
//         `app.Dao().FindAuthRecordByToken(token, authToken.Secret)` →
//         `c.Set(apis.ContextAuthRecordKey, record)`).
//
// design intent (from the PocketBase source, forwarded to the v0.42.3 API): a
// middleware reads the auth token from the `pb_auth` cookie only — never the
// `Authorization` header — validates it with the auth-token secret and attaches
// the record to the request. A missing or invalid cookie is not an error: the
// middleware calls `next` and the request continues as a guest.
//
// Ferrobase mapping: `auth_token_from_cookie` lifts the same `pb_auth` cookie
// into the token pipeline, then the global `load_auth` resolves it against the
// record's `tokenKey` + collection secret and stores an `AuthContext` on the
// request. `RouteAuth::Record` reads that context.
//
// deferred (deliberate upstream difference): Go's helper treats an *invalid*
// cookie as a guest and lets the route decide; Ferrobase's
// `rejectUnknownToken` answers `401 Missing or invalid authentication.` for a
// malformed/expired cookie on a route that is not one of the built-in
// auth-guarded paths. The scenario therefore asserts the guarded-route contract
// (401 either way), while the positive cookie loading and the header/cookie
// precedence are the observable parity claims.

use super::*;

async fn probe(context: RouteContext) -> Result<Response, ApiError> {
    let auth = context.require_auth()?;
    Ok(Response::json(json!({
        "id": auth.record.id,
        "collection": auth.record.collection_name,
    })))
}

#[tokio::test]
async fn rt_008_auth_context_is_loaded_from_the_pb_auth_cookie() {
    let mut test = RouteTest::boot().await;
    create_auth_collection(test.test_app(), "accounts").await;
    seed_auth_user(
        test.test_app(),
        "accounts",
        "usr_rt008",
        "rt008@corpus.local",
    )
    .await;

    test.start(|table| {
        table
            .get("/custom/cookie-probe", probe)
            .with_auth(RouteAuth::Record);
    })
    .await;

    // No cookie at all: the route guard rejects.
    let reply = test.get("/custom/cookie-probe").await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        reply.json()["message"],
        "The request requires valid record authorization token."
    );

    let token = test
        .login("accounts", "rt008@corpus.local", CORPUS_PASSWORD)
        .await;

    // The `pb_auth` cookie alone authenticates the request.
    let cookie = format!("pb_auth={token}");
    let reply = test
        .send(
            Method::GET,
            "/custom/cookie-probe",
            None,
            &[("cookie", cookie.as_str())],
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["id"], "usr_rt008");
    assert_eq!(reply.json()["collection"], "accounts");

    // The documented `Authorization` header form keeps working and wins over a
    // malformed cookie (PocketBase's loader prefers the header).
    let reply = test
        .send(
            Method::GET,
            "/custom/cookie-probe",
            None,
            &[
                ("cookie", "pb_auth=not-a-token"),
                ("authorization", token.as_str()),
            ],
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());

    // A cookie that is not an auth token cannot authenticate the request.
    let reply = test
        .send(
            Method::GET,
            "/custom/cookie-probe",
            None,
            &[("cookie", "pb_auth=not-a-token")],
        )
        .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        reply.json()["message"],
        "Missing or invalid authentication."
    );

    test.shutdown().await;
}
