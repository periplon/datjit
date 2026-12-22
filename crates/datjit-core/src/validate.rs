//! Static document validation: catches authoring errors before generation.

use std::collections::{HashMap, HashSet};

use indexmap::{IndexMap, IndexSet};

use crate::error::DatjitError;
use crate::kinds::{kinds, Kind};
use crate::model::{
    DdlDocument, Decorator, Entity, Field, GenerationConfig, IndexSource, PatternKind, VolumeSpec,
};
use crate::normalize::{self, back_references, listed_entity};
use crate::ports::CorpusProvider;
use crate::render::{render_decorator, render_type};
use crate::types::{CompoundType, EnumRef, PrimitiveType, ReferenceType, SemanticType, TypeExpr};
use crate::util::join_some;
use crate::{arguments, lint, plan, references, stateful};

/// Run all static validation checks against `doc`.
///
/// Enforces:
/// 1. Ascending volume ranges (`lo <= hi`) and `@null_rate` within `[0.0, 1.0]`.
/// 2. Every `Reference` (recursively inside composites) targets a declared entity or `"self"`.
/// 3. Every `Named` type resolves to a `types:` entry or a non-empty `enums:` entry;
///    inline enums are non-empty; no reusable type necessarily contains itself.
/// 4. Every `Semantic` type is either a built-in semantic name or served by `corpus.has(name)`.
/// 5. Every alternate-key reference (`->Entity.col`) targets an existing column marked
///    `@unique`, `@primary`, or `@id`.
/// 6. Every `@after`/`@before` day range is ascending (`lo <= hi`).
/// 7. Every manual `_indexes` entry has a unique name, at least one field, and only output columns.
/// 8. Every stateful decorator (`@series`/`@walk`/`@chain`) passes [`stateful::validate_stateful`].
/// 9. Every name in a decorator, expression, rule, coherence group, trigger, `volume:` or
///    `tools:` entry exists, and every rule expression parses.
/// 10. Ranges, bounds, weights and probabilities are satisfiable.
/// 11. The entity reference graph is acyclic ([`plan::topological_sort`]), and so are the
///     fields of each entity and type ([`plan::field_order`]).
pub fn validate_document(
    doc: &DdlDocument,
    corpus: Option<&dyn CorpusProvider>,
) -> Result<(), DatjitError> {
    check_volumes(doc)?;
    check_null_rates(doc)?;

    let type_ctx = TypeCheckCtx { doc, corpus };
    for (ename, ent) in &doc.entities {
        for (fname, field) in &ent.fields {
            type_ctx.check_type_expr(&field.type_expr, ename, fname)?;
        }
    }
    for (tname, typedef) in &doc.types {
        if doc.enums.contains_key(tname) {
            return Err(DatjitError::validation(format!(
                "{tname} is declared in both types: and enums:"
            )));
        }
        for (fname, field) in &typedef.fields {
            type_ctx.check_type_expr(&field.type_expr, tname, fname)?;
        }
    }
    check_type_cycles(doc)?;

    check_primary_keys(doc)?;
    check_alt_key_refs(doc)?;
    check_date_offset_decorators(doc)?;
    for (ename, ent) in &doc.entities {
        check_indexes(ename, ent)?;
        crate::sql_fragment::check_index_sql(ename, ent)?;
    }
    stateful::validate_stateful(doc)?;

    references::check_references(doc)?;
    references::check_compared_dates(doc)?;
    check_name_placeholders(doc)?;
    arguments::check_arguments(doc)?;
    crate::sizes::check_value_sizes(doc)?;

    plan::topological_sort(doc)?;
    for (ename, ent) in &doc.entities {
        plan::field_order(ename, &ent.fields)?;
    }
    for (tname, typedef) in &doc.types {
        plan::field_order(tname, &typedef.fields)?;
    }

    Ok(())
}

/// Reject reusable types whose values would be infinite: a chain of plain or tuple fields
/// leading back to the type. Lists, maps, unions and nullable fields can end the chain.
fn check_type_cycles(doc: &DdlDocument) -> Result<(), DatjitError> {
    let contains: IndexMap<&str, IndexSet<&str>> = doc
        .types
        .iter()
        .map(|(name, typedef)| {
            let mut parts = IndexSet::new();
            let mut pending: Vec<&TypeExpr> =
                typedef.fields.values().map(|f| &f.type_expr).collect();
            while let Some(ty) = pending.pop() {
                match ty {
                    TypeExpr::Named(part) if doc.types.contains_key(part) => {
                        parts.insert(part.as_str());
                    }
                    TypeExpr::Compound(CompoundType::Tuple(elems)) => pending.extend(elems),
                    _ => {}
                }
            }
            (name.as_str(), parts)
        })
        .collect();

    let mut waiting: HashMap<&str, usize> = HashMap::new();
    let mut containers: HashMap<&str, Vec<&str>> = HashMap::new();
    for (name, parts) in &contains {
        waiting.insert(name, parts.len());
        for part in parts {
            containers.entry(part).or_default().push(name);
        }
    }
    let mut finite: HashSet<&str> = HashSet::new();
    let mut ready: Vec<&str> = contains.keys().copied().collect();
    ready.retain(|name| contains[name].is_empty());
    while let Some(part) = ready.pop() {
        finite.insert(part);
        for container in containers.get(part).into_iter().flatten() {
            if let Some(left) = waiting.get_mut(container) {
                *left -= 1;
                if *left == 0 {
                    ready.push(container);
                }
            }
        }
    }

    let mut path: IndexSet<&str> = IndexSet::new();
    let mut at = contains.keys().copied().find(|name| !finite.contains(name));
    while let Some(name) = at {
        let (start, is_new) = path.insert_full(name);
        if !is_new {
            let cycle: Vec<&str> = path.iter().skip(start).copied().chain([name]).collect();
            return Err(DatjitError::validation(format!(
                "types contain each other without end: {} (make one of the fields nullable or a list)",
                cycle.join(" -> ")
            )));
        }
        at = contains[name]
            .iter()
            .copied()
            .find(|part| !finite.contains(part));
    }
    Ok(())
}

/// Report parts of `doc` that are valid but do nothing: unknown decorators, documented
/// decorators and settings without an implementation, and references that need a choice.
/// The caller decides where to show the messages; none of them prevents generation.
pub fn lint_document(doc: &DdlDocument) -> Vec<String> {
    let mut places: IndexMap<String, Vec<String>> = IndexMap::new();
    let entities = doc.entities.iter().map(|(name, e)| (name, &e.fields));
    let types = doc.types.iter().map(|(name, t)| (name, &t.fields));
    for (owner, fields) in entities.chain(types) {
        for (fname, field) in fields {
            let inert = field.decorators.iter().filter_map(field_decorator_problem);
            let on_type = field
                .decorators
                .iter()
                .filter_map(|d| lint::inert_on_type(doc, field, d));
            for problem in inert.chain(on_type).chain(relation_problems(fields, field)) {
                places
                    .entry(problem)
                    .or_default()
                    .push(format!("{owner}.{fname}"));
            }
        }
    }
    for (name, entity) in &doc.entities {
        for problem in entity.meta.iter().filter_map(entity_decorator_problem) {
            places.entry(problem).or_default().push(name.clone());
        }
    }
    let mismatches = references::enum_mismatches(doc);
    for (problem, place) in mismatches.into_iter().chain(lint::unreliable_keys(doc)) {
        places.entry(problem).or_default().push(place);
    }
    let mut warnings: Vec<String> = places
        .into_iter()
        .map(|(problem, at)| {
            let shown = at.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
            match at.len() {
                0..=3 => format!("{problem} (on {shown})"),
                n => format!("{problem} (on {shown} and {} more)", n - 3),
            }
        })
        .collect();

    let defaults = GenerationConfig::default();
    let settings = [
        ("locales", doc.generation.locales.is_some()),
        ("id_format", doc.generation.id_format != defaults.id_format),
        (
            "date_format",
            doc.generation.date_format != defaults.date_format,
        ),
        (
            "currency_format",
            doc.generation.currency_format != defaults.currency_format,
        ),
    ];
    for (setting, _) in settings.iter().filter(|(_, is_set)| *is_set) {
        warnings.push(format!(
            "generation.{setting} is not implemented and has no effect"
        ));
    }

    let mut known = HashMap::new();
    for (name, entity) in &doc.entities {
        for (fname, field) in &entity.fields {
            let (Some(inverse), TypeExpr::Reference(reference)) =
                (&field.inverse_field, field.type_expr.unwrap_nullable())
            else {
                continue;
            };
            if field.is_inverse_named || normalize::is_named_after(inverse, name) {
                continue;
            }
            for target in reference.targets() {
                let candidates = known
                    .entry((target, name))
                    .or_insert_with(|| back_references(doc, target, name));
                if candidates.len() > 1 {
                    warnings.push(format!(
                        "{name}.{fname}: {target} refers to {name} through {}; using {inverse} \
                         (write [{target}.{inverse}] to choose it)",
                        join_some(&*candidates)
                    ));
                }
            }
        }
    }
    warnings
}

fn field_decorator_problem(decorator: &Decorator) -> Option<String> {
    let shown = render_decorator(decorator);
    let name = shown.split('(').next().unwrap_or_default();
    match decorator {
        Decorator::Custom { name, .. } => Some(lint::unknown_decorator(name)),
        Decorator::Domain(_)
        | Decorator::Cascade
        | Decorator::Restrict
        | Decorator::SetNull
        | Decorator::Eager
        | Decorator::Lazy
        | Decorator::Hidden
        | Decorator::Sensitive => Some(format!("{name} is not implemented and has no effect")),
        Decorator::Timestamps
        | Decorator::SoftDelete
        | Decorator::Versioned
        | Decorator::Cacheable(_)
        | Decorator::Paginated(_)
        | Decorator::Readonly
        | Decorator::NoDelete => Some(format!(
            "{name} belongs in _meta and has no effect on a field"
        )),
        _ => None,
    }
}

/// Decorators that tie a field to another one but cannot do so for this field.
fn relation_problems(fields: &IndexMap<String, Field>, field: &Field) -> Vec<String> {
    let mut problems = Vec::new();
    let computed = if stateful::is_stateful(field) {
        Some("a @series, @walk or @chain field")
    } else if field.is_derived() || field.is_computed() || field.is_default_chain() {
        Some("a computed field")
    } else {
        None
    };
    for decorator in &field.decorators {
        let name = match decorator {
            Decorator::After { .. } => "@after",
            Decorator::Before { .. } => "@before",
            Decorator::Within(..) => "@within",
            Decorator::From(sources) => {
                problems.extend(from_problem(fields, field, sources, computed));
                continue;
            }
            _ => continue,
        };
        if let Some(computed) = computed {
            problems.push(format!("{name} has no effect on {computed}"));
        }
    }
    problems
}

fn from_problem(
    fields: &IndexMap<String, Field>,
    field: &Field,
    sources: &[String],
    computed: Option<&str>,
) -> Option<String> {
    if let Some(computed) = computed {
        return Some(format!("@from has no effect on {computed}"));
    }
    for decorator in &field.decorators {
        let producer = match decorator {
            Decorator::Values(_) => "@values",
            Decorator::Llm { .. } => "@llm",
            Decorator::LlmValues { .. } => "@llm_values",
            Decorator::Pattern(PatternKind::Template(template))
                if ["{first}", "{last}"].iter().any(|p| template.contains(p)) =>
            {
                return None;
            }
            Decorator::Pattern(_) => "@pattern",
            _ => continue,
        };
        return Some(format!("@from has no effect together with {producer}"));
    }
    let types: Vec<&TypeExpr> = sources
        .iter()
        .filter_map(|name| Some(&fields.get(name)?.type_expr))
        .collect();
    let source = types.first()?;
    let is_known = types
        .iter()
        .any(|source| has_known_derivation(&field.type_expr, source));
    (!is_known).then(|| {
        format!(
            "@from has no known way to derive {} from {}, so the values are unrelated",
            render_type(field.type_expr.unwrap_nullable()),
            render_type(source.unwrap_nullable())
        )
    })
}

/// Whether the generator relates a `ty` value to a `source` value. This answers yes when it
/// depends on the values, such as text that may name a city or hold a number. The generator
/// asks this too before it derives a semantic type.
pub fn has_known_derivation(ty: &TypeExpr, source: &TypeExpr) -> bool {
    let (ty, source) = (ty.unwrap_nullable(), source.unwrap_nullable());
    if ty == source {
        return true;
    }
    if let (TypeExpr::Semantic(ty), TypeExpr::Semantic(source)) = (ty, source) {
        let name = source.full_name();
        // Nothing is known about the meaning of a corpus of the user.
        if is_builtin_semantic_name(&name) || source.namespace == "currency" {
            return has_semantic_derivation(ty, &name);
        }
    }
    let from = kinds(source);
    let from_any = |allowed: &[Kind]| from.iter().any(|kind| allowed.contains(kind));
    let is_free_text =
        from_any(&[Kind::Text, Kind::Untyped]) || matches!(source, TypeExpr::Named(_));
    let is_text = is_free_text || matches!(source, TypeExpr::Enum(_));
    match ty {
        TypeExpr::Semantic(semantic) => match semantic.full_name().as_str() {
            "email" | "slug" | "person.username" => true,
            // The labels of an enum are categories such as a gender, not names.
            "person.full" | "person.first" | "person.last" | "credit_card.type" => is_free_text,
            "phone" | "phone.mobile" | "phone.landline" | "timezone" | "address.city"
            | "address.state" | "address.zip" | "address.country" | "address.full" => is_text,
            "person.age" => from_any(&[Kind::Date]),
            _ if semantic.namespace == "currency" => is_text || from_any(&[Kind::Number]),
            _ => false,
        },
        TypeExpr::Primitive(primitive) => match primitive {
            PrimitiveType::String(_) | PrimitiveType::Any | PrimitiveType::Json => true,
            PrimitiveType::Int(_) => is_text || from_any(&[Kind::Number, Kind::Date]),
            PrimitiveType::Float(_) | PrimitiveType::Decimal(..) => {
                is_text || from_any(&[Kind::Number])
            }
            PrimitiveType::Date | PrimitiveType::DateTime | PrimitiveType::Time => {
                is_text || from_any(&[Kind::Date, Kind::Time])
            }
            _ => is_text,
        },
        TypeExpr::Enum(EnumRef::Inline(_)) => true,
        _ => false,
    }
}

/// [`has_known_derivation`] between two built-in semantic types.
fn has_semantic_derivation(ty: &SemanticType, source: &str) -> bool {
    match ty.full_name().as_str() {
        "slug" => true,
        "email" | "person.username" => matches!(
            source,
            "person.full"
                | "person.first"
                | "person.last"
                | "person.username"
                | "email"
                | "slug"
                | "text.slug"
                | "company.name"
        ),
        "person.full" => matches!(source, "person.first" | "person.last"),
        "person.first" | "person.last" => source == "person.full",
        "person.age" => source == "person.dob",
        "phone" | "phone.mobile" | "phone.landline" | "timezone" | "address.country" => matches!(
            source,
            "address.full" | "address.city" | "address.state" | "address.country" | "timezone"
        ),
        "address.state" | "address.city" | "address.zip" | "address.full" => {
            matches!(source, "address.full" | "address.city" | "timezone")
        }
        "credit_card.type" => source == "credit_card",
        _ => ty.namespace == "currency" && source.starts_with("currency"),
    }
}

fn entity_decorator_problem(decorator: &Decorator) -> Option<String> {
    let shown = render_decorator(decorator);
    let name = shown.split('(').next().unwrap_or_default();
    match decorator {
        Decorator::Custom { name, .. } => Some(lint::unknown_decorator(name)),
        Decorator::Cacheable(_) => Some(format!("{name} is not implemented and has no effect")),
        Decorator::Timestamps
        | Decorator::SoftDelete
        | Decorator::Versioned
        | Decorator::Paginated(_)
        | Decorator::Readonly
        | Decorator::Immutable
        | Decorator::NoDelete
        | Decorator::Dirty { .. }
        | Decorator::Llm { .. } => None,
        _ => Some(format!("{name} has no effect in _meta")),
    }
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

/// What lets the values of `field` be null, if anything does.
pub fn null_cause(field: &Field) -> Option<&'static str> {
    let nullable_type = matches!(
        &field.type_expr,
        TypeExpr::Compound(CompoundType::Nullable(_)) | TypeExpr::Primitive(PrimitiveType::Null)
    ) || matches!(&field.type_expr, TypeExpr::Reference(r) if r.is_optional());
    if nullable_type {
        Some("a nullable type")
    } else if field.is_optional() {
        Some("@optional")
    } else {
        field
            .decorators
            .iter()
            .any(|d| matches!(d, Decorator::NullRate(rate) if *rate > 0.0))
            .then_some("@null_rate")
    }
}

/// Primary keys are emitted as `NOT NULL`, so nothing on the field may make it null.
fn check_primary_keys(doc: &DdlDocument) -> Result<(), DatjitError> {
    for (ename, ent) in &doc.entities {
        for (fname, field) in ent.fields.iter().filter(|(_, f)| f.is_primary()) {
            if let Some(cause) = null_cause(field) {
                return Err(DatjitError::validation_field(
                    ename,
                    fname,
                    format!("primary key cannot be null, but the field has {cause}"),
                ));
            }
        }
    }
    Ok(())
}

/// `{first}` and `{last}` in a `@pattern` template are taken from the `@from` source.
fn check_name_placeholders(doc: &DdlDocument) -> Result<(), DatjitError> {
    let entities = doc.entities.iter().map(|(name, e)| (name, &e.fields));
    let types = doc.types.iter().map(|(name, t)| (name, &t.fields));
    for (owner, fields) in entities.chain(types) {
        for (fname, field) in fields {
            let has_source = field
                .decorators
                .iter()
                .any(|d| matches!(d, Decorator::From(sources) if !sources.is_empty()));
            let needs_source = field.decorators.iter().any(|d| {
                matches!(d, Decorator::Pattern(PatternKind::Template(t))
                    if t.contains("{first}") || t.contains("{last}"))
            });
            if needs_source && !has_source {
                return Err(DatjitError::validation_field(
                    owner,
                    fname,
                    "@pattern placeholders {first} and {last} need @from(name) on the same field",
                ));
            }
        }
    }
    Ok(())
}

struct TypeCheckCtx<'a> {
    doc: &'a DdlDocument,
    corpus: Option<&'a dyn CorpusProvider>,
}

impl TypeCheckCtx<'_> {
    fn check_type_expr(&self, ty: &TypeExpr, entity: &str, field: &str) -> Result<(), DatjitError> {
        match ty {
            TypeExpr::Reference(ref_type) => {
                if matches!(ref_type, ReferenceType::SelfRef { .. })
                    && !self.doc.entities.contains_key(entity)
                {
                    return Err(DatjitError::validation_field(
                        entity,
                        field,
                        "->self needs an entity; name the target entity inside types:",
                    ));
                }
                for target in ref_type.targets() {
                    if target != "self" && !self.doc.entities.contains_key(target) {
                        return Err(DatjitError::validation_field(
                            entity,
                            field,
                            format!("reference target not found: {target}"),
                        ));
                    }
                }
            }
            TypeExpr::Named(name) => {
                if self.doc.types.contains_key(name) {
                    return Ok(());
                }
                if let Some(enum_def) = self.doc.enums.get(name) {
                    if enum_def.variants.is_empty() {
                        return Err(DatjitError::validation_field(
                            entity,
                            field,
                            format!("enum {name} has no variants"),
                        ));
                    }
                    return Ok(());
                }
                let message = if self.doc.entities.contains_key(name) {
                    format!("{name} is an entity: write ->{name} to reference it")
                } else {
                    format!("named type not found: {name}")
                };
                return Err(DatjitError::validation_field(entity, field, message));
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
                let Some(enum_def) = self.doc.enums.get(name) else {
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
            TypeExpr::Compound(_) if listed_entity(self.doc, ty).is_some() => {
                let (target, named) = listed_entity(self.doc, ty).unwrap_or_default();
                let problem = match named {
                    Some(name) => format!(
                        "[{target}.{name}] needs a field {name} of type ->{entity} on {target}"
                    ),
                    None => format!(
                        "[{target}] is the reverse side of a reference, but {target} has no field \
                         of type ->{entity}; use ->[{target}] for a list of references"
                    ),
                };
                return Err(DatjitError::validation_field(entity, field, problem));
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
            TypeExpr::Primitive(primitive) => {
                let problem = match primitive {
                    PrimitiveType::Int(Some(bits)) if !matches!(bits, 8 | 16 | 32 | 64) => {
                        Some(format!("int({bits}): width must be 8, 16, 32 or 64"))
                    }
                    PrimitiveType::Float(Some(bits)) if !matches!(bits, 32 | 64) => {
                        Some(format!("float({bits}): width must be 32 or 64"))
                    }
                    PrimitiveType::Decimal(precision, scale) if *precision == 0 || scale > precision => {
                        Some(format!(
                            "decimal({precision}, {scale}): precision must be at least 1 and not less than scale"
                        ))
                    }
                    PrimitiveType::String(Some(0)) | PrimitiveType::Bytes(Some(0)) => {
                        Some("maximum length must be at least 1".to_string())
                    }
                    _ => None,
                };
                if let Some(message) = problem {
                    return Err(DatjitError::validation_field(entity, field, message));
                }
            }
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

    let entities = doc.entities.iter().map(|(name, e)| (name, &e.fields));
    let types = doc.types.iter().map(|(name, t)| (name, &t.fields));
    for (ename, fields) in entities.chain(types) {
        for (fname, field) in fields {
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
            let problem = if !entity.has_column(field) {
                "unknown field"
            } else if entity.fields.get(field).is_some_and(Field::is_internal) {
                "@internal field"
            } else {
                continue;
            };
            return Err(DatjitError::validation_field(
                ename,
                field,
                format!("index {}: {problem} {field}", idx.name),
            ));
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

pub(crate) fn is_builtin_semantic_name(name: &str) -> bool {
    BUILTIN_SEMANTIC_TYPES.contains(&name)
}

/// The semantic types that need no corpus of the user.
pub const BUILTIN_SEMANTIC_TYPES: &[&str] = &[
    // Person
    "person.full",
    "person.first",
    "person.last",
    "person.username",
    "person.prefix",
    "person.suffix",
    "person.bio",
    "person.avatar",
    "person.gender",
    "person.dob",
    "person.age",
    "person.ssn",
    // Contact & Web
    "email",
    "phone",
    "phone.mobile",
    "phone.landline",
    "url",
    "url.image",
    "url.avatar",
    "ipv4",
    "ipv6",
    "mac",
    // Address & Geo
    "address.full",
    "address.street",
    "address.city",
    "address.state",
    "address.zip",
    "address.country",
    "geo.lat",
    "geo.lng",
    "geo.point",
    "timezone",
    // Finance
    "currency.usd",
    "currency.eur",
    "credit_card",
    "credit_card.type",
    "iban",
    "swift",
    // Text
    "text.word",
    "text.sentence",
    "text.paragraph",
    "text.paragraphs",
    "text.slug",
    "text.markdown",
    "text.html",
    "text.lorem",
    // Commerce / Company / Job
    "product.title",
    "product.description",
    "product.sku",
    "sku",
    "company.name",
    "company.industry",
    "company.catch_phrase",
    "job.title",
    "job.department",
    // Color / File / Hash / Id
    "color.hex",
    "color.rgb",
    "color.name",
    "file.name",
    "file.extension",
    "file.mime",
    "hash.md5",
    "hash.sha256",
    "slug",
    "code",
    // Accounting
    "accounting.country",
    "accounting.group",
    "accounting.group_name",
    "accounting.group_name_en",
    "accounting.subgroup",
    "accounting.subgroup_name",
    "accounting.subgroup_name_en",
    "accounting.account",
    "accounting.account_name",
    "accounting.account_name_en",
    "accounting.account_full",
    "accounting.account_full_name",
    // ERP
    "erp.payment_term",
    "erp.incoterm",
    "erp.uom",
    "erp.tax_rate",
    "erp.account_type",
    // E-commerce
    "ecommerce.order_status",
    "ecommerce.payment_method",
    "ecommerce.shipping_carrier",
    "ecommerce.tracking_number",
    "ecommerce.return_reason",
    "ecommerce.discount_type",
    "ecommerce.fulfillment_status",
    "ecommerce.department",
    "ecommerce.aisle",
    "ecommerce.product_category",
    // Taxonomy
    "taxonomy.naics_code",
    "taxonomy.naics_description",
    "taxonomy.isic_code",
    "taxonomy.isic_description",
    "taxonomy.sic_code",
    "taxonomy.sic_description",
    "taxonomy.unspsc_code",
    "taxonomy.unspsc_description",
    "taxonomy.hs_code",
    "taxonomy.hs_description",
    "taxonomy.mcc_code",
    "taxonomy.mcc_description",
    "taxonomy.cip_code",
    "taxonomy.cip_description",
    "taxonomy.isced_code",
    "taxonomy.isced_description",
    "taxonomy.elf_code",
    "taxonomy.elf_description",
    "taxonomy.lei_code",
    "taxonomy.lei_name",
    "taxonomy.cofog_code",
    "taxonomy.cofog_description",
    "taxonomy.cpv_code",
    "taxonomy.cpv_description",
    "taxonomy.dewey_code",
    "taxonomy.dewey_description",
    "taxonomy.atc_code",
    "taxonomy.atc_description",
    "taxonomy.mesh_code",
    "taxonomy.mesh_description",
    "taxonomy.unm49_code",
    "taxonomy.unm49_name",
    "taxonomy.iso3166_2_code",
    "taxonomy.iso3166_2_name",
    "taxonomy.swift_code",
    "taxonomy.swift_bank",
    "taxonomy.ncbi_code",
    "taxonomy.ncbi_name",
    "taxonomy.ipcc_code",
    "taxonomy.ipcc_description",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FieldPath, Index, Rule, RuleExpression, RuleModifier};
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
    fn test_primary_key_cannot_be_null() {
        let uuid = TypeExpr::Primitive(PrimitiveType::Uuid);
        let nullable = TypeExpr::Compound(CompoundType::Nullable(Box::new(uuid.clone())));
        let check = |ty: &TypeExpr, extra: Vec<Decorator>| {
            let mut decorators = vec![Decorator::Primary];
            decorators.extend(extra);
            let mut entity = Entity::new("User");
            entity.fields.insert(
                "id".into(),
                Field::new("id", ty.clone()).with_decorators(decorators),
            );
            let mut doc = DdlDocument::new("test");
            doc.entities.insert("User".into(), entity);
            validate_document(&doc, None)
        };
        assert!(check(&nullable, vec![]).is_err());
        assert!(check(&uuid, vec![Decorator::NullRate(0.1)]).is_err());
        assert!(check(&uuid, vec![Decorator::Optional]).is_err());
        assert!(check(&uuid, vec![Decorator::NullRate(0.0)]).is_ok());
    }

    #[test]
    fn test_name_placeholders_need_a_source() {
        let email = |decorators| {
            let mut entity = Entity::new("User");
            entity.fields.insert(
                "name".into(),
                Field::new("name", TypeExpr::Primitive(PrimitiveType::String(None))),
            );
            entity.fields.insert(
                "email".into(),
                Field::new("email", TypeExpr::Semantic(SemanticType::new("email", "")))
                    .with_decorators(decorators),
            );
            let mut doc = DdlDocument::new("test");
            doc.entities.insert("User".into(), entity);
            validate_document(&doc, None)
        };
        let pattern = Decorator::Pattern(PatternKind::parse("{first}.{last}@x.com").unwrap());
        let err = email(vec![pattern.clone()]).unwrap_err().to_string();
        assert!(err.contains("User.email") && err.contains("@from"), "{err}");
        assert!(email(vec![Decorator::From(vec!["name".into()]), pattern]).is_ok());
    }

    fn typedef(name: &str, fields: Vec<(&str, TypeExpr)>) -> crate::model::TypeDef {
        crate::model::TypeDef {
            name: name.into(),
            fields: fields
                .into_iter()
                .map(|(f, ty)| (f.to_string(), Field::new(f, ty)))
                .collect(),
        }
    }

    #[test]
    fn test_endless_types_rejected() {
        let named = |n: &str| TypeExpr::Named(n.into());
        let list = |ty| TypeExpr::Compound(CompoundType::List(Box::new(ty)));
        let mut doc = DdlDocument::new("test");
        doc.types
            .insert("A".into(), typedef("A", vec![("b", named("B"))]));
        doc.types
            .insert("B".into(), typedef("B", vec![("a", named("A"))]));
        let err = validate_document(&doc, None).unwrap_err().to_string();
        assert!(err.contains("A -> B -> A"), "{err}");
        doc.types
            .insert("B".into(), typedef("B", vec![("a", list(named("A")))]));
        assert!(validate_document(&doc, None).is_ok());
    }

    #[test]
    fn test_references_in_types_are_checked() {
        let to = |target: &str, column: Option<&str>| {
            TypeExpr::Reference(ReferenceType::BelongsTo {
                target: target.into(),
                target_field: column.map(String::from),
                optional: false,
            })
        };
        let check = |ty| {
            let mut doc = DdlDocument::new("test");
            let mut user = Entity::new("User");
            let id = Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid));
            user.fields
                .insert("id".into(), id.with_decorators(vec![Decorator::Primary]));
            doc.entities.insert("User".into(), user);
            doc.types
                .insert("Own".into(), typedef("Own", vec![("owner", ty)]));
            validate_document(&doc, None)
        };
        assert!(check(to("User", None)).is_ok());
        assert!(check(to("User", Some("id"))).is_ok());
        assert!(check(to("User", Some("nope"))).is_err());
        assert!(check(to("Own", None)).is_err());
        assert!(check(TypeExpr::Reference(ReferenceType::SelfRef {
            target_field: None,
            optional: true
        }))
        .is_err());
    }

    #[test]
    fn test_invalid_type_parameters() {
        for (primitive, ok) in [
            (PrimitiveType::Int(Some(7)), false),
            (PrimitiveType::Int(Some(32)), true),
            (PrimitiveType::Float(Some(16)), false),
            (PrimitiveType::Decimal(2, 10), false),
            (PrimitiveType::Decimal(10, 2), true),
            (PrimitiveType::String(Some(0)), false),
            (PrimitiveType::Bytes(Some(1)), true),
        ] {
            let mut doc = DdlDocument::new("test");
            let field = ("f", TypeExpr::Primitive(primitive.clone()));
            doc.types.insert("T".into(), typedef("T", vec![field]));
            assert_eq!(validate_document(&doc, None).is_ok(), ok, "{primitive:?}");
        }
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
