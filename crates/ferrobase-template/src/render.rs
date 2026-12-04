//! Template execution.

use std::collections::BTreeMap;

use crate::ast::{Command, Expr, Node, Parsed, Pipeline};
use crate::error::{EscapeCode, TemplateError};
use crate::escape::{ENode, EVAL_ARGS_NAME, Escaped, apply_escapes, eval_args};
use crate::func::FuncMap;
use crate::registry::TemplateKind;
use crate::value::Value;
use crate::{MAX_OUTPUT_BYTES, MAX_RENDER_STEPS, MAX_TEMPLATE_DEPTH};

/// Everything a renderer owns.
pub(crate) struct RendererInner {
    pub program: Parsed,
    /// The load-time escape plan for [`TemplateKind::Html`]; `None` for text
    /// templates and for HTML templates whose escape pass failed (the error is
    /// stored in `deferred`).
    pub escaped: Option<Escaped>,
    pub funcs: FuncMap,
    pub kind: TemplateKind,
    pub deferred: Option<TemplateError>,
    pub source_key: String,
}

/// Executes a parsed template.
///
/// [`TemplateKind::Html`] runs the tree the load-time escape pass produced
/// (RFC 0005 §3.2 A2), so escaping is Go's rewritten pipeline instead of a
/// render-time context tracker. [`TemplateKind::Text`] runs the original tree
/// verbatim, which is the byte-identical guarantee the mail layout relies on.
pub(crate) fn render(inner: &RendererInner, data: &Value) -> Result<String, TemplateError> {
    if let Some(error) = &inner.deferred {
        return Err(error.clone());
    }
    let mut execution = Execution {
        inner,
        output: String::new(),
        steps: 0,
        template_depth: 0,
    };
    let mut env = Env::new(data.clone());
    if inner.kind == TemplateKind::Html {
        let Some(escaped) = &inner.escaped else {
            // The escape pass always stores either a plan or a deferred error,
            // so this is an internal invariant, not a reachable state.
            return Err(TemplateError::escape(
                EscapeCode::Internal,
                0,
                "",
                "html template has no escape plan",
            ));
        };
        execution.exec_escaped_nodes(&escaped.root, data, &mut env)?;
    } else {
        execution.exec_nodes(&inner.program.root, data, &mut env)?;
    }
    Ok(execution.output)
}

struct Execution<'a> {
    inner: &'a RendererInner,
    output: String,
    steps: u64,
    template_depth: usize,
}

/// The loop-variable bindings of one `range` node.
///
/// Bundled so the text and escaped executors can share
/// [`Execution::exec_range_body`] within clippy's argument budget without an
/// allow; the field order mirrors the former argument order.
struct RangeBindings<'a> {
    index_var: &'a Option<String>,
    value_var: &'a Option<String>,
    assign: bool,
    line: usize,
}

impl Execution<'_> {
    fn tick(&mut self) -> Result<(), TemplateError> {
        self.steps += 1;
        if self.steps > MAX_RENDER_STEPS {
            return Err(TemplateError::Limit {
                limit: "render step budget",
            });
        }
        Ok(())
    }

    fn write(&mut self, text: &str) -> Result<(), TemplateError> {
        let length = self
            .output
            .len()
            .checked_add(text.len())
            .ok_or(TemplateError::Limit {
                limit: "output cap",
            })?;
        if length > MAX_OUTPUT_BYTES {
            return Err(TemplateError::Limit {
                limit: "output cap",
            });
        }
        self.output.push_str(text);
        Ok(())
    }

    /// Executes the original tree for [`TemplateKind::Text`].
    ///
    /// Text kind keeps `text/template` semantics: no escaping, `<no value>`
    /// for nil, and a template call continues in the callee's own tree.
    fn exec_nodes(
        &mut self,
        nodes: &[Node],
        dot: &Value,
        env: &mut Env,
    ) -> Result<(), TemplateError> {
        for node in nodes {
            self.tick()?;
            match node {
                Node::Text { text, .. } => self.write(text)?,
                Node::Action { pipe, line } => {
                    let value = self.eval_pipeline(pipe, dot, env)?;
                    if let Some(decl) = &pipe.decl {
                        env.bind(&decl.name, value, decl.assign, *line)?;
                    } else {
                        self.write(&value.to_output_string())?;
                    }
                }
                Node::If {
                    cond,
                    then_body,
                    else_body,
                    line,
                } => {
                    env.push_scope();
                    let value = self.eval_pipeline(cond, dot, env)?;
                    if let Some(decl) = &cond.decl {
                        env.bind(&decl.name, value.clone(), decl.assign, *line)?;
                    }
                    let result = if value.is_truthy() {
                        self.exec_nodes(then_body, dot, env)
                    } else {
                        self.exec_nodes(else_body, dot, env)
                    };
                    env.pop_scope();
                    result?;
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
                    env.push_scope();
                    let value = self.eval_pipeline(pipe, dot, env)?;
                    if let Some(decl) = &pipe.decl {
                        env.bind(&decl.name, value.clone(), decl.assign, *line)?;
                    }
                    let iterated = match self.exec_range_body(
                        RangeBindings {
                            index_var,
                            value_var,
                            assign: *assign,
                            line: *line,
                        },
                        &value,
                        body.as_slice(),
                        env,
                    ) {
                        Ok(iterated) => iterated,
                        Err(error) => {
                            env.pop_scope();
                            return Err(error);
                        }
                    };
                    if !iterated && let Err(error) = self.exec_nodes(else_body, dot, env) {
                        env.pop_scope();
                        return Err(error);
                    }
                    env.pop_scope();
                }
                Node::With {
                    pipe,
                    body,
                    else_body,
                    line,
                } => {
                    env.push_scope();
                    let value = self.eval_pipeline(pipe, dot, env)?;
                    if let Some(decl) = &pipe.decl {
                        env.bind(&decl.name, value.clone(), decl.assign, *line)?;
                    }
                    let result = if value.is_truthy() {
                        self.exec_nodes(body, &value, env)
                    } else {
                        self.exec_nodes(else_body, dot, env)
                    };
                    env.pop_scope();
                    result?;
                }
                Node::Template { name, arg, line: _ } => {
                    let value = match arg {
                        Some(pipe) => self.eval_pipeline(pipe, dot, env)?,
                        None => Value::Null,
                    };
                    let inner = self.inner;
                    let Some(nodes) = inner.program.templates.get(name) else {
                        return Err(TemplateError::TemplateNotFound { name: name.clone() });
                    };
                    if self.template_depth >= MAX_TEMPLATE_DEPTH {
                        return Err(TemplateError::Limit {
                            limit: "template recursion depth",
                        });
                    }
                    self.template_depth += 1;
                    let mut template_env = Env::new(value.clone());
                    let result = self.exec_nodes(nodes, &value, &mut template_env);
                    self.template_depth -= 1;
                    result?;
                }
            }
        }
        Ok(())
    }

    /// Executes the tree produced by [`crate::escape`] for
    /// [`TemplateKind::Html`].
    ///
    /// The pass already rewrote literal text and attached an escaper chain to
    /// every value-producing action, so execution is Go's rewritten pipeline:
    /// evaluate, apply the chain in order, write. `Value::Html` follows Go's
    /// content types (verbatim in text/RCDATA, tag-stripped in attributes,
    /// filtered in URL and JSON-escaped in JS), which is RFC 0005 §3.6 H2; the
    /// old literal pass-through (`H1`) is gone.
    fn exec_escaped_nodes(
        &mut self,
        nodes: &[ENode],
        dot: &Value,
        env: &mut Env,
    ) -> Result<(), TemplateError> {
        for node in nodes {
            self.tick()?;
            match node {
                ENode::Text { text, .. } => self.write(text)?,
                ENode::Action {
                    pipe,
                    escapes,
                    line,
                    ..
                } => {
                    let value = self.eval_pipeline(pipe, dot, env)?;
                    if let Some(decl) = &pipe.decl {
                        env.bind(&decl.name, value, decl.assign, *line)?;
                    } else {
                        let escaped = apply_escapes(&value, escapes);
                        // Go's escapers turn an untyped nil into `""`; the
                        // guard also covers an action with an empty chain.
                        let text = match &escaped {
                            Value::Null => String::new(),
                            other => other.to_output_string(),
                        };
                        self.write(&text)?;
                    }
                }
                ENode::If {
                    cond,
                    then_body,
                    else_body,
                    line,
                } => {
                    env.push_scope();
                    let value = self.eval_pipeline(cond, dot, env)?;
                    if let Some(decl) = &cond.decl {
                        env.bind(&decl.name, value.clone(), decl.assign, *line)?;
                    }
                    let result = if value.is_truthy() {
                        self.exec_escaped_nodes(then_body, dot, env)
                    } else {
                        self.exec_escaped_nodes(else_body, dot, env)
                    };
                    env.pop_scope();
                    result?;
                }
                ENode::Range {
                    index_var,
                    value_var,
                    assign,
                    pipe,
                    body,
                    else_body,
                    line,
                } => {
                    env.push_scope();
                    let value = self.eval_pipeline(pipe, dot, env)?;
                    if let Some(decl) = &pipe.decl {
                        env.bind(&decl.name, value.clone(), decl.assign, *line)?;
                    }
                    let iterated = match self.exec_range_body(
                        RangeBindings {
                            index_var,
                            value_var,
                            assign: *assign,
                            line: *line,
                        },
                        &value,
                        body.as_slice(),
                        env,
                    ) {
                        Ok(iterated) => iterated,
                        Err(error) => {
                            env.pop_scope();
                            return Err(error);
                        }
                    };
                    if !iterated && let Err(error) = self.exec_escaped_nodes(else_body, dot, env) {
                        env.pop_scope();
                        return Err(error);
                    }
                    env.pop_scope();
                }
                ENode::With {
                    pipe,
                    body,
                    else_body,
                    line,
                } => {
                    env.push_scope();
                    let value = self.eval_pipeline(pipe, dot, env)?;
                    if let Some(decl) = &pipe.decl {
                        env.bind(&decl.name, value.clone(), decl.assign, *line)?;
                    }
                    let result = if value.is_truthy() {
                        self.exec_escaped_nodes(body, &value, env)
                    } else {
                        self.exec_escaped_nodes(else_body, dot, env)
                    };
                    env.pop_scope();
                    result?;
                }
                ENode::Template { line, .. } => {
                    // `escape_with_name` rejects every reachable template call
                    // (PARSER-P4 owns callee specialization), so the escaped
                    // tree cannot contain one.
                    return Err(TemplateError::escape(
                        EscapeCode::Internal,
                        *line,
                        "",
                        "escaped tree contains a template call",
                    ));
                }
            }
        }
        Ok(())
    }

    /// Binds the loop variables and runs one body node list per element.
    ///
    /// The body type is generic so the text executor and the escaped executor
    /// share the loop semantics instead of drifting apart.
    fn exec_range_body<B: NodeList + ?Sized>(
        &mut self,
        bindings: RangeBindings<'_>,
        value: &Value,
        body: &B,
        env: &mut Env,
    ) -> Result<bool, TemplateError> {
        let RangeBindings {
            index_var,
            value_var,
            assign,
            line,
        } = bindings;
        let mut iterated = false;
        match value {
            Value::List(items) => {
                for (index, item) in items.iter().enumerate() {
                    self.tick()?;
                    if let Some(name) = index_var {
                        env.bind(name, Value::Int(index as i64), assign, line)?;
                    }
                    if let Some(name) = value_var {
                        env.bind(name, item.clone(), assign, line)?;
                    }
                    body.exec(self, item, env)?;
                    iterated = true;
                }
            }
            Value::Map(map) => {
                for (key, item) in map {
                    self.tick()?;
                    if let Some(name) = index_var {
                        env.bind(name, Value::Str(key.clone()), assign, line)?;
                    }
                    if let Some(name) = value_var {
                        env.bind(name, item.clone(), assign, line)?;
                    }
                    body.exec(self, item, env)?;
                    iterated = true;
                }
            }
            Value::Int(count) => {
                if index_var.is_some() && value_var.is_some() {
                    return Err(TemplateError::render(
                        line,
                        format!("can't use {count} to iterate over more than one variable"),
                    ));
                }
                for index in 0..(*count).max(0) {
                    self.tick()?;
                    if let Some(name) = index_var {
                        env.bind(name, Value::Int(index), assign, line)?;
                    }
                    if let Some(name) = value_var {
                        env.bind(name, Value::Int(index), assign, line)?;
                    }
                    body.exec(self, &Value::Int(index), env)?;
                    iterated = true;
                }
            }
            Value::Null => {}
            other => {
                return Err(TemplateError::render(
                    line,
                    format!("range can't iterate over {}", other.type_name()),
                ));
            }
        }
        Ok(iterated)
    }

    fn eval_pipeline(
        &mut self,
        pipe: &Pipeline,
        dot: &Value,
        env: &Env,
    ) -> Result<Value, TemplateError> {
        let mut previous: Option<Value> = None;
        for command in &pipe.commands {
            self.tick()?;
            let value = match command {
                Command::Func { name, args, line } => {
                    let mut values =
                        Vec::with_capacity(args.len() + usize::from(previous.is_some()));
                    for argument in args {
                        values.push(self.eval_expr(argument, dot, env)?);
                    }
                    if let Some(previous) = &previous {
                        values.push(previous.clone());
                    }
                    self.call_function(name, &values, *line)?
                }
                Command::Expr(expr) => {
                    if previous.is_some() {
                        return Err(TemplateError::render(
                            pipe.line,
                            "pipeline stage is not a function",
                        ));
                    }
                    if matches!(expr, Expr::Literal(Value::Null)) {
                        return Err(TemplateError::render(pipe.line, "nil is not a command"));
                    }
                    self.eval_expr(expr, dot, env)?
                }
            };
            previous = Some(value);
        }
        previous.ok_or_else(|| TemplateError::render(pipe.line, "empty pipeline"))
    }

    fn eval_expr(&mut self, expr: &Expr, dot: &Value, env: &Env) -> Result<Value, TemplateError> {
        self.tick()?;
        match expr {
            Expr::Dot => Ok(dot.clone()),
            Expr::Literal(value) => Ok(value.clone()),
            Expr::Variable { name, line } => env
                .lookup(name)
                .ok_or_else(|| TemplateError::render(*line, format!("undefined variable {name}"))),
            Expr::Field { base, names, line } => {
                let mut value = self.eval_expr(base, dot, env)?;
                for name in names {
                    value = lookup_field(&value, name, *line, self.inner.kind)?;
                }
                Ok(value)
            }
            Expr::Paren { pipe, .. } => self.eval_pipeline(pipe, dot, env),
            Expr::Func { name, args, line } => {
                let mut values = Vec::with_capacity(args.len());
                for argument in args {
                    values.push(self.eval_expr(argument, dot, env)?);
                }
                self.call_function(name, &values, *line)
            }
        }
    }

    fn call_function(
        &self,
        name: &str,
        args: &[Value],
        line: usize,
    ) -> Result<Value, TemplateError> {
        // The escape pass rewrites `{{esc arg1 ... argN}}` to
        // `{{_eval_args_ arg1 ... argN}}` so a trailing predefined escaper can
        // merge like Go's `ensurePipelineContains` (`evalArgs` semantics).
        // Only an escaped Html tree contains it: Text kind must keep reporting
        // a user-written `_eval_args_` as an undefined function, because
        // `text/template` has no such function (Text bytes stay unchanged).
        if name == EVAL_ARGS_NAME && self.inner.kind == TemplateKind::Html {
            return Ok(eval_args(args));
        }
        if name == "call" && !self.inner.funcs.contains_key("call") {
            return self.call_dynamic(args, line);
        }
        let Some(function) = self.inner.funcs.get(name) else {
            return Err(TemplateError::UnknownFunction {
                line,
                name: name.to_owned(),
            });
        };
        match function(args) {
            Ok(value) => Ok(value),
            Err(TemplateError::Message(message)) => Err(TemplateError::render(line, message)),
            Err(error) => Err(error),
        }
    }

    fn call_dynamic(&self, args: &[Value], line: usize) -> Result<Value, TemplateError> {
        let Some(first) = args.first() else {
            return Err(TemplateError::render(
                line,
                "call: missing function name argument",
            ));
        };
        let name = match first {
            Value::Str(name) | Value::Html(name) => name.clone(),
            other => {
                return Err(TemplateError::render(
                    line,
                    format!(
                        "call: first argument must be a function name string, got {}",
                        other.type_name()
                    ),
                ));
            }
        };
        self.call_function(&name, &args[1..], line)
    }
}

/// A body node list the range executor can run.
///
/// Only two implementors exist: the text/template tree and the escaped tree.
trait NodeList {
    fn exec(
        &self,
        execution: &mut Execution<'_>,
        dot: &Value,
        env: &mut Env,
    ) -> Result<(), TemplateError>;
}

impl NodeList for [Node] {
    fn exec(
        &self,
        execution: &mut Execution<'_>,
        dot: &Value,
        env: &mut Env,
    ) -> Result<(), TemplateError> {
        execution.exec_nodes(self, dot, env)
    }
}

impl NodeList for [ENode] {
    fn exec(
        &self,
        execution: &mut Execution<'_>,
        dot: &Value,
        env: &mut Env,
    ) -> Result<(), TemplateError> {
        execution.exec_escaped_nodes(self, dot, env)
    }
}

fn lookup_field(
    value: &Value,
    name: &str,
    line: usize,
    kind: TemplateKind,
) -> Result<Value, TemplateError> {
    match value {
        Value::Map(map) => match map.get(name) {
            Some(value) => Ok(value.clone()),
            // Go's `text/template` `missingkey=default` yields an untyped nil,
            // which `html/template`'s `stringify` drops, so an Html template
            // prints `""` (RFC 0005 §3.6, corpus row text/action-missing-key).
            // The Text kind keeps this crate's documented `MissingKey` error.
            None if kind == TemplateKind::Html => Ok(Value::Null),
            None => Err(TemplateError::MissingKey {
                line,
                key: name.to_owned(),
            }),
        },
        Value::Null => Err(TemplateError::render(
            line,
            format!("nil pointer evaluating field {name}"),
        )),
        other => Err(TemplateError::render(
            line,
            format!("can't evaluate field {name} in type {}", other.type_name()),
        )),
    }
}

struct Env {
    root: Value,
    scopes: Vec<BTreeMap<String, Value>>,
}

impl Env {
    fn new(root: Value) -> Self {
        Self {
            root,
            scopes: vec![BTreeMap::new()],
        }
    }

    fn push_scope(&mut self) {
        self.scopes.push(BTreeMap::new());
    }

    fn pop_scope(&mut self) {
        if self.scopes.len() > 1 {
            self.scopes.pop();
        }
    }

    fn lookup(&self, name: &str) -> Option<Value> {
        if name == "$" {
            return Some(self.root.clone());
        }
        for scope in self.scopes.iter().rev() {
            if let Some(value) = scope.get(name) {
                return Some(value.clone());
            }
        }
        None
    }

    fn bind(
        &mut self,
        name: &str,
        value: Value,
        assign: bool,
        line: usize,
    ) -> Result<(), TemplateError> {
        if assign {
            for scope in self.scopes.iter_mut().rev() {
                if scope.contains_key(name) {
                    scope.insert(name.to_owned(), value);
                    return Ok(());
                }
            }
            return Err(TemplateError::render(
                line,
                format!("assignment to undefined variable {name}"),
            ));
        }
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name.to_owned(), value);
        }
        Ok(())
    }
}
