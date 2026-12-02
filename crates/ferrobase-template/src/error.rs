//! Errors produced while loading, parsing or executing a template.

use std::fmt;

/// A Go `html/template.ErrorCode` reported by the load-time escape pass.
///
/// The eleven Go codes are reproduced verbatim; [`EscapeCode::Internal`] is the
/// Rust replacement for the states where Go would `panic` (RFC 0005 §6.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EscapeCode {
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
    pub const fn name(self) -> &'static str {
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
}

impl fmt::Display for EscapeCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// A template error.
///
/// The public API defers parsing until [`crate::Renderer::render`], so a
/// malformed template is reported as [`TemplateError::Parse`] from `render`
/// rather than from `load_*`. Unknown functions and templates are likewise
/// resolved at render time, matching Go's observable behaviour for a template
/// whose function map is supplied at execution time.
///
/// [`TemplateError::Escape`] is the load-time escape failure Go's
/// `html/template` reports on the first `Execute`; like a parse error it is
/// stored as the renderer's deferred error, so nothing is ever written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateError {
    /// The template source could not be parsed.
    Parse {
        /// 1-based source line.
        line: usize,
        /// Human readable description.
        message: String,
    },

    /// The `html/template`-style escape pass rejected the template.
    Escape {
        /// The Go `ErrorCode` (plus [`EscapeCode::Internal`]).
        code: EscapeCode,
        /// 1-based source line, or 0 when the error has no position.
        line: usize,
        /// Template name the error is attributed to; may be empty.
        template: String,
        /// Human readable description.
        message: String,
    },

    /// Execution failed.
    Render {
        /// 1-based source line.
        line: usize,
        /// Human readable description.
        message: String,
    },

    /// A field lookup on a map used a key that is not present.
    MissingKey {
        /// 1-based source line.
        line: usize,
        /// The key that was requested.
        key: String,
    },

    /// An action named a function that is not in the function map.
    UnknownFunction {
        /// 1-based source line.
        line: usize,
        /// The function name.
        name: String,
    },

    /// A `template` action named an undefined template.
    TemplateNotFound {
        /// The template name.
        name: String,
    },

    /// A load-time operation failed (missing file, unreadable file, bad glob, ...).
    Load {
        /// Human readable description.
        message: String,
    },

    /// A security limit was exceeded.
    Limit {
        /// The name of the limit that fired.
        limit: &'static str,
    },

    /// An error returned by a user supplied function.
    ///
    /// The renderer converts this into a [`TemplateError::Render`] carrying the
    /// source line of the call site.
    Message(String),
}

impl TemplateError {
    /// Builds a parse error.
    pub fn parse(line: usize, message: impl Into<String>) -> Self {
        Self::Parse {
            line,
            message: message.into(),
        }
    }

    /// Builds an escape error.
    pub fn escape(
        code: EscapeCode,
        line: usize,
        template: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self::Escape {
            code,
            line,
            template: template.into(),
            message: message.into(),
        }
    }

    /// Builds a render error.
    pub fn render(line: usize, message: impl Into<String>) -> Self {
        Self::Render {
            line,
            message: message.into(),
        }
    }

    /// Builds a plain message error.
    ///
    /// Custom functions should return this variant; the renderer adds the call
    /// site before surfacing it.
    pub fn message(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }

    /// Builds a load error.
    pub fn load(message: impl Into<String>) -> Self {
        Self::Load {
            message: message.into(),
        }
    }

    /// Returns the 1-based source line when the variant carries one.
    pub fn line(&self) -> Option<usize> {
        match self {
            Self::Parse { line, .. }
            | Self::Render { line, .. }
            | Self::MissingKey { line, .. }
            | Self::UnknownFunction { line, .. } => Some(*line),
            Self::Escape { line, .. } => (*line != 0).then_some(*line),
            Self::TemplateNotFound { .. }
            | Self::Load { .. }
            | Self::Limit { .. }
            | Self::Message(_) => None,
        }
    }
}

impl fmt::Display for TemplateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse { line, message } => {
                write!(formatter, "template parse error at line {line}: {message}")
            }
            Self::Escape {
                line,
                template,
                message,
                ..
            } => {
                // Go's `html/template.Error.Error`: `html/template:name:line:
                // description`, omitting the line when there is no position
                // and the name when the template is unnamed.
                if *line != 0 {
                    write!(formatter, "html/template:{template}:{line}: {message}")
                } else if template.is_empty() {
                    write!(formatter, "html/template: {message}")
                } else {
                    write!(formatter, "html/template:{template}: {message}")
                }
            }
            Self::Render { line, message } => {
                write!(
                    formatter,
                    "template execute error at line {line}: {message}"
                )
            }
            Self::MissingKey { line, key } => write!(
                formatter,
                "template execute error at line {line}: missing map key {key:?}"
            ),
            Self::UnknownFunction { line, name } => write!(
                formatter,
                "template execute error at line {line}: function {name:?} is not defined"
            ),
            Self::TemplateNotFound { name } => write!(
                formatter,
                "template execute error: template {name:?} is not defined"
            ),
            Self::Load { message } => write!(formatter, "template load error: {message}"),
            Self::Limit { limit } => write!(formatter, "template limit exceeded: {limit}"),
            Self::Message(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for TemplateError {}
