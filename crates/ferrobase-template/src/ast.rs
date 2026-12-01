//! The parsed template AST.
//!
//! The AST is exposed so callers can inspect a loaded renderer, but the normal
//! entry point is [`crate::Renderer`]. Parsing is intentionally permissive:
//! syntax errors are captured by the registry and reported from `render`.

use std::collections::BTreeMap;

use crate::value::Value;

/// A template node.
#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    /// Literal text.
    Text {
        /// Text to write verbatim.
        text: String,
        /// 1-based source line.
        line: usize,
    },
    /// A value-producing action. Actions with a declaration produce no output.
    Action {
        /// Pipeline to evaluate.
        pipe: Pipeline,
        /// 1-based source line.
        line: usize,
    },
    /// `if` / `else if` / `else`.
    If {
        /// Condition.
        cond: Pipeline,
        /// Body executed when the condition is truthy.
        then_body: Vec<Node>,
        /// Body executed otherwise.
        else_body: Vec<Node>,
        /// 1-based source line.
        line: usize,
    },
    /// `range` over a list, map, or integer.
    Range {
        /// Optional index/key variable (including the leading `$`).
        index_var: Option<String>,
        /// Optional element/value variable (including the leading `$`).
        value_var: Option<String>,
        /// `true` for `=`, `false` for `:=`.
        assign: bool,
        /// Pipeline producing the value to range over.
        pipe: Pipeline,
        /// Body executed per element.
        body: Vec<Node>,
        /// Body executed when the value is empty.
        else_body: Vec<Node>,
        /// 1-based source line.
        line: usize,
    },
    /// `with`.
    With {
        /// Pipeline whose value becomes the new dot.
        pipe: Pipeline,
        /// Body executed when the value is truthy.
        body: Vec<Node>,
        /// Body executed otherwise.
        else_body: Vec<Node>,
        /// 1-based source line.
        line: usize,
    },
    /// `template` invocation (also emitted by `block`).
    Template {
        /// Named template to execute.
        name: String,
        /// Optional pipeline supplying the new dot and `$`.
        arg: Option<Pipeline>,
        /// 1-based source line.
        line: usize,
    },
}

/// A pipeline: one or more commands separated by `|`.
#[derive(Debug, Clone, PartialEq)]
pub struct Pipeline {
    /// Optional `$x :=` or `$x =` prefix.
    pub decl: Option<Decl>,
    /// Pipeline commands.
    pub commands: Vec<Command>,
    /// 1-based source line.
    pub line: usize,
}

/// A pipeline variable declaration or assignment.
#[derive(Debug, Clone, PartialEq)]
pub struct Decl {
    /// Variable name including the leading `$`.
    pub name: String,
    /// `true` for `=`, `false` for `:=`.
    pub assign: bool,
}

/// One pipeline stage.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// A value expression.
    Expr(Expr),
    /// A function call.
    Func {
        /// Function name.
        name: String,
        /// Arguments.
        args: Vec<Expr>,
        /// 1-based source line.
        line: usize,
    },
}

/// A value expression.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    /// The current dot.
    Dot,
    /// Field access: `base.Name` or `.A.B`.
    Field {
        /// Expression producing the base value.
        base: Box<Expr>,
        /// Field names to apply in order.
        names: Vec<String>,
        /// 1-based source line.
        line: usize,
    },
    /// A variable such as `$x` (the root is `$`).
    Variable {
        /// Variable name including the leading `$`.
        name: String,
        /// 1-based source line.
        line: usize,
    },
    /// A literal value.
    Literal(Value),
    /// A parenthesized pipeline.
    Paren {
        /// The inner pipeline.
        pipe: Box<Pipeline>,
        /// 1-based source line.
        line: usize,
    },
    /// A function call with zero or more arguments.
    Func {
        /// Function name.
        name: String,
        /// Arguments.
        args: Vec<Expr>,
        /// 1-based source line.
        line: usize,
    },
}

/// The result of parsing one or more template sources.
#[derive(Debug, Clone, Default)]
pub(crate) struct Parsed {
    /// Root body.
    pub root: Vec<Node>,
    /// Named templates.
    pub templates: BTreeMap<String, Vec<Node>>,
}
