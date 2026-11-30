//! Table-driven acceptance tests for the filter DSL and SQL renderer.

use ferrobase_filter::{
    Expr, FilterError, Join, NullFallback, ResolvedField, Resolver, SimpleResolver, parse,
};
use serde_json::{Value, json};

/// Resolver that mirrors the fake used by the records API integration tests.
fn fake() -> SimpleResolver {
    SimpleResolver::new()
        .with_column("title", "\"title\"")
        .with_column("views", "\"views\"")
        .with_column("published", "\"published\"")
        .with_column("created", "\"created\"")
        .with_column("owner", "\"owner\"")
        .with_join_column(
            "rel.user.name",
            "\"rel_user\".\"name\"",
            Join::new("users", "rel_user").with_on("\"rel_user\".\"id\" = \"posts\".\"rel\""),
        )
        .with_multi_column("tags", "\"tags\"")
        .bind_macro("@now", "2026-01-02 03:04:05.000Z")
        .bind_macro("@request.auth.id", "user123")
        .bind_macro("@request.body.title", "hello")
}

fn compile_with(input: &str, resolver: &mut impl Resolver) -> (String, Vec<Value>, Vec<Join>) {
    let expr = parse(input).unwrap_or_else(|error| panic!("parse {input:?}: {error}"));
    let compiled = expr
        .compile(resolver)
        .unwrap_or_else(|error| panic!("compile {input:?}: {error}"));
    (compiled.sql, compiled.params, compiled.joins)
}

fn compile(input: &str) -> (String, Vec<Value>, Vec<Join>) {
    compile_with(input, &mut fake())
}

fn assert_sql(input: &str, expected_sql: &str, expected_params: Vec<Value>) {
    let (sql, params, _) = compile(input);
    assert_eq!(sql, expected_sql, "SQL mismatch for {input:?}");
    assert_eq!(params, expected_params, "params mismatch for {input:?}");
}

fn error_kind(error: &FilterError) -> &'static str {
    match error {
        FilterError::Empty { .. } => "empty",
        FilterError::UnexpectedEnd { .. } => "end",
        FilterError::UnexpectedToken { .. } => "token",
        FilterError::UnexpectedCharacter { .. } => "character",
        FilterError::Syntax { .. } => "syntax",
        FilterError::InvalidNumber { .. } => "number",
        FilterError::UnterminatedString { .. } => "string",
        FilterError::UnknownModifier { .. } => "modifier",
        FilterError::InvalidMacro { .. } => "macro",
        FilterError::UnresolvedIdentifier { .. } => "identifier",
        FilterError::UnresolvedMacro { .. } => "unresolved-macro",
        FilterError::UnresolvedField { .. } => "unresolved-field",
        FilterError::UnsupportedFunction { .. } => "function",
        FilterError::Unsupported(_) => "unsupported",
        FilterError::NonFilterableField { .. } => "non-filterable-field",
        FilterError::NonFilterableCollection { .. } => "non-filterable-collection",
        FilterError::InvalidOperand { .. } => "operand",
    }
}

fn assert_error(input: &str, expected_kind: &str, expected_offset: usize) {
    let error = match parse(input) {
        Ok(_) => panic!("expected {input:?} to fail"),
        Err(error) => error,
    };
    assert_eq!(
        error_kind(&error),
        expected_kind,
        "kind for {input:?}: {error}"
    );
    assert_eq!(
        error.offset(),
        Some(expected_offset),
        "offset for {input:?}: {error}"
    );
}

#[test]
fn comparisons_and_literals() {
    let cases: &[(&str, &str, &[Value])] = &[
        ("title = 'x'", "\"title\" = ?", &[json!("x")]),
        ("title = \"x\"", "\"title\" = ?", &[json!("x")]),
        ("title != 'x'", "\"title\" IS NOT ?", &[json!("x")]),
        ("views > 10", "\"views\" > ?", &[json!(10)]),
        ("views >= -2.5", "\"views\" >= ?", &[json!(-2.5)]),
        ("views < 0", "\"views\" < ?", &[json!(0)]),
        (
            "views <= 9223372036854775807",
            "\"views\" <= ?",
            &[json!(9_223_372_036_854_775_807i64)],
        ),
        ("views = 007", "\"views\" = ?", &[json!(7)]),
        ("views = -.5", "\"views\" = ?", &[json!(-0.5)]),
        ("published = true", "\"published\" = 1", &[]),
        ("published != false", "\"published\" IS NOT 0", &[]),
        ("title = null", "(\"title\" = '' OR \"title\" IS NULL)", &[]),
        (
            "title != null",
            "(\"title\" IS NOT '' AND \"title\" IS NOT NULL)",
            &[],
        ),
        ("title = ''", "(\"title\" = '' OR \"title\" IS NULL)", &[]),
        (
            "title != ''",
            "(\"title\" IS NOT '' AND \"title\" IS NOT NULL)",
            &[],
        ),
        (
            "title = views",
            "COALESCE(\"title\", '') = COALESCE(\"views\", '')",
            &[],
        ),
        (
            "title != views",
            "COALESCE(\"title\", '') IS NOT COALESCE(\"views\", '')",
            &[],
        ),
        ("1 = 1", "? = ?", &[json!(1), json!(1)]),
    ];

    for (input, expected_sql, expected_params) in cases {
        assert_sql(input, expected_sql, expected_params.to_vec());
    }
}

#[test]
fn precedence_and_parentheses() {
    assert_sql(
        "title = 'a' || views > 1 && published = true",
        "(\"title\" = ? OR (\"views\" > ? AND \"published\" = 1))",
        vec![json!("a"), json!(1)],
    );
    assert_sql(
        "(title = 'a' || views > 1) && published = true",
        "((\"title\" = ? OR \"views\" > ?) AND \"published\" = 1)",
        vec![json!("a"), json!(1)],
    );
    assert_sql("((title = 'a'))", "\"title\" = ?", vec![json!("a")]);
    assert_sql(
        "title = 'a' && (views > 1 || views < 0)",
        "(\"title\" = ? AND (\"views\" > ? OR \"views\" < ?))",
        vec![json!("a"), json!(1), json!(0)],
    );
    assert_sql(
        "title = 'a' && views > 1 && published = true",
        "((\"title\" = ? AND \"views\" > ?) AND \"published\" = 1)",
        vec![json!("a"), json!(1)],
    );
}

#[test]
fn string_literals_and_escapes() {
    assert_sql("title = 'it\\'s'", "\"title\" = ?", vec![json!("it's")]);
    assert_sql("title = \"a\\\"b\"", "\"title\" = ?", vec![json!("a\"b")]);
    assert_sql("title = 'a\\nb'", "\"title\" = ?", vec![json!("a\nb")]);
    assert_sql("title = 'a\\tb'", "\"title\" = ?", vec![json!("a\tb")]);
    assert_sql("title = 'a\\rb'", "\"title\" = ?", vec![json!("a\rb")]);
    assert_sql("title = 'a\\\\b'", "\"title\" = ?", vec![json!("a\\b")]);
    assert_sql("title = 'a\\qb'", "\"title\" = ?", vec![json!("a\\qb")]);
    assert_sql(
        "title = 'a' // trailing comment",
        "\"title\" = ?",
        vec![json!("a")],
    );
    assert_sql(
        "// leading comment\ntitle = 'a' && views = 1",
        "(\"title\" = ? AND \"views\" = ?)",
        vec![json!("a"), json!(1)],
    );
}

#[test]
fn like_operators() {
    assert_sql(
        "title ~ 'lorem'",
        "\"title\" LIKE ? ESCAPE '\\'",
        vec![json!("%lorem%")],
    );
    assert_sql(
        "title !~ 'lorem'",
        "\"title\" NOT LIKE ? ESCAPE '\\'",
        vec![json!("%lorem%")],
    );
    assert_sql(
        "title ~ '50%'",
        "\"title\" LIKE ? ESCAPE '\\'",
        vec![json!("50%")],
    );
    assert_sql(
        "title ~ 'a_b'",
        "\"title\" LIKE ? ESCAPE '\\'",
        vec![json!("%a\\_b%")],
    );
    assert_sql(
        "title ~ views",
        "\"title\" LIKE ('%' || \"views\" || '%') ESCAPE '\\'",
        vec![],
    );
    assert_sql(
        "'lorem' ~ title",
        "? LIKE ('%' || \"title\" || '%') ESCAPE '\\'",
        vec![json!("lorem")],
    );
}

#[test]
fn macros_are_resolved_by_the_caller() {
    assert_sql(
        "@now > created",
        "? > \"created\"",
        vec![json!("2026-01-02 03:04:05.000Z")],
    );
    assert_sql(
        "title = @now",
        "\"title\" = ?",
        vec![json!("2026-01-02 03:04:05.000Z")],
    );
    assert_sql(
        "@request.auth.id = owner",
        "? = \"owner\"",
        vec![json!("user123")],
    );
    assert_sql(
        "@request.body.title:lower = 'HELLO'",
        "LOWER(?) = ?",
        vec![json!("hello"), json!("HELLO")],
    );
    assert_sql(
        "@now:upper = 'X'",
        "UPPER(?) = ?",
        vec![json!("2026-01-02 03:04:05.000Z"), json!("X")],
    );
}

#[test]
fn macros_can_register_joins() {
    let mut resolver = fake().bind_macro_sql(
        "@collection.users.name",
        ResolvedField::expression("\"__collection_users\".\"name\"").with_join(
            Join::new("users", "__collection_users")
                .with_on("\"__collection_users\".\"id\" = \"posts\".\"owner\""),
        ),
    );
    let (sql, params, joins) = compile_with("@collection.users.name = 'x'", &mut resolver);
    assert_eq!(sql, "\"__collection_users\".\"name\" = ?");
    assert_eq!(params, vec![json!("x")]);
    assert_eq!(joins.len(), 1);
    assert_eq!(joins[0].alias, "__collection_users");
}

#[test]
fn collection_alias_and_request_headers_are_parsed() {
    let mut resolver = fake()
        .bind_macro_sql(
            "@collection.users:u.name",
            ResolvedField::expression("\"u\".\"name\"")
                .with_join(Join::new("users", "u").with_on("\"u\".\"id\" = \"posts\".\"owner\"")),
        )
        .bind_macro("@request.headers.x_token", "secret");
    let (sql, params, joins) = compile_with("@collection.users:u.name = 'x'", &mut resolver);
    assert_eq!(sql, "\"u\".\"name\" = ?");
    assert_eq!(params, vec![json!("x")]);
    assert_eq!(joins.len(), 1);

    let (sql, params, _) = compile_with("@request.headers.x_token = 'secret'", &mut resolver);
    assert_eq!(sql, "? = ?");
    assert_eq!(params, vec![json!("secret"), json!("secret")]);
}

#[test]
fn modifiers_produce_sql_functions() {
    assert_sql(
        "title:lower = 'x'",
        "LOWER(\"title\") = ?",
        vec![json!("x")],
    );
    assert_sql(
        "title:upper = 'x'",
        "UPPER(\"title\") = ?",
        vec![json!("x")],
    );
    // PocketBase only applies `:length` to multi-value fields; on a scalar it
    // is ignored and the raw column is compared.
    assert_sql("views:length > 2", "\"views\" > ?", vec![json!(2)]);
    assert_sql(
        "tags:length > 2",
        "json_array_length(\"tags\") > ?",
        vec![json!(2)],
    );
    // `:isset` is likewise ignored on regular fields.
    assert_sql("title:isset = true", "\"title\" = 1", vec![]);
}

#[test]
fn each_and_any_modifiers() {
    // Go's `:each` is "all values match": at least one value must match and
    // no value may violate the comparison (empty arrays compare as `!=` true
    // and `=` false through the NULL-extended row).
    let each_eq = "(EXISTS (SELECT 1 FROM (SELECT 1) AS \"__fb_path\" LEFT JOIN json_each(\"tags\") AS \"__fb_each_0\" ON 1 WHERE \"__fb_each_0\".value = ?) AND NOT EXISTS (SELECT 1 FROM (SELECT 1) AS \"__fb_path\" LEFT JOIN json_each(\"tags\") AS \"__fb_each_0\" ON 1 WHERE NOT (\"__fb_each_0\".value = ?)))";
    assert_sql("tags:each = 'a'", each_eq, vec![json!("a"), json!("a")]);
    let each_like = "(EXISTS (SELECT 1 FROM (SELECT 1) AS \"__fb_path\" LEFT JOIN json_each(\"tags\") AS \"__fb_each_0\" ON 1 WHERE \"__fb_each_0\".value LIKE ? ESCAPE '\\') AND NOT EXISTS (SELECT 1 FROM (SELECT 1) AS \"__fb_path\" LEFT JOIN json_each(\"tags\") AS \"__fb_each_0\" ON 1 WHERE NOT (\"__fb_each_0\".value LIKE ? ESCAPE '\\')))";
    assert_sql(
        "tags:each ~ 'a'",
        each_like,
        vec![json!("%a%"), json!("%a%")],
    );
    assert_sql(
        "tags ?= 'a'",
        "EXISTS (SELECT 1 FROM json_each(\"tags\") AS \"__fb_any_0\" WHERE \"__fb_any_0\".value = ?)",
        vec![json!("a")],
    );
    assert_sql(
        "tags ?!= 'a'",
        "EXISTS (SELECT 1 FROM json_each(\"tags\") AS \"__fb_any_0\" WHERE \"__fb_any_0\".value IS NOT ?)",
        vec![json!("a")],
    );
    assert_sql(
        "tags ?~ 'a'",
        "EXISTS (SELECT 1 FROM json_each(\"tags\") AS \"__fb_any_0\" WHERE \"__fb_any_0\".value LIKE ? ESCAPE '\\')",
        vec![json!("%a%")],
    );
    assert_sql(
        "tags ?> 2",
        "EXISTS (SELECT 1 FROM json_each(\"tags\") AS \"__fb_any_0\" WHERE \"__fb_any_0\".value > ?)",
        vec![json!(2)],
    );
    assert_sql(
        "tags ?<= 2",
        "EXISTS (SELECT 1 FROM json_each(\"tags\") AS \"__fb_any_0\" WHERE \"__fb_any_0\".value <= ?)",
        vec![json!(2)],
    );
    // `?` on a scalar field behaves like the plain operator.
    assert_sql("title ?= 'a'", "\"title\" = ?", vec![json!("a")]);
}

#[test]
fn every_time_macro_parses() {
    let names = [
        "@now",
        "@yesterday",
        "@tomorrow",
        "@second",
        "@minute",
        "@hour",
        "@day",
        "@month",
        "@weekday",
        "@year",
        "@todayStart",
        "@todayEnd",
        "@monthStart",
        "@monthEnd",
        "@yearStart",
        "@yearEnd",
    ];
    for name in names {
        let input = format!("{name} > created");
        let expr = parse(&input).unwrap_or_else(|error| panic!("parse {input:?}: {error}"));
        assert!(
            expr.as_sql().starts_with(name),
            "unexpected display for {input:?}: {}",
            expr.as_sql()
        );
    }
}

#[test]
fn missing_request_values_bind_to_null() {
    let mut resolver = fake().bind_macro("@request.body.missing", Value::Null);
    let (sql, params, _) = compile_with("@request.body.missing = null", &mut resolver);
    assert_eq!(sql, "'' = ''");
    assert!(params.is_empty());

    let mut resolver = fake().bind_macro("@request.body.missing", Value::Null);
    let (sql, params, _) = compile_with("@request.body.missing:isset = true", &mut resolver);
    assert_eq!(sql, "(NULL IS NOT NULL) = 1");
    assert!(params.is_empty());
}

#[test]
fn excerpt_modifier() {
    assert_sql(
        "title:excerpt(3) = 'abc'",
        "CASE WHEN LENGTH(\"title\") > ? THEN SUBSTR(\"title\", 1, ?) ELSE \"title\" END = ?",
        vec![json!(3), json!(3), json!("abc")],
    );
    assert_sql(
        "title:excerpt(3, '...') = 'abc'",
        "CASE WHEN LENGTH(\"title\") > ? THEN SUBSTR(\"title\", 1, ?) || ? ELSE \"title\" END = ?",
        vec![json!(3), json!(3), json!("..."), json!("abc")],
    );
    assert_sql(
        "title:excerpt(3, true) = 'abc'",
        "CASE WHEN LENGTH(\"title\") > ? THEN SUBSTR(\"title\", 1, ?) || ? ELSE \"title\" END = ?",
        vec![json!(3), json!(3), json!("\u{2026}"), json!("abc")],
    );
}

#[test]
fn join_columns_are_collected_and_deduplicated() {
    let (sql, params, joins) = compile("rel.user.name = 'x'");
    assert_eq!(sql, "\"rel_user\".\"name\" = ?");
    assert_eq!(params, vec![json!("x")]);
    assert_eq!(joins.len(), 1);
    assert_eq!(joins[0].table, "users");
    assert_eq!(joins[0].alias, "rel_user");

    let (_, _, joins) = compile("rel.user.name = 'a' || rel.user.name = 'b'");
    assert_eq!(joins.len(), 1);
}

#[test]
fn null_fallback_can_be_disabled_for_json_fields() {
    let field = ResolvedField::expression("json_extract(\"data\", '$')")
        .with_null_fallback(NullFallback::Disabled);
    let mut resolver = fake().with_resolved("data", field);
    let (sql, params, _) = compile_with("data = 'x'", &mut resolver);
    assert_eq!(sql, "json_extract(\"data\", '$') IS ?");
    assert_eq!(params, vec![json!("x")]);
}

#[test]
fn expression_composition_keeps_params_ordered() {
    let parsed = parse("title = 'x' && views > 1").expect("parse");
    let combined = Expr::raw("a = 1").and(parsed);
    assert_eq!(
        combined.as_sql(),
        "(a = 1) AND ((\"title\" = 'x' AND \"views\" > 1))"
    );
    let mut resolver = fake();
    let (sql, params) = combined.to_sql(&mut resolver).expect("render");
    assert_eq!(sql, "(a = 1) AND ((\"title\" = ? AND \"views\" > ?))");
    assert_eq!(params, vec![json!("x"), json!(1)]);

    let or_combined = Expr::raw("a = 1")
        .or(parse("title = 'x'").expect("parse"))
        .or(Expr::raw("b = 2"));
    let (sql, params) = or_combined.to_sql(&mut fake()).expect("render or");
    assert_eq!(sql, "((a = 1) OR (\"title\" = ?)) OR (b = 2)");
    assert_eq!(params, vec![json!("x")]);
}

#[test]
fn display_sql_and_serde_round_trip() {
    let expr = parse("rel.user.name = 'x' && views > 1").expect("parse");
    assert_eq!(expr.as_sql(), "(\"rel.user.name\" = 'x' AND \"views\" > 1)");
    assert!(!expr.is_empty());

    let encoded = serde_json::to_string(&expr).expect("serialize");
    let decoded: Expr = serde_json::from_str(&encoded).expect("deserialize");
    assert_eq!(decoded, expr);
    let mut resolver = fake();
    assert_eq!(
        decoded.to_sql(&mut resolver).expect("render decoded"),
        (
            "(\"rel_user\".\"name\" = ? AND \"views\" > ?)".to_string(),
            vec![json!("x"), json!(1)]
        )
    );
}

#[test]
fn strict_resolver_reports_offsets() {
    let mut resolver = SimpleResolver::strict().with_column("top", "\"top\"");
    let expr = parse("top = 1 && unknown = 2").expect("parse");
    let error = expr.compile(&mut resolver).expect_err("unknown field");
    assert_eq!(error_kind(&error), "operand");
    assert_eq!(error.offset(), None, "{error}");
}

#[test]
fn unbound_macro_is_reported_at_its_offset() {
    let mut resolver = SimpleResolver::new();
    let expr = parse("title = 'x' && @now > created").expect("parse");
    let error = expr.compile(&mut resolver).expect_err("unbound macro");
    assert_eq!(error_kind(&error), "operand");
    assert_eq!(error.offset(), None, "{error}");
}

#[test]
fn changed_modifier_is_delegated_to_the_resolver() {
    let mut resolver = fake().bind_macro("@request.body.title:changed", "old");
    let (sql, params, _) = compile_with("@request.body.title:changed = 'new'", &mut resolver);
    assert_eq!(sql, "? = ?");
    assert_eq!(params, vec![json!("old"), json!("new")]);

    // Go's field resolver ignores `:changed` on regular fields.
    assert_sql("title:changed = 'new'", "\"title\" = ?", vec![json!("new")]);
}

#[test]
fn function_calls_are_rendered_locally_or_forwarded() {
    struct FunctionResolver {
        inner: SimpleResolver,
    }

    impl Resolver for FunctionResolver {
        fn resolve(&mut self, identifier: &str) -> Result<ResolvedField, FilterError> {
            self.inner.resolve(identifier)
        }

        fn resolve_function(
            &mut self,
            name: &str,
            args: &[ResolvedField],
        ) -> Result<ResolvedField, FilterError> {
            if name != "strftime" {
                return Err(FilterError::UnsupportedFunction {
                    name: name.to_string(),
                });
            }
            let arguments = args
                .iter()
                .map(ResolvedField::sql)
                .collect::<Vec<_>>()
                .join(", ");
            Ok(ResolvedField::expression(format!("strftime({arguments})")))
        }
    }

    // `strftime` is rendered by the DSL itself (PocketBase's token function),
    // not forwarded to the resolver.
    let mut resolver = FunctionResolver { inner: fake() };
    let (sql, params, _) = compile_with("strftime('%Y', created) = '2026'", &mut resolver);
    assert_eq!(sql, "strftime(?,\"created\") = ?");
    assert_eq!(params, vec![json!("%Y"), json!("2026")]);

    let (sql, params, _) = compile_with("geoDistance(1,2,3,4) < 100", &mut resolver);
    assert!(
        sql.starts_with("(6371 * acos(min(1, max(-1, cos(radians(?))"),
        "{sql}"
    );
    assert_eq!(
        params,
        vec![
            json!(2),
            json!(4),
            json!(3),
            json!(1),
            json!(2),
            json!(4),
            json!(100)
        ]
    );

    let mut resolver = fake();
    let expr = parse("unknown_fn(1) = 2").expect("parse");
    let error = expr.compile(&mut resolver).expect_err("unknown function");
    assert_eq!(error_kind(&error), "function");
}

#[test]
fn invalid_syntax_reports_offsets() {
    let cases: &[(&str, &str, usize)] = &[
        ("", "empty", 0),
        ("   ", "empty", 0),
        ("// only a comment", "empty", 0),
        ("()", "empty", 1),
        ("(title = 'x'", "syntax", 12),
        ("title = 'x')", "token", 11),
        ("title = 'x' views = 1", "token", 12),
        ("title = 'x' &&", "end", 14),
        ("title =", "end", 7),
        ("title", "end", 5),
        ("&& title = 'x'", "token", 0),
        ("title = 'x' && ||", "token", 15),
        ("title = 'x' (views = 1)", "token", 12),
        ("title = 'x' %", "character", 12),
        ("title @ 'x'", "syntax", 6),
        ("/x", "syntax", 0),
        ("views = 1.", "number", 8),
        ("views = -", "number", 8),
        ("title = 'unterminated", "string", 8),
        ("title:foo = 1", "modifier", 6),
        ("@collection.users.name:foo = 1", "modifier", 23),
        ("title:excerpt = 'x'", "syntax", 6),
        ("title:excerpt(0) = 'x'", "syntax", 14),
        ("title:excerpt(3, 4) = 'x'", "syntax", 17),
        ("title = 'x' && &", "syntax", 15),
    ];

    for (input, kind, offset) in cases {
        assert_error(input, kind, *offset);
    }
}

#[test]
fn malformed_input_never_panics() {
    let inputs = [
        "()",
        "((((((((((((((((((",
        "@",
        "@collection",
        "@collection.",
        "@request.",
        "'",
        "\"",
        "\\",
        "title = 'x' && && views = 1",
        "title:",
        "title:lower:upper = 1",
        "a..b = 1",
        "a.b:c.d = 1",
        "title = 1 2 3",
        "????",
        "!!!!",
        ">>><<<",
        "title ~ ~ views",
        "strftime('%Y', created",
        "strftime(,)",
        "title:excerpt(,)",
        "title:excerpt(3,)",
    ];
    for input in inputs {
        let _ = parse(input);
    }
}

#[test]
fn keyword_identifiers_still_win_when_registered() {
    let mut resolver = SimpleResolver::strict().with_column("true", "\"flag\"");
    let expr = parse("true = false").expect("parse");
    let (sql, params) = expr.to_sql(&mut resolver).expect("render keyword fields");
    assert_eq!(sql, "\"flag\" = 0");
    assert!(params.is_empty());
}

#[test]
fn long_chains_render_iteratively_without_panicking() {
    let input = std::iter::repeat_n("title = 'x'", 300)
        .collect::<Vec<_>>()
        .join(" && ");
    let expr = parse(&input).expect("parse long chain");
    let mut resolver = fake();
    let (sql, params) = expr.to_sql(&mut resolver).expect("render long chain");
    assert_eq!(params.len(), 300);
    assert!(sql.starts_with("((("));
    assert!(sql.ends_with("\"title\" = ?)"));

    let over_limit = std::iter::repeat_n("title = 'x'", 1_001)
        .collect::<Vec<_>>()
        .join(" && ");
    let error = parse(&over_limit).expect_err("over limit");
    assert_eq!(error_kind(&error), "syntax");
}

#[test]
fn empty_and_missing_inputs() {
    assert!(matches!(parse(""), Err(FilterError::Empty { offset: 0 })));
    assert_eq!(parse("").unwrap_err().offset(), Some(0));
    assert!(Expr::raw("").is_empty());
}
