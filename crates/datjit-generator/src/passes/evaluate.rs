//! Resolution of fields that read their siblings, in dependency order.

use std::collections::HashSet;

use indexmap::IndexMap;

use datjit_core::error::DatjitError;
use datjit_core::kinds::{kinds, Kind};
use datjit_core::model::decorator::Decorator;
use datjit_core::model::entity::{Entity, Field};
use datjit_core::validate::null_cause;
use datjit_core::value::Value;

use crate::coherence::refresh_derived;
use crate::context::GenerationContext;
use crate::correlated::apply_correlation;
use crate::expr_eval::{evaluate_expr, is_truthy, resolve_field_path};
use crate::field_gen::in_field;
use crate::passes::bounds::{apply_date_window, apply_numeric_bound, DateWindow};
use crate::passes::conform;
use crate::passes::lookup::apply_lookup;
use crate::passes::maps::{apply_value_map, is_mapped_once};
use crate::passes::order::EvaluationOrder;
use crate::repair::RowStreams;
use crate::rng::SeededRng;

/// Resolve every field of `row` in `order`, so each one reads the final value of its siblings.
///
/// Fields on a reference cycle are resolved a second time, once all of them have a value.
/// `replaced` names the fields that got another value after `@from` fields read them.
pub fn resolve_fields(
    entity: &Entity,
    order: &EvaluationOrder,
    row: &mut IndexMap<String, Value>,
    ctx: &mut GenerationContext<'_>,
    streams: &RowStreams,
    mut replaced: HashSet<String>,
) -> Result<(), DatjitError> {
    let last = order.fields.len();
    let cyclic: HashSet<usize> = order.cyclic.iter().copied().collect();
    let has_sources = entity
        .fields
        .values()
        .any(|f| f.decorators.iter().any(|d| matches!(d, Decorator::From(_))));
    for (pos, &idx) in order.fields.iter().chain(&order.cyclic).enumerate() {
        let Some((_, field)) = entity.fields.get_index(idx) else {
            continue;
        };
        let before = has_sources.then(|| row.get(&field.name).cloned()).flatten();
        let row_rng = streams.field(&field.name);
        refresh_derived(field, entity, row, ctx, row_rng, &replaced)?;
        // A cyclic field is reported once, on its second and final resolution.
        let is_final = pos >= last || !cyclic.contains(&idx);
        resolve_field(entity, field, row, ctx, row_rng, is_final)?;
        if has_sources && row.get(&field.name) != before.as_ref() {
            replaced.insert(field.name.clone());
        }
    }
    Ok(())
}

/// Resolve one field of `row` from its siblings and the rows it refers to. Constraints that
/// leave no value become a notice if this resolution `is_final`.
pub fn resolve_field(
    entity: &Entity,
    field: &Field,
    row: &mut IndexMap<String, Value>,
    ctx: &mut GenerationContext<'_>,
    row_rng: &SeededRng,
    is_final: bool,
) -> Result<(), DatjitError> {
    if let Some(source) = &field.discriminator_for {
        let kind = match row.get(source) {
            Some(Value::Ref(target, _)) => Some(Value::String(target.clone())),
            Some(Value::Null) => Some(Value::Null),
            _ => None,
        };
        if let Some(kind) = kind {
            row.insert(field.name.clone(), kind);
        }
        return Ok(());
    }
    apply_lookup(entity, field, row, ctx);
    evaluate_expression_field(entity, field, row, ctx).map_err(|e| in_field(entity, field, e))?;
    if !is_mapped_once(field) {
        apply_value_map(field, row);
    }
    if is_set_from_siblings(field) {
        if let Some(value) = row.get(&field.name).cloned() {
            let value = conform(value, entity, field, ctx)?;
            row.insert(field.name.clone(), value);
        }
    }
    // Correlations are kept by field name for the entity in progress only.
    if field
        .decorators
        .iter()
        .any(|d| matches!(d, Decorator::Correlated(..)))
    {
        apply_correlation(entity, field, row, ctx, row_rng)?;
    }

    let window = apply_date_window(entity, field, row, ctx, row_rng)?;
    let is_empty = window == DateWindow::Empty;
    let bounds_hold = is_empty || apply_numeric_bound(field, row, ctx.doc, ctx.clock.now());

    if is_final && is_empty {
        ctx.empty_window.get_or_insert_with(|| field.name.clone());
        ctx.note(format!(
            "{}.{}: @after/@before/@within and its bounds leave no common date",
            entity.name, field.name
        ));
    }
    if is_final && !bounds_hold {
        ctx.note(format!(
            "{}.{}: no value satisfies all of its @min/@max/@multiple_of",
            entity.name, field.name
        ));
    }
    if is_final && is_set_from_siblings(field) && !allows_null(field) {
        let value = row.get(&field.name);
        if value.is_some_and(|value| value.unwrap_ref().is_null()) {
            ctx.note(format!(
                "{}.{}: the computed value is null, but the type is not nullable",
                entity.name, field.name
            ));
        }
    }
    if is_final && is_set_from_siblings(field) && !has_allowed_length(field, row) {
        ctx.note(format!(
            "{}.{}: the computed value does not have the length that the field asks for",
            entity.name, field.name
        ));
    }
    Ok(())
}

fn allows_null(field: &Field) -> bool {
    null_cause(field).is_some() || kinds(&field.type_expr).contains(&Kind::Untyped)
}

/// Whether the text or list in `field` of `row` is as long as `@len` and `@not_empty` ask.
fn has_allowed_length(field: &Field, row: &IndexMap<String, Value>) -> bool {
    let length = match row.get(&field.name) {
        Some(Value::String(text)) => text.chars().count(),
        Some(Value::List(items)) => items.len(),
        _ => return true,
    };
    field.decorators.iter().all(|d| match d {
        Decorator::Len(lo, hi) => (*lo..=*hi).contains(&length),
        Decorator::NotEmpty => length > 0,
        _ => true,
    })
}

/// Whether each resolution gives `field` a new value, whatever was drawn for it.
pub(crate) fn is_set_from_siblings(field: &Field) -> bool {
    field.is_derived()
        || field.is_computed()
        || field.is_default_chain()
        || field
            .decorators
            .iter()
            .any(|d| matches!(d, Decorator::Lookup { .. } | Decorator::Map { .. }))
}

/// Evaluate the `@derived`, `default_chain:` or `compute:` expression of `field`, if any.
fn evaluate_expression_field(
    entity: &Entity,
    field: &Field,
    row: &mut IndexMap<String, Value>,
    ctx: &mut GenerationContext<'_>,
) -> Result<(), DatjitError> {
    if !(field.is_derived() || field.is_default_chain() || field.is_computed()) {
        return Ok(());
    }
    for dec in &field.decorators {
        let env = ctx.eval_env(Some(entity.name.as_str()), row);
        let val = match dec {
            Decorator::Derived(expr) => evaluate_expr(expr, &env)?,
            Decorator::DefaultChain {
                sources,
                when,
                fallback,
            } => {
                if let Some(cond) = when {
                    if !is_truthy(&evaluate_expr(cond, &env)?) {
                        continue;
                    }
                }
                let resolved = sources
                    .iter()
                    .map(|source| resolve_field_path(source, &env))
                    .find(|v| !v.is_null());
                match (resolved, fallback) {
                    (Some(v), _) => v,
                    (None, Some(fb)) => evaluate_expr(fb, &env)?,
                    (None, None) => Value::Null,
                }
            }
            Decorator::Compute(branches) => {
                let mut out = Value::Null;
                for branch in branches {
                    let taken = match &branch.when {
                        Some(cond) => is_truthy(&evaluate_expr(cond, &env)?),
                        None => true,
                    };
                    if taken {
                        out = evaluate_expr(&branch.value, &env)?;
                        break;
                    }
                }
                out
            }
            _ => continue,
        };
        row.insert(field.name.clone(), val);
    }
    Ok(())
}
