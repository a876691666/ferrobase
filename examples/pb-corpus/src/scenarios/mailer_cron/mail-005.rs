// id: mail-005
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// go: `app.OnMailerRecordPasswordResetSend(CollectionNameSuperusers)` forbids a
//     reset token mail for the installer placeholder account: when
//     `e.Record.Email() == DefaultInstallerEmail` it returns an error, otherwise
//     it calls `e.Next()`. The hook is tagged with the `_superusers` collection.
//     Forward mapping: same hook slot ->
//     `hooks.on_mailer_record_password_reset_send.bind_tagged("_superusers",
//     priority, ..)`, `e.Record.Email()` -> `event.record.get_str("email")`,
//     `DefaultInstallerEmail` -> `ferrobase_core::DEFAULT_INSTALLER_EMAIL`.
//
// PocketBase still answers the HTTP request, because the reset endpoint fires
// the mail in the background. Ferrobase delivers it synchronously but keeps the
// response contract: the endpoint answers `204` and the failure is logged. The
// assertion is therefore split in two: the installer attempt fires the flow
// hook once and never reaches the transport, while a real account's attempt
// passes through the same hook and produces a real transport send of the
// rendered reset mail.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::hooks::hook_error;
use ferrobase_core::{Error, MailerRecordEvent};
use ferrobase_testkit::TestApp;
use serde_json::json;

use crate::scenarios::mailer_cron::install_memory_mailer;
use crate::{boot_with_app, post_json};

/// Inserts an `_superusers` row with a bare (never used) password hash.
///
/// The reset flow only needs a loadable record: the mail is rendered from the
/// record map before any credential is checked.
async fn seed_reset_target(app: &TestApp, id: &str, email: &str) {
    let sql = format!(
        "INSERT INTO `_superusers`
            (`id`, `password`, `tokenKey`, `email`, `emailVisibility`, `verified`, `created`, `updated`)
         VALUES ('{id}', '', 'tokenkey_{id}', '{email}', 0, 1,
                 '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')"
    );
    app.app()
        .db()
        .with_write(move |connection| {
            connection.execute(&sql, [])?;
            Ok(())
        })
        .await
        .expect("seed the superuser record");
}

/// Forbids the reset mail for the installer placeholder account.
///
/// Stateful: the scenario asserts how often the flow hook fired, so the handler
/// owns the counter.
struct InstallerResetGuardHook {
    calls: Arc<AtomicUsize>,
}

#[ferrobase_hook_derive::hook(
    module = "mailer_cron_mail_005",
    MailerRecordPasswordResetSend,
    tags = ["_superusers"]
)]
impl Hook<MailerRecordEvent> for InstallerResetGuardHook {
    async fn call(&self, ctx: &mut Ctx<'_, MailerRecordEvent>) -> Result<(), Error> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if ctx.event().record.get_str("email") == ferrobase_core::DEFAULT_INSTALLER_EMAIL {
            return Err(hook_error(
                "cannot reset the password for the installer superuser",
            ));
        }
        ctx.next().await
    }
}

#[tokio::test]
async fn mail_005() {
    let flow_calls = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&flow_calls);

    let app = boot_with_app(move |app| {
        installer_reset_guard_hook_with_instance_mailer_record_password_reset_send(
            app.hooks_mut(),
            InstallerResetGuardHook { calls },
        );
    })
    .await;
    let mailer = install_memory_mailer(app.app());

    seed_reset_target(
        &app,
        "su_installer",
        ferrobase_core::DEFAULT_INSTALLER_EMAIL,
    )
    .await;
    seed_reset_target(&app, "su_real", "real-superuser@example.com").await;

    // The installer account never receives a reset mail.
    let reply = post_json(
        &app,
        "/api/collections/_superusers/request-password-reset",
        json!({ "email": ferrobase_core::DEFAULT_INSTALLER_EMAIL }),
    )
    .await;
    assert_eq!(
        reply.status,
        204,
        "the reset endpoint keeps its 204 contract: {}",
        reply.text()
    );
    assert!(reply.body.is_empty(), "204 carries no body");
    assert_eq!(
        flow_calls.load(Ordering::SeqCst),
        1,
        "the record hook fires once for the installer account"
    );
    assert_eq!(
        mailer.count(),
        0,
        "a hook error aborts the send before the transport"
    );

    // A real account passes through the same hook and the mail is transported.
    let reply = post_json(
        &app,
        "/api/collections/_superusers/request-password-reset",
        json!({ "email": "real-superuser@example.com" }),
    )
    .await;
    assert_eq!(reply.status, 204, "response: {}", reply.text());
    assert_eq!(flow_calls.load(Ordering::SeqCst), 2);

    let sent = mailer.sent();
    assert_eq!(sent.len(), 1, "one reset mail for the real account");
    assert_eq!(sent[0].to.len(), 1);
    assert_eq!(sent[0].to[0].address, "real-superuser@example.com");
    assert!(
        sent[0].subject.to_lowercase().contains("password"),
        "the rendered reset subject: {}",
        sent[0].subject
    );
    assert!(
        !sent[0].html.is_empty(),
        "the reset template produced a body"
    );
}
