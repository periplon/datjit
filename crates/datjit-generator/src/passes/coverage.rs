//! Entity post-pass enforcing `@coverage` / `@coverage(all)` on single belongs-to references.
//!
//! Collects non-null host rows (leaving nulls untouched), Fisher-Yates shuffles target
//! indices with `ent_rng.substream("coverage:{field}")`, and assigns
//! `hosts[i] -> targets[perm[i % M]]` (bijection when `hosts.len() == M`, surjection when
//! `hosts.len() >= M`, warning via [`WarningSink`](datjit_core::ports::WarningSink) when
//! `hosts.len() < M` or on self-references).
//!
//! Consumes zero RNG draws for entities without `@coverage(all)`.

use indexmap::IndexMap;
use rand::Rng;

use datjit_core::model::decorator::Decorator;
use datjit_core::model::entity::{Entity, Field};
use datjit_core::types::ReferenceType;
use datjit_core::value::Value;

use crate::context::GenerationContext;
use crate::passes::lookup::underlying_reference;
use crate::passes::unwrap_ref;
use crate::rng::SeededRng;

/// Report whether `field` selects `@coverage` / `@coverage(all)`.
pub fn is_coverage_all(field: &Field) -> bool {
    field.decorators.iter().any(|d| match d {
        Decorator::Coverage { mode } => mode.is_empty() || mode == "all",
        Decorator::Custom { name, raw_args } if name == "coverage" => {
            raw_args.is_empty() || raw_args[0] == "all"
        }
        _ => false,
    })
}

/// Apply `@coverage(all)` across single belongs-to reference fields of `entity`.
///
/// Returns the names of reference fields that were actually reassigned (in entity field
/// order). When empty, no coverage reassignment occurred and callers should not re-run
/// downstream lookup/render resync passes.
pub fn apply_coverage(
    entity: &Entity,
    rows: &mut [IndexMap<String, Value>],
    ent_rng: &SeededRng,
    ctx: &GenerationContext<'_>,
) -> Vec<String> {
    if rows.is_empty() {
        return Vec::new();
    }

    let mut reassigned = Vec::new();

    for (fname, field) in &entity.fields {
        if field.is_internal() || !is_coverage_all(field) {
            continue;
        }
        let Some(ref_ty) = underlying_reference(&field.type_expr) else {
            continue;
        };

        let (target, target_field) = match ref_ty {
            ReferenceType::BelongsTo {
                target,
                target_field,
                ..
            } => {
                if target == "self" || target == &entity.name {
                    ctx.warnings.warn(&format!(
                        "warn: @coverage(all) on {}.{} ignored: not supported for self-references",
                        entity.name, fname
                    ));
                    continue;
                }
                (target.as_str(), target_field.as_deref())
            }
            ReferenceType::SelfRef { .. } => {
                ctx.warnings.warn(&format!(
                    "warn: @coverage(all) on {}.{} ignored: not supported for self-references",
                    entity.name, fname
                ));
                continue;
            }
            // Coverage is only defined for single belongs-to references.
            ReferenceType::HasMany { .. }
            | ReferenceType::ManyToMany { .. }
            | ReferenceType::Polymorphic { .. } => continue,
        };

        let target_rows = ctx.entity_rows(target);
        if target_rows.is_empty() {
            continue;
        }

        // Preserve nulls (e.g. from `@null_rate` or optional references).
        let host_indices: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter_map(|(idx, row)| {
                row.get(fname)
                    .filter(|v| !unwrap_ref(v).is_null())
                    .map(|_| idx)
            })
            .collect();

        if host_indices.is_empty() {
            continue;
        }

        let target_count = target_rows.len();
        let mut perm: Vec<usize> = (0..target_count).collect();
        let mut sub = ent_rng.substream(&format!("coverage:{fname}"));
        // Fisher-Yates shuffle
        for i in (1..perm.len()).rev() {
            let j = sub.gen_range(0..=i);
            perm.swap(i, j);
        }

        if host_indices.len() < target_count {
            ctx.warnings.warn(&format!(
                "warn: @coverage(all) on {}.{} cannot cover all {} {} rows with only {} non-null host rows",
                entity.name,
                fname,
                target_count,
                target,
                host_indices.len()
            ));
        }

        for (i, &host_idx) in host_indices.iter().enumerate() {
            let tr = &target_rows[perm[i % target_count]];
            let cell = ctx.resolve_ref_cell(target, tr, target_field);
            rows[host_idx].insert(
                fname.clone(),
                Value::Ref(target.to_string(), Box::new(cell)),
            );
        }
        reassigned.push(fname.clone());
    }

    reassigned
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use datjit_core::model::{DdlDocument, Decorator, Entity, Field};
    use datjit_core::ports::{CollectingWarningSink, FixedClock};
    use datjit_core::types::{PrimitiveType, ReferenceType, TypeExpr};

    use super::*;

    fn make_row(pairs: Vec<(&str, Value)>) -> IndexMap<String, Value> {
        pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
    }

    #[test]
    fn test_coverage_surjection_preserves_nulls_and_warns_when_short() {
        let mut doc = DdlDocument::new("cov");
        let mut plant = Entity::new("Plant");
        plant.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
                .with_decorators(vec![Decorator::Primary]),
        );
        doc.entities.insert("Plant".into(), plant);

        let mut order = Entity::new("Order");
        order.fields.insert(
            "plant".into(),
            Field::new(
                "plant",
                TypeExpr::Reference(ReferenceType::BelongsTo {
                    target: "Plant".into(),
                    target_field: None,
                    optional: true,
                }),
            )
            .with_decorators(vec![Decorator::Coverage { mode: "all".into() }]),
        );
        doc.entities.insert("Order".into(), order.clone());

        let sink = Arc::new(CollectingWarningSink::new());
        let mut ctx = GenerationContext::new(
            &doc,
            "en-US".into(),
            None,
            None,
            Arc::new(FixedClock::default()),
            sink.clone(),
        );
        ctx.generated.insert(
            "Plant".into(),
            vec![
                make_row(vec![("id", Value::Int(1))]),
                make_row(vec![("id", Value::Int(2))]),
                make_row(vec![("id", Value::Int(3))]),
            ],
        );

        // 4 non-null hosts + 1 null host covering 3 plants -> surjection + null preserved
        let mut rows = vec![
            make_row(vec![(
                "plant",
                Value::Ref("Plant".into(), Box::new(Value::Int(1))),
            )]),
            make_row(vec![("plant", Value::Null)]),
            make_row(vec![(
                "plant",
                Value::Ref("Plant".into(), Box::new(Value::Int(1))),
            )]),
            make_row(vec![(
                "plant",
                Value::Ref("Plant".into(), Box::new(Value::Int(1))),
            )]),
            make_row(vec![(
                "plant",
                Value::Ref("Plant".into(), Box::new(Value::Int(1))),
            )]),
        ];
        let rng = SeededRng::new(7);
        assert_eq!(
            apply_coverage(&order, &mut rows, &rng, &ctx),
            vec!["plant".to_string()]
        );
        assert_eq!(rows[1]["plant"], Value::Null);
        let covered: HashSet<i64> = rows
            .iter()
            .filter_map(|r| unwrap_ref(&r["plant"]).as_i64())
            .collect();
        assert_eq!(covered, HashSet::from([1, 2, 3]));
        assert!(sink.warnings().is_empty());

        // Only 2 non-null hosts for 3 plants -> emits warning
        let mut short_rows = vec![
            make_row(vec![(
                "plant",
                Value::Ref("Plant".into(), Box::new(Value::Int(1))),
            )]),
            make_row(vec![(
                "plant",
                Value::Ref("Plant".into(), Box::new(Value::Int(1))),
            )]),
        ];
        assert_eq!(
            apply_coverage(&order, &mut short_rows, &rng, &ctx),
            vec!["plant".to_string()]
        );
        assert_eq!(sink.warnings().len(), 1);
        assert!(sink.warnings()[0].contains("cannot cover all 3 Plant rows"));
    }

    #[test]
    fn test_coverage_self_ref_warns_and_skips() {
        let mut doc = DdlDocument::new("self_cov");
        let mut node = Entity::new("Node");
        node.fields.insert(
            "parent".into(),
            Field::new(
                "parent",
                TypeExpr::Reference(ReferenceType::SelfRef {
                    target_field: None,
                    optional: true,
                }),
            )
            .with_decorators(vec![Decorator::Coverage { mode: "all".into() }]),
        );
        doc.entities.insert("Node".into(), node.clone());

        let sink = Arc::new(CollectingWarningSink::new());
        let ctx = GenerationContext::new(
            &doc,
            "en-US".into(),
            None,
            None,
            Arc::new(FixedClock::default()),
            sink.clone(),
        );
        let mut rows = vec![make_row(vec![("parent", Value::Null)])];
        let rng = SeededRng::new(1);
        assert!(apply_coverage(&node, &mut rows, &rng, &ctx).is_empty());
        assert_eq!(sink.warnings().len(), 1);
        assert!(sink.warnings()[0].contains("not supported for self-references"));
    }
}
