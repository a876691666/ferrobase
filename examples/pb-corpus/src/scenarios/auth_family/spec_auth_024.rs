// id: spec-platform-auth-002
// pb_ref: POST /api/oauth2-redirect — form_post mode, apis/record_auth.go:16
// design intent: the same handler accepts the provider's `form_post` response
// (urlencoded `state/code/error`) on POST. A POST answers `303 See Other` so
// the browser converts the form submission into a GET, while a GET answers
// `307 Temporary Redirect`; the success/failure hash route depends on the
// relayed result. A missing `state` (or an unknown client) goes straight to the
// failure route and pushes nothing to any `@oauth2` subscription.
//
// 场景摘要：POST form `state=<clientId>&code=x` → 303 with Location to the
// success hash; GET equivalent → 307; missing state → 303/307 to the failure
// route and no SSE frame.

use ferrobase_testkit::TestServer;
use http::{HeaderMap, HeaderValue, Method, header};
use serde_json::json;

use crate::boot;

use super::OAuth2Realtime;

#[tokio::test]
async fn spec_auth_024_post_oauth2_redirect_uses_see_other_and_failure_route_sends_nothing() {
    let app = boot().await;
    let server = TestServer::start(&app)
        .await
        .expect("start the test server");

    // -- POST form: 303 + success hash ------------------------------------
    let mut post_client = OAuth2Realtime::subscribe(&server).await;
    let body = format!("state={}&code=form-code", post_client.client_id);
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    let reply = server
        .request_raw(
            Method::POST,
            "/api/oauth2-redirect",
            Some(body.into_bytes()),
            headers,
        )
        .await;
    assert_eq!(reply.status, 303, "form_post redirect: {}", reply.text());
    assert!(
        reply
            .header("location")
            .is_some_and(|location| location.ends_with("/_/#/auth/oauth2-redirect-success")),
        "the POST success redirect uses the success hash route"
    );
    let frame = post_client.next_frame().await;
    assert_eq!(frame.event, "@oauth2");
    assert_eq!(frame.data["code"], json!("form-code"));

    // -- GET equivalent: 307 ----------------------------------------------
    let get_client = OAuth2Realtime::subscribe(&server).await;
    let path = format!(
        "/api/oauth2-redirect?state={}&code=get-code",
        get_client.client_id
    );
    let reply = server
        .request(Method::GET, &path, None, HeaderMap::new())
        .await;
    assert_eq!(reply.status, 307, "GET redirect: {}", reply.text());
    assert!(
        reply
            .header("location")
            .is_some_and(|location| location.ends_with("/_/#/auth/oauth2-redirect-success"))
    );

    // -- missing state: failure route, no relay ---------------------------
    let mut idle = OAuth2Realtime::subscribe(&server).await;
    let reply = server
        .request(
            Method::GET,
            "/api/oauth2-redirect?code=orphan-code",
            None,
            HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 307, "missing state: {}", reply.text());
    assert!(
        reply
            .header("location")
            .is_some_and(|location| location.ends_with("/_/#/auth/oauth2-redirect-failure")),
        "a missing state goes to the failure hash route"
    );
    assert!(
        idle.try_next_frame().await.is_none(),
        "a failed redirect relays nothing to the @oauth2 subscription"
    );

    drop(post_client);
    drop(get_client);
    drop(idle);
    server.shutdown().await;
}
