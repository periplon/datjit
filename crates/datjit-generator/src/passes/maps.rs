//! In-row `@map(srcField, k1=v1, ..., default=dv)` value mapping pass.
//!
//! Maps `value_display(row[srcField])` through the declared key-value table, falling
//! back to `default` or [`Value::Null`]. Deterministic and idempotent, with zero RNG draws.

use indexmap::IndexMap;

use datjit_core::model::decorator::Decorator;
use datjit_core::model::entity::{Entity, Field};
use datjit_core::value::Value;

use crate::passes::value_display;

/// Translate the values that were drawn for the fields of `entity` which `@map` themselves
/// (`status: string @map(status, a=b)`). To be called once per row: the result may be a key too.
///
/// Computed fields are left to [`apply_value_map`], after each computation.
///
/// Returns the names of these fields.
pub fn apply_own_maps(entity: &Entity, row: &mut IndexMap<String, Value>) -> Vec<String> {
    let mapped = entity.fields.values().filter(|f| is_mapped_once(f));
    mapped
        .map(|field| {
            apply_value_map(field, row);
            field.name.clone()
        })
        .collect()
}

/// Whether [`apply_own_maps`] has translated `field`, which has no other source.
pub fn is_mapped_once(field: &Field) -> bool {
    maps_itself(field) && !is_recomputed(field)
}

fn maps_itself(field: &Field) -> bool {
    field
        .decorators
        .iter()
        .any(|d| matches!(d, Decorator::Map { source_field, .. } if *source_field == field.name))
}

fn is_recomputed(field: &Field) -> bool {
    field.is_derived()
        || field.is_computed()
        || field.is_default_chain()
        || field
            .decorators
            .iter()
            .any(|d| matches!(d, Decorator::Lookup { .. }))
}

/// Apply the `@map(srcField, k1=v1, ..., default=dv)` decorator of `field`, if any, to `row`.
///
/// Consumes zero RNG draws.
pub fn apply_value_map(field: &Field, row: &mut IndexMap<String, Value>) {
    let map_dec = field.decorators.iter().find_map(|d| match d {
        Decorator::Map {
            source_field,
            entries,
            default,
        } => Some((source_field.as_str(), entries, default.as_deref())),
        _ => None,
    });
    let Some((src_name, entries, default)) = map_dec else {
        return;
    };
    if src_name.is_empty() {
        return;
    }

    let mapped = row
        .get(src_name)
        .filter(|v| !v.unwrap_ref().is_null())
        .and_then(|v| entries.get(&value_display(v)).map(String::as_str))
        .or(default)
        .map_or(Value::Null, |s| Value::String(s.to_string()));

    row.insert(field.name.clone(), mapped);
}

#[cfg(test)]
mod tests {
    use datjit_core::types::{PrimitiveType, TypeExpr};

    use super::*;

    fn apply_value_maps(entity: &Entity, row: &mut IndexMap<String, Value>) {
        for field in entity.fields.values() {
            apply_value_map(field, row);
        }
    }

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
        apply_value_maps(&entity, &mut row);
        assert_eq!(row["label"], Value::String("Electronics".into()));
        assert_eq!(row["strict_label"], Value::String("Electronics".into()));

        // Hit on float key (no forced .2 formatting)
        let mut row_f = IndexMap::new();
        row_f.insert("code".into(), Value::Float(1.5));
        apply_value_maps(&entity, &mut row_f);
        assert_eq!(row_f["label"], Value::String("OneHalf".into()));

        // Miss -> fallback to default vs Null
        let mut row_miss = IndexMap::new();
        row_miss.insert("code".into(), Value::String("MISC".into()));
        apply_value_maps(&entity, &mut row_miss);
        assert_eq!(row_miss["label"], Value::String("General".into()));
        assert_eq!(row_miss["strict_label"], Value::Null);

        // Null source -> fallback to default vs Null
        let mut row_null = IndexMap::new();
        row_null.insert("code".into(), Value::Null);
        apply_value_maps(&entity, &mut row_null);
        assert_eq!(row_null["label"], Value::String("General".into()));
        assert_eq!(row_null["strict_label"], Value::Null);
    }
}
