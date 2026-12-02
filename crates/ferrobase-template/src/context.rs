//! Port of Go 1.26.4 `html/template/context.go`.
//!
//! A [`Context`] describes the HTML parser state at a point in a template. It
//! is the tuple Go threads through `transition.go` while statically analysing
//! text nodes. The field names are the Go names in `snake_case`:
//!
//! | Go | Rust |
//! |---|---|
//! | `state` | [`Context::state`] |
//! | `delim` | [`Context::delim`] |
//! | `urlPart` | [`Context::url_part`] |
//! | `jsCtx` | [`Context::js_ctx`] |
//! | `jsBraceDepth` | [`Context::js_brace_depth`] |
//! | `attr` | [`Context::attr`] |
//! | `element` | [`Context::element`] |
//! | `err` | [`Context::err`] |
//!
//! These are the context types the HTML parser threads through
//! [`crate::transition`] while analysing text. [`crate::escape`] walks the tree
//! with them and owns `join`/`nudge` and the escape pass; [`crate::render`]
//! executes the escaped result. This module holds the context algebra only.
//!
//! Intentional deviations from Go's `context`:
//!
//! * Go's `n parse.Node` field exists only for `{{break}}`/`{{continue}}`.
//!   Ferrobase does not support those actions, so it is omitted.
//! * `jsBraceDepth` is a `Vec<isize>` rather than a nil-able slice. Go
//!   distinguishes `nil` from `[]` in [`Context::mangle`] even though its
//!   `eq` treats them as equal; Rust collapses both to an empty vector. This
//!   only changes an internal mangled name, never rendered output.
//! * `err` is an owned [`ContextError`] rather than Go's `*Error`, so equality
//!   compares the description. Go compares error pointers; transitions only
//!   produce fresh errors, so the observable difference is nil-vs-error.

// Ported for parity with Go's `context.go`: `State::Dead` is only ever matched
// (Ferrobase has no `break`/`continue`) and `is_in_tag` has no production
// caller, but both keep the enum and predicates directly diffable against Go.
#![allow(dead_code)]

use std::fmt;

/// The state of an HTML parser when it reaches a template node.
///
/// Mirrors Go's `state` including the unreachable `stateDead`, so the enum
/// order and names stay directly diffable against Go.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum State {
    /// Outside a tag, directive, comment or special element body.
    #[default]
    Text,
    /// Before an attribute or the end of a tag.
    Tag,
    /// Inside an attribute name.
    AttrName,
    /// After an attribute name, before `=`.
    AfterName,
    /// After `=`, before the value.
    BeforeValue,
    /// Inside an HTML comment.
    HtmlComment,
    /// Inside an RCDATA element (`<textarea>` / `<title>`).
    Rcdata,
    /// Inside an attribute whose content is text.
    Attr,
    /// Inside an attribute whose content is a URL.
    Url,
    /// Inside an `srcset` attribute.
    Srcset,
    /// Inside an event handler or a `<script>` body.
    Js,
    /// Inside a double quoted JS string.
    JsDqStr,
    /// Inside a single quoted JS string.
    JsSqStr,
    /// Inside a JS template literal.
    JsTemplateLiteral,
    /// Inside a JS regexp literal.
    JsRegexp,
    /// Inside a JS block comment.
    JsBlockComment,
    /// Inside a JS line comment.
    JsLineComment,
    /// Inside a JS `<!--` HTML-like comment.
    JsHtmlOpenComment,
    /// Inside a JS `-->` HTML-like comment.
    JsHtmlCloseComment,
    /// Inside a `<style>` element or a `style` attribute.
    Css,
    /// Inside a CSS double quoted string.
    CssDqStr,
    /// Inside a CSS single quoted string.
    CssSqStr,
    /// Inside a CSS double quoted `url("...")`.
    CssDqUrl,
    /// Inside a CSS single quoted `url('...')`.
    CssSqUrl,
    /// Inside a CSS unquoted `url(...)`.
    CssUrl,
    /// Inside a CSS block comment.
    CssBlockComment,
    /// Inside a CSS line comment.
    CssLineComment,
    /// Infectious error state outside any valid construct.
    Error,
    /// Inside a `<meta content="...">` attribute.
    MetaContent,
    /// Inside the `url=` part of `<meta content="...">`.
    MetaContentUrl,
    /// Unreachable code after `{{break}}` / `{{continue}}` (unsupported).
    Dead,
}

/// The delimiter that ends the current HTML attribute.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum Delim {
    /// Outside any attribute.
    #[default]
    None,
    /// A double quote ends the attribute.
    DoubleQuote,
    /// A single quote ends the attribute.
    SingleQuote,
    /// A space or `>` ends the attribute.
    SpaceOrTagEnd,
}

/// A part in an RFC 3986 hierarchical URL, for encoding strategy selection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum UrlPart {
    /// Not in a URL, or possibly at its start.
    #[default]
    None,
    /// In the scheme, authority or path.
    PreQuery,
    /// In the query or fragment.
    QueryOrFrag,
    /// Ambiguous because contexts before and after `?`/`#` were joined.
    Unknown,
}

/// Whether a `/` starts a JS regexp or a division operator.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum JsCtx {
    /// A `/` would start a regexp literal.
    #[default]
    Regexp,
    /// A `/` would be a division operator.
    DivOp,
    /// Ambiguous because contexts were joined.
    Unknown,
}

/// The HTML element a start tag or special body belongs to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum Element {
    /// Outside a special tag or special element body.
    #[default]
    None,
    /// `<script>` with a JS MIME type or no `type`.
    Script,
    /// `<style>`.
    Style,
    /// RCDATA `<textarea>`.
    Textarea,
    /// RCDATA `<title>`.
    Title,
    /// `<meta>`.
    Meta,
}

/// The HTML attribute whose value is being parsed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum Attr {
    /// A normal attribute, or no attribute.
    #[default]
    None,
    /// An event handler attribute.
    Script,
    /// The `type` attribute of a `<script>` element.
    ScriptType,
    /// A `style` attribute.
    Style,
    /// An attribute whose value is a URL.
    Url,
    /// A `srcset` attribute.
    Srcset,
    /// The `content` attribute of a `<meta>` element.
    MetaContent,
}

macro_rules! go_stringer {
    ($ty:ty { $($variant:path => $name:literal),+ $(,)? }) => {
        impl $ty {
            /// Returns the Go `stringer` name of this value.
            pub(crate) const fn name(self) -> &'static str {
                match self {
                    $($variant => $name),+
                }
            }
        }

        impl fmt::Display for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.name())
            }
        }
    };
}

go_stringer!(State {
    State::Text => "stateText",
    State::Tag => "stateTag",
    State::AttrName => "stateAttrName",
    State::AfterName => "stateAfterName",
    State::BeforeValue => "stateBeforeValue",
    State::HtmlComment => "stateHTMLCmt",
    State::Rcdata => "stateRCDATA",
    State::Attr => "stateAttr",
    State::Url => "stateURL",
    State::Srcset => "stateSrcset",
    State::Js => "stateJS",
    State::JsDqStr => "stateJSDqStr",
    State::JsSqStr => "stateJSSqStr",
    State::JsTemplateLiteral => "stateJSTmplLit",
    State::JsRegexp => "stateJSRegexp",
    State::JsBlockComment => "stateJSBlockCmt",
    State::JsLineComment => "stateJSLineCmt",
    State::JsHtmlOpenComment => "stateJSHTMLOpenCmt",
    State::JsHtmlCloseComment => "stateJSHTMLCloseCmt",
    State::Css => "stateCSS",
    State::CssDqStr => "stateCSSDqStr",
    State::CssSqStr => "stateCSSSqStr",
    State::CssDqUrl => "stateCSSDqURL",
    State::CssSqUrl => "stateCSSSqURL",
    State::CssUrl => "stateCSSURL",
    State::CssBlockComment => "stateCSSBlockCmt",
    State::CssLineComment => "stateCSSLineCmt",
    State::Error => "stateError",
    State::MetaContent => "stateMetaContent",
    State::MetaContentUrl => "stateMetaContentURL",
    State::Dead => "stateDead",
});

go_stringer!(Delim {
    Delim::None => "delimNone",
    Delim::DoubleQuote => "delimDoubleQuote",
    Delim::SingleQuote => "delimSingleQuote",
    Delim::SpaceOrTagEnd => "delimSpaceOrTagEnd",
});

go_stringer!(UrlPart {
    UrlPart::None => "urlPartNone",
    UrlPart::PreQuery => "urlPartPreQuery",
    UrlPart::QueryOrFrag => "urlPartQueryOrFrag",
    UrlPart::Unknown => "urlPartUnknown",
});

go_stringer!(JsCtx {
    JsCtx::Regexp => "jsCtxRegexp",
    JsCtx::DivOp => "jsCtxDivOp",
    JsCtx::Unknown => "jsCtxUnknown",
});

go_stringer!(Element {
    Element::None => "elementNone",
    Element::Script => "elementScript",
    Element::Style => "elementStyle",
    Element::Textarea => "elementTextarea",
    Element::Title => "elementTitle",
    Element::Meta => "elementMeta",
});

go_stringer!(Attr {
    Attr::None => "attrNone",
    Attr::Script => "attrScript",
    Attr::ScriptType => "attrScriptType",
    Attr::Style => "attrStyle",
    Attr::Url => "attrURL",
    Attr::Srcset => "attrSrcset",
    Attr::MetaContent => "attrMetaContent",
});

/// The `ErrorCode`s that a text transition can produce.
///
/// Go's `ErrorCode` has eleven members; the remaining seven are emitted by the
/// escape pass ([`crate::escape`]), which owns the public error variant.
/// Keeping this enum narrow means the text transitions cannot silently claim a
/// code they do not produce.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ErrorCode {
    /// Malformed HTML such as a quote inside an attribute name.
    BadHtml,
    /// A `/` could start either a division or a regexp.
    SlashAmbig,
    /// An unfinished escape sequence in a JS or CSS string.
    PartialEscape,
    /// An unfinished JS regexp character set.
    PartialCharset,
}

impl ErrorCode {
    /// Returns the Go `ErrorCode` name.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::BadHtml => "ErrBadHTML",
            Self::SlashAmbig => "ErrSlashAmbig",
            Self::PartialEscape => "ErrPartialEscape",
            Self::PartialCharset => "ErrPartialCharset",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The `err *Error` carried by an error [`Context`].
///
/// Go's `Error` also carries the template name and source line. Text
/// transitions always build errors with a nil node and line 0, so only the
/// code and description are meaningful here. The escape pass turns this into
/// `TemplateError::Escape` with the node's line.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ContextError {
    /// The Go error code.
    pub(crate) code: ErrorCode,
    /// Human readable description.
    pub(crate) description: String,
}

impl ContextError {
    /// Builds an error with a Go-style description.
    pub(crate) fn new(code: ErrorCode, description: impl Into<String>) -> Self {
        Self {
            code,
            description: description.into(),
        }
    }
}

impl fmt::Display for ContextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.description)
    }
}

/// The state an HTML parser must be in when it reaches a template node.
///
/// The default value is the start context for an HTML fragment whose context
/// element is null, matching Go's zero `context`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct Context {
    /// High-level parser state.
    pub(crate) state: State,
    /// Delimiter that will end the current attribute.
    pub(crate) delim: Delim,
    /// Which part of a URL the parser is in.
    pub(crate) url_part: UrlPart,
    /// Whether a `/` starts a regexp or a division.
    pub(crate) js_ctx: JsCtx,
    /// Brace depth for each open JS template-literal interpolation.
    pub(crate) js_brace_depth: Vec<isize>,
    /// Attribute being parsed.
    pub(crate) attr: Attr,
    /// Element being parsed.
    pub(crate) element: Element,
    /// Error accumulated by a transition, if any.
    pub(crate) err: Option<ContextError>,
}

impl Context {
    /// Produces the internal name for `template_name` under this context.
    ///
    /// Go derives one copy of a named template per input context so that the
    /// same callee can be escaped differently at different call sites. P4
    /// owns the derivation and memoization; this method is the naming half.
    pub(crate) fn mangle(&self, template_name: &str) -> String {
        if self.state == State::Text {
            return template_name.to_owned();
        }
        let mut name = format!("{template_name}$htmltemplate_{}", self.state);
        if self.delim != Delim::None {
            name.push('_');
            name.push_str(self.delim.name());
        }
        if self.url_part != UrlPart::None {
            name.push('_');
            name.push_str(self.url_part.name());
        }
        if self.js_ctx != JsCtx::Regexp {
            name.push('_');
            name.push_str(self.js_ctx.name());
        }
        if !self.js_brace_depth.is_empty() {
            name.push_str("_jsBraceDepth([");
            for (index, depth) in self.js_brace_depth.iter().enumerate() {
                if index != 0 {
                    name.push(' ');
                }
                name.push_str(&depth.to_string());
            }
            name.push_str("])");
        }
        if self.attr != Attr::None {
            name.push('_');
            name.push_str(self.attr.name());
        }
        if self.element != Element::None {
            name.push('_');
            name.push_str(self.element.name());
        }
        name
    }
}

impl fmt::Display for Context {
    /// Mirrors Go's `context.String()`: `{state delim urlPart jsCtx braces attr element err}`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{{{} {} {} {} [",
            self.state, self.delim, self.url_part, self.js_ctx
        )?;
        for (index, depth) in self.js_brace_depth.iter().enumerate() {
            if index != 0 {
                f.write_str(" ")?;
            }
            write!(f, "{depth}")?;
        }
        write!(f, "] {} {} ", self.attr, self.element)?;
        match &self.err {
            Some(error) => write!(f, "{error}")?,
            None => f.write_str("<nil>")?,
        }
        f.write_str("}")
    }
}

/// Reports whether `state` is a comment state whose content is not output.
pub(crate) fn is_comment(state: State) -> bool {
    matches!(
        state,
        State::HtmlComment
            | State::JsBlockComment
            | State::JsLineComment
            | State::JsHtmlOpenComment
            | State::JsHtmlCloseComment
            | State::CssBlockComment
            | State::CssLineComment
    )
}

/// Reports whether `state` occurs solely inside an HTML tag.
pub(crate) fn is_in_tag(state: State) -> bool {
    matches!(
        state,
        State::Tag | State::AttrName | State::AfterName | State::BeforeValue | State::Attr
    )
}

/// Reports whether `state` is a JS literal inside a `<script>` body.
///
/// Occurrences of `<!--`, `<script` and `</script` in these states need to be
/// treated specially by the escape pass.
pub(crate) fn is_in_script_literal(state: State) -> bool {
    matches!(
        state,
        State::JsDqStr | State::JsSqStr | State::JsTemplateLiteral | State::JsRegexp
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_context_matches_go_zero_value() {
        let c = Context::default();
        assert_eq!(c.state, State::Text);
        assert_eq!(c.delim, Delim::None);
        assert_eq!(c.url_part, UrlPart::None);
        assert_eq!(c.js_ctx, JsCtx::Regexp);
        assert!(c.js_brace_depth.is_empty());
        assert_eq!(c.attr, Attr::None);
        assert_eq!(c.element, Element::None);
        assert!(c.err.is_none());
        assert_eq!(
            c.to_string(),
            "{stateText delimNone urlPartNone jsCtxRegexp [] attrNone elementNone <nil>}"
        );
    }

    #[test]
    fn go_stringer_names_are_stable() {
        assert_eq!(State::HtmlComment.to_string(), "stateHTMLCmt");
        assert_eq!(State::Rcdata.to_string(), "stateRCDATA");
        assert_eq!(State::JsTemplateLiteral.to_string(), "stateJSTmplLit");
        assert_eq!(State::CssDqUrl.to_string(), "stateCSSDqURL");
        assert_eq!(State::MetaContentUrl.to_string(), "stateMetaContentURL");
        assert_eq!(State::Dead.to_string(), "stateDead");
        assert_eq!(Delim::SpaceOrTagEnd.to_string(), "delimSpaceOrTagEnd");
        assert_eq!(UrlPart::QueryOrFrag.to_string(), "urlPartQueryOrFrag");
        assert_eq!(JsCtx::DivOp.to_string(), "jsCtxDivOp");
        assert_eq!(Element::Textarea.to_string(), "elementTextarea");
        assert_eq!(Attr::ScriptType.to_string(), "attrScriptType");
        assert_eq!(ErrorCode::BadHtml.to_string(), "ErrBadHTML");
    }

    #[test]
    fn mangle_matches_go_suffixes() {
        let mut c = Context::default();
        assert_eq!(c.mangle("x"), "x");

        c.state = State::Url;
        assert_eq!(c.mangle("x"), "x$htmltemplate_stateURL");

        c.delim = Delim::DoubleQuote;
        c.url_part = UrlPart::PreQuery;
        c.js_ctx = JsCtx::DivOp;
        c.attr = Attr::Url;
        c.element = Element::Script;
        assert_eq!(
            c.mangle("x"),
            "x$htmltemplate_stateURL_delimDoubleQuote_urlPartPreQuery_jsCtxDivOp_attrURL_elementScript"
        );

        c.js_brace_depth = vec![2, 0];
        assert_eq!(
            c.mangle("x"),
            "x$htmltemplate_stateURL_delimDoubleQuote_urlPartPreQuery_jsCtxDivOp_jsBraceDepth([2 0])_attrURL_elementScript"
        );
    }

    #[test]
    fn context_equality_includes_brace_depth_and_error() {
        let a = Context {
            js_brace_depth: vec![0],
            ..Context::default()
        };
        let b = Context {
            js_brace_depth: vec![0],
            ..Context::default()
        };
        let c = Context::default();
        assert_eq!(a, b);
        assert_ne!(a, c);

        let error = ContextError::new(ErrorCode::BadHtml, "boom");
        let with_error = Context {
            state: State::Error,
            err: Some(error.clone()),
            ..Context::default()
        };
        assert_eq!(with_error.err.as_ref(), Some(&error));
        assert_eq!(error.to_string(), "boom");
    }

    #[test]
    fn comment_and_tag_predicates_match_go() {
        for state in [
            State::HtmlComment,
            State::JsBlockComment,
            State::JsLineComment,
            State::JsHtmlOpenComment,
            State::JsHtmlCloseComment,
            State::CssBlockComment,
            State::CssLineComment,
        ] {
            assert!(is_comment(state), "{state} should be a comment state");
        }
        assert!(!is_comment(State::Text));
        assert!(!is_comment(State::Js));
        assert!(!is_comment(State::Css));

        for state in [
            State::Tag,
            State::AttrName,
            State::AfterName,
            State::BeforeValue,
            State::Attr,
        ] {
            assert!(is_in_tag(state), "{state} should be in-tag");
        }
        assert!(!is_in_tag(State::Url));
        assert!(!is_in_tag(State::Text));

        for state in [
            State::JsDqStr,
            State::JsSqStr,
            State::JsTemplateLiteral,
            State::JsRegexp,
        ] {
            assert!(is_in_script_literal(state), "{state} should be a literal");
        }
        assert!(!is_in_script_literal(State::Js));
        assert!(!is_in_script_literal(State::JsBlockComment));
    }
}
