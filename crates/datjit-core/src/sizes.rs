//! Bounds the values that nested lists and maps multiply into.

use std::collections::HashMap;

use crate::error::DatjitError;
use crate::model::{CountSpec, DdlDocument, Decorator, Field, NullStrategy};
use crate::types::{CompoundType, TypeExpr};

/// Expected number of elements that one value may have.
const MAX_EXPECTED_ELEMENTS: f64 = 1_000_000.0;
/// Where the generator stops with an error, however large the value would become.
const MAX_TYPE_DEPTH: usize = 16;
/// Keeps sums and products finite.
const HUGE: f64 = 1e30;

/// Reject fields whose values the lists, maps and reusable types within them make too large.
pub(crate) fn check_value_sizes(doc: &DdlDocument) -> Result<(), DatjitError> {
    let mut sizes = Sizes {
        doc,
        known: HashMap::new(),
    };
    for (owner, entity) in &doc.entities {
        for (name, field) in &entity.fields {
            if is_flat_list(doc, &field.type_expr) {
                continue;
            }
            let size = sizes.field(field, 0);
            if size > MAX_EXPECTED_ELEMENTS {
                let size = if size < 1e12 {
                    format!("about {size:.0}")
                } else {
                    "far too many".into()
                };
                return Err(DatjitError::validation_field(
                    owner,
                    name,
                    format!(
                        "one value would have {size} elements, more than {MAX_EXPECTED_ELEMENTS}; \
                         use fewer nested lists or a smaller @count"
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// A list of single values is as long as its `@count` says, so nothing multiplies.
fn is_flat_list(doc: &DdlDocument, ty: &TypeExpr) -> bool {
    match ty.unwrap_nullable() {
        TypeExpr::Compound(CompoundType::List(item)) => match item.unwrap_nullable() {
            TypeExpr::Compound(_) => false,
            TypeExpr::Named(name) => !doc.types.contains_key(name),
            _ => true,
        },
        _ => false,
    }
}

struct Sizes<'a> {
    doc: &'a DdlDocument,
    /// Sizes of reusable types, by name and depth.
    known: HashMap<(&'a str, usize), f64>,
}

impl<'a> Sizes<'a> {
    fn field(&mut self, field: &'a Field, depth: usize) -> f64 {
        if field.is_derived() || field.is_computed() || field.is_default_chain() {
            return 1.0;
        }
        self.of(&field.type_expr, &field.decorators, depth)
    }

    /// Expected number of elements of a value of `ty`, itself included. `@count` and `@len`
    /// size only the outermost list.
    fn of(&mut self, ty: &'a TypeExpr, decorators: &[Decorator], depth: usize) -> f64 {
        let size = match ty {
            TypeExpr::Named(name) => self.named(name, depth),
            TypeExpr::Compound(compound) => match compound {
                CompoundType::Nullable(inner) => {
                    let size = self.of(inner, decorators, depth);
                    match self.doc.generation.null_strategy {
                        NullStrategy::Never => size,
                        _ => 0.8 * size,
                    }
                }
                CompoundType::List(inner) => {
                    1.0 + list_length(decorators) * self.of(inner, &[], depth)
                }
                CompoundType::Map(key, value) => {
                    1.0 + 2.5 * (self.of(key, &[], depth) + self.of(value, &[], depth))
                }
                CompoundType::Tuple(types) => {
                    let sizes = types.iter().map(|ty| self.of(ty, &[], depth));
                    1.0 + sizes.sum::<f64>()
                }
                CompoundType::Union(types) => {
                    let sizes = types.iter().map(|ty| self.of(ty, decorators, depth));
                    sizes.sum::<f64>() / types.len().max(1) as f64
                }
            },
            _ => 1.0,
        };
        size.min(HUGE)
    }

    fn named(&mut self, name: &'a str, depth: usize) -> f64 {
        let Some(typedef) = self.doc.types.get(name) else {
            return 1.0;
        };
        if depth >= MAX_TYPE_DEPTH {
            return 1.0;
        }
        if let Some(size) = self.known.get(&(name, depth)) {
            return *size;
        }
        let fields = typedef.fields.values();
        let size = 1.0 + fields.map(|f| self.field(f, depth + 1)).sum::<f64>();
        self.known.insert((name, depth), size.min(HUGE));
        size
    }
}

/// The average length of a list: `@count`, else `@len`, else the default of 0 to 4 items.
fn list_length(decorators: &[Decorator]) -> f64 {
    let count = decorators.iter().find_map(|d| match d {
        Decorator::Count(CountSpec::Exact(n)) => Some((*n, *n)),
        Decorator::Count(CountSpec::Range(lo, hi)) => Some((*lo, *hi)),
        _ => None,
    });
    let length = || {
        decorators.iter().find_map(|d| match d {
            Decorator::Len(lo, hi) => Some((*lo, *hi)),
            _ => None,
        })
    };
    let (lo, hi) = count.or_else(length).unwrap_or((0, 4));
    (lo as f64 + hi as f64) / 2.0
}
