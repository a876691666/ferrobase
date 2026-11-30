//! The 14 PocketBase field types.

use std::fmt;
use std::str::FromStr;

use serde::de::{self, Deserialize, Deserializer};
use serde::ser::{Serialize, Serializer};

/// One of PocketBase's 14 collection field types.
///
/// The string representation (`"text"`, `"number"`, `"geoPoint"`, ...) is the
/// value stored in the field JSON `type` key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FieldType {
    /// Plain string.
    Text,
    /// Floating point number (stored as `NUMERIC`).
    Number,
    /// Boolean.
    Bool,
    /// Email address.
    Email,
    /// URL string.
    Url,
    /// Date/time string (`YYYY-MM-DD HH:MM:SS.sssZ`).
    Date,
    /// Auto populated date/time on create and/or update.
    Autodate,
    /// One or more values from a predefined list.
    Select,
    /// Single or multiple uploaded file names.
    File,
    /// Single or multiple record references.
    Relation,
    /// Arbitrary JSON value.
    Json,
    /// HTML rich text.
    Editor,
    /// Latitude/longitude object.
    GeoPoint,
    /// Bcrypt hashed password.
    Password,
}

impl FieldType {
    /// All field types, in the order used by the compatibility matrix.
    pub const ALL: [FieldType; 14] = [
        FieldType::Text,
        FieldType::Number,
        FieldType::Bool,
        FieldType::Email,
        FieldType::Url,
        FieldType::Date,
        FieldType::Autodate,
        FieldType::Select,
        FieldType::File,
        FieldType::Relation,
        FieldType::Json,
        FieldType::Editor,
        FieldType::GeoPoint,
        FieldType::Password,
    ];

    /// Returns the PocketBase JSON name of the field type.
    pub const fn as_str(self) -> &'static str {
        match self {
            FieldType::Text => "text",
            FieldType::Number => "number",
            FieldType::Bool => "bool",
            FieldType::Email => "email",
            FieldType::Url => "url",
            FieldType::Date => "date",
            FieldType::Autodate => "autodate",
            FieldType::Select => "select",
            FieldType::File => "file",
            FieldType::Relation => "relation",
            FieldType::Json => "json",
            FieldType::Editor => "editor",
            FieldType::GeoPoint => "geoPoint",
            FieldType::Password => "password",
        }
    }

    /// Parses a PocketBase field type name.
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "text" => FieldType::Text,
            "number" => FieldType::Number,
            "bool" => FieldType::Bool,
            "email" => FieldType::Email,
            "url" => FieldType::Url,
            "date" => FieldType::Date,
            "autodate" => FieldType::Autodate,
            "select" => FieldType::Select,
            "file" => FieldType::File,
            "relation" => FieldType::Relation,
            "json" => FieldType::Json,
            "editor" => FieldType::Editor,
            "geoPoint" => FieldType::GeoPoint,
            "password" => FieldType::Password,
            _ => return None,
        })
    }

    /// Whether the field JSON carries a `help` key.
    ///
    /// PocketBase's `autodate` field struct deliberately has no `help`.
    pub const fn has_help(self) -> bool {
        !matches!(self, FieldType::Autodate)
    }

    /// Whether the field JSON carries a `required` key.
    ///
    /// Only `autodate` has no `required` option.
    pub const fn has_required(self) -> bool {
        !matches!(self, FieldType::Autodate)
    }

    /// Whether the field value can hold multiple values (`maxSelect > 1`).
    pub const fn supports_multiple(self) -> bool {
        matches!(
            self,
            FieldType::Select | FieldType::File | FieldType::Relation
        )
    }
}

impl fmt::Display for FieldType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error returned when parsing an unknown field type name.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown or missing field type: {0}")]
pub struct UnknownFieldType(pub String);

impl FromStr for FieldType {
    type Err = UnknownFieldType;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_name(s).ok_or_else(|| UnknownFieldType(s.to_owned()))
    }
}

impl Serialize for FieldType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for FieldType {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        Self::from_name(&name).ok_or_else(|| de::Error::custom(UnknownFieldType(name)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        for field_type in FieldType::ALL {
            assert_eq!(
                FieldType::from_name(field_type.as_str()),
                Some(field_type),
                "failed for {field_type}"
            );
        }
    }

    #[test]
    fn unknown_type_is_rejected() {
        assert_eq!(FieldType::from_name("dropTable"), None);
        let err = serde_json::from_str::<FieldType>("\"nope\"").unwrap_err();
        assert!(err.to_string().contains("unknown or missing field type"));
    }
}
