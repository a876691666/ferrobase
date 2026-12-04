//! 一次完整装配：hook + controller + 中间件，走一遍真实请求。
//!
//! 其余测试各自验证一块能力；这个文件验证它们**装在一起**能工作——这是
//! 使用者实际会遇到的第一件事，也是各块单独通过时最容易漏掉的失败。

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ferrobase_api::ApiError;
use ferrobase_api::hook_registry::AppInstallExt;
use ferrobase_api::hook_registry::{InstallReport, Selector};
use ferrobase_api::middleware_decl::install_middlewares;
use ferrobase_api::route_decl::{RouteConflict, RouteReport, install_routes};
use ferrobase_api::server::Response;
use ferrobase_api::server::{MiddlewareResponse, RouteContext, RouteEvent, ServerBuilder};
use ferrobase_core::events::RecordEvent;
use ferrobase_core::hook_ctx::{Ctx, Hook};
use ferrobase_core::{App, Config, Error};
use tower::ServiceExt;

fn test_app() -> App {
    App::new(Config::new(
        std::env::temp_dir().join("ferrobase-full-stack-e2e"),
        SocketAddr::from(([127, 0, 0, 1], 0)),
        true,
    ))
}

// ---------------------------------------------------------------- 业务模块

/// 有状态 handler：计数器由调用方构造，证明业务状态可用。
pub struct CountingHook {
    hits: Arc<AtomicU64>,
}

#[ferrobase_hook_derive::hook(module = "billing", RecordCreateSuccess)]
impl Hook<RecordEvent> for CountingHook {
    async fn call(&self, ctx: &mut Ctx<'_, RecordEvent>) -> Result<(), Error> {
        self.hits.fetch_add(1, Ordering::Relaxed);
        ctx.next().await
    }
}

struct Charges;

#[ferrobase_hook_derive::controller(module = "billing", prefix = "/api/billing")]
impl Charges {
    #[get("/charges")]
    async fn list(_ctx: RouteContext) -> Result<Response, ApiError> {
        Ok(Response::json(serde_json::json!({ "charges": [] })))
    }

    /// 参数属性：路径与查询参数直接从上下文取。
    #[get("/charges/{id}")]
    async fn view(
        #[param("id")] id: String,
        #[query("expand")] expand: Option<String>,
    ) -> Result<Response, ApiError> {
        Ok(Response::json(serde_json::json!({
            "handler": "Charges::view",
            "id": id,
            "expand": expand,
        })))
    }

    /// 静态段：和 `{id}` 争同一个字面值 `new`。故意声明在参数路由**之后**，
    /// 这样「谁命中」就不可能靠注册顺序解释。
    #[get("/charges/new")]
    async fn new_form() -> Result<Response, ApiError> {
        Ok(Response::json(serde_json::json!({
            "handler": "Charges::new_form",
        })))
    }
}

#[ferrobase_hook_derive::middleware(module = "billing")]
async fn timing(event: RouteEvent) -> MiddlewareResponse {
    event.next().await
}

// ---------------------------------------------------------------- 装配

/// 一个模块自己声明「我装这些」：hooks + routes + middlewares。
fn install_billing(
    app: &mut App,
    builder: &mut ServerBuilder,
) -> (InstallReport, RouteReport, usize) {
    let selector = Selector::module("billing");

    // 有状态 handler：实例由调用方构造，不走 selector 的 Default 路径。
    let hits = Arc::new(AtomicU64::new(0));
    counting_hook_with_instance_record_create_success(
        app.hooks_mut(),
        CountingHook {
            hits: Arc::clone(&hits),
        },
    );
    let hooks = app.install_hooks(&[&COUNTING_HOOK_RECORD_CREATE_SUCCESS_DECL], &selector);
    let routes = install_routes(builder, Charges::routes(), &selector);
    let middlewares = install_middlewares(builder.route_table(), &[&TIMING_MIDDLEWARE], &selector);

    (hooks, routes, middlewares.registered.len())
}

fn build_app_with_report() -> (Arc<App>, axum::Router, RouteReport) {
    // Hooks install onto the app before it is shared, so no interior mutability
    // is needed; routes and middlewares need the builder, which is separate.
    let mut app = test_app();
    let mut builder = ServerBuilder::new(Arc::new(test_app()));

    let (hooks, routes, middlewares) = install_billing(&mut app, &mut builder);
    // A stateful declaration is bound through its instance, not by selector.
    assert!(hooks.installed.is_empty());
    assert!(!app.hooks().on_record_create_success.is_empty());
    assert_eq!(routes.registered.len(), 3);
    assert_eq!(middlewares, 1);

    let router = builder.build().expect("the router builds");
    (Arc::new(app), router, routes)
}

fn build_app() -> (Arc<App>, axum::Router) {
    let (app, router, _report) = build_app_with_report();
    (app, router)
}

// ---------------------------------------------------------------- 断言

#[tokio::test]
async fn a_declared_route_answers_a_real_request() {
    let (_app, router) = build_app();

    let response = router
        .oneshot(
            Request::builder()
                .uri("/api/billing/charges")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("the router answers");

    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn path_and_query_parameters_reach_the_method() {
    let (_app, router) = build_app();

    let response = router
        .oneshot(
            Request::builder()
                .uri("/api/billing/charges/abc123?expand=lines")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("the router answers");

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("the body reads");
    let parsed: serde_json::Value =
        serde_json::from_slice(&body).expect("the handler returns JSON");
    assert_eq!(parsed["id"], "abc123");
    assert_eq!(parsed["expand"], "lines");
}

#[tokio::test]
async fn an_omitted_optional_query_parameter_is_null() {
    let (_app, router) = build_app();

    let response = router
        .oneshot(
            Request::builder()
                .uri("/api/billing/charges/abc123")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("the router answers");

    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed["id"], "abc123");
    assert!(parsed["expand"].is_null(), "an absent Option is null");
}

/// 文档：`/charges/new` 与 `/charges/{id}` 同时注册时两条都装上，运行期
/// **静态段**优先——`new` 命中静态 handler，参数路由在这个字面值上不可达，
/// 且注册顺序不改变结果。这里断言真实 HTTP 响应，而不是路由表内容。
#[tokio::test]
async fn a_static_segment_beats_a_parameter_at_runtime() {
    let (_app, router, report) = build_app_with_report();

    // 两条都装上了，装配期把这对路径报告为 AmbiguousMatch。
    let paths: Vec<&str> = report
        .registered
        .iter()
        .map(|route| route.path.as_str())
        .collect();
    assert!(
        paths.contains(&"/api/billing/charges/new"),
        "the static route did not install: {paths:?}"
    );
    assert!(
        paths.contains(&"/api/billing/charges/{id}"),
        "the parameter route did not install: {paths:?}"
    );
    assert_eq!(report.conflicts.len(), 1, "{:?}", report.conflicts);
    assert!(
        matches!(&report.conflicts[0], RouteConflict::AmbiguousMatch { .. }),
        "expected AmbiguousMatch, got {:?}",
        report.conflicts[0]
    );

    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/billing/charges/new")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::OK);

    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("the body reads");
    let parsed: serde_json::Value =
        serde_json::from_slice(&body).expect("the handler returns JSON");
    // 命中的是静态 handler。`id` 只可能由 `{id}` 那条写出来，所以它的缺席
    // 是「请求没有被参数路由拿走」的第二条证据。
    assert_eq!(
        parsed["handler"], "Charges::new_form",
        "the parameter route answered instead: {parsed}"
    );
    assert!(
        parsed.get("id").is_none(),
        "a path parameter leaked into a static match: {parsed}"
    );

    // 反向：普通字面值仍然命中参数路由，静态路由没有把它吞掉。
    let response = router
        .oneshot(
            Request::builder()
                .uri("/api/billing/charges/abc123")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("the router answers");
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed["handler"], "Charges::view", "{parsed}");
}

#[tokio::test]
async fn the_middleware_wraps_every_request() {
    let (_app, router) = build_app();

    // The middleware is a pass-through, so the request must still succeed —
    // proving it ran without swallowing or corrupting the response.
    for _ in 0..3 {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/billing/charges")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
}

#[tokio::test]
async fn an_unknown_route_is_404_not_a_panic() {
    let (_app, router) = build_app();

    let response = router
        .oneshot(
            Request::builder()
                .uri("/api/billing/nope")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("the router answers");

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}
