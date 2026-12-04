// id: spec-platform-jsvm-002
// source: pocketbase/pocketbase
//         https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/plugins/jsvm/binds.go#L150-L150
//         (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: plugins/jsvm/binds.go:150 (`routerAdd(method, path, handler)` and
//         `routerUse(middleware)` bind onto the app router, so a JS route is a
//         normal route behind the normal middleware stack)
//
// scenario (manifest): pb_hooks registers
// `routerAdd('GET','/api/hello',(c)=>c.json(200,{ok:true}))`; boot → GET
// /api/hello 200 `{ok:true}`; a handler that throws → 500 envelope; routerUse
// middleware runs before it.
//
// boundary: JavaScript runtime (ADR 0007)
//
// Mapping (design intent): `routerAdd(method, path, handler)` → one
// `RouteTable` entry mounted on the real `ServerBuilder` router (via
// [`RouteTest`]); the JS response helper `c.json(status, body)` → `Response`.
// `routerUse(middleware)` → `RouteTable::bind_func`, PocketBase's root
// `Router.BindFunc` band: it wraps the whole built router, built-in routes
// included, and runs before the route handler. A thrown JS exception → a
// handler that returns `ApiError`, rendered through the same envelope the API
// uses. The middleware example answers `c.json` short of the handler with
// `Response::error(ApiError::forbidden(..))`, which is the Rust equivalent of
// the JS `return c.json(403, ..)` short-circuit.
//
// The assertions cover the wire contract, not route-registration metadata:
// status, JSON body, the exact `{status, message, data}` error envelope, and
// the order the middleware/handler ran in (a `catch_all` is never reached).

use std::sync::{Arc, Mutex};

use super::*;

#[tokio::test]
async fn spec_platform_jsvm_002_router_add_and_router_use() {
    let mut test = RouteTest::boot().await;
    let order: Arc<Mutex<Vec<String>>> = Arc::default();

    // `routerAdd('GET', '/api/hello', (c) => c.json(200, {ok: true}))`.
    let hello = {
        let order = Arc::clone(&order);
        move |_context: RouteContext| {
            let order = Arc::clone(&order);
            async move {
                order
                    .lock()
                    .expect("middleware order")
                    .push("handler:hello".to_owned());
                Ok::<_, ApiError>(Response::json(json!({ "ok": true })))
            }
        }
    };

    // A handler that throws: the JS exception path maps to an `ApiError`, which
    // renders as PocketBase's 500 envelope.
    let throwing = move |_context: RouteContext| async move {
        Err::<Response, ApiError>(ApiError::internal("boom"))
    };

    // Behind the short-circuiting middleware this handler must never run.
    let blocked = {
        let order = Arc::clone(&order);
        move |_context: RouteContext| {
            let order = Arc::clone(&order);
            async move {
                order
                    .lock()
                    .expect("middleware order")
                    .push("handler:blocked".to_owned());
                Ok::<_, ApiError>(Response::json(json!({ "unreachable": true })))
            }
        }
    };

    // `routerUse((c) => ...)`: a root middleware over every route.
    let middleware_order = Arc::clone(&order);
    test.start(move |table| {
        table.bind_func(move |event| {
            let path = event.path().to_owned();
            middleware_order
                .lock()
                .expect("middleware order")
                .push(format!("middleware:{path}"));
            async move {
                if path == "/api/blocked" {
                    return Response::error(ApiError::forbidden("blocked by routerUse"))
                        .into_axum();
                }
                event.next().await
            }
        });
        table.get("/api/hello", hello);
        table.get("/api/boom", throwing);
        table.get("/api/blocked", blocked);
    })
    .await;

    let reply = test.get("/api/hello").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json(), json!({ "ok": true }));

    // The thrown handler error answers the API error envelope.
    let reply = test.get("/api/boom").await;
    assert_eq!(
        reply.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "body: {}",
        reply.text()
    );
    assert_eq!(
        reply.json(),
        json!({ "status": 500, "message": "Boom.", "data": {} })
    );

    // `routerUse` ran, rejected the request and the route handler never ran.
    let reply = test.get("/api/blocked").await;
    assert_eq!(
        reply.status,
        StatusCode::FORBIDDEN,
        "body: {}",
        reply.text()
    );
    assert_eq!(
        reply.json(),
        json!({ "status": 403, "message": "Blocked by routerUse.", "data": {} })
    );

    // Root scope: the JS `routerUse` also wraps the built-in routes.
    let reply = test.get("/api/health").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json()["code"], json!(200));

    assert_eq!(
        order.lock().expect("middleware order").as_slice(),
        [
            "middleware:/api/hello",
            "handler:hello",
            "middleware:/api/boom",
            "middleware:/api/blocked",
            "middleware:/api/health",
        ],
        "the root middleware runs before every route handler, and a short-circuit skips its handler"
    );

    test.shutdown().await;
}
