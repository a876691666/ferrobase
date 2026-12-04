// id: spec-platform-mailer-002
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/tools/mailer/mailer.go#L13-L13
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: tools/mailer/mailer.go:13
// go: `type Message struct` is the transport-neutral mail model: `From`, `To`,
//     `Cc`, `Bcc`, `Subject`, `HTML`, `Text`, arbitrary `Headers`,
//     `Attachments` and `InlineAttachments`. The SMTP transport serializes it as
//     `multipart/mixed` → `multipart/alternative` with a quoted-printable
//     `text/plain` part derived from the HTML when no text body was set
//     (mailyak/html2Text), and validation rejects a message without recipients.
//     Forward mapping: `Message` -> `ferrobase_jobs::mailer::Message`,
//     `Message.Attachments` -> `Attachment`, mailyak serialization ->
//     `SmtpMailer::build_mime`.
//
// Design intent: extensions build messages by hand (notification mails, relay
// forwards) and expect the wire format PocketBase produces. The scenario pins
// the four properties those extensions rely on — the multipart nesting with a
// derived plain-text alternative, the attachment part, a custom header, and the
// rejection of a message without recipients — without opening a socket, because
// the serialization is the observable contract here.

use ferrobase_jobs::mailer::{Attachment, Message, SmtpConfig, SmtpMailer};

#[tokio::test]
async fn spec_platform_mailer_002() {
    let mailer = SmtpMailer::new(SmtpConfig::new("smtp.example.com", 587));

    let message = Message::new()
        .with_from(("Corpus Support", "support@example.com"))
        .with_to(("User", "user@example.com"))
        .with_subject("Welcome")
        .with_html("<p>Hello world</p>")
        .with_header("X-Campaign", "welcome-2026")
        .with_attachment(
            Attachment::new("readme.txt", "hello from the corpus").with_content_type("text/plain"),
        );

    // HTML-only bodies still get a derived plain-text part (`html2Text`).
    assert_eq!(message.plain_text_body(), "Hello world");

    let mime = mailer
        .build_mime(&message)
        .expect("a valid message serializes");
    let wire = String::from_utf8_lossy(&mime);

    assert!(
        wire.contains("multipart/mixed"),
        "attachments wrap the body in multipart/mixed: {wire}"
    );
    assert!(
        wire.contains("multipart/alternative"),
        "the body is a multipart/alternative container: {wire}"
    );
    assert!(
        wire.contains("text/plain") && wire.contains("text/html"),
        "both alternatives are present: {wire}"
    );
    assert!(
        wire.contains("Hello world"),
        "the HTML-only body produced a plain-text alternative: {wire}"
    );
    assert!(
        wire.contains("X-Campaign: welcome-2026"),
        "custom headers are written verbatim: {wire}"
    );
    assert!(
        wire.contains("readme.txt"),
        "the attachment part carries its file name: {wire}"
    );
    assert!(
        wire.contains("Content-Transfer-Encoding: base64")
            && wire.contains("aGVsbG8gZnJvbSB0aGUgY29ycHVz"),
        "the attachment content is base64 encoded (`hello from the corpus`): {wire}"
    );
    assert!(
        wire.contains("Content-Disposition"),
        "the attachment is a MIME part: {wire}"
    );
    assert!(
        wire.contains("Subject: Welcome"),
        "the subject header is written: {wire}"
    );
    assert!(wire.contains("To: "), "the To header is written");

    // PocketBase's `NewMessage` validation: at least one recipient.
    let no_recipients = Message::new().with_from("support@example.com");
    assert!(
        mailer.build_mime(&no_recipients).is_err(),
        "a message without recipients is rejected before any I/O"
    );

    // An explicit plain-text body wins over the derived one.
    let explicit = Message::new()
        .with_from("support@example.com")
        .with_to("user@example.com")
        .with_html("<p>html version</p>")
        .with_text("text version");
    assert_eq!(explicit.plain_text_body(), "text version");
    let explicit_mime = mailer.build_mime(&explicit).expect("serializes");
    let wire = String::from_utf8_lossy(&explicit_mime);
    assert!(wire.contains("text version"));
    assert!(wire.contains("html version"));
}
