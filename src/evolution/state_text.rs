//! The text form of program state (`compiler::state_codec`) as JSON, which
//! scenarios set state with and the service shows it as.
//!
//! | Type | JSON |
//! | --- | --- |
//! | numbers, `bool`, `str` | themselves; a float without a value is `"nan"`, `"inf"` or `"-inf"` |
//! | `list<T>`, `[T; N]`, tuples | an array |
//! | `map<str, V>`, records | an object |
//! | another `map<K, V>` | an array of `[key, value]` |
//! | `option<T>` | `null`, or the value; `{"some": value}` where the value may be `null` |
//! | `result<T, E>` | `{"ok": value}` or `{"err": value}` |
//! | a choice | `"Name"`, or `{"Name": [what it holds]}` |
//! | `atomic<T>`, `mutex<T>` | what it holds |

use std::collections::BTreeSet;

use serde_json::{Map, Value};

use crate::ir::module::IrModule;
use crate::ir::types::{DType, IrType};

/// A float as JSON, which has no way to write NaN and the infinities as numbers.
pub(super) fn json_float(x: f64) -> Value {
    match x {
        _ if x.is_nan() => Value::from("nan"),
        f64::INFINITY => Value::from("inf"),
        f64::NEG_INFINITY => Value::from("-inf"),
        _ => Value::from(x),
    }
}

pub(super) fn float_of(value: &Value) -> Option<f64> {
    match value.as_str() {
        Some("nan") => Some(f64::NAN),
        Some("inf") => Some(f64::INFINITY),
        Some("-inf") => Some(f64::NEG_INFINITY),
        _ => value.as_f64(),
    }
}

/// The words of a text, from the first one that has not been read.
struct Words<'t> {
    words: std::str::Split<'t, char>,
}

impl<'t> Words<'t> {
    fn next(&mut self) -> Result<&'t str, String> {
        self.words
            .next()
            .ok_or_else(|| "the text ends too early".to_owned())
    }

    fn number<T: std::str::FromStr>(&mut self) -> Result<T, String> {
        let word = self.next()?;
        word.parse()
            .map_err(|_| format!("expected a number, found `{word}`"))
    }
}

pub(super) fn to_json(module: &IrModule, ty: &IrType, text: &str) -> Result<Value, String> {
    let mut words = Words {
        words: text.split('\n'),
    };
    value_of(module, ty, &mut words)
}

fn value_of(module: &IrModule, ty: &IrType, words: &mut Words<'_>) -> Result<Value, String> {
    let list = |tys: &mut dyn Iterator<Item = &IrType>, words: &mut Words<'_>| {
        let items: Result<Vec<Value>, String> = tys.map(|t| value_of(module, t, words)).collect();
        items.map(Value::Array)
    };
    Ok(match ty {
        IrType::Scalar(DType::F64 | DType::F32) => {
            let word = words.next()?;
            let x = word.parse();
            json_float(x.map_err(|_| format!("expected a number, found `{word}`"))?)
        }
        IrType::Scalar(DType::Bool) => Value::from(words.next()? == "true"),
        IrType::Scalar(DType::U64 | DType::USize) => {
            let (high, low): (u64, u64) = (words.number()?, words.number()?);
            Value::from(high << 32 | low)
        }
        IrType::Scalar(_) => Value::from(words.number::<i64>()?),
        IrType::Str => Value::from(words.next()?.replace("\\n", "\n").replace("\\s", "\\")),
        IrType::List(elem) => {
            let n: usize = words.number()?;
            let items: Result<Vec<Value>, String> =
                (0..n).map(|_| value_of(module, elem, words)).collect();
            Value::Array(items?)
        }
        IrType::Array { elem, len } => list(&mut std::iter::repeat_n(&**elem, *len), words)?,
        IrType::Tuple(parts) => list(&mut parts.iter(), words)?,
        IrType::Map(key, held) => {
            let n: usize = words.number()?;
            let mut entries = Vec::new();
            for _ in 0..n {
                let k = value_of(module, key, words)?;
                entries.push((k, value_of(module, held, words)?));
            }
            match **key {
                IrType::Str => Value::Object(
                    entries
                        .into_iter()
                        .map(|(k, v)| (k.as_str().unwrap_or_default().to_owned(), v))
                        .collect(),
                ),
                _ => entries
                    .into_iter()
                    .map(|(k, v)| Value::Array(vec![k, v]))
                    .collect(),
            }
        }
        IrType::Option(inner) => match words.next()? {
            "none" => Value::Null,
            _ => {
                let held = value_of(module, inner, words)?;
                match may_be_null(inner) {
                    true => one("some", held),
                    false => held,
                }
            }
        },
        IrType::ResultType(ok, err) => match words.next()? {
            "ok" => one("ok", value_of(module, ok, words)?),
            _ => one("err", value_of(module, err, words)?),
        },
        IrType::Atomic(inner) | IrType::Mutex(inner) => value_of(module, inner, words)?,
        IrType::Struct { fields, .. } => {
            let mut object = Map::new();
            for (field, field_ty) in fields.iter() {
                object.insert(field.clone(), value_of(module, field_ty, words)?);
            }
            Value::Object(object)
        }
        IrType::Enum { name, .. } => {
            let (variants, held) = module.enum_defs.get(name).ok_or("an unknown choice")?;
            let which: usize = words.number()?;
            let variant = variants.get(which).ok_or("an unknown variant")?;
            let held = held.get(which).map(Vec::as_slice).unwrap_or_default();
            match held {
                [] => Value::from(variant.clone()),
                _ => one(variant, list(&mut held.iter(), words)?),
            }
        }
        other => return Err(format!("{other} has no text form")),
    })
}

/// Whether `null` can stand for a value of the type.
fn may_be_null(ty: &IrType) -> bool {
    match ty {
        IrType::Option(_) => true,
        IrType::Atomic(inner) | IrType::Mutex(inner) => may_be_null(inner),
        _ => false,
    }
}

fn one(name: &str, value: Value) -> Value {
    Value::Object(Map::from_iter([(name.to_owned(), value)]))
}

pub(super) fn from_json(module: &IrModule, ty: &IrType, value: &Value) -> Result<String, String> {
    let mut words = Vec::new();
    write(module, ty, value, &mut words)?;
    Ok(words.join("\n"))
}

fn write(
    module: &IrModule,
    ty: &IrType,
    value: &Value,
    out: &mut Vec<String>,
) -> Result<(), String> {
    let wrong = || format!("expected {ty}, found {value}");
    // `{"name": value}` for one of the names.
    let named = || {
        let object = value.as_object().filter(|o| o.len() == 1)?;
        object.iter().next()
    };
    let mut each = |tys: &mut dyn ExactSizeIterator<Item = &IrType>, items: &Value| {
        let items = items.as_array().filter(|items| items.len() == tys.len());
        for (t, item) in tys.zip(items.ok_or_else(wrong)?) {
            write(module, t, item, out)?;
        }
        Ok::<(), String>(())
    };
    match ty {
        IrType::Scalar(DType::F64 | DType::F32) => {
            let word = match json_float(float_of(value).ok_or_else(wrong)?) {
                Value::String(word) => word,
                x => x.as_f64().unwrap_or_default().to_string(),
            };
            out.push(word);
        }
        IrType::Scalar(DType::Bool) => out.push(value.as_bool().ok_or_else(wrong)?.to_string()),
        IrType::Scalar(DType::U64 | DType::USize) => {
            let x = value.as_u64().ok_or_else(wrong)?;
            out.extend([(x >> 32).to_string(), (x & 0xffff_ffff).to_string()]);
        }
        IrType::Scalar(kind) => {
            let x = value.as_i64().ok_or_else(wrong)?;
            let fits = match kind {
                DType::I8 => i8::try_from(x).is_ok(),
                DType::U8 => u8::try_from(x).is_ok(),
                DType::I32 => i32::try_from(x).is_ok(),
                DType::U32 => u32::try_from(x).is_ok(),
                _ => true,
            };
            out.push(fits.then(|| x.to_string()).ok_or_else(wrong)?);
        }
        IrType::Str => {
            let text = value.as_str().filter(|t| !t.contains('\0'));
            let text = text.ok_or_else(wrong)?;
            out.push(text.replace('\\', "\\s").replace('\n', "\\n"));
        }
        IrType::List(elem) => {
            let items = value.as_array().ok_or_else(wrong)?;
            out.push(items.len().to_string());
            for item in items {
                write(module, elem, item, out)?;
            }
        }
        IrType::Array { elem, len } => each(&mut std::iter::repeat_n(&**elem, *len), value)?,
        IrType::Tuple(parts) => each(&mut parts.iter(), value)?,
        IrType::Map(key, held) => {
            let entries: Vec<(Value, &Value)> = match value {
                Value::Object(object) if matches!(**key, IrType::Str) => object
                    .iter()
                    .map(|(k, v)| (Value::from(k.clone()), v))
                    .collect(),
                Value::Array(pairs) => {
                    let pair = |p: &'_ Value| match p.as_array().map(Vec::as_slice) {
                        Some([k, _]) => Some(k.clone()),
                        _ => None,
                    };
                    let keys: Option<Vec<Value>> = pairs.iter().map(pair).collect();
                    let held = pairs.iter().map(|p| &p[1]);
                    keys.ok_or_else(wrong)?.into_iter().zip(held).collect()
                }
                _ => return Err(wrong()),
            };
            out.push(entries.len().to_string());
            for (k, v) in entries {
                write(module, key, &k, out)?;
                write(module, held, v, out)?;
            }
        }
        IrType::Option(inner) => {
            let held = match (value, may_be_null(inner)) {
                (Value::Null, _) => None,
                (_, false) => Some(value),
                (_, true) => match named() {
                    Some((name, held)) if name == "some" => Some(held),
                    _ => return Err(wrong()),
                },
            };
            match held {
                None => out.push("none".to_owned()),
                Some(held) => {
                    out.push("some".to_owned());
                    write(module, inner, held, out)?;
                }
            }
        }
        IrType::ResultType(ok, err) => {
            let (side, held) = named().ok_or_else(wrong)?;
            let of = match side.as_str() {
                "ok" => ok,
                "err" => err,
                _ => return Err(wrong()),
            };
            out.push(side.clone());
            write(module, of, held, out)?;
        }
        IrType::Atomic(inner) | IrType::Mutex(inner) => write(module, inner, value, out)?,
        IrType::Struct { name, fields } => {
            let object = value.as_object().ok_or_else(wrong)?;
            for (field, field_ty) in fields.iter() {
                let held = object.get(field);
                let held = held.ok_or_else(|| format!("field '{field}' of {name} is missing"))?;
                write(module, field_ty, held, out)?;
            }
        }
        IrType::Enum { name, .. } => {
            let (variants, held) = module.enum_defs.get(name).ok_or("an unknown choice")?;
            let (variant, given) = match value.as_str() {
                Some(variant) => (variant, None),
                None => {
                    let (variant, given) = named().ok_or_else(wrong)?;
                    (variant.as_str(), Some(given))
                }
            };
            let which = variants.iter().position(|v| v == variant);
            let which = which.ok_or_else(wrong)?;
            out.push(which.to_string());
            let held = held.get(which).map(Vec::as_slice).unwrap_or_default();
            match given {
                Some(given) => {
                    let items = given.as_array().filter(|items| items.len() == held.len());
                    for (t, item) in held.iter().zip(items.ok_or_else(wrong)?) {
                        write(module, t, item, out)?;
                    }
                }
                None if held.is_empty() => {}
                None => return Err(wrong()),
            }
        }
        other => return Err(format!("{other} is not carried by state handoff")),
    }
    Ok(())
}

/// All that a value of the type is made of: two versions of a program mean the
/// same by `Shape` only if its variants and their parts are the same too.
pub(super) fn shape(module: &IrModule, ty: &IrType) -> String {
    let mut told = BTreeSet::new();
    let mut out = String::new();
    describe(module, ty, &mut told, &mut out);
    out
}

fn describe(module: &IrModule, ty: &IrType, told: &mut BTreeSet<String>, out: &mut String) {
    let mut list = |open: &str, tys: &mut dyn Iterator<Item = &IrType>, out: &mut String| {
        out.push_str(open);
        for t in tys {
            describe(module, t, told, out);
            out.push(',');
        }
        out.push(')');
    };
    match ty {
        IrType::List(t) => list("list(", &mut [&**t].into_iter(), out),
        IrType::Option(t) => list("option(", &mut [&**t].into_iter(), out),
        IrType::Atomic(t) => list("atomic(", &mut [&**t].into_iter(), out),
        IrType::Mutex(t) => list("mutex(", &mut [&**t].into_iter(), out),
        IrType::Map(a, b) => list("map(", &mut [&**a, &**b].into_iter(), out),
        IrType::ResultType(a, b) => list("result(", &mut [&**a, &**b].into_iter(), out),
        IrType::Array { elem, len } => list(&format!("[{len}]("), &mut [&**elem].into_iter(), out),
        IrType::Tuple(parts) => list("tuple(", &mut parts.iter(), out),
        IrType::Struct { name, fields } => {
            out.push_str(name);
            if told.insert(name.clone()) {
                out.push('{');
                for (field, t) in fields.iter() {
                    out.push_str(field);
                    out.push(':');
                    describe(module, t, told, out);
                    out.push(',');
                }
                out.push('}');
            }
        }
        IrType::Enum { name, .. } => {
            out.push_str(name);
            if told.insert(name.clone()) {
                let Some((variants, held)) = module.enum_defs.get(name) else {
                    return;
                };
                out.push('{');
                for (variant, held) in variants.iter().zip(held) {
                    out.push_str(variant);
                    out.push('(');
                    for t in held {
                        describe(module, t, told, out);
                        out.push(',');
                    }
                    out.push_str("),");
                }
                out.push('}');
            }
        }
        other => out.push_str(&other.to_string()),
    }
}
