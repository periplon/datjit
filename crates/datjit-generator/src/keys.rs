//! Which columns rows refer to each other by.

use std::collections::{BTreeMap, HashMap};

use indexmap::IndexMap;

use datjit_core::model::decorator::Decorator;
use datjit_core::model::entity::{Entity, Field};
use datjit_core::model::DdlDocument;
use datjit_core::types::{CompoundType, ReferenceType, TypeExpr};
use datjit_core::value::Value;

use crate::context::GenerationContext;
use crate::decorator_apply::parse_typed_literal;
use crate::field_gen::{choice_of_values, refer_to};
use crate::passes::lookup::row_index_by_key;
use crate::passes::render::apply_render_text_value;

/// Longest chain of keys that are references themselves.
const MAX_KEY_CHAIN: usize = 16;

/// Every column that a reference in `doc` holds values of, as `(entity, field)`, with the
/// first field that refers to it.
pub fn referenced_columns(doc: &DdlDocument) -> IndexMap<(String, String), String> {
    let mut columns = IndexMap::new();
    for entity in doc.entities.values() {
        for field in entity.fields.values() {
            let user = format!("{}.{}", entity.name, field.name);
            collect(doc, entity, &field.type_expr, &user, &mut columns);
        }
    }
    for typedef in doc.types.values() {
        // `self` in a reusable type names the type, which has no rows.
        let shell = Entity::new(&typedef.name);
        for field in typedef.fields.values() {
            let user = format!("{}.{}", typedef.name, field.name);
            collect(doc, &shell, &field.type_expr, &user, &mut columns);
        }
    }
    columns
}

fn collect(
    doc: &DdlDocument,
    entity: &Entity,
    ty: &TypeExpr,
    user: &str,
    columns: &mut IndexMap<(String, String), String>,
) {
    let mut add = |target: &str, column: Option<&str>| {
        let target = if target == "self" {
            entity.name.as_str()
        } else {
            target
        };
        let key = || Some(doc.entities.get(target)?.key_field()?.name.as_str());
        if let Some(column) = column.or_else(key) {
            columns
                .entry((target.to_string(), column.to_string()))
                .or_insert_with(|| user.to_string());
        }
    };
    match ty {
        TypeExpr::Reference(reference) => match reference {
            ReferenceType::BelongsTo {
                target,
                target_field,
                ..
            }
            | ReferenceType::HasMany {
                target,
                target_field,
            }
            | ReferenceType::ManyToMany {
                target,
                target_field,
            } => add(target, target_field.as_deref()),
            ReferenceType::SelfRef { target_field, .. } => add("self", target_field.as_deref()),
            ReferenceType::Polymorphic { targets } => {
                targets.iter().for_each(|target| add(target, None));
            }
        },
        TypeExpr::Compound(compound) => match compound {
            CompoundType::List(inner) | CompoundType::Nullable(inner) => {
                collect(doc, entity, inner, user, columns);
            }
            CompoundType::Map(key, value) => {
                collect(doc, entity, key, user, columns);
                collect(doc, entity, value, user, columns);
            }
            CompoundType::Tuple(parts) | CompoundType::Union(parts) => {
                for part in parts {
                    collect(doc, entity, part, user, columns);
                }
            }
        },
        _ => {}
    }
}

/// The referenced columns that are emitted as text, with the field that asks for it.
pub struct RenderedKeys<'a> {
    doc: &'a DdlDocument,
    fields: HashMap<(String, String), &'a Field>,
}

impl<'a> RenderedKeys<'a> {
    pub fn new(doc: &'a DdlDocument) -> Self {
        let columns = referenced_columns(doc).into_keys();
        let fields = columns
            .filter_map(|(entity, column)| {
                let field = rendered_key(doc, &entity, &column)?;
                Some(((entity, column), field))
            })
            .collect();
        Self { doc, fields }
    }

    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// Render every reference in `value`, which has the type `ty`, like the column it names.
    pub fn apply(&self, value: &mut Value, ty: &TypeExpr) {
        match (value, ty) {
            (Value::Ref(target, key), _) => {
                let named = named_column(ty, target);
                let column = named.or_else(|| {
                    let entity = self.doc.entities.get(target.as_str())?;
                    Some(entity.key_field()?.name.as_str())
                });
                let column = column.map(|column| (target.clone(), column.to_string()));
                if let Some(field) = column.and_then(|column| self.fields.get(&column)) {
                    **key = apply_render_text_value(key.unwrap_ref().clone(), field);
                }
            }
            (value, TypeExpr::Compound(CompoundType::Nullable(inner))) => self.apply(value, inner),
            (Value::List(items), TypeExpr::Compound(CompoundType::List(inner))) => {
                items.iter_mut().for_each(|item| self.apply(item, inner));
            }
            (Value::List(items), TypeExpr::Reference(_)) => {
                items.iter_mut().for_each(|item| self.apply(item, ty));
            }
            (Value::Tuple(items), TypeExpr::Compound(CompoundType::Tuple(parts))) => {
                for (item, part) in items.iter_mut().zip(parts) {
                    self.apply(item, part);
                }
            }
            (Value::Map(entries), TypeExpr::Compound(CompoundType::Map(_, inner))) => {
                for (_, item) in entries {
                    self.apply(item, inner);
                }
            }
            (Value::Map(entries), TypeExpr::Named(name)) => {
                let fields = self.doc.types.get(name).map(|typedef| &typedef.fields);
                for (name, item) in entries {
                    if let Some(field) = fields.and_then(|fields| fields.get(name)) {
                        self.apply(item, &field.type_expr);
                    }
                }
            }
            (value, TypeExpr::Compound(CompoundType::Union(parts))) => {
                for part in parts {
                    self.apply(value, part);
                }
            }
            _ => {}
        }
    }
}

/// The field that makes `column` of `entity` text: itself, or the key it refers to.
fn rendered_key<'a>(doc: &'a DdlDocument, entity: &str, column: &str) -> Option<&'a Field> {
    let mut field = doc.entities.get(entity)?.fields.get(column)?;
    let mut owner = entity;
    for _ in 0..MAX_KEY_CHAIN {
        if field.is_render_text() {
            return Some(field);
        }
        let TypeExpr::Reference(ReferenceType::BelongsTo {
            target,
            target_field,
            ..
        }) = field.type_expr.unwrap_nullable()
        else {
            return None;
        };
        if target != "self" {
            owner = target;
        }
        let next = doc.entities.get(owner)?;
        field = match target_field {
            Some(column) => next.fields.get(column)?,
            None => next.key_field()?,
        };
    }
    None
}

/// The column of `target` that `ty` names, if it names one.
fn named_column<'t>(ty: &'t TypeExpr, target: &str) -> Option<&'t str> {
    match ty {
        TypeExpr::Compound(CompoundType::Nullable(inner)) => named_column(inner, target),
        TypeExpr::Compound(CompoundType::Union(parts)) => {
            parts.iter().find_map(|part| named_column(part, target))
        }
        TypeExpr::Reference(ReferenceType::SelfRef { target_field, .. }) => target_field.as_deref(),
        TypeExpr::Reference(
            ReferenceType::BelongsTo {
                target: named,
                target_field,
                ..
            }
            | ReferenceType::HasMany {
                target: named,
                target_field,
            }
            | ReferenceType::ManyToMany {
                target: named,
                target_field,
            },
        ) if named == target || named == "self" => target_field.as_deref(),
        _ => None,
    }
}

/// The parents that `@values` lists for a reference, by position, and the chance of each to be
/// drawn, relative to the others.
pub type ListedParents = BTreeMap<usize, f64>;

/// The [`ListedParents`] of a reference to a single row of another entity.
pub fn listed_parents(
    field: &Field,
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
) -> Option<ListedParents> {
    let TypeExpr::Reference(ReferenceType::BelongsTo {
        target,
        target_field,
        ..
    }) = field.type_expr.unwrap_nullable()
    else {
        return None;
    };
    if target == "self" || target == &entity.name {
        return None;
    }
    let values = field.decorators.iter().find_map(|d| match d {
        Decorator::Values(values) => Some(values),
        _ => None,
    })?;
    // An impossible choice is reported when a value is drawn.
    let choice = choice_of_values(values, field, ctx).ok();
    let mut listed = ListedParents::new();
    for (idx, value) in values.iter().enumerate() {
        let value = parse_typed_literal(value, &field.type_expr);
        // A key that no row has is reported when it is drawn.
        if let Ok(parent @ Value::Ref(..)) = refer_to(value, field, entity, ctx) {
            let weight = choice.as_ref().map_or(1.0, |choice| choice.weight(idx));
            if let Some(row) = row_index_by_key(ctx, target, target_field.as_deref(), &parent) {
                *listed.entry(row).or_default() += weight;
            }
        }
    }
    Some(listed)
}
