//! rt-026 — version and docs endpoints behind superuser auth (pb-ext).
//!
//! source: magooney-loon/pb-ext
//!         https://github.com/magooney-loon/pb-ext (MIT, a70d3f1d0bf95f6a35934f228cfc092e51835b83)
//!         core/server/api/version_manager.go#L707-L720
//! go: `registerWithServer` binds `OnServe` and mounts
//!     `GET /api/docs/versions` with `.Bind(apis.RequireSuperuserAuth())`, plus
//!     `GET /api/docs/debug/ast`, which itself answers 401 when `c.Auth == nil`
//!     and otherwise returns the pipeline dump.
//!
//! Mapping: both routes are `RouteTable::get(...).with_auth(
//! RouteAuth::Superuser)`, which produces the same 401/403 envelopes before the
//! handler runs; the JSON payloads are the handlers' own data.

use super::*;

async fn versions() -> Response {
    Response::json(json!({
        "versions": ["0.42.3", "0.41.0"],
        "default": "0.42.3",
    }))
}

async fn debug_ast() -> Response {
    Response::json(json!({
        "pipeline": ["auth", "rateLimit", "bodyLimit", "route"],
        "debug": true,
    }))
}

// id: rt-026
#[tokio::test]
async fn rt_026_version_and_docs_routes_require_superuser() {
    let mut test = RouteTest::boot().await;
    create_auth_collection(test.test_app(), "accounts").await;
    seed_auth_user(
        test.test_app(),
        "accounts",
        "usr_rt026",
        "rt026@corpus.local",
    )
    .await;
    seed_superuser(test.test_app()).await;

    test.start(|table| {
        table
            .get("/api/docs/versions", versions)
            .with_auth(RouteAuth::Superuser);
        table
            .get("/api/docs/debug/ast", debug_ast)
            .with_auth(RouteAuth::Superuser);
    })
    .await;

    for path in ["/api/docs/versions", "/api/docs/debug/ast"] {
        let reply = test.get(path).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "path {path}");
        assert_eq!(
            reply.json()["message"],
            "The request requires valid record authorization token."
        );
    }

    let token = test
        .login("accounts", "rt026@corpus.local", CORPUS_PASSWORD)
        .await;
    for path in ["/api/docs/versions", "/api/docs/debug/ast"] {
        let reply = test.get_as(path, &token).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "path {path}");
        assert_eq!(
            reply.json()["message"],
            "The authorized record is not allowed to perform this action."
        );
    }

    let superuser = test
        .login("_superusers", SUPERUSER_EMAIL, CORPUS_PASSWORD)
        .await;
    let reply = test.get_as("/api/docs/versions", &superuser).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["default"], "0.42.3");
    assert_eq!(reply.json()["versions"][0], "0.42.3");

    let reply = test.get_as("/api/docs/debug/ast", &superuser).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    assert_eq!(reply.json()["debug"], true);
    assert_eq!(reply.json()["pipeline"][3], "route");

    test.shutdown().await;
}
