//! A fixed-size array given to a builtin that reads a list: it takes a list
//! of the array's elements, as a parameter `xs: list<T>` of the program's own
//! function does. A builtin that changes its list still refuses an array: it
//! would change only that list.

use super::thir_bridge::{synth_marker_at, SynthMarker};
use super::Lowerer;
use crate::ir::types::IrType;
use crate::ir::value::ValueId;
use crate::parser::ast::{AstExpr, Ident};

/// `array_to_list` where the program may have a function of that name.
pub(super) const LIST_OF: &str = "__list_of";
/// The same for an array of arrays, whose elements become lists too.
pub(super) const LISTS_OF: &str = "__lists_of";

/// Whether argument `i` of the builtin `name` is a list that it only reads.
pub(super) fn reads_list(name: &str, i: usize) -> bool {
    match name {
        "list_len" | "list_get" | "list_contains" | "list_slice" | "list_map" | "list_filter"
        | "list_any" | "list_all" | "list_reduce" | "list_sorted" | "list_unique"
        | "list_reverse" | "list_take" | "list_drop" | "list_min" | "list_max" | "list_sum"
        | "list_flatten" | "list_enumerate" | "list_index_of" | "list_count" | "join"
        | "par_map" | "sparsify" => i == 0,
        "list_concat" | "list_zip" => i < 2,
        _ => false,
    }
}

/// The methods of a list that only read it, `len` aside, which arrays have.
pub(super) fn is_reading_method(method: &str) -> bool {
    matches!(method, "map" | "filter" | "fold" | "any" | "all" | "get")
}

impl Lowerer<'_> {
    /// The arguments of the builtin `name`, those that are arrays where it
    /// reads a list made one; `None` where there is none.
    pub(super) fn arrays_as_lists(&self, name: &str, args: &[AstExpr]) -> Option<Vec<AstExpr>> {
        let is_array = |i: usize, arg: &AstExpr| {
            if !reads_list(name, i) {
                return false;
            }
            let ty = match synth_marker_at(arg.span()) {
                Some(SynthMarker::Expr(of)) => self.known_type(&of),
                _ => self.known_type(arg),
            };
            let held = match &ty {
                Some(IrType::MutRef(held)) => Some(held.as_ref()),
                other => other.as_ref(),
            };
            matches!(held, Some(IrType::Array { .. }))
        };
        let found: Vec<bool> = args
            .iter()
            .enumerate()
            .map(|(i, a)| is_array(i, a))
            .collect();
        if !found.contains(&true) {
            return None;
        }
        let made = |(arg, is_array): (&AstExpr, bool)| {
            if !is_array {
                return arg.clone();
            }
            let span = arg.span();
            let callee = match name {
                "list_flatten" => LISTS_OF,
                _ => LIST_OF,
            };
            AstExpr::Call {
                callee: Ident {
                    name: callee.to_owned(),
                    span,
                },
                args: vec![arg.clone()],
                named_args: Vec::new(),
                span,
            }
        };
        Some(args.iter().zip(found).map(made).collect())
    }

    /// The receiver of `method`, a list of its elements where it is an array
    /// that the method of a list reads.
    pub(super) fn list_to_read(
        &mut self,
        value: ValueId,
        ty: IrType,
        method: &str,
    ) -> (ValueId, IrType) {
        match &ty {
            IrType::Array { elem, len } if is_reading_method(method) => {
                self.array_into_list(value, elem, *len, elem)
            }
            _ => (value, ty),
        }
    }
}

/// `list<list<T>>` for the elements of `[[T; M]; N]`.
pub(super) fn elements_as_lists(elem: &IrType) -> IrType {
    match elem {
        IrType::Array { elem, .. } => IrType::List(elem.clone()),
        other => other.clone(),
    }
}
