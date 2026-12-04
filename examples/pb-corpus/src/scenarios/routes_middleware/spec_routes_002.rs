// id: spec-lifecycle-005
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/serve.go#L221
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: apis/serve.go:221 (`ServeEvent` carries `InstallerFunc`,
//         `StartBannerFunc` and `UIExtensions` for the same hook that mounts
//         routes).
//
// design intent (from the PocketBase source): the same `ServeEvent` that
// exposes the router also carries the startup UI seams. Setting
// `e.InstallerFunc = nil` on a data dir without a superuser skips the
// first-run installer page, and `e.StartBannerFunc` lets an embedder replace
// the printed startup banner. Tests rely on the first one: `pb_test` starts the
// server with the installer disabled so `GET /_/` is the ordinary dashboard.
//
// Ferrobase mapping: `ServerBuilder::installer(bool)` feeds
// `ServeEvent::installer`, and `ServeEvent::banner` is a mutable `String` the
// hook may replace (the builder logs it next to the bound address). The
// dashboard is always served from the embedded `ferrobase-ui` router, so there
// is no separate installer page to suppress: `GET /_/` answers the dashboard
// shell whether or not a superuser exists.
//
// deferred: `InstallerFunc`/`StartBannerFunc` have no callback type in
// Ferrobase. The observable contract is kept as *metadata* — the hook reads
// `installer`, writes `banner` — instead of invoking/replacing closures. The
// installer page itself does not exist, which is why the assertion below is
// "the dashboard index is served" rather than "the installer HTML is absent".

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use ferrobase_api::server::ServeEvent;

use super::*;

// id: spec-lifecycle-005
#[tokio::test]
async fn spec_lifecycle_005_on_serve_skips_the_installer_and_sets_the_banner() {
    let mut test = RouteTest::boot().await;
    // The point of the upstream test setup: a data dir that has no superuser
    // yet would otherwise enter the first-run installer flow.
    assert_eq!(
        count_rows(test.app(), "_superusers").await,
        0,
        "the scenario starts on a data dir without a superuser"
    );

    let banner_calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::new(Mutex::new(None::<(bool, String)>));

    let hook_calls = Arc::clone(&banner_calls);
    let hook_observed = Arc::clone(&observed);
    test.start_with(move |builder| {
        // PocketBase's `e.InstallerFunc = nil`.
        builder.installer(false);
        builder.on_serve(move |event: &mut ServeEvent<'_>| {
            hook_calls.fetch_add(1, Ordering::SeqCst);
            *event.banner = "ferrobase corpus: dashboard ready".to_owned();
            *hook_observed.lock().expect("banner observation slot") =
                Some((event.installer, event.banner.clone()));
            Ok(())
        });
    })
    .await;

    let (installer, banner) = observed
        .lock()
        .expect("banner observation slot")
        .take()
        .expect("OnServe must run during startup");
    assert!(
        !installer,
        "`builder.installer(false)` is the nil InstallerFunc equivalent"
    );
    assert_eq!(
        banner, "ferrobase corpus: dashboard ready",
        "the hook owns the startup banner (StartBannerFunc equivalent)"
    );
    assert_eq!(
        banner_calls.load(Ordering::SeqCst),
        1,
        "the banner seam must fire exactly once per serve"
    );

    // Without the installer page, `/_/` is the ordinary embedded dashboard.
    let reply = test.get("/_/").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    let body = reply.text();
    assert!(
        body.contains("<title>Ferrobase</title>"),
        "`/_/` must serve the dashboard index, not an installer page: {body}"
    );
    assert!(
        reply.header("content-security-policy").is_some(),
        "the dashboard route still carries its CSP"
    );

    // The app itself is a normal guest app: the public liveness probe answers.
    let reply = test.get("/api/health").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.json(),
        json!({"code": 200, "message": "API is healthy.", "data": {}})
    );

    test.shutdown().await;
}
