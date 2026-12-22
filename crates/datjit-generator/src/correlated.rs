//! `@correlated(source, r=...)`: a Gaussian copula between two fields of a row.
//!
//! The position of the source value in the distribution of its field becomes a normal
//! score, is mixed with independent noise, and picks the value at the resulting position
//! of the target's own distribution. The target therefore keeps the distribution it has
//! without the decorator. Distributions are read off samples of the field's generator, so
//! every bound, `@dist` and `@multiple_of` is respected without a formula for each.

use std::collections::HashMap;
use std::f64::consts::SQRT_2;

use indexmap::IndexMap;
use rand::Rng;
use rand_distr::StandardNormal;
use rust_decimal::Decimal;

use datjit_core::error::DatjitError;
use datjit_core::model::decorator::{BoundTarget, Decorator};
use datjit_core::model::entity::{Entity, Field};
use datjit_core::model::DdlDocument;
use datjit_core::references::check_correlated;
use datjit_core::types::{EnumRef, PrimitiveType, TypeExpr};
use datjit_core::value::Value;

use crate::context::GenerationContext;
use crate::expr_eval::parse_datetime_utc;
use crate::field_gen::{finish, generate_unprofiled, substitute_boundary};
use crate::interval::{day_to_value, second_to_datetime, semantic_number, DATETIME_FORMAT};
use crate::rng::SeededRng;

/// Samples that stand for the distribution of a field.
const SAMPLES: usize = 2048;

/// Points per axis and halvings used to find the copula parameter.
const GRID: usize = 64;
const HALVINGS: usize = 20;

/// Work steps of finding it.
const FIT_STEPS: usize = GRID * GRID * HALVINGS / 8;

/// Difference between the wanted and the reachable correlation that is worth a warning.
const TOLERANCE: f64 = 0.05;

/// How the values of a field map to numbers.
#[derive(Debug, Clone, PartialEq)]
enum Kind {
    Number,
    Day,
    Second,
    /// Position among the enum's values, in declared order.
    Rank(Ranks),
}

#[derive(Debug, Clone, PartialEq)]
struct Ranks {
    values: Vec<String>,
    /// The first position of every value.
    positions: HashMap<String, usize>,
}

impl Ranks {
    fn new(values: Vec<String>) -> Self {
        let mut positions = HashMap::new();
        for (idx, value) in values.iter().enumerate() {
            positions.entry(value.clone()).or_insert(idx);
        }
        Self { values, positions }
    }
}

impl Kind {
    fn of(field: &Field, doc: &DdlDocument) -> Option<Self> {
        let is_text = |d: &Decorator| {
            matches!(
                d,
                Decorator::Pattern(_) | Decorator::Llm { .. } | Decorator::LlmValues { .. }
            )
        };
        if field.decorators.iter().any(is_text) {
            return None;
        }
        match field.type_expr.unwrap_nullable() {
            TypeExpr::Primitive(
                PrimitiveType::Int(_) | PrimitiveType::Float(_) | PrimitiveType::Decimal(..),
            ) => Some(Self::Number),
            TypeExpr::Primitive(PrimitiveType::Date) => Some(Self::Day),
            TypeExpr::Primitive(PrimitiveType::DateTime) => Some(Self::Second),
            TypeExpr::Semantic(st) if st.full_name() == "person.dob" => Some(Self::Day),
            TypeExpr::Semantic(st) => semantic_number(st).map(|_| Self::Number),
            TypeExpr::Enum(EnumRef::Inline(values)) => Some(Self::Rank(Ranks::new(values.clone()))),
            TypeExpr::Enum(EnumRef::Named(name)) | TypeExpr::Named(name) => {
                let def = doc.enums.get(name)?;
                let values = def.variants.iter().map(|v| v.value.clone());
                Some(Self::Rank(Ranks::new(values.collect())))
            }
            _ => None,
        }
    }

    fn number(&self, value: &Value) -> Option<f64> {
        const SECONDS_PER_DAY: f64 = 86_400.0;
        // `day_to_value` counts from 0001-01-01.
        const EPOCH_DAY: f64 = 719_163.0;
        let value = value.unwrap_ref();
        let second = || Some(parse_datetime_utc(value.as_str()?)?.timestamp() as f64);
        match self {
            Self::Number => value.as_f64().filter(|n| n.is_finite()),
            Self::Day => second().map(|s| (s / SECONDS_PER_DAY).floor() + EPOCH_DAY),
            Self::Second => second(),
            Self::Rank(ranks) => {
                let idx = ranks.positions.get(value.as_str()?);
                idx.map(|&idx| idx as f64)
            }
        }
    }

    /// The value of `field` for `n`. `finish` then applies its decorators and type.
    fn value(&self, n: f64, decimals: Option<i32>, field: &Field) -> Option<Value> {
        match self {
            Self::Day => day_to_value(n.round() as i128),
            Self::Second => second_to_datetime(n.round() as i128)
                .map(|dt| Value::DateTime(dt.format(DATETIME_FORMAT).to_string())),
            Self::Rank(ranks) => ranks.values.get(n as usize).cloned().map(Value::String),
            Self::Number => match field.type_expr.unwrap_nullable() {
                TypeExpr::Primitive(PrimitiveType::Int(_)) => Some(Value::Int(n.round() as i64)),
                TypeExpr::Primitive(PrimitiveType::Decimal(..)) => {
                    Decimal::from_f64_retain(n).map(Value::Decimal)
                }
                _ => Some(Value::Float(
                    decimals.map_or(n, |places| round_to(n, places)),
                )),
            },
        }
    }
}

fn round_to(n: f64, places: i32) -> f64 {
    let factor = 10f64.powi(places);
    (n * factor).round() / factor
}

/// Everything needed to draw the values of one `@correlated` field.
#[derive(Debug, Clone)]
pub(crate) struct Correlation {
    source_name: String,
    source_kind: Kind,
    /// Sorted values of the source; grows with the rows while `observed`.
    source: Vec<f64>,
    observed: bool,
    target_kind: Kind,
    /// Sorted values of the target.
    target: Vec<f64>,
    /// Only values from `target` may be emitted, none in between.
    discrete: bool,
    /// Decimal places shared by all float values of the target.
    decimals: Option<i32>,
    /// Correlation of the underlying normal scores.
    rho: f64,
}

/// Prepare every `@correlated` field of `entity` in `ctx.correlations`.
///
/// `stateful` holds the columns of `@series`, `@walk` and `@chain` fields. Reports fields
/// that cannot be correlated as errors, and correlations that the two distributions do not
/// allow as warnings.
pub(crate) fn prepare_correlations(
    entity: &Entity,
    stateful: &IndexMap<String, Vec<Value>>,
    volume: usize,
    ctx: &mut GenerationContext<'_>,
) -> Result<(), DatjitError> {
    ctx.correlations.clear();
    let mut sampled: HashMap<&str, Vec<f64>> = HashMap::new();
    for field in entity.fields.values() {
        let declared = field.decorators.iter().find_map(|d| match d {
            Decorator::Correlated(source, r) => Some((source, *r)),
            _ => None,
        });
        let Some((source_name, r)) = declared else {
            continue;
        };
        let error =
            |message: String| DatjitError::validation_field(&entity.name, &field.name, message);
        check_correlated(ctx.doc, &entity.fields, field).map_err(error)?;
        let kind_of = |f: &Field| {
            Kind::of(f, ctx.doc)
                .ok_or_else(|| error(format!("@correlated: {} has no order", f.name)))
        };
        let source = &entity.fields[source_name];
        let target_kind = kind_of(field)?;
        let source_kind = kind_of(source)?;

        let observed = is_set_from_siblings(source);
        let source_values = if let Some(column) = stateful.get(source_name) {
            sorted(column.iter().filter_map(|v| source_kind.number(v)))
        } else if observed {
            Vec::new()
        } else if let Some(values) = auto_values(source, volume) {
            values
        } else {
            // Many fields may have the same source.
            if !sampled.contains_key(source_name.as_str()) {
                let values = sample_field(source, &source_kind, entity, ctx)?;
                sampled.insert(source_name, values);
            }
            sampled[source_name.as_str()].clone()
        };
        let target = sample_field(field, &target_kind, entity, ctx)?;
        if target.is_empty() {
            continue;
        }
        let discrete = matches!(target_kind, Kind::Rank(_))
            || field
                .decorators
                .iter()
                .any(|d| matches!(d, Decorator::Values(_)));
        let decimals = [0, 2, 6]
            .into_iter()
            .find(|&places| target.iter().all(|&n| round_to(n, places) == n));

        ctx.work.spend(FIT_STEPS)?;
        let (rho, reached) = copula_parameter(&source_values, &target, discrete, r);
        if volume > 1 && (reached - r).abs() > TOLERANCE {
            ctx.warnings.warn(&format!(
                "{}.{}: @correlated asks for r={r}, but the distributions of the two fields \
                 allow only {reached:.2}",
                entity.name, field.name
            ));
        }
        ctx.correlations.insert(
            field.name.clone(),
            Correlation {
                source_name: source_name.clone(),
                source_kind,
                source: source_values,
                observed,
                target_kind,
                target,
                discrete,
                decimals,
                rho,
            },
        );
    }
    Ok(())
}

fn sets_value_from_siblings(decorator: &Decorator) -> bool {
    matches!(
        decorator,
        Decorator::Derived(_)
            | Decorator::Compute(_)
            | Decorator::DefaultChain { .. }
            | Decorator::Lookup { .. }
            | Decorator::Map { .. }
            | Decorator::From(_)
            | Decorator::After { .. }
            | Decorator::Before { .. }
            | Decorator::Within(..)
    )
}

/// Whether the field's own generator says little about its final values.
fn is_set_from_siblings(field: &Field) -> bool {
    field.decorators.iter().any(|d| {
        sets_value_from_siblings(d)
            || matches!(
                d,
                Decorator::Min {
                    value: BoundTarget::Field(_),
                    ..
                } | Decorator::Max {
                    value: BoundTarget::Field(_),
                    ..
                }
            )
    })
}

/// The values an `@auto` field takes over the whole entity, or `None` if it is generated
/// like any other field.
fn auto_values(field: &Field, volume: usize) -> Option<Vec<f64>> {
    if !field.is_auto() {
        return None;
    }
    match field.type_expr.unwrap_nullable() {
        TypeExpr::Primitive(PrimitiveType::Int(_)) if field.name != "version" => {
            let step = volume.div_ceil(SAMPLES).max(1);
            Some((1..=volume).step_by(step).map(|n| n as f64).collect())
        }
        // The version number and the current time are the same in every row.
        TypeExpr::Primitive(
            PrimitiveType::Int(_) | PrimitiveType::Date | PrimitiveType::DateTime,
        ) => Some(vec![0.0]),
        _ => None,
    }
}

/// Sorted values from the field's own generator, on a stream that no row uses.
fn sample_field(
    field: &Field,
    kind: &Kind,
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
) -> Result<Vec<f64>, DatjitError> {
    let mut plain = field.clone();
    plain.type_expr = field.type_expr.unwrap_nullable().clone();
    plain.decorators.retain(|d| {
        !matches!(
            d,
            Decorator::NullRate(_) | Decorator::Optional | Decorator::Default(_)
        )
    });
    let plain = ctx.tables.keep(plain);
    ctx.work.spend(SAMPLES)?;
    let mut rng =
        SeededRng::new(0).substream(&format!("distribution:{}.{}", entity.name, field.name));
    let mut values = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        values.extend(kind.number(&generate_unprofiled(&plain, entity, ctx, &mut rng)?));
    }
    Ok(sorted(values.into_iter()))
}

fn sorted(values: impl Iterator<Item = f64>) -> Vec<f64> {
    let mut values: Vec<f64> = values.collect();
    values.sort_by(f64::total_cmp);
    values
}

/// Replace the value of a `@correlated` field in `row` by one that follows its source.
///
/// A null stays null, and a null source leaves the independently drawn value in place.
pub(crate) fn apply_correlation(
    entity: &Entity,
    field: &Field,
    row: &mut IndexMap<String, Value>,
    ctx: &mut GenerationContext<'_>,
    row_rng: &SeededRng,
) -> Result<(), DatjitError> {
    let Some(correlation) = ctx.correlations.get_mut(&field.name) else {
        return Ok(());
    };
    if row.get(&field.name).is_none_or(Value::is_null) {
        return Ok(());
    }
    let Some(source) = row
        .get(&correlation.source_name)
        .and_then(|v| correlation.source_kind.number(v))
    else {
        return Ok(());
    };

    let mut rng = row_rng.substream(&format!("correlated:{}", field.name));
    let position = correlation.source_position(source, rng.gen());
    let noise: f64 = rng.sample(StandardNormal);
    let rho = correlation.rho;
    let score = rho * normal_quantile(position) + (1.0 - rho * rho).sqrt() * noise;
    let n = quantile(&correlation.target, normal_cdf(score), correlation.discrete);
    let Some(value) = correlation
        .target_kind
        .value(n, correlation.decimals, field)
    else {
        return Ok(());
    };
    let value = finish(value, field, entity, ctx, &mut rng)?;
    let value = substitute_boundary(value, field, entity, ctx, &mut rng);
    row.insert(field.name.clone(), value);
    Ok(())
}

impl Correlation {
    /// Position of `x` among the values of the source, in `[0, 1)`. `tie` in `[0, 1)`
    /// spreads equal values over the share of the distribution they take up.
    fn source_position(&mut self, x: f64, tie: f64) -> f64 {
        let lower = self.source.partition_point(|&v| v < x);
        if self.observed && self.source.len() < SAMPLES {
            self.source.insert(lower, x);
        }
        let upper = self.source.partition_point(|&v| v <= x);
        let total = self.source.len() as f64;
        if lower == upper {
            (lower as f64 + tie) / (total + 1.0)
        } else {
            (lower as f64 + tie * (upper - lower) as f64) / total
        }
    }
}

/// Value at position `p` of `sorted`, interpolated unless `discrete`.
fn quantile(sorted: &[f64], p: f64, discrete: bool) -> f64 {
    let last = sorted.len() - 1;
    let at = p * sorted.len() as f64;
    if discrete {
        return sorted[(at as usize).min(last)];
    }
    let at = (at - 0.5).clamp(0.0, last as f64);
    let below = at as usize;
    let above = (below + 1).min(last);
    sorted[below] + (sorted[above] - sorted[below]) * (at - below as f64)
}

/// The correlation of the normal scores that gives the values themselves a Pearson
/// correlation of `r`, and the one it does give.
///
/// Skewed distributions weaken the correlation of the scores; how much is integrated
/// numerically. An empty `source` (not known before the rows are) counts as normal.
fn copula_parameter(source: &[f64], target: &[f64], discrete: bool, r: f64) -> (f64, f64) {
    let scores: Vec<f64> = (0..GRID)
        .map(|i| normal_quantile((i as f64 + 0.5) / GRID as f64))
        .collect();
    let from: Vec<f64> = scores
        .iter()
        .map(|&z| match source {
            [] => z,
            _ => quantile(source, normal_cdf(z), false),
        })
        .collect();
    let reached = |rho: f64| {
        let noise = (1.0 - rho * rho).sqrt();
        let pairs = scores.iter().zip(&from).flat_map(|(&z, &x)| {
            scores.iter().map(move |&e| {
                let p = normal_cdf(rho * z + noise * e);
                (x, quantile(target, p, discrete))
            })
        });
        pearson(pairs)
    };
    let end = r.signum();
    let allowed = strongest(source, target, discrete, end);
    let Some(limit) = reached(end) else {
        // One of the fields is constant, or nearly so that the grid misses its rare values.
        return match allowed {
            Some(allowed) if r != 0.0 => ((r / allowed).abs().min(1.0) * end, within(allowed, r)),
            _ => (r, 0.0),
        };
    };
    let allowed = within(allowed.unwrap_or(limit), r);
    if r != 0.0 && limit * end <= r.abs() {
        return (end, allowed);
    }
    let (mut lo, mut hi) = (0.0, 1.0);
    for _ in 0..HALVINGS {
        let mid = (lo + hi) / 2.0;
        if reached(mid * end).unwrap_or(0.0) * end < r.abs() {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    (hi * end, if r == 0.0 { r } else { allowed })
}

/// `allowed`, but no stronger than `r`.
fn within(allowed: f64, r: f64) -> f64 {
    allowed.abs().min(r.abs()).copysign(r)
}

/// The correlation of both fields when their samples are paired in order, or in opposite order
/// if `end` is negative. No other pairing gives a stronger one.
fn strongest(source: &[f64], target: &[f64], discrete: bool, end: f64) -> Option<f64> {
    let pairs = (0..SAMPLES).map(|i| {
        let p = (i as f64 + 0.5) / SAMPLES as f64;
        let x = match source {
            [] => normal_quantile(p),
            _ => quantile(source, p, false),
        };
        (
            x,
            quantile(target, if end < 0.0 { 1.0 - p } else { p }, discrete),
        )
    });
    pearson(pairs)
}

/// Pearson correlation, or `None` when either side is constant.
fn pearson(pairs: impl Iterator<Item = (f64, f64)> + Clone) -> Option<f64> {
    let n = pairs.clone().count() as f64;
    let (sx, sy) = pairs
        .clone()
        .fold((0.0, 0.0), |(a, b), (x, y)| (a + x, b + y));
    let (mx, my) = (sx / n, sy / n);
    let (mut xx, mut yy, mut xy) = (0.0, 0.0, 0.0);
    for (x, y) in pairs {
        xx += (x - mx) * (x - mx);
        yy += (y - my) * (y - my);
        xy += (x - mx) * (y - my);
    }
    let r = xy / (xx * yy).sqrt();
    r.is_finite().then_some(r)
}

/// Standard normal distribution function (Abramowitz and Stegun 7.1.26, error < 1.5e-7).
fn normal_cdf(z: f64) -> f64 {
    let x = z.abs() / SQRT_2;
    let t = 1.0 / (1.0 + 0.327_591_1 * x);
    let poly = t
        * (0.254_829_592
            + t * (-0.284_496_736
                + t * (1.421_413_741 + t * (-1.453_152_027 + t * 1.061_405_429))));
    let upper_tail = 0.5 * poly * (-x * x).exp();
    if z < 0.0 {
        upper_tail
    } else {
        1.0 - upper_tail
    }
}

/// Inverse of [`normal_cdf`] by bisection; positions at the very ends give about ±8.
fn normal_quantile(p: f64) -> f64 {
    let (mut lo, mut hi) = (-8.0, 8.0);
    for _ in 0..50 {
        let mid = (lo + hi) / 2.0;
        if normal_cdf(mid) < p {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    (lo + hi) / 2.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_functions_are_inverse() {
        assert!((normal_cdf(1.959_964) - 0.975).abs() < 1e-6);
        for p in [0.001, 0.2, 0.5, 0.9, 0.9999] {
            assert!((normal_cdf(normal_quantile(p)) - p).abs() < 1e-6, "{p}");
        }
    }

    #[test]
    fn copula_parameter_makes_up_for_the_shape() {
        let uniform: Vec<f64> = (0..1000).map(f64::from).collect();
        let skewed: Vec<f64> = uniform.iter().map(|x| (x / 150.0).exp()).collect();
        let (rho, reached) = copula_parameter(&uniform, &uniform, false, -0.8);
        assert!((-0.83..-0.80).contains(&rho), "{rho}");
        assert_eq!(reached, -0.8);
        let (rho, _) = copula_parameter(&uniform, &skewed, false, 0.5);
        assert!(rho > 0.6, "{rho}");
        let (rho, reached) = copula_parameter(&uniform, &skewed, false, 0.95);
        assert_eq!(rho, 1.0);
        assert!(reached < 0.9, "{reached}");
        assert_eq!(copula_parameter(&uniform, &[1.0], false, 0.5), (0.5, 0.0));
    }
}
