//! Memoized aggregates over the rows of an entity (`sum(user.orders.total)`).
//!
//! Many rows usually read the same aggregate, that of their common parent. A result is kept per
//! expression and row that its path passes through last, until one of the columns on the path
//! changes.

use std::cell::RefCell;
use std::collections::HashMap;

use datjit_core::value::Value;

/// What to compute from the values at the end of a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aggregate {
    Count,
    Sum,
    Avg,
    Min,
    Max,
    AllEqual,
    /// How many of the values are numbers.
    Numbers,
}

/// Where a path starts whose values are aggregated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start<'a> {
    /// At one row of an entity, by position.
    Row(&'a str, usize),
    /// At all of the given number of rows of an entity.
    Entity(&'a str, usize),
}

struct Results {
    aggregate: Aggregate,
    entity: String,
    is_entity: bool,
    path: Vec<String>,
    by_row: HashMap<usize, Value>,
}

/// Results by expression. There are few of those, so a list serves.
#[derive(Default)]
pub struct Aggregates(RefCell<Vec<Results>>);

impl Aggregates {
    pub fn get(&self, aggregate: Aggregate, start: Start<'_>, path: &[String]) -> Option<Value> {
        let results = self.0.borrow();
        let (entity, is_entity, idx) = start.parts();
        let found = results
            .iter()
            .find(|r| r.is(aggregate, entity, is_entity, path))?;
        found.by_row.get(&idx).cloned()
    }

    pub fn put(&self, aggregate: Aggregate, start: Start<'_>, path: &[String], value: Value) {
        let mut results = self.0.borrow_mut();
        let (entity, is_entity, idx) = start.parts();
        let known = results
            .iter_mut()
            .find(|r| r.is(aggregate, entity, is_entity, path));
        if let Some(known) = known {
            known.by_row.insert(idx, value);
        } else {
            results.push(Results {
                aggregate,
                entity: entity.to_string(),
                is_entity,
                path: path.to_vec(),
                by_row: HashMap::from([(idx, value)]),
            });
        }
    }

    /// Drop the results that depend on a column named `field`, after a value in it changed.
    pub fn forget(&mut self, field: &str) {
        self.0
            .get_mut()
            .retain(|r| !r.path.iter().any(|name| name == field));
    }

    pub fn clear(&mut self) {
        self.0.get_mut().clear();
    }
}

impl<'a> Start<'a> {
    fn parts(self) -> (&'a str, bool, usize) {
        match self {
            Self::Row(entity, idx) => (entity, false, idx),
            Self::Entity(entity, rows) => (entity, true, rows),
        }
    }
}

impl Results {
    fn is(&self, aggregate: Aggregate, entity: &str, is_entity: bool, path: &[String]) -> bool {
        self.aggregate == aggregate
            && self.is_entity == is_entity
            && self.entity == entity
            && self.path == path
    }
}
