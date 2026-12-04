// id: spec-platform-router-001
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/tools/router/group.go#L33
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: tools/router/group.go:33 (`Group.GET/POST(...).Bind(...)` appends a
//         `hook.Handler` to the route chain; a group inherits its parents'
//         handlers and `Unbind(id)` removes exactly one by id).
//
// design intent (from the PocketBase source): routers are trees of groups.
// Middleware bound on a group applies to every route under it (and only those),
// the route's own bindings run after the inherited ones, and the route action
// is the terminal element. Execution follows the handlers' ascending priority,
// so a lower-priority handler runs first; `Unbind` lets an extension remove one
// named handler without rebuilding the group.
//
// Ferrobase mapping: `RouteTable::group`/`RouteGroup` supplies the prefix,
// `RouteTable::mount` moves a whole sub-table (including its `bind_func`
// chain) under a prefix, and the sub-table's middlewares are prepended to each
// mounted route's chain — the group-inheritance contract. `RouteAuth::Record`
// is the declarative equivalent of `Bind(apis.RequireAuth())`: it runs inside
// the middleware chain and before the handler, so the 401 envelope appears
// exactly where PocketBase's auth middleware would answer. There are no
// numeric priorities: registration order *is* priority — the first middleware
// registered is the outermost one (it runs first and sees the response last).
//
// deferred: `Unbind(id)` / handler ids / explicit `Priority` values have no
// route-level API in Ferrobase; the chain is append-only and ordered by
// registration. The scenario therefore asserts the *observable* part —
// group-scoped inheritance, middleware-before-action ordering and the 401/200
// split — and leaves named removal to the ticket's reported gaps.

use std::sync::Arc;
use std::sync::Mutex;

use super::*;

/// One ordered observation of the middleware chain.
type Chain = Arc<Mutex<Vec<&'static str>>>;

fn record(chain: &Chain, step: &'static str) {
    chain.lock().expect("middleware chain log").push(step);
}

// id: spec-platform-router-001
#[tokio::test]
async fn spec_platform_router_001_group_scoped_middleware_runs_before_the_action() {
    let mut test = RouteTest::boot().await;
    create_auth_collection(test.test_app(), "members").await;
    seed_auth_user(test.test_app(), "members", "usr_spec_r1", "r1@corpus.local").await;

    let chain: Chain = Arc::new(Mutex::new(Vec::new()));
    let configure_chain = Arc::clone(&chain);

    test.start_with(move |builder| {
        // Root middleware: PocketBase's `Router.BindFunc` priority-0 band. It
        // applies to every request, built-in routes included.
        let root_chain = Arc::clone(&configure_chain);
        builder.route_table().bind_func(move |event| {
            let chain = Arc::clone(&root_chain);
            async move {
                record(&chain, "global");
                let response = event.next().await;
                record(&chain, "global:after");
                response
            }
        });

        // A group is a sub-table whose `bind_func` chain is inherited by every
        //route mounted below the prefix.
        let mut group = RouteTable::new();
        let group_chain = Arc::clone(&configure_chain);
        group.bind_func(move |event| {
            let chain = Arc::clone(&group_chain);
            async move {
                record(&chain, "group");
                let response = event.next().await;
                record(&chain, "group:after");
                response
            }
        });

        let reports_chain = Arc::clone(&configure_chain);
        group
            .get("/reports", move |context: RouteContext| {
                let chain = Arc::clone(&reports_chain);
                async move {
                    // The guard already ran inside the chain; the handler can
                    // rely on the loaded auth record (`e.Auth`).
                    let auth = context.require_auth()?;
                    record(&chain, "handler");
                    Ok::<_, ApiError>(Response::json(json!({
                        "ok": true,
                        "user": auth.record.id,
                    })))
                }
            })
            .with_auth(RouteAuth::Record)
            .bind_func({
                let chain = Arc::clone(&configure_chain);
                move |event| {
                    let chain = Arc::clone(&chain);
                    async move {
                        record(&chain, "route");
                        let response = event.next().await;
                        record(&chain, "route:after");
                        response
                    }
                }
            });

        let public_chain = Arc::clone(&configure_chain);
        group.get("/public", move |_context: RouteContext| {
            let chain = Arc::clone(&public_chain);
            async move {
                record(&chain, "public-handler");
                Ok::<_, ApiError>(Response::json(json!({"public": true})))
            }
        });

        builder.route_table().mount("/api/custom", group);

        // A sibling route outside the group: the group middleware must not run.
        let sibling_chain = Arc::clone(&configure_chain);
        builder
            .route_table()
            .get("/api/sibling", move |_context: RouteContext| {
                let chain = Arc::clone(&sibling_chain);
                async move {
                    record(&chain, "sibling-handler");
                    Ok::<_, ApiError>(Response::json(json!({"sibling": true})))
                }
            });
    })
    .await;

    // The login above went through the root middleware; start each assertion
    // from a clean chain.
    chain.lock().expect("middleware chain log").clear();

    // 1. No token: the chain runs outer-to-inner, the auth guard answers 401,
    //    and the route action never runs.
    let reply = test.get("/api/custom/reports").await;
    assert_eq!(
        reply.status,
        StatusCode::UNAUTHORIZED,
        "body: {}",
        reply.text()
    );
    assert_eq!(
        reply.json()["message"],
        "The request requires valid record authorization token."
    );
    assert_eq!(
        chain.lock().expect("middleware chain log").as_slice(),
        [
            "global",
            "group",
            "route",
            "route:after",
            "group:after",
            "global:after"
        ],
        "the guard sits between the route middleware and the action"
    );

    // 2. With a token: the action is the terminal element, then the response
    //    unwinds through the same chain in reverse order.
    chain.lock().expect("middleware chain log").clear();
    let token = test
        .login("members", "r1@corpus.local", CORPUS_PASSWORD)
        .await;
    chain.lock().expect("middleware chain log").clear();

    let reply = test.get_as("/api/custom/reports", &token).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json(), json!({"ok": true, "user": "usr_spec_r1"}));
    assert_eq!(
        chain.lock().expect("middleware chain log").as_slice(),
        [
            "global",
            "group",
            "route",
            "handler",
            "route:after",
            "group:after",
            "global:after",
        ],
        "registration order is execution order and the action runs last"
    );

    // 3. The group middleware is scoped to its subtree: a sibling route only
    //    sees the root middleware.
    chain.lock().expect("middleware chain log").clear();
    let reply = test.get("/api/sibling").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json(), json!({"sibling": true}));
    assert_eq!(
        chain.lock().expect("middleware chain log").as_slice(),
        ["global", "sibling-handler", "global:after"],
        "group bindings only reach routes mounted below the prefix"
    );

    // 4. A public route inside the group still inherits the group chain and
    //    needs no token.
    chain.lock().expect("middleware chain log").clear();
    let reply = test.get("/api/custom/public").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json(), json!({"public": true}));
    assert_eq!(
        chain.lock().expect("middleware chain log").as_slice(),
        [
            "global",
            "group",
            "public-handler",
            "group:after",
            "global:after"
        ]
    );

    test.shutdown().await;
}
