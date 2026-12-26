//! The list builtins whose result follows their argument's element type:
//! `list_sorted`, `list_unique`, `list_reverse`, `list_take`, `list_drop`,
//! `list_flatten`, `list_zip`, `list_enumerate`, `list_min`, `list_max`,
//! `list_sum`, `list_index_of` and `list_count`.
//!
//! They were runtime calls typed by a fixed table (`runtime_builtin`): every
//! list result was `list<i64>` and `list_min` an `i64`, whatever the list
//! held, so `list_reverse` of a `list<str>` could not be used as one. Six had
//! no native implementation at all (`list_sorted`, `list_unique`,
//! `list_zip`, `list_enumerate`, `list_flatten`: LLVM reported an undefined
//! `@iris_list_*`), and the native `list_min`, `list_max`, `list_index_of`
//! and `list_count` compared `i64` elements only. See known-issues #156.
//!
//! Most are expanded here into loops over the list (as `list_hofs.rs` does
//! for `map` and `filter`), so the two backends run the same IR and the
//! result has the argument's type. `list_reverse`, `list_take`, `list_drop`
//! and `list_sum` keep their runtime calls, which handle any element, and
//! are typed by the argument. What each takes is `list_arg_diag`'s judgment,
//! shared with the checker (`infer_builtin_inner`).
//!
//! `map_keys`, `sorted_keys` and `map_entries`, whose result follows the
//! map's key type, are expanded here too (`lower_map_key_builtin`, #158).

use crate::error::LowerError;
use crate::ir::instr::{BinOp, IrInstr};
use crate::ir::types::{DType, IrType};
use crate::ir::value::ValueId;
use crate::parser::ast::AstExpr;
use crate::parser::lexer::Span;
use crate::pass::derive_ops::{kept_as_values, MAP_KEY_VALUES};

use super::{builtin_arity_error, list_arg_diag, list_builtin_need, Lowerer};

/// How many arguments each takes.
fn arity(name: &str) -> usize {
    match name {
        "list_take" | "list_drop" | "list_zip" | "list_index_of" | "list_count" => 2,
        _ => 1,
    }
}

/// The type of the keys of a map of type `ty`.
pub(super) fn map_key_ty(ty: &IrType) -> Option<&IrType> {
    match ty {
        IrType::Map(key, _) => Some(key),
        IrType::MutRef(inner) => map_key_ty(inner),
        _ => None,
    }
}

impl<'m> Lowerer<'m> {
    /// `name(args)` for a list builtin of this module (`list_builtin_need`
    /// knows it, `list_sort` aside); `None` for another name.
    pub(super) fn lower_list_builtin(
        &mut self,
        name: &str,
        args: &[AstExpr],
        span: Span,
    ) -> Option<Result<(ValueId, IrType), LowerError>> {
        let need = list_builtin_need(name)?;
        if name == "list_sort" {
            return None;
        }
        Some(self.lower_list_builtin_inner(name, need, args, span))
    }

    fn lower_list_builtin_inner(
        &mut self,
        name: &str,
        need: super::ElemNeed,
        args: &[AstExpr],
        span: Span,
    ) -> Result<(ValueId, IrType), LowerError> {
        let n = arity(name);
        if args.len() != n {
            let plural = if n == 1 { "argument" } else { "arguments" };
            return Err(builtin_arity_error(
                &format!("{name}() requires {n} {plural}"),
                args.len(),
                span,
            ));
        }
        let (list, list_ty) = self.lower_expr(&args[0])?;
        if let Some(diag) = list_arg_diag(name, need, &list_ty, args[0].span()) {
            return Err(LowerError::rich("E0110", diag));
        }
        let list_ty = match list_ty {
            IrType::MutRef(inner) => *inner,
            t => t,
        };
        let elem = match &list_ty {
            IrType::List(e) => (**e).clone(),
            // Not known (judged above otherwise): the runtime's own view.
            _ => IrType::Scalar(DType::I64),
        };
        let unfit = match need {
            super::ElemNeed::Order => self.order_diag(name, &elem, args[0].span()),
            super::ElemNeed::Equality => self.equality_diag(name, &elem, args[0].span()),
            _ => None,
        };
        if let Some(diag) = unfit {
            return Err(LowerError::rich("E0110", diag));
        }
        let list_ty = IrType::List(Box::new(elem.clone()));
        match name {
            "list_reverse" | "list_take" | "list_drop" => {
                let mut call_args = vec![list];
                if n == 2 {
                    call_args.push(self.lower_expr(&args[1])?.0);
                }
                let result = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::BuiltinCall {
                        result,
                        name: name.to_string(),
                        args: call_args,
                        result_ty: list_ty.clone(),
                    },
                    Some(list_ty.clone()),
                );
                Ok((result, list_ty))
            }
            "list_sum" => {
                let f64t = IrType::Scalar(DType::F64);
                let result = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::BuiltinCall {
                        result,
                        name: name.to_string(),
                        args: vec![list],
                        result_ty: f64t.clone(),
                    },
                    Some(f64t.clone()),
                );
                Ok((result, f64t))
            }
            "list_sorted" => {
                // A copy, sorted in place.
                let empty = self.list_new(&elem);
                let copy = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::ListConcat {
                        result: copy,
                        lhs: list,
                        rhs: empty,
                    },
                    Some(list_ty.clone()),
                );
                self.sort_in_place(copy, &elem, span)?;
                Ok((copy, list_ty))
            }
            "list_unique" => {
                // Each element the first time it occurs, in order. Those that
                // are equal exactly when they are the same map key are looked
                // up in a map, so a long list takes time by its length.
                let out = self.list_new(&elem);
                let len = self.list_len(list);
                let by_key = matches!(elem, IrType::Scalar(_) | IrType::Str);
                let bool_ty = IrType::Scalar(DType::Bool);
                let known = by_key.then(|| {
                    let known = self.builder.fresh_value();
                    self.builder.push_instr(
                        IrInstr::MapNew {
                            result: known,
                            key_ty: elem.clone(),
                            val_ty: bool_ty.clone(),
                        },
                        Some(IrType::Map(
                            Box::new(elem.clone()),
                            Box::new(bool_ty.clone()),
                        )),
                    );
                    known
                });
                self.counted_loop("unique", len, vec![], |s, i, _| {
                    let x = s.list_get(list, i, &elem);
                    let key = s.float_key(x, &elem)?;
                    let seen = match known {
                        Some(map) => s.known_float(x, &elem, |s| {
                            let result = s.builder.fresh_value();
                            s.builder.push_instr(
                                IrInstr::MapContains { result, map, key },
                                Some(IrType::Scalar(DType::Bool)),
                            );
                            result
                        })?,
                        None => {
                            let result = s.builder.fresh_value();
                            s.builder.push_instr(
                                IrInstr::ListContains {
                                    result,
                                    list: out,
                                    value: x,
                                },
                                Some(IrType::Scalar(DType::Bool)),
                            );
                            result
                        }
                    };
                    s.choose(
                        "unique_seen",
                        seen,
                        vec![],
                        |_| Ok(vec![]),
                        |s| {
                            if let Some(map) = known {
                                let value = s.builder.fresh_value();
                                s.builder.push_instr(
                                    IrInstr::ConstBool {
                                        result: value,
                                        value: true,
                                    },
                                    Some(IrType::Scalar(DType::Bool)),
                                );
                                s.builder
                                    .push_instr(IrInstr::MapSet { map, key, value }, None);
                            }
                            s.builder.push_instr(
                                IrInstr::ListPush {
                                    list: out,
                                    value: x,
                                },
                                None,
                            );
                            Ok(vec![])
                        },
                    )?;
                    Ok(vec![])
                })?;
                Ok((out, list_ty))
            }
            "list_flatten" => {
                let inner = match &elem {
                    IrType::List(e) => (**e).clone(),
                    _ => IrType::Scalar(DType::I64),
                };
                let out = self.list_new(&inner);
                let len = self.list_len(list);
                self.counted_loop("flatten", len, vec![], |s, i, _| {
                    let part = s.list_get(list, i, &elem);
                    let part_len = s.list_len(part);
                    s.counted_loop("flatten_part", part_len, vec![], |s, j, _| {
                        let x = s.list_get(part, j, &inner);
                        s.builder.push_instr(
                            IrInstr::ListPush {
                                list: out,
                                value: x,
                            },
                            None,
                        );
                        Ok(vec![])
                    })?;
                    Ok(vec![])
                })?;
                Ok((out, IrType::List(Box::new(inner))))
            }
            "list_enumerate" => {
                let i64t = IrType::Scalar(DType::I64);
                let pair = IrType::Tuple(vec![i64t, elem.clone()]);
                let out = self.list_new(&pair);
                let len = self.list_len(list);
                self.counted_loop("enumerate", len, vec![], |s, i, _| {
                    let x = s.list_get(list, i, &elem);
                    let t = s.builder.fresh_value();
                    s.builder.push_instr(
                        IrInstr::MakeTuple {
                            result: t,
                            elements: vec![i, x],
                            result_ty: pair.clone(),
                        },
                        Some(pair.clone()),
                    );
                    s.builder.push_instr(
                        IrInstr::ListPush {
                            list: out,
                            value: t,
                        },
                        None,
                    );
                    Ok(vec![])
                })?;
                Ok((out, IrType::List(Box::new(pair))))
            }
            "list_zip" => {
                // Pairs up to the shorter list's length.
                let (other, other_ty) = self.lower_expr(&args[1])?;
                if let Some(diag) =
                    list_arg_diag(name, super::ElemNeed::Any, &other_ty, args[1].span())
                {
                    return Err(LowerError::rich("E0110", diag));
                }
                let other_elem = match other_ty {
                    IrType::List(e) => *e,
                    IrType::MutRef(inner) => match *inner {
                        IrType::List(e) => *e,
                        _ => IrType::Scalar(DType::I64),
                    },
                    _ => IrType::Scalar(DType::I64),
                };
                let pair = IrType::Tuple(vec![elem.clone(), other_elem.clone()]);
                let out = self.list_new(&pair);
                let a_len = self.list_len(list);
                let b_len = self.list_len(other);
                let len = self.bin(BinOp::Min, a_len, b_len, &IrType::Scalar(DType::I64));
                self.counted_loop("zip", len, vec![], |s, i, _| {
                    let a = s.list_get(list, i, &elem);
                    let b = s.list_get(other, i, &other_elem);
                    let t = s.builder.fresh_value();
                    s.builder.push_instr(
                        IrInstr::MakeTuple {
                            result: t,
                            elements: vec![a, b],
                            result_ty: pair.clone(),
                        },
                        Some(pair.clone()),
                    );
                    s.builder.push_instr(
                        IrInstr::ListPush {
                            list: out,
                            value: t,
                        },
                        None,
                    );
                    Ok(vec![])
                })?;
                Ok((out, IrType::List(Box::new(pair))))
            }
            "list_min" | "list_max" => {
                // The first element, replaced by each one before (after) it.
                // An empty list gives the element type's zero (`0`, `0.0`,
                // `false`, `""`), as the native `list_min` of `i64` gave 0. A
                // type without a zero has none to give: reading the first
                // element says that the list is empty.
                let least = name == "list_min";
                let zero = if matches!(elem, IrType::Scalar(_) | IrType::Str) {
                    self.zero_of(&elem)
                } else {
                    let first = self.const_i64(0);
                    self.list_get(list, first, &elem)
                };
                let len = self.list_len(list);
                let found = self.counted_loop(
                    "extreme",
                    len,
                    vec![(zero, elem.clone())],
                    |s, i, state| {
                        // `if i == 0 || x < best`, as branches: a bitwise
                        // `or` of two comparisons is typed by their operands
                        // natively, not as `bool`.
                        let best = state[0];
                        let x = s.list_get(list, i, &elem);
                        let first = s.const_i64(0);
                        let is_first = s.bin(BinOp::CmpEq, i, first, &IrType::Scalar(DType::I64));
                        s.choose(
                            "extreme_first",
                            is_first,
                            vec![elem.clone()],
                            |_| Ok(vec![x]),
                            |s| {
                                let (a, b) = if least { (x, best) } else { (best, x) };
                                let replaced = s.less(a, b, &elem, span)?;
                                s.choose(
                                    "extreme_take",
                                    replaced,
                                    vec![elem.clone()],
                                    |_| Ok(vec![x]),
                                    |_| Ok(vec![best]),
                                )
                            },
                        )
                    },
                )?;
                Ok((found[0], elem))
            }
            "list_index_of" | "list_count" => {
                let i64t = IrType::Scalar(DType::I64);
                let (wanted, wanted_ty) = self.lower_expr(&args[1])?;
                if wanted_ty != elem && !matches!(elem, IrType::Infer) {
                    let shown = |t: &IrType| {
                        super::hints::type_name(t)
                            .replace('%', "")
                            .replace("enum.", "")
                    };
                    let diag = crate::diagnostics::Diagnostic::error(format!(
                        "`{name}` looks for `{}` values in this list, but this is `{}`",
                        shown(&elem),
                        shown(&wanted_ty)
                    ))
                    .with_code("E0110")
                    .with_primary_span(
                        args[1].span().start.0,
                        args[1].span().end.0,
                        None,
                    );
                    return Err(LowerError::rich("E0110", diag));
                }
                let len = self.list_len(list);
                let index_of = name == "list_index_of";
                // `list_index_of`: the first index holding it, else -1.
                // `list_count`: how many hold it.
                let start = self.const_i64(if index_of { -1 } else { 0 });
                let found =
                    self.counted_loop("find", len, vec![(start, i64t.clone())], |s, i, state| {
                        let acc = state[0];
                        let x = s.list_get(list, i, &elem);
                        let hit = s.bin(BinOp::CmpEq, x, wanted, &elem);
                        s.choose(
                            "find_hit",
                            hit,
                            vec![i64t.clone()],
                            |s| {
                                if index_of {
                                    // Only the first: `if acc == -1`, as a
                                    // branch (see `list_min`).
                                    let none = s.const_i64(-1);
                                    let unset = s.bin(BinOp::CmpEq, acc, none, &i64t);
                                    s.choose(
                                        "find_first",
                                        unset,
                                        vec![i64t.clone()],
                                        |_| Ok(vec![i]),
                                        |_| Ok(vec![acc]),
                                    )
                                } else {
                                    let one = s.const_i64(1);
                                    Ok(vec![s.bin(BinOp::Add, acc, one, &i64t)])
                                }
                            },
                            |_| Ok(vec![acc]),
                        )
                    })?;
                Ok((found[0], i64t))
            }
            _ => unreachable!("list_builtin_need lists {name}"),
        }
    }

    /// A key to look up in a map of type `map_ty`: an array where the map's
    /// keys are lists becomes one.
    pub(super) fn lower_map_key(
        &mut self,
        map_ty: &IrType,
        key: &AstExpr,
    ) -> Result<ValueId, LowerError> {
        let (value, ty) = self.lower_expr(key)?;
        let (value, _) = self.coerce_to_elem(map_key_ty(map_ty), value, ty, key.span())?;
        Ok(value)
    }

    /// `map_keys`, `sorted_keys` or `map_entries`; `None` for another name.
    ///
    /// A map keeps each key as its text (both backends store the key's
    /// `to_str`), and these gave that text back as a `list<str>` whatever the
    /// key type: the checker called the keys of a `map<i64, V>` `i64`s while
    /// lowering made them `str`, `sorted_keys` had no native implementation,
    /// and `map_entries` was `"k:v"` strings in the interpreter but key/value
    /// records natively, typed `list<str>` on both (known-issues #158). Here
    /// the keys are read back as the map's key type, the same IR on both
    /// backends, or taken from the map where it keeps them; `sorted_keys`
    /// sorts them by that type, and `map_entries` pairs each with its value,
    /// `list<(K, V)>`.
    pub(super) fn lower_map_key_builtin(
        &mut self,
        name: &str,
        args: &[AstExpr],
        span: Span,
    ) -> Option<Result<(ValueId, IrType), LowerError>> {
        if !matches!(name, "map_keys" | "sorted_keys" | "map_entries") {
            return None;
        }
        Some(self.lower_map_key_builtin_inner(name, args, span))
    }

    fn lower_map_key_builtin_inner(
        &mut self,
        name: &str,
        args: &[AstExpr],
        span: Span,
    ) -> Result<(ValueId, IrType), LowerError> {
        if args.len() != 1 {
            return Err(builtin_arity_error(
                &format!("{name}() requires 1 argument"),
                args.len(),
                span,
            ));
        }
        let (map, map_ty) = self.lower_expr(&args[0])?;
        if let Some(diag) = super::map_keys_diag(name, &map_ty, args[0].span()) {
            return Err(LowerError::rich("E0110", diag));
        }
        let (key_ty, val_ty) = match map_ty {
            IrType::Map(k, v) => (*k, *v),
            IrType::MutRef(inner) => match *inner {
                IrType::Map(k, v) => (*k, *v),
                _ => (IrType::Str, IrType::Scalar(DType::I64)),
            },
            // Not known (judged above otherwise): the runtime's own view.
            _ => (IrType::Str, IrType::Scalar(DType::I64)),
        };
        if let Some(diag) = self.keys_diag(name, &key_ty, args[0].span()) {
            return Err(LowerError::rich("E0110", diag));
        }
        let str_t = IrType::Str;
        let text = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::MapKeys { result: text, map },
            Some(IrType::List(Box::new(str_t.clone()))),
        );
        // The keys themselves, where the map keeps them.
        let kept = kept_as_values(&key_ty).then(|| {
            let list_ty = IrType::List(Box::new(key_ty.clone()));
            let result = self.builder.fresh_value();
            self.builder.push_instr(
                IrInstr::BuiltinCall {
                    result,
                    name: MAP_KEY_VALUES.to_owned(),
                    args: vec![map],
                    result_ty: list_ty.clone(),
                },
                Some(list_ty),
            );
            result
        });
        if name == "map_entries" {
            let pair = IrType::Tuple(vec![key_ty.clone(), val_ty.clone()]);
            let out = self.list_new(&pair);
            let len = self.list_len(text);
            self.counted_loop("map_entries", len, vec![], |s, i, _| {
                let t = s.list_get(text, i, &str_t);
                let k = match kept {
                    Some(keys) => s.list_get(keys, i, &key_ty),
                    None => s.key_from_text(t, &key_ty),
                };
                // The key's text finds its entry, whatever the key type.
                let found = s.builder.fresh_value();
                s.builder.push_instr(
                    IrInstr::MapGet {
                        result: found,
                        map,
                        key: t,
                        val_ty: val_ty.clone(),
                    },
                    Some(IrType::Option(Box::new(val_ty.clone()))),
                );
                let v = s.builder.fresh_value();
                s.builder.push_instr(
                    IrInstr::OptionUnwrap {
                        result: v,
                        operand: found,
                        result_ty: val_ty.clone(),
                    },
                    Some(val_ty.clone()),
                );
                let entry = s.builder.fresh_value();
                s.builder.push_instr(
                    IrInstr::MakeTuple {
                        result: entry,
                        elements: vec![k, v],
                        result_ty: pair.clone(),
                    },
                    Some(pair.clone()),
                );
                s.builder.push_instr(
                    IrInstr::ListPush {
                        list: out,
                        value: entry,
                    },
                    None,
                );
                Ok(vec![])
            })?;
            return Ok((out, IrType::List(Box::new(pair))));
        }
        let keys = if let Some(keys) = kept {
            keys
        } else if key_ty == IrType::Str {
            text
        } else {
            let out = self.list_new(&key_ty);
            let len = self.list_len(text);
            self.counted_loop("map_keys", len, vec![], |s, i, _| {
                let t = s.list_get(text, i, &str_t);
                let k = s.key_from_text(t, &key_ty);
                s.builder.push_instr(
                    IrInstr::ListPush {
                        list: out,
                        value: k,
                    },
                    None,
                );
                Ok(vec![])
            })?;
            out
        };
        if name == "sorted_keys" {
            // A list of its own: sorting it in place leaves the map alone.
            self.sort_in_place(keys, &key_ty, span)?;
        }
        Ok((keys, IrType::List(Box::new(key_ty))))
    }

    /// A map key of type `key_ty` read back from its text: `str`, a number or
    /// `bool`.
    fn key_from_text(&mut self, text: ValueId, key_ty: &IrType) -> ValueId {
        let i64t = IrType::Scalar(DType::I64);
        let f64t = IrType::Scalar(DType::F64);
        let (parsed, wide) = match key_ty {
            IrType::Scalar(DType::Bool) => {
                let t = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::ConstStr {
                        result: t,
                        value: "true".to_string(),
                    },
                    Some(IrType::Str),
                );
                let result = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::StrEq {
                        result,
                        lhs: text,
                        rhs: t,
                    },
                    Some(IrType::Scalar(DType::Bool)),
                );
                return result;
            }
            IrType::Scalar(DType::F64 | DType::F32) => {
                let result = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::ParseF64 {
                        result,
                        operand: text,
                    },
                    Some(IrType::Option(Box::new(f64t.clone()))),
                );
                (result, f64t)
            }
            IrType::Scalar(_) => {
                let result = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::ParseI64 {
                        result,
                        operand: text,
                    },
                    Some(IrType::Option(Box::new(i64t.clone()))),
                );
                (result, i64t)
            }
            _ => return text,
        };
        let value = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::OptionUnwrap {
                result: value,
                operand: parsed,
                result_ty: wide.clone(),
            },
            Some(wide.clone()),
        );
        if *key_ty == wide {
            return value;
        }
        let narrow = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::Cast {
                result: narrow,
                operand: value,
                from_ty: wide,
                to_ty: key_ty.clone(),
            },
            Some(key_ty.clone()),
        );
        narrow
    }

    // ── IR building blocks ────────────────────────────────────────────────

    pub(super) fn const_i64(&mut self, value: i64) -> ValueId {
        let ty = IrType::Scalar(DType::I64);
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::ConstInt {
                result,
                value,
                ty: ty.clone(),
            },
            Some(ty),
        );
        result
    }

    /// The zero of `ty`: `0`, `0.0`, `false` or `""`.
    fn zero_of(&mut self, ty: &IrType) -> ValueId {
        let result = self.builder.fresh_value();
        let instr = match ty {
            IrType::Scalar(DType::F64 | DType::F32) => IrInstr::ConstFloat {
                result,
                value: 0.0,
                ty: ty.clone(),
            },
            IrType::Scalar(DType::Bool) => IrInstr::ConstBool {
                result,
                value: false,
            },
            IrType::Str => IrInstr::ConstStr {
                result,
                value: String::new(),
            },
            _ => IrInstr::ConstInt {
                result,
                value: 0,
                ty: ty.clone(),
            },
        };
        self.builder.push_instr(instr, Some(ty.clone()));
        result
    }

    /// `lhs op rhs` on operands of type `ty`: a `bool` for a comparison.
    pub(super) fn bin(&mut self, op: BinOp, lhs: ValueId, rhs: ValueId, ty: &IrType) -> ValueId {
        let comparison = matches!(
            op,
            BinOp::CmpEq | BinOp::CmpNe | BinOp::CmpLt | BinOp::CmpLe | BinOp::CmpGt | BinOp::CmpGe
        );
        let result_ty = if comparison {
            IrType::Scalar(DType::Bool)
        } else {
            ty.clone()
        };
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::BinOp {
                result,
                op,
                lhs,
                rhs,
                ty: ty.clone(),
            },
            Some(result_ty),
        );
        result
    }

    pub(super) fn list_new(&mut self, elem: &IrType) -> ValueId {
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::ListNew {
                result,
                elem_ty: elem.clone(),
            },
            Some(IrType::List(Box::new(elem.clone()))),
        );
        result
    }

    pub(super) fn list_len(&mut self, list: ValueId) -> ValueId {
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::ListLen { result, list },
            Some(IrType::Scalar(DType::I64)),
        );
        result
    }

    pub(super) fn list_get(&mut self, list: ValueId, index: ValueId, elem: &IrType) -> ValueId {
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::ListGet {
                result,
                list,
                index,
                elem_ty: elem.clone(),
            },
            Some(elem.clone()),
        );
        result
    }

    /// `for i in 0..len`, carrying `state` (its initial values and types)
    /// round the loop: `body(self, i, state)` emits one iteration and gives
    /// the next state. Returns the state after the last iteration.
    fn counted_loop<F>(
        &mut self,
        label: &str,
        len: ValueId,
        state: Vec<(ValueId, IrType)>,
        mut body: F,
    ) -> Result<Vec<ValueId>, LowerError>
    where
        F: FnMut(&mut Self, ValueId, &[ValueId]) -> Result<Vec<ValueId>, LowerError>,
    {
        let i64t = IrType::Scalar(DType::I64);
        let start = self.const_i64(0);
        let header = self
            .builder
            .create_block(Some(format!("{label}_header").as_str()));
        let body_bb = self
            .builder
            .create_block(Some(format!("{label}_body").as_str()));
        let exit = self
            .builder
            .create_block(Some(format!("{label}_exit").as_str()));
        let idx =
            self.builder
                .add_block_param(header, Some(format!("{label}_i").as_str()), i64t.clone());
        let params: Vec<ValueId> = state
            .iter()
            .map(|(_, t)| self.builder.add_block_param(header, None, t.clone()))
            .collect();
        let finals: Vec<ValueId> = state
            .iter()
            .map(|(_, t)| self.builder.add_block_param(exit, None, t.clone()))
            .collect();
        let mut entry_args = vec![start];
        entry_args.extend(state.iter().map(|(v, _)| *v));
        self.builder.push_instr(
            IrInstr::Br {
                target: header,
                args: entry_args,
            },
            None,
        );

        self.builder.set_current_block(header);
        let more = self.bin(BinOp::CmpLt, idx, len, &i64t);
        self.builder.push_instr(
            IrInstr::CondBr {
                cond: more,
                then_block: body_bb,
                then_args: vec![],
                else_block: exit,
                else_args: params.clone(),
            },
            None,
        );

        self.builder.set_current_block(body_bb);
        let next_state = body(self, idx, &params)?;
        let one = self.const_i64(1);
        let next = self.bin(BinOp::Add, idx, one, &i64t);
        let mut back_args = vec![next];
        back_args.extend(next_state);
        self.builder.push_instr(
            IrInstr::Br {
                target: header,
                args: back_args,
            },
            None,
        );

        self.builder.set_current_block(exit);
        Ok(finals)
    }

    /// `if cond { then } else { otherwise }`, each giving values of `tys`;
    /// returns the values where the two meet.
    /// `x` as the key of a map: 0.0 for -0.0, which is equal to it.
    fn float_key(&mut self, x: ValueId, ty: &IrType) -> Result<ValueId, LowerError> {
        if !matches!(ty, IrType::Scalar(DType::F64 | DType::F32)) {
            return Ok(x);
        }
        let zero = self.zero_of(ty);
        let is_zero = self.bin(BinOp::CmpEq, x, zero, ty);
        let key = self.choose(
            "zero_key",
            is_zero,
            vec![ty.clone()],
            |_| Ok(vec![zero]),
            |_| Ok(vec![x]),
        )?;
        Ok(key[0])
    }

    /// What `look` finds of `x`, but `false` for a NaN, which equals nothing.
    fn known_float(
        &mut self,
        x: ValueId,
        ty: &IrType,
        look: impl FnOnce(&mut Self) -> ValueId,
    ) -> Result<ValueId, LowerError> {
        if !matches!(ty, IrType::Scalar(DType::F64 | DType::F32)) {
            return Ok(look(self));
        }
        let is_number = self.bin(BinOp::CmpEq, x, x, ty);
        let bool_ty = IrType::Scalar(DType::Bool);
        let found = self.choose(
            "nan_key",
            is_number,
            vec![bool_ty.clone()],
            |s| Ok(vec![look(s)]),
            |s| {
                let result = s.builder.fresh_value();
                s.builder.push_instr(
                    IrInstr::ConstBool {
                        result,
                        value: false,
                    },
                    Some(bool_ty.clone()),
                );
                Ok(vec![result])
            },
        )?;
        Ok(found[0])
    }

    pub(super) fn choose<T, E>(
        &mut self,
        label: &str,
        cond: ValueId,
        tys: Vec<IrType>,
        then: T,
        otherwise: E,
    ) -> Result<Vec<ValueId>, LowerError>
    where
        T: FnOnce(&mut Self) -> Result<Vec<ValueId>, LowerError>,
        E: FnOnce(&mut Self) -> Result<Vec<ValueId>, LowerError>,
    {
        let then_bb = self
            .builder
            .create_block(Some(format!("{label}_then").as_str()));
        let else_bb = self
            .builder
            .create_block(Some(format!("{label}_else").as_str()));
        let join = self
            .builder
            .create_block(Some(format!("{label}_join").as_str()));
        let joined: Vec<ValueId> = tys
            .iter()
            .map(|t| self.builder.add_block_param(join, None, t.clone()))
            .collect();
        self.builder.push_instr(
            IrInstr::CondBr {
                cond,
                then_block: then_bb,
                then_args: vec![],
                else_block: else_bb,
                else_args: vec![],
            },
            None,
        );
        self.builder.set_current_block(then_bb);
        let a = then(self)?;
        self.builder.push_instr(
            IrInstr::Br {
                target: join,
                args: a,
            },
            None,
        );
        self.builder.set_current_block(else_bb);
        let b = otherwise(self)?;
        self.builder.push_instr(
            IrInstr::Br {
                target: join,
                args: b,
            },
            None,
        );
        self.builder.set_current_block(join);
        Ok(joined)
    }
}
