//! SMTP configuration and the PocketBase-compatible mailer.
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
//!
//! The SMTP dialogue reproduces Go's `net/smtp` + `mailyak` behaviour that
//! PocketBase relies on:
//!
//! - the `AUTH` mechanism configured in the settings is attempted as-is, even
//!   when the server does not advertise it (Go calls `Client.Auth`
//!   unconditionally);
//! - credentials are refused with Go's `unencrypted connection` error when the
//!   connection is still plaintext and the server is not localhost (Go's
//!   `smtp.PlainAuth`/`smtpLoginAuth` guard) — no `AUTH` bytes are sent;
//! - `EHLO` defaults to `localhost` (Go's `net/smtp` default) instead of the OS
//!   hostname;
//! - `MAIL FROM` carries `BODY=8BITMIME` when the server advertises it;
//! - negative replies are reported as Go's `%03d %q`
//!   (`550 "5.1.1 rejected"`), not as the library's own wording.
//!
//! TLS verification uses the platform trust store (via `rustls-native-certs`)
//! with a fallback to the bundled Mozilla roots, so internal CAs installed on
//! Linux are honored like in PocketBase. A single extra CA bundle can be
//! pointed to with the `FERROBASE_SMTP_CA_FILE` environment variable (a
//! Ferrobase extension; Go only knows the platform store and `SSL_CERT_FILE`).

use std::error::Error as StdError;
use std::fmt;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use lettre::transport::smtp::Error as SmtpError;
use lettre::transport::smtp::client::{
    AsyncSmtpConnection, Certificate, CertificateStore, TlsParameters,
};
use lettre::transport::smtp::commands::{Data, Mail, Quit, Rcpt};
use lettre::transport::smtp::extension::{ClientId, Extension, MailBodyParameter, MailParameter};
use lettre::transport::smtp::response::Response;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{JobsError, Result};
use crate::mailer::message::Message;

/// Environment variable with an extra PEM CA bundle for SMTP TLS.
pub const SMTP_CA_FILE_ENV: &str = "FERROBASE_SMTP_CA_FILE";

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
    ///
    /// PocketBase validates the value at the settings layer
    /// (`validation.In(LOGIN, PLAIN)`), so legacy values such as `cram-md5`
    /// reach the mailer as `PLAIN` on both implementations.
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

/// Returns `true` for the names Go's `net/smtp.isLocalhost` accepts.
///
/// The comparison is deliberately exact (no DNS/IP normalization): Go fails
/// closed for every other spelling, and so do we.
pub fn is_localhost(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1")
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

/// Sends messages through an SMTP server.
///
/// Construction never touches the network: the connection is opened only
/// inside [`Mailer::send`].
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

    /// Serializes the MIME body without sending it.
    ///
    /// This performs address/header validation, `Message-ID` generation,
    /// quoted-printable encoding and the `multipart/mixed` →
    /// `multipart/alternative` assembly; it never opens a connection.
    pub fn build_mime(&self, message: &Message) -> Result<Vec<u8>> {
        crate::mailer::mime::build(message)
    }

    /// The EHLO/HELO name: Go's `net/smtp` defaults to `localhost`.
    fn client_id(&self) -> ClientId {
        let name = self
            .config
            .local_name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("localhost");
        ClientId::Domain(name.to_string())
    }

    /// Builds the TLS parameters used for implicit TLS and `STARTTLS`.
    ///
    /// Roots come from the platform store (`rustls-native-certs`); when the
    /// platform store is empty the Mozilla roots bundled with `webpki-roots`
    /// are used instead. `FERROBASE_SMTP_CA_FILE` adds one extra PEM bundle.
    fn tls_parameters(&self) -> Result<TlsParameters> {
        let host = self.config.host.trim();
        let store = if native_roots_available() {
            CertificateStore::Default
        } else {
            CertificateStore::WebpkiRoots
        };
        let mut builder = TlsParameters::builder(host.to_string()).certificate_store(store);

        if let Some(path) = extra_ca_file() {
            let pem = std::fs::read(&path).map_err(|err| {
                JobsError::Mail(format!(
                    "invalid TLS configuration: failed to read {} ({err})",
                    path.display()
                ))
            })?;
            let certificate = Certificate::from_pem(&pem).map_err(|err| {
                JobsError::Mail(format!(
                    "invalid TLS configuration: {} ({err})",
                    path.display()
                ))
            })?;
            builder = builder.add_root_certificate(certificate);
        }

        builder
            .build()
            .map_err(|err| JobsError::Mail(format!("invalid TLS configuration: {err}")))
    }

    async fn connect(&self) -> Result<AsyncSmtpConnection> {
        let host = self.config.host.trim();
        if host.is_empty() {
            return Err(JobsError::Mail("SMTP host is not configured".to_string()));
        }

        let client_id = self.client_id();
        let implicit_tls = if self.config.tls {
            Some(self.tls_parameters()?)
        } else {
            None
        };

        AsyncSmtpConnection::connect_tokio1(
            (host, self.config.port),
            self.timeout,
            &client_id,
            implicit_tls,
            None,
        )
        .await
        .map_err(|err| JobsError::Mail(smtp_error_text(&err, &self.config)))
    }

    /// Runs the SMTP dialogue after the connection/EHLO handshake.
    async fn dialogue(
        &self,
        connection: &mut AsyncSmtpConnection,
        mime: &[u8],
        message: &Message,
    ) -> Result<()> {
        let client_id = self.client_id();

        // Opportunistic STARTTLS (mailyak tries it before AUTH when the
        // server advertises it and never falls back to cleartext on failure).
        if !self.config.tls
            && connection
                .server_info()
                .supports_feature(Extension::StartTls)
        {
            connection
                .starttls(self.tls_parameters()?, &client_id)
                .await
                .map_err(|err| JobsError::Mail(smtp_error_text(&err, &self.config)))?;
        }

        if self.config.has_credentials() {
            // Go's smtp.PlainAuth/smtpLoginAuth guard: never send credentials
            // over an unencrypted connection that is not localhost. Go has
            // already sent EHLO at this point and closes with QUIT.
            if !connection.is_encrypted() && !is_localhost(self.config.host.trim()) {
                return Err(JobsError::Mail("unencrypted connection".to_string()));
            }
            self.authenticate(connection).await?;
        }

        let from: lettre::Address = message.from.address.trim().parse().map_err(|err| {
            JobsError::Mail(format!(
                "invalid email address {:?}: {err}",
                message.from.address
            ))
        })?;

        let parameters = if connection
            .server_info()
            .supports_feature(Extension::EightBitMime)
        {
            vec![MailParameter::Body(MailBodyParameter::EightBitMime)]
        } else {
            Vec::new()
        };
        connection
            .command(Mail::new(Some(from), parameters))
            .await
            .map_err(|err| JobsError::Mail(smtp_error_text(&err, &self.config)))?;

        for recipient in message
            .to
            .iter()
            .chain(message.cc.iter())
            .chain(message.bcc.iter())
        {
            let address: lettre::Address = recipient.address.trim().parse().map_err(|err| {
                JobsError::Mail(format!(
                    "invalid email address {:?}: {err}",
                    recipient.address
                ))
            })?;
            connection
                .command(Rcpt::new(address, Vec::new()))
                .await
                .map_err(|err| JobsError::Mail(smtp_error_text(&err, &self.config)))?;
        }

        connection
            .command(Data)
            .await
            .map_err(|err| JobsError::Mail(smtp_error_text(&err, &self.config)))?;
        connection
            .message(mime)
            .await
            .map_err(|err| JobsError::Mail(smtp_error_text(&err, &self.config)))?;

        Ok(())
    }

    /// Authenticates with the configured mechanism, exactly like Go.
    ///
    /// `net/smtp.Client.Auth` does not consult the advertised `AUTH` list; the
    /// configured mechanism is always attempted. Negative replies are reported
    /// with Go's `%03d %q` format.
    async fn authenticate(&self, connection: &mut AsyncSmtpConnection) -> Result<()> {
        match self.config.auth_method {
            SmtpAuthMethod::Plain => {
                let token = base64::engine::general_purpose::STANDARD.encode(format!(
                    "\0{}\0{}",
                    self.config.username, self.config.password
                ));
                match connection
                    .command(RawCommand(format!("AUTH PLAIN {token}")))
                    .await
                {
                    Ok(response) if response.has_code(235) => Ok(()),
                    Ok(response) if response.has_code(334) => {
                        // PLAIN has already sent its sole response; Go aborts
                        // with `unexpected server challenge`.
                        abort_auth(connection).await;
                        Err(JobsError::Mail("unexpected server challenge".to_string()))
                    }
                    Ok(response) => {
                        abort_auth(connection).await;
                        Err(JobsError::Mail(response_error_text(&response)))
                    }
                    Err(err) => {
                        abort_auth(connection).await;
                        Err(JobsError::Mail(smtp_error_text(&err, &self.config)))
                    }
                }
            }
            SmtpAuthMethod::Login => {
                let mut response = match connection
                    .command(RawCommand("AUTH LOGIN".to_string()))
                    .await
                {
                    Ok(response) => response,
                    Err(err) => {
                        abort_auth(connection).await;
                        return Err(JobsError::Mail(smtp_error_text(&err, &self.config)));
                    }
                };

                let mut challenges = 0u8;
                loop {
                    if response.has_code(235) {
                        return Ok(());
                    }
                    if !response.has_code(334) {
                        abort_auth(connection).await;
                        return Err(JobsError::Mail(response_error_text(&response)));
                    }
                    if challenges >= 10 {
                        abort_auth(connection).await;
                        return Err(JobsError::Mail(
                            "Unexpected number of challenges".to_string(),
                        ));
                    }
                    challenges += 1;

                    let Some(line) = response.first_line() else {
                        // Go's smtpLoginAuth.Next returns nil for an empty
                        // challenge and net/smtp treats that as completion.
                        return Ok(());
                    };
                    let decoded = base64::engine::general_purpose::STANDARD
                        .decode(line.trim())
                        .map_err(|err| JobsError::Mail(format!("invalid base64 data: {err}")))?;
                    let challenge = String::from_utf8_lossy(&decoded).to_ascii_lowercase();

                    let reply = if challenge == "username:" {
                        base64::engine::general_purpose::STANDARD.encode(&self.config.username)
                    } else if challenge == "password:" {
                        base64::engine::general_purpose::STANDARD.encode(&self.config.password)
                    } else {
                        // Go treats an unrecognized challenge as success
                        // without sending another response.
                        return Ok(());
                    };

                    response = match connection.command(RawCommand(reply)).await {
                        Ok(response) => response,
                        Err(err) => {
                            abort_auth(connection).await;
                            return Err(JobsError::Mail(smtp_error_text(&err, &self.config)));
                        }
                    };
                }
            }
        }
    }
}

#[async_trait]
impl Mailer for SmtpMailer {
    async fn send(&self, message: &Message) -> Result<()> {
        if !self.config.enabled {
            return Err(JobsError::Mail(
                "SMTP is not enabled in the application settings".to_string(),
            ));
        }

        let mime = self.build_mime(message)?;
        let mut connection = self.connect().await?;
        let result = self.dialogue(&mut connection, &mime, message).await;
        // Go's mailyak always calls Quit after a successful or failed dialogue.
        let _ = connection.command(Quit).await;
        result
    }

    fn name(&self) -> &'static str {
        "smtp"
    }
}

/// An out-of-band AUTH continuation (`AUTH PLAIN <b64>`, LOGIN replies, `*`).
struct RawCommand(String);

impl fmt::Display for RawCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)?;
        f.write_str("\r\n")
    }
}

/// Go's `c.cmd(501, "*")` abort after a failed AUTH exchange.
async fn abort_auth(connection: &mut AsyncSmtpConnection) {
    let _ = connection.command(RawCommand("*".to_string())).await;
}

/// Formats a negative reply like Go's `net/textproto.Error`
/// (`%03d %q`, e.g. `550 "5.1.1 rejected for test"`).
fn response_error_text(response: &Response) -> String {
    let code = u16::from(response.code());
    let message = response.message().collect::<Vec<_>>().join("\n");
    format!("{code:03} {}", go_quote(&message))
}

/// Maps library errors to the wording PocketBase surfaces for the same fault.
fn smtp_error_text(error: &SmtpError, config: &SmtpConfig) -> String {
    if let Some(code) = error.status() {
        let message = error.source().map(ToString::to_string).unwrap_or_default();
        return format!("{:03} {}", u16::from(code), go_quote(&message));
    }

    if let Some(tls_error) = find_rustls_error(error) {
        return tls_error_text(tls_error, config.host.trim());
    }
    if let Some(io_error) = find_source::<std::io::Error>(error) {
        return io_error_text(io_error, config);
    }

    if let Some(source) = error.source()
        && source.to_string().contains("incomplete response")
    {
        // The peer closed the connection before sending the SMTP banner.
        return "EOF".to_string();
    }

    error.to_string()
}

/// Formats a network error, mapping TLS handshake failures embedded in
/// `io::Error`s (tokio-rustls) to Go's wording.
fn io_error_text(io_error: &std::io::Error, config: &SmtpConfig) -> String {
    if let Some(inner) = io_error.get_ref()
        && let Some(tls_error) = inner.downcast_ref::<rustls::Error>()
    {
        return tls_error_text(tls_error, config.host.trim());
    }

    // Some tokio-rustls versions stringify the rustls error into an io::Error.
    let display = io_error.to_string();
    if display.contains("UnknownIssuer") || display.contains("unknown issuer") {
        return tls_error_text(
            &rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer),
            config.host.trim(),
        );
    }
    if display.contains("InvalidContentType") {
        return tls_error_text(
            &rustls::Error::InvalidMessage(rustls::InvalidMessage::InvalidContentType),
            config.host.trim(),
        );
    }

    match io_error.kind() {
        std::io::ErrorKind::ConnectionRefused => format!(
            "dial tcp {}: connect: connection refused",
            config.host_with_port()
        ),
        std::io::ErrorKind::TimedOut => {
            format!("dial tcp {}: i/o timeout", config.host_with_port())
        }
        // Go's `net.OpError` prefixes this with the live socket pair
        // (`read tcp 127.0.0.1:53114->127.0.0.1:2525: read: connection reset
        // by peer`). The local ephemeral port changes on every connection --
        // two runs of the same Go binary print different numbers -- so only
        // the stable `<op>: <errno text>` suffix is portable. lettre's error
        // does not expose the socket, so the addresses cannot be reproduced
        // here; see docs/audit/after.md P1.3.
        std::io::ErrorKind::ConnectionReset => "read: connection reset by peer".to_string(),
        std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::BrokenPipe => "EOF".to_string(),
        _ => display,
    }
}

/// Finds a rustls error anywhere in the source chain, including the payload of
/// an `io::Error` produced by tokio-rustls.
fn find_rustls_error(error: &SmtpError) -> Option<&rustls::Error> {
    let mut current: Option<&(dyn StdError + 'static)> = Some(error);
    while let Some(source) = current {
        if let Some(found) = source.downcast_ref::<rustls::Error>() {
            return Some(found);
        }
        if let Some(io_error) = source.downcast_ref::<std::io::Error>()
            && let Some(inner) = io_error.get_ref()
            && let Some(found) = inner.downcast_ref::<rustls::Error>()
        {
            return Some(found);
        }
        current = source.source();
    }
    None
}

/// Maps TLS verification failures to the wording Go's `crypto/tls` produces.
///
/// On macOS, Go's platform verifier emits two different messages for an
/// untrusted chain (verified with Go 1.27.4, the toolchain the v0.42.3
/// oracle uses, via the same `net/smtp` + `crypto/tls` path as PocketBase):
///
/// * a self-signed leaf -> `x509: certificate signed by unknown authority`;
/// * a leaf signed by an unknown CA -> `x509: “<leaf CN>” certificate is not
///   trusted` (the Security.framework CFError description).
///
/// rustls reports both as `CertificateError::UnknownIssuer` and does not
/// expose the peer certificate on a failed handshake, so the configured host is
/// the only name available here. Recovering the leaf CN would need either a
/// second TLS handshake (an extra connection the relay can observe, which Go
/// never makes) or a patched TLS stack; neither is worth changing the SMTP
/// wire for a text-only diagnostic. The "not trusted" shape therefore matches
/// Go whenever the certificate's name is the configured host, and the HTTP
/// status/envelope match in every case.
fn tls_error_text(error: &rustls::Error, host: &str) -> String {
    match error {
        rustls::Error::InvalidCertificate(certificate) => match certificate {
            rustls::CertificateError::UnknownIssuer => format!(
                "tls: failed to verify certificate: x509: “{host}” certificate is not trusted"
            ),
            rustls::CertificateError::NotValidForName
            | rustls::CertificateError::NotValidForNameContext { .. } => format!(
                "tls: failed to verify certificate: x509: certificate is not valid for {host}"
            ),
            other => format!("tls: failed to verify certificate: x509: {other}"),
        },
        rustls::Error::InvalidMessage(rustls::InvalidMessage::InvalidContentType) => {
            "tls: first record does not look like a TLS handshake".to_string()
        }
        other => format!("tls: {other}"),
    }
}

fn find_source<'a, T: StdError + 'static>(error: &'a (dyn StdError + 'static)) -> Option<&'a T> {
    let mut current = Some(error);
    while let Some(source) = current {
        if let Some(found) = source.downcast_ref::<T>() {
            return Some(found);
        }
        current = source.source();
    }
    None
}

/// Go's `fmt %q` for the SMTP reply text (printable ASCII plus escapes).
fn go_quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for ch in value.chars() {
        match ch {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

/// `true` when the platform certificate store contains at least one root.
fn native_roots_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| !rustls_native_certs::load_native_certs().certs.is_empty())
}

fn extra_ca_file() -> Option<PathBuf> {
    std::env::var_os(SMTP_CA_FILE_ENV)
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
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
        // PocketBase normalizes legacy values to PLAIN at the settings layer.
        assert_eq!(SmtpAuthMethod::from_name("cram-md5"), SmtpAuthMethod::Plain);
        assert_eq!(SmtpAuthMethod::from_name("login"), SmtpAuthMethod::Login);
    }

    #[test]
    fn localhost_guard_matches_go_net_smtp() {
        for host in ["localhost", "127.0.0.1", "::1"] {
            assert!(is_localhost(host), "{host}");
        }
        for host in [
            "127.0.0.2",
            "0.0.0.1",
            "localhost.",
            "LOCALHOST",
            "::ffff:127.0.0.1",
            "smtp.example.com",
        ] {
            assert!(!is_localhost(host), "{host}");
        }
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
        let built = mailer.build_mime(&message).unwrap();

        let body = String::from_utf8_lossy(&built);
        assert!(body.contains("Subject: Welcome"), "{body}");
        assert!(body.contains("Message-ID:"), "{body}");
        assert!(body.contains("readme.txt"), "attachment name missing");
        assert!(body.contains("multipart/mixed"), "mixed wrapper missing");
        assert!(
            body.contains("multipart/alternative"),
            "alternative part missing"
        );
        assert!(
            body.contains("image/png") && body.contains("Content-Disposition: inline"),
            "inline attachment missing"
        );
        assert!(body.contains("Welcome to Acme"), "html part missing");
        assert!(
            !body.contains("Cc:"),
            "no Cc header when there are no cc recipients"
        );
    }

    #[test]
    fn rejects_invalid_messages_without_network() {
        let mailer = SmtpMailer::new(SmtpConfig::new("smtp.example.com", 587));

        let no_from = Message::new().with_to("user@example.com");
        assert!(mailer.build_mime(&no_from).is_err());

        let no_recipients = Message::new().with_from("support@example.com");
        assert!(mailer.build_mime(&no_recipients).is_err());

        let bad_address = Message::new()
            .with_from("support@example.com")
            .with_to("not-an-email");
        assert!(mailer.build_mime(&bad_address).is_err());

        let bad_header = Message::new()
            .with_from("support@example.com")
            .with_to("user@example.com")
            .with_header("X-Evil", "a\r\nBcc: victim@example.com");
        assert!(mailer.build_mime(&bad_header).is_err());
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

        let built = mailer.build_mime(&message).unwrap();
        let formatted = String::from_utf8_lossy(&built).to_string();
        assert!(formatted.contains("<explicit@example.com>"));
    }

    #[test]
    fn default_ehlo_name_is_localhost() {
        let mailer = SmtpMailer::new(SmtpConfig::new("smtp.example.com", 587));
        assert_eq!(mailer.client_id().to_string(), "localhost");

        let mailer = mailer.config.clone().with_local_name("relay.example.com");
        let mailer = SmtpMailer::new(mailer);
        assert_eq!(mailer.client_id().to_string(), "relay.example.com");

        let mailer =
            SmtpMailer::new(SmtpConfig::new("smtp.example.com", 587).with_local_name("   "));
        assert_eq!(mailer.client_id().to_string(), "localhost");
    }

    #[test]
    fn maps_tls_failures_to_go_wording() {
        let config = SmtpConfig::new("localhost", 587);
        let unknown_issuer = std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer),
        );
        assert_eq!(
            io_error_text(&unknown_issuer, &config),
            "tls: failed to verify certificate: x509: “localhost” certificate is not trusted"
        );

        let plaintext = std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            rustls::Error::InvalidMessage(rustls::InvalidMessage::InvalidContentType),
        );
        assert_eq!(
            io_error_text(&plaintext, &config),
            "tls: first record does not look like a TLS handshake"
        );

        let refused = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        assert_eq!(
            io_error_text(&refused, &SmtpConfig::new("127.0.0.1", 2599)),
            "dial tcp 127.0.0.1:2599: connect: connection refused"
        );
    }

    #[test]
    fn formats_negative_replies_like_go() {
        use lettre::transport::smtp::response::{Category, Code, Detail, Severity};
        let response = Response::new(
            Code::new(
                Severity::PermanentNegativeCompletion,
                Category::MailSystem,
                Detail::Zero,
            ),
            vec!["5.1.1 rejected for test".to_string()],
        );
        assert_eq!(
            response_error_text(&response),
            "550 \"5.1.1 rejected for test\""
        );
    }
}
