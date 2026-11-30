//! Safe remote-file download used by the OAuth2 avatar mapping.
//!
//! This is the Rust counterpart of PocketBase's `safeFileFromURL`
//! (`apis/record_auth_with_oauth2.go`) plus the `safeHTTPClient` host checks
//! that surround it:
//!
//! - only `http`/`https` URLs are allowed (no `file:`, `ftp:`, ...);
//! - redirects are followed manually and every hop is re-validated (scheme and
//!   host) instead of letting the HTTP client follow them blindly;
//! - by default loopback, private, link-local, multicast and unspecified
//!   addresses are rejected to reduce the impact of a compromised provider
//!   returning an internal-network URL (exactly like Go's `safeHTTPClient`);
//! - the whole operation (DNS + connect + redirects + body) is bounded by a
//!   10 second timeout and the body by a 10 MiB limit;
//! - the downloaded payload must actually be an image (magic-byte detection).
//!
//! The same guarded, redirect-validating transfer is reused by the OIDC
//! metadata fetches (`jwksURL` and discovery documents) through
//! [`safe_fetch_bytes`]. Those callers additionally set
//! [`SafeFileOptions::require_https`] and a much smaller body cap, so a
//! collection-configured URL cannot be used as an SSRF primitive or to make the
//! server buffer an unbounded response.
//!
//! The filename matches Go's behavior: PocketBase passes `path.Base(url)` of
//! the **original** URL to `filesystem.NewFileFromBytes`, so the query string
//! is part of the "name" and the extension is detected from the content when
//! the path has none (for example GitHub's `.../u/123?v=4`). The returned
//! [`DownloadedFile::original_name`] is that raw base name; the storage layer
//! applies PocketBase's `normalizeName` when persisting it.
//!
//! The limits and the private-host allowance are exposed through
//! [`SafeFileOptions`] so the API layer can be exercised by tests against a
//! local mock server without ever touching the public network.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use ferrobase_files::mime;
use url::{Host, Url};

/// Timeout applied to the whole download (DNS, redirects and body).
///
/// Matches the `context.WithTimeout(..., 10*time.Second)` in PocketBase's
/// OAuth2 avatar block.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum number of bytes accepted from the remote server.
///
/// PocketBase passes `DefaultMaxBodySize` (the global 32 MiB body limit) to
/// `safeFileFromURL`; the OAuth2 avatar handler is documented (and validated
/// by the file field) at ~10 MiB, which is the limit used here.
pub const DEFAULT_MAX_BYTES: usize = 10 * 1024 * 1024;

/// Maximum number of redirects followed before giving up.
pub const MAX_REDIRECTS: usize = 10;

/// Body cap for OIDC metadata documents (JWKS/discovery are small JSON).
pub const METADATA_MAX_BYTES: usize = 1024 * 1024;

/// Options controlling [`safe_file_from_url`] / [`safe_fetch_bytes`].
///
/// The default is the production-safe avatar configuration. Tests that run
/// against a loopback mock server set [`SafeFileOptions::allow_private_hosts`]
/// to `true`; OIDC metadata callers also set
/// [`SafeFileOptions::require_https`].
#[derive(Debug, Clone)]
pub struct SafeFileOptions {
    /// Timeout applied to the whole download.
    pub timeout: Duration,
    /// Maximum accepted body size in bytes.
    pub max_bytes: usize,
    /// Maximum number of redirect hops.
    pub max_redirects: usize,
    /// Whether loopback/private/link-local hosts are allowed.
    ///
    /// Production must keep this `false`; only tests (which use a local mock
    /// server) enable it.
    pub allow_private_hosts: bool,
    /// Whether a plain `http` URL is rejected (except for the explicit
    /// loopback/test allowance configured by the caller).
    pub require_https: bool,
}

impl Default for SafeFileOptions {
    fn default() -> Self {
        SafeFileOptions {
            timeout: DEFAULT_TIMEOUT,
            max_bytes: DEFAULT_MAX_BYTES,
            max_redirects: MAX_REDIRECTS,
            allow_private_hosts: false,
            require_https: false,
        }
    }
}

impl SafeFileOptions {
    /// Enables private/loopback hosts (only for tests against a mock server).
    #[must_use]
    pub fn with_private_hosts_allowed(mut self, allowed: bool) -> Self {
        self.allow_private_hosts = allowed;
        self
    }

    /// Requires `https` for every hop (`http` remains available to the
    /// explicit loopback/test allowance).
    #[must_use]
    pub fn with_https_required(mut self, required: bool) -> Self {
        self.require_https = required;
        self
    }

    /// Overrides the download timeout.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Overrides the maximum body size.
    #[must_use]
    pub fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }
}

/// A successfully downloaded avatar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadedFile {
    /// Raw downloaded bytes.
    pub bytes: Vec<u8>,
    /// `path.Base(original_url)` — the name handed to the storage normalizer.
    pub original_name: String,
    /// Detected content type (always `image/*`).
    pub content_type: String,
}

/// Errors produced by [`safe_file_from_url`].
///
/// Every variant means "the avatar could not be retrieved"; the OAuth2 handler
/// logs it and omits the avatar field instead of failing the authentication.
#[derive(Debug, thiserror::Error)]
pub enum SafeFileError {
    /// The URL could not be parsed.
    #[error("invalid file URL: {0}")]
    InvalidUrl(String),

    /// The URL (or a redirect target) does not use `http`/`https`.
    #[error("unsupported URL scheme {0:?} (only http and https are allowed)")]
    UnsupportedScheme(String),

    /// The URL resolves to a disallowed (loopback/private/...) address.
    #[error("host {0:?} is not allowed")]
    DisallowedHost(String),

    /// The server responded with a non-2xx/3xx status.
    #[error("failed to download url {url} ({status})")]
    HttpStatus {
        /// Requested URL.
        url: String,
        /// Response status code.
        status: u16,
    },

    /// Too many redirects.
    #[error("too many redirects (limit {0})")]
    TooManyRedirects(usize),

    /// The body exceeded [`SafeFileOptions::max_bytes`].
    #[error("file is larger than the {0} bytes limit")]
    TooLarge(usize),

    /// The downloaded payload is not an image.
    #[error("downloaded content is not an image ({0})")]
    NotImage(String),

    /// The transfer failed (network error, invalid redirect, ...).
    #[error("failed to download file: {0}")]
    Request(String),

    /// The download did not finish within [`SafeFileOptions::timeout`].
    #[error("file download timed out after {0:?}")]
    Timeout(Duration),

    /// The server returned an empty body.
    #[error("cannot create an empty file")]
    Empty,
}

/// Downloads `url` and validates it as an avatar image.
///
/// See the module docs for the exact guards. The returned file is not written
/// anywhere; callers hand it to [`ferrobase_files::Storage::save`].
pub async fn safe_file_from_url(
    url: &str,
    options: &SafeFileOptions,
) -> Result<DownloadedFile, SafeFileError> {
    // `path.Base` of the original URL, exactly like Go (before any redirect).
    let original_name = path_base(url);
    let bytes = match tokio::time::timeout(options.timeout, fetch_remote_bytes(url, options)).await
    {
        Ok(result) => result?,
        Err(_) => return Err(SafeFileError::Timeout(options.timeout)),
    };
    if bytes.is_empty() {
        return Err(SafeFileError::Empty);
    }

    let content_type = mime::detect_content_type_with_name(&bytes, &original_name);
    if !content_type.starts_with("image/") {
        return Err(SafeFileError::NotImage(content_type));
    }

    Ok(DownloadedFile {
        bytes,
        original_name,
        content_type,
    })
}

/// Fetches `url` with the same scheme/host/redirect guards as
/// [`safe_file_from_url`] and returns the raw body, without requiring it to be
/// an image.
///
/// Used by the OIDC metadata fetches (`jwksURL`/discovery), which pass a
/// smaller [`SafeFileOptions::max_bytes`] and `require_https = true`.
///
/// # Errors
///
/// See [`SafeFileError`].
pub(crate) async fn safe_fetch_bytes(
    url: &str,
    options: &SafeFileOptions,
) -> Result<Vec<u8>, SafeFileError> {
    match tokio::time::timeout(options.timeout, fetch_remote_bytes(url, options)).await {
        Ok(result) => result,
        Err(_) => Err(SafeFileError::Timeout(options.timeout)),
    }
}

async fn fetch_remote_bytes(
    url: &str,
    options: &SafeFileOptions,
) -> Result<Vec<u8>, SafeFileError> {
    // Redirects are handled manually so that every hop can be validated.
    //
    // The custom DNS resolver validates the addresses at *connect* time. The
    // pre-resolution in `validate_target` alone is a time-of-check/time-of-use
    // race: a hostile authoritative DNS server can answer the pre-check with a
    // public address and the actual connection attempt with an internal one
    // (DNS rebinding, finding F8). Requiring the connection's own resolution to
    // pass `check_ip` closes that window.
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(SafeDnsResolver {
            allow_private_hosts: options.allow_private_hosts,
        }))
        .build()
        .map_err(|error| SafeFileError::Request(error.to_string()))?;

    let mut current =
        Url::parse(url).map_err(|error| SafeFileError::InvalidUrl(error.to_string()))?;
    let mut redirects = 0usize;

    loop {
        validate_target(&current, options).await?;

        let response = client
            .get(current.clone())
            .send()
            .await
            .map_err(request_error)?;

        let status = response.status();
        if is_redirect(status.as_u16()) {
            redirects += 1;
            if redirects > options.max_redirects {
                return Err(SafeFileError::TooManyRedirects(options.max_redirects));
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| {
                    SafeFileError::Request(format!(
                        "redirect response from {current} has no Location header"
                    ))
                })?;
            current = current
                .join(location)
                .map_err(|error| SafeFileError::InvalidUrl(error.to_string()))?;
            continue;
        }

        // Go's `safeFileFromURL` accepts 200..399 and rejects everything else.
        if !(200..=399).contains(&status.as_u16()) {
            return Err(SafeFileError::HttpStatus {
                url: current.to_string(),
                status: status.as_u16(),
            });
        }

        if let Some(length) = response.content_length()
            && length > options.max_bytes as u64
        {
            return Err(SafeFileError::TooLarge(options.max_bytes));
        }

        let mut response = response;
        let mut bytes = Vec::with_capacity(
            response
                .content_length()
                .unwrap_or(0)
                .min(options.max_bytes as u64) as usize,
        );
        while let Some(chunk) = response.chunk().await.map_err(request_error)? {
            if bytes.len() + chunk.len() > options.max_bytes {
                return Err(SafeFileError::TooLarge(options.max_bytes));
            }
            bytes.extend_from_slice(&chunk);
        }

        return Ok(bytes);
    }
}

/// DNS resolver that applies [`check_ip`] to the addresses actually used for
/// the connection.
///
/// This is deliberately separate from the pre-flight [`validate_target`] check:
/// validating only the pre-flight lookup leaves a DNS-rebinding window between
/// that lookup and the HTTP client's own lookup (finding F8). reqwest resolves
/// through this resolver immediately before dialing, so an internal address can
/// never be connected to even when the two lookups return different answers.
#[derive(Debug, Clone)]
struct SafeDnsResolver {
    allow_private_hosts: bool,
}

impl reqwest::dns::Resolve for SafeDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        let allow_private_hosts = self.allow_private_hosts;
        Box::pin(async move {
            let resolved: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { Box::new(error) })?
                .collect();
            if resolved.is_empty() {
                return Err(format!("host {host:?} resolved to no addresses").into());
            }
            if !allow_private_hosts {
                for address in &resolved {
                    check_ip(address.ip()).map_err(
                        |error| -> Box<dyn std::error::Error + Send + Sync> { Box::new(error) },
                    )?;
                }
            }
            Ok(Box::new(resolved.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

fn request_error(error: reqwest::Error) -> SafeFileError {
    if error.is_timeout() {
        SafeFileError::Timeout(DEFAULT_TIMEOUT)
    } else {
        SafeFileError::Request(error.to_string())
    }
}

/// Validates one URL hop (the initial URL or a redirect target).
async fn validate_target(url: &Url, options: &SafeFileOptions) -> Result<(), SafeFileError> {
    match url.scheme() {
        "https" => {}
        // Avatar downloads keep Go's `safeFileFromURL` behavior (plain http is
        // accepted). OIDC metadata callers set `require_https`; they still get
        // the explicit loopback/test allowance because that option also sets
        // `allow_private_hosts`.
        "http" if !options.require_https || options.allow_private_hosts => {}
        "http" => {
            return Err(SafeFileError::UnsupportedScheme(
                "http (https required)".to_owned(),
            ));
        }
        other => return Err(SafeFileError::UnsupportedScheme(other.to_owned())),
    }

    if options.allow_private_hosts {
        return Ok(());
    }

    let Some(host) = url.host() else {
        return Err(SafeFileError::InvalidUrl("URL has no host".to_owned()));
    };

    match host {
        Host::Ipv4(ip) => check_ip(IpAddr::V4(ip)),
        Host::Ipv6(ip) => check_ip(IpAddr::V6(ip)),
        Host::Domain(domain) => {
            if domain.eq_ignore_ascii_case("localhost") || domain.ends_with(".localhost") {
                return Err(SafeFileError::DisallowedHost(domain.to_owned()));
            }

            let port = url.port_or_known_default().unwrap_or(80);
            let addresses: Vec<_> = tokio::net::lookup_host((domain, port))
                .await
                .map_err(|_| SafeFileError::DisallowedHost(domain.to_owned()))?
                .collect();
            if addresses.is_empty() {
                return Err(SafeFileError::DisallowedHost(domain.to_owned()));
            }
            for address in addresses {
                check_ip(address.ip())?;
            }
            Ok(())
        }
    }
}

fn check_ip(ip: IpAddr) -> Result<(), SafeFileError> {
    // `::ffff:127.0.0.1` style addresses must be judged by their IPv4 form.
    let disallowed = match ip {
        IpAddr::V4(ip) => is_disallowed_ipv4(ip),
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(ip) => is_disallowed_ipv4(ip),
            None => is_disallowed_ipv6(ip),
        },
    };
    if disallowed {
        return Err(SafeFileError::DisallowedHost(ip.to_string()));
    }
    Ok(())
}

fn is_disallowed_ipv4(ip: Ipv4Addr) -> bool {
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || ip.is_unspecified()
}

fn is_disallowed_ipv6(ip: Ipv6Addr) -> bool {
    ip.is_loopback()
        || ip.is_unique_local()
        || ip.is_unicast_link_local()
        || ip.is_multicast()
        || ip.is_unspecified()
}

/// Go's `path.Base` for the raw URL string.
///
/// This intentionally operates on the string (not the parsed URL) because
/// PocketBase passes `path.Base(url)` including a possible query string, for
/// example `123?v=4` for GitHub avatar URLs.
fn path_base(raw: &str) -> String {
    if raw.is_empty() {
        return ".".to_owned();
    }
    let trimmed = raw.trim_end_matches('/');
    match trimmed.rsplit('/').next() {
        Some("") | None => "/".to_owned(),
        Some(base) => base.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;

    fn test_options() -> SafeFileOptions {
        SafeFileOptions::default().with_private_hosts_allowed(true)
    }

    #[test]
    fn path_base_matches_go() {
        assert_eq!(path_base("https://example.com/avatar.png"), "avatar.png");
        assert_eq!(
            path_base("https://avatars.githubusercontent.com/u/123?v=4"),
            "123?v=4"
        );
        assert_eq!(path_base("https://example.com/a/b/"), "b");
        assert_eq!(path_base("https://example.com"), "example.com");
        assert_eq!(path_base("/"), "/");
        assert_eq!(path_base(""), ".");
    }

    #[tokio::test]
    async fn rejects_non_http_schemes_without_any_request() {
        let error = safe_file_from_url("file:///etc/passwd", &test_options())
            .await
            .unwrap_err();
        assert!(matches!(error, SafeFileError::UnsupportedScheme(scheme) if scheme == "file"));

        let error = safe_file_from_url("ftp://example.com/a.png", &test_options())
            .await
            .unwrap_err();
        assert!(matches!(error, SafeFileError::UnsupportedScheme(scheme) if scheme == "ftp"));
    }

    #[tokio::test]
    async fn rejects_loopback_and_private_hosts_by_default() {
        for url in [
            "http://127.0.0.1:1/a.png",
            "http://10.0.0.1/a.png",
            "http://192.168.1.1/a.png",
            "http://169.254.169.254/latest/meta-data",
            "http://[::1]/a.png",
            "http://[fd00::1]/a.png",
            "http://localhost:1/a.png",
        ] {
            let error = safe_file_from_url(url, &SafeFileOptions::default())
                .await
                .unwrap_err();
            assert!(
                matches!(error, SafeFileError::DisallowedHost(_)),
                "{url}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn rejects_invalid_urls() {
        let error = safe_file_from_url("not a url", &test_options())
            .await
            .unwrap_err();
        assert!(matches!(error, SafeFileError::InvalidUrl(_)));
    }

    #[test]
    fn default_limits_match_the_oauth2_contract() {
        let options = SafeFileOptions::default();
        assert_eq!(options.timeout, Duration::from_secs(10));
        assert_eq!(options.max_bytes, 10 * 1024 * 1024);
        assert_eq!(options.max_redirects, 10);
        assert!(!options.allow_private_hosts);
    }

    // 8-byte PNG signature: enough for magic-byte detection.
    const PNG_HEADER: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

    async fn spawn(router: axum::Router) -> String {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind mock server");
        let address = listener.local_addr().expect("mock address");
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        format!("http://{address}")
    }

    #[tokio::test]
    async fn follows_redirects_and_keeps_the_original_url_name() {
        let base = spawn(
            axum::Router::new()
                .route(
                    "/go",
                    get(|| async { axum::response::Redirect::temporary("/pic") }),
                )
                .route(
                    "/pic",
                    get(|| async {
                        (
                            [(axum::http::header::CONTENT_TYPE, "image/png")],
                            PNG_HEADER,
                        )
                    }),
                ),
        )
        .await;

        let file = safe_file_from_url(&format!("{base}/go"), &test_options())
            .await
            .expect("redirected download");
        assert_eq!(file.original_name, "go");
        assert_eq!(file.content_type, "image/png");
        assert_eq!(file.bytes, PNG_HEADER);
    }

    #[tokio::test]
    async fn rejects_a_redirect_to_a_non_http_scheme() {
        let base = spawn(axum::Router::new().route(
            "/go",
            get(|| async {
                axum::response::Response::builder()
                    .status(axum::http::StatusCode::FOUND)
                    .header(axum::http::header::LOCATION, "file:///etc/passwd")
                    .body(axum::body::Body::empty())
                    .expect("redirect response")
            }),
        ))
        .await;

        let error = safe_file_from_url(&format!("{base}/go"), &test_options())
            .await
            .unwrap_err();
        assert!(matches!(error, SafeFileError::UnsupportedScheme(scheme) if scheme == "file"));
    }

    #[tokio::test]
    async fn rejects_error_status_and_empty_bodies() {
        let base = spawn(
            axum::Router::new()
                .route(
                    "/missing",
                    get(|| async { axum::http::StatusCode::NOT_FOUND }),
                )
                .route(
                    "/empty",
                    get(|| async { ([(axum::http::header::CONTENT_TYPE, "image/png")], &[][..]) }),
                ),
        )
        .await;

        let error = safe_file_from_url(&format!("{base}/missing"), &test_options())
            .await
            .unwrap_err();
        assert!(
            matches!(error, SafeFileError::HttpStatus { status: 404, .. }),
            "{error}"
        );

        let error = safe_file_from_url(&format!("{base}/empty"), &test_options())
            .await
            .unwrap_err();
        assert!(matches!(error, SafeFileError::Empty), "{error}");
    }

    /// Finding F8: the connect-time resolver (the one reqwest actually dials
    /// through) must reject private/loopback answers, so a second DNS answer
    /// that differs from the pre-flight lookup cannot reach the internal
    /// network (DNS rebinding).
    #[tokio::test]
    async fn connect_time_dns_resolver_rejects_private_addresses() {
        use std::str::FromStr;

        use reqwest::dns::Resolve;

        let resolver = SafeDnsResolver {
            allow_private_hosts: false,
        };
        let name = reqwest::dns::Name::from_str("localhost").expect("name");
        assert!(
            resolver.resolve(name).await.is_err(),
            "the connect-time resolver must reject a loopback DNS answer"
        );

        // The narrow test-only escape hatch still works for mock servers.
        let resolver = SafeDnsResolver {
            allow_private_hosts: true,
        };
        let name = reqwest::dns::Name::from_str("localhost").expect("name");
        let addresses = resolver.resolve(name).await.expect("allowed");
        assert!(
            addresses
                .into_iter()
                .all(|address| address.ip().is_loopback())
        );
    }
}
