// id: spec-platform-ratelimit-001
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/middlewares_rate_limit.go#L36
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/middlewares_rate_limit.go:36 (`RateLimit` middleware: every
//         request computes labels + an audience, the first matching rule
//         consumes a fixed-window token, and exceeding it answers
//         `NewTooManyRequestsError`).
//
// design intent (from the PocketBase source): auth endpoints are the classic
// brute-force target, so the default settings ship `*:auth` at 2 requests / 3
// seconds. Labels come from the route (`*:auth`, the collection tag, the exact
// path) and the audience (`@guest`/`@auth`); the limiter is keyed by
// `RequestEvent.RealIP`. Hitting the limit is a *normal* 429 envelope with no
// `Retry-After` in v0.42.3, and the window recovers on its own. The excluded-IP
// list is the operator escape hatch (load tests, monitoring, health probes).
//
// Ferrobase mapping: `ferrobase_api::rate_limit::middleware` is installed by
// `freeze_router` between `securityHeaders` and `bodyLimit`, exactly like Go's
// priority -1000. It reads `settings.rate_limits` live (a settings save replaces
// the store, mirroring `OnSettingsReload`), keys the counter on the same
// `RealIP` resolution, and normalizes the empty constructor message to
// `"Too Many Requests."`. `/api/` default rules also consume tokens; the
// scenario only needs the `*:auth` rule to be the one that runs out.
//
// deferred: none — the whole mitigation path is available.

use super::*;

/// Sends one failed password login (wrong password) as a guest.
async fn failed_login(test: &RouteTest, collection: &str, identity: &str) -> Reply {
    test.post_json(
        &format!("/api/collections/{collection}/auth-with-password"),
        json!({"identity": identity, "password": "not-the-corpus-password"}),
    )
    .await
}

// id: spec-platform-ratelimit-001
#[tokio::test]
async fn spec_platform_ratelimit_001_global_auth_rule_answers_429_and_recovers() {
    let mut test = RouteTest::boot().await;
    create_auth_collection(test.test_app(), "members").await;
    seed_auth_user(test.test_app(), "members", "usr_rate", "rate@corpus.local").await;

    let mut settings = (*test.app().settings()).clone();
    let auth_rule = settings
        .rate_limits
        .rules
        .iter()
        .find(|rule| rule.label == "*:auth")
        .expect("the default settings ship the `*:auth` rule")
        .clone();
    assert_eq!(
        (auth_rule.max_requests, auth_rule.duration),
        (2, 3),
        "the scenario pins the upstream default: 2 requests per 3s"
    );
    settings.rate_limits.enabled = true;
    test.test_app()
        .app()
        .save_settings(settings)
        .await
        .expect("enable the rate limiter");

    test.start(|_| {}).await;

    // Two failed logins fit the window; the third is throttled before the
    // handler (and before credential validation) runs.
    for expected in [StatusCode::BAD_REQUEST, StatusCode::BAD_REQUEST] {
        let reply = failed_login(&test, "members", "rate@corpus.local").await;
        assert_eq!(
            reply.status,
            expected,
            "failed login inside the window: {}",
            reply.text()
        );
    }

    let reply = failed_login(&test, "members", "rate@corpus.local").await;
    assert_eq!(
        reply.status,
        StatusCode::TOO_MANY_REQUESTS,
        "the third rapid attempt is throttled: {}",
        reply.text()
    );
    assert_eq!(
        reply.json(),
        json!({"status": 429, "message": "Too Many Requests.", "data": {}}),
        "the 429 keeps the standard envelope (empty message normalized)"
    );
    assert!(
        reply.header("retry-after").is_none(),
        "v0.42.3 does not send Retry-After on the global limiter"
    );

    // Waiting out the fixed window resets the allowance: the next attempt is
    // judged by the handler again (401/400), not by the limiter.
    tokio::time::sleep(Duration::from_millis(3_200)).await;
    let reply = failed_login(&test, "members", "rate@corpus.local").await;
    assert_ne!(
        reply.status,
        StatusCode::TOO_MANY_REQUESTS,
        "the window resets after its duration: {}",
        reply.text()
    );
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);

    // `settings.rateLimits.excludedIPs` bypasses the rule. The client address is
    // the loopback peer (no trusted proxy headers here).
    let mut settings = (*test.app().settings()).clone();
    settings.rate_limits.excluded_ips = vec!["127.0.0.1".to_owned()];
    test.test_app()
        .app()
        .save_settings(settings)
        .await
        .expect("exclude the loopback address");
    for _ in 0..4 {
        let reply = failed_login(&test, "members", "rate@corpus.local").await;
        assert_eq!(
            reply.status,
            StatusCode::BAD_REQUEST,
            "an excluded IP is never throttled: {}",
            reply.text()
        );
    }

    test.shutdown().await;
}
