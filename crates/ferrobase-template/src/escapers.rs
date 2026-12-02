//! Port of the Go 1.26.4 `html/template` escapers and attribute tables.
//!
//! This is the escaper half of `docs/rfc/0005-template-context-parser.md`: the
//! value escapers from the Go standard library. It is a literal port of
//! `src/html/template/{html,js,css,url,attr,content}.go` as of `go1.26.4`; the
//! Go source anchors are named per function so a later Go upgrade can be diffed
//! mechanically.
//!
//! # Contract
//!
//! Every escaper takes a [`Value`] and returns the `String` Go would write,
//! which is what RFC 0005 calls `fn(&Value) -> Value` with the type
//! erasure dropped. [`stringify`] is the port of Go's `stringify`: a single
//! [`Value::Html`] is content type [`ContentType::Html`] (Go's
//! `template.HTML`), every other value is [`ContentType::Plain`] and renders
//! through `fmt.Sprint` semantics, except that [`Value::Null`] becomes `""`
//! because Go's `stringify` skips untyped nil (issue 25875). That single line
//! is what closes RFC 0005 gap G20 for the escapers; the escape pass inherits
//! it.
//!
//! `Value` has no `HTMLAttr`/`CSS`/`JS`/`JSStr`/`URL`/`Srcset` variants
//! (RFC 0005 §3.6 rejects widening the public enum), so the corresponding
//! content-type fast paths are ported and documented but unreachable from the
//! crate's own data model: `ContentType` exists so [`attr_type`] and the escape
//! pass's escaper selection can talk about them.
//!
//! # Deliberate omissions
//!
//! * `nextJSCtx` and the `jsCtx`/`context` machinery belong to
//!   [`crate::transition`]; they are not needed to escape a value.
//! * Go's variadic escaper argument list collapses to one value: a template
//!   action always evaluates one pipeline value.
//! * Byte-level invalid UTF-8 is unrepresentable in a Rust `&str`. Go passes
//!   such bytes through unchanged; the equivalent inputs (`"foo\xA0bar"` in
//!   `js_test.go`) are therefore not ported.
//! * `stripTags` is a self-contained port of the subset of `transition.go` that
//!   it uses. [`crate::transition`] could replace it; outputs are identical on
//!   the Go vectors.
//! * Types with a custom `json.Marshaler` do not exist here, so
//!   `jsValEscaper`'s marshal-error branch is only reachable for `NaN`/`±Inf`.
//!
//! # Integration
//!
//! [`crate::escape`] attaches an ordered `Vec<Escaper>` to every rewritten
//! action (RFC 0005 §3.2 A2, the internal mirror IR) and [`crate::render`]
//! calls [`Escaper::apply`] on the evaluated value when it emits that action.

// Ported for parity with Go's escaper sources: `ends_with_css_keyword` and
// `decode_last_rune` have no caller outside the ported vector tests, and
// `ContentType::go_name` only feeds test failure messages.
#![allow(dead_code)]

use crate::value::Value;

/// Go's `filterFailsafe`: the innocuous word emitted instead of an unsafe value.
pub const FILTER_FAILSAFE: &str = "ZgotmplZ";

/// Go's `contentType`, as returned by [`stringify`] and [`attr_type`].
///
/// Only [`ContentType::Plain`] and [`ContentType::Html`] are reachable from a
/// [`Value`]; the rest mirror `content.go` so the attribute table can describe
/// what each attribute's value must be escaped as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentType {
    /// A plain string, escaped by the escaper for its context.
    Plain,
    /// `template.CSS`: known-safe CSS, passed through by `cssValueFilter`.
    Css,
    /// `template.HTML`: known-safe HTML; [`Value::Html`] is this type.
    Html,
    /// `template.HTMLAttr`: known-safe HTML attribute, passed through by
    /// `htmlNameFilter`.
    HtmlAttr,
    /// `template.JS`: known-safe JavaScript expression, passed through by
    /// `jsValEscaper`.
    Js,
    /// `template.JSStr`: known-safe JavaScript string body.
    JsStr,
    /// `template.URL`: known-safe URL, bypasses `urlFilter`.
    Url,
    /// `template.Srcset`: known-safe `srcset` attribute.
    Srcset,
    /// Not a content type: an attribute whose value affects how content or
    /// messages are interpreted ("unsafe" in `attr.go`). Never produced by
    /// [`stringify`].
    Unsafe,
}

impl ContentType {
    /// The Go identifier, for test failure messages.
    pub fn go_name(self) -> &'static str {
        match self {
            Self::Plain => "contentTypePlain",
            Self::Css => "contentTypeCSS",
            Self::Html => "contentTypeHTML",
            Self::HtmlAttr => "contentTypeHTMLAttr",
            Self::Js => "contentTypeJS",
            Self::JsStr => "contentTypeJSStr",
            Self::Url => "contentTypeURL",
            Self::Srcset => "contentTypeSrcset",
            Self::Unsafe => "contentTypeUnsafe",
        }
    }
}

/// Port of Go's `stringify`: the string form of a value and its content type.
///
/// Unlike `Value::to_output_string`, `Null` becomes `""` rather than
/// `<no value>`, because Go's `stringify` skips untyped nil arguments.
pub fn stringify(value: &Value) -> (String, ContentType) {
    match value {
        Value::Html(text) => (text.clone(), ContentType::Html),
        Value::Str(text) => (text.clone(), ContentType::Plain),
        Value::Null => (String::new(), ContentType::Plain),
        other => (other.to_fmt_string(), ContentType::Plain),
    }
}

// ---------------------------------------------------------------------------
// attr.go: the attribute-type table and heuristics (RFC 0005 gap G21).
// ---------------------------------------------------------------------------

/// Port of Go's `attrType`: a conservative guess at how an attribute's value is
/// interpreted. `name` must already be lower case, as in `transition.go`.
///
/// The table is frozen at Go 1.26.4; diff `attr.go` when the Go pin moves.
pub fn attr_type(name: &str) -> ContentType {
    let name = if let Some(rest) = name.strip_prefix("data-") {
        // Strip data- so the heuristics below also apply to data attributes.
        rest
    } else if let Some((prefix, short)) = name.split_once(':') {
        if prefix == "xmlns" {
            return ContentType::Url;
        }
        // Treat svg:href and xlink:href as href below.
        short
    } else {
        name
    };
    if let Some(kind) = attr_type_map(name) {
        return kind;
    }
    // Partial event handler names are script.
    if name.starts_with("on") {
        return ContentType::Js;
    }
    // Custom attributes such as data-url or g:tweetUrl often hold a URL.
    if name.contains("src") || name.contains("uri") || name.contains("url") {
        return ContentType::Url;
    }
    ContentType::Plain
}

/// The ported `attrTypeMap` (Go 1.26.4, `attr.go:19`), verbatim.
fn attr_type_map(name: &str) -> Option<ContentType> {
    use ContentType::{Css, Html, Plain, Srcset, Unsafe, Url};
    let kind = match name {
        "accept" => Plain,
        "accept-charset" => Unsafe,
        "action" => Url,
        "alt" => Plain,
        "archive" => Url,
        "async" => Unsafe,
        "autocomplete" => Plain,
        "autofocus" => Plain,
        "autoplay" => Plain,
        "background" => Url,
        "border" => Plain,
        "checked" => Plain,
        "cite" => Url,
        "challenge" => Unsafe,
        "charset" => Unsafe,
        "class" => Plain,
        "classid" => Url,
        "codebase" => Url,
        "cols" => Plain,
        "colspan" => Plain,
        "content" => Unsafe,
        "contenteditable" => Plain,
        "contextmenu" => Plain,
        "controls" => Plain,
        "coords" => Plain,
        "crossorigin" => Unsafe,
        "data" => Url,
        "datetime" => Plain,
        "default" => Plain,
        "defer" => Unsafe,
        "dir" => Plain,
        "dirname" => Plain,
        "disabled" => Plain,
        "draggable" => Plain,
        "dropzone" => Plain,
        "enctype" => Unsafe,
        "for" => Plain,
        "form" => Unsafe,
        "formaction" => Url,
        "formenctype" => Unsafe,
        "formmethod" => Unsafe,
        "formnovalidate" => Unsafe,
        "formtarget" => Plain,
        "headers" => Plain,
        "height" => Plain,
        "hidden" => Plain,
        "high" => Plain,
        "href" => Url,
        "hreflang" => Plain,
        "http-equiv" => Unsafe,
        "icon" => Url,
        "id" => Plain,
        "ismap" => Plain,
        "keytype" => Unsafe,
        "kind" => Plain,
        "label" => Plain,
        "lang" => Plain,
        "language" => Unsafe,
        "list" => Plain,
        "longdesc" => Url,
        "loop" => Plain,
        "low" => Plain,
        "manifest" => Url,
        "max" => Plain,
        "maxlength" => Plain,
        "media" => Plain,
        "mediagroup" => Plain,
        "method" => Unsafe,
        "min" => Plain,
        "multiple" => Plain,
        "name" => Plain,
        "novalidate" => Unsafe,
        "open" => Plain,
        "optimum" => Plain,
        "pattern" => Unsafe,
        "placeholder" => Plain,
        "poster" => Url,
        "profile" => Url,
        "preload" => Plain,
        "pubdate" => Plain,
        "radiogroup" => Plain,
        "readonly" => Plain,
        "rel" => Unsafe,
        "required" => Plain,
        "reversed" => Plain,
        "rows" => Plain,
        "rowspan" => Plain,
        "sandbox" => Unsafe,
        "spellcheck" => Plain,
        "scope" => Plain,
        "scoped" => Plain,
        "seamless" => Plain,
        "selected" => Plain,
        "shape" => Plain,
        "size" => Plain,
        "sizes" => Plain,
        "span" => Plain,
        "src" => Url,
        "srcdoc" => Html,
        "srclang" => Plain,
        "srcset" => Srcset,
        "start" => Plain,
        "step" => Plain,
        "style" => Css,
        "tabindex" => Plain,
        "target" => Plain,
        "title" => Plain,
        "type" => Unsafe,
        "usemap" => Url,
        "value" => Unsafe,
        "width" => Plain,
        "wrap" => Plain,
        "xmlns" => Url,
        _ => return None,
    };
    Some(kind)
}

/// Port of Go's `isJSType`: whether a `<script type=...>` MIME type is a
/// JavaScript container. Used by the escape pass's `attrScriptType` handling
/// (gap G10).
pub fn is_js_type(mime_type: &str) -> bool {
    let mime_type = mime_type
        .split_once(';')
        .map_or(mime_type, |(before, _)| before);
    let mime_type = mime_type.trim().to_lowercase();
    matches!(
        mime_type.as_str(),
        "" | "application/ecmascript"
            | "application/javascript"
            | "application/json"
            | "application/ld+json"
            | "application/x-ecmascript"
            | "application/x-javascript"
            | "module"
            | "text/ecmascript"
            | "text/javascript"
            | "text/javascript1.0"
            | "text/javascript1.1"
            | "text/javascript1.2"
            | "text/javascript1.3"
            | "text/javascript1.4"
            | "text/javascript1.5"
            | "text/jscript"
            | "text/livescript"
            | "text/x-ecmascript"
            | "text/x-javascript"
    )
}

// ---------------------------------------------------------------------------
// html.go: replacement tables and the HTML/RCDATA/attribute escapers.
// ---------------------------------------------------------------------------

/// Go's `htmlReplacementTable`: quoted attribute values and text nodes.
const HTML_REPLACEMENT: &[(u32, &str)] = &[
    (0x00, "\u{fffd}"),
    (0x22, "&#34;"),
    (0x26, "&amp;"),
    (0x27, "&#39;"),
    (0x2b, "&#43;"),
    (0x3c, "&lt;"),
    (0x3e, "&gt;"),
];

/// Go's `htmlNormReplacementTable`: like [`HTML_REPLACEMENT`] without `&`, to
/// avoid over-encoding entities that are already in trusted HTML.
const HTML_NORM_REPLACEMENT: &[(u32, &str)] = &[
    (0x00, "\u{fffd}"),
    (0x22, "&#34;"),
    (0x27, "&#39;"),
    (0x2b, "&#43;"),
    (0x3c, "&lt;"),
    (0x3e, "&gt;"),
];

/// Go's `htmlNospaceReplacementTable`: unquoted attribute values.
const HTML_NOSPACE_REPLACEMENT: &[(u32, &str)] = &[
    (0x00, "&#xfffd;"),
    (0x09, "&#9;"),
    (0x0a, "&#10;"),
    (0x0b, "&#11;"),
    (0x0c, "&#12;"),
    (0x0d, "&#13;"),
    (0x20, "&#32;"),
    (0x22, "&#34;"),
    (0x26, "&amp;"),
    (0x27, "&#39;"),
    (0x2b, "&#43;"),
    (0x3c, "&lt;"),
    (0x3d, "&#61;"),
    (0x3e, "&gt;"),
    (0x60, "&#96;"),
];

/// Go's `htmlNospaceNormReplacementTable`.
const HTML_NOSPACE_NORM_REPLACEMENT: &[(u32, &str)] = &[
    (0x00, "&#xfffd;"),
    (0x09, "&#9;"),
    (0x0a, "&#10;"),
    (0x0b, "&#11;"),
    (0x0c, "&#12;"),
    (0x0d, "&#13;"),
    (0x20, "&#32;"),
    (0x22, "&#34;"),
    (0x27, "&#39;"),
    (0x2b, "&#43;"),
    (0x3c, "&lt;"),
    (0x3d, "&#61;"),
    (0x3e, "&gt;"),
    (0x60, "&#96;"),
];

/// Look up a rune in one of the sparse replacement tables.
///
/// The tables are sorted by rune, so this is a binary search. Go's tables are
/// `[]string` indexed by rune with `""` marking "not replaced"; skipping the
/// empty entries is equivalent because the only other branch
/// ([`html_replacer`]'s U+FDD0..U+FDEF/U+FFF0..U+FFFF check) applies to runes
/// far above every table's last index.
fn lookup(table: &[(u32, &'static str)], rune: u32) -> Option<&'static str> {
    table
        .binary_search_by_key(&rune, |&(key, _)| key)
        .ok()
        .map(|index| table[index].1)
}

/// Port of Go's `htmlReplacer`.
///
/// `bad_runes` is Go's confusingly named flag: when `false` (unquoted
/// attributes only), noncharacters are escaped as `&#xNN;` because IE refuses
/// to allow them in unquoted attributes.
fn html_replacer(text: &str, table: &[(u32, &'static str)], bad_runes: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut written = 0usize;
    for (index, rune) in text.char_indices() {
        let code = rune as u32;
        if let Some(replacement) = lookup(table, code) {
            out.push_str(&text[written..index]);
            out.push_str(replacement);
            written = index + rune.len_utf8();
        } else if !bad_runes && is_noncharacter(code) {
            out.push_str(&text[written..index]);
            out.push_str(&format!("&#x{code:x};"));
            written = index + rune.len_utf8();
        }
    }
    out.push_str(&text[written..]);
    out
}

/// The noncharacter ranges Go's `htmlReplacer` escapes in unquoted attributes.
fn is_noncharacter(code: u32) -> bool {
    (0xfdd0..=0xfdef).contains(&code) || (0xfff0..=0xffff).contains(&code)
}

/// Go's `htmlEscaper`: HTML text.
pub fn html_escaper(value: &Value) -> String {
    let (text, content_type) = stringify(value);
    if content_type == ContentType::Html {
        return text;
    }
    html_replacer(&text, HTML_REPLACEMENT, true)
}

/// Go's `attrEscaper`: quoted attribute values.
pub fn attr_escaper(value: &Value) -> String {
    let (text, content_type) = stringify(value);
    if content_type == ContentType::Html {
        return html_replacer(&strip_tags(&text), HTML_NORM_REPLACEMENT, true);
    }
    html_replacer(&text, HTML_REPLACEMENT, true)
}

/// Go's `rcdataEscaper`: `<textarea>` and `<title>` bodies.
pub fn rcdata_escaper(value: &Value) -> String {
    let (text, content_type) = stringify(value);
    if content_type == ContentType::Html {
        return html_replacer(&text, HTML_NORM_REPLACEMENT, true);
    }
    html_replacer(&text, HTML_REPLACEMENT, true)
}

/// Go's `htmlNospaceEscaper`: unquoted attribute values.
pub fn html_nospace_escaper(value: &Value) -> String {
    let (text, content_type) = stringify(value);
    if text.is_empty() {
        return FILTER_FAILSAFE.to_owned();
    }
    if content_type == ContentType::Html {
        return html_replacer(&strip_tags(&text), HTML_NOSPACE_NORM_REPLACEMENT, false);
    }
    html_replacer(&text, HTML_NOSPACE_REPLACEMENT, false)
}

/// Go's `htmlNameFilter`: a valid attribute/tag name fragment.
///
/// Go additionally accepts a trusted `template.HTMLAttr` verbatim; `Value` has
/// no such variant, so that fast path is unreachable.
pub fn html_name_filter(value: &Value) -> String {
    let (text, content_type) = stringify(value);
    if content_type == ContentType::HtmlAttr {
        return text;
    }
    if text.is_empty() {
        // Avoid violating structure preservation: `<input checked {{.K}}={{.V}}>`
        // must not turn .V into the value of `checked`.
        return FILTER_FAILSAFE.to_owned();
    }
    let text = text.to_lowercase();
    if attr_type(&text) != ContentType::Plain {
        return FILTER_FAILSAFE.to_owned();
    }
    if !text
        .chars()
        .all(|rune| matches!(rune, '0'..='9' | 'a'..='z'))
    {
        return FILTER_FAILSAFE.to_owned();
    }
    text
}

/// Go's `commentEscaper`: comment content is dropped, whatever the value.
pub fn comment_escaper(_value: &Value) -> String {
    String::new()
}

// ---------------------------------------------------------------------------
// ---------------------------------------------------------------------------
// js.go: JavaScript escapers.
// ---------------------------------------------------------------------------

/// Go's `lowUnicodeReplacementTable`: C0 controls, used by every `replace`
/// escaper before its own table.
const LOW_UNICODE_REPLACEMENT: &[(u32, &str)] = &[
    (0x00, r"\u0000"),
    (0x01, r"\u0001"),
    (0x02, r"\u0002"),
    (0x03, r"\u0003"),
    (0x04, r"\u0004"),
    (0x05, r"\u0005"),
    (0x06, r"\u0006"),
    (0x07, r"\u0007"),
    (0x08, r"\u0008"),
    (0x09, r"\t"),
    (0x0a, r"\n"),
    (0x0b, r"\u000b"),
    (0x0c, r"\f"),
    (0x0d, r"\r"),
    (0x0e, r"\u000e"),
    (0x0f, r"\u000f"),
    (0x10, r"\u0010"),
    (0x11, r"\u0011"),
    (0x12, r"\u0012"),
    (0x13, r"\u0013"),
    (0x14, r"\u0014"),
    (0x15, r"\u0015"),
    (0x16, r"\u0016"),
    (0x17, r"\u0017"),
    (0x18, r"\u0018"),
    (0x19, r"\u0019"),
    (0x1a, r"\u001a"),
    (0x1b, r"\u001b"),
    (0x1c, r"\u001c"),
    (0x1d, r"\u001d"),
    (0x1e, r"\u001e"),
    (0x1f, r"\u001f"),
];

/// Go's `jsStrReplacementTable`: a JS quoted string body.
const JS_STR_REPLACEMENT: &[(u32, &str)] = &[
    (0x00, r"\u0000"),
    (0x09, r"\t"),
    (0x0a, r"\n"),
    (0x0b, r"\u000b"),
    (0x0c, r"\f"),
    (0x0d, r"\r"),
    (0x22, r"\u0022"),
    (0x26, r"\u0026"),
    (0x27, r"\u0027"),
    (0x2b, r"\u002b"),
    (0x2f, r"\/"),
    (0x3c, r"\u003c"),
    (0x3e, r"\u003e"),
    (0x5c, r"\\"),
    (0x60, r"\u0060"),
];

/// Go's `jsBqStrReplacementTable`: a JS template literal body.
const JS_BQ_STR_REPLACEMENT: &[(u32, &str)] = &[
    (0x00, r"\u0000"),
    (0x09, r"\t"),
    (0x0a, r"\n"),
    (0x0b, r"\u000b"),
    (0x0c, r"\f"),
    (0x0d, r"\r"),
    (0x22, r"\u0022"),
    (0x24, r"\u0024"),
    (0x26, r"\u0026"),
    (0x27, r"\u0027"),
    (0x2b, r"\u002b"),
    (0x2f, r"\/"),
    (0x3c, r"\u003c"),
    (0x3e, r"\u003e"),
    (0x5c, r"\\"),
    (0x60, r"\u0060"),
    (0x7b, r"\u007b"),
    (0x7d, r"\u007d"),
];

/// Go's `jsStrNormReplacementTable`: like [`JS_STR_REPLACEMENT`] without `\`, so
/// an already-escaped `template.JSStr` is not double escaped.
const JS_STR_NORM_REPLACEMENT: &[(u32, &str)] = &[
    (0x00, r"\u0000"),
    (0x09, r"\t"),
    (0x0a, r"\n"),
    (0x0b, r"\u000b"),
    (0x0c, r"\f"),
    (0x0d, r"\r"),
    (0x22, r"\u0022"),
    (0x26, r"\u0026"),
    (0x27, r"\u0027"),
    (0x2b, r"\u002b"),
    (0x2f, r"\/"),
    (0x3c, r"\u003c"),
    (0x3e, r"\u003e"),
    (0x60, r"\u0060"),
];

/// Go's `jsRegexpReplacementTable`: a JS regexp literal body.
const JS_REGEXP_REPLACEMENT: &[(u32, &str)] = &[
    (0x00, r"\u0000"),
    (0x09, r"\t"),
    (0x0a, r"\n"),
    (0x0b, r"\u000b"),
    (0x0c, r"\f"),
    (0x0d, r"\r"),
    (0x22, r"\u0022"),
    (0x24, r"\$"),
    (0x26, r"\u0026"),
    (0x27, r"\u0027"),
    (0x28, r"\("),
    (0x29, r"\)"),
    (0x2a, r"\*"),
    (0x2b, r"\u002b"),
    (0x2d, r"\-"),
    (0x2e, r"\."),
    (0x2f, r"\/"),
    (0x3c, r"\u003c"),
    (0x3e, r"\u003e"),
    (0x3f, r"\?"),
    (0x5b, r"\["),
    (0x5c, r"\\"),
    (0x5d, r"\]"),
    (0x5e, r"\^"),
    (0x7b, r"\{"),
    (0x7c, r"\|"),
    (0x7d, r"\}"),
];

/// Port of Go's `replace`.
fn replace(text: &str, table: &[(u32, &'static str)]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut written = 0usize;
    for (index, rune) in text.char_indices() {
        let code = rune as u32;
        let replacement = if let Some(found) = lookup(LOW_UNICODE_REPLACEMENT, code) {
            Some(found)
        } else if let Some(found) = lookup(table, code) {
            Some(found)
        } else {
            match code {
                0x2028 => Some(r"\u2028"),
                0x2029 => Some(r"\u2029"),
                _ => None,
            }
        };
        if let Some(replacement) = replacement {
            out.push_str(&text[written..index]);
            out.push_str(replacement);
            written = index + rune.len_utf8();
        }
    }
    out.push_str(&text[written..]);
    out
}

/// Go's `jsStrEscaper`: a string meant to sit between JS quotes.
pub fn js_str_escaper(value: &Value) -> String {
    let (text, content_type) = stringify(value);
    if content_type == ContentType::JsStr {
        return replace(&text, JS_STR_NORM_REPLACEMENT);
    }
    replace(&text, JS_STR_REPLACEMENT)
}

/// Go's `jsTmplLitEscaper`: a JS template literal body.
pub fn js_tmpl_lit_escaper(value: &Value) -> String {
    let (text, _) = stringify(value);
    replace(&text, JS_BQ_STR_REPLACEMENT)
}

/// Go's `jsRegexpEscaper`: a JS regexp literal body.
pub fn js_regexp_escaper(value: &Value) -> String {
    let (text, _) = stringify(value);
    let escaped = replace(&text, JS_REGEXP_REPLACEMENT);
    if escaped.is_empty() {
        // `/{{.X}}/` must not become a line comment when .X is empty.
        return "(?:)".to_owned();
    }
    escaped
}

/// Go's `jsValEscaper`: a JS expression with no side effects or free variables.
pub fn js_val_escaper(value: &Value) -> String {
    let json = match encode_json(value) {
        Ok(json) => json,
        Err(message) => {
            // Keep a marshal error from terminating the script or the comment.
            let message = defang_script_tags(&message)
                .replace("*/", "* /")
                .replace("<!--", r"\x3C!--");
            return format!(" /* {message} */null ");
        }
    };
    if json.is_empty() {
        // `x=y/{{.}}*z` must not become `x=y/*z` for an empty marshaling.
        return " null ".to_owned();
    }
    let first = json.chars().next().expect("non-empty JSON");
    let last = json.chars().next_back().expect("non-empty JSON");
    // Prevent identifier names and number literals from running into the
    // keywords `in`, `instanceof`, `typeof`, `void`.
    let pad = is_js_ident_part(first) || is_js_ident_part(last);
    let mut buffer = String::with_capacity(json.len() + 2);
    if pad {
        buffer.push(' ');
    }
    let mut written = 0usize;
    // U+2028 and U+2029 are valid JSON but not valid pre-ES2019 JS line breaks.
    for (index, rune) in json.char_indices() {
        let replacement = match rune {
            '\u{2028}' => Some(r"\u2028"),
            '\u{2029}' => Some(r"\u2029"),
            _ => None,
        };
        if let Some(replacement) = replacement {
            buffer.push_str(&json[written..index]);
            buffer.push_str(replacement);
            written = index + rune.len_utf8();
        }
    }
    if !buffer.is_empty() {
        buffer.push_str(&json[written..]);
        if pad {
            buffer.push(' ');
        }
        return buffer;
    }
    json
}

/// Port of Go's `isJSIdentPart`.
fn is_js_ident_part(rune: char) -> bool {
    matches!(rune, '$' | '0'..='9' | 'A'..='Z' | '_' | 'a'..='z')
}

/// Port of Go's `(?i)<(/?)script` replacement in a marshal error message.
fn defang_script_tags(message: &str) -> String {
    let bytes = message.as_bytes();
    let mut out = String::with_capacity(message.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'<' {
            let rest = &bytes[index + 1..];
            let (slashed, after) = match rest.first() {
                Some(b'/') => (true, &rest[1..]),
                _ => (false, rest),
            };
            if after.len() >= 6 && after[..6].eq_ignore_ascii_case(b"script") {
                out.push_str(r"\x3C");
                if slashed {
                    out.push('/');
                }
                out.push_str("script");
                index += 1 + usize::from(slashed) + 6;
                continue;
            }
        }
        let rune = message[index..].chars().next().expect("valid boundary");
        out.push(rune);
        index += rune.len_utf8();
    }
    out
}

/// Go's `json.Marshal` for the subset of types [`Value`] can hold.
///
/// Go's encoder always HTML-escapes `<`, `>`, `&`, U+2028 and U+2029, and
/// replaces invalid UTF-8 (impossible in a Rust `&str`) with U+FFFD.
fn encode_json(value: &Value) -> Result<String, String> {
    match value {
        Value::Null => Ok("null".to_owned()),
        Value::Bool(true) => Ok("true".to_owned()),
        Value::Bool(false) => Ok("false".to_owned()),
        Value::Int(number) => Ok(number.to_string()),
        Value::Float(number) => encode_json_float(*number),
        Value::Str(text) | Value::Html(text) => Ok(encode_json_string(text)),
        Value::List(values) => {
            let mut out = String::from("[");
            for (index, value) in values.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&encode_json(value)?);
            }
            out.push(']');
            Ok(out)
        }
        Value::Map(entries) => {
            let mut out = String::from("{");
            for (index, (key, value)) in entries.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&encode_json_string(key));
                out.push(':');
                out.push_str(&encode_json(value)?);
            }
            out.push('}');
            Ok(out)
        }
    }
}

/// Port of `encoding/json`'s float encoding (ES6 number-to-string rules).
fn encode_json_float(number: f64) -> Result<String, String> {
    if number.is_nan() || number.is_infinite() {
        let rendered = if number.is_nan() {
            "NaN"
        } else if number.is_sign_negative() {
            "-Inf"
        } else {
            "+Inf"
        };
        return Err(format!("json: unsupported value: {rendered}"));
    }
    let magnitude = number.abs();
    if magnitude != 0.0 && !(1e-6..1e21).contains(&magnitude) {
        // Go's 'e' with precision -1, minus the two-digit exponent padding.
        let scientific = format!("{number:e}");
        let (mantissa, exponent) = scientific
            .split_once('e')
            .expect("LowerExp always has an exponent");
        let exponent: i32 = exponent.parse().expect("LowerExp exponent is an integer");
        let sign = if exponent < 0 { '-' } else { '+' };
        return Ok(format!("{mantissa}e{sign}{}", exponent.abs()));
    }
    // Go's 'f' with precision -1: shortest round-tripping decimal, no exponent.
    Ok(format!("{number}"))
}

/// Port of `encoding/json.appendString` with HTML escaping enabled.
fn encode_json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for rune in text.chars() {
        match rune {
            '\\' => out.push_str(r"\\"),
            '"' => out.push_str("\\\""),
            '\u{08}' => out.push_str(r"\b"),
            '\u{0c}' => out.push_str(r"\f"),
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            '<' => out.push_str(r"\u003c"),
            '>' => out.push_str(r"\u003e"),
            '&' => out.push_str(r"\u0026"),
            '\u{2028}' => out.push_str(r"\u2028"),
            '\u{2029}' => out.push_str(r"\u2029"),
            rune if (rune as u32) < 0x20 => {
                out.push_str(&format!(r"\u{:04x}", rune as u32));
            }
            rune => out.push(rune),
        }
    }
    out.push('"');
    out
}

// ---------------------------------------------------------------------------
// css.go: CSS escaping, decoding and value filtering.
// ---------------------------------------------------------------------------

/// Go's `cssReplacementTable`.
const CSS_REPLACEMENT: &[(u32, &str)] = &[
    (0x00, r"\0"),
    (0x09, r"\9"),
    (0x0a, r"\a"),
    (0x0c, r"\c"),
    (0x0d, r"\d"),
    (0x22, r"\22"),
    (0x26, r"\26"),
    (0x27, r"\27"),
    (0x28, r"\28"),
    (0x29, r"\29"),
    (0x2b, r"\2b"),
    (0x2f, r"\2f"),
    (0x3a, r"\3a"),
    (0x3b, r"\3b"),
    (0x3c, r"\3c"),
    (0x3e, r"\3e"),
    (0x5c, r"\\"),
    (0x7b, r"\7b"),
    (0x7d, r"\7d"),
];

/// Go's `cssEscaper`: escapes HTML and CSS specials using `\<hex>+` escapes.
///
/// A space is appended when the escape could otherwise run into a following hex
/// digit or CSS space, so the output decodes back to the input.
pub fn css_escaper(value: &Value) -> String {
    let (text, _) = stringify(value);
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut written = 0usize;
    for (index, rune) in text.char_indices() {
        let Some(replacement) = lookup(CSS_REPLACEMENT, rune as u32) else {
            continue;
        };
        out.push_str(&text[written..index]);
        out.push_str(replacement);
        written = index + rune.len_utf8();
        if replacement != r"\\"
            && (written == text.len() || is_hex(bytes[written]) || is_css_space(bytes[written]))
        {
            out.push(' ');
        }
    }
    out.push_str(&text[written..]);
    out
}

/// Port of Go's `endsWithCSSKeyword`.
pub fn ends_with_css_keyword(text: &[u8], keyword: &str) -> bool {
    if text.len() < keyword.len() {
        return false;
    }
    let start = text.len() - keyword.len();
    if start != 0 && is_css_nmchar(decode_last_rune(&text[..start]) as u32) {
        // Too long: the keyword is part of a longer identifier.
        return false;
    }
    text[start..].eq_ignore_ascii_case(keyword.as_bytes())
}

/// Port of Go's `decodeLastRune`: the last rune, or U+FFFD when invalid.
fn decode_last_rune(bytes: &[u8]) -> char {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|text| text.chars().next_back())
        .unwrap_or('\u{fffd}')
}

/// Port of Go's `isCSSNmchar`: allowed anywhere in a CSS identifier.
pub fn is_css_nmchar(rune: u32) -> bool {
    matches!(rune, 0x61..=0x7a | 0x41..=0x5a | 0x30..=0x39 | 0x2d | 0x5f)
        || (0x80..=0xd7ff).contains(&rune)
        || (0xe000..=0xfffd).contains(&rune)
        || (0x10000..=0x10ffff).contains(&rune)
}

/// Port of Go's `decodeCSS`: decode CSS3 `\` escapes in a run of stringchars.
pub fn decode_css(input: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        let index = rest
            .iter()
            .position(|&byte| byte == b'\\')
            .unwrap_or(rest.len());
        out.extend_from_slice(&rest[..index]);
        rest = &rest[index..];
        if rest.len() < 2 {
            // A trailing lone backslash decodes to nothing.
            break;
        }
        if is_hex(rest[1]) {
            let mut end = 2;
            while end < rest.len() && end < 7 && is_hex(rest[end]) {
                end += 1;
            }
            let mut rune = hex_decode(&rest[1..end]);
            if rune > 0x10ffff {
                rune /= 16;
                end -= 1;
            }
            push_rune(&mut out, rune);
            rest = skip_css_space(&rest[end..]);
        } else {
            // `\\` decodes to `\` and `\"` to `"`.
            let length = decode_rune_length(&rest[1..]);
            out.extend_from_slice(&rest[1..1 + length]);
            rest = &rest[1 + length..];
        }
    }
    out
}

/// Encode `rune` like Go's `utf8.EncodeRune`, which substitutes U+FFFD for
/// surrogates.
fn push_rune(out: &mut Vec<u8>, rune: u32) {
    let rune = char::from_u32(rune).unwrap_or('\u{fffd}');
    let mut buffer = [0u8; 4];
    out.extend_from_slice(rune.encode_utf8(&mut buffer).as_bytes());
}

/// The length of the UTF-8 sequence at the start of `bytes`, `1` when invalid.
///
/// This mirrors `utf8.DecodeRune`'s width, which Go uses to copy one "rune"
/// after a CSS backslash.
fn decode_rune_length(bytes: &[u8]) -> usize {
    let Some(&first) = bytes.first() else {
        return 0;
    };
    let length = match first {
        0x00..=0x7f => return 1,
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return 1,
    };
    if bytes.len() < length || std::str::from_utf8(&bytes[..length]).is_err() {
        return 1;
    }
    length
}

/// Port of Go's `isHex`.
fn is_hex(byte: u8) -> bool {
    byte.is_ascii_hexdigit()
}

/// Port of Go's `hexDecode`.
///
/// Go panics on a non-hex digit; every caller here checks [`is_hex`] first, so
/// a stray byte can only mean a porting bug and decodes as zero.
fn hex_decode(bytes: &[u8]) -> u32 {
    let mut value = 0u32;
    for &byte in bytes {
        value <<= 4;
        value |= match byte {
            b'0'..=b'9' => u32::from(byte - b'0'),
            b'a'..=b'f' => u32::from(byte - b'a') + 10,
            b'A'..=b'F' => u32::from(byte - b'A') + 10,
            _ => 0,
        };
    }
    value
}

/// Port of Go's `skipCSSSpace`: skip a single CSS whitespace character.
fn skip_css_space(bytes: &[u8]) -> &[u8] {
    match bytes.first() {
        Some(b'\t' | b'\n' | b'\x0c' | b' ') => &bytes[1..],
        Some(b'\r') => {
            if bytes.len() >= 2 && bytes[1] == b'\n' {
                return &bytes[2..];
            }
            &bytes[1..]
        }
        _ => bytes,
    }
}

/// Port of Go's `isCSSSpace`.
fn is_css_space(byte: u8) -> bool {
    matches!(byte, b'\t' | b'\n' | b'\x0c' | b'\r' | b' ')
}

/// Go's `cssValueFilter`: allow innocuous CSS values, defang the rest.
pub fn css_value_filter(value: &Value) -> String {
    let (text, content_type) = stringify(value);
    if content_type == ContentType::Css {
        return text;
    }
    let decoded = decode_css(text.as_bytes());
    let mut identifier: Vec<u8> = Vec::with_capacity(64);
    for (index, &byte) in decoded.iter().enumerate() {
        match byte {
            // A mismatched bracket or quote would let the browser restart
            // parsing inside a string that might embed JavaScript source.
            0 | b'"' | b'\'' | b'(' | b')' | b'/' | b';' | b'@' | b'[' | b'\\' | b']' | b'`'
            | b'{' | b'}' | b'<' | b'>' => return FILTER_FAILSAFE.to_owned(),
            b'-' => {
                // Disallow `<!--` and `-->`; `--` cannot appear in a valid ident.
                if index != 0 && decoded[index - 1] == b'-' {
                    return FILTER_FAILSAFE.to_owned();
                }
            }
            byte => {
                if byte < 0x80 && is_css_nmchar(u32::from(byte)) {
                    identifier.push(byte);
                }
            }
        }
    }
    identifier.make_ascii_lowercase();
    if contains(&identifier, b"expression") || contains(&identifier, b"mozbinding") {
        return FILTER_FAILSAFE.to_owned();
    }
    match String::from_utf8(decoded) {
        Ok(text) => text,
        // decodeCSS output is UTF-8 for UTF-8 input; keep going rather than
        // panicking if that invariant is ever broken.
        Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
    }
}

/// `bytes.Contains` for byte needles.
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

// ---------------------------------------------------------------------------
// url.go: URL filtering, escaping, normalization and srcset handling.
// ---------------------------------------------------------------------------

/// Go's `urlFilter`: defang any URL with an unsafe scheme.
pub fn url_filter(value: &Value) -> String {
    let (text, content_type) = stringify(value);
    if content_type == ContentType::Url {
        return text;
    }
    if !is_safe_url(&text) {
        return format!("#{FILTER_FAILSAFE}");
    }
    text
}

/// Port of Go's `isSafeURL`: relative, `http:`, `https:` or `mailto:`.
pub fn is_safe_url(text: &str) -> bool {
    if let Some((protocol, _)) = text.split_once(':')
        && !protocol.contains('/')
    {
        let protocol = protocol.to_lowercase();
        if protocol != "http" && protocol != "https" && protocol != "mailto" {
            return false;
        }
    }
    true
}

/// Go's `urlEscaper`: percent-encode a URL query/fragment part.
pub fn url_escaper(value: &Value) -> String {
    url_processor(false, value)
}

/// Go's `urlNormalizer`: normalize a URL part for a quoted attribute or
/// `url(...)`.
pub fn url_normalizer(value: &Value) -> String {
    url_processor(true, value)
}

/// Port of Go's `urlProcessor`.
fn url_processor(normalize: bool, value: &Value) -> String {
    let (text, content_type) = stringify(value);
    let normalize = normalize || content_type == ContentType::Url;
    let mut out = Vec::with_capacity(text.len() + 16);
    if process_url_onto(&text, normalize, &mut out) {
        return finish_url_bytes(out, &text);
    }
    text
}

/// Interprets [`process_url_onto`]'s output as UTF-8.
///
/// The builder copies `&str` slices that always start at char boundaries and
/// only rewrites single ASCII bytes, so the result is valid UTF-8; the fallback
/// exists so a porting bug cannot panic on user data.
fn finish_url_bytes(bytes: Vec<u8>, fallback: &str) -> String {
    String::from_utf8(bytes).unwrap_or_else(|_| fallback.to_owned())
}

/// Port of Go's `processURLOnto`.
///
/// Appends the normalized URL to `out` and reports whether it differs from
/// `text`. The byte loop assumes UTF-8 content and behaves like
/// `encodeURIComponent` for non-ASCII bytes.
fn process_url_onto(text: &str, normalize: bool, out: &mut Vec<u8>) -> bool {
    let bytes = text.as_bytes();
    let mut written = 0usize;
    for (index, &byte) in bytes.iter().enumerate() {
        match byte {
            // Single quote and parentheses are sub-delims, escaped so the
            // output is safe in single-quoted attributes and `url(...)`.
            b'!' | b'#' | b'$' | b'&' | b'*' | b'+' | b',' | b'/' | b':' | b';' | b'=' | b'?'
            | b'@' | b'[' | b']'
                if normalize =>
            {
                continue;
            }
            // Unreserved per RFC 3986 §2.3.
            b'-' | b'.' | b'_' | b'~' => continue,
            b'%' => {
                // Do not re-encode valid escapes when normalizing.
                if normalize
                    && index + 2 < bytes.len()
                    && is_hex(bytes[index + 1])
                    && is_hex(bytes[index + 2])
                {
                    continue;
                }
            }
            _ => {
                if byte.is_ascii_alphanumeric() {
                    continue;
                }
            }
        }
        out.extend_from_slice(&bytes[written..index]);
        out.extend_from_slice(format!("%{byte:02x}").as_bytes());
        written = index + 1;
    }
    out.extend_from_slice(&bytes[written..]);
    written != 0
}

/// Port of Go's `htmlSpaceAndASCIIAlnumBytes` bit table.
const HTML_SPACE_AND_ASCII_ALNUM: [u8; 16] = [
    0x00, 0x36, 0x00, 0x00, 0x01, 0x00, 0xff, 0x03, 0xfe, 0xff, 0xff, 0x07, 0xfe, 0xff, 0xff, 0x07,
];

/// Port of Go's `isHTMLSpace`.
fn is_html_space(byte: u8) -> bool {
    byte <= 0x20 && HTML_SPACE_AND_ASCII_ALNUM[usize::from(byte >> 3)] & (1 << (byte & 0x7)) != 0
}

/// Port of Go's `isHTMLSpaceOrASCIIAlnum`.
fn is_html_space_or_ascii_alnum(byte: u8) -> bool {
    byte < 0x80 && HTML_SPACE_AND_ASCII_ALNUM[usize::from(byte >> 3)] & (1 << (byte & 0x7)) != 0
}

/// Go's `srcsetFilterAndEscaper`: filter and normalize a `srcset` attribute.
pub fn srcset_filter_and_escaper(value: &Value) -> String {
    let (text, content_type) = stringify(value);
    match content_type {
        ContentType::Srcset => return text,
        ContentType::Url => {
            // Normalizing removes the HTML whitespace separating the image URL
            // from its metadata; commas separate one source from another.
            let mut out = Vec::new();
            let text = if process_url_onto(&text, true, &mut out) {
                finish_url_bytes(out, &text)
            } else {
                text
            };
            return text.replace(',', "%2c");
        }
        _ => {}
    }
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    let mut written = 0usize;
    for (index, &byte) in bytes.iter().enumerate() {
        if byte == b',' {
            filter_srcset_element(&text, written, index, &mut out);
            out.push(b',');
            written = index + 1;
        }
    }
    filter_srcset_element(&text, written, text.len(), &mut out);
    finish_url_bytes(out, &text)
}

/// Port of Go's `filterSrcsetElement`.
fn filter_srcset_element(text: &str, left: usize, right: usize, out: &mut Vec<u8>) {
    let bytes = text.as_bytes();
    let mut start = left;
    while start < right && is_html_space(bytes[start]) {
        start += 1;
    }
    let mut end = right;
    for (index, &byte) in bytes.iter().enumerate().take(right).skip(start) {
        if is_html_space(byte) {
            end = index;
            break;
        }
    }
    let url = &text[start..end];
    if is_safe_url(url) {
        // If the metadata is only spaces or alphanumerics it needs no
        // URL normalization.
        let metadata_ok = bytes[end..right]
            .iter()
            .all(|&byte| is_html_space_or_ascii_alnum(byte));
        if metadata_ok {
            out.extend_from_slice(&bytes[left..start]);
            process_url_onto(url, true, out);
            out.extend_from_slice(&bytes[end..right]);
            return;
        }
    }
    out.push(b'#');
    out.extend_from_slice(FILTER_FAILSAFE.as_bytes());
}

// ---------------------------------------------------------------------------
// html.go: stripTags, used for template.HTML in attribute positions.
// ---------------------------------------------------------------------------

/// Port of Go's `stripTags`: return only the text content of an HTML fragment.
///
/// For example `<b>&iexcl;Hi!</b> <script>...</script>` becomes `&iexcl;Hi! `.
/// Go runs its contextual transition functions with `<script>`/`<style>` bodies
/// treated as RCDATA; only the states that function can reach are ported here.
/// [`crate::transition`] could replace this module with identical output.
pub fn strip_tags(html: &str) -> String {
    strip::strip_tags(html)
}

/// The subset of Go's `context`/`transition.go` state machine that
/// `stripTags` needs.
mod strip {
    /// Go's `state` values reachable from `stripTags`.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Text,
        Tag,
        AttrName,
        AfterName,
        BeforeValue,
        /// Entered with a non-`None` delimiter only; the value is skipped.
        Attr,
        HtmlComment,
        Rcdata,
        Js,
        Css,
        Error,
    }

    /// Go's `element`.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Element {
        None,
        Script,
        Style,
        Textarea,
        Title,
        Meta,
    }

    /// Go's `delim`.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Delim {
        None,
        DoubleQuote,
        SingleQuote,
        SpaceOrTagEnd,
    }

    /// Go's `context`, minus the fields `stripTags` never reads.
    #[derive(Clone, Copy)]
    struct Context {
        state: State,
        element: Element,
        delim: Delim,
    }

    const ZERO: Context = Context {
        state: State::Text,
        element: Element::None,
        delim: Delim::None,
    };

    impl Context {
        /// Port of Go's `isInTag`.
        fn is_in_tag(self) -> bool {
            matches!(
                self.state,
                State::Tag | State::AttrName | State::AfterName | State::BeforeValue | State::Attr
            )
        }
    }

    /// Port of Go's `elementContentType`.
    fn element_content_type(element: Element) -> State {
        match element {
            Element::None | Element::Meta => State::Text,
            Element::Script => State::Js,
            Element::Style => State::Css,
            Element::Textarea | Element::Title => State::Rcdata,
        }
    }

    /// Port of Go's `stripTags`.
    pub(super) fn strip_tags(html: &str) -> String {
        let bytes = html.as_bytes();
        let mut out = String::new();
        let mut context = ZERO;
        let mut index = 0usize;
        let mut all_text = true;
        while index != bytes.len() {
            if context.delim == Delim::None {
                let previous = context.state;
                // Use RCDATA instead of parsing into JS or CSS styles.
                let state = if context.element != Element::None && !context.is_in_tag() {
                    State::Rcdata
                } else {
                    previous
                };
                let (next, consumed) = transition(state, context, &bytes[index..]);
                let next_index = index + consumed;
                if previous == State::Text || previous == State::Rcdata {
                    // Emit text up to the start of the tag or comment.
                    let mut end = next_index;
                    if next.state != previous {
                        let mut cursor = end;
                        while cursor > index {
                            cursor -= 1;
                            if bytes[cursor] == b'<' {
                                end = cursor;
                                break;
                            }
                        }
                    }
                    out.push_str(&html[index..end]);
                } else {
                    all_text = false;
                }
                context = next;
                index = next_index;
                continue;
            }
            let Some(offset) = bytes[index..]
                .iter()
                .position(|&byte| delim_bytes(context.delim).contains(&byte))
            else {
                break;
            };
            let mut next_index = index + offset;
            if context.delim != Delim::SpaceOrTagEnd {
                // Consume the closing quote.
                next_index += 1;
            }
            context = Context {
                state: State::Tag,
                element: context.element,
                delim: Delim::None,
            };
            index = next_index;
        }
        if all_text {
            return html.to_owned();
        }
        if context.state == State::Text || context.state == State::Rcdata {
            out.push_str(&html[index..]);
        }
        out
    }

    /// Port of Go's `delimEnds`.
    fn delim_bytes(delim: Delim) -> &'static [u8] {
        match delim {
            Delim::None => b"",
            Delim::DoubleQuote => b"\"",
            Delim::SingleQuote => b"'",
            Delim::SpaceOrTagEnd => b"> \t\n\x0c\r/",
        }
    }

    /// Go's `transitionFunc` dispatch, restricted to the states above.
    fn transition(state: State, context: Context, input: &[u8]) -> (Context, usize) {
        match state {
            State::Text => t_text(context, input),
            State::Tag => t_tag(context, input),
            State::AttrName => t_attr_name(context, input),
            State::AfterName => t_after_name(context, input),
            State::BeforeValue => t_before_value(context, input),
            State::Attr => (context, input.len()),
            State::HtmlComment => t_html_comment(context, input),
            State::Rcdata | State::Js | State::Css => t_special_tag_end(context, input),
            State::Error => (context, input.len()),
        }
    }

    /// Port of Go's `tText`.
    fn t_text(context: Context, input: &[u8]) -> (Context, usize) {
        let mut start = 0usize;
        loop {
            let Some(offset) = input[start..].iter().position(|&byte| byte == b'<') else {
                return (context, input.len());
            };
            let index = start + offset;
            if index + 1 == input.len() {
                return (context, input.len());
            }
            if index + 4 <= input.len() && &input[index..index + 4] == b"<!--" {
                return (only_state(State::HtmlComment), index + 4);
            }
            let mut cursor = index + 1;
            let mut end_tag = false;
            if input[cursor] == b'/' {
                if cursor + 1 == input.len() {
                    return (context, input.len());
                }
                end_tag = true;
                cursor += 1;
            }
            let (name_end, element) = eat_tag_name(input, cursor);
            if name_end != cursor {
                let element = if end_tag { Element::None } else { element };
                return (
                    Context {
                        state: State::Tag,
                        element,
                        delim: Delim::None,
                    },
                    name_end,
                );
            }
            start = name_end;
        }
    }

    /// A zeroed context with only the state set, as Go's composite literals.
    fn only_state(state: State) -> Context {
        Context {
            state,
            element: Element::None,
            delim: Delim::None,
        }
    }

    /// Port of Go's `tTag`.
    fn t_tag(context: Context, input: &[u8]) -> (Context, usize) {
        let index = eat_white_space(input, 0);
        if index == input.len() {
            return (context, input.len());
        }
        if input[index] == b'>' {
            // `<meta>` has no end tag, so it does not enter a special body.
            if context.element == Element::Meta {
                return (ZERO, index + 1);
            }
            return (
                Context {
                    state: element_content_type(context.element),
                    element: context.element,
                    delim: Delim::None,
                },
                index + 1,
            );
        }
        let Some(name_end) = eat_attr_name(input, index) else {
            return (only_state(State::Error), input.len());
        };
        if index == name_end {
            // "expected space, attr name, or end of tag"
            return (only_state(State::Error), input.len());
        }
        // Attribute classification is unnecessary here: `tBeforeValue` always
        // sets a delimiter, and the delimiter branch below skips the value.
        let state = if name_end == input.len() {
            State::AttrName
        } else {
            State::AfterName
        };
        (
            Context {
                state,
                element: context.element,
                delim: Delim::None,
            },
            name_end,
        )
    }

    /// Port of Go's `tAttrName`.
    fn t_attr_name(mut context: Context, input: &[u8]) -> (Context, usize) {
        let Some(name_end) = eat_attr_name(input, 0) else {
            return (only_state(State::Error), input.len());
        };
        if name_end != input.len() {
            context.state = State::AfterName;
        }
        (context, name_end)
    }

    /// Port of Go's `tAfterName`.
    fn t_after_name(mut context: Context, input: &[u8]) -> (Context, usize) {
        let index = eat_white_space(input, 0);
        if index == input.len() {
            return (context, input.len());
        } else if input[index] != b'=' {
            // A tag ending `>` or a valueless attribute.
            context.state = State::Tag;
            return (context, index);
        }
        context.state = State::BeforeValue;
        (context, index + 1)
    }

    /// Port of Go's `tBeforeValue`.
    fn t_before_value(context: Context, input: &[u8]) -> (Context, usize) {
        let mut index = eat_white_space(input, 0);
        if index == input.len() {
            return (context, input.len());
        }
        let mut delim = Delim::SpaceOrTagEnd;
        match input[index] {
            b'\'' => {
                delim = Delim::SingleQuote;
                index += 1;
            }
            b'"' => {
                delim = Delim::DoubleQuote;
                index += 1;
            }
            _ => {}
        }
        (
            Context {
                state: State::Attr,
                element: context.element,
                delim,
            },
            index,
        )
    }

    /// Port of Go's `tHTMLCmt`.
    fn t_html_comment(context: Context, input: &[u8]) -> (Context, usize) {
        match find(input, b"-->") {
            Some(index) => (ZERO, index + 3),
            None => (context, input.len()),
        }
    }

    /// Port of Go's `tSpecialTagEnd`.
    ///
    /// `stripTags` never enters a JS/CSS literal or comment state (the caller
    /// substitutes RCDATA for every non-tag state of an element), so Go's
    /// `isInScriptLiteral`/`isComment` guard around `</script` is unreachable.
    fn t_special_tag_end(context: Context, input: &[u8]) -> (Context, usize) {
        if context.element != Element::None
            && let Some(index) = index_tag_end(input, special_tag_end_marker(context.element))
        {
            return (ZERO, index);
        }
        (context, input.len())
    }

    /// Port of Go's `specialTagEndMarkers`.
    fn special_tag_end_marker(element: Element) -> &'static [u8] {
        match element {
            Element::None | Element::Meta => b"",
            Element::Script => b"script",
            Element::Style => b"style",
            Element::Textarea => b"textarea",
            Element::Title => b"title",
        }
    }

    /// Port of Go's `indexTagEnd`.
    fn index_tag_end(input: &[u8], tag: &[u8]) -> Option<usize> {
        const PREFIX: &[u8] = b"</";
        const SEPARATORS: &[u8] = b"> \t\n\x0c/";
        let mut result = 0usize;
        let mut rest = input;
        while !rest.is_empty() {
            let index = find(rest, PREFIX)?;
            rest = &rest[index + PREFIX.len()..];
            if tag.len() <= rest.len() && rest[..tag.len()].eq_ignore_ascii_case(tag) {
                rest = &rest[tag.len()..];
                // The tag must be followed by a separator.
                if !rest.is_empty() && SEPARATORS.contains(&rest[0]) {
                    return Some(result + index);
                }
                result += tag.len();
            }
            result += index + PREFIX.len();
        }
        None
    }

    /// Port of Go's `eatTagName`.
    fn eat_tag_name(input: &[u8], start: usize) -> (usize, Element) {
        if start == input.len() || !input[start].is_ascii_alphabetic() {
            return (start, Element::None);
        }
        let mut end = start + 1;
        while end < input.len() {
            let byte = input[end];
            if byte.is_ascii_alphanumeric() {
                end += 1;
                continue;
            }
            // Allow `x-y` or `x:y`, but not `x-`, `-y` or `x--y`.
            if (byte == b':' || byte == b'-')
                && end + 1 < input.len()
                && input[end + 1].is_ascii_alphanumeric()
            {
                end += 2;
                continue;
            }
            break;
        }
        (end, element_named(&input[start..end]))
    }

    /// Port of Go's `elementNameMap` lookup (tag names are ASCII here).
    fn element_named(name: &[u8]) -> Element {
        for (spelling, element) in [
            ("script", Element::Script),
            ("style", Element::Style),
            ("textarea", Element::Textarea),
            ("title", Element::Title),
            ("meta", Element::Meta),
        ] {
            if name.eq_ignore_ascii_case(spelling.as_bytes()) {
                return element;
            }
        }
        Element::None
    }

    /// Port of Go's `eatAttrName`. `None` is Go's error return.
    fn eat_attr_name(input: &[u8], start: usize) -> Option<usize> {
        for (index, &byte) in input.iter().enumerate().skip(start) {
            match byte {
                b' ' | b'\t' | b'\n' | b'\x0c' | b'\r' | b'=' | b'>' => return Some(index),
                // A parse error in HTML5, and a sign of serious trouble here.
                b'\'' | b'"' | b'<' => return None,
                _ => {}
            }
        }
        Some(input.len())
    }

    /// Port of Go's `eatWhiteSpace`.
    fn eat_white_space(input: &[u8], start: usize) -> usize {
        for (index, &byte) in input.iter().enumerate().skip(start) {
            match byte {
                b' ' | b'\t' | b'\n' | b'\x0c' | b'\r' => {}
                _ => return index,
            }
        }
        input.len()
    }

    /// `bytes.Index` for a byte needle.
    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }
}

// ---------------------------------------------------------------------------
// The escaper set the escape pass carries.
// ---------------------------------------------------------------------------

/// One Go `html/template` escaper, by its `escape.go` `funcMap` name.
///
/// RFC 0005 §3.2 A2 stores an ordered `Vec<Escaper>` on each rewritten action;
/// the executor calls [`Escaper::apply`] on the evaluated value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// Go's escape.go names these `_html_template_urlescaper` and friends, so the
// variant keeps the "Escaper" suffix on purpose.
#[allow(clippy::enum_variant_names)]
pub enum Escaper {
    /// `_html_template_attrescaper`.
    Attr,
    /// `_html_template_commentescaper`.
    Comment,
    /// `_html_template_cssescaper`.
    Css,
    /// `_html_template_cssvaluefilter`.
    CssValue,
    /// `_html_template_htmlnamefilter`.
    HtmlName,
    /// `_html_template_htmlescaper`.
    Html,
    /// `_html_template_jsregexpescaper`.
    JsRegexp,
    /// `_html_template_jsstrescaper`.
    JsStr,
    /// `_html_template_jstmpllitescaper`.
    JsTmplLit,
    /// `_html_template_jsvalescaper`.
    JsVal,
    /// `_html_template_nospaceescaper`.
    Nospace,
    /// `_html_template_rcdataescaper`.
    Rcdata,
    /// `_html_template_srcsetescaper`.
    Srcset,
    /// `_html_template_urlescaper`.
    UrlEscaper,
    /// `_html_template_urlfilter`.
    UrlFilter,
    /// `_html_template_urlnormalizer`.
    UrlNormalizer,
}

impl Escaper {
    /// The Go `funcMap` key, for error messages and tests.
    pub fn go_name(self) -> &'static str {
        match self {
            Self::Attr => "_html_template_attrescaper",
            Self::Comment => "_html_template_commentescaper",
            Self::Css => "_html_template_cssescaper",
            Self::CssValue => "_html_template_cssvaluefilter",
            Self::HtmlName => "_html_template_htmlnamefilter",
            Self::Html => "_html_template_htmlescaper",
            Self::JsRegexp => "_html_template_jsregexpescaper",
            Self::JsStr => "_html_template_jsstrescaper",
            Self::JsTmplLit => "_html_template_jstmpllitescaper",
            Self::JsVal => "_html_template_jsvalescaper",
            Self::Nospace => "_html_template_nospaceescaper",
            Self::Rcdata => "_html_template_rcdataescaper",
            Self::Srcset => "_html_template_srcsetescaper",
            Self::UrlEscaper => "_html_template_urlescaper",
            Self::UrlFilter => "_html_template_urlfilter",
            Self::UrlNormalizer => "_html_template_urlnormalizer",
        }
    }

    /// Applies the escaper to an action value.
    pub fn apply(self, value: &Value) -> String {
        match self {
            Self::Attr => attr_escaper(value),
            Self::Comment => comment_escaper(value),
            Self::Css => css_escaper(value),
            Self::CssValue => css_value_filter(value),
            Self::HtmlName => html_name_filter(value),
            Self::Html => html_escaper(value),
            Self::JsRegexp => js_regexp_escaper(value),
            Self::JsStr => js_str_escaper(value),
            Self::JsTmplLit => js_tmpl_lit_escaper(value),
            Self::JsVal => js_val_escaper(value),
            Self::Nospace => html_nospace_escaper(value),
            Self::Rcdata => rcdata_escaper(value),
            Self::Srcset => srcset_filter_and_escaper(value),
            Self::UrlEscaper => url_escaper(value),
            Self::UrlFilter => url_filter(value),
            Self::UrlNormalizer => url_normalizer(value),
        }
    }
}

#[cfg(test)]
mod tests {
    //! Go 1.26.4 vectors. Every expected value in the generated tables below
    //! was produced by running stdlib `html/template` (through a template that
    //! isolates one escaper) with go1.26.4; the hand-written cases are the
    //! table tests from `html_test.go`, `js_test.go`, `css_test.go` and
    //! `url_test.go`.

    use super::*;

    fn string(text: &str) -> Value {
        Value::Str(text.to_owned())
    }

    fn html(text: &str) -> Value {
        Value::Html(text.to_owned())
    }

    /// The Go `js_test.go`/`css_test.go`/`html_test.go` "all codepoints" input.
    const LOW_CODEPOINT_INPUT: &str = "\u{0}\u{1}\u{2}\u{3}\u{4}\u{5}\u{6}\u{7}\u{8}\t\n\u{b}\u{c}\r\u{e}\u{f}\u{10}\u{11}\u{12}\u{13}\u{14}\u{15}\u{16}\u{17}\u{18}\u{19}\u{1a}\u{1b}\u{1c}\u{1d}\u{1e}\u{1f} !\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`abcdefghijklmnopqrstuvwxyz{|}~\u{7f}\u{a0}\u{100}\u{2028}\u{2029}\u{feff}\u{1d11e}";

    /// Go `htmlReplacementTable` vectors. `htmlEscaper`, `attrEscaper` and
    /// `rcdataEscaper` share this table for plain strings.
    const HTML_TABLE_VECTORS: &[(&str, &str)] = &[
        ("", ""),
        ("foo", "foo"),
        (
            "<b>\"x\" & 'y'+</b>",
            "&lt;b&gt;&#34;x&#34; &amp; &#39;y&#39;&#43;&lt;/b&gt;",
        ),
        ("a+b", "a&#43;b"),
        ("a\u{0}b", "a\u{fffd}b"),
        ("\u{2028}\u{2029}", "\u{2028}\u{2029}"),
        ("&amp;", "&amp;amp;"),
        ("<", "&lt;"),
        (">", "&gt;"),
        ("\"", "&#34;"),
        ("'", "&#39;"),
        ("`", "`"),
        ("=", "="),
        (" ", " "),
        ("\t\n\r\u{c}\u{b}", "\t\n\r\u{c}\u{b}"),
        ("a b", "a b"),
        ("1 < 2 > 0", "1 &lt; 2 &gt; 0"),
        ("caf\u{e9}", "caf\u{e9}"),
        ("\u{1d11e}", "\u{1d11e}"),
        ("\\", "\\"),
        ("a\\b", "a\\b"),
        ("*/", "*/"),
        ("<!--", "&lt;!--"),
        ("-->", "--&gt;"),
        ("</script>", "&lt;/script&gt;"),
        ("</script", "&lt;/script"),
        ("<script>", "&lt;script&gt;"),
        ("${x}", "${x}"),
        ("a{b}c", "a{b}c"),
        ("(", "("),
        (")", ")"),
        ("url(x)", "url(x)"),
    ];

    /// Go `htmlEscaper` with a `template.HTML` value (passed through).
    const HTML_HTML_VECTORS: &[(&str, &str)] = &[
        ("<b>x</b>", "<b>x</b>"),
        ("a+b", "a+b"),
        ("", ""),
        ("a&amp;b", "a&amp;b"),
        ("</script>", "</script>"),
    ];

    /// Go `attrEscaper` with a `template.HTML` value: `stripTags` + `htmlNormReplacementTable`.
    const ATTR_HTML_VECTORS: &[(&str, &str)] = &[
        ("", ""),
        ("<b>x</b>", "x"),
        ("a&amp;b", "a&amp;b"),
        ("a+b", "a&#43;b"),
        ("<div title=\"1>2\">", ""),
        ("I <3 Ponies!", "I &lt;3 Ponies!"),
        ("Foo<!--c-->Bar", "FooBar"),
        ("<script>x</script>", ""),
    ];

    /// Go `rcdataEscaper` with a `template.HTML` value: `htmlNormReplacementTable`, no stripping.
    const RCDATA_HTML_VECTORS: &[(&str, &str)] = &[
        ("<b>x</b>", "&lt;b&gt;x&lt;/b&gt;"),
        ("a&amp;b", "a&amp;b"),
        ("a+b", "a&#43;b"),
        ("", ""),
    ];

    /// Go `htmlNospaceEscaper` vectors, including the complete codepoint vector.
    const NOSPACE_VECTORS: &[(&str, &str)] = &[
        ("", "ZgotmplZ"),
        ("foo", "foo"),
        (
            "<b>\"x\" & 'y'+</b>",
            "&lt;b&gt;&#34;x&#34;&#32;&amp;&#32;&#39;y&#39;&#43;&lt;/b&gt;",
        ),
        ("a+b", "a&#43;b"),
        ("a\u{0}b", "a&#xfffd;b"),
        ("\u{2028}\u{2029}", "\u{2028}\u{2029}"),
        ("&amp;", "&amp;amp;"),
        ("<", "&lt;"),
        (">", "&gt;"),
        ("\"", "&#34;"),
        ("'", "&#39;"),
        ("`", "&#96;"),
        ("=", "&#61;"),
        (" ", "&#32;"),
        ("\t\n\r\u{c}\u{b}", "&#9;&#10;&#13;&#12;&#11;"),
        ("a b", "a&#32;b"),
        ("1 < 2 > 0", "1&#32;&lt;&#32;2&#32;&gt;&#32;0"),
        ("caf\u{e9}", "caf\u{e9}"),
        ("\u{1d11e}", "\u{1d11e}"),
        ("\\", "\\"),
        ("a\\b", "a\\b"),
        ("*/", "*/"),
        ("<!--", "&lt;!--"),
        ("-->", "--&gt;"),
        ("</script>", "&lt;/script&gt;"),
        ("</script", "&lt;/script"),
        ("<script>", "&lt;script&gt;"),
        ("${x}", "${x}"),
        ("a{b}c", "a{b}c"),
        ("(", "("),
        (")", ")"),
        ("url(x)", "url(x)"),
        (
            LOW_CODEPOINT_INPUT,
            "&#xfffd;\u{1}\u{2}\u{3}\u{4}\u{5}\u{6}\u{7}\u{8}&#9;&#10;&#11;&#12;&#13;\u{e}\u{f}\u{10}\u{11}\u{12}\u{13}\u{14}\u{15}\u{16}\u{17}\u{18}\u{19}\u{1a}\u{1b}\u{1c}\u{1d}\u{1e}\u{1f}&#32;!&#34;#$%&amp;&#39;()*&#43;,-./0123456789:;&lt;&#61;&gt;?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_&#96;abcdefghijklmnopqrstuvwxyz{|}~\u{7f}\u{a0}\u{100}\u{2028}\u{2029}\u{feff}\u{1d11e}",
        ),
    ];

    /// Go `htmlNospaceEscaper` with a `template.HTML` value: `stripTags` + the norm table.
    const NOSPACE_HTML_VECTORS: &[(&str, &str)] = &[
        ("", "ZgotmplZ"),
        ("<b>x</b>", "x"),
        ("a&amp;b", "a&amp;b"),
        ("a b", "a&#32;b"),
        ("<div title=\"1>2\">", ""),
    ];

    /// Go `attrEscaper(template.HTML(...))`, which exercises `stripTags`.
    const STRIP_TAGS_ATTR_HTML: &[(&str, &str)] = &[
        ("", ""),
        ("Hello, World!", "Hello, World!"),
        ("foo&amp;bar", "foo&amp;bar"),
        (
            "Hello <a href=\"www.example.com/\">World</a>!",
            "Hello World!",
        ),
        ("Foo <textarea>Bar</textarea> Baz", "Foo Bar Baz"),
        ("Foo <!-- Bar --> Baz", "Foo  Baz"),
        ("<", "&lt;"),
        ("foo < bar", "foo &lt; bar"),
        (
            "Foo<script type=\"text/javascript\">alert(1337)</script>Bar",
            "FooBar",
        ),
        ("Foo<div title=\"1>2\">Bar", "FooBar"),
        ("I <3 Ponies!", "I &lt;3 Ponies!"),
        ("<script>foo()</script>", ""),
        ("<", "&lt;"),
        ("</", "&lt;/"),
        ("<div", "&lt;div"),
        ("<div ", ""),
        ("<div a", ""),
        ("<div a=", ""),
        ("<div a=b", ""),
        ("<div a='", ""),
        ("<div a=\"", ""),
        ("<div a='x' b=y>z</div>", "z"),
        ("<!--", "&lt;!--"),
        ("<!-- x", ""),
        ("<!--x-->", ""),
        ("a<!--b-->c<!--d", "ac"),
        ("<script>x</script>", ""),
        ("<SCRIPT>x</SCRIPT>", ""),
        ("<script type=\"text/template\"><b></script>", ""),
        ("</script >", ""),
        ("</scriptx>", ""),
        ("a</script>b", "ab"),
        ("<style>a{}</style>", ""),
        ("<textarea>x</textarea>", "x"),
        ("<title>x</title>", "x"),
        ("<meta content=\"a\">", ""),
        ("<meta>", ""),
        ("<meta content='0; url=javascript:'>", ""),
        ("<!DOCTYPE html>", "&lt;!DOCTYPE html&gt;"),
        ("<?php ?>", "&lt;?php ?&gt;"),
        ("<![CDATA[x]]>", "&lt;![CDATA[x]]&gt;"),
        ("a < b <c> d", "a &lt; b  d"),
        ("<div a b=c d='e' f=\"g\">h", "h"),
        ("<div a=\"b", ""),
        ("<p>one</p><p>two</p>", "onetwo"),
        ("x</div>y", "xy"),
        ("<svg:href>", ""),
        ("<div a-b=c>", ""),
        ("<div a--b=c>", ""),
        ("<div a\"b>", ""),
        ("<div a<b>", ""),
        ("<div>", ""),
        ("<div/>", ""),
        ("<div/ >", ""),
        ("<div/ >text", "text"),
        ("a</div", "a&lt;/div"),
        ("<script></script>", ""),
        ("<script>", ""),
        ("<script>a<b", ""),
        ("<style>", ""),
        ("<textarea>", ""),
        ("&lt;b&gt;", "&lt;b&gt;"),
        ("1 > 0 and 2 < 3", "1 &gt; 0 and 2 &lt; 3"),
        ("<<<>>>", "&lt;&lt;&lt;&gt;&gt;&gt;"),
        ("</>", "&lt;/&gt;"),
        ("< div>", "&lt; div&gt;"),
        ("<a href='x'>y</a", "y"),
        ("<div a=b c>", ""),
        ("<div =x>", ""),
        ("<div a==b>", ""),
    ];

    /// Go `htmlNameFilter`, observed in attribute-name position.
    const NAME_FILTER_VECTORS: &[(&str, &str)] = &[
        ("", "ZgotmplZ"),
        ("class", "class"),
        ("CLASS", "class"),
        ("Class", "class"),
        ("class onload", "ZgotmplZ"),
        ("onclick", "ZgotmplZ"),
        ("checkeD", "checked"),
        ("data-x", "ZgotmplZ"),
        ("aria-label", "ZgotmplZ"),
        ("x:y", "ZgotmplZ"),
        ("a_b", "ZgotmplZ"),
        ("a-b", "ZgotmplZ"),
        ("a1", "a1"),
        ("1a", "1a"),
        ("a b", "ZgotmplZ"),
        ("a=b", "ZgotmplZ"),
        ("a\"b", "ZgotmplZ"),
        ("a>b", "ZgotmplZ"),
        ("a<b", "ZgotmplZ"),
        ("onload", "ZgotmplZ"),
        ("on", "ZgotmplZ"),
        ("onent", "ZgotmplZ"),
        ("type", "ZgotmplZ"),
        ("href", "ZgotmplZ"),
        ("style", "ZgotmplZ"),
        ("content", "ZgotmplZ"),
        ("accept-charset", "ZgotmplZ"),
        ("srcset", "ZgotmplZ"),
        ("srcdoc", "ZgotmplZ"),
        ("xmlns", "ZgotmplZ"),
        ("svg:href", "ZgotmplZ"),
        ("xmlns:xlink", "ZgotmplZ"),
        ("data-action", "ZgotmplZ"),
        ("data-url", "ZgotmplZ"),
        ("data-src", "ZgotmplZ"),
        ("data-uri", "ZgotmplZ"),
        ("data-x-y", "ZgotmplZ"),
        ("tabindex", "tabindex"),
        ("dir", "dir"),
        ("id", "id"),
        ("-", "ZgotmplZ"),
        ("--", "ZgotmplZ"),
        ("a.b", "ZgotmplZ"),
        ("a:b", "ZgotmplZ"),
        ("a::b", "ZgotmplZ"),
        ("xmlnsx:href", "ZgotmplZ"),
        ("on-url", "ZgotmplZ"),
        ("x-url", "ZgotmplZ"),
        ("x-src-y", "ZgotmplZ"),
        ("anchor", "anchor"),
        ("caf\u{e9}", "ZgotmplZ"),
        ("aBcD", "abcd"),
    ];

    /// Go `jsStrEscaper` vectors, including the complete codepoint vector.
    const JS_STR_VECTORS: &[(&str, &str)] = &[
        ("", ""),
        ("foo", "foo"),
        (
            "<b>\"x\" & 'y'+</b>",
            "\\u003cb\\u003e\\u0022x\\u0022 \\u0026 \\u0027y\\u0027\\u002b\\u003c\\/b\\u003e",
        ),
        ("a+b", "a\\u002bb"),
        ("a\u{0}b", "a\\u0000b"),
        ("\u{2028}\u{2029}", "\\u2028\\u2029"),
        ("&amp;", "\\u0026amp;"),
        ("<", "\\u003c"),
        (">", "\\u003e"),
        ("\"", "\\u0022"),
        ("'", "\\u0027"),
        ("`", "\\u0060"),
        ("=", "="),
        (" ", " "),
        ("\t\n\r\u{c}\u{b}", "\\t\\n\\r\\f\\u000b"),
        ("a b", "a b"),
        ("1 < 2 > 0", "1 \\u003c 2 \\u003e 0"),
        ("caf\u{e9}", "caf\u{e9}"),
        ("\u{1d11e}", "\u{1d11e}"),
        ("\\", "\\\\"),
        ("a\\b", "a\\\\b"),
        ("*/", "*\\/"),
        ("<!--", "\\u003c!--"),
        ("-->", "--\\u003e"),
        ("</script>", "\\u003c\\/script\\u003e"),
        ("</script", "\\u003c\\/script"),
        ("<script>", "\\u003cscript\\u003e"),
        ("${x}", "${x}"),
        ("a{b}c", "a{b}c"),
        ("(", "("),
        (")", ")"),
        ("url(x)", "url(x)"),
        (
            LOW_CODEPOINT_INPUT,
            "\\u0000\\u0001\\u0002\\u0003\\u0004\\u0005\\u0006\\u0007\\u0008\\t\\n\\u000b\\f\\r\\u000e\\u000f\\u0010\\u0011\\u0012\\u0013\\u0014\\u0015\\u0016\\u0017\\u0018\\u0019\\u001a\\u001b\\u001c\\u001d\\u001e\\u001f !\\u0022#$%\\u0026\\u0027()*\\u002b,-.\\/0123456789:;\\u003c=\\u003e?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\\\]^_\\u0060abcdefghijklmnopqrstuvwxyz{|}~\u{7f}\u{a0}\u{100}\\u2028\\u2029\u{feff}\u{1d11e}",
        ),
        ("a\nb", "a\\nb"),
        (
            "\"</script><b>",
            "\\u0022\\u003c\\/script\\u003e\\u003cb\\u003e",
        ),
        ("');alert(1);//", "\\u0027);alert(1);\\/\\/"),
        ("${alert(1)}", "${alert(1)}"),
        (
            "+ADw-script+AD4-alert(1)+ADw-/script+AD4-",
            "\\u002bADw-script\\u002bAD4-alert(1)\\u002bADw-\\/script\\u002bAD4-",
        ),
    ];

    /// Go `jsTmplLitEscaper` vectors.
    const JS_TMPL_VECTORS: &[(&str, &str)] = &[
        ("", ""),
        ("foo", "foo"),
        ("${alert(1)}", "\\u0024\\u007balert(1)\\u007d"),
        ("$", "\\u0024"),
        ("{", "\\u007b"),
        ("}", "\\u007d"),
        ("`", "\\u0060"),
        ("\\", "\\\\"),
        ("a\nb", "a\\nb"),
        ("\u{2028}", "\\u2028"),
        (
            LOW_CODEPOINT_INPUT,
            "\\u0000\\u0001\\u0002\\u0003\\u0004\\u0005\\u0006\\u0007\\u0008\\t\\n\\u000b\\f\\r\\u000e\\u000f\\u0010\\u0011\\u0012\\u0013\\u0014\\u0015\\u0016\\u0017\\u0018\\u0019\\u001a\\u001b\\u001c\\u001d\\u001e\\u001f !\\u0022#\\u0024%\\u0026\\u0027()*\\u002b,-.\\/0123456789:;\\u003c=\\u003e?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\\\]^_\\u0060abcdefghijklmnopqrstuvwxyz\\u007b|\\u007d~\u{7f}\u{a0}\u{100}\\u2028\\u2029\u{feff}\u{1d11e}",
        ),
    ];

    /// Go `jsRegexpEscaper` vectors, including the complete codepoint vector.
    const JS_REGEXP_VECTORS: &[(&str, &str)] = &[
        ("", "(?:)"),
        ("foo", "foo"),
        (
            "<b>\"x\" & 'y'+</b>",
            "\\u003cb\\u003e\\u0022x\\u0022 \\u0026 \\u0027y\\u0027\\u002b\\u003c\\/b\\u003e",
        ),
        ("a+b", "a\\u002bb"),
        ("a\u{0}b", "a\\u0000b"),
        ("\u{2028}\u{2029}", "\\u2028\\u2029"),
        ("&amp;", "\\u0026amp;"),
        ("<", "\\u003c"),
        (">", "\\u003e"),
        ("\"", "\\u0022"),
        ("'", "\\u0027"),
        ("`", "`"),
        ("=", "="),
        (" ", " "),
        ("\t\n\r\u{c}\u{b}", "\\t\\n\\r\\f\\u000b"),
        ("a b", "a b"),
        ("1 < 2 > 0", "1 \\u003c 2 \\u003e 0"),
        ("caf\u{e9}", "caf\u{e9}"),
        ("\u{1d11e}", "\u{1d11e}"),
        ("\\", "\\\\"),
        ("a\\b", "a\\\\b"),
        ("*/", "\\*\\/"),
        ("<!--", "\\u003c!\\-\\-"),
        ("-->", "\\-\\-\\u003e"),
        ("</script>", "\\u003c\\/script\\u003e"),
        ("</script", "\\u003c\\/script"),
        ("<script>", "\\u003cscript\\u003e"),
        ("${x}", "\\$\\{x\\}"),
        ("a{b}c", "a\\{b\\}c"),
        ("(", "\\("),
        (")", "\\)"),
        ("url(x)", "url\\(x\\)"),
        (
            LOW_CODEPOINT_INPUT,
            "\\u0000\\u0001\\u0002\\u0003\\u0004\\u0005\\u0006\\u0007\\u0008\\t\\n\\u000b\\f\\r\\u000e\\u000f\\u0010\\u0011\\u0012\\u0013\\u0014\\u0015\\u0016\\u0017\\u0018\\u0019\\u001a\\u001b\\u001c\\u001d\\u001e\\u001f !\\u0022#\\$%\\u0026\\u0027\\(\\)\\*\\u002b,\\-\\.\\/0123456789:;\\u003c=\\u003e\\?@ABCDEFGHIJKLMNOPQRSTUVWXYZ\\[\\\\\\]\\^_`abcdefghijklmnopqrstuvwxyz\\{\\|\\}~\u{7f}\u{a0}\u{100}\\u2028\\u2029\u{feff}\u{1d11e}",
        ),
        ("[](){}", "\\[\\]\\(\\)\\{\\}"),
        ("$foo|x.y", "\\$foo\\|x\\.y"),
        ("x^y", "x\\^y"),
        ("a/b", "a\\/b"),
    ];

    /// Go `cssEscaper` vectors, including the complete codepoint vector.
    const CSS_VECTORS: &[(&str, &str)] = &[
        ("", ""),
        ("foo", "foo"),
        (
            "<b>\"x\" & 'y'+</b>",
            "\\3c b\\3e\\22x\\22  \\26  \\27y\\27\\2b\\3c\\2f b\\3e ",
        ),
        ("a+b", "a\\2b b"),
        ("a\u{0}b", "a\\0 b"),
        ("\u{2028}\u{2029}", "\u{2028}\u{2029}"),
        ("&amp;", "\\26 amp\\3b "),
        ("<", "\\3c "),
        (">", "\\3e "),
        ("\"", "\\22 "),
        ("'", "\\27 "),
        ("`", "`"),
        ("=", "="),
        (" ", " "),
        ("\t\n\r\u{c}\u{b}", "\\9 \\a \\d \\c\u{b}"),
        ("a b", "a b"),
        ("1 < 2 > 0", "1 \\3c  2 \\3e  0"),
        ("caf\u{e9}", "caf\u{e9}"),
        ("\u{1d11e}", "\u{1d11e}"),
        ("\\", "\\\\"),
        ("a\\b", "a\\\\b"),
        ("*/", "*\\2f "),
        ("<!--", "\\3c!--"),
        ("-->", "--\\3e "),
        ("</script>", "\\3c\\2fscript\\3e "),
        ("</script", "\\3c\\2fscript"),
        ("<script>", "\\3cscript\\3e "),
        ("${x}", "$\\7bx\\7d "),
        ("a{b}c", "a\\7b b\\7d c"),
        ("(", "\\28 "),
        (")", "\\29 "),
        ("url(x)", "url\\28x\\29 "),
        (
            LOW_CODEPOINT_INPUT,
            "\\0\u{1}\u{2}\u{3}\u{4}\u{5}\u{6}\u{7}\u{8}\\9 \\a\u{b}\\c \\d\u{e}\u{f}\u{10}\u{11}\u{12}\u{13}\u{14}\u{15}\u{16}\u{17}\u{18}\u{19}\u{1a}\u{1b}\u{1c}\u{1d}\u{1e}\u{1f} !\\22#$%\\26\\27\\28\\29*\\2b,-.\\2f 0123456789\\3a\\3b\\3c=\\3e?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\\\]^_`abcdefghijklmnopqrstuvwxyz\\7b|\\7d~\u{7f}\u{a0}\u{100}\u{2028}\u{2029}\u{feff}\u{1d11e}",
        ),
    ];

    /// Go `cssValueFilter` vectors (css_test.go plus extras).
    const CSS_VALUE_VECTORS: &[(&str, &str)] = &[
        ("", ""),
        ("foo", "foo"),
        ("0", "0"),
        ("0px", "0px"),
        ("-5px", "-5px"),
        ("1.25in", "1.25in"),
        ("+.33em", "+.33em"),
        ("100%", "100%"),
        ("12.5%", "12.5%"),
        (".foo", ".foo"),
        ("#bar", "#bar"),
        ("corner-radius", "corner-radius"),
        ("-moz-corner-radius", "-moz-corner-radius"),
        ("#000", "#000"),
        ("#48f", "#48f"),
        ("#123456", "#123456"),
        ("U+00-FF, U+980-9FF", "U+00-FF, U+980-9FF"),
        ("color: red", "color: red"),
        ("<!--", "ZgotmplZ"),
        ("-->", "ZgotmplZ"),
        ("<![CDATA[", "ZgotmplZ"),
        ("]]>", "ZgotmplZ"),
        ("</style", "ZgotmplZ"),
        ("\"", "ZgotmplZ"),
        ("'", "ZgotmplZ"),
        ("`", "ZgotmplZ"),
        ("\u{0}", "ZgotmplZ"),
        ("/* foo */", "ZgotmplZ"),
        ("//", "ZgotmplZ"),
        ("[href=~", "ZgotmplZ"),
        ("expression(alert(1337))", "ZgotmplZ"),
        ("-expression(alert(1337))", "ZgotmplZ"),
        ("expression", "ZgotmplZ"),
        ("Expression", "ZgotmplZ"),
        ("EXPRESSION", "ZgotmplZ"),
        ("-moz-binding", "ZgotmplZ"),
        ("-expr\u{0}ession(alert(1337))", "ZgotmplZ"),
        ("-expr\\0ession(alert(1337))", "ZgotmplZ"),
        ("-express\\69on(alert(1337))", "ZgotmplZ"),
        ("-express\\69 on(alert(1337))", "ZgotmplZ"),
        ("-exp\\72 ession(alert(1337))", "ZgotmplZ"),
        ("-exp\\52 ession(alert(1337))", "ZgotmplZ"),
        ("-exp\\000052 ession(alert(1337))", "ZgotmplZ"),
        ("-expre\\0000073sion", "-expre\u{7}3sion"),
        ("@import url evil.css", "ZgotmplZ"),
        ("<", "ZgotmplZ"),
        (">", "ZgotmplZ"),
        ("10px", "10px"),
        ("1px solid red", "1px solid red"),
        ("Times New Roman", "Times New Roman"),
        ("rgb(1,2,3)", "ZgotmplZ"),
        ("url(foo.png)", "ZgotmplZ"),
        ("calc(1px + 2px)", "ZgotmplZ"),
        ("#abc", "#abc"),
        ("1e3", "1e3"),
    ];

    /// `<a href="{{.X}}">`: `urlFilter`, `urlNormalizer`, then `attrEscaper`.
    const URL_HREF_VECTORS: &[(&str, &str)] = &[
        ("", ""),
        (
            "http://example.com:80/foo/bar?q=foo%20&bar=x+y#frag",
            "http://example.com:80/foo/bar?q=foo%20&amp;bar=x&#43;y#frag",
        ),
        (" ", "%20"),
        ("%7c", "%7c"),
        ("%7C", "%7C"),
        ("%2", "%252"),
        ("%", "%25"),
        ("%z", "%25z"),
        ("/foo|bar/%5c\u{1234}", "/foo%7cbar/%5c%e1%88%b4"),
        ("javascript:alert(1)", "#ZgotmplZ"),
        ("JAVASCRIPT:alert(1)", "#ZgotmplZ"),
        ("http://x/y z", "http://x/y%20z"),
        ("mailto:a@b", "mailto:a@b"),
        ("data:text/html,x", "#ZgotmplZ"),
        ("/p/y", "/p/y"),
        ("?a=b", "?a=b"),
        ("#frag", "#frag"),
        ("a b&c+d", "a%20b&amp;c&#43;d"),
        ("HTTPS://x", "HTTPS://x"),
        (
            LOW_CODEPOINT_INPUT,
            "%00%01%02%03%04%05%06%07%08%09%0a%0b%0c%0d%0e%0f%10%11%12%13%14%15%16%17%18%19%1a%1b%1c%1d%1e%1f%20!%22#$%25&amp;%27%28%29*&#43;,-./0123456789:;%3c=%3e?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[%5c]%5e_%60abcdefghijklmnopqrstuvwxyz%7b%7c%7d~%7f%c2%a0%c4%80%e2%80%a8%e2%80%a9%ef%bb%bf%f0%9d%84%9e",
        ),
    ];

    /// `<a href="/x?q={{.X}}">`: `urlEscaper` then `attrEscaper`.
    const URL_ESCAPE_VECTORS: &[(&str, &str)] = &[
        ("", ""),
        ("a b", "a%20b"),
        ("a+b", "a%2bb"),
        ("a&b=c", "a%26b%3dc"),
        ("http://x/y", "http%3a%2f%2fx%2fy"),
        ("%7c", "%257c"),
        ("caf\u{e9}", "caf%c3%a9"),
        (
            "!*'();:@&=+$,/?#[]",
            "%21%2a%27%28%29%3b%3a%40%26%3d%2b%24%2c%2f%3f%23%5b%5d",
        ),
        ("-._~", "-._~"),
        ("javascript:alert(1)", "javascript%3aalert%281%29"),
        ("\u{2028}", "%e2%80%a8"),
        (
            LOW_CODEPOINT_INPUT,
            "%00%01%02%03%04%05%06%07%08%09%0a%0b%0c%0d%0e%0f%10%11%12%13%14%15%16%17%18%19%1a%1b%1c%1d%1e%1f%20%21%22%23%24%25%26%27%28%29%2a%2b%2c-.%2f0123456789%3a%3b%3c%3d%3e%3f%40ABCDEFGHIJKLMNOPQRSTUVWXYZ%5b%5c%5d%5e_%60abcdefghijklmnopqrstuvwxyz%7b%7c%7d~%7f%c2%a0%c4%80%e2%80%a8%e2%80%a9%ef%bb%bf%f0%9d%84%9e",
        ),
    ];

    /// Go `srcsetFilterAndEscaper` vectors.
    const SRCSET_VECTORS: &[(&str, &str)] = &[
        ("", ""),
        ("http://example.com/img.png", "http://example.com/img.png"),
        (" /img.png 200w", " /img.png 200w"),
        ("javascript:alert(1) 200w", "#ZgotmplZ"),
        ("foo.png, bar.png", "foo.png, bar.png"),
        ("javascript:alert(1), /foo.png", "#ZgotmplZ, /foo.png"),
        ("/bogus#, javascript:alert(1)", "/bogus#,#ZgotmplZ"),
        ("a.png 1x, javascript:x 2x", "a.png 1x,#ZgotmplZ"),
        ("a.png 1x,b.png 2x", "a.png 1x,b.png 2x"),
        (
            " /foo/bar.png 200w, /baz/boo(1).png",
            " /foo/bar.png 200w, /baz/boo%281%29.png",
        ),
        ("foo.png 1x, bar.png 2x,", "foo.png 1x, bar.png 2x,"),
        (
            "x.png 1x, javascript:y 2x, z.png 3x",
            "x.png 1x,#ZgotmplZ, z.png 3x",
        ),
    ];

    /// Go `attrTypeMap` (verbatim) plus the `data-`/`:`/`on*`/src-uri-url heuristics.
    const ATTR_TYPE_VECTORS: &[(&str, ContentType)] = &[
        ("required", ContentType::Plain),
        ("srcdoc", ContentType::Html),
        ("alt", ContentType::Plain),
        ("language", ContentType::Unsafe),
        ("high", ContentType::Plain),
        ("href", ContentType::Url),
        ("radiogroup", ContentType::Plain),
        ("sandbox", ContentType::Unsafe),
        ("scope", ContentType::Plain),
        ("min", ContentType::Plain),
        ("optimum", ContentType::Plain),
        ("type", ContentType::Unsafe),
        ("formtarget", ContentType::Plain),
        ("loop", ContentType::Plain),
        ("enctype", ContentType::Unsafe),
        ("id", ContentType::Plain),
        ("multiple", ContentType::Plain),
        ("pattern", ContentType::Unsafe),
        ("seamless", ContentType::Plain),
        ("xmlns", ContentType::Url),
        ("open", ContentType::Plain),
        ("spellcheck", ContentType::Plain),
        ("defer", ContentType::Unsafe),
        ("height", ContentType::Plain),
        ("longdesc", ContentType::Url),
        ("usemap", ContentType::Url),
        ("crossorigin", ContentType::Unsafe),
        ("default", ContentType::Plain),
        ("form", ContentType::Unsafe),
        ("manifest", ContentType::Url),
        ("tabindex", ContentType::Plain),
        ("accept-charset", ContentType::Unsafe),
        ("border", ContentType::Plain),
        ("ismap", ContentType::Plain),
        ("pubdate", ContentType::Plain),
        ("reversed", ContentType::Plain),
        ("style", ContentType::Css),
        ("selected", ContentType::Plain),
        ("size", ContentType::Plain),
        ("target", ContentType::Plain),
        ("mediagroup", ContentType::Plain),
        ("disabled", ContentType::Plain),
        ("action", ContentType::Url),
        ("colspan", ContentType::Plain),
        ("contenteditable", ContentType::Plain),
        ("media", ContentType::Plain),
        ("readonly", ContentType::Plain),
        ("srcset", ContentType::Srcset),
        ("value", ContentType::Unsafe),
        ("checked", ContentType::Plain),
        ("sizes", ContentType::Plain),
        ("formmethod", ContentType::Unsafe),
        ("poster", ContentType::Url),
        ("start", ContentType::Plain),
        ("wrap", ContentType::Plain),
        ("archive", ContentType::Url),
        ("autocomplete", ContentType::Plain),
        ("data", ContentType::Url),
        ("kind", ContentType::Plain),
        ("lang", ContentType::Plain),
        ("coords", ContentType::Plain),
        ("scoped", ContentType::Plain),
        ("srclang", ContentType::Plain),
        ("formenctype", ContentType::Unsafe),
        ("icon", ContentType::Url),
        ("rowspan", ContentType::Plain),
        ("span", ContentType::Plain),
        ("background", ContentType::Url),
        ("controls", ContentType::Plain),
        ("formaction", ContentType::Url),
        ("hreflang", ContentType::Plain),
        ("http-equiv", ContentType::Unsafe),
        ("src", ContentType::Url),
        ("accept", ContentType::Plain),
        ("content", ContentType::Unsafe),
        ("datetime", ContentType::Plain),
        ("label", ContentType::Plain),
        ("maxlength", ContentType::Plain),
        ("rows", ContentType::Plain),
        ("for", ContentType::Plain),
        ("hidden", ContentType::Plain),
        ("rel", ContentType::Unsafe),
        ("step", ContentType::Plain),
        ("width", ContentType::Plain),
        ("autofocus", ContentType::Plain),
        ("cite", ContentType::Url),
        ("low", ContentType::Plain),
        ("charset", ContentType::Unsafe),
        ("cols", ContentType::Plain),
        ("draggable", ContentType::Plain),
        ("max", ContentType::Plain),
        ("profile", ContentType::Url),
        ("autoplay", ContentType::Plain),
        ("challenge", ContentType::Unsafe),
        ("method", ContentType::Unsafe),
        ("placeholder", ContentType::Plain),
        ("preload", ContentType::Plain),
        ("shape", ContentType::Plain),
        ("dirname", ContentType::Plain),
        ("classid", ContentType::Url),
        ("formnovalidate", ContentType::Unsafe),
        ("codebase", ContentType::Url),
        ("title", ContentType::Plain),
        ("class", ContentType::Plain),
        ("headers", ContentType::Plain),
        ("list", ContentType::Plain),
        ("contextmenu", ContentType::Plain),
        ("dropzone", ContentType::Plain),
        ("keytype", ContentType::Unsafe),
        ("novalidate", ContentType::Unsafe),
        ("async", ContentType::Unsafe),
        ("dir", ContentType::Plain),
        ("name", ContentType::Plain),
        ("data-x", ContentType::Plain),
        ("data-action", ContentType::Url),
        ("data-url", ContentType::Url),
        ("data-src", ContentType::Url),
        ("data-uri", ContentType::Url),
        ("data-x-y", ContentType::Plain),
        ("svg:href", ContentType::Url),
        ("xlink:href", ContentType::Url),
        ("xmlns:xlink", ContentType::Url),
        ("xmlns", ContentType::Url),
        ("xmlnsx:href", ContentType::Url),
        ("onload", ContentType::Js),
        ("on", ContentType::Js),
        ("onent", ContentType::Js),
        ("one", ContentType::Js),
        ("x-on", ContentType::Plain),
        ("x-url", ContentType::Url),
        ("x-src-y", ContentType::Url),
        ("anchor", ContentType::Plain),
        ("srcdoc", ContentType::Html),
        ("srcset", ContentType::Srcset),
        ("style", ContentType::Css),
        ("content", ContentType::Unsafe),
        ("accept-charset", ContentType::Unsafe),
        ("unknown", ContentType::Plain),
        ("a", ContentType::Plain),
        ("", ContentType::Plain),
    ];

    /// Go `jsValEscaper` number formatting (encoding/json float rules).
    const JS_VAL_FLOATS: &[(f64, &str)] = &[
        (0.0, " 0 "),
        (-0.0, " -0 "),
        (1.0, " 1 "),
        (-1.0, " -1 "),
        (0.5, " 0.5 "),
        (0.1, " 0.1 "),
        (1.5, " 1.5 "),
        (1e-06, " 0.000001 "),
        (1e-07, " 1e-7 "),
        (1.5e-07, " 1.5e-7 "),
        (1e+20, " 100000000000000000000 "),
        (1e+21, " 1e+21 "),
        (1.23e+21, " 1.23e+21 "),
        (5e-324, " 5e-324 "),
        (1.7976931348623157e+308, " 1.7976931348623157e+308 "),
        (std::f64::consts::PI, " 3.141592653589793 "),
        (1000000.0, " 1000000 "),
        (123456.789, " 123456.789 "),
        (-2.5e-08, " -2.5e-8 "),
        (1e-100, " 1e-100 "),
        (2.2250738585072014e-308, " 2.2250738585072014e-308 "),
        (9007199254740992.0, " 9007199254740992 "),
    ];

    // -- html.go ------------------------------------------------------------

    #[test]
    fn html_table_escapers_match_go_vectors() {
        // htmlEscaper, attrEscaper and rcdataEscaper all use htmlReplacementTable
        // for plain strings, so one Go vector table covers all three.
        for &(input, want) in HTML_TABLE_VECTORS {
            assert_eq!(html_escaper(&string(input)), want, "htmlEscaper({input:?})");
            assert_eq!(attr_escaper(&string(input)), want, "attrEscaper({input:?})");
            assert_eq!(
                rcdata_escaper(&string(input)),
                want,
                "rcdataEscaper({input:?})"
            );
        }
    }

    #[test]
    fn html_content_type_matches_go() {
        // template.HTML passes through htmlEscaper verbatim ...
        for &(input, want) in HTML_HTML_VECTORS {
            assert_eq!(
                html_escaper(&html(input)),
                want,
                "htmlEscaper(HTML({input:?}))"
            );
        }
        // ... is tag-stripped and normal-escaped by attrEscaper ...
        for &(input, want) in ATTR_HTML_VECTORS {
            assert_eq!(
                attr_escaper(&html(input)),
                want,
                "attrEscaper(HTML({input:?}))"
            );
        }
        // ... and normal-escaped without stripping by rcdataEscaper.
        for &(input, want) in RCDATA_HTML_VECTORS {
            assert_eq!(
                rcdata_escaper(&html(input)),
                want,
                "rcdataEscaper(HTML({input:?}))"
            );
        }
        // Everywhere else template.HTML is an ordinary string: JS value, JS
        // string, CSS value, name, URL and srcset contexts escape or filter it.
        assert_eq!(js_val_escaper(&html("<b>")), "\"\\u003cb\\u003e\"");
        assert_eq!(js_str_escaper(&html("<b>+")), r"\u003cb\u003e\u002b");
        assert_eq!(
            css_value_filter(&html("expression(alert(1))")),
            FILTER_FAILSAFE
        );
        assert_eq!(css_value_filter(&html("red")), "red");
        assert_eq!(html_name_filter(&html("class")), "class");
        assert_eq!(url_filter(&html("http://x/y z")), "http://x/y z");
        assert_eq!(
            srcset_filter_and_escaper(&html("/a.png 1x, javascript:x 2x")),
            "/a.png 1x,#ZgotmplZ"
        );
    }

    #[test]
    fn html_noncharacters_match_go_vectors() {
        // Go escapes U+FDD0..U+FDEF and U+FFF0..U+FFFF only when badRunes is
        // false, i.e. in unquoted attribute values, because IE refuses them.
        for (input, want) in [
            ("\u{fdd0}", "&#xfdd0;"),
            ("\u{fdec}", "&#xfdec;"),
            ("\u{fdef}", "&#xfdef;"),
            ("\u{fff0}", "&#xfff0;"),
            ("\u{fffd}", "&#xfffd;"),
            ("\u{ffff}", "&#xffff;"),
        ] {
            assert_eq!(
                html_nospace_escaper(&string(input)),
                want,
                "htmlNospaceEscaper({input:?})"
            );
            // Quoted attribute values (badRunes = true) keep them verbatim.
            assert_eq!(
                attr_escaper(&string(input)),
                input,
                "attrEscaper({input:?})"
            );
            assert_eq!(
                html_escaper(&string(input)),
                input,
                "htmlEscaper({input:?})"
            );
        }
    }

    #[test]
    fn nospace_escaper_matches_go_vectors() {
        for &(input, want) in NOSPACE_VECTORS {
            assert_eq!(
                html_nospace_escaper(&string(input)),
                want,
                "htmlNospaceEscaper({input:?})"
            );
        }
        for &(input, want) in NOSPACE_HTML_VECTORS {
            assert_eq!(
                html_nospace_escaper(&html(input)),
                want,
                "htmlNospaceEscaper(HTML({input:?}))"
            );
        }
        // An empty value would let `<input checked {{.K}}={{.V}}>` reinterpret
        // the following attribute, so it is replaced.
        assert_eq!(html_nospace_escaper(&string("")), FILTER_FAILSAFE);
        assert_eq!(html_nospace_escaper(&html("")), FILTER_FAILSAFE);
    }

    /// `html_test.go`'s `TestStripTags` vectors.
    const STRIP_TAGS_VECTORS: &[(&str, &str)] = &[
        ("", ""),
        ("Hello, World!", "Hello, World!"),
        ("foo&amp;bar", "foo&amp;bar"),
        (
            r#"Hello <a href="www.example.com/">World</a>!"#,
            "Hello World!",
        ),
        ("Foo <textarea>Bar</textarea> Baz", "Foo Bar Baz"),
        ("Foo <!-- Bar --> Baz", "Foo  Baz"),
        ("<", "<"),
        ("foo < bar", "foo < bar"),
        (
            r#"Foo<script type="text/javascript">alert(1337)</script>Bar"#,
            "FooBar",
        ),
        (r#"Foo<div title="1>2">Bar"#, "FooBar"),
        ("I <3 Ponies!", "I <3 Ponies!"),
        ("<script>foo()</script>", ""),
    ];

    #[test]
    fn strip_tags_matches_go_vectors() {
        for &(input, want) in STRIP_TAGS_VECTORS {
            assert_eq!(strip_tags(input), want, "stripTags({input:?})");
        }
    }

    #[test]
    fn strip_tags_through_attr_escaper_matches_go() {
        // The same value observed through `<div title="{{.X}}">` with
        // template.HTML data, which is `attrEscaper` = stripTags + the norm
        // table: this pins the stripTags state machine against Go.
        for &(input, want) in STRIP_TAGS_ATTR_HTML {
            assert_eq!(
                attr_escaper(&html(input)),
                want,
                "attrEscaper(HTML({input:?}))"
            );
        }
    }

    #[test]
    fn html_name_filter_matches_go_vectors() {
        for &(input, want) in NAME_FILTER_VECTORS {
            assert_eq!(
                html_name_filter(&string(input)),
                want,
                "htmlNameFilter({input:?})"
            );
        }
    }

    // -- js.go --------------------------------------------------------------

    #[test]
    fn js_str_escaper_matches_go_vectors() {
        for &(input, want) in JS_STR_VECTORS {
            assert_eq!(
                js_str_escaper(&string(input)),
                want,
                "jsStrEscaper({input:?})"
            );
        }
    }

    #[test]
    fn js_tmpl_lit_escaper_matches_go_vectors() {
        for &(input, want) in JS_TMPL_VECTORS {
            assert_eq!(
                js_tmpl_lit_escaper(&string(input)),
                want,
                "jsTmplLitEscaper({input:?})"
            );
        }
    }

    #[test]
    fn js_regexp_escaper_matches_go_vectors() {
        for &(input, want) in JS_REGEXP_VECTORS {
            assert_eq!(
                js_regexp_escaper(&string(input)),
                want,
                "jsRegexpEscaper({input:?})"
            );
        }
        // An empty regexp body must not turn `/{{.X}}/` into a line comment.
        assert_eq!(js_regexp_escaper(&string("")), "(?:)");
    }

    #[test]
    fn js_val_escaper_matches_go_vectors() {
        let nested = Value::Map(
            [
                (
                    "A".to_owned(),
                    Value::Map([("k".to_owned(), Value::Str("<v>".to_owned()))].into()),
                ),
                (
                    "B".to_owned(),
                    Value::List(vec![Value::Bool(true), Value::Null, Value::Float(1.5)]),
                ),
            ]
            .into(),
        );
        let script_strings = Value::List(vec![
            Value::Str("<!--".to_owned()),
            Value::Str("</script>".to_owned()),
            Value::Str("-->".to_owned()),
        ]);
        let cases: &[(Value, &str)] = &[
            (Value::Int(42), " 42 "),
            (Value::Int(-42), " -42 "),
            (Value::Int(9_007_199_254_740_992), " 9007199254740992 "),
            (Value::Float(1.0), " 1 "),
            (Value::Float(-1.0), " -1 "),
            (Value::Float(0.5), " 0.5 "),
            (Value::Str(String::new()), r#""""#),
            (Value::Str("foo".to_owned()), r#""foo""#),
            (
                Value::Str("\r\n\u{2028}\u{2029}".to_owned()),
                r#""\r\n\u2028\u2029""#,
            ),
            (Value::Str("\t\u{b}".to_owned()), r#""\t\u000b""#),
            (Value::Str("<![CDATA[".to_owned()), r#""\u003c![CDATA[""#),
            (Value::Str("]]>".to_owned()), r#""]]\u003e""#),
            (Value::Str("\u{1d11e}".to_owned()), "\"\u{1d11e}\""),
            (Value::Str("\u{a0}".to_owned()), "\"\u{a0}\""),
            (Value::Str("\u{7f}".to_owned()), "\"\u{7f}\""),
            (Value::Bool(true), " true "),
            (Value::Null, " null "),
            (Value::List(Vec::new()), "[]"),
            (
                Value::List(vec![
                    Value::Int(42),
                    Value::Str("foo".to_owned()),
                    Value::Null,
                ]),
                r#"[42,"foo",null]"#,
            ),
            (
                script_strings,
                r#"["\u003c!--","\u003c/script\u003e","--\u003e"]"#,
            ),
            (
                Value::Map(
                    [
                        ("X".to_owned(), Value::Int(1)),
                        ("Y".to_owned(), Value::Int(2)),
                    ]
                    .into(),
                ),
                r#"{"X":1,"Y":2}"#,
            ),
            (nested, r#"{"A":{"k":"\u003cv\u003e"},"B":[true,null,1.5]}"#),
        ];
        for (value, want) in cases {
            assert_eq!(js_val_escaper(value), *want, "jsValEscaper({value:?})");
            // Escaping must not break when the value is nested in an array.
            let wrapped = Value::List(vec![value.clone()]);
            assert_eq!(
                js_val_escaper(&wrapped),
                format!("[{}]", want.trim()),
                "jsValEscaper([{value:?}])"
            );
        }
        for &(number, want) in JS_VAL_FLOATS {
            assert_eq!(
                js_val_escaper(&Value::Float(number)),
                want,
                "jsValEscaper({number:?})"
            );
        }
        assert_eq!(
            js_val_escaper(&Value::Float(f64::NAN)),
            " /* json: unsupported value: NaN */null "
        );
        assert_eq!(
            js_val_escaper(&Value::Float(f64::INFINITY)),
            " /* json: unsupported value: +Inf */null "
        );
        assert_eq!(
            js_val_escaper(&Value::Float(f64::NEG_INFINITY)),
            " /* json: unsupported value: -Inf */null "
        );
        // Go's error-message defanging: the marshal error must not end the
        // script block or a comment.
        assert_eq!(
            defang_script_tags("<script x </script y <sCrIpT z"),
            r"\x3Cscript x \x3C/script y \x3Cscript z"
        );
    }

    #[test]
    fn is_js_type_matches_go() {
        // js_test.go's TestIsJsMimeType plus parameter and case handling.
        for (mime_type, want) in [
            ("application/javascript;version=1.8", true),
            ("application/javascript;version=1.8;foo=bar", true),
            ("application/javascript/version=1.8", false),
            ("text/javascript", true),
            ("TEXT/JavaScript", true),
            (" text/javascript ", true),
            ("application/json", true),
            ("application/ld+json", true),
            ("module", true),
            ("", true),
            ("text/plain", false),
            ("text/template", false),
            ("text/html", false),
        ] {
            assert_eq!(is_js_type(mime_type), want, "isJSType({mime_type:?})");
        }
    }

    // -- css.go -------------------------------------------------------------

    #[test]
    fn css_escaper_matches_go_vectors() {
        for &(input, want) in CSS_VECTORS {
            assert_eq!(css_escaper(&string(input)), want, "cssEscaper({input:?})");
        }
    }

    #[test]
    fn css_value_filter_matches_go_vectors() {
        for &(input, want) in CSS_VALUE_VECTORS {
            assert_eq!(
                css_value_filter(&string(input)),
                want,
                "cssValueFilter({input:?})"
            );
        }
    }

    #[test]
    fn css_helpers_match_go_vectors() {
        // css_test.go TestEndsWithCSSKeyword.
        for (css, keyword, want) in [
            ("", "url", false),
            ("url", "url", true),
            ("URL", "url", true),
            ("Url", "url", true),
            ("url", "important", false),
            ("important", "important", true),
            ("image-url", "url", false),
            ("imageurl", "url", false),
            ("image url", "url", true),
        ] {
            assert_eq!(
                ends_with_css_keyword(css.as_bytes(), keyword),
                want,
                "endsWithCSSKeyword({css:?}, {keyword:?})"
            );
        }

        // css_test.go TestIsCSSNmchar. Go's rune accepts invalid scalar values
        // too, hence the u32 input.
        for (rune, want) in [
            (0, false),
            (b'0' as u32, true),
            (b'9' as u32, true),
            (b'A' as u32, true),
            (b'Z' as u32, true),
            (b'a' as u32, true),
            (b'z' as u32, true),
            (b'_' as u32, true),
            (b'-' as u32, true),
            (b':' as u32, false),
            (b';' as u32, false),
            (b' ' as u32, false),
            (0x7f, false),
            (0x80, true),
            (0x1234, true),
            (0xd800, false),
            (0xdc00, false),
            (0xfffe, false),
            (0x10000, true),
            (0x110000, false),
        ] {
            assert_eq!(is_css_nmchar(rune), want, "isCSSNmchar(U+{rune:04X})");
        }

        // css_test.go TestSkipCSSSpace.
        for (css, want) in [
            ("", ""),
            ("foo", "foo"),
            ("\n", ""),
            ("\r\n", ""),
            ("\r", ""),
            ("\t", ""),
            (" ", ""),
            ("\u{c}", ""),
            (" foo", "foo"),
            ("  foo", " foo"),
            (r"\20", r"\20"),
        ] {
            let skipped = String::from_utf8(skip_css_space(css.as_bytes()).to_vec()).unwrap();
            assert_eq!(skipped, want, "skipCSSSpace({css:?})");
        }

        // css_test.go TestHexDecode.
        let mut value = 0u32;
        while value < 0x20_0000 {
            for spelling in [format!("{value:x}"), format!("{value:X}")] {
                assert_eq!(
                    hex_decode(spelling.as_bytes()),
                    value,
                    "hexDecode({spelling:?})"
                );
            }
            value += 101;
        }
    }

    /// `css_test.go`'s `TestDecodeCSS` vectors.
    const DECODE_CSS_VECTORS: &[(&str, &str)] = &[
        ("", ""),
        ("foo", "foo"),
        ("foo\\", "foo"),
        ("foo\\\\", "foo\\"),
        ("\\", ""),
        ("\\A", "\n"),
        ("\\a", "\n"),
        ("\\0a", "\n"),
        ("\\00000a", "\n"),
        ("\\000000a", "\u{0}a"),
        ("\\1234 5", "\u{1234}5"),
        ("\\1234\\20 5", "\u{1234} 5"),
        ("\\1234\\A 5", "\u{1234}\n5"),
        ("\\1234\t5", "\u{1234}5"),
        ("\\1234\n5", "\u{1234}5"),
        ("\\1234\r\n5", "\u{1234}5"),
        ("\\12345", "\u{12345}"),
        ("\\\\", "\\"),
        ("\\\\ ", "\\ "),
        ("\\\"", "\""),
        ("\\'", "'"),
        ("\\.", "."),
        ("\\. .", ". ."),
        (
            "The \\3c i\\3equick\\3c/i\\3e,\\d\\A\\3cspan style=\\27 color:brown\\27\\3e brown\\3c/span\\3e  fox jumps\\2028over the \\3c canine class=\\22lazy\\22 \\3e dog\\3c/canine\\3e",
            "The <i>quick</i>,\r\n<span style='color:brown'>brown</span> fox jumps\u{2028}over the <canine class=\"lazy\">dog</canine>",
        ),
    ];

    #[test]
    fn decode_css_matches_go_vectors() {
        for &(css, want) in DECODE_CSS_VECTORS {
            let decoded =
                String::from_utf8(decode_css(css.as_bytes())).expect("decodeCSS is UTF-8");
            assert_eq!(decoded, want, "decodeCSS({css:?})");
            // cssEscaper and decodeCSS must be duals: re-escaping the decoded
            // value and decoding again returns the same text.
            let recoded = css_escaper(&string(&decoded));
            let round_trip =
                String::from_utf8(decode_css(recoded.as_bytes())).expect("decodeCSS is UTF-8");
            assert_eq!(round_trip, want, "decodeCSS(cssEscaper({decoded:?}))");
        }
    }

    // -- url.go -------------------------------------------------------------

    /// `url_test.go`'s `TestURLNormalizer` vectors.
    const URL_NORMALIZER_VECTORS: &[(&str, &str)] = &[
        ("", ""),
        (
            "http://example.com:80/foo/bar?q=foo%20&bar=x+y#frag",
            "http://example.com:80/foo/bar?q=foo%20&bar=x+y#frag",
        ),
        (" ", "%20"),
        ("%7c", "%7c"),
        ("%7C", "%7C"),
        ("%2", "%252"),
        ("%", "%25"),
        ("%z", "%25z"),
        ("/foo|bar/%5c\u{1234}", "/foo%7cbar/%5c%e1%88%b4"),
    ];

    #[test]
    fn url_normalizer_matches_go_vectors() {
        for &(url, want) in URL_NORMALIZER_VECTORS {
            assert_eq!(url_normalizer(&string(url)), want, "urlNormalizer({url:?})");
            // The normalizer must be idempotent.
            assert_eq!(
                url_normalizer(&string(want)),
                want,
                "urlNormalizer is not idempotent for {want:?}"
            );
        }
    }

    /// `url_test.go`'s `urlEscaper` vector over all codepoints.
    const URL_ESCAPER_ALL_CODEPOINTS: &str = r"%00%01%02%03%04%05%06%07%08%09%0a%0b%0c%0d%0e%0f%10%11%12%13%14%15%16%17%18%19%1a%1b%1c%1d%1e%1f%20%21%22%23%24%25%26%27%28%29%2a%2b%2c-.%2f0123456789%3a%3b%3c%3d%3e%3f%40ABCDEFGHIJKLMNOPQRSTUVWXYZ%5b%5c%5d%5e_%60abcdefghijklmnopqrstuvwxyz%7b%7c%7d~%7f%c2%a0%c4%80%e2%80%a8%e2%80%a9%ef%bb%bf%f0%9d%84%9e";

    /// `url_test.go`'s `urlNormalizer` vector over all codepoints.
    const URL_NORMALIZER_ALL_CODEPOINTS: &str = r"%00%01%02%03%04%05%06%07%08%09%0a%0b%0c%0d%0e%0f%10%11%12%13%14%15%16%17%18%19%1a%1b%1c%1d%1e%1f%20!%22#$%25&%27%28%29*+,-./0123456789:;%3c=%3e?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[%5c]%5e_%60abcdefghijklmnopqrstuvwxyz%7b%7c%7d~%7f%c2%a0%c4%80%e2%80%a8%e2%80%a9%ef%bb%bf%f0%9d%84%9e";

    #[test]
    fn url_escaper_and_normalizer_match_go_codepoint_vectors() {
        assert_eq!(
            url_escaper(&string(LOW_CODEPOINT_INPUT)),
            URL_ESCAPER_ALL_CODEPOINTS
        );
        assert_eq!(
            url_normalizer(&string(LOW_CODEPOINT_INPUT)),
            URL_NORMALIZER_ALL_CODEPOINTS
        );
    }

    #[test]
    fn url_filter_matches_go() {
        for (url, want) in [
            ("", ""),
            ("/p/y", "/p/y"),
            ("//example.com/x.png", "//example.com/x.png"),
            ("http://example.com", "http://example.com"),
            ("https://example.com", "https://example.com"),
            ("HTTP://example.com", "HTTP://example.com"),
            ("mailto:a@b", "mailto:a@b"),
            ("MAILTO:a@b", "MAILTO:a@b"),
            ("javascript:alert(1)", "#ZgotmplZ"),
            ("JAVASCRIPT:alert(1)", "#ZgotmplZ"),
            ("data:text/html,x", "#ZgotmplZ"),
            ("ftp://example.com/x", "#ZgotmplZ"),
            ("a/b:c", "a/b:c"),
            ("#frag", "#frag"),
            ("?q=1", "?q=1"),
        ] {
            assert_eq!(url_filter(&string(url)), want, "urlFilter({url:?})");
        }
        // template.HTML is a plain string to urlFilter (RFC 0005 gap G19).
        assert_eq!(url_filter(&html("javascript:alert(1)")), "#ZgotmplZ");
    }

    #[test]
    fn url_escaper_and_normalizer_compose_as_go_does() {
        // `<a href="{{.X}}">`: urlFilter, then urlNormalizer, then attrEscaper.
        for &(input, want) in URL_HREF_VECTORS {
            let filtered = url_filter(&string(input));
            let normalized = url_normalizer(&string(&filtered));
            let escaped = attr_escaper(&string(&normalized));
            assert_eq!(escaped, want, "href composition for {input:?}");
        }
        // `<a href="/x?q={{.X}}">`: urlEscaper, then attrEscaper.
        for &(input, want) in URL_ESCAPE_VECTORS {
            let escaped = attr_escaper(&string(&url_escaper(&string(input))));
            assert_eq!(escaped, want, "query composition for {input:?}");
        }
    }

    #[test]
    fn srcset_filter_matches_go_vectors() {
        for &(input, want) in SRCSET_VECTORS {
            assert_eq!(
                srcset_filter_and_escaper(&string(input)),
                want,
                "srcsetFilterAndEscaper({input:?})"
            );
        }
    }

    // -- attr.go ------------------------------------------------------------

    #[test]
    fn attr_type_matches_go_table() {
        for &(name, want) in ATTR_TYPE_VECTORS {
            assert_eq!(attr_type(name), want, "attrType({name:?})");
        }
    }

    // -- shell helpers ------------------------------------------------------

    #[test]
    fn comment_escaper_drops_content() {
        for value in [
            string("hello"),
            html("<b>x</b>"),
            Value::Null,
            Value::Int(1),
        ] {
            assert_eq!(comment_escaper(&value), "");
        }
    }

    #[test]
    fn escaper_enum_dispatches_to_the_port() {
        for escaper in [
            Escaper::Attr,
            Escaper::Comment,
            Escaper::Css,
            Escaper::CssValue,
            Escaper::HtmlName,
            Escaper::Html,
            Escaper::JsRegexp,
            Escaper::JsStr,
            Escaper::JsTmplLit,
            Escaper::JsVal,
            Escaper::Nospace,
            Escaper::Rcdata,
            Escaper::Srcset,
            Escaper::UrlEscaper,
            Escaper::UrlFilter,
            Escaper::UrlNormalizer,
        ] {
            assert!(escaper.go_name().starts_with("_html_template_"));
            let value = string("<b>+</b>");
            let direct = match escaper {
                Escaper::Attr => attr_escaper(&value),
                Escaper::Comment => comment_escaper(&value),
                Escaper::Css => css_escaper(&value),
                Escaper::CssValue => css_value_filter(&value),
                Escaper::HtmlName => html_name_filter(&value),
                Escaper::Html => html_escaper(&value),
                Escaper::JsRegexp => js_regexp_escaper(&value),
                Escaper::JsStr => js_str_escaper(&value),
                Escaper::JsTmplLit => js_tmpl_lit_escaper(&value),
                Escaper::JsVal => js_val_escaper(&value),
                Escaper::Nospace => html_nospace_escaper(&value),
                Escaper::Rcdata => rcdata_escaper(&value),
                Escaper::Srcset => srcset_filter_and_escaper(&value),
                Escaper::UrlEscaper => url_escaper(&value),
                Escaper::UrlFilter => url_filter(&value),
                Escaper::UrlNormalizer => url_normalizer(&value),
            };
            assert_eq!(escaper.apply(&value), direct, "{:?}", escaper.go_name());
        }
    }

    #[test]
    fn replacement_tables_are_sorted_and_use_go_content_types() {
        // lookup() binary-searches, so every table must be strictly increasing.
        let tables: &[(&str, &[(u32, &str)])] = &[
            ("HTML_REPLACEMENT", HTML_REPLACEMENT),
            ("HTML_NORM_REPLACEMENT", HTML_NORM_REPLACEMENT),
            ("HTML_NOSPACE_REPLACEMENT", HTML_NOSPACE_REPLACEMENT),
            (
                "HTML_NOSPACE_NORM_REPLACEMENT",
                HTML_NOSPACE_NORM_REPLACEMENT,
            ),
            ("LOW_UNICODE_REPLACEMENT", LOW_UNICODE_REPLACEMENT),
            ("JS_STR_REPLACEMENT", JS_STR_REPLACEMENT),
            ("JS_BQ_STR_REPLACEMENT", JS_BQ_STR_REPLACEMENT),
            ("JS_STR_NORM_REPLACEMENT", JS_STR_NORM_REPLACEMENT),
            ("JS_REGEXP_REPLACEMENT", JS_REGEXP_REPLACEMENT),
            ("CSS_REPLACEMENT", CSS_REPLACEMENT),
        ];
        for (name, table) in tables {
            for pair in table.windows(2) {
                assert!(
                    pair[0].0 < pair[1].0,
                    "{name} is not sorted: {:#x} >= {:#x}",
                    pair[0].0,
                    pair[1].0
                );
            }
        }
        for kind in [
            ContentType::Plain,
            ContentType::Css,
            ContentType::Html,
            ContentType::HtmlAttr,
            ContentType::Js,
            ContentType::JsStr,
            ContentType::Url,
            ContentType::Srcset,
            ContentType::Unsafe,
        ] {
            assert!(kind.go_name().starts_with("contentType"));
        }
    }

    #[test]
    fn stringify_uses_go_semantics() {
        assert_eq!(stringify(&Value::Null), (String::new(), ContentType::Plain));
        assert_eq!(
            stringify(&html("<b>")),
            ("<b>".to_owned(), ContentType::Html)
        );
        assert_eq!(
            stringify(&string("x")),
            ("x".to_owned(), ContentType::Plain)
        );
        assert_eq!(
            stringify(&Value::Bool(true)),
            ("true".to_owned(), ContentType::Plain)
        );
        assert_eq!(
            stringify(&Value::List(vec![
                Value::Int(1),
                Value::Str("a".to_owned())
            ])),
            ("[1 a]".to_owned(), ContentType::Plain)
        );
    }

    /// Corpus cases that covered RFC 0005 gaps G12, G21 and the G19 URL
    /// content-type case. The escape pass now routes action values through
    /// these escapers, so the corresponding names left `KNOWN_GAPS`.
    #[test]
    fn g12_and_g21_corpus_classes_match_go() {
        // text/action-plus, text/action-html-specials, text/action-nul.
        assert_eq!(html_escaper(&string("a+b")), "a&#43;b");
        assert_eq!(
            html_escaper(&string("<b>&\"' +")),
            "&lt;b&gt;&amp;&#34;&#39; &#43;"
        );
        assert_eq!(html_escaper(&string("a\0b")), "a\u{fffd}b");

        // rcdata/textarea-plus, rcdata/title-plus.
        assert_eq!(rcdata_escaper(&string("a+b")), "a&#43;b");

        // js/event-string, attr/event-string-plus, attr/event-string-breakout.
        assert_eq!(js_str_escaper(&string("a'b")), r"a\u0027b");
        assert_eq!(js_str_escaper(&string("a+b")), r"a\u002bb");
        assert_eq!(
            js_str_escaper(&string("');alert(1);//")),
            r"\u0027);alert(1);\/\/"
        );

        // js/string-breakout, js/string-newline, js/string-plus.
        assert_eq!(
            js_str_escaper(&string("\"</script><b>")),
            r"\u0022\u003c\/script\u003e\u003cb\u003e"
        );
        assert_eq!(js_str_escaper(&string("a\nb")), r"a\nb");

        // js/template-literal.
        assert_eq!(
            js_tmpl_lit_escaper(&string("${alert(1)}")),
            r"\u0024\u007balert(1)\u007d"
        );

        // js/type-module (G10's MIME test, used by the escape pass).
        assert!(is_js_type("module"));

        // attr/plain-nil (G20): Null stringifies to "".
        assert_eq!(attr_escaper(&Value::Null), "");

        // attr/name-* (G8): the name filter rejects non-name values.
        for name in ["", "class onload", "onclick", "class onload=x", "a b"] {
            assert_eq!(html_name_filter(&string(name)), FILTER_FAILSAFE, "{name:?}");
        }
        assert_eq!(html_name_filter(&string("class")), "class");

        // url/archive, url/icon and friends (G21): every attribute Go's table
        // calls a URL is filtered, including the ones the old allowlist missed.
        for name in [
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
            "data-action",
            "data-url",
            "svg:href",
            "xlink:href",
        ] {
            assert_eq!(attr_type(name), ContentType::Url, "{name}");
            assert_eq!(
                url_filter(&string("javascript:alert(1)")),
                "#ZgotmplZ",
                "{name}"
            );
        }
        // ... while plain attributes and the special content types do not.
        assert_eq!(attr_type("title"), ContentType::Plain);
        assert_eq!(attr_type("onclick"), ContentType::Js);
        assert_eq!(attr_type("style"), ContentType::Css);
        assert_eq!(attr_type("srcset"), ContentType::Srcset);
        assert_eq!(attr_type("srcdoc"), ContentType::Html);
        assert_eq!(attr_type("content"), ContentType::Unsafe);

        // url/href-safe-html (G19): template.HTML bypasses no URL filter.
        assert_eq!(url_filter(&html("javascript:alert(1)")), "#ZgotmplZ");
    }
}
