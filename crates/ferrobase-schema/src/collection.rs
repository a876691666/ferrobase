//! The self-describing `Collection` model.
//!
//! PocketBase stores collections as JSON in the `_collections` table:
//!
//! ```json
//! {
//!   "id": "pbc_1234",
//!   "system": false,
//!   "type": "base",
//!   "name": "posts",
//!   "fields": [ ... ],
//!   "indexes": ["CREATE INDEX ..."],
//!   "listRule": null,
//!   "viewRule": null,
//!   "createRule": null,
//!   "updateRule": null,
//!   "deleteRule": null,
//!   "options": {},
//!   "created": "2024-01-01 00:00:00.000Z",
//!   "updated": "2024-01-01 00:00:00.000Z"
//! }
//! ```
//!
//! The *API* representation differs: type specific options are flattened into
//! the top level (`"authRule"`, `"passwordAuth"`, `"viewQuery"`, ...) and auth
//! secrets are redacted (matching Go's `Collection.MarshalJSON`). Use
//! [`Collection::to_api_value`] for the API shape and
//! [`Collection::to_db_value`] for the `_collections` row shape.

use serde::de::{self, Deserialize, Deserializer};
use serde::ser::{Serialize, Serializer};
use serde_json::{Map, Value, json};

use crate::error::{SchemaError, ValidationError};
use crate::field::{Field, validate_collection_name};
use crate::field_type::FieldType;
use crate::index::{IndexExpr, find_single_column_unique_index};
use crate::options::{AuthOptions, BaseOptions, EmailTemplate, ViewOptions};
use crate::util::{collection_id_checksum, field_id_checksum, is_valid_timestamp, now_timestamp};

/// Default record id pattern (`^[a-z0-9]+$`).
pub const DEFAULT_RECORD_ID_PATTERN: &str = "^[a-z0-9]+$";
/// Default record id autogenerate pattern (`[a-z0-9]{15}`).
pub const DEFAULT_RECORD_ID_AUTOGENERATE_PATTERN: &str = "[a-z0-9]{15}";

const BASE_KEYS: [&str; 14] = [
    "id",
    "system",
    "type",
    "name",
    "fields",
    "indexes",
    "listRule",
    "viewRule",
    "createRule",
    "updateRule",
    "deleteRule",
    "options",
    "created",
    "updated",
];

/// The type of a collection.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CollectionType {
    /// Regular records collection (SQL table).
    Base,
    /// Auth records collection (SQL table plus auth options).
    Auth,
    /// Read-only SQL view.
    View,
    /// Unknown/future type, preserved verbatim. Not syncable.
    Other(String),
}

impl CollectionType {
    /// Returns the PocketBase JSON name.
    pub fn as_str(&self) -> &str {
        match self {
            CollectionType::Base => "base",
            CollectionType::Auth => "auth",
            CollectionType::View => "view",
            CollectionType::Other(name) => name,
        }
    }

    /// Parses a collection type name. An empty name maps to `base` like
    /// PocketBase's new-model defaults.
    pub fn from_name(name: &str) -> Self {
        match name {
            "" | "base" => CollectionType::Base,
            "auth" => CollectionType::Auth,
            "view" => CollectionType::View,
            other => CollectionType::Other(other.to_owned()),
        }
    }

    /// Returns `true` for the three known PocketBase types.
    pub fn is_known(&self) -> bool {
        !matches!(self, CollectionType::Other(_))
    }
}

impl std::fmt::Display for CollectionType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for CollectionType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for CollectionType {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        Ok(Self::from_name(&name))
    }
}

/// Type specific collection options.
// The auth variant is the largest one; boxing it would make the common
// `options.auth_options()` accessors needlessly awkward.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum CollectionOptions {
    /// Options of a base collection.
    Base(BaseOptions),
    /// Options of an auth collection.
    Auth(AuthOptions),
    /// Options of a view collection.
    View(ViewOptions),
    /// Raw options of an unknown collection type.
    Other(Value),
}

impl Default for CollectionOptions {
    fn default() -> Self {
        CollectionOptions::Base(BaseOptions::default())
    }
}

impl CollectionOptions {
    /// Returns the auth options (if this is an auth collection).
    pub fn as_auth(&self) -> Result<&AuthOptions, SchemaError> {
        match self {
            CollectionOptions::Auth(options) => Ok(options),
            _ => Err(SchemaError::InvalidFieldType(
                "collection does not have auth options".to_owned(),
            )),
        }
    }

    /// Returns mutable auth options (if this is an auth collection).
    pub fn as_auth_mut(&mut self) -> Result<&mut AuthOptions, SchemaError> {
        match self {
            CollectionOptions::Auth(options) => Ok(options),
            _ => Err(SchemaError::InvalidFieldType(
                "collection does not have auth options".to_owned(),
            )),
        }
    }

    /// Returns the view options (if this is a view collection).
    pub fn as_view(&self) -> Result<&ViewOptions, SchemaError> {
        match self {
            CollectionOptions::View(options) => Ok(options),
            _ => Err(SchemaError::InvalidFieldType(
                "collection does not have view options".to_owned(),
            )),
        }
    }

    /// Returns mutable view options (if this is a view collection).
    pub fn as_view_mut(&mut self) -> Result<&mut ViewOptions, SchemaError> {
        match self {
            CollectionOptions::View(options) => Ok(options),
            _ => Err(SchemaError::InvalidFieldType(
                "collection does not have view options".to_owned(),
            )),
        }
    }

    /// Returns the base options (if this is a base collection).
    pub fn as_base(&self) -> Result<&BaseOptions, SchemaError> {
        match self {
            CollectionOptions::Base(options) => Ok(options),
            _ => Err(SchemaError::InvalidFieldType(
                "collection does not have base options".to_owned(),
            )),
        }
    }
}

/// A PocketBase collection definition.
#[derive(Debug, Clone, PartialEq)]
pub struct Collection {
    /// Collection id (`pbc_<crc32(type + name)>` by default).
    pub id: String,
    /// System collections cannot be renamed, deleted or have rules changed.
    pub system: bool,
    /// Collection type.
    pub collection_type: CollectionType,
    /// Table/view name.
    pub name: String,
    /// Field definitions.
    pub fields: Vec<Field>,
    /// Raw `CREATE INDEX` expressions.
    pub indexes: Vec<String>,
    /// List API rule.
    pub list_rule: Option<String>,
    /// View API rule.
    pub view_rule: Option<String>,
    /// Create API rule.
    pub create_rule: Option<String>,
    /// Update API rule.
    pub update_rule: Option<String>,
    /// Delete API rule.
    pub delete_rule: Option<String>,
    /// Type specific options.
    pub options: CollectionOptions,
    /// Creation timestamp (`YYYY-MM-DD HH:MM:SS.sssZ`).
    pub created: String,
    /// Last update timestamp.
    pub updated: String,
}

impl Default for Collection {
    fn default() -> Self {
        Self {
            id: String::new(),
            system: false,
            collection_type: CollectionType::Base,
            name: String::new(),
            fields: Vec::new(),
            indexes: Vec::new(),
            list_rule: None,
            view_rule: None,
            create_rule: None,
            update_rule: None,
            delete_rule: None,
            options: CollectionOptions::default(),
            created: String::new(),
            updated: String::new(),
        }
    }
}

impl Collection {
    /// Creates a collection of the given type with PocketBase's defaults.
    pub fn new(collection_type: CollectionType, name: impl Into<String>) -> Self {
        match collection_type {
            CollectionType::Auth => Self::new_auth(name),
            CollectionType::View => Self::new_view(name),
            CollectionType::Base => Self::new_base(name),
            CollectionType::Other(other) => Self {
                collection_type: CollectionType::Other(other),
                name: name.into(),
                options: CollectionOptions::Other(Value::Object(Map::new())),
                ..Self::default()
            },
        }
    }

    /// Creates a new `base` collection with the default `id` field.
    pub fn new_base(name: impl Into<String>) -> Self {
        let mut collection = Self::default();
        collection.name = name.into();
        collection.collection_type = CollectionType::Base;
        collection.id = collection_id_checksum("base", &collection.name);
        collection.ensure_default_fields();
        collection
    }

    /// Creates a new `view` collection (fields are generated from the query by
    /// the collections API / [`crate::sync::materialize_view_fields`]).
    pub fn new_view(name: impl Into<String>) -> Self {
        let mut collection = Self::default();
        collection.name = name.into();
        collection.collection_type = CollectionType::View;
        collection.id = collection_id_checksum("view", &collection.name);
        collection.options = CollectionOptions::View(ViewOptions::default());
        collection
    }

    /// Creates a new `auth` collection with PocketBase's default auth fields,
    /// unique indexes and auth options.
    pub fn new_auth(name: impl Into<String>) -> Self {
        let mut collection = Self::default();
        collection.name = name.into();
        collection.collection_type = CollectionType::Auth;
        collection.id = collection_id_checksum("auth", &collection.name);
        collection.options = CollectionOptions::Auth(AuthOptions::default());
        collection.ensure_default_fields();
        collection
    }

    /// Creates an auth collection whose default index names use `id` rather
    /// than the deterministic checksum of the (empty) collection name.
    ///
    /// The dashboard's `meta/scaffolds` endpoint returns a template auth
    /// collection with an empty name: its `tokenKey`/`email` indexes are named
    /// after a temporary id. PocketBase generates a random temporary id per
    /// scaffold request; using the empty-name checksum here would make every
    /// scaffold share the same index names and the second auth collection
    /// creation would fail with "index already exists".
    pub fn new_auth_with_id(name: impl Into<String>, id: impl Into<String>) -> Self {
        let mut collection = Self::new_auth(name);
        let id = id.into();
        if !id.is_empty() {
            let old_id = std::mem::replace(&mut collection.id, id);
            for index in &mut collection.indexes {
                if index.contains(&old_id) {
                    *index = index.replace(&old_id, &collection.id);
                }
            }
        }
        collection
    }

    /// Returns `true` for a base collection.
    pub fn is_base(&self) -> bool {
        self.collection_type == CollectionType::Base
    }

    /// Returns `true` for an auth collection.
    pub fn is_auth(&self) -> bool {
        self.collection_type == CollectionType::Auth
    }

    /// Returns `true` for a view collection.
    pub fn is_view(&self) -> bool {
        self.collection_type == CollectionType::View
    }

    /// Returns the physical table/view name (the collection name).
    pub fn table_name(&self) -> &str {
        &self.name
    }

    /// Returns the auth options, if this is an auth collection.
    pub fn auth_options(&self) -> Result<&AuthOptions, SchemaError> {
        self.options.as_auth()
    }

    /// Returns mutable auth options, if this is an auth collection.
    pub fn auth_options_mut(&mut self) -> Result<&mut AuthOptions, SchemaError> {
        self.options.as_auth_mut()
    }

    /// Returns the view options, if this is a view collection.
    pub fn view_options(&self) -> Result<&ViewOptions, SchemaError> {
        self.options.as_view()
    }

    /// Returns mutable view options, if this is a view collection.
    pub fn view_options_mut(&mut self) -> Result<&mut ViewOptions, SchemaError> {
        self.options.as_view_mut()
    }

    /// Returns the view query, or an empty string when this is not a view.
    pub fn view_query(&self) -> &str {
        self.options
            .as_view()
            .map(|options| options.view_query.as_str())
            .unwrap_or("")
    }

    /// Returns a field by name.
    pub fn field(&self, name: &str) -> Option<&Field> {
        self.fields.iter().find(|field| field.name == name)
    }

    /// Returns a mutable field by name.
    pub fn field_mut(&mut self, name: &str) -> Option<&mut Field> {
        self.fields.iter_mut().find(|field| field.name == name)
    }

    /// Returns a field by id.
    pub fn field_by_id(&self, id: &str) -> Option<&Field> {
        self.fields.iter().find(|field| field.id == id)
    }

    /// Returns all field names.
    pub fn field_names(&self) -> Vec<&str> {
        self.fields
            .iter()
            .map(|field| field.name.as_str())
            .collect()
    }

    /// Adds (or replaces, by id or name) a field and assigns a PocketBase
    /// default id when it is empty.
    pub fn add_field(&mut self, mut field: Field) {
        if field.id.is_empty() {
            if let Some(existing) = self.field(&field.name) {
                // replace by name, preserving the stable id
                field.id = existing.id.clone();
            } else {
                let base = field_id_checksum(field.field_type.as_str(), &field.name);
                let mut candidate = base.clone();
                for suffix in 2..1000 {
                    if self.field_by_id(&candidate).is_none() {
                        break;
                    }
                    candidate = format!("{base}{suffix}");
                }
                field.id = candidate;
            }
        }

        if let Some(index) = self.fields.iter().position(|f| f.id == field.id) {
            self.fields[index] = field;
            return;
        }
        if let Some(index) = self.fields.iter().position(|f| f.name == field.name) {
            field.id = self.fields[index].id.clone();
            self.fields[index] = field;
            return;
        }
        self.fields.push(field);
    }

    /// Removes a field by name.
    pub fn remove_field(&mut self, name: &str) -> Option<Field> {
        let index = self.fields.iter().position(|field| field.name == name)?;
        Some(self.fields.remove(index))
    }

    /// Removes a field by id.
    pub fn remove_field_by_id(&mut self, id: &str) -> Option<Field> {
        let index = self.fields.iter().position(|field| field.id == id)?;
        Some(self.fields.remove(index))
    }

    /// Adds (or replaces) a `CREATE INDEX` expression, mirroring
    /// `Collection.AddIndex`.
    pub fn add_index(&mut self, name: &str, unique: bool, columns_expr: &str, where_expr: &str) {
        self.remove_index(name);
        let mut expression = String::from("CREATE ");
        if unique {
            expression.push_str("UNIQUE ");
        }
        expression.push_str("INDEX `");
        expression.push_str(name);
        expression.push_str("` ON `");
        expression.push_str(&self.name);
        expression.push_str("` (");
        expression.push_str(columns_expr);
        expression.push(')');
        if !where_expr.is_empty() {
            expression.push_str(" WHERE ");
            expression.push_str(where_expr);
        }
        self.indexes.push(expression);
    }

    /// Removes an index by name (case insensitive).
    pub fn remove_index(&mut self, name: &str) {
        if let Some(index) = self
            .indexes
            .iter()
            .position(|raw| IndexExpr::parse(raw).index_name.eq_ignore_ascii_case(name))
        {
            self.indexes.remove(index);
        }
    }

    /// Returns the single-column unique index covering `column`, if any.
    pub fn unique_index_for(&self, column: &str) -> Option<IndexExpr> {
        find_single_column_unique_index(&self.indexes, column)
    }

    /// Returns the names of all fields covered by a single-column unique index.
    pub fn unique_field_names(&self) -> Vec<String> {
        self.fields
            .iter()
            .filter(|field| self.unique_index_for(&field.name).is_some())
            .map(|field| field.name.clone())
            .collect()
    }

    /// Returns `true` when a **full** (non-partial) single-column unique index
    /// covers `column`.
    ///
    /// A partial unique index only applies to rows matching its `WHERE`
    /// predicate, so PocketBase's effective uniqueness is decided by SQLite
    /// rather than by a pre-insert probe. The record layer uses this helper to
    /// keep its app-level uniqueness probe for full indexes and to defer
    /// partial indexes to the database constraint (whose failure is then
    /// normalized like Go's `NormalizeUniqueIndexError`).
    pub fn has_full_unique_index_for(&self, column: &str) -> bool {
        self.indexes.iter().any(|raw| {
            let index = IndexExpr::parse(raw);
            index.unique
                && index.where_clause.is_empty()
                && index.columns.len() == 1
                && index.columns[0].name.eq_ignore_ascii_case(column)
        })
    }

    /// Applies PocketBase's default system fields for the collection type.
    ///
    /// - `base`: `id`
    /// - `auth`: `id`, `password`, `tokenKey`, `email`, `emailVisibility`,
    ///   `verified` plus the unique `tokenKey`/`email` indexes
    /// - `view`: none (fields are generated from the view query)
    pub fn ensure_default_fields(&mut self) {
        match self.collection_type {
            CollectionType::Base => self.ensure_id_field(),
            CollectionType::Auth => {
                self.ensure_id_field();
                self.ensure_password_field();
                self.ensure_token_key_field();
                self.ensure_email_field();
                self.ensure_email_visibility_field();
                self.ensure_verified_field();
            }
            CollectionType::View | CollectionType::Other(_) => {}
        }
    }

    /// Adds the typical `created`/`updated` autodate fields when missing.
    ///
    /// PocketBase does not inject these implicitly: the dashboard sends them
    /// and the system migrations define them explicitly. This helper is for
    /// programmatic collection creation.
    pub fn ensure_timestamps(&mut self) {
        if self.field("created").is_none() {
            self.add_field(Field::autodate_created("created"));
        }
        if self.field("updated").is_none() {
            self.add_field(Field::autodate_updated("updated"));
        }
    }

    fn ensure_id_field(&mut self) {
        if let Some(field) = self
            .fields
            .iter_mut()
            .find(|field| field.name == "id" && field.field_type == FieldType::Text)
        {
            field.system = true;
            field.required = Some(true);
            field.hidden = false;
            field.presentable = false;
            if let Ok(mut options) = field.as_text() {
                options.primary_key = true;
                if options.pattern.is_empty() {
                    options.pattern = DEFAULT_RECORD_ID_PATTERN.to_owned();
                }
                let _ = field.set_options(&options);
            }
            return;
        }

        let mut field = Field::text("id")
            .with_system(true)
            .with_required(true)
            .with_option("primaryKey", json!(true))
            .with_option("min", json!(15))
            .with_option("max", json!(15))
            .with_option("pattern", json!(DEFAULT_RECORD_ID_PATTERN))
            .with_option(
                "autogeneratePattern",
                json!(DEFAULT_RECORD_ID_AUTOGENERATE_PATTERN),
            );
        field.id = field_id_checksum("text", "id");
        self.fields.insert(0, field);
    }

    fn ensure_password_field(&mut self) {
        if let Some(field) = self
            .fields
            .iter_mut()
            .find(|field| field.name == "password" && field.field_type == FieldType::Password)
        {
            field.system = true;
            field.hidden = true;
            field.required = Some(true);
            return;
        }
        let field = Field::password("password")
            .with_system(true)
            .with_hidden(true)
            .with_required(true)
            .with_option("min", json!(8));
        self.add_field(field);
    }

    fn ensure_token_key_field(&mut self) {
        if let Some(field) = self
            .fields
            .iter_mut()
            .find(|field| field.name == "tokenKey" && field.field_type == FieldType::Text)
        {
            field.system = true;
            field.hidden = true;
            field.required = Some(true);
        } else {
            let field = Field::text("tokenKey")
                .with_system(true)
                .with_hidden(true)
                .with_required(true)
                .with_option("min", json!(30))
                .with_option("max", json!(60))
                .with_option("autogeneratePattern", json!("[a-zA-Z0-9]{50}"));
            self.add_field(field);
        }
        self.ensure_field_unique_index("tokenKey", false);
    }

    fn ensure_email_field(&mut self) {
        if let Some(field) = self
            .fields
            .iter_mut()
            .find(|field| field.name == "email" && field.field_type == FieldType::Email)
        {
            field.system = true;
            field.hidden = false;
        } else {
            let field = Field::email("email").with_system(true).with_required(true);
            self.add_field(field);
        }
        self.ensure_field_unique_index("email", true);
    }

    fn ensure_email_visibility_field(&mut self) {
        if let Some(field) = self
            .fields
            .iter_mut()
            .find(|field| field.name == "emailVisibility" && field.field_type == FieldType::Bool)
        {
            field.system = true;
        } else {
            self.add_field(Field::bool("emailVisibility").with_system(true));
        }
    }

    fn ensure_verified_field(&mut self) {
        if let Some(field) = self
            .fields
            .iter_mut()
            .find(|field| field.name == "verified" && field.field_type == FieldType::Bool)
        {
            field.system = true;
        } else {
            self.add_field(Field::bool("verified").with_system(true));
        }
    }

    fn ensure_field_unique_index(&mut self, field_name: &str, partial: bool) {
        if self.unique_index_for(field_name).is_some() {
            return;
        }
        let index_name = format!("idx_{}_{}", field_name, self.id);
        let index_name = if index_name.len() > 64 {
            index_name[..64].to_owned()
        } else {
            index_name
        };
        let expression = if partial {
            format!(
                "CREATE UNIQUE INDEX `{}` ON `{}` (`{}`) WHERE `{}` != ''",
                index_name, self.name, field_name, field_name
            )
        } else {
            format!(
                "CREATE UNIQUE INDEX `{}` ON `{}` (`{}`)",
                index_name, self.name, field_name
            )
        };
        self.indexes.push(expression);
    }

    /// Assigns PocketBase's generated collection id when it is empty.
    ///
    /// Collisions with existing collection names/ids can be avoided with
    /// [`Collection::assign_generated_id_avoiding`].
    pub fn assign_generated_id(&mut self) {
        if self.id.is_empty() {
            self.id = collection_id_checksum(self.collection_type.as_str(), &self.name);
        }
    }

    /// Assigns a generated collection id that is not contained in
    /// `existing_ids` (PocketBase appends `2`, `3`, ... on collisions).
    pub fn assign_generated_id_avoiding<'a, I>(&mut self, existing_ids: I)
    where
        I: IntoIterator<Item = &'a str>,
    {
        let existing: Vec<&str> = existing_ids.into_iter().collect();
        let base = collection_id_checksum(self.collection_type.as_str(), &self.name);
        let mut candidate = base.clone();
        for suffix in 2..1000 {
            if !existing.contains(&candidate.as_str()) {
                break;
            }
            candidate = format!("{base}{suffix}");
        }
        self.id = candidate;
    }

    /// Fills empty field ids, normalizes index table names and refreshes the
    /// timestamps, mirroring PocketBase's collection save hook.
    pub fn prepare_for_save(&mut self) {
        self.assign_generated_id();
        if self.created.is_empty() {
            self.created = now_timestamp();
        }
        self.updated = now_timestamp();

        // Rebuild the fields list so that every field has a stable id and
        // same-name fields reuse the existing id (Go's `NewFieldsList`).
        let old_fields = std::mem::take(&mut self.fields);
        for mut field in old_fields {
            if field.id.is_empty()
                && let Some(existing) = self.field(&field.name)
            {
                field.id = existing.id.clone();
            }
            // Go serializes a saved file field's `mimeTypes`/`thumbs` as `[]`
            // even when the client posted `null` (observed on the Go oracle).
            field.normalize_file_options();
            field.normalize_date_options();
            self.add_field(field);
        }

        self.ensure_default_fields();

        let field_names: Vec<String> = self.fields.iter().map(|field| field.name.clone()).collect();
        if let CollectionOptions::Auth(options) = &mut self.options {
            unset_missing_oauth2_mapped_fields(&mut options.oauth2, &field_names);
        }

        self.normalize_indexes();
    }

    /// Rewrites every index expression so that it targets the current
    /// collection name.
    pub fn normalize_indexes(&mut self) {
        for raw in &mut self.indexes {
            let mut parsed = IndexExpr::parse(raw);
            if !parsed.is_valid() || parsed.table_name == self.name {
                continue;
            }
            parsed.table_name = self.name.clone();
            let built = parsed.build();
            if !built.is_empty() {
                *raw = built;
            }
        }
    }

    // -----------------------------------------------------------------
    // Validation
    // -----------------------------------------------------------------

    /// Validates the collection using PocketBase's static validation rules.
    ///
    /// Rules that need application/database access (unique names, filter DSL
    /// parsing, relation target existence, view query execution) are left to
    /// the caller; see the crate docs for the gap list.
    pub fn validate(&self) -> Result<(), SchemaError> {
        let errors = self.collect_validation_errors();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(SchemaError::from(errors))
        }
    }

    /// Validates an update against the previously persisted collection,
    /// enforcing the immutability rules PocketBase applies (type, system flag,
    /// system name/fields/rules).
    pub fn validate_update(&self, original: &Collection) -> Result<(), SchemaError> {
        let mut errors = self.collect_validation_errors();

        // Go's `validation.In(base, auth, view)` runs before
        // `ensureNoTypeChange`, so an unknown type reports `in_invalid` only.
        if original.collection_type != self.collection_type && self.collection_type.is_known() {
            errors.push(
                ValidationError::new(
                    "validation_collection_type_change",
                    "Collection type cannot be changed.",
                )
                .at("type"),
            );
        }
        if original.system != self.system {
            errors.push(
                ValidationError::new(
                    "validation_collection_system_flag_change",
                    "System collection state cannot be changed.",
                )
                .at("system"),
            );
        }
        if original.system && original.name != self.name {
            errors.push(
                ValidationError::new(
                    "validation_collection_system_name_change",
                    "System collection name cannot be changed.",
                )
                .at("name"),
            );
        }

        for (index, old_field) in original.fields.iter().enumerate() {
            let new_field = self.field_by_id(&old_field.id);
            if old_field.system {
                match new_field {
                    Some(new_field) if new_field.name == old_field.name => {}
                    _ => {
                        errors.push(
                            ValidationError::new(
                                "validation_system_field_change",
                                "System fields cannot be deleted or renamed.",
                            )
                            .at("fields"),
                        );
                        continue;
                    }
                }
            }
            if let Some(new_field) = new_field
                && new_field.field_type != old_field.field_type
            {
                errors.push(
                    ValidationError::new(
                        "validation_field_type_change",
                        "Field type cannot be changed.",
                    )
                    .at(format!("fields.{index}")),
                );
            }
        }

        if original.system {
            for (name, old_rule, new_rule) in [
                ("listRule", &original.list_rule, &self.list_rule),
                ("viewRule", &original.view_rule, &self.view_rule),
                ("createRule", &original.create_rule, &self.create_rule),
                ("updateRule", &original.update_rule, &self.update_rule),
                ("deleteRule", &original.delete_rule, &self.delete_rule),
            ] {
                if old_rule != new_rule {
                    errors.push(
                        ValidationError::new(
                            "validation_collection_system_rule_change",
                            "System collection API rule cannot be changed.",
                        )
                        .at(name),
                    );
                }
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(SchemaError::from(errors))
        }
    }

    fn collect_validation_errors(&self) -> Vec<ValidationError> {
        let mut errors = Vec::new();

        // id
        if self.id.is_empty() {
            errors.push(ValidationError::required("id"));
        } else {
            if self.id.chars().count() > 100 {
                errors.push(crate::field::length_out_of_range_error("id", 1, 100));
            }
            if !crate::field::is_word(&self.id) {
                errors.push(
                    ValidationError::new("validation_match_invalid", "Must be in a valid format.")
                        .at("id"),
                );
            }
        }

        // type
        if !self.collection_type.is_known() {
            // Go uses `validation.In(base, auth, view)`, whose error code is
            // `validation_in_invalid` and whose message is the generic
            // "must be a valid value".
            errors.push(
                ValidationError::new("validation_in_invalid", "Must be a valid value.").at("type"),
            );
        }

        // name
        if let Err(error) = validate_collection_name(&self.name) {
            errors.push(error.at("name"));
        } else if self.system && self.name.is_empty() {
            errors.push(ValidationError::required("name"));
        }

        // fields
        if self.fields.is_empty() {
            if !self.is_view() {
                errors.push(ValidationError::required("fields"));
            }
        } else {
            // Go validates the `Fields` list in stages and returns the first
            // failing stage, so structural problems (duplicates, PK, reserved
            // auth names) suppress the per-field `ValidateSettings` pass.
            let mut structural_error = false;
            let mut ids = Vec::with_capacity(self.fields.len());
            let mut names: Vec<String> = Vec::with_capacity(self.fields.len());
            for (index, field) in self.fields.iter().enumerate() {
                if ids.contains(&field.id) {
                    structural_error = true;
                    errors.push(
                        ValidationError::new(
                            "validation_duplicated_field_id",
                            format!("Duplicated or invalid field id {:?}", field.id),
                        )
                        .at(format!("fields.{index}.id")),
                    );
                }
                let name_lower = field.name.to_lowercase();
                if names.contains(&name_lower) {
                    structural_error = true;
                    errors.push(
                        ValidationError::new(
                            "validation_duplicated_field_name",
                            format!("Duplicated or invalid field name {}", field.name),
                        )
                        .at(format!("fields.{index}.name")),
                    );
                }
                ids.push(field.id.clone());
                names.push(name_lower);
            }

            // id PK field is required (views get it generated from the query)
            if !self.is_view() {
                let has_id_pk = self.fields.iter().any(|field| {
                    field.name == "id"
                        && field.field_type == FieldType::Text
                        && field
                            .as_text()
                            .map(|options| options.primary_key)
                            .unwrap_or(false)
                });
                if !has_id_pk {
                    structural_error = true;
                    errors.push(
                        ValidationError::new(
                            "validation_missing_primary_key",
                            "Missing or invalid \"id\" PK field.",
                        )
                        .at("fields"),
                    );
                }
            }

            // `checkReservedAuthKeys` runs before `checkFieldValidators`.
            if self.is_auth() {
                for (index, field) in self.fields.iter().enumerate() {
                    if field.name == "passwordConfirm" || field.name == "oldPassword" {
                        structural_error = true;
                        errors.push(
                            ValidationError::new(
                                "validation_reserved_field_name",
                                "The field name is reserved and cannot be used.",
                            )
                            .at(format!("fields.{index}.name")),
                        );
                    }
                }
            }

            if !structural_error {
                for (index, field) in self.fields.iter().enumerate() {
                    if let Err(field_errors) = field.validate_settings(self) {
                        for error in field_errors {
                            let path = if error.path.is_empty() {
                                format!("fields.{index}")
                            } else {
                                format!("fields.{index}.{}", error.path)
                            };
                            errors.push(error.at(path));
                        }
                    }
                }
            }

            if self.is_auth() {
                self.collect_auth_field_errors(&mut errors);
            }
        }

        // indexes
        if self.is_view() && !self.indexes.is_empty() {
            // Go's `checkIndexes` returns this single error immediately, so the
            // per-index parsing/duplicate checks below never run for views.
            errors.push(
                ValidationError::new(
                    "validation_indexes_not_supported",
                    "View collections don't support indexes.",
                )
                .at("indexes"),
            );
        } else {
            self.collect_index_errors(&mut errors);
        }

        // view rules must be null
        if self.is_view() {
            for (name, rule) in [
                ("createRule", &self.create_rule),
                ("updateRule", &self.update_rule),
                ("deleteRule", &self.delete_rule),
            ] {
                if rule.is_some() {
                    errors.push(ValidationError::new("validation_nil", "Must be blank.").at(name));
                }
            }
        }

        // type specific options
        match &self.options {
            CollectionOptions::Auth(options) => {
                options.collect_validation_errors(self, &mut errors)
            }
            CollectionOptions::View(options) => {
                if options.view_query.trim().is_empty() {
                    errors.push(ValidationError::required("options.viewQuery").at("viewQuery"));
                } else if let Err(message) = validate_view_query(&options.view_query) {
                    errors.push(
                        ValidationError::new(
                            "validation_invalid_view_query",
                            format!("Invalid query - {message}"),
                        )
                        .at("viewQuery"),
                    );
                }
            }
            CollectionOptions::Base(_) | CollectionOptions::Other(_) => {}
        }

        // timestamps (loose check: PocketBase parses them as DateTime)
        for (name, value) in [("created", &self.created), ("updated", &self.updated)] {
            if !value.is_empty() && !is_valid_timestamp(value) {
                errors.push(
                    ValidationError::new("validation_invalid_date", "Invalid date format.")
                        .at(name),
                );
            }
        }

        errors
    }

    /// Go's `checkIndexes` parsing/duplicate loop.
    ///
    /// Go returns on the first failing index, so only one `indexes.<i>` error
    /// is ever reported (and views never reach this loop).
    fn collect_index_errors(&self, errors: &mut Vec<ValidationError>) {
        let mut index_names: Vec<String> = Vec::new();
        let mut index_definitions: Vec<String> = Vec::new();
        for (index, raw) in self.indexes.iter().enumerate() {
            let parsed = IndexExpr::parse(raw);
            if !parsed.is_valid() {
                errors.push(
                    ValidationError::new(
                        "validation_invalid_index_expression",
                        "Invalid CREATE INDEX expression.",
                    )
                    .at(format!("indexes.{index}")),
                );
                return;
            }
            let name_lower = parsed.index_name.to_lowercase();
            if index_names.contains(&name_lower) {
                errors.push(
                    ValidationError::new(
                        "validation_duplicated_index_name",
                        "The index name already exists.",
                    )
                    .at(format!("indexes.{index}")),
                );
                return;
            }
            index_names.push(name_lower);

            // Go resets the schema/index/table names before comparing, so two
            // differently named indexes over the same columns (or one whose
            // table name was only partially modified) are duplicates.
            let mut normalized = parsed.clone();
            normalized.schema_name = "validator".to_owned();
            normalized.index_name = "validator".to_owned();
            normalized.table_name = "validator".to_owned();
            let definition = normalized.build();
            if index_definitions.contains(&definition) {
                errors.push(
                    ValidationError::new(
                        "validation_duplicated_index_definition",
                        "The index definition already exists.",
                    )
                    .at(format!("indexes.{index}")),
                );
                return;
            }
            index_definitions.push(definition);
        }
    }

    fn collect_auth_field_errors(&self, errors: &mut Vec<ValidationError>) {
        let required_system_fields: [(&str, FieldType, bool); 5] = [
            ("password", FieldType::Password, true),
            ("tokenKey", FieldType::Text, true),
            ("email", FieldType::Email, false),
            ("emailVisibility", FieldType::Bool, false),
            ("verified", FieldType::Bool, false),
        ];

        for (name, field_type, must_be_hidden) in required_system_fields {
            match self.field(name) {
                Some(field) if field.field_type == field_type => {
                    if !field.system {
                        errors.push(
                            ValidationError::new(
                                "validation_must_be_system",
                                "The field must be marked as \"System\".",
                            )
                            .at(format!("fields.{}", index_of_field(self, name))),
                        );
                    }
                    if must_be_hidden && !field.hidden {
                        errors.push(
                            ValidationError::new(
                                "validation_must_be_system_and_hidden",
                                "The field must be marked as \"System\" and \"Hidden\".",
                            )
                            .at(format!("fields.{}", index_of_field(self, name))),
                        );
                    }
                }
                Some(_) => {
                    errors.push(
                        ValidationError::new(
                            "validation_invalid_field_type",
                            format!("System field {name:?} has an invalid type."),
                        )
                        .at(format!("fields.{}", index_of_field(self, name))),
                    );
                }
                None => {
                    errors.push(
                        ValidationError::new(
                            format!("validation_missing_{name}_field"),
                            format!("System {name:?} field is required."),
                        )
                        .at("fields"),
                    );
                }
            }
        }
    }

    // -----------------------------------------------------------------
    // JSON
    // -----------------------------------------------------------------

    /// Returns the API representation (flattened options, redacted secrets).
    pub fn to_api_value(&self) -> Value {
        let mut map = self.base_json_map();
        match &self.options {
            CollectionOptions::Base(options) => {
                for (key, value) in &options.extra {
                    if is_auth_option_key(key) {
                        continue;
                    }
                    map.insert(key.clone(), value.clone());
                }
            }
            CollectionOptions::Auth(options) => {
                if let Value::Object(flattened) = options.to_api_value() {
                    for (key, value) in flattened {
                        map.insert(key, value);
                    }
                }
            }
            CollectionOptions::View(options) => {
                map.insert("viewQuery".to_owned(), json!(options.view_query));
                for (key, value) in &options.extra {
                    if is_auth_option_key(key) {
                        continue;
                    }
                    map.insert(key.clone(), value.clone());
                }
            }
            CollectionOptions::Other(_) => {}
        }
        let mut value = Value::Object(map);
        // Go serves `[]` for file option arrays even when the stored row (or
        // a legacy data dir) holds `null`.
        normalize_file_field_options(&mut value);
        value
    }

    /// Returns the `_collections` row representation (raw options object,
    /// secrets included).
    pub fn to_db_value(&self) -> Value {
        let mut map = self.base_json_map();
        let options = match &self.options {
            CollectionOptions::Base(options) => serde_json::to_value(options),
            CollectionOptions::Auth(options) => serde_json::to_value(options),
            CollectionOptions::View(options) => serde_json::to_value(options),
            CollectionOptions::Other(raw) => Ok(raw.clone()),
        }
        .unwrap_or(Value::Null);
        map.insert("options".to_owned(), options);
        Value::Object(map)
    }

    fn base_json_map(&self) -> Map<String, Value> {
        let mut map = Map::new();
        map.insert("id".to_owned(), json!(self.id));
        map.insert("system".to_owned(), json!(self.system));
        map.insert("type".to_owned(), json!(self.collection_type.as_str()));
        map.insert("name".to_owned(), json!(self.name));
        map.insert("fields".to_owned(), json!(self.fields));
        map.insert("indexes".to_owned(), json!(self.indexes));
        map.insert("listRule".to_owned(), json!(self.list_rule));
        map.insert("viewRule".to_owned(), json!(self.view_rule));
        map.insert("createRule".to_owned(), json!(self.create_rule));
        map.insert("updateRule".to_owned(), json!(self.update_rule));
        map.insert("deleteRule".to_owned(), json!(self.delete_rule));
        map.insert("created".to_owned(), json!(self.created));
        map.insert("updated".to_owned(), json!(self.updated));
        map
    }
}

/// Returns `true` when `key` is a collection option of `collection_type`.
///
/// `base` collections have no options at all; `view` only has `viewQuery`; an
/// `auth` collection has the flattened `AuthOptions` keys. Unknown collection
/// types keep every key (the model is opaque).
fn collection_option_key(collection_type: &CollectionType, key: &str) -> bool {
    match collection_type {
        CollectionType::Base => false,
        CollectionType::View => key == "viewQuery",
        CollectionType::Auth => is_auth_option_key(key),
        CollectionType::Other(_) => true,
    }
}

/// Auth-only flattened option keys. Go omits them from base/view collection
/// responses; Ferrobase's permissive parser may keep them in `extra`.
fn is_auth_option_key(key: &str) -> bool {
    matches!(
        key,
        "authRule"
            | "manageRule"
            | "authAlert"
            | "authToken"
            | "passwordAuth"
            | "otp"
            | "mfa"
            | "oauth2"
            | "passwordResetToken"
            | "verificationToken"
            | "emailChangeToken"
            | "fileToken"
            | "verificationTemplate"
            | "resetPasswordTemplate"
            | "confirmEmailChangeTemplate"
    )
}

impl Collection {
    /// Parses a collection from its API representation (flattened options).
    pub fn from_api_value(mut value: Value) -> Result<Self, SchemaError> {
        // Go decodes `2.0`/`1e3` into its `int` option fields; normalize the
        // numeric literals before the typed deserialization below.
        crate::util::normalize_integral_numbers(&mut value);
        let Value::Object(map) = value else {
            return Err(SchemaError::InvalidCollection(
                "collection JSON must be an object".to_owned(),
            ));
        };
        Self::from_map(map, true)
    }

    /// Parses a collection from its `_collections` row representation.
    ///
    /// DB rows always carry the complete auth options (including token
    /// secrets), so unlike the API shape they must not be overlaid with the
    /// factory defaults: a row with an intentionally empty option would
    /// otherwise change on every load.
    /// Parses an API payload without overlaying the factory auth defaults.
    ///
    /// `ImportCollections` unmarshals over an existing model, so omitted auth
    /// options stay at their zero values (and fail validation) instead of the
    /// generated `NewAuthCollection` defaults.
    pub fn from_api_value_without_defaults(mut value: Value) -> Result<Self, SchemaError> {
        crate::util::normalize_integral_numbers(&mut value);
        let Value::Object(map) = value else {
            return Err(SchemaError::InvalidCollection(
                "collection JSON must be an object".to_owned(),
            ));
        };
        Self::from_map(map, false)
    }

    pub fn from_db_value(value: Value) -> Result<Self, SchemaError> {
        let Value::Object(map) = value else {
            return Err(SchemaError::InvalidCollection(
                "collection JSON must be an object".to_owned(),
            ));
        };
        Self::from_map(map, false)
    }

    /// Parses a collection from a JSON string (accepts both shapes).
    pub fn from_json(json: &str) -> Result<Self, SchemaError> {
        let value: Value = serde_json::from_str(json)?;
        Self::from_api_value(value)
    }

    /// Serializes the collection to its API JSON string.
    pub fn api_json(&self) -> String {
        self.to_api_value().to_string()
    }

    /// Serializes the collection to its `_collections` JSON string.
    pub fn db_json(&self) -> String {
        self.to_db_value().to_string()
    }

    fn from_map(
        mut map: Map<String, Value>,
        merge_auth_defaults: bool,
    ) -> Result<Self, SchemaError> {
        let type_name = map
            .remove("type")
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_else(|| "base".to_owned());
        let collection_type = CollectionType::from_name(&type_name);

        let id = map
            .remove("id")
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default();
        let name = map
            .remove("name")
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default();
        let system = map
            .remove("system")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let created = map
            .remove("created")
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default();
        let updated = map
            .remove("updated")
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default();

        let list_rule = take_rule(&mut map, "listRule")?;
        let view_rule = take_rule(&mut map, "viewRule")?;
        let create_rule = take_rule(&mut map, "createRule")?;
        let update_rule = take_rule(&mut map, "updateRule")?;
        let delete_rule = take_rule(&mut map, "deleteRule")?;

        // Go's `Collection.UnmarshalJSON` starts a blank/new model from
        // `NewCollection(type, name)`, so an omitted `fields` key keeps the
        // factory scaffold (the base `id` field for base **and unknown**
        // types). An explicitly submitted `null`/`[]` still replaces it.
        let fields_provided = map.contains_key("fields");
        let fields: Vec<Field> = match map.remove("fields") {
            Some(Value::Array(items)) => items
                .into_iter()
                .map(serde_json::from_value)
                .collect::<Result<_, _>>()?,
            Some(Value::Null) | None => Vec::new(),
            Some(other) => {
                return Err(SchemaError::InvalidCollection(format!(
                    "collection fields must be an array, got {other}"
                )));
            }
        };

        let indexes: Vec<String> = match map.remove("indexes") {
            Some(Value::Array(items)) => items
                .into_iter()
                .map(|item| match item {
                    Value::String(value) => Ok(value),
                    other => Err(SchemaError::InvalidCollection(format!(
                        "collection indexes must be strings, got {other}"
                    ))),
                })
                .collect::<Result<_, _>>()?,
            Some(Value::Null) | None => Vec::new(),
            Some(other) => {
                return Err(SchemaError::InvalidCollection(format!(
                    "collection indexes must be an array, got {other}"
                )));
            }
        };

        // Raw options may be an object (API/`:memory:` JSON) or a string
        // (SQLite TEXT column scanned as a string).
        let mut options_map: Map<String, Value> = match map.remove("options") {
            Some(Value::Object(options)) => options,
            Some(Value::String(raw)) => match serde_json::from_str::<Value>(&raw)? {
                Value::Object(options) => options,
                Value::Null => Map::new(),
                _ => Map::new(),
            },
            Some(Value::Null) | None => Map::new(),
            Some(other) => {
                return Err(SchemaError::InvalidCollection(format!(
                    "collection options must be an object, got {other}"
                )));
            }
        };

        // Overlay flattened API keys.
        for (key, value) in map {
            if !BASE_KEYS.contains(&key.as_str()) {
                options_map.insert(key, value);
            }
        }

        // Go binds the payload into a type specific options struct: a
        // `viewQuery` on a base collection, an `authRule` on a view, or any
        // other option that belongs to a different type is silently dropped
        // (and never persisted, because `DBExport` only stores the options of
        // the matching type).
        options_map.retain(|key, _| collection_option_key(&collection_type, key));

        let options = match &collection_type {
            CollectionType::Base => CollectionOptions::Base(
                serde_json::from_value(Value::Object(options_map)).unwrap_or_default(),
            ),
            // PocketBase merges a submitted auth collection onto a factory
            // instance (`NewAuthCollection`), so keys that are absent from the
            // request keep their defaults. That matters most for the five
            // token secrets: the dashboard never receives them (they are
            // redacted from API responses) and therefore never sends them
            // back, while a plain `serde_json::from_value` would replace the
            // generated defaults with empty strings and fail validation with
            // `validation_required` on `options.<token>.secret`.
            CollectionType::Auth if merge_auth_defaults => {
                let defaults = serde_json::to_value(AuthOptions::default())
                    .unwrap_or_else(|_| Value::Object(Map::new()));
                let merged = merge_option_defaults(defaults, Value::Object(options_map));
                CollectionOptions::Auth(serde_json::from_value(merged).unwrap_or_default())
            }
            CollectionType::Auth => {
                // Missing keys keep their zero (Go leftover struct) values.
                let defaults = serde_json::to_value(AuthOptions::zeroed())
                    .unwrap_or_else(|_| Value::Object(Map::new()));
                let merged = merge_option_defaults(defaults, Value::Object(options_map));
                CollectionOptions::Auth(serde_json::from_value(merged).unwrap_or_default())
            }
            CollectionType::View => CollectionOptions::View(
                serde_json::from_value(Value::Object(options_map)).unwrap_or_default(),
            ),
            CollectionType::Other(_) => CollectionOptions::Other(Value::Object(options_map)),
        };

        let mut collection = Self {
            id,
            system,
            collection_type,
            name,
            fields,
            indexes,
            list_rule,
            view_rule,
            create_rule,
            update_rule,
            delete_rule,
            options,
            created,
            updated,
        };
        // Go's `NewCollection` has no case for unknown types and falls back to
        // the base factory (which initializes the `id` field). The auth/view
        // scaffolds are added by `prepare_for_save`/the view derivation.
        if merge_auth_defaults
            && !fields_provided
            && matches!(collection.collection_type, CollectionType::Other(_))
            && collection.fields.is_empty()
        {
            collection.ensure_id_field();
        }
        Ok(collection)
    }
}

impl Serialize for Collection {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_api_value().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Collection {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let map = Map::<String, Value>::deserialize(deserializer)?;
        // Serde is used for both API-shaped fixtures and persisted DB rows;
        // applying the factory defaults here would make a lossless DB row
        // round-trip add random token secrets. The API handlers call
        // `from_api_value` explicitly when they need the overlay.
        Self::from_map(map, false).map_err(de::Error::custom)
    }
}

/// Normalizes `file` field `mimeTypes`/`thumbs` to `[]` in a serialized
/// collection value (Go's API representation never emits `null` there).
fn normalize_file_field_options(value: &mut Value) {
    let Some(fields) = value.get_mut("fields").and_then(Value::as_array_mut) else {
        return;
    };
    for field in fields {
        let Some(object) = field.as_object_mut() else {
            continue;
        };
        if object.get("type").and_then(Value::as_str) != Some("file") {
            continue;
        }
        for key in ["mimeTypes", "thumbs"] {
            let is_array = object.get(key).is_some_and(Value::is_array);
            if !is_array {
                object.insert(key.to_owned(), Value::Array(Vec::new()));
            }
        }
    }
}

fn take_rule(map: &mut Map<String, Value>, key: &str) -> Result<Option<String>, SchemaError> {
    match map.remove(key) {
        Some(Value::Null) | None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(other) => Err(SchemaError::InvalidCollection(format!(
            "collection {key} must be a string or null, got {other}"
        ))),
    }
}

/// Recursively overlays `incoming` on top of `defaults`.
///
/// Used for auth collection options so missing nested keys (notably the
/// redacted token secrets) keep the factory defaults, mirroring Go's
/// unmarshal-a-submitted-collection-onto-`NewAuthCollection` behavior.
fn merge_option_defaults(defaults: Value, incoming: Value) -> Value {
    match (defaults, incoming) {
        (Value::Object(mut defaults), Value::Object(incoming)) => {
            for (key, value) in incoming {
                let merged = match defaults.remove(&key) {
                    Some(existing) => merge_option_defaults(existing, value),
                    None => value,
                };
                defaults.insert(key, merged);
            }
            Value::Object(defaults)
        }
        (_, incoming) => incoming,
    }
}

fn index_of_field(collection: &Collection, name: &str) -> usize {
    collection
        .fields
        .iter()
        .position(|field| field.name == name)
        .unwrap_or(0)
}

fn unset_missing_oauth2_mapped_fields(
    oauth2: &mut crate::options::OAuth2Config,
    field_names: &[String],
) {
    let exists = |name: &str| field_names.iter().any(|field| field == name);
    if !oauth2.mapped_fields.id.is_empty() && !exists(&oauth2.mapped_fields.id) {
        oauth2.mapped_fields.id.clear();
    }
    if !oauth2.mapped_fields.name.is_empty() && !exists(&oauth2.mapped_fields.name) {
        oauth2.mapped_fields.name.clear();
    }
    if !oauth2.mapped_fields.username.is_empty() && !exists(&oauth2.mapped_fields.username) {
        oauth2.mapped_fields.username.clear();
    }
    if !oauth2.mapped_fields.avatar_url.is_empty() && !exists(&oauth2.mapped_fields.avatar_url) {
        oauth2.mapped_fields.avatar_url.clear();
    }
}

/// Rudimentary view query validation: a single `SELECT`/`WITH` statement.
///
/// PocketBase additionally executes the query through a temporary view; that is
/// done by [`crate::sync::materialize_view_fields`] when a connection is
/// available.
pub fn validate_view_query(query: &str) -> Result<(), String> {
    let trimmed = query.trim().trim_end_matches(';').trim_end();
    if trimmed.is_empty() {
        return Err("missing query".to_owned());
    }
    if trimmed.contains(';') {
        return Err("multiple statements are not supported".to_owned());
    }
    let first_word = trimmed
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if first_word != "select" && first_word != "with" {
        return Err("the query must be a SELECT statement".to_owned());
    }
    Ok(())
}

/// Validation errors of auth options, collected into the parent error list.
impl AuthOptions {
    fn collect_validation_errors(
        &self,
        collection: &Collection,
        errors: &mut Vec<ValidationError>,
    ) {
        let start = errors.len();
        for (name, token) in [
            ("authToken", &self.auth_token),
            ("passwordResetToken", &self.password_reset_token),
            ("emailChangeToken", &self.email_change_token),
            ("verificationToken", &self.verification_token),
            ("fileToken", &self.file_token),
        ] {
            let path = format!("options.{name}.secret");
            if token.secret.is_empty() {
                errors.push(ValidationError::required(path));
            } else if !(30..=255).contains(&token.secret.chars().count()) {
                errors.push(crate::field::length_out_of_range_error(&path, 30, 255));
            }
            let path = format!("options.{name}.duration");
            if token.duration == 0 {
                errors.push(ValidationError::required(path));
            } else if token.duration < 10 {
                errors.push(crate::field::min_threshold_error(&path, 10));
            } else if token.duration > 94_670_856 {
                errors.push(crate::field::max_threshold_error(&path, 94_670_856));
            }
        }

        for (name, template) in [
            ("verificationTemplate", &self.verification_template),
            ("resetPasswordTemplate", &self.reset_password_template),
            (
                "confirmEmailChangeTemplate",
                &self.confirm_email_change_template,
            ),
        ] {
            if template.subject.is_empty() {
                errors.push(ValidationError::required(format!("options.{name}.subject")));
            }
            if template.body.is_empty() {
                errors.push(ValidationError::required(format!("options.{name}.body")));
            }
        }

        if self.auth_alert.email_template.subject.is_empty() {
            errors.push(ValidationError::required(
                "options.authAlert.emailTemplate.subject",
            ));
        }
        if self.auth_alert.email_template.body.is_empty() {
            errors.push(ValidationError::required(
                "options.authAlert.emailTemplate.body",
            ));
        }

        if self.password_auth.enabled && self.password_auth.identity_fields.is_empty() {
            errors.push(ValidationError::required(
                "options.passwordAuth.identityFields",
            ));
        }

        if self.otp.enabled {
            if self.otp.duration == 0 {
                errors.push(ValidationError::required("options.otp.duration"));
            } else if self.otp.duration < 10 {
                errors.push(crate::field::min_threshold_error(
                    "options.otp.duration",
                    10,
                ));
            } else if self.otp.duration > 86_400 {
                errors.push(crate::field::max_threshold_error(
                    "options.otp.duration",
                    86_400,
                ));
            }
            if self.otp.length < 4 {
                errors.push(
                    ValidationError::new(
                        "validation_min_greater_equal_than_required",
                        "Must be no less than 4.",
                    )
                    .with_params([("threshold", json!(4))])
                    .at("options.otp.length"),
                );
            }
        }
        // Go always validates the OTP template (it can be used separately).
        validate_template(
            &self.otp.email_template,
            "options.otp.emailTemplate",
            errors,
        );

        if self.mfa.enabled {
            if self.mfa.duration == 0 {
                errors.push(ValidationError::required("options.mfa.duration"));
            } else if self.mfa.duration < 10 {
                errors.push(crate::field::min_threshold_error(
                    "options.mfa.duration",
                    10,
                ));
            } else if self.mfa.duration > 86_400 {
                errors.push(crate::field::max_threshold_error(
                    "options.mfa.duration",
                    86_400,
                ));
            }
            let enabled_methods = usize::from(self.password_auth.enabled)
                + usize::from(self.oauth2.enabled)
                + usize::from(self.otp.enabled);
            if enabled_methods < 2 {
                errors.push(
                    ValidationError::new(
                        "validation_mfa_not_enough_auths",
                        "MFA requires at least 2 auth methods to be enabled.",
                    )
                    .at("options.mfa.enabled"),
                );
            }
        }

        if self.oauth2.enabled
            && let Some(providers) = &self.oauth2.providers
        {
            let mut seen: Vec<&str> = Vec::new();
            for (index, provider) in providers.iter().enumerate() {
                let path = format!("options.oauth2.providers.{index}");
                if !provider.name.is_empty() && seen.contains(&provider.name.as_str()) {
                    errors.push(
                        ValidationError::new(
                            "validation_duplicated_provider",
                            format!("The provider {} is already registered.", provider.name),
                        )
                        .with_params([("name", json!(provider.name))])
                        .at(format!("{path}.name")),
                    );
                }
                seen.push(provider.name.as_str());
                if provider.name.is_empty() {
                    errors.push(ValidationError::required(format!("{path}.name")));
                } else if !is_valid_provider_name(&provider.name) {
                    // PocketBase resolves the provider kind at runtime through
                    // `auth.Providers` (`auth.NewProviderByName`), so any
                    // custom name is a valid collection entry. The schema only
                    // rejects names that cannot be a provider identifier.
                    errors.push(
                        ValidationError::new(
                            "validation_missing_provider",
                            format!("Invalid or missing provider with name {}.", provider.name),
                        )
                        .with_params([("name", json!(provider.name))])
                        .at(format!("{path}.name")),
                    );
                }
                if provider.client_id.is_empty() {
                    errors.push(ValidationError::required(format!("{path}.clientId")));
                }
                if provider.client_secret.is_empty() {
                    errors.push(ValidationError::required(format!("{path}.clientSecret")));
                }
            }
        }

        // Go only runs the identity-field uniqueness checks when the whole
        // auth options struct passed validation (any earlier option error
        // short-circuits them).
        if errors.len() == start && self.password_auth.enabled {
            for field_name in &self.password_auth.identity_fields {
                let failure = match collection.field(field_name) {
                    None => Some(ValidationError::new(
                        "validation_missing_field",
                        format!("Invalid or missing field {field_name}"),
                    )),
                    Some(_) if collection.unique_index_for(field_name).is_none() => {
                        Some(ValidationError::new(
                            "validation_missing_unique_constraint",
                            format!("The field {field_name} doesn't have a UNIQUE constraint."),
                        ))
                    }
                    Some(_) => None,
                };
                if let Some(error) = failure {
                    errors.push(
                        error
                            .with_params([("fieldName", json!(field_name))])
                            .at("options.passwordAuth.identityFields"),
                    );
                    break;
                }
            }
        }
    }
}

/// Whether `name` has the shape of an OAuth2 provider identifier.
///
/// PocketBase's provider names are free-form strings stored on the collection;
/// the provider kind is resolved at runtime through the `auth.Providers`
/// registry (`auth.NewProviderByName`), not by a list baked into the schema.
/// Ferrobase owns that registry in `ferrobase-auth` (`AuthProviders`), so this
/// model only enforces the lowercase identifier shape the built-in table uses
/// (letters, digits, `-` and `_`): a custom name such as `telegram` saves fine
/// and starts working as soon as a plugin registers a factory for it.
fn is_valid_provider_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
        })
}

fn validate_template(template: &EmailTemplate, path: &str, errors: &mut Vec<ValidationError>) {
    if template.subject.is_empty() {
        errors.push(ValidationError::required(format!("{path}.subject")));
    }
    if template.body.is_empty() {
        errors.push(ValidationError::required(format!("{path}.body")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn demo1_row() -> Value {
        serde_json::json!({
            "id": "wsmn24bux7wo113",
            "system": false,
            "type": "base",
            "name": "demo1",
            "fields": [
                {"autogeneratePattern":"[a-z0-9]{15}","help":"","hidden":false,"id":"_pbf_text_id_","max":15,"min":15,"name":"id","pattern":"^[a-z0-9]+$","presentable":false,"primaryKey":true,"required":true,"system":true,"type":"text"},
                {"help":"","hidden":false,"id":"dc4abz4i","maxSelect":1,"name":"select_one","presentable":false,"required":false,"system":false,"type":"select","values":["optionA","optionB","optionC"]},
                {"cascadeDelete":false,"collectionId":"wsmn24bux7wo113","help":"","hidden":false,"id":"zaedritp","maxSelect":1,"minSelect":0,"name":"rel_one","presentable":false,"required":false,"system":false,"type":"relation"},
                {"hidden":false,"id":"_pbf_autodate_created_","name":"created","onCreate":true,"onUpdate":false,"presentable":false,"system":false,"type":"autodate"},
                {"hidden":false,"id":"_pbf_autodate_updated_","name":"updated","onCreate":true,"onUpdate":true,"presentable":false,"system":false,"type":"autodate"}
            ],
            "indexes": ["CREATE INDEX `_wsmn24bux7wo113_created_idx` ON `demo1` (`created`)"],
            "listRule": null,
            "viewRule": null,
            "createRule": null,
            "updateRule": null,
            "deleteRule": null,
            "options": {},
            "created": "2022-10-10 09:49:46.145Z",
            "updated": "2026-05-14 18:14:18.378Z"
        })
    }

    #[test]
    fn db_row_round_trip_is_lossless() {
        let raw = demo1_row();
        let collection = Collection::from_db_value(raw.clone()).unwrap();
        assert_eq!(collection.name, "demo1");
        assert_eq!(
            collection.field_names(),
            ["id", "select_one", "rel_one", "created", "updated"]
        );
        assert_eq!(collection.to_db_value(), raw);
    }

    #[test]
    fn api_shape_flattens_options_without_options_key() {
        let auth = Collection::new_auth("users");
        let api = auth.to_api_value();
        assert!(api.get("options").is_none());
        assert!(api.get("authRule").is_some());
        assert!(api.get("passwordAuth").is_some());
        assert!(api.get("oauth2").is_some());
        // secrets are redacted
        assert!(api["authToken"].get("secret").is_none());
        assert_eq!(
            api["passwordAuth"]["identityFields"],
            serde_json::json!(["email"])
        );
    }

    #[test]
    fn auth_collection_api_round_trip_keeps_generated_token_secrets() {
        let original = Collection::new_auth("members_roundtrip");
        let original = original.auth_options().unwrap().clone();

        // The dashboard never receives the token secrets (they are redacted by
        // `to_api_value`) and therefore submits the collection back without
        // them. Parsing must overlay the submitted fields on the factory
        // defaults, exactly like Go unmarshalling onto NewAuthCollection.
        let api = Collection::new_auth("members_roundtrip").to_api_value();
        assert!(api["authToken"].get("secret").is_none());

        let parsed = Collection::from_api_value(api).unwrap();
        let options = parsed.auth_options().unwrap();
        for (parsed_token, default_token) in [
            (&options.auth_token, &original.auth_token),
            (
                &options.password_reset_token,
                &original.password_reset_token,
            ),
            (&options.email_change_token, &original.email_change_token),
            (&options.verification_token, &original.verification_token),
            (&options.file_token, &original.file_token),
        ] {
            assert_eq!(parsed_token.secret.len(), 50);
            assert_eq!(parsed_token.duration, default_token.duration);
        }

        // An explicitly submitted empty secret is still a validation error and
        // must not be silently replaced with a default.
        let mut api = Collection::new_auth("members_roundtrip").to_api_value();
        api["authToken"]["secret"] = json!("");
        let parsed = Collection::from_api_value(api).unwrap();
        let errors = parsed.validate().unwrap_err().validation_errors();
        assert!(
            errors
                .iter()
                .any(|error| error.path == "options.authToken.secret"),
            "{errors:#?}"
        );
    }

    #[test]
    fn auth_scaffold_index_names_use_the_supplied_temporary_id() {
        let collection = Collection::new_auth_with_id("", "scaffoldid");
        assert_eq!(collection.id, "scaffoldid");
        assert_eq!(collection.indexes.len(), 2);
        assert!(
            collection
                .indexes
                .iter()
                .all(|index| index.contains("scaffoldid")),
            "{:?}",
            collection.indexes
        );

        // Two scaffold requests must never share index names, otherwise the
        // second created auth collection collides with the first one's indexes.
        let other = Collection::new_auth_with_id("", "otherid123");
        assert_ne!(collection.indexes, other.indexes);
    }

    #[test]
    fn from_api_flattened_auth_options_work() {
        let raw = serde_json::json!({
            "id": "pbc_auth",
            "type": "auth",
            "name": "members",
            "fields": [],
            "indexes": [],
            "authRule": "verified = true",
            "passwordAuth": {"enabled": true, "identityFields": ["email"]}
        });
        let collection = Collection::from_api_value(raw).unwrap();
        let options = collection.auth_options().unwrap();
        assert_eq!(options.auth_rule.as_deref(), Some("verified = true"));
        assert_eq!(options.password_auth.identity_fields, ["email"]);
    }

    #[test]
    fn default_id_generation_matches_go() {
        let collection = Collection::new_base("test");
        assert_eq!(
            collection.id,
            format!("pbc_{}", crate::util::crc32_ieee(b"basetest"))
        );
        assert_eq!(collection.field("id").unwrap().id, "text3208210256");
    }

    #[test]
    fn new_auth_collection_has_system_fields_and_indexes() {
        let collection = Collection::new_auth("clients");
        assert_eq!(
            collection.field_names(),
            [
                "id",
                "password",
                "tokenKey",
                "email",
                "emailVisibility",
                "verified"
            ]
        );
        assert!(collection.field("password").unwrap().hidden);
        assert_eq!(collection.indexes.len(), 2);
        assert!(collection.unique_index_for("email").is_some());
        assert!(collection.unique_index_for("tokenKey").is_some());
        collection.validate().unwrap();
    }

    #[test]
    fn full_unique_index_detection_ignores_partial_predicates() {
        // PocketBase's built-in email index is partial (`WHERE email != ''`),
        // while the tokenKey one is a full unique index.
        let auth = Collection::new_auth("clients");
        assert!(auth.has_full_unique_index_for("tokenKey"));
        assert!(!auth.has_full_unique_index_for("email"));
        assert!(!auth.has_full_unique_index_for("missing"));

        let mut base = Collection::new_base("posts");
        base.add_field(Field::text("slug"));
        base.add_field(Field::text("name"));
        base.indexes.push(
            "CREATE UNIQUE INDEX `idx_posts_slug` ON `posts` (`slug`) WHERE `slug` != ''"
                .to_owned(),
        );
        assert!(!base.has_full_unique_index_for("slug"));

        base.indexes.push(
            "CREATE UNIQUE INDEX `idx_posts_name` ON `posts` (`name` COLLATE NOCASE)".to_owned(),
        );
        assert!(base.has_full_unique_index_for("name"));

        // Expression/collated columns are not plain single-column names.
        assert!(!base.has_full_unique_index_for("lower(name)"));
        assert!(!base.has_full_unique_index_for("missing"));
    }

    #[test]
    fn prepare_for_save_generates_ids_and_timestamps() {
        let mut collection = Collection::new_base("posts");
        collection.id.clear();
        collection.add_field(Field::text("title"));
        collection.created.clear();
        collection.prepare_for_save();
        assert_eq!(
            collection.id,
            format!("pbc_{}", crate::util::crc32_ieee(b"baseposts"))
        );
        assert!(is_valid_timestamp(&collection.created));
        assert!(is_valid_timestamp(&collection.updated));
        assert_eq!(
            collection.field("title").unwrap().id,
            format!("text{}", crate::util::crc32_ieee(b"title"))
        );
    }

    #[test]
    fn validation_rejects_bad_names_and_missing_pk() {
        let mut collection = Collection::new_base("bad name");
        collection.fields.clear();
        collection.add_field(Field::text("title"));
        let errors = collection.validate().unwrap_err().validation_errors();
        assert!(errors.iter().any(|error| error.path == "name"));
        assert!(
            errors
                .iter()
                .any(|error| error.code == "validation_missing_primary_key")
        );
    }

    #[test]
    fn validation_rejects_view_indexes_and_non_null_rules() {
        let mut collection = Collection::new_view("v");
        collection.view_options_mut().unwrap().view_query = String::new();
        collection
            .indexes
            .push("CREATE INDEX idx ON v (id)".to_owned());
        collection.create_rule = Some(String::new());
        let errors = collection.validate().unwrap_err().validation_errors();
        assert!(
            errors
                .iter()
                .any(|error| error.code == "validation_indexes_not_supported")
        );
        assert!(errors.iter().any(|error| error.code == "validation_nil"));
        assert!(
            errors
                .iter()
                .any(|error| error.code == "validation_required")
        );
    }

    #[test]
    fn update_validation_enforces_immutability() {
        let original = Collection::new_base("posts");
        let mut updated = original.clone();
        updated.collection_type = CollectionType::Auth;
        updated.name = "renamed".to_owned();
        updated.system = true;
        let errors = updated
            .validate_update(&original)
            .unwrap_err()
            .validation_errors();
        assert!(
            errors
                .iter()
                .any(|error| error.code == "validation_collection_type_change")
        );
        assert!(
            errors
                .iter()
                .any(|error| error.code == "validation_collection_system_flag_change")
        );
    }

    #[test]
    fn view_query_validation_is_rudimentary_but_useful() {
        assert!(validate_view_query("select 1 as id").is_ok());
        assert!(validate_view_query("WITH x AS (select 1) select * from x").is_ok());
        assert!(validate_view_query("").is_err());
        assert!(validate_view_query("delete from users").is_err());
        assert!(validate_view_query("select 1; drop table users").is_err());
    }
}
