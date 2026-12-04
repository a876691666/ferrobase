//! Embedder-facing Router API: request bindings, response helpers and
//! multi-method route registration.
//!
//! Every test builds the real router (built-in routes + global middleware) and
//! drives it through `tower::ServiceExt::oneshot`, so the assertions cover the
//! wire behavior an embedder actually gets:
//!
//! * JSON/query/form/multipart binding through [`RouteContext`], including the
//!   exact PocketBase 400/413 envelopes for malformed input (no axum plain-text
//!   rejections),
//! * path params (`{id}`) and catch-all wildcards (`{*path}`, `PathValue("*")`),
//! * route-level auth (`Record`/`Superuser`) statuses and messages,
//! * response helpers (`json`, `json_status`, `text`, `bytes`, `empty`,
//!   `no_content`, `redirect`, `sse`, `header`) including `HEAD` behavior,
//! * `any(...)` / `route(MethodSet, ...)` dispatch and the build-time conflict
//!   errors that keep malformed tables from panicking,
//! * per-route body limits.

mod common;

use common::boot_app;

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::sse::Event;
use axum::response::{IntoResponse, Response as AxumResponse};
use ferrobase_api::router_with_custom;
use ferrobase_api::server::{
    BuildError, MethodSet, Response, RouteAuth, RouteContext, RouteSpec, RouteTable, ServerBuilder,
};
use ferrobase_core::App;
use ferrobase_schema::Collection;
use http_body_util::BodyExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tower::ServiceExt;

/// PocketBase's `LoadError` message used by the bind helpers.
const LOAD_ERROR: &str = "An error occurred while loading the submitted data.";
/// PocketBase's 413 message.
const TOO_LARGE: &str = "Request entity too large.";

async fn test_app(label: &str) -> Arc<App> {
    Arc::new(boot_app(label).await)
}

async fn router_with(configure: impl FnOnce(&mut RouteTable)) -> Router {
    let app = test_app("router").await;
    router_with_custom(app, configure).expect("router should build")
}

async fn send(
    router: &Router,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: impl Into<Body>,
) -> AxumResponse {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    router
        .clone()
        .oneshot(builder.body(body.into()).expect("request"))
        .await
        .expect("response")
}

async fn body_bytes(response: AxumResponse) -> Vec<u8> {
    response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes()
        .to_vec()
}

async fn body_text(response: AxumResponse) -> String {
    String::from_utf8(body_bytes(response).await).expect("utf-8 body")
}

async fn body_json(response: AxumResponse) -> Value {
    serde_json::from_slice(&body_bytes(response).await).expect("json body")
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn assert_pb_error(value: &Value, status: u16, message: &str) {
    assert_eq!(
        value,
        &json!({
            "status": status,
            "message": message,
            "data": {},
        })
    );
}

#[derive(Debug, Deserialize)]
struct JsonInput {
    name: String,
}

async fn bind_json(mut context: RouteContext) -> Result<Response, ferrobase_api::ApiError> {
    let input: JsonInput = context.json().await?;
    Ok(Response::json(json!({ "name": input.name })))
}

#[tokio::test]
async fn json_body_success_and_malformed_json_use_pb_envelopes() {
    let router = router_with(|table| {
        table.post("/custom/json", bind_json);
    })
    .await;

    let response = send(
        &router,
        Method::POST,
        "/custom/json",
        &[("content-type", "application/json")],
        r#"{"name":"ferro"}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header_str(response.headers(), header::CONTENT_TYPE.as_str()),
        Some("application/json")
    );
    let expected = r#"{"name":"ferro"}"#;
    let expected_length = expected.len().to_string();
    assert_eq!(
        header_str(response.headers(), header::CONTENT_LENGTH.as_str()),
        Some(expected_length.as_str())
    );
    assert_eq!(body_text(response).await, expected);

    let response = send(
        &router,
        Method::POST,
        "/custom/json",
        &[("content-type", "application/json")],
        r#"{"name":"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        header_str(response.headers(), header::CONTENT_TYPE.as_str()),
        Some("application/json")
    );
    let body = body_json(response).await;
    assert_pb_error(&body, 400, LOAD_ERROR);
}

#[derive(Debug, Deserialize)]
struct Paging {
    page: u32,
    #[serde(rename = "perPage")]
    per_page: Option<u32>,
}

async fn bind_query(context: RouteContext) -> Result<Response, ferrobase_api::ApiError> {
    let paging: Paging = context.query()?;
    Ok(Response::json(json!({
        "page": paging.page,
        "perPage": paging.per_page,
    })))
}

#[tokio::test]
async fn query_binding_deserializes_and_rejects_invalid_values() {
    let router = router_with(|table| {
        table.get("/custom/query", bind_query);
    })
    .await;

    let response = send(
        &router,
        Method::GET,
        "/custom/query?page=2&perPage=50",
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        body_json(response).await,
        json!({ "page": 2, "perPage": 50 })
    );

    let response = send(
        &router,
        Method::GET,
        "/custom/query?page=not-a-number",
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = body_json(response).await;
    assert_pb_error(&body, 400, LOAD_ERROR);
}

#[derive(Debug, Deserialize)]
struct Credentials {
    identity: String,
    password: String,
}

async fn bind_form(mut context: RouteContext) -> Result<Response, ferrobase_api::ApiError> {
    let input: Credentials = context.form().await?;
    Ok(Response::json(json!({
        "identity": input.identity,
        "passwordLength": input.password.len(),
    })))
}

#[tokio::test]
async fn form_binding_deserializes_urlencoded_bodies() {
    let router = router_with(|table| {
        table.post("/custom/form", bind_form);
    })
    .await;

    let response = send(
        &router,
        Method::POST,
        "/custom/form",
        &[("content-type", "application/x-www-form-urlencoded")],
        "identity=ferro%40example.com&password=secret",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        body_json(response).await,
        json!({ "identity": "ferro@example.com", "passwordLength": 6 })
    );

    // Missing fields are a binding failure, still a PB envelope (not axum's
    // `Failed to deserialize the form data` plain text).
    let response = send(
        &router,
        Method::POST,
        "/custom/form",
        &[("content-type", "application/x-www-form-urlencoded")],
        "identity=ferro%40example.com",
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = body_json(response).await;
    assert_pb_error(&body, 400, LOAD_ERROR);
}

async fn bind_multipart(mut context: RouteContext) -> Result<Response, ferrobase_api::ApiError> {
    let form = context.multipart(1024).await?;
    let file = form.file("attachment").expect("file part");
    Ok(Response::json(json!({
        "title": form.field("title"),
        "fileName": file.file_name,
        "contentType": file.content_type,
        "fileBody": String::from_utf8_lossy(&file.bytes),
    })))
}

#[tokio::test]
async fn multipart_binding_captures_fields_and_files() {
    let router = router_with(|table| {
        table.post("/custom/multipart", bind_multipart);
    })
    .await;

    let body = concat!(
        "--BOUNDARY\r\n",
        "Content-Disposition: form-data; name=\"title\"\r\n\r\n",
        "hello\r\n",
        "--BOUNDARY\r\n",
        "Content-Disposition: form-data; name=\"attachment\"; filename=\"a.txt\"\r\n",
        "Content-Type: text/plain\r\n\r\n",
        "file-body\r\n",
        "--BOUNDARY--\r\n",
    );
    let response = send(
        &router,
        Method::POST,
        "/custom/multipart",
        &[("content-type", "multipart/form-data; boundary=BOUNDARY")],
        body,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        body_json(response).await,
        json!({
            "title": "hello",
            "fileName": "a.txt",
            "contentType": "text/plain",
            "fileBody": "file-body",
        })
    );
}

async fn path_params(context: RouteContext) -> Result<Response, ferrobase_api::ApiError> {
    Ok(Response::json(json!({
        "id": context.param("id")?,
        "params": context.params(),
    })))
}

async fn wildcard_params(context: RouteContext) -> Result<Response, ferrobase_api::ApiError> {
    Ok(Response::json(json!({
        "path": context.param("path")?,
        "star": context.param("*")?,
    })))
}

async fn missing_param(context: RouteContext) -> Response {
    match context.param("nope") {
        Ok(value) => Response::text(value.to_owned()),
        Err(error) => Response::error(error),
    }
}

#[tokio::test]
async fn path_params_and_catch_all_wildcards_are_resolved() {
    let router = router_with(|table| {
        table.get("/custom/items/{id}", path_params);
        table.get("/custom/files/{*path}", wildcard_params);
        table.get("/custom/missing", missing_param);
    })
    .await;

    let response = send(&router, Method::GET, "/custom/items/42", &[], Body::empty()).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        body_json(response).await,
        json!({ "id": "42", "params": { "id": "42" } })
    );

    let response = send(
        &router,
        Method::GET,
        "/custom/files/a/b/c.txt",
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        body_json(response).await,
        json!({ "path": "a/b/c.txt", "star": "a/b/c.txt" })
    );

    // A handler bug (wrong parameter name) is a typed PB error, never a panic.
    let response = send(&router, Method::GET, "/custom/missing", &[], Body::empty()).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_json(response).await;
    assert_pb_error(&body, 500, "Missing route parameter `nope`.");
}

/// Builds an app with a superuser and a regular auth record plus their tokens.
async fn auth_app(label: &str) -> (Arc<App>, String, String) {
    let app = test_app(label).await;

    app.db()
        .with_write(|conn| {
            conn.execute(
                "INSERT INTO `_superusers`
                    (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                 VALUES ('su_router', '', 'su_token_key', 'su@test.local', 0, 1,
                         '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                [],
            )?;
            Ok(())
        })
        .await
        .expect("insert superuser");

    let superuser_token = mint_token(&app, "_superusers", "su_router", "su_token_key");

    let mut accounts = Collection::new_auth("accounts");
    accounts.ensure_timestamps();
    if let Ok(options) = accounts.options.as_auth_mut() {
        options.auth_rule = Some(String::new());
    }
    let Some(app) = Arc::into_inner(app) else {
        panic!("sole app handle");
    };
    app.save_collection(&mut accounts, None)
        .await
        .expect("save accounts collection");

    app.db()
        .with_write(|conn| {
            conn.execute(
                "INSERT INTO `accounts`
                    (id, email, password, tokenKey, verified, emailVisibility, created, updated)
                 VALUES ('acc_router', 'user@test.local', '', 'user_token_key', 1, 0,
                         '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                [],
            )?;
            Ok(())
        })
        .await
        .expect("insert account");

    let user_token = mint_token(&app, "accounts", "acc_router", "user_token_key");
    (Arc::new(app), superuser_token, user_token)
}

fn mint_token(app: &App, collection_name: &str, record_id: &str, token_key: &str) -> String {
    let collection = app.collection(collection_name).expect("collection");
    let secret = collection
        .options
        .as_auth()
        .expect("auth options")
        .auth_token
        .secret
        .clone();
    let claims = ferrobase_auth::jwt::auth_claims(record_id, collection.id.clone());
    ferrobase_auth::jwt::sign_for(
        claims,
        &format!("{token_key}{secret}"),
        Duration::from_secs(3600),
        ferrobase_auth::now_unix(),
    )
    .expect("sign token")
}

async fn record_probe(context: RouteContext) -> Result<Response, ferrobase_api::ApiError> {
    let auth = context.require_auth()?;
    Ok(Response::json(json!({
        "id": auth.record.id,
        "collection": auth.record.collection_name,
        "superuser": auth.record.is_superuser(),
    })))
}

async fn superuser_probe(context: RouteContext) -> Result<Response, ferrobase_api::ApiError> {
    let auth = context.require_superuser()?;
    Ok(Response::json(json!({ "id": auth.record.id })))
}

#[tokio::test]
async fn route_auth_policies_return_pb_statuses_and_messages() {
    let (app, superuser_token, user_token) = auth_app("auth").await;

    let mut builder = ServerBuilder::new(app);
    builder
        .route_table()
        .get("/custom/record", record_probe)
        .with_auth(RouteAuth::Record);
    builder
        .route_table()
        .get("/custom/superuser", superuser_probe)
        .with_auth(RouteAuth::Superuser);
    let router = builder.build().expect("router");

    // No token: both policies produce the PocketBase 401 envelope.
    for path in ["/custom/record", "/custom/superuser"] {
        let response = send(&router, Method::GET, path, &[], Body::empty()).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body = body_json(response).await;
        assert_pb_error(
            &body,
            401,
            "The request requires valid record authorization token.",
        );
    }

    // A regular record can use `Record` routes and is forbidden from
    // `Superuser` routes.
    let response = send(
        &router,
        Method::GET,
        "/custom/record",
        &[("authorization", user_token.as_str())],
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        body_json(response).await,
        json!({ "id": "acc_router", "collection": "accounts", "superuser": false })
    );

    let response = send(
        &router,
        Method::GET,
        "/custom/superuser",
        &[("authorization", user_token.as_str())],
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = body_json(response).await;
    assert_pb_error(
        &body,
        403,
        "The authorized record is not allowed to perform this action.",
    );

    // The superuser token passes both policies.
    for path in ["/custom/record", "/custom/superuser"] {
        let response = send(
            &router,
            Method::GET,
            path,
            &[("authorization", superuser_token.as_str())],
            Body::empty(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }
}

async fn response_json() -> Response {
    Response::json(json!({ "ok": true }))
}

async fn response_json_status() -> Response {
    Response::json_status(StatusCode::CREATED, json!({ "created": true }))
}

async fn response_text() -> Response {
    Response::text("hello")
}

async fn response_bytes() -> Response {
    Response::bytes(StatusCode::CREATED, "image/png", b"\x89PNG")
}

async fn response_empty() -> Response {
    Response::empty()
}

async fn response_no_content() -> Response {
    Response::no_content()
}

async fn response_redirect() -> Response {
    Response::redirect("/elsewhere")
}

async fn response_header() -> Response {
    Response::json(json!({ "ok": true })).header(header::HeaderName::from_static("x-test"), "yes")
}

async fn response_sse() -> Response {
    Response::sse(futures_util::stream::iter(vec![
        Ok::<Event, Infallible>(Event::default().data("tick")),
        Ok::<Event, Infallible>(Event::default().data("tock")),
    ]))
}

#[tokio::test]
async fn response_helpers_set_status_headers_and_content_length() {
    let router = router_with(|table| {
        table.get("/custom/resp/json", response_json);
        table.get("/custom/resp/json-status", response_json_status);
        table.get("/custom/resp/text", response_text);
        table.get("/custom/resp/bytes", response_bytes);
        table.get("/custom/resp/empty", response_empty);
        table.get("/custom/resp/no-content", response_no_content);
        table.get("/custom/resp/redirect", response_redirect);
        table.get("/custom/resp/header", response_header);
        table.get("/custom/resp/sse", response_sse);
    })
    .await;

    let response = send(
        &router,
        Method::GET,
        "/custom/resp/json",
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header_str(response.headers(), header::CONTENT_TYPE.as_str()),
        Some("application/json")
    );
    assert_eq!(
        header_str(response.headers(), header::CONTENT_LENGTH.as_str()),
        Some("11")
    );
    assert_eq!(body_text(response).await, r#"{"ok":true}"#);

    // HEAD is served by the GET handler with the same headers but no body.
    let response = send(
        &router,
        Method::HEAD,
        "/custom/resp/text",
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header_str(response.headers(), header::CONTENT_TYPE.as_str()),
        Some("text/plain; charset=utf-8")
    );
    assert_eq!(
        header_str(response.headers(), header::CONTENT_LENGTH.as_str()),
        Some("5")
    );
    assert!(body_bytes(response).await.is_empty());

    let response = send(
        &router,
        Method::GET,
        "/custom/resp/json-status",
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);

    let response = send(
        &router,
        Method::GET,
        "/custom/resp/bytes",
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        header_str(response.headers(), header::CONTENT_TYPE.as_str()),
        Some("image/png")
    );
    assert_eq!(
        header_str(response.headers(), header::CONTENT_LENGTH.as_str()),
        Some("4")
    );
    assert_eq!(body_bytes(response).await.as_slice(), b"\x89PNG");

    let response = send(
        &router,
        Method::GET,
        "/custom/resp/empty",
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header_str(response.headers(), header::CONTENT_LENGTH.as_str()),
        Some("0")
    );
    assert!(body_bytes(response).await.is_empty());

    // 204 must not carry `Content-Length` (RFC 9110).
    let response = send(
        &router,
        Method::GET,
        "/custom/resp/no-content",
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(
        response.headers().get(header::CONTENT_LENGTH).is_none(),
        "204 responses must not include Content-Length"
    );
    assert!(body_bytes(response).await.is_empty());

    let response = send(
        &router,
        Method::GET,
        "/custom/resp/redirect",
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        header_str(response.headers(), header::LOCATION.as_str()),
        Some("/elsewhere")
    );

    let response = send(
        &router,
        Method::GET,
        "/custom/resp/header",
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(header_str(response.headers(), "x-test"), Some("yes"));

    let response = send(&router, Method::GET, "/custom/resp/sse", &[], Body::empty()).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header_str(response.headers(), header::CONTENT_TYPE.as_str()),
        Some("text/event-stream")
    );
    assert!(
        response.headers().get(header::CONTENT_LENGTH).is_none(),
        "streaming responses must not advertise a Content-Length"
    );
    let body = body_text(response).await;
    assert!(body.contains("data: tick"), "{body:?}");
    assert!(body.contains("data: tock"), "{body:?}");
}

async fn any_method(context: RouteContext) -> Response {
    Response::json(json!({ "method": context.method().as_str() }))
}

async fn ping() -> &'static str {
    "pong"
}

#[tokio::test]
async fn any_and_method_sets_dispatch_every_registered_method() {
    let router = router_with(|table| {
        table.any("/custom/any", any_method);
        table.route(
            MethodSet::GET.union(MethodSet::POST),
            "/custom/multi",
            any_method,
        );
    })
    .await;

    for method in [Method::GET, Method::POST, Method::PUT, Method::DELETE] {
        let response = send(&router, method.clone(), "/custom/any", &[], Body::empty()).await;
        assert_eq!(response.status(), StatusCode::OK, "{method}");
        assert_eq!(
            body_json(response).await,
            json!({ "method": method.as_str() })
        );
    }

    for method in [Method::GET, Method::POST] {
        let response = send(&router, method.clone(), "/custom/multi", &[], Body::empty()).await;
        assert_eq!(response.status(), StatusCode::OK, "{method}");
    }
    let response = send(&router, Method::DELETE, "/custom/multi", &[], Body::empty()).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn duplicate_any_and_conflicting_sets_are_build_errors() {
    // `any(...)` covers GET, so an explicit GET conflicts.
    let app = test_app("any-get").await;
    let mut builder = ServerBuilder::new(app);
    builder.route_table().any("/custom/dup-any", ping);
    builder.route_table().get("/custom/dup-any", ping);
    assert_eq!(
        builder.build().expect_err("conflict"),
        BuildError::DuplicateRoute {
            method: "GET".to_owned(),
            path: "/custom/dup-any".to_owned(),
        }
    );

    // Two `any(...)` handlers conflict on the first concrete method.
    let app = test_app("any-any").await;
    let mut builder = ServerBuilder::new(app);
    builder.route_table().any("/custom/twice", ping);
    builder.route_table().any("/custom/twice", ping);
    assert_eq!(
        builder.build().expect_err("conflict"),
        BuildError::DuplicateRoute {
            method: "GET".to_owned(),
            path: "/custom/twice".to_owned(),
        }
    );

    // GET implies HEAD, so registering both is a conflict too.
    let app = test_app("get-head").await;
    let mut builder = ServerBuilder::new(app);
    builder.route_table().get("/custom/head", ping);
    builder.route_table().head("/custom/head", ping);
    assert_eq!(
        builder.build().expect_err("conflict"),
        BuildError::DuplicateRoute {
            method: "HEAD".to_owned(),
            path: "/custom/head".to_owned(),
        }
    );

    // An empty method set is a typed error, not an unreachable route.
    let app = test_app("empty-set").await;
    let mut builder = ServerBuilder::new(app);
    builder
        .route_table()
        .route(MethodSet::EMPTY, "/custom/empty", ping);
    assert_eq!(
        builder.build().expect_err("empty set"),
        BuildError::EmptyMethodSet {
            path: "/custom/empty".to_owned(),
        }
    );
}

#[tokio::test]
async fn trailing_slash_pair_is_reported_but_builds() {
    // `route_decl`'s detector normalises a trailing `/` away, so `/x` and `/x/`
    // collapse to one `(method, path)` key and are reported as `DuplicatePath`
    // (pinned by `route_decl::tests::duplicate_path_is_reported`). The build
    // does **not** reject the pair: `parse_path` strips exactly one trailing
    // slash for trie validation and axum keeps the two patterns as separate
    // routes. The docs state this split explicitly, so the guard is that both
    // install and the build succeeds — turning it into a build error would
    // contradict the documented behaviour.
    let app = test_app("trailing-slash").await;
    let mut builder = ServerBuilder::new(app);
    builder.route_table().get("/custom/trailing", ping);
    builder.route_table().get("/custom/trailing/", ping);

    let manifest = builder.manifest();
    assert!(
        manifest.find(&Method::GET, "/custom/trailing").is_some(),
        "the bare form must be installed"
    );
    assert!(
        manifest.find(&Method::GET, "/custom/trailing/").is_some(),
        "the trailing-slash form must be installed alongside it"
    );

    let router = builder
        .build()
        .expect("detect_conflicts reports DuplicatePath; the build must not reject it");
    for path in ["/custom/trailing", "/custom/trailing/"] {
        let response = send(&router, Method::GET, path, &[], Body::empty()).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }
}

#[tokio::test]
async fn get_routes_are_listed_as_get_and_head() {
    let app = test_app("manifest").await;
    let mut builder = ServerBuilder::new(app);
    builder.route_table().get("/custom/ping", ping);
    let manifest = builder.manifest();
    assert!(
        manifest.find(&Method::GET, "/custom/ping").is_some(),
        "GET must be registered"
    );
    assert!(
        manifest.find(&Method::HEAD, "/custom/ping").is_some(),
        "GET implies HEAD in the manifest"
    );
    let entry = manifest.find(&Method::GET, "/custom/ping").expect("entry");
    assert_eq!(entry.methods, MethodSet::GET.union(MethodSet::HEAD));
}

async fn echo_bytes(mut context: RouteContext) -> Result<Response, ferrobase_api::ApiError> {
    let bytes = context.bytes().await?;
    Ok(Response::bytes(
        StatusCode::OK,
        "application/octet-stream",
        bytes,
    ))
}

#[tokio::test]
async fn route_body_limit_returns_the_pb_413_envelope() {
    let router = router_with(|table| {
        table.post("/custom/limit", echo_bytes).body_limit(8);
    })
    .await;

    // Declared Content-Length over the limit is rejected before the handler.
    let response = send(
        &router,
        Method::POST,
        "/custom/limit",
        &[("content-length", "9")],
        "123456789",
    )
    .await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = body_json(response).await;
    assert_pb_error(&body, 413, TOO_LARGE);

    // A streamed body without a declared length is capped while reading.
    let response = send(
        &router,
        Method::POST,
        "/custom/limit",
        &[("content-type", "application/octet-stream")],
        "1234567890123456",
    )
    .await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = body_json(response).await;
    assert_pb_error(&body, 413, TOO_LARGE);

    // At the limit the handler still runs and sees the body.
    let response = send(
        &router,
        Method::POST,
        "/custom/limit",
        &[("content-type", "application/octet-stream")],
        "12345678",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_bytes(response).await.as_slice(), b"12345678");
}

async fn inspect_request(mut context: RouteContext) -> Result<Response, ferrobase_api::ApiError> {
    let content_type = context.content_type().map(str::to_owned);
    let cookie = context.cookie("session").map(str::to_owned);
    let bytes = context.bytes().await?;
    // The cached body survives repeated bindings.
    let again = context.bytes().await?;
    Ok(Response::json(json!({
        "contentType": content_type,
        "cookie": cookie,
        "body": String::from_utf8_lossy(&bytes),
        "cached": again == bytes,
        "len": context.body_bytes().map(Bytes::len),
    })))
}

#[tokio::test]
async fn header_cookie_and_cached_body_helpers_work() {
    let router = router_with(|table| {
        table.post("/custom/inspect", inspect_request);
    })
    .await;

    let response = send(
        &router,
        Method::POST,
        "/custom/inspect",
        &[
            ("content-type", "text/plain"),
            ("cookie", "theme=dark; session=abc123"),
        ],
        "payload",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        body_json(response).await,
        json!({
            "contentType": "text/plain",
            "cookie": "abc123",
            "body": "payload",
            "cached": true,
            "len": 7,
        })
    );
}

#[tokio::test]
async fn route_spec_installs_handler_auth_and_manifest_name() {
    let app = test_app("route-spec").await;
    let mut builder = ServerBuilder::new(app);
    builder.route_spec(
        RouteSpec::get("/custom/spec", || async { "from-spec" })
            .with_auth(RouteAuth::None)
            .named("custom.spec"),
    );
    let manifest = builder.manifest();
    assert!(
        manifest
            .entries()
            .iter()
            .any(|route| route.path == "/custom/spec"
                && route.name.as_deref() == Some("custom.spec")),
        "RouteSpec must feed the same manifest: {manifest:?}"
    );

    let response = builder
        .build()
        .expect("build router")
        .oneshot(
            Request::builder()
                .uri("/custom/spec")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.into_body().collect().await.unwrap().to_bytes(),
        "from-spec"
    );
}

// ---------------------------------------------------------------------------
// Request-level middleware (`Router.BindFunc`)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn global_bind_func_wraps_every_route_in_registration_order() {
    let app = test_app("bind-func").await;
    let mut builder = ServerBuilder::new(app);

    let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    for name in ["first", "second"] {
        let order = std::sync::Arc::clone(&order);
        builder.route_table().bind_func(move |event| {
            let path = event.path().to_owned();
            order.lock().unwrap().push(format!("{name}:{path}"));
            async move {
                let mut response = event.next().await;
                response
                    .headers_mut()
                    .insert("x-request-middleware", "seen".parse().unwrap());
                response
            }
        });
    }
    builder.route_table().get("/custom/ping", ping);
    let router = builder.build().expect("router");

    // The built-in routes are wrapped too (PocketBase binds on the root router).
    let response = send(&router, Method::GET, "/api/health", &[], Body::empty()).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("x-request-middleware")
            .expect("global middleware must run for built-in routes"),
        "seen"
    );

    let response = send(&router, Method::GET, "/custom/ping", &[], Body::empty()).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("x-request-middleware")
            .expect("global middleware must run for custom routes"),
        "seen"
    );
    assert_eq!(
        *order.lock().unwrap(),
        vec![
            "first:/api/health".to_owned(),
            "second:/api/health".to_owned(),
            "first:/custom/ping".to_owned(),
            "second:/custom/ping".to_owned(),
        ],
        "first registered middleware must run first"
    );
}

#[tokio::test]
async fn bind_func_can_short_circuit_and_route_bind_func_is_scoped() {
    let app = test_app("bind-func-short").await;
    let mut builder = ServerBuilder::new(app);
    builder.route_table().bind_func(|event| async move {
        if event.path() == "/custom/blocked" {
            return ferrobase_api::ApiError::forbidden("blocked by middleware").into_response();
        }
        event.next().await
    });
    builder.route_table().get("/custom/open", ping);
    builder.route_table().get("/custom/blocked", ping);
    builder
        .route_table()
        .get("/custom/scoped", ping)
        .bind_func(|event| async move {
            let mut response = event.next().await;
            response
                .headers_mut()
                .insert("x-scoped", "yes".parse().unwrap());
            response
        });
    let router = builder.build().expect("router");

    let response = send(&router, Method::GET, "/custom/blocked", &[], Body::empty()).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body_json(response).await,
        json!({"status": 403, "message": "Blocked by middleware.", "data": {}})
    );

    let response = send(&router, Method::GET, "/custom/open", &[], Body::empty()).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response.headers().get("x-scoped").is_none(),
        "route middleware must not leak to sibling routes"
    );

    let response = send(&router, Method::GET, "/custom/scoped", &[], Body::empty()).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("x-scoped").unwrap(), "yes");
}

// ---------------------------------------------------------------------------
// Auth token from the `pb_auth` cookie
// ---------------------------------------------------------------------------

#[tokio::test]
async fn auth_token_is_loaded_from_the_pb_auth_cookie() {
    let (app, _superuser_token, user_token) = auth_app("cookie-auth").await;
    let mut builder = ServerBuilder::new(app);
    builder
        .route_table()
        .get("/custom/record", record_probe)
        .with_auth(RouteAuth::Record);
    let router = builder.build().expect("router");

    let cookie = format!("pb_auth={user_token}");
    let response = send(
        &router,
        Method::GET,
        "/custom/record",
        &[("cookie", cookie.as_str())],
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        body_json(response).await,
        json!({ "id": "acc_router", "collection": "accounts", "superuser": false })
    );

    // A malformed/expired cookie is treated as a guest token: 401, never 500.
    for value in ["garbage", "pb_auth=; session=1", "pb_auth=not-a-token"] {
        let response = send(
            &router,
            Method::GET,
            "/custom/record",
            &[("cookie", value)],
            Body::empty(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{value}");
    }

    // `Authorization` always wins over the cookie.
    let response = send(
        &router,
        Method::GET,
        "/custom/record",
        &[
            ("cookie", "pb_auth=garbage"),
            ("authorization", user_token.as_str()),
        ],
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
}

// ---------------------------------------------------------------------------
// Per-route rate limit
// ---------------------------------------------------------------------------

async fn limited_router() -> Router {
    let app = test_app("route-rate-limit").await;
    let mut builder = ServerBuilder::new(app);
    builder
        .route_table()
        .get("/custom/limited", ping)
        .rate_limit(2, Duration::from_secs(60));
    builder.build().expect("router")
}

fn request_from(uri: &str, ip: [u8; 4]) -> Request<Body> {
    let mut request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(std::net::SocketAddr::from((ip, 1234))));
    request
}

#[tokio::test]
async fn route_rate_limit_counts_by_real_ip_and_returns_429() {
    let router = limited_router().await;

    for expected in [StatusCode::OK, StatusCode::OK] {
        let response = router
            .clone()
            .oneshot(request_from("/custom/limited", [203, 0, 113, 9]))
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }

    let response = router
        .clone()
        .oneshot(request_from("/custom/limited", [203, 0, 113, 9]))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        body_json(response).await,
        json!({"status": 429, "message": "Too Many Requests.", "data": {}})
    );

    // Another client has its own window.
    let response = router
        .oneshot(request_from("/custom/limited", [198, 51, 100, 7]))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}
