//! The quick way through numbers.
//!
//! The main loop ([`Interpreter::run_inner`]) copies an [`IrValue`] for every
//! operand and result. A program that calculates spends nearly all its time on
//! that. Here each instruction of a function is translated once: `i64`, `f64`
//! and `bool` values live in an array of 64-bit words, and an [`Op`] names the
//! places of its operands there. What has no op of its own is left to the main
//! loop, which is given its operands as values and gives its result back.
//!
//! A function that only calculates, and only calls functions that do, runs
//! without an interpreter of its own ([`Plans::calculate`]). It has no effects,
//! so when something goes wrong in it, it is run once more by the main loop,
//! which reports the error with its position.

use std::cell::{Cell, RefCell};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use super::{
    eval_binop, eval_cast, eval_unary, threads, transaction_record_list, InterpError, Interpreter,
    IrValue, STEPS_LEFT,
};
use crate::ir::block::BlockId;
use crate::ir::function::{IrFunction, ScopeId};
use crate::ir::instr::{BinOp, IrInstr, ScalarUnaryOp};
use crate::ir::module::IrModule;
use crate::ir::types::{DType, IrType};
use crate::ir::value::ValueId;

/// The types of value that are kept in a word.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Int,
    Float,
    Bool,
}

impl Kind {
    fn of(ty: &IrType) -> Option<Kind> {
        match ty {
            IrType::Scalar(DType::I64) => Some(Kind::Int),
            IrType::Scalar(DType::F64) => Some(Kind::Float),
            IrType::Scalar(DType::Bool) => Some(Kind::Bool),
            _ => None,
        }
    }

    fn dtype(self) -> DType {
        match self {
            Kind::Int => DType::I64,
            Kind::Float => DType::F64,
            Kind::Bool => DType::Bool,
        }
    }

    /// `value` as a word; `None` when it is not of this kind after all.
    fn word(self, value: &IrValue) -> Option<u64> {
        match (self, value) {
            (Kind::Int, IrValue::I64(n)) => Some(*n as u64),
            (Kind::Float, IrValue::F64(x)) => Some(x.to_bits()),
            (Kind::Bool, IrValue::Bool(b)) => Some(u64::from(*b)),
            _ => None,
        }
    }

    fn value(self, word: u64) -> IrValue {
        match self {
            Kind::Int => IrValue::I64(word as i64),
            Kind::Float => IrValue::F64(f64::from_bits(word)),
            Kind::Bool => IrValue::Bool(word != 0),
        }
    }
}

/// The place of a word.
type At = u32;

/// One instruction. The result's place comes first.
enum Op {
    Const(At, u64),
    Copy(At, At),
    AddInt(At, At, At),
    SubInt(At, At, At),
    MulInt(At, At, At),
    DivInt(At, At, At),
    ModInt(At, At, At),
    EqInt(At, At, At),
    NeInt(At, At, At),
    LtInt(At, At, At),
    LeInt(At, At, At),
    GtInt(At, At, At),
    GeInt(At, At, At),
    AddFloat(At, At, At),
    SubFloat(At, At, At),
    MulFloat(At, At, At),
    DivFloat(At, At, At),
    LtFloat(At, At, At),
    LeFloat(At, At, At),
    GtFloat(At, At, At),
    GeFloat(At, At, At),
    Not(At, At),
    Sqrt(At, At),
    ToFloat(At, At),
    /// The rest of the arithmetic: the operands' kind, then the result's.
    Binary(BinOp, Kind, Kind, At, At, At),
    Unary(ScalarUnaryOp, Kind, Kind, At, At),
    Cast(Kind, Kind, At, At),
    ListLen(At, ValueId),
    ListGet(Kind, At, ValueId, At),
    ListSet(Kind, ValueId, At, At),
    ListPush(Kind, ValueId, At),
    ArrayGet(Kind, At, ValueId, At),
    /// A field of a record, or an element of a tuple.
    Part(Kind, At, ValueId, usize),
    CellGet(Kind, At, ValueId),
    CellSet(Kind, ValueId, At),
    Enter(ScopeId),
    Exit(ScopeId),
    Nothing,
    Jump(Box<Jump>),
    Branch(At, Box<(Jump, Jump)>),
    Return(Kind, At),
    /// A call that only takes and gives words.
    Call(Box<Call>),
    /// Left to the main loop.
    Other,
}

/// A jump to a block, and what its parameters are given.
struct Jump {
    target: u32,
    /// To which place each word goes, and from where.
    words: Box<[(At, At)]>,
    values: Box<[(ValueId, ValueId)]>,
    /// A word that is read here is written before it: all are read first.
    crossed: bool,
}

struct Call {
    callee: usize,
    result: At,
    args: Box<[At]>,
}

/// A function, translated.
struct Plan {
    blocks: Vec<Box<[Op]>>,
    /// The kind of each value that is kept in a word, by its id.
    kinds: Vec<Option<Kind>>,
    /// Each block's parameters that are words.
    params: Vec<Box<[(ValueId, Kind)]>>,
    /// What it returns, when it takes and gives words only and does nothing
    /// but calculate, apart from what comes before an error.
    gives: Option<Kind>,
    /// Whether that holds for all that it calls too.
    calculates: OnceLock<bool>,
}

impl Plan {
    fn kind(&self, id: ValueId) -> Option<Kind> {
        self.kinds.get(id.0 as usize).copied().flatten()
    }

    /// `None` when there is nothing in `func` to gain from, or when it uses the
    /// tape: the main loop knows which value is on it by the value's id, and
    /// forgets that when the value is made again.
    fn new(func: &IrFunction, module: &IrModule) -> Option<Plan> {
        let on_tape = |instr: &IrInstr| {
            matches!(
                instr,
                IrInstr::TapeRecord { .. } | IrInstr::Backward { .. } | IrInstr::TapeGrad { .. }
            )
        };
        if func.blocks().iter().any(|b| b.instrs.iter().any(on_tape)) {
            return None;
        }
        let mut size = 0;
        for block in func.blocks() {
            for param in &block.params {
                size = size.max(param.id.0 as usize + 1);
            }
            for instr in &block.instrs {
                if let Some(id) = instr.result() {
                    size = size.max(id.0 as usize + 1);
                }
            }
        }
        let mut kinds = vec![None; size];
        for block in func.blocks() {
            for param in &block.params {
                kinds[param.id.0 as usize] = Kind::of(&param.ty);
            }
            for instr in &block.instrs {
                if let Some(id) = instr.result() {
                    kinds[id.0 as usize] = func.value_type(id).and_then(Kind::of);
                }
            }
        }
        let mut plan = Plan {
            blocks: Vec::new(),
            kinds,
            params: Vec::new(),
            gives: None,
            calculates: OnceLock::new(),
        };
        let mut quick = 0;
        let mut only_calculates = true;
        for block in func.blocks() {
            let mut ops = Vec::with_capacity(block.instrs.len());
            for instr in &block.instrs {
                ops.push(plan.op(instr, func, module).unwrap_or(Op::Other));
            }
            quick += ops.iter().filter(|op| !matches!(op, Op::Other)).count();
            // The way to an error is not taken more than once.
            let fails = matches!(block.instrs.last(), Some(IrInstr::Panic { .. }));
            only_calculates &= fails || ops.iter().all(Op::calculates);
            plan.blocks.push(ops.into());
            let words = block.params.iter();
            let words = words.filter_map(|p| Some((p.id, plan.kind(p.id)?)));
            plan.params.push(words.collect());
        }
        let entry = func.entry_block();
        if only_calculates && plan.params[0].len() == entry.params.len() {
            plan.gives = Kind::of(&func.return_ty);
        }
        (quick > 0).then_some(plan)
    }

    fn op(&self, instr: &IrInstr, func: &IrFunction, module: &IrModule) -> Option<Op> {
        let word = |id: ValueId| Some((self.kind(id)?, id.0));
        let int = |id: ValueId| match self.kind(id) {
            Some(Kind::Int) => Some(id.0),
            _ => None,
        };
        let jump = |target: BlockId, args: &[ValueId]| -> Option<Jump> {
            let params = &func.block(target)?.params;
            if params.len() != args.len() {
                return None;
            }
            let (mut words, mut values) = (Vec::new(), Vec::new());
            for (param, &arg) in params.iter().zip(args) {
                match (self.kind(param.id), self.kind(arg)) {
                    (Some(to), Some(from)) if to == from => words.push((param.id.0, arg.0)),
                    (None, None) => values.push((param.id, arg)),
                    _ => return None,
                }
            }
            words.retain(|(to, from)| to != from);
            let crossed = (1..words.len())
                .any(|i| words[..i].iter().any(|(written, _)| *written == words[i].1));
            Some(Jump {
                target: target.0,
                words: words.into(),
                values: values.into(),
                crossed,
            })
        };
        Some(match instr {
            IrInstr::ConstInt { result, value, .. } => Op::Const(int(*result)?, *value as u64),
            IrInstr::ConstFloat { result, value, .. } => match word(*result)? {
                (Kind::Float, at) => Op::Const(at, value.to_bits()),
                _ => return None,
            },
            IrInstr::ConstBool { result, value } => match word(*result)? {
                (Kind::Bool, at) => Op::Const(at, u64::from(*value)),
                _ => return None,
            },
            IrInstr::Borrow { result, place, .. } | IrInstr::Move { result, place } => {
                let ((to_kind, to), (from_kind, from)) = (word(*result)?, word(*place)?);
                if to_kind != from_kind {
                    return None;
                }
                Op::Copy(to, from)
            }
            IrInstr::BinOp {
                result,
                op,
                lhs,
                rhs,
                ty,
            } => {
                let ((kind, a), (right, b), (gives, r)) =
                    (word(*lhs)?, word(*rhs)?, word(*result)?);
                let compares = matches!(
                    op,
                    BinOp::CmpEq
                        | BinOp::CmpNe
                        | BinOp::CmpLt
                        | BinOp::CmpLe
                        | BinOp::CmpGt
                        | BinOp::CmpGe
                );
                // Whole numbers are calculated with at the type of the result.
                let at_kind = if compares { Kind::Bool } else { kind };
                if kind != right || gives != at_kind || (!compares && Kind::of(ty) != Some(kind)) {
                    return None;
                }
                match (op, kind) {
                    (BinOp::Add, Kind::Int) => Op::AddInt(r, a, b),
                    (BinOp::Sub, Kind::Int) => Op::SubInt(r, a, b),
                    (BinOp::Mul, Kind::Int) => Op::MulInt(r, a, b),
                    (BinOp::Div, Kind::Int) => Op::DivInt(r, a, b),
                    (BinOp::Mod, Kind::Int) => Op::ModInt(r, a, b),
                    (BinOp::CmpEq, Kind::Int | Kind::Bool) => Op::EqInt(r, a, b),
                    (BinOp::CmpNe, Kind::Int | Kind::Bool) => Op::NeInt(r, a, b),
                    (BinOp::CmpLt, Kind::Int) => Op::LtInt(r, a, b),
                    (BinOp::CmpLe, Kind::Int) => Op::LeInt(r, a, b),
                    (BinOp::CmpGt, Kind::Int) => Op::GtInt(r, a, b),
                    (BinOp::CmpGe, Kind::Int) => Op::GeInt(r, a, b),
                    (BinOp::Add, Kind::Float) => Op::AddFloat(r, a, b),
                    (BinOp::Sub, Kind::Float) => Op::SubFloat(r, a, b),
                    (BinOp::Mul, Kind::Float) => Op::MulFloat(r, a, b),
                    (BinOp::Div, Kind::Float) => Op::DivFloat(r, a, b),
                    (BinOp::CmpLt, Kind::Float) => Op::LtFloat(r, a, b),
                    (BinOp::CmpLe, Kind::Float) => Op::LeFloat(r, a, b),
                    (BinOp::CmpGt, Kind::Float) => Op::GtFloat(r, a, b),
                    (BinOp::CmpGe, Kind::Float) => Op::GeFloat(r, a, b),
                    _ => Op::Binary(*op, kind, gives, r, a, b),
                }
            }
            IrInstr::UnaryOp {
                result,
                op,
                operand,
                ty,
            } => {
                let ((kind, a), (gives, r)) = (word(*operand)?, word(*result)?);
                match (op, kind, gives) {
                    (ScalarUnaryOp::Not, Kind::Bool, Kind::Bool) => Op::Not(r, a),
                    (ScalarUnaryOp::Sqrt, Kind::Float, Kind::Float) => Op::Sqrt(r, a),
                    _ if kind == gives && Kind::of(ty) == Some(kind) => {
                        Op::Unary(*op, kind, gives, r, a)
                    }
                    _ => return None,
                }
            }
            IrInstr::Cast {
                result,
                operand,
                to_ty,
                ..
            } => {
                let ((kind, a), (gives, r)) = (word(*operand)?, word(*result)?);
                match (kind, gives) {
                    _ if Kind::of(to_ty) != Some(gives) => return None,
                    (Kind::Int, Kind::Float) => Op::ToFloat(r, a),
                    _ if kind == gives => Op::Copy(r, a),
                    _ => Op::Cast(kind, gives, r, a),
                }
            }
            IrInstr::ListLen { result, list } => Op::ListLen(int(*result)?, *list),
            IrInstr::ListGet {
                result,
                list,
                index,
                ..
            } => {
                let (kind, r) = word(*result)?;
                Op::ListGet(kind, r, *list, int(*index)?)
            }
            IrInstr::ListSet { list, index, value } => {
                let (kind, v) = word(*value)?;
                Op::ListSet(kind, *list, int(*index)?, v)
            }
            IrInstr::ListPush { list, value } => {
                let (kind, v) = word(*value)?;
                Op::ListPush(kind, *list, v)
            }
            IrInstr::ArrayLoad {
                result,
                array,
                index,
                ..
            } => {
                let (kind, r) = word(*result)?;
                Op::ArrayGet(kind, r, *array, int(*index)?)
            }
            IrInstr::GetField {
                result,
                base,
                field_index: index,
                ..
            }
            | IrInstr::GetElement {
                result,
                base,
                index,
                ..
            } => {
                let (kind, r) = word(*result)?;
                Op::Part(kind, r, *base, *index)
            }
            IrInstr::CellLoad { result, cell, .. } => {
                let (kind, r) = word(*result)?;
                Op::CellGet(kind, r, *cell)
            }
            IrInstr::CellStore { cell, value } => {
                let (kind, v) = word(*value)?;
                Op::CellSet(kind, *cell, v)
            }
            IrInstr::EnterBlock { scope } => Op::Enter(*scope),
            IrInstr::ExitBlock { scope } => Op::Exit(*scope),
            IrInstr::EnterScope { .. }
            | IrInstr::ExitScope { .. }
            | IrInstr::Drop { .. }
            | IrInstr::Retain { .. }
            | IrInstr::Release { .. } => Op::Nothing,
            IrInstr::Br { target, args } => Op::Jump(Box::new(jump(*target, args)?)),
            IrInstr::CondBr {
                cond,
                then_block,
                then_args,
                else_block,
                else_args,
            } => match word(*cond)? {
                (Kind::Bool, at) => Op::Branch(
                    at,
                    Box::new((jump(*then_block, then_args)?, jump(*else_block, else_args)?)),
                ),
                _ => return None,
            },
            IrInstr::Return { values } => match values[..] {
                [one] => {
                    let (kind, at) = word(one)?;
                    Op::Return(kind, at)
                }
                _ => return None,
            },
            IrInstr::Call {
                result: Some(result),
                callee,
                args,
                ..
            } => {
                let (gives, result) = word(*result)?;
                let called = module.function_by_name(callee)?;
                let params = &called.entry_block().params;
                let same = params.len() == args.len()
                    && Kind::of(&called.return_ty) == Some(gives)
                    && params
                        .iter()
                        .zip(args)
                        .all(|(p, a)| self.kind(*a).is_some() && Kind::of(&p.ty) == self.kind(*a));
                if !same {
                    return None;
                }
                Op::Call(Box::new(Call {
                    callee: called.id.0 as usize,
                    result,
                    args: args.iter().map(|a| a.0).collect(),
                }))
            }
            _ => return None,
        })
    }
}

impl Op {
    /// Whether it takes words, gives a word and does nothing else.
    fn calculates(&self) -> bool {
        match self {
            Op::ListLen(..)
            | Op::ListGet(..)
            | Op::ListSet(..)
            | Op::ListPush(..)
            | Op::ArrayGet(..)
            | Op::Part(..)
            | Op::CellGet(..)
            | Op::CellSet(..)
            | Op::Other => false,
            Op::Jump(jump) => jump.values.is_empty(),
            Op::Branch(_, jumps) => jumps.0.values.is_empty() && jumps.1.values.is_empty(),
            _ => true,
        }
    }
}

enum Done {
    Yes,
    /// It could not be done; the main loop knows why.
    Failed,
    /// It is not one of those that only calculate.
    Not,
}

/// Does `op` if all it does is to calculate a word from words.
#[inline(always)]
fn calculate(op: &Op, words: &mut [u64]) -> Done {
    macro_rules! get {
        ($at:expr) => {
            words[*$at as usize]
        };
        (int $at:expr) => {
            words[*$at as usize] as i64
        };
        (float $at:expr) => {
            f64::from_bits(words[*$at as usize])
        };
    }
    macro_rules! set {
        ($at:expr, $word:expr) => {{
            let word: u64 = $word;
            words[*$at as usize] = word;
        }};
    }
    macro_rules! whole {
        ($r:expr, $a:expr, $b:expr, $way:ident) => {
            match (get!(int $a)).$way(get!(int $b)) {
                Some(n) => set!($r, n as u64),
                None => return Done::Failed,
            }
        };
    }
    match op {
        Op::Const(r, word) => set!(r, *word),
        Op::Copy(r, a) => set!(r, get!(a)),
        Op::AddInt(r, a, b) => whole!(r, a, b, checked_add),
        Op::SubInt(r, a, b) => whole!(r, a, b, checked_sub),
        Op::MulInt(r, a, b) => whole!(r, a, b, checked_mul),
        Op::DivInt(r, a, b) => whole!(r, a, b, checked_div),
        Op::ModInt(r, a, b) => whole!(r, a, b, checked_rem),
        Op::EqInt(r, a, b) => set!(r, u64::from(get!(a) == get!(b))),
        Op::NeInt(r, a, b) => set!(r, u64::from(get!(a) != get!(b))),
        Op::LtInt(r, a, b) => set!(r, u64::from((get!(int a)) < get!(int b))),
        Op::LeInt(r, a, b) => set!(r, u64::from((get!(int a)) <= get!(int b))),
        Op::GtInt(r, a, b) => set!(r, u64::from((get!(int a)) > get!(int b))),
        Op::GeInt(r, a, b) => set!(r, u64::from((get!(int a)) >= get!(int b))),
        Op::AddFloat(r, a, b) => set!(r, (get!(float a) + get!(float b)).to_bits()),
        Op::SubFloat(r, a, b) => set!(r, (get!(float a) - get!(float b)).to_bits()),
        Op::MulFloat(r, a, b) => set!(r, (get!(float a) * get!(float b)).to_bits()),
        Op::DivFloat(r, a, b) => set!(r, (get!(float a) / get!(float b)).to_bits()),
        Op::LtFloat(r, a, b) => set!(r, u64::from(get!(float a) < get!(float b))),
        Op::LeFloat(r, a, b) => set!(r, u64::from(get!(float a) <= get!(float b))),
        Op::GtFloat(r, a, b) => set!(r, u64::from(get!(float a) > get!(float b))),
        Op::GeFloat(r, a, b) => set!(r, u64::from(get!(float a) >= get!(float b))),
        Op::Not(r, a) => set!(r, u64::from(get!(a) == 0)),
        Op::Sqrt(r, a) => set!(r, get!(float a).sqrt().to_bits()),
        Op::ToFloat(r, a) => set!(r, ((get!(int a)) as f64).to_bits()),
        Op::Binary(op, kind, gives, r, a, b) => {
            let (a, b) = (kind.value(get!(a)), kind.value(get!(b)));
            let value = eval_binop(*op, &a, &b, Some(kind.dtype()));
            match value.ok().and_then(|v| gives.word(&v)) {
                Some(word) => set!(r, word),
                None => return Done::Failed,
            }
        }
        Op::Unary(op, kind, gives, r, a) => {
            let value = eval_unary(*op, &kind.value(get!(a)), Some(kind.dtype()));
            match value.ok().and_then(|v| gives.word(&v)) {
                Some(word) => set!(r, word),
                None => return Done::Failed,
            }
        }
        Op::Cast(kind, gives, r, a) => {
            let value = eval_cast(&kind.value(get!(a)), &IrType::Scalar(gives.dtype()));
            match value.ok().and_then(|v| gives.word(&v)) {
                Some(word) => set!(r, word),
                None => return Done::Failed,
            }
        }
        _ => return Done::Not,
    }
    Done::Yes
}

fn copy_words(jump: &Jump, words: &mut [u64], held: &mut Vec<u64>) {
    if jump.crossed {
        held.clear();
        held.extend(jump.words.iter().map(|(_, from)| words[*from as usize]));
        for ((to, _), word) in jump.words.iter().zip(held.iter()) {
            words[*to as usize] = *word;
        }
    } else {
        for (to, from) in &jump.words {
            words[*to as usize] = words[*from as usize];
        }
    }
}

/// How many jumps there are between two looks whether the program is over.
const LOOK_EVERY: u32 = 256;

/// The translated functions of a running program.
pub(super) struct Plans {
    /// The module's address: a plan is for that module only.
    module: usize,
    functions: Vec<OnceLock<Option<Plan>>>,
}

thread_local! {
    static PLANS: RefCell<Option<Arc<Plans>>> = const { RefCell::new(None) };
    /// A calculation is being run again to find its error.
    static AGAIN: Cell<bool> = const { Cell::new(false) };
}

/// The plans of the program that this thread runs.
pub(super) fn here() -> Option<Arc<Plans>> {
    PLANS.with_borrow(Clone::clone)
}

pub(super) fn enter(plans: Option<Arc<Plans>>) {
    AGAIN.set(false);
    PLANS.set(plans);
}

/// The plans of a program while it runs. The module does not change then.
pub(super) struct Running(Option<Arc<Plans>>);

impl Running {
    pub(super) fn new(module: Option<&IrModule>) -> Self {
        let plans = module.map(|module| {
            Arc::new(Plans {
                module: std::ptr::from_ref(module) as usize,
                functions: module.functions().iter().map(|_| OnceLock::new()).collect(),
            })
        });
        AGAIN.set(false);
        Running(PLANS.replace(plans))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        PLANS.set(self.0.take());
    }
}

impl Plans {
    fn plan(&self, module: &IrModule, index: usize) -> Option<&Plan> {
        let slot = self.functions.get(index)?;
        slot.get_or_init(|| Plan::new(&module.functions()[index], module))
            .as_ref()
    }

    /// The plan of `func` and all that it calls, if they only calculate.
    fn calculation(&self, module: &IrModule, index: usize) -> Option<&Plan> {
        let plan = self.plan(module, index)?;
        plan.gives?;
        let calculates = *plan.calculates.get_or_init(|| {
            let mut asked = vec![index];
            let mut next = 0;
            while let Some(&at) = asked.get(next) {
                next += 1;
                let Some(plan) = self.plan(module, at).filter(|p| p.gives.is_some()) else {
                    return false;
                };
                for op in plan.blocks.iter().flatten() {
                    match op {
                        Op::Call(call) if !asked.contains(&call.callee) => asked.push(call.callee),
                        _ => {}
                    }
                }
            }
            true
        });
        calculates.then_some(plan)
    }

    /// Runs a function that only calculates; its arguments are the first
    /// words above `base`. `None` when something is wrong.
    fn calculate(
        &self,
        module: &IrModule,
        plan: &Plan,
        room: &mut Room,
        base: usize,
        depth: usize,
    ) -> Option<u64> {
        if depth > room.max_depth {
            return None;
        }
        let size = plan.kinds.len();
        if room.stack.len() < base + size {
            room.stack.resize(base + size, 0);
        }
        let mut steps = 0;
        let mut block = 0;
        'blocks: loop {
            let ops = &plan.blocks[block];
            steps += ops.len();
            if steps > room.max_steps {
                return None;
            }
            let mut at = 0;
            loop {
                let words = &mut room.stack[base..base + size];
                let call = loop {
                    let op = &ops[at];
                    at += 1;
                    match calculate(op, words) {
                        Done::Yes => continue,
                        Done::Failed => return None,
                        Done::Not => {}
                    }
                    let jump = match op {
                        Op::Jump(jump) => jump,
                        Op::Branch(cond, jumps) => match words[*cond as usize] {
                            0 => &jumps.1,
                            _ => &jumps.0,
                        },
                        Op::Return(_, at) => return Some(words[*at as usize]),
                        Op::Call(call) => break call,
                        Op::Enter(_) | Op::Exit(_) | Op::Nothing => continue,
                        _ => return None,
                    };
                    copy_words(jump, words, &mut room.held);
                    room.jumps = room.jumps.wrapping_add(1);
                    if room.jumps.is_multiple_of(LOOK_EVERY) && threads::go_on().is_err() {
                        return None;
                    }
                    block = jump.target as usize;
                    continue 'blocks;
                };
                let word = self.call(module, call, room, base, base + size, depth)?;
                room.stack[base + call.result as usize] = word;
            }
        }
    }

    /// Calls a function that only calculates, with words from the frame at
    /// `from`; its own frame begins at `base`.
    fn call(
        &self,
        module: &IrModule,
        call: &Call,
        room: &mut Room,
        from: usize,
        base: usize,
        depth: usize,
    ) -> Option<u64> {
        let plan = self.calculation(module, call.callee)?;
        let params = &plan.params[0];
        let size = plan.kinds.len();
        if room.stack.len() < base + size {
            room.stack.resize(base + size, 0);
        }
        for ((param, _), arg) in params.iter().zip(&call.args) {
            room.stack[base + param.0 as usize] = room.stack[from + *arg as usize];
        }
        self.calculate(module, plan, room, base, depth + 1)
    }
}

/// What calculations work with.
#[derive(Default)]
struct Room {
    stack: Vec<u64>,
    held: Vec<u64>,
    jumps: u32,
    max_steps: usize,
    max_depth: usize,
}

/// A call of a translated function by the main loop.
pub(super) struct Frame<'m> {
    plans: Arc<Plans>,
    module: &'m IrModule,
    index: usize,
    words: Vec<u64>,
    room: Room,
    /// The instruction left to the main loop last was a call run once more.
    again: bool,
}

/// Why [`Frame::run`] came back.
pub(super) enum Back {
    Returned(IrValue),
    /// The instruction at the place given is for the main loop.
    Other,
    /// A value is not of the type it was said to be: the main loop does the
    /// rest of the function.
    GaveUp,
}

impl<'m> Frame<'m> {
    /// `None` when the main loop does all of `func`.
    pub(super) fn new(interp: &Interpreter<'m>, func: &IrFunction) -> Option<Frame<'m>> {
        let module = interp.module?;
        let plans = interp.plans.as_ref()?;
        if plans.module != std::ptr::from_ref(module) as usize
            || interp.measured
            || interp.trace_out.is_some()
            || !interp.tape_nodes.is_empty()
            || STEPS_LEFT.get() != usize::MAX
        {
            return None;
        }
        let index = func.id.0 as usize;
        let own = module.functions().get(index)?;
        if !std::ptr::eq(own, func) && own.name != func.name {
            return None;
        }
        let size = plans.plan(module, index)?.kinds.len();
        Some(Frame {
            plans: Arc::clone(plans),
            module,
            index,
            words: vec![0; size],
            room: Room {
                max_steps: interp.opts.max_steps,
                max_depth: interp.opts.max_depth,
                ..Default::default()
            },
            again: false,
        })
    }

    /// Runs from the instruction `at` of block `current` on, until there is
    /// one for the main loop or the function returns. The main loop has just
    /// done the instruction before, or come to the block.
    pub(super) fn run(
        &mut self,
        interp: &mut Interpreter<'m>,
        current: &mut BlockId,
        at: &mut usize,
        steps: &mut usize,
    ) -> Result<Back, InterpError> {
        if std::mem::take(&mut self.again) {
            AGAIN.set(false);
        }
        let plans = Arc::clone(&self.plans);
        let Some(plan) = plans.plan(self.module, self.index) else {
            return Ok(Back::GaveUp);
        };
        let func = &self.module.functions()[self.index];
        // What the main loop has made since.
        let same = match *at {
            0 => {
                let params = &plan.params[current.0 as usize];
                params
                    .iter()
                    .all(|(id, kind)| self.take(interp, *id, *kind))
            }
            next => {
                let instr = &func.blocks()[current.0 as usize].instrs[next - 1];
                let made = instr.result().and_then(|id| Some((id, plan.kind(id)?)));
                made.is_none_or(|(id, kind)| self.take(interp, id, kind))
            }
        };
        if !same {
            self.give_all(interp, plan, func, *current, *at);
            return Ok(Back::GaveUp);
        }
        let words = &mut self.words[..];
        'blocks: loop {
            let ops = &plan.blocks[current.0 as usize];
            loop {
                let op = &ops[*at];
                let done = match calculate(op, words) {
                    Done::Yes => {
                        *steps += 1;
                        *at += 1;
                        continue;
                    }
                    Done::Failed => false,
                    Done::Not => match op {
                        Op::Jump(jump) if *steps < interp.opts.max_steps => {
                            *steps += 1;
                            go(jump, words, &mut self.room, interp, current)?;
                            *at = 0;
                            continue 'blocks;
                        }
                        Op::Branch(cond, jumps) if *steps < interp.opts.max_steps => {
                            *steps += 1;
                            let jump = match words[*cond as usize] {
                                0 => &jumps.1,
                                _ => &jumps.0,
                            };
                            go(jump, words, &mut self.room, interp, current)?;
                            *at = 0;
                            continue 'blocks;
                        }
                        Op::Return(kind, at) => {
                            return Ok(Back::Returned(kind.value(words[*at as usize])));
                        }
                        Op::Call(call) if !AGAIN.get() => {
                            match self.plans.calculation(self.module, call.callee) {
                                Some(callee) => {
                                    let room = &mut self.room;
                                    let size = callee.kinds.len();
                                    if room.stack.len() < size {
                                        room.stack.resize(size, 0);
                                    }
                                    for ((param, _), arg) in callee.params[0].iter().zip(&call.args)
                                    {
                                        room.stack[param.0 as usize] = words[*arg as usize];
                                    }
                                    let depth = interp.depth + 1;
                                    let word =
                                        self.plans.calculate(self.module, callee, room, 0, depth);
                                    match word {
                                        Some(word) => words[call.result as usize] = word,
                                        None => {
                                            self.again = true;
                                            AGAIN.set(true);
                                        }
                                    }
                                    word.is_some()
                                }
                                None => false,
                            }
                        }
                        Op::Call(_) | Op::Other => false,
                        _ => with_values(op, words, interp)?,
                    },
                };
                if !done {
                    break 'blocks;
                }
                *steps += 1;
                *at += 1;
            }
        }
        let instr = &func.blocks()[current.0 as usize].instrs[*at];
        for id in instr.operands() {
            if let Some(kind) = plan.kind(id) {
                interp
                    .values
                    .insert(id, kind.value(self.words[id.0 as usize]));
            }
        }
        Ok(Back::Other)
    }

    /// Takes over a value of the main loop. False when it is of another kind.
    fn take(&mut self, interp: &Interpreter<'_>, id: ValueId, kind: Kind) -> bool {
        // None: a call of a function that gives nothing.
        let word = interp.values.get(&id).map(|value| kind.word(value));
        match word {
            Some(None) => false,
            Some(Some(word)) => {
                self.words[id.0 as usize] = word;
                true
            }
            None => true,
        }
    }

    /// Gives every word to the main loop, except those it has just made.
    fn give_all(
        &self,
        interp: &mut Interpreter<'_>,
        plan: &Plan,
        func: &IrFunction,
        current: BlockId,
        at: usize,
    ) {
        let block = &func.blocks()[current.0 as usize];
        let made: Vec<ValueId> = match at {
            0 => block.params.iter().map(|p| p.id).collect(),
            next => block.instrs[next - 1].result().into_iter().collect(),
        };
        for (i, word) in self.words.iter().enumerate() {
            let id = ValueId(i as u32);
            if let Some(kind) = plan.kind(id).filter(|_| !made.contains(&id)) {
                interp.values.insert(id, kind.value(*word));
            }
        }
    }
}

/// Goes to the block that `jump` is to.
fn go(
    jump: &Jump,
    words: &mut [u64],
    room: &mut Room,
    interp: &mut Interpreter<'_>,
    current: &mut BlockId,
) -> Result<(), InterpError> {
    copy_words(jump, words, &mut room.held);
    if !jump.values.is_empty() {
        let mut held = std::mem::take(&mut interp.arg_scratch);
        held.clear();
        for (_, from) in &jump.values {
            let value = interp.values.get(from).cloned();
            held.push(value.ok_or(InterpError::UndefinedValue { id: from.0 })?);
        }
        for ((to, _), value) in jump.values.iter().zip(held.drain(..)) {
            interp.values.insert(*to, value);
        }
        interp.arg_scratch = held;
    }
    room.jumps = room.jumps.wrapping_add(1);
    if room.jumps.is_multiple_of(LOOK_EVERY) {
        threads::go_on()?;
    }
    *current = BlockId(jump.target);
    Ok(())
}

fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    super::lock_ignoring_poison(shared)
}

/// The ops that read or change lists, arrays, records and cells. False when
/// one could not be done.
#[inline]
fn with_values(
    op: &Op,
    words: &mut [u64],
    interp: &mut Interpreter<'_>,
) -> Result<bool, InterpError> {
    let list = |id: &ValueId| match interp.values.get(id) {
        Some(IrValue::List(cells)) => Some(cells),
        _ => None,
    };
    let index = |at: &At| usize::try_from(words[*at as usize] as i64).ok();
    let found = match op {
        Op::ListLen(r, id) => list(id).map(|cells| (*r, lock(cells).len() as u64)),
        Op::ListGet(kind, r, id, i) => (|| {
            let items = lock(list(id)?);
            Some((*r, kind.word(items.get(index(i)?)?)?))
        })(),
        Op::ArrayGet(kind, r, id, i) => (|| match interp.values.get(id)? {
            IrValue::Array(items) => Some((*r, kind.word(items.get(index(i)?)?)?)),
            _ => None,
        })(),
        Op::Part(kind, r, id, i) => (|| match interp.values.get(id)? {
            IrValue::Struct(parts) | IrValue::Tuple(parts) => {
                Some((*r, kind.word(parts.get(*i)?)?))
            }
            _ => None,
        })(),
        Op::CellGet(kind, r, id) => (|| match interp.values.get(id)? {
            IrValue::MutCell(cell) => Some((*r, kind.word(&lock(cell))?)),
            _ => None,
        })(),
        Op::ListSet(kind, id, i, v) => {
            let (Some(cells), Some(i)) = (list(id), index(i)) else {
                return Ok(false);
            };
            if i >= lock(cells).len() {
                return Ok(false);
            }
            transaction_record_list(cells);
            // Another thread can have made it shorter since.
            let mut items = lock(cells);
            let Some(item) = items.get_mut(i) else {
                return Ok(false);
            };
            *item = kind.value(words[*v as usize]);
            return Ok(true);
        }
        Op::ListPush(kind, id, v) => {
            let Some(cells) = list(id) else {
                return Ok(false);
            };
            transaction_record_list(cells);
            lock(cells).push(kind.value(words[*v as usize]));
            return Ok(true);
        }
        Op::CellSet(kind, id, v) => {
            let Some(IrValue::MutCell(cell)) = interp.values.get(id) else {
                return Ok(false);
            };
            *lock(cell) = kind.value(words[*v as usize]);
            return Ok(true);
        }
        Op::Enter(scope) => {
            interp.enter_block(*scope);
            return Ok(true);
        }
        Op::Exit(scope) => {
            interp.exit_block(*scope)?;
            return Ok(true);
        }
        Op::Nothing => return Ok(true),
        _ => return Ok(false),
    };
    Ok(match found {
        Some((r, word)) => {
            words[r as usize] = word;
            true
        }
        None => false,
    })
}
