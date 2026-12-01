//! Strict JSON bind checks mirroring Go's `encoding/json` decoding of the
//! collection API payloads.
//!
//! PocketBase binds a submitted collection into its typed Go models, so a
//! value with the wrong JSON type (e.g. `"required": "yes"` or
//! `"min": "x"`) is rejected before any validation runs. Ferrobase's
//! `Collection::from_api_value` is intentionally lenient (it must also load
//! legacy rows), so the API layer runs these checks first.
//!
//! The messages reproduce the ones Go returns when `json.Unmarshal` fails:
//!
//! ```text
//! json: cannot unmarshal JSON object into Go core.fieldWithType within "/fields/0": failed to unmarshal field: json: cannot unmarshal JSON string into Go bool within "/required".
//! ```
//!
//! They are only user visible through `PUT /api/collections/import`, whose
//! handler embeds the raw decode error in `data.collections.message`; the
//! create/update handlers replace it with the generic "invalid formatting"
//! message but still use the error to reject the request.

use std::fmt;

use serde_json::Value;

/// A JSON decode failure in PocketBase's `encoding/json` wording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindError {
    message: String,
}

impl BindError {
    fn new(message: String) -> Self {
        Self { message }
    }

    /// Returns the Go-compatible error text.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for BindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BindError {}

/// Returns the JSON kind name Go uses in decode errors.
fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn unmarshal(kind: &str, go_type: &str, path: &str) -> BindError {
    BindError::new(format!(
        "json: cannot unmarshal JSON {kind} into Go {go_type} within {path:?}"
    ))
}

fn expect_string(value: &Value, path: &str) -> Result<(), BindError> {
    if value.is_null() || value.is_string() {
        Ok(())
    } else {
        Err(unmarshal(json_kind(value), "string", path))
    }
}

fn expect_bool(value: &Value, path: &str) -> Result<(), BindError> {
    if value.is_null() || value.is_boolean() {
        Ok(())
    } else {
        Err(unmarshal(json_kind(value), "bool", path))
    }
}

fn expect_int(value: &Value, path: &str) -> Result<(), BindError> {
    expect_int_as(value, path, "int")
}

fn expect_int_as(value: &Value, path: &str, go_type: &str) -> Result<(), BindError> {
    if value.is_null() {
        return Ok(());
    }
    let Some(number) = value.as_number() else {
        return Err(unmarshal(json_kind(value), go_type, path));
    };
    if number.as_i64().is_some() || number.as_u64().is_some() {
        return Ok(());
    }
    // `encoding/json` accepts an integral float literal (`1000.0`, `1e3`) for
    // an int target as long as the value fits; only fractional input is a
    // syntax error.
    if let Some(float) = number.as_f64()
        && float.fract() == 0.0
        && float >= i64::MIN as f64
        && float < 9_223_372_036_854_775_808.0
    {
        return Ok(());
    }
    Err(BindError::new(format!(
        "json: cannot unmarshal JSON number {number} into Go {go_type} within {path:?}: invalid syntax"
    )))
}

fn expect_float(value: &Value, path: &str) -> Result<(), BindError> {
    if value.is_null() || value.is_number() {
        Ok(())
    } else {
        Err(unmarshal(json_kind(value), "float64", path))
    }
}

fn expect_string_array(value: &Value, path: &str) -> Result<(), BindError> {
    if value.is_null() {
        return Ok(());
    }
    let Some(items) = value.as_array() else {
        return Err(unmarshal(json_kind(value), "[]string", path));
    };
    for (index, item) in items.iter().enumerate() {
        if item.is_null() || item.is_string() {
            continue;
        }
        return Err(unmarshal(
            json_kind(item),
            "string",
            &format!("{path}/{index}"),
        ));
    }
    Ok(())
}

fn expect_object(value: &Value, go_type: &str, path: &str) -> Result<(), BindError> {
    if value.is_null() || value.is_object() {
        Ok(())
    } else {
        Err(unmarshal(json_kind(value), go_type, path))
    }
}

/// Validates the values decoded into `collectionCreate`'s minimal
/// `{type, name}` pre-bind.
///
/// Go binds that struct before creating the scaffold collection, so a
/// non-string `type`/`name` produces a different top-level message than the
/// other decode failures.
pub fn check_collection_type_bind(value: &Value) -> Result<(), BindError> {
    let Some(map) = value.as_object() else {
        return Ok(());
    };
    for key in ["type", "name"] {
        if let Some(item) = map.get(key) {
            expect_string(item, &format!("/{key}"))?;
        }
    }
    Ok(())
}

/// Validates every known collection/field/option value that Go would decode
/// into a typed field.
pub fn check_collection_bind_types(value: &Value) -> Result<(), BindError> {
    let Some(map) = value.as_object() else {
        return Ok(());
    };

    for key in ["id", "name", "type", "created", "updated"] {
        if let Some(item) = map.get(key) {
            expect_string(item, &format!("/{key}"))?;
        }
    }
    if let Some(item) = map.get("system") {
        expect_bool(item, "/system")?;
    }
    for key in [
        "listRule",
        "viewRule",
        "createRule",
        "updateRule",
        "deleteRule",
    ] {
        if let Some(item) = map.get(key) {
            expect_string(item, &format!("/{key}"))?;
        }
    }

    if let Some(fields) = map.get("fields") {
        check_fields(fields)?;
    }
    if let Some(indexes) = map.get("indexes") {
        check_indexes(indexes)?;
    }

    check_type_options(map)?;
    Ok(())
}

fn check_fields(value: &Value) -> Result<(), BindError> {
    if value.is_null() {
        return Ok(());
    }
    let Some(items) = value.as_array() else {
        return Err(unmarshal(
            json_kind(value),
            "[]core.fieldWithType",
            "/fields",
        ));
    };
    for (index, item) in items.iter().enumerate() {
        check_field(item, index)?;
    }
    Ok(())
}

fn check_indexes(value: &Value) -> Result<(), BindError> {
    if value.is_null() {
        return Ok(());
    }
    let Some(items) = value.as_array() else {
        return Err(unmarshal(
            json_kind(value),
            "types.JSONArray[string]",
            "/indexes",
        ));
    };
    for (index, item) in items.iter().enumerate() {
        if item.is_null() || item.is_string() {
            continue;
        }
        return Err(unmarshal(
            json_kind(item),
            "string",
            &format!("/indexes/{index}"),
        ));
    }
    Ok(())
}

/// Every field kind accepted by Go's `core.Field` factory.
const KNOWN_FIELD_TYPES: [&str; 14] = [
    "text", "number", "bool", "email", "url", "date", "autodate", "select", "file", "relation",
    "json", "editor", "geoPoint", "password",
];

/// Wraps a field decode failure in Go's `fieldWithType` error.
fn field_error(index: usize, inner: BindError) -> BindError {
    BindError::new(format!(
        "json: cannot unmarshal JSON object into Go core.fieldWithType within \"/fields/{index}\": {inner}"
    ))
}

fn check_field(value: &Value, index: usize) -> Result<(), BindError> {
    let Some(map) = value.as_object() else {
        return Err(BindError::new(format!(
            "json: cannot unmarshal JSON {} into Go core.fieldWithType within \"/fields/{index}\"",
            json_kind(value)
        )));
    };

    let field_type = match map.get("type") {
        None | Some(Value::Null) => {
            return Err(field_error(
                index,
                BindError::new(format!(
                    "missing or unknown field type in {}",
                    Value::Object(map.clone())
                )),
            ));
        }
        Some(Value::String(name)) => name.clone(),
        Some(other) => {
            return Err(field_error(
                index,
                BindError::new(format!(
                    "failed to unmarshal field type: {}",
                    unmarshal(json_kind(other), "string", "/type")
                )),
            ));
        }
    };

    // An unknown type is rejected by Go's `fieldWithType.UnmarshalJSON` before
    // the field struct is decoded, so it is not wrapped in
    // "failed to unmarshal field: " (only nested decode errors are).
    if !KNOWN_FIELD_TYPES.contains(&field_type.as_str()) {
        return Err(field_error(
            index,
            BindError::new(format!(
                "missing or unknown field type in {}",
                Value::Object(map.clone())
            )),
        ));
    }

    if let Err(error) = check_field_values(map, &field_type) {
        return Err(field_error(
            index,
            BindError::new(format!("failed to unmarshal field: {error}")),
        ));
    }
    Ok(())
}

fn check_field_values(
    map: &serde_json::Map<String, Value>,
    field_type: &str,
) -> Result<(), BindError> {
    for key in ["id", "name"] {
        if let Some(item) = map.get(key) {
            expect_string(item, &format!("/{key}"))?;
        }
    }
    for key in ["system", "hidden", "presentable"] {
        if let Some(item) = map.get(key) {
            expect_bool(item, &format!("/{key}"))?;
        }
    }

    // `(key, Go type)` pairs accepted by the field's Go struct. Unknown keys
    // are ignored by `encoding/json`, so they are not checked.
    let common_bool = ["required"];
    let common_string = ["help"];
    let options: &[(&str, GoKind)] = match field_type {
        "text" => &[
            ("min", GoKind::Int),
            ("max", GoKind::Int),
            ("pattern", GoKind::String),
            ("autogeneratePattern", GoKind::String),
            ("primaryKey", GoKind::Bool),
        ],
        "number" => &[
            ("min", GoKind::Float),
            ("max", GoKind::Float),
            ("onlyInt", GoKind::Bool),
        ],
        "bool" => &[],
        "email" | "url" => &[
            ("exceptDomains", GoKind::StringSlice),
            ("onlyDomains", GoKind::StringSlice),
        ],
        "date" => &[("min", GoKind::String), ("max", GoKind::String)],
        "autodate" => &[("onCreate", GoKind::Bool), ("onUpdate", GoKind::Bool)],
        "select" => &[("values", GoKind::StringSlice), ("maxSelect", GoKind::Int)],
        "file" => &[
            ("maxSize", GoKind::Int64),
            ("maxSelect", GoKind::Int),
            ("mimeTypes", GoKind::StringSlice),
            ("thumbs", GoKind::StringSlice),
            ("protected", GoKind::Bool),
        ],
        "relation" => &[
            ("collectionId", GoKind::String),
            ("cascadeDelete", GoKind::Bool),
            ("minSelect", GoKind::Int),
            ("maxSelect", GoKind::Int),
        ],
        "json" => &[("maxSize", GoKind::Int64)],
        "editor" => &[("maxSize", GoKind::Int64), ("convertURLs", GoKind::Bool)],
        "geoPoint" => &[],
        "password" => &[
            ("pattern", GoKind::String),
            ("min", GoKind::Int),
            ("max", GoKind::Int),
            ("cost", GoKind::Int),
        ],
        // Unknown types are rejected in `check_field` before reaching this
        // point, but keep the decode strict for forward-compatible callers.
        _ => {
            return Err(BindError::new(format!(
                "missing or unknown field type in {}",
                Value::Object(map.clone())
            )));
        }
    };

    // `autodate` has neither `help` nor `required`; `encoding/json` ignores
    // those keys for it.
    if field_type != "autodate" {
        for key in common_string {
            if let Some(item) = map.get(key) {
                expect_string(item, &format!("/{key}"))?;
            }
        }
        for key in common_bool {
            if let Some(item) = map.get(key) {
                expect_bool(item, &format!("/{key}"))?;
            }
        }
    }

    for (key, kind) in options {
        if let Some(item) = map.get(*key) {
            kind.check(item, &format!("/{key}"))?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum GoKind {
    String,
    Bool,
    Int,
    Int64,
    Float,
    StringSlice,
}

impl GoKind {
    fn check(self, value: &Value, path: &str) -> Result<(), BindError> {
        match self {
            GoKind::String => expect_string(value, path),
            GoKind::Bool => expect_bool(value, path),
            GoKind::Int => expect_int(value, path),
            GoKind::Int64 => expect_int_as(value, path, "int64"),
            GoKind::Float => expect_float(value, path),
            GoKind::StringSlice => expect_string_array(value, path),
        }
    }
}

/// Validates the flattened type-specific collection options (`authToken`,
/// `oauth2`, ...) that Go decodes into typed structs.
fn check_type_options(map: &serde_json::Map<String, Value>) -> Result<(), BindError> {
    for (key, go_type) in [
        ("passwordAuth", "core.PasswordAuthConfig"),
        ("otp", "core.OtpConfig"),
        ("mfa", "core.MfaConfig"),
        ("oauth2", "core.OAuth2Config"),
        ("authAlert", "core.AuthAlertConfig"),
        ("authToken", "core.TokenConfig"),
        ("fileToken", "core.TokenConfig"),
        ("passwordResetToken", "core.TokenConfig"),
        ("verificationToken", "core.TokenConfig"),
        ("emailChangeToken", "core.TokenConfig"),
        ("verificationTemplate", "core.EmailTemplate"),
        ("resetPasswordTemplate", "core.EmailTemplate"),
        ("confirmEmailChangeTemplate", "core.EmailTemplate"),
    ] {
        if let Some(item) = map.get(key) {
            expect_object(item, go_type, &format!("/{key}"))?;
        }
    }

    if let Some(Value::Object(oauth2)) = map.get("oauth2") {
        if let Some(providers) = oauth2.get("providers")
            && !providers.is_null()
        {
            let Some(items) = providers.as_array() else {
                return Err(unmarshal(
                    json_kind(providers),
                    "[]core.OAuth2ProviderConfig",
                    "/oauth2/providers",
                ));
            };
            for (index, item) in items.iter().enumerate() {
                if item.is_null() {
                    continue;
                }
                if !item.is_object() {
                    return Err(unmarshal(
                        json_kind(item),
                        "core.OAuth2ProviderConfig",
                        &format!("/oauth2/providers/{index}"),
                    ));
                }
            }
        }
        if let Some(mapped) = oauth2.get("mappedFields") {
            expect_object(mapped, "core.OAuth2KnownFields", "/oauth2/mappedFields")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accepts_valid_collection_payloads() {
        let value = json!({
            "id": "pbc_1",
            "name": "posts",
            "type": "base",
            "system": false,
            "listRule": null,
            "fields": [
                {"name": "id", "type": "text", "primaryKey": true, "required": true},
                {"name": "n", "type": "number", "min": 1, "max": 10.5},
                {"name": "f", "type": "file", "mimeTypes": ["image/*"], "thumbs": []}
            ],
            "indexes": ["CREATE INDEX `i` ON `posts` (`id`)"],
            "created": "2024-01-01 00:00:00.000Z"
        });
        assert_eq!(check_collection_bind_types(&value), Ok(()));
    }

    #[test]
    fn rejects_wrong_option_types_with_go_messages() {
        let error = check_collection_bind_types(&json!({
            "name": "posts",
            "type": "base",
            "fields": [{"name": "t", "type": "text", "required": "yes"}]
        }))
        .unwrap_err();
        assert_eq!(
            error.message(),
            "json: cannot unmarshal JSON object into Go core.fieldWithType within \"/fields/0\": \
             failed to unmarshal field: json: cannot unmarshal JSON string into Go bool within \"/required\""
        );

        // File/json/editor `maxSize` bind into Go `int64`.
        let error = check_collection_bind_types(&json!({
            "name": "posts",
            "type": "base",
            "fields": [{"name": "f", "type": "file", "maxSize": "x"}]
        }))
        .unwrap_err();
        assert!(
            error
                .message()
                .contains("into Go int64 within \"/maxSize\""),
            "{}",
            error.message()
        );

        let error = check_collection_bind_types(&json!({"name": 5, "type": "base"})).unwrap_err();
        assert_eq!(
            error.message(),
            "json: cannot unmarshal JSON number into Go string within \"/name\""
        );
    }

    #[test]
    fn rejects_non_integer_numbers_for_int_options() {
        let error = check_collection_bind_types(&json!({
            "name": "posts",
            "type": "base",
            "fields": [{"name": "f", "type": "file", "maxSelect": 1.5}]
        }))
        .unwrap_err();
        assert!(error.message().contains(
            "json: cannot unmarshal JSON number 1.5 into Go int within \"/maxSelect\": invalid syntax"
        ));

        // Integral float literals are accepted for int targets, matching
        // `encoding/json` (`maxSelect: 1000.0` / `1e3`).
        check_collection_bind_types(&json!({
            "name": "posts",
            "type": "base",
            "fields": [{"name": "f", "type": "file", "maxSelect": 1000.0}]
        }))
        .expect("integral float is a valid int");
        check_collection_bind_types(&json!({
            "name": "posts",
            "type": "base",
            "fields": [{"name": "f", "type": "file", "maxSelect": 1e3}]
        }))
        .expect("exponent float is a valid int");
    }

    #[test]
    fn rejects_unknown_field_types() {
        let error = check_collection_bind_types(&json!({
            "name": "posts",
            "type": "base",
            "fields": [{"name": "x"}]
        }))
        .unwrap_err();
        assert_eq!(
            error.message(),
            "json: cannot unmarshal JSON object into Go core.fieldWithType within \"/fields/0\": \
             missing or unknown field type in {\"name\":\"x\"}"
        );
    }

    /// Go's unknown-type error is not wrapped in "failed to unmarshal field: "
    /// (that prefix is only added around the nested Go struct decode).
    #[test]
    fn unknown_field_type_is_not_wrapped() {
        let error = check_collection_bind_types(&json!({
            "name": "posts",
            "type": "base",
            "fields": [{"name": "x", "type": "nope"}]
        }))
        .unwrap_err();
        assert_eq!(
            error.message(),
            "json: cannot unmarshal JSON object into Go core.fieldWithType within \"/fields/0\": \
             missing or unknown field type in {\"name\":\"x\",\"type\":\"nope\"}"
        );
    }

    #[test]
    fn null_is_accepted_like_go() {
        let value = json!({
            "name": "posts",
            "type": "base",
            "system": null,
            "fields": null,
            "indexes": null,
            "listRule": null
        });
        assert_eq!(check_collection_bind_types(&value), Ok(()));
    }
}
