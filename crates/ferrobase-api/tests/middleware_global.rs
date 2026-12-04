//! 全局环绕中间件：手工写法先验证能力存在。
//!
//! `RouteTable::bind_func` 是根中间件入口（`route.rs:779`），`RouteEvent`
//! 带 `app` / `request` / `continuation`，等价于 PocketBase 的
//! `ServeEvent.Router.BindFunc`。这个文件先证明底层能力可用，
//! `#[middleware]` 宏要生成的就是这种形状。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ferrobase_api::server::ServerBuilder;
use ferrobase_core::{App, Config};
use std::net::SocketAddr;

fn test_app() -> Arc<App> {
    Arc::new(App::new(Config::new(
        std::env::temp_dir().join("ferrobase-middleware-global-test"),
        SocketAddr::from(([127, 0, 0, 1], 0)),
        true,
    )))
}

#[test]
fn a_root_middleware_can_be_registered() {
    let mut builder = ServerBuilder::new(test_app());
    let hits = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&hits);

    builder.route_table().bind_func(move |event| {
        let counter = Arc::clone(&counter);
        async move {
            counter.fetch_add(1, Ordering::Relaxed);
            event.next().await
        }
    });

    assert_eq!(
        builder.route_table().middleware_count(),
        1,
        "the root middleware must be recorded"
    );
}

#[test]
fn several_root_middlewares_stack() {
    let mut builder = ServerBuilder::new(test_app());
    for _ in 0..3 {
        builder
            .route_table()
            .bind_func(|event| async move { event.next().await });
    }
    assert_eq!(builder.route_table().middleware_count(), 3);
}

#[test]
fn a_fresh_builder_has_no_middleware() {
    let mut builder = ServerBuilder::new(test_app());
    assert_eq!(builder.route_table().middleware_count(), 0);
}
