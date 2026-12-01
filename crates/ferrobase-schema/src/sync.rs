//! Physical SQLite synchronization for collection record tables and views.
//!
//! This is a Rust port of PocketBase's
//! `core/collection_record_table_sync.go` plus the table/view primitives from
//! `core/db_builder.go` and `core/view.go`:
//!
//! - create the records table and its indexes on collection create;
//! - on update: rename the table, drop removed columns, add new columns,
//!   rename columns (via temporary names to avoid swap collisions), normalize
//!   single <-> multiple value conversions, then recreate the indexes;
//! - on delete: drop the table;
//! - for `view` collections: (re)create a SQLite `VIEW` from the query.
//!
//! All mutations run in a transaction and every action is recorded in a
//! [`SyncReport`] for tests/logging. The transaction helper is
//! nesting-aware: when the connection already has an open transaction (e.g.
//! the collections import or batch endpoint running inside a
//! `ferrobase_db::TransactionScope`) the sync uses a `SAVEPOINT` instead of a
//! second `BEGIN`, so the outer transaction stays in control of the commit.

use std::ops::Deref;

use ferrobase_dbx::{
    ColumnDef, Ddl, add_column as dbx_add_column, create_table as dbx_create_table,
    create_unique_index as dbx_create_unique_index, drop_column as dbx_drop_column,
    drop_index as dbx_drop_index, drop_table as dbx_drop_table, rename_column as dbx_rename_column,
    rename_table as dbx_rename_table, truncate_table as dbx_truncate_table,
};
use rusqlite::{Connection, OptionalExtension};

use crate::collection::{Collection, CollectionType};
use crate::error::{SchemaError, ValidationError};
use crate::field::Field;
use crate::field_type::FieldType;
use crate::index::IndexExpr;
use crate::util::pseudorandom_string;

/// Maximum length of a generated index name (SQLite's limit).
const MAX_INDEX_NAME_LENGTH: usize = 64;

/// Formats a SQLite failure the way Go's `modernc.org/sqlite` driver renders
/// it (`SQL logic error: no such column: nope (1)`), so the error bodies match
/// PocketBase byte for byte.
///
/// `ToSqlConversionFailure` is how the schema layer forwards a
/// [`SchemaError`] through `rusqlite`, so it is unwrapped here (a nested
/// SQLite error keeps its driver rendering, any other schema error keeps its
/// own message).
#[must_use]
pub fn sqlite_error_message(error: &rusqlite::Error) -> String {
    match error {
        rusqlite::Error::SqliteFailure(failure, Some(message)) => format!(
            "SQL logic error: {} ({})",
            normalize_sqlite_message(message),
            failure.extended_code
        ),
        // SQLite with `SQLITE_ENABLE_ERROR_OFFSET` (the bundled build) reports
        // the failing token, SQL and offset; Go only prints the raw message
        // plus the result code.
        rusqlite::Error::SqlInputError { error, msg, .. } => format!(
            "SQL logic error: {} ({})",
            normalize_sqlite_message(msg),
            error.extended_code
        ),
        rusqlite::Error::ToSqlConversionFailure(boxed) => match boxed.downcast_ref::<SchemaError>()
        {
            Some(SchemaError::Sqlite(inner)) => sqlite_error_message(inner),
            Some(other) => other.to_string(),
            None => format!("SQL logic error: {boxed}"),
        },
        other => format!("SQL logic error: {other}"),
    }
}

/// Normalizes the few messages on which the bundled SQLite build and Go's
/// `modernc.org/sqlite` driver disagree.
///
/// Both report an unknown schema-qualified table, but modernc wraps the
/// database name in backticks (`unknown database `x``) while SQLite itself
/// uses double quotes or no quotes at all.
fn normalize_sqlite_message(message: &str) -> String {
    if let Some(rest) = message.strip_prefix("unknown database") {
        let name = rest
            .trim_start_matches([':', ' '])
            .trim_matches(['"', '\'', '`']);
        if !name.is_empty() {
            return format!("unknown database `{name}`");
        }
    }
    message.to_owned()
}

/// A schema-mutation transaction that can be nested inside an outer one.
///
/// [`SchemaTransaction::begin`] starts a regular transaction when the
/// connection is in autocommit mode (the common single-collection save) and a
/// named `SAVEPOINT` otherwise (a save running inside a
/// `ferrobase_db::TransactionScope`, such as the collections import). The
/// savepoint is released on commit and rolled back on drop, so a failed inner
/// sync never leaves partial DDL behind while the outer transaction still
/// decides whether to commit everything.
struct SchemaTransaction<'a> {
    conn: &'a Connection,
    savepoint: Option<String>,
    finished: bool,
}

impl<'a> SchemaTransaction<'a> {
    fn begin(conn: &'a Connection) -> Result<Self, SchemaError> {
        let savepoint = if conn.is_autocommit() {
            conn.execute_batch("BEGIN")?;
            None
        } else {
            let name = format!("fb_schema_sp_{}", pseudorandom_string(8));
            conn.execute_batch(&format!("SAVEPOINT {name}"))?;
            Some(name)
        };
        Ok(Self {
            conn,
            savepoint,
            finished: false,
        })
    }

    fn commit(mut self) -> Result<(), SchemaError> {
        let sql = match &self.savepoint {
            Some(name) => format!("RELEASE SAVEPOINT {name}"),
            None => "COMMIT".to_owned(),
        };
        self.conn.execute_batch(&sql)?;
        self.finished = true;
        Ok(())
    }
}

impl Deref for SchemaTransaction<'_> {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        self.conn
    }
}

impl Drop for SchemaTransaction<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let sql = match &self.savepoint {
            Some(name) => format!("ROLLBACK TO SAVEPOINT {name}; RELEASE SAVEPOINT {name}"),
            None => "ROLLBACK".to_owned(),
        };
        // Dropping during another error must not mask it.
        let _ = self.conn.execute_batch(&sql);
    }
}

/// A single physical schema change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncOperation {
    /// A records table was created.
    CreateTable {
        /// Table name.
        table: String,
        /// Column names, sorted alphabetically (PocketBase sorts them too).
        columns: Vec<String>,
    },
    /// A records table was renamed (collection rename).
    RenameTable {
        /// Previous table name.
        from: String,
        /// New table name.
        to: String,
    },
    /// A column was dropped.
    DropColumn {
        /// Table name.
        table: String,
        /// Dropped column name.
        column: String,
    },
    /// A column was added (with a temporary name before the final rename).
    AddColumn {
        /// Table name.
        table: String,
        /// Final column name.
        column: String,
        /// SQL column definition.
        column_type: String,
    },
    /// A column was renamed.
    RenameColumn {
        /// Table name.
        table: String,
        /// Previous column name.
        from: String,
        /// New column name.
        to: String,
    },
    /// Existing values were normalized after a single/multiple change.
    NormalizeValues {
        /// Table name.
        table: String,
        /// Column name.
        column: String,
        /// Whether the field now stores multiple values.
        to_multiple: bool,
        /// Number of updated rows.
        rows_affected: usize,
    },
    /// An index was dropped.
    DropIndex {
        /// Index name.
        name: String,
    },
    /// An index was created.
    CreateIndex {
        /// Index name.
        name: String,
        /// Full `CREATE INDEX` SQL.
        sql: String,
    },
    /// A view was created or replaced.
    CreateView {
        /// View name.
        view: String,
    },
    /// A view was dropped.
    DropView {
        /// View name.
        view: String,
    },
}

/// Report of the operations applied by [`sync_table`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncReport {
    /// Applied operations, in execution order.
    pub operations: Vec<SyncOperation>,
}

impl SyncReport {
    /// Returns `true` when no operation was applied.
    pub fn is_empty(&self) -> bool {
        self.operations.is_empty()
    }

    /// Returns the number of applied operations.
    pub fn len(&self) -> usize {
        self.operations.len()
    }

    fn push(&mut self, operation: SyncOperation) {
        self.operations.push(operation);
    }
}

/// A column as reported by `PRAGMA table_info`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnInfo {
    /// Column name.
    pub name: String,
    /// Declared SQL type.
    pub column_type: String,
    /// Whether the column has a `NOT NULL` constraint.
    pub not_null: bool,
    /// Declared default value.
    pub default_value: Option<String>,
    /// Whether the column is part of the primary key.
    pub primary_key: bool,
}

/// An index as reported by `PRAGMA index_list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableIndexInfo {
    /// Index name.
    pub name: String,
    /// Whether the index is unique.
    pub unique: bool,
    /// Index origin (`c` created, `u` unique constraint, `pk` primary key).
    pub origin: String,
    /// The original `CREATE INDEX` SQL, when available.
    pub sql: Option<String>,
}

/// Quotes a SQL identifier with backticks (PocketBase's `dbx` quoting).
pub fn quote_identifier(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// Quotes a **table** name the way PocketBase's `dbx.QuoteTableName` does.
///
/// A dot is treated as a `schema.table` separator (the same rule the Go
/// driver applies for every table reference), which is why an imported
/// collection named `foo.` fails with `unknown database \`foo\`` instead of
/// creating a table.
#[must_use]
pub fn quote_table_name(name: &str) -> String {
    if name.contains('(') || name.contains("{{") || !name.contains('.') {
        return quote_identifier(name);
    }
    name.split('.')
        .map(quote_identifier)
        .collect::<Vec<_>>()
        .join(".")
}

/// Ensures that `name` is a non-empty identifier suitable for a table name.
pub fn validate_identifier(name: &str) -> Result<(), SchemaError> {
    if name.is_empty() || name.contains('\0') {
        return Err(SchemaError::InvalidIdentifier(name.to_owned()));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// dbx DDL rendering
// ---------------------------------------------------------------------------
//
// The physical sync uses the T05 `ferrobase-dbx` DDL helpers for every
// statement they can express (create/drop/rename table/column, add column,
// create/drop index, truncate). Two behaviours of the helpers would otherwise
// change the emitted SQL:
//
// 1. The helpers quote identifiers with `"..."`, while PocketBase's `dbx` uses
//    backticks. The exact statement text is observable through `sqlite_master`
//    and the raw SQLite errors the collections API forwards, so
//    [`pocketbase_ddl`] translates the helper output back to backticks.
// 2. The helpers trim an identifier's surrounding whitespace (and reject empty
//    names), while PocketBase quotes the stored value verbatim. The small
//    `*_sql` wrappers below therefore fall back to the previous hand-rendered
//    statement for non-verbatim names.
//
// SQLite forms the helpers explicitly cannot express keep their raw SQL:
// `DROP ... IF EXISTS` (the helpers have no `IF EXISTS` variant, so the clause
// is added to the helper-rendered statement), `CREATE VIEW`/`DROP VIEW` (views
// are not part of the T05 surface), table rebuilds/column-type changes (the
// sync never performs those), and full `CREATE INDEX` expressions with
// `COLLATE`/`WHERE`/expression columns (see [`create_indexes`]).

/// Renders a T05 dbx DDL statement with PocketBase's backtick quoting.
///
/// The helper output only contains double-quoted identifiers outside
/// single-quoted SQL literals — column types and defaults are trusted raw SQL
/// owned by this crate — so [`requote_identifiers`] is byte-preserving.
fn pocketbase_ddl(ddl: &Ddl) -> String {
    requote_identifiers(&ddl.sql)
}

/// Rewrites dbx's `"identifier"` quoting to PocketBase's backticks.
///
/// SQLite string literals are copied verbatim, including the doubled `''`
/// escape, so defaults such as the GeoPoint `'{"lon":0,"lat":0}'` keep their
/// embedded double quotes. Inside an identifier, `""` is decoded to `"` and an
/// embedded backtick is doubled the way [`quote_identifier`] does it.
fn requote_identifiers(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' => {
                out.push('\'');
                while let Some(inner) = chars.next() {
                    out.push(inner);
                    if inner == '\'' {
                        if chars.peek() == Some(&'\'') {
                            chars.next();
                            out.push('\'');
                        } else {
                            break;
                        }
                    }
                }
            }
            '"' => {
                out.push('`');
                while let Some(inner) = chars.next() {
                    if inner == '"' {
                        if chars.peek() == Some(&'"') {
                            chars.next();
                            out.push('"');
                        } else {
                            break;
                        }
                    } else {
                        if inner == '`' {
                            out.push('`');
                        }
                        out.push(inner);
                    }
                }
                out.push('`');
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Returns `true` when the T05 helpers render every name unchanged.
///
/// The helpers trim surrounding whitespace and reject empty names; PocketBase
/// quotes the stored name verbatim. Non-verbatim names therefore use the
/// pre-migration hand-rendered statement.
fn names_are_verbatim<'a>(names: impl IntoIterator<Item = &'a str>) -> bool {
    names
        .into_iter()
        .all(|name| !name.is_empty() && name.trim() == name)
}

/// `ALTER TABLE <old> RENAME TO <new>` (collection rename).
fn rename_table_sql(old: &str, new: &str) -> String {
    if names_are_verbatim([old, new]) {
        return pocketbase_ddl(&dbx_rename_table(old, new));
    }
    format!(
        "ALTER TABLE {} RENAME TO {}",
        quote_identifier(old),
        quote_identifier(new)
    )
}

/// `ALTER TABLE <table> DROP COLUMN <column>`.
fn drop_column_sql(table: &str, column: &str) -> String {
    if names_are_verbatim([table, column]) {
        return pocketbase_ddl(&dbx_drop_column(table, column));
    }
    format!(
        "ALTER TABLE {} DROP COLUMN {}",
        quote_identifier(table),
        quote_identifier(column)
    )
}

/// `ALTER TABLE <table> RENAME COLUMN <old> TO <new>`.
fn rename_column_sql(table: &str, old: &str, new: &str) -> String {
    if names_are_verbatim([table, old, new]) {
        return pocketbase_ddl(&dbx_rename_column(table, old, new));
    }
    format!(
        "ALTER TABLE {} RENAME COLUMN {} TO {}",
        quote_identifier(table),
        quote_identifier(old),
        quote_identifier(new)
    )
}

/// `ALTER TABLE <table> ADD COLUMN <definition>`.
///
/// The column constraints stay in `column_type` (the schema model's raw SQL
/// fragment), so the helper sees a plain type and only contributes quoting;
/// `add_column`'s SQLite validation still runs and an unsupported definition
/// falls back to the raw statement so SQLite reports the original error text.
fn add_column_sql(table: &str, column: &str, column_type: &str) -> String {
    if names_are_verbatim([table, column])
        && let Ok(ddl) = dbx_add_column(table, ColumnDef::new(column, column_type))
    {
        return pocketbase_ddl(&ddl);
    }
    format!(
        "ALTER TABLE {} ADD COLUMN {} {}",
        quote_identifier(table),
        quote_identifier(column),
        column_type
    )
}

/// `CREATE UNIQUE INDEX` for the optional `unique` field flag.
fn create_unique_index_sql(name: &str, table: &str, column: &str) -> String {
    if names_are_verbatim([name, table, column])
        && let Ok(ddl) = dbx_create_unique_index(name, table, &[column])
    {
        return pocketbase_ddl(&ddl);
    }
    format!(
        "CREATE UNIQUE INDEX {} ON {} ({})",
        quote_identifier(name),
        quote_identifier(table),
        quote_identifier(column)
    )
}

/// `DELETE FROM <table>` (PocketBase's `truncate_table`).
fn truncate_table_sql(table: &str) -> String {
    if names_are_verbatim([table]) {
        return pocketbase_ddl(&dbx_truncate_table(table));
    }
    format!("DELETE FROM {}", quote_identifier(table))
}

/// `DROP TABLE IF EXISTS <table>`.
///
/// dbx has no `IF EXISTS` drop variant; the helper renders the quoted table and
/// the clause is added to its statement.
fn drop_table_if_exists_sql(table: &str) -> String {
    if names_are_verbatim([table]) {
        let ddl = pocketbase_ddl(&dbx_drop_table(table));
        return ddl.replacen("DROP TABLE ", "DROP TABLE IF EXISTS ", 1);
    }
    format!("DROP TABLE IF EXISTS {}", quote_identifier(table))
}

/// `DROP INDEX IF EXISTS <index>`.
///
/// dbx has no `IF EXISTS` drop variant; the helper renders the quoted index and
/// the clause is added to its statement.
fn drop_index_if_exists_sql(name: &str) -> String {
    if names_are_verbatim([name]) {
        let ddl = pocketbase_ddl(&dbx_drop_index(name));
        return ddl.replacen("DROP INDEX ", "DROP INDEX IF EXISTS ", 1);
    }
    format!("DROP INDEX IF EXISTS {}", quote_identifier(name))
}

/// Sorted `(column name, raw column type)` pairs for a records table.
///
/// PocketBase sorts the columns alphabetically when it creates the table.
fn sorted_columns(collection: &Collection) -> Result<Vec<(String, String)>, SchemaError> {
    let mut columns = Vec::with_capacity(collection.fields.len());
    for field in &collection.fields {
        columns.push((field.name.clone(), field.column_type()?));
    }
    columns.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(columns)
}

/// The table name the T05 create-table builder may quote directly.
///
/// [`quote_table_name`] splits a dot into `schema.table` (so `pdot.` fails with
/// PocketBase's `unknown database \`pdot\``), while dbx would quote the whole
/// name. Dotted names therefore keep the pre-migration statement; every other
/// name is safe to hand to the builder.
fn helper_create_table_name(name: &str) -> Option<&str> {
    if name.contains('.') && !name.contains('(') && !name.contains("{{") {
        None
    } else {
        Some(name)
    }
}

/// Renders the `CREATE TABLE` statement shared by [`sync_table`] and
/// [`create_table_sql`].
///
/// `legacy_table_sql` is the pre-quoted table reference: `sync_table` uses
/// [`quote_table_name`], while [`create_table_sql`] has always quoted the name
/// as a single identifier. `helper_table` is the raw name when the builder may
/// render it.
///
/// The T05 builder rejects an empty column list and duplicate names before
/// emitting SQL. PocketBase instead executes the invalid statement and lets
/// SQLite report `near ")": syntax error` / `duplicate column name`, so a
/// builder error falls back to the hand-rendered statement.
fn create_table_statement(
    columns: &[(String, String)],
    legacy_table_sql: &str,
    helper_table: Option<&str>,
) -> String {
    if let Some(table) = helper_table
        && names_are_verbatim(
            std::iter::once(table).chain(columns.iter().map(|(name, _)| name.as_str())),
        )
    {
        let mut builder = dbx_create_table(table);
        for (name, column_type) in columns {
            builder = builder.column(ColumnDef::new(name, column_type));
        }
        if let Ok(ddl) = builder.build() {
            return pocketbase_ddl(&ddl);
        }
    }

    let definitions = columns
        .iter()
        .map(|(name, column_type)| format!("{} {}", quote_identifier(name), column_type))
        .collect::<Vec<_>>()
        .join(", ");
    format!("CREATE TABLE {legacy_table_sql} ({definitions})")
}

/// Synchronizes the physical table/view backing `new` with the previously
/// persisted `old` collection.
///
/// Passing `None` as `old` creates the table (or view). For existing tables the
/// diff is applied: renamed table/columns, added/removed columns, single <->
/// multiple value normalization and index recreation.
pub fn sync_table(
    conn: &Connection,
    old: Option<&Collection>,
    new: &Collection,
) -> Result<SyncReport, SchemaError> {
    validate_identifier(&new.name)?;

    if new.is_view() {
        return sync_view(conn, old, new);
    }

    // Note: an unknown collection type is intentionally accepted here. Go's
    // `SaveNoValidate` persists the `_collections` row and creates the record
    // table for any type; the validator reports `validation_in_invalid` later
    // (the import path and `POST /api/collections` rely on that ordering).

    // PocketBase rejects field type changes during validation; detect them here
    // as well so we never silently leave a stale column type behind.
    if let Some(old) = old {
        for new_field in &new.fields {
            if let Some(old_field) = old.field_by_id(&new_field.id)
                && old_field.field_type != new_field.field_type
            {
                return Err(SchemaError::InvalidFieldType(format!(
                    "field {:?} cannot change type from {} to {}",
                    new_field.name, old_field.field_type, new_field.field_type
                )));
            }
        }
    }

    let mut report = SyncReport::default();

    let create = match old {
        None => true,
        Some(old) => !table_exists(conn, &old.name)?,
    };

    if create {
        let tx = SchemaTransaction::begin(conn)?;
        create_table(&tx, new, &mut report)?;
        create_indexes(&tx, new, &mut report)?;
        tx.commit()?;
        run_optimize(conn);
        return Ok(report);
    }

    let old = old.ok_or_else(|| {
        SchemaError::InvalidCollection("missing old collection for table update".to_owned())
    })?;

    let need_indexes_update = !old.name.eq_ignore_ascii_case(&new.name)
        || old.fields != new.fields
        || old.indexes != new.indexes;

    let tx = SchemaTransaction::begin(conn)?;

    if need_indexes_update {
        drop_collection_indexes(&tx, old, &mut report)?;
    }

    if !old.name.eq_ignore_ascii_case(&new.name) {
        let sql = rename_table_sql(&old.name, &new.name);
        tx.execute_batch(&sql)?;
        report.push(SyncOperation::RenameTable {
            from: old.name.clone(),
            to: new.name.clone(),
        });
    }

    // Drop removed columns (matched by stable field id).
    for old_field in &old.fields {
        if new.field_by_id(&old_field.id).is_some() {
            continue;
        }
        let sql = drop_column_sql(&new.name, &old_field.name);
        tx.execute_batch(&sql).map_err(SchemaError::Sqlite)?;
        report.push(SyncOperation::DropColumn {
            table: new.name.clone(),
            column: old_field.name.clone(),
        });
    }

    // Add new columns and rename existing ones through temporary names so that
    // column name swaps (e.g. "name","title" -> "title","name") are unambiguous.
    let mut renames: Vec<(String, String)> = Vec::new();
    for field in &new.fields {
        let old_field = old.field_by_id(&field.id);
        match old_field {
            None => {
                let temp_name = format!("{}{}", field.name, pseudorandom_string(5));
                let column_type = field.column_type()?;
                let sql = add_column_sql(&new.name, &temp_name, &column_type);
                tx.execute_batch(&sql)?;
                report.push(SyncOperation::AddColumn {
                    table: new.name.clone(),
                    column: field.name.clone(),
                    column_type,
                });
                renames.push((temp_name, field.name.clone()));
            }
            Some(old_field) if old_field.name != field.name => {
                let temp_name = format!("{}{}", field.name, pseudorandom_string(5));
                let sql = rename_column_sql(&new.name, &old_field.name, &temp_name);
                tx.execute_batch(&sql)?;
                renames.push((temp_name, field.name.clone()));
            }
            Some(_) => {}
        }
    }

    for (temp_name, actual_name) in renames {
        let sql = rename_column_sql(&new.name, &temp_name, &actual_name);
        tx.execute_batch(&sql)?;
        report.push(SyncOperation::RenameColumn {
            table: new.name.clone(),
            from: temp_name,
            to: actual_name,
        });
    }

    normalize_single_vs_multiple(&tx, old, new, &mut report)?;

    if need_indexes_update {
        create_indexes(&tx, new, &mut report)?;
    }

    tx.commit()?;
    run_optimize(conn);

    Ok(report)
}

fn create_table(
    tx: &Connection,
    collection: &Collection,
    report: &mut SyncReport,
) -> Result<(), SchemaError> {
    let columns = sorted_columns(collection)?;

    // Go builds `CREATE TABLE <quoted> (<columns>)` even when the collection
    // has no fields (e.g. an unknown type without the `id` scaffold field),
    // which SQLite rejects with `near ")": syntax error`. `create_table_statement`
    // falls back to the same hand-rendered statement when the dbx builder
    // refuses the definition, so the raw import error stays identical.
    let sql = create_table_statement(
        &columns,
        &quote_table_name(&collection.name),
        helper_create_table_name(&collection.name),
    );
    tx.execute_batch(&sql)?;

    report.push(SyncOperation::CreateTable {
        table: collection.name.clone(),
        columns: columns.iter().map(|(name, _)| name.clone()).collect(),
    });

    Ok(())
}

fn create_indexes(
    tx: &Connection,
    collection: &Collection,
    report: &mut SyncReport,
) -> Result<(), SchemaError> {
    if collection.is_view() {
        return Ok(());
    }

    let mut errors = Vec::new();
    for (index, raw) in collection.indexes.iter().enumerate() {
        let mut parsed = IndexExpr::parse(raw);
        parsed.table_name = collection.name.clone();
        if !parsed.is_valid() {
            errors.push(
                ValidationError::new(
                    "validation_invalid_index_expression",
                    "Invalid CREATE INDEX expression.",
                )
                .at(format!("indexes.{index}")),
            );
            continue;
        }
        let sql = parsed.build();
        match tx.execute_batch(&sql) {
            Ok(()) => report.push(SyncOperation::CreateIndex {
                name: parsed.index_name.clone(),
                sql,
            }),
            Err(error) => {
                // Go surfaces index SQL failures (unknown column, bad
                // expression, ...) as `data.indexes.<i>` validation errors
                // instead of aborting the collection save with a bare 400.
                errors.push(
                    ValidationError::new(
                        "validation_invalid_index_expression",
                        format!(
                            "Failed to create index {} - {}.",
                            parsed.index_name,
                            sqlite_error_message(&error)
                        ),
                    )
                    .at(format!("indexes.{index}")),
                );
            }
        }
    }
    if !errors.is_empty() {
        return Err(SchemaError::ValidationErrors(errors));
    }

    // Honor the optional `unique: true` field flag (not part of Go's model, but
    // accepted for client compatibility) by materializing a unique index.
    for field in &collection.fields {
        if !field.is_unique() {
            continue;
        }
        if collection.unique_index_for(&field.name).is_some() {
            continue;
        }
        let mut name = format!("idx_{}_{}", field.name, collection.id);
        if name.len() > MAX_INDEX_NAME_LENGTH {
            name.truncate(MAX_INDEX_NAME_LENGTH);
        }
        let sql = create_unique_index_sql(&name, &collection.name, &field.name);
        tx.execute_batch(&sql)?;
        report.push(SyncOperation::CreateIndex { name, sql });
    }

    Ok(())
}

fn drop_collection_indexes(
    tx: &Connection,
    collection: &Collection,
    report: &mut SyncReport,
) -> Result<(), SchemaError> {
    if collection.is_view() {
        return Ok(());
    }

    for raw in &collection.indexes {
        let parsed = IndexExpr::parse(raw);
        if parsed.index_name.is_empty() {
            return Err(SchemaError::InvalidIndex(raw.clone()));
        }
        let sql = drop_index_if_exists_sql(&parsed.index_name);
        tx.execute_batch(&sql)?;
        report.push(SyncOperation::DropIndex {
            name: parsed.index_name,
        });
    }

    // Drop generated unique-field indexes as well.
    for field in &collection.fields {
        if !field.is_unique() || collection.unique_index_for(&field.name).is_some() {
            continue;
        }
        let mut name = format!("idx_{}_{}", field.name, collection.id);
        if name.len() > MAX_INDEX_NAME_LENGTH {
            name.truncate(MAX_INDEX_NAME_LENGTH);
        }
        let sql = drop_index_if_exists_sql(&name);
        tx.execute_batch(&sql)?;
        report.push(SyncOperation::DropIndex { name });
    }

    Ok(())
}

/// Converts existing values when a field switches between single and multiple.
fn normalize_single_vs_multiple(
    tx: &Connection,
    old: &Collection,
    new: &Collection,
    report: &mut SyncReport,
) -> Result<(), SchemaError> {
    if new.is_view() {
        return Ok(());
    }

    let mut views: Vec<(String, String)> = Vec::new();
    let mut statement =
        tx.prepare("SELECT name, sql FROM sqlite_master WHERE type = 'view' AND sql IS NOT NULL")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        views.push(row?);
    }
    drop(statement);

    let mut views_dropped = false;

    for new_field in &new.fields {
        let Some(old_field) = old.field_by_id(&new_field.id) else {
            continue;
        };
        if !new_field.field_type.supports_multiple() || !old_field.field_type.supports_multiple() {
            continue;
        }
        let old_multiple = old_field.is_multiple();
        let new_multiple = new_field.is_multiple();
        if old_multiple == new_multiple {
            continue;
        }

        // Drop all views to prevent "error in view" during the column swap.
        if !views_dropped {
            for (name, _) in &views {
                tx.execute_batch(&format!("DROP VIEW IF EXISTS {}", quote_identifier(name)))?;
            }
            views_dropped = true;
        }

        let column = &new_field.name;
        let temp_name = format!("_{}{}", new_field.name, pseudorandom_string(5));

        let sql = rename_column_sql(&new.name, column, &temp_name);
        tx.execute_batch(&sql)?;

        let column_type = new_field.column_type()?;
        let sql = add_column_sql(&new.name, column, &column_type);
        tx.execute_batch(&sql)?;

        let copy_sql = if !old_multiple && new_multiple {
            format!(
                "UPDATE {} SET {} = (
                    CASE
                        WHEN COALESCE({}, '') = ''
                        THEN '[]'
                        ELSE (
                            CASE
                                WHEN json_valid({}) AND json_type({}) = 'array'
                                THEN {}
                                ELSE json_array({})
                            END
                        )
                    END
                )",
                quote_identifier(&new.name),
                quote_identifier(column),
                quote_identifier(&temp_name),
                quote_identifier(&temp_name),
                quote_identifier(&temp_name),
                quote_identifier(&temp_name),
                quote_identifier(&temp_name),
            )
        } else {
            format!(
                "UPDATE {} SET {} = (
                    CASE
                        WHEN COALESCE({}, '[]') = '[]'
                        THEN ''
                        ELSE (
                            CASE
                                WHEN json_valid({}) AND json_type({}) = 'array'
                                THEN COALESCE(json_extract({}, '$[#-1]'), '')
                                ELSE {}
                            END
                        )
                    END
                )",
                quote_identifier(&new.name),
                quote_identifier(column),
                quote_identifier(&temp_name),
                quote_identifier(&temp_name),
                quote_identifier(&temp_name),
                quote_identifier(&temp_name),
                quote_identifier(&temp_name),
            )
        };
        let rows_affected = tx.execute(&copy_sql, [])?;

        let sql = drop_column_sql(&new.name, &temp_name);
        tx.execute_batch(&sql)?;

        report.push(SyncOperation::NormalizeValues {
            table: new.name.clone(),
            column: column.clone(),
            to_multiple: new_multiple,
            rows_affected,
        });
    }

    if views_dropped {
        for (_, sql) in views {
            tx.execute_batch(&sql)?;
        }
    }

    Ok(())
}

fn sync_view(
    conn: &Connection,
    old: Option<&Collection>,
    new: &Collection,
) -> Result<SyncReport, SchemaError> {
    let query = new.view_query();
    crate::collection::validate_view_query(query).map_err(SchemaError::InvalidViewQuery)?;
    let query = query.trim().trim_end_matches(';').trim();

    let mut report = SyncReport::default();
    let tx = SchemaTransaction::begin(conn)?;

    if let Some(old) = old
        && old.is_view()
        && !old.name.eq_ignore_ascii_case(&new.name)
    {
        tx.execute_batch(&format!(
            "DROP VIEW IF EXISTS {}",
            quote_identifier(&old.name)
        ))?;
        report.push(SyncOperation::DropView {
            view: old.name.clone(),
        });
    }

    tx.execute_batch(&format!(
        "DROP VIEW IF EXISTS {}",
        quote_identifier(&new.name)
    ))?;

    let sql = format!(
        "CREATE VIEW {} AS SELECT * FROM ({})",
        quote_identifier(&new.name),
        query
    );
    tx.execute_batch(&sql)?;
    report.push(SyncOperation::CreateView {
        view: new.name.clone(),
    });

    tx.commit()?;
    Ok(report)
}

/// Drops the physical table or view backing a collection.
///
/// Views are dropped with `DROP VIEW`, tables with `DROP TABLE IF EXISTS`.
pub fn delete_table(conn: &Connection, name: &str) -> Result<(), SchemaError> {
    validate_identifier(name)?;
    let kind: Option<String> = conn
        .query_row(
            "SELECT type FROM sqlite_master WHERE type IN ('table', 'view') AND lower(name) = lower(?1) LIMIT 1",
            [name],
            |row| row.get(0),
        )
        .optional()?;

    let sql = match kind.as_deref() {
        // Views are not part of the T05 DDL surface; only tables use dbx.
        Some("view") => format!("DROP VIEW IF EXISTS {}", quote_identifier(name)),
        _ => drop_table_if_exists_sql(name),
    };
    conn.execute_batch(&sql)?;
    Ok(())
}

/// Deletes all rows from the collection table (`DELETE FROM`).
pub fn truncate_table(conn: &Connection, name: &str) -> Result<usize, SchemaError> {
    validate_identifier(name)?;
    let sql = truncate_table_sql(name);
    Ok(conn.execute(&sql, [])?)
}

/// Checks whether a table or view with the given name exists (case
/// insensitive).
pub fn table_exists(conn: &Connection, name: &str) -> Result<bool, SchemaError> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type IN ('table', 'view') AND lower(name) = lower(?1) LIMIT 1",
            [name],
            |row| row.get(0),
        )
        .optional()?;
    Ok(exists.is_some())
}

/// Returns the columns of a table or view.
pub fn table_columns(conn: &Connection, name: &str) -> Result<Vec<ColumnInfo>, SchemaError> {
    let mut statement =
        conn.prepare("SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_info(?1)")?;
    let rows = statement.query_map([name], |row| {
        Ok(ColumnInfo {
            name: row.get(0)?,
            column_type: row.get(1)?,
            not_null: row.get::<_, i64>(2)? != 0,
            default_value: row.get(3)?,
            primary_key: row.get::<_, i64>(4)? != 0,
        })
    })?;

    let mut columns = Vec::new();
    for row in rows {
        columns.push(row?);
    }
    Ok(columns)
}

/// Returns the indexes of a table.
pub fn table_indexes(conn: &Connection, name: &str) -> Result<Vec<TableIndexInfo>, SchemaError> {
    let mut statement = conn.prepare(
        "SELECT il.name, il.\"unique\", il.origin, sm.sql
         FROM pragma_index_list(?1) AS il
         LEFT JOIN sqlite_master AS sm ON sm.name = il.name AND sm.type = 'index'",
    )?;
    let rows = statement.query_map([name], |row| {
        Ok(TableIndexInfo {
            name: row.get(0)?,
            unique: row.get::<_, i64>(1)? != 0,
            origin: row.get(2)?,
            sql: row.get(3)?,
        })
    })?;

    let mut indexes = Vec::new();
    for row in rows {
        indexes.push(row?);
    }
    Ok(indexes)
}

/// Derives a view collection's fields from the actual SQLite view schema.
///
/// PocketBase derives the exact original field types by parsing the query
/// against the collections cache. Without an app here, this helper maps the
/// SQLite declared column types to fields and falls back to a `json` field
/// (PocketBase's `defaultViewField`).
///
/// The `id` column becomes the required text primary key field.
pub fn materialize_view_fields(
    conn: &Connection,
    collection: &mut Collection,
) -> Result<(), SchemaError> {
    let query = collection.view_query().trim().trim_end_matches(';').trim();
    crate::collection::validate_view_query(query).map_err(SchemaError::InvalidViewQuery)?;

    let temp_name = format!("_fb_view_{}", pseudorandom_string(6));
    let tx = SchemaTransaction::begin(conn)?;
    tx.execute_batch(&format!(
        "CREATE VIEW {} AS SELECT * FROM ({})",
        quote_identifier(&temp_name),
        query
    ))?;
    let columns = table_columns(&tx, &temp_name)?;
    tx.execute_batch(&format!(
        "DROP VIEW IF EXISTS {}",
        quote_identifier(&temp_name)
    ))?;
    tx.commit()?;

    let mut fields = Vec::with_capacity(columns.len());
    for column in columns {
        let mut field = view_field_for_column(&column);
        field.id = crate::util::field_id_checksum(field.field_type.as_str(), &column.name);
        fields.push(field);
    }
    collection.fields = fields;
    Ok(())
}

fn view_field_for_column(column: &ColumnInfo) -> Field {
    if column.name == "id" {
        return Field::text("id")
            .with_system(true)
            .with_required(true)
            .with_option("primaryKey", serde_json::json!(true))
            .with_option(
                "pattern",
                serde_json::json!(crate::collection::DEFAULT_RECORD_ID_PATTERN),
            );
    }

    let declared = column.column_type.to_ascii_uppercase();
    if declared.contains("INT") {
        Field::number(&column.name).with_option("onlyInt", serde_json::json!(true))
    } else if declared.contains("REAL") || declared.contains("FLOA") || declared.contains("DOUB") {
        Field::number(&column.name)
    } else if declared.contains("BOOL") {
        Field::bool(&column.name)
    } else if declared.contains("JSON") {
        Field::json(&column.name)
    } else if declared.contains("TEXT") || declared.contains("CHAR") || declared.contains("CLOB") {
        Field::text(&column.name)
    } else if declared.contains("BLOB") {
        Field::json(&column.name)
    } else {
        // PocketBase's `defaultViewField` fallback.
        Field::json(&column.name)
    }
}

fn run_optimize(conn: &Connection) {
    // Matches PocketBase's post-sync `PRAGMA optimize`; failures are harmless.
    let _ = conn.execute_batch("PRAGMA optimize");
}

/// Returns the SQL DDL that [`sync_table`] would create for a fresh collection.
///
/// Useful for tests and diagnostics; it does not touch the database.
pub fn create_table_sql(collection: &Collection) -> Result<String, SchemaError> {
    if collection.is_view() {
        return Ok(format!(
            "CREATE VIEW {} AS SELECT * FROM ({})",
            quote_identifier(&collection.name),
            collection.view_query().trim().trim_end_matches(';').trim()
        ));
    }

    let columns = sorted_columns(collection)?;
    Ok(create_table_statement(
        &columns,
        &quote_identifier(&collection.name),
        Some(&collection.name),
    ))
}

/// The `FieldType`s supported by the physical sync.
pub fn is_supported_field_type(field_type: FieldType) -> bool {
    matches!(
        field_type,
        FieldType::Text
            | FieldType::Number
            | FieldType::Bool
            | FieldType::Email
            | FieldType::Url
            | FieldType::Date
            | FieldType::Autodate
            | FieldType::Select
            | FieldType::File
            | FieldType::Relation
            | FieldType::Json
            | FieldType::Editor
            | FieldType::GeoPoint
            | FieldType::Password
    )
}

/// Returns `true` when the collection uses a physical SQL table.
pub fn has_records_table(collection: &Collection) -> bool {
    matches!(
        collection.collection_type,
        CollectionType::Base | CollectionType::Auth
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every migrated statement keeps its pre-migration text byte for byte.
    #[test]
    fn dbx_helpers_render_pocketbase_backticks() {
        assert_eq!(
            rename_table_sql("posts", "articles"),
            "ALTER TABLE `posts` RENAME TO `articles`"
        );
        assert_eq!(
            drop_column_sql("posts", "title"),
            "ALTER TABLE `posts` DROP COLUMN `title`"
        );
        assert_eq!(
            rename_column_sql("posts", "title", "name"),
            "ALTER TABLE `posts` RENAME COLUMN `title` TO `name`"
        );
        assert_eq!(
            add_column_sql("posts", "body", "TEXT DEFAULT '' NOT NULL"),
            "ALTER TABLE `posts` ADD COLUMN `body` TEXT DEFAULT '' NOT NULL"
        );
        assert_eq!(
            create_unique_index_sql("idx_posts_slug", "posts", "slug"),
            "CREATE UNIQUE INDEX `idx_posts_slug` ON `posts` (`slug`)"
        );
        assert_eq!(truncate_table_sql("posts"), "DELETE FROM `posts`");
        assert_eq!(
            drop_table_if_exists_sql("posts"),
            "DROP TABLE IF EXISTS `posts`"
        );
        assert_eq!(
            drop_index_if_exists_sql("idx_posts_title"),
            "DROP INDEX IF EXISTS `idx_posts_title`"
        );
    }

    /// The helper output can contain quoted identifiers and single-quoted
    /// literals; only the identifiers are re-quoted.
    #[test]
    fn requoting_keeps_literals_and_escapes_identifiers() {
        let ddl = Ddl {
            sql: r#"ALTER TABLE "a""b" ADD COLUMN "c`d" JSON DEFAULT '{"x":1}'"#.to_owned(),
        };
        assert_eq!(
            pocketbase_ddl(&ddl),
            r#"ALTER TABLE `a"b` ADD COLUMN `c``d` JSON DEFAULT '{"x":1}'"#
        );
    }

    /// Non-verbatim names keep the pre-migration quoting instead of the helper
    /// trimming them (PocketBase quotes the stored name as-is).
    #[test]
    fn non_verbatim_names_fall_back_to_verbatim_quoting() {
        assert_eq!(
            rename_table_sql(" posts", "articles"),
            "ALTER TABLE ` posts` RENAME TO `articles`"
        );
        assert_eq!(
            drop_column_sql("posts", "title "),
            "ALTER TABLE `posts` DROP COLUMN `title `"
        );
        assert_eq!(
            drop_index_if_exists_sql("idx "),
            "DROP INDEX IF EXISTS `idx `"
        );
    }
}
