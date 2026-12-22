//! Single-field generation. A value comes from a value-producing decorator (`@pattern`,
//! `@llm`, `@llm_values`, `@values`) or from the declared type (numbers and dates within
//! their bounds and `@dist`, enums, corpus types, references, `types:`, lists), is shaped
//! by the remaining decorators, and is converted to the declared type last.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use indexmap::IndexMap;
use rand::Rng;

use datjit_core::arguments::text_length_bounds;
use datjit_core::error::DatjitError;
use datjit_core::model::decorator::{list_len, CountSpec, Decorator, Distribution, PatternKind};
use datjit_core::model::entity::{Entity, Field};
use datjit_core::model::{DdlDocument, NullStrategy, TypeDef};
use datjit_core::ports::GenerationProfile;
use datjit_core::regex_subset::{parse_regex, template_regex};
use datjit_core::types::*;
use datjit_core::util::strip_quotes;
use datjit_core::value::Value;

use crate::context::GenerationContext;
use crate::decorator_apply::{
    apply_bounds, apply_decorators_at, coerce, default_value, parse_typed_literal,
};
use crate::distribution::{sample_weighted_index, WeightedIndex};
use crate::engine::generate_single_row_field;
use crate::interval::{declared_interval, discrete_error, field_error, sample_bounded, Unit};
use crate::llm::{
    find_entity_llm, generate_llm_value, generate_llm_values, should_inherit_entity_llm,
    LlmExecContext,
};
use crate::locale::own_locale;
use crate::passes::lookup::row_index_by_key;
use crate::passes::profile::apply_profile_substitution;
use crate::passes::typedefs::resolve_typedef;
use crate::passes::{type_has_reference, within_type};
use crate::pattern::{expand_pattern, generate_with_length, Pattern, MAX_REGEX_EXTRA_LEN};
use crate::primitive_gen::{generate_primitive_at, generate_text};
use crate::rng::{random_uuid_v4, SeededRng};
use crate::tables::{address, Choice, EnumValues};
use crate::work::text_steps;

const MAX_TYPEDEF_DEPTH: usize = 16;

/// Strings generated from a regex before giving up on the lower `@len` bound.
const MAX_PATTERN_ATTEMPTS: usize = 100;

/// What each of them after the first costs, apart from its length.
const GLANCES_PER_ATTEMPT: usize = 8;

/// Longest text drawn for a `@len` whose lower bound does not ask for more.
const MAX_DEFAULT_TEXT_LEN: usize = 200;

/// Output of generating one field: the field's value plus an optional companion
/// discriminator update for polymorphic references.
#[derive(Debug, Clone)]
pub struct FieldGenOutcome {
    pub value: Value,
    pub discriminator: Option<(String, Value)>,
}

/// Generate a shaped value for a single field within `entity`.
pub fn generate_field(
    field: &Field,
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
) -> Result<FieldGenOutcome, DatjitError> {
    generate_field_inner(field, entity, ctx, rng, 0)
}

fn generate_field_inner(
    field: &Field,
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
    depth: usize,
) -> Result<FieldGenOutcome, DatjitError> {
    ctx.work.spend(1)?;
    let mut outcome = generate_field_value_inner(field, entity, ctx, rng, depth)?;
    outcome.value = substitute_boundary(outcome.value, field, entity, ctx, rng);
    Ok(outcome)
}

/// Apply the generation profile, whose tables know neither every bound nor `null_strategy`:
/// dates move into their bounds, other values that the schema rules out are not used.
pub(crate) fn substitute_boundary(
    value: Value,
    field: &Field,
    entity: &Entity,
    ctx: &GenerationContext<'_>,
    rng: &mut SeededRng,
) -> Value {
    if ctx.profile == GenerationProfile::Realistic {
        return value;
    }
    let groups = entity.coherence_groups.values();
    ctx.work.glance(groups.map(Vec::len).sum());
    let now = ctx.clock.now();
    let drawn = value.clone();
    let shown = apply_profile_substitution(Some(entity), field, value, ctx.profile, now, rng);
    if shown == drawn {
        return drawn;
    }
    let decorators = &field.decorators;
    let is_weighted = |d: &Decorator| matches!(d, Decorator::Dist(Distribution::Weighted(_)));
    let ruled_out = decorators.iter().any(is_weighted)
        || match &shown {
            Value::Null => null_strategy(ctx) == &NullStrategy::Never,
            Value::List(items) => {
                let (lo, hi) = len_bounds(decorators).unwrap_or((0, usize::MAX));
                let lo = lo.max(usize::from(decorators.contains(&Decorator::NotEmpty)));
                !(lo..=hi).contains(&items.len())
            }
            _ => false,
        };
    match shown {
        _ if ruled_out => drawn,
        Value::Date(_) | Value::DateTime(_) => {
            apply_bounds(shown, field, None, now).unwrap_or(drawn)
        }
        shown => shown,
    }
}

/// Generate a value as the `realistic` profile would.
pub(crate) fn generate_unprofiled(
    field: &Field,
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
) -> Result<Value, DatjitError> {
    Ok(generate_field_value_inner(field, entity, ctx, rng, 0)?.value)
}

/// Whether `@null_rate`, `@optional` or a nullable type may still yield null: with
/// `@not_empty` only when a `@default` stands in for it.
fn may_be_null(decorators: &[Decorator]) -> bool {
    !decorators.contains(&Decorator::NotEmpty)
        || decorators
            .iter()
            .any(|d| matches!(d, Decorator::Default(_)))
}

fn null_rate(decorators: &[Decorator]) -> Option<f64> {
    decorators.iter().find_map(|d| match d {
        Decorator::NullRate(rate) => Some(rate.clamp(0.0, 1.0)),
        _ => None,
    })
}

/// Null probability of optional constructs with `null_strategy: sparse`.
const SPARSE_NULL_RATE: f64 = 0.8;

fn null_strategy<'a>(ctx: &GenerationContext<'a>) -> &'a NullStrategy {
    &ctx.doc.generation.null_strategy
}

/// Draw a null with the built-in probability of an optional construct. An explicit
/// `@null_rate` replaces that probability, so nothing is drawn then.
fn implicit_null(
    decorators: &[Decorator],
    probability: f64,
    ctx: &GenerationContext<'_>,
    rng: &mut SeededRng,
) -> bool {
    if null_rate(decorators).is_some() || !may_be_null(decorators) {
        return false;
    }
    let probability = match null_strategy(ctx) {
        NullStrategy::Sparse => SPARSE_NULL_RATE,
        NullStrategy::Realistic | NullStrategy::Never => probability,
    };
    // Drawn for `never` too, so that the values themselves do not depend on the strategy.
    rng.gen_bool(probability) && null_strategy(ctx) != &NullStrategy::Never
}

/// Draw the null chance that the field's own decorators declare.
fn field_null(field: &Field, ctx: &GenerationContext<'_>, rng: &mut SeededRng) -> bool {
    if !may_be_null(&field.decorators) {
        return false;
    }
    match null_rate(&field.decorators) {
        Some(rate) => rng.gen_bool(rate) && null_strategy(ctx) != &NullStrategy::Never,
        None => field.is_optional() && implicit_null(&field.decorators, 0.15, ctx, rng),
    }
}

/// Name the field in an error that does not say where it comes from.
pub(crate) fn in_field(entity: &Entity, field: &Field, err: DatjitError) -> DatjitError {
    match err {
        DatjitError::Validation {
            entity: None,
            field: None,
            message,
        } => {
            let prefix = format!("field '{}': ", field.name);
            let message = message
                .strip_prefix(&prefix)
                .unwrap_or(&message)
                .to_string();
            DatjitError::validation_field(&entity.name, &field.name, message)
        }
        DatjitError::Generation(message) => {
            DatjitError::Generation(format!("{}.{}: {message}", entity.name, field.name))
        }
        other => other,
    }
}

/// Shape a raw value with the field's decorators and convert it to the declared type.
pub(crate) fn finish(
    value: Value,
    field: &Field,
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
) -> Result<Value, DatjitError> {
    if let Value::String(text) = &value {
        ctx.work.spend(text_steps(text.len()))?;
    }
    let value = within_type(value, entity, field, ctx);
    apply_decorators_at(value, field, ctx.clock.now(), rng)
        .and_then(|shaped| coerce(shaped, &field.type_expr, ctx.doc, Some(&ctx.tables)))
        .map_err(|e| in_field(entity, field, e))
}

/// Finish a value computed from sibling fields as if it had been generated for `field`:
/// null chance, decorators and declared type.
pub(crate) fn finish_derived_value(
    value: Value,
    field: &Field,
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
) -> Result<Value, DatjitError> {
    let nullable = matches!(
        field.type_expr,
        TypeExpr::Compound(CompoundType::Nullable(_))
    );
    let null = field_null(field, ctx, rng)
        || (nullable && implicit_null(&field.decorators, 0.2, ctx, rng));
    let value = if null { Value::Null } else { value };
    let value =
        or_default_row(value, field, entity, ctx).map_err(|e| in_field(entity, field, e))?;
    finish(value, field, entity, ctx, rng)
}

fn generate_field_value_inner(
    field: &Field,
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
    depth: usize,
) -> Result<FieldGenOutcome, DatjitError> {
    let mut disc = None;
    let raw = if field_null(field, ctx, rng) {
        Value::Null
    } else {
        let run_locale = own_locale(field, &entity.fields)
            .map(|own| std::mem::replace(&mut ctx.locale, own.to_string()));
        let raw = generate_raw_value(field, entity, ctx, rng, depth, &mut disc);
        if let Some(locale) = run_locale {
            ctx.locale = locale;
        }
        raw.map_err(|e| in_field(entity, field, e))?
    };
    let was_null = raw.is_null();
    let raw = or_default_row(raw, field, entity, ctx).map_err(|e| in_field(entity, field, e))?;
    let value = finish(raw, field, entity, ctx, rng)?;
    if value.is_null() {
        let null_disc = || field.discriminator.clone().map(|d| (d, Value::Null));
        disc = disc.or_else(null_disc);
    } else if was_null {
        disc = None;
    }
    Ok(FieldGenOutcome {
        value,
        discriminator: disc,
    })
}

/// An empty vector with room for `count` items, or the reason why there is none.
pub(crate) fn room_for<T>(count: usize) -> Result<Vec<T>, String> {
    let mut items = Vec::new();
    items
        .try_reserve_exact(count)
        .map_err(|_| format!("{count} items or characters do not fit into memory"))?;
    Ok(items)
}

/// Generate the value before shaping. Value-producing decorators replace the default
/// generator of the type; on a list they apply to its elements.
fn generate_raw_value(
    field: &Field,
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
    depth: usize,
    disc_out: &mut Option<(String, Value)>,
) -> Result<Value, DatjitError> {
    let is_list = matches!(
        field.type_expr.unwrap_nullable(),
        TypeExpr::Compound(CompoundType::List(_))
    );
    if let Some((shortest, _)) = len_bounds(&field.decorators) {
        ctx.work.spend(text_steps(shortest))?;
        if !is_list {
            room_for::<u8>(shortest).map_err(|e| field_error(&field.name, e))?;
        }
    }
    if !is_list {
        if let Some(value) = generate_from_decorators(field, entity, ctx, rng)? {
            return Ok(value);
        }
    }
    let target = FieldGenTarget {
        field,
        decorators: &field.decorators,
        entity,
        depth,
    };
    generate_for_type(&field.type_expr, &target, ctx, rng, disc_out)
}

/// Produce the value from `@pattern`, `@llm`, `@llm_values` or `@values`, in that order. With
/// `@values`, the pattern only says what they look like.
fn generate_from_decorators(
    field: &Field,
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
) -> Result<Option<Value>, DatjitError> {
    let is_listed = |d: &Decorator| matches!(d, Decorator::Values(_));
    if !field.decorators.iter().any(is_listed) {
        if let Some(text) = generate_from_pattern(field, entity, None, ctx, rng)? {
            return Ok(Some(text));
        }
    }

    let exec = LlmExecContext {
        config: ctx.doc.generation.llm.as_ref(),
        provider: ctx.llm.as_deref(),
        corpus: ctx.corpus.as_deref(),
        locale: &ctx.locale,
        rng,
    };
    let own_llm = field.decorators.iter().find_map(|d| match d {
        Decorator::Llm { prompt, overrides } => Some((prompt.as_str(), overrides)),
        _ => None,
    });
    let inherited = || find_entity_llm(entity).filter(|_| should_inherit_entity_llm(field));
    if let Some((prompt, overrides)) = own_llm.or_else(inherited) {
        ctx.work.spend(text_steps(prompt.len()))?;
        return generate_llm_value(prompt, overrides, &exec).map(|text| Some(Value::String(text)));
    }

    for dec in &field.decorators {
        match dec {
            Decorator::LlmValues {
                count,
                prompt,
                overrides,
            } => {
                // One pool per field: its stream must not depend on the row.
                ctx.work
                    .spend(count.saturating_add(text_steps(prompt.len())))?;
                let pool_rng =
                    SeededRng::new(0).substream(&format!("pool:{}.{}", entity.name, field.name));
                let exec = LlmExecContext {
                    rng: &pool_rng,
                    ..exec
                };
                let mut pool = generate_llm_values(*count, prompt, overrides, &exec)?;
                let idx = rng.gen_range(0..pool.len());
                return Ok(Some(Value::String(pool.swap_remove(idx))));
            }
            Decorator::Values(allowed) => {
                let idx = choice_of_values(allowed, field, ctx)?.draw(rng);
                let value = parse_typed_literal(&allowed[idx], &field.type_expr);
                return refer_to(value, field, entity, ctx).map(Some);
            }
            _ => {}
        }
    }
    Ok(None)
}

/// The choice among the values `allowed` by the `@values` of `field`.
pub(crate) fn choice_of_values(
    allowed: &[String],
    field: &Field,
    ctx: &GenerationContext<'_>,
) -> Result<Rc<Choice>, DatjitError> {
    ctx.tables.of(field).choice(address(allowed), || {
        ctx.work.glance(allowed.len());
        let positions = first_positions(allowed.iter().map(|v| strip_quotes(v.trim())));
        let find = |label: &str| positions.get(label).copied();
        let own = || Rc::new(Choice::Uniform(allowed.len()));
        choice_of(&field.name, find, allowed.len(), &field.decorators, own)
    })
}

/// First and last name filling the `{first}` and `{last}` placeholders of a template.
pub(crate) type NameParts = (String, String);

/// Expand the field's `@pattern`, if it has one. `names` comes from the field's `@from`
/// source; without it a template that uses `{first}` or `{last}` yields null.
pub(crate) fn generate_from_pattern(
    field: &Field,
    entity: &Entity,
    names: Option<&NameParts>,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
) -> Result<Option<Value>, DatjitError> {
    let Some(pattern) = field.decorators.iter().find_map(|d| match d {
        Decorator::Pattern(pattern) => Some(pattern),
        _ => None,
    }) else {
        return Ok(None);
    };
    let (lo, hi) = text_length_bounds(field);
    let fits = |text: &str| (lo..=hi).contains(&text.chars().count());
    let too_long = || {
        field_error(
            &field.name,
            "@pattern produces strings longer than the field allows",
        )
    };

    match pattern {
        PatternKind::Regex(source) => {
            let tables = ctx.tables.of(field);
            let pattern = match tables.pattern.get() {
                Some(pattern) => pattern,
                None => {
                    ctx.work.spend(text_steps(source.len()))?;
                    let pattern = Pattern::new(parse_regex(source)?);
                    tables.pattern.get_or_init(|| pattern)
                }
            };
            let shortest = pattern.min_len();
            let extra = hi.checked_sub(shortest).ok_or_else(too_long)?;
            let extra = extra.min(MAX_REGEX_EXTRA_LEN);
            ctx.work.spend(text_steps(shortest))?;
            let text = (0..MAX_PATTERN_ATTEMPTS)
                .map_while(|attempt| {
                    let text = pattern.generate(extra, rng, &ctx.work);
                    ctx.work
                        .glance(if attempt > 0 { GLANCES_PER_ATTEMPT } else { 0 });
                    ctx.work.add(text_steps(text.len())).then_some(text)
                })
                .find(|text| fits(text))
                .or_else(|| generate_with_length(&pattern.regex, (lo, hi), rng, &ctx.work));
            ctx.work.check()?;
            let text = text.ok_or_else(|| {
                field_error(
                    &field.name,
                    "@pattern gives no text of the length that the field allows",
                )
            })?;
            Ok(Some(Value::String(text)))
        }
        PatternKind::Template(template) => {
            let counter_key = format!("{}.{}", entity.name, field.name);
            let counter = ctx.counters.entry(counter_key).or_insert(0);
            let mut seq = *counter;
            let mut text = expand_pattern(template, rng, counter);
            if uses_name_placeholders(field) {
                let Some((first, last)) = names else {
                    return Ok(Some(Value::Null));
                };
                text = text.replace("{first}", first).replace("{last}", last);
            }
            if fits(&text) {
                return Ok(Some(Value::String(text)));
            }
            let regex = template_regex(template, |name| match name {
                "seq" => {
                    seq += 1;
                    Some(seq.to_string())
                }
                "first" => names.map(|(first, _)| first.clone()),
                "last" => names.map(|(_, last)| last.clone()),
                _ => Some(random_uuid_v4(rng).to_string()),
            });
            let fitting = generate_with_length(&regex, (lo, hi), rng, &ctx.work);
            ctx.work.check()?;
            if let Some(text) = fitting {
                return Ok(Some(Value::String(text)));
            }
            // The sequence number or the names of this row leave no text that fits.
            if let TypeExpr::Primitive(PrimitiveType::String(Some(max))) =
                field.type_expr.unwrap_nullable()
            {
                if text.chars().count() > *max {
                    return Err(too_long());
                }
            }
            ctx.note(format!(
                "{}.{}: @pattern gives a text outside @len",
                entity.name, field.name
            ));
            Ok(Some(Value::String(text)))
        }
    }
}

pub(crate) fn uses_name_placeholders(field: &Field) -> bool {
    field.decorators.iter().any(|d| {
        matches!(d, Decorator::Pattern(PatternKind::Template(t))
            if t.contains("{first}") || t.contains("{last}"))
    })
}

fn len_bounds(decorators: &[Decorator]) -> Option<(usize, usize)> {
    decorators.iter().find_map(|d| match d {
        Decorator::Len(lo, hi) => Some((*lo, (*hi).max(*lo))),
        _ => None,
    })
}

#[derive(Clone, Copy)]
struct FieldGenTarget<'a> {
    field: &'a Field,
    decorators: &'a [Decorator],
    entity: &'a Entity,
    depth: usize,
}

/// Decorators of a list field that describe its elements rather than the list.
fn element_decorators(decorators: &[Decorator]) -> Vec<Decorator> {
    decorators
        .iter()
        .filter(|d| {
            matches!(
                d,
                Decorator::Range { .. }
                    | Decorator::Min { .. }
                    | Decorator::Max { .. }
                    | Decorator::MultipleOf(_)
                    | Decorator::Dist(_)
                    | Decorator::Values(_)
                    | Decorator::Pattern(_)
                    | Decorator::Llm { .. }
                    | Decorator::LlmValues { .. }
            )
        })
        .cloned()
        .collect()
}

/// Generate one element of a compound value. `field` carries the element type and the
/// decorators that apply to it.
fn generate_element(
    field: &Field,
    target: &FieldGenTarget<'_>,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
) -> Result<Value, DatjitError> {
    let mut unused_disc = None;
    let raw = if field.decorators.is_empty() {
        let element = FieldGenTarget {
            field,
            decorators: &[],
            ..*target
        };
        generate_for_type(&field.type_expr, &element, ctx, rng, &mut unused_disc)?
    } else {
        generate_raw_value(
            field,
            target.entity,
            ctx,
            rng,
            target.depth,
            &mut unused_disc,
        )?
    };
    finish(raw, field, target.entity, ctx, rng)
}

fn generate_for_type(
    type_expr: &TypeExpr,
    target: &FieldGenTarget<'_>,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
    disc_out: &mut Option<(String, Value)>,
) -> Result<Value, DatjitError> {
    match type_expr {
        TypeExpr::Primitive(prim) => generate_primitive_field(type_expr, prim, target, ctx, rng),

        TypeExpr::Semantic(st) => {
            let name = target.field.name.as_str();
            if let Some(value) = generate_weighted_or_bounded(type_expr, target, ctx, rng)? {
                return Ok(value);
            }
            reject_dist(name, target.decorators)?;
            sample_semantic(st, ctx, rng)
        }

        TypeExpr::Enum(enum_ref) => match enum_ref {
            EnumRef::Inline(vals) => generate_enum(&EnumValues::Inline(vals), target, ctx, rng),
            EnumRef::Named(name) => {
                if let Some(def) = ctx.doc.enums.get(name) {
                    generate_enum(&EnumValues::Named(def), target, ctx, rng)
                } else {
                    Err(DatjitError::UnknownEnum(name.clone()))
                }
            }
        },

        TypeExpr::Named(name) => {
            if let Some(def) = ctx.doc.enums.get(name) {
                return generate_enum(&EnumValues::Named(def), target, ctx, rng);
            }
            if let Some(typedef) = ctx.doc.types.get(name) {
                return generate_typedef(typedef, ctx, rng, target.depth);
            }
            Err(DatjitError::Generation(format!("unknown type: {name}")))
        }

        TypeExpr::Reference(ref_type) => generate_reference(
            ref_type,
            target.field,
            target.decorators,
            target.entity,
            ctx,
            rng,
            disc_out,
        ),

        TypeExpr::Compound(compound) => match compound {
            CompoundType::Nullable(inner) => {
                if implicit_null(target.decorators, 0.2, ctx, rng) {
                    if let Some(disc_name) = &target.field.discriminator {
                        *disc_out = Some((disc_name.clone(), Value::Null));
                    }
                    Ok(Value::Null)
                } else {
                    generate_for_type(inner, target, ctx, rng, disc_out)
                }
            }
            CompoundType::List(inner) => {
                let (mut min_items, mut max_items) = list_len(target.decorators);
                if target.decorators.contains(&Decorator::NotEmpty) {
                    min_items = min_items.max(1);
                    max_items = max_items.max(1);
                }
                let count = if max_items > min_items {
                    rng.gen_range(min_items..=max_items)
                } else {
                    min_items
                };

                let decorators = || element_decorators(target.decorators);
                let element = ctx.tables.element(target.field, inner, decorators);
                let unique = target.decorators.contains(&Decorator::UniqueItems);
                ctx.work.spend(count)?;
                let mut items = room_for(count).map_err(|e| field_error(&target.field.name, e))?;
                if unique {
                    let mut seen = HashSet::new();
                    let mut attempts = 0usize;
                    let max_attempts = count.saturating_mul(100).saturating_add(100);
                    while items.len() < count && attempts < max_attempts {
                        let mut elem_rng = rng.substream(&format!("item:{attempts}"));
                        let val = generate_element(&element, target, ctx, &mut elem_rng)?;
                        if seen.insert(val.clone()) {
                            items.push(val);
                        }
                        attempts += 1;
                        ctx.work.spend(usize::from(attempts > count))?;
                    }
                    if items.len() < min_items {
                        return Err(field_error(
                            &target.field.name,
                            format!("@unique_items found only {} distinct values", items.len()),
                        ));
                    }
                } else {
                    for i in 0..count {
                        let mut elem_rng = rng.substream(&format!("item:{i}"));
                        items.push(generate_element(&element, target, ctx, &mut elem_rng)?);
                    }
                }
                Ok(Value::List(items))
            }
            CompoundType::Union(variants) => generate_union(variants, target, ctx, rng, disc_out),
            CompoundType::Tuple(types) => {
                let mut items = Vec::with_capacity(types.len());
                for (i, t) in types.iter().enumerate() {
                    let element = ctx.tables.element(target.field, t, Vec::new);
                    let mut elem_rng = rng.substream(&format!("item:{i}"));
                    items.push(generate_element(&element, target, ctx, &mut elem_rng)?);
                }
                Ok(Value::Tuple(items))
            }
            CompoundType::Map(key_type, val_type) => {
                let key = ctx.tables.element(target.field, key_type, Vec::new);
                let val = ctx.tables.element(target.field, val_type, Vec::new);
                let count = rng.gen_range(1..=4).min(key_count(key_type, ctx.doc));
                let mut pairs: Vec<(String, Value)> = Vec::with_capacity(count);
                for i in 0..count {
                    let mut name = None;
                    for attempt in 0..MAX_KEY_ATTEMPTS {
                        let mut key_rng = rng.substream(&match attempt {
                            0 => format!("key:{i}"),
                            _ => format!("key:{i}:{attempt}"),
                        });
                        let drawn = generate_element(&key, target, ctx, &mut key_rng)?;
                        let drawn = drawn.to_output_string();
                        if pairs.iter().all(|(taken, _)| *taken != drawn) {
                            name = Some(drawn);
                            break;
                        }
                    }
                    let Some(name) = name else { break };
                    let mut val_rng = rng.substream(&format!("val:{i}"));
                    pairs.push((name, generate_element(&val, target, ctx, &mut val_rng)?));
                }
                Ok(Value::Map(pairs))
            }
        },
    }
}

/// Keys drawn to find one that a map does not have yet.
const MAX_KEY_ATTEMPTS: usize = 100;

/// Number of different values of a map's key type, as far as it is known to be small.
fn key_count(ty: &TypeExpr, doc: &DdlDocument) -> usize {
    match ty {
        TypeExpr::Primitive(PrimitiveType::Bool) => 2,
        TypeExpr::Enum(EnumRef::Inline(values)) => values.len(),
        TypeExpr::Enum(EnumRef::Named(name)) | TypeExpr::Named(name) => {
            let def = doc.enums.get(name);
            def.map_or(usize::MAX, |def| def.variants.len())
        }
        _ => usize::MAX,
    }
}

/// Expand a reusable `TypeDef` from `doc.types` into an ordered `Value::Map`,
/// using a domain-separated substream `"type:{T}.{f}"` per field.
fn generate_typedef(
    typedef: &TypeDef,
    ctx: &mut GenerationContext<'_>,
    rng: &SeededRng,
    depth: usize,
) -> Result<Value, DatjitError> {
    if depth >= MAX_TYPEDEF_DEPTH {
        return Err(DatjitError::Generation(format!(
            "reusable type '{}' exceeded maximum nesting depth ({MAX_TYPEDEF_DEPTH})",
            typedef.name
        )));
    }

    // Inner field generation (including `@pattern` counters and polymorphic `self`) needs an
    // entity as its context.
    let shell = ctx.tables.shell(typedef)?;
    let entity = &shell.entity;

    let mut obj: IndexMap<String, Value> = IndexMap::with_capacity(typedef.fields.len());

    for (fname, f) in &entity.fields {
        if f.discriminator_for.is_some() {
            obj.entry(fname.clone()).or_insert(Value::Null);
            continue;
        }
        if f.decorators
            .iter()
            .any(|d| matches!(d, Decorator::Correlated(..)))
        {
            return Err(DatjitError::validation_field(
                &typedef.name,
                fname,
                "@correlated is not supported on fields of reusable types",
            ));
        }
        let mut field_rng = rng.substream(&format!("type:{}.{fname}", typedef.name));
        if f.is_auto() {
            let (value, _) = generate_single_row_field(f, entity, ctx, &mut field_rng)?;
            obj.insert(fname.clone(), value);
            continue;
        }
        let outcome = generate_field_inner(f, entity, ctx, &mut field_rng, depth + 1)?;
        obj.insert(fname.clone(), outcome.value);
        if let Some((disc_name, disc_val)) = outcome.discriminator {
            obj.insert(disc_name, disc_val);
        }
    }
    resolve_typedef(&shell, &mut obj, ctx, rng)?;

    Ok(Value::Map(obj.into_iter().collect()))
}

fn generate_union(
    variants: &[TypeExpr],
    target: &FieldGenTarget<'_>,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
    disc_out: &mut Option<(String, Value)>,
) -> Result<Value, DatjitError> {
    if variants.is_empty() {
        if let Some(disc_name) = &target.field.discriminator {
            *disc_out = Some((disc_name.clone(), Value::Null));
        }
        return Ok(Value::Null);
    }

    ctx.work.glance(variants.len());
    let has_ref = variants.iter().any(|v| matches!(v, TypeExpr::Reference(_)));
    if has_ref {
        // Filter to variants with available target rows (non-reference variants are always available).
        let available: Vec<&TypeExpr> = variants
            .iter()
            .filter(|v| match v {
                TypeExpr::Reference(ref_ty) => {
                    ref_has_available_rows(ref_ty, &target.entity.name, ctx)
                }
                _ => true,
            })
            .collect();

        if available.is_empty() {
            if let Some(disc_name) = &target.field.discriminator {
                *disc_out = Some((disc_name.clone(), Value::Null));
            }
            return Ok(Value::Null);
        }

        let chosen = available[rng.gen_range(0..available.len())];
        let val = generate_for_type(chosen, target, ctx, rng, disc_out)?;
        if let Some(disc_name) = &target.field.discriminator {
            if let TypeExpr::Reference(ref_ty) = chosen {
                if val.is_null() {
                    *disc_out = Some((disc_name.clone(), Value::Null));
                } else if let Some(target_name) =
                    single_ref_target_name(ref_ty, &target.entity.name)
                {
                    *disc_out = Some((disc_name.clone(), Value::String(target_name)));
                }
            }
        }
        return Ok(val);
    }

    let idx = rng.gen_range(0..variants.len());
    generate_for_type(&variants[idx], target, ctx, rng, disc_out)
}

fn ref_has_available_rows(
    ref_ty: &ReferenceType,
    entity_name: &str,
    ctx: &GenerationContext<'_>,
) -> bool {
    match ref_ty {
        ReferenceType::BelongsTo { target, .. }
        | ReferenceType::HasMany { target, .. }
        | ReferenceType::ManyToMany { target, .. } => {
            let resolved = if target == "self" {
                entity_name
            } else {
                target.as_str()
            };
            !ctx.entity_rows(resolved).is_empty()
        }
        ReferenceType::SelfRef { .. } => !ctx.entity_rows(entity_name).is_empty(),
        ReferenceType::Polymorphic { targets } => targets.iter().any(|t| {
            let resolved = if t == "self" { entity_name } else { t.as_str() };
            !ctx.entity_rows(resolved).is_empty()
        }),
    }
}

fn single_ref_target_name(ref_ty: &ReferenceType, entity_name: &str) -> Option<String> {
    match ref_ty {
        ReferenceType::BelongsTo { target, .. }
        | ReferenceType::HasMany { target, .. }
        | ReferenceType::ManyToMany { target, .. } => {
            if target == "self" {
                Some(entity_name.to_string())
            } else {
                Some(target.clone())
            }
        }
        ReferenceType::SelfRef { .. } => Some(entity_name.to_string()),
        ReferenceType::Polymorphic { .. } => None,
    }
}

/// Sample a semantic type from the corpus.
pub(crate) fn sample_semantic(
    st: &SemanticType,
    ctx: &GenerationContext<'_>,
    rng: &mut SeededRng,
) -> Result<Value, DatjitError> {
    let corpus = ctx.corpus.as_ref().ok_or_else(|| {
        DatjitError::Corpus(format!(
            "semantic type '{}' needs a corpus, but the engine has none",
            st.full_name()
        ))
    })?;
    corpus.sample_for_locale(st, &ctx.locale, rng)
}

/// Sample by `@dist(weighted, {value: weight})`, or within bounds and by numeric `@dist`.
/// Returns `None`, without drawing, when the field asks for neither.
fn generate_weighted_or_bounded(
    type_expr: &TypeExpr,
    target: &FieldGenTarget<'_>,
    ctx: &GenerationContext<'_>,
    rng: &mut SeededRng,
) -> Result<Option<Value>, DatjitError> {
    let weighted = target.decorators.iter().find_map(|d| match d {
        Decorator::Dist(Distribution::Weighted(entries)) if !entries.is_empty() => Some(entries),
        _ => None,
    });
    if let Some(entries) = weighted {
        let tables = ctx.tables.of(target.field);
        let weights = tables.weights.get_or_init(|| {
            ctx.work.glance(entries.len());
            let weights = entries.iter().map(|(_, w)| *w).enumerate();
            WeightedIndex::new(weights, entries.len())
        });
        let idx = weights.sample(rng);
        return Ok(Some(parse_typed_literal(&entries[idx].0, type_expr)));
    }
    sample_bounded(
        &target.field.name,
        type_expr,
        target.decorators,
        ctx.clock.now(),
        rng,
    )
}

/// Fail when a `@dist` is left over for a type that cannot follow it.
fn reject_dist(field: &str, decorators: &[Decorator]) -> Result<(), DatjitError> {
    match decorators.iter().find_map(|d| match d {
        Decorator::Dist(dist) => Some(dist),
        _ => None,
    }) {
        None | Some(Distribution::Uniform) => Ok(()),
        Some(Distribution::Categorical(_) | Distribution::Weighted(_)) => {
            Err(discrete_error(field))
        }
        Some(_) => Err(field_error(
            field,
            "a numeric @dist needs a numeric or date type",
        )),
    }
}

fn generate_primitive_field(
    type_expr: &TypeExpr,
    prim: &PrimitiveType,
    target: &FieldGenTarget<'_>,
    ctx: &GenerationContext<'_>,
    rng: &mut SeededRng,
) -> Result<Value, DatjitError> {
    if matches!(prim, PrimitiveType::Bool) {
        for dec in target.decorators {
            if let Decorator::Dist(Distribution::Categorical(probs)) = dec {
                if probs.len() != 2 {
                    return Err(discrete_error(&target.field.name));
                }
                return Ok(Value::Bool(sample_weighted_index(probs, rng) == 0));
            }
        }
    }
    if let Some(value) = generate_weighted_or_bounded(type_expr, target, ctx, rng)? {
        return Ok(value);
    }
    reject_dist(&target.field.name, target.decorators)?;

    match (prim, len_bounds(target.decorators)) {
        (PrimitiveType::String(max), Some((lo, hi))) => {
            let hi = hi.min(max.unwrap_or(usize::MAX));
            if lo > hi {
                return Err(field_error(
                    &target.field.name,
                    "@len asks for more characters than the type allows",
                ));
            }
            let hi = hi.min(lo.max(MAX_DEFAULT_TEXT_LEN));
            let len = if lo < hi { rng.gen_range(lo..=hi) } else { lo };
            Ok(Value::String(generate_text(len, rng)))
        }
        _ => Ok(generate_primitive_at(prim, ctx.clock.now(), rng)),
    }
}

fn generate_enum(
    values: &EnumValues<'_>,
    target: &FieldGenTarget<'_>,
    ctx: &GenerationContext<'_>,
    rng: &mut impl Rng,
) -> Result<Value, DatjitError> {
    let choice = ctx.tables.of(target.field).choice(values.address(), || {
        let (field, decorators) = (target.field.name.as_str(), target.decorators);
        if let Some(labels) = ctx.tables.labels(values) {
            let own = || labels.choice.clone();
            return choice_of(
                field,
                |label| labels.position(label),
                values.len(),
                decorators,
                own,
            );
        }
        ctx.work.glance(values.len());
        let positions = first_positions(values.iter());
        let find = |label: &str| positions.get(label).copied();
        choice_of(field, find, values.len(), decorators, || {
            Rc::new(values.choice())
        })
    })?;
    let label = values.get(choice.draw(rng)).unwrap_or_default();
    Ok(Value::String(label.to_string()))
}

fn first_positions<'l>(labels: impl Iterator<Item = &'l str>) -> HashMap<&'l str, usize> {
    let mut positions = HashMap::new();
    for (idx, label) in labels.enumerate() {
        positions.entry(label).or_insert(idx);
    }
    positions
}

/// The choice among `len` labels, whose positions `find` returns, by the field's `@dist`, else
/// by their `own` weights.
fn choice_of(
    field: &str,
    find: impl Fn(&str) -> Option<usize>,
    len: usize,
    decorators: &[Decorator],
    own: impl FnOnce() -> Rc<Choice>,
) -> Result<Rc<Choice>, DatjitError> {
    if len == 0 {
        return Err(DatjitError::Generation(format!(
            "field '{field}': there are no values to choose from"
        )));
    }
    let dist = decorators.iter().find_map(|d| match d {
        Decorator::Dist(dist) => Some(dist),
        _ => None,
    });
    let choice = match dist {
        None => return Ok(own()),
        Some(Distribution::Uniform) => Choice::Uniform(len),
        Some(Distribution::Categorical(probs)) if probs.len() == len => {
            Choice::Weighted(WeightedIndex::new(probs.iter().copied().enumerate(), len))
        }
        Some(Distribution::Weighted(entries)) if !entries.is_empty() => {
            let mut weights = BTreeMap::new();
            for (key, weight) in entries {
                let idx = find(strip_quotes(key.trim())).ok_or_else(|| {
                    field_error(field, format!("@dist weight for unknown value '{key}'"))
                })?;
                weights.insert(idx, *weight);
            }
            Choice::Weighted(WeightedIndex::new(weights, len))
        }
        Some(Distribution::Categorical(_) | Distribution::Weighted(_)) => {
            return Err(discrete_error(field));
        }
        Some(_) => {
            return Err(field_error(
                field,
                "a numeric @dist cannot choose among fixed values",
            ));
        }
    };
    Ok(Rc::new(choice))
}

/// Replace a null reference by the row that its `@default` names.
fn or_default_row(
    value: Value,
    field: &Field,
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
) -> Result<Value, DatjitError> {
    let default = field.decorators.iter().find_map(|d| match d {
        Decorator::Default(literal) => Some(literal),
        _ => None,
    });
    match default {
        Some(literal) if value.is_null() => {
            refer_to(default_value(literal, &field.type_expr), field, entity, ctx)
        }
        _ => Ok(value),
    }
}

/// Turn the bare key `value`, which a literal or an expression gave, into a reference to the
/// row it names, if `field` is a reference to a single entity. Other values are returned as
/// they are.
///
/// A key that no row has is an error. In a self-reference it may belong to a later row, so
/// there it gives null and a notice.
pub(crate) fn refer_to(
    value: Value,
    field: &Field,
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
) -> Result<Value, DatjitError> {
    if field.discriminator.is_some() {
        let targets = polymorphic_targets(field.type_expr.unwrap_nullable(), &entity.name);
        return refer_to_one_of(&targets, value, field, ctx);
    }
    refer_as(value, &field.type_expr, field, entity, ctx)
}

/// [`refer_to`] for the part of the field's type that is `ty`.
fn refer_as(
    value: Value,
    ty: &TypeExpr,
    field: &Field,
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
) -> Result<Value, DatjitError> {
    let (target, column) = match ty.unwrap_nullable() {
        TypeExpr::Compound(CompoundType::List(inner)) if type_has_reference(inner) => {
            let items = match value {
                Value::Null => return Ok(Value::Null),
                Value::List(items) => items,
                single => vec![single],
            };
            return items
                .into_iter()
                .map(|item| refer_as(item, inner, field, entity, ctx))
                .collect::<Result<_, _>>()
                .map(Value::List);
        }
        TypeExpr::Reference(ReferenceType::BelongsTo {
            target,
            target_field,
            ..
        }) if target != "self" => (target.as_str(), target_field.as_deref()),
        TypeExpr::Reference(
            ReferenceType::BelongsTo { target_field, .. }
            | ReferenceType::SelfRef { target_field, .. },
        ) => (entity.name.as_str(), target_field.as_deref()),
        _ => return Ok(value),
    };
    if matches!(value, Value::Null | Value::Ref(..)) {
        return Ok(value);
    }
    let shown = value.to_output_string();
    let key_field = ctx.doc.entities.get(target).and_then(|e| match column {
        Some(name) => e.fields.get(name),
        None => e.key_field(),
    });
    let key = match key_field {
        Some(key_field) => coerce(value, &key_field.type_expr, ctx.doc, Some(&ctx.tables))
            .map_err(|_| field_error(&field.name, format!("{shown} is no key of {target}")))?,
        None => value,
    };
    if let Some(idx) = row_index_by_key(ctx, target, column, &key) {
        let cell = ctx.resolve_ref_cell(target, &ctx.entity_rows(target)[idx], column);
        return Ok(Value::Ref(target.to_string(), Box::new(cell)));
    }
    if ctx.completed.contains(target) {
        return Err(field_error(
            &field.name,
            format!("{shown} names no row of {target}"),
        ));
    }
    ctx.note(format!(
        "{}.{}: {shown} names no earlier row of {target}, using null",
        entity.name, field.name
    ));
    Ok(Value::Null)
}

/// The entities and columns that the polymorphic reference `ty` can point at.
fn polymorphic_targets<'t>(ty: &'t TypeExpr, owner: &'t str) -> Vec<(&'t str, Option<&'t str>)> {
    let named = |target: &'t str| if target == "self" { owner } else { target };
    match ty {
        TypeExpr::Compound(CompoundType::Nullable(inner)) => polymorphic_targets(inner, owner),
        TypeExpr::Compound(CompoundType::Union(parts)) => parts
            .iter()
            .flat_map(|part| polymorphic_targets(part, owner))
            .collect(),
        TypeExpr::Reference(ReferenceType::BelongsTo {
            target,
            target_field,
            ..
        }) => vec![(named(target), target_field.as_deref())],
        TypeExpr::Reference(ReferenceType::SelfRef { target_field, .. }) => {
            vec![(owner, target_field.as_deref())]
        }
        TypeExpr::Reference(ReferenceType::Polymorphic { targets }) => {
            targets.iter().map(|target| (named(target), None)).collect()
        }
        _ => Vec::new(),
    }
}

/// Turn the bare key `value` into a reference to the row of one of `targets` that has it. It is
/// an error if there is none, or if more than one of them has such a row.
fn refer_to_one_of(
    targets: &[(&str, Option<&str>)],
    value: Value,
    field: &Field,
    ctx: &mut GenerationContext<'_>,
) -> Result<Value, DatjitError> {
    let is_target = |name: &str| targets.iter().any(|(target, _)| *target == name);
    let key = match value {
        Value::Null => return Ok(Value::Null),
        Value::Ref(ref target, _) if is_target(target) => return Ok(value),
        value => value.unwrap_ref().clone(),
    };
    let mut found: Vec<Value> = Vec::new();
    for &(target, column) in targets {
        let key_field = ctx.doc.entities.get(target).and_then(|e| match column {
            Some(name) => e.fields.get(name),
            None => e.key_field(),
        });
        let Some(key_field) = key_field else {
            continue;
        };
        let Ok(key) = coerce(
            key.clone(),
            &key_field.type_expr,
            ctx.doc,
            Some(&ctx.tables),
        ) else {
            continue;
        };
        if let Some(idx) = row_index_by_key(ctx, target, column, &key) {
            let cell = ctx.resolve_ref_cell(target, &ctx.entity_rows(target)[idx], column);
            found.push(Value::Ref(target.to_string(), Box::new(cell)));
        }
    }
    let shown = key.to_output_string();
    let names = |separator: &str| {
        let names: Vec<&str> = targets.iter().map(|(target, _)| *target).collect();
        names.join(separator)
    };
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => Err(field_error(
            &field.name,
            format!("{shown} names no row of {}", names(" or ")),
        )),
        _ => Err(field_error(
            &field.name,
            format!("{shown} names rows of more than one of {}", names(", ")),
        )),
    }
}

fn generate_reference(
    ref_type: &ReferenceType,
    field: &Field,
    decorators: &[Decorator],
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
    disc_out: &mut Option<(String, Value)>,
) -> Result<Value, DatjitError> {
    match ref_type {
        ReferenceType::BelongsTo {
            target,
            target_field,
            optional,
        } => {
            if *optional && implicit_null(decorators, 0.15, ctx, rng) {
                return Ok(Value::Null);
            }
            let resolved_target = if target == "self" {
                entity.name.as_str()
            } else {
                target.as_str()
            };
            let rows = ctx.entity_rows(resolved_target);
            if rows.is_empty() {
                if *optional {
                    return Ok(Value::Null);
                }
                return Err(DatjitError::Generation(format!(
                    "no rows generated for referenced entity: {resolved_target}"
                )));
            }
            let idx = rng.gen_range(0..rows.len());
            let cell = ctx.resolve_ref_cell(resolved_target, &rows[idx], target_field.as_deref());
            Ok(Value::Ref(resolved_target.to_string(), Box::new(cell)))
        }

        ReferenceType::SelfRef {
            target_field,
            optional,
        } => {
            let rows = ctx.entity_rows(&entity.name);
            if rows.is_empty() || (*optional && implicit_null(decorators, 0.7, ctx, rng)) {
                return Ok(Value::Null);
            }
            let idx = rng.gen_range(0..rows.len());
            let cell = ctx.resolve_ref_cell(&entity.name, &rows[idx], target_field.as_deref());
            Ok(Value::Ref(entity.name.clone(), Box::new(cell)))
        }

        ReferenceType::HasMany {
            target,
            target_field,
        }
        | ReferenceType::ManyToMany {
            target,
            target_field,
        } => {
            let resolved_target = if target == "self" {
                entity.name.as_str()
            } else {
                target.as_str()
            };
            let rows = ctx.entity_rows(resolved_target);
            let (mut raw_lo, mut raw_hi) = count_range(decorators, 0, 4);
            if decorators.contains(&Decorator::NotEmpty) {
                raw_lo = raw_lo.max(1);
                raw_hi = raw_hi.max(1);
            }
            let hi = raw_hi.min(rows.len());
            let lo = raw_lo.min(hi);
            let n = if hi > lo { rng.gen_range(lo..=hi) } else { lo };
            if n == 0 {
                return Ok(Value::List(Vec::new()));
            }
            // Partial Fisher-Yates shuffle for uniform sampling without replacement
            let mut indices: Vec<usize> = (0..rows.len()).collect();
            for i in 0..n {
                let j = rng.gen_range(i..indices.len());
                indices.swap(i, j);
            }
            let picks: Vec<Value> = indices[..n]
                .iter()
                .map(|&idx| {
                    let cell =
                        ctx.resolve_ref_cell(resolved_target, &rows[idx], target_field.as_deref());
                    Value::Ref(resolved_target.to_string(), Box::new(cell))
                })
                .collect();
            Ok(Value::List(picks))
        }

        ReferenceType::Polymorphic { targets } => {
            let available: Vec<&str> = targets
                .iter()
                .map(|t| {
                    if t == "self" {
                        entity.name.as_str()
                    } else {
                        t.as_str()
                    }
                })
                .filter(|t| !ctx.entity_rows(t).is_empty())
                .collect();

            if available.is_empty() {
                if let Some(disc_name) = &field.discriminator {
                    *disc_out = Some((disc_name.clone(), Value::Null));
                }
                return Ok(Value::Null);
            }

            let chosen = available[rng.gen_range(0..available.len())];
            let rows = ctx.entity_rows(chosen);
            let idx = rng.gen_range(0..rows.len());
            let cell = ctx.resolve_ref_cell(chosen, &rows[idx], None);
            if let Some(disc_name) = &field.discriminator {
                *disc_out = Some((disc_name.clone(), Value::String(chosen.to_string())));
            }
            Ok(Value::Ref(chosen.to_string(), Box::new(cell)))
        }
    }
}

/// Extract `@count` bounds, falling back to `(def_lo, def_hi)`.
fn count_range(decorators: &[Decorator], def_lo: usize, def_hi: usize) -> (usize, usize) {
    for dec in decorators {
        if let Decorator::Count(spec) = dec {
            return match spec {
                CountSpec::Exact(n) => (*n, *n),
                CountSpec::Range(lo, hi) => (*lo, (*hi).max(*lo)),
            };
        }
    }
    (def_lo, def_hi)
}

/// An upper limit on the number of different values that `field` can be drawn with, if there is
/// a simple one. Null does not count.
pub(crate) fn distinct_values(field: &Field, ctx: &GenerationContext<'_>) -> Option<u128> {
    let decorators = &field.decorators;
    let is_open = |d: &Decorator| {
        matches!(
            d,
            Decorator::Pattern(_) | Decorator::Llm { .. } | Decorator::LlmValues { .. }
        )
    };
    if decorators.iter().any(is_open) {
        return None;
    }
    let ty = field.type_expr.unwrap_nullable();
    if let TypeExpr::Compound(CompoundType::List(inner)) = ty {
        let element = Field::new(&field.name, (**inner).clone())
            .with_decorators(element_decorators(decorators));
        let choices = distinct_values(&element, ctx)?;
        let (lo, hi) = list_len(decorators);
        if choices <= 1 {
            return Some((hi - lo) as u128 + 1);
        }
        let mut total = 0u128;
        for length in lo..=hi {
            let lists = choices.checked_pow(u32::try_from(length).ok()?)?;
            total = total.checked_add(lists)?;
        }
        return Some(total);
    }
    let values = decorators.iter().find_map(|d| match d {
        Decorator::Values(values) => Some(values.len()),
        _ => None,
    });
    if let Some(values) = values {
        return Some(values as u128);
    }
    match ty {
        TypeExpr::Primitive(PrimitiveType::Bool) => Some(2),
        TypeExpr::Primitive(PrimitiveType::Int(_)) => {
            let bounds = decorators.as_slice();
            let interval =
                declared_interval(&field.name, bounds, Unit::Scaled(0), ctx.clock.now()).ok()?;
            u128::try_from(interval.hi?.checked_sub(interval.lo?)? + 1).ok()
        }
        TypeExpr::Enum(EnumRef::Inline(values)) => Some(values.len() as u128),
        TypeExpr::Enum(EnumRef::Named(name)) | TypeExpr::Named(name) => {
            Some(ctx.doc.enums.get(name)?.variants.len() as u128)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use datjit_core::model::enum_def::EnumDef;
    use std::sync::Arc;

    use datjit_core::model::DdlDocument;
    use datjit_core::ports::{FixedClock, NoopWarningSink};
    use datjit_corpus::CorpusRegistry;

    fn make_ctx(doc: &DdlDocument) -> GenerationContext<'_> {
        GenerationContext::new(
            doc,
            "en-US".into(),
            Some(Arc::new(CorpusRegistry::new("en-US"))),
            None,
            Arc::new(FixedClock::default()),
            Arc::new(NoopWarningSink),
        )
    }

    #[test]
    fn test_generate_primitive_and_semantic_field() {
        let doc = DdlDocument::new("test");
        let entity = Entity::new("User");
        let mut ctx = make_ctx(&doc);
        let mut rng = SeededRng::new(42);

        let f_str = Field::new("name", TypeExpr::Primitive(PrimitiveType::String(None)));
        assert!(matches!(
            generate_field(&f_str, &entity, &mut ctx, &mut rng)
                .unwrap()
                .value,
            Value::String(_)
        ));

        let f_sem = Field::new(
            "name",
            TypeExpr::Semantic(SemanticType::new("person", "full")),
        );
        match generate_field(&f_sem, &entity, &mut ctx, &mut rng)
            .unwrap()
            .value
        {
            Value::String(s) => assert!(s.contains(' ')),
            other => panic!("expected String, got {other:?}"),
        }
    }

    #[test]
    fn test_weighted_named_enum_and_dist_weighted() {
        let mut doc = DdlDocument::new("test");
        doc.enums.insert(
            "Region".into(),
            EnumDef {
                name: "Region".into(),
                variants: vec![
                    datjit_core::model::enum_def::EnumVariant::weighted(
                        "NA",
                        "North America",
                        90.0,
                    ),
                    datjit_core::model::enum_def::EnumVariant::weighted("EU", "Europe", 10.0),
                ],
            },
        );
        let entity = Entity::new("Customer");
        let mut ctx = make_ctx(&doc);
        let mut rng = SeededRng::new(42);

        let f = Field::new("region", TypeExpr::Named("Region".into()));
        let mut na = 0usize;
        let mut eu = 0usize;
        for _ in 0..500 {
            match generate_field(&f, &entity, &mut ctx, &mut rng)
                .unwrap()
                .value
            {
                Value::String(s) if s == "NA" => na += 1,
                Value::String(s) if s == "EU" => eu += 1,
                other => panic!("unexpected {other:?}"),
            }
        }
        assert!(na > eu * 4, "expected NA ({na}) >> EU ({eu})");

        // Field-level Distribution::Weighted overrides variant weights
        let f_override =
            Field::new("region", TypeExpr::Named("Region".into())).with_decorators(vec![
                Decorator::Dist(Distribution::Weighted(vec![
                    ("NA".into(), 5.0),
                    ("EU".into(), 95.0),
                ])),
            ]);
        let mut na2 = 0usize;
        let mut eu2 = 0usize;
        for _ in 0..500 {
            match generate_field(&f_override, &entity, &mut ctx, &mut rng)
                .unwrap()
                .value
            {
                Value::String(s) if s == "NA" => na2 += 1,
                Value::String(s) if s == "EU" => eu2 += 1,
                other => panic!("unexpected {other:?}"),
            }
        }
        assert!(eu2 > na2 * 4, "expected EU ({eu2}) >> NA ({na2})");
    }
}
