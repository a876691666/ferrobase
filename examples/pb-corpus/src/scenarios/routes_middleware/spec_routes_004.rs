// id: spec-platform-health-002
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/health.go#L28
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/health.go:28 (`healthData(e)` upgrades the probe with
//         `canBackup`, `realIP` and `possibleProxyHeader` only when `e.Auth` is
//         a superuser; `realIP` follows `trustedProxy.headers`, then
//         `CF-Connecting-IP`/`Fly-Client-IP`/`X-Forwarded-For`).
//
// design intent (from the PocketBase source): the same public endpoint becomes
// a diagnostics endpoint for operators. With a superuser token the payload
// reports whether the instance can take a backup, which client IP the server
// resolved (`e.RealIP()`), and *which* proxy header produced it — exactly what
// is needed to debug a reverse proxy that is not in `trustedProxy.headers`.
// Guests never see those keys: `data` stays `{}`.
//
// Ferrobase mapping: the built-in `/api/health` dispatcher reads
// `crate::auth::AuthContext` from the request extensions (installed by the
// global auth middleware, same place `e.Auth` comes from) and resolves the
// address with the same trusted-proxy-then-peer order as
// `RequestEvent.RealIP()`. The settings object is the live
// `app.settings()`, so a `settings.trustedProxy.headers` save is observed
// without restarting the server.

use super::*;

// id: spec-platform-health-002
#[tokio::test]
async fn spec_platform_health_002_superuser_probe_reports_the_trusted_proxy() {
    let mut test = RouteTest::boot().await;
    seed_superuser(test.test_app()).await;

    // PocketBase settings: `trustedProxy.headers = ["X-Forwarded-For"]`.
    let mut settings = (*test.app().settings()).clone();
    settings.trusted_proxy.headers = vec!["X-Forwarded-For".to_owned()];
    test.test_app()
        .app()
        .save_settings(settings)
        .await
        .expect("save the trusted proxy settings");

    test.start(|_| {}).await;

    // Guest: even though the proxy header is present, the diagnostics keys are
    // not exposed and `data` is the empty object.
    let reply = test
        .send(
            Method::GET,
            "/api/health",
            None,
            &[("x-forwarded-for", "1.2.3.4")],
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.json(),
        json!({"code": 200, "message": "API is healthy.", "data": {}}),
        "guests must not see the superuser diagnostics"
    );

    // Superuser: `data` is upgraded with the backup capability and the IP the
    // server resolved from the trusted header.
    let token = test
        .login("_superusers", SUPERUSER_EMAIL, CORPUS_PASSWORD)
        .await;
    let reply = test
        .send(
            Method::GET,
            "/api/health",
            None,
            &[
                ("authorization", &format!("Bearer {token}")),
                ("x-forwarded-for", "1.2.3.4"),
            ],
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["code"], json!(200));
    assert_eq!(body["message"], json!("API is healthy."));
    assert_eq!(
        body["data"]["canBackup"],
        json!(true),
        "a superuser probe advertises backup support: {body}"
    );
    assert_eq!(
        body["data"]["realIP"],
        json!("1.2.3.4"),
        "trustedProxy.headers makes X-Forwarded-For the real IP: {body}"
    );
    assert_eq!(
        body["data"]["possibleProxyHeader"],
        json!("X-Forwarded-For"),
        "the probe names the header that carried the IP: {body}"
    );

    test.shutdown().await;
}
