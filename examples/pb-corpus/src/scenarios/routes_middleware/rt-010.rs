//! rt-010 — group `/app` routes behind an auth guard (pocketbase-htmx).
//!
//! source: gobeli/pocketbase-htmx
//!         https://github.com/gobeli/pocketbase-htmx/blob/a9b7109bccec303cc3d0abb6dbc9620251106359/app/main.go#L10-L21
//!         (MIT, a9b7109bccec303cc3d0abb6dbc9620251106359)
//!         api_generation: v0.22- (echo group + middleware)
//! go: `e.Router.Group("/app", LoadAuthContextFromCookie, AuthGuard)` mounts the
//!     group behind the cookie auth loader and guard, then registers `GET ""`
//!     (redirect 303 to `profile`), `GET /profile`, `GET /todos`,
//!     `GET /todos/add`, `POST /todos/add` and `POST /todos/:id/delete`.
//!
//! Forward mapping to the v0.42.3 API: echo's group-level middleware becomes
//! per-route auth on the v0.42.3 router. Ferrobase expresses that as
//! `RouteTable::group("/app")` plus `RouteAuth::Record` on each route: a guest
//! receives the route-level 401 envelope instead of the extension's redirect,
//! which is the documented group-auth mapping for this corpus row.

use super::*;

async fn index(context: RouteContext) -> Response {
    // Echo answers 303 See Other for a successful HTML form redirect.
    let _ = context;
    Response::redirect_status(StatusCode::SEE_OTHER, "profile")
}

async fn profile(context: RouteContext) -> Result<Response, ApiError> {
    let auth = context.require_auth()?;
    Ok(Response::json(json!({
        "page": "profile",
        "user": auth.record.id,
    })))
}

async fn create_todo(mut context: RouteContext) -> Result<Response, ApiError> {
    let user = context.require_auth()?.record.id.clone();
    let body: Value = context.json().await?;
    Ok(Response::json(json!({
        "page": "todos",
        "user": user,
        "title": body.get("title").and_then(Value::as_str).unwrap_or_default(),
    })))
}

// id: rt-010
#[tokio::test]
async fn rt_010_app_group_routes_require_auth() {
    let mut test = RouteTest::boot().await;
    create_auth_collection(test.test_app(), "accounts").await;
    seed_auth_user(
        test.test_app(),
        "accounts",
        "usr_rt010",
        "rt010@corpus.local",
    )
    .await;

    test.start(|table| {
        let mut app_group = table.group("/app");
        app_group.get("", index).with_auth(RouteAuth::Record);
        app_group
            .get("/profile", profile)
            .with_auth(RouteAuth::Record);
        app_group
            .post("/todos", create_todo)
            .with_auth(RouteAuth::Record);
    })
    .await;

    // Every route in the group is guarded.
    for (method, path) in [
        (Method::GET, "/app"),
        (Method::GET, "/app/profile"),
        (Method::POST, "/app/todos"),
    ] {
        let reply = test.send(method, path, None, &[]).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "path {path}");
        assert_eq!(
            reply.json()["message"],
            "The request requires valid record authorization token."
        );
    }

    let token = test
        .login("accounts", "rt010@corpus.local", CORPUS_PASSWORD)
        .await;

    let reply = test.get_as("/app", &token).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(reply.header("location"), Some("profile"));

    let reply = test.get_as("/app/profile", &token).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["user"], "usr_rt010");

    let reply = test
        .post_json_as("/app/todos", json!({ "title": "buy milk" }), &token)
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["title"], "buy milk");

    test.shutdown().await;
}
