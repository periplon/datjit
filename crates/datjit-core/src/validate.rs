//! Static document validation: catches authoring errors before generation.

use std::collections::{HashMap, HashSet};

use crate::error::DatjitError;
use crate::expr::{normalize_expr, parse_expr};
use crate::model::{DdlDocument, Decorator, Entity, EnumDef, Field, IndexSource, VolumeSpec};
use crate::plan;
use crate::ports::CorpusProvider;
use crate::stateful;
use crate::types::{CompoundType, EnumRef, ReferenceType, SemanticType, TypeExpr};

/// Run all static validation checks against `doc`.
///
/// Enforces:
/// 1. Ascending volume ranges (`lo <= hi`) and `@null_rate` within `[0.0, 1.0]`.
/// 2. Every `Reference` (recursively inside composites) targets a declared entity or `"self"`.
/// 3. Every `Named` type resolves to a `types:` entry or a non-empty `enums:` entry;
///    inline enums are non-empty.
/// 4. Every `Semantic` type is either a built-in semantic name or served by `corpus.has(name)`.
/// 5. Every alternate-key reference (`->Entity.col`) targets an existing column marked
///    `@unique`, `@primary`, or `@id`.
/// 6. Every `@after`/`@before` day range is ascending (`lo <= hi`).
/// 7. Every manual `_indexes` entry has a unique name, at least one field, and only existing fields.
/// 8. Every stateful decorator (`@series`/`@walk`/`@chain`) passes [`stateful::validate_stateful`].
/// 9. Every non-cross-row rule expression parses cleanly.
/// 10. The entity reference graph is acyclic ([`plan::topological_sort`]).
pub fn validate_document(
    doc: &DdlDocument,
    corpus: Option<&dyn CorpusProvider>,
) -> Result<(), DatjitError> {
    // 1. Volumes & @null_rate checks
    check_volumes(doc)?;
    check_null_rates(doc)?;

    // 2-4. Entity & reusable type field type checks
    let entity_set: HashSet<&str> = doc.entities.keys().map(String::as_str).collect();
    let type_set: HashSet<&str> = doc.types.keys().map(String::as_str).collect();
    let type_ctx = TypeCheckCtx {
        entities: &entity_set,
        types: &type_set,
        enums: &doc.enums,
        corpus,
    };

    for (ename, ent) in &doc.entities {
        for (fname, field) in &ent.fields {
            type_ctx.check_type_expr(&field.type_expr, ename, fname)?;
        }
    }
    for (tname, typedef) in &doc.types {
        for (fname, field) in &typedef.fields {
            type_ctx.check_type_expr(&field.type_expr, tname, fname)?;
        }
    }

    // 5. Alternate-key references (->Entity.col)
    check_alt_key_refs(doc)?;

    // 6. @after / @before day ranges
    check_date_offset_decorators(doc)?;

    // 7. Manual _indexes validation
    for (ename, ent) in &doc.entities {
        check_indexes(ename, ent)?;
    }

    // 8. Stateful sequence decorators
    stateful::validate_stateful(doc)?;

    // 9. Rule expressions
    for (i, rule) in doc.rules.iter().enumerate() {
        if rule.is_cross_row() {
            continue;
        }
        if let Some(expr_str) = rule.expr_string() {
            let normalized = normalize_expr(&expr_str);
            if let Err(err) = parse_expr(&normalized) {
                return Err(DatjitError::validation(format!("rule #{}: {err}", i + 1)));
            }
        }
    }

    // 10. Topological cycle check
    plan::topological_sort(doc)?;

    Ok(())
}

fn check_volumes(doc: &DdlDocument) -> Result<(), DatjitError> {
    for (ename, spec) in &doc.volume {
        if let VolumeSpec::Range(lo, hi) = spec {
            if lo > hi {
                return Err(DatjitError::validation_entity(
                    ename,
                    "volume range lower bound exceeds upper bound",
                ));
            }
        }
    }
    Ok(())
}

fn check_null_rates(doc: &DdlDocument) -> Result<(), DatjitError> {
    for (ename, ent) in &doc.entities {
        for (fname, field) in &ent.fields {
            check_field_null_rate(ename, fname, field)?;
        }
    }
    for (tname, typedef) in &doc.types {
        for (fname, field) in &typedef.fields {
            check_field_null_rate(tname, fname, field)?;
        }
    }
    Ok(())
}

fn check_field_null_rate(owner: &str, fname: &str, field: &Field) -> Result<(), DatjitError> {
    for dec in &field.decorators {
        if let Decorator::NullRate(rate) = dec {
            if !rate.is_finite() || !(0.0..=1.0).contains(rate) {
                return Err(DatjitError::validation_field(
                    owner,
                    fname,
                    format!("@null_rate must be between 0.0 and 1.0, got {rate}"),
                ));
            }
        }
    }
    Ok(())
}

struct TypeCheckCtx<'a> {
    entities: &'a HashSet<&'a str>,
    types: &'a HashSet<&'a str>,
    enums: &'a indexmap::IndexMap<String, EnumDef>,
    corpus: Option<&'a dyn CorpusProvider>,
}

impl TypeCheckCtx<'_> {
    fn check_type_expr(&self, ty: &TypeExpr, entity: &str, field: &str) -> Result<(), DatjitError> {
        match ty {
            TypeExpr::Reference(ref_type) => {
                for target in ref_type.targets() {
                    if target == "self" || target == entity {
                        continue;
                    }
                    if !self.entities.contains(target) {
                        return Err(DatjitError::validation_field(
                            entity,
                            field,
                            format!("reference target not found: {target}"),
                        ));
                    }
                }
            }
            TypeExpr::Named(name) => {
                if self.types.contains(name.as_str()) {
                    return Ok(());
                }
                if let Some(enum_def) = self.enums.get(name) {
                    if enum_def.variants.is_empty() {
                        return Err(DatjitError::validation_field(
                            entity,
                            field,
                            format!("enum {name} has no variants"),
                        ));
                    }
                    return Ok(());
                }
                return Err(DatjitError::validation_field(
                    entity,
                    field,
                    format!("named type not found: {name}"),
                ));
            }
            TypeExpr::Enum(EnumRef::Inline(vals)) => {
                if vals.is_empty() {
                    return Err(DatjitError::validation_field(
                        entity,
                        field,
                        "inline enum has no variants",
                    ));
                }
            }
            TypeExpr::Enum(EnumRef::Named(name)) => {
                let Some(enum_def) = self.enums.get(name) else {
                    return Err(DatjitError::validation_field(
                        entity,
                        field,
                        format!("enum not found: {name}"),
                    ));
                };
                if enum_def.variants.is_empty() {
                    return Err(DatjitError::validation_field(
                        entity,
                        field,
                        format!("enum {name} has no variants"),
                    ));
                }
            }
            TypeExpr::Semantic(st) => {
                if !is_known_semantic(st, self.corpus) {
                    return Err(DatjitError::validation_field(
                        entity,
                        field,
                        format!("unknown semantic type: {}", st.full_name()),
                    ));
                }
            }
            TypeExpr::Compound(compound) => match compound {
                CompoundType::List(inner) | CompoundType::Nullable(inner) => {
                    self.check_type_expr(inner, entity, field)?;
                }
                CompoundType::Map(k, v) => {
                    self.check_type_expr(k, entity, field)?;
                    self.check_type_expr(v, entity, field)?;
                }
                CompoundType::Tuple(elems) | CompoundType::Union(elems) => {
                    for elem in elems {
                        self.check_type_expr(elem, entity, field)?;
                    }
                }
            },
            TypeExpr::Primitive(_) => {}
        }
        Ok(())
    }
}

fn check_alt_key_refs(doc: &DdlDocument) -> Result<(), DatjitError> {
    let mut fields_by_entity: HashMap<&str, HashSet<&str>> = HashMap::new();
    let mut unique_by_entity: HashMap<&str, HashSet<&str>> = HashMap::new();

    for (name, ent) in &doc.entities {
        let mut cols = HashSet::new();
        let mut uniq = HashSet::new();
        for (fname, f) in &ent.fields {
            cols.insert(fname.as_str());
            if f.is_unique() {
                uniq.insert(fname.as_str());
            }
        }
        fields_by_entity.insert(name.as_str(), cols);
        unique_by_entity.insert(name.as_str(), uniq);
    }

    for (ename, ent) in &doc.entities {
        for (fname, field) in &ent.fields {
            for (raw_target, target_field) in collect_alt_key_targets(&field.type_expr) {
                let target = if raw_target == "self" {
                    ename.as_str()
                } else {
                    raw_target
                };
                let Some(cols) = fields_by_entity.get(target) else {
                    continue; // unresolved target already reported
                };
                if !cols.contains(target_field) {
                    return Err(DatjitError::validation_field(
                        ename,
                        fname,
                        format!("reference key not found: {target}.{target_field}"),
                    ));
                }
                let is_uniq = unique_by_entity
                    .get(target)
                    .is_some_and(|u| u.contains(target_field));
                if !is_uniq {
                    return Err(DatjitError::validation_field(
                        ename,
                        fname,
                        format!(
                            "reference key {target}.{target_field} must be @unique or @primary"
                        ),
                    ));
                }
            }
        }
    }
    Ok(())
}

fn collect_alt_key_targets(ty: &TypeExpr) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    collect_alt_key_targets_into(ty, &mut out);
    out
}

fn collect_alt_key_targets_into<'a>(ty: &'a TypeExpr, out: &mut Vec<(&'a str, &'a str)>) {
    match ty {
        TypeExpr::Reference(ref_type) => match ref_type {
            ReferenceType::BelongsTo {
                target,
                target_field: Some(tf),
                ..
            }
            | ReferenceType::HasMany {
                target,
                target_field: Some(tf),
            }
            | ReferenceType::ManyToMany {
                target,
                target_field: Some(tf),
            } => out.push((target.as_str(), tf.as_str())),
            ReferenceType::SelfRef {
                target_field: Some(tf),
                ..
            } => out.push(("self", tf.as_str())),
            _ => {}
        },
        TypeExpr::Compound(compound) => match compound {
            CompoundType::List(inner) | CompoundType::Nullable(inner) => {
                collect_alt_key_targets_into(inner, out);
            }
            CompoundType::Map(k, v) => {
                collect_alt_key_targets_into(k, out);
                collect_alt_key_targets_into(v, out);
            }
            CompoundType::Tuple(elems) | CompoundType::Union(elems) => {
                for elem in elems {
                    collect_alt_key_targets_into(elem, out);
                }
            }
        },
        _ => {}
    }
}

fn check_date_offset_decorators(doc: &DdlDocument) -> Result<(), DatjitError> {
    for (ename, ent) in &doc.entities {
        for (fname, field) in &ent.fields {
            check_field_date_offsets(ename, fname, field)?;
        }
    }
    for (tname, typedef) in &doc.types {
        for (fname, field) in &typedef.fields {
            check_field_date_offsets(tname, fname, field)?;
        }
    }
    Ok(())
}

fn check_field_date_offsets(owner: &str, fname: &str, field: &Field) -> Result<(), DatjitError> {
    for dec in &field.decorators {
        match dec {
            Decorator::After {
                day_range: Some((lo, hi)),
                ..
            } if lo > hi => {
                return Err(DatjitError::validation_field(
                    owner,
                    fname,
                    "@after day range lower bound exceeds upper bound",
                ));
            }
            Decorator::Before {
                day_range: Some((lo, hi)),
                ..
            } if lo > hi => {
                return Err(DatjitError::validation_field(
                    owner,
                    fname,
                    "@before day range lower bound exceeds upper bound",
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

fn check_indexes(ename: &str, entity: &Entity) -> Result<(), DatjitError> {
    let mut seen: HashSet<&str> = HashSet::new();
    for idx in &entity.indexes {
        if idx.source != IndexSource::Manual {
            continue;
        }
        if !seen.insert(idx.name.as_str()) {
            return Err(DatjitError::validation_entity(
                ename,
                format!("duplicate index {}", idx.name),
            ));
        }
        if idx.fields.is_empty() {
            return Err(DatjitError::validation_entity(
                ename,
                format!("index {}: needs at least one field", idx.name),
            ));
        }
        for field in &idx.fields {
            if !entity.fields.contains_key(field) {
                return Err(DatjitError::validation_field(
                    ename,
                    field,
                    format!("index {}: unknown field {field}", idx.name),
                ));
            }
        }
    }
    Ok(())
}

/// Report whether `semantic` is a recognized built-in semantic type or provided
/// by `corpus`.
pub fn is_known_semantic(semantic: &SemanticType, corpus: Option<&dyn CorpusProvider>) -> bool {
    let full = semantic.full_name();
    if is_builtin_semantic_name(&full) {
        return true;
    }
    // Parameterized `currency(EUR)` has namespace "currency", tag ""
    if full == "currency" && !semantic.params.is_empty() {
        return true;
    }
    corpus.is_some_and(|c| c.has(&full))
}

fn is_builtin_semantic_name(name: &str) -> bool {
    matches!(
        name,
        // Person
        "person.full"
            | "person.first"
            | "person.last"
            | "person.username"
            | "person.prefix"
            | "person.suffix"
            | "person.bio"
            | "person.avatar"
            | "person.gender"
            | "person.dob"
            | "person.age"
            | "person.ssn"
            // Contact & Web
            | "email"
            | "phone"
            | "phone.mobile"
            | "phone.landline"
            | "url"
            | "url.image"
            | "url.avatar"
            | "ipv4"
            | "ipv6"
            | "mac"
            // Address & Geo
            | "address.full"
            | "address.street"
            | "address.city"
            | "address.state"
            | "address.zip"
            | "address.country"
            | "geo.lat"
            | "geo.lng"
            | "geo.point"
            | "timezone"
            // Finance
            | "currency.usd"
            | "currency.eur"
            | "credit_card"
            | "credit_card.type"
            | "iban"
            | "swift"
            // Text
            | "text.word"
            | "text.sentence"
            | "text.paragraph"
            | "text.paragraphs"
            | "text.slug"
            | "text.markdown"
            | "text.html"
            | "text.lorem"
            // Commerce / Company / Job
            | "product.title"
            | "product.description"
            | "product.sku"
            | "sku"
            | "company.name"
            | "company.industry"
            | "company.catch_phrase"
            | "job.title"
            | "job.department"
            // Color / File / Hash / Id
            | "color.hex"
            | "color.rgb"
            | "color.name"
            | "file.name"
            | "file.extension"
            | "file.mime"
            | "hash.md5"
            | "hash.sha256"
            | "slug"
            | "code"
            // Accounting
            | "accounting.country"
            | "accounting.group"
            | "accounting.group_name"
            | "accounting.group_name_en"
            | "accounting.subgroup"
            | "accounting.subgroup_name"
            | "accounting.subgroup_name_en"
            | "accounting.account"
            | "accounting.account_name"
            | "accounting.account_name_en"
            | "accounting.account_full"
            | "accounting.account_full_name"
            // ERP
            | "erp.payment_term"
            | "erp.incoterm"
            | "erp.uom"
            | "erp.tax_rate"
            | "erp.account_type"
            // E-commerce
            | "ecommerce.order_status"
            | "ecommerce.payment_method"
            | "ecommerce.shipping_carrier"
            | "ecommerce.tracking_number"
            | "ecommerce.return_reason"
            | "ecommerce.discount_type"
            | "ecommerce.fulfillment_status"
            | "ecommerce.department"
            | "ecommerce.aisle"
            | "ecommerce.product_category"
            // Taxonomy
            | "taxonomy.naics_code"
            | "taxonomy.naics_description"
            | "taxonomy.isic_code"
            | "taxonomy.isic_description"
            | "taxonomy.sic_code"
            | "taxonomy.sic_description"
            | "taxonomy.unspsc_code"
            | "taxonomy.unspsc_description"
            | "taxonomy.hs_code"
            | "taxonomy.hs_description"
            | "taxonomy.mcc_code"
            | "taxonomy.mcc_description"
            | "taxonomy.cip_code"
            | "taxonomy.cip_description"
            | "taxonomy.isced_code"
            | "taxonomy.isced_description"
            | "taxonomy.elf_code"
            | "taxonomy.elf_description"
            | "taxonomy.lei_code"
            | "taxonomy.lei_name"
            | "taxonomy.cofog_code"
            | "taxonomy.cofog_description"
            | "taxonomy.cpv_code"
            | "taxonomy.cpv_description"
            | "taxonomy.dewey_code"
            | "taxonomy.dewey_description"
            | "taxonomy.atc_code"
            | "taxonomy.atc_description"
            | "taxonomy.mesh_code"
            | "taxonomy.mesh_description"
            | "taxonomy.unm49_code"
            | "taxonomy.unm49_name"
            | "taxonomy.iso3166_2_code"
            | "taxonomy.iso3166_2_name"
            | "taxonomy.swift_code"
            | "taxonomy.swift_bank"
            | "taxonomy.ncbi_code"
            | "taxonomy.ncbi_name"
            | "taxonomy.ipcc_code"
            | "taxonomy.ipcc_description"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FieldPath, Index, Rule, RuleExpression, RuleModifier};
    use crate::types::PrimitiveType;
    use crate::value::Value;

    struct MockCorpus {
        extra: Vec<String>,
    }

    impl CorpusProvider for MockCorpus {
        fn sample(
            &self,
            _semantic: &SemanticType,
            _rng: &mut dyn crate::ports::corpus::RngCore,
        ) -> Result<Value, DatjitError> {
            Ok(Value::String("x".into()))
        }
        fn available_locales(&self) -> Vec<String> {
            vec!["en-US".into()]
        }
        fn set_locale(&mut self, _locale: &str) -> Result<(), DatjitError> {
            Ok(())
        }
        fn has(&self, key: &str) -> bool {
            self.extra.iter().any(|k| k == key)
        }
    }

    #[test]
    fn test_missing_reference_target() {
        let mut doc = DdlDocument::new("test");
        let mut order = Entity::new("Order");
        order.fields.insert(
            "user".into(),
            Field::new(
                "user",
                TypeExpr::Reference(ReferenceType::BelongsTo {
                    target: "Missing".into(),
                    target_field: None,
                    optional: false,
                }),
            ),
        );
        doc.entities.insert("Order".into(), order);

        let err = validate_document(&doc, None).unwrap_err();
        assert!(err
            .to_string()
            .contains("reference target not found: Missing"));
    }

    #[test]
    fn test_unknown_semantic_vs_custom_corpus() {
        let mut doc = DdlDocument::new("test");
        let mut item = Entity::new("Item");
        item.fields.insert(
            "tag".into(),
            Field::new(
                "tag",
                TypeExpr::Semantic(SemanticType::new("custom", "tag")),
            ),
        );
        doc.entities.insert("Item".into(), item);

        assert!(validate_document(&doc, None).is_err());

        let corpus = MockCorpus {
            extra: vec!["custom.tag".into()],
        };
        assert!(validate_document(&doc, Some(&corpus)).is_ok());
    }

    #[test]
    fn test_alt_key_must_exist_and_be_unique() {
        let mut doc = DdlDocument::new("test");
        let mut user = Entity::new("User");
        user.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid))
                .with_decorators(vec![Decorator::Primary]),
        );
        user.fields.insert(
            "code".into(),
            Field::new("code", TypeExpr::Primitive(PrimitiveType::String(None))),
        );
        let mut order = Entity::new("Order");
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
        doc.entities.insert("User".into(), user);
        doc.entities.insert("Order".into(), order);

        // `code` is not @unique or @primary -> error
        let err = validate_document(&doc, None).unwrap_err();
        assert!(err.to_string().contains("must be @unique or @primary"));

        // Mark @unique -> passes
        doc.entities["User"].fields["code"]
            .decorators
            .push(Decorator::Unique);
        assert!(validate_document(&doc, None).is_ok());
    }

    #[test]
    fn test_reversed_after_day_range_and_null_rate_and_volume() {
        let mut doc = DdlDocument::new("test");
        let mut e = Entity::new("E");
        e.fields.insert(
            "a".into(),
            Field::new("a", TypeExpr::Primitive(PrimitiveType::Date)),
        );
        e.fields.insert(
            "b".into(),
            Field::new("b", TypeExpr::Primitive(PrimitiveType::Date)).with_decorators(vec![
                Decorator::After {
                    target: FieldPath::parse("a"),
                    day_range: Some((30, 10)),
                },
            ]),
        );
        doc.entities.insert("E".into(), e);
        assert!(validate_document(&doc, None).is_err());

        // Fix @after, break @null_rate
        doc.entities["E"].fields["b"].decorators = vec![Decorator::NullRate(1.5)];
        assert!(validate_document(&doc, None).is_err());

        // Fix @null_rate, break volume
        doc.entities["E"].fields["b"].decorators = vec![Decorator::NullRate(0.25)];
        doc.volume.insert("E".into(), VolumeSpec::Range(50, 10));
        assert!(validate_document(&doc, None).is_err());
    }

    #[test]
    fn test_manual_indexes_validation() {
        let mut doc = DdlDocument::new("test");
        let mut e = Entity::new("User");
        e.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid)),
        );
        e.indexes.push(Index {
            name: "bad_idx".into(),
            fields: vec!["nonexistent".into()],
            unique: false,
            where_clause: None,
            method: None,
            source: IndexSource::Manual,
        });
        doc.entities.insert("User".into(), e);
        assert!(validate_document(&doc, None).is_err());
    }

    #[test]
    fn test_malformed_rule_rejected() {
        let mut doc = DdlDocument::new("test");
        doc.entities.insert("User".into(), Entity::new("User"));
        doc.rules.push(Rule {
            expression: RuleExpression::Expr("User.age >=".into()),
            modifier: RuleModifier::Strict,
            message: None,
            raw_expr: Some("User.age >=".into()),
        });
        assert!(validate_document(&doc, None).is_err());
    }
}
