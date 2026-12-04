//! auth-family scenarios: the record-auth request hooks.
//!
//! PocketBase wires a request hook around every auth endpoint
//! (`OnRecordAuthRequest`, `OnRecordAuthWithPasswordRequest`,
//! `OnRecordAuthWithOTPRequest`, `OnRecordRequestOTPRequest`,
//! `OnRecordAuthWithOAuth2Request`, plus the six verification / password-reset /
//! email-change slots). Ferrobase fires the same hooks from the real HTTP
//! handlers, so every scenario here boots the app through
//! [`ferrobase_testkit`], registers the Rust equivalent of the extension and
//! drives the endpoint through [`crate::post_json`] / [`crate::get`].
//!
//! # Helpers
//!
//! The helpers below are the setup plumbing the scenarios share: register an
//! auth record through the public `POST .../records` endpoint (the package has
//! no password-hashing dependency, so the HTTP pipeline is the only way to seed
//! a login), seed a superuser by copying that pipeline's bcrypt hash into
//! `_superusers`, capture the auth token, and capture-and-suppress outgoing
//! mail (the default `sendmail` transport would fail on a machine without
//! `sendmail`, and the confirmation flows need the rendered mail's token).
//!
//! PocketBase's OAuth2 scenarios cannot use the extension point the Go code
//! uses (a request extension), so [`MockOAuth2Provider`] is a loopback HTTP
//! server that answers the production `ReqwestOAuth2Client`'s two provider
//! calls. That keeps the scenario on the real `/auth-with-oauth2` path; only
//! the provider itself is fake, which is exactly what PocketBase's own tests
//! do with an injected client.

use std::sync::{Arc, Mutex};

use ferrobase_core::{AppHooks, ChainEvent};
use ferrobase_schema::{AuthOptions, Collection, CollectionType, OAuth2ProviderConfig};
use ferrobase_testkit::{Reply, TestApp, TestServer};
use http::{HeaderMap, HeaderValue, Method, header};
use serde_json::{Value, json};

use crate::boot_with_app;
use crate::post_json;

#[path = "auth-001.rs"]
pub mod auth_001;
#[path = "auth-002.rs"]
pub mod auth_002;
#[path = "auth-003.rs"]
pub mod auth_003;
#[path = "auth-004.rs"]
pub mod auth_004;
#[path = "auth-005.rs"]
pub mod auth_005;
#[path = "auth-006.rs"]
pub mod auth_006;
#[path = "auth-007.rs"]
pub mod auth_007;
#[path = "auth-008.rs"]
pub mod auth_008;
#[path = "auth-011.rs"]
pub mod auth_011;

// Implemented-API scenarios (`spec_api_` prefix): rows whose Ferrobase API
// landed after the original corpus pass.
#[path = "spec_api_auth_009.rs"]
pub mod spec_api_auth_009;
#[path = "spec_api_auth_010.rs"]
pub mod spec_api_auth_010;

#[path = "spec_auth_001.rs"]
pub mod spec_auth_001;
#[path = "spec_auth_002.rs"]
pub mod spec_auth_002;
#[path = "spec_auth_003.rs"]
pub mod spec_auth_003;
#[path = "spec_auth_004.rs"]
pub mod spec_auth_004;
#[path = "spec_auth_005.rs"]
pub mod spec_auth_005;
#[path = "spec_auth_006.rs"]
pub mod spec_auth_006;
#[path = "spec_auth_007.rs"]
pub mod spec_auth_007;
#[path = "spec_auth_008.rs"]
pub mod spec_auth_008;
#[path = "spec_auth_009.rs"]
pub mod spec_auth_009;
#[path = "spec_auth_010.rs"]
pub mod spec_auth_010;
#[path = "spec_auth_011.rs"]
pub mod spec_auth_011;
#[path = "spec_auth_012.rs"]
pub mod spec_auth_012;
#[path = "spec_auth_013.rs"]
pub mod spec_auth_013;
#[path = "spec_auth_014.rs"]
pub mod spec_auth_014;
#[path = "spec_auth_015.rs"]
pub mod spec_auth_015;
#[path = "spec_auth_016.rs"]
pub mod spec_auth_016;
#[path = "spec_auth_017.rs"]
pub mod spec_auth_017;
#[path = "spec_auth_018.rs"]
pub mod spec_auth_018;
#[path = "spec_auth_019.rs"]
pub mod spec_auth_019;
#[path = "spec_auth_020.rs"]
pub mod spec_auth_020;
#[path = "spec_auth_021.rs"]
pub mod spec_auth_021;
#[path = "spec_auth_022.rs"]
pub mod spec_auth_022;
#[path = "spec_auth_023.rs"]
pub mod spec_auth_023;
#[path = "spec_auth_024.rs"]
pub mod spec_auth_024;
#[path = "spec_auth_025.rs"]
pub mod spec_auth_025;
#[path = "spec_auth_026.rs"]
pub mod spec_auth_026;
#[path = "spec_auth_027.rs"]
pub mod spec_auth_027;
#[path = "spec_auth_028.rs"]
pub mod spec_auth_028;
#[path = "spec_auth_029.rs"]
pub mod spec_auth_029;
#[path = "spec_auth_030.rs"]
pub mod spec_auth_030;
#[path = "spec_auth_031.rs"]
pub mod spec_auth_031;
#[path = "spec_auth_032.rs"]
pub mod spec_auth_032;
#[path = "spec_auth_033.rs"]
pub mod spec_auth_033;
#[path = "spec_auth_034.rs"]
pub mod spec_auth_034;
#[path = "spec_auth_035.rs"]
pub mod spec_auth_035;
#[path = "spec_auth_036.rs"]
pub mod spec_auth_036;
#[path = "spec_auth_037.rs"]
pub mod spec_auth_037;
#[path = "spec_auth_038.rs"]
pub mod spec_auth_038;
#[path = "spec_auth_039.rs"]
pub mod spec_auth_039;
#[path = "spec_auth_040.rs"]
pub mod spec_auth_040;
#[path = "spec_auth_041.rs"]
pub mod spec_auth_041;
#[path = "spec_auth_042.rs"]
pub mod spec_auth_042;

/// One rendered mail captured before the transport send.
#[derive(Clone, Debug)]
pub(super) struct CapturedMail {
    /// Rendered subject.
    pub subject: String,
    /// Rendered HTML body (contains the confirmation link/token).
    pub html: String,
}

/// Mail captured by [`capture_and_skip_mails`].
pub(super) type MailLog = Arc<Mutex<Vec<CapturedMail>>>;

/// Confirmation tokens captured by [`capture_email_change_tokens`].
pub(super) type TokenLog = Arc<Mutex<Vec<String>>>;

/// Binds `on_mailer_send` to record every rendered mail and skip the transport.
///
/// The hook chain's terminal element is the real `sendmail`/SMTP send; setting
/// [`ferrobase_core::MailerEvent::skip_send`] and then calling `next()` keeps
/// the documented "handled by the handler" success path without touching either
/// transport. Scenarios that need the rendered link/token read it from the
/// returned log.
pub(super) fn capture_and_skip_mails(hooks: &mut AppHooks, log: MailLog) {
    let sink = Arc::clone(&log);
    hooks.on_mailer_send.bind(move |event| {
        let sink = Arc::clone(&sink);
        let subject = event.message.subject.clone();
        let html = event.message.html.clone();
        event.skip_send = true;
        Box::pin(async move {
            sink.lock()
                .expect("mail log")
                .push(CapturedMail { subject, html });
            event.next().await
        })
    });
}

/// Binds `on_mailer_record_email_change_send` to capture the confirmation token
/// and skip the transport.
///
/// PocketBase's `OnMailerRecord*Send` hooks run after the mail was rendered and
/// before the send, and a handler that returns without `e.Next()` suppresses
/// the send; this is the record-mail equivalent of
/// [`capture_and_skip_mails`], except the token comes from the flow `meta`
/// instead of the rendered body.
pub(super) fn capture_email_change_tokens(hooks: &mut AppHooks, log: TokenLog) {
    let sink = Arc::clone(&log);
    hooks
        .on_mailer_record_email_change_send
        .bind_tagged("users", 0, move |event| {
            let sink = Arc::clone(&sink);
            if let Some(token) = event.meta.get("token").and_then(Value::as_str) {
                sink.lock()
                    .expect("email-change token log")
                    .push(token.to_owned());
            }
            event.skip_send = true;
            Box::pin(async move { event.next().await })
        });
}

/// Registers an auth record through the real `POST .../records` endpoint.
///
/// The auth password hashing runs inside the record pipeline, so this is the
/// only way for this package (which has no `ferrobase-auth` dependency) to seed
/// a record whose password the auth endpoints accept. It is PocketBase's public
/// signup request.
pub(super) async fn register_user(
    app: &TestApp,
    collection: &str,
    email: &str,
    password: &str,
) -> Value {
    let reply = post_json(
        app,
        &format!("/api/collections/{collection}/records"),
        json!({
            "email": email,
            "password": password,
            "passwordConfirm": password,
        }),
    )
    .await;
    assert_eq!(reply.status, 200, "signup response: {}", reply.text());
    reply.json()
}

/// `POST /api/collections/{collection}/auth-with-password`.
pub(super) async fn login(
    app: &TestApp,
    collection: &str,
    identity: &str,
    password: &str,
) -> Reply {
    post_json(
        app,
        &format!("/api/collections/{collection}/auth-with-password"),
        json!({ "identity": identity, "password": password }),
    )
    .await
}

/// Logs in and returns the issued auth token, asserting the login succeeded.
pub(super) async fn login_token(
    app: &TestApp,
    collection: &str,
    email: &str,
    password: &str,
) -> String {
    let reply = login(app, collection, email, password).await;
    assert_eq!(reply.status, 200, "login response: {}", reply.text());
    reply.json()["token"]
        .as_str()
        .expect("login response carries a token")
        .to_owned()
}

/// Sends a `POST` with a raw PocketBase auth token (`Authorization: <token>`).
pub(super) async fn post_json_authorized(
    app: &TestApp,
    path: &str,
    body: Value,
    token: &str,
) -> Reply {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(token).expect("auth token is a valid header value"),
    );
    app.oneshot(Method::POST, path, Some(body), headers).await
}

/// Sends a `GET` with a raw PocketBase auth token.
pub(super) async fn get_authorized(app: &TestApp, path: &str, token: &str) -> Reply {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(token).expect("auth token is a valid header value"),
    );
    app.oneshot(Method::GET, path, None, headers).await
}

/// Reads one column with a single bound parameter, rendered as text.
///
/// SQLite is dynamically typed: text columns come back as `String`, while
/// `verified`/boolean and counter columns are integers. The helper accepts both
/// so a scenario can assert either without a per-column reader.
pub(super) async fn db_text(app: &TestApp, sql: &str, value: &str) -> String {
    let sql = sql.to_owned();
    let value = value.to_owned();
    app.app()
        .db()
        .with_conn(move |conn| {
            conn.query_row(&sql, [value], |row| {
                row.get::<_, String>(0)
                    .or_else(|_| row.get::<_, i64>(0).map(|number| number.to_string()))
            })
        })
        .await
        .expect("read one text column")
}

/// Seeds a `_superusers` record whose password the auth endpoint accepts.
///
/// The hash is not computed here: the package has no `ferrobase-auth`
/// dependency, so a throwaway `users` signup through the public pipeline
/// produces a bcrypt hash and that exact hash is copied into the seeded
/// superuser row (both collections store the same column format).
pub(super) async fn seed_superuser(app: &TestApp, email: &str, password: &str) {
    let seed_email = format!("hash-source-{email}");
    register_user(app, "users", &seed_email, password).await;
    let hash = db_text(
        app,
        "SELECT password FROM users WHERE email = ?1",
        &seed_email,
    )
    .await;
    assert!(
        hash.starts_with("$2"),
        "the signup pipeline stored a bcrypt hash, got {hash:?}"
    );

    let email = email.to_owned();
    let token_key = "superuser-token-key-0000000000000000000000000001";
    app.app()
        .db()
        .with_write(move |conn| {
            conn.execute(
                "INSERT INTO `_superusers`
                    (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                 VALUES ('sucorpus0000001', ?1, ?2, ?3, 0, 1,
                         '2026-01-01 00:00:00.000Z', '2026-01-01 00:00:00.000Z')",
                [hash, token_key.to_owned(), email],
            )
        })
        .await
        .expect("seed the superuser row");
}

/// Applies `configure` to the built-in `users` collection's auth options.
///
/// OTP and OAuth2 are disabled on the system collection by default; the
/// scenarios enable exactly the method they exercise. The collection is saved
/// through the real collection pipeline, so the settings are what the auth
/// handlers read at request time.
pub(super) async fn configure_users(app: &TestApp, configure: impl FnOnce(&mut AuthOptions)) {
    let mut collection = (*app.app().collection("users").expect("users collection")).clone();
    let old = collection.clone();
    {
        let options = collection
            .options
            .as_auth_mut()
            .expect("users is an auth collection");
        configure(options);
    }
    app.app()
        .save_collection(&mut collection, Some(&old))
        .await
        .expect("save the users collection");
}

/// Creates a public auth collection for scenarios that need a clean record set.
pub(super) async fn create_auth_collection(app: &TestApp, name: &str) -> Arc<Collection> {
    let mut collection = Collection::new_auth(name);
    assert_eq!(collection.collection_type, CollectionType::Auth);
    collection.create_rule = Some(String::new());
    collection.update_rule = Some(String::new());
    collection.delete_rule = Some(String::new());
    collection.list_rule = Some(String::new());
    collection.view_rule = Some(String::new());
    app.app()
        .save_collection(&mut collection, None)
        .await
        .expect("save the scenario auth collection");
    app.app()
        .collection(name)
        .expect("the saved auth collection is cached")
}

/// One captured `OnRecordRequestOTPRequest` payload.
#[derive(Clone, Debug)]
pub(super) struct OtpRequest {
    /// Submitted identity (the record's email).
    pub identity: String,
    /// The freshly generated plaintext one-time password
    /// (PocketBase's `RecordRequestOTPRequestEvent.Password`).
    pub password: String,
    /// Email of the record the OTP was minted for.
    pub record_email: String,
}

/// OTP requests captured by [`capture_otp_requests`].
pub(super) type OtpRequestLog = Arc<Mutex<Vec<OtpRequest>>>;

/// Binds `on_record_request_otp_request` to record the generated code and then
/// forward to the default chain (which writes `_otps` and mails the code).
pub(super) fn capture_otp_requests(hooks: &mut AppHooks, log: OtpRequestLog) {
    let sink = Arc::clone(&log);
    hooks
        .on_record_request_otp_request
        .bind_tagged("users", 0, move |event| {
            let sink = Arc::clone(&sink);
            let capture = OtpRequest {
                identity: event.identity.clone().unwrap_or_default(),
                password: event.password.clone().unwrap_or_default(),
                record_email: event
                    .record
                    .as_ref()
                    .map(|record| record.get_str("email"))
                    .unwrap_or_default(),
            };
            Box::pin(async move {
                sink.lock().expect("otp request log").push(capture);
                event.next().await
            })
        });
}

/// A loopback OAuth2 provider the production client can actually call.
///
/// PocketBase tests inject `auth.Providers` / a fake client; Ferrobase's
/// equivalent extension point is a request extension this package cannot build
/// (it would need `axum`'s request body type). The honest remaining path is the
/// real `/auth-with-oauth2` endpoint against a provider that lives on
/// `127.0.0.1`, so this serves the two calls the production client makes:
/// `POST /token` and `GET /user`.
pub(super) struct MockOAuth2Provider {
    /// Bound loopback address (`http://127.0.0.1:<port>`).
    pub base_url: String,
    task: tokio::task::JoinHandle<()>,
}

impl MockOAuth2Provider {
    /// Starts the provider; `display_name` is included in the user-info payload
    /// when set (omit it to emulate a provider that returns no name).
    pub(super) async fn start(display_name: Option<&str>) -> Self {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind the mock OAuth2 provider");
        let addr = listener.local_addr().expect("mock provider address");
        let user = match display_name {
            Some(name) => json!({
                "id": "provider-user-1",
                "email": "oauth@corpus.local",
                "name": name,
            }),
            None => json!({
                "id": "provider-user-1",
                "email": "oauth@corpus.local",
            }),
        };
        let user_body = user.to_string();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let user_body = user_body.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut request = Vec::new();
                    let mut chunk = [0_u8; 1024];
                    // Read until the head (and any announced body) is complete.
                    let head_end = loop {
                        let read = match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => read,
                        };
                        request.extend_from_slice(&chunk[..read]);
                        if let Some(index) =
                            request.windows(4).position(|window| window == b"\r\n\r\n")
                        {
                            break index + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&request[..head_end]).to_ascii_lowercase();
                    let content_length = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    while request.len() < head_end + content_length {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(read) => request.extend_from_slice(&chunk[..read]),
                        }
                    }
                    let body = if head.starts_with("post /token") {
                        json!({
                            "access_token": "corpus-access-token",
                            "token_type": "Bearer",
                        })
                        .to_string()
                    } else if head.starts_with("get /user") {
                        user_body
                    } else {
                        String::from("{}")
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\n\
                         Content-Type: application/json\r\n\
                         Content-Length: {}\r\n\
                         Connection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            task,
        }
    }

    /// A `facebook` provider config pointing at this mock.
    ///
    /// `facebook` is used because PocketBase trusts its user-info email
    /// directly (no extra `/emails` round-trip) and it is not an OIDC provider
    /// (no id-token verification).
    pub(super) fn provider_config(&self) -> OAuth2ProviderConfig {
        OAuth2ProviderConfig {
            pkce: None,
            name: "facebook".to_owned(),
            client_id: "corpus-client-id".to_owned(),
            client_secret: "corpus-client-secret".to_owned(),
            auth_url: format!("{}/authorize", self.base_url),
            token_url: format!("{}/token", self.base_url),
            user_info_url: format!("{}/user", self.base_url),
            display_name: String::new(),
            extra: serde_json::Map::new(),
        }
    }
}

impl Drop for MockOAuth2Provider {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Decodes a PocketBase JWT's payload segment into its JSON claims.
///
/// The scenarios only read claims (record id, type, refreshable, collection
/// id); signature verification is the controller's job and is observed through
/// the endpoint's response instead. The package has no JWT dependency, so the
/// base64url segment is decoded by hand.
pub(super) fn jwt_claims(token: &str) -> Value {
    let payload = token
        .split('.')
        .nth(1)
        .unwrap_or_else(|| panic!("auth token has a payload segment: {token:?}"));
    let bytes = base64url_decode(payload);
    serde_json::from_slice(&bytes).unwrap_or_else(|error| panic!("JWT payload is JSON: {error}"))
}

/// Decodes unpadded base64url (the JWT alphabet).
fn base64url_decode(input: &str) -> Vec<u8> {
    fn value(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'-' | b'+' => Some(62),
            b'_' | b'/' => Some(63),
            _ => None,
        }
    }

    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut accumulator: u32 = 0;
    let mut bits = 0;
    for byte in input.bytes() {
        if byte == b'=' {
            break;
        }
        let Some(value) = value(byte) else {
            panic!("invalid base64url byte in JWT payload: {byte}");
        };
        accumulator = (accumulator << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from((accumulator >> bits) & 0xff).expect("a byte"));
        }
    }
    out
}

/// Returns whether a `SELECT COUNT(*) ... WHERE <column> = ?1` probe finds a row.
///
/// Used by the scenarios that must prove a write was **not** applied (an OTP
/// row that was never created, a confirmation write that was skipped). The SQL
/// itself must be a count query so a missing row is a value, not an error.
pub(super) async fn db_row_exists(app: &TestApp, sql: &str, value: &str) -> bool {
    let sql = sql.to_owned();
    let value = value.to_owned();
    app.app()
        .db()
        .with_conn(move |conn| conn.query_row(&sql, [value], |row| row.get::<_, i64>(0)))
        .await
        .expect("read one existence probe")
        > 0
}

/// Runs one `UPDATE` with a single bound string parameter.
///
/// The confirmation/reset flows write through raw SQL, so a scenario that must
/// move a record into a precondition (for example "the email changed after the
/// token was issued") cannot go through the HTTP update pipeline.
pub(super) async fn db_update(app: &TestApp, sql: &str, value: &str) {
    let sql = sql.to_owned();
    let value = value.to_owned();
    app.app()
        .db()
        .with_write(move |conn| conn.execute(&sql, [value]))
        .await
        .expect("run one UPDATE");
}

/// Binds `on_mailer_record_password_reset_send` to capture the reset token and
/// skip the transport.
///
/// The token is the flow `meta` value PocketBase's `MailerRecordEvent` carries;
/// skipping the send keeps the scenario off `sendmail` while preserving every
/// other step of the real reset flow.
pub(super) fn capture_password_reset_tokens(hooks: &mut AppHooks, log: TokenLog) {
    let sink = Arc::clone(&log);
    hooks
        .on_mailer_record_password_reset_send
        .bind_tagged("users", 0, move |event| {
            let sink = Arc::clone(&sink);
            if let Some(token) = event.meta.get("token").and_then(Value::as_str) {
                sink.lock()
                    .expect("password reset token log")
                    .push(token.to_owned());
            }
            event.skip_send = true;
            Box::pin(async move { event.next().await })
        });
}

/// Binds `on_mailer_record_verification_send` to capture the verification token
/// and skip the transport.
pub(super) fn capture_verification_tokens(hooks: &mut AppHooks, log: TokenLog) {
    let sink = Arc::clone(&log);
    hooks
        .on_mailer_record_verification_send
        .bind_tagged("users", 0, move |event| {
            let sink = Arc::clone(&sink);
            if let Some(token) = event.meta.get("token").and_then(Value::as_str) {
                sink.lock()
                    .expect("verification token log")
                    .push(token.to_owned());
            }
            event.skip_send = true;
            Box::pin(async move { event.next().await })
        });
}

/// A loopback realtime client subscribed to PocketBase's `@oauth2` topic.
///
/// The OAuth2 redirect handler only completes when the `state` parameter names
/// a live realtime client subscribed to `@oauth2`; the corpus package cannot
/// name that client type (no `ferrobase-realtime` dependency), so the scenario
/// walks the real wire path instead: `GET /api/realtime` for the SSE connection
/// (which announces the generated client id in `PB_CONNECT`), then
/// `POST /api/realtime` to subscribe the client to `@oauth2`.
pub(super) struct OAuth2Realtime {
    /// The generated client id, i.e. the value the provider echoes as `state`.
    pub client_id: String,
    stream: tokio::net::TcpStream,
    buffer: Vec<u8>,
}

impl OAuth2Realtime {
    /// Opens the SSE connection and subscribes it to `@oauth2`.
    pub(super) async fn subscribe(server: &TestServer) -> Self {
        use tokio::io::AsyncWriteExt;

        let mut stream = tokio::net::TcpStream::connect(server.addr())
            .await
            .expect("connect to the realtime SSE endpoint");
        let request = format!(
            "GET /api/realtime HTTP/1.1\r\n\
             Host: {}\r\n\
             Accept: text/event-stream\r\n\
             Connection: keep-alive\r\n\r\n",
            server.addr()
        );
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write the SSE connect request");

        let mut client = Self {
            client_id: String::new(),
            stream,
            buffer: Vec::new(),
        };
        let connect = client.next_frame().await;
        assert_eq!(
            connect.event, "PB_CONNECT",
            "the SSE stream starts with the connect event"
        );
        client.client_id = connect
            .data
            .get("clientId")
            .and_then(Value::as_str)
            .expect("PB_CONNECT announces the client id")
            .to_owned();

        let reply = server
            .request(
                Method::POST,
                "/api/realtime",
                Some(json!({
                    "clientId": client.client_id,
                    "subscriptions": ["@oauth2"],
                })),
                HeaderMap::new(),
            )
            .await;
        assert_eq!(
            reply.status,
            204,
            "realtime subscribe response: {}",
            reply.text()
        );
        client
    }

    /// Reads the next SSE frame, with a bounded wait for a stalled stream.
    pub(super) async fn next_frame(&mut self) -> SseFrame {
        use tokio::io::AsyncReadExt;

        loop {
            if let Some(end) = find_subslice(&self.buffer, b"\n\n") {
                let raw: Vec<u8> = self.buffer.drain(..end + 2).collect();
                if let Some(frame) = parse_frame(&raw) {
                    return frame;
                }
                continue;
            }
            let mut chunk = [0_u8; 1024];
            let read = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                self.stream.read(&mut chunk),
            )
            .await
            .expect("the SSE stream produces a frame")
            .expect("read the SSE stream");
            assert!(read > 0, "the SSE stream ended before the expected frame");
            self.buffer.extend_from_slice(&chunk[..read]);
        }
    }

    /// Waits briefly for a frame and returns `None` when none arrives.
    ///
    /// The failure redirect deliberately sends nothing to the client, so the
    /// absence of a frame is the assertion.
    pub(super) async fn try_next_frame(&mut self) -> Option<SseFrame> {
        use tokio::io::AsyncReadExt;

        loop {
            if let Some(end) = find_subslice(&self.buffer, b"\n\n") {
                let raw: Vec<u8> = self.buffer.drain(..end + 2).collect();
                if let Some(frame) = parse_frame(&raw) {
                    return Some(frame);
                }
                continue;
            }
            let mut chunk = [0_u8; 1024];
            match tokio::time::timeout(
                std::time::Duration::from_millis(400),
                self.stream.read(&mut chunk),
            )
            .await
            {
                Err(_) => return None,
                Ok(Ok(0)) | Ok(Err(_)) => return None,
                Ok(Ok(read)) => self.buffer.extend_from_slice(&chunk[..read]),
            }
        }
    }
}

/// One parsed SSE frame (`event:` + `data:` lines).
pub(super) struct SseFrame {
    /// `event:` field (event name).
    pub event: String,
    /// Parsed JSON `data:` payload.
    pub data: Value,
}

fn parse_frame(raw: &[u8]) -> Option<SseFrame> {
    let text = String::from_utf8_lossy(raw);
    let mut event = String::new();
    let mut data = String::new();
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("event:") {
            event = value.trim().to_owned();
        } else if let Some(value) = line.strip_prefix("data:") {
            data.push_str(value.trim());
        }
    }
    if event.is_empty() && data.is_empty() {
        return None;
    }
    Some(SseFrame {
        event,
        data: serde_json::from_str(&data).unwrap_or(Value::Null),
    })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
