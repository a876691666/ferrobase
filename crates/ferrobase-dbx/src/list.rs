//! Record-list page and count statements (`ListQuery`).
//!
//! [`crate::SelectQuery`] models a single-table SELECT whose projection is a
//! column list, whose ORDER BY is one or more quoted columns, and whose count
//! is `SELECT COUNT(*)`. PocketBase's record list is a different shape:
//!
//! - the base projection is `"table".*`, so columns added by resolver joins
//!   never leak into the serialized record;
//! - a dotted relation sort appends resolver `LEFT JOIN` steps and turns the
//!   page into `SELECT DISTINCT "table".*`, because a multi-valued relation
//!   join produces one row per related record;
//! - the ORDER BY is resolver SQL (`"alias"."column" ASC`, `RANDOM()`,
//!   `"_rowid_" ASC`), not a column name the builder could quote;
//! - the page count is `COUNT(DISTINCT "table".id)` over the same joins and
//!   WHERE clause.
//!
//! [`ListQuery`] keeps that structural shape in dbx. Table names, join SQL and
//! ORDER BY terms are trusted resolver output (the same rule as [`crate::RawExpr`]);
//! only the WHERE expression values and the paging values are bound, and they
//! are numbered by one [`crate::BuildContext`] in render order
//! (WHERE values first, then `LIMIT`/`OFFSET`).
//!
//! ```
//! use ferrobase_dbx::{HashExp, Join, ListQuery, params};
//! use serde_json::json;
//!
//! let page = ListQuery::new("posts")
//!     .with_distinct(true)
//!     .join(Join::new(r#""authors""#, "posts_author", r#""posts_author"."id" = "posts"."author""#))
//!     .where_(HashExp::new(params([("published", json!(true))])))
//!     .order_by(r#""posts_author"."name" ASC"#)
//!     .limit(30)
//!     .offset(0);
//!
//! assert_eq!(
//!     page.to_sql().unwrap().sql,
//!     r#"SELECT DISTINCT "posts".* FROM "posts" LEFT JOIN "authors" AS "posts_author" ON "posts_author"."id" = "posts"."author" WHERE "published" = ?1 ORDER BY "posts_author"."name" ASC LIMIT ?2 OFFSET ?3"#
//! );
//! assert_eq!(
//!     page.to_count_sql().unwrap().sql,
//!     r#"SELECT COUNT(DISTINCT "posts".id) FROM "posts" LEFT JOIN "authors" AS "posts_author" ON "posts_author"."id" = "posts"."author" WHERE "published" = ?1"#
//! );
//! ```

use serde_json::Value;

use crate::error::{DbxError, Result};
use crate::expression::{
    BuildContext, Expression, SqlExpr, quote_identifier, quote_simple_table_name,
};

/// One trusted `LEFT JOIN` step appended to a [`ListQuery`].
///
/// Mirrors the resolver's join shape (`table` may be a quoted table name or a
/// table-valued expression such as `json_each(...)`); `on` is trusted resolver
/// SQL. The alias is quoted by the renderer, exactly like the resolver's own
/// `LEFT JOIN` rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Join {
    table: String,
    alias: String,
    on: String,
}

impl Join {
    /// Create a join step from trusted SQL pieces.
    pub fn new(table: impl Into<String>, alias: impl Into<String>, on: impl Into<String>) -> Self {
        Self {
            table: table.into(),
            alias: alias.into(),
            on: on.into(),
        }
    }

    /// The joined table name or table-valued expression.
    pub fn table(&self) -> &str {
        &self.table
    }

    /// The join alias (quoted when rendered).
    pub fn alias(&self) -> &str {
        &self.alias
    }

    /// The trusted `ON` condition.
    pub fn on(&self) -> &str {
        &self.on
    }
}

/// A PocketBase record-list page and its `COUNT(DISTINCT id)` companion.
///
/// See the [module docs](self) for the shape and the trusted/bound split.
#[derive(Default)]
pub struct ListQuery {
    table: String,
    distinct: bool,
    joins: Vec<Join>,
    filter: Option<Box<dyn Expression>>,
    order_by: Vec<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

impl ListQuery {
    /// Start a list query over `table` (an unquoted collection name).
    pub fn new(table: impl Into<String>) -> Self {
        Self {
            table: table.into(),
            ..Self::default()
        }
    }

    /// Control the page's `DISTINCT` (Go enables it whenever a sort join is
    /// present so multi-valued joins cannot duplicate base records).
    pub fn with_distinct(mut self, distinct: bool) -> Self {
        self.distinct = distinct;
        self
    }

    /// Append one resolver join step.
    pub fn join(mut self, join: Join) -> Self {
        self.joins.push(join);
        self
    }

    /// Append several resolver join steps in order.
    pub fn joins(mut self, joins: impl IntoIterator<Item = Join>) -> Self {
        self.joins.extend(joins);
        self
    }

    /// Set the `WHERE` expression. Values are bound in render order.
    pub fn where_(mut self, expression: impl Expression + 'static) -> Self {
        self.filter = Some(Box::new(expression));
        self
    }

    /// Append one trusted `ORDER BY` term (`"alias"."column" ASC`,
    /// `RANDOM()`, ...). Terms are emitted verbatim, in call order.
    pub fn order_by(mut self, term: impl Into<String>) -> Self {
        self.order_by.push(term.into());
        self
    }

    /// Append several trusted `ORDER BY` terms.
    pub fn order_by_terms(mut self, terms: impl IntoIterator<Item = String>) -> Self {
        self.order_by.extend(terms);
        self
    }

    /// Bind the page size.
    pub fn limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Bind the page offset.
    pub fn offset(mut self, offset: usize) -> Self {
        self.offset = Some(offset);
        self
    }

    /// Render the page SELECT.
    pub fn to_sql(&self) -> Result<SqlExpr> {
        self.render(false)
    }

    /// Render the `COUNT(DISTINCT "table".id)` companion.
    ///
    /// Ordering and paging are ignored, so the count covers every row the page
    /// query could return.
    pub fn to_count_sql(&self) -> Result<SqlExpr> {
        self.render(true)
    }

    fn render(&self, count_only: bool) -> Result<SqlExpr> {
        if self.table.is_empty() {
            return Err(DbxError::MissingTable);
        }

        let table = quote_simple_table_name(&self.table);
        let mut ctx = BuildContext::new();
        if count_only {
            ctx.push_sql("SELECT COUNT(DISTINCT ");
            ctx.push_sql(&table);
            ctx.push_sql(".id) FROM ");
        } else {
            ctx.push_sql("SELECT ");
            if self.distinct {
                ctx.push_sql("DISTINCT ");
            }
            ctx.push_sql(&table);
            ctx.push_sql(".* FROM ");
        }
        ctx.push_sql(&table);

        for join in &self.joins {
            ctx.push_sql(" LEFT JOIN ");
            ctx.push_sql(&join.table);
            ctx.push_sql(" AS ");
            ctx.push_sql(&quote_identifier(&join.alias));
            ctx.push_sql(" ON ");
            ctx.push_sql(&join.on);
        }

        if let Some(filter) = &self.filter {
            ctx.push_sql(" WHERE ");
            filter.build(&mut ctx)?;
        }

        if count_only {
            return Ok(ctx.finish());
        }

        if !self.order_by.is_empty() {
            ctx.push_sql(" ORDER BY ");
            for (index, term) in self.order_by.iter().enumerate() {
                if index > 0 {
                    ctx.push_sql(", ");
                }
                ctx.push_sql(term);
            }
        }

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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{And, HashExp, NewExp, RawExpr, params};
    use serde_json::json;

    #[test]
    fn page_renders_distinct_joins_order_and_binds_paging_after_the_filter() {
        let query = ListQuery::new("posts")
            .with_distinct(true)
            .join(Join::new(
                r#""authors""#,
                "posts_author",
                r#""posts_author"."id" = "posts"."author""#,
            ))
            .where_(And::new(vec![
                Box::new(HashExp::new(params([("published", json!(true))]))),
                Box::new(RawExpr::new("(owner = ?)", vec![json!("u1")])),
            ]))
            .order_by(r#""posts_author"."name" ASC"#)
            .order_by("RANDOM()")
            .limit(30)
            .offset(60);

        let expression = query.to_sql().expect("page");
        assert_eq!(
            expression.sql,
            r#"SELECT DISTINCT "posts".* FROM "posts" LEFT JOIN "authors" AS "posts_author" ON "posts_author"."id" = "posts"."author" WHERE ("published" = ?1 AND (owner = ?2)) ORDER BY "posts_author"."name" ASC, RANDOM() LIMIT ?3 OFFSET ?4"#
        );
        assert_eq!(
            expression.params,
            vec![json!(true), json!("u1"), json!(30), json!(60)]
        );
    }

    #[test]
    fn count_ignores_ordering_and_paging() {
        let query = ListQuery::new("posts")
            .with_distinct(true)
            .join(Join::new(
                r#""authors""#,
                "posts_author",
                r#""posts_author"."id" = "posts"."author""#,
            ))
            .where_(NewExp::new(
                "published = {:published}",
                params([("published", json!(true))]),
            ))
            .order_by(r#""posts_author"."name" ASC"#)
            .limit(30)
            .offset(60);

        let expression = query.to_count_sql().expect("count");
        assert_eq!(
            expression.sql,
            r#"SELECT COUNT(DISTINCT "posts".id) FROM "posts" LEFT JOIN "authors" AS "posts_author" ON "posts_author"."id" = "posts"."author" WHERE published = ?1"#
        );
        assert_eq!(expression.params, vec![json!(true)]);
    }

    #[test]
    fn page_without_distinct_or_filter_keeps_the_base_projection() {
        let query = ListQuery::new("posts").limit(10).offset(0);
        let expression = query.to_sql().expect("page");
        assert_eq!(
            expression.sql,
            r#"SELECT "posts".* FROM "posts" LIMIT ?1 OFFSET ?2"#
        );
        assert_eq!(expression.params, vec![json!(10), json!(0)]);
    }

    #[test]
    fn empty_table_and_malformed_filter_are_reported_at_render_time() {
        assert_eq!(
            ListQuery::new("").to_sql().unwrap_err(),
            DbxError::MissingTable
        );
        assert_eq!(
            ListQuery::new("posts")
                .where_(RawExpr::new("id = ?", Vec::new()))
                .to_sql()
                .unwrap_err(),
            DbxError::RawParamCountMismatch {
                placeholders: 1,
                params: 0,
            }
        );
    }
}
