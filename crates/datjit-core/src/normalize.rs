//! Idempotent document normalization passes:
//! 1. Polymorphic reference discriminator injection (entities + reusable `types:`).
//! 2. Reverse has-many fields (`posts: [Post]`) linked to the reference on the target.
//! 3. Bare words in `in [...]` lists that name no field become string literals.
//! 4. Inferred index derivation (after discriminators exist; manual always wins).

use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;

use crate::expr::{
    decorator_expressions_mut, parse_expr, render_expr, resolve_bare_words, split_if_then,
};
use crate::model::{
    DdlDocument, Decorator, Entity, Field, Index, IndexSource, Rule, RuleExpression,
};
use crate::references::SEQ;
use crate::rules::RuleScope;
use crate::types::{CompoundType, PrimitiveType, ReferenceType, TypeExpr};
use crate::validate::is_builtin_semantic_name;

/// Run all document normalization passes in canonical order.
///
/// This function is idempotent: calling it multiple times on the same
/// `DdlDocument` produces an identical document.
pub fn normalize_document(doc: &mut DdlDocument) {
    normalize_polymorphic_references(doc);
    normalize_reverse_references(doc);
    normalize_bare_words(doc);
    normalize_indexes(doc);
}

/// Turn `posts: [Post]`, where `Post` is an entity holding a reference back to this one,
/// into a `HasMany` reference with [`Field::inverse_field`] set. A list of an entity without
/// such a reference is left alone and reported by `validate_document`.
pub fn normalize_reverse_references(doc: &mut DdlDocument) {
    let mut links: Vec<(usize, usize, String, String, bool)> = Vec::new();
    let mut inverses: HashMap<(&str, &str), Vec<&str>> = HashMap::new();
    for (e, (owner, entity)) in doc.entities.iter().enumerate() {
        for (f, field) in entity.fields.values().enumerate() {
            let Some((target, named)) = listed_entity(doc, &field.type_expr) else {
                continue;
            };
            let candidates = inverses
                .entry((target, owner))
                .or_insert_with(|| back_references(doc, target, owner));
            let inverse = match named {
                None => candidates.first().copied(),
                Some(name) if refers_to(doc, target, name, owner) => Some(name),
                Some(_) => None,
            };
            if let Some(inverse) = inverse {
                let is_named = named.is_some();
                links.push((e, f, target.into(), inverse.into(), is_named));
            }
        }
    }
    for (e, f, target, inverse, is_named) in links {
        if let Some((_, field)) = doc.entities[e].fields.get_index_mut(f) {
            let has_many = TypeExpr::Reference(ReferenceType::HasMany {
                target,
                target_field: None,
            });
            field.type_expr = match &field.type_expr {
                TypeExpr::Compound(CompoundType::Nullable(_)) => {
                    TypeExpr::Compound(CompoundType::Nullable(Box::new(has_many)))
                }
                _ => has_many,
            };
            field.inverse_field = Some(inverse);
            field.is_inverse_named = is_named;
        }
    }
}

/// The entity named by a `[Entity]`, `[Entity]?` or `[Entity.field]` type, and the field.
pub(crate) fn listed_entity<'a>(
    doc: &DdlDocument,
    ty: &'a TypeExpr,
) -> Option<(&'a str, Option<&'a str>)> {
    let TypeExpr::Compound(CompoundType::List(item)) = ty.unwrap_nullable() else {
        return None;
    };
    let (name, field) = match item.as_ref() {
        TypeExpr::Named(name) => match name.split_once('.') {
            Some((name, field)) => (name, Some(field)),
            None => (name.as_str(), None),
        },
        TypeExpr::Semantic(ty)
            if ty.params.is_empty() && !is_builtin_semantic_name(&ty.full_name()) =>
        {
            (ty.namespace.as_str(), Some(ty.tag.as_str()))
        }
        _ => return None,
    };
    let is_entity = doc.entities.contains_key(name)
        && !doc.types.contains_key(name)
        && !doc.enums.contains_key(name);
    is_entity.then_some((name, field))
}

/// Fields of `target` that reference `owner`: one named after `owner` (`user` for
/// `User`) first, then in declaration order.
pub(crate) fn back_references<'a>(doc: &'a DdlDocument, target: &str, owner: &str) -> Vec<&'a str> {
    let Some(entity) = doc.entities.get(target) else {
        return Vec::new();
    };
    let mut names: Vec<&str> = entity
        .fields
        .values()
        .filter(|field| is_reference_to(field, target, owner))
        .map(|field| field.name.as_str())
        .collect();
    names.sort_by_cached_key(|name| !is_named_after(name, owner));
    names
}

/// Whether a reference called `field` is named after the entity `owner`.
pub(crate) fn is_named_after(field: &str, owner: &str) -> bool {
    let plain = |name: &str| name.replace('_', "").to_ascii_lowercase();
    plain(field) == plain(owner)
}

fn refers_to(doc: &DdlDocument, target: &str, field: &str, owner: &str) -> bool {
    let entity = doc.entities.get(target);
    let field = entity.and_then(|e| e.fields.get(field));
    field.is_some_and(|field| is_reference_to(field, target, owner))
}

/// Whether `field`, which `holder` declares, refers to one row of `owner`.
fn is_reference_to(field: &Field, holder: &str, owner: &str) -> bool {
    match field.type_expr.unwrap_nullable() {
        TypeExpr::Reference(ReferenceType::BelongsTo { target, .. }) => target == owner,
        TypeExpr::Reference(ReferenceType::SelfRef { .. }) => holder == owner,
        _ => false,
    }
}

/// Resolve bare words in `in [...]` lists of every field expression and rule, so that all
/// evaluators see string literals.
pub fn normalize_bare_words(doc: &mut DdlDocument) {
    for entity in doc.entities.values_mut() {
        let columns: HashSet<String> = entity
            .fields
            .keys()
            .cloned()
            .chain(entity.implicit_columns().into_iter().map(String::from))
            .chain([SEQ.to_string()])
            .collect();
        resolve_field_bare_words(&mut entity.fields, &columns);
    }
    for typedef in doc.types.values_mut() {
        let columns = typedef.fields.keys().cloned().collect();
        resolve_field_bare_words(&mut typedef.fields, &columns);
    }

    let mut rules = std::mem::take(&mut doc.rules);
    let scope = RuleScope::new(doc);
    for rule in &mut rules {
        resolve_rule_bare_words(rule, doc, &scope);
    }
    doc.rules = rules;
}

fn resolve_field_bare_words(fields: &mut IndexMap<String, Field>, columns: &HashSet<String>) {
    for decorator in fields.values_mut().flat_map(|f| &mut f.decorators) {
        for expr in decorator_expressions_mut(decorator) {
            resolve_bare_words(expr, &|word| columns.contains(word));
        }
    }
}

fn resolve_rule_bare_words(rule: &mut Rule, doc: &DdlDocument, scope: &RuleScope) {
    if let RuleExpression::CrossRow { entity, check, .. } = &mut rule.expression {
        let entity = doc.entities.get(entity.as_str());
        resolve_bare_words(check, &|word| entity.is_some_and(|e| e.has_column(word)));
        return;
    }
    let (Some(source), Some(Ok(mut condition))) = (rule.expr_string(), rule.condition()) else {
        return;
    };
    // The rule's scope follows from everything except the words being resolved.
    if !resolve_bare_words(&mut condition, &|_| false) {
        return;
    }
    let targets = scope.targets(&condition);
    let is_field = |word: &str| {
        let mut owners = scope.owners(word).iter();
        owners.any(|i| {
            let owner = doc.entities.get_index(*i);
            targets.is_empty() || owner.is_some_and(|(name, _)| targets.contains(name))
        })
    };
    let resolve = |part: &str| {
        let mut expr = parse_expr(part).ok()?;
        let changed = resolve_bare_words(&mut expr, &is_field);
        Some(if changed {
            (render_expr(&expr), true)
        } else {
            (part.to_string(), false)
        })
    };
    let resolved = match split_if_then(&source) {
        Some((cond, then)) => match (resolve(cond), resolve(then)) {
            (Some((cond, a)), Some((then, b))) => Some((format!("if {cond} then {then}"), a || b)),
            _ => None,
        },
        None => resolve(&source),
    };
    if let Some((resolved, true)) = resolved {
        rule.expression = RuleExpression::Expr(resolved.clone());
        rule.raw_expr = Some(resolved);
    }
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
    let needs_companion = |f: &Field| {
        f.discriminator.is_none()
            && f.discriminator_for.is_none()
            && is_polymorphic_reference(&f.type_expr)
    };
    if !fields.values().any(needs_companion) {
        return;
    }
    let mut taken: HashSet<String> = fields.keys().cloned().collect();
    for (name, mut field) in std::mem::take(fields) {
        if !needs_companion(&field) {
            fields.insert(name, field);
            continue;
        }

        let companion = free_discriminator_name(&taken, &name);
        taken.insert(companion.clone());
        field.discriminator = Some(companion.clone());
        fields.insert(name.clone(), field);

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
            inverse_field: None,
            is_inverse_named: false,
        };

        fields.insert(companion, disc_field);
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

fn free_discriminator_name(taken: &HashSet<String>, source: &str) -> String {
    let base = format!("{source}_type");
    if !taken.contains(&base) {
        return base;
    }
    let mut suffix = 2usize;
    loop {
        let cand = format!("{base}_{suffix}");
        if !taken.contains(&cand) {
            return cand;
        }
        suffix += 1;
    }
}

/// Augment each entity with index definitions derived from its fields (polymorphic
/// references, single references, `@unique` and `@index` fields), appended after any
/// indexes declared in `_indexes`. Those of `@index` fields count as manual too.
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
    let mut names = IndexNames {
        taken: entity.indexes.iter().map(|idx| idx.name.clone()).collect(),
        next: HashMap::new(),
    };
    let served = entity.indexes.iter().filter_map(lookup_field);
    let mut served: HashSet<String> = served.map(String::from).collect();

    let field_names: Vec<String> = entity.fields.keys().cloned().collect();
    for name in field_names {
        let Some(field) = entity.fields.get(&name) else {
            continue;
        };

        // Discriminator fields are covered by their source polymorphic reference's
        // composite index; primary keys are assumed PK-indexed.
        // `@internal` fields are not columns of the output.
        if field.discriminator_for.is_some() || field.is_primary() || field.is_internal() {
            continue;
        }

        // `@index` asks for the index itself, so it counts as declared by hand unless a
        // declared index already serves lookups on the field.
        let requested = field.decorators.contains(&Decorator::Index) && !served.contains(&name);

        let (suffix, fields, unique) = if let Some(disc) = &field.discriminator {
            ("", vec![name.clone(), disc.clone()], false)
        } else if is_single_reference_type(&field.type_expr) {
            ("", vec![name.clone()], false)
        } else if field.decorators.contains(&Decorator::Unique) {
            ("_uniq", vec![name.clone()], true)
        } else if requested && field.inverse_field.is_none() {
            ("", vec![name.clone()], false)
        } else {
            continue;
        };
        let base = format!("idx_{}_{}{suffix}", entity.name, field.name).to_lowercase();
        let candidate = Index {
            name: if requested { names.free(base) } else { base },
            fields,
            unique,
            where_clause: None,
            method: None,
            source: if requested {
                IndexSource::Manual
            } else {
                IndexSource::Inferred
            },
        };

        let key = index_field_key(&candidate.fields);
        if seen.insert(key) {
            names.taken.insert(candidate.name.clone());
            served.extend(lookup_field(&candidate).map(String::from));
            entity.indexes.push(candidate);
        }
    }
}

/// The field that `idx` can look up alone: the first one of a whole-table B-tree.
fn lookup_field(idx: &Index) -> Option<&str> {
    let btree = idx
        .method
        .as_deref()
        .is_none_or(|m| m.trim().is_empty() || m.trim().eq_ignore_ascii_case("btree"));
    let first = idx.fields.first().map(String::as_str);
    first.filter(|_| btree && idx.where_clause.is_none())
}

/// The index names of an entity, and the suffix that the next index of each name gets.
struct IndexNames {
    taken: HashSet<String>,
    next: HashMap<String, usize>,
}

impl IndexNames {
    /// `base`, or `base_2`, `base_3`, ... if the entity already has an index of that name.
    fn free(&mut self, base: String) -> String {
        if !self.taken.contains(&base) {
            return base;
        }
        let suffix = self.next.entry(base.clone()).or_insert(2);
        loop {
            let name = format!("{base}_{suffix}");
            *suffix += 1;
            if !self.taken.contains(&name) {
                return name;
            }
        }
    }
}

/// Order-sensitive, NUL-joined dedup key for an index field list so distinct
/// field lists cannot alias.
fn index_field_key(fields: &[String]) -> String {
    fields.join("\0")
}

/// Report whether `ty` holds one foreign key (optionally wrapped in `Nullable`).
pub(crate) fn is_single_reference_type(ty: &TypeExpr) -> bool {
    matches!(
        ty.unwrap_nullable(),
        TypeExpr::Reference(ReferenceType::BelongsTo { .. } | ReferenceType::SelfRef { .. })
    )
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
    fn test_index_decorator_declares_an_index() {
        let int = || TypeExpr::Primitive(PrimitiveType::Int(None));
        let index = |name: &str, fields: &[&str], where_clause: Option<&str>| Index {
            name: name.into(),
            fields: fields.iter().map(|f| f.to_string()).collect(),
            unique: false,
            where_clause: where_clause.map(String::from),
            method: None,
            source: IndexSource::Manual,
        };
        let mut e = Entity::new("Item");
        let mut add = |name: &str, ty: TypeExpr, decorators: Vec<Decorator>| {
            let field = Field::new(name, ty).with_decorators(decorators);
            e.fields.insert(name.into(), field);
        };
        add("id", int(), vec![Decorator::Primary, Decorator::Index]);
        add("plain", int(), vec![Decorator::Index]);
        add("secret", int(), vec![Decorator::Index, Decorator::Internal]);
        add("covered", int(), vec![Decorator::Index]);
        add("partial", int(), vec![Decorator::Index]);
        add("code", int(), vec![Decorator::Unique, Decorator::Index]);
        add("owner", belongs_to("User"), vec![Decorator::Index]);
        add("other", belongs_to("User"), vec![]);
        add("children", int(), vec![Decorator::Index]);
        e.fields["children"].inverse_field = Some("parent".into());
        e.indexes = vec![
            index("by_covered", &["covered", "plain"], None),
            index("idx_item_plain", &["partial", "code"], Some("code > 1")),
        ];
        let mut doc = DdlDocument::new("test");
        doc.entities.insert("Item".into(), e);

        normalize_document(&mut doc);

        let derived: Vec<(&str, bool, IndexSource)> = doc.entities["Item"].indexes[2..]
            .iter()
            .map(|i| (i.name.as_str(), i.unique, i.source))
            .collect();
        assert_eq!(
            derived,
            vec![
                ("idx_item_plain_2", false, IndexSource::Manual),
                ("idx_item_partial", false, IndexSource::Manual),
                ("idx_item_code_uniq", true, IndexSource::Manual),
                ("idx_item_owner", false, IndexSource::Manual),
                ("idx_item_other", false, IndexSource::Inferred),
            ]
        );

        let snapshot = doc.clone();
        normalize_document(&mut doc);
        assert_eq!(doc, snapshot);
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
