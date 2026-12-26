//! Binary serialization / deserialization of `IrModule`.
//!
//! ## Wire format
//!
//! ```text
//! Header: b"IRIS" | version(u8=2) | module_name(str) | definitions | func_count(u32)
//! Definitions: records | copy records | choices | extern functions | traits
//!   | trait implementations | program state | constants | stack records
//! For each function:
//!   name(str) | next_value(u32) | param_count(u32) | [param_name + param_ty]
//!   | return_ty | capture_count(u32) | value_count(u32) | [vid(u32) + ty]
//!   | block_count(u32) | [block]
//! For each block:
//!   id(u32) | name(str, empty = None) | bp_count(u32)
//!   | [bp_vid(u32) + bp_ty + bp_name(str)] | instr_count(u32) | [instr]
//! Each instruction: opcode(u8) + fields (see OPCODES below)
//! ```

use std::collections::HashMap;

use crate::ir::block::{BlockId, IrBlock};
use crate::ir::function::{FunctionId, IrFunction, Param, SpanTable};
use crate::ir::instr::{BinOp, InstrId, IrInstr, ScalarUnaryOp, TensorOp};
use crate::ir::module::{IrExternFn, IrModule};
use crate::ir::types::{DType, Dim, IrType, Shape, TraitMethodSig};
use crate::ir::value::{BlockParam, ValueDef, ValueId};

// ── opcodes ─────────────────────────────────────────────────────────────────
const OP_BINOP: u8 = 0x01;
const OP_UNARY: u8 = 0x02;
const OP_CONST_FLOAT: u8 = 0x03;
const OP_CONST_INT: u8 = 0x04;
const OP_CONST_BOOL: u8 = 0x05;
const OP_CONST_STR: u8 = 0x06;
const OP_TENSOR_OP: u8 = 0x07;
const OP_CAST: u8 = 0x08;
const OP_LOAD: u8 = 0x09;
const OP_STORE: u8 = 0x0A;
const OP_BR: u8 = 0x0B;
const OP_CONDBR: u8 = 0x0C;
const OP_RETURN: u8 = 0x0D;
const OP_CALL: u8 = 0x0E;
const OP_MAKE_STRUCT: u8 = 0x0F;
const OP_GET_FIELD: u8 = 0x10;
const OP_MAKE_VARIANT: u8 = 0x11;
const OP_SWITCH_VARIANT: u8 = 0x12;
const OP_EXTRACT_VARIANT: u8 = 0x13;
const OP_MAKE_TUPLE: u8 = 0x14;
const OP_GET_ELEMENT: u8 = 0x15;
const OP_MAKE_CLOSURE: u8 = 0x16;
const OP_CALL_CLOSURE: u8 = 0x17;
const OP_ALLOC_ARRAY: u8 = 0x18;
const OP_ARRAY_LOAD: u8 = 0x19;
const OP_ARRAY_STORE: u8 = 0x1A;
const OP_MAKE_SOME: u8 = 0x1B;
const OP_MAKE_NONE: u8 = 0x1C;
const OP_IS_SOME: u8 = 0x1D;
const OP_OPTION_UNWRAP: u8 = 0x1E;
const OP_MAKE_OK: u8 = 0x1F;
const OP_MAKE_ERR: u8 = 0x20;
const OP_IS_OK: u8 = 0x21;
const OP_RESULT_UNWRAP: u8 = 0x22;
const OP_RESULT_UNWRAP_ERR: u8 = 0x23;
const OP_CHAN_NEW: u8 = 0x24;
const OP_CHAN_SEND: u8 = 0x25;
const OP_CHAN_RECV: u8 = 0x26;
const OP_SPAWN: u8 = 0x27;
const OP_PAR_FOR: u8 = 0x28;
const OP_ATOMIC_NEW: u8 = 0x29;
const OP_ATOMIC_LOAD: u8 = 0x2A;
const OP_ATOMIC_STORE: u8 = 0x2B;
const OP_ATOMIC_ADD: u8 = 0x2C;
const OP_MUTEX_NEW: u8 = 0x2D;
const OP_MUTEX_LOCK: u8 = 0x2E;
const OP_MUTEX_UNLOCK: u8 = 0x2F;
const OP_BARRIER: u8 = 0x30;
const OP_MAKE_GRAD: u8 = 0x31;
const OP_GRAD_VALUE: u8 = 0x32;
const OP_GRAD_TANGENT: u8 = 0x33;
const OP_SPARSIFY: u8 = 0x34;
const OP_DENSIFY: u8 = 0x35;
/// Appended rather than slotted next to OP_DENSIFY: these values are a
/// serialisation format, so renumbering existing ones would invalidate any
/// previously written IR.
const OP_SPARSE_NNZ: u8 = 0x7E;
const OP_STR_LEN: u8 = 0x36;
const OP_STR_CONCAT: u8 = 0x37;
const OP_PRINT: u8 = 0x38;
const OP_STR_CONTAINS: u8 = 0x39;
const OP_STR_STARTS_WITH: u8 = 0x3A;
const OP_STR_ENDS_WITH: u8 = 0x3B;
const OP_STR_TO_UPPER: u8 = 0x3C;
const OP_STR_TO_LOWER: u8 = 0x3D;
const OP_STR_TRIM: u8 = 0x3E;
const OP_STR_REPEAT: u8 = 0x3F;
const OP_PANIC: u8 = 0x40;
const OP_VALUE_TO_STR: u8 = 0x41;
const OP_READ_LINE: u8 = 0x42;
const OP_READ_I64: u8 = 0x43;
const OP_READ_F64: u8 = 0x44;
const OP_PARSE_I64: u8 = 0x45;
const OP_PARSE_F64: u8 = 0x46;
const OP_STR_INDEX: u8 = 0x47;
const OP_STR_SLICE: u8 = 0x48;
const OP_STR_FIND: u8 = 0x49;
const OP_STR_REPLACE: u8 = 0x4A;
const OP_LIST_NEW: u8 = 0x4B;
const OP_LIST_PUSH: u8 = 0x4C;
const OP_LIST_LEN: u8 = 0x4D;
const OP_LIST_GET: u8 = 0x4E;
const OP_LIST_SET: u8 = 0x4F;
const OP_LIST_POP: u8 = 0x50;
const OP_MAP_NEW: u8 = 0x51;
const OP_MAP_SET: u8 = 0x52;
const OP_MAP_GET: u8 = 0x53;
const OP_MAP_CONTAINS: u8 = 0x54;
const OP_MAP_REMOVE: u8 = 0x55;
const OP_MAP_LEN: u8 = 0x56;
const OP_FILE_READ_ALL: u8 = 0x57;
const OP_FILE_WRITE_ALL: u8 = 0x58;
const OP_FILE_EXISTS: u8 = 0x59;
const OP_FILE_LINES: u8 = 0x5A;
const OP_LIST_CONTAINS: u8 = 0x5B;
const OP_LIST_SORT: u8 = 0x5C;
const OP_MAP_KEYS: u8 = 0x5D;
const OP_MAP_VALUES: u8 = 0x5E;
const OP_LIST_CONCAT: u8 = 0x5F;
const OP_LIST_SLICE: u8 = 0x60;
const OP_PROCESS_EXIT: u8 = 0x61;
const OP_PROCESS_ARGS: u8 = 0x62;
const OP_ENV_VAR: u8 = 0x63;
const OP_GET_VARIANT_TAG: u8 = 0x64;
const OP_STR_EQ: u8 = 0x65;
const OP_CALL_EXTERN: u8 = 0x66;
const OP_RETAIN: u8 = 0x67;
const OP_RELEASE: u8 = 0x68;
// Phase 88: TCP network I/O
const OP_TCP_CONNECT: u8 = 0x69;
const OP_TCP_LISTEN: u8 = 0x6A;
const OP_TCP_ACCEPT: u8 = 0x6B;
const OP_TCP_READ: u8 = 0x6C;
const OP_TCP_WRITE: u8 = 0x6D;
const OP_TCP_CLOSE: u8 = 0x6E;

// Database operations
const OP_DB_OPEN: u8 = 0x6F;
const OP_DB_EXEC: u8 = 0x70;
const OP_DB_QUERY: u8 = 0x71;
const OP_DB_CLOSE: u8 = 0x72;
const OP_DB_EXEC_PARAMS: u8 = 0x73;
const OP_DB_QUERY_PARAMS: u8 = 0x74;
const OP_TASK_GROUP_NEW: u8 = 0x75;
const OP_TASK_GROUP_SPAWN: u8 = 0x76;
const OP_TASK_GROUP_JOIN: u8 = 0x77;
const OP_TASK_GROUP_CANCEL: u8 = 0x78;
// Phase 91: Dynamic dispatch (trait objects)
const OP_MAKE_TRAIT_OBJECT: u8 = 0x79;
const OP_DYN_CALL: u8 = 0x7A;
const OP_RESUME_CONT: u8 = 0x7B;
const OP_PUSH_HANDLER: u8 = 0x7C;
const OP_POP_HANDLER: u8 = 0x7D;
const OP_BORROW: u8 = 0x7F;
const OP_MOVE: u8 = 0x80;
const OP_ENTER_SCOPE: u8 = 0x81;
const OP_EXIT_SCOPE: u8 = 0x82;
const OP_DROP: u8 = 0x83;
const OP_CELL_NEW: u8 = 0x84;
const OP_CELL_LOAD: u8 = 0x85;
const OP_CELL_STORE: u8 = 0x86;
const OP_ENTER_BLOCK: u8 = 0x87;
const OP_EXIT_BLOCK: u8 = 0x88;
const OP_ARRAY_COPY: u8 = 0x89;

const MAGIC: &[u8; 4] = b"IRIS";
const VERSION: u8 = 2;

// ── Writer ───────────────────────────────────────────────────────────────────

/// Written for the number of fields of a record inside its own fields.
const LINK: u32 = u32::MAX;

struct Writer {
    buf: Vec<u8>,
    /// The records whose fields are being written.
    within: Vec<String>,
}

impl Writer {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            within: Vec::new(),
        }
    }
    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn f64(&mut self, v: f64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn bool(&mut self, v: bool) {
        self.u8(if v { 1 } else { 0 });
    }
    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.buf.extend_from_slice(s.as_bytes());
    }
    fn vid(&mut self, v: ValueId) {
        self.u32(v.0);
    }
    fn bid(&mut self, b: BlockId) {
        self.u32(b.0);
    }
    fn vids(&mut self, vs: &[ValueId]) {
        self.u32(vs.len() as u32);
        for v in vs {
            self.vid(*v);
        }
    }
    fn opt_vid(&mut self, v: Option<ValueId>) {
        self.bool(v.is_some());
        if let Some(id) = v {
            self.vid(id);
        }
    }
    fn opt_bid(&mut self, b: Option<BlockId>) {
        self.bool(b.is_some());
        if let Some(id) = b {
            self.bid(id);
        }
    }
    fn opt_ty(&mut self, t: &Option<IrType>) {
        self.bool(t.is_some());
        if let Some(ty) = t {
            self.ty(ty);
        }
    }

    fn dtype(&mut self, d: DType) {
        let tag = match d {
            DType::F32 => 1,
            DType::F64 => 2,
            DType::I32 => 3,
            DType::I64 => 4,
            DType::Bool => 5,
            DType::U8 => 6,
            DType::I8 => 7,
            DType::U32 => 8,
            DType::U64 => 9,
            DType::USize => 10,
        };
        self.u8(tag);
    }

    fn ty(&mut self, t: &IrType) {
        match t {
            // Opaque tape handle: a tag and nothing else to encode.
            IrType::TapeRef => self.u8(0x1A),
            IrType::Scalar(d) => {
                self.u8(0x01);
                self.dtype(*d);
            }
            IrType::Tensor { dtype, shape } => {
                self.u8(0x02);
                self.dtype(*dtype);
                self.u32(shape.0.len() as u32);
                for dim in &shape.0 {
                    match dim {
                        Dim::Literal(n) => {
                            self.u8(1);
                            self.u64(*n);
                        }
                        Dim::Symbolic(s) => {
                            self.u8(2);
                            self.str(s);
                        }
                    }
                }
            }
            IrType::Fn { params, ret } => {
                self.u8(0x03);
                self.u32(params.len() as u32);
                for p in params {
                    self.ty(p);
                }
                self.ty(ret);
            }
            IrType::Infer => {
                self.u8(0x04);
            }
            IrType::Struct { name, fields } => {
                self.u8(0x05);
                self.str(name);
                // A record inside its own fields is written as a link to them.
                if self.within.contains(name) {
                    self.u32(LINK);
                    return;
                }
                self.within.push(name.clone());
                self.u32(fields.len() as u32);
                for (fname, fty) in fields {
                    self.str(fname);
                    self.ty(fty);
                }
                self.within.pop();
            }
            IrType::Enum { name, variants } => {
                self.u8(0x06);
                self.str(name);
                self.u32(variants.len() as u32);
                for v in variants {
                    self.str(v);
                }
            }
            IrType::Tuple(elems) => {
                self.u8(0x07);
                self.u32(elems.len() as u32);
                for e in elems {
                    self.ty(e);
                }
            }
            IrType::Str => {
                self.u8(0x08);
            }
            IrType::Array { elem, len } => {
                self.u8(0x09);
                self.ty(elem);
                self.u32(*len as u32);
            }
            IrType::Option(inner) => {
                self.u8(0x0A);
                self.ty(inner);
            }
            IrType::ResultType(ok, err) => {
                self.u8(0x0B);
                self.ty(ok);
                self.ty(err);
            }
            IrType::Chan(elem) => {
                self.u8(0x0C);
                self.ty(elem);
            }
            IrType::Task(elem) => {
                self.u8(0x17);
                self.ty(elem);
            }
            IrType::Atomic(inner) => {
                self.u8(0x0D);
                self.ty(inner);
            }
            IrType::Mutex(inner) => {
                self.u8(0x0E);
                self.ty(inner);
            }
            IrType::Grad(inner) => {
                self.u8(0x0F);
                self.ty(inner);
            }
            IrType::Sparse(inner) => {
                self.u8(0x10);
                self.ty(inner);
            }
            IrType::List(elem) => {
                self.u8(0x11);
                self.ty(elem);
            }
            IrType::Map(k, v) => {
                self.u8(0x12);
                self.ty(k);
                self.ty(v);
            }
            IrType::TaskGroup => {
                self.u8(0x13);
            }
            IrType::WeakRef(inner) => {
                self.u8(0x14);
                self.ty(inner);
            }
            IrType::TraitObject { name, methods } => {
                self.u8(0x15);
                self.str(name);
                self.u32(methods.len() as u32);
                for m in methods {
                    self.str(&m.name);
                    self.u32(m.params.len() as u32);
                    for p in &m.params {
                        self.ty(p);
                    }
                    self.ty(&m.ret);
                }
            }
            IrType::Slice { elem, is_mut } => {
                self.u8(0x16);
                self.ty(elem);
                self.u8(if *is_mut { 1 } else { 0 });
            }
            IrType::ConstInt(n) => {
                self.u8(0x18);
                self.u64(*n as u64);
            }
            IrType::MutRef(inner) => {
                self.u8(0x19);
                self.ty(inner);
            }
            IrType::TypeParam(_) | IrType::HktApp { .. } => self.u8(0x00),
        }
    }

    fn binop(&mut self, op: BinOp) {
        let tag: u8 = match op {
            BinOp::Add => 1,
            BinOp::Sub => 2,
            BinOp::Mul => 3,
            BinOp::Div => 4,
            BinOp::FloorDiv => 5,
            BinOp::Mod => 6,
            BinOp::Pow => 7,
            BinOp::Min => 8,
            BinOp::Max => 9,
            BinOp::BitAnd => 10,
            BinOp::BitOr => 11,
            BinOp::BitXor => 12,
            BinOp::Shl => 13,
            BinOp::Shr => 14,
            BinOp::CmpEq => 15,
            BinOp::CmpNe => 16,
            BinOp::CmpLt => 17,
            BinOp::CmpLe => 18,
            BinOp::CmpGt => 19,
            BinOp::CmpGe => 20,
            BinOp::WrapAdd => 21,
            BinOp::WrapSub => 22,
            BinOp::WrapMul => 23,
        };
        self.u8(tag);
    }

    fn unaryop(&mut self, op: ScalarUnaryOp) {
        let tag: u8 = match op {
            ScalarUnaryOp::Neg => 1,
            ScalarUnaryOp::Not => 2,
            ScalarUnaryOp::Sqrt => 3,
            ScalarUnaryOp::Abs => 4,
            ScalarUnaryOp::Floor => 5,
            ScalarUnaryOp::Ceil => 6,
            ScalarUnaryOp::BitNot => 7,
            ScalarUnaryOp::Sin => 8,
            ScalarUnaryOp::Cos => 9,
            ScalarUnaryOp::Tan => 10,
            ScalarUnaryOp::Exp => 11,
            ScalarUnaryOp::Log => 12,
            ScalarUnaryOp::Log2 => 13,
            ScalarUnaryOp::Round => 14,
            ScalarUnaryOp::Sign => 15,
        };
        self.u8(tag);
    }

    fn tensor_op(&mut self, op: &TensorOp) {
        match op {
            TensorOp::Einsum { notation } => {
                self.u8(1);
                self.str(notation);
            }
            TensorOp::Unary { op } => {
                self.u8(2);
                self.str(op);
            }
            TensorOp::Reshape => {
                self.u8(3);
            }
            TensorOp::Transpose { axes } => {
                self.u8(4);
                self.u32(axes.len() as u32);
                for a in axes {
                    self.u32(*a as u32);
                }
            }
            TensorOp::Reduce { op, axes, keepdims } => {
                self.u8(5);
                self.str(op);
                self.u32(axes.len() as u32);
                for a in axes {
                    self.u32(*a as u32);
                }
                self.bool(*keepdims);
            }
        }
    }

    fn instr(&mut self, i: &IrInstr) {
        match i {
            IrInstr::BinOp {
                result,
                op,
                lhs,
                rhs,
                ty,
            } => {
                self.u8(OP_BINOP);
                self.vid(*result);
                self.binop(*op);
                self.vid(*lhs);
                self.vid(*rhs);
                self.ty(ty);
            }
            IrInstr::UnaryOp {
                result,
                op,
                operand,
                ty,
            } => {
                self.u8(OP_UNARY);
                self.vid(*result);
                self.unaryop(*op);
                self.vid(*operand);
                self.ty(ty);
            }
            IrInstr::ConstFloat { result, value, ty } => {
                self.u8(OP_CONST_FLOAT);
                self.vid(*result);
                self.f64(*value);
                self.ty(ty);
            }
            IrInstr::ConstInt { result, value, ty } => {
                self.u8(OP_CONST_INT);
                self.vid(*result);
                self.i64(*value);
                self.ty(ty);
            }
            IrInstr::ConstBool { result, value } => {
                self.u8(OP_CONST_BOOL);
                self.vid(*result);
                self.bool(*value);
            }
            IrInstr::ConstStr { result, value } => {
                self.u8(OP_CONST_STR);
                self.vid(*result);
                self.str(value);
            }
            IrInstr::TensorOp {
                result,
                op,
                inputs,
                result_ty,
            } => {
                self.u8(OP_TENSOR_OP);
                self.vid(*result);
                self.tensor_op(op);
                self.vids(inputs);
                self.ty(result_ty);
            }
            IrInstr::Cast {
                result,
                operand,
                from_ty,
                to_ty,
            } => {
                self.u8(OP_CAST);
                self.vid(*result);
                self.vid(*operand);
                self.ty(from_ty);
                self.ty(to_ty);
            }
            IrInstr::Load {
                result,
                tensor,
                indices,
                result_ty,
            } => {
                self.u8(OP_LOAD);
                self.vid(*result);
                self.vid(*tensor);
                self.vids(indices);
                self.ty(result_ty);
            }
            IrInstr::Store {
                tensor,
                indices,
                value,
            } => {
                self.u8(OP_STORE);
                self.vid(*tensor);
                self.vids(indices);
                self.vid(*value);
            }
            IrInstr::Br { target, args } => {
                self.u8(OP_BR);
                self.bid(*target);
                self.vids(args);
            }
            IrInstr::CondBr {
                cond,
                then_block,
                then_args,
                else_block,
                else_args,
            } => {
                self.u8(OP_CONDBR);
                self.vid(*cond);
                self.bid(*then_block);
                self.vids(then_args);
                self.bid(*else_block);
                self.vids(else_args);
            }
            IrInstr::Return { values } => {
                self.u8(OP_RETURN);
                self.vids(values);
            }
            IrInstr::Call {
                result,
                callee,
                args,
                result_ty,
            } => {
                self.u8(OP_CALL);
                self.opt_vid(*result);
                self.str(callee);
                self.vids(args);
                self.opt_ty(result_ty);
            }
            IrInstr::MakeStruct {
                result,
                fields,
                result_ty,
            } => {
                self.u8(OP_MAKE_STRUCT);
                self.vid(*result);
                self.vids(fields);
                self.ty(result_ty);
            }
            IrInstr::GetField {
                result,
                base,
                field_index,
                result_ty,
            } => {
                self.u8(OP_GET_FIELD);
                self.vid(*result);
                self.vid(*base);
                self.u32(*field_index as u32);
                self.ty(result_ty);
            }
            IrInstr::MakeTraitObject {
                result,
                value,
                target_trait,
                concrete_ty,
                result_ty,
            } => {
                self.u8(OP_MAKE_TRAIT_OBJECT);
                self.vid(*result);
                self.vid(*value);
                self.str(target_trait);
                self.str(concrete_ty);
                self.ty(result_ty);
            }
            IrInstr::DynCall {
                result,
                obj,
                method_name,
                args,
                result_ty,
            } => {
                self.u8(OP_DYN_CALL);
                self.vid(*result);
                self.vid(*obj);
                self.str(method_name);
                self.u32(args.len() as u32);
                for a in args {
                    self.vid(*a);
                }
                self.ty(result_ty);
            }
            IrInstr::MakeVariant {
                result,
                variant_idx,
                fields,
                result_ty,
            } => {
                self.u8(OP_MAKE_VARIANT);
                self.vid(*result);
                self.u32(*variant_idx as u32);
                self.vids(fields);
                self.ty(result_ty);
            }
            IrInstr::SwitchVariant {
                scrutinee,
                arms,
                default_block,
            } => {
                self.u8(OP_SWITCH_VARIANT);
                self.vid(*scrutinee);
                self.u32(arms.len() as u32);
                for (idx, bid) in arms {
                    self.u32(*idx as u32);
                    self.bid(*bid);
                }
                self.opt_bid(*default_block);
            }
            IrInstr::ExtractVariantField {
                result,
                operand,
                variant_idx,
                field_idx,
                result_ty,
            } => {
                self.u8(OP_EXTRACT_VARIANT);
                self.vid(*result);
                self.vid(*operand);
                self.u32(*variant_idx as u32);
                self.u32(*field_idx as u32);
                self.ty(result_ty);
            }
            IrInstr::MakeTuple {
                result,
                elements,
                result_ty,
            } => {
                self.u8(OP_MAKE_TUPLE);
                self.vid(*result);
                self.vids(elements);
                self.ty(result_ty);
            }
            IrInstr::GetElement {
                result,
                base,
                index,
                result_ty,
            } => {
                self.u8(OP_GET_ELEMENT);
                self.vid(*result);
                self.vid(*base);
                self.u32(*index as u32);
                self.ty(result_ty);
            }
            IrInstr::MakeClosure {
                result,
                fn_name,
                captures,
                result_ty,
            } => {
                self.u8(OP_MAKE_CLOSURE);
                self.vid(*result);
                self.str(fn_name);
                self.vids(captures);
                self.ty(result_ty);
            }
            IrInstr::CallClosure {
                result,
                closure,
                args,
                result_ty,
                pass_env,
            } => {
                self.u8(OP_CALL_CLOSURE);
                self.opt_vid(*result);
                self.vid(*closure);
                self.vids(args);
                self.ty(result_ty);
                self.bool(*pass_env);
            }
            IrInstr::AllocArray {
                result,
                elem_ty,
                size,
                init,
            } => {
                self.u8(OP_ALLOC_ARRAY);
                self.vid(*result);
                self.ty(elem_ty);
                self.u32(*size as u32);
                self.vids(init);
            }
            IrInstr::ArrayCopy { result, array, ty } => {
                self.u8(OP_ARRAY_COPY);
                self.vid(*result);
                self.vid(*array);
                self.ty(ty);
            }
            IrInstr::ArrayLoad {
                result,
                array,
                index,
                elem_ty,
            } => {
                self.u8(OP_ARRAY_LOAD);
                self.vid(*result);
                self.vid(*array);
                self.vid(*index);
                self.ty(elem_ty);
            }
            IrInstr::ArrayStore {
                array,
                index,
                value,
            } => {
                self.u8(OP_ARRAY_STORE);
                self.vid(*array);
                self.vid(*index);
                self.vid(*value);
            }
            IrInstr::Borrow {
                result,
                place,
                is_mut,
            } => {
                self.u8(OP_BORROW);
                self.vid(*result);
                self.vid(*place);
                self.bool(*is_mut);
            }
            IrInstr::Move { result, place } => {
                self.u8(OP_MOVE);
                self.vid(*result);
                self.vid(*place);
            }
            IrInstr::EnterBlock { scope } => {
                self.u8(OP_ENTER_BLOCK);
                self.u32(scope.0);
            }
            IrInstr::ExitBlock { scope } => {
                self.u8(OP_EXIT_BLOCK);
                self.u32(scope.0);
            }
            IrInstr::EnterScope { scope } => {
                self.u8(OP_ENTER_SCOPE);
                self.u32(scope.0);
            }
            IrInstr::ExitScope { scope } => {
                self.u8(OP_EXIT_SCOPE);
                self.u32(scope.0);
            }
            IrInstr::Drop { value, drop_fn, ty } => {
                self.u8(OP_DROP);
                self.vid(*value);
                self.str(drop_fn);
                self.ty(ty);
            }
            IrInstr::CellNew {
                result,
                init,
                elem_ty,
            } => {
                self.u8(OP_CELL_NEW);
                self.vid(*result);
                self.vid(*init);
                self.ty(elem_ty);
            }
            IrInstr::CellLoad {
                result,
                cell,
                result_ty,
            } => {
                self.u8(OP_CELL_LOAD);
                self.vid(*result);
                self.vid(*cell);
                self.ty(result_ty);
            }
            IrInstr::CellStore { cell, value } => {
                self.u8(OP_CELL_STORE);
                self.vid(*cell);
                self.vid(*value);
            }
            IrInstr::MakeSome {
                result,
                value,
                result_ty,
            } => {
                self.u8(OP_MAKE_SOME);
                self.vid(*result);
                self.vid(*value);
                self.ty(result_ty);
            }
            IrInstr::MakeNone { result, result_ty } => {
                self.u8(OP_MAKE_NONE);
                self.vid(*result);
                self.ty(result_ty);
            }
            IrInstr::IsSome { result, operand } => {
                self.u8(OP_IS_SOME);
                self.vid(*result);
                self.vid(*operand);
            }
            IrInstr::OptionUnwrap {
                result,
                operand,
                result_ty,
            } => {
                self.u8(OP_OPTION_UNWRAP);
                self.vid(*result);
                self.vid(*operand);
                self.ty(result_ty);
            }
            IrInstr::MakeOk {
                result,
                value,
                result_ty,
            } => {
                self.u8(OP_MAKE_OK);
                self.vid(*result);
                self.vid(*value);
                self.ty(result_ty);
            }
            IrInstr::MakeErr {
                result,
                value,
                result_ty,
            } => {
                self.u8(OP_MAKE_ERR);
                self.vid(*result);
                self.vid(*value);
                self.ty(result_ty);
            }
            IrInstr::IsOk { result, operand } => {
                self.u8(OP_IS_OK);
                self.vid(*result);
                self.vid(*operand);
            }
            IrInstr::ResultUnwrap {
                result,
                operand,
                result_ty,
            } => {
                self.u8(OP_RESULT_UNWRAP);
                self.vid(*result);
                self.vid(*operand);
                self.ty(result_ty);
            }
            IrInstr::ResultUnwrapErr {
                result,
                operand,
                result_ty,
            } => {
                self.u8(OP_RESULT_UNWRAP_ERR);
                self.vid(*result);
                self.vid(*operand);
                self.ty(result_ty);
            }
            IrInstr::ChanNew {
                result,
                elem_ty,
                capacity,
            } => {
                self.u8(OP_CHAN_NEW);
                self.vid(*result);
                self.ty(elem_ty);
                self.vid(*capacity);
            }
            IrInstr::ChanSend { chan, value } => {
                self.u8(OP_CHAN_SEND);
                self.vid(*chan);
                self.vid(*value);
            }
            IrInstr::ChanRecv {
                result,
                chan,
                elem_ty,
            } => {
                self.u8(OP_CHAN_RECV);
                self.vid(*result);
                self.vid(*chan);
                self.ty(elem_ty);
            }
            IrInstr::Spawn { body_fn, args } => {
                self.u8(OP_SPAWN);
                self.str(body_fn);
                self.vids(args);
            }
            IrInstr::TaskGroupNew { result } => {
                self.u8(OP_TASK_GROUP_NEW);
                self.vid(*result);
            }
            IrInstr::TaskGroupSpawn {
                group,
                body_fn,
                args,
            } => {
                self.u8(OP_TASK_GROUP_SPAWN);
                self.vid(*group);
                self.str(body_fn);
                self.vids(args);
            }
            IrInstr::TaskGroupJoin { group } => {
                self.u8(OP_TASK_GROUP_JOIN);
                self.vid(*group);
            }
            IrInstr::TaskGroupCancel { group } => {
                self.u8(OP_TASK_GROUP_CANCEL);
                self.vid(*group);
            }
            IrInstr::ParFor {
                var,
                start,
                end,
                inclusive,
                body_fn,
                args,
            } => {
                self.u8(OP_PAR_FOR);
                self.vid(*var);
                self.vid(*start);
                self.vid(*end);
                self.bool(*inclusive);
                self.str(body_fn);
                self.vids(args);
            }
            IrInstr::AtomicNew {
                result,
                value,
                result_ty,
            } => {
                self.u8(OP_ATOMIC_NEW);
                self.vid(*result);
                self.vid(*value);
                self.ty(result_ty);
            }
            IrInstr::AtomicLoad {
                result,
                atomic,
                result_ty,
            } => {
                self.u8(OP_ATOMIC_LOAD);
                self.vid(*result);
                self.vid(*atomic);
                self.ty(result_ty);
            }
            IrInstr::AtomicStore { atomic, value } => {
                self.u8(OP_ATOMIC_STORE);
                self.vid(*atomic);
                self.vid(*value);
            }
            IrInstr::AtomicAdd {
                result,
                atomic,
                value,
                result_ty,
            } => {
                self.u8(OP_ATOMIC_ADD);
                self.vid(*result);
                self.vid(*atomic);
                self.vid(*value);
                self.ty(result_ty);
            }
            IrInstr::MutexNew {
                result,
                value,
                result_ty,
            } => {
                self.u8(OP_MUTEX_NEW);
                self.vid(*result);
                self.vid(*value);
                self.ty(result_ty);
            }
            IrInstr::MutexLock {
                result,
                mutex,
                result_ty,
            } => {
                self.u8(OP_MUTEX_LOCK);
                self.vid(*result);
                self.vid(*mutex);
                self.ty(result_ty);
            }
            IrInstr::MutexUnlock { mutex } => {
                self.u8(OP_MUTEX_UNLOCK);
                self.vid(*mutex);
            }
            IrInstr::Barrier => {
                self.u8(OP_BARRIER);
            }
            IrInstr::MakeGrad {
                result,
                value,
                tangent,
                ty,
            } => {
                self.u8(OP_MAKE_GRAD);
                self.vid(*result);
                self.vid(*value);
                self.vid(*tangent);
                self.ty(ty);
            }
            IrInstr::GradValue {
                result,
                operand,
                ty,
            } => {
                self.u8(OP_GRAD_VALUE);
                self.vid(*result);
                self.vid(*operand);
                self.ty(ty);
            }
            IrInstr::GradTangent {
                result,
                operand,
                ty,
            } => {
                self.u8(OP_GRAD_TANGENT);
                self.vid(*result);
                self.vid(*operand);
                self.ty(ty);
            }
            IrInstr::TapeRecord {
                result,
                value,
                op,
                parents,
            } => {
                self.u8(0xF5);
                self.vid(*result);
                self.vid(*value);
                self.str(op);
                self.u32(parents.len() as u32);
                for p in parents {
                    self.vid(*p);
                }
            }
            IrInstr::Backward { result, loss } => {
                self.u8(0xF6);
                self.vid(*result);
                self.vid(*loss);
            }
            IrInstr::TapeGrad { result, tape_node } => {
                self.u8(0xF7);
                self.vid(*result);
                self.vid(*tape_node);
            }
            IrInstr::Sparsify {
                result,
                operand,
                ty,
            } => {
                self.u8(OP_SPARSIFY);
                self.vid(*result);
                self.vid(*operand);
                self.ty(ty);
            }
            IrInstr::Densify {
                result,
                operand,
                ty,
            } => {
                self.u8(OP_DENSIFY);
                self.vid(*result);
                self.vid(*operand);
                self.ty(ty);
            }
            IrInstr::SparseNnz { result, operand } => {
                self.u8(OP_SPARSE_NNZ);
                self.vid(*result);
                self.vid(*operand);
            }
            IrInstr::StrLen { result, operand } => {
                self.u8(OP_STR_LEN);
                self.vid(*result);
                self.vid(*operand);
            }
            IrInstr::StrConcat { result, lhs, rhs } => {
                self.u8(OP_STR_CONCAT);
                self.vid(*result);
                self.vid(*lhs);
                self.vid(*rhs);
            }
            IrInstr::Print { operand } => {
                self.u8(OP_PRINT);
                self.vid(*operand);
            }
            IrInstr::StrContains {
                result,
                haystack,
                needle,
            } => {
                self.u8(OP_STR_CONTAINS);
                self.vid(*result);
                self.vid(*haystack);
                self.vid(*needle);
            }
            IrInstr::StrStartsWith {
                result,
                haystack,
                prefix,
            } => {
                self.u8(OP_STR_STARTS_WITH);
                self.vid(*result);
                self.vid(*haystack);
                self.vid(*prefix);
            }
            IrInstr::StrEndsWith {
                result,
                haystack,
                suffix,
            } => {
                self.u8(OP_STR_ENDS_WITH);
                self.vid(*result);
                self.vid(*haystack);
                self.vid(*suffix);
            }
            IrInstr::StrToUpper { result, operand } => {
                self.u8(OP_STR_TO_UPPER);
                self.vid(*result);
                self.vid(*operand);
            }
            IrInstr::StrToLower { result, operand } => {
                self.u8(OP_STR_TO_LOWER);
                self.vid(*result);
                self.vid(*operand);
            }
            IrInstr::StrTrim { result, operand } => {
                self.u8(OP_STR_TRIM);
                self.vid(*result);
                self.vid(*operand);
            }
            IrInstr::StrRepeat {
                result,
                operand,
                count,
            } => {
                self.u8(OP_STR_REPEAT);
                self.vid(*result);
                self.vid(*operand);
                self.vid(*count);
            }
            IrInstr::Panic { msg, .. } => {
                self.u8(OP_PANIC);
                self.vid(*msg);
            }
            IrInstr::ValueToStr { result, operand } => {
                self.u8(OP_VALUE_TO_STR);
                self.vid(*result);
                self.vid(*operand);
            }
            IrInstr::ReadLine { result } => {
                self.u8(OP_READ_LINE);
                self.vid(*result);
            }
            IrInstr::ReadI64 { result } => {
                self.u8(OP_READ_I64);
                self.vid(*result);
            }
            IrInstr::ReadF64 { result } => {
                self.u8(OP_READ_F64);
                self.vid(*result);
            }
            IrInstr::ParseI64 { result, operand } => {
                self.u8(OP_PARSE_I64);
                self.vid(*result);
                self.vid(*operand);
            }
            IrInstr::ParseF64 { result, operand } => {
                self.u8(OP_PARSE_F64);
                self.vid(*result);
                self.vid(*operand);
            }
            IrInstr::StrIndex {
                result,
                string,
                index,
            } => {
                self.u8(OP_STR_INDEX);
                self.vid(*result);
                self.vid(*string);
                self.vid(*index);
            }
            IrInstr::StrSlice {
                result,
                string,
                start,
                end,
            } => {
                self.u8(OP_STR_SLICE);
                self.vid(*result);
                self.vid(*string);
                self.vid(*start);
                self.vid(*end);
            }
            IrInstr::StrFind {
                result,
                haystack,
                needle,
            } => {
                self.u8(OP_STR_FIND);
                self.vid(*result);
                self.vid(*haystack);
                self.vid(*needle);
            }
            IrInstr::StrReplace {
                result,
                string,
                from,
                to,
            } => {
                self.u8(OP_STR_REPLACE);
                self.vid(*result);
                self.vid(*string);
                self.vid(*from);
                self.vid(*to);
            }
            IrInstr::ListNew { result, elem_ty } => {
                self.u8(OP_LIST_NEW);
                self.vid(*result);
                self.ty(elem_ty);
            }
            IrInstr::ListPush { list, value } => {
                self.u8(OP_LIST_PUSH);
                self.vid(*list);
                self.vid(*value);
            }
            IrInstr::ListLen { result, list } => {
                self.u8(OP_LIST_LEN);
                self.vid(*result);
                self.vid(*list);
            }
            IrInstr::ListGet {
                result,
                list,
                index,
                elem_ty,
            } => {
                self.u8(OP_LIST_GET);
                self.vid(*result);
                self.vid(*list);
                self.vid(*index);
                self.ty(elem_ty);
            }
            IrInstr::ListSet { list, index, value } => {
                self.u8(OP_LIST_SET);
                self.vid(*list);
                self.vid(*index);
                self.vid(*value);
            }
            IrInstr::ListPop {
                result,
                list,
                elem_ty,
            } => {
                self.u8(OP_LIST_POP);
                self.vid(*result);
                self.vid(*list);
                self.ty(elem_ty);
            }
            IrInstr::MapNew {
                result,
                key_ty,
                val_ty,
            } => {
                self.u8(OP_MAP_NEW);
                self.vid(*result);
                self.ty(key_ty);
                self.ty(val_ty);
            }
            IrInstr::MapSet { map, key, value } => {
                self.u8(OP_MAP_SET);
                self.vid(*map);
                self.vid(*key);
                self.vid(*value);
            }
            IrInstr::MapGet {
                result,
                map,
                key,
                val_ty,
            } => {
                self.u8(OP_MAP_GET);
                self.vid(*result);
                self.vid(*map);
                self.vid(*key);
                self.ty(val_ty);
            }
            IrInstr::MapContains { result, map, key } => {
                self.u8(OP_MAP_CONTAINS);
                self.vid(*result);
                self.vid(*map);
                self.vid(*key);
            }
            IrInstr::MapRemove { map, key } => {
                self.u8(OP_MAP_REMOVE);
                self.vid(*map);
                self.vid(*key);
            }
            IrInstr::MapLen { result, map } => {
                self.u8(OP_MAP_LEN);
                self.vid(*result);
                self.vid(*map);
            }
            IrInstr::FileReadAll { result, path } => {
                self.u8(OP_FILE_READ_ALL);
                self.vid(*result);
                self.vid(*path);
            }
            IrInstr::FileWriteAll {
                result,
                path,
                content,
            } => {
                self.u8(OP_FILE_WRITE_ALL);
                self.vid(*result);
                self.vid(*path);
                self.vid(*content);
            }
            IrInstr::FileExists { result, path } => {
                self.u8(OP_FILE_EXISTS);
                self.vid(*result);
                self.vid(*path);
            }
            IrInstr::FileLines { result, path } => {
                self.u8(OP_FILE_LINES);
                self.vid(*result);
                self.vid(*path);
            }
            // Database
            IrInstr::DbOpen { result, path } => {
                self.u8(OP_DB_OPEN);
                self.vid(*result);
                self.vid(*path);
            }
            IrInstr::DbExec { result, db, sql } => {
                self.u8(OP_DB_EXEC);
                self.vid(*result);
                self.vid(*db);
                self.vid(*sql);
            }
            IrInstr::DbExecParams {
                result,
                db,
                sql,
                params,
            } => {
                self.u8(OP_DB_EXEC_PARAMS);
                self.vid(*result);
                self.vid(*db);
                self.vid(*sql);
                self.vid(*params);
            }
            IrInstr::DbQuery { result, db, sql } => {
                self.u8(OP_DB_QUERY);
                self.vid(*result);
                self.vid(*db);
                self.vid(*sql);
            }
            IrInstr::DbQueryParams {
                result,
                db,
                sql,
                params,
            } => {
                self.u8(OP_DB_QUERY_PARAMS);
                self.vid(*result);
                self.vid(*db);
                self.vid(*sql);
                self.vid(*params);
            }
            IrInstr::DbClose { result, db } => {
                self.u8(OP_DB_CLOSE);
                self.vid(*result);
                self.vid(*db);
            }
            IrInstr::ListContains {
                result,
                list,
                value,
            } => {
                self.u8(OP_LIST_CONTAINS);
                self.vid(*result);
                self.vid(*list);
                self.vid(*value);
            }
            IrInstr::ListSort { list } => {
                self.u8(OP_LIST_SORT);
                self.vid(*list);
            }
            IrInstr::MapKeys { result, map } => {
                self.u8(OP_MAP_KEYS);
                self.vid(*result);
                self.vid(*map);
            }
            IrInstr::MapValues { result, map } => {
                self.u8(OP_MAP_VALUES);
                self.vid(*result);
                self.vid(*map);
            }
            IrInstr::ListConcat { result, lhs, rhs } => {
                self.u8(OP_LIST_CONCAT);
                self.vid(*result);
                self.vid(*lhs);
                self.vid(*rhs);
            }
            IrInstr::ListSlice {
                result,
                list,
                start,
                end,
            } => {
                self.u8(OP_LIST_SLICE);
                self.vid(*result);
                self.vid(*list);
                self.vid(*start);
                self.vid(*end);
            }
            IrInstr::ProcessExit { code } => {
                self.u8(OP_PROCESS_EXIT);
                self.vid(*code);
            }
            IrInstr::ProcessArgs { result } => {
                self.u8(OP_PROCESS_ARGS);
                self.vid(*result);
            }
            IrInstr::EnvVar { result, name } => {
                self.u8(OP_ENV_VAR);
                self.vid(*result);
                self.vid(*name);
            }
            IrInstr::GetVariantTag { result, operand } => {
                self.u8(OP_GET_VARIANT_TAG);
                self.vid(*result);
                self.vid(*operand);
            }
            IrInstr::StrEq { result, lhs, rhs } => {
                self.u8(OP_STR_EQ);
                self.vid(*result);
                self.vid(*lhs);
                self.vid(*rhs);
            }
            IrInstr::CallExtern {
                result,
                name,
                args,
                ret_ty,
            } => {
                self.u8(OP_CALL_EXTERN);
                self.opt_vid(*result);
                self.str(name);
                self.vids(args);
                self.ty(ret_ty);
            }
            IrInstr::Retain { ptr } => {
                self.u8(OP_RETAIN);
                self.vid(*ptr);
            }
            IrInstr::Release { ptr, ty } => {
                self.u8(OP_RELEASE);
                self.vid(*ptr);
                self.ty(ty);
            }
            IrInstr::TcpConnect { result, host, port } => {
                self.u8(OP_TCP_CONNECT);
                self.vid(*result);
                self.vid(*host);
                self.vid(*port);
            }
            IrInstr::TcpListen { result, port } => {
                self.u8(OP_TCP_LISTEN);
                self.vid(*result);
                self.vid(*port);
            }
            IrInstr::TcpAccept { result, listener } => {
                self.u8(OP_TCP_ACCEPT);
                self.vid(*result);
                self.vid(*listener);
            }
            IrInstr::TcpRead { result, conn } => {
                self.u8(OP_TCP_READ);
                self.vid(*result);
                self.vid(*conn);
            }
            IrInstr::TcpWrite { conn, data } => {
                self.u8(OP_TCP_WRITE);
                self.vid(*conn);
                self.vid(*data);
            }
            IrInstr::TcpClose { conn } => {
                self.u8(OP_TCP_CLOSE);
                self.vid(*conn);
            }
            IrInstr::StrSplit {
                result,
                str_val,
                delim,
            } => {
                self.u8(0xF0);
                self.vid(*result);
                self.vid(*str_val);
                self.vid(*delim);
            }
            IrInstr::StrJoin {
                result,
                list_val,
                delim,
            } => {
                self.u8(0xF1);
                self.vid(*result);
                self.vid(*list_val);
                self.vid(*delim);
            }
            IrInstr::NowMs { result } => {
                self.u8(0xF2);
                self.vid(*result);
            }
            IrInstr::SleepMs { result, ms } => {
                self.u8(0xF3);
                self.vid(*result);
                self.vid(*ms);
            }
            IrInstr::BuiltinCall {
                result,
                name,
                args,
                result_ty,
            } => {
                self.u8(0xF4);
                self.vid(*result);
                self.str(name);
                self.u32(args.len() as u32);
                for a in args {
                    self.vid(*a);
                }
                self.ty(result_ty);
            }
            IrInstr::PushHandler { arms } => {
                self.u8(OP_PUSH_HANDLER);
                self.u8(arms.len() as u8);
                for arm in arms {
                    self.str(&arm.effect_name);
                    self.str(&arm.func_name);
                    self.u32(arm.num_args as u32);
                    self.bool(arm.has_resume);
                    self.bool(arm.closure.is_some());
                    if let Some(closure) = arm.closure {
                        self.vid(closure);
                    }
                }
            }
            IrInstr::PopHandler { closures } => {
                self.u8(OP_POP_HANDLER);
                self.u32(closures.len() as u32);
                for closure in closures {
                    self.vid(*closure);
                }
            }
            IrInstr::ResumeCont {
                cont,
                value,
                result,
            } => {
                self.u8(OP_RESUME_CONT);
                self.vid(*cont);
                self.vid(*value);
                self.vid(*result);
            }
        }
    }
}

// ── Definitions ──────────────────────────────────────────────────────────────

/// A map's entries by name, so the same module always gives the same bytes.
fn by_name<V>(map: &HashMap<String, V>) -> Vec<(&String, &V)> {
    let mut entries: Vec<_> = map.iter().collect();
    entries.sort_by_key(|(name, _)| *name);
    entries
}

impl Writer {
    fn tys(&mut self, tys: &[IrType]) {
        self.u32(tys.len() as u32);
        for ty in tys {
            self.ty(ty);
        }
    }

    fn opt_str(&mut self, s: &Option<String>) {
        self.bool(s.is_some());
        if let Some(s) = s {
            self.str(s);
        }
    }

    fn definitions(&mut self, module: &IrModule) {
        self.u32(module.struct_defs.len() as u32);
        for (name, fields) in by_name(&module.struct_defs) {
            self.ty(&IrType::Struct {
                name: name.clone(),
                fields: fields.clone().into(),
            });
        }
        let mut copies: Vec<_> = module.copy_structs.iter().collect();
        copies.sort();
        self.u32(copies.len() as u32);
        for name in copies {
            self.str(name);
        }
        self.u32(module.enum_defs.len() as u32);
        for (name, (variants, payloads)) in by_name(&module.enum_defs) {
            self.str(name);
            self.u32(variants.len() as u32);
            for (i, variant) in variants.iter().enumerate() {
                self.str(variant);
                self.tys(payloads.get(i).map_or(&[], Vec::as_slice));
            }
        }
        self.u32(module.extern_fns.len() as u32);
        for f in &module.extern_fns {
            self.str(&f.name);
            self.tys(&f.param_types);
            self.ty(&f.ret_ty);
            self.opt_str(&f.abi);
            self.opt_str(&f.link_lib);
        }
        self.u32(module.trait_defs.len() as u32);
        for (name, methods) in by_name(&module.trait_defs) {
            self.str(name);
            self.u32(methods.len() as u32);
            for m in methods {
                self.str(&m.name);
                self.tys(&m.params);
                self.ty(&m.ret);
            }
        }
        self.u32(module.trait_impl_methods.len() as u32);
        for (name, methods) in by_name(&module.trait_impl_methods) {
            self.str(name);
            self.u32(methods.len() as u32);
            for (ty, method, function) in methods {
                self.str(ty);
                self.str(method);
                self.str(function);
            }
        }
        self.u32(module.state_vars.len() as u32);
        for (name, ty) in &module.state_vars {
            self.str(name);
            self.ty(ty);
        }
        self.u32(module.const_ints.len() as u32);
        for (name, n) in by_name(&module.const_ints) {
            self.str(name);
            self.i64(*n);
        }
        self.u32(module.stack_struct_values.len() as u32);
        for (name, values) in by_name(&module.stack_struct_values) {
            let mut values: Vec<_> = values.iter().copied().collect();
            values.sort_by_key(|v| v.0);
            self.str(name);
            self.vids(&values);
        }
    }
}

impl Reader<'_> {
    fn tys(&mut self) -> Result<Vec<IrType>, String> {
        let n = self.u32()?;
        (0..n).map(|_| self.ty()).collect()
    }

    fn opt_str(&mut self) -> Result<Option<String>, String> {
        Ok(if self.bool()? {
            Some(self.str()?)
        } else {
            None
        })
    }

    fn definitions(&mut self, module: &mut IrModule) -> Result<(), String> {
        for _ in 0..self.u32()? {
            match self.ty()? {
                IrType::Struct { name, fields } => {
                    module.struct_defs.insert(name, fields.to_vec());
                }
                other => return Err(format!("expected a record definition, got {other}")),
            }
        }
        for _ in 0..self.u32()? {
            module.copy_structs.insert(self.str()?);
        }
        for _ in 0..self.u32()? {
            let name = self.str()?;
            let (mut variants, mut payloads) = (Vec::new(), Vec::new());
            for _ in 0..self.u32()? {
                variants.push(self.str()?);
                payloads.push(self.tys()?);
            }
            module.enum_defs.insert(name, (variants, payloads));
        }
        for _ in 0..self.u32()? {
            module.extern_fns.push(IrExternFn {
                name: self.str()?,
                param_types: self.tys()?,
                ret_ty: self.ty()?,
                abi: self.opt_str()?,
                link_lib: self.opt_str()?,
            });
        }
        for _ in 0..self.u32()? {
            let name = self.str()?;
            let mut methods = Vec::new();
            for _ in 0..self.u32()? {
                methods.push(TraitMethodSig {
                    name: self.str()?,
                    params: self.tys()?,
                    ret: Box::new(self.ty()?),
                });
            }
            module.trait_defs.insert(name, methods);
        }
        for _ in 0..self.u32()? {
            let name = self.str()?;
            let mut methods = Vec::new();
            for _ in 0..self.u32()? {
                methods.push((self.str()?, self.str()?, self.str()?));
            }
            module.trait_impl_methods.insert(name, methods);
        }
        for _ in 0..self.u32()? {
            let var = (self.str()?, self.ty()?);
            module.state_vars.push(var);
        }
        for _ in 0..self.u32()? {
            let (name, n) = (self.str()?, self.i64()?);
            module.const_ints.insert(name, n);
        }
        for _ in 0..self.u32()? {
            let (name, values) = (self.str()?, self.vids()?);
            module
                .stack_struct_values
                .insert(name, values.into_iter().collect());
        }
        Ok(())
    }
}

// ── Reader ───────────────────────────────────────────────────────────────────

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    /// The fields of the records that contain themselves, by record name.
    links: HashMap<String, crate::ir::types::SharedFields>,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            links: HashMap::new(),
        }
    }

    fn u8(&mut self) -> Result<u8, String> {
        if self.pos >= self.data.len() {
            return Err("unexpected end of data".into());
        }
        let v = self.data[self.pos];
        self.pos += 1;
        Ok(v)
    }
    fn u32(&mut self) -> Result<u32, String> {
        if self.pos + 4 > self.data.len() {
            return Err("truncated u32".into());
        }
        let v = u32::from_le_bytes(
            self.data[self.pos..self.pos + 4]
                .try_into()
                .expect("bounds checked above"),
        );
        self.pos += 4;
        Ok(v)
    }
    fn u64(&mut self) -> Result<u64, String> {
        if self.pos + 8 > self.data.len() {
            return Err("truncated u64".into());
        }
        let v = u64::from_le_bytes(
            self.data[self.pos..self.pos + 8]
                .try_into()
                .expect("bounds checked above"),
        );
        self.pos += 8;
        Ok(v)
    }
    fn i64(&mut self) -> Result<i64, String> {
        if self.pos + 8 > self.data.len() {
            return Err("truncated i64".into());
        }
        let v = i64::from_le_bytes(
            self.data[self.pos..self.pos + 8]
                .try_into()
                .expect("bounds checked above"),
        );
        self.pos += 8;
        Ok(v)
    }
    fn f64(&mut self) -> Result<f64, String> {
        if self.pos + 8 > self.data.len() {
            return Err("truncated f64".into());
        }
        let v = f64::from_le_bytes(
            self.data[self.pos..self.pos + 8]
                .try_into()
                .expect("bounds checked above"),
        );
        self.pos += 8;
        Ok(v)
    }
    fn bool(&mut self) -> Result<bool, String> {
        Ok(self.u8()? != 0)
    }
    fn str(&mut self) -> Result<String, String> {
        let len = self.u32()? as usize;
        if self.pos + len > self.data.len() {
            return Err("truncated string".into());
        }
        let s = std::str::from_utf8(&self.data[self.pos..self.pos + len])
            .map_err(|e| e.to_string())?
            .to_owned();
        self.pos += len;
        Ok(s)
    }
    fn vid(&mut self) -> Result<ValueId, String> {
        Ok(ValueId(self.u32()?))
    }
    fn bid(&mut self) -> Result<BlockId, String> {
        Ok(BlockId(self.u32()?))
    }
    fn vids(&mut self) -> Result<Vec<ValueId>, String> {
        let n = self.u32()? as usize;
        (0..n).map(|_| self.vid()).collect()
    }
    fn opt_vid(&mut self) -> Result<Option<ValueId>, String> {
        if self.bool()? {
            Ok(Some(self.vid()?))
        } else {
            Ok(None)
        }
    }
    fn opt_bid(&mut self) -> Result<Option<BlockId>, String> {
        if self.bool()? {
            Ok(Some(self.bid()?))
        } else {
            Ok(None)
        }
    }
    fn opt_ty(&mut self) -> Result<Option<IrType>, String> {
        if self.bool()? {
            Ok(Some(self.ty()?))
        } else {
            Ok(None)
        }
    }

    fn dtype(&mut self) -> Result<DType, String> {
        Ok(match self.u8()? {
            1 => DType::F32,
            2 => DType::F64,
            3 => DType::I32,
            4 => DType::I64,
            5 => DType::Bool,
            6 => DType::U8,
            7 => DType::I8,
            8 => DType::U32,
            9 => DType::U64,
            10 => DType::USize,
            t => return Err(format!("unknown dtype tag {}", t)),
        })
    }

    fn ty(&mut self) -> Result<IrType, String> {
        Ok(match self.u8()? {
            0x01 => IrType::Scalar(self.dtype()?),
            0x02 => {
                let dtype = self.dtype()?;
                let n = self.u32()? as usize;
                let mut dims = Vec::with_capacity(n);
                for _ in 0..n {
                    dims.push(match self.u8()? {
                        1 => Dim::Literal(self.u64()?),
                        2 => Dim::Symbolic(self.str()?),
                        t => return Err(format!("unknown dim tag {}", t)),
                    });
                }
                IrType::Tensor {
                    dtype,
                    shape: Shape(dims),
                }
            }
            0x03 => {
                let n = self.u32()? as usize;
                let params: Result<Vec<_>, _> = (0..n).map(|_| self.ty()).collect();
                let ret = self.ty()?;
                IrType::Fn {
                    params: params?,
                    ret: Box::new(ret),
                }
            }
            0x04 => IrType::Infer,
            0x05 => {
                let name = self.str()?;
                let n = self.u32()?;
                if n == LINK {
                    let link = self.links.entry(name.clone()).or_default().clone();
                    let fields = crate::ir::types::Fields::Shared(link);
                    return Ok(IrType::Struct { name, fields });
                }
                let mut fields = Vec::new();
                for _ in 0..n {
                    fields.push((self.str()?, self.ty()?));
                }
                if let Some(link) = self.links.get(&name) {
                    let _ = link.set(fields.clone());
                }
                let fields = fields.into();
                IrType::Struct { name, fields }
            }
            0x06 => {
                let name = self.str()?;
                let n = self.u32()? as usize;
                let variants: Result<Vec<_>, _> = (0..n).map(|_| self.str()).collect();
                IrType::Enum {
                    name,
                    variants: variants?,
                }
            }
            0x07 => {
                let n = self.u32()? as usize;
                let elems: Result<Vec<_>, _> = (0..n).map(|_| self.ty()).collect();
                IrType::Tuple(elems?)
            }
            0x08 => IrType::Str,
            0x09 => {
                let elem = self.ty()?;
                let len = self.u32()? as usize;
                IrType::Array {
                    elem: Box::new(elem),
                    len,
                }
            }
            0x0A => IrType::Option(Box::new(self.ty()?)),
            0x0B => {
                let ok = self.ty()?;
                let err = self.ty()?;
                IrType::ResultType(Box::new(ok), Box::new(err))
            }
            0x0C => IrType::Chan(Box::new(self.ty()?)),
            0x17 => IrType::Task(Box::new(self.ty()?)),
            0x0D => IrType::Atomic(Box::new(self.ty()?)),
            0x0E => IrType::Mutex(Box::new(self.ty()?)),
            0x0F => IrType::Grad(Box::new(self.ty()?)),
            0x10 => IrType::sparse(self.ty()?),
            0x11 => IrType::List(Box::new(self.ty()?)),
            0x12 => {
                let k = self.ty()?;
                let v = self.ty()?;
                IrType::Map(Box::new(k), Box::new(v))
            }
            0x13 => IrType::TaskGroup,
            0x14 => IrType::WeakRef(Box::new(self.ty()?)),
            0x15 => {
                let name = self.str()?;
                let n = self.u32()? as usize;
                let mut methods = Vec::with_capacity(n);
                for _ in 0..n {
                    let mname = self.str()?;
                    let pn = self.u32()? as usize;
                    let mut params = Vec::with_capacity(pn);
                    for _ in 0..pn {
                        params.push(self.ty()?);
                    }
                    let ret = self.ty()?;
                    methods.push(TraitMethodSig {
                        name: mname,
                        params,
                        ret: Box::new(ret),
                    });
                }
                IrType::TraitObject { name, methods }
            }
            0x16 => {
                let elem = self.ty()?;
                let is_mut = self.u8()? != 0;
                IrType::Slice {
                    elem: Box::new(elem),
                    is_mut,
                }
            }
            0x18 => IrType::ConstInt(self.u64()? as i64),
            0x19 => IrType::MutRef(Box::new(self.ty()?)),
            0x1A => IrType::TapeRef,
            t => return Err(format!("unknown type tag 0x{:02x}", t)),
        })
    }

    fn binop(&mut self) -> Result<BinOp, String> {
        Ok(match self.u8()? {
            1 => BinOp::Add,
            2 => BinOp::Sub,
            3 => BinOp::Mul,
            4 => BinOp::Div,
            5 => BinOp::FloorDiv,
            6 => BinOp::Mod,
            7 => BinOp::Pow,
            8 => BinOp::Min,
            9 => BinOp::Max,
            10 => BinOp::BitAnd,
            11 => BinOp::BitOr,
            12 => BinOp::BitXor,
            13 => BinOp::Shl,
            14 => BinOp::Shr,
            15 => BinOp::CmpEq,
            16 => BinOp::CmpNe,
            17 => BinOp::CmpLt,
            18 => BinOp::CmpLe,
            19 => BinOp::CmpGt,
            20 => BinOp::CmpGe,
            21 => BinOp::WrapAdd,
            22 => BinOp::WrapSub,
            23 => BinOp::WrapMul,
            t => return Err(format!("unknown binop tag {}", t)),
        })
    }

    fn unaryop(&mut self) -> Result<ScalarUnaryOp, String> {
        Ok(match self.u8()? {
            1 => ScalarUnaryOp::Neg,
            2 => ScalarUnaryOp::Not,
            3 => ScalarUnaryOp::Sqrt,
            4 => ScalarUnaryOp::Abs,
            5 => ScalarUnaryOp::Floor,
            6 => ScalarUnaryOp::Ceil,
            7 => ScalarUnaryOp::BitNot,
            8 => ScalarUnaryOp::Sin,
            9 => ScalarUnaryOp::Cos,
            10 => ScalarUnaryOp::Tan,
            11 => ScalarUnaryOp::Exp,
            12 => ScalarUnaryOp::Log,
            13 => ScalarUnaryOp::Log2,
            14 => ScalarUnaryOp::Round,
            15 => ScalarUnaryOp::Sign,
            t => return Err(format!("unknown unaryop tag {}", t)),
        })
    }

    fn tensor_op(&mut self) -> Result<TensorOp, String> {
        Ok(match self.u8()? {
            1 => TensorOp::Einsum {
                notation: self.str()?,
            },
            2 => TensorOp::Unary { op: self.str()? },
            3 => TensorOp::Reshape,
            4 => {
                let n = self.u32()? as usize;
                let axes: Result<Vec<_>, _> =
                    (0..n).map(|_| self.u32().map(|v| v as usize)).collect();
                TensorOp::Transpose { axes: axes? }
            }
            5 => {
                let op = self.str()?;
                let n = self.u32()? as usize;
                let axes: Result<Vec<_>, _> =
                    (0..n).map(|_| self.u32().map(|v| v as usize)).collect();
                let keepdims = self.bool()?;
                TensorOp::Reduce {
                    op,
                    axes: axes?,
                    keepdims,
                }
            }
            t => return Err(format!("unknown tensor_op tag {}", t)),
        })
    }

    fn instr(&mut self) -> Result<IrInstr, String> {
        Ok(match self.u8()? {
            OP_BINOP => {
                let result = self.vid()?;
                let op = self.binop()?;
                let lhs = self.vid()?;
                let rhs = self.vid()?;
                let ty = self.ty()?;
                IrInstr::BinOp {
                    result,
                    op,
                    lhs,
                    rhs,
                    ty,
                }
            }
            OP_UNARY => {
                let result = self.vid()?;
                let op = self.unaryop()?;
                let operand = self.vid()?;
                let ty = self.ty()?;
                IrInstr::UnaryOp {
                    result,
                    op,
                    operand,
                    ty,
                }
            }
            OP_CONST_FLOAT => {
                let result = self.vid()?;
                let value = self.f64()?;
                let ty = self.ty()?;
                IrInstr::ConstFloat { result, value, ty }
            }
            OP_CONST_INT => {
                let result = self.vid()?;
                let value = self.i64()?;
                let ty = self.ty()?;
                IrInstr::ConstInt { result, value, ty }
            }
            OP_CONST_BOOL => {
                let result = self.vid()?;
                let value = self.bool()?;
                IrInstr::ConstBool { result, value }
            }
            OP_CONST_STR => {
                let result = self.vid()?;
                let value = self.str()?;
                IrInstr::ConstStr { result, value }
            }
            OP_TENSOR_OP => {
                let result = self.vid()?;
                let op = self.tensor_op()?;
                let inputs = self.vids()?;
                let result_ty = self.ty()?;
                IrInstr::TensorOp {
                    result,
                    op,
                    inputs,
                    result_ty,
                }
            }
            OP_CAST => {
                let result = self.vid()?;
                let operand = self.vid()?;
                let from_ty = self.ty()?;
                let to_ty = self.ty()?;
                IrInstr::Cast {
                    result,
                    operand,
                    from_ty,
                    to_ty,
                }
            }
            OP_LOAD => {
                let result = self.vid()?;
                let tensor = self.vid()?;
                let indices = self.vids()?;
                let result_ty = self.ty()?;
                IrInstr::Load {
                    result,
                    tensor,
                    indices,
                    result_ty,
                }
            }
            OP_STORE => {
                let tensor = self.vid()?;
                let indices = self.vids()?;
                let value = self.vid()?;
                IrInstr::Store {
                    tensor,
                    indices,
                    value,
                }
            }
            OP_BR => {
                let target = self.bid()?;
                let args = self.vids()?;
                IrInstr::Br { target, args }
            }
            OP_CONDBR => {
                let cond = self.vid()?;
                let then_block = self.bid()?;
                let then_args = self.vids()?;
                let else_block = self.bid()?;
                let else_args = self.vids()?;
                IrInstr::CondBr {
                    cond,
                    then_block,
                    then_args,
                    else_block,
                    else_args,
                }
            }
            OP_RETURN => {
                let values = self.vids()?;
                IrInstr::Return { values }
            }
            OP_CALL => {
                let result = self.opt_vid()?;
                let callee = self.str()?;
                let args = self.vids()?;
                let result_ty = self.opt_ty()?;
                IrInstr::Call {
                    result,
                    callee,
                    args,
                    result_ty,
                }
            }
            OP_MAKE_STRUCT => {
                let result = self.vid()?;
                let fields = self.vids()?;
                let result_ty = self.ty()?;
                IrInstr::MakeStruct {
                    result,
                    fields,
                    result_ty,
                }
            }
            OP_GET_FIELD => {
                let result = self.vid()?;
                let base = self.vid()?;
                let field_index = self.u32()? as usize;
                let result_ty = self.ty()?;
                IrInstr::GetField {
                    result,
                    base,
                    field_index,
                    result_ty,
                }
            }
            OP_MAKE_VARIANT => {
                let result = self.vid()?;
                let variant_idx = self.u32()? as usize;
                let fields = self.vids()?;
                let result_ty = self.ty()?;
                IrInstr::MakeVariant {
                    result,
                    variant_idx,
                    fields,
                    result_ty,
                }
            }
            OP_SWITCH_VARIANT => {
                let scrutinee = self.vid()?;
                let n = self.u32()? as usize;
                let mut arms = Vec::with_capacity(n);
                for _ in 0..n {
                    arms.push((self.u32()? as usize, self.bid()?));
                }
                let default_block = self.opt_bid()?;
                IrInstr::SwitchVariant {
                    scrutinee,
                    arms,
                    default_block,
                }
            }
            OP_EXTRACT_VARIANT => {
                let result = self.vid()?;
                let operand = self.vid()?;
                let variant_idx = self.u32()? as usize;
                let field_idx = self.u32()? as usize;
                let result_ty = self.ty()?;
                IrInstr::ExtractVariantField {
                    result,
                    operand,
                    variant_idx,
                    field_idx,
                    result_ty,
                }
            }
            OP_MAKE_TUPLE => {
                let result = self.vid()?;
                let elements = self.vids()?;
                let result_ty = self.ty()?;
                IrInstr::MakeTuple {
                    result,
                    elements,
                    result_ty,
                }
            }
            OP_GET_ELEMENT => {
                let result = self.vid()?;
                let base = self.vid()?;
                let index = self.u32()? as usize;
                let result_ty = self.ty()?;
                IrInstr::GetElement {
                    result,
                    base,
                    index,
                    result_ty,
                }
            }
            OP_MAKE_CLOSURE => {
                let result = self.vid()?;
                let fn_name = self.str()?;
                let captures = self.vids()?;
                let result_ty = self.ty()?;
                IrInstr::MakeClosure {
                    result,
                    fn_name,
                    captures,
                    result_ty,
                }
            }
            OP_CALL_CLOSURE => {
                let result = self.opt_vid()?;
                let closure = self.vid()?;
                let args = self.vids()?;
                let result_ty = self.ty()?;
                let pass_env = self.bool()?;
                IrInstr::CallClosure {
                    result,
                    closure,
                    args,
                    result_ty,
                    pass_env,
                }
            }
            OP_ALLOC_ARRAY => {
                let result = self.vid()?;
                let elem_ty = self.ty()?;
                let size = self.u32()? as usize;
                let init = self.vids()?;
                IrInstr::AllocArray {
                    result,
                    elem_ty,
                    size,
                    init,
                }
            }
            OP_ARRAY_COPY => {
                let result = self.vid()?;
                let array = self.vid()?;
                let ty = self.ty()?;
                IrInstr::ArrayCopy { result, array, ty }
            }
            OP_ARRAY_LOAD => {
                let result = self.vid()?;
                let array = self.vid()?;
                let index = self.vid()?;
                let elem_ty = self.ty()?;
                IrInstr::ArrayLoad {
                    result,
                    array,
                    index,
                    elem_ty,
                }
            }
            OP_ARRAY_STORE => {
                let array = self.vid()?;
                let index = self.vid()?;
                let value = self.vid()?;
                IrInstr::ArrayStore {
                    array,
                    index,
                    value,
                }
            }
            OP_BORROW => {
                let result = self.vid()?;
                let place = self.vid()?;
                let is_mut = self.bool()?;
                IrInstr::Borrow {
                    result,
                    place,
                    is_mut,
                }
            }
            OP_MOVE => {
                let result = self.vid()?;
                let place = self.vid()?;
                IrInstr::Move { result, place }
            }
            OP_ENTER_BLOCK => {
                let scope = crate::ir::function::ScopeId(self.u32()?);
                IrInstr::EnterBlock { scope }
            }
            OP_EXIT_BLOCK => {
                let scope = crate::ir::function::ScopeId(self.u32()?);
                IrInstr::ExitBlock { scope }
            }
            OP_ENTER_SCOPE => {
                let scope = crate::ir::function::ScopeId(self.u32()?);
                IrInstr::EnterScope { scope }
            }
            OP_EXIT_SCOPE => {
                let scope = crate::ir::function::ScopeId(self.u32()?);
                IrInstr::ExitScope { scope }
            }
            OP_DROP => {
                let value = self.vid()?;
                let drop_fn = self.str()?;
                let ty = self.ty()?;
                IrInstr::Drop { value, drop_fn, ty }
            }
            OP_CELL_NEW => {
                let result = self.vid()?;
                let init = self.vid()?;
                let elem_ty = self.ty()?;
                IrInstr::CellNew {
                    result,
                    init,
                    elem_ty,
                }
            }
            OP_CELL_LOAD => {
                let result = self.vid()?;
                let cell = self.vid()?;
                let result_ty = self.ty()?;
                IrInstr::CellLoad {
                    result,
                    cell,
                    result_ty,
                }
            }
            OP_CELL_STORE => {
                let cell = self.vid()?;
                let value = self.vid()?;
                IrInstr::CellStore { cell, value }
            }
            OP_MAKE_SOME => {
                let result = self.vid()?;
                let value = self.vid()?;
                let result_ty = self.ty()?;
                IrInstr::MakeSome {
                    result,
                    value,
                    result_ty,
                }
            }
            OP_MAKE_NONE => {
                let result = self.vid()?;
                let result_ty = self.ty()?;
                IrInstr::MakeNone { result, result_ty }
            }
            OP_IS_SOME => {
                let result = self.vid()?;
                let operand = self.vid()?;
                IrInstr::IsSome { result, operand }
            }
            OP_OPTION_UNWRAP => {
                let result = self.vid()?;
                let operand = self.vid()?;
                let result_ty = self.ty()?;
                IrInstr::OptionUnwrap {
                    result,
                    operand,
                    result_ty,
                }
            }
            OP_MAKE_OK => {
                let result = self.vid()?;
                let value = self.vid()?;
                let result_ty = self.ty()?;
                IrInstr::MakeOk {
                    result,
                    value,
                    result_ty,
                }
            }
            OP_MAKE_ERR => {
                let result = self.vid()?;
                let value = self.vid()?;
                let result_ty = self.ty()?;
                IrInstr::MakeErr {
                    result,
                    value,
                    result_ty,
                }
            }
            OP_IS_OK => {
                let result = self.vid()?;
                let operand = self.vid()?;
                IrInstr::IsOk { result, operand }
            }
            OP_RESULT_UNWRAP => {
                let result = self.vid()?;
                let operand = self.vid()?;
                let result_ty = self.ty()?;
                IrInstr::ResultUnwrap {
                    result,
                    operand,
                    result_ty,
                }
            }
            OP_RESULT_UNWRAP_ERR => {
                let result = self.vid()?;
                let operand = self.vid()?;
                let result_ty = self.ty()?;
                IrInstr::ResultUnwrapErr {
                    result,
                    operand,
                    result_ty,
                }
            }
            OP_CHAN_NEW => {
                let result = self.vid()?;
                let elem_ty = self.ty()?;
                let capacity = self.vid()?;
                IrInstr::ChanNew {
                    result,
                    elem_ty,
                    capacity,
                }
            }
            OP_CHAN_SEND => {
                let chan = self.vid()?;
                let value = self.vid()?;
                IrInstr::ChanSend { chan, value }
            }
            OP_CHAN_RECV => {
                let result = self.vid()?;
                let chan = self.vid()?;
                let elem_ty = self.ty()?;
                IrInstr::ChanRecv {
                    result,
                    chan,
                    elem_ty,
                }
            }
            OP_SPAWN => {
                let body_fn = self.str()?;
                let args = self.vids()?;
                IrInstr::Spawn { body_fn, args }
            }
            OP_TASK_GROUP_NEW => {
                let result = self.vid()?;
                IrInstr::TaskGroupNew { result }
            }
            OP_TASK_GROUP_SPAWN => {
                let group = self.vid()?;
                let body_fn = self.str()?;
                let args = self.vids()?;
                IrInstr::TaskGroupSpawn {
                    group,
                    body_fn,
                    args,
                }
            }
            OP_TASK_GROUP_JOIN => {
                let group = self.vid()?;
                IrInstr::TaskGroupJoin { group }
            }
            OP_TASK_GROUP_CANCEL => {
                let group = self.vid()?;
                IrInstr::TaskGroupCancel { group }
            }
            OP_MAKE_TRAIT_OBJECT => {
                let result = self.vid()?;
                let value = self.vid()?;
                let target_trait = self.str()?;
                let concrete_ty = self.str()?;
                let result_ty = self.ty()?;
                IrInstr::MakeTraitObject {
                    result,
                    value,
                    target_trait,
                    concrete_ty,
                    result_ty,
                }
            }
            OP_DYN_CALL => {
                let result = self.vid()?;
                let obj = self.vid()?;
                let method_name = self.str()?;
                let n = self.u32()? as usize;
                let mut args = Vec::with_capacity(n);
                for _ in 0..n {
                    args.push(self.vid()?);
                }
                let result_ty = self.ty()?;
                IrInstr::DynCall {
                    result,
                    obj,
                    method_name,
                    args,
                    result_ty,
                }
            }
            OP_RESUME_CONT => {
                let cont = self.vid()?;
                let value = self.vid()?;
                let result = self.vid()?;
                IrInstr::ResumeCont {
                    cont,
                    value,
                    result,
                }
            }
            OP_PUSH_HANDLER => {
                let narms = self.u8()? as usize;
                let mut arms = Vec::with_capacity(narms);
                for _ in 0..narms {
                    let effect_name = self.str()?;
                    let func_name = self.str()?;
                    let num_args = self.u32()? as usize;
                    let has_resume = self.bool()?;
                    let closure = if self.bool()? {
                        Some(self.vid()?)
                    } else {
                        None
                    };
                    arms.push(crate::ir::instr::HandlerArm {
                        effect_name,
                        func_name,
                        num_args,
                        has_resume,
                        closure,
                    });
                }
                IrInstr::PushHandler { arms }
            }
            OP_POP_HANDLER => {
                let count = self.u32()?;
                let closures = (0..count).map(|_| self.vid()).collect::<Result<_, _>>()?;
                IrInstr::PopHandler { closures }
            }
            OP_PAR_FOR => {
                let var = self.vid()?;
                let start = self.vid()?;
                let end = self.vid()?;
                let inclusive = self.bool()?;
                let body_fn = self.str()?;
                let args = self.vids()?;
                IrInstr::ParFor {
                    var,
                    start,
                    end,
                    inclusive,
                    body_fn,
                    args,
                }
            }
            OP_ATOMIC_NEW => {
                let result = self.vid()?;
                let value = self.vid()?;
                let result_ty = self.ty()?;
                IrInstr::AtomicNew {
                    result,
                    value,
                    result_ty,
                }
            }
            OP_ATOMIC_LOAD => {
                let result = self.vid()?;
                let atomic = self.vid()?;
                let result_ty = self.ty()?;
                IrInstr::AtomicLoad {
                    result,
                    atomic,
                    result_ty,
                }
            }
            OP_ATOMIC_STORE => {
                let atomic = self.vid()?;
                let value = self.vid()?;
                IrInstr::AtomicStore { atomic, value }
            }
            OP_ATOMIC_ADD => {
                let result = self.vid()?;
                let atomic = self.vid()?;
                let value = self.vid()?;
                let result_ty = self.ty()?;
                IrInstr::AtomicAdd {
                    result,
                    atomic,
                    value,
                    result_ty,
                }
            }
            OP_MUTEX_NEW => {
                let result = self.vid()?;
                let value = self.vid()?;
                let result_ty = self.ty()?;
                IrInstr::MutexNew {
                    result,
                    value,
                    result_ty,
                }
            }
            OP_MUTEX_LOCK => {
                let result = self.vid()?;
                let mutex = self.vid()?;
                let result_ty = self.ty()?;
                IrInstr::MutexLock {
                    result,
                    mutex,
                    result_ty,
                }
            }
            OP_MUTEX_UNLOCK => {
                let mutex = self.vid()?;
                IrInstr::MutexUnlock { mutex }
            }
            OP_BARRIER => IrInstr::Barrier,
            OP_MAKE_GRAD => {
                let result = self.vid()?;
                let value = self.vid()?;
                let tangent = self.vid()?;
                let ty = self.ty()?;
                IrInstr::MakeGrad {
                    result,
                    value,
                    tangent,
                    ty,
                }
            }
            OP_GRAD_VALUE => {
                let result = self.vid()?;
                let operand = self.vid()?;
                let ty = self.ty()?;
                IrInstr::GradValue {
                    result,
                    operand,
                    ty,
                }
            }
            OP_GRAD_TANGENT => {
                let result = self.vid()?;
                let operand = self.vid()?;
                let ty = self.ty()?;
                IrInstr::GradTangent {
                    result,
                    operand,
                    ty,
                }
            }
            OP_SPARSIFY => {
                let result = self.vid()?;
                let operand = self.vid()?;
                let ty = self.ty()?;
                IrInstr::Sparsify {
                    result,
                    operand,
                    ty,
                }
            }
            OP_DENSIFY => {
                let result = self.vid()?;
                let operand = self.vid()?;
                let ty = self.ty()?;
                IrInstr::Densify {
                    result,
                    operand,
                    ty,
                }
            }
            OP_SPARSE_NNZ => {
                let result = self.vid()?;
                let operand = self.vid()?;
                IrInstr::SparseNnz { result, operand }
            }
            OP_STR_LEN => {
                let result = self.vid()?;
                let operand = self.vid()?;
                IrInstr::StrLen { result, operand }
            }
            OP_STR_CONCAT => {
                let result = self.vid()?;
                let lhs = self.vid()?;
                let rhs = self.vid()?;
                IrInstr::StrConcat { result, lhs, rhs }
            }
            OP_PRINT => {
                let operand = self.vid()?;
                IrInstr::Print { operand }
            }
            OP_STR_CONTAINS => {
                let result = self.vid()?;
                let haystack = self.vid()?;
                let needle = self.vid()?;
                IrInstr::StrContains {
                    result,
                    haystack,
                    needle,
                }
            }
            OP_STR_STARTS_WITH => {
                let result = self.vid()?;
                let haystack = self.vid()?;
                let prefix = self.vid()?;
                IrInstr::StrStartsWith {
                    result,
                    haystack,
                    prefix,
                }
            }
            OP_STR_ENDS_WITH => {
                let result = self.vid()?;
                let haystack = self.vid()?;
                let suffix = self.vid()?;
                IrInstr::StrEndsWith {
                    result,
                    haystack,
                    suffix,
                }
            }
            OP_STR_TO_UPPER => {
                let result = self.vid()?;
                let operand = self.vid()?;
                IrInstr::StrToUpper { result, operand }
            }
            OP_STR_TO_LOWER => {
                let result = self.vid()?;
                let operand = self.vid()?;
                IrInstr::StrToLower { result, operand }
            }
            OP_STR_TRIM => {
                let result = self.vid()?;
                let operand = self.vid()?;
                IrInstr::StrTrim { result, operand }
            }
            OP_STR_REPEAT => {
                let result = self.vid()?;
                let operand = self.vid()?;
                let count = self.vid()?;
                IrInstr::StrRepeat {
                    result,
                    operand,
                    count,
                }
            }
            OP_PANIC => {
                let msg = self.vid()?;
                // The serial format carries no source position; a deserialised
                // panic falls back to the span table.
                IrInstr::Panic {
                    msg,
                    span_byte: None,
                }
            }
            OP_VALUE_TO_STR => {
                let result = self.vid()?;
                let operand = self.vid()?;
                IrInstr::ValueToStr { result, operand }
            }
            OP_READ_LINE => {
                let result = self.vid()?;
                IrInstr::ReadLine { result }
            }
            OP_READ_I64 => {
                let result = self.vid()?;
                IrInstr::ReadI64 { result }
            }
            OP_READ_F64 => {
                let result = self.vid()?;
                IrInstr::ReadF64 { result }
            }
            OP_PARSE_I64 => {
                let result = self.vid()?;
                let operand = self.vid()?;
                IrInstr::ParseI64 { result, operand }
            }
            OP_PARSE_F64 => {
                let result = self.vid()?;
                let operand = self.vid()?;
                IrInstr::ParseF64 { result, operand }
            }
            OP_STR_INDEX => {
                let result = self.vid()?;
                let string = self.vid()?;
                let index = self.vid()?;
                IrInstr::StrIndex {
                    result,
                    string,
                    index,
                }
            }
            OP_STR_SLICE => {
                let result = self.vid()?;
                let string = self.vid()?;
                let start = self.vid()?;
                let end = self.vid()?;
                IrInstr::StrSlice {
                    result,
                    string,
                    start,
                    end,
                }
            }
            OP_STR_FIND => {
                let result = self.vid()?;
                let haystack = self.vid()?;
                let needle = self.vid()?;
                IrInstr::StrFind {
                    result,
                    haystack,
                    needle,
                }
            }
            OP_STR_REPLACE => {
                let result = self.vid()?;
                let string = self.vid()?;
                let from = self.vid()?;
                let to = self.vid()?;
                IrInstr::StrReplace {
                    result,
                    string,
                    from,
                    to,
                }
            }
            OP_LIST_NEW => {
                let result = self.vid()?;
                let elem_ty = self.ty()?;
                IrInstr::ListNew { result, elem_ty }
            }
            OP_LIST_PUSH => {
                let list = self.vid()?;
                let value = self.vid()?;
                IrInstr::ListPush { list, value }
            }
            OP_LIST_LEN => {
                let result = self.vid()?;
                let list = self.vid()?;
                IrInstr::ListLen { result, list }
            }
            OP_LIST_GET => {
                let result = self.vid()?;
                let list = self.vid()?;
                let index = self.vid()?;
                let elem_ty = self.ty()?;
                IrInstr::ListGet {
                    result,
                    list,
                    index,
                    elem_ty,
                }
            }
            OP_LIST_SET => {
                let list = self.vid()?;
                let index = self.vid()?;
                let value = self.vid()?;
                IrInstr::ListSet { list, index, value }
            }
            OP_LIST_POP => {
                let result = self.vid()?;
                let list = self.vid()?;
                let elem_ty = self.ty()?;
                IrInstr::ListPop {
                    result,
                    list,
                    elem_ty,
                }
            }
            OP_MAP_NEW => {
                let result = self.vid()?;
                let key_ty = self.ty()?;
                let val_ty = self.ty()?;
                IrInstr::MapNew {
                    result,
                    key_ty,
                    val_ty,
                }
            }
            OP_MAP_SET => {
                let map = self.vid()?;
                let key = self.vid()?;
                let value = self.vid()?;
                IrInstr::MapSet { map, key, value }
            }
            OP_MAP_GET => {
                let result = self.vid()?;
                let map = self.vid()?;
                let key = self.vid()?;
                let val_ty = self.ty()?;
                IrInstr::MapGet {
                    result,
                    map,
                    key,
                    val_ty,
                }
            }
            OP_MAP_CONTAINS => {
                let result = self.vid()?;
                let map = self.vid()?;
                let key = self.vid()?;
                IrInstr::MapContains { result, map, key }
            }
            OP_MAP_REMOVE => {
                let map = self.vid()?;
                let key = self.vid()?;
                IrInstr::MapRemove { map, key }
            }
            OP_MAP_LEN => {
                let result = self.vid()?;
                let map = self.vid()?;
                IrInstr::MapLen { result, map }
            }
            OP_FILE_READ_ALL => {
                let result = self.vid()?;
                let path = self.vid()?;
                IrInstr::FileReadAll { result, path }
            }
            OP_FILE_WRITE_ALL => {
                let result = self.vid()?;
                let path = self.vid()?;
                let content = self.vid()?;
                IrInstr::FileWriteAll {
                    result,
                    path,
                    content,
                }
            }
            OP_FILE_EXISTS => {
                let result = self.vid()?;
                let path = self.vid()?;
                IrInstr::FileExists { result, path }
            }
            OP_FILE_LINES => {
                let result = self.vid()?;
                let path = self.vid()?;
                IrInstr::FileLines { result, path }
            }
            // Database
            OP_DB_OPEN => {
                let result = self.vid()?;
                let path = self.vid()?;
                IrInstr::DbOpen { result, path }
            }
            OP_DB_EXEC => {
                let result = self.vid()?;
                let db = self.vid()?;
                let sql = self.vid()?;
                IrInstr::DbExec { result, db, sql }
            }
            OP_DB_EXEC_PARAMS => {
                let result = self.vid()?;
                let db = self.vid()?;
                let sql = self.vid()?;
                let params = self.vid()?;
                IrInstr::DbExecParams {
                    result,
                    db,
                    sql,
                    params,
                }
            }
            OP_DB_QUERY => {
                let result = self.vid()?;
                let db = self.vid()?;
                let sql = self.vid()?;
                IrInstr::DbQuery { result, db, sql }
            }
            OP_DB_QUERY_PARAMS => {
                let result = self.vid()?;
                let db = self.vid()?;
                let sql = self.vid()?;
                let params = self.vid()?;
                IrInstr::DbQueryParams {
                    result,
                    db,
                    sql,
                    params,
                }
            }
            OP_DB_CLOSE => {
                let result = self.vid()?;
                let db = self.vid()?;
                IrInstr::DbClose { result, db }
            }
            OP_LIST_CONTAINS => {
                let result = self.vid()?;
                let list = self.vid()?;
                let value = self.vid()?;
                IrInstr::ListContains {
                    result,
                    list,
                    value,
                }
            }
            OP_LIST_SORT => {
                let list = self.vid()?;
                IrInstr::ListSort { list }
            }
            OP_MAP_KEYS => {
                let result = self.vid()?;
                let map = self.vid()?;
                IrInstr::MapKeys { result, map }
            }
            OP_MAP_VALUES => {
                let result = self.vid()?;
                let map = self.vid()?;
                IrInstr::MapValues { result, map }
            }
            OP_LIST_CONCAT => {
                let result = self.vid()?;
                let lhs = self.vid()?;
                let rhs = self.vid()?;
                IrInstr::ListConcat { result, lhs, rhs }
            }
            OP_LIST_SLICE => {
                let result = self.vid()?;
                let list = self.vid()?;
                let start = self.vid()?;
                let end = self.vid()?;
                IrInstr::ListSlice {
                    result,
                    list,
                    start,
                    end,
                }
            }
            OP_PROCESS_EXIT => {
                let code = self.vid()?;
                IrInstr::ProcessExit { code }
            }
            OP_PROCESS_ARGS => {
                let result = self.vid()?;
                IrInstr::ProcessArgs { result }
            }
            OP_ENV_VAR => {
                let result = self.vid()?;
                let name = self.vid()?;
                IrInstr::EnvVar { result, name }
            }
            OP_GET_VARIANT_TAG => {
                let result = self.vid()?;
                let operand = self.vid()?;
                IrInstr::GetVariantTag { result, operand }
            }
            OP_STR_EQ => {
                let result = self.vid()?;
                let lhs = self.vid()?;
                let rhs = self.vid()?;
                IrInstr::StrEq { result, lhs, rhs }
            }
            OP_CALL_EXTERN => {
                let result = self.opt_vid()?;
                let name = self.str()?;
                let args = self.vids()?;
                let ret_ty = self.ty()?;
                IrInstr::CallExtern {
                    result,
                    name,
                    args,
                    ret_ty,
                }
            }
            OP_RETAIN => {
                let ptr = self.vid()?;
                IrInstr::Retain { ptr }
            }
            OP_RELEASE => {
                let ptr = self.vid()?;
                let ty = self.ty()?;
                IrInstr::Release { ptr, ty }
            }
            OP_TCP_CONNECT => {
                let result = self.vid()?;
                let host = self.vid()?;
                let port = self.vid()?;
                IrInstr::TcpConnect { result, host, port }
            }
            OP_TCP_LISTEN => {
                let result = self.vid()?;
                let port = self.vid()?;
                IrInstr::TcpListen { result, port }
            }
            OP_TCP_ACCEPT => {
                let result = self.vid()?;
                let listener = self.vid()?;
                IrInstr::TcpAccept { result, listener }
            }
            OP_TCP_READ => {
                let result = self.vid()?;
                let conn = self.vid()?;
                IrInstr::TcpRead { result, conn }
            }
            OP_TCP_WRITE => {
                let conn = self.vid()?;
                let data = self.vid()?;
                IrInstr::TcpWrite { conn, data }
            }
            OP_TCP_CLOSE => {
                let conn = self.vid()?;
                IrInstr::TcpClose { conn }
            }
            0xF0 => {
                let result = self.vid()?;
                let str_val = self.vid()?;
                let delim = self.vid()?;
                IrInstr::StrSplit {
                    result,
                    str_val,
                    delim,
                }
            }
            0xF1 => {
                let result = self.vid()?;
                let list_val = self.vid()?;
                let delim = self.vid()?;
                IrInstr::StrJoin {
                    result,
                    list_val,
                    delim,
                }
            }
            0xF2 => {
                let result = self.vid()?;
                IrInstr::NowMs { result }
            }
            0xF3 => {
                let result = self.vid()?;
                let ms = self.vid()?;
                IrInstr::SleepMs { result, ms }
            }
            0xF4 => {
                let result = self.vid()?;
                let name = self.str()?;
                let argc = self.u32()? as usize;
                let mut args = Vec::with_capacity(argc);
                for _ in 0..argc {
                    args.push(self.vid()?);
                }
                let result_ty = self.ty()?;
                IrInstr::BuiltinCall {
                    result,
                    name,
                    args,
                    result_ty,
                }
            }
            0xF5 => {
                let result = self.vid()?;
                let value = self.vid()?;
                let op = self.str()?;
                let count = self.u32()? as usize;
                let mut parents = Vec::with_capacity(count);
                for _ in 0..count {
                    parents.push(self.vid()?);
                }
                IrInstr::TapeRecord {
                    result,
                    value,
                    op,
                    parents,
                }
            }
            0xF6 => {
                let result = self.vid()?;
                let loss = self.vid()?;
                IrInstr::Backward { result, loss }
            }
            0xF7 => {
                let result = self.vid()?;
                let tape_node = self.vid()?;
                IrInstr::TapeGrad { result, tape_node }
            }
            t => return Err(format!("unknown opcode 0x{:02x}", t)),
        })
    }
}

// ── Public API ───────────────────────────────────────────────────────────────

/// Serializes an `IrModule` to a compact binary representation.
///
/// The output starts with the magic bytes `IRIS` followed by a version byte.
/// Modules with the same logical content will always produce the same bytes
/// (deterministic output).
pub fn serialize_module(module: &IrModule) -> Vec<u8> {
    let mut w = Writer::new();
    w.buf.extend_from_slice(MAGIC);
    w.u8(VERSION);
    w.str(&module.name);
    w.definitions(module);
    w.u32(module.functions.len() as u32);
    for func in &module.functions {
        w.str(&func.name);
        w.u32(func.next_value);
        w.u32(func.params.len() as u32);
        for p in &func.params {
            w.str(&p.name);
            w.ty(&p.ty);
        }
        w.ty(&func.return_ty);
        w.u32(func.capture_count as u32);
        let mut value_types: Vec<_> = func.value_types.iter().collect();
        value_types.sort_by_key(|(v, _)| v.0);
        w.u32(value_types.len() as u32);
        for (v, ty) in value_types {
            w.vid(*v);
            w.ty(ty);
        }
        w.u32(func.blocks.len() as u32);
        for block in &func.blocks {
            w.u32(block.id.0);
            w.str(block.name.as_deref().unwrap_or(""));
            w.u32(block.params.len() as u32);
            for bp in &block.params {
                w.vid(bp.id);
                w.ty(&bp.ty);
                w.str(bp.name.as_deref().unwrap_or(""));
            }
            w.u32(block.instrs.len() as u32);
            for instr in &block.instrs {
                w.instr(instr);
            }
        }
    }
    w.buf
}

/// Deserializes an `IrModule` from bytes produced by `serialize_module`.
///
/// Returns `Err` if the data is truncated, has an invalid magic header,
/// or contains an unknown opcode or type tag.
pub fn deserialize_module(data: &[u8]) -> Result<IrModule, String> {
    let mut r = Reader::new(data);

    // magic + version
    if data.len() < 5 {
        return Err("data too short for header".into());
    }
    let magic = &data[0..4];
    if magic != MAGIC {
        return Err(format!("bad magic {:?}", magic));
    }
    r.pos = 4;
    let version = r.u8()?;
    if version != VERSION {
        return Err(format!("unknown version {}", version));
    }

    let module_name = r.str()?;
    let mut module = IrModule::new(module_name);
    r.definitions(&mut module)?;

    let func_count = r.u32()? as usize;
    for _ in 0..func_count {
        let func = deserialize_function(&mut r)?;
        module.add_function(func)?;
    }

    Ok(module)
}

fn deserialize_function(r: &mut Reader) -> Result<IrFunction, String> {
    let name = r.str()?;
    let next_value = r.u32()?;

    let param_count = r.u32()? as usize;
    let mut params = Vec::with_capacity(param_count);
    for _ in 0..param_count {
        let pname = r.str()?;
        let ty = r.ty()?;
        params.push(Param { name: pname, ty });
    }
    let return_ty = r.ty()?;
    let capture_count = r.u32()? as usize;
    let mut value_types: HashMap<ValueId, IrType> = HashMap::new();
    for _ in 0..r.u32()? {
        value_types.insert(r.vid()?, r.ty()?);
    }

    let block_count = r.u32()? as usize;
    let mut blocks = Vec::with_capacity(block_count);
    let mut value_defs: HashMap<ValueId, ValueDef> = HashMap::new();

    // Register entry-block params (function arguments) as value defs.
    for (i, param) in params.iter().enumerate() {
        let vid = ValueId(i as u32);
        value_defs.insert(vid, ValueDef::BlockParam { block: BlockId(0) });
        value_types.insert(vid, param.ty.clone());
    }

    for _ in 0..block_count {
        let block_id = BlockId(r.u32()?);
        let block_name_raw = r.str()?;
        let block_name = if block_name_raw.is_empty() {
            None
        } else {
            Some(block_name_raw)
        };

        let bp_count = r.u32()? as usize;
        let mut block_params = Vec::with_capacity(bp_count);
        for _ in 0..bp_count {
            let vid = r.vid()?;
            let ty = r.ty()?;
            let pname_raw = r.str()?;
            let pname = if pname_raw.is_empty() {
                None
            } else {
                Some(pname_raw)
            };
            value_defs.insert(vid, ValueDef::BlockParam { block: block_id });
            value_types.insert(vid, ty.clone());
            block_params.push(BlockParam {
                id: vid,
                ty,
                name: pname,
            });
        }

        let instr_count = r.u32()? as usize;
        let mut instrs = Vec::with_capacity(instr_count);
        for iidx in 0..instr_count {
            let instr = r.instr()?;
            if let Some(result) = instr.result() {
                value_defs.insert(
                    result,
                    ValueDef::InstrResult {
                        block: block_id,
                        instr: InstrId(iidx as u32),
                    },
                );
            }
            instrs.push(instr);
        }

        blocks.push(IrBlock {
            id: block_id,
            params: block_params,
            instrs,
            name: block_name,
        });
    }

    Ok(IrFunction {
        id: FunctionId(0), // reassigned by add_function
        name,
        params,
        return_ty,
        blocks,
        value_defs,
        value_types,
        type_arena: Default::default(),
        value_type_ids: Default::default(),
        next_value,
        attrs: Vec::new(),
        span_table: SpanTable::default(),
        value_names: Default::default(),
        capture_count,
        is_const: false,
        place_meta: Default::default(),
        drop_scopes: Vec::new(),
        mono_calls: HashMap::new(),
    })
}
