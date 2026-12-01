//! Relation-path rendering tests for the filter compiler.
//!
//! The schema-aware resolver lives in `ferrobase-schema`; these tests pin the
//! generic rendering contract: a field may carry a correlated relation path and
//! the renderer reproduces PocketBase's `LEFT JOIN` + multi-match semantics
//! inside a correlated `EXISTS` product.

use ferrobase_filter::{
    Expr, FilterError, RelationJoin, RelationPath, ResolvedField, Resolver, parse,
};
use serde_json::{Value, json};

/// Resolver that maps a few identifiers to relation-path leaves.
struct RelationResolver;

impl RelationResolver {
    fn author(name: &str) -> ResolvedField {
        ResolvedField::expression(name).with_relation_path(RelationPath::new(vec![
            RelationJoin::new(
                "\"users\"",
                "posts_author",
                "\"posts_author\".\"id\" = \"posts\".\"author\"",
            ),
        ]))
    }

    fn auth(name: &str) -> ResolvedField {
        ResolvedField::expression(name).with_relation_path(RelationPath::new(vec![
            RelationJoin::new("\"users\"", "__auth_users", "__auth_users.\"id\" = ?")
                .with_param("auth123"),
        ]))
    }
}

impl Resolver for RelationResolver {
    fn resolve(&mut self, identifier: &str) -> Result<ResolvedField, FilterError> {
        match identifier {
            "author.name" | "author.email" => Ok(Self::author(if identifier == "author.name" {
                "\"posts_author\".\"name\""
            } else {
                "\"posts_author\".\"email\""
            })),
            "auth.name" => Ok(Self::auth("\"__auth_users\".\"name\"")),
            "title" => Ok(ResolvedField::expression("\"title\"")),
            "tags" => Ok(ResolvedField::expression("\"tags\"")),
            other => Err(FilterError::UnresolvedIdentifier {
                identifier: other.to_owned(),
                offset: 0,
            }),
        }
    }
}

fn compile(input: &str) -> (String, Vec<Value>) {
    let expr: Expr = parse(input).unwrap_or_else(|error| panic!("parse {input:?}: {error}"));
    let compiled = expr
        .compile(&mut RelationResolver)
        .unwrap_or_else(|error| panic!("compile {input:?}: {error}"));
    assert!(
        compiled.joins.is_empty(),
        "path joins are rendered inline, not registered as outer joins"
    );
    (compiled.sql, compiled.params)
}

const AUTHOR_JOIN: &str = "AS \"posts_author\" ON \"posts_author\".\"id\" = \"posts\".\"author\"";

#[test]
fn simple_relation_path_renders_exists_product() {
    let (sql, params) = compile("author.name = 'Alice'");
    assert_eq!(
        sql,
        format!(
            "(EXISTS (SELECT 1 FROM (SELECT 1) AS \"__fb_path\" LEFT JOIN \"users\" {AUTHOR_JOIN} \
             WHERE \"posts_author\".\"name\" = ?) \
             AND NOT EXISTS (SELECT 1 FROM (SELECT 1) AS \"__fb_path\" LEFT JOIN \"users\" {AUTHOR_JOIN} \
             WHERE NOT (\"posts_author\".\"name\" = ?)))"
        )
    );
    assert_eq!(params, vec![json!("Alice"), json!("Alice")]);
}

#[test]
fn any_operator_matches_a_single_related_value() {
    let (sql, params) = compile("author.name ?= 'Alice'");
    assert_eq!(
        sql,
        format!(
            "EXISTS (SELECT 1 FROM (SELECT 1) AS \"__fb_path\" LEFT JOIN \"users\" {AUTHOR_JOIN} \
             WHERE \"posts_author\".\"name\" = ?)"
        )
    );
    assert_eq!(params, vec![json!("Alice")]);
}

#[test]
fn negative_operator_keeps_the_all_match_guard() {
    let (sql, params) = compile("author.name != 'Alice'");
    assert!(sql.contains("NOT EXISTS"), "missing guard: {sql}");
    assert_eq!(params, vec![json!("Alice"), json!("Alice")]);
}

#[test]
fn shared_paths_reuse_one_join_alias() {
    let (sql, params) = compile("author.name = author.email");
    assert_eq!(
        sql.matches("LEFT JOIN \"users\" AS \"posts_author\" ON")
            .count(),
        2,
        "one join per EXISTS: {sql}"
    );
    assert!(params.is_empty());
}

#[test]
fn join_parameters_precede_predicate_parameters() {
    let (sql, params) = compile("auth.name = 'Alice'");
    // The ON parameter is bound once per EXISTS (the predicate appears twice).
    assert_eq!(
        params,
        vec![
            json!("auth123"),
            json!("Alice"),
            json!("auth123"),
            json!("Alice")
        ]
    );
    assert_eq!(sql.matches("__auth_users.\"id\" = ?").count(), 2);
}

#[test]
fn path_against_plain_column_keeps_operand_order() {
    let (sql, params) = compile("author.name = title");
    assert!(
        sql.contains("COALESCE(\"posts_author\".\"name\", '') = COALESCE(\"title\", '')"),
        "{sql}"
    );
    assert!(params.is_empty());

    // LIKE keeps the path on the left and wraps the right column value.
    let (sql, _) = compile("author.name ~ title");
    assert!(
        sql.contains("\"posts_author\".\"name\" LIKE ('%' || \"title\" || '%') ESCAPE '\\'"),
        "{sql}"
    );
}

#[test]
fn array_sql_is_used_for_length_and_each() {
    struct ArrayResolver;
    impl Resolver for ArrayResolver {
        fn resolve(&mut self, identifier: &str) -> Result<ResolvedField, FilterError> {
            let array =
                "(CASE WHEN json_valid(\"tags\") THEN \"tags\" ELSE json_array(\"tags\") END)";
            match identifier {
                "tags" => Ok(ResolvedField::expression("\"tags\"").with_array_sql(array)),
                other => Err(FilterError::UnresolvedIdentifier {
                    identifier: other.to_owned(),
                    offset: 0,
                }),
            }
        }
    }

    let expr = parse("tags:length > 1").expect("parse");
    let compiled = expr.compile(&mut ArrayResolver).expect("compile");
    assert_eq!(
        compiled.sql,
        "json_array_length((CASE WHEN json_valid(\"tags\") THEN \"tags\" ELSE json_array(\"tags\") END)) > ?"
    );

    let expr = parse("tags:each = 'a'").expect("parse");
    let compiled = expr.compile(&mut ArrayResolver).expect("compile");
    assert!(
        compiled
            .sql
            .contains("json_each((CASE WHEN json_valid(\"tags\") THEN \"tags\" ELSE json_array(\"tags\") END))"),
        "{}",
        compiled.sql
    );
}

#[test]
fn relation_path_inside_function_arguments_is_rendered() {
    // PocketBase's `strftime` accepts a relation field as its time argument and
    // applies the usual multi-match semantics through that path.
    let (sql, params) = compile("strftime('%Y', author.name) = '2024'");
    assert_eq!(
        sql,
        format!(
            "(EXISTS (SELECT 1 FROM (SELECT 1) AS \"__fb_path\" LEFT JOIN \"users\" {AUTHOR_JOIN} \
             WHERE strftime(?,\"posts_author\".\"name\") = ?) \
             AND NOT EXISTS (SELECT 1 FROM (SELECT 1) AS \"__fb_path\" LEFT JOIN \"users\" {AUTHOR_JOIN} \
             WHERE NOT (strftime(?,\"posts_author\".\"name\") = ?)))"
        )
    );
    assert_eq!(
        params,
        vec![json!("%Y"), json!("2024"), json!("%Y"), json!("2024")]
    );
}

/// Resolver that renders one custom SQL function from already resolved
/// arguments, like a resolver forwarding a function to a SQLite extension.
struct FunctionPathResolver;

impl Resolver for FunctionPathResolver {
    fn resolve(&mut self, identifier: &str) -> Result<ResolvedField, FilterError> {
        RelationResolver.resolve(identifier)
    }

    fn resolve_function(
        &mut self,
        name: &str,
        args: &[ResolvedField],
    ) -> Result<ResolvedField, FilterError> {
        if name != "concat" {
            return Err(FilterError::UnsupportedFunction {
                name: name.to_owned(),
            });
        }
        let sql = args
            .iter()
            .map(ResolvedField::sql)
            .collect::<Vec<_>>()
            .join(" || ");
        Ok(ResolvedField::expression(format!("({sql})")))
    }
}

#[test]
fn resolver_function_arguments_can_traverse_relation_paths() {
    // A resolver-supplied SQL function receives each argument already
    // resolved. When an argument is a relation path, the function result must
    // carry that path so the renderer keeps the join alias in scope and
    // applies Go's multi-match semantics to the whole expression.
    let expr = parse("concat(author.name, '!') = 'Alice!'").expect("parse");
    let compiled = expr.compile(&mut FunctionPathResolver).expect("compile");
    assert!(
        compiled
            .sql
            .contains("LEFT JOIN \"users\" AS \"posts_author\" ON"),
        "function result lost its relation path: {}",
        compiled.sql
    );
    assert!(
        compiled.sql.contains("NOT EXISTS"),
        "non-? operator must keep the all-match guard: {}",
        compiled.sql
    );
    assert_eq!(
        compiled.params,
        vec![json!("!"), json!("Alice!"), json!("!"), json!("Alice!")]
    );

    // `?` keeps any-value semantics through the same path.
    let expr = parse("concat(author.name, '!') ?= 'Alice!'").expect("parse");
    let compiled = expr.compile(&mut FunctionPathResolver).expect("compile");
    assert!(compiled.sql.starts_with("EXISTS"), "{}", compiled.sql);
    assert_eq!(compiled.params, vec![json!("!"), json!("Alice!")]);
}
