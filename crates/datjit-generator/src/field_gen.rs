//! Single-field generation: `@null_rate`, `@optional`, `@pattern`, `@llm`/`@llm_values`,
//! `@values` short-circuit, exact `Decimal`, `@dist`, weighted named enums, recursive
//! `types:` expansion, to-many/alt-key references, and polymorphic references with
//! synthetic discriminator emission.

use std::collections::HashSet;
use std::str::FromStr;

use chrono::{Duration, NaiveTime, Utc};
use indexmap::IndexMap;
use rand::Rng;
use rust_decimal::Decimal;

use datjit_core::error::DatjitError;
use datjit_core::model::decorator::{CountSpec, Decorator, Distribution, PatternKind, RangeValue};
use datjit_core::model::entity::{Entity, Field};
use datjit_core::model::enum_def::EnumDef;
use datjit_core::model::TypeDef;
use datjit_core::types::*;
use datjit_core::value::Value;

use crate::context::GenerationContext;
use crate::decorator_apply::{
    apply_decorators_at, apply_values, parse_time_bound, resolve_time_of_day_bounds,
};
use crate::distribution::{sample_distribution, sample_weighted_index};
use crate::llm::{
    find_entity_llm, generate_llm_value, generate_llm_values, should_inherit_entity_llm,
    LlmExecContext,
};
use crate::passes::profile::apply_profile_substitution;
use crate::pattern::expand_pattern;
use crate::primitive_gen::{generate_primitive_at, scale_decimal_bound, to_exact_scale};
use crate::rng::SeededRng;

const MAX_TYPEDEF_DEPTH: usize = 16;

/// Output of generating one field: the field's value plus an optional companion
/// discriminator update for polymorphic references.
#[derive(Debug, Clone)]
pub struct FieldGenOutcome {
    pub value: Value,
    pub discriminator: Option<(String, Value)>,
}

impl FieldGenOutcome {
    fn plain(value: Value) -> Self {
        Self {
            value,
            discriminator: None,
        }
    }

    fn with_disc(value: Value, disc: Option<(String, Value)>) -> Self {
        Self {
            value,
            discriminator: disc,
        }
    }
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
    let mut outcome = generate_field_value_inner(field, entity, ctx, rng, depth)?;
    outcome.value = apply_profile_substitution(
        Some(entity),
        field,
        outcome.value,
        ctx.profile,
        ctx.clock.now(),
        rng,
    );
    Ok(outcome)
}

fn generate_field_value_inner(
    field: &Field,
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
    depth: usize,
) -> Result<FieldGenOutcome, DatjitError> {
    let null_disc = || {
        field
            .discriminator
            .as_ref()
            .map(|d| (d.clone(), Value::Null))
    };

    let has_null_recovery = field
        .decorators
        .iter()
        .any(|d| matches!(d, Decorator::Default(_) | Decorator::NotEmpty));

    let recover_null =
        |rng: &mut SeededRng, now: chrono::DateTime<Utc>| -> Result<FieldGenOutcome, DatjitError> {
            if has_null_recovery {
                let shaped = apply_decorators_at(Value::Null, field, now, rng)?;
                let disc = if shaped.is_null() { null_disc() } else { None };
                return Ok(FieldGenOutcome::with_disc(shaped, disc));
            }
            Ok(FieldGenOutcome::with_disc(Value::Null, null_disc()))
        };

    // 1. @null_rate
    for dec in &field.decorators {
        if let Decorator::NullRate(rate) = dec {
            if rng.gen_bool(rate.clamp(0.0, 1.0)) {
                return recover_null(rng, ctx.clock.now());
            }
        }
    }

    // 2. @optional -> small null probability
    if field.is_optional() && rng.gen_bool(0.15) {
        return recover_null(rng, ctx.clock.now());
    }

    // 3. @pattern(Template(...)) short-circuits, keyed per "{entity}.{field}"
    for dec in &field.decorators {
        if let Decorator::Pattern(PatternKind::Template(tmpl)) = dec {
            let counter_key = format!("{}.{}", entity.name, field.name);
            let counter = ctx.counters.entry(counter_key).or_insert(0);
            let expanded = expand_pattern(tmpl, rng, counter);
            let shaped = apply_decorators_at(Value::String(expanded), field, ctx.clock.now(), rng)?;
            return Ok(FieldGenOutcome::plain(shaped));
        }
    }

    // 4a. Field-level @llm(...)
    for dec in &field.decorators {
        if let Decorator::Llm { prompt, overrides } = dec {
            let exec = LlmExecContext {
                config: ctx.doc.generation.llm.as_ref(),
                provider: ctx.llm.as_deref(),
                corpus: ctx.corpus.as_deref(),
                locale: &ctx.locale,
                rng,
            };
            let text = generate_llm_value(prompt, overrides, &exec)?;
            let shaped = apply_decorators_at(Value::String(text), field, ctx.clock.now(), rng)?;
            return Ok(FieldGenOutcome::plain(shaped));
        }
    }

    // 4b. Entity-level _meta: @llm(...) inheritance on eligible bare string fields
    if let Some((prompt, overrides)) = find_entity_llm(entity) {
        if should_inherit_entity_llm(field) {
            let exec = LlmExecContext {
                config: ctx.doc.generation.llm.as_ref(),
                provider: ctx.llm.as_deref(),
                corpus: ctx.corpus.as_deref(),
                locale: &ctx.locale,
                rng,
            };
            let text = generate_llm_value(prompt, overrides, &exec)?;
            let shaped = apply_decorators_at(Value::String(text), field, ctx.clock.now(), rng)?;
            return Ok(FieldGenOutcome::plain(shaped));
        }
    }

    // 4c. Field-level @llm_values(N, "prompt", ...)
    for dec in &field.decorators {
        if let Decorator::LlmValues {
            count,
            prompt,
            overrides,
        } = dec
        {
            let exec = LlmExecContext {
                config: ctx.doc.generation.llm.as_ref(),
                provider: ctx.llm.as_deref(),
                corpus: ctx.corpus.as_deref(),
                locale: &ctx.locale,
                rng,
            };
            let pool = generate_llm_values(*count, prompt, overrides, &exec)?;
            if !pool.is_empty() {
                let idx = rng.gen_range(0..pool.len());
                let shaped = apply_decorators_at(
                    Value::String(pool[idx].clone()),
                    field,
                    ctx.clock.now(),
                    rng,
                )?;
                return Ok(FieldGenOutcome::plain(shaped));
            }
        }
    }

    // 5. @values(...) short-circuit BEFORE base type generation, returning typed literals
    for dec in &field.decorators {
        if let Decorator::Values(allowed) = dec {
            let val = apply_values(allowed, &field.type_expr, rng)?;
            return Ok(FieldGenOutcome::plain(val));
        }
    }

    // 6. Base generation by TypeExpr
    let mut disc_out: Option<(String, Value)> = None;
    let target = FieldGenTarget {
        field,
        decorators: &field.decorators,
        entity,
        depth,
    };
    let val = generate_for_type(&field.type_expr, &target, ctx, rng, &mut disc_out)?;

    if val.is_null() {
        if has_null_recovery {
            let shaped = apply_decorators_at(Value::Null, field, ctx.clock.now(), rng)?;
            let disc = if shaped.is_null() {
                disc_out.or_else(null_disc)
            } else {
                None
            };
            return Ok(FieldGenOutcome::with_disc(shaped, disc));
        }
        let disc = disc_out.or_else(null_disc);
        return Ok(FieldGenOutcome::with_disc(Value::Null, disc));
    }

    // 7. Post-generation decorator shaping
    let shaped = apply_decorators_at(val, field, ctx.clock.now(), rng)?;
    Ok(FieldGenOutcome::with_disc(shaped, disc_out))
}

struct FieldGenTarget<'a> {
    field: &'a Field,
    decorators: &'a [Decorator],
    entity: &'a Entity,
    depth: usize,
}

impl<'a> FieldGenTarget<'a> {
    fn without_decorators(&self) -> Self {
        Self {
            field: self.field,
            decorators: &[],
            entity: self.entity,
            depth: self.depth,
        }
    }
}

fn generate_for_type(
    type_expr: &TypeExpr,
    target: &FieldGenTarget<'_>,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
    disc_out: &mut Option<(String, Value)>,
) -> Result<Value, DatjitError> {
    match type_expr {
        TypeExpr::Primitive(prim) => Ok(generate_primitive_field(
            prim,
            target.decorators,
            ctx.clock.now(),
            rng,
        )),

        TypeExpr::Semantic(st) => {
            if let Some(corpus) = &ctx.corpus {
                if let Ok(val) = corpus.sample_for_locale(st, &ctx.locale, rng) {
                    return Ok(val);
                }
            }
            Ok(generate_semantic_fallback(st, rng))
        }

        TypeExpr::Enum(enum_ref) => match enum_ref {
            EnumRef::Inline(vals) => generate_enum_values(vals, None, target.decorators, rng),
            EnumRef::Named(name) => {
                if let Some(def) = ctx.doc.enums.get(name) {
                    generate_enum_def(def, target.decorators, rng)
                } else {
                    Err(DatjitError::UnknownEnum(name.clone()))
                }
            }
        },

        TypeExpr::Named(name) => {
            if let Some(def) = ctx.doc.enums.get(name) {
                return generate_enum_def(def, target.decorators, rng);
            }
            if let Some(typedef) = ctx.doc.types.get(name) {
                return generate_typedef(typedef, ctx, rng, target.depth);
            }
            Ok(Value::String(name.clone()))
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
                if rng.gen_bool(0.2) {
                    if let Some(disc_name) = &target.field.discriminator {
                        *disc_out = Some((disc_name.clone(), Value::Null));
                    }
                    Ok(Value::Null)
                } else {
                    generate_for_type(inner, target, ctx, rng, disc_out)
                }
            }
            CompoundType::List(inner) => {
                let (min_items, max_items) = list_count_range(target.decorators);
                let count = if max_items > min_items {
                    rng.gen_range(min_items..=max_items)
                } else {
                    min_items
                };

                let elem_target = target.without_decorators();
                let unique = target
                    .decorators
                    .iter()
                    .any(|d| matches!(d, Decorator::UniqueItems));
                if unique {
                    let mut items = Vec::with_capacity(count);
                    let mut seen = HashSet::new();
                    let mut attempts = 0usize;
                    let max_attempts = count.saturating_mul(100).saturating_add(100);
                    let mut unused_disc = None;
                    while items.len() < count && attempts < max_attempts {
                        let mut elem_rng = rng.substream(&format!("item:{attempts}"));
                        let val = generate_for_type(
                            inner,
                            &elem_target,
                            ctx,
                            &mut elem_rng,
                            &mut unused_disc,
                        )?;
                        if seen.insert(val.clone()) {
                            items.push(val);
                        }
                        attempts += 1;
                    }
                    Ok(Value::List(items))
                } else {
                    let mut items = Vec::with_capacity(count);
                    let mut unused_disc = None;
                    for i in 0..count {
                        let mut elem_rng = rng.substream(&format!("item:{i}"));
                        items.push(generate_for_type(
                            inner,
                            &elem_target,
                            ctx,
                            &mut elem_rng,
                            &mut unused_disc,
                        )?);
                    }
                    Ok(Value::List(items))
                }
            }
            CompoundType::Union(variants) => generate_union(variants, target, ctx, rng, disc_out),
            CompoundType::Tuple(types) => {
                let elem_target = target.without_decorators();
                let mut items = Vec::with_capacity(types.len());
                let mut unused_disc = None;
                for (i, t) in types.iter().enumerate() {
                    let mut elem_rng = rng.substream(&format!("item:{i}"));
                    items.push(generate_for_type(
                        t,
                        &elem_target,
                        ctx,
                        &mut elem_rng,
                        &mut unused_disc,
                    )?);
                }
                Ok(Value::Tuple(items))
            }
            CompoundType::Map(key_type, val_type) => {
                let elem_target = target.without_decorators();
                let count = rng.gen_range(1..=4);
                let mut pairs = Vec::with_capacity(count);
                let mut unused_disc = None;
                for i in 0..count {
                    let mut key_rng = rng.substream(&format!("key:{i}"));
                    let mut val_rng = rng.substream(&format!("val:{i}"));
                    let k = generate_for_type(
                        key_type,
                        &elem_target,
                        ctx,
                        &mut key_rng,
                        &mut unused_disc,
                    )?;
                    let v = generate_for_type(
                        val_type,
                        &elem_target,
                        ctx,
                        &mut val_rng,
                        &mut unused_disc,
                    )?;
                    pairs.push((k.to_output_string(), v));
                }
                Ok(Value::Map(pairs))
            }
        },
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

    // Build a temporary Entity shell so inner field generation (including `@pattern`
    // counters and polymorphic `self`) has consistent context without mutating `doc`.
    let synthetic_entity = Entity {
        name: typedef.name.clone(),
        meta: Vec::new(),
        fields: typedef.fields.clone(),
        coherence_groups: IndexMap::new(),
        triggers: Vec::new(),
        indexes: Vec::new(),
    };

    let mut obj: IndexMap<String, Value> = IndexMap::with_capacity(typedef.fields.len());

    for (fname, f) in &typedef.fields {
        if f.discriminator_for.is_some() {
            obj.entry(fname.clone()).or_insert(Value::Null);
            continue;
        }
        let mut field_rng = rng.substream(&format!("type:{}.{fname}", typedef.name));
        let outcome = generate_field_inner(f, &synthetic_entity, ctx, &mut field_rng, depth + 1)?;
        obj.insert(fname.clone(), outcome.value);
        if let Some((disc_name, disc_val)) = outcome.discriminator {
            obj.insert(disc_name, disc_val);
        }
    }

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

fn generate_primitive_field(
    prim: &PrimitiveType,
    decorators: &[Decorator],
    now: chrono::DateTime<Utc>,
    rng: &mut SeededRng,
) -> Value {
    // 1. @dist decorator for numeric and boolean primitives
    for dec in decorators {
        if let Decorator::Dist(dist) = dec {
            match prim {
                PrimitiveType::Int(_) | PrimitiveType::Float(_) | PrimitiveType::Decimal(_, _) => {
                    let range = extract_range_f64(decorators);
                    let sampled = sample_distribution(dist, range, rng);
                    return match prim {
                        PrimitiveType::Int(_) => Value::Int(sampled.round() as i64),
                        PrimitiveType::Float(_) => {
                            let should_round = range.is_none_or(|(lo, hi)| (hi - lo).abs() >= 1.0);
                            if should_round {
                                Value::Float((sampled * 100.0).round() / 100.0)
                            } else {
                                Value::Float(sampled)
                            }
                        }
                        PrimitiveType::Decimal(_, scale) => {
                            let d = Decimal::from_f64_retain(sampled).unwrap_or(Decimal::ZERO);
                            Value::Decimal(to_exact_scale(d, u32::from(*scale)))
                        }
                        _ => unreachable!(),
                    };
                }
                PrimitiveType::Bool => {
                    if let Distribution::Categorical(probs) = dist {
                        if probs.len() >= 2 {
                            return Value::Bool(sample_weighted_index(&probs[..2], rng) == 0);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // 2. Uniform sampling inside @range when no @dist is set
    if let Some(val) = sample_primitive_in_range(prim, decorators, now, rng) {
        return val;
    }

    generate_primitive_at(prim, now, rng)
}

/// Sample uniformly within an explicit `@range` for numeric and temporal primitives
/// so values spread naturally across `[lo, hi]` rather than piling up at clamp endpoints.
fn sample_primitive_in_range(
    prim: &PrimitiveType,
    decorators: &[Decorator],
    now: chrono::DateTime<Utc>,
    rng: &mut impl Rng,
) -> Option<Value> {
    let (lo, hi, lo_excl, hi_excl) = decorators.iter().find_map(|d| match d {
        Decorator::Range {
            lo,
            hi,
            lo_exclusive,
            hi_exclusive,
        } => Some((lo, hi, *lo_exclusive, *hi_exclusive)),
        _ => None,
    })?;

    match prim {
        PrimitiveType::Int(_) => {
            if let (RangeValue::Int(lo_i), RangeValue::Int(hi_i)) = (lo, hi) {
                let eff_lo = if lo_excl {
                    lo_i.saturating_add(1)
                } else {
                    *lo_i
                };
                let eff_hi = if hi_excl {
                    hi_i.saturating_sub(1)
                } else {
                    *hi_i
                };
                if eff_lo <= eff_hi {
                    return Some(Value::Int(rng.gen_range(eff_lo..=eff_hi)));
                }
            }
            None
        }
        PrimitiveType::Float(_) => {
            let lo_f = match lo {
                RangeValue::Int(n) => *n as f64,
                RangeValue::Float(f) if f.is_finite() => *f,
                _ => return None,
            };
            let hi_f = match hi {
                RangeValue::Int(n) => *n as f64,
                RangeValue::Float(f) if f.is_finite() => *f,
                _ => return None,
            };
            let span = hi_f - lo_f;
            if !span.is_finite() {
                return None;
            }
            let eps = (span.abs() * 1e-9).max(1e-10);
            let eff_lo = if lo_excl { lo_f + eps } else { lo_f };
            let eff_hi = if hi_excl { hi_f - eps } else { hi_f };
            if eff_lo < eff_hi && (eff_hi - eff_lo).is_finite() {
                let raw = rng.gen_range(eff_lo..=eff_hi);
                if (eff_hi - eff_lo).abs() >= 1.0 {
                    Some(Value::Float((raw * 100.0).round() / 100.0))
                } else {
                    Some(Value::Float(raw))
                }
            } else if eff_lo == eff_hi {
                Some(Value::Float(eff_lo))
            } else {
                None
            }
        }
        PrimitiveType::Decimal(_, scale) => {
            let sc = u32::from(*scale).min(28);
            let lo_d = match lo {
                RangeValue::Int(n) => Decimal::from(*n),
                RangeValue::Float(f) if f.is_finite() => Decimal::from_str(&format!("{f}")).ok()?,
                _ => return None,
            };
            let hi_d = match hi {
                RangeValue::Int(n) => Decimal::from(*n),
                RangeValue::Float(f) if f.is_finite() => Decimal::from_str(&format!("{f}")).ok()?,
                _ => return None,
            };
            let step = Decimal::new(1, sc);
            let eff_lo = scale_decimal_bound(
                if lo_excl {
                    lo_d.checked_add(step)?
                } else {
                    lo_d
                },
                sc,
                true,
            );
            let eff_hi = scale_decimal_bound(
                if hi_excl {
                    hi_d.checked_sub(step)?
                } else {
                    hi_d
                },
                sc,
                false,
            );
            if eff_lo <= eff_hi && eff_lo.scale() == sc && eff_hi.scale() == sc {
                let lo_m = eff_lo.mantissa();
                let hi_m = eff_hi.mantissa();
                let picked = if lo_m < hi_m {
                    rng.gen_range(lo_m..=hi_m)
                } else {
                    lo_m
                };
                if let Ok(d) = Decimal::try_from_i128_with_scale(picked, sc) {
                    return Some(Value::Decimal(d));
                }
            }
            None
        }
        PrimitiveType::Date => {
            let (lo_dt, _) = parse_time_bound(lo, now, None)?;
            let (hi_dt, _) = parse_time_bound(hi, now, None)?;
            let one_day = Duration::try_days(1)?;
            let eff_lo = if lo_excl {
                lo_dt.date_naive().checked_add_signed(one_day)?
            } else {
                lo_dt.date_naive()
            };
            let eff_hi = if hi_excl {
                hi_dt.date_naive().checked_sub_signed(one_day)?
            } else {
                hi_dt.date_naive()
            };
            let span = (eff_hi - eff_lo).num_days();
            if span >= 0 {
                let offset = if span > 0 { rng.gen_range(0..=span) } else { 0 };
                let d = eff_lo.checked_add_signed(Duration::try_days(offset)?)?;
                return Some(Value::Date(d.format("%Y-%m-%d").to_string()));
            }
            None
        }
        PrimitiveType::DateTime => {
            let (lo_dt, _) = parse_time_bound(lo, now, None)?;
            let (mut hi_dt, hi_date_only) = parse_time_bound(hi, now, None)?;
            if hi_date_only {
                hi_dt = hi_dt.checked_add_signed(Duration::try_seconds(86_399)?)?;
            }
            let one_sec = Duration::try_seconds(1)?;
            let eff_lo = if lo_excl {
                lo_dt.checked_add_signed(one_sec)?
            } else {
                lo_dt
            };
            let eff_hi = if hi_excl {
                hi_dt.checked_sub_signed(one_sec)?
            } else {
                hi_dt
            };
            let span = (eff_hi - eff_lo).num_seconds();
            if span >= 0 {
                let offset = if span > 0 { rng.gen_range(0..=span) } else { 0 };
                let dt = eff_lo.checked_add_signed(Duration::try_seconds(offset)?)?;
                return Some(Value::DateTime(dt.format("%Y-%m-%dT%H:%M:%S").to_string()));
            }
            None
        }
        PrimitiveType::Time => {
            let (lo_sec, hi_sec) = resolve_time_of_day_bounds(lo, hi, lo_excl, hi_excl, now)?;
            let picked = if hi_sec > lo_sec {
                rng.gen_range(lo_sec..=hi_sec)
            } else {
                lo_sec
            };
            let t = NaiveTime::from_num_seconds_from_midnight_opt(picked, 0)?;
            Some(Value::Time(t.format("%H:%M:%S").to_string()))
        }
        _ => None,
    }
}

fn generate_enum_def(
    def: &EnumDef,
    decorators: &[Decorator],
    rng: &mut impl Rng,
) -> Result<Value, DatjitError> {
    let values: Vec<String> = def.variants.iter().map(|v| v.value.clone()).collect();
    let any_weighted = def.variants.iter().any(|v| v.weight.is_some());
    let variant_weights = if any_weighted {
        Some(
            def.variants
                .iter()
                .map(|v| v.weight.unwrap_or(1.0))
                .collect::<Vec<f64>>(),
        )
    } else {
        None
    };
    generate_enum_values(&values, variant_weights.as_deref(), decorators, rng)
}

fn generate_enum_values(
    values: &[String],
    enum_weights: Option<&[f64]>,
    decorators: &[Decorator],
    rng: &mut impl Rng,
) -> Result<Value, DatjitError> {
    if values.is_empty() {
        return Err(DatjitError::Generation("empty enum".into()));
    }

    // 1. Field-level @dist overrides enum-level weights
    for dec in decorators {
        match dec {
            Decorator::Dist(Distribution::Categorical(probs)) if probs.len() == values.len() => {
                let idx = sample_weighted_index(probs, rng);
                return Ok(Value::String(values[idx].clone()));
            }
            Decorator::Dist(Distribution::Weighted(entries)) if !entries.is_empty() => {
                let weights: Vec<f64> = values
                    .iter()
                    .map(|val| {
                        entries
                            .iter()
                            .find(|(k, _)| k == val)
                            .map(|(_, w)| *w)
                            .unwrap_or(0.0)
                    })
                    .collect();
                let idx = sample_weighted_index(&weights, rng);
                return Ok(Value::String(values[idx].clone()));
            }
            _ => {}
        }
    }

    // 2. Named enum variant weights (EnumVariant.weight)
    if let Some(weights) = enum_weights {
        if weights.len() == values.len() {
            let idx = sample_weighted_index(weights, rng);
            return Ok(Value::String(values[idx].clone()));
        }
    }

    // 3. Uniform selection
    let idx = rng.gen_range(0..values.len());
    Ok(Value::String(values[idx].clone()))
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
            if *optional && rng.gen_bool(0.15) {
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
            if rows.is_empty() || (*optional && rng.gen_bool(0.7)) {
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
            let (raw_lo, raw_hi) = count_range(decorators, 0, 4);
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

/// Extract list length bounds from `@count` (preferred) or `@len`, defaulting to `(0, 4)`.
fn list_count_range(decorators: &[Decorator]) -> (usize, usize) {
    for dec in decorators {
        if let Decorator::Count(spec) = dec {
            return match spec {
                CountSpec::Exact(n) => (*n, *n),
                CountSpec::Range(lo, hi) => (*lo, (*hi).max(*lo)),
            };
        }
    }
    for dec in decorators {
        if let Decorator::Len(lo, hi) = dec {
            return (*lo, (*hi).max(*lo));
        }
    }
    (0, 4)
}

/// Extract a numeric range from decorators as `(f64, f64)`, if present.
fn extract_range_f64(decorators: &[Decorator]) -> Option<(f64, f64)> {
    for dec in decorators {
        if let Decorator::Range {
            lo,
            hi,
            lo_exclusive,
            hi_exclusive,
        } = dec
        {
            let lo_f = match lo {
                RangeValue::Int(n) => *n as f64,
                RangeValue::Float(n) if n.is_finite() => *n,
                _ => continue,
            };
            let hi_f = match hi {
                RangeValue::Int(n) => *n as f64,
                RangeValue::Float(n) if n.is_finite() => *n,
                _ => continue,
            };
            let range_span = (hi_f - lo_f).abs();
            let epsilon = if range_span > 0.0 {
                (range_span * 1e-9).max(1e-10)
            } else {
                1e-10
            };
            let lo_f = if *lo_exclusive { lo_f + epsilon } else { lo_f };
            let hi_f = if *hi_exclusive { hi_f - epsilon } else { hi_f };
            return Some((lo_f, hi_f));
        }
    }
    None
}

fn generate_semantic_fallback(st: &SemanticType, rng: &mut impl Rng) -> Value {
    let full = st.full_name();
    match full.as_str() {
        "person.full" => {
            let firsts = [
                "James", "Maria", "Chen", "Fatima", "Liam", "Sofia", "Alex", "Priya",
            ];
            let lasts = [
                "Smith", "Garcia", "Wang", "Patel", "Johnson", "Kim", "Santos", "Mueller",
            ];
            let f = firsts[rng.gen_range(0..firsts.len())];
            let l = lasts[rng.gen_range(0..lasts.len())];
            Value::String(format!("{f} {l}"))
        }
        "person.first" => {
            let names = [
                "James", "Maria", "Chen", "Fatima", "Liam", "Sofia", "Alex", "Priya", "Omar",
                "Yuki",
            ];
            Value::String(names[rng.gen_range(0..names.len())].into())
        }
        "person.last" => {
            let names = [
                "Smith", "Garcia", "Wang", "Patel", "Johnson", "Kim", "Santos", "Mueller",
                "Nakamura", "Ali",
            ];
            Value::String(names[rng.gen_range(0..names.len())].into())
        }
        "person.username" => Value::String(format!("user{}", rng.gen_range(100..9999))),
        "person.gender" => {
            let genders = ["female", "male", "nonbinary"];
            Value::String(genders[rng.gen_range(0..genders.len())].into())
        }
        "person.prefix" => {
            let prefixes = ["Mr.", "Ms.", "Dr.", "Prof."];
            Value::String(prefixes[rng.gen_range(0..prefixes.len())].into())
        }
        "person.dob" => {
            let year = rng.gen_range(1950..2005);
            let month = rng.gen_range(1..=12);
            let day = rng.gen_range(1..=28);
            Value::Date(format!("{year:04}-{month:02}-{day:02}"))
        }
        "person.age" => Value::Int(rng.gen_range(18..85)),
        "person.bio" => Value::String(format!(
            "Experienced professional with {}+ years in the industry.",
            rng.gen_range(1..30)
        )),
        "person.avatar" | "url.avatar" => {
            Value::String(format!("https://i.pravatar.cc/150?u={}", rng.gen_range(1..10000)))
        }
        "email" => {
            let domains = ["example.com", "test.org", "mail.net", "demo.io"];
            let user = format!("user{}", rng.gen_range(100..9999));
            Value::String(format!("{user}@{}", domains[rng.gen_range(0..domains.len())]))
        }
        "phone" | "phone.mobile" | "phone.landline" => Value::String(format!(
            "+1-555-{:03}-{:04}",
            rng.gen_range(100..999),
            rng.gen_range(1000..9999)
        )),
        "url" => Value::String(format!(
            "https://example.com/page/{}",
            rng.gen_range(1..10000)
        )),
        "url.image" => Value::String(format!(
            "https://picsum.photos/400/300?id={}",
            rng.gen_range(1..1000)
        )),
        "ipv4" => Value::String(format!(
            "{}.{}.{}.{}",
            rng.gen_range(1..255),
            rng.gen_range(0..255),
            rng.gen_range(0..255),
            rng.gen_range(1..255)
        )),
        "ipv6" => {
            let parts: Vec<String> = (0..8)
                .map(|_| format!("{:04x}", rng.gen_range(0u16..0xFFFF)))
                .collect();
            Value::String(parts.join(":"))
        }
        "mac" => {
            let parts: Vec<String> = (0..6)
                .map(|_| format!("{:02X}", rng.gen_range(0u8..255)))
                .collect();
            Value::String(parts.join(":"))
        }
        "address.full" => {
            let street_num = rng.gen_range(100..9999);
            let streets = ["Main St", "Oak Ave", "Park Blvd", "Elm Dr", "Cedar Ln"];
            let cities = ["Springfield", "Portland", "Austin", "Denver", "Seattle"];
            let states = ["IL", "OR", "TX", "CO", "WA"];
            let idx = rng.gen_range(0..cities.len());
            Value::String(format!(
                "{street_num} {}, {}, {} {}",
                streets[rng.gen_range(0..streets.len())],
                cities[idx],
                states[idx],
                rng.gen_range(10000..99999)
            ))
        }
        "address.street" => {
            let streets = [
                "Main St",
                "Oak Ave",
                "Park Blvd",
                "Elm Dr",
                "Cedar Ln",
                "Maple Way",
            ];
            Value::String(format!(
                "{} {}",
                rng.gen_range(100..9999),
                streets[rng.gen_range(0..streets.len())]
            ))
        }
        "address.city" => {
            let cities = [
                "Springfield",
                "Portland",
                "Austin",
                "Denver",
                "Seattle",
                "Chicago",
                "Miami",
            ];
            Value::String(cities[rng.gen_range(0..cities.len())].into())
        }
        "address.state" => {
            let states = ["IL", "OR", "TX", "CO", "WA", "CA", "NY", "FL"];
            Value::String(states[rng.gen_range(0..states.len())].into())
        }
        "address.zip" => Value::String(format!("{:05}", rng.gen_range(10000..99999))),
        "address.country" => {
            let countries = ["US", "CA", "GB", "DE", "FR", "JP", "AU"];
            Value::String(countries[rng.gen_range(0..countries.len())].into())
        }
        "geo.lat" => Value::Float((rng.gen_range(-90.0f64..90.0) * 10000.0).round() / 10000.0),
        "geo.lng" => Value::Float((rng.gen_range(-180.0f64..180.0) * 10000.0).round() / 10000.0),
        "timezone" => {
            let tzs = [
                "America/New_York",
                "America/Chicago",
                "America/Denver",
                "America/Los_Angeles",
                "Europe/London",
                "Asia/Tokyo",
            ];
            Value::String(tzs[rng.gen_range(0..tzs.len())].into())
        }
        "currency.usd" | "currency.eur" => {
            Value::Float((rng.gen_range(1.0f64..1000.0) * 100.0).round() / 100.0)
        }
        "credit_card" => Value::String(format!(
            "4111-{:04}-{:04}-{:04}",
            rng.gen_range(1000..9999),
            rng.gen_range(1000..9999),
            rng.gen_range(1000..9999)
        )),
        "credit_card.type" => {
            let types = ["visa", "mastercard", "amex", "discover"];
            Value::String(types[rng.gen_range(0..types.len())].into())
        }
        "text.word" => {
            let words = [
                "ephemeral",
                "quantum",
                "nexus",
                "cipher",
                "vertex",
                "axiom",
                "prism",
            ];
            Value::String(words[rng.gen_range(0..words.len())].into())
        }
        "text.sentence" => Value::String("The quick brown fox jumps over the lazy dog.".into()),
        "text.paragraph" => Value::String(
            "Lorem ipsum dolor sit amet, consectetur adipiscing elit. Sed do eiusmod tempor incididunt ut labore et dolore magna aliqua."
                .into(),
        ),
        "text.slug" => {
            let words = ["great", "new", "fast", "smart", "cool", "best"];
            let nouns = ["post", "item", "page", "article", "product"];
            Value::String(format!(
                "{}-{}-{}",
                words[rng.gen_range(0..words.len())],
                nouns[rng.gen_range(0..nouns.len())],
                rng.gen_range(1..999)
            ))
        }
        "product.title" => {
            let adjs = ["Wireless", "Smart", "Pro", "Ultra", "Mini", "Eco"];
            let nouns = [
                "Speaker",
                "Headphones",
                "Charger",
                "Display",
                "Keyboard",
                "Camera",
            ];
            Value::String(format!(
                "{} {}",
                adjs[rng.gen_range(0..adjs.len())],
                nouns[rng.gen_range(0..nouns.len())]
            ))
        }
        "product.description" => {
            Value::String("High-quality product designed for everyday use with premium features.".into())
        }
        "product.sku" | "sku" => Value::String(format!(
            "SKU-{}{}-{:04}",
            (b'A' + rng.gen_range(0..26)) as char,
            (b'A' + rng.gen_range(0..26)) as char,
            rng.gen_range(1..9999)
        )),
        "company.name" => {
            let prefixes = ["Apex", "Meridian", "Nova", "Atlas", "Zenith", "Vertex"];
            let cores = ["Tech", "Systems", "Solutions", "Digital", "Labs"];
            Value::String(format!(
                "{} {} Inc.",
                prefixes[rng.gen_range(0..prefixes.len())],
                cores[rng.gen_range(0..cores.len())]
            ))
        }
        "company.industry" => {
            let industries = [
                "Technology",
                "Healthcare",
                "Finance",
                "Manufacturing",
                "Retail",
            ];
            Value::String(industries[rng.gen_range(0..industries.len())].into())
        }
        "company.catch_phrase" => Value::String("Innovate. Integrate. Excel.".into()),
        "job.title" => {
            let levels = ["Junior", "Senior", "Lead", "Staff", "Principal"];
            let roles = [
                "Software Engineer",
                "Product Manager",
                "Data Scientist",
                "Designer",
                "Analyst",
            ];
            Value::String(format!(
                "{} {}",
                levels[rng.gen_range(0..levels.len())],
                roles[rng.gen_range(0..roles.len())]
            ))
        }
        "job.department" => {
            let depts = [
                "Engineering",
                "Product",
                "Design",
                "Marketing",
                "Sales",
                "Operations",
            ];
            Value::String(depts[rng.gen_range(0..depts.len())].into())
        }
        "color.hex" => Value::String(format!("#{:06X}", rng.gen_range(0u32..0xFFFFFF))),
        "color.rgb" => Value::String(format!(
            "rgb({}, {}, {})",
            rng.gen_range(0..256),
            rng.gen_range(0..256),
            rng.gen_range(0..256)
        )),
        "color.name" => {
            let colors = [
                "cerulean", "crimson", "emerald", "amber", "violet", "teal", "coral",
            ];
            Value::String(colors[rng.gen_range(0..colors.len())].into())
        }
        "file.name" => {
            let names = ["report", "document", "image", "data", "backup"];
            let exts = ["pdf", "docx", "png", "csv", "zip"];
            Value::String(format!(
                "{}_{}.{}",
                names[rng.gen_range(0..names.len())],
                rng.gen_range(1..999),
                exts[rng.gen_range(0..exts.len())]
            ))
        }
        "file.extension" => {
            let exts = [".pdf", ".docx", ".png", ".csv", ".zip", ".json"];
            Value::String(exts[rng.gen_range(0..exts.len())].into())
        }
        "file.mime" => {
            let mimes = [
                "application/pdf",
                "image/png",
                "text/csv",
                "application/json",
            ];
            Value::String(mimes[rng.gen_range(0..mimes.len())].into())
        }
        "slug" => Value::String(format!("item-{}", rng.gen_range(1000..9999))),
        "code" => Value::String(format!(
            "{}{}{}{:03}",
            (b'A' + rng.gen_range(0..26)) as char,
            (b'A' + rng.gen_range(0..26)) as char,
            (b'A' + rng.gen_range(0..26)) as char,
            rng.gen_range(1..999)
        )),
        "hash.md5" => {
            let hex: String = (0..32)
                .map(|_| format!("{:x}", rng.gen_range(0u8..16)))
                .collect();
            Value::String(hex)
        }
        "hash.sha256" => {
            let hex: String = (0..64)
                .map(|_| format!("{:x}", rng.gen_range(0u8..16)))
                .collect();
            Value::String(hex)
        }
        "iban" => Value::String(format!(
            "DE{:02}{:04}{:04}{:04}{:04}{:02}",
            rng.gen_range(10..99),
            rng.gen_range(1000..9999),
            rng.gen_range(1000..9999),
            rng.gen_range(1000..9999),
            rng.gen_range(1000..9999),
            rng.gen_range(10..99)
        )),
        "swift" => Value::String("COBADEFFXXX".into()),
        "ecommerce.order_status" => {
            let statuses = ["pending", "processing", "shipped", "delivered", "cancelled"];
            Value::String(statuses[rng.gen_range(0..statuses.len())].into())
        }
        "ecommerce.payment_method" => {
            let methods = ["credit_card", "debit_card", "paypal", "bank_transfer"];
            Value::String(methods[rng.gen_range(0..methods.len())].into())
        }
        "ecommerce.shipping_carrier" => {
            let carriers = ["FedEx", "UPS", "USPS", "DHL"];
            Value::String(carriers[rng.gen_range(0..carriers.len())].into())
        }
        "ecommerce.tracking_number" => Value::String(format!(
            "TRK{:012}",
            rng.gen_range(100_000_000_000u64..999_999_999_999u64)
        )),
        "ecommerce.return_reason" => {
            let reasons = [
                "defective",
                "wrong_item",
                "changed_mind",
                "damaged_in_shipping",
            ];
            Value::String(reasons[rng.gen_range(0..reasons.len())].into())
        }
        "ecommerce.discount_type" => {
            let types = [
                "percentage",
                "fixed_amount",
                "free_shipping",
                "buy_one_get_one",
            ];
            Value::String(types[rng.gen_range(0..types.len())].into())
        }
        "ecommerce.fulfillment_status" => {
            let statuses = ["unfulfilled", "fulfilled", "partially_fulfilled", "cancelled"];
            Value::String(statuses[rng.gen_range(0..statuses.len())].into())
        }
        "ecommerce.department" => {
            let depts = ["produce", "dairy eggs", "beverages", "frozen", "snacks"];
            Value::String(depts[rng.gen_range(0..depts.len())].into())
        }
        "ecommerce.aisle" => {
            let aisles = [
                "fresh fruits",
                "fresh vegetables",
                "yogurt",
                "bread",
                "cereal",
            ];
            Value::String(aisles[rng.gen_range(0..aisles.len())].into())
        }
        "ecommerce.product_category" => {
            let cats = ["Electronics", "Clothing", "Home & Garden", "Sports", "Toys"];
            Value::String(cats[rng.gen_range(0..cats.len())].into())
        }
        _ => Value::String(format!("{full}_{}", rng.gen_range(1..10000))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use datjit_core::model::DdlDocument;
    use datjit_core::ports::{FixedClock, NoopWarningSink};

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
