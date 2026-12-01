//! HTTP envelope/JSON/database assertions shared by contract tests.

use std::fmt::Write as _;
use std::time::Duration;

use ferrobase_core::App;
use http::StatusCode;
use serde_json::Value;

use crate::Reply;

/// One difference found by [`json_pointer_diff`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JsonDiff {
    /// RFC 6901 JSON pointer (`""` is the document root).
    pub pointer: String,
    /// Rendering of the expected value, or `<missing>`.
    pub expected: String,
    /// Rendering of the actual value, or `<missing>`.
    pub actual: String,
}

impl std::fmt::Display for JsonDiff {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pointer = if self.pointer.is_empty() {
            "/".to_owned()
        } else {
            self.pointer.clone()
        };
        write!(
            formatter,
            "{pointer}: expected {}, got {}",
            self.expected, self.actual
        )
    }
}

/// Asserts PocketBase's error envelope.
///
/// `status` is the HTTP status, `message` the envelope message and `code` the
/// envelope's JSON `status` field (PocketBase calls it `status`, not `code`;
/// the parameter name is kept short for call-site readability). The envelope
/// shape is `{"status": <code>, "message": <message>, "data": {...}}`.
///
/// # Panics
///
/// Panics with the response status/body when any field differs.
pub fn assert_envelope(reply: &Reply, status: u16, message: &str, code: u16) {
    let expected_status = StatusCode::from_u16(status)
        .unwrap_or_else(|error| panic!("invalid expected HTTP status {status}: {error}"));
    assert_eq!(
        reply.status,
        expected_status,
        "unexpected HTTP status (body: {})",
        reply.text()
    );

    let body = reply.json();
    let envelope_status = body.get("status").and_then(Value::as_u64);
    assert_eq!(
        envelope_status,
        Some(u64::from(code)),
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
}

/// Computes the differences between two JSON values as RFC 6901 pointers.
///
/// Object keys are visited in sorted order, arrays by index. Missing keys and
/// array elements are reported with `<missing>` on the absent side.
#[must_use]
pub fn json_pointer_diff(actual: &Value, expected: &Value) -> Vec<JsonDiff> {
    let mut diffs = Vec::new();
    diff_at("", actual, expected, &mut diffs);
    diffs
}

fn diff_at(pointer: &str, actual: &Value, expected: &Value, diffs: &mut Vec<JsonDiff>) {
    match (actual, expected) {
        (Value::Object(actual), Value::Object(expected)) => {
            let mut keys: Vec<&String> = actual.keys().chain(expected.keys()).collect();
            keys.sort_unstable();
            keys.dedup();
            for key in keys {
                let child = format!("{pointer}/{}", escape_pointer(key));
                match (actual.get(key), expected.get(key)) {
                    (Some(actual), Some(expected)) => {
                        diff_at(&child, actual, expected, diffs);
                    }
                    (Some(actual), None) => diffs.push(JsonDiff {
                        pointer: child,
                        expected: "<missing>".to_owned(),
                        actual: summarize(actual),
                    }),
                    (None, Some(expected)) => diffs.push(JsonDiff {
                        pointer: child,
                        expected: summarize(expected),
                        actual: "<missing>".to_owned(),
                    }),
                    (None, None) => unreachable!("key came from one of the objects"),
                }
            }
        }
        (Value::Array(actual), Value::Array(expected)) => {
            let length = actual.len().max(expected.len());
            for index in 0..length {
                let child = format!("{pointer}/{index}");
                match (actual.get(index), expected.get(index)) {
                    (Some(actual), Some(expected)) => {
                        diff_at(&child, actual, expected, diffs);
                    }
                    (Some(actual), None) => diffs.push(JsonDiff {
                        pointer: child,
                        expected: "<missing>".to_owned(),
                        actual: summarize(actual),
                    }),
                    (None, Some(expected)) => diffs.push(JsonDiff {
                        pointer: child,
                        expected: summarize(expected),
                        actual: "<missing>".to_owned(),
                    }),
                    (None, None) => unreachable!("index is below the longer array length"),
                }
            }
        }
        _ if actual == expected => {}
        _ => diffs.push(JsonDiff {
            pointer: pointer.to_owned(),
            expected: summarize(expected),
            actual: summarize(actual),
        }),
    }
}

fn escape_pointer(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

fn summarize(value: &Value) -> String {
    let rendered = serde_json::to_string(value).unwrap_or_else(|_| "<unserializable>".to_owned());
    const LIMIT: usize = 160;
    if rendered.chars().count() <= LIMIT {
        return rendered;
    }
    let truncated: String = rendered.chars().take(LIMIT).collect();
    format!("{truncated}…")
}

/// Asserts two JSON values are equal, reporting every difference as a JSON
/// pointer.
///
/// # Panics
///
/// Panics with up to 12 pointer-level differences plus a truncated preview of
/// both documents.
pub fn assert_json_eq(actual: &Value, expected: &Value) {
    let diffs = json_pointer_diff(actual, expected);
    if diffs.is_empty() {
        return;
    }

    let mut message = String::from("JSON values differ:\n");
    for diff in diffs.iter().take(12) {
        let _ = writeln!(message, "  {diff}");
    }
    if diffs.len() > 12 {
        let _ = writeln!(message, "  … and {} more difference(s)", diffs.len() - 12);
    }
    let _ = writeln!(message, "--- expected ---\n{}", preview(expected));
    let _ = write!(message, "--- actual ---\n{}", preview(actual));
    panic!("{message}");
}

fn preview(value: &Value) -> String {
    let rendered = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    const LIMIT: usize = 4000;
    if rendered.chars().count() <= LIMIT {
        return rendered;
    }
    let truncated: String = rendered.chars().take(LIMIT).collect();
    format!("{truncated}\n… (truncated)")
}

/// Asserts that `data.db` has no open write transaction.
///
/// Checks two failure modes:
///
/// * a leaked `ferrobase_db`-level `TransactionScope` still active in the
///   current task, and
/// * an open `BEGIN IMMEDIATE` on the SQLite file (including a transaction
///   leaked by a background task or a second connection), detected by trying a
///   zero-timeout `BEGIN IMMEDIATE` against the database path.
///
/// `auxiliary.db` is intentionally not probed: the request-log writer owns a
/// legitimate, short-lived auxiliary write transaction after responses, so
/// checking it here would make this assertion race the logs flush. Read
/// transactions are also not probed: WAL readers do not block writers and are
/// valid between requests.
///
/// # Panics
///
/// Panics with the database path and SQLite error when a write lock is held.
pub fn assert_no_open_write_txn(app: &App) {
    assert!(
        !app.db().in_transaction_scope(),
        "a ferrobase TransactionScope is still active in this task"
    );
    assert_no_write_lock("data.db", app.db().path());
}

fn assert_no_write_lock(label: &str, path: &std::path::Path) {
    let connection = rusqlite::Connection::open(path)
        .unwrap_or_else(|error| panic!("open {label} at {}: {error}", path.display()));
    connection
        .busy_timeout(Duration::ZERO)
        .unwrap_or_else(|error| panic!("disable busy timeout on {label}: {error}"));
    if let Err(error) = connection.execute_batch("BEGIN IMMEDIATE; ROLLBACK;") {
        panic!(
            "open write transaction detected on {label} ({}): {error}",
            path.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn reports_nested_json_pointers() {
        let actual = json!({"data": [{"id": "a", "n": 1}, {"id": "b"}]});
        let expected = json!({"data": [{"id": "a", "n": 2}, {"id": "b"}], "extra": true});
        let diffs = json_pointer_diff(&actual, &expected);
        let pointers: Vec<&str> = diffs.iter().map(|diff| diff.pointer.as_str()).collect();
        assert_eq!(pointers, vec!["/data/0/n", "/extra"]);
    }

    #[test]
    fn escapes_pointer_tokens() {
        let actual = json!({"a/b": 1, "c~d": 2});
        let expected = json!({"a/b": 3, "c~d": 2});
        let diffs = json_pointer_diff(&actual, &expected);
        assert_eq!(diffs[0].pointer, "/a~1b");
    }

    #[test]
    fn equal_values_have_no_diff() {
        let value = json!({"a": [1, 2, 3]});
        assert!(json_pointer_diff(&value, &value).is_empty());
    }
}
