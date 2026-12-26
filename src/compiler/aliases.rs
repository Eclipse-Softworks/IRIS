//! `type Row = (i64, str)`: writes the type in place of its alias.
//!
//! An alias is another name for a type and nothing more. Lowering resolved it
//! in some places and not in others: `list<Row>`, an alias of an alias, of a
//! choice or of `Pair<i64>`, and one in a choice's payload were types of
//! their own, that no value had. Here each is replaced before anything looks
//! at a type. `type Pair[T] = (T, T)` takes types: `Pair<i64>` is `(i64, i64)`.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::{file_and_item, rewrite_type, rewrite_uses, Names};
use crate::diagnostics::Diagnostic;
use crate::error::LowerError;
use crate::meta::ast_type_name;
use crate::parser::ast::{AstImplDef, AstModule, AstType, AstTypeAlias};
use crate::parser::lexer::Span;

/// `type Name[params] = ty`.
#[derive(Clone)]
struct Alias {
    params: Vec<String>,
    ty: AstType,
}

/// The type each alias stands for, and the first mistake in using one.
#[derive(Clone, Default)]
pub(super) struct Aliases {
    types: Rc<HashMap<String, Alias>>,
    misused: Rc<std::cell::RefCell<Option<(u32, LowerError)>>>,
}

impl Aliases {
    pub(super) fn has(&self, name: &str) -> bool {
        self.types.contains_key(name)
    }

    pub(super) fn hide(&mut self, name: &str) {
        if self.has(name) {
            Rc::make_mut(&mut self.types).remove(name);
        }
    }

    /// The type to write for `name<args>` at `at`, where `name` is an alias.
    pub(super) fn written(&self, name: &str, args: &[AstType], at: Span) -> Option<AstType> {
        let alias = self.types.get(name)?;
        let mut ty = alias.ty.clone();
        ty.set_span(at);
        if alias.params.len() != args.len() {
            self.misuse(at, wrong_types(name, alias, args.len(), at));
        } else if !args.is_empty() {
            let given = alias.params.iter().cloned().zip(args.iter().cloned());
            rewrite_type(&mut ty, &names_for(given.collect()));
        }
        Some(ty)
    }

    /// `name { .. }` at `at`: a record is made by its own name.
    pub(super) fn made(&self, name: &str, at: Span) {
        if let Some(alias) = self.types.get(name) {
            self.misuse(at, not_a_record(name, &alias.ty, at));
        }
    }

    fn misuse(&self, at: Span, error: LowerError) {
        let mut first = self.misused.borrow_mut();
        if first
            .as_ref()
            .is_none_or(|(before, _)| at.start.0 < *before)
        {
            *first = Some((at.start.0, error));
        }
    }

    /// `impl Show for Row`: the target as the parser gives it for the type.
    pub(super) fn target(&self, i: &mut AstImplDef) {
        let args = match i.target_ty.take() {
            Some(AstType::Generic { args, .. }) if self.has(&i.type_name) => args,
            ty => {
                i.target_ty = ty;
                Vec::new()
            }
        };
        if i.target_ty.is_some() {
            return;
        }
        let Some(ty) = self.written(&i.type_name, &args, i.span) else {
            return;
        };
        match &ty {
            AstType::Named(name, _) => i.type_name.clone_from(name),
            AstType::Generic { name, .. } => {
                i.type_name.clone_from(name);
                i.target_ty = Some(ty);
            }
            AstType::Scalar(..) => i.type_name = ast_type_name(&ty),
            AstType::List(..) | AstType::Option(..) | AstType::Map(..) => {
                let name = ast_type_name(&ty);
                i.type_name = name.split('<').next().unwrap_or(&name).to_owned();
                i.target_ty = Some(ty);
            }
            _ => {}
        }
    }
}

/// Writes the type in place of every alias of `ast`.
pub(crate) fn expand(ast: &mut AstModule) -> Result<(), LowerError> {
    if ast.type_aliases.is_empty() {
        return Ok(());
    }
    let seen = by_every_name(ast);
    let types = resolved(ast, &seen)?;
    // `Row { .. }`, `Row.First` and a pattern name the record or choice.
    let named = |(name, alias): (&String, &Alias)| match &alias.ty {
        AstType::Named(of, _) if of != "str" && alias.params.is_empty() => {
            Some((name.clone(), of.clone()))
        }
        _ => None,
    };
    let names = Names {
        full: types.iter().filter_map(named).collect(),
        aliases: Aliases {
            types: Rc::new(types),
            ..Aliases::default()
        },
        ..Names::default()
    };
    rewrite_uses(ast, &names);
    match names.aliases.misused.take() {
        Some((_, error)) => Err(error),
        None => Ok(()),
    }
}

/// The aliases by the names they can be written by: `shapes__Row`, and `Row`
/// where the program means that one. A type of the program's own comes first,
/// then the files in the order it brings them.
fn by_every_name(ast: &AstModule) -> HashMap<String, String> {
    let aliases = ast.type_aliases.iter().map(|a| a.name.as_str());
    let aliases: HashSet<&str> = aliases.collect();
    let types = (ast.structs.iter().map(|s| s.name.name.as_str()))
        .chain(ast.enums.iter().map(|e| e.name.name.as_str()))
        .chain(aliases.iter().copied());
    let types: std::collections::BTreeSet<&str> = types.collect();
    let kept: HashSet<&str> = ast.private_items.iter().map(String::as_str).collect();
    let brings = crate::lower::bring_prefixes(&ast.brings);

    let mut seen: HashMap<String, String> = HashMap::new();
    for full in &aliases {
        seen.insert((*full).to_owned(), (*full).to_owned());
        let bare = file_and_item(full).1;
        if types.contains(bare) || seen.contains_key(bare) {
            continue;
        }
        let of_a_file = |file: &String| {
            let name = format!("{file}__{bare}");
            types
                .get(name.as_str())
                .copied()
                .filter(|n| !kept.contains(n))
        };
        let same = |n: &&str| file_and_item(n).1 == bare && !kept.contains(n);
        let meant = brings
            .iter()
            .find_map(of_a_file)
            .or_else(|| types.iter().copied().find(|n| same(n)));
        if let Some(meant) = meant.filter(|n| aliases.contains(n)) {
            seen.insert(bare.to_owned(), meant.to_owned());
        }
    }
    seen
}

/// The type each name of `seen` stands for, with no alias left in it.
fn resolved(
    ast: &AstModule,
    seen: &HashMap<String, String>,
) -> Result<HashMap<String, Alias>, LowerError> {
    let mut done: HashMap<String, Alias> = HashMap::new();
    let mut left: Vec<&AstTypeAlias> = ast.type_aliases.iter().collect();
    while !left.is_empty() {
        let waiting: HashSet<&str> = left.iter().map(|a| a.name.as_str()).collect();
        let needs = |a: &AstTypeAlias| {
            let mut found = crate::lower::type_names(&a.ty);
            found.retain(|n| {
                !a.params.contains(n)
                    && seen
                        .get(n)
                        .is_some_and(|full| waiting.contains(full.as_str()))
            });
            found.into_iter().next()
        };
        let (ready, rest): (Vec<_>, Vec<_>) = left.iter().partition(|a| needs(a).is_none());
        if ready.is_empty() {
            return Err(circular(&rest, seen, needs));
        }
        let names = with_types(&done, seen);
        for alias in ready {
            let mut names = names.clone();
            alias.params.iter().for_each(|p| names.aliases.hide(p));
            let mut ty = alias.ty.clone();
            rewrite_type(&mut ty, &names);
            if let Some((_, error)) = names.aliases.misused.take() {
                return Err(error);
            }
            let params = alias.params.clone();
            done.insert(alias.name.clone(), Alias { params, ty });
        }
        left = rest;
    }
    Ok(with_types(&done, seen).aliases.types.as_ref().clone())
}

fn with_types(done: &HashMap<String, Alias>, seen: &HashMap<String, String>) -> Names {
    let types = seen
        .iter()
        .filter_map(|(name, full)| Some((name.clone(), done.get(full)?.clone())));
    with_aliases(types.collect())
}

/// Names under which each parameter of an alias is the type it is given.
fn names_for(given: Vec<(String, AstType)>) -> Names {
    let params = Vec::new();
    let given = given.into_iter().map(|(param, ty)| {
        let params = params.clone();
        (param, Alias { params, ty })
    });
    with_aliases(given.collect())
}

fn with_aliases(types: HashMap<String, Alias>) -> Names {
    Names {
        aliases: Aliases {
            types: Rc::new(types),
            ..Aliases::default()
        },
        ..Names::default()
    }
}

/// `type A = list<B>` with `type B = A`.
fn circular(
    left: &[&AstTypeAlias],
    seen: &HashMap<String, String>,
    needs: impl Fn(&AstTypeAlias) -> Option<String>,
) -> LowerError {
    // Each needs another one, so following them comes back to one passed.
    let mut chain: Vec<usize> = Vec::new();
    let mut at = 0;
    while !chain.contains(&at) {
        chain.push(at);
        let next = needs(left[at]).and_then(|n| seen.get(&n).cloned());
        let next = next.and_then(|full| left.iter().position(|a| a.name == full));
        at = next.unwrap_or(at);
    }
    let round: Vec<usize> = chain.into_iter().skip_while(|i| *i != at).collect();
    let bare = |i: &usize| format!("`{}`", file_and_item(&left[*i].name).1);
    let uses: Vec<String> = round.iter().skip(1).chain([&at]).map(bare).collect();
    LowerError::Unsupported {
        detail: format!(
            "type alias {} is circular: it uses {}",
            bare(&at),
            uses.join(", which uses ")
        ),
        span: left[at].span,
    }
}

/// `ty` as the program writes it.
fn shown(ty: &AstType) -> String {
    let of = ast_type_name(ty);
    let words = of.split_inclusive(|c: char| !c.is_alphanumeric() && c != '_');
    words.map(|word| file_and_item(word).1).collect()
}

/// `Pair` or `Pair<i64, str>` where `Pair` takes one type.
fn wrong_types(name: &str, alias: &Alias, given: usize, at: Span) -> LowerError {
    let name = file_and_item(name).1;
    let count = |n: usize| match n {
        0 => "no types".to_owned(),
        1 => "1 type".to_owned(),
        n => format!("{n} types"),
    };
    let takes = count(alias.params.len());
    let given = count(given);
    let params = alias.params.join(", ");
    let written = match alias.params.is_empty() {
        true => name.to_owned(),
        false => format!("{name}<{params}>"),
    };
    let diag = Diagnostic::error(format!("`{name}` takes {takes}, but is given {given}"))
        .with_code("E0109")
        .with_primary_span(at.start.0, at.end.0, None)
        .with_note(format!("`{written}` is an alias of `{}`", shown(&alias.ty)));
    LowerError::rich("E0109", diag)
}

fn not_a_record(name: &str, ty: &AstType, at: Span) -> LowerError {
    let shown = shown(ty);
    let mut diag = Diagnostic::error(format!("`{name}` is not a record's own name"))
        .with_code("E0100")
        .with_primary_span(at.start.0, at.end.0, None)
        .with_note(format!("it is an alias of `{shown}`"));
    if let AstType::Generic { name, .. } = ty {
        diag = diag.with_help(format!("write `{} {{ .. }}`", file_and_item(name).1));
    }
    LowerError::rich("E0100", diag)
}
