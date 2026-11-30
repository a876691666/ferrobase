//! Contract tests for the embedded admin UI router.
//!
//! Every assertion mirrors a request the real dashboard (or a browser) makes
//! against PocketBase v0.42.3, so a change here is a compatibility change.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use ferrobase_ui::{Assets, CachePolicy, DEFAULT_CSP, Ui, UiOptions, router, router_with};
use tower::ServiceExt;

/// PocketBase's exact 404 envelope for missing static files.
const NOT_FOUND_JSON: &str = r#"{"data":{},"message":"File not found.","status":404}"#;

/// Upstream's cache lifetime for non-hashed UI files.
const UPSTREAM_CACHE: &str = "max-age=1209600, stale-while-revalidate=86400";

/// A captured HTTP response.
struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }

    fn content_length(&self) -> Option<usize> {
        self.header("content-length")
            .and_then(|value| value.parse().ok())
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

async fn call(app: Router, uri: &str) -> Reply {
    call_with(app, "GET", uri, &[]).await
}

async fn call_with(app: Router, method: &str, uri: &str, extra: &[(&str, &str)]) -> Reply {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in extra {
        builder = builder.header(*name, *value);
    }

    let request = builder
        .body(Body::empty())
        .unwrap_or_else(|err| panic!("invalid test request {method} {uri}: {err}"));
    let response = app
        .oneshot(request)
        .await
        .unwrap_or_else(|err| panic!("router failed for {method} {uri}: {err}"));

    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, 32 * 1024 * 1024)
        .await
        .unwrap_or_else(|err| panic!("failed to read body for {method} {uri}: {err}"));

    Reply {
        status: parts.status,
        headers: parts.headers,
        body: bytes.to_vec(),
    }
}

/// Path of the first embedded file under `dir` with extension `ext`.
fn asset_path(dir: &str, ext: &str) -> &'static str {
    Assets::paths()
        .find(|path| path.starts_with(dir) && path.ends_with(ext))
        .unwrap_or_else(|| panic!("no embedded {ext} file under {dir}/"))
}

#[tokio::test]
async fn index_is_served_at_mount_root() {
    let index = Assets::get("index.html").expect("index.html embedded");

    for uri in ["/_/", "/_//", "/_/./"] {
        let reply = call(router(), uri).await;

        assert_eq!(reply.status, StatusCode::OK, "uri {uri}");
        assert_eq!(
            reply.header("content-type"),
            Some("text/html; charset=utf-8"),
            "uri {uri}"
        );
        assert_eq!(reply.header("cache-control"), Some("no-cache"), "uri {uri}");
        assert_eq!(
            reply.header("content-security-policy"),
            Some(DEFAULT_CSP),
            "uri {uri}"
        );
        assert_eq!(reply.content_length(), Some(index.len()), "uri {uri}");
        assert_eq!(reply.body, index.bytes.to_vec(), "uri {uri}");
        assert!(
            reply.text().contains("<title>PocketBase</title>"),
            "uri {uri} body is not the dashboard shell"
        );
    }
}

#[tokio::test]
async fn bare_mount_redirects_to_trailing_slash() {
    let reply = call(router(), "/_").await;

    assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(reply.header("location"), Some("/_/"));
    assert_eq!(
        reply.text(),
        "<a href=\"/_/\">Temporary Redirect</a>.\n\n",
        "Go's ServeMux redirect body must be preserved"
    );
}

#[tokio::test]
async fn index_html_redirects_to_directory() {
    let reply = call(router(), "/_/index.html").await;

    assert_eq!(reply.status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(reply.header("location"), Some("/_/"));
    assert!(reply.body.is_empty(), "PocketBase redirects have no body");
    assert_eq!(reply.header("cache-control"), Some(UPSTREAM_CACHE));
}

#[tokio::test]
async fn hashed_assets_are_byte_exact_and_immutable() {
    let path = asset_path("assets/", ".js");
    let asset = Assets::get(path).expect("asset embedded");
    let reply = call(router(), &format!("/_/{path}")).await;

    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );
    assert_eq!(
        reply.header("cache-control"),
        Some("public, max-age=31536000, immutable")
    );
    assert_eq!(reply.header("content-security-policy"), Some(DEFAULT_CSP));
    assert_eq!(reply.content_length(), Some(asset.len()));
    assert_eq!(
        reply.body,
        asset.bytes.to_vec(),
        "asset bytes must not be rewritten"
    );

    let css = asset_path("assets/", ".css");
    let reply = call(router(), &format!("/_/{css}")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.header("content-type"),
        Some("text/css; charset=utf-8")
    );
    assert_eq!(
        reply.header("cache-control"),
        Some("public, max-age=31536000, immutable")
    );
}

#[tokio::test]
async fn fonts_and_images_use_upstream_cache_and_mime() {
    let font = "fonts/remixicon/remixicon.woff2";
    let asset = Assets::get(font).expect("font embedded");
    let reply = call(router(), &format!("/_/{font}")).await;

    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.header("content-type"), Some("font/woff2"));
    assert_eq!(reply.header("cache-control"), Some(UPSTREAM_CACHE));
    assert_eq!(reply.body.len(), asset.len());

    let svg = call(router(), "/_/images/logo.svg").await;
    assert_eq!(svg.status, StatusCode::OK);
    assert_eq!(svg.header("content-type"), Some("image/svg+xml"));
    assert_eq!(svg.header("cache-control"), Some(UPSTREAM_CACHE));

    let png = call(router(), "/_/images/favicon.png").await;
    assert_eq!(png.status, StatusCode::OK);
    assert_eq!(png.header("content-type"), Some("image/png"));
}

#[tokio::test]
async fn unknown_spa_routes_serve_the_shell() {
    let index = Assets::get("index.html").expect("index.html embedded");

    for uri in [
        "/_/collections",
        "/_/collections/users/records",
        "/_/settings/mail",
        "/_/logs/",
    ] {
        let reply = call(router(), uri).await;

        assert_eq!(reply.status, StatusCode::OK, "uri {uri}");
        assert_eq!(
            reply.header("content-type"),
            Some("text/html; charset=utf-8"),
            "uri {uri}"
        );
        assert_eq!(reply.header("cache-control"), Some("no-cache"), "uri {uri}");
        assert_eq!(reply.body, index.bytes.to_vec(), "uri {uri}");
    }
}

#[tokio::test]
async fn missing_files_return_the_json_404_envelope() {
    for uri in [
        "/_/nope.js",
        "/_/assets/missing-abc123.js",
        "/_/fonts/missing.woff2",
        "/_/assets/missing-extension",
        "/_/images/oauth2/missing.svg",
    ] {
        let reply = call(router(), uri).await;

        assert_eq!(reply.status, StatusCode::NOT_FOUND, "uri {uri}");
        assert_eq!(
            reply.header("content-type"),
            Some("application/json"),
            "uri {uri}"
        );
        // Nothing is negotiated when a UI asset is missing; PocketBase's exact
        // envelope keeps client error handling identical.
        assert_eq!(reply.body, NOT_FOUND_JSON.as_bytes(), "uri {uri}");
        // Immutable policy: negative lookups are not cached.
        assert_eq!(reply.header("cache-control"), None, "uri {uri}");
        assert_eq!(
            reply.header("content-security-policy"),
            Some(DEFAULT_CSP),
            "uri {uri}"
        );
    }
}

#[tokio::test]
async fn existing_directories_require_a_trailing_slash() {
    let reply = call(router(), "/_/assets").await;
    assert_eq!(reply.status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(reply.header("location"), Some("/_/assets/"));

    let reply = call(router(), "/_/fonts").await;
    assert_eq!(reply.status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(reply.header("location"), Some("/_/fonts/"));

    // Directories without an index.html are not listable.
    for uri in [
        "/_/images/",
        "/_/assets/",
        "/_/libs/",
        "/_/fonts/ibm-plex-sans/",
    ] {
        let reply = call(router(), uri).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "uri {uri}");
        assert_eq!(reply.body, NOT_FOUND_JSON.as_bytes(), "uri {uri}");
    }
}

#[tokio::test]
async fn extension_endpoints_are_inert() {
    let reply = call(router(), "/_/extensions.js").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.header("content-type"), Some("text/javascript"));
    assert!(reply.body.is_empty(), "no UI extensions may be registered");
    assert_eq!(reply.header("cache-control"), Some(UPSTREAM_CACHE));

    for uri in [
        "/_/extensions/",
        "/_/extensions/foo/main.js",
        "/_/extensions/foo/assets/style.css",
    ] {
        let reply = call(router(), uri).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "uri {uri}");
        assert_eq!(reply.body, NOT_FOUND_JSON.as_bytes(), "uri {uri}");
    }
}

#[tokio::test]
async fn traversal_attempts_are_rejected() {
    for uri in [
        "/_/../Cargo.toml",
        "/_/assets/../../Cargo.toml",
        "/_/%2e%2e/Cargo.toml",
        "/_/..%5CCargo.toml",
        "/_/assets/%2e%2e%2f%2e%2e%2fCargo.toml",
    ] {
        let reply = call(router(), uri).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "uri {uri}");
        assert_ne!(reply.status, StatusCode::OK, "uri {uri} leaked a file");
    }
}

#[tokio::test]
async fn pocketbase_policy_reproduces_upstream() {
    let app = router_with(UiOptions::pocketbase());
    let js = asset_path("assets/", ".js");

    // Assets: upstream's 14-day header, no `public` prefix.
    let reply = call(app.clone(), &format!("/_/{js}")).await;
    assert_eq!(reply.header("cache-control"), Some(UPSTREAM_CACHE));

    // The shell gets no Cache-Control header at all upstream.
    let reply = call(app.clone(), "/_/").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.header("cache-control"), None);
    assert_eq!(reply.header("content-security-policy"), Some(DEFAULT_CSP));

    // Upstream registers Static(dist, false): no SPA fallback.
    let reply = call(app.clone(), "/_/collections").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.body, NOT_FOUND_JSON.as_bytes());
    // ... and caches the 404 like the Go server does.
    assert_eq!(reply.header("cache-control"), Some(UPSTREAM_CACHE));

    // Index redirect still applies.
    let reply = call(app, "/_/index.html").await;
    assert_eq!(reply.status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(reply.header("location"), Some("/_/"));
}

#[tokio::test]
async fn development_policy_sends_no_cache_headers() {
    let app = router_with(UiOptions {
        cache: CachePolicy::Development,
        ..UiOptions::default()
    });
    let js = asset_path("assets/", ".js");

    for uri in ["/_/", &format!("/_/{js}"), "/_/nope.js", "/_/assets/"] {
        let reply = call(app.clone(), uri).await;
        assert_eq!(
            reply.header("cache-control"),
            None,
            "uri {uri} must stay uncached in dev mode"
        );
    }
}

#[tokio::test]
async fn csp_can_be_disabled() {
    let app = router_with(UiOptions {
        content_security_policy: None,
        ..UiOptions::default()
    });

    let reply = call(app.clone(), "/_/").await;
    assert_eq!(reply.header("content-security-policy"), None);

    let reply = call(app, "/_/nope.js").await;
    assert_eq!(reply.header("content-security-policy"), None);
}

#[tokio::test]
async fn responses_are_gzip_encoded_when_accepted() {
    let js = asset_path("assets/", ".js");
    let reply = call_with(
        router(),
        "GET",
        &format!("/_/{js}"),
        &[("accept-encoding", "gzip")],
    )
    .await;

    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.header("content-encoding"), Some("gzip"));
    let vary = reply
        .header("vary")
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert!(
        vary.contains("accept-encoding"),
        "compression must announce Vary: Accept-Encoding, got {vary:?}"
    );
}

#[tokio::test]
async fn head_requests_match_get_headers_without_a_body() {
    let index = Assets::get("index.html").expect("index.html embedded");
    let reply = call_with(router(), "HEAD", "/_/", &[]).await;

    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(reply.content_length(), Some(index.len()));
    assert!(
        reply.body.is_empty(),
        "HEAD responses must not carry a body"
    );
}

#[tokio::test]
async fn ui_primitives_support_custom_mounts() {
    let ui = Ui::default();

    // `response` takes a path relative to the mount point.
    assert_eq!(ui.response("").status(), StatusCode::OK);
    assert_eq!(
        ui.response("assets").status(),
        StatusCode::MOVED_PERMANENTLY
    );
    assert_eq!(ui.response("settings").status(), StatusCode::OK);
    assert_eq!(ui.response("settings.js").status(), StatusCode::NOT_FOUND);

    // Raw lookups never apply routing semantics.
    assert!(ui.asset("index.html").is_some());
    assert!(ui.asset("nope.html").is_none());
    assert!(ui.asset("../Cargo.toml").is_none());

    // Convenience responses are individually usable.
    assert_eq!(ui.index_response().status(), StatusCode::OK);
    assert_eq!(ui.not_found_response().status(), StatusCode::NOT_FOUND);
    assert_eq!(ui.extensions_response().status(), StatusCode::OK);
    assert_eq!(
        ui.mount_redirect_response().status(),
        StatusCode::TEMPORARY_REDIRECT
    );
}

#[tokio::test]
async fn asset_responses_carry_stable_validators() {
    let path = asset_path("assets/", ".js");
    let asset = Assets::get(path).expect("asset embedded");
    let uri = format!("/_/{path}");

    let first = call(router(), &uri).await;
    assert_eq!(first.status, StatusCode::OK);

    let etag = first.header("etag").expect("assets must carry an ETag");
    assert_eq!(
        etag,
        asset.etag(),
        "ETag must be the content-derived tag, not a per-process value"
    );
    assert!(etag.starts_with('"') && etag.ends_with('"'), "{etag}");
    let opaque = &etag[1..etag.len() - 1];
    assert_eq!(opaque.len(), 64, "ETag must be a full SHA-256");
    assert!(
        opaque.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "ETag must be hex, got {etag}"
    );
    assert_eq!(
        asset.sha256_hex(),
        opaque,
        "the exposed hash must match the tag"
    );

    let last_modified = first
        .header("last-modified")
        .expect("embedded files must expose their build time");
    let parsed = httpdate::parse_http_date(last_modified).expect("valid HTTP-date");
    assert_eq!(
        asset.last_modified(),
        Some(parsed),
        "Last-Modified must come from the build metadata"
    );

    // A second request (and a process restart in production) must produce the
    // exact same validators: nothing derives from process state.
    let second = call(router(), &uri).await;
    assert_eq!(second.header("etag"), Some(etag));
    assert_eq!(second.header("last-modified"), Some(last_modified));

    // The shell carries validators too, so the `no-cache` index can revalidate.
    let index = call(router(), "/_/").await;
    assert!(index.header("etag").is_some());
    assert!(index.header("last-modified").is_some());
}

#[tokio::test]
async fn if_none_match_returns_304_without_a_body() {
    let path = asset_path("assets/", ".js");
    let asset = Assets::get(path).expect("asset embedded");
    let uri = format!("/_/{path}");

    let full = call(router(), &uri).await;
    let etag = full.header("etag").expect("ETag").to_owned();
    let last_modified = full
        .header("last-modified")
        .expect("Last-Modified")
        .to_owned();
    let cache_control = full
        .header("cache-control")
        .expect("Cache-Control")
        .to_owned();

    // Strong tag, weak form (weak comparison) and the wildcard all match.
    for candidate in [etag.clone(), format!("W/{etag}"), "*".to_owned()] {
        let reply = call_with(
            router(),
            "GET",
            &uri,
            &[("if-none-match", candidate.as_str())],
        )
        .await;

        assert_eq!(reply.status, StatusCode::NOT_MODIFIED, "{candidate}");
        assert!(reply.body.is_empty(), "304 must not carry a body");
        assert_eq!(reply.header("etag"), Some(etag.as_str()), "{candidate}");
        assert_eq!(
            reply.header("last-modified"),
            Some(last_modified.as_str()),
            "{candidate}"
        );
        assert_eq!(
            reply.header("cache-control"),
            Some(cache_control.as_str()),
            "{candidate}"
        );
        assert_eq!(
            reply.header("content-security-policy"),
            Some(DEFAULT_CSP),
            "{candidate}"
        );
        // `writeNotModified` strips the representation headers. `content-length`
        // may be re-added as `0` by axum's route wrapper (hyper omits it on
        // the wire for 304); the response builder itself is checked below.
        assert_eq!(reply.header("content-type"), None, "{candidate}");
        assert_eq!(reply.header("content-range"), None, "{candidate}");
        assert_eq!(reply.header("accept-ranges"), None, "{candidate}");
    }

    // Compression must not turn a 304 into a compressed (or 200) response.
    let reply = call_with(
        router(),
        "GET",
        &uri,
        &[
            ("accept-encoding", "gzip"),
            ("if-none-match", etag.as_str()),
        ],
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_MODIFIED);
    assert!(reply.body.is_empty());
    assert_eq!(reply.header("content-encoding"), None);
    assert_eq!(reply.header("etag"), Some(etag.as_str()));

    // The builder (used by non-axum embedders) omits Content-Length entirely.
    let mut conditional = HeaderMap::new();
    conditional.insert("if-none-match", etag.parse().expect("valid header value"));
    let response = Ui::default().response_with_headers(path, &conditional);
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    assert!(response.headers().get("content-length").is_none());
    assert!(response.headers().get("content-type").is_none());
    assert_eq!(
        response.headers().get("etag").and_then(|v| v.to_str().ok()),
        Some(etag.as_str())
    );

    // A stale tag is a cache miss: full 200 with the original bytes.
    let reply = call_with(router(), "GET", &uri, &[("if-none-match", "\"stale-tag\"")]).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body, asset.bytes.to_vec());
    assert_eq!(reply.header("etag"), Some(etag.as_str()));

    // If-None-Match takes precedence over If-Modified-Since (RFC 9110).
    let reply = call_with(
        router(),
        "GET",
        &uri,
        &[
            ("if-none-match", "\"stale-tag\""),
            ("if-modified-since", last_modified.as_str()),
        ],
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "a non-matching If-None-Match must suppress If-Modified-Since"
    );
}

#[tokio::test]
async fn if_modified_since_returns_304() {
    let path = asset_path("assets/", ".js");
    let asset = Assets::get(path).expect("asset embedded");
    let uri = format!("/_/{path}");
    let full = call(router(), &uri).await;
    let last_modified = full
        .header("last-modified")
        .expect("Last-Modified")
        .to_owned();

    // Echoing the served date means "not modified since then".
    let reply = call_with(
        router(),
        "GET",
        &uri,
        &[("if-modified-since", last_modified.as_str())],
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_MODIFIED);
    assert!(reply.body.is_empty());
    assert_eq!(reply.header("etag"), full.header("etag"));
    assert_eq!(reply.header("last-modified"), Some(last_modified.as_str()));

    // Any later date matches too.
    let reply = call_with(
        router(),
        "GET",
        &uri,
        &[("if-modified-since", "Fri, 31 Dec 2100 23:59:59 GMT")],
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_MODIFIED);

    // An earlier date (and a malformed one) is a cache miss.
    for since in ["Thu, 01 Jan 1970 00:00:00 GMT", "not-a-date"] {
        let reply = call_with(router(), "GET", &uri, &[("if-modified-since", since)]).await;
        assert_eq!(reply.status, StatusCode::OK, "{since}");
        assert_eq!(reply.body, asset.bytes.to_vec(), "{since}");
    }

    // The index shell revalidates the same way despite `Cache-Control: no-cache`.
    let index = call(router(), "/_/").await;
    let reply = call_with(
        router(),
        "GET",
        "/_/",
        &[(
            "if-modified-since",
            index.header("last-modified").expect("Last-Modified"),
        )],
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_MODIFIED);
    assert_eq!(reply.header("cache-control"), Some("no-cache"));
}

#[tokio::test]
async fn head_requests_carry_validators_without_a_body() {
    let path = asset_path("assets/", ".js");
    let asset = Assets::get(path).expect("asset embedded");
    let uri = format!("/_/{path}");
    let get = call(router(), &uri).await;
    let etag = get.header("etag").expect("ETag").to_owned();

    let head = call_with(router(), "HEAD", &uri, &[]).await;
    assert_eq!(head.status, StatusCode::OK);
    assert!(head.body.is_empty(), "HEAD responses must not carry a body");
    assert_eq!(head.content_length(), Some(asset.len()));
    assert_eq!(head.header("etag"), Some(etag.as_str()));
    assert_eq!(head.header("last-modified"), get.header("last-modified"));
    assert_eq!(head.header("accept-ranges"), Some("bytes"));

    // A conditional HEAD must return 304 with the validators and no body.
    let head = call_with(router(), "HEAD", &uri, &[("if-none-match", etag.as_str())]).await;
    assert_eq!(head.status, StatusCode::NOT_MODIFIED);
    assert!(head.body.is_empty());
    assert_eq!(head.header("etag"), Some(etag.as_str()));
    assert_eq!(head.header("content-type"), None);
}

#[tokio::test]
async fn if_range_selects_partial_or_full_content() {
    let path = asset_path("assets/", ".js");
    let asset = Assets::get(path).expect("asset embedded");
    let uri = format!("/_/{path}");
    let full = call(router(), &uri).await;
    let etag = full.header("etag").expect("ETag").to_owned();
    let last_modified = full
        .header("last-modified")
        .expect("Last-Modified")
        .to_owned();

    // Matching strong validator: serve the range.
    let reply = call_with(
        router(),
        "GET",
        &uri,
        &[("range", "bytes=0-3"), ("if-range", etag.as_str())],
    )
    .await;
    assert_eq!(reply.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(reply.body, asset.bytes[..4].to_vec());
    assert_eq!(reply.content_length(), Some(4));
    assert_eq!(
        reply.header("content-range"),
        Some(format!("bytes 0-3/{}", asset.len()).as_str())
    );
    assert_eq!(reply.header("etag"), Some(etag.as_str()));
    assert_eq!(reply.header("last-modified"), Some(last_modified.as_str()));

    // Stale validators: ignore the Range and return the full representation.
    for if_range in ["\"stale-tag\"", "Thu, 01 Jan 1970 00:00:00 GMT"] {
        let reply = call_with(
            router(),
            "GET",
            &uri,
            &[("range", "bytes=0-3"), ("if-range", if_range)],
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{if_range}");
        assert_eq!(reply.body, asset.bytes.to_vec(), "{if_range}");
        assert_eq!(reply.content_length(), Some(asset.len()), "{if_range}");
        assert_eq!(reply.header("content-range"), None, "{if_range}");
        assert_eq!(reply.header("accept-ranges"), Some("bytes"), "{if_range}");
    }

    // Date validators use <= (the representation is older than the date).
    let reply = call_with(
        router(),
        "GET",
        &uri,
        &[("range", "bytes=0-3"), ("if-range", last_modified.as_str())],
    )
    .await;
    assert_eq!(reply.status, StatusCode::PARTIAL_CONTENT);

    // Weak tags never satisfy If-Range (strong comparison required).
    let weak = format!("W/{etag}");
    let reply = call_with(
        router(),
        "GET",
        &uri,
        &[("range", "bytes=0-3"), ("if-range", weak.as_str())],
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
}

#[tokio::test]
async fn conditional_headers_do_not_change_404s() {
    for (name, value) in [
        ("if-none-match", "*"),
        ("if-modified-since", "Fri, 31 Dec 2100 23:59:59 GMT"),
        ("if-range", "\"stale-tag\""),
    ] {
        let reply = call_with(
            router(),
            "GET",
            "/_/nope.js",
            &[(name, value), ("range", "bytes=0-3")],
        )
        .await;

        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{name}");
        assert_eq!(reply.body, NOT_FOUND_JSON.as_bytes(), "{name}");
        assert_eq!(reply.header("etag"), None, "{name}");
        assert_eq!(reply.header("last-modified"), None, "{name}");
        assert_eq!(reply.header("content-range"), None, "{name}");
    }
}

#[tokio::test]
async fn pocketbase_policy_matches_go_without_validators() {
    let app = router_with(UiOptions::pocketbase());
    let path = asset_path("assets/", ".js");
    let asset = Assets::get(path).expect("asset embedded");
    let uri = format!("/_/{path}");

    // Go serves the dashboard from a zero-modtime embed.FS, so
    // http.ServeContent emits no Last-Modified and no ETag.
    let reply = call(app.clone(), &uri).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.header("etag"), None);
    assert_eq!(reply.header("last-modified"), None);
    assert_eq!(reply.header("accept-ranges"), Some("bytes"));

    // ... but `If-None-Match: *` still short-circuits (Go's wildcard check).
    let reply = call_with(app.clone(), "GET", &uri, &[("if-none-match", "*")]).await;
    assert_eq!(reply.status, StatusCode::NOT_MODIFIED);
    assert!(reply.body.is_empty());
    assert_eq!(reply.header("etag"), None);
    assert_eq!(reply.header("content-type"), None);
    assert_eq!(reply.header("cache-control"), Some(UPSTREAM_CACHE));

    // No validator means If-Modified-Since can never match.
    let reply = call_with(
        app.clone(),
        "GET",
        &uri,
        &[("if-modified-since", "Fri, 31 Dec 2100 23:59:59 GMT")],
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body, asset.bytes.to_vec());

    // Without validators, If-Range never matches: Range is ignored (Go parity).
    let reply = call_with(
        app,
        "GET",
        &uri,
        &[("range", "bytes=0-3"), ("if-range", "*")],
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body, asset.bytes.to_vec());
}

#[tokio::test]
async fn asset_inventory_is_the_full_pocketbase_build() {
    assert_eq!(Assets::count(), 97);
    assert_eq!(Assets::total_bytes(), 3_038_676);

    let mut paths: Vec<&str> = Assets::paths().collect();
    let count = paths.len();
    paths.sort_unstable();
    paths.dedup();
    assert_eq!(paths.len(), count, "duplicate asset paths");
    assert!(Assets::contains("index.html"));
    assert!(Assets::contains("assets"));
    assert!(!Assets::contains("missing"));
}
