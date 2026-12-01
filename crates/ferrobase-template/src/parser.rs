//! Recursive-descent parser for the supported Go `text/template` subset.
//!
//! Parsing is deferred: [`crate::TemplateRegistry::load_string`] stores the
//! first error and [`crate::Renderer::render`] reports it.

use std::collections::BTreeMap;

use crate::MAX_PARSE_DEPTH;
use crate::ast::{Command, Decl, Expr, Node, Parsed, Pipeline};
use crate::error::TemplateError;
use crate::lexer::{ActionKind, ActionToken, Token, lex};
use crate::value::Value;

/// Parses one template source.
pub(crate) fn parse(source: &str) -> Result<Parsed, TemplateError> {
    let tokens = lex(source)?;
    let mut parser = Parser {
        tokens,
        position: 0,
        templates: BTreeMap::new(),
        depth: 0,
    };
    let (root, stop) = parser.parse_nodes()?;
    match stop {
        Stop::Eof => Ok(Parsed {
            root,
            templates: parser.templates,
        }),
        Stop::End { line } => Err(TemplateError::parse(line, "unexpected {{end}}")),
        Stop::Else { line } => Err(TemplateError::parse(line, "unexpected {{else}}")),
        Stop::ElseIf { line, .. } => Err(TemplateError::parse(line, "unexpected {{else if}}")),
    }
}

struct Parser {
    tokens: Vec<Token>,
    position: usize,
    templates: BTreeMap<String, Vec<Node>>,
    depth: usize,
}

#[derive(Debug)]
enum Stop {
    Eof,
    End { line: usize },
    Else { line: usize },
    ElseIf { pipe: Pipeline, line: usize },
}

struct Cursor<'a> {
    tokens: &'a [ActionToken],
    position: usize,
}

impl<'a> Cursor<'a> {
    fn new(tokens: &'a [ActionToken]) -> Self {
        Self {
            tokens,
            position: 0,
        }
    }

    fn at_end(&self) -> bool {
        self.position >= self.tokens.len()
    }

    fn peek(&self) -> Option<&ActionKind> {
        self.tokens.get(self.position).map(|token| &token.kind)
    }

    fn peek_spaced(&self) -> bool {
        self.tokens
            .get(self.position)
            .is_some_and(|token| token.spaced)
    }

    fn peek_at(&self, offset: usize) -> Option<&ActionKind> {
        self.tokens
            .get(self.position + offset)
            .map(|token| &token.kind)
    }

    fn next(&mut self) -> Option<&ActionToken> {
        let token = self.tokens.get(self.position)?;
        self.position += 1;
        Some(token)
    }

    fn line(&self) -> usize {
        self.tokens.get(self.position).map_or_else(
            || self.tokens.last().map_or(0, |token| token.line),
            |token| token.line,
        )
    }
}

impl Parser {
    fn parse_nodes(&mut self) -> Result<(Vec<Node>, Stop), TemplateError> {
        let mut nodes = Vec::new();
        while self.position < self.tokens.len() {
            let token = match &self.tokens[self.position] {
                Token::Text { text, line } => {
                    nodes.push(Node::Text {
                        text: text.clone(),
                        line: *line,
                    });
                    self.position += 1;
                    continue;
                }
                Token::Action { tokens, line } => (tokens.clone(), *line),
            };
            let (tokens, line) = token;
            if tokens.is_empty() {
                return Err(TemplateError::parse(line, "empty action"));
            }
            self.position += 1;

            if let ActionKind::Ident(keyword) = &tokens[0].kind {
                match keyword.as_str() {
                    "end" => {
                        expect_only(&tokens, 1, line, "end")?;
                        return Ok((nodes, Stop::End { line }));
                    }
                    "else" => {
                        let stop = self.parse_else(&tokens, line)?;
                        return Ok((nodes, stop));
                    }
                    "if" => {
                        let node = self.parse_if(&tokens, line)?;
                        nodes.push(node);
                    }
                    "range" => {
                        let node = self.parse_range(&tokens, line)?;
                        nodes.push(node);
                    }
                    "with" => {
                        let node = self.parse_with(&tokens, line)?;
                        nodes.push(node);
                    }
                    "template" => {
                        let node = self.parse_template(&tokens, line)?;
                        nodes.push(node);
                    }
                    "define" => {
                        self.parse_define(&tokens, line)?;
                    }
                    "block" => {
                        let node = self.parse_block(&tokens, line)?;
                        nodes.push(node);
                    }
                    _ => {
                        let node = self.parse_action(&tokens, line)?;
                        nodes.push(node);
                    }
                }
            } else {
                let node = self.parse_action(&tokens, line)?;
                nodes.push(node);
            }
        }
        Ok((nodes, Stop::Eof))
    }

    fn parse_action(&mut self, tokens: &[ActionToken], line: usize) -> Result<Node, TemplateError> {
        let mut cursor = Cursor::new(tokens);
        let pipe = self.parse_pipeline(&mut cursor, true, line)?;
        expect_cursor_end(&cursor, line)?;
        Ok(Node::Action { pipe, line })
    }

    fn parse_else(&mut self, tokens: &[ActionToken], line: usize) -> Result<Stop, TemplateError> {
        let mut cursor = Cursor::new(tokens);
        cursor.position = 1;
        match cursor.peek() {
            None => Ok(Stop::Else { line }),
            Some(ActionKind::Ident(keyword)) if keyword == "if" => {
                cursor.next();
                let pipe = self.parse_pipeline(&mut cursor, false, line)?;
                expect_cursor_end(&cursor, line)?;
                Ok(Stop::ElseIf { pipe, line })
            }
            Some(_) => Err(TemplateError::parse(
                line,
                "only {{else if ...}} is supported after {{else}}",
            )),
        }
    }

    fn parse_if(&mut self, tokens: &[ActionToken], line: usize) -> Result<Node, TemplateError> {
        let mut cursor = Cursor::new(tokens);
        cursor.position = 1;
        let cond = self.parse_pipeline(&mut cursor, true, line)?;
        expect_cursor_end(&cursor, line)?;
        self.parse_if_after_header(cond, line)
    }

    fn parse_if_after_header(
        &mut self,
        cond: Pipeline,
        line: usize,
    ) -> Result<Node, TemplateError> {
        self.enter_depth()?;
        let (then_body, stop) = self.parse_nodes()?;
        let else_body = match stop {
            Stop::End { .. } => Vec::new(),
            Stop::Else { line: else_line } => {
                let (else_body, stop) = self.parse_nodes()?;
                match stop {
                    Stop::End { .. } => else_body,
                    Stop::Else { .. } | Stop::ElseIf { .. } => {
                        return Err(TemplateError::parse(
                            else_line,
                            "unexpected {{else}} after {{else}}",
                        ));
                    }
                    Stop::Eof => {
                        return Err(TemplateError::parse(
                            line,
                            "unexpected end of template: missing {{end}}",
                        ));
                    }
                }
            }
            Stop::ElseIf {
                pipe,
                line: else_line,
            } => vec![self.parse_if_after_header(pipe, else_line)?],
            Stop::Eof => {
                return Err(TemplateError::parse(
                    line,
                    "unexpected end of template: missing {{end}}",
                ));
            }
        };
        self.leave_depth();
        Ok(Node::If {
            cond,
            then_body,
            else_body,
            line,
        })
    }

    fn parse_range(&mut self, tokens: &[ActionToken], line: usize) -> Result<Node, TemplateError> {
        let mut cursor = Cursor::new(tokens);
        cursor.position = 1;
        let mut index_var = None;
        let mut value_var = None;
        let mut assign = false;

        if let Some(ActionKind::Variable(first)) = cursor.peek() {
            let first = first.clone();
            let saved = cursor.position;
            cursor.next();
            match cursor.peek() {
                Some(ActionKind::Comma) => {
                    cursor.next();
                    let Some(ActionKind::Variable(second)) =
                        cursor.next().map(|token| token.kind.clone())
                    else {
                        return Err(TemplateError::parse(
                            line,
                            "expected a variable after ',' in range",
                        ));
                    };
                    match cursor.next().map(|token| token.kind.clone()) {
                        Some(ActionKind::ColonEq) => assign = false,
                        Some(ActionKind::Assign) => assign = true,
                        _ => {
                            return Err(TemplateError::parse(
                                line,
                                "expected ':=' or '=' after range variables",
                            ));
                        }
                    }
                    index_var = Some(first);
                    value_var = Some(second);
                }
                Some(ActionKind::ColonEq) | Some(ActionKind::Assign) => {
                    assign = matches!(cursor.peek(), Some(ActionKind::Assign));
                    cursor.next();
                    value_var = Some(first);
                }
                _ => {
                    cursor.position = saved;
                }
            }
        }

        let pipe = self.parse_pipeline(&mut cursor, false, line)?;
        expect_cursor_end(&cursor, line)?;
        self.enter_depth()?;
        let (body, else_body) = self.parse_control_bodies(line)?;
        self.leave_depth();
        Ok(Node::Range {
            index_var,
            value_var,
            assign,
            pipe,
            body,
            else_body,
            line,
        })
    }

    fn parse_with(&mut self, tokens: &[ActionToken], line: usize) -> Result<Node, TemplateError> {
        let mut cursor = Cursor::new(tokens);
        cursor.position = 1;
        let pipe = self.parse_pipeline(&mut cursor, true, line)?;
        expect_cursor_end(&cursor, line)?;
        self.enter_depth()?;
        let (body, else_body) = self.parse_control_bodies(line)?;
        self.leave_depth();
        Ok(Node::With {
            pipe,
            body,
            else_body,
            line,
        })
    }

    fn parse_template(
        &mut self,
        tokens: &[ActionToken],
        line: usize,
    ) -> Result<Node, TemplateError> {
        let mut cursor = Cursor::new(tokens);
        cursor.position = 1;
        let name = expect_string(&mut cursor, line, "template name")?;
        let arg = if cursor.at_end() {
            None
        } else {
            Some(self.parse_pipeline(&mut cursor, false, line)?)
        };
        expect_cursor_end(&cursor, line)?;
        Ok(Node::Template { name, arg, line })
    }

    fn parse_define(&mut self, tokens: &[ActionToken], line: usize) -> Result<(), TemplateError> {
        let mut cursor = Cursor::new(tokens);
        cursor.position = 1;
        let name = expect_string(&mut cursor, line, "define name")?;
        expect_cursor_end(&cursor, line)?;
        self.enter_depth()?;
        let (body, stop) = self.parse_nodes()?;
        match stop {
            Stop::End { .. } => {}
            Stop::Else { .. } | Stop::ElseIf { .. } => {
                return Err(TemplateError::parse(
                    line,
                    "{{define}} body cannot contain {{else}}",
                ));
            }
            Stop::Eof => {
                return Err(TemplateError::parse(
                    line,
                    "unexpected end of template: missing {{end}}",
                ));
            }
        }
        self.leave_depth();
        self.insert_template(name, body, line)?;
        Ok(())
    }

    fn parse_block(&mut self, tokens: &[ActionToken], line: usize) -> Result<Node, TemplateError> {
        let mut cursor = Cursor::new(tokens);
        cursor.position = 1;
        let name = expect_string(&mut cursor, line, "block name")?;
        if cursor.at_end() {
            return Err(TemplateError::parse(line, "missing value for block clause"));
        }
        let arg = Some(self.parse_pipeline(&mut cursor, false, line)?);
        expect_cursor_end(&cursor, line)?;
        self.enter_depth()?;
        let (body, stop) = self.parse_nodes()?;
        match stop {
            Stop::End { .. } => {}
            Stop::Else { .. } | Stop::ElseIf { .. } => {
                return Err(TemplateError::parse(
                    line,
                    "{{block}} body cannot contain {{else}}",
                ));
            }
            Stop::Eof => {
                return Err(TemplateError::parse(
                    line,
                    "unexpected end of template: missing {{end}}",
                ));
            }
        }
        self.leave_depth();
        self.insert_template(name.clone(), body, line)?;
        Ok(Node::Template { name, arg, line })
    }

    fn parse_control_bodies(
        &mut self,
        line: usize,
    ) -> Result<(Vec<Node>, Vec<Node>), TemplateError> {
        let (body, stop) = self.parse_nodes()?;
        match stop {
            Stop::End { .. } => Ok((body, Vec::new())),
            Stop::Else { line: else_line } => {
                let (else_body, stop) = self.parse_nodes()?;
                match stop {
                    Stop::End { .. } => Ok((body, else_body)),
                    Stop::Else { .. } | Stop::ElseIf { .. } => Err(TemplateError::parse(
                        else_line,
                        "unexpected {{else}} after {{else}}",
                    )),
                    Stop::Eof => Err(TemplateError::parse(
                        line,
                        "unexpected end of template: missing {{end}}",
                    )),
                }
            }
            Stop::ElseIf {
                line: else_line, ..
            } => Err(TemplateError::parse(
                else_line,
                "{{else if}} is only supported for {{if}}",
            )),
            Stop::Eof => Err(TemplateError::parse(
                line,
                "unexpected end of template: missing {{end}}",
            )),
        }
    }

    fn parse_pipeline(
        &mut self,
        cursor: &mut Cursor<'_>,
        allow_decl: bool,
        line: usize,
    ) -> Result<Pipeline, TemplateError> {
        let mut decl = None;
        if allow_decl
            && let (Some(ActionKind::Variable(name)), Some(operator)) =
                (cursor.peek_at(0), cursor.peek_at(1))
            && matches!(operator, ActionKind::ColonEq | ActionKind::Assign)
        {
            if name == "$" {
                return Err(TemplateError::parse(
                    line,
                    "cannot declare the root variable $",
                ));
            }
            decl = Some(Decl {
                name: name.clone(),
                assign: matches!(operator, ActionKind::Assign),
            });
            cursor.position += 2;
        }

        let mut commands = Vec::new();
        loop {
            if cursor.at_end() || matches!(cursor.peek(), Some(ActionKind::RParen)) {
                break;
            }
            commands.push(self.parse_command(cursor)?);
            if matches!(cursor.peek(), Some(ActionKind::Pipe)) {
                cursor.next();
                if cursor.at_end() || matches!(cursor.peek(), Some(ActionKind::RParen)) {
                    return Err(TemplateError::parse(line, "missing command after '|'"));
                }
                continue;
            }
            break;
        }
        if commands.is_empty() {
            return Err(TemplateError::parse(line, "missing value"));
        }
        Ok(Pipeline {
            decl,
            commands,
            line,
        })
    }

    fn parse_command(&mut self, cursor: &mut Cursor<'_>) -> Result<Command, TemplateError> {
        let line = cursor.line().max(1);
        if let Some(ActionKind::Ident(name)) = cursor.peek() {
            let name = name.clone();
            cursor.next();
            let mut args = Vec::new();
            while !cursor.at_end()
                && !matches!(cursor.peek(), Some(ActionKind::Pipe | ActionKind::RParen))
            {
                args.push(self.parse_operand(cursor)?);
            }
            Ok(Command::Func { name, args, line })
        } else {
            let expr = self.parse_operand(cursor)?;
            if !cursor.at_end()
                && !matches!(cursor.peek(), Some(ActionKind::Pipe | ActionKind::RParen))
            {
                return Err(TemplateError::parse(
                    cursor.line().max(line),
                    "can't give arguments to a non-function",
                ));
            }
            Ok(Command::Expr(expr))
        }
    }

    fn parse_operand(&mut self, cursor: &mut Cursor<'_>) -> Result<Expr, TemplateError> {
        let line = cursor.line().max(1);
        let Some(kind) = cursor.next().map(|token| token.kind.clone()) else {
            return Err(TemplateError::parse(line, "expected a value"));
        };
        let mut expr = match kind {
            ActionKind::Dot => Expr::Dot,
            ActionKind::Field(names) => Expr::Field {
                base: Box::new(Expr::Dot),
                names,
                line,
            },
            ActionKind::Variable(name) => Expr::Variable { name, line },
            ActionKind::Int(value) => Expr::Literal(Value::Int(value)),
            ActionKind::Float(value) => Expr::Literal(Value::Float(value)),
            ActionKind::Str(value) => Expr::Literal(Value::Str(value)),
            ActionKind::Char(value) => Expr::Literal(Value::Int(value)),
            ActionKind::Bool(value) => Expr::Literal(Value::Bool(value)),
            ActionKind::Nil => Expr::Literal(Value::Null),
            ActionKind::Ident(name) => Expr::Func {
                name,
                args: Vec::new(),
                line,
            },
            ActionKind::LParen => {
                self.enter_depth()?;
                let pipe = self.parse_pipeline(cursor, false, line)?;
                match cursor.next().map(|token| token.kind.clone()) {
                    Some(ActionKind::RParen) => {}
                    _ => {
                        return Err(TemplateError::parse(
                            line,
                            "missing ')' in parenthesized pipeline",
                        ));
                    }
                }
                self.leave_depth();
                Expr::Paren {
                    pipe: Box::new(pipe),
                    line,
                }
            }
            ActionKind::Pipe
            | ActionKind::RParen
            | ActionKind::ColonEq
            | ActionKind::Assign
            | ActionKind::Comma => {
                return Err(TemplateError::parse(line, "expected a value"));
            }
        };

        while let Some(ActionKind::Field(names)) = cursor.peek() {
            if cursor.peek_spaced() {
                break;
            }
            let names = names.clone();
            cursor.next();
            expr = Expr::Field {
                base: Box::new(expr),
                names,
                line,
            };
        }
        Ok(expr)
    }

    fn insert_template(
        &mut self,
        name: String,
        body: Vec<Node>,
        line: usize,
    ) -> Result<(), TemplateError> {
        if let Some(existing) = self.templates.get(&name)
            && !existing.is_empty()
        {
            return Err(TemplateError::parse(
                line,
                format!("multiple definition of template {name:?}"),
            ));
        }
        self.templates.insert(name, body);
        Ok(())
    }

    fn enter_depth(&mut self) -> Result<(), TemplateError> {
        self.depth += 1;
        if self.depth > MAX_PARSE_DEPTH {
            return Err(TemplateError::Limit {
                limit: "parse depth",
            });
        }
        Ok(())
    }

    fn leave_depth(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }
}

fn expect_only(
    tokens: &[ActionToken],
    expected: usize,
    line: usize,
    keyword: &str,
) -> Result<(), TemplateError> {
    if tokens.len() != expected {
        return Err(TemplateError::parse(
            line,
            format!("unexpected token after {{{{{keyword}}}}}"),
        ));
    }
    Ok(())
}

fn expect_cursor_end(cursor: &Cursor<'_>, line: usize) -> Result<(), TemplateError> {
    if cursor.at_end() {
        Ok(())
    } else {
        Err(TemplateError::parse(
            cursor.line().max(line),
            "unexpected token in action",
        ))
    }
}

fn expect_string(
    cursor: &mut Cursor<'_>,
    line: usize,
    what: &str,
) -> Result<String, TemplateError> {
    match cursor.next().map(|token| token.kind.clone()) {
        Some(ActionKind::Str(name)) => Ok(name),
        _ => Err(TemplateError::parse(
            line,
            format!("expected a string literal for the {what}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_control_flow() {
        let parsed = parse(
            "{{if .A}}a{{else if .B}}b{{else}}c{{end}}{{range $i, $v := .Items}}{{$i}}{{$v}}{{else}}empty{{end}}{{with .User}}{{.Name}}{{end}}",
        )
        .unwrap();
        assert_eq!(parsed.root.len(), 3);
        assert!(matches!(parsed.root[0], Node::If { .. }));
        assert!(matches!(parsed.root[1], Node::Range { .. }));
        assert!(matches!(parsed.root[2], Node::With { .. }));
    }

    #[test]
    fn parses_definitions_and_templates() {
        let parsed = parse(
            "{{define \"greeting\"}}Hello {{.}}{{end}}{{block \"body\" .}}default{{end}}{{template \"greeting\" .Name}}",
        )
        .unwrap();
        assert!(parsed.templates.contains_key("greeting"));
        assert!(parsed.templates.contains_key("body"));
        assert_eq!(parsed.root.len(), 2);
    }

    #[test]
    fn defers_missing_end_until_render() {
        let error = parse("{{if .A}}x").unwrap_err();
        assert!(matches!(error, TemplateError::Parse { .. }));
    }

    #[test]
    fn enforces_parse_depth() {
        let mut source = String::new();
        for _ in 0..=MAX_PARSE_DEPTH {
            source.push_str("{{if .}}");
        }
        source.push('x');
        for _ in 0..=MAX_PARSE_DEPTH {
            source.push_str("{{end}}");
        }
        let error = parse(&source).unwrap_err();
        assert!(matches!(error, TemplateError::Limit { .. }));
    }
}
