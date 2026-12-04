// id: life-015
// source: rubenbe/opensoho
//         https://github.com/rubenbe/opensoho/blob/aec0b6bfba6ce2fb1f1b5b82afb2d3fb9babb664/opensoho.go#L3825-L3848
//         (AGPL-3.0-only, aec0b6bfba6ce2fb1f1b5b82afb2d3fb9babb664)
// license: AGPL-3.0-only, commit aec0b6bfba6ce2fb1f1b5b82afb2d3fb9babb664
// pb_ref: opensoho.go:3825-3848 (`ServeEvent.UIExtensions` append plus a
//         `Router.BindFunc` cache middleware). AGPL source: behaviour summary
//         only, no quoted code.
//
// design intent (from the PocketBase source; AGPL so summarised, not quoted):
// the extension appends one admin UI extension and binds a root middleware that
// stamps the cache policy on every served asset, so the dashboard discovers the
// extension and reverse proxies can cache the responses.
//
// Ferrobase mapping: `ServeEvent::add_ui_extension` is the name-only UI
// extension surface (Ferrobase has no JS dashboard runtime), and
// `ServeEvent::routes.bind_func` is the root `Router.BindFunc` band. The
// scenario records the extension list from the same `OnServe` event and asserts
// the middleware header on both a built-in route and a mounted static file.
//
// deferred: the dashboard JS runtime that would load the extension (ADR 0007);
// the name and the middleware are observable.

use std::sync::{Arc, Mutex};

use http::{Method, StatusCode};

use super::start_server;

#[tokio::test]
async fn life_015_ui_extension_and_global_cache_middleware() {
    let app = crate::boot().await;
    let assets = app.app().config().public_dir.clone();
    std::fs::create_dir_all(&assets).expect("create the asset root");
    std::fs::write(assets.join("app.js"), "console.log(\"assets\");\n").expect("write the asset");

    let extensions = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured = Arc::clone(&extensions);
    let dir = assets.clone();
    let server = start_server(app.app_arc(), move |builder| {
        builder.on_serve(move |event| {
            event.add_ui_extension("opensoho-cache");
            // `Router.BindFunc`: a global cache header for GET responses.
            event.routes.bind_func(|event| {
                let method = event.method().clone();
                async move {
                    let mut response = event.next().await;
                    if method == Method::GET {
                        response.headers_mut().insert(
                            "cache-control",
                            "public, max-age=1209600".parse().expect("cache header"),
                        );
                    }
                    response
                }
            });
            event.routes.static_dir("/assets", dir.clone());
            *captured.lock().expect("ui extensions") = event.ui_extensions().to_vec();
            Ok(())
        });
    })
    .await;

    assert_eq!(
        *extensions.lock().expect("ui extensions"),
        vec!["opensoho-cache".to_owned()]
    );

    let reply = server.get("/assets/app.js").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.text(), "console.log(\"assets\");\n");
    assert_eq!(
        reply.header("cache-control"),
        Some("public, max-age=1209600")
    );

    let reply = server.get("/api/health").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.header("cache-control"),
        Some("public, max-age=1209600"),
        "the middleware is global, not route-scoped"
    );

    server.shutdown().await;
}
