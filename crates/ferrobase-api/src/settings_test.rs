//! `POST /api/settings/test/email` and `POST /api/settings/test/s3`.
//!
//! Ports `forms/test_email_send.go` and `forms/test_s3_filesystem.go` plus the
//! matching handlers in `apis/settings.go`.
//!
//! The email test builds the same *placeholders* as PocketBase (a synthetic
//! record whose visible fields are `__pb_test_<name>__`), renders the
//! collection's template and sends it through the configured transport
//! (`sendmail` when SMTP is disabled, exactly like `App.NewMailClient`).
//!
//! The S3 test performs PocketBase's real probe: a SigV4-signed `PUT Object`
//! of `test.txt` under a random `pb_settings_test_<5>` prefix, followed by
//! `DeletePrefix` (a signed `ListObjectsV2` + one signed `DELETE` per key).
//! Success is `204 No Content`; failures use Go's raw-error envelope
//! (`"Failed to test the S3 filesystem. Raw error: \n..."`).

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use ferrobase_auth::jwt;
use ferrobase_core::{App, Error as CoreError};
use ferrobase_files::{S3Client, S3Config, S3PutOptions};
use ferrobase_jobs::JobsError;
use ferrobase_jobs::mailer::Message;
use ferrobase_schema::Collection;
use serde_json::{Map, Value, json};

use crate::auth::require_superuser;
use crate::error::ApiError;
use crate::mail_templates;

const LOAD_ERROR: &str = "An error occurred while loading the submitted data.";
const TEST_EMAIL_ERROR: &str = "Failed to send the test email.";
const TEST_S3_ERROR: &str = "Failed to test the S3 filesystem.";
const SUPERUSERS_COLLECTION: &str = "_superusers";
const S3_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const S3_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

const TEMPLATE_VERIFICATION: &str = "verification";
const TEMPLATE_PASSWORD_RESET: &str = "password-reset";
const TEMPLATE_EMAIL_CHANGE: &str = "email-change";
const TEMPLATE_OTP: &str = "otp";
const TEMPLATE_AUTH_ALERT: &str = "login-alert";

const TEST_TEMPLATES: [&str; 5] = [
    TEMPLATE_VERIFICATION,
    TEMPLATE_PASSWORD_RESET,
    TEMPLATE_EMAIL_CHANGE,
    TEMPLATE_OTP,
    TEMPLATE_AUTH_ALERT,
];

const S3_STORAGE: &str = "storage";
const S3_BACKUPS: &str = "backups";

/// `POST /api/settings/test/email`
pub(crate) async fn test_email(State(app): State<Arc<App>>, request: Request) -> Response {
    match *request.method() {
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        Method::POST => {
            if let Err(error) = require_superuser(&request) {
                return error.into_response();
            }
            let Some(object) = crate::request_body::read_object(request).await else {
                return ApiError::bad_request(LOAD_ERROR).into_response();
            };
            send_test_email(&app, object).await
        }
        // Go registers only POST for this path; GET/HEAD reach the static file
        // catch-all (`File not found.`) and other methods get the generic 404.
        _ => ApiError::unsupported_method(request.method()).into_response(),
    }
}

/// `POST /api/settings/test/s3`
pub(crate) async fn test_s3(State(app): State<Arc<App>>, request: Request) -> Response {
    match *request.method() {
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        Method::POST => {
            if let Err(error) = require_superuser(&request) {
                return error.into_response();
            }
            let Some(object) = crate::request_body::read_object(request).await else {
                return ApiError::bad_request(LOAD_ERROR).into_response();
            };
            test_s3_filesystem(&app, object).await
        }
        // Go registers only POST for this path; GET/HEAD reach the static file
        // catch-all (`File not found.`) and other methods get the generic 404.
        _ => ApiError::unsupported_method(request.method()).into_response(),
    }
}

// ---------------------------------------------------------------------------
// Email
// ---------------------------------------------------------------------------

async fn send_test_email(app: &App, object: Map<String, Value>) -> Response {
    let email = match required_string(&object, "email") {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    let template = match required_string(&object, "template") {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    let collection_name = match optional_string(&object, "collection") {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };

    let mut errors = Map::new();

    // Collection: Length(1,255) then checkAuthCollection.
    let collection = if collection_name.is_empty() {
        app.collection(SUPERUSERS_COLLECTION)
    } else if collection_name.chars().count() > 255 {
        errors.insert("collection".to_owned(), length_error(1, 255));
        None
    } else {
        match app.collection(&collection_name) {
            Some(collection) if collection.is_auth() => Some(collection),
            _ => {
                errors.insert(
                    "collection".to_owned(),
                    validation_item(
                        "validation_invalid_auth_collection",
                        "Must be a valid auth collection id or name.",
                    ),
                );
                None
            }
        }
    };

    if email.is_empty() {
        errors.insert("email".to_owned(), required_error());
    } else if email.chars().count() > 255 {
        errors.insert("email".to_owned(), length_error(1, 255));
    } else if !crate::email_api::is_valid_email(&email) {
        errors.insert("email".to_owned(), is_email_error());
    }

    if template.is_empty() {
        errors.insert("template".to_owned(), required_error());
    } else if !TEST_TEMPLATES.contains(&template.as_str()) {
        errors.insert("template".to_owned(), in_error());
    }

    if !errors.is_empty() {
        return ApiError::new(
            StatusCode::BAD_REQUEST,
            TEST_EMAIL_ERROR,
            Value::Object(errors),
        )
        .into_response();
    }

    let Some(collection) = collection else {
        // Defensive: a missing collection can only happen when validation
        // already failed, so the guard above returns first.
        return ApiError::bad_request(TEST_EMAIL_ERROR).into_response();
    };

    match render_test_email(app, &collection, &email, &template) {
        Ok(message) => match app.send_mail(message).await {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(error) => raw_error(TEST_EMAIL_ERROR, mail_error_text(error)),
        },
        Err(error) => raw_error(TEST_EMAIL_ERROR, error),
    }
}

/// Builds the outgoing test message, including the action token the real mail
/// would embed.
fn render_test_email(
    app: &App,
    collection: &Collection,
    email: &str,
    template: &str,
) -> Result<Message, String> {
    let settings = app.settings();
    let mut placeholders =
        mail_templates::system_placeholders(&settings.meta.app_name, &settings.meta.app_url);
    placeholders.extend(mail_templates::record_placeholders(collection, email));

    let email_template = match template {
        TEMPLATE_VERIFICATION => {
            placeholders.insert("{TOKEN}".to_owned(), verification_token(collection, email)?);
            auth_options(collection)?.verification_template.clone()
        }
        TEMPLATE_PASSWORD_RESET => {
            placeholders.insert(
                "{TOKEN}".to_owned(),
                password_reset_token(collection, email)?,
            );
            auth_options(collection)?.reset_password_template.clone()
        }
        TEMPLATE_EMAIL_CHANGE => {
            placeholders.insert("{TOKEN}".to_owned(), email_change_token(collection, email)?);
            auth_options(collection)?
                .confirm_email_change_template
                .clone()
        }
        TEMPLATE_OTP => {
            placeholders.insert("{OTP_ID}".to_owned(), "_PB_TEST_OTP_ID_".to_owned());
            placeholders.insert("{OTP}".to_owned(), "123456".to_owned());
            auth_options(collection)?.otp.email_template.clone()
        }
        TEMPLATE_AUTH_ALERT => {
            placeholders.insert(
                "{ALERT_INFO}".to_owned(),
                format!(
                    "{} - TEST_IP TEST_USER_AGENT",
                    mail_templates::now_datetime()
                ),
            );
            auth_options(collection)?.auth_alert.email_template.clone()
        }
        other => return Err(format!("unknown template {other}")),
    };

    let (subject, body) = mail_templates::render(&email_template, &placeholders);
    Ok(Message::new()
        .with_from((
            settings.meta.sender_name.as_str(),
            settings.meta.sender_address.as_str(),
        ))
        .with_to(email.to_owned())
        .with_subject(subject)
        .with_html(mail_templates::layout(&body)))
}

fn verification_token(collection: &Collection, email: &str) -> Result<String, String> {
    let options = auth_options(collection)?;
    let record_id = ferrobase_auth::random::random_string(15);
    sign_token(
        jwt::verification_claims(record_id, collection.id.clone(), email.to_owned()),
        &options.verification_token.secret,
        options.verification_token.duration,
    )
}

fn password_reset_token(collection: &Collection, email: &str) -> Result<String, String> {
    let options = auth_options(collection)?;
    let record_id = ferrobase_auth::random::random_string(15);
    sign_token(
        jwt::password_reset_claims(record_id, collection.id.clone(), email.to_owned()),
        &options.password_reset_token.secret,
        options.password_reset_token.duration,
    )
}

fn email_change_token(collection: &Collection, email: &str) -> Result<String, String> {
    let options = auth_options(collection)?;
    let record_id = ferrobase_auth::random::random_string(15);
    sign_token(
        jwt::email_change_claims(
            record_id,
            collection.id.clone(),
            email.to_owned(),
            email.to_owned(),
        ),
        &options.email_change_token.secret,
        options.email_change_token.duration,
    )
}

fn sign_token(claims: jwt::Claims, secret: &str, duration: i64) -> Result<String, String> {
    let token_key = ferrobase_auth::random::random_string(50);
    jwt::sign_record_token(
        claims,
        &token_key,
        secret,
        Duration::from_secs(u64::try_from(duration.max(0)).unwrap_or(0)),
        ferrobase_auth::now_unix(),
    )
    .map_err(|error| error.to_string())
}

fn auth_options(collection: &Collection) -> Result<&ferrobase_schema::AuthOptions, String> {
    collection
        .options
        .as_auth()
        .map_err(|error| error.to_string())
}

// ---------------------------------------------------------------------------
// S3
// ---------------------------------------------------------------------------

async fn test_s3_filesystem(app: &App, object: Map<String, Value>) -> Response {
    let filesystem = match required_string(&object, "filesystem") {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };

    let mut errors = Map::new();
    if filesystem.is_empty() {
        errors.insert("filesystem".to_owned(), required_error());
    } else if filesystem != S3_STORAGE && filesystem != S3_BACKUPS {
        errors.insert("filesystem".to_owned(), in_error());
    }
    if !errors.is_empty() {
        return ApiError::new(
            StatusCode::BAD_REQUEST,
            TEST_S3_ERROR,
            Value::Object(errors),
        )
        .into_response();
    }

    let settings = app.settings();
    let config = if filesystem == S3_BACKUPS {
        &settings.backups.s3
    } else {
        &settings.s3
    };

    if !config.enabled {
        return raw_error(
            TEST_S3_ERROR,
            "S3 storage filesystem is not enabled".to_owned(),
        );
    }

    if config.bucket.trim().is_empty() {
        return raw_error(
            TEST_S3_ERROR,
            "failed to initialize the S3 filesystem: bucket is required".to_owned(),
        );
    }
    if config.access_key.trim().is_empty() || config.secret.is_empty() {
        return raw_error(
            TEST_S3_ERROR,
            "failed to initialize the S3 filesystem: access key and secret are required".to_owned(),
        );
    }

    let client = match S3Client::with_timeouts(
        S3Config {
            bucket: config.bucket.trim().to_owned(),
            region: config.region.trim().to_owned(),
            endpoint: config.endpoint.trim().to_owned(),
            access_key: config.access_key.trim().to_owned(),
            secret_key: config.secret.clone(),
            force_path_style: config.force_path_style,
        },
        S3_CONNECT_TIMEOUT,
        S3_REQUEST_TIMEOUT,
    ) {
        Ok(client) => client,
        Err(error) => {
            return raw_error(
                TEST_S3_ERROR,
                format!("failed to initialize the S3 filesystem: {error}"),
            );
        }
    };

    // Go: "pb_settings_test_" + security.PseudorandomString(5), then a
    // "<prefix>/test.txt" key and a "test" body with the detected text mime.
    let test_prefix = format!(
        "pb_settings_test_{}",
        ferrobase_files::name::random_string(5)
    );
    let test_key = format!("{test_prefix}/test.txt");
    let upload_options = S3PutOptions::new("text/plain; charset=utf-8");
    if let Err(error) = client.put_object(&test_key, b"test", &upload_options).await {
        // Go's blob writer wraps upload failures with `[key: <object>]`
        // (`tools/filesystem/blob/writer.go`); the API surfaces that text
        // verbatim after "failed to upload a test file: ".
        return raw_error(
            TEST_S3_ERROR,
            format!("failed to upload a test file: [key: {test_key}] {error}"),
        );
    }

    // Go tests prefix deletion (not only a single DELETE) because it exercises
    // both the bucket list and the delete permissions.
    if let Err(error) = client.delete_prefix(&test_prefix).await {
        return raw_error(
            TEST_S3_ERROR,
            format!("failed to delete a test file: {error}"),
        );
    }

    StatusCode::NO_CONTENT.into_response()
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn required_string(object: &Map<String, Value>, key: &str) -> Result<String, ApiError> {
    match crate::request_body::field(object, key) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(ApiError::bad_request(LOAD_ERROR)),
    }
}

fn optional_string(object: &Map<String, Value>, key: &str) -> Result<String, ApiError> {
    required_string(object, key)
}

/// Extracts the raw transport/hook error text PocketBase appends after "Raw error".
fn mail_error_text(error: CoreError) -> String {
    match error {
        CoreError::Jobs(JobsError::Mail(message)) => message,
        CoreError::Hook(message) => message,
        other => other.to_string(),
    }
}

fn raw_error(message: &str, raw: String) -> Response {
    ApiError::bad_request(format!("{message} Raw error: \n{raw}")).into_response()
}

fn validation_item(code: &str, message: &str) -> Value {
    json!({ "code": code, "message": message })
}

fn required_error() -> Value {
    validation_item("validation_required", "Cannot be blank.")
}

fn in_error() -> Value {
    validation_item("validation_in_invalid", "Must be a valid value.")
}

fn length_error(min: i64, max: i64) -> Value {
    json!({
        "code": "validation_length_out_of_range",
        "message": format!("The length must be between {min} and {max}."),
        "params": { "min": min, "max": max },
    })
}

fn is_email_error() -> Value {
    validation_item("validation_is_email", "Must be a valid email address.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router;
    use axum::body::Body;
    use axum::http::{Request as HttpRequest, header};
    use ferrobase_core::ChainEvent;
    use ferrobase_jobs::mailer::MemoryMailer;
    use http_body_util::BodyExt;
    use std::sync::Mutex;
    use tower::ServiceExt;

    struct TestApp {
        router: axum::Router,
        app: Arc<App>,
        token: String,
    }

    async fn test_app(mailer: Arc<MemoryMailer>) -> TestApp {
        test_app_with(mailer, |_| {}).await
    }

    async fn test_app_with<F>(mailer: Arc<MemoryMailer>, setup: F) -> TestApp
    where
        F: FnOnce(&mut App),
    {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ferrobase-api-settings-test-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            id
        ));
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);
        app.bootstrap().await.unwrap();

        app.db()
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO `_superusers`
                        (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                     VALUES ('su_test', '', 'tokenkey_test', 'su@example.com', 0, 1,
                             '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let collection = app.collection("_superusers").expect("superusers");
        let secret = collection
            .options
            .as_auth()
            .unwrap()
            .auth_token
            .secret
            .clone();
        let claims = jwt::auth_claims("su_test", collection.id.clone());
        let token = jwt::sign_for(
            claims,
            &format!("tokenkey_test{secret}"),
            std::time::Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .unwrap();

        setup(&mut app);
        app.set_mailer_override(mailer);
        let app = Arc::new(app);
        TestApp {
            router: router(Arc::clone(&app)),
            app,
            token,
        }
    }

    fn post(uri: &str, token: &str, body: impl Into<String>) -> HttpRequest<Body> {
        HttpRequest::builder()
            .method("POST")
            .uri(uri)
            .header(header::AUTHORIZATION, token)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.into()))
            .unwrap()
    }

    async fn body_json(response: Response) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    }

    #[tokio::test]
    async fn guest_cannot_use_test_endpoints() {
        let test = test_app(Arc::new(MemoryMailer::new())).await;
        for uri in [
            "/api/settings/test/email",
            "/api/settings/test/s3",
            "/api/settings/apple/generate-client-secret",
        ] {
            let response = test
                .router
                .clone()
                .oneshot(
                    HttpRequest::builder()
                        .method("POST")
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{uri}");
        }
    }

    #[tokio::test]
    async fn missing_fields_return_go_validation_envelopes() {
        let test = test_app(Arc::new(MemoryMailer::new())).await;
        let response = test
            .router
            .clone()
            .oneshot(post(
                "/api/settings/test/email",
                &test.token,
                r#"{}"#.to_owned(),
            ))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let value = body_json(response).await;
        assert_eq!(value["message"], "Failed to send the test email.");
        assert_eq!(value["data"]["email"]["code"], "validation_required");
        assert_eq!(value["data"]["template"]["code"], "validation_required");
    }

    #[tokio::test]
    async fn invalid_template_and_email_are_rejected() {
        let test = test_app(Arc::new(MemoryMailer::new())).await;
        let response = test
            .router
            .clone()
            .oneshot(post(
                "/api/settings/test/email",
                &test.token,
                r#"{"email":"not-an-email","template":"nope"}"#.to_owned(),
            ))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let value = body_json(response).await;
        assert_eq!(value["data"]["email"]["code"], "validation_is_email");
        assert_eq!(value["data"]["template"]["code"], "validation_in_invalid");
    }

    #[tokio::test]
    async fn invalid_collection_is_rejected() {
        let test = test_app(Arc::new(MemoryMailer::new())).await;
        let response = test
            .router
            .clone()
            .oneshot(post(
                "/api/settings/test/email",
                &test.token,
                r#"{"email":"test@example.com","template":"verification","collection":"missing"}"#
                    .to_owned(),
            ))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let value = body_json(response).await;
        assert_eq!(
            value["data"]["collection"]["code"],
            "validation_invalid_auth_collection"
        );
    }

    #[tokio::test]
    async fn verification_email_is_sent_and_contains_template_text() {
        let mailer = Arc::new(MemoryMailer::new());
        let test = test_app(Arc::clone(&mailer)).await;
        let response = test
            .router
            .clone()
            .oneshot(post(
                "/api/settings/test/email",
                &test.token,
                r#"{"email":"test@example.com","template":"verification"}"#.to_owned(),
            ))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(mailer.count(), 1);
        let message = mailer.last().unwrap();
        assert_eq!(message.to[0].address, "test@example.com");
        assert!(message.html.contains("Verify"), "{}", message.html);
        assert!(message.html.contains("Acme"), "{}", message.html);
        assert!(!message.subject.is_empty());
    }

    #[tokio::test]
    async fn explicit_auth_collection_is_supported() {
        let mailer = Arc::new(MemoryMailer::new());
        let test = test_app(Arc::clone(&mailer)).await;
        let response = test
            .router
            .clone()
            .oneshot(post(
                "/api/settings/test/email",
                &test.token,
                r#"{"email":"test@example.com","template":"verification","collection":"users"}"#
                    .to_owned(),
            ))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(mailer.count(), 1);
        assert_eq!(mailer.last().unwrap().to[0].address, "test@example.com");
    }

    #[tokio::test]
    async fn every_template_sends_with_expected_content() {
        let cases = [
            ("verification", "Verify"),
            ("password-reset", "Reset password"),
            ("email-change", "Confirm new email"),
            ("otp", "one-time password"),
            ("login-alert", "from a new location"),
        ];
        for (template, needle) in cases {
            let mailer = Arc::new(MemoryMailer::new());
            let test = test_app(Arc::clone(&mailer)).await;
            let response = test
                .router
                .clone()
                .oneshot(post(
                    "/api/settings/test/email",
                    &test.token,
                    format!(r#"{{"email":"test@example.com","template":"{template}"}}"#),
                ))
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::NO_CONTENT, "{template}");
            let message = mailer.last().expect(template);
            assert!(
                message.html.contains(needle),
                "{template}: {}",
                message.html
            );
        }
    }

    /// Minimal plaintext ESMTP peer: greets, accepts one message and records
    /// the DATA payload. Used to exercise the real `lettre` SMTP transport
    /// over loopback (no external network).
    async fn mock_smtp(listener: tokio::net::TcpListener) -> String {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (stream, _) = listener.accept().await.unwrap();
        let (reader, mut writer) = stream.into_split();
        writer.write_all(b"220 localhost ESMTP\r\n").await.unwrap();
        let mut reader = BufReader::new(reader);
        let mut message = String::new();

        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap() == 0 {
                return message;
            }
            let command = line.trim_end().to_ascii_uppercase();
            if command.starts_with("EHLO") || command.starts_with("HELO") {
                writer
                    .write_all(b"250-localhost\r\n250 HELP\r\n")
                    .await
                    .unwrap();
            } else if command.starts_with("MAIL FROM") || command.starts_with("RCPT TO") {
                writer.write_all(b"250 OK\r\n").await.unwrap();
            } else if command == "DATA" {
                writer
                    .write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                    .await
                    .unwrap();
                loop {
                    let mut data_line = String::new();
                    if reader.read_line(&mut data_line).await.unwrap() == 0 {
                        return message;
                    }
                    if data_line.trim_end() == "." {
                        break;
                    }
                    message.push_str(&data_line);
                }
                writer.write_all(b"250 OK\r\n").await.unwrap();
            } else if command == "QUIT" {
                writer.write_all(b"221 Bye\r\n").await.unwrap();
                return message;
            } else {
                writer.write_all(b"250 OK\r\n").await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn email_is_delivered_through_the_real_smtp_transport() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(mock_smtp(listener));

        let test = test_app(Arc::new(MemoryMailer::new())).await;
        test.app.clear_mailer_override();

        let mut settings = test.app.settings().as_ref().clone();
        settings.smtp.enabled = true;
        settings.smtp.host = "127.0.0.1".to_owned();
        settings.smtp.port = i64::from(port);
        settings.smtp.tls = false;
        settings.smtp.username.clear();
        settings.smtp.password.clear();
        settings.smtp.local_name = "localhost".to_owned();
        test.app.save_settings(settings).await.unwrap();

        let response = test
            .router
            .clone()
            .oneshot(post(
                "/api/settings/test/email",
                &test.token,
                r#"{"email":"test@example.com","template":"verification"}"#.to_owned(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let message = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("SMTP mock timed out")
            .unwrap();
        assert!(message.contains("Subject:"), "{message}");
        assert!(message.contains("test@example.com"), "{message}");
        assert!(message.contains("Verify"), "{message}");
    }

    /// Scriptable ESMTP peer that records the command conversation.
    async fn spawn_recording_smtp(
        listener: tokio::net::TcpListener,
        advertise_auth: bool,
    ) -> (
        Arc<std::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<String>,
    ) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&events);
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            writer.write_all(b"220 mock ESMTP\r\n").await.unwrap();
            let mut reader = BufReader::new(reader);
            let mut data = String::new();

            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap() == 0 {
                    return data;
                }
                let command = line.trim_end().to_string();
                recorded.lock().unwrap().push(command.clone());
                let upper = command.to_ascii_uppercase();

                if upper.starts_with("EHLO") || upper.starts_with("HELO") {
                    if advertise_auth {
                        writer
                            .write_all(b"250-mock\r\n250-8BITMIME\r\n250 AUTH PLAIN LOGIN\r\n")
                            .await
                            .unwrap();
                    } else {
                        writer
                            .write_all(b"250-mock\r\n250-8BITMIME\r\n250 OK\r\n")
                            .await
                            .unwrap();
                    }
                } else if upper.starts_with("AUTH") {
                    // Accepts AUTH even when it did not advertise it, like the
                    // permissive relays Go happily talks to.
                    writer
                        .write_all(b"235 2.7.0 Authentication successful\r\n")
                        .await
                        .unwrap();
                } else if upper.starts_with("MAIL") || upper.starts_with("RCPT") {
                    writer.write_all(b"250 OK\r\n").await.unwrap();
                } else if upper == "DATA" {
                    writer
                        .write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                        .await
                        .unwrap();
                    loop {
                        let mut data_line = String::new();
                        if reader.read_line(&mut data_line).await.unwrap() == 0 {
                            return data;
                        }
                        if data_line.trim_end() == "." {
                            break;
                        }
                        data.push_str(&data_line);
                    }
                    writer.write_all(b"250 OK\r\n").await.unwrap();
                } else if upper == "QUIT" {
                    writer.write_all(b"221 Bye\r\n").await.unwrap();
                    return data;
                } else if command == "*" {
                    writer
                        .write_all(b"501 5.7.0 Authentication aborted\r\n")
                        .await
                        .unwrap();
                } else {
                    writer.write_all(b"250 OK\r\n").await.unwrap();
                }
            }
        });
        (events, handle)
    }

    async fn configure_smtp(
        test: &TestApp,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        auth_method: &str,
    ) {
        test.app.clear_mailer_override();
        let mut settings = test.app.settings().as_ref().clone();
        settings.smtp.enabled = true;
        settings.smtp.host = host.to_owned();
        settings.smtp.port = i64::from(port);
        settings.smtp.username = username.to_owned();
        settings.smtp.password = password.to_owned();
        settings.smtp.tls = false;
        settings.smtp.auth_method = auth_method.to_owned();
        settings.smtp.local_name = String::new();
        test.app.save_settings(settings).await.unwrap();
    }

    /// A local, non-loopback IPv4 address (no traffic is sent).
    fn non_loopback_ipv4() -> Option<String> {
        let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
        socket.connect("192.0.2.1:80").ok()?;
        let address = socket.local_addr().ok()?.ip();
        (!address.is_loopback()).then(|| address.to_string())
    }

    async fn post_test_email(test: &TestApp) -> (StatusCode, serde_json::Value) {
        let response = test
            .router
            .clone()
            .oneshot(post(
                "/api/settings/test/email",
                &test.token,
                r#"{"email":"user@example.com","template":"otp"}"#.to_owned(),
            ))
            .await
            .unwrap();
        let status = response.status();
        (status, body_json(response).await)
    }

    /// A1: credentials to a non-localhost server without TLS must be refused
    /// before AUTH, with Go's exact raw error.
    #[tokio::test]
    async fn smtp_refuses_cleartext_credentials_to_a_remote_host() {
        let Some(remote_host) = non_loopback_ipv4() else {
            eprintln!("skipping: no non-loopback IPv4 interface available");
            return;
        };
        let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (events, server) = spawn_recording_smtp(listener, false).await;

        let test = test_app(Arc::new(MemoryMailer::new())).await;
        configure_smtp(
            &test,
            &remote_host,
            port,
            "user@test.local",
            "secret",
            "PLAIN",
        )
        .await;

        let (status, body) = post_test_email(&test).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["message"],
            "Failed to send the test email. Raw error: \nunencrypted connection."
        );
        assert_eq!(body["data"], json!({}));

        let server = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("SMTP mock timed out")
            .unwrap();
        let events = events.lock().unwrap().clone();
        assert_eq!(events.first().map(String::as_str), Some("EHLO localhost"));
        assert_eq!(events.last().map(String::as_str), Some("QUIT"));
        assert!(
            !events
                .iter()
                .any(|event| event.to_ascii_uppercase().starts_with("AUTH")),
            "no AUTH bytes may be sent: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| event.to_ascii_uppercase().starts_with("MAIL")),
            "no envelope may be sent: {events:?}"
        );
        assert!(server.is_empty());
    }

    /// A1b: a reset connection keeps Go's stable `read: connection reset by
    /// peer` suffix. Go's actual message prefixes the live socket pair
    /// (`read tcp <local>-><remote>: ...`); those addresses differ on every
    /// connection, so the port cannot reproduce them from lettre's error and
    /// only the stable part is contract. Status/envelope match Go's 400.
    #[tokio::test]
    async fn smtp_connection_reset_keeps_go_stable_suffix() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(b"220 mock ESMTP\r\n").await.unwrap();
            // Read one byte of EHLO, then close with the rest unread so the
            // kernel answers with RST.
            let mut first = [0u8; 1];
            let _ = stream.read(&mut first).await;
            drop(stream);
        });

        let test = test_app(Arc::new(MemoryMailer::new())).await;
        configure_smtp(&test, "127.0.0.1", port, "", "", "PLAIN").await;

        let (status, body) = post_test_email(&test).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["message"],
            "Failed to send the test email. Raw error: \nread: connection reset by peer."
        );
        assert_eq!(body["data"], json!({}));

        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("SMTP mock timed out")
            .unwrap();
    }

    /// A2: the configured mechanism is attempted even when the server hides it.
    #[tokio::test]
    async fn smtp_attempts_configured_auth_without_advertisement() {
        for method in ["PLAIN", "LOGIN"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (events, server) = spawn_recording_smtp(listener, false).await;

            let test = test_app(Arc::new(MemoryMailer::new())).await;
            configure_smtp(
                &test,
                "127.0.0.1",
                port,
                "user@test.local",
                "secret",
                method,
            )
            .await;

            let (status, body) = post_test_email(&test).await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{method}: {body}");

            let _ = tokio::time::timeout(Duration::from_secs(5), server)
                .await
                .expect("SMTP mock timed out")
                .unwrap();
            let events = events.lock().unwrap().clone();
            assert!(
                events.iter().any(|event| event == &format!("AUTH {method}")
                    || event.starts_with(&format!("AUTH {method} "))),
                "{method} must be attempted: {events:?}"
            );
            assert!(
                events
                    .iter()
                    .any(|event| event.starts_with("MAIL FROM:<support@example.com>")),
                "{method}: envelope missing: {events:?}"
            );
            assert!(
                events.iter().any(|event| event.contains("BODY=8BITMIME")),
                "{method}: 8BITMIME parameter missing: {events:?}"
            );
        }
    }

    /// A3: `localName` selects EHLO; empty means Go's `localhost`.
    #[tokio::test]
    async fn smtp_ehlo_uses_local_name_or_localhost() {
        for (local_name, expected) in [
            ("", "EHLO localhost"),
            ("relay.example.com", "EHLO relay.example.com"),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (events, server) = spawn_recording_smtp(listener, true).await;

            let test = test_app(Arc::new(MemoryMailer::new())).await;
            test.app.clear_mailer_override();
            let mut settings = test.app.settings().as_ref().clone();
            settings.smtp.enabled = true;
            settings.smtp.host = "127.0.0.1".to_owned();
            settings.smtp.port = i64::from(port);
            settings.smtp.username.clear();
            settings.smtp.password.clear();
            settings.smtp.tls = false;
            settings.smtp.local_name = local_name.to_owned();
            test.app.save_settings(settings).await.unwrap();

            let (status, _) = post_test_email(&test).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            let _ = tokio::time::timeout(Duration::from_secs(5), server)
                .await
                .expect("SMTP mock timed out")
                .unwrap();
            let events = events.lock().unwrap().clone();
            assert_eq!(
                events.first().map(String::as_str),
                Some(expected),
                "{events:?}"
            );
        }
    }

    #[tokio::test]
    async fn smtp_failure_returns_raw_error_envelope() {
        let mailer = Arc::new(MemoryMailer::new());
        mailer.fail_with("smtp down");
        let test = test_app(mailer).await;
        let response = test
            .router
            .clone()
            .oneshot(post(
                "/api/settings/test/email",
                &test.token,
                r#"{"email":"test@example.com","template":"verification"}"#.to_owned(),
            ))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let value = body_json(response).await;
        assert_eq!(
            value["message"],
            "Failed to send the test email. Raw error: \nsmtp down."
        );
        assert_eq!(value["data"], json!({}));
    }

    #[tokio::test]
    async fn s3_validation_and_disabled_paths_match_go() {
        let test = test_app(Arc::new(MemoryMailer::new())).await;

        let response = test
            .router
            .clone()
            .oneshot(post(
                "/api/settings/test/s3",
                &test.token,
                r#"{}"#.to_owned(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let value = body_json(response).await;
        assert_eq!(value["message"], "Failed to test the S3 filesystem.");
        assert_eq!(value["data"]["filesystem"]["code"], "validation_required");

        let response = test
            .router
            .clone()
            .oneshot(post(
                "/api/settings/test/s3",
                &test.token,
                r#"{"filesystem":"storage"}"#.to_owned(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let value = body_json(response).await;
        assert_eq!(
            value["message"],
            "Failed to test the S3 filesystem. Raw error: \nS3 storage filesystem is not enabled."
        );
        assert_eq!(value["data"], json!({}));
    }

    // -----------------------------------------------------------------
    // Mock S3 server (shared with the S3 record-file tests)
    // -----------------------------------------------------------------

    use crate::s3_mock::spawn_s3_mock;

    async fn enable_s3(test: &TestApp, endpoint: String) {
        let mut settings = test.app.settings().as_ref().clone();
        settings.s3 = ferrobase_core::S3Config {
            enabled: true,
            bucket: "test-bucket".to_owned(),
            region: "us-east-1".to_owned(),
            endpoint,
            access_key: "key".to_owned(),
            secret: "secret".to_owned(),
            force_path_style: true,
        };
        test.app.save_settings(settings).await.unwrap();
    }

    fn list_response(prefix: &str) -> String {
        format!(
            "<ListBucketResult><IsTruncated>false</IsTruncated>\
             <Contents><Key>{prefix}/test.txt</Key><Size>4</Size></Contents>\
             </ListBucketResult>"
        )
    }

    #[tokio::test]
    async fn s3_probe_does_signed_put_list_and_delete() {
        let server = spawn_s3_mock(Arc::new(|request| {
            match request.method.as_str() {
                "PUT" => (200, String::new()),
                "GET" => {
                    let prefix = request
                        .query()
                        .split('&')
                        .find_map(|pair| pair.strip_prefix("prefix="))
                        .unwrap_or_default()
                        .to_owned();
                    (200, list_response(&prefix))
                }
                "DELETE" => (204, String::new()),
                other => panic!("unexpected method {other}"),
            }
            .into()
        }))
        .await;

        let test = test_app(Arc::new(MemoryMailer::new())).await;
        enable_s3(&test, server.endpoint.clone()).await;

        let response = test
            .router
            .clone()
            .oneshot(post(
                "/api/settings/test/s3",
                &test.token,
                r#"{"filesystem":"storage"}"#.to_owned(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 3, "{requests:?}");

        let put = &requests[0];
        assert_eq!(put.method, "PUT");
        assert_eq!(put.body, b"test");
        assert_eq!(
            put.header("content-type"),
            Some("text/plain; charset=utf-8")
        );
        assert_eq!(put.header("x-amz-content-sha256"), Some("UNSIGNED-PAYLOAD"));
        assert!(
            put.header("authorization")
                .unwrap()
                .starts_with("AWS4-HMAC-SHA256 Credential=key/")
        );
        let prefix = put
            .path()
            .strip_prefix("/test-bucket/pb_settings_test_")
            .and_then(|rest| rest.strip_suffix("/test.txt"))
            .expect("test key path");
        assert_eq!(prefix.len(), 5, "Go uses 5 random characters");
        assert!(put.path().contains("/test.txt"));

        let list = &requests[1];
        assert_eq!(list.method, "GET");
        assert_eq!(list.path(), "/test-bucket/");
        assert!(list.query().contains("list-type=2"), "{}", list.query());
        assert!(list.query().contains("max-keys=1000"), "{}", list.query());
        assert!(
            list.query()
                .contains(&format!("prefix=pb_settings_test_{prefix}")),
            "{}",
            list.query()
        );
        assert!(
            list.header("authorization")
                .unwrap()
                .starts_with("AWS4-HMAC-SHA256 Credential=key/")
        );

        let delete = &requests[2];
        assert_eq!(delete.method, "DELETE");
        assert_eq!(
            delete.path(),
            format!("/test-bucket/pb_settings_test_{prefix}/test.txt")
        );
        assert!(
            delete
                .header("authorization")
                .unwrap()
                .starts_with("AWS4-HMAC-SHA256 Credential=key/")
        );
    }

    #[tokio::test]
    async fn s3_backups_filesystem_uses_the_backups_config() {
        let test = test_app(Arc::new(MemoryMailer::new())).await;

        // Disabled backups S3 uses the same Go error as storage.
        let mut settings = test.app.settings().as_ref().clone();
        settings.backups.s3.enabled = false;
        test.app.save_settings(settings).await.unwrap();
        let response = test
            .router
            .clone()
            .oneshot(post(
                "/api/settings/test/s3",
                &test.token,
                r#"{"filesystem":"backups"}"#.to_owned(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let value = body_json(response).await;
        assert_eq!(
            value["message"],
            "Failed to test the S3 filesystem. Raw error: \nS3 storage filesystem is not enabled."
        );

        let server = spawn_s3_mock(Arc::new(|request| {
            match request.method.as_str() {
                "PUT" => (200, String::new()),
                "GET" => (200, list_response("")),
                _ => (204, String::new()),
            }
            .into()
        }))
        .await;
        let mut settings = test.app.settings().as_ref().clone();
        settings.backups.s3 = ferrobase_core::S3Config {
            enabled: true,
            bucket: "backups-bucket".to_owned(),
            region: "eu-central-1".to_owned(),
            endpoint: server.endpoint.clone(),
            access_key: "backup-key".to_owned(),
            secret: "backup-secret".to_owned(),
            force_path_style: true,
        };
        test.app.save_settings(settings).await.unwrap();

        let response = test
            .router
            .clone()
            .oneshot(post(
                "/api/settings/test/s3",
                &test.token,
                r#"{"filesystem":"backups"}"#.to_owned(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let requests = server.requests.lock().unwrap();
        let put = &requests[0];
        assert_eq!(put.method, "PUT");
        assert!(
            put.path().starts_with("/backups-bucket/pb_settings_test_"),
            "{}",
            put.path()
        );
        assert!(
            put.header("authorization")
                .unwrap()
                .contains("/eu-central-1/s3/aws4_request")
        );
    }

    #[tokio::test]
    async fn s3_upload_failure_returns_go_raw_error_envelope() {
        let server = spawn_s3_mock(Arc::new(|_request| {
            (
                500,
                "<Error><Code>InternalError</Code><Message>boom</Message></Error>".to_owned(),
            )
                .into()
        }))
        .await;

        let test = test_app(Arc::new(MemoryMailer::new())).await;
        enable_s3(&test, server.endpoint.clone()).await;

        let response = test
            .router
            .clone()
            .oneshot(post(
                "/api/settings/test/s3",
                &test.token,
                r#"{"filesystem":"storage"}"#.to_owned(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let value = body_json(response).await;
        let message = value["message"].as_str().unwrap();
        // The random test prefix is generated per request; Go's key-wrapped
        // error text is `[key: pb_settings_test_XXXXX/test.txt]`.
        assert!(
            message.starts_with(
                "Failed to test the S3 filesystem. Raw error: \nfailed to upload a test file: [key: pb_settings_test_"
            ),
            "{message}"
        );
        assert!(
            message.contains("/test.txt] 500 InternalError: boom\n(RAW: <Error><Code>InternalError</Code><Message>boom</Message></Error>)."),
            "{message}"
        );
        assert_eq!(value["data"], json!({}));
        // PocketBase's S3 client has no retry loop: the default policy is a
        // single attempt, so the transient 500 reaches the upload exactly once.
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn s3_delete_failure_returns_go_raw_error_envelope() {
        let server = spawn_s3_mock(Arc::new(|request| {
            match request.method.as_str() {
                "PUT" => (200, String::new()),
                "GET" => {
                    let prefix = request
                        .query()
                        .split('&')
                        .find_map(|pair| pair.strip_prefix("prefix="))
                        .unwrap_or_default()
                        .to_owned();
                    (200, list_response(&prefix))
                }
                _ => (
                    403,
                    "<Error><Code>AccessDenied</Code><Message>Access Denied</Message></Error>"
                        .to_owned(),
                ),
            }
            .into()
        }))
        .await;

        let test = test_app(Arc::new(MemoryMailer::new())).await;
        enable_s3(&test, server.endpoint.clone()).await;

        let response = test
            .router
            .clone()
            .oneshot(post(
                "/api/settings/test/s3",
                &test.token,
                r#"{"filesystem":"storage"}"#.to_owned(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let value = body_json(response).await;
        let message = value["message"].as_str().unwrap();
        // Go's `DeletePrefix` deletes each object through `blob.Bucket.Delete`,
        // which wraps failures with `[key: <object>]`.
        let key_start = message.find("[key: ").expect("Go key prefix") + "[key: ".len();
        let key_end = key_start + message[key_start..].find(']').expect("Go key suffix");
        let key = &message[key_start..key_end];
        assert!(key.ends_with("/test.txt"), "{key}");
        assert!(
            message.starts_with(&format!(
                "Failed to test the S3 filesystem. Raw error: \n\
                 failed to delete a test file: [key: {key}] 403 AccessDenied: Access Denied"
            )),
            "{message}"
        );
        assert_eq!(value["data"], json!({}));
    }

    #[tokio::test]
    async fn s3_unreachable_endpoint_fails_without_hanging() {
        let test = test_app(Arc::new(MemoryMailer::new())).await;
        enable_s3(&test, "http://127.0.0.1:1".to_owned()).await;

        let response = tokio::time::timeout(
            Duration::from_secs(10),
            test.router.clone().oneshot(post(
                "/api/settings/test/s3",
                &test.token,
                r#"{"filesystem":"storage"}"#.to_owned(),
            )),
        )
        .await
        .expect("the S3 probe must respect its timeout")
        .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let value = body_json(response).await;
        let message = value["message"].as_str().unwrap();
        let key_start = message.find("[key: ").expect("Go key prefix") + "[key: ".len();
        let key_end = key_start + message[key_start..].find(']').expect("Go key suffix");
        let key = &message[key_start..key_end];
        assert_eq!(
            message,
            format!(
                "Failed to test the S3 filesystem. Raw error: \n\
                 failed to upload a test file: [key: {key}] \
                 Put \"http://127.0.0.1:1/test-bucket/{key}\": \
                 dial tcp 127.0.0.1:1: connect: connection refused."
            )
        );
        assert_eq!(value["status"], 400);
        assert_eq!(value["data"], json!({}));
    }

    /// D: Go registers only POST for these paths, so GET/HEAD reach the static
    /// file handler (`File not found.`) and other methods the generic 404 —
    /// both before the superuser check.
    #[tokio::test]
    async fn unsupported_methods_use_the_router_fallbacks_before_auth() {
        let test = test_app(Arc::new(MemoryMailer::new())).await;

        for uri in [
            "/api/settings/test/email",
            "/api/settings/test/s3",
            "/api/settings/apple/generate-client-secret",
        ] {
            for (method, expected) in [
                ("GET", Some("File not found.")),
                // Axum strips a HEAD response body; only the status is observable.
                ("HEAD", None),
                ("PUT", Some("The requested resource wasn't found.")),
                ("PATCH", Some("The requested resource wasn't found.")),
                ("DELETE", Some("The requested resource wasn't found.")),
            ] {
                let response = test
                    .router
                    .clone()
                    .oneshot(
                        HttpRequest::builder()
                            .method(method)
                            .uri(uri)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {uri}");
                let value = body_json(response).await;
                if let Some(expected) = expected {
                    assert_eq!(value["message"], expected, "{method} {uri}");
                }
            }

            // The registered method still requires auth first.
            let response = test
                .router
                .clone()
                .oneshot(
                    HttpRequest::builder()
                        .method("POST")
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "POST {uri}");
        }

        let response = test
            .router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("OPTIONS")
                    .uri("/api/settings/test/email")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }

    // ------------------------------------------------------------------
    // OnMailerSend (mailer lifecycle hook)
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn test_email_fires_on_mailer_send_once_with_the_rendered_message() {
        let mailer = Arc::new(MemoryMailer::new());
        type Seen = Arc<Mutex<Vec<(Vec<String>, String)>>>;
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        let seen_hook = Arc::clone(&seen);

        let test = test_app_with(Arc::clone(&mailer), move |app| {
            app.hooks_mut().on_mailer_send.bind(move |event| {
                let seen = Arc::clone(&seen_hook);
                let recipients = event
                    .message
                    .to
                    .iter()
                    .map(|address| address.address.clone())
                    .collect::<Vec<_>>();
                let subject = event.message.subject.clone();
                Box::pin(async move {
                    seen.lock().unwrap().push((recipients, subject));
                    // The transport send is the chain's terminal default.
                    event.next().await
                })
            });
        })
        .await;

        let (status, body) = post_test_email(&test).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        assert_eq!(mailer.count(), 1);

        let events = seen.lock().unwrap();
        assert_eq!(events.len(), 1, "the hook fires exactly once per send");
        assert_eq!(events[0].0, vec!["user@example.com".to_owned()]);
        assert_eq!(
            events[0].1,
            mailer.last().expect("sent message").subject,
            "the hook sees the final rendered subject"
        );
    }

    #[tokio::test]
    async fn test_email_hook_error_maps_to_pb_raw_error_and_skips_the_transport() {
        let mailer = Arc::new(MemoryMailer::new());
        let test = test_app_with(Arc::clone(&mailer), |app| {
            app.hooks_mut().on_mailer_send.bind(|_| {
                Box::pin(async { Err(ferrobase_core::hooks::hook_error("blocked by test hook")) })
            });
        })
        .await;

        let (status, body) = post_test_email(&test).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["message"],
            "Failed to send the test email. Raw error: \nblocked by test hook."
        );
        assert_eq!(body["data"], json!({}));
        assert_eq!(mailer.count(), 0, "the transport must not run");
    }
}
