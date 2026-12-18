//! Composable generator passes for schema-fidelity primitives, stateful time-series
//! sequences, generation profiles, and dirty-data injection.
//!
//! Every pass adheres to the determinism contract:
//! - Opt-in passes derive **zero** RNG substreams and consume **zero** draws when unconfigured.
//! - Deterministic iteration order (`IndexMap` / slice order) everywhere.
//! - Checked/saturating arithmetic with zero `.unwrap()`/`.expect()` in production paths.

pub mod bounds;
pub mod coverage;
pub mod dirty;
pub mod lookup;
pub mod maps;
pub mod profile;
pub mod render;
pub mod stateful;

use chrono::{DateTime, NaiveDate, NaiveDateTime, SecondsFormat, Utc};

use datjit_core::types::{CompoundType, TypeExpr};
use datjit_core::value::Value;

/// Recursively unwrap [`Value::Ref`] wrappers to the underlying key value.
pub(crate) fn unwrap_ref(mut v: &Value) -> &Value {
    while let Value::Ref(_, inner) = v {
        v = inner.as_ref();
    }
    v
}

/// Recursively unwrap [`CompoundType::Nullable`] wrappers to the underlying type.
pub(crate) fn unwrap_nullable(mut ty: &TypeExpr) -> &TypeExpr {
    while let TypeExpr::Compound(CompoundType::Nullable(inner)) = ty {
        ty = inner.as_ref();
    }
    ty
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

/// Parse an ISO-8601 / RFC3339 / YYYY-MM-DD temporal string into `(DateTime<Utc>, is_date_only)`.
pub(crate) fn parse_temporal_utc(raw: &str) -> Option<(DateTime<Utc>, bool)> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(date) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return date.and_hms_opt(0, 0, 0).map(|ndt| (ndt.and_utc(), true));
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some((dt.with_timezone(&Utc), false));
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f") {
        return Some((ndt.and_utc(), false));
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S") {
        return Some((ndt.and_utc(), false));
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f") {
        return Some((ndt.and_utc(), false));
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S") {
        return Some((ndt.and_utc(), false));
    }
    None
}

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
    match unwrap_ref(v) {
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
