//! Record-list page and count statements (`ListQuery`).
//!
//! [`crate::SelectQuery`] models a SELECT whose projection is a column list,
//! whose ORDER BY is one or more quoted columns, and whose count is
//! `SELECT COUNT(*)`. PocketBase's record list is a different shape:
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
//! [`ListQuery`] keeps that structural shape as a thin wrapper over
//! [`crate::SelectQuery`]: it builds the record-list projection
//! (`"table".*`), sets the join list, DISTINCT flag, trusted ORDER BY terms and
//! paging on the inner query, and delegates both renderers. Table names, join
//! SQL and ORDER BY terms are trusted resolver output (the same rule as
//! [`crate::RawExpr`]); only the WHERE expression values and the paging values
//! are bound, and they are numbered by one [`crate::BuildContext`] in render
//! order (join values first, then WHERE values, then `LIMIT`/`OFFSET`).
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

use crate::error::Result;
use crate::expression::{Expression, SqlExpr};
use crate::query::SelectQuery;

pub use crate::query::{Join, JoinKind};

/// A PocketBase record-list page and its `COUNT(DISTINCT id)` companion.
///
/// See the [module docs](self) for the shape and the trusted/bound split. The
/// query is a thin wrapper over [`crate::SelectQuery`]; every method keeps the
/// builder-consuming signature it had before the unification.
pub struct ListQuery {
    inner: SelectQuery,
}

impl Default for ListQuery {
    fn default() -> Self {
        Self::new("")
    }
}

impl ListQuery {
    /// Start a list query over `table` (an unquoted collection name).
    pub fn new(table: impl Into<String>) -> Self {
        Self {
            inner: SelectQuery::select_all_from(table),
        }
    }

    /// Control the page's `DISTINCT` (Go enables it whenever a sort join is
    /// present so multi-valued joins cannot duplicate base records).
    pub fn with_distinct(mut self, distinct: bool) -> Self {
        self.inner = self.inner.with_distinct(distinct);
        self
    }

    /// Append one resolver join step.
    pub fn join(mut self, join: Join) -> Self {
        self.inner = self.inner.join(join);
        self
    }

    /// Append several resolver join steps in order.
    pub fn joins(mut self, joins: impl IntoIterator<Item = Join>) -> Self {
        self.inner = self.inner.joins(joins);
        self
    }

    /// Set the `WHERE` expression. Values are bound in render order.
    pub fn where_(mut self, expression: impl Expression + 'static) -> Self {
        self.inner = self.inner.where_(expression);
        self
    }

    /// Append one trusted `ORDER BY` term (`"alias"."column" ASC`,
    /// `RANDOM()`, ...). Terms are emitted verbatim, in call order.
    pub fn order_by(mut self, term: impl Into<String>) -> Self {
        self.inner = self.inner.order_by_raw(term);
        self
    }

    /// Append several trusted `ORDER BY` terms.
    pub fn order_by_terms(mut self, terms: impl IntoIterator<Item = String>) -> Self {
        self.inner = self.inner.order_by_raw_terms(terms);
        self
    }

    /// Bind the page size.
    pub fn limit(mut self, limit: usize) -> Self {
        self.inner = self.inner.limit(limit);
        self
    }

    /// Bind the page offset.
    pub fn offset(mut self, offset: usize) -> Self {
        self.inner = self.inner.offset(offset);
        self
    }

    /// Render the page SELECT.
    pub fn to_sql(&self) -> Result<SqlExpr> {
        self.inner.to_sql()
    }

    /// Render the `COUNT(DISTINCT "table".id)` companion.
    ///
    /// Ordering and paging are ignored, so the count covers every row the page
    /// query could return.
    pub fn to_count_sql(&self) -> Result<SqlExpr> {
        self.inner.to_count_sql()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::DbxError;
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

    #[test]
    fn inner_join_renders_pocketbase_json_each_probe() {
        let page = ListQuery::new("posts")
            .join(
                Join::inner(
                    r#"json_each(CASE WHEN iif(json_valid("doc"), json_type("doc") = 'array', FALSE) THEN "doc" ELSE json_array("doc") END)"#,
                    "_je_file",
                    "_je_file.value = ?",
                )
                .with_params([json!("file_ab12.txt")]),
            )
            .limit(1);

        let expression = page.to_sql().expect("inner join probe");
        assert_eq!(
            expression.sql,
            r#"SELECT "posts".* FROM "posts" INNER JOIN json_each(CASE WHEN iif(json_valid("doc"), json_type("doc") = 'array', FALSE) THEN "doc" ELSE json_array("doc") END) AS "_je_file" ON _je_file.value = ?1 LIMIT ?2"#
        );
        assert_eq!(expression.params, vec![json!("file_ab12.txt"), json!(1)]);
        assert_eq!(
            page.to_count_sql().expect("count").params,
            vec![json!("file_ab12.txt")]
        );
    }

    #[test]
    fn join_kind_defaults_to_left_and_on_values_are_rebased() {
        let left = Join::new(
            r#""authors""#,
            "posts_author",
            r#""posts_author"."id" = "posts"."author""#,
        );
        assert_eq!(left.kind(), JoinKind::Left);
        assert!(left.params().is_empty());

        let inner = Join::inner(r#""authors""#, "posts_author", r#""posts_author"."id" = ?"#)
            .with_params([json!("a1")]);
        assert_eq!(inner.kind(), JoinKind::Inner);
        assert_eq!(inner.params(), [json!("a1")]);

        let page = ListQuery::new("posts")
            .join(inner)
            .where_(RawExpr::new("published = ?", vec![json!(true)]))
            .to_sql()
            .expect("rebased join values");
        assert_eq!(
            page.sql,
            r#"SELECT "posts".* FROM "posts" INNER JOIN "authors" AS "posts_author" ON "posts_author"."id" = ?1 WHERE published = ?2"#
        );
        assert_eq!(page.params, vec![json!("a1"), json!(true)]);
    }

    #[test]
    fn join_on_placeholder_and_value_counts_must_match() {
        let query = ListQuery::new("posts").join(Join::inner(
            r#""authors""#,
            "posts_author",
            r#""posts_author"."id" = ? AND "posts_author"."email" = ?"#,
        ));
        assert_eq!(
            query.to_sql().unwrap_err(),
            DbxError::RawParamCountMismatch {
                placeholders: 2,
                params: 0,
            }
        );
    }
}
