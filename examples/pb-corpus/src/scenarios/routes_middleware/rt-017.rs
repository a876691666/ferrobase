//! rt-017 — a superuser-only mail route (pockethost).
//!
//! source: pockethost/pockethost
//!         https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/cmd/pockethost/mothership_mail.go#L21-L61
//!         (MIT, f23384696449805a966f1d8c9761d131934c296a)
//! go: `POST /api/mail` is bound with `apis.RequireSuperuserAuth()`; the handler
//!     binds `{to, subject, body}` (`re.BindBody`), builds a `mailer.Message`
//!     from `re.App.Settings().Meta` (sender address/name, `To`, `Subject`,
//!     `HTML`), sends it through `re.App.NewMailClient().Send(msg)` and answers
//!     `{"status": "ok"}`.
//!
//! Mapping: the route is `RouteTable::post("/api/mail")` with
//! `RouteAuth::Superuser`; `re.BindBody` is `RouteContext::json`; the message is
//! a real `ferrobase_jobs::mailer::Message` built from the app's settings meta
//! and sent through `App::send_mail`. The scenario installs a `MemoryMailer` as
//! the app transport, so the captured message is the actual one the extension
//! would hand to SMTP (From header, recipient, subject, HTML) and unauthorized
//! requests provably send nothing. (The Go `TEST_EMAIL` BCC branch is not
//! exercised; it depends on a process env var.)

use ferrobase_jobs::mailer::{MailAddress, MemoryMailer, Message};

use super::*;

async fn send_mail(mut context: RouteContext) -> Result<Response, ApiError> {
    // `var body MailRequest; re.BindBody(&body)` — a malformed body is the 400
    // load envelope before any mail work happens.
    let body: Value = context.json().await?;
    let meta = context.app().settings().meta.clone();
    let to = body.get("to").and_then(Value::as_str).unwrap_or_default();
    let subject = body
        .get("subject")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let html = body.get("body").and_then(Value::as_str).unwrap_or_default();

    // `msg := &mailer.Message{From: meta.Sender*, To: body.To, Subject: ...}`
    let message = Message::new()
        .with_from(MailAddress::with_name(
            meta.sender_name,
            meta.sender_address,
        ))
        .with_to(to)
        .with_subject(subject)
        .with_html(html);

    // `re.App.NewMailClient().Send(msg)`
    context
        .app()
        .send_mail(message)
        .await
        .map_err(|_| ApiError::internal("Failed to send the mail."))?;

    Ok(Response::json(json!({ "status": "ok" })))
}

// id: rt-017
#[tokio::test]
async fn rt_017_superuser_only_mail_route() {
    let mut test = RouteTest::boot().await;
    create_auth_collection(test.test_app(), "accounts").await;
    seed_auth_user(
        test.test_app(),
        "accounts",
        "usr_rt017",
        "rt017@corpus.local",
    )
    .await;
    seed_superuser(test.test_app()).await;

    // Capture the real send instead of opening an SMTP connection.
    let mailer = Arc::new(MemoryMailer::new());
    test.app().set_mailer_override(mailer.clone());

    test.start(|table| {
        table
            .post("/api/mail", send_mail)
            .with_auth(RouteAuth::Superuser);
    })
    .await;

    let mail = json!({
        "to": "user@example.com",
        "subject": "hello from corpus",
        "body": "<p>hi</p>",
    });

    // `apis.RequireSuperuserAuth()`: guests are 401, records are 403, and
    // neither path reaches the mailer.
    let reply = test.post_json("/api/mail", mail.clone()).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        reply.json()["message"],
        "The request requires valid record authorization token."
    );

    let token = test
        .login("accounts", "rt017@corpus.local", CORPUS_PASSWORD)
        .await;
    let reply = test.post_json_as("/api/mail", mail.clone(), &token).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.json()["message"],
        "The authorized record is not allowed to perform this action."
    );
    assert_eq!(mailer.count(), 0, "rejected requests must not send mail");

    // The superuser reaches the handler and the real message is sent.
    let superuser = test
        .login("_superusers", SUPERUSER_EMAIL, CORPUS_PASSWORD)
        .await;
    let reply = test.post_json_as("/api/mail", mail, &superuser).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json(), json!({ "status": "ok" }));

    assert_eq!(mailer.count(), 1);
    let sent = mailer.last().expect("the route sent exactly one message");
    // Built from `re.App.Settings().Meta`, so the default sender is used.
    assert_eq!(sent.from.rfc5322(), "Support <support@example.com>");
    assert_eq!(sent.to.len(), 1);
    assert_eq!(sent.to[0].address, "user@example.com");
    assert_eq!(sent.subject, "hello from corpus");
    assert_eq!(sent.html, "<p>hi</p>");
    // No BCC/extra headers were added for this request.
    assert!(sent.headers.is_empty(), "headers: {:?}", sent.headers);
    assert!(sent.bcc.is_empty());

    // `BindBody` failure uses PocketBase's loading envelope and sends nothing.
    let auth_header = format!("Bearer {superuser}");
    let reply = test
        .send_raw(
            Method::POST,
            "/api/mail",
            b"not json".to_vec(),
            &[
                ("content-type", "application/json"),
                ("authorization", auth_header.as_str()),
            ],
        )
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.json(),
        json!({
            "status": 400,
            "message": "An error occurred while loading the submitted data.",
            "data": {},
        })
    );
    assert_eq!(mailer.count(), 1, "a bind failure sends no mail");

    test.shutdown().await;
}
