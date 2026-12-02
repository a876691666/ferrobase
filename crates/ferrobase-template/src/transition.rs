//! Port of Go 1.26.4 `html/template/transition.go`.
//!
//! Every transition function takes a [`Context`] and a byte slice, and returns
//! the updated context plus the number of bytes consumed from the front of the
//! slice. Like Go, the scanners work on bytes rather than `char`s: every
//! delimiter is ASCII and byte offsets are what the escape pass uses.
//!
//! Three helpers that Go keeps in other files are included here because the
//! transitions call them directly and they work on bytes like the scanners they
//! serve:
//!
//! * [`attr_type`] from `attr.go` — `tTag` needs the attribute value type to
//!   pick `attrURL`/`attrStyle`/`attrScript`/`attrSrcset`. This is the
//!   byte-oriented copy returning the crate-local [`ContentType`] below;
//!   [`crate::escapers::attr_type`] is the `&str` version the escape pass uses
//!   to select escapers.
//! * [`next_js_ctx`] from `js.go` — `tJS` needs the one-token lookbehind that
//!   decides whether `/` is a regexp or division.
//! * [`decode_css`] from `css.go` — `tCSSStr` uses it to update URL parts;
//!   [`crate::escapers::decode_css`] is the `Vec<u8>`-building counterpart the
//!   CSS escapers use.
//!
//! `is_js_type` (`js.go`) lives in [`crate::escapers`] instead, because the
//! escape pass is its only caller. `escape.go`'s `contextAfterText`/`join`/
//! `nudge` live in [`crate::escape`].

// [`ContentType`] mirrors Go's `attr.go` verbatim, including the variants the
// text transitions never produce (`HTMLAttr`, `JSStr`).
#![allow(dead_code)]

use std::borrow::Cow;

use crate::context::{
    Attr, Context, ContextError, Delim, Element, ErrorCode, JsCtx, State, UrlPart, is_comment,
    is_in_script_literal,
};

const COMMENT_START: &[u8] = b"<!--";
const COMMENT_END: &[u8] = b"-->";
const SPECIAL_TAG_END_PREFIX: &[u8] = b"</";
const TAG_END_SEPARATORS: &[u8] = b"> \t\n\x0c/";
const BLOCK_COMMENT_END: &[u8] = b"*/";

/// Dispatches to the transition function for the context's state.
///
/// Go stores these in the `transitionFunc` array; a `match` avoids an index
/// panic and makes the `stateDead` hole explicit.
pub(crate) fn transition_func(c: Context, s: &[u8]) -> (Context, usize) {
    match c.state {
        State::Text => t_text(c, s),
        State::Tag => t_tag(c, s),
        State::AttrName => t_attr_name(c, s),
        State::AfterName => t_after_name(c, s),
        State::BeforeValue => t_before_value(c, s),
        State::HtmlComment => t_html_comment(c, s),
        State::Rcdata => t_special_tag_end(c, s),
        State::Attr => t_attr(c, s),
        State::Url => t_url(c, s),
        State::MetaContent => t_meta_content(c, s),
        State::MetaContentUrl => t_meta_content_url(c, s),
        State::Srcset => t_url(c, s),
        State::Js => t_js(c, s),
        State::JsDqStr | State::JsSqStr | State::JsRegexp => t_js_delimited(c, s),
        State::JsTemplateLiteral => t_js_template_literal(c, s),
        State::JsBlockComment | State::CssBlockComment => t_block_comment(c, s),
        State::JsLineComment
        | State::JsHtmlOpenComment
        | State::JsHtmlCloseComment
        | State::CssLineComment => t_line_comment(c, s),
        State::Css => t_css(c, s),
        State::CssDqStr | State::CssSqStr | State::CssDqUrl | State::CssSqUrl | State::CssUrl => {
            t_css_str(c, s)
        }
        State::Error => t_error(c, s),
        // Go's transitionFunc array stops at stateError: stateDead is only
        // reachable after break/continue, which Ferrobase does not support.
        State::Dead => t_error(c, s),
    }
}

/// `tText`: parses character data, stopping at `<!--`, a start tag or an end tag.
fn t_text(c: Context, s: &[u8]) -> (Context, usize) {
    let mut k = 0;
    loop {
        let Some(offset) = index_byte(&s[k..], b'<') else {
            return (c, s.len());
        };
        let i = k + offset;
        if i + 1 == s.len() {
            return (c, s.len());
        }
        if i + 4 <= s.len() && &s[i..i + 4] == COMMENT_START {
            return (
                Context {
                    state: State::HtmlComment,
                    ..Context::default()
                },
                i + 4,
            );
        }
        let mut i = i + 1;
        let mut end = false;
        if s[i] == b'/' {
            if i + 1 == s.len() {
                return (c, s.len());
            }
            end = true;
            i += 1;
        }
        let (j, mut element) = eat_tag_name(s, i);
        if j != i {
            if end {
                element = Element::None;
            }
            return (
                Context {
                    state: State::Tag,
                    element,
                    ..Context::default()
                },
                j,
            );
        }
        k = j;
    }
}

/// `tTag`: finds an attribute name or the end of the tag.
fn t_tag(c: Context, s: &[u8]) -> (Context, usize) {
    let i = eat_white_space(s, 0);
    if i == s.len() {
        return (c, s.len());
    }
    if s[i] == b'>' {
        // <meta> has no end tag, so transition straight back to text.
        if c.element == Element::Meta {
            return (
                Context {
                    state: State::Text,
                    ..Context::default()
                },
                i + 1,
            );
        }
        return (
            Context {
                state: element_content_type(c.element),
                element: c.element,
                ..Context::default()
            },
            i + 1,
        );
    }
    let j = match eat_attr_name(s, i) {
        Ok(j) => j,
        Err(error) => {
            return (
                Context {
                    state: State::Error,
                    err: Some(error),
                    ..Context::default()
                },
                s.len(),
            );
        }
    };
    if i == j {
        return (
            Context {
                state: State::Error,
                err: Some(ContextError::new(
                    ErrorCode::BadHtml,
                    format!(
                        "expected space, attr name, or end of tag, but got {}",
                        quote_go(&s[i..], 32)
                    ),
                )),
                ..Context::default()
            },
            s.len(),
        );
    }

    // Go lower-cases the attribute name before consulting `attrTypeMap`;
    // `to_lowercase` (rather than ASCII lowering) keeps Unicode mappings such
    // as U+212A KELVIN SIGN -> "k" identical.
    let attr_name = String::from_utf8_lossy(&s[i..j]).to_lowercase();
    let attr = if c.element == Element::Script && attr_name.as_bytes() == b"type" {
        Attr::ScriptType
    } else if c.element == Element::Meta && attr_name.as_bytes() == b"content" {
        Attr::MetaContent
    } else {
        match attr_type(attr_name.as_bytes()) {
            ContentType::Url => Attr::Url,
            ContentType::Css => Attr::Style,
            ContentType::Js => Attr::Script,
            ContentType::Srcset => Attr::Srcset,
            ContentType::Html
            | ContentType::HtmlAttr
            | ContentType::JsStr
            | ContentType::Plain
            | ContentType::Unsafe => Attr::None,
        }
    };

    let state = if j == s.len() {
        State::AttrName
    } else {
        State::AfterName
    };
    (
        Context {
            state,
            element: c.element,
            attr,
            ..Context::default()
        },
        j,
    )
}

/// `tAttrName`: consumes the rest of an attribute name.
fn t_attr_name(mut c: Context, s: &[u8]) -> (Context, usize) {
    match eat_attr_name(s, 0) {
        Ok(i) => {
            if i != s.len() {
                c.state = State::AfterName;
            }
            (c, i)
        }
        Err(error) => (
            Context {
                state: State::Error,
                err: Some(error),
                ..Context::default()
            },
            s.len(),
        ),
    }
}

/// `tAfterName`: consumes whitespace and an optional `=`.
fn t_after_name(mut c: Context, s: &[u8]) -> (Context, usize) {
    let i = eat_white_space(s, 0);
    if i == s.len() {
        return (c, s.len());
    }
    if s[i] != b'=' {
        // A valueless attribute, or the tag ended with '>'.
        c.state = State::Tag;
        return (c, i);
    }
    c.state = State::BeforeValue;
    (c, i + 1)
}

/// `tBeforeValue`: consumes whitespace, the attribute delimiter and quotes.
fn t_before_value(mut c: Context, s: &[u8]) -> (Context, usize) {
    let mut i = eat_white_space(s, 0);
    if i == s.len() {
        return (c, s.len());
    }
    let mut delim = Delim::SpaceOrTagEnd;
    match s[i] {
        b'\'' => {
            delim = Delim::SingleQuote;
            i += 1;
        }
        b'"' => {
            delim = Delim::DoubleQuote;
            i += 1;
        }
        _ => {}
    }
    c.state = attr_start_state(c.attr);
    c.delim = delim;
    (c, i)
}

/// `tHTMLCmt`: consumes until `-->`.
fn t_html_comment(c: Context, s: &[u8]) -> (Context, usize) {
    match index_of(s, COMMENT_END) {
        Some(i) => (Context::default(), i + 3),
        None => (c, s.len()),
    }
}

/// Element-specific end markers for special element bodies.
fn special_tag_end_marker(element: Element) -> &'static [u8] {
    match element {
        Element::Script => b"script",
        Element::Style => b"style",
        Element::Textarea => b"textarea",
        Element::Title => b"title",
        Element::Meta => b"",
        Element::None => b"",
    }
}

/// `tSpecialTagEnd`: looks for the end tag of a raw text or RCDATA element.
fn t_special_tag_end(c: Context, s: &[u8]) -> (Context, usize) {
    if c.element != Element::None {
        // Script end tags inside script literals are ignored so the escape
        // pass can rewrite them to `\x3C/script`.
        if c.element == Element::Script && (is_in_script_literal(c.state) || is_comment(c.state)) {
            return (c, s.len());
        }
        if let Some(i) = index_tag_end(s, special_tag_end_marker(c.element)) {
            return (Context::default(), i);
        }
    }
    (c, s.len())
}

/// `indexTagEnd`: finds a case-insensitive `</tag` followed by a separator.
///
/// Go returns `-1` when absent; `None` is the Rust spelling of that sentinel.
pub(crate) fn index_tag_end(s: &[u8], tag: &[u8]) -> Option<usize> {
    let mut rest = s;
    let mut offset = 0;
    loop {
        let prefix = index_of(rest, SPECIAL_TAG_END_PREFIX)?;
        rest = &rest[prefix + SPECIAL_TAG_END_PREFIX.len()..];
        if tag.len() <= rest.len() && rest[..tag.len()].eq_ignore_ascii_case(tag) {
            rest = &rest[tag.len()..];
            if !rest.is_empty() && TAG_END_SEPARATORS.contains(&rest[0]) {
                return Some(offset + prefix);
            }
            offset += tag.len();
        }
        offset += prefix + SPECIAL_TAG_END_PREFIX.len();
    }
}

/// `tAttr`: attribute text consumes the whole input.
fn t_attr(c: Context, s: &[u8]) -> (Context, usize) {
    (c, s.len())
}

/// `tURL`: advances the URL part after consuming text.
fn t_url(mut c: Context, s: &[u8]) -> (Context, usize) {
    if s.iter().any(|&b| b == b'#' || b == b'?') {
        c.url_part = UrlPart::QueryOrFrag;
    } else if eat_white_space(s, 0) != s.len() && c.url_part == UrlPart::None {
        // HTML5's "valid URL potentially surrounded by spaces".
        c.url_part = UrlPart::PreQuery;
    }
    (c, s.len())
}

/// `tJS`: JS expression state, one token of lookbehind for `/`.
fn t_js(mut c: Context, s: &[u8]) -> (Context, usize) {
    let Some(i) = index_any(s, b"\"`'/{}<-#") else {
        c.js_ctx = next_js_ctx(s, c.js_ctx);
        return (c, s.len());
    };
    c.js_ctx = next_js_ctx(&s[..i], c.js_ctx);
    match s[i] {
        b'"' => {
            c.state = State::JsDqStr;
            c.js_ctx = JsCtx::Regexp;
        }
        b'\'' => {
            c.state = State::JsSqStr;
            c.js_ctx = JsCtx::Regexp;
        }
        b'`' => {
            c.state = State::JsTemplateLiteral;
            c.js_ctx = JsCtx::Regexp;
        }
        b'/' => {
            if i + 1 < s.len() && s[i + 1] == b'/' {
                c.state = State::JsLineComment;
                return (c, i + 2);
            } else if i + 1 < s.len() && s[i + 1] == b'*' {
                c.state = State::JsBlockComment;
                return (c, i + 2);
            } else if c.js_ctx == JsCtx::Regexp {
                c.state = State::JsRegexp;
            } else if c.js_ctx == JsCtx::DivOp {
                c.js_ctx = JsCtx::Regexp;
            } else {
                return (
                    Context {
                        state: State::Error,
                        err: Some(ContextError::new(
                            ErrorCode::SlashAmbig,
                            format!(
                                "'/' could start a division or regexp: {}",
                                quote_go(&s[i..], 32)
                            ),
                        )),
                        ..Context::default()
                    },
                    s.len(),
                );
            }
        }
        // ECMAScript Appendix B.1.1 HTML-like comments: the whole line after
        // `<!--` or `-->` is ignored, exactly like `//`.
        b'<' => {
            if i + 4 <= s.len() && &s[i..i + 4] == COMMENT_START {
                c.state = State::JsHtmlOpenComment;
                return (c, i + 4);
            }
        }
        b'-' => {
            if i + 3 <= s.len() && &s[i..i + 3] == COMMENT_END {
                c.state = State::JsHtmlCloseComment;
                return (c, i + 3);
            }
        }
        // ECMAScript hashbang comment (Section 12.5).
        b'#' => {
            if i + 1 < s.len() && s[i + 1] == b'!' {
                c.state = State::JsLineComment;
                return (c, i + 2);
            }
        }
        b'{' => {
            if c.js_brace_depth.is_empty() {
                return (c, i + 1);
            }
            if let Some(depth) = c.js_brace_depth.last_mut() {
                *depth += 1;
            }
        }
        b'}' => {
            if c.js_brace_depth.is_empty() {
                return (c, i + 1);
            }
            // A brace cannot be escaped in a way that is not already a syntax
            // error, so `\}` counts as `}` and the script is broken anyway.
            if let Some(depth) = c.js_brace_depth.last_mut() {
                *depth -= 1;
                if *depth >= 0 {
                    return (c, i + 1);
                }
            }
            c.js_brace_depth.pop();
            c.state = State::JsTemplateLiteral;
        }
        _ => unreachable!("index_any only returns characters handled above"),
    }
    (c, i + 1)
}

/// `tJSTmpl`: JS template literal state.
fn t_js_template_literal(mut c: Context, s: &[u8]) -> (Context, usize) {
    let mut k = 0;
    while let Some(offset) = index_any(&s[k..], b"`\\$") {
        let mut i = k + offset;
        match s[i] {
            b'\\' => {
                i += 1;
                if i == s.len() {
                    return (
                        Context {
                            state: State::Error,
                            err: Some(ContextError::new(
                                ErrorCode::PartialEscape,
                                format!(
                                    "unfinished escape sequence in JS string: {}",
                                    quote_go(s, 32)
                                ),
                            )),
                            ..Context::default()
                        },
                        s.len(),
                    );
                }
            }
            b'$' => {
                if i + 2 <= s.len() && s[i + 1] == b'{' {
                    c.js_brace_depth.push(0);
                    c.state = State::Js;
                    return (c, i + 2);
                }
            }
            b'`' => {
                c.state = State::Js;
                return (c, i + 1);
            }
            _ => unreachable!("index_any only returns characters handled above"),
        }
        k = i + 1;
    }
    (c, s.len())
}

/// `tJSDelimited`: JS string and regexp literal states.
fn t_js_delimited(mut c: Context, s: &[u8]) -> (Context, usize) {
    let specials: &[u8] = match c.state {
        State::JsSqStr => b"\\'",
        State::JsRegexp => b"\\/[]",
        _ => b"\\\"",
    };

    let mut k = 0;
    let mut in_charset = false;
    while let Some(offset) = index_any(&s[k..], specials) {
        let mut i = k + offset;
        match s[i] {
            b'\\' => {
                i += 1;
                if i == s.len() {
                    return (
                        Context {
                            state: State::Error,
                            err: Some(ContextError::new(
                                ErrorCode::PartialEscape,
                                format!(
                                    "unfinished escape sequence in JS string: {}",
                                    quote_go(s, 32)
                                ),
                            )),
                            ..Context::default()
                        },
                        s.len(),
                    );
                }
            }
            b'[' => in_charset = true,
            b']' => in_charset = false,
            b'/' => {
                // In a regexp, `</script` must not close the literal; the
                // escape pass rewrites it to `\x3C/script`.
                if i > 0 && i + 7 <= s.len() && s[i - 1..i + 7].eq_ignore_ascii_case(b"</script") {
                    i += 1;
                } else if !in_charset {
                    c.state = State::Js;
                    c.js_ctx = JsCtx::DivOp;
                    return (c, i + 1);
                }
            }
            _ => {
                // The ending quote.
                if !in_charset {
                    c.state = State::Js;
                    c.js_ctx = JsCtx::DivOp;
                    return (c, i + 1);
                }
            }
        }
        k = i + 1;
    }

    if in_charset {
        // Making context richer would allow interpolation into charsets.
        return (
            Context {
                state: State::Error,
                err: Some(ContextError::new(
                    ErrorCode::PartialCharset,
                    format!("unfinished JS regexp charset: {}", quote_go(s, 32)),
                )),
                ..Context::default()
            },
            s.len(),
        );
    }

    (c, s.len())
}

/// `tBlockCmt`: JS and CSS block comments.
fn t_block_comment(mut c: Context, s: &[u8]) -> (Context, usize) {
    let Some(i) = index_of(s, BLOCK_COMMENT_END) else {
        return (c, s.len());
    };
    match c.state {
        State::JsBlockComment => c.state = State::Js,
        State::CssBlockComment => c.state = State::Css,
        other => {
            debug_assert!(false, "t_block_comment called in {other}");
            return (c, s.len());
        }
    }
    (c, i + 2)
}

/// `tLineCmt`: JS/CSS line comments and JS HTML-like comments.
fn t_line_comment(mut c: Context, s: &[u8]) -> (Context, usize) {
    let (i, end_state) = match c.state {
        State::JsLineComment | State::JsHtmlOpenComment | State::JsHtmlCloseComment => {
            (index_js_line_terminator(s), State::Js)
        }
        State::CssLineComment => (index_any(s, b"\n\x0c\r"), State::Css),
        other => {
            debug_assert!(false, "t_line_comment called in {other}");
            return (c, s.len());
        }
    };
    match i {
        Some(i) => {
            c.state = end_state;
            // The terminator is not part of the comment and is consumed by
            // the following transition.
            (c, i)
        }
        None => (c, s.len()),
    }
}

/// `tCSS`: CSS state, tracking strings, comments and `url(...)`.
fn t_css(mut c: Context, s: &[u8]) -> (Context, usize) {
    let mut k = 0;
    loop {
        let Some(offset) = index_any(&s[k..], b"(\"'/") else {
            return (c, s.len());
        };
        let i = k + offset;
        match s[i] {
            b'(' => {
                // Look for `url` to the left.
                let p = trim_right_bytes(&s[..i], b"\t\n\x0c\r ");
                if ends_with_css_keyword(p, b"url") {
                    let rest = trim_left_bytes(&s[i + 1..], b"\t\n\x0c\r ");
                    let mut j = s.len() - rest.len();
                    if j != s.len() && s[j] == b'"' {
                        c.state = State::CssDqUrl;
                        j += 1;
                    } else if j != s.len() && s[j] == b'\'' {
                        c.state = State::CssSqUrl;
                        j += 1;
                    } else {
                        c.state = State::CssUrl;
                    }
                    return (c, j);
                }
            }
            b'/' => {
                if i + 1 < s.len() {
                    match s[i + 1] {
                        b'/' => {
                            c.state = State::CssLineComment;
                            return (c, i + 2);
                        }
                        b'*' => {
                            c.state = State::CssBlockComment;
                            return (c, i + 2);
                        }
                        _ => {}
                    }
                }
            }
            b'"' => {
                c.state = State::CssDqStr;
                return (c, i + 1);
            }
            b'\'' => {
                c.state = State::CssSqStr;
                return (c, i + 1);
            }
            _ => {}
        }
        k = i + 1;
    }
}

/// `tCSSStr`: CSS string and URL states.
fn t_css_str(mut c: Context, s: &[u8]) -> (Context, usize) {
    let end_and_esc: &[u8] = match c.state {
        State::CssDqStr | State::CssDqUrl => b"\\\"",
        State::CssSqStr | State::CssSqUrl => b"\\'",
        // Unquoted URLs end with a newline or close parenthesis.
        State::CssUrl => b"\\\t\n\x0c\r )",
        other => {
            debug_assert!(false, "t_css_str called in {other}");
            return (c, s.len());
        }
    };

    let mut k = 0;
    loop {
        let Some(offset) = index_any(&s[k..], end_and_esc) else {
            let (next, nread) = t_url(c, &decode_css(&s[k..]));
            return (next, k + nread);
        };
        let mut i = k + offset;
        if s[i] == b'\\' {
            i += 1;
            if i == s.len() {
                return (
                    Context {
                        state: State::Error,
                        err: Some(ContextError::new(
                            ErrorCode::PartialEscape,
                            format!(
                                "unfinished escape sequence in CSS string: {}",
                                quote_go(s, 32)
                            ),
                        )),
                        ..Context::default()
                    },
                    s.len(),
                );
            }
        } else {
            c.state = State::Css;
            return (c, i + 1);
        }
        let (next, _) = t_url(c, &decode_css(&s[..i + 1]));
        c = next;
        k = i + 1;
    }
}

/// `tError`: the error state consumes the whole input.
fn t_error(c: Context, s: &[u8]) -> (Context, usize) {
    (c, s.len())
}

/// `tMetaContent`: looks for `url=` inside a `<meta content>` value.
fn t_meta_content(mut c: Context, s: &[u8]) -> (Context, usize) {
    for (i, window) in s.windows(3).enumerate() {
        if i + 3 < s.len() && window.eq_ignore_ascii_case(b"url") {
            let j = eat_white_space(s, i + 3);
            if j < s.len() && s[j] == b'=' {
                c.state = State::MetaContentUrl;
                return (c, j + 1);
            }
        }
    }
    (c, s.len())
}

/// `tMetaContentURL`: consumes until `;` and returns to `meta content`.
fn t_meta_content_url(mut c: Context, s: &[u8]) -> (Context, usize) {
    for (i, &byte) in s.iter().enumerate() {
        if byte == b';' {
            c.state = State::MetaContent;
            return (c, i + 1);
        }
    }
    (c, s.len())
}

/// `eatAttrName`: returns the end of an attribute name.
pub(crate) fn eat_attr_name(s: &[u8], i: usize) -> Result<usize, ContextError> {
    for (j, &byte) in s.iter().enumerate().skip(i) {
        match byte {
            b' ' | b'\t' | b'\n' | b'\x0c' | b'\r' | b'=' | b'>' => return Ok(j),
            b'\'' | b'"' | b'<' => {
                return Err(ContextError::new(
                    ErrorCode::BadHtml,
                    format!(
                        "{} in attribute name: {}",
                        quote_go(&[byte], 1),
                        quote_go(s, 32)
                    ),
                ));
            }
            _ => {}
        }
    }
    Ok(s.len())
}

/// `eatTagName`: returns the end of a tag name and its special element type.
pub(crate) fn eat_tag_name(s: &[u8], i: usize) -> (usize, Element) {
    if i == s.len() || !s[i].is_ascii_alphabetic() {
        return (i, Element::None);
    }
    let mut j = i + 1;
    while j < s.len() {
        let x = s[j];
        if x.is_ascii_alphanumeric() {
            j += 1;
            continue;
        }
        // Allow "x-y" and "x:y", but not "x-", "-y" or "x--y".
        if (x == b':' || x == b'-') && j + 1 < s.len() && s[j + 1].is_ascii_alphanumeric() {
            j += 2;
            continue;
        }
        break;
    }
    (j, element_from_name(&s[i..j]))
}

/// `eatWhiteSpace`: returns the end of a run of HTML whitespace.
pub(crate) fn eat_white_space(s: &[u8], i: usize) -> usize {
    for (j, &byte) in s.iter().enumerate().skip(i) {
        match byte {
            b' ' | b'\t' | b'\n' | b'\x0c' | b'\r' => {}
            _ => return j,
        }
    }
    s.len()
}

/// The `elementContentType` array from Go.
pub(crate) fn element_content_type(element: Element) -> State {
    match element {
        Element::None => State::Text,
        Element::Script => State::Js,
        Element::Style => State::Css,
        Element::Textarea => State::Rcdata,
        Element::Title => State::Rcdata,
        Element::Meta => State::Text,
    }
}

/// Maps a tag name (already ASCII-only) to its special element.
fn element_from_name(name: &[u8]) -> Element {
    if name.eq_ignore_ascii_case(b"script") {
        Element::Script
    } else if name.eq_ignore_ascii_case(b"style") {
        Element::Style
    } else if name.eq_ignore_ascii_case(b"textarea") {
        Element::Textarea
    } else if name.eq_ignore_ascii_case(b"title") {
        Element::Title
    } else if name.eq_ignore_ascii_case(b"meta") {
        Element::Meta
    } else {
        Element::None
    }
}

/// The state an attribute value starts in.
fn attr_start_state(attr: Attr) -> State {
    match attr {
        Attr::None => State::Attr,
        Attr::Script => State::Js,
        Attr::ScriptType => State::Attr,
        Attr::Style => State::Css,
        Attr::Url => State::Url,
        Attr::Srcset => State::Srcset,
        Attr::MetaContent => State::MetaContent,
    }
}

/// A port of Go's `contentType`, limited to what `attrType` can return.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContentType {
    /// Plain text.
    Plain,
    /// CSS.
    Css,
    /// HTML.
    Html,
    /// HTML attribute.
    HtmlAttr,
    /// JavaScript expression.
    Js,
    /// JavaScript string.
    JsStr,
    /// URL.
    Url,
    /// `srcset`.
    Srcset,
    /// Affects how content is encoded or interpreted.
    Unsafe,
}

/// Go's `attrType`: the lower-case attribute name's value type.
///
/// The table is verbatim Go 1.26.4 `attr.go`, kept in step with the `&str`
/// table in [`crate::escapers`] when the Go pin moves.
pub(crate) fn attr_type(name: &[u8]) -> ContentType {
    let mut name = name;
    if name.starts_with(b"data-") {
        // Strip `data-` so custom-attribute heuristics apply.
        name = &name[5..];
    } else if let Some(colon) = name.iter().position(|&b| b == b':') {
        if &name[..colon] == b"xmlns" {
            return ContentType::Url;
        }
        // Treat svg:href and xlink:href as href below.
        name = &name[colon + 1..];
    }
    if let Some(content_type) = attr_type_map(name) {
        return content_type;
    }
    // Treat partial event handler names as script.
    if name.starts_with(b"on") {
        return ContentType::Js;
    }
    // Custom attributes like data-url or g:tweetUrl hold URLs.
    if index_of(name, b"src").is_some()
        || index_of(name, b"uri").is_some()
        || index_of(name, b"url").is_some()
    {
        return ContentType::Url;
    }
    ContentType::Plain
}

/// The verbatim `attrTypeMap` from Go 1.26.4.
fn attr_type_map(name: &[u8]) -> Option<ContentType> {
    let content_type = match name {
        b"accept" => ContentType::Plain,
        b"accept-charset" => ContentType::Unsafe,
        b"action" => ContentType::Url,
        b"alt" => ContentType::Plain,
        b"archive" => ContentType::Url,
        b"async" => ContentType::Unsafe,
        b"autocomplete" => ContentType::Plain,
        b"autofocus" => ContentType::Plain,
        b"autoplay" => ContentType::Plain,
        b"background" => ContentType::Url,
        b"border" => ContentType::Plain,
        b"checked" => ContentType::Plain,
        b"cite" => ContentType::Url,
        b"challenge" => ContentType::Unsafe,
        b"charset" => ContentType::Unsafe,
        b"class" => ContentType::Plain,
        b"classid" => ContentType::Url,
        b"codebase" => ContentType::Url,
        b"cols" => ContentType::Plain,
        b"colspan" => ContentType::Plain,
        b"content" => ContentType::Unsafe,
        b"contenteditable" => ContentType::Plain,
        b"contextmenu" => ContentType::Plain,
        b"controls" => ContentType::Plain,
        b"coords" => ContentType::Plain,
        b"crossorigin" => ContentType::Unsafe,
        b"data" => ContentType::Url,
        b"datetime" => ContentType::Plain,
        b"default" => ContentType::Plain,
        b"defer" => ContentType::Unsafe,
        b"dir" => ContentType::Plain,
        b"dirname" => ContentType::Plain,
        b"disabled" => ContentType::Plain,
        b"draggable" => ContentType::Plain,
        b"dropzone" => ContentType::Plain,
        b"enctype" => ContentType::Unsafe,
        b"for" => ContentType::Plain,
        b"form" => ContentType::Unsafe,
        b"formaction" => ContentType::Url,
        b"formenctype" => ContentType::Unsafe,
        b"formmethod" => ContentType::Unsafe,
        b"formnovalidate" => ContentType::Unsafe,
        b"formtarget" => ContentType::Plain,
        b"headers" => ContentType::Plain,
        b"height" => ContentType::Plain,
        b"hidden" => ContentType::Plain,
        b"high" => ContentType::Plain,
        b"href" => ContentType::Url,
        b"hreflang" => ContentType::Plain,
        b"http-equiv" => ContentType::Unsafe,
        b"icon" => ContentType::Url,
        b"id" => ContentType::Plain,
        b"ismap" => ContentType::Plain,
        b"keytype" => ContentType::Unsafe,
        b"kind" => ContentType::Plain,
        b"label" => ContentType::Plain,
        b"lang" => ContentType::Plain,
        b"language" => ContentType::Unsafe,
        b"list" => ContentType::Plain,
        b"longdesc" => ContentType::Url,
        b"loop" => ContentType::Plain,
        b"low" => ContentType::Plain,
        b"manifest" => ContentType::Url,
        b"max" => ContentType::Plain,
        b"maxlength" => ContentType::Plain,
        b"media" => ContentType::Plain,
        b"mediagroup" => ContentType::Plain,
        b"method" => ContentType::Unsafe,
        b"min" => ContentType::Plain,
        b"multiple" => ContentType::Plain,
        b"name" => ContentType::Plain,
        b"novalidate" => ContentType::Unsafe,
        b"open" => ContentType::Plain,
        b"optimum" => ContentType::Plain,
        b"pattern" => ContentType::Unsafe,
        b"placeholder" => ContentType::Plain,
        b"poster" => ContentType::Url,
        b"profile" => ContentType::Url,
        b"preload" => ContentType::Plain,
        b"pubdate" => ContentType::Plain,
        b"radiogroup" => ContentType::Plain,
        b"readonly" => ContentType::Plain,
        b"rel" => ContentType::Unsafe,
        b"required" => ContentType::Plain,
        b"reversed" => ContentType::Plain,
        b"rows" => ContentType::Plain,
        b"rowspan" => ContentType::Plain,
        b"sandbox" => ContentType::Unsafe,
        b"spellcheck" => ContentType::Plain,
        b"scope" => ContentType::Plain,
        b"scoped" => ContentType::Plain,
        b"seamless" => ContentType::Plain,
        b"selected" => ContentType::Plain,
        b"shape" => ContentType::Plain,
        b"size" => ContentType::Plain,
        b"sizes" => ContentType::Plain,
        b"span" => ContentType::Plain,
        b"src" => ContentType::Url,
        b"srcdoc" => ContentType::Html,
        b"srclang" => ContentType::Plain,
        b"srcset" => ContentType::Srcset,
        b"start" => ContentType::Plain,
        b"step" => ContentType::Plain,
        b"style" => ContentType::Css,
        b"tabindex" => ContentType::Plain,
        b"target" => ContentType::Plain,
        b"title" => ContentType::Plain,
        b"type" => ContentType::Unsafe,
        b"usemap" => ContentType::Url,
        b"value" => ContentType::Unsafe,
        b"width" => ContentType::Plain,
        b"wrap" => ContentType::Plain,
        b"xmlns" => ContentType::Url,
        _ => return None,
    };
    Some(content_type)
}

/// JS whitespace as defined by the `\s` character class.
fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{000C}'
            | '\n'
            | '\r'
            | '\t'
            | '\u{000B}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// Trims trailing JS whitespace, keeping the suffix as a byte slice.
fn trim_right_js_whitespace(s: &[u8]) -> &[u8] {
    if let Ok(text) = std::str::from_utf8(s) {
        let trimmed = text.trim_end_matches(is_js_whitespace);
        return &s[..trimmed.len()];
    }
    // Invalid UTF-8 cannot carry a multi-byte JS space; trim ASCII only.
    let mut end = s.len();
    while end != 0 && matches!(s[end - 1], b'\x0c' | b'\n' | b'\r' | b'\t' | b'\x0b' | b' ') {
        end -= 1;
    }
    &s[..end]
}

/// `nextJSCtx`: whether a following `/` starts a regexp or a division.
///
/// One token of lookbehind, based on the draft JavaScript 2.0 lexical
/// grammar. It intentionally keeps Go's approximation, including its known
/// failure on `x = ++/foo/i`.
pub(crate) fn next_js_ctx(s: &[u8], preceding: JsCtx) -> JsCtx {
    let s = trim_right_js_whitespace(s);
    if s.is_empty() {
        return preceding;
    }

    match s[s.len() - 1] {
        b'+' | b'-' => {
            // ++ and -- are not regexp preceders; + and - are, whether used
            // as infix or prefix operators. Count adjacent signs.
            let sign = s[s.len() - 1];
            let mut start = s.len() - 1;
            while start > 0 && s[start - 1] == sign {
                start -= 1;
            }
            if (s.len() - start) & 1 == 1 {
                JsCtx::Regexp
            } else {
                JsCtx::DivOp
            }
        }
        b'.' => {
            // Handle "42.".
            if s.len() != 1 && s[s.len() - 2].is_ascii_digit() {
                JsCtx::DivOp
            } else {
                JsCtx::Regexp
            }
        }
        // Punctuators that only end binary operators.
        b',' | b'<' | b'>' | b'=' | b'*' | b'%' | b'&' | b'|' | b'^' | b'?' => JsCtx::Regexp,
        // Prefix operators.
        b'!' | b'~' => JsCtx::Regexp,
        // Open brackets.
        b'(' | b'[' => JsCtx::Regexp,
        // Punctuators that precede expression starts.
        b':' | b';' | b'{' => JsCtx::Regexp,
        // Close braces can precede a division op, but in practice object
        // literals are not divided; Go's heuristic prefers regexp here.
        b'}' => JsCtx::Regexp,
        _ => {
            // Look for an identifier and check for a regexp-preceding keyword.
            let mut j = s.len();
            while j > 0 && is_js_ident_part(s[j - 1]) {
                j -= 1;
            }
            if REGEXP_PRECEDER_KEYWORDS.contains(&&s[j..]) {
                JsCtx::Regexp
            } else {
                JsCtx::DivOp
            }
        }
    }
}

/// Keywords that can precede a regexp literal.
const REGEXP_PRECEDER_KEYWORDS: [&[u8]; 14] = [
    b"break",
    b"case",
    b"continue",
    b"delete",
    b"do",
    b"else",
    b"finally",
    b"in",
    b"instanceof",
    b"return",
    b"throw",
    b"try",
    b"typeof",
    b"void",
];

/// Reports whether a byte is part of a JS identifier.
fn is_js_ident_part(byte: u8) -> bool {
    byte == b'$'
        || byte.is_ascii_digit()
        || byte.is_ascii_uppercase()
        || byte == b'_'
        || byte.is_ascii_lowercase()
}

/// `decodeCSS`: decodes CSS3 escapes in a sequence of string characters.
///
/// Returns the input unchanged when there is no backslash. [`crate::escapers`]
/// carries the `Vec<u8>`-building variant used by the CSS escapers.
pub(crate) fn decode_css(s: &[u8]) -> Cow<'_, [u8]> {
    if index_byte(s, b'\\').is_none() {
        return Cow::Borrowed(s);
    }
    // A UTF-8 encoding is never longer than one byte plus the hex digits.
    let mut out = Vec::with_capacity(s.len());
    let mut rest = s;
    loop {
        let i = index_byte(rest, b'\\').unwrap_or(rest.len());
        out.extend_from_slice(&rest[..i]);
        rest = &rest[i..];
        if rest.len() < 2 {
            break;
        }
        if is_hex(rest[1]) {
            // unicode ::= '\' [0-9a-fA-F]{1,6} wc?
            let mut j = 2;
            while j < rest.len() && j < 7 && is_hex(rest[j]) {
                j += 1;
            }
            let mut r = hex_decode(&rest[1..j]);
            if r > 0x10FFFF {
                r /= 16;
                j -= 1;
            }
            let ch = char::from_u32(r).unwrap_or('\u{FFFD}');
            let mut buf = [0u8; 4];
            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            rest = skip_css_space(&rest[j..]);
        } else {
            // `\\` decodes to `\` and `\"` to `"`.
            let (ch, n) = decode_first_rune(&rest[1..]);
            let mut buf = [0u8; 4];
            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            rest = &rest[1 + n..];
        }
    }
    Cow::Owned(out)
}

/// `endsWithCSSKeyword`: whether `b` ends with the ident `keyword`.
pub(crate) fn ends_with_css_keyword(b: &[u8], keyword: &[u8]) -> bool {
    let Some(i) = b.len().checked_sub(keyword.len()) else {
        return false;
    };
    if i != 0 {
        let (last, _) = decode_last_rune(&b[..i]);
        if is_css_nmchar(last as u32) {
            // Too long: the keyword is part of a longer identifier.
            return false;
        }
    }
    b[i..].eq_ignore_ascii_case(keyword)
}

/// `isCSSNmchar`: whether a rune may appear anywhere in a CSS identifier.
pub(crate) fn is_css_nmchar(r: u32) -> bool {
    (u32::from(b'a')..=u32::from(b'z')).contains(&r)
        || (u32::from(b'A')..=u32::from(b'Z')).contains(&r)
        || (u32::from(b'0')..=u32::from(b'9')).contains(&r)
        || r == u32::from(b'-')
        || r == u32::from(b'_')
        || (0x80..=0xD7FF).contains(&r)
        || (0xE000..=0xFFFD).contains(&r)
        || (0x10000..=0x10FFFF).contains(&r)
}

/// `skipCSSSpace`: skips one CSS whitespace character.
fn skip_css_space(c: &[u8]) -> &[u8] {
    if c.is_empty() {
        return c;
    }
    match c[0] {
        b'\t' | b'\n' | b'\x0c' | b' ' => &c[1..],
        b'\r' => {
            // CSS3's wc production has a probable spec error around CRLF.
            if c.len() >= 2 && c[1] == b'\n' {
                &c[2..]
            } else {
                &c[1..]
            }
        }
        _ => c,
    }
}

/// Reports whether `byte` is a hex digit.
fn is_hex(byte: u8) -> bool {
    byte.is_ascii_hexdigit()
}

/// `hexDecode`: decodes a short hex digit sequence.
fn hex_decode(s: &[u8]) -> u32 {
    let mut n = 0u32;
    for &byte in s {
        n = (n << 4)
            | match byte {
                b'0'..=b'9' => u32::from(byte - b'0'),
                b'a'..=b'f' => u32::from(byte - b'a') + 10,
                b'A'..=b'F' => u32::from(byte - b'A') + 10,
                _ => unreachable!("hex_decode called with a non-hex digit"),
            };
    }
    n
}

/// Decodes the first UTF-8 rune of `s`, or `U+FFFD`/1 byte on invalid input.
fn decode_first_rune(s: &[u8]) -> (char, usize) {
    match std::str::from_utf8(s) {
        Ok(text) => text
            .chars()
            .next()
            .map_or(('\u{FFFD}', 1), |c| (c, c.len_utf8())),
        Err(error) => {
            let valid = &s[..error.valid_up_to()];
            match std::str::from_utf8(valid)
                .ok()
                .and_then(|text| text.chars().next())
            {
                Some(c) => (c, c.len_utf8()),
                None => ('\u{FFFD}', 1),
            }
        }
    }
}

/// Decodes the last UTF-8 rune of `s`, or `U+FFFD`/1 byte on invalid input.
fn decode_last_rune(s: &[u8]) -> (char, usize) {
    match std::str::from_utf8(s) {
        Ok(text) => text
            .chars()
            .next_back()
            .map_or(('\u{FFFD}', 1), |c| (c, c.len_utf8())),
        Err(_) => ('\u{FFFD}', 1),
    }
}

/// Finds the first JS line terminator (including U+2028 and U+2029).
fn index_js_line_terminator(s: &[u8]) -> Option<usize> {
    let mut best: Option<usize> = None;
    for needle in [
        &b"\n"[..],
        &b"\r"[..],
        "\u{2028}".as_bytes(),
        "\u{2029}".as_bytes(),
    ] {
        if let Some(i) = index_of(s, needle) {
            best = Some(best.map_or(i, |current| current.min(i)));
        }
    }
    best
}

/// Returns the first index of `needle` in `s`.
fn index_byte(s: &[u8], needle: u8) -> Option<usize> {
    s.iter().position(|&byte| byte == needle)
}

/// Returns the first index of any byte in `needles`.
fn index_any(s: &[u8], needles: &[u8]) -> Option<usize> {
    s.iter().position(|byte| needles.contains(byte))
}

/// Returns the first index of the subslice `needle` in `s`.
fn index_of(s: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if needle.len() > s.len() {
        return None;
    }
    s.windows(needle.len()).position(|window| window == needle)
}

/// Trims any byte in `set` from the left.
fn trim_left_bytes<'a>(s: &'a [u8], set: &[u8]) -> &'a [u8] {
    let i = s
        .iter()
        .position(|byte| !set.contains(byte))
        .unwrap_or(s.len());
    &s[i..]
}

/// Trims any byte in `set` from the right.
fn trim_right_bytes<'a>(s: &'a [u8], set: &[u8]) -> &'a [u8] {
    let i = s
        .iter()
        .rposition(|byte| !set.contains(byte))
        .map_or(0, |i| i + 1);
    &s[..i]
}

/// Quotes bytes like Go's `%.<max>q` for an error description.
fn quote_go(bytes: &[u8], max: usize) -> String {
    let mut out = String::from("\"");
    for &byte in bytes.iter().take(max) {
        match byte {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x20..=0x7e => out.push(byte as char),
            _ => out.push_str(&format!("\\x{byte:02x}")),
        }
    }
    out.push('"');
    out
}
#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // Go-style context setup.
    use super::*;

    /// Test-only port of the `escape.go` driver that feeds text to transitions.
    ///
    /// This is a reference oracle for the Go vectors, not production code.
    /// [`crate::escape`] owns the real `contextAfterText`; entity decoding is
    /// omitted, so the generated table below excludes inputs containing `&`.
    fn context_after_text(c: Context, s: &[u8]) -> (Context, usize) {
        if c.delim == Delim::None {
            let (next, i) = t_special_tag_end(c.clone(), s);
            if i == 0 {
                return (next, 0);
            }
            return transition_func(c, &s[..i]);
        }

        let delim_ends: &[u8] = match c.delim {
            Delim::DoubleQuote => b"\"",
            Delim::SingleQuote => b"'",
            Delim::SpaceOrTagEnd => b" \t\n\x0c\r>",
            Delim::None => unreachable!("delim checked above"),
        };
        let i = index_any(s, delim_ends).unwrap_or(s.len());
        if c.delim == Delim::SpaceOrTagEnd && index_any(&s[..i], b"\"'<=`").is_some() {
            return (
                Context {
                    state: State::Error,
                    err: Some(ContextError::new(
                        ErrorCode::BadHtml,
                        "error character in unquoted attribute",
                    )),
                    ..Context::default()
                },
                s.len(),
            );
        }
        if i == s.len() {
            // Go HTML-unescapes the value first; selected vectors contain no '&'.
            let mut c = c;
            let mut rest = s;
            while !rest.is_empty() {
                let (next, consumed) = transition_func(c, rest);
                c = next;
                if consumed == 0 {
                    break;
                }
                rest = &rest[consumed..];
            }
            return (c, s.len());
        }

        let mut element = c.element;
        if c.state == State::Attr
            && c.element == Element::Script
            && c.attr == Attr::ScriptType
            && !is_js_type(&s[..i])
        {
            element = Element::None;
        }
        let consumed = if c.delim == Delim::SpaceOrTagEnd {
            i
        } else {
            i + 1
        };
        (
            Context {
                state: State::Tag,
                element,
                ..Context::default()
            },
            consumed,
        )
    }

    /// Test-only `isJSType` from Go's `js.go`.
    fn is_js_type(mime_type: &[u8]) -> bool {
        let before_parameters = mime_type
            .split(|&byte| byte == b';')
            .next()
            .unwrap_or_default();
        let trimmed = trim_left_bytes(
            trim_right_bytes(before_parameters, b" \t\n\x0c\r"),
            b" \t\n\x0c\r",
        );
        matches!(
            trimmed.to_ascii_lowercase().as_slice(),
            b"" | b"application/ecmascript"
                | b"application/javascript"
                | b"application/json"
                | b"application/ld+json"
                | b"application/x-ecmascript"
                | b"application/x-javascript"
                | b"module"
                | b"text/ecmascript"
                | b"text/javascript"
                | b"text/javascript1.0"
                | b"text/javascript1.1"
                | b"text/javascript1.2"
                | b"text/javascript1.3"
                | b"text/javascript1.4"
                | b"text/javascript1.5"
                | b"text/jscript"
                | b"text/livescript"
                | b"text/x-ecmascript"
                | b"text/x-javascript"
        )
    }

    /// Feeds a whole text node through the transition layer, like `escapeText`.
    fn scan_text(input: &str) -> Context {
        let mut c = Context::default();
        let mut rest = input.as_bytes();
        let mut steps = 0;
        while !rest.is_empty() {
            let (next, consumed) = context_after_text(c.clone(), rest);
            assert!(
                consumed <= rest.len(),
                "consumed {consumed} of {} for {input:?}",
                rest.len()
            );
            assert!(
                consumed != 0 || next != c,
                "no progress in state {c} for {input:?}"
            );
            c = next;
            rest = &rest[consumed..];
            steps += 1;
            assert!(
                steps <= input.len().saturating_mul(2) + 16,
                "loop for {input:?}"
            );
        }
        c
    }

    #[test]
    fn index_tag_end_matches_go() {
        // Ported verbatim from Go 1.26.4 transition_test.go TestFindEndTag.
        let vectors: &[(&str, &str, Option<usize>)] = &[
            ("", "tag", None),
            ("hello </textarea> hello", "textarea", Some(6)),
            ("hello </TEXTarea> hello", "textarea", Some(6)),
            ("hello </textAREA>", "textarea", Some(6)),
            ("hello </textarea", "textareax", None),
            ("hello </textarea>", "tag", None),
            ("hello tag </textarea", "tag", None),
            (
                "hello </tag> </other> </textarea> <other>",
                "textarea",
                Some(22),
            ),
            ("</textarea> <other>", "textarea", Some(0)),
            ("<div> </div> </TEXTAREA>", "textarea", Some(13)),
            ("<div> </div> </TEXTAREA\t>", "textarea", Some(13)),
            ("<div> </div> </TEXTAREA >", "textarea", Some(13)),
            ("<div> </div> </TEXTAREAfoo", "textarea", None),
            ("</TEXTAREAfoo </textarea>", "textarea", Some(14)),
            ("<</script >", "script", Some(1)),
            ("</script>", "textarea", None),
        ];
        assert_eq!(vectors.len(), 16);
        for (input, tag, want) in vectors {
            assert_eq!(
                index_tag_end(input.as_bytes(), tag.as_bytes()),
                *want,
                "index_tag_end({input:?}, {tag:?})"
            );
        }
    }

    #[test]
    fn go_escape_text_vectors_match_transitions() {
        // All 153 Go TestEscapeText vectors except the 12 that require HTML
        // entity decoding (escape.go, crate::escape). Each case is a copy of Go's input
        // and expected context; `jsBraceDepth` vectors are included.
        let vectors: Vec<(&str, Context)> = vec![
            ("", Context::default()),
            ("Hello, World!", Context::default()),
            ("I <3 Ponies!", Context::default()),
            (
                "<a",
                Context {
                    state: State::Tag,
                    ..Context::default()
                },
            ),
            (
                "<a ",
                Context {
                    state: State::Tag,
                    ..Context::default()
                },
            ),
            ("<a>", Context::default()),
            (
                "<a href",
                Context {
                    state: State::AttrName,
                    attr: Attr::Url,
                    ..Context::default()
                },
            ),
            (
                "<a on",
                Context {
                    state: State::AttrName,
                    attr: Attr::Script,
                    ..Context::default()
                },
            ),
            (
                "<a href ",
                Context {
                    state: State::AfterName,
                    attr: Attr::Url,
                    ..Context::default()
                },
            ),
            (
                "<a style  =  ",
                Context {
                    state: State::BeforeValue,
                    attr: Attr::Style,
                    ..Context::default()
                },
            ),
            (
                "<a href=",
                Context {
                    state: State::BeforeValue,
                    attr: Attr::Url,
                    ..Context::default()
                },
            ),
            (
                "<a href=x",
                Context {
                    state: State::Url,
                    delim: Delim::SpaceOrTagEnd,
                    url_part: UrlPart::PreQuery,
                    attr: Attr::Url,
                    ..Context::default()
                },
            ),
            (
                "<a href=x ",
                Context {
                    state: State::Tag,
                    ..Context::default()
                },
            ),
            ("<a href=>", Context::default()),
            ("<a href=x>", Context::default()),
            (
                "<a href ='",
                Context {
                    state: State::Url,
                    delim: Delim::SingleQuote,
                    attr: Attr::Url,
                    ..Context::default()
                },
            ),
            (
                "<a href=''",
                Context {
                    state: State::Tag,
                    ..Context::default()
                },
            ),
            (
                "<a href= \"",
                Context {
                    state: State::Url,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Url,
                    ..Context::default()
                },
            ),
            (
                "<a href=\"\"",
                Context {
                    state: State::Tag,
                    ..Context::default()
                },
            ),
            (
                "<a title=\"",
                Context {
                    state: State::Attr,
                    delim: Delim::DoubleQuote,
                    ..Context::default()
                },
            ),
            (
                "<a HREF='http:",
                Context {
                    state: State::Url,
                    delim: Delim::SingleQuote,
                    url_part: UrlPart::PreQuery,
                    attr: Attr::Url,
                    ..Context::default()
                },
            ),
            (
                "<a Href='/",
                Context {
                    state: State::Url,
                    delim: Delim::SingleQuote,
                    url_part: UrlPart::PreQuery,
                    attr: Attr::Url,
                    ..Context::default()
                },
            ),
            (
                "<a href='\"",
                Context {
                    state: State::Url,
                    delim: Delim::SingleQuote,
                    url_part: UrlPart::PreQuery,
                    attr: Attr::Url,
                    ..Context::default()
                },
            ),
            (
                "<a href=\"'",
                Context {
                    state: State::Url,
                    delim: Delim::DoubleQuote,
                    url_part: UrlPart::PreQuery,
                    attr: Attr::Url,
                    ..Context::default()
                },
            ),
            ("<img alt=\"1\">", Context::default()),
            (
                "<img alt=\"1>\"",
                Context {
                    state: State::Tag,
                    ..Context::default()
                },
            ),
            ("<img alt=\"1>\">", Context::default()),
            (
                "<input checked type=\"checkbox\"",
                Context {
                    state: State::Tag,
                    ..Context::default()
                },
            ),
            (
                "<a onclick=\"",
                Context {
                    state: State::Js,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Script,
                    ..Context::default()
                },
            ),
            (
                "<a onclick=\"//foo",
                Context {
                    state: State::JsLineComment,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Script,
                    ..Context::default()
                },
            ),
            (
                "<a onclick='//\n",
                Context {
                    state: State::Js,
                    delim: Delim::SingleQuote,
                    attr: Attr::Script,
                    ..Context::default()
                },
            ),
            (
                "<a onclick='//\r\n",
                Context {
                    state: State::Js,
                    delim: Delim::SingleQuote,
                    attr: Attr::Script,
                    ..Context::default()
                },
            ),
            (
                "<a onclick='// ",
                Context {
                    state: State::Js,
                    delim: Delim::SingleQuote,
                    attr: Attr::Script,
                    ..Context::default()
                },
            ),
            (
                "<a onclick=\"/*",
                Context {
                    state: State::JsBlockComment,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Script,
                    ..Context::default()
                },
            ),
            (
                "<a onclick=\"/*/",
                Context {
                    state: State::JsBlockComment,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Script,
                    ..Context::default()
                },
            ),
            (
                "<a onclick=\"/**/",
                Context {
                    state: State::Js,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Script,
                    ..Context::default()
                },
            ),
            (
                "<a onclick=\"`foo",
                Context {
                    state: State::JsTemplateLiteral,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Script,
                    ..Context::default()
                },
            ),
            (
                "<A ONCLICK=\"'",
                Context {
                    state: State::JsSqStr,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Script,
                    ..Context::default()
                },
            ),
            (
                "<a onclick=\"/",
                Context {
                    state: State::JsRegexp,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Script,
                    ..Context::default()
                },
            ),
            (
                "<a onclick=\"'foo'",
                Context {
                    state: State::Js,
                    delim: Delim::DoubleQuote,
                    js_ctx: JsCtx::DivOp,
                    attr: Attr::Script,
                    ..Context::default()
                },
            ),
            (
                "<a onclick=\"'foo\\'",
                Context {
                    state: State::JsSqStr,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Script,
                    ..Context::default()
                },
            ),
            (
                "<a onclick=\"'foo\\'",
                Context {
                    state: State::JsSqStr,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Script,
                    ..Context::default()
                },
            ),
            (
                "<a onclick=\"/foo/",
                Context {
                    state: State::Js,
                    delim: Delim::DoubleQuote,
                    js_ctx: JsCtx::DivOp,
                    attr: Attr::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>/foo/ /=",
                Context {
                    state: State::Js,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<a onclick=\"1 /foo",
                Context {
                    state: State::Js,
                    delim: Delim::DoubleQuote,
                    js_ctx: JsCtx::DivOp,
                    attr: Attr::Script,
                    ..Context::default()
                },
            ),
            (
                "<a onclick=\"1 /*c*/ /foo",
                Context {
                    state: State::Js,
                    delim: Delim::DoubleQuote,
                    js_ctx: JsCtx::DivOp,
                    attr: Attr::Script,
                    ..Context::default()
                },
            ),
            (
                "<a onclick=\"/foo[/]",
                Context {
                    state: State::JsRegexp,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Script,
                    ..Context::default()
                },
            ),
            (
                "<a onclick=\"/foo\\/",
                Context {
                    state: State::JsRegexp,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Script,
                    ..Context::default()
                },
            ),
            (
                "<a onclick=\"/foo/",
                Context {
                    state: State::Js,
                    delim: Delim::DoubleQuote,
                    js_ctx: JsCtx::DivOp,
                    attr: Attr::Script,
                    ..Context::default()
                },
            ),
            (
                "<input checked style=\"",
                Context {
                    state: State::Css,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Style,
                    ..Context::default()
                },
            ),
            (
                "<a style=\"//",
                Context {
                    state: State::CssLineComment,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Style,
                    ..Context::default()
                },
            ),
            (
                "<a style=\"//</script>",
                Context {
                    state: State::CssLineComment,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Style,
                    ..Context::default()
                },
            ),
            (
                "<a style='//\n",
                Context {
                    state: State::Css,
                    delim: Delim::SingleQuote,
                    attr: Attr::Style,
                    ..Context::default()
                },
            ),
            (
                "<a style='//\r",
                Context {
                    state: State::Css,
                    delim: Delim::SingleQuote,
                    attr: Attr::Style,
                    ..Context::default()
                },
            ),
            (
                "<a style=\"/*",
                Context {
                    state: State::CssBlockComment,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Style,
                    ..Context::default()
                },
            ),
            (
                "<a style=\"/*/",
                Context {
                    state: State::CssBlockComment,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Style,
                    ..Context::default()
                },
            ),
            (
                "<a style=\"/**/",
                Context {
                    state: State::Css,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Style,
                    ..Context::default()
                },
            ),
            (
                "<a style=\"background: '",
                Context {
                    state: State::CssSqStr,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Style,
                    ..Context::default()
                },
            ),
            (
                "<a style=\"background: '/foo?img=",
                Context {
                    state: State::CssSqStr,
                    delim: Delim::DoubleQuote,
                    url_part: UrlPart::QueryOrFrag,
                    attr: Attr::Style,
                    ..Context::default()
                },
            ),
            (
                "<a style=\"background: '/",
                Context {
                    state: State::CssSqStr,
                    delim: Delim::DoubleQuote,
                    url_part: UrlPart::PreQuery,
                    attr: Attr::Style,
                    ..Context::default()
                },
            ),
            (
                "<a style=\"background: url('/",
                Context {
                    state: State::CssSqUrl,
                    delim: Delim::DoubleQuote,
                    url_part: UrlPart::PreQuery,
                    attr: Attr::Style,
                    ..Context::default()
                },
            ),
            (
                "<a style=\"background: url('/)",
                Context {
                    state: State::CssSqUrl,
                    delim: Delim::DoubleQuote,
                    url_part: UrlPart::PreQuery,
                    attr: Attr::Style,
                    ..Context::default()
                },
            ),
            (
                "<a style=\"background: url('/ ",
                Context {
                    state: State::CssSqUrl,
                    delim: Delim::DoubleQuote,
                    url_part: UrlPart::PreQuery,
                    attr: Attr::Style,
                    ..Context::default()
                },
            ),
            (
                "<a style=\"background: url(/",
                Context {
                    state: State::CssUrl,
                    delim: Delim::DoubleQuote,
                    url_part: UrlPart::PreQuery,
                    attr: Attr::Style,
                    ..Context::default()
                },
            ),
            (
                "<a style=\"background: url( ",
                Context {
                    state: State::CssUrl,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Style,
                    ..Context::default()
                },
            ),
            (
                "<a style=\"background: url( /image?name=",
                Context {
                    state: State::CssUrl,
                    delim: Delim::DoubleQuote,
                    url_part: UrlPart::QueryOrFrag,
                    attr: Attr::Style,
                    ..Context::default()
                },
            ),
            (
                "<a style=\"background: url(x)",
                Context {
                    state: State::Css,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Style,
                    ..Context::default()
                },
            ),
            (
                "<a style=\"background: url('x'",
                Context {
                    state: State::Css,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Style,
                    ..Context::default()
                },
            ),
            (
                "<a style=\"background: url( x ",
                Context {
                    state: State::Css,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Style,
                    ..Context::default()
                },
            ),
            (
                "<!-- foo",
                Context {
                    state: State::HtmlComment,
                    ..Context::default()
                },
            ),
            (
                "<!-->",
                Context {
                    state: State::HtmlComment,
                    ..Context::default()
                },
            ),
            (
                "<!--->",
                Context {
                    state: State::HtmlComment,
                    ..Context::default()
                },
            ),
            ("<!-- foo -->", Context::default()),
            (
                "<script",
                Context {
                    state: State::Tag,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script ",
                Context {
                    state: State::Tag,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script src=\"foo.js\" ",
                Context {
                    state: State::Tag,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script src='foo.js' ",
                Context {
                    state: State::Tag,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script type=text/javascript ",
                Context {
                    state: State::Tag,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>",
                Context {
                    state: State::Js,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>foo",
                Context {
                    state: State::Js,
                    js_ctx: JsCtx::DivOp,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            ("<script>foo</script>", Context::default()),
            (
                "<script>foo</script><!--",
                Context {
                    state: State::HtmlComment,
                    ..Context::default()
                },
            ),
            (
                "<script>document.write(\"<p>foo</p>\");",
                Context {
                    state: State::Js,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>document.write(\"<p>foo<\\/script>\");",
                Context {
                    state: State::Js,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>document.write(\"<script>alert(1)</script>\");",
                Context {
                    state: State::Js,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>document.write(\"<script>",
                Context {
                    state: State::JsDqStr,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>document.write(\"<script>alert(1)</script>",
                Context {
                    state: State::JsDqStr,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>document.write(\"<script>alert(1)<!--",
                Context {
                    state: State::JsDqStr,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>document.write(\"<script>alert(1)</Script>\");",
                Context {
                    state: State::Js,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>document.write(\"<!--\");",
                Context {
                    state: State::Js,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>let a = /</script",
                Context {
                    state: State::JsRegexp,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>let a = /</script/",
                Context {
                    state: State::Js,
                    js_ctx: JsCtx::DivOp,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            ("<script type=\"text/template\">", Context::default()),
            (
                "<script type=\"TEXT/JAVASCRIPT\">",
                Context {
                    state: State::Js,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            ("<script TYPE=\"text/template\">", Context::default()),
            ("<script type=\"notjs\">", Context::default()),
            (
                "<Script>",
                Context {
                    state: State::Js,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<SCRIPT>foo",
                Context {
                    state: State::Js,
                    js_ctx: JsCtx::DivOp,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<textarea>value",
                Context {
                    state: State::Rcdata,
                    element: Element::Textarea,
                    ..Context::default()
                },
            ),
            ("<textarea>value</TEXTAREA>", Context::default()),
            (
                "<textarea name=html><b",
                Context {
                    state: State::Rcdata,
                    element: Element::Textarea,
                    ..Context::default()
                },
            ),
            (
                "<title>value",
                Context {
                    state: State::Rcdata,
                    element: Element::Title,
                    ..Context::default()
                },
            ),
            (
                "<style>value",
                Context {
                    state: State::Css,
                    element: Element::Style,
                    ..Context::default()
                },
            ),
            (
                "<a xlink:href",
                Context {
                    state: State::AttrName,
                    attr: Attr::Url,
                    ..Context::default()
                },
            ),
            (
                "<a xmlns",
                Context {
                    state: State::AttrName,
                    attr: Attr::Url,
                    ..Context::default()
                },
            ),
            (
                "<a xmlns:foo",
                Context {
                    state: State::AttrName,
                    attr: Attr::Url,
                    ..Context::default()
                },
            ),
            (
                "<a xmlnsxyz",
                Context {
                    state: State::AttrName,
                    ..Context::default()
                },
            ),
            (
                "<a data-url",
                Context {
                    state: State::AttrName,
                    attr: Attr::Url,
                    ..Context::default()
                },
            ),
            (
                "<a data-iconUri",
                Context {
                    state: State::AttrName,
                    attr: Attr::Url,
                    ..Context::default()
                },
            ),
            (
                "<a data-urlItem",
                Context {
                    state: State::AttrName,
                    attr: Attr::Url,
                    ..Context::default()
                },
            ),
            (
                "<a g:",
                Context {
                    state: State::AttrName,
                    ..Context::default()
                },
            ),
            (
                "<a g:url",
                Context {
                    state: State::AttrName,
                    attr: Attr::Url,
                    ..Context::default()
                },
            ),
            (
                "<a g:iconUri",
                Context {
                    state: State::AttrName,
                    attr: Attr::Url,
                    ..Context::default()
                },
            ),
            (
                "<a g:urlItem",
                Context {
                    state: State::AttrName,
                    attr: Attr::Url,
                    ..Context::default()
                },
            ),
            (
                "<a g:value",
                Context {
                    state: State::AttrName,
                    ..Context::default()
                },
            ),
            (
                "<a svg:style='",
                Context {
                    state: State::Css,
                    delim: Delim::SingleQuote,
                    attr: Attr::Style,
                    ..Context::default()
                },
            ),
            (
                "<svg:font-face",
                Context {
                    state: State::Tag,
                    ..Context::default()
                },
            ),
            (
                "<svg:a svg:onclick=\"",
                Context {
                    state: State::Js,
                    delim: Delim::DoubleQuote,
                    attr: Attr::Script,
                    ..Context::default()
                },
            ),
            ("<svg:a svg:onclick=\"x()\">", Context::default()),
            (
                "<script>var a = `",
                Context {
                    state: State::JsTemplateLiteral,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>var a = `${",
                Context {
                    state: State::Js,
                    js_brace_depth: vec![0],
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>var a = `${}",
                Context {
                    state: State::JsTemplateLiteral,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>var a = `${`",
                Context {
                    state: State::JsTemplateLiteral,
                    js_brace_depth: vec![0],
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>var a = `${var a = \"",
                Context {
                    state: State::JsDqStr,
                    js_brace_depth: vec![0],
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>var a = `${var a = \"`",
                Context {
                    state: State::JsDqStr,
                    js_brace_depth: vec![0],
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>var a = `${var a = \"}",
                Context {
                    state: State::JsDqStr,
                    js_brace_depth: vec![0],
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>var a = `${``",
                Context {
                    state: State::Js,
                    js_brace_depth: vec![0],
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>var a = `${`}",
                Context {
                    state: State::JsTemplateLiteral,
                    js_brace_depth: vec![0],
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>`${ {} } asd`</script><script>`${ {} }",
                Context {
                    state: State::JsTemplateLiteral,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>var foo = `${ (_ => { return \"x\" })() + \"${",
                Context {
                    state: State::JsDqStr,
                    js_brace_depth: vec![0],
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>var a = `${ {</script><script>var b = `${ x }",
                Context {
                    state: State::JsTemplateLiteral,
                    js_ctx: JsCtx::DivOp,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>var foo = `x` + \"${",
                Context {
                    state: State::JsDqStr,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>function f() { var a = `${}`; }",
                Context {
                    state: State::Js,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>{`${}`}",
                Context {
                    state: State::Js,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>`${ function f() { return `${1}` }() }`",
                Context {
                    state: State::Js,
                    js_ctx: JsCtx::DivOp,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>function f() {`${ function f() { `${1}` } }`}",
                Context {
                    state: State::Js,
                    js_ctx: JsCtx::DivOp,
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>`${ { `` }",
                Context {
                    state: State::Js,
                    js_brace_depth: vec![0],
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>`${ { }`",
                Context {
                    state: State::JsTemplateLiteral,
                    js_brace_depth: vec![0],
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>var foo = `${ foo({ a: { c: `${",
                Context {
                    state: State::Js,
                    js_brace_depth: vec![2, 0],
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>var foo = `${ foo({ a: { c: `${ {{.}} }` }, b: ",
                Context {
                    state: State::Js,
                    js_brace_depth: vec![1],
                    element: Element::Script,
                    ..Context::default()
                },
            ),
            (
                "<script>`${ `}",
                Context {
                    state: State::JsTemplateLiteral,
                    js_brace_depth: vec![0],
                    element: Element::Script,
                    ..Context::default()
                },
            ),
        ];
        assert_eq!(vectors.len(), 141, "Go TestEscapeText vector selection");
        for (input, want) in vectors {
            let got = scan_text(input);
            assert_eq!(got, want, "input {input:?}\n got: {got}\nwant: {want}");
        }
    }

    #[test]
    fn next_js_ctx_matches_go() {
        // Ported from Go 1.26.4 js_test.go TestNextJsCtx.
        let vectors: &[(&str, JsCtx)] = &[
            (";", JsCtx::Regexp),
            ("}", JsCtx::Regexp),
            (")", JsCtx::DivOp),
            ("]", JsCtx::DivOp),
            ("(", JsCtx::Regexp),
            ("[", JsCtx::Regexp),
            ("{", JsCtx::Regexp),
            ("=", JsCtx::Regexp),
            ("+=", JsCtx::Regexp),
            ("*=", JsCtx::Regexp),
            ("*", JsCtx::Regexp),
            ("!", JsCtx::Regexp),
            ("+", JsCtx::Regexp),
            ("-", JsCtx::Regexp),
            ("--", JsCtx::DivOp),
            ("++", JsCtx::DivOp),
            ("x--", JsCtx::DivOp),
            ("x---", JsCtx::Regexp),
            ("return", JsCtx::Regexp),
            ("return ", JsCtx::Regexp),
            ("return\t", JsCtx::Regexp),
            ("return\n", JsCtx::Regexp),
            ("return\u{2028}", JsCtx::Regexp),
            ("x", JsCtx::DivOp),
            ("x ", JsCtx::DivOp),
            ("x\t", JsCtx::DivOp),
            ("x\n", JsCtx::DivOp),
            ("x\u{2028}", JsCtx::DivOp),
            ("preturn", JsCtx::DivOp),
            ("0", JsCtx::DivOp),
            ("0.", JsCtx::DivOp),
            ("=\u{00A0}", JsCtx::Regexp),
        ];
        for (input, want) in vectors {
            assert_eq!(
                next_js_ctx(input.as_bytes(), JsCtx::Regexp),
                *want,
                "next_js_ctx({input:?}, jsCtxRegexp)"
            );
            assert_eq!(
                next_js_ctx(input.as_bytes(), JsCtx::DivOp),
                *want,
                "next_js_ctx({input:?}, jsCtxDivOp)"
            );
        }
        // Blank input keeps the preceding context.
        assert_eq!(next_js_ctx(b"   ", JsCtx::Regexp), JsCtx::Regexp);
        assert_eq!(next_js_ctx(b"   ", JsCtx::DivOp), JsCtx::DivOp);
        assert_eq!(next_js_ctx(b"", JsCtx::Unknown), JsCtx::Unknown);
    }

    #[test]
    fn decode_css_matches_go() {
        // Ported from Go 1.26.4 css_test.go TestDecodeCSS (decode half only:
        // the round-trip half needs cssEscaper, which is in crate::escapers).
        let vectors: &[(&str, &str)] = &[
            ("", ""),
            ("foo", "foo"),
            ("foo\\", "foo"),
            ("foo\\\\", "foo\\"),
            ("\\", ""),
            ("\\A", "\n"),
            ("\\a", "\n"),
            ("\\0a", "\n"),
            ("\\00000a", "\n"),
            ("\\000000a", "\u{0000}a"),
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
        for (input, want) in vectors {
            let decoded = decode_css(input.as_bytes());
            assert_eq!(
                std::str::from_utf8(&decoded).unwrap(),
                *want,
                "decode_css({input:?})"
            );
        }
    }

    #[test]
    fn css_helpers_match_go() {
        // Go css_test.go TestEndsWithCSSKeyword.
        let keyword_vectors: &[(&str, &str, bool)] = &[
            ("", "url", false),
            ("url", "url", true),
            ("URL", "url", true),
            ("Url", "url", true),
            ("url", "important", false),
            ("important", "important", true),
            ("image-url", "url", false),
            ("imageurl", "url", false),
            ("image url", "url", true),
        ];
        for (css, keyword, want) in keyword_vectors {
            assert_eq!(
                ends_with_css_keyword(css.as_bytes(), keyword.as_bytes()),
                *want,
                "ends_with_css_keyword({css:?}, {keyword:?})"
            );
        }

        // Go css_test.go TestIsCSSNmchar.
        let nmchar_vectors: &[(u32, bool)] = &[
            (0, false),
            (u32::from(b'0'), true),
            (u32::from(b'9'), true),
            (u32::from(b'A'), true),
            (u32::from(b'Z'), true),
            (u32::from(b'a'), true),
            (u32::from(b'z'), true),
            (u32::from(b'_'), true),
            (u32::from(b'-'), true),
            (u32::from(b':'), false),
            (u32::from(b';'), false),
            (u32::from(b' '), false),
            (0x7f, false),
            (0x80, true),
            (0x1234, true),
            (0xd800, false),
            (0xdc00, false),
            (0xfffe, false),
            (0x10000, true),
            (0x110000, false),
        ];
        for (r, want) in nmchar_vectors {
            assert_eq!(is_css_nmchar(*r), *want, "is_css_nmchar({r:#x})");
        }

        // Go css_test.go TestSkipCSSSpace.
        let space_vectors: &[(&str, &str)] = &[
            ("", ""),
            ("foo", "foo"),
            ("\n", ""),
            ("\r\n", ""),
            ("\r", ""),
            ("\t", ""),
            (" ", ""),
            ("\u{000C}", ""),
            (" foo", "foo"),
            ("  foo", " foo"),
            ("\\20", "\\20"),
        ];
        for (input, want) in space_vectors {
            assert_eq!(
                std::str::from_utf8(skip_css_space(input.as_bytes())).unwrap(),
                *want,
                "skip_css_space({input:?})"
            );
        }
    }

    #[test]
    fn attr_type_matches_go() {
        // Table entries and the data-/svg:/on*/contains heuristics in attr.go.
        let vectors: &[(&str, ContentType)] = &[
            ("href", ContentType::Url),
            ("src", ContentType::Url),
            ("action", ContentType::Url),
            ("archive", ContentType::Url),
            ("classid", ContentType::Url),
            ("codebase", ContentType::Url),
            ("icon", ContentType::Url),
            ("longdesc", ContentType::Url),
            ("manifest", ContentType::Url),
            ("profile", ContentType::Url),
            ("usemap", ContentType::Url),
            ("xmlns", ContentType::Url),
            ("style", ContentType::Css),
            ("srcset", ContentType::Srcset),
            ("srcdoc", ContentType::Html),
            ("accept-charset", ContentType::Unsafe),
            ("type", ContentType::Unsafe),
            ("class", ContentType::Plain),
            ("onclick", ContentType::Js),
            ("on", ContentType::Js),
            ("data-action", ContentType::Url),
            ("data-url", ContentType::Url),
            ("data-iconUri", ContentType::Url),
            ("data-urlItem", ContentType::Url),
            ("data-value", ContentType::Unsafe),
            ("svg:href", ContentType::Url),
            ("xlink:href", ContentType::Url),
            ("svg:style", ContentType::Css),
            ("xmlns:foo", ContentType::Url),
            ("g:url", ContentType::Url),
            ("g:value", ContentType::Unsafe),
            ("customSrcThing", ContentType::Url),
            ("customUriThing", ContentType::Url),
        ];
        for (name, want) in vectors {
            // Go's attrType documents that its input is already lower-case;
            // tTag lower-cases the attribute name before calling it.
            let lowered = name.to_ascii_lowercase();
            assert_eq!(attr_type(lowered.as_bytes()), *want, "attr_type({name:?})");
        }
    }

    #[test]
    fn eat_helpers_match_go() {
        assert_eq!(eat_white_space(b" \t\n\x0c\rx", 0), 5);
        assert_eq!(eat_white_space(b"", 0), 0);
        assert_eq!(eat_white_space(b"x ", 0), 0);

        assert_eq!(eat_tag_name(b"script>", 0), (6, Element::Script));
        assert_eq!(eat_tag_name(b"SCRIPT>", 0), (6, Element::Script));
        assert_eq!(eat_tag_name(b"text-area", 0), (9, Element::None));
        assert_eq!(eat_tag_name(b"svg:font-face", 0), (13, Element::None));
        // "x-" is allowed because the first '-' is followed by an alpha, but
        // the trailing '-' stops the name.
        assert_eq!(eat_tag_name(b"x-y", 0), (3, Element::None));
        assert_eq!(eat_tag_name(b"x--y", 0), (1, Element::None));
        assert_eq!(eat_tag_name(b"-y", 0), (0, Element::None));
        assert_eq!(eat_tag_name(b"3d", 0), (0, Element::None));

        assert_eq!(eat_attr_name(b"href=x", 0), Ok(4));
        assert_eq!(eat_attr_name(b"href>", 0), Ok(4));
        assert_eq!(eat_attr_name(b"href", 0), Ok(4));
        assert_eq!(
            eat_attr_name(b"a'b", 0).unwrap_err().code,
            ErrorCode::BadHtml
        );
        assert_eq!(
            eat_attr_name(b"a\"b", 0).unwrap_err().code,
            ErrorCode::BadHtml
        );
        assert_eq!(
            eat_attr_name(b"a<b", 0).unwrap_err().code,
            ErrorCode::BadHtml
        );

        assert_eq!(element_content_type(Element::None), State::Text);
        assert_eq!(element_content_type(Element::Script), State::Js);
        assert_eq!(element_content_type(Element::Style), State::Css);
        assert_eq!(element_content_type(Element::Textarea), State::Rcdata);
        assert_eq!(element_content_type(Element::Title), State::Rcdata);
        assert_eq!(element_content_type(Element::Meta), State::Text);
    }

    #[test]
    fn every_state_has_a_transition() {
        // One direct transition per state, plus the states that the Go
        // TestEscapeText table does not end in.
        let cases: &[(State, &[u8], State)] = &[
            (State::Text, b"abc", State::Text),
            (State::Tag, b" ", State::Tag),
            (State::AttrName, b"x", State::AttrName),
            (State::AfterName, b" ", State::AfterName),
            (State::BeforeValue, b" ", State::BeforeValue),
            (State::HtmlComment, b"x", State::HtmlComment),
            (State::Rcdata, b"x", State::Rcdata),
            (State::Attr, b"x", State::Attr),
            (State::Url, b"x", State::Url),
            (State::Srcset, b"x", State::Srcset),
            (State::Js, b"x", State::Js),
            (State::JsDqStr, b"x", State::JsDqStr),
            (State::JsSqStr, b"x", State::JsSqStr),
            (State::JsTemplateLiteral, b"x", State::JsTemplateLiteral),
            (State::JsRegexp, b"x", State::JsRegexp),
            (State::JsBlockComment, b"x", State::JsBlockComment),
            (State::JsLineComment, b"x", State::JsLineComment),
            (State::JsHtmlOpenComment, b"x", State::JsHtmlOpenComment),
            (State::JsHtmlCloseComment, b"x", State::JsHtmlCloseComment),
            (State::Css, b"x", State::Css),
            (State::CssDqStr, b"x", State::CssDqStr),
            (State::CssSqStr, b"x", State::CssSqStr),
            (State::CssDqUrl, b"x", State::CssDqUrl),
            (State::CssSqUrl, b"x", State::CssSqUrl),
            (State::CssUrl, b"x", State::CssUrl),
            (State::CssBlockComment, b"x", State::CssBlockComment),
            (State::CssLineComment, b"x", State::CssLineComment),
            (State::Error, b"x", State::Error),
            (State::MetaContent, b"x", State::MetaContent),
            (State::MetaContentUrl, b"x", State::MetaContentUrl),
            (State::Dead, b"x", State::Dead),
        ];
        assert_eq!(cases.len(), 31);
        for (state, input, want) in cases {
            let mut c = Context::default();
            c.state = *state;
            let (got, n) = transition_func(c, input);
            assert_eq!(got.state, *want, "state {state}");
            assert_eq!(n, input.len(), "state {state} consumed");
        }
    }

    #[test]
    fn direct_state_vectors_not_in_go_escape_text() {
        // `<script><!--` and `<script>-->` HTML-like comment states.
        assert_eq!(
            scan_text("<script><!--"),
            Context {
                state: State::JsHtmlOpenComment,
                element: Element::Script,
                ..Context::default()
            }
        );
        assert_eq!(
            scan_text("<script>-->"),
            Context {
                state: State::JsHtmlCloseComment,
                element: Element::Script,
                ..Context::default()
            }
        );
        assert_eq!(
            scan_text("<script>#!"),
            Context {
                state: State::JsLineComment,
                element: Element::Script,
                ..Context::default()
            }
        );

        // <meta content="url=..."> sub-states.
        assert_eq!(
            scan_text("<meta content=\""),
            Context {
                state: State::MetaContent,
                delim: Delim::DoubleQuote,
                element: Element::Meta,
                attr: Attr::MetaContent,
                ..Context::default()
            }
        );
        assert_eq!(
            scan_text("<meta content=\"url="),
            Context {
                state: State::MetaContentUrl,
                delim: Delim::DoubleQuote,
                element: Element::Meta,
                attr: Attr::MetaContent,
                ..Context::default()
            }
        );
        assert_eq!(
            scan_text("<meta content=\"url=x;"),
            Context {
                state: State::MetaContent,
                delim: Delim::DoubleQuote,
                element: Element::Meta,
                attr: Attr::MetaContent,
                ..Context::default()
            }
        );

        // srcset uses the URL transition.
        assert_eq!(
            scan_text("<img srcset=\""),
            Context {
                state: State::Srcset,
                delim: Delim::DoubleQuote,
                attr: Attr::Srcset,
                ..Context::default()
            }
        );

        // CSS single-quoted string.
        assert_eq!(
            scan_text("<style>a{content:'"),
            Context {
                state: State::CssSqStr,
                element: Element::Style,
                ..Context::default()
            }
        );

        // <script type=...> non-JS leaves the body as text.
        assert_eq!(
            scan_text("<script type=\"text/template\">"),
            Context::default()
        );
        assert_eq!(
            scan_text("<script type=\"TEXT/JAVASCRIPT\">"),
            Context {
                state: State::Js,
                element: Element::Script,
                ..Context::default()
            }
        );
    }

    #[test]
    fn error_transitions_match_go() {
        // tJS slash ambiguity: jsCtxUnknown only arises from joining.
        let mut c = Context::default();
        c.state = State::Js;
        c.js_ctx = JsCtx::Unknown;
        let (got, n) = t_js(c, b"/x");
        assert_eq!(got.state, State::Error);
        assert_eq!(
            got.err.as_ref().map(|e| e.code),
            Some(ErrorCode::SlashAmbig)
        );
        assert_eq!(n, 2);

        // Unfinished JS template-literal escape.
        let mut c = Context::default();
        c.state = State::JsTemplateLiteral;
        let (got, _) = t_js_template_literal(c, b"x\\");
        assert_eq!(got.state, State::Error);
        assert_eq!(
            got.err.as_ref().map(|e| e.code),
            Some(ErrorCode::PartialEscape)
        );

        // Unfinished JS string escape for all three delimited states.
        for state in [State::JsDqStr, State::JsSqStr, State::JsRegexp] {
            let mut c = Context::default();
            c.state = state;
            let (got, _) = t_js_delimited(c, b"x\\");
            assert_eq!(got.state, State::Error, "{state}");
            assert_eq!(
                got.err.as_ref().map(|e| e.code),
                Some(ErrorCode::PartialEscape),
                "{state}"
            );
        }

        // Unfinished JS regexp charset.
        let mut c = Context::default();
        c.state = State::JsRegexp;
        let (got, _) = t_js_delimited(c, b"[abc/");
        assert_eq!(got.state, State::Error);
        assert_eq!(
            got.err.as_ref().map(|e| e.code),
            Some(ErrorCode::PartialCharset)
        );

        // Unfinished CSS string escape for all five CSS string states.
        for state in [
            State::CssDqStr,
            State::CssSqStr,
            State::CssDqUrl,
            State::CssSqUrl,
            State::CssUrl,
        ] {
            let mut c = Context::default();
            c.state = state;
            let (got, _) = t_css_str(c, b"x\\");
            assert_eq!(got.state, State::Error, "{state}");
            assert_eq!(
                got.err.as_ref().map(|e| e.code),
                Some(ErrorCode::PartialEscape),
                "{state}"
            );
        }

        // Bad attribute name.
        let (got, _) = t_tag(Context::default(), b" a'b");
        assert_eq!(got.state, State::Error);
        assert_eq!(got.err.as_ref().map(|e| e.code), Some(ErrorCode::BadHtml));

        // "=" where an attribute name was expected.
        let (got, _) = t_tag(Context::default(), b"=x");
        assert_eq!(got.state, State::Error);
        assert_eq!(got.err.as_ref().map(|e| e.code), Some(ErrorCode::BadHtml));

        let (got, _) = t_attr_name(Context::default(), b"a'b");
        assert_eq!(got.state, State::Error);
        assert_eq!(got.err.as_ref().map(|e| e.code), Some(ErrorCode::BadHtml));
    }

    #[test]
    fn special_tag_end_ignores_script_literals_and_comments() {
        // Outside a literal/comment, `</script` ends the body at its offset.
        let mut c = Context::default();
        c.state = State::Js;
        c.element = Element::Script;
        assert_eq!(
            t_special_tag_end(c.clone(), b"x</script>"),
            (Context::default(), 1)
        );

        // Inside a script literal or comment it is ignored.
        for state in [
            State::JsDqStr,
            State::JsSqStr,
            State::JsTemplateLiteral,
            State::JsRegexp,
            State::JsBlockComment,
            State::JsLineComment,
            State::JsHtmlOpenComment,
            State::JsHtmlCloseComment,
        ] {
            let mut c = Context::default();
            c.state = state;
            c.element = Element::Script;
            assert_eq!(t_special_tag_end(c.clone(), b"</script>"), (c, 9));
        }

        // RCDATA ends at the element's own end tag, case-insensitively.
        let mut c = Context::default();
        c.state = State::Rcdata;
        c.element = Element::Textarea;
        assert_eq!(
            t_special_tag_end(c, b"x</TEXTAREA>"),
            (Context::default(), 1)
        );
    }

    #[test]
    fn url_part_transitions_match_go() {
        let mut c = Context::default();
        assert_eq!(
            t_url(c.clone(), b"foo"),
            (
                Context {
                    url_part: UrlPart::PreQuery,
                    ..c.clone()
                },
                3
            )
        );
        assert_eq!(
            t_url(c.clone(), b"foo?x"),
            (
                Context {
                    url_part: UrlPart::QueryOrFrag,
                    ..c.clone()
                },
                5
            )
        );
        assert_eq!(
            t_url(c.clone(), b"foo#x"),
            (
                Context {
                    url_part: UrlPart::QueryOrFrag,
                    ..c.clone()
                },
                5
            )
        );
        assert_eq!(t_url(c.clone(), b"  "), (c.clone(), 2));
        c.url_part = UrlPart::PreQuery;
        assert_eq!(t_url(c.clone(), b"foo"), (c.clone(), 3));
        c.url_part = UrlPart::QueryOrFrag;
        assert_eq!(
            t_url(c, b"foo"),
            (
                Context {
                    url_part: UrlPart::QueryOrFrag,
                    ..Context::default()
                },
                3
            )
        );
    }

    #[test]
    fn text_and_tag_edges_match_go() {
        // Orphaned "<" and a trailing "<" are text.
        assert_eq!(
            t_text(Context::default(), b"I <3 Ponies!"),
            (Context::default(), 12)
        );
        assert_eq!(t_text(Context::default(), b"abc<"), (Context::default(), 4));
        assert_eq!(
            t_text(Context::default(), b"abc<!--"),
            (
                Context {
                    state: State::HtmlComment,
                    ..Context::default()
                },
                7
            )
        );
        assert_eq!(
            t_text(Context::default(), b"abc</div>"),
            (
                Context {
                    state: State::Tag,
                    element: Element::None,
                    ..Context::default()
                },
                8
            )
        );

        // <meta> has no end tag.
        let mut c = Context::default();
        c.state = State::Tag;
        c.element = Element::Meta;
        assert_eq!(t_tag(c, b">"), (Context::default(), 1));

        // A valueless attribute returns to stateTag without consuming '>'.
        let mut c = Context::default();
        c.state = State::AfterName;
        c.attr = Attr::None;
        assert_eq!(
            t_after_name(c.clone(), b">"),
            (
                Context {
                    state: State::Tag,
                    ..c
                },
                0
            )
        );

        // Quoted and unquoted values.
        let mut c = Context::default();
        c.state = State::BeforeValue;
        c.attr = Attr::Url;
        let (got, n) = t_before_value(c.clone(), b" 'x'");
        assert_eq!(got.state, State::Url);
        assert_eq!(got.delim, Delim::SingleQuote);
        assert_eq!(n, 2);
        let (got, n) = t_before_value(c, b"x");
        assert_eq!(got.state, State::Url);
        assert_eq!(got.delim, Delim::SpaceOrTagEnd);
        assert_eq!(n, 0);
    }
}
