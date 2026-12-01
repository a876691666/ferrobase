//! Lexer for the Go `text/template` subset.
//!
//! The lexer separates literal text from actions and, inside an action,
//! produces a small token stream consumed by the parser. Trim markers and
//! comments are handled here because they affect surrounding text.

use crate::error::TemplateError;

/// A top-level token.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Token {
    /// Literal text outside an action.
    Text { text: String, line: usize },
    /// A complete `{{ ... }}` action.
    Action {
        tokens: Vec<ActionToken>,
        line: usize,
    },
}

/// One token inside an action.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ActionToken {
    /// Token kind.
    pub kind: ActionKind,
    /// 1-based source line.
    pub line: usize,
    /// Whether whitespace preceded this token inside the action. Field chaining
    /// (`$x.A`) is only legal when the field is adjacent.
    pub spaced: bool,
}

/// Token kinds inside an action.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ActionKind {
    /// Identifier, including keywords such as `if` and `end`.
    Ident(String),
    /// A chain of fields after a dot, for example `.User.Name`.
    Field(Vec<String>),
    /// A lone dot (the current value).
    Dot,
    /// A variable: `$` or `$name`.
    Variable(String),
    /// Integer literal.
    Int(i64),
    /// Float literal.
    Float(f64),
    /// Interpreted or raw string literal.
    Str(String),
    /// Character constant, already converted to its integer value.
    Char(i64),
    /// Boolean literal.
    Bool(bool),
    /// The `nil` literal.
    Nil,
    /// `|`
    Pipe,
    /// `(`
    LParen,
    /// `)`
    RParen,
    /// `:=`
    ColonEq,
    /// `=`
    Assign,
    /// `,`
    Comma,
}

/// Tokenizes template source.
pub(crate) fn lex(source: &str) -> Result<Vec<Token>, TemplateError> {
    let bytes = source.as_bytes();
    let line_starts = line_starts(source);
    let mut tokens = Vec::new();
    let mut cursor = 0usize;
    let mut text = String::new();
    let mut text_start = 0usize;
    let mut has_text = false;
    let mut trim_next = false;

    while cursor < bytes.len() {
        if bytes[cursor] == b'{' && bytes.get(cursor + 1) == Some(&b'{') {
            let action_line = line_at(&line_starts, cursor);
            let mut content_start = cursor + 2;
            let mut left_trim = false;
            if bytes.get(content_start) == Some(&b'-') {
                let next = bytes.get(content_start + 1).copied();
                if next.is_some_and(is_trim_space) {
                    left_trim = true;
                    content_start += 1;
                }
            }
            if left_trim {
                let trimmed = text.trim_end_matches(is_trim_space_char).len();
                text.truncate(trimmed);
            }
            if has_text && !text.is_empty() {
                tokens.push(Token::Text {
                    text: std::mem::take(&mut text),
                    line: line_at(&line_starts, text_start),
                });
            } else {
                text.clear();
            }
            has_text = false;

            // Comments are actions whose entire content is `/* ... */`.
            let mut probe = content_start;
            while probe < bytes.len() && is_trim_space(bytes[probe]) {
                probe += 1;
            }
            if source[probe..].starts_with("/*") {
                let close_offset = source[probe + 2..].find("*/").ok_or_else(|| {
                    TemplateError::parse(line_at(&line_starts, probe), "unclosed comment")
                })?;
                let after_comment = probe + 2 + close_offset + 2;
                let mut close = after_comment;
                while close < bytes.len() && is_trim_space(bytes[close]) {
                    close += 1;
                }
                let mut right_trim = false;
                if bytes.get(close) == Some(&b'-')
                    && bytes.get(close + 1) == Some(&b'}')
                    && bytes.get(close + 2) == Some(&b'}')
                {
                    right_trim = true;
                    close += 1;
                }
                if !(bytes.get(close) == Some(&b'}') && bytes.get(close + 1) == Some(&b'}')) {
                    return Err(TemplateError::parse(
                        line_at(&line_starts, close),
                        "comment must be the only content of an action",
                    ));
                }
                cursor = close + 2;
                trim_next = right_trim;
                continue;
            }

            let action_close = find_action_end(source, content_start, &line_starts)?;
            let mut content_end = action_close;
            let mut right_trim = false;
            if content_end > content_start && bytes[content_end - 1] == b'-' {
                // Go requires whitespace before the right trim marker, except
                // for the degenerate `{{-}}` action.
                if content_end - 1 == content_start || is_trim_space(bytes[content_end - 2]) {
                    right_trim = true;
                    content_end -= 1;
                }
            }
            let action_tokens = tokenize_action(source, content_start, content_end, &line_starts)?;
            tokens.push(Token::Action {
                tokens: action_tokens,
                line: action_line,
            });
            cursor = action_close + 2;
            trim_next = right_trim;
            continue;
        }

        let next_action = source[cursor..]
            .find("{{")
            .map_or(bytes.len(), |offset| cursor + offset);
        let mut chunk_start = cursor;
        let chunk_end = next_action;
        if trim_next {
            while chunk_start < chunk_end && is_trim_space(bytes[chunk_start]) {
                chunk_start += 1;
            }
            trim_next = false;
        }
        if chunk_start < chunk_end {
            if !has_text {
                text_start = chunk_start;
                has_text = true;
            }
            text.push_str(&source[chunk_start..chunk_end]);
        }
        cursor = next_action;
    }

    if has_text && !text.is_empty() {
        tokens.push(Token::Text {
            text,
            line: line_at(&line_starts, text_start),
        });
    }
    Ok(tokens)
}

fn find_action_end(
    source: &str,
    start: usize,
    line_starts: &[usize],
) -> Result<usize, TemplateError> {
    let bytes = source.as_bytes();
    let mut position = start;
    let mut quote: Option<u8> = None;
    while position < bytes.len() {
        let byte = bytes[position];
        match quote {
            Some(quote_byte) => {
                if (quote_byte == b'"' || quote_byte == b'\'') && byte == b'\\' {
                    position += 2;
                    continue;
                }
                if byte == quote_byte {
                    quote = None;
                }
                position += 1;
            }
            None => {
                if byte == b'"' || byte == b'\'' || byte == b'`' {
                    quote = Some(byte);
                    position += 1;
                } else if byte == b'}' && bytes.get(position + 1) == Some(&b'}') {
                    return Ok(position);
                } else {
                    position += 1;
                }
            }
        }
    }
    Err(TemplateError::parse(
        line_at(line_starts, start),
        "unclosed action",
    ))
}

fn tokenize_action(
    source: &str,
    start: usize,
    end: usize,
    line_starts: &[usize],
) -> Result<Vec<ActionToken>, TemplateError> {
    ActionLexer {
        content: &source[start..end],
        base: start,
        position: 0,
        line_starts,
    }
    .run()
}

struct ActionLexer<'a> {
    content: &'a str,
    base: usize,
    position: usize,
    line_starts: &'a [usize],
}

impl ActionLexer<'_> {
    fn run(mut self) -> Result<Vec<ActionToken>, TemplateError> {
        let mut tokens = Vec::new();
        while self.position < self.content.len() {
            let mut spaced = false;
            while self.peek_char().is_some_and(is_trim_space_char) {
                self.bump_char();
                spaced = true;
            }
            if self.position >= self.content.len() {
                break;
            }
            let start = self.position;
            let line = self.line();
            let kind = self.next_token()?;
            tokens.push(ActionToken { kind, line, spaced });
            debug_assert!(self.position > start);
        }
        Ok(tokens)
    }

    fn next_token(&mut self) -> Result<ActionKind, TemplateError> {
        let start = self.position;
        let byte = self.content.as_bytes()[self.position];
        match byte {
            b'|' => {
                self.position += 1;
                Ok(ActionKind::Pipe)
            }
            b'(' => {
                self.position += 1;
                Ok(ActionKind::LParen)
            }
            b')' => {
                self.position += 1;
                Ok(ActionKind::RParen)
            }
            b',' => {
                self.position += 1;
                Ok(ActionKind::Comma)
            }
            b'=' => {
                self.position += 1;
                Ok(ActionKind::Assign)
            }
            b':' => {
                if self.content.as_bytes().get(self.position + 1) == Some(&b'=') {
                    self.position += 2;
                    Ok(ActionKind::ColonEq)
                } else {
                    Err(self.error(start, "expected ':='"))
                }
            }
            b'"' => {
                self.position += 1;
                Ok(ActionKind::Str(self.lex_double_quoted(start)?))
            }
            b'`' => {
                self.position += 1;
                Ok(ActionKind::Str(self.lex_raw_string(start)?))
            }
            b'\'' => {
                self.position += 1;
                Ok(ActionKind::Char(self.lex_char(start)?))
            }
            b'$' => {
                self.position += 1;
                let mut name = String::from("$");
                while let Some(ch) = self.peek_char() {
                    if is_ident_continue(ch) {
                        name.push(ch);
                        self.bump_char();
                    } else {
                        break;
                    }
                }
                Ok(ActionKind::Variable(name))
            }
            b'.' => {
                // `.5` is a float; `.Name` is a field; `.` alone is dot.
                if self
                    .content
                    .as_bytes()
                    .get(self.position + 1)
                    .is_some_and(u8::is_ascii_digit)
                {
                    self.lex_number()
                } else {
                    self.lex_dot_or_field()
                }
            }
            byte if byte.is_ascii_digit() => self.lex_number(),
            b'+' | b'-' => {
                let next = self.content.as_bytes().get(self.position + 1).copied();
                if next.is_some_and(|byte| byte.is_ascii_digit()) {
                    self.lex_number()
                } else {
                    Err(self.error(start, "unexpected sign"))
                }
            }
            byte if is_ident_start_byte(byte) => {
                let mut name = String::new();
                while let Some(ch) = self.peek_char() {
                    if is_ident_continue(ch) {
                        name.push(ch);
                        self.bump_char();
                    } else {
                        break;
                    }
                }
                Ok(match name.as_str() {
                    "true" => ActionKind::Bool(true),
                    "false" => ActionKind::Bool(false),
                    "nil" => ActionKind::Nil,
                    _ => ActionKind::Ident(name),
                })
            }
            _ => {
                let ch = self.peek_char().unwrap_or('\0');
                Err(self.error(start, format!("unexpected character {ch:?}")))
            }
        }
    }

    fn lex_dot_or_field(&mut self) -> Result<ActionKind, TemplateError> {
        let start = self.position;
        let bytes = self.content.as_bytes();
        if bytes
            .get(self.position + 1)
            .is_some_and(|byte| *byte == b'.')
        {
            self.position += 1;
            return Ok(ActionKind::Dot);
        }
        if !bytes
            .get(self.position + 1)
            .is_some_and(|byte| is_ident_start_byte(*byte))
        {
            self.position += 1;
            return Ok(ActionKind::Dot);
        }
        let mut fields = Vec::new();
        while self.position < self.content.len() && bytes[self.position] == b'.' {
            self.position += 1;
            let field_start = self.position;
            while let Some(ch) = self.peek_char() {
                if is_ident_continue(ch) {
                    self.bump_char();
                } else {
                    break;
                }
            }
            if self.position == field_start {
                return Err(self.error(start, "expected field name after '.'"));
            }
            fields.push(self.content[field_start..self.position].to_owned());
            if bytes.get(self.position).is_some_and(|byte| *byte == b'.')
                && bytes
                    .get(self.position + 1)
                    .is_some_and(|byte| is_ident_start_byte(*byte))
            {
                continue;
            }
            break;
        }
        Ok(ActionKind::Field(fields))
    }

    fn lex_number(&mut self) -> Result<ActionKind, TemplateError> {
        let start = self.position;
        let bytes = self.content.as_bytes();
        let mut negative = false;
        if bytes[self.position] == b'+' || bytes[self.position] == b'-' {
            negative = bytes[self.position] == b'-';
            self.position += 1;
        }
        if self.position >= bytes.len() {
            return Err(self.error(start, "invalid number"));
        }

        let mut radix = 10u32;
        if bytes[self.position] == b'0' {
            match bytes.get(self.position + 1).copied() {
                Some(b'x' | b'X') => {
                    radix = 16;
                    self.position += 2;
                }
                Some(b'b' | b'B') => {
                    radix = 2;
                    self.position += 2;
                }
                Some(b'o' | b'O') => {
                    radix = 8;
                    self.position += 2;
                }
                _ => {}
            }
            if radix != 10 {
                let digits_start = self.position;
                while self.position < bytes.len()
                    && (digits_contains(bytes[self.position], radix)
                        || bytes[self.position] == b'_')
                {
                    self.position += 1;
                }
                if self.position == digits_start {
                    return Err(self.error(start, "invalid number"));
                }
                let digits: String = self.content[digits_start..self.position]
                    .chars()
                    .filter(|ch| *ch != '_')
                    .collect();
                let value = i64::from_str_radix(&digits, radix)
                    .map_err(|_| self.error(start, "integer literal out of range"))?;
                return Ok(ActionKind::Int(if negative { -value } else { value }));
            }
        }

        let mut is_float = false;
        while self.position < bytes.len()
            && (bytes[self.position].is_ascii_digit() || bytes[self.position] == b'_')
        {
            self.position += 1;
        }
        if self.position < bytes.len() && bytes[self.position] == b'.' {
            is_float = true;
            self.position += 1;
            while self.position < bytes.len()
                && (bytes[self.position].is_ascii_digit() || bytes[self.position] == b'_')
            {
                self.position += 1;
            }
        }
        if self.position < bytes.len()
            && (bytes[self.position] == b'e' || bytes[self.position] == b'E')
        {
            is_float = true;
            self.position += 1;
            if self.position < bytes.len()
                && (bytes[self.position] == b'+' || bytes[self.position] == b'-')
            {
                self.position += 1;
            }
            let exponent_start = self.position;
            while self.position < bytes.len()
                && (bytes[self.position].is_ascii_digit() || bytes[self.position] == b'_')
            {
                self.position += 1;
            }
            if self.position == exponent_start {
                return Err(self.error(start, "invalid number"));
            }
        }

        let literal: String = self.content[start..self.position]
            .chars()
            .filter(|ch| *ch != '_')
            .collect();
        if is_float || literal.contains('.') || literal.contains('e') || literal.contains('E') {
            let mut normalized = literal;
            if normalized.starts_with('+') {
                normalized.remove(0);
            }
            if normalized.ends_with('.') {
                normalized.push('0');
            }
            let value = normalized
                .parse::<f64>()
                .map_err(|_| self.error(start, "invalid float literal"))?;
            Ok(ActionKind::Float(value))
        } else {
            match literal.parse::<i64>() {
                Ok(value) => Ok(ActionKind::Int(value)),
                Err(_) => {
                    let value = literal
                        .parse::<f64>()
                        .map_err(|_| self.error(start, "integer literal out of range"))?;
                    Ok(ActionKind::Float(value))
                }
            }
        }
    }

    fn lex_double_quoted(&mut self, start: usize) -> Result<String, TemplateError> {
        let mut value = String::new();
        loop {
            match self.next_char() {
                Some('"') => return Ok(value),
                Some('\\') => value.push(self.lex_escape(start)?),
                Some('\n') => return Err(self.error(start, "unterminated string")),
                Some(ch) => value.push(ch),
                None => return Err(self.error(start, "unterminated string")),
            }
        }
    }

    fn lex_raw_string(&mut self, start: usize) -> Result<String, TemplateError> {
        let mut value = String::new();
        loop {
            match self.next_char() {
                Some('`') => return Ok(value),
                Some('\r') => {}
                Some(ch) => value.push(ch),
                None => return Err(self.error(start, "unterminated raw string")),
            }
        }
    }

    fn lex_char(&mut self, start: usize) -> Result<i64, TemplateError> {
        let ch = match self.next_char() {
            Some('\\') => self.lex_escape(start)?,
            Some(ch) if ch != '\'' && ch != '\n' => ch,
            _ => return Err(self.error(start, "invalid character constant")),
        };
        if self.next_char() != Some('\'') {
            return Err(self.error(start, "unterminated character constant"));
        }
        Ok(i64::from(u32::from(ch)))
    }

    fn lex_escape(&mut self, start: usize) -> Result<char, TemplateError> {
        let Some(ch) = self.next_char() else {
            return Err(self.error(start, "unterminated escape sequence"));
        };
        let value = match ch {
            'a' => '\u{7}',
            'b' => '\u{8}',
            'f' => '\u{c}',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'v' => '\u{b}',
            '\\' => '\\',
            '"' => '"',
            '\'' => '\'',
            'x' => self.lex_hex_char(2, start)?,
            'u' => self.lex_hex_char(4, start)?,
            'U' => self.lex_hex_char(8, start)?,
            '0'..='7' => {
                let mut digits = String::from(ch);
                for _ in 0..2 {
                    match self.peek_char() {
                        Some(next @ '0'..='7') => {
                            digits.push(next);
                            self.bump_char();
                        }
                        _ => break,
                    }
                }
                let code = u32::from_str_radix(&digits, 8)
                    .map_err(|_| self.error(start, "invalid octal escape"))?;
                char::from_u32(code).ok_or_else(|| self.error(start, "invalid escape sequence"))?
            }
            _ => return Err(self.error(start, "unknown escape sequence")),
        };
        Ok(value)
    }

    fn lex_hex_char(&mut self, digits: usize, start: usize) -> Result<char, TemplateError> {
        let mut value = 0u32;
        for _ in 0..digits {
            let Some(ch) = self.next_char() else {
                return Err(self.error(start, "unterminated escape sequence"));
            };
            let digit = ch
                .to_digit(16)
                .ok_or_else(|| self.error(start, "invalid hex escape"))?;
            value = value * 16 + digit;
        }
        char::from_u32(value).ok_or_else(|| self.error(start, "invalid escape sequence"))
    }

    fn peek_char(&self) -> Option<char> {
        self.content[self.position..].chars().next()
    }

    fn next_char(&mut self) -> Option<char> {
        let ch = self.peek_char()?;
        self.position += ch.len_utf8();
        Some(ch)
    }

    fn bump_char(&mut self) -> Option<char> {
        self.next_char()
    }

    fn line(&self) -> usize {
        line_at(self.line_starts, self.base + self.position)
    }

    fn error(&self, position: usize, message: impl Into<String>) -> TemplateError {
        TemplateError::parse(line_at(self.line_starts, self.base + position), message)
    }
}

/// Returns 1-based line numbers for every byte offset.
fn line_starts(source: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (index, byte) in source.bytes().enumerate() {
        if byte == b'\n' {
            starts.push(index + 1);
        }
    }
    starts
}

fn line_at(starts: &[usize], position: usize) -> usize {
    starts.partition_point(|start| *start <= position)
}

fn is_trim_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

fn is_trim_space_char(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\r' | '\n')
}

fn is_ident_start_byte(byte: u8) -> bool {
    byte == b'_' || byte.is_ascii_alphabetic()
}

fn is_ident_continue(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric()
}

fn digits_contains(byte: u8, radix: u32) -> bool {
    match radix {
        2 => matches!(byte, b'0' | b'1'),
        8 => matches!(byte, b'0'..=b'7'),
        16 => byte.is_ascii_hexdigit(),
        _ => byte.is_ascii_digit(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn actions(tokens: &[Token]) -> Vec<&[ActionToken]> {
        tokens
            .iter()
            .filter_map(|token| match token {
                Token::Action { tokens, .. } => Some(tokens.as_slice()),
                Token::Text { .. } => None,
            })
            .collect()
    }

    #[test]
    fn lexes_text_and_actions() {
        let tokens = lex("Hello {{.Name}}!").unwrap();
        assert_eq!(tokens.len(), 3);
        assert!(matches!(&tokens[0], Token::Text { text, .. } if text == "Hello "));
        assert!(matches!(&tokens[1], Token::Action { .. }));
        assert!(matches!(&tokens[2], Token::Text { text, .. } if text == "!"));
    }

    #[test]
    fn lexes_trim_markers() {
        let tokens = lex("a \n {{- .X -}} \n b").unwrap();
        assert!(matches!(&tokens[0], Token::Text { text, .. } if text == "a"));
        assert!(matches!(&tokens[2], Token::Text { text, .. } if text == "b"));
    }

    #[test]
    fn lexes_comments() {
        let tokens = lex("a{{/* ignored }} */}}b").unwrap();
        assert_eq!(tokens.len(), 2);
        assert!(matches!(&tokens[0], Token::Text { text, .. } if text == "a"));
        assert!(matches!(&tokens[1], Token::Text { text, .. } if text == "b"));
    }

    #[test]
    fn lexes_fields_variables_and_literals() {
        let tokens = lex(r#"{{$x.A.B "s" 42 3.5 true nil 'a'}}"#).unwrap();
        let actions = actions(&tokens);
        assert_eq!(actions.len(), 1);
        let kinds = actions[0]
            .iter()
            .map(|token| token.kind.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            vec![
                ActionKind::Variable("$x".into()),
                ActionKind::Field(vec!["A".into(), "B".into()]),
                ActionKind::Str("s".into()),
                ActionKind::Int(42),
                ActionKind::Float(3.5),
                ActionKind::Bool(true),
                ActionKind::Nil,
                ActionKind::Char(97),
            ]
        );
    }

    #[test]
    fn rejects_unclosed_action() {
        let error = lex("{{.Name").unwrap_err();
        assert!(matches!(error, TemplateError::Parse { .. }));
    }
}
