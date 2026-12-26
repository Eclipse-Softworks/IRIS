//! LLVM code for the writes that [`super::field_writes`] finds.
//!
//! Each record type `R` that needs them gets these functions, which LLVM puts
//! in line where that pays:
//!
//! - `__iris_copy_R(record)`: a copy with one reference, which holds the
//!   fields of its own accord.
//! - `__iris_own_R(slot)`: the record in `slot`, after replacing it by a copy
//!   if something else refers to it as well.
//! - `__iris_own_elem_R(list, index)`: the same for an element of a list.
//! - `__iris_take_R(record)`: the same for a record used for the last time.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write;

use super::{Change, Changes, FieldWrite, Place};
use crate::codegen::llvm_ir::{
    coerce_llvm_store_val, emit_array_copy, llvm_type_complete, llvm_val, native_drop_fn_name,
    runtime_rc_kind_for_type, scalar_array_parts, STATE_GLOBAL_PREFIX,
};
use crate::error::CodegenError;
use crate::ir::function::IrFunction;
use crate::ir::module::IrModule;
use crate::ir::value::ValueId;

thread_local! {
    /// The record types whose functions the module being emitted calls.
    static NEEDED: RefCell<BTreeSet<String>> = const { RefCell::new(BTreeSet::new()) };
}

/// What the code around a write knows about its values.
pub(in crate::codegen) struct Values<'a> {
    pub func: &'a IrFunction,
    pub consts: &'a HashMap<ValueId, String>,
    pub emitted_types: &'a HashMap<ValueId, String>,
}

impl Values<'_> {
    fn text(&self, v: ValueId) -> String {
        llvm_val(v, self.consts, self.func)
    }

    fn llvm_type(&self, v: ValueId) -> Option<String> {
        self.emitted_types.get(&v).cloned().or_else(|| {
            self.func
                .value_type(v)
                .and_then(|t| llvm_type_complete(t).ok())
        })
    }
}

fn symbol(what: &str, record: &str) -> String {
    let id = native_drop_fn_name(record);
    let id = id.rsplit('_').next().unwrap_or(&id);
    format!("__iris_{what}_{id}")
}

fn need(record: &str) {
    NEEDED.with(|n| n.borrow_mut().insert(record.to_owned()));
}

/// Emits `write`, at the source position `loc`.
pub(in crate::codegen) fn emit_field_write(
    out: &mut String,
    write: &FieldWrite,
    values: &Values<'_>,
    index: Option<&str>,
    loc: i64,
    counter: &mut u32,
) -> Result<(), CodegenError> {
    let record = &write.changes.name;
    need(record);
    *counter += 1;
    let made = match &write.place {
        Place::Last { result, .. } => format!("%v{}", result.0),
        _ => format!("%own{counter}"),
    };
    let own = symbol("own", record);
    match &write.place {
        Place::Cell(cell) => writeln!(
            out,
            "  {made} = call ptr @{own}(ptr {}, i32 0, i64 {loc})",
            values.text(*cell)
        )?,
        Place::State(var) => writeln!(
            out,
            "  {made} = call ptr @{own}(ptr @{STATE_GLOBAL_PREFIX}{var}, i32 1, i64 {loc})"
        )?,
        Place::Element { list, .. } => writeln!(
            out,
            "  {made} = call ptr @{}(ptr {}, i64 {}, i64 {loc})",
            symbol("own_elem", record),
            values.text(*list),
            index.unwrap_or("0")
        )?,
        Place::Last { from, .. } => writeln!(
            out,
            "  {made} = call ptr @{}(ptr {}, i64 {loc})",
            symbol("take", record),
            values.text(*from)
        )?,
    }
    let mut replaced = Vec::new();
    emit_changes(
        out,
        &write.changes,
        &made,
        values,
        loc,
        counter,
        &mut replaced,
    )?;
    // Last, when the record is whole again.
    for (old, kind) in replaced {
        writeln!(out, "  call void @iris_release_kind(ptr {old}, i32 {kind})")?;
    }
    Ok(())
}

fn emit_changes(
    out: &mut String,
    changes: &Changes,
    record: &str,
    values: &Values<'_>,
    loc: i64,
    counter: &mut u32,
    replaced: &mut Vec<(String, i32)>,
) -> Result<(), CodegenError> {
    for (i, ty, change) in &changes.fields {
        *counter += 1;
        let id = *counter;
        let field = format!("%fwp{id}");
        writeln!(
            out,
            "  {field} = getelementptr inbounds %{}, ptr {record}, i32 0, i32 {i}",
            changes.name
        )?;
        let value = match change {
            Change::Inside(inner) => {
                need(&inner.name);
                let inside = format!("%fwi{id}");
                writeln!(
                    out,
                    "  {inside} = call ptr @{}(ptr {field}, i32 0, i64 {loc})",
                    symbol("own", &inner.name)
                )?;
                emit_changes(out, inner, &inside, values, loc, counter, replaced)?;
                continue;
            }
            Change::Value(value) => *value,
        };
        let mut text = values.text(value);
        if let Some((elem, len)) = scalar_array_parts(ty) {
            emit_array_copy(out, &field, &text, elem, len)?;
            continue;
        }
        let llvm_ty = llvm_type_complete(ty)?;
        if let Some(actual) = values.llvm_type(value) {
            text = coerce_llvm_store_val(out, &text, &actual, &llvm_ty, counter)?;
        }
        if let Some(kind) = runtime_rc_kind_for_type(ty).filter(|_| llvm_ty == "ptr") {
            let old = format!("%fwo{id}");
            writeln!(out, "  {old} = load ptr, ptr {field}, align 8")?;
            replaced.push((old, kind));
        }
        writeln!(out, "  store {llvm_ty} {text}, ptr {field}, align 8")?;
    }
    Ok(())
}

/// Forgets what an earlier module needed.
pub(in crate::codegen) fn start_module() {
    NEEDED.with(|n| n.borrow_mut().clear());
}

/// The functions that the writes emitted since [`start_module`] call.
pub(in crate::codegen) fn emit_needed_functions(
    module: &IrModule,
    out: &mut String,
) -> Result<(), CodegenError> {
    for name in NEEDED.with(|n| n.take()) {
        let Some(fields) = module.struct_defs.get(&name) else {
            return Err(CodegenError::Unsupported {
                backend: "llvm".into(),
                detail: format!("no layout for record `{name}`"),
            });
        };
        let copy = symbol("copy", &name);
        writeln!(
            out,
            "define internal ptr @{copy}(ptr %record, i64 %loc) noinline {{\n\
             entry:\n  \
             %end = getelementptr %{name}, ptr null, i32 1\n  \
             %bytes = ptrtoint ptr %end to i64\n  \
             call void @iris_set_alloc_site(i64 %loc)\n  \
             %new = call ptr @iris_alloc_bytes(i64 %bytes)\n  \
             call void @iris_register_native_drop(ptr %new, ptr @{})\n  \
             call void @llvm.memcpy.p0.p0.i64(ptr %new, ptr %record, i64 %bytes, i1 false)",
            native_drop_fn_name(&name)
        )?;
        for (i, (_, ty)) in fields.iter().enumerate() {
            let Some(kind) = runtime_rc_kind_for_type(ty) else {
                continue;
            };
            if llvm_type_complete(ty)? != "ptr" {
                continue;
            }
            writeln!(
                out,
                "  %p{i} = getelementptr inbounds %{name}, ptr %new, i32 0, i32 {i}\n  \
                 %f{i} = load ptr, ptr %p{i}, align 8\n  \
                 call void @iris_retain_kind(ptr %f{i}, i32 {kind})"
            )?;
        }
        writeln!(
            out,
            "  call void @iris_retain_kind(ptr %new, i32 13)\n  ret ptr %new\n}}\n"
        )?;
        writeln!(
            out,
            "define internal ptr @{own}(ptr %slot, i32 %shared, i64 %loc) {{\n\
             entry:\n  \
             %record = load ptr, ptr %slot, align 8\n  \
             %alone = call i32 @iris_record_unique(ptr %record, i32 %shared)\n  \
             %is = icmp ne i32 %alone, 0\n  \
             br i1 %is, label %ours, label %others\n\
             ours:\n  ret ptr %record\n\
             others:\n  \
             %new = call ptr @{copy}(ptr %record, i64 %loc)\n  \
             store ptr %new, ptr %slot, align 8\n  \
             call void @iris_release_kind(ptr %record, i32 13)\n  \
             ret ptr %new\n}}\n",
            own = symbol("own", &name)
        )?;
        writeln!(
            out,
            "define internal ptr @{take}(ptr %record, i64 %loc) {{\n\
             entry:\n  \
             %alone = call i32 @iris_record_unique(ptr %record, i32 0)\n  \
             %is = icmp ne i32 %alone, 0\n  \
             br i1 %is, label %ours, label %others\n\
             ours:\n  ret ptr %record\n\
             others:\n  \
             %new = call ptr @{copy}(ptr %record, i64 %loc)\n  \
             call void @iris_release_kind(ptr %record, i32 13)\n  \
             ret ptr %new\n}}\n",
            take = symbol("take", &name)
        )?;
        writeln!(
            out,
            "define internal ptr @{elem}(ptr %list, i64 %index, i64 %loc) {{\n\
             entry:\n  \
             %record = call ptr @iris_list_unique_record(ptr %list, i64 %index)\n  \
             %is = icmp ne ptr %record, null\n  \
             br i1 %is, label %ours, label %others\n\
             ours:\n  ret ptr %record\n\
             others:\n  \
             %box = call ptr @iris_list_get(ptr %list, i64 %index)\n  \
             %old = call ptr @iris_unbox_native_object(ptr %box)\n  \
             %new = call ptr @{copy}(ptr %old, i64 %loc)\n  \
             %newbox = call ptr @iris_box_native_object(ptr %new)\n  \
             call void @iris_list_set(ptr %list, i64 %index, ptr %newbox)\n  \
             call void @iris_release_kind(ptr %new, i32 13)\n  \
             ret ptr %new\n}}\n",
            elem = symbol("own_elem", &name)
        )?;
    }
    Ok(())
}
