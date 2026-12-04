//! # Ferrobase schema
//!
//! PocketBase is *self-describing*: every collection is a JSON document stored
//! in `_collections` and collection saves physically synchronize a SQLite table
//! (or view) with it. This crate owns that model:
//!
//! - [`Collection`] — the exact `_collections` JSON model (`id`, `system`,
//!   `type`, `name`, `fields`, `indexes`, rules, `options`, `created`,
//!   `updated`), including both the API shape (flattened options, redacted
//!   secrets) and the DB row shape (raw `options` object).
//! - [`Field`] — all 14 field types (`text`, `number`, `bool`, `email`, `url`,
//!   `date`, `autodate`, `select`, `file`, `relation`, `json`, `editor`,
//!   `geoPoint`, `password`) with typed option accessors. Unknown keys are
//!   preserved verbatim so JSON always round-trips.
//! - Validation helpers ([`Collection::validate`],
//!   [`Collection::validate_update`], [`validate_value`],
//!   [`validate_record_values`], [`validate_unique_value`]) returning typed
//!   [`ValidationError`]s with PocketBase codes.
//! - Physical schema sync ([`sync_table`], [`delete_table`],
//!   [`truncate_table`]) reproducing PocketBase's `CREATE TABLE` / `ADD
//!   COLUMN` / `RENAME COLUMN` / `DROP COLUMN` / index and view behavior.
//!
//! ## Integration
//!
//! Collections API:
//!
//! ```no_run
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use ferrobase_schema::{Collection, sync_table};
//!
//! let conn = rusqlite::Connection::open_in_memory()?;
//! let mut collection = Collection::new_base("posts");
//! collection.add_field(ferrobase_schema::Field::text("title").with_required(true));
//! collection.ensure_timestamps();
//! collection.prepare_for_save();
//! collection.validate()?;
//!
//! // persist the collection row (see Collection::to_db_value) in the same
//! // transaction, then:
//! let report = sync_table(&conn, None, &collection)?;
//! # let _ = report;
//! // on update: sync_table(&conn, Some(&old), &new)?;
//! // on delete: delete_table(&conn, &collection.name)?;
//! # Ok(())
//! # }
//! ```
//!
//! Records CRUD can use [`Collection::field`] to map JSON payloads to columns
//! and [`validate_record_values`] / [`validate_value`],
//! [`validate_unique_value`], [`relation_ids_exist`] before writing.
//!
//! ## Known gaps
//!
//! - Filter/rule syntax is **not** parsed here (the `filter` lane owns it), so
//!   rule strings are only checked for JSON shape and view-rule nullability.
//! - View fields cannot be derived exactly like Go (that needs the collections
//!   cache); [`materialize_view_fields`] maps SQLite declared column types and
//!   falls back to `json` fields.
//! - `DROP COLUMN` requires SQLite >= 3.35 (satisfied by `rusqlite`'s bundled
//!   SQLite); no table-recreation fallback is implemented.
//! - `created`/`updated` are **autodate fields** in PocketBase, not implicit
//!   columns: the sync creates exactly the columns declared by `fields`. Use
//!   [`Collection::ensure_timestamps`] when creating collections
//!   programmatically.

#![forbid(unsafe_code)]

pub mod bind;
pub mod collection;
pub mod error;
pub mod field;
pub mod field_type;
pub mod filter;
pub mod geo;
pub mod index;
pub mod options;
pub mod sync;
pub mod util;
pub mod value;

pub use bind::{BindError, check_collection_bind_types, check_collection_type_bind};
pub use collection::{
    Collection, CollectionOptions, CollectionType, DEFAULT_RECORD_ID_AUTOGENERATE_PATTERN,
    DEFAULT_RECORD_ID_PATTERN, validate_view_query,
};
pub use error::{SchemaError, ValidationError};
pub use field::{
    AutodateOptions, BoolOptions, DEFAULT_EDITOR_FIELD_MAX_SIZE, DEFAULT_FILE_FIELD_MAX_SIZE,
    DEFAULT_JSON_FIELD_MAX_SIZE, DEFAULT_PASSWORD_FIELD_MAX, DEFAULT_TEXT_FIELD_MAX, DateOptions,
    DomainOptions, EditorOptions, Field, FileOptions, GeoPointOptions, JsonOptions, NumberOptions,
    PasswordOptions, RelationOptions, SelectOptions, TextOptions, validate_collection_name,
    validate_field_id, validate_field_name,
};
pub use field_type::{FieldType, UnknownFieldType};
pub use filter::{
    CompiledFilter, CompiledSortField, FilterAuth, FilterCompiler, OwnedRecordFilterResolver,
    RecordFilterResolver, ResolveResult,
};
pub use geo::GeoPoint;
pub use index::{IndexColumn, IndexExpr, find_single_column_unique_index};
pub use options::{
    AuthAlertConfig, AuthOptions, BaseOptions, EmailTemplate, MfaConfig, OAuth2Config,
    OAuth2KnownFields, OAuth2ProviderConfig, OtpConfig, PasswordAuthConfig, TokenConfig,
    ViewOptions,
};
pub use sync::{
    ColumnInfo, SyncOperation, SyncReport, TableIndexInfo, create_table_sql, delete_table,
    has_records_table, is_supported_field_type, materialize_view_fields, quote_identifier,
    quote_table_name, sqlite_error_message, sync_table, table_columns, table_exists, table_indexes,
    truncate_table,
};
pub use util::{is_valid_timestamp, now_timestamp};
pub use value::{
    ERR_NOT_UNIQUE, ERR_UNSUPPORTED_VALUE_TYPE, is_value_unique, max_editor_size, max_file_size,
    max_json_size, relation_ids_exist, validate_file_size, validate_record_values,
    validate_unique_value, validate_value,
};
