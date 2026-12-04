//! rt-013 — expose WebAuthn registration routes
//! (pocketbase-sveltekit-starter).
//!
//! source: spinspire/pocketbase-sveltekit-starter
//!         https://github.com/spinspire/pocketbase-sveltekit-starter/blob/66f6dee6a22f5a604e5376848ea0f5408be1a344/pb/webauthn/webauthn.go#L117-L138
//!         (MIT, 66f6dee6a22f5a604e5376848ea0f5408be1a344)
//! go: on `OnServe`, the extension mounts `GET
//!     /api/webauthn/registration-options` (looks the auth record up by
//!     `usernameOrEmail`, answers 400 when missing and otherwise `e.JSON(200,
//!     options)`) and `POST /api/webauthn/register` (drains the body with
//!     `c.RequestInfo()` and registers the credential).
//!
//! Mapping: the two `e.Router` mounts are `RouteTable::get/post`; the auth
//! record lookup is parameterized SQL over the auth collection; `e.JSON` is
//! `RouteContext::json`/`Response::json`. The WebAuthn ceremony itself is out of
//! scope — the scenario pins the route, lookup and JSON contract.

use super::*;

async fn registration_options(context: RouteContext) -> Result<Response, ApiError> {
    let Some(identity) = query_param(&context, "usernameOrEmail") else {
        return Ok(Response::json_status(
            StatusCode::BAD_REQUEST,
            json!({ "error": "user not found" }),
        ));
    };

    let user_id = find_first_string(
        context.app(),
        "SELECT `id` FROM `users` WHERE `email` = ?1 LIMIT 1",
        &identity,
    )
    .await;

    match user_id {
        Some(id) => Ok(Response::json(json!({
            "challenge": format!("challenge-{id}"),
            "user": { "id": id, "email": identity },
        }))),
        None => Ok(Response::json_status(
            StatusCode::BAD_REQUEST,
            json!({ "error": "user not found" }),
        )),
    }
}

async fn register(mut context: RouteContext) -> Result<Response, ApiError> {
    // `info, _ := c.RequestInfo()` — reading the body must happen before use.
    let body: Value = context.json().await?;
    let identity = body
        .get("usernameOrEmail")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    let user_id = find_first_string(
        context.app(),
        "SELECT `id` FROM `users` WHERE `email` = ?1 LIMIT 1",
        &identity,
    )
    .await;

    match user_id {
        Some(id) => Ok(Response::json(json!({
            "verified": true,
            "user": id,
        }))),
        None => Ok(Response::json_status(
            StatusCode::BAD_REQUEST,
            json!({ "error": "user not found" }),
        )),
    }
}

// id: rt-013
#[tokio::test]
async fn rt_013_webauthn_registration_routes() {
    let mut test = RouteTest::boot().await;
    seed_auth_user(test.test_app(), "users", "usr_rt013", "rt013@corpus.local").await;

    test.start(|table| {
        table.get("/api/webauthn/registration-options", registration_options);
        table.post("/api/webauthn/register", register);
    })
    .await;

    // Unknown identity: the extension answers a 400 JSON payload.
    let reply = test
        .get("/api/webauthn/registration-options?usernameOrEmail=missing@corpus.local")
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.json()["error"], "user not found");

    // Known identity: registration options carry the ceremony challenge.
    let reply = test
        .get("/api/webauthn/registration-options?usernameOrEmail=rt013@corpus.local")
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["user"]["id"], "usr_rt013");
    assert_eq!(reply.json()["challenge"], "challenge-usr_rt013");

    // The registration POST drains the body and resolves the same record.
    let reply = test
        .post_json(
            "/api/webauthn/register",
            json!({ "usernameOrEmail": "rt013@corpus.local" }),
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.json(),
        json!({ "verified": true, "user": "usr_rt013" })
    );

    let reply = test
        .post_json(
            "/api/webauthn/register",
            json!({ "usernameOrEmail": "missing@corpus.local" }),
        )
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);

    test.shutdown().await;
}
