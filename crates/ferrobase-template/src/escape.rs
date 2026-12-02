//! Port of Go 1.26.4 `html/template/escape.go`.
//!
//! This is PARSER-P3E of `docs/rfc/0005-template-context-parser.md`: the
//! load-time pass that walks a parsed template with a [`Context`], rewrites
//! literal text and decides the escaper chain of every value-producing action.
//! It is not wired into [`crate::render`] yet; that is PARSER-P3W.
//!
//! The pass is the one-time whole-tree rewrite Go performs on the first
//! `Execute`, adapted to the Ferrobase AST:
//!
//! * [`escape_text`] is a literal port of `escapeText`: it escapes `<` in text
//!   and RCDATA (except after `<!DOCTYPE`), deletes HTML comments, replaces a
//!   JS block comment with a space or newline and a CSS block comment with a
//!   space, drops JS/CSS line comments, and rewrites `<!--`, `<script` and
//!   `</script` inside JS string/regexp/template literals to `\x3C...`.
//! * [`escape_action`] computes the ordered [`EscaperStep`] chain for an
//!   action from [`crate::context`]/[`crate::transition`] and merges a trailing
//!   predefined `html`/`urlquery` escaper exactly like
//!   `ensurePipelineContains`.
//! * [`join`] and [`nudge`] fold branches, including the range re-entry fixed
//!   point, and every error carries a Go [`EscapeCode`].
//!
//! # Storage shape: RFC 0005 §3.2 A2 (internal mirror IR)
//!
//! Adding a field to the public [`crate::ast::Node`] would be an API break and
//! is out of scope for P3E, so the pass produces an internal [`Escaped`] tree
//! instead: [`ENode::Action`] carries the original pipeline plus the
//! [`EscaperStep`] chain the executor must apply after evaluating it. This is
//! the `A2` shape from the RFC; P3W owns the second executor in `render.rs`.
//! Escapers stay separate from the pipeline because `Value::Html` handling
//! (RFC 0005 §3.6 H1) is an executor decision: the pass records the documented
//! policy in `ENode::Action::literal_html_passthrough` and P3W applies it
//! before running the chain.
//!
//! # Deliberate deviations
//!
//! * Named templates. Specializing a callee per input context needs the
//!   `mangle`/derivation fixed point from Go's `escapeTree`, which is
//!   PARSER-P4. Any reachable `{{template}}` returns
//!   [`EscapeCode::OutputContext`] with an explicit "requires P4" message
//!   instead of guessing a context.
//! * `break`/`continue` do not exist in Ferrobase, so `rangeContext` and
//!   `joinRange` collapse to the re-entry check (RFC 0005 §6.1).
//! * `html.UnescapeString` has no dependency-free port in this crate yet.
//!   [`unescape_html`] decodes numeric character references and the XML named
//!   set (`amp`, `lt`, `gt`, `quot`, `apos`, `nbsp`); other named entities are
//!   copied through. This is enough for the attribute-quoting vectors and is
//!   recorded as a residual in the P3E report.
//! * Go panics where it detects a shared node or a non-advancing text
//!   transition. The pass returns [`EscapeCode::Internal`] instead (RFC 0005
//!   §6.3).

#![allow(dead_code)] // P3E lands before P3W wires the pass into the renderer.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::ast::{Command, Node, Parsed, Pipeline};
use crate::context::{
    Attr, Context, ContextError, Delim, Element, ErrorCode as TextErrorCode, JsCtx, State, UrlPart,
    is_comment, is_in_script_literal,
};
use crate::escapers::{self, Escaper};
use crate::transition::{index_tag_end, transition_func};
use crate::value::{Value, escape_html, escape_url_query};

/// The `_eval_args_` pseudo-function Go inserts for `{{esc arg1 ... argN}}`.
///
/// P3W executes it as `fmt.Sprint(args...)` (Go's `evalArgs`) before applying
/// the predefined escaper. The name is internal to the escaped tree.
pub(crate) const EVAL_ARGS_NAME: &str = "_eval_args_";

/// The `html/template.ErrorCode` values emitted by the escape pass.
///
/// The eleven Go codes are verbatim. [`EscapeCode::Internal`] is the Rust
/// replacement for Go's `panic` on unrecoverable state (see module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum EscapeCode {
    /// `ErrAmbigContext`: an action appears in an ambiguous URL part.
    AmbigContext,
    /// `ErrBadHTML`: malformed HTML in an attribute or tag name.
    BadHtml,
    /// `ErrBranchEnd`: branch alternatives end in different contexts.
    BranchEnd,
    /// `ErrEndContext`: the root template does not end in text context.
    EndContext,
    /// `ErrNoSuchTemplate`: a named template is missing or empty.
    NoSuchTemplate,
    /// `ErrOutputContext`: a callee output context cannot be computed.
    OutputContext,
    /// `ErrPartialCharset`: unfinished JS regexp character set.
    PartialCharset,
    /// `ErrPartialEscape`: unfinished escape sequence in a JS/CSS string.
    PartialEscape,
    /// `ErrPredefinedEscaper`: a predefined escaper is used illegally.
    PredefinedEscaper,
    /// `ErrSlashAmbig`: a `/` could be division or a regexp.
    SlashAmbig,
    /// `ErrRangeLoopReentry`: a range body ends in a different context.
    RangeLoopReentry,
    /// Not a Go code: an invariant of the port failed (Go panics instead).
    Internal,
}

impl EscapeCode {
    /// The Go `ErrorCode` name, or `"ErrInternal"` for [`EscapeCode::Internal`].
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::AmbigContext => "ErrAmbigContext",
            Self::BadHtml => "ErrBadHTML",
            Self::BranchEnd => "ErrBranchEnd",
            Self::EndContext => "ErrEndContext",
            Self::NoSuchTemplate => "ErrNoSuchTemplate",
            Self::OutputContext => "ErrOutputContext",
            Self::PartialCharset => "ErrPartialCharset",
            Self::PartialEscape => "ErrPartialEscape",
            Self::PredefinedEscaper => "ErrPredefinedEscaper",
            Self::SlashAmbig => "ErrSlashAmbig",
            Self::RangeLoopReentry => "ErrRangeLoopReentry",
            Self::Internal => "ErrInternal",
        }
    }

    /// Maps a text-transition error code to its escape-pass spelling.
    const fn from_text_code(code: TextErrorCode) -> Self {
        match code {
            TextErrorCode::BadHtml => Self::BadHtml,
            TextErrorCode::SlashAmbig => Self::SlashAmbig,
            TextErrorCode::PartialEscape => Self::PartialEscape,
            TextErrorCode::PartialCharset => Self::PartialCharset,
        }
    }
}

impl fmt::Display for EscapeCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// A load-time escape error.
///
/// P3W maps this into `TemplateError::Escape`; the fields mirror Go's
/// `html/template.Error` (code, line, template name, description).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EscapeError {
    /// Go `ErrorCode` (plus [`EscapeCode::Internal`]).
    pub(crate) code: EscapeCode,
    /// 1-based source line, or 0 when Go reports no position.
    pub(crate) line: usize,
    /// Template name; empty until the top-level pass fills it in.
    pub(crate) template: String,
    /// Human readable description (Go's `Description`).
    pub(crate) message: String,
}

impl EscapeError {
    /// Builds an error without a template name; [`escape_with_name`] adds it.
    pub(crate) fn new(code: EscapeCode, line: usize, message: impl Into<String>) -> Self {
        Self {
            code,
            line,
            template: String::new(),
            message: message.into(),
        }
    }

    fn from_context_error(error: &ContextError, line: usize) -> Self {
        Self::new(
            EscapeCode::from_text_code(error.code),
            line,
            error.description.clone(),
        )
    }

    /// The Go-style rendering of the error.
    ///
    /// Go omits a zero line and prints `html/template:` alone when there is no
    /// template name (`error.go:234-245`).
    pub(crate) fn go_string(&self) -> String {
        if self.line != 0 {
            format!(
                "html/template:{}:{}: {}",
                self.template, self.line, self.message
            )
        } else if !self.template.is_empty() {
            format!("html/template:{}: {}", self.template, self.message)
        } else {
            format!("html/template: {}", self.message)
        }
    }
}

impl fmt::Display for EscapeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.go_string())
    }
}

impl std::error::Error for EscapeError {}

/// One step of the escaper chain attached to an action.
///
/// [`EscaperStep::Context`] is one of Go's `_html_template_*` functions.
/// [`EscaperStep::Html`] and [`EscaperStep::UrlQuery`] represent the
/// *predefined* `html`/`urlquery` template functions after
/// `ensurePipelineContains` merged them into the contextual chain. They are
/// distinct from the contextual escapers because they escape trusted HTML
/// differently: `{{.H | html}}` escapes a `template.HTML` value twice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EscaperStep {
    /// A contextual `_html_template_*` escaper.
    Context(Escaper),
    /// The predefined `html` template function.
    Html,
    /// The predefined `urlquery` template function.
    UrlQuery,
}

impl EscaperStep {
    /// The Go name of the step, for tests and diagnostics.
    pub(crate) fn go_name(self) -> &'static str {
        match self {
            Self::Context(escaper) => escaper.go_name(),
            Self::Html => "html",
            Self::UrlQuery => "urlquery",
        }
    }
}

/// A rewritten template node.
///
/// Mirrors [`Node`] one-to-one except that an action now carries its escaper
/// chain. A declaration action (no output) has an empty chain.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ENode {
    /// Literal text after the escape pass rewrote it.
    Text {
        /// Rewritten text.
        text: String,
        /// 1-based source line.
        line: usize,
    },
    /// A value-producing action with its escaper chain.
    Action {
        /// Pipeline to evaluate. A trailing predefined escaper that merged into
        /// `escapes` has been removed; a bare `{{html .X}}` was rewritten to
        /// [`EVAL_ARGS_NAME`] so the merge has the same order as Go's.
        pipe: Pipeline,
        /// Escapers to apply to the evaluated value, in order.
        escapes: Vec<EscaperStep>,
        /// Whether a top-level [`Value::Html`] may bypass `escapes` and be
        /// written verbatim.
        ///
        /// This is Ferrobase's documented `Value::Html` contract (RFC 0005
        /// §3.6 H1), which is intentionally narrower than Go's content types:
        /// content positions pass safe HTML through, while structural
        /// positions (attribute/tag names, `<meta content>` URL parts and
        /// comments) still run the structural escaper. P3W's executor reads
        /// this flag; it is `true` for an ordinary HTML-kind interpolation.
        literal_html_passthrough: bool,
        /// 1-based source line.
        line: usize,
    },
    /// `if` / `else if` / `else`.
    If {
        /// Condition.
        cond: Pipeline,
        /// Escaped then-body.
        then_body: Vec<ENode>,
        /// Escaped else-body.
        else_body: Vec<ENode>,
        /// 1-based source line.
        line: usize,
    },
    /// `range`.
    Range {
        /// Optional index/key variable.
        index_var: Option<String>,
        /// Optional element/value variable.
        value_var: Option<String>,
        /// `true` for `=`, `false` for `:=`.
        assign: bool,
        /// Pipeline producing the sequence.
        pipe: Pipeline,
        /// Escaped loop body.
        body: Vec<ENode>,
        /// Escaped empty-body.
        else_body: Vec<ENode>,
        /// 1-based source line.
        line: usize,
    },
    /// `with`.
    With {
        /// Pipeline whose value becomes the new dot.
        pipe: Pipeline,
        /// Escaped body.
        body: Vec<ENode>,
        /// Escaped else-body.
        else_body: Vec<ENode>,
        /// 1-based source line.
        line: usize,
    },
    /// A `template` call. Unreachable in P3E: calls are rejected before the
    /// escaped tree is built (PARSER-P4 owns them).
    Template {
        /// Callee name (the mangled name once P4 lands).
        name: String,
        /// Optional argument pipeline.
        arg: Option<Pipeline>,
        /// 1-based source line.
        line: usize,
    },
}

/// The rewritten program.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Escaped {
    /// Escaped root body.
    pub(crate) root: Vec<ENode>,
}

/// Escapes a parsed template for `TemplateKind::Html`.
pub(crate) fn escape(parsed: &Parsed) -> Result<Escaped, EscapeError> {
    escape_with_name(parsed, "")
}

/// Escapes a parsed template, attributing errors to `name`.
///
/// Mirrors Go's `escapeTemplate`: a non-text end context is [`EscapeCode::EndContext`].
pub(crate) fn escape_with_name(parsed: &Parsed, name: &str) -> Result<Escaped, EscapeError> {
    let mut state = EscaperState::default();
    match state.escape_list(Context::default(), &parsed.root) {
        Ok((context, root)) => {
            if context.state != State::Text {
                return Err(EscapeError {
                    code: EscapeCode::EndContext,
                    line: 0,
                    template: name.to_owned(),
                    message: format!("ends in a non-text context: {context}"),
                });
            }
            Ok(Escaped { root })
        }
        Err(mut error) => {
            if error.template.is_empty() {
                error.template = name.to_owned();
            }
            Err(error)
        }
    }
}

/// State accumulated while escaping a template set.
///
/// `output`/`called` are the P4 memo for derived templates. P3E only records
/// the mangled names it would need so P4 can pick the map up unchanged.
#[derive(Clone, Debug, Default)]
struct EscaperState {
    /// Output context per mangled template name (P4).
    output: BTreeMap<String, Context>,
    /// Mangled names reachable from the root (P4).
    called: BTreeSet<String>,
}

impl EscaperState {
    fn escape_list(
        &mut self,
        mut context: Context,
        nodes: &[Node],
    ) -> Result<(Context, Vec<ENode>), EscapeError> {
        let mut escaped = Vec::with_capacity(nodes.len());
        for node in nodes {
            let (next, rewritten) = self.escape_node(context, node)?;
            context = next;
            escaped.push(rewritten);
        }
        Ok((context, escaped))
    }

    fn escape_node(
        &mut self,
        context: Context,
        node: &Node,
    ) -> Result<(Context, ENode), EscapeError> {
        match node {
            Node::Text { text, line } => {
                let (next, text) = escape_text(&context, text, *line)?;
                Ok((next, ENode::Text { text, line: *line }))
            }
            Node::Action { pipe, line } => {
                let (next, pipe, escapes, literal_html_passthrough) =
                    self.escape_action(context, pipe, *line)?;
                Ok((
                    next,
                    ENode::Action {
                        pipe,
                        escapes,
                        literal_html_passthrough,
                        line: *line,
                    },
                ))
            }
            Node::If {
                cond,
                then_body,
                else_body,
                line,
            } => {
                let (next, then_body, else_body) =
                    self.escape_branch(context, then_body, else_body, *line, "if")?;
                Ok((
                    next,
                    ENode::If {
                        cond: cond.clone(),
                        then_body,
                        else_body,
                        line: *line,
                    },
                ))
            }
            Node::Range {
                index_var,
                value_var,
                assign,
                pipe,
                body,
                else_body,
                line,
            } => {
                let (next, body, else_body) = self.escape_range(context, body, else_body, *line)?;
                Ok((
                    next,
                    ENode::Range {
                        index_var: index_var.clone(),
                        value_var: value_var.clone(),
                        assign: *assign,
                        pipe: pipe.clone(),
                        body,
                        else_body,
                        line: *line,
                    },
                ))
            }
            Node::With {
                pipe,
                body,
                else_body,
                line,
            } => {
                let (next, body, else_body) =
                    self.escape_branch(context, body, else_body, *line, "with")?;
                Ok((
                    next,
                    ENode::With {
                        pipe: pipe.clone(),
                        body,
                        else_body,
                        line: *line,
                    },
                ))
            }
            Node::Template { name, line, .. } => {
                // `escapeTree`/`mangle`/`computeOutCtx` are PARSER-P4. Refuse
                // instead of escaping the callee under the caller's context,
                // which would silently diverge at a second call site.
                let mangled = context.mangle(name);
                self.called.insert(mangled.clone());
                Err(EscapeError::new(
                    EscapeCode::OutputContext,
                    *line,
                    format!(
                        "cannot compute output context for template {name:?} under input context {mangled:?}: derived-template specialization requires PARSER-P4"
                    ),
                ))
            }
        }
    }

    /// Escapes `if`/`with` and returns the joined output context.
    fn escape_branch(
        &mut self,
        context: Context,
        then_body: &[Node],
        else_body: &[Node],
        line: usize,
        node_name: &str,
    ) -> Result<(Context, Vec<ENode>, Vec<ENode>), EscapeError> {
        let (then_context, then_body) = self.escape_list(context.clone(), then_body)?;
        let (else_context, else_body) = self.escape_list(context, else_body)?;
        let joined = join(&then_context, &else_context, line, node_name)?;
        Ok((joined, then_body, else_body))
    }

    /// Escapes `range`, including Go's loop re-entry fixed point.
    fn escape_range(
        &mut self,
        context: Context,
        body: &[Node],
        else_body: &[Node],
        line: usize,
    ) -> Result<(Context, Vec<ENode>, Vec<ENode>), EscapeError> {
        let (body_context, body_nodes) = self.escape_list(context.clone(), body)?;

        // A range body can run more than once. Check that escaping it once and
        // then again from its own output context converges (`escapeBranch`'s
        // `escapeListConditionally` + `join`). The probe works on the original
        // nodes, like Go, so its edits are discarded.
        let mut probe = self.clone();
        let (reentry_context, _) = match probe.escape_list(body_context.clone(), body) {
            Ok(result) => result,
            Err(mut error) => {
                error.line = line;
                error.message = format!("on range loop re-entry: {}", error.message);
                return Err(error);
            }
        };
        let body_context = match join(&body_context, &reentry_context, line, "range") {
            Ok(joined) => joined,
            Err(mut error) => {
                error.line = line;
                error.message = format!("on range loop re-entry: {}", error.message);
                return Err(error);
            }
        };

        let (else_context, else_body) = self.escape_list(context, else_body)?;
        let joined = join(&body_context, &else_context, line, "range")?;
        Ok((joined, body_nodes, else_body))
    }

    /// Port of Go's `escapeAction`.
    fn escape_action(
        &mut self,
        context: Context,
        pipe: &Pipeline,
        line: usize,
    ) -> Result<(Context, Pipeline, Vec<EscaperStep>, bool), EscapeError> {
        if pipe.decl.is_some() {
            // A local variable assignment, not an interpolation.
            return Ok((context, pipe.clone(), Vec::new(), false));
        }

        let mut context = nudge(context.clone());

        // Reject a predefined escaper used mid-pipeline, and `html` in an
        // unquoted attribute (where it would not be an escaper at all).
        for (position, command) in pipe.commands.iter().enumerate() {
            let Command::Func { name, .. } = command else {
                continue;
            };
            if !is_predefined(name) {
                continue;
            }
            let is_mid_pipeline = position + 1 < pipe.commands.len();
            let is_unquoted_attr = context.state == State::Attr
                && context.delim == Delim::SpaceOrTagEnd
                && name == "html";
            if is_mid_pipeline || is_unquoted_attr {
                return Err(EscapeError::new(
                    EscapeCode::PredefinedEscaper,
                    line,
                    format!("predefined escaper {name:?} disallowed in template"),
                ));
            }
        }

        let literal_html_passthrough = literal_html_passthrough(&context);
        let mut escapes = context_escapers(&mut context, line)?;
        let mut pipe = pipe.clone();
        ensure_pipeline_contains(&mut pipe, &mut escapes);
        Ok((context, pipe, escapes, literal_html_passthrough))
    }
}

/// Whether Ferrobase's documented `Value::Html` pass-through applies here.
///
/// Structure positions (tag/attribute names, the `<meta content>` URL part and
/// comments) must still run their structural escaper; ordinary content
/// positions keep the existing "safe HTML is written verbatim" contract.
fn literal_html_passthrough(context: &Context) -> bool {
    !matches!(
        context.state,
        State::Tag | State::AttrName | State::MetaContentUrl
    ) && !is_comment(context.state)
}

/// Port of Go's `nudge`: follows the zero-width transitions that happen when
/// an action starts in `stateTag`, `stateAfterName` or `stateBeforeValue`.
fn nudge(mut context: Context) -> Context {
    match context.state {
        State::Tag => {
            // In `<foo {{.}}`, the action should emit an attribute.
            context.state = State::AttrName;
        }
        State::BeforeValue => {
            // In `<foo bar={{.}}`, the action is an undelimited value.
            context.state = attr_start_state(context.attr);
            context.delim = Delim::SpaceOrTagEnd;
            context.attr = Attr::None;
        }
        State::AfterName => {
            // In `<foo bar {{.}}`, the action is an attribute name.
            context.state = State::AttrName;
            context.attr = Attr::None;
        }
        _ => {}
    }
    context
}

/// Port of Go's `attrStartStates`.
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

/// Computes the ordered escaper chain for an action's start context.
fn context_escapers(context: &mut Context, line: usize) -> Result<Vec<EscaperStep>, EscapeError> {
    let mut escapes = Vec::with_capacity(3);
    let state = context.state;
    match state {
        State::Url
        | State::CssDqStr
        | State::CssSqStr
        | State::CssDqUrl
        | State::CssSqUrl
        | State::CssUrl => {
            match context.url_part {
                UrlPart::None => escapes.push(EscaperStep::Context(Escaper::UrlFilter)),
                UrlPart::PreQuery | UrlPart::QueryOrFrag => {}
                UrlPart::Unknown => {
                    return Err(EscapeError::new(
                        EscapeCode::AmbigContext,
                        line,
                        "a value appears in an ambiguous context within a URL",
                    ));
                }
            }
            match context.url_part {
                UrlPart::None | UrlPart::PreQuery => match context.state {
                    State::CssDqStr | State::CssSqStr => {
                        escapes.push(EscaperStep::Context(Escaper::Css));
                    }
                    _ => escapes.push(EscaperStep::Context(Escaper::UrlNormalizer)),
                },
                UrlPart::QueryOrFrag => escapes.push(EscaperStep::Context(Escaper::UrlEscaper)),
                UrlPart::Unknown => unreachable!("rejected above"),
            }
        }
        State::MetaContent => {
            // Handled by the delimiter check below.
        }
        State::MetaContentUrl => escapes.push(EscaperStep::Context(Escaper::UrlFilter)),
        State::Js => {
            escapes.push(EscaperStep::Context(Escaper::JsVal));
            // A slash after a value starts a division operator.
            context.js_ctx = JsCtx::DivOp;
        }
        State::JsDqStr | State::JsSqStr => {
            escapes.push(EscaperStep::Context(Escaper::JsStr));
        }
        State::JsTemplateLiteral => {
            escapes.push(EscaperStep::Context(Escaper::JsTmplLit));
        }
        State::JsRegexp => {
            escapes.push(EscaperStep::Context(Escaper::JsRegexp));
        }
        State::Css => escapes.push(EscaperStep::Context(Escaper::CssValue)),
        State::Text => escapes.push(EscaperStep::Context(Escaper::Html)),
        State::Rcdata => escapes.push(EscaperStep::Context(Escaper::Rcdata)),
        State::Attr => {
            // Handled by the delimiter check below.
        }
        State::AttrName | State::Tag => {
            context.state = State::AttrName;
            escapes.push(EscaperStep::Context(Escaper::HtmlName));
        }
        State::Srcset => escapes.push(EscaperStep::Context(Escaper::Srcset)),
        State::HtmlComment
        | State::JsBlockComment
        | State::JsLineComment
        | State::JsHtmlOpenComment
        | State::JsHtmlCloseComment
        | State::CssBlockComment
        | State::CssLineComment => escapes.push(EscaperStep::Context(Escaper::Comment)),
        State::Error | State::Dead | State::AfterName | State::BeforeValue => {
            return Err(EscapeError::new(
                EscapeCode::Internal,
                line,
                format!("unexpected state {state} in escapeAction"),
            ));
        }
    }

    match context.delim {
        Delim::None => {}
        Delim::SpaceOrTagEnd => escapes.push(EscaperStep::Context(Escaper::Nospace)),
        Delim::DoubleQuote | Delim::SingleQuote => {
            escapes.push(EscaperStep::Context(Escaper::Attr));
        }
    }

    Ok(escapes)
}

/// Port of Go's `ensurePipelineContains`, adapted to the A2 split chain.
///
/// Go appends the contextual escapers to `pipe.Cmds`; this port keeps them in
/// `escapes` and only removes a trailing predefined escaper that a contextual
/// step replaces. The resulting order is identical: pipeline commands first,
/// then the `escapes` steps in order.
fn ensure_pipeline_contains(pipe: &mut Pipeline, escapes: &mut Vec<EscaperStep>) {
    if escapes.is_empty() {
        return;
    }
    let Some(last) = pipe.commands.last() else {
        return;
    };
    let Command::Func { name, args, .. } = last else {
        return;
    };
    if !is_predefined(name) {
        return;
    }
    let predefined = if name == "html" {
        EscaperStep::Html
    } else {
        EscaperStep::UrlQuery
    };
    let duplicate = escapes
        .iter()
        .position(|step| normalized_esc_fn(*step) == normalized_esc_fn(predefined));

    // `{{ esc arg1 ... argN }}` becomes `{{ _eval_args_ arg1 ... argN | esc }}`
    // so that `esc` can be merged like any trailing pipeline stage.
    if pipe.commands.len() == 1 && !args.is_empty() {
        if let Some(Command::Func { name, .. }) = pipe.commands.first_mut() {
            *name = EVAL_ARGS_NAME.to_owned();
        }
        match duplicate {
            Some(index) => escapes[index] = predefined,
            None => escapes.insert(0, predefined),
        }
        return;
    }

    // The predefined escaper will already run as part of the contextual chain.
    // Drop it from the pipeline and use the predefined spelling at its slot.
    if let Some(index) = duplicate {
        escapes[index] = predefined;
        pipe.commands.pop();
    }
}

/// Port of Go's `normalizeEscFn`: names that are interchangeable for merging.
fn normalized_esc_fn(step: EscaperStep) -> &'static str {
    match step {
        EscaperStep::Html => "html",
        EscaperStep::UrlQuery => "urlquery",
        EscaperStep::Context(escaper) => match escaper {
            // `attrescaper`, `htmlescaper` and `rcdataescaper` all escape the
            // same five characters Go's `html` function does.
            Escaper::Attr | Escaper::Html | Escaper::Rcdata => "html",
            // `urlescaper` and `urlnormalizer` merge with `urlquery`.
            Escaper::UrlEscaper | Escaper::UrlNormalizer => "urlquery",
            other => other.go_name(),
        },
    }
}

/// `predefinedEscapers` from Go's `escape.go`.
fn is_predefined(name: &str) -> bool {
    name == "html" || name == "urlquery"
}

/// Port of Go's `join`: joins the output contexts of branch alternatives.
fn join(a: &Context, b: &Context, line: usize, node_name: &str) -> Result<Context, EscapeError> {
    if a == b {
        return Ok(a.clone());
    }

    let mut context = a.clone();
    context.url_part = b.url_part;
    if &context == b {
        // The contexts differ only by urlPart.
        context.url_part = UrlPart::Unknown;
        return Ok(context);
    }

    context = a.clone();
    context.js_ctx = b.js_ctx;
    if &context == b {
        // The contexts differ only by jsCtx.
        context.js_ctx = JsCtx::Unknown;
        return Ok(context);
    }

    // Allow a nudged context to join with an unnudged one:
    //   <p title={{if .C}}{{.}}{{end}}
    // ends in an unquoted value state even though the else branch ends in
    // stateBeforeValue.
    let nudged_a = nudge(a.clone());
    let nudged_b = nudge(b.clone());
    if !(nudged_a == *a && nudged_b == *b)
        && let Ok(joined) = join(&nudged_a, &nudged_b, line, node_name)
    {
        return Ok(joined);
    }

    Err(EscapeError::new(
        EscapeCode::BranchEnd,
        line,
        format!(
            "{}{}{} branches end in different contexts: {a}, {b}",
            "{{", node_name, "}}"
        ),
    ))
}

/// Port of Go's `escapeText`: rewrites literal text and returns the context
/// after it.
fn escape_text(
    context: &Context,
    text: &str,
    line: usize,
) -> Result<(Context, String), EscapeError> {
    let source = text.as_bytes();
    let mut written = 0usize;
    let mut index = 0usize;
    let mut rewritten = Vec::with_capacity(source.len());
    let mut context = context.clone();

    while index != source.len() {
        let (next, consumed) = context_after_text(&context, &source[index..]);
        if let Some(error) = &next.err {
            return Err(EscapeError::from_context_error(error, line));
        }
        let next_index = index + consumed;

        if context.state == State::Text || context.state == State::Rcdata {
            let mut end = next_index;
            if next.state != context.state {
                for candidate in (index..end).rev() {
                    if source[candidate] == b'<' {
                        end = candidate;
                        break;
                    }
                }
            }
            let mut candidate = index;
            while candidate < end {
                if source[candidate] == b'<' && !starts_with_doctype(&source[candidate..]) {
                    rewritten.extend_from_slice(&source[written..candidate]);
                    rewritten.extend_from_slice(b"&lt;");
                    written = candidate + 1;
                }
                candidate += 1;
            }
        } else if is_comment(context.state) && context.delim == Delim::None {
            match context.state {
                State::JsBlockComment => {
                    // A multi-line comment counts as a line terminator for the
                    // JS parser; otherwise it is whitespace.
                    if contains_line_terminator(&source[written..next_index]) {
                        rewritten.push(b'\n');
                    } else {
                        rewritten.push(b' ');
                    }
                }
                State::CssBlockComment => rewritten.push(b' '),
                _ => {}
            }
            written = next_index;
        }

        if context.state != next.state && is_comment(next.state) && next.delim == Delim::None {
            // Preserve the portion between `written` and the comment opener.
            let mut comment_start = next_index.saturating_sub(2);
            if matches!(next.state, State::HtmlComment | State::JsHtmlOpenComment) {
                // "<!--" instead of "/*" or "//".
                comment_start = comment_start.saturating_sub(2);
            } else if next.state == State::JsHtmlCloseComment {
                // "-->" instead of "/*" or "//".
                comment_start = comment_start.saturating_sub(1);
            }
            if comment_start >= written {
                rewritten.extend_from_slice(&source[written..comment_start]);
            }
            written = next_index;
        }

        if is_in_script_literal(context.state)
            && contains_special_script_tag(&source[index..next_index])
        {
            rewritten.extend_from_slice(&source[written..index]);
            rewritten.extend_from_slice(&escape_special_script_tags(&source[index..next_index]));
            written = next_index;
        }

        if index == next_index && context.state == next.state {
            return Err(EscapeError::new(
                EscapeCode::Internal,
                line,
                "text transition made no progress",
            ));
        }

        context = next;
        index = next_index;
    }

    if written != 0 && context.state != State::Error {
        if !is_comment(context.state) || context.delim != Delim::None {
            rewritten.extend_from_slice(&source[written..]);
        }
        return match String::from_utf8(rewritten) {
            Ok(text) => Ok((context, text)),
            Err(_) => Err(EscapeError::new(
                EscapeCode::Internal,
                line,
                "escape pass produced invalid UTF-8",
            )),
        };
    }

    Ok((context, text.to_owned()))
}

/// Port of Go's `contextAfterText`.
fn context_after_text(context: &Context, source: &[u8]) -> (Context, usize) {
    if context.delim == Delim::None {
        let (next, consumed) = special_tag_end(context, source);
        if consumed == 0 {
            // A special end tag was seen; all preceding content was consumed.
            return (next, 0);
        }
        return transition_func(context.clone(), &source[..consumed]);
    }

    // We are at the beginning of an attribute value.
    let delim_ends: &[u8] = match context.delim {
        Delim::DoubleQuote => b"\"",
        Delim::SingleQuote => b"'",
        Delim::SpaceOrTagEnd => b" \t\n\x0c\r>",
        Delim::None => unreachable!("checked above"),
    };
    let mut consumed = index_any(source, delim_ends).unwrap_or(source.len());

    if context.delim == Delim::SpaceOrTagEnd && index_any(&source[..consumed], b"\"'<=`").is_some()
    {
        return (
            Context {
                state: State::Error,
                err: Some(ContextError::new(
                    TextErrorCode::BadHtml,
                    "quote, '<', '=' or '`' in an unquoted attribute",
                )),
                ..Context::default()
            },
            source.len(),
        );
    }

    if consumed == source.len() {
        // Remain inside the attribute. Decode character references first so
        // the transition sees `alert(&quot;x&quot;)` as quoted JS.
        let decoded = unescape_html(source);
        let mut context = context.clone();
        let mut rest = decoded.as_slice();
        while !rest.is_empty() {
            let (next, nread) = transition_func(context, rest);
            context = next;
            if nread == 0 {
                break;
            }
            rest = &rest[nread..];
        }
        return (context, source.len());
    }

    let mut element = context.element;

    // A non-JS `type` attribute inside a script tag ends JS mode.
    if context.state == State::Attr
        && context.element == Element::Script
        && context.attr == Attr::ScriptType
        && !is_js_type(&source[..consumed])
    {
        element = Element::None;
    }

    if context.delim != Delim::SpaceOrTagEnd {
        // Consume the closing quote.
        consumed += 1;
    }
    (
        Context {
            state: State::Tag,
            element,
            ..Context::default()
        },
        consumed,
    )
}

/// `tSpecialTagEnd`: finds the end tag of a raw-text or RCDATA element.
fn special_tag_end(context: &Context, source: &[u8]) -> (Context, usize) {
    if context.element != Element::None {
        // Script end tags inside script literals are ignored so the escape
        // pass can rewrite them to `\x3C/script`.
        if context.element == Element::Script
            && (is_in_script_literal(context.state) || is_comment(context.state))
        {
            return (context.clone(), source.len());
        }
        // `specialTagEndMarkers`: `<meta>` has an empty marker, which makes
        // `index_tag_end` look for a bare `</` followed by a separator.
        let marker: &[u8] = match context.element {
            Element::Script => b"script",
            Element::Style => b"style",
            Element::Textarea => b"textarea",
            Element::Title => b"title",
            Element::Meta => b"",
            Element::None => unreachable!("guarded above"),
        };
        if let Some(index) = index_tag_end(source, marker) {
            return (Context::default(), index);
        }
    }
    (context.clone(), source.len())
}

/// `isJSType` for a byte slice (the transition passes the raw MIME type).
fn is_js_type(mime_type: &[u8]) -> bool {
    match std::str::from_utf8(mime_type) {
        Ok(text) => escapers::is_js_type(text),
        Err(_) => false,
    }
}

// ---------------------------------------------------------------------------
// Text rewriting helpers.
// ---------------------------------------------------------------------------

/// Port of Go's `containsSpecialScriptTag`: `(?i)<(script|/script|!--)`.
fn contains_special_script_tag(source: &[u8]) -> bool {
    let mut index = 0usize;
    while let Some(offset) = source[index..].iter().position(|&byte| byte == b'<') {
        let position = index + offset;
        if special_script_tag_len(source, position).is_some() {
            return true;
        }
        index = position + 1;
    }
    false
}

/// Length of the `<`-prefixed special tag at `start`, if any.
fn special_script_tag_len(source: &[u8], start: usize) -> Option<usize> {
    let rest = source.get(start..)?;
    if rest.first() != Some(&b'<') {
        return None;
    }
    let after = &rest[1..];
    if starts_with_ignore_ascii_case(after, b"/script") {
        Some(1 + b"/script".len())
    } else if starts_with_ignore_ascii_case(after, b"script") {
        Some(1 + b"script".len())
    } else if after.starts_with(b"!--") {
        Some(1 + 3)
    } else {
        None
    }
}

/// Port of Go's `escapeSpecialScriptTags`: `<` becomes `\x3C`, group kept.
fn escape_special_script_tags(source: &[u8]) -> Vec<u8> {
    let mut escaped = Vec::with_capacity(source.len());
    let mut index = 0usize;
    while index < source.len() {
        match special_script_tag_len(source, index) {
            Some(length) => {
                escaped.extend_from_slice(b"\\x3C");
                escaped.extend_from_slice(&source[index + 1..index + length]);
                index += length;
            }
            None => {
                escaped.push(source[index]);
                index += 1;
            }
        }
    }
    escaped
}

/// `bytes.HasPrefix(bytes.ToUpper(s), "<!DOCTYPE")` without allocating.
fn starts_with_doctype(source: &[u8]) -> bool {
    starts_with_ignore_ascii_case(source, b"<!DOCTYPE")
}

fn starts_with_ignore_ascii_case(source: &[u8], prefix: &[u8]) -> bool {
    source.len() >= prefix.len() && source[..prefix.len()].eq_ignore_ascii_case(prefix)
}

fn contains_line_terminator(source: &[u8]) -> bool {
    if source.iter().any(|&byte| byte == b'\n' || byte == b'\r') {
        return true;
    }
    let Ok(text) = std::str::from_utf8(source) else {
        return false;
    };
    text.chars()
        .any(|character| character == '\u{2028}' || character == '\u{2029}')
}

fn index_any(source: &[u8], needles: &[u8]) -> Option<usize> {
    source.iter().position(|byte| needles.contains(byte))
}

// ---------------------------------------------------------------------------
// Minimal HTML character-reference decoder for attribute context tracking.
// ---------------------------------------------------------------------------

/// Decodes the character references that matter for token boundaries.
///
/// Go uses `html.UnescapeString`, whose named table has thousands of entries.
/// This port covers numeric references plus the XML named set; other named
/// references are left verbatim, which can only make the context machine more
/// conservative (it never turns a quote into a non-quote).
fn unescape_html(source: &[u8]) -> Vec<u8> {
    let mut decoded = Vec::with_capacity(source.len());
    let mut index = 0usize;
    while index < source.len() {
        if source[index] != b'&' {
            decoded.push(source[index]);
            index += 1;
            continue;
        }
        match decode_character_reference(&source[index..]) {
            Some((replacement, consumed)) => {
                decoded.extend_from_slice(replacement.encode_utf8(&mut [0; 4]).as_bytes());
                index += consumed;
            }
            None => {
                decoded.push(b'&');
                index += 1;
            }
        }
    }
    decoded
}

fn decode_character_reference(source: &[u8]) -> Option<(char, usize)> {
    let rest = source.strip_prefix(b"&")?;
    if let Some(rest) = rest.strip_prefix(b"#") {
        let (digits, radix, prefix_len) =
            if let Some(hex) = rest.strip_prefix(b"x").or_else(|| rest.strip_prefix(b"X")) {
                (hex, 16, 2)
            } else {
                (rest, 10, 1)
            };
        let mut value = 0u32;
        let mut length = 0usize;
        for &byte in digits {
            let digit = match byte {
                b'0'..=b'9' => u32::from(byte - b'0'),
                b'a'..=b'f' if radix == 16 => u32::from(byte - b'a') + 10,
                b'A'..=b'F' if radix == 16 => u32::from(byte - b'A') + 10,
                _ => break,
            };
            value = value.saturating_mul(radix).saturating_add(digit);
            length += 1;
        }
        if length == 0 || digits.get(length) != Some(&b';') {
            return None;
        }
        let character = char::from_u32(value).unwrap_or('\u{fffd}');
        return Some((character, 1 + prefix_len + length + 1));
    }

    let mut length = 0usize;
    while length < rest.len() && rest[length].is_ascii_alphanumeric() {
        length += 1;
    }
    if length == 0 || rest.get(length) != Some(&b';') {
        return None;
    }
    let name = &rest[..length];
    let character = match name {
        b"amp" => '&',
        b"apos" => '\'',
        b"gt" => '>',
        b"lt" => '<',
        b"nbsp" => '\u{a0}',
        b"quot" => '"',
        _ => return None,
    };
    Some((character, 1 + length + 1))
}

// ---------------------------------------------------------------------------
// Executor-facing helpers (P3W consumes these; P3E only tests them).
// ---------------------------------------------------------------------------

/// Applies an escaper chain to an evaluated action value, exactly as Go's
/// rewritten pipeline would.
///
/// The value type is propagated between steps: a contextual escaper returns a
/// plain string, while the predefined `html` function would return a string
/// too (its content type is erased in Go as well). The executor is responsible
/// for RFC 0005 §3.6 H1 (`Value::Html` pass-through) *before* calling this.
pub(crate) fn apply_escapes(value: &Value, escapes: &[EscaperStep]) -> Value {
    let mut current = value.clone();
    for step in escapes {
        current = match *step {
            EscaperStep::Context(escaper) => Value::Str(escaper.apply(&current)),
            EscaperStep::Html => Value::Str(escape_html(&pipeline_string(&current))),
            EscaperStep::UrlQuery => Value::Str(escape_url_query(&pipeline_string(&current))),
        };
    }
    current
}

/// The string Go's predefined escapers see for a pipeline value.
fn pipeline_string(value: &Value) -> String {
    match value {
        // text/template writes an invalid value as `<no value>` before a
        // pipeline receives it.
        Value::Null => "<no value>".to_owned(),
        other => other.to_fmt_string(),
    }
}

/// Executes the [`EVAL_ARGS_NAME`] pseudo-command inserted by
/// [`ensure_pipeline_contains`].
///
/// This is Go's `evalArgs` (`escape.go`): a single string argument passes
/// through, otherwise the arguments are formatted with `fmt.Sprint` semantics.
pub(crate) fn eval_args(args: &[Value]) -> Value {
    let mut output = String::new();
    let mut previous_was_string = false;
    for (index, value) in args.iter().enumerate() {
        let is_string = value.is_stringy();
        if index > 0 && !previous_was_string && !is_string {
            output.push(' ');
        }
        output.push_str(&value.to_fmt_string());
        previous_was_string = is_string;
    }
    Value::Str(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::Expr;
    use crate::parser;

    #[test]
    fn mangle_names_follow_the_context() {
        assert_eq!(Context::default().mangle("t"), "t");
        let context = Context {
            state: State::Url,
            ..Context::default()
        };
        assert_eq!(context.mangle("t"), "t$htmltemplate_stateURL");
    }

    #[test]
    fn nudge_states_match_go() {
        let context = Context {
            state: State::Tag,
            ..Context::default()
        };
        assert_eq!(nudge(context).state, State::AttrName);

        let context = Context {
            state: State::AfterName,
            attr: Attr::Url,
            ..Context::default()
        };
        let nudged = nudge(context);
        assert_eq!(nudged.state, State::AttrName);
        assert_eq!(nudged.attr, Attr::None);

        let context = Context {
            state: State::BeforeValue,
            attr: Attr::Url,
            ..Context::default()
        };
        let nudged = nudge(context);
        assert_eq!(nudged.state, State::Url);
        assert_eq!(nudged.delim, Delim::SpaceOrTagEnd);
        assert_eq!(nudged.attr, Attr::None);
    }

    #[test]
    fn join_reports_branch_end_and_ambig_url_part() {
        let base = Context::default();
        let mut href = Context {
            state: State::Url,
            delim: Delim::DoubleQuote,
            url_part: UrlPart::PreQuery,
            ..Context::default()
        };
        assert!(join(&base, &href, 1, "if").is_err());

        let mut query = href.clone();
        query.url_part = UrlPart::QueryOrFrag;
        let joined = join(&href, &query, 1, "if").expect("only urlPart differs");
        assert_eq!(joined.url_part, UrlPart::Unknown);

        href.state = State::Text;
        let joined = join(&base, &href, 1, "if").is_err();
        assert!(joined);
    }

    fn escape_source(source: &str) -> Result<Escaped, EscapeError> {
        let parsed = parser::parse(source).expect("test template parses");
        escape_with_name(&parsed, "test")
    }

    #[test]
    fn text_rewrite_vectors_match_go() {
        let vectors: &[(&str, &str)] = &[
            ("a < b", "a &lt; b"),
            (
                "<!DOCTYPE html><p>a < b</p>",
                "<!DOCTYPE html><p>a &lt; b</p>",
            ),
            ("a<!--x-->b", "ab"),
            ("<!-- a < b -->", ""),
            ("<!--conditional--><b>x</b>", "<b>x</b>"),
            (
                "<script>// a\nvar b=2;</script>",
                "<script>\nvar b=2;</script>",
            ),
            (
                "<script>/* a */var b=2;</script>",
                "<script> var b=2;</script>",
            ),
            (
                "<style>/* a */ b{color:red}</style>",
                "<style>  b{color:red}</style>",
            ),
            (
                "<style>// a\nb{color:red}</style>",
                "<style>\nb{color:red}</style>",
            ),
            (
                "<script>var s = \"<!--\";</script>",
                "<script>var s = \"\\x3C!--\";</script>",
            ),
            (
                "<script>var s = \"<script>\";</script>",
                "<script>var s = \"\\x3Cscript>\";</script>",
            ),
            (
                "<script>var s = \"</ScRiPt>\";</script>",
                "<script>var s = \"\\x3C/ScRiPt>\";</script>",
            ),
            (
                "<script>var r = /<!--/;</script>",
                "<script>var r = /\\x3C!--/;</script>",
            ),
            (
                "<script>var t = `<!--`;</script>",
                "<script>var t = `\\x3C!--`;</script>",
            ),
            (
                "<style>a{content:\"<!--\"}</style>",
                "<style>a{content:\"<!--\"}</style>",
            ),
            (
                "<textarea>a < b</textarea>",
                "<textarea>a &lt; b</textarea>",
            ),
            ("<title>a < b</title>", "<title>a &lt; b</title>"),
        ];
        for (input, want) in vectors {
            let escaped = escape_source(input).unwrap_or_else(|error| {
                panic!("escape {input:?} failed: {error}");
            });
            let text = match escaped.root.as_slice() {
                [ENode::Text { text, .. }] => text.clone(),
                other => panic!("{input:?} produced {other:?}"),
            };
            assert_eq!(&text, want, "escapeText({input:?})");
        }
    }

    #[test]
    fn go_oracle_vectors_match() {
        // Expected bytes generated with Go 1.26.4 `html/template`; these cover
        // character-reference decoding, JS/CSS comment states and the
        // predefined-escaper merge order beyond the P0 corpus.
        let cases: Vec<(&str, Value, &str)> = vec![
            (
                "<button onclick=\"alert(&quot;{{.X}}&quot;)\">",
                map(&[("X", Value::Str("hi".into()))]),
                "<button onclick=\"alert(&quot;hi&quot;)\">",
            ),
            (
                "<button onclick='alert(&#39;{{.X}}&#39;)'>",
                map(&[("X", Value::Str("hi".into()))]),
                "<button onclick='alert(&#39;hi&#39;)'>",
            ),
            (
                "<button onclick=\"alert(&#x22;{{.X}}&#x22;)\">",
                map(&[("X", Value::Str("hi".into()))]),
                "<button onclick=\"alert(&#x22;hi&#x22;)\">",
            ),
            (
                "<a href=\"&#63;q={{.X}}\">",
                map(&[("X", Value::Str("a b".into()))]),
                "<a href=\"&#63;q=a%20b\">",
            ),
            (
                "<a href=\"&#35;frag{{.X}}\">",
                map(&[("X", Value::Str("a b".into()))]),
                "<a href=\"&#35;fraga%20b\">",
            ),
            (
                "<script>var a=1;<!-- {{.X}}\nvar b=2;</script>",
                map(&[("X", Value::Str("yo".into()))]),
                "<script>var a=1;\nvar b=2;</script>",
            ),
            (
                "<script>var a=1;--> {{.X}}\nvar b=2;</script>",
                map(&[("X", Value::Str("yo".into()))]),
                "<script>var a=1;\nvar b=2;</script>",
            ),
            (
                "<script>#! {{.X}}\nvar b=2;</script>",
                map(&[("X", Value::Str("yo".into()))]),
                "<script>\nvar b=2;</script>",
            ),
            (
                "<script>/* a\nb */var c=1;</script>",
                Value::Null,
                "<script>\nvar c=1;</script>",
            ),
            (
                "<style>/* a\nb */c{color:red}</style>",
                Value::Null,
                "<style> c{color:red}</style>",
            ),
            (
                "<script>var s = \"a < b <script>\";</script>",
                Value::Null,
                "<script>var s = \"a < b \\x3Cscript>\";</script>",
            ),
            (
                "{{html .X}}",
                map(&[("X", Value::Str("<b>".into()))]),
                "&lt;b&gt;",
            ),
            (
                "{{.H | html}}",
                map(&[("H", Value::Html("<b>".into()))]),
                "&lt;b&gt;",
            ),
            (
                "<a href=\"{{.X | urlquery}}\">",
                map(&[("X", Value::Str("javascript:alert(1)".into()))]),
                "<a href=\"%23ZgotmplZ\">",
            ),
            (
                "<!doctype html><p>a < b</p>",
                Value::Null,
                "<!doctype html><p>a &lt; b</p>",
            ),
            (
                "<a href=\"/?q={{.X}}\">",
                map(&[("X", Value::Str("a b".into()))]),
                "<a href=\"/?q=a%20b\">",
            ),
            (
                "<a href=\"/?q={{.X | urlquery}}\">",
                map(&[("X", Value::Str("a b".into()))]),
                "<a href=\"/?q=a&#43;b\">",
            ),
            (
                "<div class=\"{{.X}}\">",
                map(&[("X", Value::Str("a b".into()))]),
                "<div class=\"a b\">",
            ),
            (
                "<p title={{if .C}}{{.}}{{end}}>",
                map(&[("C", Value::Bool(true))]),
                "<p title=map[C:true]>",
            ),
            (
                "<script>{{if .C}}var x = 1{{end}}{{.X}}</script>",
                map(&[("C", Value::Bool(true)), ("X", Value::Str("a".into()))]),
                "<script>var x = 1\"a\"</script>",
            ),
            (
                "<script>--> {{.X}}\nvar a=1;</script>",
                map(&[("X", Value::Str("yo".into()))]),
                "<script>\nvar a=1;</script>",
            ),
            (
                "<script>#! {{.X}}\nvar a=1;</script>",
                map(&[("X", Value::Str("yo".into()))]),
                "<script>\nvar a=1;</script>",
            ),
            ("{{.X}}", map(&[("B", Value::Str("1".into()))]), ""),
        ];

        for (source, data, want) in cases {
            let got = render_source(source, &data)
                .unwrap_or_else(|error| panic!("escape {source:?} failed: {error}"));
            assert_eq!(got, want, "{source:?}");
        }
    }

    #[test]
    fn range_reentry_errors_name_the_loop() {
        let error = escape_source("{{range .L}}<a{{end}}").expect_err("unbalanced tag");
        assert_eq!(error.code, EscapeCode::BadHtml, "{error}");
        assert_eq!(error.line, 1);
        assert!(
            error.message.starts_with("on range loop re-entry: "),
            "range re-entry prefix missing: {error}"
        );
    }

    fn map(pairs: &[(&str, Value)]) -> Value {
        Value::Map(
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), value.clone()))
                .collect(),
        )
    }

    fn render_source(source: &str, data: &Value) -> Result<String, EscapeError> {
        let parsed = parser::parse(source).expect("test template parses");
        let escaped = escape_with_name(&parsed, "test")?;
        let mut output = String::new();
        render_nodes(&escaped.root, data, &mut output);
        Ok(output)
    }

    #[test]
    fn literal_html_passthrough_matches_the_documented_contract() {
        fn flag(source: &str) -> bool {
            let escaped = escape_source(source).unwrap_or_else(|error| {
                panic!("escape {source:?} failed: {error}");
            });
            find_action(&escaped.root).expect("test template has an action")
        }

        fn find_action(nodes: &[ENode]) -> Option<bool> {
            nodes.iter().find_map(|node| match node {
                ENode::Action {
                    literal_html_passthrough,
                    ..
                } => Some(*literal_html_passthrough),
                ENode::If {
                    then_body,
                    else_body,
                    ..
                } => find_action(then_body).or_else(|| find_action(else_body)),
                ENode::Range {
                    body, else_body, ..
                }
                | ENode::With {
                    body, else_body, ..
                } => find_action(body).or_else(|| find_action(else_body)),
                ENode::Text { .. } | ENode::Template { .. } => None,
            })
        }

        assert!(flag("<div>{{.X}}</div>"), "text content passes through");
        assert!(flag("<a href=\"{{.X}}\">"), "URL content follows H1");
        assert!(
            flag("<script>var x={{.X}}</script>"),
            "JS content follows H1"
        );
        assert!(
            flag("<style>a{color:{{.X}}}</style>"),
            "CSS content follows H1"
        );
        assert!(!flag("<div {{.X}}=\"a\">"), "attribute names are structure");
        assert!(
            !flag("<meta content=\"0; url={{.X}}\">"),
            "meta content URL is structure"
        );
        assert!(!flag("<!-- {{.X}} -->"), "comments never pass through");
    }

    #[test]
    fn action_chains_match_go() {
        let cases: &[(&str, &[EscaperStep])] = &[
            ("{{.X}}", &[EscaperStep::Context(Escaper::Html)]),
            (
                "<a href=\"{{.X}}\">",
                &[
                    EscaperStep::Context(Escaper::UrlFilter),
                    EscaperStep::Context(Escaper::UrlNormalizer),
                    EscaperStep::Context(Escaper::Attr),
                ],
            ),
            (
                "<style>a{color:{{.X}}}</style>",
                &[EscaperStep::Context(Escaper::CssValue)],
            ),
            (
                "<style>a{content:\"{{.X}}\"}</style>",
                &[
                    EscaperStep::Context(Escaper::UrlFilter),
                    EscaperStep::Context(Escaper::Css),
                ],
            ),
            (
                "<script>var s=\"{{.X}}\"</script>",
                &[EscaperStep::Context(Escaper::JsStr)],
            ),
            (
                "<script>var x={{.X}}</script>",
                &[EscaperStep::Context(Escaper::JsVal)],
            ),
            (
                "<div class={{.X}}>",
                &[EscaperStep::Context(Escaper::Nospace)],
            ),
            (
                "<div {{.X}}=\"a\">",
                &[EscaperStep::Context(Escaper::HtmlName)],
            ),
            (
                "<textarea>{{.X}}</textarea>",
                &[EscaperStep::Context(Escaper::Rcdata)],
            ),
            (
                "<img srcset=\"{{.X}}\">",
                &[
                    EscaperStep::Context(Escaper::Srcset),
                    EscaperStep::Context(Escaper::Attr),
                ],
            ),
            ("<!-- {{.X}} -->", &[EscaperStep::Context(Escaper::Comment)]),
        ];

        for (source, want) in cases {
            let escaped = escape_source(source).unwrap_or_else(|error| {
                panic!("escape {source:?} failed: {error}");
            });
            let mut found = None;
            collect_actions(&escaped.root, &mut |escapes| {
                if found.is_none() {
                    found = Some(escapes.to_vec());
                }
            });
            assert_eq!(found.as_deref(), Some(*want), "chain for {source:?}");
        }
        // srcset is its own state: `<img srcset="{{.X}}">` enters stateSrcset,
        // so the chain above is a URL chain only for URL-valued attributes.
    }

    fn collect_actions<'a>(nodes: &'a [ENode], visit: &mut impl FnMut(&'a [EscaperStep])) {
        for node in nodes {
            match node {
                ENode::Action { escapes, .. } => visit(escapes),
                ENode::If {
                    then_body,
                    else_body,
                    ..
                } => {
                    collect_actions(then_body, visit);
                    collect_actions(else_body, visit);
                }
                ENode::Range {
                    body, else_body, ..
                }
                | ENode::With {
                    body, else_body, ..
                } => {
                    collect_actions(body, visit);
                    collect_actions(else_body, visit);
                }
                ENode::Text { .. } | ENode::Template { .. } => {}
            }
        }
    }

    #[test]
    fn predefined_escaper_rules_match_go() {
        for (source, want) in [
            (
                "<div class={{.X | html}}>",
                Some(EscapeCode::PredefinedEscaper),
            ),
            (
                "<div>{{.X | html | printf \"%s\"}}</div>",
                Some(EscapeCode::PredefinedEscaper),
            ),
            ("<div>{{.X | html}}</div>", None),
            ("<div>{{.X | urlquery}}</div>", None),
        ] {
            match escape_source(source) {
                Ok(_) => assert_eq!(want, None, "{source:?} should fail"),
                Err(error) => assert_eq!(Some(error.code), want, "{source:?}"),
            }
        }
    }

    #[test]
    fn predefined_merge_order_matches_go() {
        // `urlquery` replaces the URL normalizer at its own slot, not the whole
        // chain: urlfilter must still run first or an unsafe scheme would pass.
        let escaped = escape_source("<a href=\"{{.X | urlquery}}\">").unwrap();
        let mut found = None;
        collect_actions(&escaped.root, &mut |escapes| {
            if found.is_none() {
                found = Some(escapes.to_vec());
            }
        });
        assert_eq!(
            found.as_deref(),
            Some(
                &[
                    EscaperStep::Context(Escaper::UrlFilter),
                    EscaperStep::UrlQuery,
                    EscaperStep::Context(Escaper::Attr),
                ][..]
            )
        );
        let action = match &escaped.root[1] {
            ENode::Action { pipe, .. } => pipe,
            other => panic!("unexpected node {other:?}"),
        };
        // The trailing `urlquery` command was merged into the chain.
        assert_eq!(action.commands.len(), 1);

        // A bare `html` filter is merged with the contextual HTML escaper.
        let escaped = escape_source("<div>{{.X | html}}</div>").unwrap();
        let mut found = None;
        collect_actions(&escaped.root, &mut |escapes| {
            if found.is_none() {
                found = Some(escapes.to_vec());
            }
        });
        assert_eq!(found.as_deref(), Some(&[EscaperStep::Html][..]));

        // `{{html .X}}` keeps the evaluation in the pipeline as `_eval_args_`.
        let escaped = escape_source("<div>{{html .X}}</div>").unwrap();
        let action = match &escaped.root[1] {
            ENode::Action { pipe, escapes, .. } => (pipe, escapes),
            other => panic!("unexpected node {other:?}"),
        };
        assert_eq!(action.0.commands.len(), 1);
        match &action.0.commands[0] {
            Command::Func { name, args, .. } => {
                assert_eq!(name, EVAL_ARGS_NAME);
                assert_eq!(args.len(), 1);
            }
            other => panic!("unexpected command {other:?}"),
        }
        assert_eq!(action.1, &[EscaperStep::Html]);
    }

    #[test]
    fn end_context_and_branch_errors_match_go() {
        for (source, want) in [
            ("<div", EscapeCode::EndContext),
            ("<div title=\"x", EscapeCode::EndContext),
            ("<!-- x", EscapeCode::EndContext),
            ("<textarea>", EscapeCode::EndContext),
            ("<style>/* x", EscapeCode::EndContext),
            ("{{if .C}}<a href=\"{{end}}{{.X}}", EscapeCode::BranchEnd),
            (
                "<a href=\"{{if .C}}/p/{{else}}/s?q={{end}}{{.X}}\">",
                EscapeCode::AmbigContext,
            ),
            (
                "<script>var x = [{{range .L}}'{{.}},{{end}}]</script>",
                EscapeCode::BranchEnd,
            ),
            (
                "<script>var r = /[{{.X}}]/;</script>",
                EscapeCode::PartialCharset,
            ),
        ] {
            let error = escape_source(source).expect_err(source);
            assert_eq!(error.code, want, "{source:?}: {error}");
        }
    }

    #[test]
    fn template_calls_refuse_p4_specialization() {
        let error = escape_source("{{define \"t\"}}{{.}}{{end}}<a href=\"{{template \"t\" .X}}\">")
            .expect_err("template calls are P4");
        assert_eq!(error.code, EscapeCode::OutputContext);
        assert!(
            error.message.contains("PARSER-P4"),
            "message names the dependency: {error}"
        );
        assert!(
            error.message.contains("$htmltemplate_stateURL"),
            "mangled input context is reported: {error}"
        );
    }

    #[test]
    fn ensure_pipeline_contains_matches_go_vectors() {
        fn pipeline(source: &str) -> Pipeline {
            let parsed = parser::parse(source).expect("parse");
            match parsed.root.into_iter().next().unwrap() {
                Node::Action { pipe, .. } => pipe,
                other => panic!("expected action, got {other:?}"),
            }
        }

        let mut pipe = pipeline("{{.X}}");
        ensure_pipeline_contains(&mut pipe, &mut Vec::new());
        assert_eq!(pipe.commands.len(), 1, "empty chain never rewrites");

        let mut pipe = pipeline("{{.X | html}}");
        ensure_pipeline_contains(&mut pipe, &mut vec![EscaperStep::Context(Escaper::Html)]);
        assert_eq!(pipe.commands.len(), 1);
        assert!(matches!(
            &pipe.commands[0],
            Command::Expr(Expr::Field { .. })
        ));

        let mut pipe = pipeline("{{html .X}}");
        ensure_pipeline_contains(&mut pipe, &mut vec![EscaperStep::Context(Escaper::Html)]);
        match &pipe.commands[0] {
            Command::Func { name, args, .. } => {
                assert_eq!(name, EVAL_ARGS_NAME);
                assert_eq!(args.len(), 1);
            }
            other => panic!("unexpected command {other:?}"),
        }

        let mut pipe = pipeline("{{.X | urlquery}}");
        let mut steps = vec![
            EscaperStep::Context(Escaper::UrlFilter),
            EscaperStep::Context(Escaper::UrlNormalizer),
        ];
        ensure_pipeline_contains(&mut pipe, &mut steps);
        assert_eq!(pipe.commands.len(), 1);
        assert_eq!(
            steps,
            vec![
                EscaperStep::Context(Escaper::UrlFilter),
                EscaperStep::UrlQuery
            ]
        );
    }

    // -----------------------------------------------------------------------
    // P0 corpus: parse -> escape -> execute the escaped tree.
    //
    // The executor below is deliberately test-only. It covers only the small
    // language subset the corpus uses (`.`, fields, `if`, `with`, `range`), so
    // the production renderer stays untouched.
    // -----------------------------------------------------------------------

    use std::collections::BTreeMap;
    use std::path::PathBuf;

    #[derive(Debug, serde::Deserialize)]
    struct Corpus {
        go_version: String,
        cases: Vec<Case>,
    }

    #[derive(Debug, serde::Deserialize)]
    struct Case {
        name: String,
        template: String,
        #[serde(default)]
        data: serde_json::Value,
        expect: Expect,
    }

    #[derive(Debug, serde::Deserialize)]
    struct Expect {
        #[serde(default)]
        output: Option<String>,
        #[serde(default)]
        error_code: Option<String>,
    }

    /// Cases owned by PARSER-P4 (named-template specialization).
    const P4_CASES: &[&str] = &[
        "template/call-attr",
        "template/call-text",
        "template/call-text-context",
    ];

    #[test]
    fn p0_corpus_matches_go() {
        let corpus = load_corpus();
        assert!(corpus.go_version.starts_with("go1."));
        let mut pass = 0usize;
        let mut p4 = 0usize;
        let mut failures = Vec::new();

        for case in &corpus.cases {
            let result = escape_and_render(case);
            if P4_CASES.contains(&case.name.as_str()) {
                match result {
                    Err(error) if error.code == EscapeCode::OutputContext => p4 += 1,
                    other => failures.push(format!(
                        "{}: expected the explicit P4 rejection, got {other:?}",
                        case.name
                    )),
                }
                continue;
            }
            let matches = match (&case.expect.output, &case.expect.error_code) {
                (Some(want), None) => matches!(&result, Ok(got) if got == want),
                (None, Some(want)) => {
                    matches!(&result, Err(error) if error.code.name() == want)
                }
                _ => unreachable!("corpus is well formed"),
            };
            if matches {
                pass += 1;
            } else {
                failures.push(format!(
                    "{} [{}]:\n  template: {:?}\n  want: {:?}\n  got:  {:?}",
                    case.name,
                    case.template,
                    case.template,
                    (&case.expect.output, &case.expect.error_code),
                    result,
                ));
            }
        }

        println!(
            "escape engine (Go {}): {} cases, {} pass, {} P4, {} fail",
            corpus.go_version,
            corpus.cases.len(),
            pass,
            p4,
            failures.len()
        );
        assert!(
            failures.is_empty(),
            "{} P0 vectors failed:\n\n{}",
            failures.len(),
            failures.join("\n\n")
        );
        assert_eq!(p4, P4_CASES.len(), "all P4 vectors were rejected");
    }

    fn load_corpus() -> Corpus {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tools/context-vectors/corpus.json");
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        serde_json::from_str(&source)
            .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
    }

    fn escape_and_render(case: &Case) -> Result<String, EscapeError> {
        let parsed =
            parser::parse(&case.template).unwrap_or_else(|error| panic!("{}: {error}", case.name));
        let escaped = escape_with_name(&parsed, &case.name)?;
        let data = to_value(&case.data);
        let mut output = String::new();
        render_nodes(&escaped.root, &data, &mut output);
        Ok(output)
    }

    fn render_nodes(nodes: &[ENode], dot: &Value, output: &mut String) {
        for node in nodes {
            match node {
                ENode::Text { text, .. } => output.push_str(text),
                ENode::Action { pipe, escapes, .. } => {
                    if pipe.decl.is_some() {
                        continue;
                    }
                    let value = eval_pipeline(pipe, dot);
                    let value = apply_escapes(&value, escapes);
                    match value {
                        Value::Null => output.push_str("<no value>"),
                        other => output.push_str(&other.to_fmt_string()),
                    }
                }
                ENode::If {
                    cond,
                    then_body,
                    else_body,
                    ..
                } => {
                    if eval_pipeline(cond, dot).is_truthy() {
                        render_nodes(then_body, dot, output);
                    } else {
                        render_nodes(else_body, dot, output);
                    }
                }
                ENode::With {
                    pipe,
                    body,
                    else_body,
                    ..
                } => {
                    let value = eval_pipeline(pipe, dot);
                    if value.is_truthy() {
                        render_nodes(body, &value, output);
                    } else {
                        render_nodes(else_body, dot, output);
                    }
                }
                ENode::Range {
                    pipe,
                    body,
                    else_body,
                    ..
                } => {
                    let value = eval_pipeline(pipe, dot);
                    let items = match value {
                        Value::List(items) => items,
                        Value::Map(map) => map.into_values().collect(),
                        _ => Vec::new(),
                    };
                    if items.is_empty() {
                        render_nodes(else_body, dot, output);
                    }
                    for item in items {
                        render_nodes(body, &item, output);
                    }
                }
                ENode::Template { .. } => unreachable!("P4 nodes never survive"),
            }
        }
    }

    fn eval_pipeline(pipe: &Pipeline, dot: &Value) -> Value {
        let mut previous: Option<Value> = None;
        for command in &pipe.commands {
            let value = match command {
                Command::Expr(expr) => eval_expr(expr, dot),
                Command::Func { name, args, .. } => {
                    let mut values = args
                        .iter()
                        .map(|arg| eval_expr(arg, dot))
                        .collect::<Vec<_>>();
                    if let Some(previous) = previous.clone() {
                        values.push(previous);
                    }
                    match name.as_str() {
                        EVAL_ARGS_NAME | "print" => eval_args(&values),
                        "html" => Value::Str(escape_html(&args_text(&values))),
                        "urlquery" => Value::Str(escape_url_query(&args_text(&values))),
                        other => panic!("test executor: unsupported function {other:?}"),
                    }
                }
            };
            previous = Some(value);
        }
        previous.unwrap_or(Value::Null)
    }

    fn eval_expr(expr: &Expr, dot: &Value) -> Value {
        match expr {
            Expr::Dot => dot.clone(),
            Expr::Literal(value) => value.clone(),
            Expr::Field { base, names, .. } => {
                let mut value = eval_expr(base, dot);
                for name in names {
                    value = match value {
                        Value::Map(map) => map.get(name).cloned().unwrap_or(Value::Null),
                        _ => Value::Null,
                    };
                }
                value
            }
            other => panic!("test executor: unsupported expression {other:?}"),
        }
    }

    /// The string form of [`eval_args`], for the builtin `html`/`urlquery` the
    /// test executor still has to call when a merge keeps them in the pipeline.
    fn args_text(values: &[Value]) -> String {
        match eval_args(values) {
            Value::Str(text) => text,
            other => panic!("eval_args produced {other:?}"),
        }
    }

    fn to_value(json: &serde_json::Value) -> Value {
        match json {
            serde_json::Value::Null => Value::Null,
            serde_json::Value::Bool(value) => Value::Bool(*value),
            serde_json::Value::Number(number) => {
                if let Some(value) = number.as_i64() {
                    Value::Int(value)
                } else if let Some(value) = number.as_u64() {
                    Value::Int(i64::try_from(value).expect("corpus integer fits i64"))
                } else {
                    Value::Float(number.as_f64().expect("finite"))
                }
            }
            serde_json::Value::String(value) => Value::Str(value.clone()),
            serde_json::Value::Array(values) => Value::List(values.iter().map(to_value).collect()),
            serde_json::Value::Object(map) => {
                if map.len() == 1
                    && let Some(serde_json::Value::String(raw)) = map.get("__html__")
                {
                    return Value::Html(raw.clone());
                }
                Value::Map(
                    map.iter()
                        .map(|(key, value)| (key.clone(), to_value(value)))
                        .collect::<BTreeMap<_, _>>(),
                )
            }
        }
    }
}
