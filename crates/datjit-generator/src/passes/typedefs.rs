//! Row passes for the values of reusable `types:`.
//!
//! The fields of a type read their siblings the way entity fields do: `@from`, `@lookup`, date
//! windows, sibling bounds, expressions and `@map` are resolved in dependency order, and
//! `@internal` fields are dropped at the end. Nested types are complete before the type that
//! contains them. A type without such decorators is left alone and draws nothing here.

use indexmap::IndexMap;

use datjit_core::error::DatjitError;
use datjit_core::model::entity::Entity;
use datjit_core::value::Value;

use crate::context::GenerationContext;
use crate::passes::evaluate::resolve_fields;
use crate::passes::maps::apply_own_maps;
use crate::passes::order::sibling_reads;
use crate::passes::render::apply_render_text;
use crate::repair::RowStreams;
use crate::rng::SeededRng;
use crate::tables::Shell;

/// Whether any field of the reusable type `typedef` is set from its siblings.
pub(crate) fn is_computed(typedef: &Entity) -> bool {
    typedef.fields.values().any(|f| {
        f.is_derived()
            || f.is_computed()
            || f.is_default_chain()
            || !sibling_reads(typedef, f).is_empty()
    })
}

/// Finish `obj`, a freshly drawn value of the reusable type that `shell` stands for.
pub(crate) fn resolve_typedef(
    shell: &Shell,
    obj: &mut IndexMap<String, Value>,
    ctx: &mut GenerationContext<'_>,
    rng: &SeededRng,
) -> Result<(), DatjitError> {
    let typedef = &shell.entity;
    if let Some(order) = &shell.order {
        apply_own_maps(typedef, obj);
        let streams = RowStreams::new(rng.clone());
        // `@from` fields were drawn on their own, so all of them are still to be derived.
        let replaced = shell.sources.clone();
        resolve_fields(typedef, order, obj, ctx, &streams, replaced)?;
    }
    for field in typedef.fields.values() {
        if field.is_internal() {
            obj.shift_remove(&field.name);
        } else if field.is_render_text() {
            apply_render_text(field, obj);
        }
    }
    Ok(())
}
