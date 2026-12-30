//! Text and equality for types the backends have no operation for.
//!
//! `ValueToStr` and `Print` know the runtime's own types. A record or choice
//! carries no names at run time and a fixed array is a bare block of memory,
//! so none of them had a text form (known-issues #166). `==` on tuples and
//! fixed arrays compared addresses natively and stopped the interpreter
//! (#201). `json_stringify` wrote `null` for a record inside a container
//! natively, and for a fixed array on both backends (#248). This pass writes a
//! function for each such type, `__iris_show__T`, `__iris_eq__T` and
//! `__iris_json__T`, and calls it instead, so both backends run the same code.
//!
//! A map finds a key by its text. Where that text is one of these, the pass
//! has it written before the map is asked, and lets the map keep the key
//! itself next to it for `map_keys` (`MAP_NOTE_KEY`).
//!
//! It runs before `TypeInferPass`, which reports what is left: a value that
//! holds something with no text (a function, a channel).

use std::collections::{HashMap, HashSet, VecDeque};

use crate::error::PassError;
use crate::ir::block::{BlockId, IrBlock};
use crate::ir::function::{IrFunction, Param};
use crate::ir::instr::{BinOp, IrInstr, ScalarUnaryOp};
use crate::ir::module::{IrFunctionBuilder, IrModule};
use crate::ir::types::{DType, IrType};
use crate::ir::value::ValueId;
use crate::lower::mangle_ir_type;
use crate::pass::Pass;

const SHOW: &str = "__iris_show__";
const EQ: &str = "__iris_eq__";
const HAS: &str = "__iris_has__";
const JSON: &str = "__iris_json__";
/// The runtime's own function, for the types it knows.
const JSON_BUILTIN: &str = "json_stringify";
/// `map_note_key(map, text, key)`: the entry at `text` keeps its key.
pub(crate) const MAP_NOTE_KEY: &str = "map_note_key";
/// `map_key_values(map)`: the keys a map kept, in the order of its entries.
pub(crate) const MAP_KEY_VALUES: &str = "map_key_values";
/// The text of what the program's entry function returns, for evaluation.
pub(crate) const RESULT_TEXT: &str = "__iris_result_text";
/// What a program runs whose `main` returns a `result`: it writes an `err` to standard error and
/// gives the exit status.
pub(crate) const MAIN_STATUS: &str = "__iris_main_status";

pub struct DeriveOpsPass;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Op {
    Show,
    Eq,
    /// Whether a list holds a value: named by the list's type.
    Has,
    Json,
}

impl Pass for DeriveOpsPass {
    fn name(&self) -> &'static str {
        "DeriveOps"
    }

    fn run(&mut self, module: &mut IrModule) -> Result<(), PassError> {
        let mut own: Vec<IrFunction> = (module.functions().iter())
            .filter_map(|f| status_of(f, module))
            .collect();
        own.extend(result_text(module));
        for func in own {
            module
                .add_function(func)
                .expect("the entry's own functions are added once");
        }
        let mut wanted: VecDeque<(Op, IrType)> = VecDeque::new();
        let mut functions = std::mem::take(&mut module.functions);
        for func in &mut functions {
            rewrite(func, module, &mut wanted);
        }
        module.functions = functions;

        let mut made: HashSet<String> = HashSet::new();
        while let Some((op, ty)) = wanted.pop_front() {
            let name = fn_name(op, &ty);
            if !made.insert(name.clone()) || module.function_by_name(&name).is_some() {
                continue;
            }
            let func = Deriver {
                module,
                b: IrFunctionBuilder::new(name, params(op, &ty), result_type(op)),
                wanted: &mut wanted,
            }
            .build(op, &ty);
            module
                .add_function(func)
                .expect("each derived function is added once");
        }
        Ok(())
    }
}

/// How evaluation shows what the entry function returned.
pub(crate) enum ShownResult<'m> {
    /// Run this function and print its value: a number, a truth value or text.
    Value(&'m IrFunction),
    /// Run the entry function. What it returns has no text form.
    Nothing(&'m IrFunction),
}

/// What to run for `--emit eval`: the entry function, or the one that turns
/// its list, record or other compound result into text. Both backends ask here, so
/// they print the same (known-issues #301).
pub(crate) fn shown_result(module: &IrModule) -> Option<ShownResult<'_>> {
    let entry = crate::eval_entry(module)?;
    Some(if printed_directly(&entry.return_ty) {
        ShownResult::Value(entry)
    } else if let Some(text) = module.function_by_name(RESULT_TEXT) {
        ShownResult::Value(text)
    } else {
        ShownResult::Nothing(entry)
    })
}

/// Whether the native wrapper has a call that prints `ty`.
fn printed_directly(ty: &IrType) -> bool {
    matches!(
        ty,
        IrType::Str
            | IrType::Scalar(
                DType::I64
                    | DType::I32
                    | DType::U64
                    | DType::USize
                    | DType::F64
                    | DType::F32
                    | DType::Bool
            )
    )
}

/// `RESULT_TEXT` for a module whose entry returns a value that needs it.
fn result_text(module: &IrModule) -> Option<IrFunction> {
    let entry = crate::eval_entry(module)?;
    let ty = entry.return_ty.clone();
    if printed_directly(&ty)
        || is_unit(&ty)
        || module.function_by_name(RESULT_TEXT).is_some()
        || find_part(&ty, module, &mut HashSet::new(), &|t| {
            matches!(t, IrType::Infer)
        })
        .is_some()
        || part_without_text(&ty, module).is_some()
    {
        return None;
    }
    let mut b = IrFunctionBuilder::new(RESULT_TEXT.to_owned(), Vec::new(), IrType::Str);
    let value = call_entry(&mut b, entry);
    if entry.name == "main" && matches!(ty, IrType::ResultType(..)) {
        let failed = report_err(&mut b, value, &ty, module);
        b.push_instr(IrInstr::ProcessExit { code: failed }, None);
        // Not reached; a block ends in a jump or a return.
        let nothing = b.fresh_value();
        b.push_instr(
            IrInstr::ConstStr {
                result: nothing,
                value: String::new(),
            },
            Some(IrType::Str),
        );
        b.push_instr(
            IrInstr::Return {
                values: vec![nothing],
            },
            None,
        );
        b.set_current_block(WORKED);
    }
    let text = b.fresh_value();
    b.push_instr(
        IrInstr::ValueToStr {
            result: text,
            operand: value,
        },
        Some(IrType::Str),
    );
    b.push_instr(IrInstr::Return { values: vec![text] }, None);
    Some(b.build())
}

/// Starts `b` with a call of the entry function.
fn call_entry(b: &mut IrFunctionBuilder, entry: &IrFunction) -> ValueId {
    let block = b.create_block(Some("entry"));
    b.set_current_block(block);
    let value = b.fresh_value();
    b.push_instr(
        IrInstr::Call {
            result: Some(value),
            callee: entry.name.clone(),
            args: Vec::new(),
            result_ty: Some(entry.return_ty.clone()),
        },
        Some(entry.return_ty.clone()),
    );
    value
}

/// The block after `report_err` where the result is an `ok`: the second one that is made.
const WORKED: BlockId = BlockId(1);

/// Goes to `WORKED` unless `value`, the result of `main`, is an `err`. That is written to standard
/// error, in the block that `b` goes on with. Returns the 1 to end the program with.
fn report_err(
    b: &mut IrFunctionBuilder,
    value: ValueId,
    ty: &IrType,
    module: &IrModule,
) -> ValueId {
    let IrType::ResultType(_, err_ty) = ty else {
        unreachable!("only a result can be an `err`")
    };
    let worked = b.create_block(Some("worked"));
    debug_assert_eq!(worked, WORKED);
    let failed = b.create_block(Some("failed"));
    let is_ok = b.fresh_value();
    b.push_instr(
        IrInstr::IsOk {
            result: is_ok,
            operand: value,
        },
        Some(IrType::Scalar(DType::Bool)),
    );
    b.push_instr(
        IrInstr::CondBr {
            cond: is_ok,
            then_block: worked,
            then_args: Vec::new(),
            else_block: failed,
            else_args: Vec::new(),
        },
        None,
    );
    b.set_current_block(failed);
    let shown = part_without_text(err_ty, module).is_none();
    let start = b.fresh_value();
    b.push_instr(
        IrInstr::ConstStr {
            result: start,
            value: match shown {
                true => "error: ".to_owned(),
                false => "error: it returned an `err`".to_owned(),
            },
        },
        Some(IrType::Str),
    );
    let mut message = start;
    if shown {
        let why = b.fresh_value();
        b.push_instr(
            IrInstr::ResultUnwrapErr {
                result: why,
                operand: value,
                result_ty: (**err_ty).clone(),
            },
            Some((**err_ty).clone()),
        );
        let text = if **err_ty == IrType::Str {
            why
        } else {
            let text = b.fresh_value();
            b.push_instr(
                IrInstr::ValueToStr {
                    result: text,
                    operand: why,
                },
                Some(IrType::Str),
            );
            text
        };
        message = b.fresh_value();
        b.push_instr(
            IrInstr::StrConcat {
                result: message,
                lhs: start,
                rhs: text,
            },
            Some(IrType::Str),
        );
    }
    let written = b.fresh_value();
    b.push_instr(
        IrInstr::BuiltinCall {
            result: written,
            name: "eprint_line".to_owned(),
            args: vec![message],
            result_ty: i64_ty(),
        },
        Some(i64_ty()),
    );
    number(b, 1)
}

fn number(b: &mut IrFunctionBuilder, value: i64) -> ValueId {
    let result = b.fresh_value();
    b.push_instr(
        IrInstr::ConstInt {
            result,
            value,
            ty: i64_ty(),
        },
        Some(i64_ty()),
    );
    result
}

/// The function that runs `started`, a `main` or a test, where that returns a `result`.
pub(crate) fn status_name(started: &str) -> String {
    match started {
        "main" => MAIN_STATUS.to_owned(),
        test => format!("__iris_status_of_{test}"),
    }
}

/// `status_name` for a `main` or a test that returns a `result`. Without it an `err` of `main` went
/// unseen: the program wrote nothing and ended as if it had worked. Also for a `main` that returns
/// text, a list or anything else that is no number, and ended with a part of its address.
fn status_of(started: &IrFunction, module: &IrModule) -> Option<IrFunction> {
    let ty = started.return_ty.clone();
    let name = status_name(&started.name);
    let wanted = match started.name.as_str() {
        // A native program ends with an `i64`, or with 0 where `main` gives nothing.
        "main" => !is_unit(&ty) && ty != i64_ty(),
        name => name.starts_with("test_") && matches!(ty, IrType::ResultType(..)),
    };
    if !wanted || !started.params.is_empty() || module.function_by_name(&name).is_some() {
        return None;
    }
    let mut b = IrFunctionBuilder::new(name, Vec::new(), i64_ty());
    let value = call_entry(&mut b, started);
    let status = match &ty {
        IrType::ResultType(..) => {
            let failed = report_err(&mut b, value, &ty, module);
            b.push_instr(
                IrInstr::Return {
                    values: vec![failed],
                },
                None,
            );
            b.set_current_block(WORKED);
            number(&mut b, 0)
        }
        IrType::Scalar(t) if t.is_integer() => {
            let status = b.fresh_value();
            b.push_instr(
                IrInstr::Cast {
                    result: status,
                    operand: value,
                    from_ty: ty.clone(),
                    to_ty: i64_ty(),
                },
                Some(i64_ty()),
            );
            status
        }
        _ => number(&mut b, 0),
    };
    b.push_instr(
        IrInstr::Return {
            values: vec![status],
        },
        None,
    );
    Some(b.build())
}

/// The part of `ty` that has no text form on any backend, if any: a function,
/// a trait object or a handle, looking inside records and choices.
pub(crate) fn part_without_text(ty: &IrType, module: &IrModule) -> Option<IrType> {
    find_part(ty, module, &mut HashSet::new(), &|t| {
        matches!(
            t,
            IrType::TraitObject { .. }
                | IrType::Fn { .. }
                | IrType::Slice { .. }
                | IrType::Chan(_)
                | IrType::Task(_)
                | IrType::TaskGroup
                | IrType::WeakRef(_)
                | IrType::Atomic(_)
                | IrType::Mutex(_)
        )
    })
}

/// The first part of `ty` that `wanted` accepts, records and choices opened.
pub(crate) fn find_part(
    ty: &IrType,
    module: &IrModule,
    seen: &mut HashSet<String>,
    wanted: &dyn Fn(&IrType) -> bool,
) -> Option<IrType> {
    if wanted(ty) {
        return Some(ty.clone());
    }
    match ty {
        IrType::Struct { name, .. } => {
            if !seen.insert(name.clone()) {
                return None;
            }
            fields_of(ty, module)
                .iter()
                .find_map(|(_, t)| find_part(t, module, seen, wanted))
        }
        IrType::Enum { name, .. } => {
            if !seen.insert(name.clone()) {
                return None;
            }
            module
                .enum_variant_fields(name)
                .into_iter()
                .flatten()
                .flatten()
                .find_map(|t| find_part(t, module, seen, wanted))
        }
        IrType::List(e) | IrType::Option(e) | IrType::MutRef(e) | IrType::Array { elem: e, .. } => {
            find_part(e, module, seen, wanted)
        }
        IrType::Map(a, b) | IrType::ResultType(a, b) => {
            find_part(a, module, seen, wanted).or_else(|| find_part(b, module, seen, wanted))
        }
        IrType::Tuple(ts) => ts.iter().find_map(|t| find_part(t, module, seen, wanted)),
        _ => None,
    }
}

fn is_unit(ty: &IrType) -> bool {
    matches!(ty, IrType::Struct { name, fields } if fields.is_empty() && (name == "unit" || name.is_empty()))
        || matches!(ty, IrType::Tuple(ts) if ts.is_empty())
}

fn fields_of(ty: &IrType, module: &IrModule) -> Vec<(String, IrType)> {
    match ty {
        IrType::Struct { name, fields } => module
            .struct_def(name)
            .cloned()
            .unwrap_or_else(|| fields.to_vec()),
        _ => Vec::new(),
    }
}

/// Whether the backends lack `op` for `ty` and this pass can write it.
fn derives(op: Op, ty: &IrType, module: &IrModule) -> bool {
    let holds = |wanted: &dyn Fn(&IrType) -> bool| {
        find_part(ty, module, &mut HashSet::new(), wanted).is_some()
    };
    match op {
        Op::Show | Op::Json => {
            // The runtime writes `()` itself, but does not know one in a container.
            let holds_unit = |t: &IrType| match t {
                IrType::List(e) | IrType::Option(e) | IrType::Map(_, e) => is_unit(e),
                IrType::ResultType(a, b) => is_unit(a) || is_unit(b),
                IrType::Tuple(ts) => ts.iter().any(is_unit),
                _ => false,
            };
            holds(&|t| {
                matches!(t, IrType::Enum { .. } | IrType::Array { .. })
                    || op == Op::Show && holds_unit(t)
                    || matches!(t, IrType::Struct { .. }) && (op == Op::Json || !is_unit(t))
            }) && part_without_text(ty, module).is_none()
        }
        // The runtime compares numbers and text itself.
        Op::Has => {
            matches!(ty, IrType::List(e) if !matches!(**e, IrType::Scalar(_) | IrType::Str))
                && part_without_text(ty, module).is_none()
        }
        Op::Eq => {
            let compared = |t: &IrType| {
                matches!(t, IrType::Array { .. })
                    || matches!(t, IrType::Tuple(ts) if !ts.is_empty())
            };
            // A record inside a container is a pointer to the runtime.
            let boxed_record = |t: &IrType| match t {
                IrType::List(e) | IrType::Option(e) => is_record(e),
                IrType::Map(_, e) => is_record(e),
                IrType::ResultType(a, b) => is_record(a) || is_record(b),
                IrType::Enum { name, .. } => module
                    .enum_variant_fields(name)
                    .is_some_and(|vs| vs.iter().flatten().any(is_record)),
                _ => false,
            };
            holds(&|t| compared(t) || boxed_record(t)) && part_without_text(ty, module).is_none()
        }
    }
}

fn is_record(ty: &IrType) -> bool {
    matches!(ty, IrType::Struct { .. }) && !is_unit(ty)
}

fn fn_name(op: Op, ty: &IrType) -> String {
    let prefix = match op {
        Op::Show => SHOW,
        Op::Eq => EQ,
        Op::Has => HAS,
        Op::Json => JSON,
    };
    format!("{prefix}{}", mangle_ir_type(ty))
}

fn params(op: Op, ty: &IrType) -> Vec<Param> {
    let param = |name: &str, ty: &IrType| Param {
        name: name.to_string(),
        ty: ty.clone(),
    };
    match (op, ty) {
        (Op::Show | Op::Json, _) => vec![param("a", ty)],
        (Op::Has, IrType::List(e)) => vec![param("a", ty), param("wanted", e)],
        _ => vec![param("a", ty), param("b", ty)],
    }
}

fn result_type(op: Op) -> IrType {
    match op {
        Op::Show | Op::Json => IrType::Str,
        Op::Eq | Op::Has => IrType::Scalar(DType::Bool),
    }
}

/// Replace the operations of `func` that this pass provides by calls.
fn rewrite(func: &mut IrFunction, module: &IrModule, wanted: &mut VecDeque<(Op, IrType)>) {
    let mut next = func.next_value;
    let IrFunction {
        blocks,
        value_types,
        span_table,
        ..
    } = func;
    for block in blocks {
        let mut i = 0;
        while i < block.instrs.len() {
            if let Some(added) = key_by_text(block, i, value_types, &mut next, module) {
                // The key's text is written before, and noted after, the
                // instruction; the loop goes on with the first of them.
                for _ in 0..added {
                    span_table.insert_before(block.id.0, i);
                }
            }
            let ty_of = |v: &ValueId| value_types.get(v).cloned();
            match block.instrs[i].clone() {
                IrInstr::ValueToStr { result, operand } => {
                    if let Some(ty) = ty_of(&operand).filter(|t| derives(Op::Show, t, module)) {
                        block.instrs[i] = call(result, Op::Show, &ty, vec![operand]);
                        wanted.push_back((Op::Show, ty));
                    }
                }
                IrInstr::BuiltinCall {
                    result, name, args, ..
                } if name == JSON_BUILTIN && args.len() == 1 => {
                    if let Some(ty) = ty_of(&args[0]).filter(|t| derives(Op::Json, t, module)) {
                        block.instrs[i] = call(result, Op::Json, &ty, args);
                        wanted.push_back((Op::Json, ty));
                    }
                }
                IrInstr::Print { operand } => {
                    if let Some(ty) = ty_of(&operand).filter(|t| derives(Op::Show, t, module)) {
                        let text = ValueId(next);
                        next += 1;
                        value_types.insert(text, IrType::Str);
                        block.instrs[i] = IrInstr::Print { operand: text };
                        span_table.insert_before(block.id.0, i);
                        block
                            .instrs
                            .insert(i, call(text, Op::Show, &ty, vec![operand]));
                        wanted.push_back((Op::Show, ty));
                        i += 1;
                    }
                }
                IrInstr::ListContains {
                    result,
                    list,
                    value,
                } => {
                    if let Some(ty) = ty_of(&list).filter(|t| derives(Op::Has, t, module)) {
                        block.instrs[i] = call(result, Op::Has, &ty, vec![list, value]);
                        wanted.push_back((Op::Has, ty));
                    }
                }
                IrInstr::BinOp {
                    result,
                    op: op @ (BinOp::CmpEq | BinOp::CmpNe),
                    lhs,
                    rhs,
                    ..
                } => {
                    if let Some(ty) = ty_of(&lhs).filter(|t| derives(Op::Eq, t, module)) {
                        if op == BinOp::CmpEq {
                            block.instrs[i] = call(result, Op::Eq, &ty, vec![lhs, rhs]);
                        } else {
                            let same = ValueId(next);
                            next += 1;
                            let bool_ty = IrType::Scalar(DType::Bool);
                            value_types.insert(same, bool_ty.clone());
                            block.instrs[i] = IrInstr::UnaryOp {
                                result,
                                op: ScalarUnaryOp::Not,
                                operand: same,
                                ty: bool_ty,
                            };
                            span_table.insert_before(block.id.0, i);
                            block
                                .instrs
                                .insert(i, call(same, Op::Eq, &ty, vec![lhs, rhs]));
                            i += 1;
                        }
                        wanted.push_back((Op::Eq, ty));
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }
    func.next_value = next;
}

/// Whether a map keeps keys of `ty` themselves: they are not read back from
/// their text, as numbers are.
pub(crate) fn kept_as_values(ty: &IrType) -> bool {
    !matches!(
        ty,
        IrType::Str | IrType::Scalar(_) | IrType::Infer | IrType::TypeParam(_)
    )
}

/// Whether a part of `ty` has a `drop`.
pub(crate) fn holds_drop(ty: &IrType, module: &IrModule) -> bool {
    find_part(
        ty,
        module,
        &mut HashSet::new(),
        &|t| matches!(t, IrType::Struct { name, .. } if module.find_drop_method(name).is_some()),
    )
    .is_some()
}

/// Makes the map instruction `i` of `block` look its key up by a text written
/// before it. Returns how many instructions this added.
fn key_by_text(
    block: &mut IrBlock,
    i: usize,
    value_types: &mut HashMap<ValueId, IrType>,
    next: &mut u32,
    module: &IrModule,
) -> Option<usize> {
    let sets = matches!(block.instrs[i], IrInstr::MapSet { .. });
    let (IrInstr::MapSet { map, key, .. }
    | IrInstr::MapGet { map, key, .. }
    | IrInstr::MapContains { map, key, .. }
    | IrInstr::MapRemove { map, key }) = &mut block.instrs[i]
    else {
        return None;
    };
    let ty = value_types.get(key)?;
    if !kept_as_values(ty) || part_without_text(ty, module).is_some() {
        return None;
    }
    // A key with a `drop` is dropped where the program is done with it, so
    // the map does not keep it.
    let sets = sets && !holds_drop(ty, module);
    let mut fresh = |ty: IrType| {
        let v = ValueId(*next);
        *next += 1;
        value_types.insert(v, ty);
        v
    };
    let (map, operand) = (*map, *key);
    let text = fresh(IrType::Str);
    *key = text;
    if sets {
        let result = fresh(i64_ty());
        let note = IrInstr::BuiltinCall {
            result,
            name: MAP_NOTE_KEY.into(),
            args: vec![map, text, operand],
            result_ty: i64_ty(),
        };
        block.instrs.insert(i + 1, note);
    }
    let write = IrInstr::ValueToStr {
        result: text,
        operand,
    };
    block.instrs.insert(i, write);
    Some(if sets { 2 } else { 1 })
}

fn call(result: ValueId, op: Op, ty: &IrType, args: Vec<ValueId>) -> IrInstr {
    IrInstr::Call {
        result: Some(result),
        callee: fn_name(op, ty),
        args,
        result_ty: Some(result_type(op)),
    }
}

/// Writes one derived function.
struct Deriver<'a> {
    module: &'a IrModule,
    b: IrFunctionBuilder,
    wanted: &'a mut VecDeque<(Op, IrType)>,
}

impl Deriver<'_> {
    fn build(mut self, op: Op, ty: &IrType) -> IrFunction {
        let entry = self.b.create_block(Some("entry"));
        self.b.set_current_block(entry);
        let a = self.b.add_block_param(entry, Some("a"), ty.clone());
        let result = match op {
            Op::Show => self.show_body(a, ty),
            Op::Json => self.json_body(a, ty),
            Op::Eq => {
                let b = self.b.add_block_param(entry, Some("b"), ty.clone());
                self.eq_body(a, b, ty)
            }
            Op::Has => {
                let IrType::List(elem) = ty else {
                    unreachable!("only a list is searched")
                };
                let wanted = self
                    .b
                    .add_block_param(entry, Some("wanted"), (**elem).clone());
                let n = self.length(a, ty);
                let missing = self.every(n, |d, i| {
                    let x = d.element(a, i, ty);
                    let s = d.same(x, wanted, elem);
                    d.not(s)
                });
                self.not(missing)
            }
        };
        self.b.push_instr(
            IrInstr::Return {
                values: vec![result],
            },
            None,
        );
        self.b.build()
    }

    fn emit(&mut self, ty: IrType, make: impl FnOnce(ValueId) -> IrInstr) -> ValueId {
        let v = self.b.fresh_value();
        self.b.push_instr(make(v), Some(ty));
        v
    }

    fn text(&mut self, s: impl Into<String>) -> ValueId {
        let value = s.into();
        self.emit(IrType::Str, |result| IrInstr::ConstStr { result, value })
    }

    fn join(&mut self, lhs: ValueId, rhs: ValueId) -> ValueId {
        self.emit(IrType::Str, |result| IrInstr::StrConcat {
            result,
            lhs,
            rhs,
        })
    }

    fn join_text(&mut self, lhs: ValueId, s: &str) -> ValueId {
        let rhs = self.text(s);
        self.join(lhs, rhs)
    }

    fn int(&mut self, value: i64) -> ValueId {
        let ty = i64_ty();
        self.emit(ty.clone(), |result| IrInstr::ConstInt { result, value, ty })
    }

    fn boolean(&mut self, value: bool) -> ValueId {
        self.emit(bool_ty(), |result| IrInstr::ConstBool { result, value })
    }

    fn bin(&mut self, op: BinOp, lhs: ValueId, rhs: ValueId, ty: IrType) -> ValueId {
        // The instruction's type is its result's: `bool` for a comparison.
        let ty = if op == BinOp::Add { ty } else { bool_ty() };
        self.emit(ty.clone(), |result| IrInstr::BinOp {
            result,
            op,
            lhs,
            rhs,
            ty,
        })
    }

    fn branch(&mut self, cond: ValueId, yes: BlockId, no: (BlockId, Vec<ValueId>)) {
        self.b.push_instr(
            IrInstr::CondBr {
                cond,
                then_block: yes,
                then_args: vec![],
                else_block: no.0,
                else_args: no.1,
            },
            None,
        );
    }

    fn jump(&mut self, target: BlockId, args: Vec<ValueId>) {
        self.b.push_instr(IrInstr::Br { target, args }, None);
    }

    fn field(&mut self, base: ValueId, field_index: usize, ty: &IrType) -> ValueId {
        let result_ty = ty.clone();
        self.emit(ty.clone(), |result| IrInstr::GetField {
            result,
            base,
            field_index,
            result_ty,
        })
    }

    fn tuple_part(&mut self, base: ValueId, index: usize, ty: &IrType) -> ValueId {
        let result_ty = ty.clone();
        self.emit(ty.clone(), |result| IrInstr::GetElement {
            result,
            base,
            index,
            result_ty,
        })
    }

    fn payload(&mut self, operand: ValueId, variant: usize, field: usize, ty: &IrType) -> ValueId {
        let result_ty = ty.clone();
        self.emit(ty.clone(), |result| IrInstr::ExtractVariantField {
            result,
            operand,
            variant_idx: variant,
            field_idx: field,
            result_ty,
        })
    }

    fn element(&mut self, of: ValueId, index: ValueId, container: &IrType) -> ValueId {
        match container {
            IrType::Array { elem, .. } => {
                let elem_ty = (**elem).clone();
                self.emit(elem_ty.clone(), |result| IrInstr::ArrayLoad {
                    result,
                    array: of,
                    index,
                    elem_ty,
                })
            }
            IrType::List(elem) => {
                let elem_ty = (**elem).clone();
                self.emit(elem_ty.clone(), |result| IrInstr::ListGet {
                    result,
                    list: of,
                    index,
                    elem_ty,
                })
            }
            other => unreachable!("`{other}` has no elements"),
        }
    }

    fn length(&mut self, of: ValueId, container: &IrType) -> ValueId {
        match container {
            IrType::Array { len, .. } => self.int(*len as i64),
            _ => self.emit(i64_ty(), |result| IrInstr::ListLen { result, list: of }),
        }
    }

    /// A value inside another, as text: a string is quoted there.
    fn show(&mut self, v: ValueId, ty: &IrType) -> ValueId {
        if *ty == IrType::Str {
            let open = self.text("\"");
            let quoted = self.join(open, v);
            return self.join_text(quoted, "\"");
        }
        if derives(Op::Show, ty, self.module) {
            self.wanted.push_back((Op::Show, ty.clone()));
            let instr_ty = ty.clone();
            return self.emit(IrType::Str, |r| call(r, Op::Show, &instr_ty, vec![v]));
        }
        self.emit(IrType::Str, |result| IrInstr::ValueToStr {
            result,
            operand: v,
        })
    }

    /// `parts` after `open`, separated by ", ", then `close`.
    fn show_parts(
        &mut self,
        open: String,
        parts: &[(String, ValueId, IrType)],
        close: &str,
    ) -> ValueId {
        let mut out = self.text(open);
        for (i, (label, v, ty)) in parts.iter().enumerate() {
            let before = format!("{}{label}", if i > 0 { ", " } else { "" });
            if !before.is_empty() {
                out = self.join_text(out, &before);
            }
            let shown = self.show(*v, ty);
            out = self.join(out, shown);
        }
        self.join_text(out, close)
    }

    fn show_body(&mut self, v: ValueId, ty: &IrType) -> ValueId {
        match ty {
            IrType::Struct { name, .. } => {
                let shown = source_name(name, self.module);
                let fields = fields_of(ty, self.module);
                if fields.is_empty() {
                    return self.text(shown);
                }
                let parts: Vec<_> = fields
                    .iter()
                    .enumerate()
                    .map(|(i, (n, t))| (format!("{n}: "), self.field(v, i, t), t.clone()))
                    .collect();
                self.show_parts(format!("{shown} {{ "), &parts, " }")
            }
            IrType::Tuple(ts) => {
                let parts: Vec<_> = ts
                    .iter()
                    .enumerate()
                    .map(|(i, t)| (String::new(), self.tuple_part(v, i, t), t.clone()))
                    .collect();
                self.show_parts("(".into(), &parts, ")")
            }
            IrType::Enum { name, .. } => self.show_choice(v, name),
            IrType::Array { elem, .. } | IrType::List(elem) => {
                let elem = (**elem).clone();
                let container = ty.clone();
                let n = self.length(v, ty);
                self.joined(n, ["[", ", ", "]"], |d, i| {
                    let e = d.element(v, i, &container);
                    d.show(e, &elem)
                })
            }
            IrType::Map(_, val) => {
                let (val, keys, keys_ty) = ((**val).clone(), self.key_texts(v), key_texts_ty());
                let n = self.length(keys, &keys_ty);
                self.joined(n, ["{", ", ", "}"], |d, i| {
                    let key = d.element(keys, i, &keys_ty);
                    // Keys are quoted whatever their type, as in a map the
                    // runtime shows.
                    let open = d.text("\"");
                    let quoted = d.join(open, key);
                    let label = d.join_text(quoted, "\": ");
                    let value = d.map_value(v, key, &val);
                    let shown = d.show(value, &val);
                    d.join(label, shown)
                })
            }
            IrType::Option(inner) => {
                let is_some = self.emit(bool_ty(), |result| IrInstr::IsSome { result, operand: v });
                self.either(
                    is_some,
                    IrType::Str,
                    |d| {
                        let x = d.unwrap_option(v, inner);
                        d.show_parts(
                            "some(".into(),
                            &[(String::new(), x, (**inner).clone())],
                            ")",
                        )
                    },
                    |d| d.text("none"),
                )
            }
            IrType::ResultType(ok, err) => {
                let is_ok = self.emit(bool_ty(), |result| IrInstr::IsOk { result, operand: v });
                self.either(
                    is_ok,
                    IrType::Str,
                    |d| {
                        let x = d.unwrap_result(v, ok, true);
                        d.show_parts("ok(".into(), &[(String::new(), x, (**ok).clone())], ")")
                    },
                    |d| {
                        let x = d.unwrap_result(v, err, false);
                        d.show_parts("err(".into(), &[(String::new(), x, (**err).clone())], ")")
                    },
                )
            }
            IrType::MutRef(inner) => {
                let x = self.load(v, inner);
                self.show(x, inner)
            }
            other => unreachable!("`{other}` has a text form of its own"),
        }
    }

    /// A value as JSON, inside another or not.
    fn json(&mut self, v: ValueId, ty: &IrType) -> ValueId {
        if derives(Op::Json, ty, self.module) {
            self.wanted.push_back((Op::Json, ty.clone()));
            let instr_ty = ty.clone();
            return self.emit(IrType::Str, |r| call(r, Op::Json, &instr_ty, vec![v]));
        }
        self.emit(IrType::Str, |result| IrInstr::BuiltinCall {
            result,
            name: JSON_BUILTIN.into(),
            args: vec![v],
            result_ty: IrType::Str,
        })
    }

    /// `open`, the parts separated by commas, each after its label, `close`.
    fn json_parts(
        &mut self,
        open: &str,
        parts: &[(String, ValueId, IrType)],
        close: &str,
    ) -> ValueId {
        let mut out = self.text(open);
        for (i, (label, v, ty)) in parts.iter().enumerate() {
            let before = format!("{}{label}", if i > 0 { "," } else { "" });
            if !before.is_empty() {
                out = self.join_text(out, &before);
            }
            let written = self.json(*v, ty);
            out = self.join(out, written);
        }
        self.join_text(out, close)
    }

    /// A record is an object with its fields' names, and a choice is its
    /// variant's name and values. The rest has the form the runtimes give the
    /// types they know.
    fn json_body(&mut self, v: ValueId, ty: &IrType) -> ValueId {
        match ty {
            _ if is_unit(ty) => self.text("null"),
            IrType::Struct { .. } => {
                let fields = fields_of(ty, self.module);
                let parts: Vec<_> = fields
                    .iter()
                    .enumerate()
                    .map(|(i, (n, t))| (format!("\"{n}\":"), self.field(v, i, t), t.clone()))
                    .collect();
                self.json_parts("{", &parts, "}")
            }
            IrType::Tuple(ts) => {
                let parts: Vec<_> = ts
                    .iter()
                    .enumerate()
                    .map(|(i, t)| (String::new(), self.tuple_part(v, i, t), t.clone()))
                    .collect();
                self.json_parts("[", &parts, "]")
            }
            IrType::Enum { name, .. } => {
                let (names, fields) = self.variants(name);
                if names.is_empty() {
                    return self.text("null");
                }
                self.by_variant(v, names.len(), IrType::Str, |d, i| {
                    let parts: Vec<_> = fields[i]
                        .iter()
                        .enumerate()
                        .map(|(k, t)| (String::new(), d.payload(v, i, k, t), t.clone()))
                        .collect();
                    let open = format!("{{\"tag\":\"{}\",\"fields\":[", names[i]);
                    d.json_parts(&open, &parts, "]}")
                })
            }
            IrType::Array { elem, .. } | IrType::List(elem) => {
                let elem = (**elem).clone();
                let container = ty.clone();
                let n = self.length(v, ty);
                self.joined(n, ["[", ",", "]"], |d, i| {
                    let e = d.element(v, i, &container);
                    d.json(e, &elem)
                })
            }
            IrType::Map(_, val) => {
                let (val, keys, keys_ty) = ((**val).clone(), self.key_texts(v), key_texts_ty());
                let n = self.length(keys, &keys_ty);
                self.joined(n, ["{", ",", "}"], |d, i| {
                    let key = d.element(keys, i, &keys_ty);
                    // A JSON key is a string, whatever the key's type.
                    let quoted = d.json(key, &IrType::Str);
                    let label = d.join_text(quoted, ":");
                    let value = d.map_value(v, key, &val);
                    let written = d.json(value, &val);
                    d.join(label, written)
                })
            }
            IrType::Option(inner) => {
                let is_some = self.emit(bool_ty(), |result| IrInstr::IsSome { result, operand: v });
                self.either(
                    is_some,
                    IrType::Str,
                    |d| {
                        let x = d.unwrap_option(v, inner);
                        d.json(x, inner)
                    },
                    |d| d.text("null"),
                )
            }
            IrType::ResultType(ok, err) => {
                let is_ok = self.emit(bool_ty(), |result| IrInstr::IsOk { result, operand: v });
                self.either(
                    is_ok,
                    IrType::Str,
                    |d| {
                        let x = d.unwrap_result(v, ok, true);
                        d.json_parts("{\"ok\":", &[(String::new(), x, (**ok).clone())], "}")
                    },
                    |d| {
                        let x = d.unwrap_result(v, err, false);
                        d.json_parts("{\"err\":", &[(String::new(), x, (**err).clone())], "}")
                    },
                )
            }
            IrType::MutRef(inner) => {
                let x = self.load(v, inner);
                self.json(x, inner)
            }
            other => unreachable!("the runtime writes `{other}` as JSON"),
        }
    }

    fn load(&mut self, cell: ValueId, ty: &IrType) -> ValueId {
        let result_ty = ty.clone();
        self.emit(ty.clone(), |result| IrInstr::CellLoad {
            result,
            cell,
            result_ty,
        })
    }

    fn unwrap_option(&mut self, operand: ValueId, ty: &IrType) -> ValueId {
        let result_ty = ty.clone();
        self.emit(ty.clone(), |result| IrInstr::OptionUnwrap {
            result,
            operand,
            result_ty,
        })
    }

    fn unwrap_result(&mut self, operand: ValueId, ty: &IrType, ok: bool) -> ValueId {
        let result_ty = ty.clone();
        self.emit(ty.clone(), |result| {
            if ok {
                IrInstr::ResultUnwrap {
                    result,
                    operand,
                    result_ty,
                }
            } else {
                IrInstr::ResultUnwrapErr {
                    result,
                    operand,
                    result_ty,
                }
            }
        })
    }

    /// The text of each key of `map`, by which it finds the entry.
    fn key_texts(&mut self, map: ValueId) -> ValueId {
        self.emit(key_texts_ty(), |result| IrInstr::MapKeys { result, map })
    }

    /// The value at `key`, which the map has.
    fn map_value(&mut self, map: ValueId, key: ValueId, ty: &IrType) -> ValueId {
        let val_ty = ty.clone();
        let found = self.emit(IrType::Option(Box::new(ty.clone())), |result| {
            IrInstr::MapGet {
                result,
                map,
                key,
                val_ty,
            }
        });
        self.unwrap_option(found, ty)
    }

    /// The value of `yes` or of `no`, by `cond`.
    fn either(
        &mut self,
        cond: ValueId,
        ty: IrType,
        yes: impl FnOnce(&mut Self) -> ValueId,
        no: impl FnOnce(&mut Self) -> ValueId,
    ) -> ValueId {
        let then_block = self.b.create_block(Some("yes"));
        let else_block = self.b.create_block(Some("no"));
        let merge = self.b.create_block(Some("merge"));
        let out = self.b.add_block_param(merge, Some("out"), ty);
        self.branch(cond, then_block, (else_block, vec![]));
        self.b.set_current_block(then_block);
        let v = yes(self);
        self.jump(merge, vec![v]);
        self.b.set_current_block(else_block);
        let v = no(self);
        self.jump(merge, vec![v]);
        self.b.set_current_block(merge);
        out
    }

    /// The text of `n` items between an opening, with a separator, and a close.
    fn joined(
        &mut self,
        n: ValueId,
        [open, separator, close]: [&str; 3],
        mut item: impl FnMut(&mut Self, ValueId) -> ValueId,
    ) -> ValueId {
        let head = self.b.create_block(Some("next"));
        let body = self.b.create_block(Some("item"));
        let done = self.b.create_block(Some("done"));
        let i = self.b.add_block_param(head, Some("i"), i64_ty());
        let out = self.b.add_block_param(head, Some("out"), IrType::Str);
        let sep = self.b.add_block_param(head, Some("sep"), IrType::Str);
        let start = [self.int(0), self.text(open), self.text("")];
        self.jump(head, start.to_vec());
        self.b.set_current_block(head);
        let more = self.bin(BinOp::CmpLt, i, n, i64_ty());
        self.branch(more, body, (done, vec![]));
        self.b.set_current_block(body);
        let shown = item(self, i);
        let with_sep = self.join(out, sep);
        let grown = self.join(with_sep, shown);
        let one = self.int(1);
        let next = self.bin(BinOp::Add, i, one, i64_ty());
        let comma = self.text(separator);
        self.jump(head, vec![next, grown, comma]);
        self.b.set_current_block(done);
        self.join_text(out, close)
    }

    fn variants(&self, name: &str) -> (Vec<String>, Vec<Vec<IrType>>) {
        let names = self.module.enum_def(name).cloned().unwrap_or_default();
        let mut fields = self
            .module
            .enum_variant_fields(name)
            .cloned()
            .unwrap_or_default();
        fields.resize(names.len(), Vec::new());
        (names, fields)
    }

    /// One block per variant of the choice `v`, joined with a value each.
    fn by_variant(
        &mut self,
        v: ValueId,
        count: usize,
        ty: IrType,
        mut arm: impl FnMut(&mut Self, usize) -> ValueId,
    ) -> ValueId {
        let blocks: Vec<BlockId> = (0..count)
            .map(|_| self.b.create_block(Some("variant")))
            .collect();
        let merge = self.b.create_block(Some("merge"));
        let out = self.b.add_block_param(merge, Some("out"), ty);
        self.b.push_instr(
            IrInstr::SwitchVariant {
                scrutinee: v,
                arms: blocks[..count - 1].iter().copied().enumerate().collect(),
                default_block: Some(blocks[count - 1]),
            },
            None,
        );
        for (i, block) in blocks.into_iter().enumerate() {
            self.b.set_current_block(block);
            let value = arm(self, i);
            self.jump(merge, vec![value]);
        }
        self.b.set_current_block(merge);
        out
    }

    fn show_choice(&mut self, v: ValueId, name: &str) -> ValueId {
        let shown = source_name(name, self.module);
        let (names, fields) = self.variants(name);
        if names.is_empty() {
            return self.text(shown);
        }
        self.by_variant(v, names.len(), IrType::Str, |d, i| {
            let label = format!("{shown}.{}", names[i]);
            if fields[i].is_empty() {
                return d.text(label);
            }
            let parts: Vec<_> = fields[i]
                .iter()
                .enumerate()
                .map(|(k, t)| (String::new(), d.payload(v, i, k, t), t.clone()))
                .collect();
            d.show_parts(format!("{label}("), &parts, ")")
        })
    }

    fn same(&mut self, a: ValueId, b: ValueId, ty: &IrType) -> ValueId {
        if is_unit(ty) {
            return self.boolean(true);
        }
        // A record reached through its choice or container has only its name
        // here, so it is always compared by its own function.
        if is_record(ty) || derives(Op::Eq, ty, self.module) {
            self.wanted.push_back((Op::Eq, ty.clone()));
            let instr_ty = ty.clone();
            return self.emit(bool_ty(), |r| call(r, Op::Eq, &instr_ty, vec![a, b]));
        }
        self.bin(BinOp::CmpEq, a, b, ty.clone())
    }

    /// Whether every pair of `parts` is the same.
    fn all_same(&mut self, parts: &[(ValueId, ValueId, IrType)]) -> ValueId {
        let mut out = None;
        for (a, b, ty) in parts {
            let s = self.same(*a, *b, ty);
            out = Some(match out {
                None => s,
                Some(before) => self.either(before, bool_ty(), |_| s, |d| d.boolean(false)),
            });
        }
        out.unwrap_or_else(|| self.boolean(true))
    }

    /// Whether `same(i)` holds for every `i` below `n`.
    fn every(
        &mut self,
        n: ValueId,
        mut same: impl FnMut(&mut Self, ValueId) -> ValueId,
    ) -> ValueId {
        let head = self.b.create_block(Some("next"));
        let body = self.b.create_block(Some("item"));
        let step = self.b.create_block(Some("step"));
        let done = self.b.create_block(Some("done"));
        let i = self.b.add_block_param(head, Some("i"), i64_ty());
        let out = self.b.add_block_param(done, Some("out"), bool_ty());
        let zero = self.int(0);
        self.jump(head, vec![zero]);
        self.b.set_current_block(head);
        let more = self.bin(BinOp::CmpLt, i, n, i64_ty());
        let yes = self.boolean(true);
        self.branch(more, body, (done, vec![yes]));
        self.b.set_current_block(body);
        let s = same(self, i);
        let no = self.boolean(false);
        self.branch(s, step, (done, vec![no]));
        self.b.set_current_block(step);
        let one = self.int(1);
        let next = self.bin(BinOp::Add, i, one, i64_ty());
        self.jump(head, vec![next]);
        self.b.set_current_block(done);
        out
    }

    fn eq_body(&mut self, a: ValueId, b: ValueId, ty: &IrType) -> ValueId {
        match ty {
            IrType::Struct { .. } => {
                let fields = fields_of(ty, self.module);
                let parts: Vec<_> = fields
                    .iter()
                    .enumerate()
                    .map(|(i, (_, t))| (self.field(a, i, t), self.field(b, i, t), t.clone()))
                    .collect();
                self.all_same(&parts)
            }
            IrType::Tuple(ts) => {
                let parts: Vec<_> = ts
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        (
                            self.tuple_part(a, i, t),
                            self.tuple_part(b, i, t),
                            t.clone(),
                        )
                    })
                    .collect();
                self.all_same(&parts)
            }
            IrType::Array { elem, .. } | IrType::List(elem) => {
                let elem = (**elem).clone();
                let container = ty.clone();
                let (na, nb) = (self.length(a, ty), self.length(b, ty));
                let as_long = self.bin(BinOp::CmpEq, na, nb, i64_ty());
                self.either(
                    as_long,
                    bool_ty(),
                    |d| {
                        d.every(na, |d, i| {
                            let x = d.element(a, i, &container);
                            let y = d.element(b, i, &container);
                            d.same(x, y, &elem)
                        })
                    },
                    |d| d.boolean(false),
                )
            }
            IrType::Map(k, v) => {
                let v = (**v).clone();
                let keys_ty = IrType::List(k.clone());
                let na = self.emit(i64_ty(), |result| IrInstr::MapLen { result, map: a });
                let nb = self.emit(i64_ty(), |result| IrInstr::MapLen { result, map: b });
                let as_long = self.bin(BinOp::CmpEq, na, nb, i64_ty());
                self.either(
                    as_long,
                    bool_ty(),
                    |d| {
                        let keys = d.emit(keys_ty.clone(), |result| IrInstr::MapKeys {
                            result,
                            map: a,
                        });
                        d.every(na, |d, i| {
                            let key = d.element(keys, i, &keys_ty);
                            let has = d.emit(bool_ty(), |result| IrInstr::MapContains {
                                result,
                                map: b,
                                key,
                            });
                            d.either(
                                has,
                                bool_ty(),
                                |d| {
                                    let x = d.map_value(a, key, &v);
                                    let y = d.map_value(b, key, &v);
                                    d.same(x, y, &v)
                                },
                                |d| d.boolean(false),
                            )
                        })
                    },
                    |d| d.boolean(false),
                )
            }
            IrType::Option(inner) => {
                let sa = self.emit(bool_ty(), |result| IrInstr::IsSome { result, operand: a });
                let sb = self.emit(bool_ty(), |result| IrInstr::IsSome { result, operand: b });
                self.either(
                    sa,
                    bool_ty(),
                    |d| {
                        d.either(
                            sb,
                            bool_ty(),
                            |d| {
                                let (x, y) = (d.unwrap_option(a, inner), d.unwrap_option(b, inner));
                                d.same(x, y, inner)
                            },
                            |d| d.boolean(false),
                        )
                    },
                    |d| d.not(sb),
                )
            }
            IrType::ResultType(ok, err) => {
                let ka = self.emit(bool_ty(), |result| IrInstr::IsOk { result, operand: a });
                let kb = self.emit(bool_ty(), |result| IrInstr::IsOk { result, operand: b });
                let kind = self.bin(BinOp::CmpEq, ka, kb, bool_ty());
                self.either(
                    kind,
                    bool_ty(),
                    |d| {
                        d.either(
                            ka,
                            bool_ty(),
                            |d| {
                                let x = d.unwrap_result(a, ok, true);
                                let y = d.unwrap_result(b, ok, true);
                                d.same(x, y, ok)
                            },
                            |d| {
                                let x = d.unwrap_result(a, err, false);
                                let y = d.unwrap_result(b, err, false);
                                d.same(x, y, err)
                            },
                        )
                    },
                    |d| d.boolean(false),
                )
            }
            IrType::Enum { name, .. } => {
                let (names, fields) = self.variants(name);
                if names.is_empty() {
                    return self.boolean(true);
                }
                let ta = self.emit(i64_ty(), |result| IrInstr::GetVariantTag {
                    result,
                    operand: a,
                });
                let tb = self.emit(i64_ty(), |result| IrInstr::GetVariantTag {
                    result,
                    operand: b,
                });
                let kind = self.bin(BinOp::CmpEq, ta, tb, i64_ty());
                self.either(
                    kind,
                    bool_ty(),
                    |d| {
                        d.by_variant(a, names.len(), bool_ty(), |d, i| {
                            let parts: Vec<_> = fields[i]
                                .iter()
                                .enumerate()
                                .map(|(k, t)| {
                                    (d.payload(a, i, k, t), d.payload(b, i, k, t), t.clone())
                                })
                                .collect();
                            d.all_same(&parts)
                        })
                    },
                    |d| d.boolean(false),
                )
            }
            IrType::MutRef(inner) => {
                let (x, y) = (self.load(a, inner), self.load(b, inner));
                self.same(x, y, inner)
            }
            other => unreachable!("`{other}` is compared by the backends"),
        }
    }

    fn not(&mut self, operand: ValueId) -> ValueId {
        self.emit(bool_ty(), |result| IrInstr::UnaryOp {
            result,
            op: ScalarUnaryOp::Not,
            operand,
            ty: bool_ty(),
        })
    }
}

fn i64_ty() -> IrType {
    IrType::Scalar(DType::I64)
}

fn key_texts_ty() -> IrType {
    IrType::List(Box::new(IrType::Str))
}

fn bool_ty() -> IrType {
    IrType::Scalar(DType::Bool)
}

/// A record's or choice's name as the program writes it: without the prefix of
/// the module that declares it (`shapes__Circle`) or the arguments of a
/// generic one (`Pair__i64__str`).
fn source_name(name: &str, module: &IrModule) -> String {
    let bases = name.match_indices("__").map(|(i, _)| &name[..i]);
    let generic = bases
        .into_iter()
        .find(|b| module.generic_struct_names.contains(*b));
    crate::lower::hints::own_name(generic.unwrap_or(name)).to_string()
}
