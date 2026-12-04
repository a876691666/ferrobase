// id: mail-002
// source: spinspire/pocketbase-sveltekit-starter https://github.com/spinspire/pocketbase-sveltekit-starter/blob/66f6dee6a22f5a604e5376848ea0f5408be1a344/pb/hooks/email.go#L86-L98 (MIT, 66f6dee6a22f5a604e5376848ea0f5408be1a344)
// go: a custom route builds a `mailer.Message` from `app.Settings().Meta`
//     (`From.Address = Meta.SenderAddress`, `From.Name = params["from"]`),
//     the submitted `to`/`subject` and a rendered HTML body, then calls
//     `app.NewMailClient().Send(&message)`.
//     Forward mapping: `NewMailClient().Send` -> `App::send_mail`; the settings
//     sender fields are `settings.meta.sender_address`/`sender_name`.
//
// The scenario builds the same `ferrobase_jobs::mailer::Message` and sends it
// through `App::send_mail`, the single production send path. A real
// `MemoryMailer` is installed as the transport, so the assertions are on the
// message the mail client actually received.

use ferrobase_jobs::mailer::Message;

use crate::boot;
use crate::scenarios::mailer_cron::install_memory_mailer;

#[tokio::test]
async fn mail_002() {
    let app = boot().await;
    let mailer = install_memory_mailer(app.app());

    let meta = app.app().settings().meta.clone();
    let from_name = "SvelteKit Support";
    let message = Message::new()
        .with_from((from_name, meta.sender_address.as_str()))
        .with_to("user@example.com")
        .with_subject("Welcome")
        .with_html("<p>Hello from the extension</p>");

    app.app()
        .send_mail(message)
        .await
        .expect("send_mail drives the OnMailerSend chain and the transport");

    let sent = mailer.sent();
    assert_eq!(sent.len(), 1, "exactly one transport send");
    assert_eq!(
        sent[0].from.address, meta.sender_address,
        "From.Address comes from Settings().Meta.SenderAddress"
    );
    assert_eq!(sent[0].from.name, from_name, "From.Name is the route param");
    assert_eq!(sent[0].to.len(), 1);
    assert_eq!(sent[0].to[0].address, "user@example.com");
    assert_eq!(sent[0].subject, "Welcome");
    assert_eq!(sent[0].html, "<p>Hello from the extension</p>");
}
