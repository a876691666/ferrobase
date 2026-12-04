// id: mail-013
// source: pocketonehq/pocketone https://github.com/pocketonehq/pocketone/blob/66e478fac0cc847d05b7ba9c0d5144f033e88096/ext/contracts/mail/fallback/v1/fallback.go#L39-L61 (MIT, 66e478fac0cc847d05b7ba9c0d5144f033e88096)
// go: `Bind(app)` is idempotent: it checks `app.Store().Has(boundKey)`, returns
//     on a second call, otherwise sets the key and binds a last-priority
//     `OnMailerSend` handler. The handler lets the app's own SMTP win when it is
//     enabled, otherwise offers the message to every registered provider and
//     returns without `e.Next()` once a provider took it (so `sendmail` never
//     runs too).
//     Forward mapping: `app.Store().Has/Set` -> `App::store().has/set`,
//     `Priority: 1 << 30` -> `bind_tagged("mailer", 1 << 30, ..)`, the provider
//     list -> an app-owned registry the scenario drives.
//
// The scenario calls `Bind` twice on a manually bootstrapped app (the store
// guard needs `&App` next to `&mut AppHooks`, which only the pre-bootstrap
// window offers) and asserts against the real `MemoryMailer` transport:
//   * the second call binds nothing (exactly one fallback handler),
//   * no provider -> the chain continues to the transport (one send),
//   * a provider takes the message -> the transport sees nothing,
//   * SMTP enabled -> the app's own transport wins even with a provider.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{App, Config, Error, MailerEvent};
use ferrobase_jobs::mailer::Message;

use ferrobase_testkit::TempDir;

use crate::scenarios::mailer_cron::install_memory_mailer;

/// PocketBase's `boundKey`: the store key that makes `Bind` once-per-app.
const BOUND_KEY: &str = "__mail.fallback/v1";

/// Provider registry driven by the scenario (the extension's `Contract.All`).
type Providers = Arc<Mutex<Vec<String>>>;

/// The last-priority fallback: it offers the message to the provider registry.
///
/// Stateful: the registry and the take-over counter are the scenario's.
struct MailFallbackHook {
    providers: Providers,
    taken: Arc<AtomicUsize>,
}

#[ferrobase_hook_derive::hook(
    module = "mailer_cron_mail_013",
    MailerSend,
    tags = ["mailer"],
    priority = 1073741824
)]
impl Hook<MailerEvent> for MailFallbackHook {
    async fn call(&self, ctx: &mut Ctx<'_, MailerEvent>) -> Result<(), Error> {
        let smtp_enabled = ctx
            .event()
            .app()
            .is_some_and(|app| app.settings().smtp.enabled);
        if smtp_enabled {
            // The app's own SMTP wins.
            return ctx.next().await;
        }
        let provider_available = !self.providers.lock().expect("provider registry").is_empty();
        if !provider_available {
            return ctx.next().await;
        }
        self.taken.fetch_add(1, Ordering::SeqCst);
        // A provider took the message: never call `next()`, otherwise `sendmail`
        // would run too.
        Ok(())
    }
}

/// The extension's `Bind(app)`.
fn bind_fallback(app: &mut App, providers: &Providers, taken: &Arc<AtomicUsize>) {
    if app.store().has(BOUND_KEY) {
        return;
    }
    app.store().set(BOUND_KEY, Duration::from_secs(60 * 60));

    mail_fallback_hook_with_instance_mailer_send(
        app.hooks_mut(),
        MailFallbackHook {
            providers: Arc::clone(providers),
            taken: Arc::clone(taken),
        },
    );
}

#[tokio::test]
async fn mail_013() {
    let temp = TempDir::new("pb-corpus-mail-013").expect("create the temporary directory");
    let config = Config::new(
        temp.path().join("pb_data"),
        "127.0.0.1:0".parse().expect("loopback address"),
        true,
    )
    .with_public_dir(temp.path().join("pb_public"));
    let mut app = App::new(config);

    let providers: Providers = Arc::default();
    let taken = Arc::new(AtomicUsize::new(0));

    // `Bind` twice: the second call must be a no-op.
    bind_fallback(&mut app, &providers, &taken);
    bind_fallback(&mut app, &providers, &taken);

    app.bootstrap().await.expect("bootstrap the app");
    let app = Arc::new(app);
    app.install_self_handle(&app);
    let mailer = install_memory_mailer(&app);

    assert!(
        app.store().has(BOUND_KEY),
        "the once guard key survives bootstrap"
    );
    assert_eq!(
        app.hooks().on_mailer_send.len(),
        1,
        "the fallback bound exactly one handler for the app"
    );

    // No provider: the fallback delegates to the app's default send.
    app.send_mail(
        Message::new()
            .with_from(("Acme", "support@example.com"))
            .with_to("user@example.com")
            .with_subject("no provider"),
    )
    .await
    .expect("send");
    assert_eq!(taken.load(Ordering::SeqCst), 0);
    assert_eq!(mailer.count(), 1, "the transport received the message");

    // A provider takes the message: the transport never runs.
    providers
        .lock()
        .expect("provider registry")
        .push("provider-a".to_owned());
    app.send_mail(
        Message::new()
            .with_from(("Acme", "support@example.com"))
            .with_to("user@example.com")
            .with_subject("provider"),
    )
    .await
    .expect("send");
    assert_eq!(taken.load(Ordering::SeqCst), 1);
    assert_eq!(
        mailer.count(),
        1,
        "a taken message never reaches the default transport"
    );

    // SMTP enabled: the app's own transport wins even with a provider bound.
    let mut settings = app.settings().as_ref().clone();
    settings.smtp.enabled = true;
    settings.smtp.host = "127.0.0.1".to_owned();
    settings.smtp.port = 2525;
    settings.smtp.tls = false;
    settings.smtp.local_name = "localhost".to_owned();
    app.save_settings(settings)
        .await
        .expect("enable SMTP for the fallback branch");

    app.send_mail(
        Message::new()
            .with_from(("Acme", "support@example.com"))
            .with_to("user@example.com")
            .with_subject("smtp wins"),
    )
    .await
    .expect("send");
    assert_eq!(
        taken.load(Ordering::SeqCst),
        1,
        "the provider is not consulted while SMTP is enabled"
    );
    assert_eq!(
        mailer.count(),
        2,
        "the app's own transport path ran for the enabled-SMTP send"
    );
}
