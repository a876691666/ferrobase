//! HTTP envelope/JSON/database assertions shared by contract tests.

use std::fmt::Write as _;
use std::time::Duration;

use ferrobase_core::App;
use serde_json::Value;

use crate::Reply;

/// One difference found by [`json_pointer_diff`] or
/// [`json_pointer_subset_diff`].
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
/// The envelope shape is `{"status": <status>, "message": <message>,
/// "data": {...}}`. PocketBase always mirrors the HTTP status in the JSON
/// `status` field, so there is one `status` argument and the assertion checks
/// both places agree.
///
/// This is the free-function form of [`Reply::assert_envelope`]; prefer the
/// method for chaining (`.assert_envelope(..).assert_data(..)`).
///
/// # Panics
///
/// Panics with the response status/body when any field differs.
#[track_caller]
pub fn assert_envelope(reply: &Reply, status: u16, message: &str) {
    reply.assert_envelope(status, message);
}

/// Computes the differences between an actual value and an expected **subset**
/// as RFC 6901 pointers.
///
/// Objects: every expected key must be present and recursively match; extra
/// actual keys are allowed (a PocketBase response may grow fields without
/// breaking the assertion). Arrays: the expected elements must match the
/// actual prefix, so an actual array may be longer. Scalars: equal.
#[must_use]
pub fn json_pointer_subset_diff(actual: &Value, expected: &Value) -> Vec<JsonDiff> {
    let mut diffs = Vec::new();
    subset_at("", actual, expected, &mut diffs);
    diffs
}

fn subset_at(pointer: &str, actual: &Value, expected: &Value, diffs: &mut Vec<JsonDiff>) {
    match (actual, expected) {
        (Value::Object(actual), Value::Object(expected)) => {
            for (key, expected_value) in expected {
                let child = format!("{pointer}/{}", escape_pointer(key));
                match actual.get(key) {
                    Some(actual_value) => subset_at(&child, actual_value, expected_value, diffs),
                    None => diffs.push(JsonDiff {
                        pointer: child,
                        expected: summarize(expected_value),
                        actual: "<missing>".to_owned(),
                    }),
                }
            }
        }
        (Value::Array(actual), Value::Array(expected)) => {
            if actual.len() < expected.len() {
                diffs.push(JsonDiff {
                    pointer: pointer.to_owned(),
                    expected: format!("at least {} array element(s)", expected.len()),
                    actual: format!("{} element(s)", actual.len()),
                });
                return;
            }
            for (index, (actual_value, expected_value)) in actual.iter().zip(expected).enumerate() {
                subset_at(
                    &format!("{pointer}/{index}"),
                    actual_value,
                    expected_value,
                    diffs,
                );
            }
        }
        _ if actual != expected => diffs.push(JsonDiff {
            pointer: pointer.to_owned(),
            expected: summarize(expected),
            actual: summarize(actual),
        }),
        _ => {}
    }
}

/// Renders [`json_pointer_subset_diff`]/[`json_pointer_diff`] results as
/// indented lines, for panic messages.
pub(crate) fn render_diffs(diffs: &[JsonDiff]) -> String {
    let mut message = String::new();
    for diff in diffs.iter().take(12) {
        let _ = writeln!(message, "  {diff}");
    }
    if diffs.len() > 12 {
        let _ = writeln!(message, "  … and {} more difference(s)", diffs.len() - 12);
    }
    message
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
    message.push_str(&render_diffs(&diffs));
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

    #[test]
    fn subset_allows_extra_object_keys_and_longer_arrays() {
        let actual = json!({
            "title": "x",
            "extra": true,
            "items": [{"id": "a"}, {"id": "b"}, {"id": "c"}],
        });
        let expected = json!({"title": "x", "items": [{"id": "a"}, {"id": "b"}]});
        assert!(
            json_pointer_subset_diff(&actual, &expected).is_empty(),
            "extra object keys and trailing array elements are allowed"
        );

        let diffs = json_pointer_subset_diff(
            &json!({"items": [{"id": "a"}]}),
            &json!({"items": [{"id": "a"}, {"id": "b"}]}),
        );
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].pointer, "/items");
    }

    #[test]
    fn subset_reports_the_first_differing_pointer() {
        let actual = json!({"data": {"email": {"code": "wrong"}}});
        let expected = json!({"data": {"email": {"code": "validation_invalid_email"}}});
        let diffs = json_pointer_subset_diff(&actual, &expected);
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].pointer, "/data/email/code");
    }
}
