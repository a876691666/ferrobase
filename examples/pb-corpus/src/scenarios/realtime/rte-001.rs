//! rte-001 — catch up the tracking sweep when a realtime client connects.
//!
//! source: seriousm4x/UpSnap
//!         https://github.com/seriousm4x/UpSnap/blob/14b9e031d5a97728820fd978dac2fd78fc457005/backend/pb/pb.go#L206-L216
//!         (MIT, 14b9e031d5a97728820fd978dac2fd78fc457005)
//!         api_generation: v0.23+
//! go: `OnRealtimeConnectRequest` loads the `settings_private` record with
//!     `FindFirstRecordByFilter` and, when `lazy_ping` is on and
//!     `track_ip_interval` is set, launches `iptracking.CatchUpSweep(e.App)`
//!     before `e.Next()`:
//!
//!     app.OnRealtimeConnectRequest().BindFunc(func(e *core.RealtimeConnectRequestEvent) error {
//!         settings, err := e.App.FindFirstRecordByFilter("settings_private", "")
//!         if err != nil {
//!             logging.Logger(e.App).Error("Failed to load private settings on realtime connection", "error", err)
//!         } else if settings.GetBool("lazy_ping") && settings.GetString("track_ip_interval") != "" {
//!             go iptracking.CatchUpSweep(e.App)
//!         }
//!         return e.Next()
//!     })
//!
//! rust: `on_realtime_connect` fires after the client exists and before it is
//!     registered, exactly like the Go slot. `FindFirstRecordByFilter` has no
//!     one-call Ferrobase facade, so the equivalent reads the first row of the
//!     collection through `App::db()` (the mapping the manifest note records).
//!     The scenario asserts the hook's two observable halves: the settings are
//!     what the row holds (the catch-up only runs when `lazy_ping` is on and an
//!     interval is set), and the connection still reaches the `PB_CONNECT`
//!     frame and the broker.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ferrobase_core::{ChainEvent, Error};
use ferrobase_schema::Field;
use serde_json::json;

use crate::{boot_with, create_base, post_json};

use super::{start_server, start_sse, wait_until};

// id: rte-001
#[tokio::test]
async fn rte_001_connect_hook_reads_private_settings_and_catches_up_the_sweep() {
    // (client_id, lazy_ping, track_ip_interval) for every connect.
    let observed: Arc<Mutex<Vec<String>>> = Arc::default();
    let sweeps = Arc::new(AtomicUsize::new(0));

    let log = Arc::clone(&observed);
    let sweep_count = Arc::clone(&sweeps);
    let app = boot_with(move |hooks| {
        hooks.on_realtime_connect.bind(move |event| {
            let log = Arc::clone(&log);
            let sweep_count = Arc::clone(&sweep_count);
            let client_id = event.client_id.clone();
            Box::pin(async move {
                let app = event
                    .app
                    .as_ref()
                    .and_then(|handle| handle.upgrade())
                    .ok_or_else(|| {
                        Error::Hook("the connect event carries no live app handle".to_owned())
                    })?;

                // PocketBase's `FindFirstRecordByFilter("settings_private", "")`:
                // the first row of the collection, read through the pooled
                // database handle.
                let settings = app
                    .db()
                    .with_conn(|conn| {
                        conn.query_row(
                            "SELECT lazy_ping, track_ip_interval FROM settings_private LIMIT 1",
                            [],
                            |row| Ok((row.get::<_, bool>(0)?, row.get::<_, String>(1)?)),
                        )
                    })
                    .await?;

                log.lock()
                    .expect("connect log")
                    .push(format!("{client_id}|{}|{}", settings.0, settings.1));

                // `go iptracking.CatchUpSweep(e.App)`: the compensation is
                // conditional on the two settings, exactly like Go.
                if settings.0 && !settings.1.is_empty() {
                    sweep_count.fetch_add(1, Ordering::SeqCst);
                }

                event.next().await
            })
        });
    })
    .await;

    create_base(
        &app,
        "settings_private",
        vec![Field::bool("lazy_ping"), Field::text("track_ip_interval")],
    )
    .await;

    let reply = post_json(
        &app,
        "/api/collections/settings_private/records",
        json!({ "lazy_ping": true, "track_ip_interval": "60" }),
    )
    .await;
    assert_eq!(reply.status, 200, "settings seed: {}", reply.text());
    let settings_id = reply.json()["id"].as_str().expect("settings id").to_owned();

    let server = start_server(&app).await;

    // lazy_ping on + interval set: the connect triggers the catch-up.
    let mut sse = start_sse(&server).await;
    assert_eq!(sse.status(), 200);
    let frame = sse.next_frame().await;
    assert!(
        frame.contains("event:PB_CONNECT"),
        "the connect still streams the PB_CONNECT frame: {frame:?}"
    );
    let client_id = frame
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .and_then(|data| serde_json::from_str::<serde_json::Value>(data).ok())
        .and_then(|payload| payload["clientId"].as_str().map(str::to_owned))
        .expect("the PB_CONNECT frame carries the client id");

    wait_until(|| observed.lock().expect("connect log").len() == 1).await;
    assert_eq!(
        observed.lock().expect("connect log").as_slice(),
        [format!("{client_id}|true|60")],
        "the hook read the first settings row before registration"
    );
    assert_eq!(
        sweeps.load(Ordering::SeqCst),
        1,
        "the catch-up sweep ran once"
    );
    assert!(
        app.app().realtime_broker().contains(&client_id),
        "a successful connect registers the client on the broker"
    );
    sse.close().await;

    // lazy_ping off: the same connect must not run the sweep.
    let reply = app
        .oneshot(
            http::Method::PATCH,
            &format!("/api/collections/settings_private/records/{settings_id}"),
            Some(json!({ "lazy_ping": false })),
            http::HeaderMap::new(),
        )
        .await;
    assert_eq!(reply.status, 200, "settings update: {}", reply.text());

    let mut sse = start_sse(&server).await;
    let frame = sse.next_frame().await;
    assert!(frame.contains("event:PB_CONNECT"), "{frame:?}");
    wait_until(|| observed.lock().expect("connect log").len() == 2).await;
    assert!(
        observed.lock().expect("connect log")[1].ends_with("|false|60"),
        "the hook sees the updated settings row"
    );
    assert_eq!(
        sweeps.load(Ordering::SeqCst),
        1,
        "lazy_ping=false must skip the catch-up sweep"
    );
    sse.close().await;

    server.shutdown().await;
}
