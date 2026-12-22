//! Unified expression & rule evaluator for `@derived`, `@compute`, `@default_chain`,
//! and `rules:` expressions parsed via [`datjit_core::expr::parse_expr`].

use std::cmp::Ordering;
use std::str::FromStr;

use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use indexmap::IndexMap;
use rust_decimal::{Decimal, RoundingStrategy};

use datjit_core::error::DatjitError;
use datjit_core::model::decorator::{BinaryOp, Expression, FieldPath, LiteralValue, UnaryOp};
use datjit_core::model::DdlDocument;
use datjit_core::types::{CompoundType, PrimitiveType, ReferenceType, TypeExpr};
use datjit_core::value::{decimal_to_f64, Value};

use crate::decorator_apply::{coerce_to_type, parse_time_of_day};
use crate::interval::{semantic_number, SemanticNumber};
use crate::passes::aggregates::{Aggregate, Aggregates, Start};
use crate::passes::key_index::KeyIndexes;
use crate::passes::parse_temporal_utc;
use crate::tables::Tables;
use crate::work::{text_steps, Work};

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
    /// Key indexes over `all_data`; without them, references are followed by scanning.
    pub key_indexes: Option<&'a KeyIndexes>,
    /// Aggregates over `all_data` computed before.
    pub aggregates: Option<&'a Aggregates>,
    /// Counter of the work done, if it is limited.
    pub work: Option<&'a Work>,
    /// Whether arithmetic goes on with floats when a number is too large for a decimal, as
    /// boundary values are.
    pub widens: bool,
    /// Tables over the lists in the schema.
    pub(crate) tables: Option<&'a Tables<'a>>,
}

/// What evaluating an expression costs, apart from the expressions in it, the paths it follows
/// and the functions it calls.
const GLANCES_PER_EXPRESSION: usize = 2;

impl EvalEnv<'_> {
    /// Count `steps`. Returns `false` once there are too many.
    fn count_steps(&self, steps: usize) -> bool {
        self.work.is_none_or(|work| work.add(steps))
    }

    /// Count `items` that are only looked at. Fails once there was too much work.
    fn glance(&self, items: usize) -> Result<(), DatjitError> {
        match self.work {
            Some(work) if !work.glance(items) => work.check(),
            _ => Ok(()),
        }
    }
}

/// Evaluate a parsed [`Expression`] in the given [`EvalEnv`].
pub fn evaluate_expr(expr: &Expression, env: &EvalEnv<'_>) -> Result<Value, DatjitError> {
    env.glance(GLANCES_PER_EXPRESSION)?;
    let value = evaluate(expr, env)?;
    // The text that a path leads to was counted before it was copied.
    if let (Value::String(text), false) = (&value, matches!(expr, Expression::FieldRef(_))) {
        env.count_steps(text_steps(text.len()));
        env.work.map_or(Ok(()), Work::check)?;
    }
    Ok(value)
}

fn evaluate(expr: &Expression, env: &EvalEnv<'_>) -> Result<Value, DatjitError> {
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
            BinaryOp::Eq | BinaryOp::Neq => {
                let lval = evaluate_expr(left, env)?;
                let rval = evaluate_expr(right, env)?;
                let equal = operands_equal((left, &lval), (right, &rval), env);
                Ok(Value::Bool(equal == matches!(op, BinaryOp::Eq)))
            }
            BinaryOp::Lt | BinaryOp::Gt | BinaryOp::Lte | BinaryOp::Gte => {
                let lval = evaluate_expr(left, env)?;
                let rval = evaluate_expr(right, env)?;
                let mut order = compare_values(&lval, &rval)?;
                if order != Ordering::Equal && operands_equal((left, &lval), (right, &rval), env) {
                    order = Ordering::Equal;
                }
                Ok(Value::Bool(order_satisfies(*op, order)))
            }
            _ => {
                let lval = evaluate_expr(left, env)?;
                let rval = evaluate_expr(right, env)?;
                evaluate_binary_op(&lval, *op, &rval, env.widens)
            }
        },

        Expression::UnaryOp { op, operand } => {
            let val = evaluate_expr(operand, env)?;
            evaluate_unary_op(*op, &val)
        }

        Expression::FunctionCall { name, args } => {
            env.count_steps(1);
            let value = evaluate_function(name, args, env);
            env.work.map_or(Ok(()), Work::check)?;
            value
        }

        Expression::InList { value, list } => {
            let val = evaluate_expr(value, env)?;
            if let Some(found) = env.tables.and_then(|tables| tables.is_listed(&val, list)) {
                return Ok(Value::Bool(found));
            }
            for item in list {
                let item_val = evaluate_expr(item, env)?;
                if operands_equal((value, &val), (item, &item_val), env) {
                    return Ok(Value::Bool(true));
                }
            }
            Ok(Value::Bool(false))
        }
    }
}

/// The value of a literal, which may have a sign; `None` for other expressions.
pub(crate) fn evaluate_constant(expr: &Expression) -> Option<Value> {
    match expr {
        Expression::Literal(literal) => Some(literal_to_value(literal)),
        Expression::UnaryOp {
            op: UnaryOp::Neg,
            operand,
        } => evaluate_unary_op(UnaryOp::Neg, &evaluate_constant(operand)?).ok(),
        _ => None,
    }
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
    val.unwrap_ref()
}

/// Whether two operands of a comparison are equal.
///
/// A field with a declared number of decimals holds a rounded value, so a computed operand is
/// first converted to the type of the field, as it is when the field is written. Two computed
/// floats are equal if they only differ by the rounding error of the arithmetic.
fn operands_equal(
    left: (&Expression, &Value),
    right: (&Expression, &Value),
    env: &EvalEnv<'_>,
) -> bool {
    if values_equal(left.1, right.1) {
        return true;
    }
    if !is_numeric(unwrap_ref(left.1)) || !is_numeric(unwrap_ref(right.1)) {
        return false;
    }
    let scaled = |stored: (&Expression, &Value), computed: (&Expression, &Value)| {
        let Expression::FieldRef(path) = stored.0 else {
            return false;
        };
        is_computed(computed.0)
            && declared_type(path, env)
                .filter(|ty| has_scale(ty))
                .zip(env.doc)
                .and_then(|(ty, doc)| coerce_to_type(unwrap_ref(computed.1).clone(), ty, doc).ok())
                .is_some_and(|rounded| values_equal(stored.1, &rounded))
    };
    if scaled(left, right) || scaled(right, left) {
        return true;
    }
    match (unwrap_ref(left.1), unwrap_ref(right.1)) {
        (Value::Float(a), Value::Float(b)) if is_computed(left.0) && is_computed(right.0) => {
            format!("{a:.14e}") == format!("{b:.14e}")
        }
        _ => false,
    }
}

/// Whether `expr` is arithmetic or a function call rather than a field or a literal.
fn is_computed(expr: &Expression) -> bool {
    match expr {
        Expression::BinaryOp { .. } | Expression::FunctionCall { .. } => true,
        Expression::UnaryOp { operand, .. } => is_computed(operand),
        _ => false,
    }
}

fn has_scale(ty: &TypeExpr) -> bool {
    match ty.unwrap_nullable() {
        TypeExpr::Primitive(PrimitiveType::Decimal(..)) => true,
        TypeExpr::Semantic(st) => matches!(semantic_number(st), Some(SemanticNumber::Money { .. })),
        _ => false,
    }
}

/// The type of the field that `path` leads to.
fn declared_type<'a>(path: &FieldPath, env: &EvalEnv<'a>) -> Option<&'a TypeExpr> {
    let doc = env.doc?;
    let (first, rest) = path.segments.split_first()?;
    let active = env.entity_name.and_then(|name| doc.entities.get(name));
    let (mut fields, mut segments) = match active {
        Some(entity) if env.entity_name != Some(first) || rest.is_empty() => {
            match entity.fields.contains_key(first) {
                true => (&entity.fields, path.segments.as_slice()),
                false => (&doc.entities.get(first)?.fields, rest),
            }
        }
        Some(entity) => (&entity.fields, rest),
        None => (&doc.entities.get(first)?.fields, rest),
    };
    let mut owner = active.map(|entity| entity.name.as_str());
    loop {
        let (name, rest) = segments.split_first()?;
        let ty = fields.get(name)?.type_expr.unwrap_nullable();
        if rest.is_empty() {
            return Some(ty);
        }
        segments = rest;
        fields = match ty {
            TypeExpr::Named(name) => &doc.types.get(name)?.fields,
            TypeExpr::Reference(ReferenceType::BelongsTo { target, .. }) if target != "self" => {
                owner = Some(target);
                &doc.entities.get(target)?.fields
            }
            TypeExpr::Reference(
                ReferenceType::BelongsTo { .. } | ReferenceType::SelfRef { .. },
            ) => &doc.entities.get(owner?)?.fields,
            _ => return None,
        };
    }
}

/// Compare two runtime values for equality, supporting cross-kind numeric
/// comparisons (`Int`/`Float`/`Decimal`) and transparent `Value::Ref` unwrapping.
pub fn values_equal(left: &Value, right: &Value) -> bool {
    let a = unwrap_ref(left);
    let b = unwrap_ref(right);

    if matches!(a, Value::Null) || matches!(b, Value::Null) {
        return matches!(a, Value::Null) && matches!(b, Value::Null);
    }

    match (order(a, b), a.as_str(), b.as_str()) {
        (Some(order), ..) => order.is_eq(),
        (None, Some(x), Some(y)) => x == y,
        (None, ..) => !is_numeric(a) && a == b,
    }
}

/// Resolve a dotted [`FieldPath`] against the current row and generated dataset.
///
/// Supports:
/// - Bare field names: `field`
/// - `seq`, the 1-based number of the row being generated, unless a field has that name
/// - Current-entity-qualified paths: `Entity.field` and `Entity.ref.col`
/// - Single- and multi-hop reference traversal: `project.key`, `policy.agent.license_number`
/// - Embedded reusable type maps: `billing_address.city`
/// - Cross-entity lookup (last row fallback when referencing another entity directly)
pub fn resolve_field_path(path: &FieldPath, env: &EvalEnv<'_>) -> Value {
    if is_row_number(path, env) {
        return row_number(env);
    }
    locate(path, env).to_value(env)
}

/// The segments of `path` without the name of the active entity in front, so that
/// `Order.amount` and `Order.customer.age` resolve directly against the current row.
fn own_segments<'p>(path: &'p FieldPath, env: &EvalEnv<'_>) -> &'p [String] {
    match path.segments.as_slice() {
        [first, rest @ ..] if env.entity_name == Some(first) && !rest.is_empty() => rest,
        all => all,
    }
}

fn is_row_number(path: &FieldPath, env: &EvalEnv<'_>) -> bool {
    own_segments(path, env) == [ROW_NUMBER] && !env.row.contains_key(ROW_NUMBER)
}

/// Where a path leads, without copying anything.
struct Located<'a, 'p> {
    end: End<'a, 'p>,
    /// The last row that the path passed through after its own, and the path from there on.
    last_row: Option<(Start<'a>, &'p [String])>,
}

enum End<'a, 'p> {
    Value(&'a Value),
    /// A list, to each item of which the rest of the path applies.
    Items {
        items: &'a [Value],
        /// The field that holds the list, with its entity.
        entity: Option<&'a str>,
        field: &'p str,
        rest: &'p [String],
    },
}

/// Follow `path` from the current row, or from the last row of another entity.
fn locate<'a, 'p>(path: &'p FieldPath, env: &EvalEnv<'a>) -> Located<'a, 'p> {
    let Some((first, rest)) = own_segments(path, env).split_first() else {
        return Located::null();
    };
    env.count_steps(1);
    if let Some(value) = env.row.get(first) {
        return walk(value, env.entity_name, first, rest, None, env);
    }
    // Cross-entity fallback: first segment is another entity name in `all_data`.
    let last_row = env
        .all_data
        .get_key_value(first)
        .and_then(|(entity, rows)| Some((entity, rows.len(), rows.last()?)));
    if let (Some((entity, count, row)), Some((field, beyond))) = (last_row, rest.split_first()) {
        if let Some(value) = row.get(field) {
            let at = Some((Start::Row(entity, count - 1), rest));
            return walk(value, Some(entity), field, beyond, at, env);
        }
    }
    Located::null()
}

/// Follow `rest` from `current`, the value of `field` of `entity`.
fn walk<'a, 'p>(
    mut current: &'a Value,
    mut entity: Option<&'a str>,
    mut field: &'p str,
    mut rest: &'p [String],
    mut last_row: Option<(Start<'a>, &'p [String])>,
    env: &EvalEnv<'a>,
) -> Located<'a, 'p> {
    while let Some((name, beyond)) = rest.split_first() {
        env.count_steps(1);
        match current {
            Value::Ref(target, key) => {
                let Some((target, idx, row)) = follow(target, key, entity, field, env) else {
                    return Located::null();
                };
                last_row = Some((Start::Row(target, idx), rest));
                current = row.get(name).unwrap_or(&Value::Null);
                entity = Some(target);
            }
            Value::Map(pairs) => {
                current = pairs
                    .iter()
                    .find(|(k, _)| k == name)
                    .map_or(&Value::Null, |(_, v)| v);
                entity = None;
            }
            Value::List(items) => {
                let end = End::Items {
                    items,
                    entity,
                    field,
                    rest,
                };
                return Located { end, last_row };
            }
            _ => return Located::null(),
        }
        field = name;
        rest = beyond;
    }
    Located {
        end: End::Value(current),
        last_row,
    }
}

/// Follow `rest` from one item of a list, unless its first segment does not exist there.
fn walk_item<'a, 'p>(
    item: &'a Value,
    entity: Option<&'a str>,
    field: &str,
    rest: &'p [String],
    env: &EvalEnv<'a>,
) -> Option<Located<'a, 'p>> {
    let (name, beyond) = rest.split_first()?;
    match item {
        Value::Map(pairs) => {
            let (_, value) = pairs.iter().find(|(k, _)| k == name)?;
            Some(walk(value, None, name, beyond, None, env))
        }
        Value::Ref(target, key) => {
            let (target, idx, row) = follow(target, key, entity, field, env)?;
            let at = Some((Start::Row(target, idx), rest));
            Some(walk(row.get(name)?, Some(target), name, beyond, at, env))
        }
        _ => None,
    }
}

/// The row that a reference in `field` of `entity` names, with its entity and position.
fn follow<'a>(
    target: &str,
    key: &Value,
    entity: Option<&str>,
    field: &str,
    env: &EvalEnv<'a>,
) -> Option<(&'a str, usize, &'a IndexMap<String, Value>)> {
    let (target, rows) = env.all_data.get_key_value(target)?;
    let join_col = lookup_ref_target_field(env.doc, entity, field);
    let idx = find_target_row(target, key, join_col, env)?;
    Some((target, idx, &rows[idx]))
}

impl Located<'_, '_> {
    fn null() -> Self {
        Self {
            end: End::Value(&Value::Null),
            last_row: None,
        }
    }

    fn to_value(&self, env: &EvalEnv<'_>) -> Value {
        match &self.end {
            End::Value(value) => {
                if env.work.is_none_or(|work| work.add_copy(value)) {
                    (*value).clone()
                } else {
                    Value::Null
                }
            }
            End::Items {
                items,
                entity,
                field,
                rest,
            } => {
                let mut projected = Vec::new();
                for item in *items {
                    if !env.count_steps(1) {
                        break;
                    }
                    if let Some(located) = walk_item(item, *entity, field, rest, env) {
                        projected.push(located.to_value(env));
                    }
                }
                Value::List(projected)
            }
        }
    }
}

/// Name that stands for [`row_number`] in the expressions of an entity without such a field.
pub(crate) const ROW_NUMBER: &str = "seq";

/// 1-based number, within its entity, of the row being generated.
fn row_number(env: &EvalEnv<'_>) -> Value {
    let emitted = env
        .entity_name
        .and_then(|name| env.all_data.get(name))
        .map_or(0, Vec::len);
    Value::Int(i64::try_from(emitted + 1).unwrap_or(i64::MAX))
}

/// Position of the row of `target` that `key` names.
fn find_target_row<'a>(
    target: &str,
    key: &Value,
    join_col: Option<&str>,
    env: &EvalEnv<'a>,
) -> Option<usize> {
    let rows: &'a Vec<IndexMap<String, Value>> = env.all_data.get(target)?;
    let pk_field = env.pk_map.get(target).map(String::as_str);

    let cell = |row: &'a IndexMap<String, Value>| match (join_col, pk_field) {
        (Some(col), _) => row.get(col),
        (None, Some(pk)) => row.get(pk).or_else(|| row.values().next()),
        (None, None) => row.values().next(),
    };
    let indexed = env
        .key_indexes
        .and_then(|indexes| indexes.find(target, join_col, rows, cell, key, env.work));
    indexed.unwrap_or_else(|| {
        env.count_steps(rows.len());
        rows.iter()
            .position(|row| cell(row).is_some_and(|v| values_equal(v, key)))
    })
}

fn lookup_ref_target_field<'d>(
    doc: Option<&'d DdlDocument>,
    entity_name: Option<&str>,
    field_name: &str,
) -> Option<&'d str> {
    let field = doc?.entities.get(entity_name?)?.fields.get(field_name)?;
    extract_ref_target_field(&field.type_expr)
}

fn extract_ref_target_field(ty: &TypeExpr) -> Option<&str> {
    match ty {
        TypeExpr::Reference(ref_ty) => match ref_ty {
            ReferenceType::BelongsTo { target_field, .. }
            | ReferenceType::SelfRef { target_field, .. }
            | ReferenceType::HasMany { target_field, .. }
            | ReferenceType::ManyToMany { target_field, .. } => target_field.as_deref(),
            ReferenceType::Polymorphic { .. } => None,
        },
        TypeExpr::Compound(CompoundType::Nullable(inner)) => extract_ref_target_field(inner),
        _ => None,
    }
}

pub(crate) fn literal_to_value(lit: &LiteralValue) -> Value {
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

pub(crate) fn to_decimal(val: &Value) -> Option<Decimal> {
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

fn evaluate_binary_op(
    left: &Value,
    op: BinaryOp,
    right: &Value,
    widens: bool,
) -> Result<Value, DatjitError> {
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
                widens,
                |a, b| a.saturating_add(b),
                |a, b| a + b,
                |a, b| a.checked_add(b),
            )
        }
        BinaryOp::Sub => numeric_op(
            l,
            r,
            widens,
            |a, b| a.saturating_sub(b),
            |a, b| a - b,
            |a, b| a.checked_sub(b),
        ),
        BinaryOp::Mul => numeric_op(
            l,
            r,
            widens,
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
                widens,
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
                widens,
                |a, b| a.checked_rem(b).unwrap_or(0),
                |a, b| a % b,
                |a, b| a.checked_rem(b),
            )
        }

        BinaryOp::Eq => Ok(Value::Bool(values_equal(l, r))),
        BinaryOp::Neq => Ok(Value::Bool(!values_equal(l, r))),
        BinaryOp::Lt | BinaryOp::Gt | BinaryOp::Lte | BinaryOp::Gte => {
            Ok(Value::Bool(order_satisfies(op, compare_values(l, r)?)))
        }

        BinaryOp::And => Ok(Value::Bool(is_truthy(l) && is_truthy(r))),
        BinaryOp::Or => Ok(Value::Bool(is_truthy(l) || is_truthy(r))),
    }
}

fn numeric_op(
    left: &Value,
    right: &Value,
    widens: bool,
    int_op: impl Fn(i64, i64) -> i64,
    float_op: impl Fn(f64, f64) -> f64,
    dec_op: impl Fn(Decimal, Decimal) -> Option<Decimal>,
) -> Result<Value, DatjitError> {
    // Adding zero turns -0.0, which prints as "-0", into 0.0.
    let float_op = |a: f64, b: f64| float_op(a, b) + 0.0;
    if left.is_null() || right.is_null() {
        return Ok(Value::Null);
    }
    if matches!(left, Value::Decimal(_)) || matches!(right, Value::Decimal(_)) {
        if let (Some(a), Some(b)) = (to_decimal(left), to_decimal(right)) {
            if let Some(result) = dec_op(a, b) {
                return Ok(Value::Decimal(result));
            }
        }
        if is_numeric(left) && is_numeric(right) {
            let operands = left.as_f64().zip(right.as_f64()).filter(|_| widens);
            let (a, b) =
                operands.ok_or_else(|| DatjitError::Generation("decimal overflow".into()))?;
            return Ok(Value::Float(float_op(a, b)));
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
    let (a, b) = (unwrap_ref(left), unwrap_ref(right));
    order(a, b).ok_or_else(|| DatjitError::Generation(format!("cannot compare {a:?} and {b:?}")))
}

/// The order of two values, for `==`, `in`, `<` and the like. `None` if they have none.
fn order(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Some(x.cmp(y)),
        (Value::Decimal(_), Value::Int(_) | Value::Decimal(_) | Value::Float(_))
        | (Value::Int(_) | Value::Float(_), Value::Decimal(_)) => {
            match (to_decimal(a), to_decimal(b)) {
                (Some(x), Some(y)) => Some(x.cmp(&y)),
                _ => a.as_f64()?.partial_cmp(&b.as_f64()?),
            }
        }
        (x, y) if is_numeric(x) && is_numeric(y) => x.as_f64()?.partial_cmp(&y.as_f64()?),
        (
            Value::Date(x) | Value::DateTime(x),
            Value::Date(y) | Value::DateTime(y) | Value::String(y),
        )
        | (Value::String(x), Value::Date(y) | Value::DateTime(y)) => {
            Some(compare_temporal_str(x, y))
        }
        (Value::Time(x), Value::Time(y) | Value::String(y))
        | (Value::String(x), Value::Time(y)) => {
            Some(parse_time_of_day(x)?.cmp(&parse_time_of_day(y)?))
        }
        (Value::String(x), Value::String(y)) => Some(x.cmp(y)),
        _ => None,
    }
}

/// Round half away from zero; a negative `dp` rounds to tens, hundreds and so on.
fn round_decimal(d: Decimal, dp: i64) -> Decimal {
    let strategy = RoundingStrategy::MidpointAwayFromZero;
    if dp >= 0 {
        return d.round_dp_with_strategy(dp.min(28) as u32, strategy);
    }
    let unit = Decimal::from(10i64.pow(dp.unsigned_abs().min(18) as u32));
    (d / unit)
        .round_dp_with_strategy(0, strategy)
        .checked_mul(unit)
        .unwrap_or(d)
}

/// The decimal that `f` stands for when it is about to be rounded to `dp` places. Fifteen
/// digits drop the error of the arithmetic before it, so that 124.14999999999999 is 124.15.
pub(crate) fn float_to_decimal(f: f64, dp: i64) -> Option<Decimal> {
    let fits = f.abs() * 10f64.powi(dp as i32) < 1e13;
    fits.then(|| Decimal::from_scientific(&format!("{f:.14e}")).ok())
        .flatten()
        .or_else(|| to_decimal(&Value::Float(f)))
}

/// Round `f` half away from zero, as a decimal field does.
pub(crate) fn round_float(f: f64, dp: i64) -> f64 {
    let exact = float_to_decimal(f, dp).map(|d| decimal_to_f64(round_decimal(d, dp)));
    exact.unwrap_or_else(|| {
        let factor = 10f64.powi(dp as i32);
        let rounded = (f * factor).round() / factor;
        if rounded.is_finite() {
            rounded
        } else {
            f
        }
    })
}

/// The exact sum of `values`, if none has more than two decimals. This is the usual case and
/// needs no conversion to text.
fn sum_of_cents(values: &[f64]) -> Option<Decimal> {
    const LARGEST: f64 = 9_007_199_254_740_992.0;
    let total = values.iter().try_fold(0i128, |total, &value| {
        let cents = (value * 100.0).round();
        (cents.abs() < LARGEST && cents / 100.0 == value).then(|| total + cents as i128)
    })?;
    Decimal::try_from_i128_with_scale(total, 2).ok()
}

/// The sum of the decimal forms of `values`, if they are in the range of a decimal.
fn exact_sum(values: &[f64]) -> Option<Decimal> {
    sum_of_cents(values).or_else(|| {
        values.iter().try_fold(Decimal::ZERO, |total, value| {
            total.checked_add(Decimal::from_str_exact(&format!("{value}")).ok()?)
        })
    })
}

/// The float closest to `total / count`.
fn quotient(total: Decimal, count: usize) -> Option<f64> {
    let exact = total.checked_div(Decimal::from(count))?;
    // A decimal has 28 decimals at most, too few for the digits of a tiny quotient.
    if total.is_zero() || exact.abs() >= Decimal::new(1, 10) {
        Some(decimal_to_f64(exact))
    } else {
        Some(decimal_to_f64(total) / count as f64)
    }
}

/// Sum floats by their decimal forms, so that prices add up to the cent. Values outside the
/// range of a decimal are added as floats with a correction for the lost digits (Neumaier).
fn sum_floats(values: &[f64]) -> f64 {
    if let Some(sum) = exact_sum(values).map(decimal_to_f64) {
        return sum;
    }
    let (mut sum, mut lost) = (0.0f64, 0.0f64);
    for &value in values {
        let next = sum + value;
        lost += if sum.abs() >= value.abs() {
            (sum - next) + value
        } else {
            (value - next) + sum
        };
        sum = next;
    }
    if sum.is_finite() {
        sum + lost
    } else {
        sum
    }
}

fn compare_temporal_str(a: &str, b: &str) -> Ordering {
    match (parse_datetime_utc(a), parse_datetime_utc(b)) {
        (Some(ta), Some(tb)) => ta.cmp(&tb),
        _ => a.cmp(b),
    }
}

/// Whether the comparison `op` holds for operands in this `order`.
fn order_satisfies(op: BinaryOp, order: Ordering) -> bool {
    match op {
        BinaryOp::Lt => order.is_lt(),
        BinaryOp::Gt => order.is_gt(),
        BinaryOp::Lte => order.is_le(),
        BinaryOp::Gte => order.is_ge(),
        BinaryOp::Neq => order.is_ne(),
        _ => order.is_eq(),
    }
}

fn evaluate_unary_op(op: UnaryOp, val: &Value) -> Result<Value, DatjitError> {
    let v = unwrap_ref(val);
    match op {
        UnaryOp::Not => Ok(Value::Bool(!is_truthy(v))),
        UnaryOp::Neg => match v {
            Value::Int(n) => Ok(Value::Int(n.saturating_neg())),
            Value::Float(f) => Ok(Value::Float(0.0 - f)),
            Value::Decimal(d) if d.is_zero() => Ok(Value::Decimal(*d)),
            Value::Decimal(d) => Ok(Value::Decimal(-*d)),
            Value::Null => Ok(Value::Null),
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
            if let Expression::FieldRef(path) = first {
                let located = locate(path, env);
                if matches!(located.end, End::Value(Value::List(_)) | End::Items { .. }) {
                    return aggregate_located(Aggregate::Count, &located, env);
                }
            }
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
                Value::Decimal(d) => Ok(Value::Decimal(round_decimal(*d, decimals))),
                other => match other.as_f64() {
                    Some(f) => Ok(Value::Float(round_float(f, decimals.clamp(-15, 15)))),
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
                Value::Null => Ok(Value::Null),
                other => Err(DatjitError::Generation(format!(
                    "abs() expects a numeric value, got {other:?}"
                ))),
            }
        }

        "min" => aggregate(Aggregate::Min, args, env),
        "max" => aggregate(Aggregate::Max, args, env),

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

        "sum" => aggregate(Aggregate::Sum, args, env),
        "avg" => aggregate(Aggregate::Avg, args, env),
        "count" => {
            if args.is_empty() {
                return Ok(Value::Int(0));
            }
            if let Some(Expression::FieldRef(path)) = args.first() {
                if let [entity] = path.segments.as_slice() {
                    if let Some(rows) = env.all_data.get(entity.as_str()) {
                        return Ok(Value::Int(rows.len() as i64));
                    }
                }
            }
            aggregate(Aggregate::Count, args, env)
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
                let first = (&args[0], &evaluated[0]);
                return Ok(Value::Bool(
                    args.iter()
                        .zip(&evaluated)
                        .all(|operand| operands_equal(operand, first, env)),
                ));
            }
            aggregate(Aggregate::AllEqual, args, env)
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

/// Evaluate an aggregate function: over all arguments of `min` and `max` if there are several,
/// and otherwise over the values that the first argument stands for.
///
/// A path to a column of another entity (`Order.total`) stands for the whole column. A path
/// through several lists stands for all values at its end, except that `count` counts the items
/// of the first list.
fn aggregate(
    aggregate: Aggregate,
    args: &[Expression],
    env: &EvalEnv<'_>,
) -> Result<Value, DatjitError> {
    let is_extreme = matches!(aggregate, Aggregate::Min | Aggregate::Max);
    let values = match args {
        [] => Vec::new(),
        [_, _, ..] if is_extreme => {
            let evaluated: Result<Vec<_>, _> = args.iter().map(|a| evaluate_expr(a, env)).collect();
            evaluated?
        }
        [Expression::FieldRef(path), ..] => return aggregate_path(aggregate, path, env),
        [first, ..] => match evaluate_expr(first, env)? {
            Value::List(items) => items,
            other => return of_value(aggregate, &other, env),
        },
    };
    let values: Vec<&Value> = values.iter().collect();
    fold(aggregate, &values, env)
}

fn of_value(aggregate: Aggregate, value: &Value, env: &EvalEnv<'_>) -> Result<Value, DatjitError> {
    match aggregate {
        Aggregate::Count => Ok(Value::Int(count_single_value(value))),
        _ => fold(aggregate, &[value], env),
    }
}

fn aggregate_path(
    aggregate: Aggregate,
    path: &FieldPath,
    env: &EvalEnv<'_>,
) -> Result<Value, DatjitError> {
    if let [entity, field] = path.segments.as_slice() {
        // Active-row field takes precedence over prior rows in `all_data`.
        let is_own = env.entity_name == Some(entity) && env.row.contains_key(field);
        if let Some((entity, rows)) = env.all_data.get_key_value(entity).filter(|_| !is_own) {
            let start = Start::Entity(entity, rows.len());
            let rest = std::slice::from_ref(field);
            return memoized(aggregate, Some((start, rest)), env, || {
                env.count_steps(rows.len());
                let values: Vec<&Value> = rows.iter().filter_map(|r| r.get(field)).collect();
                fold(aggregate, &values, env)
            });
        }
    }
    if is_row_number(path, env) {
        return of_value(aggregate, &row_number(env), env);
    }
    aggregate_located(aggregate, &locate(path, env), env)
}

fn aggregate_located(
    aggregate: Aggregate,
    located: &Located<'_, '_>,
    env: &EvalEnv<'_>,
) -> Result<Value, DatjitError> {
    let (items, entity, field, rest) = match &located.end {
        End::Value(Value::List(items)) if aggregate == Aggregate::Count => {
            return Ok(Value::Int(items.len() as i64));
        }
        End::Value(Value::List(items)) => {
            return memoized(aggregate, located.last_row, env, || {
                env.count_steps(items.len());
                let values: Vec<&Value> = items.iter().collect();
                fold(aggregate, &values, env)
            });
        }
        End::Value(value) => return of_value(aggregate, value, env),
        End::Items {
            items,
            entity,
            field,
            rest,
        } => (items, entity, field, rest),
    };
    memoized(aggregate, located.last_row, env, || {
        let mut leaves = Vec::with_capacity(items.len());
        let mut is_nested = false;
        for item in *items {
            if !env.count_steps(1) {
                break;
            }
            if let Some(leaf) = walk_item(item, *entity, field, rest, env) {
                is_nested |= matches!(leaf.end, End::Value(Value::List(_)) | End::Items { .. });
                leaves.push(leaf);
            }
        }
        if aggregate == Aggregate::Count {
            return Ok(Value::Int(leaves.len() as i64));
        }
        if !is_nested {
            let values: Vec<&Value> = leaves
                .iter()
                .filter_map(|leaf| match leaf.end {
                    End::Value(value) => Some(value),
                    End::Items { .. } => None,
                })
                .collect();
            return fold(aggregate, &values, env);
        }
        let of_leaves = |aggregate| -> Result<Value, DatjitError> {
            let parts: Result<Vec<Value>, _> = leaves
                .iter()
                .map(|leaf| match aggregate {
                    Aggregate::AllEqual => Ok(leaf.to_value(env)),
                    _ => aggregate_located(aggregate, leaf, env),
                })
                .collect();
            let parts = parts?;
            let parts: Vec<&Value> = parts.iter().collect();
            match aggregate {
                Aggregate::Numbers => fold(Aggregate::Sum, &parts, env),
                _ => fold(aggregate, &parts, env),
            }
        };
        match aggregate {
            Aggregate::Avg => {
                let total = of_leaves(Aggregate::Sum)?.as_f64().unwrap_or(0.0);
                let count = of_leaves(Aggregate::Numbers)?.as_f64().unwrap_or(0.0);
                Ok(Value::Float(if count > 0.0 { total / count } else { 0.0 }))
            }
            _ => of_leaves(aggregate),
        }
    })
}

/// The result of `compute`, or the one it had when the same path was aggregated from the same
/// `start` before.
fn memoized(
    aggregate: Aggregate,
    start: Option<(Start<'_>, &[String])>,
    env: &EvalEnv<'_>,
    compute: impl FnOnce() -> Result<Value, DatjitError>,
) -> Result<Value, DatjitError> {
    let (Some(known), Some((start, path))) = (env.aggregates, start) else {
        return compute();
    };
    if let Some(value) = known.get(aggregate, start, path) {
        return Ok(value);
    }
    let value = compute()?;
    env.work.map_or(Ok(()), Work::check)?;
    known.put(aggregate, start, path, value.clone());
    Ok(value)
}

fn floats(values: &[&Value]) -> Vec<f64> {
    let numbers = values.iter().filter_map(|v| unwrap_ref(v).as_f64());
    numbers.collect()
}

fn fold(aggregate: Aggregate, values: &[&Value], env: &EvalEnv<'_>) -> Result<Value, DatjitError> {
    match aggregate {
        Aggregate::Count => Ok(Value::Int(values.len() as i64)),
        Aggregate::Numbers => Ok(Value::Int(floats(values).len() as i64)),
        Aggregate::Sum => sum(values, env.widens),
        Aggregate::Avg => {
            if let Some(average) = exact_average(values) {
                return Ok(average);
            }
            let numbers = floats(values);
            if numbers.is_empty() {
                return Ok(Value::Float(0.0));
            }
            let average = exact_sum(&numbers).and_then(|total| quotient(total, numbers.len()));
            Ok(Value::Float(average.unwrap_or_else(|| {
                sum_floats(&numbers) / numbers.len() as f64
            })))
        }
        Aggregate::Min => Ok(extreme(values, Ordering::Less)),
        Aggregate::Max => Ok(extreme(values, Ordering::Greater)),
        Aggregate::AllEqual => {
            let all_equal = match values {
                [] => true,
                [first, rest @ ..] => rest.iter().all(|v| values_equal(v, first)),
            };
            Ok(Value::Bool(all_equal))
        }
    }
}

/// The sum of `values` if all of them are integers or null.
fn sum_of_ints(values: &[&Value]) -> Option<(i128, usize)> {
    let (mut total, mut count) = (0i128, 0);
    for value in values {
        match unwrap_ref(value) {
            Value::Int(n) => {
                total += i128::from(*n);
                count += 1;
            }
            Value::Null => {}
            _ => return None,
        }
    }
    Some((total, count))
}

/// The average of integers and decimals. It is a float unless that has too few digits for the
/// precision of the values.
fn exact_average(values: &[&Value]) -> Option<Value> {
    const LARGEST: i64 = 1 << f64::MANTISSA_DIGITS;
    let (total, count) = match sum_of_ints(values) {
        Some((total, count)) => (Decimal::try_from_i128_with_scale(total, 0).ok()?, count),
        None => {
            let exact = |v: &&&Value| matches!(unwrap_ref(v), Value::Int(_) | Value::Decimal(_));
            let numbers = values.iter().filter(|v| !unwrap_ref(v).is_null());
            if !numbers.clone().all(|v| exact(&v)) {
                return None;
            }
            let mut decimals = numbers.filter_map(|v| to_decimal(v));
            let total = decimals.try_fold(Decimal::ZERO, |sum, d| sum.checked_add(d))?;
            (
                total,
                values.iter().filter(|v| !unwrap_ref(v).is_null()).count(),
            )
        }
    };
    if count == 0 {
        return None;
    }
    let average = total.checked_div(Decimal::from(count))?;
    let step = Decimal::new(1, total.scale());
    let is_wide = average.abs() >= Decimal::from(LARGEST).checked_mul(step)?;
    if is_wide {
        return Some(Value::Decimal(average));
    }
    quotient(total, count).map(Value::Float)
}

fn sum(values: &[&Value], widens: bool) -> Result<Value, DatjitError> {
    if let Some((total, _)) = sum_of_ints(values) {
        let limit = if total < 0 { i64::MIN } else { i64::MAX };
        return Ok(Value::Int(i64::try_from(total).unwrap_or(limit)));
    }
    let values: Vec<&Value> = values
        .iter()
        .copied()
        .filter(|v| !unwrap_ref(v).is_null())
        .collect();
    let is_decimal = |v: &&Value| matches!(unwrap_ref(v), Value::Decimal(_));
    if values.iter().any(is_decimal) && values.iter().all(|v| to_decimal(v).is_some()) {
        let total = values
            .iter()
            .filter_map(|v| to_decimal(v))
            .try_fold(Decimal::ZERO, |acc, d| acc.checked_add(d));
        if total.is_some() || !widens {
            return total
                .map(Value::Decimal)
                .ok_or_else(|| DatjitError::Generation("decimal overflow".into()));
        }
    }
    Ok(Value::Float(sum_floats(&floats(&values))))
}

/// The first of `values` that no other one precedes in the direction of `wanted`.
fn extreme(values: &[&Value], wanted: Ordering) -> Value {
    let mut best: Option<&Value> = None;
    for value in values.iter().filter(|v| !v.is_null()) {
        let wins = best.is_none_or(|best| compare_values(value, best).is_ok_and(|o| o == wanted));
        if wins {
            best = Some(value);
        }
    }
    best.cloned().unwrap_or(Value::Null)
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

/// The instant that an ISO date or date-time names.
pub(crate) fn parse_datetime_utc(raw: &str) -> Option<DateTime<Utc>> {
    parse_temporal_utc(raw).map(|(instant, _)| instant)
}

fn parse_naive_date(raw: &str) -> Option<NaiveDate> {
    parse_datetime_utc(raw).map(|instant| instant.date_naive())
}

pub(crate) fn compute_years_since(date_str: &str, now: DateTime<Utc>) -> i64 {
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
    use datjit_core::expr::{normalize_expr, parse_expr};
    use datjit_core::ports::{Clock, FixedClock};

    /// Parse (normalizing `if X then Y` shorthand) and evaluate a rule expression string.
    fn eval_rule_str(expr_str: &str, env: &EvalEnv<'_>) -> Result<Value, DatjitError> {
        let normalized = normalize_expr(expr_str);
        let ast = parse_expr(&normalized)?;
        evaluate_expr(&ast, env)
    }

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
            key_indexes: None,
            aggregates: None,
            work: None,
            widens: false,
            tables: None,
        }
    }

    #[test]
    fn test_equality_agrees_with_order_for_every_pair_of_values() {
        let text = |s: &str| Value::String(s.into());
        let decimal = |s: &str| Value::Decimal(Decimal::from_str(s).unwrap());
        let mut values = vec![
            Value::Null,
            Value::Bool(true),
            Value::Int(0),
            Value::Int(1),
            Value::Int(i64::MAX),
            decimal("1.00"),
            decimal("0.1"),
            decimal("0.1000000000000000000000000001"),
            decimal("79228162514264337593543950335"),
            Value::Uuid("a".into()),
            Value::Duration("1h".into()),
            Value::Bytes(vec![1]),
            Value::List(vec![Value::Int(1)]),
            Value::Map(vec![("a".into(), Value::Int(1))]),
            Value::Ref("E".into(), Box::new(Value::Int(1))),
        ];
        values.extend(
            [0.0, -0.0, 0.1, 1.0, 1e300, 9.3e18, f64::NAN, f64::INFINITY].map(Value::Float),
        );
        for date in ["2024-01-01", "2024-01-02", "soon"] {
            values.extend([Value::Date(date.into()), text(date)]);
        }
        for instant in [
            "2024-01-01T00:00:00",
            "2024-01-01T00:00:00Z",
            "2024-01-01T00:00:00.000",
            "2024-01-01T01:00:00+01:00",
            "2024-01-01T00:00:00+01:00",
            "2024-01-01 00:00:00",
        ] {
            values.extend([Value::DateTime(instant.into()), text(instant)]);
        }
        for time in ["10:30", "10:30:00", "10:30:00.5", "late"] {
            values.extend([Value::Time(time.into()), text(time)]);
        }
        for a in &values {
            for b in &values {
                let is = |op| matches!(evaluate_binary_op(a, op, b, false), Ok(Value::Bool(true)));
                assert_eq!(is(BinaryOp::Eq), !is(BinaryOp::Neq), "{a:?} {b:?}");
                assert_eq!(is(BinaryOp::Eq), values_equal(b, a), "{a:?} {b:?}");
                if compare_values(a, b).is_ok() {
                    let is_between = is(BinaryOp::Lte) && is(BinaryOp::Gte);
                    assert_eq!(is(BinaryOp::Eq), is_between, "{a:?} {b:?}");
                    let differs = is(BinaryOp::Lt) || is(BinaryOp::Gt);
                    assert_eq!(is(BinaryOp::Neq), differs, "{a:?} {b:?}");
                }
            }
        }
    }

    #[test]
    fn test_key_index_finds_the_same_row_as_a_scan() {
        let dec = |n, scale| Value::Decimal(Decimal::new(n, scale));
        let s = |v: &str| v.to_string();
        let big = 9_007_199_254_740_993; // 2^53 + 1 equals 2^53 as a float
        let numbers = vec![
            Value::Int(5),
            dec(500, 2),
            dec(55, 1),
            Value::Int(big),
            Value::Int(big - 1),
        ];
        let texts = vec![
            Value::Uuid(s("ab")),
            Value::String(s("ab")),
            Value::String(s("5")),
            Value::Duration(s("P1D")),
            Value::String(s("2026-01-01")),
            Value::String(s("8:30")),
        ];
        let others = vec![
            Value::Null,
            Value::Bool(true),
            Value::Float(5.0),
            Value::Float(big as f64),
            Value::Date(s("2026-01-01")),
            Value::DateTime(s("2026-01-01T00:00:00")),
            Value::Time(s("08:30:00")),
            Value::List(vec![Value::Int(5)]),
        ];
        let all: Vec<Value> = [&numbers, &texts, &others]
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        let mixed = [&numbers[..], &texts[..], &others[..2]].concat();
        let mut columns = vec![numbers, texts, mixed, all.clone()];
        columns.extend(all.iter().map(|v| vec![v.clone()]));

        let row = IndexMap::new();
        let mut pk = IndexMap::new();
        pk.insert(s("T"), s("id"));
        for column in columns {
            let rows: Vec<IndexMap<String, Value>> = column
                .iter()
                .chain(&column)
                .enumerate()
                .map(|(n, key)| {
                    IndexMap::from([
                        (s("n"), Value::Int(n as i64)),
                        (s("id"), key.clone()),
                        (s("alt"), key.clone()),
                    ])
                })
                .collect();
            let data = IndexMap::from([(s("T"), rows)]);
            let indexes = KeyIndexes::default();
            let scan = test_env(None, &row, &data, &pk);
            let indexed = EvalEnv {
                key_indexes: Some(&indexes),
                ..test_env(None, &row, &data, &pk)
            };
            for key in &all {
                let key = Value::Ref(s("T"), Box::new(key.clone()));
                for join_col in [None, Some("alt")] {
                    let found = |env| find_target_row("T", &key, join_col, env);
                    assert_eq!(found(&indexed), found(&scan), "{key:?} in {column:?}");
                }
            }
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

    #[test]
    fn test_rounding_time_comparison_and_null_arithmetic() {
        let mut row = IndexMap::new();
        row.insert("price".into(), Value::Decimal(Decimal::new(25, 1)));
        row.insert("ratio".into(), Value::Float(2.5));
        row.insert("total".into(), Value::Decimal(Decimal::from(1250)));
        row.insert("opens".into(), Value::Time("09:30:00".into()));
        row.insert("gap".into(), Value::Null);
        let (all, pk) = (IndexMap::new(), IndexMap::new());
        let env = test_env(None, &row, &all, &pk);
        let eval = |expr: &str| eval_rule_str(expr, &env);

        // Both number types round half away from zero.
        assert_eq!(eval("round(price)").unwrap(), Value::Decimal(3.into()));
        assert_eq!(eval("round(ratio)").unwrap(), Value::Float(3.0));
        assert_eq!(
            eval("round(total, -2)").unwrap(),
            Value::Decimal(1300.into())
        );

        assert_eq!(eval(r#"opens < "23:59:59""#).unwrap(), Value::Bool(true));
        assert_eq!(eval(r#"opens == "09:30""#).unwrap(), Value::Bool(true));
        assert!(eval(r#"opens < "noon""#).is_err());

        for expr in ["gap + 1", "2 * gap", "gap / 2", "-gap", "abs(gap)"] {
            assert_eq!(eval(expr).unwrap(), Value::Null, "{expr}");
        }
        assert!(eval("gap / 0").is_err());
        assert!(eval("gap > 1").is_err());
    }

    #[test]
    fn test_float_sums_are_exact() {
        assert_eq!(sum_floats(&[0.1, 0.2]), 0.3);
        assert_eq!(sum_floats(&[0.1; 10]), 1.0);
        assert_eq!(sum_floats(&[0.001, 0.002, 1.1]), 1.103);
        assert_eq!(sum_floats(&[1e300, 1.0, -1e300]), 1.0);
        assert_eq!(sum_floats(&[f64::MAX, f64::MAX]), f64::INFINITY);
        assert_eq!(sum_floats(&[]), 0.0);
        let cents: Vec<f64> = (1..2000).map(|n| f64::from(n * 37) / 100.0).collect();
        let exact = cents.iter().map(|v| to_decimal(&Value::Float(*v)).unwrap());
        let exact = decimal_to_f64(exact.sum());
        assert_eq!(sum_floats(&cents), exact);
    }
}
