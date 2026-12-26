//! `handle { .. } with { .. }`: what an arm must give, how the block is
//! entered and left, and which operations a program handles. Both walks (AST
//! and THIR) lower it here.

use std::collections::HashSet;

use super::control::{Code, Lowered};
use super::types::is_unit_type;
use super::{
    is_inferred_return, note_lambda_owner, AtExit, IrFunctionBuilder, LowerError, Lowerer,
};
use crate::diagnostics::Diagnostic;
use crate::ir::function::Param;
use crate::ir::instr::{HandlerArm, IrInstr};
use crate::ir::types::IrType;
use crate::parser::ast::{AstExpr, AstHandlerArm, AstModule, AstType};
use crate::parser::lexer::Span;
use crate::thir::ThirHandlerArm;

/// `operation(params) -> resume(k) => body`, from either tree.
pub(super) struct Arm<'a> {
    operation: &'a str,
    params: Vec<&'a str>,
    resume: Option<&'a str>,
    body: Code<'a>,
    span: Span,
}

impl<'a> From<&'a AstHandlerArm> for Arm<'a> {
    fn from(arm: &'a AstHandlerArm) -> Self {
        Arm {
            operation: &arm.effect_name,
            params: arm.params.iter().map(|p| p.name.as_str()).collect(),
            resume: arm.resume_param.as_ref().map(|k| k.name.as_str()),
            body: Code::Ast(&arm.body),
            span: arm.span,
        }
    }
}

impl<'a> From<&'a ThirHandlerArm> for Arm<'a> {
    fn from(arm: &'a ThirHandlerArm) -> Self {
        Arm {
            operation: &arm.effect,
            params: arm.params.iter().map(String::as_str).collect(),
            resume: arm.resume_param.as_deref(),
            body: Code::Thir(&arm.body),
            span: arm.span,
        }
    }
}

/// The operations some `handle` in `ast` answers.
pub(super) fn handled_operations(ast: &AstModule) -> HashSet<String> {
    let mut names = HashSet::new();
    each_handler(ast, &mut |arms| {
        names.extend(arms.iter().map(|arm| arm.effect_name.clone()));
    });
    names
}

fn each_handler(ast: &AstModule, visit: &mut impl FnMut(&[AstHandlerArm])) {
    let mut visit = |e: &AstExpr| {
        if let AstExpr::Handle { arms, .. } = e {
            visit(arms);
        }
    };
    for f in ast
        .functions
        .iter()
        .chain(ast.impls.iter().flat_map(|i| i.methods.iter()))
    {
        crate::pass::lint::walk_block_exprs(&f.body, &mut visit);
    }
    for c in &ast.consts {
        crate::pass::lint::walk_expr_tree(&c.value, &mut visit);
    }
}

/// The first place, if any, where handler body `expr` uses its continuation
/// `k` other than as the value of the whole arm.
///
/// `resume` answers the effect call with the value it is given and the handle
/// block carries on; it does not run the rest of the block and come back. So
/// `k(x)` is only meaningful as the arm's result (in any branch). Using its
/// result, as in `k(x) * 100`, or passing `k` anywhere else, would need the
/// rest of the block captured as a function, which IRIS does not do: such
/// arms used to give wrong answers that differed between backends (#144).
fn misused_continuation(expr: &AstExpr, k: &str) -> Option<Span> {
    fn mention(expr: &AstExpr, k: &str) -> Option<Span> {
        let mut found = None;
        crate::pass::lint::walk_expr_tree(expr, &mut |e| {
            if found.is_some() {
                return;
            }
            match e {
                AstExpr::Ident(id) if id.name == k => found = Some(id.span),
                AstExpr::Call { callee, span, .. } if callee.name == k => found = Some(*span),
                _ => {}
            }
        });
        found
    }
    fn block(b: &crate::parser::ast::AstBlock, k: &str) -> Option<Span> {
        for stmt in &b.stmts {
            let mut found = None;
            crate::pass::lint::walk_stmt_exprs(stmt, &mut |e| {
                if found.is_none() {
                    found = mention(e, k);
                }
            });
            if found.is_some() {
                return found;
            }
        }
        b.tail.as_deref().and_then(|t| misused_continuation(t, k))
    }
    match expr {
        AstExpr::Call {
            callee,
            args,
            named_args,
            ..
        } if callee.name == k => args
            .iter()
            .chain(named_args.iter().map(|(_, a)| a))
            .find_map(|a| mention(a, k)),
        AstExpr::If {
            cond,
            then_block,
            else_block,
            ..
        } => mention(cond, k)
            .or_else(|| block(then_block, k))
            .or_else(|| else_block.as_ref().and_then(|b| block(b, k))),
        AstExpr::Block(b) => block(b, k),
        AstExpr::When {
            scrutinee, arms, ..
        } => mention(scrutinee, k).or_else(|| {
            arms.iter().find_map(|arm| {
                arm.guard
                    .as_deref()
                    .and_then(|g| mention(g, k))
                    .or_else(|| misused_continuation(&arm.body, k))
            })
        }),
        other => mention(other, k),
    }
}

/// Reject every handler arm that uses its continuation other than as its
/// result (#144). Both lowering paths lift arms, so the check runs once here,
/// on the source, before either does.
pub(super) fn check_continuations(ast: &AstModule) -> Result<(), LowerError> {
    let mut error = None;
    let mut visit = |e: &AstExpr| {
        let AstExpr::Handle { arms, .. } = e else {
            return;
        };
        for arm in arms {
            if error.is_some() {
                return;
            }
            let Some(k) = &arm.resume_param else {
                continue;
            };
            let Some(at) = misused_continuation(&arm.body, &k.name) else {
                continue;
            };
            let name = &k.name;
            error = Some(LowerError::rich(
                "E0103",
                Diagnostic::error(format!(
                    "`{name}` can only be the handler's result, as `{name}(value)`"
                ))
                .with_code("E0103")
                .with_primary_span(at.start.0, at.end.0, None)
                .with_note(format!(
                    "`{name}(value)` answers `{}` with `value` and the handle block carries on; \
                     it does not return the block's result, so nothing can be done with it afterwards",
                    arm.effect_name
                ))
                .with_help(
                    "end the arm with the resume call, and transform the handle expression's \
                     value instead: `val r = handle { ... } with { ... => k(x) }; r * 100`",
                ),
            ));
        }
    };
    for f in ast
        .functions
        .iter()
        .chain(ast.impls.iter().flat_map(|i| i.methods.iter()))
    {
        crate::pass::lint::walk_block_exprs(&f.body, &mut visit);
    }
    for c in &ast.consts {
        crate::pass::lint::walk_expr_tree(&c.value, &mut visit);
    }
    error.map_or(Ok(()), Err)
}

impl<'m> Lowerer<'m> {
    /// `handle { block } with { arms }`: the arms are in force from here until
    /// the block is left, on whichever way.
    pub(super) fn lower_handle(
        &mut self,
        block: Code,
        arms: &[Arm],
        return_ty: &AstType,
    ) -> Lowered {
        let arms = arms
            .iter()
            .map(|arm| self.lower_handler_arm(arm))
            .collect::<Result<Vec<_>, _>>()?;
        let closures = arms.iter().filter_map(|arm| arm.closure).collect();
        self.builder.push_instr(IrInstr::PushHandler { arms }, None);
        let (value, ty) = self.in_scope(
            |(value, _)| Some(*value),
            |this| {
                this.drop_stack.push(AtExit::Handlers(closures));
                this.lower_value(block)
            },
        )?;
        if is_inferred_return(return_ty) {
            return Ok((value, ty));
        }
        Ok((value, self.resolve_ty(return_ty)?))
    }

    /// The next name of its own for a function made from a part of this one.
    fn lifted_name(&mut self, prefix: &str) -> String {
        let counter = self.lambda_counter.get();
        self.lambda_counter.set(counter + 1);
        let name = format!("{prefix}{counter}");
        note_lambda_owner(&name, self.builder.func_name());
        name
    }

    /// Lowers an arm to a function of its own: the continuation, then what
    /// the operation passes. It gives what the operation gives. An arm that
    /// uses variables around the `handle` is a closure over them, and the
    /// function gets that closure as well and calls it.
    fn lower_handler_arm(&mut self, arm: &Arm) -> Result<HandlerArm, LowerError> {
        let declared = self
            .module
            .extern_fns
            .iter()
            .find(|f| f.name == arm.operation)
            .ok_or_else(|| {
                LowerError::rich(
                    "E0100",
                    Diagnostic::error(format!(
                        "no effect operation `{}` is declared, so this handler has nothing to handle",
                        arm.operation
                    ))
                    .with_code("E0100")
                    .with_primary_span(arm.span.start.0, arm.span.end.0, None)
                    .with_help(format!(
                        "declare it: `extern def {}(...) -> T`",
                        arm.operation
                    )),
                )
            })?;
        if arm.params.len() > declared.param_types.len() {
            return Err(LowerError::rich(
                "E0109",
                Diagnostic::error(format!(
                    "the handler for `{}` takes {} values, but the operation passes {}",
                    arm.operation,
                    arm.params.len(),
                    declared.param_types.len()
                ))
                .with_code("E0109")
                .with_primary_span(arm.span.start.0, arm.span.end.0, None),
            ));
        }
        let gives = declared.ret_ty.clone();
        let continuation = IrType::WeakRef(Box::new(gives.clone()));
        let mut params = vec![Param {
            name: arm.resume.unwrap_or("__cont").to_string(),
            ty: continuation.clone(),
        }];
        params.extend(
            arm.params
                .iter()
                .zip(&declared.param_types)
                .map(|(name, ty)| Param {
                    name: name.to_string(),
                    ty: ty.clone(),
                }),
        );

        // Without `resume(k)` the arm has no name for the continuation, and
        // the interpreter does not pass it.
        let unnamed = usize::from(arm.resume.is_none());
        let own = arm.params.iter().copied().chain(arm.resume).collect();
        let captures = self.captures_of(arm.body, &own);
        let captured = !captures.is_empty();
        let fn_name = self.lifted_name(if captured { "__lambda_" } else { "__handler_" });
        let taken: Vec<Param> = if captured {
            (captures.iter())
                .map(|(name, _, ty)| Param {
                    name: name.clone(),
                    ty: ty.clone(),
                })
                .chain(params.iter().skip(unnamed).cloned())
                .collect()
        } else {
            params.clone()
        };

        let builder = IrFunctionBuilder::new_return_decided_by_body(&fn_name, taken.clone());
        let mut this = self.new_sub_lowerer(builder, arm.body);
        let entry = this.builder.create_block(Some("entry"));
        this.builder.set_current_block(entry);
        if !captured {
            this.lower_constants(self.builder.func_name())?;
        }
        for (name, _, ty) in &captures {
            let val = this.builder.add_block_param(entry, Some(name), ty.clone());
            this.bind_copy(name, val, ty.clone());
            if self.is_shared_ref_binding(name) {
                this.record_shared_binding(name, val);
            }
        }
        for Param { name, ty } in params.iter().skip(unnamed).cloned() {
            let val = this.builder.add_block_param(entry, Some(&name), ty.clone());
            // An operation looks at its arguments, as a C function does: the
            // caller still owns them and runs their `drop`.
            this.builder.place_meta_mut().borrowed_params.insert(val);
            this.bind_copy(&name, val, ty);
        }
        this.resume_param_name = arm.resume.map(str::to_string);

        let returned = if is_unit_type(&gives) {
            this.lower_discarded(arm.body)?;
            let nothing = this.int_const(0);
            this.end_closure(nothing, super::control::i64_ty())?
        } else {
            this.lower_closure_body(arm.body, Some(gives))?
        };
        this.builder.seal_unterminated_blocks();
        let mut body = this.builder.build_returning(returned.clone());
        body.capture_count = captures.len();
        self.lifted_fns.borrow_mut().push(body);

        let (func_name, closure) = if captured {
            let ty = IrType::Fn {
                params: taken.into_iter().map(|p| p.ty).collect(),
                ret: Box::new(returned.clone()),
            };
            let closure = self.builder.fresh_value();
            self.builder.push_instr(
                IrInstr::MakeClosure {
                    result: closure,
                    fn_name,
                    captures: captures.iter().map(|(_, v, _)| *v).collect(),
                    result_ty: ty.clone(),
                },
                Some(ty.clone()),
            );
            let calls = self.lifted_caller(params, unnamed, ty, returned);
            (calls, Some(closure))
        } else {
            (fn_name, None)
        };
        Ok(HandlerArm {
            effect_name: arm.operation.to_string(),
            func_name,
            num_args: arm.params.len(),
            has_resume: arm.resume.is_some(),
            closure,
        })
    }

    /// The function a handler installs for an arm that is a closure: it gets
    /// `params` (all but the first `unnamed` of them by name) and the closure,
    /// and calls that with them.
    fn lifted_caller(
        &mut self,
        mut params: Vec<Param>,
        unnamed: usize,
        closure_ty: IrType,
        gives: IrType,
    ) -> String {
        let fn_name = self.lifted_name("__handler_");
        params.push(Param {
            name: "__closure".to_owned(),
            ty: closure_ty,
        });
        let mut builder = IrFunctionBuilder::new(&fn_name, params.clone(), gives.clone());
        let entry = builder.create_block(Some("entry"));
        builder.set_current_block(entry);
        let mut args: Vec<_> = (params.into_iter().skip(unnamed))
            .map(|p| builder.add_block_param(entry, Some(&p.name), p.ty))
            .collect();
        let closure = args.pop().expect("the closure is the last parameter");
        let result = builder.fresh_value();
        builder.push_instr(
            IrInstr::CallClosure {
                result: Some(result),
                closure,
                args,
                result_ty: gives.clone(),
                pass_env: true,
            },
            Some(gives),
        );
        let values = vec![result];
        builder.push_instr(IrInstr::Return { values }, None);
        self.lifted_fns.borrow_mut().push(builder.build());
        fn_name
    }

    /// Whether `name` is the continuation of the arm being lowered.
    pub(super) fn is_continuation(&self, name: &str) -> bool {
        self.resume_param_name.as_deref() == Some(name) && self.scope.contains_key(name)
    }

    /// `k(value)`: the operation gives `value`, and so does the arm.
    pub(super) fn lower_resume(&mut self, k: &str, value: Code) -> Lowered {
        let (cont, cont_ty) = self.scope[k].clone();
        let gives = match cont_ty {
            IrType::WeakRef(gives) if !is_unit_type(&gives) => Some(*gives),
            _ => None,
        };
        let span = value.span();
        let given = self.wanting(gives.as_ref(), |this| this.lower_value(value))?;
        let (value, ty) = self
            .give(Some(given.clone()), gives.as_ref(), span)?
            .unwrap_or(given);
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::ResumeCont {
                cont,
                value,
                result,
            },
            Some(ty.clone()),
        );
        Ok((result, ty))
    }
}
