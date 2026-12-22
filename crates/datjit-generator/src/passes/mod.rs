//! Composable generator passes for schema-fidelity primitives, stateful time-series
//! sequences, generation profiles, and dirty-data injection.
//!
//! Every pass adheres to the determinism contract:
//! - Opt-in passes derive **zero** RNG substreams and consume **zero** draws when unconfigured.
//! - Deterministic iteration order (`IndexMap` / slice order) everywhere.
//! - Checked/saturating arithmetic with zero `.unwrap()`/`.expect()` in production paths.

pub mod aggregates;
pub mod bounds;
pub mod coverage;
pub mod deferred;
pub mod dirty;
pub mod evaluate;
pub mod key_index;
pub mod lookup;
pub mod maps;
pub mod order;
pub mod profile;
pub mod recompute;
pub mod render;
pub mod stateful;
pub mod typedefs;

use chrono::{DateTime, SecondsFormat, Utc};

use datjit_core::error::DatjitError;
use datjit_core::kinds::holds_text;
use datjit_core::model::entity::{Entity, Field};
use datjit_core::ports::GenerationProfile;
use datjit_core::types::{CompoundType, TypeExpr};
use datjit_core::value::Value;

use crate::context::GenerationContext;
use crate::decorator_apply::{coerce, nearest_allowed};
use crate::field_gen::{in_field, refer_to};
use crate::interval::multiple_of;
use crate::work::text_steps;

/// Convert a value that a pass computed for `field` of `entity` to the declared type.
///
/// Beyond [`coerce`], this writes text for every textual type, gives a field that is no
/// reference the plain key of one, turns the key of a row into a reference to it, and leaves the
/// nulls out of lists whose items are not nullable.
pub(crate) fn conform(
    value: Value,
    entity: &Entity,
    field: &Field,
    ctx: &mut GenerationContext<'_>,
) -> Result<Value, DatjitError> {
    if let Value::String(text) = &value {
        ctx.work.spend(text_steps(text.len()))?;
    }
    let ty = &field.type_expr;
    let value = refer_to(value, field, entity, ctx).map_err(|e| in_field(entity, field, e))?;
    let value = match value {
        Value::Ref(..) if !type_has_reference(ty) => value.unwrap_ref().clone(),
        // Only lists of a nullable type hold nulls.
        Value::List(mut items) if !holds_null_items(ty) => {
            items.retain(|item| !item.unwrap_ref().is_null());
            Value::List(items)
        }
        value => value,
    };
    let is_scalar = !matches!(
        value,
        Value::Null | Value::Ref(..) | Value::List(_) | Value::Map(_) | Value::Tuple(_)
    );
    let value = if is_scalar && !matches!(value, Value::String(_)) && is_text(ty) {
        Value::String(value.to_output_string())
    } else {
        value
    };
    let value = within_type(value, entity, field, ctx);
    coerce(value, ty, ctx.doc, Some(&ctx.tables)).map_err(|e| in_field(entity, field, e))
}

/// Under a profile, boundary values make computed numbers outgrow the type of their field. They
/// become the nearest value it allows; without a profile they stay an error of the schema.
pub(crate) fn within_type(
    value: Value,
    entity: &Entity,
    field: &Field,
    ctx: &mut GenerationContext<'_>,
) -> Value {
    if ctx.profile == GenerationProfile::Realistic {
        return value;
    }
    let step = multiple_of(&field.decorators);
    let Some(nearest) = nearest_allowed(&value, &field.type_expr, step) else {
        return value;
    };
    ctx.note(format!(
        "{}.{}: computed values outgrow the type under this profile and become the nearest \
         value it allows",
        entity.name, field.name
    ));
    nearest
}

fn holds_null_items(ty: &TypeExpr) -> bool {
    match ty.unwrap_nullable() {
        TypeExpr::Compound(CompoundType::List(inner)) => {
            matches!(**inner, TypeExpr::Compound(CompoundType::Nullable(_)))
        }
        _ => true,
    }
}

/// Whether single values of `ty` are text.
fn is_text(ty: &TypeExpr) -> bool {
    let is_list = matches!(
        ty.unwrap_nullable(),
        TypeExpr::Compound(CompoundType::List(_))
    );
    !is_list && holds_text(ty)
}

/// Report whether `ty` contains a [`TypeExpr::Reference`] anywhere in its structure.
pub(crate) fn type_has_reference(ty: &TypeExpr) -> bool {
    match ty {
        TypeExpr::Reference(_) => true,
        TypeExpr::Compound(CompoundType::List(inner))
        | TypeExpr::Compound(CompoundType::Nullable(inner)) => type_has_reference(inner),
        TypeExpr::Compound(CompoundType::Map(k, v)) => {
            type_has_reference(k) || type_has_reference(v)
        }
        TypeExpr::Compound(CompoundType::Tuple(elems))
        | TypeExpr::Compound(CompoundType::Union(elems)) => elems.iter().any(type_has_reference),
        _ => false,
    }
}

pub(crate) use datjit_core::temporal::parse_temporal_utc;

/// Format a UTC timestamp as canonical RFC3339 (`Z` suffix, fractional seconds only when nonzero).
pub(crate) fn format_datetime_rfc3339_utc(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

/// Convert an `f64` to `i64` saturating at `[i64::MIN, i64::MAX]` for non-finite or
/// out-of-range inputs.
pub(crate) fn float_to_i64_saturating(f: f64) -> i64 {
    if !f.is_finite() {
        return if f.is_sign_negative() {
            i64::MIN
        } else {
            i64::MAX
        };
    }
    if f >= i64::MAX as f64 {
        i64::MAX
    } else if f <= i64::MIN as f64 {
        i64::MIN
    } else {
        f as i64
    }
}

/// Short human-readable string representation used for `@map` keys and fallback rendering.
///
/// Unlike [`Value::to_output_string`], floats are formatted without forced `.2` truncation so
/// map keys such as `1.5=high` or `10=ten` match cleanly.
pub(crate) fn value_display(v: &Value) -> String {
    match v.unwrap_ref() {
        Value::String(s) => s.clone(),
        Value::Int(n) => n.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Decimal(d) => d.to_string(),
        Value::Uuid(s) | Value::Date(s) | Value::Time(s) | Value::Duration(s) => s.clone(),
        Value::DateTime(s) => parse_temporal_utc(s)
            .map(|(dt, _)| dt.format("%Y-%m-%dT%H:%M:%S").to_string())
            .unwrap_or_else(|| s.clone()),
        other => lookup::lookup_key(other),
    }
}
