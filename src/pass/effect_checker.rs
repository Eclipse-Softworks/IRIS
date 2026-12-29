// Effect inference and verification pass.
//
// Walks the AST bottom-up, computing an effect row for every function
// (the union of callee effect rows), and verifies at each call site
// that the caller's effect row covers the callee's.
//
// Backward-compat: functions without an explicit `effect` clause are
// auto-promoted to their inferred effect row (no error). Strict mode
// (`--strict-effects`) requires explicit clauses on effectful functions.

use super::effect_registry::{EffectRegistry, EffectRow};
use crate::diagnostics::Diagnostic;
use crate::parser::ast::*;
use crate::parser::lexer::Span;
use std::collections::{HashMap, HashSet};

pub struct EffectChecker {
    pub registry: EffectRegistry,
    pub inferred: HashMap<String, EffectRow>,
    pub strict: bool,
    /// Violations with their codes. They fail a strict build and are printed
    /// as warnings otherwise.
    pub errors: Vec<(&'static str, Diagnostic)>,
    /// Advice, which never fails a build.
    pub warnings: Vec<Diagnostic>,
    /// The call graph's names of the methods of the program.
    methods: HashSet<String>,
}

/// `effect `io`` or `effects `alloc, io``, for a message.
fn effects_text<'a>(effects: impl IntoIterator<Item = &'a String>) -> String {
    let names: Vec<&str> = effects.into_iter().map(String::as_str).collect();
    let noun = if names.len() == 1 {
        "effect"
    } else {
        "effects"
    };
    format!("{noun} `{}`", names.join(", "))
}

/// The effects a declaration allows, for a message.
fn allowed_text(row: &EffectRow) -> String {
    if row.is_pure() {
        "no effects".to_owned()
    } else {
        format!("only `{}`", row.display())
    }
}

/// The name written in the source: a brought function carries its module's
/// name, and a method its trait's and type's.
fn shown(name: &str) -> &str {
    match name.rsplit_once("__") {
        Some((before, last)) if !before.is_empty() && !last.is_empty() => last,
        _ => name,
    }
}

impl EffectChecker {
    pub fn new(strict: bool) -> Self {
        Self {
            registry: EffectRegistry::new(),
            inferred: HashMap::new(),
            strict,
            errors: Vec::new(),
            warnings: Vec::new(),
            methods: HashSet::new(),
        }
    }

    fn report(
        &mut self,
        code: &'static str,
        span: Span,
        message: String,
        label: &str,
        help: Option<String>,
    ) {
        let mut diag = Diagnostic::error(message)
            .with_code(code)
            .with_primary_span(span.start.0, span.end.0, Some(label.to_owned()));
        if let Some(help) = help {
            diag = diag.with_help(help);
        }
        self.errors.push((code, diag));
    }

    /// Run the pass on an AST module. Collects errors instead of returning early.
    pub fn run(&mut self, ast: &AstModule) {
        self.register_extern_contracts(ast);
        self.methods = ast
            .impls
            .iter()
            .flat_map(|i| i.methods.iter().map(move |m| Self::mangle(i, m)))
            .collect();
        let call_graph = self.build_call_graph(ast);
        let order = self.topological_sort(&call_graph);

        let mut in_progress: HashSet<String> = HashSet::new();
        for name in &order {
            self.infer_function(ast, name, &call_graph, &mut in_progress);
        }
        // Second pass: revisit any function still missing (recursion loop).
        for name in call_graph.keys() {
            if !self.inferred.contains_key(name) {
                self.infer_function(ast, name, &call_graph, &mut HashSet::new());
            }
        }

        // Verify call sites.
        for func in &ast.functions {
            self.verify_call_sites(&func.name.name, &func.body);
        }
        for impl_def in &ast.impls {
            for method in &impl_def.methods {
                let mangled = Self::mangle(impl_def, method);
                self.verify_call_sites(&mangled, &method.body);
            }
        }
        self.verify_trait_impl_effects(ast);

        // Calls through function-valued parameters need the callback's effect
        // row, not a (non-existent) call-graph node named after the parameter.
        // Keep this as a strict-mode proof pass: default mode remains
        // backwards-compatible, while --strict-effects rejects any callback
        // whose effects cannot be proved to satisfy its declared contract.
        if self.strict {
            for func in &ast.functions {
                self.verify_higher_order_function(ast, func, &func.name.name);
            }
            for impl_def in &ast.impls {
                for method in &impl_def.methods {
                    let mangled = Self::mangle(impl_def, method);
                    self.verify_higher_order_function(ast, method, &mangled);
                }
            }
        }
        // In the order of the source, each once.
        let key = |d: &Diagnostic| {
            let start = d.primary_span().map_or(0, |s| s.0);
            (start, d.message.clone())
        };
        self.errors.sort_by_cached_key(|(code, d)| (key(d), *code));
        self.errors
            .dedup_by(|a, b| a.0 == b.0 && key(&a.1) == key(&b.1));
        self.warnings.sort_by_cached_key(key);
        self.warnings.dedup_by(|a, b| key(a) == key(b));
    }

    fn register_extern_contracts(&mut self, ast: &AstModule) {
        for external in &ast.extern_fns {
            match &external.effects {
                Some(effects) => {
                    let mut vars = Vec::new();
                    let mut concrete = Vec::new();
                    for effect in effects {
                        if effect
                            .chars()
                            .all(|ch| ch.is_ascii_uppercase() || ch == '_' || ch.is_ascii_digit())
                        {
                            vars.push(effect.clone());
                        } else {
                            concrete.push(effect.clone());
                        }
                    }
                    let row = EffectRow::from_parts(concrete, vars);
                    self.registry
                        .builtins
                        .insert(external.name.name.clone(), row.clone());
                    self.inferred.insert(external.name.name.clone(), row);
                }
                None if self.strict => {
                    self.report(
                        "E0306",
                        external.name.span,
                        format!(
                            "extern function `{}` does not say what effects it has",
                            external.name.name
                        ),
                        "no `effect` clause",
                        Some(
                            "write `effect pure` if it has none, or list them, for example \
                             `effect ffi, io`"
                                .into(),
                        ),
                    );
                    // Continue checking callers conservatively after reporting
                    // the missing contract; an unknown host call is never pure.
                    let row = EffectRow::from_strs(&["ffi"]);
                    self.registry
                        .builtins
                        .insert(external.name.name.clone(), row.clone());
                    self.inferred.insert(external.name.name.clone(), row);
                }
                None => {}
            }
        }
    }

    fn build_call_graph(&self, ast: &AstModule) -> HashMap<String, HashSet<String>> {
        let mut graph: HashMap<String, HashSet<String>> = HashMap::new();
        let top_level: HashSet<String> =
            ast.functions.iter().map(|f| f.name.name.clone()).collect();
        let mut method_impls: HashMap<String, HashSet<String>> = HashMap::new();
        for func in &ast.functions {
            let mut callees = HashSet::new();
            self.collect_callees_block(&func.body, &mut callees);
            graph.insert(func.name.name.clone(), callees);
        }
        for impl_def in &ast.impls {
            for method in &impl_def.methods {
                let mangled = Self::mangle(impl_def, method);
                let mut callees = HashSet::new();
                self.collect_callees_block(&method.body, &mut callees);
                graph.insert(mangled.clone(), callees);
                // The bare name is what an unresolved `x.method()` records, and
                // several impls can define it. Make it an *alias* node whose
                // callees are those impls, so its effect row comes out as their
                // union rather than whichever impl happened to be parsed last.
                //
                // Conservative by construction: the union can only add effects,
                // never hide one. That is the right direction for a checker
                // whose whole purpose is proving an absence -- a false positive
                // costs an `effect` clause, a false negative costs the
                // guarantee. #64.
                //
                // Skipped when a real function owns the name, so a top-level
                // `def size(...)` is never shadowed by an impl method.
                if !top_level.contains(&method.name.name) {
                    method_impls
                        .entry(method.name.name.clone())
                        .or_default()
                        .insert(mangled);
                }
            }
        }
        for (bare, impls) in method_impls {
            graph.insert(bare, impls);
        }

        // Brought public functions keep a qualified name in the merged AST,
        // while calls in the importing module use the short name. Model that
        // spelling difference as an alias edge so topological inference visits
        // the imported body before its callers. Without the edge, a short-name
        // call could be inferred before the qualified function and appear pure
        // depending on HashMap traversal order.
        let mut imported_aliases: HashMap<String, HashSet<String>> = HashMap::new();
        for func in &ast.functions {
            if ast.private_items.contains(&func.name.name) {
                continue;
            }
            if let Some((_, short)) = func.name.name.rsplit_once("__") {
                if !top_level.contains(short) {
                    imported_aliases
                        .entry(short.to_string())
                        .or_default()
                        .insert(func.name.name.clone());
                }
            }
        }
        for (short, qualified) in imported_aliases {
            graph.entry(short).or_default().extend(qualified);
        }
        graph
    }

    fn collect_callees_block(&self, body: &AstBlock, callees: &mut HashSet<String>) {
        for stmt in &body.stmts {
            self.collect_callees_stmt(stmt, callees);
        }
        if let Some(expr) = &body.tail {
            self.collect_callees_expr(expr, callees);
        }
    }

    fn collect_callees_stmt(&self, stmt: &AstStmt, callees: &mut HashSet<String>) {
        match stmt {
            AstStmt::Let { init, .. } => self.collect_callees_expr(init, callees),
            AstStmt::Expr(e) => self.collect_callees_expr(e, callees),
            AstStmt::While { cond, body, .. } => {
                self.collect_callees_expr(cond, callees);
                self.collect_callees_block(body, callees);
            }
            AstStmt::Loop { body, .. } => self.collect_callees_block(body, callees),
            AstStmt::Break { .. } | AstStmt::Continue { .. } => {}
            AstStmt::ForRange {
                start, end, body, ..
            } => {
                self.collect_callees_expr(start, callees);
                self.collect_callees_expr(end, callees);
                self.collect_callees_block(body, callees);
            }
            AstStmt::ForEach { iter, body, .. } => {
                self.collect_callees_expr(iter, callees);
                self.collect_callees_block(body, callees);
            }
            AstStmt::Assign { value, .. } => self.collect_callees_expr(value, callees),
            AstStmt::LetTuple { init, .. } => self.collect_callees_expr(init, callees),
            AstStmt::Return { value, .. } => {
                if let Some(v) = value {
                    self.collect_callees_expr(v, callees);
                }
            }
            AstStmt::Spawn { body, group, .. } => {
                callees.insert("spawn".to_string());
                if let Some(g) = group {
                    self.collect_callees_expr(g, callees);
                }
                for s in body {
                    self.collect_callees_stmt(s, callees);
                }
            }
            AstStmt::MaskStmt { body, .. } => {
                self.collect_callees_block(body, callees);
            }
            AstStmt::HandleStmt { expr, arms, .. } => {
                self.collect_callees_expr(expr, callees);
                for arm in arms {
                    self.collect_callees_expr(&arm.body, callees);
                }
            }
            AstStmt::ParFor {
                start, end, body, ..
            } => {
                self.collect_callees_expr(start, callees);
                self.collect_callees_expr(end, callees);
                self.collect_callees_block(body, callees);
            }
            AstStmt::Defer { expr, .. } => self.collect_callees_expr(expr, callees),
            AstStmt::Yield { expr, .. } => self.collect_callees_expr(expr, callees),
            AstStmt::Select { arms, default, .. } => {
                for arm in arms {
                    self.collect_callees_expr(&arm.channel, callees);
                    self.collect_callees_block(&arm.body, callees);
                }
                if let Some(d) = default {
                    self.collect_callees_block(d, callees);
                }
            }
        }
    }

    fn collect_callees_expr(&self, expr: &AstExpr, callees: &mut HashSet<String>) {
        match expr {
            AstExpr::Call { callee, args, .. } => {
                callees.insert(callee.name.clone());
                for a in args {
                    self.collect_callees_expr(a, callees);
                }
            }
            AstExpr::MethodCall {
                base, method, args, ..
            } => {
                // Record the method itself. This walked into the receiver and
                // the arguments and then dropped the call on the floor, so
                // `xs.size()` contributed *nothing* to the call graph: a
                // function whose only effectful work happened through method
                // syntax inferred as `pure` and passed `--strict-effects` while
                // allocating. See known-issues #64.
                //
                // The name is unresolved here -- the pass runs on the AST,
                // before types exist -- so it is recorded bare and resolved in
                // `build_call_graph`, which knows every impl that defines it.
                // A bare name also covers extension methods, where `x.f()` is
                // just a call to a module-level `f` whose first parameter is
                // `x`'s type.
                callees.insert(method.clone());
                self.collect_callees_expr(base, callees);
                for a in args {
                    self.collect_callees_expr(a, callees);
                }
            }
            AstExpr::BinOp { lhs, rhs, .. } => {
                self.collect_callees_expr(lhs, callees);
                self.collect_callees_expr(rhs, callees);
            }
            AstExpr::UnaryOp { expr, .. } => self.collect_callees_expr(expr, callees),
            AstExpr::If {
                cond,
                then_block,
                else_block,
                ..
            } => {
                self.collect_callees_expr(cond, callees);
                self.collect_callees_block(then_block, callees);
                if let Some(eb) = else_block {
                    self.collect_callees_block(eb, callees);
                }
            }
            AstExpr::Block(b) => self.collect_callees_block(b, callees),
            AstExpr::Mask { body, .. } => self.collect_callees_block(body, callees),
            AstExpr::Handle { expr, arms, .. } => {
                self.collect_callees_expr(expr, callees);
                for arm in arms {
                    self.collect_callees_expr(&arm.body, callees);
                }
            }
            AstExpr::Lambda { body, .. } => self.collect_callees_expr(body, callees),
            AstExpr::Tuple { elements, .. } => {
                for e in elements {
                    self.collect_callees_expr(e, callees);
                }
            }
            AstExpr::ArrayLit { elems, .. } => {
                for e in elems {
                    self.collect_callees_expr(e, callees);
                }
            }
            AstExpr::FieldAccess { base, .. } => self.collect_callees_expr(base, callees),
            AstExpr::Index { base, indices, .. } => {
                self.collect_callees_expr(base, callees);
                for i in indices {
                    self.collect_callees_expr(i, callees);
                }
            }
            AstExpr::When {
                scrutinee, arms, ..
            } => {
                self.collect_callees_expr(scrutinee, callees);
                for arm in arms {
                    if let Some(g) = &arm.guard {
                        self.collect_callees_expr(g, callees);
                    }
                    self.collect_callees_expr(&arm.body, callees);
                }
            }
            AstExpr::Cast { expr, .. } => self.collect_callees_expr(expr, callees),
            AstExpr::StructLit { fields, spread, .. } => {
                for (_, v) in fields {
                    self.collect_callees_expr(v, callees);
                }
                if let Some(s) = spread {
                    self.collect_callees_expr(s, callees);
                }
            }
            AstExpr::Try { expr, .. } => self.collect_callees_expr(expr, callees),
            AstExpr::Await { expr, .. } => self.collect_callees_expr(expr, callees),
            AstExpr::Ident(_)
            | AstExpr::IntLit { .. }
            | AstExpr::FloatLit { .. }
            | AstExpr::BoolLit { .. }
            | AstExpr::StringLit { .. } => {}
            AstExpr::TupleIndex { base, .. } => self.collect_callees_expr(base, callees),
            AstExpr::NullCoal { expr, default, .. } => {
                self.collect_callees_expr(expr, callees);
                self.collect_callees_expr(default, callees);
            }
            AstExpr::MapLiteral { entries, .. } => {
                for (k, v) in entries {
                    self.collect_callees_expr(k, callees);
                    self.collect_callees_expr(v, callees);
                }
            }
            AstExpr::Ref { expr, .. }
            | AstExpr::RefMut { expr, .. }
            | AstExpr::Deref { expr, .. }
            | AstExpr::Move { expr, .. } => {
                self.collect_callees_expr(expr, callees);
            }
            AstExpr::Unsafe { body, .. } => {
                self.collect_callees_expr(body, callees);
            }
            AstExpr::Splat { expr, .. } => {
                self.collect_callees_expr(expr, callees);
            }
            AstExpr::TryCatch {
                body, catch_body, ..
            } => {
                self.collect_callees_expr(body, callees);
                self.collect_callees_expr(catch_body, callees);
            }
            AstExpr::Raise { args, .. } => {
                for a in args {
                    self.collect_callees_expr(a, callees);
                }
            }
            AstExpr::MacroCall { args, .. } => {
                for a in args {
                    self.collect_callees_expr(a, callees);
                }
            }
        }
    }

    /// Iterative post-order DFS for topological sort. Leaves come first
    /// (we want bottom-up inference).
    fn topological_sort(&self, graph: &HashMap<String, HashSet<String>>) -> Vec<String> {
        let mut visited: HashSet<String> = HashSet::new();
        let mut stack: HashSet<String> = HashSet::new();
        let mut order: Vec<String> = Vec::new();
        for name in graph.keys() {
            Self::dfs_postorder(name, graph, &mut visited, &mut stack, &mut order);
        }
        order
    }

    fn dfs_postorder(
        name: &str,
        graph: &HashMap<String, HashSet<String>>,
        visited: &mut HashSet<String>,
        stack: &mut HashSet<String>,
        order: &mut Vec<String>,
    ) {
        if visited.contains(name) || stack.contains(name) {
            return;
        }
        stack.insert(name.to_string());
        if let Some(callees) = graph.get(name) {
            for c in callees {
                Self::dfs_postorder(c, graph, visited, stack, order);
            }
        }
        stack.remove(name);
        visited.insert(name.to_string());
        order.push(name.to_string());
    }

    fn infer_function(
        &mut self,
        ast: &AstModule,
        name: &str,
        call_graph: &HashMap<String, HashSet<String>>,
        _in_progress: &mut HashSet<String>,
    ) {
        let func = self.find_function(ast, name);

        if let Some(func) = func {
            // Bundled standard-library bodies are part of the compiler trust
            // base and are checked by inferred, transitive effect summaries.
            // User and package code still require source-level clauses. This
            // avoids duplicating hundreds of mechanically identical clauses
            // while preserving the actual graph used at every call site.
            let inferred_stdlib_contract = is_inferred_stdlib_contract(&func.name.name);
            // Parse declared effects: support `effect E` for effect vars.
            let mut effect_vars: Vec<String> = Vec::new();
            let mut concrete_effects: Vec<String> = Vec::new();
            for e in &func.effects {
                if e.chars()
                    .all(|c| c.is_ascii_uppercase() || c == '_' || c.is_ascii_digit())
                {
                    effect_vars.push(e.clone());
                } else if e != "pure" {
                    concrete_effects.push(e.clone());
                }
            }
            let declared = EffectRow::from_parts(concrete_effects.clone(), effect_vars.clone());
            // `from_callees` is what the body actually does, tracked apart from
            // what the signature claims. `inferred` still starts from `declared`
            // so an effect performed only on a conditional path still propagates
            // to callers — but seeding *both* from `declared` made the relation
            // `declared ⊇ inferred` true by construction, which is why no
            // subsumption violation could ever be detected.
            let mut from_callees = EffectRow::pure();
            let mut inferred = EffectRow::from_parts(concrete_effects.clone(), effect_vars.clone());
            let callback_params = Self::function_param_rows(func);
            // Imported public functions are called by their short source name
            // but retain a module-qualified name in the merged AST/call graph.
            // Once `find_function` resolves that alias, inspect the canonical
            // body node rather than treating the imported function as empty.
            let callees = call_graph
                .get(name)
                .or_else(|| call_graph.get(&func.name.name));
            if let Some(callees) = callees {
                for callee in callees {
                    if let Some(row) = callback_params.get(callee) {
                        from_callees = from_callees.union(row);
                        inferred = inferred.union(row);
                    } else if let Some(row) = self
                        .inferred
                        .get(callee)
                        .or_else(|| self.registry.lookup(callee))
                    {
                        // A function of the program goes before a builtin of
                        // the same name, as at the call sites. Its effect
                        // vars take their value from this context.
                        let row = row.instantiate(&declared);
                        from_callees = from_callees.union(&row);
                        inferred = inferred.union(&row);
                    }
                }
            }

            self.inferred.insert(name.to_string(), inferred.clone());

            // Short-name aliases exist in the call graph only so callers
            // using unqualified names can look up `self.inferred`. Emit
            // per-function diagnostics once against the canonical node.
            // A method's node carries its impl's name.
            let is_canonical = func.name.name == name || self.methods.contains(name);

            // Warn on unused declared effects (concrete only). Compared against
            // `from_callees`, not `inferred` — the latter contains the declared
            // row itself, so this warning could never fire. Strict mode only, to
            // keep default output unchanged.
            if is_canonical
                && self.strict
                && !inferred_stdlib_contract
                && !concrete_effects.is_empty()
            {
                let unused: Vec<String> = concrete_effects
                    .iter()
                    .filter(|e| !from_callees.effects.contains(*e))
                    .cloned()
                    .collect();
                if !unused.is_empty() {
                    self.warnings.push(
                        Diagnostic::warning(format!(
                            "function `{}` declares the {}, which its body does not use",
                            shown(name),
                            effects_text(&unused)
                        ))
                        .with_primary_span(
                            func.name.span.start.0,
                            func.name.span.end.0,
                            None,
                        ),
                    );
                }
            }

            // Strict mode: require explicit clause on effectful functions.
            if is_canonical
                && self.strict
                && !inferred_stdlib_contract
                && func.effects.is_empty()
                && !inferred.is_pure()
            {
                self.report(
                    "E0307",
                    func.name.span,
                    format!(
                        "function `{}` has the {} but no `effect` clause",
                        shown(name),
                        effects_text(&inferred.effects)
                    ),
                    "no `effect` clause",
                    Some(format!(
                        "add `effect {}` after the result type",
                        inferred.display()
                    )),
                );
            }

            // Strict mode: the declared row must *cover* what the body does.
            //
            // Without this, an `effect` clause is documentation rather than a
            // proof: `def f() -> i64 effect throw { list_get(xs, 0) }` allocates
            // while declaring only `throw`, and used to pass silently. A row
            // variable (`effect E`) is row-polymorphic and absorbs anything, so
            // it is exempt.
            if is_canonical
                && self.strict
                && !inferred_stdlib_contract
                && !func.effects.is_empty()
                && declared.vars.is_empty()
            {
                let missing: Vec<String> = from_callees
                    .effects
                    .iter()
                    .filter(|e| !declared.effects.contains(*e))
                    .cloned()
                    .collect();
                if !missing.is_empty() {
                    // E0309, not E0308 — E0308 is the call-site check below,
                    // which asks a different question (does the *caller* cover
                    // the callee). This one asks whether a function's own
                    // clause covers its own body.
                    let full = declared.union(&EffectRow::new(missing.clone()));
                    self.report(
                        "E0309",
                        func.name.span,
                        format!(
                            "function `{}` performs the {}, which its clause `effect {}` does not list",
                            shown(name),
                            effects_text(&missing),
                            declared.display()
                        ),
                        "the clause does not cover the body",
                        Some(format!("write `effect {}`", full.display())),
                    );
                }
            }
        } else {
            // External / builtin.
            if let Some(row) = self.registry.lookup(name) {
                self.inferred.insert(name.to_string(), row.clone());
            } else {
                // No definition of its own, but it may still have callees: an
                // alias node for an unresolved method name lists every impl
                // that defines it. Resolving those here is what carries a
                // method call's effects to the caller; defaulting straight to
                // `pure` is what let #64 through.
                let mut row = EffectRow::pure();
                if let Some(callees) = call_graph.get(name) {
                    for callee in callees {
                        if let Some(r) = self
                            .inferred
                            .get(callee)
                            .or_else(|| self.registry.lookup(callee))
                        {
                            row = row.union(r);
                        }
                    }
                }
                self.inferred.insert(name.to_string(), row);
            }
        }
    }

    /// The name an impl method is known by.
    ///
    /// Built in exactly one place and used everywhere, because the alternative
    /// -- reconstructing it by splitting on `__` -- stops working the moment a
    /// module prefix is present, and a module prefix is itself joined with
    /// `__`. `container__Sized__list__size` split into
    /// ("container", "Sized", "list__size"), matched no impl, and the method's
    /// declared effects were therefore never read: every trait method in a
    /// brought module was treated as `pure`. See known-issues #39.
    fn mangle(impl_def: &AstImplDef, method: &AstFunction) -> String {
        if impl_def.trait_name.is_empty() {
            format!("{}__{}", impl_def.type_name, method.name.name)
        } else {
            format!(
                "{}__{}__{}",
                impl_def.trait_name, impl_def.type_name, method.name.name
            )
        }
    }

    fn find_function<'a>(&self, ast: &'a AstModule, name: &str) -> Option<&'a AstFunction> {
        if let Some(f) = ast.functions.iter().find(|f| f.name.name == name) {
            return Some(f);
        }
        // Public brought functions retain their module prefix in the merged
        // AST while source call sites keep the imported short name. Resolve a
        // unique public suffix here, just as lowering does later; otherwise a
        // higher-order contract in `std.speculation` is invisible to the AST
        // effect checker.
        let suffix = format!("__{}", name);
        let mut brought: Vec<&AstFunction> = ast
            .functions
            .iter()
            .filter(|function| {
                function.name.name.ends_with(&suffix)
                    && !ast.private_items.contains(&function.name.name)
            })
            .collect();
        brought.sort_by(|left, right| {
            right
                .name
                .name
                .len()
                .cmp(&left.name.name.len())
                .then_with(|| left.name.name.cmp(&right.name.name))
        });
        if let Some(function) = brought.first() {
            return Some(*function);
        }
        for impl_def in &ast.impls {
            for method in &impl_def.methods {
                if Self::mangle(impl_def, method) == name {
                    return Some(method);
                }
            }
        }
        None
    }

    fn effect_row(names: &[String]) -> EffectRow {
        let mut vars = Vec::new();
        let mut effects = Vec::new();
        for name in names {
            if name
                .chars()
                .all(|c| c.is_ascii_uppercase() || c == '_' || c.is_ascii_digit())
            {
                vars.push(name.clone());
            } else {
                effects.push(name.clone());
            }
        }
        EffectRow::from_parts(effects, vars)
    }

    // A borrow changes ownership, not the effects a callback can perform.
    fn callback_type(mut ty: &AstType) -> &AstType {
        while let AstType::Ref(inner, _) | AstType::RefMut(inner, _) = ty {
            ty = inner;
        }
        ty
    }

    fn function_param_rows(func: &AstFunction) -> HashMap<String, EffectRow> {
        func.params
            .iter()
            .filter_map(|param| match Self::callback_type(&param.ty) {
                AstType::Fn { effects, .. } => {
                    Some((param.name.name.clone(), Self::effect_row(effects)))
                }
                _ => None,
            })
            .collect()
    }

    fn verify_higher_order_function(
        &mut self,
        ast: &AstModule,
        func: &AstFunction,
        caller_name: &str,
    ) {
        let caller_row = self
            .inferred
            .get(caller_name)
            .cloned()
            .unwrap_or_else(EffectRow::pure);
        let mut callables = Self::function_param_rows(func);
        self.verify_higher_order_block(ast, caller_name, &caller_row, &func.body, &mut callables);
    }

    fn verify_higher_order_block(
        &mut self,
        ast: &AstModule,
        caller: &str,
        caller_row: &EffectRow,
        block: &AstBlock,
        callables: &mut HashMap<String, EffectRow>,
    ) {
        for stmt in &block.stmts {
            self.verify_higher_order_stmt(ast, caller, caller_row, stmt, callables);
        }
        if let Some(tail) = &block.tail {
            self.verify_higher_order_expr(ast, caller, caller_row, tail, callables);
        }
    }

    fn verify_higher_order_stmt(
        &mut self,
        ast: &AstModule,
        caller: &str,
        caller_row: &EffectRow,
        stmt: &AstStmt,
        callables: &mut HashMap<String, EffectRow>,
    ) {
        match stmt {
            AstStmt::Let { name, ty, init, .. } => {
                self.verify_higher_order_expr(ast, caller, caller_row, init, callables);
                let row = ty
                    .as_ref()
                    .and_then(|ty| match Self::callback_type(ty) {
                        AstType::Fn { effects, .. } => Some(Self::effect_row(effects)),
                        _ => None,
                    })
                    .or_else(|| self.callable_expr_row(ast, init, callables));
                if let Some(row) = row {
                    callables.insert(name.name.clone(), row);
                }
            }
            AstStmt::Expr(expr) | AstStmt::Defer { expr, .. } | AstStmt::Yield { expr, .. } => {
                self.verify_higher_order_expr(ast, caller, caller_row, expr, callables)
            }
            AstStmt::While { cond, body, .. } => {
                self.verify_higher_order_expr(ast, caller, caller_row, cond, callables);
                let mut nested = callables.clone();
                self.verify_higher_order_block(ast, caller, caller_row, body, &mut nested);
            }
            AstStmt::Loop { body, .. } => {
                let mut nested = callables.clone();
                self.verify_higher_order_block(ast, caller, caller_row, body, &mut nested);
            }
            AstStmt::ForRange {
                start, end, body, ..
            }
            | AstStmt::ParFor {
                start, end, body, ..
            } => {
                self.verify_higher_order_expr(ast, caller, caller_row, start, callables);
                self.verify_higher_order_expr(ast, caller, caller_row, end, callables);
                let mut nested = callables.clone();
                self.verify_higher_order_block(ast, caller, caller_row, body, &mut nested);
            }
            AstStmt::ForEach { iter, body, .. } => {
                self.verify_higher_order_expr(ast, caller, caller_row, iter, callables);
                let mut nested = callables.clone();
                self.verify_higher_order_block(ast, caller, caller_row, body, &mut nested);
            }
            AstStmt::Assign { target, value, .. } => {
                self.verify_higher_order_expr(ast, caller, caller_row, value, callables);
                if let AstExpr::Ident(ident) = target.as_ref() {
                    if let Some(row) = self.callable_expr_row(ast, value, callables) {
                        callables.insert(ident.name.clone(), row);
                    }
                }
            }
            AstStmt::LetTuple { init, .. } => {
                self.verify_higher_order_expr(ast, caller, caller_row, init, callables)
            }
            AstStmt::Return { value, .. } => {
                if let Some(value) = value {
                    self.verify_higher_order_expr(ast, caller, caller_row, value, callables);
                }
            }
            AstStmt::Spawn { body, group, .. } => {
                if let Some(group) = group {
                    self.verify_higher_order_expr(ast, caller, caller_row, group, callables);
                }
                let mut nested = callables.clone();
                for stmt in body {
                    self.verify_higher_order_stmt(ast, caller, caller_row, stmt, &mut nested);
                }
            }
            AstStmt::MaskStmt { effects, body, .. } => {
                let inner = caller_row.intersect(&EffectRow::new(effects.clone()));
                let mut nested = callables.clone();
                self.verify_higher_order_block(ast, caller, &inner, body, &mut nested);
            }
            AstStmt::HandleStmt { expr, arms, .. } => {
                self.verify_higher_order_expr(ast, caller, caller_row, expr, callables);
                for arm in arms {
                    self.verify_higher_order_expr(ast, caller, caller_row, &arm.body, callables);
                }
            }
            AstStmt::Select { arms, default, .. } => {
                for arm in arms {
                    self.verify_higher_order_expr(ast, caller, caller_row, &arm.channel, callables);
                    let mut nested = callables.clone();
                    self.verify_higher_order_block(ast, caller, caller_row, &arm.body, &mut nested);
                }
                if let Some(default) = default {
                    let mut nested = callables.clone();
                    self.verify_higher_order_block(ast, caller, caller_row, default, &mut nested);
                }
            }
            AstStmt::Break { .. } | AstStmt::Continue { .. } => {}
        }
    }

    fn verify_higher_order_expr(
        &mut self,
        ast: &AstModule,
        caller: &str,
        caller_row: &EffectRow,
        expr: &AstExpr,
        callables: &mut HashMap<String, EffectRow>,
    ) {
        match expr {
            AstExpr::Call { callee, args, .. } => {
                if let Some(row) = callables.get(&callee.name) {
                    let required = row.instantiate(caller_row);
                    self.require_effect_subset(callee, caller, caller_row, &required);
                } else if let Some(target) = self.find_function(ast, &callee.name) {
                    let mut substitutions: HashMap<String, EffectRow> = HashMap::new();
                    for (param, arg) in target.params.iter().zip(args.iter()) {
                        let AstType::Fn { effects, .. } = Self::callback_type(&param.ty) else {
                            continue;
                        };
                        let expected = Self::effect_row(effects);
                        let Some(actual) = self.callable_expr_row(ast, arg, callables) else {
                            self.report(
                                "E0305",
                                arg.span(),
                                format!(
                                    "cannot tell which effects the callback `{}` of `{}` has",
                                    param.name.name,
                                    shown(&callee.name)
                                ),
                                "its effects are unknown here",
                                Some(
                                    "pass a function or a closure by name, or declare the effects \
                                     in its type: `|i64| -> i64 effect io`"
                                        .into(),
                                ),
                            );
                            continue;
                        };
                        if expected.vars.is_empty() && !actual.subset(&expected) {
                            let extra: Vec<String> = actual
                                .effects
                                .iter()
                                .filter(|effect| !expected.effects.contains(*effect))
                                .cloned()
                                .collect();
                            self.report(
                                "E0304",
                                arg.span(),
                                format!(
                                    "the callback `{}` of `{}` may have {}, but this one performs the {}",
                                    param.name.name,
                                    shown(&callee.name),
                                    allowed_text(&expected),
                                    effects_text(&extra)
                                ),
                                "does more than the parameter allows",
                                None,
                            );
                        }
                        for var in &expected.vars {
                            substitutions
                                .entry(var.clone())
                                .and_modify(|row| *row = row.union(&actual))
                                .or_insert_with(|| actual.clone());
                        }
                    }

                    let declared = self
                        .inferred
                        .get(&target.name.name)
                        .cloned()
                        .unwrap_or_else(EffectRow::pure);
                    let mut required = EffectRow::new(declared.effects.clone());
                    for var in &declared.vars {
                        if let Some(bound) = substitutions.get(var) {
                            required = required.union(bound);
                        } else {
                            // Preserve the pre-existing row-polymorphic
                            // behaviour for variables not tied to callbacks.
                            required = required.union(caller_row);
                        }
                    }
                    self.require_effect_subset(callee, caller, caller_row, &required);
                }
                for arg in args {
                    self.verify_higher_order_expr(ast, caller, caller_row, arg, callables);
                }
            }
            AstExpr::MethodCall { base, args, .. } => {
                self.verify_higher_order_expr(ast, caller, caller_row, base, callables);
                for arg in args {
                    self.verify_higher_order_expr(ast, caller, caller_row, arg, callables);
                }
            }
            AstExpr::BinOp { lhs, rhs, .. } => {
                self.verify_higher_order_expr(ast, caller, caller_row, lhs, callables);
                self.verify_higher_order_expr(ast, caller, caller_row, rhs, callables);
            }
            AstExpr::UnaryOp { expr, .. }
            | AstExpr::Try { expr, .. }
            | AstExpr::Await { expr, .. }
            | AstExpr::Cast { expr, .. }
            | AstExpr::Ref { expr, .. }
            | AstExpr::RefMut { expr, .. }
            | AstExpr::Deref { expr, .. }
            | AstExpr::Move { expr, .. }
            | AstExpr::Splat { expr, .. } => {
                self.verify_higher_order_expr(ast, caller, caller_row, expr, callables)
            }
            AstExpr::If {
                cond,
                then_block,
                else_block,
                ..
            } => {
                self.verify_higher_order_expr(ast, caller, caller_row, cond, callables);
                let mut then_env = callables.clone();
                self.verify_higher_order_block(ast, caller, caller_row, then_block, &mut then_env);
                if let Some(else_block) = else_block {
                    let mut else_env = callables.clone();
                    self.verify_higher_order_block(
                        ast,
                        caller,
                        caller_row,
                        else_block,
                        &mut else_env,
                    );
                }
            }
            AstExpr::Block(block) => {
                let mut nested = callables.clone();
                self.verify_higher_order_block(ast, caller, caller_row, block, &mut nested);
            }
            AstExpr::Mask { effects, body, .. } => {
                let inner = caller_row.intersect(&EffectRow::new(effects.clone()));
                let mut nested = callables.clone();
                self.verify_higher_order_block(ast, caller, &inner, body, &mut nested);
            }
            AstExpr::Handle { expr, arms, .. } => {
                self.verify_higher_order_expr(ast, caller, caller_row, expr, callables);
                for arm in arms {
                    self.verify_higher_order_expr(ast, caller, caller_row, &arm.body, callables);
                }
            }
            AstExpr::Lambda { body, .. } | AstExpr::Unsafe { body, .. } => {
                self.verify_higher_order_expr(ast, caller, caller_row, body, callables)
            }
            AstExpr::Tuple { elements, .. } => {
                for element in elements {
                    self.verify_higher_order_expr(ast, caller, caller_row, element, callables);
                }
            }
            AstExpr::ArrayLit { elems, .. } => {
                for element in elems {
                    self.verify_higher_order_expr(ast, caller, caller_row, element, callables);
                }
            }
            AstExpr::FieldAccess { base, .. } | AstExpr::TupleIndex { base, .. } => {
                self.verify_higher_order_expr(ast, caller, caller_row, base, callables)
            }
            AstExpr::Index { base, indices, .. } => {
                self.verify_higher_order_expr(ast, caller, caller_row, base, callables);
                for index in indices {
                    self.verify_higher_order_expr(ast, caller, caller_row, index, callables);
                }
            }
            AstExpr::When {
                scrutinee, arms, ..
            } => {
                self.verify_higher_order_expr(ast, caller, caller_row, scrutinee, callables);
                for arm in arms {
                    if let Some(guard) = &arm.guard {
                        self.verify_higher_order_expr(ast, caller, caller_row, guard, callables);
                    }
                    self.verify_higher_order_expr(ast, caller, caller_row, &arm.body, callables);
                }
            }
            AstExpr::StructLit { fields, spread, .. } => {
                for (_, value) in fields {
                    self.verify_higher_order_expr(ast, caller, caller_row, value, callables);
                }
                if let Some(spread) = spread {
                    self.verify_higher_order_expr(ast, caller, caller_row, spread, callables);
                }
            }
            AstExpr::TryCatch {
                body, catch_body, ..
            } => {
                self.verify_higher_order_expr(ast, caller, caller_row, body, callables);
                self.verify_higher_order_expr(ast, caller, caller_row, catch_body, callables);
            }
            AstExpr::NullCoal { expr, default, .. } => {
                self.verify_higher_order_expr(ast, caller, caller_row, expr, callables);
                self.verify_higher_order_expr(ast, caller, caller_row, default, callables);
            }
            AstExpr::MapLiteral { entries, .. } => {
                for (key, value) in entries {
                    self.verify_higher_order_expr(ast, caller, caller_row, key, callables);
                    self.verify_higher_order_expr(ast, caller, caller_row, value, callables);
                }
            }
            AstExpr::Raise { args, .. } | AstExpr::MacroCall { args, .. } => {
                for arg in args {
                    self.verify_higher_order_expr(ast, caller, caller_row, arg, callables);
                }
            }
            AstExpr::Ident(_)
            | AstExpr::IntLit { .. }
            | AstExpr::FloatLit { .. }
            | AstExpr::BoolLit { .. }
            | AstExpr::StringLit { .. } => {}
        }
    }

    fn callable_expr_row(
        &self,
        ast: &AstModule,
        expr: &AstExpr,
        callables: &HashMap<String, EffectRow>,
    ) -> Option<EffectRow> {
        match expr {
            AstExpr::Ident(ident) => callables
                .get(&ident.name)
                .cloned()
                .or_else(|| self.inferred.get(&ident.name).cloned())
                .or_else(|| self.registry.lookup(&ident.name).cloned()),
            AstExpr::Lambda { body, .. } => {
                let mut names = HashSet::new();
                self.collect_callees_expr(body, &mut names);
                let mut row = EffectRow::pure();
                for name in names {
                    let callee_row = callables
                        .get(&name)
                        .cloned()
                        .or_else(|| self.inferred.get(&name).cloned())
                        .or_else(|| self.registry.lookup(&name).cloned())?;
                    row = row.union(&callee_row);
                }
                Some(row)
            }
            AstExpr::Call { callee, .. } => {
                self.find_function(ast, &callee.name).and_then(|func| {
                    if let AstType::Fn { effects, .. } = Self::callback_type(&func.return_ty) {
                        Some(Self::effect_row(effects))
                    } else {
                        None
                    }
                })
            }
            _ => None,
        }
    }

    fn require_effect_subset(
        &mut self,
        callee: &Ident,
        caller: &str,
        caller_row: &EffectRow,
        required: &EffectRow,
    ) {
        if required.subset(caller_row) {
            return;
        }
        let missing: Vec<String> = required
            .effects
            .iter()
            .filter(|effect| !caller_row.contains(effect))
            .cloned()
            .collect();
        self.report(
            "E0308",
            callee.span,
            format!(
                "`{}` has the {} through its callback, but `{}` may have {}",
                shown(&callee.name),
                effects_text(&missing),
                shown(caller),
                allowed_text(caller_row)
            ),
            "not allowed here",
            None,
        );
    }

    fn verify_call_sites(&mut self, caller_name: &str, body: &AstBlock) {
        let caller_row = self
            .inferred
            .get(caller_name)
            .cloned()
            .unwrap_or_else(EffectRow::pure);
        for stmt in &body.stmts {
            self.verify_stmt(caller_name, &caller_row, stmt);
        }
        if let Some(expr) = &body.tail {
            self.verify_expr(caller_name, &caller_row, expr);
        }
    }

    fn verify_stmt(&mut self, caller: &str, caller_row: &EffectRow, stmt: &AstStmt) {
        match stmt {
            AstStmt::Let { init, .. } => self.verify_expr(caller, caller_row, init),
            AstStmt::Expr(e) => self.verify_expr(caller, caller_row, e),
            AstStmt::While { cond, body, .. } => {
                self.verify_expr(caller, caller_row, cond);
                self.verify_call_sites(caller, body);
            }
            AstStmt::Loop { body, .. } => self.verify_call_sites(caller, body),
            AstStmt::Break { .. } | AstStmt::Continue { .. } => {}
            AstStmt::ForRange {
                start, end, body, ..
            } => {
                self.verify_expr(caller, caller_row, start);
                self.verify_expr(caller, caller_row, end);
                self.verify_call_sites(caller, body);
            }
            AstStmt::ForEach { iter, body, .. } => {
                self.verify_expr(caller, caller_row, iter);
                self.verify_call_sites(caller, body);
            }
            AstStmt::Assign { value, .. } => self.verify_expr(caller, caller_row, value),
            AstStmt::LetTuple { init, .. } => self.verify_expr(caller, caller_row, init),
            AstStmt::Return { value, .. } => {
                if let Some(v) = value {
                    self.verify_expr(caller, caller_row, v);
                }
            }
            AstStmt::Spawn {
                body, group, span, ..
            } => {
                if let Some(spawn_row) = self.registry.lookup("spawn") {
                    let missing: Vec<String> = spawn_row
                        .effects
                        .iter()
                        .filter(|e| !caller_row.contains(e))
                        .cloned()
                        .collect();
                    if !missing.is_empty() {
                        self.report(
                            "E0308",
                            *span,
                            format!(
                                "`spawn` has the {}, but `{}` may have {}",
                                effects_text(&missing),
                                shown(caller),
                                allowed_text(caller_row)
                            ),
                            "not allowed here",
                            None,
                        );
                    }
                }
                if let Some(g) = group {
                    self.verify_expr(caller, caller_row, g);
                }
                for s in body {
                    self.verify_stmt(caller, caller_row, s);
                }
            }
            AstStmt::ParFor {
                start, end, body, ..
            } => {
                self.verify_expr(caller, caller_row, start);
                self.verify_expr(caller, caller_row, end);
                self.verify_call_sites(caller, body);
            }
            AstStmt::MaskStmt { effects, body, .. } => {
                let masked_row = EffectRow::new(effects.clone());
                let inner_row = caller_row.intersect(&masked_row);
                for s in &body.stmts {
                    self.verify_stmt(caller, &inner_row, s);
                }
                if let Some(e) = &body.tail {
                    self.verify_expr(caller, &inner_row, e);
                }
            }
            AstStmt::HandleStmt { expr, arms, .. } => {
                let handled_effects: Vec<String> =
                    arms.iter().map(|a| a.effect_name.clone()).collect();
                let inner_row = caller_row.union(&EffectRow::new(handled_effects));
                self.verify_expr(caller, &inner_row, expr);
                for arm in arms {
                    self.verify_expr(caller, caller_row, &arm.body);
                }
            }
            AstStmt::Defer { expr, .. } => self.verify_expr(caller, caller_row, expr),
            AstStmt::Yield { expr, .. } => self.verify_expr(caller, caller_row, expr),
            AstStmt::Select { arms, default, .. } => {
                for arm in arms {
                    self.verify_expr(caller, caller_row, &arm.channel);
                    for s in &arm.body.stmts {
                        self.verify_stmt(caller, caller_row, s);
                    }
                    if let Some(e) = &arm.body.tail {
                        self.verify_expr(caller, caller_row, e);
                    }
                }
                if let Some(d) = default {
                    for s in &d.stmts {
                        self.verify_stmt(caller, caller_row, s);
                    }
                    if let Some(e) = &d.tail {
                        self.verify_expr(caller, caller_row, e);
                    }
                }
            }
        }
    }

    fn verify_expr(&mut self, caller: &str, caller_row: &EffectRow, expr: &AstExpr) {
        match expr {
            AstExpr::Call { callee, args, .. } => {
                let mut callee_row = self
                    .inferred
                    .get(&callee.name)
                    .cloned()
                    .or_else(|| self.registry.lookup(&callee.name).cloned())
                    .unwrap_or_else(EffectRow::pure);
                // Instantiate effect row variables with caller's row.
                callee_row = callee_row.instantiate(caller_row);
                if !callee_row.subset(caller_row) {
                    let missing: Vec<String> = callee_row
                        .effects
                        .iter()
                        .filter(|e| !caller_row.contains(e))
                        .cloned()
                        .collect();
                    self.report(
                        "E0308",
                        callee.span,
                        format!(
                            "`{}` has the {}, but `{}` may have {}",
                            shown(&callee.name),
                            effects_text(&missing),
                            shown(caller),
                            allowed_text(caller_row)
                        ),
                        "not allowed here",
                        None,
                    );
                }
                for a in args {
                    self.verify_expr(caller, caller_row, a);
                }
            }
            AstExpr::MethodCall { base, args, .. } => {
                self.verify_expr(caller, caller_row, base);
                for a in args {
                    self.verify_expr(caller, caller_row, a);
                }
            }
            AstExpr::BinOp { lhs, rhs, .. } => {
                self.verify_expr(caller, caller_row, lhs);
                self.verify_expr(caller, caller_row, rhs);
            }
            AstExpr::UnaryOp { expr, .. } => self.verify_expr(caller, caller_row, expr),
            AstExpr::If {
                cond,
                then_block,
                else_block,
                ..
            } => {
                self.verify_expr(caller, caller_row, cond);
                self.verify_call_sites(caller, then_block);
                if let Some(eb) = else_block {
                    self.verify_call_sites(caller, eb);
                }
            }
            AstExpr::Block(b) => self.verify_call_sites(caller, b),
            AstExpr::Lambda { body, .. } => self.verify_expr(caller, caller_row, body),
            AstExpr::Tuple { elements, .. } => {
                for e in elements {
                    self.verify_expr(caller, caller_row, e);
                }
            }
            AstExpr::ArrayLit { elems, .. } => {
                for e in elems {
                    self.verify_expr(caller, caller_row, e);
                }
            }
            AstExpr::FieldAccess { base, .. } => self.verify_expr(caller, caller_row, base),
            AstExpr::Index { base, indices, .. } => {
                self.verify_expr(caller, caller_row, base);
                for i in indices {
                    self.verify_expr(caller, caller_row, i);
                }
            }
            AstExpr::When {
                scrutinee, arms, ..
            } => {
                self.verify_expr(caller, caller_row, scrutinee);
                for arm in arms {
                    if let Some(g) = &arm.guard {
                        self.verify_expr(caller, caller_row, g);
                    }
                    self.verify_expr(caller, caller_row, &arm.body);
                }
            }
            AstExpr::Cast { expr, .. } => self.verify_expr(caller, caller_row, expr),
            AstExpr::StructLit { fields, spread, .. } => {
                for (_, v) in fields {
                    self.verify_expr(caller, caller_row, v);
                }
                if let Some(s) = spread {
                    self.verify_expr(caller, caller_row, s);
                }
            }
            AstExpr::Try { expr, .. } => self.verify_expr(caller, caller_row, expr),
            AstExpr::Await { expr, .. } => self.verify_expr(caller, caller_row, expr),
            AstExpr::TupleIndex { base, .. } => self.verify_expr(caller, caller_row, base),
            AstExpr::Ident(_)
            | AstExpr::IntLit { .. }
            | AstExpr::FloatLit { .. }
            | AstExpr::BoolLit { .. }
            | AstExpr::StringLit { .. } => {}
            AstExpr::Mask { effects, body, .. } => {
                let masked_row = EffectRow::new(effects.clone());
                let inner_row = caller_row.intersect(&masked_row);
                for s in &body.stmts {
                    self.verify_stmt(caller, &inner_row, s);
                }
                if let Some(e) = &body.tail {
                    self.verify_expr(caller, &inner_row, e);
                }
            }
            AstExpr::Handle { expr, arms, .. } => {
                let handled_effects: Vec<String> =
                    arms.iter().map(|a| a.effect_name.clone()).collect();
                let inner_row = caller_row.union(&EffectRow::new(handled_effects));
                self.verify_expr(caller, &inner_row, expr);
                for arm in arms {
                    self.verify_expr(caller, caller_row, &arm.body);
                }
            }
            AstExpr::NullCoal { expr, default, .. } => {
                self.verify_expr(caller, caller_row, expr);
                self.verify_expr(caller, caller_row, default);
            }
            AstExpr::MapLiteral { entries, .. } => {
                for (k, v) in entries {
                    self.verify_expr(caller, caller_row, k);
                    self.verify_expr(caller, caller_row, v);
                }
            }
            AstExpr::Ref { expr, .. }
            | AstExpr::RefMut { expr, .. }
            | AstExpr::Deref { expr, .. }
            | AstExpr::Move { expr, .. } => {
                self.verify_expr(caller, caller_row, expr);
            }
            AstExpr::Unsafe { body, .. } => {
                self.verify_expr(caller, caller_row, body);
            }
            AstExpr::Splat { expr, .. } => {
                self.verify_expr(caller, caller_row, expr);
            }
            AstExpr::TryCatch {
                body, catch_body, ..
            } => {
                self.verify_expr(caller, caller_row, body);
                self.verify_expr(caller, caller_row, catch_body);
            }
            AstExpr::Raise { args, .. } => {
                for a in args {
                    self.verify_expr(caller, caller_row, a);
                }
            }
            AstExpr::MacroCall { args, .. } => {
                for a in args {
                    self.verify_expr(caller, caller_row, a);
                }
            }
        }
    }

    /// Verifies that every `impl Trait for Type` method's declared and inferred
    /// effects are subsumed by the trait method's declared `effect` clause.
    fn verify_trait_impl_effects(&mut self, ast: &AstModule) {
        let parse_row = |effects: &[String]| -> EffectRow {
            let mut vars = Vec::new();
            let mut concrete = Vec::new();
            for e in effects {
                if e.chars()
                    .all(|c| c.is_ascii_uppercase() || c == '_' || c.is_ascii_digit())
                {
                    vars.push(e.clone());
                } else if e != "pure" {
                    concrete.push(e.clone());
                }
            }
            EffectRow::from_parts(concrete, vars)
        };

        for impl_def in &ast.impls {
            let trait_name = &impl_def.trait_name;
            if trait_name.is_empty() {
                continue;
            }
            let Some(trait_def) = ast.traits.iter().find(|t| &t.name.name == trait_name) else {
                continue;
            };
            for method in &impl_def.methods {
                let Some(trait_method) = trait_def
                    .methods
                    .iter()
                    .find(|tm| tm.name.name == method.name.name)
                else {
                    continue;
                };
                if trait_method.effects.is_empty() {
                    continue;
                }
                let trait_row = parse_row(&trait_method.effects);
                if !trait_row.vars.is_empty() {
                    continue;
                }

                let mangled = Self::mangle(impl_def, method);
                let mut impl_row = parse_row(&method.effects);
                if let Some(inferred) = self.inferred.get(&mangled) {
                    impl_row = impl_row.union(inferred);
                }

                let missing: Vec<String> = impl_row
                    .effects
                    .iter()
                    .filter(|e| !trait_row.effects.contains(*e))
                    .cloned()
                    .collect();
                if !missing.is_empty() {
                    self.report(
                        "E0304",
                        method.name.span,
                        format!(
                            "`{}` for `{}` performs the {}, but the trait `{}` allows it {}",
                            method.name.name,
                            shown(&impl_def.type_name),
                            effects_text(&missing),
                            shown(trait_name),
                            allowed_text(&trait_row)
                        ),
                        "does more than the trait allows",
                        None,
                    );
                }
            }
        }
    }
}

fn is_inferred_stdlib_contract(name: &str) -> bool {
    ["ais__", "tensor__", "tensorx__", "nn__", "ml__"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has(checker: &EffectChecker, code: &str, words: &[&str]) -> bool {
        checker
            .errors
            .iter()
            .any(|(c, d)| *c == code && words.iter().all(|w| d.message.contains(w)))
    }

    #[test]
    fn trait_impl_effect_bound_allows_subset_and_rejects_exceeding() {
        let ok_src = r#"
trait Logger {
    def log(self: Self) -> i64 effect io
}
record Console { id: i64 }
impl Logger for Console {
    def log(self: Console) -> i64 {
        0
    }
}
"#;
        let ok_ast = crate::parse_recovering(ok_src).unwrap();
        let mut checker = EffectChecker::new(false);
        checker.run(&ok_ast);
        assert!(
            checker.errors.is_empty(),
            "unexpected: {:?}",
            checker.errors
        );

        let bad_src = r#"
trait PureEval {
    def eval(self: Self) -> i64 effect pure
}
record Printer { id: i64 }
impl PureEval for Printer {
    def eval(self: Printer) -> i64 {
        println("side effect");
        1
    }
}
"#;
        let bad_ast = crate::parse_recovering(bad_src).unwrap();
        let mut checker2 = EffectChecker::new(false);
        checker2.run(&bad_ast);
        assert!(
            has(&checker2, "E0304", &["io"]),
            "expected E0304 trait effect violation, got: {:?}",
            checker2.errors
        );
    }

    #[test]
    fn spawn_requires_thread_and_alloc_in_strict_mode() {
        let bad_src = "def bad() -> i64 { spawn { val x = 1; }; 0 }\n";
        let bad_ast = crate::parse_recovering(bad_src).unwrap();
        let mut bad_checker = EffectChecker::new(true);
        bad_checker.run(&bad_ast);
        assert!(
            has(&bad_checker, "E0307", &["thread", "alloc"]),
            "expected E0307 for spawn in strict mode, got: {:?}",
            bad_checker.errors
        );

        let ok_src = "def ok_spawn() -> i64 effect thread, alloc { spawn { val x = 1; }; 0 }\n";
        let ok_ast = crate::parse_recovering(ok_src).unwrap();
        let mut ok_checker = EffectChecker::new(true);
        ok_checker.run(&ok_ast);
        assert!(
            ok_checker.errors.is_empty(),
            "expected clean declared spawn, got diagnostics={:?}",
            ok_checker.errors
        );
    }

    #[test]
    fn a_part_of_a_tuple_has_the_effects_of_the_tuple() {
        let src =
            "def pair() -> (i64, i64) effect io { (1, 2) }\ndef first() -> i64 { pair().0 }\n";
        let ast = crate::parse_recovering(src).unwrap();
        let mut checker = EffectChecker::new(false);
        checker.run(&ast);
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        assert!(checker.inferred["first"].contains("io"));
    }

    #[test]
    fn discard_wildcard_binding_remains_pure() {
        let src = "def discard_ok() -> i64 { val _ = 1; 0 }\n";
        let ast = crate::parse_recovering(src).unwrap();
        let mut checker = EffectChecker::new(true);
        checker.run(&ast);
        assert!(
            checker.errors.is_empty()
                && checker
                    .inferred
                    .get("discard_ok")
                    .is_none_or(|effs| effs.effects.is_empty() && effs.vars.is_empty()),
            "wildcard val _ should remain pure, got diagnostics={:?} inferred={:?}",
            checker.errors,
            checker.inferred.get("discard_ok")
        );
    }
}
