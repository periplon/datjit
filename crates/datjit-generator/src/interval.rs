//! Intervals built from `@range`, `@min` and `@max`.
//!
//! Every bounded type except plain `float` is mapped to an integer grid: cents for a
//! `decimal(_, 2)` or a currency, days for `date`, seconds for `datetime`. Exclusive
//! bounds then become a step of one, and all bounds of a field intersect exactly.

use std::borrow::Cow;
use std::str::FromStr;

use chrono::{DateTime, Datelike, NaiveDate, NaiveTime, Timelike, Utc};
use indexmap::IndexMap;
use rand::Rng;
use rust_decimal::Decimal;

use datjit_core::error::DatjitError;
pub(crate) use datjit_core::kinds::{decimal_limit, decimal_shape, int_limits};
use datjit_core::model::decorator::{BoundTarget, Decorator, Distribution, RangeValue};
use datjit_core::types::{PrimitiveType, SemanticType, TypeExpr};
use datjit_core::value::{decimal_to_f64, Value};

use crate::decorator_apply::{ceil_multiple, floor_multiple, grid_step, FloatMultiples};
use crate::decorator_apply::{parse_time_bound, parse_time_of_day, resolve_time_of_day_bounds};
use crate::distribution::sample_distribution;
use crate::primitive_gen::to_exact_scale;

const SECONDS_PER_DAY: i128 = 86_400;

/// Days since 0001-01-01, as counted by `chrono`: the years 1 to 9999.
const FIRST_DAY: i128 = 1;
const LAST_DAY: i128 = 3_652_059;
const EPOCH_DAY: i128 = 719_163;

pub(crate) const MAX_AGE: i128 = 150;

/// Magnitude used for bounds too large to represent on a grid.
const GRID_LIMIT: i128 = 1 << 100;

/// What one grid step stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unit {
    /// `10^-n`.
    Scaled(u32),
    Day,
    Second,
}

/// Inclusive interval in grid steps; `None` means unbounded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Interval {
    pub lo: Option<i128>,
    pub hi: Option<i128>,
}

impl Interval {
    pub(crate) fn new(lo: i128, hi: i128) -> Self {
        Self {
            lo: Some(lo),
            hi: Some(hi),
        }
    }

    pub(crate) fn intersect(self, other: Self) -> Self {
        Self {
            lo: self.lo.max(other.lo),
            hi: match (self.hi, other.hi) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            },
        }
    }

    pub(crate) fn clamp(self, v: i128) -> i128 {
        let v = self.lo.map_or(v, |lo| v.max(lo));
        self.hi.map_or(v, |hi| v.min(hi))
    }

    pub(crate) fn is_empty(self) -> bool {
        matches!((self.lo, self.hi), (Some(lo), Some(hi)) if lo > hi)
    }
}

/// The bounds that `decorators` declare. Siblings that `@min`/`@max` name take their value from
/// `row`; without a row they are left out.
#[derive(Clone, Copy)]
pub(crate) struct Bounds<'a> {
    pub decorators: &'a [Decorator],
    pub row: Option<&'a IndexMap<String, Value>>,
}

impl<'a> From<&'a [Decorator]> for Bounds<'a> {
    fn from(decorators: &'a [Decorator]) -> Self {
        Self {
            decorators,
            row: None,
        }
    }
}

struct Bound<'a> {
    value: Cow<'a, RangeValue>,
    /// The value of a decimal sibling, which `value` only approximates.
    exact: Option<Decimal>,
    is_lo: bool,
    exclusive: bool,
}

impl<'a> Bounds<'a> {
    fn iter(self) -> impl Iterator<Item = Bound<'a>> {
        self.decorators
            .iter()
            .flat_map(move |dec| self.of(dec).into_iter().flatten())
    }

    /// The bounds of a single decorator, at most two.
    fn of(self, decorator: &'a Decorator) -> [Option<Bound<'a>>; 2] {
        match decorator {
            Decorator::Range {
                lo,
                hi,
                lo_exclusive,
                hi_exclusive,
            } => [(lo, true, lo_exclusive), (hi, false, hi_exclusive)].map(
                |(value, is_lo, exclusive)| {
                    Some(Bound {
                        value: Cow::Borrowed(value),
                        exact: None,
                        is_lo,
                        exclusive: *exclusive,
                    })
                },
            ),
            Decorator::Min { value, exclusive } => [self.lone(value, true, *exclusive), None],
            Decorator::Max { value, exclusive } => [self.lone(value, false, *exclusive), None],
            _ => [None, None],
        }
    }

    fn lone(self, target: &'a BoundTarget, is_lo: bool, exclusive: bool) -> Option<Bound<'a>> {
        let (value, exact) = match target {
            BoundTarget::Literal(value) => (Cow::Borrowed(value), None),
            BoundTarget::Field(name) => {
                let sibling = self.row.and_then(|row| row.get(name));
                let (value, exact) = match sibling.map(Value::unwrap_ref) {
                    None | Some(Value::Null) => return None,
                    Some(Value::Int(n)) => (RangeValue::Int(*n), None),
                    Some(Value::Float(f)) => (RangeValue::Float(*f), None),
                    Some(Value::Decimal(d)) => (RangeValue::Float(decimal_to_f64(*d)), Some(*d)),
                    Some(other) => (RangeValue::Date(other.to_output_string()), None),
                };
                (Cow::Owned(value), exact)
            }
        };
        Some(Bound {
            value,
            exact,
            is_lo,
            exclusive,
        })
    }
}

pub(crate) fn field_error(field: &str, message: impl std::fmt::Display) -> DatjitError {
    DatjitError::validation(format!("field '{field}': {message}"))
}

fn wrong_bound(field: &str, value: &RangeValue) -> DatjitError {
    field_error(
        field,
        format!("bound {value:?} does not fit the field's type"),
    )
}

pub(crate) fn empty_interval(field: &str) -> DatjitError {
    field_error(
        field,
        "no value satisfies its type together with @range, @min and @max",
    )
}

/// Intersect all `bounds` on the grid of `unit`.
pub(crate) fn declared_interval<'a>(
    field: &str,
    bounds: impl Into<Bounds<'a>>,
    unit: Unit,
    now: DateTime<Utc>,
) -> Result<Interval, DatjitError> {
    let mut out = Interval::default();
    for bound in bounds.into().iter() {
        let step = match unit {
            Unit::Scaled(dp) => scaled_bound(&bound, dp),
            Unit::Day => day_bound(&bound, now),
            Unit::Second => second_bound(&bound, now),
        }
        .ok_or_else(|| wrong_bound(field, &bound.value))?;
        out = out.intersect(if bound.is_lo {
            Interval {
                lo: Some(step),
                hi: None,
            }
        } else {
            Interval {
                lo: None,
                hi: Some(step),
            }
        });
    }
    Ok(out)
}

fn scaled_bound(bound: &Bound<'_>, dp: u32) -> Option<i128> {
    let (floor, exact) = match bound.value.as_ref() {
        _ if bound.exact.is_some() => floor_to_grid(bound.exact?, dp),
        RangeValue::Int(n) => floor_to_grid(Decimal::from(*n), dp),
        RangeValue::Float(f) if f.is_finite() => match Decimal::from_str(&f.to_string()) {
            Ok(d) => floor_to_grid(d, dp),
            Err(_) if f.abs() < 1.0 => (0, true),
            Err(_) if *f > 0.0 => return Some(GRID_LIMIT),
            Err(_) => return Some(-GRID_LIMIT),
        },
        _ => return None,
    };
    Some(match (bound.is_lo, exact) {
        (true, true) => floor + i128::from(bound.exclusive),
        (true, false) => floor + 1,
        (false, true) => floor - i128::from(bound.exclusive),
        (false, false) => floor,
    })
}

/// Largest grid step at or below `d`, and whether `d` lies exactly on it.
fn floor_to_grid(d: Decimal, dp: u32) -> (i128, bool) {
    let mantissa = d.mantissa();
    if d.scale() <= dp {
        let scaled = 10i128
            .checked_pow(dp - d.scale())
            .and_then(|f| mantissa.checked_mul(f))
            .unwrap_or(GRID_LIMIT * mantissa.signum());
        (scaled.clamp(-GRID_LIMIT, GRID_LIMIT), true)
    } else {
        // `Decimal` scales stop at 28, so the power fits.
        let divisor = 10i128.pow(d.scale() - dp);
        (
            mantissa.div_euclid(divisor),
            mantissa.rem_euclid(divisor) == 0,
        )
    }
}

/// First day of the year named by an integer bound, moved to the year the bound starts
/// or stops at: `2020` includes the whole year, exclusive bounds leave it out.
fn year_edge(bound: &Bound<'_>) -> Option<Option<NaiveDate>> {
    let RangeValue::Int(year) = bound.value.as_ref() else {
        return None;
    };
    let year = i32::try_from(*year).ok().filter(|y| (1..=9998).contains(y));
    // Exclusive lower and inclusive upper bounds both sit at the end of the year.
    let edge = year.map(|y| y + i32::from(bound.is_lo == bound.exclusive));
    Some(edge.and_then(|y| NaiveDate::from_ymd_opt(y, 1, 1)))
}

/// A bound that names a point on the calendar, so not a bare time of day.
fn calendar_bound(value: &RangeValue, now: DateTime<Utc>) -> Option<(DateTime<Utc>, bool)> {
    match value {
        RangeValue::Date(raw) if parse_time_of_day(raw).is_some() => None,
        _ => parse_time_bound(value, now, None),
    }
}

fn day_bound(bound: &Bound<'_>, now: DateTime<Utc>) -> Option<i128> {
    if let Some(edge) = year_edge(bound) {
        let day = i128::from(edge?.num_days_from_ce());
        return Some(if bound.is_lo { day } else { day - 1 });
    }
    let (dt, _) = calendar_bound(&bound.value, now)?;
    let day = i128::from(dt.date_naive().num_days_from_ce());
    Some(step_inward(day, bound))
}

fn second_bound(bound: &Bound<'_>, now: DateTime<Utc>) -> Option<i128> {
    if let Some(edge) = year_edge(bound) {
        let start = i128::from(edge?.and_time(NaiveTime::MIN).and_utc().timestamp());
        return Some(if bound.is_lo { start } else { start - 1 });
    }
    let (dt, date_only) = calendar_bound(&bound.value, now)?;
    let second = i128::from(dt.timestamp());
    if date_only && !bound.is_lo && !bound.exclusive {
        return Some(second + SECONDS_PER_DAY - 1);
    }
    Some(step_inward(second, bound))
}

fn step_inward(v: i128, bound: &Bound<'_>) -> i128 {
    match (bound.exclusive, bound.is_lo) {
        (false, _) => v,
        (true, true) => v + 1,
        (true, false) => v - 1,
    }
}

/// Inclusive time-of-day window in seconds. The end exceeds one day when an `@range`
/// such as `22:00..06:00` crosses midnight.
pub(crate) fn time_window<'a>(
    field: &str,
    bounds: impl Into<Bounds<'a>>,
    now: DateTime<Utc>,
) -> Result<Option<(u32, u32)>, DatjitError> {
    let bounds = bounds.into();
    let first = RangeValue::Date("00:00:00".into());
    let last = RangeValue::Date("23:59:59".into());
    let mut window: Option<(u32, u32)> = None;
    for dec in bounds.decorators {
        let ends = bounds.of(dec);
        let (lo, hi, lo_exclusive, hi_exclusive) = match &ends {
            [Some(lo), Some(hi)] => (&*lo.value, &*hi.value, lo.exclusive, hi.exclusive),
            [Some(lo), None] if lo.is_lo => (&*lo.value, &last, lo.exclusive, false),
            [Some(hi), None] => (&first, &*hi.value, false, hi.exclusive),
            _ => continue,
        };
        for value in [lo, hi] {
            let date_only = parse_time_bound(value, now, None).map(|(_, date_only)| date_only);
            if date_only != Some(false) {
                return Err(wrong_bound(field, value));
            }
        }
        let next = resolve_time_of_day_bounds(lo, hi, lo_exclusive, hi_exclusive, now)
            .or_else(|| overnight_window(lo, hi, lo_exclusive, hi_exclusive, now))
            .ok_or_else(|| empty_interval(field))?;
        window = Some(match window {
            None => next,
            Some((a, b)) => {
                let both = (a.max(next.0), b.min(next.1));
                if both.0 > both.1 {
                    return Err(empty_interval(field));
                }
                both
            }
        });
    }
    Ok(window)
}

fn overnight_window(
    lo: &RangeValue,
    hi: &RangeValue,
    lo_exclusive: bool,
    hi_exclusive: bool,
    now: DateTime<Utc>,
) -> Option<(u32, u32)> {
    let second = |value| {
        parse_time_bound(value, now, None).map(|(dt, _)| dt.time().num_seconds_from_midnight())
    };
    let (start, end) = (second(lo)?, second(hi)?);
    (start > end).then(|| {
        (
            start + u32::from(lo_exclusive),
            end + 86_400 - u32::from(hi_exclusive),
        )
    })
}

/// Inclusive `f64` interval for plain `float` fields.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct FloatInterval {
    pub lo: Option<f64>,
    pub hi: Option<f64>,
}

impl FloatInterval {
    pub(crate) fn contains(self, v: f64) -> bool {
        self.lo.is_none_or(|lo| v >= lo) && self.hi.is_none_or(|hi| v <= hi)
    }

    pub(crate) fn clamp(self, v: f64) -> f64 {
        // `max` and `min` may turn -0.0 into 0.0.
        if self.contains(v) {
            return v;
        }
        let v = self.lo.map_or(v, |lo| v.max(lo));
        self.hi.map_or(v, |hi| v.min(hi))
    }
}

pub(crate) fn declared_float_interval<'a>(
    field: &str,
    bounds: impl Into<Bounds<'a>>,
) -> Result<FloatInterval, DatjitError> {
    let bounds = bounds.into();
    let mut out = FloatInterval::default();
    for dec in bounds.decorators {
        let span = match dec {
            Decorator::Range { lo, hi, .. } => {
                (float_bound(field, hi)? - float_bound(field, lo)?).abs()
            }
            _ => 0.0,
        };
        for bound in bounds.of(dec).into_iter().flatten() {
            let v = float_bound(field, &bound.value)?;
            // A `@range` steps inward relative to its width, a lone bound to its size.
            let size = if span > 0.0 { span } else { v.abs() };
            let eps = if bound.exclusive {
                (size * 1e-9).max(1e-10)
            } else {
                0.0
            };
            if bound.is_lo {
                let v = v + eps;
                out.lo = Some(out.lo.map_or(v, |lo| lo.max(v)));
            } else {
                let v = v - eps;
                out.hi = Some(out.hi.map_or(v, |hi| hi.min(v)));
            }
        }
    }
    if matches!((out.lo, out.hi), (Some(lo), Some(hi)) if lo > hi) {
        return Err(empty_interval(field));
    }
    Ok(out)
}

fn float_bound(field: &str, value: &RangeValue) -> Result<f64, DatjitError> {
    match value {
        RangeValue::Int(n) => Ok(*n as f64),
        RangeValue::Float(f) if f.is_finite() => Ok(*f),
        _ => Err(wrong_bound(field, value)),
    }
}

/// Interval sampled for `int(bits)` when nothing bounds it.
pub(crate) fn default_ints(bits: Option<u8>) -> (i64, i64) {
    let limits = int_limits(bits);
    match bits {
        Some(8 | 16 | 32) => limits,
        _ => (limits.0.max(-1_000_000), limits.1.min(1_000_000)),
    }
}

/// How semantic types with a numeric or date value behave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SemanticNumber {
    Age,
    Money { dp: u32 },
    Latitude,
    Longitude,
    BirthDate,
}

/// ISO 4217 currencies without a minor unit.
const ZERO_DECIMAL_CURRENCIES: &[&str] = &[
    "BIF", "CLP", "DJF", "GNF", "ISK", "JPY", "KMF", "KRW", "PYG", "RWF", "UGX", "VND", "VUV",
    "XAF", "XOF", "XPF",
];

/// The `CODE` of `currency(CODE)`.
pub(crate) fn currency_code(st: &SemanticType) -> Option<&str> {
    (st.namespace == "currency" && st.tag.is_empty())
        .then(|| st.params.first())
        .flatten()
        .map(|p| datjit_core::util::strip_quotes(p))
}

pub(crate) fn semantic_number(st: &SemanticType) -> Option<SemanticNumber> {
    if let Some(code) = currency_code(st) {
        let dp = if ZERO_DECIMAL_CURRENCIES.contains(&code) {
            0
        } else {
            2
        };
        return Some(SemanticNumber::Money { dp });
    }
    match (st.namespace.as_str(), st.tag.as_str()) {
        ("person", "age") => Some(SemanticNumber::Age),
        ("person", "dob") => Some(SemanticNumber::BirthDate),
        ("currency", "usd" | "eur") => Some(SemanticNumber::Money { dp: 2 }),
        ("geo", "lat") => Some(SemanticNumber::Latitude),
        ("geo", "lng") => Some(SemanticNumber::Longitude),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy)]
enum GridValue {
    Int,
    Decimal,
    Float,
    Date,
    DateTime,
}

/// A bounded type: its grid, the interval sampled by default and the widest allowed one.
struct Domain {
    unit: Unit,
    default: (i128, i128),
    limits: Interval,
    kind: GridValue,
}

fn grid_domain(ty: &TypeExpr, now: DateTime<Utc>) -> Option<Domain> {
    let domain = |unit, kind, default, (lo, hi)| Domain {
        unit,
        default,
        limits: Interval::new(lo, hi),
        kind,
    };
    let days = |default| domain(Unit::Day, GridValue::Date, default, (FIRST_DAY, LAST_DAY));
    let float = |dp, default, limit: i128| {
        domain(Unit::Scaled(dp), GridValue::Float, default, (-limit, limit))
    };
    Some(match ty {
        TypeExpr::Primitive(PrimitiveType::Int(bits)) => {
            let limits = int_limits(*bits);
            let limits = (i128::from(limits.0), i128::from(limits.1));
            let default = default_ints(*bits);
            let default = (i128::from(default.0), i128::from(default.1));
            domain(Unit::Scaled(0), GridValue::Int, default, limits)
        }
        TypeExpr::Primitive(PrimitiveType::Decimal(precision, scale)) => {
            let (precision, scale) = decimal_shape(*precision, *scale);
            let max = decimal_limit(precision);
            domain(
                Unit::Scaled(scale),
                GridValue::Decimal,
                (0, max),
                (-max, max),
            )
        }
        TypeExpr::Primitive(PrimitiveType::Date) => {
            let today = i128::from(now.date_naive().num_days_from_ce());
            days((today - 3650, today + 364))
        }
        TypeExpr::Primitive(PrimitiveType::DateTime) => {
            let now = i128::from(now.timestamp());
            let midnight = |day| (day - EPOCH_DAY) * SECONDS_PER_DAY;
            domain(
                Unit::Second,
                GridValue::DateTime,
                (
                    now - 3650 * SECONDS_PER_DAY,
                    now + 365 * SECONDS_PER_DAY - 1,
                ),
                (midnight(FIRST_DAY), midnight(LAST_DAY + 1) - 1),
            )
        }
        TypeExpr::Semantic(st) => match semantic_number(st)? {
            SemanticNumber::Age => domain(Unit::Scaled(0), GridValue::Int, (18, 85), (0, MAX_AGE)),
            SemanticNumber::Money { dp } => {
                let unit = 10i128.pow(dp);
                float(dp, (1, 10_000 * unit - 1), 1_000_000_000_000 * unit)
            }
            SemanticNumber::Latitude => float(6, (-90_000_000, 90_000_000), 90_000_000),
            SemanticNumber::Longitude => float(6, (-180_000_000, 180_000_000), 180_000_000),
            // 1950-01-01 ..= 2005-12-31
            SemanticNumber::BirthDate => days((711_858, 732_311)),
        },
        _ => return None,
    })
}

/// Sample a numeric or temporal value that honours the bounds and `@dist` in `decorators`.
///
/// Returns `None`, without drawing, when there are neither, so that such fields keep the
/// default generator of their type. `currency(CODE)` has no other generator and is
/// always sampled here.
pub(crate) fn sample_bounded(
    field: &str,
    ty: &TypeExpr,
    decorators: &[Decorator],
    now: DateTime<Utc>,
    rng: &mut impl Rng,
) -> Result<Option<Value>, DatjitError> {
    let dist = decorators.iter().find_map(|d| match d {
        Decorator::Dist(dist) => Some(dist),
        _ => None,
    });
    let bounded = Bounds::from(decorators).iter().next().is_some();
    let by_code = matches!(ty, TypeExpr::Semantic(st) if currency_code(st).is_some());
    if dist.is_none() && !bounded && !by_code {
        return Ok(None);
    }

    match ty {
        TypeExpr::Primitive(PrimitiveType::Float(bits)) => {
            return sample_float(field, decorators, dist, *bits, rng).map(Some)
        }
        TypeExpr::Primitive(PrimitiveType::Time) => {
            if dist.is_some_and(|d| !matches!(d, Distribution::Uniform)) {
                return Err(field_error(field, "time supports only @dist(uniform)"));
            }
            let (lo, hi) = time_window(field, decorators, now)?.unwrap_or((0, 86_399));
            let second = if lo < hi { rng.gen_range(lo..=hi) } else { lo };
            return Ok(second_to_time(second % 86_400));
        }
        _ => {}
    }

    let Some(domain) = grid_domain(ty, now) else {
        return Ok(None);
    };
    let declared = declared_interval(field, decorators, domain.unit, now)?;
    if declared.intersect(domain.limits).is_empty() {
        return Err(empty_interval(field));
    }
    let shape = dist.filter(|d| !matches!(d, Distribution::Uniform));
    let step = if let Some(shape) = shape {
        sample_grid_distribution(field, shape, declared, &domain, rng)?
    } else {
        // `@dist(uniform)` on a plain number without bounds means 0..1000.
        let window = match (ty, domain.unit) {
            (TypeExpr::Primitive(_), Unit::Scaled(dp)) if dist.is_some() && !bounded => {
                Interval::new(0, 1000 * 10i128.pow(dp))
            }
            _ => close(declared, &domain),
        }
        .intersect(domain.limits);
        match multiples_within(window, decorators, domain.unit) {
            Some((first, step, last)) => first + step * domain.pick(Interval::new(0, last), rng),
            None => domain.pick(window, rng),
        }
    };
    domain.emit(step).map(Some)
}

/// The multiples of `@multiple_of` in `window`: the first, their distance and the number of
/// those after the first. Drawing one of them, rather than rounding to one, gives the ends of
/// the window the same chance as the others.
fn multiples_within(
    window: Interval,
    decorators: &[Decorator],
    unit: Unit,
) -> Option<(i128, i128, i128)> {
    let Unit::Scaled(scale) = unit else {
        return None;
    };
    let step = grid_step(multiple_of(decorators)?, scale)?;
    let first = ceil_multiple(window.lo?, step);
    let last = floor_multiple(window.hi?, step);
    (first <= last).then(|| (first, step, (last - first) / step))
}

/// The size of the steps that `@multiple_of` allows.
pub(crate) fn multiple_of(decorators: &[Decorator]) -> Option<f64> {
    decorators.iter().find_map(|d| match d {
        Decorator::MultipleOf(s) if s.is_finite() && *s != 0.0 => Some(s.abs()),
        _ => None,
    })
}

/// Close open ends with the default interval, sliding it when it does not overlap.
fn close(declared: Interval, domain: &Domain) -> Interval {
    let (lo, hi) = domain.default;
    let width = hi - lo;
    match (declared.lo, declared.hi) {
        (Some(a), None) => Interval::new(a, if a <= hi { hi } else { a + width }),
        (None, Some(b)) => Interval::new(if b >= lo { lo } else { b - width }, b),
        (None, None) => Interval::new(lo, hi),
        _ => declared,
    }
}

fn sample_grid_distribution(
    field: &str,
    dist: &Distribution,
    declared: Interval,
    domain: &Domain,
    rng: &mut impl Rng,
) -> Result<i128, DatjitError> {
    // Dates are counted in days from the start of their interval, numbers from zero.
    let (declared, origin, per_unit) = match domain.unit {
        Unit::Scaled(dp) => (declared, 0, 10f64.powi(dp as i32)),
        unit => {
            let closed = close(declared, domain);
            let per_day = if unit == Unit::Day {
                1
            } else {
                SECONDS_PER_DAY
            };
            (closed, closed.lo.unwrap_or(0), per_day as f64)
        }
    };
    let mut allowed = declared.intersect(domain.limits);
    // Amounts are not negative unless a bound says so.
    let positive = matches!(domain.unit, Unit::Scaled(_)) && domain.default.0 > 0;
    if positive && declared.lo.is_none() && allowed.hi >= Some(0) {
        allowed.lo = Some(0);
    }

    let to_unit = |step: i128| (step - origin) as f64 / per_unit;
    let range = declared
        .lo
        .zip(declared.hi)
        .map(|(lo, hi)| (to_unit(lo), to_unit(hi)));
    // Half a step of slack, so that rounding gives the end points their full share.
    let slack = 0.5 / per_unit;
    let accept = (
        allowed.lo.map_or(f64::MIN, |lo| to_unit(lo) - slack),
        allowed.hi.map_or(f64::MAX, |hi| to_unit(hi) + slack),
    );
    let raw = sample_distribution(dist, range, accept, rng).ok_or_else(|| discrete_error(field))?;
    let offset = match domain.kind {
        GridValue::Decimal => Decimal::from_f64_retain(raw).map_or(raw as i128, |d| {
            to_exact_scale(d, domain.unit.scale()).mantissa()
        }),
        _ => (raw * per_unit).round() as i128,
    };
    Ok(allowed.clamp(origin.saturating_add(offset)))
}

pub(crate) fn discrete_error(field: &str) -> DatjitError {
    field_error(
        field,
        "@dist(p1, p2, ...) needs an enum, bool or @values(...) with one probability per value",
    )
}

impl Unit {
    fn scale(self) -> u32 {
        match self {
            Unit::Scaled(dp) => dp,
            Unit::Day | Unit::Second => 0,
        }
    }
}

impl Domain {
    fn pick(&self, window: Interval, rng: &mut impl Rng) -> i128 {
        let (lo, hi) = (window.lo.unwrap_or(0), window.hi.unwrap_or(0));
        if lo >= hi {
            return lo;
        }
        // The integer width decides how many RNG words a draw takes.
        match (self.kind, i64::try_from(lo), i64::try_from(hi)) {
            (GridValue::Decimal, ..) => rng.gen_range(lo..=hi),
            (_, Ok(a), Ok(b)) => i128::from(rng.gen_range(a..=b)),
            _ => rng.gen_range(lo..=hi),
        }
    }

    fn emit(&self, step: i128) -> Result<Value, DatjitError> {
        let scale = self.unit.scale();
        match self.kind {
            GridValue::Int => i64::try_from(step).ok().map(Value::Int),
            GridValue::Decimal => Decimal::try_from_i128_with_scale(step, scale)
                .ok()
                .map(Value::Decimal),
            GridValue::Float => Some(Value::Float(step as f64 / 10f64.powi(scale as i32))),
            GridValue::Date => day_to_value(step),
            GridValue::DateTime => second_to_datetime(step)
                .map(|dt| Value::DateTime(dt.format(DATETIME_FORMAT).to_string())),
        }
        .ok_or_else(|| DatjitError::Generation("sampled value is out of range".into()))
    }
}

pub(crate) const DATETIME_FORMAT: &str = "%Y-%m-%dT%H:%M:%S";

pub(crate) fn day_to_value(day: i128) -> Option<Value> {
    i32::try_from(day)
        .ok()
        .and_then(NaiveDate::from_num_days_from_ce_opt)
        .map(|d| Value::Date(d.format("%Y-%m-%d").to_string()))
}

pub(crate) fn second_to_datetime(second: i128) -> Option<DateTime<Utc>> {
    i64::try_from(second)
        .ok()
        .and_then(|s| DateTime::from_timestamp(s, 0))
}

pub(crate) fn second_to_time(second: u32) -> Option<Value> {
    NaiveTime::from_num_seconds_from_midnight_opt(second, 0)
        .map(|t| Value::Time(t.format("%H:%M:%S").to_string()))
}

fn sample_float(
    field: &str,
    decorators: &[Decorator],
    dist: Option<&Distribution>,
    bits: Option<u8>,
    rng: &mut impl Rng,
) -> Result<Value, DatjitError> {
    let declared = declared_float_interval(field, decorators)?;
    let (half, limit) = match bits {
        Some(32) => (1_000.0, f64::from(f32::MAX)),
        _ => (1_000_000.0, f64::MAX),
    };
    let accept = (declared.lo.unwrap_or(-limit), declared.hi.unwrap_or(limit));
    let raw = match dist.filter(|d| !matches!(d, Distribution::Uniform)) {
        Some(shape) => sample_distribution(shape, declared.lo.zip(declared.hi), accept, rng),
        None => {
            let window = match (declared.lo, declared.hi) {
                (Some(lo), Some(hi)) => (lo, hi),
                (Some(lo), None) => (lo, if lo < half { half } else { lo + 2.0 * half }),
                (None, Some(hi)) => (if hi > -half { -half } else { hi - 2.0 * half }, hi),
                (None, None) => (0.0, 1000.0),
            };
            if !(window.1 - window.0).is_finite() {
                return Err(field_error(field, "@range is too wide"));
            }
            let interval = FloatInterval {
                lo: Some(window.0),
                hi: Some(window.1),
            };
            if let Some(multiples) =
                multiple_of(decorators).map(|s| FloatMultiples::new(interval, s))
            {
                if let Some(value) = multiples.pick(rng) {
                    return Ok(Value::Float(value));
                }
            }
            sample_distribution(&Distribution::Uniform, Some(window), accept, rng)
        }
    }
    .ok_or_else(|| discrete_error(field))?;

    let narrow = declared
        .lo
        .zip(declared.hi)
        .is_some_and(|(lo, hi)| hi - lo < 1.0);
    let cents = (raw * 100.0).round() / 100.0;
    Ok(Value::Float(if narrow || !declared.contains(cents) {
        raw
    } else {
        cents
    }))
}
