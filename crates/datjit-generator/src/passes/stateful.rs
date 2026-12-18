//! Entity post-pass for stateful time-series sequences (`@series`, `@walk`, `@chain`).
//!
//! Populates stateful fields across rows in index order from per-field substreams off
//! `ent_rng` (`"series:{f}"`, `"walk:{f}"`, `"chain:{f}"`).
//!
//! Determinism guarantees:
//! - Entities without non-`@internal` stateful fields derive **zero** substreams and make
//!   **zero** RNG draws.
//! - `@series` with `jitter == 0` makes **zero** draws.
//! - `@walk` row 0 is `start` with **zero** draws; each subsequent row consumes exactly
//!   1 standard normal draw.
//! - `@chain` row 0 is `start` with **zero** draws; each subsequent row ALWAYS consumes
//!   exactly 1 uniform `f64` draw, even when the current state is absorbing.

use chrono::Duration;
use indexmap::IndexMap;
use rand::Rng;
use rand_distr::StandardNormal;
use rust_decimal::{Decimal, RoundingStrategy};

use datjit_core::error::DatjitError;
use datjit_core::model::decorator::{Decorator, RangeValue};
use datjit_core::model::entity::{Entity, Field};
use datjit_core::model::enum_def::EnumDef;
use datjit_core::stateful::{
    chain_enum_values, is_stateful, parse_chain_config, parse_series_config, parse_walk_config,
};
use datjit_core::types::{PrimitiveType, TypeExpr};
use datjit_core::value::Value;

use crate::context::GenerationContext;
use crate::passes::render::{apply_render_text_value, is_render_text};
use crate::passes::{float_to_i64_saturating, format_datetime_rfc3339_utc};
use crate::primitive_gen::to_exact_scale;
use crate::rng::SeededRng;

/// Populate all non-`@internal` `@series`, `@walk`, and `@chain` fields on `entity`.
///
/// Returns `Ok(true)` if at least one stateful field was populated, `Ok(false)` otherwise
/// (consuming zero substreams and zero RNG draws).
pub fn apply_stateful_sequences(
    entity: &Entity,
    rows: &mut [IndexMap<String, Value>],
    ent_rng: &SeededRng,
    ctx: &GenerationContext<'_>,
) -> Result<bool, DatjitError> {
    let mut touched = false;

    for (fname, field) in &entity.fields {
        if !is_stateful(field) || field.is_internal() {
            continue;
        }
        touched = true;

        let target = StatefulFieldTarget {
            entity_name: &entity.name,
            fname,
            field,
        };
        for dec in &field.decorators {
            match dec {
                Decorator::Series {
                    start,
                    interval,
                    jitter,
                } => {
                    let mut sub = ent_rng.substream(&format!("series:{fname}"));
                    let spec = SeriesSpec {
                        start,
                        interval,
                        jitter: jitter.as_deref(),
                    };
                    apply_series(&target, &spec, rows, &mut sub)?;
                    break;
                }
                Decorator::Walk {
                    start,
                    drift,
                    volatility,
                    min,
                    max,
                } => {
                    let mut sub = ent_rng.substream(&format!("walk:{fname}"));
                    let spec = WalkSpec {
                        start: *start,
                        drift: *drift,
                        volatility: *volatility,
                        min: *min,
                        max: *max,
                    };
                    apply_walk(&target, &spec, rows, &mut sub)?;
                    break;
                }
                Decorator::Chain { transitions, start } => {
                    let mut sub = ent_rng.substream(&format!("chain:{fname}"));
                    let spec = ChainSpec {
                        transitions,
                        start: start.as_deref(),
                        enums: &ctx.doc.enums,
                    };
                    apply_chain(&target, &spec, rows, &mut sub)?;
                    break;
                }
                _ => {}
            }
        }

        if is_render_text(field) {
            for row in rows.iter_mut() {
                if let Some(val) = row.get(fname).cloned() {
                    row.insert(fname.clone(), apply_render_text_value(val, field));
                }
            }
        }
    }

    Ok(touched)
}

struct StatefulFieldTarget<'a> {
    entity_name: &'a str,
    fname: &'a str,
    field: &'a Field,
}

struct SeriesSpec<'a> {
    start: &'a str,
    interval: &'a str,
    jitter: Option<&'a str>,
}

struct WalkSpec {
    start: f64,
    drift: f64,
    volatility: f64,
    min: Option<f64>,
    max: Option<f64>,
}

struct ChainSpec<'a> {
    transitions: &'a str,
    start: Option<&'a str>,
    enums: &'a IndexMap<String, EnumDef>,
}

fn apply_series(
    target: &StatefulFieldTarget<'_>,
    spec: &SeriesSpec<'_>,
    rows: &mut [IndexMap<String, Value>],
    sub: &mut impl Rng,
) -> Result<(), DatjitError> {
    let cfg = parse_series_config(spec.start, spec.interval, spec.jitter)
        .map_err(|msg| DatjitError::validation_field(target.entity_name, target.fname, msg))?;
    let date_only = matches!(
        target.field.type_expr,
        TypeExpr::Primitive(PrimitiveType::Date)
    );

    for (i, row) in rows.iter_mut().enumerate() {
        let step_offset = checked_scale_duration(cfg.interval, i).ok_or_else(|| {
            DatjitError::validation_field(
                target.entity_name,
                target.fname,
                "@series: interval duration overflow",
            )
        })?;
        let mut t = cfg.start.checked_add_signed(step_offset).ok_or_else(|| {
            DatjitError::validation_field(
                target.entity_name,
                target.fname,
                "@series: timestamp overflow",
            )
        })?;

        if cfg.jitter > Duration::zero() {
            let u: f64 = sub.gen::<f64>() * 2.0 - 1.0;
            let jitter_nanos = duration_to_nanos_f64(cfg.jitter);
            let delta_nanos = (u * jitter_nanos).trunc();
            if let Some(delta) = nanos_f64_to_duration(delta_nanos) {
                t = t.checked_add_signed(delta).ok_or_else(|| {
                    DatjitError::validation_field(
                        target.entity_name,
                        target.fname,
                        "@series: jittered timestamp overflow",
                    )
                })?;
            }
        }

        let val = if date_only {
            Value::Date(t.date_naive().format("%Y-%m-%d").to_string())
        } else {
            Value::DateTime(format_datetime_rfc3339_utc(t))
        };
        row.insert(target.fname.to_string(), val);
    }

    Ok(())
}

fn apply_walk(
    target: &StatefulFieldTarget<'_>,
    spec: &WalkSpec,
    rows: &mut [IndexMap<String, Value>],
    sub: &mut impl Rng,
) -> Result<(), DatjitError> {
    let cfg = parse_walk_config(spec.start, spec.drift, spec.volatility, spec.min, spec.max)
        .map_err(|msg| DatjitError::validation_field(target.entity_name, target.fname, msg))?;

    let (lo, hi) = if cfg.min.is_none() && cfg.max.is_none() {
        match extract_numeric_range(&target.field.decorators) {
            Some((rlo, rhi)) => (Some(rlo), Some(rhi)),
            None => (None, None),
        }
    } else {
        (cfg.min, cfg.max)
    };

    let mut x = cfg.start;
    for (i, row) in rows.iter_mut().enumerate() {
        if i > 0 {
            let n: f64 = sub.sample(StandardNormal);
            let next = x + cfg.drift + cfg.volatility * n;
            if next.is_finite() {
                x = next;
            }
            if let Some(min_bound) = lo {
                if x < min_bound {
                    x = min_bound;
                }
            }
            if let Some(max_bound) = hi {
                if x > max_bound {
                    x = max_bound;
                }
            }
        }
        row.insert(
            target.fname.to_string(),
            format_walk_value(&target.field.type_expr, x),
        );
    }

    Ok(())
}

fn format_walk_value(ty: &TypeExpr, x: f64) -> Value {
    match ty {
        TypeExpr::Primitive(PrimitiveType::Int(_)) => {
            // Rust f64::round is half-away-from-zero
            Value::Int(float_to_i64_saturating(x.round()))
        }
        TypeExpr::Primitive(PrimitiveType::Decimal(_, scale)) => {
            let dp = u32::from(*scale).min(28);
            let saturate = || {
                if x.is_sign_negative() {
                    Decimal::MIN
                } else {
                    Decimal::MAX
                }
            };
            let d = if !x.is_finite() {
                saturate()
            } else {
                Decimal::from_f64_retain(x).unwrap_or_else(saturate)
            };
            let rounded = d.round_dp_with_strategy(dp, RoundingStrategy::MidpointAwayFromZero);
            Value::Decimal(to_exact_scale(rounded, dp))
        }
        _ => {
            let rounded = (x * 100.0).round() / 100.0;
            Value::Float(if rounded == 0.0 { 0.0 } else { rounded })
        }
    }
}

fn apply_chain(
    target: &StatefulFieldTarget<'_>,
    spec: &ChainSpec<'_>,
    rows: &mut [IndexMap<String, Value>],
    sub: &mut impl Rng,
) -> Result<(), DatjitError> {
    let cfg = parse_chain_config(spec.transitions, spec.start)
        .map_err(|msg| DatjitError::validation_field(target.entity_name, target.fname, msg))?;

    let mut state = match cfg.start {
        Some(s) => s,
        None => {
            let variants = chain_enum_values(target.field, spec.enums).ok_or_else(|| {
                DatjitError::validation_field(
                    target.entity_name,
                    target.fname,
                    "@chain requires an enum field",
                )
            })?;
            variants.into_iter().next().ok_or_else(|| {
                DatjitError::validation_field(
                    target.entity_name,
                    target.fname,
                    "@chain enum field has no variants",
                )
            })?
        }
    };

    for (i, row) in rows.iter_mut().enumerate() {
        if i > 0 {
            // ALWAYS draw 1 uniform f64 even when the current state is absorbing.
            let u: f64 = sub.gen::<f64>();
            if let Some(edges) = cfg.transitions.get(&state) {
                if !edges.is_empty() {
                    let mut acc = 0.0;
                    let mut next = edges[edges.len() - 1].to.as_str();
                    for edge in edges {
                        acc += edge.prob;
                        if u < acc {
                            next = edge.to.as_str();
                            break;
                        }
                    }
                    state = next.to_string();
                }
            }
        }
        row.insert(target.fname.to_string(), Value::String(state.clone()));
    }

    Ok(())
}

fn extract_numeric_range(decorators: &[Decorator]) -> Option<(f64, f64)> {
    for dec in decorators {
        if let Decorator::Range { lo, hi, .. } = dec {
            let lo_f = range_val_f64(lo)?;
            let hi_f = range_val_f64(hi)?;
            if lo_f.is_finite() && hi_f.is_finite() && lo_f <= hi_f {
                return Some((lo_f, hi_f));
            }
        }
    }
    None
}

fn range_val_f64(rv: &RangeValue) -> Option<f64> {
    match rv {
        RangeValue::Int(n) => Some(*n as f64),
        RangeValue::Float(f) => Some(*f),
        _ => None,
    }
}

/// Checked `dur * factor` avoiding signed nanosecond overflow.
fn checked_scale_duration(dur: Duration, factor: usize) -> Option<Duration> {
    let factor_i128 = i128::try_from(factor).ok()?;
    let secs = dur.num_seconds();
    let rem = dur - Duration::try_seconds(secs)?;
    let rem_nanos = i128::from(rem.num_nanoseconds()?);
    let total_nanos = i128::from(secs)
        .checked_mul(1_000_000_000)?
        .checked_add(rem_nanos)?
        .checked_mul(factor_i128)?;
    let out_secs = i64::try_from(total_nanos.div_euclid(1_000_000_000)).ok()?;
    let out_nanos = i64::try_from(total_nanos.rem_euclid(1_000_000_000)).ok()?;
    Duration::try_seconds(out_secs)?.checked_add(&Duration::nanoseconds(out_nanos))
}

fn duration_to_nanos_f64(dur: Duration) -> f64 {
    dur.num_nanoseconds()
        .map(|n| n as f64)
        .unwrap_or_else(|| dur.num_seconds() as f64 * 1e9)
}

fn nanos_f64_to_duration(nanos: f64) -> Option<Duration> {
    if !nanos.is_finite() || nanos.abs() >= (i128::MAX as f64) {
        return None;
    }
    let total = nanos as i128;
    let secs = i64::try_from(total.div_euclid(1_000_000_000)).ok()?;
    let rem = i64::try_from(total.rem_euclid(1_000_000_000)).ok()?;
    Duration::try_seconds(secs)?.checked_add(&Duration::nanoseconds(rem))
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;
    use std::sync::Arc;

    use datjit_core::model::{DdlDocument, Decorator, Entity, EnumDef, Field, RangeValue};
    use datjit_core::ports::{FixedClock, NoopWarningSink};
    use datjit_core::types::{EnumRef, PrimitiveType, TypeExpr};

    use super::*;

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
    fn test_series_date_and_datetime_with_and_without_jitter() {
        let mut doc = DdlDocument::new("ts");
        let mut ent = Entity::new("Metric");
        ent.fields.insert(
            "day".into(),
            Field::new("day", TypeExpr::Primitive(PrimitiveType::Date)).with_decorators(vec![
                Decorator::Series {
                    start: "2026-01-01".into(),
                    interval: "1d".into(),
                    jitter: None,
                },
            ]),
        );
        ent.fields.insert(
            "ts".into(),
            Field::new("ts", TypeExpr::Primitive(PrimitiveType::DateTime)).with_decorators(vec![
                Decorator::Series {
                    start: "2026-01-01T00:00:00Z".into(),
                    interval: "1m".into(),
                    jitter: Some("10s".into()),
                },
            ]),
        );
        doc.entities.insert("Metric".into(), ent.clone());

        let ctx = make_ctx(&doc);
        let mut rows: Vec<IndexMap<String, Value>> = (0..5).map(|_| IndexMap::new()).collect();
        let ent_rng = SeededRng::new(42);
        assert!(apply_stateful_sequences(&ent, &mut rows, &ent_rng, &ctx).unwrap());

        assert_eq!(rows[0]["day"], Value::Date("2026-01-01".into()));
        assert_eq!(rows[1]["day"], Value::Date("2026-01-02".into()));
        assert_eq!(rows[4]["day"], Value::Date("2026-01-05".into()));

        // Monotonic because jitter (10s) < interval/2 (30s)
        let mut prev = String::new();
        for row in &rows {
            match &row["ts"] {
                Value::DateTime(s) => {
                    assert!(s.ends_with('Z'), "expected RFC3339 UTC, got {s}");
                    if !prev.is_empty() {
                        assert!(s > &prev, "expected monotonic series: {prev} -> {s}");
                    }
                    prev = s.clone();
                }
                other => panic!("expected DateTime, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_walk_start_clamping_and_range_fallback_and_decimal_scale() {
        let mut doc = DdlDocument::new("walk");
        let mut ent = Entity::new("Price");
        ent.fields.insert(
            "px".into(),
            Field::new("px", TypeExpr::Primitive(PrimitiveType::Decimal(10, 3))).with_decorators(
                vec![
                    Decorator::Walk {
                        start: 10.0,
                        drift: 50.0,
                        volatility: 0.0,
                        min: None,
                        max: None,
                    },
                    Decorator::Range {
                        lo: RangeValue::Int(0),
                        hi: RangeValue::Int(25),
                        lo_exclusive: false,
                        hi_exclusive: false,
                    },
                ],
            ),
        );
        ent.fields.insert(
            "cnt".into(),
            Field::new("cnt", TypeExpr::Primitive(PrimitiveType::Int(None))).with_decorators(vec![
                Decorator::Walk {
                    start: 2.5,
                    drift: -1.0,
                    volatility: 0.0,
                    min: Some(0.0),
                    max: Some(10.0),
                },
            ]),
        );
        doc.entities.insert("Price".into(), ent.clone());

        let ctx = make_ctx(&doc);
        let mut rows: Vec<IndexMap<String, Value>> = (0..3).map(|_| IndexMap::new()).collect();
        let ent_rng = SeededRng::new(9);
        assert!(apply_stateful_sequences(&ent, &mut rows, &ent_rng, &ctx).unwrap());

        assert_eq!(
            rows[0]["px"],
            Value::Decimal(Decimal::from_str("10.000").unwrap())
        );
        assert_eq!(
            rows[1]["px"],
            Value::Decimal(Decimal::from_str("25.000").unwrap())
        );
        // Half-away-from-zero: 2.5 -> 3, 1.5 -> 2, 0.5 -> 1
        assert_eq!(rows[0]["cnt"], Value::Int(3));
        assert_eq!(rows[1]["cnt"], Value::Int(2));
        assert_eq!(rows[2]["cnt"], Value::Int(1));
    }

    #[test]
    fn test_chain_default_start_and_absorbing_draws_consistently() {
        let mut doc = DdlDocument::new("chain");
        doc.enums.insert(
            "State".into(),
            EnumDef::simple("State", vec!["open", "done"]),
        );
        let mut ent = Entity::new("Ticket");
        ent.fields.insert(
            "status".into(),
            Field::new("status", TypeExpr::Enum(EnumRef::Named("State".into()))).with_decorators(
                vec![Decorator::Chain {
                    transitions: "open>done:1.0".into(),
                    start: None, // defaults to first enum variant "open"
                }],
            ),
        );
        doc.entities.insert("Ticket".into(), ent.clone());

        let ctx = make_ctx(&doc);
        let mut rows: Vec<IndexMap<String, Value>> = (0..4).map(|_| IndexMap::new()).collect();
        let ent_rng = SeededRng::new(1);
        assert!(apply_stateful_sequences(&ent, &mut rows, &ent_rng, &ctx).unwrap());

        assert_eq!(rows[0]["status"], Value::String("open".into()));
        assert_eq!(rows[1]["status"], Value::String("done".into()));
        assert_eq!(rows[2]["status"], Value::String("done".into()));
        assert_eq!(rows[3]["status"], Value::String("done".into()));

        // Verify absorbing state still consumes 1 uniform draw per row (i > 0)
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
        let mut crng = CountingRng(SeededRng::new(1), 0);
        let mut rows2: Vec<IndexMap<String, Value>> = (0..5).map(|_| IndexMap::new()).collect();
        let chain_target = StatefulFieldTarget {
            entity_name: "Ticket",
            fname: "status",
            field: &ent.fields["status"],
        };
        let chain_spec = ChainSpec {
            transitions: "open>done:1.0",
            start: Some("done"), // immediately absorbing
            enums: &doc.enums,
        };
        apply_chain(&chain_target, &chain_spec, &mut rows2, &mut crng).unwrap();
        assert_eq!(
            crng.1, 4,
            "must consume 1 draw for each row i > 0 even when absorbing"
        );
    }

    #[test]
    fn test_series_jitter_zero_and_walk_row0_zero_draws_and_render_and_decimal_overflow() {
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

        // @series with jitter=0 consumes 0 draws across all rows
        let series_field = Field::new("day", TypeExpr::Primitive(PrimitiveType::Date));
        let mut s_rows: Vec<IndexMap<String, Value>> = (0..5).map(|_| IndexMap::new()).collect();
        let mut s_rng = CountingRng(SeededRng::new(1), 0);
        let series_target = StatefulFieldTarget {
            entity_name: "M",
            fname: "day",
            field: &series_field,
        };
        let series_spec = SeriesSpec {
            start: "2026-01-01",
            interval: "1d",
            jitter: None,
        };
        apply_series(&series_target, &series_spec, &mut s_rows, &mut s_rng).unwrap();
        assert_eq!(s_rng.1, 0, "@series with jitter=0 must consume 0 draws");

        // @walk single row (row 0 only) consumes 0 draws
        let walk_field = Field::new("px", TypeExpr::Primitive(PrimitiveType::Decimal(38, 30)));
        let mut w_rows: Vec<IndexMap<String, Value>> = vec![IndexMap::new()];
        let mut w_rng = CountingRng(SeededRng::new(1), 0);
        let walk_target = StatefulFieldTarget {
            entity_name: "M",
            fname: "px",
            field: &walk_field,
        };
        let walk_spec = WalkSpec {
            start: 42.5,
            drift: 1.0,
            volatility: 2.0,
            min: None,
            max: None,
        };
        apply_walk(&walk_target, &walk_spec, &mut w_rows, &mut w_rng).unwrap();
        assert_eq!(w_rng.1, 0, "@walk row 0 must consume 0 draws");

        // Decimal overflow saturates by sign (Decimal::MAX / Decimal::MIN) and scale > 28 never panics
        let dec30 = TypeExpr::Primitive(PrimitiveType::Decimal(38, 30));
        assert_eq!(
            format_walk_value(&dec30, 1e35),
            Value::Decimal(Decimal::MAX)
        );
        assert_eq!(
            format_walk_value(&dec30, -1e35),
            Value::Decimal(Decimal::MIN)
        );
        assert_eq!(
            format_walk_value(&dec30, f64::INFINITY),
            Value::Decimal(Decimal::MAX)
        );
        assert_eq!(
            format_walk_value(&dec30, f64::NEG_INFINITY),
            Value::Decimal(Decimal::MIN)
        );

        // Stateful + @render(text) renders final values to Value::String
        let mut doc = DdlDocument::new("stateful_render");
        let mut ent = Entity::new("Log");
        ent.fields.insert(
            "ts".into(),
            Field::new("ts", TypeExpr::Primitive(PrimitiveType::DateTime)).with_decorators(vec![
                Decorator::Series {
                    start: "2026-01-01T00:00:00Z".into(),
                    interval: "1h".into(),
                    jitter: None,
                },
                Decorator::Render {
                    mode: "text".into(),
                },
            ]),
        );
        ent.fields.insert(
            "val".into(),
            Field::new("val", TypeExpr::Primitive(PrimitiveType::Int(None))).with_decorators(vec![
                Decorator::Walk {
                    start: 10.0,
                    drift: 5.0,
                    volatility: 0.0,
                    min: None,
                    max: None,
                },
                Decorator::Render {
                    mode: "text".into(),
                },
            ]),
        );
        doc.entities.insert("Log".into(), ent.clone());

        let ctx = make_ctx(&doc);
        let mut rows: Vec<IndexMap<String, Value>> = (0..2).map(|_| IndexMap::new()).collect();
        let ent_rng = SeededRng::new(9);
        assert!(apply_stateful_sequences(&ent, &mut rows, &ent_rng, &ctx).unwrap());
        assert_eq!(rows[0]["ts"], Value::String("2026-01-01T00:00:00Z".into()));
        assert_eq!(rows[1]["ts"], Value::String("2026-01-01T01:00:00Z".into()));
        assert_eq!(rows[0]["val"], Value::String("10".into()));
        assert_eq!(rows[1]["val"], Value::String("15".into()));
    }
}
