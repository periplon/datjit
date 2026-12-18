//! Entity generation planning: delegates topological ordering to
//! [`datjit_core::plan::topological_sort`] and resolves per-entity volumes.

use indexmap::IndexMap;

use datjit_core::error::DatjitError;
use datjit_core::model::{DdlDocument, VolumeSpec};
use datjit_core::plan::{topological_sort, DEFAULT_ENTITY_VOLUME};
use datjit_core::ports::GenerateOptions;

/// A plan for generating data: entity order and resolved volumes.
pub struct GenerationPlan {
    /// Entities in topological dependency order (dependencies come first).
    pub entity_order: Vec<String>,
    /// Resolved volume per entity (in document order).
    pub volumes: IndexMap<String, usize>,
}

impl GenerationPlan {
    /// Build a generation plan from a document with default options.
    pub fn from_document(doc: &DdlDocument) -> Result<Self, DatjitError> {
        Self::from_document_with_options(doc, &GenerateOptions::default())
    }

    /// Build a generation plan from a document and explicit runtime options.
    pub fn from_document_with_options(
        doc: &DdlDocument,
        opts: &GenerateOptions,
    ) -> Result<Self, DatjitError> {
        let entity_order = topological_sort(doc)?;
        let volumes = resolve_volumes(doc, opts);

        Ok(Self {
            entity_order,
            volumes,
        })
    }
}

/// Resolve volumes: `opts.volumes` > `doc.volume` > [`DEFAULT_ENTITY_VOLUME`].
fn resolve_volumes(doc: &DdlDocument, opts: &GenerateOptions) -> IndexMap<String, usize> {
    let mut volumes = IndexMap::with_capacity(doc.entities.len());
    for name in doc.entities.keys() {
        let vol = if let Some(&override_vol) = opts.volumes.get(name) {
            override_vol
        } else {
            doc.volume
                .get(name)
                .map(|v| match v {
                    VolumeSpec::Exact(n) => *n,
                    VolumeSpec::Range(lo, hi) => (*lo + *hi) / 2,
                    VolumeSpec::Inferred => DEFAULT_ENTITY_VOLUME,
                })
                .unwrap_or(DEFAULT_ENTITY_VOLUME)
        };
        volumes.insert(name.clone(), vol);
    }
    volumes
}

#[cfg(test)]
mod tests {
    use super::*;
    use datjit_core::model::{Entity, Field};
    use datjit_core::types::{CompoundType, PrimitiveType, ReferenceType, TypeExpr};

    fn make_doc_with_ref() -> DdlDocument {
        let mut doc = DdlDocument::new("test");

        let mut user = Entity::new("User");
        user.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid)),
        );

        let mut order = Entity::new("Order");
        order.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid)),
        );
        order.fields.insert(
            "user".into(),
            Field::new(
                "user",
                TypeExpr::Reference(ReferenceType::BelongsTo {
                    target: "User".into(),
                    target_field: None,
                    optional: false,
                }),
            ),
        );

        doc.entities.insert("Order".into(), order);
        doc.entities.insert("User".into(), user);
        doc
    }

    #[test]
    fn test_topological_sort() {
        let doc = make_doc_with_ref();
        let plan = GenerationPlan::from_document(&doc).unwrap();
        let user_idx = plan.entity_order.iter().position(|n| n == "User").unwrap();
        let order_idx = plan.entity_order.iter().position(|n| n == "Order").unwrap();
        assert!(user_idx < order_idx);
    }

    #[test]
    fn test_polymorphic_and_compound_refs_sorted() {
        let mut doc = DdlDocument::new("poly");
        let mut comment = Entity::new("Comment");
        comment.fields.insert(
            "author".into(),
            Field::new(
                "author",
                TypeExpr::Compound(CompoundType::Union(vec![
                    TypeExpr::Reference(ReferenceType::BelongsTo {
                        target: "User".into(),
                        target_field: None,
                        optional: false,
                    }),
                    TypeExpr::Reference(ReferenceType::BelongsTo {
                        target: "Org".into(),
                        target_field: None,
                        optional: false,
                    }),
                ])),
            ),
        );
        doc.entities.insert("Comment".into(), comment);
        doc.entities.insert("User".into(), Entity::new("User"));
        doc.entities.insert("Org".into(), Entity::new("Org"));

        let plan = GenerationPlan::from_document(&doc).unwrap();
        assert_eq!(plan.entity_order, vec!["User", "Org", "Comment"]);
    }

    #[test]
    fn test_default_volumes_and_overrides() {
        let doc = make_doc_with_ref();
        let plan = GenerationPlan::from_document(&doc).unwrap();
        assert_eq!(plan.volumes["User"], 100);
        assert_eq!(plan.volumes["Order"], 100);

        let mut opts = GenerateOptions::default();
        opts.volumes.insert("User".into(), 7);
        let plan2 = GenerationPlan::from_document_with_options(&doc, &opts).unwrap();
        assert_eq!(plan2.volumes["User"], 7);
        assert_eq!(plan2.volumes["Order"], 100);
    }
}
