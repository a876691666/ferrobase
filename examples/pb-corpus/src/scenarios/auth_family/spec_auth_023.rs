// id: spec-platform-auth-001
// pb_ref: GET /api/oauth2-redirect — OAuth2 popup completion, apis/record_auth.go:12
// design intent: the provider redirects the popup to
// `/api/oauth2-redirect?state=<clientId>&code=...`; the handler looks the
// realtime client up by `state`, verifies it still holds the `@oauth2`
// subscription (and, when known, that the redirect IP matches the connection
// IP — the XSRF guard), pushes `{state, code}` to that client's `@oauth2`
// subscription and answers a `307 Temporary Redirect` to the dashboard success
// hash route. The subscription is removed after the relay.
//
// 场景摘要：Subscribe a realtime client to @oauth2; GET
// /api/oauth2-redirect?state=<clientId>&code=x → 307 with Location ending
// `/_/#/auth/oauth2-redirect-success`; the client receives the relayed frame.

use ferrobase_testkit::TestServer;
use http::{HeaderMap, Method};
use serde_json::json;

use crate::boot;

use super::OAuth2Realtime;

#[tokio::test]
async fn spec_auth_023_get_oauth2_redirect_relays_the_code_and_307s_to_success() {
    let app = boot().await;
    let server = TestServer::start(&app)
        .await
        .expect("start the test server");
    let mut client = OAuth2Realtime::subscribe(&server).await;

    let path = format!(
        "/api/oauth2-redirect?state={}&code=corpus-code",
        client.client_id
    );
    let reply = server
        .request(Method::GET, &path, None, HeaderMap::new())
        .await;
    assert_eq!(reply.status, 307, "redirect response: {}", reply.text());
    let location = reply
        .header("location")
        .expect("the redirect carries Location");
    assert!(
        location.ends_with("/_/#/auth/oauth2-redirect-success"),
        "the success hash route, got {location:?}"
    );

    let frame = client.next_frame().await;
    assert_eq!(
        frame.event, "@oauth2",
        "the relay uses the client's @oauth2 subscription as the event name"
    );
    assert_eq!(frame.data["state"], json!(client.client_id));
    assert_eq!(frame.data["code"], json!("corpus-code"));
    assert!(
        frame.data.get("error").is_none(),
        "a successful redirect carries no error field: {:?}",
        frame.data
    );

    drop(client);
    server.shutdown().await;
}
