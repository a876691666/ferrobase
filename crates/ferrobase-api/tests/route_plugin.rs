//! API-level `RoutePlugin` integration: pre-bind routes and an `OnServe` hook.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ferrobase_api::server::{RoutePlugin, RouteSpec, ServerBuilder};
use ferrobase_core::{App, Config};
use http_body_util::BodyExt;
use tower::ServiceExt;

fn unique_dir(label: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "ferrobase-route-plugin-{label}-{}-{nanos}",
        std::process::id()
    ))
}

struct PingPlugin;

impl RoutePlugin for PingPlugin {
    fn name(&self) -> &str {
        "ping"
    }

    fn routes(&self) -> Vec<RouteSpec> {
        vec![RouteSpec::get("/plugin/ping", ping).named("plugin.ping")]
    }

    fn on_serve(
        &self,
        event: &mut ferrobase_api::server::ServeEvent<'_>,
    ) -> Result<(), ferrobase_api::error::ApiError> {
        assert!(event.local_addr().is_some());
        event
            .routes
            .get("/plugin/on-serve", on_serve_ping)
            .named("plugin.on-serve");
        Ok(())
    }
}

async fn ping() -> &'static str {
    "pong"
}

async fn on_serve_ping() -> &'static str {
    "on-serve"
}

async fn request(router: axum::Router, path: &str) -> (StatusCode, String) {
    let response = router
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .expect("response");
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

#[tokio::test]
async fn route_plugin_installs_routes_and_runs_on_serve() {
    let dir = unique_dir("ping");
    let config = Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
    let app = Arc::new(App::new(config));
    let mut builder = ServerBuilder::new(app);
    builder.route_plugin(PingPlugin);

    let manifest = builder.manifest();
    assert!(
        manifest
            .entries()
            .iter()
            .any(|entry| entry.path == "/plugin/ping"
                && entry.name.as_deref() == Some("plugin.ping"))
    );

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (router, _log, _listener) = builder
        .prepare_with_listener(listener)
        .await
        .expect("prepare router");
    assert_eq!(
        request(router.clone(), "/plugin/ping").await,
        (StatusCode::OK, "pong".into())
    );
    assert_eq!(
        request(router, "/plugin/on-serve").await,
        (StatusCode::OK, "on-serve".into())
    );
}
