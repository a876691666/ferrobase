//! Acceptance tests for the Go `text/template` subset.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use ferrobase_template::{
    Func, FuncMap, MAX_PARSE_DEPTH, TemplateError, TemplateKind, TemplateRegistry, Value, func,
};

fn render(source: &str, data: Value) -> String {
    let registry = TemplateRegistry::new();
    registry
        .load_string(source)
        .render(&data)
        .unwrap_or_else(|error| panic!("render {source:?}: {error}"))
}

fn render_error(source: &str, data: Value) -> TemplateError {
    let registry = TemplateRegistry::new();
    registry
        .load_string(source)
        .render(&data)
        .expect_err("expected render to fail")
}

fn map(entries: &[(&str, Value)]) -> Value {
    Value::Map(
        entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect::<BTreeMap<_, _>>(),
    )
}

fn list(values: Vec<Value>) -> Value {
    Value::List(values)
}

#[test]
fn renders_literals() {
    assert_eq!(render("{{42}}", Value::Null), "42");
    assert_eq!(render("{{-3}}", Value::Null), "-3");
    assert_eq!(render("{{3.5}}", Value::Null), "3.5");
    assert_eq!(render("{{true}}", Value::Null), "true");
    assert_eq!(render("{{false}}", Value::Null), "false");
    assert_eq!(render("{{'A'}}", Value::Null), "65");
    assert_eq!(render(r#"{{"a\nb"}}"#, Value::Null), "a\nb");
    assert_eq!(render("{{`a\nb`}}", Value::Null), "a\nb");
    assert_eq!(render(r#"{{printf "%v" nil}}"#, Value::Null), "<nil>");
    assert_eq!(render("plain text", Value::Null), "plain text");

    let error = render_error("{{nil}}", Value::Null);
    assert!(matches!(error, TemplateError::Render { .. }));
}

#[test]
fn renders_fields() {
    let data = map(&[
        ("Name", Value::Str("Ada".into())),
        (
            "User",
            map(&[
                ("Name", Value::Str("Grace".into())),
                ("Age", Value::Int(37)),
            ]),
        ),
    ]);
    assert_eq!(render("{{.Name}}", data.clone()), "Ada");
    assert_eq!(render("{{.User.Name}}", data.clone()), "Grace");
    assert_eq!(render("{{.User.Age}}", data), "37");
}

#[test]
fn renders_if_else_if_else() {
    let truthy = map(&[("A", Value::Bool(true)), ("B", Value::Bool(false))]);
    let falsy = map(&[("A", Value::Bool(false)), ("B", Value::Bool(true))]);
    let source = "{{if .A}}a{{else if .B}}b{{else}}c{{end}}";
    assert_eq!(render(source, truthy), "a");
    assert_eq!(render(source, falsy), "b");
    assert_eq!(
        render(
            source,
            map(&[("A", Value::Bool(false)), ("B", Value::Bool(false))])
        ),
        "c"
    );

    assert_eq!(render("{{if 0}}x{{else}}y{{end}}", Value::Null), "y");
    assert_eq!(render("{{if \"\"}}x{{else}}y{{end}}", Value::Null), "y");
    assert_eq!(
        render(
            "{{if .Items}}x{{else}}y{{end}}",
            map(&[("Items", list(vec![Value::Int(1)]))])
        ),
        "x"
    );
}

#[test]
fn renders_range_over_lists_maps_and_integers() {
    let data = map(&[
        ("Items", list(vec![Value::Int(1), Value::Int(2)])),
        ("Map", map(&[("b", Value::Int(2)), ("a", Value::Int(1))])),
    ]);
    assert_eq!(
        render("{{range .Items}}[{{.}}]{{end}}", data.clone()),
        "[1][2]"
    );
    assert_eq!(
        render(
            "{{range $i, $v := .Items}}{{$i}}={{$v}};{{end}}",
            data.clone()
        ),
        "0=1;1=2;"
    );
    assert_eq!(
        render("{{range $v := .Items}}{{$v}},{{end}}", data.clone()),
        "1,2,"
    );
    assert_eq!(
        render("{{range $k, $v := .Map}}{{$k}}:{{$v}};{{end}}", data),
        "a:1;b:2;"
    );
    assert_eq!(render("{{range 3}}{{.}}{{end}}", Value::Null), "012");
}

#[test]
fn renders_range_else() {
    let data = map(&[("Empty", list(vec![])), ("Nil", Value::Null)]);
    assert_eq!(render("{{range .Empty}}x{{else}}none{{end}}", data), "none");
}

#[test]
fn renders_with() {
    let data = map(&[("User", map(&[("Name", Value::Str("Ada".into()))]))]);
    assert_eq!(
        render("{{with .User}}{{.Name}}{{else}}none{{end}}", data.clone()),
        "Ada"
    );
    assert_eq!(
        render("{{with $u := .User}}{{$u.Name}}{{end}}", data),
        "Ada"
    );
    assert_eq!(
        render(
            "{{with .Empty}}{{.}}{{else}}none{{end}}",
            map(&[("Empty", Value::Null)])
        ),
        "none"
    );
}

#[test]
fn renders_variables_and_assignments() {
    assert_eq!(
        render(
            "{{$x := .Name}}{{$x}}",
            map(&[("Name", Value::Str("Ada".into()))])
        ),
        "Ada"
    );
    assert_eq!(render("{{$x := 1}}{{$x = 2}}{{$x}}", Value::Null), "2");
    assert_eq!(
        render("{{if true}}{{$x := 2}}{{$x}}{{end}}", Value::Null),
        "2"
    );

    let error = render_error("{{$x}}", Value::Null);
    assert!(matches!(error, TemplateError::Render { .. }));
}

#[test]
fn renders_pipelines() {
    assert_eq!(
        render(
            "{{.Name | printf \"%s!\"}}",
            map(&[("Name", Value::Str("Ada".into()))])
        ),
        "Ada!"
    );
    assert_eq!(
        render(
            "{{.Name | html}}",
            map(&[("Name", Value::Str("a<b".into()))])
        ),
        "a&lt;b"
    );
    assert_eq!(
        render(
            "{{printf \"%s \" .First | printf \"%s%s\" .Last}}",
            map(&[
                ("First", Value::Str("Ada".into())),
                ("Last", Value::Str("Lovelace".into())),
            ])
        ),
        "LovelaceAda "
    );
}

#[test]
fn renders_printf_verbs() {
    let data = map(&[
        ("Name", Value::Str("Ada".into())),
        ("Count", Value::Int(7)),
        ("Ratio", Value::Float(0.5)),
        ("Enabled", Value::Bool(true)),
    ]);
    assert_eq!(render("{{printf \"%s\" .Name}}", data.clone()), "Ada");
    assert_eq!(render("{{printf \"%d\" .Count}}", data.clone()), "7");
    assert_eq!(render("{{printf \"%v\" .Count}}", data.clone()), "7");
    assert_eq!(render("{{printf \"%q\" .Name}}", data.clone()), "\"Ada\"");
    assert_eq!(render("{{printf \"%t\" .Enabled}}", data.clone()), "true");
    assert_eq!(render("{{printf \"%f\" .Ratio}}", data.clone()), "0.500000");
    assert_eq!(
        render("{{printf \"%08d\" .Count}}", data.clone()),
        "00000007"
    );
    assert_eq!(render("{{printf \"%5s\" .Name}}", data), "  Ada");
}

#[test]
fn trims_and_ignores_comments() {
    assert_eq!(
        render(
            "a \n {{- .X -}} \n b",
            map(&[("X", Value::Str("X".into()))])
        ),
        "aXb"
    );
    assert_eq!(render("a{{/* comment */}}b", Value::Null), "ab");
    assert_eq!(render("a {{- /* comment */ -}} b", Value::Null), "ab");
}

#[test]
fn renders_definitions_and_blocks() {
    assert_eq!(
        render(
            "{{define \"greeting\"}}Hello {{.}}{{end}}{{template \"greeting\" .Name}}",
            map(&[("Name", Value::Str("Ada".into()))])
        ),
        "Hello Ada"
    );
    assert_eq!(
        render(
            "{{block \"body\" .}}Hi {{.Name}}{{end}}",
            map(&[("Name", Value::Str("Ada".into()))])
        ),
        "Hi Ada"
    );
    assert_eq!(
        render(
            "{{define \"x\"}}[{{.}}]{{end}}{{template \"x\"}}",
            Value::Null
        ),
        "[<no value>]"
    );
}

#[test]
fn rejects_duplicate_definitions_in_one_source() {
    let error = render_error(
        "{{define \"x\"}}a{{end}}{{define \"x\"}}b{{end}}",
        Value::Null,
    );
    assert!(matches!(error, TemplateError::Parse { .. }));
    // An empty definition may be replaced, matching Go.
    assert_eq!(
        render(
            "{{define \"x\"}}{{end}}{{define \"x\"}}b{{end}}{{template \"x\"}}",
            Value::Null
        ),
        "b"
    );
}

#[test]
fn printf_matches_go_slice_and_extra_argument_behavior() {
    let data = map(&[("Items", list(vec![Value::Int(1), Value::Int(2)]))]);
    assert_eq!(
        render("{{printf \"%s\" .Items}}", data.clone()),
        "[%!s(int=1) %!s(int=2)]"
    );
    assert_eq!(render("{{printf \"%d\" .Items}}", data), "[1 2]");
    assert_eq!(render("{{printf \"%q\" 1}}", Value::Null), "'\\x01'");
    assert_eq!(
        render("{{printf \"%d\" 1 2}}", Value::Null),
        "1%!(EXTRA int=2)"
    );
    assert_eq!(
        render("{{printf \"x\" nil}}", Value::Null),
        "x%!(EXTRA <nil>)"
    );
}

#[test]
fn rejects_invalid_block_and_range_shapes() {
    let error = render_error("{{block \"x\"}}a{{end}}", Value::Null);
    assert!(matches!(error, TemplateError::Parse { .. }));
    let error = render_error("{{range $i, $v := 3}}{{$i}}{{end}}", Value::Null);
    assert!(matches!(error, TemplateError::Render { .. }));
}

#[test]
fn reports_missing_map_keys_as_errors() {
    let data = map(&[("User", map(&[("Name", Value::Str("Ada".into()))]))]);
    let error = render_error("{{.Missing}}", data.clone());
    assert!(matches!(
        error,
        TemplateError::MissingKey { ref key, .. } if key == "Missing"
    ));
    let error = render_error("{{.User.Missing}}", data);
    assert!(matches!(
        error,
        TemplateError::MissingKey { ref key, .. } if key == "Missing"
    ));
}

#[test]
fn defers_parse_errors_until_render() {
    let registry = TemplateRegistry::new();
    let renderer = registry.load_string("{{if}}");
    assert!(renderer.has_deferred_error());
    let error = renderer.render(&Value::Null).unwrap_err();
    assert!(matches!(error, TemplateError::Parse { .. }));
}

#[test]
fn reports_unknown_functions_and_templates_at_render() {
    let registry = TemplateRegistry::new();
    let unknown_function = registry.load_string("{{no_such_function}}");
    assert!(matches!(
        unknown_function.render(&Value::Null),
        Err(TemplateError::UnknownFunction { .. })
    ));
    let unknown_template = registry.load_string("{{template \"missing\"}}");
    assert!(matches!(
        unknown_template.render(&Value::Null),
        Err(TemplateError::TemplateNotFound { .. })
    ));
}

#[test]
fn function_replacement_affects_reloaded_templates() {
    let registry = TemplateRegistry::new();
    let upper: Func = func(|args: &[Value]| {
        let text = args
            .first()
            .and_then(Value::as_str)
            .ok_or_else(|| TemplateError::message("upper: expected a string"))?;
        Ok(Value::Str(text.to_uppercase()))
    });
    registry.add_funcs(FuncMap::from([("transform".to_owned(), upper)]));
    let renderer = registry.load_string("{{transform .Name}}");
    let data = map(&[("Name", Value::Str("ada".into()))]);
    assert_eq!(renderer.render(&data).unwrap(), "ADA");

    let lower: Func = func(|args: &[Value]| {
        let text = args
            .first()
            .and_then(Value::as_str)
            .ok_or_else(|| TemplateError::message("lower: expected a string"))?;
        Ok(Value::Str(text.to_lowercase()))
    });
    registry.add_funcs(FuncMap::from([("transform".to_owned(), lower)]));
    let renderer = registry.load_string("{{transform .Name}}");
    assert_eq!(renderer.render(&data).unwrap(), "ada");
}

#[test]
fn caches_renderers_by_source() {
    let registry = TemplateRegistry::new();
    let first = registry.load_string("hello {{.Name}}");
    let second = registry.load_string("hello {{.Name}}");
    assert!(first.ptr_eq(&second));
    assert_eq!(first.id(), second.id());
    assert_eq!(first.source_key(), second.source_key());

    let other = registry.load_string("different");
    assert!(!first.ptr_eq(&other));

    registry.add_funcs(FuncMap::new());
    let after_invalidation = registry.load_string("hello {{.Name}}");
    assert!(!first.ptr_eq(&after_invalidation));
}

#[test]
fn renders_builtin_functions() {
    let data = map(&[
        ("Items", list(vec![Value::Int(10), Value::Int(20)])),
        ("Map", map(&[("a", Value::Int(1)), ("b", Value::Int(2))])),
    ]);
    assert_eq!(render("{{and 1 2}}", Value::Null), "2");
    assert_eq!(render("{{or 0 2}}", Value::Null), "2");
    assert_eq!(render("{{not 0}}", Value::Null), "true");
    assert_eq!(render("{{eq 1 1}}", Value::Null), "true");
    assert_eq!(render("{{ne 1 2}}", Value::Null), "true");
    assert_eq!(render("{{lt 1 2}}", Value::Null), "true");
    assert_eq!(render("{{le 2 2}}", Value::Null), "true");
    assert_eq!(render("{{gt 2 1}}", Value::Null), "true");
    assert_eq!(render("{{ge 2 2}}", Value::Null), "true");
    assert_eq!(render("{{len .Items}}", data.clone()), "2");
    assert_eq!(render("{{len .Map}}", data.clone()), "2");
    assert_eq!(render("{{index .Items 1}}", data.clone()), "20");
    assert_eq!(render("{{index .Map \"b\"}}", data.clone()), "2");
    assert_eq!(render("{{slice .Items 1 2}}", data.clone()), "[20]");
    assert_eq!(render("{{slice \"hello\" 1 3}}", Value::Null), "el");
    assert_eq!(render("{{slice \"hello\" 1 3 4}}", Value::Null), "el");
    assert_eq!(render("{{print 1 2}}", Value::Null), "1 2");
    assert_eq!(render("{{print \"a\" 2}}", Value::Null), "a2");
    assert_eq!(render("{{println \"a\" 2}}", Value::Null), "a 2\n");
    assert_eq!(render("{{html \"<b>\"}}", Value::Null), "&lt;b&gt;");
    assert_eq!(render("{{js \"<\"}}", Value::Null), "\\u003C");
    assert_eq!(render("{{urlquery \"a b\"}}", Value::Null), "a+b");
    assert_eq!(render("{{call \"len\" .Items}}", data.clone()), "2");
    assert_eq!(render("{{raw \"<b>\"}}", Value::Null), "<b>");
}

#[test]
fn enforces_output_cap_and_render_budget() {
    let error = render_error("{{printf \"%09000000d\" 1}}", Value::Null);
    assert!(matches!(error, TemplateError::Limit { .. }));

    let error = render_error("{{range 1000001}}{{end}}", Value::Null);
    assert!(matches!(error, TemplateError::Limit { .. }));
}

#[test]
fn enforces_template_recursion_depth() {
    let error = render_error(
        "{{define \"loop\"}}{{template \"loop\"}}{{end}}{{template \"loop\"}}",
        Value::Null,
    );
    assert!(matches!(error, TemplateError::Limit { .. }));
}

#[test]
fn enforces_parse_depth() {
    let mut source = String::new();
    for _ in 0..=MAX_PARSE_DEPTH {
        source.push_str("{{if .}}");
    }
    source.push('x');
    for _ in 0..=MAX_PARSE_DEPTH {
        source.push_str("{{end}}");
    }
    let registry = TemplateRegistry::new();
    let error = registry
        .load_string(&source)
        .render(&Value::Null)
        .unwrap_err();
    assert!(matches!(error, TemplateError::Limit { .. }));
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_directory() -> PathBuf {
    let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "ferrobase-template-test-{}-{id}",
        std::process::id()
    ));
    fs::create_dir_all(&path).unwrap();
    path
}

#[test]
fn loads_files_and_shares_definitions() {
    let directory = temp_directory();
    let main = directory.join("main.html");
    let partial = directory.join("partial.html");
    fs::write(&main, "{{template \"partial.html\" .}} {{.Name}}").unwrap();
    fs::write(&partial, "Hi {{.Name}}").unwrap();

    let registry = TemplateRegistry::new();
    let renderer = registry.load_files(&[main.clone(), partial.clone()]);
    assert_eq!(
        renderer
            .render(&map(&[("Name", Value::Str("Ada".into()))]))
            .unwrap(),
        "Hi Ada Ada"
    );
    assert!(renderer.template_names().any(|name| name == "partial.html"));

    let cached = registry.load_files(&[main, partial]);
    assert!(renderer.ptr_eq(&cached));

    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn loads_filesystem_globs() {
    let directory = temp_directory();
    fs::create_dir_all(directory.join("partials")).unwrap();
    fs::write(directory.join("main.html"), "{{template \"card.html\" .}}").unwrap();
    fs::write(
        directory.join("partials").join("card.html"),
        "Card: {{.Name}}",
    )
    .unwrap();

    let registry = TemplateRegistry::new();
    let renderer = registry.load_fs(&directory, &["**/*.html"]);
    assert_eq!(
        renderer
            .render(&map(&[("Name", Value::Str("Ada".into()))]))
            .unwrap(),
        "Card: Ada"
    );

    let cached = registry.load_fs(&directory, &["**/*.html"]);
    assert!(renderer.ptr_eq(&cached));

    let missing = registry.load_fs(&directory, &["*.txt"]);
    assert!(missing.has_deferred_error());
    assert!(matches!(
        missing.render(&Value::Null),
        Err(TemplateError::Load { .. })
    ));

    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn html_kind_escapes_actions_but_not_safe_html() {
    let registry = TemplateRegistry::new();
    let renderer = registry.load_string_with_kind("{{.Name}}|{{.Safe}}", TemplateKind::Html);
    let data = map(&[
        ("Name", Value::Str("<b>Ada & Bob</b>".into())),
        ("Safe", Value::Html("<em>safe</em>".into())),
    ]);
    assert_eq!(
        renderer.render(&data).unwrap(),
        "&lt;b&gt;Ada &amp; Bob&lt;/b&gt;|<em>safe</em>"
    );
}

#[test]
fn html_kind_html_builtin_is_not_double_escaped() {
    let registry = TemplateRegistry::new();
    let renderer = registry.load_string_with_kind("{{html .Name}}", TemplateKind::Html);
    let data = map(&[("Name", Value::Str("<b>".into()))]);
    assert_eq!(renderer.render(&data).unwrap(), "&lt;b&gt;");
}

#[test]
fn text_kind_keeps_verbatim_interpolation() {
    let registry = TemplateRegistry::new();
    let plain = registry.load_string("{{.Name}}");
    let html = registry.load_string_with_kind("{{.Name}}", TemplateKind::Html);
    let data = map(&[("Name", Value::Str("<b>".into()))]);
    assert_eq!(plain.render(&data).unwrap(), "<b>");
    assert_eq!(html.render(&data).unwrap(), "&lt;b&gt;");
}

#[test]
fn html_kind_escapes_attribute_and_event_contexts() {
    let registry = TemplateRegistry::new();
    let renderer = registry.load_string_with_kind(
        "<a title=\"{{.Name}}\" href=\"{{.Url}}\">x</a>",
        TemplateKind::Html,
    );
    let data = map(&[
        ("Name", Value::Str("<q>\"&".into())),
        ("Url", Value::Str("javascript:alert(1)".into())),
    ]);
    assert_eq!(
        renderer.render(&data).unwrap(),
        "<a title=\"&lt;q&gt;&#34;&amp;\" href=\"#ZgotmplZ\">x</a>"
    );

    let event = registry.load_string_with_kind(
        "<button onclick=\"{{.Code}}\">x</button>",
        TemplateKind::Html,
    );
    let rendered = event
        .render(&map(&[("Code", Value::Str("alert(\"x\")".into()))]))
        .unwrap();
    assert!(rendered.contains("alert(\\\"x\\\")"), "{rendered}");
}

#[test]
fn html_kind_script_body_uses_javascript_escaping() {
    let registry = TemplateRegistry::new();
    let renderer = registry.load_string_with_kind(
        "<script>const x = \"{{.Name}}\";</script>",
        TemplateKind::Html,
    );
    let rendered = renderer
        .render(&map(&[("Name", Value::Str("</script><b>".into()))]))
        .unwrap();
    assert!(!rendered.contains("</script><b>"), "{rendered}");
    assert!(rendered.contains(r"\u003C/script\u003E"), "{rendered}");
}

#[test]
fn html_kind_escapes_css_contexts_and_url_schemes() {
    let registry = TemplateRegistry::new();
    let style = registry.load_string_with_kind(
        "<div style=\"color: {{.Color}}\">x</div>",
        TemplateKind::Html,
    );
    let rendered = style
        .render(&map(&[(
            "Color",
            Value::Str("red;}</style><script>".into()),
        )]))
        .unwrap();
    assert!(!rendered.contains("</style><script>"), "{rendered}");
    assert!(rendered.contains(r"\3b "), "{rendered}");

    let href = registry.load_string_with_kind("<a href=\"{{.Url}}\">x</a>", TemplateKind::Html);
    assert_eq!(
        href.render(&map(&[("Url", Value::Str("data:text/html,x".into()))]))
            .unwrap(),
        "<a href=\"#ZgotmplZ\">x</a>"
    );
    assert_eq!(
        href.render(&map(&[(
            "Url",
            Value::Str("https://example.com/a?b=1".into())
        )]))
        .unwrap(),
        "<a href=\"https://example.com/a?b=1\">x</a>"
    );
}

#[test]
fn html_kind_css_url_uses_url_escaping() {
    let registry = TemplateRegistry::new();
    let renderer = registry.load_string_with_kind(
        r#"<style>.x{background:url("{{.Url}}")}</style>"#,
        TemplateKind::Html,
    );
    let render_url = |url: &str| {
        renderer
            .render(&map(&[("Url", Value::Str(url.into()))]))
            .unwrap()
    };
    assert_eq!(
        render_url("javascript:alert(1)"),
        r##"<style>.x{background:url("#ZgotmplZ")}</style>"##
    );
    assert_eq!(
        render_url("data:text/html,x"),
        r##"<style>.x{background:url("#ZgotmplZ")}</style>"##
    );
    assert_eq!(
        render_url("https://example.com/a?b=1"),
        r#"<style>.x{background:url("https://example.com/a?b=1")}</style>"#
    );
}

#[test]
fn html_kind_css_unquoted_url_uses_url_escaping() {
    let registry = TemplateRegistry::new();
    let renderer = registry.load_string_with_kind(
        "<style>.x{background:url({{.Url}})}</style>",
        TemplateKind::Html,
    );
    assert_eq!(
        renderer
            .render(&map(&[("Url", Value::Str("javascript:alert(1)".into()))]))
            .unwrap(),
        "<style>.x{background:url(#ZgotmplZ)}</style>"
    );
}

#[test]
fn html_kind_css_style_attribute_url_cannot_break_out() {
    let registry = TemplateRegistry::new();
    let renderer = registry.load_string_with_kind(
        r#"<div style="background:url('{{.Url}}')">x</div>"#,
        TemplateKind::Html,
    );
    let rendered = renderer
        .render(&map(&[("Url", Value::Str("x');}</style><script>".into()))]))
        .unwrap();
    assert!(!rendered.contains("</style><script>"), "{rendered}");
    assert_eq!(
        rendered,
        r##"<div style="background:url('x&#39;);}&lt;/style&gt;&lt;script&gt;')">x</div>"##
    );
}

#[test]
fn html_kind_css_action_outside_url_still_uses_css_escaping() {
    let registry = TemplateRegistry::new();
    let renderer =
        registry.load_string_with_kind("<style>.x{color:{{.Color}}}</style>", TemplateKind::Html);
    assert_eq!(
        renderer
            .render(&map(&[("Color", Value::Str("red;}".into()))]))
            .unwrap(),
        r"<style>.x{color:red\3b \7d }</style>"
    );
}
