//! Auth email delivery: the Rust port of PocketBase's `mails/record.go`.
//!
//! Every helper renders the collection's configured template (subject + body)
//! with the system placeholders (`{APP_NAME}`, `{APP_URL}`), the record
//! placeholders (`{RECORD:<field>}`) and the flow-specific placeholder
//! (`{TOKEN}`, `{OTP}`, `{OTP_ID}`), wraps the body in PocketBase's HTML layout
//! and hands the message to [`App::mailer`].
//!
//! Delivery is synchronous here (PocketBase fires verification, password reset
//! and OTP mails in the background), so the callers can surface transport
//! errors and clean up state before answering the request.

use std::collections::BTreeMap;
use std::time::Duration;

use ferrobase_auth::jwt::{self, Claims, TokenType};
use ferrobase_core::{App, Error as CoreError};
use ferrobase_jobs::JobsError;
use ferrobase_jobs::mailer::Message;
use ferrobase_schema::{AuthOptions, Collection};
use serde_json::{Map, Value};

use crate::mail_templates;

/// Sends `mails.SendRecordVerification` (verification template + `{TOKEN}`).
pub(crate) async fn send_record_verification(
    app: &App,
    collection: &Collection,
    record: &Map<String, Value>,
) -> Result<(), String> {
    let record_id = required_field(record, "id")?;
    let email = required_field(record, "email")?;
    let claims = jwt::verification_claims(record_id.clone(), collection.id.clone(), email.clone());
    let token =
        sign_action_token(app, collection, &record_id, claims, TokenType::Verification).await?;
    let template = auth_options(collection)?.verification_template.clone();
    let placeholders = BTreeMap::from([("{TOKEN}".to_owned(), token)]);
    send_message(app, collection, record, &email, &template, placeholders).await
}

/// Sends `mails.SendRecordPasswordReset` (reset template + `{TOKEN}`).
pub(crate) async fn send_record_password_reset(
    app: &App,
    collection: &Collection,
    record: &Map<String, Value>,
) -> Result<(), String> {
    let record_id = required_field(record, "id")?;
    let email = required_field(record, "email")?;
    let claims =
        jwt::password_reset_claims(record_id.clone(), collection.id.clone(), email.clone());
    let token = sign_action_token(
        app,
        collection,
        &record_id,
        claims,
        TokenType::PasswordReset,
    )
    .await?;
    let template = auth_options(collection)?.reset_password_template.clone();
    let placeholders = BTreeMap::from([("{TOKEN}".to_owned(), token)]);
    send_message(app, collection, record, &email, &template, placeholders).await
}

/// Sends `mails.SendRecordChangeEmail` (confirm-change template + `{TOKEN}`).
///
/// The message goes to `new_email` while the `{RECORD:*}` placeholders still
/// resolve against the record's current (old) values, mirroring Go.
pub(crate) async fn send_record_change_email(
    app: &App,
    collection: &Collection,
    record: &Map<String, Value>,
    new_email: &str,
) -> Result<(), String> {
    let record_id = required_field(record, "id")?;
    let email = required_field(record, "email")?;
    let claims = jwt::email_change_claims(
        record_id.clone(),
        collection.id.clone(),
        email,
        new_email.to_owned(),
    );
    let token =
        sign_action_token(app, collection, &record_id, claims, TokenType::EmailChange).await?;
    let template = auth_options(collection)?
        .confirm_email_change_template
        .clone();
    let placeholders = BTreeMap::from([("{TOKEN}".to_owned(), token)]);
    send_message(app, collection, record, new_email, &template, placeholders).await
}

/// Sends `mails.SendRecordOTP` (OTP template + `{OTP_ID}` + `{OTP}`).
pub(crate) async fn send_record_otp(
    app: &App,
    collection: &Collection,
    record: &Map<String, Value>,
    otp_id: &str,
    code: &str,
) -> Result<(), String> {
    let email = required_field(record, "email")?;
    let template = auth_options(collection)?.otp.email_template.clone();
    let placeholders = BTreeMap::from([
        ("{OTP_ID}".to_owned(), otp_id.to_owned()),
        ("{OTP}".to_owned(), code.to_owned()),
    ]);
    send_message(app, collection, record, &email, &template, placeholders).await
}

/// Sends `mails.SendRecordAuthAlert` (auth alert template + `{ALERT_INFO}`).
///
/// The alert info is HTML escaped like Go's `html.EscapeString`.
pub(crate) async fn send_record_auth_alert(
    app: &App,
    collection: &Collection,
    record: &Map<String, Value>,
    info: &str,
) -> Result<(), String> {
    let email = required_field(record, "email")?;
    let template = auth_options(collection)?.auth_alert.email_template.clone();
    let placeholders = BTreeMap::from([("{ALERT_INFO}".to_owned(), escape_html(info))]);
    send_message(app, collection, record, &email, &template, placeholders).await
}

/// Go's `html.EscapeString`.
fn escape_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '\'' => out.push_str("&#39;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&#34;"),
            other => out.push(other),
        }
    }
    out
}

async fn send_message(
    app: &App,
    collection: &Collection,
    record: &Map<String, Value>,
    to: &str,
    template: &ferrobase_schema::EmailTemplate,
    extra: BTreeMap<String, String>,
) -> Result<(), String> {
    let settings = app.settings();
    let mut placeholders =
        mail_templates::system_placeholders(&settings.meta.app_name, &settings.meta.app_url);
    placeholders.extend(mail_templates::record_placeholders_from_record(
        collection, record,
    ));
    placeholders.extend(extra);

    let (subject, body) = mail_templates::render(template, &placeholders);
    let message = Message::new()
        .with_from((
            settings.meta.sender_name.as_str(),
            settings.meta.sender_address.as_str(),
        ))
        .with_to(to.to_owned())
        .with_subject(subject)
        .with_html(mail_templates::layout(&body));

    app.send_mail(message).await.map_err(mail_error_text)
}

fn auth_options(collection: &Collection) -> Result<&AuthOptions, String> {
    collection
        .options
        .as_auth()
        .map_err(|error| error.to_string())
}

/// Signs a record action token with the collection's per-flow secret.
async fn sign_action_token(
    app: &App,
    collection: &Collection,
    record_id: &str,
    claims: Claims,
    token_type: TokenType,
) -> Result<String, String> {
    let options = auth_options(collection)?;
    let (secret, duration) = match token_type {
        TokenType::Verification => (
            options.verification_token.secret.as_str(),
            options.verification_token.duration,
        ),
        TokenType::PasswordReset => (
            options.password_reset_token.secret.as_str(),
            options.password_reset_token.duration,
        ),
        TokenType::EmailChange => (
            options.email_change_token.secret.as_str(),
            options.email_change_token.duration,
        ),
        TokenType::Auth => (
            options.auth_token.secret.as_str(),
            options.auth_token.duration,
        ),
        TokenType::File => (
            options.file_token.secret.as_str(),
            options.file_token.duration,
        ),
    };
    let token_key = crate::auth::load_token_key(app, collection, record_id).await?;
    let seconds = u64::try_from(duration.max(0)).unwrap_or(0);
    jwt::sign_record_token(
        claims,
        &token_key,
        secret,
        Duration::from_secs(seconds),
        ferrobase_auth::now_unix(),
    )
    .map_err(|error| error.to_string())
}

fn required_field(record: &Map<String, Value>, key: &str) -> Result<String, String> {
    record
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("missing {key} record value"))
}

/// Extracts the raw transport/hook error text (mirrors `settings_test`).
fn mail_error_text(error: CoreError) -> String {
    match error {
        CoreError::Jobs(JobsError::Mail(message)) => message,
        CoreError::Hook(message) => message,
        other => other.to_string(),
    }
}
