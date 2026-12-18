//! Idempotent document normalization passes:
//! 1. Polymorphic reference discriminator injection (entities + reusable `types:`).
//! 2. Inferred index derivation (after discriminators exist; manual always wins).

use std::collections::HashSet;

use indexmap::IndexMap;

use crate::model::{DdlDocument, Decorator, Entity, Field, Index, IndexSource};
use crate::types::{CompoundType, PrimitiveType, ReferenceType, TypeExpr};

/// Run all document normalization passes in canonical order.
///
/// This function is idempotent: calling it multiple times on the same
/// `DdlDocument` produces an identical document.
pub fn normalize_document(doc: &mut DdlDocument) {
    normalize_polymorphic_references(doc);
    normalize_indexes(doc);
}

/// Inject synthetic companion discriminator fields (`<field>_type`, or
/// `<field>_type_2`, ...) immediately after every polymorphic-reference field
/// in all entities and reusable `types:`.
pub fn normalize_polymorphic_references(doc: &mut DdlDocument) {
    for entity in doc.entities.values_mut() {
        normalize_fields_polymorphic(&mut entity.fields);
    }
    for typedef in doc.types.values_mut() {
        normalize_fields_polymorphic(&mut typedef.fields);
    }
}

fn normalize_fields_polymorphic(fields: &mut IndexMap<String, Field>) {
    let original_names: Vec<String> = fields.keys().cloned().collect();

    for name in original_names {
        let should_normalize = match fields.get(&name) {
            Some(f) => {
                f.discriminator.is_none()
                    && f.discriminator_for.is_none()
                    && is_polymorphic_reference(&f.type_expr)
            }
            None => false,
        };
        if !should_normalize {
            continue;
        }

        let companion = free_discriminator_name(fields, &name);
        if let Some(source_field) = fields.get_mut(&name) {
            source_field.discriminator = Some(companion.clone());
        }

        let insert_idx = fields
            .get_index_of(&name)
            .map(|idx| idx + 1)
            .unwrap_or(fields.len());

        let disc_field = Field {
            name: companion.clone(),
            type_expr: TypeExpr::Primitive(PrimitiveType::String(None)),
            decorators: Vec::new(),
            label: None,
            description: Some(format!(
                "Target entity of the polymorphic reference \"{name}\"."
            )),
            discriminator: None,
            discriminator_for: Some(name),
        };

        fields.shift_insert(insert_idx, companion, disc_field);
    }
}

/// Report whether `ty` is a polymorphic reference: a union (or nullable
/// wrapping one) with at least two direct `Reference` variants, or a legacy
/// `ReferenceType::Polymorphic` with at least two targets.
pub fn is_polymorphic_reference(ty: &TypeExpr) -> bool {
    match ty {
        TypeExpr::Compound(CompoundType::Union(variants)) => {
            variants
                .iter()
                .filter(|v| matches!(v, TypeExpr::Reference(_)))
                .count()
                >= 2
        }
        TypeExpr::Compound(CompoundType::Nullable(inner)) => is_polymorphic_reference(inner),
        TypeExpr::Reference(ReferenceType::Polymorphic { targets }) => targets.len() >= 2,
        _ => false,
    }
}

fn free_discriminator_name(fields: &IndexMap<String, Field>, source: &str) -> String {
    let base = format!("{source}_type");
    if !fields.contains_key(&base) {
        return base;
    }
    let mut suffix = 2usize;
    loop {
        let cand = format!("{base}_{suffix}");
        if !fields.contains_key(&cand) {
            return cand;
        }
        suffix += 1;
    }
}

/// Augment each entity with inferred index definitions derived from its fields
/// (polymorphic references, single references, and `@unique` fields), appended
/// after any manually declared indexes.
///
/// Manual indexes always win: an inferred index whose ordered field set matches
/// any already-present index (manual or previously inferred) is skipped.
pub fn normalize_indexes(doc: &mut DdlDocument) {
    for entity in doc.entities.values_mut() {
        normalize_entity_indexes(entity);
    }
}

fn normalize_entity_indexes(entity: &mut Entity) {
    let mut seen: HashSet<String> = entity
        .indexes
        .iter()
        .map(|idx| index_field_key(&idx.fields))
        .collect();

    let field_names: Vec<String> = entity.fields.keys().cloned().collect();
    for name in field_names {
        let Some(field) = entity.fields.get(&name) else {
            continue;
        };

        // Discriminator fields are covered by their source polymorphic reference's
        // composite index; primary keys are assumed PK-indexed.
        if field.discriminator_for.is_some() || field.is_primary() {
            continue;
        }

        let candidate = if let Some(disc) = &field.discriminator {
            Index {
                name: format!("idx_{}_{}", entity.name, field.name).to_lowercase(),
                fields: vec![field.name.clone(), disc.clone()],
                unique: false,
                where_clause: None,
                method: None,
                source: IndexSource::Inferred,
            }
        } else if is_single_reference_type(&field.type_expr) {
            Index {
                name: format!("idx_{}_{}", entity.name, field.name).to_lowercase(),
                fields: vec![field.name.clone()],
                unique: false,
                where_clause: None,
                method: None,
                source: IndexSource::Inferred,
            }
        } else if field
            .decorators
            .iter()
            .any(|d| matches!(d, Decorator::Unique))
        {
            Index {
                name: format!("idx_{}_{}_uniq", entity.name, field.name).to_lowercase(),
                fields: vec![field.name.clone()],
                unique: true,
                where_clause: None,
                method: None,
                source: IndexSource::Inferred,
            }
        } else {
            continue;
        };

        let key = index_field_key(&candidate.fields);
        if seen.insert(key) {
            entity.indexes.push(candidate);
        }
    }
}

/// Order-sensitive, NUL-joined dedup key for an index field list so distinct
/// field lists cannot alias.
fn index_field_key(fields: &[String]) -> String {
    fields.join("\0")
}

/// Report whether `ty` is a non-polymorphic single entity reference (optionally
/// wrapped in `Nullable`).
fn is_single_reference_type(ty: &TypeExpr) -> bool {
    match ty {
        TypeExpr::Reference(ReferenceType::Polymorphic { .. }) => false,
        TypeExpr::Reference(_) => true,
        TypeExpr::Compound(CompoundType::Nullable(inner)) => is_single_reference_type(inner),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TypeDef;

    fn belongs_to(target: &str) -> TypeExpr {
        TypeExpr::Reference(ReferenceType::BelongsTo {
            target: target.into(),
            target_field: None,
            optional: false,
        })
    }

    #[test]
    fn test_polymorphic_discriminator_insertion_and_idempotency() {
        let mut doc = DdlDocument::new("test");
        let mut comment = Entity::new("Comment");
        comment.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid))
                .with_decorators(vec![Decorator::Primary]),
        );
        comment.fields.insert(
            "author".into(),
            Field::new(
                "author",
                TypeExpr::Compound(CompoundType::Union(vec![
                    belongs_to("User"),
                    belongs_to("Org"),
                ])),
            ),
        );
        comment.fields.insert(
            "body".into(),
            Field::new("body", TypeExpr::Primitive(PrimitiveType::String(None))),
        );
        doc.entities.insert("Comment".into(), comment);

        normalize_document(&mut doc);

        let keys: Vec<&str> = doc.entities["Comment"]
            .fields
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, vec!["id", "author", "author_type", "body"]);
        assert_eq!(
            doc.entities["Comment"].fields["author"]
                .discriminator
                .as_deref(),
            Some("author_type")
        );
        assert_eq!(
            doc.entities["Comment"].fields["author_type"]
                .discriminator_for
                .as_deref(),
            Some("author")
        );

        // Inferred composite index on (author, author_type)
        assert_eq!(doc.entities["Comment"].indexes.len(), 1);
        assert_eq!(
            doc.entities["Comment"].indexes[0].name,
            "idx_comment_author"
        );
        assert_eq!(
            doc.entities["Comment"].indexes[0].fields,
            vec!["author", "author_type"]
        );
        assert_eq!(
            doc.entities["Comment"].indexes[0].source,
            IndexSource::Inferred
        );

        // Idempotent on second call
        let snapshot = doc.clone();
        normalize_document(&mut doc);
        assert_eq!(doc, snapshot);
    }

    #[test]
    fn test_discriminator_collision_avoidance_and_types_section() {
        let mut doc = DdlDocument::new("test");
        let mut fields = IndexMap::new();
        fields.insert(
            "owner".into(),
            Field::new(
                "owner",
                TypeExpr::Compound(CompoundType::Nullable(Box::new(TypeExpr::Compound(
                    CompoundType::Union(vec![belongs_to("User"), belongs_to("Org")]),
                )))),
            ),
        );
        fields.insert(
            "owner_type".into(),
            Field::new(
                "owner_type",
                TypeExpr::Primitive(PrimitiveType::String(None)),
            ),
        );
        doc.types.insert(
            "Ownership".into(),
            TypeDef {
                name: "Ownership".into(),
                fields,
            },
        );

        normalize_document(&mut doc);

        let keys: Vec<&str> = doc.types["Ownership"]
            .fields
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, vec!["owner", "owner_type_2", "owner_type"]);
        assert_eq!(
            doc.types["Ownership"].fields["owner"]
                .discriminator
                .as_deref(),
            Some("owner_type_2")
        );
    }

    #[test]
    fn test_non_polymorphic_union_gets_no_discriminator() {
        let mut doc = DdlDocument::new("test");
        let mut e = Entity::new("Item");
        e.fields.insert(
            "ref_or_str".into(),
            Field::new(
                "ref_or_str",
                TypeExpr::Compound(CompoundType::Union(vec![
                    belongs_to("User"),
                    TypeExpr::Primitive(PrimitiveType::String(None)),
                ])),
            ),
        );
        doc.entities.insert("Item".into(), e);

        normalize_document(&mut doc);
        assert_eq!(doc.entities["Item"].fields.len(), 1);
    }

    #[test]
    fn test_manual_index_wins_over_inferred() {
        let mut doc = DdlDocument::new("test");
        let mut user = Entity::new("User");
        user.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid))
                .with_decorators(vec![Decorator::Primary]),
        );
        user.fields.insert(
            "email".into(),
            Field::new("email", TypeExpr::Primitive(PrimitiveType::String(None)))
                .with_decorators(vec![Decorator::Unique]),
        );
        user.fields
            .insert("org".into(), Field::new("org", belongs_to("Org")));
        user.indexes.push(Index {
            name: "by_email".into(),
            fields: vec!["email".into()],
            unique: true,
            where_clause: None,
            method: None,
            source: IndexSource::Manual,
        });
        doc.entities.insert("User".into(), user);

        normalize_document(&mut doc);

        assert_eq!(doc.entities["User"].indexes.len(), 2);
        assert_eq!(doc.entities["User"].indexes[0].name, "by_email");
        assert_eq!(doc.entities["User"].indexes[0].source, IndexSource::Manual);
        assert_eq!(doc.entities["User"].indexes[1].name, "idx_user_org");
        assert_eq!(
            doc.entities["User"].indexes[1].source,
            IndexSource::Inferred
        );
    }
}
