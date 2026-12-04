// id: js-007
// source: pocketbase/pocketbase
//         https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/plugins/jsvm/jsvm.go#L305-L320
//         (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// go:
//   // safe to be shared across multiple vms
//   requireRegistry := new(require.Registry)
//   templateRegistry := template.NewRegistry()
//
//   sharedBinds := func(vm *goja.Runtime) {
//       requireRegistry.Enable(vm)
//       console.Enable(vm)
//       process.Enable(vm)
//       buffer.Enable(vm)
//
//       BindCore(vm)
//       BindDbx(vm)
//       BindSecurity(vm)
//       BindOS(vm)
//       BindFilepath(vm)
//       BindHTTP(vm)
//
// boundary: JavaScript runtime (ADR 0007); Rust equivalent below
//
// Mapping: the JS globals become Rust's own surfaces, not bindings:
//
// | JS global | Rust equivalent |
// |---|---|
// | `$app` | the `&App` a handler gets from `RouteContext::app()` / `event.app()` |
// | `$os.getenv` | `std::env::var` |
// | `$os.readFile` / `writeFile` | `std::fs` (a Rust extension is in-process code) |
// | `$security.hs256` | `hmac` + `sha2` (HMAC-SHA256, hex) |
// | `$security.equal` | [`security_equal`] (constant time) |
// | `$dbx` | `App::db()` / `App::aux_db()` |
// | `$http` / `$filepath` | `reqwest`-class crates / `std::path` — no binding layer |
//
// `Bind*` themselves are unsupported (nothing to bind). The scenario exercises
// the three surfaces an extension actually uses (`$app` query, `$os` env +
// file, `$security` digest/compare) through one real route.

use super::*;

/// `$security.hs256(...)` fixture secret.
const WEBHOOK_SECRET: &str = "whsec_js007_corpus";

/// The route that would be a JS handler using `$app`, `$os` and `$security`.
async fn runtime_surface(context: RouteContext) -> Result<Response, ApiError> {
    // `$app.findRecordsByFilter(...)`-class read: a real query on the app DB.
    let collections = context
        .app()
        .db()
        .with_conn(|connection| {
            connection.query_row("SELECT COUNT(*) FROM `_collections`", [], |row| {
                row.get::<_, i64>(0)
            })
        })
        .await
        .map_err(|error| ApiError::internal(format!("count collections: {error}")))?;

    // `$os.getenv("PATH")` (Go returns "" for a missing variable).
    let path = std::env::var("PATH").unwrap_or_default();

    // `$os.readFile` / `$os.writeFile`: a Rust extension uses std directly.
    let probe = context
        .app()
        .config()
        .data_dir
        .join("js007-runtime-surface.txt");
    std::fs::write(&probe, b"ferrobase")
        .map_err(|error| ApiError::internal(format!("write probe: {error}")))?;
    let probe_text = std::fs::read_to_string(&probe)
        .map_err(|error| ApiError::internal(format!("read probe: {error}")))?;

    // `$security.hs256("{t}.{body}", secret)`.
    let digest = hmac_sha256_hex(WEBHOOK_SECRET.as_bytes(), b"1700000000.payload");

    Ok(Response::json(json!({
        "collections": collections,
        "pathLength": path.len(),
        "probe": probe_text,
        "digest": digest,
    })))
}

#[tokio::test]
async fn js_007_app_os_security_surfaces_have_native_equivalents() {
    let mut test = RouteTest::boot().await;
    test.start(|table| {
        table.get("/api/runtime-surface", runtime_surface);
    })
    .await;

    let reply = test.get("/api/runtime-surface").await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text());
    let body = reply.json();

    // `$app`: the route read the live schema cache through the app handle.
    let collections = body["collections"]
        .as_i64()
        .expect("the app query answered a count");
    assert!(collections > 0, "system collections are visible");

    // `$os.getenv`: the same value the test process sees.
    assert!(
        body["pathLength"].as_u64().unwrap_or_default() > 0,
        "PATH is resolved like $os.getenv"
    );

    // `$os.readFile` round-trip through std::fs.
    assert_eq!(body["probe"], json!("ferrobase"));

    // `$security.hs256`: the same HMAC-SHA256 hex the test computes.
    let expected = hmac_sha256_hex(WEBHOOK_SECRET.as_bytes(), b"1700000000.payload");
    assert_eq!(body["digest"], json!(expected));
    assert_eq!(expected.len(), 64, "a hex-encoded SHA-256 digest");

    // `$security.equal` semantics: equal strings pass, a one-byte change fails.
    assert!(security_equal(&expected, &expected));
    assert!(!security_equal(&expected, &expected.replace('a', "b")));

    test.shutdown().await;
}
