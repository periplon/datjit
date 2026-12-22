//! How dates, date-times and times of day in a schema are read, and which values the
//! literal bounds of a field admit. The generator reads them in the same way.

use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc};

use crate::kinds::{element_type, kinds, Kind};
use crate::model::{BoundTarget, Decorator, Field, RangeValue};
use crate::types::{PrimitiveType, TypeExpr};

const DAY_SECONDS: i64 = 86_400;

/// Read `YYYY-MM-DD` or an ISO 8601 date-time, with `T` or a space and with or without seconds
/// and a zone (UTC if it has none). The flag tells whether it is a date only.
pub fn parse_temporal_utc(raw: &str) -> Option<(DateTime<Utc>, bool)> {
    let s = raw.trim();
    if let Ok(date) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Some((date.and_time(NaiveTime::MIN).and_utc(), true));
    }
    let s = &match s.get(16..) {
        Some(rest) if s.as_bytes()[13] == b':' && !rest.starts_with(':') => {
            format!("{}:00{rest}", &s[..16])
        }
        _ => s.to_string(),
    };
    if let Ok(at) = DateTime::parse_from_rfc3339(s) {
        return Some((at.with_timezone(&Utc), false));
    }
    ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"]
        .iter()
        .find_map(|format| NaiveDateTime::parse_from_str(s, format).ok())
        .map(|at| (at.and_utc(), false))
}

/// Read `HH:MM:SS` (with optional fraction) or `HH:MM`.
pub fn parse_time_of_day(raw: &str) -> Option<NaiveTime> {
    let s = raw.trim();
    ["%H:%M:%S%.f", "%H:%M"]
        .iter()
        .find_map(|format| NaiveTime::parse_from_str(s, format).ok())
}

/// What the generator counts in when it applies bounds to a field.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unit {
    Day,
    Second,
    SecondOfDay,
}

/// The first or last value that a bound admits, with the bound and its decorator.
pub(crate) struct Limit<'a> {
    pub name: &'static str,
    pub bound: &'a RangeValue,
    value: i64,
}

/// The literal bounds of a date, date-time or time field that do not depend on the clock.
pub(crate) struct Limits<'a> {
    unit: Unit,
    lowers: Vec<Limit<'a>>,
    uppers: Vec<Limit<'a>>,
}

impl<'a> Limits<'a> {
    /// `None` for fields of other types.
    pub fn of(field: &'a Field) -> Option<Self> {
        let ty = element_type(&field.type_expr);
        let unit = match kinds(ty)[..] {
            [Kind::Time] => Unit::SecondOfDay,
            [Kind::Date] if matches!(ty, TypeExpr::Primitive(PrimitiveType::DateTime)) => {
                Unit::Second
            }
            [Kind::Date] => Unit::Day,
            _ => return None,
        };
        let mut limits = Self {
            unit,
            lowers: Vec::new(),
            uppers: Vec::new(),
        };
        for decorator in &field.decorators {
            match decorator {
                Decorator::Range {
                    lo,
                    hi,
                    lo_exclusive,
                    hi_exclusive,
                } => {
                    let first = unit.first(lo, *lo_exclusive);
                    let mut last = unit.last(hi, *hi_exclusive);
                    // `@range(22:00..06:00)` is an overnight window.
                    let ends = (unit.first(lo, false), unit.last(hi, false));
                    if unit == Unit::SecondOfDay && matches!(ends, (Some(a), Some(b)) if a > b) {
                        last = last.map(|last| last + DAY_SECONDS);
                    }
                    limits.add_lower("@range", lo, first);
                    limits.add_upper("@range", hi, last);
                }
                Decorator::Min {
                    value: BoundTarget::Literal(bound),
                    exclusive,
                } => {
                    let name = if *exclusive { "@emin" } else { "@min" };
                    limits.add_lower(name, bound, unit.first(bound, *exclusive));
                }
                Decorator::Max {
                    value: BoundTarget::Literal(bound),
                    exclusive,
                } => {
                    let name = if *exclusive { "@emax" } else { "@max" };
                    limits.add_upper(name, bound, unit.last(bound, *exclusive));
                }
                _ => {}
            }
        }
        Some(limits)
    }

    fn add_lower(&mut self, name: &'static str, bound: &'a RangeValue, value: Option<i64>) {
        self.lowers
            .extend(value.map(|value| Limit { name, bound, value }));
    }

    fn add_upper(&mut self, name: &'static str, bound: &'a RangeValue, value: Option<i64>) {
        self.uppers
            .extend(value.map(|value| Limit { name, bound, value }));
    }

    /// A bound on the time of day that no time meets, such as `@emax(00:00)`.
    pub fn impossible(&self) -> Option<&Limit<'a>> {
        let is_time = self.unit == Unit::SecondOfDay;
        let late = self
            .lowers
            .iter()
            .find(|l| is_time && l.value >= DAY_SECONDS);
        late.or_else(|| self.uppers.iter().find(|l| is_time && l.value < 0))
    }

    /// A lower and an upper bound that no value meets together.
    pub fn conflict(&self) -> Option<(&Limit<'a>, &Limit<'a>)> {
        let first = self.lowers.iter().max_by_key(|limit| limit.value)?;
        let last = self.uppers.iter().min_by_key(|limit| limit.value)?;
        (first.value > last.value).then_some((first, last))
    }

    /// The bound that keeps the literal `text` out.
    pub fn excluding(&self, text: &str) -> Option<&Limit<'a>> {
        let value = self.unit.position(text)?;
        let last = self.uppers.iter().min_by_key(|limit| limit.value);
        if self.unit == Unit::SecondOfDay && last.is_some_and(|l| value + DAY_SECONDS <= l.value) {
            return None;
        }
        let first = self.lowers.iter().max_by_key(|limit| limit.value);
        first
            .filter(|limit| value < limit.value)
            .or(last.filter(|limit| value > limit.value))
    }
}

impl Unit {
    fn position(self, text: &str) -> Option<i64> {
        let second_of_day = |time: NaiveTime| i64::from(time.num_seconds_from_midnight());
        match (self, parse_time_of_day(text)) {
            (Unit::SecondOfDay, Some(time)) => Some(second_of_day(time)),
            (_, Some(_)) => None,
            (_, None) => {
                let (at, _) = parse_temporal_utc(text)?;
                Some(match self {
                    Unit::Day => i64::from(at.date_naive().num_days_from_ce()),
                    Unit::Second => at.timestamp(),
                    Unit::SecondOfDay => second_of_day(at.time()),
                })
            }
        }
    }

    /// The first value that a lower bound admits.
    fn first(self, bound: &RangeValue, exclusive: bool) -> Option<i64> {
        match bound {
            RangeValue::Int(year) => self.new_year(year.checked_add(i64::from(exclusive))?),
            RangeValue::Date(text) => Some(self.position(text)? + i64::from(exclusive)),
            _ => None,
        }
    }

    /// The last value that an upper bound admits: a year or a day counts to its end.
    fn last(self, bound: &RangeValue, exclusive: bool) -> Option<i64> {
        match bound {
            RangeValue::Int(year) => {
                Some(self.new_year(year.checked_add(i64::from(!exclusive))?)? - 1)
            }
            RangeValue::Date(text) => {
                let position = self.position(text)?;
                let is_day = self == Unit::Second && parse_temporal_utc(text)?.1;
                Some(match (is_day, exclusive) {
                    (true, false) => position + DAY_SECONDS - 1,
                    (_, true) => position - 1,
                    (false, false) => position,
                })
            }
            _ => None,
        }
    }

    fn new_year(self, year: i64) -> Option<i64> {
        let year = i32::try_from(year)
            .ok()
            .filter(|y| (1..=9999).contains(y))?;
        let day = NaiveDate::from_ymd_opt(year, 1, 1)?;
        match self {
            Unit::Day => Some(i64::from(day.num_days_from_ce())),
            Unit::Second => Some(day.and_time(NaiveTime::MIN).and_utc().timestamp()),
            Unit::SecondOfDay => None,
        }
    }
}
