//! Which functions make the program's constants.
//!
//! A constant is made at the start of each function that needs it. One made
//! of numbers, text or records costs nothing where it is not used, as the
//! optimizer removes it. A list or a map is filled by code with effects,
//! which stays: every call of every function, those of the library too,
//! built every list constant of the program.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::control::Code;
use super::static_asserts::is_static_assert;
use super::{
    builtin_name_hidden, const_in_prologue, const_prologue_order, resolve_qualifier, LowerError,
    Lowerer,
};
use crate::compiler::free_symbol_uses;
use crate::parser::ast::{AstBlock, AstExpr, AstFunction, AstModule, AstStmt, AstType, Ident};
use crate::parser::lexer::Span;
use crate::pass::lint::{walk_block_exprs, walk_expr_tree};

thread_local! {
    /// The default values of the parameters and fields of the functions,
    /// methods and records with this name, without that of their file. Code
    /// that leaves such a value out makes it itself.
    static DEFAULTS: RefCell<HashMap<String, Rc<Vec<AstExpr>>>> = RefCell::default();
    /// The constants some function has made, or tried to.
    static MADE: RefCell<HashSet<String>> = RefCell::default();
}

/// The name an item has in its own file: `LIMIT` for `shapes__LIMIT`.
fn own_name(full: &str) -> &str {
    full.rsplit_once("__").map_or(full, |(_, own)| own)
}

/// Starts on the program `ast`.
pub(super) fn start(ast: &AstModule) {
    let methods = ast.impls.iter().flat_map(|i| &i.methods);
    let parameters = (ast.functions.iter().chain(methods)).flat_map(|f| {
        f.params
            .iter()
            .map(move |p| (&f.name.name, p.default.as_ref()))
    });
    let fields = (ast.structs.iter()).flat_map(|s| {
        s.fields
            .iter()
            .map(move |f| (&s.name.name, f.default.as_ref()))
    });
    let mut defaults: HashMap<String, Vec<AstExpr>> = HashMap::new();
    if !ast.consts.is_empty() {
        for (item, default) in parameters.chain(fields) {
            if let Some(value) = default {
                let of_item = defaults.entry(own_name(item).to_owned()).or_default();
                of_item.push(value.clone());
            }
        }
    }
    let defaults = defaults.into_iter().map(|(k, v)| (k, Rc::new(v))).collect();
    DEFAULTS.with(|d| *d.borrow_mut() = defaults);
}

/// The functions whose mistakes are reported are lowered from here on.
pub(super) fn forget_made() {
    MADE.with(|m| m.borrow_mut().clear());
}

/// The names that code has, whatever they mean.
#[derive(Default)]
struct Names {
    /// Variables, functions and constants.
    plain: HashSet<String>,
    /// `file.item`.
    of_files: HashSet<(String, String)>,
    /// Methods and records.
    members: HashSet<String>,
}

impl Names {
    /// The names in `code`, but for those in a `static_assert`, which leaves
    /// nothing to run. `own` are the functions of the program.
    fn of(code: Code, own: impl Fn(&str) -> bool) -> Self {
        let mut names = Names::default();
        let mut judged = Span::at(0);
        let mut note = |e: &AstExpr| {
            let at = e.span();
            if judged.start.0 < at.start.0 && at.end.0 <= judged.end.0 {
                return;
            }
            match e {
                AstExpr::Ident(id) => {
                    names.plain.insert(id.name.clone());
                }
                AstExpr::Call { callee, .. } => {
                    if is_static_assert(&callee.name) && !own(&callee.name) {
                        judged = at;
                    }
                    names.plain.insert(callee.name.clone());
                }
                AstExpr::StructLit { name, .. } => {
                    names.members.insert(name.clone());
                }
                AstExpr::FieldAccess { base, field, .. } => names.member(base, field),
                AstExpr::MethodCall { base, method, .. } => {
                    names.member(base, method);
                    names.members.insert(method.clone());
                }
                _ => {}
            }
        };
        match code {
            Code::Ast(e) => walk_expr_tree(e, &mut note),
            Code::AstBlock(b) => walk_block_exprs(b, &mut note),
            // Constants are looked for in what the source says.
            Code::Thir(_) | Code::ThirBlock(_) => {}
        }
        names
    }

    fn member(&mut self, base: &AstExpr, item: &str) {
        if let AstExpr::Ident(file) = base {
            self.of_files.insert((file.name.clone(), item.to_owned()));
        }
    }
}

impl Lowerer<'_> {
    /// Makes the constants that the function `func` needs.
    pub(super) fn lower_constants(&mut self, func: &AstFunction) -> Result<(), LowerError> {
        let name = func.name.name.as_str();
        let needed = self.constants_needed(func);
        if !needed.is_empty() {
            let const_defs = self.const_defs.clone();
            for constant in const_prologue_order(&const_defs) {
                // A built-in's name means that in a brought file's code
                // (#199). And no constant is made that leads back to this
                // function (#145).
                if !needed.contains(&constant)
                    || builtin_name_hidden(name, &constant, &constant)
                    || !const_in_prologue(&constant, name)
                {
                    continue;
                }
                MADE.with(|m| m.borrow_mut().insert(constant.clone()));
                let value = self.lower_expr(&const_defs[&constant])?;
                self.scope.insert(constant, value);
            }
        }
        self.note_constants(name);
        Ok(())
    }

    /// The full names of the constants the body of `func` reads, and of those
    /// that they need. `constant` makes one that is missing here where it is
    /// read, so this decides how often one is made, not what the code means.
    fn constants_needed(&self, func: &AstFunction) -> HashSet<String> {
        let mut needed = HashSet::new();
        if self.const_defs.is_empty() {
            return needed;
        }
        let none = HashSet::new();
        let mut work = Vec::new();
        let mut defaults_seen = HashSet::new();
        // A parameter hides a constant of its name.
        let parameters = func.params.iter().map(|p| p.name.name.as_str()).collect();
        let body = Code::AstBlock(&func.body);
        self.constants_read(body, &parameters, &mut defaults_seen, &mut work);
        while let Some(constant) = work.pop() {
            if let Some(value) = self.const_defs.get(&constant) {
                if needed.insert(constant) {
                    self.constants_read(Code::Ast(value), &none, &mut defaults_seen, &mut work);
                }
            }
        }
        needed
    }

    /// Adds the constants that `code` reads to `found`, where the names
    /// `hidden` are variables.
    fn constants_read(
        &self,
        code: Code,
        hidden: &HashSet<&str>,
        defaults_seen: &mut HashSet<String>,
        found: &mut Vec<String>,
    ) {
        let names = Names::of(code, |name| self.is_function(name));
        // What each constant is written as here: by its full name, or by
        // `LIMIT` for `shapes__LIMIT`.
        let mut written: HashMap<String, &String> = HashMap::new();
        for full in self.const_defs.keys() {
            let shorter = full.match_indices("__").map(|(at, _)| &full[at + 2..]);
            for name in std::iter::once(full.as_str()).chain(shorter) {
                if names.plain.contains(name)
                    && !hidden.contains(name)
                    && self.resolve_unqualified_name(name) == *full
                {
                    written.insert(name.to_owned(), full);
                }
            }
        }
        if !written.is_empty() {
            // Not where a variable of `code` has the name.
            let candidates = written.keys().cloned().collect();
            let read = match code {
                Code::Ast(e) => free_symbol_uses(e, &candidates),
                Code::AstBlock(b) => free_symbol_uses(&AstExpr::Block(b.clone()), &candidates),
                Code::Thir(_) | Code::ThirBlock(_) => HashSet::new(),
            };
            found.extend(read.iter().map(|name| written[name].clone()));
        }
        let qualified = (names.of_files.iter())
            .map(|(file, item)| format!("{}__{item}", resolve_qualifier(file)))
            .filter(|full| self.const_defs.contains_key(full));
        found.extend(qualified);
        for item in names.plain.iter().chain(&names.members) {
            let item = own_name(item);
            let Some(values) = DEFAULTS.with(|d| d.borrow().get(item).cloned()) else {
                continue;
            };
            if defaults_seen.insert(item.to_owned()) {
                for value in values.iter() {
                    self.constants_read(Code::Ast(value), &HashSet::new(), defaults_seen, found);
                }
            }
        }
    }
}

/// A function for each constant of `ast` that no function has made, which
/// does nothing but read it: a mistake in it is an error all the same.
pub(super) fn readers_of_the_rest(ast: &AstModule) -> Vec<(Span, AstFunction)> {
    let nowhere = Span::at(u32::MAX);
    let unread = |name: &String| MADE.with(|m| !m.borrow().contains(name));
    (ast.consts.iter())
        .filter(|c| unread(&c.name.name))
        .map(|c| {
            let read = AstExpr::Ident(Ident {
                name: c.name.name.clone(),
                span: nowhere,
            });
            // Its name begins as the constant's does, so that the code counts
            // as that of the constant's file.
            let name = format!("{}__read", c.name.name);
            let unit = AstType::Named("unit".to_owned(), nowhere);
            let mut reader = AstFunction::giving(name, unit, read.clone());
            reader.body = AstBlock {
                scope_id: 0,
                stmts: vec![AstStmt::Expr(Box::new(read))],
                tail: None,
                span: nowhere,
            };
            (c.span, reader)
        })
        .collect()
}
