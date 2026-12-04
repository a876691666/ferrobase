// id: spec-auth-016
// pb_ref: OnRecordRequestOTPRequest — apis/record_auth_otp_request.go:50
// design intent: an unknown email must not reveal that the account is missing:
// the default chain answers `200 {"otpId": <random id>}` for it but creates no
// `_otps` row and sends no mail, and the hook still fires with `record == nil`
// so an extension can create/locate the user itself. When the handler supplies
// the record, that record becomes the OTP target and the normal mint/mail path
// runs.
//
// 场景摘要：对未知邮箱 POST /request-otp，断言 200、otpId 存在但
// find_otp_by_id(otpId) 返回 not found、mailer 0 封；在 hook 里创建该用户并
// return nil 后断言后续可正常用该 otpId 的语义边界。
//
// Deviation: Ferrobase's request-otp default reads `event.record` back after the
// chain, so "create the user and let the flow continue" is expressed by
// assigning the created record and reaching `next()` (PocketBase's
// `e.Record = newUser` custom-find use case). Returning without `next()` would
// write PocketBase's empty `200` because the extension answered the request
// itself; the corpus asserts the productive variant.

use std::sync::{Arc, Mutex};

use ferrobase_api::plugin_api::Record;
use ferrobase_core::Error;
use ferrobase_core::events::RecordRequestOtpRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::json;

use super::boot_with_app;
use crate::post_json;

use super::{
    MailLog, OtpRequestLog, capture_and_skip_mails, capture_otp_requests, configure_users,
};

/// PocketBase's `tokenKey` shape.
fn generated_token_key() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock after the unix epoch")
        .as_nanos();
    format!("otptokenkey{:0>31x}", nanos % 0x7fff_ffff_ffff_ffff)
}

/// Creates the account an unknown email asked for, then lets the flow continue.
struct OtpFindOrCreateHook {
    log: Arc<Mutex<Vec<String>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-auth-016",
    RecordRequestOtpRequest,
    tags = ["users"]
)]
impl Hook<RecordRequestOtpRequestEvent> for OtpFindOrCreateHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordRequestOtpRequestEvent>) -> Result<(), Error> {
        if ctx.event().identity.as_deref() != Some("newuser@corpus.local")
            || ctx.event().record.is_some()
        {
            return ctx.next().await;
        }
        // The extension's custom find-or-create: insert the account it resolved
        // and hand it to the flow.
        let app = ctx.app()?;
        let email = ctx.event().identity.clone().unwrap_or_default();
        let id = format!(
            "newotpuser{:06x}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
                % 0xff_ffff
        );
        let token_key = generated_token_key();
        let insert_id = id.clone();
        app.db()
            .with_write(move |conn| {
                conn.execute(
                    "INSERT INTO `users`
                        (id, password, tokenKey, email, emailVisibility, verified,
                         created, updated)
                     VALUES (?1, '', ?2, ?3, 0, 0,
                             '2026-01-01 00:00:00.000Z',
                             '2026-01-01 00:00:00.000Z')",
                    [insert_id, token_key, email],
                )
            })
            .await
            .map_err(|error| Error::Hook(format!("{error:?}")))?;
        self.log.lock().expect("created log").push(id.clone());
        let collection = Arc::new(ctx.event().collection.clone());
        ctx.event_mut().record = Some(Record::with_id(collection, id));
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_auth_016_unknown_email_gets_a_dummy_otp_id_and_the_hook_may_create_the_user() {
    let requests: OtpRequestLog = Arc::default();
    let mails: MailLog = Arc::default();
    let created: Arc<Mutex<Vec<String>>> = Arc::default();
    let (request_sink, mail_sink, created_sink) = (
        Arc::clone(&requests),
        Arc::clone(&mails),
        Arc::clone(&created),
    );
    let app = boot_with_app(move |app| {
        capture_otp_requests(app.hooks_mut(), request_sink);
        capture_and_skip_mails(app.hooks_mut(), mail_sink);
        otp_find_or_create_hook_with_instance_record_request_otp_request(
            app.hooks_mut(),
            OtpFindOrCreateHook { log: created_sink },
        );
    })
    .await;
    configure_users(&app, |options| options.otp.enabled = true).await;

    // -- unknown email, no takeover: dummy id, no row, no mail ------------
    let reply = post_json(
        &app,
        "/api/collections/users/request-otp",
        json!({ "email": "missing@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 200, "unknown email: {}", reply.text());
    let dummy_id = reply.json()["otpId"]
        .as_str()
        .expect("the dummy response still carries an otpId")
        .to_owned();
    assert!(
        !super::db_row_exists(&app, "SELECT COUNT(*) FROM _otps WHERE id = ?1", &dummy_id).await,
        "no `_otps` row exists for the dummy id"
    );
    assert_eq!(
        mails.lock().expect("mail log").len(),
        0,
        "an unknown email gets no OTP mail"
    );

    // -- hook-created user: the real mint/mail path runs ------------------
    let reply = post_json(
        &app,
        "/api/collections/users/request-otp",
        json!({ "email": "newuser@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 200, "hook-created user: {}", reply.text());
    let otp_id = reply.json()["otpId"]
        .as_str()
        .expect("the real response carries the minted id")
        .to_owned();
    assert!(
        super::db_row_exists(&app, "SELECT COUNT(*) FROM _otps WHERE id = ?1", &otp_id).await,
        "the hook-supplied record gets a real `_otps` row"
    );
    assert_eq!(
        mails.lock().expect("mail log").len(),
        1,
        "the hook-supplied record gets the OTP mail"
    );
    assert_eq!(
        created.lock().expect("created log").len(),
        1,
        "the extension created exactly one account"
    );
    let code = requests
        .lock()
        .expect("otp request log")
        .last()
        .expect("the request hook captured the minted code")
        .password
        .clone();

    // The minted OTP authenticates the created account.
    let reply = post_json(
        &app,
        "/api/collections/users/auth-with-otp",
        json!({ "otpId": otp_id, "password": code }),
    )
    .await;
    assert_eq!(
        reply.status,
        200,
        "the hook-created account logs in through the OTP: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["record"]["email"],
        json!("newuser@corpus.local")
    );
}
