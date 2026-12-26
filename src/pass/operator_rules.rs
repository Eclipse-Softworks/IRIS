//! Which types have which operators.
//!
//! `TypeInferPass` asks this of every operator left after overloading, so a
//! generic function's are judged too. Before, an operator on a type without
//! it failed late (`(1, 2) + (3, 4)` was E0300 natively and E0404 interpreted)
//! or gave an answer of its own: two channels compared their addresses, and
//! `a < b` on lists was true or false by where they were in memory.

use super::derive_ops::part_without_text;
use crate::ir::instr::BinOp;
use crate::ir::module::IrModule;
use crate::ir::types::{DType, IrType};

/// Why `a op b` means nothing, and what to do instead.
pub(super) struct Misuse {
    pub(super) message: String,
    pub(super) help: String,
}

/// The type as the program writes it.
pub(super) fn written(ty: &IrType) -> String {
    ty.to_string().replace('%', "").replace("enum.", "")
}

fn is_number(ty: &IrType) -> bool {
    matches!(ty, IrType::Scalar(d) if *d != DType::Bool)
}

/// A type not known here is judged where it is.
fn is_open(ty: &IrType) -> bool {
    matches!(
        ty,
        IrType::Infer | IrType::TypeParam(_) | IrType::HktApp { .. } | IrType::ConstInt(_)
    )
}

pub(super) fn binary(op: BinOp, l: &IrType, r: &IrType, module: &IrModule) -> Option<Misuse> {
    if is_open(l) || is_open(r) {
        return None;
    }
    let mixed = match (l, r) {
        (IrType::Grad(_), other) | (other, IrType::Grad(_)) => {
            matches!(other, IrType::Grad(_)) || is_number(other)
        }
        (IrType::Sparse(_), other) | (other, IrType::Sparse(_)) => {
            matches!(other, IrType::Sparse(_)) || is_number(other)
        }
        _ => false,
    };
    if l != r && !mixed {
        return Some(Misuse {
            message: format!("cannot combine `{}` and `{}`", written(l), written(r)),
            help: String::new(),
        });
    }
    match op {
        BinOp::CmpEq | BinOp::CmpNe => equality(l, module),
        BinOp::CmpLt | BinOp::CmpLe | BinOp::CmpGt | BinOp::CmpGe => order(l, module),
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => arithmetic(op, l, r),
        BinOp::Pow => no_dual("pow", l).or_else(|| no_dual("pow", r)),
        BinOp::Min => no_dual("min", l).or_else(|| no_dual("min", r)),
        BinOp::Max => no_dual("max", l).or_else(|| no_dual("max", r)),
        // `band` and the others are judged by name, as built-ins.
        _ => None,
    }
}

fn sign(op: BinOp) -> &'static str {
    match op {
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Mul => "*",
        BinOp::Div => "/",
        _ => "%",
    }
}

fn arithmetic(op: BinOp, l: &IrType, r: &IrType) -> Option<Misuse> {
    // A number takes the operators of what it is combined with.
    let shown = if is_number(l) { r } else { l };
    let fits = match shown {
        IrType::Grad(_) | IrType::Tensor { .. } => !matches!(op, BinOp::Mod),
        // Judged with a position of its own when lowered.
        IrType::Sparse(_) => true,
        _ => is_number(shown),
    };
    if fits {
        return None;
    }
    let help = match shown {
        IrType::Scalar(_) => "use `&&`, `||` and `!=` on `bool`, or convert it with `to i64`",
        IrType::Struct { .. } => {
            "give the record the operator with an `impl` of `Add`, `Sub`, `Mul`, `Div` or `Rem`"
        }
        IrType::Str => {
            "`+` joins strings and `*` repeats one; convert text with `parse_i64` or `parse_f64`"
        }
        IrType::List(_) => "`+` joins two lists; work on the elements one by one",
        IrType::Array { .. } | IrType::Tuple(_) | IrType::Map(..) => {
            "work on the elements one by one"
        }
        IrType::Option(_) | IrType::ResultType(..) => {
            "take the value out first, with `when`, `?` or `??`"
        }
        IrType::Enum { .. } => "take what it holds out with `when`",
        IrType::Grad(_) => "a `grad` value has `+`, `-`, `*` and `/`",
        IrType::Tensor { .. } => "a tensor has `+`, `-`, `*` and `/`, element by element",
        IrType::Atomic(_) => "read it first with `atomic_load`",
        IrType::Mutex(_) => "read it first with `mutex_lock`",
        IrType::Chan(_) => "receive a value first with `recv`",
        IrType::Task(_) => "wait for its result first with `await`",
        _ => "work on what it holds instead",
    };
    Some(Misuse {
        message: format!("`{}` has no `{}`", written(shown), sign(op)),
        help: help.to_owned(),
    })
}

fn equality(ty: &IrType, module: &IrModule) -> Option<Misuse> {
    // What has no text has no value to compare either; a tensor and a sparse
    // list have text only.
    let part = part_without_text(ty, module)
        .or_else(|| matches!(ty, IrType::Tensor { .. } | IrType::Sparse(_)).then(|| ty.clone()))?;
    let (whole, held) = (written(ty), written(&part));
    let message = if part == *ty {
        format!("`{whole}` has no `==`")
    } else {
        format!("`{whole}` has no `==`: it holds `{held}`, which has none")
    };
    let help = match part {
        IrType::Tensor { .. } => "compare the elements: `tensor_to_list` gives them",
        IrType::Sparse(_) => "compare the lists `densify` gives",
        IrType::Fn { .. } => "compare what the functions compute instead",
        IrType::Atomic(_) => "compare what `atomic_load` reads instead",
        _ => "compare what it holds instead",
    };
    Some(Misuse {
        message,
        help: help.to_owned(),
    })
}

fn order(ty: &IrType, module: &IrModule) -> Option<Misuse> {
    let fits = match ty {
        IrType::Scalar(_) | IrType::Str | IrType::Grad(_) => true,
        // The variants, in the order they are declared.
        IrType::Enum { name, .. } => module
            .enum_variant_fields(name)
            .is_none_or(|variants| variants.iter().all(Vec::is_empty)),
        // Lowered part by part where every part has an order.
        _ => false,
    };
    if fits {
        return None;
    }
    let help = match ty {
        IrType::Struct { .. } => "compare a field, or give the record an order with `impl Ord`",
        IrType::Enum { .. } => {
            "only a choice whose variants hold nothing has an order; compare with `when`"
        }
        IrType::List(_) | IrType::Array { .. } | IrType::Map(..) => {
            "compare their lengths with `len`, or their elements"
        }
        IrType::Tuple(_) => {
            "a tuple has an order when each of its parts has one: compare those that do"
        }
        IrType::Option(_) | IrType::ResultType(..) => {
            "take the value out first, with `when`, `?` or `??`"
        }
        _ => "compare what it holds instead",
    };
    Some(Misuse {
        message: format!("`{}` has no order, so no `<` or `>`", written(ty)),
        help: help.to_owned(),
    })
}

/// The math function `name` of a `grad` value, which has only operators.
pub(super) fn no_dual(name: &str, ty: &IrType) -> Option<Misuse> {
    matches!(ty, IrType::Grad(_)).then(|| Misuse {
        message: format!("`{}` has no `{name}`", written(ty)),
        help: "a `grad` value has `+`, `-`, `*` and `/`; `tape(..)` with `backward` follows the math functions too".to_owned(),
    })
}

/// `x to T` for an `x` that is not a number.
pub(super) fn cast(from: &IrType) -> Option<Misuse> {
    if is_open(from) || matches!(from, IrType::Scalar(_)) {
        return None;
    }
    let help = match from {
        IrType::Str => "`parse_i64` and `parse_f64` read a number from text",
        IrType::Enum { .. } => "give each variant its number with `when`",
        IrType::Grad(_) => "`.value` is its value and `.grad` its gradient",
        IrType::Option(_) | IrType::ResultType(..) => {
            "take the value out first, with `when`, `?` or `??`"
        }
        IrType::Atomic(_) => "read it first with `atomic_load`",
        _ => "convert the numbers it holds one by one",
    };
    Some(Misuse {
        message: format!("`to` converts numbers, but this is `{}`", written(from)),
        help: help.to_owned(),
    })
}
