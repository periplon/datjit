//! Limit on the work of one generation run.
//!
//! Work is counted in steps: a value generated, a row or list element visited, a hop along a
//! path, eight characters of text. Items that are only looked at count less. All attempts count, not only the accepted ones. No clock is
//! involved, so a request reaches the limit on every machine or on none. Without a limit
//! nothing is counted.

use std::cell::{Cell, RefCell};

use datjit_core::error::DatjitError;
use datjit_core::value::Value;

/// Items that take the time of one step when they are only looked at.
const GLANCES_PER_STEP: usize = 32;

pub struct Work {
    limit: Option<u64>,
    done: Cell<u64>,
    /// Items looked at that do not make up a step yet.
    glances: Cell<usize>,
    entity: RefCell<String>,
}

impl Work {
    pub fn new(limit: Option<u64>) -> Self {
        Self {
            limit,
            done: Cell::new(0),
            glances: Cell::new(0),
            entity: RefCell::new(String::new()),
        }
    }

    /// Name the entity that the next steps are for.
    pub fn start(&self, entity: &str) {
        if self.limit.is_some() {
            *self.entity.borrow_mut() = entity.to_string();
        }
    }

    /// Count `steps`, before doing them. Returns `false` once there are too many; a caller that
    /// cannot fail then stops early, and the next [`check`](Self::check) reports it.
    pub fn add(&self, steps: usize) -> bool {
        let Some(limit) = self.limit else {
            return true;
        };
        let done = self.done.get().saturating_add(steps as u64);
        self.done.set(done);
        done <= limit
    }

    /// Count `items` that are compared with something and no more, `GLANCES_PER_STEP` to a step.
    pub fn glance(&self, items: usize) -> bool {
        if self.limit.is_none() {
            return true;
        }
        let glances = self.glances.get().saturating_add(items);
        self.glances.set(glances % GLANCES_PER_STEP);
        self.add(glances / GLANCES_PER_STEP)
    }

    /// Count the steps of copying `value`.
    pub fn add_copy(&self, value: &Value) -> bool {
        self.limit.is_none() || self.add(size(value))
    }

    /// Count `steps` like [`add`](Self::add), and fail if there are too many.
    pub fn spend(&self, steps: usize) -> Result<(), DatjitError> {
        if self.add(steps) {
            Ok(())
        } else {
            self.check()
        }
    }

    /// Fail if more steps were counted than allowed.
    pub fn check(&self) -> Result<(), DatjitError> {
        match self.limit {
            Some(limit) if self.done.get() > limit => Err(DatjitError::Generation(format!(
                "work limit of {limit} steps exceeded while generating {}; ask for fewer rows or \
                 smaller lists, or relax the rules that reject rows",
                self.entity.borrow()
            ))),
            _ => Ok(()),
        }
    }
}

/// Steps for `chars` bytes of text.
pub fn text_steps(bytes: usize) -> usize {
    bytes / 8
}

fn size(value: &Value) -> usize {
    match value {
        Value::Ref(_, inner) => size(inner),
        Value::List(items) | Value::Tuple(items) => items.iter().map(size).sum::<usize>() + 1,
        Value::Map(pairs) => pairs.iter().map(|(_, v)| size(v)).sum::<usize>() + 1,
        Value::String(s) => 1 + text_steps(s.len()),
        Value::Bytes(bytes) => 1 + text_steps(bytes.len()),
        _ => 1,
    }
}
