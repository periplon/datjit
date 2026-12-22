//! Post-generation decorator shaping: `@default`, `@not_empty`, `@len`, the bounds
//! `@range`/`@min`/`@max`, and `@multiple_of`; plus the final coercion of a value to its
//! declared type.

use std::str::FromStr;

use chrono::{DateTime, Datelike, Duration, NaiveDate, SecondsFormat, Timelike, Utc};
use indexmap::IndexMap;
use rand::Rng;
use rust_decimal::Decimal;
use uuid::Uuid;

use datjit_core::arguments::relative_offset_secs;
use datjit_core::error::DatjitError;
use datjit_core::kinds::{holds_text, list_items};
use datjit_core::model::decorator::{Decorator, LiteralValue, RangeValue};
use datjit_core::model::entity::Field;
use datjit_core::model::DdlDocument;
use datjit_core::render::render_type;
use datjit_core::types::{CompoundType, EnumRef, PrimitiveType, TypeExpr};
use datjit_core::util::strip_quotes;
use datjit_core::value::Value;

use crate::expr_eval::{float_to_decimal, literal_to_value, parse_datetime_utc, round_float};
use crate::interval::{
    day_to_value, decimal_limit, decimal_shape, declared_float_interval, declared_interval,
    empty_interval, field_error, int_limits, multiple_of, second_to_datetime, second_to_time,
    semantic_number, time_window, Bounds, FloatInterval, Interval, SemanticNumber, Unit,
    DATETIME_FORMAT, MAX_AGE,
};
use crate::passes::parse_temporal_utc;
use crate::primitive_gen::{extend_with_words, to_exact_scale};
use crate::tables::{EnumValues, Tables};

/// Apply decorator constraints to a generated value anchored at `now`.
///
/// `@default` runs before `@not_empty`, so an explicit default wins over a placeholder,
/// and both run before `@len`. The bounds and `@multiple_of` are applied together, so the
/// result satisfies all of them or is an error.
pub fn apply_decorators_at(
    value: Value,
    field: &Field,
    now: DateTime<Utc>,
    rng: &mut impl Rng,
) -> Result<Value, DatjitError> {
    let has_pattern = |d: &Decorator| matches!(d, Decorator::Pattern(_));
    let is_pattern = !value.is_null() && field.decorators.iter().any(has_pattern);
    let mut val = value;
    let ty = field.type_expr.unwrap_nullable();
    for dec in &field.decorators {
        if let Decorator::Default(lit) = dec {
            // A reference takes its default from the rows of its target instead.
            if val.is_null() && !matches!(ty, TypeExpr::Reference(_)) {
                val = default_value(lit, ty);
            }
        }
    }
    if field.decorators.contains(&Decorator::NotEmpty) {
        val = apply_not_empty(val, rng);
    }
    for dec in &field.decorators {
        if let Decorator::Len(lo, hi) = dec {
            // A pattern was generated with a length that fits; cutting would break it.
            if is_pattern && matches!(val, Value::String(_)) {
                continue;
            }
            val = apply_len(val, *lo, *hi, rng);
        }
    }
    apply_bounds(val, field, None, now)
}

/// The value that `@default` gives a field of type `ty`, which may be a list or map.
pub(crate) fn default_value(literal: &LiteralValue, ty: &TypeExpr) -> Value {
    match (list_items(literal, ty), ty.unwrap_nullable()) {
        (Some(items), TypeExpr::Compound(CompoundType::List(item))) => Value::List(
            items
                .iter()
                .map(|text| parse_typed_literal(text, item))
                .collect(),
        ),
        (Some(_), TypeExpr::Compound(CompoundType::Map(..))) => Value::Map(Vec::new()),
        (Some(_), _) => Value::List(Vec::new()),
        (None, _) => literal_to_value(literal),
    }
}

/// Move numbers and temporal values into the field's bounds, onto a multiple of
/// `@multiple_of`. `@min`/`@max` with a sibling apply when its `row` is given.
pub(crate) fn apply_bounds(
    value: Value,
    field: &Field,
    row: Option<&IndexMap<String, Value>>,
    now: DateTime<Utc>,
) -> Result<Value, DatjitError> {
    let decorators = &field.decorators;
    let bounded = decorators.iter().any(|d| {
        matches!(
            d,
            Decorator::Range { .. }
                | Decorator::Min { .. }
                | Decorator::Max { .. }
                | Decorator::MultipleOf(_)
        )
    });
    if !bounded {
        return Ok(value);
    }
    let bounds = Bounds { decorators, row };
    let name = field.name.as_str();
    let step = multiple_of(decorators);
    let interval = |unit| -> Result<Interval, DatjitError> {
        let interval = declared_interval(name, bounds, unit, now)?;
        if interval.is_empty() {
            return Err(empty_interval(name));
        }
        Ok(interval)
    };
    let out_of_range = || field_error(name, "bounded value is out of range");

    match &value {
        Value::Int(n) => {
            let shaped = shape_on_grid(name, i128::from(*n), interval(Unit::Scaled(0))?, step, 0)?;
            i64::try_from(shaped)
                .map(Value::Int)
                .map_err(|_| out_of_range())
        }
        Value::Decimal(d) => {
            let scale = d.scale();
            let shaped = shape_on_grid(
                name,
                d.mantissa(),
                interval(Unit::Scaled(scale))?,
                step,
                scale,
            )?;
            Decimal::try_from_i128_with_scale(shaped, scale)
                .map(Value::Decimal)
                .map_err(|_| out_of_range())
        }
        Value::Float(n) => shape_float(name, *n, bounds, step).map(Value::Float),
        Value::Date(s) => {
            let days = interval(Unit::Day)?;
            let Ok(date) = NaiveDate::parse_from_str(s, "%Y-%m-%d") else {
                return Ok(value);
            };
            let day = i128::from(date.num_days_from_ce());
            day_to_value(days.clamp(day)).ok_or_else(out_of_range)
        }
        Value::DateTime(s) => {
            let seconds = interval(Unit::Second)?;
            let Some(dt) = parse_datetime_utc(s) else {
                return Ok(value);
            };
            let second = i128::from(dt.timestamp());
            let clamped = seconds.clamp(second);
            if clamped == second {
                return Ok(value);
            }
            let dt = second_to_datetime(clamped).ok_or_else(out_of_range)?;
            Ok(Value::DateTime(if s.ends_with('Z') || s.contains('+') {
                dt.to_rfc3339_opts(SecondsFormat::Secs, s.ends_with('Z'))
            } else {
                dt.format(DATETIME_FORMAT).to_string()
            }))
        }
        Value::Time(s) => {
            let (Some((lo, hi)), Some(time)) =
                (time_window(name, bounds, now)?, parse_time_of_day(s))
            else {
                return Ok(value);
            };
            let second = time.num_seconds_from_midnight();
            // A window that crosses midnight also covers the start of the next day.
            if second + 86_400 <= hi {
                return Ok(value);
            }
            second_to_time(second.clamp(lo, hi) % 86_400).ok_or_else(out_of_range)
        }
        _ => Ok(value),
    }
}

/// Clamp grid value `n` into `bounds`, or snap it to the nearest multiple of `step` there.
fn shape_on_grid(
    field: &str,
    n: i128,
    bounds: Interval,
    step: Option<f64>,
    scale: u32,
) -> Result<i128, DatjitError> {
    let Some(step) = step else {
        return Ok(bounds.clamp(n));
    };
    let step = grid_step(step, scale)
        .ok_or_else(|| field_error(field, format!("@multiple_of({step}) is out of range")))?;
    snap_to_multiple(n, bounds.lo, bounds.hi, step).ok_or_else(|| no_multiple(field))
}

fn no_multiple(field: &str) -> DatjitError {
    field_error(field, "no multiple of @multiple_of lies within its bounds")
}

/// Smallest positive multiple of `step` that has at most `scale` decimals, in units of
/// `10^-scale`: 5 for a step of 2.5 on integers.
pub(crate) fn grid_step(step: f64, scale: u32) -> Option<i128> {
    let step = Decimal::from_str(&step.to_string()).ok()?.normalize();
    if step.is_zero() {
        return None;
    }
    if step.scale() <= scale {
        return 10i128
            .checked_pow(scale - step.scale())?
            .checked_mul(step.mantissa());
    }
    let missing = 10i128.checked_pow(step.scale() - scale)?;
    Some(step.mantissa() / gcd(step.mantissa(), missing))
}

fn gcd(a: i128, b: i128) -> i128 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

/// Smallest multiple of `step > 0` that is `>= n`.
pub(crate) fn ceil_multiple(n: i128, step: i128) -> i128 {
    let rem = n.rem_euclid(step);
    if rem == 0 {
        n
    } else {
        n.saturating_add(step - rem)
    }
}

/// Largest multiple of `step > 0` that is `<= n`.
pub(crate) fn floor_multiple(n: i128, step: i128) -> i128 {
    n.saturating_sub(n.rem_euclid(step))
}

/// Multiple of `step > 0` nearest to `n` within `[lo, hi]`; ties go away from zero.
/// `None` when the interval holds no multiple.
fn snap_to_multiple(n: i128, lo: Option<i128>, hi: Option<i128>, step: i128) -> Option<i128> {
    let first = lo.map(|lo| ceil_multiple(lo, step));
    let last = hi.map(|hi| floor_multiple(hi, step));
    if matches!((first, last), (Some(a), Some(b)) if a > b) {
        return None;
    }
    let below = floor_multiple(n, step);
    let rem = n - below;
    let round_up = if n < 0 {
        rem > step - rem
    } else {
        rem >= step - rem
    };
    let nearest = if rem != 0 && round_up {
        below.saturating_add(step)
    } else {
        below
    };
    let nearest = first.map_or(nearest, |a| nearest.max(a));
    Some(last.map_or(nearest, |b| nearest.min(b)))
}

fn shape_float(
    field: &str,
    n: f64,
    bounds: Bounds<'_>,
    step: Option<f64>,
) -> Result<f64, DatjitError> {
    let bounds = declared_float_interval(field, bounds)?;
    let Some(step) = step else {
        return Ok(bounds.clamp(n));
    };
    let multiples = FloatMultiples::new(bounds, step);
    multiples.nearest(n).ok_or_else(|| no_multiple(field))
}

/// The multiples of `step` within an interval, by their factors.
pub(crate) struct FloatMultiples {
    step: f64,
    /// Decimals of the step.
    decimals: usize,
    first: Option<f64>,
    last: Option<f64>,
}

impl FloatMultiples {
    pub fn new(bounds: FloatInterval, step: f64) -> Self {
        let decimals = Decimal::from_str(&step.to_string()).map_or(0, |d| d.scale() as usize);
        let mut multiples = Self {
            step,
            decimals,
            first: None,
            last: None,
        };
        // The division is inexact: start one multiple outside the bound and step inward.
        multiples.first = bounds.lo.map(|lo| {
            let k = (lo / step).ceil() - 1.0;
            if multiples.at(k) >= lo {
                k
            } else if multiples.at(k + 1.0) >= lo {
                k + 1.0
            } else {
                k + 2.0
            }
        });
        multiples.last = bounds.hi.map(|hi| {
            let k = (hi / step).floor() + 1.0;
            if multiples.at(k) <= hi {
                k
            } else if multiples.at(k - 1.0) <= hi {
                k - 1.0
            } else {
                k - 2.0
            }
        });
        multiples
    }

    /// `k` steps, rounded to the decimals of the step: 78 * 0.1 is 7.8, not 7.800000000000001.
    fn at(&self, k: f64) -> f64 {
        let product = k * self.step;
        let decimals = self.decimals;
        format!("{product:.decimals$}").parse().unwrap_or(product)
    }

    fn nearest(&self, n: f64) -> Option<f64> {
        if matches!((self.first, self.last), (Some(a), Some(b)) if a > b) {
            return None;
        }
        let k = (n / self.step).round();
        // Every number near the limits of a float is a multiple.
        if !self.at(k).is_finite() {
            return Some(n);
        }
        let k = self.first.map_or(k, |a| k.max(a));
        Some(self.at(self.last.map_or(k, |b| k.min(b))))
    }

    /// One of the multiples, all with the same chance. `None` if there are none, or if they are
    /// too many to be counted exactly.
    pub fn pick(&self, rng: &mut impl Rng) -> Option<f64> {
        const LARGEST: f64 = (1u64 << 53) as f64;
        let (first, last) = self.first.zip(self.last)?;
        let is_exact = first.abs() <= LARGEST && last.abs() <= LARGEST;
        (is_exact && first <= last)
            .then(|| self.at(rng.gen_range(first as i64..=last as i64) as f64))
    }
}

/// Parse a literal string from `@values(...)` into a typed [`Value`] guided by `type_expr`.
pub fn parse_typed_literal(raw: &str, type_expr: &TypeExpr) -> Value {
    let stripped = strip_quotes(raw.trim());
    let unwrapped = type_expr.unwrap_nullable();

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
        _ if holds_text(type_expr) => Value::String(stripped.to_string()),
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
            if let Some(dt) = parse_relative_time(s, now) {
                return Some((dt, false));
            }
            if let Some(bound) = parse_temporal_utc(s) {
                return Some(bound);
            }
            if let Some(nt) = parse_time_of_day(s) {
                let d = sample_date.unwrap_or_else(|| now.date_naive());
                return Some((d.and_time(nt).and_utc(), false));
            }
            None
        }
        _ => None,
    }
}

pub(crate) use datjit_core::temporal::parse_time_of_day;

/// The instant of `"now-90d"`, `"now+3m"` and the like, or `None` if it is out of range.
fn parse_relative_time(raw: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    now.checked_add_signed(Duration::try_seconds(relative_offset_secs(raw)?)?)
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

/// UTF-8 safe `@len(N)` / `@len(lo..hi)` shaping for strings, lists and bytes.
///
/// Strings are measured in Unicode scalar values. One outside the bounds is cut, or
/// extended with words, to a length drawn from `[lo, hi]`.
fn apply_len(value: Value, lo: usize, hi: usize, rng: &mut impl Rng) -> Value {
    let hi = hi.max(lo);
    match value {
        Value::String(s) => {
            let char_len = s.chars().count();
            if (lo..=hi).contains(&char_len) {
                return Value::String(s);
            }
            let target = if lo == hi { lo } else { rng.gen_range(lo..=hi) };
            if char_len > target {
                Value::String(s.chars().take(target).collect())
            } else {
                Value::String(extend_with_words(s, target, rng))
            }
        }
        Value::List(mut items) => {
            items.truncate(hi);
            Value::List(items)
        }
        Value::Bytes(mut bytes) => {
            if !(lo..=hi).contains(&bytes.len()) {
                let target = if lo == hi { lo } else { rng.gen_range(lo..=hi) };
                bytes.truncate(target);
                while bytes.len() < target {
                    bytes.push(rng.gen());
                }
            }
            Value::Bytes(bytes)
        }
        other => other,
    }
}

fn apply_not_empty(value: Value, rng: &mut impl Rng) -> Value {
    match &value {
        Value::String(s) if !s.is_empty() => value,
        Value::String(_) | Value::Null => {
            let len = rng.gen_range(3..10);
            Value::String(
                (0..len)
                    .map(|_| (b'a' + rng.gen_range(0..26)) as char)
                    .collect(),
            )
        }
        _ => value,
    }
}

/// Convert `value` to the runtime type that `type_expr` declares.
///
/// Every generated value passes through here last, and so should values computed by
/// `@derived`, `@default_chain` and `@compute`. Numbers are rounded half away from zero to
/// the declared scale and strings are cut to the declared length. A value that cannot
/// represent the type (text for an `int`, a number wider than `int(8)`, a string outside
/// an enum) is an error. `null`, references and reusable types are returned unchanged.
pub fn coerce_to_type(
    value: Value,
    type_expr: &TypeExpr,
    doc: &DdlDocument,
) -> Result<Value, DatjitError> {
    coerce(value, type_expr, doc, None)
}

/// [`coerce_to_type`] that finds the values of enums in `tables`.
pub(crate) fn coerce(
    value: Value,
    type_expr: &TypeExpr,
    doc: &DdlDocument,
    tables: Option<&Tables<'_>>,
) -> Result<Value, DatjitError> {
    if matches!(value, Value::Null | Value::Ref(..)) {
        return Ok(value);
    }
    match type_expr {
        TypeExpr::Primitive(prim) => coerce_primitive(value, prim),
        TypeExpr::Semantic(st) => match semantic_number(st) {
            Some(kind) => coerce_semantic_number(value, kind),
            None if matches!(value, Value::List(_)) => Err(not_a(&value, "text")),
            None => Ok(value),
        },
        TypeExpr::Enum(EnumRef::Inline(variants)) => {
            coerce_to_enum(value, &EnumValues::Inline(variants), tables)
        }
        TypeExpr::Enum(EnumRef::Named(name)) | TypeExpr::Named(name) => match doc.enums.get(name) {
            Some(def) => coerce_to_enum(value, &EnumValues::Named(def), tables),
            None => Ok(value),
        },
        TypeExpr::Compound(CompoundType::Nullable(inner)) => coerce(value, inner, doc, tables),
        TypeExpr::Compound(CompoundType::List(inner)) => {
            let items = match value {
                Value::List(items) => items,
                single => vec![single],
            };
            items
                .into_iter()
                .map(|item| coerce(item, inner, doc, tables))
                .collect::<Result<_, _>>()
                .map(Value::List)
        }
        TypeExpr::Compound(CompoundType::Tuple(types)) => match value {
            Value::Tuple(items) if items.len() == types.len() => items
                .into_iter()
                .zip(types)
                .map(|(item, ty)| coerce(item, ty, doc, tables))
                .collect::<Result<_, _>>()
                .map(Value::Tuple),
            other => Err(not_a(&other, &format!("tuple of {} values", types.len()))),
        },
        TypeExpr::Compound(CompoundType::Map(..)) => match value {
            Value::Map(_) => Ok(value),
            other => Err(not_a(&other, "map")),
        },
        TypeExpr::Compound(CompoundType::Union(members)) => {
            if members.iter().any(|ty| is_of(&value, ty)) {
                return Ok(value);
            }
            members
                .iter()
                .find_map(|ty| {
                    let converted = coerce(value.clone(), ty, doc, tables).ok()?;
                    is_of(&converted, ty).then_some(converted)
                })
                .ok_or_else(|| not_a(&value, &render_type(type_expr)))
        }
        TypeExpr::Reference(_) => Ok(value),
    }
}

/// Whether `value` has the runtime type that values of `ty` have.
fn is_of(value: &Value, ty: &TypeExpr) -> bool {
    match ty {
        TypeExpr::Primitive(prim) => match prim {
            PrimitiveType::Int(_) => matches!(value, Value::Int(_)),
            PrimitiveType::Float(_) => matches!(value, Value::Float(_)),
            PrimitiveType::Decimal(..) => matches!(value, Value::Decimal(_)),
            PrimitiveType::Bool => matches!(value, Value::Bool(_)),
            PrimitiveType::String(_) => matches!(value, Value::String(_)),
            PrimitiveType::Uuid => matches!(value, Value::Uuid(_)),
            PrimitiveType::Date => matches!(value, Value::Date(_)),
            PrimitiveType::DateTime => matches!(value, Value::DateTime(_)),
            PrimitiveType::Time => matches!(value, Value::Time(_)),
            PrimitiveType::Duration => matches!(value, Value::Duration(_)),
            PrimitiveType::Bytes(_) => matches!(value, Value::Bytes(_)),
            PrimitiveType::Null => value.is_null(),
            PrimitiveType::Json | PrimitiveType::Any => true,
        },
        TypeExpr::Semantic(st) => match semantic_number(st) {
            Some(SemanticNumber::Age) => matches!(value, Value::Int(_)),
            Some(SemanticNumber::BirthDate) => matches!(value, Value::Date(_)),
            Some(_) => matches!(value, Value::Float(_)),
            None => !matches!(
                value,
                Value::Int(_) | Value::Float(_) | Value::Decimal(_) | Value::Bool(_)
            ),
        },
        TypeExpr::Enum(_) => matches!(value, Value::String(_)),
        // An enum or a reusable type.
        TypeExpr::Named(_) => matches!(value, Value::String(_) | Value::Map(_)),
        TypeExpr::Compound(CompoundType::Nullable(inner)) => value.is_null() || is_of(value, inner),
        TypeExpr::Compound(CompoundType::List(_)) => matches!(value, Value::List(_)),
        TypeExpr::Compound(CompoundType::Tuple(types)) => {
            matches!(value, Value::Tuple(items) if items.len() == types.len())
        }
        TypeExpr::Compound(CompoundType::Map(..)) => matches!(value, Value::Map(_)),
        TypeExpr::Compound(CompoundType::Union(members)) => {
            members.iter().any(|ty| is_of(value, ty))
        }
        TypeExpr::Reference(_) => matches!(value, Value::Ref(..)),
    }
}

/// The value that the numeric type `ty` allows nearest to `value`, on a multiple of `step`, if
/// `value` is a number that the type cannot hold. Lists are gone through item by item.
pub(crate) fn nearest_allowed(value: &Value, ty: &TypeExpr, step: Option<f64>) -> Option<Value> {
    match (value, ty) {
        (_, TypeExpr::Compound(CompoundType::Nullable(inner))) => {
            nearest_allowed(value, inner, step)
        }
        (Value::List(items), TypeExpr::Compound(CompoundType::List(inner))) => {
            let nearest = |item| nearest_allowed(item, inner, step);
            let first = items.iter().position(|item| nearest(item).is_some())?;
            let (fitting, rest) = items.split_at(first);
            let rest = rest.iter().map(|v| nearest(v).unwrap_or_else(|| v.clone()));
            Some(Value::List(fitting.iter().cloned().chain(rest).collect()))
        }
        // A single value becomes a list of one.
        (_, TypeExpr::Compound(CompoundType::List(inner))) => nearest_allowed(value, inner, step),
        (Value::Int(_) | Value::Decimal(_) | Value::Float(_), _) => nearest_number(value, ty, step),
        _ => None,
    }
}

fn nearest_number(value: &Value, ty: &TypeExpr, step: Option<f64>) -> Option<Value> {
    let is_negative = match value {
        Value::Int(n) => *n < 0,
        Value::Decimal(d) => d.is_sign_negative(),
        Value::Float(f) if !f.is_nan() => *f < 0.0,
        _ => return None,
    };
    // The limit nearest to the value, moved towards zero onto a multiple.
    let limit = |(lo, hi): (i128, i128), scale| {
        let limit = if is_negative { lo } else { hi };
        match step.and_then(|step| grid_step(step, scale)) {
            Some(step) => limit - limit % step,
            None => limit,
        }
    };
    let signed = |limit: f64| if is_negative { -limit } else { limit };
    let angle = |degrees: i128| Value::Float(limit((-degrees, degrees), 0) as f64);
    let (fits, nearest) = match ty {
        TypeExpr::Primitive(prim) => {
            let nearest = match prim {
                PrimitiveType::Int(bits) => {
                    let (lo, hi) = int_limits(*bits);
                    let limit = limit((i128::from(lo), i128::from(hi)), 0);
                    Value::Int(i64::try_from(limit).ok()?)
                }
                PrimitiveType::Decimal(precision, scale) => {
                    let (precision, scale) = decimal_shape(*precision, *scale);
                    let max = decimal_limit(precision);
                    let limit = limit((-max, max), scale);
                    Value::Decimal(Decimal::try_from_i128_with_scale(limit, scale).ok()?)
                }
                PrimitiveType::Float(Some(32)) => Value::Float(signed(f64::from(f32::MAX))),
                PrimitiveType::Float(_) => Value::Float(signed(f64::MAX)),
                _ => return None,
            };
            (coerce_primitive(value.clone(), prim).is_ok(), nearest)
        }
        TypeExpr::Semantic(st) => {
            let kind = semantic_number(st)?;
            let nearest = match kind {
                SemanticNumber::Age => Value::Int(i64::try_from(limit((0, MAX_AGE), 0)).ok()?),
                SemanticNumber::Money { .. } => Value::Float(signed(f64::MAX)),
                SemanticNumber::Latitude => angle(90),
                SemanticNumber::Longitude => angle(180),
                SemanticNumber::BirthDate => return None,
            };
            (coerce_semantic_number(value.clone(), kind).is_ok(), nearest)
        }
        _ => return None,
    };
    (!fits).then_some(nearest)
}

fn coerce_to_enum(
    value: Value,
    variants: &EnumValues<'_>,
    tables: Option<&Tables<'_>>,
) -> Result<Value, DatjitError> {
    let text = value.to_output_string();
    let is_known = tables
        .and_then(|t| t.labels(variants))
        .map(|labels| labels.contains(&text))
        .unwrap_or_else(|| {
            let position = variants.iter().position(|v| v == text);
            if let Some(tables) = tables {
                tables.work.glance(position.unwrap_or(variants.len()));
            }
            position.is_some()
        });
    if is_known {
        return Ok(Value::String(text));
    }
    let known: Vec<&str> = variants.iter().collect();
    Err(DatjitError::validation(format!(
        "'{text}' is not one of the enum values {}",
        known.join(", ")
    )))
}

fn not_a(value: &Value, expected: &str) -> DatjitError {
    DatjitError::validation(format!(
        "value '{}' is not a valid {expected}",
        value.to_output_string()
    ))
}

/// Exact decimal reading of a number or numeric text.
fn number_of(value: &Value) -> Option<Decimal> {
    match value {
        Value::Int(n) => Some(Decimal::from(*n)),
        Value::Decimal(d) => Some(*d),
        Value::Float(f) if f.is_finite() => Decimal::from_str(&f.to_string()).ok(),
        Value::String(s) => Decimal::from_str(s.trim())
            .ok()
            .or_else(|| Decimal::from_scientific(s.trim()).ok()),
        _ => None,
    }
}

fn float_of(value: &Value) -> Option<f64> {
    match value {
        Value::String(s) => s.trim().parse().ok(),
        other => other.as_f64(),
    }
    .filter(|f: &f64| f.is_finite())
}

fn coerce_primitive(value: Value, prim: &PrimitiveType) -> Result<Value, DatjitError> {
    let converted = match prim {
        PrimitiveType::Int(bits) => {
            let (lo, hi) = int_limits(*bits);
            let n = match &value {
                Value::Int(n) => Some(*n),
                other => number_of(other)
                    .and_then(|d| i64::try_from(to_exact_scale(d, 0).mantissa()).ok()),
            };
            n.filter(|n| (lo..=hi).contains(n)).map(Value::Int)
        }
        PrimitiveType::Float(bits) => float_of(&value)
            .filter(|f| *bits != Some(32) || f.abs() <= f64::from(f32::MAX))
            .map(Value::Float),
        PrimitiveType::Decimal(precision, scale) => {
            let (precision, scale) = decimal_shape(*precision, *scale);
            let number = match value {
                Value::Float(f) => float_to_decimal(f, i64::from(scale)),
                _ => number_of(&value),
            };
            number
                .map(|d| to_exact_scale(d, scale))
                .filter(|d| d.scale() == scale && d.mantissa().abs() <= decimal_limit(precision))
                .map(Value::Decimal)
        }
        PrimitiveType::Bool => match &value {
            Value::Bool(_) => return Ok(value),
            Value::Int(n @ (0 | 1)) => Some(Value::Bool(*n == 1)),
            Value::String(s) => s.trim().to_ascii_lowercase().parse().ok().map(Value::Bool),
            _ => None,
        },
        PrimitiveType::String(max) => match value {
            Value::List(_) | Value::Map(_) | Value::Tuple(_) => None,
            _ => {
                let text = match &value {
                    Value::String(s) => s.clone(),
                    other => other.to_output_string(),
                };
                Some(Value::String(match max {
                    Some(max) => text.chars().take(*max).collect(),
                    None => text,
                }))
            }
        },
        PrimitiveType::Uuid => match &value {
            Value::Uuid(_) => return Ok(value),
            other => other
                .as_str()
                .and_then(|s| Uuid::parse_str(s.trim()).ok())
                .map(|id| Value::Uuid(id.to_string())),
        },
        PrimitiveType::Date => match &value {
            Value::Date(_) => return Ok(value),
            Value::DateTime(s) | Value::String(s) => {
                parse_datetime_utc(s).map(|dt| Value::Date(dt.format("%Y-%m-%d").to_string()))
            }
            _ => None,
        },
        PrimitiveType::DateTime => match &value {
            Value::DateTime(_) => return Ok(value),
            Value::Date(s) | Value::String(s) => parse_datetime_utc(s)
                .map(|dt| Value::DateTime(dt.format(DATETIME_FORMAT).to_string())),
            _ => None,
        },
        PrimitiveType::Time => match &value {
            Value::Time(_) => return Ok(value),
            Value::String(s) => {
                parse_time_of_day(s).map(|t| Value::Time(t.format("%H:%M:%S").to_string()))
            }
            Value::DateTime(s) => {
                parse_datetime_utc(s).map(|dt| Value::Time(dt.format("%H:%M:%S").to_string()))
            }
            _ => None,
        },
        PrimitiveType::Duration => match &value {
            Value::Duration(_) => return Ok(value),
            Value::String(s) => Some(Value::Duration(s.clone())),
            _ => None,
        },
        PrimitiveType::Bytes(_)
        | PrimitiveType::Json
        | PrimitiveType::Any
        | PrimitiveType::Null => return Ok(value),
    };
    converted.ok_or_else(|| not_a(&value, &describe(prim)))
}

fn describe(prim: &PrimitiveType) -> String {
    match prim {
        PrimitiveType::Int(Some(bits)) => format!("int({bits})"),
        PrimitiveType::Decimal(precision, scale) => format!("decimal({precision}, {scale})"),
        other => format!("{other:?}")
            .split('(')
            .next()
            .unwrap_or_default()
            .to_lowercase(),
    }
}

fn coerce_semantic_number(value: Value, kind: SemanticNumber) -> Result<Value, DatjitError> {
    let within = |limit: f64| {
        float_of(&value)
            .filter(|f| f.abs() <= limit)
            .map(Value::Float)
    };
    match kind {
        SemanticNumber::Age => number_of(&value)
            .and_then(|d| i64::try_from(to_exact_scale(d, 0).mantissa()).ok())
            .filter(|age| (0..=MAX_AGE).contains(&i128::from(*age)))
            .map(Value::Int)
            .ok_or_else(|| not_a(&value, "age")),
        SemanticNumber::Money { dp } => float_of(&value)
            .map(|f| Value::Float(round_float(f, i64::from(dp))))
            .ok_or_else(|| not_a(&value, "amount")),
        SemanticNumber::Latitude => within(90.0).ok_or_else(|| not_a(&value, "latitude")),
        SemanticNumber::Longitude => within(180.0).ok_or_else(|| not_a(&value, "longitude")),
        SemanticNumber::BirthDate => coerce_primitive(value, &PrimitiveType::Date),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::SeededRng;
    use datjit_core::model::decorator::{BoundTarget, LiteralValue};
    use datjit_core::model::entity::Field;
    use datjit_core::ports::{Clock, FixedClock};
    use datjit_core::types::{PrimitiveType, TypeExpr};

    fn now() -> DateTime<Utc> {
        FixedClock::default().now()
    }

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
            apply_decorators_at(Value::Int(-5), &f_min, now(), &mut rng).unwrap(),
            Value::Int(0)
        );
        assert_eq!(
            apply_decorators_at(Value::Int(10), &f_min, now(), &mut rng).unwrap(),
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
            apply_decorators_at(Value::Int(0), &f_emin, now(), &mut rng).unwrap(),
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
            apply_decorators_at(Value::Int(100), &f_max, now(), &mut rng).unwrap(),
            Value::Int(99)
        );
    }

    #[test]
    fn test_utf8_safe_len_exact_and_range() {
        let mut rng = SeededRng::new(42);

        // Multi-byte UTF-8 truncation must NOT panic!
        let f_utf8 = make_field("text", vec![Decorator::Len(3, 3)]);
        let res = apply_decorators_at(Value::String("café☕🎉!".into()), &f_utf8, now(), &mut rng)
            .unwrap();
        assert_eq!(res, Value::String("caf".into()));

        let f_utf8_4 = make_field("text", vec![Decorator::Len(4, 4)]);
        let res4 = apply_decorators_at(
            Value::String("café☕🎉!".into()),
            &f_utf8_4,
            now(),
            &mut rng,
        )
        .unwrap();
        assert_eq!(res4, Value::String("café".into()));

        // Range truncation picks a target length in [lo, hi]
        let f_range = make_field("code", vec![Decorator::Len(2, 5)]);
        let trunc = apply_decorators_at(Value::String("toolong".into()), &f_range, now(), &mut rng)
            .unwrap();
        if let Value::String(s) = trunc {
            assert!((2..=5).contains(&s.chars().count()), "got '{s}'");
            assert!("toolong".starts_with(&s));
        } else {
            panic!("expected String");
        }

        // Range padding pads alphanumerically to target in [lo, hi]
        let f_pad = make_field("code", vec![Decorator::Len(5, 10)]);
        let padded =
            apply_decorators_at(Value::String("ab".into()), &f_pad, now(), &mut rng).unwrap();
        if let Value::String(s) = padded {
            assert!((5..=10).contains(&s.chars().count()), "got '{s}'");
            assert!(s.starts_with("ab"));
            assert!(s.chars().all(|c| c.is_ascii_alphabetic() || c == ' '));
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
        let v_hi = apply_decorators_at(Value::Int(-2), &field, now(), &mut rng).unwrap();
        assert_eq!(v_hi, Value::Int(-5));

        // Value near lower bound (-13 -> rounds to -15 -> must snap UP to -10, NOT 0!)
        let v_lo = apply_decorators_at(Value::Int(-13), &field, now(), &mut rng).unwrap();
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
        let v_max = apply_decorators_at(Value::Int(-2), &f_neg_max, now(), &mut rng).unwrap();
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
        let v_min = apply_decorators_at(Value::Int(-8), &f_neg_min, now(), &mut rng).unwrap();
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

        let low = apply_decorators_at(Value::Decimal(Decimal::new(0, 2)), &field, now(), &mut rng)
            .unwrap();
        assert_eq!(low, Value::Decimal(Decimal::new(1, 2))); // 0.01 exact!
        if let Value::Decimal(d) = low {
            assert_eq!(d.scale(), 2);
            assert_eq!(d.to_string(), "0.01");
        }

        let high = apply_decorators_at(
            Value::Decimal(Decimal::new(1000, 2)),
            &field,
            now(),
            &mut rng,
        )
        .unwrap();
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
        let parse = |raw: &str, prim| parse_typed_literal(raw, &TypeExpr::Primitive(prim));
        assert_eq!(parse("10", PrimitiveType::Int(None)), Value::Int(10));
        assert_eq!(
            parse("250.0", PrimitiveType::Float(None)),
            Value::Float(250.0)
        );
        assert_eq!(parse("true", PrimitiveType::Bool), Value::Bool(true));
    }

    #[test]
    fn test_coerce_to_type() {
        let doc = DdlDocument::new("test");
        let coerce = |v: Value, prim| coerce_to_type(v, &TypeExpr::Primitive(prim), &doc);
        let text = |s: &str| Value::String(s.into());
        let dec = |m, s| Value::Decimal(Decimal::new(m, s));
        let ok = [
            (dec(45, 1), PrimitiveType::Int(None), Value::Int(5)),
            (Value::Float(-2.5), PrimitiveType::Int(None), Value::Int(-3)),
            (text("42"), PrimitiveType::Int(None), Value::Int(42)),
            (dec(35666, 5), PrimitiveType::Decimal(10, 2), dec(36, 2)),
            (Value::Int(3), PrimitiveType::Float(None), Value::Float(3.0)),
            (Value::Int(7), PrimitiveType::String(None), text("7")),
            (text("abcdef"), PrimitiveType::String(Some(3)), text("abc")),
            (
                text("2024-01-02"),
                PrimitiveType::DateTime,
                Value::DateTime("2024-01-02T00:00:00".into()),
            ),
            (
                Value::DateTime("2024-01-02T10:00:00".into()),
                PrimitiveType::Date,
                Value::Date("2024-01-02".into()),
            ),
            (
                text("09:30"),
                PrimitiveType::Time,
                Value::Time("09:30:00".into()),
            ),
            (Value::Null, PrimitiveType::Int(None), Value::Null),
        ];
        for (value, prim, expected) in ok {
            assert_eq!(coerce(value, prim).unwrap(), expected);
        }
        for (value, prim) in [
            (text("many"), PrimitiveType::Int(None)),
            (Value::Int(200), PrimitiveType::Int(Some(8))),
            (Value::Float(f64::NAN), PrimitiveType::Int(None)),
            (dec(12345, 2), PrimitiveType::Decimal(4, 2)),
            (text("soon"), PrimitiveType::Date),
        ] {
            assert!(coerce(value.clone(), prim).is_err(), "{value:?}");
        }
        let list = TypeExpr::Compound(CompoundType::List(Box::new(TypeExpr::Primitive(
            PrimitiveType::Int(None),
        ))));
        assert_eq!(
            coerce_to_type(text("4"), &list, &doc).unwrap(),
            Value::List(vec![Value::Int(4)])
        );
        let size = TypeExpr::Enum(EnumRef::Inline(vec!["s".into(), "m".into()]));
        assert!(coerce_to_type(text("m"), &size, &doc).is_ok());
        assert!(coerce_to_type(text("xl"), &size, &doc).is_err());
    }

    #[test]
    fn test_not_empty_and_default() {
        let mut rng = SeededRng::new(1);
        let f_ne = make_field("name", vec![Decorator::NotEmpty]);
        let res =
            apply_decorators_at(Value::String(String::new()), &f_ne, now(), &mut rng).unwrap();
        assert!(matches!(res, Value::String(s) if !s.is_empty()));

        let f_def = make_field(
            "status",
            vec![Decorator::Default(LiteralValue::String("pending".into()))],
        );
        assert_eq!(
            apply_decorators_at(Value::Null, &f_def, now(), &mut rng).unwrap(),
            Value::String("pending".into())
        );
        assert_eq!(
            apply_decorators_at(Value::String("active".into()), &f_def, now(), &mut rng).unwrap(),
            Value::String("active".into())
        );
    }

    #[test]
    fn test_len_before_not_empty_shapes_recovered_null() {
        let mut rng = SeededRng::new(7);
        let f = make_field("code", vec![Decorator::Len(5, 5), Decorator::NotEmpty]);
        let res = apply_decorators_at(Value::Null, &f, now(), &mut rng).unwrap();
        assert!(matches!(res, Value::String(s) if s.chars().count() == 5));
    }

    #[test]
    fn test_large_decimal_multiple_of_does_not_panic() {
        let mut rng = SeededRng::new(11);
        let f = make_field("big", vec![Decorator::MultipleOf(0.01)]);
        let big = Decimal::from_i128_with_scale(5_000_000_000_000_000_000_000_000_000_i128, 0);
        let res = apply_decorators_at(Value::Decimal(big), &f, now(), &mut rng).unwrap();
        assert!(matches!(res, Value::Decimal(_)));
    }
}
