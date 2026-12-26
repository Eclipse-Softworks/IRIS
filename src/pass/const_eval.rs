//! Compile-Time Constant Evaluation (CTFE) engine for IRIS.
//!
//! Evaluates constant expressions at compile time, supporting:
//! - Arithmetic and logic operations on scalars (`i64`, `f64`, `bool`, `str`)
//! - Array length expressions `[T; N]` and compile-time shape calculations
//! - Global constant (`const`) definitions and topological dependency resolution
//! - Compile-time assertions and array bounds validation

use crate::error::PassError;
use crate::parser::ast::{
    AstBinOp, AstBlock, AstExpr, AstFunction, AstModule, AstScalarKind, AstStmt, AstType,
    AstUnaryOp,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// A compile-time evaluated constant value.
#[derive(Debug, Clone, PartialEq)]
pub enum ConstValue {
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(String),
    Tuple(Vec<ConstValue>),
    Array(Vec<ConstValue>),
}

impl ConstValue {
    pub fn as_int(&self) -> Option<i64> {
        match self {
            ConstValue::Int(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_usize(&self) -> Option<usize> {
        match self {
            ConstValue::Int(n) if *n >= 0 => Some(*n as usize),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            ConstValue::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_float(&self) -> Option<f64> {
        match self {
            ConstValue::Float(f) => Some(*f),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            ConstValue::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            ConstValue::Int(_) => "i64",
            ConstValue::Float(_) => "f64",
            ConstValue::Bool(_) => "bool",
            ConstValue::Str(_) => "str",
            ConstValue::Tuple(_) => "tuple",
            ConstValue::Array(_) => "array",
        }
    }
}

/// Errors that occur during compile-time constant evaluation.
#[derive(Debug, Clone, PartialEq)]
pub enum ConstEvalError {
    NonConstExpr(String),
    TypeMismatch {
        expected: &'static str,
        found: String,
    },
    DivisionByZero,
    NegativeArrayLength(i64),
    UndefinedIdentifier(String),
    CycleDetected(String),
    IndexOutOfBounds {
        index: usize,
        len: usize,
    },
    Custom(String),
    /// Checked integer arithmetic overflowed, e.g. `multiplication (a * b)`.
    Overflow(String),
    /// A `return` unwinding to the `const def` call that gives its value.
    /// Only one outside any call reaches a caller.
    Return(ConstValue),
}

impl std::fmt::Display for ConstEvalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConstEvalError::NonConstExpr(desc) => {
                write!(f, "expression is not a compile-time constant: {}", desc)
            }
            ConstEvalError::TypeMismatch { expected, found } => {
                write!(
                    f,
                    "type mismatch in const evaluation: expected {}, found {}",
                    expected, found
                )
            }
            ConstEvalError::DivisionByZero => {
                write!(f, "attempted to divide by zero in constant expression")
            }
            ConstEvalError::NegativeArrayLength(len) => {
                write!(f, "array length must be non-negative, found {}", len)
            }
            ConstEvalError::UndefinedIdentifier(name) => {
                write!(
                    f,
                    "undefined constant or symbol in constant expression: '{}'",
                    name
                )
            }
            ConstEvalError::CycleDetected(cycle) => {
                write!(
                    f,
                    "circular dependency detected in constant definition: {}",
                    cycle
                )
            }
            ConstEvalError::IndexOutOfBounds { index, len } => {
                write!(
                    f,
                    "index out of bounds in const evaluation: index {} length {}",
                    index, len
                )
            }
            ConstEvalError::Custom(msg) => write!(f, "const evaluation error: {}", msg),
            ConstEvalError::Overflow(what) => {
                write!(f, "integer overflow in {} in a constant expression", what)
            }
            ConstEvalError::Return(_) => {
                write!(f, "`return` outside a function in a constant expression")
            }
        }
    }
}

impl std::error::Error for ConstEvalError {}

/// Compile-time constant evaluator environment.
///
/// Values live in nested scopes, as they do when the program runs: a block's
/// `val`s end with it, an assignment updates the variable where it was
/// declared, and a `const def` call sees only the constants and its own
/// parameters. `static_assert` reports what this computes, so it must agree
/// with the program (#145).
#[derive(Debug, Clone)]
pub struct ConstEvaluator {
    /// Innermost last. Scope 0 holds the constants.
    scopes: Vec<HashMap<String, ConstValue>>,
    functions: Arc<HashMap<String, AstFunction>>,
    brought: Arc<BroughtNames>,
    call_depth: usize,
}

/// How a program reaches what the modules it brings in define, as lowering
/// resolves it: `geom.area(3)` and `geom.SIDES` through `qualifiers`
/// (`geom` -> the mangled prefix `geom`), and a `pub` item by its plain name
/// through `prefixes`, which are tried first. Brought items are merged into
/// the program as `prefix__name`; `private` lists the non-`pub` ones.
#[derive(Debug, Clone, Default)]
pub struct BroughtNames {
    pub prefixes: Vec<String>,
    pub qualifiers: HashMap<String, String>,
    pub private: HashSet<String>,
}

impl Default for ConstEvaluator {
    fn default() -> Self {
        Self::new()
    }
}

impl ConstEvaluator {
    pub fn new() -> Self {
        Self::with_env(HashMap::new())
    }

    pub fn with_env(env: HashMap<String, ConstValue>) -> Self {
        Self {
            scopes: vec![env],
            functions: Arc::new(HashMap::new()),
            brought: Arc::new(BroughtNames::default()),
            call_depth: 0,
        }
    }

    pub fn with_module(module: &AstModule) -> Self {
        Self::with_module_brought(module, BroughtNames::default())
    }

    /// The module's functions and constants, reached as `brought` says.
    pub fn with_module_brought(module: &AstModule, brought: BroughtNames) -> Self {
        let mut eval = Self::new();
        eval.brought = Arc::new(brought);
        // Every function, so a call of one that is not `const def` says so
        // rather than that it does not exist.
        for func in &module.functions {
            eval.register_function(func.clone());
        }
        // A constant may use one declared after it: evaluate in rounds until
        // no more resolve. One that never does (its value needs the program
        // to run) is left unbound.
        let mut pending: Vec<_> = module.consts.iter().collect();
        while !pending.is_empty() {
            let before = pending.len();
            pending.retain(|c| match eval.eval_expr(&c.value) {
                Ok(val) => {
                    eval.bind(c.name.name.clone(), val);
                    false
                }
                Err(_) => true,
            });
            if pending.len() == before {
                break;
            }
        }
        eval
    }

    pub fn register_function(&mut self, func: AstFunction) {
        Arc::make_mut(&mut self.functions).insert(func.name.name.clone(), func);
    }

    /// Binds `name` in the innermost scope.
    pub fn bind(&mut self, name: impl Into<String>, val: ConstValue) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name.into(), val);
        }
    }

    pub fn get(&self, name: &str) -> Option<&ConstValue> {
        self.scopes.iter().rev().find_map(|s| s.get(name))
    }

    /// Updates `name` in the scope that declared it.
    fn assign(&mut self, name: &str, val: ConstValue) -> Result<(), ConstEvalError> {
        match self.scopes.iter_mut().rev().find_map(|s| s.get_mut(name)) {
            Some(slot) => {
                *slot = val;
                Ok(())
            }
            None => Err(ConstEvalError::UndefinedIdentifier(name.to_owned())),
        }
    }

    /// What a plain name for a function or constant refers to: a brought
    /// module's `pub` item of that name first, as lowering resolves it, then
    /// the name itself.
    fn resolve_global(&self, name: &str, exists: impl Fn(&str) -> bool) -> String {
        for prefix in &self.brought.prefixes {
            let candidate = format!("{prefix}__{name}");
            if !self.brought.private.contains(&candidate) && exists(&candidate) {
                return candidate;
            }
        }
        name.to_owned()
    }

    /// The mangled prefix when `base` names a brought module (`geom` in
    /// `geom.area(3)`), not a value.
    fn qualifier(&self, base: &AstExpr) -> Option<String> {
        let AstExpr::Ident(q) = base else {
            return None;
        };
        if self.get(&q.name).is_some() {
            return None;
        }
        self.brought.qualifiers.get(&q.name).cloned()
    }

    /// Evaluates an AST expression into a `ConstValue`.
    pub fn eval_expr(&self, expr: &AstExpr) -> Result<ConstValue, ConstEvalError> {
        self.clone().eval(expr)
    }

    fn eval(&mut self, expr: &AstExpr) -> Result<ConstValue, ConstEvalError> {
        match expr {
            AstExpr::IntLit { value, .. } => Ok(ConstValue::Int(*value)),
            AstExpr::FloatLit { value, .. } => Ok(ConstValue::Float(*value)),
            AstExpr::BoolLit { value, .. } => Ok(ConstValue::Bool(*value)),
            AstExpr::StringLit { value, .. } => Ok(ConstValue::Str(value.clone())),
            AstExpr::Ident(ident) => {
                // A local, then a constant.
                if let Some(v) = self.scopes[1..]
                    .iter()
                    .rev()
                    .find_map(|s| s.get(&ident.name))
                {
                    return Ok(v.clone());
                }
                let name = self.resolve_global(&ident.name, |c| self.scopes[0].contains_key(c));
                self.scopes[0]
                    .get(&name)
                    .cloned()
                    .ok_or_else(|| ConstEvalError::UndefinedIdentifier(ident.name.clone()))
            }
            // `geom.SIDES`: a brought module's constant.
            AstExpr::FieldAccess { base, field, .. } if self.qualifier(base).is_some() => {
                let prefix = self.qualifier(base).unwrap_or_default();
                let name = format!("{prefix}__{field}");
                self.scopes[0]
                    .get(&name)
                    .cloned()
                    .ok_or(ConstEvalError::UndefinedIdentifier(name))
            }
            // `geom.area(3)`: a brought module's function.
            AstExpr::MethodCall {
                base,
                method,
                args,
                names,
                span,
            } if self.qualifier(base).is_some() => {
                let prefix = self.qualifier(base).unwrap_or_default();
                let (args, named) = args.split_at(args.len() - names.len());
                let call = AstExpr::Call {
                    callee: crate::parser::ast::Ident {
                        name: format!("{prefix}__{method}"),
                        span: *span,
                    },
                    args: args.to_vec(),
                    named_args: names.iter().cloned().zip(named.iter().cloned()).collect(),
                    span: *span,
                };
                self.eval(&call)
            }
            AstExpr::UnaryOp {
                op, expr: inner, ..
            } => {
                let v = self.eval(inner)?;
                match (op, v) {
                    (AstUnaryOp::Neg, ConstValue::Int(n)) => n
                        .checked_neg()
                        .map(ConstValue::Int)
                        .ok_or_else(|| ConstEvalError::Overflow(format!("negation (-({n}))"))),
                    (AstUnaryOp::Neg, ConstValue::Float(f)) => Ok(ConstValue::Float(-f)),
                    (AstUnaryOp::Not, ConstValue::Bool(b)) => Ok(ConstValue::Bool(!b)),
                    (op, other) => Err(ConstEvalError::TypeMismatch {
                        expected: match op {
                            AstUnaryOp::Neg => "number",
                            AstUnaryOp::Not => "bool",
                        },
                        found: other.type_name().to_string(),
                    }),
                }
            }
            AstExpr::BinOp { op, lhs, rhs, .. } => {
                // Short-circuiting for logical operators
                if *op == AstBinOp::And {
                    let l = self.eval(lhs)?;
                    let b = l.as_bool().ok_or_else(|| ConstEvalError::TypeMismatch {
                        expected: "bool",
                        found: l.type_name().to_string(),
                    })?;
                    if !b {
                        return Ok(ConstValue::Bool(false));
                    }
                    let r = self.eval(rhs)?;
                    let rb = r.as_bool().ok_or_else(|| ConstEvalError::TypeMismatch {
                        expected: "bool",
                        found: r.type_name().to_string(),
                    })?;
                    return Ok(ConstValue::Bool(rb));
                }

                if *op == AstBinOp::Or {
                    let l = self.eval(lhs)?;
                    let b = l.as_bool().ok_or_else(|| ConstEvalError::TypeMismatch {
                        expected: "bool",
                        found: l.type_name().to_string(),
                    })?;
                    if b {
                        return Ok(ConstValue::Bool(true));
                    }
                    let r = self.eval(rhs)?;
                    let rb = r.as_bool().ok_or_else(|| ConstEvalError::TypeMismatch {
                        expected: "bool",
                        found: r.type_name().to_string(),
                    })?;
                    return Ok(ConstValue::Bool(rb));
                }

                let left = self.eval(lhs)?;
                let right = self.eval(rhs)?;

                match (op, left, right) {
                    // Int arithmetic
                    (AstBinOp::Add, ConstValue::Int(a), ConstValue::Int(b)) => a
                        .checked_add(b)
                        .map(ConstValue::Int)
                        .ok_or_else(|| ConstEvalError::Overflow(format!("addition ({a} + {b})"))),
                    (AstBinOp::Sub, ConstValue::Int(a), ConstValue::Int(b)) => {
                        a.checked_sub(b).map(ConstValue::Int).ok_or_else(|| {
                            ConstEvalError::Overflow(format!("subtraction ({a} - {b})"))
                        })
                    }
                    (AstBinOp::Mul, ConstValue::Int(a), ConstValue::Int(b)) => {
                        a.checked_mul(b).map(ConstValue::Int).ok_or_else(|| {
                            ConstEvalError::Overflow(format!("multiplication ({a} * {b})"))
                        })
                    }
                    (AstBinOp::Div, ConstValue::Int(a), ConstValue::Int(b)) => {
                        if b == 0 {
                            Err(ConstEvalError::DivisionByZero)
                        } else {
                            a.checked_div(b).map(ConstValue::Int).ok_or_else(|| {
                                ConstEvalError::Overflow(format!("division ({a} / {b})"))
                            })
                        }
                    }
                    (AstBinOp::Mod, ConstValue::Int(a), ConstValue::Int(b)) => {
                        if b == 0 {
                            Err(ConstEvalError::DivisionByZero)
                        } else {
                            Ok(ConstValue::Int(a.wrapping_rem(b)))
                        }
                    }

                    // Float arithmetic
                    (AstBinOp::Add, ConstValue::Float(a), ConstValue::Float(b)) => {
                        Ok(ConstValue::Float(a + b))
                    }
                    (AstBinOp::Sub, ConstValue::Float(a), ConstValue::Float(b)) => {
                        Ok(ConstValue::Float(a - b))
                    }
                    (AstBinOp::Mul, ConstValue::Float(a), ConstValue::Float(b)) => {
                        Ok(ConstValue::Float(a * b))
                    }
                    (AstBinOp::Div, ConstValue::Float(a), ConstValue::Float(b)) => {
                        Ok(ConstValue::Float(a / b))
                    }

                    // String concatenation
                    (AstBinOp::Add, ConstValue::Str(a), ConstValue::Str(b)) => {
                        let mut s = a;
                        s.push_str(&b);
                        Ok(ConstValue::Str(s))
                    }

                    // Comparisons
                    (AstBinOp::CmpEq, a, b) => Ok(ConstValue::Bool(a == b)),
                    (AstBinOp::CmpNe, a, b) => Ok(ConstValue::Bool(a != b)),
                    (AstBinOp::CmpLt, ConstValue::Int(a), ConstValue::Int(b)) => {
                        Ok(ConstValue::Bool(a < b))
                    }
                    (AstBinOp::CmpLe, ConstValue::Int(a), ConstValue::Int(b)) => {
                        Ok(ConstValue::Bool(a <= b))
                    }
                    (AstBinOp::CmpGt, ConstValue::Int(a), ConstValue::Int(b)) => {
                        Ok(ConstValue::Bool(a > b))
                    }
                    (AstBinOp::CmpGe, ConstValue::Int(a), ConstValue::Int(b)) => {
                        Ok(ConstValue::Bool(a >= b))
                    }
                    (AstBinOp::CmpLt, ConstValue::Float(a), ConstValue::Float(b)) => {
                        Ok(ConstValue::Bool(a < b))
                    }
                    (AstBinOp::CmpLe, ConstValue::Float(a), ConstValue::Float(b)) => {
                        Ok(ConstValue::Bool(a <= b))
                    }
                    (AstBinOp::CmpGt, ConstValue::Float(a), ConstValue::Float(b)) => {
                        Ok(ConstValue::Bool(a > b))
                    }
                    (AstBinOp::CmpGe, ConstValue::Float(a), ConstValue::Float(b)) => {
                        Ok(ConstValue::Bool(a >= b))
                    }

                    (op, l, r) => Err(ConstEvalError::TypeMismatch {
                        expected: "compatible operands for binary op",
                        found: format!("{} {:?} {}", l.type_name(), op, r.type_name()),
                    }),
                }
            }
            AstExpr::If {
                cond,
                then_block,
                else_block,
                ..
            } => {
                let cond_val = self.eval(cond)?;
                let is_true = cond_val
                    .as_bool()
                    .ok_or_else(|| ConstEvalError::TypeMismatch {
                        expected: "bool",
                        found: cond_val.type_name().to_string(),
                    })?;

                if is_true {
                    self.eval_scoped(then_block)
                } else if let Some(alt) = else_block {
                    self.eval_scoped(alt)
                } else {
                    Ok(ConstValue::Tuple(vec![]))
                }
            }
            AstExpr::Block(block) => self.eval_scoped(block),
            AstExpr::Tuple { elements, .. } => {
                let vals: Result<Vec<_>, _> = elements.iter().map(|e| self.eval(e)).collect();
                Ok(ConstValue::Tuple(vals?))
            }
            AstExpr::TupleIndex { base, index, .. } => {
                let base_val = self.eval(base)?;
                match base_val {
                    ConstValue::Tuple(elements) => {
                        if *index < elements.len() {
                            Ok(elements[*index].clone())
                        } else {
                            Err(ConstEvalError::IndexOutOfBounds {
                                index: *index,
                                len: elements.len(),
                            })
                        }
                    }
                    other => Err(ConstEvalError::TypeMismatch {
                        expected: "tuple",
                        found: other.type_name().to_string(),
                    }),
                }
            }
            AstExpr::ArrayLit { elems, .. } => {
                let vals: Result<Vec<_>, _> = elems.iter().map(|e| self.eval(e)).collect();
                Ok(ConstValue::Array(vals?))
            }
            AstExpr::Index { base, indices, .. } => {
                let base_val = self.eval(base)?;
                if indices.len() != 1 {
                    return Err(ConstEvalError::NonConstExpr(
                        "indexing with more than one index".into(),
                    ));
                }
                let idx_val = self.eval(&indices[0])?;
                let idx = idx_val
                    .as_usize()
                    .ok_or_else(|| ConstEvalError::TypeMismatch {
                        expected: "usize",
                        found: idx_val.type_name().to_string(),
                    })?;

                match base_val {
                    ConstValue::Array(elements) => {
                        if idx < elements.len() {
                            Ok(elements[idx].clone())
                        } else {
                            Err(ConstEvalError::IndexOutOfBounds {
                                index: idx,
                                len: elements.len(),
                            })
                        }
                    }
                    other => Err(ConstEvalError::TypeMismatch {
                        expected: "array",
                        found: other.type_name().to_string(),
                    }),
                }
            }
            AstExpr::Cast {
                expr: inner, ty, ..
            } => {
                let v = self.eval(inner)?;
                match (v, ty) {
                    (
                        ConstValue::Int(n),
                        AstType::Scalar(crate::parser::ast::AstScalarKind::F64, _),
                    ) => Ok(ConstValue::Float(n as f64)),
                    (
                        ConstValue::Int(n),
                        AstType::Scalar(crate::parser::ast::AstScalarKind::F32, _),
                    ) => Ok(ConstValue::Float(n as f64)),
                    (ConstValue::Float(f), AstType::Scalar(k, _)) if is_int_scalar(k) => {
                        Ok(ConstValue::Int(f as i64))
                    }
                    (ConstValue::Int(n), AstType::Scalar(k, _)) if is_int_scalar(k) => {
                        Ok(ConstValue::Int(n))
                    }
                    (other, _) => Ok(other),
                }
            }
            AstExpr::Call { callee, args, .. } => {
                if callee.name == "static_assert" || callee.name == "const_assert" {
                    if args.is_empty() {
                        return Err(ConstEvalError::Custom(
                            "static_assert requires at least 1 boolean argument".into(),
                        ));
                    }
                    let cond = self.eval(&args[0])?;
                    let passed = cond.as_bool().ok_or_else(|| ConstEvalError::TypeMismatch {
                        expected: "bool",
                        found: cond.type_name().to_string(),
                    })?;
                    if !passed {
                        let msg = if args.len() > 1 {
                            match self.eval(&args[1])? {
                                ConstValue::Str(s) => s,
                                other => format!("static assertion failed: {:?}", other),
                            }
                        } else {
                            "static assertion failed".to_string()
                        };
                        return Err(ConstEvalError::Custom(msg));
                    }
                    return Ok(ConstValue::Bool(true));
                }

                if self.call_depth >= 256 {
                    return Err(ConstEvalError::Custom(
                        "calls nested more than 256 deep (recursion that does not end?)".into(),
                    ));
                }

                let functions = Arc::clone(&self.functions);
                let resolved = self.resolve_global(&callee.name, |c| functions.contains_key(c));
                let func = functions.get(&resolved).ok_or_else(|| {
                    ConstEvalError::UndefinedIdentifier(format!("const function '{}'", callee.name))
                })?;

                if !func.is_const {
                    return Err(ConstEvalError::NonConstExpr(format!(
                        "function '{}' is not declared with 'const def'",
                        callee.name
                    )));
                }

                if args.len() != func.params.len() {
                    return Err(ConstEvalError::Custom(format!(
                        "const function '{}' expects {} arguments, got {}",
                        callee.name,
                        func.params.len(),
                        args.len()
                    )));
                }

                let mut arg_vals = Vec::with_capacity(args.len());
                for arg in args {
                    arg_vals.push(self.eval(arg)?);
                }

                // The callee sees the constants and its parameters, not the
                // caller's locals.
                let mut call_eval = ConstEvaluator {
                    scopes: vec![self.scopes[0].clone(), HashMap::new()],
                    functions: Arc::clone(&self.functions),
                    brought: Arc::clone(&self.brought),
                    call_depth: self.call_depth + 1,
                };
                for (param, val) in func.params.iter().zip(arg_vals) {
                    call_eval.bind(param.name.name.clone(), val);
                }

                match call_eval.exec_block(&func.body) {
                    Err(ConstEvalError::Return(value)) => Ok(value),
                    other => other,
                }
            }
            other => Err(ConstEvalError::NonConstExpr(describe(other).to_owned())),
        }
    }

    /// Evaluates a block as a function body, in a scope of its own: a
    /// `return` gives its value.
    pub fn eval_block(&self, block: &AstBlock) -> Result<ConstValue, ConstEvalError> {
        let mut scoped_eval = self.clone();
        scoped_eval.scopes.push(HashMap::new());
        scoped_eval.eval_block_mut(block)
    }

    /// Evaluates a block as a function body in the current scope, so its
    /// bindings remain afterwards: a `return` gives its value.
    pub fn eval_block_mut(&mut self, block: &AstBlock) -> Result<ConstValue, ConstEvalError> {
        match self.exec_block(block) {
            Err(ConstEvalError::Return(value)) => Ok(value),
            other => other,
        }
    }

    /// Runs `block` in a new innermost scope, which ends with it.
    fn eval_scoped(&mut self, block: &AstBlock) -> Result<ConstValue, ConstEvalError> {
        self.scopes.push(HashMap::new());
        let result = self.exec_block(block);
        self.scopes.pop();
        result
    }

    /// Runs `block`'s statements and tail in the current scope. A `return`
    /// unwinds as `ConstEvalError::Return` to the call that catches it.
    fn exec_block(&mut self, block: &AstBlock) -> Result<ConstValue, ConstEvalError> {
        for stmt in &block.stmts {
            match stmt {
                AstStmt::Let { name, init, .. } => {
                    let val = self.eval(init)?;
                    self.bind(name.name.clone(), val);
                }
                AstStmt::LetTuple { names, init, .. } => {
                    let val = self.eval(init)?;
                    if let ConstValue::Tuple(elements) = val {
                        if elements.len() != names.len() {
                            return Err(ConstEvalError::Custom(format!(
                                "tuple destructuring mismatch: expected {} values, got {}",
                                names.len(),
                                elements.len()
                            )));
                        }
                        for (ident, v) in names.iter().zip(elements) {
                            self.bind(ident.name.clone(), v);
                        }
                    } else {
                        return Err(ConstEvalError::TypeMismatch {
                            expected: "tuple",
                            found: val.type_name().to_string(),
                        });
                    }
                }
                AstStmt::Assign {
                    target, value, op, ..
                } => {
                    let new_val = self.eval(value)?;
                    if let AstExpr::Ident(ident) = target.as_ref() {
                        let final_val = if let Some(bin_op) = op {
                            let curr = self.get(&ident.name).cloned().ok_or_else(|| {
                                ConstEvalError::UndefinedIdentifier(ident.name.clone())
                            })?;
                            match (bin_op, curr, new_val) {
                                (
                                    crate::ir::instr::BinOp::Add,
                                    ConstValue::Int(a),
                                    ConstValue::Int(b),
                                ) => ConstValue::Int(a.checked_add(b).ok_or_else(|| {
                                    ConstEvalError::Overflow(format!("addition ({a} + {b})"))
                                })?),
                                (
                                    crate::ir::instr::BinOp::Sub,
                                    ConstValue::Int(a),
                                    ConstValue::Int(b),
                                ) => ConstValue::Int(a.checked_sub(b).ok_or_else(|| {
                                    ConstEvalError::Overflow(format!("subtraction ({a} - {b})"))
                                })?),
                                (
                                    crate::ir::instr::BinOp::Mul,
                                    ConstValue::Int(a),
                                    ConstValue::Int(b),
                                ) => ConstValue::Int(a.checked_mul(b).ok_or_else(|| {
                                    ConstEvalError::Overflow(format!("multiplication ({a} * {b})"))
                                })?),
                                _ => {
                                    return Err(ConstEvalError::NonConstExpr(
                                        "this compound assignment".into(),
                                    ))
                                }
                            }
                        } else {
                            new_val
                        };
                        self.assign(&ident.name, final_val)?;
                    } else {
                        return Err(ConstEvalError::NonConstExpr(
                            "an assignment to a field or element".into(),
                        ));
                    }
                }
                AstStmt::While { cond, body, .. } => {
                    let mut iterations = 0;
                    loop {
                        let c = self.eval(cond)?;
                        let go = c.as_bool().ok_or_else(|| ConstEvalError::TypeMismatch {
                            expected: "bool",
                            found: c.type_name().to_string(),
                        })?;
                        if !go {
                            break;
                        }
                        iterations += 1;
                        if iterations > 100_000 {
                            return Err(ConstEvalError::Custom(
                                "a loop ran more than 100,000 times".into(),
                            ));
                        }
                        self.eval_scoped(body)?;
                    }
                }
                AstStmt::ForRange {
                    var,
                    start,
                    end,
                    inclusive,
                    step,
                    body,
                    ..
                } => {
                    let s =
                        self.eval(start)?
                            .as_int()
                            .ok_or_else(|| ConstEvalError::TypeMismatch {
                                expected: "i64",
                                found: "non-int".into(),
                            })?;
                    let e =
                        self.eval(end)?
                            .as_int()
                            .ok_or_else(|| ConstEvalError::TypeMismatch {
                                expected: "i64",
                                found: "non-int".into(),
                            })?;
                    let st = if let Some(step_expr) = step {
                        self.eval(step_expr)?.as_int().unwrap_or(1)
                    } else {
                        1
                    };
                    // The loop variable lives in a scope of the loop's own.
                    self.scopes.push(HashMap::new());
                    let looped = self.run_range(&var.name, s, e, *inclusive, st, body);
                    self.scopes.pop();
                    looped?;
                }
                AstStmt::Return { value, .. } => {
                    let value = match value {
                        Some(val_expr) => self.eval(val_expr)?,
                        None => ConstValue::Tuple(vec![]),
                    };
                    return Err(ConstEvalError::Return(value));
                }
                AstStmt::Expr(expr) => {
                    let _ = self.eval(expr)?;
                }
                AstStmt::Break { .. } => {
                    return Err(ConstEvalError::NonConstExpr("a `break`".into()))
                }
                AstStmt::Continue { .. } => {
                    return Err(ConstEvalError::NonConstExpr("a `continue`".into()))
                }
                _ => return Err(ConstEvalError::NonConstExpr("this statement".into())),
            }
        }

        if let Some(tail) = &block.tail {
            self.eval(tail)
        } else {
            Ok(ConstValue::Tuple(vec![]))
        }
    }

    /// `for var in start..end` (or `..=`), in the loop's scope.
    fn run_range(
        &mut self,
        var: &str,
        start: i64,
        end: i64,
        inclusive: bool,
        step: i64,
        body: &AstBlock,
    ) -> Result<(), ConstEvalError> {
        let mut curr = start;
        let mut iterations = 0;
        while if inclusive { curr <= end } else { curr < end } {
            iterations += 1;
            if iterations > 100_000 {
                return Err(ConstEvalError::Custom(
                    "a loop ran more than 100,000 times".into(),
                ));
            }
            self.bind(var.to_owned(), ConstValue::Int(curr));
            self.eval_scoped(body)?;
            match curr.checked_add(step) {
                Some(next) => curr = next,
                None => break,
            }
        }
        Ok(())
    }

    /// Evaluates an expression as an integer length for arrays (`[T; N]`).
    pub fn eval_array_len(&self, expr: &AstExpr) -> Result<usize, ConstEvalError> {
        let val = self.eval_expr(expr)?;
        match val {
            ConstValue::Int(n) if n >= 0 => Ok(n as usize),
            ConstValue::Int(n) => Err(ConstEvalError::NegativeArrayLength(n)),
            other => Err(ConstEvalError::TypeMismatch {
                expected: "non-negative integer",
                found: other.type_name().to_string(),
            }),
        }
    }
}

/// A compiler pass that resolves global `const` declarations and evaluates
/// array sizes / shape parameters across the `AstModule`.
#[derive(Default)]
pub struct ConstEvalPass;

impl ConstEvalPass {
    pub fn new() -> Self {
        Self
    }

    /// Analyzes an `AstModule`, evaluates all top-level `const` declarations in dependency
    /// order, and updates constant generic array dimensions in-place.
    pub fn run(&mut self, module: &mut AstModule) -> Result<ConstEvaluator, PassError> {
        let mut evaluator = ConstEvaluator::new();
        let mut pending: HashMap<String, &AstExpr> = HashMap::new();

        for c in &module.consts {
            pending.insert(c.name.name.clone(), &c.value);
        }

        let mut resolved: HashSet<String> = HashSet::new();
        let mut in_progress: Vec<String> = Vec::new();

        fn resolve_const(
            name: &str,
            pending: &HashMap<String, &AstExpr>,
            evaluator: &mut ConstEvaluator,
            resolved: &mut HashSet<String>,
            in_progress: &mut Vec<String>,
        ) -> Result<(), PassError> {
            if resolved.contains(name) {
                return Ok(());
            }
            if let Some(pos) = in_progress.iter().position(|x| x == name) {
                let cycle = in_progress[pos..].join(" -> ") + " -> " + name;
                return Err(PassError::ConstEvalError {
                    detail: format!("Circular constant dependency: {}", cycle),
                });
            }

            let expr = pending.get(name).ok_or_else(|| PassError::ConstEvalError {
                detail: format!("Undefined constant: {}", name),
            })?;

            in_progress.push(name.to_string());

            // Collect free identifiers in `expr` that match pending constants
            let deps = collect_free_idents(expr);
            for dep in deps {
                if pending.contains_key(&dep) {
                    resolve_const(&dep, pending, evaluator, resolved, in_progress)?;
                }
            }

            in_progress.pop();

            let val = evaluator
                .eval_expr(expr)
                .map_err(|e| PassError::ConstEvalError {
                    detail: format!("Error evaluating constant '{}': {}", name, e),
                })?;

            evaluator.bind(name, val);
            resolved.insert(name.to_string());
            Ok(())
        }

        let const_names: Vec<String> = pending.keys().cloned().collect();
        for name in const_names {
            resolve_const(
                &name,
                &pending,
                &mut evaluator,
                &mut resolved,
                &mut in_progress,
            )?;
        }

        // Simplify array types in structs and functions
        for s in &mut module.structs {
            for f in &mut s.fields {
                simplify_type(&mut f.ty, &evaluator);
            }
        }

        for func in &mut module.functions {
            for p in &mut func.params {
                simplify_type(&mut p.ty, &evaluator);
            }
            simplify_type(&mut func.return_ty, &evaluator);
            simplify_block(&mut func.body, &evaluator);
        }

        Ok(evaluator)
    }
}

fn collect_free_idents(expr: &AstExpr) -> Vec<String> {
    let mut idents = Vec::new();
    match expr {
        AstExpr::Ident(id) => idents.push(id.name.clone()),
        AstExpr::UnaryOp { expr, .. } => idents.extend(collect_free_idents(expr)),
        AstExpr::BinOp { lhs, rhs, .. } => {
            idents.extend(collect_free_idents(lhs));
            idents.extend(collect_free_idents(rhs));
        }
        AstExpr::If {
            cond,
            then_block,
            else_block,
            ..
        } => {
            idents.extend(collect_free_idents(cond));
            for stmt in &then_block.stmts {
                if let AstStmt::Expr(e) = stmt {
                    idents.extend(collect_free_idents(e));
                }
            }
            if let Some(t) = &then_block.tail {
                idents.extend(collect_free_idents(t));
            }
            if let Some(eb) = else_block {
                for stmt in &eb.stmts {
                    if let AstStmt::Expr(e) = stmt {
                        idents.extend(collect_free_idents(e));
                    }
                }
                if let Some(t) = &eb.tail {
                    idents.extend(collect_free_idents(t));
                }
            }
        }
        AstExpr::Tuple { elements, .. } => {
            for el in elements {
                idents.extend(collect_free_idents(el));
            }
        }
        AstExpr::ArrayLit { elems, .. } => {
            for el in elems {
                idents.extend(collect_free_idents(el));
            }
        }
        _ => {}
    }
    idents
}

fn simplify_type(ty: &mut AstType, evaluator: &ConstEvaluator) {
    match ty {
        AstType::Array {
            elem,
            len,
            len_expr,
            ..
        } => {
            simplify_type(elem, evaluator);
            if *len == 0 {
                if let Some(expr) = len_expr {
                    if let Ok(eval_len) = evaluator.eval_array_len(expr) {
                        *len = eval_len;
                    }
                }
            }
        }
        AstType::Tuple(elems, _) => {
            for e in elems {
                simplify_type(e, evaluator);
            }
        }
        AstType::Option(inner, _)
        | AstType::Chan(inner, _)
        | AstType::Atomic(inner, _)
        | AstType::Mutex(inner, _)
        | AstType::Grad(inner, _)
        | AstType::Sparse(inner, _)
        | AstType::List(inner, _)
        | AstType::WeakRef(inner, _)
        | AstType::Ref(inner, _)
        | AstType::RefMut(inner, _)
        | AstType::Slice(inner, _) => {
            simplify_type(inner, evaluator);
        }
        AstType::Result(ok, err, _) | AstType::Map(ok, err, _) => {
            simplify_type(ok, evaluator);
            simplify_type(err, evaluator);
        }
        AstType::Fn { params, ret, .. } => {
            for p in params {
                simplify_type(p, evaluator);
            }
            simplify_type(ret, evaluator);
        }
        _ => {}
    }
}

fn simplify_block(block: &mut AstBlock, evaluator: &ConstEvaluator) {
    for stmt in &mut block.stmts {
        if let AstStmt::Let { ty: Some(ty), .. } = stmt {
            simplify_type(ty, evaluator);
        }
    }
}

/// What an expression the evaluator does not compute is, for its error.
fn describe(expr: &AstExpr) -> &'static str {
    match expr {
        AstExpr::MethodCall { .. } => "a method call",
        AstExpr::FieldAccess { .. } => "a field access",
        AstExpr::StructLit { .. } => "a record literal",
        AstExpr::Lambda { .. } => "a closure",
        AstExpr::When { .. } => "a `when`",
        AstExpr::MapLiteral { .. } => "a map literal",
        AstExpr::MacroCall { .. } => "a macro call",
        AstExpr::Await { .. } => "an `await`",
        AstExpr::Try { .. } | AstExpr::TryCatch { .. } => "error handling",
        AstExpr::Handle { .. } | AstExpr::Mask { .. } => "an effect handler",
        _ => "this kind of expression",
    }
}

fn is_int_scalar(k: &AstScalarKind) -> bool {
    matches!(
        k,
        AstScalarKind::I8
            | AstScalarKind::U8
            | AstScalarKind::I32
            | AstScalarKind::U32
            | AstScalarKind::I64
            | AstScalarKind::U64
            | AstScalarKind::USize
    )
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::ast::Ident;
    use crate::parser::lexer::Span;

    fn dummy_span() -> Span {
        Span::at(0)
    }

    fn int_lit(n: i64) -> AstExpr {
        AstExpr::IntLit {
            value: n,
            span: dummy_span(),
        }
    }

    fn bin_op(op: AstBinOp, lhs: AstExpr, rhs: AstExpr) -> AstExpr {
        AstExpr::BinOp {
            op,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
            span: dummy_span(),
        }
    }

    #[test]
    fn test_ctfe_arithmetic() {
        let eval = ConstEvaluator::new();
        // 2 + 3 * 4 = 14
        let expr = bin_op(
            AstBinOp::Add,
            int_lit(2),
            bin_op(AstBinOp::Mul, int_lit(3), int_lit(4)),
        );
        let res = eval.eval_expr(&expr).expect("eval succeeds");
        assert_eq!(res, ConstValue::Int(14));
    }

    #[test]
    fn test_ctfe_division_by_zero() {
        let eval = ConstEvaluator::new();
        let expr = bin_op(AstBinOp::Div, int_lit(10), int_lit(0));
        let err = eval.eval_expr(&expr).unwrap_err();
        assert_eq!(err, ConstEvalError::DivisionByZero);
    }

    #[test]
    fn test_ctfe_array_len_and_env() {
        let mut eval = ConstEvaluator::new();
        eval.bind("BUFFER_SIZE", ConstValue::Int(128));
        eval.bind("FACTOR", ConstValue::Int(2));

        // BUFFER_SIZE * FACTOR = 256
        let expr = bin_op(
            AstBinOp::Mul,
            AstExpr::Ident(Ident {
                name: "BUFFER_SIZE".into(),
                span: dummy_span(),
            }),
            AstExpr::Ident(Ident {
                name: "FACTOR".into(),
                span: dummy_span(),
            }),
        );

        let len = eval.eval_array_len(&expr).expect("array len evaluated");
        assert_eq!(len, 256);
    }

    #[test]
    fn test_ctfe_boolean_logic() {
        let eval = ConstEvaluator::new();
        // 10 > 5 && 3 <= 3 -> true
        let expr = bin_op(
            AstBinOp::And,
            bin_op(AstBinOp::CmpGt, int_lit(10), int_lit(5)),
            bin_op(AstBinOp::CmpLe, int_lit(3), int_lit(3)),
        );
        let res = eval.eval_expr(&expr).expect("eval succeeds");
        assert_eq!(res, ConstValue::Bool(true));
    }

    #[test]
    fn test_ctfe_const_function_and_static_assert() {
        use crate::parser::ast::{AstBlock, AstFunction, AstParam, AstType};
        let mut eval = ConstEvaluator::new();

        // const def square(x: i64) -> i64 { return x * x }
        let square_fn = AstFunction {
            name: Ident {
                name: "square".into(),
                span: dummy_span(),
            },
            is_pub: false,
            type_params: vec![],
            params: vec![AstParam {
                name: Ident {
                    name: "x".into(),
                    span: dummy_span(),
                },
                ty: AstType::Scalar(AstScalarKind::I64, dummy_span()),
                default: None,
            }],
            return_ty: AstType::Scalar(AstScalarKind::I64, dummy_span()),
            effects: vec![],
            body: AstBlock {
                scope_id: 0,
                stmts: vec![AstStmt::Return {
                    value: Some(Box::new(bin_op(
                        AstBinOp::Mul,
                        AstExpr::Ident(Ident {
                            name: "x".into(),
                            span: dummy_span(),
                        }),
                        AstExpr::Ident(Ident {
                            name: "x".into(),
                            span: dummy_span(),
                        }),
                    ))),
                    span: dummy_span(),
                }],
                tail: None,
                span: dummy_span(),
            },
            span: dummy_span(),
            is_async: false,
            is_const: true,
            attrs: vec![],
            doc_comment: None,
        };
        eval.register_function(square_fn);

        // square(7) -> 49
        let call_expr = AstExpr::Call {
            callee: Ident {
                name: "square".into(),
                span: dummy_span(),
            },
            args: vec![int_lit(7)],
            named_args: vec![],
            span: dummy_span(),
        };
        assert_eq!(eval.eval_expr(&call_expr).unwrap(), ConstValue::Int(49));

        // static_assert(square(7) == 49)
        let assert_ok = AstExpr::Call {
            callee: Ident {
                name: "static_assert".into(),
                span: dummy_span(),
            },
            args: vec![bin_op(AstBinOp::CmpEq, call_expr.clone(), int_lit(49))],
            named_args: vec![],
            span: dummy_span(),
        };
        assert_eq!(eval.eval_expr(&assert_ok).unwrap(), ConstValue::Bool(true));

        // static_assert(square(7) == 50) -> fails!
        let assert_fail = AstExpr::Call {
            callee: Ident {
                name: "static_assert".into(),
                span: dummy_span(),
            },
            args: vec![bin_op(AstBinOp::CmpEq, call_expr, int_lit(50))],
            named_args: vec![],
            span: dummy_span(),
        };
        assert!(eval.eval_expr(&assert_fail).is_err());
    }

    #[test]
    fn test_ctfe_loop_evaluation() {
        let eval = ConstEvaluator::new();
        // let mut sum = 0; for i in 1..=5 { sum += i }; sum -> 15
        let block = AstBlock {
            scope_id: 0,
            stmts: vec![
                AstStmt::Let {
                    name: Ident {
                        name: "sum".into(),
                        span: dummy_span(),
                    },
                    ty: None,
                    init: Box::new(int_lit(0)),
                    is_var: true,
                    span: dummy_span(),
                },
                AstStmt::ForRange {
                    label: None,
                    var: Ident {
                        name: "i".into(),
                        span: dummy_span(),
                    },
                    start: Box::new(int_lit(1)),
                    end: Box::new(int_lit(5)),
                    inclusive: true,
                    step: None,
                    body: AstBlock {
                        scope_id: 0,
                        stmts: vec![AstStmt::Assign {
                            target: Box::new(AstExpr::Ident(Ident {
                                name: "sum".into(),
                                span: dummy_span(),
                            })),
                            op: Some(crate::ir::instr::BinOp::Add),
                            value: Box::new(AstExpr::Ident(Ident {
                                name: "i".into(),
                                span: dummy_span(),
                            })),
                            span: dummy_span(),
                        }],
                        tail: None,
                        span: dummy_span(),
                    },
                    span: dummy_span(),
                },
            ],
            tail: Some(Box::new(AstExpr::Ident(Ident {
                name: "sum".into(),
                span: dummy_span(),
            }))),
            span: dummy_span(),
        };

        assert_eq!(eval.eval_block(&block).unwrap(), ConstValue::Int(15));
    }

    /// Evaluates `expr` against the constants and functions of `items`.
    fn eval_in(items: &str, expr: &str) -> Result<ConstValue, ConstEvalError> {
        use crate::parser::{Lexer, Parser};
        let source = format!("{items}\nconst __PROBE: i64 = {expr}\n");
        let tokens = Lexer::new(&source).tokenize().expect("lexes");
        let module = Parser::new(&tokens).parse_module().expect("parses");
        let probe = module
            .consts
            .iter()
            .find(|c| c.name.name == "__PROBE")
            .expect("probe constant");
        ConstEvaluator::with_module(&module).eval_expr(&probe.value)
    }

    /// The evaluator must compute what the program computes: `static_assert`
    /// reports its answer (#145).
    #[test]
    fn test_ctfe_agrees_with_the_program() {
        // A `return` inside an `if` leaves the function. It used to leave
        // only the `if`, so `fact` recursed until the depth limit.
        let fact = "const def fact(n: i64) -> i64 {\n\
                    if n <= 1 { return 1 }\n\
                    return n * fact(n - 1)\n}";
        assert_eq!(eval_in(fact, "fact(5)"), Ok(ConstValue::Int(120)));

        // An assignment inside an `if` reaches the variable outside it. It
        // used to update a copy, so `f(5)` was 0.
        let assign = "const def f(n: i64) -> i64 {\n\
                      var r = 0\n\
                      if n > 0 { r = 1 }\n\
                      return r\n}";
        assert_eq!(eval_in(assign, "f(5)"), Ok(ConstValue::Int(1)));

        // A block's `val` ends with the block and does not replace the
        // outer one it shadows.
        let shadow = "const def g() -> i64 {\n\
                      val x = 1\n\
                      if true { val x = 2 }\n\
                      return x\n}";
        assert_eq!(eval_in(shadow, "g()"), Ok(ConstValue::Int(1)));

        // A `return` inside a loop leaves the function.
        let first = "const def first_square_over(n: i64) -> i64 {\n\
                     for i in 0..100 {\n\
                     if i * i > n { return i }\n\
                     }\n\
                     return -1\n}";
        assert_eq!(
            eval_in(first, "first_square_over(50)"),
            Ok(ConstValue::Int(8))
        );

        // A loop accumulating through a nested `if`.
        let evens = "const def evens(n: i64) -> i64 {\n\
                     var c = 0\n\
                     var i = 0\n\
                     while i < n {\n\
                     if i % 2 == 0 { c += 1 }\n\
                     i += 1\n\
                     }\n\
                     return c\n}";
        assert_eq!(eval_in(evens, "evens(10)"), Ok(ConstValue::Int(5)));

        // A callee sees the constants and its parameters, not its caller's
        // locals.
        let scope = "const K: i64 = 3\n\
                     const def inner() -> i64 { return y + K }\n\
                     const def outer() -> i64 {\n\
                     val y = 10\n\
                     return inner()\n}";
        assert!(matches!(
            eval_in(scope, "outer()"),
            Err(ConstEvalError::UndefinedIdentifier(name)) if name == "y"
        ));

        // A constant that uses one declared after it.
        assert_eq!(
            eval_in("const A: i64 = B * 2\nconst B: i64 = 21", "A"),
            Ok(ConstValue::Int(42))
        );

        // Negating the most negative integer overflows, as it does when the
        // program runs, rather than panicking the compiler.
        assert!(matches!(
            eval_in("const M: i64 = -9223372036854775807 - 1", "-M"),
            Err(ConstEvalError::Overflow(_))
        ));

        // A function that is not `const def` is named as such.
        assert!(matches!(
            eval_in("def plain() -> i64 { return 1 }", "plain()"),
            Err(ConstEvalError::NonConstExpr(why)) if why.contains("plain")
        ));
    }
}
