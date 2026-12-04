// id: spec-lifecycle-001
// pb_ref: OnBootstrap — core/base.go:424 (PocketBase v0.42.3)
// design intent: `OnBootstrap` is the extension entry point that runs after the
// databases, settings, collections and PocketBase's own system migrations are
// ready — the place an extension creates its tables, registers cron jobs or
// warms caches. It fires on **every** `Bootstrap()` call, including a
// re-bootstrap, and never once-per-process.
//
// 场景摘要：绑 OnBootstrap 计数；boot() 成功后断言回调恰 1 次，且此刻
// `data.db` 可执行 `SELECT 1`、settings 已发布；再对同一个 app 调
// bootstrap() 断言计数为 2（而不是被去重）。
//
// Deviation：Ferrobase 的生命周期钩子是同步 `Hook`，首个 bootstrap 时 router
// 还没安装 self handle，因此 `BootstrapEvent::app` 为 `None`，handler 内拿不到
// `app.db()` / `app.settings()`（hook 本身在 core 资源初始化之后触发）。场景把
// "回调内资源可用" 断言为 "bootstrap 返回时（即同步 hook 返回后的同一生命周期
// 点）资源可用"，并显式断言 handler 观察到的是文档化的 pre-router 状态。

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ferrobase_core::{App, Config};
use ferrobase_testkit::TempDir;

use crate::boot_with;

/// One hook observation, recorded from inside the synchronous handler.
#[derive(Clone, Debug)]
struct BootstrapObservation {
    stamp: i64,
    had_app_handle: bool,
}

#[tokio::test]
async fn spec_life_001_on_bootstrap_runs_once_per_boot_after_resources_are_ready() {
    // Phase 1 — the corpus harness `boot_with` calls the same `App::bootstrap`
    // that production `main.go` uses, so the extension sees exactly one event.
    let harness_calls = Arc::new(AtomicUsize::new(0));
    let harness_log: Arc<Mutex<Vec<BootstrapObservation>>> = Arc::default();
    let (calls, log) = (Arc::clone(&harness_calls), Arc::clone(&harness_log));
    let app = boot_with(move |hooks| {
        hooks.on_bootstrap.bind(move |event| {
            calls.fetch_add(1, Ordering::SeqCst);
            log.lock()
                .expect("bootstrap log")
                .push(BootstrapObservation {
                    stamp: event.at.timestamp(),
                    had_app_handle: event.app.is_some(),
                });
            Ok(())
        });
    })
    .await;

    assert_eq!(
        harness_calls.load(Ordering::SeqCst),
        1,
        "OnBootstrap must run exactly once for the first boot"
    );
    let observations = harness_log.lock().expect("bootstrap log").clone();
    assert_eq!(observations.len(), 1);
    assert!(observations[0].stamp > 0, "the event carries a timestamp");
    assert!(
        !observations[0].had_app_handle,
        "the first bootstrap runs before the router installs a self handle"
    );

    // The hook runs at the end of bootstrap, so the resources it is documented
    // to use are live as soon as bootstrap returns.
    assert!(app.app().is_bootstrapped());
    let one: i64 = app
        .app()
        .db()
        .with_conn(|conn| conn.query_row("SELECT 1", [], |row| row.get(0)))
        .await
        .expect("the database opened before on_bootstrap ran");
    assert_eq!(one, 1);
    let settings = app.app().settings();
    assert!(
        !settings.meta.app_name.is_empty() && !settings.meta.app_url.is_empty(),
        "the settings snapshot was loaded before on_bootstrap ran"
    );
    assert!(app.data_dir().join("data.db").is_file());

    // Phase 2 — PocketBase re-runs OnBootstrap for every `Bootstrap()` call.
    // A directly built `App` is used because re-bootstrapping needs `&mut App`.
    let temp = TempDir::new("pb-corpus-spec-life-001").expect("create the data directory");
    let config = Config::new(
        temp.path().join("pb_data"),
        SocketAddr::from(([127, 0, 0, 1], 0)),
        true,
    )
    .with_public_dir(temp.path().join("pb_public"));
    let mut rebootstrap = App::new(config);
    let rebootstrap_calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&rebootstrap_calls);
    rebootstrap.hooks_mut().on_bootstrap.bind(move |_event| {
        counter.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });

    rebootstrap.bootstrap().await.expect("first bootstrap");
    assert_eq!(rebootstrap_calls.load(Ordering::SeqCst), 1);
    assert!(rebootstrap.is_bootstrapped());
    let probe: i64 = rebootstrap
        .db()
        .with_conn(|conn| conn.query_row("SELECT 1", [], |row| row.get(0)))
        .await
        .expect("first bootstrap opened the database");
    assert_eq!(probe, 1);
    assert!(!rebootstrap.settings().meta.app_name.is_empty());

    rebootstrap.bootstrap().await.expect("re-bootstrap");
    assert_eq!(
        rebootstrap_calls.load(Ordering::SeqCst),
        2,
        "a second Bootstrap() must fire OnBootstrap again, not be de-duplicated"
    );
    assert!(
        rebootstrap.is_bootstrapped(),
        "the re-bootstrapped app is live"
    );
}
