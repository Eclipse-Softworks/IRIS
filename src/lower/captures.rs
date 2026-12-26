//! What a closure, or the arm of a handler, takes along from the function
//! around it.

use std::collections::HashSet;

use super::control::Code;
use super::thir_bridge::thir_expr_uses_name;
use super::{reads_qualified_constant, Lowerer};
use crate::ir::types::IrType;
use crate::ir::value::ValueId;
use crate::pass::lint::expr_uses_name;

impl<'m> Lowerer<'m> {
    /// The variables of this function that the expression `body` uses, other
    /// than the names it brings itself (`own`), and their values here.
    ///
    /// Ordered by name: `scope` is a `HashMap`, whose order differs from run
    /// to run, and a program should always compile to the same code (#17).
    pub(super) fn captures_of(
        &mut self,
        body: Code,
        own: &HashSet<&str>,
    ) -> Vec<(String, ValueId, IrType)> {
        let uses = |name: &str| match body {
            Code::Ast(e) => expr_uses_name(e, name),
            Code::Thir(e) => thir_expr_uses_name(e, name),
            Code::AstBlock(_) | Code::ThirBlock(_) => false,
        };
        let qualified = |name: &str| match body {
            Code::Ast(e) => reads_qualified_constant(e, name),
            _ => false,
        };
        let mut names: Vec<String> = (self.scope.keys())
            .filter(|name| {
                !own.contains(name.as_str())
                    && (uses(name) || self.reads_brought_constant(name, &uses) || qualified(name))
            })
            .cloned()
            .collect();
        names.sort();
        // By value: a closure given the cell of a lent variable changed it
        // for the function around it too, and could not be returned (#260).
        names
            .into_iter()
            .filter_map(|name| {
                let (val, ty) = self.load_scope_var(&name)?;
                Some((name, self.captured_array(val, &ty), ty))
            })
            .collect()
    }
}
