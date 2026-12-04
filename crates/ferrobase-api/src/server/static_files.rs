//! Static directory routes, the equivalent of PocketBase's
//! `apis.Static(fsys, indexFallback)` handler (`apis/base.go`).
//!
//! [`crate::server::RouteTable::static_dir`] /
//! [`crate::server::ServerBuilder::static_dir`] mount a directory under a URL
//! prefix and reproduce the handler's behavior:
//!
//! * only `GET`/`HEAD` are served;
//! * a directory redirects to its trailing-slash form and renders its
//!   `index.html`;
//! * `.../index.html` redirects to the directory form;
//! * a missing file is a `404 File not found.` envelope, or the root
//!   `index.html` when the optional SPA fallback is enabled;
//! * `Range`, `If-Range`, the RFC 7232 preconditions, `HEAD` and
//!   `Content-Type` come from the shared `http.ServeContent` implementation in
//!   [`crate::files`] (the same one used by `/api/files`).
//!
//! The prefix is part of the registered axum route (`/public/{*path}`), so the
//! wildcard extracted from the request is the already-decoded relative path;
//! mounting the table elsewhere keeps working without rebasing the handler.
//!
//! There is no `embed.FS` equivalent in this crate yet: `static_fs` accepts an
//! OS directory root, which is what `os.DirFS` wraps upstream. Embedded assets
//! can be materialized to a directory (or served by a plugin that owns its own
//! filesystem) without changing this handler.

use std::path::Path;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};

use crate::error::ApiError;
use crate::files::{ContentPlan, ServedBody, plan_static_content};

/// One static directory mounted at a URL prefix.
#[derive(Debug, Clone)]
pub(crate) struct StaticDirectory {
    /// Directory serving as the filesystem root.
    dir: std::path::PathBuf,
    /// Serve the root `index.html` for missing files (SPA mode).
    index_fallback: bool,
}

impl StaticDirectory {
    pub(crate) fn new(dir: std::path::PathBuf, index_fallback: bool) -> Self {
        Self {
            dir,
            index_fallback,
        }
    }

    /// Serves a request. `relative` is the catch-all wildcard value (`None`
    /// for the bare prefix route).
    pub(crate) async fn dispatch(&self, relative: Option<&str>, request: Request) -> Response {
        if !matches!(*request.method(), Method::GET | Method::HEAD) {
            return ApiError::file_not_found().into_response();
        }

        let Some(relative) = relative else {
            // The bare prefix: PocketBase's static handler sees an empty
            // filename, which `fs.Stat` reports as the root directory. A
            // directory request without a trailing slash is redirected; the
            // root itself renders `index.html`.
            if request.uri().path() == "/" {
                return self.serve("", request).await;
            }
            return redirect_to(&format!("{}/", request.uri().path()), is_head(&request));
        };

        self.serve(relative, request).await
    }

    async fn serve(&self, relative: &str, request: Request) -> Response {
        let is_head = is_head(&request);
        let raw_path = request.uri().path().to_owned();
        let Some(relative) = normalize_relative(relative) else {
            return self.fallback_or_not_found("..", request).await;
        };

        let mut path = self.dir.join(&relative);
        let mut metadata = match tokio::fs::metadata(&path).await {
            Ok(metadata) => metadata,
            Err(error) => return self.missing(&relative, error, request).await,
        };

        if metadata.is_dir() {
            if !raw_path.ends_with('/') {
                return redirect_to(&format!("{raw_path}/"), is_head);
            }
            path = path.join("index.html");
            metadata = match tokio::fs::metadata(&path).await {
                Ok(metadata) => metadata,
                Err(error) => return self.missing(&relative, error, request).await,
            };
        } else if raw_path.ends_with('/') {
            let trimmed = raw_path.trim_end_matches('/');
            if !trimmed.is_empty() {
                return redirect_to(trimmed, is_head);
            }
        } else if let Some(stripped) = raw_path.strip_suffix("index.html") {
            // `apis.Static` uses `strings.CutSuffix`, i.e. any `index.html`
            // suffix is canonicalized, not only a whole path segment.
            return redirect_to(stripped, is_head);
        }

        self.serve_file(&path, &metadata, request).await
    }

    /// `fs.Stat` failure: fall back to the SPA index, or a 404.
    ///
    /// PocketBase only falls back when the entry does not exist (or is a
    /// traversal attempt); other filesystem errors surface as a 500.
    async fn missing(&self, relative: &str, error: std::io::Error, request: Request) -> Response {
        if error.kind() == std::io::ErrorKind::NotFound {
            return self.fallback_or_not_found(relative, request).await;
        }
        ApiError::internal("Something went wrong while processing your request.").into_response()
    }

    async fn fallback_or_not_found(&self, relative: &str, request: Request) -> Response {
        if self.index_fallback && relative != "index.html" {
            let index = self.dir.join("index.html");
            if let Ok(metadata) = tokio::fs::metadata(&index).await
                && metadata.is_file()
            {
                return self.serve_file(&index, &metadata, request).await;
            }
        }
        ApiError::file_not_found().into_response()
    }

    async fn serve_file(
        &self,
        path: &Path,
        metadata: &std::fs::Metadata,
        request: Request,
    ) -> Response {
        let modified = metadata.modified().ok();
        let size = metadata.len();

        // Go's `http.ServeContent` sniffs up to 512 bytes only when the
        // extension does not determine the type.
        let mut file = match tokio::fs::File::open(path).await {
            Ok(file) => file,
            Err(_) => return ApiError::file_not_found().into_response(),
        };
        let mut sniff = [0u8; 512];
        let mut sniff_len = 0;
        while sniff_len < sniff.len() {
            match tokio::io::AsyncReadExt::read(&mut file, &mut sniff[sniff_len..]).await {
                Ok(0) => break,
                Ok(read) => sniff_len += read,
                Err(_) => return ApiError::file_not_found().into_response(),
            }
        }
        let content_type = content_type_for(path, &sniff[..sniff_len]);
        let file = file.into_std().await;

        // `request` is owned here: holding a `&Request` across an await would
        // make the handler future non-`Send` (axum's body is `Send` but not
        // `Sync`).
        let plan = plan_static_content(&request, size, modified, &content_type);
        finish_plan(plan, file)
    }
}

/// Attaches the file body when the negotiated plan still needs bytes.
fn finish_plan(plan: ContentPlan, file: std::fs::File) -> Response {
    if plan.needs_body() {
        plan.finish(Some(ServedBody::File(file)))
    } else {
        plan.finish(None)
    }
}

fn is_head(request: &Request) -> bool {
    request.method() == Method::HEAD
}

/// PocketBase's `Event.Redirect`: only `Location` and the status.
///
/// Go's server adds `Content-Length: 0` for `GET` but nothing for `HEAD` (no
/// write happened), so the empty body uses an unknown size hint for `HEAD`.
fn redirect_to(location: &str, is_head: bool) -> Response {
    let builder = Response::builder()
        .status(StatusCode::MOVED_PERMANENTLY)
        .header(header::LOCATION, location);
    if is_head {
        builder
            .body(Body::new(crate::files::EmptyUnboundedBody))
            .expect("static redirect response is valid")
    } else {
        builder
            .header(header::CONTENT_LENGTH, 0)
            .body(Body::empty())
            .expect("static redirect response is valid")
    }
}

/// Lexically cleans the wildcard path into an `fs`-safe relative path.
///
/// The wildcard value is already percent-decoded by the extractor; literal
/// `..` segments are cleaned like `filepath.Clean`, and an escape above the
/// root is rejected (which triggers the fallback/404, just like `os.DirFS`
/// refusing to open it).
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

#[cfg(test)]
mod tests {
    use super::normalize_relative;

    #[test]
    fn normalize_relative_cleans_and_rejects_escapes() {
        assert_eq!(normalize_relative("").as_deref(), Some(""));
        assert_eq!(
            normalize_relative("docs/index.html").as_deref(),
            Some("docs/index.html")
        );
        assert_eq!(normalize_relative("./a/../b").as_deref(), Some("b"));
        assert_eq!(normalize_relative("/a//b/").as_deref(), Some("a/b"));
        assert_eq!(normalize_relative(".."), None);
        assert_eq!(normalize_relative("a/../../b"), None);
        assert_eq!(normalize_relative("a\\b"), None);
    }
}
