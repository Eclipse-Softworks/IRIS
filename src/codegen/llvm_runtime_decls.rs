//! Emitted LLVM checked arithmetic/bounds helpers and C runtime declarations.

use std::fmt::Write;

use crate::error::CodegenError;
use crate::ir::instr::IrInstr;
use crate::ir::ints;
use crate::ir::module::IrModule;
use crate::ir::types::{DType, IrType};

/// An integer type as generated code sees it: LLVM's `i8` is both `i8` and
/// `u8`, and only the operations tell them apart.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct IntKind {
    /// Names the helpers: `@__iris_chk_add_u8`.
    pub(super) name: &'static str,
    pub(super) llvm: &'static str,
    pub(super) signed: bool,
    /// `iris_pow_int` and `iris_atomic_add_int` in the C runtime.
    pub(super) code: u32,
    ty: DType,
}

impl IntKind {
    pub(super) fn of(ty: &IrType) -> Option<IntKind> {
        let IrType::Scalar(d) = ty else { return None };
        let (name, llvm, code) = match d {
            DType::I8 => ("i8", "i8", 0),
            DType::U8 => ("u8", "i8", 1),
            DType::I32 => ("i32", "i32", 2),
            DType::U32 => ("u32", "i32", 3),
            DType::I64 => ("i64", "i64", 4),
            DType::U64 | DType::USize => ("u64", "i64", 5),
            _ => return None,
        };
        Some(IntKind {
            name,
            llvm,
            signed: d.is_signed(),
            code,
            ty: *d,
        })
    }

    /// The kinds whose helpers `module` can call. `i64` and `i32` are always
    /// there: the loop optimiser writes calls of its own.
    pub(super) fn used_by(module: &IrModule) -> Vec<IntKind> {
        let mut kinds: Vec<IntKind> = [DType::I64, DType::I32]
            .into_iter()
            .filter_map(|d| IntKind::of(&IrType::Scalar(d)))
            .collect();
        for func in module.functions() {
            for instr in func.blocks().iter().flat_map(|b| &b.instrs) {
                let (IrInstr::BinOp { ty, .. } | IrInstr::UnaryOp { ty, .. }) = instr else {
                    continue;
                };
                if let Some(kind) = IntKind::of(ty) {
                    if !kinds.iter().any(|k| k.name == kind.name) {
                        kinds.push(kind);
                    }
                }
            }
        }
        kinds
    }

    /// The least value, for the types that have a negative one.
    fn least(self) -> i128 {
        ints::range(self.ty).map_or(0, |(least, _)| least)
    }

    /// How a value is widened to the 64 bits an error message takes.
    pub(super) fn widen(self) -> &'static str {
        if self.signed {
            "sext"
        } else {
            "zext"
        }
    }
}

/// `@__iris_chk_{add,sub,mul,div,rem,floordiv,abs}_{kind}`: the operators of
/// one integer type, which stop the program where `ir::ints` says they do.
fn emit_int_helpers(out: &mut String, kind: IntKind, cold_cc: &str) -> Result<(), CodegenError> {
    let IntKind { name, llvm: ty, .. } = kind;
    // A `u64` above `i64::MAX` is written as such in the message.
    let base = if name == "u64" { 8 } else { 0 };
    let wide = |out: &mut String, from: &str, to: &str| -> Result<String, CodegenError> {
        if ty == "i64" {
            return Ok(from.to_owned());
        }
        writeln!(out, "  {to} = {} {ty} {from} to i64", kind.widen())?;
        Ok(to.to_owned())
    };
    let sign = if kind.signed { "s" } else { "u" };
    for (op_name, code) in [("add", 0), ("sub", 1), ("mul", 2)] {
        writeln!(
            out,
            "define internal {ty} @__iris_chk_{op_name}_{name}({ty} %a, {ty} %b, i64 %loc) alwaysinline {{"
        )?;
        writeln!(
            out,
            "  %r = call {{ {ty}, i1 }} @llvm.{sign}{op_name}.with.overflow.{ty}({ty} %a, {ty} %b)"
        )?;
        writeln!(out, "  %v = extractvalue {{ {ty}, i1 }} %r, 0")?;
        writeln!(out, "  %o = extractvalue {{ {ty}, i1 }} %r, 1")?;
        writeln!(out, "  br i1 %o, label %bad, label %ok, !prof !90007")?;
        writeln!(out, "bad:")?;
        // Reconstruct `%a` from `%v` and `%b` in the cold abort block for
        // invertible ops (`add`/`sub`, exact mod 2^W on wrap) so `%a` does
        // not need to stay live across the hot arithmetic instruction.
        let lhs = match op_name {
            "add" => {
                writeln!(out, "  %orig_a = sub {ty} %v, %b")?;
                "%orig_a"
            }
            "sub" => {
                writeln!(out, "  %orig_a = add {ty} %v, %b")?;
                "%orig_a"
            }
            _ => "%a",
        };
        let a = wide(out, lhs, "%a64")?;
        let b = wide(out, "%b", "%b64")?;
        writeln!(
            out,
            "  call {cold_cc}void @__iris_overflow_abort_loc(i32 {}, i64 {a}, i64 {b}, i64 %loc)",
            base + code
        )?;
        writeln!(out, "  unreachable")?;
        writeln!(out, "ok:")?;
        writeln!(out, "  ret {ty} %v")?;
        writeln!(out, "}}\n")?;
    }
    let min = kind.least();
    for (op_name, code) in [("div", 3), ("rem", 4)] {
        writeln!(
            out,
            "define internal {ty} @__iris_chk_{op_name}_{name}({ty} %a, {ty} %b, i64 %loc) alwaysinline {{"
        )?;
        writeln!(out, "  %z = icmp eq {ty} %b, 0")?;
        writeln!(out, "  br i1 %z, label %zero, label %nonzero, !prof !90007")?;
        writeln!(out, "zero:")?;
        writeln!(out, "  call {cold_cc}void @__iris_set_loc(i64 %loc)")?;
        writeln!(out, "  call void @iris_div_zero_abort()")?;
        writeln!(out, "  unreachable")?;
        writeln!(out, "nonzero:")?;
        if kind.signed {
            writeln!(out, "  %m = icmp eq {ty} %a, {min}")?;
            writeln!(out, "  %n = icmp eq {ty} %b, -1")?;
            writeln!(out, "  %both = and i1 %m, %n")?;
            writeln!(out, "  br i1 %both, label %edge, label %ok, !prof !90007")?;
            writeln!(out, "edge:")?;
            if op_name == "div" {
                // MIN / -1 does not fit.
                writeln!(out, "  call {cold_cc}void @__iris_set_loc(i64 %loc)")?;
                let a = wide(out, "%a", "%a64")?;
                writeln!(
                    out,
                    "  call void @iris_overflow_abort(i32 {code}, i64 {a}, i64 -1)"
                )?;
                writeln!(out, "  unreachable")?;
            } else {
                // MIN % -1 is 0; the instruction itself would trap.
                writeln!(out, "  ret {ty} 0")?;
            }
            writeln!(out, "ok:")?;
        }
        writeln!(out, "  %v = {sign}{op_name} {ty} %a, %b")?;
        writeln!(out, "  ret {ty} %v")?;
        writeln!(out, "}}\n")?;
    }
    // Rounding toward negative infinity: zero and MIN / -1 stop the program as
    // `/` does. The two are one for an unsigned type.
    if kind.signed {
        writeln!(
            out,
            "define internal {ty} @__iris_chk_floordiv_{name}({ty} %a, {ty} %b, i64 %loc) alwaysinline {{"
        )?;
        writeln!(
            out,
            "  %q = call {ty} @__iris_chk_div_{name}({ty} %a, {ty} %b, i64 %loc)"
        )?;
        writeln!(out, "  %r = srem {ty} %a, %b")?;
        writeln!(out, "  %rnz = icmp ne {ty} %r, 0")?;
        writeln!(out, "  %x = xor {ty} %r, %b")?;
        writeln!(out, "  %neg = icmp slt {ty} %x, 0")?;
        writeln!(out, "  %adj = and i1 %rnz, %neg")?;
        writeln!(out, "  %d = zext i1 %adj to {ty}")?;
        writeln!(out, "  %v = sub {ty} %q, %d")?;
        writeln!(out, "  ret {ty} %v")?;
        writeln!(out, "}}\n")?;
        // `abs` of the least value does not fit either.
        writeln!(
            out,
            "define internal {ty} @__iris_chk_abs_{name}({ty} %a, i64 %loc) alwaysinline {{"
        )?;
        writeln!(out, "  %m = icmp eq {ty} %a, {min}")?;
        writeln!(out, "  br i1 %m, label %bad, label %ok, !prof !90007")?;
        writeln!(out, "bad:")?;
        let a = wide(out, "%a", "%a64")?;
        writeln!(
            out,
            "  call {cold_cc}void @__iris_overflow_abort_loc(i32 5, i64 {a}, i64 0, i64 %loc)"
        )?;
        writeln!(out, "  unreachable")?;
        writeln!(out, "ok:")?;
        writeln!(out, "  %v = call {ty} @llvm.abs.{ty}({ty} %a, i1 true)")?;
        writeln!(out, "  ret {ty} %v")?;
        writeln!(out, "}}\n")?;
    } else {
        writeln!(
            out,
            "define internal {ty} @__iris_chk_floordiv_{name}({ty} %a, {ty} %b, i64 %loc) alwaysinline {{"
        )?;
        writeln!(
            out,
            "  %v = call {ty} @__iris_chk_div_{name}({ty} %a, {ty} %b, i64 %loc)"
        )?;
        writeln!(out, "  ret {ty} %v")?;
        writeln!(out, "}}\n")?;
    }
    Ok(())
}

/// The body of `(i64 %base, i64 %exp, i64 %most, i64 %most_below, i1 %is_u64)
/// -> i64`: `iris_pow_int` for the targets without the C runtime. `most` is the
/// greatest size the type holds and `most_below` the greatest below zero;
/// `by_zero` and `too_large` are what reports each fault.
pub(super) fn power_body(by_zero: &str, too_large: &str) -> String {
    format!(
        "entry:
  %odd = trunc i64 %exp to i1
  %signed = xor i1 %is_u64, true
  %exp_zero = icmp eq i64 %exp, 0
  %base_one = icmp eq i64 %base, 1
  %is_one = or i1 %exp_zero, %base_one
  br i1 %is_one, label %one, label %not_one
one:
  ret i64 1
not_one:
  %all_ones = icmp eq i64 %base, -1
  %is_minus_one = and i1 %all_ones, %signed
  br i1 %is_minus_one, label %minus_one, label %other
minus_one:
  %alternates = select i1 %odd, i64 -1, i64 1
  ret i64 %alternates
other:
  %base_zero = icmp eq i64 %base, 0
  %exp_high = icmp slt i64 %exp, 0
  %exp_below = and i1 %exp_high, %signed
  br i1 %exp_below, label %fraction, label %whole
fraction:
  br i1 %base_zero, label %by_zero, label %zero
by_zero:
  {by_zero}
  ret i64 0
zero:
  ret i64 0
whole:
  br i1 %base_zero, label %zero, label %start
start:
  %base_high = icmp slt i64 %base, 0
  %below = and i1 %base_high, %signed
  %negated = sub i64 0, %base
  %size = select i1 %below, i64 %negated, i64 %base
  %negative = and i1 %below, %odd
  %limit = select i1 %negative, i64 %most_below, i64 %most
  %room = udiv i64 %limit, %size
  br label %next
next:
  %value = phi i64 [ 1, %start ], [ %grown, %step ]
  %left = phi i64 [ %exp, %start ], [ %fewer, %step ]
  %done = icmp eq i64 %left, 0
  br i1 %done, label %end, label %check
check:
  %over = icmp ugt i64 %value, %room
  br i1 %over, label %too_large, label %step
too_large:
  {too_large}
  ret i64 0
step:
  %grown = mul i64 %value, %size
  %fewer = sub i64 %left, 1
  br label %next
end:
  %opposite = sub i64 0, %value
  %result = select i1 %negative, i64 %opposite, i64 %value
  ret i64 %result
"
    )
}

/// Checked integer arithmetic and list bounds, as small functions LLVM
/// inlines at -O1 and above (`alwaysinline`): the trap is a branch to a
/// `noreturn` runtime call, so the common path costs one compare. Emitted as
/// functions rather than inline branches because a block parameter becomes a
/// `phi` naming its predecessor block, and splitting a block in the middle of
/// an instruction would break those names; LLVM's inliner rewrites them.
pub(super) fn emit_checked_helpers(
    out: &mut String,
    is_64bit: bool,
    use_coldcc: bool,
    has_source: bool,
    int_kinds: &[IntKind],
) -> Result<(), CodegenError> {
    let cold_cc = if use_coldcc { "coldcc " } else { "" };
    writeln!(
        out,
        "define internal {cold_cc}void @__iris_set_loc(i64 %loc) noinline cold {{"
    )?;
    writeln!(out, "  %has = icmp sgt i64 %loc, 0")?;
    writeln!(out, "  br i1 %has, label %set, label %done")?;
    writeln!(out, "set:")?;
    if has_source {
        writeln!(out, "  store ptr @.iris_src_files, ptr @iris_loc_files")?;
    }
    writeln!(out, "  %slot = call ptr @iris_loc_slot()")?;
    writeln!(out, "  store i64 %loc, ptr %slot")?;
    writeln!(out, "  br label %done")?;
    writeln!(out, "done:")?;
    writeln!(out, "  ret void")?;
    writeln!(out, "}}\n")?;

    writeln!(
        out,
        "define internal {cold_cc}void @__iris_overflow_abort_loc(i32 %op, i64 %a, i64 %b, i64 %loc) noinline cold noreturn {{"
    )?;
    writeln!(out, "  call {cold_cc}void @__iris_set_loc(i64 %loc)")?;
    writeln!(
        out,
        "  call void @iris_overflow_abort(i32 %op, i64 %a, i64 %b)"
    )?;
    writeln!(out, "  unreachable")?;
    writeln!(out, "}}\n")?;

    writeln!(
        out,
        "define internal {cold_cc}void @__iris_bounds_abort_loc(i64 %i, i64 %n, i64 %loc) noinline cold noreturn {{"
    )?;
    writeln!(out, "  call {cold_cc}void @__iris_set_loc(i64 %loc)")?;
    writeln!(out, "  call void @iris_bounds_check_abort(i64 %i, i64 %n)")?;
    writeln!(out, "  unreachable")?;
    writeln!(out, "}}\n")?;

    for &kind in int_kinds {
        emit_int_helpers(out, kind, cold_cc)?;
    }
    writeln!(
        out,
        "define internal void @__iris_chk_index(i64 %i, i64 %n, i64 %loc) alwaysinline {{"
    )?;
    writeln!(out, "  %ok = icmp ult i64 %i, %n")?;
    writeln!(out, "  br i1 %ok, label %in, label %out, !prof !90008")?;
    writeln!(out, "out:")?;
    writeln!(
        out,
        "  call {cold_cc}void @__iris_bounds_abort_loc(i64 %i, i64 %n, i64 %loc)"
    )?;
    writeln!(out, "  unreachable")?;
    writeln!(out, "in:")?;
    writeln!(out, "  ret void")?;
    writeln!(out, "}}\n")?;

    writeln!(
        out,
        "define internal void @__iris_chk_call_loc(i64 %loc) alwaysinline {{"
    )?;
    if is_64bit {
        writeln!(out, "  %sp = call ptr @llvm.stacksave.p0()")?;
        writeln!(out, "  %spi = ptrtoint ptr %sp to i64")?;
        writeln!(
            out,
            "  %lim = load i64, ptr @iris_stack_warn_limit, align 8"
        )?;
        writeln!(out, "  %low = icmp ult i64 %spi, %lim")?;
        writeln!(out, "  br i1 %low, label %record, label %ok, !prof !90007")?;
        writeln!(out, "record:")?;
        writeln!(out, "  call {cold_cc}void @__iris_set_loc(i64 %loc)")?;
        writeln!(out, "  br label %ok")?;
        writeln!(out, "ok:")?;
        writeln!(out, "  ret void")?;
    } else {
        writeln!(out, "  ret void")?;
    }
    writeln!(out, "}}\n")?;

    // Fast inline list length and unboxed-buffer helpers.
    // On 64-bit targets IrisList fields match the static assertions in iris_runtime.c:
    //   data: 0 (ptr), len: 8 (i64), cap: 16 (i64), raw_data: 32 (ptr), elem_kind: 40 (i8).
    if is_64bit {
        writeln!(
            out,
            "define internal i64 @__iris_list_len_fast(ptr %list) alwaysinline {{"
        )?;
        writeln!(out, "  %is_null = icmp eq ptr %list, null")?;
        writeln!(
            out,
            "  br i1 %is_null, label %null_lbl, label %non_null, !prof !90007"
        )?;
        writeln!(out, "null_lbl:")?;
        writeln!(out, "  ret i64 0")?;
        writeln!(out, "non_null:")?;
        writeln!(out, "  %lenp = getelementptr inbounds i8, ptr %list, i64 8")?;
        writeln!(out, "  %len = load i64, ptr %lenp, align 8, !tbaa !90004")?;
        writeln!(out, "  ret i64 %len")?;
        writeln!(out, "}}\n")?;

        for (sfx, ty, kind_code, align) in [
            ("i64", "i64", 1, 8),
            ("f64", "double", 2, 8),
            ("u8", "i8", 3, 1),
        ] {
            writeln!(
                out,
                "define internal {ty} @__iris_list_get_{sfx}_boxed_slow(ptr %list, i64 %idx) noinline cold memory(read) {{"
            )?;
            writeln!(
                out,
                "  %v = call {ty} @iris_list_get_{sfx}(ptr %list, i64 %idx)"
            )?;
            writeln!(out, "  ret {ty} %v")?;
            writeln!(out, "}}\n")?;

            writeln!(
                out,
                "define internal {ty} @__iris_list_get_{sfx}_fast(ptr %list, i64 %idx, i64 %loc) alwaysinline {{"
            )?;
            writeln!(out, "  %len = call i64 @__iris_list_len_fast(ptr %list)")?;
            writeln!(
                out,
                "  call void @__iris_chk_index(i64 %idx, i64 %len, i64 %loc)"
            )?;
            writeln!(out, "  %kp = getelementptr inbounds i8, ptr %list, i64 40")?;
            writeln!(out, "  %k = load i8, ptr %kp, align 1, !tbaa !90004")?;
            writeln!(out, "  %is_raw = icmp eq i8 %k, {kind_code}")?;
            writeln!(
                out,
                "  br i1 %is_raw, label %raw, label %slow, !prof !90008"
            )?;
            writeln!(out, "raw:")?;
            writeln!(out, "  %rp = getelementptr inbounds i8, ptr %list, i64 32")?;
            writeln!(
                out,
                "  %raw_data = load ptr, ptr %rp, align 8, !tbaa !90004"
            )?;
            writeln!(
                out,
                "  %vp = getelementptr inbounds {ty}, ptr %raw_data, i64 %idx"
            )?;
            writeln!(
                out,
                "  %v = load {ty}, ptr %vp, align {align}, !tbaa !90005"
            )?;
            writeln!(out, "  ret {ty} %v")?;
            writeln!(out, "slow:")?;
            writeln!(
                out,
                "  %sv = call {ty} @__iris_list_get_{sfx}_boxed_slow(ptr %list, i64 %idx)"
            )?;
            writeln!(out, "  ret {ty} %sv")?;
            writeln!(out, "}}\n")?;

            writeln!(
                out,
                "define internal void @__iris_list_set_{sfx}_slow(ptr %list, i64 %idx, {ty} %val, i64 %loc) noinline cold {{"
            )?;
            writeln!(out, "  call {cold_cc}void @__iris_set_loc(i64 %loc)")?;
            writeln!(
                out,
                "  call void @iris_list_set_{sfx}(ptr %list, i64 %idx, {ty} %val)"
            )?;
            writeln!(out, "  ret void")?;
            writeln!(out, "}}\n")?;

            writeln!(
                out,
                "define internal void @__iris_list_set_{sfx}_fast(ptr %list, i64 %idx, {ty} %val, i64 %loc) alwaysinline {{"
            )?;
            writeln!(out, "  %len = call i64 @__iris_list_len_fast(ptr %list)")?;
            writeln!(
                out,
                "  call void @__iris_chk_index(i64 %idx, i64 %len, i64 %loc)"
            )?;
            writeln!(
                out,
                "  %tx = load i64, ptr @iris_tx_global_depth, align 8, !tbaa !90006"
            )?;
            writeln!(out, "  %in_tx = icmp ne i64 %tx, 0")?;
            writeln!(
                out,
                "  br i1 %in_tx, label %slow, label %no_tx, !prof !90007"
            )?;
            writeln!(out, "no_tx:")?;
            writeln!(out, "  %kp = getelementptr inbounds i8, ptr %list, i64 40")?;
            writeln!(out, "  %k = load i8, ptr %kp, align 1, !tbaa !90004")?;
            writeln!(out, "  %is_raw = icmp eq i8 %k, {kind_code}")?;
            writeln!(
                out,
                "  br i1 %is_raw, label %raw, label %slow, !prof !90008"
            )?;
            writeln!(out, "raw:")?;
            writeln!(out, "  %rp = getelementptr inbounds i8, ptr %list, i64 32")?;
            writeln!(
                out,
                "  %raw_data = load ptr, ptr %rp, align 8, !tbaa !90004"
            )?;
            writeln!(
                out,
                "  %vp = getelementptr inbounds {ty}, ptr %raw_data, i64 %idx"
            )?;
            writeln!(
                out,
                "  store {ty} %val, ptr %vp, align {align}, !tbaa !90005"
            )?;
            writeln!(out, "  ret void")?;
            writeln!(out, "slow:")?;
            writeln!(
                out,
                "  call void @__iris_list_set_{sfx}_slow(ptr %list, i64 %idx, {ty} %val, i64 %loc)"
            )?;
            writeln!(out, "  ret void")?;
            writeln!(out, "}}\n")?;

            writeln!(
                out,
                "define internal void @__iris_list_push_{sfx}_slow(ptr %list, {ty} %val) noinline cold {{"
            )?;
            writeln!(
                out,
                "  call void @iris_list_push_{sfx}(ptr %list, {ty} %val)"
            )?;
            writeln!(out, "  ret void")?;
            writeln!(out, "}}\n")?;

            writeln!(
                out,
                "define internal void @__iris_list_push_{sfx}_fast(ptr %list, {ty} %val) alwaysinline {{"
            )?;
            writeln!(out, "  %nn = icmp ne ptr %list, null")?;
            writeln!(out, "  br i1 %nn, label %chk_tx, label %slow, !prof !90008")?;
            writeln!(out, "chk_tx:")?;
            writeln!(
                out,
                "  %tx = load i64, ptr @iris_tx_global_depth, align 8, !tbaa !90006"
            )?;
            writeln!(out, "  %no_tx = icmp eq i64 %tx, 0")?;
            writeln!(
                out,
                "  br i1 %no_tx, label %chk_kind, label %slow, !prof !90008"
            )?;
            writeln!(out, "chk_kind:")?;
            writeln!(out, "  %kp = getelementptr inbounds i8, ptr %list, i64 40")?;
            writeln!(out, "  %k = load i8, ptr %kp, align 1, !tbaa !90004")?;
            writeln!(out, "  %is_raw = icmp eq i8 %k, {kind_code}")?;
            writeln!(
                out,
                "  br i1 %is_raw, label %chk_cap, label %slow, !prof !90008"
            )?;
            writeln!(out, "chk_cap:")?;
            writeln!(out, "  %lenp = getelementptr inbounds i8, ptr %list, i64 8")?;
            writeln!(out, "  %len = load i64, ptr %lenp, align 8, !tbaa !90004")?;
            writeln!(
                out,
                "  %capp = getelementptr inbounds i8, ptr %list, i64 16"
            )?;
            writeln!(out, "  %cap = load i64, ptr %capp, align 8, !tbaa !90004")?;
            writeln!(out, "  %has_room = icmp ult i64 %len, %cap")?;
            writeln!(
                out,
                "  br i1 %has_room, label %fast, label %slow, !prof !90008"
            )?;
            writeln!(out, "fast:")?;
            writeln!(out, "  %rp = getelementptr inbounds i8, ptr %list, i64 32")?;
            writeln!(
                out,
                "  %raw_data = load ptr, ptr %rp, align 8, !tbaa !90004"
            )?;
            writeln!(
                out,
                "  %vp = getelementptr inbounds {ty}, ptr %raw_data, i64 %len"
            )?;
            writeln!(
                out,
                "  store {ty} %val, ptr %vp, align {align}, !tbaa !90005"
            )?;
            writeln!(out, "  %new_len = add nuw i64 %len, 1")?;
            writeln!(
                out,
                "  store i64 %new_len, ptr %lenp, align 8, !tbaa !90004"
            )?;
            writeln!(out, "  ret void")?;
            writeln!(out, "slow:")?;
            writeln!(
                out,
                "  call void @__iris_list_push_{sfx}_slow(ptr %list, {ty} %val)"
            )?;
            writeln!(out, "  ret void")?;
            writeln!(out, "}}\n")?;
        }

        // The first look into the flat table of a `map<i64, i64>`, in place, so that a
        // read and the write after it share their work. Offsets as asserted in
        // iris_runtime.c: the map's table is at 32; the table's shift is at 16 and
        // its pairs of a key and a value are from 24 on.
        let probe = [
            "  %nn = icmp ne ptr %map, null",
            "  %real = icmp ne i64 %key, -9223372036854775808",
            "  %may = and i1 %nn, %real",
            "  br i1 %may, label %look, label %slow, !prof !90008",
            "look:",
            "  %tp = getelementptr inbounds i8, ptr %map, i64 32",
            "  %t = load ptr, ptr %tp, align 8, !tbaa !90004",
            "  %flat = icmp ne ptr %t, null",
            "  br i1 %flat, label %first, label %slow, !prof !90008",
            "first:",
            "  %sp = getelementptr inbounds i8, ptr %t, i64 16",
            "  %shift = load i64, ptr %sp, align 8, !tbaa !90004",
            "  %mixed = mul i64 %key, -7046029254386353131",
            "  %place = and i64 %shift, 63",
            "  %at = lshr i64 %mixed, %place",
            "  %pairs = getelementptr inbounds i8, ptr %t, i64 24",
            "  %pair = getelementptr inbounds [2 x i64], ptr %pairs, i64 %at",
            "  %there = load i64, ptr %pair, align 8, !tbaa !90005",
            "  %same = icmp eq i64 %there, %key",
        ]
        .join("\n");
        writeln!(
            out,
            "define internal i32 @__iris_map_get_i64_i64_fast(ptr %map, i64 %key, ptr %out) alwaysinline {{"
        )?;
        writeln!(out, "{probe}")?;
        writeln!(out, "  br i1 %same, label %hit, label %slow, !prof !90008")?;
        writeln!(out, "hit:")?;
        writeln!(out, "  %vp = getelementptr inbounds i8, ptr %pair, i64 8")?;
        writeln!(out, "  %v = load i64, ptr %vp, align 8, !tbaa !90005")?;
        writeln!(out, "  store i64 %v, ptr %out, align 8")?;
        writeln!(out, "  ret i32 1")?;
        writeln!(out, "slow:")?;
        writeln!(
            out,
            "  %found = call i32 @iris_map_get_i64_i64(ptr %map, i64 %key, ptr %out)"
        )?;
        writeln!(out, "  ret i32 %found")?;
        writeln!(out, "}}\n")?;
        writeln!(
            out,
            "define internal void @__iris_map_set_i64_i64_fast(ptr %map, i64 %key, i64 %val) alwaysinline {{"
        )?;
        writeln!(out, "{probe}")?;
        writeln!(
            out,
            "  %tx = load i64, ptr @iris_tx_global_depth, align 8, !tbaa !90006"
        )?;
        writeln!(out, "  %no_tx = icmp eq i64 %tx, 0")?;
        writeln!(out, "  %direct = and i1 %same, %no_tx")?;
        writeln!(
            out,
            "  br i1 %direct, label %hit, label %slow, !prof !90008"
        )?;
        writeln!(out, "hit:")?;
        writeln!(out, "  %vp = getelementptr inbounds i8, ptr %pair, i64 8")?;
        writeln!(out, "  store i64 %val, ptr %vp, align 8, !tbaa !90005")?;
        writeln!(out, "  ret void")?;
        writeln!(out, "slow:")?;
        writeln!(
            out,
            "  call void @iris_map_set_i64_i64(ptr %map, i64 %key, i64 %val)"
        )?;
        writeln!(out, "  ret void")?;
        writeln!(out, "}}\n")?;

        writeln!(
            out,
            "define internal i64 @__iris_get_variant_tag_fast(ptr %v) alwaysinline {{"
        )?;
        writeln!(out, "  %iv = ptrtoint ptr %v to i64")?;
        writeln!(out, "  %is_imm = icmp ule i64 %iv, 65535")?;
        writeln!(out, "  br i1 %is_imm, label %imm, label %boxed")?;
        writeln!(out, "imm:")?;
        writeln!(out, "  ret i64 %iv")?;
        writeln!(out, "boxed:")?;
        writeln!(out, "  %t = load i32, ptr %v, align 8")?;
        writeln!(out, "  %is_enum = icmp eq i32 %t, 18")?;
        writeln!(out, "  br i1 %is_enum, label %enum_chk, label %fallback")?;
        writeln!(out, "enum_chk:")?;
        writeln!(out, "  %ep = getelementptr inbounds i8, ptr %v, i64 8")?;
        writeln!(out, "  %e = load ptr, ptr %ep, align 8")?;
        writeln!(out, "  %enull = icmp eq ptr %e, null")?;
        writeln!(out, "  br i1 %enull, label %ret0, label %ok")?;
        writeln!(out, "ret0:")?;
        writeln!(out, "  ret i64 0")?;
        writeln!(out, "ok:")?;
        writeln!(out, "  %etag = load i64, ptr %e, align 8")?;
        writeln!(out, "  ret i64 %etag")?;
        writeln!(out, "fallback:")?;
        writeln!(out, "  %fv = call i64 @iris_get_variant_tag(ptr %v)")?;
        writeln!(out, "  ret i64 %fv")?;
        writeln!(out, "}}\n")?;

        writeln!(
            out,
            "define internal ptr @__iris_extract_variant_field_fast(ptr %v, i64 %idx) alwaysinline {{"
        )?;
        writeln!(out, "  %iv = ptrtoint ptr %v to i64")?;
        writeln!(out, "  %is_imm = icmp ule i64 %iv, 65535")?;
        writeln!(out, "  br i1 %is_imm, label %ret_null, label %boxed")?;
        writeln!(out, "boxed:")?;
        writeln!(out, "  %t = load i32, ptr %v, align 8")?;
        writeln!(out, "  %is_enum = icmp eq i32 %t, 18")?;
        writeln!(out, "  br i1 %is_enum, label %enum_chk, label %ret_null")?;
        writeln!(out, "enum_chk:")?;
        writeln!(out, "  %ep = getelementptr inbounds i8, ptr %v, i64 8")?;
        writeln!(out, "  %e = load ptr, ptr %ep, align 8")?;
        writeln!(out, "  %enull = icmp eq ptr %e, null")?;
        writeln!(out, "  br i1 %enull, label %ret_null, label %len_chk")?;
        writeln!(out, "len_chk:")?;
        writeln!(out, "  %lp = getelementptr inbounds i8, ptr %e, i64 16")?;
        writeln!(out, "  %len = load i64, ptr %lp, align 8")?;
        writeln!(out, "  %inb = icmp ult i64 %idx, %len")?;
        writeln!(out, "  br i1 %inb, label %load_f, label %ret_null")?;
        writeln!(out, "load_f:")?;
        writeln!(out, "  %fp = getelementptr inbounds i8, ptr %e, i64 8")?;
        writeln!(out, "  %fields = load ptr, ptr %fp, align 8")?;
        writeln!(
            out,
            "  %fslot = getelementptr inbounds ptr, ptr %fields, i64 %idx"
        )?;
        writeln!(out, "  %res = load ptr, ptr %fslot, align 8")?;
        writeln!(out, "  ret ptr %res")?;
        writeln!(out, "ret_null:")?;
        writeln!(out, "  ret ptr null")?;
        writeln!(out, "}}\n")?;
    } else {
        writeln!(
            out,
            "define internal i64 @__iris_list_len_fast(ptr %list) alwaysinline {{"
        )?;
        writeln!(out, "  %len = call i64 @iris_list_len(ptr %list)")?;
        writeln!(out, "  ret i64 %len")?;
        writeln!(out, "}}\n")?;

        for (sfx, ty) in [("i64", "i64"), ("f64", "double"), ("u8", "i8")] {
            writeln!(
                out,
                "define internal {ty} @__iris_list_get_{sfx}_fast(ptr %list, i64 %idx, i64 %loc) alwaysinline {{"
            )?;
            writeln!(out, "  %len = call i64 @iris_list_len(ptr %list)")?;
            writeln!(
                out,
                "  call void @__iris_chk_index(i64 %idx, i64 %len, i64 %loc)"
            )?;
            writeln!(
                out,
                "  %v = call {ty} @iris_list_get_{sfx}(ptr %list, i64 %idx)"
            )?;
            writeln!(out, "  ret {ty} %v")?;
            writeln!(out, "}}\n")?;

            writeln!(
                out,
                "define internal void @__iris_list_set_{sfx}_fast(ptr %list, i64 %idx, {ty} %val, i64 %loc) alwaysinline {{"
            )?;
            writeln!(out, "  %len = call i64 @iris_list_len(ptr %list)")?;
            writeln!(
                out,
                "  call void @__iris_chk_index(i64 %idx, i64 %len, i64 %loc)"
            )?;
            writeln!(out, "  call {cold_cc}void @__iris_set_loc(i64 %loc)")?;
            writeln!(
                out,
                "  call void @iris_list_set_{sfx}(ptr %list, i64 %idx, {ty} %val)"
            )?;
            writeln!(out, "  ret void")?;
            writeln!(out, "}}\n")?;

            writeln!(
                out,
                "define internal void @__iris_list_push_{sfx}_fast(ptr %list, {ty} %val) alwaysinline {{"
            )?;
            writeln!(
                out,
                "  call void @iris_list_push_{sfx}(ptr %list, {ty} %val)"
            )?;
            writeln!(out, "  ret void")?;
            writeln!(out, "}}\n")?;
        }

        writeln!(
            out,
            "define internal i32 @__iris_map_get_i64_i64_fast(ptr %map, i64 %key, ptr %out) alwaysinline {{"
        )?;
        writeln!(
            out,
            "  %found = call i32 @iris_map_get_i64_i64(ptr %map, i64 %key, ptr %out)"
        )?;
        writeln!(out, "  ret i32 %found")?;
        writeln!(out, "}}\n")?;
        writeln!(
            out,
            "define internal void @__iris_map_set_i64_i64_fast(ptr %map, i64 %key, i64 %val) alwaysinline {{"
        )?;
        writeln!(
            out,
            "  call void @iris_map_set_i64_i64(ptr %map, i64 %key, i64 %val)"
        )?;
        writeln!(out, "  ret void")?;
        writeln!(out, "}}\n")?;

        writeln!(
            out,
            "define internal i64 @__iris_get_variant_tag_fast(ptr %v) alwaysinline {{"
        )?;
        writeln!(out, "  %t = call i64 @iris_get_variant_tag(ptr %v)")?;
        writeln!(out, "  ret i64 %t")?;
        writeln!(out, "}}\n")?;

        writeln!(
            out,
            "define internal ptr @__iris_extract_variant_field_fast(ptr %v, i64 %idx) alwaysinline {{"
        )?;
        writeln!(
            out,
            "  %f = call ptr @iris_extract_variant_field(ptr %v, i64 %idx)"
        )?;
        writeln!(out, "  ret ptr %f")?;
        writeln!(out, "}}\n")?;
    }

    writeln!(
        out,
        "define internal i64 @__iris_unbox_opt_i64(i1 %has, ptr %slot, i64 %loc) alwaysinline {{"
    )?;
    writeln!(out, "  br i1 %has, label %ok, label %bad")?;
    writeln!(out, "ok:")?;
    writeln!(out, "  %v = load i64, ptr %slot, align 8")?;
    writeln!(out, "  ret i64 %v")?;
    writeln!(out, "bad:")?;
    writeln!(out, "  call {cold_cc}void @__iris_set_loc(i64 %loc)")?;
    writeln!(out, "  %u = call ptr @iris_option_unwrap(ptr null)")?;
    writeln!(out, "  unreachable")?;
    writeln!(out, "}}\n")?;
    Ok(())
}

pub(super) fn emit_runtime_declares(out: &mut String, dso_local: bool) -> Result<(), CodegenError> {
    let declares: &[&str] = &[
        // Cooperative task executor (`async def` / `await`).
        "declare ptr @iris_async_task_new(ptr)",
        "declare void @iris_async_frame_set(ptr, i64, ptr, i32)",
        "declare ptr @iris_async_frame_get(ptr, i64)",
        "declare ptr @iris_async_spill_slot(ptr, i64, i64)",
        "declare ptr @iris_async_reload_slot(ptr, i64)",
        "declare i64 @iris_async_state(ptr)",
        "declare void @iris_async_set_state(ptr, i64)",
        "declare void @iris_async_schedule(ptr)",
        "declare i32 @iris_async_is_done(ptr)",
        "declare void @iris_async_wait(ptr, ptr)",
        "declare void @iris_async_complete(ptr, ptr, i32)",
        "declare ptr @iris_async_result(ptr)",
        "declare ptr @iris_async_block_on(ptr)",
        "declare ptr @iris_async_sleep(i64)",
        "declare ptr @iris_async_recv(ptr)",
        "declare ptr @iris_async_yield()",
        "declare ptr @iris_async_readable(i64)",
        "declare ptr @iris_async_writable(i64)",
        "declare ptr @iris_tcp_connect_async(ptr, i64)",
        "declare ptr @iris_tcp_write_async(i64, ptr)",
        "declare ptr @iris_http_get_async(ptr)",
        "declare ptr @iris_async_any_new()",
        "declare void @iris_async_any_add(ptr, ptr)",
        "declare ptr @iris_async_any_list(ptr)",
        "declare void @iris_async_cancel(ptr)",
        "declare void @iris_async_release(ptr)",
        "declare i32 @iris_async_is_cancelled(ptr)",
        "declare ptr @iris_box_task(ptr)",
        "declare ptr @iris_unbox_task(ptr)",
        // Typed print helpers
        "declare void @iris_print(ptr)",
        "declare void @iris_print_i64(i64)",
        "declare void @iris_print_i32(i32)",
        "declare void @iris_print_u64(i64)",
        "declare void @iris_print_f64(double)",
        "declare void @iris_print_f32(float)",
        "declare void @iris_print_bool(i32)",
        "declare void @iris_print_str(ptr)",
        "declare void @iris_panic(ptr)",
        "declare ptr @iris_read_line()",
        "declare i64 @iris_read_i64()",
        "declare double @iris_read_f64()",
        // String ops
        "declare i64 @iris_str_len(ptr)",
        "declare ptr @iris_str_concat(ptr, ptr)",
        "declare ptr @iris_str_concat_i64_buf(ptr, i64, ptr, i64)",
        "declare void @iris_str_buf_release(ptr, ptr)",
        "declare i1 @iris_str_eq(ptr, ptr)",
        "declare i1 @iris_list_eq(ptr, ptr)",
        "declare i1 @iris_map_eq(ptr, ptr)",
        "declare i1 @iris_option_eq(ptr, ptr)",
        "declare i1 @iris_result_eq(ptr, ptr)",
        "declare i1 @iris_enum_eq(ptr, ptr)",
        "declare ptr @iris_enum_from_box(ptr)",
        "declare i64 @iris_str_cmp(ptr, ptr)",
        "declare i1 @iris_str_contains(ptr, ptr)",
        "declare i1 @iris_str_starts_with(ptr, ptr)",
        "declare i1 @iris_str_ends_with(ptr, ptr)",
        "declare ptr @iris_str_to_upper(ptr)",
        "declare ptr @iris_str_to_lower(ptr)",
        "declare ptr @iris_str_trim(ptr)",
        "declare ptr @iris_str_repeat(ptr, i64)",
        "declare ptr @iris_value_to_str(ptr)",
        "declare ptr @iris_parse_i64(ptr)",
        "declare ptr @iris_parse_f64(ptr)",
        "declare i64 @iris_str_index(ptr, i64)",
        "declare ptr @iris_str_slice(ptr, i64, i64)",
        "declare ptr @iris_str_find(ptr, ptr)",
        "declare ptr @iris_str_replace(ptr, ptr, ptr)",
        "declare ptr @iris_const_str()",
        "declare ptr @iris_intern_lit(ptr, ptr, i64)",
        // Option / Result
        "declare ptr @iris_make_some(ptr)",
        "declare ptr @iris_make_none()",
        "declare i32 @iris_is_some(ptr)",
        "declare ptr @iris_option_unwrap(ptr)",
        "declare ptr @iris_make_ok(ptr)",
        "declare ptr @iris_make_err(ptr)",
        "declare i32 @iris_is_ok(ptr)",
        "declare ptr @iris_result_unwrap(ptr)",
        "declare ptr @iris_result_unwrap_err(ptr)",
        // Collections
        "declare ptr @iris_list_new()",
        "declare void @iris_list_push(ptr, ptr)",
        "declare void @iris_list_push_i64(ptr, i64)",
        "declare void @iris_list_push_f64(ptr, double)",
        "declare void @iris_list_push_u8(ptr, i8)",
        "declare void @iris_list_push_repeat_i64(ptr, i64, i64)",
        "declare void @iris_list_push_repeat_f64(ptr, i64, double)",
        "declare ptr @iris_list_reserve_push_fast(ptr, i64, i32)",
        "declare i64 @iris_list_len(ptr)",
        "declare ptr @iris_list_get(ptr, i64)",
        "declare i64 @iris_list_get_i64(ptr, i64) memory(read)",
        "declare double @iris_list_get_f64(ptr, i64) memory(read)",
        "declare i8 @iris_list_get_u8(ptr, i64) memory(read)",
        "declare void @iris_list_set(ptr, i64, ptr)",
        "declare void @iris_list_set_u8(ptr, i64, i8)",
        "declare void @iris_list_set_i64(ptr, i64, i64)",
        "declare void @iris_list_set_f64(ptr, i64, double)",
        "declare ptr @iris_list_pop(ptr)",
        "declare ptr @iris_map_new()",
        "declare void @iris_map_set(ptr, ptr, ptr)",
        "declare ptr @iris_map_get(ptr, ptr)",
        "declare i1 @iris_map_contains(ptr, ptr)",
        "declare void @iris_map_remove(ptr, ptr)",
        "declare void @iris_map_set_str(ptr, ptr, ptr)",
        "declare void @iris_map_set_str_i64(ptr, ptr, i64)",
        "declare i32 @iris_map_get_str_i64(ptr, ptr, ptr)",
        "declare void @iris_map_set_i64_i64(ptr, i64, i64)",
        "declare i32 @iris_map_get_i64_i64(ptr, i64, ptr)",
        "declare ptr @iris_map_get_str(ptr, ptr)",
        "declare i1 @iris_map_contains_str(ptr, ptr)",
        "declare void @iris_map_remove_str(ptr, ptr)",
        "declare i64 @iris_map_len(ptr)",
        // Extended collections (Phase 58)
        "declare i1 @iris_list_contains(ptr, ptr)",
        "declare void @iris_list_sort(ptr)",
        "declare ptr @iris_map_keys(ptr)",
        "declare ptr @iris_map_values(ptr)",
        "declare ptr @iris_list_concat(ptr, ptr)",
        "declare ptr @iris_list_slice(ptr, i64, i64)",
        // File I/O (Phase 56)
        "declare ptr @iris_file_read_all(ptr)",
        "declare ptr @iris_file_write_all(ptr, ptr)",
        "declare i32 @iris_file_exists(ptr)",
        "declare ptr @iris_file_lines(ptr)",
        // Streaming file I/O
        "declare i64 @iris_file_open(ptr, ptr)",
        "declare i32 @iris_file_close(i64)",
        "declare ptr @iris_file_read(i64, i64)",
        "declare i32 @iris_file_write(i64, ptr)",
        // Database
        "declare i64 @iris_db_open(ptr)",
        "declare i64 @iris_db_exec(i64, ptr)",
        "declare i64 @iris_db_exec_params(i64, ptr, ptr)",
        "declare ptr @iris_db_query(i64, ptr)",
        "declare ptr @iris_db_query_params(i64, ptr, ptr)",
        "declare i64 @iris_db_close(i64)",
        // Process / environment (Phase 59)
        "declare void @exit(i32)",
        "declare ptr @iris_alloc_bytes(i64)",
        "declare void @iris_set_alloc_site(i64)",
        "declare void @iris_free_bytes(ptr)",
        "declare void @iris_register_native_drop(ptr, ptr)",
        "declare i32 @iris_record_unique(ptr, i32)",
        "declare ptr @iris_list_unique_record(ptr, i64)",
        "declare void @iris_trait_object_drop(ptr)",
        "declare void @iris_set_argv(i32, ptr)",
        "declare void @iris_end_program(ptr)",
        "declare void @iris_sandbox_set_policy(i32, i32, i32)",
        "declare void @iris_sandbox_set_profile(i32, i32, i32, i32, i32, i32)",
        "declare void @iris_sandbox_set_policy_spec(ptr, i32)",
        "declare void @iris_sandbox_sync_env()",
        "declare ptr @iris_process_args()",
        "declare ptr @iris_env_var(ptr)",
        // Arrays / Tensors
        "declare ptr @iris_alloc_array()",
        "declare void @iris_bounds_check(i64, i64)",
        "declare void @iris_overflow_abort(i32, i64, i64) noreturn",
        "declare void @iris_div_zero_abort() noreturn",
        "declare { i8, i1 } @llvm.sadd.with.overflow.i8(i8, i8)",
        "declare { i8, i1 } @llvm.ssub.with.overflow.i8(i8, i8)",
        "declare { i8, i1 } @llvm.smul.with.overflow.i8(i8, i8)",
        "declare { i8, i1 } @llvm.uadd.with.overflow.i8(i8, i8)",
        "declare { i8, i1 } @llvm.usub.with.overflow.i8(i8, i8)",
        "declare { i8, i1 } @llvm.umul.with.overflow.i8(i8, i8)",
        "declare { i32, i1 } @llvm.sadd.with.overflow.i32(i32, i32)",
        "declare { i32, i1 } @llvm.ssub.with.overflow.i32(i32, i32)",
        "declare { i32, i1 } @llvm.smul.with.overflow.i32(i32, i32)",
        "declare { i32, i1 } @llvm.uadd.with.overflow.i32(i32, i32)",
        "declare { i32, i1 } @llvm.usub.with.overflow.i32(i32, i32)",
        "declare { i32, i1 } @llvm.umul.with.overflow.i32(i32, i32)",
        "declare { i64, i1 } @llvm.sadd.with.overflow.i64(i64, i64)",
        "declare { i64, i1 } @llvm.ssub.with.overflow.i64(i64, i64)",
        "declare { i64, i1 } @llvm.smul.with.overflow.i64(i64, i64)",
        "declare { i64, i1 } @llvm.uadd.with.overflow.i64(i64, i64)",
        "declare { i64, i1 } @llvm.usub.with.overflow.i64(i64, i64)",
        "declare { i64, i1 } @llvm.umul.with.overflow.i64(i64, i64)",
        "declare void @llvm.assume(i1)",
        "@iris_loc_files = external global ptr",
        "@iris_stack_warn_limit = external global i64",
        "declare ptr @llvm.stacksave.p0()",
        "declare void @llvm.memcpy.p0.p0.i64(ptr, ptr, i64, i1)",
        "declare ptr @iris_loc_slot()",
        "declare void @iris_bounds_check_abort(i64, i64) noreturn",
        "declare ptr @iris_array_load(ptr, i64)",
        "declare void @iris_array_store(ptr, i64, ptr)",
        "declare double @iris_tensor_get_at(ptr, i32, ...)",
        "declare void @iris_tensor_set_at(ptr, double, i32, ...)",
        // Tensor runtime (real ops)
        "declare ptr @iris_tensor_matmul(ptr, ptr)",
        "declare ptr @iris_tensor_add(ptr, ptr)",
        "declare ptr @iris_tensor_sub(ptr, ptr)",
        "declare ptr @iris_tensor_mul(ptr, ptr)",
        "declare ptr @iris_tensor_div(ptr, ptr)",
        "declare ptr @iris_tensor_neg(ptr)",
        "declare ptr @iris_tensor_relu(ptr)",
        "declare ptr @iris_tensor_sigmoid(ptr)",
        "declare ptr @iris_tensor_tanh_act(ptr)",
        "declare ptr @iris_tensor_exp(ptr)",
        "declare ptr @iris_tensor_log(ptr)",
        "declare ptr @iris_tensor_sqrt(ptr)",
        "declare ptr @iris_tensor_abs(ptr)",
        "declare ptr @iris_tensor_reshape(ptr, i32, ptr)",
        "declare ptr @iris_tensor_transpose(ptr, i32, ptr)",
        "declare ptr @iris_tensor_reduce_sum(ptr, i32, i32)",
        "declare ptr @iris_tensor_reduce_max(ptr, i32, i32)",
        "declare ptr @iris_tensor_reduce_mean(ptr, i32, i32)",
        "declare ptr @iris_tensor_reduce_multi(ptr, ptr, i32, ptr, i32)",
        "declare ptr @iris_tensor_einsum(ptr, ptr, ptr)",
        "declare ptr @iris_tensor_einsum_single(ptr, ptr)",
        "declare ptr @iris_tensor_from_lists(ptr, ptr)",
        "declare ptr @iris_tensor_to_list(ptr)",
        "declare ptr @iris_tensor_tape(ptr)",
        "declare ptr @iris_tensor_sum_all(ptr)",
        "declare i64 @iris_tensor_backward(ptr)",
        "declare ptr @iris_tensor_grad(ptr)",
        "declare double @iris_tensor_item(ptr)",
        // GC reference counting
        "declare void @iris_retain(ptr)",
        "declare void @iris_release(ptr)",
        "declare void @iris_drop_box(ptr)",
        "declare void @iris_retain_kind(ptr, i32)",
        // Effect handler runtime
        "declare void @iris_push_handler_arm(ptr, ptr, i32, ptr)",
        "declare void @iris_push_handler_frame()",
        "declare void @iris_pop_handler()",
        "declare i32 @iris_handler_depth()",
        "declare i32 @iris_can_handle(ptr)",
        "declare i32 @iris_handler_has_resume(ptr)",
        "declare ptr @iris_find_handler_fn(ptr)",
        "declare void @iris_resume_cont(ptr, i64)",
        "declare i64 @iris_effect_dispatch_or_call(ptr, ptr, ptr, ptr)",
        "declare ptr @iris_extern_or_abort(ptr)",
        "declare void @iris_release_kind(ptr, i32)",
        "declare void @iris_ui_pool_clear_cell(i64, ptr)",
        // Channels / Concurrency
        "declare ptr @iris_chan_new(i64)",
        "declare void @iris_chan_send(ptr, ptr)",
        "declare ptr @iris_chan_recv(ptr)",
        "declare void @iris_spawn_fn(ptr, ptr)",
        "declare i64 @iris_async_pause_pool()",
        "declare void @iris_async_resume_pool(i64)",
        "declare ptr @iris_task_group_new()",
        "declare void @iris_task_group_spawn(ptr, ptr, ptr)",
        "declare void @iris_task_group_join(ptr)",
        "declare void @iris_task_group_cancel(ptr)",
        "declare i32 @iris_task_group_is_cancelled(ptr)",
        "declare i32 @iris_current_task_cancelled()",
        // 4th parameter is the capture environment. The C runtime has always
        // had it (`void* arg`, forwarded to the body as its second argument);
        // codegen simply never passed it. See known-issues issue 12.
        "declare void @iris_par_for(ptr, i64, i64, ptr)",
        "declare ptr @iris_par_map(ptr, ptr, ptr)",
        "declare void @iris_barrier()",
        // Structs / Tuples / Closures
        "declare ptr @iris_make_struct(i32, ...)",
        "declare ptr @iris_get_field(ptr, i32)",
        "declare ptr @iris_make_tuple(i32, ...)",
        "declare ptr @iris_get_element(ptr, i32)",
        "declare ptr @iris_make_closure(ptr, i32, ...)",
        "declare ptr @iris_closure_fn(ptr)",
        "declare ptr @iris_closure_get_capture(ptr, i32)",
        // Variants
        "declare ptr @iris_make_variant(i64, i32, ...)",
        "declare ptr @iris_make_variant_1(i64, ptr)",
        "declare ptr @iris_make_variant_2(i64, ptr, ptr)",
        "declare ptr @iris_make_variant_1_owned(i64, ptr)",
        "declare ptr @iris_make_variant_2_owned(i64, ptr, ptr)",
        "declare i64 @iris_get_variant_tag(ptr)",
        "declare ptr @iris_extract_variant_field(ptr, i64)",
        // Atomics / Mutex
        "declare ptr @iris_atomic_new(ptr)",
        "declare ptr @iris_atomic_load(ptr)",
        "declare void @iris_atomic_store(ptr, ptr)",
        "declare ptr @iris_atomic_add(ptr, ptr)",
        "declare ptr @iris_atomic_new_i64(i64)",
        "declare i64 @iris_atomic_load_i64(ptr)",
        "declare void @iris_atomic_store_i64(ptr, i64)",
        "declare i64 @iris_atomic_add_i64(ptr, i64)",
        "declare i64 @iris_transaction_begin()",
        "declare i64 @iris_transaction_commit()",
        "declare i64 @iris_transaction_rollback()",
        "declare i64 @iris_transaction_depth()",
        "@iris_tx_global_depth = external global i64",
        "declare ptr @iris_mutex_new(ptr)",
        "declare ptr @iris_mutex_lock(ptr)",
        "declare void @iris_mutex_unlock(ptr)",
        // Grad / Sparse
        "declare ptr @iris_make_grad(double, double)",
        "declare double @iris_grad_value(ptr)",
        "declare double @iris_grad_tangent(ptr)",
        "declare ptr @iris_grad_add(ptr, ptr)",
        "declare ptr @iris_grad_sub(ptr, ptr)",
        "declare ptr @iris_grad_mul(ptr, ptr)",
        "declare ptr @iris_grad_div(ptr, ptr)",
        "declare ptr @iris_grad_neg(ptr)",
        "declare ptr @iris_sparse_add(ptr, ptr)",
        "declare ptr @iris_sparse_sub(ptr, ptr)",
        "declare ptr @iris_sparse_mul_scalar(ptr, double)",
        "declare ptr @iris_tape_record(double, ptr, i64, ptr, ptr)",
        "declare void @iris_backward(ptr)",
        "declare double @iris_tape_grad(ptr)",
        "declare i64 @iris_tape_mark(i64)",
        "declare void @iris_tape_release(i64, i64)",
        "declare void @iris_tape_pin()",
        "declare ptr @iris_sparsify(ptr)",
        "declare ptr @iris_densify(ptr)",
        "declare i64 @iris_sparse_nnz(ptr)",
        "declare ptr @iris_tensor_sparsify(ptr)",
        "declare ptr @iris_sparse_mul_int(ptr, i64)",
        // Boxing helpers (scalar → IrisVal*)
        "declare ptr @iris_box_i64(i64)",
        "declare ptr @iris_box_i32(i32)",
        "declare ptr @iris_box_u64(i64)",
        "declare ptr @iris_box_f64(double)",
        "declare ptr @iris_box_f32(float)",
        // `int` in C, so an `i32`: an `i1` argument leaves the register's upper
        // bits undefined -- Win64 extends it to 8 bits at most, even with
        // `zeroext` -- and the C side reads 32, so a boxed `false` read back
        // as true whenever the register last held an address.
        "declare ptr @iris_box_bool(i32)",
        "declare ptr @iris_box_str(ptr)",
        "declare ptr @iris_box_struct(ptr)",
        "declare ptr @iris_box_native_object(ptr)",
        "declare ptr @iris_box_scalar_array(ptr, i64)",
        "declare ptr @iris_box_array_list(ptr)",
        "declare ptr @iris_box_list(ptr)",
        "declare ptr @iris_box_map(ptr)",
        "declare ptr @iris_box_option(ptr)",
        "declare ptr @iris_box_result(ptr)",
        "declare ptr @iris_box_chan(ptr)",
        "declare ptr @iris_box_task_group(ptr)",
        "declare ptr @iris_box_atomic(ptr)",
        "declare ptr @iris_box_mutex(ptr)",
        "declare ptr @iris_box_grad(ptr)",
        "declare ptr @iris_box_sparse(ptr)",
        "declare ptr @iris_box_weak_ref(ptr)",
        "declare ptr @iris_box_tensor(ptr)",
        // Unboxing helpers (IrisVal* → scalar)
        "declare i64 @iris_unbox_i64(ptr)",
        "declare double @iris_unbox_f64(ptr)",
        "declare i32 @iris_unbox_bool(ptr)",
        "declare ptr @iris_unbox_str(ptr)",
        "declare ptr @iris_unbox_list(ptr)",
        "declare ptr @iris_unbox_map(ptr)",
        "declare ptr @iris_unbox_option(ptr)",
        "declare ptr @iris_unbox_result(ptr)",
        "declare ptr @iris_unbox_chan(ptr)",
        "declare ptr @iris_unbox_task_group(ptr)",
        "declare ptr @iris_unbox_atomic(ptr)",
        "declare ptr @iris_unbox_mutex(ptr)",
        "declare ptr @iris_unbox_grad(ptr)",
        "declare ptr @iris_unbox_sparse(ptr)",
        "declare ptr @iris_unbox_weak_ref(ptr)",
        "declare ptr @iris_unbox_tensor(ptr)",
        "declare ptr @iris_unbox_native_object(ptr)",
        "declare ptr @iris_unbox_pop_ptr(ptr, i32)",
        // Typed to-string conversions
        "declare ptr @iris_i64_to_str(i64)",
        "declare ptr @iris_i32_to_str(i32)",
        "declare ptr @iris_u64_to_str(i64)",
        "declare ptr @iris_f64_to_str(double)",
        "declare ptr @iris_f32_to_str(float)",
        "declare ptr @iris_bool_to_str(i32)",
        "declare ptr @iris_str_to_str(ptr)",
        // Math helpers
        "declare i64 @iris_pow_int(i64, i64, i32)",
        "declare ptr @iris_atomic_add_int(ptr, ptr, i32)",
        "declare i64 @iris_min_i64(i64, i64)",
        "declare i64 @iris_max_i64(i64, i64)",
        "declare i64 @iris_abs_i64(i64)",
        // Integer overflow-checked arithmetic
        "declare double @iris_sign_f64(double)",
        "declare double @tan(double)",
        // LLVM intrinsics
        "declare double @llvm.sqrt.f64(double)",
        "declare <4 x double> @llvm.sqrt.v4f64(<4 x double>)",
        "declare double @llvm.fabs.f64(double)",
        "declare double @llvm.floor.f64(double)",
        "declare double @llvm.ceil.f64(double)",
        // Prefer C math library `round` functions rather than llvm intrinsics
        "declare double @round(double)",
        "declare float @roundf(float)",
        "declare double @llvm.sin.f64(double)",
        "declare double @llvm.cos.f64(double)",
        "declare double @llvm.exp.f64(double)",
        "declare double @llvm.log.f64(double)",
        "declare double @llvm.log2.f64(double)",
        "declare double @llvm.pow.f64(double, double)",
        "declare double @llvm.minnum.f64(double, double)",
        "declare double @llvm.maxnum.f64(double, double)",
        "declare float @llvm.sqrt.f32(float)",
        "declare float @llvm.fabs.f32(float)",
        "declare float @llvm.floor.f32(float)",
        "declare float @llvm.ceil.f32(float)",
        "declare float @llvm.sin.f32(float)",
        "declare float @llvm.cos.f32(float)",
        "declare float @llvm.exp.f32(float)",
        "declare float @llvm.log.f32(float)",
        "declare float @llvm.log2.f32(float)",
        "declare float @llvm.pow.f32(float, float)",
        "declare float @llvm.minnum.f32(float, float)",
        "declare float @llvm.maxnum.f32(float, float)",
        "declare i8 @llvm.smin.i8(i8, i8)",
        "declare i8 @llvm.smax.i8(i8, i8)",
        "declare i8 @llvm.umin.i8(i8, i8)",
        "declare i8 @llvm.umax.i8(i8, i8)",
        "declare i8 @llvm.abs.i8(i8, i1)",
        "declare i8 @llvm.fptosi.sat.i8.f32(float)",
        "declare i8 @llvm.fptoui.sat.i8.f32(float)",
        "declare i8 @llvm.fptosi.sat.i8.f64(double)",
        "declare i8 @llvm.fptoui.sat.i8.f64(double)",
        "declare i32 @llvm.smin.i32(i32, i32)",
        "declare i32 @llvm.smax.i32(i32, i32)",
        "declare i32 @llvm.umin.i32(i32, i32)",
        "declare i32 @llvm.umax.i32(i32, i32)",
        "declare i32 @llvm.abs.i32(i32, i1)",
        "declare i32 @llvm.fptosi.sat.i32.f32(float)",
        "declare i32 @llvm.fptoui.sat.i32.f32(float)",
        "declare i32 @llvm.fptosi.sat.i32.f64(double)",
        "declare i32 @llvm.fptoui.sat.i32.f64(double)",
        "declare i64 @llvm.smin.i64(i64, i64)",
        "declare i64 @llvm.smax.i64(i64, i64)",
        "declare i64 @llvm.umin.i64(i64, i64)",
        "declare i64 @llvm.umax.i64(i64, i64)",
        "declare i64 @llvm.abs.i64(i64, i1)",
        "declare i64 @llvm.fptosi.sat.i64.f32(float)",
        "declare i64 @llvm.fptoui.sat.i64.f32(float)",
        "declare i64 @llvm.fptosi.sat.i64.f64(double)",
        "declare i64 @llvm.fptoui.sat.i64.f64(double)",
        "declare float @tanf(float)",
        "declare void @iris_par_for_chunked(ptr, i64, i64, ptr)",
        // String split/join (Phase 95)
        "declare ptr @iris_str_split(ptr, ptr)",
        "declare ptr @iris_str_join(ptr, ptr)",
        // Time/OS (Phase 97)
        "declare i64 @iris_now_ms()",
        "declare void @iris_sleep_ms(i64)",
        // TCP networking
        "declare i64 @iris_tcp_connect(ptr, i64)",
        "declare i64 @iris_tcp_listen(i64)",
        "declare i64 @iris_tcp_accept(i64)",
        "declare ptr @iris_tcp_read(i64)",
        "declare void @iris_tcp_write(i64, ptr)",
        "declare void @iris_tcp_close(i64)",
        // UDP networking
        "declare i64 @iris_udp_open(i64)",
        "declare void @iris_udp_send(i64, ptr, i64)",
        "declare i64 @iris_udp_send_call(i64, ptr)",
        "declare ptr @iris_udp_recv(i64)",
        "declare void @iris_udp_close(i64)",
        "declare i64 @iris_udp_close_call(i64)",
        // Phase 104: New builtins
        // HTTP
        "declare ptr @iris_http_get(ptr)",
        "declare ptr @iris_http_post(ptr, ptr)",
        "declare ptr @iris_http_post_json(ptr, ptr)",
        "declare ptr @iris_http_request(ptr, ptr, ptr)",
        // JSON
        "declare ptr @iris_json_parse(ptr)",
        "declare ptr @iris_json_stringify(ptr)",
        // Set
        "declare ptr @iris_set_new()",
        "declare void @iris_set_add(ptr, ptr)",
        "declare i1 @iris_set_contains(ptr, ptr)",
        "declare void @iris_set_remove(ptr, ptr)",
        "declare i64 @iris_set_len(ptr)",
        "declare ptr @iris_set_to_list(ptr)",
        // Regex
        "declare i1 @iris_regex_match(ptr, ptr)",
        "declare ptr @iris_regex_find_all(ptr, ptr)",
        "declare ptr @iris_regex_replace(ptr, ptr, ptr)",
        "declare ptr @iris_regex_replace_all(ptr, ptr, ptr)",
        // DateTime
        "declare ptr @iris_datetime_now()",
        "declare double @iris_datetime_timestamp()",
        "declare ptr @iris_datetime_format(ptr)",
        // OS / Path
        "declare ptr @iris_cwd()",
        "declare ptr @iris_db_error()",
        "declare ptr @iris_listdir(ptr)",
        "declare ptr @iris_path_join(ptr, ptr)",
        "declare i1 @iris_path_exists(ptr)",
        "declare i1 @iris_mkdir(ptr)",
        "declare i1 @iris_remove_file(ptr)",
        // Type introspection
        "declare ptr @iris_type_of(ptr)",
        // Random
        "declare i64 @iris_seed(i64)",
        "declare i64 @iris_random_seed()",
        "declare double @iris_random()",
        "declare i64 @iris_random_range(i64, i64)",
        // Hash / Encoding
        "declare i64 @iris_hash(ptr)",
        "declare ptr @iris_base64_encode(ptr)",
        "declare ptr @iris_base64_decode(ptr)",
        // String extras
        "declare ptr @iris_char_at(ptr, i64)",
        "declare ptr @iris_str_reverse(ptr)",
        // Phase 105: Extended builtins
        // String extras
        "declare ptr @iris_str_pad_left(ptr, i64, ptr)",
        "declare ptr @iris_fmt_fixed(double, i64)",
        "declare ptr @iris_fmt_pad(ptr, i64, i64)",
        "declare ptr @iris_str_pad_right(ptr, i64, ptr)",
        "declare ptr @iris_str_chars(ptr)",
        "declare ptr @iris_str_bytes(ptr)",
        "declare ptr @iris_file_read_bytes(ptr)",
        "declare ptr @iris_input_bytes()",
        "declare i64 @iris_output_bytes(ptr)",
        "declare i64 @iris_eprint_line(ptr)",
        "declare ptr @iris_unit_variant(i64)",
        "declare ptr @iris_text_bytes(ptr)",
        "declare ptr @iris_bytes_text(ptr)",
        "declare i64 @iris_str_count(ptr, ptr)",
        // Math constants/predicates
        "declare double @iris_math_pi()",
        "declare double @iris_math_e()",
        "declare double @iris_math_inf()",
        "declare i1 @iris_is_nan(double)",
        "declare i1 @iris_is_inf(double)",
        // OS / System
        "declare ptr @iris_env_get(ptr)",
        "declare i32 @iris_env_set(ptr, ptr)",
        "declare i64 @iris_exit_code(i64)",
        "declare ptr @iris_exec_cmd(ptr)",
        "declare i64 @iris_pid()",
        // Crypto / UUID
        "declare ptr @iris_uuid()",
        "declare ptr @iris_sha256(ptr)",
        "declare ptr @iris_hex_encode(ptr)",
        "declare ptr @iris_hex_decode(ptr)",
        "declare ptr @iris_hmac_sha256(ptr, ptr)",
        "declare i1 @iris_hmac_sha256_verify(ptr, ptr, ptr)",
        "declare ptr @iris_hkdf_sha256(ptr, ptr, ptr, i64)",
        "declare ptr @iris_chacha20_poly1305_seal(ptr, ptr, ptr, ptr)",
        "declare ptr @iris_chacha20_poly1305_open(ptr, ptr, ptr, ptr)",
        "declare ptr @iris_ed25519_keypair()",
        "declare ptr @iris_ed25519_sign(ptr, ptr)",
        "declare i1 @iris_ed25519_verify(ptr, ptr, ptr)",
        "declare ptr @iris_csprng_hex(i64)",
        // Deque
        "declare ptr @iris_deque_new()",
        "declare ptr @iris_deque_push_front(ptr, i64)",
        "declare ptr @iris_deque_push_back(ptr, i64)",
        "declare i64 @iris_deque_pop_front(ptr)",
        "declare i64 @iris_deque_pop_back(ptr)",
        "declare i64 @iris_deque_len(ptr)",
        // FFI
        "declare ptr @iris_ffi_open(ptr)",
        "declare i64 @iris_ffi_call(ptr, ptr)",
        "declare i1 @iris_ffi_close(ptr)",
        // Expanded C FFI
        "declare i64 @iris_ffi_call_i64(ptr, ptr, ptr, i32)",
        "declare i64 @iris_ffi_out_new(i64)",
        "declare i64 @iris_ffi_out_free(i64)",
        "declare i64 @iris_ffi_out_len(i64)",
        "declare double @iris_ffi_out_get_f64(i64, i64)",
        "declare i64 @iris_ffi_out_get_i64(i64, i64)",
        "declare i64 @iris_ffi_out_get_i32_i64(i64, i64)",
        "declare double @iris_ffi_out_get_f32(i64, i64)",
        "declare i64 @iris_ffi_out_get_u8(i64, i64)",
        "declare ptr @iris_ffi_out_get_str(i64)",
        "declare ptr @iris_ffi_out_get_str_range(i64, i64, i64)",
        "declare i64 @iris_ffi_out_set_f64(i64, i64, double)",
        "declare i64 @iris_ffi_out_set_i64(i64, i64, i64)",
        "declare i64 @iris_ffi_out_set_i32(i64, i64, i64)",
        "declare i64 @iris_ffi_out_set_f32(i64, i64, double)",
        "declare i64 @iris_ffi_out_set_u8(i64, i64, i64)",
        "declare i64 @iris_ffi_out_write_bytes(i64, i64, ptr)",
        "declare double @iris_ffi_call_f64(ptr, ptr, ptr, i32)",
        "declare ptr @iris_ffi_call_str(ptr, ptr, ptr, i32)",
        "declare i64 @iris_ffi_call_void(ptr, ptr, ptr, i32)",
        // Python FFI
        "declare ptr @iris_python_eval(ptr)",
        "declare i64 @iris_python_exec(ptr)",
        "declare ptr @iris_python_call(ptr, ptr, ptr)",
        "declare ptr @iris_python_version()",
        // Rust FFI (cdylib)
        "declare ptr @iris_rust_lib_open(ptr)",
        "declare i64 @iris_rust_call_i64(ptr, ptr, ptr, i32)",
        "declare double @iris_rust_call_f64(ptr, ptr, ptr, i32)",
        "declare i64 @iris_rust_call_void(ptr, ptr, ptr, i32)",
        // Functional list ops
        "declare double @iris_list_sum(ptr)",
        "declare i64 @iris_list_min(ptr)",
        "declare i64 @iris_list_max(ptr)",
        "declare i64 @iris_list_index_of(ptr, i64)",
        "declare i64 @iris_list_count(ptr, i64)",
        "declare ptr @iris_list_reverse(ptr)",
        "declare ptr @iris_list_take(ptr, i64)",
        "declare ptr @iris_list_drop(ptr, i64)",
        // Deque front/back accessors
        "declare i64 @iris_deque_front(ptr)",
        "declare i64 @iris_deque_back(ptr)",
        // Channel extras
        "declare ptr @iris_chan_try_recv(ptr)",
        "declare i64 @iris_chan_len(ptr)",
        // First parameter is the channel count, matching
        // `int64_t iris_select(int64_t n, ...)` in iris_runtime.c.
        "declare i64 @iris_select(i64, ...)",
        "declare i1 @iris_timeout(i64)",
        // FFI variadic call
        "declare i64 @iris_ffi_call_args(ptr, ptr, ptr, i32)",
        "declare i1 @iris_ffi_has(ptr, ptr)",
        "declare i64 @iris_ffi_call_reals_i64(ptr, ptr, ptr, i32, i64)",
        "declare double @iris_ffi_call_reals_f64(ptr, ptr, ptr, i32, i64)",
        "declare ptr @iris_ffi_call_reals_str(ptr, ptr, ptr, i32, i64)",
        "declare i64 @iris_ffi_call_reals_void(ptr, ptr, ptr, i32, i64)",
        "declare i64 @iris_ffi_call_cell(ptr, ptr, i64, i64, i64, i64)",
        // Concurrency extras
        "declare i64 @iris_thread_count()",
        "declare i64 @iris_clock_us()",
        // Terminal / Interactive Input
        "declare i64 @iris_read_key()",
        "declare ptr @iris_read_password(ptr)",
        "declare i64 @iris_term_clear()",
        "declare i64 @iris_term_cursor(i64, i64)",
        "declare i64 @iris_term_show_cursor(i64)",
        "declare i64 @iris_term_set_color(i64, i64)",
        "declare i64 @iris_term_reset()",
        "declare i64 @iris_term_rows()",
        "declare i64 @iris_term_cols()",
        // BitSet
        "declare ptr @iris_bitset_new(i64)",
        "declare ptr @iris_bitset_set(ptr, i64)",
        "declare i1 @iris_bitset_get(ptr, i64)",
        "declare i64 @iris_bitset_count(ptr)",
        "declare ptr @iris_bitset_clear(ptr, i64)",
        // New builtins (list ops, map_entries, recv_timeout, weak refs, gc)
        "declare i64 @iris_list_remove(ptr, i64)",
        "declare i64 @iris_list_insert(ptr, i64, ptr)",
        "declare ptr @iris_map_entries(ptr)",
        "declare ptr @iris_map_new_by(i32)",
        "declare i64 @iris_map_note_key(ptr, ptr, ptr)",
        "declare ptr @iris_map_key_values(ptr)",
        "declare ptr @iris_recv_timeout(ptr, i64)",
        "declare void @iris_chan_send_b(ptr, ptr)",
        "declare ptr @iris_weak_ref(ptr)",
        "declare ptr @iris_weak_ref_new(ptr)",
        "declare ptr @iris_weak_ref_snapshot(ptr)",
        "declare i32 @iris_weak_alive(ptr)",
        "declare ptr @iris_weak_upgrade(ptr)",
        "declare ptr @iris_gc_stats_map()",
        "declare i32 @iris_gc_collect_call()",
        // Reflection & Dynamic Evaluation
        "declare i32 @iris_reflection_available()",
        "declare i32 @iris_validate(ptr)",
        "declare ptr @iris_eval(ptr)",
        "declare ptr @iris_eval_i64(ptr)",
    ];
    for decl in declares {
        if dso_local
            && (*decl == "@iris_stack_warn_limit = external global i64"
                || *decl == "@iris_tx_global_depth = external global i64")
        {
            writeln!(
                out,
                "{}",
                decl.replacen("= external global", "= external dso_local global", 1)
            )?;
        } else {
            writeln!(out, "{}", decl)?;
        }
    }
    writeln!(out)?;
    writeln!(out, "!90000 = !{{!\"iris_tbaa\"}}")?;
    writeln!(out, "!90001 = !{{!\"iris_list_hdr\", !90000, i64 0}}")?;
    writeln!(out, "!90002 = !{{!\"iris_list_elem\", !90000, i64 0}}")?;
    writeln!(out, "!90003 = !{{!\"iris_tx_depth\", !90000, i64 0}}")?;
    writeln!(out, "!90004 = !{{!90001, !90001, i64 0}}")?;
    writeln!(out, "!90005 = !{{!90002, !90002, i64 0}}")?;
    writeln!(out, "!90006 = !{{!90003, !90003, i64 0}}")?;
    writeln!(out, "!90009 = !{{!\"iris_node_pool\", !90000, i64 0}}")?;
    writeln!(out, "!90010 = !{{!\"iris_node\", !90000, i64 0}}")?;
    writeln!(out, "!90011 = !{{!90009, !90009, i64 0}}")?;
    writeln!(out, "!90012 = !{{!90010, !90010, i64 0}}")?;
    writeln!(out, "!90007 = !{{!\"branch_weights\", i32 1, i32 2000}}")?;
    writeln!(out, "!90008 = !{{!\"branch_weights\", i32 2000, i32 1}}")?;
    writeln!(out)?;
    Ok(())
}
