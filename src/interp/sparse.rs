//! Sparse lists: the numbers of a list that are not zero, with their places.
//! `iris_sparsify` and what follows it in `iris_runtime.c` do the same.

use crate::error::InterpError;
use crate::ir::instr::BinOp;

use super::{eval_binop, IrValue};

/// A sparse list. It reads as its entries, in the order of their places.
#[derive(Clone, Debug, PartialEq)]
pub struct SparseValue {
    entries: Vec<(usize, IrValue)>,
    /// The length of the whole list.
    size: usize,
    /// What stands in the places left out.
    zero: Box<IrValue>,
}

impl std::ops::Deref for SparseValue {
    type Target = [(usize, IrValue)];

    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

fn is_zero(v: &IrValue) -> bool {
    match v {
        IrValue::I64(n) => *n == 0,
        IrValue::I32(n) => *n == 0,
        IrValue::F64(x) => *x == 0.0,
        IrValue::F32(x) => *x == 0.0,
        _ => false,
    }
}

impl SparseValue {
    fn new(size: usize, zero: IrValue, all: impl Iterator<Item = (usize, IrValue)>) -> Self {
        SparseValue {
            entries: all.filter(|(_, v)| !is_zero(v)).collect(),
            size,
            zero: Box::new(zero),
        }
    }

    pub(super) fn of(dense: &[IrValue]) -> Self {
        let zero = match dense.first() {
            Some(IrValue::I32(_)) => IrValue::I32(0),
            Some(IrValue::F64(_)) => IrValue::F64(0.0),
            Some(IrValue::F32(_)) => IrValue::F32(0.0),
            _ => IrValue::I64(0),
        };
        Self::new(dense.len(), zero, dense.iter().cloned().enumerate())
    }

    /// The whole list again.
    pub(super) fn dense(&self) -> Vec<IrValue> {
        let mut all = vec![(*self.zero).clone(); self.size];
        for (at, v) in &self.entries {
            all[*at] = v.clone();
        }
        all
    }

    fn at(&self, place: usize) -> &IrValue {
        let found = self.entries.binary_search_by_key(&place, |(at, _)| *at);
        found.map_or(&*self.zero, |i| &self.entries[i].1)
    }

    /// `self + other` or `self - other`, place by place.
    pub(super) fn merged(&self, op: BinOp, other: &Self) -> Result<Self, InterpError> {
        let mut places: Vec<usize> = self.iter().chain(other.iter()).map(|(at, _)| *at).collect();
        places.sort_unstable();
        places.dedup();
        let sums = places
            .into_iter()
            .map(|at| Ok((at, eval_binop(op, self.at(at), other.at(at), None)?)))
            .collect::<Result<Vec<_>, InterpError>>()?;
        let size = self.size.max(other.size);
        Ok(Self::new(size, (*self.zero).clone(), sums.into_iter()))
    }

    /// Every number times `by`.
    pub(super) fn scaled(&self, by: &IrValue) -> Result<Self, InterpError> {
        let all = self
            .iter()
            .map(|(at, v)| Ok((*at, eval_binop(BinOp::Mul, v, by, None)?)))
            .collect::<Result<Vec<_>, InterpError>>()?;
        Ok(Self::new(self.size, (*self.zero).clone(), all.into_iter()))
    }
}
