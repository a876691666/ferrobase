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
//!
//! Every send goes through one funnel ([`send_message`]) that fires the
//! matching `OnMailerRecord*Send` hook after the render and before the
//! transport (`mails/record.go`), then the generic `OnMailerSend` inside
//! [`App::send_mail_returning`]. The funnel reads the OTP `sentTo` recipient
//! from the **final message object** that entry reports, so a generic-hook `To`
//! rewrite is reflected in the row even when the hook stops the default send
//! (`mails/record.go:85-118` reads `e.Message` after `Send` returned `nil`).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ferrobase_auth::jwt::{self, Claims, TokenType};
use ferrobase_core::{App, AsyncHook, Error as CoreError, MailerRecordEvent, MailerRecordFlow};
use ferrobase_jobs::JobsError;
use ferrobase_jobs::mailer::Message;
use ferrobase_record::Record;
use ferrobase_schema::{AuthOptions, Collection, EmailTemplate};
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
    let meta = Map::from_iter([("token".to_owned(), Value::String(token.clone()))]);
    let placeholders = BTreeMap::from([("{TOKEN}".to_owned(), token)]);
    send_message(
        app,
        collection,
        record,
        RecordMail {
            to: &email,
            template: &template,
            placeholders,
            flow: MailerRecordFlow::Verification,
            meta,
        },
    )
    .await
    .map(|_| ())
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
    let meta = Map::from_iter([("token".to_owned(), Value::String(token.clone()))]);
    let placeholders = BTreeMap::from([("{TOKEN}".to_owned(), token)]);
    send_message(
        app,
        collection,
        record,
        RecordMail {
            to: &email,
            template: &template,
            placeholders,
            flow: MailerRecordFlow::PasswordReset,
            meta,
        },
    )
    .await
    .map(|_| ())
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
    let meta = Map::from_iter([
        ("token".to_owned(), Value::String(token.clone())),
        ("newEmail".to_owned(), Value::String(new_email.to_owned())),
    ]);
    let placeholders = BTreeMap::from([("{TOKEN}".to_owned(), token)]);
    send_message(
        app,
        collection,
        record,
        RecordMail {
            to: new_email,
            template: &template,
            placeholders,
            flow: MailerRecordFlow::EmailChange,
            meta,
        },
    )
    .await
    .map(|_| ())
}

/// Sends `mails.SendRecordOTP` (OTP template + `{OTP_ID}` + `{OTP}`).
///
/// Returns the address the message was delivered to, because PocketBase stores
/// `e.Message.To[0].Address` on the OTP row after the transport call
/// (`mails/record.go:91-113`). The funnel reads that address from the **final
/// message object** of the generic `OnMailerSend` chain
/// ([`App::send_mail_returning`]), so a **flow hook** or a **generic
/// `OnMailerSend` handler** that rewrites `To` moves `sentTo` too — even when it
/// stops the chain (`event.next()` never called) or sets
/// [`MailerRecordEvent::skip_send`], because PocketBase's `Send` still returns
/// `nil` and `record.go` still reads the surviving `e.Message`.
/// `None` means the mail never entered the generic chain at all: the flow hook
/// took it over or skipped it, so PocketBase's one-off send+`sentTo` handler
/// never ran and the row stays empty.
pub(crate) async fn send_record_otp(
    app: &App,
    collection: &Collection,
    record: &Map<String, Value>,
    otp_id: &str,
    code: &str,
) -> Result<Option<String>, String> {
    let email = required_field(record, "email")?;
    let template = auth_options(collection)?.otp.email_template.clone();
    let placeholders = BTreeMap::from([
        ("{OTP_ID}".to_owned(), otp_id.to_owned()),
        ("{OTP}".to_owned(), code.to_owned()),
    ]);
    // PocketBase's `SendRecordOTP` meta: the OTP row id and its plaintext code
    // (the second field is named `password` in `core.MailerRecordEvent`).
    let meta = Map::from_iter([
        ("otpId".to_owned(), Value::String(otp_id.to_owned())),
        ("password".to_owned(), Value::String(code.to_owned())),
    ]);
    send_message(
        app,
        collection,
        record,
        RecordMail {
            to: &email,
            template: &template,
            placeholders,
            flow: MailerRecordFlow::Otp,
            meta,
        },
    )
    .await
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
    // The meta carries the raw alert info (PocketBase's `MailerRecordEvent.Meta`
    // is built from the unescaped value the caller passed).
    let meta = Map::from_iter([("info".to_owned(), Value::String(info.to_owned()))]);
    send_message(
        app,
        collection,
        record,
        RecordMail {
            to: &email,
            template: &template,
            placeholders,
            flow: MailerRecordFlow::AuthAlert,
            meta,
        },
    )
    .await
    .map(|_| ())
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

/// One rendered record mail plus the flow hook payload it belongs to.
struct RecordMail<'a> {
    /// Recipient address (the record's current email, or `newEmail` for the
    /// change-email flow).
    to: &'a str,
    /// Collection template to render.
    template: &'a EmailTemplate,
    /// Flow-specific `{PLACEHOLDER}` values.
    placeholders: BTreeMap<String, String>,
    /// Which `OnMailerRecord*Send` slot observes this message.
    flow: MailerRecordFlow,
    /// PocketBase's `MailerRecordEvent.Meta` for the flow.
    meta: Map<String, Value>,
}

/// Renders one record mail, lets the flow hook rewrite it and hands it to
/// [`App::send_mail_returning`].
///
/// Hook order matches PocketBase: the flow-specific
/// `OnMailerRecord*Send` fires first (after the render, before the transport)
/// and the generic `OnMailerSend` follows inside
/// [`App::send_mail_returning`]. A flow hook error aborts the send and is
/// returned as the raw error text, so the caller keeps its usual failure
/// handling (a synchronous caller answers `400`, a background caller only logs).
///
/// Like PocketBase's `e.Next()`, a flow handler that delivered the mail itself
/// sets [`MailerRecordEvent::skip_send`]; this funnel then returns success
/// without calling [`App::send_mail_returning`], so neither the generic hook nor
/// the transport runs and the caller still treats the mail as handled.
///
/// On success the returned address is the first `To` recipient of the **final
/// message object** of the generic `OnMailerSend` chain — including a `To`
/// rewrite made by a generic handler and even one made after its `event.next()`
/// (Go handlers mutate the same `*mailer.Message` that `mails/record.go` reads
/// after `Send`). That is what PocketBase stores in the OTP row's `sentTo`
/// (`mails/record.go:91-113`); a generic take-over/`skip_send` does not clear
/// it, because `Send` returns `nil` and the message survives.
async fn send_message(
    app: &App,
    collection: &Collection,
    record: &Map<String, Value>,
    mail: RecordMail<'_>,
) -> Result<Option<String>, String> {
    let settings = app.settings();
    let mut placeholders =
        mail_templates::system_placeholders(&settings.meta.app_name, &settings.meta.app_url);
    placeholders.extend(mail_templates::record_placeholders_from_record(
        collection, record,
    ));
    placeholders.extend(mail.placeholders);

    let (subject, body) = mail_templates::render(mail.template, &placeholders);
    let message = Message::new()
        .with_from((
            settings.meta.sender_name.as_str(),
            settings.meta.sender_address.as_str(),
        ))
        .with_to(mail.to.to_owned())
        .with_subject(subject)
        .with_html(mail_templates::layout(&body));

    // Trigger the flow slot only when a handler is bound: the unbound path is
    // byte- and allocation-identical to the pre-hook implementation.
    if let Some(hook) = record_flow_hook(app, mail.flow) {
        match record_model(collection, record) {
            Some(model) => {
                let mut event = MailerRecordEvent::new(mail.flow, message, model, mail.meta);
                event.app = app.handle();
                // The default send (generic `OnMailerSend` + transport) is the
                // chain's terminal default: a handler that returns without
                // `event.next()` sends nothing (PocketBase: the handler took
                // over), and `skip_send` keeps its pre-chain meaning — set it
                // and the terminal skips the send too.
                //
                // PocketBase runs the default inside `e.Next()`, so the terminal
                // freezes the message it would send. A mutation after `next()`
                // is not delivered, and an error raised after `next()` is
                // reported only after the mail went out.
                let planned: Arc<Mutex<Option<(Message, bool)>>> = Arc::new(Mutex::new(None));
                let result = hook
                    .trigger_chain_tagged_any(
                        &[collection.name.as_str(), collection.id.as_str()],
                        &mut event,
                        {
                            let planned = Arc::clone(&planned);
                            move |event: &mut MailerRecordEvent| {
                                *planned.lock().unwrap() =
                                    Some((event.message.clone(), event.skip_send));
                                Box::pin(async { Ok(()) })
                            }
                        },
                    )
                    .await;
                let planned = planned.lock().unwrap().take();
                return match (result, planned) {
                    // The chain stopped before its terminal default: the handler
                    // handled (or suppressed) the mail itself, so the caller
                    // still sees a successful, handled mail — but there is no
                    // message to report a recipient from.
                    (Ok(()), None) => Ok(None),
                    (Ok(()), Some((message, skip_send))) => {
                        if skip_send {
                            // The handler states it already sent the mail (or
                            // suppresses it), so the default send (generic hook
                            // + transport) is skipped.
                            return Ok(None);
                        }
                        // The recipient comes from the final message object of
                        // the generic `OnMailerSend` chain: a `To` rewrite there
                        // moves `sentTo` too, even if the handler stopped the
                        // chain or set `skip_send` (PB reads `e.Message.To[0]`
                        // once `Send` returned, and `Send` returns nil on a
                        // take-over). The message handed to the generic chain is
                        // frozen at the flow hook's `next()` — a mutation after
                        // the flow `next()` cannot reach the delivered mail
                        // (`mails/record.go` reads `sentTo` inside the one-off
                        // handler, before the flow handler resumes).
                        let delivered = app
                            .send_mail_returning(message)
                            .await
                            .map_err(mail_error_text)?;
                        Ok(delivered.as_ref().and_then(message_recipient))
                    }
                    (Err(error), None) => Err(mail_error_text(error)),
                    (Err(error), Some((message, skip_send))) => {
                        // The default already ran inside `e.Next()`, so the mail
                        // is sent before the handler error is surfaced.
                        if !skip_send
                            && let Err(send_error) = app
                                .send_mail_returning(message)
                                .await
                                .map_err(mail_error_text)
                        {
                            return Err(send_error);
                        }
                        Err(mail_error_text(error))
                    }
                };
            }
            // PocketBase always has a hydrated record here. When the row map
            // cannot hydrate (malformed `expand`), log and keep sending rather
            // than failing the mail on a payload the handler never sees.
            None => tracing::warn!(
                collection = %collection.name,
                flow = ?mail.flow,
                "record mail hook skipped: record hydration failed"
            ),
        }
    }

    let delivered = app
        .send_mail_returning(message)
        .await
        .map_err(mail_error_text)?;
    Ok(delivered.as_ref().and_then(message_recipient))
}

/// The first `To` address of the final message object of the generic chain.
///
/// PocketBase reads exactly `e.Message.To[0].Address` after the send returned
/// (`mails/record.go:91-97`): a message with no `To` entry, or an empty first
/// address, has no recipient to report — even when the transport was skipped.
fn message_recipient(message: &Message) -> Option<String> {
    message
        .to
        .first()
        .map(|address| address.address.clone())
        .filter(|address| !address.is_empty())
}

/// The flow-specific hook slot, or `None` when nothing is bound to it.
fn record_flow_hook(app: &App, flow: MailerRecordFlow) -> Option<&AsyncHook<MailerRecordEvent>> {
    let hooks = app.hooks();
    let hook = match flow {
        MailerRecordFlow::PasswordReset => &hooks.on_mailer_record_password_reset_send,
        MailerRecordFlow::Verification => &hooks.on_mailer_record_verification_send,
        MailerRecordFlow::EmailChange => &hooks.on_mailer_record_email_change_send,
        MailerRecordFlow::Otp => &hooks.on_mailer_record_otp_send,
        MailerRecordFlow::AuthAlert => &hooks.on_mailer_record_auth_alert_send,
    };
    (!hook.is_empty()).then_some(hook)
}

/// Hydrates a stored row map into the record model a mailer hook receives.
///
/// Returns `None` when the map cannot be hydrated (for example a malformed
/// `expand` value); the caller then logs and sends without firing the hook.
fn record_model(collection: &Collection, values: &Map<String, Value>) -> Option<Record> {
    let mut data = values.clone();
    data.remove("collectionId");
    data.remove("collectionName");
    Record::from_data(Arc::new(collection.clone()), data).ok()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_recipient_reads_the_first_to_address_only() {
        // PocketBase reads `e.Message.To[0].Address` (never `Cc`/`Bcc`).
        let message = Message::new()
            .with_to("first@example.com")
            .with_to("second@example.com");
        assert_eq!(
            message_recipient(&message),
            Some("first@example.com".to_owned())
        );

        assert_eq!(message_recipient(&Message::new()), None);
        assert_eq!(
            message_recipient(&Message::new().with_to("")),
            None,
            "an empty To[0] address is not a delivered recipient"
        );
    }
}
