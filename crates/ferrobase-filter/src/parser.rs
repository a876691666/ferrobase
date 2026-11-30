//! Recursive-descent parser for the PocketBase filter DSL.
//!
//! Grammar (matching the observed behavior of PocketBase's `fexpr` scanner plus
//! the resolver grammar):
//!
//! ```text
//! filter     := or
//! or         := and ( "||" and )*
//! and        := primary ( "&&" primary )*
//! primary    := "(" or ")" | comparison
//! comparison := operand sign operand
//! operand    := identifier | string | number | "true" | "false" | "null"
//!             | macro | function "(" arguments ")"
//! ```
//!
//! `&&` binds tighter than `||`; both are left-associative. PocketBase emits a
//! flat SQL token stream and SQLite applies exactly that precedence, so the
//! resulting predicates are identical.

use crate::FilterError;
use crate::ast::{
    CompareOp, Comparison, FieldRef, Filter, FunctionCall, LogicalOp, MacroKind, MacroRef,
    Modifier, NumberLiteral, Operand, TimeMacro,
};
use crate::lexer::{Token, TokenKind, tokenize};

/// Maximum parenthesis/function nesting accepted by the parser.
///
/// PocketBase's `fexpr` scanner has no parenthesis-depth limit (only function
/// argument depth is capped at 3); the hard cap here only bounds recursion.
const MAX_NESTING: usize = 1024;

/// Maximum number of comparisons in a single filter.
///
/// PocketBase limits filters to 200 expressions by default; the library keeps a
/// higher hard cap so callers can raise their own limit without ever building an
/// unbounded recursion during rendering or display.
const MAX_COMPARISONS: usize = 1_000;

/// Maximum accepted input size (1 MiB), to bound tokenization work.
const MAX_INPUT_BYTES: usize = 1024 * 1024;

/// Parses a raw filter string into a [`Filter`].
pub(crate) fn parse_filter(input: &str) -> Result<Filter, FilterError> {
    if input.len() > MAX_INPUT_BYTES {
        return Err(FilterError::Unsupported(
            "filter expression exceeds the maximum input size",
        ));
    }
    let tokens = tokenize(input)?;
    let mut parser = Parser {
        tokens: &tokens,
        index: 0,
        comparisons: 0,
    };
    if parser.peek().kind == TokenKind::Eof {
        return Err(FilterError::Empty { offset: 0 });
    }
    let filter = parser.parse_or(0)?;
    let token = parser.peek();
    if token.kind != TokenKind::Eof {
        return Err(FilterError::UnexpectedToken {
            token: token.describe(),
            offset: token.offset,
        });
    }
    Ok(filter)
}

/// A modifier before its optional arguments have been parsed.
#[derive(Debug, Clone)]
enum ModifierSpec {
    None,
    Named(Modifier, usize),
    Excerpt(usize),
}

/// The identifier part of an operand.
#[derive(Debug, Clone)]
enum RefKind {
    Field(Vec<String>),
    Macro(MacroKind),
}

/// A parsed identifier/macro that still needs its modifier completed.
#[derive(Debug, Clone)]
struct RefDraft {
    kind: RefKind,
    modifier: ModifierSpec,
    offset: usize,
}

impl RefDraft {
    fn into_operand(self, modifier: Option<Modifier>) -> Operand {
        match self.kind {
            RefKind::Field(path) => Operand::Field(FieldRef {
                path,
                modifier,
                offset: self.offset,
            }),
            RefKind::Macro(kind) => Operand::Macro(MacroRef {
                kind,
                modifier,
                offset: self.offset,
            }),
        }
    }
}

struct Parser<'a> {
    tokens: &'a [Token],
    index: usize,
    comparisons: usize,
}

impl Parser<'_> {
    fn peek(&self) -> &Token {
        // The token vector always ends with `Eof` and `index` never advances
        // past it, so the index is always in bounds.
        &self.tokens[self.index]
    }

    fn advance(&mut self) -> Token {
        let token = self.peek().clone();
        if token.kind != TokenKind::Eof {
            self.index += 1;
        }
        token
    }

    fn check_depth(&self, depth: usize) -> Result<(), FilterError> {
        if depth > MAX_NESTING {
            return Err(FilterError::Syntax {
                message: format!("expression nesting exceeds the maximum of {MAX_NESTING}"),
                offset: self.peek().offset,
            });
        }
        Ok(())
    }

    fn parse_or(&mut self, depth: usize) -> Result<Filter, FilterError> {
        self.check_depth(depth)?;
        let mut left = self.parse_and(depth)?;
        while self.peek().kind == TokenKind::Join && self.peek().text == "||" {
            self.advance();
            let right = self.parse_and(depth)?;
            left = Filter::Logical {
                op: LogicalOp::Or,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_and(&mut self, depth: usize) -> Result<Filter, FilterError> {
        let mut left = self.parse_primary(depth)?;
        while self.peek().kind == TokenKind::Join && self.peek().text == "&&" {
            self.advance();
            let right = self.parse_primary(depth)?;
            left = Filter::Logical {
                op: LogicalOp::And,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_primary(&mut self, depth: usize) -> Result<Filter, FilterError> {
        if self.peek().kind == TokenKind::LParen {
            self.advance();
            if self.peek().kind == TokenKind::RParen {
                return Err(FilterError::Empty {
                    offset: self.peek().offset,
                });
            }
            let inner = match self.parse_or(depth + 1) {
                Ok(inner) => inner,
                // Go's scanner treats an unterminated group as a dedicated
                // error (`invalid formatted group - missing N closing
                // bracket(s)`), not as an incomplete expression.
                Err(FilterError::UnexpectedEnd { offset }) => {
                    return Err(FilterError::Syntax {
                        message: format!(
                            "invalid formatted group - missing {} closing bracket(s)",
                            depth + 1
                        ),
                        offset,
                    });
                }
                Err(error) => return Err(error),
            };
            if self.peek().kind != TokenKind::RParen {
                let token = self.peek().clone();
                return Err(match token.kind {
                    TokenKind::Eof => FilterError::Syntax {
                        message: format!(
                            "invalid formatted group - missing {} closing bracket(s)",
                            depth + 1
                        ),
                        offset: token.offset,
                    },
                    _ => FilterError::UnexpectedToken {
                        token: token.describe(),
                        offset: token.offset,
                    },
                });
            }
            self.advance();
            return Ok(inner);
        }
        self.parse_comparison(depth)
    }

    fn parse_comparison(&mut self, depth: usize) -> Result<Filter, FilterError> {
        let left = self.parse_operand(depth)?;
        if self.peek().kind != TokenKind::Sign {
            let token = self.peek().clone();
            return Err(match token.kind {
                TokenKind::Eof => FilterError::UnexpectedEnd {
                    offset: token.offset,
                },
                _ => FilterError::Syntax {
                    message: format!("expected an operator, found `{}`", token.describe()),
                    offset: token.offset,
                },
            });
        }
        let op_token = self.advance();
        let Some(op) = CompareOp::from_symbol(&op_token.text) else {
            return Err(FilterError::Syntax {
                message: format!("unsupported operator `{}`", op_token.text),
                offset: op_token.offset,
            });
        };
        self.comparisons += 1;
        if self.comparisons > MAX_COMPARISONS {
            return Err(FilterError::Syntax {
                message: format!(
                    "filter expression exceeds the maximum of {MAX_COMPARISONS} comparisons"
                ),
                offset: op_token.offset,
            });
        }
        let right = self.parse_operand(depth)?;
        Ok(Filter::Comparison(Box::new(Comparison {
            left,
            op,
            right,
            offset: op_token.offset,
        })))
    }

    fn parse_operand(&mut self, depth: usize) -> Result<Operand, FilterError> {
        let token = self.peek().clone();
        match token.kind {
            TokenKind::Text => {
                self.advance();
                Ok(Operand::String(token.text))
            }
            TokenKind::Number => {
                self.advance();
                Ok(Operand::Number(NumberLiteral::new(token.text)))
            }
            TokenKind::True => {
                self.advance();
                Ok(Operand::Bool {
                    value: true,
                    offset: token.offset,
                })
            }
            TokenKind::False => {
                self.advance();
                Ok(Operand::Bool {
                    value: false,
                    offset: token.offset,
                })
            }
            TokenKind::Null => {
                self.advance();
                Ok(Operand::Null {
                    offset: token.offset,
                })
            }
            TokenKind::Ident => {
                self.advance();
                self.parse_ident_operand(&token, depth)
            }
            TokenKind::Eof => Err(FilterError::UnexpectedEnd {
                offset: token.offset,
            }),
            _ => Err(FilterError::UnexpectedToken {
                token: token.describe(),
                offset: token.offset,
            }),
        }
    }

    fn parse_ident_operand(&mut self, token: &Token, depth: usize) -> Result<Operand, FilterError> {
        let mut is_macro = token.text.starts_with('@');
        let draft = if is_macro {
            match parse_macro_draft(token) {
                Ok(draft) => draft,
                // `fexpr` has no macro vocabulary: `@foo` is just an
                // identifier token and the *resolver* rejects it with
                // `failed to resolve field "@foo"`. Keep it as a field
                // operand so the resolver (and the logged detail) matches.
                Err(FilterError::InvalidMacro { .. }) => {
                    is_macro = false;
                    parse_field_draft(token)?
                }
                Err(error) => return Err(error),
            }
        } else {
            parse_field_draft(token)?
        };
        let has_paren = self.peek().kind == TokenKind::LParen;
        match draft.modifier.clone() {
            ModifierSpec::None if has_paren => {
                if is_macro {
                    return Err(FilterError::Syntax {
                        message: format!("unexpected `(` after macro `{}`", token.text),
                        offset: self.peek().offset,
                    });
                }
                self.parse_function(&token.text, token.offset, depth)
            }
            ModifierSpec::Excerpt(offset) => {
                if !has_paren {
                    return Err(FilterError::Syntax {
                        message: "the `excerpt` modifier expects `(max[, ellipsis])`".to_string(),
                        offset,
                    });
                }
                let modifier = self.parse_excerpt_args()?;
                Ok(draft.into_operand(Some(modifier)))
            }
            ModifierSpec::Named(_, offset) if has_paren => Err(FilterError::Syntax {
                message: "unexpected `(` after a field modifier".to_string(),
                offset,
            }),
            ModifierSpec::None => Ok(draft.into_operand(None)),
            ModifierSpec::Named(modifier, _) => Ok(draft.into_operand(Some(modifier))),
        }
    }

    fn parse_function(
        &mut self,
        name: &str,
        offset: usize,
        depth: usize,
    ) -> Result<Operand, FilterError> {
        self.advance(); // `(`
        let mut args = Vec::new();
        if self.peek().kind == TokenKind::RParen {
            self.advance();
            return Ok(Operand::Function(FunctionCall {
                name: name.to_string(),
                args,
                offset,
            }));
        }
        loop {
            let arg = self.parse_operand(depth + 1)?;
            args.push(arg);
            match self.peek().kind {
                TokenKind::Comma => {
                    let comma = self.advance();
                    if self.peek().kind == TokenKind::RParen {
                        return Err(FilterError::Syntax {
                            message: "expected an operand after `,`".to_string(),
                            offset: comma.offset + 1,
                        });
                    }
                }
                TokenKind::RParen => {
                    self.advance();
                    break;
                }
                TokenKind::Eof => {
                    return Err(FilterError::UnexpectedEnd {
                        offset: self.peek().offset,
                    });
                }
                _ => {
                    let token = self.peek().clone();
                    return Err(FilterError::Syntax {
                        message: format!(
                            "expected `,` or `)` in function arguments, found `{}`",
                            token.describe()
                        ),
                        offset: token.offset,
                    });
                }
            }
        }
        Ok(Operand::Function(FunctionCall {
            name: name.to_string(),
            args,
            offset,
        }))
    }

    fn parse_excerpt_args(&mut self) -> Result<Modifier, FilterError> {
        self.advance(); // `(`
        let token = self.peek().clone();
        if token.kind != TokenKind::Number || token.text.contains('.') {
            return Err(FilterError::Syntax {
                message: "the first `excerpt` argument must be a positive integer".to_string(),
                offset: token.offset,
            });
        }
        self.advance();
        let Ok(max) = token.text.parse::<u32>() else {
            return Err(FilterError::Syntax {
                message: "the first `excerpt` argument must be a positive integer".to_string(),
                offset: token.offset,
            });
        };
        if max == 0 {
            return Err(FilterError::Syntax {
                message: "the `excerpt` max argument must be greater than zero".to_string(),
                offset: token.offset,
            });
        }
        let mut ellipsis = None;
        if self.peek().kind == TokenKind::Comma {
            self.advance();
            let arg = self.peek().clone();
            match arg.kind {
                TokenKind::Text => {
                    self.advance();
                    ellipsis = Some(arg.text);
                }
                TokenKind::True => {
                    self.advance();
                    ellipsis = Some("\u{2026}".to_string());
                }
                TokenKind::False => {
                    self.advance();
                    ellipsis = None;
                }
                _ => {
                    return Err(FilterError::Syntax {
                        message: "the second `excerpt` argument must be a string or a boolean"
                            .to_string(),
                        offset: arg.offset,
                    });
                }
            }
        }
        if self.peek().kind != TokenKind::RParen {
            let token = self.peek().clone();
            return Err(match token.kind {
                TokenKind::Eof => FilterError::UnexpectedEnd {
                    offset: token.offset,
                },
                _ => FilterError::Syntax {
                    message: "expected `)` after the `excerpt` arguments".to_string(),
                    offset: token.offset,
                },
            });
        }
        self.advance();
        Ok(Modifier::Excerpt { max, ellipsis })
    }
}

/// Splits a dotted identifier into segments and their byte offsets.
fn split_segments(text: &str, base: usize) -> Result<Vec<(String, usize)>, FilterError> {
    let mut segments = Vec::new();
    let mut offset = base;
    for part in text.split('.') {
        if part.is_empty() {
            return Err(FilterError::Syntax {
                message: format!("empty path segment in identifier `{text}`"),
                offset,
            });
        }
        segments.push((part.to_string(), offset));
        offset += part.len() + 1;
    }
    Ok(segments)
}

/// Splits `name:modifier` and validates the modifier name.
fn split_modifier(segment: &str, offset: usize) -> Result<(String, ModifierSpec), FilterError> {
    let mut pieces = segment.split(':');
    let name = pieces.next().unwrap_or_default();
    let Some(modifier) = pieces.next() else {
        return Ok((name.to_string(), ModifierSpec::None));
    };
    if pieces.next().is_some() {
        return Err(FilterError::Syntax {
            message: format!("invalid modifier sequence in `{segment}`"),
            offset,
        });
    }
    if name.is_empty() {
        return Err(FilterError::Syntax {
            message: "field modifier without a field name".to_string(),
            offset,
        });
    }
    let modifier_offset = offset + name.len() + 1;
    let spec = match modifier {
        "lower" => ModifierSpec::Named(Modifier::Lower, modifier_offset),
        "upper" => ModifierSpec::Named(Modifier::Upper, modifier_offset),
        "each" => ModifierSpec::Named(Modifier::Each, modifier_offset),
        "length" => ModifierSpec::Named(Modifier::Length, modifier_offset),
        "isset" => ModifierSpec::Named(Modifier::Isset, modifier_offset),
        "changed" => ModifierSpec::Named(Modifier::Changed, modifier_offset),
        "excerpt" => ModifierSpec::Excerpt(modifier_offset),
        other => {
            return Err(FilterError::UnknownModifier {
                modifier: other.to_string(),
                offset: modifier_offset,
            });
        }
    };
    Ok((name.to_string(), spec))
}

fn parse_field_draft(token: &Token) -> Result<RefDraft, FilterError> {
    let segments = split_segments(&token.text, token.offset)?;
    let Some((last_text, last_offset)) = segments.last() else {
        return Err(FilterError::Syntax {
            message: format!("invalid identifier `{}`", token.text),
            offset: token.offset,
        });
    };
    for (segment, offset) in &segments[..segments.len() - 1] {
        if segment.contains(':') {
            return Err(FilterError::Syntax {
                message: "field modifiers are only allowed on the last path segment".to_string(),
                offset: *offset,
            });
        }
    }
    let (name, modifier) = split_modifier(last_text, *last_offset)?;
    let mut path: Vec<String> = segments[..segments.len() - 1]
        .iter()
        .map(|(segment, _)| segment.clone())
        .collect();
    path.push(name);
    Ok(RefDraft {
        kind: RefKind::Field(path),
        modifier,
        offset: token.offset,
    })
}

fn parse_macro_draft(token: &Token) -> Result<RefDraft, FilterError> {
    let segments = split_segments(&token.text, token.offset)?;
    if segments.len() == 1 {
        let Some((segment, offset)) = segments.first() else {
            return Err(FilterError::InvalidMacro {
                literal: token.text.clone(),
                offset: token.offset,
            });
        };
        let (name, modifier) = split_modifier(segment, *offset)?;
        if let Some(time) = TimeMacro::from_name(&name) {
            return Ok(RefDraft {
                kind: RefKind::Macro(MacroKind::Time(time)),
                modifier,
                offset: token.offset,
            });
        }
        return Err(FilterError::InvalidMacro {
            literal: token.text.clone(),
            offset: *offset,
        });
    }
    match segments[0].0.as_str() {
        "@request" => parse_request_macro(token, &segments),
        "@collection" => parse_collection_macro(token, &segments),
        _ => Err(FilterError::InvalidMacro {
            literal: token.text.clone(),
            offset: token.offset,
        }),
    }
}

fn parse_request_macro(
    token: &Token,
    segments: &[(String, usize)],
) -> Result<RefDraft, FilterError> {
    let (root, modifier, path) = if segments.len() == 2 {
        let (name, modifier) = split_modifier(&segments[1].0, segments[1].1)?;
        (name, modifier, Vec::new())
    } else {
        if segments[1].0.contains(':') {
            return Err(FilterError::InvalidMacro {
                literal: token.text.clone(),
                offset: segments[1].1,
            });
        }
        let Some((last_text, last_offset)) = segments.last() else {
            return Err(FilterError::InvalidMacro {
                literal: token.text.clone(),
                offset: token.offset,
            });
        };
        let (name, modifier) = split_modifier(last_text, *last_offset)?;
        let mut path = Vec::new();
        for (segment, offset) in &segments[2..segments.len() - 1] {
            if segment.contains(':') {
                return Err(FilterError::Syntax {
                    message: "field modifiers are only allowed on the last path segment"
                        .to_string(),
                    offset: *offset,
                });
            }
            path.push(segment.clone());
        }
        path.push(name);
        (segments[1].0.clone(), modifier, path)
    };
    match root.as_str() {
        "context" | "method" => {
            if !path.is_empty() {
                return Err(FilterError::InvalidMacro {
                    literal: token.text.clone(),
                    offset: token.offset,
                });
            }
        }
        "auth" | "body" | "query" | "headers" => {
            if path.is_empty() {
                return Err(FilterError::InvalidMacro {
                    literal: token.text.clone(),
                    offset: token.offset,
                });
            }
        }
        _ => {
            return Err(FilterError::InvalidMacro {
                literal: token.text.clone(),
                offset: token.offset,
            });
        }
    }
    Ok(RefDraft {
        kind: RefKind::Macro(MacroKind::Request { root, path }),
        modifier,
        offset: token.offset,
    })
}

fn parse_collection_macro(
    token: &Token,
    segments: &[(String, usize)],
) -> Result<RefDraft, FilterError> {
    if segments.len() < 3 {
        return Err(FilterError::InvalidMacro {
            literal: token.text.clone(),
            offset: token.offset,
        });
    }
    let (collection_spec, collection_offset) = &segments[1];
    let mut pieces = collection_spec.split(':');
    let collection = pieces.next().unwrap_or_default();
    let alias = match pieces.next() {
        Some(alias) => {
            if alias.is_empty() || pieces.next().is_some() {
                return Err(FilterError::InvalidMacro {
                    literal: token.text.clone(),
                    offset: *collection_offset,
                });
            }
            Some(alias.to_string())
        }
        None => None,
    };
    if collection.is_empty() {
        return Err(FilterError::InvalidMacro {
            literal: token.text.clone(),
            offset: *collection_offset,
        });
    }
    let Some((last_text, last_offset)) = segments.last() else {
        return Err(FilterError::InvalidMacro {
            literal: token.text.clone(),
            offset: token.offset,
        });
    };
    let (name, modifier) = split_modifier(last_text, *last_offset)?;
    let mut path = Vec::new();
    for (segment, offset) in &segments[2..segments.len() - 1] {
        if segment.contains(':') {
            return Err(FilterError::Syntax {
                message: "field modifiers are only allowed on the last path segment".to_string(),
                offset: *offset,
            });
        }
        path.push(segment.clone());
    }
    path.push(name);
    Ok(RefDraft {
        kind: RefKind::Macro(MacroKind::Collection {
            collection: collection.to_string(),
            alias,
            path,
        }),
        modifier,
        offset: token.offset,
    })
}
