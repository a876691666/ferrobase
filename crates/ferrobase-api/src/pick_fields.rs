//! PocketBase-compatible `fields` picker.
//!
//! `/api/realtime` subscriptions may carry `?options={"query":{"fields":...}}`.
//! PocketBase applies `tools/picker.Pick` to the broadcast record before it is
//! marshaled, so a subscriber can request a subset of the record (including
//! nested `expand.*` paths and the `:excerpt(...)` modifier).
//!
//! This module reproduces the observable behavior of `tools/picker/pick.go`:
//!
//! - the raw expression is comma separated; quotes and parentheses are
//!   respected, so `title:excerpt(3, true)` stays one token;
//! - a token is `path[:modifier(args)]`; nested maps are addressed with dots;
//! - `*` keeps every key of the current map level unless a more specific path
//!   is listed for that key;
//! - a key that is not listed is removed, while a listed key without a
//!   sub-path is kept whole (its value is only changed by its modifier);
//! - arrays of maps are projected item by item, other arrays are kept as-is;
//! - an unknown/invalid modifier makes the whole pick fail, which the caller
//!   treats as "send the unpicked record" (PocketBase logs and keeps
//!   `cleanRecord`).
//!
//! `:excerpt(max[, withEllipsis])` strips HTML to plain text before applying
//! the rune-length limit. The stripping is a compact approximation of Go's
//! `golang.org/x/net/html` walk (comments and the non-content tags such as
//! `script`/`style` are dropped, tags become whitespace, entities are
//! decoded).

use std::collections::BTreeMap;

use serde_json::{Map, Value};

/// Projects `value` onto the comma separated `raw_fields` expression.
///
/// Returns an error for an invalid expression (unbalanced quotes/parentheses,
/// unknown modifier, bad modifier arguments) or when a value modifier fails.
/// The caller is expected to fall back to the original value, exactly like
/// `realtimeBroadcastRecord` does when `picker.Pick` fails.
pub(crate) fn pick_fields(value: &Value, raw_fields: &str) -> Result<Value, String> {
    let fields = parse_fields(raw_fields)?;
    pick_value(value, &fields)
}

/// A supported value modifier (only the ones registered by PocketBase).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Modifier {
    Excerpt { max: usize, ellipsis: bool },
}

type FieldMap = BTreeMap<String, Option<Modifier>>;

fn parse_fields(raw_fields: &str) -> Result<FieldMap, String> {
    let mut fields = FieldMap::new();

    for token in split_tokens(raw_fields)? {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }

        let (path, modifier) = match token.split_once(':') {
            Some((path, raw_modifier)) => (path.trim(), Some(parse_modifier(raw_modifier)?)),
            None => (token, None),
        };

        fields.insert(path.to_owned(), modifier);
    }

    Ok(fields)
}

/// Splits on commas while respecting quotes and parentheses, mirroring
/// `tools/tokenizer` with the default separators.
fn split_tokens(raw: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut depth = 0_usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;

    for ch in raw.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }

        if let Some(expected) = quote {
            current.push(ch);
            if ch == expected {
                quote = None;
            }
            continue;
        }

        match ch {
            '\\' => {
                current.push(ch);
                escaped = true;
            }
            '\'' | '"' | '`' => {
                quote = Some(ch);
                current.push(ch);
            }
            '(' => {
                depth += 1;
                current.push(ch);
            }
            ')' => {
                if depth == 0 {
                    return Err("unbalanced parentheses in fields expression".to_owned());
                }
                depth -= 1;
                current.push(ch);
            }
            ',' if depth == 0 => {
                tokens.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }

    if quote.is_some() {
        return Err("unbalanced quote in fields expression".to_owned());
    }
    if depth > 0 {
        return Err("unbalanced parentheses in fields expression".to_owned());
    }

    tokens.push(current);
    Ok(tokens)
}

/// Parses `name` or `name(arg1, arg2)` (Go's `initModifer`).
fn parse_modifier(raw: &str) -> Result<Modifier, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("invalid or empty modifier expression".to_owned());
    }

    let (name, args) = match raw.split_once('(') {
        Some((name, rest)) => {
            let Some(args) = rest.strip_suffix(')') else {
                return Err(format!("invalid modifier expression {raw:?}"));
            };
            (name.trim(), args)
        }
        None => (raw, ""),
    };

    let args: Vec<&str> = args
        .split(',')
        .map(str::trim)
        .filter(|arg| !arg.is_empty())
        .collect();

    match name {
        "excerpt" => {
            if args.is_empty() || args.len() > 2 {
                return Err("excerpt expects (max, withEllipsis?) arguments".to_owned());
            }
            let max = args[0]
                .parse::<usize>()
                .map_err(|_| "excerpt max argument must be a positive number".to_owned())?;
            if max == 0 {
                return Err("excerpt max argument must be > 0".to_owned());
            }
            let ellipsis = args.get(1).is_some_and(|value| go_truthy(value));
            Ok(Modifier::Excerpt { max, ellipsis })
        }
        other => Err(format!("missing or invalid modifier {other:?}")),
    }
}

/// `cast.ToBool` for the string values submitted in a modifier argument.
fn go_truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "t" | "true" | "yes" | "y" | "on"
    )
}

fn pick_value(value: &Value, fields: &FieldMap) -> Result<Value, String> {
    match value {
        Value::Object(map) => Ok(Value::Object(pick_map(map, fields)?)),
        Value::Array(items) => {
            // Go only projects slices whose first element is a map; other
            // slices are returned untouched.
            if items.first().is_some_and(Value::is_object) {
                let mut picked = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        Value::Object(map) => picked.push(Value::Object(pick_map(map, fields)?)),
                        other => picked.push(other.clone()),
                    }
                }
                Ok(Value::Array(picked))
            } else {
                Ok(value.clone())
            }
        }
        other => Ok(other.clone()),
    }
}

fn pick_map(data: &Map<String, Value>, fields: &FieldMap) -> Result<Map<String, Value>, String> {
    if fields.is_empty() {
        // Go returns the data untouched when nothing was requested.
        return Ok(data.clone());
    }

    // Expand a root `*` into "keep this key too" entries, unless a more
    // specific path (ex. `rel.id`) already describes the key.
    let mut fields = fields.clone();
    if let Some(wildcard) = fields.get("*").cloned() {
        for key in data.keys() {
            let prefix = format!("{key}.");
            let exists = fields
                .keys()
                .any(|field| field == key || field.starts_with(&prefix));
            if !exists {
                fields.insert(key.clone(), wildcard.clone());
            }
        }
    }

    let mut picked = Map::new();

    for (key, value) in data {
        let prefix = format!("{key}.");
        let nested: FieldMap = fields
            .iter()
            .filter_map(|(field, modifier)| {
                field
                    .strip_prefix(&prefix)
                    .map(|rest| (rest.to_owned(), modifier.clone()))
            })
            .collect();

        if let Some(modifier) = fields.get(key) {
            // Exact key: keep it whole and apply its modifier.
            picked.insert(key.clone(), apply_modifier(value, modifier.as_ref())?);
        } else if !nested.is_empty() {
            picked.insert(key.clone(), pick_value(value, &nested)?);
        }
        // Otherwise the key was not requested and is removed.
    }

    Ok(picked)
}

fn apply_modifier(value: &Value, modifier: Option<&Modifier>) -> Result<Value, String> {
    match modifier {
        None => Ok(value.clone()),
        Some(Modifier::Excerpt { max, ellipsis }) => match value {
            // Non-string values are kept untouched, like Go's excerpt
            // modifier (it is also applied to missing expand fields).
            Value::String(text) => Ok(Value::String(excerpt(text, *max, *ellipsis))),
            other => Ok(other.clone()),
        },
    }
}

fn excerpt(html: &str, max: usize, ellipsis: bool) -> String {
    let text = html_to_text(html);
    let runes: Vec<char> = text.chars().collect();

    if runes.len() <= max {
        return text;
    }

    let truncated: String = runes[..max].iter().collect();
    let mut result = truncated.trim_end().to_owned();
    if ellipsis {
        result.push_str("...");
    }
    result
}

/// Compact HTML-to-text conversion used by the `:excerpt` modifier.
fn html_to_text(html: &str) -> String {
    const NON_CONTENT_TAGS: &[&str] = &[
        "head", "style", "script", "iframe", "embed", "applet", "object", "svg", "img", "picture",
        "dialog", "template", "button", "form", "textarea", "input", "select", "option",
    ];

    let chars: Vec<char> = html.chars().collect();
    let mut out = String::with_capacity(html.len());
    let mut index = 0_usize;

    while index < chars.len() {
        if chars[index] == '<' {
            // A `<` that cannot start a tag/comment is plain text.
            if !chars
                .get(index + 1)
                .is_some_and(|ch| ch.is_ascii_alphabetic() || matches!(ch, '/' | '!' | '?'))
            {
                out.push('<');
                index += 1;
                continue;
            }

            // Comment: skip up to the closing `-->`.
            if chars[index..].starts_with(&['<', '!', '-', '-']) {
                let mut cursor = index + 4;
                while cursor + 2 < chars.len()
                    && !matches!(&chars[cursor..cursor + 3], ['-', '-', '>'])
                {
                    cursor += 1;
                }
                index = (cursor + 3).min(chars.len());
                out.push(' ');
                continue;
            }

            // Tag name.
            let mut cursor = index + 1;
            let closing = chars.get(cursor) == Some(&'/');
            if closing {
                cursor += 1;
            }
            let start = cursor;
            while cursor < chars.len()
                && (chars[cursor].is_ascii_alphanumeric() || chars[cursor] == '-')
            {
                cursor += 1;
            }
            let name: String = chars[start..cursor].iter().collect();
            let name = name.to_ascii_lowercase();

            // Find the end of the tag (quoted attributes may contain `>`).
            let mut quote: Option<char> = None;
            while cursor < chars.len() {
                let ch = chars[cursor];
                match quote {
                    Some(expected) if ch == expected => quote = None,
                    Some(_) => {}
                    None if ch == '\'' || ch == '"' => quote = Some(ch),
                    None if ch == '>' => {
                        cursor += 1;
                        break;
                    }
                    None => {}
                }
                cursor += 1;
            }

            if !closing && NON_CONTENT_TAGS.contains(&name.as_str()) {
                // Skip the element content up to its closing tag.
                let closing_tag = format!("</{name}");
                let rest: String = chars[cursor..].iter().collect();
                let lower = rest.to_ascii_lowercase();
                index = lower
                    .find(&closing_tag)
                    .map(|offset| cursor + offset + closing_tag.len())
                    .unwrap_or(chars.len());
                // Skip the closing tag itself.
                while index < chars.len() && chars[index] != '>' {
                    index += 1;
                }
                index = (index + 1).min(chars.len());
                out.push(' ');
                continue;
            }

            // Regular tags behave as whitespace separators (Go's block
            // handling adds a space; inline tags do not, but collapsing a
            // single space is closer for the usual HTML documents).
            out.push(' ');
            index = cursor.min(chars.len());
            continue;
        }

        if chars[index] == '&'
            && let Some((decoded, consumed)) = decode_entity(&chars[index..])
        {
            out.push(decoded);
            index += consumed;
            continue;
        }

        out.push(chars[index]);
        index += 1;
    }

    // Collapse runs of whitespace and trim, like Go's excerpt.
    let mut collapsed = String::with_capacity(out.len());
    let mut previous_space = true;
    for ch in out.chars() {
        if ch.is_whitespace() {
            if !previous_space {
                collapsed.push(' ');
                previous_space = true;
            }
        } else {
            collapsed.push(ch);
            previous_space = false;
        }
    }
    collapsed.trim().to_owned()
}

/// Decodes the handful of HTML entities the excerpt tests rely on.
fn decode_entity(chars: &[char]) -> Option<(char, usize)> {
    let semicolon = chars.iter().take(12).position(|ch| *ch == ';')?;
    let entity: String = chars[1..semicolon].iter().collect();
    let decoded = if let Some(hex) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
    {
        u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)?
    } else if let Some(decimal) = entity.strip_prefix('#') {
        decimal.parse::<u32>().ok().and_then(char::from_u32)?
    } else {
        match entity.as_str() {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            "nbsp" => ' ',
            _ => return None,
        }
    };
    Some((decoded, semicolon + 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pick(value: Value, fields: &str) -> Value {
        pick_fields(&value, fields).expect("pick fields")
    }

    #[test]
    fn empty_fields_keep_everything() {
        let value = json!({"a": 1, "b": 2, "c": "test"});
        assert_eq!(pick(value.clone(), ""), value);
    }

    #[test]
    fn missing_fields_produce_empty_object() {
        assert_eq!(
            pick(json!({"a": 1, "b": 2, "c": "test"}), "missing"),
            json!({})
        );
    }

    #[test]
    fn keeps_existing_and_drops_missing_fields() {
        assert_eq!(
            pick(json!({"a": 1, "b": 2, "c": "test"}), "a,  c  ,missing"),
            json!({"a": 1, "c": "test"})
        );
    }

    #[test]
    fn non_map_data_is_returned_as_is() {
        assert_eq!(pick(json!("test"), "a,b,test"), json!("test"));
        assert_eq!(pick(json!(["a", "b"]), "a"), json!(["a", "b"]));
    }

    #[test]
    fn projects_slices_of_maps_item_by_item() {
        let value = json!([
            {"a": 11, "b": 11, "c": "test1"},
            {"a": 22, "b": 22, "c": "test2"}
        ]);
        assert_eq!(
            pick(value, "a, c"),
            json!([{"a": 11, "c": "test1"}, {"a": 22, "c": "test2"}])
        );
    }

    #[test]
    fn nested_paths_and_arrays_match_go_picker() {
        let value = json!({
            "a": 1,
            "b": 2,
            "c": "test",
            "anySlice": [
                {"A": [1, 2, 3], "B": ["1", "2", 3], "C": "test", "D": {"DA": 1, "DB": 2}},
                {"A": "test"}
            ],
            "mapSlice": [
                {"A": [1, 2, 3], "B": ["1", "2", 3], "C": "test", "D": [{"DA": 1}]},
                {"B": ["1", "2", 3], "D": [{"DA": 2}, {"DA": 3}, {"DB": 4}]}
            ],
            "fullMap": [
                {"A": [1, 2, 3], "B": ["1", "2", 3], "C": "test"},
                {"B": ["1", "2", 3], "D": [{"DA": 2}, {"DA": 3}]}
            ]
        });

        assert_eq!(
            pick(
                value,
                "a, c, anySlice.A, mapSlice.C, mapSlice.D.DA, anySlice.D,fullMap"
            ),
            json!({
                "a": 1,
                "anySlice": [
                    {"A": [1, 2, 3], "D": {"DA": 1, "DB": 2}},
                    {"A": "test"}
                ],
                "c": "test",
                "fullMap": [
                    {"A": [1, 2, 3], "B": ["1", "2", 3], "C": "test"},
                    {"B": ["1", "2", 3], "D": [{"DA": 2}, {"DA": 3}]}
                ],
                "mapSlice": [
                    {"C": "test", "D": [{"DA": 1}]},
                    {"D": [{"DA": 2}, {"DA": 3}, {}]}
                ]
            })
        );
    }

    #[test]
    fn wildcards_keep_missing_keys_but_respect_specific_paths() {
        let value = json!({
            "id": "123",
            "title": "lorem",
            "rel": {"id": "456", "title": "rel_title"}
        });
        assert_eq!(
            pick(value.clone(), "*,rel.id"),
            json!({"id": "123", "rel": {"id": "456"}, "title": "lorem"})
        );

        let nested = json!({
            "id": "123",
            "title": "lorem",
            "rel": {
                "id": "456",
                "title": "rel_title",
                "sub": {"id": "789", "title": "sub_title"}
            }
        });
        assert_eq!(
            pick(nested.clone(), "id,rel.*"),
            json!({
                "id": "123",
                "rel": {
                    "id": "456",
                    "sub": {"id": "789", "title": "sub_title"},
                    "title": "rel_title"
                }
            })
        );
        assert_eq!(
            pick(nested, "id,rel.*,rel.sub.id"),
            json!({"id": "123", "rel": {"id": "456", "sub": {"id": "789"}, "title": "rel_title"}})
        );
    }

    #[test]
    fn invalid_modifiers_fail_the_pick() {
        assert!(pick_fields(&json!({"a": 1}), "*:excerpt").is_err());
        assert!(pick_fields(&json!({"a": 1}), "*:broken").is_err());
        assert!(pick_fields(&json!({"a": 1}), "a:excerpt(0)").is_err());
        assert!(pick_fields(&json!({"a": 1}), "a:excerpt(1,true,extra)").is_err());
        assert!(pick_fields(&json!({"a": 1}), "a:excerpt(1").is_err());
        assert!(pick_fields(&json!({"a": 1}), "a,b(").is_err());
        assert!(pick_fields(&json!({"a": 1}), "'a").is_err());
    }

    #[test]
    fn excerpt_modifier_matches_go_picker_test() {
        let value = json!({
            "id": "123",
            "title": "lorem",
            "rel": {
                "id": "456",
                "title": "<p>rel_title</p>",
                "sub": {"id": "789", "title": "sub_title"}
            }
        });
        assert_eq!(
            pick(value, "*:excerpt(2),rel.title:excerpt(3, true)"),
            json!({
                "id": "12",
                "rel": {"title": "rel..."},
                "title": "lo"
            })
        );
    }

    #[test]
    fn excerpt_strips_scripts_and_decodes_entities() {
        assert_eq!(
            json!(excerpt(
                "<script>ignore()</script><p>Tom &amp; Jerry</p>",
                20,
                false
            )),
            json!("Tom & Jerry")
        );
        assert_eq!(json!(excerpt("  a \n b  ", 10, false)), json!("a b"));
        // A lone `<` is text, not a tag.
        assert_eq!(json!(excerpt("a < b", 10, false)), json!("a < b"));
        assert_eq!(json!(excerpt("abcdef", 3, true)), json!("abc..."));
        // Trailing whitespace is collapsed before the length check.
        assert_eq!(json!(excerpt("abc   ", 3, true)), json!("abc"));
    }
}
