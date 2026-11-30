//! SMTP configuration and the `lettre` backed mailer.
//!
//! The configuration mirrors PocketBase's `Settings.SMTP` (`core/settings_model.go`):
//!
//! ```json
//! {
//!   "enabled": false,
//!   "host": "smtp.example.com",
//!   "port": 587,
//!   "username": "",
//!   "password": "",
//!   "tls": false,
//!   "authMethod": "",
//!   "localName": ""
//! }
//! ```
//!
//! `tls: true` means *implicit* TLS (SMTPS, usually port 465), matching
//! PocketBase's `mailyak.NewWithTLS`; `tls: false` performs a plain connection
//! that upgrades opportunistically via `STARTTLS` when the server offers it.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use lettre::message::header::{ContentDisposition, ContentType, HeaderName, HeaderValue};
use lettre::message::{Attachment as LettreAttachment, Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::{Credentials, Mechanism};
use lettre::transport::smtp::client::{Tls, TlsParameters};
use lettre::transport::smtp::extension::ClientId;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message as LettreMessage, Tokio1Executor};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{JobsError, Result};
use crate::mailer::message::{MailAddress, Message};

/// SMTP authentication mechanism (`"PLAIN"` is PocketBase's default).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum SmtpAuthMethod {
    /// `AUTH PLAIN`.
    #[default]
    Plain,
    /// `AUTH LOGIN` (required by some Outlook/Exchange servers).
    Login,
}

impl SmtpAuthMethod {
    /// The wire name (`"PLAIN"` / `"LOGIN"`).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Plain => "PLAIN",
            Self::Login => "LOGIN",
        }
    }

    /// Parses `"PLAIN"`/`"LOGIN"` (case-insensitive); unknown values fall back
    /// to [`SmtpAuthMethod::Plain`], like PocketBase's `switch` default.
    pub fn from_name(value: &str) -> Self {
        match value.trim().to_ascii_uppercase().as_str() {
            "LOGIN" => Self::Login,
            _ => Self::Plain,
        }
    }
}

impl fmt::Display for SmtpAuthMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// SMTP client configuration (`Settings.SMTP`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmtpConfig {
    /// Whether the app should send mail (PocketBase never sends when false).
    pub enabled: bool,
    /// SMTP host.
    pub host: String,
    /// SMTP port (587 by default in PocketBase's settings).
    pub port: u16,
    /// Username for `AUTH`.
    pub username: String,
    /// Password for `AUTH`.
    pub password: String,
    /// Implicit TLS (SMTPS); `false` uses plain + opportunistic STARTTLS.
    pub tls: bool,
    /// Optional EHLO/HELO domain (required by some relays such as Gmail).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_name: Option<String>,
    /// Authentication mechanism.
    #[serde(default)]
    pub auth_method: SmtpAuthMethod,
}

impl Default for SmtpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: "smtp.example.com".to_string(),
            port: 587,
            username: String::new(),
            password: String::new(),
            tls: false,
            local_name: None,
            auth_method: SmtpAuthMethod::Plain,
        }
    }
}

impl SmtpConfig {
    /// Creates a configuration for `host:port` (TLS disabled, no auth).
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
            ..Self::default()
        }
    }

    /// Builder: sets credentials.
    pub fn with_credentials(
        mut self,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        self.username = username.into();
        self.password = password.into();
        self
    }

    /// Builder: enables/disables implicit TLS.
    pub fn with_tls(mut self, tls: bool) -> Self {
        self.tls = tls;
        self
    }

    /// Builder: sets the EHLO/HELO domain.
    pub fn with_local_name(mut self, local_name: impl Into<String>) -> Self {
        self.local_name = Some(local_name.into());
        self
    }

    /// Builder: sets the auth mechanism.
    pub fn with_auth_method(mut self, method: SmtpAuthMethod) -> Self {
        self.auth_method = method;
        self
    }

    /// `host:port`, matching Go's `net.JoinHostPort`.
    pub fn host_with_port(&self) -> String {
        if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// Parses the `smtp` object of PocketBase's settings JSON.
    ///
    /// Unknown/invalid fields fall back to the defaults instead of failing,
    /// because settings are user editable.
    pub fn from_settings_json(value: &Value) -> Result<Self> {
        let mut config = Self::default();
        let object = value
            .as_object()
            .ok_or_else(|| JobsError::Mail("settings.smtp must be a JSON object".to_string()))?;

        if let Some(enabled) = object.get("enabled").and_then(Value::as_bool) {
            config.enabled = enabled;
        }
        if let Some(host) = object.get("host").and_then(Value::as_str) {
            config.host = host.to_string();
        }
        if let Some(port) = object.get("port").and_then(Value::as_u64)
            && let Ok(port) = u16::try_from(port)
        {
            config.port = port;
        }
        if let Some(username) = object.get("username").and_then(Value::as_str) {
            config.username = username.to_string();
        }
        if let Some(password) = object.get("password").and_then(Value::as_str) {
            config.password = password.to_string();
        }
        if let Some(tls) = object.get("tls").and_then(Value::as_bool) {
            config.tls = tls;
        }
        if let Some(local_name) = object.get("localName").and_then(Value::as_str) {
            config.local_name = (!local_name.is_empty()).then(|| local_name.to_string());
        }
        if let Some(auth_method) = object.get("authMethod").and_then(Value::as_str) {
            config.auth_method = SmtpAuthMethod::from_name(auth_method);
        }

        Ok(config)
    }

    /// Returns `true` when a username or password is configured.
    pub fn has_credentials(&self) -> bool {
        !self.username.is_empty() || !self.password.is_empty()
    }
}

/// A mail transport.
///
/// `Mailer` is object safe (`Box<dyn Mailer>` works) so the app can swap the
/// SMTP client for the in-memory test mailer.
#[async_trait]
pub trait Mailer: Send + Sync + fmt::Debug {
    /// Sends one message.
    async fn send(&self, message: &Message) -> Result<()>;

    /// A short transport name used in logs (`"smtp"`, `"memory"`).
    fn name(&self) -> &'static str {
        "mailer"
    }
}

/// Sends messages through an SMTP server using `lettre`.
///
/// Construction never touches the network: the transport is created (and
/// dialed) only inside [`Mailer::send`].
#[derive(Debug, Clone)]
pub struct SmtpMailer {
    config: SmtpConfig,
    timeout: Option<Duration>,
}

impl SmtpMailer {
    /// Creates a mailer for the provided configuration (no I/O).
    pub fn new(config: SmtpConfig) -> Self {
        Self {
            config,
            timeout: None,
        }
    }

    /// Creates a mailer from PocketBase's `settings.smtp` JSON object.
    pub fn from_settings_json(value: &Value) -> Result<Self> {
        Ok(Self::new(SmtpConfig::from_settings_json(value)?))
    }

    /// Builder: sets the connection timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// The configuration this mailer was built from.
    pub fn config(&self) -> &SmtpConfig {
        &self.config
    }

    /// Returns whether mail sending is enabled in the configuration.
    pub fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    /// Builds the `lettre` message without sending it.
    ///
    /// This is where address parsing, header validation, `Message-ID`
    /// generation, plain-text fallback and multipart/attachment assembly
    /// happen; it performs no I/O and is exercised by the tests.
    pub fn build_message(&self, message: &Message) -> Result<LettreMessage> {
        build_lettre_message(message)
    }

    /// Builds the async SMTP transport.
    ///
    /// Created per send: PocketBase's mailyak client connects per message and
    /// we intentionally avoid a connection pool so configuration changes take
    /// effect immediately.
    fn transport(&self) -> Result<AsyncSmtpTransport<Tokio1Executor>> {
        if self.config.host.trim().is_empty() {
            return Err(JobsError::Mail("SMTP host is not configured".to_string()));
        }

        let tls_parameters = TlsParameters::new(self.config.host.clone())
            .map_err(|err| JobsError::Mail(format!("invalid TLS configuration: {err}")))?;
        let tls = if self.config.tls {
            Tls::Wrapper(tls_parameters)
        } else {
            Tls::Opportunistic(tls_parameters)
        };

        let mut builder =
            AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(self.config.host.clone())
                .port(self.config.port)
                .tls(tls);

        if self.config.has_credentials() {
            builder = builder
                .credentials(Credentials::new(
                    self.config.username.clone(),
                    self.config.password.clone(),
                ))
                .authentication(vec![match self.config.auth_method {
                    SmtpAuthMethod::Plain => Mechanism::Plain,
                    SmtpAuthMethod::Login => Mechanism::Login,
                }]);
        }

        if let Some(local_name) = self.config.local_name.as_ref().filter(|v| !v.is_empty()) {
            builder = builder.hello_name(ClientId::Domain(local_name.clone()));
        }

        if let Some(timeout) = self.timeout {
            builder = builder.timeout(Some(timeout));
        }

        Ok(builder.build())
    }
}

/// Builds the `lettre` message without sending it.
///
/// Shared by the SMTP and sendmail transports so both produce the same
/// validated MIME body (headers, Message-ID, plain-text fallback,
/// multipart/attachments). Performs no I/O and never opens a connection.
pub(crate) fn build_lettre_message(message: &Message) -> Result<LettreMessage> {
    message.validate_headers()?;

    if message.from.address.trim().is_empty() {
        return Err(JobsError::Mail(
            "message From address is required".to_string(),
        ));
    }
    if !message.has_recipients() {
        return Err(JobsError::Mail(
            "message must have at least one recipient".to_string(),
        ));
    }

    let mut builder = LettreMessage::builder()
        .from(to_mailbox(&message.from)?)
        .subject(message.subject.clone());

    for recipient in &message.to {
        builder = builder.to(to_mailbox(recipient)?);
    }
    for recipient in &message.cc {
        builder = builder.cc(to_mailbox(recipient)?);
    }
    for recipient in &message.bcc {
        builder = builder.bcc(to_mailbox(recipient)?);
    }

    for (name, value) in &message.headers {
        let header_name = HeaderName::new_from_ascii(name.clone())
            .map_err(|_| JobsError::Mail(format!("invalid header name {name:?}")))?;
        builder = builder.raw_header(HeaderValue::new(header_name, value.clone()));
    }

    if !message.has_message_id() {
        // PocketBase adds `<random@from-domain>` when no Message-ID was
        // supplied (tools/mailer/smtp.go).
        let domain = message
            .from
            .domain()
            .filter(|domain| !domain.is_empty())
            .unwrap_or("localhost");
        builder = builder.message_id(Some(format!("<{}@{}>", random_token(15), domain)));
    }

    let plain = message.plain_text_body();
    let alternative = if message.html.is_empty() {
        None
    } else {
        Some(MultiPart::alternative_plain_html(
            plain.clone(),
            message.html.clone(),
        ))
    };

    let has_attachments = !message.attachments.is_empty() || !message.inline_attachments.is_empty();

    if !has_attachments {
        return match alternative {
            Some(part) => builder.multipart(part).map_err(JobsError::mail),
            None => builder
                .header(ContentType::TEXT_PLAIN)
                .body(plain)
                .map_err(JobsError::mail),
        };
    }

    let mut mixed = MultiPart::mixed().build();
    mixed = match alternative {
        Some(part) => mixed.multipart(part),
        None => mixed.singlepart(SinglePart::plain(plain)),
    };

    for attachment in &message.attachments {
        let content_type = ContentType::parse(&attachment.content_type)
            .map_err(|err| JobsError::Mail(format!("invalid attachment MIME type: {err}")))?;
        mixed = mixed.singlepart(
            LettreAttachment::new(attachment.name.clone())
                .body(attachment.data.clone(), content_type),
        );
    }

    for attachment in &message.inline_attachments {
        let content_type = ContentType::parse(&attachment.content_type)
            .map_err(|err| JobsError::Mail(format!("invalid attachment MIME type: {err}")))?;
        mixed = mixed.singlepart(
            SinglePart::builder()
                .header(content_type)
                .header(ContentDisposition::inline_with_name(&attachment.name))
                .body(attachment.data.clone()),
        );
    }

    builder.multipart(mixed).map_err(JobsError::mail)
}

#[async_trait]
impl Mailer for SmtpMailer {
    async fn send(&self, message: &Message) -> Result<()> {
        if !self.config.enabled {
            return Err(JobsError::Mail(
                "SMTP is not enabled in the application settings".to_string(),
            ));
        }

        let built = self.build_message(message)?;
        let transport = self.transport()?;

        transport.send(built).await.map_err(JobsError::mail)?;
        Ok(())
    }

    fn name(&self) -> &'static str {
        "smtp"
    }
}

/// Converts a [`MailAddress`] into a `lettre` mailbox, validating the address.
fn to_mailbox(address: &MailAddress) -> Result<Mailbox> {
    let email = address.address.trim().parse().map_err(|err| {
        JobsError::Mail(format!(
            "invalid email address {:?}: {err}",
            address.address
        ))
    })?;

    Ok(Mailbox::new(
        (!address.name.trim().is_empty()).then(|| address.name.clone()),
        email,
    ))
}

/// Generates a short random token for `Message-ID` headers.
///
/// Uses the system clock and an atomic counter; good enough for uniqueness,
/// never used for security.
fn random_token(length: usize) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let mut state = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0)
        ^ COUNTER
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        | 1;

    let mut token = String::with_capacity(length);
    for _ in 0..length {
        // xorshift64
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let nibble = (state & 0xF) as u8;
        token.push(char::from(b"0123456789abcdef"[nibble as usize]));
    }

    token
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attachment_test_message() -> Message {
        Message::new()
            .with_from(("Support", "support@example.com"))
            .with_to(("User", "user@example.com"))
            .with_subject("Welcome")
            .with_html("<p>Welcome to Acme</p>")
            .with_attachment(
                crate::mailer::Attachment::new("readme.txt", "hello")
                    .with_content_type("text/plain"),
            )
            .with_inline_attachment(
                crate::mailer::Attachment::new("inline.png", vec![0u8, 1, 2])
                    .with_content_type("image/png"),
            )
    }

    #[test]
    fn parses_settings_json_with_pocketbase_defaults() {
        let config = SmtpConfig::from_settings_json(&serde_json::json!({
            "enabled": true,
            "host": "smtp.mailgun.org",
            "port": 465,
            "username": "user",
            "password": "secret",
            "tls": true,
            "authMethod": "LOGIN",
            "localName": "example.com"
        }))
        .unwrap();

        assert!(config.enabled);
        assert_eq!(config.host, "smtp.mailgun.org");
        assert_eq!(config.port, 465);
        assert!(config.tls);
        assert_eq!(config.auth_method, SmtpAuthMethod::Login);
        assert_eq!(config.local_name.as_deref(), Some("example.com"));
        assert_eq!(config.host_with_port(), "smtp.mailgun.org:465");

        // Missing object / fields fall back to defaults.
        assert!(SmtpConfig::from_settings_json(&serde_json::json!(null)).is_err());
        let defaults = SmtpConfig::from_settings_json(&serde_json::json!({})).unwrap();
        assert_eq!(defaults, SmtpConfig::default());
        assert_eq!(defaults.port, 587);
        assert_eq!(defaults.auth_method, SmtpAuthMethod::Plain);
        assert_eq!(SmtpAuthMethod::from_name("weird"), SmtpAuthMethod::Plain);
    }

    #[test]
    fn construction_does_not_connect() {
        // A configuration pointing at a black-hole port must not fail (or
        // block) until send() is called.
        let mailer = SmtpMailer::new(
            SmtpConfig::new("127.0.0.1".to_string(), 1).with_credentials("user", "pass"),
        );
        assert!(!mailer.is_enabled());
        assert_eq!(mailer.name(), "smtp");
        assert_eq!(mailer.config().port, 1);
    }

    #[test]
    fn builds_multipart_message_with_headers_and_attachments() {
        let mailer = SmtpMailer::new(SmtpConfig::new("smtp.example.com", 587));
        let message = attachment_test_message();
        let built = mailer.build_message(&message).unwrap();

        let headers = built.headers();
        let subject = headers.get_raw("Subject").unwrap_or_default();
        assert!(subject.contains("Welcome"), "{subject}");
        assert!(
            headers.get_raw("Message-ID").is_some(),
            "a Message-ID must be generated"
        );

        let formatted = built.formatted();
        let body = String::from_utf8_lossy(&formatted);
        assert!(body.contains("readme.txt"), "attachment name missing");
        assert!(body.contains("text/plain"), "attachment MIME type missing");
        assert!(
            body.contains("inline.png") || body.contains("Content-Disposition: inline"),
            "inline attachment missing"
        );
        assert!(body.contains("Welcome to Acme"), "html part missing");
    }

    #[test]
    fn rejects_invalid_messages_without_network() {
        let mailer = SmtpMailer::new(SmtpConfig::new("smtp.example.com", 587));

        let no_from = Message::new().with_to("user@example.com");
        assert!(mailer.build_message(&no_from).is_err());

        let no_recipients = Message::new().with_from("support@example.com");
        assert!(mailer.build_message(&no_recipients).is_err());

        let bad_address = Message::new()
            .with_from("support@example.com")
            .with_to("not-an-email");
        assert!(mailer.build_message(&bad_address).is_err());

        let bad_header = Message::new()
            .with_from("support@example.com")
            .with_to("user@example.com")
            .with_header("X-Evil", "a\r\nBcc: victim@example.com");
        assert!(mailer.build_message(&bad_header).is_err());
    }

    #[test]
    fn keeps_explicit_message_id() {
        let mailer = SmtpMailer::new(SmtpConfig::new("smtp.example.com", 587));
        let message = Message::new()
            .with_from("support@example.com")
            .with_to("user@example.com")
            .with_subject("Hi")
            .with_text("body")
            .with_header("Message-ID", "<explicit@example.com>");

        let built = mailer.build_message(&message).unwrap();
        let formatted = String::from_utf8_lossy(&built.formatted()).to_string();
        assert!(formatted.contains("<explicit@example.com>"));
    }
}
