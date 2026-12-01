//! Query construction, SQL rendering and row scanning.
//!
//! [`Query`] is the low-level statement (`dbx.Query` in Go): SQL text plus
//! positional `?N` values. [`SelectQuery`] is the structured SELECT builder
//! (`dbx.SelectQuery`) with filters, ordering and paging.
//!
//! Every value is bound through [`BuildContext`]; no value is interpolated into
//! the SQL string. Execution is explicit: pass the [`Database`] to
//! `execute`, `all`, `one`, `row`, `column` or `count`. Read helpers run on the
//! read pool, `execute` runs on the serialized writer; both honor an active
//! `ferrobase_db` transaction scope.

use std::fmt;

use ferrobase_db::Database;
use rusqlite::params_from_iter;
use rusqlite::types::{Value as SqlValue, ValueRef};
use serde_json::{Number, Value};
use tokio_util::sync::CancellationToken;

use crate::error::{DbxError, Result};
use crate::expression::{
    BuildContext, Expression, SqlExpr, quote_simple_column_name, quote_simple_table_name,
};
use crate::params::Params;

/// A low-level SQL statement with positional `?N` values.
///
/// Created by [`crate::Builder::new_query`] or by the CRUD methods on
/// [`crate::Builder`]. Values added with [`Query::bind`] are passed to SQLite
/// as parameters, never spliced into the SQL text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    sql: String,
    params: Vec<Value>,
    /// Deferred builder error (for example an UPDATE with no columns).
    build_error: Option<DbxError>,
    /// Optional caller cancellation, enforced by SQLite's progress handler.
    cancel: Option<CancellationToken>,
}

impl Query {
    /// Wrap raw SQL. Placeholders are `?1`, `?2`, ... and must match
    /// [`Query::bind`] order.
    pub fn new(sql: impl Into<String>) -> Self {
        Self {
            sql: sql.into(),
            params: Vec::new(),
            build_error: None,
            cancel: None,
        }
    }

    /// Attach a cancellation token to this query.
    ///
    /// Execution watches the token inside SQLite's progress handler and aborts
    /// a running statement with [`DbxError::Cancelled`]; dropping the future
    /// alone would not stop CPU-bound SQL. The database-wide
    /// [`ferrobase_db::Database::query_timeout`] deadline still applies, and
    /// whichever fires first wins. A token that is already cancelled fails
    /// before any SQL runs.
    ///
    /// Builder-style: returns `self` so it can be chained after
    /// [`crate::Builder::new_query`] or [`crate::Builder::insert`].
    #[must_use]
    pub fn with_context(mut self, cancellation: CancellationToken) -> Self {
        self.cancel = Some(cancellation);
        self
    }

    /// The cancellation token attached with [`Query::with_context`], if any.
    #[must_use]
    pub fn cancellation(&self) -> Option<&CancellationToken> {
        self.cancel.as_ref()
    }

    /// Bind one positional value to the next `?N` placeholder.
    pub fn bind(mut self, value: impl Into<Value>) -> Self {
        self.params.push(value.into());
        self
    }

    /// Bind several positional values in order.
    pub fn bind_all(mut self, values: impl IntoIterator<Item = Value>) -> Self {
        self.params.extend(values);
        self
    }

    /// SQL text with `?N` placeholders.
    ///
    /// Empty when the builder rejected the input; use [`Query::to_sql`] to get
    /// that error.
    pub fn sql(&self) -> &str {
        &self.sql
    }

    /// Bound values, in placeholder order.
    pub fn params(&self) -> &[Value] {
        &self.params
    }

    /// Validate and return the SQL text together with its bound values.
    pub fn to_sql(&self) -> Result<SqlExpr> {
        if let Some(error) = &self.build_error {
            return Err(error.clone());
        }
        if self.sql.trim().is_empty() {
            return Err(DbxError::EmptySql);
        }
        Ok(SqlExpr::new(self.sql.clone(), self.params.clone()))
    }

    /// Execute a mutation and return the number of affected rows.
    ///
    /// Runs on the serialized writer (or the active transaction scope). A
    /// statement that returns rows (a SELECT) is rejected by SQLite; use
    /// [`Query::all`] or [`Query::one`] for those.
    pub async fn execute(&self, db: &Database) -> Result<usize> {
        let expression = self.to_sql()?;
        run_execute(db, expression, self.cancel.clone()).await
    }

    /// Run a SELECT and scan every row into `T`.
    pub async fn all<T: FromRow>(&self, db: &Database) -> Result<Vec<T>> {
        rows_to_models(self.read_rows(db).await?)
    }

    /// Run a SELECT and scan the first row into `T`.
    ///
    /// Returns [`DbxError::NoRows`] when the result set is empty. Like
    /// `database/sql`'s `QueryRow`, extra rows are ignored.
    pub async fn one<T: FromRow>(&self, db: &Database) -> Result<T> {
        T::from_row(&self.first_row(db).await?)
    }

    /// Run a SELECT and return the first row as an untyped [`Row`].
    pub async fn row(&self, db: &Database) -> Result<Row> {
        self.first_row(db).await
    }

    /// Run a SELECT and decode the first column of every row.
    pub async fn column<T: FromValue>(&self, db: &Database) -> Result<Vec<T>> {
        self.read_rows(db)
            .await?
            .iter()
            .map(|row| row.get_as(0))
            .collect()
    }

    /// Count the rows produced by this query.
    ///
    /// The query is wrapped as `SELECT COUNT(*) FROM (<sql>)`, so it must be a
    /// SELECT/WITH statement.
    pub async fn count(&self, db: &Database) -> Result<usize> {
        let expression = self.to_sql()?;
        count_rows(db, count_over(expression)?, self.cancel.clone()).await
    }

    async fn read_rows(&self, db: &Database) -> Result<Vec<Row>> {
        fetch_rows(db, self.to_sql()?, self.cancel.clone()).await
    }

    async fn first_row(&self, db: &Database) -> Result<Row> {
        self.read_rows(db)
            .await?
            .into_iter()
            .next()
            .ok_or(DbxError::NoRows)
    }

    pub(crate) fn from_sql_expr(expression: SqlExpr) -> Self {
        Self {
            sql: expression.sql,
            params: expression.params,
            build_error: None,
            cancel: None,
        }
    }

    pub(crate) fn invalid(error: DbxError) -> Self {
        Self {
            sql: String::new(),
            params: Vec::new(),
            build_error: Some(error),
            cancel: None,
        }
    }

    /// Build `INSERT INTO "table" (...) VALUES (?1, ...)`.
    pub(crate) fn insert(table: &str, params: Params) -> Self {
        let mut ctx = BuildContext::new();
        render_insert(&mut ctx, table, &params);
        Self::from_sql_expr(ctx.finish())
    }

    /// Build `INSERT ... ON CONFLICT (...) DO UPDATE SET ...`.
    ///
    /// The conflict target columns are excluded from the `SET` list: they are
    /// already equal by definition. With no conflict target the statement is a
    /// plain INSERT, because SQLite has nothing to resolve a conflict on.
    pub(crate) fn upsert(table: &str, params: Params, conflict_columns: &[&str]) -> Self {
        if params.is_empty() {
            return Self::invalid(DbxError::EmptyParams);
        }

        for column in conflict_columns {
            if !params.contains_key(*column) {
                return Self::invalid(DbxError::UnknownConflictTarget((*column).to_owned()));
            }
        }

        let mut ctx = BuildContext::new();
        render_insert(&mut ctx, table, &params);
        if !conflict_columns.is_empty() {
            ctx.push_sql(" ON CONFLICT (");
            for (index, column) in conflict_columns.iter().enumerate() {
                if index > 0 {
                    ctx.push_sql(", ");
                }
                ctx.push_sql(&quote_simple_column_name(column));
            }
            ctx.push_sql(") DO UPDATE SET ");
            let mut assignments = 0;
            for column in params.keys() {
                if conflict_columns.contains(&column.as_str()) {
                    continue;
                }
                if assignments > 0 {
                    ctx.push_sql(", ");
                }
                assignments += 1;
                ctx.push_sql(&quote_simple_column_name(column));
                ctx.push_sql(" = excluded.");
                ctx.push_sql(&quote_simple_column_name(column));
            }
            if assignments == 0 {
                ctx.push_sql("DO NOTHING");
            }
        }
        Self::from_sql_expr(ctx.finish())
    }

    /// Build `UPDATE "table" SET ... [WHERE ...]`.
    pub(crate) fn update(
        table: &str,
        params: Params,
        expression: Option<Box<dyn Expression>>,
    ) -> Self {
        if params.is_empty() {
            return Self::invalid(DbxError::EmptyParams);
        }

        let mut ctx = BuildContext::new();
        ctx.push_sql("UPDATE ");
        ctx.push_sql(&quote_simple_table_name(table));
        ctx.push_sql(" SET ");
        for (index, (column, value)) in params.iter().enumerate() {
            if index > 0 {
                ctx.push_sql(", ");
            }
            ctx.push_sql(&quote_simple_column_name(column));
            ctx.push_sql(" = ");
            let placeholder = ctx.bind(value.clone());
            ctx.push_sql(&placeholder);
        }
        if let Some(expression) = expression {
            ctx.push_sql(" WHERE ");
            if let Err(error) = expression.build(&mut ctx) {
                return Self::invalid(error);
            }
        }
        Self::from_sql_expr(ctx.finish())
    }

    /// Build `DELETE FROM "table" [WHERE ...]`.
    pub(crate) fn delete(table: &str, expression: Option<Box<dyn Expression>>) -> Self {
        let mut ctx = BuildContext::new();
        ctx.push_sql("DELETE FROM ");
        ctx.push_sql(&quote_simple_table_name(table));
        if let Some(expression) = expression {
            ctx.push_sql(" WHERE ");
            if let Err(error) = expression.build(&mut ctx) {
                return Self::invalid(error);
            }
        }
        Self::from_sql_expr(ctx.finish())
    }

    /// Build PocketBase's `SELECT 1 FROM "table" WHERE <expression> LIMIT 1`
    /// record-existence probe.
    ///
    /// `SelectQuery` cannot express the constant projection (the literal `1`
    /// would be quoted as a column name), so the shape lives here and the
    /// expression supplies the bound predicate.
    pub fn exists(table: impl Into<String>, expression: impl Expression + 'static) -> Self {
        let table = table.into();
        let mut ctx = BuildContext::new();
        ctx.push_sql("SELECT 1 FROM ");
        ctx.push_sql(&quote_simple_table_name(&table));
        ctx.push_sql(" WHERE ");
        if let Err(error) = expression.build(&mut ctx) {
            return Self::invalid(error);
        }
        ctx.push_sql(" LIMIT 1");
        Self::from_sql_expr(ctx.finish())
    }

    /// Build a no-op record `UPDATE`: `UPDATE "table" SET id = id WHERE id = ?1`.
    ///
    /// PocketBase's record update always issues an UPDATE, even when the
    /// submitted body only contains the id. `Builder::update` rejects an empty
    /// column list ([`DbxError::EmptyParams`]), so the record-model skeleton is
    /// kept here with the primary key bound.
    pub fn record_no_op_update(table: impl Into<String>, id: impl Into<Value>) -> Self {
        let table = table.into();
        let mut ctx = BuildContext::new();
        ctx.push_sql("UPDATE ");
        ctx.push_sql(&quote_simple_table_name(&table));
        ctx.push_sql(" SET id = id WHERE id = ");
        let placeholder = ctx.bind(id.into());
        ctx.push_sql(&placeholder);
        Self::from_sql_expr(ctx.finish())
    }

    /// Build PocketBase's create-rule probe:
    /// `SELECT COUNT(*) FROM (SELECT ?1 AS "column", ...) AS "alias" WHERE (<filter>)`.
    ///
    /// The submitted record is exported as a one-row derived table before the
    /// create rule runs, because the rule may reference fields that are only
    /// in the request body. `columns` are bound in order, then `filter`
    /// continues the same `?N` sequence; the alias and column names are
    /// trusted identifiers.
    pub fn count_row(
        alias: impl Into<String>,
        columns: impl IntoIterator<Item = (String, Value)>,
        filter: impl Expression + 'static,
    ) -> Self {
        let alias = alias.into();
        let mut ctx = BuildContext::new();
        let mut columns = columns.into_iter();
        let Some((column, value)) = columns.next() else {
            return Self::invalid(DbxError::EmptyParams);
        };

        ctx.push_sql("SELECT COUNT(*) FROM (SELECT ");
        let placeholder = ctx.bind(value);
        ctx.push_sql(&placeholder);
        ctx.push_sql(" AS ");
        ctx.push_sql(&quote_simple_column_name(&column));
        for (column, value) in columns {
            ctx.push_sql(", ");
            let placeholder = ctx.bind(value);
            ctx.push_sql(&placeholder);
            ctx.push_sql(" AS ");
            ctx.push_sql(&quote_simple_column_name(&column));
        }
        ctx.push_sql(") AS ");
        ctx.push_sql(&quote_simple_table_name(&alias));
        ctx.push_sql(" WHERE (");
        if let Err(error) = filter.build(&mut ctx) {
            return Self::invalid(error);
        }
        ctx.push_sql(")");
        Self::from_sql_expr(ctx.finish())
    }

    /// Build PocketBase's dry-run view sample:
    /// `SELECT * FROM (<inner>) LIMIT ?1`.
    ///
    /// `<inner>` is a trusted, already-normalized view query (the
    /// superuser-only view editor's input). Wrapping it in an outer `SELECT`
    /// is Go's rudimentary multiple-inline-statement discouragement; the
    /// sample size is bound instead of interpolated. This is the only dbx
    /// shape with a subquery in `FROM`, which [`SelectQuery`]/[`ListQuery`]
    /// cannot express.
    pub fn sample_subquery(inner: impl Into<String>, limit: usize) -> Self {
        let mut ctx = BuildContext::new();
        ctx.push_sql("SELECT * FROM (");
        ctx.push_sql(&inner.into());
        ctx.push_sql(") LIMIT ");
        let placeholder = ctx.bind(Value::from(limit));
        ctx.push_sql(&placeholder);
        Self::from_sql_expr(ctx.finish())
    }
}

/// A structured `SELECT`.
///
/// Build it through [`crate::Builder::select`], set the table with
/// [`SelectQuery::from_table`], then chain filters, ordering and paging:
///
/// ```
/// use ferrobase_dbx::{Builder, SqliteBuilder, like};
///
/// let query = SqliteBuilder::new()
///     .select(&["id", "title"])
///     .from_table("posts")
///     .where_(like("title", "%Rust%"))
///     .order_by("title ASC")
///     .limit(10);
///
/// assert_eq!(
///     query.to_sql().unwrap().sql,
///     r#"SELECT "id", "title" FROM "posts" WHERE "title" LIKE ?1 ORDER BY "title" ASC LIMIT ?2"#
/// );
/// ```
pub struct SelectQuery {
    columns: Vec<String>,
    table: String,
    where_terms: Vec<WhereTerm>,
    order_by: Vec<String>,
    limit: Option<usize>,
    offset: Option<usize>,
    /// Optional caller cancellation, enforced by SQLite's progress handler.
    cancel: Option<CancellationToken>,
}

struct WhereTerm {
    /// SQL fragment placed before this term (`AND`/`OR`); unused for the first.
    joiner: &'static str,
    expression: Box<dyn Expression>,
}

impl fmt::Debug for SelectQuery {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SelectQuery")
            .field("columns", &self.columns)
            .field("table", &self.table)
            .field("where_terms", &self.where_terms.len())
            .field("order_by", &self.order_by)
            .field("limit", &self.limit)
            .field("offset", &self.offset)
            .field("cancelled", &self.cancel.is_some())
            .finish()
    }
}

impl SelectQuery {
    /// Create a SELECT over `columns`; an empty list or `"*"` selects all
    /// columns.
    ///
    /// Simple identifiers are quoted. Use [`crate::Builder::new_query`] for
    /// SQL expressions, aggregates or joins.
    pub fn new(columns: &[&str]) -> Self {
        Self {
            columns: columns.iter().map(|column| (*column).to_owned()).collect(),
            table: String::new(),
            where_terms: Vec::new(),
            order_by: Vec::new(),
            limit: None,
            offset: None,
            cancel: None,
        }
    }

    /// Attach a cancellation token to this SELECT.
    ///
    /// Behaves like [`Query::with_context`]: the token is checked inside
    /// SQLite's progress handler so a long statement is interrupted with
    /// [`DbxError::Cancelled`], and an already-cancelled token fails before any
    /// SQL runs. The database-wide query deadline still applies.
    #[must_use]
    pub fn with_context(mut self, cancellation: CancellationToken) -> Self {
        self.cancel = Some(cancellation);
        self
    }

    /// The cancellation token attached with [`SelectQuery::with_context`], if
    /// any.
    #[must_use]
    pub fn cancellation(&self) -> Option<&CancellationToken> {
        self.cancel.as_ref()
    }

    /// Set the table to select from.
    ///
    /// Named `from_table` rather than `from` to avoid clashing with
    /// `std::convert::From`; Go dbx calls this `From`.
    pub fn from_table(mut self, table: impl Into<String>) -> Self {
        self.table = table.into();
        self
    }

    /// Replace the WHERE clause.
    ///
    /// Named `where_` because `where` is a Rust keyword; Go dbx calls this
    /// `Where`.
    pub fn where_(mut self, expression: impl Expression + 'static) -> Self {
        self.where_terms = vec![WhereTerm {
            joiner: " AND ",
            expression: Box::new(expression),
        }];
        self
    }

    /// Append `AND <expression>` to the WHERE clause.
    pub fn and_where(mut self, expression: impl Expression + 'static) -> Self {
        self.where_terms.push(WhereTerm {
            joiner: " AND ",
            expression: Box::new(expression),
        });
        self
    }

    /// Append `OR <expression>` to the WHERE clause.
    ///
    /// Terms are emitted in call order and SQLite's `AND`-before-`OR`
    /// precedence applies. Wrap the parts in [`crate::and`]/[`crate::or`]
    /// explicitly when precedence matters.
    pub fn or_where(mut self, expression: impl Expression + 'static) -> Self {
        self.where_terms.push(WhereTerm {
            joiner: " OR ",
            expression: Box::new(expression),
        });
        self
    }

    /// Append one ORDER BY term: `"column"`, `"column ASC"` or
    /// `"column DESC"`.
    pub fn order_by(mut self, order: impl Into<String>) -> Self {
        self.order_by.push(order.into());
        self
    }

    /// Limit the number of returned rows.
    pub fn limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Skip rows before returning them. Emits `LIMIT -1` (unbounded) when no
    /// explicit limit was set, which is SQLite's required form for OFFSET.
    pub fn offset(mut self, offset: usize) -> Self {
        self.offset = Some(offset);
        self
    }

    /// Render the SELECT with `?N` placeholders for WHERE and paging values.
    pub fn to_sql(&self) -> Result<SqlExpr> {
        self.render(false)
    }

    /// Render `SELECT COUNT(*) FROM "table" [WHERE ...]` for the same filter.
    ///
    /// Ordering and paging are ignored, matching [`SelectQuery::count`]. This is
    /// the aggregate form used by rule/unique probes that need the count SQL
    /// without executing it through the write-side [`ferrobase_db::Database`].
    pub fn to_count_sql(&self) -> Result<SqlExpr> {
        self.render(true)
    }

    fn render(&self, count_only: bool) -> Result<SqlExpr> {
        if self.table.is_empty() {
            return Err(DbxError::MissingTable);
        }

        let mut ctx = BuildContext::new();
        if count_only {
            ctx.push_sql("SELECT COUNT(*) FROM ");
            ctx.push_sql(&quote_simple_table_name(&self.table));
            render_where(&mut ctx, &self.where_terms)?;
            return Ok(ctx.finish());
        }

        ctx.push_sql("SELECT ");
        render_columns(&mut ctx, &self.columns);
        ctx.push_sql(" FROM ");
        ctx.push_sql(&quote_simple_table_name(&self.table));
        render_where(&mut ctx, &self.where_terms)?;
        render_order_by(&mut ctx, &self.order_by)?;

        match (self.limit, self.offset) {
            (Some(limit), Some(offset)) => {
                ctx.push_sql(" LIMIT ");
                let limit = ctx.bind(Value::from(limit));
                ctx.push_sql(&limit);
                ctx.push_sql(" OFFSET ");
                let offset = ctx.bind(Value::from(offset));
                ctx.push_sql(&offset);
            }
            (Some(limit), None) => {
                ctx.push_sql(" LIMIT ");
                let limit = ctx.bind(Value::from(limit));
                ctx.push_sql(&limit);
            }
            (None, Some(offset)) => {
                ctx.push_sql(" LIMIT ");
                let unlimited = ctx.bind(Value::from(-1_i64));
                ctx.push_sql(&unlimited);
                ctx.push_sql(" OFFSET ");
                let offset = ctx.bind(Value::from(offset));
                ctx.push_sql(&offset);
            }
            (None, None) => {}
        }

        Ok(ctx.finish())
    }

    /// Run the SELECT and scan every row into `T`.
    pub async fn all<T: FromRow>(&self, db: &Database) -> Result<Vec<T>> {
        let expression = self.to_sql()?;
        rows_to_models(fetch_rows(db, expression, self.cancel.clone()).await?)
    }

    /// Run the SELECT and scan the first row into `T`.
    ///
    /// Returns [`DbxError::NoRows`] when the result set is empty; extra rows
    /// are ignored, like `database/sql`'s `QueryRow`.
    pub async fn one<T: FromRow>(&self, db: &Database) -> Result<T> {
        T::from_row(&self.row(db).await?)
    }

    /// Run the SELECT and return the first row as an untyped [`Row`].
    pub async fn row(&self, db: &Database) -> Result<Row> {
        let expression = self.to_sql()?;
        fetch_rows(db, expression, self.cancel.clone())
            .await?
            .into_iter()
            .next()
            .ok_or(DbxError::NoRows)
    }

    /// Run the SELECT and decode the first selected column of every row.
    pub async fn column<T: FromValue>(&self, db: &Database) -> Result<Vec<T>> {
        let expression = self.to_sql()?;
        fetch_rows(db, expression, self.cancel.clone())
            .await?
            .iter()
            .map(|row| row.get_as(0))
            .collect()
    }

    /// Count the rows matching the WHERE clause.
    ///
    /// Paging and ordering are ignored, matching `dbx.SelectQuery.Count`.
    pub async fn count(&self, db: &Database) -> Result<usize> {
        // `to_count_sql` is already `SELECT COUNT(*)`; execute it directly rather
        // than wrapping it again (which would count the single aggregate row).
        let row = fetch_rows(db, self.to_count_sql()?, self.cancel.clone())
            .await?
            .into_iter()
            .next()
            .ok_or(DbxError::NoRows)?;
        let count: i64 = row.get_as(0)?;
        usize::try_from(count).map_err(|_| DbxError::InvalidValue {
            expected: "non-negative row count",
            actual: "negative integer",
        })
    }
}

fn render_insert(ctx: &mut BuildContext, table: &str, params: &Params) {
    ctx.push_sql("INSERT INTO ");
    ctx.push_sql(&quote_simple_table_name(table));
    if params.is_empty() {
        ctx.push_sql(" DEFAULT VALUES");
        return;
    }
    ctx.push_sql(" (");
    for (index, column) in params.keys().enumerate() {
        if index > 0 {
            ctx.push_sql(", ");
        }
        ctx.push_sql(&quote_simple_column_name(column));
    }
    ctx.push_sql(") VALUES (");
    for (index, value) in params.values().enumerate() {
        if index > 0 {
            ctx.push_sql(", ");
        }
        let placeholder = ctx.bind(value.clone());
        ctx.push_sql(&placeholder);
    }
    ctx.push_sql(")");
}

fn render_columns(ctx: &mut BuildContext, columns: &[String]) {
    if columns.is_empty() {
        ctx.push_sql("*");
        return;
    }
    for (index, column) in columns.iter().enumerate() {
        if index > 0 {
            ctx.push_sql(", ");
        }
        if column == "*" {
            ctx.push_sql("*");
        } else {
            ctx.push_sql(&quote_simple_column_name(column));
        }
    }
}

fn render_where(ctx: &mut BuildContext, terms: &[WhereTerm]) -> Result<()> {
    if terms.is_empty() {
        return Ok(());
    }
    ctx.push_sql(" WHERE ");
    for (index, term) in terms.iter().enumerate() {
        if index > 0 {
            ctx.push_sql(term.joiner);
        }
        term.expression.build(ctx)?;
    }
    Ok(())
}

fn render_order_by(ctx: &mut BuildContext, order_by: &[String]) -> Result<()> {
    if order_by.is_empty() {
        return Ok(());
    }
    ctx.push_sql(" ORDER BY ");
    for (index, term) in order_by.iter().enumerate() {
        if index > 0 {
            ctx.push_sql(", ");
        }
        let invalid = || DbxError::InvalidOrderBy(term.clone());
        let mut parts = term.split_whitespace();
        let column = parts
            .next()
            .ok_or_else(|| DbxError::InvalidOrderBy(term.clone()))?;
        let direction = parts.next();
        if parts.next().is_some() {
            return Err(invalid());
        }
        ctx.push_sql(&quote_simple_column_name(column));
        match direction {
            None => {}
            Some(direction) if direction.eq_ignore_ascii_case("ASC") => ctx.push_sql(" ASC"),
            Some(direction) if direction.eq_ignore_ascii_case("DESC") => ctx.push_sql(" DESC"),
            Some(_) => return Err(invalid()),
        }
    }
    Ok(())
}

/// A scanned row: column names plus JSON-shaped values.
///
/// Values keep SQLite's storage shape where JSON can express it: NULL is
/// [`Value::Null`], INTEGER/REAL become JSON numbers, TEXT becomes a JSON
/// string, and BLOB becomes a JSON array of byte values. TEXT is not parsed as
/// JSON, so a stored `"true"` stays a string. Use [`Row::get_named_as`] for
/// typed access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    columns: Vec<String>,
    values: Vec<Value>,
}

impl Row {
    /// Create a row from column names and values.
    pub fn new(columns: Vec<String>, values: Vec<Value>) -> Self {
        Self { columns, values }
    }

    /// Column names in result order.
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// Values in result order.
    pub fn values(&self) -> &[Value] {
        &self.values
    }

    /// Number of columns.
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Whether the row has no columns.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Position of `column`, if selected.
    pub fn index_of(&self, column: &str) -> Option<usize> {
        self.columns.iter().position(|name| name == column)
    }

    /// Value at a positional index.
    pub fn get(&self, index: usize) -> Option<&Value> {
        self.values.get(index)
    }

    /// Value for a named column.
    pub fn get_named(&self, column: &str) -> Option<&Value> {
        self.index_of(column).and_then(|index| self.get(index))
    }

    /// Value at an index, or [`DbxError::IndexOutOfBounds`].
    pub fn require(&self, index: usize) -> Result<&Value> {
        self.get(index).ok_or(DbxError::IndexOutOfBounds(index))
    }

    /// Named value, or [`DbxError::MissingColumn`].
    pub fn require_named(&self, column: &str) -> Result<&Value> {
        self.get_named(column)
            .ok_or_else(|| DbxError::MissingColumn(column.to_owned()))
    }

    /// Decode the value at `index` into `T`.
    pub fn get_as<T: FromValue>(&self, index: usize) -> Result<T> {
        T::from_value(self.require(index)?)
    }

    /// Decode the named column into `T`.
    pub fn get_named_as<T: FromValue>(&self, column: &str) -> Result<T> {
        T::from_value(self.require_named(column)?)
    }
}

/// Scan a database row into a Rust value.
///
/// Implement this for your record struct in tests and application code:
///
/// ```
/// use ferrobase_dbx::{DbxError, FromRow, Row, Value};
///
/// struct Post {
///     id: String,
///     views: i64,
/// }
///
/// impl FromRow for Post {
///     fn from_row(row: &Row) -> Result<Self, DbxError> {
///         Ok(Self {
///             id: row.get_named_as("id")?,
///             views: row.get_named_as("views")?,
///         })
///     }
/// }
/// ```
///
/// [`Row`] itself implements `FromRow`, so `all::<Row>()` works without an
/// extra type.
pub trait FromRow: Sized {
    /// Convert one scanned row into `Self`.
    fn from_row(row: &Row) -> Result<Self>;
}

impl FromRow for Row {
    fn from_row(row: &Row) -> Result<Self> {
        Ok(row.clone())
    }
}

/// Convert a scanned [`Value`] into a Rust type.
///
/// This is the typed-read counterpart of `rusqlite::FromSql` that works on
/// [`Row`]'s JSON-shaped values. Implementations exist for [`Value`],
/// `String`, `bool`, `i64`, `u64`, `f64` and `Option<T>`. See [`ToValue`] for
/// the reverse (write) direction.
pub trait FromValue: Sized {
    /// Convert one value.
    fn from_value(value: &Value) -> Result<Self>;
}

impl FromValue for Value {
    fn from_value(value: &Value) -> Result<Self> {
        Ok(value.clone())
    }
}

impl FromValue for String {
    fn from_value(value: &Value) -> Result<Self> {
        value
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| invalid_value("string", value))
    }
}

impl FromValue for bool {
    fn from_value(value: &Value) -> Result<Self> {
        if let Some(value) = value.as_bool() {
            return Ok(value);
        }
        match value.as_i64() {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err(invalid_value("boolean", value)),
        }
    }
}

impl FromValue for i64 {
    fn from_value(value: &Value) -> Result<Self> {
        value
            .as_i64()
            .ok_or_else(|| invalid_value("integer", value))
    }
}

impl FromValue for u64 {
    fn from_value(value: &Value) -> Result<Self> {
        value
            .as_u64()
            .ok_or_else(|| invalid_value("unsigned integer", value))
    }
}

impl FromValue for f64 {
    fn from_value(value: &Value) -> Result<Self> {
        value
            .as_f64()
            .ok_or_else(|| invalid_value("real number", value))
    }
}

impl<T: FromValue> FromValue for Option<T> {
    fn from_value(value: &Value) -> Result<Self> {
        if value.is_null() {
            return Ok(None);
        }
        T::from_value(value).map(Some)
    }
}

/// Convert a Rust value into the JSON-shaped [`Value`] bound in [`Params`].
///
/// This is the typed-write counterpart of [`FromValue`]: [`crate::Model`]
/// implementations use it to render [`crate::Model::db_export`], and the
/// `#[derive(Model)]` macro calls it for every non-skipped field. Implement it
/// for custom field types to control how they are stored.
///
/// Conversion is fallible so a value that cannot be represented (for example a
/// JSON map with non-string keys) is reported instead of silently dropped.
pub trait ToValue {
    /// Convert `self`.
    fn to_value(&self) -> Result<Value>;
}

impl ToValue for Value {
    fn to_value(&self) -> Result<Value> {
        Ok(self.clone())
    }
}

impl ToValue for String {
    fn to_value(&self) -> Result<Value> {
        Ok(Value::String(self.clone()))
    }
}

impl ToValue for &str {
    fn to_value(&self) -> Result<Value> {
        Ok(Value::String((*self).to_owned()))
    }
}

impl ToValue for bool {
    fn to_value(&self) -> Result<Value> {
        Ok(Value::Bool(*self))
    }
}

impl ToValue for i64 {
    fn to_value(&self) -> Result<Value> {
        Ok(Value::from(*self))
    }
}

impl ToValue for u64 {
    fn to_value(&self) -> Result<Value> {
        Ok(Value::from(*self))
    }
}

impl ToValue for f64 {
    fn to_value(&self) -> Result<Value> {
        Ok(Number::from_f64(*self).map_or(Value::Null, Value::Number))
    }
}

impl<T: ToValue> ToValue for Option<T> {
    fn to_value(&self) -> Result<Value> {
        match self {
            Some(value) => value.to_value(),
            None => Ok(Value::Null),
        }
    }
}

/// A model field stored as a JSON document.
///
/// [`Row`] exposes SQLite's storage shape, so a JSON column arrives as `TEXT`.
/// Plain [`Value`] fields therefore load JSON as a string. `Json<T>` closes that
/// gap: it serializes `T` to JSON text on export and parses it on load, so
/// object, array and scalar documents round-trip through a model.
///
/// This is the explicit opt-in for `json` collection fields. Use
/// `Option<Json<T>>` to map a nullable JSON column.
///
/// ```
/// use ferrobase_dbx::{FromValue, Json, ToValue, Value};
/// use serde_json::json;
///
/// let field = Json(json!({"tags": ["rust"]}));
/// assert_eq!(
///     field.to_value().unwrap(),
///     Value::String(r#"{"tags":["rust"]}"#.to_owned())
/// );
/// assert_eq!(
///     Json::<Value>::from_value(&Value::String(r#"{"tags":["rust"]}"#.to_owned())).unwrap(),
///     field
/// );
/// ```
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Json<T>(pub T);

impl<T: serde::Serialize> ToValue for Json<T> {
    fn to_value(&self) -> Result<Value> {
        // Store JSON documents as text (including quoted top-level strings),
        // which is what the `json` collection field persists.
        serde_json::to_string(&self.0)
            .map(Value::String)
            .map_err(|error| DbxError::InvalidJson(error.to_string()))
    }
}

impl<T: serde::de::DeserializeOwned> FromValue for Json<T> {
    fn from_value(value: &Value) -> Result<Self> {
        let parsed = match value {
            Value::String(text) => serde_json::from_str(text),
            other => serde_json::from_value(other.clone()),
        };
        parsed
            .map(Json)
            .map_err(|error| DbxError::InvalidJson(error.to_string()))
    }
}

fn invalid_value(expected: &'static str, value: &Value) -> DbxError {
    DbxError::InvalidValue {
        expected,
        actual: value_type(value),
    }
}

fn value_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

pub(crate) fn rows_to_models<T: FromRow>(rows: Vec<Row>) -> Result<Vec<T>> {
    rows.iter().map(T::from_row).collect()
}

/// Convert a JSON value to the SQLite storage value it represents.
///
/// `rusqlite`'s own `ToSql` implementation for `serde_json::Value` serializes
/// the value as JSON, which would store a string with its surrounding quotes and
/// a boolean as the text `true`/`false`. dbx binds the underlying value instead:
///
/// | JSON            | SQLite                    |
/// |-----------------|---------------------------|
/// | `null`          | `NULL`                    |
/// | `true`/`false`  | `INTEGER` 1/0             |
/// | integer number  | `INTEGER`                 |
/// | real number     | `REAL`                    |
/// | string          | `TEXT` (no JSON quoting)  |
/// | array/object    | `TEXT` containing JSON    |
pub(crate) fn to_sql_value(value: &Value) -> SqlValue {
    match value {
        Value::Null => SqlValue::Null,
        Value::Bool(boolean) => SqlValue::Integer(i64::from(*boolean)),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                SqlValue::Integer(integer)
            } else if let Some(integer) =
                number.as_u64().and_then(|value| i64::try_from(value).ok())
            {
                SqlValue::Integer(integer)
            } else if let Some(real) = number.as_f64() {
                SqlValue::Real(real)
            } else {
                SqlValue::Text(value.to_string())
            }
        }
        Value::String(text) => SqlValue::Text(text.clone()),
        Value::Array(_) | Value::Object(_) => SqlValue::Text(value.to_string()),
    }
}

fn value_from_ref(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(integer) => Value::from(integer),
        ValueRef::Real(real) => Number::from_f64(real).map_or(Value::Null, Value::Number),
        ValueRef::Text(text) => Value::String(String::from_utf8_lossy(text).into_owned()),
        ValueRef::Blob(bytes) => Value::Array(bytes.iter().copied().map(Value::from).collect()),
    }
}

/// Wrap a statement as `SELECT COUNT(*) FROM (<sql>)`.
///
/// Trailing semicolons are removed because SQLite does not allow them inside a
/// subquery. Bound values keep their order, so `?N` placeholders stay valid.
pub(crate) fn count_over(expression: SqlExpr) -> Result<SqlExpr> {
    let inner = expression
        .sql
        .trim()
        .trim_end_matches(';')
        .trim_end()
        .to_owned();
    Ok(SqlExpr::new(
        format!("SELECT COUNT(*) FROM ({inner})"),
        expression.params,
    ))
}

/// Execute a mutation on the serialized writer (or the active transaction
/// scope), watching `cancellation`.
pub(crate) async fn run_execute(
    db: &Database,
    expression: SqlExpr,
    cancellation: Option<CancellationToken>,
) -> Result<usize> {
    db.with_write_until(cancellation, move |conn| {
        conn.execute(
            &expression.sql,
            params_from_iter(expression.params.iter().map(to_sql_value)),
        )
    })
    .await
    .map_err(DbxError::from)
}

/// Run a SELECT on the read pool (or the active transaction scope) and collect
/// every row.
pub(crate) async fn fetch_rows(
    db: &Database,
    expression: SqlExpr,
    cancellation: Option<CancellationToken>,
) -> Result<Vec<Row>> {
    db.with_conn_until(cancellation, move |conn| {
        let mut statement = conn.prepare(&expression.sql)?;
        let columns: Vec<String> = statement.column_names().map(str::to_owned).collect();
        let mut rows =
            statement.query(params_from_iter(expression.params.iter().map(to_sql_value)))?;
        let mut collected = Vec::new();
        while let Some(row) = rows.next()? {
            let mut values = Vec::with_capacity(columns.len());
            for index in 0..columns.len() {
                values.push(value_from_ref(row.get_ref(index)?));
            }
            collected.push(Row::new(columns.clone(), values));
        }
        Ok(collected)
    })
    .await
    .map_err(DbxError::from)
}

/// Run a ready-made `SELECT COUNT(*) ...` statement on the read pool.
pub(crate) async fn count_rows(
    db: &Database,
    expression: SqlExpr,
    cancellation: Option<CancellationToken>,
) -> Result<usize> {
    db.with_conn_until(cancellation, move |conn| {
        let mut statement = conn.prepare(&expression.sql)?;
        let count: i64 = statement.query_row(
            params_from_iter(expression.params.iter().map(to_sql_value)),
            |row| row.get(0),
        )?;
        Ok(count)
    })
    .await
    .map_err(DbxError::from)
    .and_then(|count| {
        usize::try_from(count).map_err(|_| DbxError::InvalidValue {
            expected: "non-negative row count",
            actual: "negative integer",
        })
    })
}

/// A statement that [`crate::DualBuilder`] can execute.
///
/// Implemented by [`Query`] (raw SQL and CRUD), [`SelectQuery`] (structured
/// SELECT) and [`crate::Ddl`] (schema statements). Implementations never
/// re-render SQL: they return the same [`SqlExpr`] the statement already
/// produces, so routing adds no rendering path of its own.
pub trait Executable {
    /// Rendered SQL and bound values for the statement itself.
    fn sql_expr(&self) -> Result<SqlExpr>;

    /// Rendered SQL and bound values for a row count of the statement.
    ///
    /// The default wraps [`Executable::sql_expr`] as
    /// `SELECT COUNT(*) FROM (<sql>)`; [`SelectQuery`] overrides it so the
    /// count ignores paging, matching [`SelectQuery::count`].
    fn count_sql_expr(&self) -> Result<SqlExpr> {
        count_over(self.sql_expr()?)
    }

    /// Cancellation token attached by `with_context`, if any.
    fn cancellation(&self) -> Option<&CancellationToken> {
        None
    }
}

impl Executable for Query {
    fn sql_expr(&self) -> Result<SqlExpr> {
        self.to_sql()
    }

    fn cancellation(&self) -> Option<&CancellationToken> {
        Query::cancellation(self)
    }
}

impl Executable for SelectQuery {
    fn sql_expr(&self) -> Result<SqlExpr> {
        self.to_sql()
    }

    fn count_sql_expr(&self) -> Result<SqlExpr> {
        self.to_count_sql()
    }

    fn cancellation(&self) -> Option<&CancellationToken> {
        SelectQuery::cancellation(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sample_subquery_wraps_the_view_and_binds_the_limit() {
        let statement = Query::sample_subquery(
            r#"SELECT "id", "title" FROM "posts" WHERE published = 1"#,
            10,
        )
        .to_sql()
        .expect("sample statement");

        assert_eq!(
            statement.sql,
            r#"SELECT * FROM (SELECT "id", "title" FROM "posts" WHERE published = 1) LIMIT ?1"#
        );
        assert_eq!(statement.params, vec![json!(10)]);
    }

    #[test]
    fn sample_subquery_keeps_the_inner_query_verbatim() {
        let statement = Query::sample_subquery("SELECT 1 AS id", 0)
            .to_sql()
            .expect("sample statement");
        assert_eq!(statement.sql, "SELECT * FROM (SELECT 1 AS id) LIMIT ?1");
        assert_eq!(statement.params, vec![json!(0)]);
    }
}
