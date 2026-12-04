// id: spec-auth-001
// pb_ref: OnRecordAuthRequest — apis/record_helpers.go:71 (PocketBase v0.42.3)
// design intent: the record-auth request hook is the shared exit of every
// successful auth method (password, OTP, OAuth2, refresh): it observes the
// resolved record and the signed token, and any mutation it makes to the
// mutable event fields is what the response uses. MFA and the login-alert
// branch hang off this same point.
//
// Deviation (documented in `ferrobase-api::auth_hooks`): PocketBase's
// `RecordAuthRequestEvent.Meta` is only serialized on the OAuth2 response
// (`{token, record, meta}`); the password/OTP `{token, record}` response has no
// `meta` member in Ferrobase, so the scenario asserts the mutable *token*
// instead of a `meta.tenant` the shared response cannot carry. The hook is
// still fired once per successful method, exactly like Go.
//
// 场景摘要：绑 OnRecordAuthRequest 给 event.meta 塞 {"tenant":"a"}；
// auth-with-password 断言 200、token 可解出相同 record id；断言该 hook 在
// password 与 otp 两种登录下各触发 1 次。

use std::sync::{Arc, Mutex};

use ferrobase_core::Error;
use ferrobase_core::events::RecordAuthRequestEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use serde_json::{Value, json};

use super::boot_with_app;
use crate::post_json;

use super::{
    MailLog, OtpRequestLog, capture_and_skip_mails, capture_otp_requests, configure_users,
    jwt_claims, login, register_user,
};

/// One hook observation: record id, signed token, and the meta the handler set.
#[derive(Clone, Debug)]
struct AuthExit {
    record_id: String,
    token: String,
    meta: Value,
}

/// Attaches tenant metadata at the shared auth exit and can replace the token.
struct AuthExitHook {
    log: Arc<Mutex<Vec<AuthExit>>>,
}

#[ferrobase_hook_derive::hook(
    module = "spec-auth-001",
    RecordAuthRequest,
    tags = ["users"]
)]
impl Hook<RecordAuthRequestEvent> for AuthExitHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordAuthRequestEvent>) -> Result<(), Error> {
        // The extension's own bookkeeping: attach tenant metadata. A handler may
        // replace the token the response returns.
        let event = ctx.event_mut();
        event.meta = json!({ "tenant": "a" });
        let record_id = event
            .record
            .as_ref()
            .map(|record| record.id().to_owned())
            .unwrap_or_default();
        let token = event.token.clone().unwrap_or_default();
        let meta = event.meta.clone();
        let replace = event
            .record
            .as_ref()
            .is_some_and(|record| record.get_str("email") == "hooked@corpus.local");
        self.log.lock().expect("auth exit log").push(AuthExit {
            record_id,
            token,
            meta,
        });
        if replace {
            // e.Token replacement: the response must return it.
            ctx.event_mut().token = Some("spec-auth-001-replaced-token".to_owned());
        }
        ctx.next().await
    }
}

#[tokio::test]
async fn spec_auth_001_auth_request_hook_is_the_shared_exit_of_every_auth_method() {
    let seen: Arc<Mutex<Vec<AuthExit>>> = Arc::default();
    let requests: OtpRequestLog = Arc::default();
    let mails: MailLog = Arc::default();
    let (sink, request_sink, mail_sink) =
        (Arc::clone(&seen), Arc::clone(&requests), Arc::clone(&mails));
    let app = boot_with_app(move |app| {
        capture_otp_requests(app.hooks_mut(), request_sink);
        capture_and_skip_mails(app.hooks_mut(), mail_sink);
        auth_exit_hook_with_instance_record_auth_request(
            app.hooks_mut(),
            AuthExitHook { log: sink },
        );
    })
    .await;
    configure_users(&app, |options| options.otp.enabled = true).await;

    // -- password login ---------------------------------------------------
    let user = register_user(&app, "users", "password@corpus.local", "secret123").await;
    let user_id = user["id"].as_str().expect("registered user id").to_owned();
    let reply = login(&app, "users", "password@corpus.local", "secret123").await;
    assert_eq!(reply.status, 200, "password login: {}", reply.text());
    let body = reply.json();
    let token = body["token"].as_str().expect("auth token");
    let claims = jwt_claims(token);
    assert_eq!(
        claims["id"],
        json!(user_id),
        "the token belongs to the record"
    );
    assert_eq!(claims["type"], json!("auth"));
    {
        let captured = seen.lock().expect("auth exit log");
        assert_eq!(captured.len(), 1, "the hook fires once per login");
        assert_eq!(captured[0].record_id, user_id);
        assert_eq!(captured[0].token, token);
        assert_eq!(captured[0].meta, json!({ "tenant": "a" }));
    }

    // -- OTP login --------------------------------------------------------
    let reply = post_json(
        &app,
        "/api/collections/users/request-otp",
        json!({ "email": "password@corpus.local" }),
    )
    .await;
    assert_eq!(reply.status, 200, "request-otp: {}", reply.text());
    let otp_id = reply.json()["otpId"]
        .as_str()
        .expect("request-otp answers an otpId")
        .to_owned();
    let code = requests
        .lock()
        .expect("otp request log")
        .first()
        .expect("the OTP request hook captured the code")
        .password
        .clone();
    let reply = post_json(
        &app,
        "/api/collections/users/auth-with-otp",
        json!({ "otpId": otp_id, "password": code }),
    )
    .await;
    assert_eq!(reply.status, 200, "otp login: {}", reply.text());
    let otp_token = reply.json()["token"]
        .as_str()
        .expect("otp auth token")
        .to_owned();
    assert_eq!(jwt_claims(&otp_token)["id"], json!(user_id));
    {
        let captured = seen.lock().expect("auth exit log");
        assert_eq!(captured.len(), 2, "the same exit fires for the OTP method");
        assert_eq!(captured[1].record_id, user_id);
        assert_eq!(captured[1].token, otp_token);
    }
    assert_eq!(
        mails.lock().expect("mail log").len(),
        1,
        "the OTP mail was the only mail the flow sent"
    );

    // -- token replacement reaches the client -----------------------------
    register_user(&app, "users", "hooked@corpus.local", "secret123").await;
    let reply = login(&app, "users", "hooked@corpus.local", "secret123").await;
    assert_eq!(reply.status, 200, "replaced-token login: {}", reply.text());
    assert_eq!(
        reply.json()["token"],
        json!("spec-auth-001-replaced-token"),
        "the handler's token replacement is what the response returns"
    );
}
