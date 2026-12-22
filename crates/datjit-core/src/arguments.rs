//! Checks on the values given to decorators, weights and probabilities: empty ranges,
//! contradictory bounds, impossible distributions.

use std::cmp::Ordering;
use std::rc::Rc;

use indexmap::IndexMap;

use crate::error::DatjitError;
use crate::kinds::{element_type, kinds, list_items, EnumSet, EnumSets, Kind};
use crate::literals::{check_literals, check_text_source, members};
use crate::model::{
    BoundTarget, CountSpec, DdlDocument, Decorator, Distribution, EnumDef, Field, LiteralValue,
    RangeValue, RuleExpression, RuleModifier,
};
use crate::normalize::is_single_reference_type;
use crate::render::render_range_val;
use crate::stateful::parse_within_duration;
use crate::temporal::{parse_temporal_utc, parse_time_of_day, Limits};
use crate::types::{CompoundType, EnumRef, PrimitiveType, TypeExpr};

pub(crate) fn check_arguments(doc: &DdlDocument) -> Result<(), DatjitError> {
    let enums = EnumSets::new(doc);
    let entities = doc.entities.iter().map(|(name, e)| (name, &e.fields));
    let types = doc.types.iter().map(|(name, t)| (name, &t.fields));
    for (owner, fields) in entities.chain(types) {
        for (fname, field) in fields {
            check_bound_kinds(fields, field)
                .and_then(|()| check_lengths(field))
                .and_then(|()| check_bounds(field))
                .and_then(|()| {
                    field
                        .decorators
                        .iter()
                        .try_for_each(|d| check_decorator(&enums, field, d))
                })
                .and_then(|()| check_literals(&enums, field))
                .map_err(|message| DatjitError::validation_field(owner, fname, message))?;
        }
    }
    for def in doc.enums.values() {
        check_enum_weights(def)
            .map_err(|message| DatjitError::validation(format!("enum {}: {message}", def.name)))?;
    }
    for (i, rule) in doc.rules.iter().enumerate() {
        let probability = match (&rule.expression, &rule.modifier) {
            (RuleExpression::CrossRow { probability, .. }, _) => *probability,
            (_, RuleModifier::Probability(p)) => Some(*p),
            _ => None,
        };
        if let Some(p) = probability.filter(|p| !(0.0..=1.0).contains(p)) {
            return Err(DatjitError::validation(format!(
                "rule #{}: probability must be between 0.0 and 1.0, got {p}",
                i + 1
            )));
        }
    }
    Ok(())
}

/// Reject bounds on values that have no order, and bounds of another kind than the values.
fn check_bound_kinds(fields: &IndexMap<String, Field>, field: &Field) -> Result<(), String> {
    let ordered = |ty: &TypeExpr| -> Vec<Kind> {
        let of_value = kinds(ty).into_iter().map(|kind| match kind {
            Kind::Untyped => Kind::Number,
            kind => kind,
        });
        of_value
            .filter(|kind| matches!(kind, Kind::Number | Kind::Date | Kind::Time))
            .collect()
    };
    let own = ordered(element_type(&field.type_expr));
    for decorator in &field.decorators {
        let (name, bounds, sibling) = match decorator {
            Decorator::Range { lo, hi, .. } => ("@range", vec![lo, hi], None),
            Decorator::Min { value, exclusive } => {
                let name = if *exclusive { "@emin" } else { "@min" };
                match value {
                    BoundTarget::Literal(bound) => (name, vec![bound], None),
                    BoundTarget::Field(sibling) => (name, vec![], Some(sibling)),
                }
            }
            Decorator::Max { value, exclusive } => {
                let name = if *exclusive { "@emax" } else { "@max" };
                match value {
                    BoundTarget::Literal(bound) => (name, vec![bound], None),
                    BoundTarget::Field(sibling) => (name, vec![], Some(sibling)),
                }
            }
            _ => continue,
        };
        if own.is_empty() {
            return Err(format!("{name} needs a number, date or time type"));
        }
        for bound in bounds {
            if let Some(kind) = own.iter().find(|kind| !accepts_bound(**kind, bound)) {
                let expected = match kind {
                    Kind::Date => "a date (YYYY-MM-DD, an ISO 8601 date-time, a year or now-30d)",
                    Kind::Time => "a time (HH:MM, HH:MM:SS, an ISO 8601 date-time or now-2h)",
                    _ => "a number",
                };
                return Err(format!(
                    "{name}: {} is not {expected}",
                    render_range_val(bound)
                ));
            }
        }
        // The generator compares sibling fields as single numbers.
        if let Some(sibling) = sibling {
            let is_number = |ty: &TypeExpr| {
                matches!(&*ordered(ty), [first, rest @ ..]
                    if *first == Kind::Number && rest.iter().all(|k| k == first))
            };
            if !is_number(&field.type_expr) {
                return Err(format!(
                    "{name}({sibling}) needs a number type (use @after or @before for dates)"
                ));
            }
            let other = fields.get(sibling);
            if other.is_some_and(|other| !is_number(&other.type_expr)) {
                return Err(format!("{name}: {sibling} is not a number"));
            }
        }
    }
    Ok(())
}

fn accepts_bound(kind: Kind, bound: &RangeValue) -> bool {
    match (kind, bound) {
        (Kind::Date, RangeValue::Date(text)) => parse_temporal_utc(text).is_some(),
        // A whole number is a year.
        (Kind::Date, bound) => !matches!(bound, RangeValue::Float(_)),
        (Kind::Time, RangeValue::Date(text)) => {
            parse_temporal_utc(text).is_none_or(|(_, is_date_only)| !is_date_only)
        }
        (Kind::Time, bound) => matches!(bound, RangeValue::Now | RangeValue::Relative(_)),
        (_, bound) => matches!(bound, RangeValue::Int(_) | RangeValue::Float(_)),
    }
}

/// A bound with the decorator it comes from and whether it is exclusive.
type Bound<'a> = (&'static str, &'a RangeValue, bool);

/// The literal lower and upper bounds of `field`.
pub(crate) fn literal_bounds(field: &Field) -> (Vec<Bound<'_>>, Vec<Bound<'_>>) {
    let mut lowers = Vec::new();
    let mut uppers = Vec::new();
    for decorator in &field.decorators {
        match decorator {
            Decorator::Range {
                lo,
                hi,
                lo_exclusive,
                hi_exclusive,
            } => {
                lowers.push(("@range", lo, *lo_exclusive));
                uppers.push(("@range", hi, *hi_exclusive));
            }
            Decorator::Min {
                value: BoundTarget::Literal(value),
                exclusive,
            } => lowers.push((if *exclusive { "@emin" } else { "@min" }, value, *exclusive)),
            Decorator::Max {
                value: BoundTarget::Literal(value),
                exclusive,
            } => uppers.push((if *exclusive { "@emax" } else { "@max" }, value, *exclusive)),
            _ => {}
        }
    }
    (lowers, uppers)
}

/// Reject literal bounds (`@range`, `@min`, `@max`, `@emin`, `@emax`) that no value meets.
fn check_bounds(field: &Field) -> Result<(), String> {
    let conflict = |lo_name: &str, hi_name: &str| {
        Err(if lo_name == hi_name {
            format!("{lo_name} is empty: lower bound exceeds upper bound")
        } else {
            format!("{lo_name} and {hi_name} leave no possible value")
        })
    };
    if let Some(limits) = Limits::of(field) {
        if let Some(limit) = limits.impossible() {
            return Err(format!("{} leaves no possible value", limit.name));
        }
        if let Some((lo, hi)) = limits.conflict() {
            return conflict(lo.name, hi.name);
        }
    }
    let (lowers, uppers) = literal_bounds(field);
    let is_int = matches!(
        field.type_expr.unwrap_nullable(),
        TypeExpr::Primitive(PrimitiveType::Int(_))
    );
    for (lo_name, lo, lo_exclusive) in &lowers {
        for (hi_name, hi, hi_exclusive) in &uppers {
            let is_empty = match (lo, hi) {
                (RangeValue::Int(lo), RangeValue::Int(hi)) if is_int => {
                    lo.saturating_add(i64::from(*lo_exclusive))
                        > hi.saturating_sub(i64::from(*hi_exclusive))
                }
                _ => match compare_bounds(lo, hi) {
                    Some(Ordering::Greater) => true,
                    Some(Ordering::Equal) => *lo_exclusive || *hi_exclusive,
                    _ => false,
                },
            };
            if is_empty {
                return conflict(lo_name, hi_name);
            }
        }
    }
    Ok(())
}

/// Order two numbers, or two bounds relative to now. `None` for other kinds.
pub(crate) fn compare_bounds(a: &RangeValue, b: &RangeValue) -> Option<Ordering> {
    let numeric = |v: &RangeValue| match v {
        RangeValue::Int(n) => Some(*n as f64),
        RangeValue::Float(f) => Some(*f),
        _ => None,
    };
    let offset = |v: &RangeValue| match v {
        RangeValue::Now => Some(0),
        RangeValue::Relative(raw) => relative_offset_secs(raw),
        _ => None,
    };
    match (numeric(a), numeric(b)) {
        (Some(a), Some(b)) => a.partial_cmp(&b),
        _ => Some(offset(a)?.cmp(&offset(b)?)),
    }
}

/// Whether `s` is a point in time that range bounds accept: `YYYY-MM-DD`, an ISO 8601
/// date-time with or without zone, `HH:MM` or `HH:MM:SS`.
pub fn is_time_literal(s: &str) -> bool {
    parse_temporal_utc(s).is_some() || parse_time_of_day(s).is_some()
}

/// Signed offset in seconds of `now`, `now-90d`, `now+3m`, ... (`m` is 30 days, `y` 365).
/// `None` when `raw` is not of that form.
pub fn relative_offset_secs(raw: &str) -> Option<i64> {
    let rest = raw.trim().strip_prefix("now")?.trim();
    if rest.is_empty() {
        return Some(0);
    }
    let (sign, magnitude) = match rest.strip_prefix('+') {
        Some(magnitude) => (1, magnitude.trim()),
        None => (-1, rest.strip_prefix('-')?.trim()),
    };
    let unit = magnitude.chars().last()?;
    let digits = magnitude[..magnitude.len() - unit.len_utf8()].trim();
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let unit_secs = match unit.to_ascii_lowercase() {
        's' => 1,
        'h' => 3_600,
        'd' => 86_400,
        'w' => 7 * 86_400,
        'm' => 30 * 86_400,
        'y' => 365 * 86_400,
        _ => return None,
    };
    digits.parse::<i64>().ok()?.checked_mul(sign * unit_secs)
}

/// Length of the shortest and longest text that `field`, or an item of its list, may hold.
pub fn text_length_bounds(field: &Field) -> (usize, usize) {
    let max = match element_type(&field.type_expr) {
        TypeExpr::Primitive(PrimitiveType::String(max)) => *max,
        _ => None,
    };
    let bounds = (0, max.unwrap_or(usize::MAX));
    let ty = field.type_expr.unwrap_nullable();
    if matches!(ty, TypeExpr::Compound(CompoundType::List(_))) {
        return bounds;
    }
    field.decorators.iter().fold(bounds, |(lo, hi), d| match d {
        Decorator::Len(min, max) => (lo.max(*min), hi.min(*max)),
        Decorator::NotEmpty => (lo.max(1), hi),
        _ => (lo, hi),
    })
}

/// `@len`, `@not_empty` and the type must leave some length. A pattern describes the whole
/// text, so it must have a match of such a length.
fn check_lengths(field: &Field) -> Result<(), String> {
    let is_empty = |d: &Decorator| matches!(d, Decorator::Len(_, 0));
    if field.decorators.contains(&Decorator::NotEmpty) && field.decorators.iter().any(is_empty) {
        return Err("@not_empty contradicts a @len of 0".into());
    }
    let (lo, hi) = text_length_bounds(field);
    if lo > hi {
        return Err(format!(
            "the field asks for at least {lo} characters but allows at most {hi}"
        ));
    }
    let pattern = field.decorators.iter().find_map(|d| match d {
        Decorator::Pattern(pattern) => Some(pattern),
        _ => None,
    });
    let Some(pattern) = pattern else {
        return Ok(());
    };
    let regex = pattern.regex().map_err(|e| e.to_string())?;
    if (lo, hi) == (0, usize::MAX) || regex.has_length_in(lo, hi) {
        return Ok(());
    }
    let allowed = match hi {
        usize::MAX => format!("at least {lo}"),
        _ => format!("{lo} to {hi}"),
    };
    Err(format!(
        "@pattern has no match with {allowed} characters, which the field asks for"
    ))
}

/// Whether `@auto` sets the values of `ty`: the number of the row, or the current time.
fn is_counted(ty: &TypeExpr) -> bool {
    matches!(
        ty.unwrap_nullable(),
        TypeExpr::Primitive(PrimitiveType::Int(_) | PrimitiveType::Date | PrimitiveType::DateTime)
    )
}

fn check_auto(field: &Field) -> Result<(), String> {
    let bound = field.decorators.iter().find_map(|d| match d {
        Decorator::Range { .. } => Some("@range"),
        Decorator::Min { exclusive, .. } => Some(if *exclusive { "@emin" } else { "@min" }),
        Decorator::Max { exclusive, .. } => Some(if *exclusive { "@emax" } else { "@max" }),
        Decorator::MultipleOf(_) => Some("@multiple_of"),
        _ => None,
    });
    match bound {
        Some(bound) => Err(format!(
            "@auto sets the values, so it cannot follow {bound}"
        )),
        None => Ok(()),
    }
}

fn check_decorator<'a>(
    enums: &EnumSets<'a>,
    field: &'a Field,
    decorator: &Decorator,
) -> Result<(), String> {
    match decorator {
        Decorator::Auto if is_counted(&field.type_expr) => check_auto(field),
        Decorator::Len(lo, hi) if lo > hi => {
            Err(format!("@len({lo}..{hi}): lower bound exceeds upper bound"))
        }
        Decorator::Count(CountSpec::Range(lo, hi)) if lo > hi => Err(format!(
            "@count({lo}..{hi}): lower bound exceeds upper bound"
        )),
        Decorator::MultipleOf(step) if !step.is_finite() || *step <= 0.0 => {
            Err(format!("@multiple_of must be greater than 0, got {step}"))
        }
        Decorator::Correlated(_, r) if !(-1.0..=1.0).contains(r) => Err(format!(
            "@correlated: r must be between -1.0 and 1.0, got {r}"
        )),
        Decorator::Within(duration, _) => parse_within_duration(&duration.value)
            .map(|_| ())
            .map_err(|e| format!("@within: {e}")),
        Decorator::Values(_) => check_names_one_row("@values", element_type(&field.type_expr)),
        Decorator::Default(LiteralValue::Null) => Ok(()),
        Decorator::Default(value) => {
            let ty = match list_items(value, &field.type_expr) {
                Some(items) if items.is_empty() => return Ok(()),
                Some(_) => element_type(&field.type_expr),
                None => field.type_expr.unwrap_nullable(),
            };
            check_names_one_row("@default", ty)
        }
        Decorator::Pattern(_) | Decorator::Llm { .. } | Decorator::LlmValues { .. } => {
            check_text_source(enums, field, decorator)
        }
        Decorator::Paginated(0) => Err("@paginated must be at least 1".into()),
        Decorator::Dist(dist) => check_distribution(enums, field, dist),
        _ => Ok(()),
    }
}

fn check_distribution<'a>(
    enums: &EnumSets<'a>,
    field: &'a Field,
    dist: &Distribution,
) -> Result<(), String> {
    let positive = |name: &str, value: f64| {
        if value.is_finite() && value > 0.0 {
            Ok(())
        } else {
            Err(format!("@dist: {name} must be greater than 0, got {value}"))
        }
    };
    let finite = |name: &str, value: f64| {
        if value.is_finite() {
            Ok(())
        } else {
            Err(format!("@dist: {name} must be a finite number"))
        }
    };
    let is_numeric = !matches!(
        dist,
        Distribution::Uniform | Distribution::Categorical(_) | Distribution::Weighted(_)
    );
    if is_numeric && choices(enums, field).is_some() {
        return Err("@dist: a numeric distribution cannot choose among fixed values".into());
    }
    let is_unsuitable = |ty: &&TypeExpr| {
        matches!(ty, TypeExpr::Primitive(_) | TypeExpr::Semantic(_))
            && !matches!(kinds(ty)[..], [Kind::Number | Kind::Date])
    };
    if is_numeric
        && members(element_type(&field.type_expr))
            .iter()
            .any(is_unsuitable)
    {
        return Err("@dist: a numeric distribution needs a number or date type".into());
    }
    match dist {
        Distribution::Uniform => Ok(()),
        Distribution::Normal { mu, sigma } | Distribution::LogNormal { mu, sigma } => {
            finite("mu", *mu)?;
            finite("sigma", *sigma)?;
            if *sigma < 0.0 {
                return Err(format!("@dist: sigma must not be negative, got {sigma}"));
            }
            Ok(())
        }
        Distribution::Exponential { lambda } => positive("lambda", *lambda),
        Distribution::Geometric { p } if !(*p > 0.0 && *p <= 1.0) => Err(format!(
            "@dist: p must be greater than 0 and at most 1, got {p}"
        )),
        Distribution::Geometric { .. } => Ok(()),
        Distribution::Zipf { s, n } => {
            positive("s", *s)?;
            if *n == Some(0) {
                return Err("@dist: N must be at least 1".into());
            }
            Ok(())
        }
        Distribution::Bimodal { peaks: (a, b) } => finite("peaks", *a).and(finite("peaks", *b)),
        Distribution::Categorical(weights) => {
            check_weights(weights.iter().copied()).map_err(|e| format!("@dist: {e}"))?;
            match choices(enums, field) {
                Some((count, _)) if count != weights.len() => Err(format!(
                    "@dist has {} weights for {count} values",
                    weights.len(),
                )),
                Some(_) => Ok(()),
                None => Err("@dist with plain weights needs an enum, bool or @values field".into()),
            }
        }
        Distribution::Weighted(weights) => {
            check_weights(weights.iter().map(|(_, w)| *w)).map_err(|e| format!("@dist: {e}"))?;
            if let Some((_, values)) = choices(enums, field) {
                if let Some((name, _)) = weights
                    .iter()
                    .find(|(name, _)| !values.values.contains(name.as_str()))
                {
                    return Err(format!("@dist: {name} is not one of the field's values"));
                }
            }
            Ok(())
        }
    }
}

/// How many values a field can take and which, when its type or `@values` lists them.
fn choices<'a>(enums: &EnumSets<'a>, field: &'a Field) -> Option<(usize, Rc<EnumSet<'a>>)> {
    let listed = field.decorators.iter().find_map(|d| match d {
        Decorator::Values(values) => Some(values),
        _ => None,
    });
    if let Some(values) = listed {
        let set = values.iter().map(String::as_str).collect();
        return Some((values.len(), Rc::new(set)));
    }
    let ty = element_type(&field.type_expr);
    if let TypeExpr::Primitive(PrimitiveType::Bool) = ty {
        return Some((2, Rc::new(["true", "false"].into_iter().collect())));
    }
    let set = enums.get(ty)?;
    let count = match ty {
        TypeExpr::Enum(EnumRef::Inline(values)) => values.len(),
        _ => set.values.len(),
    };
    Some((count, set))
}

/// A literal is the key of one row, so it does not fit a reference to several entities or rows.
fn check_names_one_row(user: &str, ty: &TypeExpr) -> Result<(), String> {
    if is_single_reference_type(ty) || !has_reference(ty) {
        Ok(())
    } else {
        Err(format!(
            "{user} does not fit a reference to several entities or rows"
        ))
    }
}

fn has_reference(ty: &TypeExpr) -> bool {
    match ty {
        TypeExpr::Reference(_) => true,
        TypeExpr::Compound(compound) => match compound {
            CompoundType::List(inner) | CompoundType::Nullable(inner) => has_reference(inner),
            CompoundType::Tuple(types) | CompoundType::Union(types) => {
                types.iter().any(has_reference)
            }
            CompoundType::Map(key, value) => has_reference(key) || has_reference(value),
        },
        _ => false,
    }
}

fn check_enum_weights(def: &EnumDef) -> Result<(), String> {
    if def.variants.iter().all(|v| v.weight.is_none()) {
        return Ok(());
    }
    check_weights(def.variants.iter().filter_map(|v| v.weight))
}

fn check_weights(weights: impl Iterator<Item = f64>) -> Result<(), String> {
    let mut total = 0.0;
    for weight in weights {
        if !weight.is_finite() || weight < 0.0 {
            return Err(format!("weight must not be negative, got {weight}"));
        }
        total += weight;
    }
    if total > 0.0 {
        Ok(())
    } else {
        Err("weights add up to 0".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(ty: PrimitiveType, decorators: Vec<Decorator>) -> Result<(), DatjitError> {
        let mut entity = crate::model::Entity::new("E");
        let field = Field::new("f", TypeExpr::Primitive(ty)).with_decorators(decorators);
        entity.fields.insert("f".into(), field);
        let mut doc = DdlDocument::new("test");
        doc.entities.insert("E".into(), entity);
        check_arguments(&doc)
    }

    fn range(lo: RangeValue, hi: RangeValue, exclusive: bool) -> Decorator {
        Decorator::Range {
            lo,
            hi,
            lo_exclusive: exclusive,
            hi_exclusive: exclusive,
        }
    }

    #[test]
    fn test_empty_ranges() {
        use RangeValue::{Date, Float, Int, Now, Relative};
        let int = PrimitiveType::Int(None);
        let date = PrimitiveType::DateTime;
        let time = PrimitiveType::Time;
        for (ty, lo, hi, exclusive, ok) in [
            (&int, Int(10), Int(1), false, false),
            (&int, Int(3), Int(3), false, true),
            (&int, Int(3), Int(4), true, false),
            (&int, Float(1.5), Float(1.5), true, false),
            (&date, Now, Relative("now-1d".into()), false, false),
            (&date, Relative("now-1y".into()), Now, false, true),
            (
                &date,
                Relative("now-1w".into()),
                Relative("now-8d".into()),
                false,
                false,
            ),
            (
                &date,
                Date("2024-02-01".into()),
                Date("2024-01-01".into()),
                false,
                false,
            ),
            (
                &time,
                Date("09:00:00".into()),
                Date("17:00:00".into()),
                false,
                true,
            ),
            (&date, Int(2020), Now, false, true),
        ] {
            let result = check(ty.clone(), vec![range(lo.clone(), hi.clone(), exclusive)]);
            assert_eq!(result.is_ok(), ok, "{lo:?}..{hi:?}");
        }
    }

    #[test]
    fn test_contradictory_min_and_max() {
        let min = |n| Decorator::Min {
            value: BoundTarget::Literal(RangeValue::Int(n)),
            exclusive: false,
        };
        let max = |n| Decorator::Max {
            value: BoundTarget::Literal(RangeValue::Int(n)),
            exclusive: false,
        };
        assert!(check(PrimitiveType::Int(None), vec![min(10), max(1)]).is_err());
        assert!(check(PrimitiveType::Int(None), vec![min(1), max(10)]).is_ok());
        let outside = range(RangeValue::Int(1), RangeValue::Int(5), false);
        assert!(check(PrimitiveType::Int(None), vec![outside, min(6)]).is_err());
    }

    #[test]
    fn test_distributions() {
        let dist = |ty, d| check(ty, vec![Decorator::Dist(d)]);
        let bool_ty = PrimitiveType::Bool;
        let float = PrimitiveType::Float(None);
        assert!(dist(bool_ty.clone(), Distribution::Categorical(vec![80.0, 20.0])).is_ok());
        assert!(dist(
            bool_ty.clone(),
            Distribution::Categorical(vec![70.0, 20.0, 10.0])
        )
        .is_err());
        assert!(dist(bool_ty.clone(), Distribution::Categorical(vec![0.0, 0.0])).is_err());
        assert!(dist(bool_ty, Distribution::Categorical(vec![-1.0, 2.0])).is_err());
        assert!(dist(float.clone(), Distribution::Categorical(vec![1.0, 2.0])).is_err());
        assert!(dist(float.clone(), Distribution::Exponential { lambda: 0.0 }).is_err());
        assert!(dist(float, Distribution::Geometric { p: 1.5 }).is_err());
    }

    #[test]
    fn test_scalar_arguments() {
        let int = PrimitiveType::Int(None);
        for bad in [
            Decorator::Len(5, 2),
            Decorator::Count(CountSpec::Range(5, 2)),
            Decorator::MultipleOf(0.0),
            Decorator::Correlated("f".into(), 1.5),
            Decorator::Paginated(0),
        ] {
            assert!(check(int.clone(), vec![bad.clone()]).is_err(), "{bad:?}");
        }
    }
}
