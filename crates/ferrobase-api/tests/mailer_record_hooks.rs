//! Record mailer hook (`OnMailerRecord*Send`) integration tests.
//!
//! PocketBase fires one of five flow-specific hooks after the message was
//! rendered and before the transport send, and the generic `OnMailerSend` right
//! after it. These tests drive the real HTTP auth endpoints against a
//! `MemoryMailer` and pin: one event per flow, the flow tag matching
//! (`[collection.name, collection.id]`), flow-specific `meta`, message mutation
//! reaching the transport, the `flow -> generic` ordering and the documented
//! error paths (a hook error aborts the send; a synchronous caller answers
//! `400`, a background caller only logs).

mod common;

use common::unique_dir;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ferrobase_api::auth::{AuthContext, AuthRecord};
use ferrobase_api::decl::{install_all_for, on_mailer_send, on_record_create};
use ferrobase_api::router;
use ferrobase_core::{
    App, ChainEvent, Config, MailerEvent, MailerRecordFlow, RecordEvent, hooks::hook_error,
};
use ferrobase_jobs::mailer::{MailAddress, Mailer, MemoryMailer, Message};
use ferrobase_schema::{Collection, Field};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

/// Bootstraps an app with an auth collection `mailers` whose mails are captured
/// by a [`MemoryMailer`] instead of the configured transport.
async fn test_app(label: &str, otp_enabled: bool) -> (App, Arc<MemoryMailer>, Arc<Collection>) {
    let config = Config::new(unique_dir(label), "127.0.0.1:0".parse().unwrap(), true);
    let mut app = App::new(config);
    app.bootstrap().await.expect("bootstrap app");

    let mut collection = Collection::new_auth("mailers");
    collection.ensure_timestamps();
    if let Ok(options) = collection.options.as_auth_mut() {
        options.auth_rule = Some(String::new());
        options.password_auth.enabled = true;
        options.otp.enabled = otp_enabled;
    }
    app.save_collection(&mut collection, None)
        .await
        .expect("save mailers collection");
    let collection = app
        .collection("mailers")
        .expect("cached mailers collection");

    let mailer = Arc::new(MemoryMailer::new());
    app.set_mailer_override(Arc::clone(&mailer) as Arc<dyn Mailer>);
    (app, mailer, collection)
}

/// Inserts a complete auth record (password + token key) directly, so the auth
/// endpoints can load it without the record pipeline.
async fn seed_record(app: &App, id: &str, email: &str, verified: bool) {
    let password =
        ferrobase_auth::password::hash_password("password123").expect("hash test password");
    let token_key = format!("tokenkey_{id}");
    let id = id.to_owned();
    let email = email.to_owned();
    app.db()
        .with_write(move |conn| {
            conn.execute(
                "INSERT INTO `mailers`
                    (id, email, password, tokenKey, verified, emailVisibility, created, updated)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0,
                         '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                rusqlite::params![id, email, password, token_key, i64::from(verified)],
            )?;
            Ok(())
        })
        .await
        .expect("seed auth record");
}

/// Reads the persisted delivery address of an OTP row (`_otps.sentTo`).
async fn otp_sent_to(app: &App, otp_id: &str) -> String {
    let id = otp_id.to_owned();
    app.db()
        .with_conn(move |conn| {
            conn.query_row("SELECT sentTo FROM `_otps` WHERE id = ?1", [id], |row| {
                row.get::<_, String>(0)
            })
        })
        .await
        .expect("otp sentTo")
}

async fn post(
    app: &Arc<App>,
    path: &str,
    body: &str,
    auth: Option<AuthContext>,
    user_agent: Option<&str>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(user_agent) = user_agent {
        builder = builder.header(header::USER_AGENT, user_agent);
    }
    let mut request = builder
        .body(Body::from(body.to_owned()))
        .expect("build request");
    if let Some(auth) = auth {
        request.extensions_mut().insert(auth);
    }
    let response = router(Arc::clone(app))
        .oneshot(request)
        .await
        .expect("router response");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("read response body")
        .to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("json response")
    };
    (status, value)
}

fn user_auth(collection: &Collection, record_id: &str) -> AuthContext {
    AuthContext {
        record: AuthRecord {
            id: record_id.to_owned(),
            collection_id: collection.id.clone(),
            collection_name: collection.name.clone(),
        },
        token: String::new(),
    }
}

/// One captured verification-flow event, flattened for assertions.
#[derive(Clone, Debug)]
struct SeenVerification {
    flow: MailerRecordFlow,
    record_id: String,
    email: String,
    token: String,
}

#[tokio::test]
async fn verification_hook_fires_once_before_the_generic_mailer_hook() {
    let (mut app, mailer, _collection) = test_app("verification", false).await;
    seed_record(&app, "rec_verify", "verify@example.com", false).await;

    let order: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let seen: Arc<Mutex<Vec<SeenVerification>>> = Arc::new(Mutex::new(Vec::new()));

    let flow_order = Arc::clone(&order);
    let flow_seen = Arc::clone(&seen);
    app.hooks_mut()
        .on_mailer_record_verification_send
        .bind(move |event| {
            flow_order.lock().unwrap().push("flow");
            flow_seen.lock().unwrap().push(SeenVerification {
                flow: event.flow,
                record_id: event.record.id().to_owned(),
                email: event
                    .record
                    .get("email")
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                token: event
                    .meta
                    .get("token")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            });
            // A handler may replace the message; the transport sends this one.
            event.message.subject = "hooked verification".to_owned();
            // The default send is the chain's terminal element.
            Box::pin(async move { event.next().await })
        });

    let generic_order = Arc::clone(&order);
    app.hooks_mut().on_mailer_send.bind(move |event| {
        generic_order.lock().unwrap().push("generic");
        assert_eq!(event.message.subject, "hooked verification");
        // Generic send is a chain too: continue to the transport.
        Box::pin(async move { event.next().await })
    });
    let app = Arc::new(app);

    let (status, body) = post(
        &app,
        "/api/collections/mailers/request-verification",
        &json!({ "email": "verify@example.com" }).to_string(),
        None,
        None,
    )
    .await;
    // PocketBase answers 204 even when the background mail fails.
    assert_eq!(status, StatusCode::NO_CONTENT, "response: {body}");

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "the verification flow hook fires once");
    assert_eq!(seen[0].flow, MailerRecordFlow::Verification);
    assert_eq!(seen[0].record_id, "rec_verify");
    assert_eq!(seen[0].email, "verify@example.com");
    assert!(!seen[0].token.is_empty(), "meta.token is the signed token");

    assert_eq!(
        *order.lock().unwrap(),
        vec!["flow", "generic"],
        "OnMailerRecord*Send runs before the generic OnMailerSend"
    );

    let sent = mailer.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].subject, "hooked verification");
    assert_eq!(sent[0].to[0].address, "verify@example.com");
}

#[tokio::test]
async fn verification_hook_error_is_logged_and_still_answers_204() {
    let (mut app, mailer, _collection) = test_app("verification-error", false).await;
    seed_record(&app, "rec_verify_err", "verify-err@example.com", false).await;

    app.hooks_mut()
        .on_mailer_record_verification_send
        .bind(|_| Box::pin(async { Err(hook_error("verification boom")) }));
    let app = Arc::new(app);

    // Verification mail is a background send in PocketBase: the request still
    // answers 204 and only the log records the failure.
    let (status, _) = post(
        &app,
        "/api/collections/mailers/request-verification",
        &json!({ "email": "verify-err@example.com" }).to_string(),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(mailer.count(), 0, "a hook error aborts the transport send");
}

#[tokio::test]
async fn record_mail_hook_skip_send_suppresses_the_default_send() {
    let (mut app, mailer, _collection) = test_app("skip-send", false).await;
    seed_record(&app, "rec_skip", "skip@example.com", false).await;

    let flow_calls = Arc::new(AtomicU64::new(0));
    let flow_calls_hook = Arc::clone(&flow_calls);
    app.hooks_mut()
        .on_mailer_record_verification_send
        .bind(move |event| {
            flow_calls_hook.fetch_add(1, Ordering::SeqCst);
            // `e.Next()` approximation: the handler delivered the mail itself,
            // so the default send (generic hook + transport) must not run.
            event.skip_send = true;
            Box::pin(async { Ok(()) })
        });

    let generic_calls = Arc::new(AtomicU64::new(0));
    let generic_calls_hook = Arc::clone(&generic_calls);
    app.hooks_mut().on_mailer_send.bind(move |_| {
        generic_calls_hook.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    });
    let app = Arc::new(app);

    let (status, body) = post(
        &app,
        "/api/collections/mailers/request-verification",
        &json!({ "email": "skip@example.com" }).to_string(),
        None,
        None,
    )
    .await;

    // The handler is treated as having handled the mail: the request succeeds.
    assert_eq!(status, StatusCode::NO_CONTENT, "response: {body}");
    assert_eq!(
        flow_calls.load(Ordering::SeqCst),
        1,
        "the flow hook still fires once"
    );
    assert_eq!(
        generic_calls.load(Ordering::SeqCst),
        0,
        "the skipped default send does not fire the generic OnMailerSend"
    );
    assert_eq!(mailer.count(), 0, "skip_send must not reach the transport");
}

#[tokio::test]
async fn flow_hooks_are_tagged_by_collection_name_and_id() {
    let (mut app, mailer, collection) = test_app("tags", false).await;
    seed_record(&app, "rec_tags", "tags@example.com", false).await;

    let name_hits = Arc::new(AtomicU64::new(0));
    let id_hits = Arc::new(AtomicU64::new(0));
    let other_hits = Arc::new(AtomicU64::new(0));

    let counter = Arc::clone(&name_hits);
    app.hooks_mut()
        .on_mailer_record_verification_send
        .bind_tagged("mailers", 0, move |event| {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { event.next().await })
        });
    let counter = Arc::clone(&id_hits);
    let collection_id = collection.id.clone();
    app.hooks_mut()
        .on_mailer_record_verification_send
        .bind_tagged(collection_id, 0, move |event| {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { event.next().await })
        });
    let counter = Arc::clone(&other_hits);
    app.hooks_mut()
        .on_mailer_record_verification_send
        .bind_tagged("someone_else", 0, move |event| {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { event.next().await })
        });
    let app = Arc::new(app);

    let (status, _) = post(
        &app,
        "/api/collections/mailers/request-verification",
        &json!({ "email": "tags@example.com" }).to_string(),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    assert_eq!(name_hits.load(Ordering::SeqCst), 1, "name tag matches");
    assert_eq!(
        id_hits.load(Ordering::SeqCst),
        1,
        "collection id tag matches"
    );
    assert_eq!(
        other_hits.load(Ordering::SeqCst),
        0,
        "other tags do not match"
    );
    assert_eq!(mailer.count(), 1);
}

#[tokio::test]
async fn password_reset_hook_fires_once_with_the_token_meta() {
    let (mut app, mailer, _collection) = test_app("reset", false).await;
    seed_record(&app, "rec_reset", "reset@example.com", true).await;

    let seen: Arc<Mutex<Vec<(MailerRecordFlow, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let hooked = Arc::clone(&seen);
    app.hooks_mut()
        .on_mailer_record_password_reset_send
        .bind(move |event| {
            hooked.lock().unwrap().push((
                event.flow,
                event
                    .meta
                    .get("token")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            ));
            Box::pin(async move { event.next().await })
        });
    let app = Arc::new(app);

    let (status, _) = post(
        &app,
        "/api/collections/mailers/request-password-reset",
        &json!({ "email": "reset@example.com" }).to_string(),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, MailerRecordFlow::PasswordReset);
    assert!(!seen[0].1.is_empty(), "meta.token is the reset token");
    assert_eq!(mailer.count(), 1);
}

#[tokio::test]
async fn email_change_hook_sees_the_new_email_and_reaches_the_transport() {
    let (mut app, mailer, collection) = test_app("change", false).await;
    seed_record(&app, "rec_change", "change@example.com", true).await;

    let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let hooked = Arc::clone(&seen);
    app.hooks_mut()
        .on_mailer_record_email_change_send
        .bind(move |event| {
            hooked.lock().unwrap().push((
                event
                    .meta
                    .get("newEmail")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                event
                    .meta
                    .get("token")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            ));
            event.message.subject = "hooked change".to_owned();
            Box::pin(async move { event.next().await })
        });
    let app = Arc::new(app);

    let (status, body) = post(
        &app,
        "/api/collections/mailers/request-email-change",
        &json!({ "newEmail": "new@example.com" }).to_string(),
        Some(user_auth(&collection, "rec_change")),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "response: {body}");

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "new@example.com");
    assert!(!seen[0].1.is_empty(), "meta.token is the change token");
    let sent = mailer.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].to[0].address, "new@example.com");
    assert_eq!(sent[0].subject, "hooked change");
}

#[tokio::test]
async fn email_change_hook_error_becomes_a_send_failure() {
    let (mut app, mailer, collection) = test_app("change-error", false).await;
    seed_record(&app, "rec_change_err", "change-err@example.com", true).await;

    app.hooks_mut()
        .on_mailer_record_email_change_send
        .bind(|_| Box::pin(async { Err(hook_error("mail hook boom")) }));
    let app = Arc::new(app);

    let (status, body) = post(
        &app,
        "/api/collections/mailers/request-email-change",
        &json!({ "newEmail": "blocked@example.com" }).to_string(),
        Some(user_auth(&collection, "rec_change_err")),
        None,
    )
    .await;
    // The email-change mail is synchronous in Ferrobase (like Go), so the hook
    // error surfaces as the regular send-failure envelope.
    assert_eq!(status, StatusCode::BAD_REQUEST, "response: {body}");
    assert_eq!(body["message"], "Failed to request email change.");
    assert_eq!(
        mailer.count(),
        0,
        "a hook error aborts the send before the transport"
    );
}

#[tokio::test]
async fn otp_hook_fires_once_with_the_otp_meta() {
    let (mut app, mailer, _collection) = test_app("otp", true).await;
    seed_record(&app, "rec_otp", "otp@example.com", true).await;

    let seen: Arc<Mutex<Vec<(MailerRecordFlow, String, String)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let hooked = Arc::clone(&seen);
    app.hooks_mut()
        .on_mailer_record_otp_send
        .bind(move |event| {
            hooked.lock().unwrap().push((
                event.flow,
                event
                    .meta
                    .get("otpId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                event
                    .meta
                    .get("password")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            ));
            event.message.subject = "hooked otp".to_owned();
            Box::pin(async move { event.next().await })
        });
    let app = Arc::new(app);

    let (status, body) = post(
        &app,
        "/api/collections/mailers/request-otp",
        &json!({ "email": "otp@example.com" }).to_string(),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");
    let otp_id = body["otpId"].as_str().expect("otpId response").to_owned();

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, MailerRecordFlow::Otp);
    assert_eq!(seen[0].1, otp_id, "meta.otpId is the created OTP row id");
    assert!(!seen[0].2.is_empty(), "meta.password is the OTP plaintext");
    assert_eq!(mailer.count(), 1);
    assert_eq!(mailer.last().expect("otp mail").subject, "hooked otp");
}

/// PocketBase stores the final message's first `To` address on the OTP row
/// (`e.Message.To[0].Address`, `mails/record.go:91-113`), so a mailer hook that
/// rewrites `To` moves `sentTo` with it.
#[tokio::test]
async fn otp_hook_redirects_sent_to_to_the_final_message_recipient() {
    let (mut app, mailer, _collection) = test_app("otp-sent-to-redirect", true).await;
    seed_record(&app, "rec_otp_redirect", "otp-redirect@example.com", true).await;

    app.hooks_mut().on_mailer_record_otp_send.bind(|event| {
        event.message.to = vec![MailAddress::new("hooked@example.com")];
        Box::pin(async move { event.next().await })
    });
    let app = Arc::new(app);

    let (status, body) = post(
        &app,
        "/api/collections/mailers/request-otp",
        &json!({ "email": "otp-redirect@example.com" }).to_string(),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");
    let otp_id = body["otpId"].as_str().expect("otpId response").to_owned();

    assert_eq!(
        mailer.last().expect("otp mail").to[0].address,
        "hooked@example.com",
        "the transport receives the rewritten To"
    );
    assert_eq!(
        otp_sent_to(&app, &otp_id).await,
        "hooked@example.com",
        "sentTo follows the final message To[0] (PB mails/record.go:91-113)"
    );
}

/// Without a redirect the rendered message keeps the record email, so that is
/// what `sentTo` records.
#[tokio::test]
async fn otp_hook_without_a_redirect_keeps_the_record_email_as_sent_to() {
    let (mut app, mailer, _collection) = test_app("otp-sent-to-keep", true).await;
    seed_record(&app, "rec_otp_keep", "otp-keep@example.com", true).await;

    let seen_to: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let hooked = Arc::clone(&seen_to);
    app.hooks_mut()
        .on_mailer_record_otp_send
        .bind(move |event| {
            *hooked.lock().unwrap() = event.message.to[0].address.clone();
            Box::pin(async move { event.next().await })
        });
    let app = Arc::new(app);

    let (status, body) = post(
        &app,
        "/api/collections/mailers/request-otp",
        &json!({ "email": "otp-keep@example.com" }).to_string(),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");
    let otp_id = body["otpId"].as_str().expect("otpId response").to_owned();

    assert_eq!(
        *seen_to.lock().unwrap(),
        "otp-keep@example.com",
        "the hook observes the record email as the default recipient"
    );
    assert_eq!(
        mailer.last().expect("otp mail").to[0].address,
        "otp-keep@example.com"
    );
    assert_eq!(otp_sent_to(&app, &otp_id).await, "otp-keep@example.com");
}

/// PocketBase writes `sentTo` only when the delivered message carries a `To[0]`
/// address (`mails/record.go:91-113`). With no delivered message (a handler
/// takes the mail over or skips the transport) the row keeps `''`, and
/// `auth-with-otp` therefore does not auto-verify the record
/// (`apis/record_auth_with_otp.go:69`).
#[tokio::test]
async fn otp_without_a_final_message_leaves_sent_to_empty_and_does_not_verify() {
    let (mut app, mailer, _collection) = test_app("otp-sent-to-empty", true).await;
    seed_record(&app, "rec_otp_takeover", "otp-takeover@example.com", false).await;
    seed_record(&app, "rec_otp_skip", "otp-skip@example.com", false).await;

    // The flow hook sees the plaintext code, so the test can authenticate with
    // it after the mail was suppressed.
    let codes: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
    let captured = Arc::clone(&codes);
    app.hooks_mut()
        .on_mailer_record_otp_send
        .bind(move |event| {
            let email = event
                .record
                .get("email")
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let code = event
                .meta
                .get("password")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            captured.lock().unwrap().insert(email.clone(), code);
            Box::pin(async move {
                if email.starts_with("otp-skip") {
                    // The handler delivers the mail itself: the terminal send is
                    // skipped.
                    event.skip_send = true;
                    event.next().await
                } else {
                    // The handler takes the mail over and never runs the default.
                    Ok(())
                }
            })
        });
    let app = Arc::new(app);

    let mut otp_ids = HashMap::new();
    for email in ["otp-takeover@example.com", "otp-skip@example.com"] {
        let (status, body) = post(
            &app,
            "/api/collections/mailers/request-otp",
            &json!({ "email": email }).to_string(),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{email}: {body}");
        let otp_id = body["otpId"].as_str().expect("otpId response").to_owned();
        assert_eq!(
            otp_sent_to(&app, &otp_id).await,
            "",
            "{email}: no delivered message means PB skips the sentTo write"
        );
        otp_ids.insert(email, otp_id);
    }
    assert_eq!(
        mailer.count(),
        0,
        "neither handler reached the transport (no default send)"
    );

    // An empty `sentTo` is exactly the state that keeps `auth-with-otp` from
    // marking the record verified.
    let otp_id = otp_ids["otp-skip@example.com"].clone();
    let code = codes.lock().unwrap()["otp-skip@example.com"].clone();
    let (status, body) = post(
        &app,
        "/api/collections/mailers/auth-with-otp",
        &json!({ "otpId": otp_id, "password": code }).to_string(),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "auth-with-otp: {body}");
    assert_eq!(
        body["record"]["verified"], false,
        "sentTo = '' must not auto-verify the record"
    );
}

/// A mutation after `next()` is too late: PocketBase reads `To[0]` right after
/// the send, so `sentTo` must follow the delivered message, not the final event.
#[tokio::test]
async fn otp_hook_mutation_after_next_does_not_move_sent_to() {
    let (mut app, mailer, _collection) = test_app("otp-sent-to-late", true).await;
    seed_record(&app, "rec_otp_late", "otp-late@example.com", true).await;

    app.hooks_mut().on_mailer_record_otp_send.bind(|event| {
        Box::pin(async move {
            event.message.to = vec![MailAddress::new("delivered@example.com")];
            event.next().await?;
            event.message.to = vec![MailAddress::new("late@example.com")];
            Ok(())
        })
    });
    let app = Arc::new(app);

    let (status, body) = post(
        &app,
        "/api/collections/mailers/request-otp",
        &json!({ "email": "otp-late@example.com" }).to_string(),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");
    let otp_id = body["otpId"].as_str().expect("otpId response").to_owned();

    assert_eq!(
        mailer.last().expect("otp mail").to[0].address,
        "delivered@example.com"
    );
    assert_eq!(
        otp_sent_to(&app, &otp_id).await,
        "delivered@example.com",
        "sentTo follows the message the terminal sent, not the post-next mutation"
    );
}

/// A **generic** `OnMailerSend` handler is the last writer of `To`, so its
/// rewrite is what the transport receives and what `sentTo` records
/// (`mails/record.go:91-113`). When the final address is the record's own
/// email, `auth-with-otp` still upgrades the record to verified
/// (`apis/record_auth_with_otp.go:75`).
#[tokio::test]
async fn generic_mailer_hook_redirect_moves_otp_sent_to_and_still_auto_verifies() {
    const REDIRECTED: &str = "otp-redirected@example.com";
    let (mut app, mailer, _collection) = test_app("otp-generic-redirect", true).await;
    seed_record(&app, "rec_otp_generic", REDIRECTED, false).await;

    let code: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let captured = Arc::clone(&code);
    app.hooks_mut()
        .on_mailer_record_otp_send
        .bind(move |event| {
            let captured = Arc::clone(&captured);
            *captured.lock().unwrap() = event
                .meta
                .get("password")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            // Move the recipient away first so the generic hook below is the
            // last writer of `To` — the redirect the OTP row must follow.
            event.message.to = vec![MailAddress::new("staging@example.com")];
            Box::pin(async move { event.next().await })
        });
    app.hooks_mut().on_mailer_send.bind(|event| {
        Box::pin(async move {
            event.message.to = vec![MailAddress::new(REDIRECTED)];
            event.next().await
        })
    });
    let app = Arc::new(app);

    let (status, body) = post(
        &app,
        "/api/collections/mailers/request-otp",
        &json!({ "email": REDIRECTED }).to_string(),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");
    let otp_id = body["otpId"].as_str().expect("otpId response").to_owned();

    assert_eq!(
        mailer.last().expect("otp mail").to[0].address,
        REDIRECTED,
        "the generic hook's rewrite is what the transport receives"
    );
    assert_eq!(
        otp_sent_to(&app, &otp_id).await,
        REDIRECTED,
        "sentTo follows the message the generic OnMailerSend chain delivered"
    );

    let code = code.lock().unwrap().clone();
    let (status, body) = post(
        &app,
        "/api/collections/mailers/auth-with-otp",
        &json!({ "otpId": otp_id, "password": code }).to_string(),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "auth-with-otp: {body}");
    assert_eq!(
        body["record"]["verified"], true,
        "sentTo == record.email still auto-verifies the record"
    );
}

/// Without a `To` rewrite the generic hook still sees the record email, which
/// stays the persisted `sentTo`.
#[tokio::test]
async fn generic_mailer_hook_without_a_redirect_keeps_the_record_email_as_sent_to() {
    const EMAIL: &str = "otp-generic-keep@example.com";
    let (mut app, mailer, _collection) = test_app("otp-generic-keep", true).await;
    seed_record(&app, "rec_otp_generic_keep", EMAIL, false).await;

    let code: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let captured = Arc::clone(&code);
    app.hooks_mut()
        .on_mailer_record_otp_send
        .bind(move |event| {
            let captured = Arc::clone(&captured);
            *captured.lock().unwrap() = event
                .meta
                .get("password")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            Box::pin(async move { event.next().await })
        });
    let seen: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let hooked = Arc::clone(&seen);
    app.hooks_mut().on_mailer_send.bind(move |event| {
        let hooked = Arc::clone(&hooked);
        Box::pin(async move {
            *hooked.lock().unwrap() = event.message.to[0].address.clone();
            event.next().await
        })
    });
    let app = Arc::new(app);

    let (status, body) = post(
        &app,
        "/api/collections/mailers/request-otp",
        &json!({ "email": EMAIL }).to_string(),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");
    let otp_id = body["otpId"].as_str().expect("otpId response").to_owned();

    assert_eq!(*seen.lock().unwrap(), EMAIL, "no rewrite, same recipient");
    assert_eq!(mailer.last().expect("otp mail").to[0].address, EMAIL);
    assert_eq!(otp_sent_to(&app, &otp_id).await, EMAIL);

    let code = code.lock().unwrap().clone();
    let (status, body) = post(
        &app,
        "/api/collections/mailers/auth-with-otp",
        &json!({ "otpId": otp_id, "password": code }).to_string(),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "auth-with-otp: {body}");
    assert_eq!(body["record"]["verified"], true);
}

/// A generic `OnMailerSend` handler that stops the default send (no `next()`)
/// or sets `skip_send` suppresses the transport, but `Send` still returns `nil`
/// and the surviving `e.Message` remains: PocketBase therefore **still** writes
/// `e.Message.To[0]` to `sentTo` (`mails/record.go:91-113`). Here the surviving
/// recipient is the record's own email, so `auth-with-otp` upgrades the record
/// to verified even though no mail left the process
/// (`apis/record_auth_with_otp.go:73-76`).
#[tokio::test]
async fn generic_mailer_hook_takeover_or_skip_still_writes_sent_to_and_verifies() {
    const TAKEOVER: &str = "otp-generic-takeover@example.com";
    const SKIP: &str = "otp-generic-skip@example.com";
    let (mut app, mailer, _collection) = test_app("otp-generic-empty", true).await;
    seed_record(&app, "rec_otp_generic_takeover", TAKEOVER, false).await;
    seed_record(&app, "rec_otp_generic_skip", SKIP, false).await;

    let codes: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
    let captured = Arc::clone(&codes);
    app.hooks_mut()
        .on_mailer_record_otp_send
        .bind(move |event| {
            let email = event.message.to[0].address.clone();
            let code = event
                .meta
                .get("password")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            captured.lock().unwrap().insert(email, code);
            Box::pin(async move { event.next().await })
        });
    app.hooks_mut().on_mailer_send.bind(|event| {
        Box::pin(async move {
            if event.message.to[0].address.starts_with("otp-generic-skip") {
                // The handler delivered the mail itself.
                event.skip_send = true;
                event.next().await
            } else {
                // The handler took the mail over and never runs the default.
                Ok(())
            }
        })
    });
    let app = Arc::new(app);

    let mut otp_ids = HashMap::new();
    for email in [TAKEOVER, SKIP] {
        let (status, body) = post(
            &app,
            "/api/collections/mailers/request-otp",
            &json!({ "email": email }).to_string(),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{email}: {body}");
        let otp_id = body["otpId"].as_str().expect("otpId response").to_owned();
        assert_eq!(
            otp_sent_to(&app, &otp_id).await,
            email,
            "{email}: PB still reads To[0] after Send returned nil"
        );
        otp_ids.insert(email, otp_id);
    }
    assert_eq!(mailer.count(), 0, "neither mail reached the transport");

    // The surviving message points at the record's own address, so
    // `sentTo == record.email` still upgrades the record.
    for email in [TAKEOVER, SKIP] {
        let otp_id = otp_ids[email].clone();
        let code = codes.lock().unwrap()[email].clone();
        let (status, body) = post(
            &app,
            "/api/collections/mailers/auth-with-otp",
            &json!({ "otpId": otp_id, "password": code }).to_string(),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "auth-with-otp: {body}");
        assert_eq!(
            body["record"]["verified"], true,
            "{email}: sentTo == record.email auto-verifies even after a take-over/skip"
        );
    }
}

/// A generic `OnMailerSend` redirect to a **foreign** address moves `sentTo`
/// (the chain's final message is what `mails/record.go` reads), but
/// `sentTo != record.email`, so `auth-with-otp` must leave the record
/// unverified (`apis/record_auth_with_otp.go:73-76`).
#[tokio::test]
async fn generic_mailer_hook_redirect_to_a_foreign_address_moves_sent_to_but_does_not_verify() {
    const RECORD_EMAIL: &str = "otp-foreign@example.com";
    const FOREIGN: &str = "foreign-destination@example.com";
    let (mut app, mailer, _collection) = test_app("otp-generic-foreign", true).await;
    seed_record(&app, "rec_otp_generic_foreign", RECORD_EMAIL, false).await;

    let code: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let captured = Arc::clone(&code);
    app.hooks_mut()
        .on_mailer_record_otp_send
        .bind(move |event| {
            *captured.lock().unwrap() = event
                .meta
                .get("password")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            Box::pin(async move { event.next().await })
        });
    app.hooks_mut().on_mailer_send.bind(|event| {
        Box::pin(async move {
            event.message.to = vec![MailAddress::new(FOREIGN)];
            event.next().await
        })
    });
    let app = Arc::new(app);

    let (status, body) = post(
        &app,
        "/api/collections/mailers/request-otp",
        &json!({ "email": RECORD_EMAIL }).to_string(),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "response: {body}");
    let otp_id = body["otpId"].as_str().expect("otpId response").to_owned();

    assert_eq!(
        mailer.last().expect("otp mail").to[0].address,
        FOREIGN,
        "the transport receives the redirected address"
    );
    assert_eq!(
        otp_sent_to(&app, &otp_id).await,
        FOREIGN,
        "sentTo follows the final message To[0]"
    );

    let code = code.lock().unwrap().clone();
    let (status, body) = post(
        &app,
        "/api/collections/mailers/auth-with-otp",
        &json!({ "otpId": otp_id, "password": code }).to_string(),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "auth-with-otp: {body}");
    assert_eq!(
        body["record"]["verified"], false,
        "sentTo != record.email must not auto-verify the record"
    );
}

#[tokio::test]
async fn auth_alert_hook_fires_once_for_a_new_login_origin() {
    let (mut app, mailer, _collection) = test_app("alert", false).await;
    seed_record(&app, "rec_alert", "alert@example.com", true).await;

    let seen: Arc<Mutex<Vec<(MailerRecordFlow, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let hooked = Arc::clone(&seen);
    app.hooks_mut()
        .on_mailer_record_auth_alert_send
        .bind(move |event| {
            hooked.lock().unwrap().push((
                event.flow,
                event
                    .meta
                    .get("info")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            ));
            event.message.subject = "hooked alert".to_owned();
            Box::pin(async move { event.next().await })
        });
    let app = Arc::new(app);

    let body = json!({ "identity": "alert@example.com", "password": "password123" }).to_string();
    // First login from an origin: stored, no alert (PocketBase skips alerts for
    // the very first origin).
    let (status, response) = post(
        &app,
        "/api/collections/mailers/auth-with-password",
        &body,
        None,
        Some("Ferrobase-Test-Agent/1.0"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "first login: {response}");
    assert_eq!(seen.lock().unwrap().len(), 0, "no alert on the first login");
    assert_eq!(mailer.count(), 0, "no mail on the first login");

    // Second login from a different origin (different user agent) triggers the
    // auth-alert mail.
    let (status, response) = post(
        &app,
        "/api/collections/mailers/auth-with-password",
        &body,
        None,
        Some("Ferrobase-Test-Agent/2.0"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "second login: {response}");

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "the auth-alert hook fires once");
    assert_eq!(seen[0].0, MailerRecordFlow::AuthAlert);
    assert!(!seen[0].1.is_empty(), "meta.info describes the new origin");
    assert_eq!(mailer.count(), 1);
    assert_eq!(mailer.last().expect("alert mail").subject, "hooked alert");
    assert_eq!(
        mailer.last().expect("alert mail").to[0].address,
        "alert@example.com"
    );
}

/// The record-mail flow hook is a chain: `next()` runs the default send
/// (`OnMailerSend` + transport), returning without it sends nothing.
#[tokio::test]
async fn record_mail_chain_next_sends_and_no_next_does_not() {
    let (mut app, mailer, collection) = test_app("chain", false).await;
    seed_record(&app, "rec_chain_next", "chain-next@example.com", false).await;
    seed_record(&app, "rec_chain_skip", "chain-skip@example.com", false).await;

    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_hook = Arc::clone(&seen);
    app.hooks_mut()
        .on_mailer_record_verification_send
        .bind(move |event| {
            let seen = Arc::clone(&seen_hook);
            let email = event
                .record
                .get("email")
                .as_str()
                .unwrap_or_default()
                .to_owned();
            seen.lock().unwrap().push(email.clone());
            Box::pin(async move {
                if email.starts_with("chain-next") {
                    // The default send (generic hook + transport) is the
                    // chain's terminal element.
                    event.next().await
                } else {
                    // No `next()`: the handler took over, so nothing is sent.
                    Ok(())
                }
            })
        });

    let app = Arc::new(app);
    let path = "/api/collections/mailers/request-verification";
    let (status, response) = post(
        &app,
        path,
        &json!({"email": "chain-next@example.com"}).to_string(),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{response}");
    assert_eq!(
        mailer.count(),
        1,
        "next() must run the default send for the first record"
    );
    assert_eq!(
        mailer.last().expect("sent mail").to[0].address,
        "chain-next@example.com"
    );

    let (status, response) = post(
        &app,
        path,
        &json!({"email": "chain-skip@example.com"}).to_string(),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{response}");
    assert_eq!(
        mailer.count(),
        1,
        "a handler that never calls next() must not send"
    );
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            "chain-next@example.com".to_owned(),
            "chain-skip@example.com".to_owned()
        ],
        "the flow hook fired once per flow"
    );
    let _ = collection;
}

// ---------------------------------------------------------------------------
// Declarative hooks without a `collection` keep their `priority`
//
// `#[on_record_create]` / `#[on_mailer_send]` with no tag bind an **untagged**
// handler. PocketBase's `Handler.Priority` is a property of the handler
// (`tools/hook/hook.go:13-30`) and `Hook.Bind` sorts every registered handler by
// it (`:92-96`), so the declared priority has to survive the untagged binding:
// dropping it to the default `0` (the pre-fix `AsyncHook::bind`) would silently
// reorder the handler against later/earlier registrations.
// ---------------------------------------------------------------------------

/// `#[on_record_create(priority = -1)]` with no `collection`: untagged, and the
/// `-1` must beat a `0` handler that was registered **before** it (registration
/// order is the tie-breaker, so only a real priority makes it run first).
#[on_record_create(priority = -1)]
async fn declared_untagged_create_runs_first(
    event: &mut RecordEvent,
) -> ferrobase_core::Result<()> {
    let trace = event.record.get_str("trace");
    event.record.set("trace", format!("{trace}declared"));
    Ok(())
}

/// `#[on_mailer_send(priority = -2)]`: the untagged mailer slot keeps the
/// declared priority, so it runs before a `0` handler and the transport.
#[on_mailer_send(priority = -2)]
async fn declared_untagged_mailer_runs_first(
    event: &mut MailerEvent,
) -> ferrobase_core::Result<()> {
    event.message.subject.push_str("declared");
    event.next().await
}

#[tokio::test]
async fn declared_untagged_record_create_keeps_its_priority() {
    let mut app = common::boot_app("decl-untagged-create").await;
    common::base_collection(&app, "decl_untagged", vec![Field::text("trace")]).await;
    // Bound before the declaration: at equal priority the stable sort would
    // keep this one ahead of the later-installed declaration.
    app.hooks_mut()
        .on_record_create
        .bind_tagged("decl_untagged", 0, |event| {
            let trace = event.record.get_str("trace");
            event.record.set("trace", format!("{trace}-default"));
            Box::pin(async { Ok(()) })
        });
    install_all_for(&mut app);
    let app = Arc::new(app);

    let (status, created) = post(
        &app,
        "/api/collections/decl_untagged/records",
        &json!({ "trace": "" }).to_string(),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create: {created}");
    assert_eq!(
        created["trace"],
        json!("declared-default"),
        "the untagged priority -1 declaration must run before the priority 0 handler: {created}"
    );
}

#[tokio::test]
async fn declared_untagged_mailer_send_keeps_its_priority() {
    let mut app = common::boot_app("decl-untagged-mailer").await;
    // Bound before the declaration, for the same tie-breaker reason as above.
    app.hooks_mut().on_mailer_send.bind(|event| {
        event.message.subject.push_str("-default");
        Box::pin(async move { event.next().await })
    });
    install_all_for(&mut app);

    let mailer = Arc::new(MemoryMailer::new());
    app.set_mailer_override(Arc::clone(&mailer) as Arc<dyn Mailer>);

    let message = Message::new()
        .with_from(("Acme", "support@example.com"))
        .with_to("user@example.com")
        .with_html("<p>hi</p>");
    app.send_mail(message).await.expect("send the message");

    let sent = mailer.sent();
    assert_eq!(sent.len(), 1, "the chain still reaches the transport once");
    assert_eq!(
        sent[0].subject, "declared-default",
        "the untagged priority -2 declaration must run before the priority 0 handler"
    );
}
