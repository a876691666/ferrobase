//! Rendering helpers for the auth email templates.
//!
//! Ports the subset of `mails/record.go` + `core/collection_model_auth_options.go`
//! needed by `POST /api/settings/test/email`: placeholder substitution,
//! `{RECORD:<field>}` values and PocketBase's HTML layout wrapper.
//!
//! PocketBase uses two different mechanisms here and Ferrobase keeps them
//! separate:
//!
//! * the per-collection subject/body is plain `strings.ReplaceAll` placeholder
//!   substitution and is **never** parsed as a template;
//! * the fixed layout is a `text/template` program (`mails/templates.Layout`
//!   plus `mails/templates.HTMLBody`) that is rendered through
//!   `ferrobase_template`.
//!
//! Go injects the substituted body as `template.HTML(rawBody)`, so it is
//! inserted verbatim with no contextual escaping. The rendered bytes must stay
//! identical to PocketBase's (and to the previous `format!` concatenation).

use std::collections::BTreeMap;
use std::sync::OnceLock;

use ferrobase_schema::{Collection, EmailTemplate, FieldType};
use ferrobase_template::{Renderer, TemplateError, TemplateRegistry, Value};

// PocketBase's `mails/templates.Layout` starts with a newline (Go raw string
// literal), so the HTML part of every mail begins with a blank line. The
// `{{template "content" .}}` action sits between [`LAYOUT_HEAD`] and
// [`LAYOUT_TAIL`]; together they are the exact layout source.
const LAYOUT_HEAD: &str = r#"
<!DOCTYPE html PUBLIC "-//W3C//DTD XHTML 1.0 Strict//EN" "http://www.w3.org/TR/xhtml1/DTD/xhtml1-strict.dtd">
<html xmlns="http://www.w3.org/1999/xhtml">
<head>
    <meta http-equiv="Content-Type" content="text/html; charset=UTF-8" />
    <meta name="viewport" content="width=device-width,initial-scale=1" />
    <style>
        body, html {
            padding: 0;
            margin: 0;
            border: 0;
            color: #16161a;
            background: #fff;
            font-size: 14px;
            line-height: 20px;
            font-weight: normal;
            font-family: Source Sans Pro, sans-serif, emoji;
        }
        body {
            padding: 20px 30px;
        }
        strong {
            font-weight: bold;
        }
        em, i {
            font-style: italic;
        }
        p {
            display: block;
            margin: 10px 0;
            font-family: inherit;
        }
        small {
            font-size: 12px;
            line-height: 16px;
        }
        hr {
            display: block;
            height: 1px;
            border: 0;
            width: 100%;
            background: #e1e6ea;
            margin: 10px 0;
        }
        a {
            color: inherit;
        }
        .hidden {
            display: none !important;
        }
        .btn {
            display: inline-block;
            vertical-align: top;
            border: 0;
            cursor: pointer;
            color: #fff !important;
            background: #16161a !important;
            text-decoration: none !important;
            line-height: 40px;
            width: auto;
            min-width: 150px;
            text-align: center;
            padding: 0 20px;
            margin: 5px 0;
            font-family: Source Sans Pro, sans-serif, emoji;
            font-size: 14px;
            font-weight: bold;
            border-radius: 6px;
            box-sizing: border-box;
        }
    </style>
</head>
<body>
    "#;

const LAYOUT_TAIL: &str = r#"
</body>
</html>
"#;

/// PocketBase's `mails/templates.Layout` content action.
///
/// [`LAYOUT_HEAD`] + this action + [`LAYOUT_TAIL`] is the exact Go raw string
/// from `mails/templates/layout.go`, pinned by
/// `tests/fixtures/mail/layout_source.html`.
const CONTENT_ACTION: &str = r#"{{template "content" .}}"#;

/// PocketBase's `mails/templates.HTMLBody`.
///
/// It defines the `content` template invoked by [`CONTENT_ACTION`], so the
/// substituted body is inserted verbatim (Go's `template.HTML`), with no
/// contextual escaping.
pub const HTML_BODY: &str = r#"{{define "content"}}{{.HTMLContent}}{{end}}"#;

/// The complete, fixed layout program.
///
/// PocketBase parses `Layout` and `HTMLBody` into one template set.
/// `{{define}}` emits no output, so concatenating both sources is equivalent
/// to Go's successive `Parse` calls while letting the registry cache a single
/// renderer.
fn layout_source() -> String {
    [LAYOUT_HEAD, CONTENT_ACTION, LAYOUT_TAIL, HTML_BODY].concat()
}

/// An application-owned template engine for the fixed mail layout.
///
/// The engine owns its [`TemplateRegistry`]; there is no global function or
/// template map, so plugins and embedders can create independent instances
/// without leaking state into each other. The built-in mail path shares the
/// process-wide engine returned by [`mail_template_engine`].
///
/// Rendering inserts the body as raw HTML (`template.HTML(rawBody)` in Go):
/// user-supplied bodies are never parsed as templates.
pub struct MailTemplateEngine {
    registry: TemplateRegistry,
    renderer: Renderer,
}

impl MailTemplateEngine {
    /// Compiles the fixed layout into a reusable renderer.
    pub fn new() -> Self {
        let registry = TemplateRegistry::new();
        let renderer = registry.load_string(&layout_source());
        assert!(
            !renderer.has_deferred_error(),
            "the fixed mail layout template failed to parse"
        );
        Self { registry, renderer }
    }

    /// The engine's function/template registry.
    ///
    /// Adding functions after construction does not change the already
    /// compiled layout (renderers snapshot their function map), but the
    /// registry can be used to load additional templates.
    pub fn registry(&self) -> &TemplateRegistry {
        &self.registry
    }

    /// The cached layout renderer.
    ///
    /// Clones share the compiled program; [`Renderer::ptr_eq`] reports cache
    /// identity.
    pub fn renderer(&self) -> &Renderer {
        &self.renderer
    }

    /// Renders the fixed layout around `body`.
    pub fn render(&self, body: &str) -> Result<String, TemplateError> {
        self.renderer.render(&html_content(body))
    }
}

impl Default for MailTemplateEngine {
    fn default() -> Self {
        Self::new()
    }
}

/// Builds the layout data with `HTMLContent` marked as raw HTML.
///
/// This is the Rust equivalent of Go's `template.HTML(rawBody)`; it makes the
/// raw-value intent explicit and keeps the engine reusable for extensions.
pub fn html_content(body: &str) -> Value {
    Value::Map([("HTMLContent".to_owned(), Value::Html(body.to_owned()))].into())
}

/// The process-wide engine used by the built-in mail path.
///
/// The layout is compiled once on first use and shared by every mail. The
/// template is fixed, so a parse/render failure here is a programming error.
pub fn mail_template_engine() -> &'static MailTemplateEngine {
    static ENGINE: OnceLock<MailTemplateEngine> = OnceLock::new();
    ENGINE.get_or_init(MailTemplateEngine::new)
}

/// Returns the built-in engine's template registry.
///
/// Extensions may load their own templates through it. Mutating the function
/// map does not retroactively change the already compiled layout.
pub fn layout_registry() -> &'static TemplateRegistry {
    mail_template_engine().registry()
}

/// Returns the compiled renderer for the fixed mail layout.
pub fn layout_renderer() -> &'static Renderer {
    mail_template_engine().renderer()
}

/// Renders the fixed PocketBase layout around a substituted email body.
///
/// `body` is inserted raw; it is never parsed as a template. The result is
/// byte-identical to PocketBase's `text/template` output for the fixed layout.
pub fn render_layout(body: &str) -> Result<String, TemplateError> {
    mail_template_engine().render(body)
}

/// Wraps a rendered email body in PocketBase's `mails/templates.Layout`.
///
/// The fixed layout is infallible in practice; a failure here means the
/// built-in template constants were corrupted.
pub(crate) fn layout(body: &str) -> String {
    render_layout(body)
        .unwrap_or_else(|error| panic!("the fixed mail layout failed to render: {error}"))
}

/// Resolves `{PLACEHOLDER}` tokens in the template subject and body.
pub(crate) fn render(
    template: &EmailTemplate,
    placeholders: &BTreeMap<String, String>,
) -> (String, String) {
    let mut subject = template.subject.clone();
    let mut body = template.body.clone();
    for (key, value) in placeholders {
        subject = subject.replace(key, value);
        body = body.replace(key, value);
    }
    (subject, body)
}

/// Builds the default `{APP_NAME}` / `{APP_URL}` placeholders.
pub(crate) fn system_placeholders(app_name: &str, app_url: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("{APP_NAME}".to_owned(), app_name.to_owned()),
        ("{APP_URL}".to_owned(), app_url.to_owned()),
    ])
}

/// Builds `{RECORD:<field>}` placeholders exactly like `resolveEmailTemplate`.
///
/// Hidden fields are skipped. Non-scalar field types are HTML-escaped, and the
/// `email` field always carries the test recipient (matching Go's
/// `record.SetEmail(form.Email)` after the generic test values were set).
pub(crate) fn record_placeholders(
    collection: &Collection,
    email: &str,
) -> BTreeMap<String, String> {
    let mut placeholders = BTreeMap::new();
    for field in &collection.fields {
        if field.hidden {
            continue;
        }
        let value = if field.name == "email" {
            email.to_owned()
        } else {
            format!("__pb_test_{}__", field.name)
        };
        let value = if matches!(
            field.field_type,
            FieldType::Autodate | FieldType::Date | FieldType::Bool | FieldType::Number
        ) {
            value
        } else {
            escape_html(&value)
        };
        placeholders.insert(format!("{{RECORD:{}}}", field.name), value);
    }
    placeholders
}

/// Builds `{RECORD:<field>}` placeholders from a persisted auth record.
///
/// Mirrors `resolveEmailTemplate` for real (non-test) mails: hidden fields are
/// skipped, values come from `Record.GetString` and non-scalar field types are
/// HTML-escaped (dates, bools and numbers are inserted verbatim, like Go's
/// `nonescapeTypes`).
pub(crate) fn record_placeholders_from_record(
    collection: &Collection,
    record: &serde_json::Map<String, serde_json::Value>,
) -> BTreeMap<String, String> {
    let mut placeholders = BTreeMap::new();
    for field in &collection.fields {
        if field.hidden {
            continue;
        }
        let value = go_string(record.get(&field.name));
        let value = if matches!(
            field.field_type,
            FieldType::Autodate | FieldType::Date | FieldType::Bool | FieldType::Number
        ) {
            value
        } else {
            escape_html(&value)
        };
        placeholders.insert(format!("{{RECORD:{}}}", field.name), value);
    }
    placeholders
}

/// PocketBase's `Record.GetString` (`spf13/cast.ToString`) for a record value.
fn go_string(value: Option<&serde_json::Value>) -> String {
    fn render(value: &serde_json::Value) -> String {
        match value {
            serde_json::Value::Null => String::new(),
            serde_json::Value::Bool(value) => value.to_string(),
            serde_json::Value::Number(value) => value.to_string(),
            serde_json::Value::String(value) => value.clone(),
            // `fmt.Sprintf("%v", slice)` joins the elements with spaces.
            serde_json::Value::Array(items) => {
                let inner = items.iter().map(render).collect::<Vec<_>>().join(" ");
                format!("[{inner}]")
            }
            // `fmt` prints maps sorted by key as `map[k:v ...]`.
            serde_json::Value::Object(map) => {
                let mut entries = map.iter().collect::<Vec<_>>();
                entries.sort_by_key(|(key, _)| key.as_str());
                let inner = entries
                    .into_iter()
                    .map(|(key, value)| format!("{key}:{}", render(value)))
                    .collect::<Vec<_>>()
                    .join(" ");
                format!("map[{inner}]")
            }
        }
    }

    value.map(render).unwrap_or_default()
}

/// Escapes the five characters Go's `html.EscapeString` handles.
pub(crate) fn escape_html(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&#34;"),
            '\'' => escaped.push_str("&#39;"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// PocketBase's `types.NowDateTime().String()` (`YYYY-MM-DD HH:MM:SS.sssZ`).
pub(crate) fn now_datetime() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%d %H:%M:%S%.3fZ")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrobase_schema::Collection;

    // Golden bytes captured from the pre-registry implementation
    // (`format!("{LAYOUT_HEAD}{body}{LAYOUT_TAIL}")`), which was itself
    // byte-identical to PocketBase v0.42.3's text/template output.
    const EMPTY_GOLDEN: &str = include_str!("../tests/fixtures/mail/layout_empty.html");
    const UNICODE_GOLDEN: &str = include_str!("../tests/fixtures/mail/layout_unicode.html");
    const HTML_GOLDEN: &str = include_str!("../tests/fixtures/mail/layout_html.html");
    const BRACES_GOLDEN: &str = include_str!("../tests/fixtures/mail/layout_braces.html");
    const MULTILINE_GOLDEN: &str = include_str!("../tests/fixtures/mail/layout_multiline.html");

    #[test]
    fn escapes_like_go() {
        assert_eq!(
            escape_html(r#"<b>"Tom" & Jerry's</b>"#),
            "&lt;b&gt;&#34;Tom&#34; &amp; Jerry&#39;s&lt;/b&gt;"
        );
    }

    #[test]
    fn layout_source_matches_captured_pocketbase_bytes() {
        let source = [LAYOUT_HEAD, CONTENT_ACTION, LAYOUT_TAIL].concat();

        // Exact `mails/templates.Layout` bytes from the upstream Go source.
        assert_eq!(
            source,
            include_str!("../tests/fixtures/mail/layout_source.html")
        );
        // The layout is fixed: the only action is the content invocation.
        assert_eq!(source.matches(CONTENT_ACTION).count(), 1);
        assert_eq!(source.matches("{{").count(), 1);

        assert_eq!(HTML_BODY, r#"{{define "content"}}{{.HTMLContent}}{{end}}"#);
        assert!(!layout_renderer().has_deferred_error());
    }

    #[test]
    fn rendered_layout_matches_golden_bytes() {
        let cases = [
            ("empty", "", EMPTY_GOLDEN),
            ("unicode", "<p>Héllo — 世界 🌍</p>", UNICODE_GOLDEN),
            (
                "html",
                r#"<div class="x">&amp; already & raw</div>"#,
                HTML_GOLDEN,
            ),
            (
                "braces",
                "literal {{.HTMLContent}} and {{ PLAIN }} and {APP_NAME}",
                BRACES_GOLDEN,
            ),
            (
                "multiline",
                "<p>line one</p>\n<p>line two</p>\r\n<p>line three</p>",
                MULTILINE_GOLDEN,
            ),
        ];

        for (name, body, golden) in cases {
            let rendered = render_layout(body).unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(rendered, golden, "{name}");
            // The old implementation remains the in-test oracle.
            assert_eq!(
                rendered,
                format!("{LAYOUT_HEAD}{body}{LAYOUT_TAIL}"),
                "{name}"
            );
        }

        // Blank first line from Go's raw string literal and no trailing action.
        let empty = render_layout("").unwrap();
        assert!(empty.starts_with('\n'));
        assert!(empty.ends_with("</html>\n"));
    }

    #[test]
    fn body_is_injected_raw_and_never_evaluated() {
        let body =
            r#"literal {{.HTMLContent}} and {{template "content" .}} and {{no_such_function}}"#;
        let rendered = render_layout(body).unwrap();

        // If the body had been parsed, the template action would recurse or
        // the unknown function would fail the render.
        assert!(rendered.contains(body), "{rendered}");
        assert!(!rendered.contains("{{define"));
    }

    #[test]
    fn html_content_marks_the_body_as_raw() {
        let data = html_content("<script>alert('&')</script>");
        let map = data.as_map().expect("layout data is a map");
        assert_eq!(
            map.get("HTMLContent"),
            Some(&Value::Html("<script>alert('&')</script>".to_owned()))
        );

        let rendered = render_layout("<script>alert('&')</script>").unwrap();
        assert!(
            rendered.contains("<script>alert('&')</script>"),
            "{rendered}"
        );
    }

    #[test]
    fn layout_registry_caches_the_compiled_layout() {
        let engine = mail_template_engine();
        assert!(engine.renderer().ptr_eq(layout_renderer()));
        assert_eq!(engine.renderer().id(), layout_renderer().id());
        assert_eq!(
            engine.renderer().source_key(),
            layout_renderer().source_key()
        );

        // Loading the same source through the shared registry returns the
        // cached program, so the layout is only parsed once.
        let cached = layout_registry().load_string(&layout_source());
        assert!(cached.ptr_eq(layout_renderer()));

        // A separate application-owned engine compiles independently but
        // produces the same bytes.
        let other = MailTemplateEngine::new();
        assert!(!engine.renderer().ptr_eq(other.renderer()));
        assert_eq!(
            other.render("<p>x</p>").unwrap(),
            render_layout("<p>x</p>").unwrap()
        );
    }

    #[test]
    fn replaces_all_placeholders_in_subject_and_body() {
        let template = EmailTemplate {
            subject: "Hello {APP_NAME}".to_owned(),
            body: "<p>{APP_NAME} at {APP_URL} {TOKEN}</p>".to_owned(),
        };
        let placeholders = BTreeMap::from([
            ("{APP_NAME}".to_owned(), "Acme".to_owned()),
            ("{APP_URL}".to_owned(), "http://localhost".to_owned()),
            ("{TOKEN}".to_owned(), "abc".to_owned()),
        ]);
        let (subject, body) = render(&template, &placeholders);
        assert_eq!(subject, "Hello Acme");
        assert_eq!(body, "<p>Acme at http://localhost abc</p>");
        assert_eq!(layout(&body), render_layout(&body).unwrap());
        assert!(layout(&body).contains(&body));
    }

    #[test]
    fn per_collection_placeholder_body_is_injected_raw() {
        let template = EmailTemplate {
            subject: "Welcome {APP_NAME}".to_owned(),
            body: "<p>{APP_NAME} left {{.HTMLContent}} and {{RAW}} untouched</p>".to_owned(),
        };
        let placeholders = BTreeMap::from([("{APP_NAME}".to_owned(), "Acme".to_owned())]);

        let (subject, body) = render(&template, &placeholders);
        let html = layout(&body);

        // Placeholder substitution happened, but the remaining braces were
        // not evaluated by the layout engine.
        assert_eq!(subject, "Welcome Acme");
        assert!(
            html.contains("<p>Acme left {{.HTMLContent}} and {{RAW}} untouched</p>"),
            "{html}"
        );
    }

    #[test]
    fn record_placeholders_skip_hidden_and_escape_values() {
        let mut collection = Collection::new_auth("users");
        collection
            .fields
            .push(ferrobase_schema::Field::text("nickname"));
        collection
            .fields
            .push(ferrobase_schema::Field::text("secret").with_hidden(true));

        let values = record_placeholders(&collection, "test@example.com");
        assert_eq!(
            values.get("{RECORD:email}").map(String::as_str),
            Some("test@example.com")
        );
        assert_eq!(
            values.get("{RECORD:nickname}").map(String::as_str),
            Some("__pb_test_nickname__")
        );
        assert!(!values.contains_key("{RECORD:secret}"));
    }
}
