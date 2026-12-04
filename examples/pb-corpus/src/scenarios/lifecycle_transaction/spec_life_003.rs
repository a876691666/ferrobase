// id: spec-lifecycle-004
// pb_ref: OnTerminate — core/base.go:844 (PocketBase v0.42.3; Restart() at
// core/base.go:832)
// design intent: `OnTerminate` is the graceful-shutdown slot for SIGTERM and for
// `app.Restart()`; the handler flushes buffers/closes resources and can read
// `e.IsRestart` to tell a redeploy apart from a real stop. The hook runs before
// the core resources are released and exactly once per process.
//
// 场景摘要：绑 OnTerminate 记录回调顺序；正常 terminate 断言回调恰 1 次、
// 回调内 app 仍 bootstrapped 且 DB handles 仍在、返回后才是未 bootstrapped 且
// handle 已 quiesce；再次 terminate 断言不重复回调。
//
// Deviation：Ferrobase 的 `TerminateEvent` 没有 `IsRestart`，也没有进程内
// `Restart()` 的失败回退路径（`life-005`/`life-010` 记录了同一差异）。因此
// "restart 分支 `is_restart==true`" 不可达，场景断言可执行的那一半：
// exactly-once、hook 先于资源释放、以及幂等；`is_restart==false` 的正常关闭语义
// 就是这里唯一存在的那条路径。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::boot_with;

/// What the terminate handler can observe before cleanup runs.
#[derive(Clone, Copy, Debug)]
struct TerminateObservation {
    bootstrapped: bool,
    db_handle_present: bool,
    had_app_handle: bool,
}

#[tokio::test]
async fn spec_life_003_on_terminate_fires_once_before_resources_are_released() {
    let calls = Arc::new(AtomicUsize::new(0));
    let observations: Arc<Mutex<Vec<TerminateObservation>>> = Arc::default();
    let (counter, log) = (Arc::clone(&calls), Arc::clone(&observations));
    let app = boot_with(move |hooks| {
        hooks.on_terminate.bind(move |event| {
            counter.fetch_add(1, Ordering::SeqCst);
            let observation = event
                .app
                .as_ref()
                .and_then(|handle| handle.upgrade())
                .map(|app| TerminateObservation {
                    bootstrapped: app.is_bootstrapped(),
                    db_handle_present: app.try_db().is_some(),
                    had_app_handle: true,
                })
                .unwrap_or(TerminateObservation {
                    bootstrapped: false,
                    db_handle_present: false,
                    had_app_handle: false,
                });
            log.lock().expect("terminate log").push(observation);
            Ok(())
        });
    })
    .await;

    assert_eq!(calls.load(Ordering::SeqCst), 0);
    // `App::terminate` is the production grace-shutdown path; it keeps the
    // router-installed self handle, so the handler sees PocketBase's `e.App`.
    // (`TestApp::shutdown` clears the weak handle first so the testkit can
    // unwrap the `Arc`, which is the harness teardown path, not the server's.)
    app.app().terminate().await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "OnTerminate fires exactly once on the terminate path"
    );

    let observed = observations.lock().expect("terminate log").clone();
    assert_eq!(observed.len(), 1);
    assert!(
        observed[0].had_app_handle,
        "the terminate event carries e.App"
    );
    assert!(
        observed[0].bootstrapped && observed[0].db_handle_present,
        "the handler runs before bootstrap state and database handles are released"
    );

    assert!(!app.app().is_bootstrapped());
    assert!(
        app.app().try_db().is_some(),
        "terminate quiesces the database handle in place after the hook returned"
    );

    // A second terminate is a no-op (the `terminated` guard) and must not fire
    // the hook a second time.
    app.app().terminate().await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
