//! Field-kind coercion shared by the record getters and setters.
//!
//! These helpers mirror the subset of PocketBase's `Field.PrepareValue` /
//! `spf13/cast` behaviour that the record model needs. They do **not** run
//! field validation (required, min/max, select membership, relation existence,
//! file limits); that belongs to the save pipeline, which is not part of this
//! foundational crate yet.

use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use ferrobase_schema::{Field, FieldType, GeoPoint};
use serde_json::{Value, json};

/// Coerces `value` to the storage representation of `field`.
///
/// The coercion is intentionally total: unsupported input is converted to the
/// field's Go zero value (for example `""` for text, `0` for numbers) instead
/// of failing. Typed setters use the fallible variants in [`crate::Record`]
/// when the caller wants a type error.
pub(crate) fn normalize_value(field: &Field, value: &Value) -> Value {
    match field.field_type {
        FieldType::Text
        | FieldType::Email
        | FieldType::Url
        | FieldType::Editor
        | FieldType::Password => Value::String(value_to_string(value)),
        FieldType::Number => number_value(value_to_f64(value)),
        FieldType::Bool => Value::Bool(value_to_bool(value)),
        FieldType::Date | FieldType::Autodate => Value::String(datetime_value(value)),
        FieldType::Select | FieldType::File | FieldType::Relation => {
            normalize_string_list(field, string_list(value))
        }
        FieldType::Json => value.clone(),
        FieldType::GeoPoint => GeoPoint::from_input(value).to_json(),
    }
}

/// Normalizes a multi-value field (select/file/relation) from already parsed
/// strings.
///
/// A multi-value field stores a JSON array; a single-value field stores the
/// last unique value as a string, matching Go's `PrepareValue`.
pub(crate) fn normalize_string_list(field: &Field, values: Vec<String>) -> Value {
    let mut unique: Vec<String> = Vec::with_capacity(values.len());
    for value in values {
        if value.is_empty() || unique.contains(&value) {
            continue;
        }
        unique.push(value);
    }

    if field.is_multiple() {
        Value::Array(unique.into_iter().map(Value::String).collect())
    } else {
        Value::String(unique.pop().unwrap_or_default())
    }
}

/// Parses a raw JSON value into the list of non-empty, unique strings the
/// multi-value field helpers expose.
///
/// A string containing a JSON array is decoded as such, because multipart
/// modifiers may transport arrays as plain strings. Non-string array items are
/// ignored, matching the API layer's `string_list` helper.
pub(crate) fn string_list(value: &Value) -> Vec<String> {
    match value {
        Value::String(text) if !text.is_empty() => {
            if text.contains('[')
                && let Ok(Value::Array(items)) = serde_json::from_str::<Value>(text)
            {
                return strings_from_items(items.iter());
            }
            vec![text.clone()]
        }
        Value::Array(items) => strings_from_items(items.iter()),
        _ => Vec::new(),
    }
}

fn strings_from_items<'a>(items: impl Iterator<Item = &'a Value>) -> Vec<String> {
    let mut unique = Vec::new();
    for item in items {
        let Some(value) = item.as_str() else {
            continue;
        };
        if value.is_empty() || unique.iter().any(|seen| seen == value) {
            continue;
        }
        unique.push(value.to_owned());
    }
    unique
}

/// Go's `spf13/cast.ToString` for the JSON values a record can hold.
pub(crate) fn value_to_string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(value) => value.clone(),
        Value::Bool(value) => value.to_string(),
        Value::Number(number) => number_text(number),
        Value::Array(_) | Value::Object(_) => String::new(),
    }
}

fn number_text(number: &serde_json::Number) -> String {
    if let Some(value) = number.as_i64() {
        return value.to_string();
    }
    if let Some(value) = number.as_u64() {
        return value.to_string();
    }
    let Some(value) = number.as_f64() else {
        return String::new();
    };
    if value.is_finite() && value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_992.0 {
        return (value as i64).to_string();
    }
    value.to_string()
}

/// Go's `spf13/cast.ToBool`.
pub(crate) fn value_to_bool(value: &Value) -> bool {
    match value {
        Value::Bool(value) => *value,
        Value::Null => false,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => {
            matches!(value.as_str(), "1" | "t" | "T" | "TRUE" | "true" | "True")
        }
        Value::Array(_) | Value::Object(_) => false,
    }
}

/// Go's `spf13/cast.ToFloat64`.
pub(crate) fn value_to_f64(value: &Value) -> f64 {
    match value {
        Value::Null => 0.0,
        Value::Bool(value) => {
            if *value {
                1.0
            } else {
                0.0
            }
        }
        Value::Number(number) => number.as_f64().unwrap_or(0.0),
        Value::String(value) => value.parse::<f64>().unwrap_or(0.0),
        Value::Array(_) | Value::Object(_) => 0.0,
    }
}

/// Go's `spf13/cast.ToInt64`.
pub(crate) fn value_to_i64(value: &Value) -> i64 {
    match value {
        Value::Null => 0,
        Value::Bool(value) => {
            if *value {
                1
            } else {
                0
            }
        }
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_u64().map(|value| value as i64))
            .or_else(|| number.as_f64().map(|value| value as i64))
            .unwrap_or(0),
        Value::String(value) => value.parse::<i64>().unwrap_or(0),
        Value::Array(_) | Value::Object(_) => 0,
    }
}

/// Serializes an `f64` the way PocketBase stores a number field: whole values
/// stay JSON integers and everything else is a JSON float.
pub(crate) fn number_value(value: f64) -> Value {
    if !value.is_finite() {
        return json!(0);
    }
    if value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_992.0 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

/// Normalizes a date/autodate input to PocketBase's timestamp format.
///
/// An empty input stays empty; unparsable input also becomes the zero value
/// (`""`), mirroring `PrepareValue`'s total coercion. Use a typed setter when
/// the caller wants an error for an invalid date.
pub(crate) fn datetime_value(value: &Value) -> String {
    let text = value_to_string(value);
    if text.is_empty() {
        return String::new();
    }
    parse_datetime(&text)
        .map(format_datetime)
        .unwrap_or_default()
}

/// Formats a UTC instant as PocketBase's `YYYY-MM-DD HH:MM:SS.sssZ`.
pub(crate) fn format_datetime(value: DateTime<Utc>) -> String {
    value
        .with_timezone(&Utc)
        .format("%Y-%m-%d %H:%M:%S%.3fZ")
        .to_string()
}

/// Parses PocketBase's stored date layouts and RFC 3339.
///
/// A layout without an explicit offset is interpreted as UTC, matching
/// PocketBase's `types.DateTime` scan.
pub(crate) fn parse_datetime(text: &str) -> Option<DateTime<Utc>> {
    if let Ok(parsed) = DateTime::parse_from_rfc3339(text) {
        return Some(parsed.with_timezone(&Utc));
    }

    for format in [
        "%Y-%m-%d %H:%M:%S%.fZ",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S%.f",
    ] {
        if let Ok(parsed) = NaiveDateTime::parse_from_str(text, format) {
            return Some(Utc.from_utc_datetime(&parsed));
        }
    }

    None
}
