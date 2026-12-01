//! Read/write routing builder.
//!
//! [`DualBuilder`] is the Rust equivalent of PocketBase's `dualDBBuilder`
//! (`core/db_builder.go`): it implements [`Builder`], so it creates the same
//! queries as [`crate::SqliteBuilder`], and adds an execution surface that
//! routes statements to the right `ferrobase_db` handle:
//!
//! - [`DualBuilder::all`], [`DualBuilder::one`], [`DualBuilder::row`],
//!   [`DualBuilder::column`] and [`DualBuilder::count`] run on the concurrent
//!   read pool (`Database::with_conn`), including raw `new_query("WITH ...")`
//!   statements.
//! - [`DualBuilder::execute`] runs on the serialized writer
//!   (`Database::with_write`): INSERT/UPDATE/DELETE and DDL.
//!
//! Both handles honor an active [`ferrobase_db::TransactionScope`]: while a
//! scope is running, every query is sent to the transaction connection instead
//! of the read pool or the writer. This is the "transaction-scoped builder"
//! behaviour without a second builder type.
//!
//! Execution never re-renders SQL. [`DualBuilder`] consumes the [`SqlExpr`]
//! produced by [`crate::Query`], [`crate::SelectQuery`] or [`crate::Ddl`] and
//! passes it to the same helpers the statement's own execution methods use.
//!
//! ```
//! use ferrobase_dbx::{Builder, DualBuilder, params};
//! use serde_json::json;
//!
//! # async fn example(db: ferrobase_db::Database) -> Result<(), ferrobase_dbx::DbxError> {
//! let dual = DualBuilder::new(db);
//!
//! // SELECT goes to the read pool.
//! let query = dual.new_query("SELECT id FROM posts WHERE published = ?1").bind(json!(true));
//! let ids: Vec<String> = dual.column(&query).await?;
//!
//! // INSERT goes to the writer.
//! dual.execute(&dual.insert("posts", params([("id", json!("p1"))])))
//!     .await?;
//! # Ok(())
//! # }
//! ```

use ferrobase_db::Database;

use crate::builder::{Builder, QueryBuilder};
use crate::error::Result;
use crate::expression::SqlExpr;
use crate::query::{
    Executable, FromRow, FromValue, Row, count_rows, fetch_rows, rows_to_models, run_execute,
};
use crate::schema::Ddl;

/// A [`Builder`] bound to one [`Database`] that routes reads and writes to the
/// matching SQLite handle.
///
/// Go name: `dualDBBuilder`. Construct it with [`DualBuilder::new`]. A
/// [`Database`] is a cheap cloneable handle, so the builder and the caller can
/// keep using the same connection pools.
#[derive(Debug, Clone)]
pub struct DualBuilder {
    database: Database,
}

impl DualBuilder {
    /// Create a routing builder over `database`.
    pub fn new(database: Database) -> Self {
        Self { database }
    }

    /// The wrapped database handle.
    #[must_use]
    pub fn database(&self) -> &Database {
        &self.database
    }

    /// Consume the builder and return its database handle.
    #[must_use]
    pub fn into_database(self) -> Database {
        self.database
    }

    /// Execute a mutation on the serialized writer and return the affected row
    /// count.
    ///
    /// Works for INSERT/UPDATE/DELETE, raw `new_query` mutations and DDL
    /// ([`Ddl`] implements [`Executable`]). Inside a
    /// [`ferrobase_db::TransactionScope`] the statement runs on the
    /// transaction connection. Statements that return rows must use
    /// [`DualBuilder::all`] or [`DualBuilder::one`] instead.
    pub async fn execute(&self, statement: &impl Executable) -> Result<usize> {
        run_execute(
            &self.database,
            statement.sql_expr()?,
            statement.cancellation().cloned(),
        )
        .await
    }

    /// Run a SELECT/WITH on the read pool and scan every row into `T`.
    pub async fn all<T: FromRow>(&self, statement: &impl Executable) -> Result<Vec<T>> {
        let rows = fetch_rows(
            &self.database,
            statement.sql_expr()?,
            statement.cancellation().cloned(),
        )
        .await?;
        rows_to_models(rows)
    }

    /// Run a SELECT/WITH on the read pool and scan the first row into `T`.
    ///
    /// Returns [`crate::DbxError::NoRows`] when the result set is empty.
    pub async fn one<T: FromRow>(&self, statement: &impl Executable) -> Result<T> {
        T::from_row(&self.row(statement).await?)
    }

    /// Run a SELECT/WITH on the read pool and return the first row as an
    /// untyped [`Row`].
    pub async fn row(&self, statement: &impl Executable) -> Result<Row> {
        fetch_rows(
            &self.database,
            statement.sql_expr()?,
            statement.cancellation().cloned(),
        )
        .await?
        .into_iter()
        .next()
        .ok_or(crate::DbxError::NoRows)
    }

    /// Run a SELECT/WITH on the read pool and decode the first selected column
    /// of every row.
    pub async fn column<T: FromValue>(&self, statement: &impl Executable) -> Result<Vec<T>> {
        fetch_rows(
            &self.database,
            statement.sql_expr()?,
            statement.cancellation().cloned(),
        )
        .await?
        .iter()
        .map(|row| row.get_as(0))
        .collect()
    }

    /// Count the rows produced by a SELECT/WITH.
    ///
    /// [`crate::Query`] statements are wrapped as `SELECT COUNT(*) FROM (<sql>)`;
    /// [`crate::SelectQuery`] counts its WHERE clause while ignoring paging,
    /// matching [`crate::SelectQuery::count`].
    pub async fn count(&self, statement: &impl Executable) -> Result<usize> {
        count_rows(
            &self.database,
            statement.count_sql_expr()?,
            statement.cancellation().cloned(),
        )
        .await
    }
}

impl Builder for DualBuilder {
    fn query_builder(&self) -> QueryBuilder {
        QueryBuilder
    }
}

impl Executable for Ddl {
    fn sql_expr(&self) -> Result<SqlExpr> {
        Ok(self.to_sql_expr())
    }
}
