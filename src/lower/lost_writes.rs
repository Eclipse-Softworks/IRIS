//! Changes that never reach the caller (known-issues #176).
//!
//! `&mut x` passed where a parameter is taken by value hands the callee its
//! own copy: an assignment to the parameter, there or in a function the
//! callee passes it on to, is lost. The type checker resolves names, scopes
//! and methods, so it records what every body does with its parameters while
//! it checks them; `Writes::lost` judges the calls when all bodies are known.
//!
//! A change through storage the value shares (`list_push(c.items, ..)`,
//! `c.items[0] = ..`) is seen by the caller and is not recorded.

use std::collections::{HashMap, HashSet};

use crate::parser::ast::AstFunction;
use crate::parser::lexer::Span;

/// A function, method or closure, by where it is written: the registries
/// name methods and generic functions in several ways.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) struct Callee {
    name: String,
    at: (u32, u32),
    body: (u32, u32),
}

impl Callee {
    pub(super) fn of(f: &AstFunction) -> Self {
        let bare = f.name.name.rsplit("__").next().unwrap_or(&f.name.name);
        Callee {
            name: bare.to_string(),
            at: (f.name.span.start.0, f.name.span.end.0),
            body: (f.body.span.start.0, f.body.span.end.0),
        }
    }

    pub(super) fn closure(span: Span, module: Option<&str>) -> Self {
        Callee {
            name: format!("|{}|", module.unwrap_or("")),
            at: (span.start.0, span.end.0),
            body: (span.start.0, span.end.0),
        }
    }
}

/// One parameter of a callee, `self` included in the count.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) struct Slot {
    pub(super) callee: Callee,
    pub(super) index: usize,
}

/// How a callee takes a parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Takes {
    Value,
    Ref,
    MutRef,
}

/// How a parameter is passed on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Passed {
    /// To a `&mut` parameter: the callee changes it in place.
    ByRef,
    /// To a parameter taken by value: the callee changes its own copy.
    ByValue,
}

/// A parameter as an error names it.
#[derive(Clone, Debug)]
pub(super) struct Param {
    pub(super) slot: Slot,
    /// The callee, as the program writes it.
    pub(super) shown: String,
    pub(super) name: String,
    /// The parameter's declaration, when it is in the caller's file.
    pub(super) declared: Option<Span>,
}

/// A mutable reference passed where a value is taken.
#[derive(Clone, Debug)]
pub(super) struct Lent {
    /// Every function the call can reach: one, or for a `dyn Trait` method
    /// each implementation.
    pub(super) to: Vec<Param>,
    pub(super) at: Span,
    /// `&mut x` is written at the call. Otherwise `x` is itself a `&mut`,
    /// read here as a value, which is an ordinary use unless the callee does
    /// nothing with its copy but change it.
    pub(super) written: bool,
    /// The functions supplied alongside this argument, specific to this call.
    pub(super) callbacks: std::ops::Range<usize>,
}

#[derive(Clone, Debug)]
pub(super) struct Callback {
    pub(super) slot: Slot,
    pub(super) params: Vec<(Param, Takes)>,
}

/// What the checked bodies do with their parameters.
#[derive(Default)]
pub(super) struct Writes {
    assigned: HashSet<Slot>,
    read: HashSet<Slot>,
    passed: Vec<(Slot, Slot, Passed)>,
    shown: HashMap<Slot, (String, String)>,
    lent: Vec<Lent>,
    /// For `f(c)`, map the slot of `c` to the callback slot and argument index.
    forwarded: HashMap<Slot, Vec<(Slot, usize)>>,
    callbacks: Vec<Callback>,
    /// The callback itself takes a loan, e.g. `f(c)` for `c: &mut C`.
    callback_loans: HashMap<Slot, Vec<(usize, Span, bool)>>,
}

/// A lost change: what the error says and points at.
pub(super) struct Lost {
    pub(super) at: Span,
    pub(super) written: bool,
    pub(super) to: Param,
    /// The function that makes the change and its name for the parameter,
    /// when it is not the one called.
    pub(super) through: Option<(String, String)>,
}

impl Writes {
    pub(super) fn assign(&mut self, slot: &Slot) {
        self.assigned.insert(slot.clone());
    }

    pub(super) fn read(&mut self, slot: &Slot) {
        self.read.insert(slot.clone());
    }

    pub(super) fn pass(&mut self, from: &Slot, to: &Param, takes: Takes) {
        let how = match takes {
            Takes::MutRef => Passed::ByRef,
            Takes::Value => Passed::ByValue,
            // Behind `&T` the callee can only read it.
            Takes::Ref => {
                self.read(from);
                return;
            }
        };
        self.shown
            .entry(to.slot.clone())
            .or_insert_with(|| (to.shown.clone(), to.name.clone()));
        self.passed.push((from.clone(), to.slot.clone(), how));
    }

    pub(super) fn lend(&mut self, lent: Lent) {
        self.lent.push(lent);
    }

    pub(super) fn callbacks(&mut self, callbacks: Vec<Callback>) -> std::ops::Range<usize> {
        let start = self.callbacks.len();
        self.callbacks.extend(callbacks);
        start..self.callbacks.len()
    }

    pub(super) fn lend_to_callback(
        &mut self,
        callback: Slot,
        index: usize,
        at: Span,
        written: bool,
    ) {
        self.callback_loans
            .entry(callback)
            .or_default()
            .push((index, at, written));
    }

    pub(super) fn forward(&mut self, from: Slot, callback: Slot, index: usize) {
        self.forwarded
            .entry(from)
            .or_default()
            .push((callback, index));
    }

    /// Resolve a parameter forwarded to a callback at this particular call.
    /// A global edge from `relay` to `set` would also reject `relay(&mut c, read)`.
    fn callback_change<'a>(
        &self,
        from: &Slot,
        callbacks: &'a [Callback],
        changes: &HashSet<Slot>,
        only: &HashSet<Slot>,
    ) -> Option<&'a Param> {
        self.forwarded.get(from)?.iter().find_map(|(slot, index)| {
            let callback = callbacks.iter().find(|cb| cb.slot == *slot)?;
            let (param, takes) = callback.params.get(*index)?;
            // As with a direct call, a working copy used to compute a result
            // is allowed. A mutable borrow changes the relay's copy in place.
            match takes {
                Takes::Value if only.contains(&param.slot) => Some(param),
                Takes::MutRef if changes.contains(&param.slot) => Some(param),
                _ => None,
            }
        })
    }

    /// The parameters whose value is changed, and among them those that are
    /// changed and never otherwise used.
    fn changed(&self) -> (HashSet<Slot>, HashSet<Slot>) {
        let mut changes = self.assigned.clone();
        let mut only: HashSet<Slot> = HashSet::new();
        let mut out: HashMap<&Slot, Vec<&Slot>> = HashMap::new();
        for (from, to, _) in &self.passed {
            out.entry(from).or_default().push(to);
        }
        loop {
            let before = (changes.len(), only.len());
            for (from, to, how) in &self.passed {
                // A copy passed on counts only when the callee has no use
                // for it but the change; one it also reads is a working copy.
                let reaches = match how {
                    Passed::ByRef => changes.contains(to),
                    Passed::ByValue => only.contains(to),
                };
                if reaches {
                    changes.insert(from.clone());
                }
            }
            for slot in &changes {
                let unused = !self.read.contains(slot)
                    && out
                        .get(slot)
                        .is_none_or(|ts| ts.iter().all(|t| only.contains(*t)));
                if unused {
                    only.insert(slot.clone());
                }
            }
            if (changes.len(), only.len()) == before {
                return (changes, only);
            }
        }
    }

    /// The calls whose callee changes a copy it was lent, in program order.
    pub(super) fn lost(&self) -> Vec<Lost> {
        let (changes, only) = self.changed();
        let mut found = Vec::new();
        for l in &self.lent {
            let judged = if l.written { &changes } else { &only };
            let Some((to, through)) = l.to.iter().find_map(|p| {
                if judged.contains(&p.slot) {
                    return Some((p, self.through(&p.slot, &changes)));
                }
                // An implicit read of a &mut may be intentional. Here we
                // require an explicit loan of the relay's by-value argument.
                if !l.written || l.callbacks.is_empty() {
                    return None;
                }
                let inner = self.callback_change(
                    &p.slot,
                    &self.callbacks[l.callbacks.clone()],
                    &changes,
                    &only,
                )?;
                let cause = self
                    .through(&inner.slot, &changes)
                    .unwrap_or_else(|| (inner.shown.clone(), inner.name.clone()));
                Some((p, Some(cause)))
            }) else {
                continue;
            };
            found.push(Lost {
                at: l.at,
                written: l.written,
                to: to.clone(),
                through,
            });
        }
        // A relay can take a real &mut and then lose the write at the
        // callback invocation. Point to that argument inside the relay.
        for callback in &self.callbacks {
            let Some(loans) = self.callback_loans.get(&callback.slot) else {
                continue;
            };
            for &(index, at, written) in loans {
                let Some((to, Takes::Value)) = callback.params.get(index) else {
                    continue;
                };
                let judged = if written { &changes } else { &only };
                if judged.contains(&to.slot) {
                    found.push(Lost {
                        at,
                        written,
                        to: to.clone(),
                        through: self.through(&to.slot, &changes),
                    });
                }
            }
        }
        found.sort_by_key(|l| (l.at.start.0, l.at.end.0));
        found.dedup_by_key(|l| (l.at.start.0, l.at.end.0, l.to.slot.clone()));
        found
    }

    /// Where the change to `slot` is made, following the calls it is passed
    /// on to; `None` when the callee itself makes it.
    fn through(&self, slot: &Slot, changes: &HashSet<Slot>) -> Option<(String, String)> {
        let mut at = slot;
        let mut seen: HashSet<&Slot> = HashSet::new();
        while !self.assigned.contains(at) && seen.insert(at) {
            at = self
                .passed
                .iter()
                .find(|(from, to, _)| from == at && changes.contains(to) && !seen.contains(to))
                .map(|(_, to, _)| to)?;
        }
        (at != slot).then(|| self.shown.get(at).cloned()).flatten()
    }
}
