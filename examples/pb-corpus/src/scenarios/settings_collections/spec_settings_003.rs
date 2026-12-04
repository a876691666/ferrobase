// id: spec-platform-settings-003
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/core/settings_model.go#L356-L356
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: core/settings_model.go:356
// go: `Settings.SMTP` (host, port, username, password, authMethod
//     PLAIN|LOGIN, TLS, localName) feeds `App.NewMailClient`: when `enabled`
//     the mailer is `tools/mailer.SMTPClient`, otherwise PocketBase falls back
//     to the local `sendmail` transport. The SMTP transport negotiates EHLO,
//     AUTH (only when a username is set), MAIL FROM/RCPT TO and DATA.
//
// Design intent: a deployment points the settings at a relay and expects every
// outgoing message (verification, password reset, alerts) to use it. The
// scenario swaps the transport by settings alone: first a real loopback ESMTP
// peer records the `EHLO`/`AUTH LOGIN`/`MAIL FROM` conversation; then disabling
// SMTP plus an in-memory override shows the same send path no longer opens a
// socket.

use std::sync::Arc;

use ferrobase_jobs::mailer::MemoryMailer;
use serde_json::json;

use super::Corpus;
use super::spec_settings_support::RecordingSmtp;

#[tokio::test]
async fn spec_platform_settings_003() {
    let corpus = Corpus::boot(|_| {}).await;
    corpus.app.app().clear_mailer_override();

    // A loopback ESMTP peer, so a successful send is observable on the wire.
    let smtp = RecordingSmtp::start(true).await;
    let reply = corpus
        .patch(
            "/api/settings",
            json!({
                "smtp": {
                    "enabled": true,
                    "host": "127.0.0.1",
                    "port": smtp.port(),
                    "username": "user@test.local",
                    "password": "secret",
                    "authMethod": "LOGIN",
                    "tls": false,
                }
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "SMTP settings PATCH: {}", reply.text());
    assert_eq!(reply.json()["smtp"]["enabled"], true);

    // A verification test mail is delivered through the configured transport.
    let reply = corpus
        .post(
            "/api/settings/test/email",
            json!({"email": "user@example.com", "template": "verification"}),
        )
        .await;
    assert_eq!(reply.status, 204, "test email: {}", reply.text());

    let events = smtp.finish().await;
    assert_eq!(
        events.first().map(String::as_str),
        Some("EHLO localhost"),
        "the transport negotiates EHLO with the default local name: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| event == "AUTH LOGIN" || event.starts_with("AUTH LOGIN ")),
        "the LOGIN auth method is used when credentials are set: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| event.starts_with("MAIL FROM:<support@example.com>")),
        "the envelope sender comes from meta.senderAddress: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| event.starts_with("RCPT TO:<user@example.com>")),
        "the recipient is the requested test address: {events:?}"
    );
    assert!(
        events.iter().any(|event| event == "DATA"),
        "the message body is transferred: {events:?}"
    );

    // Disabling SMTP falls back to the (in-memory) local transport: the same
    // send path delivers the message without dialing the peer.
    let memory = Arc::new(MemoryMailer::new());
    corpus.app.app().set_mailer_override(memory.clone());
    let reply = corpus
        .patch("/api/settings", json!({"smtp": {"enabled": false}}))
        .await;
    assert_eq!(reply.status, 200, "SMTP disable PATCH: {}", reply.text());
    assert_eq!(reply.json()["smtp"]["enabled"], false);

    let reply = corpus
        .post(
            "/api/settings/test/email",
            json!({"email": "user@example.com", "template": "otp"}),
        )
        .await;
    assert_eq!(reply.status, 204, "memory test email: {}", reply.text());
    assert_eq!(
        memory.count(),
        1,
        "the memory transport captured one message"
    );
    let message = memory.last().expect("the captured message");
    assert_eq!(
        message.from.address, "support@example.com",
        "meta.senderAddress is the default From: {message:?}"
    );
    assert!(
        message.to.iter().any(|to| to.address == "user@example.com"),
        "the message is addressed to the requested test address: {message:?}"
    );
}
