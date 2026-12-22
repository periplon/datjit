//! Cross-row `@lookup(refField, takeField)` resolution with memoized key indexes.
//!
//! Supports primary-key references (`->Entity`), alternate-key references (`->Entity.col`),
//! self-references (`->self` / `->Entity`), and to-many references (`->[Entity]` / `<->Entity`,
//! producing an order-preserving null-aligned [`Value::List`]).
//!
//! **Critical memoization invariant**: lookup indexes are memoized ONLY for entities in
//! `ctx.completed`. While an entity is still generating (self-references), a separate index
//! grows with its rows and is discarded on completion, so a partial snapshot can never poison
//! later rows or downstream entities. Earliest row wins on duplicate keys. Zero RNG draws.

use std::collections::HashMap;

use chrono::{NaiveTime, SecondsFormat, Timelike};
use indexmap::IndexMap;

use datjit_core::kinds::holds_text;
use datjit_core::model::decorator::Decorator;
use datjit_core::model::entity::{Entity, Field};
use datjit_core::types::{ReferenceType, TypeExpr};
use datjit_core::value::Value;

use crate::context::GenerationContext;
use crate::passes::parse_temporal_utc;
use crate::passes::render::apply_render_text_value;

/// Compute the canonical match key for `v` used by cross-row lookup indexes.
///
/// Temporal values are normalized to nanosecond-precision UTC so target rows differing
/// only in sub-second digits never collide in the lookup index.
pub fn lookup_key(v: &Value) -> String {
    match v.unwrap_ref() {
        Value::Null => "N".to_string(),
        Value::Bool(b) => format!("B:{b}"),
        Value::Int(n) => format!("I:{n}"),
        Value::Float(f) => format!("F:{f}"),
        Value::Decimal(d) => format!("D:{d}"),
        Value::String(s) => format!("S:{s}"),
        Value::Uuid(s) => format!("U:{s}"),
        Value::Date(s) | Value::DateTime(s) => match parse_temporal_utc(s) {
            Some((dt, _)) => format!("T:{}", dt.to_rfc3339_opts(SecondsFormat::Nanos, true)),
            None => format!("T:{s}"),
        },
        Value::Time(s) => {
            if let Ok(nt) = NaiveTime::parse_from_str(s.trim(), "%H:%M:%S%.f")
                .or_else(|_| NaiveTime::parse_from_str(s.trim(), "%H:%M:%S"))
            {
                format!(
                    "TM:{:02}:{:02}:{:02}.{:09}",
                    nt.hour(),
                    nt.minute(),
                    nt.second(),
                    nt.nanosecond()
                )
            } else if let Some((dt, _)) = parse_temporal_utc(s) {
                format!("T:{}", dt.to_rfc3339_opts(SecondsFormat::Nanos, true))
            } else {
                format!("TM:{s}")
            }
        }
        Value::Duration(s) => format!("DUR:{s}"),
        Value::Bytes(b) => format!("BY:{b:?}"),
        Value::List(items) => {
            let parts: Vec<String> = items.iter().map(lookup_key).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Tuple(items) => {
            let parts: Vec<String> = items.iter().map(lookup_key).collect();
            format!("({})", parts.join(","))
        }
        Value::Map(pairs) => {
            let mut out = String::from("{");
            for (k, val) in pairs {
                out.push_str(k);
                out.push('=');
                out.push_str(&lookup_key(val));
                out.push(',');
            }
            out.push('}');
            out
        }
        Value::Ref(_, _) => unreachable!("unwrap_ref eliminates Value::Ref"),
    }
}

/// Unwrap any `Nullable` wrapper and return the underlying [`ReferenceType`], if present.
pub fn underlying_reference(ty: &TypeExpr) -> Option<&ReferenceType> {
    match ty.unwrap_nullable() {
        TypeExpr::Reference(r) => Some(r),
        _ => None,
    }
}

/// Resolve a reference field's target entity name and optional alternate join column.
///
/// Returns `None` if `ref_name` is not a field on `entity`, is not a reference, or is a
/// polymorphic multi-target reference without a single target entity.
pub fn ref_target(entity: &Entity, ref_name: &str) -> Option<(String, Option<String>)> {
    let rf = entity.fields.get(ref_name)?;
    let ref_ty = underlying_reference(&rf.type_expr)?;
    match ref_ty {
        ReferenceType::BelongsTo {
            target,
            target_field,
            ..
        }
        | ReferenceType::HasMany {
            target,
            target_field,
        }
        | ReferenceType::ManyToMany {
            target,
            target_field,
        } => {
            let resolved = if target == "self" {
                entity.name.clone()
            } else {
                target.clone()
            };
            Some((resolved, target_field.clone()))
        }
        ReferenceType::SelfRef { target_field, .. } => {
            Some((entity.name.clone(), target_field.clone()))
        }
        ReferenceType::Polymorphic { .. } => None,
    }
}

/// Find the earliest generated row of `entity` whose join column equals `key`.
///
/// Consumes zero RNG draws. See [`row_index_by_key`].
pub fn row_by_key<'a>(
    ctx: &'a mut GenerationContext<'_>,
    entity: &str,
    join_col: Option<&str>,
    key: &Value,
) -> Option<&'a IndexMap<String, Value>> {
    let row_idx = row_index_by_key(ctx, entity, join_col, key)?;
    ctx.generated.get(entity).and_then(|rows| rows.get(row_idx))
}

/// Index of the earliest generated row of `entity` whose join column equals `key`.
///
/// - When `join_col` is `None`, matches on `entity`'s primary key (or first field fallback).
/// - When `entity` is in `ctx.completed`, lazily builds and queries a memoized index
///   keyed by `"{entity}\0{join_col}"` (earliest row wins on duplicate keys).
/// - When `entity` is NOT yet in `ctx.completed` (self-reference during generation), extends
///   a separate index with the rows emitted since the last query. It is dropped by
///   `ctx.mark_completed`, because post-passes may still rewrite those rows.
pub fn row_index_by_key(
    ctx: &mut GenerationContext<'_>,
    entity: &str,
    join_col: Option<&str>,
    key: &Value,
) -> Option<usize> {
    if key.unwrap_ref().is_null() {
        return None;
    }
    ctx.work.add(1);
    let target_key = lookup_key(key);
    let idx_key = format!("{entity}\0{}", join_col.unwrap_or(""));

    if !ctx.completed.contains(entity) {
        let mut partial = ctx.partial_index.remove(&idx_key).unwrap_or_default();
        let rows = ctx.entity_rows(entity);
        ctx.work.add(rows.len().saturating_sub(partial.rows_seen));
        for (i, row) in rows.iter().enumerate().skip(partial.rows_seen) {
            let cell = ctx.resolve_ref_cell(entity, row, join_col);
            partial.index.entry(lookup_key(&cell)).or_insert(i);
        }
        partial.rows_seen = rows.len();
        let found = partial.index.get(&target_key).copied();
        ctx.partial_index.insert(idx_key, partial);
        return found;
    }

    if !ctx.lookup_index.contains_key(&idx_key) {
        ctx.work.add(ctx.entity_rows(entity).len());
        let mut idx = HashMap::new();
        for (i, row) in ctx.entity_rows(entity).iter().enumerate() {
            let cell = ctx.resolve_ref_cell(entity, row, join_col);
            // Earliest row wins on duplicate keys.
            idx.entry(lookup_key(&cell)).or_insert(i);
        }
        ctx.lookup_index.insert(idx_key.clone(), idx);
    }

    ctx.lookup_index
        .get(&idx_key)
        .and_then(|m| m.get(&target_key))
        .copied()
}

/// Resolve a single cross-row lookup: copy `take_field` from the target row(s) referenced
/// by `ref_field` in `row`.
///
/// For to-many references (`Value::List`), resolves each element in order and produces an
/// index-aligned list where null or unresolved elements map to [`Value::Null`].
pub fn resolve_lookup(
    entity: &Entity,
    row: &IndexMap<String, Value>,
    ctx: &mut GenerationContext<'_>,
    ref_field: &str,
    take_field: &str,
) -> Value {
    let Some((target, join_col)) = ref_target(entity, ref_field) else {
        return Value::Null;
    };
    let Some(key) = row.get(ref_field) else {
        return Value::Null;
    };
    if key.unwrap_ref().is_null() {
        return Value::Null;
    }

    if let Value::List(items) = key {
        let mut out = Vec::with_capacity(items.len());
        for elem in items {
            if ctx.work.check().is_err() {
                break;
            }
            out.push(take_from_row(
                ctx,
                &target,
                join_col.as_deref(),
                elem,
                take_field,
            ));
        }
        return Value::List(out);
    }

    take_from_row(ctx, &target, join_col.as_deref(), key, take_field)
}

/// Copy `take_field` from the single target row matching `key`, or [`Value::Null`] if missing.
pub(crate) fn take_from_row(
    ctx: &mut GenerationContext<'_>,
    target: &str,
    join_col: Option<&str>,
    key: &Value,
    take_field: &str,
) -> Value {
    if key.unwrap_ref().is_null() {
        return Value::Null;
    }
    row_by_key(ctx, target, join_col, key)
        .and_then(|tr| tr.get(take_field))
        .cloned()
        .unwrap_or(Value::Null)
}

/// Resolve the `@lookup(refField, takeField)` decorator of `field`, if any, into `row`.
///
/// Consumes zero RNG draws.
pub fn apply_lookup(
    entity: &Entity,
    field: &Field,
    row: &mut IndexMap<String, Value>,
    ctx: &mut GenerationContext<'_>,
) {
    let lookup_dec = field.decorators.iter().find_map(|d| match d {
        Decorator::Lookup {
            ref_field,
            take_field,
        } => Some((ref_field.as_str(), take_field.as_str())),
        _ => None,
    });
    if let Some((ref_field, take_field)) = lookup_dec {
        let mut val = resolve_lookup(entity, row, ctx, ref_field, take_field);
        // Text shows a rendered source as its own column does.
        if holds_text(&field.type_expr) {
            let source = ref_target(entity, ref_field)
                .and_then(|(target, _)| ctx.doc.entities.get(&target)?.fields.get(take_field));
            if let Some(source) = source {
                val = match val {
                    Value::List(items) => Value::List(
                        items
                            .into_iter()
                            .map(|item| apply_render_text_value(item, source))
                            .collect(),
                    ),
                    single => apply_render_text_value(single, source),
                };
            }
        }
        row.insert(field.name.clone(), val);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use datjit_core::model::{DdlDocument, Decorator, Entity, Field};
    use datjit_core::ports::{FixedClock, NoopWarningSink};
    use datjit_core::types::{CompoundType, PrimitiveType, ReferenceType, TypeExpr};

    use super::*;

    fn apply_lookups(
        entity: &Entity,
        row: &mut IndexMap<String, Value>,
        ctx: &mut GenerationContext<'_>,
    ) {
        for field in entity.fields.values() {
            apply_lookup(entity, field, row, ctx);
        }
    }

    fn make_ctx(doc: &DdlDocument) -> GenerationContext<'_> {
        GenerationContext::new(
            doc,
            "en-US".into(),
            None,
            None,
            Arc::new(FixedClock::default()),
            Arc::new(NoopWarningSink),
        )
    }

    fn make_row(pairs: Vec<(&str, Value)>) -> IndexMap<String, Value> {
        pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
    }

    #[test]
    fn test_lookup_pk_and_alt_key_and_memoization() {
        let mut doc = DdlDocument::new("test");
        let mut user = Entity::new("User");
        user.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
                .with_decorators(vec![Decorator::Primary]),
        );
        user.fields.insert(
            "code".into(),
            Field::new("code", TypeExpr::Primitive(PrimitiveType::String(None))),
        );
        user.fields.insert(
            "name".into(),
            Field::new("name", TypeExpr::Primitive(PrimitiveType::String(None))),
        );
        doc.entities.insert("User".into(), user);

        let mut order = Entity::new("Order");
        order.fields.insert(
            "user_id".into(),
            Field::new(
                "user_id",
                TypeExpr::Reference(ReferenceType::BelongsTo {
                    target: "User".into(),
                    target_field: None,
                    optional: false,
                }),
            ),
        );
        order.fields.insert(
            "user_name".into(),
            Field::new(
                "user_name",
                TypeExpr::Primitive(PrimitiveType::String(None)),
            )
            .with_decorators(vec![Decorator::Lookup {
                ref_field: "user_id".into(),
                take_field: "name".into(),
            }]),
        );
        order.fields.insert(
            "requester".into(),
            Field::new(
                "requester",
                TypeExpr::Reference(ReferenceType::BelongsTo {
                    target: "User".into(),
                    target_field: Some("code".into()),
                    optional: false,
                }),
            ),
        );
        order.fields.insert(
            "requester_name".into(),
            Field::new(
                "requester_name",
                TypeExpr::Primitive(PrimitiveType::String(None)),
            )
            .with_decorators(vec![Decorator::Lookup {
                ref_field: "requester".into(),
                take_field: "name".into(),
            }]),
        );
        doc.entities.insert("Order".into(), order.clone());

        let mut ctx = make_ctx(&doc);
        ctx.generated.insert(
            "User".into(),
            vec![
                make_row(vec![
                    ("id", Value::Int(1)),
                    ("code", Value::String("U-01".into())),
                    ("name", Value::String("Alice".into())),
                ]),
                // Duplicate code: earliest row ("Alice") must win.
                make_row(vec![
                    ("id", Value::Int(2)),
                    ("code", Value::String("U-01".into())),
                    ("name", Value::String("Bob".into())),
                ]),
            ],
        );
        ctx.mark_completed("User");

        let mut row = make_row(vec![
            (
                "user_id",
                Value::Ref("User".into(), Box::new(Value::Int(2))),
            ),
            ("user_name", Value::Null),
            (
                "requester",
                Value::Ref("User".into(), Box::new(Value::String("U-01".into()))),
            ),
            ("requester_name", Value::Null),
        ]);

        apply_lookups(&order, &mut row, &mut ctx);

        assert_eq!(row["user_name"], Value::String("Bob".into()));
        assert_eq!(row["requester_name"], Value::String("Alice".into()));
        assert!(ctx.lookup_index.contains_key("User\0"));
        assert!(ctx.lookup_index.contains_key("User\0code"));
    }

    #[test]
    fn test_self_ref_does_not_memoize_partial_snapshot() {
        let mut doc = DdlDocument::new("self_ref");
        let mut node = Entity::new("Node");
        node.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
                .with_decorators(vec![Decorator::Primary]),
        );
        node.fields.insert(
            "label".into(),
            Field::new("label", TypeExpr::Primitive(PrimitiveType::String(None))),
        );
        node.fields.insert(
            "parent".into(),
            Field::new(
                "parent",
                TypeExpr::Reference(ReferenceType::SelfRef {
                    target_field: None,
                    optional: true,
                }),
            ),
        );
        node.fields.insert(
            "parent_label".into(),
            Field::new(
                "parent_label",
                TypeExpr::Primitive(PrimitiveType::String(None)),
            )
            .with_decorators(vec![Decorator::Lookup {
                ref_field: "parent".into(),
                take_field: "label".into(),
            }]),
        );
        doc.entities.insert("Node".into(), node.clone());

        let mut ctx = make_ctx(&doc);
        // Row 0 exists, Node is NOT completed yet
        ctx.generated.insert(
            "Node".into(),
            vec![make_row(vec![
                ("id", Value::Int(1)),
                ("label", Value::String("root".into())),
                ("parent", Value::Null),
                ("parent_label", Value::Null),
            ])],
        );

        // Row 1 looks up Row 0 while Node is in progress
        let mut row1 = make_row(vec![
            ("id", Value::Int(2)),
            ("label", Value::String("child".into())),
            ("parent", Value::Ref("Node".into(), Box::new(Value::Int(1)))),
            ("parent_label", Value::Null),
        ]);
        apply_lookups(&node, &mut row1, &mut ctx);
        assert_eq!(row1["parent_label"], Value::String("root".into()));
        // CRITICAL: must NOT have memoized partial index!
        assert!(ctx.lookup_index.is_empty());

        // Append Row 1, then Row 2 looks up Row 1
        ctx.generated.get_mut("Node").unwrap().push(row1);
        let mut row2 = make_row(vec![
            ("id", Value::Int(3)),
            ("label", Value::String("grandchild".into())),
            ("parent", Value::Ref("Node".into(), Box::new(Value::Int(2)))),
            ("parent_label", Value::Null),
        ]);
        apply_lookups(&node, &mut row2, &mut ctx);
        assert_eq!(row2["parent_label"], Value::String("child".into()));
        assert!(ctx.lookup_index.is_empty());
    }

    #[test]
    fn test_lookup_to_many_null_aligned_and_empty() {
        let mut doc = DdlDocument::new("many");
        let mut tag = Entity::new("Tag");
        tag.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
                .with_decorators(vec![Decorator::Primary]),
        );
        tag.fields.insert(
            "slug".into(),
            Field::new("slug", TypeExpr::Primitive(PrimitiveType::String(None))),
        );
        doc.entities.insert("Tag".into(), tag);

        let mut post = Entity::new("Post");
        post.fields.insert(
            "tags".into(),
            Field::new(
                "tags",
                TypeExpr::Reference(ReferenceType::ManyToMany {
                    target: "Tag".into(),
                    target_field: None,
                }),
            ),
        );
        post.fields.insert(
            "tag_slugs".into(),
            Field::new(
                "tag_slugs",
                TypeExpr::Compound(CompoundType::List(Box::new(TypeExpr::Primitive(
                    PrimitiveType::String(None),
                )))),
            )
            .with_decorators(vec![Decorator::Lookup {
                ref_field: "tags".into(),
                take_field: "slug".into(),
            }]),
        );
        doc.entities.insert("Post".into(), post.clone());

        let mut ctx = make_ctx(&doc);
        ctx.generated.insert(
            "Tag".into(),
            vec![
                make_row(vec![
                    ("id", Value::Int(10)),
                    ("slug", Value::String("rust".into())),
                ]),
                make_row(vec![
                    ("id", Value::Int(20)),
                    ("slug", Value::String("data".into())),
                ]),
            ],
        );
        ctx.mark_completed("Tag");

        let mut row = make_row(vec![
            (
                "tags",
                Value::List(vec![
                    Value::Ref("Tag".into(), Box::new(Value::Int(20))),
                    Value::Null,
                    Value::Ref("Tag".into(), Box::new(Value::Int(999))),
                    Value::Ref("Tag".into(), Box::new(Value::Int(10))),
                ]),
            ),
            ("tag_slugs", Value::Null),
        ]);
        apply_lookups(&post, &mut row, &mut ctx);
        assert_eq!(
            row["tag_slugs"],
            Value::List(vec![
                Value::String("data".into()),
                Value::Null,
                Value::Null,
                Value::String("rust".into()),
            ])
        );

        let mut empty_row = make_row(vec![
            ("tags", Value::List(vec![])),
            ("tag_slugs", Value::Null),
        ]);
        apply_lookups(&post, &mut empty_row, &mut ctx);
        assert_eq!(empty_row["tag_slugs"], Value::List(vec![]));
    }

    #[test]
    fn test_lookup_key_nanosecond_precision_utc() {
        let a = Value::DateTime("2026-01-01T00:00:00.000000001Z".into());
        let b = Value::DateTime("2026-01-01T00:00:00.000000002Z".into());
        let c = Value::DateTime("2026-01-01T02:00:00.000000001+02:00".into());
        assert_ne!(lookup_key(&a), lookup_key(&b));
        assert_eq!(lookup_key(&a), lookup_key(&c));
    }
}
