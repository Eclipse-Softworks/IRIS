//! `json_query` for the interpreter, by the same rules as the native
//! `iris_json_query`: strict RFC 8259 text, exact whole numbers while `i64` or
//! `u64` can hold them, and floats printed as IRIS prints them.

use super::format_float;
use serde_json::{Map, Value};

/// The value at a dotted `path`: text as it is, anything else as JSON. An
/// empty path is the whole document. "" when `text` is not JSON or nothing is
/// there.
pub(super) fn query(text: &str, path: &str) -> String {
    let Ok(document) = serde_json::from_str::<Value>(text) else {
        return String::new();
    };
    let mut current = without_zero_bytes(document);
    if !path.is_empty() {
        for segment in path.split('.') {
            let found = match current {
                Value::Object(mut object) => object.remove(segment),
                Value::Array(mut items) => position(segment)
                    .filter(|index| *index < items.len())
                    .map(|index| items.swap_remove(index)),
                _ => None,
            };
            match found {
                Some(value) => current = value,
                None => return String::new(),
            }
        }
    }
    match current {
        Value::String(text) => text,
        other => written(&other),
    }
}

/// The place in a list that a path names: digits only.
fn position(segment: &str) -> Option<usize> {
    if segment.bytes().all(|b| b.is_ascii_digit()) {
        segment.parse().ok()
    } else {
        None
    }
}

/// Native text ends at a zero byte, so `\\u0000` is read as U+FFFD.
fn without_zero_bytes(value: Value) -> Value {
    let clean = |text: String| text.replace('\0', "\u{fffd}");
    match value {
        Value::String(text) => Value::String(clean(text)),
        Value::Array(items) => Value::Array(items.into_iter().map(without_zero_bytes).collect()),
        Value::Object(object) => Value::Object(
            object
                .into_iter()
                .map(|(key, item)| (clean(key), without_zero_bytes(item)))
                .collect::<Map<_, _>>(),
        ),
        other => other,
    }
}

fn written(value: &Value) -> String {
    match value {
        Value::Number(number) => match (number.as_i64(), number.as_u64(), number.as_f64()) {
            (Some(n), _, _) => n.to_string(),
            (_, Some(n), _) => n.to_string(),
            (_, _, x) => format_float(x.unwrap_or(0.0), false),
        },
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(written).collect();
            format!("[{}]", items.join(","))
        }
        Value::Object(object) => {
            let fields: Vec<String> = object
                .iter()
                .map(|(key, item)| format!("{}:{}", Value::from(key.as_str()), written(item)))
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        // `null`, `true`, `false`, and text with its escapes.
        other => other.to_string(),
    }
}
