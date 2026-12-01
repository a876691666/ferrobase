//! Collection field model covering all 14 PocketBase field types.
//!
//! A PocketBase field is a *flat* JSON object: common keys (`id`, `name`,
//! `type`, `system`, `hidden`, `presentable`, `help`, `required`) plus the
//! type specific options (`min`, `max`, `values`, `maxSelect`, ...). To keep
//! forward compatibility, every unrecognized key is preserved verbatim and
//! round-trips unchanged.

use std::collections::BTreeMap;

use serde::de::{self, Deserialize, Deserializer};
use serde::ser::{Serialize, Serializer};
use serde_json::{Map, Value, json};

use crate::collection::Collection;
use crate::error::{SchemaError, ValidationError};
use crate::field_type::FieldType;
use crate::util::field_id_checksum;

/// Options of a `text` field.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TextOptions {
    /// Minimum required characters (0 = no limit).
    pub min: i64,
    /// Maximum allowed characters (0 = PocketBase default of 5000).
    pub max: i64,
    /// Optional regex pattern the value must match.
    pub pattern: String,
    /// Optional regex pattern used to autogenerate a value.
    pub autogenerate_pattern: String,
    /// Marks the field as the collection primary key.
    pub primary_key: bool,
}

/// Options of a `number` field.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct NumberOptions {
    /// Minimum allowed value (`null` = no limit).
    pub min: Option<f64>,
    /// Maximum allowed value (`null` = no limit).
    pub max: Option<f64>,
    /// Rejects decimal values.
    pub only_int: bool,
}

/// Options of a `bool` field (none besides the common keys).
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct BoolOptions {}

/// Options shared by `email` and `url` fields.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DomainOptions {
    /// Rejected domains.
    pub except_domains: Option<Vec<String>>,
    /// Allowed domains.
    pub only_domains: Option<Vec<String>>,
}

/// Options of a `date` field.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct DateOptions {
    /// Minimum allowed timestamp (empty = no limit).
    pub min: String,
    /// Maximum allowed timestamp (empty = no limit).
    pub max: String,
}

/// Options of an `autodate` field.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AutodateOptions {
    /// Sets the current timestamp on record create.
    pub on_create: bool,
    /// Sets the current timestamp on record update.
    pub on_update: bool,
}

/// Options of a `select` field.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SelectOptions {
    /// Accepted values.
    pub values: Vec<String>,
    /// Maximum number of selected values (`<= 1` means single value).
    pub max_select: i64,
}

/// Options of a `file` field.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FileOptions {
    /// Maximum size of a single file in bytes (0 = 5MB default).
    pub max_size: i64,
    /// Maximum number of files (`<= 1` means single file).
    pub max_select: i64,
    /// Allowed mime types (`null` = any).
    pub mime_types: Option<Vec<String>>,
    /// Supported thumbnail sizes.
    pub thumbs: Option<Vec<String>>,
    /// Requires a file token to access the file.
    pub protected: bool,
}

/// Options of a `relation` field.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RelationOptions {
    /// Id of the referenced collection.
    pub collection_id: String,
    /// Delete the record when all its relations are deleted.
    pub cascade_delete: bool,
    /// Minimum number of references (0 = no limit).
    pub min_select: i64,
    /// Maximum number of references (`<= 1` means single reference).
    pub max_select: i64,
}

/// Options of a `json` field.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct JsonOptions {
    /// Maximum serialized value size in bytes (0 = 1MB default).
    pub max_size: i64,
}

/// Options of an `editor` field.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct EditorOptions {
    /// Maximum value size in bytes (0 = 5MB default).
    pub max_size: i64,
    /// Whether the editor should convert URLs.
    pub convert_urls: bool,
}

/// Options of a `geoPoint` field (none besides the common keys).
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct GeoPointOptions {}

/// Options of a `password` field.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PasswordOptions {
    /// Optional regex pattern the plain password must match.
    pub pattern: String,
    /// Minimum plain password length.
    pub min: i64,
    /// Maximum plain password length (0 = 71).
    pub max: i64,
    /// Bcrypt cost (0 = bcrypt default).
    pub cost: i64,
}

/// Default maximum size of a `json` field value (1MB).
pub const DEFAULT_JSON_FIELD_MAX_SIZE: i64 = 1 << 20;
/// Default maximum size of an `editor` field value (5MB).
pub const DEFAULT_EDITOR_FIELD_MAX_SIZE: i64 = 5 << 20;
/// Default maximum size of a single uploaded file (5MB).
pub const DEFAULT_FILE_FIELD_MAX_SIZE: i64 = 5 << 20;
/// Default maximum size of a `text` field value.
pub const DEFAULT_TEXT_FIELD_MAX: i64 = 5000;
/// PocketBase's default bcrypt max password length.
pub const DEFAULT_PASSWORD_FIELD_MAX: i64 = 71;

/// Go's `maxSafeJSONInt` (`1<<53 - 1`), the upper bound of numeric options.
const MAX_SAFE_JSON_INT: i64 = (1 << 53) - 1;

/// A single collection field.
///
/// The `options` map contains all type specific JSON keys (including unknown
/// future ones, which are preserved). Prefer the typed accessors
/// ([`Field::as_text`], [`Field::as_select`], ...) for reading and the
/// constructors/builders for writing.
#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    /// Stable field id (`<type><crc32(name)>` when auto generated).
    pub id: String,
    /// Column/field name.
    pub name: String,
    /// Field type.
    pub field_type: FieldType,
    /// System fields cannot be renamed or removed.
    pub system: bool,
    /// Hidden fields are excluded from API responses.
    pub hidden: bool,
    /// Hint for the dashboard relation preview label.
    pub presentable: bool,
    /// Optional help text (`None` for `autodate`).
    pub help: Option<String>,
    /// Required flag (`None` for `autodate`).
    pub required: Option<bool>,
    /// Type specific options, preserved verbatim.
    pub options: BTreeMap<String, Value>,
}

impl Field {
    /// Creates a field of `field_type` with PocketBase zero-value options.
    pub fn new(field_type: FieldType, name: impl Into<String>) -> Self {
        Self {
            id: String::new(),
            name: name.into(),
            field_type,
            system: false,
            hidden: false,
            presentable: false,
            help: field_type.has_help().then(String::new),
            required: field_type.has_required().then_some(false),
            options: default_options(field_type),
        }
    }

    /// Creates a `text` field.
    pub fn text(name: impl Into<String>) -> Self {
        Self::new(FieldType::Text, name)
    }

    /// Creates a `number` field.
    pub fn number(name: impl Into<String>) -> Self {
        Self::new(FieldType::Number, name)
    }

    /// Creates a `bool` field.
    pub fn bool(name: impl Into<String>) -> Self {
        Self::new(FieldType::Bool, name)
    }

    /// Creates an `email` field.
    pub fn email(name: impl Into<String>) -> Self {
        Self::new(FieldType::Email, name)
    }

    /// Creates a `url` field.
    pub fn url(name: impl Into<String>) -> Self {
        Self::new(FieldType::Url, name)
    }

    /// Creates a `date` field.
    pub fn date(name: impl Into<String>) -> Self {
        Self::new(FieldType::Date, name)
    }

    /// Creates an `autodate` field (neither `onCreate` nor `onUpdate` set).
    pub fn autodate(name: impl Into<String>) -> Self {
        Self::new(FieldType::Autodate, name)
    }

    /// Creates the typical `created` autodate field (sets on create).
    pub fn autodate_created(name: impl Into<String>) -> Self {
        Self::autodate(name).with_option("onCreate", json!(true))
    }

    /// Creates the typical `updated` autodate field (sets on create and update).
    pub fn autodate_updated(name: impl Into<String>) -> Self {
        Self::autodate(name)
            .with_option("onCreate", json!(true))
            .with_option("onUpdate", json!(true))
    }

    /// Creates a `select` field.
    pub fn select<I, S>(name: impl Into<String>, values: I, max_select: i64) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let values: Vec<Value> = values.into_iter().map(|v| json!(v.into())).collect();
        Self::new(FieldType::Select, name)
            .with_option("values", Value::Array(values))
            .with_option("maxSelect", json!(max_select))
    }

    /// Creates a `file` field.
    pub fn file(name: impl Into<String>, max_size: i64) -> Self {
        Self::new(FieldType::File, name).with_option("maxSize", json!(max_size))
    }

    /// Creates a `relation` field.
    pub fn relation(
        name: impl Into<String>,
        collection_id: impl Into<String>,
        max_select: i64,
    ) -> Self {
        Self::new(FieldType::Relation, name)
            .with_option("collectionId", json!(collection_id.into()))
            .with_option("maxSelect", json!(max_select))
    }

    /// Creates a `json` field.
    pub fn json(name: impl Into<String>) -> Self {
        Self::new(FieldType::Json, name)
    }

    /// Creates an `editor` field.
    pub fn editor(name: impl Into<String>) -> Self {
        Self::new(FieldType::Editor, name)
    }

    /// Creates a `geoPoint` field.
    pub fn geo_point(name: impl Into<String>) -> Self {
        Self::new(FieldType::GeoPoint, name)
    }

    /// Creates a `password` field.
    pub fn password(name: impl Into<String>) -> Self {
        Self::new(FieldType::Password, name)
    }

    /// Sets the field id.
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = id.into();
        self
    }

    /// Marks the field as a system field.
    pub fn with_system(mut self, value: bool) -> Self {
        self.system = value;
        self
    }

    /// Marks the field as hidden.
    pub fn with_hidden(mut self, value: bool) -> Self {
        self.hidden = value;
        self
    }

    /// Sets the `presentable` flag.
    pub fn with_presentable(mut self, value: bool) -> Self {
        self.presentable = value;
        self
    }

    /// Sets the `required` flag.
    pub fn with_required(mut self, value: bool) -> Self {
        if self.field_type.has_required() {
            self.required = Some(value);
        }
        self
    }

    /// Sets the help text.
    pub fn with_help(mut self, value: impl Into<String>) -> Self {
        if self.field_type.has_help() {
            self.help = Some(value.into());
        }
        self
    }

    /// Sets a type specific option.
    pub fn with_option(mut self, key: impl Into<String>, value: Value) -> Self {
        self.options.insert(key.into(), value);
        self
    }

    /// Sets a type specific option (mutable version of [`Field::with_option`]).
    pub fn set_option(&mut self, key: impl Into<String>, value: Value) {
        self.options.insert(key.into(), value);
    }

    /// Sets several type specific options at once.
    pub fn set_options<T: serde::Serialize>(&mut self, options: &T) -> Result<(), SchemaError> {
        let Value::Object(map) = serde_json::to_value(options)? else {
            return Err(SchemaError::InvalidFieldType(
                "options must serialize to a JSON object".to_owned(),
            ));
        };
        self.options.extend(map);
        Ok(())
    }

    /// Returns a type specific option value.
    pub fn option(&self, key: &str) -> Option<&Value> {
        self.options.get(key)
    }

    /// Returns `true` when the field JSON explicitly carries `unique: true`.
    ///
    /// PocketBase defines uniqueness through the collection `indexes` list;
    /// this flag is accepted for compatibility with clients that send it and
    /// the table sync materializes it as a unique index.
    pub fn is_unique(&self) -> bool {
        self.option("unique")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    /// Returns `true` when the field stores multiple values.
    /// Normalizes a `file` field's `mimeTypes`/`thumbs` options to arrays.
    ///
    /// Go leaves a *loaded* legacy row untouched (nil stays `null` when the
    /// collection is re-serialized to the DB), but every collection saved
    /// through the API ends up with initialized slices, so this runs from
    /// [`crate::Collection::prepare_for_save`].
    pub fn normalize_file_options(&mut self) {
        if self.field_type != FieldType::File {
            return;
        }
        for key in ["mimeTypes", "thumbs"] {
            let is_array = self.options.get(key).is_some_and(Value::is_array);
            if !is_array {
                self.options
                    .insert(key.to_owned(), Value::Array(Vec::new()));
            }
        }
    }

    /// Normalizes `date` field `min`/`max` options like Go's
    /// `types.DateTime` decoder: recognized layouts become the canonical
    /// `YYYY-MM-DD HH:MM:SS.sssZ` form and unparseable values become empty.
    pub fn normalize_date_options(&mut self) {
        if self.field_type != FieldType::Date {
            return;
        }
        for key in ["min", "max"] {
            let Some(raw) = self.option(key).and_then(Value::as_str) else {
                continue;
            };
            let normalized = if raw.is_empty() {
                String::new()
            } else {
                crate::util::parse_datetime(raw)
                    .map(crate::util::format_datetime)
                    .unwrap_or_default()
            };
            self.options
                .insert(key.to_owned(), Value::String(normalized));
        }
    }

    pub fn is_multiple(&self) -> bool {
        let max_select = match self.field_type {
            FieldType::Select => self.as_select().map(|o| o.max_select),
            FieldType::File => self.as_file().map(|o| o.max_select),
            FieldType::Relation => self.as_relation().map(|o| o.max_select),
            _ => return false,
        };
        max_select.map(|m| m > 1).unwrap_or(false)
    }

    fn typed<T: serde::de::DeserializeOwned>(&self) -> Result<T, SchemaError> {
        // `encoding/json` decodes an explicit `null` into the Go zero value, so
        // the typed accessors ignore null options (the raw map still keeps them
        // for a lossless DB round-trip).
        let mut map = Map::new();
        for (key, value) in &self.options {
            if value.is_null() {
                continue;
            }
            let mut value = value.clone();
            crate::util::normalize_integral_numbers(&mut value);
            map.insert(key.clone(), value);
        }
        serde_json::from_value(Value::Object(map)).map_err(SchemaError::Json)
    }

    fn ensure_type(&self, expected: FieldType) -> Result<(), SchemaError> {
        if self.field_type == expected {
            Ok(())
        } else {
            Err(SchemaError::InvalidFieldType(format!(
                "expected a {} field, got {}",
                expected, self.field_type
            )))
        }
    }

    /// Returns the parsed `text` options.
    pub fn as_text(&self) -> Result<TextOptions, SchemaError> {
        self.ensure_type(FieldType::Text)?;
        self.typed()
    }

    /// Returns the parsed `number` options.
    pub fn as_number(&self) -> Result<NumberOptions, SchemaError> {
        self.ensure_type(FieldType::Number)?;
        self.typed()
    }

    /// Returns the parsed `bool` options.
    pub fn as_bool(&self) -> Result<BoolOptions, SchemaError> {
        self.ensure_type(FieldType::Bool)?;
        self.typed()
    }

    /// Returns the parsed `email` options.
    pub fn as_email(&self) -> Result<DomainOptions, SchemaError> {
        self.ensure_type(FieldType::Email)?;
        self.typed()
    }

    /// Returns the parsed `url` options.
    pub fn as_url(&self) -> Result<DomainOptions, SchemaError> {
        self.ensure_type(FieldType::Url)?;
        self.typed()
    }

    /// Returns the parsed `date` options.
    pub fn as_date(&self) -> Result<DateOptions, SchemaError> {
        self.ensure_type(FieldType::Date)?;
        self.typed()
    }

    /// Returns the parsed `autodate` options.
    pub fn as_autodate(&self) -> Result<AutodateOptions, SchemaError> {
        self.ensure_type(FieldType::Autodate)?;
        self.typed()
    }

    /// Returns the parsed `select` options.
    pub fn as_select(&self) -> Result<SelectOptions, SchemaError> {
        self.ensure_type(FieldType::Select)?;
        self.typed()
    }

    /// Returns the parsed `file` options.
    pub fn as_file(&self) -> Result<FileOptions, SchemaError> {
        self.ensure_type(FieldType::File)?;
        self.typed()
    }

    /// Returns the parsed `relation` options.
    pub fn as_relation(&self) -> Result<RelationOptions, SchemaError> {
        self.ensure_type(FieldType::Relation)?;
        self.typed()
    }

    /// Returns the parsed `json` options.
    pub fn as_json(&self) -> Result<JsonOptions, SchemaError> {
        self.ensure_type(FieldType::Json)?;
        self.typed()
    }

    /// Returns the parsed `editor` options.
    pub fn as_editor(&self) -> Result<EditorOptions, SchemaError> {
        self.ensure_type(FieldType::Editor)?;
        self.typed()
    }

    /// Returns the parsed `geoPoint` options.
    pub fn as_geo_point(&self) -> Result<GeoPointOptions, SchemaError> {
        self.ensure_type(FieldType::GeoPoint)?;
        self.typed()
    }

    /// Returns the parsed `password` options.
    pub fn as_password(&self) -> Result<PasswordOptions, SchemaError> {
        self.ensure_type(FieldType::Password)?;
        self.typed()
    }

    /// Returns the SQL column definition used by PocketBase for this field.
    ///
    /// SQLite tables are built strictly from the collection fields, so the
    /// column type of `created`/`updated` is `TEXT DEFAULT '' NOT NULL`
    /// (their "defaults" are applied by the `autodate` field behavior, not by
    /// the DDL).
    pub fn column_type(&self) -> Result<String, SchemaError> {
        let column_type = match self.field_type {
            FieldType::Text => {
                if self.as_text()?.primary_key {
                    "TEXT PRIMARY KEY DEFAULT ('r'||lower(hex(randomblob(7)))) NOT NULL"
                } else {
                    "TEXT DEFAULT '' NOT NULL"
                }
            }
            FieldType::Number => "NUMERIC DEFAULT 0 NOT NULL",
            FieldType::Bool => "BOOLEAN DEFAULT FALSE NOT NULL",
            FieldType::Email
            | FieldType::Url
            | FieldType::Date
            | FieldType::Autodate
            | FieldType::Editor
            | FieldType::Password => "TEXT DEFAULT '' NOT NULL",
            FieldType::Select | FieldType::File | FieldType::Relation => {
                if self.is_multiple() {
                    "JSON DEFAULT '[]' NOT NULL"
                } else {
                    "TEXT DEFAULT '' NOT NULL"
                }
            }
            FieldType::Json => "JSON DEFAULT NULL",
            FieldType::GeoPoint => "JSON DEFAULT '{\"lon\":0,\"lat\":0}' NOT NULL",
        };
        Ok(column_type.to_owned())
    }

    /// Validates the field settings against its parent collection.
    ///
    /// The returned errors have `path` relative to the field (`"name"`,
    /// `"maxSelect"`, ...); [`Collection::validate`] prefixes them with
    /// `fields.<index>.`.
    pub fn validate_settings(&self, collection: &Collection) -> Result<(), Vec<ValidationError>> {
        let mut errors = Vec::new();

        if let Err(err) = validate_field_id(&self.id) {
            errors.push(err.at("id"));
        }
        if let Err(err) = validate_field_name(&self.name) {
            errors.push(err.at("name"));
        }
        if let Some(help) = &self.help
            && !help.is_empty()
            && help.chars().count() > 300
        {
            errors.push(length_out_of_range_error("help", 1, 300));
        }

        match self.field_type {
            FieldType::Text => self.validate_text_settings(collection, &mut errors),
            FieldType::Number => self.validate_number_settings(&mut errors),
            FieldType::Bool | FieldType::GeoPoint => {}
            FieldType::Email | FieldType::Url => self.validate_domain_settings(&mut errors),
            FieldType::Date => self.validate_date_settings(&mut errors),
            FieldType::Autodate => self.validate_autodate_settings(&mut errors),
            FieldType::Select => self.validate_select_settings(&mut errors),
            FieldType::File => self.validate_file_settings(&mut errors),
            FieldType::Relation => self.validate_relation_settings(&mut errors),
            FieldType::Json => {
                self.validate_size_settings("maxSize", MAX_SAFE_JSON_INT, &mut errors)
            }
            FieldType::Editor => {
                self.validate_size_settings("maxSize", MAX_SAFE_JSON_INT, &mut errors)
            }
            FieldType::Password => self.validate_password_settings(&mut errors),
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    fn validate_text_settings(&self, collection: &Collection, errors: &mut Vec<ValidationError>) {
        let Ok(options) = self.as_text() else {
            errors.push(invalid_options_error(self));
            return;
        };

        if options.primary_key {
            if self.name != "id" {
                errors.push(
                    ValidationError::new(
                        "validation_in_invalid",
                        "The primary key must be named \"id\".",
                    )
                    .at("name"),
                );
            }
            if options.pattern.is_empty() {
                errors.push(ValidationError::required("pattern"));
            }
            if self.required != Some(true) {
                errors.push(ValidationError::required("required"));
            }
            if self.hidden {
                errors
                    .push(ValidationError::new("validation_empty", "Must be blank.").at("hidden"));
            }

            let total_primary_keys = collection
                .fields
                .iter()
                .filter(|field| {
                    field.field_type == FieldType::Text
                        && field.as_text().map(|o| o.primary_key).unwrap_or(false)
                })
                .count();
            if total_primary_keys > 1 {
                errors.push(ValidationError::new(
                    "validation_unsupported_composite_pk",
                    "Composite PKs are not supported and the collection must have only 1 PK.",
                ));
            }
        }

        // Go's TextField.ValidateSettings:
        //   validation.Field(&f.Min, validation.Min(0), validation.Max(maxSafeJSONInt))
        //   validation.Field(&f.Max, validation.Min(f.Min), validation.Max(maxSafeJSONInt))
        if options.min < 0 {
            errors.push(min_threshold_error("min", 0));
        } else if options.min > MAX_SAFE_JSON_INT {
            errors.push(max_threshold_error("min", MAX_SAFE_JSON_INT));
        }
        // ozzo's `Min`/`Max` rules ignore empty (zero) values, so the
        // `max >= min` check only applies to a non-zero `max`.
        if options.max != 0 && options.max < options.min {
            errors.push(min_threshold_error("max", options.min));
        } else if options.max > MAX_SAFE_JSON_INT {
            errors.push(max_threshold_error("max", MAX_SAFE_JSON_INT));
        }
        if let Err(err) = validate_regex(&options.pattern) {
            errors.push(err.at("pattern"));
        }
        if let Err(err) = validate_regex(&options.autogenerate_pattern) {
            errors.push(err.at("autogeneratePattern"));
        }
    }

    fn validate_number_settings(&self, errors: &mut Vec<ValidationError>) {
        let Ok(options) = self.as_number() else {
            errors.push(invalid_options_error(self));
            return;
        };
        if let (Some(min), Some(max)) = (options.min, options.max)
            && (!min.is_finite() || !max.is_finite())
        {
            errors.push(
                ValidationError::new("validation_not_a_number", "Invalid number limit.").at("min"),
            );
        } else if let (Some(min), Some(max)) = (options.min, options.max) {
            // Go's custom rule `similar to validation.Min but doesn't ignore
            // zero values`.
            if min > max {
                errors.push(
                    ValidationError::new(
                        "validation_min_number_constraint",
                        format!("Must be greater or equal than {min}."),
                    )
                    // Go marshals the `float64` param through `encoding/json`,
                    // which prints integral values without a fraction.
                    .with_params([("min", go_float_param(min))])
                    .at("max"),
                );
            }
        }
        if options.only_int {
            for (path, value) in [("min", options.min), ("max", options.max)] {
                if let Some(value) = value
                    && value.fract() != 0.0
                {
                    errors.push(
                        ValidationError::new(
                            "validation_only_int_constraint",
                            "Decimal numbers are not allowed.",
                        )
                        .at(path),
                    );
                }
            }
        }
    }

    fn validate_domain_settings(&self, errors: &mut Vec<ValidationError>) {
        let options = if self.field_type == FieldType::Email {
            self.as_email()
        } else {
            self.as_url()
        };
        let Ok(options) = options else {
            errors.push(invalid_options_error(self));
            return;
        };

        let only = options.only_domains.unwrap_or_default();
        let except = options.except_domains.unwrap_or_default();
        // Go: `When(len(OnlyDomains) > 0, Empty).Else(Each(is.Domain))` for
        // `ExceptDomains` and the mirror rule for `OnlyDomains`, so setting
        // both lists reports `validation_empty` on each of them.
        if !only.is_empty() && !except.is_empty() {
            errors.push(
                ValidationError::new("validation_empty", "Must be blank.").at("exceptDomains"),
            );
            errors
                .push(ValidationError::new("validation_empty", "Must be blank.").at("onlyDomains"));
        } else if !only.is_empty() {
            if let Some(index) = only.iter().position(|domain| !is_domain(domain)) {
                errors.push(
                    ValidationError::new("validation_is_domain", "Must be a valid domain.")
                        .at(format!("onlyDomains.{index}")),
                );
            }
        } else if !except.is_empty()
            && let Some(index) = except.iter().position(|domain| !is_domain(domain))
        {
            errors.push(
                ValidationError::new("validation_is_domain", "Must be a valid domain.")
                    .at(format!("exceptDomains.{index}")),
            );
        }
    }

    fn validate_date_settings(&self, errors: &mut Vec<ValidationError>) {
        let Ok(options) = self.as_date() else {
            errors.push(invalid_options_error(self));
            return;
        };
        // Go's `DateField.checkRange` builds the `validation.Date` rule but
        // discards the `.Min()/.Max()` results (value receivers), so the
        // settings never reject an invalid or reversed range. Invalid values
        // are normalized to the zero time by `types.DateTime.UnmarshalJSON`
        // (see `normalize_date_options`).
        let _ = options;
    }

    fn validate_autodate_settings(&self, errors: &mut Vec<ValidationError>) {
        let Ok(options) = self.as_autodate() else {
            errors.push(invalid_options_error(self));
            return;
        };
        if !options.on_create && !options.on_update {
            // Go validates both flags, so the same error is reported under
            // both `onCreate` and `onUpdate`.
            let message = "either onCreate or onUpdate must be enabled";
            errors.push(ValidationError::new("validation_required", message).at("onCreate"));
            errors.push(ValidationError::new("validation_required", message).at("onUpdate"));
        }
    }

    fn validate_select_settings(&self, errors: &mut Vec<ValidationError>) {
        let Ok(options) = self.as_select() else {
            errors.push(invalid_options_error(self));
            return;
        };
        if options.values.is_empty() {
            errors.push(ValidationError::required("values"));
        }
        // Go caps `maxSelect` at the number of values (default 1 when the
        // values list is empty) with `Min(0)`/`Max(max)`.
        let max = if options.values.is_empty() {
            1
        } else {
            options.values.len() as i64
        };
        if options.max_select < 0 {
            errors.push(min_threshold_error("maxSelect", 0));
        } else if options.max_select > max {
            errors.push(max_threshold_error("maxSelect", max));
        }
    }

    fn validate_file_settings(&self, errors: &mut Vec<ValidationError>) {
        let Ok(options) = self.as_file() else {
            errors.push(invalid_options_error(self));
            return;
        };
        if options.max_size < 0 {
            errors.push(min_threshold_error("maxSize", 0));
        } else if options.max_size > MAX_SAFE_JSON_INT {
            errors.push(max_threshold_error("maxSize", MAX_SAFE_JSON_INT));
        }
        if options.max_select < 0 {
            errors.push(min_threshold_error("maxSelect", 0));
        } else if options.max_select > MAX_SAFE_JSON_INT {
            errors.push(max_threshold_error("maxSelect", MAX_SAFE_JSON_INT));
        }
        for (index, thumb) in options.thumbs.unwrap_or_default().iter().enumerate() {
            // Go: `Each(NotIn("0x0", "0x0t", "0x0b", "0x0f"), Match(ThumbSizeRegex))`.
            // `Each` reports the first failing rule per element.
            if is_reserved_thumb(thumb) {
                errors.push(
                    ValidationError::new("validation_not_in_invalid", "Must not be in list.")
                        .at(format!("thumbs.{index}")),
                );
            } else if !is_valid_thumb(thumb) {
                errors.push(
                    ValidationError::new("validation_match_invalid", "Must be in a valid format.")
                        .at(format!("thumbs.{index}")),
                );
            }
        }
    }

    fn validate_relation_settings(&self, errors: &mut Vec<ValidationError>) {
        let Ok(options) = self.as_relation() else {
            errors.push(invalid_options_error(self));
            return;
        };
        if options.collection_id.is_empty() {
            errors.push(ValidationError::required("collectionId"));
        }
        if options.min_select < 0 {
            errors.push(min_threshold_error("minSelect", 0));
        }
        // Go: `validation.Field(&f.MaxSelect, validation.When(f.MinSelect > 0,
        // validation.Required), validation.Min(f.MinSelect))`.
        if options.min_select > 0 && options.max_select == 0 {
            errors.push(ValidationError::required("maxSelect"));
        } else if options.max_select != 0 && options.max_select < options.min_select {
            errors.push(min_threshold_error("maxSelect", options.min_select));
        }
    }

    fn validate_size_settings(&self, key: &str, max: i64, errors: &mut Vec<ValidationError>) {
        let value = self.option(key).and_then(Value::as_i64).unwrap_or(0);
        if value < 0 {
            errors.push(min_threshold_error(key, 0));
        } else if value > max {
            errors.push(max_threshold_error(key, max));
        }
    }

    fn validate_password_settings(&self, errors: &mut Vec<ValidationError>) {
        let Ok(options) = self.as_password() else {
            errors.push(invalid_options_error(self));
            return;
        };
        if options.min < 0 {
            errors.push(min_threshold_error("min", 1));
        } else if options.min > DEFAULT_PASSWORD_FIELD_MAX {
            errors.push(max_threshold_error("min", DEFAULT_PASSWORD_FIELD_MAX));
        }
        if options.max != 0 {
            if options.max < options.min {
                errors.push(min_threshold_error("max", options.min));
            } else if options.max > DEFAULT_PASSWORD_FIELD_MAX {
                errors.push(max_threshold_error("max", DEFAULT_PASSWORD_FIELD_MAX));
            }
        }
        if options.cost != 0 {
            if options.cost < 4 {
                errors.push(min_threshold_error("cost", 4));
            } else if options.cost > 31 {
                errors.push(max_threshold_error("cost", 31));
            }
        }
        if let Err(err) = validate_regex(&options.pattern) {
            errors.push(err.at("pattern"));
        }
    }
}

impl Serialize for Field {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = Map::new();
        map.insert("id".to_owned(), json!(self.id));
        map.insert("name".to_owned(), json!(self.name));
        map.insert("type".to_owned(), json!(self.field_type.as_str()));
        map.insert("system".to_owned(), json!(self.system));
        map.insert("hidden".to_owned(), json!(self.hidden));
        map.insert("presentable".to_owned(), json!(self.presentable));
        if let Some(help) = &self.help {
            map.insert("help".to_owned(), json!(help));
        }
        if let Some(required) = self.required {
            map.insert("required".to_owned(), json!(required));
        }
        for (key, value) in &self.options {
            map.insert(key.clone(), value.clone());
        }
        Value::Object(map).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Field {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let map = Map::<String, Value>::deserialize(deserializer)?;
        Self::from_map(map).map_err(de::Error::custom)
    }
}

impl Field {
    /// Builds a field from its flat JSON object.
    pub fn from_map(map: Map<String, Value>) -> Result<Self, SchemaError> {
        let type_name = map
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| SchemaError::UnknownFieldType(String::new()))?;
        let field_type = FieldType::from_name(&type_name)
            .ok_or_else(|| SchemaError::UnknownFieldType(type_name.clone()))?;

        let mut options = map;
        options.remove("type");
        // Go v0.42 unmarshals each field into its flat type-specific struct, so
        // an unknown key is silently dropped. The pre-0.23 nested `options`
        // object is *not* read any more (it used to hold the settings); it must
        // be discarded as a whole instead of being flattened, otherwise a
        // legacy client would still be able to set `maxSelect`, `maxSize`, ...
        options.remove("options");
        let id = take_string(&mut options, "id");
        let name = take_string(&mut options, "name");
        let system = take_bool(&mut options, "system");
        let hidden = take_bool(&mut options, "hidden");
        let presentable = take_bool(&mut options, "presentable");
        // Go unmarshals each field into a type specific struct, so a `help`
        // or `required` key on a type without the option (the `autodate`
        // field) is silently dropped rather than preserved.
        let help = match options.remove("help") {
            Some(value) if field_type.has_help() => value.as_str().map(str::to_owned),
            _ => field_type.has_help().then(String::new),
        };
        let required = match options.remove("required") {
            Some(value) if field_type.has_required() => value.as_bool(),
            _ => field_type.has_required().then_some(false),
        };

        // Missing type specific options fall back to PocketBase's zero values
        // (the Go field structs are flat with zero-initialized option fields).
        // Options belonging to a different field type are dropped exactly like
        // `encoding/json` drops unknown struct keys. An explicit JSON `null`
        // leaves the Go zero value untouched (see `typed`).
        let mut resolved = default_options(field_type);
        for (key, value) in options {
            if supported_option_key(field_type, &key) {
                resolved.insert(key, value);
            }
        }
        if field_type == FieldType::Autodate {
            // Go's `AutodateField` has no `help`/`required` and ignores any
            // other unknown option key, so they never round-trip.
            resolved.retain(|key, _| matches!(key.as_str(), "onCreate" | "onUpdate"));
        }
        // Go decodes each field into its concrete struct, so option keys of a
        // *different* field type are dropped (e.g. `min`/`max` on `select`,
        // `pattern` on `date`). Genuinely unknown keys stay for forward
        // compatibility.
        let own = default_options(field_type);
        resolved.retain(|key, _| {
            own.contains_key(key) || !CROSS_TYPE_OPTION_KEYS.contains(&key.as_str())
        });
        let help = help.filter(|_| field_type.has_help());
        let required = required.filter(|_| field_type.has_required());

        Ok(Self {
            id,
            name,
            field_type,
            system,
            hidden,
            presentable,
            help,
            required,
            options: resolved,
        })
    }

    /// Generates this field's PocketBase default id when it is empty.
    pub fn ensure_id(&mut self) {
        if self.id.is_empty() {
            self.id = field_id_checksum(self.field_type.as_str(), &self.name);
        }
    }
}

fn take_string(map: &mut Map<String, Value>, key: &str) -> String {
    map.remove(key)
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn take_bool(map: &mut Map<String, Value>, key: &str) -> bool {
    map.remove(key)
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

fn invalid_options_error(field: &Field) -> ValidationError {
    ValidationError::new(
        "validation_invalid_options",
        format!(
            "Invalid options for the {} field \"{}\".",
            field.field_type, field.name
        ),
    )
}

/// PocketBase's `validation.Min(threshold)` error (ozzo-validation
/// `ErrMinGreaterEqualThanRequired`).
pub(crate) fn min_threshold_error(path: &str, threshold: i64) -> ValidationError {
    ValidationError::new(
        "validation_min_greater_equal_than_required",
        format!("Must be no less than {threshold}."),
    )
    .with_params([("threshold", threshold)])
    .at(path)
}

/// PocketBase's `validation.Length(min, max)` error (ozzo-validation
/// `ErrLengthOutOfRange`).
pub(crate) fn length_out_of_range_error(path: &str, min: usize, max: usize) -> ValidationError {
    ValidationError::new(
        "validation_length_out_of_range",
        format!("The length must be between {min} and {max}."),
    )
    .with_params([("max", json!(max)), ("min", json!(min))])
    .at(path)
}

/// JSON number for a Go `float64` param (`3.0` is marshaled as `3`).
fn go_float_param(value: f64) -> Value {
    if value.fract() == 0.0 && value >= i64::MIN as f64 && value < 9_223_372_036_854_775_808.0 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

/// PocketBase's `validation.Max(threshold)` error (ozzo-validation
/// `ErrMaxLessEqualThanRequired`).
pub(crate) fn max_threshold_error(path: &str, threshold: i64) -> ValidationError {
    ValidationError::new(
        "validation_max_less_equal_than_required",
        format!("Must be no greater than {threshold}."),
    )
    .with_params([("threshold", threshold)])
    .at(path)
}

/// Option keys that belong to at least one field type. A known type ignores
/// the keys it doesn't declare (Go's typed structs drop unknown JSON members).
const CROSS_TYPE_OPTION_KEYS: [&str; 21] = [
    "min",
    "max",
    "pattern",
    "autogeneratePattern",
    "primaryKey",
    "onlyInt",
    "exceptDomains",
    "onlyDomains",
    "values",
    "maxSelect",
    "maxSize",
    "mimeTypes",
    "thumbs",
    "protected",
    "collectionId",
    "cascadeDelete",
    "minSelect",
    "convertURLs",
    "cost",
    "onCreate",
    "onUpdate",
];

fn default_options(field_type: FieldType) -> BTreeMap<String, Value> {
    let value = match field_type {
        FieldType::Text => json!({
            "min": 0, "max": 0, "pattern": "", "autogeneratePattern": "", "primaryKey": false
        }),
        FieldType::Number => json!({ "min": null, "max": null, "onlyInt": false }),
        FieldType::Bool | FieldType::GeoPoint => json!({}),
        FieldType::Email | FieldType::Url => json!({
            "exceptDomains": [], "onlyDomains": []
        }),
        FieldType::Date => json!({ "min": "", "max": "" }),
        FieldType::Autodate => json!({ "onCreate": false, "onUpdate": false }),
        FieldType::Select => json!({ "values": [], "maxSelect": 0 }),
        FieldType::File => json!({
            // Go's `FileField` keeps `MimeTypes`/`Thumbs` as non-nil `[]string`
            // slices and always serializes them as `[]`, never `null`.
            "maxSize": 0, "maxSelect": 0, "mimeTypes": [], "thumbs": [], "protected": false
        }),
        FieldType::Relation => json!({
            "collectionId": "", "cascadeDelete": false, "minSelect": 0, "maxSelect": 0
        }),
        FieldType::Json => json!({ "maxSize": 0 }),
        FieldType::Editor => json!({ "maxSize": 0, "convertURLs": false }),
        FieldType::Password => json!({ "pattern": "", "min": 0, "max": 0, "cost": 0 }),
    };

    match value {
        Value::Object(map) => map.into_iter().collect(),
        _ => BTreeMap::new(),
    }
}

/// Returns `true` when the `key` is part of the Go field struct for
/// `field_type`.
///
/// Go's field JSON is bound into a typed struct, so a `pattern` on a `bool`
/// field or a `required` on an `autodate` field is silently ignored. The
/// `unique` key is a Ferrobase extension used to materialize a unique index and
/// is kept for compatibility with existing data directories.
pub fn supported_option_key(field_type: FieldType, key: &str) -> bool {
    key == "unique" || default_options(field_type).contains_key(key)
}

/// Validates a field name the same way PocketBase's
/// `DefaultFieldNameValidationRule` does.
pub fn validate_field_name(name: &str) -> Result<(), ValidationError> {
    const EXCLUDED: [&str; 7] = [
        "null",
        "true",
        "false",
        "_rowid_",
        "collectionId",
        "collectionName",
        "expand",
    ];

    if name.is_empty() {
        return Err(ValidationError::required(""));
    }
    if name.chars().count() > 100 {
        return Err(length_out_of_range_error("", 1, 100));
    }
    if !is_word(name) {
        return Err(ValidationError::new(
            "validation_match_invalid",
            "Must be in a valid format.",
        ));
    }
    if EXCLUDED.contains(&name) {
        return Err(ValidationError::new(
            "validation_not_in_invalid",
            "Must not be in list.",
        ));
    }
    if name.to_lowercase().contains("_via_") {
        return Err(ValidationError::new(
            "validation_found_via",
            "The value cannot contain \"_via_\".",
        ));
    }
    Ok(())
}

/// Validates a field id the same way PocketBase's `DefaultFieldIdValidationRule`
/// does.
pub fn validate_field_id(id: &str) -> Result<(), ValidationError> {
    if id.is_empty() {
        return Err(ValidationError::required(""));
    }
    if id.chars().count() > 100 {
        return Err(length_out_of_range_error("", 1, 100));
    }
    Ok(())
}

/// Validates a collection name the same way PocketBase does.
pub fn validate_collection_name(name: &str) -> Result<(), ValidationError> {
    if name.is_empty() {
        return Err(ValidationError::required(""));
    }
    if name.chars().count() > 255 {
        return Err(length_out_of_range_error("", 1, 255));
    }
    if !is_word(name) {
        return Err(ValidationError::new(
            "validation_match_invalid",
            "Must be in a valid format.",
        ));
    }
    if name.to_lowercase().contains("_via_") {
        return Err(ValidationError::new(
            "validation_found_via",
            "The value cannot contain \"_via_\".",
        ));
    }
    Ok(())
}

/// Returns `true` when every character is ASCII alphanumeric or `_`
/// (Go's `\w`).
pub fn is_word(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn validate_regex(pattern: &str) -> Result<(), ValidationError> {
    if pattern.is_empty() {
        return Ok(());
    }
    regex::Regex::new(pattern).map(|_| ()).map_err(|error| {
        ValidationError::new(
            "validation_invalid_regex",
            format!("Error parsing regexp: {}.", go_regex_error(pattern, &error)),
        )
    })
}

/// Renders a `regex::Error` in Go's `regexp/syntax` wording for the common
/// unclosed group/class cases (Go's `validators.IsRegex` returns the raw
/// `error parsing regexp: ...` text and the API renderer sentenizes it).
fn go_regex_error(pattern: &str, error: &regex::Error) -> String {
    let text = error.to_string();
    if text.contains("unclosed character class")
        && let Some(index) = last_unescaped(pattern, '[')
    {
        return format!("missing closing ]: `{}`", &pattern[index..]);
    }
    if text.contains("unclosed group")
        && let Some(index) = last_unescaped(pattern, '(')
    {
        return format!("missing closing ): `{}`", &pattern[index..]);
    }
    let reason = text
        .lines()
        .last()
        .unwrap_or("invalid expression")
        .trim_start_matches("error: ");
    reason.to_owned()
}

fn last_unescaped(pattern: &str, needle: char) -> Option<usize> {
    let mut escaped = false;
    let mut found = None;
    for (index, ch) in pattern.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else if ch == needle {
            found = Some(index);
        }
    }
    found
}

fn is_domain(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('.')
        && !value.ends_with('.')
        && !value.contains(char::is_whitespace)
        && value.contains('.')
}

/// Go's `validation.NotIn("0x0", "0x0t", "0x0b", "0x0f")` thumb blacklist.
fn is_reserved_thumb(value: &str) -> bool {
    matches!(value, "0x0" | "0x0t" | "0x0b" | "0x0f")
}

fn is_valid_thumb(value: &str) -> bool {
    let Some((width, rest)) = value.split_once('x') else {
        return false;
    };
    let height = if rest.ends_with(['t', 'b', 'f']) {
        &rest[..rest.len() - 1]
    } else {
        rest
    };
    let width_ok = !width.is_empty() && width.bytes().all(|b| b.is_ascii_digit());
    let height_ok = !height.is_empty() && height.bytes().all(|b| b.is_ascii_digit());
    if !width_ok || !height_ok {
        return false;
    }
    let width_zero = width == "0";
    let height_zero = height == "0";
    // at least one dimension must be non-zero ("0x0" is rejected)
    !(width_zero && height_zero)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_field_round_trips_go_json() {
        let raw = json!({
            "autogeneratePattern": "[a-z0-9]{15}",
            "help": "",
            "hidden": false,
            "id": "_pbf_text_id_",
            "max": 15,
            "min": 15,
            "name": "id",
            "pattern": "^[a-z0-9]+$",
            "presentable": false,
            "primaryKey": true,
            "required": true,
            "system": true,
            "type": "text"
        });
        let field: Field = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(field.field_type, FieldType::Text);
        assert!(field.as_text().unwrap().primary_key);
        assert_eq!(serde_json::to_value(&field).unwrap(), raw);
    }

    #[test]
    fn autodate_has_no_help_or_required_keys() {
        let raw = json!({
            "hidden": false,
            "id": "_pbf_autodate_created_",
            "name": "created",
            "onCreate": true,
            "onUpdate": false,
            "presentable": false,
            "system": false,
            "type": "autodate"
        });
        let field: Field = serde_json::from_value(raw.clone()).unwrap();
        assert!(field.help.is_none());
        assert!(field.required.is_none());
        assert_eq!(serde_json::to_value(&field).unwrap(), raw);
    }

    #[test]
    fn options_of_other_field_types_are_dropped_like_go() {
        // Go binds the field JSON into a type specific struct, so a `pattern`
        // on a bool (or any future/unknown key) never reaches the model.
        let raw = json!({
            "type": "text",
            "id": "f1",
            "name": "title",
            "system": false,
            "hidden": false,
            "presentable": false,
            "help": "",
            "required": false,
            "min": 0,
            "max": 0,
            "pattern": "",
            "autogeneratePattern": "",
            "primaryKey": false,
            "futureOption": { "nested": [1, 2, 3] }
        });
        let field: Field = serde_json::from_value(raw).unwrap();
        let value = serde_json::to_value(&field).unwrap();
        assert!(!value.as_object().unwrap().contains_key("futureOption"));

        let bool_raw = json!({
            "type": "bool",
            "id": "f2",
            "name": "flag",
            "system": false,
            "hidden": false,
            "presentable": false,
            "help": "",
            "required": false,
            "pattern": "^x$",
            "min": 1,
            "unique": true
        });
        let boolean: Field = serde_json::from_value(bool_raw).unwrap();
        let value = serde_json::to_value(&boolean).unwrap();
        assert!(!value.as_object().unwrap().contains_key("pattern"));
        assert!(!value.as_object().unwrap().contains_key("min"));
        assert_eq!(value["unique"], json!(true));
    }

    #[test]
    fn legacy_nested_options_are_ignored_like_go_v042() {
        // Pre-0.23 clients submitted the type settings inside an `options`
        // object. Go v0.42 binds the field JSON into its flat struct, where
        // `options` is an unknown key, so the settings fall back to the
        // factory defaults instead of being applied.
        let raw = json!({
            "type": "file",
            "id": "f_legacy_file1",
            "name": "doc",
            "options": { "maxSelect": 1, "maxSize": 20971520 }
        });
        let field: Field = serde_json::from_value(raw).unwrap();
        let value = serde_json::to_value(&field).unwrap();
        assert!(!value.as_object().unwrap().contains_key("options"));
        assert_eq!(value["maxSelect"], json!(0));
        assert_eq!(value["maxSize"], json!(0));

        // A flat key always wins; the ignored nested object cannot override it.
        let flat = json!({
            "type": "file",
            "id": "f_legacy_file2",
            "name": "doc2",
            "maxSelect": 3,
            "options": { "maxSelect": 9 }
        });
        let field: Field = serde_json::from_value(flat).unwrap();
        assert_eq!(serde_json::to_value(&field).unwrap()["maxSelect"], json!(3));
    }

    #[test]
    fn autodate_drops_required_help_and_other_type_options() {
        let raw = json!({
            "type": "autodate",
            "id": "_pbf_autodate_ad_",
            "name": "ad",
            "system": false,
            "hidden": false,
            "presentable": false,
            "required": true,
            "help": "nope",
            "min": 10,
            "max": 20,
            "onCreate": true,
            "onUpdate": false
        });
        let field: Field = serde_json::from_value(raw).unwrap();
        assert!(field.required.is_none());
        assert!(field.help.is_none());
        let value = serde_json::to_value(&field).unwrap();
        assert!(!value.as_object().unwrap().contains_key("min"));
        assert!(!value.as_object().unwrap().contains_key("max"));
        assert!(!value.as_object().unwrap().contains_key("required"));
        assert!(!value.as_object().unwrap().contains_key("help"));
    }

    #[test]
    fn column_types_match_go() {
        assert_eq!(
            Field::text("title").column_type().unwrap(),
            "TEXT DEFAULT '' NOT NULL"
        );
        assert_eq!(
            Field::number("total").column_type().unwrap(),
            "NUMERIC DEFAULT 0 NOT NULL"
        );
        assert_eq!(
            Field::bool("active").column_type().unwrap(),
            "BOOLEAN DEFAULT FALSE NOT NULL"
        );
        assert_eq!(
            Field::json("meta").column_type().unwrap(),
            "JSON DEFAULT NULL"
        );
        assert_eq!(
            Field::geo_point("point").column_type().unwrap(),
            "JSON DEFAULT '{\"lon\":0,\"lat\":0}' NOT NULL"
        );
        assert_eq!(
            Field::select("tags", ["a", "b"], 3).column_type().unwrap(),
            "JSON DEFAULT '[]' NOT NULL"
        );
        assert_eq!(
            Field::select("tag", ["a", "b"], 1).column_type().unwrap(),
            "TEXT DEFAULT '' NOT NULL"
        );
        assert_eq!(
            Field::text("id")
                .with_option("primaryKey", json!(true))
                .column_type()
                .unwrap(),
            "TEXT PRIMARY KEY DEFAULT ('r'||lower(hex(randomblob(7)))) NOT NULL"
        );
    }

    #[test]
    fn field_name_rules() {
        assert!(validate_field_name("title").is_ok());
        assert!(validate_field_name("a_b_1").is_ok());
        assert!(validate_field_name("").is_err());
        assert!(validate_field_name("has space").is_err());
        assert!(validate_field_name("null").is_err());
        assert!(validate_field_name("expand").is_err());
        assert!(validate_field_name("with_via_thing").is_err());
        assert!(validate_field_name(&"a".repeat(101)).is_err());
    }

    #[test]
    fn sparse_field_json_falls_back_to_pocketbase_zero_values() {
        let field: Field =
            serde_json::from_str(r#"{"name":"title","type":"text"}"#).expect("field");
        let value = serde_json::to_value(&field).unwrap();
        assert_eq!(value["min"], 0);
        assert_eq!(value["max"], 0);
        assert_eq!(value["pattern"], "");
        assert_eq!(value["autogeneratePattern"], "");
        assert_eq!(value["primaryKey"], false);
        assert_eq!(value["help"], "");
        assert_eq!(value["required"], false);
    }

    #[test]
    fn settings_validation_catches_common_mistakes() {
        let collection = Collection::new_base("posts");
        let field = Field::select("tags", Vec::<String>::new(), 0);
        let errors = field.validate_settings(&collection).unwrap_err();
        assert!(errors.iter().any(|error| error.path == "values"));

        let relation = Field::relation("author", "", 1);
        let errors = relation.validate_settings(&collection).unwrap_err();
        assert!(errors.iter().any(|error| error.path == "collectionId"));
    }

    #[test]
    fn file_field_options_default_to_empty_arrays_like_go() {
        // Go-observed fixture: a file field created with only `maxSelect`
        // serializes `"mimeTypes":[]` / `"thumbs":[]` in both the API response
        // and the `_collections.fields` row.
        let field: Field =
            serde_json::from_str(r#"{"name":"doc","type":"file","maxSelect":1}"#).expect("field");
        let value = serde_json::to_value(&field).unwrap();
        assert_eq!(value["mimeTypes"], json!([]));
        assert_eq!(value["thumbs"], json!([]));

        // A legacy DB row keeps `null` in memory (so re-serializing it to the
        // DB stays lossless), but API responses and saves normalize it. Go
        // serves `[]` for the same legacy row without rewriting the column.
        let mut field: Field =
            serde_json::from_str(r#"{"name":"f","type":"file","mimeTypes":null,"thumbs":null}"#)
                .expect("field");
        assert_eq!(
            serde_json::to_value(&field).unwrap()["mimeTypes"],
            Value::Null
        );

        field.normalize_file_options();
        let value = serde_json::to_value(&field).unwrap();
        assert_eq!(value["mimeTypes"], json!([]));
        assert_eq!(value["thumbs"], json!([]));
    }

    /// Go validates numeric field options with ozzo-validation's `Min`/`Max`
    /// rules, so a violated bound keeps the `validation_*_than_required` code
    /// and exposes the bound as `params.threshold`.
    #[test]
    fn option_bounds_use_ozzo_min_max_codes() {
        let collection = Collection::new_base("bounds");

        let text = Field::text("body")
            .with_option("min", json!(10))
            .with_option("max", json!(5));
        let errors = text.validate_settings(&collection).unwrap_err();
        let max = errors
            .iter()
            .find(|error| error.path == "max" && error.code.contains("min_greater"))
            .expect("text max < min error");
        assert_eq!(max.code, "validation_min_greater_equal_than_required");
        assert_eq!(max.to_json()["message"], "Must be no less than 10.");
        assert_eq!(max.params["threshold"], json!(10));

        let select = Field::select("status", ["a"], 3);
        let errors = select.validate_settings(&collection).unwrap_err();
        let max_select = errors
            .iter()
            .find(|error| error.path == "maxSelect")
            .expect("select maxSelect error");
        assert_eq!(max_select.code, "validation_max_less_equal_than_required");
        assert_eq!(
            max_select.to_json()["message"],
            "Must be no greater than 1."
        );
        assert_eq!(max_select.params["threshold"], json!(1));

        let file = Field::file("doc", -1);
        let errors = file.validate_settings(&collection).unwrap_err();
        let max_size = errors
            .iter()
            .find(|error| error.path == "maxSize")
            .expect("file maxSize error");
        assert_eq!(max_size.code, "validation_min_greater_equal_than_required");
        assert_eq!(max_size.to_json()["message"], "Must be no less than 0.");
        assert_eq!(max_size.params["threshold"], json!(0));
    }
}
