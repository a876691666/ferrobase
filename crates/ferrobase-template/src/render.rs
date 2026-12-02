//! Template execution.

use std::collections::BTreeMap;

use crate::ast::{Command, Expr, Node, Parsed, Pipeline};
use crate::error::TemplateError;
use crate::func::FuncMap;
use crate::registry::TemplateKind;
use crate::value::{Value, escape_html, escape_js};
use crate::{MAX_OUTPUT_BYTES, MAX_RENDER_STEPS, MAX_TEMPLATE_DEPTH};

/// Everything a renderer owns.
pub(crate) struct RendererInner {
    pub program: Parsed,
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
        html: (inner.kind == TemplateKind::Html).then(HtmlState::default),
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
                Node::Text { text, .. } => {
                    if let Some(state) = &mut self.html {
                        state.observe(text);
                    }
                    self.write(text)?;
                }
                Node::Action { pipe, line } => {
                    let value = self.eval_pipeline(pipe, dot, env)?;
                    if let Some(decl) = &pipe.decl {
                        env.bind(&decl.name, value, decl.assign, *line)?;
                    } else {
                        let text = value.to_output_string();
                        let emitted = match &self.html {
                            Some(state) => html_action_text(state, &text, &value),
                            None => text,
                        };
                        self.write(&emitted)?;
                        if let Some(state) = &mut self.html {
                            state.observe(&emitted);
                        }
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
                    result?;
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
}

/// Position within a CSS `url(...)` value.
///
/// This is deliberately not a CSS tokenizer: it recognizes the literal,
/// case-insensitive `url(` function name and keeps just enough state to find
/// the quote-parenthesis that closes it. Comments, backslash escapes and
/// whitespace between `url` and `(` are ignored. The only goal is choosing
/// between [`safe_url`] and [`escape_css`] for action values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum CssUrlPhase {
    #[default]
    Idle,
    /// Matched a `u`, `ur` or `url` prefix, waiting for the rest of `url(`.
    ScanU,
    ScanUr,
    ScanUrl,
    /// Inside `url(`, before a quoted argument starts.
    Unquoted,
    /// Inside a quoted argument; holds the quote character.
    Quoted(char),
    /// Closing quote was seen, waiting for the `)`.
    AfterQuote,
}

/// Minimal tracker for CSS `url(...)` values across literal text and actions.
#[derive(Debug, Default)]
struct CssUrlState {
    phase: CssUrlPhase,
    previous: Option<char>,
}

impl CssUrlState {
    fn push(&mut self, ch: char) {
        use CssUrlPhase::{AfterQuote, Idle, Quoted, ScanU, ScanUr, ScanUrl, Unquoted};
        self.phase = match self.phase {
            Idle => Self::start(self.previous, ch),
            ScanU => {
                if ch.eq_ignore_ascii_case(&'r') {
                    ScanUr
                } else {
                    Self::start(self.previous, ch)
                }
            }
            ScanUr => {
                if ch.eq_ignore_ascii_case(&'l') {
                    ScanUrl
                } else {
                    Self::start(self.previous, ch)
                }
            }
            ScanUrl => {
                if ch == '(' {
                    Unquoted
                } else {
                    Self::start(self.previous, ch)
                }
            }
            Unquoted => match ch {
                ')' => Idle,
                '"' | '\'' => Quoted(ch),
                _ => Unquoted,
            },
            Quoted(quote) => {
                if ch == quote {
                    AfterQuote
                } else {
                    Quoted(quote)
                }
            }
            AfterQuote => {
                if ch == ')' {
                    Idle
                } else if ch.is_whitespace() {
                    AfterQuote
                } else {
                    Self::start(self.previous, ch)
                }
            }
        };
        self.previous = Some(ch);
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
            CssUrlPhase::Unquoted | CssUrlPhase::Quoted(_) | CssUrlPhase::AfterQuote
        )
    }
}

fn is_css_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_')
}

/// Minimal HTML context tracker for `html/template`-style escaping.
///
/// It recognizes text, tag names, attribute values, comments, raw
/// `<script>`/`<style>` bodies and (minimally) CSS `url(...)` values. It is
/// deliberately not Go's full contextual analyzer (no CSS/JS parser); it
/// selects the appropriate escaper for the current syntactic position,
/// rejects non-navigational URL schemes and CSS-escapes values in
/// `<style>`/`style`, except inside `url(...)` where values use the URL
/// escaper.
#[derive(Debug, Default)]
struct HtmlState {
    mode: HtmlMode,
    quote: Option<char>,
    tag: String,
    attr: String,
    in_tag_name: bool,
    comment_dashes: u8,
    closing: String,
    css_url: CssUrlState,
}

impl HtmlState {
    fn observe(&mut self, text: &str) {
        for ch in text.chars() {
            self.advance(ch);
        }
    }

    fn advance(&mut self, ch: char) {
        match self.mode {
            HtmlMode::Text => {
                if ch == '<' {
                    self.mode = HtmlMode::Tag;
                    self.tag.clear();
                    self.attr.clear();
                    self.in_tag_name = true;
                    self.quote = None;
                    self.css_url = CssUrlState::default();
                }
            }
            HtmlMode::Tag => self.advance_tag(ch),
            HtmlMode::AttrValue => self.advance_attr(ch),
            HtmlMode::Script => self.advance_raw(ch, HtmlMode::Script, "script"),
            HtmlMode::Style => {
                self.css_url.push(ch);
                self.advance_raw(ch, HtmlMode::Style, "style");
                if self.mode != HtmlMode::Style {
                    self.css_url = CssUrlState::default();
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
        }
    }

    fn advance_tag(&mut self, ch: char) {
        if self.in_tag_name {
            if ch == '!' && self.tag.is_empty() {
                self.mode = HtmlMode::Comment;
                self.comment_dashes = 0;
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
            }
            '"' | '\'' => {
                self.mode = HtmlMode::AttrValue;
                self.quote = Some(ch);
            }
            _ if ch.is_whitespace() => self.attr.clear(),
            '/' => {}
            _ => self.attr.push(ch.to_ascii_lowercase()),
        }
    }

    fn advance_attr(&mut self, ch: char) {
        if let Some(quote) = self.quote {
            if ch == quote {
                self.mode = HtmlMode::Tag;
                self.quote = None;
                self.attr.clear();
                self.css_url = CssUrlState::default();
            } else if self.attr == "style" {
                self.css_url.push(ch);
            }
        } else if ch == '"' || ch == '\'' {
            if self.attr == "style" {
                self.css_url.push(ch);
            }
            self.quote = Some(ch);
        } else if ch == '>' {
            self.finish_tag();
        } else if ch.is_whitespace() {
            self.mode = HtmlMode::Tag;
            self.attr.clear();
            self.css_url = CssUrlState::default();
        } else if self.attr == "style" {
            self.css_url.push(ch);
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
        self.mode = match self.tag.as_str() {
            "script" => HtmlMode::Script,
            "style" => HtmlMode::Style,
            _ => HtmlMode::Text,
        };
        self.tag.clear();
        self.attr.clear();
        self.quote = None;
        self.in_tag_name = false;
        self.closing.clear();
        self.css_url = CssUrlState::default();
    }

    /// True when an action value lands in a CSS `url(...)` argument.
    fn in_css_url(&self) -> bool {
        self.css_url.active()
            && (self.mode == HtmlMode::Style
                || (self.mode == HtmlMode::AttrValue && self.attr == "style"))
    }

    fn is_url_attribute(&self) -> bool {
        matches!(
            self.attr.as_str(),
            "href"
                | "src"
                | "action"
                | "formaction"
                | "poster"
                | "cite"
                | "background"
                | "data"
                | "srcset"
        )
    }

    fn is_event_attribute(&self) -> bool {
        self.attr.len() > 2 && self.attr.starts_with("on")
    }
}

fn html_action_text(state: &HtmlState, text: &str, value: &Value) -> String {
    if matches!(value, Value::Html(_)) {
        return text.to_owned();
    }
    if state.in_css_url() {
        return safe_url(text);
    }
    match state.mode {
        HtmlMode::Script => escape_js(text),
        HtmlMode::Style => escape_css(text),
        HtmlMode::AttrValue if state.is_event_attribute() => escape_js(text),
        HtmlMode::AttrValue if state.is_url_attribute() => safe_url(text),
        HtmlMode::AttrValue if state.attr == "style" => escape_css(text),
        _ => escape_html(text),
    }
}

/// Rejects script/data URLs (Go's `#ZgotmplZ` placeholder) and HTML-escapes
/// the rest. Relative URLs and the common navigational schemes are allowed.
fn safe_url(text: &str) -> String {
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
    escape_html(text)
}

/// Minimal CSS value escaping for `<style>` bodies and `style` attributes.
///
/// Alphanumerics, spaces, tabs, `-`, `_`, `.`, `#` and `%` pass through; every
/// other character is emitted as a CSS hex escape (`\XX `). This is not a CSS
/// parser, but it prevents breaking out of the declaration into markup.
/// Values inside a `url(...)` argument use [`safe_url`] instead; see
/// [`CssUrlState`].
fn escape_css(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, ' ' | '\t' | '-' | '_' | '.' | '#' | '%') {
            out.push(ch);
        } else {
            out.push('\\');
            out.push_str(&format!("{:x} ", ch as u32));
        }
    }
    out
}
