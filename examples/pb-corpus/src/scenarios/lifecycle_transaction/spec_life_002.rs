// id: spec-lifecycle-002
// pb_ref: OnBootstrapClear — core/base.go:491 (PocketBase v0.42.3)
// design intent: `OnBootstrapClear` runs before the core resources are released,
// so an extension closes its own connections and background tasks while the app
// still holds the databases. It is a no-op when the app was never bootstrapped,
// and exactly one clear event is fired per bootstrap state.
//
// 场景摘要：绑 OnBootstrapClear；boot() 后 clear_bootstrap() 断言回调 1 次，
// 且回调里 batabase handles 仍持有着（清理发生在回调之后）；再次
// clear_bootstrap() 断言仍是 1 次（幂等）；全新 app 直接
// clear_bootstrap() 断言回调 0 次。
//
// Deviation：PocketBase 在 hook 的 `e.Next()` 之后才关闭 DB，因此 handler 里
// `IsBootstrapped()` 还是 true；Ferrobase 的 `App::clear_bootstrap` 先翻
// `bootstrapped` 标志再触发 hook（`App::is_bootstrapped` 文档明确 "becomes false
// as soon as clear_bootstrap starts"），所以 handler 内观察到的是 false，而 DB
// handles 仍存在、在 hook 返回后才 quiesce。场景断言 Ferrobase 的既定顺序，并
// 把 `is_bootstrapped()==false` / `try_db().is_some()` 记为可观察差异。

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ferrobase_core::{App, Config};
use ferrobase_testkit::TempDir;

use crate::boot_with;

/// What the clear handler can see through the event handle.
#[derive(Clone, Copy, Debug)]
struct ClearObservation {
    bootstrapped: bool,
    db_handle_present: bool,
}

#[tokio::test]
async fn spec_life_002_on_bootstrap_clear_fires_once_per_bootstrap_state() {
    let calls = Arc::new(AtomicUsize::new(0));
    let observations: Arc<Mutex<Vec<ClearObservation>>> = Arc::default();
    let (counter, log) = (Arc::clone(&calls), Arc::clone(&observations));
    let app = boot_with(move |hooks| {
        hooks.on_bootstrap_clear.bind(move |event| {
            counter.fetch_add(1, Ordering::SeqCst);
            let (bootstrapped, db_handle_present) = event
                .app
                .as_ref()
                .and_then(|handle| handle.upgrade())
                .map(|app| (app.is_bootstrapped(), app.try_db().is_some()))
                .unwrap_or((false, false));
            log.lock()
                .expect("bootstrap-clear log")
                .push(ClearObservation {
                    bootstrapped,
                    db_handle_present,
                });
            Ok(())
        });
    })
    .await;

    // The initial bootstrap must not fire the clear hook.
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "the first bootstrap does not clear a previous state"
    );

    app.app().clear_bootstrap().await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "clear_bootstrap fires OnBootstrapClear exactly once"
    );
    let observed = observations.lock().expect("bootstrap-clear log").clone();
    assert_eq!(observed.len(), 1);
    assert!(
        observed[0].db_handle_present,
        "the database handles are released only after the hook returns"
    );
    assert!(
        !observed[0].bootstrapped,
        "Ferrobase flips IsBootstrapped before the hook (documented deviation)"
    );
    assert!(!app.app().is_bootstrapped());
    assert!(
        app.app().try_db().is_some(),
        "clear_bootstrap quiesces the handles instead of dropping them"
    );

    // A second clear has nothing to release: still exactly one callback.
    app.app().clear_bootstrap().await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // A brand-new, never-bootstrapped app is a no-op (PocketBase's
    // `if !app.IsBootstrapped() { return }`).
    let temp = TempDir::new("pb-corpus-spec-life-002").expect("create the data directory");
    let mut fresh = App::new(Config::new(
        temp.path().join("pb_data"),
        SocketAddr::from(([127, 0, 0, 1], 0)),
        true,
    ));
    let fresh_calls = Arc::new(AtomicUsize::new(0));
    let fresh_counter = Arc::clone(&fresh_calls);
    fresh.hooks_mut().on_bootstrap_clear.bind(move |_event| {
        fresh_counter.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    fresh.clear_bootstrap().await;
    assert_eq!(
        fresh_calls.load(Ordering::SeqCst),
        0,
        "clear_bootstrap on an unbootstrapped app must not fire the hook"
    );
}
