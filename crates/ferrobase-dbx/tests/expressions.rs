use ferrobase_dbx::{
    And, DbxError, Expression, HashExp, NewExp, Or, Params, between, exists, is_in,
    json_each_exists, like, not, not_between, not_exists, not_in, not_like, params,
    quote_identifier, quote_simple_column_name, quote_simple_table_name,
};
use serde_json::{Value, json};

fn p(pairs: &[(&str, Value)]) -> Params {
    params(pairs.iter().map(|(key, value)| (*key, value.clone())))
}

#[test]
fn json_each_exists_binds_the_searched_value() {
    let sql = json_each_exists("comments", "refs", json!("p1"))
        .to_sql()
        .expect("json_each expression");
    assert_eq!(
        sql.sql,
        r#"EXISTS (SELECT 1 FROM json_each("comments"."refs") WHERE value = ?1)"#
    );
    assert_eq!(sql.params, vec![json!("p1")]);
}

#[test]
fn named_placeholder_binds_value() {
    let expr = NewExp::new("name = {:name}", p(&[("name", json!("Ada"))]));
    let sql = expr.to_sql().unwrap();
    assert_eq!(sql.sql, "name = ?1");
    assert_eq!(sql.params, vec![json!("Ada")]);
}

#[test]
fn repeated_placeholder_reuses_one_bind() {
    let expr = NewExp::new(
        "first = {:value} OR second = {:value}",
        p(&[("value", json!(7))]),
    );
    let sql = expr.to_sql().unwrap();
    assert_eq!(sql.sql, "first = ?1 OR second = ?1");
    assert_eq!(sql.params, vec![json!(7)]);
}

#[test]
fn anonymous_and_null_values_are_bound() {
    let expr = NewExp::new(
        "a = {:a} AND b = {:b} AND c = {:c}",
        p(&[
            ("a", Value::Null),
            ("b", json!(true)),
            ("c", json!({"nested": 1})),
        ]),
    );
    let sql = expr.to_sql().unwrap();
    assert_eq!(sql.sql, "a = ?1 AND b = ?2 AND c = ?3");
    assert_eq!(
        sql.params,
        vec![Value::Null, json!(true), json!({"nested": 1})]
    );
}

#[test]
fn missing_parameter_is_an_error() {
    let expr = NewExp::new("name = {:name}", Params::new());
    assert_eq!(
        expr.to_sql().unwrap_err(),
        DbxError::MissingParam("name".into())
    );
}

#[test]
fn malformed_placeholders_are_errors() {
    assert_eq!(
        NewExp::new("name = {:name", Params::new())
            .to_sql()
            .unwrap_err(),
        DbxError::UnterminatedPlaceholder
    );
    assert_eq!(
        NewExp::new("name = {:}", Params::new())
            .to_sql()
            .unwrap_err(),
        DbxError::EmptyParamName
    );
}

#[test]
fn hash_exp_renders_equality_and_null() {
    let expr = HashExp::new(p(&[("a", json!(1)), ("b", Value::Null)]));
    let sql = expr.to_sql().unwrap();
    assert_eq!(sql.sql, r#""a" = ?1 AND "b" IS NULL"#);
    assert_eq!(sql.params, vec![json!(1)]);
}

#[test]
fn empty_hash_exp_is_always_true() {
    assert_eq!(HashExp::default().to_sql().unwrap().sql, "1=1");
}

#[test]
fn and_or_not_compose_and_number_across_children() {
    let name = NewExp::new("name = {:name}", p(&[("name", json!("Ada"))]));
    let ids = is_in("id", vec![json!("a"), json!("b")]);

    let and = And::new(vec![Box::new(name), Box::new(ids)]);
    let sql = and.to_sql().unwrap();
    assert_eq!(sql.sql, r#"(name = ?1 AND "id" IN (?2, ?3))"#);
    assert_eq!(sql.params, vec![json!("Ada"), json!("a"), json!("b")]);

    let or = Or::new(vec![
        Box::new(NewExp::new("a = {:a}", p(&[("a", json!(1))]))),
        Box::new(NewExp::new("b = {:b}", p(&[("b", json!(2))]))),
    ]);
    assert_eq!(or.to_sql().unwrap().sql, "(a = ?1 OR b = ?2)");

    let negated = not(Box::new(NewExp::new("x = {:x}", p(&[("x", json!(1))]))));
    assert_eq!(negated.to_sql().unwrap().sql, "NOT (x = ?1)");
}

#[test]
fn empty_boolean_expressions_have_fixed_truth_values() {
    assert_eq!(And::default().to_sql().unwrap().sql, "1=1");
    assert_eq!(Or::default().to_sql().unwrap().sql, "1=0");
}

#[test]
fn in_like_between_exists() {
    assert_eq!(
        is_in("id", vec![json!(1), json!(2)]).to_sql().unwrap().sql,
        r#""id" IN (?1, ?2)"#
    );
    assert_eq!(
        not_in("id", vec![json!(1)]).to_sql().unwrap().sql,
        r#""id" NOT IN (?1)"#
    );
    assert_eq!(is_in("id", vec![]).to_sql().unwrap().sql, "1=0");
    assert_eq!(not_in("id", vec![]).to_sql().unwrap().sql, "1=1");
    assert_eq!(
        like("name", "%Ada%").to_sql().unwrap().sql,
        r#""name" LIKE ?1"#
    );
    assert_eq!(
        not_like("name", "%Ada%").to_sql().unwrap().sql,
        r#""name" NOT LIKE ?1"#
    );
    assert_eq!(
        between("n", 1, 5).to_sql().unwrap().sql,
        r#""n" BETWEEN ?1 AND ?2"#
    );
    assert_eq!(
        not_between("n", 1, 5).to_sql().unwrap().sql,
        r#""n" NOT BETWEEN ?1 AND ?2"#
    );
    assert_eq!(
        exists("SELECT 1").to_sql().unwrap().sql,
        "EXISTS (SELECT 1)"
    );
    assert_eq!(
        not_exists("SELECT 1").to_sql().unwrap().sql,
        "NOT EXISTS (SELECT 1)"
    );
}

#[test]
fn identifiers_are_quoted() {
    assert_eq!(quote_identifier("plain"), r#""plain""#);
    assert_eq!(quote_identifier(r#"a"b"#), r#""a""b""#);
    assert_eq!(quote_simple_table_name("posts"), r#""posts""#);
    assert_eq!(quote_simple_column_name("user id"), r#""user id""#);
}
