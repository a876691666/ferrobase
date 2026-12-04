// id: spec-model-014
// pb_ref: pocketbase/pocketbase v0.42.3 core/db.go:280 (OnModelCreate)
// design intent: the generic `OnModelCreate` slot fires for **any** `core.Model`,
// not only records. PocketBase's internal `_otps` table is written through the
// same model pipeline, so `on_model_create("_otps")` observes exactly one event
// when `POST /api/collections/users/request-otp` mints a code; filtering by the
// physical table name is how an extension watches system-table lifecycles, and
// an ordinary `posts` create must not increment the `_otps` counter.

use ferrobase_api::hook_registry::AppInstallExt;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{Error, MailerEvent, ModelAction, ModelEvent, ModelValue};
use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot_with_app, create_base, post_json};

use super::{Log, enable_users_otp, push, snapshot, stored_count};

/// The sendmail transport would fail on a machine without sendmail; the
/// rendered OTP mail is not what this scenario observes.
#[derive(Default)]
struct SkipSendHook;

#[ferrobase_hook_derive::hook(module = "spec_model_014", MailerSend, default)]
impl Hook<MailerEvent> for SkipSendHook {
    async fn call(&self, ctx: &mut Ctx<'_, MailerEvent>) -> Result<(), Error> {
        ctx.event_mut().skip_send = true;
        ctx.next().await
    }
}

/// Observes every generic model create: path, table and payload kind.
struct EveryModelCreateHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(module = "spec_model_014", ModelCreate)]
impl Hook<ModelEvent> for EveryModelCreateHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        let event = ctx.event();
        let table = event.model.table_name().to_owned();
        let kind = match &event.model {
            ModelValue::Record(_) => "record",
            ModelValue::Collection(_) => "collection",
            ModelValue::Other { .. } => "other",
        };
        push(&self.log, format!("create:{table}:{kind}"));
        // The collection-save and `write_other_model` slots are chains: call
        // `next()` so the write still runs. On the record path the call is a
        // no-op.
        ctx.next().await
    }
}

/// The `_otps`-only counter the scenario asserts on.
struct OtpModelCreateHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "spec_model_014",
    ModelCreate,
    tags = ["_otps"]
)]
impl Hook<ModelEvent> for OtpModelCreateHook {
    async fn call(&self, ctx: &mut Ctx<'_, ModelEvent>) -> Result<(), Error> {
        push(&self.log, "otps-model-create");
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_model_014_model_create_covers_non_record_models() {
    let seen: Log = Log::default();
    let log = seen.clone();
    let app = boot_with_app(move |app| {
        // The handler carries no business state, so `default` installs it by
        // selector — here the single declaration passed in.
        app.install_hooks(
            &[&SKIP_SEND_HOOK_MAILER_SEND_DECL],
            &ferrobase_api::hook_registry::Selector::all(),
        );
        every_model_create_hook_with_instance_model_create(
            app.hooks_mut(),
            EveryModelCreateHook { log: log.clone() },
        );
        otp_model_create_hook_with_instance_model_create(
            app.hooks_mut(),
            OtpModelCreateHook { log: log.clone() },
        );
    })
    .await;

    enable_users_otp(&app).await;
    let reply = post_json(
        &app,
        "/api/collections/users/records",
        json!({
            "email": "spec014@corpus.local",
            "password": "secret123",
            "passwordConfirm": "secret123",
        }),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "signup response: {}",
        reply.text()
    );

    // The OTP request mints a real `_otps` row through the generic model write
    // path, so the tagged model create slot observes it.
    seen.lock().expect("observation log").clear();
    let reply = post_json(
        &app,
        "/api/collections/users/request-otp",
        json!({"email": "spec014@corpus.local"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "request-otp response: {}",
        reply.text()
    );
    assert!(
        reply.json()["otpId"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "request-otp answers a real otpId"
    );
    assert_eq!(
        stored_count(&app, "SELECT COUNT(*) FROM `_otps`").await,
        1,
        "the OTP row was really inserted"
    );
    let lines = snapshot(&seen);
    assert!(
        lines.contains(&"create:_otps:other".to_owned()),
        "the generic slot watches the `_otps` row as a non-record model: {lines:?}"
    );
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.as_str() == "otps-model-create")
            .count(),
        1,
        "the tagged `_otps` slot fires exactly once per created OTP: {lines:?}"
    );

    // A normal record create fires the generic slot, but never the `_otps`
    // counter.
    create_base(&app, "spec_014_posts", vec![Field::text("title")]).await;
    seen.lock().expect("observation log").clear();
    let reply = post_json(
        &app,
        "/api/collections/spec_014_posts/records",
        json!({"title": "post"}),
    )
    .await;
    assert_eq!(
        reply.status,
        http::StatusCode::OK,
        "posts create response: {}",
        reply.text()
    );
    let lines = snapshot(&seen);
    assert!(
        lines
            .iter()
            .any(|line| line == "create:spec_014_posts:record"),
        "the generic slot observes an ordinary record create: {lines:?}"
    );
    assert!(
        !lines.contains(&"otps-model-create".to_owned()),
        "a posts create must not increment the `_otps` counter: {lines:?}"
    );

    // The generic slot also covers an arbitrary table written through
    // `write_other_model` — the same path the OTP write takes.
    seen.lock().expect("observation log").clear();
    app.app()
        .write_other_model(
            "request_cache",
            json!({"id": "cache_row", "value": "cached"}),
            ModelAction::Create,
            || async { Ok(()) },
        )
        .await
        .expect("write an arbitrary model");
    let lines = snapshot(&seen);
    assert!(
        lines
            .iter()
            .any(|line| line == "create:request_cache:other"),
        "write_other_model fires the same generic model create slot: {lines:?}"
    );
    assert_eq!(
        stored_count(&app, "SELECT COUNT(*) FROM `_otps`").await,
        1,
        "watching other tables does not disturb the `_otps` row"
    );
}
