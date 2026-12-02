//! The data model rendered by [`crate::Renderer`].

use std::collections::BTreeMap;
use std::fmt;

/// A template value.
///
/// The variants intentionally mirror the JSON-ish data Ferrobase passes to
/// templates. [`Value::Html`] marks a string as already-safe HTML. In a
/// [`crate::TemplateKind::Text`] template direct interpolation prints both
/// `Str` and `Html` verbatim; in an HTML-kind template `Str` is escaped and
/// `Html` is emitted as-is. The distinction is also used by the `raw` and
/// `html` helpers.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// The absence of a value (`nil`).
    Null,
    /// A boolean.
    Bool(bool),
    /// A signed 64-bit integer.
    Int(i64),
    /// A 64-bit float.
    Float(f64),
    /// A UTF-8 string that is not marked as HTML.
    Str(String),
    /// A UTF-8 string that is known to be safe HTML.
    Html(String),
    /// An ordered list.
    List(Vec<Value>),
    /// A string-keyed map. Iteration order is the sorted key order, matching
    /// Go's `text/template` map iteration.
    Map(BTreeMap<String, Value>),
}

impl Value {
    /// Returns the Go type name used by `printf` error markers.
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Null => "<nil>",
            Self::Bool(_) => "bool",
            Self::Int(_) => "int",
            Self::Float(_) => "float64",
            Self::Str(_) | Self::Html(_) => "string",
            Self::List(_) => "[]interface {}",
            Self::Map(_) => "map[string]interface {}",
        }
    }

    /// Go template truthiness (`isTrue`).
    pub fn is_truthy(&self) -> bool {
        match self {
            Self::Null => false,
            Self::Bool(value) => *value,
            Self::Int(value) => *value != 0,
            Self::Float(value) => *value != 0.0,
            Self::Str(value) | Self::Html(value) => !value.is_empty(),
            Self::List(values) => !values.is_empty(),
            Self::Map(values) => !values.is_empty(),
        }
    }

    /// Returns the value as an integer, if it is one.
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(value) => Some(*value),
            _ => None,
        }
    }

    /// Returns the value as a float, if it is one.
    pub fn as_float(&self) -> Option<f64> {
        match self {
            Self::Float(value) => Some(*value),
            _ => None,
        }
    }

    /// Returns the string contents of `Str` and `Html`.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(value) | Self::Html(value) => Some(value),
            _ => None,
        }
    }

    /// Returns the list contents, if this is a list.
    pub fn as_list(&self) -> Option<&[Value]> {
        match self {
            Self::List(values) => Some(values),
            _ => None,
        }
    }

    /// Returns the map contents, if this is a map.
    pub fn as_map(&self) -> Option<&BTreeMap<String, Value>> {
        match self {
            Self::Map(values) => Some(values),
            _ => None,
        }
    }

    /// Returns `true` for `Str` and `Html`.
    pub fn is_stringy(&self) -> bool {
        matches!(self, Self::Str(_) | Self::Html(_))
    }

    /// Renders a value the way Go's `text/template` writes it to the output.
    ///
    /// A nil value prints as `<no value>`, matching `text/template`.
    pub fn to_output_string(&self) -> String {
        match self {
            Self::Null => "<no value>".to_owned(),
            _ => self.to_fmt_string(),
        }
    }

    /// Renders a value the way Go's `fmt` `%v` verb does.
    pub fn to_fmt_string(&self) -> String {
        match self {
            Self::Null => "<nil>".to_owned(),
            Self::Bool(value) => value.to_string(),
            Self::Int(value) => value.to_string(),
            Self::Float(value) => format_float_go(*value),
            Self::Str(value) | Self::Html(value) => value.clone(),
            Self::List(values) => {
                let mut out = String::from("[");
                for (index, value) in values.iter().enumerate() {
                    if index > 0 {
                        out.push(' ');
                    }
                    out.push_str(&value.to_fmt_string());
                }
                out.push(']');
                out
            }
            Self::Map(values) => {
                let mut out = String::from("map[");
                for (index, (key, value)) in values.iter().enumerate() {
                    if index > 0 {
                        out.push(' ');
                    }
                    out.push_str(key);
                    out.push(':');
                    out.push_str(&value.to_fmt_string());
                }
                out.push(']');
                out
            }
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.to_fmt_string())
    }
}

impl From<()> for Value {
    fn from((): ()) -> Self {
        Self::Null
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<i64> for Value {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<i32> for Value {
    fn from(value: i32) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<usize> for Value {
    fn from(value: usize) -> Self {
        Self::Int(value as i64)
    }
}

impl From<f64> for Value {
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Self::Str(value.to_owned())
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Self::Str(value)
    }
}

impl From<Vec<Value>> for Value {
    fn from(value: Vec<Value>) -> Self {
        Self::List(value)
    }
}

impl From<BTreeMap<String, Value>> for Value {
    fn from(value: BTreeMap<String, Value>) -> Self {
        Self::Map(value)
    }
}

/// Formats a float the way Go's `fmt` `%v` verb does (`strconv.FormatFloat`
/// with `'g'` and shortest precision, where shortest effectively uses six
/// significant digits as the fixed/scientific cutoff).
pub(crate) fn format_float_go(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-Inf".to_owned()
        } else {
            "+Inf".to_owned()
        };
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0".to_owned()
        } else {
            "0".to_owned()
        };
    }

    let exponent = value.abs().log10().floor() as i32;
    if !(-4..6).contains(&exponent) {
        let scientific = format!("{value:e}");
        if let Some((mantissa, exponent)) = scientific.split_once('e')
            && let Ok(exponent) = exponent.parse::<i32>()
        {
            let sign = if exponent < 0 { '-' } else { '+' };
            return format!("{mantissa}e{sign}{:02}", exponent.unsigned_abs());
        }
    }
    format!("{value}")
}

/// Formats a float for `printf`'s `%f` verb.
pub(crate) fn format_float_fixed(value: f64, precision: usize) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-Inf".to_owned()
        } else {
            "+Inf".to_owned()
        };
    }
    format!("{value:.precision$}")
}

/// Escapes the five characters Go's `html.EscapeString` handles.
pub(crate) fn escape_html(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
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

/// Escapes a value for a quoted HTML attribute, following Go's `attrEscaper`.
///
/// It uses Go's `htmlReplacementTable`: `&`, `<`, `>`, the two quotes and `+`
/// become entities, and a NUL byte becomes U+FFFD. Unlike
/// [`escape_html_nospace`](crate::render) this leaves whitespace and `=`
/// alone, because the surrounding quotes delimit the value. Go's text escaper
/// (`htmlEscaper`) uses the same table, but this crate deliberately keeps its
/// text-context output unchanged (see [`escape_html`]).
pub(crate) fn escape_html_attr(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\0' => escaped.push('\u{fffd}'),
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&#34;"),
            '\'' => escaped.push_str("&#39;"),
            '+' => escaped.push_str("&#43;"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// Escapes a string for JavaScript, following Go's `JSEscapeString`.
pub(crate) fn escape_js(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '\'' => escaped.push_str("\\'"),
            '"' => escaped.push_str("\\\""),
            '<' => escaped.push_str("\\u003C"),
            '>' => escaped.push_str("\\u003E"),
            '&' => escaped.push_str("\\u0026"),
            '=' => escaped.push_str("\\u003D"),
            ch if ch == '\u{7f}' || ch == '\u{2028}' || ch == '\u{2029}' || (ch as u32) < 0x20 => {
                escaped.push_str(&format!("\\u{:04X}", ch as u32));
            }
            other => escaped.push(other),
        }
    }
    escaped
}

/// Percent-encodes a string like Go's `url.QueryEscape`.
pub(crate) fn escape_url_query(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                escaped.push(char::from(byte));
            }
            b' ' => escaped.push('+'),
            _ => escaped.push_str(&format!("%{byte:02X}")),
        }
    }
    escaped
}

/// Quotes a string with Go syntax, as used by `printf`'s `%q` verb.
pub(crate) fn quote_go(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for ch in value.chars() {
        match ch {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            '\u{7}' => quoted.push_str("\\a"),
            '\u{8}' => quoted.push_str("\\b"),
            '\u{b}' => quoted.push_str("\\v"),
            '\u{c}' => quoted.push_str("\\f"),
            ch if ch.is_control() => {
                let code = ch as u32;
                if code <= 0xff {
                    quoted.push_str(&format!("\\x{code:02x}"));
                } else {
                    quoted.push_str(&format!("\\u{code:04x}"));
                }
            }
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_floats_like_go() {
        assert_eq!(format_float_go(1.0), "1");
        assert_eq!(format_float_go(1.5), "1.5");
        assert_eq!(format_float_go(100_000.0), "100000");
        assert_eq!(format_float_go(1_000_000.0), "1e+06");
        assert_eq!(format_float_go(0.0001), "0.0001");
        assert_eq!(format_float_go(0.00001), "1e-05");
        assert_eq!(format_float_go(-0.0), "-0");
        assert_eq!(format_float_go(f64::INFINITY), "+Inf");
    }

    #[test]
    fn prints_collections_like_go() {
        let list = Value::List(vec![Value::Int(1), Value::Str("two".into())]);
        assert_eq!(list.to_fmt_string(), "[1 two]");
        let map = Value::Map(BTreeMap::from([
            ("a".to_owned(), Value::Int(1)),
            ("b".to_owned(), Value::Int(2)),
        ]));
        assert_eq!(map.to_fmt_string(), "map[a:1 b:2]");
    }

    #[test]
    fn escapes_like_go() {
        assert_eq!(
            escape_html("<b>\"x\" & 'y'</b>"),
            "&lt;b&gt;&#34;x&#34; &amp; &#39;y&#39;&lt;/b&gt;"
        );
        // Go vectors: `attrEscaper` (`htmlReplacementTable`).
        assert_eq!(
            escape_html_attr("<b>\"x\" & 'y'+</b>"),
            "&lt;b&gt;&#34;x&#34; &amp; &#39;y&#39;&#43;&lt;/b&gt;"
        );
        assert_eq!(escape_html_attr("a\0b"), "a\u{fffd}b");
        assert_eq!(escape_html_attr("a b=c\t"), "a b=c\t");
        // Text escaping intentionally keeps `+` (documented deviation).
        assert_eq!(escape_html("a+b"), "a+b");
        assert_eq!(
            escape_js("<a&b='c'>"),
            "\\u003Ca\\u0026b\\u003D\\'c\\'\\u003E"
        );
        assert_eq!(escape_url_query("a b&c"), "a+b%26c");
        assert_eq!(quote_go("a\n\"b\""), "\"a\\n\\\"b\\\"\"");
    }
}
