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
    // `_eval_args_` is the Html escape pass's pseudo-command, not a function:
    // the Text kind must keep Go's undefined-function error for it.
    let pseudo = registry.load_string("{{_eval_args_ \"a\" \"b\"}}");
    assert!(matches!(
        pseudo.render(&Value::Null),
        Err(TemplateError::UnknownFunction { .. })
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
    // Go vector: `jsValEscaper` produces a JSON string and the quoted
    // attribute escaper then encodes its quotes.
    assert_eq!(
        rendered,
        r#"<button onclick="&#34;alert(\&#34;x\&#34;)&#34;">x</button>"#
    );
}

#[test]
fn html_kind_url_attributes_use_go_attr_type_table() {
    // Go oracle: `attrType` from `html/template/attr.go`. Every attribute the
    // table marks `contentTypeURL` gets `urlFilter` first, not just the old
    // eight-name allowlist (`href`, `src`, ...). `archive`, `icon`, `classid`
    // and `codebase` are the P0 G21 witnesses.
    let table_url_attrs = [
        "action",
        "archive",
        "background",
        "cite",
        "classid",
        "codebase",
        "data",
        "formaction",
        "href",
        "icon",
        "longdesc",
        "manifest",
        "poster",
        "profile",
        "src",
        "usemap",
        "xmlns",
    ];
    for attr in table_url_attrs {
        assert_eq!(
            render_html(
                &format!(r#"<div {attr}="{{{{.V}}}}">"#),
                "javascript:alert(1)"
            ),
            format!(r##"<div {attr}="#ZgotmplZ">"##),
            "{attr} must be URL-filtered"
        );
        assert_eq!(
            render_html(&format!(r#"<div {attr}="{{{{.V}}}}">"#), "a b"),
            format!(r#"<div {attr}="a%20b">"#),
            "{attr} must be URL-normalized"
        );
    }
    // `attrType` also applies the `data-`/`:`/`*src*`/`*uri*`/`*url*`
    // heuristics, so custom URL-ish attributes are URL attributes too.
    for attr in ["data-action", "data-url", "svg:href", "xlink:href"] {
        assert_eq!(
            render_html(
                &format!(r#"<div {attr}="{{{{.V}}}}">"#),
                "javascript:alert(1)"
            ),
            format!(r##"<div {attr}="#ZgotmplZ">"##),
            "{attr} must be URL-filtered"
        );
    }
    // Control: a plain attribute is not URL-filtered; spaces and schemes stay.
    assert_eq!(
        render_html(r#"<div title="{{.V}}">"#, "javascript:alert(1)"),
        r#"<div title="javascript:alert(1)">"#
    );
    assert_eq!(
        render_html(r#"<div class="{{.V}}">"#, "a b"),
        r#"<div class="a b">"#
    );
}

fn render_html_with(source: &str, data: Value) -> String {
    let registry = TemplateRegistry::new();
    registry
        .load_string_with_kind(source, TemplateKind::Html)
        .render(&data)
        .unwrap()
}

#[test]
fn html_kind_attribute_name_actions_use_go_name_filter() {
    // Go oracle: `html/template`'s `htmlNameFilter`. A dynamic attribute name
    // is lowercased and must be a non-empty plain attribute name made only of
    // ASCII digits and lowercase letters; anything else becomes `ZgotmplZ`
    // (no `#`), because otherwise it could inject a whole new attribute.
    let name = |key: &str| {
        render_html_with(
            r#"<div {{.K}}="x">"#,
            map(&[("K", Value::Str(key.to_owned()))]),
        )
    };
    // Go vector from the ticket: the space would smuggle in `onload`.
    assert_eq!(name("class onload"), r#"<div ZgotmplZ="x">"#);
    // Plain attribute names survive (Go lowercases them).
    assert_eq!(name("class"), r#"<div class="x">"#);
    assert_eq!(name("CLASS"), r#"<div class="x">"#);
    assert_eq!(name("title"), r#"<div title="x">"#);
    // `attrType` is not plain for event handlers, URL/CSS/srcset attributes
    // and values that can mask other content.
    for key in [
        "onclick", "href", "src", "url", "style", "srcset", "content", "type",
    ] {
        assert_eq!(name(key), r#"<div ZgotmplZ="x">"#, "attribute name {key:?}");
    }
    // The name filter is also a strict character filter (`data-*` names,
    // colons, punctuation, non-letters are rejected) and empty names fail
    // closed rather than turning the following `=value` into a valueless
    // attribute.
    for key in [
        "",
        "data-x",
        "data-foo",
        "xlink:href",
        "my-attr",
        "alert(1)",
    ] {
        assert_eq!(name(key), r#"<div ZgotmplZ="x">"#, "attribute name {key:?}");
    }
    // Go's `htmlNameFilter` filters `template.HTML` too: a name is structure,
    // not content, so an "already safe" value is still checked here.
    assert_eq!(
        render_html_with(
            r#"<div {{.K}}="x">"#,
            map(&[("K", Value::Html("class onload".to_owned()))]),
        ),
        r#"<div ZgotmplZ="x">"#
    );
}

#[test]
fn html_kind_meta_content_url_uses_go_url_filter() {
    // Go oracle: `stateMetaContentURL`. Inside `<meta content>` an action
    // whose literal prefix ends in a case-insensitive `url=` is filtered with
    // `urlFilter`; every other action in the attribute stays ordinary text.
    let meta = |value: &str| render_html(r#"<meta content="0; url={{.V}}">"#, value);
    // Go vector from the ticket.
    assert_eq!(
        meta("javascript:alert(1)"),
        r#"<meta content="0; url=#ZgotmplZ">"#
    );
    assert_eq!(
        meta("data:text/html,x"),
        r#"<meta content="0; url=#ZgotmplZ">"#
    );
    // Relative and http(s)/mailto URLs pass, preserving case.
    assert_eq!(meta("/rel"), r#"<meta content="0; url=/rel">"#);
    assert_eq!(
        meta("http://example.com/a?b=c"),
        r#"<meta content="0; url=http://example.com/a?b=c">"#
    );
    assert_eq!(
        meta("HTTPS://Example.com/A"),
        r#"<meta content="0; url=HTTPS://Example.com/A">"#
    );
    assert_eq!(meta("mailto:a@b"), r#"<meta content="0; url=mailto:a@b">"#);
    // A quote-free, entity-obfuscated scheme has no literal `:` so Go's
    // `urlFilter` passes it and the attribute escaper neutralizes the `&`.
    assert_eq!(
        meta("javascript&colon;alert(1)"),
        r#"<meta content="0; url=javascript&amp;colon;alert(1)">"#
    );

    // Ordinary meta content is still plain text, HTML-escaped once.
    assert_eq!(
        render_html(r#"<meta content="{{.V}}">"#, "javascript:alert(1)"),
        r#"<meta content="javascript:alert(1)">"#
    );
    assert_eq!(
        render_html(r#"<meta content="{{.V}}">"#, "hello <world>"),
        r#"<meta content="hello &lt;world&gt;">"#
    );

    // The `url=` scan is case-insensitive, tolerates whitespace before `=`,
    // and matches `url` at the end of a longer name (`xurl=`).
    assert_eq!(
        render_html(r#"<meta content="0; URL={{.V}}">"#, "javascript:alert(1)"),
        r#"<meta content="0; URL=#ZgotmplZ">"#
    );
    assert_eq!(
        render_html(r#"<meta content="0; url = {{.V}}">"#, "javascript:alert(1)"),
        r#"<meta content="0; url = #ZgotmplZ">"#
    );
    // Whitespace between the attribute name and `=` is still the `content`
    // attribute, as in Go's `tAfterName`.
    assert_eq!(
        render_html(r#"<meta content = "0; url={{.V}}">"#, "javascript:alert(1)"),
        r#"<meta content = "0; url=#ZgotmplZ">"#
    );
    assert_eq!(
        render_html(r#"<meta content="xurl={{.V}}">"#, "javascript:alert(1)"),
        r#"<meta content="xurl=#ZgotmplZ">"#
    );
    // Without an actual `url=` tag the value is not treated as a URL.
    assert_eq!(
        render_html(r#"<meta content="urlx={{.V}}">"#, "javascript:alert(1)"),
        r#"<meta content="urlx=javascript:alert(1)">"#
    );
    // An unquoted attribute value never gets the URL filter: Go's `nudge`
    // maps `content={{...}}` to `stateMetaContent`, not
    // `stateMetaContentURL`.
    assert_eq!(
        render_html(r#"<meta content={{.V}}>"#, "javascript:alert(1)"),
        r#"<meta content=javascript:alert(1)>"#
    );
    // Action output is never rescanned for `url=`: only literal template text
    // sets the phase, so a safe value cannot turn the next action into a URL.
    assert_eq!(
        render_html_with(
            r#"<meta content="{{.A}}{{.B}}">"#,
            map(&[
                ("A", Value::Str("url=x".to_owned())),
                ("B", Value::Str("javascript:alert(1)".to_owned())),
            ]),
        ),
        r#"<meta content="url=xjavascript:alert(1)">"#
    );

    // `;` ends the URL part; later content is ordinary meta content again.
    assert_eq!(
        render_html(
            r#"<meta content="0; url={{.V}}; foo">"#,
            "javascript:alert(1)"
        ),
        r#"<meta content="0; url=#ZgotmplZ; foo">"#
    );
    // Each action in the URL part is filtered independently: a safe first
    // fragment cannot make an unsafe second fragment acceptable.
    assert_eq!(
        render_html_with(
            r#"<meta content="0; url={{.A}}{{.B}}">"#,
            map(&[
                ("A", Value::Str("java".to_owned())),
                ("B", Value::Str("script:alert(1)".to_owned())),
            ]),
        ),
        r#"<meta content="0; url=java#ZgotmplZ">"#
    );
    // Go's `urlFilter` also filters a value marked as safe HTML in this
    // structural URL position.
    assert_eq!(
        render_html_with(
            r#"<meta content="0; url={{.V}}">"#,
            map(&[("V", Value::Html("javascript:alert(1)".to_owned()))]),
        ),
        r#"<meta content="0; url=#ZgotmplZ">"#
    );
}

#[test]
fn html_kind_rcdata_literals_escape_only_lt() {
    // Go 1.26.4 vectors. Inside `<title>`/`<textarea>` the body is RCDATA:
    // every literal `<` becomes `&lt;` (Go's `escapeText`), while `&` and `>`
    // stay verbatim, and no tag is parsed until the matching
    // case-insensitive end tag (`</title`/`</textarea`) followed by an HTML
    // tag-end separator.
    assert_eq!(
        render_html_with("<title>a < b</title>", Value::Null),
        "<title>a &lt; b</title>"
    );
    assert_eq!(
        render_html_with("<textarea>a < b</textarea>", Value::Null),
        "<textarea>a &lt; b</textarea>"
    );
    assert_eq!(
        render_html_with("<title>a <b> c & d</title>", Value::Null),
        "<title>a &lt;b> c & d</title>"
    );
    assert_eq!(
        render_html_with("<textarea><b>x</b> & y</textarea>", Value::Null),
        "<textarea>&lt;b>x&lt;/b> & y</textarea>"
    );
    // `<!DOCTYPE` is Go's one literal-`<` exception inside text and RCDATA.
    assert_eq!(
        render_html_with("<title><!DOCTYPE html></title>", Value::Null),
        "<title><!DOCTYPE html></title>"
    );
    // The end tag is matched case-insensitively and emitted verbatim.
    assert_eq!(
        render_html_with("<title>a</TITLE>b", Value::Null),
        "<title>a</TITLE>b"
    );
    // A non-matching end tag is RCDATA text: only its `<` is escaped.
    assert_eq!(
        render_html_with("<title>a</titlex>b</title>", Value::Null),
        "<title>a&lt;/titlex>b</title>"
    );
    // Go ignores a self-closing marker on these elements, so the RCDATA
    // context still starts after `>`.
    assert_eq!(
        render_html_with("<textarea/>x < y</textarea>", Value::Null),
        "<textarea/>x &lt; y</textarea>"
    );
    assert_eq!(
        render_html_with("<title/>x < y</title>", Value::Null),
        "<title/>x &lt; y</title>"
    );
}

#[test]
fn html_kind_rcdata_actions_match_rcdata_escaper() {
    // Go's `rcdataEscaper` uses `htmlReplacementTable` for strings, the same
    // table as its quoted attribute escaper: `<`, `>`, `&`, quotes, `+` and
    // NUL are rewritten.
    assert_eq!(
        render_html("<title>{{.V}}</title>", "<b>"),
        "<title>&lt;b&gt;</title>"
    );
    assert_eq!(
        render_html("<title>{{.V}}</title>", "a&b"),
        "<title>a&amp;b</title>"
    );
    assert_eq!(
        render_html("<title>{{.V}}</title>", "a+b"),
        "<title>a&#43;b</title>"
    );
    assert_eq!(
        render_html("<title>{{.V}}</title>", "a\0b"),
        "<title>a\u{fffd}b</title>"
    );
    assert_eq!(
        render_html("<textarea>{{.V}}</textarea>", "\"x'<y>&"),
        "<textarea>&#34;x&#39;&lt;y&gt;&amp;</textarea>"
    );
    // A closing-tag breakout in the value is escaped.
    assert_eq!(
        render_html(
            "<textarea>{{.V}}</textarea>",
            "</textarea><script>alert(1)</script>"
        ),
        "<textarea>&lt;/textarea&gt;&lt;script&gt;alert(1)&lt;/script&gt;</textarea>"
    );
    // No tag parsing inside: the literal `<b>`/`</b>` stay RCDATA text, so the
    // following action is still escaped for RCDATA, not for a tag context.
    assert_eq!(
        render_html_with(
            "<title><b>bold</b>{{.V}}</title>",
            map(&[("V", Value::Str("<i>".into()))]),
        ),
        "<title>&lt;b>bold&lt;/b>&lt;i&gt;</title>"
    );
}

#[test]
fn html_kind_script_type_selects_js_or_text_context() {
    // Go 1.26.4 `isJSType`: a literal `type` that is not a JavaScript MIME
    // type clears the script element, so the body is ordinary HTML text.
    // Actions then use the text escaper, and tags in the body are parsed.
    assert_eq!(
        render_html(r#"<script type="text/plain">{{.V}}</script>"#, "<b>"),
        r#"<script type="text/plain">&lt;b&gt;</script>"#
    );
    assert_eq!(
        render_html(r#"<script type="text/plain">{{.V}}</script>"#, "a&b"),
        r#"<script type="text/plain">a&amp;b</script>"#
    );
    assert_eq!(
        render_html(r#"<script type="text/plain"><b>{{.V}}</b></script>"#, "<i>"),
        r#"<script type="text/plain"><b>&lt;i&gt;</b></script>"#
    );
    assert_eq!(
        render_html(r#"<script type="text/template">{{.V}}</script>"#, "<b>"),
        r#"<script type="text/template">&lt;b&gt;</script>"#
    );
    // An unquoted type value is still a literal type.
    assert_eq!(
        render_html("<script type=text/plain>{{.V}}</script>", "<b>"),
        "<script type=text/plain>&lt;b&gt;</script>"
    );
    // The end tag returns to ordinary text; a later action is not JS-escaped.
    assert_eq!(
        render_html(r#"<script type="text/plain">x</script>{{.V}}"#, "<b>"),
        r#"<script type="text/plain">x</script>&lt;b&gt;"#
    );
    // JavaScript MIME types (and the empty/missing type) keep JS value
    // escaping, checked with a JSON string so text escaping would differ.
    for source in [
        r#"<script type="text/javascript">{{.V}}</script>"#,
        r#"<script type="module">{{.V}}</script>"#,
        r#"<script type="application/json">{{.V}}</script>"#,
        r#"<script type="">{{.V}}</script>"#,
        r#"<script>{{.V}}</script>"#,
    ] {
        assert_eq!(
            render_html(source, "a\"b"),
            source.replace("{{.V}}", "\"a\\\"b\""),
            "template {source:?}"
        );
    }
    // Go's `isJSType` discards parameters and trims, case-insensitively.
    assert_eq!(
        render_html(
            r#"<script type="  TEXT/JavaScript ; charset=utf-8 ">{{.V}}</script>"#,
            "a\"b"
        ),
        r#"<script type="  TEXT/JavaScript ; charset=utf-8 ">"a\"b"</script>"#
    );
    // A dynamic type is conservative: Go cannot prove the MIME type, so the
    // body stays a JS context even if the value says `text/plain`.
    assert_eq!(
        render_html_with(
            r#"<script type="{{.T}}">{{.V}}</script>"#,
            map(&[
                ("T", Value::Str("text/plain".into())),
                ("V", Value::Str("a\"b".into())),
            ]),
        ),
        r#"<script type="text/plain">"a\"b"</script>"#
    );
    // Go's check sees only the literal text after the last action: a static
    // non-JS suffix is enough to leave JS, only an empty suffix stays JS.
    assert_eq!(
        render_html_with(
            r#"<script type="{{.T}}/plain">{{.V}}</script>"#,
            map(&[
                ("T", Value::Str("text".into())),
                ("V", Value::Str("a\"b".into())),
            ]),
        ),
        r#"<script type="text/plain">a&#34;b</script>"#
    );
    // A self-closing marker does not stop the script element context.
    assert_eq!(
        render_html("<script/>{{.V}}</script>", "a\"b"),
        r#"<script/>"a\"b"</script>"#
    );
}

#[test]
fn html_kind_style_type_stays_css() {
    // Go keys CSS content off the element, not its `type` attribute: even a
    // non-CSS type keeps `stateCSS` and `cssValueFilter`.
    assert_eq!(
        render_html(
            r#"<style type="text/plain">.x{color:{{.V}}}</style>"#,
            "red;"
        ),
        r#"<style type="text/plain">.x{color:ZgotmplZ}</style>"#
    );
    assert_eq!(
        render_html(r#"<style type="text/plain">a < b {{.V}}</style>"#, "<b>"),
        r#"<style type="text/plain">a < b ZgotmplZ</style>"#
    );
    assert_eq!(
        render_html(
            r#"<style type="text/javascript">.x{color:{{.V}}}</style>"#,
            "red"
        ),
        r#"<style type="text/javascript">.x{color:red}</style>"#
    );
    // CSS `url(...)` still gets the URL filter inside a non-CSS type.
    assert_eq!(
        render_html(
            r#"<style type="text/plain">.x{background:url({{.V}})}</style>"#,
            "javascript:alert(1)"
        ),
        r#"<style type="text/plain">.x{background:url(#ZgotmplZ)}</style>"#
    );
    // A self-closing marker does not stop the CSS element context either.
    assert_eq!(
        render_html("<style/>.x{color:{{.V}}}</style>", "red;"),
        "<style/>.x{color:ZgotmplZ}</style>"
    );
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
    // Go 1.26.4 `jsStrEscaper` vector: `<` `>` `/` are escaped as
    // `\u003c`, `\u003e`, `\/`.
    assert_eq!(
        rendered,
        r#"<script>const x = "\u003c\/script\u003e\u003cb\u003e";</script>"#
    );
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
    // A bare CSS value goes through Go's `cssValueFilter`, which rejects token
    // separators outright instead of escaping them.
    assert_eq!(rendered, r#"<div style="color: ZgotmplZ">x</div>"#);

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
    // Go vector: the quoted URL part is percent-normalized first.
    assert_eq!(
        rendered,
        r#"<div style="background:url('x%27%29;%7d%3c/style%3e%3cscript%3e')">x</div>"#
    );
}

#[test]
fn html_kind_css_value_filter_matches_go() {
    // Bare `<style>` values use Go's `cssValueFilter`: a value that can change
    // CSS token boundaries becomes the failsafe word instead of being escaped.
    assert_eq!(
        render_html("<style>.x{color:{{.V}}}</style>", "red;}"),
        "<style>.x{color:ZgotmplZ}</style>"
    );
    assert_eq!(
        render_html("<style>.x{color:{{.V}}}</style>", "10px"),
        "<style>.x{color:10px}</style>"
    );
    assert_eq!(
        render_html("<style>.x{color:{{.V}}}</style>", "#888"),
        "<style>.x{color:#888}</style>"
    );
    assert_eq!(
        render_html("<style>.x{color:{{.V}}}</style>", "expression(alert(1))"),
        "<style>.x{color:ZgotmplZ}</style>"
    );
    assert_eq!(
        render_html("<style>.x{color:{{.V}}}</style>", "a b"),
        "<style>.x{color:a b}</style>"
    );

    // CSS escapes are decoded before filtering, as in Go's `decodeCSS`.
    assert_eq!(
        render_html("<style>.x{color:{{.V}}}</style>", r"#\38 88"),
        "<style>.x{color:#888}</style>"
    );
    assert_eq!(
        render_html("<style>.x{color:{{.V}}}</style>", r"\65 xpression(1)"),
        "<style>.x{color:ZgotmplZ}</style>"
    );
    assert_eq!(
        render_html("<style>.x{color:{{.V}}}</style>", r"\2d\2d"),
        "<style>.x{color:ZgotmplZ}</style>"
    );
    assert_eq!(
        render_html("<style>.x{color:{{.V}}}</style>", r"x\2f y"),
        "<style>.x{color:ZgotmplZ}</style>"
    );
    assert_eq!(
        render_html("<style>.x{color:{{.V}}}</style>", r"a\ b"),
        "<style>.x{color:a b}</style>"
    );

    // A quoted `style` attribute is filtered too, then HTML-attribute escaped.
    assert_eq!(
        render_html(r#"<div style="color:{{.V}}">x</div>"#, "red;}"),
        r#"<div style="color:ZgotmplZ">x</div>"#
    );
    assert_eq!(
        render_html(r#"<div style="color:{{.V}}">x</div>"#, "10px"),
        r#"<div style="color:10px">x</div>"#
    );
    assert_eq!(
        render_html(r#"<div style="color:{{.V}}">x</div>"#, "a&b"),
        r#"<div style="color:a&amp;b">x</div>"#
    );
}

#[test]
fn html_kind_url_attribute_normalization_matches_go() {
    // A literal leading space stays; the action value itself is normalized.
    assert_eq!(
        render_html(r#"<a href=" {{.V}}">"#, "a b"),
        r#"<a href=" a%20b">"#
    );
    for (value, expected) in [
        ("a b", "a%20b"),
        ("x\"y", "x%22y"),
        ("x<y", "x%3cy"),
        ("a?b=c d", "a?b=c%20d"),
        ("../a b", "../a%20b"),
        ("é", "%c3%a9"),
        ("café/ü", "caf%c3%a9/%c3%bc"),
        ("a%20b", "a%20b"),
        ("a&b", "a&amp;b"),
        ("x`y", "x%60y"),
        ("x\\y", "x%5cy"),
        ("a\tb", "a%09b"),
        ("a\nb", "a%0ab"),
    ] {
        assert_eq!(
            render_html(r#"<a href="{{.V}}">"#, value),
            format!(r#"<a href="{expected}">"#),
            "value {value:?}"
        );
    }

    // Unsafe schemes still become the URL failsafe.
    assert_eq!(
        render_html(r#"<a href="{{.V}}">"#, "javascript:alert(1)"),
        r##"<a href="#ZgotmplZ">"##
    );

    // Unquoted URL attributes are normalized before no-space escaping, so the
    // space becomes `%20` (not `&#32;`) and `=` is escaped exactly once.
    assert_eq!(render_html("<a href={{.V}}>", "a b"), "<a href=a%20b>");
    assert_eq!(
        render_html("<a href={{.V}}>", "a?b=c d"),
        "<a href=a?b&#61;c%20d>"
    );
}

#[test]
fn html_kind_css_string_escaping_matches_go() {
    let style = |value: &str| render_html(r#"<style>.x{content:"{{.V}}"}</style>"#, value);
    assert_eq!(style("a\"b"), r#"<style>.x{content:"a\22 b"}</style>"#);
    assert_eq!(style("a'b"), r#"<style>.x{content:"a\27 b"}</style>"#);
    assert_eq!(
        style("</style><script>"),
        r#"<style>.x{content:"\3c\2fstyle\3e\3cscript\3e "}</style>"#
    );
    assert_eq!(style("a\nb"), r#"<style>.x{content:"a\a b"}</style>"#);
    assert_eq!(style("a\tb"), r#"<style>.x{content:"a\9 b"}</style>"#);
    assert_eq!(style("a\rb"), r#"<style>.x{content:"a\d b"}</style>"#);
    assert_eq!(style("a\0b"), r#"<style>.x{content:"a\0 b"}</style>"#);
    assert_eq!(style("a\\b"), r#"<style>.x{content:"a\\b"}</style>"#);
    assert_eq!(style("a&b"), r#"<style>.x{content:"a\26 b"}</style>"#);
    assert_eq!(
        style("a<b>c"),
        r#"<style>.x{content:"a\3c b\3e c"}</style>"#
    );
    assert_eq!(style("a(b)"), r#"<style>.x{content:"a\28 b\29 "}</style>"#);
    assert_eq!(style("a+b"), r#"<style>.x{content:"a\2b b"}</style>"#);
    assert_eq!(style("a;b"), r#"<style>.x{content:"a\3b b"}</style>"#);
    assert_eq!(style("a\u{c}b"), r#"<style>.x{content:"a\c b"}</style>"#);
    // The URL filter still runs before `cssEscaper` inside CSS strings.
    assert_eq!(style("a:b"), r##"<style>.x{content:"#ZgotmplZ"}</style>"##);
    assert_eq!(style("é"), r#"<style>.x{content:"é"}</style>"#);

    // Single-quoted CSS strings use the same escaper.
    assert_eq!(
        render_html(r#"<style>.x{content:'{{.V}}'}</style>"#, "a'b"),
        r#"<style>.x{content:'a\27 b'}</style>"#
    );

    // A `style` attribute string cannot close the surrounding markup.
    let attr = render_html(
        r#"<div style='content:"{{.V}}"'>x</div>"#,
        "</style><script>",
    );
    assert!(!attr.contains("</style><script>"), "{attr}");
    assert_eq!(
        attr,
        r#"<div style='content:"\3c\2fstyle\3e\3cscript\3e "'>x</div>"#
    );
}

/// Renders an HTML-kind template with a single `V` value.
fn render_html(source: &str, value: &str) -> String {
    let registry = TemplateRegistry::new();
    registry
        .load_string_with_kind(source, TemplateKind::Html)
        .render(&map(&[("V", Value::Str(value.into()))]))
        .unwrap()
}

#[test]
fn html_kind_js_quoted_strings_cannot_break_out() {
    // Double-quoted JS string: Go vectors for `jsStrEscaper` (`"` -> `\u0022`,
    // `/` -> `\/`), so neither the string nor the script element can be
    // terminated.
    assert_eq!(
        render_html(
            r#"<script>var s = "{{.V}}";</script>"#,
            r#""; alert(1); //"#
        ),
        r#"<script>var s = "\u0022; alert(1); \/\/";</script>"#
    );
    assert_eq!(
        render_html(r#"<script>var s = "{{.V}}";</script>"#, "</script><b>"),
        r#"<script>var s = "\u003c\/script\u003e\u003cb\u003e";</script>"#
    );

    // Single-quoted JS string.
    assert_eq!(
        render_html("<script>var s = '{{.V}}';</script>", "'; alert(1); //"),
        r"<script>var s = '\u0027; alert(1); \/\/';</script>"
    );

    // Event-handler attributes get the same JavaScript string handling, then
    // the quoted attribute escaper (which leaves `\u0027` alone).
    assert_eq!(
        render_html(
            "<button onclick=\"var s = '{{.V}}'; go(s)\">x</button>",
            "';alert(1);//"
        ),
        r#"<button onclick="var s = '\u0027;alert(1);\/\/'; go(s)">x</button>"#
    );
}

#[test]
fn html_kind_js_template_literal_cannot_break_out() {
    let rendered = render_html(
        "<script>var s = `{{.V}}`;</script>",
        "`; alert(1); ${alert(2)}",
    );
    assert_eq!(
        rendered,
        r"<script>var s = `\u0060; alert(1); \u0024\u007balert(2)\u007d`;</script>"
    );
    assert!(!rendered.contains("`; alert(1);"), "{rendered}");
    assert!(!rendered.contains("${alert(2)}"), "{rendered}");

    // The script element cannot be closed either.
    assert_eq!(
        render_html("<script>var s = `{{.V}}`;</script>", "</script><b>"),
        r"<script>var s = `\u003c\/script\u003e\u003cb\u003e`;</script>"
    );

    // A `${...}` interpolation puts the action back in value position.
    assert_eq!(
        render_html("<script>var s = `${ {{.V}} }`;</script>", "</script><b>"),
        r#"<script>var s = `${ "\u003c/script\u003e\u003cb\u003e" }`;</script>"#
    );
}

#[test]
fn html_kind_nil_actions_print_empty() {
    // Go 1.26.4 `html/template` vectors: the escaper functions receive nil
    // and `stringify` skips untyped nil arguments, so their string form is
    // `""`. The text kind keeps `text/template`'s `<no value>`.
    let nil = map(&[("V", Value::Null)]);
    for (source, expected) in [
        ("{{.V}}", ""),
        (r#"<div title="{{.V}}">"#, r#"<div title="">"#),
        ("<div title={{.V}}>", "<div title=ZgotmplZ>"),
        (
            "<script>var a={{.V}};</script>",
            "<script>var a= null ;</script>",
        ),
        (
            r#"<script>var a="{{.V}}";</script>"#,
            r#"<script>var a="";</script>"#,
        ),
        (
            "<script>var r=/{{.V}}/;</script>",
            "<script>var r=/(?:)/;</script>",
        ),
        (
            "<script>var s=`{{.V}}`;</script>",
            "<script>var s=``;</script>",
        ),
        ("<style>a{color:{{.V}}}</style>", "<style>a{color:}</style>"),
        (
            r#"<style>a{color:"{{.V}}"}</style>"#,
            r#"<style>a{color:""}</style>"#,
        ),
        (
            "<style>a{background:url({{.V}})}</style>",
            "<style>a{background:url()}</style>",
        ),
        (r#"<a href="{{.V}}">"#, r#"<a href="">"#),
        (r#"<img srcset="{{.V}}">"#, r#"<img srcset="">"#),
        ("<title>{{.V}}</title>", "<title></title>"),
        (r#"<div {{.V}}="x">"#, r#"<div ZgotmplZ="x">"#),
        (
            r#"<button onclick="f({{.V}})">x</button>"#,
            r#"<button onclick="f( null )">x</button>"#,
        ),
        (r#"<div style="{{.V}}">x</div>"#, r#"<div style="">x</div>"#),
    ] {
        assert_eq!(
            render_html_with(source, nil.clone()),
            expected,
            "template {source:?}"
        );
    }
    assert_eq!(render("{{.V}}", nil), "<no value>");
}

#[test]
fn html_kind_js_line_comment_is_removed_like_go() {
    // Go 1.26.4 `escapeText`: a `//` line comment in a <script> body is
    // removed, including the `//`, up to (but not including) the line
    // terminator, and an action inside the comment is dropped by
    // `commentEscaper`, so its value can never appear in the output.
    let registry = TemplateRegistry::new();
    let renderer = registry.load_string_with_kind(
        "<script>// note: {{.V}}\nvar t = 1;</script>",
        TemplateKind::Html,
    );
    assert_eq!(
        renderer
            .render(&map(&[("V", Value::Str("x\nalert(1)".into()))]))
            .unwrap(),
        "<script>\nvar t = 1;</script>"
    );

    // A value containing `</script>` or a line terminator cannot break out:
    // it is not emitted at all.
    assert_eq!(
        render_html(
            "<script>// {{.V}}\nvar ok = 1;</script>",
            "</script><b>\nalert(1)"
        ),
        "<script>\nvar ok = 1;</script>"
    );
}

#[test]
fn html_kind_js_block_comment_is_replaced_like_go() {
    // Go 1.26.4 `escapeText`: a `/* ... */` comment in a <script> body is
    // replaced by one space, or one newline when the text-node segment
    // contains a line terminator; the action inside it is dropped.
    assert_eq!(
        render_html(
            "<script>/* {{.V}} */ var x = 1;</script>",
            "*/ alert(1); /*"
        ),
        "<script>   var x = 1;</script>"
    );
    assert_eq!(
        render_html("<script>a/* x\ny */b</script>", "ignored"),
        "<script>a\nb</script>"
    );
    assert_eq!(
        render_html("<script>a/**/b</script>", "ignored"),
        "<script>a b</script>"
    );
    // A comment that is open at the end of a text node gets one replacement
    // per segment, matching Go's per-text-node pass.
    assert_eq!(
        render_html_with(
            "<script>/* {{.V}} */var b=2;</script>",
            map(&[("V", Value::Str("yo".into()))]),
        ),
        "<script>  var b=2;</script>"
    );
}

#[test]
fn html_kind_js_html_like_comments_match_go() {
    // Go 1.26.4 vectors for ECMAScript's HTML-like comments (Appendix B.1.1)
    // and `#!` hashbangs. Go's `tJS` treats `<!--` and `-->` as line-comment
    // openers in expression position, then `tLineCmt` ends them at the next
    // line terminator and `escapeText` removes the comment text.
    assert_eq!(
        render_html_with(
            "<script>var x=1; <!-- comment\nvar y=2; -->\n</script>",
            Value::Null
        ),
        "<script>var x=1; \nvar y=2; \n</script>"
    );
    assert_eq!(
        render_html_with(
            "<script>var x=1;\n--> tail\nvar y=2;\n</script>",
            Value::Null
        ),
        "<script>var x=1;\n\nvar y=2;\n</script>"
    );
    assert_eq!(
        render_html_with(
            "<script>#!/usr/bin/env node\nvar x=1;</script>",
            Value::Null
        ),
        "<script>\nvar x=1;</script>"
    );
    // An action inside an HTML-like comment is dropped, like Go's
    // `commentEscaper`.
    assert_eq!(
        render_html_with(
            "<script><!-- {{.V}}\nvar a=1;</script>",
            map(&[("V", Value::Str("yo".into()))]),
        ),
        "<script>\nvar a=1;</script>"
    );
    assert_eq!(
        render_html_with(
            "<script>var x=1;\n--> {{.V}}\nvar y=2;\n</script>",
            map(&[("V", Value::Str("yo".into()))]),
        ),
        "<script>var x=1;\n\nvar y=2;\n</script>"
    );
    // A `<!--` inside a JS literal is not a comment; Go's `escapeText` instead
    // defangs it to `\x3C!--` so the HTML parser cannot see a comment opener
    // inside the script element.
    for (source, expected) in [
        (
            r#"<script>var s="a<!--b";</script>"#,
            r#"<script>var s="a\x3C!--b";</script>"#,
        ),
        (
            r#"<script>var s='a<!--b';</script>"#,
            r#"<script>var s='a\x3C!--b';</script>"#,
        ),
        (
            "<script>var s=`a<!--b`;</script>",
            "<script>var s=`a\\x3C!--b`;</script>",
        ),
        (
            r#"<script>var r=/a<!--b/;</script>"#,
            r#"<script>var r=/a\x3C!--b/;</script>"#,
        ),
        // A `-->` in a literal is not special, and `//`/`/* */` in a string do
        // not start comments.
        (
            r#"<script>var s="a-->b";</script>"#,
            r#"<script>var s="a-->b";</script>"#,
        ),
        (
            r#"<script>var s="// not comment";</script>"#,
            r#"<script>var s="// not comment";</script>"#,
        ),
        (
            r#"<script>var s="/* not comment */";</script>"#,
            r#"<script>var s="/* not comment */";</script>"#,
        ),
    ] {
        assert_eq!(
            render_html_with(source, Value::Null),
            expected,
            "template {source:?}"
        );
    }
    // The defang is a textual replacement, so a backslash in the source stays.
    assert_eq!(
        render_html_with(r#"<script>var s="a\<!--b";</script>"#, Value::Null),
        r#"<script>var s="a\\x3C!--b";</script>"#
    );
}

#[test]
fn html_kind_js_comment_actions_are_dropped_in_event_attributes() {
    // Go preserves comment *text* in attribute values (only text nodes in a
    // <script> body are rewritten) but still drops an action inside a JS
    // comment with `commentEscaper`.
    assert_eq!(
        render_html_with(
            "<div onclick=\"a(); <!-- {{.V}}\nvar c=1;\">x</div>",
            map(&[("V", Value::Str("yo".into()))]),
        ),
        "<div onclick=\"a(); <!-- \nvar c=1;\">x</div>"
    );
    assert_eq!(
        render_html_with(
            "<div onclick=\"a(); /* {{.V}} */ var c=1;\">x</div>",
            map(&[("V", Value::Str("yo".into()))]),
        ),
        "<div onclick=\"a(); /*  */ var c=1;\">x</div>"
    );
    assert_eq!(
        render_html_with(
            "<div onclick=\"a(); // {{.V}}\nvar c=1;\">x</div>",
            map(&[("V", Value::Str("yo".into()))]),
        ),
        "<div onclick=\"a(); // \nvar c=1;\">x</div>"
    );
}

#[test]
fn html_kind_js_comment_like_action_output_does_not_swallow_text() {
    // RFC 0005 §3.6 H2: `Value::Html` follows Go's content types, so
    // `jsValEscaper` JSON-quotes it in JS value position (Go 1.26.4 vector).
    // The emitted `\u003c!--` cannot open an HTML-like comment, so the
    // following literal text is never re-lexed as template source.
    assert_eq!(
        render_html_with(
            "<script>{{.H}}var x=1;</script>",
            map(&[("H", Value::Html("<!--".into()))]),
        ),
        r#"<script>"\u003c!--"var x=1;</script>"#
    );
}

#[test]
fn html_kind_js_regexp_cannot_break_out() {
    assert_eq!(
        render_html(
            "<script>var re = /{{.V}}/g; var d = a / 2;</script>",
            "x/; alert(1); //"
        ),
        r"<script>var re = /x\/; alert\(1\); \/\//g; var d = a / 2;</script>"
    );
    // `</script>` is neutralized in regexp context as well.
    assert_eq!(
        render_html("<script>var re = /{{.V}}/;</script>", "</script>"),
        r"<script>var re = /\u003c\/script\u003e/;</script>"
    );
}

#[test]
fn html_kind_js_value_context_json_encodes() {
    // Strings are JSON-quoted, so a value cannot add statements.
    assert_eq!(
        render_html("<script>var v = {{.V}};</script>", "1;alert(1)"),
        r#"<script>var v = "1;alert(1)";</script>"#
    );
    // `</script>` is escaped so the raw text element stays intact.
    assert_eq!(
        render_html("<script>var v = {{.V}};</script>", "</script><b>"),
        r#"<script>var v = "\u003c/script\u003e\u003cb\u003e";</script>"#
    );

    let registry = TemplateRegistry::new();
    let renderer =
        registry.load_string_with_kind("<script>var v = {{.V}};</script>", TemplateKind::Html);
    // Go's jsValEscaper pads JSON scalars that begin or end with an
    // identifier character so they cannot merge with adjacent source.
    assert_eq!(
        renderer.render(&map(&[("V", Value::Int(42))])).unwrap(),
        "<script>var v =  42 ;</script>"
    );
    assert_eq!(
        renderer.render(&map(&[("V", Value::Bool(true))])).unwrap(),
        "<script>var v =  true ;</script>"
    );
    assert_eq!(
        renderer.render(&map(&[("V", Value::Null)])).unwrap(),
        "<script>var v =  null ;</script>"
    );
    // Containers become JSON arrays/objects.
    assert_eq!(
        renderer
            .render(&map(&[(
                "V",
                Value::List(vec![Value::Str("x".into()), Value::Int(1)])
            )]))
            .unwrap(),
        r#"<script>var v = ["x",1];</script>"#
    );
    assert_eq!(
        renderer
            .render(&map(&[(
                "V",
                Value::Map(BTreeMap::from([("a".to_owned(), Value::Int(1))]))
            )]))
            .unwrap(),
        r#"<script>var v = {"a":1};</script>"#
    );
}

#[test]
fn html_kind_js_state_resets_after_script_and_stays_outside_strings() {
    let registry = TemplateRegistry::new();
    let renderer = registry.load_string_with_kind(
        "<script>var s = \"{{.A}}\";</script><p>{{.B}}</p>",
        TemplateKind::Html,
    );
    let rendered = renderer
        .render(&map(&[
            ("A", Value::Str("\";alert(1);//".into())),
            ("B", Value::Str("<b>".into())),
        ]))
        .unwrap();
    assert_eq!(
        rendered,
        r#"<script>var s = "\u0022;alert(1);\/\/";</script><p>&lt;b&gt;</p>"#
    );

    // Two script elements: the second starts in value position again.
    assert_eq!(
        render_html(
            "<script>var a = '{{.V}}';</script><script>var b = {{.V}};</script>",
            "</script>"
        ),
        r#"<script>var a = '\u003c\/script\u003e';</script><script>var b = "\u003c/script\u003e";</script>"#
    );
}

#[test]
fn html_kind_unquoted_attribute_values_use_no_space_escaping() {
    // Go vector: a space must not split the value into a new attribute.
    assert_eq!(
        render_html("<div class={{.V}}>x</div>", "a b"),
        "<div class=a&#32;b>x</div>"
    );

    let rendered = render_html("<div class={{.V}}>x</div>", "x onmouseover=alert(1)");
    assert_eq!(
        rendered,
        "<div class=x&#32;onmouseover&#61;alert(1)>x</div>"
    );
    assert!(!rendered.contains(" onmouseover="), "{rendered}");

    // Quotes, backtick, angle brackets and the remaining HTML specials.
    assert_eq!(
        render_html("<div class={{.V}}>x</div>", "\"'`<>&+"),
        "<div class=&#34;&#39;&#96;&lt;&gt;&amp;&#43;>x</div>"
    );
    // Go's htmlNospaceEscaper defangs an empty value.
    assert_eq!(
        render_html("<div class={{.V}}>x</div>", ""),
        "<div class=ZgotmplZ>x</div>"
    );

    // URL and JavaScript contexts still finish with the no-space escaper.
    assert_eq!(
        render_html("<a href={{.V}}>x</a>", "javascript:alert(1)"),
        "<a href=#ZgotmplZ>x</a>"
    );
    assert_eq!(
        render_html("<button onclick={{.V}}>", "1;alert(1)"),
        "<button onclick=&#34;1;alert(1)&#34;>"
    );
}

#[test]
fn html_kind_srcset_filters_each_candidate() {
    let registry = TemplateRegistry::new();
    let renderer = registry.load_string_with_kind(r#"<img srcset="{{.V}}">"#, TemplateKind::Html);
    // Each comma-separated candidate is filtered on its own: safe candidates
    // are kept (with their whitespace and descriptor), unsafe ones become
    // `#ZgotmplZ` instead of poisoning the whole attribute.
    assert_eq!(
        renderer
            .render(&map(&[(
                "V",
                Value::Str("x.png 1x,javascript:alert(1) 2x".into())
            )]))
            .unwrap(),
        r#"<img srcset="x.png 1x,#ZgotmplZ">"#
    );
    assert_eq!(
        renderer
            .render(&map(&[(
                "V",
                Value::Str("https://example.com/a.png 1x, https://example.com/b.png 2x".into())
            )]))
            .unwrap(),
        r#"<img srcset="https://example.com/a.png 1x, https://example.com/b.png 2x">"#
    );
    // Unsafe candidates are filtered independently, safe ones are kept.
    assert_eq!(
        renderer
            .render(&map(&[(
                "V",
                Value::Str("x.png 1x,javascript:alert(1) 2x,https://example.com/c.png 3x".into())
            )]))
            .unwrap(),
        r#"<img srcset="x.png 1x,#ZgotmplZ,https://example.com/c.png 3x">"#
    );

    // An unquoted srcset still gets no-space escaping after filtering.
    let unquoted = registry.load_string_with_kind("<img srcset={{.V}}>", TemplateKind::Html);
    assert_eq!(
        unquoted
            .render(&map(&[(
                "V",
                Value::Str("x.png 1x,javascript:alert(1) 2x".into())
            )]))
            .unwrap(),
        "<img srcset=x.png&#32;1x,#ZgotmplZ>"
    );
}

#[test]
fn html_kind_url_attribute_query_and_fragment_parts_use_url_escaper() {
    // Go vector: an action after `?` or `#` is in the query/fragment part, so
    // it uses `urlEscaper` (percent-encode everything but RFC 3986 unreserved
    // bytes) and not the normalizer. `%XX` is escaped again, and an unsafe
    // scheme is encoded rather than replaced by the URL failsafe.
    for (value, expected) in [
        ("a&b", "a%26b"),
        ("a b", "a%20b"),
        ("\"x\"", "%22x%22"),
        ("%20", "%2520"),
        ("é", "%c3%a9"),
        ("a=b", "a%3db"),
        ("a/b", "a%2fb"),
        ("a+b", "a%2bb"),
        ("a?b", "a%3fb"),
        ("a#b", "a%23b"),
        ("javascript:alert(1)", "javascript%3aalert%281%29"),
    ] {
        assert_eq!(
            render_html(r#"<a href="/p?q={{.V}}">"#, value),
            format!(r#"<a href="/p?q={expected}">"#),
            "query value {value:?}"
        );
        assert_eq!(
            render_html(r#"<a href="/p#{{.V}}">"#, value),
            format!(r#"<a href="/p#{expected}">"#),
            "fragment value {value:?}"
        );
    }

    // Unquoted URL attributes run the URL escaping first, then the no-space
    // attribute escaper (which has nothing left to escape).
    for (value, expected) in [
        ("a&b", "a%26b"),
        ("a b", "a%20b"),
        ("a+b", "a%2bb"),
        ("\"x\"", "%22x%22"),
        ("é", "%c3%a9"),
        ("%20", "%2520"),
        ("a/b", "a%2fb"),
    ] {
        assert_eq!(
            render_html("<a href=/p?{{.V}}>x</a>", value),
            format!("<a href=/p?{expected}>x</a>"),
            "unquoted query value {value:?}"
        );
    }
}

#[test]
fn html_kind_url_attribute_path_part_normalizes_without_url_filter() {
    // Go vector: in the scheme/authority/path part there is no `urlFilter`, so
    // an unsafe-looking scheme is normalized instead of failing safe.
    for (value, expected) in [
        ("a/b", "a/b"),
        ("a=b", "a=b"),
        ("a b", "a%20b"),
        ("%20", "%20"),
        ("é", "%c3%a9"),
        ("\"x\"", "%22x%22"),
        ("a&b", "a&amp;b"),
        ("a+b", "a&#43;b"),
        ("javascript:alert(1)", "javascript:alert%281%29"),
        ("data:text/html,x", "data:text/html,x"),
    ] {
        assert_eq!(
            render_html(r#"<a href="/p/{{.V}}">"#, value),
            format!(r#"<a href="/p/{expected}">"#),
            "path value {value:?}"
        );
    }
}

#[test]
fn html_kind_url_attribute_start_part_filters_then_normalizes() {
    // Go vector: at the very start of the URL attribute the value is filtered
    // (`#ZgotmplZ` for unsafe schemes) and then normalized.
    for (value, expected) in [
        ("a&b", "a&amp;b"),
        ("a b", "a%20b"),
        ("\"x\"", "%22x%22"),
        ("%20", "%20"),
        ("é", "%c3%a9"),
        ("a=b", "a=b"),
        ("a+b", "a&#43;b"),
        ("javascript:alert(1)", "#ZgotmplZ"),
        ("data:text/html,x", "#ZgotmplZ"),
    ] {
        assert_eq!(
            render_html(r#"<a href="{{.V}}?x=1">"#, value),
            format!(r#"<a href="{expected}?x=1">"#),
            "start value {value:?}"
        );
    }
}

#[test]
fn html_kind_url_part_ignores_action_output() {
    // Go decides the URL part from the literal text between actions; a value
    // that itself contains `?` or `#` must not switch a later action to the
    // query/fragment escaper.
    let renderer = TemplateRegistry::new()
        .load_string_with_kind(r#"<a href="{{.A}}{{.B}}">x</a>"#, TemplateKind::Html);
    assert_eq!(
        renderer
            .render(&map(&[
                ("A", Value::Str("/p?q".into())),
                ("B", Value::Str("a&b c".into())),
            ]))
            .unwrap(),
        r#"<a href="/p?qa&amp;b%20c">x</a>"#
    );

    // A literal `?` between the actions does switch the part.
    let renderer = TemplateRegistry::new()
        .load_string_with_kind(r#"<a href="/p?{{.A}}&b={{.B}}">x</a>"#, TemplateKind::Html);
    assert_eq!(
        renderer
            .render(&map(&[
                ("A", Value::Str("a&b".into())),
                ("B", Value::Str("c=d&e".into())),
            ]))
            .unwrap(),
        r#"<a href="/p?a%26b&b=c%3dd%26e">x</a>"#
    );
}

#[test]
fn html_kind_css_url_matches_go_normalization() {
    // Go vector: inside `url(...)` (quoted or not) at the start of the URL the
    // value is URL-filtered and then normalized (not HTML-escaped) when the
    // template is a `<style>` body. Quotes, spaces, parens and non-ASCII bytes
    // are percent-encoded while `&`, `+`, `=`, `?` and `/` survive.
    for (value, encoded) in [
        ("a b", "a%20b"),
        ("\"x\"", "%22x%22"),
        ("'x'", "%27x%27"),
        ("é", "%c3%a9"),
        ("%20", "%20"),
        ("a&b", "a&b"),
        ("a+b", "a+b"),
        ("a?b=c", "a?b=c"),
        ("a)b", "a%29b"),
        ("a/b", "a/b"),
    ] {
        assert_eq!(
            render_html(r#"<style>.x{background:url("{{.V}}")}</style>"#, value),
            format!(r#"<style>.x{{background:url("{encoded}")}}</style>"#),
            "double-quoted url value {value:?}"
        );
        assert_eq!(
            render_html(r#"<style>.x{background:url('{{.V}}')}</style>"#, value),
            format!(r#"<style>.x{{background:url('{encoded}')}}</style>"#),
            "single-quoted url value {value:?}"
        );
        assert_eq!(
            render_html("<style>.x{background:url({{.V}})}</style>", value),
            format!("<style>.x{{background:url({encoded})}}</style>"),
            "unquoted url value {value:?}"
        );
    }

    // Unsafe schemes are still replaced by the URL failsafe at the start of a
    // CSS URL, in every quoting form.
    for source in [
        r#"<style>.x{background:url("{{.V}}")}</style>"#,
        r#"<style>.x{background:url('{{.V}}')}</style>"#,
        "<style>.x{background:url({{.V}})}</style>",
    ] {
        for value in ["javascript:alert(1)", "data:text/html,x", "vbscript:x"] {
            let rendered = render_html(source, value);
            assert!(
                rendered.contains("#ZgotmplZ"),
                "{source} / {value}: {rendered}"
            );
            assert!(
                !rendered.contains("javascript") && !rendered.contains("vbscript"),
                "{source} / {value}: {rendered}"
            );
        }
    }
}

#[test]
fn html_kind_css_url_in_style_attribute_gets_attribute_escaper() {
    // Go vector: a `style` attribute runs the URL normalization first and then
    // the attribute escaper (`&` -> `&amp;`, `+` -> `&#43;`).
    for (value, encoded) in [
        ("a b", "a%20b"),
        ("a&b", "a&amp;b"),
        ("a+b", "a&#43;b"),
        ("\"x\"", "%22x%22"),
        ("é", "%c3%a9"),
    ] {
        assert_eq!(
            render_html(r#"<div style="background:url('{{.V}}')">x</div>"#, value),
            format!(r#"<div style="background:url('{encoded}')">x</div>"#),
            "quoted style attribute value {value:?}"
        );
    }

    // Unquoted style attributes also get Go's no-space escaper.
    for (value, encoded) in [
        ("a b", "a%20b"),
        ("a+b", "a&#43;b"),
        ("a=b", "a&#61;b"),
        ("a&b", "a&amp;b"),
    ] {
        assert_eq!(
            render_html("<div style=background:url({{.V}})>x</div>", value),
            format!("<div style=background:url({encoded})>x</div>"),
            "unquoted style attribute value {value:?}"
        );
    }
}

#[test]
fn html_kind_css_url_parts_select_escaper() {
    // Query and fragment parts use Go's `urlEscaper`.
    for (value, expected) in [
        ("a&b", "a%26b"),
        ("%20", "%2520"),
        ("é", "%c3%a9"),
        ("a?b", "a%3fb"),
        ("a b", "a%20b"),
    ] {
        assert_eq!(
            render_html(r#"<style>.x{background:url("/p?q={{.V}}")}</style>"#, value),
            format!(r#"<style>.x{{background:url("/p?q={expected}")}}</style>"#),
            "css query value {value:?}"
        );
        assert_eq!(
            render_html(r#"<style>.x{background:url("/p#{{.V}}")}</style>"#, value),
            format!(r#"<style>.x{{background:url("/p#{expected}")}}</style>"#),
            "css fragment value {value:?}"
        );
    }

    // The scheme/authority/path part only normalizes, and is not URL-filtered.
    for (value, expected) in [
        ("a&b", "a&b"),
        ("a?b", "a?b"),
        ("%20", "%20"),
        ("é", "%c3%a9"),
        ("a b", "a%20b"),
        ("javascript:alert(1)", "javascript:alert%281%29"),
    ] {
        assert_eq!(
            render_html(r#"<style>.x{background:url("/p/{{.V}}")}</style>"#, value),
            format!(r#"<style>.x{{background:url("/p/{expected}")}}</style>"#),
            "css path value {value:?}"
        );
    }

    // A `style` attribute adds the attribute escaper after the URL escaper.
    assert_eq!(
        render_html(
            r#"<div style="background:url('/p?q={{.V}}')">x</div>"#,
            "a&b"
        ),
        r#"<div style="background:url('/p?q=a%26b')">x</div>"#
    );
}

#[test]
fn html_kind_css_url_parts_persist_like_go_analyzer() {
    // Go quirk replicated for parity: the URL part committed by an action in a
    // `url(...)` survives the closing quote/paren, so a later action in the
    // same `<style>` body (another `url(...)` or a CSS string) still sees it.
    // Go's analyzer is context-insensitive here, so the second URL starts at
    // `PreQuery` and is normalized instead of URL-filtered.
    let registry = TemplateRegistry::new();
    let leaked = registry.load_string_with_kind(
        r#"<style>.a{background:url("/p{{.A}}")}.b{background:url({{.B}})}</style>"#,
        TemplateKind::Html,
    );
    assert_eq!(
        leaked
            .render(&map(&[
                ("A", Value::Str("x".into())),
                ("B", Value::Str("javascript:alert(1)".into())),
            ]))
            .unwrap(),
        r#"<style>.a{background:url("/px")}.b{background:url(javascript:alert%281%29)}</style>"#
    );

    // The same committed part switches a following CSS string to the URL
    // escaper (Go treats CSS strings as conservatively URL-like).
    let css_string = registry.load_string_with_kind(
        r#"<style>.a{background:url("/p?q{{.A}}")} .b{content:"{{.B}}"}</style>"#,
        TemplateKind::Html,
    );
    assert_eq!(
        css_string
            .render(&map(&[
                ("A", Value::Str("x".into())),
                ("B", Value::Str("a&b c:d".into())),
            ]))
            .unwrap(),
        r#"<style>.a{background:url("/p?qx")} .b{content:"a%26b%20c%3ad"}</style>"#
    );

    // Without a committed part the CSS string is URL-filtered, so a colon
    // still triggers the failsafe word.
    let filtered = registry.load_string_with_kind(
        r#"<style>.a{background:url("/p")} .b{content:"{{.B}}"}</style>"#,
        TemplateKind::Html,
    );
    assert_eq!(
        filtered
            .render(&map(&[("B", Value::Str("a&b c:d".into()))]))
            .unwrap(),
        r##"<style>.a{background:url("/p")} .b{content:"#ZgotmplZ"}</style>"##
    );
}

#[test]
fn html_kind_quoted_attributes_escape_plus_like_go() {
    // Go vector: `attrEscaper` uses `htmlReplacementTable`, which encodes `+`
    // as `&#43;` in quoted attribute values.
    assert_eq!(
        render_html(r#"<div class="{{.V}}">x</div>"#, "a+b"),
        r#"<div class="a&#43;b">x</div>"#
    );
    assert_eq!(
        render_html(r#"<div title='{{.V}}'>x</div>"#, "+"),
        r#"<div title='&#43;'>x</div>"#
    );
    assert_eq!(
        render_html(r#"<a href="{{.V}}">x</a>"#, "a+b"),
        r#"<a href="a&#43;b">x</a>"#
    );
    assert_eq!(
        render_html(r#"<img srcset="{{.V}}">"#, "a+b.png 1x"),
        r#"<img srcset="a&#43;b.png 1x">"#
    );
    assert_eq!(
        render_html(r#"<div style="color:{{.V}}">x</div>"#, "a+b"),
        r#"<div style="color:a&#43;b">x</div>"#
    );
    // Unquoted attributes already encoded it.
    assert_eq!(
        render_html("<div class={{.V}}>x</div>", "a+b"),
        "<div class=a&#43;b>x</div>"
    );
    // A quoted event handler: `jsValEscaper` leaves `+` alone and the
    // attribute escaper then encodes it, matching Go.
    assert_eq!(
        render_html(r#"<button onclick="x({{.V}})">x</button>"#, "a+b"),
        r#"<button onclick="x(&#34;a&#43;b&#34;)">x</button>"#
    );
    // NUL in a quoted attribute becomes U+FFFD (also Go's table).
    assert_eq!(
        render_html(r#"<div class="{{.V}}">x</div>"#, "a\0b"),
        "<div class=\"a\u{fffd}b\">x</div>"
    );

    // Text context uses Go's `htmlReplacementTable`, which encodes `+`
    // (`text/action-plus` in the Go corpus).
    assert_eq!(render_html("<p>{{.V}}</p>", "a+b"), "<p>a&#43;b</p>");
    assert_eq!(render_html("<p>{{.V}}</p>", "+"), "<p>&#43;</p>");
}
