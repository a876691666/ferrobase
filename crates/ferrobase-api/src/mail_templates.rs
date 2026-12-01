//! Rendering helpers for the auth email templates.
//!
//! Ports the subset of `mails/record.go` + `core/collection_model_auth_options.go`
//! needed by `POST /api/settings/test/email`: placeholder substitution,
//! `{RECORD:<field>}` values and PocketBase's HTML layout wrapper.

use std::collections::BTreeMap;

use ferrobase_schema::{Collection, EmailTemplate, FieldType};

/// Wraps a rendered email body in PocketBase's `mails/templates.Layout`.
pub(crate) fn layout(body: &str) -> String {
    format!("{LAYOUT_HEAD}{body}{LAYOUT_TAIL}")
}

// PocketBase's `mails/templates.Layout` starts with a newline (Go raw string
// literal), so the HTML part of every mail begins with a blank line.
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

    #[test]
    fn escapes_like_go() {
        assert_eq!(
            escape_html(r#"<b>"Tom" & Jerry's</b>"#),
            "&lt;b&gt;&#34;Tom&#34; &amp; Jerry&#39;s&lt;/b&gt;"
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
        assert!(layout(&body).contains(&body));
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
