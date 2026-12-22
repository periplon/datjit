//! Generation profile substitution pass (`realistic`, `edge`, `hostile`).
//!
//! Applied right after field generation (after `@range`, `@multiple_of`, `@len`).
//! - `GenerationProfile::Realistic` returns immediately with **zero** RNG draws.
//! - Eligible fields with a non-empty boundary table consume **exactly 2 draws**
//!   (`u = rng.gen::<f64>()`, `idx = rng.gen_range(0..table.len())`) and substitute
//!   `table[idx]` iff `u < 0.5`.
//! - Declared `@len` does NOT constrain substituted boundary strings. The declared type does:
//!   strings are cut to `string(n)`, numbers fit `int(bits)`, `float(32)` and `decimal(p, s)`,
//!   and semantic types take the table of the kind of value they hold.
//! - Numeric and temporal tables honor `@range`, literal `@min`/`@max` and `@multiple_of`,
//!   also when a list field declares them for its elements.

use std::collections::HashSet;
use std::str::FromStr;

use chrono::{DateTime, Datelike, NaiveDate, NaiveTime, Utc};
use rand::Rng;
use rust_decimal::Decimal;
use uuid::Uuid;

use datjit_core::model::decorator::Decorator;
use datjit_core::model::entity::{Entity, Field};
use datjit_core::ports::GenerationProfile;
use datjit_core::stateful::is_stateful;
use datjit_core::types::{CompoundType, PrimitiveType, TypeExpr};
use datjit_core::value::Value;

use crate::interval::{
    day_to_value, decimal_limit, decimal_shape, declared_float_interval, declared_interval,
    int_limits, second_to_datetime, semantic_number, FloatInterval, Interval, SemanticNumber, Unit,
};
use crate::passes::{format_datetime_rfc3339_utc, type_has_reference};
use crate::primitive_gen::to_exact_scale;

/// Curated edge-profile boundary strings (9 entries).
pub fn edge_strings() -> Vec<String> {
    vec![
        String::new(),                 // empty
        "x".to_string(),               // single character
        "a".repeat(255),               // common column-width boundary
        "héllo wörld".to_string(),     // multi-byte UTF-8
        "مرحبا".to_string(),           // RTL script
        "🎉🚀".to_string(),            // emoji (astral plane)
        "e\u{0301}".to_string(),       // combining character
        " leading space".to_string(),  // leading space
        "trailing space ".to_string(), // trailing space
    ]
}

/// Curated hostile-profile boundary strings (19 entries = 9 edge + 10 hostile, NO NUL bytes).
pub fn hostile_strings() -> Vec<String> {
    let mut out = edge_strings();
    out.extend([
        "comma,separated,value".to_string(),
        "embedded \"double\" quotes".to_string(),
        "it's got 'single' quotes".to_string(),
        "semi;colons; everywhere".to_string(),
        "line\nbreak".to_string(),
        "tab\tseparated".to_string(),
        "=cmd()".to_string(),
        "Robert'); DROP TABLE x;--".to_string(),
        "A".repeat(4096),
        "\u{0440}\u{0430}ypal".to_string(),
    ]);
    out
}

/// Apply generation-profile boundary substitution to `val`.
///
/// - `GenerationProfile::Realistic` returns `val` immediately with **0 draws**.
/// - Ineligible fields or inert types (empty boundary table) return `val` with **0 draws**.
/// - Eligible fields with a non-empty boundary table draw `u = rng.gen::<f64>()` and
///   `idx = rng.gen_range(0..table.len())`, substituting `table[idx]` iff `u < 0.5`.
pub fn apply_profile_substitution(
    entity: Option<&Entity>,
    field: &Field,
    val: Value,
    profile: GenerationProfile,
    now: DateTime<Utc>,
    rng: &mut impl Rng,
) -> Value {
    if profile == GenerationProfile::Realistic {
        return val;
    }
    if !profile_eligible(entity, field) {
        return val;
    }
    let table = profile_table(profile, &field.type_expr, &field.decorators, now);
    if table.is_empty() {
        return val;
    }
    let u: f64 = rng.gen::<f64>();
    let idx = rng.gen_range(0..table.len());
    if u < 0.5 {
        table.into_iter().nth(idx).unwrap_or(val)
    } else {
        val
    }
}

/// Static per-field eligibility check for profile boundary substitution.
///
/// Excludes: `@primary`, `@id`, `@auto`, `@unique`, `@pattern`, `@values`, `@derived`, `@compute`,
/// `@default_chain`, `@profile(realistic)` / bare `@profile`, polymorphic refs &
/// discriminators, any type containing a `Reference`, stateful fields, and
/// coherence-group members.
pub fn profile_eligible(entity: Option<&Entity>, field: &Field) -> bool {
    if field.discriminator.is_some() || field.discriminator_for.is_some() {
        return false;
    }
    if field.is_derived() || field.is_computed() || field.is_default_chain() {
        return false;
    }
    if field.is_primary() || field.is_auto() || field.is_unique() {
        return false;
    }
    if field
        .decorators
        .iter()
        .any(|d| matches!(d, Decorator::Pattern(_) | Decorator::Values(_)))
    {
        return false;
    }
    if profile_pinned_realistic(&field.decorators) {
        return false;
    }
    if is_stateful(field) {
        return false;
    }
    if type_has_reference(&field.type_expr) {
        return false;
    }
    if let Some(ent) = entity {
        if ent
            .coherence_groups
            .values()
            .any(|members| members.iter().any(|m| m == &field.name))
        {
            return false;
        }
    }
    true
}

/// Report whether `decorators` pin the field to realistic (`@profile(realistic)` or bare `@profile`).
pub fn profile_pinned_realistic(decorators: &[Decorator]) -> bool {
    decorators.iter().any(|d| match d {
        Decorator::Profile(mode) => mode.is_empty() || mode.eq_ignore_ascii_case("realistic"),
        Decorator::Custom { name, raw_args } if name == "profile" => {
            raw_args.is_empty() || raw_args[0].eq_ignore_ascii_case("realistic")
        }
        _ => false,
    })
}

/// Build the static boundary value table for `ty` under `profile`.
///
/// Returns an empty `Vec` for inert types (`Bool`, `Bytes`, `Time`, `Duration`, `Json`,
/// `Any`, `Enum`, `Named`, `Map`, `Tuple`, `Union`, `Reference`, `geo.point`, lists with a
/// `@count`), causing zero RNG draws.
pub fn profile_table(
    profile: GenerationProfile,
    ty: &TypeExpr,
    decorators: &[Decorator],
    now: DateTime<Utc>,
) -> Vec<Value> {
    match ty {
        TypeExpr::Primitive(prim) => primitive_profile_table(profile, prim, decorators, now),
        TypeExpr::Semantic(st) => match st.full_name().as_str() {
            "geo.point" => Vec::new(),
            _ => match semantic_number(st) {
                Some(SemanticNumber::Age) => int_profile_table(None, decorators, now),
                Some(SemanticNumber::BirthDate) => date_profile_table(decorators, now),
                Some(SemanticNumber::Money { dp }) => {
                    let table = [0.0, -0.0, f64::MAX, f64::from_bits(1)];
                    grid_float_table(&table, dp, decorators, now)
                }
                Some(SemanticNumber::Latitude) => coordinate_profile_table(90.0, decorators, now),
                Some(SemanticNumber::Longitude) => coordinate_profile_table(180.0, decorators, now),
                None => string_profile_table(profile, None, decorators),
            },
        },
        TypeExpr::Compound(CompoundType::List(_))
            if decorators.iter().any(|d| matches!(d, Decorator::Count(_))) =>
        {
            Vec::new()
        }
        TypeExpr::Compound(CompoundType::List(elem_ty)) => {
            let bounds: Vec<Decorator> = decorators
                .iter()
                .filter(|d| {
                    matches!(
                        d,
                        Decorator::Range { .. }
                            | Decorator::Min { .. }
                            | Decorator::Max { .. }
                            | Decorator::MultipleOf(_)
                    )
                })
                .cloned()
                .collect();
            let elems = profile_table(profile, elem_ty, &bounds, now);
            let mut out = Vec::with_capacity(elems.len() + 1);
            out.push(Value::List(Vec::new()));
            for elem in elems {
                out.push(Value::List(vec![elem]));
            }
            out
        }
        TypeExpr::Compound(CompoundType::Nullable(inner_ty)) => {
            let inner = profile_table(profile, inner_ty, decorators, now);
            let mut out = Vec::with_capacity(inner.len() + 1);
            out.push(Value::Null);
            out.extend(inner);
            out
        }
        _ => Vec::new(),
    }
}

fn primitive_profile_table(
    profile: GenerationProfile,
    prim: &PrimitiveType,
    decorators: &[Decorator],
    now: DateTime<Utc>,
) -> Vec<Value> {
    match prim {
        PrimitiveType::String(max_len) => string_profile_table(profile, *max_len, decorators),
        PrimitiveType::Int(bits) => int_profile_table(*bits, decorators, now),
        PrimitiveType::Float(Some(32)) => float_profile_table(f64::from(f32::MAX), decorators),
        PrimitiveType::Float(_) => float_profile_table(f64::MAX, decorators),
        PrimitiveType::Decimal(precision, scale) => {
            let (precision, scale) = decimal_shape(*precision, *scale);
            decimal_profile_table(precision, scale, decorators, now)
        }
        PrimitiveType::Date => date_profile_table(decorators, now),
        PrimitiveType::DateTime => datetime_profile_table(decorators, now),
        PrimitiveType::Uuid => vec![Value::Uuid(Uuid::nil().to_string())],
        PrimitiveType::Bool
        | PrimitiveType::Bytes(_)
        | PrimitiveType::Time
        | PrimitiveType::Duration
        | PrimitiveType::Json
        | PrimitiveType::Any
        | PrimitiveType::Null => Vec::new(),
    }
}

fn string_profile_table(
    profile: GenerationProfile,
    max_len: Option<usize>,
    decorators: &[Decorator],
) -> Vec<Value> {
    let src = match profile {
        GenerationProfile::Hostile => hostile_strings(),
        GenerationProfile::Edge | GenerationProfile::Realistic => edge_strings(),
    };
    let not_empty = decorators.iter().any(|d| matches!(d, Decorator::NotEmpty));
    let mut seen = HashSet::new();
    src.into_iter()
        .map(|s| match max_len {
            Some(max) => s.chars().take(max).collect(),
            None => s,
        })
        .filter(|s: &String| !(not_empty && s.is_empty()))
        .filter(|s| seen.insert(s.clone()))
        .map(Value::String)
        .collect()
}

fn multiple_of_step(decorators: &[Decorator]) -> Option<Decimal> {
    decorators.iter().find_map(|d| match d {
        Decorator::MultipleOf(s) if s.is_finite() => Decimal::from_str(&s.to_string())
            .ok()
            .filter(|step| !step.is_zero()),
        _ => None,
    })
}

fn is_multiple(value: Decimal, step: Option<Decimal>) -> bool {
    step.is_none_or(|step| value.checked_rem(step).is_some_and(|rem| rem.is_zero()))
}

/// The literal bounds of the field in steps of `unit`: unbounded without any, and `None` if
/// they are empty or do not fit the type.
fn bounds(decorators: &[Decorator], unit: Unit, now: DateTime<Utc>) -> Option<Interval> {
    declared_interval("", decorators, unit, now)
        .ok()
        .filter(|interval| !interval.is_empty())
}

fn int_profile_table(bits: Option<u8>, decorators: &[Decorator], now: DateTime<Utc>) -> Vec<Value> {
    let (type_lo, type_hi) = int_limits(bits);
    let Some(bounds) = bounds(decorators, Unit::Scaled(0), now) else {
        return Vec::new();
    };
    let ends = [bounds.lo, bounds.hi].into_iter().flatten();
    let ends = ends.filter_map(|end| i64::try_from(end).ok());
    let candidates = if bounds == Interval::default() {
        vec![0, 1, -1, type_hi, type_lo]
    } else {
        [0, 1, -1].into_iter().chain(ends).collect()
    };

    let step = multiple_of_step(decorators);
    let mut seen = HashSet::new();
    candidates
        .into_iter()
        .filter(|&c| bounds.clamp(i128::from(c)) == i128::from(c))
        .filter(|&c| (type_lo..=type_hi).contains(&c) && is_multiple(Decimal::from(c), step))
        .filter(|&c| seen.insert(c))
        .map(Value::Int)
        .collect()
}

/// Table of a coordinate in `[-limit, limit]`, in steps of `10^-6`.
fn coordinate_profile_table(
    limit: f64,
    decorators: &[Decorator],
    now: DateTime<Utc>,
) -> Vec<Value> {
    grid_float_table(&[0.0, -0.0, -limit, limit], 6, decorators, now)
}

/// `table`, or with bounds its values within them and their ends in steps of `10^-dp`.
fn grid_float_table(
    table: &[f64],
    dp: u32,
    decorators: &[Decorator],
    now: DateTime<Utc>,
) -> Vec<Value> {
    let Some(bounds) = bounds(decorators, Unit::Scaled(dp), now) else {
        return Vec::new();
    };
    if bounds == Interval::default() {
        return distinct_floats(table.to_vec(), decorators);
    }
    let unit = 10f64.powi(dp as i32);
    let end = |end: Option<i128>| end.map(|step| step as f64 / unit);
    bounded_floats(end(bounds.lo), end(bounds.hi), decorators)
}

fn float_profile_table(max: f64, decorators: &[Decorator]) -> Vec<Value> {
    match declared_float_interval("", decorators) {
        Ok(FloatInterval { lo: None, hi: None }) => {
            distinct_floats(vec![0.0, -0.0, max, f64::from_bits(1)], decorators)
        }
        Ok(FloatInterval { lo, hi }) => bounded_floats(lo, hi, decorators),
        Err(_) => Vec::new(),
    }
}

fn bounded_floats(lo: Option<f64>, hi: Option<f64>, decorators: &[Decorator]) -> Vec<Value> {
    let zeros = [0.0f64, -0.0f64]
        .into_iter()
        .filter(|&zero| FloatInterval { lo, hi }.contains(zero));
    distinct_floats(zeros.chain(lo).chain(hi).collect(), decorators)
}

/// The multiples of `@multiple_of` in `candidates`, each once.
fn distinct_floats(candidates: Vec<f64>, decorators: &[Decorator]) -> Vec<Value> {
    // Deduplicate by bit pattern so +0.0 and -0.0 stay distinct.
    let step = multiple_of_step(decorators);
    let mut seen = HashSet::new();
    candidates
        .into_iter()
        .filter(|c| {
            step.is_none()
                || Decimal::from_str(&c.to_string()).is_ok_and(|value| is_multiple(value, step))
        })
        .filter(|c| seen.insert(c.to_bits()))
        .map(Value::Float)
        .collect()
}

fn decimal_profile_table(
    precision: u32,
    scale: u32,
    decorators: &[Decorator],
    now: DateTime<Utc>,
) -> Vec<Value> {
    let step = Decimal::new(1, scale);
    let Ok(limit) = Decimal::try_from_i128_with_scale(decimal_limit(precision), scale) else {
        return Vec::new();
    };
    let zero = to_exact_scale(Decimal::ZERO, scale);
    let Some(bounds) = bounds(decorators, Unit::Scaled(scale), now) else {
        return Vec::new();
    };
    let candidates: Vec<Decimal> = if bounds == Interval::default() {
        vec![zero, step, limit, -limit]
    } else {
        let ends = [bounds.lo, bounds.hi].into_iter().flatten();
        let zero = (bounds.clamp(0) == 0).then_some(zero);
        zero.into_iter()
            .chain(ends.filter_map(|end| Decimal::try_from_i128_with_scale(end, scale).ok()))
            .collect()
    };

    let multiple = multiple_of_step(decorators);
    let mut seen = HashSet::new();
    candidates
        .into_iter()
        .filter(|&c| c.abs() <= limit && is_multiple(c, multiple))
        .filter(|&c| seen.insert(c))
        .map(Value::Decimal)
        .collect()
}

fn date_profile_table(decorators: &[Decorator], now: DateTime<Utc>) -> Vec<Value> {
    let table = temporal_table(decorators, Unit::Day, now);
    table.into_iter().filter_map(day_to_value).collect()
}

fn datetime_profile_table(decorators: &[Decorator], now: DateTime<Utc>) -> Vec<Value> {
    temporal_table(decorators, Unit::Second, now)
        .into_iter()
        .filter_map(second_to_datetime)
        .map(|dt| Value::DateTime(format_datetime_rfc3339_utc(dt)))
        .collect()
}

/// The ends of the bounds and those of three notable days that lie within them, in steps of
/// `unit`.
fn temporal_table(decorators: &[Decorator], unit: Unit, now: DateTime<Utc>) -> Vec<i128> {
    let Some(bounds) = bounds(decorators, unit, now) else {
        return Vec::new();
    };
    let days = [(1970, 1, 1), (1900, 1, 1), (2100, 12, 31)];
    let days = days
        .into_iter()
        .filter_map(|(year, month, day)| NaiveDate::from_ymd_opt(year, month, day))
        .map(|date| match unit {
            Unit::Second => i128::from(date.and_time(NaiveTime::MIN).and_utc().timestamp()),
            _ => i128::from(date.num_days_from_ce()),
        });
    let ends = [bounds.lo, bounds.hi].into_iter().flatten();
    let mut seen = HashSet::new();
    ends.chain(days)
        .filter(|&step| bounds.clamp(step) == step && seen.insert(step))
        .collect()
}

#[cfg(test)]
mod tests {
    use datjit_core::model::{Decorator, Entity, Field, PatternKind, RangeValue};
    use datjit_core::ports::{Clock, FixedClock};
    use datjit_core::types::{CompoundType, PrimitiveType, ReferenceType, SemanticType, TypeExpr};

    use crate::decorator_apply::coerce_to_type;
    use crate::rng::SeededRng;

    use super::*;

    #[test]
    fn test_curated_string_tables_counts_and_no_nul() {
        let edge = edge_strings();
        let hostile = hostile_strings();
        assert_eq!(edge.len(), 9);
        assert_eq!(hostile.len(), 19);
        assert_eq!(&hostile[..9], edge.as_slice());
        for s in &hostile {
            assert!(!s.contains('\0'), "hostile table must never contain NUL");
        }
    }

    #[test]
    fn test_profile_eligibility_exclusions() {
        let mut ent = Entity::new("Account");
        ent.coherence_groups
            .insert("id".into(), vec!["owner".into()]);

        let eligible = Field::new("note", TypeExpr::Primitive(PrimitiveType::String(None)));
        assert!(profile_eligible(Some(&ent), &eligible));

        let coherent = Field::new(
            "owner",
            TypeExpr::Semantic(SemanticType::new("person", "first")),
        );
        assert!(!profile_eligible(Some(&ent), &coherent));

        let primary = Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid))
            .with_decorators(vec![Decorator::Primary]);
        assert!(!profile_eligible(Some(&ent), &primary));

        let id_dec = Field::new("id2", TypeExpr::Primitive(PrimitiveType::Uuid))
            .with_decorators(vec![Decorator::Id]);
        assert!(!profile_eligible(Some(&ent), &id_dec));

        let unique = Field::new("key", TypeExpr::Primitive(PrimitiveType::String(None)))
            .with_decorators(vec![Decorator::Unique]);
        assert!(!profile_eligible(Some(&ent), &unique));

        let pattern = Field::new("code", TypeExpr::Primitive(PrimitiveType::String(None)))
            .with_decorators(vec![Decorator::Pattern(PatternKind::Template(
                "RF-{000}".into(),
            ))]);
        assert!(!profile_eligible(Some(&ent), &pattern));

        let pinned = Field::new("motto", TypeExpr::Primitive(PrimitiveType::String(None)))
            .with_decorators(vec![Decorator::Profile("realistic".into())]);
        assert!(!profile_eligible(Some(&ent), &pinned));

        let bare_pinned = Field::new("motto2", TypeExpr::Primitive(PrimitiveType::String(None)))
            .with_decorators(vec![Decorator::Custom {
                name: "profile".into(),
                raw_args: vec![],
            }]);
        assert!(!profile_eligible(Some(&ent), &bare_pinned));

        let ref_list = Field::new(
            "refs",
            TypeExpr::Compound(CompoundType::List(Box::new(TypeExpr::Reference(
                ReferenceType::BelongsTo {
                    target: "User".into(),
                    target_field: None,
                    optional: false,
                },
            )))),
        );
        assert!(!profile_eligible(Some(&ent), &ref_list));

        let stateful = Field::new("ts", TypeExpr::Primitive(PrimitiveType::DateTime))
            .with_decorators(vec![Decorator::Series {
                start: "2026-01-01".into(),
                interval: "1d".into(),
                jitter: None,
            }]);
        assert!(!profile_eligible(Some(&ent), &stateful));
    }

    #[test]
    fn test_profile_realistic_zero_draws_and_edge_exact_two_draws() {
        struct CountingRng(SeededRng, usize);
        impl rand::RngCore for CountingRng {
            fn next_u32(&mut self) -> u32 {
                self.1 += 1;
                self.0.next_u32()
            }
            fn next_u64(&mut self) -> u64 {
                self.1 += 1;
                self.0.next_u64()
            }
            fn fill_bytes(&mut self, dest: &mut [u8]) {
                self.1 += 1;
                self.0.fill_bytes(dest);
            }
            fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand::Error> {
                self.1 += 1;
                self.0.try_fill_bytes(dest)
            }
        }

        let now = FixedClock::default().now();
        let field = Field::new("note", TypeExpr::Primitive(PrimitiveType::String(None)));

        // Realistic -> 0 draws
        let mut r1 = CountingRng(SeededRng::new(42), 0);
        let out = apply_profile_substitution(
            None,
            &field,
            Value::String("orig".into()),
            GenerationProfile::Realistic,
            now,
            &mut r1,
        );
        assert_eq!(out, Value::String("orig".into()));
        assert_eq!(r1.1, 0);

        // Inert type (Bool) under Hostile -> 0 draws
        let bool_field = Field::new("active", TypeExpr::Primitive(PrimitiveType::Bool));
        let mut r2 = CountingRng(SeededRng::new(42), 0);
        let out2 = apply_profile_substitution(
            None,
            &bool_field,
            Value::Bool(true),
            GenerationProfile::Hostile,
            now,
            &mut r2,
        );
        assert_eq!(out2, Value::Bool(true));
        assert_eq!(r2.1, 0);

        // Eligible field under Edge and Hostile consumes exact 2 draws (u + idx) regardless of u < 0.5 or u >= 0.5
        for (profile, table_len) in [
            (GenerationProfile::Edge, 9usize),
            (GenerationProfile::Hostile, 19usize),
        ] {
            let mut saw_sub = false;
            let mut saw_keep = false;
            for seed in 0..20u64 {
                let mut r_actual = CountingRng(SeededRng::new(seed), 0);
                let mut r_expected = CountingRng(SeededRng::new(seed), 0);
                let u: f64 = r_expected.gen::<f64>();
                let _idx = r_expected.gen_range(0..table_len);

                let out = apply_profile_substitution(
                    None,
                    &field,
                    Value::String("orig".into()),
                    profile,
                    now,
                    &mut r_actual,
                );
                assert_eq!(
                    r_actual.1, r_expected.1,
                    "must execute exact 2-draw sequence (u + idx) on seed {seed}"
                );
                assert_eq!(
                    r_actual.gen::<u64>(),
                    r_expected.gen::<u64>(),
                    "RNG stream position must match exact 2-draw sequence"
                );
                if u < 0.5 {
                    saw_sub = true;
                    assert_ne!(out, Value::String("orig".into()));
                } else {
                    saw_keep = true;
                    assert_eq!(out, Value::String("orig".into()));
                }
            }
            assert!(
                saw_sub && saw_keep,
                "expected both substitute and keep branches"
            );
        }
    }

    #[test]
    fn test_profile_tables_honor_range_and_compound_wrappers() {
        let now = FixedClock::default().now();

        let ranged_int = profile_table(
            GenerationProfile::Edge,
            &TypeExpr::Primitive(PrimitiveType::Int(None)),
            &[Decorator::Range {
                lo: RangeValue::Int(18),
                hi: RangeValue::Int(99),
                lo_exclusive: false,
                hi_exclusive: false,
            }],
            now,
        );
        assert_eq!(ranged_int, vec![Value::Int(18), Value::Int(99)]);

        let ranged_date = profile_table(
            GenerationProfile::Edge,
            &TypeExpr::Primitive(PrimitiveType::Date),
            &[Decorator::Range {
                lo: RangeValue::Date("2020-01-01".into()),
                hi: RangeValue::Date("2025-12-31".into()),
                lo_exclusive: false,
                hi_exclusive: false,
            }],
            now,
        );
        assert_eq!(
            ranged_date,
            vec![
                Value::Date("2020-01-01".into()),
                Value::Date("2025-12-31".into()),
            ]
        );

        let uuid_tbl = profile_table(
            GenerationProfile::Edge,
            &TypeExpr::Primitive(PrimitiveType::Uuid),
            &[],
            now,
        );
        assert_eq!(
            uuid_tbl,
            vec![Value::Uuid("00000000-0000-0000-0000-000000000000".into())]
        );

        let nullable_uuid = profile_table(
            GenerationProfile::Edge,
            &TypeExpr::Compound(CompoundType::Nullable(Box::new(TypeExpr::Primitive(
                PrimitiveType::Uuid,
            )))),
            &[],
            now,
        );
        assert_eq!(
            nullable_uuid,
            vec![
                Value::Null,
                Value::Uuid("00000000-0000-0000-0000-000000000000".into()),
            ]
        );

        let list_uuid = profile_table(
            GenerationProfile::Edge,
            &TypeExpr::Compound(CompoundType::List(Box::new(TypeExpr::Primitive(
                PrimitiveType::Uuid,
            )))),
            &[],
            now,
        );
        assert_eq!(
            list_uuid,
            vec![
                Value::List(vec![]),
                Value::List(vec![Value::Uuid(
                    "00000000-0000-0000-0000-000000000000".into()
                )]),
            ]
        );
    }

    #[test]
    fn test_profile_exclusive_float_int_bounds_and_decimal_scale_clamp_and_datetime_eod() {
        let now = FixedClock::default().now();

        let int_table = |decorators: &[Decorator]| int_profile_table(None, decorators, now);
        // Exclusive float bounds on int: 1.5 < x < 3.5 -> [2, 3], 2.0 < x < 5.0 -> [3, 4]
        assert_eq!(
            int_table(&[Decorator::Range {
                lo: RangeValue::Float(1.5),
                hi: RangeValue::Float(3.5),
                lo_exclusive: true,
                hi_exclusive: true,
            }]),
            vec![Value::Int(2), Value::Int(3)]
        );
        assert_eq!(
            int_table(&[Decorator::Range {
                lo: RangeValue::Float(2.0),
                hi: RangeValue::Float(5.0),
                lo_exclusive: true,
                hi_exclusive: true,
            }]),
            vec![Value::Int(3), Value::Int(4)]
        );

        // Decimal scale > 28 clamped to 28 without panic
        let dec30 = profile_table(
            GenerationProfile::Edge,
            &TypeExpr::Primitive(PrimitiveType::Decimal(38, 30)),
            &[],
            now,
        );
        assert_eq!(dec30.len(), 4);

        // Decimal float range bounds: inward rescaling & no binary noise
        let dec_ranged = profile_table(
            GenerationProfile::Edge,
            &TypeExpr::Primitive(PrimitiveType::Decimal(10, 2)),
            &[Decorator::Range {
                lo: RangeValue::Float(0.1),
                hi: RangeValue::Float(10.004),
                lo_exclusive: false,
                hi_exclusive: false,
            }],
            now,
        );
        assert_eq!(
            dec_ranged
                .iter()
                .map(Value::to_output_string)
                .collect::<Vec<_>>(),
            vec!["0.10", "10.00"]
        );

        // DateTime range with date-only hi expands to end-of-day (23:59:59Z)
        let dt_tbl = profile_table(
            GenerationProfile::Edge,
            &TypeExpr::Primitive(PrimitiveType::DateTime),
            &[Decorator::Range {
                lo: RangeValue::Date("2020-01-01".into()),
                hi: RangeValue::Date("2025-12-31".into()),
                lo_exclusive: false,
                hi_exclusive: false,
            }],
            now,
        );
        assert_eq!(
            dt_tbl,
            vec![
                Value::DateTime("2020-01-01T00:00:00Z".into()),
                Value::DateTime("2025-12-31T23:59:59Z".into()),
            ]
        );
    }

    #[test]
    fn test_decimal_boundaries_fit_the_declared_type() {
        for precision in 1..=38u8 {
            for scale in 0..=precision {
                let ty = TypeExpr::Primitive(PrimitiveType::Decimal(precision, scale));
                let table = profile_table(
                    GenerationProfile::Edge,
                    &ty,
                    &[],
                    FixedClock::default().now(),
                );
                let integer_digits = usize::from(precision - scale);
                for value in &table {
                    let Value::Decimal(d) = value else {
                        panic!("{value:?} is not a decimal");
                    };
                    let text = d.abs().trunc().to_string();
                    let digits = text.trim_start_matches('0').len();
                    assert!(
                        digits <= integer_digits,
                        "decimal({precision},{scale}): {d}"
                    );
                    assert_eq!(d.scale(), u32::from(scale).min(28));
                    assert_eq!(
                        coerce_to_type(
                            value.clone(),
                            &ty,
                            &datjit_core::model::DdlDocument::new("t")
                        )
                        .unwrap(),
                        *value
                    );
                }
                assert!(table.len() >= 3, "decimal({precision},{scale}): {table:?}");
            }
        }
    }
}
