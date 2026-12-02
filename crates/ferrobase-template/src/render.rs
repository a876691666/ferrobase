//! Template execution.

use std::borrow::Cow;
use std::collections::BTreeMap;

use crate::ast::{Command, Expr, Node, Parsed, Pipeline};
use crate::error::TemplateError;
use crate::escapers::{ContentType, attr_type};
use crate::func::FuncMap;
use crate::registry::TemplateKind;
use crate::value::{Value, escape_html, escape_html_attr, escape_js, format_float_go};
use crate::{MAX_OUTPUT_BYTES, MAX_RENDER_STEPS, MAX_TEMPLATE_DEPTH};

/// Everything a renderer owns.
pub(crate) struct RendererInner {
    pub program: Parsed,
    /// The load-time escape plan for [`TemplateKind::Html`]; `None` for text
    /// templates and for HTML templates whose escape pass failed (the error is
    /// stored in `deferred`).
    #[allow(dead_code)] // P3W phase A plumbs the plan; phase B executes it.
    pub escaped: Option<crate::escape::Escaped>,
    pub funcs: FuncMap,
    pub kind: TemplateKind,
    pub deferred: Option<TemplateError>,
    pub source_key: String,
}

/// Executes a parsed template.
pub(crate) fn render(inner: &RendererInner, data: &Value) -> Result<String, TemplateError> {
    if let Some(error) = &inner.deferred {
        return Err(error.clone());
    }
    let mut execution = Execution {
        inner,
        output: String::new(),
        steps: 0,
        template_depth: 0,
        html: (inner.kind == TemplateKind::Html).then(|| HtmlState {
            track_url_part: true,
            ..HtmlState::default()
        }),
    };
    let mut env = Env::new(data.clone());
    execution.exec_nodes(&inner.program.root, data, &mut env)?;
    Ok(execution.output)
}

struct Execution<'a> {
    inner: &'a RendererInner,
    output: String,
    steps: u64,
    template_depth: usize,
    /// Context for [`TemplateKind::Html`]; `None` for text templates.
    html: Option<HtmlState>,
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

    fn exec_nodes(
        &mut self,
        nodes: &[Node],
        dot: &Value,
        env: &mut Env,
    ) -> Result<(), TemplateError> {
        for node in nodes {
            self.tick()?;
            match node {
                Node::Text { text, .. } => match &mut self.html {
                    Some(state) => {
                        let emitted = state.observe_literal(text);
                        self.write(&emitted)?;
                    }
                    None => self.write(text)?,
                },
                Node::Action { pipe, line } => {
                    // The preceding text node ends here, so this is the action
                    // boundary Go's `tURL` and `tMetaContent` see.
                    if let Some(state) = &mut self.html {
                        state.commit_url_part();
                        state.commit_meta_chunk();
                    }
                    let value = self.eval_pipeline(pipe, dot, env)?;
                    if let Some(decl) = &pipe.decl {
                        env.bind(&decl.name, value, decl.assign, *line)?;
                    } else {
                        // Go's `stringify` skips untyped nil arguments, so a
                        // `null`/missing action value prints as `""` in every
                        // HTML context (text/template keeps `<no value>`).
                        let text = match &self.html {
                            Some(_) => crate::escapers::stringify(&value).0,
                            None => value.to_output_string(),
                        };
                        let emitted = match &self.html {
                            Some(state) => html_action_text(state, &text, &value),
                            None => text,
                        };
                        self.write(&emitted)?;
                        if let Some(state) = &mut self.html {
                            state.observe_action_output(&emitted);
                        }
                    }
                }
                Node::If {
                    cond,
                    then_body,
                    else_body,
                    line,
                } => {
                    if let Some(state) = &mut self.html {
                        state.note_text_boundary();
                    }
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
                    if let Some(state) = &mut self.html {
                        state.note_text_boundary();
                    }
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
                    if let Some(state) = &mut self.html {
                        state.note_text_boundary();
                    }
                    env.push_scope();
                    let value = self.eval_pipeline(pipe, dot, env)?;
                    if let Some(decl) = &pipe.decl {
                        env.bind(&decl.name, value.clone(), decl.assign, *line)?;
                    }
                    let mut iterated = false;
                    let result = match &value {
                        Value::List(items) => {
                            for (index, item) in items.iter().enumerate() {
                                self.tick()?;
                                if let Some(name) = index_var {
                                    env.bind(name, Value::Int(index as i64), *assign, *line)?;
                                }
                                if let Some(name) = value_var {
                                    env.bind(name, item.clone(), *assign, *line)?;
                                }
                                self.exec_nodes(body, item, env)?;
                                iterated = true;
                            }
                            Ok(())
                        }
                        Value::Map(map) => {
                            for (key, item) in map {
                                self.tick()?;
                                if let Some(name) = index_var {
                                    env.bind(name, Value::Str(key.clone()), *assign, *line)?;
                                }
                                if let Some(name) = value_var {
                                    env.bind(name, item.clone(), *assign, *line)?;
                                }
                                self.exec_nodes(body, item, env)?;
                                iterated = true;
                            }
                            Ok(())
                        }
                        Value::Int(count) => {
                            if index_var.is_some() && value_var.is_some() {
                                return Err(TemplateError::render(
                                    *line,
                                    format!(
                                        "can't use {count} to iterate over more than one variable"
                                    ),
                                ));
                            }
                            for index in 0..(*count).max(0) {
                                self.tick()?;
                                if let Some(name) = index_var {
                                    env.bind(name, Value::Int(index), *assign, *line)?;
                                }
                                if let Some(name) = value_var {
                                    env.bind(name, Value::Int(index), *assign, *line)?;
                                }
                                self.exec_nodes(body, &Value::Int(index), env)?;
                                iterated = true;
                            }
                            Ok(())
                        }
                        Value::Null => Ok(()),
                        other => Err(TemplateError::render(
                            *line,
                            format!("range can't iterate over {}", other.type_name()),
                        )),
                    };
                    if result.is_ok()
                        && !iterated
                        && let Err(error) = self.exec_nodes(else_body, dot, env)
                    {
                        env.pop_scope();
                        return Err(error);
                    }
                    env.pop_scope();
                    if let Some(state) = &mut self.html {
                        state.note_text_boundary();
                    }
                    result?;
                }
                Node::With {
                    pipe,
                    body,
                    else_body,
                    line,
                } => {
                    if let Some(state) = &mut self.html {
                        state.note_text_boundary();
                    }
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
                    if let Some(state) = &mut self.html {
                        state.note_text_boundary();
                    }
                    result?;
                }
                Node::Template { name, arg, line: _ } => {
                    if let Some(state) = &mut self.html {
                        state.note_text_boundary();
                    }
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
                    if let Some(state) = &mut self.html {
                        state.note_text_boundary();
                    }
                    result?;
                }
            }
        }
        Ok(())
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
                    value = lookup_field(&value, name, *line)?;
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

fn lookup_field(value: &Value, name: &str, line: usize) -> Result<Value, TemplateError> {
    match value {
        Value::Map(map) => map
            .get(name)
            .cloned()
            .ok_or_else(|| TemplateError::MissingKey {
                line,
                key: name.to_owned(),
            }),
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum HtmlMode {
    #[default]
    Text,
    Tag,
    AttrValue,
    Script,
    Style,
    Comment,
    /// Body of an RCDATA element (`<title>` or `<textarea>`): literal text is
    /// text, not markup, except for the matching end tag.
    RcData,
}

/// Position inside a `<meta content>` attribute value, mirroring Go's
/// `stateMetaContent` and `stateMetaContentURL`.
///
/// Go recognizes a case-insensitive `url`, optional HTML whitespace and `=`
/// in the literal attribute text and treats the value after it as a URL until
/// the next `;`. Every other position in the attribute is ordinary text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum MetaPhase {
    /// Not inside a `<meta content>` attribute value.
    #[default]
    NotContent,
    /// Inside the attribute value but outside a `url=` part.
    Content,
    /// Inside the URL part of a `url=` pair.
    Url,
}

/// Position within a CSS `url(...)` value.
///
/// This is deliberately not a CSS tokenizer: it recognizes the literal,
/// case-insensitive `url(` function name and keeps just enough state to follow
/// Go's `stateCSSDqURL`/`stateCSSSqURL`/`stateCSSURL` states. Comments,
/// backslash escapes and whitespace between `url` and `(` are ignored. The
/// only goal is choosing the right URL escaper for action values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum CssUrlPhase {
    #[default]
    Idle,
    /// Matched a `u`, `ur` or `url` prefix, waiting for the rest of `url(`.
    ScanU,
    ScanUr,
    ScanUrl,
    /// Saw `url(`; skipping CSS whitespace before the value.
    Start,
    /// Unquoted value, which ends at CSS whitespace or `)`.
    Unquoted,
    /// Quoted value; holds the quote character.
    Quoted(char),
}

/// Result of feeding one character to [`CssUrlState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CssUrlChar {
    /// Not part of a `url(...)` value.
    Outside,
    /// Content of the `url(...)` value.
    Content,
    /// Ended the `url(...)` value: a closing quote, `)`, or (for an unquoted
    /// value) CSS whitespace.
    Ended,
}

/// Minimal tracker for CSS `url(...)` values across literal text and actions.
#[derive(Debug, Default)]
struct CssUrlState {
    phase: CssUrlPhase,
    previous: Option<char>,
    /// A `\` escape is in progress inside the value.
    escaped: bool,
}

impl CssUrlState {
    fn push(&mut self, ch: char) -> CssUrlChar {
        use CssUrlPhase::{Idle, Quoted, ScanU, ScanUr, ScanUrl, Start, Unquoted};
        let (phase, outcome) = match self.phase {
            Idle => (Self::start(self.previous, ch), CssUrlChar::Outside),
            ScanU => (
                if ch.eq_ignore_ascii_case(&'r') {
                    ScanUr
                } else {
                    Self::start(self.previous, ch)
                },
                CssUrlChar::Outside,
            ),
            ScanUr => (
                if ch.eq_ignore_ascii_case(&'l') {
                    ScanUrl
                } else {
                    Self::start(self.previous, ch)
                },
                CssUrlChar::Outside,
            ),
            ScanUrl => (
                if ch == '(' {
                    Start
                } else {
                    Self::start(self.previous, ch)
                },
                CssUrlChar::Outside,
            ),
            // Go trims CSS whitespace between `url(` and the value; a quote
            // directly after it starts a quoted URL, anything else an
            // unquoted one.
            Start => {
                if is_css_space(ch) {
                    (Start, CssUrlChar::Outside)
                } else if ch == '"' || ch == '\'' {
                    self.escaped = false;
                    (Quoted(ch), CssUrlChar::Outside)
                } else {
                    self.escaped = false;
                    (Unquoted, CssUrlChar::Content)
                }
            }
            Unquoted => {
                if self.escaped {
                    self.escaped = false;
                    (Unquoted, CssUrlChar::Content)
                } else if ch == '\\' {
                    self.escaped = true;
                    (Unquoted, CssUrlChar::Content)
                } else if ch == ')' || is_css_space(ch) {
                    (Idle, CssUrlChar::Ended)
                } else {
                    (Unquoted, CssUrlChar::Content)
                }
            }
            Quoted(quote) => {
                if self.escaped {
                    self.escaped = false;
                    (Quoted(quote), CssUrlChar::Content)
                } else if ch == '\\' {
                    self.escaped = true;
                    (Quoted(quote), CssUrlChar::Content)
                } else if ch == quote {
                    (Idle, CssUrlChar::Ended)
                } else {
                    (Quoted(quote), CssUrlChar::Content)
                }
            }
        };
        self.phase = phase;
        self.previous = Some(ch);
        outcome
    }

    /// Starts a fresh `url(` match, but only on a CSS identifier boundary so
    /// that e.g. `myurl(` is not mistaken for the `url` function.
    fn start(previous: Option<char>, ch: char) -> CssUrlPhase {
        let boundary = previous.is_none_or(|prev| !is_css_ident_char(prev));
        if boundary && ch.eq_ignore_ascii_case(&'u') {
            CssUrlPhase::ScanU
        } else {
            CssUrlPhase::Idle
        }
    }

    fn active(&self) -> bool {
        matches!(
            self.phase,
            CssUrlPhase::Start | CssUrlPhase::Unquoted | CssUrlPhase::Quoted(_)
        )
    }
}

/// Which part of a URL an action value lands in, mirroring Go's `urlPart`.
///
/// Go applies the URL filter and normalizer at the start of a URL, only the
/// normalizer in the scheme/authority/path part, and the query/fragment escaper
/// after `?` or `#`. [`UrlPart::None`] means "start of the URL".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum UrlPart {
    #[default]
    None,
    PreQuery,
    QueryOrFrag,
}

/// URL-part evidence from the literal text since the last action boundary.
///
/// Go updates `urlPart` only from text that reaches an action boundary (or the
/// end of a text node): a URL that closes earlier in the same text node does
/// not update it. Keeping the evidence separate from the committed [`UrlPart`]
/// reproduces that behavior: it is committed right before an action is
/// rendered and dropped when the URL closes first. Action output is never
/// scanned, so a value that happens to contain `?` or `#` cannot change the
/// part a later action sees.
#[derive(Debug, Default)]
struct UrlPartChunk {
    non_space: bool,
    query_or_frag: bool,
}

impl UrlPartChunk {
    fn push(&mut self, ch: char) {
        if matches!(ch, '?' | '#') {
            self.query_or_frag = true;
        } else if !is_css_space(ch) {
            self.non_space = true;
        }
    }

    fn commit(&mut self, part: &mut UrlPart) {
        if self.query_or_frag {
            *part = UrlPart::QueryOrFrag;
        } else if self.non_space && *part == UrlPart::None {
            *part = UrlPart::PreQuery;
        }
        self.clear();
    }

    fn clear(&mut self) {
        self.non_space = false;
        self.query_or_frag = false;
    }
}

/// Minimal CSS lexical context outside `url(...)`.
///
/// It distinguishes a bare CSS value from a `"`/`'` string and a `/* ... */`
/// comment, because Go's `html/template` uses `cssValueFilter` for bare values
/// and `cssEscaper` (plus the URL filter) inside strings. This is still not a
/// CSS parser: it only tracks the delimiters needed to choose an escaper, and
/// `url(...)` itself is delegated to [`CssUrlState`].
#[derive(Debug, Default)]
struct CssState {
    url: CssUrlState,
    /// Quote character of the CSS string the cursor is in, if any.
    string_quote: Option<char>,
    /// True inside a `/* ... */` comment.
    comment: bool,
    /// Previous character, used to recognize the `/*` comment opener.
    previous: Option<char>,
    /// Previous character was a backslash escape outside a string.
    escaped: bool,
}

impl CssState {
    /// Feeds one CSS character and reports whether it was content of a
    /// `url(...)` value or ended one.
    fn push(&mut self, ch: char) -> CssUrlChar {
        if self.url.active() {
            // Inside `url(...)`: its own quote tracking covers `url("...")`,
            // so quotes there are not CSS strings.
            let outcome = self.url.push(ch);
            self.previous = Some(ch);
            return outcome;
        }
        if self.comment {
            if self.previous == Some('*') && ch == '/' {
                self.comment = false;
                // Do not let the closing `/` start a new `/*` with the next
                // character (for example `/*c*/*`).
                self.previous = None;
            } else {
                self.previous = Some(ch);
            }
            return CssUrlChar::Outside;
        }
        if let Some(quote) = self.string_quote {
            if self.escaped {
                self.escaped = false;
            } else if ch == '\\' {
                self.escaped = true;
            } else if ch == quote {
                self.string_quote = None;
            }
            self.previous = Some(ch);
            return CssUrlChar::Outside;
        }
        if self.escaped {
            self.escaped = false;
            self.url = CssUrlState::default();
            self.previous = Some(ch);
            return CssUrlChar::Outside;
        }
        if ch == '\\' {
            self.escaped = true;
            self.url = CssUrlState::default();
            self.previous = Some(ch);
            return CssUrlChar::Outside;
        }
        if self.previous == Some('/') && ch == '*' {
            self.comment = true;
            self.url = CssUrlState::default();
            self.previous = Some(ch);
            return CssUrlChar::Outside;
        }
        if ch == '"' || ch == '\'' {
            self.string_quote = Some(ch);
            self.url = CssUrlState::default();
            self.previous = Some(ch);
            return CssUrlChar::Outside;
        }
        let outcome = self.url.push(ch);
        self.previous = Some(ch);
        outcome
    }

    fn in_url(&self) -> bool {
        self.url.active()
    }

    fn in_string(&self) -> bool {
        self.string_quote.is_some()
    }
}

fn is_css_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_')
}

/// CSS whitespace per CSS Syntax `wc` (`\t`, `\n`, `\f`, `\r`, space).
fn is_css_space(ch: char) -> bool {
    matches!(ch, '\t' | '\n' | '\u{c}' | '\r' | ' ')
}

/// JavaScript lexical context at an action position.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum JsMode {
    /// Expression position, outside every literal, comment and regexp.
    #[default]
    Value,
    /// Inside a `'...'` or `"..."` string literal; holds the quote character.
    Quoted(char),
    /// Inside a `` `...` `` template literal (but not its `${...}` pieces).
    TemplateLiteral,
    /// Inside a `// ...` line comment. ECMAScript's HTML-like comments
    /// (`<!--` and `-->`) and `#!` hashbangs share this state because Go's
    /// `tLineCmt` treats all of them the same: the comment ends at the next
    /// line terminator, which is not part of the comment.
    LineComment,
    /// Inside a `/* ... */` block comment.
    BlockComment,
    /// Inside a `/.../` regular expression literal.
    Regexp,
}

impl JsMode {
    /// True inside any JavaScript comment, where Go's `commentEscaper` drops
    /// an action's output.
    fn is_comment(self) -> bool {
        matches!(self, Self::LineComment | Self::BlockComment)
    }

    /// True inside a JS string, template literal or regexp, where Go's
    /// `escapeText` defangs `<!--`.
    fn is_literal(self) -> bool {
        matches!(self, Self::Quoted(_) | Self::TemplateLiteral | Self::Regexp)
    }
}

/// Minimal JavaScript context tracker.
///
/// It follows only the lexical states that change how an interpolated value
/// must be escaped — expression position, `'`/`"` strings, template literals
/// (including their `${...}` interpolations), `//`, `/* */`, `<!--`, `-->` and
/// `#!` comments, and `/.../` regexp literals — plus a one-token lookbehind
/// that decides whether a `/` starts a regexp literal or is a division
/// operator.
///
/// Limits, by design:
/// - This is not a JavaScript parser. Regexp-vs-division is a heuristic: a `/`
///   after an identifier, number, string, `)` or `]` is treated as division,
///   so a regexp literal written in one of those positions (for example
///   `if (ok) /re/.test(x)`) is not recognized as a regexp and an action inside
///   it is escaped for value position instead. A `/` after `}`, an operator,
///   `(`, `[`, `{`, `,`, `;`, `:` or a keyword such as `return` starts a
///   regexp, which covers the usual `var re = /<action>/` shape.
/// - Value position is JSON-encoded like Go's `jsValEscaper`: strings are
///   quoted and escaped, numbers/bools/`null` and nested lists/maps become JSON
///   values, so a value cannot add statements or close the script element.
///   Floats are emitted as JS numeric literals, whose formatting can differ
///   from Go's `encoding/json` for very large or small magnitudes.
/// - Top-level [`Value::Html`] is still emitted verbatim in every context (the
///   documented "already safe" contract); a nested `Html` inside a list or map
///   in value position is JSON-encoded as a string.
/// - Go's `html/template` rejects some of these contexts; here the action is
///   neutralized instead. In `//`-style comments the action output is dropped
///   like Go's `commentEscaper`, an unterminated literal cannot break out
///   because its quotes are escaped, and `/* */` comments escape `*` and `/`.
///   Outside an action, [`HtmlState::advance_script`] removes JS comments and
///   defangs `<!--`; `<script`/`</script` defanging in literals and
///   end-of-template context validation remain on the load-time P3 pass.
/// - Character references in event-handler attributes (for example `&#10;`)
///   are not decoded before tracking, so the tracked state can differ from what
///   the browser runs. Template literals and their `${...}` interpolations are
///   tracked (including one nested inside another), but the tracker models only
///   the lexical states above, not JavaScript grammar.
#[derive(Debug, Default)]
struct JsState {
    mode: JsMode,
    /// A `\` escape is in progress in the current literal or value context.
    escaped: bool,
    /// Whether the previous significant token ended an operand, i.e. a `/`
    /// here divides rather than starting a regexp literal.
    operand: bool,
    /// The identifier/number token currently being read in value position.
    word: String,
    /// Saw a `$` inside a template literal (possible `${` interpolation).
    template_dollar: bool,
    /// Saw a `[` inside a regexp (a `/` there does not close the literal).
    regexp_class: bool,
    /// Saw a `*` inside a block comment (possible `*/` close).
    block_star: bool,
    /// A `/` was just read in value position and the next character decides
    /// whether it opened a comment; the mode is already set as if it were a
    /// regexp (when an operand was expected) or a division operator.
    slash_pending: bool,
    /// Brace depth of every open `${...}` interpolation.
    interpolations: Vec<usize>,
    /// Progress toward an ECMAScript HTML-like comment opener `<!--`
    /// (0 none, 1 `<`, 2 `<!`, 3 `<!-`) in expression position.
    html_open: u8,
    /// Progress toward the HTML-like comment opener `-->` (0 none, 1 `-`,
    /// 2 `--`) in expression position.
    html_close: u8,
    /// Saw a `#` that may start a `#!` hashbang line comment.
    hashbang: bool,
    /// Scanning escaped action output: it may update literal/expression
    /// state, but it must not open a JS comment. Go never scans action output,
    /// and treating an emitted `<!--` or `//` as template source would delete
    /// the text that follows the action.
    scanning_action: bool,
}

impl JsState {
    /// Forgets a partial `<!--`/`-->`/`#!` opener. Go scans each text node
    /// independently, so an opener cannot span a text-node boundary.
    fn reset_comment_progress(&mut self) {
        self.html_open = 0;
        self.html_close = 0;
        self.hashbang = false;
    }

    /// Forgets scan state that Go's `tJS` only keeps within one transition:
    /// a partial comment opener and a pending slash are decided inside the
    /// text node they appear in, never across two text nodes.
    fn reset_text_boundary(&mut self) {
        self.reset_comment_progress();
        self.slash_pending = false;
    }

    /// Consumes one character of a possible ECMAScript HTML-like comment
    /// opener (`<!--`, `-->`) or `#!` hashbang, switching to
    /// [`JsMode::LineComment`] when it completes.
    ///
    /// Go's `tJS` consumes these tokens in expression position and `tLineCmt`
    /// then ends them at the next line terminator, so all three behave exactly
    /// like `//` line comments. Returns whether `ch` belonged to an opener.
    fn advance_comment_opener(&mut self, ch: char) -> bool {
        match ch {
            '<' => {
                self.html_open = 1;
                self.html_close = 0;
                self.hashbang = false;
            }
            '!' if self.html_open == 1 => self.html_open = 2,
            '!' if self.hashbang => {
                self.reset_comment_progress();
                self.mode = JsMode::LineComment;
            }
            '-' if self.html_open == 2 => {
                self.html_open = 3;
                self.html_close = 0;
            }
            '-' if self.html_open == 3 => {
                // `<!--`
                self.reset_comment_progress();
                self.mode = JsMode::LineComment;
            }
            '-' if self.html_close == 1 => {
                self.html_open = 0;
                self.html_close = 2;
            }
            '-' if self.html_close == 2 => {
                // A longer dash run still ends in the last two dashes, which
                // can open `-->` (Go rescans `--->` from the second dash).
                self.html_open = 0;
            }
            '-' => {
                self.html_open = 0;
                self.html_close = 1;
                self.hashbang = false;
            }
            '>' if self.html_close == 2 => {
                // `-->`
                self.reset_comment_progress();
                self.mode = JsMode::LineComment;
            }
            '#' => {
                self.reset_comment_progress();
                self.hashbang = true;
            }
            _ => return false,
        }
        self.operand = false;
        true
    }

    fn advance(&mut self, ch: char) {
        if self.slash_pending {
            self.slash_pending = false;
            if ch == '/' {
                if !self.scanning_action {
                    self.mode = JsMode::LineComment;
                }
                self.operand = false;
                return;
            }
            if ch == '*' {
                if !self.scanning_action {
                    self.mode = JsMode::BlockComment;
                    self.block_star = false;
                }
                self.operand = false;
                return;
            }
            // The slash was a division operator or the regexp opener; the mode
            // already reflects that, so process this character in it.
        }
        match self.mode {
            JsMode::Value => self.advance_value(ch),
            JsMode::Quoted(quote) => {
                if self.escaped {
                    self.escaped = false;
                } else if ch == '\\' {
                    self.escaped = true;
                } else if ch == quote {
                    self.mode = JsMode::Value;
                    self.operand = true;
                }
            }
            JsMode::TemplateLiteral => self.advance_template(ch),
            JsMode::LineComment => {
                if matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
                    self.mode = JsMode::Value;
                    self.operand = false;
                }
            }
            JsMode::BlockComment => {
                if ch == '*' {
                    self.block_star = true;
                } else if ch == '/' && self.block_star {
                    self.mode = JsMode::Value;
                    self.operand = false;
                    self.block_star = false;
                } else {
                    self.block_star = false;
                }
            }
            JsMode::Regexp => {
                if self.escaped {
                    self.escaped = false;
                } else if ch == '\\' {
                    self.escaped = true;
                } else if ch == '[' {
                    self.regexp_class = true;
                } else if ch == ']' {
                    self.regexp_class = false;
                } else if ch == '/' && !self.regexp_class {
                    self.mode = JsMode::Value;
                    self.operand = true;
                }
            }
        }
    }

    fn advance_value(&mut self, ch: char) {
        if self.escaped {
            self.escaped = false;
            return;
        }
        if is_js_word_char(ch) {
            self.word.push(ch);
            self.reset_comment_progress();
            return;
        }
        self.finish_word();
        if ch == '\\' {
            self.escaped = true;
            self.reset_comment_progress();
            return;
        }
        if !self.scanning_action && self.advance_comment_opener(ch) {
            return;
        }
        self.reset_comment_progress();
        match ch {
            '\'' | '"' => self.mode = JsMode::Quoted(ch),
            '`' => {
                self.mode = JsMode::TemplateLiteral;
                self.template_dollar = false;
                self.word.clear();
            }
            '/' => {
                self.slash_pending = true;
                if self.operand {
                    // Division operator: an operand comes next.
                    self.operand = false;
                } else {
                    self.mode = JsMode::Regexp;
                    self.regexp_class = false;
                    self.escaped = false;
                }
            }
            '{' => {
                if let Some(depth) = self.interpolations.last_mut() {
                    *depth += 1;
                }
                self.operand = false;
            }
            ')' | ']' => self.operand = true,
            '}' => match self.interpolations.last_mut() {
                Some(depth) if *depth == 0 => {
                    self.interpolations.pop();
                    self.mode = JsMode::TemplateLiteral;
                    self.template_dollar = false;
                }
                Some(depth) => *depth -= 1,
                // Like Go's `nextJSCtx`, a `}` may precede a regexp so that
                // `function () { ... } /re/.test(x)` is handled.
                None => self.operand = false,
            },
            _ if ch.is_whitespace() => {}
            _ => self.operand = false,
        }
    }

    fn advance_template(&mut self, ch: char) {
        if self.escaped {
            self.escaped = false;
            return;
        }
        match ch {
            '\\' => self.escaped = true,
            '`' => {
                self.mode = JsMode::Value;
                self.operand = true;
                self.template_dollar = false;
            }
            '$' => self.template_dollar = true,
            '{' if self.template_dollar => {
                self.template_dollar = false;
                self.interpolations.push(0);
                self.mode = JsMode::Value;
                self.operand = false;
                self.word.clear();
            }
            _ => self.template_dollar = false,
        }
    }

    fn finish_word(&mut self) {
        if self.word.is_empty() {
            return;
        }
        // Keywords that are followed by an operand: a `/` after them starts a
        // regexp. Every other identifier ends an operand. This is Go's
        // `regexpPrecederKeywords` plus `of`/`new`/`yield`/`await`.
        self.operand = !matches!(
            self.word.as_str(),
            "break"
                | "case"
                | "continue"
                | "delete"
                | "do"
                | "else"
                | "finally"
                | "in"
                | "instanceof"
                | "return"
                | "throw"
                | "try"
                | "typeof"
                | "void"
                | "of"
                | "new"
                | "yield"
                | "await"
        );
        self.word.clear();
    }
}

fn is_js_word_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '$')
}

/// The line terminators JS comments end at (Go's `tLineCmt`).
fn is_js_line_terminator(ch: char) -> bool {
    matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// The length of the line-comment opener a JS comment state was entered
/// through: `<!--`, `-->`, `//` or `#!`.
fn line_comment_opener_len(text: &str) -> Option<usize> {
    if text.ends_with("<!--") {
        Some(4)
    } else if text.ends_with("-->") {
        Some(3)
    } else if text.ends_with("//") || text.ends_with("#!") {
        Some(2)
    } else {
        None
    }
}

/// The bytes Go's `indexTagEnd` accepts after a special element's end-tag
/// name (`tagEndSeparators` in `html/template/transition.go`).
fn is_tag_end_separator(ch: char) -> bool {
    matches!(ch, '>' | ' ' | '\t' | '\n' | '\u{c}' | '/')
}

/// Reports whether a `<script type>` value keeps the body in a JavaScript
/// context, following Go 1.26.4's `isJSType` in `html/template/js.go`.
///
/// Parameters after `;` are discarded, the type is lowercased and trimmed,
/// and only the listed MIME types (plus the empty type, i.e. `<script>` or
/// `type=""`) count as JavaScript. Anything else clears the element, so the
/// body is ordinary HTML text.
fn is_js_mime_type(mime_type: &str) -> bool {
    let mime_type = mime_type
        .split_once(';')
        .map_or(mime_type, |(head, _)| head);
    let mime_type = mime_type.trim().to_ascii_lowercase();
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

/// Escapes a value for the JavaScript context [`JsMode`] describes.
///
/// All contexts start from [`escape_js`], which already escapes quotes,
/// backslashes, control characters, line/paragraph separators and the
/// HTML-sensitive characters (`<`, `>`, `&`, `=`, `"`, `'`). The
/// context-specific pass then neutralizes the delimiter that [`escape_js`]
/// leaves alone (`$`/backtick, `*`/`/`, or `/`).
fn escape_js_for(mode: JsMode, text: &str) -> String {
    let escaped = escape_js(text);
    match mode {
        // Value position is handled by [`js_value_escaper`]; this arm keeps
        // the match exhaustive for callers that only have the text.
        JsMode::Value => escaped,
        JsMode::Quoted(_) | JsMode::LineComment => escaped,
        JsMode::TemplateLiteral => escaped.replace('`', "\\u0060").replace('$', "\\u0024"),
        JsMode::BlockComment => escaped.replace('*', "\\u002A").replace('/', "\\u002F"),
        JsMode::Regexp => {
            if escaped.is_empty() {
                // Go's `jsRegexpEscaper` returns `(?:)` so an empty value
                // cannot turn `/{{.X}}/` into a `//` line comment.
                "(?:)".to_owned()
            } else {
                escaped.replace('/', "\\/")
            }
        }
    }
}

/// JSON-encodes a value for JavaScript value position, following Go's
/// `jsValEscaper`.
///
/// Strings become quoted JSON strings, numbers/bools/`null` become literals,
/// and lists/maps become JSON arrays/objects. `<`, `>`, `&`, U+2028 and U+2029
/// are escaped so the result stays safe inside a `<script>` element, and the
/// result is padded with spaces when it starts or ends with an identifier
/// character so it cannot merge with adjacent source (`42` cannot become
/// `foo42`). Unlike Go's escaper this does not quote [`Value::Html`] at the
/// top level (that stays verbatim, as documented on [`Value`]); a nested
/// `Html` value inside a list or map is encoded as a JSON string.
fn js_value_escaper(value: &Value) -> String {
    let mut out = String::new();
    encode_json(value, &mut out);
    let first = out.chars().next();
    let last = out.chars().next_back();
    if first.is_some_and(is_js_ident_part) || last.is_some_and(is_js_ident_part) {
        format!(" {out} ")
    } else {
        out
    }
}

fn is_js_ident_part(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '$' | '_')
}

fn encode_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Int(number) => out.push_str(&number.to_string()),
        Value::Float(number) if number.is_finite() => out.push_str(&format_float_go(*number)),
        // Go's `jsValEscaper` degrades non-finite floats to `null`.
        Value::Float(_) => out.push_str("null"),
        Value::Str(text) | Value::Html(text) => encode_json_string(text, out),
        Value::List(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                encode_json(item, out);
            }
            out.push(']');
        }
        Value::Map(map) => {
            out.push('{');
            for (index, (key, item)) in map.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                encode_json_string(key, out);
                out.push(':');
                encode_json(item, out);
            }
            out.push('}');
        }
    }
}

fn encode_json_string(text: &str, out: &mut String) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            other => out.push(other),
        }
    }
    out.push('"');
}

/// Minimal HTML context tracker for `html/template`-style escaping.
///
/// It recognizes text, tag names, attribute values, comments, raw
/// `<script>`/`<style>` bodies, (minimally) CSS `url(...)` values and
/// comma-separated `srcset` candidates. Inside `<script>` bodies and `on*`
/// event attributes it also tracks the JavaScript lexical context (see
/// [`JsState`]) and picks the matching escaper. It is deliberately not Go's
/// full contextual analyzer (no HTML/CSS/JS parser); it selects the appropriate
/// escaper for the current syntactic position, rejects non-navigational URL
/// schemes, normalizes and HTML-escapes URL attribute values, uses Go's
/// `cssValueFilter` for bare CSS values and `cssEscaper` inside CSS strings
/// (except inside `url(...)`, which uses the URL filter), URL-filters each
/// `srcset` candidate, and uses no-space escaping in unquoted attribute values.
/// URL attribute values and CSS `url(...)` values also track which URL part an
/// action lands in ([`UrlPart`]), so query and fragment values use Go's
/// `urlEscaper` instead of the normalizer. Actions where an attribute or tag
/// name is expected use Go's `htmlNameFilter`, and `<meta content>` values
/// track Go's `stateMetaContent`/`stateMetaContentURL` so a `url=` part is
/// URL-filtered ([`MetaPhase`]).
/// See [`JsState`] for the JavaScript limits, [`UrlPartChunk`] for the
/// URL-part tracking limits and [`MetaPhase`] for the `<meta content>` limits.
#[derive(Debug, Default)]
struct HtmlState {
    mode: HtmlMode,
    quote: Option<char>,
    tag: String,
    attr: String,
    in_tag_name: bool,
    comment_dashes: u8,
    closing: String,
    css: CssState,
    js: JsState,
    /// Committed URL part for the URL being tracked (attribute or CSS url).
    url_part: UrlPart,
    /// Evidence from literal text since the last action boundary.
    url_chunk: UrlPartChunk,
    /// False while observing action output, which must not affect the URL part.
    track_url_part: bool,
    /// Position inside a `<meta content>` attribute value.
    meta_phase: MetaPhase,
    /// Literal text of the current meta-content chunk. Go rescans each text
    /// node (the literal text up to an action) for `url=` with
    /// `tMetaContent`; buffering the chunk reproduces that boundary instead of
    /// matching `url` across an action.
    meta_chunk: String,
    /// Set after whitespace inside a tag, so the next name character starts a
    /// new attribute name while `=` still belongs to the preceding one
    /// (`<meta content = "...">`).
    attr_after_name: bool,
    /// The attribute value has started. Go's `tBeforeValue` skips whitespace
    /// between `=` and the value, and only whitespace after the value starts
    /// ends an unquoted value.
    value_started: bool,
    /// RCDATA element whose body is being scanned: `title` or `textarea`.
    rc_tag: String,
    /// Literal prefix of a possible RCDATA end tag. It is held back because a
    /// match is emitted verbatim while every other `<` is escaped.
    rc_pending: String,
    /// The current tag began with `</`, so it does not open an element: Go
    /// discards the element on an end tag (`elementNone`).
    closing_tag: bool,
    /// A literal `type` value on `<script>` was not a JavaScript MIME type, so
    /// Go treats that script body as ordinary text instead of JS.
    script_non_js: bool,
    /// True while reading the value of `type` on a `<script>` start tag.
    script_type_active: bool,
    /// Literal text of that value since the last non-text node. Go's
    /// `isJSType` check on leaving the attribute only sees this suffix, which
    /// is why a fully dynamic type stays a JS context.
    script_type_literal: String,
    /// A `<script>` block-comment segment has consumed characters. Go's
    /// `escapeText` emits one space — or one newline when the segment contains
    /// a line terminator — per text-node segment, and nothing for a segment
    /// that only holds the opening `/*`.
    js_block_seen: bool,
    /// The current block-comment segment contains a line terminator.
    js_block_line: bool,
}

impl HtmlState {
    /// Observes a literal text node and returns the bytes to emit.
    ///
    /// RCDATA bodies rewrite their text like Go's `escapeText` (`<` becomes
    /// `&lt;` except before `<!DOCTYPE`), and a `<script>` body applies the
    /// same pass's comment rules: JS comments are removed, a block comment
    /// becomes one space or newline per text-node segment, and a `<!--`
    /// inside a JS literal is defanged to `\x3C!--`. Every other tracked
    /// context emits literal text unchanged. A node that cannot contain
    /// RCDATA or JS text is returned borrowed, so ordinary templates do not
    /// copy their text.
    fn observe_literal<'text>(&mut self, text: &'text str) -> Cow<'text, str> {
        if self.mode != HtmlMode::RcData && self.mode != HtmlMode::Script && !text.contains('<') {
            self.js.reset_text_boundary();
            for ch in text.chars() {
                self.advance(ch, true);
            }
            return Cow::Borrowed(text);
        }
        let mut emitted = String::with_capacity(text.len());
        // Go scans each text node independently, so a comment opener cannot
        // span two nodes (an action between them interrupts it).
        self.js.reset_text_boundary();
        // Start of the current `<script>` body inside `emitted`; the comment
        // and `<!--` lookbehind never reaches before it.
        let mut script_start: Option<usize> = (self.mode == HtmlMode::Script).then_some(0);
        for ch in text.chars() {
            if self.mode == HtmlMode::RcData {
                self.advance_rcdata(ch, &mut emitted);
            } else if self.mode == HtmlMode::Script {
                let start = *script_start.get_or_insert(emitted.len());
                self.advance_script(ch, &mut emitted, start);
            } else {
                script_start = None;
                emitted.push(ch);
                self.advance(ch, true);
            }
        }
        self.flush_rcdata(&mut emitted);
        // A block comment left open at the end of the node still gets its
        // replacement, unless the node ended right after the opening `/*`.
        if self.mode == HtmlMode::Script
            && self.js.mode == JsMode::BlockComment
            && self.js_block_seen
        {
            emitted.push(if self.js_block_line { '\n' } else { ' ' });
        }
        self.js_block_seen = false;
        self.js_block_line = false;
        Cow::Owned(emitted)
    }

    /// Feeds one character of a `<script>` body, reproducing the parts of
    /// Go's `escapeText` that a runtime tracker can apply exactly.
    ///
    /// * `<!--`/`-->`/`//`/`#!` line comments are removed, including the
    ///   opening token, up to but not including the line terminator.
    /// * A `/* ... */` block comment is replaced by one space, or one newline
    ///   when the text-node segment contains a line terminator.
    /// * A `<!--` inside a JS string, template literal or regexp is rewritten
    ///   to `\x3C!--`, as Go's `escapeSpecialScriptTags` does.
    ///
    /// Everything this pass does not handle (`<script`/`</script` defanging,
    /// end-of-template context validation) stays on the load-time P3 pass.
    fn advance_script(&mut self, ch: char, out: &mut String, segment_start: usize) {
        let before = self.js.mode;
        self.advance(ch, true);
        let after = self.js.mode;

        if before == JsMode::LineComment {
            // `tLineCmt` stops before the line terminator, so the newline is
            // ordinary JS text and survives the comment removal.
            if is_js_line_terminator(ch) {
                out.push(ch);
            }
            return;
        }
        if before == JsMode::BlockComment {
            self.js_block_seen = true;
            self.js_block_line |= is_js_line_terminator(ch);
            if after != JsMode::BlockComment {
                out.push(if self.js_block_line { '\n' } else { ' ' });
                self.js_block_seen = false;
                self.js_block_line = false;
            }
            return;
        }

        out.push(ch);
        if after == JsMode::LineComment {
            if let Some(opener) = line_comment_opener_len(&out[segment_start..]) {
                out.truncate(out.len() - opener);
            }
            return;
        }
        if after == JsMode::BlockComment {
            if out[segment_start..].ends_with("/*") {
                out.truncate(out.len() - 2);
            }
            self.js_block_seen = false;
            self.js_block_line = false;
            return;
        }
        if after.is_literal() && out[segment_start..].ends_with("<!--") {
            out.truncate(out.len() - 4);
            out.push_str("\\x3C!--");
            // The `<` of `<!--` must not start a `</script` match.
            self.closing.clear();
        }
    }

    /// Marks a non-text node boundary (`if`/`range`/`with`/`template`).
    ///
    /// Go checks `isJSType` against the literal text after the last non-text
    /// node, so a `type` value assembled across control nodes is dynamic and
    /// conservatively stays a JS context.
    fn note_text_boundary(&mut self) {
        self.script_type_literal.clear();
    }

    /// Observes action output. Escapers already neutralize structure, so the
    /// HTML/CSS/JS context is kept in sync without letting the output change
    /// the URL part, the `<meta content>` `url=` scan or the script-type
    /// suffix (Go's analyzer never scans action output for any of them).
    fn observe_action_output(&mut self, text: &str) {
        self.script_type_literal.clear();
        // Go does not scan action output for comment openers either.
        self.js.reset_comment_progress();
        self.js.scanning_action = true;
        let previous = self.track_url_part;
        self.track_url_part = false;
        for ch in text.chars() {
            self.advance(ch, false);
        }
        self.track_url_part = previous;
        self.js.scanning_action = false;
        self.js.reset_comment_progress();
    }

    /// Feeds one character of a literal RCDATA body, escaping what Go's
    /// `escapeText` escapes.
    ///
    /// RCDATA recognises only its own case-insensitive end tag (`</title` or
    /// `</textarea`) followed by an HTML tag-end separator. A candidate end
    /// tag is buffered in [`Self::rc_pending`] because a match is emitted raw
    /// while every other `<` becomes `&lt;`; the rest of a mismatched
    /// candidate is ordinary text.
    fn advance_rcdata(&mut self, ch: char, out: &mut String) {
        if self.rc_pending.is_empty() {
            if ch == '<' {
                self.rc_pending.push(ch);
            } else {
                out.push(ch);
            }
            return;
        }
        if self.rc_pending == "<" {
            if matches!(ch, '/' | '!') {
                self.rc_pending.push(ch);
            } else {
                self.rcdata_mismatch(ch, out);
            }
            return;
        }
        if self.rc_pending.starts_with("<!") {
            // Go's `escapeText` leaves the `<` of `<!DOCTYPE` unescaped.
            const DOCTYPE: &str = "DOCTYPE";
            let matched = self.rc_pending.len() - 2;
            let expected = DOCTYPE
                .as_bytes()
                .get(matched)
                .map(|byte| char::from(*byte));
            if expected.is_some_and(|expected| ch.eq_ignore_ascii_case(&expected)) {
                self.rc_pending.push(ch);
                if self.rc_pending.len() == 2 + DOCTYPE.len() {
                    out.push_str(&self.rc_pending);
                    self.rc_pending.clear();
                }
            } else {
                self.rcdata_mismatch(ch, out);
            }
            return;
        }
        // The pending text is `</` plus a prefix of the element name.
        let matched = self.rc_pending.len() - 2;
        let expected = self
            .rc_tag
            .as_bytes()
            .get(matched)
            .map(|byte| char::from(*byte));
        if let Some(expected) = expected {
            if ch.eq_ignore_ascii_case(&expected) {
                self.rc_pending.push(ch);
            } else {
                self.rcdata_mismatch(ch, out);
            }
            return;
        }
        if is_tag_end_separator(ch) {
            // A complete end tag: its text is emitted verbatim and the tag is
            // parsed normally from here, so `>` leaves the RCDATA element.
            out.push_str(&self.rc_pending);
            self.rc_pending.clear();
            self.begin_closing_tag();
            out.push(ch);
            self.advance(ch, true);
        } else {
            self.rcdata_mismatch(ch, out);
        }
    }

    /// Handles a failed RCDATA end-tag candidate: Go escapes only its leading
    /// `<`, and the rest stays literal text.
    fn rcdata_mismatch(&mut self, ch: char, out: &mut String) {
        out.push_str("&lt;");
        out.push_str(&self.rc_pending[1..]);
        self.rc_pending.clear();
        if ch == '<' {
            self.rc_pending.push(ch);
        } else {
            out.push(ch);
        }
    }

    /// Flushes an end-of-text-node RCDATA candidate. Go cannot match an end
    /// tag split by an action or the end of a text node.
    fn flush_rcdata(&mut self, out: &mut String) {
        if self.rc_pending.is_empty() {
            return;
        }
        out.push_str("&lt;");
        out.push_str(&self.rc_pending[1..]);
        self.rc_pending.clear();
    }

    /// Enters the tag state from a complete RCDATA end tag. The tag-name
    /// characters were already emitted as literal text.
    fn begin_closing_tag(&mut self) {
        self.mode = HtmlMode::Tag;
        self.tag = std::mem::take(&mut self.rc_tag);
        self.in_tag_name = false;
        self.closing_tag = true;
        self.attr.clear();
        self.attr_after_name = false;
        self.value_started = false;
        self.quote = None;
        self.css = CssState::default();
        self.reset_js();
        self.reset_url_context();
        self.reset_meta_context();
    }

    /// Evaluates the literal `type` value when its attribute value ends. A
    /// non-JS MIME type makes Go clear the script element, so the body is
    /// ordinary text.
    fn finish_script_type(&mut self) {
        if !self.script_type_active {
            return;
        }
        self.script_type_active = false;
        if !is_js_mime_type(&self.script_type_literal) {
            self.script_non_js = true;
        }
        self.script_type_literal.clear();
    }

    /// Resets the per-tag RCDATA/script-type tracking at a new tag.
    fn reset_tag_tracking(&mut self) {
        self.rc_pending.clear();
        self.closing_tag = false;
        self.script_non_js = false;
        self.script_type_active = false;
        self.script_type_literal.clear();
    }

    /// Commits the URL-part evidence gathered since the last action, matching
    /// Go's `tURL` at an action boundary.
    fn commit_url_part(&mut self) {
        self.url_chunk.commit(&mut self.url_part);
    }

    /// Applies the buffered literal text to the `<meta content>` phase,
    /// matching Go's `tMetaContent`/`tMetaContentURL` at an action boundary.
    fn commit_meta_chunk(&mut self) {
        if self.meta_chunk.is_empty() {
            return;
        }
        let chunk = std::mem::take(&mut self.meta_chunk);
        self.apply_meta_chunk(&chunk);
    }

    fn apply_meta_chunk(&mut self, chunk: &str) {
        let mut rest = chunk;
        loop {
            match self.meta_phase {
                MetaPhase::NotContent => return,
                MetaPhase::Content => {
                    let Some(after_eq) = find_meta_url_value(rest) else {
                        return;
                    };
                    self.meta_phase = MetaPhase::Url;
                    rest = &rest[after_eq..];
                }
                MetaPhase::Url => {
                    let Some(semicolon) = rest.find(';') else {
                        return;
                    };
                    self.meta_phase = MetaPhase::Content;
                    rest = &rest[semicolon + 1..];
                }
            }
        }
    }

    /// Resets the `<meta content>` tracking at the end of an attribute value.
    fn reset_meta_context(&mut self) {
        self.meta_phase = MetaPhase::NotContent;
        self.meta_chunk.clear();
    }

    fn push_url_char(&mut self, ch: char) {
        if self.track_url_part {
            self.url_chunk.push(ch);
        }
    }

    /// Drops uncommitted URL content; the committed part is kept because Go
    /// keeps `urlPart` when a URL closes.
    fn discard_url_chunk(&mut self) {
        self.url_chunk.clear();
    }

    /// Resets the URL part at a new tag or when an attribute value ends, where
    /// Go builds a fresh context.
    fn reset_url_context(&mut self) {
        self.url_part = UrlPart::None;
        self.url_chunk.clear();
    }

    /// Resets the JavaScript tracker, including the block-comment replacement
    /// bookkeeping used by [`Self::advance_script`].
    fn reset_js(&mut self) {
        self.js = JsState::default();
        self.js_block_seen = false;
        self.js_block_line = false;
    }

    fn advance(&mut self, ch: char, literal: bool) {
        match self.mode {
            HtmlMode::Text => {
                if ch == '<' {
                    self.mode = HtmlMode::Tag;
                    self.tag.clear();
                    self.attr.clear();
                    self.in_tag_name = true;
                    self.quote = None;
                    self.attr_after_name = false;
                    self.value_started = false;
                    self.css = CssState::default();
                    self.reset_url_context();
                    self.reset_meta_context();
                    self.reset_tag_tracking();
                }
            }
            HtmlMode::Tag => self.advance_tag(ch),
            HtmlMode::AttrValue => self.advance_attr(ch, literal),
            HtmlMode::Script => {
                self.js.advance(ch);
                if self.js.mode.is_comment() {
                    // Go's `tSpecialTagEnd` ignores `</script` inside a JS
                    // comment; its text (including the tag) is removed anyway.
                    self.closing.clear();
                } else {
                    self.advance_raw(ch, HtmlMode::Script, "script");
                }
                if self.mode != HtmlMode::Script {
                    self.reset_js();
                    self.reset_url_context();
                }
            }
            HtmlMode::Style => {
                self.push_css(ch);
                self.advance_raw(ch, HtmlMode::Style, "style");
                if self.mode != HtmlMode::Style {
                    self.css = CssState::default();
                    self.reset_url_context();
                }
            }
            HtmlMode::Comment => {
                if ch == '-' {
                    self.comment_dashes = self.comment_dashes.saturating_add(1);
                } else if ch == '>' && self.comment_dashes >= 2 {
                    self.mode = HtmlMode::Text;
                    self.comment_dashes = 0;
                } else {
                    self.comment_dashes = 0;
                }
            }
            // Literal RCDATA text is handled by [`Self::observe_literal`].
            // Action output is already escaped, so it cannot end the element
            // and does not change the RCDATA state (Go does not rescan it).
            HtmlMode::RcData => {}
        }
    }

    fn advance_tag(&mut self, ch: char) {
        if self.in_tag_name {
            if ch == '!' && self.tag.is_empty() {
                self.mode = HtmlMode::Comment;
                self.comment_dashes = 0;
                self.in_tag_name = false;
            } else if ch == '/' && self.tag.is_empty() {
                // `</...` closes an element: Go returns to `elementNone`.
                self.closing_tag = true;
            } else if ch == '/' {
                // Go's `eatTagName` stops at `/`, which then marks the tag as
                // self-closing; for `title`/`textarea`/`script`/`style` the
                // element context still starts after `>`.
                self.in_tag_name = false;
            } else if ch.is_whitespace() {
                self.in_tag_name = false;
            } else if ch == '>' {
                self.finish_tag();
            } else {
                self.tag.push(ch.to_ascii_lowercase());
            }
            return;
        }

        match ch {
            '>' => self.finish_tag(),
            '=' => {
                self.mode = HtmlMode::AttrValue;
                self.quote = None;
                self.reset_js();
                // A fresh attribute value, like Go's `tBeforeValue`, which
                // starts from a context whose `urlPart` is `None`.
                self.reset_url_context();
                // Go picks the start state from the element and attribute
                // name (`attrStartStates`); only `<meta content>` gets the
                // `url=`-aware state.
                self.meta_phase = if self.tag == "meta" && self.attr == "content" {
                    MetaPhase::Content
                } else {
                    MetaPhase::NotContent
                };
                self.meta_chunk.clear();
                self.attr_after_name = false;
                self.value_started = false;
                // Go records `attrScriptType` for the `type` attribute of a
                // `<script>` element; only a literal value can clear the
                // element's JS context.
                self.script_type_active = self.tag == "script" && self.attr == "type";
                self.script_type_literal.clear();
            }
            '"' | '\'' => {
                self.mode = HtmlMode::AttrValue;
                self.quote = Some(ch);
                self.reset_js();
                self.reset_url_context();
                self.reset_meta_context();
                self.attr_after_name = false;
                self.value_started = true;
            }
            _ if ch.is_whitespace() => {
                // Keep the name so `<meta content = "...">` still recognizes
                // `content` as the attribute named by the following `=`.
                self.attr_after_name = true;
                self.reset_url_context();
            }
            '/' => {}
            _ => {
                if self.attr_after_name {
                    self.attr.clear();
                    self.attr_after_name = false;
                }
                self.attr.push(ch.to_ascii_lowercase());
            }
        }
    }

    fn advance_attr(&mut self, ch: char, literal: bool) {
        if let Some(quote) = self.quote {
            if ch == quote {
                // Go decides the script body context when the value ends.
                self.finish_script_type();
                self.mode = HtmlMode::Tag;
                self.quote = None;
                self.attr.clear();
                self.attr_after_name = false;
                self.value_started = false;
                self.css = CssState::default();
                self.reset_js();
                // Exiting an attribute discards all context except state and
                // element, including `urlPart` (Go's `contextAfterText`).
                self.reset_url_context();
                self.reset_meta_context();
            } else if self.is_css_attribute() {
                self.push_css(ch);
            } else if self.is_event_attribute() {
                self.js.advance(ch);
            } else if self.is_url_attribute() {
                self.push_url_char(ch);
            } else if literal && self.script_type_active {
                self.script_type_literal.push(ch);
            } else if literal && self.meta_phase != MetaPhase::NotContent {
                self.meta_chunk.push(ch);
            }
        } else if !self.value_started && ch.is_whitespace() {
            // Go's `tBeforeValue` skips whitespace between `=` and the value;
            // it neither ends the value nor starts a new attribute.
        } else if ch == '"' || ch == '\'' {
            // This quote delimits the HTML attribute, not a CSS string, so it
            // must not enter the CSS lexical state.
            self.value_started = true;
            self.quote = Some(ch);
        } else if ch == '>' {
            self.finish_script_type();
            self.finish_tag();
        } else if ch.is_whitespace() {
            // Whitespace only ends an unquoted value once it has started.
            self.finish_script_type();
            self.mode = HtmlMode::Tag;
            self.attr.clear();
            self.attr_after_name = false;
            self.value_started = false;
            self.css = CssState::default();
            self.reset_js();
            self.reset_url_context();
            self.reset_meta_context();
        } else {
            self.value_started = true;
            if self.is_css_attribute() {
                self.push_css(ch);
            } else if self.is_event_attribute() {
                self.js.advance(ch);
            } else if self.is_url_attribute() {
                self.push_url_char(ch);
            } else if literal && self.script_type_active {
                self.script_type_literal.push(ch);
            } else if literal && self.meta_phase != MetaPhase::NotContent {
                self.meta_chunk.push(ch);
            }
        }
    }

    /// Feeds one character of a CSS value and tracks the URL part when it
    /// belongs to a `url(...)` argument.
    fn push_css(&mut self, ch: char) {
        match self.css.push(ch) {
            CssUrlChar::Content => self.push_url_char(ch),
            CssUrlChar::Ended => self.discard_url_chunk(),
            CssUrlChar::Outside => {}
        }
    }

    fn advance_raw(&mut self, ch: char, mode: HtmlMode, tag: &str) {
        if self.closing.is_empty() {
            if ch == '<' {
                self.closing.push('<');
            }
            return;
        }
        self.closing.push(ch.to_ascii_lowercase());
        if ch != '>' {
            return;
        }
        let closing = self.closing.to_ascii_lowercase();
        if closing.starts_with("</") && closing[2..].starts_with(tag) {
            self.mode = HtmlMode::Text;
        } else {
            self.mode = mode;
        }
        self.closing.clear();
    }

    fn finish_tag(&mut self) {
        // A closing tag does not open an element: Go sets `elementNone`, so
        // the content after `</script>`/`</style>`/`</title>` is plain text.
        let closing = self.closing_tag;
        let script_non_js = self.script_non_js;
        let tag = std::mem::take(&mut self.tag);
        self.mode = if closing {
            HtmlMode::Text
        } else {
            match tag.as_str() {
                "script" if script_non_js => HtmlMode::Text,
                "script" => HtmlMode::Script,
                "style" => HtmlMode::Style,
                "title" | "textarea" => {
                    self.rc_tag = tag.clone();
                    HtmlMode::RcData
                }
                _ => HtmlMode::Text,
            }
        };
        self.attr.clear();
        self.quote = None;
        self.in_tag_name = false;
        self.attr_after_name = false;
        self.value_started = false;
        self.closing.clear();
        self.css = CssState::default();
        self.reset_js();
        self.reset_url_context();
        self.reset_meta_context();
        self.reset_tag_tracking();
    }

    /// True when an action value lands in a CSS `url(...)` argument.
    fn in_css_url(&self) -> bool {
        self.css.in_url()
            && (self.mode == HtmlMode::Style
                || (self.mode == HtmlMode::AttrValue && self.is_css_attribute()))
    }

    /// True when an action value lands inside a CSS `"..."`/`'...'` string.
    fn in_css_string(&self) -> bool {
        self.css.in_string()
            && (self.mode == HtmlMode::Style
                || (self.mode == HtmlMode::AttrValue && self.is_css_attribute()))
    }

    /// True when an action value lands in a `<script>` body or an `on*`
    /// event-handler attribute, i.e. where [`JsState`] applies.
    fn in_javascript(&self) -> bool {
        self.mode == HtmlMode::Script
            || (self.mode == HtmlMode::AttrValue && self.is_event_attribute())
    }

    /// The value type Go's `attrType` assigns to the current attribute.
    ///
    /// `render` uses the P2 table instead of a local allowlist so every
    /// `contentTypeURL` attribute (`archive`, `icon`, `classid`, `codebase`,
    /// `profile`, `usemap`, `xmlns`, the `data-`/`:` prefixes and the
    /// `*src*`/`*uri*`/`*url*` heuristics) is URL-filtered like Go.
    fn content_type(&self) -> ContentType {
        attr_type(&self.attr)
    }

    fn is_url_attribute(&self) -> bool {
        self.content_type() == ContentType::Url
    }

    fn is_srcset_attribute(&self) -> bool {
        self.content_type() == ContentType::Srcset
    }

    fn is_event_attribute(&self) -> bool {
        self.content_type() == ContentType::Js
    }

    fn is_css_attribute(&self) -> bool {
        self.content_type() == ContentType::Css
    }
}

fn html_action_text(state: &HtmlState, text: &str, value: &Value) -> String {
    // Attribute and tag names are structure, not content: Go's
    // `htmlNameFilter` filters them, and so does this, including for
    // [`Value::Html`] (this crate has no `HTMLAttr` content type that Go
    // would pass through).
    if state.mode == HtmlMode::Tag {
        return html_name_filter(text);
    }
    let in_attribute = state.mode == HtmlMode::AttrValue;
    let unquoted = in_attribute && state.quote.is_none();
    // `<meta content="... url=...">` is a URL position even though `content`
    // is not a URL attribute: Go's `stateMetaContentURL` runs `urlFilter`
    // here for every action, including a [`Value::Html`] one.
    if state.meta_phase == MetaPhase::Url {
        let processed = filter_meta_content_url(text);
        return escape_attribute_value(&processed, unquoted);
    }
    if state.in_javascript() && state.js.mode.is_comment() {
        // Go's `commentEscaper`: an action inside a JS comment (including an
        // HTML-like `<!--`/`-->` comment) is dropped, whatever its value.
        return String::new();
    }
    if matches!(value, Value::Html(_)) {
        return text.to_owned();
    }
    if state.in_css_url() {
        let processed = url_part_escape(state.url_part, text);
        // Go appends the attribute escaper only when the value sits in an
        // attribute; inside a `<style>` body the URL output is final.
        return if in_attribute {
            escape_attribute_value(&processed, unquoted)
        } else {
            processed
        };
    }
    if state.in_css_string() {
        // Go's CSS string pipeline depends on the URL part too: the URL filter
        // runs only at the start of a URL, `cssEscaper` covers the scheme,
        // authority and path parts, and the query/fragment part uses the URL
        // escaper. `cssEscaper` already encodes the HTML specials as CSS hex
        // escapes, so only unquoted attributes need the no-space pass; in a
        // `<style>` body the result is final.
        let escaped = match state.url_part {
            UrlPart::None => css_escape_string(&filter_url(text)),
            UrlPart::PreQuery => css_escape_string(text),
            UrlPart::QueryOrFrag => url_escaper(text),
        };
        return if in_attribute {
            escape_attribute_value(&escaped, unquoted)
        } else {
            escaped
        };
    }
    if state.in_javascript() {
        let escaped = if state.js.mode == JsMode::Value {
            js_value_escaper(value)
        } else {
            escape_js_for(state.js.mode, text)
        };
        // Go's quoted attribute escaper runs after the JS escaper; it only
        // changes characters the JS escaper leaves alone (`+` today).
        return if in_attribute {
            escape_attribute_value(&escaped, unquoted)
        } else {
            escaped
        };
    }
    match state.mode {
        // A bare CSS value, not a string or `url(...)`: Go uses
        // `cssValueFilter`, which rejects anything that can change CSS token
        // boundaries and substitutes the failsafe word.
        HtmlMode::Style => css_value_filter(text),
        HtmlMode::AttrValue if state.is_srcset_attribute() => {
            let candidates = filter_srcset(text);
            escape_attribute_value(&candidates, unquoted)
        }
        HtmlMode::AttrValue if state.is_url_attribute() => {
            // Go's URL attribute pipeline is `urlFilter` at the start,
            // `urlNormalizer` in the scheme/authority/path part and
            // `urlEscaper` in the query/fragment, followed by the attribute
            // escaper.
            let processed = url_part_escape(state.url_part, text);
            escape_attribute_value(&processed, unquoted)
        }
        HtmlMode::AttrValue if state.is_css_attribute() => {
            let filtered = css_value_filter(text);
            escape_attribute_value(&filtered, unquoted)
        }
        HtmlMode::AttrValue if unquoted => escape_html_nospace(text),
        HtmlMode::AttrValue => escape_html_attr(text),
        // Go's `rcdataEscaper` uses `htmlReplacementTable` for strings: the
        // same table as the quoted attribute escaper. Unlike this crate's
        // plain-text escaper it also encodes `+` and NUL.
        HtmlMode::RcData => escape_html_attr(text),
        // Text and the remaining contexts keep this crate's existing text
        // escaping, which intentionally does not encode `+`.
        _ => escape_html(text),
    }
}

/// Applies the URL escaper Go's `escapeAction` selects for `part`.
///
/// At the start of a URL the value is URL-filtered first; in the
/// scheme/authority/path part it is only normalized; in a query or fragment it
/// is percent-encoded like Go's `urlEscaper`.
fn url_part_escape(part: UrlPart, text: &str) -> String {
    match part {
        UrlPart::None => normalize_url(&filter_url(text)),
        UrlPart::PreQuery => normalize_url(text),
        UrlPart::QueryOrFrag => url_escaper(text),
    }
}

/// Finishes an attribute value with Go's attribute escaper for its delimiter.
fn escape_attribute_value(value: &str, unquoted: bool) -> String {
    if unquoted {
        escape_html_nospace(value)
    } else {
        escape_html_attr(value)
    }
}

/// Filters a URL, rejecting the schemes Go's `urlFilter` rejects (everything
/// but `http`, `https` and `mailto`, plus this crate's `tel`/`ftp`) with the
/// `#ZgotmplZ` placeholder. Relative URLs pass. Go runs this filter only at
/// the start of a URL (see [`UrlPart`]); later parts are normalized or URL
/// escaped instead.
fn filter_url(text: &str) -> String {
    let compact: String = text
        .chars()
        .filter(|ch| !ch.is_ascii_whitespace() && !ch.is_control())
        .collect();
    let lower = compact.to_ascii_lowercase();
    let relative = lower.is_empty()
        || lower.starts_with('/')
        || lower.starts_with("./")
        || lower.starts_with("../")
        || lower.starts_with('#')
        || lower.starts_with('?');
    if !relative
        && let Some((scheme, _)) = lower.split_once(':')
        && !matches!(scheme, "http" | "https" | "mailto" | "tel" | "ftp")
    {
        return "#ZgotmplZ".to_owned();
    }
    text.to_owned()
}

/// Applies Go's `urlFilter` to the URL part of a `<meta content>` attribute.
///
/// Go's `stateMetaContentURL` runs `urlFilter`, which returns the value
/// unchanged for a relative URL or one whose scheme is `http`, `https` or
/// `mailto`, and otherwise substitutes `#ZgotmplZ`. Unlike [`filter_url`]
/// (used for URL attributes, which this crate deliberately extends with
/// `tel`/`ftp` and whitespace tolerance), this follows Go's `isSafeURL`
/// exactly: whitespace is not stripped and only those three schemes pass.
fn filter_meta_content_url(text: &str) -> String {
    if is_go_safe_url(text) {
        text.to_owned()
    } else {
        "#ZgotmplZ".to_owned()
    }
}

/// Go's `isSafeURL`: a relative URL, or an `http`, `https` or `mailto` scheme.
fn is_go_safe_url(url: &str) -> bool {
    match url.split_once(':') {
        Some((scheme, _)) if !scheme.contains('/') => {
            scheme.eq_ignore_ascii_case("http")
                || scheme.eq_ignore_ascii_case("https")
                || scheme.eq_ignore_ascii_case("mailto")
        }
        _ => true,
    }
}

/// Finds Go `tMetaContent`'s `url` `=` tag in one literal chunk and returns
/// the byte offset just past the `=`.
///
/// The scan checks every byte offset (so `xurl=` matches), compares `url`
/// case-insensitively, allows HTML whitespace between `url` and `=`, and, like
/// Go, requires at least one byte after `url` within the same chunk.
fn find_meta_url_value(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index + 3 < bytes.len() {
        if bytes[index].eq_ignore_ascii_case(&b'u')
            && bytes[index + 1].eq_ignore_ascii_case(&b'r')
            && bytes[index + 2].eq_ignore_ascii_case(&b'l')
        {
            let mut after = index + 3;
            while after < bytes.len() && is_html_space(bytes[after]) {
                after += 1;
            }
            if after < bytes.len() && bytes[after] == b'=' {
                return Some(after + 1);
            }
        }
        index += 1;
    }
    None
}

/// Filters a `srcset` attribute value candidate by candidate, following Go's
/// `srcsetFilterAndEscaper`.
///
/// A `srcset` value is a comma-separated list of `url descriptor` candidates.
/// Each candidate's URL is URL-filtered and normalized (percent-encoded) while
/// its descriptor is kept when it only contains HTML whitespace and ASCII
/// alphanumerics; otherwise the whole candidate becomes `#ZgotmplZ`. The
/// caller still HTML-escapes the result for its attribute context.
fn filter_srcset(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut start = 0;
    for index in 0..=bytes.len() {
        if index == bytes.len() || bytes[index] == b',' {
            filter_srcset_candidate(text, start, index, &mut out);
            if index < bytes.len() {
                out.push(',');
            }
            start = index + 1;
        }
    }
    out
}

fn filter_srcset_candidate(text: &str, left: usize, right: usize, out: &mut String) {
    let bytes = text.as_bytes();
    let mut start = left;
    while start < right && is_html_space(bytes[start]) {
        start += 1;
    }
    let mut end = right;
    for (index, byte) in bytes.iter().enumerate().take(right).skip(start) {
        if is_html_space(*byte) {
            end = index;
            break;
        }
    }
    let url = &text[start..end];
    let metadata_ok = bytes[end..right]
        .iter()
        .all(|byte| is_html_space_or_ascii_alnum(*byte));
    if is_safe_url(url) && metadata_ok {
        out.push_str(&text[left..start]);
        push_normalized_url(url, out);
        out.push_str(&text[end..right]);
    } else {
        out.push_str("#ZgotmplZ");
    }
}

/// Normalizes a URL like Go's `urlNormalizer` (the `norm` mode of
/// `processURLOnto`).
///
/// Unreserved bytes and URL punctuation pass through, including `&` (the
/// caller still HTML-escapes the result for its attribute context). Existing
/// `%XX` escapes are preserved, while every other byte — spaces, quotes,
/// angle brackets, backticks, controls, and each UTF-8 byte of non-ASCII text
/// — is percent-encoded as lowercase hex.
fn normalize_url(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    push_normalized_url(text, &mut out);
    out
}

/// Escapes a URL query or fragment value like Go's `urlEscaper`.
///
/// Only RFC 3986 unreserved bytes (`ALPHA`, `DIGIT`, `-`, `.`, `_`, `~`) pass
/// through; every other byte — including `&`, `=`, `?`, `#`, `/`, `+`, `'`,
/// parens, spaces, `%`, and every UTF-8 byte of non-ASCII text — becomes a
/// lowercase `%XX` escape. Unlike [`normalize_url`] this does not preserve
/// existing `%XX` sequences (`%20` becomes `%2520`), and unlike
/// `escape_url_query` a space becomes `%20`, not `+`.
fn url_escaper(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(byte));
            }
            byte => out.push_str(&format!("%{byte:02x}")),
        }
    }
    out
}

/// Percent-encodes a URL like the `norm` mode of Go's `processURLOnto`.
fn push_normalized_url(url: &str, out: &mut String) {
    let bytes = url.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        let byte = *byte;
        let keep = match byte {
            b'!' | b'#' | b'$' | b'&' | b'*' | b'+' | b',' | b'/' | b':' | b';' | b'=' | b'?'
            | b'@' | b'[' | b']' => true,
            b'-' | b'.' | b'_' | b'~' => true,
            b'%' => {
                index + 2 < bytes.len()
                    && bytes[index + 1].is_ascii_hexdigit()
                    && bytes[index + 2].is_ascii_hexdigit()
            }
            _ => byte.is_ascii_alphanumeric(),
        };
        if keep {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02x}"));
        }
    }
}

fn is_safe_url(url: &str) -> bool {
    let Some((scheme, _)) = url.split_once(':') else {
        return true;
    };
    if scheme.contains('/') {
        return true;
    }
    matches!(
        scheme.to_ascii_lowercase().as_str(),
        "http" | "https" | "mailto" | "tel" | "ftp"
    )
}

fn is_html_space(byte: u8) -> bool {
    matches!(byte, b'\t' | b'\n' | 0x0c | b'\r' | b' ')
}

fn is_html_space_or_ascii_alnum(byte: u8) -> bool {
    is_html_space(byte) || byte.is_ascii_alphanumeric()
}

/// Escapes a value for an unquoted attribute value, following Go's
/// `htmlNospaceEscaper`.
///
/// Every character that can terminate an unquoted value (`>`, whitespace) or
/// start another attribute (`=`, quotes, backtick) is emitted as an entity, as
/// are the other HTML specials and `+`; an empty value becomes `ZgotmplZ`.
/// This keeps `class={{.V}}` from splitting into extra attributes when the
/// value contains whitespace.
fn escape_html_nospace(value: &str) -> String {
    if value.is_empty() {
        return "ZgotmplZ".to_owned();
    }
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\0' => escaped.push_str("&#xfffd;"),
            '\t' => escaped.push_str("&#9;"),
            '\n' => escaped.push_str("&#10;"),
            '\u{b}' => escaped.push_str("&#11;"),
            '\u{c}' => escaped.push_str("&#12;"),
            '\r' => escaped.push_str("&#13;"),
            ' ' => escaped.push_str("&#32;"),
            '"' => escaped.push_str("&#34;"),
            '&' => escaped.push_str("&amp;"),
            '\'' => escaped.push_str("&#39;"),
            '+' => escaped.push_str("&#43;"),
            '<' => escaped.push_str("&lt;"),
            '=' => escaped.push_str("&#61;"),
            '>' => escaped.push_str("&gt;"),
            '`' => escaped.push_str("&#96;"),
            ch if matches!(ch as u32, 0xfdd0..=0xfdef | 0xfff0..=0xffff) => {
                escaped.push_str(&format!("&#x{:x};", ch as u32));
            }
            other => escaped.push(other),
        }
    }
    escaped
}

/// Filters an action that lands where an HTML attribute or tag name belongs,
/// following Go's `html/template` `htmlNameFilter`.
///
/// The value is lowercased and must be a non-empty plain attribute name (see
/// [`is_plain_attr_name`]) consisting only of ASCII digits and lowercase
/// letters. Anything else becomes the failsafe word `ZgotmplZ` (without the
/// `#` used by the URL filter), because a name is structure, not text: a space
/// could otherwise start a second attribute such as `onload`. Go passes an
/// `HTMLAttr` value through unfiltered, but this crate has no such content
/// type, so every value is checked, including [`Value::Html`].
fn html_name_filter(value: &str) -> String {
    if value.is_empty() {
        return "ZgotmplZ".to_owned();
    }
    let name = value.to_ascii_lowercase();
    let characters_ok = name
        .bytes()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'z'));
    if !characters_ok || !is_plain_attr_name(&name) {
        return "ZgotmplZ".to_owned();
    }
    name
}

/// Reports whether `name` (already lowercased) is a plain attribute name,
/// following Go's `attrType` in `html/template/attr.go`.
///
/// URL, CSS, srcset, script/event, `srcdoc` and "unsafe" attributes are not
/// plain; everything else is. `data-` and `xmlns:` prefixes and the
/// `on*`/`*src*`/`*uri*`/`*url*` heuristics are applied like Go.
fn is_plain_attr_name(name: &str) -> bool {
    let name = if let Some(rest) = name.strip_prefix("data-") {
        rest
    } else if let Some((prefix, rest)) = name.split_once(':') {
        if prefix == "xmlns" {
            return false;
        }
        rest
    } else {
        name
    };
    // Go's non-plain entries from `attrTypeMap`: contentTypeUnsafe (which
    // includes `content` and `type`), contentTypeURL, contentTypeCSS,
    // contentTypeSrcset and contentTypeHTML (`srcdoc`).
    if matches!(
        name,
        "accept-charset"
            | "async"
            | "challenge"
            | "charset"
            | "content"
            | "crossorigin"
            | "defer"
            | "enctype"
            | "form"
            | "formenctype"
            | "formmethod"
            | "formnovalidate"
            | "http-equiv"
            | "keytype"
            | "language"
            | "method"
            | "novalidate"
            | "pattern"
            | "rel"
            | "sandbox"
            | "type"
            | "value"
            | "action"
            | "archive"
            | "background"
            | "cite"
            | "classid"
            | "codebase"
            | "data"
            | "formaction"
            | "href"
            | "icon"
            | "longdesc"
            | "manifest"
            | "poster"
            | "profile"
            | "src"
            | "usemap"
            | "xmlns"
            | "srcdoc"
            | "srcset"
            | "style"
    ) {
        return false;
    }
    if name.starts_with("on") {
        return false;
    }
    !name.contains("src") && !name.contains("uri") && !name.contains("url")
}

/// Escapes a value inside a CSS string, following Go's `cssEscaper`.
///
/// Only the characters that can close the string, terminate the declaration or
/// start markup are replaced, with Go's `\<hex>` spelling plus a trailing space
/// when the next character is a hex digit or CSS whitespace. Other characters,
/// including non-ASCII text, pass through. This is not a CSS parser; the
/// surrounding [`CssState`] decides when this escaper applies.
fn css_escape_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut written = 0;
    for (index, ch) in text.char_indices() {
        let repl = match ch {
            '\0' => "\\0",
            '\t' => "\\9",
            '\n' => "\\a",
            '\u{c}' => "\\c",
            '\r' => "\\d",
            '"' => "\\22",
            '&' => "\\26",
            '\'' => "\\27",
            '(' => "\\28",
            ')' => "\\29",
            '+' => "\\2b",
            '/' => "\\2f",
            ':' => "\\3a",
            ';' => "\\3b",
            '<' => "\\3c",
            '>' => "\\3e",
            '\\' => "\\\\",
            '{' => "\\7b",
            '}' => "\\7d",
            _ => continue,
        };
        out.push_str(&text[written..index]);
        out.push_str(repl);
        let after = index + ch.len_utf8();
        written = after;
        if repl != "\\\\"
            && text[after..]
                .chars()
                .next()
                .is_none_or(|next| next.is_ascii_hexdigit() || is_css_space(next))
        {
            out.push(' ');
        }
    }
    out.push_str(&text[written..]);
    out
}

/// Filters a bare CSS value like Go's `cssValueFilter`.
///
/// The value is first decoded from CSS escapes, then any character that can
/// change token boundaries or start markup (`"`, `'`, parens, `/`, `;`, `@`,
/// brackets, backslash, backtick, braces, angle brackets, NUL, a doubled `-`)
/// makes the whole value the failsafe word. Otherwise `expression` and
/// `mozbinding` are rejected case-insensitively across the decoded identifier
/// characters. Safe values are returned decoded.
fn css_value_filter(text: &str) -> String {
    let decoded = decode_css(text);
    let bytes = decoded.as_bytes();
    let mut identifier = String::with_capacity(decoded.len());
    for (index, ch) in decoded.char_indices() {
        match ch {
            '\0' | '"' | '\'' | '(' | ')' | '/' | ';' | '@' | '[' | '\\' | ']' | '`' | '{'
            | '}' | '<' | '>' => return "ZgotmplZ".to_owned(),
            '-' => {
                if index != 0 && bytes[index - 1] == b'-' {
                    return "ZgotmplZ".to_owned();
                }
            }
            _ => {
                if ch.is_ascii() && is_css_ident_char(ch) {
                    identifier.push(ch.to_ascii_lowercase());
                }
            }
        }
    }
    if identifier.contains("expression") || identifier.contains("mozbinding") {
        return "ZgotmplZ".to_owned();
    }
    decoded
}

/// Decodes CSS3 `\` escapes like Go's `decodeCSS`.
fn decode_css(text: &str) -> String {
    let bytes = text.as_bytes();
    if !bytes.contains(&b'\\') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'\\' {
            let end = bytes[index..]
                .iter()
                .position(|byte| *byte == b'\\')
                .map_or(bytes.len(), |offset| index + offset);
            out.push_str(&text[index..end]);
            index = end;
            continue;
        }
        if index + 1 >= bytes.len() {
            break;
        }
        if bytes[index + 1].is_ascii_hexdigit() {
            let mut end = index + 2;
            while end < bytes.len() && end < index + 7 && bytes[end].is_ascii_hexdigit() {
                end += 1;
            }
            let mut code = hex_decode(&bytes[index + 1..end]);
            if code > 0x10ffff {
                code /= 16;
                end -= 1;
            }
            out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
            if end < bytes.len() {
                match bytes[end] {
                    b'\t' | b'\n' | 0x0c | b' ' => end += 1,
                    b'\r' => {
                        end += 1;
                        if end < bytes.len() && bytes[end] == b'\n' {
                            end += 1;
                        }
                    }
                    _ => {}
                }
            }
            index = end;
        } else {
            let next = text[index + 1..].chars().next().expect("non-empty suffix");
            out.push(next);
            index += 1 + next.len_utf8();
        }
    }
    out
}

fn hex_decode(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0, |value, byte| {
        let digit = match byte {
            b'0'..=b'9' => u32::from(byte - b'0'),
            b'a'..=b'f' => u32::from(byte - b'a') + 10,
            b'A'..=b'F' => u32::from(byte - b'A') + 10,
            _ => 0,
        };
        (value << 4) | digit
    })
}
