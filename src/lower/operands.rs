//! What the built-ins with an instruction of their own take.
//!
//! `file_exists(3)` lowers to `FileExists { path }`, and native code hands
//! the operand to a C function as it is: nothing converts a number to text.
//! Here every value has its type, a generic function's included, so each
//! operand is judged once for all the ways a call is written. The built-ins
//! that call a runtime function are judged by `runtime_builtin_params`.

use crate::diagnostics::Diagnostic;
use crate::error::LowerError;
use crate::ir::instr::{BinOp, IrInstr, ScalarUnaryOp};
use crate::ir::module::IrModule;
use crate::ir::types::IrType;
use crate::ir::value::ValueId;

use super::RtParam;

/// The built-in `instr` was written as, and what it asks of its operands.
fn needs(instr: &IrInstr) -> Option<(&'static str, Vec<(ValueId, RtParam)>)> {
    use IrInstr as I;
    use RtParam::{Any, Elements, Float, Group, IntOrBool, List, Num, Sparse, Str, I64};
    Some(match instr {
        I::StrContains {
            haystack, needle, ..
        } => ("contains", vec![(*haystack, Str), (*needle, Str)]),
        I::StrStartsWith {
            haystack, prefix, ..
        } => ("starts_with", vec![(*haystack, Str), (*prefix, Str)]),
        I::StrEndsWith {
            haystack, suffix, ..
        } => ("ends_with", vec![(*haystack, Str), (*suffix, Str)]),
        I::StrFind {
            haystack, needle, ..
        } => ("find", vec![(*haystack, Str), (*needle, Str)]),
        I::StrToUpper { operand, .. } => ("to_upper", vec![(*operand, Str)]),
        I::StrToLower { operand, .. } => ("to_lower", vec![(*operand, Str)]),
        I::StrTrim { operand, .. } => ("trim", vec![(*operand, Str)]),
        I::StrRepeat { operand, count, .. } => ("repeat", vec![(*operand, Str), (*count, I64)]),
        I::ParseI64 { operand, .. } => ("parse_i64", vec![(*operand, Str)]),
        I::ParseF64 { operand, .. } => ("parse_f64", vec![(*operand, Str)]),
        I::StrIndex { string, index, .. } => ("str_index", vec![(*string, Str), (*index, I64)]),
        I::StrSlice {
            string, start, end, ..
        } => ("slice", vec![(*string, Str), (*start, I64), (*end, I64)]),
        I::StrReplace {
            string, from, to, ..
        } => (
            "str_replace",
            vec![(*string, Str), (*from, Str), (*to, Str)],
        ),
        I::StrSplit { str_val, delim, .. } => ("split", vec![(*str_val, Str), (*delim, Str)]),
        I::StrJoin {
            list_val, delim, ..
        } => ("join", vec![(*list_val, List), (*delim, Str)]),
        I::ListSlice {
            list, start, end, ..
        } => (
            "list_slice",
            vec![(*list, List), (*start, I64), (*end, I64)],
        ),
        I::FileReadAll { path, .. } => ("file_read_all", vec![(*path, Str)]),
        I::FileWriteAll { path, content, .. } => {
            ("file_write_all", vec![(*path, Str), (*content, Str)])
        }
        I::FileExists { path, .. } => ("file_exists", vec![(*path, Str)]),
        I::FileLines { path, .. } => ("file_lines", vec![(*path, Str)]),
        I::EnvVar { name, .. } => ("env_var", vec![(*name, Str)]),
        I::DbOpen { path, .. } => ("db_open", vec![(*path, Str)]),
        I::DbExec { db, sql, .. } => ("db_exec", vec![(*db, I64), (*sql, Str)]),
        I::DbQuery { db, sql, .. } => ("db_query", vec![(*db, I64), (*sql, Str)]),
        I::DbExecParams {
            db, sql, params, ..
        } => (
            "db_exec_params",
            vec![(*db, I64), (*sql, Str), (*params, List)],
        ),
        I::DbQueryParams {
            db, sql, params, ..
        } => (
            "db_query_params",
            vec![(*db, I64), (*sql, Str), (*params, List)],
        ),
        I::DbClose { db, .. } => ("db_close", vec![(*db, I64)]),
        I::TcpConnect { host, port, .. } => ("tcp_connect", vec![(*host, Str), (*port, I64)]),
        I::TcpListen { port, .. } => ("tcp_listen", vec![(*port, I64)]),
        I::TcpAccept { listener, .. } => ("tcp_accept", vec![(*listener, I64)]),
        I::TcpRead { conn, .. } => ("tcp_read", vec![(*conn, I64)]),
        I::TcpWrite { conn, data, .. } => ("tcp_write", vec![(*conn, I64), (*data, Str)]),
        I::TcpClose { conn } => ("tcp_close", vec![(*conn, I64)]),
        I::TaskGroupJoin { group } => ("task_group_join", vec![(*group, Group)]),
        I::TaskGroupCancel { group } => ("task_group_cancel", vec![(*group, Group)]),
        I::Sparsify { operand, .. } => ("sparsify", vec![(*operand, Elements)]),
        I::Densify { operand, .. } => ("densify", vec![(*operand, Sparse)]),
        I::SparseNnz { operand, .. } => ("nnz", vec![(*operand, Sparse)]),
        I::MakeGrad { value, .. } => ("grad", vec![(*value, Num)]),
        I::BuiltinCall { name, args, .. } => match (name.as_str(), args.as_slice()) {
            ("list_remove", [list, index]) => ("list_remove", vec![(*list, Any), (*index, I64)]),
            ("list_insert", [list, index, value]) => (
                "list_insert",
                vec![(*list, Any), (*index, I64), (*value, Any)],
            ),
            _ => return None,
        },
        I::SleepMs { ms, .. } => ("sleep_ms", vec![(*ms, I64)]),
        I::ProcessExit { code } => ("exit", vec![(*code, I64)]),
        I::BinOp { op, lhs, rhs, .. } => {
            let (name, need) = match op {
                BinOp::Max => ("max", Num),
                BinOp::Min => ("min", Num),
                BinOp::Pow => ("pow", Num),
                BinOp::BitAnd => ("band", IntOrBool),
                BinOp::BitOr => ("bor", IntOrBool),
                BinOp::BitXor => ("bxor", IntOrBool),
                BinOp::Shl => ("shl", IntOrBool),
                BinOp::Shr => ("shr", IntOrBool),
                BinOp::WrapAdd => ("wrapping_add", IntOrBool),
                BinOp::WrapSub => ("wrapping_sub", IntOrBool),
                BinOp::WrapMul => ("wrapping_mul", IntOrBool),
                _ => return None,
            };
            (name, vec![(*lhs, need), (*rhs, need)])
        }
        I::UnaryOp { op, operand, .. } => {
            let (name, need) = match op {
                ScalarUnaryOp::Abs => ("abs", Num),
                ScalarUnaryOp::Sign => ("sign", Num),
                ScalarUnaryOp::Round => ("round", Num),
                ScalarUnaryOp::Sqrt => ("sqrt", Float),
                ScalarUnaryOp::Sin => ("sin", Float),
                ScalarUnaryOp::Cos => ("cos", Float),
                ScalarUnaryOp::Tan => ("tan", Float),
                ScalarUnaryOp::Exp => ("exp", Float),
                ScalarUnaryOp::Log => ("log", Float),
                ScalarUnaryOp::Log2 => ("log2", Float),
                ScalarUnaryOp::Floor => ("floor", Float),
                ScalarUnaryOp::Ceil => ("ceil", Float),
                ScalarUnaryOp::BitNot => ("bitnot", IntOrBool),
                _ => return None,
            };
            (name, vec![(*operand, need)])
        }
        _ => return None,
    })
}

/// E0110 unless an argument of type `ty` is what `name` takes there.
pub(super) fn judge(
    name: &str,
    ty: &IrType,
    need: RtParam,
    at: crate::parser::lexer::Span,
) -> Result<(), LowerError> {
    if need.fits(ty) {
        return Ok(());
    }
    let message = format!(
        "`{name}` takes `{}` here, but this argument is `{}`",
        need.shown(),
        shown(ty)
    );
    let found = Diagnostic::error(message)
        .with_code("E0110")
        .with_primary_span(at.start.0, at.end.0, None);
    Err(LowerError::rich("E0110", found))
}

fn shown(ty: &IrType) -> String {
    super::hints::type_name(ty)
        .replace('%', "")
        .replace("enum.", "")
}

/// E0110 for the first operand a built-in cannot take.
pub(super) fn check(module: &IrModule) -> Result<(), LowerError> {
    for func in module.functions() {
        for instr in func.blocks().iter().flat_map(|b| &b.instrs) {
            let Some((name, operands)) = needs(instr) else {
                continue;
            };
            let wrong = operands.iter().enumerate().find_map(|(i, (value, need))| {
                let ty = func.value_type(*value)?;
                (!need.fits(ty)).then_some((i, ty, need))
            });
            let Some((i, ty, need)) = wrong else {
                continue;
            };
            let which = match (operands.len(), i) {
                (1, _) => "",
                (_, 0) => "first ",
                (_, 1) => "second ",
                _ => "third ",
            };
            let mut found = Diagnostic::error(format!(
                "the {which}argument of `{name}` is `{}`, but it takes `{}`",
                shown(ty),
                need.shown()
            ))
            .with_code("E0110");
            // An instruction that gives nothing is shown by its first operand.
            let shown_by = instr.result().unwrap_or(operands[0].0);
            let at = func.span_table.get_for_val(shown_by);
            if let Some(byte) = at.filter(|b| *b > 0) {
                found = found.with_primary_span(byte, byte + name.len() as u32, None);
            }
            return Err(LowerError::rich("E0110", found));
        }
    }
    Ok(())
}
