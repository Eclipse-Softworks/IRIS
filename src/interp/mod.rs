//! Tree-walking IR interpreter.
//!
//! Executes an `IrFunction` by walking its SSA instructions and threading
//! values through block parameters at branches.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

pub mod async_exec;
mod console;
mod database;
mod dates;
mod fast;
mod files;
mod foreign;
mod http;
mod https;
mod json;
mod maps;
mod process;
mod regex;
mod sparse;
mod text;
mod threads;

use crate::error::InterpError;
use crate::ir::block::BlockId;
use crate::ir::function::{IrFunction, ScopeId};
use crate::ir::instr::{BinOp, HandlerArm, IrInstr, ScalarUnaryOp, TensorOp};
use crate::ir::ints;
use crate::ir::module::IrModule;
use crate::ir::types::{DType, IrType, KeyOrder};
use crate::ir::value::ValueId;
use crate::pass::owned_drops::{DYN_DROP, DYN_DROP_FN};
use crate::security;

// Program state (`var` at the top level) of every module running in this
// process, by program id and variable name. Process-wide, so spawned
// threads share it just as they share a native program's globals.
static PROGRAM_STATE: Mutex<std::collections::BTreeMap<(u64, String), IrValue>> =
    Mutex::new(std::collections::BTreeMap::new());
// Modules whose state has been initialised.
static PROGRAM_STATE_READY: Mutex<std::collections::BTreeSet<u64>> =
    Mutex::new(std::collections::BTreeSet::new());

fn lock_ignoring_poison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn module_key(module: &IrModule) -> u64 {
    module.program_id.0
}

thread_local! {
    // Steps that all calls together may still make; `usize::MAX`: any number.
    static STEPS_LEFT: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
}

/// Runs `f`, in which interpreted programs make at most `steps` steps in all
/// their calls together (`InterpOptions::max_steps` is for each call). `None`
/// when they needed more.
fn within_steps<T>(steps: usize, f: impl FnOnce() -> T) -> Option<T> {
    struct Restore(usize);
    impl Drop for Restore {
        fn drop(&mut self) {
            STEPS_LEFT.set(self.0);
        }
    }
    let _restore = Restore(STEPS_LEFT.replace(steps.min(usize::MAX - 1)));
    let result = f();
    (STEPS_LEFT.get() > 0).then_some(result)
}

/// `eval_function_in_module_opts` for a program that nobody has looked at:
/// `max_steps` is for all its calls together, so that it surely ends.
pub(crate) fn eval_untrusted(
    module: &IrModule,
    func: &IrFunction,
    args: &[IrValue],
    opts: InterpOptions,
) -> Result<Vec<IrValue>, InterpError> {
    untrusted(opts, |opts| {
        eval_function_in_module_opts(module, func, args, opts)
    })
}

thread_local! {
    static BIG_STACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` where many `eval_untrusted` calls can follow one another without
/// each needing a thread of its own.
pub(crate) fn on_big_stack<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    crate::with_compiler_stack(None, || {
        BIG_STACK.set(true);
        f()
    })
}

fn untrusted<T: Send>(
    opts: InterpOptions,
    f: impl FnOnce(InterpOptions) -> Result<T, InterpError> + Send,
) -> Result<T, InterpError> {
    let each = InterpOptions {
        max_steps: usize::MAX,
        ..opts
    };
    let run = move || {
        within_steps(opts.max_steps, || f(each)).unwrap_or_else(|| {
            Err(InterpError::Panic {
                msg: format!("it did not end within {} steps", opts.max_steps),
            })
        })
    };
    // A few calls fit on every stack; more could end the whole process when the
    // caller's thread has a small one.
    if opts.max_depth <= 64 || BIG_STACK.get() {
        run()
    } else {
        crate::with_compiler_stack(None, run)
    }
}

/// Runs the module's state initializer if that has not been done.
fn ready_state(module: &IrModule, opts: InterpOptions) -> Result<(), InterpError> {
    let ready = module.state_vars().is_empty()
        || lock_ignoring_poison(&PROGRAM_STATE_READY).contains(&module_key(module));
    match ready {
        true => Ok(()),
        false => run_state_init(module, opts),
    }
}

/// Run the module's state initializer. The module is marked ready first, so
/// the initializer's own reads and writes do not start it again.
fn run_state_init(module: &IrModule, opts: InterpOptions) -> Result<(), InterpError> {
    lock_ignoring_poison(&PROGRAM_STATE_READY).insert(module_key(module));
    if let Some(init) = module.function_by_name(crate::ir::module::STATE_INIT_FN) {
        Interpreter::new(Some(module), opts, 0).run(init, &[])?;
    }
    Ok(())
}

/// Forget `module`'s program state; the next access initialises it again.
/// Dropping the module does the same.
pub fn reset_program_state(module: &IrModule) {
    forget_program_state(module_key(module));
}

pub(crate) fn forget_program_state(key: u64) {
    if lock_ignoring_poison(&PROGRAM_STATE_READY).remove(&key) {
        lock_ignoring_poison(&PROGRAM_STATE).retain(|(owner, _), _| *owner != key);
    }
}

/// Give every program state variable of `module` its initial value now, in at
/// most `max_steps` steps for all calls together.
pub fn init_program_state(module: &IrModule, opts: InterpOptions) -> Result<(), InterpError> {
    reset_program_state(module);
    untrusted(opts, |opts| run_state_init(module, opts))
}

/// The current value of each of `module`'s state variables, in declaration
/// order (`None`: never given a value).
pub fn program_state(module: &IrModule) -> Vec<(String, Option<IrValue>)> {
    let key = module_key(module);
    let state = lock_ignoring_poison(&PROGRAM_STATE);
    module
        .state_vars()
        .iter()
        .map(|(name, _)| (name.clone(), state.get(&(key, name.clone())).cloned()))
        .collect()
}

/// Set one of `module`'s state variables (initialising the state first if
/// nothing has touched it yet).
pub fn set_program_state(
    module: &IrModule,
    name: &str,
    value: IrValue,
    opts: InterpOptions,
) -> Result<(), InterpError> {
    if module.state_slot(name).is_none() {
        return Err(InterpError::Unsupported {
            detail: format!("the program has no state variable '{name}'"),
        });
    }
    ready_state(module, opts)?;
    let key = module_key(module);
    lock_ignoring_poison(&PROGRAM_STATE).insert((key, name.to_owned()), value);
    Ok(())
}

/// "cannot read x: no such file", as the native runtime says it.
fn file_failed(doing: &str, path: &str, missing: &str, error: &std::io::Error) -> IrValue {
    use std::io::ErrorKind;
    // Windows: another program has the file, or a part of it, for itself.
    let taken = cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33));
    let why = match error.kind() {
        ErrorKind::NotFound => missing.to_owned(),
        ErrorKind::PermissionDenied => "access denied".to_owned(),
        _ if taken => "access denied".to_owned(),
        _ => error.to_string(),
    };
    let text = format!("cannot {doing} {path}: {why}");
    IrValue::ResultVal(Err(Box::new(IrValue::Str(text))))
}

/// The tensor a tape node records, for indexing; any other value as it is.
fn tensor_of(v: IrValue) -> IrValue {
    match v {
        IrValue::TapeNode { primal, .. } => tensor_of(*primal),
        other => other,
    }
}

/// The parents of a tape node, shared between every copy of the node.
///
/// Dropping the last copy of a long chain (a training loop of many steps)
/// would free it recursively, one stack frame per node, and overflow the
/// interpreter thread's stack; `Drop` here frees it with a loop instead.
#[derive(Debug, Clone, Default)]
pub struct TapeParents(Option<Arc<Vec<IrValue>>>);

impl TapeParents {
    fn new(parents: Vec<IrValue>) -> Self {
        if parents.is_empty() {
            Self(None)
        } else {
            Self(Some(Arc::new(parents)))
        }
    }
}

impl std::ops::Deref for TapeParents {
    type Target = [IrValue];

    fn deref(&self) -> &[IrValue] {
        self.0.as_deref().map_or(&[], Vec::as_slice)
    }
}

impl Drop for TapeParents {
    fn drop(&mut self) {
        let mut pending: Vec<Arc<Vec<IrValue>>> = self.0.take().into_iter().collect();
        while let Some(shared) = pending.pop() {
            // Only the last owner frees the list; another owner stops the walk.
            let Ok(values) = Arc::try_unwrap(shared) else {
                continue;
            };
            for value in values {
                if let IrValue::TapeNode { mut parents, .. } = value {
                    pending.extend(parents.0.take());
                }
            }
        }
    }
}

/// The tape nodes `root` depends on, each once, every node after its parents.
///
/// Iterative, so a long chain (a training loop of many steps) cannot overflow
/// the interpreter thread's stack; nodes are told apart by id, so a node
/// reached along several paths is visited once.
fn tape_order(root: &IrValue) -> Vec<IrValue> {
    let mut order = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let mut stack: Vec<(IrValue, usize)> = Vec::new();
    if let IrValue::TapeNode { id, .. } = root {
        visited.insert(*id);
        stack.push((root.clone(), 0));
    }
    while let Some((node, next)) = stack.pop() {
        let IrValue::TapeNode { parents, .. } = &node else {
            continue;
        };
        if let Some(parent) = parents.get(next) {
            let parent = parent.clone();
            stack.push((node, next + 1));
            if let IrValue::TapeNode { id, .. } = &parent {
                if visited.insert(*id) {
                    stack.push((parent, 0));
                }
            }
        } else {
            order.push(node);
        }
    }
    order
}

/// A runtime value produced or consumed by the interpreter.
#[derive(Debug, Clone)]
pub enum IrValue {
    F32(f32),
    F64(f64),
    I32(i32),
    /// A whole number of any other type: they all fit, except the upper half
    /// of `u64` and `usize`.
    I64(i64),
    /// A `u64` or `usize` above `i64::MAX`; a smaller one is an `I64`.
    U64(u64),
    Bool(bool),
    /// Flat tensor: data in row-major order, shape as dimension sizes. The
    /// data is shared, as the native runtime's tensor is: a write through
    /// one handle is seen through every other.
    Tensor(Arc<Mutex<Vec<f32>>>, Vec<usize>),
    /// Struct value: ordered field values matching the struct definition.
    Struct(Vec<IrValue>),
    /// Enum variant value: tag index (0-indexed) and payload field values.
    Enum(usize, Vec<IrValue>),
    /// Tuple value: ordered element values.
    Tuple(Vec<IrValue>),
    /// A UTF-8 string value.
    Str(String),
    /// A fixed-length array of values.
    Array(Vec<IrValue>),
    /// A closure value: function name + captured values.
    Closure {
        fn_name: String,
        captured: Vec<IrValue>,
        ty: IrType,
    },
    /// An option value: Some(v) or None.
    OptionVal(Option<Box<IrValue>>),
    /// A result value: Ok(v) or Err(e).
    ResultVal(std::result::Result<Box<IrValue>, Box<IrValue>>),
    /// A channel value: a shared FIFO queue (thread-safe for Spawn).
    Chan(Arc<SharedChannel>),
    /// An asynchronous task (`task<T>`), run by `async_exec`.
    Task(async_exec::TaskRef),
    /// A TaskGroup for structured concurrency.
    TaskGroup(Arc<Mutex<TaskGroupState>>),
    /// An atomic/mutex value: a shared mutable cell (thread-safe for Spawn).
    Atomic(std::sync::Arc<std::sync::Mutex<IrValue>>),
    /// Mutable cell backing `&mut T` references.
    MutCell(std::sync::Arc<std::sync::Mutex<IrValue>>),
    /// Unit (void) value for side-effecting calls with no return.
    Unit,
    /// A dual number for forward-mode automatic differentiation.
    Grad {
        value: f64,
        tangent: f64,
    },
    /// A sparse list: its numbers that are not zero, with their places.
    Sparse(sparse::SparseValue),
    /// A self-contained reverse-mode AD node. Parent values are embedded so a
    /// graph survives function calls: each interpreted call has its own SSA
    /// `ValueId` namespace and its own `Interpreter` instance. The parents are
    /// shared, not copied: a value used twice (`x * x`) is one node with two
    /// references, so cloning a node costs one count and the graph stays as
    /// large as the computation (known-issues #173).
    TapeNode {
        id: u64,
        primal: Box<IrValue>,
        op: String,
        parents: TapeParents,
    },
    /// A dynamic growable list (shared mutable).
    List(std::sync::Arc<std::sync::Mutex<Vec<IrValue>>>),
    /// A hash map (shared mutable). Keys are displayed as strings for comparison.
    Map(std::sync::Arc<std::sync::Mutex<MapStore>>),
    /// A non-owning handle to shared storage, or a value snapshot.
    WeakRef(WeakTarget),
    /// A trait object: trait name + concrete value + vtable of impl method
    /// mangles keyed by method name. Used for `dyn Trait` dispatch. The value
    /// is in a cell, lent to a method that takes `self: &mut Self`.
    TraitObject {
        target_trait: String,
        concrete: String,
        data: std::sync::Arc<std::sync::Mutex<IrValue>>,
        vtable: std::collections::HashMap<String, String>,
    },
    /// A delimited continuation captured at an effect perform site.
    /// When `resume(v)` is called inside the handler, the cell stores `v`
    /// and the parent interpreter returns `v` from the effect site.
    Continuation {
        resume_value: std::sync::Arc<std::sync::Mutex<Option<IrValue>>>,
    },
}

static NEXT_TAPE_NODE_ID: AtomicU64 = AtomicU64::new(1);

/// The text IRIS prints for a float, the same on both backends (the native
/// runtime runs the same steps in `iris_format_float`): the fewest
/// significant digits that read back as the same value, each precision tried
/// with a correctly rounded conversion, written without an exponent. NaN, inf
/// and -inf by name; `single` checks the round trip as an f32.
pub fn format_float(value: f64, single: bool) -> String {
    if value.is_nan() {
        return "NaN".into();
    }
    if value.is_infinite() {
        return if value > 0.0 {
            "inf".into()
        } else {
            "-inf".into()
        };
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0".into()
        } else {
            "0".into()
        };
    }
    let max = if single { 9 } else { 17 };
    let mut sci = format!("{:.*e}", max - 1, value);
    for p in 1..=max {
        let candidate = format!("{:.*e}", p - 1, value);
        let same = if single {
            candidate.parse::<f32>().ok() == Some(value as f32)
        } else {
            candidate.parse::<f64>().ok() == Some(value)
        };
        if same {
            sci = candidate;
            break;
        }
    }
    let negative = sci.starts_with('-');
    let (mantissa, exp) = sci
        .trim_start_matches('-')
        .split_once('e')
        .unwrap_or(("0", "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let mut digits: Vec<char> = mantissa.chars().filter(|c| *c != '.').collect();
    while digits.len() > 1 && digits.last() == Some(&'0') {
        digits.pop();
    }
    let mut text = String::new();
    if negative {
        text.push('-');
    }
    if exp >= 0 {
        let whole = exp as usize + 1;
        for i in 0..whole {
            text.push(*digits.get(i).unwrap_or(&'0'));
        }
        if digits.len() > whole {
            text.push('.');
            text.extend(&digits[whole..]);
        }
    } else {
        text.push_str("0.");
        for _ in 0..(-exp - 1) {
            text.push('0');
        }
        text.extend(&digits);
    }
    text
}

/// A map's entries. Iteration (`map_keys`, `map_values`, entries) is in key
/// order, the same on both backends: a hash map's order changed from run to
/// run in the interpreter and differed from the native runtime's.
pub use maps::MapStore;

/// A value as text, as `to_str` gives it: a string's own text (`Display`
/// quotes strings), anything else displayed.
fn value_text(value: &IrValue) -> String {
    match value {
        IrValue::Str(s) => s.clone(),
        other => other.to_string(),
    }
}

/// The key a map stores for `key`: its text, as the native runtime stores
/// it. Displaying the key quoted strings (`"ab"`), so `map_keys` returned the
/// quotes, and a map from `json_parse`, whose keys are plain, could not be
/// read with `map_get`.
fn map_key(key: &IrValue) -> String {
    value_text(key)
}

impl IrValue {
    /// A tensor owning `data`.
    pub fn tensor(data: Vec<f32>, shape: Vec<usize>) -> IrValue {
        IrValue::Tensor(Arc::new(Mutex::new(data)), shape)
    }

    /// The value of a whole number, whatever its type.
    fn int(&self) -> Option<i128> {
        match self {
            IrValue::I32(n) => Some(i128::from(*n)),
            IrValue::I64(n) => Some(i128::from(*n)),
            IrValue::U64(n) => Some(i128::from(*n)),
            _ => None,
        }
    }

    /// The whole number `n`, which fits `ty`.
    fn of_int(ty: DType, n: i128) -> IrValue {
        match ty {
            DType::I32 => IrValue::I32(n as i32),
            _ => i64::try_from(n).map_or(IrValue::U64(n as u64), IrValue::I64),
        }
    }
}

impl fmt::Display for IrValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IrValue::F32(x) => write!(f, "{}", format_float(*x as f64, true)),
            IrValue::F64(x) => write!(f, "{}", format_float(*x, false)),
            IrValue::I32(n) => write!(f, "{}", n),
            IrValue::I64(n) => write!(f, "{}", n),
            IrValue::U64(n) => write!(f, "{}", n),
            IrValue::Bool(b) => write!(f, "{}", b),
            IrValue::Tensor(data, shape) => {
                write!(
                    f,
                    "tensor<{}>({} elements)",
                    shape
                        .iter()
                        .map(|d| d.to_string())
                        .collect::<Vec<_>>()
                        .join("x"),
                    data.lock().map(|d| d.len()).unwrap_or(0)
                )
            }
            IrValue::Struct(fields) => {
                write!(f, "{{")?;
                for (i, v) in fields.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}", v)?;
                }
                write!(f, "}}")
            }
            IrValue::Enum(tag, data) => {
                if data.is_empty() {
                    write!(f, "variant({})", tag)
                } else {
                    write!(f, "variant({}", tag)?;
                    for v in data {
                        write!(f, ", {}", v)?;
                    }
                    write!(f, ")")
                }
            }
            IrValue::Tuple(elems) => {
                write!(f, "(")?;
                for (i, v) in elems.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}", v)?;
                }
                write!(f, ")")
            }
            IrValue::Str(s) => write!(f, "\"{}\"", s),
            IrValue::Array(elems) => {
                write!(f, "[")?;
                for (i, v) in elems.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}", v)?;
                }
                write!(f, "]")
            }
            IrValue::Closure { fn_name, .. } => write!(f, "<closure:{}>", fn_name),
            IrValue::OptionVal(Some(v)) => write!(f, "some({})", v),
            IrValue::OptionVal(None) => write!(f, "none"),
            IrValue::ResultVal(Ok(v)) => write!(f, "ok({})", v),
            IrValue::ResultVal(Err(e)) => write!(f, "err({})", e),
            IrValue::Chan(_) => write!(f, "<channel>"),
            IrValue::Task(_) => write!(f, "<task>"),
            IrValue::TaskGroup(_) => write!(f, "<task_group>"),
            IrValue::Atomic(cell) => write!(f, "atomic({})", cell.lock().unwrap()),
            IrValue::MutCell(cell) => write!(f, "&mut {}", cell.lock().unwrap()),
            IrValue::Unit => write!(f, "unit"),
            IrValue::Grad { value, tangent } => write!(f, "grad({}, {})", value, tangent),
            IrValue::Sparse(pairs) => write!(f, "sparse({} nonzeros)", pairs.len()),
            IrValue::TapeNode { op, .. } => write!(f, "tape_node({})", op),
            // As the native runtime shows them (`show_val` in
            // iris_runtime.c): elements as they appear inside a container,
            // a map's text keys quoted, in key order. This said
            // `list(2 items)` where native code printed `[1, 2]` (#166).
            IrValue::List(elems) => {
                write!(f, "[")?;
                for (i, v) in elems.lock().unwrap().iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}", v)?;
                }
                write!(f, "]")
            }
            IrValue::Map(entries) => {
                write!(f, "{{")?;
                for (i, (k, v)) in entries.lock().unwrap().in_order().iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "\"{}\": {}", k, v)?;
                }
                write!(f, "}}")
            }
            IrValue::WeakRef(_) => write!(f, "<weak_ref>"),
            IrValue::TraitObject {
                target_trait,
                concrete,
                ..
            } => {
                write!(f, "<dyn {} as {}>", target_trait, concrete)
            }
            IrValue::Continuation { .. } => write!(f, "<continuation>"),
        }
    }
}

impl PartialEq for IrValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (IrValue::F32(a), IrValue::F32(b)) => a == b,
            (IrValue::F64(a), IrValue::F64(b)) => a == b,
            (IrValue::I32(a), IrValue::I32(b)) => a == b,
            (IrValue::I64(a), IrValue::I64(b)) => a == b,
            (IrValue::U64(a), IrValue::U64(b)) => a == b,
            (IrValue::Bool(a), IrValue::Bool(b)) => a == b,
            (IrValue::Tensor(da, sa), IrValue::Tensor(db, sb)) => {
                sa == sb && (Arc::ptr_eq(da, db) || *da.lock().unwrap() == *db.lock().unwrap())
            }
            (IrValue::Struct(a), IrValue::Struct(b)) => a == b,
            (IrValue::Enum(a, da), IrValue::Enum(b, db)) => a == b && da == db,
            (IrValue::Tuple(a), IrValue::Tuple(b)) => a == b,
            (IrValue::Str(a), IrValue::Str(b)) => a == b,
            (IrValue::Array(a), IrValue::Array(b)) => a == b,
            (IrValue::Closure { fn_name: a, .. }, IrValue::Closure { fn_name: b, .. }) => a == b,
            (IrValue::OptionVal(a), IrValue::OptionVal(b)) => a == b,
            (IrValue::ResultVal(a), IrValue::ResultVal(b)) => a == b,
            // Channels and atomics use pointer equality.
            (IrValue::Chan(a), IrValue::Chan(b)) => std::sync::Arc::ptr_eq(a, b),
            (IrValue::Atomic(a), IrValue::Atomic(b)) => std::sync::Arc::ptr_eq(a, b),
            (IrValue::MutCell(a), IrValue::MutCell(b)) => std::sync::Arc::ptr_eq(a, b),
            (IrValue::Unit, IrValue::Unit) => true,
            (
                IrValue::Grad {
                    value: av,
                    tangent: at,
                },
                IrValue::Grad {
                    value: bv,
                    tangent: bt,
                },
            ) => av == bv && at == bt,
            (IrValue::Sparse(a), IrValue::Sparse(b)) => a == b,
            // By value, as natively (`iris_list_eq`, `iris_map_eq`).
            (IrValue::List(a), IrValue::List(b)) => {
                Arc::ptr_eq(a, b) || *a.lock().unwrap() == *b.lock().unwrap()
            }
            (IrValue::Map(a), IrValue::Map(b)) => {
                Arc::ptr_eq(a, b) || *a.lock().unwrap() == *b.lock().unwrap()
            }
            (
                IrValue::TraitObject {
                    target_trait: t1,
                    concrete: c1,
                    data: d1,
                    ..
                },
                IrValue::TraitObject {
                    target_trait: t2,
                    concrete: c2,
                    data: d2,
                    ..
                },
            ) => {
                t1 == t2
                    && c1 == c2
                    && (Arc::ptr_eq(d1, d2) || *d1.lock().unwrap() == *d2.lock().unwrap())
            }
            (IrValue::Continuation { .. }, IrValue::Continuation { .. }) => true,
            _ => false,
        }
    }
}

/// Shared state backing a channel: a FIFO queue with a condition variable
/// so that `recv` can block efficiently instead of spinning.
#[derive(Debug)]
pub struct SharedChannel {
    pub queue: Mutex<std::collections::VecDeque<IrValue>>,
    pub not_empty: Condvar,
    pub not_full: Condvar,
    pub capacity: usize,
}

#[derive(Debug)]
pub struct TaskGroupState {
    pub handles: Vec<std::thread::JoinHandle<()>>,
    pub cancelled: bool,
}

thread_local! {
    static CURRENT_INTERP_TASK_GROUP: std::cell::RefCell<Option<Arc<Mutex<TaskGroupState>>>> =
        const { std::cell::RefCell::new(None) };
}

#[derive(Debug)]
enum TransactionSnapshot {
    List {
        target: Arc<Mutex<Vec<IrValue>>>,
        before: Vec<IrValue>,
    },
    Map {
        target: Arc<Mutex<MapStore>>,
        before: MapStore,
    },
    Atomic {
        target: Arc<Mutex<IrValue>>,
        before: IrValue,
    },
}

impl TransactionSnapshot {
    fn identity(&self) -> (u8, usize) {
        match self {
            Self::List { target, .. } => (1, Arc::as_ptr(target) as usize),
            Self::Map { target, .. } => (2, Arc::as_ptr(target) as usize),
            Self::Atomic { target, .. } => (3, Arc::as_ptr(target) as usize),
        }
    }

    fn restore(self) {
        match self {
            Self::List { target, before } => *target.lock().unwrap() = before,
            Self::Map { target, before } => *target.lock().unwrap() = before,
            Self::Atomic { target, before } => *target.lock().unwrap() = before,
        }
    }
}

#[derive(Debug, Default)]
struct TransactionFrame {
    snapshots: Vec<TransactionSnapshot>,
    staged_files: HashMap<String, String>,
}

thread_local! {
    /// Speculation is isolated per execution thread. Nested commits merge their
    /// original snapshots into the parent, so rolling the parent back still
    /// restores the state observed at the outermost begin.
    static TRANSACTIONS: std::cell::RefCell<Vec<TransactionFrame>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn transaction_begin() -> i64 {
    TRANSACTIONS.with(|frames| frames.borrow_mut().push(TransactionFrame::default()));
    1
}

fn transaction_depth() -> i64 {
    TRANSACTIONS.with(|frames| frames.borrow().len() as i64)
}

fn transaction_record(snapshot: TransactionSnapshot) {
    TRANSACTIONS.with(|frames| {
        let mut frames = frames.borrow_mut();
        let Some(frame) = frames.last_mut() else {
            return;
        };
        let identity = snapshot.identity();
        if !frame
            .snapshots
            .iter()
            .any(|saved| saved.identity() == identity)
        {
            frame.snapshots.push(snapshot);
        }
    });
}

fn transaction_record_list(target: &Arc<Mutex<Vec<IrValue>>>) {
    if transaction_depth() != 0 {
        transaction_record(TransactionSnapshot::List {
            target: target.clone(),
            before: target.lock().unwrap().clone(),
        });
    }
}

fn transaction_record_map(target: &Arc<Mutex<MapStore>>) {
    if transaction_depth() != 0 {
        transaction_record(TransactionSnapshot::Map {
            target: target.clone(),
            before: target.lock().unwrap().clone(),
        });
    }
}

fn transaction_record_atomic(target: &Arc<Mutex<IrValue>>) {
    if transaction_depth() != 0 {
        transaction_record(TransactionSnapshot::Atomic {
            target: target.clone(),
            before: target.lock().unwrap().clone(),
        });
    }
}

fn transaction_stage_file(path: String, contents: String) -> bool {
    TRANSACTIONS.with(|frames| {
        let mut frames = frames.borrow_mut();
        let Some(frame) = frames.last_mut() else {
            return false;
        };
        frame.staged_files.insert(path, contents);
        true
    })
}

fn transaction_read_file(path: &str) -> Option<String> {
    TRANSACTIONS.with(|frames| {
        frames
            .borrow()
            .iter()
            .rev()
            .find_map(|frame| frame.staged_files.get(path).cloned())
    })
}

/// The text of a file, as the native `iris_file_read_all` gives it.
fn read_text_file(path: &str) -> std::io::Result<String> {
    let bytes = std::fs::read(path)?;
    if bytes.contains(&0) {
        return Err(std::io::Error::other(
            "the file is not text: it holds a zero byte (use file_read_bytes)",
        ));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Copies a file byte for byte; the answers of the native `iris_fs_copy`.
fn copy_file_bytes(from: &str, to: &str) -> Result<i64, InterpError> {
    security::check_fs_read(from)?;
    let bytes = match transaction_read_file(from) {
        Some(text) => text.into_bytes(),
        None => match std::fs::read(from) {
            Ok(bytes) => bytes,
            Err(_) => return Ok(1),
        },
    };
    security::check_fs_write_bytes(to, bytes.len() as u64)?;
    if transaction_depth() != 0 {
        return Ok(match String::from_utf8(bytes) {
            Ok(text) if !text.contains('\0') => {
                transaction_stage_file(to.to_owned(), text);
                0
            }
            _ => 3,
        });
    }
    Ok(if std::fs::write(to, &bytes).is_ok() {
        0
    } else {
        2
    })
}

/// Whether something is at `path`, and whether it is a folder.
fn path_state(path: &str) -> std::io::Result<Option<bool>> {
    match std::fs::symlink_metadata(path) {
        Ok(found) => {
            #[cfg(windows)]
            let folder = {
                // A link to a folder is a folder there, too.
                use std::os::windows::fs::MetadataExt;
                found.file_attributes() & 0x10 != 0
            };
            #[cfg(not(windows))]
            let folder = found.is_dir();
            Ok(Some(folder))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Tries again for about two seconds while somebody has the file open.
fn while_in_use(mut action: impl FnMut() -> std::io::Result<()>) -> std::io::Result<()> {
    let mut wait = 1;
    loop {
        match action() {
            // Sharing violation, lock violation.
            Err(e)
                if cfg!(windows) && wait <= 1024 && matches!(e.raw_os_error(), Some(32 | 33)) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(wait));
                wait *= 2;
            }
            done => return done,
        }
    }
}

/// Deletes a file; the answers of the native `iris_fs_delete`.
fn delete_file(path: &str) -> Result<i64, InterpError> {
    security::check_fs_write(path)?;
    if transaction_depth() != 0 {
        return Ok(4);
    }
    Ok(match path_state(path) {
        Err(_) => 3,
        Ok(None) => 1,
        Ok(Some(true)) => 2,
        Ok(Some(false)) => match while_in_use(|| std::fs::remove_file(path)) {
            Ok(()) => 0,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 1,
            Err(_) => 3,
        },
    })
}

/// Moves a file to where nothing is, in one step.
fn move_to_free_place(from: &str, to: &str) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};
        let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let (from, to) = (wide(from), wide(to));
        // SAFETY: both texts end with a zero and live through the call.
        match unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } {
            0 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        }
    }
    #[cfg(not(windows))]
    {
        use std::io::ErrorKind::{AlreadyExists, CrossesDevices, NotFound, PermissionDenied};
        match std::fs::hard_link(from, to) {
            Ok(()) => std::fs::remove_file(from).inspect_err(|_| {
                let _ = std::fs::remove_file(to);
            }),
            Err(e)
                if matches!(e.kind(), AlreadyExists | CrossesDevices | NotFound)
                    || (e.kind() == PermissionDenied && e.raw_os_error() == Some(libc::EACCES)) =>
            {
                Err(e)
            }
            // A disk without second names.
            Err(_) if matches!(path_state(to), Ok(None)) => std::fs::rename(from, to),
            Err(_) => Err(AlreadyExists.into()),
        }
    }
}

/// Moves a file; the answers of the native `iris_fs_move`.
fn move_file(from: &str, to: &str, replace: bool) -> Result<i64, InterpError> {
    security::check_fs_read(from)?;
    security::check_fs_write(from)?;
    security::check_fs_write(to)?;
    if transaction_depth() != 0 {
        return Ok(5);
    }
    match path_state(from) {
        Err(_) => return Ok(4),
        Ok(None) => return Ok(1),
        Ok(Some(true)) => return Ok(2),
        Ok(Some(false)) => {}
    }
    match path_state(to) {
        Err(_) => return Ok(4),
        Ok(Some(true)) => return Ok(2),
        Ok(_) => {}
    }
    let moved = if replace {
        crate::tx_journal::replace_file(from.as_ref(), to.as_ref())
    } else {
        while_in_use(|| move_to_free_place(from, to))
    };
    Ok(match moved {
        Ok(()) => 0,
        Err(e) if !replace && e.kind() == std::io::ErrorKind::AlreadyExists => 3,
        Err(_) => 4,
    })
}

/// Minutes ahead of UTC in this computer's time zone; the answers of the
/// native `iris_time_zone_minutes`.
// The types of C are `i64` on some systems only.
#[allow(clippy::unnecessary_cast)]
fn time_zone_minutes(epoch_s: i64) -> i64 {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
        use windows_sys::Win32::System::Time::{
            FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTimeEx,
        };
        // Hundreds of nanoseconds since 1601; the calendar begins there.
        let ticks = (epoch_s.clamp(-11_644_387_200, 253_402_214_400) + 11_644_473_600) * 10_000_000;
        let utc = FILETIME {
            dwLowDateTime: ticks as u32,
            dwHighDateTime: (ticks >> 32) as u32,
        };
        // SAFETY: plain numbers, for which zero is a value.
        let (mut day, mut local): (SYSTEMTIME, SYSTEMTIME) =
            unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
        let mut there = utc;
        // SAFETY: every pointer is to a local value; null is the zone in use.
        let known = unsafe {
            FileTimeToSystemTime(&utc, &mut day) != 0
                && SystemTimeToTzSpecificLocalTimeEx(std::ptr::null(), &day, &mut local) != 0
                && SystemTimeToFileTime(&local, &mut there) != 0
        };
        let shown = (i64::from(there.dwHighDateTime) << 32) | i64::from(there.dwLowDateTime);
        if known {
            (shown - ticks) / 600_000_000
        } else {
            0
        }
    }
    #[cfg(unix)]
    {
        extern "C" {
            fn tzset();
        }
        let t = epoch_s as libc::time_t;
        // SAFETY: `tm` is plain data that `localtime_r` fills.
        unsafe {
            let mut local: libc::tm = std::mem::zeroed();
            tzset();
            if libc::localtime_r(&t, &mut local).is_null() {
                0
            } else {
                local.tm_gmtoff as i64 / 60
            }
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = epoch_s;
        0
    }
}

/// The answers of the native `iris_fs_text_state`, and 3 for a file that is
/// not UTF-8, whose bytes a string of the interpreter cannot hold.
fn text_file_state(path: &str) -> Result<i64, InterpError> {
    security::check_fs_read(path)?;
    if transaction_read_file(path).is_some() {
        return Ok(0);
    }
    Ok(match std::fs::read(path) {
        Ok(bytes) if std::str::from_utf8(&bytes).is_ok() => 0,
        Ok(_) => 3,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 1,
        Err(_) => 2,
    })
}

/// Gives a file new contents in one step, as the native `iris_fs_put_text`.
fn put_text_file(path: &str, text: &str) -> Result<i64, InterpError> {
    security::check_fs_write_bytes(path, text.len() as u64)?;
    if transaction_stage_file(path.to_owned(), text.to_owned()) {
        return Ok(1);
    }
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.into());
    let staged = [(target, text.as_bytes().to_vec())];
    Ok(crate::tx_journal::commit_staged_files(&staged)
        .is_ok()
        .into())
}

fn transaction_rollback() -> i64 {
    TRANSACTIONS.with(|frames| {
        let Some(frame) = frames.borrow_mut().pop() else {
            return 0;
        };
        for snapshot in frame.snapshots.into_iter().rev() {
            snapshot.restore();
        }
        1
    })
}

fn transaction_restore_snapshots(snapshots: Vec<TransactionSnapshot>) {
    for snapshot in snapshots.into_iter().rev() {
        snapshot.restore();
    }
}

fn transaction_commit() -> i64 {
    TRANSACTIONS.with(|frames| {
        let mut frames = frames.borrow_mut();
        let Some(mut frame) = frames.pop() else {
            return 0;
        };
        if let Some(parent) = frames.last_mut() {
            for snapshot in frame.snapshots.drain(..) {
                let identity = snapshot.identity();
                if !parent
                    .snapshots
                    .iter()
                    .any(|saved| saved.identity() == identity)
                {
                    parent.snapshots.push(snapshot);
                }
            }
            parent.staged_files.extend(frame.staged_files);
            return 1;
        }

        let mut staged: Vec<(std::path::PathBuf, Vec<u8>)> = frame
            .staged_files
            .into_iter()
            .map(|(path, contents)| (std::path::PathBuf::from(path), contents.into_bytes()))
            .collect();
        staged.sort_by(|a, b| a.0.cmp(&b.0));
        match crate::tx_journal::commit_staged_files(&staged) {
            Ok(()) => 1,
            Err(_) => {
                transaction_restore_snapshots(frame.snapshots);
                0
            }
        }
    })
}

/// Observe shared containers directly so a weak handle does not prolong
/// their lifetime. Value types have no shared identity in the interpreter.
#[derive(Debug, Clone)]
pub enum WeakTarget {
    List(std::sync::Weak<Mutex<Vec<IrValue>>>),
    Map(std::sync::Weak<Mutex<MapStore>>),
    Snapshot(Arc<IrValue>),
}

impl WeakTarget {
    fn upgrade(&self) -> Option<IrValue> {
        match self {
            Self::List(target) => target.upgrade().map(IrValue::List),
            Self::Map(target) => target.upgrade().map(IrValue::Map),
            Self::Snapshot(value) => Some((**value).clone()),
        }
    }
}

/// Interpreter execution options.
#[derive(Debug, Clone, Copy)]
pub struct InterpOptions {
    /// Maximum number of block-execution steps before aborting (default: 1 000 000).
    pub max_steps: usize,
    /// Maximum call-stack depth before aborting (default: 500).
    pub max_depth: usize,
}

impl Default for InterpOptions {
    fn default() -> Self {
        Self {
            max_steps: 1_000_000,
            max_depth: 500,
        }
    }
}

/// Evaluates `func` with the given `args`, returning its return values.
///
/// Call instructions that refer to other functions will fail with
/// `InterpError::Unsupported`. Use `eval_function_in_module` if you need
/// cross-function calls.
pub fn eval_function(func: &IrFunction, args: &[IrValue]) -> Result<Vec<IrValue>, InterpError> {
    let mut interp = Interpreter::new(None, InterpOptions::default(), 0);
    interp.run_program(func, args)
}

/// What `handle { .. } with { .. }` installs.
pub struct HandlerFrame {
    /// The arms, each with the closure it was given, if any.
    arms: Vec<(HandlerArm, Option<IrValue>)>,
    outer: Handlers,
}

/// The handlers in force, innermost first.
pub type Handlers = Option<Arc<HandlerFrame>>;

thread_local! {
    static HANDLERS: std::cell::RefCell<Handlers> = const { std::cell::RefCell::new(None) };
}

// ---------------------------------------------------------------------------
// Captured program output
// ---------------------------------------------------------------------------
//
// `--emit eval` must return the same string whether a program ran natively or was
// interpreted. The native path returns the child process's stdout, which is the
// printed output followed by the return value. The interpreter wrote prints
// straight to this process's stdout, so callers received only the return value —
// which is why an interpreted run of a correct program could return "0" while the
// expected text appeared on the terminal instead.
//
// The sink is thread-local so parallel test threads cannot interleave into one
// another's buffers. Output printed from `spawn`ed interpreter threads is not
// captured: it has no deterministic position in the stream anyway, and still goes
// to stdout.
/// Where the program's output is kept instead of going to stdout. The threads
/// it starts share it, so that lines keep their order.
#[derive(Clone)]
struct Kept {
    text: Arc<Mutex<String>>,
    /// The debugger's: its stdout carries framed messages, and must never get
    /// a line of the program.
    trace: bool,
}

thread_local! {
    static KEPT_OUTPUT: std::cell::RefCell<Option<Kept>> = const { std::cell::RefCell::new(None) };
}

/// Set by the command line: a prompt has to be seen before its answer is typed,
/// and what a server says while it runs.
static PRINT_AT_ONCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Lets programs print to stdout as they run, where
/// `eval_function_in_module_opts_capturing` would return their output.
pub fn print_at_once() {
    PRINT_AT_ONCE.store(true, Ordering::Relaxed);
}

/// Emit one line of program output.
fn emit_line(line: &str) {
    if let Some(kept) = KEPT_OUTPUT.with_borrow(Clone::clone) {
        let mut text = lock_ignoring_poison(&kept.text);
        text.push_str(line);
        text.push('\n');
    } else {
        println!("{line}");
    }
}

/// Text with no line break (a terminal escape, a prompt), through the same
/// place as `emit_line`, so it keeps its place among the program's lines.
fn emit_text(text: &str) {
    if let Some(kept) = KEPT_OUTPUT.with_borrow(Clone::clone) {
        lock_ignoring_poison(&kept.text).push_str(text);
    } else {
        use std::io::Write;
        print!("{text}");
        let _ = std::io::stdout().flush();
    }
}

/// Bytes, as they are, after what was printed so far. False when they cannot
/// be written.
fn emit_bytes(bytes: &[u8]) -> bool {
    use std::io::Write;
    if let Some(kept) = KEPT_OUTPUT.with_borrow(Clone::clone) {
        if kept.trace {
            emit_text(&String::from_utf8_lossy(bytes));
            return true;
        }
    }
    release_output();
    let mut out = std::io::stdout().lock();
    out.write_all(bytes).and_then(|()| out.flush()).is_ok()
}

/// A `list<u8>` of these bytes.
fn byte_list(bytes: &[u8]) -> IrValue {
    IrValue::List(Arc::new(Mutex::new(
        bytes.iter().map(|b| IrValue::I64(i64::from(*b))).collect(),
    )))
}

fn bytes_arg(value: &IrValue) -> Result<Vec<u8>, InterpError> {
    let IrValue::List(items) = value else {
        return Err(InterpError::TypeError {
            detail: format!("a list of bytes was expected, not {value:?}"),
        });
    };
    let items = lock_ignoring_poison(items);
    Ok(items.iter().map(|item| i64_arg(item) as u8).collect())
}

/// What the program printed so far goes out, before another program prints or
/// this one ends.
fn release_output() {
    use std::io::Write;
    if let Some(kept) = KEPT_OUTPUT.with_borrow(Clone::clone) {
        if kept.trace {
            return;
        }
        print!("{}", std::mem::take(&mut *lock_ignoring_poison(&kept.text)));
    }
    let _ = std::io::stdout().flush();
}

/// Ends the process, as the program asked, once what it has printed is out:
/// captured lines were lost with it.
fn exit_program(code: i32) -> ! {
    release_output();
    if let Err(e) = crate::profiler::finish() {
        eprintln!("error: {e}");
    }
    std::process::exit(code)
}

/// Like `eval_function_in_module_opts`, but captures printed output instead of
/// letting it escape to stdout.
///
/// Returns the captured text alongside the result so a caller can reproduce the
/// native path's output shape. The captured buffer is returned even when
/// evaluation fails, since partial output is often what explains the failure.
pub fn eval_function_in_module_opts_capturing(
    module: &IrModule,
    func: &IrFunction,
    args: &[IrValue],
    opts: InterpOptions,
) -> (Result<Vec<IrValue>, InterpError>, String) {
    let kept = (!PRINT_AT_ONCE.load(Ordering::Relaxed)).then(|| Kept {
        text: Arc::default(),
        trace: false,
    });
    let previous = KEPT_OUTPUT.replace(kept.clone());
    let mut interp = Interpreter::new(Some(module), opts, 0);
    let result = interp.run_program(func, args);
    KEPT_OUTPUT.set(previous);
    let captured = kept.map(|kept| std::mem::take(&mut *lock_ignoring_poison(&kept.text)));
    (result, captured.unwrap_or_default())
}

/// Like `eval_function` but with access to a full module for cross-function calls.
pub fn eval_function_in_module(
    module: &IrModule,
    func: &IrFunction,
    args: &[IrValue],
) -> Result<Vec<IrValue>, InterpError> {
    let mut interp = Interpreter::new(Some(module), InterpOptions::default(), 0);
    interp.run_program(func, args)
}

/// Like `eval_function_in_module` but accepts custom execution limits.
pub fn eval_function_in_module_opts(
    module: &IrModule,
    func: &IrFunction,
    args: &[IrValue],
    opts: InterpOptions,
) -> Result<Vec<IrValue>, InterpError> {
    let mut interp = Interpreter::new(Some(module), opts, 0);
    interp.run_program(func, args)
}

/// Runs the first zero-argument function in `module`, collecting a trace of
/// executed statements for use by the debugger.
///
/// Each [`crate::debugger::TraceEntry`] records the function name, source
/// position (from the function's `span_table`), and a snapshot of named values.
///
/// Functions without span information fall back to the start of the file.
pub fn collect_trace(
    module: &IrModule,
    source: &str,
    out: std::rc::Rc<std::cell::RefCell<Vec<crate::debugger::TraceEntry>>>,
) -> Result<(), InterpError> {
    collect_trace_function(module, source, None, out)
}

/// Runs a named zero-argument function, or the normal program entry point when
/// `entry_function` is absent, while collecting a source-level execution trace.
pub fn collect_trace_function(
    module: &IrModule,
    source: &str,
    entry_function: Option<&str>,
    out: std::rc::Rc<std::cell::RefCell<Vec<crate::debugger::TraceEntry>>>,
) -> Result<(), InterpError> {
    run_trace(module, source, entry_function, out).map(|_| ())
}

/// Capture the program separately from the DAP transport, including partial
/// output when an assertion or another interpreter instruction fails.
pub(crate) fn trace_with_output(
    module: &IrModule,
    source: &str,
    entry_function: Option<&str>,
    out: std::rc::Rc<std::cell::RefCell<Vec<crate::debugger::TraceEntry>>>,
) -> (Result<i32, InterpError>, String) {
    let buffer = Arc::new(Mutex::new(String::new()));
    let previous = KEPT_OUTPUT.replace(Some(Kept {
        text: Arc::clone(&buffer),
        trace: true,
    }));
    let result = run_trace(module, source, entry_function, out);
    KEPT_OUTPUT.set(previous);
    reset_program_state(module);
    let output = std::mem::take(&mut *lock_ignoring_poison(&buffer));
    (result, output)
}

fn run_trace(
    module: &IrModule,
    source: &str,
    entry_function: Option<&str>,
    out: std::rc::Rc<std::cell::RefCell<Vec<crate::debugger::TraceEntry>>>,
) -> Result<i32, InterpError> {
    use crate::debugger::TraceEntry;

    let func = if let Some(entry) = entry_function {
        module
            .functions()
            .iter()
            .find(|function| function.name == entry && function.params.is_empty())
            .ok_or_else(|| InterpError::Unsupported {
                detail: format!("no zero-argument function named '{}' for debugging", entry),
            })?
    } else {
        module
            .functions()
            .iter()
            .find(|function| function.name == "main" && function.params.is_empty())
            .or_else(|| {
                module
                    .functions()
                    .iter()
                    .find(|function| function.params.is_empty())
            })
            .ok_or_else(|| InterpError::Unsupported {
                detail: "no zero-argument function for trace collection".into(),
            })?
    };

    // Run the program with trace collection enabled.
    let opts = InterpOptions::default();
    let mut interp = Interpreter::new(Some(module), opts, 0);
    interp.trace_out = Some(std::rc::Rc::clone(&out));
    interp.trace_func = func.name.clone();
    interp.trace_source = module.source.clone().or_else(|| {
        Some(Arc::new(crate::ir::module::SourceLines::new(
            "debug", source,
        )))
    });
    let values = interp.run_program(func, &[])?;

    // Ensure at least one trace entry exists so the session is non-empty.
    if out.borrow().is_empty() {
        out.borrow_mut().push(TraceEntry {
            func_name: func.name.clone(),
            source_id: 0,
            stdout_len: 0,
            line: 1,
            column: 1,
            variables: Vec::new(),
            depth: 0,
        });
    }

    // Match the native test wrapper for explicitly selected tests.
    let is_test = func.name.starts_with("test_");
    Ok(match values.first() {
        Some(IrValue::I64(n)) if is_test => i32::from(*n != 0),
        Some(IrValue::I32(n)) if is_test => i32::from(*n != 0),
        Some(IrValue::I64(n)) => *n as i32,
        Some(IrValue::U64(n)) => *n as i32,
        Some(IrValue::I32(n)) => *n,
        Some(IrValue::Bool(false)) if is_test => 1,
        Some(IrValue::Bool(_) | IrValue::Unit) | None => 0,
        _ if is_test => 2,
        _ => 0,
    })
}

// ---------------------------------------------------------------------------
// Interpreter state
// ---------------------------------------------------------------------------

/// A function frame's SSA values, indexed by `ValueId`. Value ids are small
/// dense integers, so a vector serves where a `HashMap` made every operand
/// read and every result write hash its key.
#[derive(Default)]
struct ValueStore {
    slots: Vec<Option<IrValue>>,
}

impl ValueStore {
    fn get(&self, id: &ValueId) -> Option<&IrValue> {
        self.slots.get(id.0 as usize).and_then(Option::as_ref)
    }

    fn insert(&mut self, id: ValueId, value: IrValue) -> Option<IrValue> {
        let index = id.0 as usize;
        if index >= self.slots.len() {
            self.slots.resize_with(index + 1, || None);
        }
        self.slots[index].replace(value)
    }
}

pub(crate) struct Interpreter<'m> {
    values: ValueStore,
    module: Option<&'m IrModule>,
    /// The module's functions as `fast` has translated them; none for a
    /// function that is run while its module is still being made.
    plans: Option<Arc<fast::Plans>>,
    opts: InterpOptions,
    /// Current call-stack depth (0 = top-level).
    depth: usize,
    /// Optional trace output buffer (populated by the debugger).
    trace_out: Option<std::rc::Rc<std::cell::RefCell<Vec<crate::debugger::TraceEntry>>>>,
    /// Name of the function being traced (used in TraceEntry.func_name).
    trace_func: String,
    /// Source text for byte-offset → line/col conversion.
    trace_source: Option<Arc<crate::ir::module::SourceLines>>,
    /// Gradient accumulator for reverse-mode AD (populated by Backward).
    tape_grads: HashMap<u64, f64>,
    /// Tensor reverse-mode gradients, keyed by self-contained tape node id.
    tensor_tape_grads: HashMap<u64, Vec<f32>>,
    /// Associates SSA values with their self-contained tape nodes.  Hand-built
    /// IR may name an ordinary primal value as a TapeRecord parent and later
    /// request TapeGrad for that same value, while lowered IR commonly passes
    /// TapeNode values directly.  Keeping this per-frame alias table supports
    /// both forms without using frame-local ValueIds inside the graph itself.
    tape_nodes: HashMap<ValueId, IrValue>,
    /// Byte offset of the most-recently executed instruction (for error location).
    last_byte: Option<u32>,
    /// The instruction executing: (block, index). Its source position is
    /// looked up only when an error is reported, not on every instruction.
    pos: (u32, usize),
    /// `last_byte` was set by the failing instruction itself (a `panic`
    /// carries its own position) and must not be recomputed from `pos`.
    span_pinned: bool,
    /// Reused for branch arguments, which must all be read before any block
    /// parameter is written (a loop can swap two variables).
    arg_scratch: Vec<IrValue>,
    /// Name of the function currently executing (for error location).
    cur_func: String,
    /// Whether `iris profile` measures this run.
    measured: bool,
    /// Active structured lexical blocks (`{ ... }`) in this frame. The
    /// interpreter pushes on `EnterBlock` and pops on `ExitBlock`, giving the
    /// block construct a real runtime presence instead of being erased during
    /// lowering.
    block_scopes: Vec<ScopeId>,
}

/// The source position of the instruction at `pos`, or of the nearest one
/// before it in the same block that has one.
fn span_at_or_before(func: &IrFunction, pos: (u32, usize)) -> Option<u32> {
    (0..=pos.1).rev().find_map(|i| {
        func.error_span(pos.0, i)
            .or_else(|| func.get_instr_span(pos.0, i))
    })
}

impl<'m> Interpreter<'m> {
    pub(crate) fn new(module: Option<&'m IrModule>, opts: InterpOptions, depth: usize) -> Self {
        Self {
            values: ValueStore::default(),
            module,
            plans: fast::here(),
            opts,
            depth,
            trace_out: None,
            trace_func: String::new(),
            trace_source: None,
            tape_grads: HashMap::new(),
            tensor_tape_grads: HashMap::new(),
            tape_nodes: HashMap::new(),
            last_byte: None,
            pos: (0, 0),
            span_pinned: false,
            arg_scratch: Vec::new(),
            cur_func: String::new(),
            measured: crate::profiler::active(),
            block_scopes: Vec::new(),
        }
    }

    /// Enter a structured lexical block pushed by `IrInstr::EnterBlock`.
    fn enter_block(&mut self, scope: ScopeId) {
        self.block_scopes.push(scope);
    }

    /// Leave the matching structured block. Structured exits (`break`,
    /// `continue`, `return`) can jump out of several nested blocks, so unwind
    /// to and including the matching `EnterBlock` rather than requiring the
    /// top of stack to match exactly.
    fn exit_block(&mut self, scope: ScopeId) -> Result<(), InterpError> {
        if let Some(pos) = self.block_scopes.iter().rposition(|s| *s == scope) {
            self.block_scopes.truncate(pos);
            Ok(())
        } else if self.cur_func.starts_with(crate::lower::ASYNC_POLL_PREFIX) {
            // A block that waits is entered by one run of an async function
            // and left by another.
            Ok(())
        } else {
            Err(InterpError::UnmatchedExitBlock { scope: scope.0 })
        }
    }

    fn string(&self, value: ValueId) -> Result<String, InterpError> {
        match self.get(value)? {
            IrValue::Str(s) => Ok(s),
            other => Ok(other.to_string()),
        }
    }

    /// The handle of a database; 0 is never an open one.
    fn database(&self, handle: ValueId) -> Result<i64, InterpError> {
        Ok(match self.get(handle)? {
            IrValue::I64(handle) => handle,
            _ => 0,
        })
    }

    /// Wraps `e` with `InterpError::Located` if a source span is available.
    fn located(&self, e: InterpError) -> InterpError {
        if let Some(byte) = self.last_byte {
            InterpError::Located {
                inner: Box::new(e),
                byte,
                byte_end: None,
                func: self.cur_func.clone(),
            }
        } else {
            e
        }
    }

    /// `array` is `now`, and so is the cell it was read from, and the array
    /// lent to that cell.
    fn array_changed(
        &mut self,
        array: ValueId,
        now: IrValue,
        from: &HashMap<ValueId, ValueId>,
    ) -> Result<(), InterpError> {
        let mut at = Some(array);
        while let Some(id) = at {
            match self.values.get(&id) {
                Some(IrValue::MutCell(cell)) => *cell.lock().unwrap() = now.clone(),
                _ => {
                    self.values.insert(id, now.clone());
                }
            }
            at = from.get(&id).copied();
        }
        Ok(())
    }

    pub(crate) fn run(
        &mut self,
        func: &IrFunction,
        entry_args: &[IrValue],
    ) -> Result<Vec<IrValue>, InterpError> {
        self.cur_func = func.name.clone();
        self.span_pinned = false;
        // A program that failed leaves the handlers it had installed.
        if self.depth == 0 {
            HANDLERS.set(None);
        }
        // The caller's frame locates this: it is the call that failed.
        if self.depth > self.opts.max_depth {
            return Err(InterpError::StackOverflow {
                limit: self.opts.max_depth,
            });
        }
        if self.measured {
            crate::profiler::measure(|p| p.enter_function(&func.name));
        }
        let result = self.run_inner(func, entry_args);
        if self.measured {
            crate::profiler::measure(|p| {
                p.exit_function(&func.name);
            });
        }
        match result {
            Ok(values) => Ok(values),
            Err(e) => {
                // Located already, by the frame it failed in.
                if matches!(e, InterpError::Located { .. }) {
                    return Err(e);
                }
                if !self.span_pinned {
                    if let Some(byte) = span_at_or_before(func, self.pos) {
                        self.last_byte = Some(byte);
                    }
                }
                // A failure inside the standard library is reported where
                // it was called, as natively: the caller's frame locates it.
                let in_stdlib = self.last_byte.is_some_and(|byte| {
                    self.module
                        .and_then(|m| m.source.as_deref())
                        .is_some_and(|src| src.locate(byte).is_none())
                });
                if in_stdlib {
                    return Err(e);
                }
                Err(self.located(e))
            }
        }
    }

    /// Runs `func` as a program, with the threads it starts.
    pub(crate) fn run_program(
        &mut self,
        func: &IrFunction,
        args: &[IrValue],
    ) -> Result<Vec<IrValue>, InterpError> {
        let state = self
            .module
            .filter(|_| func.name != crate::ir::module::STATE_INIT_FN);
        let _plans = fast::Running::new(self.module);
        self.plans = fast::here();
        threads::run_program(|| {
            // First, as in native code. Later, several threads could be the
            // first to use it.
            if let Some(module) = state {
                ready_state(module, self.opts)?;
            }
            self.run(func, args)
        })
    }

    pub(crate) fn run_inner(
        &mut self,
        func: &IrFunction,
        entry_args: &[IrValue],
    ) -> Result<Vec<IrValue>, InterpError> {
        // Bind entry block params to function arguments.
        let entry = func.entry_block();
        for (param, arg) in entry.params.iter().zip(entry_args.iter()) {
            self.values.insert(param.id, arg.clone());
            if matches!(arg, IrValue::TapeNode { .. }) {
                self.tape_nodes.insert(param.id, arg.clone());
            }
        }

        let mut current = BlockId(0);
        let mut steps = 0usize;
        // A CellLoad snapshots an array. Keep its origin so an &mut [T]
        // parameter can write through it without aliasing ordinary copies.
        // Likewise a `&mut [T]` kept in a cell is still the array it was
        // made from.
        let mut array_from: HashMap<ValueId, ValueId> = HashMap::new();

        // Track the latest executed binding, including reassignments and
        // loop parameters. Value IDs alone do not indicate execution order.
        let mut bindings = std::collections::BTreeMap::new();
        let mut quick = fast::Frame::new(self, func);
        // The instruction of the block to go on with.
        let mut at = 0;
        'blocks: loop {
            if let Some(frame) = &mut quick {
                match frame.run(self, &mut current, &mut at, &mut steps)? {
                    fast::Back::Returned(value) => return Ok(vec![value]),
                    fast::Back::Other => {}
                    fast::Back::GaveUp => quick = None,
                }
            }
            threads::go_on()?;
            let block = func
                .block(current)
                .ok_or(InterpError::UndefinedValue { id: current.0 })?;
            let first = std::mem::take(&mut at);

            for (instr_idx, instr) in block.instrs.iter().enumerate().skip(first) {
                if instr_idx > first && quick.is_some() {
                    at = instr_idx;
                    continue 'blocks;
                }
                steps += 1;
                let left = STEPS_LEFT.get();
                if left != usize::MAX {
                    if left == 0 {
                        return Err(InterpError::Panic {
                            msg: "it took more steps than allowed".into(),
                        });
                    }
                    STEPS_LEFT.set(left - 1);
                }
                if self.measured {
                    crate::profiler::measure(|p| p.record_instruction());
                }
                if steps > self.opts.max_steps {
                    if threads::main_has_ended() {
                        return Err(InterpError::ProgramOver);
                    }
                    return Err(InterpError::Unsupported {
                        detail: format!(
                            "exceeded step limit of {} (infinite loop?); use --max-steps to increase",
                            self.opts.max_steps
                        ),
                    });
                }

                // Where we are, for error reporting. The source position is
                // looked up from this only if an error occurs: a span lookup
                // on every instruction was a measurable share of run time.
                self.pos = (current.0, instr_idx);

                if let Some(ref trace) = self.trace_out {
                    if instr_idx == 0 {
                        for param in &block.params {
                            // Only the names of the program, and not where a `for` over
                            // a list is or what an `if` gave.
                            let made_here = |n: &str| {
                                n.starts_with("__") || matches!(n, "if_result" | "when_result")
                            };
                            if let Some(name) = param.name.as_ref().filter(|n| !made_here(n)) {
                                bindings.insert(name, param.id);
                            }
                            // `val half = if ..`: the value of the `if` has a name.
                            if let Some(name) = func.value_names.get(&param.id) {
                                bindings.insert(name, param.id);
                            }
                        }
                    }
                    let location = func
                        .debug_span(current.0, instr_idx)
                        .and_then(|byte| self.trace_source.as_ref()?.locate(byte));
                    if let Some((source_id, line, column)) = location {
                        let mut entries = trace.borrow_mut();
                        // A single source line can lower to many instructions.
                        let repeated = entries.last().is_some_and(|prev| {
                            prev.source_id == source_id
                                && prev.line == line
                                && prev.depth == self.depth as u32
                                && prev.func_name == self.trace_func
                        });
                        if !repeated {
                            let variables = bindings
                                .iter()
                                .filter_map(|(name, id)| {
                                    Some(((*name).clone(), self.values.get(id)?.to_string()))
                                })
                                .collect();
                            let stdout_len = KEPT_OUTPUT.with_borrow(|kept| {
                                kept.as_ref()
                                    .map_or(0, |kept| lock_ignoring_poison(&kept.text).len())
                            });
                            entries.push(crate::debugger::TraceEntry {
                                func_name: self.trace_func.clone(),
                                source_id,
                                line,
                                column,
                                variables,
                                stdout_len,
                                depth: self.depth as u32,
                            });
                        }
                    }
                    // The current instruction has not executed yet. Make its
                    // result visible starting with the next snapshot.
                    if let Some(id) = instr.result() {
                        if let Some(name) = func.value_names.get(&id) {
                            bindings.insert(name, id);
                        }
                    }
                }

                // A loop executes the same SSA instruction (and therefore
                // the same result ValueId) more than once.  Drop any tape
                // alias left by the preceding iteration before computing
                // the new result; TapeRecord installs the new association
                // after it has captured its parents.
                if !self.tape_nodes.is_empty() {
                    if let Some(result) = instr.result() {
                        self.tape_nodes.remove(&result);
                    }
                }

                match instr {
                    IrInstr::ConstFloat { result, value, ty } => {
                        let v = match ty {
                            IrType::Scalar(DType::F32) => IrValue::F32(*value as f32),
                            IrType::Scalar(DType::F64) => IrValue::F64(*value),
                            _ => {
                                return Err(InterpError::TypeError {
                                    detail: format!("ConstFloat with type {}", ty),
                                })
                            }
                        };
                        self.values.insert(*result, v);
                    }

                    IrInstr::ConstInt { result, value, ty } => {
                        let v = match ty {
                            IrType::Scalar(d) if d.is_integer() => {
                                IrValue::of_int(*d, ints::wrap(*d, i128::from(*value)))
                            }
                            _ => {
                                return Err(InterpError::TypeError {
                                    detail: format!("ConstInt with type {}", ty),
                                })
                            }
                        };
                        self.values.insert(*result, v);
                    }

                    IrInstr::ConstBool { result, value } => {
                        self.values.insert(*result, IrValue::Bool(*value));
                    }

                    IrInstr::BinOp {
                        result,
                        op,
                        lhs,
                        rhs,
                        ty,
                    } => {
                        let lv = self.get(*lhs)?;
                        let rv = self.get(*rhs)?;
                        let res = eval_binop(*op, &lv, &rv, scalar_type(ty))?;
                        self.values.insert(*result, res);
                    }

                    IrInstr::UnaryOp {
                        result,
                        op,
                        operand,
                        ty,
                    } => {
                        let v = self.get(*operand)?;
                        let res = eval_unary(*op, &v, scalar_type(ty))?;
                        self.values.insert(*result, res);
                    }

                    IrInstr::Cast {
                        result,
                        operand,
                        to_ty,
                        ..
                    } => {
                        let v = self.get(*operand)?;
                        let res = eval_cast(&v, to_ty)?;
                        self.values.insert(*result, res);
                    }

                    IrInstr::Load {
                        result,
                        tensor,
                        indices,
                        result_ty,
                    } => {
                        let tv = tensor_of(self.get(*tensor)?);
                        let flat = self.compute_flat_index(&tv, indices)?;
                        if let IrValue::Tensor(data, _) = tv {
                            // Stored as `f32`; read as the type declared.
                            let e = data.lock().unwrap()[flat];
                            let x = match result_ty {
                                IrType::Scalar(DType::F64) => IrValue::F64(e as f64),
                                IrType::Scalar(DType::I64) => IrValue::I64(e as i64),
                                _ => IrValue::F32(e),
                            };
                            self.values.insert(*result, x);
                        } else {
                            return Err(InterpError::TypeError {
                                detail: "load from non-tensor".into(),
                            });
                        }
                    }

                    IrInstr::Store {
                        tensor,
                        indices,
                        value,
                    } => {
                        let tv = tensor_of(self.get(*tensor)?);
                        let val = self.get(*value)?;
                        let flat = self.compute_flat_index(&tv, indices)?;
                        let val_f32 = to_f32_val(&val)?;
                        if let IrValue::Tensor(data, _) = tv {
                            data.lock().unwrap()[flat] = val_f32;
                        } else {
                            return Err(InterpError::TypeError {
                                detail: "store to non-tensor".into(),
                            });
                        }
                    }

                    IrInstr::TensorOp {
                        result, op, inputs, ..
                    } => match op {
                        TensorOp::Unary { op: unary_op } => {
                            if inputs.len() == 1 {
                                let tv = self.get(inputs[0])?;
                                if let IrValue::Tensor(data, shape) = tv {
                                    let data = data.lock().unwrap().clone();
                                    let new_data = data
                                        .iter()
                                        .map(|&x| apply_unary_f32(unary_op, x))
                                        .collect();
                                    self.values
                                        .insert(*result, IrValue::tensor(new_data, shape));
                                } else {
                                    return Err(InterpError::TypeError {
                                        detail: "TensorOp::Unary on non-tensor".into(),
                                    });
                                }
                            } else {
                                return Err(InterpError::Unsupported {
                                    detail: "TensorOp::Unary requires exactly 1 input".into(),
                                });
                            }
                        }
                        TensorOp::Einsum { notation } => {
                            if inputs.len() == 2 {
                                let a = self.get(inputs[0])?;
                                let b = self.get(inputs[1])?;
                                if let (
                                    IrValue::Tensor(a_data, a_shape),
                                    IrValue::Tensor(b_data, b_shape),
                                ) = (a, b)
                                {
                                    let a_data = a_data.lock().unwrap().clone();
                                    let b_data = b_data.lock().unwrap().clone();
                                    let result_val = eval_einsum(
                                        notation, &a_data, &a_shape, &b_data, &b_shape,
                                    )?;
                                    self.values.insert(*result, result_val);
                                } else {
                                    return Err(InterpError::TypeError {
                                        detail: "einsum inputs must be tensors".into(),
                                    });
                                }
                            } else if inputs.len() == 1 {
                                // Trace/diagonal einsum on single tensor
                                let a = self.get(inputs[0])?;
                                if let IrValue::Tensor(data, shape) = a {
                                    let data = data.lock().unwrap().clone();
                                    let result_val = eval_einsum_single(notation, &data, &shape)?;
                                    self.values.insert(*result, result_val);
                                } else {
                                    return Err(InterpError::TypeError {
                                        detail: "einsum input must be a tensor".into(),
                                    });
                                }
                            } else {
                                return Err(InterpError::Unsupported {
                                    detail: format!(
                                        "einsum with {} inputs not supported",
                                        inputs.len()
                                    ),
                                });
                            }
                        }
                        TensorOp::Reshape => {
                            // Reshape: takes the tensor input and the result_ty
                            // to determine the new shape
                            if !inputs.is_empty() {
                                let tv = self.get(inputs[0])?;
                                if let IrValue::Tensor(data, old_shape) = tv {
                                    let data = data.lock().unwrap().clone();
                                    // Extract new shape from result_ty or from
                                    // additional shape inputs
                                    let new_shape = if inputs.len() > 1 {
                                        // Shape provided as additional i64 inputs
                                        let mut s = Vec::new();
                                        for input in inputs.iter().skip(1) {
                                            match self.get(*input)? {
                                                IrValue::I64(n) => s.push(n as usize),
                                                IrValue::I32(n) => s.push(n as usize),
                                                IrValue::U64(n) => s.push(n as usize),
                                                _ => {
                                                    return Err(InterpError::TypeError {
                                                        detail: "reshape dimension must be integer"
                                                            .into(),
                                                    })
                                                }
                                            }
                                        }
                                        s
                                    } else {
                                        // Infer: flatten to 1D
                                        let total: usize = old_shape.iter().product();
                                        vec![total]
                                    };
                                    let new_numel: usize = new_shape.iter().product();
                                    let old_numel: usize = old_shape.iter().product();
                                    if new_numel != old_numel {
                                        return Err(InterpError::TypeError {
                                            detail: format!(
                                                "reshape: new shape {:?} has {} elements, but tensor has {}",
                                                new_shape, new_numel, old_numel
                                            ),
                                        });
                                    }
                                    self.values
                                        .insert(*result, IrValue::tensor(data, new_shape));
                                } else {
                                    return Err(InterpError::TypeError {
                                        detail: "reshape on non-tensor".into(),
                                    });
                                }
                            } else {
                                return Err(InterpError::Unsupported {
                                    detail: "reshape requires at least 1 input".into(),
                                });
                            }
                        }
                        TensorOp::Transpose { axes } => {
                            if inputs.len() == 1 {
                                let tv = self.get(inputs[0])?;
                                if let IrValue::Tensor(data, shape) = tv {
                                    let data = data.lock().unwrap().clone();
                                    let ndim = shape.len();
                                    let perm = if axes.is_empty() {
                                        // Default: reverse axes
                                        (0..ndim).rev().collect::<Vec<_>>()
                                    } else {
                                        axes.clone()
                                    };
                                    if perm.len() != ndim {
                                        return Err(InterpError::TypeError {
                                            detail: format!(
                                                "transpose: axes {:?} has {} elements, tensor has {} dims",
                                                perm, perm.len(), ndim
                                            ),
                                        });
                                    }

                                    // Compute new shape
                                    let new_shape: Vec<usize> =
                                        perm.iter().map(|&a| shape[a]).collect();
                                    let numel: usize = shape.iter().product();
                                    let mut new_data = vec![0.0f32; numel];

                                    // Compute source strides
                                    let mut src_strides = vec![1usize; ndim];
                                    for i in (0..ndim.saturating_sub(1)).rev() {
                                        src_strides[i] = src_strides[i + 1] * shape[i + 1];
                                    }
                                    // Compute dest strides
                                    let mut dst_strides = vec![1usize; ndim];
                                    for i in (0..ndim.saturating_sub(1)).rev() {
                                        dst_strides[i] = dst_strides[i + 1] * new_shape[i + 1];
                                    }

                                    let mut coords = vec![0usize; ndim];
                                    for (flat, &val) in data.iter().enumerate().take(numel) {
                                        // Decompose flat index into coords using source strides
                                        let mut rem = flat;
                                        for d in 0..ndim {
                                            coords[d] = rem / src_strides[d];
                                            rem %= src_strides[d];
                                        }
                                        // Compute destination flat index
                                        let mut dst_flat = 0;
                                        for d in 0..ndim {
                                            dst_flat += coords[perm[d]] * dst_strides[d];
                                        }
                                        new_data[dst_flat] = val;
                                    }

                                    self.values
                                        .insert(*result, IrValue::tensor(new_data, new_shape));
                                } else {
                                    return Err(InterpError::TypeError {
                                        detail: "transpose on non-tensor".into(),
                                    });
                                }
                            } else {
                                return Err(InterpError::Unsupported {
                                    detail: "transpose requires exactly 1 input".into(),
                                });
                            }
                        }
                        TensorOp::Reduce {
                            op: reduce_op,
                            axes: reduce_axes,
                            keepdims,
                        } => {
                            if inputs.len() == 1 {
                                let tv = self.get(inputs[0])?;
                                if let IrValue::Tensor(data, shape) = tv {
                                    let data = data.lock().unwrap().clone();
                                    let result_val = eval_reduce(
                                        &data,
                                        &shape,
                                        reduce_op,
                                        reduce_axes,
                                        *keepdims,
                                    )?;
                                    self.values.insert(*result, result_val);
                                } else {
                                    return Err(InterpError::TypeError {
                                        detail: "reduce on non-tensor".into(),
                                    });
                                }
                            } else {
                                return Err(InterpError::Unsupported {
                                    detail: "reduce requires exactly 1 input".into(),
                                });
                            }
                        }
                    },

                    IrInstr::Call {
                        result,
                        callee,
                        args,
                        ..
                    } => {
                        let call_args: Vec<IrValue> = args
                            .iter()
                            .map(|&v| {
                                self.values
                                    .get(&v)
                                    .cloned()
                                    .ok_or(InterpError::UndefinedValue { id: v.0 })
                            })
                            .collect::<Result<Vec<_>, _>>()?;

                        if let Some(module) = self.module {
                            if let Some(callee_func) = module.function_by_name(callee) {
                                if self.depth >= self.opts.max_depth {
                                    return Err(InterpError::StackOverflow {
                                        limit: self.opts.max_depth,
                                    });
                                }
                                let mut sub =
                                    Interpreter::new(self.module, self.opts, self.depth + 1);
                                if self.trace_out.is_some() {
                                    sub.trace_out = self.trace_out.clone();
                                    sub.trace_func = callee.to_owned();
                                    sub.trace_source = self.trace_source.clone();
                                }
                                let ret = sub.run(callee_func, &call_args)?;
                                for (param, arg) in
                                    callee_func.entry_block().params.iter().zip(args)
                                {
                                    if !matches!(param.ty, IrType::Slice { is_mut: true, .. }) {
                                        continue;
                                    }
                                    let updated = sub.get(param.id)?;
                                    // Also forward mutations through a caller's slice parameter.
                                    self.array_changed(*arg, updated, &array_from)?;
                                }
                                if let Some(r) = result {
                                    if let Some(v) = ret.into_iter().next() {
                                        self.values.insert(*r, v);
                                    } else if matches!(&callee_func.return_ty, IrType::Struct { name, fields } if name == "unit" && fields.is_empty())
                                        || matches!(&callee_func.return_ty, IrType::Tuple(fields) if fields.is_empty())
                                    {
                                        // A statement-only unit body has a bare
                                        // return, but its caller can forward ().
                                        self.values.insert(*r, IrValue::Unit);
                                    }
                                }
                            } else {
                                return Err(InterpError::Unsupported {
                                    detail: format!("undefined function '{}'", callee),
                                });
                            }
                        } else {
                            return Err(InterpError::Unsupported {
                                detail: format!("call to '{}' without module context", callee),
                            });
                        }
                    }

                    IrInstr::MakeStruct { result, fields, .. } => {
                        let field_vals: Vec<IrValue> = fields
                            .iter()
                            .map(|&v| self.get(v))
                            .collect::<Result<Vec<_>, _>>()?;
                        self.values.insert(*result, IrValue::Struct(field_vals));
                    }

                    IrInstr::GetField {
                        result,
                        base,
                        field_index,
                        ..
                    } => {
                        let sv = self.look(*base)?;
                        if let IrValue::Struct(fields) = sv {
                            let val = fields.get(*field_index).cloned().ok_or_else(|| {
                                InterpError::Unsupported {
                                    detail: format!(
                                        "field index {} out of bounds for struct with {} fields",
                                        field_index,
                                        fields.len()
                                    ),
                                }
                            })?;
                            self.values.insert(*result, val);
                        } else {
                            return Err(InterpError::TypeError {
                                detail: format!("GetField on non-struct value: {:?}", sv),
                            });
                        }
                    }

                    // ---- Trait objects: dyn Trait dispatch ----
                    IrInstr::MakeTraitObject {
                        result,
                        value,
                        target_trait,
                        concrete_ty,
                        ..
                    } => {
                        let data = self.get(*value)?;
                        // Build the per-method vtable by looking up each
                        // trait method's mangled impl function for the
                        // concrete type, recorded earlier in
                        // IrModule::trait_impl_methods.
                        let mut vtable = std::collections::HashMap::new();
                        if let Some(module) = &self.module {
                            if let Some(methods) = module.trait_def(target_trait) {
                                for m in methods {
                                    // Find the entry that pairs this
                                    // (target_trait, concrete_ty) with
                                    // m.name. Fall back to scanning.
                                    let mut found: Option<String> = None;
                                    if let Some(list) =
                                        module.trait_impl_methods().get(target_trait)
                                    {
                                        for (cty, mname, mangled) in list {
                                            if cty == concrete_ty && mname == &m.name {
                                                found = Some(mangled.clone());
                                                break;
                                            }
                                        }
                                    }
                                    if let Some(mangled) = found {
                                        vtable.insert(m.name.clone(), mangled);
                                    }
                                }
                            }
                        }
                        self.values.insert(
                            *result,
                            IrValue::TraitObject {
                                target_trait: target_trait.clone(),
                                concrete: concrete_ty.clone(),
                                data: std::sync::Arc::new(std::sync::Mutex::new(data)),
                                vtable,
                            },
                        );
                    }

                    IrInstr::DynCall {
                        result,
                        obj,
                        method_name,
                        args,
                        ..
                    } => {
                        // Pull the vtable entry; call the mangled function
                        // synchronously in the interpreter using the
                        // boxed data value as the `self` first argument.
                        let obj_val = self.get(*obj)?;
                        let method_name = method_name.clone();
                        let arg_vals: Vec<IrValue> = args
                            .iter()
                            .map(|&v| self.get(v))
                            .collect::<Result<Vec<_>, _>>()?;
                        let (target_trait, concrete, data, vtable) = match obj_val {
                            IrValue::TraitObject {
                                target_trait,
                                concrete,
                                data,
                                vtable,
                            } => (target_trait, concrete, data, vtable),
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("DynCall on non-trait-object: {:?}", other),
                                });
                            }
                        };
                        if method_name == DYN_DROP {
                            let drop_fn = format!("{DYN_DROP_FN}{target_trait}__{concrete}");
                            let module = self.module;
                            if let Some(f) = module.and_then(|m| m.function_by_name(&drop_fn)) {
                                let mut sub = Interpreter::new(module, self.opts, self.depth + 1);
                                let data = data.lock().unwrap().clone();
                                sub.run(f, &[data])?;
                            }
                            self.values.insert(*result, IrValue::I64(0));
                            continue;
                        }
                        let mangled = vtable.get(&method_name).cloned().ok_or_else(|| {
                            InterpError::Unsupported {
                                detail: format!(
                                    "no impl method '{}' in vtable for dyn {} (concrete {})",
                                    method_name, target_trait, concrete
                                ),
                            }
                        })?;
                        let callee_func = self
                            .module
                            .as_ref()
                            .and_then(|m| m.function_by_name(&mangled))
                            .ok_or_else(|| InterpError::Unsupported {
                                detail: format!("undefined function '{}'", mangled),
                            })?;
                        // Construct the full argument list:
                        // [data, args...] — the impl method's first param
                        // is the concrete struct type, or a cell of it.
                        let mut call_args = Vec::with_capacity(arg_vals.len() + 1);
                        let receiver = callee_func.params.first().map(|p| &p.ty);
                        call_args.push(match receiver {
                            Some(IrType::MutRef(_)) => IrValue::MutCell(data),
                            _ => data.lock().unwrap().clone(),
                        });
                        call_args.extend(arg_vals);
                        let mut sub = Interpreter::new(self.module, self.opts, self.depth + 1);
                        let ret_vals = sub.run(callee_func, &call_args)?;
                        if let Some(v) = ret_vals.into_iter().next() {
                            self.values.insert(*result, v);
                        } else {
                            // The impl return is Unit: insert dummy 0.
                            self.values.insert(*result, IrValue::Unit);
                        }
                    }

                    IrInstr::MakeVariant {
                        result,
                        variant_idx,
                        fields,
                        ..
                    } => {
                        let field_vals: Vec<IrValue> = fields
                            .iter()
                            .map(|&v| self.get(v))
                            .collect::<Result<Vec<_>, _>>()?;
                        self.values
                            .insert(*result, IrValue::Enum(*variant_idx, field_vals));
                    }

                    IrInstr::SwitchVariant {
                        scrutinee,
                        arms,
                        default_block,
                    } => {
                        let tag = match self.get(*scrutinee)? {
                            IrValue::Enum(t, _) => t,
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!(
                                        "SwitchVariant scrutinee must be Enum, got {:?}",
                                        other
                                    ),
                                })
                            }
                        };
                        let target = arms
                            .iter()
                            .find(|(idx, _)| *idx == tag)
                            .map(|(_, bb)| *bb)
                            .or(*default_block)
                            .ok_or_else(|| InterpError::Unsupported {
                                detail: format!("SwitchVariant: no arm for tag {}", tag),
                            })?;
                        self.bind_block_params(func, target, &[])?;
                        current = target;
                        continue 'blocks;
                    }

                    IrInstr::ExtractVariantField {
                        result,
                        operand,
                        field_idx,
                        ..
                    } => {
                        let ev = self.get(*operand)?;
                        match ev {
                            IrValue::Enum(_, data) => {
                                let val = data.get(*field_idx).cloned().ok_or_else(|| {
                                    InterpError::TypeError {
                                        detail: format!(
                                            "ExtractVariantField: field {} out of bounds (variant has {} fields)",
                                            field_idx, data.len()
                                        ),
                                    }
                                })?;
                                self.values.insert(*result, val);
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!(
                                        "ExtractVariantField on non-Enum value: {:?}",
                                        other
                                    ),
                                });
                            }
                        }
                    }

                    IrInstr::MakeTuple {
                        result, elements, ..
                    } => {
                        let elem_vals: Vec<IrValue> = elements
                            .iter()
                            .map(|&v| self.get(v))
                            .collect::<Result<Vec<_>, _>>()?;
                        let made = if elem_vals.is_empty() {
                            IrValue::Unit
                        } else {
                            IrValue::Tuple(elem_vals)
                        };
                        self.values.insert(*result, made);
                    }

                    IrInstr::GetElement {
                        result,
                        base,
                        index,
                        ..
                    } => {
                        let bv = self.look(*base)?;
                        match bv {
                            IrValue::Tuple(elems) => {
                                let val = elems.get(*index).cloned().ok_or_else(|| {
                                    InterpError::Unsupported {
                                        detail: format!(
                                            "tuple index {} out of bounds for {} elements",
                                            index,
                                            elems.len()
                                        ),
                                    }
                                })?;
                                self.values.insert(*result, val);
                            }
                            IrValue::Struct(fields) => {
                                let val = fields.get(*index).cloned().ok_or_else(|| {
                                    InterpError::Unsupported {
                                        detail: format!(
                                            "element index {} out of bounds for struct",
                                            index
                                        ),
                                    }
                                })?;
                                self.values.insert(*result, val);
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("GetElement on non-tuple value: {:?}", other),
                                });
                            }
                        }
                    }

                    IrInstr::EnterBlock { scope } => {
                        self.enter_block(*scope);
                    }

                    IrInstr::ExitBlock { scope } => {
                        self.exit_block(*scope)?;
                    }

                    IrInstr::EnterScope { .. }
                    | IrInstr::ExitScope { .. }
                    | IrInstr::Drop { .. } => {
                        // Drop scopes are metadata-only; `DropElaborationPass`
                        // lowers `IrInstr::Drop` into `IrInstr::Call` before execution.
                        // Structured blocks (`EnterBlock`/`ExitBlock`) are handled above.
                    }

                    IrInstr::Borrow { result, place, .. } | IrInstr::Move { result, place } => {
                        // Pure marker: the borrowed/moved value is the place's value.
                        let v = self.get(*place)?;
                        self.values.insert(*result, v);
                    }

                    IrInstr::AllocArray { result, init, .. } => {
                        let vals: Vec<IrValue> = init
                            .iter()
                            .map(|&v| self.get(v))
                            .collect::<Result<Vec<_>, _>>()?;
                        self.values.insert(*result, IrValue::Array(vals));
                    }

                    IrInstr::ArrayCopy { result, array, .. } => {
                        let copy = self.get(*array)?;
                        self.values.insert(*result, copy);
                    }

                    IrInstr::ArrayLoad {
                        result,
                        array,
                        index,
                        ..
                    } => {
                        let arr = self.look(*array)?;
                        let idx = match self.get(*index)? {
                            IrValue::I64(n) => n as usize,
                            IrValue::I32(n) => n as usize,
                            IrValue::U64(n) => n as usize,
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!(
                                        "ArrayLoad index must be integer, got {:?}",
                                        other
                                    ),
                                });
                            }
                        };
                        match arr {
                            IrValue::Array(elems) => {
                                let val = elems.get(idx).cloned().ok_or(
                                    InterpError::IndexOutOfBounds {
                                        idx: idx as i64,
                                        len: elems.len(),
                                    },
                                )?;
                                self.values.insert(*result, val);
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("ArrayLoad on non-array: {:?}", other),
                                });
                            }
                        }
                    }

                    IrInstr::ArrayStore {
                        array,
                        index,
                        value,
                    } => {
                        let arr = self.get(*array)?;
                        let idx = match self.get(*index)? {
                            IrValue::I64(n) => n as usize,
                            IrValue::I32(n) => n as usize,
                            IrValue::U64(n) => n as usize,
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!(
                                        "ArrayStore index must be integer, got {:?}",
                                        other
                                    ),
                                });
                            }
                        };
                        let val = self.get(*value)?;
                        match arr {
                            IrValue::Array(mut elems) => {
                                if idx >= elems.len() {
                                    return Err(InterpError::IndexOutOfBounds {
                                        idx: idx as i64,
                                        len: elems.len(),
                                    });
                                }
                                elems[idx] = val;
                                // An array read out of a cell is the cell's:
                                // `a[0] = v` for `a: &mut [i64]` inlined into
                                // its caller stores here, as natively.
                                self.array_changed(*array, IrValue::Array(elems), &array_from)?;
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("ArrayStore on non-array: {:?}", other),
                                });
                            }
                        }
                    }

                    IrInstr::ConstStr { result, value } => {
                        self.values.insert(*result, IrValue::Str(value.clone()));
                    }

                    IrInstr::StrLen { result, operand } => {
                        let sv = self.get(*operand)?;
                        match sv {
                            IrValue::Str(s) => {
                                self.values.insert(*result, IrValue::I64(s.len() as i64));
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("StrLen on non-string: {:?}", other),
                                });
                            }
                        }
                    }

                    IrInstr::StrConcat { result, lhs, rhs } => {
                        let lv = self.get(*lhs)?;
                        let rv = self.get(*rhs)?;
                        match (lv, rv) {
                            (IrValue::Str(l), IrValue::Str(r)) => {
                                self.values.insert(*result, IrValue::Str(l + &r));
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("StrConcat on non-strings: {:?}", other),
                                });
                            }
                        }
                    }

                    IrInstr::Print { operand } => {
                        let v = self.get(*operand)?;
                        match &v {
                            // Print strings without surrounding quotes.
                            IrValue::Str(s) => emit_line(s),
                            other => emit_line(&format!("{}", other)),
                        }
                    }

                    IrInstr::StrContains {
                        result,
                        haystack,
                        needle,
                    } => {
                        let h = self.get(*haystack)?;
                        let n = self.get(*needle)?;
                        match (h, n) {
                            (IrValue::Str(hs), IrValue::Str(ns)) => {
                                self.values
                                    .insert(*result, IrValue::Bool(hs.contains(ns.as_str())));
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("StrContains on non-strings: {:?}", other),
                                })
                            }
                        }
                    }

                    IrInstr::StrStartsWith {
                        result,
                        haystack,
                        prefix,
                    } => {
                        let h = self.get(*haystack)?;
                        let p = self.get(*prefix)?;
                        match (h, p) {
                            (IrValue::Str(hs), IrValue::Str(ps)) => {
                                self.values
                                    .insert(*result, IrValue::Bool(hs.starts_with(ps.as_str())));
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("StrStartsWith on non-strings: {:?}", other),
                                })
                            }
                        }
                    }

                    IrInstr::StrEndsWith {
                        result,
                        haystack,
                        suffix,
                    } => {
                        let h = self.get(*haystack)?;
                        let s = self.get(*suffix)?;
                        match (h, s) {
                            (IrValue::Str(hs), IrValue::Str(ss)) => {
                                self.values
                                    .insert(*result, IrValue::Bool(hs.ends_with(ss.as_str())));
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("StrEndsWith on non-strings: {:?}", other),
                                })
                            }
                        }
                    }

                    IrInstr::StrToUpper { result, operand } => {
                        let v = self.get(*operand)?;
                        match v {
                            IrValue::Str(s) => {
                                self.values
                                    .insert(*result, IrValue::Str(text::to_upper(&s)));
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("StrToUpper on non-string: {:?}", other),
                                })
                            }
                        }
                    }

                    IrInstr::StrToLower { result, operand } => {
                        let v = self.get(*operand)?;
                        match v {
                            IrValue::Str(s) => {
                                self.values
                                    .insert(*result, IrValue::Str(text::to_lower(&s)));
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("StrToLower on non-string: {:?}", other),
                                })
                            }
                        }
                    }

                    IrInstr::StrTrim { result, operand } => {
                        let v = self.get(*operand)?;
                        match v {
                            IrValue::Str(s) => {
                                self.values
                                    .insert(*result, IrValue::Str(text::trim(&s).to_string()));
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("StrTrim on non-string: {:?}", other),
                                })
                            }
                        }
                    }

                    IrInstr::StrRepeat {
                        result,
                        operand,
                        count,
                    } => {
                        let sv = self.get(*operand)?;
                        let cv = self.get(*count)?;
                        match (sv, cv) {
                            (IrValue::Str(s), IrValue::I64(n)) => {
                                let repeated = if s.is_empty() || n <= 0 {
                                    String::new()
                                } else {
                                    if n as u64 > ((isize::MAX as usize - 1) / s.len()) as u64 {
                                        return Err(InterpError::IntegerOverflow {
                                            detail: "string repetition".into(),
                                        });
                                    }
                                    s.repeat(n as usize)
                                };
                                self.values.insert(*result, IrValue::Str(repeated));
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("StrRepeat invalid args: {:?}", other),
                                })
                            }
                        }
                    }

                    IrInstr::ParFor {
                        start,
                        end,
                        body_fn,
                        args,
                        ..
                    } => {
                        // Parallel for: run iterations on real threads.
                        let s = match self.get(*start)? {
                            IrValue::I64(n) => n,
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("ParFor start must be i64, got {:?}", other),
                                })
                            }
                        };
                        let e = match self.get(*end)? {
                            IrValue::I64(n) => n,
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("ParFor end must be i64, got {:?}", other),
                                })
                            }
                        };
                        let callee = self
                            .module
                            .and_then(|m| m.function_by_name(body_fn))
                            .ok_or_else(|| InterpError::Unsupported {
                                detail: format!("undefined par_for function: {}", body_fn),
                            })?
                            .clone();
                        // Resolve captured args once.
                        let mut cap_vals: Vec<IrValue> = Vec::new();
                        for a in args {
                            cap_vals.push(self.get(*a)?);
                        }
                        let module = self.module;
                        let opts = self.opts;
                        let depth = self.depth;
                        // Use the enclosing thread scope for parallelism.
                        // Limit thread count to available parallelism.
                        let n_iters = (e - s) as usize;
                        let n_threads = std::thread::available_parallelism()
                            .map(|p| p.get())
                            .unwrap_or(4)
                            .min(n_iters);
                        if n_threads <= 1 || n_iters == 0 {
                            // Sequential fallback for tiny ranges.
                            for i in s..e {
                                let mut call_args = vec![IrValue::I64(i)];
                                call_args.extend(cap_vals.iter().cloned());
                                let mut sub = Interpreter::new(module, opts, depth + 1);
                                sub.run(&callee, &call_args)?;
                            }
                        } else {
                            let chunk_size = n_iters.div_ceil(n_threads);
                            let first_err: std::sync::Mutex<Option<InterpError>> =
                                std::sync::Mutex::new(None);
                            // Use a dedicated scope so ParFor blocks until all
                            // iterations complete.
                            std::thread::scope(|par_scope| {
                                let callee_ref = &callee;
                                let cap_ref = &cap_vals;
                                let err_ref = &first_err;
                                for t in 0..n_threads {
                                    let lo = s + (t as i64) * (chunk_size as i64);
                                    let hi = lo + (chunk_size as i64);
                                    let hi = hi.min(e);
                                    if lo >= hi {
                                        break;
                                    }
                                    let inherited = threads::Inherited::here();
                                    threads::with_stack()
                                        .spawn_scoped(par_scope, move || {
                                            inherited.enter();
                                            for i in lo..hi {
                                                let mut call_args = vec![IrValue::I64(i)];
                                                call_args.extend(cap_ref.iter().cloned());
                                                let mut sub =
                                                    Interpreter::new(module, opts, depth + 1);
                                                if let Err(err) = sub.run(callee_ref, &call_args) {
                                                    let mut guard = err_ref.lock().unwrap();
                                                    if guard.is_none() {
                                                        *guard = Some(err);
                                                    }
                                                    return;
                                                }
                                            }
                                        })
                                        .expect("a thread for the program");
                                }
                            });
                            if let Some(err) = first_err.into_inner().unwrap() {
                                return Err(err);
                            }
                        }
                    }

                    IrInstr::ChanNew {
                        result, capacity, ..
                    } => {
                        let cap_val = self.get(*capacity)?;
                        let cap = match cap_val {
                            IrValue::I64(c) => {
                                if c <= 0 {
                                    usize::MAX
                                } else {
                                    c as usize
                                }
                            }
                            _ => {
                                return Err(InterpError::TypeError {
                                    detail: "ChanNew capacity must be an integer".into(),
                                })
                            }
                        };
                        let ch = Arc::new(SharedChannel {
                            queue: Mutex::new(std::collections::VecDeque::new()),
                            not_empty: Condvar::new(),
                            not_full: Condvar::new(),
                            capacity: cap,
                        });
                        self.values.insert(*result, IrValue::Chan(ch));
                    }

                    IrInstr::ChanSend { chan, value } => {
                        let ch = self.get(*chan)?;
                        let v = self.get(*value)?;
                        match ch {
                            IrValue::Chan(q) => {
                                let mut queue = q.queue.lock().unwrap();
                                while queue.len() >= q.capacity {
                                    queue = threads::wait(&q.not_full, queue)?;
                                }
                                queue.push_back(v);
                                q.not_empty.notify_one();
                                drop(queue);
                                async_exec::notify_channel_activity();
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("ChanSend on non-channel: {:?}", other),
                                })
                            }
                        }
                    }

                    IrInstr::ChanRecv { result, chan, .. } => {
                        let ch = self.get(*chan)?;
                        match ch {
                            IrValue::Chan(q) => {
                                let val = self.recv_running_tasks(&q)?;
                                self.values.insert(*result, val);
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("ChanRecv on non-channel: {:?}", other),
                                })
                            }
                        }
                    }

                    IrInstr::Spawn { body_fn, args } => {
                        // Spawn the body function on a real OS thread.
                        let callee = self
                            .module
                            .and_then(|m| m.function_by_name(body_fn))
                            .ok_or_else(|| InterpError::Unsupported {
                                detail: format!("undefined spawn function: {}", body_fn),
                            })?
                            .clone();
                        let mut call_args = Vec::new();
                        for a in args {
                            call_args.push(self.get(*a)?);
                        }
                        let module_raw: usize = self
                            .module
                            .map(|m| m as *const IrModule as usize)
                            .unwrap_or(0);
                        let opts = self.opts;
                        let depth = self.depth;
                        threads::start(move || {
                            let module: Option<&IrModule> = if module_raw == 0 {
                                None
                            } else {
                                Some(unsafe { &*(module_raw as *const IrModule) })
                            };
                            let mut sub = Interpreter::new(module, opts, depth + 1);
                            sub.run(&callee, &call_args)
                        });
                    }

                    IrInstr::TaskGroupNew { result } => {
                        let tg = Arc::new(Mutex::new(TaskGroupState {
                            handles: Vec::new(),
                            cancelled: false,
                        }));
                        self.values.insert(*result, IrValue::TaskGroup(tg));
                    }

                    IrInstr::TaskGroupSpawn {
                        group,
                        body_fn,
                        args,
                    } => {
                        let tg_val = self.get(*group)?;
                        match tg_val {
                            IrValue::TaskGroup(tg) => {
                                let callee = self
                                    .module
                                    .and_then(|m| m.function_by_name(body_fn))
                                    .ok_or_else(|| InterpError::Unsupported {
                                        detail: format!("undefined spawn function: {}", body_fn),
                                    })?
                                    .clone();
                                let mut call_args = Vec::new();
                                for a in args {
                                    call_args.push(self.get(*a)?);
                                }
                                let module_raw: usize = self
                                    .module
                                    .map(|m| m as *const IrModule as usize)
                                    .unwrap_or(0);
                                let opts = self.opts;
                                let depth = self.depth;
                                let current_group = tg.clone();
                                let handle = threads::start(move || {
                                    if current_group.lock().unwrap().cancelled {
                                        return Ok(Vec::new());
                                    }
                                    let module: Option<&IrModule> = if module_raw == 0 {
                                        None
                                    } else {
                                        Some(unsafe { &*(module_raw as *const IrModule) })
                                    };
                                    let mut sub = Interpreter::new(module, opts, depth + 1);
                                    CURRENT_INTERP_TASK_GROUP.with(|slot| {
                                        *slot.borrow_mut() = Some(current_group.clone())
                                    });
                                    let result = sub.run(&callee, &call_args);
                                    CURRENT_INTERP_TASK_GROUP
                                        .with(|slot| *slot.borrow_mut() = None);
                                    result
                                });
                                {
                                    let mut group = tg.lock().unwrap();
                                    group.handles.retain(|h| !h.is_finished());
                                    group.handles.push(handle);
                                }
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!(
                                        "TaskGroupSpawn on non-task-group: {:?}",
                                        other
                                    ),
                                })
                            }
                        }
                    }

                    IrInstr::TaskGroupJoin { group } => {
                        let tg_val = self.get(*group)?;
                        match tg_val {
                            IrValue::TaskGroup(tg) => {
                                let handles = std::mem::take(&mut tg.lock().unwrap().handles);
                                for h in handles {
                                    let _ = h.join();
                                }
                                // A task that failed ended the program.
                                threads::go_on()?;
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("TaskGroupJoin on non-task-group: {:?}", other),
                                })
                            }
                        }
                    }

                    IrInstr::TaskGroupCancel { group } => {
                        let tg_val = self.get(*group)?;
                        match tg_val {
                            IrValue::TaskGroup(tg) => {
                                let mut group = tg.lock().unwrap();
                                group.cancelled = true;
                                group.handles.retain(|h| !h.is_finished());
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!(
                                        "TaskGroupCancel on non-task-group: {:?}",
                                        other
                                    ),
                                })
                            }
                        }
                    }

                    IrInstr::AtomicNew {
                        result,
                        value,
                        result_ty,
                    } => {
                        let v = self.get(*value)?;
                        let cell = std::sync::Arc::new(std::sync::Mutex::new(v));
                        let _ = result_ty;
                        self.values.insert(*result, IrValue::Atomic(cell));
                    }

                    IrInstr::CellNew {
                        result,
                        init,
                        elem_ty,
                    } => {
                        let v = self.get(*init)?;
                        if matches!(elem_ty, IrType::Slice { is_mut: true, .. }) {
                            array_from.insert(*result, *init);
                        }
                        let cell = std::sync::Arc::new(std::sync::Mutex::new(v));
                        self.values.insert(*result, IrValue::MutCell(cell));
                    }

                    IrInstr::CellLoad { result, cell, .. } => match self.get(*cell)? {
                        IrValue::MutCell(storage) => {
                            let val = storage.lock().unwrap().clone();
                            if matches!(val, IrValue::Array(_)) {
                                array_from.insert(*result, *cell);
                            }
                            self.values.insert(*result, val);
                        }
                        other => {
                            return Err(InterpError::TypeError {
                                detail: format!("CellLoad on non-mut-cell: {:?}", other),
                            });
                        }
                    },

                    IrInstr::CellStore { cell, value } => {
                        let new_val = self.get(*value)?;
                        match self.get(*cell)? {
                            IrValue::MutCell(cell) => {
                                *cell.lock().unwrap() = new_val;
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("CellStore on non-mut-cell: {:?}", other),
                                });
                            }
                        }
                    }

                    IrInstr::AtomicLoad { result, atomic, .. } => {
                        let v = self.get(*atomic)?;
                        match v {
                            IrValue::Atomic(cell) => {
                                self.values.insert(*result, cell.lock().unwrap().clone());
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("AtomicLoad on non-atomic: {:?}", other),
                                })
                            }
                        }
                    }

                    IrInstr::AtomicStore { atomic, value } => {
                        let v = self.get(*value)?;
                        let a = self.get(*atomic)?;
                        match a {
                            IrValue::Atomic(cell) => {
                                transaction_record_atomic(&cell);
                                *cell.lock().unwrap() = v;
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("AtomicStore on non-atomic: {:?}", other),
                                })
                            }
                        }
                    }

                    IrInstr::AtomicAdd {
                        result,
                        atomic,
                        value,
                        result_ty,
                    } => {
                        let v = self.get(*value)?;
                        let a = self.get(*atomic)?;
                        match a {
                            IrValue::Atomic(cell) => {
                                transaction_record_atomic(&cell);
                                let mut guard = cell.lock().unwrap();
                                let old = guard.clone();
                                let new_val = match (old.clone(), v) {
                                    (a, b) if a.int().is_some() && b.int().is_some() => {
                                        eval_binop(BinOp::Add, &a, &b, scalar_type(result_ty))?
                                    }
                                    (IrValue::F32(a), IrValue::F32(b)) => IrValue::F32(a + b),
                                    (IrValue::F64(a), IrValue::F64(b)) => IrValue::F64(a + b),
                                    _ => {
                                        return Err(InterpError::TypeError {
                                            detail: "AtomicAdd on non-numeric".into(),
                                        })
                                    }
                                };
                                *guard = new_val.clone();
                                self.values.insert(*result, new_val);
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("AtomicAdd on non-atomic: {:?}", other),
                                })
                            }
                        }
                    }

                    IrInstr::MutexNew {
                        result,
                        value,
                        result_ty,
                    } => {
                        let v = self.get(*value)?;
                        let cell = std::sync::Arc::new(std::sync::Mutex::new(v));
                        let _ = result_ty;
                        self.values.insert(*result, IrValue::Atomic(cell));
                    }

                    IrInstr::MutexLock { result, mutex, .. } => {
                        let v = self.get(*mutex)?;
                        match v {
                            IrValue::Atomic(cell) => {
                                self.values.insert(*result, cell.lock().unwrap().clone());
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("MutexLock on non-mutex: {:?}", other),
                                })
                            }
                        }
                    }

                    IrInstr::MutexUnlock { .. } => {
                        // No-op in single-threaded interpreter.
                    }

                    IrInstr::Sparsify {
                        result, operand, ..
                    } => {
                        let dense = match self.get(*operand)? {
                            IrValue::List(items) => {
                                items.lock().unwrap_or_else(|e| e.into_inner()).clone()
                            }
                            IrValue::Array(items) => items,
                            IrValue::Tensor(data, _) => {
                                let data = data.lock().unwrap_or_else(|e| e.into_inner());
                                data.iter().map(|x| IrValue::F32(*x)).collect()
                            }
                            other => vec![other],
                        };
                        let sparse = IrValue::Sparse(sparse::SparseValue::of(&dense));
                        self.values.insert(*result, sparse);
                    }

                    IrInstr::Densify {
                        result, operand, ..
                    } => {
                        let dense = match self.get(*operand)? {
                            IrValue::Sparse(sparse) => {
                                IrValue::List(Arc::new(std::sync::Mutex::new(sparse.dense())))
                            }
                            other => other,
                        };
                        self.values.insert(*result, dense);
                    }

                    IrInstr::SparseNnz { result, operand } => {
                        let v = self.get(*operand)?;
                        let nnz = match v {
                            IrValue::Sparse(pairs) => pairs.len() as i64,
                            // A non-sparse operand has no stored-element count;
                            // treat a list as fully populated.
                            IrValue::List(items) => {
                                items.lock().map(|g| g.len()).unwrap_or(0) as i64
                            }
                            _ => 0,
                        };
                        self.values.insert(*result, IrValue::I64(nnz));
                    }

                    IrInstr::Barrier => {
                        // No-op in single-threaded interpreter.
                    }

                    IrInstr::MakeGrad {
                        result,
                        value,
                        tangent,
                        ..
                    } => {
                        let v = self.get(*value)?;
                        let t = self.get(*tangent)?;
                        let vf = match v {
                            IrValue::F64(x) => x,
                            IrValue::F32(x) => x as f64,
                            IrValue::I64(x) => x as f64,
                            IrValue::I32(x) => x as f64,
                            IrValue::U64(x) => x as f64,
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!(
                                        "MakeGrad value must be numeric, got {:?}",
                                        other
                                    ),
                                })
                            }
                        };
                        let tf = match t {
                            IrValue::F64(x) => x,
                            IrValue::F32(x) => x as f64,
                            IrValue::I64(x) => x as f64,
                            IrValue::I32(x) => x as f64,
                            IrValue::U64(x) => x as f64,
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!(
                                        "MakeGrad tangent must be numeric, got {:?}",
                                        other
                                    ),
                                })
                            }
                        };
                        self.values.insert(
                            *result,
                            IrValue::Grad {
                                value: vf,
                                tangent: tf,
                            },
                        );
                    }

                    IrInstr::GradValue {
                        result, operand, ..
                    } => {
                        let v = self.get(*operand)?;
                        match v {
                            IrValue::Grad { value, .. } => {
                                self.values.insert(*result, IrValue::F64(value));
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("GradValue on non-grad: {:?}", other),
                                })
                            }
                        }
                    }

                    IrInstr::GradTangent {
                        result, operand, ..
                    } => {
                        let v = self.get(*operand)?;
                        match v {
                            IrValue::Grad { tangent, .. } => {
                                self.values.insert(*result, IrValue::F64(tangent));
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("GradTangent on non-grad: {:?}", other),
                                })
                            }
                        }
                    }

                    // ── Reverse-mode AD (tape-based backpropagation) ──
                    IrInstr::TapeRecord {
                        result,
                        value,
                        op,
                        parents,
                    } => {
                        let primal = self.get(*value)?;
                        let mut parent_values = Vec::with_capacity(parents.len());
                        for parent in parents {
                            let raw_parent = self.get(*parent)?;
                            let parent_node = if matches!(raw_parent, IrValue::TapeNode { .. }) {
                                raw_parent
                            } else if let Some(node) = self.tape_nodes.get(parent) {
                                node.clone()
                            } else {
                                let leaf = IrValue::TapeNode {
                                    id: NEXT_TAPE_NODE_ID.fetch_add(1, Ordering::Relaxed),
                                    primal: Box::new(raw_parent),
                                    op: "identity".into(),
                                    parents: TapeParents::default(),
                                };
                                self.tape_nodes.insert(*parent, leaf.clone());
                                leaf
                            };
                            parent_values.push(parent_node);
                        }
                        let node = IrValue::TapeNode {
                            id: NEXT_TAPE_NODE_ID.fetch_add(1, Ordering::Relaxed),
                            primal: Box::new(primal),
                            op: op.clone(),
                            parents: TapeParents::new(parent_values),
                        };
                        self.values.insert(*result, node.clone());
                        self.tape_nodes.insert(*result, node);
                    }

                    IrInstr::Backward { result, loss } => {
                        fn tape_id(value: &IrValue) -> Option<u64> {
                            match value {
                                IrValue::TapeNode { id, .. } => Some(*id),
                                _ => None,
                            }
                        }

                        fn primal_f64(value: &IrValue) -> Option<f64> {
                            match value {
                                IrValue::F64(value) => Some(*value),
                                IrValue::F32(value) => Some(*value as f64),
                                IrValue::I64(value) => Some(*value as f64),
                                IrValue::I32(value) => Some(*value as f64),
                                IrValue::U64(value) => Some(*value as f64),
                                IrValue::TapeNode { primal, .. } => primal_f64(primal),
                                _ => None,
                            }
                        }

                        fn accumulate(
                            grads: &mut HashMap<u64, f64>,
                            parent: &IrValue,
                            amount: f64,
                        ) {
                            if let Some(id) = tape_id(parent) {
                                *grads.entry(id).or_insert(0.0) += amount;
                            }
                        }

                        let loss_value = self.get(*loss)?;
                        let mut grads: HashMap<u64, f64> = HashMap::new();
                        if let Some(loss_id) = tape_id(&loss_value) {
                            grads.insert(loss_id, 1.0);
                        }
                        let mut topo = tape_order(&loss_value);
                        topo.reverse();

                        // Propagate gradients in reverse topological order
                        for node in &topo {
                            if let IrValue::TapeNode {
                                id, op, parents, ..
                            } = node
                            {
                                let grad = *grads.get(id).unwrap_or(&0.0);
                                match op.as_str() {
                                    "add" => {
                                        for parent in parents.iter() {
                                            accumulate(&mut grads, parent, grad);
                                        }
                                    }
                                    "sub" => {
                                        if parents.len() >= 2 {
                                            accumulate(&mut grads, &parents[0], grad);
                                            accumulate(&mut grads, &parents[1], -grad);
                                        }
                                    }
                                    "mul" => {
                                        if parents.len() >= 2 {
                                            let a = primal_f64(&parents[0]).unwrap_or(0.0);
                                            let b = primal_f64(&parents[1]).unwrap_or(0.0);
                                            accumulate(&mut grads, &parents[0], grad * b);
                                            accumulate(&mut grads, &parents[1], grad * a);
                                        }
                                    }
                                    "div" => {
                                        if parents.len() >= 2 {
                                            let a = primal_f64(&parents[0]).unwrap_or(0.0);
                                            let b = primal_f64(&parents[1]).unwrap_or(1.0);
                                            accumulate(&mut grads, &parents[0], grad / b);
                                            accumulate(
                                                &mut grads,
                                                &parents[1],
                                                -grad * a / (b * b),
                                            );
                                        }
                                    }
                                    "neg" => {
                                        if let Some(parent) = parents.first() {
                                            accumulate(&mut grads, parent, -grad);
                                        }
                                    }
                                    "sin" => {
                                        if let Some(parent) = parents.first() {
                                            let x = primal_f64(parent).unwrap_or(0.0);
                                            accumulate(&mut grads, parent, grad * x.cos());
                                        }
                                    }
                                    "cos" => {
                                        if let Some(parent) = parents.first() {
                                            let x = primal_f64(parent).unwrap_or(0.0);
                                            accumulate(&mut grads, parent, -grad * x.sin());
                                        }
                                    }
                                    "exp" => {
                                        if let Some(parent) = parents.first() {
                                            let x = primal_f64(parent).unwrap_or(0.0);
                                            accumulate(&mut grads, parent, grad * x.exp());
                                        }
                                    }
                                    "log" => {
                                        if let Some(parent) = parents.first() {
                                            let x = primal_f64(parent).unwrap_or(1.0);
                                            accumulate(&mut grads, parent, grad / x);
                                        }
                                    }
                                    "sqrt" => {
                                        if let Some(parent) = parents.first() {
                                            let x = primal_f64(parent).unwrap_or(1.0);
                                            accumulate(&mut grads, parent, grad / (2.0 * x.sqrt()));
                                        }
                                    }
                                    "relu" => {
                                        if let Some(parent) = parents.first() {
                                            let x = primal_f64(parent).unwrap_or(0.0);
                                            accumulate(
                                                &mut grads,
                                                parent,
                                                if x > 0.0 { grad } else { 0.0 },
                                            );
                                        }
                                    }
                                    "sigmoid" => {
                                        if let Some(parent) = parents.first() {
                                            let x = primal_f64(parent).unwrap_or(0.0);
                                            let s = 1.0 / (1.0 + (-x).exp());
                                            accumulate(&mut grads, parent, grad * s * (1.0 - s));
                                        }
                                    }
                                    "tanh" => {
                                        if let Some(parent) = parents.first() {
                                            let x = primal_f64(parent).unwrap_or(0.0);
                                            let t = x.tanh();
                                            accumulate(&mut grads, parent, grad * (1.0 - t * t));
                                        }
                                    }
                                    "pow" => {
                                        if parents.len() >= 2 {
                                            let base = primal_f64(&parents[0]).unwrap_or(1.0);
                                            let exponent = primal_f64(&parents[1]).unwrap_or(1.0);
                                            accumulate(
                                                &mut grads,
                                                &parents[0],
                                                grad * exponent * base.powf(exponent - 1.0),
                                            );
                                            accumulate(
                                                &mut grads,
                                                &parents[1],
                                                grad * base.powf(exponent) * base.ln(),
                                            );
                                        }
                                    }
                                    "abs" => {
                                        if let Some(parent) = parents.first() {
                                            let x = primal_f64(parent).unwrap_or(0.0);
                                            accumulate(
                                                &mut grads,
                                                parent,
                                                grad * if x >= 0.0 { 1.0 } else { -1.0 },
                                            );
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }

                        // Store the gradient map as an opaque unit value
                        // The actual gradients are extracted via TapeGrad
                        self.tape_grads = grads;
                        self.values.insert(*result, IrValue::Unit);
                    }

                    IrInstr::TapeGrad { result, tape_node } => {
                        let node = self.get(*tape_node)?;
                        let node = match node {
                            IrValue::TapeNode { .. } => Some(node),
                            _ => self.tape_nodes.get(tape_node).cloned(),
                        };
                        let grad_val = match node {
                            Some(IrValue::TapeNode { id, .. }) => {
                                self.tape_grads.get(&id).copied().unwrap_or(0.0)
                            }
                            _ => 0.0,
                        };
                        self.values.insert(*result, IrValue::F64(grad_val));
                    }

                    IrInstr::MakeSome { result, value, .. } => {
                        let v = self.get(*value)?;
                        self.values
                            .insert(*result, IrValue::OptionVal(Some(Box::new(v))));
                    }

                    IrInstr::MakeNone { result, .. } => {
                        self.values.insert(*result, IrValue::OptionVal(None));
                    }

                    IrInstr::IsSome { result, operand } => {
                        let v = self.get(*operand)?;
                        let b = matches!(v, IrValue::OptionVal(Some(_)));
                        self.values.insert(*result, IrValue::Bool(b));
                    }

                    IrInstr::OptionUnwrap {
                        result, operand, ..
                    } => match self.get(*operand)? {
                        IrValue::OptionVal(Some(inner)) => {
                            self.values.insert(*result, *inner);
                        }
                        IrValue::OptionVal(None) => {
                            return Err(InterpError::Panic {
                                msg: "unwrap called on none".into(),
                            });
                        }
                        other => {
                            return Err(InterpError::TypeError {
                                detail: format!("OptionUnwrap on non-option: {:?}", other),
                            });
                        }
                    },

                    IrInstr::MakeOk { result, value, .. } => {
                        let v = self.get(*value)?;
                        self.values
                            .insert(*result, IrValue::ResultVal(Ok(Box::new(v))));
                    }

                    IrInstr::MakeErr { result, value, .. } => {
                        let v = self.get(*value)?;
                        self.values
                            .insert(*result, IrValue::ResultVal(Err(Box::new(v))));
                    }

                    IrInstr::IsOk { result, operand } => {
                        let v = self.get(*operand)?;
                        let b = matches!(v, IrValue::ResultVal(Ok(_)));
                        self.values.insert(*result, IrValue::Bool(b));
                    }

                    IrInstr::ResultUnwrap {
                        result, operand, ..
                    } => match self.get(*operand)? {
                        IrValue::ResultVal(Ok(inner)) => {
                            self.values.insert(*result, *inner);
                        }
                        IrValue::ResultVal(Err(e)) => {
                            return Err(InterpError::Panic {
                                msg: format!("unwrap called on err: {}", value_text(&e)),
                            });
                        }
                        other => {
                            return Err(InterpError::TypeError {
                                detail: format!("ResultUnwrap on non-result: {:?}", other),
                            });
                        }
                    },

                    IrInstr::ResultUnwrapErr {
                        result, operand, ..
                    } => match self.get(*operand)? {
                        IrValue::ResultVal(Err(inner)) => {
                            self.values.insert(*result, *inner);
                        }
                        IrValue::ResultVal(Ok(inner)) => {
                            // A program panic, as natively (iris_result_unwrap_err).
                            return Err(InterpError::Panic {
                                msg: format!("unwrap_err called on ok: {inner}"),
                            });
                        }
                        other => {
                            return Err(InterpError::TypeError {
                                detail: format!("ResultUnwrapErr on non-result: {:?}", other),
                            });
                        }
                    },

                    IrInstr::MakeClosure {
                        result,
                        fn_name,
                        captures,
                        result_ty,
                    } => {
                        let captured_vals: Vec<IrValue> = captures
                            .iter()
                            .map(|v| self.get(*v))
                            .collect::<Result<_, _>>()?;
                        self.values.insert(
                            *result,
                            IrValue::Closure {
                                fn_name: fn_name.clone(),
                                captured: captured_vals,
                                ty: result_ty.clone(),
                            },
                        );
                    }

                    IrInstr::CallClosure {
                        result,
                        closure,
                        args,
                        result_ty,
                        ..
                    } => {
                        let closure_val = self.get(*closure)?;
                        let (fn_name, captured) = match closure_val {
                            IrValue::Closure {
                                fn_name, captured, ..
                            } => (fn_name, captured),
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("CallClosure on non-closure: {:?}", other),
                                })
                            }
                        };
                        let callee = self
                            .module
                            .and_then(|m| m.function_by_name(&fn_name))
                            .ok_or_else(|| InterpError::Unsupported {
                                detail: format!("undefined closure function: {}", fn_name),
                            })?;
                        let mut call_args: Vec<IrValue> = captured;
                        for a in args {
                            call_args.push(self.get(*a)?);
                        }
                        if self.depth >= self.opts.max_depth {
                            return Err(InterpError::StackOverflow {
                                limit: self.opts.max_depth,
                            });
                        }
                        let mut sub = Interpreter::new(self.module, self.opts, self.depth + 1);
                        if self.trace_out.is_some() {
                            sub.trace_out = self.trace_out.clone();
                            sub.trace_func = fn_name.clone();
                            sub.trace_source = self.trace_source.clone();
                        }
                        let ret = sub.run(callee, &call_args)?;
                        if let Some(r) = result {
                            self.values
                                .insert(*r, ret.into_iter().next().unwrap_or(IrValue::Unit));
                        }
                        let _ = result_ty;
                    }

                    IrInstr::Br { target, args } => {
                        self.bind_block_params(func, *target, args)?;
                        current = *target;
                        continue 'blocks;
                    }

                    IrInstr::CondBr {
                        cond,
                        then_block,
                        then_args,
                        else_block,
                        else_args,
                    } => {
                        let b = match self
                            .values
                            .get(cond)
                            .ok_or(InterpError::UndefinedValue { id: cond.0 })?
                        {
                            IrValue::Bool(b) => *b,
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!(
                                        "CondBr condition must be bool, got {:?}",
                                        other
                                    ),
                                })
                            }
                        };
                        let (target, br_args) = if b {
                            (then_block, then_args)
                        } else {
                            (else_block, else_args)
                        };
                        self.bind_block_params(func, *target, br_args)?;
                        current = *target;
                        continue 'blocks;
                    }

                    IrInstr::Return { values } => {
                        let results = values
                            .iter()
                            .map(|&v| {
                                self.values
                                    .get(&v)
                                    .cloned()
                                    .ok_or(InterpError::UndefinedValue { id: v.0 })
                            })
                            .collect::<Result<Vec<_>, _>>()?;
                        return Ok(results);
                    }

                    IrInstr::Panic { msg, span_byte } => {
                        // Prefer the position carried on the instruction over
                        // the sticky `last_byte`. `span_table` is keyed by
                        // (block, instr_idx) and no pass maintains it, so once
                        // const-folding deletes the ConstStr holding the panic
                        // message every later index shifts and the panic is
                        // attributed to the preceding statement — a line that
                        // succeeded. See known-issues #20.
                        if let Some(byte) = span_byte {
                            self.last_byte = Some(*byte);
                            self.span_pinned = true;
                        }
                        let msg_val = self
                            .values
                            .get(msg)
                            .cloned()
                            .ok_or(InterpError::UndefinedValue { id: msg.0 })?;
                        let msg_str = match &msg_val {
                            IrValue::Str(s) => s.clone(),
                            other => format!("{}", other),
                        };
                        return Err(InterpError::Panic { msg: msg_str });
                    }

                    IrInstr::ValueToStr { result, operand } => {
                        let v = self.get(*operand)?;
                        let s = match &v {
                            IrValue::Str(s) => s.clone(),
                            other => format!("{}", other),
                        };
                        self.values.insert(*result, IrValue::Str(s));
                    }

                    IrInstr::ReadLine { result } => {
                        let line = console::line().map_err(|e| InterpError::Unsupported {
                            detail: format!("read_line failed: {}", e),
                        })?;
                        self.values.insert(*result, IrValue::Str(line));
                    }

                    // read_i64/read_f64 read one line; a line that is not a
                    // number, or end of input, reads as 0, as natively. This
                    // used to stop the program here while native code went on
                    // with 0. read_line with parse_i64 tells the two apart.
                    IrInstr::ReadI64 { result } => {
                        let line = console::line().map_err(|e| InterpError::Unsupported {
                            detail: format!("read_i64 failed: {}", e),
                        })?;
                        let n: i64 = text::trim(&line).parse().unwrap_or(0);
                        self.values.insert(*result, IrValue::I64(n));
                    }

                    IrInstr::ReadF64 { result } => {
                        let line = console::line().map_err(|e| InterpError::Unsupported {
                            detail: format!("read_f64 failed: {}", e),
                        })?;
                        let x: f64 = text::trim(&line).parse().unwrap_or(0.0);
                        self.values.insert(*result, IrValue::F64(x));
                    }

                    IrInstr::ParseI64 { result, operand } => {
                        let v = self.get(*operand)?;
                        let s = match &v {
                            IrValue::Str(s) => s.clone(),
                            other => format!("{}", other),
                        };
                        let opt = text::trim(&s)
                            .parse::<i64>()
                            .ok()
                            .map(|n| Box::new(IrValue::I64(n)));
                        self.values.insert(*result, IrValue::OptionVal(opt));
                    }

                    IrInstr::ParseF64 { result, operand } => {
                        let v = self.get(*operand)?;
                        let s = match &v {
                            IrValue::Str(s) => s.clone(),
                            other => format!("{}", other),
                        };
                        let opt = text::trim(&s)
                            .parse::<f64>()
                            .ok()
                            .map(|x| Box::new(IrValue::F64(x)));
                        self.values.insert(*result, IrValue::OptionVal(opt));
                    }

                    IrInstr::StrIndex {
                        result,
                        string,
                        index,
                    } => {
                        let sv = self.get(*string)?;
                        let iv = self.get(*index)?;
                        let s = match &sv {
                            IrValue::Str(s) => s.clone(),
                            other => format!("{}", other),
                        };
                        let idx = match &iv {
                            IrValue::I64(n) => *n,
                            _ => {
                                return Err(InterpError::TypeError {
                                    detail: "str_index index must be i64".into(),
                                })
                            }
                        };
                        let byte = s
                            .as_bytes()
                            .get(idx as usize)
                            .ok_or(InterpError::IndexOutOfBounds { idx, len: s.len() })?;
                        self.values.insert(*result, IrValue::I64(*byte as i64));
                    }

                    IrInstr::StrSlice {
                        result,
                        string,
                        start,
                        end,
                    } => {
                        let sv = self.get(*string)?;
                        let startv = self.get(*start)?;
                        let endv = self.get(*end)?;
                        let s = match &sv {
                            IrValue::Str(s) => s.clone(),
                            other => format!("{}", other),
                        };
                        let mut start_idx = match &startv {
                            IrValue::I64(n) => (*n).clamp(0, s.len() as i64) as usize,
                            _ => {
                                return Err(InterpError::TypeError {
                                    detail: "slice start must be i64".into(),
                                })
                            }
                        };
                        let mut end_idx = match &endv {
                            IrValue::I64(n) => (*n).clamp(0, s.len() as i64) as usize,
                            _ => {
                                return Err(InterpError::TypeError {
                                    detail: "slice end must be i64".into(),
                                })
                            }
                        };
                        // Keep only complete UTF-8 code points in the byte range.
                        while start_idx < end_idx && !s.is_char_boundary(start_idx) {
                            start_idx += 1;
                        }
                        while start_idx < end_idx && !s.is_char_boundary(end_idx) {
                            end_idx -= 1;
                        }
                        let slice = s.get(start_idx..end_idx).unwrap_or("").to_owned();
                        self.values.insert(*result, IrValue::Str(slice));
                    }

                    IrInstr::StrFind {
                        result,
                        haystack,
                        needle,
                    } => {
                        let hv = self.get(*haystack)?;
                        let nv = self.get(*needle)?;
                        let h = match &hv {
                            IrValue::Str(s) => s.clone(),
                            other => format!("{}", other),
                        };
                        let n = match &nv {
                            IrValue::Str(s) => s.clone(),
                            other => format!("{}", other),
                        };
                        let opt = h.find(&*n).map(|i| Box::new(IrValue::I64(i as i64)));
                        self.values.insert(*result, IrValue::OptionVal(opt));
                    }

                    IrInstr::StrReplace {
                        result,
                        string,
                        from,
                        to,
                    } => {
                        let sv = self.get(*string)?;
                        let fv = self.get(*from)?;
                        let tv = self.get(*to)?;
                        let s = match &sv {
                            IrValue::Str(s) => s.clone(),
                            other => format!("{}", other),
                        };
                        let f = match &fv {
                            IrValue::Str(s) => s.clone(),
                            other => format!("{}", other),
                        };
                        let t = match &tv {
                            IrValue::Str(s) => s.clone(),
                            other => format!("{}", other),
                        };
                        // An empty pattern changes nothing, as natively:
                        // Rust's `replace` put `to` between every character
                        // (known-issues #167).
                        let replaced = if f.is_empty() { s } else { s.replace(&*f, &t) };
                        self.values.insert(*result, IrValue::Str(replaced));
                    }

                    IrInstr::ListNew { result, .. } => {
                        let list = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
                        self.values.insert(*result, IrValue::List(list));
                    }
                    IrInstr::ListPush { list, value } => {
                        let lv = self.get(*list)?;
                        let v = self.get(*value)?;
                        if let IrValue::List(cells) = lv {
                            transaction_record_list(&cells);
                            cells.lock().unwrap().push(v);
                            self.values.insert(*list, IrValue::List(cells));
                        } else {
                            return Err(InterpError::TypeError {
                                detail: "list_push: not a list".into(),
                            });
                        }
                    }
                    IrInstr::ListLen { result, list } => {
                        let lv = self.get(*list)?;
                        let len = if let IrValue::List(cells) = &lv {
                            cells.lock().unwrap().len() as i64
                        } else {
                            return Err(InterpError::TypeError {
                                detail: "list_len: not a list".into(),
                            });
                        };
                        self.values.insert(*result, IrValue::I64(len));
                    }
                    IrInstr::ListGet {
                        result,
                        list,
                        index,
                        elem_ty,
                    } => {
                        let lv = self.get(*list)?;
                        let iv = self.get(*index)?;
                        let idx = match iv {
                            IrValue::I64(n) => n,
                            _ => {
                                return Err(InterpError::TypeError {
                                    detail: "list_get: index must be i64".into(),
                                })
                            }
                        };
                        if let IrValue::List(cells) = lv {
                            let raw = {
                                let items = cells.lock().unwrap();
                                usize::try_from(idx)
                                    .ok()
                                    .and_then(|i| items.get(i).cloned())
                                    .ok_or(InterpError::IndexOutOfBounds {
                                        idx,
                                        len: items.len(),
                                    })?
                            };
                            // Coerce to declared element type (e.g. f32 stored → f64 expected)
                            let elem = eval_cast(&raw, elem_ty).unwrap_or(raw);
                            self.values.insert(*result, elem);
                        } else {
                            return Err(InterpError::TypeError {
                                detail: "list_get: not a list".into(),
                            });
                        }
                    }
                    IrInstr::ListSet { list, index, value } => {
                        let lv = self.get(*list)?;
                        let iv = self.get(*index)?;
                        let v = self.get(*value)?;
                        let idx = match iv {
                            IrValue::I64(n) => n,
                            _ => {
                                return Err(InterpError::TypeError {
                                    detail: "list_set: index must be i64".into(),
                                })
                            }
                        };
                        if let IrValue::List(cells) = lv {
                            transaction_record_list(&cells);
                            {
                                let mut borrow = cells.lock().unwrap();
                                let len = borrow.len();
                                match usize::try_from(idx).ok().filter(|i| *i < len) {
                                    Some(i) => borrow[i] = v,
                                    None => return Err(InterpError::IndexOutOfBounds { idx, len }),
                                }
                            }
                            self.values.insert(*list, IrValue::List(cells));
                        } else {
                            return Err(InterpError::TypeError {
                                detail: "list_set: not a list".into(),
                            });
                        }
                    }
                    IrInstr::ListPop { result, list, .. } => {
                        let lv = self.get(*list)?;
                        if let IrValue::List(cells) = lv {
                            transaction_record_list(&cells);
                            let elem = cells.lock().unwrap().pop().ok_or_else(|| {
                                InterpError::TypeError {
                                    detail: "list_pop: empty list".into(),
                                }
                            })?;
                            self.values.insert(*list, IrValue::List(cells));
                            self.values.insert(*result, elem);
                        } else {
                            return Err(InterpError::TypeError {
                                detail: "list_pop: not a list".into(),
                            });
                        }
                    }

                    IrInstr::MapNew { result, key_ty, .. } => {
                        let key_ty = match func.value_type(*result) {
                            Some(IrType::Map(key, _)) => key,
                            _ => key_ty,
                        };
                        let store = MapStore::by(KeyOrder::of(key_ty));
                        let map = std::sync::Arc::new(std::sync::Mutex::new(store));
                        self.values.insert(*result, IrValue::Map(map));
                    }
                    IrInstr::MapSet { map, key, value } => {
                        let mv = self.get(*map)?;
                        let kv = self.get(*key)?;
                        let v = self.get(*value)?;
                        let key_str = map_key(&kv);
                        if let IrValue::Map(entries) = mv {
                            transaction_record_map(&entries);
                            entries.lock().unwrap().insert(key_str, v);
                            self.values.insert(*map, IrValue::Map(entries));
                        } else {
                            return Err(InterpError::TypeError {
                                detail: "map_set: not a map".into(),
                            });
                        }
                    }
                    IrInstr::MapGet {
                        result, map, key, ..
                    } => {
                        let mv = self.get(*map)?;
                        let kv = self.get(*key)?;
                        let key_str = map_key(&kv);
                        if let IrValue::Map(entries) = mv {
                            let opt = entries.lock().unwrap().get(&key_str).cloned().map(Box::new);
                            self.values.insert(*result, IrValue::OptionVal(opt));
                        } else {
                            return Err(InterpError::TypeError {
                                detail: "map_get: not a map".into(),
                            });
                        }
                    }
                    IrInstr::MapContains { result, map, key } => {
                        let mv = self.get(*map)?;
                        let kv = self.get(*key)?;
                        let key_str = map_key(&kv);
                        if let IrValue::Map(entries) = mv {
                            let contains = entries.lock().unwrap().contains_key(&key_str);
                            self.values.insert(*result, IrValue::Bool(contains));
                        } else {
                            return Err(InterpError::TypeError {
                                detail: "map_contains: not a map".into(),
                            });
                        }
                    }
                    IrInstr::MapRemove { map, key } => {
                        let mv = self.get(*map)?;
                        let kv = self.get(*key)?;
                        let key_str = map_key(&kv);
                        if let IrValue::Map(entries) = mv {
                            transaction_record_map(&entries);
                            entries.lock().unwrap().remove(&key_str);
                            self.values.insert(*map, IrValue::Map(entries));
                        } else {
                            return Err(InterpError::TypeError {
                                detail: "map_remove: not a map".into(),
                            });
                        }
                    }
                    IrInstr::MapLen { result, map } => {
                        let mv = self.get(*map)?;
                        let len = if let IrValue::Map(entries) = &mv {
                            entries.lock().unwrap().len() as i64
                        } else {
                            return Err(InterpError::TypeError {
                                detail: "map_len: not a map".into(),
                            });
                        };
                        self.values.insert(*result, IrValue::I64(len));
                    }

                    // ── Phase 56: File I/O ────────────────────────────────
                    IrInstr::FileReadAll { result, path } => {
                        let p = self.get(*path)?;
                        let path_str = if let IrValue::Str(s) = p {
                            s
                        } else {
                            String::new()
                        };
                        security::check_fs_read(&path_str)?;
                        let contents = transaction_read_file(&path_str)
                            .map(Ok)
                            .unwrap_or_else(|| read_text_file(&path_str));
                        match contents {
                            Ok(s) => {
                                self.values.insert(
                                    *result,
                                    IrValue::ResultVal(Ok(Box::new(IrValue::Str(s)))),
                                );
                            }
                            Err(e) => {
                                self.values.insert(
                                    *result,
                                    file_failed("read", &path_str, "no such file", &e),
                                );
                            }
                        }
                    }
                    IrInstr::FileWriteAll {
                        result,
                        path,
                        content,
                    } => {
                        let p = self.get(*path)?;
                        let c = self.get(*content)?;
                        let path_str = if let IrValue::Str(s) = p {
                            s
                        } else {
                            String::new()
                        };
                        let content_str = if let IrValue::Str(s) = c {
                            s
                        } else {
                            String::new()
                        };
                        security::check_fs_write_bytes(&path_str, content_str.len() as u64)?;
                        if transaction_stage_file(path_str.clone(), content_str.clone()) {
                            let written_len = content_str.len() as i64;
                            self.values.insert(
                                *result,
                                IrValue::ResultVal(Ok(Box::new(IrValue::I64(written_len)))),
                            );
                            continue;
                        }
                        match std::fs::write(&path_str, &content_str) {
                            Ok(()) => {
                                let written_len = content_str.len() as i64;
                                self.values.insert(
                                    *result,
                                    IrValue::ResultVal(Ok(Box::new(IrValue::I64(written_len)))),
                                );
                            }
                            Err(e) => {
                                self.values.insert(
                                    *result,
                                    file_failed("write", &path_str, "no such folder", &e),
                                );
                            }
                        }
                    }
                    IrInstr::FileExists { result, path } => {
                        let p = self.get(*path)?;
                        let path_str = if let IrValue::Str(s) = p {
                            s
                        } else {
                            String::new()
                        };
                        security::check_fs_read(&path_str)?;
                        let exists = std::path::Path::new(&path_str).exists();
                        self.values.insert(*result, IrValue::Bool(exists));
                    }
                    IrInstr::FileLines { result, path } => {
                        let p = self.get(*path)?;
                        let path_str = if let IrValue::Str(s) = p {
                            s
                        } else {
                            String::new()
                        };
                        security::check_fs_read(&path_str)?;
                        let text = transaction_read_file(&path_str)
                            .or_else(|| read_text_file(&path_str).ok())
                            .unwrap_or_default();
                        let lines = text.lines().map(|l| IrValue::Str(l.to_owned())).collect();
                        self.values.insert(
                            *result,
                            IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(lines))),
                        );
                    }

                    // ── Database operations ─────────────────────────────────
                    IrInstr::DbOpen { result, path } => {
                        let path = self.string(*path)?;
                        let handle = database::open(&path)?;
                        self.values.insert(*result, IrValue::I64(handle));
                    }
                    IrInstr::DbExec { result, db, sql } => {
                        let (db, sql) = (self.database(*db)?, self.string(*sql)?);
                        let done = database::exec(db, &sql);
                        self.values.insert(*result, IrValue::I64(done));
                    }
                    IrInstr::DbExecParams {
                        result,
                        db,
                        sql,
                        params,
                    } => {
                        let (db, sql) = (self.database(*db)?, self.string(*sql)?);
                        let done = database::exec_params(db, &sql, &self.get(*params)?);
                        self.values.insert(*result, IrValue::I64(done));
                    }
                    IrInstr::DbQuery { result, db, sql } => {
                        let (db, sql) = (self.database(*db)?, self.string(*sql)?);
                        self.values.insert(*result, database::query(db, &sql, None));
                    }
                    IrInstr::DbQueryParams {
                        result,
                        db,
                        sql,
                        params,
                    } => {
                        let (db, sql) = (self.database(*db)?, self.string(*sql)?);
                        let params = self.get(*params)?;
                        self.values
                            .insert(*result, database::query(db, &sql, Some(&params)));
                    }
                    IrInstr::DbClose { result, db } => {
                        let done = database::close(self.database(*db)?);
                        self.values.insert(*result, IrValue::I64(done));
                    }

                    // ── Phase 58: Extended collections ─────────────────────
                    IrInstr::ListContains {
                        result,
                        list,
                        value,
                    } => {
                        let v = self.get(*value)?;
                        let lst = self.get(*list)?;
                        if let IrValue::List(rc) = lst {
                            let found = rc.lock().unwrap().iter().any(|item| item == &v);
                            self.values.insert(*result, IrValue::Bool(found));
                        } else {
                            self.values.insert(*result, IrValue::Bool(false));
                        }
                    }
                    IrInstr::ListSort { list } => {
                        let lst = self.get(*list)?;
                        if let IrValue::List(rc) = lst {
                            // The order `list_sorted` and the C runtime's
                            // `iris_list_sort` use: a list of `i32` or
                            // `bool` was left unsorted here while it sorted
                            // natively (known-issues #155).
                            rc.lock().unwrap().sort_by(irvalue_cmp);
                        }
                    }
                    IrInstr::MapKeys { result, map } => {
                        let m = self.get(*map)?;
                        if let IrValue::Map(rc) = m {
                            let keys: Vec<IrValue> = rc
                                .lock()
                                .unwrap()
                                .in_order()
                                .into_iter()
                                .map(|(k, _)| IrValue::Str(k.clone()))
                                .collect();
                            self.values.insert(
                                *result,
                                IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(keys))),
                            );
                        } else {
                            self.values.insert(
                                *result,
                                IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(vec![]))),
                            );
                        }
                    }
                    IrInstr::MapValues { result, map } => {
                        let m = self.get(*map)?;
                        if let IrValue::Map(rc) = m {
                            let vals: Vec<IrValue> = rc
                                .lock()
                                .unwrap()
                                .in_order()
                                .into_iter()
                                .map(|(_, v)| v.clone())
                                .collect();
                            self.values.insert(
                                *result,
                                IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(vals))),
                            );
                        } else {
                            self.values.insert(
                                *result,
                                IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(vec![]))),
                            );
                        }
                    }
                    IrInstr::ListConcat { result, lhs, rhs } => {
                        let l = self.get(*lhs)?;
                        let r = self.get(*rhs)?;
                        let mut combined = vec![];
                        if let IrValue::List(rc) = l {
                            combined.extend(rc.lock().unwrap().iter().cloned());
                        }
                        if let IrValue::List(rc) = r {
                            combined.extend(rc.lock().unwrap().iter().cloned());
                        }
                        self.values.insert(
                            *result,
                            IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(combined))),
                        );
                    }
                    IrInstr::ListSlice {
                        result,
                        list,
                        start,
                        end,
                    } => {
                        let lst = self.get(*list)?;
                        let s = self.get(*start)?;
                        let e = self.get(*end)?;
                        if let IrValue::List(rc) = lst {
                            // Bounds past either end mean that end, as in the
                            // C runtime and for `str`.
                            let items = rc.lock().unwrap();
                            let bound = |v| match v {
                                IrValue::I64(n) => n.clamp(0, items.len() as i64) as usize,
                                _ => 0,
                            };
                            let (from, to) = (bound(s), bound(e));
                            let sliced: Vec<IrValue> = items.get(from..to).unwrap_or(&[]).to_vec();
                            drop(items);
                            self.values.insert(
                                *result,
                                IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(sliced))),
                            );
                        } else {
                            self.values.insert(
                                *result,
                                IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(vec![]))),
                            );
                        }
                    }

                    // ── Phase 59: Process / environment ───────────────────
                    IrInstr::ProcessExit { code } => {
                        let c = self.get(*code)?;
                        let code_val = if let IrValue::I64(n) = c { n as i32 } else { 0 };
                        security::check_process("exit")?;
                        exit_program(code_val);
                    }
                    IrInstr::ProcessArgs { result } => {
                        let args: Vec<IrValue> = crate::program_args()
                            .unwrap_or_else(|| std::env::args().collect())
                            .into_iter()
                            .map(IrValue::Str)
                            .collect();
                        self.values.insert(
                            *result,
                            IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(args))),
                        );
                    }
                    IrInstr::EnvVar { result, name } => {
                        let n = self.get(*name)?;
                        let name_str = if let IrValue::Str(s) = n {
                            s
                        } else {
                            String::new()
                        };
                        match std::env::var(&name_str) {
                            Ok(v) => {
                                self.values.insert(
                                    *result,
                                    IrValue::OptionVal(Some(Box::new(IrValue::Str(v)))),
                                );
                            }
                            Err(_) => {
                                self.values.insert(*result, IrValue::OptionVal(None));
                            }
                        }
                    }
                    // Phase 61: Pattern matching helpers
                    IrInstr::GetVariantTag { result, operand } => {
                        let v = self.get(*operand)?;
                        match v {
                            IrValue::Enum(tag, _) => {
                                self.values.insert(*result, IrValue::I64(tag as i64));
                            }
                            other => {
                                return Err(InterpError::TypeError {
                                    detail: format!("GetVariantTag on non-Enum value: {:?}", other),
                                });
                            }
                        }
                    }
                    IrInstr::StrEq { result, lhs, rhs } => {
                        let lv = self.get(*lhs)?;
                        let rv = self.get(*rhs)?;
                        let eq = match (lv, rv) {
                            (IrValue::Str(a), IrValue::Str(b)) => a == b,
                            _ => false,
                        };
                        self.values.insert(*result, IrValue::Bool(eq));
                    }
                    // Phase 83: GC retain/release — no-op in interpreter (Rc handles it)
                    IrInstr::Retain { .. } => {}
                    IrInstr::Release { .. } => {}
                    // Phase 81: FFI extern calls — interpreter dispatches known names to Rust stubs
                    IrInstr::CallExtern {
                        result,
                        name,
                        args,
                        ret_ty,
                    } => {
                        let arg_vals: Vec<IrValue> = args
                            .iter()
                            .map(|a| self.get(*a))
                            .collect::<Result<Vec<_>, _>>()?;

                        let ret = match self.dispatch_handler(name, &arg_vals)? {
                            Some(handled) => handled,
                            None => self.dispatch_extern(name, &arg_vals, ret_ty)?,
                        };
                        if let Some(r) = result {
                            self.values.insert(*r, ret);
                        }
                    }
                    // Phase 88: TCP network I/O — wire to real TCP via tcp_store
                    IrInstr::TcpConnect { result, host, port } => {
                        let h = match self.get(*host)? {
                            IrValue::Str(s) => s,
                            _ => String::new(),
                        };
                        let p = match self.get(*port)? {
                            IrValue::I64(n) => n,
                            _ => 0,
                        };
                        security::check_network(&h)?;
                        let id = match std::net::TcpStream::connect(format!("{}:{}", h, p)) {
                            Ok(stream) => tcp_store::store_stream(stream),
                            Err(_) => -1,
                        };
                        self.values.insert(*result, IrValue::I64(id));
                    }
                    IrInstr::TcpListen { result, port } => {
                        let p = match self.get(*port)? {
                            IrValue::I64(n) => n,
                            _ => 0,
                        };
                        security::check_network("0.0.0.0")?;
                        let id = match std::net::TcpListener::bind(format!("0.0.0.0:{}", p)) {
                            Ok(listener) => tcp_store::store_listener(listener),
                            Err(_) => -1,
                        };
                        self.values.insert(*result, IrValue::I64(id));
                    }
                    IrInstr::TcpAccept { result, listener } => {
                        let id = match self.get(*listener)? {
                            IrValue::I64(n) => n,
                            _ => -1,
                        };
                        let conn = tcp_store::accept_listener(id).unwrap_or(-1);
                        self.values.insert(*result, IrValue::I64(conn));
                    }
                    IrInstr::TcpRead { result, conn } => {
                        let id = match self.get(*conn)? {
                            IrValue::I64(n) => n,
                            _ => -1,
                        };
                        let data = tcp_store::read_stream(id).unwrap_or_default();
                        self.values.insert(*result, IrValue::Str(data));
                    }
                    IrInstr::TcpWrite { conn, data } => {
                        let id = match self.get(*conn)? {
                            IrValue::I64(n) => n,
                            _ => -1,
                        };
                        let s = match self.get(*data)? {
                            IrValue::Str(s) => s,
                            _ => String::new(),
                        };
                        tcp_store::write_stream(id, &s);
                    }
                    IrInstr::TcpClose { conn } => {
                        let id = match self.get(*conn)? {
                            IrValue::I64(n) => n,
                            _ => -1,
                        };
                        tcp_store::close(id);
                    }
                    IrInstr::StrSplit {
                        result,
                        str_val,
                        delim,
                    } => {
                        let sv = self.get(*str_val)?;
                        let dv = self.get(*delim)?;
                        let (s, d) = match (&sv, &dv) {
                            (IrValue::Str(s), IrValue::Str(d)) => (s.clone(), d.clone()),
                            _ => {
                                return Err(InterpError::TypeError {
                                    detail: "str_split: expected str".into(),
                                })
                            }
                        };
                        let parts: Vec<IrValue> = if d.is_empty() {
                            s.chars().map(|c| IrValue::Str(c.to_string())).collect()
                        } else {
                            s.split(d.as_str())
                                .map(|p| IrValue::Str(p.to_owned()))
                                .collect()
                        };
                        let list = IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(parts)));
                        self.values.insert(*result, list);
                    }
                    IrInstr::StrJoin {
                        result,
                        list_val,
                        delim,
                    } => {
                        let lv = self.get(*list_val)?;
                        let dv = self.get(*delim)?;
                        let d = if let IrValue::Str(s) = &dv {
                            s.clone()
                        } else {
                            return Err(InterpError::TypeError {
                                detail: "str_join: delim must be str".into(),
                            });
                        };
                        let joined = if let IrValue::List(cells) = &lv {
                            cells
                                .lock()
                                .unwrap()
                                .iter()
                                .map(|v| {
                                    if let IrValue::Str(s) = v {
                                        s.clone()
                                    } else {
                                        format!("{}", v)
                                    }
                                })
                                .collect::<Vec<_>>()
                                .join(&d)
                        } else {
                            return Err(InterpError::TypeError {
                                detail: "str_join: expected list<str>".into(),
                            });
                        };
                        self.values.insert(*result, IrValue::Str(joined));
                    }
                    IrInstr::NowMs { result } => {
                        use std::time::{SystemTime, UNIX_EPOCH};
                        let ms = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_millis() as i64)
                            .unwrap_or(0);
                        self.values.insert(*result, IrValue::I64(ms));
                    }
                    IrInstr::SleepMs { result, ms } => {
                        let n = match self.get(*ms)? {
                            IrValue::I64(n) => n,
                            _ => {
                                return Err(InterpError::TypeError {
                                    detail: "sleep_ms: expected i64".into(),
                                })
                            }
                        };
                        threads::pause(n)?;
                        self.values.insert(*result, IrValue::I64(0));
                    }
                    // Effect handler instructions
                    IrInstr::PushHandler { arms } => {
                        let arms = arms
                            .iter()
                            .map(|arm| {
                                let closure = arm.closure.map(|c| self.get(c));
                                Ok((arm.clone(), closure.transpose()?))
                            })
                            .collect::<Result<Vec<_>, InterpError>>()?;
                        HANDLERS.with_borrow_mut(|handlers| {
                            let outer = handlers.take();
                            *handlers = Some(Arc::new(HandlerFrame { arms, outer }));
                        });
                    }
                    IrInstr::PopHandler { .. } => {
                        HANDLERS.with_borrow_mut(|handlers| {
                            *handlers = handlers.take().and_then(|frame| frame.outer.clone());
                        });
                    }
                    IrInstr::ResumeCont {
                        cont,
                        value,
                        result,
                    } => {
                        // Look up the continuation value to get its resume cell.
                        let cell = match self.values.get(cont) {
                            Some(IrValue::Continuation { resume_value }) => resume_value.clone(),
                            _ => {
                                return Err(InterpError::Unsupported {
                                    detail: "resume called on non-continuation value".into(),
                                });
                            }
                        };
                        let v = self.get(*value)?.clone();
                        *cell.lock().unwrap() = Some(v.clone());
                        self.values.insert(*result, v);
                    }
                    // Phase 104: BuiltinCall — unified dispatch for new builtins
                    IrInstr::BuiltinCall {
                        result,
                        name,
                        args,
                        result_ty: _,
                    } => {
                        let arg_vals: Vec<IrValue> = args
                            .iter()
                            .map(|a| self.get(*a))
                            .collect::<Result<Vec<_>, _>>()?;

                        // Handle closure-invoking builtins here (need `self` for function dispatch).
                        let ret = match name.as_str() {
                            "transaction_begin" => IrValue::I64(transaction_begin()),
                            "transaction_commit" => IrValue::I64(transaction_commit()),
                            "transaction_rollback" => IrValue::I64(transaction_rollback()),
                            "transaction_depth" => IrValue::I64(transaction_depth()),
                            "tensor_from_lists" | "tensor_to_list" | "tensor_tape"
                            | "tensor_add" | "tensor_sub" | "tensor_mul" | "tensor_div"
                            | "tensor_matmul" | "tensor_relu" | "tensor_sigmoid"
                            | "tensor_tanh_act" | "tensor_sum_all" | "tensor_backward"
                            | "tensor_grad" | "tensor_item" => {
                                self.builtin_tensor_ad(name, &arg_vals)?
                            }
                            "list_map" => self.builtin_list_map(&arg_vals)?,
                            "list_filter" => self.builtin_list_filter(&arg_vals)?,
                            "list_reduce" => self.builtin_list_reduce(&arg_vals)?,
                            "par_map" => self.builtin_par_map(&arg_vals)?,
                            name if name.starts_with("async_") => {
                                self.builtin_async(name, &arg_vals)?
                            }
                            "state_get" | "state_set" => self.builtin_state(name, &arg_vals)?,
                            _ => interp_builtin(name, &arg_vals)?,
                        };
                        self.values.insert(*result, ret);
                    }
                }
            }

            // If we fall through the block without hitting a terminator,
            // something is wrong with the IR (ValidatePass would have caught it).
            return Err(InterpError::Unsupported {
                detail: format!("block {} has no terminator", current),
            });
        }
    }

    /// Program state (`var` at the top level): `state_get(name)` and
    /// `state_set(name, value)`.
    fn builtin_state(&mut self, name: &str, args: &[IrValue]) -> Result<IrValue, InterpError> {
        let module = self.module.ok_or_else(|| InterpError::Unsupported {
            detail: "program state needs module context".into(),
        })?;
        let Some(IrValue::Str(var)) = args.first() else {
            return Err(InterpError::TypeError {
                detail: format!(
                    "{name} expects a state variable name, got {:?}",
                    args.first()
                ),
            });
        };
        let key = module_key(module);
        if name == "state_set" {
            let value = args.get(1).cloned().unwrap_or(IrValue::Unit);
            lock_ignoring_poison(&PROGRAM_STATE).insert((key, var.clone()), value);
            return Ok(IrValue::I64(0));
        }
        lock_ignoring_poison(&PROGRAM_STATE)
            .get(&(key, var.clone()))
            .cloned()
            .ok_or_else(|| InterpError::Panic {
                msg: format!(
                    "program state '{var}' was read before it was given a value \
                     (an initializer may read a variable declared after it)"
                ),
            })
    }

    /// The task runtime behind `async def` / `await` (see `async_exec`).
    fn builtin_async(&mut self, name: &str, args: &[IrValue]) -> Result<IrValue, InterpError> {
        fn task(value: Option<&IrValue>, name: &str) -> Result<async_exec::TaskRef, InterpError> {
            match value {
                Some(IrValue::Task(task)) => Ok(Arc::clone(task)),
                other => Err(InterpError::TypeError {
                    detail: format!("{name} expects a task, got {other:?}"),
                }),
            }
        }
        fn int(value: Option<&IrValue>, name: &str) -> Result<i64, InterpError> {
            match value {
                Some(IrValue::I64(n)) => Ok(*n),
                Some(IrValue::I32(n)) => Ok(i64::from(*n)),
                other => Err(InterpError::TypeError {
                    detail: format!("{name} expects an integer, got {other:?}"),
                }),
            }
        }
        let unit = IrValue::I64(0);
        Ok(match name {
            "async_task_new" => match args.first() {
                Some(IrValue::Str(poll_fn)) => IrValue::Task(async_exec::task_new(poll_fn)),
                other => {
                    return Err(InterpError::TypeError {
                        detail: format!("async_task_new expects a function name, got {other:?}"),
                    })
                }
            },
            // Spill slots share the frame: a cloned `IrValue` keeps the value
            // alive exactly as a register would.
            "async_frame_set" | "async_spill" => {
                let value = args.get(2).cloned().unwrap_or(IrValue::Unit);
                async_exec::frame_set(&task(args.first(), name)?, int(args.get(1), name)?, value)?;
                unit
            }
            "async_frame_get" | "async_reload" => {
                async_exec::frame_get(&task(args.first(), name)?, int(args.get(1), name)?)?
            }
            "async_state" => IrValue::I64(async_exec::state(&task(args.first(), name)?)),
            "async_set_state" => {
                async_exec::set_state(&task(args.first(), name)?, int(args.get(1), name)?);
                unit
            }
            "async_schedule" => {
                async_exec::schedule(&task(args.first(), name)?);
                unit
            }
            "async_is_done" => IrValue::Bool(async_exec::is_done(&task(args.first(), name)?)),
            "async_cancel" => {
                async_exec::cancel(&task(args.first(), name)?);
                unit
            }
            // Tasks here are reference counted already: dropping the handle
            // is enough.
            "async_release" => unit,
            "async_is_cancelled" => {
                IrValue::Bool(async_exec::is_cancelled(&task(args.first(), name)?))
            }
            // Either several tasks, or one list of tasks.
            "async_any" => {
                let mut inputs = Vec::new();
                let items: Vec<IrValue> = match args {
                    [IrValue::List(list)] => list.lock().unwrap_or_else(|p| p.into_inner()).clone(),
                    _ => args.to_vec(),
                };
                for item in &items {
                    inputs.push(task(Some(item), name)?);
                }
                IrValue::Task(async_exec::any(inputs))
            }
            "async_wait" => {
                async_exec::wait(&task(args.first(), name)?, &task(args.get(1), name)?);
                unit
            }
            "async_complete" => {
                let value = args.get(1).cloned().unwrap_or(IrValue::Unit);
                async_exec::complete(&task(args.first(), name)?, value);
                unit
            }
            "async_result" => async_exec::result(&task(args.first(), name)?)?,
            "async_sleep" => IrValue::Task(async_exec::sleep(int(args.first(), name)?)),
            "async_yield" => IrValue::Task(async_exec::yield_now()),
            "async_readable" => {
                let handle = int(args.first(), name)?;
                IrValue::Task(async_exec::readable(tcp_store::raw_socket(handle)))
            }
            "async_writable" => {
                let handle = int(args.first(), name)?;
                IrValue::Task(async_exec::writable(tcp_store::raw_socket(handle)))
            }
            "async_recv" => match args.first() {
                Some(IrValue::Chan(channel)) => {
                    IrValue::Task(async_exec::recv(Arc::clone(channel)))
                }
                other => {
                    return Err(InterpError::TypeError {
                        detail: format!("async_recv expects a channel, got {other:?}"),
                    })
                }
            },
            "async_block_on" => {
                let target = task(args.first(), name)?;
                let module = self.module.ok_or_else(|| InterpError::Unsupported {
                    detail: "await needs module context to run tasks".into(),
                })?;
                async_exec::block_on(&target, self.task_poller(module))?
            }
            "async_await" => {
                return Err(InterpError::Unsupported {
                    detail: "internal error: an await was not lowered into a state machine".into(),
                })
            }
            other => {
                return Err(InterpError::Unsupported {
                    detail: format!("unknown async builtin '{other}'"),
                })
            }
        })
    }

    /// Polls a task by running its poll function in a nested interpreter.
    fn task_poller<'p>(
        &self,
        module: &'p IrModule,
    ) -> impl FnMut(&async_exec::TaskRef, &str) -> Result<(), InterpError> + 'p {
        let opts = self.opts;
        let depth = self.depth;
        move |task, poll_fn| {
            let function =
                module
                    .function_by_name(poll_fn)
                    .ok_or_else(|| InterpError::Unsupported {
                        detail: format!("task poll function '{poll_fn}' is undefined"),
                    })?;
            // A task's own handlers are in force only while it runs.
            let here = HANDLERS.with_borrow(Clone::clone);
            let own = async_exec::take_handlers(task);
            let has_own = own.is_some();
            if has_own {
                HANDLERS.set(own);
            }
            let mut sub = Interpreter::new(Some(module), opts, depth + 1);
            let result = sub.run(function, &[IrValue::Task(Arc::clone(task))]);
            let after = HANDLERS.replace(here.clone());
            let changed = after.as_ref().map(Arc::as_ptr) != here.as_ref().map(Arc::as_ptr);
            if (has_own || changed) && !async_exec::is_done(task) {
                async_exec::keep_handlers(task, after);
            }
            result.map(|_| ())
        }
    }

    /// A blocking channel receive that keeps this thread's tasks running
    /// while it waits, so a task created here can send the awaited value.
    fn recv_running_tasks(&self, q: &Arc<SharedChannel>) -> Result<IrValue, InterpError> {
        let take = |q: &SharedChannel| {
            let value = q
                .queue
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .pop_front();
            if value.is_some() {
                q.not_full.notify_one();
            }
            value
        };
        loop {
            let epoch = async_exec::wake_epoch();
            if let Some(value) = take(q) {
                return Ok(value);
            }
            let step = match self.module {
                Some(module) => async_exec::step(&mut self.task_poller(module))?,
                None => async_exec::Step::Empty,
            };
            match step {
                async_exec::Step::Progress => {}
                async_exec::Step::Idle(wait) => {
                    threads::go_on()?;
                    async_exec::idle_wait(epoch, wait.min(threads::LOOK));
                }
                async_exec::Step::Empty => {
                    // No task here can produce the value: wait for another thread.
                    let mut queue = q.queue.lock().unwrap_or_else(|p| p.into_inner());
                    while queue.is_empty() {
                        queue = threads::wait(&q.not_empty, queue)?;
                    }
                    let value = queue.pop_front();
                    q.not_full.notify_one();
                    if let Some(value) = value {
                        return Ok(value);
                    }
                }
            }
        }
    }

    /// Looks up a value by ID, returning a clone.
    fn get(&self, id: ValueId) -> Result<IrValue, InterpError> {
        self.look(id).cloned()
    }

    /// The value itself. A record or an array is as long to copy as it is.
    fn look(&self, id: ValueId) -> Result<&IrValue, InterpError> {
        self.values
            .get(&id)
            .ok_or(InterpError::UndefinedValue { id: id.0 })
    }

    /// Binds a target block's parameters to the provided argument values.
    fn bind_block_params(
        &mut self,
        func: &IrFunction,
        block: BlockId,
        args: &[ValueId],
    ) -> Result<(), InterpError> {
        let block_ref = func
            .block(block)
            .ok_or(InterpError::UndefinedValue { id: block.0 })?;
        // Read every argument before writing any parameter (parallel copy),
        // into a buffer kept between branches instead of a new vector each.
        let mut arg_vals = std::mem::take(&mut self.arg_scratch);
        arg_vals.clear();
        for &v in args {
            match self.values.get(&v) {
                Some(val) => arg_vals.push(val.clone()),
                None => {
                    self.arg_scratch = arg_vals;
                    return Err(InterpError::UndefinedValue { id: v.0 });
                }
            }
        }
        let tracking_tape = !self.tape_nodes.is_empty();
        for ((param, arg), val) in block_ref
            .params
            .iter()
            .zip(args.iter())
            .zip(arg_vals.drain(..))
        {
            let tape_node = match &val {
                IrValue::TapeNode { .. } => Some(val.clone()),
                _ if tracking_tape => self.tape_nodes.get(arg).cloned(),
                _ => None,
            };
            if let Some(node) = tape_node {
                self.tape_nodes.insert(param.id, node);
            } else if tracking_tape {
                // Block parameter IDs are reused on every loop iteration.  A
                // stale alias from the preceding edge must not be mistaken for
                // the current argument's graph.
                self.tape_nodes.remove(&param.id);
            }
            self.values.insert(param.id, val);
        }
        self.arg_scratch = arg_vals;
        Ok(())
    }

    /// Computes a flat row-major index into a tensor from multi-dimensional indices.
    fn compute_flat_index(&self, tv: &IrValue, indices: &[ValueId]) -> Result<usize, InterpError> {
        if let IrValue::Tensor(cell, shape) = tv {
            let len = cell.lock().unwrap().len();
            // One index is a flat, row-major position; otherwise every
            // dimension is indexed -- the native backend's rule. Fewer used to
            // fill the rest with 0, and more indexed past the shape.
            if indices.len() == 1 {
                let idx = match self.values.get(&indices[0]) {
                    Some(IrValue::I64(n)) => *n,
                    Some(IrValue::I32(n)) => *n as i64,
                    _ => {
                        return Err(InterpError::TypeError {
                            detail: "tensor index must be integer".into(),
                        })
                    }
                };
                if idx < 0 || idx as usize >= len {
                    return Err(InterpError::IndexOutOfBounds { idx, len });
                }
                return Ok(idx as usize);
            }
            if !indices.is_empty() && indices.len() != shape.len() {
                return Err(InterpError::TensorIndex {
                    detail: format!(
                        "a tensor of rank {} takes {} indices, or one flat index, but {} were given",
                        shape.len(),
                        shape.len(),
                        indices.len()
                    ),
                });
            }
            // Compute row-major strides.
            let mut strides = vec![1usize; shape.len()];
            for i in (0..shape.len().saturating_sub(1)).rev() {
                strides[i] = strides[i + 1] * shape[i + 1];
            }
            let mut flat = 0usize;
            for (dim_idx, &idx_vid) in indices.iter().enumerate() {
                let idx_v = self
                    .values
                    .get(&idx_vid)
                    .ok_or(InterpError::UndefinedValue { id: idx_vid.0 })?;
                let idx = match idx_v {
                    IrValue::I64(n) => *n,
                    IrValue::I32(n) => *n as i64,
                    _ => {
                        return Err(InterpError::TypeError {
                            detail: "tensor index must be integer".into(),
                        })
                    }
                };
                let dim_size = shape[dim_idx];
                if idx < 0 || idx as usize >= dim_size {
                    return Err(InterpError::TensorIndex {
                        detail: format!(
                            "index {idx} is out of bounds for dimension {dim_idx} of length {dim_size}"
                        ),
                    });
                }
                flat += (idx as usize) * strides[dim_idx];
            }
            if flat >= len {
                return Err(InterpError::IndexOutOfBounds {
                    idx: flat as i64,
                    len,
                });
            }
            Ok(flat)
        } else {
            Err(InterpError::TypeError {
                detail: "expected tensor for index computation".into(),
            })
        }
    }

    // ------------------------------------------------------------------
    // Closure-invoking list builtins (need `self` to dispatch functions)
    // ------------------------------------------------------------------

    /// Calls a closure value with the given arguments, returning the result.
    fn call_closure_val(
        &mut self,
        closure: &IrValue,
        call_args: &[IrValue],
    ) -> Result<IrValue, InterpError> {
        let (fn_name, captured) = match closure {
            IrValue::Closure {
                fn_name, captured, ..
            } => (fn_name.clone(), captured.clone()),
            other => {
                return Err(InterpError::TypeError {
                    detail: format!("expected closure, got {:?}", other),
                })
            }
        };
        let callee = self
            .module
            .and_then(|m| m.function_by_name(&fn_name))
            .ok_or_else(|| InterpError::Unsupported {
                detail: format!("undefined closure function: {}", fn_name),
            })?;
        let mut args_full: Vec<IrValue> = captured;
        args_full.extend_from_slice(call_args);
        if self.depth >= self.opts.max_depth {
            return Err(InterpError::StackOverflow {
                limit: self.opts.max_depth,
            });
        }
        let mut sub = Interpreter::new(self.module, self.opts, self.depth + 1);
        let ret = sub.run(callee, &args_full)?;
        Ok(ret.into_iter().next().unwrap_or(IrValue::Unit))
    }

    /// list_map(list, closure) — apply closure to each element, return new list.
    fn builtin_tensor_ad(&mut self, name: &str, args: &[IrValue]) -> Result<IrValue, InterpError> {
        fn tensor(value: &IrValue) -> Option<(Vec<f32>, Vec<usize>)> {
            match value {
                IrValue::Tensor(data, shape) => Some((data.lock().unwrap().clone(), shape.clone())),
                IrValue::TapeNode { primal, .. } => tensor(primal),
                _ => None,
            }
        }

        fn tensor_node(
            op: &str,
            data: Vec<f32>,
            shape: Vec<usize>,
            parents: &[IrValue],
        ) -> IrValue {
            let primal = IrValue::tensor(data, shape);
            if parents
                .iter()
                .any(|parent| matches!(parent, IrValue::TapeNode { .. }))
            {
                IrValue::TapeNode {
                    id: NEXT_TAPE_NODE_ID.fetch_add(1, Ordering::Relaxed),
                    primal: Box::new(primal),
                    op: op.to_owned(),
                    parents: TapeParents::new(parents.to_vec()),
                }
            } else {
                primal
            }
        }

        fn tensor_error(name: &str) -> InterpError {
            InterpError::TypeError {
                detail: format!("{} expects differentiable tensor arguments", name),
            }
        }

        match name {
            "tensor_from_lists" => {
                let IrValue::List(data) = &args[0] else {
                    return Err(tensor_error(name));
                };
                let IrValue::List(shape) = &args[1] else {
                    return Err(tensor_error(name));
                };
                let data: Vec<f32> = data
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|value| match value {
                        IrValue::F64(v) => *v as f32,
                        IrValue::F32(v) => *v,
                        IrValue::I64(v) => *v as f32,
                        _ => 0.0,
                    })
                    .collect();
                let invalid = || InterpError::TypeError {
                    detail: "invalid tensor shape for input data".into(),
                };
                let shape = shape
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|value| match value {
                        IrValue::I64(v) => usize::try_from(*v).ok(),
                        IrValue::I32(v) => usize::try_from(*v).ok(),
                        _ => None,
                    })
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(invalid)?;
                let count = shape.iter().try_fold(1usize, |n, &dim| n.checked_mul(dim));
                if shape.is_empty() || count != Some(data.len()) {
                    return Err(invalid());
                }
                Ok(IrValue::tensor(data, shape))
            }
            "tensor_to_list" => {
                let (data, _) = tensor(&args[0]).ok_or_else(|| tensor_error(name))?;
                Ok(IrValue::List(Arc::new(Mutex::new(
                    data.into_iter().map(|v| IrValue::F64(v as f64)).collect(),
                ))))
            }
            "tensor_tape" => {
                let (data, shape) = tensor(&args[0]).ok_or_else(|| tensor_error(name))?;
                Ok(IrValue::TapeNode {
                    id: NEXT_TAPE_NODE_ID.fetch_add(1, Ordering::Relaxed),
                    primal: Box::new(IrValue::tensor(data, shape)),
                    op: "tensor_leaf".into(),
                    parents: TapeParents::default(),
                })
            }
            "tensor_add" | "tensor_sub" | "tensor_mul" | "tensor_div" => {
                let (left, shape) = tensor(&args[0]).ok_or_else(|| tensor_error(name))?;
                let (right, right_shape) = tensor(&args[1]).ok_or_else(|| tensor_error(name))?;
                if left.len() != right.len() || shape != right_shape {
                    return Err(InterpError::TypeError {
                        detail: format!("{} requires equal tensor shapes", name),
                    });
                }
                let data = left
                    .iter()
                    .zip(right.iter())
                    .map(|(a, b)| match name {
                        "tensor_add" => a + b,
                        "tensor_sub" => a - b,
                        "tensor_mul" => a * b,
                        _ => a / b,
                    })
                    .collect();
                Ok(tensor_node(name, data, shape, args))
            }
            "tensor_matmul" => {
                let (left, left_shape) = tensor(&args[0]).ok_or_else(|| tensor_error(name))?;
                let (right, right_shape) = tensor(&args[1]).ok_or_else(|| tensor_error(name))?;
                if left_shape.len() != 2
                    || right_shape.len() != 2
                    || left_shape[1] != right_shape[0]
                {
                    return Err(InterpError::TypeError {
                        detail: "tensor_matmul requires [M,K] and [K,N]".into(),
                    });
                }
                let (m, k, n) = (left_shape[0], left_shape[1], right_shape[1]);
                let mut data = vec![0.0; m * n];
                for i in 0..m {
                    for p in 0..k {
                        for j in 0..n {
                            data[i * n + j] += left[i * k + p] * right[p * n + j];
                        }
                    }
                }
                Ok(tensor_node(name, data, vec![m, n], args))
            }
            "tensor_relu" | "tensor_sigmoid" | "tensor_tanh_act" => {
                let (input, shape) = tensor(&args[0]).ok_or_else(|| tensor_error(name))?;
                let data = input
                    .iter()
                    .map(|x| match name {
                        "tensor_relu" => x.max(0.0),
                        "tensor_sigmoid" => 1.0 / (1.0 + (-x).exp()),
                        _ => x.tanh(),
                    })
                    .collect();
                Ok(tensor_node(name, data, shape, args))
            }
            "tensor_sum_all" => {
                let (input, _) = tensor(&args[0]).ok_or_else(|| tensor_error(name))?;
                Ok(tensor_node(name, vec![input.iter().sum()], vec![1], args))
            }
            "tensor_item" => {
                let (data, _) = tensor(&args[0]).ok_or_else(|| tensor_error(name))?;
                Ok(IrValue::F64(data.first().copied().unwrap_or(0.0) as f64))
            }
            "tensor_backward" => {
                fn node_id(value: &IrValue) -> Option<u64> {
                    if let IrValue::TapeNode { id, .. } = value {
                        Some(*id)
                    } else {
                        None
                    }
                }
                fn accumulate(
                    grads: &mut HashMap<u64, Vec<f32>>,
                    parent: &IrValue,
                    delta: Vec<f32>,
                ) {
                    let Some(id) = node_id(parent) else { return };
                    let entry = grads.entry(id).or_insert_with(|| vec![0.0; delta.len()]);
                    if entry.len() == delta.len() {
                        for (dst, src) in entry.iter_mut().zip(delta) {
                            *dst += src;
                        }
                    }
                }

                let loss = args.first().ok_or_else(|| tensor_error(name))?;
                let IrValue::TapeNode { id: loss_id, .. } = loss else {
                    return Err(InterpError::TypeError {
                        detail: "dtensor_backward requires a taped tensor loss".into(),
                    });
                };
                let (loss_data, _) = tensor(loss).ok_or_else(|| tensor_error(name))?;
                let order = tape_order(loss);
                let mut grads = HashMap::new();
                grads.insert(*loss_id, vec![1.0; loss_data.len()]);
                for node in order.into_iter().rev() {
                    let IrValue::TapeNode {
                        id, op, parents, ..
                    } = &node
                    else {
                        continue;
                    };
                    let Some(grad) = grads.get(id).cloned() else {
                        continue;
                    };
                    match op.as_str() {
                        "tensor_add" => {
                            accumulate(&mut grads, &parents[0], grad.clone());
                            accumulate(&mut grads, &parents[1], grad);
                        }
                        "tensor_sub" => {
                            accumulate(&mut grads, &parents[0], grad.clone());
                            accumulate(
                                &mut grads,
                                &parents[1],
                                grad.into_iter().map(|g| -g).collect(),
                            );
                        }
                        "tensor_mul" | "tensor_div" => {
                            let (a, _) = tensor(&parents[0]).unwrap();
                            let (b, _) = tensor(&parents[1]).unwrap();
                            if op == "tensor_mul" {
                                accumulate(
                                    &mut grads,
                                    &parents[0],
                                    grad.iter().zip(&b).map(|(g, b)| g * b).collect(),
                                );
                                accumulate(
                                    &mut grads,
                                    &parents[1],
                                    grad.iter().zip(&a).map(|(g, a)| g * a).collect(),
                                );
                            } else {
                                accumulate(
                                    &mut grads,
                                    &parents[0],
                                    grad.iter().zip(&b).map(|(g, b)| g / b).collect(),
                                );
                                accumulate(
                                    &mut grads,
                                    &parents[1],
                                    grad.iter()
                                        .zip(&a)
                                        .zip(&b)
                                        .map(|((g, a), b)| -g * a / (b * b))
                                        .collect(),
                                );
                            }
                        }
                        "tensor_relu" | "tensor_sigmoid" | "tensor_tanh_act" => {
                            let (x, _) = tensor(&parents[0]).unwrap();
                            let delta = grad
                                .iter()
                                .zip(x)
                                .map(|(g, x)| match op.as_str() {
                                    "tensor_relu" => {
                                        if x > 0.0 {
                                            *g
                                        } else {
                                            0.0
                                        }
                                    }
                                    "tensor_sigmoid" => {
                                        let s = 1.0 / (1.0 + (-x).exp());
                                        g * s * (1.0 - s)
                                    }
                                    _ => {
                                        let t = x.tanh();
                                        g * (1.0 - t * t)
                                    }
                                })
                                .collect();
                            accumulate(&mut grads, &parents[0], delta);
                        }
                        "tensor_sum_all" => {
                            let (x, _) = tensor(&parents[0]).unwrap();
                            accumulate(&mut grads, &parents[0], vec![grad[0]; x.len()]);
                        }
                        "tensor_matmul" => {
                            let (a, ashape) = tensor(&parents[0]).unwrap();
                            let (b, bshape) = tensor(&parents[1]).unwrap();
                            let (m, k, n) = (ashape[0], ashape[1], bshape[1]);
                            let mut da = vec![0.0; a.len()];
                            let mut db = vec![0.0; b.len()];
                            for i in 0..m {
                                for p in 0..k {
                                    for j in 0..n {
                                        da[i * k + p] += grad[i * n + j] * b[p * n + j];
                                        db[p * n + j] += a[i * k + p] * grad[i * n + j];
                                    }
                                }
                            }
                            accumulate(&mut grads, &parents[0], da);
                            accumulate(&mut grads, &parents[1], db);
                        }
                        _ => {}
                    }
                }
                self.tensor_tape_grads = grads;
                Ok(IrValue::I64(1))
            }
            "tensor_grad" => {
                let IrValue::TapeNode { id, .. } = &args[0] else {
                    return Err(InterpError::TypeError {
                        detail: "dtensor_grad requires a taped tensor".into(),
                    });
                };
                let (_, shape) = tensor(&args[0]).ok_or_else(|| tensor_error(name))?;
                let data = self
                    .tensor_tape_grads
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| vec![0.0; shape.iter().copied().product()]);
                Ok(IrValue::tensor(data, shape))
            }
            _ => Err(InterpError::Unsupported {
                detail: format!("unknown tensor AD builtin {name}"),
            }),
        }
    }

    fn builtin_list_map(&mut self, args: &[IrValue]) -> Result<IrValue, InterpError> {
        if args.len() < 2 {
            return Err(InterpError::TypeError {
                detail: "list_map: expected 2 arguments (list, closure)".into(),
            });
        }
        let items = match &args[0] {
            IrValue::List(rc) => rc.lock().unwrap().clone(),
            _ => {
                return Err(InterpError::TypeError {
                    detail: "list_map: first argument must be a list".into(),
                })
            }
        };
        let closure = &args[1];
        let mut result = Vec::with_capacity(items.len());
        for item in &items {
            let mapped = self.call_closure_val(closure, std::slice::from_ref(item))?;
            result.push(mapped);
        }
        Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
            result,
        ))))
    }

    /// list_filter(list, closure) — keep elements where closure returns true.
    fn builtin_list_filter(&mut self, args: &[IrValue]) -> Result<IrValue, InterpError> {
        if args.len() < 2 {
            return Err(InterpError::TypeError {
                detail: "list_filter: expected 2 arguments (list, closure)".into(),
            });
        }
        let items = match &args[0] {
            IrValue::List(rc) => rc.lock().unwrap().clone(),
            _ => {
                return Err(InterpError::TypeError {
                    detail: "list_filter: first argument must be a list".into(),
                })
            }
        };
        let closure = &args[1];
        let mut result = Vec::new();
        for item in &items {
            let keep = self.call_closure_val(closure, std::slice::from_ref(item))?;
            let truthy = match &keep {
                IrValue::Bool(b) => *b,
                IrValue::I64(n) => *n != 0,
                IrValue::I32(n) => *n != 0,
                IrValue::U64(_) => true,
                _ => true,
            };
            if truthy {
                result.push(item.clone());
            }
        }
        Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
            result,
        ))))
    }

    /// list_reduce(list, initial, closure) — fold list with closure(accumulator, element).
    fn builtin_list_reduce(&mut self, args: &[IrValue]) -> Result<IrValue, InterpError> {
        if args.len() < 3 {
            return Err(InterpError::TypeError {
                detail: "list_reduce: expected 3 arguments (list, initial, closure)".into(),
            });
        }
        let items = match &args[0] {
            IrValue::List(rc) => rc.lock().unwrap().clone(),
            _ => {
                return Err(InterpError::TypeError {
                    detail: "list_reduce: first argument must be a list".into(),
                })
            }
        };
        let mut acc = args[1].clone();
        let closure = &args[2];
        for item in &items {
            acc = self.call_closure_val(closure, &[acc.clone(), item.clone()])?;
        }
        Ok(acc)
    }

    /// par_map(list, closure) — apply closure to each element in parallel.
    fn builtin_par_map(&mut self, args: &[IrValue]) -> Result<IrValue, InterpError> {
        if args.len() < 2 {
            return Err(InterpError::TypeError {
                detail: "par_map: expected 2 arguments (list, closure)".into(),
            });
        }
        let items = match &args[0] {
            IrValue::List(rc) => rc.lock().unwrap().clone(),
            _ => {
                return Err(InterpError::TypeError {
                    detail: "par_map: first argument must be a list".into(),
                })
            }
        };
        let closure = &args[1];
        let module_raw: usize = self
            .module
            .map(|m| m as *const IrModule as usize)
            .unwrap_or(0);
        let opts = self.opts;
        let depth = self.depth;
        let n = items.len();
        // Extract closure info
        let (fn_name, captured) = match closure {
            IrValue::Closure {
                fn_name, captured, ..
            } => (fn_name.clone(), captured.clone()),
            _ => {
                return Err(InterpError::TypeError {
                    detail: "par_map: second argument must be a closure".into(),
                })
            }
        };
        let mut handles = Vec::with_capacity(n);
        for elem in items {
            let callee_fn = fn_name.clone();
            let callee_captures = captured.clone();
            let inherited = threads::Inherited::here();
            let handle = threads::with_stack()
                .spawn(move || {
                    inherited.enter();
                    let module: Option<&IrModule> = if module_raw == 0 {
                        None
                    } else {
                        Some(unsafe { &*(module_raw as *const IrModule) })
                    };
                    let mut sub = Interpreter::new(module, opts, depth + 1);
                    if let Some(func) = sub.module.and_then(|m| m.function_by_name(&callee_fn)) {
                        let func = func.clone();
                        // Captures are prepended before explicit args (same as CallClosure)
                        let mut call_args: Vec<IrValue> = callee_captures;
                        call_args.push(elem);
                        let ret_vals = sub.run(&func, &call_args)?;
                        // run returns Vec<IrValue> — return first (or Unit if empty)
                        Ok(ret_vals.into_iter().next().unwrap_or(IrValue::Unit))
                    } else {
                        Err(InterpError::Unsupported {
                            detail: format!("par_map: unknown function: {}", callee_fn),
                        })
                    }
                })
                .expect("a thread for the program");
            handles.push(handle);
        }
        let mut results = Vec::with_capacity(n);
        for h in handles {
            match h.join() {
                Ok(Ok(val)) => results.push(val),
                Ok(Err(e)) => return Err(e),
                Err(_) => {
                    return Err(InterpError::Unsupported {
                        detail: "par_map: thread panicked".to_string(),
                    })
                }
            }
        }
        Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
            results,
        ))))
    }

    /// What the innermost handler in force gives for the operation `name`,
    /// or `None` when no handler answers it.
    fn dispatch_handler(
        &mut self,
        name: &str,
        args: &[IrValue],
    ) -> Result<Option<IrValue>, InterpError> {
        let here = HANDLERS.with_borrow(Clone::clone);
        let mut frame = here.clone();
        while let Some(installed) = frame {
            let found = installed.arms.iter().find(|(a, _)| a.effect_name == name);
            let Some((arm, closure)) = found else {
                frame = installed.outer.clone();
                continue;
            };
            let handler = self
                .module
                .and_then(|m| m.function_by_name(&arm.func_name))
                .ok_or_else(|| InterpError::Unsupported {
                    detail: format!("undefined effect handler: {}", arm.func_name),
                })?;
            let resumed = arm.has_resume.then(|| Arc::new(Mutex::new(None)));
            let mut call_args = Vec::with_capacity(arm.num_args + 1);
            if let Some(cell) = &resumed {
                call_args.push(IrValue::Continuation {
                    resume_value: Arc::clone(cell),
                });
            }
            call_args.extend(args.iter().take(arm.num_args).cloned());
            call_args.extend(closure.clone());
            let mut sub = Interpreter::new(self.module, self.opts, self.depth + 1);
            // The arm runs outside the block it handles: an operation it
            // performs itself goes to the handlers around that block.
            HANDLERS.set(installed.outer.clone());
            let ret = sub.run(handler, &call_args);
            HANDLERS.set(here);
            let ret = ret?;
            // What it resumed with, or else its own value.
            let value = resumed
                .and_then(|cell| lock_ignoring_poison(&cell).take())
                .or_else(|| ret.into_iter().next())
                .unwrap_or(IrValue::I64(0));
            return Ok(Some(value));
        }
        Ok(None)
    }

    /// Dispatch an extern call by name to a built-in Rust stub.
    /// Unknown extern names return an Unsupported error.
    fn dispatch_extern(
        &self,
        name: &str,
        args: &[IrValue],
        ret_ty: &IrType,
    ) -> Result<IrValue, InterpError> {
        match name {
            // `spawn` bodies run on threads here; report the logical worker
            // count the native pool would use.
            "iris_async_worker_count" => Ok(IrValue::I64(
                std::thread::available_parallelism()
                    .map(|count| count.get() as i64)
                    .unwrap_or(1),
            )),
            "iris_async_queued_tasks" => Ok(IrValue::I64(0)),
            "iris_ui_pool_begin"
            | "iris_ui_pool_pause"
            | "iris_ui_pool_resume"
            | "iris_ui_pool_destroy" => Ok(IrValue::I64(0)),
            "iris_current_task_cancelled_i64" => Ok(IrValue::I64(
                if CURRENT_INTERP_TASK_GROUP.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .is_some_and(|group| group.lock().unwrap().cancelled)
                }) {
                    1
                } else {
                    0
                },
            )),
            "iris_task_group_is_cancelled_i64" => Ok(IrValue::I64(
                if matches!(
                    args.first(),
                    Some(IrValue::TaskGroup(group)) if group.lock().unwrap().cancelled
                ) {
                    1
                } else {
                    0
                },
            )),
            "iris_serial_open" => Ok(IrValue::I64(files::open_serial(
                &str_arg(&args[0]),
                i64_arg(&args[1]),
            )?)),
            "iris_serial_receive" => Ok(IrValue::List(Arc::new(Mutex::new(
                files::receive(i64_arg(&args[0]), i64_arg(&args[1]), i64_arg(&args[2]))
                    .into_iter()
                    .map(|byte| IrValue::I64(byte.into()))
                    .collect(),
            )))),
            "iris_serial_transmit" => {
                let bytes: Vec<u8> = match &args[1] {
                    IrValue::List(items) => items
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|v| i64_arg(v) as u8)
                        .collect(),
                    _ => Vec::new(),
                };
                Ok(IrValue::I64(
                    files::transmit(i64_arg(&args[0]), &bytes)?.into(),
                ))
            }
            "iris_fs_copy" => Ok(IrValue::I64(copy_file_bytes(
                &str_arg(&args[0]),
                &str_arg(&args[1]),
            )?)),
            "iris_fs_delete" => Ok(IrValue::I64(delete_file(&str_arg(&args[0]))?)),
            "iris_fs_move" => Ok(IrValue::I64(move_file(
                &str_arg(&args[0]),
                &str_arg(&args[1]),
                i64_arg(&args[2]) != 0,
            )?)),
            "iris_time_zone_minutes" => Ok(IrValue::I64(time_zone_minutes(i64_arg(&args[0])))),
            "iris_fs_text_state" => Ok(IrValue::I64(text_file_state(&str_arg(&args[0]))?)),
            "iris_fs_put_text" => Ok(IrValue::I64(put_text_file(
                &str_arg(&args[0]),
                &str_arg(&args[1]),
            )?)),
            "iris_json_query" => Ok(IrValue::Str(json::query(
                &str_arg(&args[0]),
                &str_arg(&args[1]),
            ))),
            "iris_http_request_headers" => {
                let method = str_arg(&args[0]);
                let url = str_arg(&args[1]);
                let body = str_arg(&args[2]);
                let headers = str_arg(&args[3]);
                let timeout_ms = i64_arg(&args[4]);
                security::check_network(&url)?;
                let (status, response) = http::request(&method, &url, &body, &headers, timeout_ms);
                INTERP_HTTP_STATUS.with(|last| last.set(status));
                Ok(IrValue::Str(response))
            }
            "iris_http_last_status" => {
                Ok(IrValue::I64(INTERP_HTTP_STATUS.with(std::cell::Cell::get)))
            }
            "iris_http_request_text" => Ok(IrValue::Str(http::request_text(
                &str_arg(&args[0]),
                &str_arg(&args[1]),
                &str_arg(&args[2]),
                &str_arg(&args[3]),
            ))),
            "iris_http_url_host" => Ok(IrValue::Str(
                http::Url::parse(&str_arg(&args[0])).map_or(String::new(), |url| url.host),
            )),
            "iris_http_url_port" => Ok(IrValue::I64(
                http::Url::parse(&str_arg(&args[0])).map_or(-1, |url| i64::from(url.port)),
            )),
            "iris_http_receive" => Ok(IrValue::I64(i64::from(tcp_store::receive_response(
                i64_arg(&args[0]),
                i64_arg(&args[1]) != 0,
                i64_arg(&args[2]) != 0,
            )))),
            "iris_http_response" => {
                let (status, body) = tcp_store::take_response(i64_arg(&args[0]));
                INTERP_HTTP_STATUS.with(|last| last.set(status));
                Ok(IrValue::Str(body))
            }
            "iris_http_read_request" => {
                let handle = i64_arg(&args[0]);
                let max_body = usize::try_from(i64_arg(&args[2])).unwrap_or(0);
                let (status, request) = if i64_arg(&args[1]) != 0 {
                    tls_store::read_request(handle, max_body)
                } else {
                    tcp_store::read_request(handle, max_body)
                };
                INTERP_REQUEST_STATUS.with(|last| last.set(status));
                Ok(IrValue::Str(String::from_utf8_lossy(&request).into_owned()))
            }
            "iris_http_request_status" => Ok(IrValue::I64(
                INTERP_REQUEST_STATUS.with(std::cell::Cell::get),
            )),
            "iris_http_end" => {
                tcp_store::end(i64_arg(&args[0]), i64_arg(&args[1]) != 0);
                Ok(IrValue::I64(0))
            }
            "iris_tcp_timeout_ms" => {
                let writing = i64_arg(&args[1]) != 0;
                Ok(IrValue::I64(tcp_store::timeout_ms(
                    i64_arg(&args[0]),
                    writing,
                )))
            }
            "iris_tls_set_timeout" => Ok(IrValue::I64(tls_store::set_timeout(
                i64_arg(&args[0]),
                i64_arg(&args[1]),
                i64_arg(&args[2]),
            ))),
            "iris_http_tls_available" => Ok(IrValue::I64(i64::from(https::available()))),
            "iris_tcp_set_timeout" => {
                let handle = i64_arg(&args[0]);
                let read_ms =
                    u64::try_from(i64_arg(&args[1])).map_err(|_| InterpError::TypeError {
                        detail: "read timeout must be non-negative".into(),
                    })?;
                let write_ms =
                    u64::try_from(i64_arg(&args[2])).map_err(|_| InterpError::TypeError {
                        detail: "write timeout must be non-negative".into(),
                    })?;
                Ok(IrValue::I64(
                    if tcp_store::set_timeout(handle, read_ms, write_ms).is_ok() {
                        0
                    } else {
                        -1
                    },
                ))
            }
            "iris_tcp_write_all" => {
                let handle = i64_arg(&args[0]);
                let data = str_arg(&args[1]);
                Ok(IrValue::I64(
                    tcp_store::write_stream_all(handle, data.as_bytes())
                        .map(|count| count as i64)
                        .unwrap_or(-1),
                ))
            }
            "iris_tcp_listen_loopback" => {
                let port = i64_arg(&args[0]);
                security::check_network("127.0.0.1")?;
                Ok(IrValue::I64(
                    match std::net::TcpListener::bind(format!("127.0.0.1:{port}")) {
                        Ok(listener) => tcp_store::store_listener(listener),
                        Err(_) => -1,
                    },
                ))
            }
            "iris_tcp_write_octets" => {
                let handle = i64_arg(&args[0]);
                let IrValue::List(items) = &args[1] else {
                    return Ok(IrValue::I64(-1));
                };
                let count = usize::try_from(i64_arg(&args[2])).unwrap_or(usize::MAX);
                let bytes: Vec<u8> = {
                    let items = items.lock().unwrap();
                    let Some(data) = items.get(..count) else {
                        return Ok(IrValue::I64(-1));
                    };
                    data.iter().map(|v| i64_arg(v) as u8).collect()
                };
                Ok(IrValue::I64(
                    tcp_store::write_stream_all(handle, &bytes)
                        .map(|count| count as i64)
                        .unwrap_or(-1),
                ))
            }
            "iris_tcp_read_octets" => {
                let handle = i64_arg(&args[0]);
                let max_bytes = usize::try_from(i64_arg(&args[1])).unwrap_or(0);
                let data = tcp_store::read_stream_max(handle, max_bytes).unwrap_or_default();
                let values = data
                    .into_iter()
                    .map(|v| IrValue::I64(i64::from(v)))
                    .collect();
                Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                    values,
                ))))
            }
            "iris_tcp_read_max" => {
                let handle = i64_arg(&args[0]);
                let max_bytes = usize::try_from(i64_arg(&args[1])).unwrap_or(0);
                let data = tcp_store::read_stream_max(handle, max_bytes).unwrap_or_default();
                Ok(IrValue::Str(String::from_utf8_lossy(&data).into_owned()))
            }
            "iris_tcp_shutdown" => {
                let handle = i64_arg(&args[0]);
                Ok(IrValue::I64(if tcp_store::shutdown(handle).is_ok() {
                    0
                } else {
                    -1
                }))
            }
            "iris_tcp_connect_start" => {
                let host = str_arg(&args[0]);
                let port = i64_arg(&args[1]);
                security::check_network(&host)?;
                let port_u16 = u16::try_from(port).ok();
                Ok(IrValue::I64(
                    port_u16
                        .and_then(|p| tcp_store::connect_start(&host, p).ok())
                        .unwrap_or(-1),
                ))
            }
            "iris_tcp_connect_finish" => {
                let handle = i64_arg(&args[0]);
                Ok(IrValue::I64(if tcp_store::connect_finish(handle).is_ok() {
                    0
                } else {
                    -1
                }))
            }
            "iris_tcp_write_nonblocking" => {
                let handle = i64_arg(&args[0]);
                let data = str_arg(&args[1]);
                let offset = usize::try_from(i64_arg(&args[2])).unwrap_or(usize::MAX);
                Ok(IrValue::I64(tcp_store::write_nonblocking(
                    handle, &data, offset,
                )))
            }
            "iris_tls_listen" => {
                let bind_ip = str_arg(&args[0]);
                let port = i64_arg(&args[1]);
                let cert_pem = str_arg(&args[2]);
                let key_pem = str_arg(&args[3]);
                let client_ca_pem = str_arg(&args[4]);
                let check_host = if bind_ip.is_empty() {
                    "127.0.0.1"
                } else {
                    bind_ip.as_str()
                };
                security::check_network(check_host)?;
                Ok(IrValue::I64(tls_store::listen(
                    &bind_ip,
                    port,
                    &cert_pem,
                    &key_pem,
                    &client_ca_pem,
                )))
            }
            "iris_tls_listener_port" => {
                let handle = i64_arg(&args[0]);
                Ok(IrValue::I64(tls_store::listener_port(handle)))
            }
            "iris_tls_accept" => {
                let handle = i64_arg(&args[0]);
                Ok(IrValue::I64(tls_store::accept(handle)))
            }
            "iris_tls_connect" => {
                let host = str_arg(&args[0]);
                let port = i64_arg(&args[1]);
                let ca_pem = str_arg(&args[2]);
                let client_cert_pem = str_arg(&args[3]);
                let client_key_pem = str_arg(&args[4]);
                security::check_network(&host)?;
                Ok(IrValue::I64(tls_store::connect(
                    &host,
                    port,
                    &ca_pem,
                    &client_cert_pem,
                    &client_key_pem,
                )))
            }
            "iris_tls_read" => {
                let handle = i64_arg(&args[0]);
                let max_bytes = usize::try_from(i64_arg(&args[1])).unwrap_or(0);
                Ok(IrValue::Str(tls_store::read(handle, max_bytes)))
            }
            "iris_tls_write" => {
                let handle = i64_arg(&args[0]);
                let data = str_arg(&args[1]);
                Ok(IrValue::I64(tls_store::write(handle, &data)))
            }
            "iris_tls_peer_cert_sha256" => {
                let handle = i64_arg(&args[0]);
                Ok(IrValue::Str(tls_store::peer_cert_sha256(handle)))
            }
            "iris_tls_close_stream" => {
                let handle = i64_arg(&args[0]);
                Ok(IrValue::I64(tls_store::close_stream(handle)))
            }
            "iris_tls_close_listener" => {
                let handle = i64_arg(&args[0]);
                Ok(IrValue::I64(tls_store::close_listener(handle)))
            }
            "iris_meta_analyze" => {
                let code = str_arg(&args[0]);
                match crate::meta::analyze_source_json(&code, "meta_runtime") {
                    Ok(json) => Ok(IrValue::ResultVal(Ok(Box::new(IrValue::Str(json))))),
                    Err(error) => Ok(IrValue::ResultVal(Err(Box::new(IrValue::Str(
                        error.to_string(),
                    ))))),
                }
            }
            "iris_reflect_compute" => {
                let steps = usize::try_from(i64_arg(&args[1])).unwrap_or(0);
                let text = |t: String| Box::new(IrValue::Str(t));
                Ok(IrValue::ResultVal(
                    crate::meta::compute(&str_arg(&args[0]), steps)
                        .map(text)
                        .map_err(text),
                ))
            }
            "iris_meta_emit_ir" => {
                let code = str_arg(&args[0]);
                match crate::meta::emit_ir(&code, "meta_runtime") {
                    Ok(ir) => Ok(IrValue::ResultVal(Ok(Box::new(IrValue::Str(ir))))),
                    Err(error) => Ok(IrValue::ResultVal(Err(Box::new(IrValue::Str(
                        error.to_string(),
                    ))))),
                }
            }
            "iris_meta_apply_edit" => {
                let code = str_arg(&args[0]);
                let start = usize::try_from(i64_arg(&args[1])).unwrap_or(usize::MAX);
                let end = usize::try_from(i64_arg(&args[2])).unwrap_or(usize::MAX);
                let replacement = str_arg(&args[3]);
                match crate::meta::apply_checked_edit(
                    &code,
                    start,
                    end,
                    &replacement,
                    "meta_runtime_edit",
                ) {
                    Ok(edited) => Ok(IrValue::ResultVal(Ok(Box::new(IrValue::Str(edited))))),
                    Err(error) => Ok(IrValue::ResultVal(Err(Box::new(IrValue::Str(
                        error.to_string(),
                    ))))),
                }
            }
            "iris_evolve_open" => {
                let manifest_json = str_arg(&args[0]);
                let baseline_source = str_arg(&args[1]);
                let constitution_text = str_arg(&args[2]);
                let scenarios_json = str_arg(&args[3]);
                let audit_path = str_arg(&args[4]);
                Ok(IrValue::I64(evolve_store::open(
                    &manifest_json,
                    &baseline_source,
                    &constitution_text,
                    &scenarios_json,
                    &audit_path,
                )))
            }
            "iris_evolve_call" => {
                let handle = i64_arg(&args[0]);
                let gateway = str_arg(&args[1]);
                let input_json = str_arg(&args[2]);
                Ok(IrValue::Str(evolve_store::call(
                    handle,
                    &gateway,
                    &input_json,
                )))
            }
            "iris_evolve_propose" => {
                let handle = i64_arg(&args[0]);
                let candidate_source = str_arg(&args[1]);
                Ok(IrValue::Str(evolve_store::propose(
                    handle,
                    &candidate_source,
                )))
            }
            "iris_evolve_judge" => {
                let handle = i64_arg(&args[0]);
                let source = str_arg(&args[1]);
                let trials = i64_arg(&args[2]);
                Ok(IrValue::Str(evolve_store::judge(handle, &source, trials)))
            }
            "iris_evolve_report" => {
                let handle = i64_arg(&args[0]);
                let cost = match &args[1] {
                    IrValue::F64(cost) => *cost,
                    _ => f64::NAN,
                };
                Ok(IrValue::Str(evolve_store::report(handle, cost)))
            }
            "iris_evolve_rollback" => {
                let handle = i64_arg(&args[0]);
                Ok(IrValue::Str(evolve_store::rollback(handle)))
            }
            "iris_evolve_generation" => {
                let handle = i64_arg(&args[0]);
                Ok(IrValue::I64(evolve_store::generation(handle)))
            }
            "iris_evolve_audit_verify" => {
                let audit_path = str_arg(&args[0]);
                Ok(IrValue::Str(evolve_store::audit_verify(&audit_path)))
            }
            "iris_evolve_close" => {
                let handle = i64_arg(&args[0]);
                Ok(IrValue::I64(evolve_store::close(handle)))
            }
            // Math stubs mirroring common C/CBLAS names
            "cblas_ddot" | "iris_blas_ddot" => {
                // (n: i64, x: list<f64>, y: list<f64>) -> f64
                let n = match args.first() {
                    Some(IrValue::I64(n)) => *n as usize,
                    _ => 0,
                };
                let xs = match args.get(1) {
                    Some(IrValue::List(l)) => l.lock().unwrap().clone(),
                    _ => vec![],
                };
                let ys = match args.get(2) {
                    Some(IrValue::List(l)) => l.lock().unwrap().clone(),
                    _ => vec![],
                };
                let dot: f64 = (0..n.min(xs.len()).min(ys.len()))
                    .map(|i| {
                        let a = match &xs[i] {
                            IrValue::F64(v) => *v,
                            IrValue::F32(v) => *v as f64,
                            _ => 0.0,
                        };
                        let b = match &ys[i] {
                            IrValue::F64(v) => *v,
                            IrValue::F32(v) => *v as f64,
                            _ => 0.0,
                        };
                        a * b
                    })
                    .sum();
                Ok(IrValue::F64(dot))
            }
            "sqrt" | "cblas_sqrt" => {
                let x = match args.first() {
                    Some(IrValue::F64(v)) => *v,
                    Some(IrValue::F32(v)) => *v as f64,
                    _ => 0.0,
                };
                Ok(IrValue::F64(x.sqrt()))
            }
            // The generic native call below passes only integers and strings,
            // so an `MLTensor` tuple went in as 0 and the native result came
            // back as a raw pointer. Convert through native tensors instead,
            // with the results the native backend gives for the same inputs.
            "iris_mlrt_onnx_run" | "iris_mlrt_pytorch_run" | "iris_mlrt_tf_run" => {
                let output = args
                    .get(1)
                    .and_then(interp_ml_tensor)
                    .and_then(|input| {
                        crate::runtime_bindings::ml_run_flat(
                            ml_backend(name),
                            i64_arg(&args[0]),
                            &[input],
                        )
                    })
                    .and_then(|outputs| outputs.into_iter().next())
                    .unwrap_or_default();
                Ok(ml_tensor_value(output))
            }
            "iris_mlrt_onnx_run_multi"
            | "iris_mlrt_pytorch_run_multi"
            | "iris_mlrt_tf_run_multi" => {
                let outputs = args
                    .get(1)
                    .and_then(interp_ml_tensors)
                    .and_then(|inputs| {
                        crate::runtime_bindings::ml_run_flat(
                            ml_backend(name),
                            i64_arg(&args[0]),
                            &inputs,
                        )
                    })
                    .unwrap_or_default();
                let values = outputs.into_iter().map(ml_tensor_value).collect();
                Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                    values,
                ))))
            }
            "iris_mlrt_pytorch_train_step" => {
                let inputs = args.get(1).and_then(interp_ml_tensors);
                let targets = args.get(2).and_then(interp_ml_tensors);
                let loss = match (inputs, targets) {
                    (Some(inputs), Some(targets)) => {
                        crate::runtime_bindings::torch_train_step_flat(
                            i64_arg(&args[0]),
                            &inputs,
                            &targets,
                            args.get(3).map(f64_arg).unwrap_or(0.0),
                        )
                    }
                    _ => f64::NAN,
                };
                Ok(IrValue::F64(loss))
            }
            "iris_onnx_get_input_name" | "iris_onnx_get_output_name" => {
                Ok(IrValue::Str(crate::runtime_bindings::onnx_io_name(
                    i64_arg(&args[0]),
                    i64_arg(&args[1]),
                    name == "iris_onnx_get_input_name",
                )))
            }
            _ => {
                if let Some(symbol_ptr) = lookup_dynamic_symbol(name) {
                    // Check if we should dispatch as float or integer arguments
                    let all_floats = !args.is_empty()
                        && args
                            .iter()
                            .all(|a| matches!(a, IrValue::F64(_) | IrValue::F32(_)));
                    if all_floats
                        && matches!(
                            ret_ty,
                            IrType::Scalar(
                                crate::ir::types::DType::F64 | crate::ir::types::DType::F32
                            )
                        )
                    {
                        let float_args: Vec<f64> = args
                            .iter()
                            .map(|a| match a {
                                IrValue::F64(f) => *f,
                                IrValue::F32(f) => *f as f64,
                                _ => 0.0,
                            })
                            .collect();
                        unsafe {
                            let res = match float_args.len() {
                                1 => {
                                    let f: extern "C" fn(f64) -> f64 =
                                        std::mem::transmute(symbol_ptr);
                                    f(float_args[0])
                                }
                                2 => {
                                    let f: extern "C" fn(f64, f64) -> f64 =
                                        std::mem::transmute(symbol_ptr);
                                    f(float_args[0], float_args[1])
                                }
                                _ => 0.0,
                            };
                            return match ret_ty {
                                IrType::Scalar(crate::ir::types::DType::F64) => {
                                    Ok(IrValue::F64(res))
                                }
                                IrType::Scalar(crate::ir::types::DType::F32) => {
                                    Ok(IrValue::F32(res as f32))
                                }
                                _ => Ok(IrValue::F64(res)),
                            };
                        }
                    } else {
                        // Dispatch as integer / pointer arguments
                        let mut temp_cstrings = Vec::new();
                        let int_args: Vec<i64> = args
                            .iter()
                            .map(|a| match a {
                                IrValue::I64(n) => *n,
                                IrValue::I32(n) => *n as i64,
                                IrValue::U64(n) => *n as i64,
                                IrValue::Bool(b) => {
                                    if *b {
                                        1
                                    } else {
                                        0
                                    }
                                }
                                IrValue::Str(s) => {
                                    let cs =
                                        std::ffi::CString::new(s.as_bytes()).unwrap_or_default();
                                    let ptr = cs.as_ptr() as i64;
                                    temp_cstrings.push(cs);
                                    ptr
                                }
                                _ => 0,
                            })
                            .collect();
                        unsafe {
                            let raw = match int_args.len() {
                                0 => {
                                    let f: extern "C" fn() -> i64 = std::mem::transmute(symbol_ptr);
                                    f()
                                }
                                1 => {
                                    let f: extern "C" fn(i64) -> i64 =
                                        std::mem::transmute(symbol_ptr);
                                    f(int_args[0])
                                }
                                2 => {
                                    let f: extern "C" fn(i64, i64) -> i64 =
                                        std::mem::transmute(symbol_ptr);
                                    f(int_args[0], int_args[1])
                                }
                                3 => {
                                    let f: extern "C" fn(i64, i64, i64) -> i64 =
                                        std::mem::transmute(symbol_ptr);
                                    f(int_args[0], int_args[1], int_args[2])
                                }
                                4 => {
                                    let f: extern "C" fn(i64, i64, i64, i64) -> i64 =
                                        std::mem::transmute(symbol_ptr);
                                    f(int_args[0], int_args[1], int_args[2], int_args[3])
                                }
                                5 => {
                                    let f: extern "C" fn(i64, i64, i64, i64, i64) -> i64 =
                                        std::mem::transmute(symbol_ptr);
                                    f(
                                        int_args[0],
                                        int_args[1],
                                        int_args[2],
                                        int_args[3],
                                        int_args[4],
                                    )
                                }
                                _ => {
                                    let f: extern "C" fn(i64, i64, i64, i64, i64, i64) -> i64 =
                                        std::mem::transmute(symbol_ptr);
                                    f(
                                        int_args[0],
                                        int_args[1],
                                        int_args[2],
                                        int_args[3],
                                        int_args[4],
                                        int_args[5],
                                    )
                                }
                            };
                            return match ret_ty {
                                IrType::Scalar(crate::ir::types::DType::I64) => {
                                    Ok(IrValue::I64(raw))
                                }
                                IrType::Scalar(crate::ir::types::DType::I32) => {
                                    Ok(IrValue::I32(raw as i32))
                                }
                                IrType::Scalar(crate::ir::types::DType::Bool) => {
                                    Ok(IrValue::Bool(raw != 0))
                                }
                                IrType::Str => {
                                    if raw == 0 {
                                        Ok(IrValue::Str(String::new()))
                                    } else {
                                        let cstr = std::ffi::CStr::from_ptr(
                                            raw as *const std::os::raw::c_char,
                                        );
                                        Ok(IrValue::Str(cstr.to_string_lossy().to_string()))
                                    }
                                }
                                _ => Ok(IrValue::I64(raw)),
                            };
                        }
                    }
                }

                // An extern that could not be resolved is an error, not a zero.
                //
                // This used to return a zero of the declared return type, with
                // the comment "so tests can verify the call happened" -- but a
                // test that accepts a fabricated answer verifies nothing. The
                // whole of `std.adaptive` (36 functions over
                // `iris_adaptive_*`) ran this way interpreted: `adaptive_new`
                // handed back handle 0, `adaptive_name` an empty string,
                // `adaptive_n_params` 0, all without a diagnostic, while the
                // same program was correct natively.
                //
                // It is worse than an ordinary silent default because
                // `--emit eval` falls back to the interpreter when a native
                // build fails. That turned "the build broke" into "every
                // extern returns 0", which is a wrong answer wearing the
                // costume of a successful run.
                Err(InterpError::Unsupported {
                    detail: format!(
                        "extern `{}` is not available to the interpreter: no builtin                          implementation and the symbol could not be resolved dynamically.                          Run natively (drop IRIS_FORCE_INTERP), or add a builtin for it.                          Returning a zero here would be a silent wrong answer.",
                        name
                    ),
                })
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn to_f32_val(v: &IrValue) -> Result<f32, InterpError> {
    match v {
        IrValue::F32(x) => Ok(*x),
        IrValue::F64(x) => Ok(*x as f32),
        IrValue::I32(n) => Ok(*n as f32),
        IrValue::I64(n) => Ok(*n as f32),
        IrValue::U64(n) => Ok(*n as f32),
        _ => Err(InterpError::TypeError {
            detail: "expected numeric value for store".into(),
        }),
    }
}

/// Parse einsum notation like "mk,kn->mn" into (lhs_indices, rhs_indices, out_indices).
fn parse_einsum_notation(notation: &str) -> Option<(Vec<char>, Vec<char>, Vec<char>)> {
    let parts: Vec<&str> = notation.split("->").collect();
    if parts.len() != 2 {
        return None;
    }
    let output = parts[1].chars().collect::<Vec<_>>();
    let inputs: Vec<&str> = parts[0].split(',').collect();
    if inputs.len() != 2 {
        return None;
    }
    let lhs = inputs[0].chars().collect::<Vec<_>>();
    let rhs = inputs[1].chars().collect::<Vec<_>>();
    Some((lhs, rhs, output))
}

/// Parse single-input einsum notation like "ii->" (trace) or "ij->ji" (transpose).
fn parse_einsum_single_notation(notation: &str) -> Option<(Vec<char>, Vec<char>)> {
    let parts: Vec<&str> = notation.split("->").collect();
    if parts.len() != 2 {
        return None;
    }
    let input = parts[0].chars().collect::<Vec<_>>();
    let output = parts[1].chars().collect::<Vec<_>>();
    Some((input, output))
}

/// Evaluate 2-input einsum.
fn eval_einsum(
    notation: &str,
    a_data: &[f32],
    a_shape: &[usize],
    b_data: &[f32],
    b_shape: &[usize],
) -> Result<IrValue, InterpError> {
    let (lhs_idx, rhs_idx, out_idx) =
        parse_einsum_notation(notation).ok_or_else(|| InterpError::Unsupported {
            detail: format!("cannot parse einsum notation '{}'", notation),
        })?;

    // Build dimension map: index char -> size
    let mut dim_map: std::collections::HashMap<char, usize> = std::collections::HashMap::new();
    for (i, &c) in lhs_idx.iter().enumerate() {
        if i < a_shape.len() {
            dim_map.insert(c, a_shape[i]);
        }
    }
    for (i, &c) in rhs_idx.iter().enumerate() {
        if i < b_shape.len() {
            if let Some(&existing) = dim_map.get(&c) {
                if existing != b_shape[i] {
                    return Err(InterpError::TypeError {
                        detail: format!(
                            "einsum dimension mismatch for '{}': {} vs {}",
                            c, existing, b_shape[i]
                        ),
                    });
                }
            } else {
                dim_map.insert(c, b_shape[i]);
            }
        }
    }

    // Find contracted indices (in inputs but not in output)
    let mut all_indices: Vec<char> = Vec::new();
    for &c in &lhs_idx {
        if !all_indices.contains(&c) {
            all_indices.push(c);
        }
    }
    for &c in &rhs_idx {
        if !all_indices.contains(&c) {
            all_indices.push(c);
        }
    }
    let contracted: Vec<char> = all_indices
        .iter()
        .filter(|c| !out_idx.contains(c))
        .copied()
        .collect();

    // Compute output shape
    let out_shape: Vec<usize> = out_idx
        .iter()
        .map(|c| dim_map.get(c).copied().unwrap_or(1))
        .collect();
    let out_numel: usize = out_shape.iter().product::<usize>().max(1);

    // Compute strides for a and b
    let a_strides = compute_strides(a_shape);
    let b_strides = compute_strides(b_shape);
    let out_strides = compute_strides(&out_shape);

    let contracted_sizes: Vec<usize> = contracted
        .iter()
        .map(|c| dim_map.get(c).copied().unwrap_or(1))
        .collect();
    let contracted_total: usize = contracted_sizes.iter().product::<usize>().max(1);

    let mut result = vec![0.0f32; out_numel];

    // Iterate over all output positions
    for (out_flat, out_slot) in result.iter_mut().enumerate().take(out_numel) {
        // Decompose output flat index into per-dimension coords
        let mut out_coords: std::collections::HashMap<char, usize> =
            std::collections::HashMap::new();
        let mut rem = out_flat;
        for (d, &c) in out_idx.iter().enumerate() {
            if d < out_strides.len() {
                out_coords.insert(c, rem / out_strides[d]);
                rem %= out_strides[d];
            }
        }

        // Sum over contracted indices
        let mut sum = 0.0f32;
        for c_flat in 0..contracted_total {
            let mut c_coords = out_coords.clone();
            let mut c_rem = c_flat;
            for (ci, &cc) in contracted.iter().enumerate() {
                let _sz = contracted_sizes[ci];
                c_coords.insert(
                    cc,
                    c_rem
                        / if ci + 1 < contracted_sizes.len() {
                            contracted_sizes[ci + 1..].iter().product::<usize>().max(1)
                        } else {
                            1
                        },
                );
                c_rem %= if ci + 1 < contracted_sizes.len() {
                    contracted_sizes[ci + 1..].iter().product::<usize>().max(1)
                } else {
                    1
                };
            }

            // Compute a flat index
            let mut a_flat = 0usize;
            for (i, &c) in lhs_idx.iter().enumerate() {
                if i < a_strides.len() {
                    a_flat += c_coords.get(&c).copied().unwrap_or(0) * a_strides[i];
                }
            }
            // Compute b flat index
            let mut b_flat = 0usize;
            for (i, &c) in rhs_idx.iter().enumerate() {
                if i < b_strides.len() {
                    b_flat += c_coords.get(&c).copied().unwrap_or(0) * b_strides[i];
                }
            }

            if a_flat < a_data.len() && b_flat < b_data.len() {
                sum += a_data[a_flat] * b_data[b_flat];
            }
        }
        *out_slot = sum;
    }

    if out_shape.is_empty() {
        // Scalar output (e.g., "i,i->")
        Ok(IrValue::F32(result[0]))
    } else {
        Ok(IrValue::tensor(result, out_shape))
    }
}

/// Evaluate single-input einsum (trace, transpose-via-einsum, etc.)
fn eval_einsum_single(
    notation: &str,
    data: &[f32],
    shape: &[usize],
) -> Result<IrValue, InterpError> {
    let (in_idx, out_idx) =
        parse_einsum_single_notation(notation).ok_or_else(|| InterpError::Unsupported {
            detail: format!("cannot parse single-input einsum '{}'", notation),
        })?;

    let mut dim_map: std::collections::HashMap<char, usize> = std::collections::HashMap::new();
    for (i, &c) in in_idx.iter().enumerate() {
        if i < shape.len() {
            dim_map.insert(c, shape[i]);
        }
    }

    let contracted: Vec<char> = {
        let mut seen = Vec::new();
        let mut dupes = Vec::new();
        for &c in &in_idx {
            if seen.contains(&c) && !dupes.contains(&c) && !out_idx.contains(&c) {
                dupes.push(c);
            }
            seen.push(c);
        }
        dupes
    };

    let out_shape: Vec<usize> = out_idx
        .iter()
        .map(|c| dim_map.get(c).copied().unwrap_or(1))
        .collect();
    let out_numel: usize = out_shape.iter().product::<usize>().max(1);
    let in_strides = compute_strides(shape);
    let out_strides = compute_strides(&out_shape);

    let contracted_sizes: Vec<usize> = contracted
        .iter()
        .map(|c| dim_map.get(c).copied().unwrap_or(1))
        .collect();
    let contracted_total: usize = contracted_sizes.iter().product::<usize>().max(1);

    let mut result = vec![0.0f32; out_numel];

    for (out_flat, out_slot) in result.iter_mut().enumerate().take(out_numel) {
        let mut coords: std::collections::HashMap<char, usize> = std::collections::HashMap::new();
        let mut rem = out_flat;
        for (d, &c) in out_idx.iter().enumerate() {
            if d < out_strides.len() {
                coords.insert(c, rem / out_strides[d]);
                rem %= out_strides[d];
            }
        }

        let mut sum = 0.0f32;
        for c_flat in 0..contracted_total {
            let mut c_coords = coords.clone();
            let mut c_rem = c_flat;
            for (ci, &cc) in contracted.iter().enumerate() {
                let div = if ci + 1 < contracted_sizes.len() {
                    contracted_sizes[ci + 1..].iter().product::<usize>().max(1)
                } else {
                    1
                };
                c_coords.insert(cc, c_rem / div);
                c_rem %= div;
            }

            let mut in_flat = 0usize;
            for (i, &c) in in_idx.iter().enumerate() {
                if i < in_strides.len() {
                    in_flat += c_coords.get(&c).copied().unwrap_or(0) * in_strides[i];
                }
            }
            if in_flat < data.len() {
                sum += data[in_flat];
            }
        }
        *out_slot = sum;
    }

    if out_shape.is_empty() {
        Ok(IrValue::F32(result[0]))
    } else {
        Ok(IrValue::tensor(result, out_shape))
    }
}

/// Compute strides for a row-major shape.
fn compute_strides(shape: &[usize]) -> Vec<usize> {
    let ndim = shape.len();
    if ndim == 0 {
        return vec![];
    }
    let mut strides = vec![1usize; ndim];
    for i in (0..ndim.saturating_sub(1)).rev() {
        strides[i] = strides[i + 1] * shape[i + 1];
    }
    strides
}

/// Evaluate a reduce operation on a tensor.
fn eval_reduce(
    data: &[f32],
    shape: &[usize],
    op: &str,
    axes: &[usize],
    keepdims: bool,
) -> Result<IrValue, InterpError> {
    if shape.is_empty() {
        return Ok(IrValue::F32(if data.is_empty() { 0.0 } else { data[0] }));
    }

    let ndim = shape.len();
    let strides = compute_strides(shape);

    // Normalize axes
    let reduce_axes: Vec<usize> = if axes.is_empty() {
        (0..ndim).collect()
    } else {
        axes.to_vec()
    };

    // Compute output shape
    let mut out_shape: Vec<usize> = Vec::new();
    for (d, dim) in shape.iter().enumerate().take(ndim) {
        if reduce_axes.contains(&d) {
            if keepdims {
                out_shape.push(1);
            }
        } else {
            out_shape.push(*dim);
        }
    }
    let out_numel: usize = out_shape.iter().product::<usize>().max(1);
    let out_strides = compute_strides(&out_shape);

    // Init result
    let init_val = match op {
        "sum" | "mean" => 0.0f32,
        "max" => f32::NEG_INFINITY,
        "min" => f32::INFINITY,
        "prod" => 1.0f32,
        _ => {
            return Err(InterpError::Unsupported {
                detail: format!("reduce op '{}' not supported", op),
            })
        }
    };
    let mut result = vec![init_val; out_numel];
    let mut counts = vec![0usize; out_numel];

    let total: usize = shape.iter().product::<usize>();
    for (flat, &val) in data.iter().enumerate().take(total) {
        // Decompose into coords
        let mut coords = vec![0usize; ndim];
        let mut rem = flat;
        for (d, coord) in coords.iter_mut().enumerate() {
            *coord = rem / strides[d];
            rem %= strides[d];
        }

        // Compute output flat index (skip reduced dims)
        let mut out_flat = 0usize;
        let mut out_d = 0usize;
        for (d, coord) in coords.iter().enumerate().take(ndim) {
            if reduce_axes.contains(&d) {
                if keepdims {
                    // This dim is 1, contributes 0 to flat index
                    out_d += 1;
                }
            } else {
                if out_d < out_strides.len() {
                    out_flat += *coord * out_strides[out_d];
                }
                out_d += 1;
            }
        }

        match op {
            "sum" | "mean" => result[out_flat] += val,
            "max" => {
                if val > result[out_flat] {
                    result[out_flat] = val;
                }
            }
            "min" => {
                if val < result[out_flat] {
                    result[out_flat] = val;
                }
            }
            "prod" => result[out_flat] *= val,
            _ => {}
        }
        counts[out_flat] += 1;
    }

    if op == "mean" {
        for i in 0..out_numel {
            if counts[i] > 0 {
                result[i] /= counts[i] as f32;
            }
        }
    }

    if out_shape.is_empty() {
        Ok(IrValue::F32(result[0]))
    } else {
        Ok(IrValue::tensor(result, out_shape))
    }
}

fn apply_unary_f32(op: &str, x: f32) -> f32 {
    match op {
        "relu" => x.max(0.0),
        "sigmoid" => 1.0 / (1.0 + (-x).exp()),
        "tanh" => x.tanh(),
        _ => x,
    }
}

fn eval_unary(op: ScalarUnaryOp, v: &IrValue, ty: Option<DType>) -> Result<IrValue, InterpError> {
    if let Some(n) = v.int() {
        let at = int_type(ty, v);
        if let Some(value) = ints::unary(op, at, n) {
            return Ok(IrValue::of_int(at, value?));
        }
    }
    match (op, v) {
        (ScalarUnaryOp::Neg, IrValue::F32(x)) => Ok(IrValue::F32(-x)),
        (ScalarUnaryOp::Neg, IrValue::F64(x)) => Ok(IrValue::F64(-x)),
        (ScalarUnaryOp::Neg, IrValue::Grad { value, tangent }) => Ok(IrValue::Grad {
            value: -value,
            tangent: -tangent,
        }),
        (ScalarUnaryOp::Neg, IrValue::Tensor(data, shape)) => {
            let data = data.lock().unwrap().iter().map(|x| -x).collect();
            Ok(IrValue::tensor(data, shape.clone()))
        }
        (ScalarUnaryOp::Not, IrValue::Bool(b)) => Ok(IrValue::Bool(!b)),
        // Math builtins — float variants
        (ScalarUnaryOp::Sqrt, IrValue::F64(x)) => Ok(IrValue::F64(x.sqrt())),
        (ScalarUnaryOp::Sqrt, IrValue::F32(x)) => Ok(IrValue::F32(x.sqrt())),
        (ScalarUnaryOp::Abs, IrValue::F64(x)) => Ok(IrValue::F64(x.abs())),
        (ScalarUnaryOp::Abs, IrValue::F32(x)) => Ok(IrValue::F32(x.abs())),
        (ScalarUnaryOp::Floor, IrValue::F64(x)) => Ok(IrValue::F64(x.floor())),
        (ScalarUnaryOp::Floor, IrValue::F32(x)) => Ok(IrValue::F32(x.floor())),
        (ScalarUnaryOp::Ceil, IrValue::F64(x)) => Ok(IrValue::F64(x.ceil())),
        (ScalarUnaryOp::Ceil, IrValue::F32(x)) => Ok(IrValue::F32(x.ceil())),
        // Trig / transcendental — float variants
        (ScalarUnaryOp::Sin, IrValue::F64(x)) => Ok(IrValue::F64(x.sin())),
        (ScalarUnaryOp::Sin, IrValue::F32(x)) => Ok(IrValue::F32(x.sin())),
        (ScalarUnaryOp::Cos, IrValue::F64(x)) => Ok(IrValue::F64(x.cos())),
        (ScalarUnaryOp::Cos, IrValue::F32(x)) => Ok(IrValue::F32(x.cos())),
        (ScalarUnaryOp::Tan, IrValue::F64(x)) => Ok(IrValue::F64(x.tan())),
        (ScalarUnaryOp::Tan, IrValue::F32(x)) => Ok(IrValue::F32(x.tan())),
        (ScalarUnaryOp::Exp, IrValue::F64(x)) => Ok(IrValue::F64(x.exp())),
        (ScalarUnaryOp::Exp, IrValue::F32(x)) => Ok(IrValue::F32(x.exp())),
        (ScalarUnaryOp::Log, IrValue::F64(x)) => Ok(IrValue::F64(x.ln())),
        (ScalarUnaryOp::Log, IrValue::F32(x)) => Ok(IrValue::F32(x.ln())),
        (ScalarUnaryOp::Log2, IrValue::F64(x)) => Ok(IrValue::F64(x.log2())),
        (ScalarUnaryOp::Log2, IrValue::F32(x)) => Ok(IrValue::F32(x.log2())),
        (ScalarUnaryOp::Round, IrValue::F64(x)) => Ok(IrValue::F64(x.round())),
        (ScalarUnaryOp::Round, IrValue::F32(x)) => Ok(IrValue::F32(x.round())),
        // Sign function
        // -1, 0 or 1 (`signum` gives 1 for 0.0); 0 for NaN.
        (ScalarUnaryOp::Sign, IrValue::F64(x)) => Ok(IrValue::F64(if *x > 0.0 {
            1.0
        } else if *x < 0.0 {
            -1.0
        } else {
            0.0
        })),
        (ScalarUnaryOp::Sign, IrValue::F32(x)) => Ok(IrValue::F32(if *x > 0.0 {
            1.0
        } else if *x < 0.0 {
            -1.0
        } else {
            0.0
        })),
        _ => Err(InterpError::TypeError {
            detail: format!("invalid unary {:?} on {:?}", op, v),
        }),
    }
}

fn eval_cast(v: &IrValue, to_ty: &IrType) -> Result<IrValue, InterpError> {
    let IrType::Scalar(to) = to_ty else {
        return Err(InterpError::Unsupported {
            detail: format!("cast to {}", to_ty),
        });
    };
    let refused = || {
        Err(InterpError::TypeError {
            detail: format!("cannot cast to {to}"),
        })
    };
    let whole = match v {
        IrValue::Bool(b) => Some(i128::from(*b)),
        _ => v.int(),
    };
    Ok(match (to, v) {
        (DType::F32, IrValue::F32(x)) => IrValue::F32(*x),
        (DType::F32, IrValue::F64(x)) => IrValue::F32(*x as f32),
        (DType::F64, IrValue::F64(x)) => IrValue::F64(*x),
        (DType::F64, IrValue::F32(x)) => IrValue::F64(*x as f64),
        (DType::Bool, IrValue::F32(x)) => IrValue::Bool(*x != 0.0),
        (DType::Bool, IrValue::F64(x)) => IrValue::Bool(*x != 0.0),
        (_, IrValue::F32(_) | IrValue::F64(_)) => {
            let x = f64_arg(v);
            let (least, greatest) = ints::range(*to).expect("an integer type");
            // Saturating, NaN to 0: `llvm.fptosi.sat`.
            IrValue::of_int(*to, (x as i128).clamp(least, greatest))
        }
        _ => match (to, whole) {
            (_, None) => return refused(),
            (DType::F32, Some(n)) => IrValue::F32(n as f32),
            (DType::F64, Some(n)) => IrValue::F64(n as f64),
            (DType::Bool, Some(n)) => IrValue::Bool(n != 0),
            (_, Some(n)) => IrValue::of_int(*to, ints::wrap(*to, n)),
        },
    })
}

impl From<ints::IntFault> for InterpError {
    fn from(fault: ints::IntFault) -> Self {
        match fault {
            ints::IntFault::Overflow(detail) => InterpError::IntegerOverflow { detail },
            ints::IntFault::DivisionByZero => InterpError::DivisionByZero,
        }
    }
}

/// The type an operation on whole numbers is done at: `ty` where it is known,
/// otherwise the type the value itself is held as.
fn int_type(ty: Option<DType>, v: &IrValue) -> DType {
    match (ty, v) {
        (Some(d), _) if d.is_integer() => d,
        (_, IrValue::I32(_)) => DType::I32,
        (_, IrValue::U64(_)) => DType::U64,
        _ => DType::I64,
    }
}

fn scalar_type(ty: &IrType) -> Option<DType> {
    match ty {
        IrType::Scalar(d) => Some(*d),
        _ => None,
    }
}

/// `lv op rv`, where `ty` is the type of the result.
/// The number `v` among `grad` values.
fn constant_grad(v: &IrValue) -> IrValue {
    let value = match v {
        IrValue::F32(x) => f64::from(*x),
        IrValue::F64(x) => *x,
        _ => f64::NAN,
    };
    IrValue::Grad {
        value,
        tangent: 0.0,
    }
}

fn eval_binop(
    op: BinOp,
    lv: &IrValue,
    rv: &IrValue,
    ty: Option<DType>,
) -> Result<IrValue, InterpError> {
    use IrValue::*;
    if let (Some(a), Some(b)) = (lv.int(), rv.int()) {
        return Ok(match op {
            BinOp::CmpEq => Bool(a == b),
            BinOp::CmpNe => Bool(a != b),
            BinOp::CmpLt => Bool(a < b),
            BinOp::CmpLe => Bool(a <= b),
            BinOp::CmpGt => Bool(a > b),
            BinOp::CmpGe => Bool(a >= b),
            _ => {
                let at = int_type(ty, lv);
                let value = ints::binary(op, at, a, b).expect("an arithmetic operator")?;
                IrValue::of_int(at, value)
            }
        });
    }
    match (op, lv, rv) {
        // F32 arithmetic
        (BinOp::Add, F32(a), F32(b)) => Ok(F32(a + b)),
        (BinOp::Sub, F32(a), F32(b)) => Ok(F32(a - b)),
        (BinOp::Mul, F32(a), F32(b)) => Ok(F32(a * b)),
        (BinOp::Div, F32(a), F32(b)) => Ok(F32(a / b)),
        (BinOp::Mod, F32(a), F32(b)) => Ok(F32(a % b)),
        (BinOp::FloorDiv, F32(a), F32(b)) => Ok(F32((a / b).floor())),
        // F32 comparisons
        (BinOp::CmpEq, F32(a), F32(b)) => Ok(Bool(a == b)),
        (BinOp::CmpNe, F32(a), F32(b)) => Ok(Bool(a != b)),
        (BinOp::CmpLt, F32(a), F32(b)) => Ok(Bool(a < b)),
        (BinOp::CmpLe, F32(a), F32(b)) => Ok(Bool(a <= b)),
        (BinOp::CmpGt, F32(a), F32(b)) => Ok(Bool(a > b)),
        (BinOp::CmpGe, F32(a), F32(b)) => Ok(Bool(a >= b)),
        // F64 arithmetic
        (BinOp::Add, F64(a), F64(b)) => Ok(F64(a + b)),
        (BinOp::Sub, F64(a), F64(b)) => Ok(F64(a - b)),
        (BinOp::Mul, F64(a), F64(b)) => Ok(F64(a * b)),
        (BinOp::Div, F64(a), F64(b)) => Ok(F64(a / b)),
        (BinOp::Mod, F64(a), F64(b)) => Ok(F64(a % b)),
        (BinOp::FloorDiv, F64(a), F64(b)) => Ok(F64((a / b).floor())),
        // F64 comparisons
        (BinOp::CmpEq, F64(a), F64(b)) => Ok(Bool(a == b)),
        (BinOp::CmpNe, F64(a), F64(b)) => Ok(Bool(a != b)),
        (BinOp::CmpLt, F64(a), F64(b)) => Ok(Bool(a < b)),
        (BinOp::CmpLe, F64(a), F64(b)) => Ok(Bool(a <= b)),
        (BinOp::CmpGt, F64(a), F64(b)) => Ok(Bool(a > b)),
        (BinOp::CmpGe, F64(a), F64(b)) => Ok(Bool(a >= b)),
        // Bool: `false < true`, as natively and in `list_sort`. The order
        // was missing here, so `f < t` stopped the interpreter while the
        // native code compared signed `i1`s and answered backwards
        // (known-issues #157).
        (BinOp::CmpEq, Bool(a), Bool(b)) => Ok(Bool(a == b)),
        (BinOp::CmpNe, Bool(a), Bool(b)) => Ok(Bool(a != b)),
        (BinOp::CmpLt, Bool(a), Bool(b)) => Ok(Bool(a < b)),
        (BinOp::CmpLe, Bool(a), Bool(b)) => Ok(Bool(a <= b)),
        (BinOp::CmpGt, Bool(a), Bool(b)) => Ok(Bool(a > b)),
        (BinOp::CmpGe, Bool(a), Bool(b)) => Ok(Bool(a >= b)),
        // String comparisons
        (BinOp::CmpEq, Str(a), Str(b)) => Ok(Bool(a == b)),
        (BinOp::CmpNe, Str(a), Str(b)) => Ok(Bool(a != b)),
        (BinOp::CmpLt, Str(a), Str(b)) => Ok(Bool(a < b)),
        (BinOp::CmpLe, Str(a), Str(b)) => Ok(Bool(a <= b)),
        (BinOp::CmpGt, Str(a), Str(b)) => Ok(Bool(a > b)),
        (BinOp::CmpGe, Str(a), Str(b)) => Ok(Bool(a >= b)),
        // Grad (dual number) arithmetic -- forward-mode AD with chain rule
        (
            BinOp::Add,
            Grad {
                value: av,
                tangent: at,
            },
            Grad {
                value: bv,
                tangent: bt,
            },
        ) => Ok(Grad {
            value: av + bv,
            tangent: at + bt,
        }),
        (
            BinOp::Sub,
            Grad {
                value: av,
                tangent: at,
            },
            Grad {
                value: bv,
                tangent: bt,
            },
        ) => Ok(Grad {
            value: av - bv,
            tangent: at - bt,
        }),
        (
            BinOp::Mul,
            Grad {
                value: av,
                tangent: at,
            },
            Grad {
                value: bv,
                tangent: bt,
            },
        ) => Ok(Grad {
            value: av * bv,
            tangent: av * bt + at * bv,
        }),
        (
            BinOp::Div,
            Grad {
                value: av,
                tangent: at,
            },
            Grad {
                value: bv,
                tangent: bt,
            },
        ) => Ok(Grad {
            value: av / bv,
            tangent: (at * bv - av * bt) / (bv * bv),
        }),
        // With a number, whose tangent is zero.
        (BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div, Grad { .. }, F64(_) | F32(_)) => {
            eval_binop(op, lv, &constant_grad(rv), ty)
        }
        (BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div, F64(_) | F32(_), Grad { .. }) => {
            eval_binop(op, &constant_grad(lv), rv, ty)
        }
        // Element by element; dividing by zero gives 0, as natively.
        (
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div,
            Tensor(da, shape),
            Tensor(db, other),
        ) => {
            let a = da.lock().unwrap().clone();
            let b = db.lock().unwrap().clone();
            if a.len() != b.len() {
                return Err(InterpError::TypeError {
                    detail: format!(
                        "tensor sizes differ: {} and {} elements",
                        shape.iter().product::<usize>(),
                        other.iter().product::<usize>()
                    ),
                });
            }
            let one = |(x, y): (&f32, &f32)| match op {
                BinOp::Add => x + y,
                BinOp::Sub => x - y,
                BinOp::Mul => x * y,
                _ => x / y,
            };
            Ok(IrValue::tensor(
                a.iter().zip(&b).map(one).collect(),
                shape.clone(),
            ))
        }
        // Variants that hold nothing, in the order they are declared.
        (BinOp::CmpLt, Enum(a, _), Enum(b, _)) => Ok(Bool(a < b)),
        (BinOp::CmpLe, Enum(a, _), Enum(b, _)) => Ok(Bool(a <= b)),
        (BinOp::CmpGt, Enum(a, _), Enum(b, _)) => Ok(Bool(a > b)),
        (BinOp::CmpGe, Enum(a, _), Enum(b, _)) => Ok(Bool(a >= b)),
        // Math builtins: pow, min, max — F64
        (BinOp::Pow, F64(a), F64(b)) => Ok(F64(a.powf(*b))),
        (BinOp::Min, F64(a), F64(b)) => Ok(F64(a.min(*b))),
        (BinOp::Max, F64(a), F64(b)) => Ok(F64(a.max(*b))),
        // Math builtins: pow, min, max — F32
        (BinOp::Pow, F32(a), F32(b)) => Ok(F32(a.powf(*b))),
        (BinOp::Min, F32(a), F32(b)) => Ok(F32(a.min(*b))),
        (BinOp::Max, F32(a), F32(b)) => Ok(F32(a.max(*b))),
        // Bitwise/logical AND on booleans
        (BinOp::BitAnd, IrValue::Bool(a), IrValue::Bool(b)) => Ok(IrValue::Bool(a & b)),
        (BinOp::BitOr, IrValue::Bool(a), IrValue::Bool(b)) => Ok(IrValue::Bool(a | b)),
        (BinOp::BitXor, IrValue::Bool(a), IrValue::Bool(b)) => Ok(IrValue::Bool(a ^ b)),
        // Equality on aggregates.
        //
        // `IrValue` already implements `PartialEq` structurally for every one of
        // these, but the binop match had no arm, so `Health.Nominal ==
        // Health.Nominal` failed at *runtime* with "unsupported binop CmpEq on
        // Enum(3, []) and Enum(3, [])". Comparing two enum values is elementary,
        // and failing at runtime means an untested branch ships broken.
        // See known-issues #8.
        //
        // Records are enabled here only now that native codegen compares them
        // structurally too (#26). Before that, native `strcmp`-ed raw struct
        // memory and reported `P{1,2} == P{1,3}` as **true**, so enabling the
        // interpreter on its own would have traded one wrong answer for two
        // backends that disagree — harder to find, not easier.
        //
        // Tuples and fixed arrays never get here: `DeriveOpsPass` compares
        // them part by part, for both backends (#201).
        // `()` is the only value of its type.
        (BinOp::CmpEq, Unit, Unit) => Ok(Bool(true)),
        (BinOp::CmpNe, Unit, Unit) => Ok(Bool(false)),
        (BinOp::CmpEq, Enum(..), Enum(..))
        | (BinOp::CmpEq, Struct(_), Struct(_))
        | (BinOp::CmpEq, List(_), List(_))
        | (BinOp::CmpEq, Map(_), Map(_)) => Ok(Bool(lv == rv)),
        (BinOp::CmpNe, Enum(..), Enum(..))
        | (BinOp::CmpNe, Struct(_), Struct(_))
        | (BinOp::CmpNe, List(_), List(_))
        | (BinOp::CmpNe, Map(_), Map(_)) => Ok(Bool(lv != rv)),
        // Options and results compare by value, as native code does with
        // `iris_option_eq` and `iris_result_eq` (#201).
        (BinOp::CmpEq, OptionVal(_), OptionVal(_)) | (BinOp::CmpEq, ResultVal(_), ResultVal(_)) => {
            Ok(Bool(lv == rv))
        }
        (BinOp::CmpNe, OptionVal(_), OptionVal(_)) | (BinOp::CmpNe, ResultVal(_), ResultVal(_)) => {
            Ok(Bool(lv != rv))
        }

        (BinOp::Add | BinOp::Sub, Sparse(a), Sparse(b)) => a.merged(op, b).map(Sparse),
        (BinOp::Mul, Sparse(a), by) | (BinOp::Mul, by, Sparse(a)) => a.scaled(by).map(Sparse),

        _ => Err(InterpError::TypeError {
            detail: format!("unsupported binop {:?} on {:?} and {:?}", op, lv, rv),
        }),
    }
}

// ---------------------------------------------------------------------------
// Phase 104: Builtin function interpreter dispatch
// ---------------------------------------------------------------------------

/// Thread-local store for TCP streams/listeners used by the interpreter.
mod tcp_store {
    use super::http::{Inbox, Response};
    use std::collections::{BTreeMap, HashMap};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    static STREAMS: OnceLock<Mutex<HashMap<i64, Arc<TcpStream>>>> = OnceLock::new();
    static LISTENERS: OnceLock<Mutex<HashMap<i64, Arc<TcpListener>>>> = OnceLock::new();
    static NEXT_ID: AtomicI64 = AtomicI64::new(1);
    /// Responses that async tasks are reading: what has come, or the whole.
    static INBOXES: Mutex<BTreeMap<i64, Result<Response, Inbox>>> = Mutex::new(BTreeMap::new());

    /// Reads once from a connection that has something to read (`late`: that
    /// had nothing in time). True when the response is over.
    pub fn receive_response(id: i64, is_head: bool, late: bool) -> bool {
        let stream = streams().lock().unwrap().get(&id).cloned();
        let mut inbox = match INBOXES.lock().unwrap().remove(&id) {
            Some(Err(inbox)) => inbox,
            _ => Inbox::default(),
        };
        let over = match stream {
            Some(stream) if !late => inbox.receive(&mut &*stream, is_head),
            _ => inbox.late(is_head),
        };
        let done = over.is_some();
        INBOXES.lock().unwrap().insert(id, over.ok_or(inbox));
        done
    }

    /// The status and the body of a response that is over.
    pub fn take_response(id: i64) -> (i64, String) {
        match INBOXES.lock().unwrap().remove(&id) {
            Some(Ok(response)) => response.into_parts(),
            _ => (0, String::new()),
        }
    }

    fn next_handle() -> i64 {
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    }

    fn streams() -> &'static Mutex<HashMap<i64, Arc<TcpStream>>> {
        STREAMS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn listeners() -> &'static Mutex<HashMap<i64, Arc<TcpListener>>> {
        LISTENERS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub fn store_stream(s: TcpStream) -> i64 {
        let id = next_handle();
        streams().lock().unwrap().insert(id, Arc::new(s));
        id
    }
    pub fn store_listener(l: TcpListener) -> i64 {
        let id = next_handle();
        listeners().lock().unwrap().insert(id, Arc::new(l));
        id
    }
    /// The OS socket behind a stream or listener handle, for readiness
    /// polling (`async_readable`); -1 for an unknown handle.
    pub fn raw_socket(id: i64) -> i64 {
        #[cfg(unix)]
        use std::os::unix::io::AsRawFd as AsRaw;
        #[cfg(windows)]
        use std::os::windows::io::AsRawSocket as AsRaw;
        #[cfg(windows)]
        fn raw(s: &impl AsRaw) -> i64 {
            s.as_raw_socket() as i64
        }
        #[cfg(unix)]
        fn raw(s: &impl AsRaw) -> i64 {
            s.as_raw_fd() as i64
        }
        #[cfg(any(windows, unix))]
        {
            if let Some(stream) = streams().lock().unwrap().get(&id) {
                return raw(&**stream);
            }
            if let Some(listener) = listeners().lock().unwrap().get(&id) {
                return raw(&**listener);
            }
        }
        let _ = id;
        -1
    }
    pub fn read_stream(id: i64) -> Result<String, ()> {
        use std::io::Read;
        let stream = {
            let map = streams().lock().unwrap();
            map.get(&id).cloned()
        };
        if let Some(stream) = stream {
            let mut buf = vec![0u8; 8192];
            // Read directly from &TcpStream (it is thread-safe and implements Read)
            match (&*stream).read(&mut buf) {
                Ok(n) => Ok(String::from_utf8_lossy(&buf[..n]).to_string()),
                Err(_) => Err(()),
            }
        } else {
            Err(())
        }
    }
    pub fn write_stream(id: i64, data: &str) {
        use std::io::Write;
        let stream = {
            let map = streams().lock().unwrap();
            map.get(&id).cloned()
        };
        if let Some(stream) = stream {
            // Write directly to &TcpStream (it is thread-safe and implements Write)
            let _ = (&*stream).write_all(data.as_bytes());
        }
    }
    pub fn write_stream_all(id: i64, data: &[u8]) -> Result<usize, ()> {
        use std::io::Write;
        let stream = {
            let map = streams().lock().unwrap();
            map.get(&id).cloned()
        };
        let Some(stream) = stream else {
            return Err(());
        };
        (&*stream).write_all(data).map_err(|_| ())?;
        Ok(data.len())
    }
    pub fn read_stream_max(id: i64, max_bytes: usize) -> Result<Vec<u8>, ()> {
        use std::io::Read;
        if max_bytes == 0 || max_bytes > 16 * 1024 * 1024 {
            return Err(());
        }
        let stream = {
            let map = streams().lock().unwrap();
            map.get(&id).cloned()
        };
        let Some(stream) = stream else {
            return Err(());
        };
        let mut bytes = vec![0; max_bytes];
        let count = (&*stream).read(&mut bytes).map_err(|_| ())?;
        bytes.truncate(count);
        Ok(bytes)
    }
    pub fn set_timeout(id: i64, read_ms: u64, write_ms: u64) -> Result<(), ()> {
        let stream = {
            let map = streams().lock().unwrap();
            map.get(&id).cloned()
        };
        let Some(stream) = stream else {
            return Err(());
        };
        // 0 waits without a limit.
        let limit = |ms| (ms > 0).then(|| std::time::Duration::from_millis(ms));
        stream.set_read_timeout(limit(read_ms)).map_err(|_| ())?;
        stream.set_write_timeout(limit(write_ms)).map_err(|_| ())
    }
    /// The read (or write) timeout in milliseconds, 0 for none.
    pub fn timeout_ms(id: i64, writing: bool) -> i64 {
        let stream = streams().lock().unwrap().get(&id).cloned();
        let limit = stream.and_then(|s| {
            if writing {
                s.write_timeout().ok()?
            } else {
                s.read_timeout().ok()?
            }
        });
        limit.map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
    }
    pub fn end(id: i64, refused: bool) {
        let stream = streams().lock().unwrap().get(&id).cloned();
        if let Some(stream) = stream {
            super::http::finish(&stream, refused);
        }
        close(id);
    }
    pub fn read_request(id: i64, max_body: usize) -> (i64, Vec<u8>) {
        let stream = streams().lock().unwrap().get(&id).cloned();
        match stream {
            Some(stream) => super::http::read_request(&mut &*stream, max_body),
            None => (0, Vec::new()),
        }
    }
    pub fn shutdown(id: i64) -> Result<(), ()> {
        let stream = {
            let map = streams().lock().unwrap();
            map.get(&id).cloned()
        };
        let Some(stream) = stream else {
            return Err(());
        };
        stream.shutdown(std::net::Shutdown::Both).map_err(|_| ())
    }
    pub fn connect_start(host: &str, port: u16) -> Result<i64, ()> {
        let stream = TcpStream::connect((host, port)).map_err(|_| ())?;
        let _ = stream.set_nonblocking(true);
        Ok(store_stream(stream))
    }
    pub fn connect_finish(id: i64) -> Result<(), ()> {
        let stream = {
            let map = streams().lock().unwrap();
            map.get(&id).cloned()
        };
        let Some(stream) = stream else {
            return Err(());
        };
        let _ = stream.set_nonblocking(false);
        stream.peer_addr().map(|_| ()).map_err(|_| ())
    }
    pub fn write_nonblocking(id: i64, data: &str, offset: usize) -> i64 {
        use std::io::Write;
        let bytes = data.as_bytes();
        if offset >= bytes.len() {
            return 0;
        }
        let stream = {
            let map = streams().lock().unwrap();
            map.get(&id).cloned()
        };
        let Some(stream) = stream else {
            return -1;
        };
        let _ = stream.set_nonblocking(true);
        let res = (&*stream).write(&bytes[offset..]);
        let _ = stream.set_nonblocking(false);
        match res {
            Ok(n) if n > 0 => n as i64,
            Ok(_) => -1,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => 0,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => 0,
            Err(_) => -1,
        }
    }
    pub fn accept_listener(id: i64) -> Result<i64, ()> {
        let listener = {
            let map = listeners().lock().unwrap();
            map.get(&id).cloned()
        };
        if let Some(listener) = listener {
            match listener.accept() {
                Ok((stream, _)) => Ok(store_stream(stream)),
                Err(_) => Err(()),
            }
        } else {
            Err(())
        }
    }
    pub fn close(id: i64) {
        INBOXES.lock().unwrap().remove(&id);
        streams().lock().unwrap().remove(&id);
        listeners().lock().unwrap().remove(&id);
    }
}

/// Thread-safe in-process rustls store for interpreter TLS/mTLS sockets.
mod tls_store {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
    use rustls::server::WebPkiClientVerifier;
    use rustls::{
        ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned,
    };
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    fn ensure_crypto() {
        crate::evolution::tls::ensure_crypto_provider();
    }

    /// Configurations with the one provider and rustls's default versions.
    fn server_builder() -> Option<rustls::ConfigBuilder<ServerConfig, rustls::WantsVerifier>> {
        ServerConfig::builder_with_provider(crate::evolution::tls::crypto_provider())
            .with_safe_default_protocol_versions()
            .ok()
    }

    fn client_builder() -> Option<rustls::ConfigBuilder<ClientConfig, rustls::WantsVerifier>> {
        ClientConfig::builder_with_provider(crate::evolution::tls::crypto_provider())
            .with_safe_default_protocol_versions()
            .ok()
    }

    struct ListenerEntry {
        listener: TcpListener,
        config: Arc<ServerConfig>,
    }

    enum TlsConn {
        Server(StreamOwned<ServerConnection, TcpStream>),
        Client(StreamOwned<ClientConnection, TcpStream>),
    }

    impl TlsConn {
        fn peer_sha256(&self) -> Option<String> {
            let certs = match self {
                Self::Server(s) => s.conn.peer_certificates(),
                Self::Client(s) => s.conn.peer_certificates(),
            }?;
            let leaf = certs.first()?;
            let digest = Sha256::digest(leaf.as_ref());
            Some(digest.iter().map(|b| format!("{b:02x}")).collect())
        }
    }

    impl Read for TlsConn {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self {
                Self::Server(s) => s.read(buf),
                Self::Client(s) => s.read(buf),
            }
        }
    }

    impl Write for TlsConn {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            match self {
                Self::Server(s) => s.write(buf),
                Self::Client(s) => s.write(buf),
            }
        }
        fn flush(&mut self) -> std::io::Result<()> {
            match self {
                Self::Server(s) => s.flush(),
                Self::Client(s) => s.flush(),
            }
        }
    }

    static NEXT_ID: AtomicI64 = AtomicI64::new(1);
    static LISTENERS: OnceLock<Mutex<HashMap<i64, Arc<ListenerEntry>>>> = OnceLock::new();
    static STREAMS: OnceLock<Mutex<HashMap<i64, Arc<Mutex<TlsConn>>>>> = OnceLock::new();

    fn listeners() -> &'static Mutex<HashMap<i64, Arc<ListenerEntry>>> {
        LISTENERS.get_or_init(|| Mutex::new(HashMap::new()))
    }
    fn streams() -> &'static Mutex<HashMap<i64, Arc<Mutex<TlsConn>>>> {
        STREAMS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn parse_certs(pem: &str) -> Result<Vec<CertificateDer<'static>>, ()> {
        CertificateDer::pem_slice_iter(pem.as_bytes())
            .map(|r| r.map_err(|_| ()))
            .collect()
    }
    fn parse_key(pem: &str) -> Result<PrivateKeyDer<'static>, ()> {
        PrivateKeyDer::from_pem_slice(pem.as_bytes()).map_err(|_| ())
    }

    pub fn listen(
        bind_ip: &str,
        port: i64,
        cert_pem: &str,
        key_pem: &str,
        client_ca_pem: &str,
    ) -> i64 {
        ensure_crypto();
        if !(0..=65535).contains(&port) {
            return -1;
        }
        let ip = if bind_ip.is_empty() {
            "127.0.0.1"
        } else {
            bind_ip
        };
        let (Ok(certs), Ok(key)) = (parse_certs(cert_pem), parse_key(key_pem)) else {
            return -1;
        };
        let cfg = if client_ca_pem.trim().is_empty() {
            let Some(b) = server_builder() else {
                return -1;
            };
            let Ok(c) = b.with_no_client_auth().with_single_cert(certs, key) else {
                return -1;
            };
            c
        } else {
            let Ok(ca_certs) = parse_certs(client_ca_pem) else {
                return -1;
            };
            let mut roots = RootCertStore::empty();
            for cert in ca_certs {
                if roots.add(cert).is_err() {
                    return -1;
                }
            }
            let provider = crate::evolution::tls::crypto_provider();
            let Ok(verifier) =
                WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider).build()
            else {
                return -1;
            };
            let Some(b) = server_builder() else {
                return -1;
            };
            let Ok(c) = b
                .with_client_cert_verifier(verifier)
                .with_single_cert(certs, key)
            else {
                return -1;
            };
            c
        };
        let Ok(listener) = TcpListener::bind(format!("{ip}:{port}")) else {
            return -1;
        };
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        listeners().lock().unwrap().insert(
            id,
            Arc::new(ListenerEntry {
                listener,
                config: Arc::new(cfg),
            }),
        );
        id
    }

    pub fn listener_port(id: i64) -> i64 {
        listeners()
            .lock()
            .unwrap()
            .get(&id)
            .and_then(|e| e.listener.local_addr().ok())
            .map(|a| i64::from(a.port()))
            .unwrap_or(-1)
    }

    /// Finishes the handshake; a peer that says nothing for 30 seconds does
    /// not hold the caller up.
    fn handshake<D>(conn: &mut rustls::ConnectionCommon<D>, tcp: &mut TcpStream) -> bool {
        let limit = Some(std::time::Duration::from_secs(30));
        if tcp.set_read_timeout(limit).is_err() || tcp.set_write_timeout(limit).is_err() {
            return false;
        }
        while conn.is_handshaking() {
            if conn.complete_io(tcp).is_err() {
                return false;
            }
        }
        tcp.set_read_timeout(None).is_ok() && tcp.set_write_timeout(None).is_ok()
    }

    pub fn accept(id: i64) -> i64 {
        ensure_crypto();
        let Some(entry) = listeners().lock().unwrap().get(&id).cloned() else {
            return -1;
        };
        let Ok((mut tcp, _)) = entry.listener.accept() else {
            return -1;
        };
        let Ok(mut conn) = ServerConnection::new(Arc::clone(&entry.config)) else {
            return -1;
        };
        if !handshake(&mut conn, &mut tcp) {
            return -1;
        }
        let sid = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        streams().lock().unwrap().insert(
            sid,
            Arc::new(Mutex::new(TlsConn::Server(StreamOwned::new(conn, tcp)))),
        );
        sid
    }

    pub fn connect(
        host: &str,
        port: i64,
        ca_pem: &str,
        client_cert_pem: &str,
        client_key_pem: &str,
    ) -> i64 {
        ensure_crypto();
        if !(1..=65535).contains(&port) {
            return -1;
        }
        let Ok(ca_certs) = parse_certs(ca_pem) else {
            return -1;
        };
        if ca_certs.is_empty() {
            return -1;
        }
        let mut roots = RootCertStore::empty();
        for cert in ca_certs {
            if roots.add(cert).is_err() {
                return -1;
            }
        }
        let Some(builder) = client_builder() else {
            return -1;
        };
        let builder = builder.with_root_certificates(roots);
        let cfg = if !client_cert_pem.trim().is_empty() && !client_key_pem.trim().is_empty() {
            let (Ok(certs), Ok(key)) = (parse_certs(client_cert_pem), parse_key(client_key_pem))
            else {
                return -1;
            };
            let Ok(c) = builder.with_client_auth_cert(certs, key) else {
                return -1;
            };
            c
        } else {
            builder.with_no_client_auth()
        };
        let Ok(server_name) = ServerName::try_from(host.to_owned()) else {
            return -1;
        };
        let Ok(mut tcp) = TcpStream::connect((host, port as u16)) else {
            return -1;
        };
        let Ok(mut conn) = ClientConnection::new(Arc::new(cfg), server_name) else {
            return -1;
        };
        if !handshake(&mut conn, &mut tcp) {
            return -1;
        }
        let sid = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        streams().lock().unwrap().insert(
            sid,
            Arc::new(Mutex::new(TlsConn::Client(StreamOwned::new(conn, tcp)))),
        );
        sid
    }

    pub fn read_request(id: i64, max_body: usize) -> (i64, Vec<u8>) {
        let Some(stream) = streams().lock().unwrap().get(&id).cloned() else {
            return (0, Vec::new());
        };
        let mut guard = stream.lock().unwrap();
        super::http::read_request(&mut *guard, max_body)
    }

    /// Bounds each read and write of a stream; 0 waits without a limit.
    pub fn set_timeout(id: i64, read_ms: i64, write_ms: i64) -> i64 {
        let Some(stream) = streams().lock().unwrap().get(&id).cloned() else {
            return -1;
        };
        let (Ok(read_ms), Ok(write_ms)) = (u64::try_from(read_ms), u64::try_from(write_ms)) else {
            return -1;
        };
        let limit = |ms| (ms > 0).then(|| std::time::Duration::from_millis(ms));
        let guard = stream.lock().unwrap();
        let tcp = match &*guard {
            TlsConn::Server(s) => &s.sock,
            TlsConn::Client(s) => &s.sock,
        };
        let set = tcp.set_read_timeout(limit(read_ms)).is_ok()
            && tcp.set_write_timeout(limit(write_ms)).is_ok();
        if set {
            0
        } else {
            -1
        }
    }

    pub fn read(id: i64, max_bytes: usize) -> String {
        if max_bytes == 0 || max_bytes > 16 * 1024 * 1024 {
            return String::new();
        }
        let Some(stream) = streams().lock().unwrap().get(&id).cloned() else {
            return String::new();
        };
        let mut buf = vec![0u8; max_bytes];
        let mut guard = stream.lock().unwrap();
        match guard.read(&mut buf) {
            Ok(n) => String::from_utf8_lossy(&buf[..n]).into_owned(),
            Err(_) => String::new(),
        }
    }

    pub fn write(id: i64, data: &str) -> i64 {
        let Some(stream) = streams().lock().unwrap().get(&id).cloned() else {
            return -1;
        };
        let bytes = data.as_bytes();
        let mut guard = stream.lock().unwrap();
        if guard.write_all(bytes).is_err() || guard.flush().is_err() {
            return -1;
        }
        bytes.len() as i64
    }

    pub fn peer_cert_sha256(id: i64) -> String {
        streams()
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .and_then(|s| s.lock().unwrap().peer_sha256())
            .unwrap_or_default()
    }

    pub fn close_stream(id: i64) -> i64 {
        let Some(stream) = streams().lock().unwrap().remove(&id) else {
            return -1;
        };
        if let TlsConn::Server(s) = &mut *stream.lock().unwrap() {
            s.conn.send_close_notify();
            let _ = s.conn.complete_io(&mut s.sock);
            super::http::finish(&s.sock, false);
        }
        0
    }

    pub fn close_listener(id: i64) -> i64 {
        if listeners().lock().unwrap().remove(&id).is_some() {
            0
        } else {
            -1
        }
    }
}

use crate::evolution::host as evolve_store;

mod udp_store {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::net::UdpSocket;

    thread_local! {
        static SOCKETS: RefCell<HashMap<i64, UdpSocket>> = RefCell::new(HashMap::new());
        static NEXT_ID: RefCell<i64> = const { RefCell::new(1000) };
    }

    fn next_handle() -> i64 {
        NEXT_ID.with(|c| {
            let id = *c.borrow();
            *c.borrow_mut() = id + 1;
            id
        })
    }

    pub fn store_socket(s: UdpSocket) -> i64 {
        let id = next_handle();
        SOCKETS.with(|m| m.borrow_mut().insert(id, s));
        id
    }
    pub fn send_socket(id: i64, addr_port: &str, data: &[u8]) -> Result<(), ()> {
        SOCKETS.with(|m| {
            let map = m.borrow();
            if let Some(sock) = map.get(&id) {
                sock.send_to(data, addr_port).map(|_| ()).map_err(|_| ())
            } else {
                Err(())
            }
        })
    }
    pub fn recv_socket(id: i64) -> Result<String, ()> {
        SOCKETS.with(|m| {
            let map = m.borrow();
            if let Some(sock) = map.get(&id) {
                let mut buf = vec![0u8; 65536];
                match sock.recv_from(&mut buf) {
                    Ok((n, from)) => Ok(format!("{from}:{}", String::from_utf8_lossy(&buf[..n]))),
                    Err(_) => Err(()),
                }
            } else {
                Err(())
            }
        })
    }
    pub fn close(id: i64) {
        SOCKETS.with(|m| {
            m.borrow_mut().remove(&id);
        });
    }
}

#[cfg(windows)]
fn lookup_dynamic_symbol(name: &str) -> Option<*const u8> {
    use std::ffi::CString;
    use std::sync::OnceLock;

    static MSVCRT: OnceLock<usize> = OnceLock::new();
    let msvcrt_handle = *MSVCRT.get_or_init(|| load_library("msvcrt.dll") as usize) as *mut u8;

    let cs = CString::new(name.as_bytes()).unwrap_or_default();

    // 1. Search in loaded msvcrt.dll first
    if !msvcrt_handle.is_null() {
        let proc = unsafe { winapi_GetProcAddress(msvcrt_handle, cs.as_ptr()) };
        if !proc.is_null() {
            return Some(proc as *const u8);
        }
    }

    // 2. Search in main process itself
    unsafe {
        let main_handle = GetModuleHandleA(std::ptr::null());
        if !main_handle.is_null() {
            let proc = winapi_GetProcAddress(main_handle, cs.as_ptr());
            if !proc.is_null() {
                return Some(proc as *const u8);
            }
        }
    }

    None
}

#[cfg(unix)]
fn lookup_dynamic_symbol(name: &str) -> Option<*const u8> {
    use std::ffi::CString;
    use std::sync::OnceLock;

    static GLOBAL_HANDLE: OnceLock<usize> = OnceLock::new();
    let handle = *GLOBAL_HANDLE.get_or_init(|| unsafe {
        libc_dlopen(std::ptr::null(), 1) as usize // RTLD_LAZY = 1
    }) as *mut u8;

    let cs = CString::new(name.as_bytes()).unwrap_or_default();
    unsafe {
        if !handle.is_null() {
            let sym = libc_dlsym(handle, cs.as_ptr());
            if !sym.is_null() {
                return Some(sym as *const u8);
            }
        }
    }
    // On Windows the program exports the functions for models, and the search above finds
    // them. Here `dlsym` does not see what is linked into the program itself.
    if name.starts_with("iris_mlrt_") || name.starts_with("iris_onnx_get_") {
        let sym = unsafe { iris_runtime_resolve(cs.as_ptr()) };
        return (!sym.is_null()).then_some(sym as *const u8);
    }
    None
}

#[cfg(unix)]
extern "C" {
    fn iris_runtime_resolve(name: *const std::os::raw::c_char) -> *mut std::ffi::c_void;
}

#[cfg(not(any(windows, unix)))]
fn lookup_dynamic_symbol(_name: &str) -> Option<*const u8> {
    None
}

/// Look through `&`/`&mut` cells to the value they hold.
fn deref_cell(v: &IrValue) -> IrValue {
    match v {
        IrValue::MutCell(cell) | IrValue::Atomic(cell) => deref_cell(&cell.lock().unwrap()),
        other => other.clone(),
    }
}

/// An `MLTensor`, `(list<f64>, list<i64>)`, as flat values and dimensions.
fn interp_ml_tensor(v: &IrValue) -> Option<crate::runtime_bindings::FlatTensor> {
    let IrValue::Tuple(parts) = deref_cell(v) else {
        return None;
    };
    let [IrValue::List(data), IrValue::List(shape)] = parts.as_slice() else {
        return None;
    };
    let data = data.lock().unwrap().iter().map(f64_arg).collect();
    let shape = shape.lock().unwrap().iter().map(i64_arg).collect();
    Some((data, shape))
}

/// A `list<MLTensor>`, or `None` when it is not one or an item is not a tensor.
fn interp_ml_tensors(v: &IrValue) -> Option<Vec<crate::runtime_bindings::FlatTensor>> {
    match deref_cell(v) {
        IrValue::List(items) => items.lock().unwrap().iter().map(interp_ml_tensor).collect(),
        _ => None,
    }
}

/// The model runtime behind an `iris_mlrt_*` extern name.
fn ml_backend(name: &str) -> crate::runtime_bindings::MlBackend {
    use crate::runtime_bindings::MlBackend;
    if name.starts_with("iris_mlrt_pytorch") {
        MlBackend::Torch
    } else if name.starts_with("iris_mlrt_tf") {
        MlBackend::TensorFlow
    } else {
        MlBackend::Onnx
    }
}

/// An `MLTensor` value; empty lists when the run produced nothing.
fn ml_tensor_value((data, shape): crate::runtime_bindings::FlatTensor) -> IrValue {
    let list = |items: Vec<IrValue>| IrValue::List(Arc::new(Mutex::new(items)));
    IrValue::Tuple(vec![
        list(data.into_iter().map(IrValue::F64).collect()),
        list(shape.into_iter().map(IrValue::I64).collect()),
    ])
}

fn str_arg(v: &IrValue) -> String {
    match v {
        IrValue::Str(s) => s.clone(),
        _ => format!("{}", v),
    }
}

fn i64_arg(v: &IrValue) -> i64 {
    match v {
        IrValue::I64(n) => *n,
        IrValue::I32(n) => *n as i64,
        IrValue::U64(n) => *n as i64,
        IrValue::F64(f) => *f as i64,
        _ => 0,
    }
}

fn f64_arg(v: &IrValue) -> f64 {
    match v {
        IrValue::F64(f) => *f,
        IrValue::F32(f) => *f as f64,
        IrValue::I64(n) => *n as f64,
        IrValue::I32(n) => *n as f64,
        IrValue::U64(n) => *n as f64,
        _ => 0.0,
    }
}

/// Live FFI out-parameter cells: address -> byte length.
///
/// A process-wide registry because `interp_builtin` is a free function, and
/// because the addresses are handed to foreign code — these are deliberately
/// outside the refcounting GC, whose lifetime analysis cannot follow a pointer
/// that has crossed into C. Tracking the length lets every read be
/// bounds-checked and makes a double free a no-op rather than undefined
/// behaviour.
fn ffi_out_cells() -> std::sync::MutexGuard<'static, std::collections::HashMap<i64, usize>> {
    static CELLS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<i64, usize>>> =
        std::sync::OnceLock::new();
    CELLS
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

// Probe the launcher before running user code. Windows app aliases can
// start successfully and then report that Python is missing. Never retry
// the user's script on a nonzero exit, since it may have side effects.
fn check_python() -> Result<(), InterpError> {
    security::check_ffi("python")?;
    security::check_process("python")?;
    Ok(())
}

/// The function `name` of an opened library, or null.
fn library_function(handle: i64, name: &str) -> *const u8 {
    let Ok(name) = std::ffi::CString::new(name) else {
        return std::ptr::null();
    };
    if handle == 0 {
        return std::ptr::null();
    }
    #[cfg(windows)]
    // SAFETY: the handle comes from `ffi_open`, and the name ends with NUL.
    unsafe {
        winapi_GetProcAddress(handle as *mut u8, name.as_ptr()) as *const u8
    }
    #[cfg(unix)]
    // SAFETY: as above.
    unsafe {
        library_symbol(handle, &name) as *const u8
    }
    #[cfg(not(any(windows, unix)))]
    std::ptr::null()
}

fn interp_builtin(name: &str, args: &[IrValue]) -> Result<IrValue, InterpError> {
    match name {
        // ---- File Streams ----
        "file_open" => Ok(IrValue::I64(files::open(
            &str_arg(&args[0]),
            &str_arg(&args[1]),
        )?)),
        "file_close" => Ok(IrValue::Bool(files::close(i64_arg(&args[0])))),
        "file_read" => Ok(IrValue::Str(files::read(
            i64_arg(&args[0]),
            i64_arg(&args[1]),
        ))),
        "file_write" => Ok(IrValue::Bool(files::write(
            i64_arg(&args[0]),
            &str_arg(&args[1]),
        )?)),

        // ---- Reflection & Dynamic Evaluation ----
        "reflection_available" | "iris_reflection_available" => Ok(IrValue::Bool(true)),
        "validate" | "iris_validate" | "reflect_validate" => {
            let code = str_arg(&args[0]);
            let (_, parse_errors) = crate::compile_with_recovery(&code);
            if !parse_errors.is_empty() {
                return Ok(IrValue::Bool(false));
            }
            Ok(IrValue::Bool(
                crate::meta::compile_text(&code, "reflect_validate_mod").is_ok(),
            ))
        }
        "eval" | "iris_eval" | "reflect_eval" => {
            let code = str_arg(&args[0]);
            match crate::meta::compile_text(&code, "reflect_eval_mod") {
                Ok(module) => {
                    let target_fn = module
                        .function_by_name("main")
                        .or_else(|| module.functions().first());
                    if let Some(func) = target_fn {
                        match eval_function_in_module(&module, func, &[]) {
                            Ok(vals) => {
                                let s = if let Some(v) = vals.first() {
                                    match v {
                                        IrValue::Str(value) => value.clone(),
                                        other => other.to_string(),
                                    }
                                } else {
                                    String::new()
                                };
                                Ok(IrValue::ResultVal(Ok(Box::new(IrValue::Str(s)))))
                            }
                            Err(e) => Ok(IrValue::ResultVal(Err(Box::new(IrValue::Str(format!(
                                "{}",
                                e
                            )))))),
                        }
                    } else {
                        Ok(IrValue::ResultVal(Err(Box::new(IrValue::Str(
                            "no executable function found in module".into(),
                        )))))
                    }
                }
                Err(e) => Ok(IrValue::ResultVal(Err(Box::new(IrValue::Str(format!(
                    "{}",
                    e
                )))))),
            }
        }
        "eval_i64" | "iris_eval_i64" | "reflect_eval_i64" => {
            let code = str_arg(&args[0]);
            match crate::compile_to_module(&code, "reflect_eval_i64_mod") {
                Ok(module) => {
                    let target_fn = module
                        .function_by_name("main")
                        .or_else(|| module.functions().first());
                    if let Some(func) = target_fn {
                        match eval_function_in_module(&module, func, &[]) {
                            Ok(vals) => {
                                let n = if let Some(v) = vals.first() {
                                    i64_arg(v)
                                } else {
                                    0
                                };
                                Ok(IrValue::ResultVal(Ok(Box::new(IrValue::I64(n)))))
                            }
                            Err(e) => Ok(IrValue::ResultVal(Err(Box::new(IrValue::Str(format!(
                                "{}",
                                e
                            )))))),
                        }
                    } else {
                        Ok(IrValue::ResultVal(Err(Box::new(IrValue::Str(
                            "no executable function found in module".into(),
                        )))))
                    }
                }
                Err(e) => Ok(IrValue::ResultVal(Err(Box::new(IrValue::Str(format!(
                    "{}",
                    e
                )))))),
            }
        }

        // ---- Compiler-hosted typed metaprogramming ----
        "iris_meta_analyze" | "meta_analyze" => {
            let code = str_arg(&args[0]);
            match crate::meta::analyze_source_json(&code, "meta_runtime") {
                Ok(json) => Ok(IrValue::ResultVal(Ok(Box::new(IrValue::Str(json))))),
                Err(error) => Ok(IrValue::ResultVal(Err(Box::new(IrValue::Str(
                    error.to_string(),
                ))))),
            }
        }
        "iris_meta_emit_ir" | "meta_emit_ir" => {
            let code = str_arg(&args[0]);
            match crate::meta::emit_ir(&code, "meta_runtime") {
                Ok(ir) => Ok(IrValue::ResultVal(Ok(Box::new(IrValue::Str(ir))))),
                Err(error) => Ok(IrValue::ResultVal(Err(Box::new(IrValue::Str(
                    error.to_string(),
                ))))),
            }
        }
        "iris_meta_apply_edit" | "meta_apply_edit" => {
            let code = str_arg(&args[0]);
            let start = usize::try_from(i64_arg(&args[1])).unwrap_or(usize::MAX);
            let end = usize::try_from(i64_arg(&args[2])).unwrap_or(usize::MAX);
            let replacement = str_arg(&args[3]);
            match crate::meta::apply_checked_edit(
                &code,
                start,
                end,
                &replacement,
                "meta_runtime_edit",
            ) {
                Ok(edited) => Ok(IrValue::ResultVal(Ok(Box::new(IrValue::Str(edited))))),
                Err(error) => Ok(IrValue::ResultVal(Err(Box::new(IrValue::Str(
                    error.to_string(),
                ))))),
            }
        }

        // ---- TCP ----
        "tcp_connect" => {
            let host = str_arg(&args[0]);
            let port = i64_arg(&args[1]);
            security::check_network(&host)?;
            match std::net::TcpStream::connect(format!("{}:{}", host, port)) {
                Ok(stream) => Ok(IrValue::I64(tcp_store::store_stream(stream))),
                Err(_) => Ok(IrValue::I64(-1)),
            }
        }
        "tcp_connect_async" => {
            let host = str_arg(&args[0]);
            let port = i64_arg(&args[1]);
            security::check_network(&host)?;
            Ok(IrValue::Task(async_exec::spawn_io(
                move || match std::net::TcpStream::connect(format!("{}:{}", host, port)) {
                    Ok(stream) => IrValue::I64(tcp_store::store_stream(stream)),
                    Err(_) => IrValue::I64(-1),
                },
            )))
        }
        "tcp_listen" => {
            let port = i64_arg(&args[0]);
            security::check_network("0.0.0.0")?;
            match std::net::TcpListener::bind(format!("0.0.0.0:{}", port)) {
                Ok(listener) => Ok(IrValue::I64(tcp_store::store_listener(listener))),
                Err(_) => Ok(IrValue::I64(-1)),
            }
        }
        "tcp_accept" => {
            let id = i64_arg(&args[0]);
            Ok(IrValue::I64(tcp_store::accept_listener(id).unwrap_or(-1)))
        }
        "tcp_read" => {
            let id = i64_arg(&args[0]);
            Ok(IrValue::Str(tcp_store::read_stream(id).unwrap_or_default()))
        }
        "tcp_write" => {
            let id = i64_arg(&args[0]);
            let data = str_arg(&args[1]);
            tcp_store::write_stream(id, &data);
            Ok(IrValue::I64(0))
        }
        "tcp_write_async" => {
            let id = i64_arg(&args[0]);
            let data = str_arg(&args[1]);
            Ok(IrValue::Task(async_exec::spawn_io(move || {
                tcp_store::write_stream(id, &data);
                IrValue::I64(0)
            })))
        }
        "tcp_close" => {
            let id = i64_arg(&args[0]);
            tcp_store::close(id);
            Ok(IrValue::I64(0))
        }
        // ---- UDP ----
        "udp_open" => {
            let (host, port) = match args {
                [port] => ("0.0.0.0".to_owned(), i64_arg(port)),
                [host, port] => (str_arg(host), i64_arg(port)),
                _ => return Ok(IrValue::I64(-1)),
            };
            security::check_network(&host)?;
            match std::net::UdpSocket::bind(format!("{}:{}", host, port)) {
                Ok(sock) => {
                    let _ = sock.set_read_timeout(Some(std::time::Duration::from_millis(100)));
                    Ok(IrValue::I64(udp_store::store_socket(sock)))
                }
                Err(_) => Ok(IrValue::I64(-1)),
            }
        }
        "udp_send" | "udp_send_call" => {
            let id = i64_arg(&args[0]);
            let packet = str_arg(&args[1]);
            let Some((host, rest)) = packet.split_once(':') else {
                return Ok(IrValue::I64(-1));
            };
            security::check_network(host)?;
            let Some((port, data)) = rest.split_once(':') else {
                return Ok(IrValue::I64(-1));
            };
            if udp_store::send_socket(id, &format!("{host}:{port}"), data.as_bytes()).is_ok() {
                Ok(IrValue::I64(0))
            } else {
                Ok(IrValue::I64(-1))
            }
        }
        "udp_recv" => {
            let id = i64_arg(&args[0]);
            Ok(IrValue::Str(udp_store::recv_socket(id).unwrap_or_default()))
        }
        "udp_close" | "udp_close_call" => {
            let id = i64_arg(&args[0]);
            udp_store::close(id);
            Ok(IrValue::I64(0))
        }
        // ---- HTTP ----
        "http_get" => {
            let url = str_arg(&args[0]);
            security::check_network(&url)?;
            Ok(IrValue::Str(http_request("GET", &url, "")))
        }
        "http_get_async" => {
            let url = str_arg(&args[0]);
            security::check_network(&url)?;
            Ok(IrValue::Task(async_exec::spawn_io(move || {
                IrValue::Str(http_request("GET", &url, ""))
            })))
        }
        "http_post" => {
            let url = str_arg(&args[0]);
            let body = str_arg(&args[1]);
            security::check_network(&url)?;
            Ok(IrValue::Str(http_request("POST", &url, &body)))
        }
        "http_request" => {
            let method = str_arg(&args[0]);
            let url = str_arg(&args[1]);
            let body = if args.len() > 2 {
                str_arg(&args[2])
            } else {
                String::new()
            };
            security::check_network(&url)?;
            Ok(IrValue::Str(http_request(&method, &url, &body)))
        }
        "http_post_json" => {
            let url = str_arg(&args[0]);
            let body = str_arg(&args[1]);
            security::check_network(&url)?;
            Ok(IrValue::Str(http_request("POST", &url, &body)))
        }
        // ---- Terminal ----
        "read_key" => Ok(IrValue::I64(console::key())),
        "read_password" => {
            let prompt = args.first().map(str_arg).unwrap_or_default();
            Ok(IrValue::Str(console::password(&prompt)))
        }
        "term_clear" => {
            emit_text("\x1b[2J\x1b[H");
            Ok(IrValue::I64(0))
        }
        "term_cursor" => {
            let row = i64_arg(&args[0]);
            let col = i64_arg(&args[1]);
            emit_text(&format!("\x1b[{};{}H", row, col));
            Ok(IrValue::I64(0))
        }
        "term_show_cursor" => {
            let show = i64_arg(&args[0]);
            if show != 0 {
                emit_text("\x1b[?25h");
            } else {
                emit_text("\x1b[?25l");
            }
            Ok(IrValue::I64(0))
        }
        "term_set_color" => {
            let fg = i64_arg(&args[0]);
            let bg = i64_arg(&args[1]);
            if fg >= 0 {
                emit_text(&format!("\x1b[38;5;{}m", fg));
            }
            if bg >= 0 {
                emit_text(&format!("\x1b[48;5;{}m", bg));
            }
            Ok(IrValue::I64(0))
        }
        "term_reset" => {
            emit_text("\x1b[0m");
            Ok(IrValue::I64(0))
        }
        "term_rows" => Ok(IrValue::I64(console::size().0)),
        "term_cols" => Ok(IrValue::I64(console::size().1)),
        // ---- JSON ----
        "json_parse" => {
            let s = str_arg(&args[0]);
            match serde_json::from_str::<serde_json::Value>(&s) {
                Ok(v) => Ok(json_to_irvalue(&v)),
                Err(_) => Ok(IrValue::Str("null".into())),
            }
        }
        "json_stringify" => {
            let v = &args[0];
            Ok(IrValue::Str(irvalue_to_json(v)))
        }
        // ---- Set (list-backed) ----
        "set_new" => Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
            Vec::new(),
        )))),
        "set_add" => {
            if let IrValue::List(rc) = &args[0] {
                transaction_record_list(rc);
                let mut list = rc.lock().unwrap();
                let item = &args[1];
                if !list.iter().any(|x| irvalue_eq(x, item)) {
                    list.push(item.clone());
                }
            }
            Ok(args[0].clone())
        }
        "set_contains" => {
            if let IrValue::List(rc) = &args[0] {
                let list = rc.lock().unwrap();
                let item = &args[1];
                Ok(IrValue::Bool(list.iter().any(|x| irvalue_eq(x, item))))
            } else {
                Ok(IrValue::Bool(false))
            }
        }
        "set_remove" => {
            if let IrValue::List(rc) = &args[0] {
                transaction_record_list(rc);
                let mut list = rc.lock().unwrap();
                let item = &args[1];
                list.retain(|x| !irvalue_eq(x, item));
            }
            Ok(args[0].clone())
        }
        "set_len" => {
            if let IrValue::List(rc) = &args[0] {
                Ok(IrValue::I64(rc.lock().unwrap().len() as i64))
            } else {
                Ok(IrValue::I64(0))
            }
        }
        "set_to_list" => Ok(args[0].clone()),
        // ---- Regex ----
        "regex_match" => Ok(IrValue::Bool(
            regex_arg(&args[0])?.is_match(&str_arg(&args[1])),
        )),
        "regex_find_all" => {
            let text = str_arg(&args[1]);
            let matches = regex_arg(&args[0])?.matches(&text, usize::MAX);
            let list = matches
                .into_iter()
                .map(|(start, end)| IrValue::Str(text[start..end].to_string()))
                .collect();
            Ok(IrValue::List(Arc::new(Mutex::new(list))))
        }
        "regex_replace" | "regex_replace_all" => {
            let most = if name == "regex_replace" {
                1
            } else {
                usize::MAX
            };
            Ok(IrValue::Str(regex_arg(&args[0])?.replace(
                &str_arg(&args[1]),
                &str_arg(&args[2]),
                most,
            )))
        }
        // ---- DateTime ----
        "datetime_now" => {
            use std::time::{SystemTime, UNIX_EPOCH};
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let s = secs as i64;
            let (y, m, d) = days_to_ymd(s / 86400);
            let time_of_day = s % 86400;
            Ok(IrValue::Str(format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
                y,
                m,
                d,
                time_of_day / 3600,
                (time_of_day % 3600) / 60,
                time_of_day % 60
            )))
        }
        "datetime_timestamp" => {
            use std::time::{SystemTime, UNIX_EPOCH};
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as f64)
                .unwrap_or(0.0);
            Ok(IrValue::F64(secs))
        }
        "time_now_ms" => {
            use std::time::{SystemTime, UNIX_EPOCH};
            let ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            Ok(IrValue::I64(ms))
        }
        "datetime_format" => {
            use std::time::{SystemTime, UNIX_EPOCH};
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            Ok(IrValue::Str(dates::format(&str_arg(&args[0]), secs)))
        }
        // ---- OS / Path ----
        "db_error" => Ok(IrValue::Str(database::error())),
        "cwd" => Ok(IrValue::Str(
            std::env::current_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        )),
        "listdir" => {
            let path = str_arg(&args[0]);
            security::check_fs_read(&path)?;
            let entries: Vec<IrValue> = std::fs::read_dir(&path)
                .into_iter()
                .flatten()
                .filter_map(|e| {
                    e.ok()
                        .map(|e| IrValue::Str(e.file_name().to_string_lossy().into_owned()))
                })
                .collect();
            Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                entries,
            ))))
        }
        "path_join" => {
            let a = str_arg(&args[0]);
            let b = str_arg(&args[1]);
            Ok(IrValue::Str(
                std::path::PathBuf::from(&a).join(&b).display().to_string(),
            ))
        }
        "path_exists" => {
            let p = str_arg(&args[0]);
            security::check_fs_read(&p)?;
            Ok(IrValue::Bool(std::path::Path::new(&p).exists()))
        }
        "mkdir" => {
            let p = str_arg(&args[0]);
            security::check_fs_write(&p)?;
            Ok(IrValue::Bool(std::fs::create_dir_all(&p).is_ok()))
        }
        "remove_file" => {
            let p = str_arg(&args[0]);
            security::check_fs_write(&p)?;
            Ok(IrValue::Bool(std::fs::remove_file(&p).is_ok()))
        }
        // ---- Type introspection ----
        "type_of" => {
            let t = match &args[0] {
                IrValue::I64(_) | IrValue::U64(_) => "int",
                IrValue::I32(_) => "i32",
                IrValue::F64(_) => "float",
                IrValue::F32(_) => "f32",
                IrValue::Bool(_) => "bool",
                IrValue::Str(_) => "str",
                IrValue::List(_) => "list",
                IrValue::Map(_) => "map",
                IrValue::Tuple(_) => "tuple",
                IrValue::Struct(_) => "struct",
                IrValue::Enum(_, _) => "enum",
                IrValue::Array(_) => "array",
                IrValue::Tensor(_, _) => "tensor",
                IrValue::Closure { .. } => "closure",
                IrValue::OptionVal(_) => "option",
                IrValue::ResultVal(_) => "result",
                IrValue::Chan(_) => "chan",
                IrValue::Task(_) => "task",
                IrValue::TaskGroup(_) => "task_group",
                IrValue::Atomic(_) => "atomic",
                IrValue::MutCell(_) => "mut_ref",
                IrValue::Unit => "unit",
                IrValue::Grad { .. } => "grad",
                IrValue::Sparse(_) => "sparse",
                IrValue::TapeNode { .. } => "tape_node",
                IrValue::WeakRef(_) => "weak_ref",
                IrValue::TraitObject { .. } => "trait_object",
                IrValue::Continuation { .. } => "continuation",
            };
            Ok(IrValue::Str(t.to_string()))
        }
        // ---- Random ----
        //
        // SplitMix64, identical to `iris_rng_next` in
        // `src/runtime/iris_runtime.c`. The two implementations must stay bit
        // for bit the same: before this, native used libc `rand()` (15 bits of
        // resolution on this toolchain) while the interpreter chained a
        // `DefaultHasher`, so the same program drew different sequences on the
        // two backends -- and `random` and `random_range` even ran on separate
        // streams. Asserted equal in tests/test_random_determinism.iris.
        "random" => Ok(IrValue::F64(rng_next_f64())),
        "random_range" => {
            let lo = i64_arg(&args[0]);
            let hi = i64_arg(&args[1]);
            if hi <= lo {
                return Ok(IrValue::I64(lo));
            }
            let span = (hi - lo) as u64;
            Ok(IrValue::I64(lo + (rng_next() % span) as i64))
        }
        // Set the stream, returning the seed so a run can log what it used.
        "seed" => {
            let n = i64_arg(&args[0]);
            rng_set_seed(n);
            Ok(IrValue::I64(n))
        }
        // The seed in effect, generating one if never set. This is what makes
        // an evolved system replayable: print it, feed it back to `seed`.
        "random_seed" => Ok(IrValue::I64(rng_seed_value())),
        // ---- Hash ----
        "hash" => {
            let s = str_arg(&args[0]);
            let mut h: u64 = 5381;
            for b in s.bytes() {
                h = h.wrapping_mul(33).wrapping_add(b as u64);
            }
            Ok(IrValue::I64(h as i64))
        }
        // ---- Base64 ----
        "base64_encode" => {
            let s = str_arg(&args[0]);
            Ok(IrValue::Str(base64_encode(s.as_bytes())))
        }
        "base64_decode" => {
            let s = str_arg(&args[0]);
            Ok(IrValue::Str(base64_decode(&s)))
        }
        // ---- String extras ----
        "char_at" => {
            let s = str_arg(&args[0]);
            let idx = i64_arg(&args[1]) as usize;
            Ok(IrValue::Str(
                s.chars()
                    .nth(idx)
                    .map(|c| c.to_string())
                    .unwrap_or_default(),
            ))
        }
        "str_reverse" => {
            let s = str_arg(&args[0]);
            Ok(IrValue::Str(s.chars().rev().collect()))
        }

        // ====================================================================
        // Phase 105 builtins
        // ====================================================================

        // ---- Async/Concurrency extensions ----
        "chan_try_recv" => {
            if let IrValue::Chan(rc) = &args[0] {
                let mut q = rc.queue.lock().unwrap();
                match q.pop_front() {
                    Some(v) => {
                        rc.not_full.notify_one();
                        Ok(IrValue::OptionVal(Some(Box::new(v))))
                    }
                    None => Ok(IrValue::OptionVal(None)),
                }
            } else {
                Ok(IrValue::OptionVal(None))
            }
        }
        "chan_len" => {
            if let IrValue::Chan(rc) = &args[0] {
                Ok(IrValue::I64(rc.queue.lock().unwrap().len() as i64))
            } else {
                Ok(IrValue::I64(0))
            }
        }
        "select" => {
            // select(chan1, chan2, ...) → index of the first non-empty channel, or -1
            for (i, arg) in args.iter().enumerate() {
                if let IrValue::Chan(rc) = arg {
                    if !rc.queue.lock().unwrap().is_empty() {
                        return Ok(IrValue::I64(i as i64));
                    }
                }
            }
            Ok(IrValue::I64(-1))
        }
        "timeout" => {
            // timeout(ms) → always true in single-threaded interp (sleep then return)
            let ms = i64_arg(&args[0]);
            threads::pause(ms)?;
            Ok(IrValue::Bool(true))
        }
        "clock_us" => {
            static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
            let start = START.get_or_init(std::time::Instant::now);
            Ok(IrValue::I64(start.elapsed().as_micros() as i64))
        }
        "thread_count" => Ok(IrValue::I64(
            std::thread::available_parallelism()
                .map(|n| n.get() as i64)
                .unwrap_or(1),
        )),
        "recv_timeout" => {
            let ms = if args.len() > 1 { i64_arg(&args[1]) } else { 0 };
            if let IrValue::Chan(rc) = &args[0] {
                let start = std::time::Instant::now();
                loop {
                    {
                        let mut q = rc.queue.lock().unwrap();
                        if let Some(v) = q.pop_front() {
                            rc.not_full.notify_one();
                            return Ok(IrValue::OptionVal(Some(Box::new(v))));
                        }
                    }
                    if start.elapsed().as_millis() as i64 >= ms {
                        return Ok(IrValue::OptionVal(None));
                    }
                    threads::pause(5)?;
                }
            } else {
                Ok(IrValue::OptionVal(None))
            }
        }
        "task_group_join_timeout" => {
            if let IrValue::TaskGroup(tg) = &args[0] {
                let handles = {
                    let mut guard = tg.lock().unwrap();
                    std::mem::take(&mut guard.handles)
                };
                for h in handles {
                    let _ = h.join();
                }
                threads::go_on()?;
                Ok(IrValue::Bool(true))
            } else {
                Ok(IrValue::Bool(true))
            }
        }
        "weak_ref" => Ok(IrValue::WeakRef(match &args[0] {
            IrValue::List(list) => WeakTarget::List(Arc::downgrade(list)),
            IrValue::Map(map) => WeakTarget::Map(Arc::downgrade(map)),
            value => WeakTarget::Snapshot(Arc::new(value.clone())),
        })),
        "weak_upgrade" => {
            let value = match &args[0] {
                IrValue::WeakRef(target) => target.upgrade().map(Box::new),
                _ => None,
            };
            Ok(IrValue::OptionVal(value))
        }
        "weak_alive" => Ok(IrValue::Bool(matches!(
            &args[0],
            IrValue::WeakRef(target) if target.upgrade().is_some()
        ))),
        // Arc releases interpreter values as their last owner goes away.
        "gc_collect" | "gc_collect_call" => Ok(IrValue::Bool(true)),
        "gc_stats" | "gc_stats_map" => {
            let mut map = MapStore::new();
            map.insert("allocated".to_string(), IrValue::I64(0));
            map.insert("freed".to_string(), IrValue::I64(0));
            // Both spellings are kept: older programs used the long names,
            // while the native runtime reports the short ones.
            map.insert("cycles".to_string(), IrValue::I64(0));
            map.insert("cycles_collected".to_string(), IrValue::I64(0));
            map.insert("weak_invalidated".to_string(), IrValue::I64(0));
            map.insert("weak_refs_invalidated".to_string(), IrValue::I64(0));
            map.insert("raw_allocs".to_string(), IrValue::I64(0));
            map.insert("raw_frees".to_string(), IrValue::I64(0));
            map.insert("raw_bytes_live".to_string(), IrValue::I64(0));
            map.insert("raw_bytes_peak".to_string(), IrValue::I64(0));
            map.insert("pool_bytes_live".to_string(), IrValue::I64(0));
            map.insert("pool_bytes_peak".to_string(), IrValue::I64(0));
            map.insert("rc_live".to_string(), IrValue::I64(0));
            map.insert("tasks_live".to_string(), IrValue::I64(0));
            Ok(IrValue::Map(std::sync::Arc::new(std::sync::Mutex::new(
                map,
            ))))
        }

        // ---- Deque (double-ended queue, backed by VecDeque stored as List) ----
        "deque_new" => Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
            Vec::new(),
        )))),
        "deque_push_front" => {
            if let IrValue::List(rc) = &args[0] {
                transaction_record_list(rc);
                let mut v = rc.lock().unwrap();
                v.insert(0, args[1].clone());
            }
            Ok(args[0].clone())
        }
        "deque_push_back" => {
            if let IrValue::List(rc) = &args[0] {
                transaction_record_list(rc);
                rc.lock().unwrap().push(args[1].clone());
            }
            Ok(args[0].clone())
        }
        "deque_pop_front" => {
            if let IrValue::List(rc) = &args[0] {
                transaction_record_list(rc);
                let mut v = rc.lock().unwrap();
                if !v.is_empty() {
                    return Ok(v.remove(0));
                }
            }
            Ok(IrValue::Unit)
        }
        "deque_pop_back" => {
            if let IrValue::List(rc) = &args[0] {
                transaction_record_list(rc);
                let mut v = rc.lock().unwrap();
                if let Some(val) = v.pop() {
                    return Ok(val);
                }
            }
            Ok(IrValue::Unit)
        }
        "deque_len" => {
            if let IrValue::List(rc) = &args[0] {
                Ok(IrValue::I64(rc.lock().unwrap().len() as i64))
            } else {
                Ok(IrValue::I64(0))
            }
        }
        "deque_front" => {
            if let IrValue::List(rc) = &args[0] {
                let v = rc.lock().unwrap();
                if let Some(val) = v.first() {
                    return Ok(val.clone());
                }
            }
            Ok(IrValue::Unit)
        }
        "deque_back" => {
            if let IrValue::List(rc) = &args[0] {
                let v = rc.lock().unwrap();
                if let Some(val) = v.last() {
                    return Ok(val.clone());
                }
            }
            Ok(IrValue::Unit)
        }

        crate::pass::derive_ops::MAP_NOTE_KEY => {
            if let (IrValue::Map(map), IrValue::Str(text)) = (&args[0], &args[1]) {
                map.lock().unwrap().note_key(text, args[2].clone());
            }
            Ok(IrValue::I64(0))
        }
        crate::pass::derive_ops::MAP_KEY_VALUES => {
            let IrValue::Map(map) = &args[0] else {
                return Err(InterpError::TypeError {
                    detail: "map_keys: not a map".into(),
                });
            };
            let keys = map.lock().unwrap().key_values();
            Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                keys,
            ))))
        }

        // ---- Sorted collection helpers ----
        "sorted_keys" => {
            if let IrValue::Map(rc) = &args[0] {
                let m = rc.lock().unwrap();
                let mut keys: Vec<String> = m.keys().cloned().collect();
                keys.sort();
                let list: Vec<IrValue> = keys.into_iter().map(IrValue::Str).collect();
                Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                    list,
                ))))
            } else {
                Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                    Vec::new(),
                ))))
            }
        }

        // ---- BitSet (backed by list of i64 as bit-words) ----
        "bitset_new" => {
            // Create an empty bitset (list of i64 words, each holding 64 bits)
            Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                Vec::new(),
            ))))
        }
        "bitset_set" => {
            if let IrValue::List(rc) = &args[0] {
                transaction_record_list(rc);
                let bit = bitset_position(rc, &args[1])?;
                let word_idx = bit / 64;
                let bit_idx = bit % 64;
                let mut v = rc.lock().unwrap();
                while v.len() <= word_idx {
                    v.push(IrValue::I64(0));
                }
                if let IrValue::I64(w) = &v[word_idx] {
                    v[word_idx] = IrValue::I64(w | (1i64 << bit_idx));
                }
            }
            Ok(args[0].clone())
        }
        "bitset_get" => {
            if let IrValue::List(rc) = &args[0] {
                let bit = bitset_position(rc, &args[1])?;
                let word_idx = bit / 64;
                let bit_idx = bit % 64;
                let v = rc.lock().unwrap();
                if word_idx < v.len() {
                    if let IrValue::I64(w) = &v[word_idx] {
                        return Ok(IrValue::Bool((w >> bit_idx) & 1 == 1));
                    }
                }
            }
            Ok(IrValue::Bool(false))
        }
        "bitset_count" => {
            if let IrValue::List(rc) = &args[0] {
                let v = rc.lock().unwrap();
                let count: u32 = v
                    .iter()
                    .map(|x| match x {
                        IrValue::I64(w) => w.count_ones(),
                        _ => 0,
                    })
                    .sum();
                Ok(IrValue::I64(count as i64))
            } else {
                Ok(IrValue::I64(0))
            }
        }
        "bitset_clear" => {
            if let IrValue::List(rc) = &args[0] {
                transaction_record_list(rc);
                let bit = bitset_position(rc, &args[1])?;
                let word_idx = bit / 64;
                let bit_idx = bit % 64;
                let mut v = rc.lock().unwrap();
                if word_idx < v.len() {
                    if let IrValue::I64(w) = &v[word_idx] {
                        v[word_idx] = IrValue::I64(w & !(1i64 << bit_idx));
                    }
                }
            }
            Ok(args[0].clone())
        }

        // ---- FFI (dynamic library loading) ----
        "ffi_open" => {
            // ffi_open(path) -> handle (i64), 0 when it cannot be loaded, as natively (known-issues #41)
            let path = str_arg(&args[0]);
            security::check_ffi(&path)?;
            Ok(IrValue::I64(interp_open_dynamic_lib(&path)))
        }
        "ffi_call" => {
            // ffi_call(handle, func_name, arg1...) -> i64
            // Simplified: calls a function that takes no args and returns i64
            let _handle = i64_arg(&args[0]);
            let _func_name = str_arg(&args[1]);
            #[cfg(windows)]
            {
                use std::ffi::CString;
                let cs = CString::new(_func_name.as_bytes()).unwrap_or_default();
                let proc = unsafe { winapi_GetProcAddress(_handle as *mut u8, cs.as_ptr()) };
                if proc.is_null() {
                    let err = unsafe { winapi_GetLastError() };
                    eprintln!("[iris_interp] GetProcAddress(handle: {}, \"{}\") failed with error code: {}", _handle, _func_name, err);
                    return Ok(IrValue::I64(-1));
                }
                let f: extern "C" fn() -> i64 = unsafe { std::mem::transmute(proc) };
                Ok(IrValue::I64(f()))
            }
            #[cfg(unix)]
            {
                use std::ffi::CString;
                let cs = CString::new(_func_name.as_bytes()).unwrap_or_default();
                let sym = unsafe { library_symbol(_handle, &cs) };
                if sym.is_null() {
                    return Ok(IrValue::I64(-1));
                }
                let f: extern "C" fn() -> i64 = unsafe { std::mem::transmute(sym) };
                Ok(IrValue::I64(f()))
            }
            #[cfg(not(any(windows, unix)))]
            {
                Ok(IrValue::I64(-1))
            }
        }
        "ffi_close" => {
            let _handle = i64_arg(&args[0]);
            #[cfg(windows)]
            {
                let r = unsafe { winapi_FreeLibrary(_handle as *mut u8) };
                Ok(IrValue::Bool(r != 0))
            }
            #[cfg(unix)]
            {
                // `dlclose` of no library may crash.
                Ok(IrValue::Bool(
                    _handle != 0 && unsafe { libc_dlclose(_handle as *mut u8) } == 0,
                ))
            }
            #[cfg(not(any(windows, unix)))]
            {
                Ok(IrValue::Bool(false))
            }
        }

        // ---- Expanded FFI: C with typed arguments ----
        // FFI out-parameter cells.
        //
        // Implemented for real rather than stubbed: the interpreter and the
        // native backend must agree, and a stub here would make every
        // sensor-reading policy silently return zeros under `--emit eval` —
        // which is the default path. The cell is a genuine heap allocation
        // whose address is handed to foreign code, so ownership is the
        // caller's, exactly as in the C runtime.
        "ffi_out_new" => {
            let n = i64_arg(&args[0]);
            if n <= 0 {
                return Ok(IrValue::I64(0));
            }
            let mut buf: Vec<u8> = Vec::new();
            if buf.try_reserve_exact(n as usize).is_err() {
                return Ok(IrValue::I64(0));
            }
            buf.resize(n as usize, 0);
            let mut buf = buf.into_boxed_slice();
            let addr = buf.as_mut_ptr() as i64;
            std::mem::forget(buf);
            ffi_out_cells().insert(addr, n as usize);
            Ok(IrValue::I64(addr))
        }
        "ffi_out_free" => {
            let addr = i64_arg(&args[0]);
            if let Some(len) = ffi_out_cells().remove(&addr) {
                unsafe {
                    let _ = Box::from_raw(std::ptr::slice_from_raw_parts_mut(addr as *mut u8, len));
                }
            }
            Ok(IrValue::I64(0))
        }
        "ffi_out_len" => {
            let addr = i64_arg(&args[0]);
            let len = ffi_out_cells().get(&addr).copied().unwrap_or(0);
            Ok(IrValue::I64(len as i64))
        }
        "ffi_out_get_f64"
        | "ffi_out_get_i64"
        | "ffi_out_get_i32_i64"
        | "ffi_out_get_f32"
        | "ffi_out_get_u8"
        | "ffi_out_get_str"
        | "ffi_out_get_str_range" => {
            let addr = i64_arg(&args[0]);
            let len_opt = ffi_out_cells().get(&addr).copied();
            let Some(len) = len_opt else {
                return Ok(match name {
                    "ffi_out_get_f64" | "ffi_out_get_f32" => IrValue::F64(0.0),
                    "ffi_out_get_str" | "ffi_out_get_str_range" => IrValue::Str(String::new()),
                    _ => IrValue::I64(0),
                });
            };
            let idx = if args.len() > 1 { i64_arg(&args[1]) } else { 0 };
            match name {
                "ffi_out_get_str" => {
                    let bytes = unsafe { std::slice::from_raw_parts(addr as *const u8, len) };
                    let end = bytes.iter().position(|b| *b == 0).unwrap_or(len);
                    Ok(IrValue::Str(
                        String::from_utf8_lossy(&bytes[..end]).into_owned(),
                    ))
                }
                "ffi_out_get_str_range" => {
                    let req_len = if args.len() > 2 { i64_arg(&args[2]) } else { 0 };
                    if idx < 0 || req_len <= 0 || (idx as usize) >= len {
                        return Ok(IrValue::Str(String::new()));
                    }
                    let start = idx as usize;
                    let max_n = (req_len as usize).min(len - start);
                    let bytes = unsafe {
                        std::slice::from_raw_parts((addr as *const u8).add(start), max_n)
                    };
                    let end = bytes.iter().position(|b| *b == 0).unwrap_or(max_n);
                    Ok(IrValue::Str(
                        String::from_utf8_lossy(&bytes[..end]).into_owned(),
                    ))
                }
                "ffi_out_get_u8" => {
                    if idx < 0 || (idx as usize) >= len {
                        return Ok(IrValue::I64(0));
                    }
                    let v = unsafe { *((addr as *const u8).add(idx as usize)) };
                    Ok(IrValue::I64(v as i64))
                }
                "ffi_out_get_i32_i64" => {
                    let Some(off) = usize::try_from(idx).ok().and_then(|i| i.checked_mul(4)) else {
                        return Ok(IrValue::I64(0));
                    };
                    if off.checked_add(4).is_none_or(|end| end > len) {
                        return Ok(IrValue::I64(0));
                    }
                    let v = unsafe {
                        std::ptr::read_unaligned((addr as *const u8).add(off) as *const i32)
                    };
                    Ok(IrValue::I64(v as i64))
                }
                "ffi_out_get_f32" => {
                    let Some(off) = usize::try_from(idx).ok().and_then(|i| i.checked_mul(4)) else {
                        return Ok(IrValue::F64(0.0));
                    };
                    if off.checked_add(4).is_none_or(|end| end > len) {
                        return Ok(IrValue::F64(0.0));
                    }
                    let v = unsafe {
                        std::ptr::read_unaligned((addr as *const u8).add(off) as *const f32)
                    };
                    Ok(IrValue::F64(v as f64))
                }
                "ffi_out_get_f64" => {
                    let Some(off) = usize::try_from(idx).ok().and_then(|i| i.checked_mul(8)) else {
                        return Ok(IrValue::F64(0.0));
                    };
                    if off.checked_add(8).is_none_or(|end| end > len) {
                        return Ok(IrValue::F64(0.0));
                    }
                    let v = unsafe {
                        std::ptr::read_unaligned((addr as *const u8).add(off) as *const f64)
                    };
                    Ok(IrValue::F64(v))
                }
                _ => {
                    let Some(off) = usize::try_from(idx).ok().and_then(|i| i.checked_mul(8)) else {
                        return Ok(IrValue::I64(0));
                    };
                    if off.checked_add(8).is_none_or(|end| end > len) {
                        return Ok(IrValue::I64(0));
                    }
                    let v = unsafe {
                        std::ptr::read_unaligned((addr as *const u8).add(off) as *const i64)
                    };
                    Ok(IrValue::I64(v))
                }
            }
        }
        "ffi_out_set_f64" | "ffi_out_set_i64" | "ffi_out_set_i32" | "ffi_out_set_f32"
        | "ffi_out_set_u8" => {
            let addr = i64_arg(&args[0]);
            let idx = i64_arg(&args[1]);
            let Some(len) = ffi_out_cells().get(&addr).copied() else {
                return Ok(IrValue::I64(0));
            };
            let Ok(ui) = usize::try_from(idx) else {
                return Ok(IrValue::I64(0));
            };
            match name {
                "ffi_out_set_u8" => {
                    if ui >= len {
                        return Ok(IrValue::I64(0));
                    }
                    let v = (i64_arg(&args[2]) & 0xFF) as u8;
                    unsafe { *((addr as *mut u8).add(ui)) = v };
                }
                "ffi_out_set_i32" => {
                    let Some(off) = ui.checked_mul(4) else {
                        return Ok(IrValue::I64(0));
                    };
                    if off.checked_add(4).is_none_or(|end| end > len) {
                        return Ok(IrValue::I64(0));
                    }
                    let v = i64_arg(&args[2]) as i32;
                    unsafe {
                        std::ptr::write_unaligned((addr as *mut u8).add(off) as *mut i32, v);
                    }
                }
                "ffi_out_set_f32" => {
                    let Some(off) = ui.checked_mul(4) else {
                        return Ok(IrValue::I64(0));
                    };
                    if off.checked_add(4).is_none_or(|end| end > len) {
                        return Ok(IrValue::I64(0));
                    }
                    let v = f64_arg(&args[2]) as f32;
                    unsafe {
                        std::ptr::write_unaligned((addr as *mut u8).add(off) as *mut f32, v);
                    }
                }
                "ffi_out_set_f64" => {
                    let Some(off) = ui.checked_mul(8) else {
                        return Ok(IrValue::I64(0));
                    };
                    if off.checked_add(8).is_none_or(|end| end > len) {
                        return Ok(IrValue::I64(0));
                    }
                    let v = f64_arg(&args[2]);
                    unsafe {
                        std::ptr::write_unaligned((addr as *mut u8).add(off) as *mut f64, v);
                    }
                }
                _ => {
                    let Some(off) = ui.checked_mul(8) else {
                        return Ok(IrValue::I64(0));
                    };
                    if off.checked_add(8).is_none_or(|end| end > len) {
                        return Ok(IrValue::I64(0));
                    }
                    let v = i64_arg(&args[2]);
                    unsafe {
                        std::ptr::write_unaligned((addr as *mut u8).add(off) as *mut i64, v);
                    }
                }
            }
            Ok(IrValue::I64(0))
        }
        "ffi_out_write_bytes" => {
            let addr = i64_arg(&args[0]);
            let offset = i64_arg(&args[1]);
            let s = str_arg(&args[2]);
            let Some(len) = ffi_out_cells().get(&addr).copied() else {
                return Ok(IrValue::I64(0));
            };
            let Ok(off) = usize::try_from(offset) else {
                return Ok(IrValue::I64(0));
            };
            if off >= len {
                return Ok(IrValue::I64(0));
            }
            let src = s.as_bytes();
            let n = src.len().min(len - off);
            if n > 0 {
                unsafe {
                    std::ptr::copy_nonoverlapping(src.as_ptr(), (addr as *mut u8).add(off), n);
                }
            }
            Ok(IrValue::I64(n as i64))
        }

        "ffi_has" => Ok(IrValue::Bool(
            !library_function(i64_arg(&args[0]), &str_arg(&args[1])).is_null(),
        )),
        "ffi_call_cell" => {
            let f = library_function(i64_arg(&args[0]), &str_arg(&args[1]));
            if f.is_null() {
                return Ok(IrValue::I64(1));
            }
            let cell = i64_arg(&args[2]);
            let count = usize::try_from(i64_arg(&args[3])).unwrap_or(usize::MAX);
            let len = ffi_out_cells().get(&cell).copied().unwrap_or(0);
            if count > foreign::MOST_ARGS || len < 8 * count.max(1) {
                return Ok(IrValue::I64(2));
            }
            let mut slots = [0i64; foreign::MOST_ARGS];
            // SAFETY: the cell has at least `count` slots of eight bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    cell as *const u8,
                    slots.as_mut_ptr().cast::<u8>(),
                    8 * count,
                );
            }
            let given = &slots[..count];
            // SAFETY: `f` is a function of the library; the caller says how to call it.
            let result =
                unsafe { foreign::call_mixed(f, given, i64_arg(&args[4]), i64_arg(&args[5])) };
            let Some(result) = result else {
                return Ok(IrValue::I64(2));
            };
            // The function may have freed the cell.
            if ffi_out_cells().get(&cell).is_some_and(|len| *len >= 8) {
                // SAFETY: the cell is live and has a first slot.
                unsafe { std::ptr::write_unaligned(cell as *mut i64, result) };
            }
            Ok(IrValue::I64(0))
        }

        "ffi_call_i64" | "ffi_call_f64" | "ffi_call_str" | "ffi_call_void" | "ffi_call_args" => {
            // ffi_call_i64(handle, func_name, arg1, arg2, ...) -> i64/f64/str
            // Up to `foreign::MOST_ARGS` arguments; larger calls are rejected
            // rather than invoked through a mismatched ABI.
            let _handle = i64_arg(&args[0]);
            let _func_name = str_arg(&args[1]);
            // Marshal each argument the way the callee expects to receive it.
            //
            // `i64_arg` returns 0 for a `Str`, so every string argument arrived
            // as a null pointer: `iris_rcl_node_create(ctx, "probe", "")` was
            // called with two nulls and returned 0. Zero-argument calls worked,
            // which is why the failure looked like "the interpreter cannot do
            // FFI" rather than "the interpreter cannot pass strings".
            //
            // This is the interpreter-side mirror of known-issues #33, where
            // native codegen passed FFI arguments flat instead of as an array.
            // Both backends now marshal identically: strings become pointers,
            // doubles are passed by bit pattern.
            let mut keepalive: Vec<std::ffi::CString> = Vec::new();
            let extra_args: Vec<i64> = args[2..]
                .iter()
                .map(|a| match a {
                    IrValue::Str(sv) => {
                        let cs = std::ffi::CString::new(sv.as_str()).unwrap_or_default();
                        let ptr = cs.as_ptr() as i64;
                        // Held until after the call: the callee borrows this
                        // buffer, and dropping it here would hand over a
                        // dangling pointer.
                        keepalive.push(cs);
                        ptr
                    }
                    IrValue::F64(f) => f.to_bits() as i64,
                    IrValue::F32(f) => i64::from(f.to_bits()),
                    other => i64_arg(other),
                })
                .collect();
            // C takes a `double` or `float` from another kind of register.
            let reals = args[2..]
                .iter()
                .take(12)
                .enumerate()
                .filter(|(_, a)| matches!(a, IrValue::F64(_) | IrValue::F32(_)))
                .fold(0i64, |bits, (i, _)| bits | 1 << i);
            if reals != 0 {
                let f = library_function(_handle, &_func_name);
                let gives = match name {
                    "ffi_call_f64" => foreign::F64,
                    "ffi_call_void" => foreign::NOTHING,
                    _ => foreign::I64,
                };
                let got = if f.is_null() {
                    None
                } else {
                    // SAFETY: `f` is a function of the library, and the types of
                    // the arguments say how it takes them.
                    unsafe { foreign::call_mixed(f, &extra_args, reals, gives) }
                };
                return Ok(match name {
                    "ffi_call_f64" => IrValue::F64(f64::from_bits(got.unwrap_or(0) as u64)),
                    "ffi_call_void" => IrValue::I64(0),
                    "ffi_call_str" => {
                        let text = got.unwrap_or(0) as *const std::os::raw::c_char;
                        IrValue::Str(if text.is_null() {
                            String::new()
                        } else {
                            // SAFETY: the function returns a text that ends with NUL.
                            unsafe { std::ffi::CStr::from_ptr(text) }
                                .to_string_lossy()
                                .into_owned()
                        })
                    }
                    _ => IrValue::I64(got.unwrap_or(-1)),
                });
            }

            let result_raw: i64;
            #[cfg(windows)]
            {
                use std::ffi::CString;
                let cs = CString::new(_func_name.as_bytes()).unwrap_or_default();
                let proc = unsafe { winapi_GetProcAddress(_handle as *mut u8, cs.as_ptr()) };
                if proc.is_null() {
                    let err = unsafe { winapi_GetLastError() };
                    eprintln!("[iris_interp] GetProcAddress(handle: {}, \"{}\") failed in expanded FFI with error code: {}", _handle, _func_name, err);
                    return match name {
                        "ffi_call_str" => Ok(IrValue::Str(String::new())),
                        "ffi_call_f64" => Ok(IrValue::F64(0.0)),
                        _ => Ok(IrValue::I64(-1)),
                    };
                }
                if name == "ffi_call_f64" {
                    // Read the value from the register it is actually in.
                    return Ok(IrValue::F64(unsafe {
                        foreign::call::<f64>(proc, &extra_args).unwrap_or(0.0)
                    }));
                }
                result_raw = unsafe { foreign::call::<i64>(proc, &extra_args).unwrap_or(-1) };
            }
            #[cfg(unix)]
            {
                use std::ffi::CString;
                let cs = CString::new(_func_name.as_bytes()).unwrap_or_default();
                let sym = unsafe { library_symbol(_handle, &cs) };
                if sym.is_null() {
                    return match name {
                        "ffi_call_str" => Ok(IrValue::Str(String::new())),
                        "ffi_call_f64" => Ok(IrValue::F64(0.0)),
                        _ => Ok(IrValue::I64(-1)),
                    };
                }
                if name == "ffi_call_f64" {
                    return Ok(IrValue::F64(unsafe {
                        foreign::call::<f64>(sym, &extra_args).unwrap_or(0.0)
                    }));
                }
                result_raw = unsafe { foreign::call::<i64>(sym, &extra_args).unwrap_or(-1) };
            }
            #[cfg(not(any(windows, unix)))]
            {
                result_raw = -1;
            }

            match name {
                "ffi_call_f64" => Ok(IrValue::F64(f64::from_bits(result_raw as u64))),
                "ffi_call_str" => {
                    // Interpret return as a *const c_char pointer
                    if result_raw == 0 {
                        Ok(IrValue::Str(String::new()))
                    } else {
                        let cstr = unsafe {
                            std::ffi::CStr::from_ptr(result_raw as *const std::os::raw::c_char)
                        };
                        Ok(IrValue::Str(cstr.to_string_lossy().to_string()))
                    }
                }
                "ffi_call_void" => Ok(IrValue::I64(0)),
                _ => Ok(IrValue::I64(result_raw)),
            }
        }

        // ---- Python FFI ----
        "python_eval" => {
            check_python()?;
            Ok(IrValue::Str(process::python_eval(&str_arg(&args[0]))))
        }
        "python_exec" => {
            check_python()?;
            Ok(IrValue::I64(process::python_exec(&str_arg(&args[0]))))
        }
        "python_call" => {
            check_python()?;
            Ok(IrValue::Str(process::python_call(
                &str_arg(&args[0]),
                &str_arg(&args[1]),
                &str_arg(&args[2]),
            )))
        }
        "python_version" => {
            check_python()?;
            Ok(IrValue::Str(process::python_version()))
        }

        // ---- Rust FFI (cdylib — same mechanism as C FFI via dlopen) ----
        "rust_lib_open" => {
            // Alias for ffi_open — open a Rust cdylib (.dll / .so / .dylib)
            let path = str_arg(&args[0]);
            security::check_ffi(&path)?;
            Ok(IrValue::I64(interp_open_dynamic_lib(&path)))
        }
        // The same calls under names for libraries written in Rust.
        "rust_call_i64" => interp_builtin("ffi_call_i64", args),
        "rust_call_f64" => interp_builtin("ffi_call_f64", args),
        "rust_call_void" => interp_builtin("ffi_call_void", args),

        // ---- OS / System ----
        "env_get" => {
            let key = str_arg(&args[0]);
            Ok(IrValue::Str(std::env::var(&key).unwrap_or_default()))
        }
        "env_set" => {
            let key = str_arg(&args[0]);
            let val = str_arg(&args[1]);
            security::check_process(&format!("env_set:{key}"))?;
            let possible = !key.is_empty() && !key.contains(['=', '\0']) && !val.contains('\0');
            if possible {
                unsafe {
                    std::env::set_var(&key, &val);
                }
            }
            Ok(IrValue::Bool(possible))
        }
        "exit_code" => {
            let code = i64_arg(&args[0]);
            security::check_process("exit")?;
            exit_program(code as i32);
        }
        "exec_cmd" => {
            let cmd = str_arg(&args[0]);
            security::check_process(&cmd)?;
            Ok(IrValue::Str(process::shell(&cmd)))
        }
        "pid" => Ok(IrValue::I64(std::process::id() as i64)),

        // ---- Crypto / UUID ----
        "uuid" => {
            // A random (version 4) UUID, RFC 9562: 122 random bits, the
            // version and the variant.
            use rand::RngCore;
            let mut b = [0u8; 16];
            rand::rngs::OsRng.fill_bytes(&mut b);
            b[6] = (b[6] & 0x0F) | 0x40;
            b[8] = (b[8] & 0x3F) | 0x80;
            let hex = encode_hex_bytes(&b);
            Ok(IrValue::Str(format!(
                "{}-{}-{}-{}-{}",
                &hex[..8],
                &hex[8..12],
                &hex[12..16],
                &hex[16..20],
                &hex[20..]
            )))
        }
        "sha256" => {
            // Minimal SHA-256 implementation
            let input = str_arg(&args[0]);
            Ok(IrValue::Str(sha256_hash(input.as_bytes())))
        }
        "hex_encode" => {
            let s = str_arg(&args[0]);
            Ok(IrValue::Str(
                s.bytes().map(|b| format!("{:02x}", b)).collect(),
            ))
        }
        "hex_decode" => {
            let s = str_arg(&args[0]);
            let bytes = decode_hex_bytes(&s).unwrap_or_default();
            Ok(IrValue::Str(String::from_utf8_lossy(&bytes).to_string()))
        }
        "hmac_sha256" => {
            let key = str_arg(&args[0]);
            let data = str_arg(&args[1]);
            let mac = hmac_sha256_bytes(key.as_bytes(), data.as_bytes());
            Ok(IrValue::Str(encode_hex_bytes(&mac)))
        }
        "hmac_sha256_verify" => {
            let key = str_arg(&args[0]);
            let data = str_arg(&args[1]);
            let sig_hex = str_arg(&args[2]);
            let ok = decode_hex_bytes(&sig_hex)
                .filter(|b| b.len() == 32)
                .map(|got| {
                    let expected = hmac_sha256_bytes(key.as_bytes(), data.as_bytes());
                    let mut diff = 0u8;
                    for (a, b) in got.iter().zip(expected.iter()) {
                        diff |= a ^ b;
                    }
                    diff == 0
                })
                .unwrap_or(false);
            Ok(IrValue::Bool(ok))
        }
        "hkdf_sha256" => {
            let ikm = str_arg(&args[0]);
            let salt = str_arg(&args[1]);
            let info = str_arg(&args[2]);
            let out_len = i64_arg(&args[3]);
            if out_len <= 0 || out_len > 255 * 32 {
                return Ok(IrValue::Str(String::new()));
            }
            let salt_bytes: Vec<u8> = if salt.is_empty() {
                vec![0u8; 32]
            } else {
                salt.into_bytes()
            };
            let prk = hmac_sha256_bytes(&salt_bytes, ikm.as_bytes());
            let mut okm = Vec::with_capacity(out_len as usize);
            let mut prev: Vec<u8> = Vec::new();
            let mut counter = 1u8;
            while okm.len() < out_len as usize {
                let mut block_in = Vec::with_capacity(prev.len() + info.len() + 1);
                block_in.extend_from_slice(&prev);
                block_in.extend_from_slice(info.as_bytes());
                block_in.push(counter);
                counter = counter.wrapping_add(1);
                let t = hmac_sha256_bytes(&prk, &block_in);
                let take = (out_len as usize - okm.len()).min(32);
                okm.extend_from_slice(&t[..take]);
                prev = t.to_vec();
            }
            Ok(IrValue::Str(encode_hex_bytes(&okm)))
        }
        "chacha20_poly1305_seal" => {
            use chacha20poly1305::{AeadInPlace, ChaCha20Poly1305, KeyInit, Nonce};
            let key_hex = str_arg(&args[0]);
            let nonce_hex = str_arg(&args[1]);
            let aad = str_arg(&args[2]);
            let plaintext = str_arg(&args[3]);
            let (Some(kb), Some(nb)) = (decode_hex_bytes(&key_hex), decode_hex_bytes(&nonce_hex))
            else {
                return Ok(IrValue::Str(String::new()));
            };
            if kb.len() != 32 || nb.len() != 12 {
                return Ok(IrValue::Str(String::new()));
            }
            let cipher = ChaCha20Poly1305::new_from_slice(&kb).expect("32-byte key");
            let nonce = Nonce::from_slice(&nb);
            let mut buf = plaintext.into_bytes();
            match cipher.encrypt_in_place_detached(nonce, aad.as_bytes(), &mut buf) {
                Ok(tag) => {
                    buf.extend_from_slice(tag.as_slice());
                    Ok(IrValue::Str(encode_hex_bytes(&buf)))
                }
                Err(_) => Ok(IrValue::Str(String::new())),
            }
        }
        "chacha20_poly1305_open" => {
            use chacha20poly1305::{AeadInPlace, ChaCha20Poly1305, KeyInit, Nonce, Tag};
            let key_hex = str_arg(&args[0]);
            let nonce_hex = str_arg(&args[1]);
            let aad = str_arg(&args[2]);
            let ct_hex = str_arg(&args[3]);
            let (Some(kb), Some(nb)) = (decode_hex_bytes(&key_hex), decode_hex_bytes(&nonce_hex))
            else {
                return Ok(IrValue::Str("err:invalid key or nonce hex".to_owned()));
            };
            if kb.len() != 32 || nb.len() != 12 {
                return Ok(IrValue::Str("err:invalid key or nonce hex".to_owned()));
            }
            let Some(mut raw) = decode_hex_bytes(&ct_hex) else {
                return Ok(IrValue::Str("err:invalid ciphertext hex".to_owned()));
            };
            if raw.len() < 16 {
                return Ok(IrValue::Str(
                    "err:ciphertext shorter than 16-byte tag".to_owned(),
                ));
            }
            let ct_len = raw.len() - 16;
            let tag = Tag::clone_from_slice(&raw[ct_len..]);
            raw.truncate(ct_len);
            let cipher = ChaCha20Poly1305::new_from_slice(&kb).expect("32-byte key");
            let nonce = Nonce::from_slice(&nb);
            match cipher.decrypt_in_place_detached(nonce, aad.as_bytes(), &mut raw, &tag) {
                Ok(()) => Ok(IrValue::Str(format!(
                    "ok:{}",
                    String::from_utf8_lossy(&raw)
                ))),
                Err(_) => Ok(IrValue::Str(
                    "err:authentication tag verification failed".to_owned(),
                )),
            }
        }
        "ed25519_keypair" => {
            use ed25519_dalek::SigningKey;
            use rand::RngCore;
            let mut seed = [0u8; 32];
            rand::rngs::OsRng.fill_bytes(&mut seed);
            let sk = SigningKey::from_bytes(&seed);
            let vk = sk.verifying_key();
            Ok(IrValue::Str(format!(
                "{}:{}",
                encode_hex_bytes(vk.as_bytes()),
                encode_hex_bytes(&seed)
            )))
        }
        "ed25519_sign" => {
            use ed25519_dalek::{Signer, SigningKey};
            let seed_hex = str_arg(&args[0]);
            let msg = str_arg(&args[1]);
            let Some(seed_bytes) = decode_hex_bytes(&seed_hex).filter(|b| b.len() == 32) else {
                return Ok(IrValue::Str(String::new()));
            };
            let arr: [u8; 32] = seed_bytes.try_into().unwrap();
            let sk = SigningKey::from_bytes(&arr);
            let sig = sk.sign(msg.as_bytes());
            Ok(IrValue::Str(encode_hex_bytes(&sig.to_bytes())))
        }
        "ed25519_verify" => {
            use ed25519_dalek::{Signature, VerifyingKey};
            let pub_hex = str_arg(&args[0]);
            let msg = str_arg(&args[1]);
            let sig_hex = str_arg(&args[2]);
            let ok = (|| -> Option<bool> {
                let pb: [u8; 32] = decode_hex_bytes(&pub_hex)?.try_into().ok()?;
                let sb: [u8; 64] = decode_hex_bytes(&sig_hex)?.try_into().ok()?;
                let vk = VerifyingKey::from_bytes(&pb).ok()?;
                let sig = Signature::from_bytes(&sb);
                Some(vk.verify_strict(msg.as_bytes(), &sig).is_ok())
            })()
            .unwrap_or(false);
            Ok(IrValue::Bool(ok))
        }
        "csprng_hex" => {
            use rand::RngCore;
            let num_bytes = i64_arg(&args[0]);
            if !(0..=1 << 30).contains(&num_bytes) {
                return Err(InterpError::Panic {
                    msg: "the number of random bytes must be from 0 to 1073741824".into(),
                });
            }
            let mut buf = vec![0u8; num_bytes as usize];
            rand::rngs::OsRng.fill_bytes(&mut buf);
            Ok(IrValue::Str(encode_hex_bytes(&buf)))
        }

        // ---- String extras (Phase 105) ----
        "fmt_fixed" => {
            let IrValue::F64(x) = args[0] else {
                return Err(InterpError::TypeError {
                    detail: format!("a format with decimals takes an f64, not {:?}", args[0]),
                });
            };
            let digits = i64_arg(&args[1]).clamp(0, 300) as usize;
            Ok(IrValue::Str(if x.is_nan() {
                "nan".to_owned()
            } else {
                format!("{x:.digits$}")
            }))
        }
        "fmt_pad" => {
            let s = str_arg(&args[0]);
            let width = i64_arg(&args[1]).max(0) as usize;
            Ok(IrValue::Str(match i64_arg(&args[2]) {
                0 => format!("{s:<width$}"),
                1 => format!("{s:^width$}"),
                2 => format!("{s:>width$}"),
                _ => {
                    // Zeros go after the sign.
                    let (sign, digits) = match s.strip_prefix('-') {
                        Some(rest) => ("-", rest),
                        None => ("", s.as_str()),
                    };
                    let fill = width.saturating_sub(s.chars().count());
                    format!("{sign}{}{digits}", "0".repeat(fill))
                }
            }))
        }
        "str_pad_left" => {
            let s = str_arg(&args[0]);
            let width = i64_arg(&args[1]) as usize;
            let pad = str_arg(&args[2]);
            let pad_char = pad.chars().next().unwrap_or(' ');
            let cur_len = s.chars().count();
            if cur_len >= width {
                Ok(IrValue::Str(s))
            } else {
                let padding: String = std::iter::repeat_n(pad_char, width - cur_len).collect();
                Ok(IrValue::Str(format!("{}{}", padding, s)))
            }
        }
        "str_pad_right" => {
            let s = str_arg(&args[0]);
            let width = i64_arg(&args[1]) as usize;
            let pad = str_arg(&args[2]);
            let pad_char = pad.chars().next().unwrap_or(' ');
            let cur_len = s.chars().count();
            if cur_len >= width {
                Ok(IrValue::Str(s))
            } else {
                let padding: String = std::iter::repeat_n(pad_char, width - cur_len).collect();
                Ok(IrValue::Str(format!("{}{}", s, padding)))
            }
        }
        "str_chars" => {
            let s = str_arg(&args[0]);
            let chars: Vec<IrValue> = s.chars().map(|c| IrValue::Str(c.to_string())).collect();
            Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                chars,
            ))))
        }
        "file_read_bytes" => {
            let path = str_arg(&args[0]);
            security::check_fs_read(&path)?;
            let bytes: Vec<IrValue> = std::fs::read(&path)
                .unwrap_or_default()
                .into_iter()
                .map(|b| IrValue::I64(b as i64))
                .collect();
            Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                bytes,
            ))))
        }
        "input_bytes" => {
            use std::io::Read;
            let mut all = Vec::new();
            let _ = std::io::stdin().lock().read_to_end(&mut all);
            Ok(byte_list(&all))
        }
        "eprint_line" => {
            eprintln!("{}", str_arg(&args[0]));
            Ok(IrValue::I64(0))
        }
        "output_bytes" => {
            let written = emit_bytes(&bytes_arg(&args[0])?);
            Ok(IrValue::I64(i64::from(written)))
        }
        "text_bytes" => Ok(byte_list(str_arg(&args[0]).as_bytes())),
        "bytes_text" => {
            let text = String::from_utf8(bytes_arg(&args[0])?)
                .ok()
                .filter(|text| !text.contains('\0'));
            Ok(IrValue::OptionVal(
                text.map(|text| Box::new(IrValue::Str(text))),
            ))
        }
        "str_bytes" => {
            let s = str_arg(&args[0]);
            let bytes: Vec<IrValue> = s.bytes().map(|b| IrValue::I64(b as i64)).collect();
            Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                bytes,
            ))))
        }
        "str_count" => {
            let s = str_arg(&args[0]);
            let sub = str_arg(&args[1]);
            // An empty pattern matches nothing, as natively (#167); Rust's
            // `matches` finds it between every character.
            let n = if sub.is_empty() {
                0
            } else {
                s.matches(&sub).count()
            };
            Ok(IrValue::I64(n as i64))
        }

        // ---- Math constants and predicates ----
        "math_pi" => Ok(IrValue::F64(std::f64::consts::PI)),
        "math_e" => Ok(IrValue::F64(std::f64::consts::E)),
        "math_inf" => Ok(IrValue::F64(f64::INFINITY)),
        "is_nan" => match &args[0] {
            IrValue::F64(f) => Ok(IrValue::Bool(f.is_nan())),
            IrValue::F32(f) => Ok(IrValue::Bool(f.is_nan())),
            _ => Ok(IrValue::Bool(false)),
        },
        "is_inf" => match &args[0] {
            IrValue::F64(f) => Ok(IrValue::Bool(f.is_infinite())),
            IrValue::F32(f) => Ok(IrValue::Bool(f.is_infinite())),
            _ => Ok(IrValue::Bool(false)),
        },

        // ---- Functional list operations ----
        // list_map, list_filter, list_reduce are handled directly in the
        // Interpreter::run() method (before this function is called) so they
        // can invoke closures. If we reach here, it's a programming error.
        "list_map" | "list_filter" | "list_reduce" => Err(InterpError::Unsupported {
            detail: format!(
                "{}: should have been handled at the Interpreter level",
                name
            ),
        }),
        "list_any" => {
            // list_any(list) → true if any element is truthy
            if let IrValue::List(rc) = &args[0] {
                let v = rc.lock().unwrap();
                Ok(IrValue::Bool(v.iter().any(|x| match x {
                    IrValue::Bool(b) => *b,
                    IrValue::I64(n) => *n != 0,
                    IrValue::Str(s) => !s.is_empty(),
                    _ => true,
                })))
            } else {
                Ok(IrValue::Bool(false))
            }
        }
        "list_all" => {
            // list_all(list) → true if all elements are truthy
            if let IrValue::List(rc) = &args[0] {
                let v = rc.lock().unwrap();
                Ok(IrValue::Bool(v.iter().all(|x| match x {
                    IrValue::Bool(b) => *b,
                    IrValue::I64(n) => *n != 0,
                    IrValue::Str(s) => !s.is_empty(),
                    _ => true,
                })))
            } else {
                Ok(IrValue::Bool(true))
            }
        }
        "list_zip" => {
            // list_zip(list1, list2) → list of tuples
            if let (IrValue::List(a), IrValue::List(b)) = (&args[0], &args[1]) {
                let va = a.lock().unwrap();
                let vb = b.lock().unwrap();
                let zipped: Vec<IrValue> = va
                    .iter()
                    .zip(vb.iter())
                    .map(|(x, y)| IrValue::Tuple(vec![x.clone(), y.clone()]))
                    .collect();
                Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                    zipped,
                ))))
            } else {
                Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                    Vec::new(),
                ))))
            }
        }
        "list_enumerate" => {
            // list_enumerate(list) → list of (index, value) tuples
            if let IrValue::List(rc) = &args[0] {
                let v = rc.lock().unwrap();
                let enumerated: Vec<IrValue> = v
                    .iter()
                    .enumerate()
                    .map(|(i, val)| IrValue::Tuple(vec![IrValue::I64(i as i64), val.clone()]))
                    .collect();
                Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                    enumerated,
                ))))
            } else {
                Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                    Vec::new(),
                ))))
            }
        }
        "list_flatten" => {
            // list_flatten(list<list<T>>) → list<T>
            if let IrValue::List(rc) = &args[0] {
                let v = rc.lock().unwrap();
                let mut flat = Vec::new();
                for item in v.iter() {
                    if let IrValue::List(inner) = item {
                        flat.extend(inner.lock().unwrap().iter().cloned());
                    } else {
                        flat.push(item.clone());
                    }
                }
                Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                    flat,
                ))))
            } else {
                Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                    Vec::new(),
                ))))
            }
        }
        "list_unique" => {
            // list_unique(list) → list with duplicates removed
            if let IrValue::List(rc) = &args[0] {
                let v = rc.lock().unwrap();
                let mut unique = Vec::new();
                for item in v.iter() {
                    if !unique.iter().any(|x| irvalue_eq(x, item)) {
                        unique.push(item.clone());
                    }
                }
                Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                    unique,
                ))))
            } else {
                Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                    Vec::new(),
                ))))
            }
        }
        "list_reverse" => {
            if let IrValue::List(rc) = &args[0] {
                let v = rc.lock().unwrap();
                let reversed: Vec<IrValue> = v.iter().rev().cloned().collect();
                Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                    reversed,
                ))))
            } else {
                Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                    Vec::new(),
                ))))
            }
        }
        "list_sorted" => {
            // list_sorted(list) → sorted copy (works for i64, f64, str)
            if let IrValue::List(rc) = &args[0] {
                let v = rc.lock().unwrap();
                let mut sorted: Vec<IrValue> = v.clone();
                sorted.sort_by(irvalue_cmp);
                Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                    sorted,
                ))))
            } else {
                Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                    Vec::new(),
                ))))
            }
        }
        "list_sum" => {
            if let IrValue::List(rc) = &args[0] {
                let v = rc.lock().unwrap();
                let sum: f64 = v.iter().map(f64_arg).sum();
                Ok(IrValue::F64(sum))
            } else {
                Ok(IrValue::F64(0.0))
            }
        }
        "list_min" => {
            if let IrValue::List(rc) = &args[0] {
                let v = rc.lock().unwrap();
                if v.is_empty() {
                    return Ok(IrValue::Unit);
                }
                let mut min_val = v[0].clone();
                for item in v.iter().skip(1) {
                    if irvalue_cmp(item, &min_val) == std::cmp::Ordering::Less {
                        min_val = item.clone();
                    }
                }
                Ok(min_val)
            } else {
                Ok(IrValue::Unit)
            }
        }
        "list_max" => {
            if let IrValue::List(rc) = &args[0] {
                let v = rc.lock().unwrap();
                if v.is_empty() {
                    return Ok(IrValue::Unit);
                }
                let mut max_val = v[0].clone();
                for item in v.iter().skip(1) {
                    if irvalue_cmp(item, &max_val) == std::cmp::Ordering::Greater {
                        max_val = item.clone();
                    }
                }
                Ok(max_val)
            } else {
                Ok(IrValue::Unit)
            }
        }
        "list_index_of" => {
            // list_index_of(list, item) → index or -1
            if let IrValue::List(rc) = &args[0] {
                let v = rc.lock().unwrap();
                let needle = &args[1];
                for (i, item) in v.iter().enumerate() {
                    if irvalue_eq(item, needle) {
                        return Ok(IrValue::I64(i as i64));
                    }
                }
                Ok(IrValue::I64(-1))
            } else {
                Ok(IrValue::I64(-1))
            }
        }
        "list_count" => {
            // list_count(list, item) → number of occurrences
            if let IrValue::List(rc) = &args[0] {
                let v = rc.lock().unwrap();
                let needle = &args[1];
                let count = v.iter().filter(|x| irvalue_eq(x, needle)).count();
                Ok(IrValue::I64(count as i64))
            } else {
                Ok(IrValue::I64(0))
            }
        }
        "list_take" => {
            // list_take(list, n) → first n elements
            if let IrValue::List(rc) = &args[0] {
                let n = i64_arg(&args[1]).max(0) as usize;
                let v = rc.lock().unwrap();
                let taken: Vec<IrValue> = v.iter().take(n).cloned().collect();
                Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                    taken,
                ))))
            } else {
                Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                    Vec::new(),
                ))))
            }
        }
        "list_drop" => {
            // list_drop(list, n) → elements after first n
            if let IrValue::List(rc) = &args[0] {
                let n = i64_arg(&args[1]).max(0) as usize;
                let v = rc.lock().unwrap();
                let dropped: Vec<IrValue> = v.iter().skip(n).cloned().collect();
                Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                    dropped,
                ))))
            } else {
                Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                    Vec::new(),
                ))))
            }
        }

        "list_remove" => {
            if let IrValue::List(arc_list) = &args[0] {
                transaction_record_list(arc_list);
                let idx = i64_arg(&args[1]) as usize;
                let mut list = arc_list.lock().unwrap();
                if idx < list.len() {
                    let removed = list.remove(idx);
                    Ok(removed)
                } else {
                    Err(InterpError::IndexOutOfBounds {
                        idx: idx as i64,
                        len: list.len(),
                    })
                }
            } else {
                Err(InterpError::TypeError {
                    detail: "list_remove: first argument must be a list".into(),
                })
            }
        }
        "list_insert" => {
            if let IrValue::List(arc_list) = &args[0] {
                transaction_record_list(arc_list);
                let idx = i64_arg(&args[1]) as usize;
                let val = args[2].clone();
                let mut list = arc_list.lock().unwrap();
                if idx <= list.len() {
                    list.insert(idx, val);
                    Ok(IrValue::I64(0))
                } else {
                    Err(InterpError::IndexOutOfBounds {
                        idx: idx as i64,
                        len: list.len(),
                    })
                }
            } else {
                Err(InterpError::TypeError {
                    detail: "list_insert: first argument must be a list".into(),
                })
            }
        }
        "map_entries" => {
            if let IrValue::Map(arc_map) = &args[0] {
                let map = arc_map.lock().unwrap();
                let entries: Vec<IrValue> = map
                    .iter()
                    .map(|(k, v)| {
                        IrValue::Str(format!(
                            "{}:{}",
                            k,
                            match v {
                                IrValue::I64(n) => n.to_string(),
                                IrValue::F64(f) => f.to_string(),
                                IrValue::Str(s) => s.clone(),
                                IrValue::Bool(b) => b.to_string(),
                                _ => "<value>".to_string(),
                            }
                        ))
                    })
                    .collect();
                Ok(IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(
                    entries,
                ))))
            } else {
                Err(InterpError::TypeError {
                    detail: "map_entries: argument must be a map".into(),
                })
            }
        }
        "chan_send" => {
            if let IrValue::Chan(rc) = &args[0] {
                let v = args[1].clone();
                let mut queue = rc.queue.lock().unwrap();
                while queue.len() >= rc.capacity {
                    queue = threads::wait(&rc.not_full, queue)?;
                }
                queue.push_back(v);
                rc.not_empty.notify_one();
                drop(queue);
                async_exec::notify_channel_activity();
                Ok(IrValue::I64(0))
            } else {
                Err(InterpError::TypeError {
                    detail: "chan_send: first argument must be a channel".into(),
                })
            }
        }

        _ => Err(InterpError::Unsupported {
            detail: format!("unknown builtin: {}", name),
        }),
    }
}

// ---------------------------------------------------------------------------
// Builtin helpers
// ---------------------------------------------------------------------------

fn irvalue_eq(a: &IrValue, b: &IrValue) -> bool {
    match (a, b) {
        (IrValue::I64(x), IrValue::I64(y)) => x == y,
        (IrValue::I32(x), IrValue::I32(y)) => x == y,
        (IrValue::F64(x), IrValue::F64(y)) => x == y,
        (IrValue::F32(x), IrValue::F32(y)) => x == y,
        (IrValue::Bool(x), IrValue::Bool(y)) => x == y,
        (IrValue::Str(x), IrValue::Str(y)) => x == y,
        _ => a == b,
    }
}

fn irvalue_cmp(a: &IrValue, b: &IrValue) -> std::cmp::Ordering {
    match (a, b) {
        (IrValue::I64(x), IrValue::I64(y)) => x.cmp(y),
        (IrValue::I32(x), IrValue::I32(y)) => x.cmp(y),
        (IrValue::I64(_) | IrValue::U64(_), IrValue::I64(_) | IrValue::U64(_)) => {
            a.int().cmp(&b.int())
        }
        // NaN goes after every number.
        (IrValue::F64(x), IrValue::F64(y)) => x
            .partial_cmp(y)
            .unwrap_or_else(|| x.is_nan().cmp(&y.is_nan())),
        (IrValue::F32(x), IrValue::F32(y)) => x
            .partial_cmp(y)
            .unwrap_or_else(|| x.is_nan().cmp(&y.is_nan())),
        (IrValue::Str(x), IrValue::Str(y)) => x.cmp(y),
        (IrValue::Bool(x), IrValue::Bool(y)) => x.cmp(y),
        _ => std::cmp::Ordering::Equal,
    }
}

/// Minimal SHA-256 implementation (pure Rust, no deps)
fn encode_hex_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

fn decode_hex_bytes(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for chunk in bytes.as_chunks::<2>().0 {
        let hi = (chunk[0] as char).to_digit(16)?;
        let lo = (chunk[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

fn hmac_sha256_bytes(key: &[u8], msg: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut k_pad = [0u8; 64];
    if key.len() > 64 {
        let d = Sha256::digest(key);
        k_pad[..32].copy_from_slice(&d);
    } else {
        k_pad[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0u8; 64];
    let mut opad = [0u8; 64];
    for i in 0..64 {
        ipad[i] = k_pad[i] ^ 0x36;
        opad[i] = k_pad[i] ^ 0x5c;
    }
    let mut c1 = Sha256::new();
    c1.update(ipad);
    c1.update(msg);
    let inner = c1.finalize();
    let mut c2 = Sha256::new();
    c2.update(opad);
    c2.update(inner);
    let out: [u8; 32] = c2.finalize().into();
    out
}

fn sha256_hash(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    // Padding
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    // Process 512-bit blocks
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    format!(
        "{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
        h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]
    )
}

/// The address of `name` in the library `handle`, null when either is missing.
/// (`dlsym` with no library would look through the compiler itself.)
#[cfg(unix)]
unsafe fn library_symbol(handle: i64, name: &std::ffi::CStr) -> *mut u8 {
    if handle == 0 {
        return std::ptr::null_mut();
    }
    libc_dlsym(handle as *mut u8, name.as_ptr())
}

fn interp_open_dynamic_lib(path: &str) -> i64 {
    if path.is_empty() {
        return 0;
    }
    #[cfg(windows)]
    {
        // Inject known native dependency paths into PATH once before loading DLLs.
        static INJECT_PATHS: std::sync::Once = std::sync::Once::new();
        INJECT_PATHS.call_once(|| {
            if let Ok(old_path) = std::env::var("PATH") {
                // After the user's own: anyone may create a folder in C:\\.
                let new_path = format!(
                    "{};C:\\onnxruntime\\lib;\
                     C:\\tensorflow\\lib;\
                     C:\\libtorch\\lib;\
                     C:\\openblas\\bin",
                    old_path
                );
                std::env::set_var("PATH", new_path);
            }

            // The C library of a loaded library has its own copy.
            unsafe {
                let ucrt = load_library("ucrtbase.dll");
                let put = c"_wputenv_s".as_ptr();
                let put = winapi_GetProcAddress(ucrt, put);
                if !ucrt.is_null() && !put.is_null() {
                    let put: unsafe extern "C" fn(*const u16, *const u16) -> i32 =
                        std::mem::transmute(put);
                    if let Ok(path) = std::env::var("PATH") {
                        put(wide_text("PATH").as_ptr(), wide_text(&path).as_ptr());
                    }
                }
            }
        });

        if path.contains('\0') {
            return 0;
        }
        let mut h = load_library(path);
        let err = if h.is_null() {
            unsafe { winapi_GetLastError() }
        } else {
            0
        };
        let is_bare = !path.contains('/') && !path.contains('\\') && !path.contains(':');
        if h.is_null() && is_bare {
            if let Some(dir) = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            {
                for sub in ["", "debug", "release"] {
                    let candidate = if sub.is_empty() {
                        dir.join(path)
                    } else {
                        dir.join(sub).join(path)
                    };
                    if candidate.is_file() {
                        h = load_library(&candidate.to_string_lossy());
                        if !h.is_null() {
                            break;
                        }
                    }
                }
            }
        }
        if h.is_null() {
            // Suppress expected ERROR_MOD_NOT_FOUND (126) noise when probing missing candidates.
            if err != 126 || std::path::Path::new(path).exists() {
                eprintln!(
                    "[iris_interp] LoadLibrary(\"{}\") failed with error code: {}",
                    path, err
                );
            }
            return 0;
        }
        h as i64
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        let Ok(cs) = CString::new(path.as_bytes()) else {
            return 0;
        };
        let h = unsafe { libc_dlopen(cs.as_ptr(), 1) };
        if h.is_null() {
            0
        } else {
            h as i64
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = path;
        0
    }
}

#[cfg(windows)]
fn wide_text(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(windows)]
fn load_library(path: &str) -> *mut u8 {
    unsafe { LoadLibraryW(wide_text(path).as_ptr()) }
}

// ---- FFI extern declarations ----
#[cfg(windows)]
extern "system" {
    fn LoadLibraryW(name: *const u16) -> *mut u8;
    fn GetProcAddress(module: *mut u8, name: *const i8) -> *mut u8;
    fn FreeLibrary(module: *mut u8) -> i32;
    fn GetModuleHandleA(name: *const i8) -> *mut u8;
    fn GetLastError() -> u32;
}
#[cfg(windows)]
use self::FreeLibrary as winapi_FreeLibrary;
#[cfg(windows)]
use self::GetLastError as winapi_GetLastError;
#[cfg(windows)]
use self::GetProcAddress as winapi_GetProcAddress;

#[cfg(unix)]
extern "C" {
    fn dlopen(filename: *const std::os::raw::c_char, flags: i32) -> *mut u8;
    fn dlsym(handle: *mut u8, symbol: *const std::os::raw::c_char) -> *mut u8;
    fn dlclose(handle: *mut u8) -> i32;
}
#[cfg(unix)]
use self::dlclose as libc_dlclose;
#[cfg(unix)]
use self::dlopen as libc_dlopen;
#[cfg(unix)]
use self::dlsym as libc_dlsym;

fn json_to_irvalue(v: &serde_json::Value) -> IrValue {
    match v {
        serde_json::Value::Null => IrValue::Str("null".into()),
        serde_json::Value::Bool(b) => IrValue::Bool(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                IrValue::I64(i)
            } else {
                IrValue::F64(n.as_f64().unwrap_or(0.0))
            }
        }
        serde_json::Value::String(s) => IrValue::Str(s.clone()),
        serde_json::Value::Array(arr) => {
            let items: Vec<IrValue> = arr.iter().map(json_to_irvalue).collect();
            IrValue::List(std::sync::Arc::new(std::sync::Mutex::new(items)))
        }
        serde_json::Value::Object(obj) => {
            let mut map = MapStore::new();
            for (k, v) in obj {
                map.insert(k.clone(), json_to_irvalue(v));
            }
            IrValue::Map(std::sync::Arc::new(std::sync::Mutex::new(map)))
        }
    }
}

fn irvalue_to_json(v: &IrValue) -> String {
    fn quoted(s: &str) -> String {
        serde_json::to_string(s).expect("serializing a string to JSON cannot fail")
    }

    fn to_json(v: &IrValue) -> String {
        match v {
            IrValue::I64(n) => n.to_string(),
            IrValue::I32(n) => n.to_string(),
            IrValue::U64(n) => n.to_string(),
            // JSON has no infinity and no NaN.
            IrValue::F64(f) if !f.is_finite() => "null".into(),
            IrValue::F32(f) if !f.is_finite() => "null".into(),
            IrValue::F64(f) => format_float(*f, false),
            IrValue::F32(f) => format_float(*f as f64, true),
            IrValue::Bool(b) => {
                if *b {
                    "true".into()
                } else {
                    "false".into()
                }
            }
            IrValue::Str(s) => quoted(s),
            IrValue::List(rc) => {
                let items: Vec<String> = rc.lock().unwrap().iter().map(to_json).collect();
                format!("[{}]", items.join(","))
            }
            IrValue::Map(rc) => {
                let pairs: Vec<String> = rc
                    .lock()
                    .unwrap()
                    .in_order()
                    .into_iter()
                    .map(|(k, v)| format!("{}:{}", quoted(k), to_json(v)))
                    .collect();
                format!("{{{}}}", pairs.join(","))
            }
            IrValue::Struct(fields) => {
                let items: Vec<String> = fields
                    .iter()
                    .enumerate()
                    .map(|(i, fv)| format!("\"{}\":{}", i, to_json(fv)))
                    .collect();
                format!("{{{}}}", items.join(","))
            }
            IrValue::Enum(tag, fields) => {
                let flds: Vec<String> = fields.iter().map(to_json).collect();
                format!("{{\"tag\":{},\"fields\":[{}]}}", tag, flds.join(","))
            }
            IrValue::Tuple(elems) => {
                let items: Vec<String> = elems.iter().map(to_json).collect();
                format!("[{}]", items.join(","))
            }
            IrValue::OptionVal(Some(v)) => to_json(v),
            IrValue::OptionVal(None) => "null".into(),
            IrValue::ResultVal(Ok(v)) => format!("{{\"ok\":{}}}", to_json(v)),
            IrValue::ResultVal(Err(e)) => format!("{{\"err\":{}}}", to_json(e)),
            IrValue::Unit => "null".into(),
            _ => "null".into(),
        }
    }
    to_json(v)
}

thread_local! {
    static INTERP_HTTP_STATUS: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
    static INTERP_REQUEST_STATUS: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// A bit position for `bitset_set`/`bitset_get`/`bitset_clear`: a negative one
/// is an index error (E0403), as in the native runtime. It was cast to
/// `usize`, so `bitset_set(b, -1)` grew the set until memory ran out
/// (known-issues #161).
fn bitset_position(
    words: &std::sync::Arc<std::sync::Mutex<Vec<IrValue>>>,
    pos: &IrValue,
) -> Result<usize, InterpError> {
    let pos = i64_arg(pos);
    if pos < 0 {
        let len = words.lock().map(|v| v.len()).unwrap_or(0) * 64;
        return Err(InterpError::IndexOutOfBounds { idx: pos, len });
    }
    Ok(pos as usize)
}

fn http_request(method: &str, url: &str, body: &str) -> String {
    let (status, response) = http::request(method, url, body, "", 0);
    INTERP_HTTP_STATUS.with(|last| last.set(status));
    response
}

/// The regular expression in `pattern`; one that is not valid stops the program.
fn regex_arg(pattern: &IrValue) -> Result<regex::Regex, InterpError> {
    regex::Regex::new(&str_arg(pattern)).map_err(|msg| InterpError::Panic { msg })
}

fn days_to_ymd(mut days: i64) -> (i64, i64, i64) {
    days += 719468;
    let era = if days >= 0 { days } else { days - 146096 } / 146097;
    let doe = days - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

fn base64_encode(data: &[u8]) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut i = 0;
    while i < data.len() {
        let b0 = data[i] as u32;
        let b1 = if i + 1 < data.len() {
            data[i + 1] as u32
        } else {
            0
        };
        let b2 = if i + 2 < data.len() {
            data[i + 2] as u32
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(CHARS[((triple >> 18) & 0x3F) as usize] as char);
        out.push(CHARS[((triple >> 12) & 0x3F) as usize] as char);
        if i + 1 < data.len() {
            out.push(CHARS[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if i + 2 < data.len() {
            out.push(CHARS[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        i += 3;
    }
    out
}

/// The text that base64 stands for, by the rules of `iris_base64_decode`:
/// blanks and line ends are skipped, the closing `=` may be left out, and
/// anything else that is not base64 gives "".
fn base64_decode(s: &str) -> String {
    let mut bytes = Vec::new();
    let (mut bits, mut digits, mut pads) = (0u32, 0usize, 0usize);
    for c in s.bytes() {
        let digit = match c {
            b' ' | b'\t' | b'\n' | b'\r' => continue,
            b'=' => {
                pads += 1;
                continue;
            }
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return String::new(),
        };
        if pads > 0 {
            return String::new();
        }
        bits = (bits << 6) | u32::from(digit);
        if digits % 4 != 0 {
            bytes.push((bits >> (6 - 2 * (digits % 4))) as u8);
        }
        digits += 1;
    }
    if digits % 4 == 1 || pads > 2 || (pads > 0 && (digits + pads) % 4 != 0) {
        return String::new();
    }
    String::from_utf8_lossy(&bytes).to_string()
}

// ---------------------------------------------------------------------------
// Deterministic RNG (SplitMix64)
//
// Mirrors `iris_rng_*` in `src/runtime/iris_runtime.c` exactly. Any change here
// must be made there too, or the backends diverge silently -- which is the
// failure this replaced.
// ---------------------------------------------------------------------------

thread_local! {
    static RNG_STATE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static RNG_SEED: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
    static RNG_SEEDED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn rng_autoseed() {
    RNG_SEEDED.with(|f| {
        if f.get() {
            return;
        }
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(42)
            ^ ((std::process::id() as u64) << 16);
        RNG_STATE.with(|s| s.set(seed));
        RNG_SEED.with(|s| s.set(seed as i64));
        f.set(true);
    });
}

pub(crate) fn rng_set_seed(seed: i64) {
    RNG_STATE.with(|s| s.set(seed as u64));
    RNG_SEED.with(|s| s.set(seed));
    RNG_SEEDED.with(|f| f.set(true));
}

pub(crate) fn rng_seed_value() -> i64 {
    rng_autoseed();
    RNG_SEED.with(|s| s.get())
}

pub(crate) fn rng_next() -> u64 {
    rng_autoseed();
    let state = RNG_STATE.with(|s| {
        let next = s.get().wrapping_add(0x9E37_79B9_7F4A_7C15);
        s.set(next);
        next
    });
    let mut z = state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

pub(crate) fn rng_next_f64() -> f64 {
    // Top 53 bits scaled into [0, 1) -- the full f64 mantissa.
    (rng_next() >> 11) as f64 / 9_007_199_254_740_992.0
}
