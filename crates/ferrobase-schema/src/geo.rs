//! GeoPoint value handling matching PocketBase's `tools/types.GeoPoint`.
//!
//! Go stores a `geoPoint` column as a JSON object with the struct field order
//! `lon`, `lat` and the floats encoded with its `encoding/json/v2` formatter
//! (`5.0` becomes `5`, `1e-7` becomes `1e-7`). A column value therefore looks
//! exactly like `{"lon":-179,"lat":-89}`.
//!
//! On the wire the record JSON serializer emits the object with Go's
//! deterministic map ordering, so readers see the same two numeric properties
//! (key order is not significant in JSON). Ferrobase keeps the canonical
//! numbers so that old Rust rows that stored `5.0` still serialize as `5`.
//!
//! `types.GeoPoint.Scan` accepts a `GeoPoint` value, a map/object, a JSON
//! string/byte slice, `nil` or any other JSON value that unmarshals into the
//! struct; an unsupported value leaves the zero point and returns an error.
//! PocketBase's `Record.SetIfFieldExists` discards that error, so *request*
//! input of an unsupported type silently becomes `{"lon":0,"lat":0}`. Database
//! loads do not discard it (a corrupt column is an error), which is why
//! [`GeoPoint::from_json_text`] is fallible.

use serde_json::{Map, Value, json};

/// A stored `geoPoint` value.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct GeoPoint {
    /// Longitude (`-180..=180` for a valid point).
    pub lon: f64,
    /// Latitude (`-90..=90` for a valid point).
    pub lat: f64,
}

impl GeoPoint {
    /// The zero point (`{"lon":0,"lat":0}`), Go's "Null Island".
    pub const ZERO: Self = Self { lon: 0.0, lat: 0.0 };

    /// Scans a database text value like Go's `types.GeoPoint.Scan`.
    ///
    /// An empty string is the zero point (Go skips unmarshaling empty input);
    /// `null` is the zero point; an object with numeric (or `null`) `lon`/`lat`
    /// members is accepted with missing members defaulting to `0`. Anything
    /// else is an error, exactly like Go's failed `json.Unmarshal` on a record
    /// load.
    #[must_use]
    pub fn from_json_text(text: &str) -> Option<Self> {
        if text.is_empty() {
            return Some(Self::ZERO);
        }
        let value: Value = serde_json::from_str(text).ok()?;
        match value {
            Value::Null => Some(Self::ZERO),
            Value::Object(map) => Self::from_object(&map),
            _ => None,
        }
    }

    /// Scans a request value the way `Record.SetIfFieldExists` does.
    ///
    /// Go ignores the error returned by `PrepareValue` there, so every
    /// unsupported input (array, number, malformed string, wrong member type,
    /// ...) collapses to the zero point instead of failing validation with
    /// `validation_unsupported_value_type`.
    #[must_use]
    pub fn from_input(value: &Value) -> Self {
        match value {
            Value::Null => Self::ZERO,
            Value::Object(map) => Self::from_object(map).unwrap_or(Self::ZERO),
            // Go's `Scan` decodes a non-empty string/[]byte as JSON.
            Value::String(text) if text.is_empty() => Self::ZERO,
            Value::String(text) => Self::from_json_text(text).unwrap_or(Self::ZERO),
            _ => Self::ZERO,
        }
    }

    fn from_object(map: &Map<String, Value>) -> Option<Self> {
        Some(Self {
            lon: lookup_number(map.get("lon"))?,
            lat: lookup_number(map.get("lat"))?,
        })
    }

    /// Serializes the value the way Go's `types.GeoPoint.Value()` does.
    ///
    /// The member order is `lon`, then `lat`, and numbers use Go's
    /// `encoding/json/v2` formatting, so the text is byte-identical to a
    /// Go-written column (for example `{"lon":-179,"lat":-89}`).
    #[must_use]
    pub fn storage_text(self) -> String {
        format!(
            "{{\"lon\":{},\"lat\":{}}}",
            go_float_string(self.lon),
            go_float_string(self.lat)
        )
    }

    /// Builds the API/record JSON value.
    ///
    /// Numbers are re-encoded from their canonical Go text so an old Rust row
    /// storing `2.5`/`5.0` returns the same `2.5`/`5` a Go server would.
    #[must_use]
    pub fn to_json(self) -> Value {
        json!({
            "lon": canonical_number(self.lon),
            "lat": canonical_number(self.lat),
        })
    }
}

/// Returns the number for an optional `lon`/`lat` member.
///
/// A missing member and an explicit JSON `null` both mean `0` (Go unmarshals
/// them into the zero `float64`). Any non-number member fails the whole scan,
/// matching Go's `json.Unmarshal` into the struct.
fn lookup_number(value: Option<&Value>) -> Option<f64> {
    match value {
        None | Some(Value::Null) => Some(0.0),
        Some(Value::Number(number)) => number.as_f64(),
        Some(_) => None,
    }
}

/// Encodes a `f64` exactly like Go's `encoding/json/v2` (`AppendFloat`).
///
/// Go uses the shortest round-trip decimal form and switches to exponent
/// notation only for `abs < 1e-6` or `abs >= 1e21`; the exponent gets a `+`
/// for positive values and no leading zero (`1e+21`, `1e-7`). `-0` is kept.
#[must_use]
pub fn go_float_string(value: f64) -> String {
    if value.is_nan() || value.is_infinite() {
        // JSON has no NaN/Inf; Go refuses to marshal them. Validated geo
        // points cannot reach this, but never emit invalid JSON.
        return "0".to_owned();
    }
    if value == 0.0 {
        return if value.is_sign_negative() { "-0" } else { "0" }.to_owned();
    }
    let abs = value.abs();
    if !(1e-6..1e21).contains(&abs) {
        let text = format!("{value:e}");
        match text.split_once('e') {
            Some((mantissa, exponent)) if !exponent.starts_with('-') => {
                format!("{mantissa}e+{exponent}")
            }
            _ => text,
        }
    } else {
        format!("{value}")
    }
}

/// Re-encodes a float through its Go text form so serialization keeps Go's
/// number spelling (`5`, `2.5`, `1e-7`) instead of serde's `5.0`.
fn canonical_number(value: f64) -> Value {
    if value.is_nan() || value.is_infinite() {
        return json!(0);
    }
    let text = go_float_string(value);
    serde_json::from_str(&text).unwrap_or_else(|_| json!(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_float_formatting_matches_pocketbase() {
        let cases = [
            (0.0, "0"),
            (-0.0, "-0"),
            (-179.0, "-179"),
            (5.0, "5"),
            (1.25, "1.25"),
            (12.5, "12.5"),
            (-3.25, "-3.25"),
            (0.1, "0.1"),
            (1e-7, "1e-7"),
            (-1e-7, "-1e-7"),
            (1e-6, "0.000001"),
            (1e20, "100000000000000000000"),
            (1e21, "1e+21"),
            (1.2345678901234567, "1.2345678901234567"),
        ];
        for (value, expected) in cases {
            assert_eq!(go_float_string(value), expected, "{value:?}");
        }
    }

    #[test]
    fn storage_text_uses_go_order_and_precision() {
        assert_eq!(
            GeoPoint {
                lon: -179.0,
                lat: -89.0
            }
            .storage_text(),
            r#"{"lon":-179,"lat":-89}"#
        );
        assert_eq!(
            GeoPoint {
                lon: 2.5,
                lat: 1.25
            }
            .storage_text(),
            r#"{"lon":2.5,"lat":1.25}"#
        );
        assert_eq!(
            GeoPoint {
                lon: 5.0,
                lat: 1e-7
            }
            .storage_text(),
            r#"{"lon":5,"lat":1e-7}"#
        );
        assert_eq!(
            GeoPoint {
                lon: -0.0,
                lat: -0.0
            }
            .storage_text(),
            r#"{"lon":-0,"lat":-0}"#
        );
    }

    #[test]
    fn stored_text_scans_like_go() {
        let point = GeoPoint::from_json_text(r#"{"lon":-179,"lat":-89}"#).unwrap();
        assert_eq!(
            point,
            GeoPoint {
                lon: -179.0,
                lat: -89.0
            }
        );
        // Old Rust rows use a different member order / float spelling.
        let point = GeoPoint::from_json_text(r#"{"lat":1.25,"lon":2.5}"#).unwrap();
        assert_eq!(
            point,
            GeoPoint {
                lon: 2.5,
                lat: 1.25
            }
        );
        let point = GeoPoint::from_json_text(r#"{"lat":5.0,"lon":2.5}"#).unwrap();
        assert_eq!(point, GeoPoint { lon: 2.5, lat: 5.0 });
        // Missing/null members default to zero; extra members are ignored.
        assert_eq!(
            GeoPoint::from_json_text(r#"{"lat":1}"#).unwrap(),
            GeoPoint { lon: 0.0, lat: 1.0 }
        );
        assert_eq!(
            GeoPoint::from_json_text(r#"{"lon":null,"lat":2,"x":1}"#).unwrap(),
            GeoPoint { lon: 0.0, lat: 2.0 }
        );
        assert_eq!(GeoPoint::from_json_text("").unwrap(), GeoPoint::ZERO);
        assert_eq!(GeoPoint::from_json_text("null").unwrap(), GeoPoint::ZERO);
        // Go's failed unmarshals.
        assert!(GeoPoint::from_json_text(r#"[]"#).is_none());
        assert!(GeoPoint::from_json_text("5").is_none());
        assert!(GeoPoint::from_json_text(r#"{"lon":"1","lat":2}"#).is_none());
        assert!(GeoPoint::from_json_text("not json").is_none());
    }

    #[test]
    fn request_input_collapses_unsupported_values_to_zero() {
        assert_eq!(GeoPoint::from_input(&Value::Null), GeoPoint::ZERO);
        assert_eq!(GeoPoint::from_input(&json!([1, 2])), GeoPoint::ZERO);
        assert_eq!(GeoPoint::from_input(&json!(5)), GeoPoint::ZERO);
        assert_eq!(GeoPoint::from_input(&json!("garbage")), GeoPoint::ZERO);
        assert_eq!(
            GeoPoint::from_input(&json!({"lon": 1.5, "lat": 2.5})),
            GeoPoint { lon: 1.5, lat: 2.5 }
        );
        assert_eq!(
            GeoPoint::from_input(&json!(r#"{"lon":3.5,"lat":4.5}"#)),
            GeoPoint { lon: 3.5, lat: 4.5 }
        );
        assert_eq!(
            GeoPoint::from_input(&json!({"lon": 5.0, "lat": 5.0})),
            GeoPoint { lon: 5.0, lat: 5.0 }
        );
    }

    #[test]
    fn to_json_keeps_go_number_spelling() {
        let value = GeoPoint {
            lon: 5.0,
            lat: 1e-7,
        }
        .to_json();
        assert_eq!(value["lon"], json!(5));
        assert_eq!(value.to_string(), r#"{"lat":1e-7,"lon":5}"#);
    }
}
