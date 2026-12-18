//! In-row `@map(srcField, k1=v1, ..., default=dv)` value mapping pass.
//!
//! Maps `value_display(row[srcField])` through the declared key-value table, falling
//! back to `default` or [`Value::Null`]. Deterministic and idempotent; runs both before
//! and after `@derived`/`@default_chain`/`@compute` with zero RNG draws.

use std::collections::HashSet;

use indexmap::IndexMap;

use datjit_core::model::decorator::Decorator;
use datjit_core::model::entity::Entity;
use datjit_core::value::Value;

use crate::passes::{unwrap_ref, value_display};

/// Apply all `@map(srcField, k1=v1, ..., default=dv)` decorators on `entity` to `row`.
///
/// Fields listed in `already_coherent` are skipped. Consumes zero RNG draws.
pub fn apply_value_maps(
    entity: &Entity,
    row: &mut IndexMap<String, Value>,
    already_coherent: Option<&HashSet<String>>,
) {
    for (fname, field) in &entity.fields {
        if already_coherent.is_some_and(|set| set.contains(fname)) {
            continue;
        }
        let map_dec = field.decorators.iter().find_map(|d| match d {
            Decorator::Map {
                source_field,
                entries,
                default,
            } => Some((source_field.as_str(), entries, default.as_deref())),
            _ => None,
        });
        let Some((src_name, entries, default)) = map_dec else {
            continue;
        };
        if src_name.is_empty() {
            continue;
        }

        let mapped = row
            .get(src_name)
            .filter(|v| !unwrap_ref(v).is_null())
            .and_then(|v| entries.get(&value_display(v)))
            .map(|s| Value::String(s.clone()))
            .or_else(|| default.map(|d| Value::String(d.to_string())))
            .unwrap_or(Value::Null);

        row.insert(fname.clone(), mapped);
    }
}

#[cfg(test)]
mod tests {
    use datjit_core::model::{Decorator, Entity, Field};
    use datjit_core::types::{PrimitiveType, TypeExpr};

    use super::*;

    #[test]
    fn test_value_map_hit_default_and_null() {
        let mut entries = IndexMap::new();
        entries.insert("ELEC".into(), "Electronics".into());
        entries.insert("1".into(), "One".into());
        entries.insert("1.5".into(), "OneHalf".into());

        let mut entity = Entity::new("Material");
        entity.fields.insert(
            "code".into(),
            Field::new("code", TypeExpr::Primitive(PrimitiveType::String(None))),
        );
        entity.fields.insert(
            "label".into(),
            Field::new("label", TypeExpr::Primitive(PrimitiveType::String(None))).with_decorators(
                vec![Decorator::Map {
                    source_field: "code".into(),
                    entries: entries.clone(),
                    default: Some("General".into()),
                }],
            ),
        );
        entity.fields.insert(
            "strict_label".into(),
            Field::new(
                "strict_label",
                TypeExpr::Primitive(PrimitiveType::String(None)),
            )
            .with_decorators(vec![Decorator::Map {
                source_field: "code".into(),
                entries,
                default: None,
            }]),
        );

        // Hit on string key
        let mut row = IndexMap::new();
        row.insert("code".into(), Value::String("ELEC".into()));
        apply_value_maps(&entity, &mut row, None);
        assert_eq!(row["label"], Value::String("Electronics".into()));
        assert_eq!(row["strict_label"], Value::String("Electronics".into()));

        // Hit on float key (no forced .2 formatting)
        let mut row_f = IndexMap::new();
        row_f.insert("code".into(), Value::Float(1.5));
        apply_value_maps(&entity, &mut row_f, None);
        assert_eq!(row_f["label"], Value::String("OneHalf".into()));

        // Miss -> fallback to default vs Null
        let mut row_miss = IndexMap::new();
        row_miss.insert("code".into(), Value::String("MISC".into()));
        apply_value_maps(&entity, &mut row_miss, None);
        assert_eq!(row_miss["label"], Value::String("General".into()));
        assert_eq!(row_miss["strict_label"], Value::Null);

        // Null source -> fallback to default vs Null
        let mut row_null = IndexMap::new();
        row_null.insert("code".into(), Value::Null);
        apply_value_maps(&entity, &mut row_null, None);
        assert_eq!(row_null["label"], Value::String("General".into()));
        assert_eq!(row_null["strict_label"], Value::Null);
    }
}
