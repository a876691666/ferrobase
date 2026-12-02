//! The authoritative, Rust-native record model.

use std::sync::Arc;

use ferrobase_schema::{Collection, FieldType};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::data::RecordData;
use crate::error::RecordError;
use crate::proxy::TableName;
use crate::value::{
    format_datetime, normalize_string_list, normalize_value, number_value, parse_datetime,
    string_list, value_to_bool, value_to_f64, value_to_i64, value_to_string,
};

/// A pending file upload attached to a record.
///
/// The record model owns the field/name/size/content-type metadata and may
/// carry the raw bytes ([`StagedFile::with_bytes`]); it never interprets them.
/// `RecordService::save` forwards staged files to the shared
/// `ferrobase-files` storage pipeline, which owns validation, MIME detection
/// and storage. The record crate intentionally has no dependency on
/// `ferrobase-files`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StagedFile {
    /// `file` field the upload belongs to.
    pub field: String,
    /// Original (client supplied) file name.
    pub name: String,
    /// Uploaded byte size.
    pub size: u64,
    /// Optional MIME type.
    pub content_type: Option<String>,
    /// Raw upload bytes.
    ///
    /// `RecordService::save` forwards these to the shared storage pipeline; the
    /// record crate itself never interprets them. Kept out of the serialized
    /// metadata form because [`Record::json`] is the record payload, not a
    /// transport for file bodies.
    #[serde(skip)]
    pub bytes: Vec<u8>,
}

impl StagedFile {
    /// Creates a staged file for `field` with the given client file name.
    pub fn new(field: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            name: name.into(),
            ..Self::default()
        }
    }

    /// Sets the uploaded byte size.
    pub fn with_size(mut self, size: u64) -> Self {
        self.size = size;
        self
    }

    /// Sets the MIME type.
    pub fn with_content_type(mut self, content_type: impl Into<String>) -> Self {
        self.content_type = Some(content_type.into());
        self
    }

    /// Attaches the raw upload bytes and keeps `size` consistent.
    #[must_use]
    pub fn with_bytes(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        let bytes = bytes.into();
        self.size = bytes.len() as u64;
        self.bytes = bytes;
        self
    }
}

/// A single PocketBase record.
///
/// The record owns a read-only [`Collection`] (shared through `Arc`), its
/// primary key, the schema-backed field values, custom (unknown) field values,
/// expand data, an original snapshot and the staged-file placeholders.
///
/// # W23 semantics
///
/// This is the Rust-native authoritative record model, **not** a port of Go's
/// reflection-based `core.RecordProxy`:
///
/// - Field names are resolved against [`Collection::field`] at runtime, while
///   accessors stay explicit Rust methods (`get_str`, `set_relation`, ...).
/// - Typed projections build on [`crate::RecordProxy`]; no proc macro is
///   generated yet.
/// - `Record` only owns state. It does not validate, persist, resolve
///   relations, run rules, manage files or publish realtime events. Those
///   steps join the save pipeline later, which is why the crate has no
///   `ferrobase-core`, `ferrobase-files` or `ferrobase-realtime` dependency.
///
/// # Unknown fields
///
/// [`Record::set`] stores fields the collection does not define in the custom
/// map. [`Record::try_set`] and the typed setters reject them with
/// [`RecordError::UnknownField`].
#[derive(Debug, Clone)]
pub struct Record {
    collection: Arc<Collection>,
    id: String,
    data: RecordData,
    custom: RecordData,
    expand: Map<String, Value>,
    original: RecordData,
    original_id: String,
    staged_files: Vec<StagedFile>,
}

impl Record {
    /// Creates an empty record for `collection` without an id.
    ///
    /// Id generation belongs to the create pipeline (PocketBase generates an
    /// id from the `id` field's `autogeneratePattern`); this foundational
    /// model deliberately does not invent one.
    pub fn new(collection: Arc<Collection>) -> Self {
        Self {
            collection,
            id: String::new(),
            data: RecordData::new(),
            custom: RecordData::new(),
            expand: Map::new(),
            original: RecordData::new(),
            original_id: String::new(),
            staged_files: Vec::new(),
        }
    }

    /// Creates an empty record with an explicit primary key.
    pub fn with_id(collection: Arc<Collection>, id: impl Into<String>) -> Self {
        let mut record = Self::new(collection);
        record.id = id.into();
        record
    }

    /// Loads a map of values as an already-persisted record.
    ///
    /// The map may contain `id` and `expand`; every other key follows
    /// [`Record::set`] semantics (unknown fields become custom data). The
    /// resulting state is marked as the original snapshot, so
    /// [`Record::changed_fields`] starts empty.
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::InvalidExpand`] when `expand` is present but is
    /// not a JSON object.
    pub fn from_data(
        collection: Arc<Collection>,
        data: Map<String, Value>,
    ) -> Result<Self, RecordError> {
        let mut record = Self::new(collection);
        record.load(data)?;
        record.mark_original();
        Ok(record)
    }

    /// Loads a JSON object as an already-persisted record.
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::NotAnObject`] for non-object JSON and
    /// [`RecordError::InvalidExpand`] for a malformed `expand` entry.
    pub fn from_json(collection: Arc<Collection>, value: Value) -> Result<Self, RecordError> {
        let Value::Object(data) = value else {
            return Err(RecordError::NotAnObject);
        };
        Self::from_data(collection, data)
    }

    /// Parses and loads a JSON object as an already-persisted record.
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::Json`] for invalid JSON, plus the errors of
    /// [`Record::from_json`].
    pub fn from_json_str(collection: Arc<Collection>, json: &str) -> Result<Self, RecordError> {
        let value: Value = serde_json::from_str(json)?;
        Self::from_json(collection, value)
    }

    /// Loads values into an existing record without touching the original
    /// snapshot.
    ///
    /// Use [`Record::mark_original`] after a successful save to reset the
    /// change tracking.
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::InvalidExpand`] when `expand` is present but is
    /// not a JSON object.
    pub fn load(&mut self, data: Map<String, Value>) -> Result<(), RecordError> {
        for (field, value) in data {
            if field == "expand" {
                let Value::Object(expand) = value else {
                    return Err(RecordError::InvalidExpand);
                };
                self.expand = expand;
                continue;
            }
            self.set(field, value);
        }
        Ok(())
    }

    /// Returns the collection this record belongs to.
    pub fn collection(&self) -> &Collection {
        &self.collection
    }

    /// Returns the shared collection handle, for handing to a related record.
    pub fn collection_arc(&self) -> &Arc<Collection> {
        &self.collection
    }

    /// Returns the primary key (`""` for an unsaved record).
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Replaces the primary key directly.
    pub fn set_id(&mut self, id: impl Into<String>) {
        self.id = id.into();
    }

    /// Returns the schema-backed field data.
    ///
    /// The primary key is **not** part of this map; use [`Record::id`] or
    /// [`Record::json`] instead.
    pub fn data(&self) -> &RecordData {
        &self.data
    }

    /// Returns the custom (unknown) field data.
    pub fn custom(&self) -> &RecordData {
        &self.custom
    }

    /// Returns the currently loaded expand data.
    pub fn expand(&self) -> &Map<String, Value> {
        &self.expand
    }

    /// Returns the value a field resolves to.
    ///
    /// The primary key resolves to its string value, schema fields are coerced
    /// to their field-kind representation, and unknown fields fall back to the
    /// custom map. Missing fields yield [`Value::Null`].
    pub fn get(&self, field: &str) -> Value {
        if field == "id" {
            return Value::String(self.id.clone());
        }
        if let Some(definition) = self.collection.field(field) {
            return match self.data.get(field) {
                Some(value) => normalize_value(definition, value),
                None => Value::Null,
            };
        }
        self.custom.get(field).cloned().unwrap_or(Value::Null)
    }

    /// Returns the stored value of a field without field-kind coercion.
    ///
    /// Unlike [`Record::get`], this returns exactly what is held in the schema
    /// or custom map (or the primary key for `id`). Missing fields yield
    /// [`Value::Null`].
    pub fn get_raw(&self, field: &str) -> Value {
        if field == "id" {
            return Value::String(self.id.clone());
        }
        if let Some(value) = self.data.get(field) {
            return value.clone();
        }
        if let Some(value) = self.custom.get(field) {
            return value.clone();
        }
        Value::Null
    }

    /// Returns a field as a string using Go's `spf13/cast.ToString` rules.
    ///
    /// Missing values and non-scalar values become `""`.
    pub fn get_str(&self, field: &str) -> String {
        value_to_string(&self.get(field))
    }

    /// Returns a field as a bool using Go's `spf13/cast.ToBool` rules.
    pub fn get_bool(&self, field: &str) -> bool {
        value_to_bool(&self.get(field))
    }

    /// Returns a field as an `i64` using Go's `spf13/cast.ToInt64` rules.
    pub fn get_i64(&self, field: &str) -> i64 {
        value_to_i64(&self.get(field))
    }

    /// Returns a field as an `f64` using Go's `spf13/cast.ToFloat64` rules.
    pub fn get_f64(&self, field: &str) -> f64 {
        value_to_f64(&self.get(field))
    }

    /// Returns a date/autodate field as a UTC timestamp.
    ///
    /// Returns `None` when the field is missing or does not contain a valid
    /// PocketBase/RFC 3339 timestamp.
    pub fn get_datetime(&self, field: &str) -> Option<chrono::DateTime<chrono::Utc>> {
        parse_datetime(&self.get_str(field))
    }

    /// Returns a relation field's ids.
    ///
    /// Both the single-value (`"user1"`) and multi-value (`["user1", "user2"]`)
    /// storage forms are accepted; the result is deduplicated and non-empty.
    /// The helper also works for `select` and `file` fields because they share
    /// the same storage shape.
    pub fn get_relation_ids(&self, field: &str) -> Vec<String> {
        string_list(&self.get(field))
    }

    /// Returns a file field's stored file names.
    ///
    /// Both the single-file (`"cover.png"`) and multi-file
    /// (`["a.png", "b.png"]`) storage forms are accepted.
    pub fn get_files(&self, field: &str) -> Vec<String> {
        string_list(&self.get(field))
    }

    /// Sets a field value.
    ///
    /// Known schema fields are coerced to their PocketBase storage form
    /// (relation/select/file single vs. multi, canonical dates, geo points,
    /// numbers, ...). Unknown fields are stored in the custom map without
    /// coercion. This method is total and mirrors Go's `Record.Set`.
    pub fn set(&mut self, field: impl Into<String>, value: impl Into<Value>) {
        let field = field.into();
        let value = value.into();

        if field == "id" {
            self.id = value_to_string(&value);
            return;
        }

        if let Some(definition) = self.collection.field(&field).cloned() {
            let prepared = normalize_value(&definition, &value);
            self.data.as_map_mut().insert(field, prepared);
        } else {
            self.custom.as_map_mut().insert(field, value);
        }
    }

    /// Sets a schema field value, rejecting unknown fields.
    ///
    /// Unlike [`Record::set`], this method never writes to the custom map.
    /// Known fields are coerced exactly like [`Record::set`].
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::UnknownField`] when the collection does not
    /// define `field`.
    pub fn try_set(
        &mut self,
        field: impl Into<String>,
        value: impl Into<Value>,
    ) -> Result<(), RecordError> {
        let field = field.into();
        let value = value.into();

        if field == "id" {
            self.id = value_to_string(&value);
            return Ok(());
        }

        let definition = self.require_field(&field)?;
        let prepared = normalize_value(&definition, &value);
        self.data.as_map_mut().insert(field, prepared);
        Ok(())
    }

    /// Sets a custom (non-schema) field value, returning the previous value.
    ///
    /// This writes directly to the custom map. It does not check whether the
    /// collection also defines the field; `Record::get` prefers schema data.
    pub fn set_custom(
        &mut self,
        field: impl Into<String>,
        value: impl Into<Value>,
    ) -> Option<Value> {
        self.custom.as_map_mut().insert(field.into(), value.into())
    }

    /// Sets one expand entry, returning the previous value.
    pub fn set_expand(
        &mut self,
        field: impl Into<String>,
        value: impl Into<Value>,
    ) -> Option<Value> {
        self.expand.insert(field.into(), value.into())
    }

    /// Sets a `text`/`email`/`url`/`editor`/`password` field (or the id).
    ///
    /// A single-value `select`/`file`/`relation` field and a `date`/`autodate`
    /// field also accept a string. Dates are validated and normalized; an
    /// invalid date returns [`RecordError::InvalidValue`] (unlike the total
    /// [`Record::set`], which stores the zero date).
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::UnknownField`] for unknown fields,
    /// [`RecordError::TypeMismatch`] for an incompatible field kind and
    /// [`RecordError::InvalidValue`] for an unparsable date.
    pub fn set_str(&mut self, field: &str, value: impl Into<String>) -> Result<(), RecordError> {
        let value = value.into();

        if field == "id" {
            self.id = value;
            return Ok(());
        }

        let definition = self.require_field(field)?;
        let prepared = match definition.field_type {
            FieldType::Text
            | FieldType::Email
            | FieldType::Url
            | FieldType::Editor
            | FieldType::Password => Value::String(value),
            FieldType::Date | FieldType::Autodate => {
                if value.is_empty() {
                    Value::String(String::new())
                } else {
                    let parsed =
                        parse_datetime(&value).ok_or_else(|| RecordError::InvalidValue {
                            field: field.to_owned(),
                            message: format!("{value:?} is not a valid date"),
                        })?;
                    Value::String(format_datetime(parsed))
                }
            }
            FieldType::Select | FieldType::File | FieldType::Relation
                if !definition.is_multiple() =>
            {
                normalize_string_list(&definition, vec![value])
            }
            actual => {
                return Err(RecordError::TypeMismatch {
                    field: field.to_owned(),
                    actual,
                    setter: "string",
                });
            }
        };

        self.data.as_map_mut().insert(field.to_owned(), prepared);
        Ok(())
    }

    /// Sets a `bool` field.
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::UnknownField`] for unknown fields and
    /// [`RecordError::TypeMismatch`] when `field` is not a `bool` field.
    pub fn set_bool(&mut self, field: &str, value: bool) -> Result<(), RecordError> {
        let definition = self.require_field(field)?;
        if definition.field_type != FieldType::Bool {
            return Err(RecordError::TypeMismatch {
                field: field.to_owned(),
                actual: definition.field_type,
                setter: "bool",
            });
        }
        self.data
            .as_map_mut()
            .insert(field.to_owned(), Value::Bool(value));
        Ok(())
    }

    /// Sets a `number` field from an integer.
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::UnknownField`] for unknown fields and
    /// [`RecordError::TypeMismatch`] when `field` is not a `number` field.
    pub fn set_i64(&mut self, field: &str, value: i64) -> Result<(), RecordError> {
        let definition = self.require_field(field)?;
        if definition.field_type != FieldType::Number {
            return Err(RecordError::TypeMismatch {
                field: field.to_owned(),
                actual: definition.field_type,
                setter: "i64",
            });
        }
        self.data
            .as_map_mut()
            .insert(field.to_owned(), Value::from(value));
        Ok(())
    }

    /// Sets a `number` field from a float.
    ///
    /// Whole values are stored as JSON integers, matching PocketBase.
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::UnknownField`] for unknown fields,
    /// [`RecordError::TypeMismatch`] when `field` is not a `number` field and
    /// [`RecordError::InvalidValue`] for NaN/infinity.
    pub fn set_f64(&mut self, field: &str, value: f64) -> Result<(), RecordError> {
        let definition = self.require_field(field)?;
        if definition.field_type != FieldType::Number {
            return Err(RecordError::TypeMismatch {
                field: field.to_owned(),
                actual: definition.field_type,
                setter: "f64",
            });
        }
        if !value.is_finite() {
            return Err(RecordError::InvalidValue {
                field: field.to_owned(),
                message: "number must be finite".to_owned(),
            });
        }
        self.data
            .as_map_mut()
            .insert(field.to_owned(), number_value(value));
        Ok(())
    }

    /// Sets a `date`/`autodate` field from a UTC timestamp.
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::UnknownField`] for unknown fields and
    /// [`RecordError::TypeMismatch`] when `field` is not a date field.
    pub fn set_datetime(
        &mut self,
        field: &str,
        value: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), RecordError> {
        let definition = self.require_field(field)?;
        if !matches!(definition.field_type, FieldType::Date | FieldType::Autodate) {
            return Err(RecordError::TypeMismatch {
                field: field.to_owned(),
                actual: definition.field_type,
                setter: "datetime",
            });
        }
        self.data
            .as_map_mut()
            .insert(field.to_owned(), Value::String(format_datetime(value)));
        Ok(())
    }

    /// Sets a `relation` field from record ids.
    ///
    /// A single relation keeps the last id; a multi relation stores a
    /// deduplicated array. The storage shape follows the field's `maxSelect`
    /// option, matching Go's relation `PrepareValue`.
    ///
    /// # Errors
    ///
    /// Returns [`RecordError::UnknownField`] for unknown fields and
    /// [`RecordError::TypeMismatch`] when `field` is not a relation field.
    pub fn set_relation<I, S>(&mut self, field: &str, ids: I) -> Result<(), RecordError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let definition = self.require_field(field)?;
        if definition.field_type != FieldType::Relation {
            return Err(RecordError::TypeMismatch {
                field: field.to_owned(),
                actual: definition.field_type,
                setter: "relation",
            });
        }

        let values: Vec<String> = ids.into_iter().map(Into::into).collect();
        let prepared = normalize_string_list(&definition, values);
        self.data.as_map_mut().insert(field.to_owned(), prepared);
        Ok(())
    }

    /// Returns the original snapshot of the schema-backed field data.
    ///
    /// The snapshot is captured by [`Record::from_data`] /
    /// [`Record::from_json`] and refreshed by [`Record::mark_original`].
    pub fn original(&self) -> &RecordData {
        &self.original
    }

    /// Returns the primary key captured in the original snapshot.
    pub fn original_id(&self) -> &str {
        &self.original_id
    }

    /// Returns the schema fields that differ from the original snapshot.
    ///
    /// `id` is listed first when the primary key changed, followed by changed
    /// collection fields in declaration order. Custom data is not part of the
    /// comparison because it is not persisted by PocketBase by default.
    pub fn changed_fields(&self) -> Vec<String> {
        let mut changed = Vec::new();

        if self.id != self.original_id {
            changed.push("id".to_owned());
        }

        for field in &self.collection.fields {
            if field.name == "id" {
                continue;
            }
            let current = self.data.get(&field.name);
            let original = self.original.get(&field.name);
            if current != original {
                changed.push(field.name.clone());
            }
        }

        changed
    }

    /// Resets the original snapshot to the current state.
    ///
    /// The save pipeline calls this after a successful create/update. Until
    /// then, callers can use it to accept externally persisted state.
    pub fn mark_original(&mut self) {
        self.original = self.data.clone();
        self.original_id = self.id.clone();
    }

    /// Serializes the record to PocketBase's record JSON shape.
    ///
    /// The object contains `id`, the schema-backed values and, when present,
    /// `expand`. Custom data is intentionally excluded, matching PocketBase's
    /// default `WithCustomData(false)`; use [`Record::custom`] to inspect it.
    pub fn json(&self) -> Value {
        let mut map = Map::new();
        map.insert("id".to_owned(), Value::String(self.id.clone()));
        for (field, value) in self.data.as_map() {
            map.insert(field.clone(), value.clone());
        }
        if !self.expand.is_empty() {
            map.insert("expand".to_owned(), Value::Object(self.expand.clone()));
        }
        Value::Object(map)
    }

    /// Builds the full record payload the HTTP API returns.
    ///
    /// Unlike [`Record::json`], which mirrors PocketBase's default
    /// `WithCustomData(false)` serialization, this emits every persisted
    /// value: `id`, the schema-backed `data` map, the `custom` (unknown
    /// column) map and `expand` when non-empty. Unknown columns are preserved
    /// because PocketBase's `SELECT *` row loader keeps them even when the
    /// collection does not define them.
    ///
    /// The API crate calls this at the HTTP boundary after hydrating a stored
    /// row through [`Record::from_data`]; read paths keep returning the same
    /// JSON object they returned before the record model owned hydration.
    pub fn to_api_map(&self) -> Map<String, Value> {
        let mut map = Map::new();
        // Unknown columns first so the model-owned values win if a key ever
        // exists in both maps (the custom map is the fallback for `get`).
        for (field, value) in self.custom.as_map() {
            map.insert(field.clone(), value.clone());
        }
        map.insert("id".to_owned(), Value::String(self.id.clone()));
        for (field, value) in self.data.as_map() {
            map.insert(field.clone(), value.clone());
        }
        if !self.expand.is_empty() {
            map.insert("expand".to_owned(), Value::Object(self.expand.clone()));
        }
        map
    }

    /// Returns the expand value for `field`, normalizing a single object to the
    /// first element of a multiple relation.
    ///
    /// This is a basic lookup over the already-loaded expand map. Resolving
    /// relations and applying view rules is the future expand engine's job.
    pub fn expanded_one(&self, field: &str) -> Option<&Value> {
        match self.expand.get(field)? {
            Value::Array(items) => items.first(),
            value => Some(value),
        }
    }

    /// Returns all expand values for `field`.
    ///
    /// A single expanded object is returned as a one-element slice; a missing
    /// field returns an empty vector.
    pub fn expanded_many(&self, field: &str) -> Vec<&Value> {
        match self.expand.get(field) {
            Some(Value::Array(items)) => items.iter().collect(),
            Some(value) => vec![value],
            None => Vec::new(),
        }
    }

    /// Returns the staged (not yet persisted) files.
    pub fn staged_files(&self) -> &[StagedFile] {
        &self.staged_files
    }

    /// Stages a file upload for the future save pipeline.
    pub fn stage_file(&mut self, file: StagedFile) {
        self.staged_files.push(file);
    }

    /// Takes all staged files, leaving the record without pending uploads.
    pub fn take_staged_files(&mut self) -> Vec<StagedFile> {
        std::mem::take(&mut self.staged_files)
    }

    /// Drops all staged files.
    pub fn clear_staged_files(&mut self) {
        self.staged_files.clear();
    }

    fn require_field(&self, field: &str) -> Result<ferrobase_schema::Field, RecordError> {
        self.collection
            .field(field)
            .cloned()
            .ok_or_else(|| RecordError::UnknownField(field.to_owned()))
    }
}

impl TableName for Record {
    fn table_name(&self) -> &str {
        self.collection.table_name()
    }
}

impl Serialize for Record {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.json().serialize(serializer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::datetime_value;

    #[test]
    fn staged_file_builder_sets_metadata() {
        let file = StagedFile::new("attachments", "cover.png")
            .with_size(42)
            .with_content_type("image/png");
        assert_eq!(file.field, "attachments");
        assert_eq!(file.name, "cover.png");
        assert_eq!(file.size, 42);
        assert_eq!(file.content_type.as_deref(), Some("image/png"));
    }

    #[test]
    fn datetime_helpers_round_trip() {
        let parsed = parse_datetime("2024-06-01T12:34:56+02:00").unwrap();
        assert_eq!(format_datetime(parsed), "2024-06-01 10:34:56.000Z");
        assert!(parse_datetime("not-a-date").is_none());
        assert_eq!(
            datetime_value(&Value::String("2024-06-01 12:34:56Z".to_owned())),
            "2024-06-01 12:34:56.000Z"
        );
    }
}
