//! `@min`, `@max`, `@emin` and `@emax` of a finished row, and temporal offset decorators
//! (`@after`, `@before`, `@within`).
//!
//! - Bounds may name a sibling. They apply with the code that shapes a drawn value
//!   (`apply_bounds`), so they hold together with `@range` and `@multiple_of`. They are
//!   deterministic, idempotent, and consume zero RNG draws.
//! - A single `@after`/`@before` resolves a sibling field or `refField.targetField`
//!   path via the lookup index, adds/subtracts `U(lo, hi)` days using checked duration
//!   arithmetic, preserves `Date` vs `DateTime` variants, and only draws from
//!   `row_rng.substream("after:{field}" | "before:{field}")` when `hi > lo`.
//! - `@within`, any combination of the three, and any of them on a field with bounds, samples the intersection of their windows
//!   from `row_rng.substream("window:{field}")`.
//! - Null values stay null.

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};
use indexmap::IndexMap;
use rand::Rng;

use datjit_core::error::DatjitError;
use datjit_core::model::decorator::{Decorator, FieldPath};
use datjit_core::model::entity::{Entity, Field};
use datjit_core::model::DdlDocument;
use datjit_core::stateful::{is_stateful, parse_within_duration};
use datjit_core::types::{CompoundType, PrimitiveType, TypeExpr};
use datjit_core::value::Value;

use crate::context::GenerationContext;
use crate::decorator_apply::{apply_bounds, coerce_to_type};
use crate::expr_eval::resolve_field_path;
use crate::interval::{declared_interval, empty_interval, second_to_datetime, Bounds, Unit};
use crate::passes::evaluate::is_set_from_siblings;
use crate::passes::{format_datetime_rfc3339_utc, parse_temporal_utc};
use crate::rng::SeededRng;

/// Day span of `@after`/`@before` without an explicit `lo..hi`.
const DEFAULT_OFFSET_DAYS: (i64, i64) = (0, 30);

/// Move the value of `field` in `row` into its bounds and onto a multiple of `@multiple_of`,
/// if it has a `@min`, `@emin`, `@max` or `@emax`, literal or naming a sibling, or if its value
/// is computed.
///
/// Returns `false` when no value satisfies them together with `@range` and the declared type.
/// The row then keeps the value it has. Deterministic and idempotent; consumes zero RNG draws.
pub fn apply_numeric_bound(
    field: &Field,
    row: &mut IndexMap<String, Value>,
    doc: &DdlDocument,
    now: DateTime<Utc>,
) -> bool {
    let is_set = is_set_from_siblings(field);
    let has_bounds = field.decorators.iter().any(|d| match d {
        Decorator::Min { .. } | Decorator::Max { .. } => true,
        // Drawn values satisfy these already.
        Decorator::Range { .. } | Decorator::MultipleOf(_) => is_set,
        _ => false,
    });
    if !has_bounds {
        return true;
    }
    let Some(drawn) = row.get(&field.name).filter(|v| !v.is_null()) else {
        return true;
    };
    let shaped = apply_bounds(drawn.clone(), field, Some(row), now)
        .and_then(|value| coerce_to_type(value, &field.type_expr, doc));
    match shaped {
        Ok(value) => {
            row.insert(field.name.clone(), value);
            true
        }
        Err(_) => false,
    }
}

/// Earliest and latest instant, as far as they are limited.
type Window = (Option<DateTime<Utc>>, Option<DateTime<Utc>>);

/// The instants that the `@range`, `@min` and `@max` of `field` allow. `None` for a side without a
/// bound, an error when they contradict each other.
fn declared_window(
    field: &Field,
    row: &IndexMap<String, Value>,
    whole_days: bool,
    now: DateTime<Utc>,
) -> Result<Window, DatjitError> {
    let bounds = Bounds {
        decorators: &field.decorators,
        row: Some(row),
    };
    let unit = if whole_days { Unit::Day } else { Unit::Second };
    let interval = declared_interval(&field.name, bounds, unit, now)?;
    if interval.is_empty() {
        return Err(empty_interval(&field.name));
    }
    let instant = |step: i128| {
        if whole_days {
            let day = NaiveDate::from_num_days_from_ce_opt(i32::try_from(step).ok()?)?;
            Some(day.and_time(NaiveTime::MIN).and_utc())
        } else {
            second_to_datetime(step)
        }
    };
    Ok((interval.lo.and_then(instant), interval.hi.and_then(instant)))
}

/// Outcome of [`apply_date_window`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateWindow {
    /// The value satisfies every constraint that could be resolved.
    Satisfied,
    /// `@after`/`@before`/`@within` and the bounds of the field leave no common instant. The
    /// value satisfies the former, if they agree with each other.
    Empty,
}

/// One resolved `@after`/`@before`/`@within` constraint on a date.
struct DateConstraint {
    lo: Option<DateTime<Utc>>,
    hi: Option<DateTime<Utc>>,
    /// `lo`/`hi` comes from the default `0..30` day span rather than from the schema.
    default_lo: bool,
    default_hi: bool,
}

/// Move the temporal value of `field` into the window(s) declared by `@after(src[, lo..hi])`,
/// `@before(src[, lo..hi])` and `@within(duration, src)`.
///
/// - Null values, `@derived`/`@compute`/`@default_chain` and stateful fields are left alone.
/// - Consumes **zero** RNG draws when none of the decorators is present or when `hi <= lo`.
/// - Constraints whose source is null or unresolved do not apply.
/// - The window is cut to the `@range`, `@min` and `@max` of the field, unless nothing is left.
pub fn apply_date_window(
    entity: &Entity,
    field: &Field,
    row: &mut IndexMap<String, Value>,
    ctx: &mut GenerationContext<'_>,
    row_rng: &SeededRng,
) -> Result<DateWindow, DatjitError> {
    let decorators: Vec<&Decorator> = field
        .decorators
        .iter()
        .filter(|d| {
            matches!(
                d,
                Decorator::After { .. } | Decorator::Before { .. } | Decorator::Within(..)
            )
        })
        .collect();
    if decorators.is_empty()
        || field.is_derived()
        || field.is_computed()
        || field.is_default_chain()
        || is_stateful(field)
        || row
            .get(&field.name)
            .is_none_or(|v| v.unwrap_ref().is_null())
    {
        return Ok(DateWindow::Satisfied);
    }

    // A null source or a value that is not temporal leaves nothing to intersect with.
    let whole_days = emits_date(field, row.get(&field.name), true);
    let declared = declared_window(field, row, whole_days, ctx.clock.now());
    let is_bounded = !matches!(declared, Ok((None, None)));

    if let (
        [Decorator::After { target, day_range } | Decorator::Before { target, day_range }],
        false,
    ) = (decorators.as_slice(), is_bounded)
    {
        let spec = DateOffsetSpec {
            entity,
            field,
            fname: &field.name,
            target,
            day_range: *day_range,
            is_after: matches!(decorators[0], Decorator::After { .. }),
        };
        if let Some(val) = compute_date_offset(&spec, row, ctx, row_rng) {
            row.insert(field.name.clone(), val);
        }
        return Ok(DateWindow::Satisfied);
    }

    let mut constraints = Vec::with_capacity(decorators.len());
    let mut source_format = None;
    for dec in decorators {
        let target = match dec {
            Decorator::After { target, .. }
            | Decorator::Before { target, .. }
            | Decorator::Within(_, target) => target,
            _ => continue,
        };
        // Parsed first so that a malformed duration is reported whatever the row holds.
        let within = match dec {
            Decorator::Within(duration, _) => {
                Some(parse_within_duration(&duration.value).map_err(|e| {
                    DatjitError::validation_field(
                        &entity.name,
                        &field.name,
                        format!("@within: {e}"),
                    )
                })?)
            }
            _ => None,
        };
        let Some((base, date_only, had_tz)) = resolve_date_source(entity, row, ctx, target) else {
            continue;
        };
        source_format.get_or_insert((date_only, had_tz));
        constraints.push(match (dec, within) {
            (_, Some(span)) => DateConstraint {
                lo: base.checked_sub_signed(span),
                hi: base.checked_add_signed(span),
                default_lo: false,
                default_hi: false,
            },
            (Decorator::After { day_range, .. }, _) => {
                let (near, far) = day_range.unwrap_or(DEFAULT_OFFSET_DAYS);
                DateConstraint {
                    lo: shift_days(base, near),
                    hi: shift_days(base, far.max(near)),
                    default_lo: false,
                    default_hi: day_range.is_none(),
                }
            }
            (Decorator::Before { day_range, .. }, _) => {
                let (near, far) = day_range.unwrap_or(DEFAULT_OFFSET_DAYS);
                DateConstraint {
                    lo: shift_days(base, far.max(near).saturating_neg()),
                    hi: shift_days(base, near.saturating_neg()),
                    default_lo: day_range.is_none(),
                    default_hi: false,
                }
            }
            _ => continue,
        });
    }
    let Some((src_is_date_only, src_had_tz)) = source_format else {
        return Ok(DateWindow::Satisfied);
    };
    let mut sub = row_rng.substream(&format!("window:{}", field.name));
    let current = row.get(&field.name);
    let emit_date = emits_date(field, current, src_is_date_only);
    let own = declared.map(|(lo, hi)| DateConstraint {
        lo,
        hi,
        default_lo: false,
        default_hi: false,
    });
    let mut outcome = DateWindow::Satisfied;
    let mut sampled = None;
    if let Ok(own) = own {
        constraints.push(own);
        let (Some(lo), Some(hi)) = common_window(&constraints) else {
            return Ok(outcome);
        };
        sampled = sample_instant(lo, hi, emit_date, &mut sub);
        constraints.pop();
    }
    if sampled.is_none() {
        // The order of the dates matters more than the bounds.
        outcome = DateWindow::Empty;
        let (Some(lo), Some(hi)) = common_window(&constraints) else {
            return Ok(outcome);
        };
        sampled = sample_instant(lo, hi, emit_date, &mut sub).or(Some(lo));
    }
    if let Some(picked) = sampled {
        let val = format_offset_value(field, current, picked, src_is_date_only, src_had_tz);
        row.insert(field.name.clone(), val);
    }
    Ok(outcome)
}

/// Where all `constraints` meet. A default span only limits a side that nothing else limits.
fn common_window(constraints: &[DateConstraint]) -> Window {
    let declared_lo = constraints.iter().any(|c| !c.default_lo && c.lo.is_some());
    let declared_hi = constraints.iter().any(|c| !c.default_hi && c.hi.is_some());
    let lo = constraints
        .iter()
        .filter(|c| !(c.default_lo && declared_lo))
        .filter_map(|c| c.lo)
        .max();
    let hi = constraints
        .iter()
        .filter(|c| !(c.default_hi && declared_hi))
        .filter_map(|c| c.hi)
        .min();
    (lo, hi)
}

/// Uniform instant in `[lo, hi]`: a whole UTC day when `whole_days`, else a whole number of
/// seconds after `lo`. `None` when the window is empty.
fn sample_instant(
    lo: DateTime<Utc>,
    hi: DateTime<Utc>,
    whole_days: bool,
    rng: &mut impl Rng,
) -> Option<DateTime<Utc>> {
    if !whole_days {
        let span = (hi - lo).num_seconds();
        if hi < lo {
            return None;
        }
        let offset = if span > 0 { rng.gen_range(0..=span) } else { 0 };
        return lo.checked_add_signed(Duration::try_seconds(offset)?);
    }
    let mut first = lo.date_naive().and_time(NaiveTime::MIN).and_utc();
    if first < lo {
        first = shift_days(first, 1)?;
    }
    if hi < first {
        return None;
    }
    let days = sample_offset_days(0, (hi - first).num_days(), rng)?;
    shift_days(first, days)
}

fn shift_days(base: DateTime<Utc>, days: i64) -> Option<DateTime<Utc>> {
    base.checked_add_signed(Duration::try_days(days)?)
}

struct DateOffsetSpec<'a> {
    entity: &'a Entity,
    field: &'a Field,
    fname: &'a str,
    target: &'a FieldPath,
    day_range: Option<(i64, i64)>,
    is_after: bool,
}

fn compute_date_offset(
    spec: &DateOffsetSpec<'_>,
    row: &IndexMap<String, Value>,
    ctx: &mut GenerationContext<'_>,
    row_rng: &SeededRng,
) -> Option<Value> {
    let (base_dt, src_is_date_only, src_had_tz) =
        resolve_date_source(spec.entity, row, ctx, spec.target)?;
    let (lo, hi) = spec.day_range.unwrap_or(DEFAULT_OFFSET_DAYS);

    let days = if hi > lo {
        let prefix = if spec.is_after { "after:" } else { "before:" };
        let mut sub = row_rng.substream(&format!("{prefix}{}", spec.fname));
        sample_offset_days(lo, hi, &mut sub)?
    } else {
        lo
    };

    let delta = Duration::try_days(days)?;
    let shifted = if spec.is_after {
        base_dt.checked_add_signed(delta)?
    } else {
        base_dt.checked_sub_signed(delta)?
    };

    Some(format_offset_value(
        spec.field,
        row.get(spec.fname),
        shifted,
        src_is_date_only,
        src_had_tz,
    ))
}

/// Resolve a date source, the `field` or `ref.field` path that a window starts from.
///
/// Returns `(timestamp_utc, is_date_only, had_timezone)`.
fn resolve_date_source(
    entity: &Entity,
    row: &IndexMap<String, Value>,
    ctx: &GenerationContext<'_>,
    target: &FieldPath,
) -> Option<(DateTime<Utc>, bool, bool)> {
    let env = ctx.eval_env(Some(&entity.name), row);
    value_as_temporal(&resolve_field_path(target, &env))
}

fn sample_offset_days(lo: i64, hi: i64, rng: &mut impl Rng) -> Option<i64> {
    if hi > lo {
        let span = hi.checked_sub(lo)?;
        let offset = rng.gen_range(0..=span);
        lo.checked_add(offset)
    } else {
        Some(lo)
    }
}

fn has_timezone_suffix(s: &str) -> bool {
    s.ends_with('Z')
        || s.ends_with('z')
        || s.get(19..)
            .is_some_and(|tail| tail.contains('+') || tail.contains('-'))
}

fn value_as_temporal(v: &Value) -> Option<(DateTime<Utc>, bool, bool)> {
    match v.unwrap_ref() {
        Value::Date(s) => parse_temporal_utc(s).map(|(dt, _)| (dt, true, false)),
        Value::DateTime(s) => {
            let had_tz = has_timezone_suffix(s);
            parse_temporal_utc(s).map(|(dt, _)| (dt, false, had_tz))
        }
        Value::String(s) => {
            let had_tz = has_timezone_suffix(s);
            parse_temporal_utc(s).map(|(dt, date_only)| (dt, date_only, had_tz))
        }
        _ => None,
    }
}

fn emits_date(field: &Field, current: Option<&Value>, src_is_date_only: bool) -> bool {
    match field.type_expr.unwrap_nullable() {
        TypeExpr::Primitive(PrimitiveType::Date) => true,
        TypeExpr::Primitive(PrimitiveType::DateTime) => false,
        _ => match current {
            Some(Value::Date(_)) => true,
            Some(Value::DateTime(_)) => false,
            _ => match (
                may_be(&field.type_expr, &PrimitiveType::Date),
                may_be(&field.type_expr, &PrimitiveType::DateTime),
            ) {
                (true, false) => true,
                (false, true) => false,
                _ => src_is_date_only,
            },
        },
    }
}

/// Whether `ty` is `prim` or a union with it.
fn may_be(ty: &TypeExpr, prim: &PrimitiveType) -> bool {
    match ty {
        TypeExpr::Primitive(own) => own == prim,
        TypeExpr::Compound(CompoundType::Nullable(inner)) => may_be(inner, prim),
        TypeExpr::Compound(CompoundType::Union(members)) => {
            members.iter().any(|ty| may_be(ty, prim))
        }
        _ => false,
    }
}

/// Preserve `Date` vs `DateTime` variant guided by the target field's declared type
/// (falling back to the current row value or source value variant).
fn format_offset_value(
    field: &Field,
    current: Option<&Value>,
    shifted: DateTime<Utc>,
    src_is_date_only: bool,
    src_had_tz: bool,
) -> Value {
    if emits_date(field, current, src_is_date_only) {
        Value::Date(shifted.format("%Y-%m-%d").to_string())
    } else if src_had_tz || shifted.timestamp_subsec_nanos() != 0 {
        Value::DateTime(format_datetime_rfc3339_utc(shifted))
    } else {
        Value::DateTime(shifted.format("%Y-%m-%dT%H:%M:%S").to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;
    use std::sync::Arc;

    use rust_decimal::Decimal;

    use datjit_core::model::decorator::{BoundTarget, RangeValue};
    use datjit_core::model::{Decorator, Entity, Field};
    use datjit_core::ports::{Clock, FixedClock, NoopWarningSink};
    use datjit_core::types::{PrimitiveType, ReferenceType, TypeExpr};

    use super::*;

    fn apply_numeric_bounds(entity: &Entity, row: &mut IndexMap<String, Value>) {
        for field in entity.fields.values() {
            assert!(apply_numeric_bound(
                field,
                row,
                &DdlDocument::new("t"),
                FixedClock::default().now()
            ));
        }
    }

    fn apply_date_offsets(
        entity: &Entity,
        row: &mut IndexMap<String, Value>,
        ctx: &mut GenerationContext<'_>,
        rng: &SeededRng,
    ) {
        for field in entity.fields.values() {
            apply_date_window(entity, field, row, ctx, rng).unwrap();
        }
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
    fn test_numeric_bounds_int_float_decimal_inclusive_and_exclusive() {
        let mut entity = Entity::new("Bounds");
        entity.fields.insert(
            "base_i".into(),
            Field::new("base_i", TypeExpr::Primitive(PrimitiveType::Int(None))),
        );
        entity.fields.insert(
            "ge_i".into(),
            Field::new("ge_i", TypeExpr::Primitive(PrimitiveType::Int(None))).with_decorators(
                vec![Decorator::Min {
                    value: BoundTarget::Field("base_i".into()),
                    exclusive: false,
                }],
            ),
        );
        entity.fields.insert(
            "gt_i".into(),
            Field::new("gt_i", TypeExpr::Primitive(PrimitiveType::Int(None))).with_decorators(
                vec![Decorator::Min {
                    value: BoundTarget::Field("base_i".into()),
                    exclusive: true,
                }],
            ),
        );
        entity.fields.insert(
            "lt_lit_i".into(),
            Field::new("lt_lit_i", TypeExpr::Primitive(PrimitiveType::Int(None))).with_decorators(
                vec![Decorator::Max {
                    value: BoundTarget::Literal(RangeValue::Int(10)),
                    exclusive: true,
                }],
            ),
        );
        entity.fields.insert(
            "gt_f".into(),
            Field::new("gt_f", TypeExpr::Primitive(PrimitiveType::Float(None))).with_decorators(
                vec![Decorator::Min {
                    value: BoundTarget::Literal(RangeValue::Float(0.0)),
                    exclusive: true,
                }],
            ),
        );
        entity.fields.insert(
            "gt_d".into(),
            Field::new("gt_d", TypeExpr::Primitive(PrimitiveType::Decimal(10, 2))).with_decorators(
                vec![Decorator::Min {
                    value: BoundTarget::Literal(RangeValue::Int(100)),
                    exclusive: true,
                }],
            ),
        );

        let mut row = IndexMap::new();
        row.insert("base_i".into(), Value::Int(50));
        row.insert("ge_i".into(), Value::Int(10));
        row.insert("gt_i".into(), Value::Int(50));
        row.insert("lt_lit_i".into(), Value::Int(10));
        row.insert("gt_f".into(), Value::Float(0.0));
        row.insert(
            "gt_d".into(),
            Value::Decimal(Decimal::from_str("100.00").unwrap()),
        );

        apply_numeric_bounds(&entity, &mut row);

        assert_eq!(row["ge_i"], Value::Int(50));
        assert_eq!(row["gt_i"], Value::Int(51));
        assert_eq!(row["lt_lit_i"], Value::Int(9));
        match row["gt_f"] {
            Value::Float(f) => assert!(f > 0.0 && f <= 1e-9),
            ref other => panic!("expected Float, got {other:?}"),
        }
        assert_eq!(
            row["gt_d"],
            Value::Decimal(Decimal::from_str("100.01").unwrap())
        );

        // Idempotent on second pass
        let snap = row.clone();
        apply_numeric_bounds(&entity, &mut row);
        assert_eq!(row, snap);
    }

    #[test]
    fn test_date_offsets_sibling_and_ref_path_and_zero_rng_when_fixed() {
        let mut doc = DdlDocument::new("dates");
        let mut proj = Entity::new("Project");
        proj.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
                .with_decorators(vec![Decorator::Primary]),
        );
        proj.fields.insert(
            "kickoff".into(),
            Field::new("kickoff", TypeExpr::Primitive(PrimitiveType::Date)),
        );
        doc.entities.insert("Project".into(), proj);

        let mut task = Entity::new("Task");
        task.fields.insert(
            "project".into(),
            Field::new(
                "project",
                TypeExpr::Reference(ReferenceType::BelongsTo {
                    target: "Project".into(),
                    target_field: None,
                    optional: false,
                }),
            ),
        );
        task.fields.insert(
            "start".into(),
            Field::new("start", TypeExpr::Primitive(PrimitiveType::Date)).with_decorators(vec![
                Decorator::After {
                    target: FieldPath::parse("project.kickoff"),
                    day_range: Some((5, 5)),
                },
            ]),
        );
        task.fields.insert(
            "due".into(),
            Field::new("due", TypeExpr::Primitive(PrimitiveType::Date)).with_decorators(vec![
                Decorator::After {
                    target: FieldPath::parse("start"),
                    day_range: Some((3, 10)),
                },
            ]),
        );
        task.fields.insert(
            "reminder".into(),
            Field::new("reminder", TypeExpr::Primitive(PrimitiveType::DateTime)).with_decorators(
                vec![Decorator::Before {
                    target: FieldPath::parse("due"),
                    day_range: Some((2, 2)),
                }],
            ),
        );
        doc.entities.insert("Task".into(), task.clone());

        let mut ctx = make_ctx(&doc);
        let mut proj_row = IndexMap::new();
        proj_row.insert("id".into(), Value::Int(1));
        proj_row.insert("kickoff".into(), Value::Date("2026-01-10".into()));
        ctx.generated.insert("Project".into(), vec![proj_row]);
        ctx.mark_completed("Project");

        let mut row = IndexMap::new();
        row.insert(
            "project".into(),
            Value::Ref("Project".into(), Box::new(Value::Int(1))),
        );
        row.insert("start".into(), Value::Date("2020-01-01".into()));
        row.insert("due".into(), Value::Date("2020-01-01".into()));
        row.insert(
            "reminder".into(),
            Value::DateTime("2020-01-01T00:00:00".into()),
        );

        let rng = SeededRng::new(42);
        apply_date_offsets(&task, &mut row, &mut ctx, &rng);

        assert_eq!(row["start"], Value::Date("2026-01-15".into()));
        match &row["due"] {
            Value::Date(s) => {
                assert!(s.as_str() >= "2026-01-18" && s.as_str() <= "2026-01-25");
            }
            other => panic!("expected Date, got {other:?}"),
        }
        assert!(matches!(row["reminder"], Value::DateTime(_)));
    }

    #[test]
    fn test_date_offset_zero_draws_when_fixed_and_skips_deferred_and_utf8_safe() {
        use datjit_core::model::decorator::{ComputeBranch, Expression, LiteralValue};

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

        // Fixed lo == hi consumes 0 RNG draws
        let mut crng = CountingRng(SeededRng::new(7), 0);
        assert_eq!(sample_offset_days(5, 5, &mut crng), Some(5));
        assert_eq!(crng.1, 0, "lo == hi must consume zero RNG draws");

        // Non-empty range hi > lo draws from RNG
        let mut crng2 = CountingRng(SeededRng::new(7), 0);
        let d = sample_offset_days(3, 10, &mut crng2).unwrap();
        assert!((3..=10).contains(&d));
        assert!(crng2.1 > 0);

        // Multi-byte UTF-8 string where byte 19 is NOT a char boundary must never panic
        assert!(value_as_temporal(&Value::DateTime("éééééééééé+02:00".into())).is_none());
        assert!(value_as_temporal(&Value::String("éééééééééé+02:00".into())).is_none());
        assert!(has_timezone_suffix("2026-01-15T10:30:00+02:00"));
        assert!(!has_timezone_suffix("éééééééééé"));

        // Skipping @derived, @compute, @default_chain
        let mut doc = DdlDocument::new("skip_deferred");
        let mut ent = Entity::new("Event");
        ent.fields.insert(
            "start".into(),
            Field::new("start", TypeExpr::Primitive(PrimitiveType::Date)),
        );
        ent.fields.insert(
            "d_derived".into(),
            Field::new("d_derived", TypeExpr::Primitive(PrimitiveType::Date)).with_decorators(
                vec![
                    Decorator::Derived(Expression::Literal(LiteralValue::String(
                        "2026-01-01".into(),
                    ))),
                    Decorator::After {
                        target: FieldPath::parse("start"),
                        day_range: Some((5, 5)),
                    },
                ],
            ),
        );
        ent.fields.insert(
            "d_compute".into(),
            Field::new("d_compute", TypeExpr::Primitive(PrimitiveType::Date)).with_decorators(
                vec![
                    Decorator::Compute(vec![ComputeBranch {
                        when: None,
                        value: Expression::Literal(LiteralValue::String("2026-01-01".into())),
                    }]),
                    Decorator::After {
                        target: FieldPath::parse("start"),
                        day_range: Some((5, 5)),
                    },
                ],
            ),
        );
        ent.fields.insert(
            "d_chain".into(),
            Field::new("d_chain", TypeExpr::Primitive(PrimitiveType::Date)).with_decorators(vec![
                Decorator::DefaultChain {
                    sources: vec![FieldPath::parse("start")],
                    when: None,
                    fallback: None,
                },
                Decorator::Before {
                    target: FieldPath::parse("start"),
                    day_range: Some((5, 5)),
                },
            ]),
        );
        doc.entities.insert("Event".into(), ent.clone());

        let mut ctx = make_ctx(&doc);
        let mut row = IndexMap::new();
        row.insert("start".into(), Value::Date("2026-06-01".into()));
        row.insert("d_derived".into(), Value::Null);
        row.insert("d_compute".into(), Value::Null);
        row.insert("d_chain".into(), Value::Null);

        let rng = SeededRng::new(1);
        apply_date_offsets(&ent, &mut row, &mut ctx, &rng);
        assert_eq!(row["d_derived"], Value::Null);
        assert_eq!(row["d_compute"], Value::Null);
        assert_eq!(row["d_chain"], Value::Null);
    }

    #[test]
    fn test_decimal_bound_no_binary_noise_and_scale_preservation() {
        let mut entity = Entity::new("DecBounds");
        entity.fields.insert(
            "min_f".into(),
            Field::new("min_f", TypeExpr::Primitive(PrimitiveType::Decimal(10, 2)))
                .with_decorators(vec![Decorator::Min {
                    value: BoundTarget::Literal(RangeValue::Float(0.1)),
                    exclusive: false,
                }]),
        );
        entity.fields.insert(
            "emin_f".into(),
            Field::new("emin_f", TypeExpr::Primitive(PrimitiveType::Decimal(10, 2)))
                .with_decorators(vec![Decorator::Min {
                    value: BoundTarget::Literal(RangeValue::Float(10.004)),
                    exclusive: true,
                }]),
        );
        entity.fields.insert(
            "emax_f".into(),
            Field::new("emax_f", TypeExpr::Primitive(PrimitiveType::Decimal(10, 2)))
                .with_decorators(vec![Decorator::Max {
                    value: BoundTarget::Literal(RangeValue::Float(10.004)),
                    exclusive: true,
                }]),
        );
        entity.fields.insert(
            "min_i".into(),
            Field::new("min_i", TypeExpr::Primitive(PrimitiveType::Decimal(10, 2)))
                .with_decorators(vec![Decorator::Min {
                    value: BoundTarget::Literal(RangeValue::Int(50)),
                    exclusive: false,
                }]),
        );

        let mut row = IndexMap::new();
        row.insert(
            "min_f".into(),
            Value::Decimal(Decimal::from_str("0.00").unwrap()),
        );
        row.insert(
            "emin_f".into(),
            Value::Decimal(Decimal::from_str("10.00").unwrap()),
        );
        row.insert(
            "emax_f".into(),
            Value::Decimal(Decimal::from_str("10.50").unwrap()),
        );
        row.insert(
            "min_i".into(),
            Value::Decimal(Decimal::from_str("10.00").unwrap()),
        );

        apply_numeric_bounds(&entity, &mut row);

        assert_eq!(row["min_f"].to_output_string(), "0.10");
        assert_eq!(row["emin_f"].to_output_string(), "10.01");
        assert_eq!(row["emax_f"].to_output_string(), "10.00");
        assert_eq!(row["min_i"].to_output_string(), "50.00");
    }
}
