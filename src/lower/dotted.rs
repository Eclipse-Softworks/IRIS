//! Calls written with a dot, for both trees lowering walks: `lib.f(x)`,
//! `Shape.Circle(r)` and `value.method(x)`, but for the methods built-in
//! types have. A method can be called as a function too, `method(value, x)`:
//! `method_meant` says which one that is, here and in the checker.

use crate::diagnostics::Diagnostic;
use crate::error::LowerError;
use crate::ir::instr::IrInstr;
use crate::ir::module::IrModule;
use crate::ir::types::{IrType, TraitMethodSig};
use crate::ir::value::ValueId;
use crate::parser::ast::{AstFunction, AstParam};
use crate::parser::lexer::Span;

use super::placed::{self, joined, joined_names, Arg, Method, Params, Refusal};
use super::typeck::is_builtin_call_name;
use super::{
    hints, instances, is_bring_qualifier, is_shared_ref_ast_ty, resolve_qualifier,
    same_constructor, Lowerer, CURRENT_METHOD_ASTS, CURRENT_MODULE_BRINGS, CURRENT_TRAIT_METHODS,
    CURRENT_USER_FNS, DYN_UNCALLABLE,
};

type Value = (ValueId, IrType);

/// A receiver: its expression, and the value and type it has.
pub(super) type Receiver<'e, E> = (&'e E, ValueId, IrType);

impl Lowerer<'_> {
    /// `base.method(args)` where `base` names a brought file or a choice, not
    /// a value. `None` when it is a value.
    pub(super) fn call_by_path<E: Arg>(
        &mut self,
        base: &E,
        method: &str,
        args: &[E],
        names: &[String],
        call: Span,
    ) -> Result<Option<Value>, LowerError> {
        let mut choices = Vec::new();
        if let Some(name) = base.name() {
            let resolved = self.resolve_unqualified_name(name);
            let is_type = self.module.enum_def(&resolved).is_some()
                || self.module.struct_def(&resolved).is_some();
            if !self.scope.contains_key(name) && self.module.state_slot(name).is_none() && !is_type
            {
                let mut callee = format!("{}__{method}", resolve_qualifier(name));
                if !self.is_function(&callee) && is_bring_qualifier(name) {
                    // `process.exit(1)`: a built-in the file is named for, or
                    // what it brings itself.
                    callee = self.resolve_unqualified_name(method);
                }
                if self.is_function(&callee) {
                    let (args, named) = joined_names(args, names);
                    return E::call(self, &callee, base.at(), args, &named, call).map(Some);
                }
                if is_bring_qualifier(name) {
                    return Err(self.not_in_file(name, method, base.at(), call));
                }
            }
            if is_type && !self.scope.contains_key(name) {
                if let Some(full) = free_method(&resolved, method) {
                    let (args, named) = joined_names(args, names);
                    return self.call_free(&full, method, args, &named, call).map(Some);
                }
            }
            choices.push(resolved);
        }
        choices.extend(base.qualified_name());
        for choice in choices {
            let Some(variants) = self.module.enum_def(&choice).cloned() else {
                continue;
            };
            if let Some(index) = variants.iter().position(|v| v == method) {
                return self
                    .make_variant(&choice, variants, index, args, names, call)
                    .map(Some);
            }
        }
        // Decided before the receiver is evaluated, which the call does:
        // `next().double()` ran `next` twice.
        if self.extension_named(method).is_none() && !instances::is_generic_method(method) {
            return Ok(None);
        }
        let Some(ty) = self.known_type(base) else {
            return Ok(None);
        };
        self.call_extension(base, &ty, method, args, names, call)
            .transpose()
    }

    /// `base.method(args)` as a call of a function whose first parameter is
    /// the receiver, a `ty`: one of the program's, or a method with type
    /// parameters of its own. `None` where it is neither.
    fn call_extension<E: Arg>(
        &mut self,
        base: &E,
        ty: &IrType,
        method: &str,
        args: &[E],
        names: &[String],
        call: Span,
    ) -> Option<Result<Value, LowerError>> {
        let (function, changes) = generic_method(method, ty, self.module).or_else(|| {
            let own = self.receiver_has_own_method(ty, method)
                || callable_field(ty, method, self.module).is_some();
            let function = self.extension_named(method).filter(|_| !own);
            function.map(|function| (function, false))
        })?;
        let lend = changes && !base.is_mut_ref() && !matches!(ty, IrType::MutRef(_));
        let (args, named) = joined_names(args, names);
        let mut all = vec![if lend {
            base.to_mut_ref()
        } else {
            base.clone()
        }];
        all.extend(args.iter().cloned());
        Some(E::call(self, &function, call, &all, &named, call))
    }

    /// The function of this file that `x.method()` calls where the type of `x`
    /// has no such method: its full name.
    fn extension_named(&self, method: &str) -> Option<String> {
        let names = super::extensions_in_sight(self.builder.func_name(), method);
        names.into_iter().find(|name| self.is_function(name))
    }

    /// Whether `name` is the full name of a function, built-in ones included.
    pub(super) fn is_function(&self, name: &str) -> bool {
        self.generic_fns.contains_key(name)
            || self.fn_sigs.contains_key(name)
            || self.mono_sigs.borrow().contains_key(name)
    }

    /// `recv.method(args)`, for a method that is not a built-in type's own:
    /// one of the program's, a trait's, a function whose first parameter
    /// takes the receiver, or a closure held by a field.
    pub(super) fn call_on<E: Arg>(
        &mut self,
        (base, value, ty): Receiver<'_, E>,
        method: &str,
        args: &[E],
        names: &[String],
        call: Span,
    ) -> Result<Value, LowerError> {
        // Match the checker's order: a method, a callable field, then an
        // extension. A non-callable field still permits an extension.
        let record = match &ty {
            IrType::Struct { name, .. } => Some(name.clone()),
            _ => None,
        };
        let callback = callable_field(&ty, method, self.module);
        // One whose type was not known before it was evaluated: the call
        // takes the value, under a name of its own.
        let local = format!("__receiver_{}_{}", call.start.0, call.end.0);
        let held = !base.is_place();
        let receiver = match held {
            true => {
                self.scope.insert(local.clone(), (value, ty.clone()));
                E::local(&local, base.at())
            }
            false => base.clone(),
        };
        let called = self.call_extension(&receiver, &ty, method, args, names, call);
        if held {
            self.scope.remove(&local);
        }
        if let Some(called) = called {
            return called;
        }
        if let IrType::TraitObject { name, methods } = &ty {
            let sig = self.trait_object_method(name, methods, method, call)?;
            let mut object = value;
            if matches!(sig.params.first(), Some(IrType::MutRef(_))) {
                // The method changes what is in the object: the place that
                // holds it must be one that can change.
                let cell = base.lend_mut(self, value, &ty)?;
                object = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::CellLoad {
                        result: object,
                        cell,
                        result_ty: ty.clone(),
                    },
                    Some(ty.clone()),
                );
            }
            return self.call_trait_object((name, object), &sig, args, names, call);
        }
        let shown = || format!("{}.{method}", hints::type_name(&ty));
        if let Some(full) = method_of(self.trait_dispatch.get(method), &ty, method, self.module) {
            let shown = shown();
            return self.call_method(&full, &shown, (base, value, ty), args, names, call);
        }
        if let IrType::TypeParam(param) = &ty {
            return self.call_bound_method(param, value, method, args, names, call);
        }
        if let Some((field_index, field_ty @ IrType::Fn { params, ret })) = callback {
            let closure = self.builder.fresh_value();
            self.builder.push_instr(
                IrInstr::GetField {
                    result: closure,
                    base: value,
                    field_index,
                    result_ty: field_ty.clone(),
                },
                Some(field_ty.clone()),
            );
            self.no_names(&shown(), args, names)?;
            return self.call_closure((closure, params, *ret.clone(), false), &shown(), args, call);
        }
        if method == "clone" && args.is_empty() {
            return base.clone_value(self, value, ty, call);
        }
        Err(match &record {
            Some(name) => self.no_such_method(name, method, base.at(), call),
            None => E::no_method(&ty, method, base, args, call),
        })
    }

    /// The call `name(args)` where `name` is a method and no function or
    /// closure of the program. `None` where it is not that, or a built-in of
    /// the name is meant.
    pub(super) fn call_as_function<E: Arg>(
        &mut self,
        (name, at): (&str, Span),
        args: &[E],
        named: &[(String, E)],
        call: Span,
    ) -> Result<Option<Value>, LowerError> {
        if self.holds_closure(name) || self.resume_param_name.as_deref() == Some(name) {
            return Ok(None);
        }
        let resolved = self.resolve_unqualified_name(name);
        let declared = is_declared(&resolved)
            || self.generic_fns.contains_key(&resolved)
            || self.module.extern_fns.iter().any(|f| f.name == resolved);
        let from_fn = self.builder.func_name().to_string();
        let impls = self.trait_dispatch.get(name);
        if declared || !names_method(name, impls, &from_fn) {
            return Ok(None);
        }
        let first = match args.first() {
            None => None,
            Some(first) => match self.known_type(first) {
                Some(ty) => Some(ty),
                None => {
                    // Its type is known once it is lowered: under a name of
                    // its own, so that it runs once.
                    let value = first.lower(self, None)?;
                    let local = format!("__first_arg_{}", call.start.0);
                    self.scope.insert(local.clone(), value);
                    let mut args = args.to_vec();
                    args[0] = E::local(&local, first.at());
                    let result = E::call(self, name, at, &args, named, call);
                    self.scope.remove(&local);
                    return result.map(Some);
                }
            },
        };
        let impls = self.trait_dispatch.get(name);
        let meant = method_meant((name, at), impls, first.as_ref(), self.module);
        let full = match meant {
            None => return Ok(None),
            Some(Err((code, diag))) => return Err(LowerError::rich(code, *diag)),
            Some(Ok(Meant::Object)) => {
                let (rest, names) = joined(&args[1..], named);
                let (value, ty) = args[0].lower(self, None)?;
                self.lent_as_asked(name, &args[0], &ty, first.as_ref())?;
                let receiver = (&args[0], value, ty);
                return self.call_on(receiver, name, &rest, &names, call).map(Some);
            }
            Some(Ok(Meant::Method(full))) => full,
        };
        self.call_named((&full, name), first.as_ref(), args, named, call)
            .map(Some)
    }

    /// `Type.name(args)`, for the method `full` that takes no receiver.
    fn call_free<E: Arg>(
        &mut self,
        full: &str,
        name: &str,
        args: &[E],
        named: &[(String, E)],
        call: Span,
    ) -> Result<Value, LowerError> {
        self.call_named((full, name), None, args, named, call)
    }

    /// The call of the method `full`, `name` in the program, with its
    /// receiver, a `first`, among the arguments.
    fn call_named<E: Arg>(
        &mut self,
        (full, name): (&str, &str),
        first: Option<&IrType>,
        args: &[E],
        named: &[(String, E)],
        call: Span,
    ) -> Result<Value, LowerError> {
        if self.generic_fns.contains_key(full) {
            return E::call(self, full, call, args, named, call);
        }
        let made = match first {
            Some(IrType::MutRef(ty)) => instances::instance(full, ty, self.module)?,
            Some(ty) => instances::instance(full, ty, self.module)?,
            None => full.to_owned(),
        };
        if let Some(splat) = args.iter().find(|a| a.is_splat()) {
            let (code, diag) = placed::splat_refused(name, splat.at());
            return Err(LowerError::rich(code, *diag));
        }
        let complete = self.complete_args(full, name, args, named, call)?;
        let args = complete.as_deref().unwrap_or(args);
        let full = made;
        let ret = self.method_result(&full, call)?;
        let types = self.method_types(&full);
        let mut values = Vec::with_capacity(args.len());
        for (i, arg) in args.iter().enumerate() {
            let lent = self.is_callee_param_shared_ref(&full, i);
            values.push(self.argument(arg, name, i, types.get(i), lent)?.0);
        }
        let receiver = types.first().cloned().unwrap_or(IrType::Infer);
        Ok(self.emit_method_call(&full, receiver, values, ret))
    }

    /// `name(x)` with a method that takes `self: &mut Self` lends `x` in so
    /// many words, `name(&mut x)`, as a call of any function does.
    fn lent_as_asked<E: Arg>(
        &self,
        name: &str,
        arg: &E,
        object: &IrType,
        given: Option<&IrType>,
    ) -> Result<(), LowerError> {
        let IrType::TraitObject { name: of, .. } = object else {
            return Ok(());
        };
        let methods = self.module.trait_def(of).into_iter().flatten();
        let asked = methods.into_iter().find(|m| m.name == name);
        let changes = asked
            .and_then(|m| m.params.first())
            .is_some_and(|p| matches!(p, IrType::MutRef(_)));
        let lent = arg.is_mut_ref() || matches!(given, Some(IrType::MutRef(_)));
        if !changes || lent {
            return Ok(());
        }
        let expected = IrType::MutRef(Box::new(object.clone()));
        Lowerer::check_mut_argument(object, &expected, arg.at())
    }

    /// The type of `e`, without lowering it.
    pub(super) fn known_type<E: Arg>(&self, e: &E) -> Option<IrType> {
        let local = e.name().and_then(|name| match self.cell_vars.get(name) {
            Some((_, ty)) => Some(ty.clone()),
            None => self.scope.get(name).map(|(_, ty)| ty.clone()),
        });
        local.or_else(|| self.typeck_type(e.lent().at()))
    }

    /// A call of the method with the full name `full`, `shown` in the
    /// program.
    pub(super) fn call_method<E: Arg>(
        &mut self,
        full: &str,
        shown: &str,
        (base, value, ty): Receiver<'_, E>,
        args: &[E],
        names: &[String],
        call: Span,
    ) -> Result<Value, LowerError> {
        let params = placed::method_params(full);
        let full = &*instances::instance(full, &ty, self.module)?;
        let ret = self.method_result(full, call)?;
        let types = self.method_types(full);
        let receiver = if matches!(types.first(), Some(IrType::MutRef(_))) {
            base.lend_mut(self, value, &ty)?
        } else if self.is_callee_param_shared_ref(full, 0) {
            value
        } else {
            base.consume(self, value, ty.clone())?.0
        };
        let to = Method {
            full: Some(full),
            params: params.as_deref(),
            types: &types,
            shown,
        };
        let mut values = vec![receiver];
        values.extend(self.method_args(&to, args, names, call)?);
        Ok(self.emit_method_call(full, ty, values, ret))
    }

    fn emit_method_call(
        &mut self,
        full: &str,
        receiver: IrType,
        args: Vec<ValueId>,
        ret: IrType,
    ) -> Value {
        let result = self.builder.fresh_value();
        let instr = IrInstr::Call {
            result: Some(result),
            callee: full.to_owned(),
            args,
            result_ty: Some(ret.clone()),
        };
        if self.module.generic_templates.contains_key(full) {
            self.builder
                .push_generic_call(full, vec![receiver], instr, Some(ret.clone()));
        } else {
            self.builder.push_instr(instr, Some(ret.clone()));
        }
        (result, ret)
    }

    /// The signature of `method` in the trait `name`. A `dyn` type made
    /// without the program's traits at hand (a field's) lists no methods; the
    /// trait itself does.
    fn trait_object_method(
        &self,
        name: &str,
        methods: &[TraitMethodSig],
        method: &str,
        call: Span,
    ) -> Result<TraitMethodSig, LowerError> {
        let of_trait = self.module.trait_def(name).into_iter().flatten();
        if let Some(sig) = methods.iter().chain(of_trait).find(|m| m.name == method) {
            return Ok(sig.clone());
        }
        let uncallable =
            DYN_UNCALLABLE.with(|d| d.borrow().contains(&(name.to_owned(), method.to_owned())));
        let message = if uncallable {
            format!(
                "`{method}` of `{name}` takes or returns a type that only an impl knows (`Self` or an associated type), so it cannot be called through `dyn {name}`"
            )
        } else {
            format!("trait `{name}` has no method `{method}`")
        };
        Err(LowerError::rich(
            "E0117",
            Diagnostic::error(message).with_primary_span(call.start.0, call.end.0, None),
        ))
    }

    /// A call of the method `sig` of the `dyn` value `object`.
    fn call_trait_object<E: Arg>(
        &mut self,
        (name, object): (&str, ValueId),
        sig: &TraitMethodSig,
        args: &[E],
        names: &[String],
        call: Span,
    ) -> Result<Value, LowerError> {
        let params = trait_method_params(name, &sig.name);
        let own = name.rsplit("__").next().unwrap_or(name);
        let to = Method {
            full: None,
            params: params.as_deref(),
            types: &sig.params,
            shown: &format!("{own}.{}", sig.name),
        };
        let args = self.method_args(&to, args, names, call)?;
        let ret = (*sig.ret).clone();
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::DynCall {
                result,
                obj: object,
                method_name: sig.name.clone(),
                args,
                result_ty: ret.clone(),
            },
            Some(ret.clone()),
        );
        Ok((result, ret))
    }

    /// A call of a method of the trait bound of `param`, in a generic
    /// function lowered once for all types: which method is known when the
    /// type is.
    fn call_bound_method<E: Arg>(
        &mut self,
        param: &str,
        value: ValueId,
        method: &str,
        args: &[E],
        names: &[String],
        call: Span,
    ) -> Result<Value, LowerError> {
        let first = self
            .trait_dispatch
            .get(method)
            .and_then(|impls| impls.first())
            .map(|(_, full)| full.clone());
        let types = first
            .as_ref()
            .and_then(|full| self.fn_param_types.get(full).cloned())
            .unwrap_or_default();
        let params = first.as_deref().and_then(placed::method_params);
        let ret = first
            .as_ref()
            .and_then(|full| self.fn_sigs.get(full).cloned())
            .unwrap_or(IrType::Str);
        let to = Method {
            full: first.as_deref(),
            params: params.as_deref(),
            types: &types,
            shown: method,
        };
        let mut values = vec![value];
        values.extend(self.method_args(&to, args, names, call)?);
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::Call {
                result: Some(result),
                callee: format!("__trait_method__{param}____{method}"),
                args: values,
                result_ty: Some(ret.clone()),
            },
            Some(ret.clone()),
        );
        Ok((result, ret))
    }

    /// `name(args)` where the local or program state `name` holds a closure;
    /// `None` where it does not.
    pub(super) fn call_local_closure<E: Arg>(
        &mut self,
        name: &str,
        args: &[E],
        call: Span,
    ) -> Option<Result<Value, LowerError>> {
        if !self.holds_closure(name) {
            return None;
        }
        let state = self.state_closure(name).cloned();
        let held = match state {
            Some(ty) => self.state_get(name, ty),
            None => self.load_scope_var(name)?,
        };
        let (closure, IrType::Fn { params, ret }) = held else {
            return None;
        };
        let shown = name.to_owned();
        Some(self.call_closure((closure, &params, *ret, true), &shown, args, call))
    }

    pub(super) fn holds_closure(&self, name: &str) -> bool {
        let ty = match self.cell_vars.get(name) {
            Some((_, ty)) => Some(ty),
            None => self.scope.get(name).map(|(_, ty)| ty),
        };
        matches!(ty, Some(IrType::Fn { .. })) || self.state_closure(name).is_some()
    }

    /// The type of the program state `name`, where that is what the name
    /// means here and it holds a closure.
    fn state_closure(&self, name: &str) -> Option<&IrType> {
        if self.scope.contains_key(name) || self.cell_vars.contains_key(name) {
            return None;
        }
        let (_, ty) = self.module.state_slot(name)?;
        matches!(ty, IrType::Fn { .. }).then_some(ty)
    }

    /// A call of `closure`, which takes `params` and gives a `ret`.
    fn call_closure<E: Arg>(
        &mut self,
        (closure, params, ret, pass_env): (ValueId, &[IrType], IrType, bool),
        shown: &str,
        args: &[E],
        call: Span,
    ) -> Result<Value, LowerError> {
        if args.len() > params.len() {
            let n = params.len();
            let shown = if shown.starts_with(crate::parser::parse::POSTFIX_CALLEE_PREFIX) {
                "this closure"
            } else {
                shown
            };
            let diag = placed::wrong_count(shown, n, n, args.len(), call);
            return Err(LowerError::rich("E0109", diag));
        }
        // What a closure captures comes before what a call gives it.
        let offset = params.len() - args.len();
        let mut values = Vec::with_capacity(args.len());
        for (i, arg) in args.iter().enumerate() {
            let expected = params.get(offset + i);
            let lent = self
                .closure_lends(closure, i)
                .unwrap_or_else(|| arg.is_shared_ref());
            values.push(self.argument(arg, shown, i, expected, lent)?.0);
        }
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::CallClosure {
                result: Some(result),
                closure,
                args: values,
                result_ty: ret.clone(),
                pass_env,
            },
            Some(ret.clone()),
        );
        Ok((result, ret))
    }

    fn no_names<E: Arg>(
        &self,
        shown: &str,
        args: &[E],
        names: &[String],
    ) -> Result<(), LowerError> {
        if names.is_empty() {
            return Ok(());
        }
        let at = args[args.len() - names.len()].at();
        let (code, diag) = placed::unnamed(&format!("`{shown}`"), at);
        Err(LowerError::rich(code, *diag))
    }

    /// `math.clamp(x)` where the brought file `math` has no `clamp`.
    fn not_in_file(&self, file: &str, item: &str, base: Span, call: Span) -> LowerError {
        let prefix = format!("{}__", resolve_qualifier(file));
        let own = self.fn_sigs.keys().chain(self.generic_fns.keys());
        let near = hints::closest(item, own.filter_map(|f| f.strip_prefix(&prefix)));
        let at = base.end.0.min(call.end.0) + 1;
        let mut diag = Diagnostic::error(format!("`{file}` has no function `{item}`"))
            .with_code("E0100")
            .with_primary_span(at, at + item.len() as u32, Some("not found".into()));
        if let Some(near) = near {
            diag = diag.with_help(format!("did you mean `{file}.{near}`?"));
        }
        LowerError::rich("E0100", diag)
    }

    fn no_such_method(&self, record: &str, method: &str, base: Span, call: Span) -> LowerError {
        let ty = hints::type_name(&IrType::Struct {
            name: record.to_owned(),
            fields: Vec::new().into(),
        });
        LowerError::rich("E0117", no_such_method(&ty, method, base, call))
    }
}

/// The implementations of one trait method: a type and a full name each.
type Impls = Vec<(IrType, String)>;

/// The method `method` of the type `ty`, its own or one that a trait gives it
/// (`impls`): its full name. Where the element type of a container is not
/// known, the one for its constructor, if there is only one. One that a
/// generic impl gives it (`instances`) goes by the name of its declaration.
pub(super) fn method_of(
    impls: Option<&Impls>,
    ty: &IrType,
    method: &str,
    module: &IrModule,
) -> Option<String> {
    let impls = impls.map(Vec::as_slice).unwrap_or_default();
    if let IrType::Struct { name, .. } | IrType::Enum { name, .. } = ty {
        let inherent = format!("{name}__{method}");
        if CURRENT_METHOD_ASTS.with(|m| m.borrow().contains_key(&inherent)) {
            return Some(inherent);
        }
        let of = |t: &IrType| matches!(t, IrType::Struct { name: n, .. } | IrType::Enum { name: n, .. } if n == name);
        let exact = impls.iter().find(|(t, _)| of(t)).map(|(_, f)| f.clone());
        return exact.or_else(|| instances::method_of(None, ty, method, module));
    }
    if let Some((_, full)) = impls.iter().find(|(of, _)| of == ty) {
        return Some(full.clone());
    }
    if let Some(full) = instances::method_of(None, ty, method, module) {
        return Some(full);
    }
    let mut same = impls.iter().filter(|(of, _)| same_constructor(of, ty));
    match (same.next(), same.next()) {
        (Some((_, full)), None) => Some(full.clone()),
        _ => None,
    }
}

/// The method `method` that the trait `of_trait` gives the record `ty`.
pub(super) fn trait_method_of(
    impls: Option<&Impls>,
    of_trait: &str,
    ty: &IrType,
    method: &str,
    module: &IrModule,
) -> Option<String> {
    let IrType::Struct { name, .. } = ty else {
        return None;
    };
    let of = |t: &IrType| matches!(t, IrType::Struct { name: n, .. } if n == name);
    let prefix = format!("{of_trait}__");
    let mut impls = impls.into_iter().flatten();
    impls
        .find(|(t, full)| of(t) && full.starts_with(&prefix))
        .map(|(_, full)| full.clone())
        .or_else(|| instances::method_of(Some(of_trait), ty, method, module))
}

/// The method `name` of the type `of` that takes no receiver, `def make(k: i64)
/// -> P`: its full name.
pub(super) fn free_method(of: &str, name: &str) -> Option<String> {
    let full = format!("{of}__{name}");
    CURRENT_METHOD_ASTS.with(|m| {
        let methods = m.borrow();
        let method = methods.get(&full)?;
        let receiver = method.params.first().is_some_and(|p| p.name.name == "self");
        (!receiver).then_some(full)
    })
}

/// The program's methods called `name`: their full names, in order, with
/// their declarations.
pub(super) fn methods_named(name: &str) -> Vec<(String, AstFunction)> {
    let suffix = format!("__{name}");
    let mut found: Vec<_> = CURRENT_METHOD_ASTS.with(|m| {
        let methods = m.borrow();
        let named = methods.iter().filter(|(full, _)| full.ends_with(&suffix));
        named.map(|(full, f)| (full.clone(), f.clone())).collect()
    });
    found.retain(|(_, f)| f.name.name == name);
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

/// Whether the program, or a file it brings, defines a function `full`.
pub(super) fn is_declared(full: &str) -> bool {
    CURRENT_USER_FNS.with(|u| u.borrow().contains(full))
}

/// The method `method` with type parameters of its own that `ty` has, unless
/// `ty` is a built-in type with a method of that name: its full name, and
/// whether it changes its receiver.
pub(super) fn generic_method(
    method: &str,
    ty: &IrType,
    module: &IrModule,
) -> Option<(String, bool)> {
    let builtin = BuiltinType::of(ty).and_then(|ty| builtin_method_arity(ty, method));
    match builtin {
        Some(_) => None,
        None => instances::generic_method_of(ty, method, module),
    }
}

/// The field `name` of the record `ty` when it holds a closure: its index and
/// type.
fn callable_field<'m>(
    ty: &IrType,
    name: &str,
    module: &'m IrModule,
) -> Option<(usize, &'m IrType)> {
    let IrType::Struct { name: record, .. } = ty else {
        return None;
    };
    let mut fields = module.struct_def(record)?.iter().enumerate();
    fields.find_map(|(index, (field, ty))| {
        (field == name && matches!(ty, IrType::Fn { .. })).then_some((index, ty))
    })
}

/// Whether `name`, called in the function `from_fn`, can be a method. Where a
/// built-in has the name too, only a trait's method in sight of that code is:
/// a program's `to_str` for its own type is not what std.fmt calls.
pub(super) fn names_method(name: &str, impls: Option<&Impls>, from_fn: &str) -> bool {
    if !is_builtin_call_name(name) {
        return impls.is_some() || !methods_named(name).is_empty();
    }
    let Some(impls) = impls else {
        return false;
    };
    let Some(here) = super::module_of_fn(from_fn) else {
        return true;
    };
    impls.iter().any(|(_, full)| {
        super::module_of_fn(full).is_some_and(|of| {
            let brought = CURRENT_MODULE_BRINGS.with(|m| {
                let brings = m.borrow();
                brings.get(&here).is_some_and(|b| b.contains(&of))
            });
            of == here || brought
        })
    })
}

/// What `name(x, ..)` calls, `name` being a method and no function.
pub(super) enum Meant {
    /// The method with this full name.
    Method(String),
    /// The method of the trait object `x`, or of a type parameter's bound.
    Object,
}

/// What `name(x, ..)`, `name` written at `at`, calls where `x` is a `first`.
/// `None` for the built-in of that name, or where the type is not known.
pub(super) fn method_meant(
    (name, at): (&str, Span),
    impls: Option<&Impls>,
    first: Option<&IrType>,
    module: &IrModule,
) -> Option<Result<Meant, Refusal>> {
    let builtin = is_builtin_call_name(name);
    match first {
        Some(IrType::MutRef(inner)) => {
            return method_meant((name, at), impls, Some(&**inner), module)
        }
        Some(IrType::Infer) => return None,
        Some(IrType::TypeParam(_)) if !builtin => return Some(Ok(Meant::Object)),
        Some(IrType::TraitObject { name: of, .. }) => {
            let methods = module.trait_def(of).into_iter().flatten();
            if methods.into_iter().any(|m| m.name == name) {
                return Some(Ok(Meant::Object));
            }
        }
        Some(ty) => {
            let generic = generic_method(name, ty, module).map(|(full, _)| full);
            if let Some(full) = generic.or_else(|| method_of(impls, ty, name, module)) {
                return Some(Ok(Meant::Method(full)));
            }
        }
        None => {}
    }
    if builtin {
        return None;
    }
    // One without a receiver, `def make(k: i64) -> P`.
    let takes_self = |f: &AstFunction| f.params.first().is_some_and(|p| p.name.name == "self");
    let mut free = methods_named(name);
    free.retain(|(_, f)| !takes_self(f));
    let refused = |message: String| {
        let diag = Diagnostic::error(message).with_primary_span(at.start.0, at.end.0, None);
        Some(Err(("E0117", Box::new(diag))))
    };
    match (free.as_slice(), first) {
        ([(full, _)], _) => Some(Ok(Meant::Method(full.clone()))),
        ([], Some(first)) => refused(format!(
            "`{}` has no method `{name}`, and no function has that name",
            hints::type_name(first)
        )),
        ([], None) => refused(format!(
            "`{name}` is a method: the value it is called on is missing"
        )),
        (several, _) => {
            let of = several
                .iter()
                .map(|(full, _)| format!("`{}`", owner(full, name)));
            refused(format!(
                "`{name}` is a method of {}, and nothing here says which one is meant",
                of.collect::<Vec<_>>().join(" and of ")
            ))
        }
    }
}

/// The type a method with the full name `full` belongs to, as written.
fn owner(full: &str, method: &str) -> String {
    let ty = full
        .strip_suffix(method)
        .unwrap_or(full)
        .trim_end_matches('_');
    ty.rsplit("__").next().unwrap_or(ty).to_owned()
}

/// Help for a `name` that is not found: the types that have such a method.
pub(super) fn method_hint(name: &str) -> Option<String> {
    let mut types: Vec<String> = methods_named(name)
        .iter()
        .map(|(full, _)| format!("`{}`", owner(full, name)))
        .collect();
    types.dedup();
    let last = types.pop()?;
    let of = match types.is_empty() {
        true => last,
        false => format!("{} and {last}", types.join(", ")),
    };
    Some(format!("`{name}` is a method of {of}: `|x| x.{name}(..)`"))
}

/// "`P` has no method `gte`".
pub(super) fn no_such_method(ty: &str, method: &str, base: Span, call: Span) -> Diagnostic {
    let at = base.end.0 + 1;
    let end = (at + method.len() as u32).min(call.end.0);
    Diagnostic::error(format!("`{ty}` has no method `{method}`")).with_primary_span(at, end, None)
}

/// How many arguments `method` of a built-in type takes; `None` where the
/// type has no such method.
pub(super) fn builtin_method_arity(ty: BuiltinType, method: &str) -> Option<usize> {
    use BuiltinType as B;
    Some(match (ty, method) {
        (B::List, "len" | "pop") => 0,
        (B::List, "map" | "filter" | "any" | "all" | "push" | "get") => 1,
        (B::List, "fold" | "set") => 2,
        (B::Option, "is_some" | "is_none" | "unwrap") => 0,
        (B::Option, "unwrap_or" | "map") => 1,
        (B::Result, "is_ok" | "is_err" | "unwrap" | "unwrap_err") => 0,
        (B::Result, "unwrap_or") => 1,
        (B::Str, "len" | "to_upper" | "to_lower" | "trim" | "is_empty") => 0,
        (B::Str, "contains" | "starts_with" | "ends_with" | "index") => 1,
        (B::Str, "find" | "split" | "repeat") => 1,
        (B::Str, "slice" | "replace") => 2,
        (B::Map, "len") => 0,
        (B::Map, "get" | "contains") => 1,
        (B::Map, "set") => 2,
        (B::Chan, "recv") => 0,
        (B::Chan, "send") => 1,
        (B::Scalar, "to_str") => 0,
        _ => return None,
    })
}

/// A built-in type that has methods.
#[derive(Clone, Copy)]
pub(super) enum BuiltinType {
    List,
    Option,
    Result,
    Str,
    Map,
    Chan,
    Scalar,
}

impl BuiltinType {
    fn of(ty: &IrType) -> Option<Self> {
        Some(match ty {
            IrType::List(_) => BuiltinType::List,
            IrType::Option(_) => BuiltinType::Option,
            IrType::ResultType(..) => BuiltinType::Result,
            IrType::Str => BuiltinType::Str,
            IrType::Map(..) => BuiltinType::Map,
            IrType::Chan(_) => BuiltinType::Chan,
            IrType::Scalar(_) => BuiltinType::Scalar,
            _ => return None,
        })
    }
}

/// The call of a built-in type's method takes `arity` arguments, by position.
pub(super) fn judge_builtin_call(
    method: &str,
    arity: usize,
    args: &[Span],
    names: &[String],
    call: Span,
) -> Result<(), Refusal> {
    if !names.is_empty() {
        let at = args[args.len() - names.len()];
        return Err(placed::unnamed(&format!("`{method}`"), at));
    }
    if args.len() != arity {
        let diag = placed::wrong_count(method, arity, arity, args.len(), call);
        return Err(("E0109", Box::new(diag)));
    }
    Ok(())
}

/// As `judge_builtin_call`, where `ty` has a method `method` of its own.
pub(super) fn judge_method_of<E: Arg>(
    ty: &IrType,
    method: &str,
    args: &[E],
    names: &[String],
    call: Span,
) -> Result<(), LowerError> {
    let arity = BuiltinType::of(ty).and_then(|ty| builtin_method_arity(ty, method));
    let Some(arity) = arity else {
        return Ok(());
    };
    let spans: Vec<Span> = args.iter().map(E::at).collect();
    judge_builtin_call(method, arity, &spans, names, call)
        .map_err(|(code, diag)| LowerError::rich(code, *diag))
}

/// The parameters of `method` as the trait `name` declares them.
pub(super) fn trait_method_params(name: &str, method: &str) -> Option<Vec<AstParam>> {
    CURRENT_TRAIT_METHODS.with(|m| {
        let methods = m.borrow();
        methods
            .get(&(name.to_owned(), method.to_owned()))
            .map(|m| m.params.clone())
    })
}

impl<'a> Method<'a> {
    /// Its parameters after the receiver.
    pub(super) fn after_receiver(&self) -> Option<(Params<'a>, &'a [AstParam])> {
        let declared = self.params?.get(1..)?;
        let params = Params {
            full: self.full,
            ..Params::of(self.shown, "", declared)
        };
        Some((params, declared))
    }

    /// Whether its parameter `slot`, the receiver being 0, only borrows.
    pub(super) fn lends(&self, slot: usize) -> bool {
        let param = self.params.and_then(|params| params.get(slot));
        param.is_some_and(|p| is_shared_ref_ast_ty(&p.ty))
    }
}
