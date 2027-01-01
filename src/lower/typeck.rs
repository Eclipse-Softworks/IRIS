//! Type checking on the HIR, before lowering.
//!
//! rustc types the program on a tree shaped like the source and lets the types
//! flow down into its control-flow graph; IRIS has lowered first and re-derived
//! types from the CFG afterwards, which is how a binding's annotation came to
//! be ignored (`val z: i32 = a` kept `a`'s `i64`) and an integer argument
//! reached an `f64` parameter unconverted. See docs/history/architecture-vs-rustc.md.
//!
//! HIR construction (`src/hir`) runs first: it resolves every value name and
//! registers every expression. This pass types that HIR and its report is
//! absorbed into it; lowering reads the result from the HIR, not from here.
//! It is conservative: what it does not model it types `Unknown`, which agrees
//! with everything, so it can miss an error but should never invent one. A
//! variable such a type touches is *opaque*: left open, its type is lowering's
//! to decide.
//!
//! It also owns the name and shape errors, judged on this tree before any IR
//! exists (§4.2): an unknown name (E0100), a call whose count of arguments
//! does not fit the callee (E0109) or which calls what is not a function
//! (E0118), a record built with a field it does not have (E0113) or without
//! one it does (E0114), a choice used with a variant it does not declare
//! (E0122), and a `when` that handles none of a choice's variants (E0210).
//! The IR `ValidatePass` and `ExhaustivePass` remain as backstops.
//!
//! Its errors are the program's type errors: reported whether or not
//! lowering accepts the program, in place of lowering's own error in the same
//! function (`lower`), with the fixes lowering's messages carry. A value
//! that is used but whose type nothing determines is E0207 here.
//!
//! Lowering consumes its types (`hint`): the parts of a type lowering cannot
//! know itself -- an empty collection's elements, the other side of `ok` and
//! `err`, a literal's width, a channel's element, a generic body's
//! parameters. A part nothing constrains at all takes `i64`, which no read
//! can observe (a read of a wholly unknown value is E0207). Lowering then
//! leaves nothing untyped (`check_typed`).
//!
//! `IRIS_TYPECK=off` turns the checker off; `report` prints what it finds,
//! `compare` checks its types against the ones lowering and inference produce
//! (see `lib.rs`), and `infer` lists every value lowering leaves untyped.

use std::collections::{HashMap, HashSet};

use crate::diagnostics::{Diagnostic, Edit, Fix};
use crate::ir::instr::IrInstr;
use crate::ir::module::IrModule;
use crate::ir::types::{DType, IrType};
use crate::parser::ast::{
    AstBinOp, AstBlock, AstExpr, AstFunction, AstHandlerArm, AstImplDef, AstParam, AstStmt,
    AstType, AstUnaryOp, AstWhenArm, AstWhenPattern, Ident, PatternNumber,
};
use crate::parser::lexer::Span;

use super::array_args;
use super::coverage::{self, Pat, Shape};
use super::dotted::{self, BuiltinType, Meant};
use super::instances;
use super::lost_writes::{Callback, Callee, Lent, Param, Slot, Takes, Writes};
use super::placed::{self, joined, joined_names, Params};
use super::types::is_unit_type;

/// Names of built-ins lowering accepts in its call dispatch that
/// `lsp::builtin_function_names` and `runtime_builtin` do not list: the
/// operator-like and ML-intrinsic rewrites (`band`, `round`, `list_mean`,
/// ...), the option/call-shaping helpers (`is_err`, `eprintln`, `slice`,
/// ...), and the runtime entry points missing from the completion table
/// (`recv_timeout`, `par_map`, ...). The checker's unknown-name judgment
/// must not reject a call of one, so the list enumerates every name
/// `lower_call` dispatches on; not modelling them, their types are left to
/// lowering.
pub(crate) const LOWER_BUILTIN_FNS: &[&str] = &[
    "arange",
    "args",
    "array_to_list",
    "atomic_new",
    "backward",
    "band",
    "barrier",
    "bitnot",
    "bor",
    "bxor",
    "chan_send",
    "const_assert",
    "cross_entropy",
    "densify",
    "einsum",
    "eprintln",
    "exit",
    "find",
    "is_err",
    "is_none",
    "list_add",
    "list_axpy",
    "list_axpy_blas",
    "list_concat",
    "list_dot",
    "list_dot_blas",
    "list_insert",
    "list_max_val",
    "list_mean",
    "list_min_val",
    "list_mul_elem",
    "list_norm",
    "list_push",
    "list_relu",
    "list_remove",
    "list_scale",
    "list_scale_blas",
    "list_sigmoid",
    "list_softmax",
    "list_sort",
    "list_std",
    "list_sub",
    "log2",
    "matmul",
    "mse_loss",
    "mutex_lock",
    "mutex_new",
    "mutex_unlock",
    "nnz",
    "par_map",
    "parse_f64",
    "parse_i64",
    "println",
    "recv_timeout",
    "round",
    "sgd_step",
    "shl",
    "shr",
    "sign",
    "slice",
    "sparsify",
    "static_assert",
    "str_index",
    // `len` of a `str` (#165): routed here, or THIR lowering called an
    // undefined `str_len` because the name has a signature.
    "str_len",
    "str_replace",
    "tape",
    "task_group",
    "task_group_cancel",
    "task_group_join",
    "to_f64",
    "to_lower",
    "to_upper",
    "trim",
    "unwrap_err",
    "weak_ref",
    "weak_upgrade",
    "wrapping_add",
    "wrapping_mul",
    "wrapping_sub",
];

/// What lowering has registered by the time function bodies are lowered.
pub(crate) struct Registries<'a> {
    pub module: &'a IrModule,
    pub fn_sigs: &'a HashMap<String, IrType>,
    pub fn_param_types: &'a HashMap<String, Vec<IrType>>,
    /// Declared parameter names, in order, for the counts-of-arguments
    /// judgment (E0109). Functions only: impl methods have their own maps.
    pub fn_param_names: &'a HashMap<String, Vec<String>>,
    /// Each function's parameter defaults, for the same judgment: which
    /// arguments a call may leave out.
    pub fn_defaults: &'a HashMap<String, Vec<Option<AstExpr>>>,
    pub generic_fns: &'a HashMap<String, AstFunction>,
    pub const_defs: &'a HashMap<String, AstExpr>,
    pub trait_dispatch: &'a HashMap<String, Vec<(IrType, String)>>,
    /// Functions declared `-> Infer` (the REPL's): known by name though they
    /// have no signature until their bodies have been checked.
    pub inferred_fns: &'a HashSet<String>,
    /// Methods' parameter types, `self` included, by the mangled name the
    /// registries give them (`Type__method`). Separate from the function maps
    /// so the checker extends what it judges without changing how the lowerer
    /// types calls.
    pub method_param_types: &'a HashMap<String, Vec<IrType>>,
}

/// The checker's findings.
#[derive(Debug, Default, Clone)]
pub struct TypeckReport {
    /// The type of each expression whose type was fully determined, by span.
    pub types: HashMap<(u32, u32), IrType>,
    /// Definite type errors.
    pub errors: Vec<Diagnostic>,
    /// Results that nobody looks at (W0007).
    pub warnings: Vec<Diagnostic>,
    /// An integer literal where a float is declared (`val x: f64 = 1`):
    /// lowering accepts these without converting.
    pub literal_coercions: Vec<Diagnostic>,
    /// Expressions seen, and how many got a fully determined type.
    pub expressions: usize,
    pub typed: usize,
    /// Where expressions whose type was not fully determined start.
    pub untyped_starts: HashSet<u32>,
    /// How many errors were taken to be reported.
    pub reported: usize,
    /// What the checker solved of each expression's type, by span: what
    /// lowering cannot type alone -- literals, `list()`, `map()`, `none`,
    /// `ok`, `err`, channels, generic bodies -- and anything else it asks.
    pub(crate) hints: HashMap<(u32, u32), Hint>,
    /// The return types of functions declared `-> Infer`, as their bodies
    /// solve them.
    pub returns: HashMap<String, IrType>,
    /// The types of local names, for an editor (`keep_local_types`).
    pub(crate) locals: LocalTypes,
}

/// The type of each local name, by where the name is written -- for a name
/// that a pattern binds, where the pattern starts.
pub(crate) type LocalTypes = HashMap<(u32, String), IrType>;

/// What the checker found out about a program, for an editor.
#[derive(Default)]
pub(crate) struct Findings {
    pub locals: LocalTypes,
    pub warnings: Vec<Diagnostic>,
}

/// A type with holes.
#[derive(Clone, Debug, PartialEq)]
enum Ty {
    Var(u32),
    /// Not modelled: agrees with everything.
    Unknown,
    Scalar(DType),
    Str,
    /// A record or choice, by its resolved name.
    Named(String),
    Dyn(String),
    /// A type parameter of the generic function being checked.
    Param(String),
    List(Box<Ty>),
    Map(Box<Ty>, Box<Ty>),
    Option(Box<Ty>),
    Result(Box<Ty>, Box<Ty>),
    Tuple(Vec<Ty>),
    Array(Box<Ty>, usize),
    Chan(Box<Ty>),
    Task(Box<Ty>),
    Fn(Vec<Ty>, Box<Ty>),
    /// Anything else (tensors, atomics, ...): compared loosely.
    Other(IrType),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Any,
    /// An integer literal: any integer type, `i64` unless constrained.
    Int,
    /// A float literal: `f32` or `f64`, `f64` unless constrained.
    Float,
}

#[derive(Clone, Debug)]
struct Node {
    parent: u32,
    value: Option<Ty>,
    kind: Kind,
    /// Constrained by something the checker does not model (a type it
    /// leaves `Unknown`, an unmodelled call): left unsolved, its type is
    /// lowering's to decide, not a default and not an error.
    opaque: bool,
}

/// Why two types were unified: decides the code and wording of a mismatch.
#[derive(Clone, Copy, Debug)]
enum Why {
    Annotation,
    Argument,
    Return,
    Branch,
    /// The value of a closure's body, and what its `return`s give.
    Closure,
    /// The same of a handler's arm.
    Handler,
    Operand,
    Condition,
    Assignment,
    Element,
    Field,
}

/// An instance of a generic record that the checker has no type for.
struct OpenRecord {
    name: String,
    /// What its parameters are, for a literal: `T` is `i64` in `Box { v: 1 }`.
    of: Vec<(String, Ty)>,
}

fn is_unit(ty: &Ty) -> bool {
    match ty {
        Ty::Tuple(parts) => parts.is_empty(),
        Ty::Named(name) => name == "unit",
        _ => false,
    }
}

fn place_of(span: Span) -> (u32, u32) {
    (span.start.0, span.end.0)
}

/// What all of `found` are, if they are one thing.
fn same_for_all(mut found: impl Iterator<Item = Option<String>>) -> Option<String> {
    let first = found.next()??;
    found.all(|f| f.as_ref() == Some(&first)).then_some(first)
}

/// A name in scope.
#[derive(Clone, Debug)]
struct Local {
    ty: Ty,
    /// The parameter it is, or is a `&mut` to (#176).
    slot: Option<Slot>,
    /// It holds a mutable reference: a `&mut T` parameter, or
    /// `val r = &mut x`.
    mut_ref: bool,
    /// It is a second name for what `slot` names, so assigning to the name
    /// itself changes nothing else.
    alias: bool,
    /// Parameters of a known function or closure bound to this name.
    callable: Option<Vec<(Param, Takes)>>,
    /// The generic record it is an instance of, where `ty` does not say
    /// (`open_records`).
    record: Option<String>,
}

impl From<Ty> for Local {
    fn from(ty: Ty) -> Self {
        Local {
            ty,
            slot: None,
            mut_ref: false,
            alias: false,
            callable: None,
            record: None,
        }
    }
}

/// The local an assignable expression is part of (`c` for `c.pos.x`).
struct Place {
    root: Span,
    local: Local,
    /// The type of the expression itself.
    ty: Ty,
    /// The expression is the local, not a part of it.
    whole: bool,
}

/// The payload a nested pattern is matched against (`parser::PAYLOAD_PREFIX`):
/// part `at` of `width` of `case`, inside the payload `outer` if in one.
struct Held {
    case: String,
    at: usize,
    width: usize,
    outer: Option<String>,
}

/// The type parameters of a generic record by name, as a use of it has them.
type ParamTypes = Vec<(String, Ty)>;

struct Checker<'a> {
    reg: &'a Registries<'a>,
    nodes: Vec<Node>,
    scopes: Vec<HashMap<String, Local>>,
    /// What every body does with its parameters (#176).
    writes: Writes,
    /// Uses of a parameter that are not reads of it: it is passed on, or
    /// borrowed. By the name's span, within the current function.
    not_reads: HashSet<(u32, u32)>,
    /// Expressions nothing uses the value of (`discarding`), by span.
    discarded: HashSet<(u32, u32)>,
    /// The calls whose value is dropped, and what they call.
    dropped: std::collections::BTreeMap<(u32, u32), String>,
    /// The parameter an assignment being checked changes: `c.n = c.n + 1`
    /// does not use `c` for anything else.
    assigning: Option<Slot>,
    ret: Option<Ty>,
    /// What the program asks the arguments of the `list(..)`, `some(..)`,
    /// `ok(..)` or `err(..)` being inferred to be (`ask_for`).
    asked_here: Option<Ty>,
    /// What the program asks for at an expression made out of others, by its
    /// span (`ask_for`): of a call, what it asks the arguments to be, of a
    /// closure, the value of its body, of any other, its own type.
    asked: HashMap<(u32, u32), Ty>,
    /// Which part of what case a nested pattern's name stands for (`Held`).
    held: HashMap<String, Held>,
    /// What the program asks for at an array literal, by the literal's span
    /// (`ask_for`): its element type, and whether a list is wanted
    /// there (the literal is then a list).
    expected_arrays: HashMap<(u32, u32), (Ty, bool)>,
    /// Where the current function's return type is written.
    ret_span: Option<Span>,
    fn_name: String,
    /// The brought module whose file declares the current function; `None`
    /// for the program's own. Spans are offsets into one file, so a label
    /// on another file's declaration would be drawn in the wrong source.
    fn_module: Option<String>,
    /// The current function's full (mangled) name: what decides which
    /// definitions its bare names can reach (#199).
    fn_full: String,
    /// The enclosing impl, including associated functions without a receiver.
    impl_target: Option<String>,
    type_params: HashSet<String>,
    /// Every expression and its type, solved when the program is done:
    /// what lowering asks for (`TypeckReport::hints`).
    recorded: Vec<((u32, u32), Ty)>,
    /// The type parameters of each literal of a generic record, by span.
    literal_params: Vec<((u32, u32), ParamTypes)>,
    /// The type of the expression at this span, inferred before its turn.
    ahead: Option<((u32, u32), Ty)>,
    errors: Vec<Diagnostic>,
    coercions: Vec<Diagnostic>,
    const_types: HashMap<String, Ty>,
    /// Spans of expressions whose values are used (see `using`).
    used: HashSet<(u32, u32)>,
    /// The expressions that are an instance of a generic record, with its
    /// name, where the checker does not know which instance.
    open_records: HashMap<(u32, u32), String>,
    /// Used expressions and their types, checked when the function is done.
    reads: Vec<(Span, Ty)>,
    /// Every whole number written in the program, with its sign.
    numbers: Vec<(Span, PatternNumber, Ty)>,
    /// The error type each enclosing `try`'s catch receives, innermost last.
    try_errs: Vec<Ty>,
    /// The operation the handler arm being checked answers; `None` in a
    /// closure inside it, whose `return`s are its own.
    answering: Option<String>,
    /// Functions declared `-> Infer` (the REPL's): their bodies' types.
    solved_returns: Vec<(String, Ty)>,
    /// Local names and their types (`TypeckReport::locals`), if they are kept.
    locals: Option<Vec<(u32, String, Ty)>>,
}

/// Check every function of `hir`. The checker runs on the HIR (stage 5):
/// HIR construction has already resolved names.
pub(crate) fn check(hir: &crate::hir::HirModule<'_>, reg: &Registries) -> TypeckReport {
    let ast = hir.source();
    let mut c = Checker {
        reg,
        nodes: Vec::new(),
        scopes: Vec::new(),
        writes: Writes::default(),
        not_reads: HashSet::new(),
        discarded: HashSet::new(),
        dropped: Default::default(),
        assigning: None,
        ret: None,
        asked_here: None,
        asked: HashMap::new(),
        ahead: None,
        held: HashMap::new(),
        expected_arrays: HashMap::new(),
        ret_span: None,
        fn_name: String::new(),
        fn_module: None,
        fn_full: String::new(),
        impl_target: None,
        type_params: HashSet::new(),
        recorded: Vec::new(),
        literal_params: Vec::new(),
        errors: Vec::new(),
        coercions: Vec::new(),
        const_types: HashMap::new(),
        used: HashSet::new(),
        open_records: HashMap::new(),
        reads: Vec::new(),
        numbers: Vec::new(),
        try_errs: Vec::new(),
        answering: None,
        solved_returns: Vec::new(),
        locals: keeps_locals().then(Vec::new),
    };
    for unseen in &ast.name_uses.unseen {
        let (item, by) = (&unseen.item, &unseen.by);
        let (whose, where_to) = match &unseen.of {
            Some(of) => {
                let bring = match crate::stdlib::stdlib_source(of) {
                    Some(_) => format!("bring std.{of}"),
                    None => format!("bring \"{of}.iris\""),
                };
                (
                    format!("module `{of}` has a `{item}`, but `{by}` does not bring it"),
                    format!("add `{bring}` to `{by}`, or pass it as an argument"),
                )
            }
            None => (
                format!("`{item}` is the program's, and `{by}` is a file that it brings"),
                format!("move `{item}` to a file that both bring, or pass it as an argument"),
            ),
        };
        let at = (unseen.at.start.0, unseen.at.end.0);
        c.errors.push(
            Diagnostic::error(format!("cannot find `{item}` in module `{by}`"))
                .with_code("E0100")
                .with_primary_span(at.0, at.1, Some("not known in this file".into()))
                .with_note(whose)
                .with_help(where_to),
        );
    }
    for (full, at) in &ast.name_uses.private {
        let (file, item) = crate::compiler::file_and_item(full);
        c.errors.push(
            Diagnostic::error(format!("cannot use `{file}.{item}` here"))
                .with_code("E0100")
                .with_primary_span(at.start.0, at.end.0, None)
                .with_help(format!(
                    "`{item}` is defined in module `{file}` but is not `pub`; add `pub` to its definition to use it here"
                )),
        );
    }
    // Constants first, in an empty scope: functions read them. Each after
    // the constants it uses, as prologues lower them.
    for name in super::const_prologue_order(reg.const_defs) {
        c.scopes.push(HashMap::new());
        c.fn_full.clone_from(&name);
        let t = c.infer(&reg.const_defs[&name]);
        c.fn_full.clear();
        c.scopes.pop();
        c.const_types.insert(name, t);
    }
    // Program state starts as its declared type: `var n: u8 = 255` was
    // refused, since nothing gave the 255 its type.
    for var in &ast.state_vars {
        c.scopes.push(HashMap::new());
        let want = c.ast_ty(&var.ty);
        let found = c.infer_asked(&var.init, &want);
        let because = "expected because of this annotation".to_string();
        let because = Some((var.ty.span(), because));
        c.expect(&var.init, &found, &want, Why::Annotation, because);
        c.scopes.pop();
    }
    for f in &ast.functions {
        c.check_function(f, "");
    }
    for imp in &ast.impls {
        c.errors
            .extend(super::impls::judge(imp, &ast.traits, reg.module));
        c.impl_target = Some(imp.type_name.clone());
        for m in &imp.methods {
            c.check_function(&with_self_typed(m, imp), &imp.file);
        }
    }
    c.impl_target = None;
    c.report_lost_writes();
    // So are the defaults of parameters: `x: i64 = "a"` was never checked,
    // and `f()` gave the text.
    let methods = ast.impls.iter().flat_map(|i| {
        let of = (i.generic_params.as_slice(), i.file.as_str());
        i.methods.iter().map(move |m| (m, of))
    });
    let functions = ast.functions.iter().map(|f| (f, (&[][..], "")));
    for (f, (of_impl, file)) in functions.chain(methods) {
        c.type_params = type_param_names(&f.type_params);
        c.type_params.extend(type_param_names(of_impl));
        for param in &f.params {
            let Some(default) = &param.default else {
                continue;
            };
            c.enter(&f.name.name, file);
            c.ret = None;
            c.scopes = vec![HashMap::new()];
            let want = c.ast_ty(&param.ty);
            let found = c.infer_asked(default, &want);
            c.expect(default, &found, &want, Why::Annotation, None);
            c.scopes.clear();
        }
        c.type_params.clear();
    }
    // Record field defaults are expressions too: `items: list<T> =
    // make(list())` needs its empty list typed from `make`'s parameter, as
    // in a function body. They were never checked, so lowering reported
    // E0207 for such a list.
    for st in &ast.structs {
        // In a generic record a default is checked against the declared type
        // with its parameters as they are: `n: i64 = "x"` in `record Box[T]`
        // was never checked and stored the text's address (#183).
        c.type_params = type_param_names(&st.type_params);
        for field in &st.fields {
            let Some(default) = &field.default else {
                continue;
            };
            c.enter(&st.name.name, "");
            c.ret = None;
            c.scopes = vec![HashMap::new()];
            let want = c.ast_ty(&field.ty);
            let found = c.infer_asked(default, &want);
            c.unify(&found, &want, default.span(), Why::Field);
            c.scopes.clear();
        }
        c.type_params.clear();
    }
    c.check_numbers();
    let mut report = TypeckReport {
        errors: std::mem::take(&mut c.errors),
        literal_coercions: std::mem::take(&mut c.coercions),
        ..Default::default()
    };
    // Every expression's solved type, for the HIR (and through it,
    // lowering). A span the parser synthesised (zero-width) gets none, and
    // neither does one two expressions share that solved to different types.
    let recorded = std::mem::take(&mut c.recorded);
    let mut dropped = std::mem::take(&mut c.dropped);
    report.expressions = recorded.len();
    let mut ambiguous: HashSet<(u32, u32)> = HashSet::new();
    for (span, t) in recorded {
        let h = c.hint_of(&t);
        if matches!(c.shallow(&t), Ty::Result(..)) {
            if let Some(callee) = dropped.remove(&span) {
                report.warnings.push(lost_result(span, &callee));
            }
        }
        match h.known() {
            Some(ir) => {
                report.typed += 1;
                report.types.insert(span, ir);
            }
            None => {
                report.untyped_starts.insert(span.0);
            }
        }
        if span.1 <= span.0 || h == Hint::Open {
            continue;
        }
        match report.hints.get(&span) {
            Some(prev) if *prev != h => {
                ambiguous.insert(span);
            }
            _ => {
                report.hints.insert(span, h);
            }
        }
    }
    for span in ambiguous {
        report.hints.remove(&span);
    }
    for (span, params) in std::mem::take(&mut c.literal_params) {
        let solved = params.into_iter().map(|(p, t)| (p, c.hint_of(&t)));
        let solved = Hint::Record(solved.collect());
        report.hints.entry(span).or_insert(solved);
    }
    for (at, name, t) in c.locals.take().unwrap_or_default() {
        if let Some(ir) = c.hint_of(&t).known() {
            report.locals.insert((at, name), ir);
        }
    }
    for (name, t) in std::mem::take(&mut c.solved_returns) {
        if let Some(ir) = c.hint_of(&t).known() {
            report.returns.insert(name, ir);
        }
    }
    report
}

/// W0007 for a call whose `result` nobody looks at: an `err` would go unseen.
fn lost_result(at: (u32, u32), callee: &str) -> Diagnostic {
    Diagnostic::warning(format!(
        "nobody looks at the `result` of `{callee}`: an `err` would go unseen"
    ))
    .with_code("W0007")
    .with_primary_span(at.0, at.1, None)
    .with_help(
        "add `?` to pass an `err` on, or look at it with `when`; `val _ = ..` says that it does not matter",
    )
}

/// Whether `name` is a value the language knows without the program defining
/// it. Shared with HIR resolution, so the two cannot drift.
pub(crate) fn is_builtin_value_name(name: &str) -> bool {
    crate::lsp::builtin_function_names().contains(&name)
        || LOWER_BUILTIN_FNS.contains(&name)
        || super::runtime_builtin(name).is_some()
        || matches!(name, "true" | "false" | "none")
}

/// The name that is the whole of the pattern `p`, or of one of its
/// alternatives, and may stand for a variant or a constant.
fn bare_value(p: &AstWhenPattern) -> Option<&str> {
    match p {
        AstWhenPattern::EnumVariant {
            enum_name,
            variant_name,
            bindings,
        } if enum_name.is_empty()
            && bindings.is_empty()
            && crate::parser::names_a_value(variant_name) =>
        {
            Some(variant_name)
        }
        AstWhenPattern::Or(any) => any.iter().find_map(bare_value),
        AstWhenPattern::Binding { pattern, .. } => bare_value(pattern),
        _ => None,
    }
}

/// E0118: `name`, of type `ty`, is called. A call of a call's result,
/// `f(1)(2)`, calls a local the parser made up (`parse_postfix_call`): that
/// error points at the expression called, `f(1)`, rather than naming the local.
pub(crate) fn not_a_function(
    name: &str,
    callee_span: Span,
    call_span: Span,
    ty: &str,
) -> Diagnostic {
    let (message, at) = if name.starts_with(crate::parser::parse::POSTFIX_CALLEE_PREFIX) {
        (
            format!("this value is not a function: it has type `{ty}`"),
            callee_span,
        )
    } else {
        (
            format!("`{name}` is not a function: it has type `{ty}`"),
            call_span,
        )
    };
    Diagnostic::error(message)
        .with_code("E0118")
        .with_primary_span(at.start.0, at.end.0, Some("called here".into()))
}

/// Whether a call of `name` reaches lowering's built-in dispatch (its
/// special cases before the general function path), which the checker does
/// not model. Shared with HIR resolution.
pub(crate) fn is_builtin_call_name(name: &str) -> bool {
    crate::lsp::builtin_function_names().contains(&name)
        || LOWER_BUILTIN_FNS.contains(&name)
        || super::runtime_builtin(name).is_some()
}

/// The name lowering resolves an unqualified function, constant or type
/// name to (see `Lowerer::resolve_unqualified_name`), from code in the
/// function `from_fn`. HIR records this resolution before the checker runs.
pub(crate) fn resolve_known_name(reg: &Registries<'_>, name: &str, from_fn: &str) -> String {
    if super::names_own_item(from_fn, name, reg.module, reg.generic_fns, reg.const_defs) {
        return name.to_string();
    }
    let known = |n: &str| {
        !super::builtin_name_hidden(from_fn, name, n)
            && (reg.fn_sigs.contains_key(n)
                || reg.generic_fns.contains_key(n)
                || reg.const_defs.contains_key(n)
                || reg.module.struct_def(n).is_some()
                || reg.module.enum_def(n).is_some()
                || reg.module.type_alias(n).is_some())
    };
    let private = |n: &str| super::CURRENT_PRIVATE_ITEMS.with(|p| p.borrow().contains(n));
    let mut by_file = super::files_to_search(from_fn, name)
        .into_iter()
        .map(|file| format!("{file}__{name}"));
    if let Some(n) = by_file.find(|c| !private(c) && known(c)) {
        return n;
    }
    if known(name) {
        return name.to_string();
    }
    let suffix = format!("__{name}");
    let candidates: Vec<String> = reg
        .fn_sigs
        .keys()
        .chain(reg.generic_fns.keys())
        .chain(reg.const_defs.keys())
        .chain(reg.module.struct_defs.keys())
        .chain(reg.module.enum_defs.keys())
        .chain(reg.module.type_aliases.keys())
        .filter(|k| k.ends_with(&suffix) && !private(k))
        .filter(|k| !super::builtin_name_hidden(from_fn, name, k))
        .cloned()
        .collect();
    super::the_item_meant(candidates).unwrap_or_else(|| name.to_string())
}

/// `m` with its `self` parameter given the impl's type, as lowering gives
/// it: `self`, `&self` and `&mut self` all name the impl's target. The parser
/// writes the placeholder type `self`, which named no type, so a method that
/// copied `self` into a local and returned it was told it returned `self`
/// rather than its own type (#190). A blanket impl (`impl[T] ... for T`)
/// keeps the placeholder: its target is a type parameter.
fn with_self_typed(m: &AstFunction, imp: &AstImplDef) -> AstFunction {
    let mut out = m.clone();
    if !imp.generic_params.is_empty() {
        if imp.target_ty.is_none() {
            return out;
        }
        // Checked once, its impl's parameters open, as a generic function is.
        out.type_params = imp.generic_params.clone();
        out.type_params.extend(m.type_params.clone());
    }
    let is_self = |t: &AstType| matches!(t, AstType::Named(n, _) if n == "self" || n == "Self");
    for p in &mut out.params {
        if p.name.name != "self" {
            continue;
        }
        let target = imp
            .target_ty
            .clone()
            .unwrap_or_else(|| AstType::Named(imp.type_name.clone(), p.ty.span()));
        p.ty = match &p.ty {
            AstType::Ref(inner, sp) if is_self(inner) => AstType::Ref(Box::new(target), *sp),
            AstType::RefMut(inner, sp) if is_self(inner) => AstType::RefMut(Box::new(target), *sp),
            t if is_self(t) => target,
            t => t.clone(),
        };
    }
    out
}

impl<'a> Checker<'a> {
    // ── Variables ──────────────────────────────────────────────────────────

    fn fresh(&mut self, kind: Kind) -> Ty {
        let id = self.nodes.len() as u32;
        self.nodes.push(Node {
            parent: id,
            value: None,
            kind,
            opaque: false,
        });
        Ty::Var(id)
    }

    /// A variable for a type lowering has not decided either.
    fn fresh_opaque(&mut self) -> Ty {
        let t = self.fresh(Kind::Any);
        self.taint(&t);
        t
    }

    /// Mark every unsolved variable in `t` opaque: something the checker
    /// does not model constrains it.
    fn taint(&mut self, t: &Ty) {
        match self.shallow(t) {
            Ty::Var(r) => self.nodes[r as usize].opaque = true,
            Ty::List(e) | Ty::Option(e) | Ty::Array(e, _) | Ty::Chan(e) | Ty::Task(e) => {
                self.taint(&e)
            }
            Ty::Map(a, b) | Ty::Result(a, b) => {
                self.taint(&a);
                self.taint(&b);
            }
            Ty::Tuple(ts) => {
                for t in &ts {
                    self.taint(t);
                }
            }
            Ty::Fn(ps, r) => {
                for p in &ps {
                    self.taint(p);
                }
                self.taint(&r);
            }
            _ => {}
        }
    }

    fn find(&mut self, v: u32) -> u32 {
        let p = self.nodes[v as usize].parent;
        if p == v {
            return v;
        }
        let root = self.find(p);
        self.nodes[v as usize].parent = root;
        root
    }

    /// `t` with its outermost variable replaced by what it is bound to.
    fn shallow(&mut self, t: &Ty) -> Ty {
        match t {
            Ty::Var(v) => {
                let r = self.find(*v);
                match self.nodes[r as usize].value.clone() {
                    Some(bound) => self.shallow(&bound),
                    None => Ty::Var(r),
                }
            }
            other => other.clone(),
        }
    }

    /// `t` with every bound variable replaced; unbound literal variables
    /// take their default type.
    fn resolve(&mut self, t: &Ty, default_literals: bool) -> Ty {
        match self.shallow(t) {
            Ty::Var(r) => match (default_literals, self.nodes[r as usize].kind) {
                (true, Kind::Int) => Ty::Scalar(DType::I64),
                (true, Kind::Float) => Ty::Scalar(DType::F64),
                _ => Ty::Var(r),
            },
            Ty::List(e) => Ty::List(Box::new(self.resolve(&e, default_literals))),
            Ty::Map(k, v) => Ty::Map(
                Box::new(self.resolve(&k, default_literals)),
                Box::new(self.resolve(&v, default_literals)),
            ),
            Ty::Option(e) => Ty::Option(Box::new(self.resolve(&e, default_literals))),
            Ty::Result(a, b) => Ty::Result(
                Box::new(self.resolve(&a, default_literals)),
                Box::new(self.resolve(&b, default_literals)),
            ),
            Ty::Tuple(ts) => Ty::Tuple(
                ts.iter()
                    .map(|t| self.resolve(t, default_literals))
                    .collect(),
            ),
            Ty::Array(e, n) => Ty::Array(Box::new(self.resolve(&e, default_literals)), n),
            Ty::Chan(e) => Ty::Chan(Box::new(self.resolve(&e, default_literals))),
            Ty::Task(e) => Ty::Task(Box::new(self.resolve(&e, default_literals))),
            Ty::Fn(ps, r) => Ty::Fn(
                ps.iter()
                    .map(|t| self.resolve(t, default_literals))
                    .collect(),
                Box::new(self.resolve(&r, default_literals)),
            ),
            other => other,
        }
    }

    fn occurs(&mut self, v: u32, t: &Ty) -> bool {
        match self.shallow(t) {
            Ty::Var(r) => r == v,
            Ty::List(e) | Ty::Option(e) | Ty::Array(e, _) | Ty::Chan(e) | Ty::Task(e) => {
                self.occurs(v, &e)
            }
            Ty::Map(a, b) | Ty::Result(a, b) => self.occurs(v, &a) || self.occurs(v, &b),
            Ty::Tuple(ts) => ts.iter().any(|t| self.occurs(v, t)),
            Ty::Fn(ps, r) => ps.iter().any(|t| self.occurs(v, t)) || self.occurs(v, &r),
            _ => false,
        }
    }

    // ── Unification ────────────────────────────────────────────────────────

    /// Make `found` and `expected` the same type. A definite mismatch is an
    /// error at `span`; anything involving `Unknown`, a type parameter, or a
    /// type the checker does not model agrees.
    fn unify(&mut self, found: &Ty, expected: &Ty, span: Span, why: Why) {
        if let Err((f, e)) = self.unify_inner(found, expected) {
            // What a `&mut T` parameter borrows must be a `T` exactly:
            // lowering's judgment, with its code.
            if matches!(why, Why::Argument)
                && matches!(self.shallow(expected), Ty::Other(IrType::MutRef(_)))
            {
                let (f, e) = (self.name(&f), self.name(&e));
                self.errors.push(
                    Diagnostic::error(format!("expected `&mut {e}`, found `&mut {f}`"))
                        .with_code("E0101")
                        .with_primary_span(
                            span.start.0,
                            span.end.0,
                            Some("the parameter changes this in place".into()),
                        ),
                );
                return;
            }
            self.mismatch(&f, &e, span, why);
        }
    }

    /// `unify` for a value `e` whose type is decided elsewhere: `because`
    /// points at where (an annotation, a return type, a parameter). An
    /// integer literal where a float is wanted gets the fix `1` -> `1.0`.
    fn expect(
        &mut self,
        e: &AstExpr,
        found: &Ty,
        expected: &Ty,
        why: Why,
        because: Option<(Span, String)>,
    ) {
        let before = self.errors.len();
        self.unify(found, expected, e.span(), why);
        if self.errors.len() == before {
            return;
        }
        let mut d = self.errors.pop().expect("an error was just pushed");
        if let Some((at, label)) = because {
            if at.end.0 > at.start.0 {
                d = d.with_secondary_span(at.start.0, at.end.0, Some(label));
            }
        }
        let literal = match e {
            AstExpr::IntLit { value, span } => Some((*value, *span, "")),
            AstExpr::UnaryOp {
                op: AstUnaryOp::Neg,
                expr,
                ..
            } => match expr.as_ref() {
                AstExpr::IntLit { value, span } => Some((*value, *span, "-")),
                _ => None,
            },
            _ => None,
        };
        let expected_r = self.resolve(expected, false);
        let found_r = self.resolve(found, true);
        if let (Some((value, at, sign)), Ty::Scalar(DType::F32 | DType::F64)) =
            (literal, &expected_r)
        {
            d = d.with_fix(crate::diagnostics::Fix::replace(
                format!("write it as a float: `{sign}{value}.0`"),
                at.start.0,
                at.end.0,
                format!("{value}.0"),
            ));
        } else if let (Ty::Scalar(f), Ty::Scalar(x)) = (&found_r, &expected_r) {
            // Between numeric types IRIS converts only when told: `x to T`.
            if f != x && *f != DType::Bool && *x != DType::Bool {
                let target = x.to_string();
                let sp = e.span();
                let simple = matches!(
                    e,
                    AstExpr::Ident(_)
                        | AstExpr::Call { .. }
                        | AstExpr::FieldAccess { .. }
                        | AstExpr::MethodCall { .. }
                );
                let (before, after) = if simple {
                    (String::new(), format!(" to {target}"))
                } else {
                    ("(".to_string(), format!(") to {target}"))
                };
                d = d.with_fix(crate::diagnostics::Fix {
                    message: format!("convert it with `to {target}`"),
                    edits: vec![
                        crate::diagnostics::Edit {
                            start: sp.start.0,
                            end: sp.start.0,
                            replacement: before,
                        },
                        crate::diagnostics::Edit {
                            start: sp.end.0,
                            end: sp.end.0,
                            replacement: after,
                        },
                    ],
                });
            }
        }
        self.errors.push(d);
    }

    /// What a value of type `t` is read and written as: a `&mut T` is its
    /// `T`. The checker compared the reference type loosely, so a field of a
    /// `&mut` record took a value of any type (`c.n = "x"` for an `i64`
    /// stored the text's address, #211).
    fn behind_mut(&mut self, t: Ty) -> Ty {
        match t {
            Ty::Other(IrType::MutRef(inner)) => {
                let inner = self.ty_from_ir(&inner);
                self.behind_mut(inner)
            }
            t => t,
        }
    }

    /// `infer` for a value being used (`behind_mut`).
    fn infer_value(&mut self, e: &AstExpr) -> Ty {
        let t = self.infer(e);
        match self.shallow(&t) {
            r @ Ty::Other(IrType::MutRef(_)) => self.behind_mut(r),
            _ => t,
        }
    }

    /// `resolve` for a value being used (`behind_mut`).
    fn resolve_value(&mut self, t: &Ty) -> Ty {
        let t = self.resolve(t, false);
        self.behind_mut(t)
    }

    /// A value of type `found` used where an `expected` is asked for. A
    /// record there becomes a trait object, and an array a list. One inside
    /// another value does not: an `option<A>` used as an `option<dyn N>` was
    /// read as if it held a trait object. What is written there out of its
    /// parts, as `some(a)`, is judged by them (`ask_for`).
    fn unify_inner(&mut self, found: &Ty, expected: &Ty) -> Result<(), (Ty, Ty)> {
        let f = self.shallow(found);
        let f = self.behind_mut(f);
        let e = self.shallow(expected);
        let e = self.behind_mut(e);
        match (&f, &e) {
            (Ty::Named(_), Ty::Dyn(_)) => Ok(()),
            (Ty::Array(x, _), Ty::List(y)) => match (self.shallow(x), self.shallow(y)) {
                (x @ Ty::Array(..), y @ Ty::List(_)) => self.unify_inner(&x, &y),
                (x, y) => self.same(&x, &y),
            }
            .map_err(|_| (f.clone(), e.clone())),
            _ => self.same(&f, &e),
        }
    }

    /// Makes two types one, or gives what differs.
    fn same(&mut self, a: &Ty, b: &Ty) -> Result<(), (Ty, Ty)> {
        let a = self.shallow(a);
        let a = self.behind_mut(a);
        let b = self.shallow(b);
        let b = self.behind_mut(b);
        match (&a, &b) {
            // Within a generic body a type parameter is one definite type:
            // a variable meeting it is that type (lowering substitutes it
            // per instance).
            (Ty::Var(x), Ty::Param(_)) | (Ty::Param(_), Ty::Var(x))
                if self.nodes[*x as usize].kind == Kind::Any =>
            {
                let p = if matches!(a, Ty::Param(_)) {
                    a.clone()
                } else {
                    b.clone()
                };
                self.nodes[*x as usize].value = Some(p);
                Ok(())
            }
            (Ty::Unknown | Ty::Param(_) | Ty::Other(_), other)
            | (other, Ty::Unknown | Ty::Param(_) | Ty::Other(_)) => {
                let other = other.clone();
                self.taint(&other);
                Ok(())
            }
            (Ty::Var(x), Ty::Var(y)) => {
                if x == y {
                    return Ok(());
                }
                let (kx, ky) = (self.nodes[*x as usize].kind, self.nodes[*y as usize].kind);
                let kind = match (kx, ky) {
                    (Kind::Any, k) | (k, Kind::Any) => k,
                    (Kind::Int, Kind::Int) => Kind::Int,
                    (Kind::Float, Kind::Float) => Kind::Float,
                    _ => return Err((a.clone(), b.clone())),
                };
                self.nodes[*x as usize].parent = *y;
                self.nodes[*y as usize].kind = kind;
                if self.nodes[*x as usize].opaque {
                    self.nodes[*y as usize].opaque = true;
                }
                Ok(())
            }
            (Ty::Var(x), t) | (t, Ty::Var(x)) => {
                let kind = self.nodes[*x as usize].kind;
                let fits = match (kind, t) {
                    (Kind::Any, _) => true,
                    (Kind::Int, Ty::Scalar(d)) => is_int(*d),
                    (Kind::Float, Ty::Scalar(d)) => matches!(d, DType::F32 | DType::F64),
                    _ => false,
                };
                if !fits {
                    return Err((a.clone(), b.clone()));
                }
                if self.occurs(*x, t) {
                    return Ok(());
                }
                self.nodes[*x as usize].value = Some(t.clone());
                if self.nodes[*x as usize].opaque {
                    let t = t.clone();
                    self.taint(&t);
                }
                Ok(())
            }
            (Ty::Scalar(x), Ty::Scalar(y)) if x == y => Ok(()),
            (Ty::Str, Ty::Str) => Ok(()),
            (Ty::Named(x), Ty::Named(y)) => {
                if x == y || loose_named(x, y, &self.reg.module.generic_struct_names) {
                    Ok(())
                } else {
                    Err((a.clone(), b.clone()))
                }
            }
            (Ty::Dyn(x), Ty::Dyn(y)) => {
                if x == y {
                    Ok(())
                } else {
                    Err((a.clone(), b.clone()))
                }
            }
            (Ty::List(x), Ty::List(y))
            | (Ty::Option(x), Ty::Option(y))
            | (Ty::Chan(x), Ty::Chan(y))
            | (Ty::Task(x), Ty::Task(y)) => self.same(x, y).map_err(|_| (a.clone(), b.clone())),
            (Ty::Array(x, n), Ty::Array(y, m)) => {
                if n != m {
                    return Err((a.clone(), b.clone()));
                }
                self.same(x, y).map_err(|_| (a.clone(), b.clone()))
            }
            (Ty::Map(k1, v1), Ty::Map(k2, v2)) | (Ty::Result(k1, v1), Ty::Result(k2, v2)) => {
                self.same(k1, k2).map_err(|_| (a.clone(), b.clone()))?;
                self.same(v1, v2).map_err(|_| (a.clone(), b.clone()))
            }
            (Ty::Tuple(xs), Ty::Tuple(ys)) => {
                if xs.len() != ys.len() {
                    return Err((a.clone(), b.clone()));
                }
                for (x, y) in xs.iter().zip(ys.iter()) {
                    self.same(x, y).map_err(|_| (a.clone(), b.clone()))?;
                }
                Ok(())
            }
            (Ty::Fn(p1, r1), Ty::Fn(p2, r2)) => {
                // Signatures recorded without parameters (`fn_sigs`) agree
                // with any parameter list.
                if p1.len() == p2.len() {
                    for (x, y) in p1.iter().zip(p2.iter()) {
                        self.same(x, y).map_err(|_| (a.clone(), b.clone()))?;
                    }
                }
                self.same(r1, r2).map_err(|_| (a.clone(), b.clone()))
            }
            _ => Err((a.clone(), b.clone())),
        }
    }

    fn mismatch(&mut self, found: &Ty, expected: &Ty, span: Span, why: Why) {
        let f = self.resolve(found, false);
        let e = self.resolve(expected, false);
        // An integer literal where a float is declared: lowering accepts it
        // (without converting); keep it apart from real errors.
        let literal = |t: &Ty, nodes: &[Node]| matches!(t, Ty::Var(v) if nodes[*v as usize].kind == Kind::Int);
        let (fs, es) = (self.name(&f), self.name(&e));
        let float_expected = matches!(e, Ty::Scalar(DType::F32 | DType::F64));
        if literal(&f, &self.nodes) && float_expected {
            self.errors.push(
                Diagnostic::error(format!("expected `{es}`, found an integer"))
                    .with_code("E0202")
                    .with_primary_span(span.start.0, span.end.0, None)
                    .with_note("IRIS does not convert between types implicitly"),
            );
            return;
        }
        let (code, message) = match why {
            Why::Return => (
                "E0209",
                format!(
                    "`{}` returns `{es}`, but this value is `{fs}`",
                    self.fn_name
                ),
            ),
            Why::Closure => (
                "E0209",
                format!("this closure returns `{es}`, but this value is `{fs}`"),
            ),
            Why::Handler => (
                "E0209",
                format!(
                    "`{}` gives `{es}`, but this handler answers it with `{fs}`",
                    self.answering.as_deref().unwrap_or("this operation")
                ),
            ),
            Why::Branch => (
                "E0208",
                format!("this is `{fs}`, but the other branch is `{es}`"),
            ),
            Why::Argument => (
                "E0110",
                format!("this argument is `{fs}`, but the parameter is `{es}`"),
            ),
            Why::Operand => ("E0101", format!("cannot combine `{fs}` and `{es}`")),
            Why::Condition => (
                "E0202",
                format!("a condition must be `bool`, but this is `{fs}`"),
            ),
            Why::Annotation => (
                "E0202",
                format!("mismatched types: expected `{es}`, found `{fs}`"),
            ),
            Why::Assignment => (
                "E0202",
                format!("cannot assign `{fs}` to a variable of type `{es}`"),
            ),
            Why::Element => (
                "E0202",
                format!("this element is `{fs}`, but the others are `{es}`"),
            ),
            Why::Field => (
                "E0202",
                format!("this field is `{es}`, but the value is `{fs}`"),
            ),
        };
        self.errors.push(
            Diagnostic::error(message)
                .with_code(code)
                .with_primary_span(span.start.0, span.end.0, None),
        );
    }

    /// A type as the programmer writes it.
    fn name(&mut self, t: &Ty) -> String {
        match self.resolve(t, false) {
            Ty::Var(v) => match self.nodes[v as usize].kind {
                Kind::Int => "integer".into(),
                Kind::Float => "float".into(),
                Kind::Any => "_".into(),
            },
            Ty::Unknown => "_".into(),
            Ty::Scalar(d) => d.to_string(),
            Ty::Str => "str".into(),
            Ty::Named(n) => super::hints::named_type(&n),
            Ty::Param(n) => n,
            Ty::Dyn(n) => format!("dyn {}", n.rsplit("__").next().unwrap_or(&n)),
            Ty::List(e) => format!("list<{}>", self.name(&e)),
            Ty::Map(k, v) => format!("map<{}, {}>", self.name(&k), self.name(&v)),
            Ty::Option(e) => format!("option<{}>", self.name(&e)),
            Ty::Result(a, b) => format!("result<{}, {}>", self.name(&a), self.name(&b)),
            Ty::Tuple(ts) => format!(
                "({})",
                ts.iter()
                    .map(|t| self.name(t))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Ty::Array(e, n) => format!("[{}; {n}]", self.name(&e)),
            Ty::Chan(e) => format!("chan<{}>", self.name(&e)),
            Ty::Task(e) => format!("task<{}>", self.name(&e)),
            Ty::Fn(ps, r) => format!(
                "({}) -> {}",
                ps.iter()
                    .map(|t| self.name(t))
                    .collect::<Vec<_>>()
                    .join(", "),
                self.name(&r)
            ),
            Ty::Other(ir) => crate::lower::hints::type_name(&ir),
        }
    }

    /// The type of a value that is `a` or `b`, once unified: each part from
    /// whichever side has it, where the other's is unmodelled (`Unknown`)
    /// -- so `if c { some(f(x)) } else { none }`, with `f` unmodelled, is
    /// still `option<_>` with the `none`'s element, which the context (a
    /// return type, an annotation) then decides.
    fn join(&mut self, a: &Ty, b: &Ty) -> Ty {
        match (self.shallow(a), self.shallow(b)) {
            (Ty::Unknown | Ty::Other(_), other) | (other, Ty::Unknown | Ty::Other(_))
                if !matches!(other, Ty::Unknown) =>
            {
                other
            }
            (Ty::List(x), Ty::List(y)) => Ty::List(Box::new(self.join(&x, &y))),
            (Ty::Option(x), Ty::Option(y)) => Ty::Option(Box::new(self.join(&x, &y))),
            (Ty::Chan(x), Ty::Chan(y)) => Ty::Chan(Box::new(self.join(&x, &y))),
            (Ty::Task(x), Ty::Task(y)) => Ty::Task(Box::new(self.join(&x, &y))),
            (Ty::Map(k1, v1), Ty::Map(k2, v2)) => {
                Ty::Map(Box::new(self.join(&k1, &k2)), Box::new(self.join(&v1, &v2)))
            }
            (Ty::Result(o1, e1), Ty::Result(o2, e2)) => {
                Ty::Result(Box::new(self.join(&o1, &o2)), Box::new(self.join(&e1, &e2)))
            }
            (Ty::Tuple(xs), Ty::Tuple(ys)) if xs.len() == ys.len() => Ty::Tuple(
                xs.iter()
                    .zip(ys.iter())
                    .map(|(x, y)| self.join(x, y))
                    .collect(),
            ),
            (x, _) => x,
        }
    }

    /// A `?` at `at` passing on an error of type `err` (`None`: an option's
    /// absence): to the enclosing `try`'s catch, which every `?` in it must
    /// agree on, or out of the function, which must return a result (an
    /// option) with that error.
    fn propagate(&mut self, err: Option<&Ty>, at: Span) {
        if let Some(top) = self.try_errs.last().cloned() {
            if let Some(e) = err {
                if self.unify_inner(e, &top).is_err() {
                    let (en, tn) = (self.name(e), self.name(&top));
                    self.errors.push(
                        Diagnostic::error(format!("this `?` passes on a `{en}`, but an earlier `?` in this `try` passes on a `{tn}`"))
                            .with_code("E0202")
                            .with_primary_span(at.start.0, at.end.0, None)
                            .with_note("the `catch` receives the error, so every `?` in its `try` must carry the same type"),
                    );
                }
            }
            return;
        }
        let Some(ret) = self.ret.clone() else { return };
        let fn_name = self.fn_name.clone();
        match (self.resolve(&ret, false), err) {
            // Not modelled here, or a lambda: lowering's to judge.
            (Ty::Unknown | Ty::Param(_) | Ty::Var(_) | Ty::Other(_), _) => {}
            (Ty::Result(_, re), Some(e)) => {
                if self.unify_inner(e, &re).is_err() {
                    let (en, rn) = (self.name(e), self.name(&re));
                    self.errors.push(
                        Diagnostic::error(format!("this `?` returns a `{en}` error from `{fn_name}`, whose errors are `{rn}`"))
                            .with_code("E0209")
                            .with_primary_span(at.start.0, at.end.0, None),
                    );
                }
            }
            (Ty::Option(_), None) => {}
            (r, _) => {
                let (rn, what) = (
                    self.name(&r),
                    if err.is_some() {
                        "a `result`"
                    } else {
                        "an `option`"
                    },
                );
                self.errors.push(
                    Diagnostic::error(format!("`?` returns early from `{fn_name}`, which returns `{rn}`: only a function returning {what} can"))
                        .with_code("E0202")
                        .with_primary_span(at.start.0, at.end.0, None)
                        .with_help("handle the value here with `when` or `??` and a default, or inside `try { ... } catch e { ... }`"),
                );
            }
        }
    }

    // ── Between `IrType` and `Ty` ──────────────────────────────────────────

    fn ty_from_ir(&mut self, t: &IrType) -> Ty {
        match t {
            IrType::Scalar(d) => Ty::Scalar(*d),
            IrType::Str => Ty::Str,
            IrType::Struct { name, .. } => {
                if self.type_params.contains(name) {
                    Ty::Param(name.clone())
                } else if name.is_empty() {
                    Ty::Unknown
                } else {
                    Ty::Named(name.clone())
                }
            }
            IrType::Enum { name, .. } => Ty::Named(name.clone()),
            IrType::TraitObject { name, .. } => Ty::Dyn(name.clone()),
            IrType::List(e) => Ty::List(Box::new(self.ty_from_ir(e))),
            IrType::Map(k, v) => {
                Ty::Map(Box::new(self.ty_from_ir(k)), Box::new(self.ty_from_ir(v)))
            }
            IrType::Option(e) => Ty::Option(Box::new(self.ty_from_ir(e))),
            IrType::ResultType(a, b) => {
                Ty::Result(Box::new(self.ty_from_ir(a)), Box::new(self.ty_from_ir(b)))
            }
            IrType::Tuple(ts) if ts.is_empty() => Ty::Named("unit".to_owned()),
            IrType::Tuple(ts) => Ty::Tuple(ts.iter().map(|t| self.ty_from_ir(t)).collect()),
            IrType::Array { elem, len } => Ty::Array(Box::new(self.ty_from_ir(elem)), *len),
            IrType::Chan(e) => Ty::Chan(Box::new(self.ty_from_ir(e))),
            IrType::Task(e) => Ty::Task(Box::new(self.ty_from_ir(e))),
            IrType::Fn { params, ret } => Ty::Fn(
                params.iter().map(|t| self.ty_from_ir(t)).collect(),
                Box::new(self.ty_from_ir(ret)),
            ),
            other => Ty::Other(other.clone()),
        }
    }

    /// The `IrType` of `t`, if nothing in it is unknown.
    fn ty_to_ir(&mut self, t: &Ty) -> Option<IrType> {
        self.hint_of(t).known()
    }

    /// `t` for a builtin's argument judgment (`map_keys_diag`,
    /// `deque_arg_diag`): `Infer` while it is still a variable, which
    /// `ty_to_ir` would default to `i64` (an unannotated closure parameter
    /// is one until its uses are seen).
    fn ir_for_judgment(&mut self, t: &Ty) -> IrType {
        match self.shallow(t) {
            Ty::Var(_) => IrType::Infer,
            _ => self.ty_to_ir(t).unwrap_or(IrType::Infer),
        }
    }

    /// The checker's type for a runtime builtin's parameter, or `None` for
    /// one judged on the lowered type (`RtParam::fits`). A container's
    /// element is left open: the builtin reads any.
    fn runtime_param_ty(&mut self, p: super::RtParam) -> Option<Ty> {
        use super::RtParam;
        Some(match p {
            RtParam::I64 => Ty::Scalar(DType::I64),
            RtParam::F64 => Ty::Scalar(DType::F64),
            RtParam::Str => Ty::Str,
            RtParam::IntList => Ty::List(Box::new(Ty::Scalar(DType::I64))),
            RtParam::List => Ty::List(Box::new(self.fresh(Kind::Any))),
            RtParam::Chan => Ty::Chan(Box::new(self.fresh(Kind::Any))),
            RtParam::Task => Ty::Task(Box::new(self.fresh(Kind::Any))),
            RtParam::Any => self.fresh_opaque(),
            RtParam::Weak
            | RtParam::Tensor
            | RtParam::Word
            | RtParam::Num
            | RtParam::Float
            | RtParam::IntOrBool
            | RtParam::Elements
            | RtParam::Sparse
            | RtParam::Group
            | RtParam::Function => return None,
        })
    }

    /// What lowering learns of `t`: a part the checker could not type is
    /// `Open` (lowering's own typing decides it); a part nothing in the
    /// program constrains at all is `i64`, the documented default for parts
    /// no read observes (a read of a wholly unknown value is E0207); a
    /// generic body's parameter is `Param`, which lowering substitutes per
    /// instance.
    fn hint_of(&mut self, t: &Ty) -> Hint {
        let h = match self.resolve(t, true) {
            Ty::Var(r) => {
                let node = &self.nodes[r as usize];
                if node.opaque || node.kind != Kind::Any {
                    Hint::Open
                } else {
                    Hint::Known(IrType::Scalar(DType::I64))
                }
            }
            Ty::Unknown => Hint::Open,
            Ty::Param(n) => Hint::Param(n),
            Ty::Scalar(d) => Hint::Known(IrType::Scalar(d)),
            Ty::Str => Hint::Known(IrType::Str),
            // The registered types, fields and methods included: lowering
            // compares them whole.
            Ty::Named(n) if n == "unit" => Hint::Known(super::types::unit_type()),
            Ty::Named(n) => {
                if let Some(variants) = self.reg.module.enum_def(&n) {
                    Hint::Known(IrType::Enum {
                        name: n.clone(),
                        variants: variants.clone(),
                    })
                } else if let Some(fields) = self.reg.module.struct_def(&n) {
                    Hint::Known(IrType::Struct {
                        name: n.clone(),
                        fields: fields.clone().into(),
                    })
                } else {
                    Hint::Open
                }
            }
            Ty::Dyn(n) => match self.reg.module.trait_def(&n) {
                Some(methods) => Hint::Known(IrType::TraitObject {
                    name: n.clone(),
                    methods: methods.clone(),
                }),
                None => Hint::Open,
            },
            Ty::List(e) => Hint::List(Box::new(self.hint_of(&e))),
            Ty::Map(k, v) => Hint::Map(Box::new(self.hint_of(&k)), Box::new(self.hint_of(&v))),
            Ty::Option(e) => Hint::Option(Box::new(self.hint_of(&e))),
            Ty::Result(a, b) => {
                Hint::Result(Box::new(self.hint_of(&a)), Box::new(self.hint_of(&b)))
            }
            Ty::Tuple(ts) => Hint::Tuple(ts.iter().map(|t| self.hint_of(t)).collect()),
            Ty::Array(e, n) => Hint::Array(Box::new(self.hint_of(&e)), n),
            Ty::Chan(e) => Hint::Chan(Box::new(self.hint_of(&e))),
            Ty::Task(e) => Hint::Task(Box::new(self.hint_of(&e))),
            Ty::Fn(ps, r) => Hint::Fn(
                ps.iter().map(|t| self.hint_of(t)).collect(),
                Box::new(self.hint_of(&r)),
            ),
            Ty::Other(ir) => Hint::Known(ir),
        };
        h.normalized()
    }

    /// An annotation, as lowering reads it.
    fn ast_ty(&mut self, t: &AstType) -> Ty {
        if let AstType::Named(n, _) = t {
            if self.type_params.contains(n) {
                return Ty::Param(n.clone());
            }
            if n == "Infer" {
                return self.fresh_opaque();
            }
        }
        if self.mentions_type_param(t) {
            // `option<T>`: the structure, with `T` the parameter.
            let subs: HashMap<String, Ty> = self
                .type_params
                .iter()
                .map(|p| (p.clone(), Ty::Param(p.clone())))
                .collect();
            return self.ast_ty_subst(t, &subs).unwrap_or(Ty::Unknown);
        }
        // A type lowering will reject (it reports why) agrees with everything.
        match super::lower_type_with_structs(t, self.reg.module) {
            Ok(IrType::Infer) | Err(_) => Ty::Unknown,
            Ok(ir) => self.ty_from_ir(&ir),
        }
    }

    fn mentions_type_param(&self, t: &AstType) -> bool {
        match t {
            AstType::Named(n, _) => self.type_params.contains(n),
            AstType::Generic { name, args, .. } => {
                self.type_params.contains(name) || args.iter().any(|a| self.mentions_type_param(a))
            }
            AstType::Tuple(ts, _) => ts.iter().any(|a| self.mentions_type_param(a)),
            AstType::Option(e, _)
            | AstType::List(e, _)
            | AstType::Chan(e, _)
            | AstType::Atomic(e, _)
            | AstType::Mutex(e, _)
            | AstType::Grad(e, _)
            | AstType::Sparse(e, _)
            | AstType::WeakRef(e, _)
            | AstType::Ref(e, _)
            | AstType::RefMut(e, _)
            | AstType::Slice(e, _) => self.mentions_type_param(e),
            AstType::Array { elem, len_expr, .. } => {
                self.mentions_type_param(elem)
                    || len_expr
                        .as_ref()
                        .is_some_and(|e| self.type_params.iter().any(|p| expr_mentions(e, p)))
            }
            AstType::Result(a, b, _) | AstType::Map(a, b, _) => {
                self.mentions_type_param(a) || self.mentions_type_param(b)
            }
            AstType::Fn { params, ret, .. } => {
                params.iter().any(|a| self.mentions_type_param(a)) || self.mentions_type_param(ret)
            }
            _ => false,
        }
    }

    // ── Names ──────────────────────────────────────────────────────────────

    fn local(&self, name: &str) -> Option<&Local> {
        self.scopes.iter().rev().find_map(|s| s.get(name))
    }

    fn lookup_local(&self, name: &str) -> Option<Ty> {
        self.local(name).map(|l| l.ty.clone())
    }

    fn bind(&mut self, name: &str, t: Ty) {
        self.bind_local(name, t.into());
    }

    /// Bind `name`, written at `at`.
    fn bind_at(&mut self, at: Span, name: &str, t: Ty) {
        self.keep_local(at, name, &t);
        self.bind(name, t);
    }

    fn keep_local(&mut self, at: Span, name: &str, t: &Ty) {
        if let Some(locals) = &mut self.locals {
            locals.push((at.start.0, name.to_string(), t.clone()));
        }
    }

    fn bind_local(&mut self, name: &str, l: Local) {
        if let Some(s) = self.scopes.last_mut() {
            s.insert(name.to_string(), l);
        }
    }

    /// Bind parameter `index` of `callee`.
    fn bind_param(&mut self, callee: &Callee, index: usize, name: &str, ast: &AstType, ty: Ty) {
        let takes = takes(ast);
        self.bind_local(
            name,
            Local {
                slot: (takes != Takes::Ref || is_callback(ast)).then(|| Slot {
                    callee: callee.clone(),
                    index,
                }),
                mut_ref: takes == Takes::MutRef,
                ..ty.into()
            },
        );
    }

    // ── Changes to parameters (`lost_writes`) ───────────────────────────────

    /// The local `e` is stored in. Not through a list or a map: those are
    /// shared, so a change inside one is not a change of the local.
    fn place(&mut self, e: &AstExpr) -> Option<Place> {
        match e {
            AstExpr::Ident(id) => {
                let local = self.local(&id.name)?.clone();
                Some(Place {
                    root: id.span,
                    ty: local.ty.clone(),
                    local,
                    whole: true,
                })
            }
            AstExpr::FieldAccess { base, field, .. } => {
                let p = self.place(base)?;
                let ty = match self.resolve_value(&p.ty) {
                    Ty::Named(n) if !self.reg.module.generic_struct_names.contains(&n) => self
                        .reg
                        .module
                        .struct_def(&n)
                        .and_then(|d| d.iter().find(|(f, _)| f == field))
                        .map(|(_, t)| t.clone())
                        .map(|t| self.ty_from_ir(&t))
                        .unwrap_or(Ty::Unknown),
                    _ => Ty::Unknown,
                };
                Some(Place {
                    ty,
                    whole: false,
                    ..p
                })
            }
            AstExpr::TupleIndex { base, index, .. } => {
                let p = self.place(base)?;
                let of = self.resolve_value(&p.ty);
                let ty = self.part_at(&of, *index).unwrap_or(Ty::Unknown);
                Some(Place {
                    ty,
                    whole: false,
                    ..p
                })
            }
            AstExpr::Index { base, .. } => {
                let p = self.place(base)?;
                match self.resolve_value(&p.ty) {
                    Ty::Array(elem, _) => Some(Place {
                        ty: *elem,
                        whole: false,
                        ..p
                    }),
                    _ => None,
                }
            }
            AstExpr::Deref { expr, .. } | AstExpr::Unsafe { body: expr, .. } => self.place(expr),
            _ => None,
        }
    }

    /// The type of part `index` of an `of`: an element of a tuple, or the
    /// payload of a variant (`payload_index`).
    fn part_at(&mut self, of: &Ty, index: usize) -> Option<Ty> {
        match (of, crate::parser::ast::payload_of(index)) {
            (Ty::Tuple(ts), None) => ts.get(index).cloned(),
            (Ty::Option(inner), Some((1, 0))) => Some((**inner).clone()),
            (Ty::Result(ok, _), Some((0, 0))) => Some((**ok).clone()),
            (Ty::Result(_, err), Some((1, 0))) => Some((**err).clone()),
            (Ty::Named(choice), Some((variant, field))) => {
                let fields = self.reg.module.enum_variant_fields(choice)?;
                let ty = fields.get(variant)?.get(field)?.clone();
                Some(self.ty_from_ir(&ty))
            }
            _ => None,
        }
    }

    /// This use of a parameter's name is not a read of its value.
    fn not_a_read(&mut self, p: &Place) {
        self.not_reads.insert((p.root.start.0, p.root.end.0));
    }

    /// `target = value` changes the parameter `target` is part of.
    fn note_assignment(&mut self, target: &AstExpr, value: &AstExpr) {
        self.assigning = None;
        let Some(p) = self.place(target) else {
            return;
        };
        let Some(slot) = p.local.slot.clone() else {
            return;
        };
        // `r = other` for `val r = &mut c` gives the name another value.
        if p.local.alias && matches!(target, AstExpr::Ident(_)) {
            return;
        }
        self.writes.assign(&slot);
        // A call in the value may do anything with what it is given.
        let mut calls = false;
        crate::pass::lint::walk_expr_tree(value, &mut |e: &AstExpr| {
            calls |= matches!(e, AstExpr::Call { .. } | AstExpr::MethodCall { .. })
        });
        if !calls {
            self.assigning = Some(slot);
        }
    }

    /// `e` is given to the parameters `to`: one, or for a `dyn Trait` method
    /// each implementation's. `receiver` when it is a method's `self`, which
    /// is borrowed without writing `&mut`.
    fn note_argument(
        &mut self,
        e: &AstExpr,
        to: &[(Param, Takes)],
        receiver: bool,
        callbacks: std::ops::Range<usize>,
    ) {
        if to.is_empty() {
            return;
        }
        let by_value: Vec<Param> = to
            .iter()
            .filter(|(_, t)| *t == Takes::Value)
            .map(|(p, _)| p.clone())
            .collect();
        let (place, written) = match e {
            AstExpr::RefMut { expr, .. } => (self.place(expr), true),
            _ => (self.place(e), false),
        };
        if written || place.as_ref().is_some_and(|p| p.whole && p.local.mut_ref) {
            if !by_value.is_empty() {
                self.writes.lend(Lent {
                    to: by_value.clone(),
                    at: e.span(),
                    written,
                    callbacks,
                });
            }
            // The loss, if any, is this call's; the caller's own caller is
            // not told again.
            if !by_value.is_empty() {
                return;
            }
        }
        let Some(p) = place else {
            return;
        };
        let Some(slot) = p.local.slot.clone() else {
            return;
        };
        if !(p.whole || written || receiver && by_value.is_empty()) {
            return;
        }
        self.not_a_read(&p);
        for (param, takes) in to {
            self.writes.pass(&slot, param, *takes);
        }
    }

    /// Parameter `index` of `decl`, called as `shown`. `full` is its mangled
    /// name, which says which file declares it.
    fn param_at(
        &self,
        decl: &AstFunction,
        full: &str,
        shown: &str,
        index: usize,
    ) -> Option<(Param, Takes)> {
        let p = decl.params.get(index)?;
        let here = super::declaring_module(full) == self.fn_module;
        Some((
            Param {
                slot: Slot {
                    callee: Callee::of(decl),
                    index,
                },
                shown: shown.to_string(),
                name: p.name.name.clone(),
                declared: here.then(|| p.name.span.merge(p.ty.span())),
            },
            takes(&p.ty),
        ))
    }

    /// The body of a literal callback is checked after its enclosing call.
    /// Use the same identity here as when checking that body.
    fn callback_params(&self, arg: &AstExpr) -> Option<Vec<(Param, Takes)>> {
        match arg {
            AstExpr::Ref { expr, .. } | AstExpr::RefMut { expr, .. } => self.callback_params(expr),
            AstExpr::Lambda { params, span, .. } => {
                let callee = Callee::closure(*span, self.fn_module.as_deref());
                Some(closure_params(&callee, params))
            }
            AstExpr::Ident(id) => {
                if let Some(local) = self.local(&id.name) {
                    let mut ps = local.callable.clone()?;
                    for (p, _) in &mut ps {
                        p.shown.clone_from(&id.name);
                    }
                    return Some(ps);
                }
                let full = self.resolve_name(&id.name);
                let decl = self.fn_decl(&full)?;
                (0..decl.params.len())
                    .map(|i| self.param_at(&decl, &full, &id.name, i))
                    .collect()
            }
            _ => None,
        }
    }

    /// What a call gives each parameter of `decls` (`note_argument`): the
    /// function called, or every implementation of a trait's method. `skip`
    /// is 1 for a method, whose `self` is not among the arguments.
    fn note_arguments(
        &mut self,
        decls: &[(AstFunction, String)],
        shown: &str,
        skip: usize,
        args: &[AstExpr],
        named: &[(String, AstExpr)],
    ) {
        // A `..` splat leaves the positions to lowering.
        if decls.is_empty() || args.iter().any(|a| matches!(a, AstExpr::Splat { .. })) {
            return;
        }
        let mut callbacks = Vec::new();
        for (decl, _) in decls {
            for (index, p) in decl.params.iter().enumerate().skip(skip) {
                if !is_callback(&p.ty) {
                    continue;
                }
                let arg = args.get(index - skip).or_else(|| {
                    named
                        .iter()
                        .find(|(n, _)| *n == p.name.name)
                        .map(|(_, a)| a)
                });
                if let Some(params) = arg.and_then(|a| self.callback_params(a)) {
                    callbacks.push(Callback {
                        slot: Slot {
                            callee: Callee::of(decl),
                            index,
                        },
                        params,
                    });
                }
            }
        }
        let callbacks = self.writes.callbacks(callbacks);
        for (i, a) in args.iter().enumerate() {
            let to: Vec<_> = decls
                .iter()
                .filter_map(|(d, full)| self.param_at(d, full, shown, i + skip))
                .collect();
            self.note_argument(a, &to, false, callbacks.clone());
        }
        for (name, a) in named {
            let to: Vec<_> = decls
                .iter()
                .filter_map(|(d, full)| {
                    let i = d.params.iter().position(|p| p.name.name == *name)?;
                    self.param_at(d, full, shown, i)
                })
                .collect();
            self.note_argument(a, &to, false, callbacks.clone());
        }
    }

    /// The declaration of the function `resolved`, generic or not.
    fn fn_decl(&self, resolved: &str) -> Option<AstFunction> {
        self.reg
            .generic_fns
            .get(resolved)
            .cloned()
            .or_else(|| super::CURRENT_FN_ASTS.with(|m| m.borrow().get(resolved).cloned()))
    }

    /// The declarations `base.method(..)` can reach for a `base` of type
    /// `b`, with their full names: an inherent method, the trait method the
    /// type implements, every implementation for a trait object or a type
    /// parameter, or a function whose first parameter takes the receiver.
    fn method_decls(&mut self, b: &Ty, method: &str) -> Vec<(AstFunction, String)> {
        let find = |mangled: &str| {
            super::CURRENT_METHOD_ASTS
                .with(|m| m.borrow().get(mangled).cloned())
                .map(|d| (d, mangled.to_string()))
        };
        let named = |t: &IrType, n: &str| matches!(t, IrType::Struct { name, .. } | IrType::Enum { name, .. } if name == n);
        let impls = self.reg.trait_dispatch.get(method);
        let found: Vec<_> = match b {
            Ty::Named(n) => find(&format!("{n}__{method}"))
                .or_else(|| {
                    impls?
                        .iter()
                        .find(|(t, _)| named(t, n))
                        .and_then(|(_, mangled)| find(mangled))
                })
                .into_iter()
                .collect(),
            Ty::Dyn(_) | Ty::Param(_) => impls
                .into_iter()
                .flatten()
                .filter_map(|(_, mangled)| find(mangled))
                .collect(),
            // A generic record is not modelled: its method is known when
            // only one method has the name.
            Ty::Unknown | Ty::Var(_) => super::CURRENT_METHOD_ASTS.with(|m| {
                let suffix = format!("__{method}");
                let m = m.borrow();
                let mut all = m.iter().filter(|(k, _)| k.ends_with(&suffix));
                match (all.next(), all.next()) {
                    (Some((k, d)), None) => vec![(d.clone(), k.clone())],
                    _ => Vec::new(),
                }
            }),
            _ => Vec::new(),
        };
        if !found.is_empty() || !matches!(b, Ty::Named(_) | Ty::Scalar(_)) {
            return found;
        }
        let resolved = self.resolve_name(method);
        self.fn_decl(&resolved)
            .map(|d| (d, resolved))
            .into_iter()
            .collect()
    }

    /// The calls whose change to an argument is lost, once every body is
    /// known: E0101.
    fn report_lost_writes(&mut self) {
        for l in self.writes.lost() {
            let (shown, name) = (&l.to.shown, &l.to.name);
            let what = match &l.through {
                None => format!("`{shown}` changes `{name}`, but takes it by value"),
                Some((f, _)) => {
                    format!("`{shown}` passes `{name}` on to `{f}`, which changes it, but takes it by value")
                }
            };
            let label = if l.written {
                "passed as `&mut`, but the parameter takes a value"
            } else {
                "this is a `&mut`, but the parameter takes a value"
            };
            let mut d = Diagnostic::error(format!("{what}: the change is lost"))
                .with_code("E0101")
                .with_primary_span(l.at.start.0, l.at.end.0, Some(label.into()));
            if let Some(at) = l.to.declared {
                d = d.with_secondary_span(
                    at.start.0,
                    at.end.0,
                    Some(format!("`{name}` is declared by value here")),
                );
            }
            let mut help = format!("declare `{name}` as `&mut` so the change reaches the caller");
            if let Some((f, inner)) = &l.through {
                if inner != name || f != shown {
                    help.push_str(&format!(" (and `{inner}` of `{f}`, if it takes a value)"));
                }
            }
            if l.written {
                help.push_str(", or pass the value without `&mut`");
            }
            self.errors.push(d.with_help(help));
        }
    }

    /// The name lowering resolves an unqualified function, constant or type
    /// name to (see `Lowerer::resolve_unqualified_name`).
    fn resolve_name(&self, name: &str) -> String {
        resolve_known_name(self.reg, name, &self.fn_full)
    }

    /// A name the program or the language knows as a value: a local in
    /// scope, a constant, a defined function, or a built-in. Judging which
    /// misspelling to suggest (`bool` for `boolean`).
    fn known_value_name(&self, name: &str) -> bool {
        self.scopes.iter().any(|s| s.contains_key(name))
            || self.reg.fn_sigs.contains_key(name)
            || self.reg.const_defs.contains_key(name)
            || self.reg.inferred_fns.contains(name)
            || is_builtin_value_name(name)
    }

    /// Whether a call of `name` reaches lowering's built-in dispatch (its
    /// special cases before the general function path), which the checker
    /// does not model.
    fn known_call_name(&self, name: &str) -> bool {
        is_builtin_call_name(name)
    }

    /// The declared types of a (possibly mangled) function's parameters --
    /// a `def`'s or an impl method's, `self` included for the latter. `[]`
    /// for one the registries do not type.
    fn params_of(&mut self, mangled: &str) -> Vec<Ty> {
        self.reg
            .fn_param_types
            .get(mangled)
            .or_else(|| self.reg.method_param_types.get(mangled))
            .map(|ps| ps.iter().map(|p| self.ty_from_ir(p)).collect())
            .unwrap_or_default()
    }

    /// The type of referring to a defined function without calling it: its
    /// signature. Parameters the registries do not type (a builtin's) are
    /// left out: a first-class use of `len` is unmodelled.
    fn fn_ty(&mut self, resolved: &str) -> Ty {
        let ps = self.params_of(resolved);
        let r = self
            .reg
            .fn_sigs
            .get(resolved)
            .cloned()
            .map(|r| self.ty_from_ir(&r))
            .unwrap_or(Ty::Unknown);
        Ty::Fn(ps, Box::new(r))
    }

    /// For each argument of a call of the function `full`, `shown` in the
    /// program, the index of the parameter it goes to; the last of them were
    /// given by `names`. `None` where that is not known: a callee without
    /// declared parameters, `..` arguments, or a call that does not fit,
    /// which is reported here.
    fn argument_slots(
        &mut self,
        full: &str,
        shown: &str,
        args: &[AstExpr],
        names: &[String],
        call: Span,
    ) -> Option<Vec<usize>> {
        let declared = self.reg.fn_param_names.get(full)?;
        let defaults = self.reg.fn_defaults.get(full);
        let params = Params {
            shown: &placed::written(shown),
            full: Some(full),
            names: declared.iter().map(String::as_str).collect(),
            optional: (0..declared.len())
                .map(|i| defaults.is_some_and(|d| matches!(d.get(i), Some(Some(_)))))
                .collect(),
        };
        let placed = slots_of(&params, args, names, call);
        self.reported(placed)?
    }

    /// What `judged` holds, its error reported.
    fn reported<T>(&mut self, judged: Result<T, placed::Refusal>) -> Option<T> {
        judged
            .map_err(|(code, diag)| self.errors.push(diag.with_code(code)))
            .ok()
    }

    /// Lowering's unknown-name error (§4.2), judged on this tree. `call`:
    /// the name is being called, so `range(a, b)` is rewritten to a range,
    /// and the module that defines it `pub` can be suggested.
    fn unknown_name(&self, name: &str, span: Span, call: Option<(Span, &[AstExpr])>) -> Diagnostic {
        let mut diag = Diagnostic::error(format!("cannot find `{name}` in this scope"))
            .with_primary_span(span.start.0, span.end.0, Some("not found".into()));

        if let (None, Some(owner)) = (call, self.impl_target.as_deref()) {
            let field = self
                .reg
                .module
                .struct_def(owner)
                .is_some_and(|fields| fields.iter().any(|(n, _)| n == name));
            if field || name == "this" {
                let replacement = if field {
                    format!("self.{name}")
                } else {
                    "self".to_owned()
                };
                let message = if self.local("self").is_some() {
                    format!("cannot find `{name}` in this scope, did you mean `{replacement}`?")
                } else {
                    format!("using `{replacement}` for `{name}` needs a `self` parameter in this method")
                };
                let mut diagnostic = Diagnostic::error(message)
                    .with_primary_span(span.start.0, span.end.0, None)
                    .with_code("E0100");
                if self.local("self").is_some() {
                    diagnostic = diagnostic.with_fix(Fix::replace(
                        format!("use `{replacement}`"),
                        span.start.0,
                        span.end.0,
                        replacement,
                    ));
                }
                return diagnostic;
            }
        }

        // `range(n)` and `range(a, b)` are `0..n` and `a..b`.
        if let (Some((call_span, args)), "range") = (call, name) {
            if (1..=2).contains(&args.len()) {
                let first = args[0].span();
                let last = args[args.len() - 1].span();
                let mut edits = vec![Edit {
                    start: call_span.start.0,
                    end: first.start.0,
                    replacement: if args.len() == 1 {
                        "0..".into()
                    } else {
                        String::new()
                    },
                }];
                if args.len() == 2 {
                    edits.push(Edit {
                        start: first.end.0,
                        end: last.start.0,
                        replacement: "..".into(),
                    });
                }
                edits.push(Edit {
                    start: last.end.0,
                    end: call_span.end.0,
                    replacement: String::new(),
                });
                return diag
                    .with_fix(Fix {
                        message: "IRIS writes a range as `start..end`".into(),
                        edits,
                    })
                    .with_code("E0100");
            }
        }
        // `to_i64(x)` and `int(x)` are `x to i64`.
        if let (Some((call_span, [_])), Some(ty)) = (call, super::hints::conversion(name)) {
            let edits = vec![
                Edit {
                    start: span.start.0,
                    end: span.end.0,
                    replacement: "(".into(),
                },
                Edit {
                    start: call_span.end.0,
                    end: call_span.end.0,
                    replacement: format!(" to {ty})"),
                },
            ];
            return diag
                .with_note("a `str` is read with `parse_i64` or `parse_f64`")
                .with_fix(Fix {
                    message: format!("a number is converted with `x to {ty}`"),
                    edits,
                })
                .with_code("E0100");
        }
        if let Some((replacement, why)) = super::hints::foreign_name(name, call.is_some()) {
            if self.known_value_name(replacement) {
                return diag
                    .with_note(why)
                    .with_fix(Fix::replace(
                        format!("use `{replacement}`"),
                        span.start.0,
                        span.end.0,
                        replacement,
                    ))
                    .with_code("E0100");
            }
        }
        let candidates: Vec<&str> = self
            .scopes
            .iter()
            .flat_map(|s| s.keys().map(|k| k.as_str()))
            .chain(self.reg.fn_sigs.keys().map(|s| s.as_str()))
            .chain(self.reg.const_defs.keys().map(|s| s.as_str()))
            .chain(crate::lsp::builtin_function_names().iter().copied())
            .collect();
        if let Some(near) = super::hints::closest(name, candidates) {
            return diag
                .with_fix(Fix::replace(
                    format!("did you mean `{near}`?"),
                    span.start.0,
                    span.end.0,
                    near,
                ))
                .with_code("E0100");
        }
        if call.is_some() {
            if let Some(module) = super::hints::module_exporting(name) {
                return diag
                    .with_note(format!("`{name}` is defined in `std.{module}`"))
                    .with_fix(Fix::insert(
                        format!("bring `std.{module}`"),
                        0,
                        format!("bring std.{module}\n"),
                    ))
                    .with_code("E0100");
            }
        }
        if let Some(module) = self.private_item_hint(name) {
            diag = diag.with_help(format!(
                "`{name}` is defined in module `{module}` but is not `pub`; add `pub` to its definition to use it here"
            ));
        } else if let Some(help) = dotted::method_hint(name) {
            diag = diag.with_help(help);
        }
        diag.with_code("E0100")
    }

    /// If `name` is unresolvable only because the matching item is not
    /// `pub`, the module that defines it (see lowering's `#13` hint).
    fn private_item_hint(&self, name: &str) -> Option<String> {
        let suffix = format!("__{name}");
        super::CURRENT_PRIVATE_ITEMS.with(|p| {
            p.borrow()
                .iter()
                .find(|m| m.ends_with(&suffix))
                .map(|m| m[..m.len() - suffix.len()].to_owned())
        })
    }

    /// Lowering's unknown and missing fields of a record literal (§4.2),
    /// judged on this tree: one field written that the record does not have
    /// (E0113), or one declared without a default and not written (E0114),
    /// with lowering's fixes.
    fn struct_literal_fields(
        &mut self,
        resolved: &str,
        declared: &[(String, IrType)],
        fields: &[(String, AstExpr)],
        field_spans: &[Span],
        has_spread: bool,
        span: Span,
    ) {
        let record = super::hints::record_name(resolved);
        // An instance has the defaults of its generic record.
        let generic = resolved.match_indices("__").map(|(i, _)| &resolved[..i]);
        let defaults_of = |name| self.reg.module.struct_defaults(name);
        let defaults = std::iter::once(resolved)
            .chain(generic.filter(|base| super::is_generic_record(base)))
            .find_map(defaults_of)
            .cloned();
        let has_default = |i: usize| {
            defaults
                .as_ref()
                .and_then(|d| d.get(i))
                .is_some_and(|d| d.is_some())
        };
        let missing: Vec<(usize, &(String, IrType))> = if has_spread {
            Vec::new()
        } else {
            declared
                .iter()
                .enumerate()
                .filter(|(i, (n, _))| !fields.iter().any(|(f, _)| f == n) && !has_default(*i))
                .collect()
        };
        let field_list = declared
            .iter()
            .map(|(n, _)| n.as_str())
            .collect::<Vec<_>>()
            .join(", ");

        if let Some((idx, (unknown, value))) = fields
            .iter()
            .enumerate()
            .find(|(_, (n, _))| !declared.iter().any(|(d, _)| d == n))
        {
            let at = field_spans
                .get(idx)
                .copied()
                .unwrap_or_else(|| value.span());
            let mut diag = Diagnostic::error(format!("`{record}` has no field `{unknown}`"))
                .with_primary_span(at.start.0, at.end.0, Some("unknown field".into()))
                .with_note(format!("`{record}` has fields: {field_list}"));
            // One field unknown and one missing: almost certainly a misspelling.
            let rename = if missing.len() == 1 {
                Some(missing[0].1 .0.clone())
            } else {
                super::hints::closest(unknown, missing.iter().map(|(_, (n, _))| n.as_str()))
            };
            if let (Some(to), Some(_)) = (rename, field_spans.get(idx)) {
                diag = diag.with_fix(Fix::replace(
                    format!("rename it to `{to}`"),
                    at.start.0,
                    at.end.0,
                    to,
                ));
            }
            self.errors.push(diag.with_code("E0113"));
            return;
        }

        if !missing.is_empty() {
            let names: Vec<String> = missing.iter().map(|(_, (n, _))| format!("`{n}`")).collect();
            let message = if names.len() == 1 {
                format!("missing field {} in `{record}`", names[0])
            } else {
                format!("missing fields {} in `{record}`", names.join(", "))
            };
            let mut diag =
                Diagnostic::error(message).with_primary_span(span.start.0, span.end.0, None);
            let fill: Option<Vec<String>> = missing
                .iter()
                .map(|(_, (n, ty))| super::hints::placeholder(ty).map(|v| format!("{n}: {v}")))
                .collect();
            if let Some(fill) = fill {
                let text = fill.join(", ");
                let fix = match fields.last() {
                    Some((_, last)) => Fix::insert(
                        format!("add {}", names.join(", ")),
                        last.span().end.0,
                        format!(", {text}"),
                    ),
                    None => Fix::insert(
                        format!("add {}", names.join(", ")),
                        span.end.0.saturating_sub(1),
                        format!(" {text} "),
                    ),
                };
                diag = diag.with_fix(fix);
            }
            self.errors.push(diag.with_code("E0114"));
        }
    }

    /// Lowering's no-such-field error on a field access into a record the
    /// registries type: the access ends at the field name, so the error
    /// points there (`p.z`, not `p`).
    fn no_such_field(
        &self,
        record: &str,
        field: &str,
        fields: &[(String, IrType)],
        at: Span,
    ) -> Diagnostic {
        let record = super::hints::record_name(record);
        let list = fields
            .iter()
            .map(|(n, _)| n.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let mut diag = Diagnostic::error(format!("`{record}` has no field `{field}`"))
            .with_primary_span(at.start.0, at.end.0, Some("unknown field".into()))
            .with_note(format!("`{record}` has fields: {list}"));
        if let Some(near) = super::hints::closest(field, fields.iter().map(|(n, _)| n.as_str())) {
            diag = diag.with_fix(Fix::replace(
                format!("did you mean `{near}`?"),
                at.start.0,
                at.end.0,
                near,
            ));
        }
        diag.with_code("E0113")
    }

    /// Each pattern of a `when` must fit the type of what is matched, and the
    /// arms together every value of it (E0210). An arm with a guard counts
    /// for none, unless the guard only tests patterns inside the arm's own.
    fn check_arms(&mut self, scrutinee: &AstExpr, arms: &[AstWhenArm], span: Span, ty: &Ty) {
        // `N` inside `some(N)` names the value, as it always has.
        let inner = matches!(scrutinee, AstExpr::Ident(id)
            if id.name.starts_with(crate::parser::PAYLOAD_PREFIX));
        let pats: Vec<(bool, Option<Pat>)> = arms
            .iter()
            .map(|arm| {
                let counts = arm.guard.is_none() || !arm.nested.is_empty();
                if let Some(name) = bare_value(&arm.pattern).filter(|_| !inner) {
                    if self.names_no_value(name, ty) {
                        let at = arm.pattern_span;
                        self.errors.push(
                            self.unknown_name(name, at, None).with_help(
                                "in a pattern, a name that begins with a capital letter is a variant or a constant; begin it with a small letter to name the value",
                            ),
                        );
                        return (counts, None);
                    }
                }
                (counts, self.pattern(&arm.pattern, ty, arm))
            })
            .collect();
        self.note_payloads(scrutinee, arms);
        // Nothing is said of what is not known.
        let Some(rows) = pats
            .into_iter()
            .filter(|(counts, _)| *counts)
            .map(|(_, pat)| pat)
            .collect::<Option<Vec<Pat>>>()
        else {
            return;
        };
        if arms.is_empty() {
            return;
        }
        let Some(missing) = coverage::missing(rows, ty, &mut |ty| self.shape(ty)) else {
            return;
        };
        // A nested pattern becomes an inner `when` with no keyword of its
        // own. Its synthetic scrutinee carries the original pattern's span.
        let at = match scrutinee {
            AstExpr::Ident(id) if id.name.starts_with(crate::parser::PAYLOAD_PREFIX) => id.span,
            _ => Span::new(span.start.0, (span.start.0 + 4).min(span.end.0)),
        };
        let values: Vec<String> = missing
            .values
            .iter()
            .map(|v| format!("`{}`", self.written_whole(scrutinee, v)))
            .collect();
        let example = if missing.example { ", for example" } else { "" };
        self.errors.push(
            Diagnostic::error(format!(
                "this `when` does not handle {}{example}",
                values.join(", ")
            ))
            .with_help("add an arm for each, or a `_ =>` arm for the rest")
            .with_primary_span(at.start.0, at.end.0, None)
            .with_code("E0210"),
        );
    }

    fn note_payloads(&mut self, scrutinee: &AstExpr, arms: &[AstWhenArm]) {
        use AstWhenPattern as P;
        let outer = match scrutinee {
            AstExpr::Ident(id) if self.held.contains_key(&id.name) => Some(id.name.clone()),
            _ => None,
        };
        for arm in arms {
            let mut pattern = &arm.pattern;
            while let P::Binding { pattern: inner, .. } = pattern {
                pattern = inner;
            }
            let (case, names) = match pattern {
                P::OptionSome { binding } => ("some".to_string(), binding.as_slice()),
                P::ResultOk { binding } => ("ok".to_string(), binding.as_slice()),
                P::ResultErr { binding } => ("err".to_string(), binding.as_slice()),
                P::EnumVariant {
                    enum_name,
                    variant_name,
                    bindings,
                } => {
                    let written = match enum_name.is_empty() {
                        true => variant_name.clone(),
                        false => format!("{}.{variant_name}", enum_name.replace("__", ".")),
                    };
                    (written, bindings.as_slice())
                }
                _ => continue,
            };
            for (at, name) in names.iter().enumerate() {
                if name.starts_with(crate::parser::PAYLOAD_PREFIX) {
                    let held = Held {
                        case: case.clone(),
                        at,
                        width: names.len(),
                        outer: outer.clone(),
                    };
                    self.held.insert(name.clone(), held);
                }
            }
        }
    }

    /// `value`, left out by a `when` on `scrutinee`, as the program would
    /// write it: `some(none)`, where `scrutinee` is what a `some(..)` holds.
    fn written_whole(&self, scrutinee: &AstExpr, value: &coverage::Value) -> String {
        let name = |e: &AstExpr| match e {
            AstExpr::Ident(id) if self.held.contains_key(&id.name) => Some(id.name.clone()),
            _ => None,
        };
        let mut parts: Vec<(String, String)> = match scrutinee {
            AstExpr::Tuple { elements, .. } => elements
                .iter()
                .filter_map(name)
                .zip(value.parts.iter().cloned())
                .collect(),
            one => name(one)
                .map(|n| (n, value.text.clone()))
                .into_iter()
                .collect(),
        };
        let mut text = value.text.clone();
        while let Some(held) = parts.first().and_then(|(n, _)| self.held.get(n)) {
            let mut whole = vec!["_".to_string(); held.width];
            for (name, part) in &parts {
                if let Some(h) = self.held.get(name) {
                    whole[h.at] = part.clone();
                }
            }
            text = format!("{}({})", held.case, whole.join(", "));
            parts = held
                .outer
                .iter()
                .map(|o| (o.clone(), text.clone()))
                .collect();
        }
        text
    }

    /// What values of type `ty` are made of, for the arms that match them.
    fn shape(&mut self, ty: &Ty) -> Shape<Ty> {
        let ty = self.resolve(ty, true);
        match self.behind_mut(ty) {
            Ty::Scalar(DType::Bool) => Shape::Cases(vec![
                ("false".to_string(), Vec::new()),
                ("true".to_string(), Vec::new()),
            ]),
            Ty::Scalar(DType::F32 | DType::F64) => Shape::Endless(&["0.0", "1.0", "2.0", "0.5"]),
            Ty::Scalar(d) => {
                let (low, high) = whole_range(d);
                Shape::Numbers(low, high)
            }
            Ty::Str => Shape::Endless(&["\"\"", "\"a\"", "\"b\"", "\"other\""]),
            Ty::Option(e) => Shape::Cases(vec![
                ("some".to_string(), vec![*e]),
                ("none".to_string(), Vec::new()),
            ]),
            Ty::Result(ok, err) => Shape::Cases(vec![
                ("ok".to_string(), vec![*ok]),
                ("err".to_string(), vec![*err]),
            ]),
            Ty::Tuple(parts) => Shape::Tuple(parts),
            Ty::List(e) => Shape::List(*e),
            Ty::Array(e, len) => Shape::Array(*e, len),
            Ty::Named(n) => {
                let shown = self.name(&Ty::Named(n.clone()));
                if let Some(variants) = self.reg.module.enum_def(&n).cloned() {
                    let fields = self
                        .reg
                        .module
                        .enum_variant_fields(&n)
                        .cloned()
                        .unwrap_or_default();
                    return Shape::Cases(
                        variants
                            .iter()
                            .enumerate()
                            .map(|(i, v)| {
                                let parts = fields.get(i).map_or(&[][..], Vec::as_slice);
                                let parts = parts.iter().map(|f| self.ty_from_ir(f)).collect();
                                (format!("{shown}.{v}"), parts)
                            })
                            .collect(),
                    );
                }
                match self.reg.module.struct_def(&n).cloned() {
                    Some(def) => {
                        let fields = def
                            .iter()
                            .map(|(f, t)| (f.clone(), self.ty_from_ir(t)))
                            .collect();
                        Shape::Record(shown, fields)
                    }
                    None => Shape::Unknown,
                }
            }
            _ => Shape::Unknown,
        }
    }

    /// `p` against a value of type `ty`, for `coverage`; `None` when that is
    /// not known, or after an error: `p` cannot match such a value.
    fn pattern(&mut self, p: &AstWhenPattern, ty: &Ty, arm: &AstWhenArm) -> Option<Pat> {
        use AstWhenPattern as P;
        let ty = self.resolve(ty, true);
        let ty = self.behind_mut(ty);
        match p {
            P::Wildcard => return Some(Pat::Any),
            P::Binding { pattern, .. } => return self.pattern(pattern, &ty, arm),
            P::Or(any) => {
                let any: Vec<Option<Pat>> = any.iter().map(|p| self.pattern(p, &ty, arm)).collect();
                return any.into_iter().collect::<Option<Vec<Pat>>>().map(Pat::Or);
            }
            P::EnumVariant {
                enum_name,
                variant_name,
                bindings,
            } if enum_name.is_empty() && bindings.is_empty() => {
                if !crate::parser::names_a_value(variant_name) {
                    return Some(Pat::Any);
                }
                match &ty {
                    Ty::Var(_) | Ty::Unknown | Ty::Param(_) => return None,
                    Ty::Named(n) if self.reg.module.enum_def(n).is_some() => {}
                    // Any other value has no variants: it is a name, unless
                    // it was meant for one of a choice of this file.
                    _ if self.own_variant(variant_name) => {}
                    _ => return Some(Pat::Any),
                }
            }
            _ => {}
        }
        if matches!(ty, Ty::Var(_) | Ty::Unknown | Ty::Param(_) | Ty::Other(_)) {
            return None;
        }
        let at = arm.pattern_span;
        let payload = |this: &mut Self, name: &Option<String>, ty: &Ty| {
            let nested = name
                .as_ref()
                .and_then(|n| arm.nested.iter().find(|(m, _)| m == n));
            match nested {
                Some((_, p)) => this.pattern(p, ty, arm),
                None => Some(Pat::Any),
            }
        };
        match (p, &ty) {
            (P::IntLit(n), Ty::Scalar(d)) if !d.is_float() && *d != DType::Bool => {
                let n = self.in_range(*n, *d, at)?;
                Some(Pat::Numbers(n, n))
            }
            (P::Range { lo, hi }, Ty::Scalar(d)) if !d.is_float() && *d != DType::Bool => {
                let lo = self.in_range(*lo, *d, at)?;
                let hi = self.in_range(*hi, *d, at)?;
                if lo > hi {
                    self.errors.push(
                        Diagnostic::error(format!("the range `{lo}..={hi}` matches nothing"))
                            .with_code("E0124")
                            .with_primary_span(at.start.0, at.end.0, None)
                            .with_note(format!(
                                "a hexadecimal number above {} is negative as `{d}`",
                                i64::MAX
                            )),
                    );
                    return None;
                }
                Some(Pat::Numbers(lo, hi))
            }
            (P::FloatLit(f), Ty::Scalar(d)) if d.is_float() => Some(Pat::One(format!("{f:?}"))),
            (P::FloatRange { lo, hi }, Ty::Scalar(d)) if d.is_float() => {
                Some(Pat::One(format!("{lo:?}..={hi:?}")))
            }
            (P::BoolLit(b), Ty::Scalar(DType::Bool)) => {
                Some(Pat::Case(usize::from(*b), Vec::new()))
            }
            (P::StringLit(s), Ty::Str) => Some(Pat::One(format!("{s:?}"))),
            (P::OptionSome { binding }, Ty::Option(e)) => {
                Some(Pat::Case(0, vec![payload(self, binding, e)?]))
            }
            (P::OptionNone, Ty::Option(_)) => Some(Pat::Case(1, Vec::new())),
            (P::ResultOk { binding }, Ty::Result(ok, _)) => {
                Some(Pat::Case(0, vec![payload(self, binding, ok)?]))
            }
            (P::ResultErr { binding }, Ty::Result(_, err)) => {
                Some(Pat::Case(1, vec![payload(self, binding, err)?]))
            }
            // `()` fits the only value of `unit`.
            (P::Tuple(parts), _) if parts.is_empty() && is_unit(&ty) => Some(Pat::Any),
            (P::Tuple(parts), Ty::Tuple(_) | Ty::Named(_)) if self.parts_of(&ty).is_some() => {
                let tys = self.parts_of(&ty)?;
                if parts.len() != tys.len() {
                    let shown = self.name(&ty);
                    self.errors.push(
                        Diagnostic::error(coverage::wrong_count(parts.len(), &shown, tys.len()))
                            .with_code("E0125")
                            .with_primary_span(at.start.0, at.end.0, None),
                    );
                    return None;
                }
                let parts: Vec<Option<Pat>> = parts
                    .iter()
                    .zip(tys)
                    .map(|(p, ty)| self.pattern(p, &ty, arm))
                    .collect();
                parts
                    .into_iter()
                    .collect::<Option<Vec<Pat>>>()
                    .map(Pat::All)
            }
            (P::Slice { prefix, rest }, Ty::List(e) | Ty::Array(e, _)) => {
                if let Ty::Array(_, len) = &ty {
                    if prefix.len() > *len || (rest.is_none() && prefix.len() < *len) {
                        let shown = self.name(&ty);
                        self.errors.push(
                            Diagnostic::error(coverage::wrong_count(prefix.len(), &shown, *len))
                                .with_code("E0125")
                                .with_primary_span(at.start.0, at.end.0, None),
                        );
                        return None;
                    }
                }
                let items: Vec<Option<Pat>> =
                    prefix.iter().map(|p| self.pattern(p, e, arm)).collect();
                let items = items.into_iter().collect::<Option<Vec<Pat>>>()?;
                Some(Pat::Items(items, rest.is_some()))
            }
            (
                P::EnumVariant {
                    enum_name,
                    variant_name,
                    bindings,
                },
                Ty::Named(n),
            ) if self.reg.module.enum_def(n).is_some() && self.is_type(enum_name, n) => {
                let variants = self.reg.module.enum_def(n).cloned().unwrap_or_default();
                let shown = self.name(&ty);
                let Some(variant) = variants.iter().position(|v| v == variant_name) else {
                    self.errors.push(
                        Diagnostic::error(format!("`{shown}` has no variant `{variant_name}`"))
                            .with_code("E0122")
                            .with_primary_span(at.start.0, at.end.0, None),
                    );
                    return None;
                };
                let fields = self
                    .reg
                    .module
                    .enum_variant_fields(n)
                    .and_then(|f| f.get(variant).cloned())
                    .unwrap_or_default();
                if bindings.len() > fields.len() {
                    self.errors.push(
                        Diagnostic::error(coverage::wrong_payload(
                            &format!("{shown}.{variant_name}"),
                            fields.len(),
                            bindings.len(),
                        ))
                        .with_code("E0125")
                        .with_primary_span(at.start.0, at.end.0, None),
                    );
                    return None;
                }
                let parts: Vec<Option<Pat>> = bindings
                    .iter()
                    .zip(&fields)
                    .map(|(b, f)| {
                        let f = self.ty_from_ir(f);
                        payload(self, &Some(b.clone()), &f)
                    })
                    .collect();
                let parts = parts.into_iter().collect::<Option<Vec<Pat>>>()?;
                Some(Pat::Case(variant, parts))
            }
            (
                P::Struct {
                    struct_name,
                    fields,
                    ..
                },
                Ty::Named(n),
            ) if self.reg.module.struct_def(n).is_some() && self.is_type(struct_name, n) => {
                let def = self.reg.module.struct_def(n).cloned().unwrap_or_default();
                let mut parts = vec![Some(Pat::Any); def.len()];
                for (field, p) in fields {
                    let Some(i) = def.iter().position(|(f, _)| f == field) else {
                        let d = self.no_such_field(n, field, &def, at);
                        self.errors.push(d);
                        return None;
                    };
                    let ty = self.ty_from_ir(&def[i].1);
                    parts[i] = self.pattern(p, &ty, arm);
                }
                parts
                    .into_iter()
                    .collect::<Option<Vec<Pat>>>()
                    .map(Pat::All)
            }
            _ => {
                let shown = self.name(&ty);
                let mut d = Diagnostic::error(coverage::cannot_match(p, &shown))
                    .with_code("E0124")
                    .with_primary_span(at.start.0, at.end.0, None);
                match (p, &ty) {
                    (P::IntLit(n), Ty::Scalar(d2)) if d2.is_float() => {
                        d = d.with_help(format!("write `{n}.0`"));
                    }
                    (P::Range { lo, hi }, Ty::Scalar(d2)) if d2.is_float() => {
                        d = d.with_help(format!("write `{lo}.0..={hi}.0`"));
                    }
                    _ => {}
                }
                self.errors.push(d);
                None
            }
        }
    }

    /// The types of the parts of a tuple, or of a record's fields in order.
    fn parts_of(&mut self, ty: &Ty) -> Option<Vec<Ty>> {
        match ty {
            Ty::Tuple(parts) => Some(parts.clone()),
            Ty::Named(n) => {
                let fields = self.reg.module.struct_def(n)?.clone();
                Some(fields.iter().map(|(_, ty)| self.ty_from_ir(ty)).collect())
            }
            _ => None,
        }
    }

    /// The types that `val (a, b) = whole` gives `names`. E0124 for a value
    /// that has no parts, E0125 for one that has more or fewer.
    fn taken_apart(&mut self, whole: &Ty, names: &[Ident], at: Span) -> Vec<Ty> {
        let ty = self.resolve_value(whole);
        let unknown = vec![Ty::Unknown; names.len()];
        let parts = self.parts_of(&ty);
        match (&parts, &ty) {
            (Some(parts), _) if parts.len() == names.len() => return parts.clone(),
            (None, Ty::Var(_) | Ty::Unknown | Ty::Param(_) | Ty::Other(_)) => return unknown,
            _ => {}
        }
        let mut d = coverage::wrong_names(names.len(), &self.name(&ty), parts.map(|p| p.len()))
            .with_primary_span(at.start.0, at.end.0, None);
        if matches!(ty, Ty::List(_) | Ty::Array(..)) {
            d = d.with_help("take the elements by their index, as in `xs[0]`");
        }
        self.errors.push(d);
        unknown
    }

    /// What a `for` over a `listed` takes on each pass. E0124 for a type
    /// that it cannot go through.
    fn passed_through(&mut self, listed: &Ty, at: Span) -> Ty {
        let help = match self.resolve_value(listed) {
            Ty::List(e) | Ty::Array(e, _) => return *e,
            // Its bytes.
            Ty::Str => return Ty::Scalar(DType::I64),
            Ty::Var(_) | Ty::Unknown | Ty::Param(_) | Ty::Other(_) => return Ty::Unknown,
            Ty::Map(..) => {
                "`map_entries(m)` lists the keys of a map `m` with their values, `map_keys(m)` only the keys"
            }
            Ty::Option(_) => "`if let some(x) = ..` takes the value out, if there is one",
            Ty::Chan(_) => "`recv(c)` takes the next value from a channel `c`",
            _ => "",
        };
        let shown = self.name(listed);
        let mut d = Diagnostic::error(format!(
            "`for` cannot iterate `{shown}`: it needs a list, a range or a str"
        ))
        .with_code("E0124")
        .with_primary_span(at.start.0, at.end.0, None);
        if !help.is_empty() {
            d = d.with_help(help);
        }
        self.errors.push(d);
        Ty::Unknown
    }

    /// Whether a choice declared in the file being checked has the variant.
    fn own_variant(&self, name: &str) -> bool {
        self.reg
            .module
            .enum_defs
            .iter()
            .any(|(choice, (variants, _))| {
                super::declaring_module(choice) == self.fn_module
                    && variants.iter().any(|v| v == name)
            })
    }

    /// Whether `name`, alone in a pattern for a value of type `ty`, is neither
    /// a variant nor a constant (those are compared with by now).
    fn names_no_value(&mut self, name: &str, ty: &Ty) -> bool {
        let ty = self.resolve(ty, true);
        match self.behind_mut(ty) {
            Ty::Var(_) | Ty::Unknown | Ty::Param(_) => false,
            Ty::Named(n) if self.reg.module.enum_def(&n).is_some() => false,
            _ => !self.own_variant(name),
        }
    }

    /// Whether `written`, the type a pattern names, is the type `actual`. A
    /// variant written alone names none.
    fn is_type(&self, written: &str, actual: &str) -> bool {
        if written.is_empty() || written == actual {
            return true;
        }
        let known = self.resolve_name(written);
        // `Box { .. }` matches a `Box<i64>`, whose name is `Box__i64`.
        known == actual
            || actual
                .strip_prefix(known.as_str())
                .is_some_and(|args| args.starts_with("__"))
    }

    /// A number no value of type `d` equals: it was cut to the bits the type
    /// has, and matched another.
    /// `n` as a value of `d`.
    fn in_range(&mut self, n: PatternNumber, d: DType, at: Span) -> Option<i128> {
        let (low, high) = whole_range(d);
        let n = n.of(d == DType::I64);
        if (low..=high).contains(&n) {
            return Some(n);
        }
        self.errors.push(
            Diagnostic::error(format!("`{n}` is not a value of `{d}`"))
                .with_code("E0124")
                .with_primary_span(at.start.0, at.end.0, None)
                .with_help(format!("`{d}` holds {low} to {high}")),
        );
        None
    }

    // ── Functions ──────────────────────────────────────────────────────────

    /// Starts on the code of the item with the full name `full`, or of the
    /// method `full` of the brought file `file`.
    fn enter(&mut self, full: &str, file: &str) {
        let own = full.rsplit("__").next().unwrap_or(full);
        self.fn_name = own.to_owned();
        self.fn_full = match file {
            "" => full.to_owned(),
            file => format!("{file}__{full}"),
        };
        self.fn_module = super::declaring_module(&self.fn_full);
    }

    fn check_function(&mut self, f: &AstFunction, file: &str) {
        self.type_params = type_param_names(&f.type_params);
        self.enter(&f.name.name, file);
        let _code = super::code_of(&self.fn_full);
        self.scopes = vec![HashMap::new()];
        for tp in &f.type_params {
            if let crate::parser::ast::AstGenericParam::Const { name, .. } = tp {
                let cty = self.fresh(Kind::Int);
                self.bind(name, cty);
            }
        }
        let callee = Callee::of(f);
        for (i, p) in f.params.iter().enumerate() {
            let t = self.ast_ty(&p.ty);
            self.bind_param(&callee, i, &p.name.name, &p.ty, t);
        }
        // An `async def`'s body returns its declared type; the call returns
        // a task of it (the registries say so).
        let ret = self.ast_ty(&f.return_ty);
        self.ret = Some(ret.clone());
        self.ret_span = Some(f.return_ty.span());
        if let Some(tail) = &f.body.tail {
            if returns_value(&f.return_ty) {
                self.using(tail);
            } else if !matches!(&f.return_ty, AstType::Named(n, _) if n == "Infer") {
                self.discarding(tail);
            }
        }
        let tail_ty = returns_value(&f.return_ty).then(|| ret.clone());
        let body = self.infer_block_expecting(&f.body, tail_ty.as_ref());
        self.asked.clear();
        self.expected_arrays.clear();
        let inferred_return = matches!(&f.return_ty, AstType::Named(n, _) if n == "Infer");
        if let Some(tail) = &f.body.tail {
            // A value-returning function's tail is its result. `unit`
            // functions, and generics, are lowering's to judge.
            if !matches!(ret, Ty::Unknown) && returns_value(&f.return_ty) {
                let because = Some((
                    f.return_ty.span(),
                    "the return type is declared here".to_string(),
                ));
                self.expect(tail, &body, &ret, Why::Return, because);
            }
            // `-> Infer`: the tail decides the return type.
            if inferred_return {
                self.unify(&body, &ret, tail.span(), Why::Return);
            }
        }
        // `def f() { compute(2) }`: `f` gives back nothing, so the last call's
        // value is lost (#204). `println(..)` and other built-ins run for
        // their effect.
        if !returns_value(&f.return_ty) && !inferred_return {
            if let Some(tail) = &f.body.tail {
                self.unit_tail(tail, Some(&f.return_ty));
            }
        }
        if inferred_return {
            self.solved_returns.push((f.name.name.clone(), ret.clone()));
        }
        self.check_reads();
        self.scopes.clear();
        self.not_reads.clear();
        self.discarded.clear();
        self.ret = None;
        self.ret_span = None;
        self.type_params.clear();
    }

    /// E0202 for each value a function that returns nothing ends with: a call
    /// of a program function that returns one, on any branch. `ret` is the
    /// function's return type; a closure has none written.
    fn unit_tail(&mut self, e: &AstExpr, ret: Option<&AstType>) {
        let (span, callee) = match e {
            AstExpr::If {
                then_block,
                else_block,
                ..
            } => {
                for b in std::iter::once(then_block).chain(else_block) {
                    if let Some(tail) = &b.tail {
                        self.unit_tail(tail, ret);
                    }
                }
                return;
            }
            AstExpr::Block(b) | AstExpr::Mask { body: b, .. } => {
                if let Some(tail) = &b.tail {
                    self.unit_tail(tail, ret);
                }
                return;
            }
            AstExpr::When { arms, .. } => {
                for arm in arms {
                    self.unit_tail(&arm.body, ret);
                }
                return;
            }
            AstExpr::Unsafe { body, .. } => return self.unit_tail(body, ret),
            AstExpr::Call { callee, span, .. } => {
                let resolved = self.resolve_name(&callee.name);
                if self.fn_decl(&resolved).is_none() {
                    return;
                }
                let shown = callee.name.rsplit("__").next().unwrap_or(&callee.name);
                (*span, shown.to_string())
            }
            AstExpr::MethodCall { method, span, .. } => {
                let known = super::CURRENT_METHOD_ASTS.with(|m| {
                    let suffix = format!("__{method}");
                    m.borrow().keys().any(|k| k.ends_with(&suffix))
                }) || self.fn_decl(&self.resolve_name(method)).is_some();
                if !known {
                    return;
                }
                (*span, method.clone())
            }
            _ => return,
        };
        let at = (span.start.0, span.end.0);
        let Some(t) = self
            .recorded
            .iter()
            .rev()
            .find(|(s, _)| *s == at)
            .map(|(_, t)| t.clone())
        else {
            return;
        };
        let t = self.resolve(&t, true);
        let unit = is_unit(&t) || matches!(&t, Ty::Named(n) if n == "never");
        if unit || matches!(t, Ty::Unknown | Ty::Var(_) | Ty::Param(_)) {
            return;
        }
        let who = match ret {
            Some(_) => format!("`{}` returns", self.fn_name),
            None => "this closure is to return".to_owned(),
        };
        let shown = self.name(&t);
        let mut d = Diagnostic::error(format!(
            "{who} nothing, so the `{shown}` that `{callee}` gives back is lost"
        ))
        .with_code("E0202")
        .with_primary_span(
            span.start.0,
            span.end.0,
            Some("this value is dropped".into()),
        );
        let r = ret.map_or(Span::at(0), AstType::span);
        if r.end.0 > r.start.0 {
            d = d.with_secondary_span(r.start.0, r.end.0, Some("the return type is `unit`".into()));
        }
        self.errors.push(
            d.with_fix(Fix::insert(
                "end the line with `;` to call it for its effect".to_string(),
                span.end.0,
                ";".to_string(),
            ))
            .with_help(format!("or declare the result: `-> {shown}`")),
        );
    }

    // ── Statements ─────────────────────────────────────────────────────────

    fn infer_block(&mut self, b: &AstBlock) -> Ty {
        self.infer_block_expecting(b, None)
    }

    /// `infer_block` for a block whose value must have type `expected`.
    fn infer_block_expecting(&mut self, b: &AstBlock, expected: Option<&Ty>) -> Ty {
        self.scopes.push(HashMap::new());
        for s in &b.stmts {
            self.check_stmt(s);
        }
        let t = match &b.tail {
            Some(e) => {
                if let Some(want) = expected {
                    self.ask_for(e, want);
                }
                self.infer(e)
            }
            None => Ty::Unknown,
        };
        self.scopes.pop();
        t
    }

    /// The type of what the place `target` holds, found without reading it.
    fn held_at(&mut self, target: &AstExpr) -> Option<Ty> {
        let held = match target {
            AstExpr::Ident(id) => match self.lookup_local(&id.name) {
                Some(t) => t,
                None => {
                    let (_, t) = self.reg.module.state_slot(&id.name)?;
                    let t = t.clone();
                    self.ty_from_ir(&t)
                }
            },
            AstExpr::Deref { expr, .. } => self.held_at(expr)?,
            AstExpr::FieldAccess { base, field, .. } => match self.held_at(base)? {
                Ty::Named(n) => {
                    let fields = self.reg.module.struct_def(&n)?;
                    let (_, t) = fields.iter().find(|(name, _)| name == field)?;
                    let t = t.clone();
                    self.ty_from_ir(&t)
                }
                _ => return None,
            },
            AstExpr::TupleIndex { base, index, .. } => {
                let of = self.held_at(base)?;
                self.part_at(&of, *index)?
            }
            AstExpr::Index { base, .. } => match self.held_at(base)? {
                Ty::List(e) | Ty::Array(e, _) => *e,
                _ => return None,
            },
            _ => return None,
        };
        Some(self.resolve_value(&held))
    }

    /// The type of the ways through `e`, each the type of its value and
    /// where that is: what the program asks for there, or one type they
    /// share. Records of different types make a trait object, when one trait
    /// fits them all, as the elements of a list do. They were read as the
    /// first of them, whatever they were.
    fn join_ways(&mut self, e: Span, ways: &[(Ty, Span)]) -> Ty {
        let at = (e.start.0, e.end.0);
        let asked = self.asked.remove(&at);
        if self.discarded.contains(&at) {
            return Ty::Unknown;
        }
        if let Some(asked) = asked {
            for (t, span) in ways {
                self.unify(t, &asked, *span, Why::Annotation);
            }
            return asked;
        }
        // One that never gets to its end, as `panic(..)`, has no type.
        let types: Vec<Ty> = ways
            .iter()
            .map(|(t, _)| t.clone())
            .filter(|t| !matches!(t, Ty::Unknown))
            .collect();
        let records = self.records_at(ways.iter().map(|(_, at)| *at));
        match self.common_trait(&types, &records) {
            Ok(Some(object)) => return object,
            Ok(None) => {}
            Err(traits) => {
                let choices = traits
                    .iter()
                    .map(|t| format!("`dyn {t}`"))
                    .collect::<Vec<_>>()
                    .join(" or ");
                self.errors.push(
                    Diagnostic::error(
                        "the branches give different types, and more than one trait fits them all"
                            .to_string(),
                    )
                    .with_code("E0208")
                    .with_primary_span(e.start.0, e.end.0, None)
                    .with_help(format!("say which one: annotate the value as {choices}")),
                );
                return Ty::Unknown;
            }
        }
        let mut ways = ways.iter();
        let Some((first, _)) = ways.next() else {
            return Ty::Unknown;
        };
        let mut joined = first.clone();
        for (t, span) in ways {
            self.unify(t, &joined, *span, Why::Branch);
            joined = self.join(&joined, t);
        }
        joined
    }

    /// The type of what `some(e)`, `ok(e)` or `err(e)` holds: `e`'s, or what
    /// the program asks for there.
    fn infer_held(&mut self, e: &AstExpr) -> Ty {
        let asked = self.asked_here.take();
        let t = self.infer_value(e);
        match asked {
            Some(asked) => {
                self.unify(&t, &asked, e.span(), Why::Annotation);
                asked
            }
            None => t,
        }
    }

    /// The type of `e`, where the program asks for an `expected`.
    fn infer_asked(&mut self, e: &AstExpr, expected: &Ty) -> Ty {
        self.ask_for(e, expected);
        self.infer(e)
    }

    /// The program asks for an `expected` at `e`. Where that holds trait
    /// objects, the elements of a `list(...)` call and the branches of an
    /// `if` are checked against it. Without this they were unified with each
    /// other first, so `val xs: list<dyn Shape> = list(Circle {}, Square {})`
    /// was rejected as a mixed list before the annotation was seen.
    fn ask_for(&mut self, e: &AstExpr, expected: &Ty) {
        fn has_dyn(t: &Ty) -> bool {
            match t {
                Ty::Dyn(_) => true,
                Ty::List(e) | Ty::Array(e, _) => has_dyn(e),
                _ => false,
            }
        }
        /// Whether a value of another type may become a `t`, or a part of
        /// one a part of it.
        fn converts(t: &Ty) -> bool {
            match t {
                Ty::Dyn(_) | Ty::List(_) => true,
                Ty::Array(e, _) | Ty::Option(e) => converts(e),
                Ty::Map(a, b) | Ty::Result(a, b) => converts(a) || converts(b),
                Ty::Tuple(ts) => ts.iter().any(converts),
                Ty::Fn(_, ret) => converts(ret),
                _ => false,
            }
        }
        let expected = self.resolve(expected, false);
        let span = e.span();
        let at = (span.start.0, span.end.0);
        let converts = converts(&expected);
        match e {
            AstExpr::If {
                then_block,
                else_block: Some(else_block),
                ..
            } => {
                for tail in [then_block, else_block]
                    .into_iter()
                    .filter_map(|b| b.tail.as_ref())
                {
                    self.ask_for(tail, &expected);
                }
                if converts {
                    self.asked.insert(at, expected);
                }
            }
            AstExpr::When { arms, .. } => {
                for arm in arms {
                    self.ask_for(&arm.body, &expected);
                }
                if converts {
                    self.asked.insert(at, expected);
                }
            }
            AstExpr::TryCatch {
                body, catch_body, ..
            } => {
                self.ask_for(body, &expected);
                self.ask_for(catch_body, &expected);
                if converts {
                    self.asked.insert(at, expected);
                }
            }
            AstExpr::NullCoal { default, .. } => {
                self.ask_for(default, &expected);
                if converts {
                    self.asked.insert(at, expected);
                }
            }
            AstExpr::Block(b) | AstExpr::Mask { body: b, .. } => {
                if let Some(tail) = &b.tail {
                    self.ask_for(tail, &expected);
                }
            }
            AstExpr::Unsafe { body, .. } => self.ask_for(body, &expected),
            // `val b: Box<f64> = Box { v: 1.5 }` says which `Box` it is.
            AstExpr::StructLit { name, .. } => {
                let resolved = super::resolve_brought_name(name, self.reg.module);
                let instance = |of: &str| {
                    let rest = of.strip_prefix(resolved.as_str());
                    rest.is_some_and(|rest| rest.starts_with("__"))
                };
                if matches!(&expected, Ty::Named(of) if instance(of))
                    && self.reg.module.generic_struct_names.contains(&resolved)
                {
                    self.asked.insert(at, expected);
                }
            }
            // An array literal where a list is asked for is a list, its
            // elements checked against the list's element type:
            // `val xs: list<dyn Shape> = [Circle {}, Square {}]` was rejected
            // as a mixed array, `[[1], [2, 3]]` for a `list<list<i64>>` as
            // arrays of different lengths, and with one element type the
            // literal stayed an array, which list operations refused (also
            // inside `some(..)`, a tuple, or a value sent on a channel).
            AstExpr::ArrayLit { span, .. } => {
                let (inner, as_list) = match expected {
                    Ty::List(inner) => (*inner, true),
                    Ty::Array(inner, _) => (*inner, false),
                    _ => return,
                };
                let shallow = self.resolve(&inner, false);
                if as_list || has_dyn(&shallow) || matches!(shallow, Ty::List(_)) {
                    self.expected_arrays
                        .insert((span.start.0, span.end.0), (inner, as_list));
                }
            }
            AstExpr::Call { callee, .. } if callee.name == "list" || callee.name == "list_new" => {
                if let Ty::List(inner) = expected {
                    if has_dyn(&inner) {
                        self.asked.insert(at, *inner);
                    }
                }
            }
            // `mutex_new(list())` for a `mutex<list<i64>>`, and `atomic(5)` for
            // an `atomic<u8>`.
            AstExpr::Call { callee, args, .. }
                if matches!(callee.name.as_str(), "mutex_new" | "atomic" | "atomic_new") =>
            {
                let inner = match &expected {
                    Ty::Other(IrType::Mutex(t)) if callee.name == "mutex_new" => t,
                    Ty::Other(IrType::Atomic(t)) if callee.name != "mutex_new" => t,
                    _ => return,
                };
                if let [value] = args.as_slice() {
                    let inner = self.ty_from_ir(inner);
                    self.ask_for(value, &inner);
                    self.asked.insert(at, inner);
                }
            }
            // Through the value constructors to what they are given.
            AstExpr::Call { callee, args, .. } if args.len() == 1 => {
                let inner = match (callee.name.as_str(), &expected) {
                    ("some", Ty::Option(inner)) => (**inner).clone(),
                    ("ok", Ty::Result(ok, _)) => (**ok).clone(),
                    ("err", Ty::Result(_, e)) => (**e).clone(),
                    _ => return,
                };
                self.ask_for(&args[0], &inner);
                if converts {
                    self.asked.insert(at, inner);
                }
            }
            AstExpr::Tuple { elements, .. } => {
                if let Ty::Tuple(ts) = &expected {
                    if ts.len() == elements.len() {
                        for (el, t) in elements.iter().zip(ts.iter()) {
                            self.ask_for(el, t);
                        }
                        if converts {
                            self.asked.insert(at, expected);
                        }
                    }
                }
            }
            AstExpr::MapLiteral { entries, .. } => {
                if let Ty::Map(k, v) = &expected {
                    for (key, value) in entries {
                        self.ask_for(key, k);
                        self.ask_for(value, v);
                    }
                    if converts {
                        self.asked.insert(at, expected);
                    }
                }
            }
            AstExpr::Lambda { body, .. } => {
                if let Ty::Fn(_, ret) = expected {
                    self.ask_for(body, &ret);
                    if converts || is_unit(&ret) {
                        self.asked.insert(at, *ret);
                    }
                }
            }
            _ => {}
        }
    }

    /// The arguments of a call, each checked against its parameter's type
    /// where that asks for trait objects or lists (`ask_for`).
    fn infer_args_hinted(&mut self, args: &[AstExpr], params: Option<&[Ty]>) -> Vec<Ty> {
        let mut out = Vec::with_capacity(args.len());
        for (i, a) in args.iter().enumerate() {
            if let Some(p) = params.and_then(|ps| ps.get(i)).cloned() {
                self.ask_for(a, &p);
            }
            out.push(self.infer(a));
            self.asked_here = None;
        }
        out
    }

    fn check_stmt(&mut self, s: &AstStmt) {
        match s {
            AstStmt::Let { name, ty, init, .. } => {
                // `val r = &mut c`, or `val r = c` for a `c` that is itself
                // a `&mut`: a change through `r` is a change of `c`.
                let alias = match init.as_ref() {
                    AstExpr::RefMut { expr, .. } => self.place(expr),
                    e => self.place(e).filter(|p| p.whole && p.local.mut_ref),
                };
                if let (AstExpr::RefMut { .. }, Some(p)) = (init.as_ref(), &alias) {
                    self.not_a_read(p);
                }
                if let Some(ann) = ty {
                    let a = self.ast_ty(ann);
                    self.ask_for(init, &a);
                }
                let t = self.infer(init);
                let record = match ty {
                    None => self.open_records.get(&place_of(init.span())).cloned(),
                    Some(_) => None,
                };
                let bound = match ty {
                    Some(ann) => {
                        let a = self.ast_ty(ann);
                        let because = (
                            ann.span(),
                            "expected because of this annotation".to_string(),
                        );
                        self.expect(init, &t, &a, Why::Annotation, Some(because));
                        a
                    }
                    // A literal takes its type where it is bound -- `i64` or
                    // `f64` -- not from a later use, as lowering types it.
                    None => self.resolve(&t, true),
                };
                self.keep_local(name.span, &name.name, &bound);
                self.bind_local(
                    &name.name,
                    Local {
                        mut_ref: alias.is_some(),
                        alias: true,
                        slot: alias.and_then(|p| p.local.slot),
                        callable: if matches!(bound, Ty::Fn(..))
                            || matches!(init.as_ref(), AstExpr::Lambda { .. })
                        {
                            self.callback_params(init)
                        } else {
                            None
                        },
                        record,
                        ty: bound,
                    },
                );
            }
            AstStmt::LetTuple { names, init, .. } => {
                let t = self.infer(init);
                let parts = self.taken_apart(&t, names, init.span());
                for (n, t) in names.iter().zip(parts) {
                    self.bind_at(n.span, &n.name, t);
                }
            }
            AstStmt::Expr(e) => {
                self.discarding(e);
                self.infer(e);
            }
            AstStmt::Assign {
                target,
                op,
                value,
                span,
            } => {
                self.note_assignment(target, value);
                if op.is_none() {
                    if let Some(held) = self.held_at(target) {
                        self.ask_for(value, &held);
                    }
                }
                let v = self.infer(value);
                let t = self.infer(target);
                // After reassignment a function variable may refer to another
                // body. Never attribute its old callback's writes to that call.
                if let AstExpr::Ident(id) = target.as_ref() {
                    if let Some(local) = self
                        .scopes
                        .iter_mut()
                        .rev()
                        .find_map(|s| s.get_mut(&id.name))
                    {
                        local.callable = None;
                    }
                }
                self.assigning = None;
                if op.is_none() {
                    self.unify(&v, &t, value.span(), Why::Assignment);
                } else {
                    let _ = span;
                    self.unify(&v, &t, value.span(), Why::Operand);
                }
            }
            AstStmt::While { cond, body, .. } => {
                self.using(cond);
                let c = self.infer(cond);
                self.unify(&c, &Ty::Scalar(DType::Bool), cond.span(), Why::Condition);
                self.infer_loop_body(body);
            }
            AstStmt::Loop { body, .. } => {
                self.infer_loop_body(body);
            }
            AstStmt::ForRange {
                var,
                start,
                end,
                step,
                body,
                ..
            } => {
                let a = self.infer(start);
                let b = self.infer(end);
                self.unify(&b, &a, end.span(), Why::Operand);
                if let Some(st) = step {
                    let s = self.infer(st);
                    self.unify(&s, &a, st.span(), Why::Operand);
                }
                self.scopes.push(HashMap::new());
                self.bind_at(var.span, &var.name, a);
                self.infer_loop_body(body);
                self.scopes.pop();
            }
            AstStmt::ParFor {
                var,
                start,
                end,
                body,
                ..
            } => {
                let a = self.infer(start);
                let b = self.infer(end);
                self.unify(&b, &a, end.span(), Why::Operand);
                self.scopes.push(HashMap::new());
                self.bind_at(var.span, &var.name, a);
                self.infer_loop_body(body);
                self.scopes.pop();
            }
            AstStmt::ForEach {
                var, iter, body, ..
            } => {
                let it = self.infer(iter);
                let elem = self.passed_through(&it, iter.span());
                self.scopes.push(HashMap::new());
                self.bind_at(var.span, &var.name, elem);
                self.infer_loop_body(body);
                self.scopes.pop();
            }
            AstStmt::Return { value: Some(v), .. } => {
                self.using(v);
                // Only a function has its return type written.
                let why = match self.ret_span {
                    Some(_) => Why::Return,
                    None if self.answering.is_some() => Why::Handler,
                    None => Why::Closure,
                };
                if let Some(r) = self.ret.clone() {
                    self.ask_for(v, &r);
                }
                let t = self.infer(v);
                if let Some(r) = self.ret.clone() {
                    let because = self
                        .ret_span
                        .map(|s| (s, "the return type is declared here".to_string()));
                    self.expect(v, &t, &r, why, because);
                }
            }
            // A bare `return` in a value-returning function is the binding
            // checker's (E0209), before lowering.
            AstStmt::Return { value: None, .. }
            | AstStmt::Break { .. }
            | AstStmt::Continue { .. } => {}
            AstStmt::Spawn { body, group, .. } => {
                if let Some(g) = group {
                    self.infer(g);
                }
                self.scopes.push(HashMap::new());
                for s in body {
                    self.check_stmt(s);
                }
                self.scopes.pop();
            }
            AstStmt::MaskStmt { body, .. } => {
                self.infer_block(body);
            }
            AstStmt::HandleStmt { expr, arms, .. } => {
                self.infer_handle(expr, arms);
            }
            AstStmt::Defer { expr, .. } | AstStmt::Yield { expr, .. } => {
                self.infer(expr);
            }
            AstStmt::Select { arms, default, .. } => {
                for arm in arms {
                    let channel = self.infer(&arm.channel);
                    let received = match self.resolve_value(&channel) {
                        Ty::Chan(e) => *e,
                        _ => Ty::Unknown,
                    };
                    self.scopes.push(HashMap::new());
                    self.bind_at(arm.span, &arm.binding, received);
                    self.infer_block(&arm.body);
                    self.scopes.pop();
                }
                if let Some(d) = default {
                    self.infer_block(d);
                }
            }
        }
    }

    // ── Expressions ────────────────────────────────────────────────────────

    fn infer(&mut self, e: &AstExpr) -> Ty {
        let s = e.span();
        if let Some((at, t)) = self.ahead.take() {
            if at == (s.start.0, s.end.0) {
                return t;
            }
            self.ahead = Some((at, t));
        }
        let t = self.infer_inner(e);
        if matches!(t, Ty::Unknown) {
            if let Some(record) = self.open_record(e) {
                self.open_records.insert(place_of(s), record);
            }
        }
        self.recorded.push(((s.start.0, s.end.0), t.clone()));
        if self.used.remove(&(s.start.0, s.end.0)) {
            self.reads.push((s, t.clone()));
        }
        t
    }

    /// The generic record that `e` makes an instance of. Which instance is
    /// lowering's to find out, so the type of `e` is not known here.
    fn open_record(&self, e: &AstExpr) -> Option<String> {
        let module = self.reg.module;
        let generic = |name: &str| {
            let full = super::resolve_brought_name(name, module);
            module.generic_struct_names.contains(&full).then_some(full)
        };
        let returned = |f: &AstFunction| match &f.return_ty {
            AstType::Generic { name, .. } => generic(name),
            _ => None,
        };
        let noted = |e: &AstExpr| self.open_records.get(&place_of(e.span())).cloned();
        let end_of = |b: &AstBlock| b.tail.as_deref().and_then(noted);
        match e {
            AstExpr::StructLit { name, .. } => generic(name),
            AstExpr::Ident(id) => {
                let mut scopes = self.scopes.iter().rev();
                scopes.find_map(|s| s.get(&id.name))?.record.clone()
            }
            AstExpr::Call { callee, .. } => {
                returned(self.reg.generic_fns.get(&self.resolve_name(&callee.name))?)
            }
            AstExpr::MethodCall { base, method, .. } if method == "clone" => noted(base),
            AstExpr::MethodCall { method, .. } => same_for_all(
                dotted::methods_named(method)
                    .iter()
                    .map(|(_, f)| returned(f)),
            ),
            AstExpr::Block(b) => end_of(b),
            AstExpr::If {
                then_block,
                else_block: Some(else_block),
                ..
            } => same_for_all([then_block, else_block].into_iter().map(end_of)),
            AstExpr::When { arms, .. } => same_for_all(arms.iter().map(|a| noted(&a.body))),
            AstExpr::Move { expr, .. } | AstExpr::Unsafe { body: expr, .. } => noted(expr),
            _ => None,
        }
    }

    /// Nothing uses the value of `e`: a statement, or the end of a function
    /// that returns nothing. The branches of an `if` or `when` there need not
    /// agree (`if c { step() } else { println("no") }`).
    fn discarding(&mut self, e: &AstExpr) {
        self.dropping(e);
        let s = e.span();
        self.discarded.insert((s.start.0, s.end.0));
        match e {
            AstExpr::If {
                then_block,
                else_block,
                ..
            } => {
                for tail in std::iter::once(then_block)
                    .chain(else_block)
                    .filter_map(|b| b.tail.as_ref())
                {
                    self.discarding(tail);
                }
            }
            AstExpr::When { arms, .. } => {
                for arm in arms {
                    self.discarding(&arm.body);
                }
            }
            AstExpr::Block(b) | AstExpr::Mask { body: b, .. } => {
                if let Some(tail) = &b.tail {
                    self.discarding(tail);
                }
            }
            _ => {}
        }
    }

    /// Notes the calls that give the value of `e`, which nobody uses.
    fn dropping(&mut self, e: &AstExpr) {
        let name = |full: &str| full.rsplit("__").next().unwrap_or(full).to_owned();
        let callee = match e {
            AstExpr::If {
                then_block,
                else_block,
                ..
            } => {
                for tail in std::iter::once(then_block)
                    .chain(else_block)
                    .filter_map(|b| b.tail.as_ref())
                {
                    self.dropping(tail);
                }
                return;
            }
            AstExpr::When { arms, .. } => {
                for arm in arms {
                    self.dropping(&arm.body);
                }
                return;
            }
            AstExpr::Block(b) | AstExpr::Mask { body: b, .. } => {
                if let Some(tail) = &b.tail {
                    self.dropping(tail);
                }
                return;
            }
            AstExpr::Unsafe { body, .. } => return self.dropping(body),
            AstExpr::Await { expr, .. } => match expr.as_ref() {
                AstExpr::Call { callee, .. } => name(&callee.name),
                AstExpr::MethodCall { method, .. } => name(method),
                _ => "await".to_owned(),
            },
            AstExpr::Call { callee, .. } => name(&callee.name),
            AstExpr::MethodCall { method, .. } => name(method),
            _ => return,
        };
        let s = e.span();
        if s.end.0 > s.start.0 {
            self.dropped.insert((s.start.0, s.end.0), callee);
        }
    }

    /// A loop has no value, so what its body ends with is dropped.
    fn infer_loop_body(&mut self, body: &AstBlock) {
        if let Some(tail) = &body.tail {
            self.dropping(tail);
        }
        self.infer_block(body);
    }

    /// `e`'s value is used -- an operand, an argument, a condition, a
    /// returned value -- so its type must be known (E0207 otherwise).
    fn using(&mut self, e: &AstExpr) {
        let s = e.span();
        if s.end.0 > s.start.0 {
            self.used.insert((s.start.0, s.end.0));
        }
    }

    /// A used value whose type nothing in the program determines: E0207,
    /// once per unknown. Unknown *parts* of a value (`result<i64, _>`, an
    /// empty list's elements) are not reported; they take `i64`, which no
    /// read can observe.
    fn check_reads(&mut self) {
        let reads = std::mem::take(&mut self.reads);
        let mut reported: HashSet<u32> = HashSet::new();
        for (span, t) in reads {
            let Ty::Var(r) = self.resolve(&t, true) else {
                continue;
            };
            let node = &self.nodes[r as usize];
            if node.kind != Kind::Any || node.opaque || !reported.insert(r) {
                continue;
            }
            self.errors.push(
                Diagnostic::error("type annotations needed: nothing in the program determines the type of this value".to_string())
                    .with_code("E0207")
                    .with_primary_span(span.start.0, span.end.0, None)
                    .with_help("annotate where the value is created, for example `val names: list<str> = list()`"),
            );
        }
        self.used.clear();
    }

    /// E0124 for a number its type cannot hold: `val x: u8 = 300` was 44.
    fn check_numbers(&mut self) {
        for (at, n, t) in std::mem::take(&mut self.numbers) {
            if let Ty::Scalar(d) = self.resolve(&t, true) {
                if d.is_integer() {
                    self.in_range(n, d, at);
                }
            }
        }
    }

    fn infer_inner(&mut self, e: &AstExpr) -> Ty {
        match e {
            AstExpr::IntLit { value, span } => {
                let t = self.fresh(Kind::Int);
                self.numbers
                    .push((*span, PatternNumber::read(*value), t.clone()));
                t
            }
            AstExpr::FloatLit { .. } => self.fresh(Kind::Float),
            AstExpr::BoolLit { .. } => Ty::Scalar(DType::Bool),
            AstExpr::StringLit { .. } => Ty::Str,
            AstExpr::Ident(id) => self.infer_ident(id),
            AstExpr::BinOp { op, lhs, rhs, .. } => {
                self.using(lhs);
                self.using(rhs);
                let l = self.infer_value(lhs);
                // `xs == [1, 2]` with a list `xs`: a list is asked for, as in
                // `val ys: list<i64> = [1, 2]`.
                if matches!(**rhs, AstExpr::ArrayLit { .. }) {
                    let wants = self.resolve_value(&l);
                    if matches!(wants, Ty::List(_)) {
                        self.ask_for(rhs, &wants);
                    }
                }
                let r = self.infer_value(rhs);
                match op {
                    AstBinOp::And | AstBinOp::Or => {
                        self.unify(&l, &Ty::Scalar(DType::Bool), lhs.span(), Why::Operand);
                        self.unify(&r, &Ty::Scalar(DType::Bool), rhs.span(), Why::Operand);
                        Ty::Scalar(DType::Bool)
                    }
                    _ => {
                        // Operators on records and tensors are overloaded or
                        // elementwise: lowering's to judge.
                        let lr = self.resolve_value(&l);
                        // `"ab" * 3` repeats a string.
                        if matches!(op, AstBinOp::Mul) && lr == Ty::Str {
                            self.unify(&r, &Ty::Scalar(DType::I64), rhs.span(), Why::Operand);
                            return Ty::Str;
                        }
                        // An option, result, list, map, tuple or channel
                        // operates only on its own type (`i < 0` with `i`
                        // an `option<i64>` is the classic mistake).
                        let container = matches!(
                            lr,
                            Ty::Option(_)
                                | Ty::Result(..)
                                | Ty::List(_)
                                | Ty::Map(..)
                                | Ty::Tuple(_)
                                | Ty::Chan(_)
                        );
                        let comparison = is_comparison(*op);
                        if !container && !matches!(lr, Ty::Var(_) | Ty::Scalar(_) | Ty::Str) {
                            return if comparison {
                                Ty::Scalar(DType::Bool)
                            } else {
                                Ty::Unknown
                            };
                        }
                        if let Err((f, x)) = self.unify_inner(&r, &l) {
                            // Lowering's diagnostic, with its fix (`1.0`,
                            // `to_str(3)`); the result is not known, so no
                            // error follows from it.
                            match (self.ty_to_ir(&l), self.ty_to_ir(&r)) {
                                (Some(lt), Some(rt)) => self.errors.push(
                                    super::binop_mismatch_diag(*op, lhs, &lt, rhs, &rt, e.span()),
                                ),
                                _ => self.mismatch(&f, &x, rhs.span(), Why::Operand),
                            }
                            return if comparison {
                                Ty::Scalar(DType::Bool)
                            } else {
                                Ty::Unknown
                            };
                        }
                        if comparison {
                            Ty::Scalar(DType::Bool)
                        } else if matches!((op, &lr), (AstBinOp::Add, Ty::List(_))) {
                            lr
                        } else if container {
                            Ty::Unknown
                        } else {
                            l
                        }
                    }
                }
            }
            AstExpr::UnaryOp { op, expr, .. } => {
                self.using(expr);
                let t = self.infer_value(expr);
                if let (AstUnaryOp::Neg, AstExpr::IntLit { .. }) = (op, expr.as_ref()) {
                    if let Some((_, n, _)) = self.numbers.last_mut() {
                        *n = PatternNumber::new(-n.of(true));
                    }
                }
                match op {
                    AstUnaryOp::Not => Ty::Scalar(DType::Bool),
                    AstUnaryOp::Neg => t,
                }
            }
            AstExpr::Call {
                callee,
                args,
                named_args,
                span,
            } => self.infer_call(callee, args, named_args, *span),
            AstExpr::If {
                cond,
                then_block,
                else_block,
                ..
            } => {
                self.using(cond);
                let c = self.infer(cond);
                self.unify(&c, &Ty::Scalar(DType::Bool), cond.span(), Why::Condition);
                let t = self.infer_block(then_block);
                match else_block {
                    Some(eb) => {
                        let f = self.infer_block(eb);
                        // Each branch's value, when both have one.
                        if then_block.tail.is_some() && eb.tail.is_some() {
                            let at = |b: &AstBlock| b.tail.as_ref().map_or(b.span, |t| t.span());
                            self.join_ways(e.span(), &[(t, at(then_block)), (f, at(eb))])
                        } else {
                            Ty::Unknown
                        }
                    }
                    None => Ty::Unknown,
                }
            }
            AstExpr::Block(b) => self.infer_block(b),
            AstExpr::Mask { body, .. } => self.infer_block(body),
            AstExpr::Index { base, indices, .. } => {
                self.using(base);
                for i in indices {
                    self.using(i);
                }
                let b = self.infer(base);
                for i in indices {
                    self.infer(i);
                }
                match self.resolve_value(&b) {
                    Ty::List(e) | Ty::Array(e, _) if indices.len() == 1 => *e,
                    Ty::Str if indices.len() == 1 => Ty::Str,
                    _ => Ty::Unknown,
                }
            }
            AstExpr::Cast { expr, ty, .. } => {
                self.infer(expr);
                self.ast_ty(ty)
            }
            AstExpr::StructLit {
                name,
                fields,
                field_spans,
                spread,
                span,
            } => {
                if let Some(s) = spread {
                    self.infer(s);
                }
                let resolved = super::resolve_brought_name(name, self.reg.module);
                let def = self.reg.module.struct_def(&resolved).cloned();
                let generic = self.reg.module.generic_struct_names.contains(&resolved);
                match def {
                    Some(def) if !generic => {
                        for (fname, fexpr) in fields {
                            let ft = def
                                .iter()
                                .find(|(n, _)| n == fname)
                                .map(|(_, ft)| ft.clone())
                                .map(|ft| self.ty_from_ir(&ft));
                            if let Some(ft) = &ft {
                                self.ask_for(fexpr, ft);
                            }
                            let v = self.infer(fexpr);
                            if let Some(ft) = ft {
                                self.unify(&v, &ft, fexpr.span(), Why::Field);
                            }
                        }
                        // The record exists and is not generic, so its
                        // fields are judged here as lowering would (§4.2).
                        self.struct_literal_fields(
                            &resolved,
                            &def,
                            fields,
                            field_spans,
                            spread.is_some(),
                            *span,
                        );
                        Ty::Named(resolved)
                    }
                    _ => {
                        self.infer_generic_literal(&resolved, fields, *span);
                        Ty::Unknown
                    }
                }
            }
            AstExpr::FieldAccess { base, field, span } => {
                self.using(base);
                // `Color.Red`: a variant of a choice. `std.math.pi`: a
                // constant reached through a qualified spelling.
                if let AstExpr::Ident(id) = base.as_ref() {
                    if self.lookup_local(&id.name).is_none() {
                        let mangled_const =
                            format!("{}__{}", super::resolve_qualifier(&id.name), field);
                        if let Some(t) = self.const_types.get(&mangled_const) {
                            return t.clone();
                        }
                        // `lib.twice`: a function of a brought file as a value.
                        if self.reg.fn_sigs.contains_key(&mangled_const) {
                            return self.fn_ty(&mangled_const);
                        }
                        let resolved = self.resolve_name(&id.name);
                        if let Some(variants) = self.reg.module.enum_def(&resolved) {
                            let variants = variants.clone();
                            return match variants.iter().position(|v| v == field) {
                                Some(_) => Ty::Named(resolved),
                                // Not a variant of this choice: lowering's
                                // judgment, and the same error (§4.2).
                                None => {
                                    self.errors.push(
                                        Diagnostic::error(format!(
                                            "`{1}` has no variant `{0}`",
                                            field,
                                            super::hints::own_name(&resolved)
                                        ))
                                        .with_code("E0122")
                                        .with_primary_span(span.start.0, span.end.0, None),
                                    );
                                    Ty::Unknown
                                }
                            };
                        }
                    }
                }
                if let Some(enum_name) = super::get_qualified_enum_name(base.as_ref()) {
                    let resolved = self.resolve_name(&enum_name);
                    if let Some(variants) = self.reg.module.enum_def(&resolved) {
                        let variants = variants.clone();
                        return match variants.iter().position(|v| v == field) {
                            Some(_) => Ty::Named(resolved),
                            None => {
                                self.errors.push(
                                    Diagnostic::error(format!(
                                        "`{1}` has no variant `{0}`",
                                        field,
                                        super::hints::own_name(&resolved)
                                    ))
                                    .with_code("E0122")
                                    .with_primary_span(
                                        span.start.0,
                                        span.end.0,
                                        None,
                                    ),
                                );
                                Ty::Unknown
                            }
                        };
                    }
                }
                let b = self.infer(base);
                match self.resolve_value(&b) {
                    Ty::Named(n) => match self.reg.module.struct_def(&n) {
                        Some(def) if !self.reg.module.generic_struct_names.contains(&n) => {
                            match def.iter().find(|(f, _)| f == field).map(|(_, t)| t.clone()) {
                                Some(t) => self.ty_from_ir(&t),
                                // The access ends at the field name.
                                None => {
                                    let at = Span::new(
                                        span.end.0.saturating_sub(field.len() as u32),
                                        span.end.0,
                                    );
                                    self.errors.push(self.no_such_field(&n, field, def, at));
                                    Ty::Unknown
                                }
                            }
                        }
                        _ => Ty::Unknown,
                    },
                    _ => Ty::Unknown,
                }
            }
            AstExpr::When {
                scrutinee,
                arms,
                span,
            } => {
                self.using(scrutinee);
                let s = self.infer(scrutinee);
                // Judged before the arms are walked (§4.2).
                self.check_arms(scrutinee, arms, *span, &s);
                let mut ways = Vec::with_capacity(arms.len());
                for arm in arms {
                    self.scopes.push(HashMap::new());
                    self.bind_pattern(&arm.pattern, &s);
                    if self.locals.is_some() {
                        let bound = self.scopes.last().cloned().unwrap_or_default();
                        for (name, local) in bound {
                            self.keep_local(arm.pattern_span, &name, &local.ty);
                        }
                    }
                    if let Some(g) = &arm.guard {
                        self.infer(g);
                    }
                    let t = self.infer(&arm.body);
                    self.scopes.pop();
                    ways.push((t, arm.body.span()));
                }
                self.join_ways(*span, &ways)
            }
            AstExpr::Tuple { elements, .. } if elements.is_empty() => Ty::Named("unit".to_owned()),
            AstExpr::Tuple { elements, span } => {
                let asked = self.asked.remove(&(span.start.0, span.end.0));
                let found: Vec<Ty> = elements.iter().map(|e| self.infer(e)).collect();
                if let Some(Ty::Tuple(ts)) = asked {
                    for ((t, want), e) in found.iter().zip(&ts).zip(elements) {
                        self.unify(t, want, e.span(), Why::Annotation);
                    }
                    return Ty::Tuple(ts);
                }
                Ty::Tuple(found)
            }
            AstExpr::TupleIndex { base, index, .. } => {
                let b = self.infer(base);
                let of = self.resolve_value(&b);
                self.part_at(&of, *index).unwrap_or(Ty::Unknown)
            }
            AstExpr::ArrayLit { elems, span } => {
                // Where the program asks for a list, or for trait objects
                // (`ask_for`), each element is checked against the
                // element type asked for, as `list(..)`'s are.
                let expected = self.expected_arrays.remove(&(span.start.0, span.end.0));
                let wanted = expected.as_ref().map(|(e, _)| e.clone());
                let Some(elem) = self.infer_elements(elems, wanted, *span) else {
                    return Ty::Unknown;
                };
                match expected {
                    Some((_, true)) => Ty::List(Box::new(elem)),
                    _ => Ty::Array(Box::new(elem), elems.len()),
                }
            }
            AstExpr::Lambda {
                params, body, span, ..
            } => {
                self.scopes.push(HashMap::new());
                let callee = Callee::closure(*span, self.fn_module.as_deref());
                let ps: Vec<Ty> = params
                    .iter()
                    .enumerate()
                    .map(|(i, p)| {
                        let t = self.ast_ty(&p.ty);
                        self.keep_local(p.name.span, &p.name.name, &t);
                        self.bind_param(&callee, i, &p.name.name, &p.ty, t.clone());
                        t
                    })
                    .collect();
                // A lambda's `return` (and `?`) returns from the lambda, a
                // value of the type its body gives.
                let returns = match self.asked.remove(&(span.start.0, span.end.0)) {
                    Some(asked) => asked,
                    None => self.fresh_opaque(),
                };
                let nothing = is_unit(&returns) && super::generics::runs_for_effect(body);
                if nothing {
                    self.discarding(body);
                }
                let outer = self.ret.replace(returns.clone());
                let outer_span = self.ret_span.take();
                let outer_try = std::mem::take(&mut self.try_errs);
                let outer_arm = self.answering.take();
                let r = self.infer(body);
                match nothing {
                    true => self.unit_tail(body, None),
                    false => self.unify(&r, &returns, body.span(), Why::Closure),
                }
                self.ret = outer;
                self.ret_span = outer_span;
                self.try_errs = outer_try;
                self.answering = outer_arm;
                self.scopes.pop();
                Ty::Fn(ps, Box::new(returns))
            }
            AstExpr::Await { expr, .. } => {
                let t = self.infer(expr);
                match self.resolve_value(&t) {
                    Ty::Task(inner) => *inner,
                    _ => Ty::Unknown,
                }
            }
            AstExpr::Try { expr, span } => {
                let t = self.infer(expr);
                match self.resolve_value(&t) {
                    Ty::Result(ok, e) => {
                        self.propagate(Some(&e), *span);
                        *ok
                    }
                    Ty::Option(inner) => {
                        self.propagate(None, *span);
                        *inner
                    }
                    _ => Ty::Unknown,
                }
            }
            AstExpr::NullCoal {
                expr,
                default,
                span,
            } => {
                let t = self.infer(expr);
                match self.resolve_value(&t) {
                    Ty::Result(inner, _) | Ty::Option(inner) => {
                        if !self.asked.contains_key(&(span.start.0, span.end.0)) {
                            self.ask_for(default, &inner);
                        }
                        let d = self.infer(default);
                        self.join_ways(*span, &[(*inner, expr.span()), (d, default.span())])
                    }
                    _ => {
                        self.infer(default);
                        Ty::Unknown
                    }
                }
            }
            AstExpr::MethodCall {
                base,
                method,
                args,
                names,
                span,
            } => self.infer_method(base, method, (args, names), *span),
            AstExpr::MapLiteral { entries, span } => {
                let (k, v) = match self.asked.remove(&(span.start.0, span.end.0)) {
                    Some(Ty::Map(k, v)) => (*k, *v),
                    _ => (self.fresh(Kind::Any), self.fresh(Kind::Any)),
                };
                for (ke, ve) in entries {
                    let kt = self.infer(ke);
                    let vt = self.infer(ve);
                    self.unify(&kt, &k, ke.span(), Why::Element);
                    self.unify(&vt, &v, ve.span(), Why::Element);
                }
                Ty::Map(Box::new(k), Box::new(v))
            }
            AstExpr::Deref { expr, .. } => self.infer_value(expr),
            AstExpr::Ref { expr, .. }
            | AstExpr::RefMut { expr, .. }
            | AstExpr::Move { expr, .. }
            | AstExpr::Splat { expr, .. } => self.infer(expr),
            AstExpr::Unsafe { body, .. } => self.infer(body),
            AstExpr::TryCatch {
                body,
                catch_param,
                catch_body,
                span,
            } => {
                // The catch receives what the body's `?`s carry.
                let err = self.fresh(Kind::Any);
                self.try_errs.push(err.clone());
                let bt = self.infer(body);
                self.try_errs.pop();
                // A body without `?` never reaches its catch (lowering
                // gives the parameter `str`).
                if let Ty::Var(_) = self.shallow(&err) {
                    self.unify(&err, &Ty::Str, catch_body.span(), Why::Assignment);
                }
                self.scopes.push(HashMap::new());
                self.bind(catch_param, err);
                let ct = self.infer(catch_body);
                self.scopes.pop();
                self.join_ways(*span, &[(bt, body.span()), (ct, catch_body.span())])
            }
            AstExpr::Handle { expr, arms, .. } => self.infer_handle(expr, arms),
            AstExpr::Raise { args, .. } | AstExpr::MacroCall { args, .. } => {
                for a in args {
                    self.infer(a);
                }
                Ty::Unknown
            }
        }
    }

    /// `handle { block } with { arms }` gives what the block does.
    fn infer_handle(&mut self, block: &AstExpr, arms: &[AstHandlerArm]) -> Ty {
        for (i, arm) in arms.iter().enumerate() {
            let name = &arm.effect_name;
            if let Some(first) = arms[..i].iter().find(|a| a.effect_name == *name) {
                self.errors.push(
                    Diagnostic::error(format!("this handler already answers `{name}`"))
                        .with_code("E0102")
                        .with_primary_span(arm.span.start.0, arm.span.end.0, None)
                        .with_secondary_span(
                            first.span.start.0,
                            first.span.end.0,
                            Some("by this arm".into()),
                        )
                        .with_help("keep one arm, and decide in its body, as with `when`"),
                );
            }
            self.check_handler_arm(arm);
        }
        self.infer(block)
    }

    /// An arm is a function of what its operation passes, which gives what
    /// the operation is declared to; `resume(k)` names a function that takes
    /// such a value. Lowering reports an operation nothing declares.
    fn check_handler_arm(&mut self, arm: &AstHandlerArm) {
        let declared = self
            .reg
            .module
            .extern_fns
            .iter()
            .find(|f| f.name == arm.effect_name);
        let Some((params, gives)) = declared.map(|f| (f.param_types.clone(), f.ret_ty.clone()))
        else {
            return;
        };
        let unit = is_unit_type(&gives);
        let gives = if unit {
            Ty::Unknown
        } else {
            self.ty_from_ir(&gives)
        };
        let mut scope: HashMap<String, Local> = HashMap::new();
        for (name, ty) in arm.params.iter().zip(&params) {
            scope.insert(name.name.clone(), self.ty_from_ir(ty).into());
        }
        if let Some(k) = &arm.resume_param {
            let resume = Ty::Fn(vec![gives.clone()], Box::new(gives.clone()));
            scope.insert(k.name.clone(), resume.into());
        }
        self.scopes.push(scope);
        let ret = self.ret.replace(gives.clone());
        let ret_span = self.ret_span.take();
        let try_errs = std::mem::take(&mut self.try_errs);
        let answering = self.answering.replace(arm.effect_name.clone());
        let found = self.infer_asked(&arm.body, &gives);
        self.expect(&arm.body, &found, &gives, Why::Handler, None);
        self.answering = answering;
        self.try_errs = try_errs;
        self.ret_span = ret_span;
        self.ret = ret;
        self.scopes.pop();
    }

    fn infer_ident(&mut self, id: &Ident) -> Ty {
        let name = &id.name;
        if let Some(l) = self.local(name) {
            let (t, slot) = (l.ty.clone(), l.slot.clone());
            if let Some(slot) = slot {
                let passed_on = self.not_reads.contains(&(id.span.start.0, id.span.end.0));
                if !passed_on && self.assigning.as_ref() != Some(&slot) {
                    self.writes.read(&slot);
                }
            }
            return t;
        }
        if name == "none" {
            let e = self.fresh(Kind::Any);
            return Ty::Option(Box::new(e));
        }
        if let Some((_, t)) = self.reg.module.state_slot(name) {
            let t = t.clone();
            return self.ty_from_ir(&t);
        }
        let resolved = self.resolve_name(name);
        if let Some(t) = self.const_types.get(&resolved).cloned() {
            return t;
        }
        // The REPL's `-> Infer` wrappers and generic functions have no
        // first-class type; what they are used as is unmodelled.
        if self.reg.inferred_fns.contains(&resolved) || self.reg.generic_fns.contains_key(&resolved)
        {
            return self.fresh_opaque();
        }
        // A function is a value: its signature, for first-class use.
        if self.reg.fn_sigs.contains_key(&resolved) {
            return self.fn_ty(&resolved);
        }
        // Lowering's judgment (§4.2): the name is not a value the program
        // or a built-in defines.
        self.errors.push(self.unknown_name(name, id.span, None));
        Ty::Unknown
    }

    /// A call of `name`: a closure in scope, a polymorphic builtin, a
    /// function of the program, or a runtime builtin.
    fn infer_call(
        &mut self,
        callee: &Ident,
        args: &[AstExpr],
        named: &[(String, AstExpr)],
        span: Span,
    ) -> Ty {
        let name = &callee.name;
        for a in args.iter().chain(named.iter().map(|(_, e)| e)) {
            self.using(a);
        }
        // A closure held in a variable, in program state or in a constant.
        let state = |this: &mut Self| {
            let (_, ty) = this.reg.module.state_slot(name)?;
            let ty = matches!(ty, IrType::Fn { .. }).then(|| ty.clone())?;
            Some(this.ty_from_ir(&ty))
        };
        let constant = |this: &mut Self| {
            let t = this.const_types.get(&this.resolve_name(name)).cloned()?;
            matches!(this.shallow(&t), Ty::Fn(..)).then_some(t)
        };
        let held = self.lookup_local(name).or_else(|| state(self));
        if let Some(t) = held.or_else(|| constant(self)) {
            if let Some(ps) = self.local(name).and_then(|l| l.callable.clone()) {
                for (a, (param, takes)) in args.iter().zip(ps) {
                    let shown = name.clone();
                    self.note_argument(a, &[(Param { shown, ..param }, takes)], false, 0..0);
                }
            } else if let Some(callback) = self.local(name).and_then(|l| l.slot.clone()) {
                for (index, arg) in args.iter().enumerate() {
                    let (place, written) = match arg {
                        AstExpr::RefMut { expr, .. } => (self.place(expr), true),
                        _ => (self.place(arg), false),
                    };
                    if written || place.as_ref().is_some_and(|p| p.whole && p.local.mut_ref) {
                        self.writes
                            .lend_to_callback(callback.clone(), index, arg.span(), written);
                    }
                    if let Some(from) = place.filter(|p| p.whole).and_then(|p| p.local.slot) {
                        self.writes.forward(from, callback.clone(), index);
                    }
                }
            }
            let params = match self.resolve(&t, false) {
                Ty::Fn(ps, _) => Some(ps),
                _ => None,
            };
            let arg_tys = self.infer_args_hinted(args, params.as_deref());
            for (_, e) in named {
                self.infer(e);
            }
            return match self.resolve(&t, false) {
                Ty::Fn(ps, r) => {
                    let positional = named.is_empty()
                        && !args.iter().any(|a| matches!(a, AstExpr::Splat { .. }));
                    // A closure takes exactly its parameters. A call with
                    // more was accepted and ran with the extras dropped.
                    if positional && ps.len() != arg_tys.len() {
                        let callee_name =
                            if name.starts_with(crate::parser::parse::POSTFIX_CALLEE_PREFIX) {
                                "this closure".to_owned()
                            } else {
                                format!("`{name}`")
                            };
                        let plural = |n: usize| if n == 1 { "argument" } else { "arguments" };
                        let were = if arg_tys.len() == 1 { "was" } else { "were" };
                        self.errors.push(
                            Diagnostic::error(format!(
                                "{callee_name} takes {} {} but {} {were} given",
                                ps.len(),
                                plural(ps.len()),
                                arg_tys.len()
                            ))
                            .with_code("E0109")
                            .with_primary_span(
                                span.start.0,
                                span.end.0,
                                None,
                            ),
                        );
                    }
                    // Named arguments and defaults rearrange the positions:
                    // check only a plain positional call of the full arity.
                    if positional && ps.len() == arg_tys.len() {
                        for ((a, p), e) in arg_tys.iter().zip(ps.iter()).zip(args) {
                            self.unify(a, p, e.span(), Why::Argument);
                        }
                    } else {
                        for a in &arg_tys {
                            self.taint(a);
                        }
                    }
                    *r
                }
                // Not a function: a definite type called (§4.2). An unknown
                // one is unmodelled and agrees with everything.
                Ty::Unknown | Ty::Var(_) | Ty::Param(_) => {
                    for a in &arg_tys {
                        self.taint(a);
                    }
                    Ty::Unknown
                }
                // A builtin beats a local of the same name in call position:
                // lowering finds its dispatch before it ever looks at scopes,
                // so `val len = ...; len(line)` still lowers the `len`
                // built-in (known-issue #15). Not a judgment of the source.
                _ if self.known_call_name(name) => {
                    for a in &arg_tys {
                        self.taint(a);
                    }
                    Ty::Unknown
                }
                other => {
                    let tname = self.name(&other);
                    self.errors
                        .push(not_a_function(name, callee.span, span, &tname));
                    for a in &arg_tys {
                        self.taint(a);
                    }
                    Ty::Unknown
                }
            };
        }
        if let Some(t) = self.infer_as_function(callee, args, named, span) {
            return t;
        }
        self.infer_function_call(callee, args, named, span)
    }

    /// A call of the function `callee`, one of the program's or built in.
    fn infer_function_call(
        &mut self,
        callee: &Ident,
        args: &[AstExpr],
        named: &[(String, AstExpr)],
        span: Span,
    ) -> Ty {
        let name = &callee.name;
        self.asked_here = self.asked.remove(&(span.start.0, span.end.0));
        if let Some(t) = self.infer_builtin(name, args) {
            for (_, e) in named {
                self.infer(e);
            }
            return t;
        }
        let mut resolved = self.resolve_name(name);
        if super::builtin_name_hidden(&self.fn_full, name, &resolved) {
            // The program's `split` is not the one a brought file calls.
            resolved.clear();
        }
        // Which parameter each argument goes to; `None` where the callee's
        // parameters are not known, or the call does not fit them.
        let (all, names) = joined(args, named);
        let slots = self.argument_slots(&resolved, name, &all, &names, span);
        let params = if self.reg.generic_fns.contains_key(&resolved) {
            // `total([Square {..}, Circle {..}], k)` for `xs: list<dyn
            // Shape>` of a generic function (#208).
            self.generic_param_hints(&resolved)
        } else {
            let types = self.reg.fn_param_types.get(&resolved).cloned();
            types.map(|ps| ps.iter().map(|p| self.ty_from_ir(p)).collect())
        };
        // A plain argument for a `list<dyn Trait>` parameter checks its
        // elements against the trait object (`ask_for`).
        let hints = slots.as_ref().zip(params.as_ref()).map(|(slots, params)| {
            let of = |slot: &usize| params.get(*slot).cloned().unwrap_or(Ty::Unknown);
            slots.iter().map(of).collect::<Vec<Ty>>()
        });
        if let Some(decl) = self.fn_decl(&resolved) {
            let shown = name.rsplit("__").next().unwrap_or(name);
            self.note_arguments(&[(decl, resolved.clone())], shown, 0, args, named);
        }
        let arg_tys = self.infer_args_hinted(&all, hints.as_deref());
        // A generic function: its parameters' types, with a fresh variable
        // for each type parameter, are checked against the arguments.
        if let Some(g) = self.reg.generic_fns.get(&resolved).cloned() {
            if g.type_params.is_empty() {
                // `const def` without type parameters: an ordinary signature.
            } else {
                return self.instantiate_call(&g, &arg_tys, &all, slots.as_deref());
            }
        }
        if let Some(ret) = self.reg.fn_sigs.get(&resolved).cloned() {
            match (slots, params) {
                (Some(slots), Some(params)) => {
                    let decl = super::CURRENT_FN_ASTS
                        .with(|m| m.borrow().get(&resolved).map(|f| f.params.clone()));
                    // A callee declared in another file (a brought module)
                    // is named in a note: its span is not in this source.
                    let callee_module = super::declaring_module(&resolved);
                    let elsewhere = callee_module != self.fn_module;
                    for ((a, e), slot) in arg_tys.iter().zip(&all).zip(slots) {
                        let Some(p) = params.get(slot) else {
                            continue;
                        };
                        let param = decl.as_ref().and_then(|ps| ps.get(slot));
                        let because = param.filter(|_| !elsewhere).map(|param| {
                            let at = param.name.span.merge(param.ty.span());
                            (
                                at,
                                format!("parameter `{}` is declared here", param.name.name),
                            )
                        });
                        let before = self.errors.len();
                        self.expect(e, a, p, Why::Argument, because);
                        if let (true, Some(param), true) =
                            (elsewhere, param, self.errors.len() > before)
                        {
                            let place = match &callee_module {
                                Some(m) => format!("module `{m}`"),
                                None => "the program's own file".to_string(),
                            };
                            let shown = resolved.rsplit("__").next().unwrap_or(&resolved);
                            let d = self.errors.pop().expect("an error was just pushed");
                            self.errors.push(d.with_note(format!(
                                "parameter `{}` of `{shown}` is declared in {place}",
                                param.name.name
                            )));
                        }
                    }
                }
                (None, Some(_)) => {
                    for a in &arg_tys {
                        self.taint(a);
                    }
                }
                (_, None) => {}
            }
            return self.ty_from_ir(&ret);
        }
        // A runtime builtin's C function reads each argument as its
        // parameter's type (`runtime_builtin_params`, #161). One missing from
        // that table (variadic, or checked by lowering's own rule) takes its
        // arguments as they are.
        if let Some((_, ret)) = super::runtime_builtin(name) {
            let has_splat = args.iter().any(|a| matches!(a, AstExpr::Splat { .. }));
            if let (Some(sig), true, false) = (
                super::runtime_builtin_params(name),
                named.is_empty(),
                has_splat,
            ) {
                if !sig.takes(args.len()) {
                    self.errors.push(super::runtime_arity_diag(
                        name,
                        &sig,
                        &ret,
                        args.len(),
                        span,
                    ));
                } else {
                    let declared = format!(
                        "declared as `{}`",
                        super::runtime_signature(name, &sig, &ret)
                    );
                    for (i, (a, e)) in arg_tys.iter().zip(args).enumerate() {
                        let Some(want) = sig.param(i) else {
                            continue;
                        };
                        let before = self.errors.len();
                        match self.runtime_param_ty(want) {
                            Some(p) => self.expect(e, a, &p, Why::Argument, None),
                            None => {
                                // A weak reference or tensor: judged on its
                                // type as lowering sees it.
                                let ty = self.ir_for_judgment(a);
                                let one = super::RtSig {
                                    params: sig.params.get(i..=i).unwrap_or_default(),
                                    required: 1,
                                    rest: sig.rest,
                                };
                                if let Some(d) = super::runtime_arg_diag(
                                    name,
                                    &one,
                                    &ret,
                                    &[(ty, e.span())],
                                    span,
                                ) {
                                    self.errors.push(d);
                                }
                            }
                        }
                        if self.errors.len() > before {
                            let mut d = self.errors.pop().expect("an error was just pushed");
                            d.notes.retain(|n| !n.starts_with("declared as"));
                            self.errors.push(d.with_note(declared.clone()));
                        }
                    }
                }
            }
            return self.ty_from_ir(&ret);
        }
        // A built-in whose dispatch the checker does not model: what it
        // does with its arguments is lowering's to judge.
        if self.known_call_name(name) {
            let takes = match name.as_str() {
                "barrier" | "time_now_ms" | "task_group" => Some(0),
                "task_group_join" | "task_group_cancel" => Some(1),
                _ => None,
            };
            if let Some(takes) = takes.filter(|n| *n != args.len()) {
                let plural = if takes == 1 { "" } else { "s" };
                let given = args.len();
                let were = if given == 1 { "was" } else { "were" };
                self.errors.push(
                    Diagnostic::error(format!(
                        "`{name}` takes {takes} argument{plural} but {given} {were} given"
                    ))
                    .with_code("E0109")
                    .with_primary_span(span.start.0, span.end.0, None),
                );
            }
            for a in &arg_tys {
                self.taint(a);
            }
            return Ty::Unknown;
        }
        // The REPL's `-> Infer` wrappers have no signature yet, so the fall
        // through above does not see them; what the call returns is what the
        // checker solved from the callee's body.
        if self.reg.inferred_fns.contains(&resolved) {
            // The call's result is the return type solved from the
            // callee's body when the checker got there; a wrapper declared
            // after its caller is unmodelled until solved.
            return self
                .solved_returns
                .iter()
                .rev()
                .find(|(n, _)| *n == resolved)
                .map(|(_, t)| t.clone())
                .unwrap_or_else(|| self.fresh_opaque());
        }
        // Lowering's judgment (§4.2): the caller is not a value of the
        // program or a built-in; the error points from the name.
        self.errors
            .push(self.unknown_name(name, callee.span, Some((span, args))));
        for a in &arg_tys {
            self.taint(a);
        }
        Ty::Unknown
    }

    /// The parameter types of the generic function `name`, with an unknown
    /// for each type parameter: what they ask of an argument (`ask_for`).
    fn generic_param_hints(&mut self, name: &str) -> Option<Vec<Ty>> {
        let g = self.reg.generic_fns.get(name)?.clone();
        let mut subs: HashMap<String, Ty> = HashMap::new();
        for p in type_param_names(&g.type_params) {
            let v = self.fresh_opaque();
            subs.insert(p, v);
        }
        Some(
            g.params
                .iter()
                .map(|p| self.ast_ty_subst(&p.ty, &subs).unwrap_or(Ty::Unknown))
                .collect(),
        )
    }

    /// The trait whose object can hold every one of `types`, when they are
    /// not all one type: the only one of the program's traits that each of
    /// them implements. `Err` with the names when there are several.
    /// `records` are the generic records of those whose type is not known.
    fn common_trait(
        &mut self,
        types: &[Ty],
        records: &[OpenRecord],
    ) -> Result<Option<Ty>, Vec<String>> {
        let mut names: Vec<String> = Vec::new();
        let mut objects: Vec<String> = Vec::new();
        let mut unknown = 0;
        for t in types {
            match self.resolve_value(t) {
                Ty::Named(n) if !names.contains(&n) => names.push(n),
                Ty::Named(_) => {}
                Ty::Dyn(d) if !objects.contains(&d) => objects.push(d),
                Ty::Dyn(_) => {}
                Ty::Unknown => unknown += 1,
                _ => return Ok(None),
            }
        }
        if unknown > records.len() {
            return Ok(None);
        }
        let mut kinds: Vec<&OpenRecord> = Vec::new();
        for record in records {
            // One whose parameters are not known may be the same as another.
            let same = |k: &&OpenRecord| {
                let unknown = k.of.is_empty() || record.of.is_empty();
                k.name == record.name && (unknown || k.of == record.of)
            };
            if !kinds.iter().any(same) {
                kinds.push(record);
            }
        }
        if names.len() + objects.len() + kinds.len() < 2 {
            return Ok(None);
        }
        let mut found: Vec<String> = Vec::new();
        for (name, methods) in self.reg.module.trait_defs() {
            if matches!(name.as_str(), "Drop" | "Clone") || methods.is_empty() {
                continue;
            }
            let given_by_an_impl = |is_meant: &dyn Fn(&str) -> bool| {
                self.reg.trait_dispatch.values().flatten().any(|(t, mangled)| {
                    matches!(t, IrType::Struct { name: n, .. } | IrType::Enum { name: n, .. } if is_meant(n))
                        && mangled.starts_with(&format!("{name}__"))
                })
            };
            let implements = |ty: &String| {
                let generic = || {
                    let fields = self.reg.module.struct_def(ty)?.clone();
                    let ty = IrType::Struct {
                        name: ty.clone(),
                        fields: fields.into(),
                    };
                    let method = &methods.first()?.name;
                    instances::method_of(Some(name), &ty, method, self.reg.module)
                };
                given_by_an_impl(&|n| n == ty) || generic().is_some()
            };
            // Whether this instance does is for lowering to say.
            let may_implement = |record: &&OpenRecord| {
                let instance = |n: &str| {
                    let rest = n.strip_prefix(record.name.as_str());
                    rest.is_some_and(|rest| rest.starts_with("__"))
                };
                given_by_an_impl(&instance)
                    || instances::is_for(name, &record.name, self.reg.module)
            };
            if names.iter().all(implements)
                && kinds.iter().all(may_implement)
                && objects.iter().all(|o| o == name)
            {
                found.push(name.clone());
            }
        }
        found.sort();
        match found.len() {
            0 => Ok(None),
            1 => Ok(found.pop().map(Ty::Dyn)),
            _ => Err(found),
        }
    }

    /// The generic records that the expressions at `places` are instances
    /// of, those that the checker has no type for.
    fn records_at(&mut self, places: impl Iterator<Item = Span>) -> Vec<OpenRecord> {
        let mut records = Vec::new();
        for at in places.map(place_of) {
            let Some(name) = self.open_records.get(&at).cloned() else {
                continue;
            };
            let mut literals = self.literal_params.iter().rev();
            let given = literals.find(|(place, _)| *place == at);
            let mut of: Vec<(String, Ty)> = given.map(|(_, of)| of.clone()).unwrap_or_default();
            of.sort_by(|a, b| a.0.cmp(&b.0));
            for (_, ty) in &mut of {
                *ty = self.resolve(ty, true);
            }
            records.push(OpenRecord { name, of });
        }
        records
    }

    /// The element type of a list or array written out, `items` checked
    /// against it: `wanted`, or what the items are. `None` after an error.
    fn infer_elements(&mut self, items: &[AstExpr], wanted: Option<Ty>, span: Span) -> Option<Ty> {
        let open = wanted.is_none();
        let mut elem = wanted.unwrap_or_else(|| self.fresh(Kind::Any));
        let mut found = Vec::with_capacity(items.len());
        for item in items {
            self.ask_for(item, &elem);
            found.push(self.infer_value(item));
        }
        // `[Square {..}, Circle {..}]` with nothing saying what it is for:
        // trait objects, when one trait fits them all (#208).
        if open {
            let records = self.records_at(items.iter().map(AstExpr::span));
            match self.common_trait(&found, &records) {
                Ok(Some(object)) => elem = object,
                Ok(None) => {}
                Err(traits) => {
                    let choices = traits
                        .iter()
                        .map(|t| format!("`list<dyn {t}>`"))
                        .collect::<Vec<_>>()
                        .join(" or ");
                    self.errors.push(
                        Diagnostic::error(
                            "these elements are different types, and more than one trait fits them all"
                                .to_string(),
                        )
                        .with_code("E0202")
                        .with_primary_span(span.start.0, span.end.0, None)
                        .with_help(format!("say which one: annotate it as {choices}")),
                    );
                    return None;
                }
            }
        }
        for (item, t) in items.iter().zip(&found) {
            self.unify(t, &elem, item.span(), Why::Element);
        }
        Some(elem)
    }

    fn instantiate_call(
        &mut self,
        g: &AstFunction,
        arg_tys: &[Ty],
        args: &[AstExpr],
        slots: Option<&[usize]>,
    ) -> Ty {
        let mut subs: HashMap<String, Ty> = HashMap::new();
        for p in &g.type_params {
            if let crate::parser::ast::AstGenericParam::Type(n, _, _) = p {
                let v = self.fresh_opaque();
                subs.insert(n.clone(), v);
            } else {
                return Ty::Unknown;
            }
        }
        if let Some(slots) = slots {
            // A record given for a `T` that another argument makes a trait
            // object becomes one, so the others decide first.
            let is_record = |this: &mut Self, p: &AstParam, a: &Ty| {
                matches!(&p.ty, AstType::Named(n, _) if subs.contains_key(n))
                    && matches!(this.resolve_value(a), Ty::Named(_))
            };
            let params = slots.iter().filter_map(|slot| g.params.get(*slot));
            let given: Vec<_> = params.zip(arg_tys).zip(args).collect();
            for records in [false, true] {
                for ((p, a), e) in &given {
                    if is_record(self, p, a) != records {
                        continue;
                    }
                    if let Some(pt) = self.ast_ty_subst(&p.ty, &subs) {
                        self.unify(a, &pt, e.span(), Why::Argument);
                    }
                }
            }
        }
        self.ast_ty_subst(&g.return_ty, &subs)
            .unwrap_or(Ty::Unknown)
    }

    /// The fields of a literal of the generic record `name`, `Pair { a: 1, b:
    /// 2 }`: each value against its field's type, with one variable for each
    /// type parameter, or the type it has in the instance asked for. Nothing
    /// was checked here, and `Pair { a: 1, b: "s" }` printed a pointer.
    fn infer_generic_literal(&mut self, name: &str, fields: &[(String, AstExpr)], span: Span) {
        let instance = match self.asked.remove(&(span.start.0, span.end.0)) {
            Some(Ty::Named(of)) => self.reg.module.struct_def(&of).cloned(),
            _ => None,
        };
        let template = self.reg.module.generic_struct_asts.get(name).cloned();
        let mut subs: HashMap<String, Ty> = HashMap::new();
        for p in template.iter().flat_map(|t| &t.type_params) {
            if let crate::parser::ast::AstGenericParam::Type(param, _, _) = p {
                let v = self.fresh_opaque();
                subs.insert(param.clone(), v);
            }
        }
        for (field, value) in fields {
            let asked = instance.as_ref().and_then(|def| {
                let (_, ty) = def.iter().find(|(n, _)| n == field)?;
                Some(ty.clone())
            });
            let wanted = match (asked, &template) {
                (Some(ty), _) => Some(self.ty_from_ir(&ty)),
                (None, Some(t)) => {
                    let declared = t.fields.iter().find(|f| f.name.name == *field);
                    declared.and_then(|f| self.ast_ty_subst(&f.ty, &subs))
                }
                _ => None,
            };
            if let Some(wanted) = &wanted {
                self.ask_for(value, wanted);
            }
            let found = self.infer(value);
            if let Some(wanted) = wanted {
                self.unify(&found, &wanted, value.span(), Why::Field);
            }
        }
        if instance.is_none() && !subs.is_empty() {
            let at = (span.start.0, span.end.0);
            self.literal_params.push((at, subs.into_iter().collect()));
        }
    }

    /// `t` with type parameters replaced by `subs`; `None` for a form not
    /// modelled (a generic record, a higher-kinded parameter).
    fn ast_ty_subst(&mut self, t: &AstType, subs: &HashMap<String, Ty>) -> Option<Ty> {
        Some(match t {
            AstType::Named(n, _) if subs.contains_key(n) => subs[n].clone(),
            AstType::List(e, _) => Ty::List(Box::new(self.ast_ty_subst(e, subs)?)),
            AstType::Option(e, _) => Ty::Option(Box::new(self.ast_ty_subst(e, subs)?)),
            AstType::Chan(e, _) => Ty::Chan(Box::new(self.ast_ty_subst(e, subs)?)),
            AstType::Map(k, v, _) => Ty::Map(
                Box::new(self.ast_ty_subst(k, subs)?),
                Box::new(self.ast_ty_subst(v, subs)?),
            ),
            AstType::Result(a, b, _) => Ty::Result(
                Box::new(self.ast_ty_subst(a, subs)?),
                Box::new(self.ast_ty_subst(b, subs)?),
            ),
            AstType::Tuple(ts, _) => Ty::Tuple(
                ts.iter()
                    .map(|t| self.ast_ty_subst(t, subs))
                    .collect::<Option<Vec<_>>>()?,
            ),
            AstType::Fn { params, ret, .. } => Ty::Fn(
                params
                    .iter()
                    .map(|t| self.ast_ty_subst(t, subs))
                    .collect::<Option<Vec<_>>>()?,
                Box::new(self.ast_ty_subst(ret, subs)?),
            ),
            AstType::Generic { .. } => return None,
            // A borrowed value has the type of the value.
            AstType::Ref(inner, _) => self.ast_ty_subst(inner, subs)?,
            other => {
                if subs.keys().any(|k| ast_mentions(other, k)) {
                    return None;
                }
                match super::lower_type_with_structs(other, self.reg.module) {
                    Ok(IrType::Infer) | Err(_) => Ty::Unknown,
                    Ok(ir) => self.ty_from_ir(&ir),
                }
            }
        })
    }

    /// The builtins whose type depends on their arguments' types.
    fn infer_builtin(&mut self, name: &str, args: &[AstExpr]) -> Option<Ty> {
        self.infer_builtin_inner(name, args)
    }

    /// The element type of the channel `ch` (a channel of a fresh element
    /// type, when `ch`'s type is not known yet); `Unknown` for anything else.
    fn chan_elem(&mut self, ch: &Ty) -> Ty {
        match self.shallow(ch) {
            Ty::Chan(e) => *e,
            Ty::Var(_) => {
                let e = self.fresh(Kind::Any);
                let chan = Ty::Chan(Box::new(e.clone()));
                match self.unify_inner(ch, &chan) {
                    Ok(()) => e,
                    Err(_) => Ty::Unknown,
                }
            }
            _ => Ty::Unknown,
        }
    }

    /// The list argument `arg` of the list builtin `func`, judged as lowering
    /// judges it (`list_arg_diag`: a list, of elements `func` can take);
    /// gives its element type, or `None` when it is not a known list.
    fn list_arg(&mut self, func: &str, arg: &AstExpr) -> Option<Ty> {
        let l = self.infer_list(func, 0, arg);
        let judge = match self.shallow(&l) {
            // Constrained by something the checker does not model:
            // lowering's to judge.
            Ty::Var(r) if self.nodes[r as usize].opaque => false,
            // An argument taken as a list is one (its type would otherwise
            // default to `i64` below). A number literal is judged as the
            // number it is.
            Ty::Var(r) if self.nodes[r as usize].kind == Kind::Any => {
                let e = self.fresh(Kind::Any);
                self.unify_inner(&l, &Ty::List(Box::new(e))).is_ok()
            }
            _ => true,
        };
        if judge {
            if let (Some(ty), Some(need)) = (self.ty_to_ir(&l), super::list_builtin_need(func)) {
                if let Some(d) = super::list_arg_diag(func, need, &ty, arg.span()) {
                    self.errors.push(d);
                }
            }
        }
        match self.shallow(&l) {
            Ty::List(e) => Some(*e),
            _ => {
                self.taint(&l);
                None
            }
        }
    }

    /// `infer_value` for argument `i` of `func`: a list where that is what
    /// lowering makes of an array (`array_args`).
    fn infer_list(&mut self, func: &str, i: usize, arg: &AstExpr) -> Ty {
        let t = self.infer_value(arg);
        match self.shallow(&t) {
            Ty::Array(e, _) if array_args::reads_list(func, i) => {
                let e = match self.shallow(&e) {
                    Ty::Array(inner, _) if func == "list_flatten" => Ty::List(inner),
                    _ => *e,
                };
                Ty::List(Box::new(e))
            }
            _ => t,
        }
    }

    /// `t`, the type of `arg`, which `func` takes as a list, map or string,
    /// judged by `container_arg_diag` once it is known (known-issues #165).
    /// Unlike `list_arg` this adds no constraint: a value whose type is
    /// still open is left to its other uses, and to lowering. A number
    /// literal is judged as the number it is.
    fn judge_container_arg(&mut self, func: &str, t: &Ty, arg: &AstExpr) {
        if let Ty::Var(r) = self.shallow(t) {
            let node = &self.nodes[r as usize];
            if node.opaque || node.kind == Kind::Any {
                return;
            }
        }
        if let Some(ty) = self.ty_to_ir(t) {
            if let Some(d) = super::container_arg_diag(func, &ty, arg.span()) {
                self.errors.push(d);
            }
        }
    }

    fn infer_builtin_inner(&mut self, name: &str, args: &[AstExpr]) -> Option<Ty> {
        let i64t = Ty::Scalar(DType::I64);
        let boolt = Ty::Scalar(DType::Bool);
        let f64t = Ty::Scalar(DType::F64);
        // User definitions shadow builtins, a brought module's too: the
        // program calls `async__try_recv` as `try_recv`. Lowering decides
        // on the name as written and as resolved (`lower_call`); deciding
        // on the written one alone, the checker typed `try_recv(ch)` of a
        // `chan<str>` by the builtin's rule while lowering called std.async's
        // `chan<i64>` function, and nobody checked the argument
        // (known-issues #154).
        // Only a definition the calling code can see shadows (#199).
        let shadowed = |n: &str| {
            super::CURRENT_USER_FNS.with(|u| u.borrow().contains(n))
                && !super::builtin_name_hidden(&self.fn_full, name, n)
        };
        if shadowed(name) || shadowed(&self.resolve_name(name)) {
            return None;
        }
        let n = args.len();
        Some(match (name, n) {
            ("list" | "list_new", _) => {
                // Elements of a `list<dyn Trait>` the program asks for are
                // checked against the trait object, so records of different
                // types can be listed together (#180).
                let wanted = self.asked_here.take();
                let span = match (args.first(), args.last()) {
                    (Some(a), Some(b)) => a.span().merge(b.span()),
                    _ => Span::at(0),
                };
                let e = self.infer_elements(args, wanted, span)?;
                Ty::List(Box::new(e))
            }
            ("channel", 0 | 1) => {
                if let Some(cap) = args.first() {
                    let t = self.infer_value(cap);
                    self.unify(&t, &i64t, cap.span(), Why::Argument);
                }
                Ty::Chan(Box::new(self.fresh(Kind::Any)))
            }
            ("send" | "chan_send", 2) => {
                let ch = self.infer_value(&args[0]);
                self.judge_container_arg(name, &ch, &args[0]);
                let e = self.chan_elem(&ch);
                self.ask_for(&args[1], &e);
                let v = self.infer_value(&args[1]);
                self.unify(&v, &e, args[1].span(), Why::Element);
                // Lowering's unit stand-in.
                i64t
            }
            ("recv" | "chan_recv", 1) => {
                let ch = self.infer_value(&args[0]);
                // `recv` on a task waits for its result.
                if let Ty::Task(e) = self.shallow(&ch) {
                    *e
                } else {
                    self.chan_elem(&ch)
                }
            }
            ("async_recv", 1) => {
                let ch = self.infer_value(&args[0]);
                Ty::Task(Box::new(self.chan_elem(&ch)))
            }
            ("atomic_store" | "atomic_add", 2) => {
                let atomic = self.infer_value(&args[0]);
                let held = match self.resolve_value(&atomic) {
                    Ty::Other(IrType::Atomic(inner)) => Some(self.ty_from_ir(&inner)),
                    _ => None,
                };
                if let Some(held) = &held {
                    self.ask_for(&args[1], held);
                }
                let given = self.infer_value(&args[1]);
                match held {
                    Some(held) => {
                        self.unify(&given, &held, args[1].span(), Why::Argument);
                        match name {
                            "atomic_add" => held,
                            _ => Ty::Unknown,
                        }
                    }
                    None => {
                        self.taint(&given);
                        Ty::Unknown
                    }
                }
            }
            ("atomic_load", 1) => {
                let atomic = self.infer_value(&args[0]);
                match self.resolve_value(&atomic) {
                    Ty::Other(IrType::Atomic(inner)) => self.ty_from_ir(&inner),
                    _ => Ty::Unknown,
                }
            }
            ("mutex_new" | "atomic" | "atomic_new", 1) => {
                let wanted = self.asked_here.take();
                let held = self.infer(&args[0]);
                match wanted {
                    Some(wanted) => self.unify(&held, &wanted, args[0].span(), Why::Argument),
                    None => self.taint(&held),
                }
                Ty::Unknown
            }
            ("par_map", 2) => {
                let l = self.infer_list(name, 0, &args[0]);
                let f = self.infer_value(&args[1]);
                let e = match self.shallow(&l) {
                    Ty::List(e) => *e,
                    _ => {
                        self.taint(&l);
                        Ty::Unknown
                    }
                };
                let r = self.fresh(Kind::Any);
                self.unify(
                    &f,
                    &Ty::Fn(vec![e], Box::new(r.clone())),
                    args[1].span(),
                    Why::Argument,
                );
                Ty::List(Box::new(r))
            }
            ("chan_try_recv" | "try_recv", 1) => {
                let ch = self.infer_value(&args[0]);
                Ty::Option(Box::new(self.chan_elem(&ch)))
            }
            ("recv_timeout", 2) => {
                let ch = self.infer_value(&args[0]);
                let ms = self.infer_value(&args[1]);
                self.unify(&ms, &i64t, args[1].span(), Why::Argument);
                Ty::Option(Box::new(self.chan_elem(&ch)))
            }
            ("push" | "list_push", 2) => {
                let l = self.infer_value(&args[0]);
                self.judge_container_arg(name, &l, &args[0]);
                if let Ty::List(e) = self.shallow(&l) {
                    self.ask_for(&args[1], &e);
                }
                let v = self.infer_value(&args[1]);
                if let Ty::List(e) = self.shallow(&l) {
                    // A list holds values of one type. (Lowering accepted
                    // an unannotated list of mixed values, typed by its
                    // first, and later code read them as that type.)
                    if let Err((f, x)) = self.unify_inner(&v, &e) {
                        self.mismatch(&f, &x, args[1].span(), Why::Element);
                    }
                }
                i64t
            }
            ("list_get", 2) => {
                let l = self.infer_list(name, 0, &args[0]);
                self.judge_container_arg(name, &l, &args[0]);
                let i = self.infer_value(&args[1]);
                self.unify(&i, &i64t, args[1].span(), Why::Argument);
                match self.resolve(&l, false) {
                    Ty::List(e) => *e,
                    _ => Ty::Unknown,
                }
            }
            ("list_set", 3) => {
                let l = self.infer_value(&args[0]);
                self.judge_container_arg(name, &l, &args[0]);
                let i = self.infer_value(&args[1]);
                if let Ty::List(e) = self.resolve(&l, false) {
                    self.ask_for(&args[2], &e);
                }
                let v = self.infer_value(&args[2]);
                self.unify(&i, &i64t, args[1].span(), Why::Argument);
                if let Ty::List(e) = self.resolve(&l, false) {
                    self.unify(&v, &e, args[2].span(), Why::Element);
                }
                Ty::Unknown
            }
            ("list_insert", 3) => {
                let l = self.infer_value(&args[0]);
                self.judge_container_arg(name, &l, &args[0]);
                let i = self.infer_value(&args[1]);
                self.unify(&i, &i64t, args[1].span(), Why::Argument);
                if let Ty::List(e) = self.resolve(&l, false) {
                    self.ask_for(&args[2], &e);
                }
                let v = self.infer_value(&args[2]);
                if let Ty::List(e) = self.resolve(&l, false) {
                    self.unify(&v, &e, args[2].span(), Why::Element);
                }
                i64t
            }
            // The two lists hold values of one type: the result is a list of
            // them.
            ("list_concat", 2) => {
                let a = self.infer_list(name, 0, &args[0]);
                self.judge_container_arg(name, &a, &args[0]);
                self.ask_for(&args[1], &a);
                let b = self.infer_list(name, 1, &args[1]);
                self.judge_container_arg(name, &b, &args[1]);
                match (self.shallow(&a), self.shallow(&b)) {
                    (Ty::List(_), Ty::List(_)) => {
                        self.unify(&b, &a, args[1].span(), Why::Argument);
                        a
                    }
                    _ => {
                        self.taint(&a);
                        self.taint(&b);
                        Ty::Unknown
                    }
                }
            }
            ("list_len" | "len" | "str_len", 1) => {
                let t = self.infer_list(name, 0, &args[0]);
                self.judge_container_arg(name, &t, &args[0]);
                i64t
            }
            ("some", 1) => Ty::Option(Box::new(self.infer_held(&args[0]))),
            ("none", 0) => {
                let e = self.fresh(Kind::Any);
                Ty::Option(Box::new(e))
            }
            ("ok", 1) => {
                let t = self.infer_held(&args[0]);
                let e = self.fresh(Kind::Any);
                Ty::Result(Box::new(t), Box::new(e))
            }
            ("err", 1) => {
                let t = self.infer_held(&args[0]);
                let o = self.fresh(Kind::Any);
                Ty::Result(Box::new(o), Box::new(t))
            }
            ("unwrap", 1) => {
                let t = self.infer_value(&args[0]);
                match self.resolve(&t, false) {
                    Ty::Option(e) => *e,
                    Ty::Result(o, _) => *o,
                    _ => Ty::Unknown,
                }
            }
            ("is_some" | "is_none" | "is_ok" | "is_err", 1) => {
                let t = self.infer_value(&args[0]);
                self.judge_container_arg(name, &t, &args[0]);
                boolt
            }
            ("concat", 2) => {
                for a in args {
                    let t = self.infer_value(a);
                    self.unify(&t, &Ty::Str, a.span(), Why::Argument);
                }
                Ty::Str
            }
            // String functions, as lowering types them.
            ("slice", 3) | ("str_replace" | "replace", 3) | ("repeat", 2) => {
                let s = self.infer_value(&args[0]);
                self.unify(&s, &Ty::Str, args[0].span(), Why::Argument);
                for a in &args[1..] {
                    self.infer_value(a);
                }
                Ty::Str
            }
            ("to_upper" | "to_lower" | "trim" | "str_reverse", 1) => {
                let s = self.infer_value(&args[0]);
                self.unify(&s, &Ty::Str, args[0].span(), Why::Argument);
                Ty::Str
            }
            ("char_at", 2) | ("str_index" | "str_count", 2) => {
                let s = self.infer_value(&args[0]);
                self.unify(&s, &Ty::Str, args[0].span(), Why::Argument);
                let i = self.infer_value(&args[1]);
                if name == "str_count" {
                    self.unify(&i, &Ty::Str, args[1].span(), Why::Argument);
                    i64t
                } else {
                    self.unify(&i, &i64t, args[1].span(), Why::Argument);
                    if name == "char_at" {
                        Ty::Str
                    } else {
                        i64t
                    }
                }
            }
            ("starts_with" | "ends_with", 2) | ("find", 2) | ("split", 2) => {
                for a in args {
                    let t = self.infer_value(a);
                    self.unify(&t, &Ty::Str, a.span(), Why::Argument);
                }
                match name {
                    "find" => Ty::Option(Box::new(i64t)),
                    "split" => Ty::List(Box::new(Ty::Str)),
                    _ => boolt,
                }
            }
            ("join", 2) => {
                let l = self.infer_list(name, 0, &args[0]);
                self.unify(
                    &l,
                    &Ty::List(Box::new(Ty::Str)),
                    args[0].span(),
                    Why::Argument,
                );
                let d = self.infer_value(&args[1]);
                self.unify(&d, &Ty::Str, args[1].span(), Why::Argument);
                Ty::Str
            }
            ("str_chars", 1) => {
                let s = self.infer_value(&args[0]);
                self.unify(&s, &Ty::Str, args[0].span(), Why::Argument);
                Ty::List(Box::new(Ty::Str))
            }
            ("parse_i64" | "parse_f64", 1) => {
                let s = self.infer_value(&args[0]);
                self.unify(&s, &Ty::Str, args[0].span(), Why::Argument);
                Ty::Option(Box::new(if name == "parse_i64" { i64t } else { f64t }))
            }
            // List and map functions, threading the element types.
            //
            // `list_sort(xs)` sorts `xs` in place and gives lowering's unit
            // stand-in (known-issues #155).
            ("list_sort", 1) => {
                self.list_arg(name, &args[0]);
                i64t
            }
            // The list builtins typed by their argument
            // (`src/lower/list_builtins.rs`, known-issues #156): what each
            // takes is `list_arg_diag`'s judgment, as lowering's.
            ("list_sorted" | "list_unique" | "list_reverse", 1)
            | ("list_take" | "list_drop", 2) => {
                let e = self.list_arg(name, &args[0]);
                if n == 2 {
                    let k = self.infer_value(&args[1]);
                    self.unify(&k, &i64t, args[1].span(), Why::Argument);
                }
                e.map_or(Ty::Unknown, |e| Ty::List(Box::new(e)))
            }
            ("list_min" | "list_max", 1) => self.list_arg(name, &args[0]).unwrap_or(Ty::Unknown),
            ("list_sum", 1) => {
                self.list_arg(name, &args[0]);
                f64t
            }
            ("list_flatten", 1) => match self.list_arg(name, &args[0]).map(|e| self.shallow(&e)) {
                Some(Ty::List(inner)) => Ty::List(inner),
                _ => Ty::Unknown,
            },
            ("list_enumerate", 1) => match self.list_arg(name, &args[0]) {
                Some(e) => Ty::List(Box::new(Ty::Tuple(vec![i64t, e]))),
                None => Ty::Unknown,
            },
            ("list_zip", 2) => {
                let a = self.list_arg(name, &args[0]);
                let b = self.list_arg(name, &args[1]);
                match (a, b) {
                    (Some(a), Some(b)) => Ty::List(Box::new(Ty::Tuple(vec![a, b]))),
                    _ => Ty::Unknown,
                }
            }
            ("list_index_of" | "list_count", 2) => {
                let e = self.list_arg(name, &args[0]);
                let v = self.infer_value(&args[1]);
                match e {
                    Some(e) => self.unify(&v, &e, args[1].span(), Why::Argument),
                    None => self.taint(&v),
                }
                i64t
            }
            // The closure combinators as free functions, typed as their
            // method forms (`builtin_method`) and as lowering expands them
            // (`list_hofs.rs`). Unmodelled, they took the runtime table's
            // `list<i64>`, so `list_map` of a `list<str>` was rejected though
            // lowering typed it right.
            ("list_map" | "list_filter" | "list_any" | "list_all", 2) | ("list_reduce", 3) => {
                let l = self.infer_list(name, 0, &args[0]);
                // Otherwise only `TypeInferPass` caught a number here, naming
                // the `list_len` of the expansion (#165).
                self.judge_container_arg(name, &l, &args[0]);
                let rest: Vec<Ty> = args[1..].iter().map(|a| self.infer_value(a)).collect();
                let Ty::List(e) = self.shallow(&l) else {
                    self.taint(&l);
                    for t in &rest {
                        self.taint(t);
                    }
                    return Some(Ty::Unknown);
                };
                let f = rest.last().cloned().unwrap_or(Ty::Unknown);
                let f_span = args[args.len() - 1].span();
                match name {
                    "list_map" => {
                        let r = self.fresh(Kind::Any);
                        let want = Ty::Fn(vec![(*e).clone()], Box::new(r.clone()));
                        self.unify(&f, &want, f_span, Why::Argument);
                        Ty::List(Box::new(r))
                    }
                    "list_reduce" => {
                        let acc = rest[0].clone();
                        let want = Ty::Fn(vec![acc.clone(), (*e).clone()], Box::new(acc.clone()));
                        self.unify(&f, &want, f_span, Why::Argument);
                        acc
                    }
                    _ => {
                        let want = Ty::Fn(vec![(*e).clone()], Box::new(boolt.clone()));
                        self.unify(&f, &want, f_span, Why::Argument);
                        if name == "list_filter" {
                            Ty::List(e)
                        } else {
                            boolt
                        }
                    }
                }
            }
            ("list_pop", 1) => {
                let l = self.infer_value(&args[0]);
                self.judge_container_arg(name, &l, &args[0]);
                match self.shallow(&l) {
                    Ty::List(e) => *e,
                    _ => {
                        self.taint(&l);
                        Ty::Unknown
                    }
                }
            }
            ("list_contains", 2) => {
                let l = self.infer_list(name, 0, &args[0]);
                self.judge_container_arg(name, &l, &args[0]);
                let v = self.infer_value(&args[1]);
                if let Ty::List(e) = self.shallow(&l) {
                    self.unify(&v, &e, args[1].span(), Why::Argument);
                } else {
                    self.taint(&l);
                    self.taint(&v);
                }
                boolt
            }
            // A deque holds `i64` values only (`deque_arg_diag`, #160).
            ("deque_new", 0) => Ty::List(Box::new(self.fresh(Kind::Any))),
            ("deque_push_front" | "deque_push_back", 2)
            | (
                "deque_pop_front" | "deque_pop_back" | "deque_len" | "deque_front" | "deque_back",
                1,
            ) => {
                let mut tys = vec![self.infer_value(&args[0])];
                if let Some(value) = args.get(1) {
                    if let Ty::List(e) = self.resolve(&tys[0], false) {
                        self.ask_for(value, &e);
                    }
                    tys.push(self.infer_value(value));
                }
                // The deque's elements are what is pushed onto it.
                let e = self.fresh(Kind::Any);
                let deque = Ty::List(Box::new(e.clone()));
                let fits = self.unify_inner(&tys[0], &deque).is_ok()
                    && tys.get(1).is_none_or(|v| self.unify_inner(v, &e).is_ok());
                if !fits {
                    let typed: Vec<(IrType, Span)> = tys
                        .iter()
                        .zip(args)
                        .map(|(t, a)| (self.ir_for_judgment(t), a.span()))
                        .collect();
                    self.errors.extend(super::deque_arg_diag(name, &typed));
                    return Some(Ty::Unknown);
                }
                match name {
                    "deque_push_back" | "deque_push_front" => deque,
                    "deque_len" => i64t,
                    _ => e,
                }
            }
            // The keys come back as the key type, as lowering reads them
            // back from their text; `map_keys_diag` judges which can.
            ("map_keys" | "sorted_keys" | "map_entries", 1) => {
                let m = self.infer_value(&args[0]);
                let ty = self.ir_for_judgment(&m);
                if let Some(d) = super::map_keys_diag(name, &ty, args[0].span()) {
                    self.errors.push(d);
                }
                let map = match self.shallow(&m) {
                    Ty::Other(IrType::MutRef(inner)) => self.ty_from_ir(&inner),
                    t => t,
                };
                match (name, map) {
                    ("map_entries", Ty::Map(k, v)) => Ty::List(Box::new(Ty::Tuple(vec![*k, *v]))),
                    (_, Ty::Map(k, _)) => Ty::List(k),
                    _ => {
                        self.taint(&m);
                        Ty::Unknown
                    }
                }
            }
            ("map_values" | "map_len", 1) => {
                let m = self.infer_value(&args[0]);
                self.judge_container_arg(name, &m, &args[0]);
                match (name, self.shallow(&m)) {
                    ("map_len", _) => i64t,
                    ("map_values", Ty::Map(_, v)) => Ty::List(v),
                    _ => {
                        self.taint(&m);
                        Ty::Unknown
                    }
                }
            }
            ("map_contains" | "map_remove", 2) => {
                let m = self.infer_value(&args[0]);
                self.judge_container_arg(name, &m, &args[0]);
                if let Ty::Map(mk, _) = self.resolve(&m, false) {
                    self.ask_for(&args[1], &mk);
                }
                let k = self.infer_value(&args[1]);
                if let Ty::Map(kt, _) = self.shallow(&m) {
                    self.unify(&k, &kt, args[1].span(), Why::Argument);
                } else {
                    self.taint(&m);
                    self.taint(&k);
                }
                if name == "map_contains" {
                    boolt
                } else {
                    i64t
                }
            }
            // Any value at all, which it does not constrain.
            ("json_stringify", 1) => {
                self.infer_value(&args[0]);
                Ty::Str
            }
            ("to_str", 1) => {
                self.infer_value(&args[0]);
                Ty::Str
            }
            ("to_f64", 1) => {
                let t = self.infer_value(&args[0]);
                self.judge_container_arg(name, &t, &args[0]);
                f64t
            }
            ("println" | "print" | "eprintln", _) => {
                for a in args {
                    self.infer_value(a);
                }
                i64t
            }
            ("abs", 1) => self.infer_value(&args[0]),
            ("min" | "max", 2) => {
                let a = self.infer_value(&args[0]);
                let b = self.infer_value(&args[1]);
                self.unify(&b, &a, args[1].span(), Why::Argument);
                a
            }
            // Operators with a name: a plain number takes the type of the
            // other argument, as in `x + 1`. `operands` judges what fits.
            (
                "pow" | "band" | "bor" | "bxor" | "shl" | "shr" | "wrapping_add" | "wrapping_sub"
                | "wrapping_mul",
                2,
            )
            | ("clamp", 3) => {
                let tys: Vec<Ty> = args.iter().map(|a| self.infer_value(a)).collect();
                let plain = tys
                    .iter()
                    .all(|t| matches!(self.resolve_value(t), Ty::Var(_) | Ty::Scalar(_)));
                if plain
                    && tys[1..]
                        .iter()
                        .all(|t| self.unify_inner(t, &tys[0]).is_ok())
                {
                    return Some(tys[0].clone());
                }
                for t in &tys {
                    self.taint(t);
                }
                Ty::Unknown
            }
            ("sqrt" | "sin" | "cos" | "tan" | "exp" | "log" | "floor" | "ceil", 1) => {
                let a = self.infer_value(&args[0]);
                self.unify(&a, &f64t, args[0].span(), Why::Argument);
                f64t
            }
            ("map" | "map_new", 0) => {
                let k = self.fresh(Kind::Any);
                let v = self.fresh(Kind::Any);
                Ty::Map(Box::new(k), Box::new(v))
            }
            ("map_get", 2) => {
                let m = self.infer_value(&args[0]);
                self.judge_container_arg(name, &m, &args[0]);
                if let Ty::Map(mk, _) = self.resolve(&m, false) {
                    self.ask_for(&args[1], &mk);
                }
                let k = self.infer_value(&args[1]);
                match self.resolve(&m, false) {
                    Ty::Map(mk, mv) => {
                        self.unify(&k, &mk, args[1].span(), Why::Argument);
                        Ty::Option(mv)
                    }
                    _ => Ty::Unknown,
                }
            }
            ("map_set", 3) => {
                let m = self.infer_value(&args[0]);
                self.judge_container_arg(name, &m, &args[0]);
                if let Ty::Map(mk, mv) = self.resolve(&m, false) {
                    self.ask_for(&args[1], &mk);
                    self.ask_for(&args[2], &mv);
                }
                let k = self.infer_value(&args[1]);
                let v = self.infer_value(&args[2]);
                if let Ty::Map(mk, mv) = self.resolve(&m, false) {
                    self.unify(&k, &mk, args[1].span(), Why::Argument);
                    self.unify(&v, &mv, args[2].span(), Why::Argument);
                }
                Ty::Unknown
            }
            // `static_assert` / `const_assert` are checked when the program
            // compiles (`static_asserts::check`) and leave nothing behind;
            // their arguments are typed like `assert`'s.
            // Neither gives a value, so neither has a type: `_ => panic(..)`
            // goes with arms of any.
            ("panic" | "exit", 1) => {
                let t = self.infer_value(&args[0]);
                if name == "exit" {
                    self.unify(&t, &i64t, args[0].span(), Why::Argument);
                }
                Ty::Unknown
            }
            ("assert", _) | ("panic", _) | ("static_assert", _) | ("const_assert", _) => {
                let tys: Vec<Ty> = args.iter().map(|a| self.infer_value(a)).collect();
                // `assert`'s condition is branched on, so it must be `bool`
                // like any other condition (known-issues #164). The message
                // may be any value: it is shown as text.
                if name != "panic" {
                    if let (Some(c), Some(t)) = (args.first(), tys.first()) {
                        self.unify(t, &Ty::Scalar(DType::Bool), c.span(), Why::Condition);
                    }
                }
                i64t
            }
            _ => return None,
        })
    }

    /// The type of `base.method(args)`; the last arguments were given by
    /// `names`.
    fn infer_method(
        &mut self,
        base: &AstExpr,
        method: &str,
        (args, names): (&[AstExpr], &[String]),
        span: Span,
    ) -> Ty {
        self.using(base);
        for a in args {
            self.using(a);
        }
        if let AstExpr::Ident(id) = base {
            if self.lookup_local(&id.name).is_none()
                && self.reg.module.state_slot(&id.name).is_none()
            {
                // `Shape.Circle(r)`: a variant with a payload.
                let resolved = self.resolve_name(&id.name);
                if let Some(made) = self.infer_variant(&resolved, method, args, names, span) {
                    return made;
                }
                // `Point.origin()`: a method that takes no receiver.
                let is_type = self.reg.module.struct_def(&resolved).is_some()
                    || self.reg.module.enum_def(&resolved).is_some();
                let free = dotted::free_method(&resolved, method).filter(|_| is_type);
                if let Some(full) = free {
                    let (args, named) = joined_names(args, names);
                    let shown = format!("{}.{method}", id.name);
                    return self
                        .infer_named(&full, &shown, None, args, &named, span)
                        .unwrap_or(Ty::Unknown);
                }
                // `module.function(args)`.
                if self.reg.module.struct_def(&resolved).is_none()
                    && self.reg.module.enum_def(&resolved).is_none()
                    && !self.const_types.contains_key(&resolved)
                {
                    let file = super::resolve_qualifier(&id.name);
                    let mut callee = format!("{file}__{method}");
                    let brought = super::is_bring_qualifier(&id.name);
                    if !self.is_function(&callee) && brought {
                        // `process.exit(1)`: see `Lowerer::call_by_path`.
                        callee = self.resolve_name(method);
                    }
                    if self.is_function(&callee) {
                        let callee = Ident { name: callee, span };
                        let (args, named) = joined_names(args, names);
                        return self.infer_call(&callee, args, &named, span);
                    }
                    // Neither a value nor a file: nothing has this name. The
                    // call was taken for one of any function `method`.
                    if !brought {
                        self.infer(base);
                    }
                    for a in args {
                        let t = self.infer(a);
                        self.taint(&t);
                    }
                    return Ty::Unknown;
                }
            }
        }
        if let Some(enum_name) = super::get_qualified_enum_name(base) {
            let resolved = self.resolve_name(&enum_name);
            if let Some(made) = self.infer_variant(&resolved, method, args, names, span) {
                return made;
            }
        }
        // The receiver is not read by naming it: what the method does with
        // `self` decides (`note_argument`).
        let receiver = self.place(base).filter(|p| p.local.slot.is_some());
        if let Some(p) = &receiver {
            self.not_a_read(p);
        }
        let b = self.infer(base);
        let known = self.resolve_value(&b);
        if let Some((function, changes)) = self.extension(&known, method) {
            // The call of a function, with the receiver as its first
            // argument, whose type is known by now.
            let first = match changes && !matches!(base, AstExpr::RefMut { .. }) {
                true => AstExpr::RefMut {
                    expr: Box::new(base.clone()),
                    span: base.span(),
                },
                false => base.clone(),
            };
            let (args, named) = joined_names(args, names);
            let all: Vec<AstExpr> = [first].into_iter().chain(args.iter().cloned()).collect();
            if let Some(p) = &receiver {
                self.not_reads.remove(&(p.root.start.0, p.root.end.0));
            }
            let s = base.span();
            self.ahead = Some(((s.start.0, s.end.0), b));
            let callee = Ident {
                name: function,
                span,
            };
            let ret = self.infer_function_call(&callee, &all, &named, span);
            self.ahead = None;
            self.receiver_read(receiver.as_ref());
            return ret;
        }
        let decls = self.method_decls(&known, method);
        if let Some(p) = &receiver {
            self.not_reads.remove(&(p.root.start.0, p.root.end.0));
        }
        let to: Vec<_> = decls
            .iter()
            .filter_map(|(d, full)| self.param_at(d, full, method, 0))
            .collect();
        self.note_argument(base, &to, true, 0..0);
        self.receiver_read(receiver.as_ref());
        let (positional, named) = joined_names(args, names);
        self.note_arguments(&decls, method, 1, positional, &named);
        if let Some(to) = self.reached(&known, method) {
            let slots = match args.iter().find(|a| matches!(a, AstExpr::Splat { .. })) {
                Some(splat) => Err(placed::splat_refused(&to.shown, splat.span())),
                None => {
                    let params = Params {
                        full: to.full.as_deref(),
                        ..Params::of(&to.shown, "", &to.params)
                    };
                    slots_of(&params, args, names, span).map(Option::unwrap_or_default)
                }
            };
            return match self.reported(slots) {
                Some(slots) => {
                    let of = |slot: &usize| to.types.get(*slot).cloned().unwrap_or(Ty::Unknown);
                    let wanted: Vec<Ty> = slots.iter().map(of).collect();
                    self.infer_wanted(args, &wanted);
                    to.ret
                }
                None => {
                    self.infer_tainted(args);
                    to.ret
                }
            };
        }
        if let Some((params, ret)) = self.closure_field(&known, method) {
            let shown = format!("{}.{method}", self.name(&known));
            let judged = match args.len() - names.len() {
                given if given < args.len() => {
                    Err(placed::unnamed(&format!("`{shown}`"), args[given].span()))
                }
                given if given != params.len() => {
                    let n = params.len();
                    Err((
                        "E0109",
                        Box::new(placed::wrong_count(&shown, n, n, given, span)),
                    ))
                }
                _ => Ok(()),
            };
            match self.reported(judged) {
                Some(()) => self.infer_wanted(args, &params),
                None => self.infer_tainted(args),
            }
            return ret;
        }
        let known = match known {
            Ty::Array(e, _) if array_args::is_reading_method(method) => Ty::List(e),
            known => known,
        };
        if let Some(arity) =
            builtin_type(&known).and_then(|ty| dotted::builtin_method_arity(ty, method))
        {
            let spans: Vec<Span> = args.iter().map(AstExpr::span).collect();
            let judged = dotted::judge_builtin_call(method, arity, &spans, names, span);
            if self.reported(judged).is_none() {
                self.infer_tainted(args);
                return Ty::Unknown;
            }
        }
        let hints = match (&known, method) {
            (Ty::List(e), "push") | (Ty::Chan(e), "send") => Some(vec![(**e).clone()]),
            (Ty::Option(e) | Ty::Result(e, _), "unwrap_or") => Some(vec![(**e).clone()]),
            (Ty::List(e), "set") => Some(vec![Ty::Unknown, (**e).clone()]),
            (Ty::Map(k, v), "set") => Some(vec![(**k).clone(), (**v).clone()]),
            _ => None,
        };
        let arg_tys = self.infer_args_hinted(args, hints.as_deref());
        if let (Ty::Named(n), "clone", true) = (&known, method, args.is_empty()) {
            return Ty::Named(n.clone());
        }
        if let Some(t) = self.builtin_method(&known, method, &arg_tys, args) {
            return t;
        }
        // Closure combinators, extension methods: lowering's to type.
        self.taint(&b);
        for a in &arg_tys {
            self.taint(a);
        }
        Ty::Unknown
    }

    /// The receiver `p` was read, unless what the method does with it was
    /// noted as something else.
    fn receiver_read(&mut self, p: Option<&Place>) {
        let Some(p) = p else {
            return;
        };
        if self.not_reads.contains(&(p.root.start.0, p.root.end.0)) {
            return;
        }
        if let Some(slot) = &p.local.slot {
            self.writes.read(slot);
        }
    }

    /// The function `base.method(..)` calls for a `base` of type `b` when it
    /// is no method of that type, and whether it changes the receiver. As
    /// `Lowerer::call_extension`.
    fn extension(&mut self, b: &Ty, method: &str) -> Option<(String, bool)> {
        let known = matches!(
            b,
            Ty::Scalar(_)
                | Ty::Str
                | Ty::Named(_)
                | Ty::List(_)
                | Ty::Map(..)
                | Ty::Option(_)
                | Ty::Result(..)
                | Ty::Tuple(_)
        );
        if !known {
            return None;
        }
        if instances::is_generic_method(method) {
            let ty = self.ir_for_judgment(b);
            let own = dotted::generic_method(method, &ty, self.reg.module);
            if own.is_some() {
                return own;
            }
        }
        let builtin = builtin_type(b).and_then(|ty| dotted::builtin_method_arity(ty, method));
        let names = super::extensions_in_sight(&self.fn_full, method);
        let function = names.into_iter().find(|name| self.is_function(name))?;
        let extends = builtin.is_none()
            && self.reached(b, method).is_none()
            && self.closure_field(b, method).is_none();
        extends.then_some((function, false))
    }

    /// Whether `name` is the full name of a function.
    fn is_function(&self, name: &str) -> bool {
        self.reg.fn_sigs.contains_key(name) || self.reg.generic_fns.contains_key(name)
    }

    /// Types `args`, each expected to be the `wanted` at its place.
    fn infer_wanted(&mut self, args: &[AstExpr], wanted: &[Ty]) {
        let found = self.infer_args_hinted(args, Some(wanted));
        for ((e, found), wanted) in args.iter().zip(&found).zip(wanted) {
            self.expect(e, found, wanted, Why::Argument, None);
        }
    }

    /// Types the arguments of a call that is not judged further.
    fn infer_tainted(&mut self, args: &[AstExpr]) {
        for a in args {
            let t = self.infer(a);
            self.taint(&t);
        }
    }

    /// The call `callee(args)` where `callee` is a method and no function of
    /// the program; `None` where it is not that. As
    /// `Lowerer::call_as_function`.
    fn infer_as_function(
        &mut self,
        callee: &Ident,
        args: &[AstExpr],
        named: &[(String, AstExpr)],
        call: Span,
    ) -> Option<Ty> {
        let name = &callee.name;
        let resolved = self.resolve_name(name);
        let declared = dotted::is_declared(&resolved)
            || self.reg.generic_fns.contains_key(&resolved)
            || self.reg.inferred_fns.contains(&resolved)
            || self
                .reg
                .module
                .extern_fns
                .iter()
                .any(|f| f.name == resolved);
        let impls = self.reg.trait_dispatch.get(name);
        if declared || !dotted::names_method(name, impls, &self.fn_full) {
            return None;
        }
        let (all, names) = joined(args, named);
        let first = match args.first() {
            None => None,
            Some(first) => {
                let lent = match first {
                    AstExpr::Ref { expr, .. } | AstExpr::RefMut { expr, .. } => expr,
                    _ => first,
                };
                let local = match lent {
                    AstExpr::Ident(id) => self.lookup_local(&id.name),
                    _ => None,
                };
                let t = match local {
                    Some(t) => t,
                    None => {
                        let t = self.infer(lent);
                        let s = lent.span();
                        self.ahead = Some(((s.start.0, s.end.0), t.clone()));
                        t
                    }
                };
                let known = self.resolve_value(&t);
                if matches!(known, Ty::Param(_)) && !self.known_call_name(name) {
                    return Some(self.infer_method(lent, name, (&all[1..], &names), call));
                }
                Some(self.ir_for_judgment(&known))
            }
        };
        let at = (name.as_str(), callee.span);
        let meant = match dotted::method_meant(at, impls, first.as_ref(), self.reg.module) {
            Some(meant) => self.reported(meant),
            // What it is called on is not known, or a built-in is meant.
            None if self.known_call_name(name) => return None,
            None => None,
        };
        let full = match meant {
            None => {
                self.infer_tainted(&all);
                return Some(Ty::Unknown);
            }
            Some(Meant::Object) => {
                let lent = match &args[0] {
                    AstExpr::Ref { expr, .. } | AstExpr::RefMut { expr, .. } => expr,
                    first => first,
                };
                return Some(self.infer_method(lent, name, (&all[1..], &names), call));
            }
            Some(Meant::Method(full)) => full,
        };
        self.infer_named(&full, name, first.as_ref(), args, named, call)
    }

    /// The call of the method `full`, `name` in the program, with its
    /// receiver, a `first`, among the arguments. As `Lowerer::call_named`.
    fn infer_named(
        &mut self,
        full: &str,
        name: &str,
        first: Option<&IrType>,
        args: &[AstExpr],
        named: &[(String, AstExpr)],
        call: Span,
    ) -> Option<Ty> {
        if self.reg.generic_fns.contains_key(full) {
            let callee = Ident {
                name: full.to_owned(),
                span: call,
            };
            return Some(self.infer_function_call(&callee, args, named, call));
        }
        let (all, names) = joined(args, named);
        let decl = super::declaration_of(full)?;
        let (types, ret) = self.method_signature(full, first)?;
        for a in &all {
            self.using(a);
        }
        self.note_arguments(&[(decl.clone(), full.to_owned())], name, 0, args, named);
        let slots = match all.iter().find(|a| matches!(a, AstExpr::Splat { .. })) {
            Some(splat) => Err(placed::splat_refused(name, splat.span())),
            None => {
                let params = Params::of(name, full, &decl.params);
                slots_of(&params, &all, &names, call).map(Option::unwrap_or_default)
            }
        };
        match self.reported(slots) {
            Some(slots) => {
                let of = |slot: &usize| types.get(*slot).cloned().unwrap_or(Ty::Unknown);
                let wanted: Vec<Ty> = slots.iter().map(of).collect();
                self.infer_wanted(&all, &wanted);
            }
            None => self.infer_tainted(&all),
        }
        Some(self.ty_from_ir(&ret))
    }

    /// `Choice.Variant(args)`, for the choice with the full name `choice`;
    /// `None` when that is not what it is.
    fn infer_variant(
        &mut self,
        choice: &str,
        variant: &str,
        args: &[AstExpr],
        names: &[String],
        call: Span,
    ) -> Option<Ty> {
        let index = self
            .reg
            .module
            .enum_def(choice)?
            .iter()
            .position(|v| v == variant)?;
        let fields = self.reg.module.enum_variant_fields(choice);
        let fields = fields.and_then(|f| f.get(index).cloned());
        let wanted: Vec<Ty> = fields
            .unwrap_or_default()
            .iter()
            .map(|f| self.ty_from_ir(f))
            .collect();
        let shown = placed::variant_shown(choice, variant);
        let judged = match args.len() - names.len() {
            given if given < args.len() => {
                Err(placed::unnamed(&format!("`{shown}`"), args[given].span()))
            }
            given if given != wanted.len() => {
                let n = wanted.len();
                Err((
                    "E0109",
                    Box::new(placed::wrong_count(&shown, n, n, given, call)),
                ))
            }
            _ => Ok(()),
        };
        match self.reported(judged) {
            Some(()) => self.infer_wanted(args, &wanted),
            None => self.infer_tainted(args),
        }
        Some(Ty::Named(choice.to_owned()))
    }

    /// The method of the program `base.method` reaches for a `base` of type
    /// `b`: an inherent one, one a trait gives the type, or the trait's of a
    /// `dyn` value.
    fn reached(&mut self, b: &Ty, method: &str) -> Option<Reached> {
        let own = builtin_type(b).and_then(|ty| dotted::builtin_method_arity(ty, method));
        if own.is_some() {
            return None;
        }
        let (full, params, types, ret) = match b {
            Ty::Named(_)
            | Ty::Scalar(_)
            | Ty::Str
            | Ty::List(_)
            | Ty::Option(_)
            | Ty::Result(..)
            | Ty::Map(..)
            | Ty::Tuple(_)
            | Ty::Chan(_) => {
                let ty = self.ir_for_judgment(b);
                let impls = self.reg.trait_dispatch.get(method);
                let full = dotted::method_of(impls, &ty, method, self.reg.module)?;
                let params = placed::method_params(&full)?;
                let (types, ret) = self.method_signature(&full, Some(&ty))?;
                (Some(full), params, types, self.ty_from_ir(&ret))
            }
            Ty::Dyn(name) => {
                let methods = self.reg.module.trait_def(name)?;
                let sig = methods.iter().find(|m| m.name == method)?.clone();
                let params = dotted::trait_method_params(name, method)?;
                let types = sig.params.iter().map(|p| self.ty_from_ir(p)).collect();
                (None, params, types, self.ty_from_ir(&sig.ret))
            }
            _ => return None,
        };
        let after = |all: Vec<Ty>| all.into_iter().skip(1).collect();
        Some(Reached {
            full,
            shown: format!("{}.{method}", self.name(b).trim_start_matches("dyn ")),
            params: params.into_iter().skip(1).collect(),
            types: after(types),
            ret,
        })
    }

    /// The types the method `full` takes, `self` first, and gives, called on
    /// an `of`.
    fn method_signature(&mut self, full: &str, of: Option<&IrType>) -> Option<(Vec<Ty>, IrType)> {
        let generic = of.and_then(|ty| instances::signature_for(full, ty, self.reg.module));
        Some(match generic {
            Some((types, ret)) => (types.iter().map(|t| self.ty_from_ir(t)).collect(), ret),
            None => (self.params_of(full), self.reg.fn_sigs.get(full).cloned()?),
        })
    }

    /// What the closure held by the field `field` of a `b` takes and gives.
    fn closure_field(&mut self, b: &Ty, field: &str) -> Option<(Vec<Ty>, Ty)> {
        let Ty::Named(record) = b else {
            return None;
        };
        let fields = self.reg.module.struct_def(record)?;
        let ty = fields.iter().find(|(name, _)| name == field)?.1.clone();
        match self.ty_from_ir(&ty) {
            Ty::Fn(params, ret) => Some((params, *ret)),
            _ => None,
        }
    }

    /// The methods lowering gives lists, options, results, strings, maps
    /// and channels, with the types it gives them; `None` for others.
    fn builtin_method(
        &mut self,
        base: &Ty,
        method: &str,
        arg_tys: &[Ty],
        args: &[AstExpr],
    ) -> Option<Ty> {
        let i64t = Ty::Scalar(DType::I64);
        let boolt = Ty::Scalar(DType::Bool);
        let arg = |i: usize| args.get(i).map(|a| a.span()).unwrap_or(Span::at(0));
        Some(match (base, method, arg_tys.len()) {
            (Ty::List(_), "len", 0) => i64t,
            // The closure combinators: the closure takes the elements.
            (Ty::List(e), "map", 1) => {
                let r = self.fresh(Kind::Any);
                self.unify(
                    &arg_tys[0],
                    &Ty::Fn(vec![(**e).clone()], Box::new(r.clone())),
                    arg(0),
                    Why::Argument,
                );
                Ty::List(Box::new(r))
            }
            (Ty::List(e), "filter" | "any" | "all", 1) => {
                self.unify(
                    &arg_tys[0],
                    &Ty::Fn(vec![(**e).clone()], Box::new(boolt.clone())),
                    arg(0),
                    Why::Argument,
                );
                if method == "filter" {
                    Ty::List(e.clone())
                } else {
                    boolt
                }
            }
            (Ty::List(e), "fold", 2) => {
                let acc = arg_tys[0].clone();
                self.unify(
                    &arg_tys[1],
                    &Ty::Fn(vec![acc.clone(), (**e).clone()], Box::new(acc.clone())),
                    arg(1),
                    Why::Argument,
                );
                acc
            }
            (Ty::Option(e), "map", 1) => {
                let r = self.fresh(Kind::Any);
                self.unify(
                    &arg_tys[0],
                    &Ty::Fn(vec![(**e).clone()], Box::new(r.clone())),
                    arg(0),
                    Why::Argument,
                );
                Ty::Option(Box::new(r))
            }
            (Ty::List(e), "push", 1) => {
                self.unify(&arg_tys[0], e, arg(0), Why::Element);
                i64t
            }
            (Ty::List(e), "pop", 0) => (**e).clone(),
            (Ty::List(e), "get", 1) => {
                self.unify(&arg_tys[0], &i64t, arg(0), Why::Argument);
                (**e).clone()
            }
            (Ty::List(e), "set", 2) => {
                self.unify(&arg_tys[0], &i64t, arg(0), Why::Argument);
                self.unify(&arg_tys[1], e, arg(1), Why::Element);
                i64t
            }
            (Ty::Option(_), "is_some" | "is_none", 0) => boolt,
            (Ty::Option(e), "unwrap", 0) => (**e).clone(),
            (Ty::Option(e), "unwrap_or", 1) => {
                self.unify(&arg_tys[0], e, arg(0), Why::Argument);
                (**e).clone()
            }
            (Ty::Result(..), "is_ok" | "is_err", 0) => boolt,
            (Ty::Result(o, _), "unwrap", 0) => (**o).clone(),
            (Ty::Result(_, e), "unwrap_err", 0) => (**e).clone(),
            (Ty::Result(o, _), "unwrap_or", 1) => {
                self.unify(&arg_tys[0], o, arg(0), Why::Argument);
                (**o).clone()
            }
            (Ty::Str, "len" | "index", _) => i64t,
            (Ty::Str, "to_upper" | "to_lower" | "trim" | "slice" | "replace" | "repeat", _) => {
                Ty::Str
            }
            (Ty::Str, "contains" | "starts_with" | "ends_with" | "is_empty", _) => boolt,
            (Ty::Str, "find", _) => Ty::Option(Box::new(i64t)),
            (Ty::Str, "split", _) => Ty::List(Box::new(Ty::Str)),
            (Ty::Map(..), "len", 0) => i64t,
            (Ty::Map(k, v), "get", 1) => {
                self.unify(&arg_tys[0], k, arg(0), Why::Argument);
                Ty::Option(v.clone())
            }
            (Ty::Map(k, v), "set", 2) => {
                self.unify(&arg_tys[0], k, arg(0), Why::Argument);
                self.unify(&arg_tys[1], v, arg(1), Why::Element);
                i64t
            }
            (Ty::Map(k, _), "contains", 1) => {
                self.unify(&arg_tys[0], k, arg(0), Why::Argument);
                boolt
            }
            (Ty::Chan(e), "send", 1) => {
                self.unify(&arg_tys[0], e, arg(0), Why::Element);
                i64t
            }
            (Ty::Chan(e), "recv", 0) => (**e).clone(),
            (_, "clone", 0) => base.clone(),
            _ => return None,
        })
    }

    // ── Patterns ───────────────────────────────────────────────────────────

    fn bind_pattern(&mut self, p: &AstWhenPattern, scrutinee: &Ty) {
        let s = self.resolve_value(scrutinee);
        match p {
            AstWhenPattern::OptionSome { binding: Some(b) } => {
                let t = match s {
                    Ty::Option(e) => *e,
                    _ => Ty::Unknown,
                };
                self.bind(b, t);
            }
            AstWhenPattern::ResultOk { binding: Some(b) } => {
                let t = match s {
                    Ty::Result(o, _) => *o,
                    _ => Ty::Unknown,
                };
                self.bind(b, t);
            }
            AstWhenPattern::ResultErr { binding: Some(b) } => {
                let t = match s {
                    Ty::Result(_, e) => *e,
                    _ => Ty::Unknown,
                };
                self.bind(b, t);
            }
            AstWhenPattern::EnumVariant {
                enum_name,
                variant_name,
                bindings,
            } => {
                // A bare name with no enum is a binding of the whole value.
                if enum_name.is_empty() && bindings.is_empty() {
                    if let Ty::Named(n) = &s {
                        if self
                            .reg
                            .module
                            .enum_def(n)
                            .is_some_and(|vs| vs.iter().any(|v| v == variant_name))
                        {
                            return;
                        }
                    }
                    self.bind(variant_name, s.clone());
                    return;
                }
                let fields = match &s {
                    Ty::Named(n) => self.reg.module.enum_def(n).cloned().and_then(|vs| {
                        let i = vs.iter().position(|v| v == variant_name)?;
                        self.reg
                            .module
                            .enum_variant_fields(n)
                            .and_then(|fs| fs.get(i).cloned())
                    }),
                    _ => None,
                };
                for (i, b) in bindings.iter().enumerate() {
                    let t = match fields.as_ref().and_then(|fs| fs.get(i)).cloned() {
                        Some(f) => self.ty_from_ir(&f),
                        None => Ty::Unknown,
                    };
                    self.bind(b, t);
                }
            }
            AstWhenPattern::Tuple(subs) => {
                let parts = match s {
                    Ty::Tuple(ts) if ts.len() == subs.len() => ts,
                    _ => vec![Ty::Unknown; subs.len()],
                };
                for (sp, t) in subs.iter().zip(parts) {
                    self.bind_pattern(sp, &t);
                }
            }
            AstWhenPattern::Binding { name, pattern, .. } => {
                self.bind(name, s.clone());
                self.bind_pattern(pattern, &s);
            }
            AstWhenPattern::Or(alts) => {
                for a in alts {
                    self.bind_pattern(a, &s);
                }
            }
            AstWhenPattern::Struct { fields, .. } => {
                let def = match &s {
                    Ty::Named(n) => self.reg.module.struct_def(n).cloned(),
                    _ => None,
                };
                for (fname, fp) in fields {
                    let t = match def
                        .as_ref()
                        .and_then(|d| d.iter().find(|(n, _)| n == fname))
                        .map(|(_, t)| t.clone())
                    {
                        Some(ft) => self.ty_from_ir(&ft),
                        None => Ty::Unknown,
                    };
                    self.bind_pattern(fp, &t);
                }
            }
            AstWhenPattern::Slice { prefix, rest } => {
                let elem = match &s {
                    Ty::List(e) | Ty::Array(e, _) => (**e).clone(),
                    _ => Ty::Unknown,
                };
                for sp in prefix {
                    self.bind_pattern(sp, &elem);
                }
                if let Some(r) = rest {
                    let t = match &s {
                        Ty::List(_) | Ty::Array(..) => Ty::List(Box::new(elem)),
                        _ => Ty::Unknown,
                    };
                    self.bind(r, t);
                }
            }
            _ => {}
        }
    }
}

/// The least and the greatest whole number of type `d`, as far as a literal
/// can say.
fn whole_range(d: DType) -> (i128, i128) {
    match d {
        DType::I8 => (i8::MIN.into(), i8::MAX.into()),
        DType::U8 => (0, u8::MAX.into()),
        DType::I32 => (i32::MIN.into(), i32::MAX.into()),
        DType::U32 => (0, u32::MAX.into()),
        DType::U64 | DType::USize => (0, u64::MAX.into()),
        _ => (i64::MIN.into(), i64::MAX.into()),
    }
}

/// A method as the arguments of its call see it: what follows the receiver.
struct Reached {
    /// Its full name; `None` for one reached through `dyn`.
    full: Option<String>,
    shown: String,
    params: Vec<AstParam>,
    types: Vec<Ty>,
    ret: Ty,
}

/// The built-in type with methods of its own that `t` is.
fn builtin_type(t: &Ty) -> Option<BuiltinType> {
    Some(match t {
        Ty::List(_) => BuiltinType::List,
        Ty::Option(_) => BuiltinType::Option,
        Ty::Result(..) => BuiltinType::Result,
        Ty::Str => BuiltinType::Str,
        Ty::Map(..) => BuiltinType::Map,
        Ty::Chan(_) => BuiltinType::Chan,
        Ty::Scalar(_) => BuiltinType::Scalar,
        _ => return None,
    })
}

/// For each of `args`, the index of the parameter it goes to.
fn slots_of(
    params: &Params<'_>,
    args: &[AstExpr],
    names: &[String],
    call: Span,
) -> Result<Option<Vec<usize>>, placed::Refusal> {
    if args.iter().any(|a| matches!(a, AstExpr::Splat { .. })) {
        return Ok(None);
    }
    let spans: Vec<Span> = args.iter().map(AstExpr::span).collect();
    let by_name: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut slots = vec![0; args.len()];
    for (param, arg) in params.place(&spans, &by_name, call)?.iter().enumerate() {
        if let Some(arg) = arg {
            slots[*arg] = param;
        }
    }
    Ok(Some(slots))
}

/// The names a generic declaration's parameters bring into scope.
fn type_param_names(params: &[crate::parser::ast::AstGenericParam]) -> HashSet<String> {
    use crate::parser::ast::AstGenericParam as P;
    params
        .iter()
        .map(|p| match p {
            P::Type(n, _, _) | P::Hkt(n, _, _, _) => n.clone(),
            P::Const { name, .. } => name.clone(),
        })
        .collect()
}

fn closure_params(callee: &Callee, params: &[AstParam]) -> Vec<(Param, Takes)> {
    params
        .iter()
        .enumerate()
        .map(|(index, p)| {
            let param = Param {
                slot: Slot {
                    callee: callee.clone(),
                    index,
                },
                shown: "this closure".into(),
                name: p.name.name.clone(),
                declared: Some(p.name.span.merge(p.ty.span())),
            };
            (param, takes(&p.ty))
        })
        .collect()
}

fn is_callback(t: &AstType) -> bool {
    match t {
        AstType::Ref(inner, _) | AstType::RefMut(inner, _) => {
            matches!(inner.as_ref(), AstType::Fn { .. })
        }
        _ => matches!(t, AstType::Fn { .. }),
    }
}

/// How a parameter declared with type `t` takes its argument.
fn takes(t: &AstType) -> Takes {
    match t {
        AstType::RefMut(..) => Takes::MutRef,
        AstType::Ref(..) => Takes::Ref,
        _ => Takes::Value,
    }
}

fn is_int(d: DType) -> bool {
    matches!(
        d,
        DType::I64 | DType::I32 | DType::I8 | DType::U8 | DType::U32 | DType::U64 | DType::USize
    )
}

fn is_comparison(op: AstBinOp) -> bool {
    matches!(
        op,
        AstBinOp::CmpEq
            | AstBinOp::CmpNe
            | AstBinOp::CmpLt
            | AstBinOp::CmpLe
            | AstBinOp::CmpGt
            | AstBinOp::CmpGe
    )
}

/// Monomorphised and generic record names (`Box__i64`, `Box`) agree with
/// each other: instantiation is lowering's. Only instances of one generic
/// record agree. Names from one brought module share its prefix
/// (`geo__Point`, `geo__Line`) without being one type, and treating that
/// prefix as a template made every type of a module accept every other
/// (known issue #185).
fn loose_named(a: &str, b: &str, generics: &HashSet<String>) -> bool {
    match (generic_base(a, generics), generic_base(b, generics)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// The generic record `n` is, or is an instance of (`Box` for `Box__i64`,
/// `geo__Box` for `geo__Box__i64`): the longest `__`-delimited prefix of `n`
/// that names a generic template.
fn generic_base<'a>(n: &'a str, generics: &HashSet<String>) -> Option<&'a str> {
    if generics.contains(n) {
        return Some(n);
    }
    let mut end = n.len();
    while let Some(pos) = n[..end].rfind("__") {
        let prefix = &n[..pos];
        if generics.contains(prefix) {
            return Some(prefix);
        }
        end = pos;
    }
    None
}

fn returns_value(t: &AstType) -> bool {
    !matches!(t, AstType::Named(n, _) if n == "Infer" || n == "unit" || n == "()")
        && !matches!(t, AstType::Tuple(ts, _) if ts.is_empty())
}

fn expr_mentions(e: &crate::parser::ast::AstExpr, name: &str) -> bool {
    use crate::parser::ast::AstExpr;
    match e {
        AstExpr::Ident(id) => id.name == name,
        AstExpr::BinOp { lhs, rhs, .. } => expr_mentions(lhs, name) || expr_mentions(rhs, name),
        AstExpr::UnaryOp { expr, .. } => expr_mentions(expr, name),
        _ => false,
    }
}

pub(super) fn ast_mentions(t: &AstType, name: &str) -> bool {
    match t {
        AstType::Named(n, _) => n == name,
        AstType::Generic { name: n, args, .. } => {
            n == name || args.iter().any(|a| ast_mentions(a, name))
        }
        AstType::Tuple(ts, _) => ts.iter().any(|a| ast_mentions(a, name)),
        AstType::Option(e, _)
        | AstType::List(e, _)
        | AstType::Chan(e, _)
        | AstType::Atomic(e, _)
        | AstType::Mutex(e, _)
        | AstType::Grad(e, _)
        | AstType::Sparse(e, _)
        | AstType::WeakRef(e, _)
        | AstType::Ref(e, _)
        | AstType::RefMut(e, _)
        | AstType::Slice(e, _) => ast_mentions(e, name),
        AstType::Array { elem, len_expr, .. } => {
            ast_mentions(elem, name) || len_expr.as_ref().is_some_and(|e| expr_mentions(e, name))
        }
        AstType::Result(a, b, _) | AstType::Map(a, b, _) => {
            ast_mentions(a, name) || ast_mentions(b, name)
        }
        AstType::Fn { params, ret, .. } => {
            params.iter().any(|a| ast_mentions(a, name)) || ast_mentions(ret, name)
        }
        _ => false,
    }
}

// ── Instrumentation (milestone 1) ─────────────────────────────────────────

thread_local! {
    /// The report of the compile in progress, taken after the passes.
    static REPORT: std::cell::RefCell<Option<TypeckReport>> = const { std::cell::RefCell::new(None) };
    /// Whether the checks on this thread keep the types of local names.
    static KEEP_LOCALS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether this thread compiles for the types of local names alone.
pub(crate) fn keeps_locals() -> bool {
    KEEP_LOCALS.with(std::cell::Cell::get)
}

/// Runs `compile`, which checks a program on this thread, and returns what
/// the check found: nothing if it stopped before that.
pub(crate) fn findings_of(compile: impl FnOnce()) -> Option<Findings> {
    REPORT.with(|r| r.borrow_mut().take());
    KEEP_LOCALS.with(|k| k.set(true));
    compile();
    KEEP_LOCALS.with(|k| k.set(false));
    let report = REPORT.with(|r| r.borrow_mut().take())?;
    Some(Findings {
        locals: report.locals,
        warnings: report.warnings,
    })
}

/// What the checker solved of an expression's type, for lowering: the
/// parts it knows, the parts it leaves to lowering (`Open`: a type it does
/// not model touches them), and a generic body's type parameters (`Param`),
/// which lowering substitutes per instance. Normalized: a type with every
/// part known is `Known`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Hint {
    Known(IrType),
    Open,
    Param(String),
    List(Box<Hint>),
    Option(Box<Hint>),
    Result(Box<Hint>, Box<Hint>),
    Map(Box<Hint>, Box<Hint>),
    Chan(Box<Hint>),
    Task(Box<Hint>),
    Tuple(Vec<Hint>),
    Array(Box<Hint>, usize),
    Fn(Vec<Hint>, Box<Hint>),
    /// A literal of a generic record, by its type parameters: what `T` is in
    /// `Node { v: 1, kids: list() }`. Not a whole type: lowering names the
    /// instance.
    Record(Vec<(String, Hint)>),
}

impl Hint {
    /// The whole type, when every part of it is known.
    pub(crate) fn known(&self) -> Option<IrType> {
        Some(match self {
            Hint::Known(t) => t.clone(),
            Hint::Open | Hint::Param(_) | Hint::Record(_) => return None,
            Hint::List(e) => IrType::List(Box::new(e.known()?)),
            Hint::Option(e) => IrType::Option(Box::new(e.known()?)),
            Hint::Result(o, e) => IrType::ResultType(Box::new(o.known()?), Box::new(e.known()?)),
            Hint::Map(k, v) => IrType::Map(Box::new(k.known()?), Box::new(v.known()?)),
            Hint::Chan(e) => IrType::Chan(Box::new(e.known()?)),
            Hint::Task(e) => IrType::Task(Box::new(e.known()?)),
            Hint::Tuple(ts) => IrType::Tuple(ts.iter().map(Hint::known).collect::<Option<_>>()?),
            Hint::Array(e, n) => IrType::Array {
                elem: Box::new(e.known()?),
                len: *n,
            },
            Hint::Fn(ps, r) => IrType::Fn {
                params: ps.iter().map(Hint::known).collect::<Option<_>>()?,
                ret: Box::new(r.known()?),
            },
        })
    }

    /// Part `i`, when known: the element of a list, option, channel or task
    /// (0); a result's success (0) and error (1) sides; a map's key (0) and
    /// value (1).
    pub(crate) fn part(&self, i: usize) -> Option<IrType> {
        match self {
            Hint::Known(t) => match (t, i) {
                (IrType::List(e) | IrType::Option(e) | IrType::Chan(e) | IrType::Task(e), 0) => {
                    Some((**e).clone())
                }
                (IrType::ResultType(a, _) | IrType::Map(a, _), 0) => Some((**a).clone()),
                (IrType::ResultType(_, b) | IrType::Map(_, b), 1) => Some((**b).clone()),
                _ => None,
            },
            Hint::List(e) | Hint::Option(e) | Hint::Chan(e) | Hint::Task(e) if i == 0 => e.known(),
            Hint::Result(a, b) | Hint::Map(a, b) => match i {
                0 => a.known(),
                1 => b.known(),
                _ => None,
            },
            _ => None,
        }
    }

    /// With each type parameter replaced by `subs`' type for it (open when
    /// `subs` has none).
    pub(crate) fn instantiate(&self, subs: &HashMap<String, IrType>) -> Hint {
        let sub = |h: &Hint| Box::new(h.instantiate(subs));
        let h = match self {
            Hint::Param(n) => return subs.get(n).cloned().map_or(Hint::Open, Hint::Known),
            Hint::Known(_) | Hint::Open => return self.clone(),
            Hint::List(e) => Hint::List(sub(e)),
            Hint::Option(e) => Hint::Option(sub(e)),
            Hint::Result(a, b) => Hint::Result(sub(a), sub(b)),
            Hint::Map(a, b) => Hint::Map(sub(a), sub(b)),
            Hint::Chan(e) => Hint::Chan(sub(e)),
            Hint::Task(e) => Hint::Task(sub(e)),
            Hint::Tuple(ts) => Hint::Tuple(ts.iter().map(|t| t.instantiate(subs)).collect()),
            Hint::Array(e, n) => Hint::Array(sub(e), *n),
            Hint::Fn(ps, r) => Hint::Fn(ps.iter().map(|t| t.instantiate(subs)).collect(), sub(r)),
            Hint::Record(ps) => {
                let solved = |(p, h): &(String, Hint)| (p.clone(), h.instantiate(subs));
                Hint::Record(ps.iter().map(solved).collect())
            }
        };
        h.normalized()
    }

    fn normalized(self) -> Hint {
        match self.known() {
            Some(t) => Hint::Known(t),
            None => self,
        }
    }
}

/// `IRIS_TYPECK`: `report` prints what the checker finds, `compare` also
/// checks its types against the compiled module's. `off`: the checker does
/// not run.
pub(crate) fn mode() -> Option<String> {
    std::env::var("IRIS_TYPECK")
        .ok()
        .filter(|m| m == "report" || m == "compare")
}

/// Every value lowering makes is typed when it is made -- `IrType` has no
/// "not yet known" -- but lowering could still push a value and record no
/// type for it: its own defect, an internal error.
pub(crate) fn check_typed(module: &IrModule) -> Result<(), crate::error::LowerError> {
    for func in module.functions() {
        for block in func.blocks() {
            for instr in &block.instrs {
                let Some(result) = instr.result() else {
                    continue;
                };
                if func.value_type(result).is_none() {
                    let mut d = Diagnostic::error(format!(
                        "internal compiler error: lowering left a value in `{}` without a type",
                        func.name
                    ))
                    .with_code("E0900");
                    if let Some(byte) = func.span_table.get_for_val(result).filter(|b| *b > 0) {
                        d = d.with_primary_span(byte, byte + 1, None);
                    }
                    return Err(crate::error::LowerError::rich("E0900", d));
                }
            }
        }
    }
    Ok(())
}

/// Whether the checker runs: always, unless `IRIS_TYPECK=off`.
pub(crate) fn enabled() -> bool {
    std::env::var("IRIS_TYPECK").map_or(true, |m| m != "off")
}

/// The checker's errors as lowering errors, to report when lowering
/// accepted the program.
pub(crate) fn take_errors() -> Vec<crate::error::LowerError> {
    // `report` and `compare` observe: the errors are printed after the
    // passes instead, so a corpus run sees every program's findings.
    if mode().is_some() {
        return Vec::new();
    }
    REPORT.with(|r| {
        let mut slot = r.borrow_mut();
        let Some(report) = slot.as_mut() else {
            return Vec::new();
        };
        let errors = std::mem::take(&mut report.errors);
        // Keep the report for the instrumentation, which counts them.
        report.reported = errors.len();
        if std::env::var("IRIS_TYPECK_ORIGIN").is_ok() {
            for d in &errors {
                eprintln!(
                    "typeck-reported: [{}] at byte {:?}",
                    d.code.as_deref().unwrap_or("?"),
                    d.primary_span()
                );
            }
        }
        errors
            .into_iter()
            .map(|d| {
                let code = crate::explain::codes()
                    .find(|c| d.code.as_deref() == Some(*c))
                    .unwrap_or("E0202");
                crate::error::LowerError::rich(code, d)
            })
            .collect()
    })
}

/// The checker's warnings about the program that was lowered last.
pub(crate) fn take_warnings() -> Vec<Diagnostic> {
    // They are for `findings_of`.
    if keeps_locals() {
        return Vec::new();
    }
    REPORT.with(|r| {
        let mut slot = r.borrow_mut();
        let mut warnings = slot
            .as_mut()
            .map(|report| std::mem::take(&mut report.warnings))
            .unwrap_or_default();
        warnings.sort_by_key(|w| w.spans.first().map(|s| s.start));
        warnings
    })
}

/// Store the checker's report for error reporting. Its types and hints are
/// already in the HIR (`HirModule::absorb`), which is the only thing lowering
/// reads them from.
pub(crate) fn publish(report: TypeckReport) {
    REPORT.with(|r| *r.borrow_mut() = Some(report));
}

/// What the checker solved of the type of the expression at `span` (see
/// `Hint`): an empty `list()`'s elements, the other side of an `ok` or
/// `err`, a literal's width -- what lowering cannot know alone. Read from
/// the HIR: the checker's report is absorbed there before lowering starts.
pub(crate) fn hint(span: Span) -> Option<Hint> {
    crate::hir::hint(span)
}

/// The return type the checker solved for `name`, declared `-> Infer`.
pub(crate) fn solved_return(name: &str) -> Option<IrType> {
    crate::hir::return_type(name)
}

/// Forget the previous compile's HIR when a new one starts.
pub(crate) fn clear_hints() {
    crate::hir::clear();
}

fn position(module: &IrModule, byte: u32) -> String {
    match module.source.as_deref().and_then(|s| {
        s.locate(byte)
            .map(|(f, l, c)| (s.files[f].name.clone(), l, c))
    }) {
        Some((f, l, c)) => format!("{f}:{l}:{c}"),
        None => format!("byte {byte}"),
    }
}

/// Right after lowering, with `compare`: check the checker's types against
/// the module's -- before inlining and async lowering give many values one
/// position.
pub(crate) fn compare_after_lowering(module: &IrModule) {
    if mode().as_deref() != Some("compare") {
        return;
    }
    let Some(report) = REPORT.with(|r| r.borrow().clone()) else {
        return;
    };
    let m = module;
    let mut by_start: HashMap<u32, Vec<IrType>> = HashMap::new();
    for ((start, _), t) in &report.types {
        by_start.entry(*start).or_default().push(t.clone());
    }
    let (mut agree, mut disagree, mut unmatched) = (0usize, 0usize, 0usize);
    let mut shown = 0usize;
    let show_origin = std::env::var_os("IRIS_TYPECK_ORIGIN").is_some();
    for func in m.functions() {
        for block in func.blocks() {
            for instr in &block.instrs {
                let Some(result) = instr.result() else {
                    continue;
                };
                // A string constant's type is never in doubt, and lowering
                // makes many of its own (panic messages) at a statement's
                // position.
                if matches!(instr, IrInstr::ConstStr { .. }) {
                    continue;
                }
                let Some(byte) = func.span_table.get_for_val(result) else {
                    continue;
                };
                // Position 0: code the parser synthesised (generators).
                if byte == 0 {
                    continue;
                }
                let Some(ir) = func.value_type(result) else {
                    continue;
                };
                let candidates = by_start.get(&byte);
                // Several expressions start at one byte (`a` and `a + b`):
                // the value agrees with any of them, and is not compared when
                // one of them was not typed.
                // A function passed as a value is wrapped in a lambda whose
                // call to it keeps the name's position: its result is the
                // function's.
                let wrapper_call = |c: &IrType| {
                    func.name.starts_with("__lambda_")
                        && matches!(c, IrType::Fn { ret, .. } if same_type(ret, ir, &m.generic_struct_names))
                };
                // The checker types a name lent with `&mut` by the borrow and
                // `&mut place` by the place. Lowering reads the first through
                // its cell and makes a borrow of the second.
                let through_borrow = |c: &IrType| {
                    let (lent, value) = match instr {
                        IrInstr::CellLoad { .. } => (c, ir),
                        IrInstr::Borrow { is_mut: true, .. } => (ir, c),
                        _ => return false,
                    };
                    matches!(lent, IrType::MutRef(inner) if same_type(inner, value, &m.generic_struct_names))
                };
                if candidates.is_some_and(|cs| {
                    cs.iter().any(|c| {
                        same_type(c, ir, &m.generic_struct_names)
                            || wrapper_call(c)
                            || through_borrow(c)
                    })
                }) {
                    agree += 1;
                } else if candidates.is_none() || report.untyped_starts.contains(&byte) {
                    unmatched += 1;
                } else {
                    disagree += 1;
                    if show_origin && shown < 60 {
                        eprintln!("typeck-origin: {}: {instr:?}", position(m, byte));
                    }
                    if shown < 60 {
                        shown += 1;
                        let ours: Vec<String> = candidates
                            .into_iter()
                            .flatten()
                            .map(|c| c.to_string())
                            .collect();
                        eprintln!(
                            "typeck-differ: {}: ir `{}`, typeck `{}` (in {})",
                            position(m, byte),
                            ir,
                            ours.join("` or `"),
                            func.name
                        );
                    }
                }
            }
        }
    }
    eprintln!("typeck-compare: agree {agree} disagree {disagree} unmatched {unmatched}");
}

/// After the pass pipeline: print the checker's findings. Lines are
/// prefixed `typeck-` so a harness can read them.
pub(crate) fn after_passes(module: &IrModule) {
    let Some(report) = REPORT.with(|r| r.borrow_mut().take()) else {
        return;
    };
    if mode().is_none() {
        return;
    }
    for d in &report.errors {
        let b = d.spans.first().map(|s| s.start).unwrap_or(0);
        eprintln!(
            "typeck-error: {}: [{}] {}",
            position(module, b),
            d.code.as_deref().unwrap_or("?"),
            d.message
        );
    }
    for d in &report.literal_coercions {
        let b = d.spans.first().map(|s| s.start).unwrap_or(0);
        eprintln!("typeck-doubtful: {}: {}", position(module, b), d.message);
    }
    eprintln!(
        "typeck-stats: expressions {} typed {} reported {}",
        report.expressions, report.typed, report.reported
    );
}

/// Equal as the programmer sees them: records, choices and trait objects
/// by name, function types by result.
fn same_type(a: &IrType, b: &IrType, generics: &HashSet<String>) -> bool {
    let same = |x: &IrType, y: &IrType| same_type(x, y, generics);
    match (a, b) {
        (IrType::Struct { name: x, .. }, IrType::Struct { name: y, .. }) => {
            x == y || loose_named(x, y, generics)
        }
        (IrType::Enum { name: x, .. }, IrType::Enum { name: y, .. }) => x == y,
        (IrType::Struct { name: x, .. }, IrType::Enum { name: y, .. })
        | (IrType::Enum { name: x, .. }, IrType::Struct { name: y, .. }) => x == y,
        (IrType::TraitObject { name: x, .. }, IrType::TraitObject { name: y, .. }) => x == y,
        (IrType::Fn { ret: r1, .. }, IrType::Fn { ret: r2, .. }) => same(r1, r2),
        (IrType::List(x), IrType::List(y))
        | (IrType::Option(x), IrType::Option(y))
        | (IrType::Chan(x), IrType::Chan(y))
        | (IrType::Task(x), IrType::Task(y)) => same(x, y),
        (IrType::Map(a1, b1), IrType::Map(a2, b2))
        | (IrType::ResultType(a1, b1), IrType::ResultType(a2, b2)) => same(a1, a2) && same(b1, b2),
        (IrType::Tuple(xs), IrType::Tuple(ys)) => {
            xs.len() == ys.len() && xs.iter().zip(ys).all(|(x, y)| same(x, y))
        }
        (IrType::Array { elem: e1, len: l1 }, IrType::Array { elem: e2, len: l2 }) => {
            l1 == l2 && same(e1, e2)
        }
        _ => a == b,
    }
}
