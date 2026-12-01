//! DDL and schema helpers matching the dbx surface (`CreateTable`,
//! `AddColumn`, `CreateIndex`, ...).
//!
//! Every table, column and index identifier is passed through
//! [`crate::quote_identifier`]. Column types and constraint fragments are
//! **raw SQL** supplied by the caller: the `type_sql` argument of
//! [`ColumnDef::new`] and the argument of [`ColumnDef::default_sql`] are
//! inserted verbatim. That is a deliberate trust boundary inherited from dbx;
//! never build those strings from untrusted values.
//!
//! SQLite does not support bound parameters in DDL, so [`Ddl`] carries only SQL
//! text. Defaults are therefore literal SQL expressions such as `''`, `0`,
//! `CURRENT_TIMESTAMP` or `(datetime('now'))`, not values.
//!
//! # SQLite limitations
//!
//! SQLite's `ALTER TABLE` supports only rename-table, rename-column,
//! add-column and drop-column. It cannot add or drop primary-key or
//! foreign-key constraints, and it cannot change an existing column's type,
//! nullability or default in place. The dbx-shaped helpers for those
//! operations return [`DbxError::UnsupportedDdl`] and describe the table
//! rebuild that SQLite requires instead of emitting SQL that would be rejected.
//!
//! ```
//! use ferrobase_dbx::{ColumnDef, create_table};
//!
//! let ddl = create_table("posts")
//!     .column(ColumnDef::new("id", "TEXT").primary_key().not_null())
//!     .column(ColumnDef::new("title", "TEXT").not_null().default_sql("''"))
//!     .build()
//!     .unwrap();
//! assert_eq!(
//!     ddl.sql,
//!     r#"CREATE TABLE "posts" ("id" TEXT PRIMARY KEY NOT NULL, "title" TEXT NOT NULL DEFAULT '')"#
//! );
//! ```

use std::collections::HashSet;
use std::fmt;

use crate::error::{DbxError, Result};
use crate::expression::{SqlExpr, quote_identifier};

/// A rendered DDL statement.
///
/// Identifiers are quoted and there are no bind values: SQLite rejects
/// parameters in DDL statements, so the statement is complete as written.
#[must_use = "DDL statements do nothing unless executed"]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ddl {
    /// The rendered SQL statement.
    pub sql: String,
}

impl Ddl {
    /// View the statement as a parameterless [`SqlExpr`].
    pub fn to_sql_expr(&self) -> SqlExpr {
        SqlExpr::new(self.sql.clone(), Vec::new())
    }
}

impl fmt::Display for Ddl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.sql)
    }
}

impl AsRef<str> for Ddl {
    fn as_ref(&self) -> &str {
        &self.sql
    }
}

/// A typed column definition.
///
/// `type_sql` is raw SQL (for example `"TEXT"`, `"INTEGER"` or
/// `"TEXT COLLATE NOCASE"`). The boolean flags add the corresponding
/// constraints, and [`Self::default_sql`] adds a raw `DEFAULT` expression.
///
/// ```
/// use ferrobase_dbx::ColumnDef;
///
/// let column = ColumnDef::new("title", "TEXT")
///     .not_null()
///     .default_sql("''");
/// ```
#[must_use = "column definitions do nothing unless added to a table"]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnDef {
    name: String,
    type_sql: String,
    not_null: bool,
    primary_key: bool,
    unique: bool,
    default_sql: Option<String>,
}

impl ColumnDef {
    /// Create a column with a quoted name and a raw SQL type.
    pub fn new(name: impl Into<String>, type_sql: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            type_sql: type_sql.into(),
            not_null: false,
            primary_key: false,
            unique: false,
            default_sql: None,
        }
    }

    /// Add a `NOT NULL` constraint.
    pub fn not_null(mut self) -> Self {
        self.not_null = true;
        self
    }

    /// Mark the column as the table's primary key.
    ///
    /// SQLite allows only one primary key per table; [`CreateTable::build`]
    /// rejects a column-level key combined with [`CreateTable::primary_key`].
    pub fn primary_key(mut self) -> Self {
        self.primary_key = true;
        self
    }

    /// Add a `UNIQUE` constraint.
    pub fn unique(mut self) -> Self {
        self.unique = true;
        self
    }

    /// Add a raw SQL `DEFAULT` expression.
    ///
    /// The argument is inserted verbatim after `DEFAULT`, so string literals
    /// must include their own quotes and escape embedded quotes (`'O''Reilly'`).
    /// Use `(datetime('now'))` for expression defaults. Values are **not**
    /// bound: SQLite does not accept parameters in DDL.
    pub fn default_sql(mut self, default_sql: impl Into<String>) -> Self {
        self.default_sql = Some(default_sql.into());
        self
    }

    /// The column name as supplied to [`Self::new`].
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The raw SQL type as supplied to [`Self::new`].
    pub fn type_sql(&self) -> &str {
        &self.type_sql
    }

    fn render(&self) -> Result<String> {
        let name = require_non_empty(&self.name, "column name")?;
        let type_sql = require_non_empty(&self.type_sql, "column type")?;

        let mut definition = format!("{} {type_sql}", quote_identifier(name));
        if self.primary_key {
            definition.push_str(" PRIMARY KEY");
        }
        if self.not_null {
            definition.push_str(" NOT NULL");
        }
        if self.unique {
            definition.push_str(" UNIQUE");
        }
        if let Some(default_sql) = &self.default_sql {
            let default_sql = require_non_empty(default_sql, "column default")?;
            definition.push_str(" DEFAULT ");
            definition.push_str(default_sql);
        }
        Ok(definition)
    }
}

/// A referential action for a foreign key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignKeyAction {
    /// `ON DELETE/UPDATE NO ACTION`.
    NoAction,
    /// `ON DELETE/UPDATE RESTRICT`.
    Restrict,
    /// `ON DELETE/UPDATE SET NULL`.
    SetNull,
    /// `ON DELETE/UPDATE SET DEFAULT`.
    SetDefault,
    /// `ON DELETE/UPDATE CASCADE`.
    Cascade,
}

impl ForeignKeyAction {
    fn as_sql(self) -> &'static str {
        match self {
            Self::NoAction => "NO ACTION",
            Self::Restrict => "RESTRICT",
            Self::SetNull => "SET NULL",
            Self::SetDefault => "SET DEFAULT",
            Self::Cascade => "CASCADE",
        }
    }
}

/// A table-level foreign-key constraint.
///
/// Foreign keys can only be declared when the table is created; see
/// [`add_foreign_key`] for the SQLite limitation on existing tables.
#[must_use = "foreign keys do nothing unless added to a table"]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKeyDef {
    columns: Vec<String>,
    ref_table: String,
    ref_columns: Vec<String>,
    on_delete: Option<ForeignKeyAction>,
    on_update: Option<ForeignKeyAction>,
}

impl ForeignKeyDef {
    /// Reference `ref_columns` of `ref_table` from `columns`.
    ///
    /// The number of local and referenced columns must match; that is checked
    /// when the table is built.
    pub fn new<I, S, R, U>(columns: I, ref_table: &str, ref_columns: R) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
        R: IntoIterator<Item = U>,
        U: AsRef<str>,
    {
        Self {
            columns: columns
                .into_iter()
                .map(|column| column.as_ref().to_owned())
                .collect(),
            ref_table: ref_table.to_owned(),
            ref_columns: ref_columns
                .into_iter()
                .map(|column| column.as_ref().to_owned())
                .collect(),
            on_delete: None,
            on_update: None,
        }
    }

    /// Set the `ON DELETE` action.
    pub fn on_delete(mut self, action: ForeignKeyAction) -> Self {
        self.on_delete = Some(action);
        self
    }

    /// Set the `ON UPDATE` action.
    pub fn on_update(mut self, action: ForeignKeyAction) -> Self {
        self.on_update = Some(action);
        self
    }

    fn render(&self) -> Result<String> {
        let local = quote_column_list(&self.columns, "foreign key column")?;
        if local.is_empty() {
            return Err(DbxError::InvalidDdl(
                "foreign key must reference at least one column".into(),
            ));
        }
        let remote = quote_column_list(&self.ref_columns, "referenced column")?;
        if remote.is_empty() {
            return Err(DbxError::InvalidDdl(
                "foreign key must reference at least one column".into(),
            ));
        }
        if local.len() != remote.len() {
            return Err(DbxError::InvalidDdl(format!(
                "foreign key has {} local column(s) but {} referenced column(s)",
                local.len(),
                remote.len()
            )));
        }
        let ref_table = require_non_empty(&self.ref_table, "referenced table name")?;

        let mut sql = format!(
            "FOREIGN KEY ({}) REFERENCES {} ({})",
            local.join(", "),
            quote_identifier(ref_table),
            remote.join(", ")
        );
        if let Some(action) = self.on_delete {
            sql.push_str(" ON DELETE ");
            sql.push_str(action.as_sql());
        }
        if let Some(action) = self.on_update {
            sql.push_str(" ON UPDATE ");
            sql.push_str(action.as_sql());
        }
        Ok(sql)
    }
}

/// `CREATE TABLE` builder.
///
/// ```
/// use ferrobase_dbx::{ColumnDef, create_table};
///
/// let ddl = create_table("posts")
///     .column(ColumnDef::new("id", "TEXT").primary_key())
///     .column(ColumnDef::new("title", "TEXT").not_null().default_sql("''"))
///     .build()
///     .unwrap();
/// assert!(ddl.sql.starts_with(r#"CREATE TABLE "posts""#));
/// ```
#[must_use = "table definitions do nothing unless built"]
#[derive(Debug, Clone, Default)]
pub struct CreateTable {
    name: String,
    if_not_exists: bool,
    columns: Vec<ColumnDef>,
    table_primary_key: Option<Vec<String>>,
    foreign_keys: Vec<ForeignKeyDef>,
}

impl CreateTable {
    /// Add one column definition.
    pub fn column(mut self, column: ColumnDef) -> Self {
        self.columns.push(column);
        self
    }

    /// Add several column definitions.
    pub fn columns<I>(mut self, columns: I) -> Self
    where
        I: IntoIterator<Item = ColumnDef>,
    {
        self.columns.extend(columns);
        self
    }

    /// Add a table-level `PRIMARY KEY (...)` constraint.
    ///
    /// Calling this more than once extends the composite key. The column names
    /// must exist in the table and cannot be combined with a column-level
    /// primary key.
    pub fn primary_key<I, S>(mut self, columns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let columns = columns.into_iter().map(|column| column.as_ref().to_owned());
        match &mut self.table_primary_key {
            Some(existing) => existing.extend(columns),
            slot @ None => *slot = Some(columns.collect()),
        }
        self
    }

    /// Add a table-level foreign-key constraint.
    pub fn foreign_key(mut self, foreign_key: ForeignKeyDef) -> Self {
        self.foreign_keys.push(foreign_key);
        self
    }

    /// Emit `CREATE TABLE IF NOT EXISTS`.
    pub fn if_not_exists(mut self) -> Self {
        self.if_not_exists = true;
        self
    }

    /// Validate the definition and render the `CREATE TABLE` statement.
    pub fn build(self) -> Result<Ddl> {
        let Self {
            name,
            if_not_exists,
            columns,
            table_primary_key,
            foreign_keys,
        } = self;

        let name = require_non_empty(&name, "table name")?;
        if columns.is_empty() {
            return Err(DbxError::InvalidDdl(
                "table must define at least one column".into(),
            ));
        }

        let mut column_names = HashSet::with_capacity(columns.len());
        for column in &columns {
            let column_name = require_non_empty(&column.name, "column name")?;
            if !column_names.insert(column_name.to_ascii_lowercase()) {
                return Err(DbxError::InvalidDdl(format!(
                    "duplicate column name `{column_name}`"
                )));
            }
        }

        let column_primary_keys = columns.iter().filter(|column| column.primary_key).count();
        if column_primary_keys > 1 {
            return Err(DbxError::InvalidDdl(
                "SQLite allows only one PRIMARY KEY per table".into(),
            ));
        }
        if column_primary_keys > 0 && table_primary_key.is_some() {
            return Err(DbxError::InvalidDdl(
                "declare the primary key on a column or on the table, not both".into(),
            ));
        }

        if let Some(table_primary_key) = &table_primary_key {
            if table_primary_key.is_empty() {
                return Err(DbxError::InvalidDdl(
                    "table primary key must list at least one column".into(),
                ));
            }
            let mut seen = HashSet::with_capacity(table_primary_key.len());
            for column in table_primary_key {
                let column = require_non_empty(column, "primary key column")?;
                if !seen.insert(column.to_ascii_lowercase()) {
                    return Err(DbxError::InvalidDdl(format!(
                        "duplicate primary key column `{column}`"
                    )));
                }
                if !column_names.contains(&column.to_ascii_lowercase()) {
                    return Err(DbxError::InvalidDdl(format!(
                        "primary key references unknown column `{column}`"
                    )));
                }
            }
        }

        let mut definitions = Vec::with_capacity(
            columns.len() + if table_primary_key.is_some() { 1 } else { 0 } + foreign_keys.len(),
        );
        for column in &columns {
            definitions.push(column.render()?);
        }
        if let Some(table_primary_key) = &table_primary_key {
            let quoted = quote_column_list(table_primary_key, "primary key column")?;
            definitions.push(format!("PRIMARY KEY ({})", quoted.join(", ")));
        }
        for foreign_key in &foreign_keys {
            for column in &foreign_key.columns {
                let column = require_non_empty(column, "foreign key column")?;
                if !column_names.contains(&column.to_ascii_lowercase()) {
                    return Err(DbxError::InvalidDdl(format!(
                        "foreign key references unknown column `{column}`"
                    )));
                }
            }
            definitions.push(foreign_key.render()?);
        }

        let mut sql = String::from("CREATE TABLE ");
        if if_not_exists {
            sql.push_str("IF NOT EXISTS ");
        }
        sql.push_str(&quote_identifier(name));
        sql.push_str(" (");
        sql.push_str(&definitions.join(", "));
        sql.push(')');
        Ok(Ddl { sql })
    }
}

/// Build a `CREATE TABLE` statement; add columns and constraints before
/// calling [`CreateTable::build`].
pub fn create_table(name: impl Into<String>) -> CreateTable {
    CreateTable {
        name: name.into(),
        ..CreateTable::default()
    }
}

/// `ALTER TABLE <old> RENAME TO <new>`.
pub fn rename_table(old_name: &str, new_name: &str) -> Ddl {
    Ddl {
        sql: format!(
            "ALTER TABLE {} RENAME TO {}",
            quote_identifier(old_name.trim()),
            quote_identifier(new_name.trim())
        ),
    }
}

/// `DROP TABLE <table>`.
pub fn drop_table(table: &str) -> Ddl {
    Ddl {
        sql: format!("DROP TABLE {}", quote_identifier(table.trim())),
    }
}

/// Empty a table.
///
/// SQLite has no `TRUNCATE`, so this renders `DELETE FROM <table>`. The table
/// and its schema remain in place.
pub fn truncate_table(table: &str) -> Ddl {
    Ddl {
        sql: format!("DELETE FROM {}", quote_identifier(table.trim())),
    }
}

/// `ALTER TABLE <table> ADD COLUMN <definition>`.
///
/// SQLite restricts `ADD COLUMN`: the new column cannot be `PRIMARY KEY` or
/// `UNIQUE`, a `NOT NULL` column needs a non-`NULL` default, and the default
/// cannot be `CURRENT_TIME`, `CURRENT_DATE`, `CURRENT_TIMESTAMP` or a
/// parenthesized expression. Those combinations return
/// [`DbxError::UnsupportedDdl`] or [`DbxError::InvalidDdl`] instead of SQL that
/// SQLite would reject; rebuild the table to add such a column.
pub fn add_column(table: &str, column: ColumnDef) -> Result<Ddl> {
    let table = require_non_empty(table, "table name")?;
    let definition = column.render()?;

    if column.primary_key {
        return Err(unsupported_alter(
            "add a PRIMARY KEY column",
            "declare the primary key when creating the table",
        ));
    }
    if column.unique {
        return Err(unsupported_alter(
            "add a UNIQUE column",
            "create a unique index after adding the column",
        ));
    }
    if column.not_null {
        match column.default_sql.as_deref().map(str::trim) {
            None => {
                return Err(DbxError::InvalidDdl(
                    "SQLite requires a non-NULL default when adding a NOT NULL column".into(),
                ));
            }
            Some(default) if default.eq_ignore_ascii_case("NULL") => {
                return Err(DbxError::InvalidDdl(
                    "SQLite requires a non-NULL default when adding a NOT NULL column".into(),
                ));
            }
            Some(_) => {}
        }
    }
    if let Some(default) = column.default_sql.as_deref() {
        let default = default.trim();
        if default.starts_with('(') {
            return Err(unsupported_alter(
                "add a column with a parenthesized DEFAULT expression",
                "rebuild the table",
            ));
        }
        if matches!(
            default.to_ascii_uppercase().as_str(),
            "CURRENT_TIME" | "CURRENT_DATE" | "CURRENT_TIMESTAMP"
        ) {
            return Err(unsupported_alter(
                "add a column with a CURRENT_* DEFAULT",
                "rebuild the table or set the value from the application",
            ));
        }
    }

    Ok(Ddl {
        sql: format!(
            "ALTER TABLE {} ADD COLUMN {definition}",
            quote_identifier(table)
        ),
    })
}

/// `ALTER TABLE <table> DROP COLUMN <column>`.
///
/// Requires SQLite >= 3.35; the bundled SQLite used by Ferrobase satisfies
/// that. Dropping a column that is part of an index, primary key or constraint
/// is rejected by SQLite itself.
pub fn drop_column(table: &str, column: &str) -> Ddl {
    Ddl {
        sql: format!(
            "ALTER TABLE {} DROP COLUMN {}",
            quote_identifier(table.trim()),
            quote_identifier(column.trim())
        ),
    }
}

/// `ALTER TABLE <table> RENAME COLUMN <old> TO <new>`.
pub fn rename_column(table: &str, old_name: &str, new_name: &str) -> Ddl {
    Ddl {
        sql: format!(
            "ALTER TABLE {} RENAME COLUMN {} TO {}",
            quote_identifier(table.trim()),
            quote_identifier(old_name.trim()),
            quote_identifier(new_name.trim())
        ),
    }
}

/// A change to an existing column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColumnAlteration {
    /// Rename the column. Supported by SQLite.
    RenameTo(String),
    /// Change the declared type. SQLite cannot do this in place.
    SetType(String),
    /// Add `NOT NULL`. SQLite cannot do this in place.
    SetNotNull,
    /// Remove `NOT NULL`. SQLite cannot do this in place.
    DropNotNull,
    /// Change the `DEFAULT`. SQLite cannot do this in place.
    SetDefault(String),
    /// Remove the `DEFAULT`. SQLite cannot do this in place.
    DropDefault,
}

impl ColumnAlteration {
    fn unsupported_description(&self) -> &'static str {
        match self {
            Self::RenameTo(_) => "rename a column",
            Self::SetType(_) => "change a column type",
            Self::SetNotNull => "add NOT NULL to an existing column",
            Self::DropNotNull => "drop NOT NULL from an existing column",
            Self::SetDefault(_) => "change a column default",
            Self::DropDefault => "drop a column default",
        }
    }
}

/// Alter an existing column.
///
/// SQLite only supports [`ColumnAlteration::RenameTo`] in place (the same
/// operation as [`rename_column`]). The other variants return
/// [`DbxError::UnsupportedDdl`] because SQLite requires the table to be
/// rebuilt (create a replacement table, copy the rows, drop the old table and
/// rename the replacement).
pub fn alter_column(table: &str, column: &str, alteration: ColumnAlteration) -> Result<Ddl> {
    let table = require_non_empty(table, "table name")?;
    let column = require_non_empty(column, "column name")?;

    match alteration {
        ColumnAlteration::RenameTo(new_name) => {
            let new_name = require_non_empty(&new_name, "new column name")?;
            Ok(Ddl {
                sql: format!(
                    "ALTER TABLE {} RENAME COLUMN {} TO {}",
                    quote_identifier(table),
                    quote_identifier(column),
                    quote_identifier(new_name)
                ),
            })
        }
        other => Err(unsupported_alter(
            other.unsupported_description(),
            "rebuild the table",
        )),
    }
}

/// SQLite limitation: `ALTER TABLE` cannot add a primary-key constraint to an
/// existing table.
///
/// Declare it when creating the table with [`CreateTable::primary_key`], or
/// rebuild the table (create a replacement, copy the rows, drop the old table
/// and rename the replacement). This helper always returns
/// [`DbxError::UnsupportedDdl`] so the limitation is explicit instead of
/// producing a statement SQLite would reject.
pub fn add_primary_key(_table: &str, _name: &str, _columns: &[&str]) -> Result<Ddl> {
    Err(unsupported_alter(
        "add a PRIMARY KEY constraint",
        "declare it when creating the table",
    ))
}

/// SQLite limitation: `ALTER TABLE` cannot drop a primary-key constraint.
///
/// Rebuild the table without the key. This helper always returns
/// [`DbxError::UnsupportedDdl`] so the limitation is explicit.
pub fn drop_primary_key(_table: &str, _name: &str) -> Result<Ddl> {
    Err(unsupported_alter(
        "drop a PRIMARY KEY constraint",
        "rebuild the table",
    ))
}

/// SQLite limitation: `ALTER TABLE` cannot add a foreign-key constraint to an
/// existing table.
///
/// Declare it when creating the table with [`CreateTable::foreign_key`], or
/// rebuild the table. This helper always returns [`DbxError::UnsupportedDdl`].
pub fn add_foreign_key(_table: &str, _name: &str, _foreign_key: ForeignKeyDef) -> Result<Ddl> {
    Err(unsupported_alter(
        "add a FOREIGN KEY constraint",
        "declare it when creating the table",
    ))
}

/// SQLite limitation: `ALTER TABLE` cannot drop a foreign-key constraint.
///
/// Rebuild the table without the constraint. This helper always returns
/// [`DbxError::UnsupportedDdl`].
pub fn drop_foreign_key(_table: &str, _name: &str) -> Result<Ddl> {
    Err(unsupported_alter(
        "drop a FOREIGN KEY constraint",
        "rebuild the table",
    ))
}

/// `CREATE INDEX <name> ON <table> (<columns>)`.
///
/// Column names are identifiers and are quoted; index expressions and
/// `COLLATE` clauses are not supported here.
pub fn create_index(name: &str, table: &str, columns: &[&str]) -> Result<Ddl> {
    create_index_inner(name, table, columns, false)
}

/// `CREATE UNIQUE INDEX <name> ON <table> (<columns>)`.
pub fn create_unique_index(name: &str, table: &str, columns: &[&str]) -> Result<Ddl> {
    create_index_inner(name, table, columns, true)
}

/// `DROP INDEX <name>`.
pub fn drop_index(name: &str) -> Ddl {
    Ddl {
        sql: format!("DROP INDEX {}", quote_identifier(name.trim())),
    }
}

fn create_index_inner(name: &str, table: &str, columns: &[&str], unique: bool) -> Result<Ddl> {
    let name = require_non_empty(name, "index name")?;
    let table = require_non_empty(table, "table name")?;
    let columns = quote_column_list(columns.iter().copied(), "index column")?;
    if columns.is_empty() {
        return Err(DbxError::InvalidDdl(
            "index must reference at least one column".into(),
        ));
    }

    let mut sql = String::from("CREATE ");
    if unique {
        sql.push_str("UNIQUE ");
    }
    sql.push_str("INDEX ");
    sql.push_str(&quote_identifier(name));
    sql.push_str(" ON ");
    sql.push_str(&quote_identifier(table));
    sql.push_str(" (");
    sql.push_str(&columns.join(", "));
    sql.push(')');
    Ok(Ddl { sql })
}

fn require_non_empty<'a>(value: &'a str, description: &str) -> Result<&'a str> {
    let value = value.trim();
    if value.is_empty() {
        Err(DbxError::InvalidDdl(format!(
            "{description} must not be empty"
        )))
    } else {
        Ok(value)
    }
}

fn quote_column_list<I, S>(columns: I, description: &str) -> Result<Vec<String>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut quoted = Vec::new();
    for column in columns {
        let column = require_non_empty(column.as_ref(), description)?;
        quoted.push(quote_identifier(column));
    }
    Ok(quoted)
}

fn unsupported_alter(operation: &str, alternative: &str) -> DbxError {
    DbxError::UnsupportedDdl(format!(
        "SQLite cannot {operation} with ALTER TABLE; {alternative} instead"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_table_renders_quoted_columns_and_constraints() {
        let ddl = create_table("posts")
            .column(ColumnDef::new("id", "TEXT").primary_key().not_null())
            .column(ColumnDef::new("title", "TEXT").not_null().default_sql("''"))
            .column(ColumnDef::new("slug", "TEXT").unique())
            .build()
            .unwrap();
        assert_eq!(
            ddl.sql,
            r#"CREATE TABLE "posts" ("id" TEXT PRIMARY KEY NOT NULL, "title" TEXT NOT NULL DEFAULT '', "slug" TEXT UNIQUE)"#
        );
        assert!(ddl.to_sql_expr().params.is_empty());
    }

    #[test]
    fn create_table_renders_table_level_key_and_foreign_keys() {
        let ddl = create_table("memberships")
            .columns([
                ColumnDef::new("user_id", "TEXT").not_null(),
                ColumnDef::new("team_id", "TEXT").not_null(),
            ])
            .primary_key(["user_id", "team_id"])
            .foreign_key(
                ForeignKeyDef::new(["user_id"], "users", ["id"])
                    .on_delete(ForeignKeyAction::Cascade),
            )
            .build()
            .unwrap();
        assert_eq!(
            ddl.sql,
            r#"CREATE TABLE "memberships" ("user_id" TEXT NOT NULL, "team_id" TEXT NOT NULL, PRIMARY KEY ("user_id", "team_id"), FOREIGN KEY ("user_id") REFERENCES "users" ("id") ON DELETE CASCADE)"#
        );
    }

    #[test]
    fn create_table_validation_rejects_invalid_definitions() {
        assert!(matches!(
            create_table("t").build(),
            Err(DbxError::InvalidDdl(_))
        ));
        assert!(matches!(
            create_table("t")
                .column(ColumnDef::new("a", "TEXT"))
                .column(ColumnDef::new("A", "INTEGER"))
                .build(),
            Err(DbxError::InvalidDdl(_))
        ));
        assert!(matches!(
            create_table("t")
                .column(ColumnDef::new("a", "TEXT").primary_key())
                .primary_key(["a"])
                .build(),
            Err(DbxError::InvalidDdl(_))
        ));
        assert!(matches!(
            create_table("t")
                .column(ColumnDef::new("a", "TEXT").primary_key())
                .column(ColumnDef::new("b", "TEXT").primary_key())
                .build(),
            Err(DbxError::InvalidDdl(_))
        ));
        assert!(matches!(
            create_table("t")
                .column(ColumnDef::new("a", "TEXT"))
                .primary_key(["missing"])
                .build(),
            Err(DbxError::InvalidDdl(_))
        ));
        assert!(matches!(
            create_table("t")
                .column(ColumnDef::new("a", "TEXT"))
                .primary_key(std::iter::empty::<&str>())
                .build(),
            Err(DbxError::InvalidDdl(_))
        ));
    }

    #[test]
    fn simple_table_helpers_render() {
        assert_eq!(
            rename_table("posts", "articles").sql,
            r#"ALTER TABLE "posts" RENAME TO "articles""#
        );
        assert_eq!(drop_table("posts").sql, r#"DROP TABLE "posts""#);
        assert_eq!(truncate_table("posts").sql, r#"DELETE FROM "posts""#);
        assert_eq!(
            drop_column("posts", "title").sql,
            r#"ALTER TABLE "posts" DROP COLUMN "title""#
        );
        assert_eq!(
            rename_column("posts", "title", "name").sql,
            r#"ALTER TABLE "posts" RENAME COLUMN "title" TO "name""#
        );
        assert_eq!(
            drop_index("idx_posts_title").sql,
            r#"DROP INDEX "idx_posts_title""#
        );
    }

    #[test]
    fn add_column_renders_and_enforces_sqlite_rules() {
        let ddl = add_column(
            "posts",
            ColumnDef::new("views", "INTEGER")
                .not_null()
                .default_sql("0"),
        )
        .unwrap();
        assert_eq!(
            ddl.sql,
            r#"ALTER TABLE "posts" ADD COLUMN "views" INTEGER NOT NULL DEFAULT 0"#
        );

        assert!(matches!(
            add_column("posts", ColumnDef::new("id", "TEXT").primary_key()),
            Err(DbxError::UnsupportedDdl(_))
        ));
        assert!(matches!(
            add_column("posts", ColumnDef::new("slug", "TEXT").unique()),
            Err(DbxError::UnsupportedDdl(_))
        ));
        assert!(matches!(
            add_column("posts", ColumnDef::new("x", "TEXT").not_null()),
            Err(DbxError::InvalidDdl(_))
        ));
        assert!(matches!(
            add_column(
                "posts",
                ColumnDef::new("x", "TEXT").not_null().default_sql("NULL")
            ),
            Err(DbxError::InvalidDdl(_))
        ));
        assert!(matches!(
            add_column(
                "posts",
                ColumnDef::new("x", "TEXT").default_sql("CURRENT_TIMESTAMP")
            ),
            Err(DbxError::UnsupportedDdl(_))
        ));
        assert!(matches!(
            add_column(
                "posts",
                ColumnDef::new("x", "TEXT").default_sql("(datetime('now'))")
            ),
            Err(DbxError::UnsupportedDdl(_))
        ));
    }

    #[test]
    fn alter_column_supports_rename_and_explains_the_rest() {
        let ddl =
            alter_column("posts", "title", ColumnAlteration::RenameTo("name".into())).unwrap();
        assert_eq!(
            ddl.sql,
            r#"ALTER TABLE "posts" RENAME COLUMN "title" TO "name""#
        );

        for alteration in [
            ColumnAlteration::SetType("TEXT".into()),
            ColumnAlteration::SetNotNull,
            ColumnAlteration::DropNotNull,
            ColumnAlteration::SetDefault("''".into()),
            ColumnAlteration::DropDefault,
        ] {
            let error = alter_column("posts", "title", alteration).unwrap_err();
            assert!(matches!(error, DbxError::UnsupportedDdl(_)));
            assert!(error.to_string().contains("rebuild the table"));
        }
    }

    #[test]
    fn unsupported_constraint_alters_are_explicit() {
        let errors = [
            add_primary_key("posts", "pk_posts", &["id"]),
            drop_primary_key("posts", "pk_posts"),
            add_foreign_key(
                "posts",
                "fk_posts_author",
                ForeignKeyDef::new(["author"], "users", ["id"]),
            ),
            drop_foreign_key("posts", "fk_posts_author"),
        ];
        for error in errors {
            let error = error.unwrap_err();
            assert!(matches!(error, DbxError::UnsupportedDdl(_)));
            assert!(error.to_string().contains("SQLite cannot"));
        }
    }

    #[test]
    fn indexes_render_and_reject_empty_columns() {
        assert_eq!(
            create_index("idx_posts_title", "posts", &["title"])
                .unwrap()
                .sql,
            r#"CREATE INDEX "idx_posts_title" ON "posts" ("title")"#
        );
        assert_eq!(
            create_unique_index("uidx_posts_slug", "posts", &["slug", "title"])
                .unwrap()
                .sql,
            r#"CREATE UNIQUE INDEX "uidx_posts_slug" ON "posts" ("slug", "title")"#
        );
        assert!(matches!(
            create_index("idx_empty", "posts", &[]),
            Err(DbxError::InvalidDdl(_))
        ));
    }
}
