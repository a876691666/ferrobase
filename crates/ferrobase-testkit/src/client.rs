//! HTTP reply type and request helpers for loopback servers.

use std::sync::OnceLock;
use std::time::Duration;

use http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use serde_json::Value;

/// A fully buffered HTTP response.
#[derive(Clone, Debug)]
pub struct Reply {
    /// HTTP status.
    pub status: StatusCode,
    /// Response headers (repeated values preserved).
    pub headers: HeaderMap,
    /// Raw response body.
    pub body: Vec<u8>,
}

impl Reply {
    /// Lossy UTF-8 body text (test diagnostics only; use [`Reply::body`] for
    /// exact bytes).
    #[must_use]
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// Parses the body as JSON.
    ///
    /// # Panics
    ///
    /// Panics with the status/text when the body is empty or invalid JSON.
    #[must_use]
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|error| {
            panic!(
                "response is not JSON (status {}, error {error}): {}",
                self.status,
                self.text()
            )
        })
    }

    /// First value of a response header, or `None`.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }
}

/// Sends a JSON request to `base_url + path`.
///
/// * `body == None` sends an empty body.
/// * A JSON body sets `Content-Type: application/json` unless the caller
///   already provided it.
/// * Redirects are **not** followed and the default client proxy settings are
///   ignored, so a test cannot silently hit a proxy or a different route.
/// * `Connection: close` is sent by default to keep server shutdown
///   deterministic; callers may override it in `headers`.
///
/// # Panics
///
/// Panics if `path` is not rooted, the body cannot be serialized, or the
/// request/response fails.
pub async fn request(
    base_url: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
    headers: HeaderMap,
) -> Reply {
    let body = body.map(|value| {
        serde_json::to_vec(&value)
            .unwrap_or_else(|error| panic!("serialize JSON request body: {error}"))
    });
    let mut headers = headers;
    if body.is_some() && !headers.contains_key(header::CONTENT_TYPE) {
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
    }
    request_raw(base_url, method, path, body, headers).await
}

/// Sends a raw-body request to `base_url + path`.
///
/// This is the escape hatch for multipart/form bodies, streaming payloads and
/// invalid JSON that must reach the router verbatim. The same redirect/proxy/
/// connection rules as [`request`] apply.
///
/// # Panics
///
/// Panics if `path` is not rooted or the request/response fails.
pub async fn request_raw(
    base_url: &str,
    method: Method,
    path: &str,
    body: Option<Vec<u8>>,
    headers: HeaderMap,
) -> Reply {
    assert!(
        path.starts_with('/'),
        "request path must start with '/': {path:?}"
    );
    let url = format!("{}{path}", base_url.trim_end_matches('/'));
    let client = shared_client();

    let mut request = client.request(method, &url);
    for (name, value) in &headers {
        request = request.header(name, value);
    }
    if !headers.contains_key(header::CONNECTION) {
        request = request.header(header::CONNECTION, "close");
    }
    if let Some(body) = body {
        request = request.body(body);
    }

    let response = request
        .send()
        .await
        .unwrap_or_else(|error| panic!("request {url} failed: {error}"));
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .bytes()
        .await
        .unwrap_or_else(|error| panic!("read response body from {url}: {error}"))
        .to_vec();

    Reply {
        status,
        headers,
        body,
    }
}

fn shared_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .expect("build the ferrobase-testkit HTTP client")
    })
}
