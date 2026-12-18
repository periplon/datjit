//! Numeric bound clamping (`@min`, `@max`, `@emin`, `@emax`) and temporal offset
//! decorators (`@after`, `@before`).
//!
//! - Numeric bounds support both literal bounds (`BoundTarget::Literal`) and sibling
//!   field references (`BoundTarget::Field`) for `Int`, `Float`, and `Decimal`. They
//!   are deterministic, idempotent, consume zero RNG draws, and run both before and
//!   after `@derived`/`@default_chain`/`@compute`.
//! - Date offsets (`@after`/`@before`) resolve a sibling field or `refField.targetField`
//!   path via the lookup index, add/subtract `U(lo, hi)` days using checked duration
//!   arithmetic, preserve `Date` vs `DateTime` variants, and only draw from
//!   `row_rng.substream("after:{field}" | "before:{field}")` when `hi > lo`.

use std::collections::HashSet;
use std::str::FromStr;

use chrono::{DateTime, Duration, Utc};
use indexmap::IndexMap;
use rand::Rng;
use rust_decimal::Decimal;

use datjit_core::model::decorator::{BoundTarget, Decorator, FieldPath, RangeValue};
use datjit_core::model::entity::{Entity, Field};
use datjit_core::types::{PrimitiveType, TypeExpr};
use datjit_core::value::Value;

use crate::context::GenerationContext;
use crate::passes::lookup::{ref_target, row_by_key};
use crate::passes::{float_to_i64_saturating, format_datetime_rfc3339_utc, parse_temporal_utc};
use crate::primitive_gen::scale_decimal_bound;
use crate::rng::SeededRng;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoundKind {
    Min,
    EMin,
    Max,
    EMax,
}

/// Enforce `@min`, `@emin`, `@max`, and `@emax` (both literal and sibling-field targets)
/// across all numeric fields in `row`.
///
/// Deterministic and idempotent; consumes zero RNG draws.
pub fn apply_numeric_bounds(
    entity: &Entity,
    row: &mut IndexMap<String, Value>,
    already_coherent: Option<&HashSet<String>>,
) {
    for (fname, field) in &entity.fields {
        if already_coherent.is_some_and(|set| set.contains(fname)) {
            continue;
        }
        let Some(mut cur) = row.get(fname).cloned() else {
            continue;
        };
        if cur.is_null() {
            continue;
        }

        // Apply in deterministic order: min, emin, max, emax.
        for (kind, is_min, excl) in [
            (BoundKind::Min, true, false),
            (BoundKind::EMin, true, true),
            (BoundKind::Max, false, false),
            (BoundKind::EMax, false, true),
        ] {
            for dec in &field.decorators {
                match dec {
                    Decorator::Min { value, exclusive } if is_min && *exclusive == excl => {
                        cur = clamp_bound(cur, value, row, kind);
                    }
                    Decorator::Max { value, exclusive } if !is_min && *exclusive == excl => {
                        cur = clamp_bound(cur, value, row, kind);
                    }
                    _ => {}
                }
            }
        }

        row.insert(fname.clone(), cur);
    }
}

fn clamp_bound(
    val: Value,
    target: &BoundTarget,
    row: &IndexMap<String, Value>,
    kind: BoundKind,
) -> Value {
    match val {
        Value::Int(iv) => {
            // Prefer exact i64 bound when target is an exact integer to avoid float rounding loss.
            if let Some(b) = resolve_bound_i64(target, row) {
                let clamped = match kind {
                    BoundKind::Min => iv.max(b),
                    BoundKind::EMin => iv.max(b.saturating_add(1)),
                    BoundKind::Max => iv.min(b),
                    BoundKind::EMax => iv.min(b.saturating_sub(1)),
                };
                return Value::Int(clamped);
            }
            let Some(bf) = resolve_bound_f64(target, row) else {
                return Value::Int(iv);
            };
            let clamped = match kind {
                BoundKind::Min => {
                    if (iv as f64) < bf {
                        float_to_i64_saturating(bf.ceil())
                    } else {
                        iv
                    }
                }
                BoundKind::EMin => {
                    if (iv as f64) <= bf {
                        float_to_i64_saturating(bf.floor()).saturating_add(1)
                    } else {
                        iv
                    }
                }
                BoundKind::Max => {
                    if (iv as f64) > bf {
                        float_to_i64_saturating(bf.floor())
                    } else {
                        iv
                    }
                }
                BoundKind::EMax => {
                    if (iv as f64) >= bf {
                        float_to_i64_saturating(bf.ceil()).saturating_sub(1)
                    } else {
                        iv
                    }
                }
            };
            Value::Int(clamped)
        }
        Value::Float(fv) => {
            let Some(bound) = resolve_bound_f64(target, row) else {
                return Value::Float(fv);
            };
            Value::Float(clamp_float(fv, bound, kind))
        }
        Value::Decimal(dv) => {
            let Some(bd) = resolve_bound_decimal(target, row) else {
                return Value::Decimal(dv);
            };
            let scale = dv.scale().min(28);
            let step = Decimal::new(1, scale);
            let clamped = match kind {
                BoundKind::Min => {
                    if dv < bd {
                        scale_decimal_bound(bd, scale, true)
                    } else {
                        dv
                    }
                }
                BoundKind::EMin => {
                    if dv <= bd {
                        let cand = scale_decimal_bound(bd, scale, true);
                        if cand > bd {
                            cand
                        } else {
                            cand.checked_add(step).unwrap_or(Decimal::MAX)
                        }
                    } else {
                        dv
                    }
                }
                BoundKind::Max => {
                    if dv > bd {
                        scale_decimal_bound(bd, scale, false)
                    } else {
                        dv
                    }
                }
                BoundKind::EMax => {
                    if dv >= bd {
                        let cand = scale_decimal_bound(bd, scale, false);
                        if cand < bd {
                            cand
                        } else {
                            cand.checked_sub(step).unwrap_or(Decimal::MIN)
                        }
                    } else {
                        dv
                    }
                }
            };
            Value::Decimal(clamped)
        }
        other => other,
    }
}

fn clamp_float(fv: f64, bound: f64, kind: BoundKind) -> f64 {
    let eps = (bound.abs() * 1e-9).max(1e-10);
    match kind {
        BoundKind::Min => {
            if fv < bound {
                bound
            } else {
                fv
            }
        }
        BoundKind::EMin => {
            if fv <= bound {
                bound + eps
            } else {
                fv
            }
        }
        BoundKind::Max => {
            if fv > bound {
                bound
            } else {
                fv
            }
        }
        BoundKind::EMax => {
            if fv >= bound {
                bound - eps
            } else {
                fv
            }
        }
    }
}

fn resolve_bound_i64(target: &BoundTarget, row: &IndexMap<String, Value>) -> Option<i64> {
    match target {
        BoundTarget::Literal(RangeValue::Int(n)) => Some(*n),
        BoundTarget::Field(name) => row.get(name).and_then(|v| v.unwrap_ref().as_i64()),
        _ => None,
    }
}

fn resolve_bound_f64(target: &BoundTarget, row: &IndexMap<String, Value>) -> Option<f64> {
    let val = match target {
        BoundTarget::Literal(RangeValue::Int(n)) => Some(*n as f64),
        BoundTarget::Literal(RangeValue::Float(f)) => Some(*f),
        BoundTarget::Literal(_) => None,
        BoundTarget::Field(name) => row.get(name).and_then(|v| v.unwrap_ref().as_f64()),
    }?;
    val.is_finite().then_some(val)
}

fn resolve_bound_decimal(target: &BoundTarget, row: &IndexMap<String, Value>) -> Option<Decimal> {
    match target {
        BoundTarget::Literal(RangeValue::Int(n)) => Some(Decimal::from(*n)),
        BoundTarget::Literal(RangeValue::Float(f)) => {
            if f.is_finite() {
                Decimal::from_str(&format!("{f}")).ok()
            } else {
                None
            }
        }
        BoundTarget::Literal(_) => None,
        BoundTarget::Field(name) => {
            let v = row.get(name)?.unwrap_ref();
            match v {
                Value::Decimal(d) => Some(*d),
                Value::Int(n) => Some(Decimal::from(*n)),
                Value::Float(f) if f.is_finite() => Decimal::from_str(&format!("{f}")).ok(),
                _ => None,
            }
        }
    }
}

/// Evaluate `@after(src[, lo..hi])` and `@before(src[, lo..hi])` decorators over `row`.
///
/// - Skips coherence members and deferred `@derived`/`@compute`/`@default_chain` fields.
/// - Consumes **zero** RNG draws when no `@after`/`@before` is present or when `hi <= lo`.
/// - Draws from `row_rng.substream("after:{field}" | "before:{field}")` only when `hi > lo`.
/// - Uses checked duration arithmetic and preserves `Date` vs `DateTime` variants.
pub fn apply_date_offsets(
    entity: &Entity,
    row: &mut IndexMap<String, Value>,
    ctx: &mut GenerationContext<'_>,
    row_rng: &SeededRng,
    already_coherent: Option<&HashSet<String>>,
) {
    for (fname, field) in &entity.fields {
        if already_coherent.is_some_and(|set| set.contains(fname)) {
            continue;
        }
        if field.is_derived() || field.is_computed() || field.is_default_chain() {
            continue;
        }

        let after_dec = field.decorators.iter().find_map(|d| match d {
            Decorator::After { target, day_range } => Some((target, *day_range)),
            _ => None,
        });
        if let Some((target, day_range)) = after_dec {
            let spec = DateOffsetSpec {
                entity,
                field,
                fname,
                target,
                day_range,
                is_after: true,
            };
            if let Some(val) = compute_date_offset(&spec, row, ctx, row_rng) {
                row.insert(fname.clone(), val);
            }
        }

        let before_dec = field.decorators.iter().find_map(|d| match d {
            Decorator::Before { target, day_range } => Some((target, *day_range)),
            _ => None,
        });
        if let Some((target, day_range)) = before_dec {
            let spec = DateOffsetSpec {
                entity,
                field,
                fname,
                target,
                day_range,
                is_after: false,
            };
            if let Some(val) = compute_date_offset(&spec, row, ctx, row_rng) {
                row.insert(fname.clone(), val);
            }
        }
    }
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
    let (lo, hi) = spec.day_range.unwrap_or((0, 30));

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

/// Resolve a date source from a sibling field (`segments.len() == 1`) or a
/// `refField.targetField` path (`segments.len() == 2`) via the lookup index.
///
/// Returns `(timestamp_utc, is_date_only, had_timezone)`.
fn resolve_date_source(
    entity: &Entity,
    row: &IndexMap<String, Value>,
    ctx: &mut GenerationContext<'_>,
    target: &FieldPath,
) -> Option<(DateTime<Utc>, bool, bool)> {
    match target.segments.as_slice() {
        [sibling] => row.get(sibling).and_then(value_as_temporal),
        [ref_name, col] => {
            let key = row.get(ref_name)?.clone();
            let (target_entity, join_col) = ref_target(entity, ref_name)?;
            let tr = row_by_key(ctx, &target_entity, join_col.as_deref(), &key)?;
            tr.get(col).and_then(value_as_temporal)
        }
        _ => None,
    }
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

/// Preserve `Date` vs `DateTime` variant guided by the target field's declared type
/// (falling back to the current row value or source value variant).
fn format_offset_value(
    field: &Field,
    current: Option<&Value>,
    shifted: DateTime<Utc>,
    src_is_date_only: bool,
    src_had_tz: bool,
) -> Value {
    let emit_date = match field.type_expr.unwrap_nullable() {
        TypeExpr::Primitive(PrimitiveType::Date) => true,
        TypeExpr::Primitive(PrimitiveType::DateTime) => false,
        _ => match current {
            Some(Value::Date(_)) => true,
            Some(Value::DateTime(_)) => false,
            _ => src_is_date_only,
        },
    };

    if emit_date {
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

    use datjit_core::model::{DdlDocument, Decorator, Entity, Field};
    use datjit_core::ports::{FixedClock, NoopWarningSink};
    use datjit_core::types::{PrimitiveType, ReferenceType, TypeExpr};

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

        apply_numeric_bounds(&entity, &mut row, None);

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
        apply_numeric_bounds(&entity, &mut row, None);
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
        apply_date_offsets(&task, &mut row, &mut ctx, &rng, None);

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
        apply_date_offsets(&ent, &mut row, &mut ctx, &rng, None);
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

        apply_numeric_bounds(&entity, &mut row, None);

        assert_eq!(row["min_f"].to_output_string(), "0.10");
        assert_eq!(row["emin_f"].to_output_string(), "10.01");
        assert_eq!(row["emax_f"].to_output_string(), "10.00");
        assert_eq!(row["min_i"].to_output_string(), "50.00");
    }
}
