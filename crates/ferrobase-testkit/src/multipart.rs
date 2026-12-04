//! Byte-compatible `multipart/form-data` builder.
//!
//! PocketBase's extension tests build multipart bodies with Go's
//! `multipart.NewWriter`; this module produces the same bytes so a Ferrobase
//! test sends what the Go test sends (field order, CRLF placement and the
//! closing boundary all matter to the upload handler).
//!
//! # Go layout
//!
//! Go's `multipart.Writer` writes the first part as
//! `--boundary\r\n<headers>\r\n\r\n<body>`, every following part prefixed with
//! `\r\n--boundary\r\n`, and closes with `\r\n--boundary--\r\n`. [`Multipart`]
//! reproduces exactly that, including CRLF-only line endings and the leading
//! `\r\n` before the closing boundary.

use http::{HeaderMap, HeaderValue, Method, header};

use crate::Reply;
use crate::TestServer;
use crate::auth;
use crate::error::{FixtureError, FixtureResult};
use crate::random;

/// One rendered part of the body.
#[derive(Clone, Debug)]
enum Part {
    Field {
        name: String,
        value: Vec<u8>,
    },
    File {
        field: String,
        filename: String,
        content_type: String,
        bytes: Vec<u8>,
    },
}

/// A `multipart/form-data` body under construction.
///
/// ```
/// use ferrobase_testkit::Multipart;
///
/// let mut multipart = Multipart::with_boundary("BOUNDARY");
/// multipart
///     .field("title", "hello")
///     .file("cover", "hello.txt", "text/plain", b"payload".as_slice());
/// let (content_type, body) = multipart.body();
/// assert_eq!(content_type, "multipart/form-data; boundary=BOUNDARY");
/// assert!(body.starts_with(b"--BOUNDARY\r\nContent-Disposition: form-data; name=\"title\""));
/// ```
#[derive(Clone, Debug)]
pub struct Multipart {
    boundary: String,
    parts: Vec<Part>,
}

impl Default for Multipart {
    fn default() -> Self {
        Self::new()
    }
}

impl Multipart {
    /// Creates an empty body with Go-style 60-character random hex boundary.
    #[must_use]
    pub fn new() -> Self {
        Self::with_boundary(random::hex(60))
    }

    /// Creates an empty body with an explicit boundary.
    ///
    /// Use this when a test must know the exact boundary (byte-exact body
    /// assertions or replaying a captured request).
    #[must_use]
    pub fn with_boundary(boundary: impl Into<String>) -> Self {
        Self {
            boundary: boundary.into(),
            parts: Vec::new(),
        }
    }

    /// The boundary advertised in [`Multipart::content_type`].
    #[must_use]
    pub fn boundary(&self) -> &str {
        &self.boundary
    }

    /// Appends a text field (`name="..."` with no filename).
    pub fn field(&mut self, name: &str, value: impl AsRef<[u8]>) -> &mut Self {
        self.parts.push(Part::Field {
            name: name.to_owned(),
            value: value.as_ref().to_vec(),
        });
        self
    }

    /// Appends a file part (`name="..."; filename="..."` plus `Content-Type`).
    ///
    /// `content_type` is sent verbatim, matching Go's `CreateFormFile` followed
    /// by a `Content-Type` header override.
    pub fn file(
        &mut self,
        field: &str,
        filename: &str,
        content_type: &str,
        bytes: impl AsRef<[u8]>,
    ) -> &mut Self {
        self.parts.push(Part::File {
            field: field.to_owned(),
            filename: filename.to_owned(),
            content_type: content_type.to_owned(),
            bytes: bytes.as_ref().to_vec(),
        });
        self
    }

    /// Number of parts appended so far.
    #[must_use]
    pub fn len(&self) -> usize {
        self.parts.len()
    }

    /// Whether no part has been appended yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.parts.is_empty()
    }

    /// The `Content-Type` header value (`multipart/form-data; boundary=...`).
    #[must_use]
    pub fn content_type(&self) -> String {
        format!("multipart/form-data; boundary={}", self.boundary)
    }

    /// Renders the body as `(content_type, bytes)`.
    ///
    /// The returned content type already carries the boundary, so callers can
    /// set it as the request's `Content-Type` header without rebuilding the
    /// string.
    #[must_use]
    pub fn body(&self) -> (String, Vec<u8>) {
        let mut body = Vec::new();
        for (index, part) in self.parts.iter().enumerate() {
            if index > 0 {
                // Go's `CreatePart` prefixes every part after the first one.
                body.extend_from_slice(b"\r\n");
            }
            body.extend_from_slice(format!("--{}\r\n", self.boundary).as_bytes());
            match part {
                Part::Field { name, value } => {
                    body.extend_from_slice(
                        format!(
                            "Content-Disposition: form-data; name=\"{}\"\r\n\r\n",
                            escape_quotes(name)
                        )
                        .as_bytes(),
                    );
                    body.extend_from_slice(value);
                }
                Part::File {
                    field,
                    filename,
                    content_type,
                    bytes,
                } => {
                    body.extend_from_slice(
                        format!(
                            "Content-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\n\
                             Content-Type: {content_type}\r\n\r\n",
                            escape_quotes(field),
                            escape_quotes(filename)
                        )
                        .as_bytes(),
                    );
                    body.extend_from_slice(bytes);
                }
            }
        }
        // Go always writes the closing boundary with a leading CRLF.
        body.extend_from_slice(format!("\r\n--{}--\r\n", self.boundary).as_bytes());
        (self.content_type(), body)
    }
}

/// Sends one multipart request through the loopback server.
///
/// `token` is the raw PocketBase auth token for the `Authorization` header, or
/// `None` for a guest request.
///
/// # Panics
///
/// Panics if the loopback request fails at the transport layer.
pub async fn post_multipart(
    server: &TestServer,
    path: &str,
    multipart: &Multipart,
    token: Option<&str>,
) -> FixtureResult<Reply> {
    let (content_type, body) = multipart.body();
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&content_type)
            .map_err(|error| FixtureError::Header(error.to_string()))?,
    );
    if let Some(token) = token {
        headers.extend(auth::auth_headers(token)?);
    }
    Ok(server
        .request_raw(Method::POST, path, Some(body), headers)
        .await)
}

/// Escapes a header parameter the way Go's `mime/multipart` does.
///
/// Go's `escapeQuotes` maps `\` to `\\` and `"` to `\"`; other bytes are
/// forwarded unchanged.
fn escape_quotes(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str(r"\\"),
            '"' => escaped.push_str(r#"\""#),
            other => escaped.push(other),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exact byte layout Go's `multipart.Writer` produces for one field and
    /// one file part.
    #[test]
    fn matches_the_go_multipart_writer_layout() {
        let mut multipart = Multipart::with_boundary("pb-boundary");
        multipart.field("title", "hello").file(
            "cover",
            "hello.txt",
            "text/plain",
            b"payload".as_slice(),
        );

        let (content_type, body) = multipart.body();
        assert_eq!(content_type, "multipart/form-data; boundary=pb-boundary");
        assert_eq!(
            String::from_utf8(body).expect("the body is ASCII"),
            "--pb-boundary\r\n\
             Content-Disposition: form-data; name=\"title\"\r\n\r\n\
             hello\r\n\
             --pb-boundary\r\n\
             Content-Disposition: form-data; name=\"cover\"; filename=\"hello.txt\"\r\n\
             Content-Type: text/plain\r\n\r\n\
             payload\r\n\
             --pb-boundary--\r\n"
        );
    }

    #[test]
    fn empty_body_is_only_the_closing_boundary() {
        let multipart = Multipart::with_boundary("B");
        assert!(multipart.is_empty());
        let (_, body) = multipart.body();
        assert_eq!(body, b"\r\n--B--\r\n");
    }

    #[test]
    fn escapes_quotes_in_names_like_go() {
        let mut multipart = Multipart::with_boundary("B");
        multipart.field("we\"ird\\name", "v");
        let (_, body) = multipart.body();
        let text = String::from_utf8(body).expect("the body is ASCII");
        assert!(
            text.contains(r#"name="we\"ird\\name""#),
            "unexpected header: {text}"
        );
    }

    #[test]
    fn generated_boundary_is_go_shaped() {
        let multipart = Multipart::new();
        assert_eq!(multipart.boundary().len(), 60);
        assert!(
            multipart
                .boundary()
                .chars()
                .all(|character| character.is_ascii_hexdigit()),
            "unexpected boundary: {}",
            multipart.boundary()
        );
    }

    #[test]
    fn parts_are_counted() {
        let mut multipart = Multipart::with_boundary("B");
        multipart.field("a", "1").field("b", "2");
        assert_eq!(multipart.len(), 2);
        assert!(!multipart.is_empty());
    }
}
