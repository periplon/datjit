//! Per-entity evaluation order for fields whose value is read from sibling fields.
//!
//! The order itself is [`datjit_core::plan::field_order`], which also validates it. What this
//! adds is the fields to resolve twice: a mutually bounded pair such as `lo @max(hi)` /
//! `hi @min(lo)` is legal, but one of the two is resolved before the sibling it reads.

use std::collections::HashSet;

use datjit_core::error::DatjitError;
use datjit_core::expr::collect_field_paths;
use datjit_core::model::decorator::{BoundTarget, Decorator, Expression, FieldPath};
use datjit_core::model::entity::{Entity, Field};
use datjit_core::plan::field_order;

/// Order in which the fields of one entity are resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvaluationOrder {
    /// Field indices into `entity.fields`, dependencies first, declaration order on ties.
    pub fields: Vec<usize>,
    /// Field indices that sit on (or behind) a reference cycle, e.g. a mutually bounded
    /// `lo @max(hi)` / `hi @min(lo)` pair, in the order in which `fields` lists them.
    pub cyclic: Vec<usize>,
}

impl EvaluationOrder {
    /// The same order without the fields that `is_excluded`.
    pub fn without(mut self, is_excluded: impl Fn(usize) -> bool) -> Self {
        self.fields.retain(|&idx| !is_excluded(idx));
        self.cyclic.retain(|&idx| !is_excluded(idx));
        self
    }
}

/// Compute the [`EvaluationOrder`] of `entity`: [`field_order`], plus the fields that it could
/// not put after everything they read.
pub fn evaluation_order(entity: &Entity) -> Result<EvaluationOrder, DatjitError> {
    let fields = field_order(&entity.name, &entity.fields)?;
    let mut settled: HashSet<usize> = HashSet::with_capacity(fields.len());
    let mut cyclic = Vec::new();
    for &idx in &fields {
        let reads_settled = entity.fields.get_index(idx).is_none_or(|(_, field)| {
            sibling_reads(entity, field)
                .into_iter()
                .filter_map(|name| entity.fields.get_index_of(name))
                .all(|read| read == idx || settled.contains(&read))
        });
        if reads_settled {
            settled.insert(idx);
        } else {
            cyclic.push(idx);
        }
    }
    Ok(EvaluationOrder { fields, cyclic })
}

/// Names of the siblings that `field` reads when it is resolved.
pub fn sibling_reads<'a>(entity: &'a Entity, field: &'a Field) -> Vec<&'a str> {
    let mut out: Vec<&'a str> = field.discriminator_for.as_deref().into_iter().collect();
    for dec in &field.decorators {
        match dec {
            Decorator::Lookup { ref_field, .. } => out.push(ref_field),
            Decorator::Map { source_field, .. } => out.push(source_field),
            Decorator::Correlated(source, _) => out.push(source),
            Decorator::From(sources) => out.extend(sources.iter().map(String::as_str)),
            Decorator::After { target, .. }
            | Decorator::Before { target, .. }
            | Decorator::Within(_, target) => push_path(entity, target, &mut out),
            Decorator::Min {
                value: BoundTarget::Field(name),
                ..
            }
            | Decorator::Max {
                value: BoundTarget::Field(name),
                ..
            } => out.push(name),
            Decorator::Derived(expr) => push_expr(entity, expr, &mut out),
            Decorator::DefaultChain {
                sources,
                when,
                fallback,
            } => {
                for path in sources {
                    push_path(entity, path, &mut out);
                }
                for expr in when.iter().chain(fallback) {
                    push_expr(entity, expr, &mut out);
                }
            }
            Decorator::Compute(branches) => {
                for branch in branches {
                    for expr in branch.when.iter().chain([&branch.value]) {
                        push_expr(entity, expr, &mut out);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn push_expr<'a>(entity: &'a Entity, expr: &Expression, out: &mut Vec<&'a str>) {
    for path in collect_field_paths(expr) {
        push_path(entity, &path, out);
    }
}

fn push_path<'a>(entity: &'a Entity, path: &FieldPath, out: &mut Vec<&'a str>) {
    if let Some((name, _)) =
        sibling_name(&entity.name, path).and_then(|s| entity.fields.get_key_value(s))
    {
        out.push(name);
    }
}

/// The sibling field a path starts at: `total`, `Order.total` and `Order.customer.age`
/// start at `total`, `total` and `customer` for entity `Order`.
pub fn sibling_name<'p>(entity_name: &str, path: &'p FieldPath) -> Option<&'p str> {
    match path.segments.as_slice() {
        [first, second, ..] if first == entity_name => Some(second),
        [first, ..] => Some(first),
        [] => None,
    }
}

#[cfg(test)]
mod tests {
    use datjit_core::expr::parse_expr;
    use datjit_core::types::{PrimitiveType, TypeExpr};

    use super::*;

    fn entity(fields: Vec<(&str, Vec<Decorator>)>) -> Entity {
        let mut entity = Entity::new("E");
        for (name, decorators) in fields {
            entity.fields.insert(
                name.into(),
                Field::new(name, TypeExpr::Primitive(PrimitiveType::Int(None)))
                    .with_decorators(decorators),
            );
        }
        entity
    }

    fn max(field: &str) -> Decorator {
        Decorator::Max {
            value: BoundTarget::Field(field.into()),
            exclusive: false,
        }
    }

    #[test]
    fn test_reads_come_first_and_ties_keep_declaration_order() {
        let e = entity(vec![
            (
                "c",
                vec![Decorator::Derived(parse_expr("E.b + 1").unwrap())],
            ),
            ("x", vec![]),
            ("b", vec![Decorator::Derived(parse_expr("a + 1").unwrap())]),
            ("a", vec![]),
        ]);
        let order = evaluation_order(&e).unwrap();
        assert_eq!(order.fields, vec![1, 3, 2, 0]);
        assert!(order.cyclic.is_empty());
    }

    #[test]
    fn test_cycle_is_broken_at_its_first_member() {
        let e = entity(vec![
            (
                "sum",
                vec![Decorator::Derived(parse_expr("lo + hi").unwrap())],
            ),
            ("lo", vec![max("hi")]),
            ("hi", vec![max("lo")]),
            ("own", vec![max("own")]),
        ]);
        let order = evaluation_order(&e).unwrap();
        assert_eq!(order.fields, vec![3, 1, 2, 0]);
        assert_eq!(order.cyclic, vec![1, 2, 0]);
    }

    #[test]
    fn test_correlated_and_from_fields_come_after_their_sources() {
        let e = entity(vec![
            ("mail", vec![Decorator::From(vec!["name".into()])]),
            ("level", vec![Decorator::Correlated("pay".into(), 0.9)]),
            (
                "name",
                vec![Decorator::Derived(parse_expr("pay + 1").unwrap())],
            ),
            ("pay", vec![max("cap")]),
            ("cap", vec![]),
        ]);
        let order = evaluation_order(&e).unwrap();
        assert_eq!(order.fields, vec![4, 3, 1, 2, 0]);
        assert!(order.cyclic.is_empty());
    }
}
