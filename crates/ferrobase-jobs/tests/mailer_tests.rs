//! Mailer tests: object-safe transports, message building, settings parsing
//! and the in-memory mailer. No test opens a network connection.

use ferrobase_jobs::JobsError;
use ferrobase_jobs::mailer::{
    Attachment, MailAddress, Mailer, MemoryMailer, Message, SmtpAuthMethod, SmtpConfig, SmtpMailer,
    html_to_text,
};

fn sample_message() -> Message {
    Message::new()
        .with_from(("Support", "support@example.com"))
        .with_to(("User", "user@example.com"))
        .with_subject("Welcome")
        .with_html("<p>Hello <b>there</b></p>")
}

#[tokio::test]
async fn mailer_trait_is_object_safe_and_records_messages() {
    let transport: Box<dyn Mailer> = Box::new(MemoryMailer::new());

    transport.send(&sample_message()).await.unwrap();
    transport
        .send(&sample_message().with_subject("Second"))
        .await
        .unwrap();

    assert_eq!(transport.name(), "memory");
}

#[tokio::test]
async fn memory_mailer_captures_and_can_fail() {
    let mailer = MemoryMailer::new();
    assert!(mailer.is_empty());

    mailer.send(&sample_message()).await.unwrap();
    let captured = mailer.last().unwrap();
    assert_eq!(captured.subject, "Welcome");
    assert_eq!(captured.to[0].name, "User");
    assert_eq!(captured.to[0].address, "user@example.com");
    assert_eq!(captured.from.name, "Support");
    assert_eq!(mailer.count(), 1);

    // Validation happens before capture.
    let invalid = Message::new().with_to("user@example.com");
    assert!(matches!(
        mailer.send(&invalid).await,
        Err(JobsError::Mail(_))
    ));

    // Transport failures are surfaced, not swallowed.
    mailer.fail_with("connection refused");
    let err = mailer.send(&sample_message()).await.unwrap_err();
    assert_eq!(err.kind(), "mail");
    assert_eq!(mailer.count(), 1);

    mailer.clear_failure();
    mailer.clear();
    assert!(mailer.is_empty());
}

#[test]
fn smtp_settings_parse_like_pocketbase() {
    let config = SmtpConfig::from_settings_json(&serde_json::json!({
        "enabled": true,
        "host": "smtp.example.com",
        "port": 465,
        "username": "user",
        "password": "pass",
        "tls": true,
        "authMethod": "LOGIN",
        "localName": "acme.test"
    }))
    .unwrap();

    assert!(config.enabled);
    assert_eq!(config.host_with_port(), "smtp.example.com:465");
    assert_eq!(config.auth_method, SmtpAuthMethod::Login);
    assert_eq!(config.local_name.as_deref(), Some("acme.test"));
    assert!(config.has_credentials());

    // PocketBase defaults (settings_model.go newDefaultSettings).
    let defaults = SmtpConfig::default();
    assert!(!defaults.enabled);
    assert_eq!(defaults.host, "smtp.example.com");
    assert_eq!(defaults.port, 587);
    assert!(!defaults.tls);
    assert_eq!(defaults.auth_method, SmtpAuthMethod::Plain);

    // IPv6 hosts are bracketed like net.JoinHostPort.
    assert_eq!(SmtpConfig::new("::1", 25).host_with_port(), "[::1]:25");
}

#[test]
fn smtp_mailer_builds_messages_without_connecting() {
    let mailer = SmtpMailer::from_settings_json(&serde_json::json!({
        "enabled": true,
        "host": "smtp.invalid",
        "port": 587
    }))
    .unwrap();

    let message = sample_message()
        .with_cc("cc@example.com")
        .with_bcc("bcc@example.com")
        .with_attachment(
            Attachment::new("invoice.txt", b"total: 10".to_vec()).with_content_type("text/plain"),
        );

    let built = mailer.build_mime(&message).unwrap();
    let formatted = String::from_utf8(built).unwrap();

    assert!(formatted.contains("Subject: Welcome"));
    assert!(formatted.contains("hello@example.com") || formatted.contains("support@example.com"));
    assert!(formatted.contains("invoice.txt"));
    assert!(formatted.contains("text/plain"));
    assert!(formatted.contains("Message-ID:"));
    // Bcc must not be written into the encoded headers.
    assert!(!formatted.contains("bcc@example.com"));
    assert!(!formatted.contains("Bcc:"));
}

#[tokio::test]
async fn smtp_send_refuses_when_disabled() {
    let mailer = SmtpMailer::new(SmtpConfig::new("smtp.invalid", 587));
    assert!(!mailer.is_enabled());

    let err = mailer.send(&sample_message()).await.unwrap_err();
    assert!(matches!(err, JobsError::Mail(_)));
    assert!(err.to_string().contains("not enabled"));
}

#[test]
fn addresses_and_html_helpers() {
    let parsed = MailAddress::parse("Support Team <support@example.com>").unwrap();
    assert_eq!(parsed.name, "Support Team");
    assert_eq!(parsed.domain(), Some("example.com"));
    assert_eq!(parsed.rfc5322(), "Support Team <support@example.com>");

    assert_eq!(html_to_text("<p>a</p><p>b</p>"), "a\nb");
    assert_eq!(
        html_to_text("<b>bold</b> &amp; <i>italic</i>"),
        "bold & italic"
    );
}

#[test]
fn html_to_text_matches_go_template_output() {
    // PocketBase's html2Text keeps one trailing space before every block
    // line break and two after a block-level link (the space before `</p>`
    // plus the newline separator that follows it).
    let html = "\n<!DOCTYPE html>\n<html>\n<body>\n    <p>Hello,</p>\n<p>Click the button.</p>\n<p>\n  <a class=\"btn\" href=\"https://example.com/x\">Verify</a>\n</p>\n<p><i>Ignore this.</i></p>\n<p>\n  Thanks,<br/>\n  Acme team\n</p>\n</body>\n</html>\n";
    assert_eq!(
        html_to_text(html),
        "Hello, \nClick the button. \n[Verify](https://example.com/x)  \nIgnore this. \nThanks,\nAcme team"
    );
}

/// A server that accepts, sends the banner and then closes with the client's
/// `EHLO` bytes still unread makes the kernel answer with a RST.
///
/// Go's `net` package surfaces this as
/// `read tcp <local>-><remote>: read: connection reset by peer`: the socket
/// addresses are per-connection (they even change between two runs of the same
/// Go binary), so only the stable `read: connection reset by peer` suffix is
/// portable. Pin that suffix here.
#[tokio::test]
async fn smtp_connection_reset_reports_go_stable_suffix() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut stream, _) = listener.accept().await.unwrap();
        stream.write_all(b"220 mock ESMTP\r\n").await.unwrap();
        // Wait until the client starts EHLO, read only its first byte and close
        // with the rest still unread: the kernel answers with RST (instead of a
        // clean FIN) because the receive buffer is not empty.
        let mut first = [0u8; 1];
        let _ = stream.read(&mut first).await;
        drop(stream);
    });

    let mut config = SmtpConfig::new("127.0.0.1", port);
    config.enabled = true;
    let mailer = SmtpMailer::new(config);
    let error = mailer.send(&sample_message()).await.unwrap_err();
    assert_eq!(error.kind(), "mail");
    match error {
        JobsError::Mail(message) => assert_eq!(message, "read: connection reset by peer"),
        other => panic!("unexpected error: {other:?}"),
    }
    let _ = server.await;
}
