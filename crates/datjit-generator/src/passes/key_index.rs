//! Lazy key indexes behind reference traversal in expressions (`order.customer.name`).
//!
//! An index answers exactly what a scan with
//! [`values_equal`](crate::expr_eval::values_equal) would, or declines. It covers integer and
//! decimal keys, which compare by number, and string, UUID and duration keys, which compare by
//! text. Floats and temporal values compare by rules that no hash key reproduces, so a key or
//! a column with one of those is left to the scan.

use std::cell::RefCell;
use std::collections::HashMap;

use indexmap::IndexMap;
use rust_decimal::Decimal;

use datjit_core::value::Value;

use crate::work::Work;

type Row = IndexMap<String, Value>;

#[derive(PartialEq, Eq, Hash)]
enum Key {
    Number(Decimal),
    Text(String),
}

impl Key {
    fn of(value: &Value) -> Option<Self> {
        match value.unwrap_ref() {
            Value::Int(n) => Some(Self::Number(Decimal::from(*n))),
            Value::Decimal(d) => Some(Self::Number(*d)),
            Value::String(s) | Value::Uuid(s) | Value::Duration(s) => Some(Self::Text(s.clone())),
            _ => None,
        }
    }
}

/// Index over one key column of the leading `rows_seen` rows of an entity.
#[derive(Default)]
struct KeyIndex {
    rows_seen: usize,
    first_row: HashMap<Key, usize>,
    /// Whether the column holds a value that may equal a [`Key`] without being one.
    inexact: bool,
}

/// Indexes by entity and join column (empty for the primary key).
#[derive(Default)]
pub struct KeyIndexes(RefCell<HashMap<String, HashMap<String, KeyIndex>>>);

impl KeyIndexes {
    /// Position of the first of `rows` whose `cell` equals `key`, or `None` if only a scan can
    /// tell. Rows added since the last call are indexed first.
    pub fn find<'r>(
        &self,
        entity: &str,
        join_col: Option<&str>,
        rows: &'r [Row],
        cell: impl Fn(&'r Row) -> Option<&'r Value>,
        key: &Value,
        work: Option<&Work>,
    ) -> Option<Option<usize>> {
        let key = Key::of(key)?;
        let join_col = join_col.unwrap_or_default();
        let mut indexes = self.0.borrow_mut();
        if !indexes.contains_key(entity) {
            indexes.insert(entity.to_string(), HashMap::new());
        }
        let columns = indexes.get_mut(entity)?;
        if !columns.contains_key(join_col) {
            columns.insert(join_col.to_string(), KeyIndex::default());
        }
        let index = columns.get_mut(join_col)?;

        if let Some(work) = work {
            work.add(rows.len().saturating_sub(index.rows_seen));
        }
        for (i, row) in rows.iter().enumerate().skip(index.rows_seen) {
            let Some(value) = cell(row) else { continue };
            if let Some(key) = Key::of(value) {
                index.first_row.entry(key).or_insert(i);
            } else if !matches!(value.unwrap_ref(), Value::Null | Value::Bool(_)) {
                index.inexact = true;
            }
        }
        index.rows_seen = rows.len();
        (!index.inexact).then(|| index.first_row.get(&key).copied())
    }

    /// Drop the indexes of `entity`, after rows already indexed may have changed.
    pub fn forget(&mut self, entity: &str) {
        self.0.get_mut().remove(entity);
    }
}
