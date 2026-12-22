//! Locale of single fields (`@locale`) and warnings about locales without corpus data.

use indexmap::{IndexMap, IndexSet};

use datjit_core::model::decorator::Decorator;
use datjit_core::model::entity::Field;
use datjit_core::model::DdlDocument;
use datjit_core::types::{CompoundType, TypeExpr};

use crate::context::GenerationContext;
use crate::interval::semantic_number;

fn declared_locale(field: &Field) -> Option<&str> {
    field.decorators.iter().find_map(|d| match d {
        Decorator::Locale(name) => Some(name.as_str()),
        _ => None,
    })
}

/// The locale that `field` is sampled with, or `None` for the locale of the run.
///
/// `@locale(address)`, where `address` is one of the sibling `fields`, means the locale of
/// that field.
pub(crate) fn own_locale<'a>(
    field: &'a Field,
    fields: &'a IndexMap<String, Field>,
) -> Option<&'a str> {
    let name = declared_locale(field)?;
    match fields.get(name) {
        Some(sibling) => declared_locale(sibling).filter(|l| !fields.contains_key(*l)),
        None => Some(name),
    }
}

/// Warn once about every locale in use that the corpus has no data for.
pub(crate) fn warn_missing_locales(ctx: &GenerationContext<'_>) {
    let Some(corpus) = &ctx.corpus else {
        return;
    };
    let available = corpus.available_locales();
    if available.is_empty() {
        return;
    }
    let mut used: IndexSet<&str> = IndexSet::new();
    let entities = ctx.doc.entities.values().map(|e| &e.fields);
    let types = ctx.doc.types.values().map(|t| &t.fields);
    for fields in entities.chain(types) {
        for field in fields.values() {
            if reads_corpus(&field.type_expr, ctx.doc) {
                used.insert(own_locale(field, fields).unwrap_or(&ctx.locale));
            }
        }
    }
    for locale in used {
        if !available.iter().any(|a| a == locale) {
            ctx.warnings.warn(&format!(
                "no corpus data for locale {locale}, using the default data"
            ));
        }
    }
}

/// Whether values of `ty` are sampled from the corpus.
fn reads_corpus(ty: &TypeExpr, doc: &DdlDocument) -> bool {
    match ty {
        TypeExpr::Semantic(st) => semantic_number(st).is_none(),
        TypeExpr::Named(name) => doc.types.contains_key(name),
        TypeExpr::Compound(compound) => match compound {
            CompoundType::List(inner) | CompoundType::Nullable(inner) => reads_corpus(inner, doc),
            CompoundType::Tuple(types) | CompoundType::Union(types) => {
                types.iter().any(|t| reads_corpus(t, doc))
            }
            CompoundType::Map(key, value) => reads_corpus(key, doc) || reads_corpus(value, doc),
        },
        _ => false,
    }
}
