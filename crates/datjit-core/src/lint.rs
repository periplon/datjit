//! Warnings that need the types of fields: decorators that do nothing on a type, enum
//! values that do not exist, and misspelt decorator names.

use chrono::Duration;
use indexmap::IndexSet;

use crate::kinds::{element_type, kinds, Kind};
use crate::model::{BinaryOp, DdlDocument, Decorator, Entity, Expression, Field, PatternKind};
use crate::references::SEQ;
use crate::render::{render_decorator, render_type};
use crate::stateful::parse_series_config;
use crate::types::{CompoundType, PrimitiveType, ReferenceType, TypeExpr};
use crate::validate::null_cause;

/// Every decorator name that the parser knows.
pub const DECORATOR_NAMES: &[&str] = &[
    "after",
    "auto",
    "before",
    "cacheable",
    "cascade",
    "chain",
    "correlated",
    "count",
    "coverage",
    "default",
    "dependent_required",
    "deprecated",
    "derived",
    "dirty",
    "dist",
    "domain",
    "eager",
    "emax",
    "emin",
    "examples",
    "filterable",
    "from",
    "hidden",
    "id",
    "immutable",
    "index",
    "internal",
    "lazy",
    "len",
    "llm",
    "llm_values",
    "locale",
    "lookup",
    "map",
    "max",
    "min",
    "multiple_of",
    "no_delete",
    "not_empty",
    "null_rate",
    "optional",
    "paginated",
    "pattern",
    "primary",
    "profile",
    "range",
    "readonly",
    "render",
    "restrict",
    "searchable",
    "sensitive",
    "series",
    "set_null",
    "soft_delete",
    "sortable",
    "timestamps",
    "unique",
    "unique_items",
    "values",
    "versioned",
    "walk",
    "within",
    "write_only",
];

/// The known decorator that `name` is most likely a misspelling of.
fn similar_decorator(name: &str) -> Option<&'static str> {
    let name = name.to_lowercase().replace('-', "_");
    if name.chars().count() > 24 {
        return None;
    }
    let allowed = match name.chars().count() {
        0..=2 => 0,
        3..=5 => 1,
        _ => 2,
    };
    DECORATOR_NAMES
        .iter()
        .map(|known| (edits(&name, known), *known))
        .filter(|(distance, _)| *distance <= allowed)
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, known)| known)
}

/// Insertions, deletions, replacements and swaps of neighbours that turn `a` into `b`.
fn edits(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut before: Vec<usize> = Vec::new();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut row = vec![i];
        for j in 1..=b.len() {
            let replaced = previous[j - 1] + usize::from(a[i - 1] != b[j - 1]);
            let mut best = replaced.min(previous[j] + 1).min(row[j - 1] + 1);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(before[j - 2] + 1);
            }
            row.push(best);
        }
        before = std::mem::replace(&mut previous, row);
    }
    previous[b.len()]
}

pub(crate) fn unknown_decorator(name: &str) -> String {
    match similar_decorator(name) {
        Some(known) => format!("unknown decorator @{name} has no effect (did you mean @{known}?)"),
        None => format!("unknown decorator @{name} has no effect"),
    }
}

/// A decorator that the generator ignores on the type of `field`.
pub(crate) fn inert_on_type(
    doc: &DdlDocument,
    field: &Field,
    decorator: &Decorator,
) -> Option<String> {
    let ty = field.type_expr.unwrap_nullable();
    let has_values = field
        .decorators
        .iter()
        .any(|d| matches!(d, Decorator::Values(_)));
    let is_weighted = has_values && matches!(decorator, Decorator::Dist(_));
    if is_weighted || works_on(doc, ty, decorator) {
        return None;
    }
    let shown = render_decorator(decorator);
    let name = shown.split('(').next().unwrap_or_default();
    Some(format!("{name} has no effect on {}", render_type(ty)))
}

/// Whether `decorator` shapes some of the values of `ty`.
fn works_on(doc: &DdlDocument, ty: &TypeExpr, decorator: &Decorator) -> bool {
    let ty = ty.unwrap_nullable();
    if let TypeExpr::Compound(CompoundType::Union(members)) = ty {
        return members.iter().any(|ty| works_on(doc, ty, decorator));
    }
    let is_collection = matches!(
        ty,
        TypeExpr::Compound(CompoundType::List(_))
            | TypeExpr::Reference(ReferenceType::HasMany { .. } | ReferenceType::ManyToMany { .. })
    );
    let element = element_type(ty);
    let element_kinds = kinds(element);
    let may_be = |allowed: &[Kind]| {
        element_kinds
            .iter()
            .any(|kind| *kind == Kind::Untyped || allowed.contains(kind))
    };
    let is_enum = match element {
        TypeExpr::Enum(_) => true,
        TypeExpr::Named(name) => doc.enums.contains_key(name),
        _ => false,
    };
    let is_bytes = matches!(element, TypeExpr::Primitive(PrimitiveType::Bytes(_)));
    match decorator {
        Decorator::Count(_) | Decorator::UniqueItems => {
            is_collection || element_kinds.contains(&Kind::Untyped)
        }
        Decorator::Len(..) => is_collection || is_enum || is_bytes || may_be(&[Kind::Text]),
        Decorator::MultipleOf(_) => may_be(&[Kind::Number]),
        Decorator::Dist(_) => {
            !matches!(
                element,
                TypeExpr::Compound(CompoundType::Map(..) | CompoundType::Tuple(_))
                    | TypeExpr::Reference(_)
            ) && (is_enum || !matches!(element, TypeExpr::Named(_)))
        }
        _ => true,
    }
}

/// References that hold a column which does not identify a row, as `(problem, place)`.
pub(crate) fn unreliable_keys(doc: &DdlDocument) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let entities = doc.entities.iter().map(|(name, e)| (name, &e.fields));
    let types = doc.types.iter().map(|(name, t)| (name, &t.fields));
    for (owner, fields) in entities.chain(types) {
        for (fname, field) in fields.iter().filter(|(_, f)| f.inverse_field.is_none()) {
            let mut targets = IndexSet::new();
            collect_targets(&field.type_expr, owner, &mut targets);
            for target in targets {
                if let Some(problem) = doc.entities.get(target).and_then(key_problem) {
                    found.push((problem, format!("{owner}.{fname}")));
                }
            }
        }
    }
    found
}

/// Entities that `ty` refers to without naming a column.
fn collect_targets<'a>(ty: &'a TypeExpr, owner: &'a str, targets: &mut IndexSet<&'a str>) {
    match ty {
        TypeExpr::Reference(reference) if reference.target_field().is_none() => match reference {
            ReferenceType::SelfRef { .. } => {
                targets.insert(owner);
            }
            reference => targets.extend(reference.targets()),
        },
        TypeExpr::Compound(compound) => match compound {
            CompoundType::List(inner) | CompoundType::Nullable(inner) => {
                collect_targets(inner, owner, targets);
            }
            CompoundType::Map(key, value) => {
                collect_targets(key, owner, targets);
                collect_targets(value, owner, targets);
            }
            CompoundType::Tuple(types) | CompoundType::Union(types) => {
                types
                    .iter()
                    .for_each(|ty| collect_targets(ty, owner, targets));
            }
        },
        _ => {}
    }
}

/// Whether every row gets its own value of `expr`, which is `seq` with something added to it.
fn holds_seq(expr: &Expression) -> bool {
    match expr {
        Expression::FieldRef(path) => path.segments == [SEQ],
        Expression::FunctionCall { name, args } => name == "concat" && args.iter().any(holds_seq),
        Expression::BinaryOp {
            left,
            op: BinaryOp::Add,
            right,
        } => match (&**left, &**right) {
            (Expression::Literal(_), other) | (other, Expression::Literal(_)) => holds_seq(other),
            _ => false,
        },
        _ => false,
    }
}

fn key_problem(entity: &Entity) -> Option<String> {
    let key = entity.key_field()?;
    let ty = key.type_expr.unwrap_nullable();
    let is_numbered = |decorator: &Decorator| match decorator {
        Decorator::Pattern(PatternKind::Template(text)) => {
            text.contains("{uuid}") || text.contains("{seq}")
        }
        Decorator::Derived(expr) => !entity.has_column(SEQ) && holds_seq(expr),
        Decorator::Series {
            start,
            interval,
            jitter: None,
        } => {
            let step = match ty {
                TypeExpr::Primitive(PrimitiveType::Date) => Duration::days(1),
                _ => Duration::seconds(1),
            };
            parse_series_config(start, interval, None).is_ok_and(|series| series.interval >= step)
        }
        _ => false,
    };
    // An automatic date is the time of the run.
    let is_distinct = key.is_unique()
        || key.decorators.iter().any(is_numbered)
        || (key.is_auto() && !kinds(ty).contains(&Kind::Date))
        || matches!(ty, TypeExpr::Primitive(PrimitiveType::Uuid));
    let risk = match (is_distinct, null_cause(key).is_some()) {
        (true, false) => return None,
        (true, true) => "be null",
        (false, false) => "repeat",
        (false, true) => "repeat or be null",
    };
    let name = &entity.name;
    Some(format!(
        "{name} has no @primary field, so references to it hold {name}.{}, which may {risk}",
        key.name
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_similar_decorator() {
        for (typo, expected) in [
            ("uniqe", Some("unique")),
            ("rnage", Some("range")),
            ("Unique", Some("unique")),
            ("null-rate", Some("null_rate")),
            ("mim", Some("min")),
            ("primry", Some("primary")),
            ("soft_deleted", Some("soft_delete")),
            ("future_flag", None),
            ("pii", None),
            ("x", None),
        ] {
            assert_eq!(similar_decorator(typo), expected, "{typo}");
        }
        assert_eq!(similar_decorator(&"unique".repeat(20_000)), None);
    }
}
