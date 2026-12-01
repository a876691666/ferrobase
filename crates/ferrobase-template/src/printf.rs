//! `printf`-style formatting for the template subset.

use crate::MAX_OUTPUT_BYTES;
use crate::error::TemplateError;
use crate::value::{Value, format_float_fixed, quote_go};

#[derive(Debug, Default, Clone, Copy)]
struct Flags {
    left: bool,
    zero: bool,
    plus: bool,
    space: bool,
    #[allow(dead_code)]
    hash: bool,
}

/// Formats a `printf` call.
pub(crate) fn format(args: &[Value]) -> Result<Value, TemplateError> {
    let Some(format) = args.first() else {
        return Err(TemplateError::message(
            "printf: missing format string argument",
        ));
    };
    let format = match format {
        Value::Str(format) | Value::Html(format) => format,
        _ => {
            return Err(TemplateError::message(
                "printf: first argument must be a string",
            ));
        }
    };

    let characters: Vec<char> = format.chars().collect();
    let mut out = String::new();
    let mut argument = 1usize;
    let mut index = 0usize;
    while index < characters.len() {
        if characters[index] != '%' {
            out.push(characters[index]);
            index += 1;
            continue;
        }
        index += 1;
        if index >= characters.len() {
            out.push('%');
            break;
        }
        if characters[index] == '%' {
            out.push('%');
            index += 1;
            continue;
        }

        let mut flags = Flags::default();
        while index < characters.len() {
            match characters[index] {
                '-' => flags.left = true,
                '0' => flags.zero = true,
                '+' => flags.plus = true,
                ' ' => flags.space = true,
                '#' => flags.hash = true,
                _ => break,
            }
            index += 1;
        }

        let width = if characters.get(index) == Some(&'*') {
            index += 1;
            let value = args
                .get(argument)
                .ok_or_else(|| TemplateError::message("printf: missing width argument"))?;
            argument += 1;
            let width = value
                .as_int()
                .ok_or_else(|| TemplateError::message("printf: width must be an integer"))?;
            if width < 0 {
                flags.left = true;
                Some(limit_number(width.unsigned_abs())?)
            } else {
                Some(limit_number(width as u64)?)
            }
        } else {
            let start = index;
            while index < characters.len() && characters[index].is_ascii_digit() {
                index += 1;
            }
            if index > start {
                Some(limit_number(parse_number(&characters[start..index])?)?)
            } else {
                None
            }
        };

        let precision = if characters.get(index) == Some(&'.') {
            index += 1;
            if characters.get(index) == Some(&'*') {
                index += 1;
                let value = args
                    .get(argument)
                    .ok_or_else(|| TemplateError::message("printf: missing precision argument"))?;
                argument += 1;
                let precision = value.as_int().ok_or_else(|| {
                    TemplateError::message("printf: precision must be an integer")
                })?;
                if precision < 0 {
                    None
                } else {
                    Some(limit_number(precision as u64)?)
                }
            } else {
                let start = index;
                while index < characters.len() && characters[index].is_ascii_digit() {
                    index += 1;
                }
                if index == start {
                    Some(0)
                } else {
                    Some(limit_number(parse_number(&characters[start..index])?)?)
                }
            }
        } else {
            None
        };

        let Some(&verb) = characters.get(index) else {
            return Err(TemplateError::message("printf: missing verb"));
        };
        index += 1;

        let value = args.get(argument).cloned();
        if value.is_some() {
            argument += 1;
        }
        out.push_str(&format_verb(verb, value.as_ref(), flags, width, precision)?);
        if out.len() > MAX_OUTPUT_BYTES {
            return Err(TemplateError::Limit {
                limit: "output cap",
            });
        }
    }
    if argument < args.len() {
        let extras = args[argument..]
            .iter()
            .map(format_extra)
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!("%!(EXTRA {extras})"));
    }
    if out.len() > MAX_OUTPUT_BYTES {
        return Err(TemplateError::Limit {
            limit: "output cap",
        });
    }
    Ok(Value::Str(out))
}

fn format_verb(
    verb: char,
    value: Option<&Value>,
    flags: Flags,
    width: Option<usize>,
    precision: Option<usize>,
) -> Result<String, TemplateError> {
    let Some(value) = value else {
        return Ok(format!("%!{verb}(MISSING)"));
    };
    // Go's fmt applies a non-`%v` verb element-wise to slices.
    if verb != 'v'
        && let Value::List(items) = value
    {
        let mut parts = Vec::with_capacity(items.len());
        for item in items {
            parts.push(format_verb(verb, Some(item), flags, width, precision)?);
        }
        return Ok(format!("[{}]", parts.join(" ")));
    }
    let rendered = match verb {
        'v' => {
            let mut text = value.to_fmt_string();
            if let Some(precision) = precision {
                text = truncate_chars(&text, precision);
            }
            pad_text(&text, width, flags.left)
        }
        's' => match value {
            Value::Str(text) | Value::Html(text) => {
                let text = match precision {
                    Some(precision) => truncate_chars(text, precision),
                    None => text.clone(),
                };
                pad_text(&text, width, flags.left)
            }
            _ => return Ok(marker(verb, value)),
        },
        'd' => match value {
            Value::Int(number) => {
                let text = signed_number(*number, flags);
                pad_numeric(&text, width, flags.zero, flags.left)
            }
            _ => return Ok(marker(verb, value)),
        },
        't' => match value {
            Value::Bool(boolean) => {
                pad_text(if *boolean { "true" } else { "false" }, width, flags.left)
            }
            _ => return Ok(marker(verb, value)),
        },
        'f' => match value {
            Value::Float(number) => {
                let precision = precision.unwrap_or(6);
                let text = format_float_fixed(*number, precision);
                let text = signed_float(&text, *number, flags);
                pad_numeric(&text, width, flags.zero, flags.left)
            }
            _ => return Ok(marker(verb, value)),
        },
        'q' => match value {
            Value::Str(text) | Value::Html(text) => pad_text(&quote_go(text), width, flags.left),
            Value::Int(number) => {
                let Some(character) = char::from_u32(*number as u32) else {
                    return Ok(marker(verb, value));
                };
                pad_text(&quote_rune_go(character), width, flags.left)
            }
            _ => return Ok(marker(verb, value)),
        },
        _ => return Ok(marker(verb, value)),
    };
    Ok(rendered)
}

fn format_extra(value: &Value) -> String {
    if matches!(value, Value::Null) {
        "<nil>".to_owned()
    } else {
        format!("{}={}", value.type_name(), value.to_fmt_string())
    }
}

fn quote_rune_go(character: char) -> String {
    let mut quoted = String::from("'");
    match character {
        '\'' => quoted.push_str("\\'"),
        '\\' => quoted.push_str("\\\\"),
        '\n' => quoted.push_str("\\n"),
        '\r' => quoted.push_str("\\r"),
        '\t' => quoted.push_str("\\t"),
        '\u{7}' => quoted.push_str("\\a"),
        '\u{8}' => quoted.push_str("\\b"),
        '\u{b}' => quoted.push_str("\\v"),
        '\u{c}' => quoted.push_str("\\f"),
        ch if ch == '\u{2028}' || ch == '\u{2029}' => {
            quoted.push_str(&format!("\\u{:04x}", ch as u32));
        }
        ch if ch.is_control() => {
            let code = ch as u32;
            if code <= 0xff {
                quoted.push_str(&format!("\\x{code:02x}"));
            } else {
                quoted.push_str(&format!("\\u{code:04x}"));
            }
        }
        other => quoted.push(other),
    }
    quoted.push('\'');
    quoted
}

fn marker(verb: char, value: &Value) -> String {
    if matches!(value, Value::Null) {
        format!("%!{verb}(<nil>)")
    } else {
        format!("%!{verb}({}={})", value.type_name(), value.to_fmt_string())
    }
}

fn signed_number(number: i64, flags: Flags) -> String {
    if flags.plus && number >= 0 {
        format!("+{number}")
    } else if flags.space && number >= 0 {
        format!(" {number}")
    } else {
        number.to_string()
    }
}

fn signed_float(text: &str, number: f64, flags: Flags) -> String {
    if number.is_sign_negative() || number.is_nan() || number.is_infinite() {
        return text.to_owned();
    }
    if flags.plus {
        format!("+{text}")
    } else if flags.space {
        format!(" {text}")
    } else {
        text.to_owned()
    }
}

fn pad_text(text: &str, width: Option<usize>, left: bool) -> String {
    let Some(width) = width else {
        return text.to_owned();
    };
    let length = text.chars().count();
    if length >= width {
        return text.to_owned();
    }
    let padding = " ".repeat(width - length);
    if left {
        format!("{text}{padding}")
    } else {
        format!("{padding}{text}")
    }
}

fn pad_numeric(text: &str, width: Option<usize>, zero: bool, left: bool) -> String {
    let Some(width) = width else {
        return text.to_owned();
    };
    let length = text.chars().count();
    if length >= width {
        return text.to_owned();
    }
    let count = width - length;
    if left {
        return format!("{text}{}", " ".repeat(count));
    }
    if !zero {
        return format!("{}{text}", " ".repeat(count));
    }
    let mut characters = text.chars();
    let Some(first) = characters.next() else {
        return "0".repeat(count);
    };
    if matches!(first, '-' | '+' | ' ') {
        let rest: String = characters.collect();
        format!("{first}{}{rest}", "0".repeat(count))
    } else {
        format!("{}{text}", "0".repeat(count))
    }
}

fn truncate_chars(text: &str, precision: usize) -> String {
    text.chars().take(precision).collect()
}

fn parse_number(characters: &[char]) -> Result<u64, TemplateError> {
    let text: String = characters.iter().collect();
    text.parse::<u64>()
        .map_err(|_| TemplateError::message("printf: width or precision is too large"))
}

fn limit_number(number: u64) -> Result<usize, TemplateError> {
    if number > MAX_OUTPUT_BYTES as u64 {
        return Err(TemplateError::Limit {
            limit: "printf width or precision",
        });
    }
    Ok(number as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render_printf(format: &str, args: Vec<Value>) -> String {
        let mut all = vec![Value::Str(format.to_owned())];
        all.extend(args);
        match super::format(&all).unwrap() {
            Value::Str(text) => text,
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn formats_required_verbs() {
        assert_eq!(render_printf("%s", vec![Value::Str("hi".into())]), "hi");
        assert_eq!(render_printf("%d", vec![Value::Int(42)]), "42");
        assert_eq!(
            render_printf("%v", vec![Value::List(vec![Value::Int(1)])]),
            "[1]"
        );
        assert_eq!(
            render_printf("%q", vec![Value::Str("a\nb".into())]),
            "\"a\\nb\""
        );
        assert_eq!(render_printf("%t", vec![Value::Bool(true)]), "true");
        assert_eq!(render_printf("%f", vec![Value::Float(2.5)]), "2.500000");
    }

    #[test]
    fn formats_width_and_precision() {
        assert_eq!(render_printf("%08d", vec![Value::Int(42)]), "00000042");
        assert_eq!(render_printf("%8d", vec![Value::Int(42)]), "      42");
        assert_eq!(render_printf("%-8d", vec![Value::Int(42)]), "42      ");
        assert_eq!(render_printf("%08d", vec![Value::Int(-42)]), "-0000042");
        assert_eq!(render_printf("%.2f", vec![Value::Float(1.23456)]), "1.23");
        assert_eq!(render_printf("%5s", vec![Value::Str("ab".into())]), "   ab");
        assert_eq!(
            render_printf("%.2s", vec![Value::Str("abcdef".into())]),
            "ab"
        );
        assert_eq!(render_printf("100%%", Vec::new()), "100%");
    }

    #[test]
    fn emits_go_error_markers() {
        assert_eq!(
            render_printf("%d", vec![Value::Str("x".into())]),
            "%!d(string=x)"
        );
        assert_eq!(render_printf("%s", vec![Value::Int(1)]), "%!s(int=1)");
        assert_eq!(render_printf("%d", Vec::new()), "%!d(MISSING)");
    }

    #[test]
    fn rejects_huge_widths() {
        let format = "%999999999999999999999d";
        let error = format!(
            "{}",
            super::format(&[Value::Str(format.to_owned()), Value::Int(1)]).unwrap_err()
        );
        assert!(error.contains("too large") || error.contains("limit"));
    }
}
