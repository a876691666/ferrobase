// id: js-013
// source: secanis/stjorna
//         https://github.com/secanis/stjorna/blob/c26cab0dc681fe82e912d1b3d875128806bde58d/pocketbase/pb_hooks/setup.pb.js#L52-L64
//         (AGPL-3.0-only, c26cab0dc681fe82e912d1b3d875128806bde58d)
// go: behaviour summary only (AGPL source: no code text). The hook file prints a
//     bootstrap banner when the app finished bootstrapping, and the same module
//     mounts a public setup-status route reporting whether the instance is
//     already configured.
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: `onBootstrap` → `hooks.on_bootstrap` (bound before `bootstrap()`, the
// composition-root point); the route is a `RouteTable` entry mounted on the same
// `ServerBuilder` that runs the lifecycle. The banner is a process-level value
// the hook sets; the route reports it plus `App::is_bootstrapped()`, which is the
// state the JS hook checked.
//
// The scenario runs the real serve lifecycle (`start_server`) so the assertion
// covers the order the JS relies on: bootstrap hook first, route answering
// afterwards.

use std::sync::Mutex;

use ferrobase_testkit::request;
use http::{HeaderMap, Method};

use super::*;

/// The banner the bootstrap hook publishes.
static BANNER: Mutex<Option<String>> = Mutex::new(None);

/// `GET /api/setup/status`.
async fn setup_status(context: RouteContext) -> Result<Response, ApiError> {
    let banner = BANNER.lock().expect("banner lock").clone();
    Ok(Response::json(json!({
        "bootstrapped": context.app().is_bootstrapped(),
        "banner": banner,
    })))
}

#[tokio::test]
async fn js_013_bootstrap_banner_and_setup_status_route() {
    let app = boot_with(|hooks| {
        hooks.on_bootstrap.bind(|_event| {
            *BANNER.lock().expect("banner lock") = Some("stjorna is ready".to_owned());
            Ok(())
        });
    })
    .await;

    // The bootstrap hook ran before the server was started (PocketBase's
    // `onBootstrap` point).
    app.events().assert_contains("on_bootstrap");
    assert_eq!(
        BANNER.lock().expect("banner lock").as_deref(),
        Some("stjorna is ready")
    );

    let server = start_server(app.app_arc(), |builder| {
        builder.route_table().get("/api/setup/status", setup_status);
    })
    .await;

    let reply = request(
        &server.base_url(),
        Method::GET,
        "/api/setup/status",
        None,
        HeaderMap::new(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["bootstrapped"], json!(true));
    assert_eq!(body["banner"], json!("stjorna is ready"));

    server.shutdown().await;
    app.events().assert_contains("on_terminate");
}
