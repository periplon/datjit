//! Checks that the values a field is given literally can be values of that field.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::str::FromStr;

use rust_decimal::{Decimal, RoundingStrategy};

use crate::arguments::{compare_bounds, literal_bounds};
use crate::kinds::{
    decimal_limit, decimal_shape, element_type, int_limits, kinds, list_items, EnumSet, EnumSets,
    Kind,
};
use crate::model::{
    list_len, Decorator, Distribution, Expression, Field, LiteralValue, PatternKind, RangeValue,
};
use crate::regex_subset::RegexNode;
use crate::render::{render_decorator, render_literal, render_range_val, render_type};
use crate::temporal::{parse_temporal_utc, parse_time_of_day, Limits};
use crate::types::{CompoundType, PrimitiveType, ReferenceType, TypeExpr};
use crate::util::{join_some, strip_quotes};

/// Check every literal that a decorator of `field` makes a value of the field.
pub(crate) fn check_literals<'a>(enums: &EnumSets<'a>, field: &'a Field) -> Result<(), String> {
    let ty = element_type(&field.type_expr);
    let members = members(ty);
    let kinds = kinds(ty);
    let mut has_values = false;
    for decorator in &field.decorators {
        let mut given: Vec<(&str, String)> = Vec::new();
        match decorator {
            Decorator::Values(values) => {
                has_values = true;
                check_pattern(enums, field, values)?;
                given.extend(values.iter().map(|v| ("@values", v.clone())));
            }
            Decorator::Default(value) => match list_items(value, &field.type_expr) {
                Some(items) if !items.is_empty() && holds_lists(&field.type_expr) => {
                    return Err("@default: a list of lists can only be []".into());
                }
                Some(items) => {
                    check_items(field, &kinds, &items).map_err(|e| format!("@default: {e}"))?;
                    given.extend(items.into_iter().map(|text| ("@default", text)));
                }
                None => given.extend(literal_text(value, ty).map(|text| ("@default", text))),
            },
            Decorator::Derived(expr) => {
                given.extend(written_value(expr, ty).map(|text| ("@derived", text)));
            }
            Decorator::Compute(branches) => given.extend(
                branches
                    .iter()
                    .filter_map(|b| written_value(&b.value, ty).map(|text| ("compute", text))),
            ),
            Decorator::DefaultChain {
                fallback: Some(expr),
                ..
            } => {
                given.extend(written_value(expr, ty).map(|text| ("fallback", text)));
            }
            Decorator::Map {
                entries, default, ..
            } => given.extend(entries.values().chain(default).map(|v| ("@map", v.clone()))),
            // `@dist` has no effect on a map, which is a warning.
            Decorator::Dist(Distribution::Weighted(weights))
                if !matches!(
                    element_type(&field.type_expr),
                    TypeExpr::Compound(CompoundType::Map(..))
                ) =>
            {
                given.extend(weights.iter().map(|(text, _)| ("@dist", text.clone())));
            }
            _ => {}
        }
        let is_final = matches!(decorator, Decorator::Values(_) | Decorator::Default(_));
        for (user, text) in given {
            check_type(enums, &members, &text).map_err(|e| format!("{user}: {text} {e}"))?;
            let constraints = match is_final {
                true => check_constraints(field, ty, &kinds, &text),
                false => check_length(field, ty, &text),
            };
            constraints.map_err(|e| format!("{user}: {text} {e}"))?;
        }
    }
    if let (Some(names), false) = (enums.get(ty), has_values) {
        check_enum_lengths(field, &names)?;
    }
    Ok(())
}

/// Check a list or map given as a value against `@count`, `@len`, `@not_empty` and
/// `@unique_items`.
fn check_items(field: &Field, kinds: &[Kind], items: &[String]) -> Result<(), String> {
    let has = |wanted: fn(&Decorator) -> bool| field.decorators.iter().any(wanted);
    let is_map = matches!(
        field.type_expr.unwrap_nullable(),
        TypeExpr::Compound(CompoundType::Map(..))
    );
    let is_sized = !is_map && has(|d| matches!(d, Decorator::Count(_) | Decorator::Len(..)));
    let (lo, hi) = match is_sized {
        true => list_len(&field.decorators),
        false => (0, usize::MAX),
    };
    let lo = lo.max(usize::from(has(|d| matches!(d, Decorator::NotEmpty))));
    let given = items.len();
    if given < lo {
        return Err(format!("{given} items, but the field takes at least {lo}"));
    }
    if given > hi {
        return Err(format!("{given} items, but the field takes at most {hi}"));
    }
    if has(|d| matches!(d, Decorator::UniqueItems)) {
        let mut seen = HashSet::new();
        for text in items {
            let value = match (kinds, number(text)) {
                ([Kind::Number], Ok(n)) => n.normalize().to_string(),
                _ => text.clone(),
            };
            if !seen.insert(value) {
                return Err(format!(
                    "{text} is given twice, but the field has @unique_items"
                ));
            }
        }
    }
    Ok(())
}

/// `@values` beside `@pattern` lists some of its matches.
fn check_pattern(enums: &EnumSets<'_>, field: &Field, values: &[String]) -> Result<(), String> {
    let pattern = field.decorators.iter().find_map(|d| match d {
        Decorator::Pattern(pattern) => Some(pattern),
        _ => None,
    });
    let Some(pattern) = pattern else {
        return Ok(());
    };
    let regex = pattern.regex().map_err(|e| e.to_string())?;
    for value in values {
        let value = strip_quotes(value.trim());
        if !regex.matches_within(value, &enums.steps).unwrap_or(true) {
            return Err(format!("@values: {value} does not match @pattern"));
        }
        if !enums.spend(1) {
            break;
        }
    }
    Ok(())
}

/// Check the value of `on_violation.set` for `field`, if it is a literal.
pub(crate) fn check_set_value<'a>(
    enums: &EnumSets<'a>,
    field: &'a Field,
    value: &Expression,
) -> Result<(), String> {
    let ty = element_type(&field.type_expr);
    let Some(text) = written_value(value, ty) else {
        return Ok(());
    };
    check_type(enums, &members(ty), &text)
        .and_then(|()| check_length(field, ty, &text))
        .map_err(|e| format!("{text} {e}"))
}

fn holds_lists(ty: &TypeExpr) -> bool {
    let is_list = |ty: &TypeExpr| matches!(ty, TypeExpr::Compound(CompoundType::List(_)));
    matches!(ty.unwrap_nullable(), TypeExpr::Compound(CompoundType::List(item)) if is_list(item.unwrap_nullable()))
}

/// The text of an expression that is a single literal.
fn written_value(expr: &Expression, ty: &TypeExpr) -> Option<String> {
    match expr {
        Expression::Literal(value) => literal_text(value, ty),
        _ => None,
    }
}

/// The text of a literal, unless it fits `ty` in any case: null, or 0 and 1 for a `bool`.
fn literal_text(value: &LiteralValue, ty: &TypeExpr) -> Option<String> {
    match value {
        LiteralValue::Null => None,
        LiteralValue::Int(0 | 1) if matches!(ty, TypeExpr::Primitive(PrimitiveType::Bool)) => None,
        LiteralValue::String(text) => Some(text.clone()),
        value => Some(render_literal(value)),
    }
}

/// The types that a value of `ty` may have: the members of a union, or `ty` itself.
pub(crate) fn members(ty: &TypeExpr) -> Vec<&TypeExpr> {
    let mut members = Vec::new();
    let mut pending = vec![ty];
    while let Some(ty) = pending.pop() {
        match element_type(ty) {
            TypeExpr::Compound(CompoundType::Union(types)) => pending.extend(types),
            ty => members.push(ty),
        }
    }
    members
}

/// Check that `text` can be a value of one of the `members` of a type.
fn check_type<'a>(
    enums: &EnumSets<'a>,
    members: &[&'a TypeExpr],
    text: &str,
) -> Result<(), String> {
    match members {
        [ty] => check_member(enums, ty, text),
        members if !enums.spend(members.len() * (text.len() + 20)) => Ok(()),
        members => {
            let fits = |ty: &&'a TypeExpr| check_member(enums, ty, text).is_ok();
            match members.iter().any(fits) {
                true => Ok(()),
                false => Err("fits none of the types of the field".into()),
            }
        }
    }
}

fn check_member<'a>(enums: &EnumSets<'a>, ty: &'a TypeExpr, text: &str) -> Result<(), String> {
    if let Some(names) = enums.get(ty) {
        if names.values.contains(text) {
            return Ok(());
        }
        return Err(format!(
            "is not one of the enum values {}",
            join_some(&names.values)
        ));
    }
    let text = text.trim();
    let (fits, expected) = match (ty, kinds(ty)[..].first()) {
        _ if holds_no_literal(ty) => (false, render_expected(ty)),
        (_, Some(Kind::Number)) => (text.parse().is_ok_and(f64::is_finite), "a number"),
        (_, Some(Kind::Date)) => (
            parse_temporal_utc(text).is_some(),
            "a date (YYYY-MM-DD or an ISO 8601 date-time)",
        ),
        (_, Some(Kind::Time)) => (
            parse_time_of_day(text).is_some(),
            "a time (HH:MM or HH:MM:SS)",
        ),
        (TypeExpr::Primitive(PrimitiveType::Bool), _) => {
            let is_bool = ["true", "false"]
                .iter()
                .any(|b| text.eq_ignore_ascii_case(b));
            (is_bool, "true or false")
        }
        (TypeExpr::Primitive(PrimitiveType::Uuid), _) => {
            let digits = text.chars().filter(char::is_ascii_hexdigit).count();
            (digits >= 32, "a UUID")
        }
        (TypeExpr::Primitive(PrimitiveType::Duration), _) => (
            text.parse::<f64>().is_err(),
            "a duration (ISO 8601, such as PT2H30M)",
        ),
        _ => (true, ""),
    };
    match fits {
        true if fits_width(ty, text) => Ok(()),
        true => Err(format!("does not fit {}", render_type(ty))),
        false => Err(format!("is not {expected}")),
    }
}

/// Whether a literal cannot be a value of `ty`, which is no enum: a map, a tuple, an object, a
/// reference to many rows or `null`.
fn holds_no_literal(ty: &TypeExpr) -> bool {
    matches!(
        ty,
        TypeExpr::Compound(_)
            | TypeExpr::Named(_)
            | TypeExpr::Reference(ReferenceType::HasMany { .. } | ReferenceType::ManyToMany { .. })
            | TypeExpr::Primitive(PrimitiveType::Null)
    )
}

fn render_expected(ty: &TypeExpr) -> &'static str {
    match ty {
        TypeExpr::Compound(CompoundType::Map(..)) => "a map",
        TypeExpr::Compound(_) => "a tuple",
        TypeExpr::Named(_) => "an object",
        TypeExpr::Reference(_) => "a list of rows",
        _ => "null",
    }
}

/// Check that the text of `@pattern`, `@llm` or `@llm_values` can be a value of `field`.
pub(crate) fn check_text_source<'a>(
    enums: &EnumSets<'a>,
    field: &'a Field,
    decorator: &Decorator,
) -> Result<(), String> {
    let members = members(element_type(&field.type_expr));
    let (user, fits): (&str, Box<dyn Fn(&'a TypeExpr) -> bool + '_>) = match decorator {
        Decorator::Llm { .. } => ("@llm", Box::new(holds_free_text)),
        Decorator::LlmValues { .. } => ("@llm_values", Box::new(holds_free_text)),
        Decorator::Pattern(pattern) => {
            let (PatternKind::Regex(source) | PatternKind::Template(source)) = pattern;
            if !enums.spend(members.len() * source.len()) {
                return Ok(());
            }
            let regex = pattern.regex().map_err(|e| e.to_string())?;
            ("@pattern", Box::new(move |ty| may_match(enums, ty, &regex)))
        }
        _ => return Ok(()),
    };
    if members.iter().copied().any(fits) {
        return Ok(());
    }
    let ty = render_type(element_type(&field.type_expr));
    Err(match decorator {
        Decorator::Pattern(_) => format!("{user} matches no value of the type {ty}"),
        _ => format!("{user} writes text, which does not fit the type {ty}"),
    })
}

/// Whether any text can be a value of `ty`.
fn holds_free_text(ty: &TypeExpr) -> bool {
    matches!(ty, TypeExpr::Primitive(_) | TypeExpr::Semantic(_))
        && matches!(kinds(ty)[..], [Kind::Text | Kind::Untyped])
}

/// Whether a match of `regex` may be a value of `ty`, judged by the characters it needs.
fn may_match<'a>(enums: &EnumSets<'a>, ty: &'a TypeExpr, regex: &RegexNode) -> bool {
    if let Some(names) = enums.get(ty) {
        return regex.can_consist_of(&names.characters);
    }
    if holds_no_literal(ty) || matches!(ty, TypeExpr::Reference(_)) {
        return false;
    }
    // Characters that make up a value, and further ones that occur beside those.
    let (own, others) = match (ty, kinds(ty)[..].first()) {
        (_, Some(Kind::Number)) => ("0123456789+-. ", "eE_"),
        (_, Some(Kind::Date | Kind::Time)) => ("0123456789+-:. ", "TtZz"),
        (TypeExpr::Primitive(PrimitiveType::Bool), _) => ("truefalsTRUEFALS ", ""),
        (TypeExpr::Primitive(PrimitiveType::Uuid), _) => ("0123456789abcdefABCDEF- ", "{}urn:"),
        _ => return true,
    };
    let consists_of = |parts: &[&str]| {
        let characters = parts.iter().flat_map(|part| part.chars()).collect();
        regex.can_consist_of(&characters)
    };
    consists_of(&[own]) || (consists_of(&[own, others]) && !consists_of(&[others]))
}

/// A value outside the field's own literal bounds or length never comes out as written.
fn check_constraints(
    field: &Field,
    ty: &TypeExpr,
    kinds: &[Kind],
    text: &str,
) -> Result<(), String> {
    let value = match kinds {
        [Kind::Number] => {
            check_multiple(field, text.trim())?;
            match text.trim().parse() {
                Ok(n) => RangeValue::Int(n),
                Err(_) => match text.trim().parse() {
                    Ok(f) => RangeValue::Float(f),
                    Err(_) => return Ok(()),
                },
            }
        }
        [Kind::Date | Kind::Time] => {
            let limits = Limits::of(field);
            return match limits.as_ref().and_then(|limits| limits.excluding(text)) {
                Some(limit) => Err(outside(limit.name, limit.bound)),
                None => Ok(()),
            };
        }
        [Kind::Text] => return check_length(field, ty, text),
        _ => return Ok(()),
    };
    check_literal_bounds(field, &value)
}

/// Check a number against the literal bounds of `field`.
pub(crate) fn check_literal_bounds(field: &Field, value: &RangeValue) -> Result<(), String> {
    let (lowers, uppers) = literal_bounds(field);
    let sides = [(lowers, Ordering::Less), (uppers, Ordering::Greater)];
    for (bounds, beyond) in &sides {
        for (name, bound, exclusive) in bounds {
            let order = compare_bounds(value, bound);
            if order == Some(*beyond) || (*exclusive && order == Some(Ordering::Equal)) {
                return Err(outside(name, bound));
            }
        }
    }
    Ok(())
}

pub(crate) fn outside(name: &str, bound: &RangeValue) -> String {
    let bound = render_range_val(bound);
    format!("is outside {name}, which is limited by {bound}")
}

fn number(text: &str) -> Result<Decimal, rust_decimal::Error> {
    Decimal::from_str(text).or_else(|_| Decimal::from_scientific(text))
}

/// Whether a number, rounded as the generator does, has room in its `int(bits)` or
/// `decimal(precision, scale)`.
fn fits_width(ty: &TypeExpr, text: &str) -> bool {
    let (scale, lo, hi) = match ty {
        TypeExpr::Primitive(PrimitiveType::Int(bits)) => {
            let (lo, hi) = int_limits(*bits);
            (0, lo.into(), hi.into())
        }
        TypeExpr::Primitive(PrimitiveType::Decimal(precision, scale)) => {
            let (precision, scale) = decimal_shape(*precision, *scale);
            let max = Decimal::from_i128_with_scale(decimal_limit(precision), scale);
            (scale, -max, max)
        }
        _ => return true,
    };
    number(text).is_ok_and(|n| {
        let n = n.round_dp_with_strategy(scale, RoundingStrategy::MidpointAwayFromZero);
        (lo..=hi).contains(&n)
    })
}

fn check_multiple(field: &Field, text: &str) -> Result<(), String> {
    let Ok(value) = number(text) else {
        return Ok(());
    };
    for decorator in &field.decorators {
        let Decorator::MultipleOf(step) = decorator else {
            continue;
        };
        let rest = number(&step.to_string())
            .ok()
            .and_then(|step| value.checked_rem(step));
        if rest.is_some_and(|rest| !rest.is_zero()) {
            return Err(format!("is not a multiple of {step}, as @multiple_of asks"));
        }
    }
    Ok(())
}

/// `@len` and `string(n)` for the text of one value. On a list `@len` counts items.
fn check_length(field: &Field, ty: &TypeExpr, text: &str) -> Result<(), String> {
    let length = text.chars().count();
    if let TypeExpr::Primitive(PrimitiveType::String(Some(max))) = ty {
        if length > *max {
            return Err(format!("is longer than string({max}) allows"));
        }
    }
    match length_range(field) {
        Some((lo, hi)) if !(lo..=hi).contains(&length) => Err(format!(
            "does not have the length that {} asks for",
            render_decorator(&Decorator::Len(lo, hi))
        )),
        _ => Ok(()),
    }
}

fn check_enum_lengths(field: &Field, names: &EnumSet<'_>) -> Result<(), String> {
    let Some((lo, hi)) = length_range(field) else {
        return Ok(());
    };
    let misfit = [names.shortest, names.longest]
        .into_iter()
        .find(|v| !(lo..=hi).contains(&v.chars().count()));
    match misfit {
        Some(value) => Err(format!(
            "{} does not fit the enum value {value}",
            render_decorator(&Decorator::Len(lo, hi))
        )),
        None => Ok(()),
    }
}

fn length_range(field: &Field) -> Option<(usize, usize)> {
    let is_scalar = std::ptr::eq(
        field.type_expr.unwrap_nullable(),
        element_type(&field.type_expr),
    );
    field.decorators.iter().find_map(|d| match d {
        Decorator::Len(lo, hi) if is_scalar => Some((*lo, *hi)),
        _ => None,
    })
}
