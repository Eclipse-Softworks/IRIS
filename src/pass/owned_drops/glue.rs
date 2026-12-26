//! The functions that drop a value of a compound type: its own `drop` first,
//! then what it holds, in the order it was declared.

use std::collections::BTreeSet;

use super::{fields_of, OwnedDrops, Step};
use crate::ir::block::BlockId;
use crate::ir::function::{IrFunction, Param};
use crate::ir::instr::{BinOp, IrInstr};
use crate::ir::module::{IrFunctionBuilder, IrModule};
use crate::ir::types::{DType, IrType};
use crate::ir::value::ValueId;
use crate::lower::mangle_ir_type;

/// Begins the name of every generated drop function.
pub(super) const PREFIX: &str = "__iris_drop";

/// The method of a `DynCall` that drops what is behind a trait object.
pub(crate) const DYN_DROP: &str = "__iris_drop";

/// `{DYN_DROP_FN}{trait}__{type}` drops a value of `type` behind `dyn trait`.
/// Both backends pick it by the object's type; a type without one needs no
/// dropping.
pub(crate) const DYN_DROP_FN: &str = "__iris_drop_dyn__";

/// A drop function to generate.
#[derive(Clone, Debug)]
pub(crate) enum Glue {
    /// Everything: the type's own `drop`, then what it holds.
    Whole(IrType),
    /// Only what it holds.
    Held(IrType),
    /// A value some parts of which may be gone. The function takes, after the
    /// value, whether each path is.
    Parts(IrType, Vec<Vec<Step>>),
    /// The value a map has at a key, if any.
    Entry(IrType),
    /// A value of the type named, behind the trait named.
    Behind(String, String, IrType),
}

impl Glue {
    pub(super) fn name(&self) -> String {
        match self {
            Glue::Whole(ty) => format!("{PREFIX}__{}", mangle_ir_type(ty)),
            Glue::Held(ty) => format!("{PREFIX}_held__{}", mangle_ir_type(ty)),
            Glue::Parts(ty, paths) => {
                let mut name = format!("{PREFIX}_parts__{}_", mangle_ir_type(ty));
                for path in paths {
                    name.push('_');
                    for step in path {
                        match step {
                            Step::Field(i) => name.push_str(&format!("f{i}")),
                            Step::Payload(v, i) => name.push_str(&format!("v{v}p{i}")),
                        }
                    }
                    name.push('w');
                }
                name
            }
            Glue::Entry(ty) => format!("{PREFIX}_entry__{}", mangle_ir_type(ty)),
            Glue::Behind(name, concrete, _) => format!("{DYN_DROP_FN}{name}__{concrete}"),
        }
    }
}

/// The type of part `step` of a `ty`.
pub(super) fn step_type(ty: &IrType, step: Step, module: &IrModule) -> Option<IrType> {
    match (ty, step) {
        (IrType::Struct { .. }, Step::Field(i)) => {
            fields_of(ty, module).get(i).map(|(_, t)| t.clone())
        }
        (IrType::Tuple(ts), Step::Field(i)) => ts.get(i).cloned(),
        (IrType::Option(t), Step::Payload(1, 0)) => Some((**t).clone()),
        (IrType::ResultType(t, _), Step::Payload(0, 0)) => Some((**t).clone()),
        (IrType::ResultType(_, t), Step::Payload(1, 0)) => Some((**t).clone()),
        (IrType::Enum { name, .. }, Step::Payload(v, i)) => {
            module.enum_variant_fields(name)?.get(v)?.get(i).cloned()
        }
        _ => None,
    }
}

pub(super) fn build(glue: &Glue, drops: &OwnedDrops, module: &IrModule) -> IrFunction {
    let bool_ty = IrType::Scalar(DType::Bool);
    let i64_ty = IrType::Scalar(DType::I64);
    let params: Vec<(String, IrType)> = match glue {
        Glue::Whole(ty) | Glue::Held(ty) | Glue::Behind(_, _, ty) => {
            vec![("value".to_string(), ty.clone())]
        }
        Glue::Parts(ty, paths) => std::iter::once(("value".to_string(), ty.clone()))
            .chain((0..paths.len()).map(|i| (format!("gone{i}"), bool_ty.clone())))
            .collect(),
        Glue::Entry(ty) => {
            let key = match ty {
                IrType::Map(key, _) => (**key).clone(),
                other => unreachable!("`{other}` has no entries"),
            };
            vec![("map".to_string(), ty.clone()), ("key".to_string(), key)]
        }
    };
    let mut b = IrFunctionBuilder::new(
        glue.name(),
        params
            .iter()
            .map(|(name, ty)| Param {
                name: name.clone(),
                ty: ty.clone(),
            })
            .collect(),
        i64_ty.clone(),
    );
    let entry = b.create_block(Some("entry"));
    b.set_current_block(entry);
    let args: Vec<ValueId> = params
        .iter()
        .map(|(name, ty)| b.add_block_param(entry, Some(name), ty.clone()))
        .collect();
    let mut w = Writer { drops, module, b };
    match glue {
        Glue::Whole(ty) => {
            if let Some(own) = drops.destructor(ty, module) {
                let ret = drops.returns(&own);
                w.call(own, vec![args[0]], ret);
            }
            w.held(args[0], ty);
        }
        Glue::Held(ty) => w.held(args[0], ty),
        Glue::Behind(_, _, ty) => w.drop(args[0], ty),
        Glue::Parts(ty, paths) => {
            let gone: Vec<(Vec<Step>, ValueId)> = paths
                .iter()
                .cloned()
                .zip(args[1..].iter().copied())
                .collect();
            w.rest(args[0], ty, gone);
        }
        Glue::Entry(ty) => {
            let IrType::Map(_, val) = ty else {
                unreachable!("checked above")
            };
            let (map, key) = (args[0], args[1]);
            let has = w.emit(bool_ty, |result| IrInstr::MapContains { result, map, key });
            w.when(has, |w| {
                let val_ty = (**val).clone();
                let found = w.emit(IrType::Option(val.clone()), |result| IrInstr::MapGet {
                    result,
                    map,
                    key,
                    val_ty,
                });
                let old = w.payload(found, &IrType::Option(val.clone()), 1, 0, val);
                w.drop(old, val);
            });
        }
    }
    let zero = w.int(0);
    w.b.push_instr(IrInstr::Return { values: vec![zero] }, None);
    w.b.build()
}

struct Writer<'a> {
    drops: &'a OwnedDrops,
    module: &'a IrModule,
    b: IrFunctionBuilder,
}

impl Writer<'_> {
    fn emit(&mut self, ty: IrType, make: impl FnOnce(ValueId) -> IrInstr) -> ValueId {
        let v = self.b.fresh_value();
        self.b.push_instr(make(v), Some(ty));
        v
    }

    fn int(&mut self, value: i64) -> ValueId {
        let ty = IrType::Scalar(DType::I64);
        self.emit(ty.clone(), |result| IrInstr::ConstInt { result, value, ty })
    }

    fn bin(&mut self, op: BinOp, lhs: ValueId, rhs: ValueId, ty: DType) -> ValueId {
        let ty = IrType::Scalar(ty);
        self.emit(ty.clone(), |result| IrInstr::BinOp {
            result,
            op,
            lhs,
            rhs,
            ty,
        })
    }

    fn call(&mut self, callee: String, args: Vec<ValueId>, ret: IrType) {
        self.emit(ret.clone(), |result| IrInstr::Call {
            result: Some(result),
            callee,
            args,
            result_ty: Some(ret),
        });
    }

    fn jump(&mut self, target: BlockId, args: Vec<ValueId>) {
        self.b.push_instr(IrInstr::Br { target, args }, None);
    }

    fn branch(&mut self, cond: ValueId, yes: BlockId, no: BlockId) {
        self.b.push_instr(
            IrInstr::CondBr {
                cond,
                then_block: yes,
                then_args: vec![],
                else_block: no,
                else_args: vec![],
            },
            None,
        );
    }

    fn when(&mut self, cond: ValueId, yes: impl FnOnce(&mut Self)) {
        self.either(cond, yes, |_| {});
    }

    fn either(&mut self, cond: ValueId, yes: impl FnOnce(&mut Self), no: impl FnOnce(&mut Self)) {
        let then_block = self.b.create_block(Some("yes"));
        let else_block = self.b.create_block(Some("no"));
        let done = self.b.create_block(Some("done"));
        self.branch(cond, then_block, else_block);
        self.b.set_current_block(then_block);
        yes(self);
        self.jump(done, vec![]);
        self.b.set_current_block(else_block);
        no(self);
        self.jump(done, vec![]);
        self.b.set_current_block(done);
    }

    fn needs(&self, ty: &IrType) -> bool {
        self.drops.needs(ty, self.module)
    }

    /// Drops the whole of `v`.
    fn drop(&mut self, v: ValueId, ty: &IrType) {
        if !self.needs(ty) {
            return;
        }
        let callee = self.drops.drop_function(ty, self.module);
        let ret = self.drops.returns(&callee);
        self.call(callee, vec![v], ret);
    }

    fn field(&mut self, base: ValueId, of: &IrType, i: usize, ty: &IrType) -> ValueId {
        let result_ty = ty.clone();
        let tuple = matches!(of, IrType::Tuple(_));
        self.emit(ty.clone(), |result| {
            if tuple {
                IrInstr::GetElement {
                    result,
                    base,
                    index: i,
                    result_ty,
                }
            } else {
                IrInstr::GetField {
                    result,
                    base,
                    field_index: i,
                    result_ty,
                }
            }
        })
    }

    fn payload(
        &mut self,
        operand: ValueId,
        of: &IrType,
        variant: usize,
        i: usize,
        ty: &IrType,
    ) -> ValueId {
        let result_ty = ty.clone();
        self.emit(ty.clone(), |result| match of {
            IrType::Option(_) => IrInstr::OptionUnwrap {
                result,
                operand,
                result_ty,
            },
            IrType::ResultType(..) if variant == 0 => IrInstr::ResultUnwrap {
                result,
                operand,
                result_ty,
            },
            IrType::ResultType(..) => IrInstr::ResultUnwrapErr {
                result,
                operand,
                result_ty,
            },
            _ => IrInstr::ExtractVariantField {
                result,
                operand,
                variant_idx: variant,
                field_idx: i,
                result_ty,
            },
        })
    }

    /// Whether `v` is the variant numbered `variant`.
    fn is_variant(&mut self, v: ValueId, ty: &IrType, variant: usize) -> ValueId {
        let bool_ty = IrType::Scalar(DType::Bool);
        match ty {
            IrType::Option(_) => {
                self.emit(bool_ty, |result| IrInstr::IsSome { result, operand: v })
            }
            IrType::ResultType(..) => {
                let ok = self.emit(bool_ty.clone(), |result| IrInstr::IsOk {
                    result,
                    operand: v,
                });
                if variant == 0 {
                    ok
                } else {
                    self.emit(bool_ty.clone(), |result| IrInstr::UnaryOp {
                        result,
                        op: crate::ir::instr::ScalarUnaryOp::Not,
                        operand: ok,
                        ty: bool_ty,
                    })
                }
            }
            _ => {
                let tag = self.emit(IrType::Scalar(DType::I64), |result| {
                    IrInstr::GetVariantTag { result, operand: v }
                });
                let want = self.int(variant as i64);
                self.bin(BinOp::CmpEq, tag, want, DType::Bool)
            }
        }
    }

    /// The payload types of each variant of `ty`; none for other types.
    fn variants(&self, ty: &IrType) -> Vec<Vec<IrType>> {
        match ty {
            IrType::Option(t) => vec![vec![], vec![(**t).clone()]],
            IrType::ResultType(ok, err) => vec![vec![(**ok).clone()], vec![(**err).clone()]],
            IrType::Enum { name, .. } => self
                .module
                .enum_variant_fields(name)
                .cloned()
                .unwrap_or_default(),
            _ => vec![],
        }
    }

    fn members(&self, ty: &IrType) -> Vec<IrType> {
        match ty {
            IrType::Struct { .. } => fields_of(ty, self.module)
                .into_iter()
                .map(|(_, t)| t)
                .collect(),
            IrType::Tuple(ts) => ts.clone(),
            _ => vec![],
        }
    }

    /// Drops what `v` holds.
    fn held(&mut self, v: ValueId, ty: &IrType) {
        match ty {
            IrType::Struct { .. } | IrType::Tuple(_) => {
                for (i, t) in self.members(ty).iter().enumerate() {
                    if self.needs(t) {
                        let x = self.field(v, ty, i, t);
                        self.drop(x, t);
                    }
                }
            }
            IrType::Option(_) | IrType::ResultType(..) | IrType::Enum { .. } => {
                for (variant, payload) in self.variants(ty).into_iter().enumerate() {
                    if !payload.iter().any(|t| self.needs(t)) {
                        continue;
                    }
                    let is = self.is_variant(v, ty, variant);
                    self.when(is, |w| {
                        for (i, t) in payload.iter().enumerate() {
                            if w.needs(t) {
                                let x = w.payload(v, ty, variant, i, t);
                                w.drop(x, t);
                            }
                        }
                    });
                }
            }
            IrType::List(elem) | IrType::Array { elem, .. } => self.elements(v, ty, elem),
            IrType::Map(_, val) => {
                let list = IrType::List(val.clone());
                let values =
                    self.emit(list.clone(), |result| IrInstr::MapValues { result, map: v });
                self.elements(values, &list, val);
            }
            IrType::TraitObject { name, .. } => {
                for (concrete, t) in self.drops.droppable_behind(name, self.module) {
                    self.drops.want(Glue::Behind(name.clone(), concrete, t));
                }
                let i64_ty = IrType::Scalar(DType::I64);
                self.emit(i64_ty.clone(), |result| IrInstr::DynCall {
                    result,
                    obj: v,
                    method_name: DYN_DROP.to_string(),
                    args: vec![],
                    result_ty: i64_ty,
                });
            }
            _ => {}
        }
    }

    fn elements(&mut self, of: ValueId, container: &IrType, elem: &IrType) {
        let i64_ty = IrType::Scalar(DType::I64);
        let n = match container {
            IrType::Array { len, .. } => self.int(*len as i64),
            _ => self.emit(i64_ty.clone(), |result| IrInstr::ListLen {
                result,
                list: of,
            }),
        };
        let start = self.int(0);
        let head = self.b.create_block(Some("next"));
        let body = self.b.create_block(Some("item"));
        let done = self.b.create_block(Some("done"));
        let i = self.b.add_block_param(head, Some("i"), i64_ty);
        self.jump(head, vec![start]);
        self.b.set_current_block(head);
        let more = self.bin(BinOp::CmpLt, i, n, DType::Bool);
        self.branch(more, body, done);
        self.b.set_current_block(body);
        let elem_ty = elem.clone();
        let array = matches!(container, IrType::Array { .. });
        let x = self.emit(elem.clone(), |result| {
            if array {
                IrInstr::ArrayLoad {
                    result,
                    array: of,
                    index: i,
                    elem_ty,
                }
            } else {
                IrInstr::ListGet {
                    result,
                    list: of,
                    index: i,
                    elem_ty,
                }
            }
        });
        self.drop(x, elem);
        let one = self.int(1);
        let next = self.bin(BinOp::Add, i, one, DType::I64);
        self.jump(head, vec![next]);
        self.b.set_current_block(done);
    }

    /// Drops what is left of `v`, whose parts at `gone` may have been moved
    /// out: each path comes with whether it was.
    fn rest(&mut self, v: ValueId, ty: &IrType, mut gone: Vec<(Vec<Step>, ValueId)>) {
        if !self.needs(ty) {
            return;
        }
        if gone.is_empty() {
            return self.drop(v, ty);
        }
        if let Some(at) = gone.iter().position(|(path, _)| path.is_empty()) {
            let (_, whole) = gone.remove(at);
            return self.either(whole, |_| {}, |w| w.rest(v, ty, gone));
        }
        let below = |step: Step| -> Vec<(Vec<Step>, ValueId)> {
            gone.iter()
                .filter(|(path, _)| path[0] == step)
                .map(|(path, flag)| (path[1..].to_vec(), *flag))
                .collect()
        };
        let members = self.members(ty);
        if !members.is_empty() {
            for (i, t) in members.iter().enumerate() {
                if self.needs(t) {
                    let x = self.field(v, ty, i, t);
                    self.rest(x, t, below(Step::Field(i)));
                }
            }
            return;
        }
        // A part of a variant was moved out only where the value is that
        // variant, so the others are whole.
        let variants: BTreeSet<usize> = gone
            .iter()
            .filter_map(|(path, _)| match path[0] {
                Step::Payload(variant, _) => Some(variant),
                Step::Field(_) => None,
            })
            .collect();
        let payloads = self.variants(ty);
        let done = self.b.create_block(Some("done"));
        for variant in variants {
            let is = self.is_variant(v, ty, variant);
            let yes = self.b.create_block(Some("yes"));
            let no = self.b.create_block(Some("no"));
            self.branch(is, yes, no);
            self.b.set_current_block(yes);
            for (i, t) in payloads[variant].iter().enumerate() {
                if self.needs(t) {
                    let x = self.payload(v, ty, variant, i, t);
                    self.rest(x, t, below(Step::Payload(variant, i)));
                }
            }
            self.jump(done, vec![]);
            self.b.set_current_block(no);
        }
        self.drop(v, ty);
        self.jump(done, vec![]);
        self.b.set_current_block(done);
    }
}
