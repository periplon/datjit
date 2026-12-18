//! Generation profile substitution pass (`realistic`, `edge`, `hostile`).
//!
//! Applied right after field generation (after `@range`, `@multiple_of`, `@len`).
//! - `GenerationProfile::Realistic` returns immediately with **zero** RNG draws.
//! - Eligible fields with a non-empty boundary table consume **exactly 2 draws**
//!   (`u = rng.gen::<f64>()`, `idx = rng.gen_range(0..table.len())`) and substitute
//!   `table[idx]` iff `u < 0.5`.
//! - Declared `@len` does NOT constrain substituted boundary strings; numeric and
//!   temporal boundary tables DO honor declared `@range` bounds.

use std::collections::HashSet;
use std::str::FromStr;

use chrono::{DateTime, Duration, TimeZone, Utc};
use rand::Rng;
use rust_decimal::Decimal;
use uuid::Uuid;

use datjit_core::model::decorator::{Decorator, RangeValue};
use datjit_core::model::entity::{Entity, Field};
use datjit_core::ports::GenerationProfile;
use datjit_core::stateful::is_stateful;
use datjit_core::types::{CompoundType, PrimitiveType, TypeExpr};
use datjit_core::value::Value;

use crate::decorator_apply::parse_time_bound;
use crate::passes::{float_to_i64_saturating, format_datetime_rfc3339_utc, type_has_reference};
use crate::primitive_gen::{scale_decimal_bound, to_exact_scale};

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
/// Excludes: `@primary`, `@id`, `@auto`, `@unique`, `@pattern`, `@derived`, `@compute`,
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
        .any(|d| matches!(d, Decorator::Pattern(_)))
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
/// `Any`, `Enum`, `Named`, `Map`, `Tuple`, `Union`, `Reference`), causing zero RNG draws.
pub fn profile_table(
    profile: GenerationProfile,
    ty: &TypeExpr,
    decorators: &[Decorator],
    now: DateTime<Utc>,
) -> Vec<Value> {
    match ty {
        TypeExpr::Primitive(prim) => primitive_profile_table(profile, prim, decorators, now),
        TypeExpr::Semantic(_) => string_profile_table(profile),
        TypeExpr::Compound(CompoundType::List(elem_ty)) => {
            let elems = profile_table(profile, elem_ty, &[], now);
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
        PrimitiveType::String(_) => string_profile_table(profile),
        PrimitiveType::Int(_) => int_profile_table(decorators),
        PrimitiveType::Float(_) => float_profile_table(decorators),
        PrimitiveType::Decimal(_, scale) => {
            decimal_profile_table(u32::from(*scale).min(28), decorators)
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

fn string_profile_table(profile: GenerationProfile) -> Vec<Value> {
    let src = match profile {
        GenerationProfile::Hostile => hostile_strings(),
        GenerationProfile::Edge | GenerationProfile::Realistic => edge_strings(),
    };
    src.into_iter().map(Value::String).collect()
}

fn int_profile_table(decorators: &[Decorator]) -> Vec<Value> {
    let candidates: Vec<i64> = if let Some((lo, hi)) = int_range_bounds(decorators) {
        let mut cands = Vec::with_capacity(5);
        for c in [0i64, 1, -1] {
            if c >= lo && c <= hi {
                cands.push(c);
            }
        }
        cands.push(lo);
        cands.push(hi);
        cands
    } else {
        vec![0, 1, -1, i64::MAX, i64::MIN]
    };

    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(candidates.len());
    for c in candidates {
        if seen.insert(c) {
            out.push(Value::Int(c));
        }
    }
    out
}

fn float_profile_table(decorators: &[Decorator]) -> Vec<Value> {
    let candidates: Vec<f64> = if let Some((lo, hi)) = float_range_bounds(decorators) {
        let mut cands = Vec::with_capacity(4);
        for c in [0.0f64, -0.0f64] {
            if c >= lo && c <= hi {
                cands.push(c);
            }
        }
        cands.push(lo);
        cands.push(hi);
        cands
    } else {
        vec![0.0, -0.0, f64::MAX, f64::from_bits(1)]
    };

    // Deduplicate by bit pattern so +0.0 and -0.0 stay distinct.
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(candidates.len());
    for c in candidates {
        if seen.insert(c.to_bits()) {
            out.push(Value::Float(c));
        }
    }
    out
}

fn decimal_profile_table(scale: u32, decorators: &[Decorator]) -> Vec<Value> {
    let scale = scale.min(28);
    let step = Decimal::new(1, scale);
    let candidates: Vec<Decimal> = if let Some((lo, hi)) = decimal_range_bounds(scale, decorators) {
        let mut cands = Vec::with_capacity(3);
        let zero = to_exact_scale(Decimal::ZERO, scale);
        if zero >= lo && zero <= hi {
            cands.push(zero);
        }
        cands.push(lo);
        cands.push(hi);
        cands
    } else {
        vec![
            to_exact_scale(Decimal::ZERO, scale),
            step,
            Decimal::MAX,
            Decimal::MIN,
        ]
    };

    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(candidates.len());
    for c in candidates {
        if seen.insert(c) {
            out.push(Value::Decimal(c));
        }
    }
    out
}

fn date_profile_table(decorators: &[Decorator], now: DateTime<Utc>) -> Vec<Value> {
    let epoch = Utc.with_ymd_and_hms(1970, 1, 1, 0, 0, 0).single();
    let early = Utc.with_ymd_and_hms(1900, 1, 1, 0, 0, 0).single();
    let late = Utc.with_ymd_and_hms(2100, 12, 31, 0, 0, 0).single();
    let defaults: Vec<_> = [epoch, early, late]
        .into_iter()
        .flatten()
        .map(|dt| dt.date_naive())
        .collect();

    let dates = if let Some(b) = time_range_bounds(decorators, now) {
        let one_day = Duration::try_days(1);
        let eff_lo = if b.lo_exclusive {
            one_day
                .and_then(|d| b.lo.date_naive().checked_add_signed(d))
                .unwrap_or_else(|| b.lo.date_naive())
        } else {
            b.lo.date_naive()
        };
        let eff_hi = if b.hi_exclusive {
            one_day
                .and_then(|d| b.hi.date_naive().checked_sub_signed(d))
                .unwrap_or_else(|| b.hi.date_naive())
        } else {
            b.hi.date_naive()
        };
        if eff_lo <= eff_hi {
            let mut out = vec![eff_lo, eff_hi];
            for c in &defaults {
                if *c >= eff_lo && *c <= eff_hi {
                    out.push(*c);
                }
            }
            out
        } else {
            defaults
        }
    } else {
        defaults
    };

    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(dates.len());
    for d in dates {
        if seen.insert(d) {
            out.push(Value::Date(d.format("%Y-%m-%d").to_string()));
        }
    }
    out
}

fn datetime_profile_table(decorators: &[Decorator], now: DateTime<Utc>) -> Vec<Value> {
    let epoch = Utc.with_ymd_and_hms(1970, 1, 1, 0, 0, 0).single();
    let early = Utc.with_ymd_and_hms(1900, 1, 1, 0, 0, 0).single();
    let late = Utc.with_ymd_and_hms(2100, 12, 31, 0, 0, 0).single();
    let defaults: Vec<DateTime<Utc>> = [epoch, early, late].into_iter().flatten().collect();

    let dts = if let Some(b) = time_range_bounds(decorators, now) {
        let mut hi_dt = b.hi;
        if b.hi_date_only {
            if let Some(end_of_day) = Duration::try_seconds(86_399) {
                hi_dt = hi_dt.checked_add_signed(end_of_day).unwrap_or(hi_dt);
            }
        }
        let one_ns = Duration::nanoseconds(1);
        let eff_lo = if b.lo_exclusive {
            b.lo.checked_add_signed(one_ns).unwrap_or(b.lo)
        } else {
            b.lo
        };
        let eff_hi = if b.hi_exclusive {
            hi_dt.checked_sub_signed(one_ns).unwrap_or(hi_dt)
        } else {
            hi_dt
        };
        if eff_lo <= eff_hi {
            let mut out = vec![eff_lo, eff_hi];
            for c in &defaults {
                if *c >= eff_lo && *c <= eff_hi {
                    out.push(*c);
                }
            }
            out
        } else {
            defaults
        }
    } else {
        defaults
    };

    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(dts.len());
    for dt in dts {
        if seen.insert(dt) {
            out.push(Value::DateTime(format_datetime_rfc3339_utc(dt)));
        }
    }
    out
}

fn int_range_bounds(decorators: &[Decorator]) -> Option<(i64, i64)> {
    for dec in decorators {
        if let Decorator::Range {
            lo,
            hi,
            lo_exclusive,
            hi_exclusive,
        } = dec
        {
            let eff_lo = match lo {
                RangeValue::Int(n) => {
                    if *lo_exclusive {
                        n.saturating_add(1)
                    } else {
                        *n
                    }
                }
                RangeValue::Float(f) if f.is_finite() => {
                    if *lo_exclusive {
                        float_to_i64_saturating(f.floor()).saturating_add(1)
                    } else {
                        float_to_i64_saturating(f.ceil())
                    }
                }
                _ => continue,
            };
            let eff_hi = match hi {
                RangeValue::Int(n) => {
                    if *hi_exclusive {
                        n.saturating_sub(1)
                    } else {
                        *n
                    }
                }
                RangeValue::Float(f) if f.is_finite() => {
                    if *hi_exclusive {
                        float_to_i64_saturating(f.ceil()).saturating_sub(1)
                    } else {
                        float_to_i64_saturating(f.floor())
                    }
                }
                _ => continue,
            };
            if eff_lo <= eff_hi {
                return Some((eff_lo, eff_hi));
            }
        }
    }
    None
}

fn float_range_bounds(decorators: &[Decorator]) -> Option<(f64, f64)> {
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
                RangeValue::Float(f) if f.is_finite() => *f,
                _ => continue,
            };
            let hi_f = match hi {
                RangeValue::Int(n) => *n as f64,
                RangeValue::Float(f) if f.is_finite() => *f,
                _ => continue,
            };
            let eps = ((hi_f - lo_f).abs() * 1e-9).max(1e-10);
            let eff_lo = if *lo_exclusive { lo_f + eps } else { lo_f };
            let eff_hi = if *hi_exclusive { hi_f - eps } else { hi_f };
            if eff_lo <= eff_hi {
                return Some((eff_lo, eff_hi));
            }
        }
    }
    None
}

fn decimal_range_bounds(scale: u32, decorators: &[Decorator]) -> Option<(Decimal, Decimal)> {
    let scale = scale.min(28);
    let step = Decimal::new(1, scale);
    for dec in decorators {
        if let Decorator::Range {
            lo,
            hi,
            lo_exclusive,
            hi_exclusive,
        } = dec
        {
            let lo_d = match lo {
                RangeValue::Int(n) => Decimal::from(*n),
                RangeValue::Float(f) if f.is_finite() => Decimal::from_str(&format!("{f}")).ok()?,
                _ => continue,
            };
            let hi_d = match hi {
                RangeValue::Int(n) => Decimal::from(*n),
                RangeValue::Float(f) if f.is_finite() => Decimal::from_str(&format!("{f}")).ok()?,
                _ => continue,
            };
            let lo_scaled = scale_decimal_bound(lo_d, scale, true);
            let eff_lo = if *lo_exclusive {
                if lo_scaled > lo_d {
                    lo_scaled
                } else {
                    lo_scaled.checked_add(step)?
                }
            } else {
                lo_scaled
            };
            let hi_scaled = scale_decimal_bound(hi_d, scale, false);
            let eff_hi = if *hi_exclusive {
                if hi_scaled < hi_d {
                    hi_scaled
                } else {
                    hi_scaled.checked_sub(step)?
                }
            } else {
                hi_scaled
            };
            if eff_lo <= eff_hi {
                return Some((eff_lo, eff_hi));
            }
        }
    }
    None
}

struct TimeRangeBounds {
    lo: DateTime<Utc>,
    hi: DateTime<Utc>,
    hi_date_only: bool,
    lo_exclusive: bool,
    hi_exclusive: bool,
}

fn time_range_bounds(decorators: &[Decorator], now: DateTime<Utc>) -> Option<TimeRangeBounds> {
    for dec in decorators {
        if let Decorator::Range {
            lo,
            hi,
            lo_exclusive,
            hi_exclusive,
        } = dec
        {
            let (lo_dt, _) = parse_time_bound(lo, now, None)?;
            let (hi_dt, hi_date_only) = parse_time_bound(hi, now, None)?;
            return Some(TimeRangeBounds {
                lo: lo_dt,
                hi: hi_dt,
                hi_date_only,
                lo_exclusive: *lo_exclusive,
                hi_exclusive: *hi_exclusive,
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use datjit_core::model::{Decorator, Entity, Field, PatternKind, RangeValue};
    use datjit_core::ports::{Clock, FixedClock};
    use datjit_core::types::{CompoundType, PrimitiveType, ReferenceType, SemanticType, TypeExpr};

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

        // Exclusive float bounds on int: 1.5 < x < 3.5 -> [2, 3], 2.0 < x < 5.0 -> [3, 4]
        assert_eq!(
            int_range_bounds(&[Decorator::Range {
                lo: RangeValue::Float(1.5),
                hi: RangeValue::Float(3.5),
                lo_exclusive: true,
                hi_exclusive: true,
            }]),
            Some((2, 3))
        );
        assert_eq!(
            int_range_bounds(&[Decorator::Range {
                lo: RangeValue::Float(2.0),
                hi: RangeValue::Float(5.0),
                lo_exclusive: true,
                hi_exclusive: true,
            }]),
            Some((3, 4))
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
}
