//! Stateful time-series sequences (`@series`, `@walk`, `@chain`).
//!
//! Computes each stateful column for all rows of an entity, in index order, from per-field
//! substreams off `ent_rng` (`"series:{f}"`, `"walk:{f}"`, `"chain:{f}"`). Columns are computed
//! before the row loop, so siblings and rules read the emitted value.
//!
//! Determinism guarantees:
//! - Entities without stateful fields derive **zero** substreams and make **zero** RNG draws.
//! - `@series` with `jitter == 0` makes **zero** draws.
//! - `@walk` row 0 is `start` with **zero** draws; each subsequent row consumes exactly
//!   1 standard normal draw.
//! - `@chain` row 0 is `start` with **zero** draws; each subsequent row ALWAYS consumes
//!   exactly 1 uniform `f64` draw, even when the current state is absorbing.

use std::collections::HashMap;

use chrono::{DateTime, Duration};
use indexmap::IndexMap;
use rand::Rng;
use rand_distr::StandardNormal;
use rust_decimal::{Decimal, RoundingStrategy};

use datjit_core::error::DatjitError;
use datjit_core::model::decorator::{BoundTarget, Decorator, RangeValue};
use datjit_core::model::entity::{Entity, Field};
use datjit_core::model::enum_def::EnumDef;
use datjit_core::stateful::{
    chain_enum_values, is_stateful, parse_chain_config, parse_series_config, parse_walk_config,
    ChainEdge,
};
use datjit_core::types::{PrimitiveType, TypeExpr};
use datjit_core::value::{decimal_to_f64, Value};

use crate::context::GenerationContext;
use crate::decorator_apply::apply_bounds;
use crate::field_gen::room_for;
use crate::interval::{declared_interval, Unit};
use crate::passes::{float_to_i64_saturating, format_datetime_rfc3339_utc, parse_temporal_utc};
use crate::primitive_gen::to_exact_scale;
use crate::rng::SeededRng;

/// Compute the `count` values of every `@series`, `@walk`, and `@chain` field on `entity`,
/// keyed by field name. Empty (with zero substreams and draws) when there are none.
pub fn stateful_columns(
    entity: &Entity,
    count: usize,
    ent_rng: &SeededRng,
    enums: &IndexMap<String, EnumDef>,
) -> Result<IndexMap<String, Vec<Value>>, DatjitError> {
    let mut columns = IndexMap::new();

    for (fname, field) in &entity.fields {
        if !is_stateful(field) {
            continue;
        }

        let target = StatefulFieldTarget {
            entity_name: &entity.name,
            fname,
            field,
        };
        for dec in &field.decorators {
            let column = match dec {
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
                    series_column(&target, &spec, count, &mut sub)?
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
                    walk_column(&target, &spec, count, &mut sub)?
                }
                Decorator::Chain { transitions, start } => {
                    let mut sub = ent_rng.substream(&format!("chain:{fname}"));
                    let spec = ChainSpec {
                        transitions,
                        start: start.as_deref(),
                        enums,
                    };
                    chain_column(&target, &spec, count, &mut sub)?
                }
                _ => continue,
            };
            columns.insert(fname.clone(), column);
            break;
        }
    }

    Ok(columns)
}

/// Warn about the rows in which a `@series` has left the `@range` of its field.
pub fn warn_series_range(
    entity: &Entity,
    columns: &IndexMap<String, Vec<Value>>,
    ctx: &GenerationContext<'_>,
) -> Result<(), DatjitError> {
    for (name, column) in columns {
        let Some(field) = entity.fields.get(name) else {
            continue;
        };
        let is_series = |d: &Decorator| matches!(d, Decorator::Series { .. });
        let range = field
            .decorators
            .iter()
            .find(|d| matches!(d, Decorator::Range { .. }));
        let Some(range) = range.filter(|_| field.decorators.iter().any(is_series)) else {
            continue;
        };
        let range = declared_interval(
            name,
            std::slice::from_ref(range),
            Unit::Second,
            ctx.clock.now(),
        )?;
        let is_outside = |value: &&Value| {
            let (Value::Date(text) | Value::DateTime(text)) = value else {
                return false;
            };
            parse_temporal_utc(text).is_some_and(|(at, _)| {
                let second = i128::from(at.timestamp());
                range.clamp(second) != second
            })
        };
        let outside = column.iter().filter(is_outside).count();
        if outside > 0 {
            ctx.warnings.warn(&format!(
                "@series on {}.{name} leaves the @range in {outside} of {} rows",
                entity.name,
                column.len()
            ));
        }
    }
    Ok(())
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

fn series_column(
    target: &StatefulFieldTarget<'_>,
    spec: &SeriesSpec<'_>,
    count: usize,
    sub: &mut impl Rng,
) -> Result<Vec<Value>, DatjitError> {
    let cfg = parse_series_config(spec.start, spec.interval, spec.jitter)
        .map_err(|msg| DatjitError::validation_field(target.entity_name, target.fname, msg))?;
    let date_only = matches!(
        target.field.type_expr,
        TypeExpr::Primitive(PrimitiveType::Date)
    );

    let mut column = room_for_column(target, count)?;
    for i in 0..count {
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
        column.push(val);
    }

    Ok(column)
}

fn walk_column(
    target: &StatefulFieldTarget<'_>,
    spec: &WalkSpec,
    count: usize,
    sub: &mut impl Rng,
) -> Result<Vec<Value>, DatjitError> {
    let cfg = parse_walk_config(spec.start, spec.drift, spec.volatility, spec.min, spec.max)
        .map_err(|msg| DatjitError::validation_field(target.entity_name, target.fname, msg))?;
    let (lo, hi) = cfg
        .limits(&target.field.decorators)
        .map_err(|msg| DatjitError::validation_field(target.entity_name, target.fname, msg))?;

    let steps = walk_steps(target.field, lo, hi);
    let mut x = cfg.start;
    let mut column = room_for_column(target, count)?;
    for i in 0..count {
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
        let value = format_walk_value(&target.field.type_expr, x, lo, hi);
        column.push(match &steps {
            // The bounds are numbers, so the time does not matter.
            Some(steps) => apply_bounds(value, steps, None, DateTime::UNIX_EPOCH)?,
            None => value,
        });
    }

    Ok(column)
}

/// A field with the limits of the walk and the `@multiple_of` of `field`, if it has one.
fn walk_steps(field: &Field, lo: Option<f64>, hi: Option<f64>) -> Option<Field> {
    let is_step = |d: &&Decorator| matches!(d, Decorator::MultipleOf(_));
    let step = field.decorators.iter().find(is_step)?.clone();
    let limit = |limit: f64| BoundTarget::Literal(RangeValue::Float(limit));
    let min = lo.map(|lo| Decorator::Min {
        value: limit(lo),
        exclusive: false,
    });
    let max = hi.map(|hi| Decorator::Max {
        value: limit(hi),
        exclusive: false,
    });
    let decorators = min.into_iter().chain(max).chain([step]).collect();
    Some(Field::new(&field.name, field.type_expr.clone()).with_decorators(decorators))
}

/// Round `x` to the declared type, inwards where rounding to nearest would leave `[lo, hi]`.
fn format_walk_value(ty: &TypeExpr, x: f64, lo: Option<f64>, hi: Option<f64>) -> Value {
    let above = |rounded: f64| hi.is_some_and(|hi| x <= hi && rounded > hi);
    let below = |rounded: f64| lo.is_some_and(|lo| x >= lo && rounded < lo);
    match ty {
        TypeExpr::Primitive(PrimitiveType::Int(_)) => {
            // Rust f64::round is half-away-from-zero
            Value::Int(float_to_i64_saturating(match x.round() {
                r if above(r) => x.floor(),
                r if below(r) => x.ceil(),
                r => r,
            }))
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
            let nearest = d.round_dp_with_strategy(dp, RoundingStrategy::MidpointAwayFromZero);
            let rounded = match decimal_to_f64(nearest) {
                r if above(r) => d.round_dp_with_strategy(dp, RoundingStrategy::ToNegativeInfinity),
                r if below(r) => d.round_dp_with_strategy(dp, RoundingStrategy::ToPositiveInfinity),
                _ => nearest,
            };
            Value::Decimal(to_exact_scale(rounded, dp))
        }
        _ => {
            let rounded = match (x * 100.0).round() / 100.0 {
                r if above(r) => (x * 100.0).floor() / 100.0,
                r if below(r) => (x * 100.0).ceil() / 100.0,
                r => r,
            };
            Value::Float(if rounded == 0.0 { 0.0 } else { rounded })
        }
    }
}

fn room_for_column(
    target: &StatefulFieldTarget<'_>,
    count: usize,
) -> Result<Vec<Value>, DatjitError> {
    room_for(count).map_err(|e| DatjitError::validation_field(target.entity_name, target.fname, e))
}

fn chain_column(
    target: &StatefulFieldTarget<'_>,
    spec: &ChainSpec<'_>,
    count: usize,
    sub: &mut impl Rng,
) -> Result<Vec<Value>, DatjitError> {
    let cfg = parse_chain_config(spec.transitions, spec.start)
        .map_err(|msg| DatjitError::validation_field(target.entity_name, target.fname, msg))?;

    // Per state, its edges with the sums of their probabilities up to and including each.
    let edges: HashMap<&str, (&[ChainEdge], Vec<f64>)> = cfg
        .transitions
        .iter()
        .map(|(state, edges)| {
            let mut sum = 0.0;
            let sums = edges.iter().map(|edge| {
                sum += edge.prob;
                sum
            });
            (state.as_str(), (edges.as_slice(), sums.collect()))
        })
        .collect();

    let mut state = match cfg.start.clone() {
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

    let mut column = room_for_column(target, count)?;
    for i in 0..count {
        if i > 0 {
            // ALWAYS draw 1 uniform f64 even when the current state is absorbing.
            let u: f64 = sub.gen::<f64>();
            if let Some((edges, sums)) = edges.get(state.as_str()) {
                let taken = sums.partition_point(|&sum| sum <= u);
                if let Some(edge) = edges.get(taken).or(edges.last()) {
                    state = edge.to.clone();
                }
            }
        }
        column.push(Value::String(state.clone()));
    }

    Ok(column)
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

    use crate::context::GenerationContext;
    use crate::passes::render::apply_render_text_value;

    use super::*;

    fn apply_stateful_sequences(
        entity: &Entity,
        rows: &mut [IndexMap<String, Value>],
        ent_rng: &SeededRng,
        ctx: &GenerationContext<'_>,
    ) -> Result<bool, DatjitError> {
        let columns = stateful_columns(entity, rows.len(), ent_rng, &ctx.doc.enums)?;
        let touched = !columns.is_empty();
        for (fname, column) in columns {
            for (row, val) in rows.iter_mut().zip(column) {
                row.insert(
                    fname.clone(),
                    apply_render_text_value(val, &entity.fields[&fname]),
                );
            }
        }
        Ok(touched)
    }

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
        chain_column(&chain_target, &chain_spec, 5, &mut crng).unwrap();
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
        series_column(&series_target, &series_spec, 5, &mut s_rng).unwrap();
        assert_eq!(s_rng.1, 0, "@series with jitter=0 must consume 0 draws");

        // @walk single row (row 0 only) consumes 0 draws
        let walk_field = Field::new("px", TypeExpr::Primitive(PrimitiveType::Decimal(38, 30)));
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
        walk_column(&walk_target, &walk_spec, 1, &mut w_rng).unwrap();
        assert_eq!(w_rng.1, 0, "@walk row 0 must consume 0 draws");

        // Decimal overflow saturates by sign (Decimal::MAX / Decimal::MIN) and scale > 28 never panics
        let dec30 = TypeExpr::Primitive(PrimitiveType::Decimal(38, 30));
        assert_eq!(
            format_walk_value(&dec30, 1e35, None, None),
            Value::Decimal(Decimal::MAX)
        );
        assert_eq!(
            format_walk_value(&dec30, -1e35, None, None),
            Value::Decimal(Decimal::MIN)
        );
        assert_eq!(
            format_walk_value(&dec30, f64::INFINITY, None, None),
            Value::Decimal(Decimal::MAX)
        );
        assert_eq!(
            format_walk_value(&dec30, f64::NEG_INFINITY, None, None),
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

    #[test]
    fn test_walk_rounds_inwards_at_its_bounds() {
        let int = TypeExpr::Primitive(PrimitiveType::Int(None));
        let float = TypeExpr::Primitive(PrimitiveType::Float(None));
        let dec = TypeExpr::Primitive(PrimitiveType::Decimal(10, 1));
        let (lo, hi) = (Some(-10.55), Some(10.55));

        assert_eq!(format_walk_value(&int, 10.55, lo, hi), Value::Int(10));
        assert_eq!(format_walk_value(&int, -10.55, lo, hi), Value::Int(-10));
        assert_eq!(format_walk_value(&int, 9.5, lo, hi), Value::Int(10));
        assert_eq!(
            format_walk_value(&dec, 10.55, lo, hi),
            Value::Decimal(Decimal::new(105, 1))
        );
        assert_eq!(
            format_walk_value(&dec, -10.55, lo, hi),
            Value::Decimal(Decimal::new(-105, 1))
        );
        assert_eq!(
            format_walk_value(&float, 0.999, None, Some(0.999)),
            Value::Float(0.99)
        );
    }
}
