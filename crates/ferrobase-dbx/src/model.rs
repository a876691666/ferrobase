//! The [`Model`] trait, its derive macro and [`ModelQuery`].
//!
//! Go dbx (and PocketBase's `core/db_builder.go`) use reflection to turn a
//! struct into a table row. Rust has no runtime reflection, so the Rust
//! equivalent is an explicit trait:
//!
//! - [`Model::table_name`] and [`Model::primary_key`] describe the row identity.
//! - [`Model::db_export`] renders the non-skipped fields as [`Params`] for
//!   `insert`/`update`.
//! - [`Model::db_load`] fills a model from a scanned [`Row`].
//!
//! [`ModelQuery`] is the typed counterpart of [`SelectQuery`]: it selects every
//! column of the model's table, applies the same filters/ordering/paging, and
//! scans the result back into the model through [`Model::db_load`].
//!
//! # Deviations from the RFC
//!
//! The RFC sketch uses Go-shaped signatures. This implementation is Rust-shaped:
//!
//! - [`Row`] owns its values, so `db_load` takes `&Row` instead of `&Row<'_>`.
//! - `ModelQuery::one` returns an owned `M` (built with [`Default::default`] and
//!   then [`Model::db_load`]) instead of mutating a `&mut M`. `ModelQuery::all`
//!   uses the same factory. A model used with `ModelQuery` must therefore
//!   implement [`Default`], in addition to [`Model`].
//! - `#[derive(Model)]` lives in the `ferrobase-dbx-derive` crate and is
//!   re-exported behind the default `derive` feature. The derive expands to
//!   `Model` plus `FromRow`, so the same struct also works with
//!   [`SelectQuery::one`] and [`crate::Query::one`].
//!
//! # Field values
//!
//! [`Row`] exposes SQLite's storage shape, so a TEXT column (including a `json`
//! collection field) loads as a string. Plain Rust types map directly through
//! [`crate::FromValue`]/[`crate::ToValue`]; use [`crate::Json<T>`] for a JSON
//! column that should be parsed into a typed value in both directions.
//!
//! # Example
//!
//! ```
//! use ferrobase_dbx::{FromRow, Model, Row, Value};
//! use serde_json::json;
//!
//! #[derive(Debug, Default, PartialEq, Model)]
//! #[dbx(table = "posts", primary_key = "id")]
//! struct Post {
//!     id: String,
//!     title: String,
//!     views: i64,
//!     note: Option<String>,
//! }
//!
//! let post = Post {
//!     id: "p1".into(),
//!     title: "Hello".into(),
//!     views: 3,
//!     note: None,
//! };
//!
//! assert_eq!(post.table_name(), "posts");
//! assert_eq!(post.primary_key(), "id");
//!
//! let params = post.db_export().unwrap();
//! assert_eq!(params.get("title"), Some(&json!("Hello")));
//! assert_eq!(params.get("note"), Some(&Value::Null));
//!
//! let row = Row::new(
//!     vec!["id".into(), "title".into(), "views".into(), "note".into()],
//!     vec![json!("p1"), json!("Hello"), json!(3), Value::Null],
//! );
//! let loaded = Post::from_row(&row).unwrap();
//! assert_eq!(loaded, post);
//! ```

use std::fmt;
use std::marker::PhantomData;

use ferrobase_db::Database;

use crate::error::Result;
use crate::expression::{Expression, SqlExpr};
use crate::params::Params;
use crate::query::{Row, SelectQuery};

/// A struct that maps to a database table row.
///
/// Implement this manually for full control, or derive it:
///
/// ```
/// use ferrobase_dbx::Model;
///
/// #[derive(Default, Model)]
/// #[dbx(table = "posts", primary_key = "id")]
/// struct Post {
///     id: String,
///     title: String,
/// }
/// ```
///
/// The trait is explicit on purpose: there is no schema inference and no
/// `serde_json::Value`-only escape hatch. Field conversion goes through
/// [`crate::FromValue`] on load and [`crate::ToValue`] on export.
pub trait Model {
    /// Database table this model is stored in. Go name: `TableName`.
    fn table_name(&self) -> &str;

    /// Primary-key column. Go dbx reads the `pk` struct tag; the derive
    /// defaults this to `"id"`.
    fn primary_key(&self) -> String;

    /// Render the writable columns as ordered [`Params`](crate::Params).
    ///
    /// Implementations should exclude generated/derived columns they do not
    /// own and must not interpolate values into SQL: `Params` are always bound.
    fn db_export(&self) -> Result<Params>;

    /// Fill `self` from one scanned row.
    ///
    /// Columns present in the row but absent from the model are ignored.
    /// Columns the model needs but the row does not contain are
    /// [`crate::DbxError::MissingColumn`].
    fn db_load(&mut self, row: &Row) -> Result<()>;
}

/// A typed SELECT over a [`Model`] table.
///
/// Created by [`crate::Builder::model`]. It selects `*` from
/// [`Model::table_name`], then delegates filtering, ordering and paging to the
/// inner [`SelectQuery`]:
///
/// ```
/// use ferrobase_dbx::{Builder, Model, SqliteBuilder};
///
/// #[derive(Default, Model)]
/// #[dbx(table = "posts")]
/// struct Post {
///     id: String,
/// }
///
/// let query = SqliteBuilder
///     .model(&Post::default())
///     .where_(ferrobase_dbx::like("title", "%Rust%"))
///     .order_by("id ASC")
///     .limit(10);
///
/// assert_eq!(
///     query.to_sql().unwrap().sql,
///     r#"SELECT * FROM "posts" WHERE "title" LIKE ?1 ORDER BY "id" ASC LIMIT ?2"#
/// );
/// ```
pub struct ModelQuery<M> {
    query: SelectQuery,
    model: PhantomData<M>,
}

impl<M: Model> ModelQuery<M> {
    /// Start a typed SELECT for `model`'s table.
    ///
    /// The model instance is only used to resolve the table name; it is not
    /// stored or mutated. Results are built from [`Default::default`] and
    /// [`Model::db_load`] in [`Self::one`] and [`Self::all`].
    pub fn new(model: &M) -> Self {
        Self {
            query: SelectQuery::new(&[]).from_table(model.table_name()),
            model: PhantomData,
        }
    }

    /// The underlying [`SelectQuery`].
    pub fn select_query(&self) -> &SelectQuery {
        &self.query
    }

    /// Render the SELECT with `?N` placeholders. Useful for logging and tests.
    pub fn to_sql(&self) -> Result<SqlExpr> {
        self.query.to_sql()
    }

    /// Replace the WHERE clause. Go name: `Where`.
    pub fn where_(mut self, expression: impl Expression + 'static) -> Self {
        self.query = self.query.where_(expression);
        self
    }

    /// Append `AND <expression>` to the WHERE clause.
    pub fn and_where(mut self, expression: impl Expression + 'static) -> Self {
        self.query = self.query.and_where(expression);
        self
    }

    /// Append `OR <expression>` to the WHERE clause.
    pub fn or_where(mut self, expression: impl Expression + 'static) -> Self {
        self.query = self.query.or_where(expression);
        self
    }

    /// Append one ORDER BY term (`"column"`, `"column ASC"`, `"column DESC"`).
    pub fn order_by(mut self, order: impl Into<String>) -> Self {
        self.query = self.query.order_by(order);
        self
    }

    /// Limit the number of returned rows.
    pub fn limit(mut self, limit: usize) -> Self {
        self.query = self.query.limit(limit);
        self
    }

    /// Skip rows before returning them.
    pub fn offset(mut self, offset: usize) -> Self {
        self.query = self.query.offset(offset);
        self
    }

    /// Run the SELECT and load the first row into the model.
    ///
    /// Returns [`crate::DbxError::NoRows`] when the result set is empty; extra
    /// rows are ignored.
    pub async fn one(&self, db: &Database) -> Result<M>
    where
        M: Default,
    {
        let row = self.query.row(db).await?;
        Self::load(&row)
    }

    /// Run the SELECT and load every row into a model.
    pub async fn all(&self, db: &Database) -> Result<Vec<M>>
    where
        M: Default,
    {
        self.query
            .all::<Row>(db)
            .await?
            .iter()
            .map(Self::load)
            .collect()
    }

    fn load(row: &Row) -> Result<M>
    where
        M: Default,
    {
        let mut model = M::default();
        model.db_load(row)?;
        Ok(model)
    }
}

impl<M> fmt::Debug for ModelQuery<M> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ModelQuery")
            .field("model", &std::any::type_name::<M>())
            .field("query", &self.query)
            .finish()
    }
}
