// id: spec-platform-realtime-005
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/realtime.go#L258
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/realtime.go:258 (`realtimeConnect`'s deferred `Unregister` and
//         the idle (5 min) / max-lifetime (30 min) timers; token-key rotation
//         calls `realtimeUnsetClientsAuthByRecordModelOrProxy`, which clears the
//         client's auth but keeps the stream open so it can re-auth on the next
//         subscribe).
//
// design intent (from the PocketBase source): connection lifetime has three
// ends — idle expiry, maximum lifetime, and the TCP request ending — and all of
// them funnel into the deferred `Unregister`. Separately, rotating an auth
// record's `tokenKey` (password reset/change, email change) invalidates the
// JWTs *and* clears the auth state of every realtime client bound to that
// record: the stream is not closed, but the next broadcast is filtered as
// guest until the client submits a fresh token on `POST /api/realtime`.
//
// Ferrobase mapping: `ferrobase-api` dispatches `RealtimeEffect::UnsetAuthRecord`
// after a token-key-rotating update (`unset_clients_auth_for_record` →
// `Broker::unset_auth_by_record`), and the SSE stream's `Drop` unregisters the
// client. The scenario drives the real password-change endpoint (the same
// `RefreshTokenKey` path a password reset uses), asserts the stream stays open,
// the auth-gated broadcast stops and a re-subscribe with the new token restores
// it, then closes the TCP stream and asserts the broker unregisters.
//
// unsupported: neither timer can be shortened from the router. PocketBase lets
//   `OnRealtimeConnectRequest` set `IdleTimeout`/`MaxTimeout`; Ferrobase has no
//   such event fields and always starts `ferrobase_realtime::ClientSession::
//   defaults()` (5 min / 30 min, see `ferrobase-api/src/realtime.rs`). The timer
//   state machine is covered by
//   `crates/ferrobase-realtime/tests/realtime_contract.rs`. Here the scenario
//   pins the shared terminal action (`Unregister`) through the TCP-disconnect
//   path, which is the same code the expiry path calls.

use ferrobase_schema::Field;
use serde_json::json;

use crate::post_json;

use super::{
    connect_client_id, create_with_rules, frame_data, login_token, post_subscribe, register_user,
    request_with_token, start_server, start_sse, wait_until,
};

/// The corpus login password every `register_user` signup uses.
const ORIGINAL_PASSWORD: &str = "corpus-secret-123";

/// The password written by the self-service change below.
const ROTATED_PASSWORD: &str = "corpus-secret-456";

// id: spec-platform-realtime-005
#[tokio::test]
async fn spec_platform_realtime_005_disconnect_and_token_rotation_detach_the_client() {
    let app = crate::boot().await;

    // An auth-gated collection: the wildcard topic is checked against its list
    // rule, so only an authenticated subscriber receives the broadcast.
    create_with_rules(&app, "notes", vec![Field::text("title")], |collection| {
        collection.list_rule = Some("@request.auth.id != \"\"".to_owned());
        collection.view_rule = Some("@request.auth.id != \"\"".to_owned());
    })
    .await;

    let user_id = register_user(&app, "realtime-lifetime@corpus.local").await;
    let token = login_token(&app, "realtime-lifetime@corpus.local").await;

    let server = start_server(&app).await;
    let mut sse = start_sse(&server).await;
    let client_id = connect_client_id(&sse.next_frame().await);
    let broker = app.app().realtime_broker();
    let client = broker.client_by_id(&client_id).expect("registered client");

    // 1. Authenticated subscription: an auth-gated record is delivered.
    let reply = post_subscribe(&server, &client_id, &["notes/*"], Some(token.as_str())).await;
    assert_eq!(reply.status, 204, "subscribe response: {}", reply.text());
    assert_eq!(client.auth_id().as_deref(), Some(user_id.as_str()));

    let reply = post_json(
        &app,
        "/api/collections/notes/records",
        json!({ "title": "before rotation" }),
    )
    .await;
    assert_eq!(reply.status, 200, "note create: {}", reply.text());
    let frame = sse.next_frame().await;
    assert!(frame.contains("event:notes/*"), "{frame:?}");
    assert_eq!(
        frame_data(&frame)["record"]["title"],
        json!("before rotation")
    );

    // 2. Rotate the token key through the real self-service password change.
    //    This is the same `RefreshTokenKey` path a password reset uses: it
    //    invalidates the issued JWT and clears the realtime auth state.
    let reply = request_with_token(
        &app,
        http::Method::PATCH,
        &format!("/api/collections/users/records/{user_id}"),
        Some(json!({
            "oldPassword": ORIGINAL_PASSWORD,
            "password": ROTATED_PASSWORD,
            "passwordConfirm": ROTATED_PASSWORD,
        })),
        Some(token.as_str()),
    )
    .await;
    assert_eq!(reply.status, 200, "password change: {}", reply.text());

    wait_until(|| client.auth_id().is_none()).await;
    assert!(
        client.has_subscription("notes/*"),
        "token rotation clears the auth, not the subscription list"
    );
    assert_eq!(
        broker.total_clients(),
        1,
        "the stream stays open across the auth reset"
    );

    // 3. The next broadcast is filtered as guest: the auth-gated record is not
    //    delivered, but the connection is alive.
    let reply = post_json(
        &app,
        "/api/collections/notes/records",
        json!({ "title": "after rotation" }),
    )
    .await;
    assert_eq!(reply.status, 200, "note create: {}", reply.text());
    assert!(
        sse.next_frame_within(std::time::Duration::from_millis(300))
            .await
            .is_none(),
        "a guest subscription must not receive the auth-gated record"
    );
    assert_eq!(broker.total_clients(), 1);

    // 4. Re-authenticate on the next subscribe: a fresh login token restores
    //    the auth state (guest→auth is allowed) and delivery resumes.
    let reply = post_json(
        &app,
        "/api/collections/users/auth-with-password",
        json!({
            "identity": "realtime-lifetime@corpus.local",
            "password": ROTATED_PASSWORD,
        }),
    )
    .await;
    assert_eq!(
        reply.status,
        200,
        "login with new password: {}",
        reply.text()
    );
    let rotated_token = reply.json()["token"]
        .as_str()
        .expect("auth response carries a token")
        .to_owned();

    let reply = post_subscribe(
        &server,
        &client_id,
        &["notes/*"],
        Some(rotated_token.as_str()),
    )
    .await;
    assert_eq!(reply.status, 204, "re-subscribe response: {}", reply.text());
    assert_eq!(client.auth_id().as_deref(), Some(user_id.as_str()));

    let reply = post_json(
        &app,
        "/api/collections/notes/records",
        json!({ "title": "after re-auth" }),
    )
    .await;
    assert_eq!(reply.status, 200, "note create: {}", reply.text());
    let frame = sse.next_frame().await;
    assert!(frame.contains("event:notes/*"), "{frame:?}");
    assert_eq!(
        frame_data(&frame)["record"]["title"],
        json!("after re-auth")
    );

    // 5. Dropping the TCP stream triggers the deferred Unregister: the client
    //    leaves the broker (the idle/max-lifetime paths end here too).
    sse.close().await;
    wait_until(|| broker.total_clients() == 0).await;
    assert!(broker.client_by_id(&client_id).is_err());
    assert_eq!(
        broker.metrics().unregistered_total,
        1,
        "the disconnect increments Unregister exactly once"
    );

    server.shutdown().await;
}
