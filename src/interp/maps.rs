//! The entries of a `map`.

use std::collections::BTreeMap;
use std::ops::{Deref, DerefMut};

use super::IrValue;
use crate::ir::types::KeyOrder;

/// A map's values by the text of their keys, as the C runtime's `IrisMap`
/// keeps them.
#[derive(Clone, Debug, Default)]
pub struct MapStore {
    entries: BTreeMap<String, IrValue>,
    /// Keys that cannot be read back from their text (records, choices,
    /// tuples, lists).
    keys: BTreeMap<String, IrValue>,
    order: KeyOrder,
}

impl MapStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub(super) fn by(order: KeyOrder) -> Self {
        Self {
            order,
            ..Self::default()
        }
    }

    /// The entries as a program sees them: by number where the keys are
    /// numbers, by text otherwise.
    pub(super) fn in_order(&self) -> Vec<(&String, &IrValue)> {
        let mut entries: Vec<_> = self.entries.iter().collect();
        match self.order {
            KeyOrder::Text => {}
            KeyOrder::Integer => {
                entries.sort_by_key(|(text, _)| text.parse::<i128>().unwrap_or(i128::MAX));
            }
            KeyOrder::Float => {
                // What is not a number comes last.
                let number = |text: &str| text.parse().unwrap_or(f64::NAN);
                entries.sort_by(|(a, _), (b, _)| {
                    let (a, b) = (number(a), number(b));
                    a.partial_cmp(&b)
                        .unwrap_or_else(|| a.is_nan().cmp(&b.is_nan()))
                });
            }
        }
        entries
    }

    /// Keeps `key` itself with the entry at `text`.
    pub(super) fn note_key(&mut self, text: &str, key: IrValue) {
        if self.entries.contains_key(text) && !self.keys.contains_key(text) {
            self.keys.insert(text.to_owned(), key);
        }
    }

    /// The keys `note_key` kept, in the order of the entries.
    pub(super) fn key_values(&self) -> Vec<IrValue> {
        let entries = self.in_order();
        let kept = entries.iter().filter_map(|(text, _)| self.keys.get(*text));
        kept.cloned().collect()
    }

    pub(super) fn remove(&mut self, text: &str) {
        self.entries.remove(text);
        self.keys.remove(text);
    }
}

/// Two maps are equal when their entries are.
impl PartialEq for MapStore {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
    }
}

impl Deref for MapStore {
    type Target = BTreeMap<String, IrValue>;

    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl DerefMut for MapStore {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.entries
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_listed_by_size() {
        let texts = |order, keys: &[&str]| {
            let mut map = MapStore::by(order);
            for key in keys {
                map.insert((*key).to_owned(), IrValue::I64(0));
            }
            let keys = map.in_order().into_iter().map(|(key, _)| key.clone());
            keys.collect::<Vec<_>>()
        };
        let whole = ["10", "-3", "2", "-12", "18446744073709551615"];
        assert_eq!(
            texts(KeyOrder::Integer, &whole),
            ["-12", "-3", "2", "10", "18446744073709551615"]
        );
        assert_eq!(
            texts(KeyOrder::Float, &["NaN", "10.5", "-inf", "9"]),
            ["-inf", "9", "10.5", "NaN"]
        );
        assert_eq!(texts(KeyOrder::Text, &["10", "2"]), ["10", "2"]);
    }
}
