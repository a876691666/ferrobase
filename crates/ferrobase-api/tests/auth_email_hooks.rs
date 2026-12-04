//! Auth email request hook (`on_record_*_request`) integration tests.
//!
//! PocketBase wires six runtime hooks around the auth email endpoints:
//! `OnRecordRequestVerificationRequest`, `OnRecordConfirmVerificationRequest`,
//! `OnRecordRequestPasswordResetRequest`, `OnRecordConfirmPasswordResetRequest`,
//! `OnRecordRequestEmailChangeRequest` and `OnRecordConfirmEmailChangeRequest`.
//! Ferrobase fires them from `email_api.rs` with one typed event per slot (the
//! `Captured` impls below map each payload to its [`AuthFlow`]), tagged by the
//! auth collection name **and** id.
//!
//! These tests pin the contract end to end through the real router: each hook
//! fires exactly once per flow with the expected payload, `record`
//! (request-verification), `password` / `new_email` mutations are read back by
//! the handler, a handler error becomes PocketBase's generic `400` envelope
//! (without sending the mail or writing the record) and tag filtering matches
//! both the collection name and its id.

mod common;

use common::unique_dir;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ferrobase_api::router;
use ferrobase_auth::jwt;
use ferrobase_auth::password::{hash_password, verify_password};
use ferrobase_core::hooks::hook_error;
use ferrobase_core::{
    App, AuthFlow, ChainEvent, Config, RecordConfirmEmailChangeRequestEvent,
    RecordConfirmPasswordResetRequestEvent, RecordConfirmVerificationRequestEvent,
    RecordRequestEmailChangeRequestEvent, RecordRequestPasswordResetRequestEvent,
    RecordRequestVerificationRequestEvent,
};
use ferrobase_jobs::mailer::{Mailer, MemoryMailer};
use ferrobase_schema::quote_identifier;
use http_body_util::BodyExt;
use rusqlite::types::Value as SqlValue;
use serde_json::{Value, json};
use tower::ServiceExt;

const USERS: &str = "users";
const GENERIC_HOOK_MESSAGE: &str = "Something went wrong while processing your request.";

struct TestServer {
    app: Arc<App>,
    router: axum::Router,
    mailer: Arc<MemoryMailer>,
}

/// Boots a fresh app, applies `setup` (hook bindings) and installs a memory
/// mailer so every rendered message can be captured.
async fn test_server<F>(setup: F) -> TestServer
where
    F: FnOnce(&mut App),
{
    let config = Config::new(
        unique_dir("auth-email-hooks"),
        "127.0.0.1:0".parse().unwrap(),
        true,
    );
    let mut app = App::new(config);
    app.bootstrap().await.expect("bootstrap app");
    setup(&mut app);
    let app = Arc::new(app);
    let mailer = Arc::new(MemoryMailer::new());
    app.set_mailer_override(Arc::clone(&mailer) as Arc<dyn Mailer>);
    let router = router(Arc::clone(&app));
    TestServer {
        app,
        router,
        mailer,
    }
}

/// One captured auth hook event, flattened for assertions.
#[derive(Clone, Debug)]
struct Seen {
    flow: AuthFlow,
    collection: String,
    record_id: Option<String>,
    identity: Option<String>,
    token: Option<String>,
    password: Option<String>,
    new_email: Option<String>,
    actor_id: Option<String>,
    method: String,
    request_context: String,
}

type Log = Arc<Mutex<Vec<Seen>>>;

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
                    record_id: self
                        .record
                        .as_ref()
                        .map(|record| record.id().to_owned())
                        .filter(|id| !id.is_empty()),
                    identity: self.identity.clone(),
                    token: self.token.clone(),
                    password: self.password.clone(),
                    new_email: self.new_email.clone(),
                    actor_id: self.actor.as_ref().map(|actor| actor.id.clone()),
                    method: self.context.method.clone(),
                    request_context: self.context.context.clone(),
                }
            }
        }
    };
}

capture_event!(
    RecordRequestVerificationRequestEvent,
    AuthFlow::RequestVerification
);
capture_event!(
    RecordConfirmVerificationRequestEvent,
    AuthFlow::ConfirmVerification
);
capture_event!(
    RecordRequestPasswordResetRequestEvent,
    AuthFlow::RequestPasswordReset
);
capture_event!(
    RecordConfirmPasswordResetRequestEvent,
    AuthFlow::ConfirmPasswordReset
);
capture_event!(
    RecordRequestEmailChangeRequestEvent,
    AuthFlow::RequestEmailChange
);
capture_event!(
    RecordConfirmEmailChangeRequestEvent,
    AuthFlow::ConfirmEmailChange
);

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

fn bind_all(app: &mut App, log: &Log) {
    bind_recorder!(app, log, on_record_request_verification_request);
    bind_recorder!(app, log, on_record_confirm_verification_request);
    bind_recorder!(app, log, on_record_request_password_reset_request);
    bind_recorder!(app, log, on_record_confirm_password_reset_request);
    bind_recorder!(app, log, on_record_request_email_change_request);
    bind_recorder!(app, log, on_record_confirm_email_change_request);
}

/// Seeds an auth record through SQL (bypassing the record create rules).
async fn seed_auth_record(app: &App, email: &str, verified: bool, password: &str) -> String {
    let id = format!("u{:014}", {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        NEXT.fetch_add(1, Ordering::Relaxed)
    });
    let hash = hash_password(password).expect("hash password");
    let token_key = ferrobase_auth::random::random_string(50);
    let now = "2026-01-01 00:00:00.000Z";
    let sql = format!(
        "INSERT INTO {} (`id`, `password`, `tokenKey`, `email`, `emailVisibility`, `verified`, `created`, `updated`)
         VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?6)",
        quote_identifier(USERS)
    );
    let values = [
        SqlValue::Text(id.clone()),
        SqlValue::Text(hash),
        SqlValue::Text(token_key),
        SqlValue::Text(email.to_owned()),
        SqlValue::Integer(i64::from(verified)),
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

async fn db_bool(app: &App, sql: &str, id: &str) -> bool {
    let sql = sql.to_owned();
    let id = id.to_owned();
    app.db()
        .with_conn(move |conn| conn.query_row(&sql, [id], |row| row.get::<_, i64>(0)))
        .await
        .expect("query bool")
        != 0
}

async fn stored_email(app: &App, id: &str) -> String {
    db_text(app, "SELECT email FROM users WHERE id = ?1", id).await
}

async fn stored_password_hash(app: &App, id: &str) -> String {
    db_text(app, "SELECT password FROM users WHERE id = ?1", id).await
}

async fn verified(app: &App, id: &str) -> bool {
    db_bool(app, "SELECT verified FROM users WHERE id = ?1", id).await
}

/// Signs a record auth token for `request-email-change`.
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

/// Extracts the token embedded after `prefix` in a rendered email body.
fn token_from(html: &str, prefix: &str) -> String {
    let start = html
        .find(prefix)
        .unwrap_or_else(|| panic!("{prefix} missing from {html}"))
        + prefix.len();
    let rest = &html[start..];
    let end = rest.find(['"', '<', ' ']).unwrap_or(rest.len());
    rest[..end].to_owned()
}

async fn send(
    server: &TestServer,
    method: Method,
    uri: &str,
    body: &str,
    token: Option<&str>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, token);
    }
    let request = builder.body(Body::from(body.to_owned())).expect("request");
    let response = server
        .router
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

async fn post(server: &TestServer, uri: &str, body: &str) -> (StatusCode, Value) {
    send(server, Method::POST, uri, body, None).await
}

async fn post_auth(server: &TestServer, uri: &str, body: &str, token: &str) -> (StatusCode, Value) {
    send(server, Method::POST, uri, body, Some(token)).await
}

/// Requests a verification mail and returns the embedded confirmation token.
async fn request_verification_token(server: &TestServer, email: &str) -> String {
    let (status, body) = post(
        server,
        "/api/collections/users/request-verification",
        &json!({ "email": email }).to_string(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "request-verification: {body}"
    );
    let message = server.mailer.last().expect("verification email");
    token_from(&message.html, "/auth/confirm-verification/")
}

/// Requests a password reset mail and returns the embedded confirmation token.
async fn request_password_reset_token(server: &TestServer, email: &str) -> String {
    let (status, body) = post(
        server,
        "/api/collections/users/request-password-reset",
        &json!({ "email": email }).to_string(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "request-password-reset: {body}"
    );
    let message = server.mailer.last().expect("password reset email");
    token_from(&message.html, "/auth/confirm-password-reset/")
}

async fn confirm_password_reset(server: &TestServer, token: &str, password: &str) -> Value {
    let (status, body) = post(
        server,
        "/api/collections/users/confirm-password-reset",
        &json!({
            "token": token,
            "password": password,
            "passwordConfirm": password,
        })
        .to_string(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "confirm-password-reset: {body}"
    );
    body
}

fn assert_generic_400(status: StatusCode, body: &Value) {
    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(
        body["message"], GENERIC_HOOK_MESSAGE,
        "an auth hook error must keep PocketBase's generic 400 envelope"
    );
}

fn flows(log: &Log) -> Vec<AuthFlow> {
    log.lock().unwrap().iter().map(|seen| seen.flow).collect()
}

#[tokio::test]
async fn every_email_hook_fires_once_with_the_flow_payload() {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let bind_log = Arc::clone(&log);
    let server = test_server(move |app| bind_all(app, &bind_log)).await;

    let email = "flow@example.com";
    let user_id = seed_auth_record(&server.app, email, false, "1234567890").await;

    // 1. request-verification -> 2. confirm-verification
    let verification_token = request_verification_token(&server, email).await;
    let (status, body) = post(
        &server,
        "/api/collections/users/confirm-verification",
        &json!({ "token": verification_token }).to_string(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "confirm-verification: {body}"
    );
    assert!(verified(&server.app, &user_id).await);

    // 3. request-password-reset -> 4. confirm-password-reset
    let reset_token = request_password_reset_token(&server, email).await;
    confirm_password_reset(&server, &reset_token, "newpass1234").await;
    let hash = stored_password_hash(&server.app, &user_id).await;
    assert!(verify_password("newpass1234", &hash));

    // 5. request-email-change -> 6. confirm-email-change
    let auth = auth_header(&server.app, &user_id).await;
    let (status, body) = post_auth(
        &server,
        "/api/collections/users/request-email-change",
        &json!({ "newEmail": "target@example.com" }).to_string(),
        &auth,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "request-email-change: {body}"
    );
    let change_message = server.mailer.last().expect("email change email");
    assert_eq!(change_message.to[0].address, "target@example.com");
    let change_token = token_from(&change_message.html, "/auth/confirm-email-change/");

    let (status, body) = post(
        &server,
        "/api/collections/users/confirm-email-change",
        &json!({ "token": change_token, "password": "newpass1234" }).to_string(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "confirm-email-change: {body}"
    );
    assert_eq!(
        stored_email(&server.app, &user_id).await,
        "target@example.com"
    );

    let events = log.lock().unwrap().clone();
    assert_eq!(
        events.len(),
        6,
        "exactly one hook per flow, got {events:#?}"
    );
    assert_eq!(
        flows(&log),
        vec![
            AuthFlow::RequestVerification,
            AuthFlow::ConfirmVerification,
            AuthFlow::RequestPasswordReset,
            AuthFlow::ConfirmPasswordReset,
            AuthFlow::RequestEmailChange,
            AuthFlow::ConfirmEmailChange,
        ]
    );

    for event in &events {
        assert_eq!(event.collection, USERS);
        assert_eq!(
            event.record_id.as_deref(),
            Some(user_id.as_str()),
            "the resolved auth record is on every event: {event:?}"
        );
        assert_eq!(event.method, "POST");
        assert_eq!(event.request_context, "default");
    }

    // Request flows carry the submitted identity, confirm flows the token.
    assert_eq!(events[0].identity.as_deref(), Some(email));
    assert!(events[1].token.is_some());
    assert_eq!(events[2].identity.as_deref(), Some(email));
    assert_eq!(events[3].token.as_deref(), Some(reset_token.as_str()));
    assert_eq!(events[3].password.as_deref(), Some("newpass1234"));
    assert_eq!(events[4].identity.as_deref(), Some(email));
    assert_eq!(events[4].new_email.as_deref(), Some("target@example.com"));
    assert_eq!(
        events[4].actor_id.as_deref(),
        Some(user_id.as_str()),
        "request-email-change is authenticated"
    );
    assert_eq!(events[5].token.as_deref(), Some(change_token.as_str()));
    assert_eq!(events[5].new_email.as_deref(), Some("target@example.com"));
}

#[tokio::test]
async fn confirm_password_reset_hook_can_replace_the_password() {
    let server = test_server(|app| {
        app.hooks_mut()
            .on_record_confirm_password_reset_request
            .bind(|event| {
                Box::pin(async move {
                    assert_eq!(
                        event.password.as_deref(),
                        Some("submitted-pass-1"),
                        "the handler sees the submitted password before replacing it"
                    );
                    event.password = Some("hooked-password-1".to_owned());
                    event.next().await?;
                    Ok(())
                })
            });
    })
    .await;

    let email = "mutate-password@example.com";
    let user_id = seed_auth_record(&server.app, email, false, "1234567890").await;

    let token = request_password_reset_token(&server, email).await;
    confirm_password_reset(&server, &token, "submitted-pass-1").await;

    let hash = stored_password_hash(&server.app, &user_id).await;
    assert!(
        verify_password("hooked-password-1", &hash),
        "the handler must hash the password read back from the event"
    );
    assert!(
        !verify_password("submitted-pass-1", &hash),
        "the submitted password must not be applied when the hook replaces it"
    );
}

#[tokio::test]
async fn request_email_change_hook_can_redirect_the_confirmation() {
    let server = test_server(|app| {
        app.hooks_mut()
            .on_record_request_email_change_request
            .bind(|event| {
                Box::pin(async move {
                    assert_eq!(event.collection.name, USERS);
                    assert_eq!(event.new_email.as_deref(), Some("requested@example.com"));
                    event.new_email = Some("redirected@example.com".to_owned());
                    event.next().await?;
                    Ok(())
                })
            });
    })
    .await;

    let email = "old@example.com";
    let user_id = seed_auth_record(&server.app, email, false, "1234567890").await;
    let auth = auth_header(&server.app, &user_id).await;

    let (status, body) = post_auth(
        &server,
        "/api/collections/users/request-email-change",
        &json!({ "newEmail": "requested@example.com" }).to_string(),
        &auth,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "request-email-change: {body}"
    );

    let message = server.mailer.last().expect("email change email");
    assert_eq!(
        message.to[0].address, "redirected@example.com",
        "the mail must go to the address read back from the event"
    );

    // The token embedded in that mail therefore targets the redirected address.
    let token = token_from(&message.html, "/auth/confirm-email-change/");
    let (status, body) = post(
        &server,
        "/api/collections/users/confirm-email-change",
        &json!({ "token": token, "password": "1234567890" }).to_string(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "confirm-email-change: {body}"
    );
    assert_eq!(
        stored_email(&server.app, &user_id).await,
        "redirected@example.com"
    );
}

#[tokio::test]
async fn request_email_change_hook_mutation_is_validated_by_confirm() {
    // A redirected-but-taken address must not silently overwrite another
    // record: the confirm step re-checks uniqueness before writing.
    let server = test_server(|app| {
        app.hooks_mut()
            .on_record_request_email_change_request
            .bind(|event| {
                Box::pin(async move {
                    event.new_email = Some("taken@example.com".to_owned());
                    event.next().await?;
                    Ok(())
                })
            });
    })
    .await;

    seed_auth_record(&server.app, "taken@example.com", false, "1234567890").await;
    let user_id = seed_auth_record(&server.app, "old@example.com", false, "1234567890").await;
    let auth = auth_header(&server.app, &user_id).await;

    let (status, _) = post_auth(
        &server,
        "/api/collections/users/request-email-change",
        &json!({ "newEmail": "fresh@example.com" }).to_string(),
        &auth,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let message = server.mailer.last().expect("email change email");
    let token = token_from(&message.html, "/auth/confirm-email-change/");
    let (status, body) = post(
        &server,
        "/api/collections/users/confirm-email-change",
        &json!({ "token": token, "password": "1234567890" }).to_string(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a taken redirected address must be rejected: {body}"
    );
    assert_eq!(stored_email(&server.app, &user_id).await, "old@example.com");
}

#[tokio::test]
async fn request_hook_error_is_a_generic_400_and_sends_no_mail() {
    let server = test_server(|app| {
        app.hooks_mut()
            .on_record_request_verification_request
            .bind(|_| Box::pin(async { Err(hook_error("boom")) }));
    })
    .await;
    seed_auth_record(&server.app, "abort@example.com", false, "1234567890").await;

    let (status, body) = post(
        &server,
        "/api/collections/users/request-verification",
        r#"{"email":"abort@example.com"}"#,
    )
    .await;
    assert_generic_400(status, &body);
    assert!(
        server.mailer.is_empty(),
        "an aborted request hook must not send the verification mail"
    );
}

/// PocketBase triggers `OnRecordRequestVerificationRequest` before its callback
/// checks `Record.Verified()` (`apis/record_auth_verification_request.go:53-56`),
/// so an already-verified record still reaches the hook and then answers a
/// mail-less `204`. The 2 minute limiter only guards unverified records
/// (`:41-42`), hence every repeat request fires the hook again.
#[tokio::test]
async fn verified_records_still_fire_the_request_verification_hook() {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let bind_log = Arc::clone(&log);
    let server = test_server(move |app| {
        bind_recorder!(app, &bind_log, on_record_request_verification_request);
    })
    .await;

    let email = "verified@example.com";
    let user_id = seed_auth_record(&server.app, email, true, "1234567890").await;

    for attempt in 0..2 {
        let (status, body) = post(
            &server,
            "/api/collections/users/request-verification",
            &json!({ "email": email }).to_string(),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "verified request #{attempt}: {body}"
        );
    }

    let events = log.lock().unwrap().clone();
    assert_eq!(
        events.len(),
        2,
        "a verified record must fire the hook on every request: {events:#?}"
    );
    for event in &events {
        assert_eq!(event.method, "POST");
        assert_eq!(event.collection, USERS);
        assert_eq!(event.record_id.as_deref(), Some(user_id.as_str()));
        assert_eq!(event.identity.as_deref(), Some(email));
    }
    assert!(
        server.mailer.is_empty(),
        "an already-verified record must not receive a verification mail"
    );
}

/// The verified branch's `204` is written inside the hook callback, after the
/// handlers (`apis/record_auth_verification_request.go:54-56`). An aborting
/// handler therefore surfaces as the generic `400` even for a verified record,
/// exactly like the unverified path.
#[tokio::test]
async fn verified_request_hook_error_is_a_generic_400() {
    let server = test_server(|app| {
        app.hooks_mut()
            .on_record_request_verification_request
            .bind(|_| Box::pin(async { Err(hook_error("boom")) }));
    })
    .await;
    let email = "verified-abort@example.com";
    let user_id = seed_auth_record(&server.app, email, true, "1234567890").await;

    let (status, body) = post(
        &server,
        "/api/collections/users/request-verification",
        &json!({ "email": email }).to_string(),
    )
    .await;

    assert_generic_400(status, &body);
    assert!(
        server.mailer.is_empty(),
        "an aborted hook must not send the verification mail"
    );
    assert!(
        verified(&server.app, &user_id).await,
        "request-verification must never unverify a record"
    );
}

/// The hook must stay unfired where PocketBase never reaches it: an unknown
/// email answers an eager `204` before the trigger
/// (`apis/record_auth_verification_request.go:34-39`) and an unverified record
/// inside its 2 minute resend window answers an eager `204` too (`:41-48`).
#[tokio::test]
async fn request_verification_hook_skips_unknown_and_resend_limited_emails() {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let bind_log = Arc::clone(&log);
    let server = test_server(move |app| {
        bind_recorder!(app, &bind_log, on_record_request_verification_request);
    })
    .await;

    let email = "limited@example.com";
    seed_auth_record(&server.app, email, false, "1234567890").await;

    // 1. The first request mails and arms the 2 minute limiter -> one event.
    let (status, body) = post(
        &server,
        "/api/collections/users/request-verification",
        &json!({ "email": email }).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(server.mailer.count(), 1);

    // 2. A repeat inside the window is still `204`, mails nothing and must not
    // reach the hook.
    let (status, body) = post(
        &server,
        "/api/collections/users/request-verification",
        &json!({ "email": email }).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(server.mailer.count(), 1);

    // 3. An unknown email is an enumeration-protected `204` before the hook.
    let (status, body) = post(
        &server,
        "/api/collections/users/request-verification",
        r#"{"email":"missing@example.com"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(server.mailer.count(), 1);

    assert_eq!(
        log.lock().unwrap().len(),
        1,
        "only the mailable request reaches the hook"
    );
}

/// PocketBase's default callback branches on `e.Record.Verified()`
/// (`apis/record_auth_verification_request.go:54-56`), i.e. on the record the
/// handler chain left behind, and mails through that same `e.Record` (`:61`).
/// A handler that marks an unverified record verified therefore mails nothing
/// and, because no send happens, arms no resend window (`:58-73`) — the very
/// next request reaches the hook again.
#[tokio::test]
async fn request_verification_hook_can_mark_the_record_verified() {
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let bind_seen = Arc::clone(&seen);
    let server = test_server(move |app| {
        let seen = Arc::clone(&bind_seen);
        app.hooks_mut()
            .on_record_request_verification_request
            .bind(move |event| {
                let seen = Arc::clone(&seen);
                Box::pin(async move {
                    let record = event
                        .record
                        .as_mut()
                        .expect("the request-verification event carries the record");
                    record.set("verified", true);
                    seen.lock().unwrap().push(record.id().to_owned());
                    event.next().await?;
                    Ok(())
                })
            });
    })
    .await;

    let email = "hook-verifies@example.com";
    let user_id = seed_auth_record(&server.app, email, false, "1234567890").await;

    for attempt in 0..2 {
        let (status, body) = post(
            &server,
            "/api/collections/users/request-verification",
            &json!({ "email": email }).to_string(),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "hook-verified request #{attempt}: {body}"
        );
    }

    assert!(
        server.mailer.is_empty(),
        "a record the hook marked verified must not receive a verification mail"
    );
    assert_eq!(
        seen.lock().unwrap().clone(),
        vec![user_id.clone(), user_id.clone()],
        "no send means no resend window: the second request must reach the hook again"
    );
    assert!(
        !verified(&server.app, &user_id).await,
        "the read-back only steers the response branch; it never writes the record"
    );
}

/// The mail target comes from the record read back from the event: a handler
/// that rewrites `email` sends the confirmation to the new address, exactly
/// like PocketBase's `mails.SendRecordVerification(app, e.Record)` (`:61`).
/// The stored row is untouched — this endpoint only mails.
#[tokio::test]
async fn request_verification_hook_can_redirect_the_mail() {
    let server = test_server(|app| {
        app.hooks_mut()
            .on_record_request_verification_request
            .bind(|event| {
                Box::pin(async move {
                    let record = event
                        .record
                        .as_mut()
                        .expect("the request-verification event carries the record");
                    record.set("email", "redirected@example.com");
                    event.next().await?;
                    Ok(())
                })
            });
    })
    .await;

    let email = "original@example.com";
    let user_id = seed_auth_record(&server.app, email, false, "1234567890").await;

    let (status, body) = post(
        &server,
        "/api/collections/users/request-verification",
        &json!({ "email": email }).to_string(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "request-verification: {body}"
    );

    assert_eq!(server.mailer.count(), 1, "exactly one verification mail");
    let message = server.mailer.last().expect("verification email");
    assert_eq!(
        message.to[0].address, "redirected@example.com",
        "the recipient must be the email read back from the hook event"
    );
    assert_eq!(
        stored_email(&server.app, &user_id).await,
        email,
        "request-verification only mails; the stored address is untouched"
    );
}

#[tokio::test]
async fn confirm_hook_error_is_a_generic_400_and_skips_the_write() {
    let server = test_server(|app| {
        app.hooks_mut()
            .on_record_confirm_verification_request
            .bind(|_| Box::pin(async { Err(hook_error("boom")) }));
    })
    .await;
    let email = "abort-confirm@example.com";
    let user_id = seed_auth_record(&server.app, email, false, "1234567890").await;

    let token = request_verification_token(&server, email).await;
    let (status, body) = post(
        &server,
        "/api/collections/users/confirm-verification",
        &json!({ "token": token }).to_string(),
    )
    .await;
    assert_generic_400(status, &body);
    assert!(
        !verified(&server.app, &user_id).await,
        "an aborted confirm hook must not mark the record verified"
    );
}

#[tokio::test]
async fn hooks_match_the_collection_name_and_id_tags() {
    let hits: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));

    let by_name = Arc::clone(&hits);
    let by_id = Arc::clone(&hits);
    let untagged = Arc::clone(&hits);
    let other = Arc::clone(&hits);
    let server = test_server(move |app| {
        let collection_id = app.collection(USERS).expect("users collection").id.clone();

        app.hooks_mut()
            .on_record_request_verification_request
            .bind_tagged(USERS, 0, move |event| {
                let hits = Arc::clone(&by_name);
                Box::pin(async move {
                    hits.lock().unwrap().push("name");
                    event.next().await?;
                    Ok(())
                })
            });
        app.hooks_mut()
            .on_record_request_verification_request
            .bind_tagged(collection_id, 0, move |event| {
                let hits = Arc::clone(&by_id);
                Box::pin(async move {
                    hits.lock().unwrap().push("id");
                    event.next().await?;
                    Ok(())
                })
            });
        app.hooks_mut()
            .on_record_request_verification_request
            .bind_tagged("some_other_collection", 0, move |event| {
                let hits = Arc::clone(&other);
                Box::pin(async move {
                    hits.lock().unwrap().push("other");
                    event.next().await?;
                    Ok(())
                })
            });
        app.hooks_mut()
            .on_record_request_verification_request
            .bind(move |event| {
                let hits = Arc::clone(&untagged);
                Box::pin(async move {
                    hits.lock().unwrap().push("untagged");
                    event.next().await?;
                    Ok(())
                })
            });
    })
    .await;

    seed_auth_record(&server.app, "tags@example.com", false, "1234567890").await;
    let (status, body) = post(
        &server,
        "/api/collections/users/request-verification",
        r#"{"email":"tags@example.com"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "response: {body}");

    assert_eq!(
        hits.lock().unwrap().clone(),
        vec!["name", "id", "untagged"],
        "name and id tags must both match, the other collection must not"
    );
}

#[tokio::test]
async fn invalid_tokens_are_rejected_before_the_confirm_hooks() {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let bind_log = Arc::clone(&log);
    let server = test_server(move |app| bind_all(app, &bind_log)).await;

    let (status, _) = post(
        &server,
        "/api/collections/users/confirm-verification",
        r#"{"token":"not-a-token"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = post(
        &server,
        "/api/collections/users/confirm-password-reset",
        r#"{"token":"not-a-token","password":"newpass1234","passwordConfirm":"newpass1234"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = post(
        &server,
        "/api/collections/users/confirm-email-change",
        r#"{"token":"not-a-token","password":"1234567890"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    assert!(
        log.lock().unwrap().is_empty(),
        "a token that fails validation must abort before the confirm hook fires: {:?}",
        log.lock().unwrap()
    );
}

/// The default runs *inside* `e.Next()`, so a password replaced after the call
/// is too late: the `set_password` write already persisted the submitted value.
#[tokio::test]
async fn confirm_password_reset_after_next_mutation_is_too_late() {
    let server = test_server(|app| {
        app.hooks_mut()
            .on_record_confirm_password_reset_request
            .bind(|event| {
                Box::pin(async move {
                    event.next().await?;
                    // Too late: the row was already hashed and written during
                    // `next()`.
                    event.password = Some("after-next-pass".to_owned());
                    Ok(())
                })
            });
    })
    .await;

    let email = "after-next@example.com";
    let user_id = seed_auth_record(&server.app, email, false, "1234567890").await;

    let token = request_password_reset_token(&server, email).await;
    confirm_password_reset(&server, &token, "submitted-pass-9").await;

    let hash = stored_password_hash(&server.app, &user_id).await;
    assert!(
        verify_password("submitted-pass-9", &hash),
        "the submitted password must be the persisted one"
    );
    assert!(
        !verify_password("after-next-pass", &hash),
        "a password replaced after next() must not reach the row"
    );
}
