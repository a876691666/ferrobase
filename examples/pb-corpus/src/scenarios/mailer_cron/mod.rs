//! mailer-cron scenarios: `OnMailerSend`, the record-mail hooks and the cron
//! scheduler.
//!
//! Every scenario boots the real application (`boot`/`boot_with` from the crate
//! root), registers the Rust equivalent of the Go binding and asserts the
//! PocketBase-observable outcome: the message the transport actually receives,
//! the hook order, the skip/take-over decision, or the scheduler registry and a
//! job execution.
//!
//! # Mail transport
//!
//! A scenario that inspects mail installs a real
//! [`ferrobase_jobs::mailer::MemoryMailer`] with [`install_memory_mailer`] and
//! reads the captured messages with
//! [`ferrobase_jobs::mailer::MemoryMailer::sent`]. The memory mailer implements
//! the same [`ferrobase_jobs::mailer::Mailer`] trait as the SMTP and `sendmail`
//! transports, so `OnMailerSend`, the chain order and `skip_send` are exercised
//! exactly as in production — only the final I/O is recorded instead of sent.
//!
//! # Superuser authentication
//!
//! Scenarios that hit `RequireSuperuserAuth` routes seed the corpus superuser
//! (`seed_superuser`), log in through the real
//! `/api/collections/_superusers/auth-with-password` endpoint and send the
//! returned JWT (`auth_headers`), so the global auth middleware and the route
//! auth policy are both under test.

use std::sync::Arc;

use ferrobase_core::App;
use ferrobase_jobs::mailer::{Mailer, MemoryMailer};
use ferrobase_testkit::{Reply, TestApp};
use http::{HeaderMap, HeaderValue, Method, header};
use serde_json::{Value, json};

/// Id of the corpus superuser.
pub(crate) const SUPERUSER_ID: &str = "su_mailer_cron";
/// Login identity of the corpus superuser.
pub(crate) const SUPERUSER_EMAIL: &str = "su-mailer-cron@corpus.local";
/// Plain-text password of the corpus superuser and the bcrypt hash below.
///
/// Every seeded `users` record uses the same secret, so [`seed_user`] can reuse
/// the one bcrypt hash without depending on `ferrobase-auth`.
pub(crate) const CORPUS_PASSWORD: &str = "corpus-password";
/// bcrypt hash of [`CORPUS_PASSWORD`] (cost 10).
const CORPUS_PASSWORD_HASH: &str = "$2a$10$Rmw3dN1.ytoo.Vbf9UrlV.QGHUSRDGUisph9zV.SsytP34nedBJEm";
/// Timestamp every seeded row carries (PocketBase's database layout).
pub(crate) const SEED_TIMESTAMP: &str = "2024-01-01 00:00:00.000Z";

/// Installs a capturing transport and returns it.
pub(crate) fn install_memory_mailer(app: &App) -> Arc<MemoryMailer> {
    let mailer = Arc::new(MemoryMailer::new());
    app.set_mailer_override(Arc::clone(&mailer) as Arc<dyn Mailer>);
    mailer
}

/// Seeds the superuser row every `RequireSuperuserAuth` scenario logs in as.
pub(crate) async fn seed_superuser(app: &TestApp) {
    app.app()
        .db()
        .with_write(|connection| {
            connection.execute(
                "INSERT INTO `_superusers`
                    (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                [
                    SUPERUSER_ID,
                    CORPUS_PASSWORD_HASH,
                    "su_mailer_cron_token_key",
                    SUPERUSER_EMAIL,
                    "0",
                    "1",
                    "2024-01-01 00:00:00.000Z",
                    "2024-01-01 00:00:00.000Z",
                ],
            )?;
            Ok(())
        })
        .await
        .expect("seed the corpus superuser");
}

/// Logs the corpus superuser in over the in-process router and returns the JWT.
pub(crate) async fn superuser_token(app: &TestApp) -> String {
    let reply = crate::post_json(
        app,
        "/api/collections/_superusers/auth-with-password",
        json!({ "identity": SUPERUSER_EMAIL, "password": CORPUS_PASSWORD }),
    )
    .await;
    assert_eq!(
        reply.status,
        200,
        "superuser password auth: {}",
        reply.text()
    );
    reply.json()["token"]
        .as_str()
        .expect("auth response carries a token")
        .to_owned()
}

/// Logs the corpus superuser in over a loopback server and returns the JWT.
pub(crate) async fn login_over_http(base_url: &str) -> String {
    let reply = ferrobase_testkit::request(
        base_url,
        Method::POST,
        "/api/collections/_superusers/auth-with-password",
        Some(json!({ "identity": SUPERUSER_EMAIL, "password": CORPUS_PASSWORD })),
        HeaderMap::new(),
    )
    .await;
    assert_eq!(
        reply.status,
        200,
        "superuser password auth over HTTP: {}",
        reply.text()
    );
    reply.json()["token"]
        .as_str()
        .expect("auth response carries a token")
        .to_owned()
}

/// `Authorization: <token>` headers for an in-process or loopback request.
pub(crate) fn auth_headers(token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(token).expect("valid authorization header value"),
    );
    headers
}

/// Seeds a `users` record whose password the auth endpoints accept.
///
/// The row is inserted through SQL (like the superuser and like PocketBase's
/// own fixtures) because the corpus package has no password-hashing dependency;
/// the shared bcrypt hash of [`CORPUS_PASSWORD`] is what
/// `/auth-with-password` verifies.
pub(crate) async fn seed_user(app: &TestApp, id: &str, email: &str, verified: bool) {
    let sql = "INSERT INTO `users`
            (id, password, tokenKey, email, emailVisibility, verified, created, updated)
         VALUES (?1, ?2, ?3, ?4, '0', ?5, ?6, ?6)";
    let id = id.to_owned();
    let token_key = format!("tokenkey_{id}");
    let email = email.to_owned();
    let verified = if verified { "1" } else { "0" };
    app.app()
        .db()
        .with_write(move |connection| {
            connection.execute(
                sql,
                [
                    id.as_str(),
                    CORPUS_PASSWORD_HASH,
                    token_key.as_str(),
                    email.as_str(),
                    verified,
                    SEED_TIMESTAMP,
                ],
            )?;
            Ok(())
        })
        .await
        .expect("seed the corpus users record");
}

/// Logs a seeded `users` record in over the in-process router.
pub(crate) async fn record_token(app: &TestApp, email: &str) -> String {
    let reply = crate::post_json(
        app,
        "/api/collections/users/auth-with-password",
        json!({ "identity": email, "password": CORPUS_PASSWORD }),
    )
    .await;
    assert_eq!(
        reply.status,
        200,
        "users password auth for {email}: {}",
        reply.text()
    );
    reply.json()["token"]
        .as_str()
        .expect("auth response carries a token")
        .to_owned()
}

/// Sends a JSON `POST` with a raw auth token.
pub(crate) async fn post_authorized(app: &TestApp, path: &str, body: Value, token: &str) -> Reply {
    app.oneshot(Method::POST, path, Some(body), auth_headers(token))
        .await
}

/// Sends a body-less `GET` with a raw auth token.
pub(crate) async fn get_authorized(app: &TestApp, path: &str, token: &str) -> Reply {
    app.oneshot(Method::GET, path, None, auth_headers(token))
        .await
}

/// `User-Agent` headers that shape PocketBase's auth-origin fingerprint.
pub(crate) fn user_agent_headers(user_agent: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::USER_AGENT,
        HeaderValue::from_str(user_agent).expect("valid user agent header value"),
    );
    headers
}

/// Logs a seeded `users` record in with an explicit `User-Agent`.
///
/// The origin fingerprint is `md5(realIP + userAgent)`, so a scenario varies
/// the user agent to emulate a second device without opening two sockets.
pub(crate) async fn login_with_agent(app: &TestApp, email: &str, user_agent: &str) -> Reply {
    app.oneshot(
        Method::POST,
        "/api/collections/users/auth-with-password",
        Some(json!({ "identity": email, "password": CORPUS_PASSWORD })),
        user_agent_headers(user_agent),
    )
    .await
}

/// Enables the OTP flow on the `users` auth collection.
///
/// PocketBase's default `users` collection ships with `otp.enabled = false`, so
/// every OTP scenario has to opt in exactly like the admin UI would.
pub(crate) async fn enable_user_otp(app: &TestApp) {
    let collection = app.app().collection("users").expect("the users collection");
    let original = (*collection).clone();
    let mut updated = original.clone();
    updated
        .options
        .as_auth_mut()
        .expect("users is an auth collection")
        .otp
        .enabled = true;
    app.app()
        .save_collection(&mut updated, Some(&original))
        .await
        .expect("enable the users OTP flow");
}

/// Reads the `sentTo` column of one `_otps` row.
pub(crate) async fn otp_sent_to(app: &TestApp, otp_id: &str) -> String {
    let otp_id = otp_id.to_owned();
    app.app()
        .db()
        .with_conn(move |connection| {
            connection.query_row(
                "SELECT sentTo FROM `_otps` WHERE id = ?1",
                [&otp_id],
                |row| row.get::<_, String>(0),
            )
        })
        .await
        .expect("read the OTP sentTo column")
}

/// Reads the `email` column of one `users` row.
pub(crate) async fn stored_user_email(app: &TestApp, id: &str) -> String {
    let id = id.to_owned();
    app.app()
        .db()
        .with_conn(move |connection| {
            connection.query_row("SELECT email FROM `users` WHERE id = ?1", [&id], |row| {
                row.get::<_, String>(0)
            })
        })
        .await
        .expect("read the users email column")
}

/// Reads the `verified` column of one `users` row.
pub(crate) async fn stored_user_verified(app: &TestApp, id: &str) -> bool {
    let id = id.to_owned();
    app.app()
        .db()
        .with_conn(move |connection| {
            connection.query_row("SELECT verified FROM `users` WHERE id = ?1", [&id], |row| {
                row.get::<_, i64>(0)
            })
        })
        .await
        .expect("read the users verified column")
        != 0
}

#[path = "mail-001.rs"]
pub mod mail_001;
#[path = "mail-002.rs"]
pub mod mail_002;
#[path = "mail-003.rs"]
pub mod mail_003;
#[path = "mail-004.rs"]
pub mod mail_004;
#[path = "mail-005.rs"]
pub mod mail_005;
#[path = "mail-006.rs"]
pub mod mail_006;
#[path = "mail-007.rs"]
pub mod mail_007;
#[path = "mail-008.rs"]
pub mod mail_008;
#[path = "mail-009.rs"]
pub mod mail_009;
#[path = "mail-010.rs"]
pub mod mail_010;
#[path = "mail-011.rs"]
pub mod mail_011;
#[path = "mail-012.rs"]
pub mod mail_012;
#[path = "mail-013.rs"]
pub mod mail_013;
#[path = "mail-014.rs"]
pub mod mail_014;
#[path = "mail-015.rs"]
pub mod mail_015;

// PocketBase-source (`provenance: spec`) scenarios: one per AppHooks mailer
// slot, per record-mail flow, and per platform surface (`/api/crons`, the SMTP
// transport, the message model).
#[path = "spec_mail_001.rs"]
pub mod spec_mail_001;
#[path = "spec_mail_002.rs"]
pub mod spec_mail_002;
#[path = "spec_mail_003.rs"]
pub mod spec_mail_003;
#[path = "spec_mail_004.rs"]
pub mod spec_mail_004;
#[path = "spec_mail_005.rs"]
pub mod spec_mail_005;
#[path = "spec_mail_006.rs"]
pub mod spec_mail_006;
#[path = "spec_mail_007.rs"]
pub mod spec_mail_007;
#[path = "spec_mail_008.rs"]
pub mod spec_mail_008;
#[path = "spec_mail_009.rs"]
pub mod spec_mail_009;
#[path = "spec_mail_010.rs"]
pub mod spec_mail_010;
#[path = "spec_mail_011.rs"]
pub mod spec_mail_011;
#[path = "spec_mail_012.rs"]
pub mod spec_mail_012;
