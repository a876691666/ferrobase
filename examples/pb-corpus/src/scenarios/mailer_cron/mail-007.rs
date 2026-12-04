// id: mail-007
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// go: `__pbCronStart__` is an `OnServe` hook with `Priority: 999` that calls
//     `app.Cron().Start()`; `__pbCronStop__` is an `OnBootstrapClear` hook with
//     the same priority that calls `app.Cron().Stop()`. The ticker is therefore
//     owned by the serve lifecycle, not by bootstrap.
//     Forward mapping: `Cron().Start`/`Stop` -> `App::start_cron`/`stop_cron`
//     (the `ServerBuilder` serve lifecycle calls the same pair).
//
// The scenario drives the two lifecycle bodies directly, as the manifest note
// allows: the scheduler is not running after bootstrap, `start_cron` makes it
// fire a due job, and `stop_cron` leaves it silent. The tick interval is
// shortened so the test observes a real tick without waiting for a minute.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::boot;

/// Short tick interval for the test (the production default is one minute).
const TICK: Duration = Duration::from_millis(10);

#[tokio::test]
async fn mail_007() {
    let app = boot().await;
    assert!(
        !app.app().cron().has_started(),
        "bootstrap registers the jobs but does not start the ticker"
    );
    app.app().cron().set_interval(TICK);

    let runs = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&runs);
    app.app()
        .cron()
        .add("heartbeat", "* * * * *", move || {
            let counter = Arc::clone(&counter);
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
            }
        })
        .expect("register the heartbeat job");

    // `OnServe` priority 999: start the ticker on the running runtime.
    app.app().start_cron().expect("start on the serve path");
    assert!(app.app().cron().has_started());

    tokio::time::sleep(TICK * 20).await;
    assert!(
        runs.load(Ordering::SeqCst) >= 1,
        "the started ticker fires the due job"
    );

    // `OnBootstrapClear`: stop the ticker.
    app.app().stop_cron();
    assert!(!app.app().cron().has_started());
    let after_stop = runs.load(Ordering::SeqCst);

    tokio::time::sleep(TICK * 20).await;
    assert_eq!(
        runs.load(Ordering::SeqCst),
        after_stop,
        "a stopped scheduler never fires again"
    );
}
