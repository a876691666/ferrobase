//! Per-subscription options (`?options={"query":{...},"headers":{...}}`).
//!
//! PocketBase lets a client attach request options to each subscription topic:
//!
//! ```text
//! users/rec123?options={"query":{"filter":"verified=true","expand":"author"},"headers":{"x_token":"abc"}}
//! ```
//!
//! The options are used server-side when broadcasting a record (access rules,
//! `filter`, `expand`, `fields`) and are never echoed back over SSE. This module
//! reproduces `DefaultClient.Subscribe`'s parsing:
//!
//! - the raw subscription is URL-parsed and the `options` query parameter is
//!   percent-decoded;
//! - the value is a JSON object with `query` and `headers` maps;
//! - every value is coerced to a string (`123` → `"123"`);
//! - header names are normalized with `snakecase` (`X-Token` → `x_token`);
//! - JSON arrays/objects are stringified as compact JSON (Go's `cast.ToString`
//!   uses `fmt.Sprint`; the official SDK only sends scalars).
//!
//! See `tools/subscriptions/client.go` (`TestSubscribeOptions`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Name of the query parameter that carries the serialized options.
pub const OPTIONS_QUERY_PARAM: &str = "options";

/// Request options attached to a single subscription topic.
///
/// Both maps are sorted for deterministic serialization; PocketBase semantics
/// do not depend on ordering.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionOptions {
    /// Mock request query parameters (`filter`, `expand`, `fields`, ...).
    #[serde(default)]
    pub query: BTreeMap<String, String>,

    /// Mock request headers (names normalized to snake_case).
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

impl SubscriptionOptions {
    /// Creates empty options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` when neither query nor headers are set.
    pub fn is_empty(&self) -> bool {
        self.query.is_empty() && self.headers.is_empty()
    }

    /// Parses the JSON payload of an `options` query parameter.
    ///
    /// Invalid JSON is treated as "no options", matching Go's ignored
    /// `json.Unmarshal` error in `DefaultClient.Subscribe`.
    pub fn parse_json(raw: &str) -> Self {
        #[derive(Default, Deserialize)]
        struct RawOptions {
            #[serde(default)]
            query: BTreeMap<String, Value>,
            #[serde(default)]
            headers: BTreeMap<String, Value>,
        }

        let raw_options: RawOptions = match serde_json::from_str(raw) {
            Ok(value) => value,
            Err(_) => return Self::default(),
        };

        let mut options = Self::default();

        for (key, value) in raw_options.query {
            options.query.insert(key, json_value_to_string(&value));
        }

        for (key, value) in raw_options.headers {
            options
                .headers
                .insert(snakecase(&key), json_value_to_string(&value));
        }

        options
    }
}

/// Extracts the options of a raw subscription string.
///
/// Returns empty options when the string has no `options` query parameter or
/// the payload is not valid JSON. The input is the exact string the client
/// submitted (including any query string).
pub fn options_from_subscription(subscription: &str) -> SubscriptionOptions {
    let Some((_path, query)) = subscription.split_once('?') else {
        return SubscriptionOptions::default();
    };

    let query = query.split('#').next().unwrap_or(query);

    for pair in query.split('&') {
        let (key, value) = match pair.split_once('=') {
            Some(parts) => parts,
            None => continue,
        };
        if percent_decode(key) != OPTIONS_QUERY_PARAM {
            continue;
        }
        return SubscriptionOptions::parse_json(&percent_decode(value));
    }

    SubscriptionOptions::default()
}

/// Normalizes a header name the same way PocketBase's `inflector.Snakecase`
/// does for the common cases (`X-Token` → `x_token`).
pub fn snakecase(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::with_capacity(name.len() + 4);

    for (index, ch) in chars.iter().copied().enumerate() {
        if ch.is_ascii_alphanumeric() {
            if ch.is_ascii_uppercase() {
                let previous_is_lower_or_digit = index > 0
                    && (chars[index - 1].is_ascii_lowercase() || chars[index - 1].is_ascii_digit());
                let previous_is_upper = index > 0 && chars[index - 1].is_ascii_uppercase();
                let next_is_lower =
                    index + 1 < chars.len() && chars[index + 1].is_ascii_lowercase();

                if !out.is_empty()
                    && !out.ends_with('_')
                    && (previous_is_lower_or_digit || (previous_is_upper && next_is_lower))
                {
                    out.push('_');
                }
                out.push(ch.to_ascii_lowercase());
            } else {
                out.push(ch.to_ascii_lowercase());
            }
        } else if !out.is_empty() && !out.ends_with('_') {
            out.push('_');
        }
    }

    while out.ends_with('_') {
        out.pop();
    }

    out
}

/// Coerces a JSON value to the string PocketBase's `cast.ToString` would
/// produce.
fn json_value_to_string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(boolean) => boolean.to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(string) => string.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// Decodes `%XX` escapes and `+` as a form/query component.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;

    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                match (hex_value(bytes[index + 1]), hex_value(bytes[index + 2])) {
                    (Some(high), Some(low)) => {
                        out.push(high * 16 + low);
                        index += 3;
                    }
                    _ => {
                        out.push(b'%');
                        index += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }

    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_options_like_go() {
        let options = options_from_subscription(
            r#"test2?options={"query":{"name":123},"headers":{"X-Token":456}}"#,
        );

        assert_eq!(options.query.get("name").map(String::as_str), Some("123"));
        assert_eq!(
            options.headers.get("x_token").map(String::as_str),
            Some("456")
        );
        assert!(!options.headers.contains_key("X-Token"));
    }

    #[test]
    fn parses_percent_encoded_options() {
        // {"query":{"filter":"a= b"}} encoded as a query component.
        let raw = "users/1?options=%7B%22query%22%3A%7B%22filter%22%3A%22a%3D%20b%22%7D%7D";
        let options = options_from_subscription(raw);
        assert_eq!(
            options.query.get("filter").map(String::as_str),
            Some("a= b")
        );
        assert!(options.headers.is_empty());
    }

    #[test]
    fn ignores_missing_or_invalid_options() {
        assert!(options_from_subscription("users/1").is_empty());
        assert!(options_from_subscription("users/1?other=1").is_empty());
        assert!(options_from_subscription("users/1?options=not-json").is_empty());
    }

    #[test]
    fn options_serialize_like_go() {
        let options = SubscriptionOptions::default();
        let encoded = serde_json::to_string(&options).expect("serialize options");
        assert_eq!(encoded, r#"{"query":{},"headers":{}}"#);
    }

    #[test]
    fn snakecase_matches_inflector() {
        assert_eq!(snakecase("X-Token"), "x_token");
        assert_eq!(snakecase("Authorization"), "authorization");
        assert_eq!(snakecase("X-Forwarded-For"), "x_forwarded_for");
        assert_eq!(snakecase("x_token"), "x_token");
        assert_eq!(snakecase("HTTPToken"), "http_token");
        assert_eq!(snakecase("--"), "");
    }

    #[test]
    fn coerces_json_values_like_cast_to_string() {
        let value = serde_json::json!({
            "query": {"a": true, "b": null, "c": 1.5, "d": "text"},
            "headers": {},
        });
        let options = SubscriptionOptions::parse_json(&value.to_string());
        assert_eq!(options.query.get("a").map(String::as_str), Some("true"));
        assert_eq!(options.query.get("b").map(String::as_str), Some(""));
        assert_eq!(options.query.get("c").map(String::as_str), Some("1.5"));
        assert_eq!(options.query.get("d").map(String::as_str), Some("text"));
    }
}
