//! Built-in template functions.
//!
//! `call` is not in this map because it needs access to the registry's function
//! map; the renderer handles it directly unless the caller replaces it via
//! [`crate::TemplateRegistry::add_funcs`].

use std::cmp::Ordering;

use crate::error::TemplateError;
use crate::func::{FuncMap, func};
use crate::printf;
use crate::value::{Value, escape_html, escape_js, escape_url_query};

/// Builds the default function map.
pub(crate) fn builtins() -> FuncMap {
    let mut map = FuncMap::new();
    map.insert("and".to_owned(), func(builtin_and));
    map.insert("or".to_owned(), func(builtin_or));
    map.insert("not".to_owned(), func(builtin_not));
    map.insert("eq".to_owned(), func(builtin_eq));
    map.insert("ne".to_owned(), func(builtin_ne));
    map.insert("lt".to_owned(), func(builtin_lt));
    map.insert("le".to_owned(), func(builtin_le));
    map.insert("gt".to_owned(), func(builtin_gt));
    map.insert("ge".to_owned(), func(builtin_ge));
    map.insert("len".to_owned(), func(builtin_len));
    map.insert("index".to_owned(), func(builtin_index));
    map.insert("slice".to_owned(), func(builtin_slice));
    map.insert("print".to_owned(), func(builtin_print));
    map.insert("printf".to_owned(), func(builtin_printf));
    map.insert("println".to_owned(), func(builtin_println));
    map.insert("html".to_owned(), func(builtin_html));
    map.insert("js".to_owned(), func(builtin_js));
    map.insert("urlquery".to_owned(), func(builtin_urlquery));
    map.insert("raw".to_owned(), func(builtin_raw));
    map
}

fn wrong_arguments(name: &str) -> TemplateError {
    TemplateError::message(format!("{name}: wrong number of arguments"))
}

fn builtin_and(args: &[Value]) -> Result<Value, TemplateError> {
    if args.is_empty() {
        return Err(wrong_arguments("and"));
    }
    let mut last = Value::Null;
    for arg in args {
        if !arg.is_truthy() {
            return Ok(arg.clone());
        }
        last = arg.clone();
    }
    Ok(last)
}

fn builtin_or(args: &[Value]) -> Result<Value, TemplateError> {
    if args.is_empty() {
        return Err(wrong_arguments("or"));
    }
    let mut last = Value::Null;
    for arg in args {
        if arg.is_truthy() {
            return Ok(arg.clone());
        }
        last = arg.clone();
    }
    Ok(last)
}

fn builtin_not(args: &[Value]) -> Result<Value, TemplateError> {
    if args.len() != 1 {
        return Err(wrong_arguments("not"));
    }
    Ok(Value::Bool(!args[0].is_truthy()))
}

fn builtin_eq(args: &[Value]) -> Result<Value, TemplateError> {
    if args.len() < 2 {
        return Err(wrong_arguments("eq"));
    }
    for other in &args[1..] {
        if values_equal(&args[0], other)? {
            return Ok(Value::Bool(true));
        }
    }
    Ok(Value::Bool(false))
}

fn builtin_ne(args: &[Value]) -> Result<Value, TemplateError> {
    if args.len() != 2 {
        return Err(wrong_arguments("ne"));
    }
    Ok(Value::Bool(!values_equal(&args[0], &args[1])?))
}

fn builtin_lt(args: &[Value]) -> Result<Value, TemplateError> {
    compare_ordering(args, "lt").map(|ordering| Value::Bool(ordering == Ordering::Less))
}

fn builtin_le(args: &[Value]) -> Result<Value, TemplateError> {
    compare_ordering(args, "le")
        .map(|ordering| Value::Bool(ordering == Ordering::Less || ordering == Ordering::Equal))
}

fn builtin_gt(args: &[Value]) -> Result<Value, TemplateError> {
    compare_ordering(args, "gt").map(|ordering| Value::Bool(ordering == Ordering::Greater))
}

fn builtin_ge(args: &[Value]) -> Result<Value, TemplateError> {
    compare_ordering(args, "ge")
        .map(|ordering| Value::Bool(ordering == Ordering::Greater || ordering == Ordering::Equal))
}

fn compare_ordering(args: &[Value], name: &str) -> Result<Ordering, TemplateError> {
    if args.len() != 2 {
        return Err(wrong_arguments(name));
    }
    values_compare(&args[0], &args[1])
}

fn values_equal(left: &Value, right: &Value) -> Result<bool, TemplateError> {
    match (left, right) {
        (Value::Null, Value::Null) => Ok(true),
        (Value::Null, _) | (_, Value::Null) => Ok(false),
        (Value::Bool(left), Value::Bool(right)) => Ok(left == right),
        (Value::Int(left), Value::Int(right)) => Ok(left == right),
        (Value::Float(left), Value::Float(right)) => Ok(left == right),
        (Value::Str(left) | Value::Html(left), Value::Str(right) | Value::Html(right)) => {
            Ok(left == right)
        }
        _ => Err(TemplateError::message(format!(
            "incompatible types for comparison: {} and {}",
            left.type_name(),
            right.type_name()
        ))),
    }
}

fn values_compare(left: &Value, right: &Value) -> Result<Ordering, TemplateError> {
    match (left, right) {
        (Value::Int(left), Value::Int(right)) => Ok(left.cmp(right)),
        (Value::Float(left), Value::Float(right)) => left
            .partial_cmp(right)
            .ok_or_else(|| TemplateError::message("incompatible types for comparison: NaN")),
        (Value::Str(left) | Value::Html(left), Value::Str(right) | Value::Html(right)) => {
            Ok(left.cmp(right))
        }
        _ => Err(TemplateError::message(format!(
            "incompatible types for comparison: {} and {}",
            left.type_name(),
            right.type_name()
        ))),
    }
}

fn builtin_len(args: &[Value]) -> Result<Value, TemplateError> {
    if args.len() != 1 {
        return Err(wrong_arguments("len"));
    }
    let length = match &args[0] {
        Value::Str(value) | Value::Html(value) => value.len(),
        Value::List(values) => values.len(),
        Value::Map(values) => values.len(),
        Value::Null => return Err(TemplateError::message("len of nil pointer")),
        other => {
            return Err(TemplateError::message(format!(
                "len of type {}",
                other.type_name()
            )));
        }
    };
    Ok(Value::Int(length as i64))
}

fn builtin_index(args: &[Value]) -> Result<Value, TemplateError> {
    if args.len() < 2 {
        return Err(wrong_arguments("index"));
    }
    let mut current = args[0].clone();
    for index in &args[1..] {
        current = index_one(&current, index)?;
    }
    Ok(current)
}

fn index_one(collection: &Value, index: &Value) -> Result<Value, TemplateError> {
    match collection {
        Value::List(values) => {
            let position = index
                .as_int()
                .ok_or_else(|| TemplateError::message("index: list index must be an integer"))?;
            if position < 0 {
                return Err(TemplateError::message("index: negative list index"));
            }
            values
                .get(position as usize)
                .cloned()
                .ok_or_else(|| TemplateError::message("index: list index out of range"))
        }
        Value::Map(values) => match index {
            Value::Str(key) | Value::Html(key) => {
                Ok(values.get(key).cloned().unwrap_or(Value::Null))
            }
            _ => Err(TemplateError::message("index: map index must be a string")),
        },
        Value::Str(value) | Value::Html(value) => {
            let position = index
                .as_int()
                .ok_or_else(|| TemplateError::message("index: string index must be an integer"))?;
            if position < 0 {
                return Err(TemplateError::message("index: negative string index"));
            }
            value.as_bytes().get(position as usize).map_or_else(
                || Err(TemplateError::message("index: string index out of range")),
                |byte| Ok(Value::Int(i64::from(*byte))),
            )
        }
        other => Err(TemplateError::message(format!(
            "index of type {}",
            other.type_name()
        ))),
    }
}

fn builtin_slice(args: &[Value]) -> Result<Value, TemplateError> {
    if args.is_empty() || args.len() > 4 {
        return Err(wrong_arguments("slice"));
    }
    let start = match args.get(1) {
        Some(value) => index_argument(value, "slice start")?,
        None => 0,
    };
    let collection = &args[0];
    let length = match collection {
        Value::Str(value) | Value::Html(value) => value.len(),
        Value::List(values) => values.len(),
        other => {
            return Err(TemplateError::message(format!(
                "slice of type {}",
                other.type_name()
            )));
        }
    };
    let end = match args.get(2) {
        Some(value) => index_argument(value, "slice end")?,
        None => length,
    };
    if start > end {
        return Err(TemplateError::message("slice: start is greater than end"));
    }
    if end > length {
        return Err(TemplateError::message("slice: out of range"));
    }
    if let Some(value) = args.get(3) {
        let max = index_argument(value, "slice max")?;
        if max < end {
            return Err(TemplateError::message("slice: end is greater than max"));
        }
        if max > length {
            return Err(TemplateError::message("slice: out of range"));
        }
    }
    match collection {
        Value::Str(value) => value
            .get(start..end)
            .map(|slice| Value::Str(slice.to_owned()))
            .ok_or_else(|| {
                TemplateError::message("slice: string bounds are not on char boundaries")
            }),
        Value::Html(value) => value
            .get(start..end)
            .map(|slice| Value::Html(slice.to_owned()))
            .ok_or_else(|| {
                TemplateError::message("slice: string bounds are not on char boundaries")
            }),
        Value::List(values) => Ok(Value::List(values[start..end].to_vec())),
        _ => unreachable!("collection kind checked above"),
    }
}

fn index_argument(value: &Value, name: &str) -> Result<usize, TemplateError> {
    let index = value
        .as_int()
        .ok_or_else(|| TemplateError::message(format!("{name}: expected an integer")))?;
    if index < 0 {
        return Err(TemplateError::message(format!(
            "{name}: must not be negative"
        )));
    }
    Ok(index as usize)
}

fn builtin_print(args: &[Value]) -> Result<Value, TemplateError> {
    Ok(Value::Str(sprint(args)))
}

fn builtin_println(args: &[Value]) -> Result<Value, TemplateError> {
    let mut out = String::new();
    for (index, value) in args.iter().enumerate() {
        if index > 0 {
            out.push(' ');
        }
        out.push_str(&value.to_fmt_string());
    }
    out.push('\n');
    Ok(Value::Str(out))
}

fn builtin_printf(args: &[Value]) -> Result<Value, TemplateError> {
    printf::format(args)
}

fn builtin_html(args: &[Value]) -> Result<Value, TemplateError> {
    // Already escaped and marked safe: in an HTML-kind template the normal
    // action escape must not escape it a second time.
    Ok(Value::Html(escape_html(&sprint(args))))
}

fn builtin_js(args: &[Value]) -> Result<Value, TemplateError> {
    Ok(Value::Str(escape_js(&sprint(args))))
}

fn builtin_urlquery(args: &[Value]) -> Result<Value, TemplateError> {
    Ok(Value::Str(escape_url_query(&sprint(args))))
}

fn builtin_raw(args: &[Value]) -> Result<Value, TemplateError> {
    if args.len() != 1 {
        return Err(wrong_arguments("raw"));
    }
    let text = match &args[0] {
        Value::Null => String::new(),
        Value::Str(value) | Value::Html(value) => value.clone(),
        other => other.to_fmt_string(),
    };
    Ok(Value::Html(text))
}

/// Go's `fmt.Sprint` spacing rule: a space is inserted between operands when
/// neither side is a string.
fn sprint(args: &[Value]) -> String {
    let mut out = String::new();
    let mut previous_was_string = false;
    for (index, value) in args.iter().enumerate() {
        let is_string = value.is_stringy();
        if index > 0 && !previous_was_string && !is_string {
            out.push(' ');
        }
        out.push_str(&value.to_fmt_string());
        previous_was_string = is_string;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn call(name: &str, args: Vec<Value>) -> Result<Value, TemplateError> {
        let map = builtins();
        map.get(name).unwrap()(&args)
    }

    #[test]
    fn logical_builtins_return_operands() {
        assert_eq!(
            call("and", vec![Value::Int(0), Value::Int(1)]).unwrap(),
            Value::Int(0)
        );
        assert_eq!(
            call("or", vec![Value::Int(0), Value::Int(2)]).unwrap(),
            Value::Int(2)
        );
        assert_eq!(
            call("not", vec![Value::Str("x".into())]).unwrap(),
            Value::Bool(false)
        );
    }

    #[test]
    fn comparison_builtins() {
        assert_eq!(
            call("eq", vec![Value::Int(1), Value::Int(1)]).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            call("ne", vec![Value::Int(1), Value::Int(2)]).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            call("lt", vec![Value::Str("a".into()), Value::Str("b".into())]).unwrap(),
            Value::Bool(true)
        );
        assert!(call("eq", vec![Value::Int(1), Value::Float(1.0)]).is_err());
    }

    #[test]
    fn len_index_and_slice() {
        let list = Value::List(vec![Value::Int(10), Value::Int(20), Value::Int(30)]);
        assert_eq!(call("len", vec![list.clone()]).unwrap(), Value::Int(3));
        assert_eq!(
            call("index", vec![list.clone(), Value::Int(1)]).unwrap(),
            Value::Int(20)
        );
        assert_eq!(
            call("slice", vec![list, Value::Int(1), Value::Int(3)]).unwrap(),
            Value::List(vec![Value::Int(20), Value::Int(30)])
        );
        assert_eq!(
            call(
                "slice",
                vec![Value::Str("hello".into()), Value::Int(1), Value::Int(3)]
            )
            .unwrap(),
            Value::Str("el".into())
        );
    }

    #[test]
    fn index_missing_map_key_is_null() {
        let map = Value::Map(BTreeMap::from([("a".to_owned(), Value::Int(1))]));
        assert_eq!(
            call("index", vec![map, Value::Str("missing".into())]).unwrap(),
            Value::Null
        );
    }

    #[test]
    fn print_and_println() {
        assert_eq!(
            call("print", vec![Value::Int(1), Value::Int(2)]).unwrap(),
            Value::Str("1 2".into())
        );
        assert_eq!(
            call("print", vec![Value::Str("a".into()), Value::Int(2)]).unwrap(),
            Value::Str("a2".into())
        );
        assert_eq!(
            call("println", vec![Value::Str("a".into()), Value::Int(2)]).unwrap(),
            Value::Str("a 2\n".into())
        );
    }

    #[test]
    fn escaping_functions() {
        assert_eq!(
            call("html", vec![Value::Str("<b>".into())]).unwrap(),
            Value::Html("&lt;b&gt;".into())
        );
        assert_eq!(
            call("urlquery", vec![Value::Str("a b&c".into())]).unwrap(),
            Value::Str("a+b%26c".into())
        );
    }
}
