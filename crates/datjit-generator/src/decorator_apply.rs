//! Post-generation decorator shaping: `@len`, `@not_empty`, `@default`, `@range`
//! (numeric, exact `Decimal`, and `Date`/`DateTime`/`Time` with `now±Nd`), `@min`,
//! `@max`, and Euclidean `@multiple_of` with 4-pass range snapping.

use std::str::FromStr;

use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc};
use rand::Rng;
use rust_decimal::Decimal;

use datjit_core::error::DatjitError;
use datjit_core::model::decorator::{BoundTarget, Decorator, LiteralValue, RangeValue};
use datjit_core::model::entity::Field;
use datjit_core::ports::{Clock, FixedClock};
use datjit_core::types::{CompoundType, PrimitiveType, TypeExpr};
use datjit_core::value::Value;

use crate::primitive_gen::{scale_decimal_bound, to_exact_scale};

const ALPHANUM: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

/// Apply decorator constraints using the canonical fixed clock.
pub fn apply_decorators(
    value: Value,
    field: &Field,
    rng: &mut impl Rng,
) -> Result<Value, DatjitError> {
    apply_decorators_at(value, field, FixedClock::default().now(), rng)
}

/// Apply decorator constraints to a generated value anchored at `now`.
///
/// 4-pass order:
/// 1. Non-range / non-`multiple_of` decorators (`@len`, `@not_empty`, `@default`)
/// 2. `@range` / `@min` / `@max` (including exact `Decimal` and temporal bounds)
/// 3. `@multiple_of`
/// 4. Re-snap multiples back inside `@range` / `@min` / `@max` using Euclidean floor/ceil
pub fn apply_decorators_at(
    value: Value,
    field: &Field,
    now: DateTime<Utc>,
    rng: &mut impl Rng,
) -> Result<Value, DatjitError> {
    let mut val = value;
    let has_multiple_of = field
        .decorators
        .iter()
        .any(|d| matches!(d, Decorator::MultipleOf(_)));

    // Pass 1a: apply `@default` before `@not_empty` so explicit defaults win over random placeholders
    for dec in &field.decorators {
        if let Decorator::Default(lit) = dec {
            val = apply_default(val, lit)?;
        }
    }

    // Pass 1b: apply `@not_empty` before `@len` and other shaping decorators so recovered values
    // still satisfy `@len` / other constraints regardless of declaration order.
    for dec in &field.decorators {
        if matches!(dec, Decorator::NotEmpty) {
            val = apply_not_empty(val, rng)?;
        }
    }

    // Pass 1c: remaining non-range, non-multipleOf decorators
    for dec in &field.decorators {
        if matches!(
            dec,
            Decorator::Min { .. }
                | Decorator::Max { .. }
                | Decorator::Range { .. }
                | Decorator::MultipleOf(_)
                | Decorator::Values(_)
                | Decorator::Default(_)
                | Decorator::NotEmpty
        ) {
            continue;
        }
        val = apply_single_decorator(val, dec, now, rng)?;
    }

    // Pass 2: range / min / max
    for dec in &field.decorators {
        if matches!(
            dec,
            Decorator::Min { .. } | Decorator::Max { .. } | Decorator::Range { .. }
        ) {
            val = apply_single_decorator(val, dec, now, rng)?;
        }
    }

    // Pass 3: multipleOf
    for dec in &field.decorators {
        if let Decorator::MultipleOf(step) = dec {
            val = apply_multiple_of(val, *step)?;
        }
    }

    // Pass 4: re-snap to a valid multiple within range/min/max bounds
    if has_multiple_of {
        let step = field.decorators.iter().find_map(|d| match d {
            Decorator::MultipleOf(s) => Some(*s),
            _ => None,
        });
        if let Some(step) = step {
            for dec in &field.decorators {
                match dec {
                    Decorator::Range {
                        lo,
                        hi,
                        lo_exclusive,
                        hi_exclusive,
                    } => {
                        val = snap_multiple_to_range(
                            val,
                            lo,
                            hi,
                            *lo_exclusive,
                            *hi_exclusive,
                            step,
                        )?;
                    }
                    Decorator::Min {
                        value: BoundTarget::Literal(min_val),
                        exclusive,
                    } => {
                        val = apply_min(val, min_val, *exclusive)?;
                        val = snap_up_to_multiple(val, step);
                    }
                    Decorator::Max {
                        value: BoundTarget::Literal(max_val),
                        exclusive,
                    } => {
                        val = apply_max(val, max_val, *exclusive)?;
                        val = snap_down_to_multiple(val, step);
                    }
                    _ => {}
                }
            }
        }
    }

    Ok(val)
}

/// Sample one value from `@values(...)`, coercing literals to match `type_expr`.
pub fn apply_values(
    allowed: &[String],
    type_expr: &TypeExpr,
    rng: &mut impl Rng,
) -> Result<Value, DatjitError> {
    if allowed.is_empty() {
        return Err(DatjitError::Generation(
            "@values decorator has empty value list".into(),
        ));
    }
    let idx = rng.gen_range(0..allowed.len());
    Ok(parse_typed_literal(&allowed[idx], type_expr))
}

/// Parse a literal string from `@values(...)` into a typed [`Value`] guided by `type_expr`.
pub fn parse_typed_literal(raw: &str, type_expr: &TypeExpr) -> Value {
    let stripped = strip_quotes(raw.trim());
    let unwrapped = unwrap_nullable(type_expr);

    match unwrapped {
        TypeExpr::Primitive(PrimitiveType::Int(_)) => {
            if let Ok(n) = stripped.parse::<i64>() {
                return Value::Int(n);
            }
            if let Ok(f) = stripped.parse::<f64>() {
                if f.is_finite() {
                    return Value::Int(f.round() as i64);
                }
            }
            Value::String(stripped.to_string())
        }
        TypeExpr::Primitive(PrimitiveType::Float(_)) => stripped
            .parse::<f64>()
            .map(Value::Float)
            .unwrap_or_else(|_| Value::String(stripped.to_string())),
        TypeExpr::Primitive(PrimitiveType::Decimal(_, scale)) => Decimal::from_str(stripped)
            .map(|d| Value::Decimal(to_exact_scale(d, u32::from(*scale))))
            .unwrap_or_else(|_| Value::String(stripped.to_string())),
        TypeExpr::Primitive(PrimitiveType::Bool) => match stripped.to_ascii_lowercase().as_str() {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            _ => Value::String(stripped.to_string()),
        },
        TypeExpr::Primitive(PrimitiveType::String(_)) => Value::String(stripped.to_string()),
        _ => {
            // If explicitly quoted in source, preserve as string
            let trimmed = raw.trim();
            if (trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2)
                || (trimmed.starts_with('\'') && trimmed.ends_with('\'') && trimmed.len() >= 2)
            {
                return Value::String(stripped.to_string());
            }
            if stripped.eq_ignore_ascii_case("true") {
                return Value::Bool(true);
            }
            if stripped.eq_ignore_ascii_case("false") {
                return Value::Bool(false);
            }
            if let Ok(n) = stripped.parse::<i64>() {
                return Value::Int(n);
            }
            if let Ok(f) = stripped.parse::<f64>() {
                return Value::Float(f);
            }
            Value::String(stripped.to_string())
        }
    }
}

fn strip_quotes(s: &str) -> &str {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn unwrap_nullable(ty: &TypeExpr) -> &TypeExpr {
    match ty {
        TypeExpr::Compound(CompoundType::Nullable(inner)) => unwrap_nullable(inner),
        other => other,
    }
}

fn apply_single_decorator(
    value: Value,
    decorator: &Decorator,
    now: DateTime<Utc>,
    rng: &mut impl Rng,
) -> Result<Value, DatjitError> {
    match decorator {
        Decorator::Min {
            value: BoundTarget::Literal(range_val),
            exclusive,
        } => apply_min(value, range_val, *exclusive),
        Decorator::Max {
            value: BoundTarget::Literal(range_val),
            exclusive,
        } => apply_max(value, range_val, *exclusive),
        Decorator::Range {
            lo,
            hi,
            lo_exclusive,
            hi_exclusive,
        } => apply_range(value, lo, hi, *lo_exclusive, *hi_exclusive, now),
        Decorator::MultipleOf(step) => apply_multiple_of(value, *step),
        Decorator::Len(lo, hi) => apply_len(value, *lo, *hi, rng),
        Decorator::NotEmpty => apply_not_empty(value, rng),
        Decorator::Default(lit) => apply_default(value, lit),
        _ => Ok(value),
    }
}

fn range_value_to_decimal(rv: &RangeValue) -> Option<Decimal> {
    match rv {
        RangeValue::Int(n) => Some(Decimal::from(*n)),
        RangeValue::Float(f) if f.is_finite() => Decimal::from_str(&format!("{f}")).ok(),
        _ => None,
    }
}

fn range_value_to_f64(rv: &RangeValue) -> Option<f64> {
    match rv {
        RangeValue::Int(n) => Some(*n as f64),
        RangeValue::Float(f) if f.is_finite() => Some(*f),
        _ => None,
    }
}

fn apply_min(value: Value, min_val: &RangeValue, exclusive: bool) -> Result<Value, DatjitError> {
    match (&value, min_val) {
        (Value::Int(n), RangeValue::Int(min)) => {
            let effective = if exclusive {
                min.saturating_add(1)
            } else {
                *min
            };
            Ok(Value::Int((*n).max(effective)))
        }
        (Value::Decimal(d), rv) => {
            let Some(min_d) = range_value_to_decimal(rv) else {
                return Ok(value);
            };
            let scale = d.scale();
            let step = Decimal::new(1, scale);
            let effective = if exclusive {
                min_d.checked_add(step).unwrap_or(Decimal::MAX)
            } else {
                min_d
            };
            let scaled = scale_decimal_bound(effective, scale, true);
            if *d < scaled {
                Ok(Value::Decimal(scaled))
            } else {
                Ok(value)
            }
        }
        (Value::Float(n), rv) => {
            let Some(min_f) = range_value_to_f64(rv) else {
                return Ok(value);
            };
            let effective = if exclusive {
                min_f + min_f.abs().max(1.0) * 1e-9
            } else {
                min_f
            };
            Ok(Value::Float(n.max(effective)))
        }
        (Value::Int(n), RangeValue::Float(min)) => {
            let effective = if exclusive {
                *min + min.abs().max(1.0) * 1e-9
            } else {
                *min
            };
            Ok(Value::Float((*n as f64).max(effective)))
        }
        _ => Ok(value),
    }
}

fn apply_max(value: Value, max_val: &RangeValue, exclusive: bool) -> Result<Value, DatjitError> {
    match (&value, max_val) {
        (Value::Int(n), RangeValue::Int(max)) => {
            let effective = if exclusive {
                max.saturating_sub(1)
            } else {
                *max
            };
            Ok(Value::Int((*n).min(effective)))
        }
        (Value::Decimal(d), rv) => {
            let Some(max_d) = range_value_to_decimal(rv) else {
                return Ok(value);
            };
            let scale = d.scale();
            let step = Decimal::new(1, scale);
            let effective = if exclusive {
                max_d.checked_sub(step).unwrap_or(Decimal::MIN)
            } else {
                max_d
            };
            let scaled = scale_decimal_bound(effective, scale, false);
            if *d > scaled {
                Ok(Value::Decimal(scaled))
            } else {
                Ok(value)
            }
        }
        (Value::Float(n), rv) => {
            let Some(max_f) = range_value_to_f64(rv) else {
                return Ok(value);
            };
            let effective = if exclusive {
                max_f - max_f.abs().max(1.0) * 1e-9
            } else {
                max_f
            };
            Ok(Value::Float(n.min(effective)))
        }
        (Value::Int(n), RangeValue::Float(max)) => {
            let effective = if exclusive {
                *max - max.abs().max(1.0) * 1e-9
            } else {
                *max
            };
            Ok(Value::Float((*n as f64).min(effective)))
        }
        _ => Ok(value),
    }
}

/// Clamp a `Decimal` value to exact decimal bounds, preserving its scale and
/// stepping exclusive endpoints inward by `10^-scale` (rounding `lo` up / `hi` down).
pub fn apply_decimal_range(
    val: Decimal,
    lo: &RangeValue,
    hi: &RangeValue,
    lo_exclusive: bool,
    hi_exclusive: bool,
) -> Decimal {
    let (Some(lo_d), Some(hi_d)) = (range_value_to_decimal(lo), range_value_to_decimal(hi)) else {
        return val;
    };
    let scale = val.scale();
    let step = Decimal::new(1, scale);
    let eff_lo = scale_decimal_bound(
        if lo_exclusive {
            lo_d.checked_add(step).unwrap_or(Decimal::MAX)
        } else {
            lo_d
        },
        scale,
        true,
    );
    let eff_hi = scale_decimal_bound(
        if hi_exclusive {
            hi_d.checked_sub(step).unwrap_or(Decimal::MIN)
        } else {
            hi_d
        },
        scale,
        false,
    );
    if eff_hi < eff_lo {
        return val;
    }
    if val < eff_lo {
        eff_lo
    } else if val > eff_hi {
        eff_hi
    } else {
        val
    }
}

fn apply_range(
    value: Value,
    lo: &RangeValue,
    hi: &RangeValue,
    lo_exclusive: bool,
    hi_exclusive: bool,
    now: DateTime<Utc>,
) -> Result<Value, DatjitError> {
    match &value {
        Value::Int(n) => {
            if let (RangeValue::Int(lo_i), RangeValue::Int(hi_i)) = (lo, hi) {
                let eff_lo = if lo_exclusive {
                    lo_i.saturating_add(1)
                } else {
                    *lo_i
                };
                let eff_hi = if hi_exclusive {
                    hi_i.saturating_sub(1)
                } else {
                    *hi_i
                };
                if eff_lo <= eff_hi {
                    return Ok(Value::Int((*n).clamp(eff_lo, eff_hi)));
                }
            }
            Ok(value)
        }
        Value::Float(n) => {
            if let (Some(lo_f), Some(hi_f)) = (range_value_to_f64(lo), range_value_to_f64(hi)) {
                let epsilon = ((hi_f - lo_f).abs() * 1e-9).max(1e-10);
                let eff_lo = if lo_exclusive { lo_f + epsilon } else { lo_f };
                let eff_hi = if hi_exclusive { hi_f - epsilon } else { hi_f };
                if eff_lo <= eff_hi {
                    return Ok(Value::Float(n.clamp(eff_lo, eff_hi)));
                }
            }
            Ok(value)
        }
        Value::Decimal(d) => Ok(Value::Decimal(apply_decimal_range(
            *d,
            lo,
            hi,
            lo_exclusive,
            hi_exclusive,
        ))),
        Value::Date(_) | Value::DateTime(_) | Value::Time(_) => Ok(apply_time_range(
            value,
            lo,
            hi,
            lo_exclusive,
            hi_exclusive,
            now,
        )),
        _ => Ok(value),
    }
}

/// Parse a temporal [`RangeValue`] bound relative to `now` (and optional sample date for `HH:MM:SS`).
/// Returns `(timestamp_utc, is_date_only)`.
pub fn parse_time_bound(
    rv: &RangeValue,
    now: DateTime<Utc>,
    sample_date: Option<NaiveDate>,
) -> Option<(DateTime<Utc>, bool)> {
    match rv {
        RangeValue::Now => Some((now, false)),
        RangeValue::Relative(rel) => parse_relative_time(rel, now).map(|dt| (dt, false)),
        RangeValue::Date(raw) => {
            let s = raw.trim();
            if s.eq_ignore_ascii_case("now") {
                return Some((now, false));
            }
            if let Some(dt) = parse_relative_time(s, now) {
                return Some((dt, false));
            }
            if let Ok(nd) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
                return nd.and_hms_opt(0, 0, 0).map(|ndt| (ndt.and_utc(), true));
            }
            if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
                return Some((dt.with_timezone(&Utc), false));
            }
            if let Ok(ndt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S") {
                return Some((ndt.and_utc(), false));
            }
            if let Ok(ndt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f") {
                return Some((ndt.and_utc(), false));
            }
            if let Ok(nt) = NaiveTime::parse_from_str(s, "%H:%M:%S") {
                let d = sample_date.unwrap_or_else(|| now.date_naive());
                return Some((d.and_time(nt).and_utc(), false));
            }
            None
        }
        _ => None,
    }
}

/// Parse relative expressions such as `"now-90d"`, `"now+30d"`, `"now-1y"`, `"now+3m"`, `"now-24h"`.
/// Uses checked duration arithmetic so extreme/untrusted offsets return `None` instead of panicking.
pub fn parse_relative_time(raw: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let s = raw.trim();
    let rest = s
        .strip_prefix("now")
        .or_else(|| s.strip_prefix("NOW"))?
        .trim();
    if rest.is_empty() {
        return Some(now);
    }
    let (sign, mag_unit) = if let Some(r) = rest.strip_prefix('+') {
        (1i64, r.trim())
    } else {
        let r = rest.strip_prefix('-')?;
        (-1i64, r.trim())
    };
    if mag_unit.len() < 2 {
        return None;
    }
    let unit = mag_unit.chars().last()?;
    let num_str = &mag_unit[..mag_unit.len() - unit.len_utf8()];
    let n: i64 = num_str.trim().parse().ok()?;
    let signed = sign.checked_mul(n)?;
    let delta = match unit {
        'd' | 'D' => Duration::try_days(signed)?,
        'w' | 'W' => Duration::try_days(signed.checked_mul(7)?)?,
        'm' | 'M' => Duration::try_days(signed.checked_mul(30)?)?,
        'y' | 'Y' => Duration::try_days(signed.checked_mul(365)?)?,
        'h' | 'H' => Duration::try_hours(signed)?,
        's' | 'S' => Duration::try_seconds(signed)?,
        _ => return None,
    };
    now.checked_add_signed(delta)
}

/// Resolve time-of-day `@range` bounds into inclusive seconds-from-midnight `(lo_sec, hi_sec)`
/// within `0..=86_399`, preventing midnight wraparound on exclusive endpoints.
pub fn resolve_time_of_day_bounds(
    lo: &RangeValue,
    hi: &RangeValue,
    lo_exclusive: bool,
    hi_exclusive: bool,
    now: DateTime<Utc>,
) -> Option<(u32, u32)> {
    let (lo_dt, _) = parse_time_bound(lo, now, Some(now.date_naive()))?;
    let (hi_dt, _) = parse_time_bound(hi, now, Some(now.date_naive()))?;
    let mut eff_lo = i64::from(lo_dt.time().num_seconds_from_midnight());
    let mut eff_hi = i64::from(hi_dt.time().num_seconds_from_midnight());
    if lo_exclusive {
        eff_lo += 1;
    }
    if hi_exclusive {
        eff_hi -= 1;
    }
    if eff_lo < 0 || eff_hi > 86_399 || eff_lo > eff_hi {
        return None;
    }
    Some((eff_lo as u32, eff_hi as u32))
}

/// Clamp `Value::Date`, `Value::DateTime`, or `Value::Time` to temporal `@range` bounds.
pub fn apply_time_range(
    value: Value,
    lo: &RangeValue,
    hi: &RangeValue,
    lo_exclusive: bool,
    hi_exclusive: bool,
    now: DateTime<Utc>,
) -> Value {
    match &value {
        Value::Date(s) => {
            let Some(sample_d) = NaiveDate::parse_from_str(s, "%Y-%m-%d").ok() else {
                return value;
            };
            let (Some((lo_dt, _)), Some((hi_dt, _))) = (
                parse_time_bound(lo, now, Some(sample_d)),
                parse_time_bound(hi, now, Some(sample_d)),
            ) else {
                return value;
            };
            let Some(one_day) = Duration::try_days(1) else {
                return value;
            };
            let eff_lo = if lo_exclusive {
                let Some(d) = lo_dt.date_naive().checked_add_signed(one_day) else {
                    return value;
                };
                d
            } else {
                lo_dt.date_naive()
            };
            let eff_hi = if hi_exclusive {
                let Some(d) = hi_dt.date_naive().checked_sub_signed(one_day) else {
                    return value;
                };
                d
            } else {
                hi_dt.date_naive()
            };
            if eff_hi < eff_lo {
                return value;
            }
            let clamped = sample_d.clamp(eff_lo, eff_hi);
            Value::Date(clamped.format("%Y-%m-%d").to_string())
        }
        Value::DateTime(s) => {
            let Some(sample_dt) = crate::expr_eval::parse_datetime_utc(s) else {
                return value;
            };
            let (Some((lo_dt, _)), Some((mut hi_dt, hi_date_only))) = (
                parse_time_bound(lo, now, Some(sample_dt.date_naive())),
                parse_time_bound(hi, now, Some(sample_dt.date_naive())),
            ) else {
                return value;
            };
            if hi_date_only {
                let Some(eod) = Duration::try_seconds(86_399) else {
                    return value;
                };
                let Some(next) = hi_dt.checked_add_signed(eod) else {
                    return value;
                };
                hi_dt = next;
            }
            let Some(one_sec) = Duration::try_seconds(1) else {
                return value;
            };
            let eff_lo = if lo_exclusive {
                let Some(dt) = lo_dt.checked_add_signed(one_sec) else {
                    return value;
                };
                dt
            } else {
                lo_dt
            };
            let eff_hi = if hi_exclusive {
                let Some(dt) = hi_dt.checked_sub_signed(one_sec) else {
                    return value;
                };
                dt
            } else {
                hi_dt
            };
            if eff_hi < eff_lo {
                return value;
            }
            let clamped = sample_dt.clamp(eff_lo, eff_hi);
            if s.ends_with('Z') || s.contains('+') {
                Value::DateTime(clamped.to_rfc3339())
            } else {
                Value::DateTime(clamped.format("%Y-%m-%dT%H:%M:%S").to_string())
            }
        }
        Value::Time(s) => {
            let Some(sample_t) = NaiveTime::parse_from_str(s, "%H:%M:%S").ok() else {
                return value;
            };
            let Some((lo_sec, hi_sec)) =
                resolve_time_of_day_bounds(lo, hi, lo_exclusive, hi_exclusive, now)
            else {
                return value;
            };
            let clamped_sec = sample_t.num_seconds_from_midnight().clamp(lo_sec, hi_sec);
            let Some(clamped) = NaiveTime::from_num_seconds_from_midnight_opt(clamped_sec, 0)
            else {
                return value;
            };
            Value::Time(clamped.format("%H:%M:%S").to_string())
        }
        _ => value,
    }
}

/// Smallest multiple of `step.abs()` that is `>= n` (Euclidean ceiling).
fn ceil_multiple_i64(n: i64, step: i64) -> i64 {
    let s = step.abs();
    if s == 0 {
        return n;
    }
    let rem = n.rem_euclid(s);
    if rem == 0 {
        n
    } else {
        n.saturating_add(s - rem)
    }
}

/// Largest multiple of `step.abs()` that is `<= n` (Euclidean floor).
fn floor_multiple_i64(n: i64, step: i64) -> i64 {
    let s = step.abs();
    if s == 0 {
        return n;
    }
    let rem = n.rem_euclid(s);
    n.saturating_sub(rem)
}

fn apply_multiple_of(value: Value, step: f64) -> Result<Value, DatjitError> {
    if !step.is_finite() || step == 0.0 {
        return Ok(value);
    }
    match value {
        Value::Int(n) => {
            let step_i = step.abs() as i64;
            if step_i != 0 {
                let rounded = (n as f64 / step_i as f64).round() as i64;
                Ok(Value::Int(rounded.saturating_mul(step_i)))
            } else {
                Ok(Value::Int(n))
            }
        }
        Value::Float(n) => {
            let s = step.abs();
            Ok(Value::Float((n / s).round() * s))
        }
        Value::Decimal(d) => {
            if let Ok(step_d) = Decimal::from_str(&format!("{}", step.abs())) {
                if !step_d.is_zero() {
                    let scale = d.scale();
                    if let Some(snapped) = d
                        .checked_div(step_d)
                        .and_then(|q| q.round_dp(0).checked_mul(step_d))
                    {
                        return Ok(Value::Decimal(to_exact_scale(snapped, scale)));
                    }
                }
            }
            Ok(Value::Decimal(d))
        }
        _ => Ok(value),
    }
}

/// Snap a value to a valid multiple of `step` that falls within `[lo, hi]`,
/// using Euclidean floor/ceil division so negative bounds work accurately.
fn snap_multiple_to_range(
    value: Value,
    lo: &RangeValue,
    hi: &RangeValue,
    lo_exclusive: bool,
    hi_exclusive: bool,
    step: f64,
) -> Result<Value, DatjitError> {
    if !step.is_finite() || step == 0.0 {
        return Ok(value);
    }
    let abs_step = step.abs();

    match (&value, lo, hi) {
        (Value::Int(n), RangeValue::Int(lo_i), RangeValue::Int(hi_i)) => {
            let step_i = abs_step as i64;
            if step_i == 0 {
                return Ok(value);
            }
            let eff_lo = if lo_exclusive {
                lo_i.saturating_add(1)
            } else {
                *lo_i
            };
            let eff_hi = if hi_exclusive {
                hi_i.saturating_sub(1)
            } else {
                *hi_i
            };
            if eff_lo > eff_hi {
                return Ok(value);
            }
            let mut v = *n;
            if v < eff_lo {
                v = ceil_multiple_i64(eff_lo, step_i);
            } else if v > eff_hi {
                v = floor_multiple_i64(eff_hi, step_i);
            }
            Ok(Value::Int(v.clamp(eff_lo, eff_hi)))
        }
        (Value::Float(n), _, _) => {
            let (Some(lo_f), Some(hi_f)) = (range_value_to_f64(lo), range_value_to_f64(hi)) else {
                return Ok(value);
            };
            let epsilon = ((hi_f - lo_f).abs() * 1e-9).max(1e-10);
            let eff_lo = if lo_exclusive { lo_f + epsilon } else { lo_f };
            let eff_hi = if hi_exclusive { hi_f - epsilon } else { hi_f };
            if eff_lo > eff_hi {
                return Ok(value);
            }
            let mut v = *n;
            if v < eff_lo {
                v = (eff_lo / abs_step).ceil() * abs_step;
            } else if v > eff_hi {
                v = (eff_hi / abs_step).floor() * abs_step;
            }
            Ok(Value::Float(v.clamp(eff_lo, eff_hi)))
        }
        (Value::Decimal(d), _, _) => {
            let (Some(lo_d), Some(hi_d)) = (range_value_to_decimal(lo), range_value_to_decimal(hi))
            else {
                return Ok(value);
            };
            let Ok(step_d) = Decimal::from_str(&format!("{abs_step}")) else {
                return Ok(value);
            };
            if step_d.is_zero() {
                return Ok(value);
            }
            let scale = d.scale();
            let eps = Decimal::new(1, scale);
            let eff_lo = if lo_exclusive {
                lo_d.checked_add(eps).unwrap_or(Decimal::MAX)
            } else {
                lo_d
            };
            let eff_hi = if hi_exclusive {
                hi_d.checked_sub(eps).unwrap_or(Decimal::MIN)
            } else {
                hi_d
            };
            if eff_lo > eff_hi {
                return Ok(value);
            }
            let mut v = *d;
            if v < eff_lo {
                v = eff_lo
                    .checked_div(step_d)
                    .and_then(|q| q.ceil().checked_mul(step_d))
                    .unwrap_or(eff_lo);
            } else if v > eff_hi {
                v = eff_hi
                    .checked_div(step_d)
                    .and_then(|q| q.floor().checked_mul(step_d))
                    .unwrap_or(eff_hi);
            }
            let clamped = v.clamp(eff_lo, eff_hi);
            Ok(Value::Decimal(to_exact_scale(clamped, scale)))
        }
        _ => Ok(value),
    }
}

fn snap_up_to_multiple(value: Value, step: f64) -> Value {
    if !step.is_finite() || step == 0.0 {
        return value;
    }
    let abs_step = step.abs();
    match value {
        Value::Int(n) => {
            let step_i = abs_step as i64;
            if step_i != 0 {
                Value::Int(ceil_multiple_i64(n, step_i))
            } else {
                Value::Int(n)
            }
        }
        Value::Float(n) => Value::Float((n / abs_step).ceil() * abs_step),
        Value::Decimal(d) => {
            if let Ok(step_d) = Decimal::from_str(&format!("{abs_step}")) {
                if !step_d.is_zero() {
                    let scale = d.scale();
                    if let Some(snapped) = d
                        .checked_div(step_d)
                        .and_then(|q| q.ceil().checked_mul(step_d))
                    {
                        return Value::Decimal(to_exact_scale(snapped, scale));
                    }
                }
            }
            Value::Decimal(d)
        }
        v => v,
    }
}

fn snap_down_to_multiple(value: Value, step: f64) -> Value {
    if !step.is_finite() || step == 0.0 {
        return value;
    }
    let abs_step = step.abs();
    match value {
        Value::Int(n) => {
            let step_i = abs_step as i64;
            if step_i != 0 {
                Value::Int(floor_multiple_i64(n, step_i))
            } else {
                Value::Int(n)
            }
        }
        Value::Float(n) => Value::Float((n / abs_step).floor() * abs_step),
        Value::Decimal(d) => {
            if let Ok(step_d) = Decimal::from_str(&format!("{abs_step}")) {
                if !step_d.is_zero() {
                    let scale = d.scale();
                    if let Some(snapped) = d
                        .checked_div(step_d)
                        .and_then(|q| q.floor().checked_mul(step_d))
                    {
                        return Value::Decimal(to_exact_scale(snapped, scale));
                    }
                }
            }
            Value::Decimal(d)
        }
        v => v,
    }
}

/// UTF-8 safe `@len(N)` / `@len(lo..hi)` shaping for strings and lists.
///
/// - For strings: measures Unicode scalar values (`.chars().count()`), truncating via
///   `.chars().take(target)` (never panicking on multi-byte boundaries) and padding with
///   random alphanumeric characters to a deterministic target length in `[lo, hi]`.
/// - For lists: preserves existing list `@len` trimming/padding behavior.
fn apply_len(value: Value, lo: usize, hi: usize, rng: &mut impl Rng) -> Result<Value, DatjitError> {
    let hi = hi.max(lo);
    match value {
        Value::String(s) => {
            let char_len = s.chars().count();
            if char_len >= lo && char_len <= hi {
                return Ok(Value::String(s));
            }
            let target = if lo == hi { lo } else { rng.gen_range(lo..=hi) };
            if char_len > target {
                Ok(Value::String(s.chars().take(target).collect()))
            } else {
                let mut padded = s;
                let missing = target - char_len;
                padded.reserve(missing);
                for _ in 0..missing {
                    let ch = ALPHANUM[rng.gen_range(0..ALPHANUM.len())] as char;
                    padded.push(ch);
                }
                Ok(Value::String(padded))
            }
        }
        Value::List(items) => {
            let len = items.len();
            if len > hi {
                Ok(Value::List(items[..hi].to_vec()))
            } else if len < lo {
                let mut padded = items;
                while padded.len() < lo {
                    padded.push(Value::Null);
                }
                Ok(Value::List(padded))
            } else {
                Ok(Value::List(items))
            }
        }
        _ => Ok(value),
    }
}

fn apply_not_empty(value: Value, rng: &mut impl Rng) -> Result<Value, DatjitError> {
    match &value {
        Value::String(s) if s.is_empty() => {
            let len = rng.gen_range(3..10);
            let placeholder: String = (0..len)
                .map(|_| (b'a' + rng.gen_range(0..26)) as char)
                .collect();
            Ok(Value::String(placeholder))
        }
        Value::List(items) if items.is_empty() => Ok(Value::List(vec![Value::Null])),
        Value::Null => {
            let len = rng.gen_range(3..10);
            let placeholder: String = (0..len)
                .map(|_| (b'a' + rng.gen_range(0..26)) as char)
                .collect();
            Ok(Value::String(placeholder))
        }
        _ => Ok(value),
    }
}

fn apply_default(value: Value, default_val: &LiteralValue) -> Result<Value, DatjitError> {
    if value.is_null() {
        Ok(literal_to_value(default_val))
    } else {
        Ok(value)
    }
}

fn literal_to_value(lit: &LiteralValue) -> Value {
    match lit {
        LiteralValue::String(s) => Value::String(s.clone()),
        LiteralValue::Int(n) => Value::Int(*n),
        LiteralValue::Float(f) => Value::Float(*f),
        LiteralValue::Bool(b) => Value::Bool(*b),
        LiteralValue::Null => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::SeededRng;
    use datjit_core::model::entity::Field;
    use datjit_core::types::{PrimitiveType, TypeExpr};

    fn make_field(name: &str, decorators: Vec<Decorator>) -> Field {
        Field::new(name, TypeExpr::Primitive(PrimitiveType::Int(None))).with_decorators(decorators)
    }

    #[test]
    fn test_min_and_max_clamp_inclusive_and_exclusive() {
        let mut rng = SeededRng::new(1);

        let f_min = make_field(
            "age",
            vec![Decorator::Min {
                value: BoundTarget::Literal(RangeValue::Int(0)),
                exclusive: false,
            }],
        );
        assert_eq!(
            apply_decorators(Value::Int(-5), &f_min, &mut rng).unwrap(),
            Value::Int(0)
        );
        assert_eq!(
            apply_decorators(Value::Int(10), &f_min, &mut rng).unwrap(),
            Value::Int(10)
        );

        let f_emin = make_field(
            "age",
            vec![Decorator::Min {
                value: BoundTarget::Literal(RangeValue::Int(0)),
                exclusive: true,
            }],
        );
        assert_eq!(
            apply_decorators(Value::Int(0), &f_emin, &mut rng).unwrap(),
            Value::Int(1)
        );

        let f_max = make_field(
            "score",
            vec![Decorator::Max {
                value: BoundTarget::Literal(RangeValue::Int(100)),
                exclusive: true,
            }],
        );
        assert_eq!(
            apply_decorators(Value::Int(100), &f_max, &mut rng).unwrap(),
            Value::Int(99)
        );
    }

    #[test]
    fn test_utf8_safe_len_exact_and_range() {
        let mut rng = SeededRng::new(42);

        // Multi-byte UTF-8 truncation must NOT panic!
        let f_utf8 = make_field("text", vec![Decorator::Len(3, 3)]);
        let res = apply_decorators(Value::String("café☕🎉!".into()), &f_utf8, &mut rng).unwrap();
        assert_eq!(res, Value::String("caf".into()));

        let f_utf8_4 = make_field("text", vec![Decorator::Len(4, 4)]);
        let res4 =
            apply_decorators(Value::String("café☕🎉!".into()), &f_utf8_4, &mut rng).unwrap();
        assert_eq!(res4, Value::String("café".into()));

        // Range truncation picks a target length in [lo, hi]
        let f_range = make_field("code", vec![Decorator::Len(2, 5)]);
        let trunc = apply_decorators(Value::String("toolong".into()), &f_range, &mut rng).unwrap();
        if let Value::String(s) = trunc {
            assert!((2..=5).contains(&s.chars().count()), "got '{s}'");
            assert!("toolong".starts_with(&s));
        } else {
            panic!("expected String");
        }

        // Range padding pads alphanumerically to target in [lo, hi]
        let f_pad = make_field("code", vec![Decorator::Len(5, 10)]);
        let padded = apply_decorators(Value::String("ab".into()), &f_pad, &mut rng).unwrap();
        if let Value::String(s) = padded {
            assert!((5..=10).contains(&s.chars().count()), "got '{s}'");
            assert!(s.starts_with("ab"));
            assert!(s[2..].chars().all(|c| c.is_ascii_alphanumeric()));
        } else {
            panic!("expected String");
        }
    }

    #[test]
    fn test_negative_bounds_euclidean_multiple_of() {
        let mut rng = SeededRng::new(7);

        // Range [-13..-1] with @multiple_of(5): valid multiples are -10 and -5.
        let field = make_field(
            "offset",
            vec![
                Decorator::Range {
                    lo: RangeValue::Int(-13),
                    hi: RangeValue::Int(-1),
                    lo_exclusive: false,
                    hi_exclusive: false,
                },
                Decorator::MultipleOf(5.0),
            ],
        );

        // Value near upper bound (-2 -> rounds to 0 -> must snap DOWN to -5, NOT 0!)
        let v_hi = apply_decorators(Value::Int(-2), &field, &mut rng).unwrap();
        assert_eq!(v_hi, Value::Int(-5));

        // Value near lower bound (-13 -> rounds to -15 -> must snap UP to -10, NOT 0!)
        let v_lo = apply_decorators(Value::Int(-13), &field, &mut rng).unwrap();
        assert_eq!(v_lo, Value::Int(-10));

        // Negative @max(-1) with @multiple_of(5) must snap down to -5 (<= -1)
        let f_neg_max = make_field(
            "neg",
            vec![
                Decorator::Max {
                    value: BoundTarget::Literal(RangeValue::Int(-1)),
                    exclusive: false,
                },
                Decorator::MultipleOf(5.0),
            ],
        );
        let v_max = apply_decorators(Value::Int(-2), &f_neg_max, &mut rng).unwrap();
        assert_eq!(v_max, Value::Int(-5));

        // Negative @min(-6) with @multiple_of(5) must snap up to -5 (>= -6)
        let f_neg_min = make_field(
            "neg",
            vec![
                Decorator::Min {
                    value: BoundTarget::Literal(RangeValue::Int(-6)),
                    exclusive: false,
                },
                Decorator::MultipleOf(5.0),
            ],
        );
        let v_min = apply_decorators(Value::Int(-8), &f_neg_min, &mut rng).unwrap();
        assert_eq!(v_min, Value::Int(-5));
    }

    #[test]
    fn test_exact_decimal_range_inclusive_and_exclusive() {
        let mut rng = SeededRng::new(1);
        let field = Field::new("price", TypeExpr::Primitive(PrimitiveType::Decimal(10, 2)))
            .with_decorators(vec![Decorator::Range {
                lo: RangeValue::Int(0),
                hi: RangeValue::Int(10),
                lo_exclusive: true,
                hi_exclusive: true,
            }]);

        let low = apply_decorators(Value::Decimal(Decimal::new(0, 2)), &field, &mut rng).unwrap();
        assert_eq!(low, Value::Decimal(Decimal::new(1, 2))); // 0.01 exact!
        if let Value::Decimal(d) = low {
            assert_eq!(d.scale(), 2);
            assert_eq!(d.to_string(), "0.01");
        }

        let high =
            apply_decorators(Value::Decimal(Decimal::new(1000, 2)), &field, &mut rng).unwrap();
        assert_eq!(high, Value::Decimal(Decimal::new(999, 2))); // 9.99 exact!
    }

    #[test]
    fn test_time_range_iso_relative_and_hhmmss() {
        let now = FixedClock::default().now(); // 2026-01-15T10:30:00Z
        let mut rng = SeededRng::new(1);

        // ISO Date range
        let f_date =
            Field::new("d", TypeExpr::Primitive(PrimitiveType::Date)).with_decorators(vec![
                Decorator::Range {
                    lo: RangeValue::Date("2024-01-01".into()),
                    hi: RangeValue::Date("2024-12-31".into()),
                    lo_exclusive: false,
                    hi_exclusive: false,
                },
            ]);
        assert_eq!(
            apply_decorators_at(Value::Date("2020-05-01".into()), &f_date, now, &mut rng).unwrap(),
            Value::Date("2024-01-01".into())
        );
        assert_eq!(
            apply_decorators_at(Value::Date("2026-05-01".into()), &f_date, now, &mut rng).unwrap(),
            Value::Date("2024-12-31".into())
        );

        // Relative range now-10d..now
        let f_rel =
            Field::new("ts", TypeExpr::Primitive(PrimitiveType::DateTime)).with_decorators(vec![
                Decorator::Range {
                    lo: RangeValue::Relative("now-10d".into()),
                    hi: RangeValue::Now,
                    lo_exclusive: false,
                    hi_exclusive: false,
                },
            ]);
        assert_eq!(
            apply_decorators_at(
                Value::DateTime("2020-01-01T00:00:00".into()),
                &f_rel,
                now,
                &mut rng
            )
            .unwrap(),
            Value::DateTime("2026-01-05T10:30:00".into())
        );
        assert_eq!(
            apply_decorators_at(
                Value::DateTime("2030-01-01T00:00:00".into()),
                &f_rel,
                now,
                &mut rng
            )
            .unwrap(),
            Value::DateTime("2026-01-15T10:30:00".into())
        );

        // HH:MM:SS Time range
        let f_time =
            Field::new("t", TypeExpr::Primitive(PrimitiveType::Time)).with_decorators(vec![
                Decorator::Range {
                    lo: RangeValue::Date("09:00:00".into()),
                    hi: RangeValue::Date("17:00:00".into()),
                    lo_exclusive: false,
                    hi_exclusive: false,
                },
            ]);
        assert_eq!(
            apply_decorators_at(Value::Time("03:00:00".into()), &f_time, now, &mut rng).unwrap(),
            Value::Time("09:00:00".into())
        );
        assert_eq!(
            apply_decorators_at(Value::Time("22:30:00".into()), &f_time, now, &mut rng).unwrap(),
            Value::Time("17:00:00".into())
        );

        // Midnight wraparound protection & extreme relative duration safety
        assert_eq!(
            resolve_time_of_day_bounds(
                &RangeValue::Date("00:00:00".into()),
                &RangeValue::Date("00:00:00".into()),
                false,
                true,
                now
            ),
            None
        );
        assert_eq!(
            resolve_time_of_day_bounds(
                &RangeValue::Date("23:59:59".into()),
                &RangeValue::Date("23:59:59".into()),
                true,
                false,
                now
            ),
            None
        );
        assert_eq!(
            resolve_time_of_day_bounds(
                &RangeValue::Date("00:00:00".into()),
                &RangeValue::Date("23:59:59".into()),
                true,
                true,
                now
            ),
            Some((1, 86_398))
        );
        assert_eq!(parse_relative_time("now+999999999999999d", now), None);
    }

    #[test]
    fn test_typed_values_helper() {
        let mut rng = SeededRng::new(42);
        let ints = apply_values(
            &["10".into(), "20".into()],
            &TypeExpr::Primitive(PrimitiveType::Int(None)),
            &mut rng,
        )
        .unwrap();
        assert!(matches!(ints, Value::Int(10) | Value::Int(20)));

        let floats = apply_values(
            &["250.0".into(), "500.0".into()],
            &TypeExpr::Primitive(PrimitiveType::Float(None)),
            &mut rng,
        )
        .unwrap();
        assert!(matches!(floats, Value::Float(f) if f == 250.0 || f == 500.0));

        let bools = apply_values(
            &["true".into(), "false".into()],
            &TypeExpr::Primitive(PrimitiveType::Bool),
            &mut rng,
        )
        .unwrap();
        assert!(matches!(bools, Value::Bool(_)));
    }

    #[test]
    fn test_not_empty_and_default() {
        let mut rng = SeededRng::new(1);
        let f_ne = make_field("name", vec![Decorator::NotEmpty]);
        let res = apply_decorators(Value::String(String::new()), &f_ne, &mut rng).unwrap();
        assert!(matches!(res, Value::String(s) if !s.is_empty()));

        let f_def = make_field(
            "status",
            vec![Decorator::Default(LiteralValue::String("pending".into()))],
        );
        assert_eq!(
            apply_decorators(Value::Null, &f_def, &mut rng).unwrap(),
            Value::String("pending".into())
        );
        assert_eq!(
            apply_decorators(Value::String("active".into()), &f_def, &mut rng).unwrap(),
            Value::String("active".into())
        );
    }

    #[test]
    fn test_len_before_not_empty_shapes_recovered_null() {
        let mut rng = SeededRng::new(7);
        let f = make_field("code", vec![Decorator::Len(5, 5), Decorator::NotEmpty]);
        let res = apply_decorators(Value::Null, &f, &mut rng).unwrap();
        assert!(matches!(res, Value::String(s) if s.chars().count() == 5));
    }

    #[test]
    fn test_large_decimal_multiple_of_does_not_panic() {
        let mut rng = SeededRng::new(11);
        let f = make_field("big", vec![Decorator::MultipleOf(0.01)]);
        let big = Decimal::from_i128_with_scale(5_000_000_000_000_000_000_000_000_000_i128, 0);
        let res = apply_decorators(Value::Decimal(big), &f, &mut rng).unwrap();
        assert!(matches!(res, Value::Decimal(_)));
    }
}
