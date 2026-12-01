//! Errors produced while loading, parsing or executing a template.

/// A template error.
///
/// The public API defers parsing until [`crate::Renderer::render`], so a
/// malformed template is reported as [`TemplateError::Parse`] from `render`
/// rather than from `load_*`. Unknown functions and templates are likewise
/// resolved at render time, matching Go's observable behaviour for a template
/// whose function map is supplied at execution time.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TemplateError {
    /// The template source could not be parsed.
    #[error("template parse error at line {line}: {message}")]
    Parse {
        /// 1-based source line.
        line: usize,
        /// Human readable description.
        message: String,
    },

    /// Execution failed.
    #[error("template execute error at line {line}: {message}")]
    Render {
        /// 1-based source line.
        line: usize,
        /// Human readable description.
        message: String,
    },

    /// A field lookup on a map used a key that is not present.
    #[error("template execute error at line {line}: missing map key {key:?}")]
    MissingKey {
        /// 1-based source line.
        line: usize,
        /// The key that was requested.
        key: String,
    },

    /// An action named a function that is not in the function map.
    #[error("template execute error at line {line}: function {name:?} is not defined")]
    UnknownFunction {
        /// 1-based source line.
        line: usize,
        /// The function name.
        name: String,
    },

    /// A `template` action named an undefined template.
    #[error("template execute error: template {name:?} is not defined")]
    TemplateNotFound {
        /// The template name.
        name: String,
    },

    /// A load-time operation failed (missing file, unreadable file, bad glob, ...).
    #[error("template load error: {message}")]
    Load {
        /// Human readable description.
        message: String,
    },

    /// A security limit was exceeded.
    #[error("template limit exceeded: {limit}")]
    Limit {
        /// The name of the limit that fired.
        limit: &'static str,
    },

    /// An error returned by a user supplied function.
    ///
    /// The renderer converts this into a [`TemplateError::Render`] carrying the
    /// source line of the call site.
    #[error("{0}")]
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
            Self::TemplateNotFound { .. }
            | Self::Load { .. }
            | Self::Limit { .. }
            | Self::Message(_) => None,
        }
    }
}
