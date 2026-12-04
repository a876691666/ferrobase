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

    /// Asserts the HTTP status.
    ///
    /// # Panics
    ///
    /// Panics with the actual status and the response text when they differ.
    #[track_caller]
    pub fn assert_status(&self, status: u16) -> &Self {
        let expected = StatusCode::from_u16(status)
            .unwrap_or_else(|error| panic!("invalid expected HTTP status {status}: {error}"));
        assert_eq!(
            self.status,
            expected,
            "unexpected HTTP status {} (body: {})",
            self.status,
            self.text()
        );
        self
    }

    /// Asserts a successful (`200`) response.
    ///
    /// # Panics
    ///
    /// Panics when the status is not `200`.
    #[track_caller]
    pub fn assert_ok(&self) -> &Self {
        self.assert_status(200)
    }

    /// Asserts PocketBase's error envelope.
    ///
    /// Checks the HTTP status, the JSON `status` field (which must equal the
    /// HTTP status; PocketBase mirrors it), `message`, and that `data` is a
    /// JSON object. One call replaces the four separate assertions a contract
    /// test used to write.
    ///
    /// # Panics
    ///
    /// Panics when the status, `status` field, `message`, or `data` shape
    /// differs, or when the body is not JSON.
    #[track_caller]
    pub fn assert_envelope(&self, status: u16, message: &str) -> &Self {
        self.assert_status(status);
        let body = self.json();
        assert_eq!(
            body.get("status").and_then(Value::as_u64),
            Some(u64::from(status)),
            "unexpected envelope status (body: {body})"
        );
        assert_eq!(
            body.get("message").and_then(Value::as_str),
            Some(message),
            "unexpected envelope message (body: {body})"
        );
        assert!(
            body.get("data").is_some_and(Value::is_object),
            "envelope data must be a JSON object (body: {body})"
        );
        self
    }

    /// Asserts the envelope's `data` object contains at least `subset`.
    ///
    /// Extra keys are allowed, so a response may grow fields without breaking
    /// the assertion. Failures list the first 12 differences as JSON pointers
    /// (`/data/title: expected "x", got "y"`).
    ///
    /// # Panics
    ///
    /// Panics listing the differing pointers when `subset` does not match.
    #[track_caller]
    pub fn assert_data(&self, subset: Value) -> &Self {
        let body = self.json();
        let data = body.get("data").unwrap_or(&Value::Null);
        let mut diffs = crate::asserts::json_pointer_subset_diff(data, &subset);
        for diff in &mut diffs {
            diff.pointer = format!("/data{}", diff.pointer);
        }
        assert!(
            diffs.is_empty(),
            "response data does not contain the expected subset:\n{}body: {body}",
            crate::asserts::render_diffs(&diffs)
        );
        self
    }

    /// Asserts PocketBase's field-error shape (`data.<field>.code`).
    ///
    /// # Panics
    ///
    /// Panics when `data.<field>.code` differs or the field is absent.
    #[track_caller]
    pub fn assert_field_error(&self, field: &str, code: &str) -> &Self {
        let body = self.json();
        let actual = body
            .get("data")
            .and_then(|data| data.get(field))
            .and_then(Value::as_object)
            .and_then(|entry| entry.get("code"))
            .and_then(Value::as_str);
        assert_eq!(
            actual,
            Some(code),
            "expected field error {field:?} = {code:?} (body: {body})"
        );
        self
    }

    /// Asserts a response header equals `value`.
    ///
    /// # Panics
    ///
    /// Panics showing the headers and body when the value differs.
    #[track_caller]
    pub fn assert_header(&self, name: &str, value: &str) -> &Self {
        assert_eq!(
            self.header(name),
            Some(value),
            "unexpected {name} header (headers: {:?}, body: {})",
            self.headers,
            self.text()
        );
        self
    }

    /// Asserts the response carries no auth token (absent or `null`).
    ///
    /// # Panics
    ///
    /// Panics when `token` is a non-null value.
    #[track_caller]
    pub fn assert_no_token(&self) -> &Self {
        let body = self.json();
        assert!(
            body.get("token").is_none_or(Value::is_null),
            "a failed response must not carry a token (body: {body})"
        );
        self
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
