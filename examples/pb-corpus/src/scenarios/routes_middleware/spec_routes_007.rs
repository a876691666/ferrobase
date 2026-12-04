// id: spec-platform-router-003
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/tools/router/group.go#L183
// license: MIT, commit 022d53ecd67887b13b08cee17692e79cda558620
// pb_ref: tools/router/group.go:183 (`Router.HasRoute(method, path)` answers
//         from the live mux; the server refuses/merges embedder routes that
//         collide with built-in paths so a plugin cannot shadow `/api/*`).
//
// design intent (from the PocketBase source): before mounting an extension the
// host can ask whether a method+path is already taken, and the built-in API
// keeps ownership of its paths. A plugin that tries to re-register
// `/api/health` cannot silently replace the liveness probe — the collision is
// reported, and the API surface the SDKs rely on keeps working.
//
// Ferrobase mapping: `ferrobase_api::server::RouteManifest::find` is
// `HasRoute` (it answers from the route table data instead of a live mux) and
// `RouteManifest::builtin()` is the baseline inventory. Before building,
// `ServerBuilder` reserves every path in `manifest::builtin_reserved_paths()`
// (plus the `/_` dashboard subtree), so a colliding embedder route fails
// validation with `BuildError::ReservedPath` — a typed startup error, not a
// silent shadow and not an axum panic. A custom
// `RouteTable::fallback` replaces the `pb_public` catch-all, which is the
// "plugin owns the fallback" half of the same reservation contract.
//
// deferred: `HasRoute` has no query against a *built* router; the equivalent
// is the manifest built from the table before freeze. There is no
// "built-in wins by merging" mode: Ferrobase rejects the collision outright.

use ferrobase_api::server::BuildError;
use ferrobase_api::server::manifest::{RouteManifest, builtin_reserved_paths};

use super::*;

// id: spec-platform-router-003
#[tokio::test]
async fn spec_platform_router_003_manifest_reservation_and_custom_fallback() {
    // `HasRoute(GET, "/custom/hasroute")` is false before registration: the
    // built-in inventory has no such entry.
    let mut manifest: RouteManifest = RouteManifest::builtin();
    assert!(
        manifest.find(&Method::GET, "/custom/hasroute").is_none(),
        "an unregistered path is not part of the manifest"
    );
    assert!(
        manifest.find(&Method::GET, "/api/health").is_some(),
        "the built-in liveness probe is part of the manifest"
    );

    // Registering it makes the manifest answer true, with the route metadata.
    let mut table = RouteTable::new();
    table
        .get("/custom/hasroute", |_context: RouteContext| async {
            Ok::<_, ApiError>(Response::json(json!({"ok": true})))
        })
        .named("hasroute");
    manifest.extend(table.manifest());
    let found = manifest
        .find(&Method::GET, "/custom/hasroute")
        .expect("the registered route is now in the manifest");
    assert!(!found.builtin, "a custom route is not a built-in entry");
    assert_eq!(found.path, "/custom/hasroute");
    assert_eq!(found.name.as_deref(), Some("hasroute"));
    assert!(
        found.methods.contains(&Method::GET),
        "GET (and its HEAD alias) is recorded: {:?}",
        found.methods
    );

    // The embedder tries to shadow `/api/health`: the built-in reservation
    // makes startup fail with a typed `ReservedPath` error instead of letting
    // the custom handler replace the probe.
    let mut conflicting = RouteTable::new();
    for path in builtin_reserved_paths() {
        conflicting.reserve_exact(path);
    }
    conflicting.reserve("/_");
    conflicting.get("/api/health", |_context: RouteContext| async {
        Ok::<_, ApiError>(Response::json(json!({"shadowed": true})))
    });
    match conflicting.validate() {
        Err(BuildError::ReservedPath { path, reserved }) => {
            assert_eq!(path, "/api/health");
            assert_eq!(reserved, "/api/health");
        }
        other => panic!("a built-in path collision must be a typed build error: {other:?}"),
    }

    // A custom fallback replaces the `pb_public` static catch-all, while the
    // built-in routes keep winning over it.
    let mut test = RouteTest::boot().await;
    test.start_with(|builder| {
        builder
            .route_table()
            .fallback(|| async { Response::json(json!({"fallback": "custom"})) });
    })
    .await;

    let reply = test.get("/definitely/not/a/route").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.json(),
        json!({"fallback": "custom"}),
        "the embedder fallback owns unmatched paths"
    );

    let reply = test.get("/api/health").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(
        reply.json()["code"],
        json!(200),
        "the built-in route still wins over the fallback"
    );

    test.shutdown().await;
}
