// id: mail-009
// source: seriousm4x/UpSnap https://github.com/seriousm4x/UpSnap (MIT, 14b9e031d5a97728820fd978dac2fd78fc457005)
// go: `SetPingJobs` removes every previously registered ping job
//     (`CronPing.Remove(job.ID)`), loads the private settings record and calls
//     `CronPing.AddFunc(record.GetString("interval"), ..)`. The job body skips
//     the ping when no realtime client is connected and `lazy_ping` is on.
//     Forward mapping: `CronPing.Remove`/`AddFunc` -> `Scheduler::remove_all`
//     + `Scheduler::add`, the settings record read -> the real HTTP record API,
//     `SubscriptionsBroker().Clients()` -> `app.realtime_broker().clients()`.
//
// The scenario rebuilds the scheduler from the stored settings record twice:
// once with `lazy_ping` on (no realtime clients, so the body is a no-op) and
// once after the record is updated to `lazy_ping = false` (the body runs). Both
// times the old job registry is replaced rather than extended, matching
// `Remove`-then-`Add`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ferrobase_schema::Field;
use http::{HeaderMap, Method};
use serde_json::json;

use crate::{boot, create_base, get, post_json};

#[tokio::test]
async fn mail_009() {
    let app = boot().await;
    create_base(
        &app,
        "settings_private",
        vec![Field::text("interval"), Field::bool("lazy_ping")],
    )
    .await;

    // A stale job from the previous settings rebuild.
    app.app()
        .cron()
        .add("stale-ping", "0 0 * * *", || async {})
        .expect("seed the stale job");

    let reply = post_json(
        &app,
        "/api/collections/settings_private/records",
        json!({ "interval": "*/10 * * * *", "lazy_ping": true }),
    )
    .await;
    assert_eq!(reply.status, 200, "create response: {}", reply.text());
    let settings_id = reply.json()["id"]
        .as_str()
        .expect("settings record id")
        .to_owned();

    let pings = Arc::new(AtomicUsize::new(0));
    let rebuild = |expression: &str, lazy: bool, pings: &Arc<AtomicUsize>| {
        // CronPing.Remove(job.ID) for every previous entry.
        app.app().cron().remove_all();
        let counter = Arc::clone(pings);
        let app_handle = app.app_arc();
        app.app()
            .cron()
            .add("ping", expression, move || {
                let counter = Arc::clone(&counter);
                let app = Arc::clone(&app_handle);
                async move {
                    let realtime_clients = app.realtime_broker().clients().len();
                    if realtime_clients == 0 && lazy {
                        return;
                    }
                    counter.fetch_add(1, Ordering::SeqCst);
                }
            })
            .expect("CronPing.AddFunc equivalent");
    };

    // First rebuild: `lazy_ping` is on and no realtime client is connected.
    let reply = get(
        &app,
        &format!("/api/collections/settings_private/records/{settings_id}"),
    )
    .await;
    assert_eq!(reply.status, 200, "view response: {}", reply.text());
    let stored = reply.json();
    let interval = stored["interval"]
        .as_str()
        .expect("interval field")
        .to_owned();
    assert_eq!(interval, "*/10 * * * *");
    let lazy_ping = stored["lazy_ping"].as_bool().expect("lazy_ping field");
    assert!(lazy_ping);

    rebuild(&interval, lazy_ping, &pings);
    assert_eq!(
        app.app().cron().total(),
        1,
        "the rebuild replaced the registry instead of adding to it"
    );
    assert!(app.app().cron().get("stale-ping").is_none());
    let ping = app.app().cron().get("ping").expect("the rebuilt job");
    assert_eq!(ping.expression(), "*/10 * * * *");
    ping.run().await;
    assert_eq!(
        pings.load(Ordering::SeqCst),
        0,
        "lazy_ping with no realtime clients skips the job body"
    );

    // Update the settings record and rebuild again: now the body runs.
    let reply = app
        .oneshot(
            Method::PATCH,
            &format!("/api/collections/settings_private/records/{settings_id}"),
            Some(json!({ "lazy_ping": false })),
            HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "update response: {}", reply.text());
    assert_eq!(reply.json()["lazy_ping"], false);

    rebuild(&interval, false, &pings);
    assert_eq!(app.app().cron().total(), 1);
    app.app()
        .cron()
        .get("ping")
        .expect("the rebuilt job")
        .run()
        .await;
    assert_eq!(
        pings.load(Ordering::SeqCst),
        1,
        "with lazy_ping off the rebuilt job pings once"
    );
}
