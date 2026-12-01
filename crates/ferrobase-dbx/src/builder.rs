//! The `Builder` trait and the SQLite dialect hooks.
//!
//! [`Builder`] is the Rust equivalent of Go dbx's `dbx.Builder`: it creates
//! SELECT, INSERT, UPSERT, UPDATE, DELETE and raw queries without executing
//! them. Execution is a separate step (`Query::execute`, `SelectQuery::all`,
//! ...) that receives a [`ferrobase_db::Database`].
//!
//! [`SqliteBuilder`] is the default implementation. The trait is object safe,
//! so a future read/write-routing builder can be used as `&dyn Builder` without
//! changing this API.

use crate::expression::{Expression, generate_placeholder, quote_identifier};
use crate::model::{Model, ModelQuery};
use crate::params::Params;
use crate::query::{Query, SelectQuery};

/// SQLite SQL dialect hooks shared by every [`Builder`].
///
/// A dialect is a zero-sized value in T02: SQLite is the only engine and the
/// methods only need quoting/placeholder generation. Keeping them on a separate
/// type mirrors Go's `dbx.QueryBuilder()` and gives later tickets (DDL, model
/// queries) one place to reuse.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueryBuilder;

impl QueryBuilder {
    /// Quote an identifier with `"` and escape embedded quotes.
    pub fn quote(&self, identifier: &str) -> String {
        quote_identifier(identifier)
    }

    /// Generate the positional placeholder for `index` (`?1`, `?2`, ...).
    pub fn generate_placeholder(&self, index: usize) -> String {
        generate_placeholder(index)
    }

    /// Create a SELECT over `columns`; set the table with
    /// [`SelectQuery::from_table`].
    pub fn select(&self, columns: &[&str]) -> SelectQuery {
        SelectQuery::new(columns)
    }

    /// Build `INSERT INTO "table" (...) VALUES (?1, ...)`.
    pub fn insert(&self, table: &str, params: Params) -> Query {
        Query::insert(table, params)
    }

    /// Build `INSERT ... ON CONFLICT (...) DO UPDATE SET ...`.
    pub fn upsert(&self, table: &str, params: Params, conflict_columns: &[&str]) -> Query {
        Query::upsert(table, params, conflict_columns)
    }

    /// Build `UPDATE "table" SET ... [WHERE ...]`.
    ///
    /// Pass `None` as `expression` to update every row. Raw/compound filters
    /// use the expression layer, for example
    /// `Some(Box::new(HashExp::new(params)))`.
    pub fn update(
        &self,
        table: &str,
        params: Params,
        expression: Option<Box<dyn Expression>>,
    ) -> Query {
        Query::update(table, params, expression)
    }

    /// Build `DELETE FROM "table" [WHERE ...]`.
    ///
    /// Pass `None` as `expression` to delete every row.
    pub fn delete(&self, table: &str, expression: Option<Box<dyn Expression>>) -> Query {
        Query::delete(table, expression)
    }

    /// Wrap a raw SQL statement. Prefer the structured builders; this exists
    /// for statements the builder does not model yet (DDL, CTEs, joins).
    pub fn new_query(&self, sql: &str) -> Query {
        Query::new(sql)
    }
}

/// Creates queries for one SQL dialect.
///
/// Go name: `dbx.Builder`. Use [`SqliteBuilder`] for SQLite. The trait is
/// object safe (`&dyn Builder` works) and only requires [`Self::query_builder`];
/// every convenience method has a default implementation, so a routing builder
/// (T03) only has to decide which dialect it returns.
pub trait Builder: Send + Sync {
    /// The SQL dialect used to render identifiers and placeholders.
    fn query_builder(&self) -> QueryBuilder;

    /// Create a SELECT over `columns`. Go name: `Select`.
    fn select(&self, columns: &[&str]) -> SelectQuery {
        self.query_builder().select(columns)
    }

    /// Create a typed SELECT over `model`'s table. Go name: `Model`.
    ///
    /// The returned [`ModelQuery`] scans rows through [`Model::db_load`]. The
    /// method is `Sized`-bound only so [`Builder`] stays object safe as
    /// `&dyn Builder`; create model queries through a concrete builder
    /// ([`SqliteBuilder`]) or a generic `B: Builder` parameter.
    fn model<M: Model>(&self, model: &M) -> ModelQuery<M>
    where
        Self: Sized,
    {
        ModelQuery::new(model)
    }

    /// Build an INSERT. Go name: `Insert`.
    fn insert(&self, table: &str, params: Params) -> Query {
        self.query_builder().insert(table, params)
    }

    /// Build an UPSERT with a SQLite conflict target. Go name: `Upsert`.
    fn upsert(&self, table: &str, params: Params, conflict_columns: &[&str]) -> Query {
        self.query_builder().upsert(table, params, conflict_columns)
    }

    /// Build an UPDATE. Go name: `Update`.
    fn update(
        &self,
        table: &str,
        params: Params,
        expression: Option<Box<dyn Expression>>,
    ) -> Query {
        self.query_builder().update(table, params, expression)
    }

    /// Build a DELETE. Go name: `Delete`.
    fn delete(&self, table: &str, expression: Option<Box<dyn Expression>>) -> Query {
        self.query_builder().delete(table, expression)
    }

    /// Wrap raw SQL. Go name: `NewQuery`.
    fn new_query(&self, sql: &str) -> Query {
        self.query_builder().new_query(sql)
    }

    /// Generate the placeholder for a 1-based bind index. Go name:
    /// `GeneratePlaceholder`.
    fn generate_placeholder(&self, index: usize) -> String {
        self.query_builder().generate_placeholder(index)
    }

    /// Quote a table or column identifier. Go name: `Quote`.
    fn quote(&self, identifier: &str) -> String {
        self.query_builder().quote(identifier)
    }
}

/// The SQLite [`Builder`].
///
/// ```
/// use ferrobase_dbx::{Builder, SqliteBuilder, params};
/// use serde_json::json;
///
/// let insert = SqliteBuilder::new()
///     .insert("posts", params([("id", json!("p1")), ("title", json!("Hello"))]));
/// assert_eq!(
///     insert.sql(),
///     r#"INSERT INTO "posts" ("id", "title") VALUES (?1, ?2)"#
/// );
/// assert_eq!(insert.params(), &[json!("p1"), json!("Hello")]);
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SqliteBuilder;

impl SqliteBuilder {
    /// Create a SQLite builder (same as `SqliteBuilder::new()`).
    pub const fn new() -> Self {
        Self
    }
}

impl Builder for SqliteBuilder {
    fn query_builder(&self) -> QueryBuilder {
        QueryBuilder
    }
}
