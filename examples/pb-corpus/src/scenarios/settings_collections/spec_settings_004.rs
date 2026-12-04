// id: spec-platform-settings-004
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/settings.go#L100-L100
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/settings.go:100
// go: `POST /api/settings/test/email` binds `{email, template, collection?}`,
//     renders the collection's template with the synthetic `__pb_test_*__`
//     record and sends it through the configured mail transport. Success is
//     `204`; an invalid template / address is `400` with the field under
//     `data`; a transport failure is `400` with the raw error appended to
//     `Failed to send the test email. Raw error: \n...`.
//
// Design intent: the "send test email" button is how an operator validates an
// SMTP configuration before saving it. The scenario pins the whole contract:
// the accepted send, the two validation envelopes and the raw transport error
// text an operator copies into a support ticket.

use std::sync::Arc;

use ferrobase_jobs::mailer::MemoryMailer;
use serde_json::json;

use super::Corpus;

#[tokio::test]
async fn spec_platform_settings_004() {
    let corpus = Corpus::boot(|_| {}).await;

    // Guest: the endpoint is superuser-only.
    let reply = crate::post_json(
        &corpus.app,
        "/api/settings/test/email",
        json!({"email": "user@example.com", "template": "verification"}),
    )
    .await;
    assert_eq!(reply.status, 401, "guest test email: {}", reply.text());

    // A memory transport makes the accepted send observable in-process.
    let memory = Arc::new(MemoryMailer::new());
    corpus.app.app().set_mailer_override(memory.clone());

    let reply = corpus
        .post(
            "/api/settings/test/email",
            json!({"email": "user@example.com", "template": "verification"}),
        )
        .await;
    assert_eq!(reply.status, 204, "accepted test email: {}", reply.text());
    assert!(reply.body.is_empty(), "204 carries no body");
    assert_eq!(memory.count(), 1, "one message was rendered and sent");
    let message = memory.last().expect("the captured message");
    assert_eq!(message.from.address, "support@example.com");
    assert!(
        message.to.iter().any(|to| to.address == "user@example.com"),
        "the requested address is the recipient: {message:?}"
    );
    assert!(
        !message.subject.is_empty() && !message.html.is_empty(),
        "the collection template rendered a real message: {message:?}"
    );

    // Unknown template: `validation_in_invalid` under `data.template`.
    let reply = corpus
        .post(
            "/api/settings/test/email",
            json!({"email": "user@example.com", "template": "nope"}),
        )
        .await;
    assert_eq!(reply.status, 400, "invalid template: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["message"], "Failed to send the test email.", "{body}");
    assert_eq!(
        body["data"]["template"],
        json!({"code": "validation_in_invalid", "message": "Must be a valid value."}),
        "{body}"
    );
    assert_eq!(memory.count(), 1, "a rejected template sends nothing");

    // Invalid address: `validation_is_email` under `data.email`.
    let reply = corpus
        .post(
            "/api/settings/test/email",
            json!({"email": "not-an-address", "template": "verification"}),
        )
        .await;
    assert_eq!(reply.status, 400, "invalid email: {}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["data"]["email"],
        json!({
            "code": "validation_is_email",
            "message": "Must be a valid email address.",
        }),
        "{body}"
    );
    assert_eq!(memory.count(), 1);

    // A transport failure keeps Go's raw-error suffix. Point SMTP at a port
    // that was just released, so the dial is refused immediately.
    let probe = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the closed SMTP probe");
    let closed_port = probe.local_addr().expect("probe address").port();
    drop(probe);
    corpus.app.app().clear_mailer_override();
    let reply = corpus
        .patch(
            "/api/settings",
            json!({
                "smtp": {
                    "enabled": true,
                    "host": "127.0.0.1",
                    "port": closed_port,
                    "tls": false,
                }
            }),
        )
        .await;
    assert_eq!(reply.status, 200, "SMTP settings PATCH: {}", reply.text());

    let reply = corpus
        .post(
            "/api/settings/test/email",
            json!({"email": "user@example.com", "template": "verification"}),
        )
        .await;
    assert_eq!(reply.status, 400, "SMTP down: {}", reply.text());
    let body = reply.json();
    let message = body["message"].as_str().expect("the error message");
    assert!(
        message.starts_with("Failed to send the test email. Raw error:"),
        "Go appends the raw transport error verbatim: {body}"
    );
    assert_eq!(body["data"], json!({}), "{body}");
    assert_eq!(memory.count(), 1, "the failed send never reached memory");
}
