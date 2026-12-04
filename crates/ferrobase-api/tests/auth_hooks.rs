//! Auth request hook (`on_record_auth_*` / `on_record_request_otp_request`)
//! integration tests.
//!
//! PocketBase wires six runtime hooks around the record-auth endpoints:
//! `OnRecordAuthRequest`, `OnRecordAuthWithPasswordRequest`,
//! `OnRecordAuthWithOTPRequest`, `OnRecordAuthRefreshRequest`,
//! `OnRecordRequestOTPRequest` and `OnRecordAuthWithOAuth2Request`. Ferrobase
//! fires them from `auth_api.rs`, `otp_api.rs` and `oauth2_api.rs` through the
//! shared `auth_hooks` helpers, with one typed event per slot (the `Captured`
//! impls below map each payload to its [`AuthFlow`]) tagged by the auth
//! collection name **and** id.
//!
//! These tests pin the contract end to end through the real router: every hook
//! fires exactly once per flow with the expected payload, the documented fields
//! are read back by the handler (a replaced password/token/meta/record changes
//! what happens next, while a rewritten password-auth `identity` stays
//! informational like PocketBase), a handler error becomes PocketBase's generic
//! `400` envelope, tag filtering matches both the collection name and its id,
//! and a handler that writes a response before `next()` makes the auth-response
//! flows answer with that response only — no token or record is appended
//! (`apis/record_helpers.go:72`).

mod common;

use common::unique_dir;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ferrobase_api::auth_api::{RecordAuthRequest, RecordAuthResponseOptions, record_auth_response};
use ferrobase_api::oauth2_api::{BoxFuture, OAuth2Client, OAuth2ClientHandle};
use ferrobase_api::{HookResponseExt, router, router_with_custom};
use ferrobase_auth::jwt;
use ferrobase_auth::oauth2::{OAuth2Provider, OAuth2User, ProviderDefaults, TokenResponse};
use ferrobase_auth::otp::verify_otp;
use ferrobase_auth::password::hash_password_with_cost;
use ferrobase_auth::providers::AuthProviders;
use ferrobase_core::hooks::hook_error;
use ferrobase_core::{
    App, AuthFlow, ChainEvent, Config, Error, ModelAction, ModelErrorEvent, ModelEvent, ModelValue,
    RecordAuthRefreshRequestEvent, RecordAuthRequestEvent, RecordAuthWithOAuth2RequestEvent,
    RecordAuthWithOtpRequestEvent, RecordAuthWithPasswordRequestEvent,
    RecordRequestOtpRequestEvent,
};
use ferrobase_jobs::mailer::{Mailer, MemoryMailer};
use ferrobase_schema::{OAuth2ProviderConfig, quote_identifier};
use http_body_util::BodyExt;
use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Value, json};
use tower::ServiceExt;

const USERS: &str = "users";
const GENERIC_HOOK_MESSAGE: &str = "Something went wrong while processing your request.";

/// One captured auth hook event, flattened for assertions.
#[derive(Clone, Debug)]
struct Seen {
    flow: AuthFlow,
    collection: String,
    collection_id: String,
    record_id: Option<String>,
    identity: Option<String>,
    identity_field: Option<String>,
    password: Option<String>,
    token: Option<String>,
    otp_id: Option<String>,
    otp_sent_to: Option<String>,
    provider: Option<String>,
    is_new_record: bool,
    meta: Value,
    actor_id: Option<String>,
    context: String,
}

type Log = Arc<Mutex<Vec<Seen>>>;

fn new_log() -> Log {
    Arc::new(Mutex::new(Vec::new()))
}

/// Flattens one typed auth hook payload for assertions.
///
/// Each slot now owns its event struct, so this maps every struct to the
/// [`AuthFlow`] it represents and reads the shared fields.
trait Captured {
    fn seen(&self) -> Seen;
}

macro_rules! capture_event {
    ($event:ty, $flow:expr) => {
        impl Captured for $event {
            fn seen(&self) -> Seen {
                Seen {
                    flow: $flow,
                    collection: self.collection.name.clone(),
                    collection_id: self.collection.id.clone(),
                    record_id: self
                        .record
                        .as_ref()
                        .map(|record| record.id().to_owned())
                        .filter(|id| !id.is_empty()),
                    identity: self.identity.clone(),
                    identity_field: self.identity_field.clone(),
                    password: self.password.clone(),
                    token: self.token.clone(),
                    otp_id: self
                        .otp
                        .as_ref()
                        .map(|otp| otp.id().to_owned())
                        .filter(|id| !id.is_empty()),
                    otp_sent_to: self
                        .otp
                        .as_ref()
                        .map(|otp| otp.get_str("sentTo"))
                        .filter(|sent_to| !sent_to.is_empty()),
                    provider: self.provider.clone(),
                    is_new_record: self.is_new_record,
                    meta: self.meta.clone(),
                    actor_id: self.actor.as_ref().map(|actor| actor.id.clone()),
                    context: self.context.context.clone(),
                }
            }
        }
    };
}

capture_event!(RecordAuthRequestEvent, AuthFlow::Auth);
capture_event!(RecordAuthWithPasswordRequestEvent, AuthFlow::WithPassword);
capture_event!(RecordAuthWithOtpRequestEvent, AuthFlow::WithOtp);
capture_event!(RecordAuthRefreshRequestEvent, AuthFlow::Refresh);
capture_event!(RecordAuthWithOAuth2RequestEvent, AuthFlow::WithOAuth2);
capture_event!(RecordRequestOtpRequestEvent, AuthFlow::RequestOtp);

fn capture<E: Captured>(event: &E) -> Seen {
    event.seen()
}

macro_rules! bind_recorder {
    ($app:expr, $log:expr, $hook:ident) => {{
        let log = Arc::clone($log);
        $app.hooks_mut().$hook.bind(move |event| {
            let seen = capture(event);
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().unwrap().push(seen);
                event.next().await?;
                Ok(())
            })
        });
    }};
}

macro_rules! bind_tagged_recorder {
    ($app:expr, $log:expr, $hook:ident, $tag:expr) => {{
        let log = Arc::clone($log);
        $app.hooks_mut().$hook.bind_tagged($tag, 0, move |event| {
            let seen = capture(event);
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().unwrap().push(seen);
                event.next().await?;
                Ok(())
            })
        });
    }};
}

/// One captured generic-model (`ModelValue::Other`) hook event.
#[derive(Clone, Debug)]
struct SeenModel {
    phase: &'static str,
    table: String,
    action: ModelAction,
    id: String,
    value: Value,
    error: Option<String>,
}

type ModelLog = Arc<Mutex<Vec<SeenModel>>>;

fn capture_other_model(event: &mut ModelEvent, phase: &'static str) -> SeenModel {
    let value = match &event.model {
        ModelValue::Other { value, .. } => value.clone(),
        _ => Value::Null,
    };
    SeenModel {
        phase,
        table: event.table_name().to_owned(),
        action: event.action,
        id: event.model.model_id().to_owned(),
        value,
        error: None,
    }
}

fn capture_other_model_error(event: &mut ModelErrorEvent, phase: &'static str) -> SeenModel {
    let value = match &event.model {
        ModelValue::Other { value, .. } => value.clone(),
        _ => Value::Null,
    };
    SeenModel {
        phase,
        table: event.table_name().to_owned(),
        action: event.action,
        id: event.model.model_id().to_owned(),
        value,
        error: Some(event.error.clone()),
    }
}

/// Binds a recorder to a chained model slot for `_otps` and continues the
/// chain (PocketBase's `e.Next()`), so the write still runs.
macro_rules! bind_otp_model_recorder {
    ($app:expr, $log:expr, $hook:ident, $phase:expr) => {{
        let log = Arc::clone($log);
        $app.hooks_mut()
            .$hook
            .bind_tagged("_otps", 0, move |event| {
                let seen = capture_other_model(event, $phase);
                let log = Arc::clone(&log);
                Box::pin(async move {
                    log.lock().unwrap().push(seen);
                    event.next().await?;
                    Ok(())
                })
            });
    }};
}

/// Binds a recorder to a model after-error slot for `_otps` (not a chain).
macro_rules! bind_otp_model_error_recorder {
    ($app:expr, $log:expr, $hook:ident, $phase:expr) => {{
        let log = Arc::clone($log);
        $app.hooks_mut()
            .$hook
            .bind_tagged("_otps", 0, move |event| {
                let seen = capture_other_model_error(event, $phase);
                let log = Arc::clone(&log);
                Box::pin(async move {
                    log.lock().unwrap().push(seen);
                    Ok(())
                })
            });
    }};
}

fn model_phases(log: &ModelLog) -> Vec<&'static str> {
    log.lock().unwrap().iter().map(|seen| seen.phase).collect()
}

fn only_model_event(log: &ModelLog, phase: &'static str) -> SeenModel {
    let matches: Vec<SeenModel> = log
        .lock()
        .unwrap()
        .iter()
        .filter(|seen| seen.phase == phase)
        .cloned()
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one {phase} model event, got {:?}",
        model_phases(log)
    );
    matches.into_iter().next().unwrap()
}

/// Boots a fresh app with an OTP/OAuth2-enabled `users` collection, seeds the
/// given `(email, password)` auth records through SQL (bypassing the create
/// rules) and then runs `setup` so tests can bind hooks before the app is
/// shared.
struct TestServer {
    app: Arc<App>,
    router: Router,
    mailer: Arc<MemoryMailer>,
    /// Seeded record ids, in the order of the `accounts` argument.
    users: Vec<String>,
}

async fn test_server(
    label: &str,
    accounts: &[(&str, &str)],
    setup: impl FnOnce(&mut App),
) -> TestServer {
    let config = Config::new(unique_dir(label), "127.0.0.1:0".parse().unwrap(), true);
    let mut app = App::new(config);
    app.bootstrap().await.expect("bootstrap app");
    let mailer = Arc::new(MemoryMailer::new());
    app.set_mailer_override(Arc::clone(&mailer) as Arc<dyn Mailer>);

    // The system `users` collection starts with OTP and OAuth2 disabled.
    let mut collection = (*app.collection(USERS).expect("users")).clone();
    let old = collection.clone();
    {
        let options = collection.options.as_auth_mut().expect("auth options");
        options.otp.enabled = true;
        options.oauth2.enabled = true;
        options.oauth2.providers = Some(vec![github_config()]);
    }
    app.save_collection(&mut collection, Some(&old))
        .await
        .expect("configure users collection");

    let mut users = Vec::with_capacity(accounts.len());
    for (index, (email, password)) in accounts.iter().enumerate() {
        users.push(seed_auth_record(&app, email, password, index).await);
    }

    setup(&mut app);

    let app = Arc::new(app);
    let router = router(Arc::clone(&app));
    TestServer {
        app,
        router,
        mailer,
        users,
    }
}

fn github_config() -> OAuth2ProviderConfig {
    OAuth2ProviderConfig {
        pkce: None,
        name: "github".to_owned(),
        client_id: "client-id".to_owned(),
        client_secret: "client-secret".to_owned(),
        auth_url: "https://github.com/login/oauth/authorize".to_owned(),
        token_url: "https://github.com/login/oauth/access_token".to_owned(),
        user_info_url: "https://api.github.com/user".to_owned(),
        display_name: String::new(),
        extra: Map::new(),
    }
}

/// Seeds an auth record through SQL, mirroring PocketBase's stored columns.
async fn seed_auth_record(app: &App, email: &str, password: &str, index: usize) -> String {
    let id = format!("u{index:014}");
    let hash = hash_password_with_cost(password, 4).expect("hash password");
    let token_key = ferrobase_auth::random::random_string(50);
    let now = "2026-01-01 00:00:00.000Z";
    let sql = format!(
        "INSERT INTO {} (`id`, `password`, `tokenKey`, `email`, `emailVisibility`, `verified`, `created`, `updated`)
         VALUES (?1, ?2, ?3, ?4, 0, 0, ?5, ?5)",
        quote_identifier(USERS)
    );
    let values = [
        SqlValue::Text(id.clone()),
        SqlValue::Text(hash),
        SqlValue::Text(token_key),
        SqlValue::Text(email.to_owned()),
        SqlValue::Text(now.to_owned()),
    ];
    app.db()
        .with_write(move |conn| conn.execute(&sql, rusqlite::params_from_iter(values.iter())))
        .await
        .expect("seed auth record");
    id
}

async fn db_text(app: &App, sql: &str, id: &str) -> String {
    let sql = sql.to_owned();
    let id = id.to_owned();
    app.db()
        .with_conn(move |conn| conn.query_row(&sql, [id], |row| row.get::<_, String>(0)))
        .await
        .expect("query text")
}

async fn db_count(app: &App, sql: &str) -> i64 {
    let sql = sql.to_owned();
    app.db()
        .with_conn(move |conn| conn.query_row(&sql, [], |row| row.get::<_, i64>(0)))
        .await
        .expect("count rows")
}

/// Signs a refreshable record auth token for the seeded record.
async fn auth_header(app: &App, record_id: &str) -> String {
    let collection = app.collection(USERS).expect("users collection");
    let options = collection.options.as_auth().expect("auth options");
    let token_key = db_text(app, "SELECT tokenKey FROM users WHERE id = ?1", record_id).await;
    jwt::sign_record_token(
        jwt::auth_claims(record_id.to_owned(), collection.id.clone()),
        &token_key,
        &options.auth_token.secret,
        Duration::from_secs(3_600),
        ferrobase_auth::now_unix(),
    )
    .expect("sign auth token")
}

async fn send(
    server: &TestServer,
    method: Method,
    uri: &str,
    body: &str,
    token: Option<&str>,
    client: Option<OAuth2ClientHandle>,
) -> (StatusCode, Value) {
    send_router(&server.router, method, uri, body, token, client).await
}

/// Sends one request through an arbitrary router (the custom-route tests build
/// their own via `router_with_custom`).
async fn send_router(
    router: &Router,
    method: Method,
    uri: &str,
    body: &str,
    token: Option<&str>,
    client: Option<OAuth2ClientHandle>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, token);
    }
    let mut request = builder.body(Body::from(body.to_owned())).expect("request");
    if let Some(client) = client {
        request.extensions_mut().insert(client);
    }
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("router response");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("json response")
    };
    (status, value)
}

async fn post(server: &TestServer, uri: &str, body: Value) -> (StatusCode, Value) {
    send(server, Method::POST, uri, &body.to_string(), None, None).await
}

async fn post_auth(
    server: &TestServer,
    uri: &str,
    body: Value,
    token: &str,
) -> (StatusCode, Value) {
    send(
        server,
        Method::POST,
        uri,
        &body.to_string(),
        Some(token),
        None,
    )
    .await
}

async fn login(server: &TestServer, identity: &str, password: &str) -> (StatusCode, Value) {
    post(
        server,
        "/api/collections/users/auth-with-password",
        json!({ "identity": identity, "password": password }),
    )
    .await
}

fn events(log: &Log, flow: AuthFlow) -> Vec<Seen> {
    log.lock()
        .unwrap()
        .iter()
        .filter(|seen| seen.flow == flow)
        .cloned()
        .collect()
}

fn only_event(log: &Log, flow: AuthFlow) -> Seen {
    let matches = events(log, flow);
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one {flow:?} event, got {:?}",
        log.lock().unwrap()
    );
    matches.into_iter().next().unwrap()
}

fn assert_generic_400(status: StatusCode, body: &Value) {
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["status"], 400, "{body}");
    assert_eq!(body["message"], GENERIC_HOOK_MESSAGE, "{body}");
    assert_eq!(body["data"], json!({}), "{body}");
}

// ---------------------------------------------------------------------------
// OnRecordAuthWithPasswordRequest
// ---------------------------------------------------------------------------

/// The hook fires after the record lookup and before the password comparison:
/// replacing `password` changes which credential is verified. The event is
/// bound by the collection **id**, proving both accepted tags work.
#[tokio::test]
async fn auth_with_password_hook_mutates_the_verified_credentials() {
    // Baseline: without a handler only the stored password is accepted.
    let baseline = test_server("pw-baseline", &[("mut@test.local", "hook-secret")], |_| {}).await;
    assert_eq!(
        login(&baseline, "mut@test.local", "hook-secret").await.0,
        StatusCode::OK
    );
    assert_eq!(
        login(&baseline, "mut@test.local", "wrong-password").await.0,
        StatusCode::BAD_REQUEST
    );

    let log = new_log();
    let setup_log = Arc::clone(&log);
    let server = test_server("pw-hook", &[("mut@test.local", "hook-secret")], |app| {
        let users_id = app.collection(USERS).expect("users").id.clone();
        let log = Arc::clone(&setup_log);
        app.hooks_mut()
            .on_record_auth_with_password_request
            .bind_tagged(users_id, 0, move |event| {
                let seen = capture(event);
                // Normalize/replace the credentials under verification.
                event.password = Some("hook-secret".to_owned());
                let log = Arc::clone(&log);
                Box::pin(async move {
                    log.lock().unwrap().push(seen);
                    event.next().await?;
                    Ok(())
                })
            });
    })
    .await;

    // A wrong submitted password is verified as the replacement, so the login
    // succeeds only because the hook rewrote the credential before the check.
    let (status, body) = login(&server, "mut@test.local", "wrong-password").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["token"]
            .as_str()
            .is_some_and(|token| !token.is_empty())
    );
    // The stored password still works when submitted verbatim.
    assert_eq!(
        login(&server, "mut@test.local", "hook-secret").await.0,
        StatusCode::OK
    );

    let seen = events(&log, AuthFlow::WithPassword);
    assert_eq!(seen.len(), 2, "{seen:?}");
    for event in &seen {
        assert_eq!(event.collection, USERS);
        assert_eq!(
            event.record_id.as_deref(),
            Some(server.users[0].as_str()),
            "the event must carry the resolved record"
        );
        assert_eq!(event.identity.as_deref(), Some("mut@test.local"));
        assert_eq!(
            event.identity_field.as_deref(),
            Some(""),
            "no identityField was submitted"
        );
        assert_eq!(event.context, "password");
    }
    assert_eq!(seen[0].password.as_deref(), Some("wrong-password"));
    assert_eq!(seen[1].password.as_deref(), Some("hook-secret"));
}

/// Rewriting `identity` does **not** re-resolve the verified record:
/// PocketBase's callback reads `e.Record`, so the row resolved from the
/// submitted identity is the one whose password is verified and whose token is
/// signed. The rewritten `identity`/`identity_field` remain informational.
#[tokio::test]
async fn auth_with_password_hook_mutates_the_identity_without_switching_the_record() {
    let log = new_log();
    let setup_log = Arc::clone(&log);
    let server = test_server(
        "pw-identity",
        &[
            ("first@test.local", "first-password"),
            ("second@test.local", "second-password"),
        ],
        |app| {
            let users = app.collection(USERS).expect("users");
            bind_tagged_recorder!(
                app,
                &setup_log,
                on_record_auth_with_password_request,
                users.id.clone()
            );
            app.hooks_mut()
                .on_record_auth_with_password_request
                .bind_tagged(users.id.clone(), 0, move |event| {
                    if event.identity.as_deref() == Some("first@test.local") {
                        // Point the event at the other existing user. PocketBase
                        // keeps the record it already found, so this must not
                        // switch who is authenticated.
                        event.identity = Some("second@test.local".to_owned());
                        event.identity_field = Some("email".to_owned());
                    }
                    Box::pin(async move {
                        event.next().await?;
                        Ok(())
                    })
                });
        },
    )
    .await;

    // The submitted identity resolved `first` before the hook fired; the
    // rewritten `second@test.local` does not trigger a second lookup.
    let (status, body) = login(&server, "first@test.local", "first-password").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["record"]["id"], json!(server.users[0]));

    // The password is still verified against the pre-hook record: the other
    // user's password is rejected even though the event now names that user
    // (a re-resolution would have made this a successful `second` login).
    let (status, body) = login(&server, "first@test.local", "second-password").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["message"], json!("Failed to authenticate."), "{body}");

    // The preceding recorder observed the pre-hook payload (identity + record).
    let seen = events(&log, AuthFlow::WithPassword);
    assert_eq!(seen.len(), 2, "{seen:?}");
    for event in &seen {
        assert_eq!(event.identity.as_deref(), Some("first@test.local"));
        assert_eq!(event.identity_field.as_deref(), Some(""));
        assert_eq!(
            event.record_id.as_deref(),
            Some(server.users[0].as_str()),
            "the event must carry the record resolved from the submitted identity"
        );
    }
}

/// Pointing `identity` at another existing user (and even supplying that
/// user's password) cannot switch the authenticated record: PocketBase verifies
/// the password against the record resolved before the hook fired, so the login
/// fails instead of re-looking-up the new identity. The same hook is a no-op
/// when the submitted identity already is that user.
#[tokio::test]
async fn auth_with_password_hook_cannot_switch_to_another_existing_identity() {
    let server = test_server(
        "pw-identity-switch",
        &[
            ("first@test.local", "first-password"),
            ("second@test.local", "second-password"),
        ],
        |app| {
            let users = app.collection(USERS).expect("users");
            app.hooks_mut()
                .on_record_auth_with_password_request
                .bind_tagged(users.id.clone(), 0, move |event| {
                    event.identity = Some("second@test.local".to_owned());
                    event.password = Some("second-password".to_owned());
                    Box::pin(async move {
                        event.next().await?;
                        Ok(())
                    })
                });
        },
    )
    .await;

    // `first` was resolved and is verified against `first-password`, but the
    // hook replaced the password; the check now fails against first's hash.
    let (status, body) = login(&server, "first@test.local", "first-password").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["message"], json!("Failed to authenticate."), "{body}");
    assert_eq!(body["record"], Value::Null, "{body}");

    // Unchanged identity: the same rewrite is harmless and logs the user in.
    let (status, body) = login(&server, "second@test.local", "second-password").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["record"]["id"], json!(server.users[1]));
}

// ---------------------------------------------------------------------------
// OnRecordAuthRequest
// ---------------------------------------------------------------------------

/// The unified auth response hook fires once with the signed token and the
/// authenticated record, and a replaced token is what the response returns.
#[tokio::test]
async fn auth_request_hook_sees_the_token_and_record() {
    let log = new_log();
    let setup_log = Arc::clone(&log);
    let server = test_server("auth-request", &[("req@test.local", "pass-1234")], |app| {
        app.hooks_mut().on_record_auth_request.bind(move |event| {
            let seen = capture(event);
            event.token = Some("hooked-token".to_owned());
            let log = Arc::clone(&setup_log);
            Box::pin(async move {
                log.lock().unwrap().push(seen);
                event.next().await?;
                Ok(())
            })
        });
    })
    .await;

    let (status, body) = login(&server, "req@test.local", "pass-1234").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["token"], json!("hooked-token"));

    let seen = only_event(&log, AuthFlow::Auth);
    assert_eq!(seen.collection, USERS);
    assert_eq!(seen.record_id.as_deref(), Some(server.users[0].as_str()));
    assert_eq!(seen.actor_id, None, "an anonymous login has no actor");
    let signed = seen.token.as_deref().expect("signed token");
    assert_ne!(signed, "hooked-token");
    let claims = jwt::verify_unverified(signed, ferrobase_auth::now_unix()).expect("auth token");
    assert_eq!(claims.id, server.users[0]);
    assert!(claims.is_refreshable(), "login tokens are refreshable");
}

/// A handler error aborts the auth response with PocketBase's generic `400`.
#[tokio::test]
async fn auth_request_hook_error_returns_generic_400() {
    let server = test_server(
        "auth-request-error",
        &[("req@test.local", "pass-1234")],
        |app| {
            app.hooks_mut()
                .on_record_auth_request
                .bind(|_| Box::pin(async { Err(hook_error("blocked")) }));
        },
    )
    .await;

    let (status, body) = login(&server, "req@test.local", "pass-1234").await;
    assert_generic_400(status, &body);
}

// ---------------------------------------------------------------------------
// OnRecordAuthRefreshRequest
// ---------------------------------------------------------------------------

/// The refresh hook fires before the token renewal and sees the token the
/// client presented; the response still carries a fresh token.
#[tokio::test]
async fn auth_refresh_hook_fires_before_the_token_renewal() {
    let log = new_log();
    let setup_log = Arc::clone(&log);
    let server = test_server("refresh", &[("refresh@test.local", "pass-1234")], |app| {
        app.hooks_mut()
            .on_record_auth_refresh_request
            .bind(move |event| {
                let seen = capture(event);
                let log = Arc::clone(&setup_log);
                Box::pin(async move {
                    log.lock().unwrap().push(seen);
                    event.next().await?;
                    Ok(())
                })
            });
    })
    .await;

    let token = auth_header(&server.app, &server.users[0]).await;
    let (status, body) = post_auth(
        &server,
        "/api/collections/users/auth-refresh",
        json!({}),
        &token,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let renewed = body["token"].as_str().expect("renewed token");
    assert_ne!(renewed, token, "the token must be renewed");
    assert_eq!(body["record"]["id"], json!(server.users[0]));

    let seen = only_event(&log, AuthFlow::Refresh);
    assert_eq!(seen.record_id.as_deref(), Some(server.users[0].as_str()));
    assert_eq!(seen.token.as_deref(), Some(token.as_str()));
}

/// A handler error aborts the refresh with the generic `400`.
#[tokio::test]
async fn auth_refresh_hook_error_returns_generic_400() {
    let server = test_server(
        "refresh-error",
        &[("refresh@test.local", "pass-1234")],
        |app| {
            app.hooks_mut()
                .on_record_auth_refresh_request
                .bind(|_| Box::pin(async { Err(hook_error("blocked")) }));
        },
    )
    .await;

    let token = auth_header(&server.app, &server.users[0]).await;
    let (status, body) = post_auth(
        &server,
        "/api/collections/users/auth-refresh",
        json!({}),
        &token,
    )
    .await;
    assert_generic_400(status, &body);
}

// ---------------------------------------------------------------------------
// OnRecordRequestOTPRequest
// ---------------------------------------------------------------------------

/// The request-otp hook runs after the plaintext OTP was generated but before
/// the `_otps` row is inserted, so a replaced `password` is the stored/mailed
/// code.
#[tokio::test]
async fn request_otp_hook_runs_before_the_otp_row_and_replaces_the_code() {
    let log = new_log();
    let setup_log = Arc::clone(&log);
    let server = test_server("request-otp", &[("otp@test.local", "pass-1234")], |app| {
        app.hooks_mut()
            .on_record_request_otp_request
            .bind(move |event| {
                let seen = capture(event);
                event.password = Some("654321".to_owned());
                let log = Arc::clone(&setup_log);
                Box::pin(async move {
                    log.lock().unwrap().push(seen);
                    event.next().await?;
                    Ok(())
                })
            });
    })
    .await;

    let (status, body) = post(
        &server,
        "/api/collections/users/request-otp",
        json!({ "email": "otp@test.local" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let otp_id = body["otpId"].as_str().expect("otpId").to_owned();

    let seen = only_event(&log, AuthFlow::RequestOtp);
    assert_eq!(seen.collection, USERS);
    assert_eq!(seen.identity.as_deref(), Some("otp@test.local"));
    assert_eq!(seen.record_id.as_deref(), Some(server.users[0].as_str()));
    // The event carries the *generated* code, which the handler replaced.
    assert_eq!(seen.password.as_deref().map(str::len), Some(8));

    // The replaced code is what got hashed into the row...
    let hash = db_text(
        &server.app,
        "SELECT password FROM `_otps` WHERE id = ?1",
        &otp_id,
    )
    .await;
    assert!(
        verify_otp("654321", &hash),
        "the hook's password must be the stored OTP"
    );
    // ...and what the OTP mail rendered.
    let message = server.mailer.last().expect("otp email");
    assert!(message.html.contains("654321"), "{}", message.html);
    assert_eq!(
        db_count(&server.app, "SELECT COUNT(*) FROM `_otps`").await,
        1
    );

    // The mailed code logs the record in end to end.
    let (status, body) = post(
        &server,
        "/api/collections/users/auth-with-otp",
        json!({ "otpId": otp_id, "password": "654321" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["record"]["id"], json!(server.users[0]));
}

/// A handler error aborts before the `_otps` row exists and before any mail is
/// sent.
#[tokio::test]
async fn request_otp_hook_error_returns_generic_400_without_creating_the_row() {
    let server = test_server(
        "request-otp-error",
        &[("otp@test.local", "pass-1234")],
        |app| {
            app.hooks_mut()
                .on_record_request_otp_request
                .bind(|_| Box::pin(async { Err(hook_error("blocked")) }));
        },
    )
    .await;

    let (status, body) = post(
        &server,
        "/api/collections/users/request-otp",
        json!({ "email": "otp@test.local" }),
    )
    .await;
    assert_generic_400(status, &body);
    assert_eq!(
        db_count(&server.app, "SELECT COUNT(*) FROM `_otps`").await,
        0
    );
    assert!(server.mailer.is_empty(), "no OTP mail may be sent");
}

/// PocketBase fires `OnRecordRequestOTPRequest` even when the email matches no
/// record, and writes the dummy `200 {"otpId":...}` only in the hook's default
/// callback — i.e. after the registered handlers ran
/// (`apis/record_auth_otp_request.go:50-58`). The plaintext OTP is generated
/// before the event (`:44`), and Ferrobase keeps that order, so an unknown
/// email still triggers a handler (with no event record and a generated code)
/// and then answers the dummy `200`.
#[tokio::test]
async fn request_otp_hook_fires_before_the_dummy_200_for_unknown_emails() {
    let log = new_log();
    let setup_log = Arc::clone(&log);
    let server = test_server("request-otp-unknown", &[], |app| {
        bind_recorder!(app, &setup_log, on_record_request_otp_request);
    })
    .await;

    let (status, body) = post(
        &server,
        "/api/collections/users/request-otp",
        json!({ "email": "missing@test.local" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["otpId"].as_str().map(str::len),
        Some(15),
        "the dummy id is PocketBase's 15-character random id: {body}"
    );

    let seen = only_event(&log, AuthFlow::RequestOtp);
    assert_eq!(seen.collection, USERS);
    assert_eq!(seen.identity.as_deref(), Some("missing@test.local"));
    assert_eq!(
        seen.record_id, None,
        "an unknown email reaches the hook with a nil record"
    );
    assert!(
        seen.password.as_deref().is_some_and(|code| code.len() == 8),
        "the plaintext OTP is generated before the hook: {seen:?}"
    );
    assert_eq!(
        db_count(&server.app, "SELECT COUNT(*) FROM `_otps`").await,
        0,
        "no OTP row may be created for an unknown email"
    );
    assert!(server.mailer.is_empty(), "no OTP mail may be sent");
}

/// Because the dummy `200` is written after the handlers, a handler that aborts
/// for an unknown email prevents it: PocketBase's callback never runs, and the
/// router renders the generic `400` envelope.
#[tokio::test]
async fn request_otp_unknown_email_hook_error_writes_no_dummy_200() {
    let log = new_log();
    let setup_log = Arc::clone(&log);
    let server = test_server("request-otp-unknown-error", &[], |app| {
        bind_recorder!(app, &setup_log, on_record_request_otp_request);
        app.hooks_mut()
            .on_record_request_otp_request
            .bind(|_| Box::pin(async { Err(hook_error("blocked")) }));
    })
    .await;

    let (status, body) = post(
        &server,
        "/api/collections/users/request-otp",
        json!({ "email": "missing@test.local" }),
    )
    .await;
    assert_generic_400(status, &body);
    assert!(
        body.get("otpId").is_none(),
        "an aborting hook must not leave the dummy 200 behind: {body}"
    );
    assert_eq!(
        db_count(&server.app, "SELECT COUNT(*) FROM `_otps`").await,
        0
    );
    assert!(server.mailer.is_empty(), "no OTP mail may be sent");
    assert_eq!(
        events(&log, AuthFlow::RequestOtp).len(),
        1,
        "the hook ran before the dummy write it aborted"
    );
}

// ---------------------------------------------------------------------------
// `_otps` rows go through the generic model slots
//
// PocketBase does not INSERT the OTP row directly: it creates an `*core.OTP`
// model and calls `app.Save(otp)` (`apis/record_auth_otp_request.go:88-96`), so
// `OnModelCreate`/`OnModelValidate`/`OnModelCreateExecute`/
// `OnModelAfterCreateSuccess` all fire for `_otps`. The same is true for the
// token-key rotation cleanup, which calls `app.Delete` per OTP model
// (`core/otp_model.go:122-153`).
// ---------------------------------------------------------------------------

/// The request-otp INSERT runs through `write_other_model`, so a handler bound
/// to `on_model_create` tagged `_otps` observes the row before it is stored and
/// the stored columns are unchanged.
#[tokio::test]
async fn request_otp_inserts_the_row_through_the_model_create_slot() {
    let log: ModelLog = Arc::new(Mutex::new(Vec::new()));
    let setup_log = Arc::clone(&log);
    let server = test_server(
        "request-otp-model-create",
        &[("otp@test.local", "pass-1234")],
        move |app| {
            bind_otp_model_recorder!(app, &setup_log, on_model_create, "create");
        },
    )
    .await;

    let (status, body) = post(
        &server,
        "/api/collections/users/request-otp",
        json!({ "email": "otp@test.local" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let otp_id = body["otpId"].as_str().expect("otpId").to_owned();

    let seen = only_model_event(&log, "create");
    assert_eq!(seen.table, "_otps");
    assert_eq!(seen.action, ModelAction::Create);
    assert_eq!(seen.id, otp_id);
    let collection_id = server.app.collection(USERS).expect("users").id.clone();
    assert_eq!(seen.value["collectionRef"], json!(collection_id));
    assert_eq!(seen.value["recordRef"], json!(server.users[0]));
    assert_eq!(seen.value["sentTo"], json!(""));
    assert!(
        seen.value["password"]
            .as_str()
            .is_some_and(|hash| !hash.is_empty()),
        "the event carries the hashed OTP: {:?}",
        seen.value
    );
    assert!(
        seen.value["created"]
            .as_str()
            .is_some_and(|v| !v.is_empty())
            && seen.value["updated"]
                .as_str()
                .is_some_and(|v| !v.is_empty()),
        "the event carries the stored timestamps: {:?}",
        seen.value
    );

    // The write itself is unchanged: exactly the event's row is stored, and the
    // plaintext code is still mailed.
    let stored_hash = db_text(
        &server.app,
        "SELECT password FROM `_otps` WHERE id = ?1",
        &otp_id,
    )
    .await;
    assert_eq!(seen.value["password"], json!(stored_hash));
    assert_eq!(
        db_count(&server.app, "SELECT COUNT(*) FROM `_otps`").await,
        1
    );
    assert!(server.mailer.last().is_some(), "the OTP mail is still sent");
}

/// PocketBase stores the delivery address with `OTP.SetSentTo(); app.Save(otp)`
/// (`mails/record.go:104-118`), i.e. an **OTP model update**, not a bare
/// `UPDATE`: a handler bound to `on_model_update` tagged `_otps` observes the
/// row transition from `sentTo = ''` (the create slot's row) to the delivered
/// address.
#[tokio::test]
async fn request_otp_writes_sent_to_through_the_model_update_slot() {
    let log: ModelLog = Arc::new(Mutex::new(Vec::new()));
    let setup_log = Arc::clone(&log);
    let server = test_server(
        "request-otp-model-update",
        &[("otp@test.local", "pass-1234")],
        move |app| {
            bind_otp_model_recorder!(app, &setup_log, on_model_create, "create");
            bind_otp_model_recorder!(app, &setup_log, on_model_update, "update");
        },
    )
    .await;

    let (status, body) = post(
        &server,
        "/api/collections/users/request-otp",
        json!({ "email": "otp@test.local" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let otp_id = body["otpId"].as_str().expect("otpId").to_owned();

    // The create slot sees the row before delivery...
    let created = only_model_event(&log, "create");
    assert_eq!(created.table, "_otps");
    assert_eq!(created.action, ModelAction::Create);
    assert_eq!(created.id, otp_id);
    assert_eq!(
        created.value["sentTo"],
        json!(""),
        "the OTP starts undelivered: {:?}",
        created.value
    );

    // ...and the update slot sees the address `SetSentTo` + save writes.
    let updated = only_model_event(&log, "update");
    assert_eq!(updated.table, "_otps");
    assert_eq!(updated.action, ModelAction::Update);
    assert_eq!(updated.id, otp_id);
    assert_eq!(
        updated.value["sentTo"],
        json!("otp@test.local"),
        "the model-update slot must observe the delivered address: {:?}",
        updated.value
    );
    assert_eq!(
        updated.value["collectionRef"],
        created.value["collectionRef"]
    );
    assert_eq!(updated.value["recordRef"], json!(server.users[0]));
    assert!(
        updated.value["updated"]
            .as_str()
            .is_some_and(|value| !value.is_empty()),
        "the event carries the save's timestamp: {:?}",
        updated.value
    );

    // The event row is what the SQL stored: same address, one OTP row only.
    assert_eq!(
        db_text(
            &server.app,
            "SELECT sentTo FROM `_otps` WHERE id = ?1",
            &otp_id
        )
        .await,
        "otp@test.local"
    );
    assert_eq!(
        db_count(&server.app, "SELECT COUNT(*) FROM `_otps`").await,
        1
    );
    assert_eq!(
        model_phases(&log),
        vec!["create", "update"],
        "exactly the create+update model events of the OTP row"
    );
}

/// A model-create handler error is `app.Save`'s error: request-otp answers the
/// generic `400`, writes no row and sends no mail.
#[tokio::test]
async fn request_otp_model_create_error_fails_the_save() {
    let errors: ModelLog = Arc::new(Mutex::new(Vec::new()));
    let setup_errors = Arc::clone(&errors);
    let server = test_server(
        "request-otp-model-error",
        &[("otp@test.local", "pass-1234")],
        move |app| {
            app.hooks_mut()
                .on_model_create
                .bind_tagged("_otps", 0, |_event| {
                    Box::pin(async { Err(hook_error("blocked")) })
                });
            bind_otp_model_error_recorder!(
                app,
                &setup_errors,
                on_model_after_create_error,
                "create-error"
            );
        },
    )
    .await;

    let (status, body) = post(
        &server,
        "/api/collections/users/request-otp",
        json!({ "email": "otp@test.local" }),
    )
    .await;
    assert_generic_400(status, &body);
    assert_eq!(
        db_count(&server.app, "SELECT COUNT(*) FROM `_otps`").await,
        0,
        "an aborted model create persists nothing"
    );
    assert!(server.mailer.is_empty(), "no OTP mail for a failed save");
    let seen = only_model_event(&errors, "create-error");
    assert_eq!(seen.table, "_otps");
    assert_eq!(seen.action, ModelAction::Create);
    assert!(
        seen.error
            .as_deref()
            .is_some_and(|error| error.contains("blocked")),
        "the after-error slot carries the handler error: {seen:?}"
    );
}

/// Rotating the record's token key (a password change) deletes the pending OTPs
/// after the UPDATE through the model-delete chain, inside the same
/// transaction.
#[tokio::test]
async fn token_key_rotation_deletes_the_otps_through_the_model_delete_slots() {
    let log: ModelLog = Arc::new(Mutex::new(Vec::new()));
    let setup_log = Arc::clone(&log);
    let server = test_server(
        "token-key-otp-delete",
        &[("otp@test.local", "pass-1234")],
        move |app| {
            bind_otp_model_recorder!(app, &setup_log, on_model_delete, "delete");
            bind_otp_model_recorder!(app, &setup_log, on_model_delete_execute, "delete-execute");
            bind_otp_model_recorder!(
                app,
                &setup_log,
                on_model_after_delete_success,
                "delete-success"
            );
        },
    )
    .await;

    let (status, body) = post(
        &server,
        "/api/collections/users/request-otp",
        json!({ "email": "otp@test.local" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let otp_id = body["otpId"].as_str().expect("otpId").to_owned();
    assert_eq!(
        db_count(&server.app, "SELECT COUNT(*) FROM `_otps`").await,
        1
    );

    let token = auth_header(&server.app, &server.users[0]).await;
    let (status, body) = send(
        &server,
        Method::PATCH,
        &format!("/api/collections/users/records/{}", server.users[0]),
        &json!({
            "oldPassword": "pass-1234",
            "password": "new-pass-1234",
            "passwordConfirm": "new-pass-1234",
        })
        .to_string(),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    assert_eq!(
        db_count(&server.app, "SELECT COUNT(*) FROM `_otps`").await,
        0,
        "the token-key rotation deletes the pending OTPs"
    );
    let seen = only_model_event(&log, "delete");
    assert_eq!(seen.table, "_otps");
    assert_eq!(seen.action, ModelAction::Delete);
    assert_eq!(seen.id, otp_id);
    assert_eq!(seen.value["recordRef"], json!(server.users[0]));
    assert_eq!(
        model_phases(&log),
        vec!["delete", "delete-execute", "delete-success"]
    );
}

/// A rejected model delete is the update's error and rolls the token-key
/// rotation back, leaving the OTP row in place (PB's `Save`/`Delete` error
/// semantics).
#[tokio::test]
async fn rejected_otp_model_delete_rolls_the_update_back() {
    let errors: ModelLog = Arc::new(Mutex::new(Vec::new()));
    let setup_errors = Arc::clone(&errors);
    let server = test_server(
        "token-key-otp-delete-error",
        &[("otp@test.local", "pass-1234")],
        move |app| {
            app.hooks_mut()
                .on_model_delete
                .bind_tagged("_otps", 0, |_event| {
                    Box::pin(async { Err(hook_error("blocked")) })
                });
            bind_otp_model_error_recorder!(
                app,
                &setup_errors,
                on_model_after_delete_error,
                "delete-error"
            );
        },
    )
    .await;

    let (status, body) = post(
        &server,
        "/api/collections/users/request-otp",
        json!({ "email": "otp@test.local" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let token_key_before = db_text(
        &server.app,
        "SELECT tokenKey FROM users WHERE id = ?1",
        &server.users[0],
    )
    .await;

    let token = auth_header(&server.app, &server.users[0]).await;
    let (status, body) = send(
        &server,
        Method::PATCH,
        &format!("/api/collections/users/records/{}", server.users[0]),
        &json!({
            "oldPassword": "pass-1234",
            "password": "new-pass-1234",
            "passwordConfirm": "new-pass-1234",
        })
        .to_string(),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["message"], "Failed to update record.", "{body}");

    assert_eq!(
        db_count(&server.app, "SELECT COUNT(*) FROM `_otps`").await,
        1,
        "the aborted delete keeps the OTP row"
    );
    let token_key_after = db_text(
        &server.app,
        "SELECT tokenKey FROM users WHERE id = ?1",
        &server.users[0],
    )
    .await;
    assert_eq!(
        token_key_before, token_key_after,
        "the rejected update rolls back the whole transaction"
    );
    let seen = only_model_event(&errors, "delete-error");
    assert_eq!(seen.table, "_otps");
    // The after-delete-error slot receives the model-delete error itself; the
    // caller's token-key context is added afterwards (PB's `fmt.Errorf` wrap in
    // the `OnRecordUpdateExecute` handler), so the HTTP envelope carries the
    // record-update message asserted above.
    assert!(
        seen.error
            .as_deref()
            .is_some_and(|error| error.contains("blocked")),
        "the after-error slot carries the handler error: {seen:?}"
    );
}

// ---------------------------------------------------------------------------
// OnRecordAuthWithOTPRequest
// ---------------------------------------------------------------------------

/// The auth-with-otp hook fires after the full code validation and before the
/// OTP row is deleted; the event carries the `_otps` record and the auth
/// record, and the auth response fires the unified `Auth` hook once.
#[tokio::test]
async fn auth_with_otp_hook_runs_after_validation_before_the_otp_is_deleted() {
    let log = new_log();
    let setup_log = Arc::clone(&log);
    let server = test_server("with-otp", &[("otp@test.local", "pass-1234")], |app| {
        bind_recorder!(app, &setup_log, on_record_request_otp_request);
        bind_recorder!(app, &setup_log, on_record_auth_with_otp_request);
        bind_recorder!(app, &setup_log, on_record_auth_request);
    })
    .await;

    let (status, body) = post(
        &server,
        "/api/collections/users/request-otp",
        json!({ "email": "otp@test.local" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let otp_id = body["otpId"].as_str().expect("otpId").to_owned();
    let code = events(&log, AuthFlow::RequestOtp)
        .pop()
        .and_then(|event| event.password)
        .expect("request-otp hook code");

    let (status, body) = post(
        &server,
        "/api/collections/users/auth-with-otp",
        json!({ "otpId": otp_id.clone(), "password": code }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["record"]["id"], json!(server.users[0]));

    let seen = only_event(&log, AuthFlow::WithOtp);
    assert_eq!(seen.record_id.as_deref(), Some(server.users[0].as_str()));
    assert_eq!(seen.otp_id.as_deref(), Some(otp_id.as_str()));
    assert_eq!(seen.otp_sent_to.as_deref(), Some("otp@test.local"));
    assert_eq!(
        db_count(&server.app, "SELECT COUNT(*) FROM `_otps`").await,
        0,
        "the used OTP is consumed"
    );

    let auth_seen = only_event(&log, AuthFlow::Auth);
    assert_eq!(
        auth_seen.record_id.as_deref(),
        Some(server.users[0].as_str())
    );
    assert!(auth_seen.token.is_some_and(|token| !token.is_empty()));
}

/// A handler error aborts with the generic `400` and leaves the validated OTP
/// row in place (the trigger fires *before* the row is deleted).
#[tokio::test]
async fn auth_with_otp_hook_error_returns_generic_400_and_keeps_the_otp() {
    let log = new_log();
    let setup_log = Arc::clone(&log);
    let server = test_server(
        "with-otp-error",
        &[("otp@test.local", "pass-1234")],
        |app| {
            bind_recorder!(app, &setup_log, on_record_request_otp_request);
            app.hooks_mut()
                .on_record_auth_with_otp_request
                .bind(|_| Box::pin(async { Err(hook_error("blocked")) }));
        },
    )
    .await;

    let (status, body) = post(
        &server,
        "/api/collections/users/request-otp",
        json!({ "email": "otp@test.local" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let otp_id = body["otpId"].as_str().expect("otpId").to_owned();
    let code = events(&log, AuthFlow::RequestOtp)
        .pop()
        .and_then(|event| event.password)
        .expect("request-otp hook code");

    let (status, body) = post(
        &server,
        "/api/collections/users/auth-with-otp",
        json!({ "otpId": otp_id.clone(), "password": code }),
    )
    .await;
    assert_generic_400(status, &body);
    assert_eq!(
        db_count(&server.app, "SELECT COUNT(*) FROM `_otps`").await,
        1,
        "the validated OTP must not be consumed when a hook aborts"
    );
}

// ---------------------------------------------------------------------------
// OnRecordAuthWithOAuth2Request
// ---------------------------------------------------------------------------

/// Mock provider client: never touches the network.
struct MockOAuth2Client {
    user: OAuth2User,
}

impl OAuth2Client for MockOAuth2Client {
    fn exchange_token<'a>(
        &'a self,
        _provider: &'a OAuth2Provider,
        _code: &'a str,
        _code_verifier: Option<&'a str>,
    ) -> BoxFuture<'a, Result<TokenResponse, String>> {
        Box::pin(async move {
            Ok(TokenResponse {
                access_token: "access-token".to_owned(),
                ..TokenResponse::default()
            })
        })
    }

    fn fetch_user<'a>(
        &'a self,
        _provider: &'a OAuth2Provider,
        _token: &'a TokenResponse,
    ) -> BoxFuture<'a, Result<OAuth2User, String>> {
        let user = self.user.clone();
        Box::pin(async move { Ok(user) })
    }
}

fn oauth2_client() -> OAuth2ClientHandle {
    OAuth2ClientHandle::new(MockOAuth2Client {
        user: OAuth2User {
            id: "provider-user-1".to_owned(),
            email: "oauth@test.local".to_owned(),
            name: "OAuth User".to_owned(),
            ..OAuth2User::default()
        },
    })
}

async fn oauth2_login(server: &TestServer) -> (StatusCode, Value) {
    send(
        server,
        Method::POST,
        "/api/collections/users/auth-with-oauth2",
        &json!({
            "provider": "github",
            "code": "test-code",
            "redirectURL": "http://localhost/oauth2-redirect",
        })
        .to_string(),
        None,
        Some(oauth2_client()),
    )
    .await
}

/// The OAuth2 hook fires after the provider user info was fetched and before
/// the record/external-auth rows are created; `meta` and `record` are visible
/// and a replaced `meta` is what the response returns.
#[tokio::test]
async fn auth_with_oauth2_hook_fires_before_record_creation() {
    let log = new_log();
    let setup_log = Arc::clone(&log);
    let server = test_server("oauth2", &[("existing@test.local", "pass-1234")], |app| {
        app.hooks_mut()
            .on_record_auth_with_oauth2_request
            .bind(move |event| {
                let seen = capture(event);
                event.meta = json!({ "hooked": true });
                let log = Arc::clone(&setup_log);
                Box::pin(async move {
                    log.lock().unwrap().push(seen);
                    event.next().await?;
                    Ok(())
                })
            });
    })
    .await;

    let (status, body) = oauth2_login(&server).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["record"]["email"], json!("oauth@test.local"));
    // The replaced meta is what the response carries.
    assert_eq!(body["meta"], json!({ "hooked": true }));

    let seen = only_event(&log, AuthFlow::WithOAuth2);
    assert_eq!(seen.collection, USERS);
    assert_eq!(seen.provider.as_deref(), Some("github"));
    assert!(seen.is_new_record, "a new OAuth2 sign-up reports isNew");
    assert_eq!(seen.record_id, None, "no record exists before the insert");
    assert_eq!(seen.meta["email"], json!("oauth@test.local"));
    assert_eq!(seen.meta["id"], json!("provider-user-1"));

    assert_eq!(
        db_count(&server.app, "SELECT COUNT(*) FROM `_externalAuths`").await,
        1,
        "the external-auth link is inserted after the hook"
    );
    assert_eq!(
        db_count(&server.app, "SELECT COUNT(*) FROM users").await,
        2,
        "the OAuth2 sign-up creates one record in addition to the seed"
    );
    assert_eq!(
        db_count(
            &server.app,
            "SELECT COUNT(*) FROM users WHERE email = 'oauth@test.local'"
        )
        .await,
        1
    );
}

/// A handler error aborts before the record/external-auth insert with the
/// generic `400`.
#[tokio::test]
async fn auth_with_oauth2_hook_error_returns_generic_400_without_creating_rows() {
    let server = test_server(
        "oauth2-error",
        &[("existing@test.local", "pass-1234")],
        |app| {
            app.hooks_mut()
                .on_record_auth_with_oauth2_request
                .bind(|_| Box::pin(async { Err(hook_error("blocked")) }));
        },
    )
    .await;

    let (status, body) = oauth2_login(&server).await;
    assert_generic_400(status, &body);
    assert_eq!(
        db_count(&server.app, "SELECT COUNT(*) FROM `_externalAuths`").await,
        0,
        "no external-auth link may be inserted"
    );
    assert_eq!(
        db_count(&server.app, "SELECT COUNT(*) FROM users").await,
        1,
        "no auth record may be created"
    );
}

// ---------------------------------------------------------------------------
// Tag matching
// ---------------------------------------------------------------------------

/// A handler bound to the collection name observes the same event exactly once;
/// a handler bound to an unrelated tag never runs.
#[tokio::test]
async fn auth_hooks_match_the_collection_name_and_id_tags() {
    let log = new_log();
    let setup_log = Arc::clone(&log);
    let server = test_server("tags", &[("tag@test.local", "pass-1234")], |app| {
        bind_recorder!(app, &setup_log, on_record_auth_request);
        let log = Arc::clone(&setup_log);
        app.hooks_mut()
            .on_record_auth_request
            .bind_tagged("some_other_collection", 0, move |_| {
                let log = Arc::clone(&log);
                Box::pin(async move {
                    log.lock().unwrap().push(Seen {
                        flow: AuthFlow::Auth,
                        collection: "unrelated".to_owned(),
                        collection_id: String::new(),
                        record_id: None,
                        identity: None,
                        identity_field: None,
                        password: None,
                        token: None,
                        otp_id: None,
                        otp_sent_to: None,
                        provider: None,
                        is_new_record: false,
                        meta: Value::Null,
                        actor_id: None,
                        context: String::new(),
                    });
                    Ok(())
                })
            });
    })
    .await;

    assert_eq!(
        login(&server, "tag@test.local", "pass-1234").await.0,
        StatusCode::OK
    );
    let seen = only_event(&log, AuthFlow::Auth);
    assert_eq!(seen.collection, USERS);
    assert_eq!(
        seen.collection_id,
        server.app.collection(USERS).expect("users").id,
        "the event carries the collection id the id-tag matcher uses"
    );
}

// ---------------------------------------------------------------------------
// Handler-replaced record read-back
// ---------------------------------------------------------------------------

/// A handler that replaces `event.record` is read back: the supplied id
/// re-resolves the verified hash and the response serializes that record. This
/// is the documented `WithPassword` read-back (PocketBase's custom
/// record-lookup use case, `apis/record_auth_with_password.go`).
#[tokio::test]
async fn auth_with_password_hook_replaced_record_is_read_back() {
    let log = new_log();
    let setup_log = Arc::clone(&log);
    let server = test_server(
        "pw-record",
        &[
            ("first@test.local", "shared-pass"),
            ("second@test.local", "shared-pass"),
        ],
        |app| {
            let log = Arc::clone(&setup_log);
            app.hooks_mut()
                .on_record_auth_with_password_request
                .bind(move |event| {
                    let seen = capture(event);
                    // Point the credential check at the second seeded record.
                    if let Some(record) = event.record.as_mut() {
                        record.set_id("u00000000000001");
                    }
                    let log = Arc::clone(&log);
                    Box::pin(async move {
                        log.lock().unwrap().push(seen);
                        event.next().await?;
                        Ok(())
                    })
                });
        },
    )
    .await;

    let (status, body) = login(&server, "first@test.local", "shared-pass").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["record"]["id"],
        json!(server.users[1]),
        "the response must serialize the handler-supplied record: {body}"
    );

    let seen = only_event(&log, AuthFlow::WithPassword);
    assert_eq!(
        seen.record_id.as_deref(),
        Some(server.users[0].as_str()),
        "the handler sees the record the default lookup resolved"
    );
}

/// A typed `Error::Api` from the auth hook keeps its status/message/data.
#[tokio::test]
async fn auth_request_hook_typed_error_is_verbatim() {
    let server = test_server(
        "auth-request-typed",
        &[("typed@test.local", "pass-1234")],
        |app| {
            app.hooks_mut().on_record_auth_request.bind(|_| {
                Box::pin(async { Err(Error::api(403, "nope", json!({"reason": "auth"}))) })
            });
        },
    )
    .await;

    let (status, body) = login(&server, "typed@test.local", "pass-1234").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["status"], 403);
    assert_eq!(body["message"], "Nope.");
    assert_eq!(body["data"], json!({"reason": "auth"}));
}

// ---------------------------------------------------------------------------
// Chain: `e.Next()` runs the default, no `next()` skips it
// ---------------------------------------------------------------------------

/// A handler that calls `e.Next()` runs the password chain's default: the
/// credentials are verified, the token is signed and the `{token, record}`
/// response is returned.
#[tokio::test]
async fn auth_with_password_next_runs_the_default_and_issues_the_token() {
    let server = test_server("pw-next", &[("next@test.local", "pass-1234")], |app| {
        app.hooks_mut()
            .on_record_auth_with_password_request
            .bind(|event| Box::pin(async move { event.next().await }));
    })
    .await;

    let (status, body) = login(&server, "next@test.local", "pass-1234").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["record"]["id"], json!(server.users[0]));
    let token = body["token"].as_str().expect("the default issues a token");
    let claims = jwt::verify_unverified(token, ferrobase_auth::now_unix()).expect("auth token");
    assert_eq!(claims.id, server.users[0]);
    assert!(claims.is_refreshable(), "login tokens are refreshable");
}

/// A handler that returns without `e.Next()` skips the default: no token is
/// signed, the `OnRecordAuthRequest` chain never runs and the request answers
/// `200 OK` with an empty body.
#[tokio::test]
async fn auth_with_password_without_next_answers_an_empty_200() {
    let log = new_log();
    let setup_log = Arc::clone(&log);
    let server = test_server("pw-skip", &[("skip@test.local", "pass-1234")], |app| {
        bind_recorder!(app, &setup_log, on_record_auth_request);
        app.hooks_mut()
            .on_record_auth_with_password_request
            .bind(|event| {
                assert!(
                    event.record.is_some(),
                    "the event carries the resolved record"
                );
                // Observe only: no `next()`.
                Box::pin(async { Ok(()) })
            });
    })
    .await;

    let (status, body) = login(&server, "skip@test.local", "pass-1234").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, Value::Null, "no default body may be written: {body}");
    assert!(
        events(&log, AuthFlow::Auth).is_empty(),
        "the default (which fires OnRecordAuthRequest) must not run"
    );
}

/// The default runs *inside* `e.Next()`, so a record replaced after the call is
/// too late: the token already carries the pre-`next()` identity and the
/// response serializes the record that was verified.
#[tokio::test]
async fn auth_with_password_after_next_record_replacement_is_too_late() {
    let server = test_server(
        "pw-after-next",
        &[
            ("first@test.local", "shared-pass"),
            ("second@test.local", "shared-pass"),
        ],
        |app| {
            app.hooks_mut()
                .on_record_auth_with_password_request
                .bind(|event| {
                    Box::pin(async move {
                        event.next().await?;
                        // Too late: the credential check, the token and the
                        // response were produced during `next()`.
                        if let Some(record) = event.record.as_mut() {
                            record.set_id("u00000000000001");
                        }
                        Ok(())
                    })
                });
        },
    )
    .await;

    let (status, body) = login(&server, "first@test.local", "shared-pass").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["record"]["id"],
        json!(server.users[0]),
        "the response must keep the pre-next record: {body}"
    );
    let token = body["token"].as_str().expect("token");
    let claims = jwt::verify_unverified(token, ferrobase_auth::now_unix()).expect("auth token");
    assert_eq!(
        claims.id, server.users[0],
        "the token identity must stay the pre-next one"
    );
}

/// PocketBase answers with the response a hook already wrote
/// (`apis/record_helpers.go:72`: `if e.Written() { return nil }`). A write on
/// the password slot followed by `next()` still runs the default (password
/// check, token signing), but the client receives the hook's body only: no
/// token and no serialized record.
#[tokio::test]
async fn auth_with_password_hook_response_with_next_returns_only_the_hook_body() {
    let server = test_server(
        "pw-written",
        &[("written@test.local", "pass-1234")],
        |app| {
            app.hooks_mut()
                .on_record_auth_with_password_request
                .bind(|event| {
                    event
                        .set_json(StatusCode::IM_A_TEAPOT, json!({"hooked": true}))
                        .expect("the hooked payload serializes");
                    Box::pin(async move { event.next().await })
                });
        },
    )
    .await;

    let (status, body) = login(&server, "written@test.local", "pass-1234").await;
    assert_eq!(status, StatusCode::IM_A_TEAPOT, "{body}");
    assert_eq!(
        body,
        json!({"hooked": true}),
        "only the hook body may be returned (no token, no record): {body}"
    );
    assert!(body.get("token").is_none(), "no token may leak: {body}");
    assert!(body.get("record").is_none(), "no record may leak: {body}");
    assert!(
        !body.to_string().contains("written@test.local"),
        "the seeded email must not leak into the hook answer: {body}"
    );
}

/// The exact PocketBase short-circuit: `OnRecordAuthRequest` fires from the
/// password flow's default, and a write there makes `recordAuthResponse`
/// return before the `{token, record}` JSON is serialized.
#[tokio::test]
async fn auth_request_hook_response_with_next_returns_only_the_hook_body() {
    let server = test_server(
        "auth-written",
        &[("authwritten@test.local", "pass-1234")],
        |app| {
            app.hooks_mut().on_record_auth_request.bind(|event| {
                event
                    .set_json(StatusCode::ACCEPTED, json!({"auth": "hooked"}))
                    .expect("the hooked payload serializes");
                Box::pin(async move { event.next().await })
            });
        },
    )
    .await;

    let (status, body) = login(&server, "authwritten@test.local", "pass-1234").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(
        body,
        json!({"auth": "hooked"}),
        "the auth hook's body must not be followed by the token JSON: {body}"
    );
    assert!(body.get("token").is_none(), "no token may leak: {body}");
    assert!(body.get("record").is_none(), "no record may leak: {body}");
}

/// The control for the short-circuit above: a write-free `next()` on
/// `OnRecordAuthRequest` keeps the default `{token, record}` answer.
#[tokio::test]
async fn auth_request_hook_without_a_write_returns_the_token() {
    let server = test_server(
        "auth-not-written",
        &[("notwritten@test.local", "pass-1234")],
        |app| {
            app.hooks_mut()
                .on_record_auth_request
                .bind(|event| Box::pin(async move { event.next().await }));
        },
    )
    .await;

    let (status, body) = login(&server, "notwritten@test.local", "pass-1234").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["record"]["id"],
        json!(server.users[0]),
        "the default response must still serialize the record: {body}"
    );
    assert!(
        body["token"]
            .as_str()
            .is_some_and(|token| !token.is_empty()),
        "the default must still issue the token: {body}"
    );
}

// ---------------------------------------------------------------------------
// Custom OAuth2 provider registry (`auth.Providers` in PocketBase)
// ---------------------------------------------------------------------------

/// Serializes the tests that depend on the process-global provider registry.
///
/// `AuthProviders` is process-wide (like Go's `auth.Providers`), so a
/// registration in one test is visible to every test running in this binary.
/// The tests that register a name, or that need one to stay *unregistered*,
/// hold this lock for their whole body.
static OAUTH2_REGISTRY_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A provider template registered at runtime, with endpoints that no built-in
/// provider uses so the tests can prove the registry (not the static table) is
/// what `/auth-methods` and `/auth-with-oauth2` resolved.
fn registered_provider_template() -> OAuth2Provider {
    OAuth2Provider::from_defaults(&ProviderDefaults {
        name: "gitee",
        display_name: "Gitee (registry)",
        auth_url: "https://registry.example.com/oauth/authorize",
        token_url: "https://registry.example.com/oauth/token",
        user_info_url: "https://registry.example.com/oauth/user",
        scopes: &["user_info"],
        pkce: false,
        order: 10,
        upstream: false,
    })
}

/// Collection config for the registered provider: only the credentials are
/// supplied, so the endpoints must come from the registry.
fn registered_provider_config() -> OAuth2ProviderConfig {
    OAuth2ProviderConfig {
        pkce: None,
        name: "gitee".to_owned(),
        client_id: "gitee-client".to_owned(),
        client_secret: "gitee-secret".to_owned(),
        auth_url: String::new(),
        token_url: String::new(),
        user_info_url: String::new(),
        display_name: String::new(),
        extra: Map::new(),
    }
}

/// Boots an app whose `users` collection enables OAuth2 for `provider`.
async fn oauth2_provider_server(label: &str, provider: OAuth2ProviderConfig) -> (Arc<App>, Router) {
    let config = Config::new(unique_dir(label), "127.0.0.1:0".parse().unwrap(), true);
    let mut app = App::new(config);
    app.bootstrap().await.expect("bootstrap app");

    let mut collection = (*app.collection(USERS).expect("users")).clone();
    let old = collection.clone();
    {
        let options = collection.options.as_auth_mut().expect("auth options");
        options.oauth2.enabled = true;
        options.oauth2.providers = Some(vec![provider]);
    }
    app.save_collection(&mut collection, Some(&old))
        .await
        .expect("configure users collection");

    let app = Arc::new(app);
    let router = router(Arc::clone(&app));
    (app, router)
}

/// OAuth2 client that records the provider endpoints the handler resolved.
struct RecordingOAuth2Client {
    user: OAuth2User,
    seen: Arc<Mutex<Vec<String>>>,
}

impl OAuth2Client for RecordingOAuth2Client {
    fn exchange_token<'a>(
        &'a self,
        provider: &'a OAuth2Provider,
        _code: &'a str,
        _code_verifier: Option<&'a str>,
    ) -> BoxFuture<'a, Result<TokenResponse, String>> {
        self.seen
            .lock()
            .unwrap()
            .push(format!("{}|{}", provider.auth_url, provider.token_url));
        Box::pin(async move {
            Ok(TokenResponse {
                access_token: "access-token".to_owned(),
                ..TokenResponse::default()
            })
        })
    }

    fn fetch_user<'a>(
        &'a self,
        _provider: &'a OAuth2Provider,
        _token: &'a TokenResponse,
    ) -> BoxFuture<'a, Result<OAuth2User, String>> {
        let user = self.user.clone();
        Box::pin(async move { Ok(user) })
    }
}

/// `auth.Providers["name"] = factory` equivalent: registering the provider kind
/// makes `/auth-methods` and `/auth-with-oauth2` resolve it by name, supplying
/// the endpoints the collection config did not override.
// The provider registry is process-global; the guard intentionally lives
// for the whole test so parallel tests cannot race the registration.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_registered_provider_is_resolved_by_name_for_methods_and_login() {
    let _registry = OAUTH2_REGISTRY_LOCK.lock().await;
    AuthProviders::register_provider("gitee", registered_provider_template());
    let (app, router) =
        oauth2_provider_server("oauth2-registry", registered_provider_config()).await;

    // `/auth-methods` lists the configured provider with the registry defaults.
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/collections/users/auth-methods")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("auth methods response");
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("auth methods body")
        .to_bytes();
    let methods: Value = serde_json::from_slice(&bytes).expect("json");
    let provider = &methods["oauth2"]["providers"][0];
    assert_eq!(provider["name"], "gitee", "{methods}");
    assert_eq!(provider["displayName"], "Gitee (registry)", "{methods}");
    let auth_url = provider["authURL"].as_str().unwrap_or_default();
    assert!(
        auth_url.starts_with("https://registry.example.com/oauth/authorize?"),
        "the registry's auth endpoint must be used: {methods}"
    );
    assert!(auth_url.contains("client_id=gitee-client"), "{methods}");
    assert!(auth_url.contains("scope=user_info"), "{methods}");
    assert!(auth_url.ends_with("&redirect_uri="), "{methods}");

    // The login handler materializes the provider by name from the registry.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let client = OAuth2ClientHandle::new(RecordingOAuth2Client {
        user: OAuth2User {
            id: "registry-user-1".to_owned(),
            email: "registry@test.local".to_owned(),
            name: "Registry User".to_owned(),
            ..OAuth2User::default()
        },
        seen: Arc::clone(&seen),
    });
    let (status, body) = send_router(
        &router,
        Method::POST,
        "/api/collections/users/auth-with-oauth2",
        &json!({
            "provider": "gitee",
            "code": "test-code",
            "redirectURL": "http://localhost/oauth2-redirect",
        })
        .to_string(),
        None,
        Some(client),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["record"]["email"], "registry@test.local");
    assert!(!body["token"].as_str().unwrap_or_default().is_empty());
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            "https://registry.example.com/oauth/authorize|https://registry.example.com/oauth/token"
                .to_owned()
        ],
        "the auth flow must use the registered provider endpoints"
    );
    assert_eq!(
        db_count(
            &app,
            "SELECT COUNT(*) FROM users WHERE email = 'registry@test.local'"
        )
        .await,
        1
    );

    AuthProviders::unregister("gitee");
}

/// A provider that is not enabled for the collection is rejected with
/// PocketBase's `validation_invalid_provider` envelope.
#[tokio::test]
async fn auth_with_oauth2_rejects_an_unregistered_provider_like_pocketbase() {
    let server = test_server(
        "oauth2-unknown-provider",
        &[("existing@test.local", "pass-1234")],
        |_| {},
    )
    .await;

    let (status, body) = post(
        &server,
        "/api/collections/users/auth-with-oauth2",
        json!({ "provider": "telegram", "code": "test-code" }),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["message"],
        "An error occurred while loading the submitted data."
    );
    assert_eq!(
        body["data"]["provider"]["code"],
        "validation_invalid_provider"
    );
    assert_eq!(
        body["data"]["provider"]["message"],
        "Provider with name telegram is missing or is not enabled."
    );
}

/// A custom provider name is accepted by the collection schema: the provider
/// kind is resolved at runtime through the `auth.Providers` registry, not by an
/// allow-list baked into the model. With no factory registered, `/auth-methods`
/// skips the unresolvable entry (PocketBase's `recordAuthMethods` debug-logs and
/// continues) and a login attempt fails exactly where PocketBase fails:
/// `InitProvider` returns an internal error.
///
/// The HTTP collection save now rejects an unregistered name with PocketBase's
/// `validation_missing_provider` envelope (see
/// `unregistered_oauth2_provider_name_is_rejected_on_save_and_import`), so this
/// test reaches the configured-but-unregistered runtime state through the
/// core `App::save_collection` path — the one plugins and migrations use, and
/// the one PocketBase's `SaveNoValidate`/snapshot imports use too.
// The provider registry is process-global; the guard intentionally lives
// for the whole test so parallel tests cannot race the registration.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_custom_provider_name_saves_and_is_resolved_at_runtime() {
    let _registry = OAUTH2_REGISTRY_LOCK.lock().await;
    let (app, router) = oauth2_provider_server(
        "oauth2-custom-provider",
        OAuth2ProviderConfig {
            pkce: None,
            name: "telegram".to_owned(),
            client_id: "telegram-client".to_owned(),
            client_secret: "telegram-secret".to_owned(),
            auth_url: String::new(),
            token_url: String::new(),
            user_info_url: String::new(),
            display_name: String::new(),
            extra: Map::new(),
        },
    )
    .await;

    // The collection row was persisted even though no built-in factory is
    // named `telegram`.
    let stored = app.collection(USERS).expect("users");
    let stored_name = stored
        .options
        .as_auth()
        .expect("auth options")
        .oauth2
        .providers
        .as_ref()
        .expect("providers")
        .first()
        .expect("one provider")
        .name
        .clone();
    assert_eq!(stored_name, "telegram");

    // `/auth-methods` omits the unresolvable provider instead of failing.
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/collections/users/auth-methods")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("auth methods response");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("auth methods body")
        .to_bytes();
    let methods: Value = serde_json::from_slice(&bytes).expect("json");
    assert_eq!(methods["oauth2"]["enabled"], json!(true), "{methods}");
    assert_eq!(methods["oauth2"]["providers"], json!([]), "{methods}");

    // A configured-but-unregistered provider reaches `InitProvider`, which
    // fails like PocketBase's `NewProviderByName` (500, not the form's
    // `validation_invalid_provider`).
    let (status, body) = send_router(
        &router,
        Method::POST,
        "/api/collections/users/auth-with-oauth2",
        &json!({ "provider": "telegram", "code": "test-code" }).to_string(),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("Failed to init provider telegram"),
        "{body}"
    );

    // A provider that is not enabled for the collection keeps PocketBase's
    // `validation_invalid_provider` envelope.
    let (status, body) = send_router(
        &router,
        Method::POST,
        "/api/collections/users/auth-with-oauth2",
        &json!({ "provider": "telegram2", "code": "test-code" }).to_string(),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["data"]["provider"]["code"],
        "validation_invalid_provider"
    );
}

// ---------------------------------------------------------------------------
// Save-time provider registry validation (`auth.NewProviderByName`)
// ---------------------------------------------------------------------------

/// Go's raw `checkProviderName` text
/// (`core/collection_model_auth_options.go:564`), used verbatim by both the
/// API renderer and the import envelope.
const MISSING_PROVIDER_MESSAGE: &str = "Invalid or missing provider with name telegram.";

/// Collection config for a provider kind no test registers by default.
fn telegram_provider_config() -> OAuth2ProviderConfig {
    OAuth2ProviderConfig {
        pkce: None,
        name: "telegram".to_owned(),
        client_id: "telegram-client".to_owned(),
        client_secret: "telegram-secret".to_owned(),
        auth_url: String::new(),
        token_url: String::new(),
        user_info_url: String::new(),
        display_name: String::new(),
        extra: Map::new(),
    }
}

/// `auth.Providers["telegram"] = func() auth.Provider { ... }`: the factory that
/// makes the same collection save pass.
fn telegram_provider_template() -> OAuth2Provider {
    OAuth2Provider::from_defaults(&ProviderDefaults {
        name: "telegram",
        display_name: "Telegram",
        auth_url: "https://oauth.telegram.org/auth",
        token_url: "https://oauth.telegram.org/token",
        user_info_url: "https://oauth.telegram.org/me",
        scopes: &["profile", "phone"],
        pkce: false,
        order: 200,
        upstream: false,
    })
}

/// Boots a bootstrapped app with a superuser row and returns a router, the app
/// and the bearer token the superuser-only collection endpoints require.
async fn superuser_router(label: &str) -> (Router, Arc<App>, String) {
    let config = Config::new(unique_dir(label), "127.0.0.1:0".parse().unwrap(), true);
    let mut app = App::new(config);
    app.bootstrap().await.expect("bootstrap app");

    app.db()
        .with_write(|conn| {
            conn.execute(
                "INSERT INTO `_superusers`
                    (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                 VALUES ('su_registry', '', 'tokenkey_registry', 'su@example.com', 0, 1,
                         '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                [],
            )?;
            Ok(())
        })
        .await
        .expect("seed superuser");

    let collection = app.collection("_superusers").expect("superusers");
    let secret = collection
        .options
        .as_auth()
        .expect("auth options")
        .auth_token
        .secret
        .clone();
    let claims = jwt::auth_claims("su_registry", collection.id.clone());
    let token = jwt::sign_for(
        claims,
        &format!("tokenkey_registry{secret}"),
        Duration::from_secs(3_600),
        ferrobase_auth::now_unix(),
    )
    .expect("sign superuser token");

    let app = Arc::new(app);
    (router(Arc::clone(&app)), app, token)
}

/// Sends one JSON request with a bearer token through `router`.
async fn send_token(
    router: &Router,
    method: Method,
    uri: &str,
    token: &str,
    body: Value,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, token)
        .body(Body::from(body.to_string()))
        .expect("request");
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("router response");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("json response")
    };
    (status, value)
}

/// PB's `Collection.Validate()` resolves every configured OAuth2 provider name
/// through `auth.NewProviderByName` (`core/collection_model_auth_options.go:554-566`),
/// so an unregistered name is a 400 on `POST/PATCH /api/collections` **and** on
/// the import path. Registering the provider kind (Go's
/// `auth.Providers["telegram"] = ...`) makes the identical request pass.
// The provider registry is process-global; the guard intentionally lives
// for the whole test so parallel tests cannot race the registration.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn unregistered_oauth2_provider_name_is_rejected_on_save_and_import() {
    let _registry = OAUTH2_REGISTRY_LOCK.lock().await;
    AuthProviders::unregister("telegram");

    let (router, app, token) = superuser_router("oauth2-provider-registry-save").await;
    let patch = json!({
        "oauth2": {
            "enabled": true,
            "providers": [telegram_provider_config()],
        }
    });

    // PATCH /api/collections/users: unregistered -> PocketBase's envelope.
    let (status, error) = send_token(
        &router,
        Method::PATCH,
        "/api/collections/users",
        &token,
        patch.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    assert_eq!(error["message"], "Failed to update collection.", "{error}");
    let provider_error = &error["data"]["oauth2"]["providers"]["0"]["name"];
    assert_eq!(
        provider_error["code"], "validation_missing_provider",
        "{error}"
    );
    assert_eq!(
        provider_error["message"], MISSING_PROVIDER_MESSAGE,
        "{error}"
    );
    assert_eq!(provider_error["params"]["name"], "telegram", "{error}");
    // The rejected save must not have touched the stored collection.
    assert!(
        !app.collection(USERS)
            .expect("users")
            .options
            .as_auth()
            .expect("auth options")
            .oauth2
            .enabled,
        "a rejected save must not persist the OAuth2 config"
    );

    // PUT /api/collections/import: the validator runs after `SaveNoValidate`,
    // so the failure is PB's nested `validation_collections_import_failure`
    // envelope and the whole import is rolled back.
    let import_body = json!({
        "collections": [{
            "name": "import_clients",
            "type": "auth",
            "oauth2": {
                "enabled": true,
                "providers": [telegram_provider_config()],
            },
        }]
    });
    let (status, error) = send_token(
        &router,
        Method::PUT,
        "/api/collections/import",
        &token,
        import_body.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    assert_eq!(error["message"], "Failed to import collections.", "{error}");
    assert_eq!(
        error["data"]["collections"]["code"], "validation_collections_import_failure",
        "{error}"
    );
    let import_message = error["data"]["collections"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(
        import_message.starts_with("Data validations failed for collection \"import_clients\" ("),
        "{import_message}"
    );
    assert!(
        import_message.contains(MISSING_PROVIDER_MESSAGE),
        "{import_message}"
    );
    assert!(
        app.collection("import_clients").is_none(),
        "a failed import must roll back its saves"
    );

    // `auth.Providers["telegram"] = factory` equivalent: the exact same saves
    // now pass, both through the API and through the import path.
    AuthProviders::register_provider("telegram", telegram_provider_template());

    let (status, saved) = send_token(
        &router,
        Method::PATCH,
        "/api/collections/users",
        &token,
        patch,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["oauth2"]["enabled"], json!(true), "{saved}");
    assert_eq!(
        saved["oauth2"]["providers"][0]["name"], "telegram",
        "{saved}"
    );
    assert_eq!(
        saved["oauth2"]["providers"][0]["clientId"], "telegram-client",
        "{saved}"
    );

    let (status, body) = send_token(
        &router,
        Method::PUT,
        "/api/collections/import",
        &token,
        import_body,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(
        app.collection("import_clients").is_some(),
        "the registered import must be committed"
    );

    AuthProviders::unregister("telegram");
}

/// `OAuth2Config.Validate` returns before it looks at the providers when OAuth2
/// is disabled, so a configured-but-unregistered name is not checked.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn unregistered_provider_names_are_ignored_while_oauth2_is_disabled() {
    let _registry = OAUTH2_REGISTRY_LOCK.lock().await;
    AuthProviders::unregister("telegram");

    let (router, _app, token) = superuser_router("oauth2-provider-disabled").await;
    let (status, saved) = send_token(
        &router,
        Method::PATCH,
        "/api/collections/users",
        &token,
        json!({
            "oauth2": {
                "enabled": false,
                "providers": [telegram_provider_config()],
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["oauth2"]["enabled"], json!(false), "{saved}");
    assert_eq!(
        saved["oauth2"]["providers"][0]["name"], "telegram",
        "{saved}"
    );
}

/// Go's duplicate-name rule is a field rule that runs before ozzo validates the
/// provider structs, so a duplicated name reports only
/// `validation_duplicated_provider` (the unresolved-name check never runs).
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_duplicated_provider_name_reports_only_the_duplicate() {
    let _registry = OAUTH2_REGISTRY_LOCK.lock().await;
    AuthProviders::unregister("telegram");

    let (router, _app, token) = superuser_router("oauth2-provider-duplicate").await;
    let (status, error) = send_token(
        &router,
        Method::PATCH,
        "/api/collections/users",
        &token,
        json!({
            "oauth2": {
                "enabled": true,
                "providers": [telegram_provider_config(), telegram_provider_config()],
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    let providers = &error["data"]["oauth2"]["providers"];
    assert_eq!(
        providers["1"]["name"]["code"], "validation_duplicated_provider",
        "{error}"
    );
    assert!(
        providers.get("0").is_none_or(Value::is_null),
        "the duplicate short-circuits the per-provider name check: {error}"
    );
}

/// Every provider upstream PocketBase v0.42.3 registers still saves: the 32
/// names are resolved by the built-in half of the registry, not by the custom
/// registrations.
#[tokio::test]
async fn every_builtin_oauth2_provider_name_still_saves() {
    let (router, _app, token) = superuser_router("oauth2-provider-builtins").await;

    let builtins = &ferrobase_auth::oauth2::PROVIDERS;
    assert_eq!(
        builtins.len(),
        32,
        "PocketBase v0.42.3 registers 32 providers"
    );
    let providers: Vec<Value> = builtins
        .iter()
        .map(|defaults| {
            json!({
                "name": defaults.name,
                "clientId": format!("{}-client", defaults.name),
                "clientSecret": "client-secret",
            })
        })
        .collect();

    let (status, saved) = send_token(
        &router,
        Method::PATCH,
        "/api/collections/users",
        &token,
        json!({ "oauth2": { "enabled": true, "providers": providers } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let saved_providers = saved["oauth2"]["providers"]
        .as_array()
        .expect("providers array");
    assert_eq!(saved_providers.len(), builtins.len(), "{saved}");
    for (defaults, provider) in builtins.iter().zip(saved_providers) {
        assert_eq!(provider["name"], defaults.name, "{saved}");
    }
}

// ---------------------------------------------------------------------------
// Public `RecordAuthResponse` for custom login routes
// ---------------------------------------------------------------------------

/// Seeds a user, optionally enables MFA/OAuth2, runs `setup` and returns an app
/// whose router carries a custom login endpoint built on
/// [`record_auth_response`].
async fn custom_auth_server(
    label: &str,
    mfa: bool,
    setup: impl FnOnce(&mut App),
) -> (Arc<App>, Router, String) {
    let config = Config::new(unique_dir(label), "127.0.0.1:0".parse().unwrap(), true);
    let mut app = App::new(config);
    app.bootstrap().await.expect("bootstrap app");

    if mfa {
        let mut collection = (*app.collection(USERS).expect("users")).clone();
        let old = collection.clone();
        {
            let options = collection.options.as_auth_mut().expect("auth options");
            options.oauth2.enabled = true;
            options.mfa.enabled = true;
        }
        app.save_collection(&mut collection, Some(&old))
            .await
            .expect("enable MFA");
    }

    let id = seed_auth_record(&app, "custom@test.local", "pass-1234", 0).await;
    setup(&mut app);

    let app = Arc::new(app);
    let router = router_with_custom(Arc::clone(&app), |routes| {
        routes.post("/api/custom-telegram-auth", custom_login);
    })
    .expect("custom router");
    (app, router, id)
}

/// The custom route handler: resolve the auth record by identity and answer with
/// PocketBase's `apis.RecordAuthResponse(e, record, "telegram", meta)`.
async fn custom_login(State(app): State<Arc<App>>, request: axum::extract::Request) -> Response {
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, 64 * 1024).await.unwrap_or_default();
    let payload: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let identity = payload["identity"].as_str().unwrap_or_default().to_owned();
    if identity.is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }

    let record_id = match app
        .db()
        .with_conn(move |conn| {
            conn.query_row(
                "SELECT id FROM users WHERE email = ?1 LIMIT 1",
                [&identity],
                |row| row.get::<_, String>(0),
            )
        })
        .await
    {
        Ok(id) => id,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };

    let collection = app.collection(USERS).expect("users collection");
    // The request body was consumed above; the endpoint still needs the real
    // query/headers for `@request.*` and a `mfaId`.
    let request = Request::from_parts(parts, Body::empty());
    let options = RecordAuthResponseOptions {
        auth_method: "telegram",
        meta: Some(json!({ "isNew": false, "provider": "telegram" })),
        request: Some(RecordAuthRequest::from_http(&app, &request)),
        ..RecordAuthResponseOptions::default()
    };
    match record_auth_response(Arc::clone(&app), &collection, &record_id, options).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

/// A custom login route answers `200 {token, record, meta}`, fires
/// `OnRecordAuthRequest` with the token/meta, and the issued token is a normal
/// refreshable auth token.
#[tokio::test]
async fn a_custom_route_can_return_a_record_auth_response() {
    let log = new_log();
    let setup_log = Arc::clone(&log);
    let (app, router, record_id) = custom_auth_server("custom-auth-response", false, |app| {
        let log = Arc::clone(&setup_log);
        app.hooks_mut().on_record_auth_request.bind(move |event| {
            let seen = capture(event);
            let log = Arc::clone(&log);
            Box::pin(async move {
                log.lock().unwrap().push(seen);
                event.next().await?;
                Ok(())
            })
        });
    })
    .await;

    let (status, body) = send_router(
        &router,
        Method::POST,
        "/api/custom-telegram-auth",
        &json!({ "identity": "custom@test.local" }).to_string(),
        None,
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["record"]["id"], json!(record_id));
    assert_eq!(body["record"]["email"], "custom@test.local");
    assert_eq!(
        body["meta"],
        json!({ "isNew": false, "provider": "telegram" })
    );
    let token = body["token"].as_str().expect("token").to_owned();
    assert!(!token.is_empty());

    // OnRecordAuthRequest saw the same token/meta the response carries.
    let seen = only_event(&log, AuthFlow::Auth);
    assert_eq!(seen.record_id.as_deref(), Some(record_id.as_str()));
    assert_eq!(seen.token.as_deref(), Some(token.as_str()));
    assert_eq!(seen.meta, json!({ "isNew": false, "provider": "telegram" }));

    // The token is refreshable: `/auth-refresh` accepts it and issues a new one.
    let (status, refreshed) = send_router(
        &router,
        Method::POST,
        "/api/collections/users/auth-refresh",
        "",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{refreshed}");
    assert_eq!(refreshed["record"]["id"], json!(record_id));
    let refreshed_token = refreshed["token"].as_str().expect("refreshed token");
    // The refresh endpoint re-signs the token; an identical second would produce
    // the same HS256 string, so assert the verified identity instead.
    let claims = jwt::verify_unverified(refreshed_token, ferrobase_auth::now_unix())
        .expect("refreshed auth token");
    assert_eq!(claims.id, record_id);
    assert_eq!(
        claims.refreshable,
        Some(true),
        "the custom-route token must stay refreshable"
    );

    // The response never persisted the temporary meta.
    assert_eq!(
        db_count(&app, "SELECT COUNT(*) FROM users").await,
        1,
        "the custom login must not create a second record"
    );
}

/// MFA is part of `RecordAuthResponse`' semantics: the first factor answers
/// `401 {"mfaId": ...}` and no token is issued.
#[tokio::test]
async fn a_custom_route_record_auth_response_runs_the_mfa_step() {
    let (_app, router, _record_id) = custom_auth_server("custom-auth-mfa", true, |_| {}).await;

    let (status, body) = send_router(
        &router,
        Method::POST,
        "/api/custom-telegram-auth",
        &json!({ "identity": "custom@test.local" }).to_string(),
        None,
        None,
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(
        body["mfaId"].as_str().is_some_and(|id| !id.is_empty()),
        "the first MFA factor must answer with an mfaId: {body}"
    );
    assert!(body.get("token").is_none(), "{body}");
}
