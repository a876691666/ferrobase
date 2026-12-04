// id: auth-010
// source: iamelevich/pocketbase-plugin-telegram-auth
//         https://github.com/iamelevich/pocketbase-plugin-telegram-auth/blob/264ef7d749e54fb5088c93ffbcf1117d543b914e/plugin.go#L173-L191
//         (MIT, 264ef7d749e54fb5088c93ffbcf1117d543b914e)
// license: MIT, commit 264ef7d749e54fb5088c93ffbcf1117d543b914e
// pb_ref: plugin.go:173-191 (`form, getFormErr := p.GetForm(fallbackAuthRecord)`,
//         `e.BindBody(form)`, `record, _, submitErr := form.Submit()`, `meta :=
//         map[string]any{"isNew": record.IsNew()}`, `return
//         apis.RecordAuthResponse(e, record, "telegram", meta)`).
//
// design intent (from the PocketBase source): the plugin adds its own login
// endpoint. The endpoint resolves/creates the auth record, then answers with
// PocketBase's shared `apis.RecordAuthResponse` payload, passing the auth method
// name and a `meta` object (`isNew`). A custom login must produce the same
// `{token, record, meta}` shape as the built-in auth methods, with a token the
// built-in `/auth-refresh` accepts; the collection `authRule` still gates it.
//
// Ferrobase mapping: `ferrobase_api::auth_api::record_auth_response` is the
// public `RecordAuthResponse` equivalent. It enforces the superuser IP
// whitelist, the collection `authRule`, signs the refreshable token with
// `issue_token`, fires `OnRecordAuthRequest`, and serializes `{token, record,
// meta}`. `RecordAuthRequest::from_http` captures the request metadata; the
// custom route is mounted on the real `ServerBuilder`.
//
// deferred: the Telegram login form itself (network provider validation). The
// shared auth-response contract is the row's subject and is asserted fully.

use std::net::SocketAddr;
use std::time::Duration;

use ferrobase_api::ApiError;
use ferrobase_api::auth_api::{RecordAuthRequest, RecordAuthResponseOptions, record_auth_response};
use ferrobase_api::record_service::RecordAppExt;
use ferrobase_api::server::{Response, RouteContext, ServerBuilder};
use ferrobase_testkit::{Reply, TestApp, request};
use http::{HeaderMap, Method, StatusCode};
use serde_json::Value;
use tokio::sync::oneshot;

use super::*;

/// Password the harness registers/logs in with.
const CORPUS_PASSWORD: &str = "corpus-password";

async fn telegram_auth(mut context: RouteContext) -> Result<Response, ApiError> {
    // `e.BindBody(form)`: the plugin's JSON body carries the resolved record id.
    let body: Value = context.json().await?;
    let record_id = body
        .get("recordId")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request("Failed to read request data"))?
        .to_owned();
    let collection = context
        .app()
        .collection("accounts")
        .ok_or_else(|| ApiError::internal("missing accounts collection"))?
        .as_ref()
        .clone();

    // The plugin resolves/creates the record through the form pipeline first;
    // a missing record is its `404`, not the token-signing failure below.
    let record = context
        .app()
        .record_service()
        .find_by_id(&collection, &record_id)
        .await?
        .ok_or_else(ApiError::not_found)?;
    let record_id = record.id().to_owned();

    // `apis.RecordAuthResponse(e, record, "telegram", map{"isNew": ...})`
    let request = RecordAuthRequest::from_http(context.app(), context.request());
    let options = RecordAuthResponseOptions {
        auth_method: "telegram",
        meta: Some(json!({ "isNew": false })),
        expand: None,
        mfa_id: None,
        request: Some(request),
        auth: context.auth(),
    };
    record_auth_response(context.app().clone(), &collection, &record_id, options)
        .await
        .map(Response::from_axum)
}

/// Minimal real server around a custom `RouteTable` (the auth group normally
/// uses `TestServer`, which only mounts the built-in router).
struct CustomServer {
    base_url: String,
    shutdown: Option<oneshot::Sender<()>>,
    join: tokio::task::JoinHandle<Result<(), ferrobase_api::server::ServeError>>,
}

impl CustomServer {
    async fn start(app: &TestApp) -> Self {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let addr: SocketAddr = listener.local_addr().expect("addr");
        let (shutdown, receiver) = oneshot::channel();
        let mut builder = ServerBuilder::new(app.app_arc());
        builder.listener(move || Ok(listener));
        builder
            .route_table()
            .post("/api/custom/telegram-auth", telegram_auth);
        let join = tokio::spawn(builder.serve_with_shutdown(async move {
            let _ = receiver.await;
        }));
        for _ in 0..100 {
            if tokio::net::TcpStream::connect(addr).await.is_ok() {
                return Self {
                    base_url: format!("http://{addr}"),
                    shutdown: Some(shutdown),
                    join,
                };
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("custom auth server never accepted");
    }

    async fn post(&self, path: &str, body: Value) -> Reply {
        request(
            &self.base_url,
            Method::POST,
            path,
            Some(body),
            HeaderMap::new(),
        )
        .await
    }

    async fn shutdown(self) {
        if let Some(shutdown) = self.shutdown {
            let _ = shutdown.send(());
        }
        self.join
            .await
            .expect("server task")
            .expect("graceful stop");
    }
}

#[tokio::test]
async fn auth_010_custom_auth_endpoint_returns_a_record_auth_response() {
    let app = crate::boot().await;
    create_auth_collection(&app, "accounts").await;
    let record = register_user(&app, "accounts", "auth010@corpus.local", CORPUS_PASSWORD).await;
    let record_id = record["id"].as_str().expect("created record id").to_owned();

    let server = CustomServer::start(&app).await;
    let reply = server
        .post(
            "/api/custom/telegram-auth",
            json!({ "recordId": record_id }),
        )
        .await;

    // The shared auth response: `{token, record, meta}` on 200.
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["meta"], json!({ "isNew": false }));
    assert_eq!(body["record"]["id"], record_id.as_str());
    assert_eq!(body["record"]["collectionName"], "accounts");
    assert_eq!(body["record"]["email"], "auth010@corpus.local");
    let token = body["token"]
        .as_str()
        .expect("the custom endpoint issued a token")
        .to_owned();

    // The token is a real refreshable auth token: `/auth-refresh` accepts it,
    // exactly like a built-in login response.
    let reply = post_json_authorized(
        &app,
        "/api/collections/accounts/auth-refresh",
        json!({}),
        &token,
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "auth-refresh: {}",
        reply.text()
    );
    assert_eq!(reply.json()["record"]["id"], record_id.as_str());
    assert!(
        reply.json()["token"]
            .as_str()
            .is_some_and(|value| !value.is_empty()),
        "auth-refresh issues a fresh token"
    );

    // The record token also authenticates the record API.
    let reply = get_authorized(
        &app,
        &format!("/api/collections/accounts/records/{record_id}"),
        &token,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "record: {}", reply.text());
    assert_eq!(reply.json()["id"], record_id.as_str());

    // A missing record is the shared auth response's 404, not a 500.
    let reply = server
        .post(
            "/api/custom/telegram-auth",
            json!({ "recordId": "doesnotexist001" }),
        )
        .await;
    assert_eq!(
        reply.status,
        StatusCode::NOT_FOUND,
        "body: {}",
        reply.text()
    );

    // A body without the record id is the plugin's 400.
    let reply = server.post("/api/custom/telegram-auth", json!({})).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.json()["message"], "Failed to read request data.");

    server.shutdown().await;
}
