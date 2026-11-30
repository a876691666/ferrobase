//! Field value validation helpers for records CRUD.
//!
//! These mirror the common checks PocketBase performs in
//! `Field.ValidateValue`: required, text length/pattern, number limits, email
//! and URL shape, date timestamps, select values, relation counts, file limits,
//! JSON size and geo point ranges.
//!
//! Uniqueness and relation existence need database access and are exposed as
//! separate helpers ([`is_value_unique`], [`relation_ids_exist`]).

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Map, Value, json};

use crate::collection::Collection;
use crate::error::{SchemaError, ValidationError};
use crate::field::Field;
use crate::field_type::FieldType;
use crate::sync::quote_identifier;

/// Validation error code for unsupported value types.
pub const ERR_UNSUPPORTED_VALUE_TYPE: &str = "validation_unsupported_value_type";
/// Validation error code for non-unique values.
pub const ERR_NOT_UNIQUE: &str = "validation_not_unique";

/// Hard bcrypt limit: Go's `bcrypt.ErrPasswordTooLong` boundary (72 bytes).
pub const BCRYPT_MAX_PASSWORD_BYTES: usize = 72;

/// Returns the effective maximum size of a `file` field (default 5MB).
pub fn max_file_size(field: &Field) -> i64 {
    field
        .as_file()
        .ok()
        .map(|options| options.max_size)
        .filter(|max| *max > 0)
        .unwrap_or(crate::field::DEFAULT_FILE_FIELD_MAX_SIZE)
}

/// Returns the effective maximum size of a `json` field (default 1MB).
pub fn max_json_size(field: &Field) -> i64 {
    field
        .as_json()
        .ok()
        .map(|options| options.max_size)
        .filter(|max| *max > 0)
        .unwrap_or(crate::field::DEFAULT_JSON_FIELD_MAX_SIZE)
}

/// Returns the effective maximum size of an `editor` field (default 5MB).
pub fn max_editor_size(field: &Field) -> i64 {
    field
        .as_editor()
        .ok()
        .map(|options| options.max_size)
        .filter(|max| *max > 0)
        .unwrap_or(crate::field::DEFAULT_EDITOR_FIELD_MAX_SIZE)
}

/// Validates the size (in bytes) of a single file upload for a `file` field.
pub fn validate_file_size(field: &Field, size_bytes: u64) -> Result<(), ValidationError> {
    let max = max_file_size(field);
    if size_bytes > max as u64 {
        return Err(ValidationError::new(
            "validation_file_size_limit",
            format!("The maximum allowed file size is {max} bytes."),
        )
        .at(field.name.clone()));
    }
    Ok(())
}

/// Validates a single field value.
pub fn validate_value(field: &Field, value: &Value) -> Result<(), ValidationError> {
    let path = field.name.clone();
    match field.field_type {
        FieldType::Text => validate_text(field, value, &path),
        FieldType::Number => validate_number(field, value, &path),
        FieldType::Bool => validate_bool(field, value, &path),
        FieldType::Email => validate_email(field, value, &path),
        FieldType::Url => validate_url(field, value, &path),
        FieldType::Date => validate_date(field, value, &path),
        FieldType::Autodate => Ok(()),
        FieldType::Select => validate_select(field, value, &path),
        FieldType::File => validate_file(field, value, &path),
        FieldType::Relation => validate_relation(field, value, &path),
        FieldType::Json => validate_json(field, value, &path),
        FieldType::Editor => validate_editor(field, value, &path),
        FieldType::GeoPoint => validate_geo_point(field, value, &path),
        FieldType::Password => validate_password(field, value, &path),
    }
}

/// Validates the provided record values against the collection fields.
///
/// Unknown keys are ignored (PocketBase allows virtual fields such as
/// `passwordConfirm`), missing keys are treated as zero values for `required`
/// checks (except primary keys, autodate fields and fields with an
/// autogenerate pattern).
pub fn validate_record_values(
    collection: &Collection,
    values: &Map<String, Value>,
) -> Result<(), Vec<ValidationError>> {
    let mut errors = Vec::new();

    for field in &collection.fields {
        match values.get(&field.name) {
            Some(value) => {
                if let Err(error) = validate_value(field, value) {
                    errors.push(error);
                }
            }
            None => {
                let has_autogenerate = field
                    .as_text()
                    .map(|options| !options.autogenerate_pattern.is_empty())
                    .unwrap_or(false)
                    || field
                        .as_text()
                        .map(|options| options.primary_key)
                        .unwrap_or(false);
                let skip = field.field_type == FieldType::Autodate
                    || field.field_type == FieldType::Text && has_autogenerate
                    || matches!(
                        field.field_type,
                        FieldType::File | FieldType::Select | FieldType::Relation
                    ) && field.required != Some(true);
                if !skip && field.required == Some(true) {
                    errors.push(ValidationError::required(field.name.clone()));
                }
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Checks whether a single-column unique field value is already used.
///
/// Returns `true` when the value is free. Multi-valued fields (JSON columns)
/// cannot be checked with a simple equality and yield an
/// [`SchemaError::InvalidFieldType`].
pub fn is_value_unique(
    conn: &Connection,
    collection: &Collection,
    field_name: &str,
    value: &Value,
    exclude_id: Option<&str>,
) -> Result<bool, SchemaError> {
    let field = collection
        .field(field_name)
        .ok_or_else(|| SchemaError::InvalidCollection(format!("unknown field {field_name:?}")))?;
    if field.is_multiple() {
        return Err(SchemaError::InvalidFieldType(format!(
            "field {field_name:?} stores multiple values and cannot be checked for uniqueness"
        )));
    }

    let mut sql = format!(
        "SELECT 1 FROM {} WHERE {} = ?1",
        quote_identifier(&collection.name),
        quote_identifier(field_name)
    );
    if exclude_id.is_some() {
        sql.push_str(" AND id != ?2");
    }
    sql.push_str(" LIMIT 1");

    let mut statement = conn.prepare(&sql)?;
    let exists: Option<i64> = match exclude_id {
        Some(id) => statement
            .query_row(rusqlite::params![json_to_sql_value(value), id], |row| {
                row.get(0)
            })
            .optional()?,
        None => statement
            .query_row(rusqlite::params![json_to_sql_value(value)], |row| {
                row.get(0)
            })
            .optional()?,
    };
    Ok(exists.is_none())
}

/// Validates that a unique field value is not already taken.
pub fn validate_unique_value(
    conn: &Connection,
    collection: &Collection,
    field_name: &str,
    value: &Value,
    exclude_id: Option<&str>,
) -> Result<(), SchemaError> {
    if value.is_null() || value.as_str() == Some("") {
        return Ok(());
    }
    if is_value_unique(conn, collection, field_name, value, exclude_id)? {
        Ok(())
    } else {
        Err(SchemaError::Validation(
            ValidationError::new(ERR_NOT_UNIQUE, "Value must be unique").at(field_name),
        ))
    }
}

/// Checks that all relation ids exist in `relation_table`.
pub fn relation_ids_exist(
    conn: &Connection,
    relation_table: &str,
    ids: &[String],
) -> Result<bool, SchemaError> {
    if ids.is_empty() {
        return Ok(true);
    }
    let placeholders = (1..=ids.len())
        .map(|index| format!("?{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT COUNT(*) FROM {} WHERE id IN ({})",
        quote_identifier(relation_table),
        placeholders
    );
    let params: Vec<&str> = ids.iter().map(String::as_str).collect();
    let count: i64 = conn.query_row(&sql, rusqlite::params_from_iter(params), |row| row.get(0))?;
    Ok(count == ids.len() as i64)
}

fn json_to_sql_value(value: &Value) -> rusqlite::types::Value {
    match value {
        Value::Null => rusqlite::types::Value::Null,
        Value::Bool(value) => rusqlite::types::Value::Integer(i64::from(*value)),
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                rusqlite::types::Value::Integer(value)
            } else if let Some(value) = number.as_f64() {
                rusqlite::types::Value::Real(value)
            } else {
                rusqlite::types::Value::Text(number.to_string())
            }
        }
        Value::String(value) => rusqlite::types::Value::Text(value.clone()),
        other => rusqlite::types::Value::Text(other.to_string()),
    }
}

fn required_error(_field: &Field, path: &str) -> ValidationError {
    ValidationError::required(path.to_owned())
}

fn is_required(field: &Field) -> bool {
    field.required == Some(true)
}

fn string_value<'a>(value: &'a Value, path: &str) -> Result<Option<&'a str>, ValidationError> {
    match value {
        Value::Null => Ok(None),
        Value::String(value) => Ok(Some(value.as_str())),
        _ => Err(
            ValidationError::new(ERR_UNSUPPORTED_VALUE_TYPE, "Unsupported value type.")
                .at(path.to_owned()),
        ),
    }
}

fn string_list(value: &Value) -> Option<Vec<String>> {
    match value {
        Value::Null => Some(Vec::new()),
        Value::String(value) if value.is_empty() => Some(Vec::new()),
        Value::String(value) => Some(vec![value.clone()]),
        Value::Array(items) => {
            let mut result = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(value) => {
                        if !result.contains(value) {
                            result.push(value.clone());
                        }
                    }
                    _ => return None,
                }
            }
            Some(result)
        }
        _ => None,
    }
}

/// Serializes a numeric field limit the way Go's `encoding/json` does: a
/// whole `float64` is emitted as an integer (`0`, `10`), not `0.0`.
fn number_param(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_992.0 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

fn validate_text(field: &Field, value: &Value, path: &str) -> Result<(), ValidationError> {
    let Some(text) = string_value(value, path)? else {
        return Ok(());
    };
    if text.is_empty() {
        return if is_required(field) {
            Err(required_error(field, path))
        } else {
            Ok(())
        };
    }

    let options = field.as_text().unwrap_or_default();
    let length = text.chars().count() as i64;
    if length < options.min {
        return Err(ValidationError::new(
            "validation_min_text_constraint",
            format!("Must be at least {} character(s).", options.min),
        )
        .with_params([("min", json!(options.min))])
        .at(path.to_owned()));
    }
    let max = if options.max > 0 {
        options.max
    } else {
        crate::field::DEFAULT_TEXT_FIELD_MAX
    };
    if length > max {
        return Err(ValidationError::new(
            "validation_max_text_constraint",
            format!("Must be no more than {max} character(s)."),
        )
        .with_params([("max", json!(max))])
        .at(path.to_owned()));
    }
    if !options.pattern.is_empty() {
        let matches = regex::Regex::new(&options.pattern)
            .map(|regex| regex.is_match(text))
            .unwrap_or(true);
        if !matches {
            return Err(
                ValidationError::new("validation_invalid_format", "Invalid value format.")
                    .at(path.to_owned()),
            );
        }
    }
    Ok(())
}

fn validate_number(field: &Field, value: &Value, path: &str) -> Result<(), ValidationError> {
    let number = match value {
        Value::Null => {
            return if is_required(field) {
                Err(required_error(field, path))
            } else {
                Ok(())
            };
        }
        Value::Number(number) => number.as_f64().unwrap_or(f64::NAN),
        Value::String(raw) => raw.parse::<f64>().map_err(|_| {
            ValidationError::new(
                "validation_not_a_number",
                "The submitted number is not properly formatted",
            )
            .at(path.to_owned())
        })?,
        _ => {
            return Err(ValidationError::new(
                ERR_UNSUPPORTED_VALUE_TYPE,
                "Unsupported value type.",
            )
            .at(path.to_owned()));
        }
    };

    if !number.is_finite() {
        return Err(ValidationError::new(
            "validation_not_a_number",
            "The submitted number is not properly formatted",
        )
        .at(path.to_owned()));
    }
    if number == 0.0 {
        return if is_required(field) {
            Err(required_error(field, path))
        } else {
            Ok(())
        };
    }

    let options = field.as_number().unwrap_or_default();
    if options.only_int && number != number.trunc() {
        return Err(ValidationError::new(
            "validation_only_int_constraint",
            "Decimal numbers are not allowed",
        )
        .at(path.to_owned()));
    }
    if let Some(min) = options.min
        && number < min
    {
        return Err(ValidationError::new(
            "validation_min_number_constraint",
            format!("Must be greater or equal than {min}"),
        )
        .with_params([("min", number_param(min))])
        .at(path.to_owned()));
    }
    if let Some(max) = options.max
        && number > max
    {
        return Err(ValidationError::new(
            "validation_max_number_constraint",
            format!("Must be less or equal than {max}"),
        )
        .with_params([("max", number_param(max))])
        .at(path.to_owned()));
    }
    Ok(())
}

fn validate_bool(field: &Field, value: &Value, path: &str) -> Result<(), ValidationError> {
    match value {
        Value::Null if is_required(field) => Err(required_error(field, path)),
        Value::Null => Ok(()),
        Value::Bool(value) => {
            if is_required(field) && !value {
                Err(required_error(field, path))
            } else {
                Ok(())
            }
        }
        _ => Err(
            ValidationError::new(ERR_UNSUPPORTED_VALUE_TYPE, "Unsupported value type.")
                .at(path.to_owned()),
        ),
    }
}

fn validate_email(field: &Field, value: &Value, path: &str) -> Result<(), ValidationError> {
    let Some(email) = string_value(value, path)? else {
        return Ok(());
    };
    if email.is_empty() {
        return if is_required(field) {
            Err(required_error(field, path))
        } else {
            Ok(())
        };
    }

    let Some((local, domain)) = email.split_once('@') else {
        return Err(
            ValidationError::new("validation_is_email", "must be a valid email address")
                .at(path.to_owned()),
        );
    };
    if local.is_empty() || domain.is_empty() || domain.contains('@') || !domain.contains('.') {
        return Err(
            ValidationError::new("validation_is_email", "must be a valid email address")
                .at(path.to_owned()),
        );
    }

    let options = field.as_email().unwrap_or_default();
    check_domains(
        domain,
        &options.only_domains,
        &options.except_domains,
        "validation_email_domain_not_allowed",
        "Email domain is not allowed",
        path,
    )
}

fn validate_url(field: &Field, value: &Value, path: &str) -> Result<(), ValidationError> {
    let Some(url) = string_value(value, path)? else {
        return Ok(());
    };
    if url.is_empty() {
        return if is_required(field) {
            Err(required_error(field, path))
        } else {
            Ok(())
        };
    }

    let Some((scheme, rest)) = url.split_once("://") else {
        return Err(
            ValidationError::new("validation_invalid_url", "Must be a valid url")
                .at(path.to_owned()),
        );
    };
    if scheme.is_empty() || rest.is_empty() {
        return Err(
            ValidationError::new("validation_invalid_url", "Must be a valid url")
                .at(path.to_owned()),
        );
    }
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if host.is_empty() {
        return Err(
            ValidationError::new("validation_invalid_url", "Must be a valid url")
                .at(path.to_owned()),
        );
    }

    let options = field.as_url().unwrap_or_default();
    let domain = host.rsplit('@').next().unwrap_or(host);
    let domain = domain.split(':').next().unwrap_or(domain);
    check_domains(
        domain,
        &options.only_domains,
        &options.except_domains,
        "validation_url_domain_not_allowed",
        "Url domain is not allowed",
        path,
    )
}

fn check_domains(
    domain: &str,
    only: &Option<Vec<String>>,
    except: &Option<Vec<String>>,
    code: &str,
    message: &str,
    path: &str,
) -> Result<(), ValidationError> {
    let domain = domain.to_ascii_lowercase();
    if let Some(only) = only
        && !only.is_empty()
        && !only.iter().any(|allowed| domain_matches(&domain, allowed))
    {
        return Err(ValidationError::new(code, message).at(path.to_owned()));
    }
    if let Some(except) = except
        && except
            .iter()
            .any(|blocked| domain_matches(&domain, blocked))
    {
        return Err(ValidationError::new(code, message).at(path.to_owned()));
    }
    Ok(())
}

fn domain_matches(domain: &str, candidate: &str) -> bool {
    let candidate = candidate.to_ascii_lowercase();
    domain == candidate || domain.ends_with(&format!(".{candidate}"))
}

fn validate_date(field: &Field, value: &Value, path: &str) -> Result<(), ValidationError> {
    let Some(date) = string_value(value, path)? else {
        return Ok(());
    };
    if date.is_empty() {
        return if is_required(field) {
            Err(required_error(field, path))
        } else {
            Ok(())
        };
    }
    if !crate::util::is_valid_timestamp(date) {
        return Err(
            ValidationError::new("validation_invalid_date", "Invalid date format.")
                .at(path.to_owned()),
        );
    }
    let options = field.as_date().unwrap_or_default();
    // Go validates with `validation.Min/Max(f.Min.Time())`; the threshold is a
    // `time.Time` in both the code/params and the human readable message.
    let value_time = parse_record_datetime(date);
    if let (Some(value_time), true) = (value_time, !options.min.is_empty())
        && let Some(min) = parse_record_datetime(&options.min)
        && value_time < min
    {
        return Err(ValidationError::new(
            "validation_min_greater_equal_than_required",
            format!("Must be no less than {}.", go_time_string(min)),
        )
        .with_params([(
            "threshold",
            json!(min.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)),
        )])
        .at(path.to_owned()));
    }
    if let (Some(value_time), true) = (value_time, !options.max.is_empty())
        && let Some(max) = parse_record_datetime(&options.max)
        && value_time > max
    {
        return Err(ValidationError::new(
            "validation_max_less_equal_than_required",
            format!("Must be no greater than {}.", go_time_string(max)),
        )
        .with_params([(
            "threshold",
            json!(max.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)),
        )])
        .at(path.to_owned()));
    }
    Ok(())
}

/// Parses a stored PocketBase date string (the same layout
/// `types.DefaultDateLayout`, plus RFC3339 for externally created rows).
fn parse_record_datetime(value: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
    if let Ok(parsed) = DateTime::parse_from_rfc3339(value) {
        return Some(parsed.with_timezone(&Utc));
    }
    for format in ["%Y-%m-%d %H:%M:%S%.fZ", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(parsed) = NaiveDateTime::parse_from_str(value, format) {
            return Some(Utc.from_utc_datetime(&parsed));
        }
    }
    None
}

/// `time.Time.String()` for a UTC instant: `2024-06-01 12:00:00 +0000 UTC`
/// (fractional seconds trimmed of trailing zeros).
fn go_time_string(value: chrono::DateTime<chrono::Utc>) -> String {
    let base = value.format("%Y-%m-%d %H:%M:%S").to_string();
    let nanos = value.timestamp_subsec_nanos();
    let fraction = if nanos == 0 {
        String::new()
    } else {
        let digits = format!("{nanos:09}");
        format!(".{}", digits.trim_end_matches('0'))
    };
    format!("{base}{fraction} +0000 UTC")
}

fn validate_select(field: &Field, value: &Value, path: &str) -> Result<(), ValidationError> {
    let Some(mut values) = string_list(value) else {
        return Err(
            ValidationError::new(ERR_UNSUPPORTED_VALUE_TYPE, "Unsupported value type.")
                .at(path.to_owned()),
        );
    };
    let options = field.as_select().unwrap_or_default();
    let multiple = options.max_select > 1;

    if !multiple {
        // PocketBase's select normalization keeps the last selected value.
        if let Some(last) = values.pop() {
            values = vec![last];
        }
    }

    if values.is_empty() {
        return if is_required(field) {
            Err(required_error(field, path))
        } else {
            Ok(())
        };
    }

    let max_select = options.max_select.max(1);
    if values.len() as i64 > max_select {
        return Err(ValidationError::new(
            "validation_too_many_values",
            format!("Select no more than {max_select}"),
        )
        .with_params([("maxSelect", json!(max_select))])
        .at(path.to_owned()));
    }
    for selected in &values {
        if !options.values.contains(selected) {
            return Err(ValidationError::new(
                "validation_invalid_value",
                format!("Invalid value {selected}"),
            )
            .with_params([("value", json!(selected))])
            .at(path.to_owned()));
        }
    }
    Ok(())
}

fn validate_file(field: &Field, value: &Value, path: &str) -> Result<(), ValidationError> {
    let Some(mut files) = string_list(value) else {
        return Err(
            ValidationError::new(ERR_UNSUPPORTED_VALUE_TYPE, "Unsupported value type.")
                .at(path.to_owned()),
        );
    };
    let options = field.as_file().unwrap_or_default();
    if options.max_select <= 1
        && let Some(last) = files.pop()
    {
        files = vec![last];
    }
    if files.is_empty() {
        return if is_required(field) {
            Err(required_error(field, path))
        } else {
            Ok(())
        };
    }
    let max_select = options.max_select.max(1);
    if files.len() as i64 > max_select {
        return Err(ValidationError::new(
            "validation_too_many_files",
            format!("The maximum allowed files is {max_select}."),
        )
        .at(path.to_owned())
        .with_params([("maxSelect", serde_json::json!(max_select))]));
    }
    for file in &files {
        if file.starts_with('.')
            || file.starts_with('/')
            || file.starts_with('\\')
            || file.contains('/')
            || file.contains('\\')
        {
            return Err(
                ValidationError::new("validation_invalid_file", "Invalid new files")
                    .with_params([("invalidFiles", json!([file]))])
                    .at(path.to_owned()),
            );
        }
    }
    Ok(())
}

fn validate_relation(field: &Field, value: &Value, path: &str) -> Result<(), ValidationError> {
    let Some(mut ids) = string_list(value) else {
        return Err(
            ValidationError::new(ERR_UNSUPPORTED_VALUE_TYPE, "Unsupported value type.")
                .at(path.to_owned()),
        );
    };
    let options = field.as_relation().unwrap_or_default();
    if options.max_select <= 1
        && let Some(last) = ids.pop()
    {
        ids = vec![last];
    }
    if ids.is_empty() {
        return if is_required(field) {
            Err(required_error(field, path))
        } else {
            Ok(())
        };
    }
    if options.min_select > 0 && (ids.len() as i64) < options.min_select {
        return Err(ValidationError::new(
            "validation_not_enough_values",
            format!("Select at least {}", options.min_select),
        )
        .with_params([("minSelect", json!(options.min_select))])
        .at(path.to_owned()));
    }
    let max_select = options.max_select.max(1);
    if ids.len() as i64 > max_select {
        return Err(ValidationError::new(
            "validation_too_many_values",
            format!("Select no more than {max_select}"),
        )
        .with_params([("maxSelect", json!(max_select))])
        .at(path.to_owned()));
    }
    Ok(())
}

fn validate_json(field: &Field, value: &Value, path: &str) -> Result<(), ValidationError> {
    let max_size = max_json_size(field);
    let serialized = serde_json::to_string(value).unwrap_or_default();
    if serialized.len() as i64 > max_size {
        return Err(ValidationError::new(
            "validation_json_size_limit",
            format!("The maximum allowed JSON size is {max_size} bytes"),
        )
        .with_params([("maxSize", json!(max_size))])
        .at(path.to_owned()));
    }

    if !is_required(field) {
        return Ok(());
    }
    let empty = match value {
        Value::Null => true,
        Value::String(value) => value.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
        _ => false,
    };
    if empty {
        Err(required_error(field, path))
    } else {
        Ok(())
    }
}

fn validate_editor(field: &Field, value: &Value, path: &str) -> Result<(), ValidationError> {
    let Some(content) = string_value(value, path)? else {
        return Ok(());
    };
    if content.is_empty() {
        return if is_required(field) {
            Err(required_error(field, path))
        } else {
            Ok(())
        };
    }
    let max_size = max_editor_size(field);
    if content.len() as i64 > max_size {
        return Err(ValidationError::new(
            "validation_content_size_limit",
            format!("The maximum allowed content size is {max_size} bytes"),
        )
        .with_params([("maxSize", json!(max_size))])
        .at(path.to_owned()));
    }
    Ok(())
}

fn validate_geo_point(field: &Field, value: &Value, path: &str) -> Result<(), ValidationError> {
    // Requests are normalized to a `{"lon":...,"lat":...}` object before
    // validation (Go's `PrepareValue` always yields a `types.GeoPoint`).
    // A direct `null`/missing member is the zero point, like Go's struct scan;
    // any other non-object is only reachable when the schema helper is called
    // outside the API and keeps the historic "unsupported" error.
    let (lat, lon) = match value {
        Value::Null => (0.0, 0.0),
        Value::Object(map) => (
            map.get("lat").and_then(Value::as_f64).unwrap_or(0.0),
            map.get("lon").and_then(Value::as_f64).unwrap_or(0.0),
        ),
        _ => {
            return Err(ValidationError::new(
                ERR_UNSUPPORTED_VALUE_TYPE,
                "Unsupported value type.",
            )
            .at(path.to_owned()));
        }
    };

    // Go's `GeoPointField.ValidateValue` checks the zero value before the
    // ranges, so `{"lon":0,"lat":0}` on a required field reports
    // `validation_required`, not a range error.
    if lat == 0.0 && lon == 0.0 {
        return if is_required(field) {
            Err(required_error(field, path))
        } else {
            Ok(())
        };
    }
    if !(-90.0..=90.0).contains(&lat) {
        return Err(ValidationError::new(
            "validation_invalid_latitude",
            "Latitude must be between -90 and 90 degrees.",
        )
        .at(path.to_owned()));
    }
    if !(-180.0..=180.0).contains(&lon) {
        return Err(ValidationError::new(
            "validation_invalid_longitude",
            "Longitude must be between -180 and 180 degrees.",
        )
        .at(path.to_owned()));
    }
    Ok(())
}

fn validate_password(field: &Field, value: &Value, path: &str) -> Result<(), ValidationError> {
    let Some(password) = string_value(value, path)? else {
        return Ok(());
    };
    if password.is_empty() {
        return if is_required(field) {
            Err(required_error(field, path))
        } else {
            Ok(())
        };
    }
    // Bcrypt hashes are passed through without plain-text checks.
    if password.starts_with("$2") {
        return Ok(());
    }

    // Go's `PasswordField` hashes the plain value while it is loaded and keeps
    // the bcrypt error (`ErrPasswordTooLong` for >72 bytes) on the field value.
    // `ValidateValue` surfaces that error *before* the rune length checks, and
    // the API normalizes a plain Go error to `validation_invalid_value` /
    // "Invalid value." (`tools/router/error.go`).
    if password.len() > BCRYPT_MAX_PASSWORD_BYTES {
        return Err(
            ValidationError::new("validation_invalid_value", "Invalid value.").at(path.to_owned()),
        );
    }

    let options = field.as_password().unwrap_or_default();
    let length = password.chars().count() as i64;
    if length < options.min {
        return Err(ValidationError::new(
            "validation_min_text_constraint",
            format!("Must be at least {} character(s).", options.min),
        )
        // Go's password field message has a capital first letter and no
        // trailing period; the API envelope sentenizes it, but the request
        // log records the raw text.
        .with_raw_message(format!("Must be at least {} character(s)", options.min))
        .at(path.to_owned()));
    }
    let max = if options.max > 0 {
        options.max
    } else {
        crate::field::DEFAULT_PASSWORD_FIELD_MAX
    };
    if length > max {
        return Err(ValidationError::new(
            "validation_max_text_constraint",
            format!("Must be less than {max} character(s)."),
        )
        .with_raw_message(format!("Must be less than {max} character(s)"))
        .at(path.to_owned()));
    }
    if !options.pattern.is_empty() {
        let matches = regex::Regex::new(&options.pattern)
            .map(|regex| regex.is_match(password))
            .unwrap_or(true);
        if !matches {
            return Err(
                ValidationError::new("validation_invalid_format", "Invalid value format.")
                    .at(path.to_owned()),
            );
        }
    }
    Ok(())
}

impl Collection {
    /// Validates record values against this collection's fields.
    ///
    /// See [`validate_record_values`].
    pub fn validate_record_values(
        &self,
        values: &Map<String, Value>,
    ) -> Result<(), Vec<ValidationError>> {
        validate_record_values(self, values)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::field::Field;
    use serde_json::json;

    #[test]
    fn text_values_respect_min_max_pattern() {
        let field = Field::text("title")
            .with_required(true)
            .with_option("min", json!(3))
            .with_option("max", json!(5))
            .with_option("pattern", json!("^[a-z]+$"));

        assert!(validate_value(&field, &json!("abc")).is_ok());
        assert!(validate_value(&field, &json!("ab")).is_err());
        assert!(validate_value(&field, &json!("abcdef")).is_err());
        assert!(validate_value(&field, &json!("ABC")).is_err());
        assert!(validate_value(&field, &json!("")).is_err());
    }

    #[test]
    fn number_values_respect_limits_and_only_int() {
        let field = Field::number("total")
            .with_required(true)
            .with_option("min", json!(1))
            .with_option("max", json!(10))
            .with_option("onlyInt", json!(true));

        assert!(validate_value(&field, &json!(5)).is_ok());
        assert!(validate_value(&field, &json!(0)).is_err());
        assert!(validate_value(&field, &json!(11)).is_err());
        assert!(validate_value(&field, &json!(2.5)).is_err());
    }

    #[test]
    fn select_values_must_be_in_values() {
        let field = Field::select("tags", ["a", "b", "c"], 2);
        assert!(validate_value(&field, &json!(["a", "b"])).is_ok());
        assert!(validate_value(&field, &json!(["a", "c"])).is_ok());
        assert!(validate_value(&field, &json!(["a", "b", "a"])).is_ok());
        assert!(validate_value(&field, &json!(["a", "b", "c"])).is_err());
        assert!(validate_value(&field, &json!(["a", "z"])).is_err());
    }

    #[test]
    fn relation_values_respect_min_and_max_select() {
        let field = Field::relation("author", "pbc_users", 1);
        assert!(validate_value(&field, &json!("abc")).is_ok());
        let required = Field::relation("author", "pbc_users", 1).with_required(true);
        assert!(validate_value(&required, &json!("")).is_err());
    }

    #[test]
    fn json_values_respect_required_and_size() {
        let field = Field::json("meta")
            .with_required(true)
            .with_option("maxSize", json!(20));
        assert!(validate_value(&field, &json!({"a": 1})).is_ok());
        assert!(validate_value(&field, &json!({})).is_err());
        assert!(validate_value(&field, &json!({"long": "0123456789abcdef"})).is_err());
    }

    #[test]
    fn geo_points_respect_ranges() {
        let field = Field::geo_point("point").with_required(true);
        assert!(validate_value(&field, &json!({"lat": 10, "lon": 20})).is_ok());
        assert!(validate_value(&field, &json!({"lat": 0, "lon": 0})).is_err());
        assert!(validate_value(&field, &json!({"lat": 91, "lon": 0})).is_err());
        assert!(validate_value(&field, &json!({"lat": 0, "lon": 181})).is_err());
    }

    #[test]
    fn file_values_respect_required_and_max_select() {
        let field = Field::file("files", 1024).with_required(true);
        assert!(validate_value(&field, &json!("a.txt")).is_ok());
        assert!(validate_value(&field, &json!("")).is_err());
        assert!(validate_value(&field, &json!("../secret")).is_err());
        assert!(validate_file_size(&field, 1025).is_err());
        assert!(validate_file_size(&field, 1024).is_ok());
    }

    #[test]
    fn email_and_url_values() {
        let email = Field::email("email").with_required(true);
        assert!(validate_value(&email, &json!("a@example.com")).is_ok());
        assert!(validate_value(&email, &json!("not-an-email")).is_err());

        let url = Field::url("homepage");
        assert!(validate_value(&url, &json!("https://example.com/x")).is_ok());
        assert!(validate_value(&url, &json!("not a url")).is_err());
    }

    #[test]
    fn record_values_ignore_unknown_keys() {
        let mut collection = Collection::new_base("posts");
        collection.add_field(Field::text("title").with_required(true));
        let mut values = Map::new();
        values.insert("title".to_owned(), json!("hello"));
        values.insert("unknown".to_owned(), json!(1));
        assert!(validate_record_values(&collection, &values).is_ok());

        values.insert("title".to_owned(), json!(""));
        assert!(validate_record_values(&collection, &values).is_err());
    }
}
