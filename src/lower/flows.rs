//! Whether every value goes where its type belongs.
//!
//! The checker leaves some expressions to lowering (a generic record's
//! fields, a value from a trait object), and lowering builds instructions
//! from what it is given. Where neither compared the two types, native code
//! stored one kind of value where another is read: `Pair { ..a, b: "s" }`
//! printed a pointer. In the IR every value has its type, a generic
//! function's too, so each is compared here with the place it goes to.

use crate::diagnostics::Diagnostic;
use crate::error::{LowerError, PassError};
use crate::ir::function::IrFunction;
use crate::ir::instr::IrInstr;
use crate::ir::module::IrModule;
use crate::ir::types::IrType;
use crate::ir::value::ValueId;
use crate::parser::lexer::Span;
use crate::pass::{CfgBorrowCheckerPass, Pass};

use super::hints;

/// Whether a `found` can be where a `wanted` is.
fn fits(found: &IrType, wanted: &IrType) -> bool {
    use IrType as T;
    let all = |a: &[T], b: &[T]| a.len() == b.len() && a.iter().zip(b).all(|(a, b)| fits(a, b));
    match (found, wanted) {
        // Lowering's own placeholders are judged by `typeck::check_typed`.
        (T::Infer | T::TypeParam(_), _) | (_, T::Infer | T::TypeParam(_)) => true,
        (T::Struct { name: a, .. }, T::Struct { name: b, .. })
        | (T::Enum { name: a, .. }, T::Enum { name: b, .. })
        | (T::TraitObject { name: a, .. }, T::TraitObject { name: b, .. }) => a == b,
        (T::List(a), T::List(b))
        | (T::Option(a), T::Option(b))
        | (T::Chan(a), T::Chan(b))
        | (T::Atomic(a), T::Atomic(b))
        | (T::Mutex(a), T::Mutex(b))
        | (T::Task(a), T::Task(b))
        | (T::MutRef(a), T::MutRef(b)) => fits(a, b),
        (T::Map(a, b), T::Map(c, d)) | (T::ResultType(a, b), T::ResultType(c, d)) => {
            fits(a, c) && fits(b, d)
        }
        (T::Tuple(a), T::Tuple(b)) => all(a, b),
        (T::Array { elem: a, len: n }, T::Array { elem: b, len: m }) => n == m && fits(a, b),
        // A closure's own type has what it captures before its parameters: a
        // variable's too, when its first closure captured something.
        (T::Fn { params: a, ret: r }, T::Fn { params: b, ret: s }) => {
            let own = a.len().min(b.len());
            all(&a[a.len() - own..], &b[b.len() - own..]) && fits(r, s)
        }
        // An array is lent as a slice of all of it.
        (T::Array { elem: a, .. }, T::Slice { elem: b, .. }) => fits(a, b),
        _ => found == wanted,
    }
}

/// What a value is given to.
#[derive(Clone)]
enum Place {
    Field(String),
    Argument,
    Element,
    Variable,
    /// A block's parameter: what a branch of an `if` or `when` gives.
    Branch,
    Result,
}

/// A place, the value put there, and the type of the place.
type Flow = (Place, ValueId, IrType);

fn passed(place: &Place, wanted: &[IrType], given: &[ValueId]) -> Vec<Flow> {
    let pairs = wanted.iter().zip(given);
    pairs
        .map(|(ty, value)| (place.clone(), *value, ty.clone()))
        .collect()
}

/// The places `instr` puts values in.
fn flows(instr: &IrInstr, func: &IrFunction, module: &IrModule) -> Vec<Flow> {
    use IrInstr as I;
    let ty = |v: &ValueId| func.value_type(*v).cloned().unwrap_or(IrType::Infer);
    let one =
        |place: Place, value: &ValueId, wanted: &IrType| vec![(place, *value, wanted.clone())];
    let to_block = |target, args: &[ValueId]| {
        let params = func.block(target).into_iter().flat_map(|b| &b.params);
        let types: Vec<IrType> = params.map(|p| p.ty.clone()).collect();
        passed(&Place::Branch, &types, args)
    };
    match instr {
        I::MakeStruct {
            fields,
            result_ty: IrType::Struct {
                fields: declared, ..
            },
            ..
        } => {
            let pairs = declared.iter().zip(fields);
            pairs
                .map(|((name, ty), value)| (Place::Field(name.clone()), *value, ty.clone()))
                .collect()
        }
        I::MakeTuple {
            elements,
            result_ty: IrType::Tuple(types),
            ..
        } => passed(&Place::Element, types, elements),
        I::MakeVariant {
            variant_idx,
            fields,
            result_ty: IrType::Enum { name, .. },
            ..
        } => {
            let variants = module.enum_variant_fields(name);
            let types = variants.and_then(|v| v.get(*variant_idx));
            passed(&Place::Element, types.map_or(&[], Vec::as_slice), fields)
        }
        I::MakeSome {
            value,
            result_ty: IrType::Option(ty),
            ..
        }
        | I::MakeOk {
            value,
            result_ty: IrType::ResultType(ty, _),
            ..
        }
        | I::MakeErr {
            value,
            result_ty: IrType::ResultType(_, ty),
            ..
        } => one(Place::Element, value, ty),
        I::Call { callee, args, .. } => {
            let params = module.function_by_name(callee).map(|f| &f.params);
            let types: Vec<IrType> = params.into_iter().flatten().map(|p| p.ty.clone()).collect();
            passed(&Place::Argument, &types, args)
        }
        I::CallClosure { closure, args, .. } => match ty(closure) {
            IrType::Fn { params, .. } => {
                // Behind what it captures.
                let own = params.len().saturating_sub(args.len());
                passed(&Place::Argument, &params[own..], args)
            }
            _ => Vec::new(),
        },
        I::AllocArray { elem_ty, init, .. } => {
            passed(&Place::Element, &vec![elem_ty.clone(); init.len()], init)
        }
        I::ArrayStore { array, value, .. } => match ty(array) {
            IrType::Array { elem, .. } => one(Place::Element, value, &elem),
            _ => Vec::new(),
        },
        I::ListPush { list, value } | I::ListSet { list, value, .. } => match ty(list) {
            IrType::List(elem) => one(Place::Element, value, &elem),
            _ => Vec::new(),
        },
        I::ListConcat { lhs, rhs, .. } => one(Place::Argument, rhs, &ty(lhs)),
        I::BuiltinCall { name, args, .. } => match (name.as_str(), args.as_slice()) {
            ("list_insert", [list, _, value]) => match ty(list) {
                IrType::List(elem) => one(Place::Element, value, &elem),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        },
        I::MapSet { map, key, value } => match ty(map) {
            IrType::Map(k, v) => passed(&Place::Element, &[*k, *v], &[*key, *value]),
            _ => Vec::new(),
        },
        I::ChanSend { chan, value } => match ty(chan) {
            IrType::Chan(elem) => one(Place::Element, value, &elem),
            _ => Vec::new(),
        },
        I::CellNew { init, elem_ty, .. } => one(Place::Variable, init, elem_ty),
        I::CellStore { cell, value } => match ty(cell) {
            IrType::MutRef(of) => one(Place::Variable, value, &of),
            _ => Vec::new(),
        },
        I::Br { target, args } => to_block(*target, args),
        I::CondBr {
            then_block,
            then_args,
            else_block,
            else_args,
            ..
        } => {
            let mut all = to_block(*then_block, then_args);
            all.extend(to_block(*else_block, else_args));
            all
        }
        I::Return { values } => {
            let types = vec![func.return_ty.clone(); values.len()];
            passed(&Place::Result, &types, values)
        }
        _ => Vec::new(),
    }
}

/// Rejects a value where one of another type belongs.
pub(super) fn check(module: &IrModule) -> Result<(), LowerError> {
    for func in module.functions() {
        for instr in func.blocks().iter().flat_map(|b| &b.instrs) {
            for (place, value, wanted) in flows(instr, func, module) {
                let wrong = |t: &&IrType| !fits(t, &wanted) && !read_later(&place, t, &wanted);
                if let Some(found) = func.value_type(value).filter(wrong) {
                    let lent = lent_wrongly(found, &wanted, module);
                    return Err(
                        lent.unwrap_or_else(|| mismatch(&place, value, found, &wanted, func))
                    );
                }
            }
        }
    }
    Ok(())
}

/// Rejects `val a: bool = zeros(3)`, and `a = zeros(3)` for a `bool`. The
/// checker compares what it can type; what a built-in gives that it leaves to
/// lowering is compared here. `annotation` is where the type is written.
pub(super) fn check_bound(
    found: &IrType,
    wanted: &IrType,
    init: Span,
    annotation: Option<Span>,
) -> Result<(), LowerError> {
    if fits(found, wanted) {
        return Ok(());
    }
    let (found, wanted) = (hints::type_name(found), hints::type_name(wanted));
    let message = match annotation {
        Some(_) => format!("mismatched types: expected `{wanted}`, found `{found}`"),
        None => format!("cannot assign `{found}` to a variable of type `{wanted}`"),
    };
    let mut diag = Diagnostic::error(message)
        .with_code("E0202")
        .with_primary_span(init.start.0, init.end.0, None);
    if let Some(written) = annotation {
        let because = "expected because of this annotation".to_string();
        diag = diag.with_secondary_span(written.start.0, written.end.0, Some(because));
    }
    Err(LowerError::rich("E0202", diag))
}

/// `&mut y` in `if c { &x } else { &mut y }`: the borrow checker compares how
/// the branches lend, and then reads this one.
fn read_later(place: &Place, found: &IrType, wanted: &IrType) -> bool {
    matches!((place, found), (Place::Branch, IrType::MutRef(of)) if fits(of, wanted))
}

/// What the borrow checker says of a record that keeps `&mut x`: how the
/// variable is lent tells more than that the types differ.
fn lent_wrongly(found: &IrType, wanted: &IrType, module: &IrModule) -> Option<LowerError> {
    let both = [found, wanted].map(|t| matches!(t, IrType::MutRef(_)));
    if both[0] == both[1] {
        return None;
    }
    match CfgBorrowCheckerPass.run(&mut module.clone()) {
        Err(PassError::Diag { code, diag }) => Some(LowerError::rich(code, *diag)),
        _ => None,
    }
}

/// How to have values of two types in one list or variable.
fn way_out(place: &Place, found: &IrType, wanted: &IrType) -> Option<String> {
    let named = |t: &IrType| matches!(t, IrType::Struct { .. } | IrType::Enum { .. });
    if !named(found) || !named(wanted) {
        return None;
    }
    let object = match place {
        Place::Element => "`list<dyn Trait>`",
        Place::Branch => "`dyn Trait`",
        _ => return None,
    };
    Some(format!(
        "if one trait fits both, say so in the type: {object}"
    ))
}

fn mismatch(
    place: &Place,
    value: ValueId,
    found: &IrType,
    wanted: &IrType,
    func: &IrFunction,
) -> LowerError {
    let help = way_out(place, found, wanted);
    let (found, wanted) = (hints::type_name(found), hints::type_name(wanted));
    let (code, message) = match place {
        Place::Field(name) => (
            "E0202",
            format!("the field `{name}` is `{wanted}`, but the value is `{found}`"),
        ),
        Place::Argument => (
            "E0110",
            format!("this argument is `{found}`, but the parameter is `{wanted}`"),
        ),
        Place::Element => (
            "E0202",
            format!("this value is `{found}`, but a `{wanted}` is needed here"),
        ),
        Place::Variable => (
            "E0202",
            format!("this value is `{found}`, but the variable holds `{wanted}`"),
        ),
        Place::Branch => (
            "E0202",
            format!("this branch gives `{found}`, but another gives `{wanted}`"),
        ),
        Place::Result => (
            "E0209",
            format!(
                "`{}` returns `{wanted}`, but this value is `{found}`",
                super::placed::written(&func.name)
            ),
        ),
    };
    let mut diag = Diagnostic::error(message).with_code(code);
    if let Some(byte) = func.span_table.get_for_val(value).filter(|b| *b > 0) {
        diag = diag.with_primary_span(byte, byte + 1, None);
    }
    if let Some(help) = help {
        diag = diag.with_help(help);
    }
    LowerError::rich(code, diag)
}
