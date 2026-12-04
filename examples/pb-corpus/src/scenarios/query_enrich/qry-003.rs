// id: qry-003
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/apis/record_helpers.go#L71-L91
// license: MIT, commit 7f2773ec234b62d0b80ca47c508397cb3d0da3ea
//
// go (quoted verbatim, MIT, 21 lines):
//
//	return e.App.OnRecordAuthRequest().Trigger(event, func(e *core.RecordAuthRequestEvent) error {
//		if e.Written() {
//			return nil
//		}
//
//		// MFA
//		// ---
//		mfaId, err := checkMFA(e.RequestEvent, e.Record, e.AuthMethod)
//		if err != nil {
//			return err
//		}
//
//		// require additional authentication
//		if mfaId != "" {
//			// eagerly write the mfa response and return an err so that
//			// external middlewars are aware that the auth response requires an extra step
//			e.JSON(http.StatusUnauthorized, map[string]string{
//				"mfaId": mfaId,
//			})
//			return ErrMFA
//		}
//
// Behaviour: the auth-response default consults `e.Written()` first. If an
// earlier handler already wrote the MFA challenge, the default returns without
// issuing `{token, record}`, so the stored `401 {mfaId}` is what reaches the
// client even though the handler returned an error.
//
// Ferrobase mapping and difference: Ferrobase has no `Written()` field. A
// request/auth event carries an opaque response slot; `set_response`/`set_json`
// fills it, and the API layer returns the stored response in preference to the
// default body. This scenario makes the Go check explicit with
// `ResponseSlot::take_response` + `set_response` (peek, restore, return without
// `next()`), which is exactly PocketBase's "already written -> return nil"
// branch. Note the semantic difference: in Ferrobase the slot itself already
// overrides the default, whereas Go's handler must explicitly short-circuit
// (and net/http appends nothing because the status line is already on the
// wire). The comment inside the handler repeats this so the deviation is not
// mistaken for parity.

use ferrobase_api::HookResponseExt;
use ferrobase_core::Error;
use ferrobase_core::events::{RecordAuthRequestEvent, ResponseSlot};
use ferrobase_core::hook_ctx::{Ctx, Hook};
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use serde_json::json;

use crate::boot_with_app;

use super::{
    CORPUS_PASSWORD, Log, create_auth_collection, login_token, push, seed_auth_user, snapshot,
};

/// MFA id the fake check writes into the challenge response.
const MFA_ID: &str = "mfa_qry003";

/// PocketBase's `if e.Written() { return nil }` branch.
///
/// Stateful: the branch log is the handler's own field, so the instance is
/// bound explicitly instead of through a selector.
struct WrittenShortCircuitHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "qry-003",
    RecordAuthRequest,
    tags = ["members"],
    priority = 0
)]
impl Hook<RecordAuthRequestEvent> for WrittenShortCircuitHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordAuthRequestEvent>) -> Result<(), Error> {
        // Scoped so the event borrow ends before `ctx.next()` and the response
        // is put back on the slot the API reads after the chain.
        let already_written = {
            let event = ctx.event_mut();
            match event.take_response() {
                Some(response) => {
                    // Peek and restore: the slot is opaque, and putting the
                    // same value back proves the API returns the exact
                    // response the earlier handler wrote. Unlike Go, the slot
                    // is buffered, so nothing is on the wire yet.
                    ResponseSlot::set_response(event, response);
                    true
                }
                None => false,
            }
        };
        if already_written {
            push(&self.log, "written-short-circuit");
            return Ok(());
        }
        push(&self.log, "not-written");
        ctx.next().await
    }
}

/// The "MFA check" that writes the challenge response before the chain goes on.
///
/// `priority = -10` puts it ahead of every default-priority handler, exactly
/// like the raw `bind_tagged("members", -10, ..)` it replaces.
struct MfaChallengeHook {
    log: Log,
}

#[ferrobase_hook_derive::hook(
    module = "qry-003-mfa",
    RecordAuthRequest,
    tags = ["members"],
    priority = -10
)]
impl Hook<RecordAuthRequestEvent> for MfaChallengeHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordAuthRequestEvent>) -> Result<(), Error> {
        let requires_mfa = ctx
            .event()
            .request()
            .and_then(|request| request.header("x-require-mfa"))
            .is_some();
        if requires_mfa {
            ctx.event_mut()
                .set_json(StatusCode::UNAUTHORIZED, json!({"mfaId": MFA_ID}))
                .expect("serialize the MFA challenge");
            push(&self.log, "mfa:written");
        }
        ctx.next().await
    }
}

#[tokio::test]
async fn qry_003_short_circuit_auth_hook_that_already_wrote_a_response() {
    let seen: Log = Log::default();
    let written = seen.clone();
    let short_circuit = seen.clone();
    let app = boot_with_app(move |app| {
        // Earlier handler: the "MFA check" that writes the challenge response
        // and keeps the chain going (Go returns ErrMFA after e.JSON; the
        // response is already stored, so the error only surface behaviour is
        // covered by the response-override path).
        //
        mfa_challenge_hook_with_instance_record_auth_request(
            app.hooks_mut(),
            MfaChallengeHook { log: written },
        );

        // Later handler: PocketBase's `if e.Written() { return nil }`.
        written_short_circuit_hook_with_instance_record_auth_request(
            app.hooks_mut(),
            WrittenShortCircuitHook { log: short_circuit },
        );
    })
    .await;

    create_auth_collection(&app, "members").await;
    seed_auth_user(&app, "members", "member_qry003", "qry003@corpus.local").await;

    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("x-require-mfa"),
        HeaderValue::from_static("1"),
    );
    let reply = app
        .oneshot(
            Method::POST,
            "/api/collections/members/auth-with-password",
            Some(json!({
                "identity": "qry003@corpus.local",
                "password": CORPUS_PASSWORD,
            })),
            headers,
        )
        .await;
    assert_eq!(
        reply.status,
        StatusCode::UNAUTHORIZED,
        "the stored MFA challenge must win: {}",
        reply.text()
    );
    let body = reply.json();
    assert_eq!(body["mfaId"], json!(MFA_ID));
    assert!(
        body.get("token").is_none(),
        "the default token response must not run after the short-circuit: {body}"
    );
    assert_eq!(
        snapshot(&seen),
        ["mfa:written", "written-short-circuit"],
        "the Written() branch must run and must not call next()"
    );

    // Control: without the MFA header the slot stays empty, the check falls
    // through to the default and a real token is issued.
    seen.lock().expect("observation log").clear();
    let token = login_token(&app, "members", "qry003@corpus.local").await;
    assert!(
        !token.is_empty(),
        "the default auth response issues a token"
    );
    assert_eq!(
        snapshot(&seen),
        ["not-written"],
        "the control request must take the not-written branch"
    );
}
