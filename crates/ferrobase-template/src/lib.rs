//! A focused subset of Go's `text/template`, used by Ferrobase.
//!
//! The crate is deliberately standalone: it has no global registry, no
//! JavaScript runtime and no dependency on `ferrobase-core`. An application
//! creates a [`TemplateRegistry`], optionally adds functions, loads templates
//! into reusable [`Renderer`]s and renders them with a [`Value`].
//!
//! ```
//! use ferrobase_template::{TemplateRegistry, Value};
//!
//! let mut registry = TemplateRegistry::new();
//! let renderer = registry.load_string("Hello {{if .Name}}{{.Name}}{{else}}guest{{end}}!");
//! let data = Value::Map([("Name".to_owned(), Value::Str("Ada".into()))].into());
//! assert_eq!(renderer.render(&data).unwrap(), "Hello Ada!");
//! ```
//!
//! # Supported syntax
//!
//! * literal text, actions and `{{/* comments */}}`
//! * `{{- ... -}}` trim markers
//! * `if` / `else if` / `else`, `range`, `with`
//! * `template`, `define`, `block`
//! * dot (`.`), fields (`.A.B`), variables (`$x`, `$`), pipelines (`|`)
//! * function calls, parenthesized pipelines and literals
//! * built-ins: `and or not eq ne lt le gt ge len index slice print printf
//!   println html js urlquery call`, plus the `raw` helper that returns
//!   [`Value::Html`]
//!
//! # Deferred errors
//!
//! `load_*` never fails. The first lexer/parser error is stored on the
//! [`Renderer`] and returned from [`Renderer::render`]. Unknown functions,
//! unknown templates and type errors are also render-time errors.
//!
//! # Security limits
//!
//! Parsing stops at [`MAX_PARSE_DEPTH`], execution at [`MAX_RENDER_STEPS`], and
//! rendered output at [`MAX_OUTPUT_BYTES`]. Named templates may recurse at most
//! [`MAX_TEMPLATE_DEPTH`] times.
//!
//! # Deliberately unsupported Go features
//!
//! * `html/template`'s callee specialization (PARSER-P4): an
//!   [`TemplateKind::Html`] template that reaches a `{{template}}` call reports
//!   [`TemplateError::Escape`] with `EscapeCode::OutputContext` instead of
//!   guessing a context. Everything else in the analyzer is implemented as a
//!   load-time escape pass (RFC 0005): text/comment rewriting, branch joins,
//!   end-context validation and the contextual escaper chains.
//! * Methods on values, function values and custom Go method sets.
//! * `break` / `continue` actions and `{{else with}}` / `{{else range}}`.
//! * Channels, structs, pointers and non-`i64`/`f64` numeric types.
//! * The `missingkey` option: [`TemplateKind::Text`] reports a missing map key
//!   as [`TemplateError::MissingKey`]; [`TemplateKind::Html`] renders `""`, as
//!   `html/template` does.
//! * `range` over strings or channels (lists, maps and integers are supported).
//! * `printf` verbs outside `%s %d %v %q %t %f` (unknown verbs render Go-style
//!   `%!verb(...)` markers); `%0Nd` width is supported.
//! * A real `call` over data-supplied function values. Ferrobase's `call` takes
//!   a function *name* string, so a function map lookup remains the only way to
//!   invoke code.

#![forbid(unsafe_code)]

pub mod ast;
pub mod error;
pub mod func;
pub mod value;

mod builtins;
mod context;
mod escape;
mod escapers;
mod glob;
mod lexer;
mod parser;
mod printf;
mod registry;
mod render;
mod transition;

pub use ast::{Command, Decl, Expr, Node, Pipeline};
pub use error::{EscapeCode, TemplateError};
pub use func::{Func, FuncMap, func};
pub use registry::{Renderer, TemplateKind, TemplateRegistry};
pub use value::Value;

/// Maximum nesting depth accepted by the parser.
pub const MAX_PARSE_DEPTH: usize = 64;

/// Maximum number of execution steps per render.
pub const MAX_RENDER_STEPS: u64 = 1_000_000;

/// Maximum rendered output size in bytes (8 MiB).
pub const MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;

/// Maximum recursion depth for named `template` invocations.
pub const MAX_TEMPLATE_DEPTH: usize = 64;
