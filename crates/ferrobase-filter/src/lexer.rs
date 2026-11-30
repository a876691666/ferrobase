//! Lexical scanner for the PocketBase filter DSL.
//!
//! The token set mirrors PocketBase's `fexpr` scanner: identifiers may contain
//! dots and colons, strings use single or double quotes with backslash escapes,
//! numbers are integer/float literals (optionally negative, no exponent), and
//! `//` starts a line comment.
//!
//! This module is private; every behavior is exercised through [`crate::parse`].

use crate::FilterError;

/// Token categories produced by [`tokenize`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenKind {
    /// Identifier, field path or macro.
    Ident,
    /// Quoted string literal (unescaped).
    Text,
    /// Numeric literal.
    Number,
    /// Comparison operator.
    Sign,
    /// Logical join (`&&` / `||`).
    Join,
    /// `(`
    LParen,
    /// `)`
    RParen,
    /// `,`
    Comma,
    /// `true`
    True,
    /// `false`
    False,
    /// `null`
    Null,
    /// End of input.
    Eof,
}

/// A single token with its byte offset in the original filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Token {
    pub kind: TokenKind,
    pub text: String,
    pub offset: usize,
}

impl Token {
    /// Human readable token description used in error messages.
    pub fn describe(&self) -> String {
        match self.kind {
            TokenKind::Eof => "end of input".to_string(),
            TokenKind::Text => format!("'{}'", self.text),
            _ => self.text.clone(),
        }
    }
}

const SIGN_SYMBOLS: [&str; 16] = [
    "=", "!=", ">", ">=", "<", "<=", "~", "!~", "?=", "?!=", "?>", "?>=", "?<", "?<=", "?~", "?!~",
];

/// Tokenizes a filter expression.
pub(crate) fn tokenize(input: &str) -> Result<Vec<Token>, FilterError> {
    Lexer { input, pos: 0 }.run()
}

struct Lexer<'a> {
    input: &'a str,
    pos: usize,
}

impl Lexer<'_> {
    fn run(mut self) -> Result<Vec<Token>, FilterError> {
        let mut tokens = Vec::new();
        loop {
            self.skip_ignored()?;
            let offset = self.pos;
            let Some(ch) = self.peek() else {
                tokens.push(Token {
                    kind: TokenKind::Eof,
                    text: String::new(),
                    offset,
                });
                break;
            };
            let token = match ch {
                '(' => {
                    self.bump();
                    self.simple(TokenKind::LParen, "(", offset)
                }
                ')' => {
                    self.bump();
                    self.simple(TokenKind::RParen, ")", offset)
                }
                ',' => {
                    self.bump();
                    self.simple(TokenKind::Comma, ",", offset)
                }
                '\'' | '"' => self.scan_text()?,
                '=' | '?' | '!' | '>' | '<' | '~' => self.scan_sign()?,
                '&' | '|' => self.scan_join()?,
                '-' | '0'..='9' => self.scan_number()?,
                ch if is_identifier_start(ch) => self.scan_identifier()?,
                other => {
                    return Err(FilterError::UnexpectedCharacter {
                        character: other.to_string(),
                        offset,
                    });
                }
            };
            tokens.push(token);
        }
        Ok(tokens)
    }

    fn simple(&self, kind: TokenKind, text: &str, offset: usize) -> Token {
        Token {
            kind,
            text: text.to_string(),
            offset,
        }
    }

    fn peek(&self) -> Option<char> {
        self.input[self.pos..].chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    /// Skips whitespace and `//` line comments.
    fn skip_ignored(&mut self) -> Result<(), FilterError> {
        loop {
            while matches!(self.peek(), Some(' ' | '\t' | '\n')) {
                self.bump();
            }
            if self.peek() != Some('/') {
                return Ok(());
            }
            let offset = self.pos;
            self.bump();
            if self.peek() != Some('/') {
                return Err(FilterError::Syntax {
                    message: "invalid comment; expected `//`".to_string(),
                    offset,
                });
            }
            self.bump();
            while let Some(ch) = self.peek() {
                if ch == '\n' {
                    break;
                }
                self.bump();
            }
        }
    }

    fn scan_text(&mut self) -> Result<Token, FilterError> {
        let offset = self.pos;
        let Some(quote) = self.bump() else {
            return Err(FilterError::UnexpectedEnd { offset });
        };
        let mut text = String::new();
        let mut escaped = false;
        let mut closed = false;
        while let Some(ch) = self.bump() {
            if escaped {
                escaped = false;
                match ch {
                    'n' => text.push('\n'),
                    't' => text.push('\t'),
                    'r' => text.push('\r'),
                    '\\' | '\'' | '"' => text.push(ch),
                    other => {
                        text.push('\\');
                        text.push(other);
                    }
                }
            } else if ch == '\\' {
                escaped = true;
            } else if ch == quote {
                closed = true;
                break;
            } else {
                text.push(ch);
            }
        }
        if !closed {
            return Err(FilterError::UnterminatedString {
                // Go's scanner keeps the consumed literal (including the
                // opening quote) in `Token.Literal`.
                literal: self.input[offset..].to_owned(),
                offset,
            });
        }
        Ok(Token {
            kind: TokenKind::Text,
            text,
            offset,
        })
    }

    fn scan_sign(&mut self) -> Result<Token, FilterError> {
        let offset = self.pos;
        while matches!(self.peek(), Some('=' | '?' | '!' | '>' | '<' | '~')) {
            self.bump();
        }
        let text = &self.input[offset..self.pos];
        if !SIGN_SYMBOLS.contains(&text) {
            return Err(FilterError::Syntax {
                message: format!("invalid operator `{text}`"),
                offset,
            });
        }
        Ok(Token {
            kind: TokenKind::Sign,
            text: text.to_string(),
            offset,
        })
    }

    fn scan_join(&mut self) -> Result<Token, FilterError> {
        let offset = self.pos;
        while matches!(self.peek(), Some('&' | '|')) {
            self.bump();
        }
        let text = &self.input[offset..self.pos];
        if text != "&&" && text != "||" {
            return Err(FilterError::Syntax {
                message: format!("invalid join operator `{text}`; expected `&&` or `||`"),
                offset,
            });
        }
        Ok(Token {
            kind: TokenKind::Join,
            text: text.to_string(),
            offset,
        })
    }

    fn scan_number(&mut self) -> Result<Token, FilterError> {
        let offset = self.pos;
        if self.peek() == Some('-') {
            self.bump();
        }
        let mut had_dot = false;
        while let Some(ch) = self.peek() {
            if ch.is_ascii_digit() {
                self.bump();
            } else if ch == '.' && !had_dot {
                had_dot = true;
                self.bump();
            } else {
                break;
            }
        }
        let text = &self.input[offset..self.pos];
        if text == "-" || text.ends_with('.') {
            return Err(FilterError::InvalidNumber {
                literal: text.to_string(),
                offset,
            });
        }
        Ok(Token {
            kind: TokenKind::Number,
            text: text.to_string(),
            offset,
        })
    }

    fn scan_identifier(&mut self) -> Result<Token, FilterError> {
        let offset = self.pos;
        // The caller guarantees an identifier start character is available.
        let Some(first) = self.bump() else {
            return Err(FilterError::UnexpectedEnd { offset });
        };
        while let Some(ch) = self.peek() {
            if ch.is_ascii_alphabetic() || ch.is_ascii_digit() || matches!(ch, '_' | '.' | ':') {
                self.bump();
            } else {
                break;
            }
        }
        let text = &self.input[offset..self.pos];
        let single_special = text.len() == 1 && matches!(first, '@' | '_' | '#');
        if text.ends_with('.') || text.ends_with(':') || single_special {
            return Err(FilterError::Syntax {
                message: format!("invalid identifier `{text}`"),
                offset,
            });
        }
        let kind = if text.contains('.') || text.contains(':') {
            TokenKind::Ident
        } else if text.eq_ignore_ascii_case("true") {
            TokenKind::True
        } else if text.eq_ignore_ascii_case("false") {
            TokenKind::False
        } else if text.eq_ignore_ascii_case("null") {
            TokenKind::Null
        } else {
            TokenKind::Ident
        };
        Ok(Token {
            kind,
            text: text.to_string(),
            offset,
        })
    }
}

fn is_identifier_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || matches!(ch, '@' | '_' | '#')
}
