// id: spec-platform-ratelimit-002
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/middlewares_rate_limit.go#L69
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/middlewares_rate_limit.go:69 (`checkCollectionRateLimit`: the
//         record endpoints build labels from the collection name plus the
//         action tag — `list/view/create/update/delete/auth/file` — and fall
//         back to `*:<action>` and the method/path labels).
//
// design intent (from the PocketBase source): a throttle can be scoped to one
// collection *and* one action without code: the request labels are
// `posts:create`, `*:create`, `POST /api/collections/posts/records`, ... and the
// first matching rule wins. So `posts:create` at 1/10s throttles a single
// collection's inserts while every other collection keeps working. The
// `__pbRateLimitersCleanup__` cron job (registered lazily with the first
// matched rule) prunes expired fixed-window buckets; a settings reload removes
// it again.
//
// Ferrobase mapping: `ferrobase_api::rate_limit` classifies the record routes
// with the same tags (the CRUD routes also unbind the *global* rule, exactly
// like Go's `skipGlobalRateLimit`) and applies the `{collection}:{action}` rule
// inline. `RATE_LIMITERS_CLEANUP_JOB` is the shared cron id, registered on the
// first matched request with the upstream `2 * * * *` expression.
//
// deferred: the pruned bucket store is private, so the scenario can prove the
// job is registered and runnable but cannot observe a bucket disappearing. It
// runs the job body (which must not panic) instead of waiting for its schedule.

use ferrobase_api::rate_limit::{RATE_LIMITERS_CLEANUP_EXPRESSION, RATE_LIMITERS_CLEANUP_JOB};
use ferrobase_core::settings::RateLimitRule;
use ferrobase_schema::Field;

use super::*;

// id: spec-platform-ratelimit-002
#[tokio::test]
async fn spec_platform_ratelimit_002_collection_scoped_rule_throttles_one_action() {
    let mut test = RouteTest::boot().await;
    create_base(test.test_app(), "posts", vec![Field::text("title")]).await;
    create_base(test.test_app(), "notes", vec![Field::text("title")]).await;

    // Only the collection-scoped rule is enabled: no `*:create` default, so
    // the fallback label cannot mask the per-collection behavior.
    let mut settings = (*test.app().settings()).clone();
    settings.rate_limits.enabled = true;
    settings.rate_limits.rules = vec![RateLimitRule {
        label: "posts:create".to_owned(),
        audience: String::new(),
        duration: 10,
        max_requests: 1,
    }];
    settings.rate_limits.excluded_ips.clear();
    test.test_app()
        .app()
        .save_settings(settings)
        .await
        .expect("enable the collection-scoped rule");

    test.start(|_| {}).await;

    // First create inside the window succeeds.
    let reply = test
        .post_json("/api/collections/posts/records", json!({"title": "first"}))
        .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["title"], "first");

    // The cleanup job is registered lazily by the first request that matched
    // the rule — the whole point of `initRateLimitersStore`.
    let job = test
        .app()
        .cron()
        .get(RATE_LIMITERS_CLEANUP_JOB)
        .expect("a matched rule registers the cleanup job");
    assert_eq!(job.expression(), RATE_LIMITERS_CLEANUP_EXPRESSION);
    assert_eq!(
        job.expression(),
        "2 * * * *",
        "the cleanup schedule is offset from the top of the hour"
    );
    // The job body is runnable; it is a maintenance task, not a no-op stub.
    job.run().await;
    assert!(
        test.app().cron().get(RATE_LIMITERS_CLEANUP_JOB).is_some(),
        "running the job does not unregister it"
    );

    // The second immediate posts create is throttled, with the standard 429
    // envelope and no Retry-After.
    let reply = test
        .post_json("/api/collections/posts/records", json!({"title": "second"}))
        .await;
    assert_eq!(
        reply.status,
        StatusCode::TOO_MANY_REQUESTS,
        "posts:create is limited to one request per window: {}",
        reply.text()
    );
    assert_eq!(
        reply.json(),
        json!({"status": 429, "message": "Too Many Requests.", "data": {}})
    );
    assert!(reply.header("retry-after").is_none());

    // A different collection is untouched: collection-scoped, not global.
    let reply = test
        .post_json(
            "/api/collections/notes/records",
            json!({"title": "unaffected"}),
        )
        .await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "the rule must not leak to other collections: {}",
        reply.text()
    );
    assert_eq!(reply.json()["title"], "unaffected");

    test.shutdown().await;
}
