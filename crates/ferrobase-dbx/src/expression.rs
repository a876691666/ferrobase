use std::collections::HashMap;

use crate::error::{DbxError, Result};
use crate::params::Params;
use serde_json::Value;

/// A rendered SQL fragment and its positional values.
///
/// `sql` contains `?1`, `?2`, ... placeholders in the same order as `params`.
/// Values are never interpolated into the SQL string.
#[derive(Debug, Clone, PartialEq)]
pub struct SqlExpr {
    pub sql: String,
    pub params: Vec<Value>,
}

impl SqlExpr {
    /// Create a fragment from already-rendered SQL and values.
    pub fn new(sql: impl Into<String>, params: Vec<Value>) -> Self {
        Self {
            sql: sql.into(),
            params,
        }
    }

    /// True when the fragment has no SQL.
    pub fn is_empty(&self) -> bool {
        self.sql.is_empty()
    }

    /// Render a positional placeholder for SQLite.
    pub fn placeholder(index: usize) -> String {
        format!("?{index}")
    }
}

/// State shared by nested expression builders.
///
/// A builder appends SQL and binds values in traversal order, so composing
/// expressions cannot produce duplicate `?1` placeholders.
#[derive(Debug, Default)]
pub struct BuildContext {
    sql: String,
    params: Vec<Value>,
    next: usize,
}

impl BuildContext {
    /// Create an empty context; the first bind is `?1`.
    pub fn new() -> Self {
        Self {
            sql: String::new(),
            params: Vec::new(),
            next: 1,
        }
    }

    /// Append literal SQL. Callers must not put untrusted values here.
    pub fn push_sql(&mut self, sql: &str) {
        self.sql.push_str(sql);
    }

    /// Bind one value and return its `?N` placeholder.
    pub fn bind(&mut self, value: Value) -> String {
        let index = self.next;
        self.next += 1;
        self.params.push(value);
        SqlExpr::placeholder(index)
    }

    /// Index that the next [`Self::bind`] will use.
    pub fn next_index(&self) -> usize {
        self.next
    }

    /// Finish the fragment.
    pub fn finish(self) -> SqlExpr {
        SqlExpr {
            sql: self.sql,
            params: self.params,
        }
    }
}

/// A composable SQL expression.
pub trait Expression: Send + Sync {
    /// Append this expression to `ctx`.
    fn build(&self, ctx: &mut BuildContext) -> Result<()>;

    /// Render the expression into a standalone fragment.
    fn to_sql(&self) -> Result<SqlExpr> {
        let mut ctx = BuildContext::new();
        self.build(&mut ctx)?;
        Ok(ctx.finish())
    }
}

impl Expression for Box<dyn Expression> {
    fn build(&self, ctx: &mut BuildContext) -> Result<()> {
        (**self).build(ctx)
    }
}

/// Quote a SQLite identifier (`"name"`), escaping embedded quotes.
pub fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// Quote a table name. SQLite treats table and column identifiers the same.
pub fn quote_simple_table_name(name: &str) -> String {
    quote_identifier(name)
}

/// Quote a column name. SQLite treats table and column identifiers the same.
pub fn quote_simple_column_name(name: &str) -> String {
    quote_identifier(name)
}

/// Generate a positional SQLite placeholder.
pub fn generate_placeholder(index: usize) -> String {
    SqlExpr::placeholder(index)
}

/// An equality map: every entry becomes `"key" = ?`.
///
/// Null values use `IS NULL`; an empty map renders `1=1`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HashExp(pub Params);

impl HashExp {
    pub fn new(params: Params) -> Self {
        Self(params)
    }
}

impl Expression for HashExp {
    fn build(&self, ctx: &mut BuildContext) -> Result<()> {
        if self.0.is_empty() {
            ctx.push_sql("1=1");
            return Ok(());
        }

        let mut first = true;
        for (key, value) in &self.0 {
            if !first {
                ctx.push_sql(" AND ");
            }
            first = false;
            ctx.push_sql(&quote_identifier(key));
            if value.is_null() {
                ctx.push_sql(" IS NULL");
            } else {
                ctx.push_sql(" = ");
                let placeholder = ctx.bind(value.clone());
                ctx.push_sql(&placeholder);
            }
        }
        Ok(())
    }
}

/// A raw expression with named `{:name}` placeholders.
#[derive(Debug, Clone, PartialEq)]
pub struct NewExp {
    template: String,
    params: Params,
}

impl NewExp {
    /// Create an expression such as `title = {:title}`.
    pub fn new(template: impl Into<String>, params: Params) -> Self {
        Self {
            template: template.into(),
            params,
        }
    }

    /// The original template, for diagnostics.
    pub fn template(&self) -> &str {
        &self.template
    }
}

impl Expression for NewExp {
    fn build(&self, ctx: &mut BuildContext) -> Result<()> {
        let mut rest = self.template.as_str();
        let mut seen: HashMap<String, usize> = HashMap::new();

        while let Some(start) = rest.find("{:") {
            ctx.push_sql(&rest[..start]);
            let after = &rest[start + 2..];
            let end = after.find('}').ok_or(DbxError::UnterminatedPlaceholder)?;
            let raw_name = &after[..end];
            let name = raw_name.trim();
            if name.is_empty() {
                return Err(DbxError::EmptyParamName);
            }
            if name.contains('{') || name.contains(':') {
                return Err(DbxError::InvalidParamName(raw_name.to_string()));
            }

            let value = self
                .params
                .get(name)
                .ok_or_else(|| DbxError::MissingParam(name.to_string()))?;

            if let Some(index) = seen.get(name) {
                ctx.push_sql(&SqlExpr::placeholder(*index));
            } else {
                let index = ctx.next_index();
                let placeholder = ctx.bind(value.clone());
                ctx.push_sql(&placeholder);
                seen.insert(name.to_string(), index);
            }

            rest = &after[end + 1..];
        }

        ctx.push_sql(rest);
        Ok(())
    }
}

/// Combine expressions with `AND`. One child is returned unchanged; an empty
/// list renders `1=1`.
#[derive(Default)]
pub struct And(pub Vec<Box<dyn Expression>>);

impl And {
    pub fn new(expressions: Vec<Box<dyn Expression>>) -> Self {
        Self(expressions)
    }
}

impl Expression for And {
    fn build(&self, ctx: &mut BuildContext) -> Result<()> {
        match self.0.as_slice() {
            [] => {
                ctx.push_sql("1=1");
                Ok(())
            }
            [one] => one.build(ctx),
            many => {
                ctx.push_sql("(");
                for (index, expression) in many.iter().enumerate() {
                    if index > 0 {
                        ctx.push_sql(" AND ");
                    }
                    expression.build(ctx)?;
                }
                ctx.push_sql(")");
                Ok(())
            }
        }
    }
}

/// Combine expressions with `OR`. One child is returned unchanged; an empty
/// list renders `1=0`.
#[derive(Default)]
pub struct Or(pub Vec<Box<dyn Expression>>);

impl Or {
    pub fn new(expressions: Vec<Box<dyn Expression>>) -> Self {
        Self(expressions)
    }
}

impl Expression for Or {
    fn build(&self, ctx: &mut BuildContext) -> Result<()> {
        match self.0.as_slice() {
            [] => {
                ctx.push_sql("1=0");
                Ok(())
            }
            [one] => one.build(ctx),
            many => {
                ctx.push_sql("(");
                for (index, expression) in many.iter().enumerate() {
                    if index > 0 {
                        ctx.push_sql(" OR ");
                    }
                    expression.build(ctx)?;
                }
                ctx.push_sql(")");
                Ok(())
            }
        }
    }
}

/// Negate an expression: `NOT (expr)`.
pub struct Not(pub Box<dyn Expression>);

/// `NOT (expr)`.
pub fn not(expression: Box<dyn Expression>) -> Not {
    Not(expression)
}

impl Expression for Not {
    fn build(&self, ctx: &mut BuildContext) -> Result<()> {
        ctx.push_sql("NOT (");
        self.0.build(ctx)?;
        ctx.push_sql(")");
        Ok(())
    }
}

/// Build an `IN (...)` expression from literal values.
#[derive(Debug)]
pub struct In {
    column: String,
    values: Vec<Value>,
    negate: bool,
}

/// `column IN (?, ?, ...)`. An empty list renders `1=0`.
pub fn is_in(column: impl Into<String>, values: Vec<Value>) -> In {
    In {
        column: column.into(),
        values,
        negate: false,
    }
}

/// `column NOT IN (?, ?, ...)`. An empty list renders `1=1`.
pub fn not_in(column: impl Into<String>, values: Vec<Value>) -> In {
    In {
        column: column.into(),
        values,
        negate: true,
    }
}

impl Expression for In {
    fn build(&self, ctx: &mut BuildContext) -> Result<()> {
        if self.values.is_empty() {
            ctx.push_sql(if self.negate { "1=1" } else { "1=0" });
            return Ok(());
        }

        ctx.push_sql(&quote_identifier(&self.column));
        ctx.push_sql(if self.negate { " NOT IN (" } else { " IN (" });
        for (index, value) in self.values.iter().enumerate() {
            if index > 0 {
                ctx.push_sql(", ");
            }
            let placeholder = ctx.bind(value.clone());
            ctx.push_sql(&placeholder);
        }
        ctx.push_sql(")");
        Ok(())
    }
}

/// Build a `LIKE` expression.
#[derive(Debug)]
pub struct Like {
    column: String,
    pattern: Value,
    negate: bool,
}

/// `column LIKE ?`.
pub fn like(column: impl Into<String>, pattern: impl Into<Value>) -> Like {
    Like {
        column: column.into(),
        pattern: pattern.into(),
        negate: false,
    }
}

/// `column NOT LIKE ?`.
pub fn not_like(column: impl Into<String>, pattern: impl Into<Value>) -> Like {
    Like {
        column: column.into(),
        pattern: pattern.into(),
        negate: true,
    }
}

impl Expression for Like {
    fn build(&self, ctx: &mut BuildContext) -> Result<()> {
        ctx.push_sql(&quote_identifier(&self.column));
        ctx.push_sql(if self.negate { " NOT LIKE " } else { " LIKE " });
        let placeholder = ctx.bind(self.pattern.clone());
        ctx.push_sql(&placeholder);
        Ok(())
    }
}

/// Build an inclusive `BETWEEN` expression.
#[derive(Debug)]
pub struct Between {
    column: String,
    low: Value,
    high: Value,
    negate: bool,
}

/// `column BETWEEN ? AND ?`.
pub fn between(
    column: impl Into<String>,
    low: impl Into<Value>,
    high: impl Into<Value>,
) -> Between {
    Between {
        column: column.into(),
        low: low.into(),
        high: high.into(),
        negate: false,
    }
}

/// `column NOT BETWEEN ? AND ?`.
pub fn not_between(
    column: impl Into<String>,
    low: impl Into<Value>,
    high: impl Into<Value>,
) -> Between {
    Between {
        column: column.into(),
        low: low.into(),
        high: high.into(),
        negate: true,
    }
}

impl Expression for Between {
    fn build(&self, ctx: &mut BuildContext) -> Result<()> {
        ctx.push_sql(&quote_identifier(&self.column));
        ctx.push_sql(if self.negate {
            " NOT BETWEEN "
        } else {
            " BETWEEN "
        });
        let low = ctx.bind(self.low.clone());
        ctx.push_sql(&low);
        ctx.push_sql(" AND ");
        let high = ctx.bind(self.high.clone());
        ctx.push_sql(&high);
        Ok(())
    }
}

/// Wrap a raw subquery in `EXISTS (...)` or `NOT EXISTS (...)`.
#[derive(Debug)]
pub struct Exists {
    sql: String,
    negate: bool,
}

/// `EXISTS (sql)`.
pub fn exists(sql: impl Into<String>) -> Exists {
    Exists {
        sql: sql.into(),
        negate: false,
    }
}

/// `NOT EXISTS (sql)`.
pub fn not_exists(sql: impl Into<String>) -> Exists {
    Exists {
        sql: sql.into(),
        negate: true,
    }
}

impl Expression for Exists {
    fn build(&self, ctx: &mut BuildContext) -> Result<()> {
        ctx.push_sql(if self.negate {
            "NOT EXISTS ("
        } else {
            "EXISTS ("
        });
        ctx.push_sql(&self.sql);
        ctx.push_sql(")");
        Ok(())
    }
}

/// `EXISTS (SELECT 1 FROM json_each("table"."column") WHERE value = ?)`.
///
/// PocketBase stores multi-valued relations/selects as a JSON array column and
/// tests membership with SQLite's set-returning `json_each`. `SelectQuery` has
/// no set-returning-function join, so this expression keeps the trusted
/// table/column identifiers here while the searched value stays bound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonEachExists {
    table: String,
    column: String,
    value: Value,
}

/// `EXISTS (SELECT 1 FROM json_each("table"."column") WHERE value = ?)`.
///
/// `table` is an unquoted table name and `column` an unquoted column name;
/// both are quoted by the renderer. `value` is bound, never interpolated.
pub fn json_each_exists(
    table: impl Into<String>,
    column: impl Into<String>,
    value: impl Into<Value>,
) -> JsonEachExists {
    JsonEachExists {
        table: table.into(),
        column: column.into(),
        value: value.into(),
    }
}

impl Expression for JsonEachExists {
    fn build(&self, ctx: &mut BuildContext) -> Result<()> {
        ctx.push_sql("EXISTS (SELECT 1 FROM json_each(");
        ctx.push_sql(&quote_identifier(&self.table));
        ctx.push_sql(".");
        ctx.push_sql(&quote_identifier(&self.column));
        ctx.push_sql(") WHERE value = ");
        let placeholder = ctx.bind(self.value.clone());
        ctx.push_sql(&placeholder);
        ctx.push_sql(")");
        Ok(())
    }
}

/// PocketBase's `dbutils.JSONEach(column)` table-valued source.
///
/// Multi-valued fields are stored as JSON arrays, but records written before a
/// field became multi-value may hold a legacy scalar (or an empty value). Like
/// Go, this source coerces a non-array value into a one-element array so the
/// join still matches. `column` is an unquoted column name; every occurrence is
/// quoted by the renderer and the fragment carries no bound values.
///
/// ```
/// use ferrobase_dbx::json_each_source;
///
/// assert_eq!(
///     json_each_source("doc").sql,
///     r#"json_each(CASE WHEN iif(json_valid("doc"), json_type("doc") = 'array', FALSE) THEN "doc" ELSE json_array("doc") END)"#
/// );
/// ```
pub fn json_each_source(column: impl Into<String>) -> SqlExpr {
    let column = quote_identifier(&column.into());
    SqlExpr::new(
        format!(
            "json_each(CASE WHEN iif(json_valid({column}), json_type({column}) = 'array', FALSE) \
             THEN {column} ELSE json_array({column}) END)"
        ),
        Vec::new(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_each_source_renders_pocketbase_guard_and_quotes_the_column() {
        let source = json_each_source("doc");
        assert_eq!(
            source.sql,
            r#"json_each(CASE WHEN iif(json_valid("doc"), json_type("doc") = 'array', FALSE) THEN "doc" ELSE json_array("doc") END)"#
        );
        assert!(source.params.is_empty());

        // An identifier with an embedded double quote is escaped, not spliced.
        let quoted = json_each_source(r#"a"b"#);
        assert!(
            quoted.sql.contains(r#"json_valid("a""b")"#),
            "{}",
            quoted.sql
        );
    }
}
