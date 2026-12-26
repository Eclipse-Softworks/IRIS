//! The arguments of a call, matched with the callee's parameters.
//!
//! `f(1, z = 3)`, `p.m(1, z = 3)`, `lib.f(1)`, `shape.scale(by = 2)` and
//! `Shape.Circle(1.0)` are judged here, by the type checker and by both walks
//! of lowering: how many arguments there are, which parameter a name means,
//! and where a default fills a gap.

use crate::diagnostics::Diagnostic;
use crate::error::LowerError;
use crate::ir::instr::IrInstr;
use crate::ir::types::IrType;
use crate::ir::value::ValueId;
use crate::parser::ast::{AstExpr, AstParam, AstUnaryOp, Ident};
use crate::parser::lexer::Span;
use crate::thir::{ThirBlock, ThirExpr, ThirExprKind, ThirType};

use super::hints::{self, closest};
use super::thir_bridge::{push_synth_marker, synth_marker_span, SynthMarker};
use super::{signature_of, Lowerer, CURRENT_METHOD_ASTS};

/// Why a call is refused: the error's code and what it says.
pub(super) type Refusal = (&'static str, Box<Diagnostic>);

/// The parameters a call's arguments are matched with; a method's receiver is
/// not among them.
pub(super) struct Params<'a> {
    /// The callee as the program writes it.
    pub shown: &'a str,
    /// Its full name, when it is a declared function or method.
    pub full: Option<&'a str>,
    pub names: Vec<&'a str>,
    /// Which of them have a default.
    pub optional: Vec<bool>,
}

impl<'a> Params<'a> {
    pub(super) fn of(shown: &'a str, full: &'a str, params: &'a [AstParam]) -> Self {
        Params {
            shown,
            full: Some(full),
            names: params.iter().map(|p| p.name.name.as_str()).collect(),
            optional: params.iter().map(|p| p.default.is_some()).collect(),
        }
    }

    /// For each parameter, the argument it gets: its index in `given`, or
    /// `None` where the default fills the gap. The last `named.len()`
    /// arguments were given by those names.
    pub(super) fn place(
        &self,
        given: &[Span],
        named: &[&str],
        call: Span,
    ) -> Result<Vec<Option<usize>>, Refusal> {
        let positional = given.len() - named.len();
        let mut slots = vec![None; self.names.len()];
        if positional > slots.len() {
            return Err(self.wrong_count(given.len(), call));
        }
        for (i, slot) in slots.iter_mut().enumerate().take(positional) {
            *slot = Some(i);
        }
        for (i, name) in named.iter().enumerate() {
            let arg = positional + i;
            let rejected = |message: String| {
                let at = given[arg];
                let diag = Diagnostic::error(message).with_primary_span(at.start.0, at.end.0, None);
                ("E0108", Box::new(self.with_signature(diag)))
            };
            let Some(param) = self.names.iter().position(|p| p == name) else {
                let meant = closest(name, self.names.iter().copied())
                    .map(|near| format!(" -- did you mean `{near}`?"))
                    .unwrap_or_default();
                return Err(rejected(format!(
                    "`{}` has no parameter named `{name}`{meant}",
                    self.shown
                )));
            };
            if slots[param].is_some() {
                return Err(rejected(format!(
                    "parameter `{name}` of `{}` is supplied more than once",
                    self.shown
                )));
            }
            slots[param] = Some(arg);
        }
        let missing = (0..slots.len()).find(|&i| slots[i].is_none() && !self.optional[i]);
        match missing {
            None => Ok(slots),
            Some(_) if named.is_empty() && given.len() < self.required() => {
                Err(self.wrong_count(given.len(), call))
            }
            Some(i) => {
                let diag = Diagnostic::error(format!(
                    "parameter `{}` of `{}` has no argument and no default value",
                    self.names[i], self.shown
                ))
                .with_primary_span(call.start.0, call.end.0, None);
                Err(("E0109", Box::new(self.with_signature(diag))))
            }
        }
    }

    fn required(&self) -> usize {
        self.optional.iter().filter(|optional| !**optional).count()
    }

    fn wrong_count(&self, given: usize, call: Span) -> Refusal {
        let (required, max) = (self.required(), self.names.len());
        let diag = wrong_count(self.shown, required, max, given, call);
        ("E0109", Box::new(self.with_signature(diag)))
    }

    fn with_signature(&self, diag: Diagnostic) -> Diagnostic {
        match self.full.and_then(signature_of) {
            Some(signature) => diag.with_note(format!("declared as `{signature}`")),
            None => diag,
        }
    }
}

/// "`f` takes 2 arguments but 3 were given".
pub(super) fn wrong_count(
    shown: &str,
    required: usize,
    max: usize,
    given: usize,
    call: Span,
) -> Diagnostic {
    let takes = if required == max {
        format!(
            "{required} {}",
            if max == 1 { "argument" } else { "arguments" }
        )
    } else {
        format!("{required} to {max} arguments")
    };
    let were = if given == 1 { "was" } else { "were" };
    Diagnostic::error(format!("`{shown}` takes {takes} but {given} {were} given"))
        .with_primary_span(call.start.0, call.end.0, None)
}

/// Names given to the arguments of something whose parameters have none:
/// a built-in, an external function, a closure, a variant.
pub(super) fn unnamed(shown: &str, at: Span) -> Refusal {
    let diag = Diagnostic::error(format!(
        "named arguments are not supported when calling {shown}"
    ))
    .with_primary_span(at.start.0, at.end.0, None)
    .with_help(
        "only the parameters of a function or method defined in the program have names here; \
         pass the arguments by position"
            .to_string(),
    );
    ("E0108", Box::new(diag))
}

/// `p.m(..xs)`: a method takes its arguments one by one.
pub(super) fn splat_refused(shown: &str, at: Span) -> Refusal {
    let diag = Diagnostic::error(format!(
        "`..` cannot give the arguments of `{shown}`: only a function called by its name takes them"
    ))
    .with_primary_span(at.start.0, at.end.0, None);
    ("E0108", Box::new(diag))
}

/// A callee as the program writes it: `lib.f` for `lib__f`, and `P.m` for the
/// method `P__m`.
pub(super) fn written(full: &str) -> String {
    let method = CURRENT_METHOD_ASTS.with(|m| {
        let methods = m.borrow();
        let own = &methods.get(full)?.name.name;
        let of = full.strip_suffix(own.as_str())?.strip_suffix("__")?;
        Some(format!("{}.{own}", of.rsplit("__").next().unwrap_or(of)))
    });
    if let Some(method) = method {
        return method;
    }
    match super::declaring_module(full) {
        Some(file) => {
            let own = &full[file.len() + 2..];
            format!("{}.{own}", file.rsplit("__").next().unwrap_or(&file))
        }
        None => full.to_owned(),
    }
}

/// An expression of either tree lowering walks, as a call's argument.
pub(super) trait Arg: Clone {
    fn at(&self) -> Span;
    fn is_splat(&self) -> bool;
    /// Whether it is `&e`.
    fn is_shared_ref(&self) -> bool;
    /// Whether it is `&mut e`.
    fn is_mut_ref(&self) -> bool;
    /// `x` for `&x` and `&mut x`.
    fn lent(&self) -> &Self;
    /// `&mut e`, for this `e`.
    fn to_mut_ref(&self) -> Self;
    /// Whether it only reads a variable or a part of one: evaluating it
    /// again does nothing.
    fn is_place(&self) -> bool;
    /// The local variable `name`, read at `at`.
    fn local(name: &str, at: Span) -> Self;
    /// The name it is, if it is only that.
    fn name(&self) -> Option<&str>;
    /// The full name of the item it is, written `file.Item`.
    fn qualified_name(&self) -> Option<String>;
    /// The default value `e` of a parameter.
    fn default_value(e: &AstExpr) -> Self;
    fn lower(
        &self,
        lowerer: &mut Lowerer<'_>,
        expected: Option<&IrType>,
    ) -> Result<(ValueId, IrType), LowerError>;
    fn consume(
        &self,
        lowerer: &mut Lowerer<'_>,
        value: ValueId,
        ty: IrType,
    ) -> Result<(ValueId, IrType), LowerError>;
    /// Its value `value` lent as the receiver of a `self: &mut T` method.
    fn lend_mut(
        &self,
        lowerer: &mut Lowerer<'_>,
        value: ValueId,
        ty: &IrType,
    ) -> Result<ValueId, LowerError>;
    /// `self.clone()`, for a type without a `clone` of its own.
    fn clone_value(
        &self,
        lowerer: &mut Lowerer<'_>,
        value: ValueId,
        ty: IrType,
        call: Span,
    ) -> Result<(ValueId, IrType), LowerError>;
    /// A call of the function `callee`, whose name is written at `at`.
    fn call(
        lowerer: &mut Lowerer<'_>,
        callee: &str,
        at: Span,
        args: &[Self],
        named: &[(String, Self)],
        call: Span,
    ) -> Result<(ValueId, IrType), LowerError>;
    /// The error for a method the built-in type `ty` does not have.
    fn no_method(ty: &IrType, method: &str, base: &Self, args: &[Self], call: Span) -> LowerError;
}

impl Arg for AstExpr {
    fn at(&self) -> Span {
        self.span()
    }

    fn is_splat(&self) -> bool {
        matches!(self, AstExpr::Splat { .. })
    }

    fn is_shared_ref(&self) -> bool {
        matches!(self, AstExpr::Ref { .. })
    }

    fn is_mut_ref(&self) -> bool {
        matches!(self, AstExpr::RefMut { .. })
    }

    fn lent(&self) -> &Self {
        match self {
            AstExpr::Ref { expr, .. } | AstExpr::RefMut { expr, .. } => expr,
            _ => self,
        }
    }

    fn to_mut_ref(&self) -> Self {
        AstExpr::RefMut {
            expr: Box::new(self.clone()),
            span: self.span(),
        }
    }

    fn is_place(&self) -> bool {
        match self.lent() {
            AstExpr::Ident(_) => true,
            AstExpr::FieldAccess { base, .. } | AstExpr::TupleIndex { base, .. } => base.is_place(),
            _ => false,
        }
    }

    fn local(name: &str, at: Span) -> Self {
        AstExpr::Ident(Ident {
            name: name.to_owned(),
            span: at,
        })
    }

    fn name(&self) -> Option<&str> {
        match self {
            AstExpr::Ident(id) => Some(&id.name),
            _ => None,
        }
    }

    fn qualified_name(&self) -> Option<String> {
        super::get_qualified_enum_name(self)
    }

    fn default_value(e: &AstExpr) -> Self {
        if is_literal(e) {
            return e.clone();
        }
        AstExpr::Block(crate::parser::ast::AstBlock {
            scope_id: 0,
            stmts: Vec::new(),
            tail: None,
            span: default_marker(e),
        })
    }

    fn lower(
        &self,
        lowerer: &mut Lowerer<'_>,
        expected: Option<&IrType>,
    ) -> Result<(ValueId, IrType), LowerError> {
        lowerer.lower_expr_for_expected_ty(self, expected)
    }

    fn consume(
        &self,
        lowerer: &mut Lowerer<'_>,
        value: ValueId,
        ty: IrType,
    ) -> Result<(ValueId, IrType), LowerError> {
        lowerer.consume_owned_ast(self, value, ty)
    }

    fn lend_mut(
        &self,
        lowerer: &mut Lowerer<'_>,
        value: ValueId,
        ty: &IrType,
    ) -> Result<ValueId, LowerError> {
        match self {
            AstExpr::RefMut { expr, .. } => lowerer.lend_receiver_mut_ast(expr, value, ty),
            _ => lowerer.lend_receiver_mut_ast(self, value, ty),
        }
    }

    fn clone_value(
        &self,
        lowerer: &mut Lowerer<'_>,
        value: ValueId,
        ty: IrType,
        call: Span,
    ) -> Result<(ValueId, IrType), LowerError> {
        lowerer.emit_clone_method_call_ast(self, value, ty, call)
    }

    fn call(
        lowerer: &mut Lowerer<'_>,
        callee: &str,
        at: Span,
        args: &[Self],
        named: &[(String, Self)],
        call: Span,
    ) -> Result<(ValueId, IrType), LowerError> {
        let callee = Ident {
            name: callee.to_owned(),
            span: at,
        };
        lowerer.lower_call(&callee, args, named, call)
    }

    fn no_method(ty: &IrType, method: &str, base: &Self, args: &[Self], call: Span) -> LowerError {
        super::method_on_builtin_type(ty, method, base, args, call)
    }
}

impl Arg for ThirExpr {
    fn at(&self) -> Span {
        self.span
    }

    fn is_splat(&self) -> bool {
        matches!(self.kind, ThirExprKind::Splat(_))
    }

    fn is_shared_ref(&self) -> bool {
        matches!(self.kind, ThirExprKind::Ref(_))
    }

    fn is_mut_ref(&self) -> bool {
        matches!(self.kind, ThirExprKind::RefMut(_))
    }

    fn lent(&self) -> &Self {
        match &self.kind {
            ThirExprKind::Ref(expr) | ThirExprKind::RefMut(expr) => expr,
            _ => self,
        }
    }

    fn to_mut_ref(&self) -> Self {
        ThirExpr {
            kind: ThirExprKind::RefMut(Box::new(self.clone())),
            ty: self.ty.clone(),
            span: self.span,
        }
    }

    fn is_place(&self) -> bool {
        match &self.lent().kind {
            ThirExprKind::Value { .. } => true,
            ThirExprKind::Field { base, .. } | ThirExprKind::TupleIndex { base, .. } => {
                base.is_place()
            }
            _ => false,
        }
    }

    fn local(name: &str, at: Span) -> Self {
        ThirExpr {
            kind: ThirExprKind::Value {
                name: name.to_owned(),
                resolution: crate::hir::Resolution::Local,
            },
            ty: ThirType::Open,
            span: at,
        }
    }

    fn name(&self) -> Option<&str> {
        match &self.kind {
            ThirExprKind::Value { name, .. } => Some(name),
            _ => None,
        }
    }

    fn qualified_name(&self) -> Option<String> {
        super::get_qualified_enum_name_thir(self)
    }

    fn default_value(e: &AstExpr) -> Self {
        ThirExpr {
            kind: ThirExprKind::Block(ThirBlock {
                scope_id: 0,
                stmts: Vec::new(),
                tail: None,
                span: default_marker(e),
            }),
            ty: ThirType::Open,
            span: e.span(),
        }
    }

    fn lower(
        &self,
        lowerer: &mut Lowerer<'_>,
        expected: Option<&IrType>,
    ) -> Result<(ValueId, IrType), LowerError> {
        lowerer.lower_thir_expr_for_expected_ty(self, expected)
    }

    fn consume(
        &self,
        lowerer: &mut Lowerer<'_>,
        value: ValueId,
        ty: IrType,
    ) -> Result<(ValueId, IrType), LowerError> {
        lowerer.consume_owned_thir(self, value, ty)
    }

    fn lend_mut(
        &self,
        lowerer: &mut Lowerer<'_>,
        value: ValueId,
        ty: &IrType,
    ) -> Result<ValueId, LowerError> {
        match &self.kind {
            ThirExprKind::RefMut(lent) => lowerer.lend_receiver_mut_thir(lent, value, ty),
            _ => lowerer.lend_receiver_mut_thir(self, value, ty),
        }
    }

    fn clone_value(
        &self,
        lowerer: &mut Lowerer<'_>,
        value: ValueId,
        ty: IrType,
        call: Span,
    ) -> Result<(ValueId, IrType), LowerError> {
        lowerer.emit_clone_method_call_thir(self, value, ty, call)
    }

    fn call(
        lowerer: &mut Lowerer<'_>,
        callee: &str,
        _at: Span,
        args: &[Self],
        named: &[(String, Self)],
        call: Span,
    ) -> Result<(ValueId, IrType), LowerError> {
        lowerer.lower_thir_call(callee, args, named, call)
    }

    fn no_method(ty: &IrType, method: &str, base: &Self, args: &[Self], call: Span) -> LowerError {
        super::method_on_builtin_type_thir(ty, method, base, args, call)
    }
}

/// A literal means the same wherever it stands.
fn is_literal(e: &AstExpr) -> bool {
    match e {
        AstExpr::IntLit { .. }
        | AstExpr::FloatLit { .. }
        | AstExpr::BoolLit { .. }
        | AstExpr::StringLit { .. } => true,
        AstExpr::UnaryOp {
            op: AstUnaryOp::Neg,
            expr,
            ..
        } => is_literal(expr),
        _ => false,
    }
}

fn default_marker(e: &AstExpr) -> Span {
    synth_marker_span(push_synth_marker(SynthMarker::Default(e.clone())))
}

/// What a dotted call reaches, for lowering its arguments.
pub(super) struct Method<'a> {
    /// Its full name; `None` for a method of a trait object.
    pub full: Option<&'a str>,
    /// Its declaration's parameters, the receiver first, where known.
    pub params: Option<&'a [AstParam]>,
    /// Their types, the receiver's first.
    pub types: &'a [IrType],
    pub shown: &'a str,
}

/// The declaration of the method with the full name `full`.
pub(super) fn method_params(full: &str) -> Option<Vec<AstParam>> {
    CURRENT_METHOD_ASTS.with(|m| m.borrow().get(full).map(|f| f.params.clone()))
}

/// The last `names.len()` of `args` apart, each with its name.
pub(super) fn joined_names<'e, E: Clone>(
    args: &'e [E],
    names: &[String],
) -> (&'e [E], Vec<(String, E)>) {
    let (args, named) = args.split_at(args.len() - names.len());
    (
        args,
        names.iter().cloned().zip(named.iter().cloned()).collect(),
    )
}

/// The arguments of a call as one list, and the names of the last ones.
pub(super) fn joined<E: Clone>(args: &[E], named: &[(String, E)]) -> (Vec<E>, Vec<String>) {
    let all = args.iter().chain(named.iter().map(|(_, e)| e));
    let names = named.iter().map(|(name, _)| name.clone());
    (all.cloned().collect(), names.collect())
}

impl Lowerer<'_> {
    /// The arguments of a call of `shown`, which is `full`, completed: see
    /// `complete_args`. `None` where they stay as they are.
    pub(super) fn completed<E: Arg>(
        &self,
        full: &str,
        shown: &str,
        args: &[E],
        named: &[(String, E)],
        call: Span,
    ) -> Result<Option<Vec<E>>, LowerError> {
        if self.holds_closure(full) {
            return match named.first() {
                Some((_, first)) => {
                    let (code, diag) = unnamed(&super::calls::callee_label(shown), first.at());
                    Err(LowerError::rich(code, *diag))
                }
                None => Ok(None),
            };
        }
        self.complete_args(full, &written(shown), args, named, call)
    }

    /// `args` and `named` as one argument for each parameter of the function
    /// `full`, the defaults in the gaps. `None` when they already are, or its
    /// parameters are not known.
    pub(super) fn complete_args<E: Arg>(
        &self,
        full: &str,
        shown: &str,
        args: &[E],
        named: &[(String, E)],
        call: Span,
    ) -> Result<Option<Vec<E>>, LowerError> {
        let reject = |(code, diag): Refusal| LowerError::rich(code, *diag);
        let method = match self.fn_param_names.contains_key(full) {
            true => None,
            false => method_params(full),
        };
        let of_method = method.as_ref().map(|params| {
            let names = params.iter().map(|p| p.name.name.clone()).collect();
            let defaults = params.iter().map(|p| p.default.clone()).collect();
            (names, defaults)
        });
        let (names, defaults): (&Vec<String>, Option<&Vec<Option<AstExpr>>>) = match &of_method {
            Some((names, defaults)) => (names, Some(defaults)),
            None => match self.fn_param_names.get(full) {
                Some(names) => (names, self.fn_defaults.get(full)),
                None => {
                    return match named.first() {
                        Some((_, first)) => Err(reject(unnamed(
                            &super::calls::callee_label(shown),
                            first.at(),
                        ))),
                        None => Ok(None),
                    }
                }
            },
        };
        if args.iter().any(E::is_splat) {
            return match named.first() {
                Some((_, first)) => Err(reject(unnamed(
                    "a function with `..` arguments",
                    first.at(),
                ))),
                None => Ok(None),
            };
        }
        if named.is_empty() && args.len() == names.len() {
            return Ok(None);
        }
        let default = |i: usize| defaults.and_then(|d| d.get(i)).and_then(Option::as_ref);
        let given: Vec<&E> = args.iter().chain(named.iter().map(|(_, e)| e)).collect();
        let params = Params {
            shown,
            full: Some(full),
            names: names.iter().map(String::as_str).collect(),
            optional: (0..names.len()).map(|i| default(i).is_some()).collect(),
        };
        let spans: Vec<Span> = given.iter().map(|e| e.at()).collect();
        let by_name: Vec<&str> = named.iter().map(|(n, _)| n.as_str()).collect();
        let slots = params.place(&spans, &by_name, call).map_err(reject)?;
        let complete = slots.iter().enumerate().map(|(i, slot)| match slot {
            Some(given_at) => given[*given_at].clone(),
            None => E::default_value(default(i).expect("a gap has a default")),
        });
        Ok(Some(complete.collect()))
    }

    /// The values of the arguments of a call of `to`, one for each parameter
    /// after the receiver. The last `names.len()` of `args` were given by
    /// those names.
    pub(super) fn method_args<E: Arg>(
        &mut self,
        to: &Method<'_>,
        args: &[E],
        names: &[String],
        call: Span,
    ) -> Result<Vec<ValueId>, LowerError> {
        let reject = |(code, diag): Refusal| LowerError::rich(code, *diag);
        if let Some(splat) = args.iter().find(|a| a.is_splat()) {
            return Err(reject(splat_refused(to.shown, splat.at())));
        }
        let Some((params, declared)) = to.after_receiver() else {
            // Its declaration is not at hand: by position alone.
            if !names.is_empty() {
                let at = args[args.len() - names.len()].at();
                return Err(reject(unnamed(&format!("`{}`", to.shown), at)));
            }
            let mut values = Vec::with_capacity(args.len());
            for (i, arg) in args.iter().enumerate() {
                let lent = to
                    .full
                    .is_some_and(|full| self.is_callee_param_shared_ref(full, i + 1));
                values.push(
                    self.argument(arg, to.shown, i, to.types.get(i + 1), lent)?
                        .0,
                );
            }
            return Ok(values);
        };
        let spans: Vec<Span> = args.iter().map(E::at).collect();
        let by_name: Vec<&str> = names.iter().map(String::as_str).collect();
        let slots = params.place(&spans, &by_name, call).map_err(reject)?;
        let mut values = Vec::with_capacity(slots.len());
        for (i, (slot, param)) in slots.iter().zip(declared).enumerate() {
            let expected = to.types.get(i + 1);
            let value = match slot {
                Some(given) => {
                    self.argument(&args[*given], to.shown, i, expected, to.lends(i + 1))?
                        .0
                }
                None => {
                    let default = param.default.as_ref().expect("a gap has a default");
                    self.wanting(expected, |this| this.lower_default(default))
                        .and_then(|(v, t)| self.coerce_to_elem(expected, v, t, default.span()))?
                        .0
                }
            };
            values.push(value);
        }
        Ok(values)
    }

    /// The value of argument `index` of a call of `shown`, where its
    /// parameter's type is `expected`: checked, converted, and given up by
    /// the caller unless the parameter only borrows it (`lent`).
    pub(super) fn argument<E: Arg>(
        &mut self,
        arg: &E,
        shown: &str,
        index: usize,
        expected: Option<&IrType>,
        lent: bool,
    ) -> Result<(ValueId, IrType), LowerError> {
        let (mut value, mut ty) = arg.lower(self, expected)?;
        let Some(want) = expected else {
            return Ok((value, ty));
        };
        if hints::incompatible(&ty, want) {
            return Err(self.argument_type_error_span(shown, index, arg.at(), &ty, want));
        }
        if !lent && !matches!(want, IrType::MutRef(_) | IrType::Slice { .. }) {
            (value, ty) = arg.consume(self, value, ty)?;
        }
        self.coerce_to_elem(expected, value, ty, arg.at())
    }

    /// The value of the default `e` of a parameter or a field. It was written
    /// at the declaration, so it sees none of the locals here: `f()` with
    /// `x: i64 = STEP` read a `STEP` of the caller's.
    pub(super) fn lower_default(&mut self, e: &AstExpr) -> Result<(ValueId, IrType), LowerError> {
        let scope = std::mem::take(&mut self.scope);
        let cells = std::mem::take(&mut self.cell_vars);
        let resume = self.resume_param_name.take();
        let value = self.same_expression(|this| this.lower_expr(e));
        self.scope = scope;
        self.cell_vars = cells;
        self.resume_param_name = resume;
        value
    }

    /// The variant `index` of `choice`, `shown` in the program, made of
    /// `args`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn make_variant<E: Arg>(
        &mut self,
        choice: &str,
        variants: Vec<String>,
        index: usize,
        args: &[E],
        names: &[String],
        call: Span,
    ) -> Result<(ValueId, IrType), LowerError> {
        let types = self
            .module
            .enum_variant_fields(choice)
            .and_then(|fields| fields.get(index).cloned())
            .unwrap_or_default();
        let shown = &variant_shown(choice, &variants[index]);
        if !names.is_empty() {
            let at = args[args.len() - names.len()].at();
            let (code, diag) = unnamed(&format!("`{shown}`"), at);
            return Err(LowerError::rich(code, *diag));
        }
        if args.len() != types.len() {
            let n = types.len();
            let diag = wrong_count(shown, n, n, args.len(), call);
            return Err(LowerError::rich("E0109", diag));
        }
        let mut fields = Vec::with_capacity(args.len());
        for (i, (arg, ty)) in args.iter().zip(&types).enumerate() {
            fields.push(self.argument(arg, shown, i, Some(ty), false)?.0);
        }
        let result_ty = IrType::Enum {
            name: choice.to_owned(),
            variants,
        };
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::MakeVariant {
                result,
                variant_idx: index,
                fields,
                result_ty: result_ty.clone(),
            },
            Some(result_ty.clone()),
        );
        Ok((result, result_ty))
    }
}

/// `Shape.Circle`, for the variant `Circle` of a choice with the full name
/// `lib__Shape`.
pub(super) fn variant_shown(choice: &str, variant: &str) -> String {
    let own = choice.rsplit("__").next().unwrap_or(choice);
    format!("{own}.{variant}")
}
