//! Unified expression & rule evaluator for `@derived`, `@compute`, `@default_chain`,
//! and `rules:` expressions parsed via [`datjit_core::expr::parse_expr`].

use std::cmp::Ordering;
use std::str::FromStr;

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, Utc};
use indexmap::IndexMap;
use rust_decimal::Decimal;

use datjit_core::error::DatjitError;
use datjit_core::expr::{normalize_expr, parse_expr};
use datjit_core::model::decorator::{BinaryOp, Expression, FieldPath, LiteralValue, UnaryOp};
use datjit_core::model::DdlDocument;
use datjit_core::types::{CompoundType, ReferenceType, TypeExpr};
use datjit_core::value::Value;

/// Immutable lookup context for evaluating an [`Expression`].
pub struct EvalEnv<'a> {
    /// Name of the entity currently being evaluated, if known.
    pub entity_name: Option<&'a str>,
    /// Field map of the current row.
    pub row: &'a IndexMap<String, Value>,
    /// All rows generated so far, keyed by entity name.
    pub all_data: &'a IndexMap<String, Vec<IndexMap<String, Value>>>,
    /// Map of entity name -> primary-key field name.
    pub pk_map: &'a IndexMap<String, String>,
    /// Optional document reference for alternate-key join metadata.
    pub doc: Option<&'a DdlDocument>,
    /// Deterministic wall-clock reference timestamp from the injected `Clock`.
    pub now: DateTime<Utc>,
}

/// Evaluate a parsed [`Expression`] in the given [`EvalEnv`].
pub fn evaluate_expr(expr: &Expression, env: &EvalEnv<'_>) -> Result<Value, DatjitError> {
    match expr {
        Expression::Literal(lit) => Ok(literal_to_value(lit)),

        Expression::FieldRef(path) => Ok(resolve_field_path(path, env)),

        Expression::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(evaluate_expr(item, env)?);
            }
            Ok(Value::List(out))
        }

        Expression::BinaryOp { left, op, right } => match op {
            BinaryOp::And => {
                let lval = evaluate_expr(left, env)?;
                if !is_truthy(&lval) {
                    return Ok(Value::Bool(false));
                }
                let rval = evaluate_expr(right, env)?;
                Ok(Value::Bool(is_truthy(&rval)))
            }
            BinaryOp::Or => {
                let lval = evaluate_expr(left, env)?;
                if is_truthy(&lval) {
                    return Ok(Value::Bool(true));
                }
                let rval = evaluate_expr(right, env)?;
                Ok(Value::Bool(is_truthy(&rval)))
            }
            _ => {
                let lval = evaluate_expr(left, env)?;
                let rval = evaluate_expr(right, env)?;
                evaluate_binary_op(&lval, *op, &rval)
            }
        },

        Expression::UnaryOp { op, operand } => {
            let val = evaluate_expr(operand, env)?;
            evaluate_unary_op(*op, &val)
        }

        Expression::FunctionCall { name, args } => evaluate_function(name, args, env),

        Expression::InList { value, list } => {
            let val = evaluate_expr(value, env)?;
            for item in list {
                let item_val = evaluate_expr(item, env)?;
                if values_equal(&val, &item_val) {
                    return Ok(Value::Bool(true));
                }
            }
            Ok(Value::Bool(false))
        }
    }
}

/// Parse (normalizing `if X then Y` shorthand) and evaluate a rule expression string.
pub fn eval_rule_str(expr_str: &str, env: &EvalEnv<'_>) -> Result<Value, DatjitError> {
    let normalized = normalize_expr(expr_str);
    let ast = parse_expr(&normalized)?;
    evaluate_expr(&ast, env)
}

/// Evaluate whether a runtime [`Value`] is truthy.
pub fn is_truthy(val: &Value) -> bool {
    match val {
        Value::Bool(b) => *b,
        Value::Null => false,
        Value::Int(n) => *n != 0,
        Value::Float(f) => *f != 0.0,
        Value::Decimal(d) => !d.is_zero(),
        Value::String(s) => !s.is_empty(),
        Value::Ref(_, inner) => is_truthy(inner),
        _ => true,
    }
}

/// Unwrap any nested [`Value::Ref`] to its underlying key value.
pub fn unwrap_ref(val: &Value) -> &Value {
    let mut cur = val;
    while let Value::Ref(_, inner) = cur {
        cur = inner.as_ref();
    }
    cur
}

/// Compare two runtime values for equality, supporting cross-kind numeric
/// comparisons (`Int`/`Float`/`Decimal`) and transparent `Value::Ref` unwrapping.
pub fn values_equal(left: &Value, right: &Value) -> bool {
    let a = unwrap_ref(left);
    let b = unwrap_ref(right);

    if matches!(a, Value::Null) || matches!(b, Value::Null) {
        return matches!(a, Value::Null) && matches!(b, Value::Null);
    }

    match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Int(x), Value::Int(y)) => x == y,
        (Value::Decimal(x), Value::Decimal(y)) => x == y,
        (Value::Decimal(x), Value::Int(y)) => *x == Decimal::from(*y),
        (Value::Int(x), Value::Decimal(y)) => Decimal::from(*x) == *y,
        (x, y) if is_numeric(x) && is_numeric(y) => match (x.as_f64(), y.as_f64()) {
            (Some(fx), Some(fy)) => fx == fy,
            _ => false,
        },
        (Value::DateTime(x), Value::DateTime(y))
        | (Value::Date(x), Value::DateTime(y))
        | (Value::DateTime(x), Value::Date(y)) => {
            if let (Some(tx), Some(ty)) = (parse_datetime_utc(x), parse_datetime_utc(y)) {
                tx == ty
            } else {
                x == y
            }
        }
        (x, y) if x.as_str().is_some() && y.as_str().is_some() => x.as_str() == y.as_str(),
        _ => a == b,
    }
}

/// Resolve a dotted [`FieldPath`] against the current row and generated dataset.
///
/// Supports:
/// - Bare field names: `field`
/// - Current-entity-qualified paths: `Entity.field` and `Entity.ref.col`
/// - Single- and multi-hop reference traversal: `project.key`, `policy.agent.license_number`
/// - Embedded reusable type maps: `billing_address.city`
/// - Cross-entity lookup (last row fallback when referencing another entity directly)
pub fn resolve_field_path(path: &FieldPath, env: &EvalEnv<'_>) -> Value {
    if path.segments.is_empty() {
        return Value::Null;
    }

    // If first segment matches the active entity name and there are more segments,
    // strip the entity qualifier so `Order.amount` and `Order.customer.age` resolve
    // directly against the current row.
    let (active_entity, segments): (Option<&str>, &[String]) =
        if env.entity_name == Some(path.segments[0].as_str()) && path.segments.len() >= 2 {
            (env.entity_name, &path.segments[1..])
        } else {
            (env.entity_name, path.segments.as_slice())
        };

    if segments.len() == 1 {
        return env.row.get(&segments[0]).cloned().unwrap_or(Value::Null);
    }

    // Check if the first segment is a field on the current row (ref or map traversal).
    if let Some(first_val) = env.row.get(&segments[0]) {
        return traverse_value(
            first_val.clone(),
            active_entity,
            &segments[0],
            &segments[1..],
            env,
        );
    }

    // Cross-entity fallback: first segment is another entity name in `all_data`.
    if let Some(rows) = env.all_data.get(segments[0].as_str()) {
        if let Some(last_row) = rows.last() {
            if segments.len() == 2 {
                return last_row.get(&segments[1]).cloned().unwrap_or(Value::Null);
            }
            if let Some(start_val) = last_row.get(&segments[1]) {
                return traverse_value(
                    start_val.clone(),
                    Some(segments[0].as_str()),
                    &segments[1],
                    &segments[2..],
                    env,
                );
            }
        }
    }

    Value::Null
}

fn traverse_value<'a, 'b>(
    mut current: Value,
    mut current_entity: Option<&'a str>,
    mut current_field: &'b str,
    rest: &'b [String],
    env: &'a EvalEnv<'a>,
) -> Value {
    for (idx, seg) in rest.iter().enumerate() {
        match current {
            Value::Ref(target_entity, key_val) => {
                let join_col = lookup_ref_target_field(env.doc, current_entity, current_field);
                let Some(target_row) =
                    find_target_row(&target_entity, &key_val, join_col.as_deref(), env)
                else {
                    return Value::Null;
                };
                current = target_row.get(seg).cloned().unwrap_or(Value::Null);
                current_entity = env
                    .all_data
                    .get_key_value(target_entity.as_str())
                    .map(|(k, _)| k.as_str());
                current_field = seg.as_str();
            }
            Value::Map(pairs) => {
                current = pairs
                    .into_iter()
                    .find(|(k, _)| k == seg)
                    .map(|(_, v)| v)
                    .unwrap_or(Value::Null);
                current_entity = None;
                current_field = seg.as_str();
            }
            Value::List(items) => {
                let trailing = &rest[idx + 1..];
                let mut projected = Vec::with_capacity(items.len());
                for item in items {
                    let step = match item {
                        Value::Map(pairs) => pairs
                            .into_iter()
                            .find(|(k, _)| k == seg)
                            .map(|(_, v)| (v, None)),
                        Value::Ref(target_entity, key_val) => {
                            let join_col =
                                lookup_ref_target_field(env.doc, current_entity, current_field);
                            let next_ent = env
                                .all_data
                                .get_key_value(target_entity.as_str())
                                .map(|(k, _)| k.as_str());
                            find_target_row(&target_entity, &key_val, join_col.as_deref(), env)
                                .and_then(|r| r.get(seg).cloned())
                                .map(|v| (v, next_ent))
                        }
                        _ => None,
                    };
                    if let Some((val, next_ent)) = step {
                        let resolved = if trailing.is_empty() {
                            val
                        } else {
                            traverse_value(val, next_ent, seg.as_str(), trailing, env)
                        };
                        projected.push(resolved);
                    }
                }
                return Value::List(projected);
            }
            _ => return Value::Null,
        }
    }
    current
}

fn find_target_row<'a>(
    target_entity: &str,
    key_val: &Value,
    join_col: Option<&str>,
    env: &'a EvalEnv<'a>,
) -> Option<&'a IndexMap<String, Value>> {
    let rows = env.all_data.get(target_entity)?;
    let pk_field = env.pk_map.get(target_entity).map(String::as_str);

    for row in rows {
        let cell = if let Some(col) = join_col {
            row.get(col)
        } else if let Some(pk) = pk_field {
            row.get(pk).or_else(|| row.values().next())
        } else {
            row.values().next()
        };
        if let Some(v) = cell {
            if values_equal(v, key_val) {
                return Some(row);
            }
        }
    }
    None
}

fn lookup_ref_target_field(
    doc: Option<&DdlDocument>,
    entity_name: Option<&str>,
    field_name: &str,
) -> Option<String> {
    let doc = doc?;
    let entity = doc.entities.get(entity_name?)?;
    let field = entity.fields.get(field_name)?;
    extract_ref_target_field(&field.type_expr)
}

fn extract_ref_target_field(ty: &TypeExpr) -> Option<String> {
    match ty {
        TypeExpr::Reference(ref_ty) => match ref_ty {
            ReferenceType::BelongsTo { target_field, .. }
            | ReferenceType::SelfRef { target_field, .. }
            | ReferenceType::HasMany { target_field, .. }
            | ReferenceType::ManyToMany { target_field, .. } => target_field.clone(),
            ReferenceType::Polymorphic { .. } => None,
        },
        TypeExpr::Compound(CompoundType::Nullable(inner)) => extract_ref_target_field(inner),
        _ => None,
    }
}

fn literal_to_value(lit: &LiteralValue) -> Value {
    match lit {
        LiteralValue::String(s) => Value::String(s.clone()),
        LiteralValue::Int(n) => Value::Int(*n),
        LiteralValue::Float(f) => Value::Float(*f),
        LiteralValue::Bool(b) => Value::Bool(*b),
        LiteralValue::Null => Value::Null,
    }
}

fn is_numeric(val: &Value) -> bool {
    matches!(val, Value::Int(_) | Value::Float(_) | Value::Decimal(_))
}

fn to_decimal(val: &Value) -> Option<Decimal> {
    match unwrap_ref(val) {
        Value::Decimal(d) => Some(*d),
        Value::Int(n) => Some(Decimal::from(*n)),
        Value::Float(f) if f.is_finite() => Decimal::from_str(&format!("{f}")).ok(),
        _ => None,
    }
}

fn is_zero_value(val: &Value) -> bool {
    match unwrap_ref(val) {
        Value::Int(0) => true,
        Value::Float(f) => *f == 0.0,
        Value::Decimal(d) => d.is_zero(),
        _ => false,
    }
}

fn evaluate_binary_op(left: &Value, op: BinaryOp, right: &Value) -> Result<Value, DatjitError> {
    let l = unwrap_ref(left);
    let r = unwrap_ref(right);

    match op {
        BinaryOp::Add => {
            if matches!(l, Value::String(_)) || matches!(r, Value::String(_)) {
                return Ok(Value::String(format!(
                    "{}{}",
                    l.to_output_string(),
                    r.to_output_string()
                )));
            }
            numeric_op(
                l,
                r,
                |a, b| a.saturating_add(b),
                |a, b| a + b,
                |a, b| a.checked_add(b),
            )
        }
        BinaryOp::Sub => numeric_op(
            l,
            r,
            |a, b| a.saturating_sub(b),
            |a, b| a - b,
            |a, b| a.checked_sub(b),
        ),
        BinaryOp::Mul => numeric_op(
            l,
            r,
            |a, b| a.saturating_mul(b),
            |a, b| a * b,
            |a, b| a.checked_mul(b),
        ),
        BinaryOp::Div => {
            if is_zero_value(r) {
                return Err(DatjitError::Generation("division by zero".into()));
            }
            numeric_op(
                l,
                r,
                |a, b| a.saturating_div(b),
                |a, b| a / b,
                |a, b| a.checked_div(b),
            )
        }
        BinaryOp::Mod => {
            if is_zero_value(r) {
                return Err(DatjitError::Generation("modulo by zero".into()));
            }
            numeric_op(
                l,
                r,
                |a, b| a.checked_rem(b).unwrap_or(0),
                |a, b| a % b,
                |a, b| a.checked_rem(b),
            )
        }

        BinaryOp::Eq => Ok(Value::Bool(values_equal(l, r))),
        BinaryOp::Neq => Ok(Value::Bool(!values_equal(l, r))),
        BinaryOp::Lt => compare_op(l, r, |ord| ord == Ordering::Less),
        BinaryOp::Gt => compare_op(l, r, |ord| ord == Ordering::Greater),
        BinaryOp::Lte => compare_op(l, r, |ord| ord != Ordering::Greater),
        BinaryOp::Gte => compare_op(l, r, |ord| ord != Ordering::Less),

        BinaryOp::And => Ok(Value::Bool(is_truthy(l) && is_truthy(r))),
        BinaryOp::Or => Ok(Value::Bool(is_truthy(l) || is_truthy(r))),
    }
}

fn numeric_op(
    left: &Value,
    right: &Value,
    int_op: impl Fn(i64, i64) -> i64,
    float_op: impl Fn(f64, f64) -> f64,
    dec_op: impl Fn(Decimal, Decimal) -> Option<Decimal>,
) -> Result<Value, DatjitError> {
    if matches!(left, Value::Decimal(_)) || matches!(right, Value::Decimal(_)) {
        if let (Some(a), Some(b)) = (to_decimal(left), to_decimal(right)) {
            let res =
                dec_op(a, b).ok_or_else(|| DatjitError::Generation("decimal overflow".into()))?;
            return Ok(Value::Decimal(res));
        }
    }
    match (left, right) {
        (Value::Int(a), Value::Int(b)) => Ok(Value::Int(int_op(*a, *b))),
        (Value::Float(a), Value::Float(b)) => Ok(Value::Float(float_op(*a, *b))),
        (Value::Int(a), Value::Float(b)) => Ok(Value::Float(float_op(*a as f64, *b))),
        (Value::Float(a), Value::Int(b)) => Ok(Value::Float(float_op(*a, *b as f64))),
        _ => Err(DatjitError::Generation(format!(
            "cannot perform arithmetic on {left:?} and {right:?}"
        ))),
    }
}

fn compare_values(left: &Value, right: &Value) -> Result<Ordering, DatjitError> {
    let a = unwrap_ref(left);
    let b = unwrap_ref(right);

    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Ok(x.cmp(y)),
        (Value::Decimal(x), Value::Decimal(y)) => Ok(x.cmp(y)),
        (Value::Decimal(x), Value::Int(y)) => Ok(x.cmp(&Decimal::from(*y))),
        (Value::Int(x), Value::Decimal(y)) => Ok(Decimal::from(*x).cmp(y)),
        (x, y) if is_numeric(x) && is_numeric(y) => {
            let fx = x
                .as_f64()
                .ok_or_else(|| DatjitError::Generation(format!("cannot convert {x:?} to float")))?;
            let fy = y
                .as_f64()
                .ok_or_else(|| DatjitError::Generation(format!("cannot convert {y:?} to float")))?;
            fx.partial_cmp(&fy).ok_or_else(|| {
                DatjitError::Generation(format!("cannot compare NaN values: {x:?} and {y:?}"))
            })
        }
        (Value::Date(x), Value::Date(y)) => Ok(compare_temporal_str(x, y)),
        (Value::DateTime(x), Value::DateTime(y)) => Ok(compare_temporal_str(x, y)),
        (Value::Date(x), Value::DateTime(y)) | (Value::DateTime(x), Value::Date(y)) => {
            Ok(compare_temporal_str(x, y))
        }
        (Value::Date(x) | Value::DateTime(x), Value::String(y)) => Ok(compare_temporal_str(x, y)),
        (Value::String(x), Value::Date(y) | Value::DateTime(y)) => Ok(compare_temporal_str(x, y)),
        (Value::Time(x), Value::Time(y)) => Ok(x.cmp(y)),
        (Value::String(x), Value::String(y)) => Ok(x.cmp(y)),
        _ => Err(DatjitError::Generation(format!(
            "cannot compare {a:?} and {b:?}"
        ))),
    }
}

fn compare_temporal_str(a: &str, b: &str) -> Ordering {
    match (parse_datetime_utc(a), parse_datetime_utc(b)) {
        (Some(ta), Some(tb)) => ta.cmp(&tb),
        _ => a.cmp(b),
    }
}

fn compare_op(
    left: &Value,
    right: &Value,
    pred: impl Fn(Ordering) -> bool,
) -> Result<Value, DatjitError> {
    let ord = compare_values(left, right)?;
    Ok(Value::Bool(pred(ord)))
}

fn evaluate_unary_op(op: UnaryOp, val: &Value) -> Result<Value, DatjitError> {
    let v = unwrap_ref(val);
    match op {
        UnaryOp::Not => Ok(Value::Bool(!is_truthy(v))),
        UnaryOp::Neg => match v {
            Value::Int(n) => Ok(Value::Int(n.saturating_neg())),
            Value::Float(f) => Ok(Value::Float(-f)),
            Value::Decimal(d) => Ok(Value::Decimal(-*d)),
            _ => Err(DatjitError::Generation(format!("cannot negate {v:?}"))),
        },
    }
}

fn evaluate_function(
    name: &str,
    args: &[Expression],
    env: &EvalEnv<'_>,
) -> Result<Value, DatjitError> {
    match name {
        "concat" => {
            let mut out = String::new();
            for arg in args {
                let v = evaluate_expr(arg, env)?;
                out.push_str(&v.to_output_string());
            }
            Ok(Value::String(out))
        }

        "lower" => {
            let Some(first) = args.first() else {
                return Ok(Value::String(String::new()));
            };
            let v = evaluate_expr(first, env)?;
            Ok(Value::String(v.to_output_string().to_lowercase()))
        }

        "upper" => {
            let Some(first) = args.first() else {
                return Ok(Value::String(String::new()));
            };
            let v = evaluate_expr(first, env)?;
            Ok(Value::String(v.to_output_string().to_uppercase()))
        }

        "slugify" | "slug" => {
            let Some(first) = args.first() else {
                return Ok(Value::String(String::new()));
            };
            let v = evaluate_expr(first, env)?;
            Ok(Value::String(slugify(&v.to_output_string())))
        }

        "len" => {
            let Some(first) = args.first() else {
                return Ok(Value::Int(0));
            };
            let v = evaluate_expr(first, env)?;
            let n = match unwrap_ref(&v) {
                Value::String(s) => s.chars().count(),
                Value::List(items) => items.len(),
                Value::Map(pairs) => pairs.len(),
                Value::Tuple(items) => items.len(),
                Value::Bytes(bytes) => bytes.len(),
                Value::Null => 0,
                other => other.to_output_string().chars().count(),
            };
            Ok(Value::Int(n as i64))
        }

        "round" => {
            let Some(first) = args.first() else {
                return Ok(Value::Float(0.0));
            };
            let val = evaluate_expr(first, env)?;
            let decimals = if let Some(second) = args.get(1) {
                evaluate_expr(second, env)?.as_i64().unwrap_or(0)
            } else {
                0
            };
            match unwrap_ref(&val) {
                Value::Decimal(d) => {
                    let dp = decimals.clamp(0, 28) as u32;
                    Ok(Value::Decimal(d.round_dp(dp)))
                }
                other => match other.as_f64() {
                    Some(f) => {
                        let factor = 10f64.powi(decimals.clamp(-15, 15) as i32);
                        Ok(Value::Float((f * factor).round() / factor))
                    }
                    None => Ok(val),
                },
            }
        }

        "abs" => {
            let Some(first) = args.first() else {
                return Ok(Value::Int(0));
            };
            let val = evaluate_expr(first, env)?;
            match unwrap_ref(&val) {
                Value::Int(n) => Ok(Value::Int(n.saturating_abs())),
                Value::Float(f) => Ok(Value::Float(f.abs())),
                Value::Decimal(d) => Ok(Value::Decimal(d.abs())),
                other => Err(DatjitError::Generation(format!(
                    "abs() expects a numeric value, got {other:?}"
                ))),
            }
        }

        "min" => eval_min_max(args, env, true),
        "max" => eval_min_max(args, env, false),

        "coalesce" => {
            for arg in args {
                let v = evaluate_expr(arg, env)?;
                if !v.is_null() {
                    return Ok(v);
                }
            }
            Ok(Value::Null)
        }

        "now" => Ok(Value::DateTime(
            env.now.format("%Y-%m-%dT%H:%M:%S").to_string(),
        )),

        "years_since" => {
            let Some(first) = args.first() else {
                return Ok(Value::Int(0));
            };
            let val = evaluate_expr(first, env)?;
            let years = compute_years_since(&val.to_output_string(), env.now);
            Ok(Value::Int(years))
        }

        "days_between" => {
            if args.len() < 2 {
                return Ok(Value::Int(0));
            }
            let a = evaluate_expr(&args[0], env)?;
            let b = evaluate_expr(&args[1], env)?;
            let days = compute_days_between(&a.to_output_string(), &b.to_output_string());
            Ok(Value::Int(days))
        }

        "add_days" => {
            if args.len() < 2 {
                return Ok(Value::Null);
            }
            let base = evaluate_expr(&args[0], env)?;
            let delta = evaluate_expr(&args[1], env)?;
            let days = delta
                .as_i64()
                .or_else(|| delta.as_f64().map(|f| f.round() as i64))
                .unwrap_or(0);
            Ok(add_days_to_value(&base, days))
        }

        "date_diff" => {
            if args.len() < 2 {
                return Ok(Value::Int(0));
            }
            let a = evaluate_expr(&args[0], env)?;
            let b = evaluate_expr(&args[1], env)?;
            let days = compute_date_diff(&a.to_output_string(), &b.to_output_string());
            Ok(Value::Int(days))
        }

        "sum" => {
            let vals = resolve_collection(args, env)?;
            if vals.is_empty() {
                return Ok(Value::Int(0));
            }
            if vals.iter().all(|v| matches!(unwrap_ref(v), Value::Int(_))) {
                let s: i64 = vals
                    .iter()
                    .filter_map(|v| unwrap_ref(v).as_i64())
                    .fold(0i64, i64::saturating_add);
                return Ok(Value::Int(s));
            }
            if vals
                .iter()
                .any(|v| matches!(unwrap_ref(v), Value::Decimal(_)))
                && vals.iter().all(|v| to_decimal(v).is_some())
            {
                let s = vals
                    .iter()
                    .filter_map(to_decimal)
                    .try_fold(Decimal::ZERO, |acc, d| acc.checked_add(d))
                    .ok_or_else(|| DatjitError::Generation("decimal overflow".into()))?;
                return Ok(Value::Decimal(s));
            }
            let s: f64 = vals.iter().filter_map(|v| unwrap_ref(v).as_f64()).sum();
            Ok(Value::Float(s))
        }

        "avg" => {
            let vals = resolve_collection(args, env)?;
            let nums: Vec<f64> = vals.iter().filter_map(|v| unwrap_ref(v).as_f64()).collect();
            if nums.is_empty() {
                Ok(Value::Float(0.0))
            } else {
                Ok(Value::Float(nums.iter().sum::<f64>() / nums.len() as f64))
            }
        }

        "count" => {
            let Some(first) = args.first() else {
                return Ok(Value::Int(0));
            };
            if let Expression::FieldRef(path) = first {
                if path.segments.len() == 2 && env.entity_name == Some(path.segments[0].as_str()) {
                    if let Some(val) = env.row.get(&path.segments[1]) {
                        return Ok(Value::Int(count_single_value(val)));
                    }
                }
                if path.segments.len() == 1 {
                    if let Some(rows) = env.all_data.get(path.segments[0].as_str()) {
                        return Ok(Value::Int(rows.len() as i64));
                    }
                } else if path.segments.len() == 2 {
                    if let Some(rows) = env.all_data.get(path.segments[0].as_str()) {
                        let c = rows
                            .iter()
                            .filter(|r| r.contains_key(&path.segments[1]))
                            .count();
                        return Ok(Value::Int(c as i64));
                    }
                }
            }
            let val = evaluate_expr(first, env)?;
            Ok(Value::Int(count_single_value(&val)))
        }

        "all_equal" => {
            if args.is_empty() {
                return Ok(Value::Bool(true));
            }
            if args.len() > 1 {
                let mut evaluated = Vec::with_capacity(args.len());
                for arg in args {
                    evaluated.push(evaluate_expr(arg, env)?);
                }
                let first = &evaluated[0];
                return Ok(Value::Bool(
                    evaluated.iter().all(|v| values_equal(v, first)),
                ));
            }
            let val = evaluate_expr(&args[0], env)?;
            match unwrap_ref(&val) {
                Value::List(items) => {
                    if items.is_empty() {
                        Ok(Value::Bool(true))
                    } else {
                        let first = &items[0];
                        Ok(Value::Bool(items.iter().all(|v| values_equal(v, first))))
                    }
                }
                _ => Ok(Value::Bool(true)),
            }
        }

        "if" => {
            if args.len() < 3 {
                return Err(DatjitError::Generation(
                    "if() requires 3 arguments: condition, then, else".into(),
                ));
            }
            let cond = evaluate_expr(&args[0], env)?;
            if is_truthy(&cond) {
                evaluate_expr(&args[1], env)
            } else {
                evaluate_expr(&args[2], env)
            }
        }

        "starts_with" => {
            if args.len() < 2 {
                return Err(DatjitError::Generation(
                    "starts_with() requires 2 arguments".into(),
                ));
            }
            let val = evaluate_expr(&args[0], env)?;
            let prefix = evaluate_expr(&args[1], env)?;
            Ok(Value::Bool(
                val.to_output_string()
                    .starts_with(&prefix.to_output_string()),
            ))
        }

        "ends_with" => {
            if args.len() < 2 {
                return Err(DatjitError::Generation(
                    "ends_with() requires 2 arguments".into(),
                ));
            }
            let val = evaluate_expr(&args[0], env)?;
            let suffix = evaluate_expr(&args[1], env)?;
            Ok(Value::Bool(
                val.to_output_string().ends_with(&suffix.to_output_string()),
            ))
        }

        _ => Err(DatjitError::Generation(format!("unknown function: {name}"))),
    }
}

fn eval_min_max(
    args: &[Expression],
    env: &EvalEnv<'_>,
    is_min: bool,
) -> Result<Value, DatjitError> {
    let vals = if args.len() > 1 {
        let mut out = Vec::with_capacity(args.len());
        for arg in args {
            out.push(evaluate_expr(arg, env)?);
        }
        out
    } else {
        resolve_collection(args, env)?
    };

    let mut best: Option<Value> = None;
    for val in vals {
        if val.is_null() {
            continue;
        }
        match &best {
            None => best = Some(val),
            Some(cur) => {
                if let Ok(ord) = compare_values(&val, cur) {
                    let take = if is_min {
                        ord == Ordering::Less
                    } else {
                        ord == Ordering::Greater
                    };
                    if take {
                        best = Some(val);
                    }
                }
            }
        }
    }
    Ok(best.unwrap_or(Value::Null))
}

/// Resolve an aggregate function's argument list to a flat slice of [`Value`]s.
fn resolve_collection(args: &[Expression], env: &EvalEnv<'_>) -> Result<Vec<Value>, DatjitError> {
    let Some(first) = args.first() else {
        return Ok(Vec::new());
    };

    if let Expression::FieldRef(path) = first {
        if path.segments.len() == 2 {
            // Active-row field takes precedence over prior rows in `all_data`.
            if env.entity_name == Some(path.segments[0].as_str()) {
                if let Some(val) = env.row.get(&path.segments[1]) {
                    return Ok(match val {
                        Value::List(items) => items.clone(),
                        other => vec![other.clone()],
                    });
                }
            }
            let entity_name = &path.segments[0];
            let field_name = &path.segments[1];
            if let Some(rows) = env.all_data.get(entity_name.as_str()) {
                return Ok(rows
                    .iter()
                    .filter_map(|r| r.get(field_name).cloned())
                    .collect());
            }
        }
    }

    let val = evaluate_expr(first, env)?;
    match val {
        Value::List(items) => Ok(items),
        other => Ok(vec![other]),
    }
}

fn count_single_value(val: &Value) -> i64 {
    match unwrap_ref(val) {
        Value::List(items) => items.len() as i64,
        Value::Null => 0,
        _ => 1,
    }
}

/// Unicode-aware slugification: lowercases text, preserves Unicode letters &
/// digits, and collapses runs of separators into a single `-`.
pub fn slugify(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_dash = true;
    for ch in s.to_lowercase().chars() {
        if ch.is_alphanumeric() {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

/// Parse an ISO date or datetime string into a UTC [`DateTime`].
pub fn parse_datetime_utc(raw: &str) -> Option<DateTime<Utc>> {
    let s = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S") {
        return Some(ndt.and_utc());
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f") {
        return Some(ndt.and_utc());
    }
    if let Ok(nd) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return nd.and_hms_opt(0, 0, 0).map(|ndt| ndt.and_utc());
    }
    if s.len() >= 10 {
        if let Some(prefix) = s.get(..10) {
            if let Ok(nd) = NaiveDate::parse_from_str(prefix, "%Y-%m-%d") {
                return nd.and_hms_opt(0, 0, 0).map(|ndt| ndt.and_utc());
            }
        }
    }
    None
}

fn parse_naive_date(raw: &str) -> Option<NaiveDate> {
    let s = raw.trim();
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Some(d);
    }
    if let Some(dt) = parse_datetime_utc(s) {
        return Some(dt.date_naive());
    }
    None
}

fn compute_years_since(date_str: &str, now: DateTime<Utc>) -> i64 {
    let Some(d) = parse_naive_date(date_str) else {
        return 0;
    };
    let today = now.date_naive();
    let mut years = i64::from(today.year() - d.year());
    if today.month() < d.month() || (today.month() == d.month() && today.day() < d.day()) {
        years -= 1;
    }
    years.max(0)
}

fn compute_days_between(a: &str, b: &str) -> i64 {
    match (parse_naive_date(a), parse_naive_date(b)) {
        (Some(da), Some(db)) => (db - da).num_days().abs(),
        _ => 0,
    }
}

/// Signed whole-day difference `a - b` (positive when `a` is later than `b`).
fn compute_date_diff(a: &str, b: &str) -> i64 {
    match (parse_datetime_utc(a), parse_datetime_utc(b)) {
        (Some(ta), Some(tb)) => {
            let secs = (ta - tb).num_seconds() as f64;
            let days = secs / 86_400.0;
            if days < 0.0 {
                -((-days + 0.5) as i64)
            } else {
                (days + 0.5) as i64
            }
        }
        _ => 0,
    }
}

fn add_days_to_value(base: &Value, days: i64) -> Value {
    let Some(delta) = Duration::try_days(days) else {
        return Value::Null;
    };
    let inner = unwrap_ref(base);
    match inner {
        Value::Date(s) => parse_naive_date(s)
            .and_then(|d| d.checked_add_signed(delta))
            .map(|d| Value::Date(d.format("%Y-%m-%d").to_string()))
            .unwrap_or(Value::Null),
        Value::DateTime(s) => parse_datetime_utc(s)
            .and_then(|dt| dt.checked_add_signed(delta))
            .map(|shifted| {
                if s.ends_with('Z') || s.contains('+') {
                    Value::DateTime(shifted.to_rfc3339())
                } else {
                    Value::DateTime(shifted.format("%Y-%m-%dT%H:%M:%S").to_string())
                }
            })
            .unwrap_or(Value::Null),
        Value::String(s) => {
            if let Ok(d) = NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d") {
                d.checked_add_signed(delta)
                    .map(|shifted| Value::Date(shifted.format("%Y-%m-%d").to_string()))
                    .unwrap_or(Value::Null)
            } else if let Some(dt) = parse_datetime_utc(s) {
                dt.checked_add_signed(delta)
                    .map(|shifted| Value::DateTime(shifted.format("%Y-%m-%dT%H:%M:%S").to_string()))
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            }
        }
        _ => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use datjit_core::ports::{Clock, FixedClock};

    fn test_env<'a>(
        entity: Option<&'a str>,
        row: &'a IndexMap<String, Value>,
        all: &'a IndexMap<String, Vec<IndexMap<String, Value>>>,
        pk: &'a IndexMap<String, String>,
    ) -> EvalEnv<'a> {
        EvalEnv {
            entity_name: entity,
            row,
            all_data: all,
            pk_map: pk,
            doc: None,
            now: FixedClock::default().now(),
        }
    }

    #[test]
    fn test_all_18_functions_and_operators() {
        let mut row = IndexMap::new();
        row.insert("name".into(), Value::String("Café Crème!".into()));
        row.insert("qty".into(), Value::Int(4));
        row.insert("price".into(), Value::Decimal(Decimal::new(1250, 2)));
        row.insert("neg".into(), Value::Int(-7));
        row.insert("opt".into(), Value::Null);
        row.insert("start".into(), Value::Date("2026-01-10".into()));
        row.insert("end".into(), Value::Date("2026-01-15".into()));
        row.insert("dob".into(), Value::Date("2000-01-15".into()));
        row.insert("status".into(), Value::String("active".into()));

        let all = IndexMap::new();
        let pk = IndexMap::new();
        let env = test_env(Some("Order"), &row, &all, &pk);

        assert_eq!(
            eval_rule_str(r#"concat("hi ", "there")"#, &env).unwrap(),
            Value::String("hi there".into())
        );
        assert_eq!(
            eval_rule_str(r#""Item: " + qty"#, &env).unwrap(),
            Value::String("Item: 4".into())
        );
        assert_eq!(
            eval_rule_str("lower(name)", &env).unwrap(),
            Value::String("café crème!".into())
        );
        assert_eq!(
            eval_rule_str("upper(name)", &env).unwrap(),
            Value::String("CAFÉ CRÈME!".into())
        );
        assert_eq!(
            eval_rule_str("slugify(name)", &env).unwrap(),
            Value::String("café-crème".into())
        );
        assert_eq!(eval_rule_str("len(name)", &env).unwrap(), Value::Int(11));
        assert_eq!(
            eval_rule_str("round(price, 1)", &env).unwrap(),
            Value::Decimal(Decimal::new(125, 1))
        );
        assert_eq!(eval_rule_str("abs(neg)", &env).unwrap(), Value::Int(7));
        assert_eq!(eval_rule_str("min(qty, 10)", &env).unwrap(), Value::Int(4));
        assert_eq!(eval_rule_str("max(qty, 10)", &env).unwrap(), Value::Int(10));
        assert_eq!(
            eval_rule_str(r#"coalesce(opt, "fallback")"#, &env).unwrap(),
            Value::String("fallback".into())
        );
        assert_eq!(
            eval_rule_str("now()", &env).unwrap(),
            Value::DateTime("2026-01-15T10:30:00".into())
        );
        assert_eq!(
            eval_rule_str("years_since(dob)", &env).unwrap(),
            Value::Int(26)
        );
        assert_eq!(
            eval_rule_str("days_between(end, start)", &env).unwrap(),
            Value::Int(5)
        );
        assert_eq!(
            eval_rule_str("add_days(start, 5)", &env).unwrap(),
            Value::Date("2026-01-15".into())
        );
        assert_eq!(
            eval_rule_str("date_diff(end, start)", &env).unwrap(),
            Value::Int(5)
        );
        assert_eq!(
            eval_rule_str("date_diff(start, end)", &env).unwrap(),
            Value::Int(-5)
        );
        // Decimal arithmetic & cross-kind numeric equality
        assert_eq!(
            eval_rule_str("qty * price", &env).unwrap(),
            Value::Decimal(Decimal::new(5000, 2))
        );
        assert_eq!(
            eval_rule_str("qty * price == 50", &env).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            eval_rule_str("qty * price == 50.0", &env).unwrap(),
            Value::Bool(true)
        );
        // `in [...]`
        assert_eq!(
            eval_rule_str(r#"status in ["active", "pending"]"#, &env).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            eval_rule_str(r#"status in ["closed", "archived"]"#, &env).unwrap(),
            Value::Bool(false)
        );
        // all_equal
        assert_eq!(
            eval_rule_str("all_equal([1, 1.0])", &env).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            eval_rule_str("all_equal([1, 2])", &env).unwrap(),
            Value::Bool(false)
        );
    }

    #[test]
    fn test_ref_dot_traversal_uses_pk_map() {
        let mut user_row = IndexMap::new();
        // Put non-PK field FIRST to prove positional fallback is NOT used when pk_map is set!
        user_row.insert("name".into(), Value::String("Ada Lovelace".into()));
        user_row.insert("user_id".into(), Value::Int(42));

        let mut all = IndexMap::new();
        all.insert("User".into(), vec![user_row]);

        let mut pk_map = IndexMap::new();
        pk_map.insert("User".into(), "user_id".into());

        let mut order_row = IndexMap::new();
        order_row.insert(
            "owner".into(),
            Value::Ref("User".into(), Box::new(Value::Int(42))),
        );

        let env = test_env(Some("Order"), &order_row, &all, &pk_map);
        assert_eq!(
            eval_rule_str("owner.name", &env).unwrap(),
            Value::String("Ada Lovelace".into())
        );
        assert_eq!(
            eval_rule_str("Order.owner.name", &env).unwrap(),
            Value::String("Ada Lovelace".into())
        );
    }

    #[test]
    fn test_short_circuit_and_or_with_null() {
        let mut row = IndexMap::new();
        row.insert("x".into(), Value::Null);
        let all = IndexMap::new();
        let pk = IndexMap::new();
        let env = test_env(Some("Item"), &row, &all, &pk);

        // Should NOT error comparing Null > 0 because `and` short-circuits
        assert_eq!(
            eval_rule_str("x != null and x > 0", &env).unwrap(),
            Value::Bool(false)
        );
        // `if x != null then x > 0` -> `not (x != null) or (x > 0)` short-circuits to true
        assert_eq!(
            eval_rule_str("if x != null then x > 0", &env).unwrap(),
            Value::Bool(true)
        );
    }

    #[test]
    fn test_arithmetic_edge_cases_and_errors() {
        let mut row = IndexMap::new();
        row.insert("min_i64".into(), Value::Int(i64::MIN));
        row.insert("huge_dec".into(), Value::Decimal(Decimal::MAX));
        row.insert("d".into(), Value::Date("2026-01-15".into()));
        row.insert(
            "ts_z".into(),
            Value::DateTime("2026-01-15T10:30:00Z".into()),
        );
        row.insert(
            "ts_naive".into(),
            Value::DateTime("2026-01-15T10:30:00".into()),
        );
        row.insert("s".into(), Value::String("hello_world".into()));
        let all = IndexMap::new();
        let pk = IndexMap::new();
        let env = test_env(Some("E"), &row, &all, &pk);

        // Division and modulo by zero return explicit errors
        assert!(eval_rule_str("10 / 0", &env).is_err());
        assert!(eval_rule_str("10 % 0", &env).is_err());
        // i64::MIN / -1 and i64::MIN % -1 do NOT panic
        assert_eq!(
            eval_rule_str("min_i64 / -1", &env).unwrap(),
            Value::Int(i64::MAX)
        );
        assert_eq!(eval_rule_str("min_i64 % -1", &env).unwrap(), Value::Int(0));
        // Decimal overflow returns explicit error rather than panicking
        assert!(eval_rule_str("huge_dec + huge_dec", &env).is_err());
        assert!(eval_rule_str("huge_dec * 2", &env).is_err());
        // Extreme add_days does not panic
        assert_eq!(
            eval_rule_str("add_days(d, 99999999999999)", &env).unwrap(),
            Value::Null
        );
        // UTC vs naive DateTime equality
        assert_eq!(
            eval_rule_str("ts_z == ts_naive", &env).unwrap(),
            Value::Bool(true)
        );
        // Unary not / neg, if(), starts_with(), ends_with(), unknown fn
        assert_eq!(eval_rule_str("not false", &env).unwrap(), Value::Bool(true));
        assert_eq!(eval_rule_str("-5", &env).unwrap(), Value::Int(-5));
        assert_eq!(
            eval_rule_str(r#"if(true, "yes", "no")"#, &env).unwrap(),
            Value::String("yes".into())
        );
        assert_eq!(
            eval_rule_str(r#"starts_with(s, "hello")"#, &env).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            eval_rule_str(r#"ends_with(s, "world")"#, &env).unwrap(),
            Value::Bool(true)
        );
        assert!(eval_rule_str("no_such_fn(1)", &env).is_err());
    }

    #[test]
    fn test_count_and_sum_active_row_list_beats_all_data() {
        let mut prior = Vec::new();
        for _ in 0..5 {
            let mut r = IndexMap::new();
            r.insert("tags".into(), Value::List(vec![Value::String("a".into())]));
            r.insert("scores".into(), Value::List(vec![Value::Int(100)]));
            prior.push(r);
        }
        let mut all = IndexMap::new();
        all.insert("Post".into(), prior);

        let mut active_row = IndexMap::new();
        active_row.insert(
            "tags".into(),
            Value::List(vec![Value::String("x".into()), Value::String("y".into())]),
        );
        active_row.insert(
            "scores".into(),
            Value::List(vec![Value::Int(10), Value::Int(20), Value::Int(30)]),
        );
        let pk = IndexMap::new();
        let env = test_env(Some("Post"), &active_row, &all, &pk);

        assert_eq!(
            eval_rule_str("count(Post.tags)", &env).unwrap(),
            Value::Int(2)
        );
        assert_eq!(
            eval_rule_str("sum(Post.scores)", &env).unwrap(),
            Value::Int(60)
        );
    }

    #[test]
    fn test_multi_segment_list_traversal() {
        let mut u1 = IndexMap::new();
        u1.insert("id".into(), Value::Int(1));
        u1.insert("name".into(), Value::String("Ada".into()));
        let mut u2 = IndexMap::new();
        u2.insert("id".into(), Value::Int(2));
        u2.insert("name".into(), Value::String("Grace".into()));

        let mut all = IndexMap::new();
        all.insert("User".into(), vec![u1, u2]);

        let mut pk = IndexMap::new();
        pk.insert("User".into(), "id".into());

        let mut row = IndexMap::new();
        row.insert(
            "entries".into(),
            Value::List(vec![
                Value::Map(vec![(
                    "user".into(),
                    Value::Ref("User".into(), Box::new(Value::Int(1))),
                )]),
                Value::Map(vec![(
                    "user".into(),
                    Value::Ref("User".into(), Box::new(Value::Int(2))),
                )]),
            ]),
        );

        let env = test_env(Some("Report"), &row, &all, &pk);
        assert_eq!(
            eval_rule_str("entries.user.name", &env).unwrap(),
            Value::List(vec![
                Value::String("Ada".into()),
                Value::String("Grace".into()),
            ])
        );
    }

    #[test]
    fn test_sum_decimal_overflow_returns_error() {
        let mut row = IndexMap::new();
        row.insert(
            "amounts".into(),
            Value::List(vec![
                Value::Decimal(Decimal::MAX),
                Value::Decimal(Decimal::MAX),
            ]),
        );
        let all = IndexMap::new();
        let pk = IndexMap::new();
        let env = test_env(Some("Ledger"), &row, &all, &pk);
        assert!(eval_rule_str("sum(amounts)", &env).is_err());
    }
}
