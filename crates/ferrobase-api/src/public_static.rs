//! Static files from `--publicDir` served at `/`.
//!
//! This mirrors PocketBase's `apis.Static(os.DirFS(publicDir), indexFallback)`
//! route (the default `examples/base` app):
//!
//! * only `GET`/`HEAD` are served; all other methods keep the API's 404 envelope;
//! * directories redirect to their trailing-slash form and render their
//!   `index.html`;
//! * `.../index.html` redirects to its directory form;
//! * missing paths fall back to the root `index.html` when `--indexFallback` is
//!   enabled, and return PocketBase's `File not found.` 404 otherwise;
//! * unmatched `/api/*` paths are served here too: Go's catch-all
//!   `GET /{path...}` runs after every API route, so an unregistered
//!   `GET /api/...` (e.g. `GET /api/files/token`) resolves against the public
//!   directory exactly like any other path. This includes serving a file that
//!   happens to live under `<publicDir>/api/`; the API routes themselves are
//!   matched first by the router, so a registered route is never shadowed;
//! * `/_` (the embedded dashboard) is never served from the public directory,
//!   matching Go's separate `GET /_/{path...}` UI route.
//!
//! Responses follow Go's `http.ServeContent`: extension/sniffed `Content-Type`,
//! `Last-Modified`, `Accept-Ranges: bytes`, RFC 7232 preconditions
//! (`If-Match`/`If-Unmodified-Since` -> `412`, `If-Modified-Since`/
//! `If-None-Match: *` -> `304`), `If-Range`, single `Range` responses and
//! `multipart/byteranges` for multiple ranges. A malformed `Range` yields
//! Go's `416` plain-text `invalid range` error; ranges that cannot overlap the
//! representation yield `416` with `Content-Range: bytes */<size>` and
//! `invalid range: failed to overlap` (an empty file ignores the range
//! instead, per Go 1.22+). No `Cache-Control` is emitted, exactly like the
//! upstream static route.
//!
//! One behavior runs *before* routing because it lives in Go's
//! `net/http.ServeMux`, not in the static handler: literal `.`/`..` segments,
//! repeated slashes and a missing leading slash are canonicalized with a
//! `307 Temporary Redirect` (`canonical_path_redirect`, installed as the
//! router's outermost layer). Percent-encoded dots (`%2e%2e`) are **not**
//! canonicalized by the mux; they decode later in the static handler, exactly
//! like Go.

use std::path::Path;
use std::time::SystemTime;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use percent_encoding::percent_decode_str;

use crate::error::ApiError;
use crate::files::{
    BodySpec, ContentPlan, EmptyUnboundedBody, Precondition, RangeError, ServedBody,
    check_preconditions_for_headers, content_range, multipart_boundary, multipart_len, parse_range,
    range_error, set_header,
};

/// Go's `net/http.ServeMux` path canonicalization, applied to every request
/// before any PocketBase middleware or route runs.
///
/// `ServeMux.findHandler` cleans `r.URL.EscapedPath()` and, when the cleaned
/// path differs, answers `307 Temporary Redirect` with a `Location` header and
/// (for `GET`) a short HTML body. Because this happens in the mux itself the
/// response carries none of PocketBase's middleware headers (no `Vary`, no
/// security headers) and no activity-log row.
///
/// Only literal path bytes are cleaned. `%2e%2e` stays encoded here (Go cleans
/// the escaped path), and the static handler decodes and cleans it later.
pub(crate) async fn canonical_path_redirect(request: Request, next: Next) -> Response {
    // CONNECT is not canonicalized by Go's ServeMux, and a `*` request target
    // (OPTIONS *) is not a path.
    if *request.method() != Method::CONNECT {
        let raw_path = request.uri().path();
        if raw_path.starts_with('/') {
            let escaped = escape_non_ascii(raw_path);
            let cleaned = clean_path(&escaped);
            if cleaned != escaped {
                let mut location = cleaned;
                if let Some(query) = request.uri().query() {
                    location.push('?');
                    location.push_str(query);
                }
                let location = escape_non_ascii(&location);
                return cleaned_redirect(&request, &location);
            }
        }
    }
    next.run(request).await
}

/// Go's `net/http.cleanPath`: `path.Clean` with the leading slash guaranteed
/// and a trailing slash preserved (except for the root).
fn clean_path(path: &str) -> String {
    if path.is_empty() {
        return "/".to_owned();
    }
    let prefixed;
    let path = if path.starts_with('/') {
        path
    } else {
        prefixed = format!("/{path}");
        prefixed.as_str()
    };

    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                // `path.Clean` clamps `..` at the root instead of failing.
                segments.pop();
            }
            other => segments.push(other),
        }
    }

    let mut cleaned = segments.join("/");
    cleaned.insert(0, '/');
    if path.ends_with('/') && cleaned != "/" {
        cleaned.push('/');
    }
    cleaned
}

/// `net/http.hexEscapeNonASCII`: only bytes outside ASCII are percent-encoded
/// (uppercase, matching `url.URL.EscapedPath`).
fn escape_non_ascii(value: &str) -> String {
    if value.is_ascii() {
        return value.to_owned();
    }
    let mut escaped = String::with_capacity(value.len() + 8);
    for byte in value.bytes() {
        if byte >= 0x80 {
            escaped.push('%');
            escaped.push_str(&format!("{byte:02X}"));
        } else {
            escaped.push(char::from(byte));
        }
    }
    escaped
}

/// Go's `http.Redirect` reply for an incompatible mux path, including its
/// method-specific body/`Content-Length` asymmetry:
///
/// * `GET` -> `text/html` + `<a href="...">Temporary Redirect</a>.\n\n`;
/// * `HEAD` -> `text/html` and no `Content-Length` (no body was written);
/// * everything else -> `Location` and `Content-Length: 0`.
fn cleaned_redirect(request: &Request, location: &str) -> Response {
    let is_get = request.method() == Method::GET;
    let is_head = request.method() == Method::HEAD;

    let mut builder = Response::builder()
        .status(StatusCode::TEMPORARY_REDIRECT)
        .header(header::LOCATION, location);
    if is_get || is_head {
        builder = builder.header(header::CONTENT_TYPE, "text/html; charset=utf-8");
    }

    if is_get {
        // `http.Redirect` writes the line and `fmt.Fprintln` adds a newline.
        let body = format!(
            "<a href=\"{}\">Temporary Redirect</a>.\n\n",
            html_escape(location)
        );
        builder = builder.header(header::CONTENT_LENGTH, body.len());
        return builder
            .body(Body::from(body))
            .expect("static redirect response is valid");
    }
    if is_head {
        builder.body(Body::new(EmptyUnboundedBody))
    } else {
        builder.body(Body::empty())
    }
    .expect("static redirect response is valid")
}

/// Go's `htmlReplacer` used for the redirect body.
fn html_escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&#34;"),
            '\'' => escaped.push_str("&#39;"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// Serves the request from the configured public directory, or returns the
/// PocketBase 404 envelope.
pub(crate) async fn dispatch(app: &ferrobase_core::App, request: Request) -> Response {
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return not_found();
    }

    let is_head = request.method() == Method::HEAD;
    let raw_path = request.uri().path();
    let Some(decoded) = percent_decode_str(raw_path).decode_utf8().ok() else {
        return not_found();
    };
    if is_reserved(&decoded) {
        return not_found();
    }

    let config = app.config();
    let index_fallback = config.index_fallback;

    let Some(relative) = normalize_relative(&decoded) else {
        return fallback_or_not_found(
            &config.public_dir,
            index_fallback,
            "..",
            request.headers(),
            is_head,
        )
        .await;
    };
    // Re-check after cleaning so `//_/...` or `/a/../_/...` cannot reach a
    // dashboard decoy either.
    if is_reserved(&format!("/{relative}")) {
        return not_found();
    }

    let public_dir = &config.public_dir;
    let mut file_path = public_dir.join(&relative);
    let mut metadata = match tokio::fs::metadata(&file_path).await {
        Ok(metadata) => metadata,
        Err(_) => {
            return fallback_or_not_found(
                public_dir,
                index_fallback,
                &relative,
                request.headers(),
                is_head,
            )
            .await;
        }
    };

    if metadata.is_dir() {
        if !raw_path.ends_with('/') {
            return redirect_to(&safe_redirect_path(&format!("{raw_path}/")), is_head);
        }
        file_path = file_path.join("index.html");
        metadata = match tokio::fs::metadata(&file_path).await {
            Ok(metadata) => metadata,
            Err(_) => {
                return fallback_or_not_found(
                    public_dir,
                    index_fallback,
                    &relative,
                    request.headers(),
                    is_head,
                )
                .await;
            }
        };
    } else if raw_path.ends_with('/') {
        let trimmed = raw_path.trim_end_matches('/');
        if !trimmed.is_empty() {
            return redirect_to(&safe_redirect_path(trimmed), is_head);
        }
    } else if let Some(stripped) = raw_path.strip_suffix("index.html") {
        return redirect_to(&safe_redirect_path(stripped), is_head);
    }

    serve_file(&file_path, &metadata, request.headers(), is_head).await
}

/// PocketBase serves its catch-all static route last, so any unregistered path
/// (including `/api/...`) can be answered from `pb_public`. The embedded
/// dashboard (`/_`) is the one prefix with its own later wildcard route and
/// must never be answered from the public directory.
fn is_reserved(path: &str) -> bool {
    path == "/_" || path.starts_with("/_/")
}

/// Lexically cleans a URL path into an `fs`-safe relative path.
///
/// Rejects NUL/backslashes and paths that escape above the public root, which
/// makes `os.DirFS.Open` fail in Go (and therefore triggers the fallback/404).
fn normalize_relative(path: &str) -> Option<String> {
    if path.contains('\0') || path.contains('\\') {
        return None;
    }

    let mut segments: Vec<&str> = Vec::new();
    for segment in path.trim_start_matches('/').split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop()?;
            }
            other => segments.push(other),
        }
    }
    Some(segments.join("/"))
}

/// Missing-file behavior: SPA fallback to the root `index.html`, else 404.
async fn fallback_or_not_found(
    public_dir: &Path,
    index_fallback: bool,
    filename: &str,
    headers: &HeaderMap,
    is_head: bool,
) -> Response {
    if index_fallback && filename != "index.html" {
        let index = public_dir.join("index.html");
        if let Ok(metadata) = tokio::fs::metadata(&index).await
            && metadata.is_file()
        {
            return serve_file(&index, &metadata, headers, is_head).await;
        }
    }
    not_found()
}

fn not_found() -> Response {
    ApiError::file_not_found().into_response()
}

/// PocketBase's `Event.Redirect`: only `Location` and the status, no body or
/// `Content-Type`. Go's server adds `Content-Length: 0` for `GET` but nothing
/// for `HEAD`, so the empty body uses an unknown size hint for `HEAD`.
fn redirect_to(location: &str, is_head: bool) -> Response {
    let builder = Response::builder()
        .status(StatusCode::MOVED_PERMANENTLY)
        .header(header::LOCATION, location);
    if is_head {
        builder
            .body(Body::new(EmptyUnboundedBody))
            .expect("static redirect response is valid")
    } else {
        builder
            .header(header::CONTENT_LENGTH, 0)
            .body(Body::empty())
            .expect("static redirect response is valid")
    }
}

/// Collapses leading `//`/`\\` so a crafted path cannot become an open
/// redirect (`safeRedirectPath` in Go's `apis/base.go`).
fn safe_redirect_path(path: &str) -> String {
    let bytes = path.as_bytes();
    if path.len() > 1 && matches!(bytes[0], b'/' | b'\\') && matches!(bytes[1], b'/' | b'\\') {
        return format!("/{}", path.trim_start_matches(['/', '\\']));
    }
    path.to_owned()
}

/// Serves one file with Go `http.ServeContent`-compatible headers.
///
/// The file is streamed from disk: `HEAD`, `304`, `412` and `416` never read
/// the body, a full `GET` is copied in bounded chunks, and a single `Range`
/// seeks directly to the requested slice. `http.ServeContent` detects the
/// content type only after the precondition/range checks, so the 512-byte
/// sniff happens at the same point and is skipped for conditional responses.
async fn serve_file(
    path: &Path,
    metadata: &std::fs::Metadata,
    headers: &HeaderMap,
    is_head: bool,
) -> Response {
    let modified = metadata.modified().ok();
    let size = metadata.len();

    // Go's `http.ServeContent` runs the RFC 7232 checks before anything else:
    // `If-Match`/`If-Unmodified-Since` yield `412`, then
    // `If-None-Match`/`If-Modified-Since` yield `304`. `Proceed` carries the
    // effective `Range` value: `If-Range` that does not match the mtime drops
    // it (serving the whole representation).
    let range = match check_preconditions_for_headers(headers, modified.map(DateTime::<Utc>::from))
    {
        Precondition::Failed => return precondition_failed(modified, is_head),
        Precondition::NotModified => return not_modified(modified),
        Precondition::Proceed(range) => range,
    };

    let mut ranges = match parse_range(range.as_deref(), size) {
        Ok(ranges) => ranges,
        // Go 1.22+: an empty file ignores the Range header and returns 200.
        Err(RangeError::NoOverlap) if size == 0 => Vec::new(),
        Err(RangeError::NoOverlap) => {
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                axum::http::HeaderValue::from_str(&format!("bytes */{size}"))
                    .expect("content range is valid"),
            );
            return range_error(response, is_head, "invalid range: failed to overlap");
        }
        Err(RangeError::Invalid) => {
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
            return range_error(response, is_head, "invalid range");
        }
    };
    // Go ignores ranges whose combined size exceeds the file (range flood
    // protection) and serves the whole representation instead.
    if ranges
        .iter()
        .fold(0u64, |total, range| total.saturating_add(range.length))
        > size
    {
        ranges.clear();
    }

    // Open the file only now: conditional and unsatisfiable requests above do
    // not touch its bytes. The 512-byte prefix is read for content sniffing,
    // exactly where `http.ServeContent` does it; the streaming body later
    // seeks to position 0 (or the range start) itself.
    let mut file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(_) => return not_found(),
    };
    let mut sniff = [0u8; 512];
    let mut sniff_len = 0;
    // Go uses `io.ReadFull`, so fill the sniff buffer unless EOF is reached.
    while sniff_len < sniff.len() {
        match tokio::io::AsyncReadExt::read(&mut file, &mut sniff[sniff_len..]).await {
            Ok(0) => break,
            Ok(read) => sniff_len += read,
            Err(_) => return not_found(),
        }
    }
    let content_type = content_type_for(path, &sniff[..sniff_len]);
    let file = file.into_std().await;

    let mut response = Response::new(Body::empty());
    {
        let response_headers = response.headers_mut();
        set_header(response_headers, header::ACCEPT_RANGES, "bytes");
        if let Some(modified) = modified {
            set_header(
                response_headers,
                header::LAST_MODIFIED,
                httpdate::fmt_http_date(modified),
            );
        }
    }

    let spec = match ranges.len() {
        0 => {
            *response.status_mut() = StatusCode::OK;
            {
                let response_headers = response.headers_mut();
                set_header(response_headers, header::CONTENT_TYPE, content_type);
                set_header(response_headers, header::CONTENT_LENGTH, size.to_string());
            }
            Some(BodySpec::Full { size })
        }
        1 => {
            let range = ranges[0];
            *response.status_mut() = StatusCode::PARTIAL_CONTENT;
            {
                let response_headers = response.headers_mut();
                set_header(response_headers, header::CONTENT_TYPE, content_type);
                set_header(
                    response_headers,
                    header::CONTENT_RANGE,
                    content_range(range, size),
                );
                set_header(
                    response_headers,
                    header::CONTENT_LENGTH,
                    range.length.to_string(),
                );
            }
            Some(BodySpec::Range(range))
        }
        _ => {
            // Go serves `multipart/byteranges` for two or more satisfiable
            // ranges; the boundary is random like `mime/multipart`'s.
            let boundary = multipart_boundary();
            let length = multipart_len(&ranges, size, &content_type, &boundary);
            *response.status_mut() = StatusCode::PARTIAL_CONTENT;
            {
                let response_headers = response.headers_mut();
                set_header(
                    response_headers,
                    header::CONTENT_TYPE,
                    format!("multipart/byteranges; boundary={boundary}"),
                );
                set_header(response_headers, header::CONTENT_LENGTH, length.to_string());
            }
            Some(BodySpec::Multipart {
                boundary,
                ranges,
                size,
                content_type,
            })
        }
    };

    let plan = ContentPlan::from_parts(response, if is_head { None } else { spec });
    plan.finish(Some(ServedBody::File(file)))
}

/// The bytes used for content sniffing when the extension is unknown.
fn content_type_for(path: &Path, sniff: &[u8]) -> String {
    if let Some(content_type) = mime_guess::from_path(path).first_raw() {
        if content_type.starts_with("text/") && !content_type.contains("charset") {
            return format!("{content_type}; charset=utf-8");
        }
        return content_type.to_owned();
    }

    if sniff.is_empty() || sniff.iter().all(|byte| is_text_byte(*byte)) {
        "text/plain; charset=utf-8".to_owned()
    } else {
        "application/octet-stream".to_owned()
    }
}

fn is_text_byte(byte: u8) -> bool {
    matches!(byte, b'\t' | b'\n' | b'\r') || (0x20..=0x7e).contains(&byte) || byte >= 0x80
}

/// Go's `http.ServeContent` `412 Precondition Failed` reply: no body and the
/// `Last-Modified` header the static handler set before serving. Go's server
/// adds `Content-Length: 0` for `GET` but nothing for `HEAD` (no write
/// happened), so the empty body uses an unknown size hint for `HEAD`.
fn precondition_failed(modified: Option<SystemTime>, is_head: bool) -> Response {
    let mut builder = Response::builder().status(StatusCode::PRECONDITION_FAILED);
    if let Some(modified) = modified {
        builder = builder.header(header::LAST_MODIFIED, httpdate::fmt_http_date(modified));
    }
    if is_head {
        builder
            .body(Body::new(EmptyUnboundedBody))
            .expect("static 412 response is valid")
    } else {
        builder
            .header(header::CONTENT_LENGTH, 0)
            .body(Body::empty())
            .expect("static 412 response is valid")
    }
}

/// Go's `writeNotModified`: no `Content-Type`, `Content-Length`,
/// `Content-Encoding` or `Accept-Ranges` (the latter is only set once
/// `ServeContent` starts writing the representation). `Last-Modified` stays
/// because static responses carry no `ETag`.
fn not_modified(modified: Option<SystemTime>) -> Response {
    let mut builder = Response::builder().status(StatusCode::NOT_MODIFIED);
    if let Some(modified) = modified {
        builder = builder.header(header::LAST_MODIFIED, httpdate::fmt_http_date(modified));
    }
    // `Body::empty()` has an exact size hint of 0, which makes axum re-add
    // `content-length: 0`; use an empty body with an unknown size hint instead.
    builder
        .body(Body::new(EmptyUnboundedBody))
        .expect("static 304 response is valid")
}

#[cfg(test)]
mod tests {
    use super::{clean_path, escape_non_ascii, html_escape};

    /// Cases mirror Go's `net/http.cleanPath` (`path.Clean` + trailing slash
    /// preservation + guaranteed leading slash).
    #[test]
    fn clean_path_matches_go_clean_path() {
        for (input, expected) in [
            ("", "/"),
            ("a/b", "/a/b"),
            ("/", "/"),
            ("/a/b", "/a/b"),
            ("/a/./b/../c", "/a/c"),
            ("/../a", "/a"),
            ("/a//b", "/a/b"),
            ("/a/", "/a/"),
            ("/a/..", "/"),
            ("/a/../", "/"),
            ("/docs//", "/docs/"),
            ("/.", "/"),
            ("/..", "/"),
            ("//", "/"),
            ("/a/b/..", "/a"),
            ("/a/b/../", "/a/"),
            ("////a", "/a"),
        ] {
            assert_eq!(clean_path(input), expected, "{input:?}");
        }
    }

    #[test]
    fn escape_non_ascii_matches_go_hex_escape() {
        assert_eq!(escape_non_ascii("/a/b"), "/a/b");
        assert_eq!(escape_non_ascii("/aé/b"), "/a%C3%A9/b");
        assert_eq!(escape_non_ascii("/é/../app.txt"), "/%C3%A9/../app.txt");
    }

    #[test]
    fn html_escape_matches_go_redirect_body_escaping() {
        assert_eq!(html_escape("/app.txt?a=1&b=2"), "/app.txt?a=1&amp;b=2");
        assert_eq!(html_escape("<\"'>"), "&lt;&#34;&#39;&gt;");
    }
}
