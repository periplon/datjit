use indexmap::IndexMap;

use super::decorator::Decorator;
use super::document::{DdlDocument, DeleteStrategy, ToolOverrides};
use super::entity::{Entity, Field};
use crate::normalize::is_polymorphic_reference;
use crate::types::{PrimitiveType, ReferenceType, TypeExpr};

/// The full set of inferred CRUD tools for an entity.
#[derive(Debug, Clone)]
pub struct InferredTools {
    pub entity_name: String,
    pub list: Option<ListTool>,
    pub get: Option<GetTool>,
    pub create: Option<CreateTool>,
    pub update: Option<UpdateTool>,
    pub delete: Option<DeleteTool>,
    /// Sub-tools derived from has-many and many-to-many references.
    pub relationships: Vec<RelationshipTool>,
    /// Trigger metadata for field change propagation.
    pub triggers: Vec<TriggerInfo>,
}

/// Trigger metadata exported for MCP clients.
#[derive(Debug, Clone)]
pub struct TriggerInfo {
    /// Fields that fire this trigger.
    pub on_fields: Vec<String>,
    /// Fields that get recomputed.
    pub recomputed_fields: Vec<String>,
    /// Rules that get validated.
    pub validated_rules: Vec<String>,
}

/// A tool that works on the related rows of one record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelationshipTool {
    /// `Customer.orders`, `Post.tags.list`, `Post.tags.link` or `Post.tags.unlink`.
    pub name: String,
    pub action: RelationshipAction,
    /// Entity whose rows are listed, linked or unlinked.
    pub target: String,
    /// For a reverse has-many: the field of `target` to filter by, as in
    /// `Order.list(customer=<id>)`.
    pub filter: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelationshipAction {
    List,
    Link,
    Unlink,
}

/// List tool with filtering, sorting, searching, and pagination.
#[derive(Debug, Clone)]
pub struct ListTool {
    pub filters: Vec<String>,
    pub sorts: Vec<String>,
    pub search_fields: Vec<String>,
    pub page_size: usize,
    pub max_page_size: Option<usize>,
}

/// Get-by-id tool.
#[derive(Debug, Clone)]
pub struct GetTool {
    pub primary_key: String,
}

/// Create tool with required and optional fields.
#[derive(Debug, Clone)]
pub struct CreateTool {
    pub required_fields: Vec<String>,
    pub optional_fields: Vec<String>,
    /// Values used when a field is left out, from `tools.<Entity>.create.defaults`.
    pub defaults: IndexMap<String, String>,
}

/// Update tool with mutable fields.
#[derive(Debug, Clone)]
pub struct UpdateTool {
    pub mutable_fields: Vec<String>,
}

/// Delete tool with strategy.
#[derive(Debug, Clone)]
pub struct DeleteTool {
    pub strategy: String,
}

/// Infer the tools of every entity in `doc`, with named enums resolved and the `tools:`
/// overrides applied.
pub fn infer_document_tools(doc: &DdlDocument) -> Vec<InferredTools> {
    doc.entities
        .iter()
        .map(|(name, entity)| {
            let is_enum = |ty: &str| doc.enums.contains_key(ty) && !doc.types.contains_key(ty);
            let mut tools = infer(entity, &is_enum);
            if let Some(overrides) = doc.tools.get(name) {
                apply_overrides(&mut tools, entity, overrides);
            }
            tools
        })
        .collect()
}

/// Infer the tools of one entity from its definition alone. Named enums and `tools:`
/// overrides need the document: prefer [`infer_document_tools`].
pub fn infer_tools(entity: &Entity) -> InferredTools {
    infer(entity, &|_| false)
}

fn infer(entity: &Entity, is_enum: &dyn Fn(&str) -> bool) -> InferredTools {
    let has_meta = |wanted: &Decorator| entity.meta.contains(wanted);
    let can_create = !entity.is_readonly();
    let can_change = can_create && !entity.is_immutable();

    let primary_key = entity
        .primary_key()
        .map_or_else(|| "id".into(), |f| f.name.clone());
    let triggers = entity
        .triggers
        .iter()
        .map(|t| TriggerInfo {
            on_fields: t.on.clone(),
            recomputed_fields: t.recompute.clone(),
            validated_rules: t.validate.clone(),
        })
        .collect();

    InferredTools {
        entity_name: entity.name.clone(),
        list: Some(infer_list_tool(entity, is_enum)),
        get: Some(GetTool { primary_key }),
        create: can_create.then(|| infer_create_tool(entity)),
        update: can_change.then(|| infer_update_tool(entity)),
        delete: (can_change && !has_meta(&Decorator::NoDelete)).then(|| infer_delete_tool(entity)),
        relationships: infer_relationships(entity, can_change),
        triggers,
    }
}

fn infer_delete_tool(entity: &Entity) -> DeleteTool {
    let is_soft = entity.meta.contains(&Decorator::SoftDelete);
    DeleteTool {
        strategy: if is_soft { "soft" } else { "hard" }.into(),
    }
}

/// Apply explicit `tools:` settings. Configuring a tool that the entity's decorators rule
/// out brings it back; `disabled` removes it.
fn apply_overrides(tools: &mut InferredTools, entity: &Entity, overrides: &ToolOverrides) {
    if let Some(list) = &overrides.list {
        if list.disabled {
            tools.list = None;
        } else if let Some(tool) = &mut tools.list {
            if let Some(filters) = &list.filters {
                tool.filters.clone_from(filters);
            }
            if let Some(sorts) = &list.sorts {
                tool.sorts.clone_from(sorts);
            }
            tool.max_page_size = list.max_page_size;
            let page_size = list.page_size.unwrap_or(tool.page_size);
            tool.page_size = list.max_page_size.map_or(page_size, |m| page_size.min(m));
        }
    }
    if let Some(create) = &overrides.create {
        tools.create = (!create.disabled).then(|| {
            let inferred = infer_create_tool(entity);
            let defaults = create.defaults.clone().unwrap_or_default();
            let given = |list: &Option<Vec<String>>, name: &String| {
                list.as_ref().is_some_and(|names| names.contains(name))
            };
            let required = create.required.clone().unwrap_or_else(|| {
                let mut fields = inferred.required_fields.clone();
                fields.retain(|f| !given(&create.optional, f) && !defaults.contains_key(f));
                fields
            });
            let mut optional = create.optional.clone().unwrap_or_else(|| {
                let mut fields = inferred.optional_fields;
                fields.extend(inferred.required_fields);
                fields
            });
            for field in defaults.keys() {
                if !optional.contains(field) {
                    optional.push(field.clone());
                }
            }
            CreateTool {
                optional_fields: optional
                    .into_iter()
                    .filter(|f| !required.contains(f))
                    .collect(),
                required_fields: required,
                defaults,
            }
        });
    }
    if let Some(update) = &overrides.update {
        tools.update = (!update.disabled).then(|| {
            let mut mutable_fields = update
                .mutable
                .clone()
                .unwrap_or_else(|| infer_update_tool(entity).mutable_fields);
            let immutable = update.immutable.as_deref().unwrap_or_default();
            mutable_fields.retain(|f| !immutable.contains(f));
            UpdateTool { mutable_fields }
        });
    }
    if let Some(delete) = &overrides.delete {
        tools.delete = (!delete.disabled).then(|| match delete.strategy {
            Some(DeleteStrategy::Soft) => DeleteTool {
                strategy: "soft".into(),
            },
            Some(DeleteStrategy::Hard) => DeleteTool {
                strategy: "hard".into(),
            },
            None => infer_delete_tool(entity),
        });
    }
}

fn infer_relationships(entity: &Entity, can_change: bool) -> Vec<RelationshipTool> {
    let mut tools = Vec::new();
    for field in entity.fields.values().filter(|f| !f.is_internal()) {
        let name = format!("{}.{}", entity.name, field.name);
        let tool = |name: String, action, target: &String| RelationshipTool {
            name,
            action,
            target: match target.as_str() {
                "self" => entity.name.clone(),
                other => other.to_string(),
            },
            filter: field.inverse_field.clone(),
        };
        match field.type_expr.unwrap_nullable() {
            TypeExpr::Reference(ReferenceType::HasMany { target, .. }) => {
                tools.push(tool(name, RelationshipAction::List, target));
            }
            TypeExpr::Reference(ReferenceType::ManyToMany { target, .. }) => {
                tools.push(tool(
                    format!("{name}.list"),
                    RelationshipAction::List,
                    target,
                ));
                if can_change && !has(field, &Decorator::Immutable) {
                    tools.push(tool(
                        format!("{name}.link"),
                        RelationshipAction::Link,
                        target,
                    ));
                    tools.push(tool(
                        format!("{name}.unlink"),
                        RelationshipAction::Unlink,
                        target,
                    ));
                }
            }
            _ => {}
        }
    }
    tools
}

fn infer_list_tool(entity: &Entity, is_enum: &dyn Fn(&str) -> bool) -> ListTool {
    let mut filters = Vec::new();
    let mut sorts = Vec::new();
    let mut search_fields = Vec::new();
    let add_date = |name: &str, filters: &mut Vec<String>| {
        filters.extend([
            name.to_string(),
            format!("{name}_after"),
            format!("{name}_before"),
        ]);
    };

    for field in entity.fields.values() {
        let source = deciding_field(entity, field);
        if source.is_internal()
            || source.inverse_field.is_some()
            || has(source, &Decorator::WriteOnly)
        {
            continue;
        }
        if is_date_type(&field.type_expr) {
            add_date(&field.name, &mut filters);
        } else if is_filterable(field, is_enum) {
            filters.push(field.name.clone());
        }
        if is_sortable(field) {
            sorts.push(field.name.clone());
        }
        if has(field, &Decorator::Searchable) {
            search_fields.push(field.name.clone());
        }
    }
    for column in entity.implicit_columns() {
        if column.ends_with("_at") && !entity.fields.contains_key(column) {
            add_date(column, &mut filters);
            sorts.push(column.to_string());
        }
    }

    let page_size = entity.meta.iter().find_map(|d| match d {
        Decorator::Paginated(n) => Some(*n),
        _ => None,
    });
    ListTool {
        filters,
        sorts,
        search_fields,
        page_size: page_size.unwrap_or(DEFAULT_PAGE_SIZE),
        max_page_size: None,
    }
}

const DEFAULT_PAGE_SIZE: usize = 25;

fn has(field: &Field, wanted: &Decorator) -> bool {
    field.decorators.contains(wanted)
}

fn is_filterable(field: &Field, is_enum: &dyn Fn(&str) -> bool) -> bool {
    has(field, &Decorator::Filterable)
        || has(field, &Decorator::Index)
        || field.discriminator_for.is_some()
        || is_polymorphic_reference(&field.type_expr)
        || match field.type_expr.unwrap_nullable() {
            TypeExpr::Enum(_)
            | TypeExpr::Reference(_)
            | TypeExpr::Primitive(PrimitiveType::Bool) => true,
            TypeExpr::Named(name) => is_enum(name),
            _ => false,
        }
}

fn is_sortable(field: &Field) -> bool {
    has(field, &Decorator::Sortable)
        || field.is_primary()
        || is_date_type(&field.type_expr)
        || (has(field, &Decorator::Index) && is_numeric_type(&field.type_expr))
}

fn is_date_type(ty: &TypeExpr) -> bool {
    matches!(
        ty.unwrap_nullable(),
        TypeExpr::Primitive(PrimitiveType::Date | PrimitiveType::DateTime)
    )
}

fn is_numeric_type(ty: &TypeExpr) -> bool {
    matches!(
        ty.unwrap_nullable(),
        TypeExpr::Primitive(
            PrimitiveType::Int(_) | PrimitiveType::Float(_) | PrimitiveType::Decimal(_, _)
        )
    )
}

/// Whether a client supplies the value: not generated, computed, hidden from the output, or
/// the reverse side of another entity's reference.
fn is_input(field: &Field) -> bool {
    !(field.is_auto()
        || field.is_primary()
        || field.is_derived()
        || field.is_computed()
        || field.is_default_chain()
        || field.is_internal()
        || field.inverse_field.is_some())
}

/// The field that decides how `field` is treated: a synthetic `<ref>_type` discriminator
/// follows the reference it belongs to.
fn deciding_field<'a>(entity: &'a Entity, field: &'a Field) -> &'a Field {
    field
        .discriminator_for
        .as_ref()
        .and_then(|source| entity.fields.get(source))
        .unwrap_or(field)
}

fn may_be_omitted(field: &Field) -> bool {
    let is_nullable = field.type_expr.unwrap_nullable() != &field.type_expr;
    is_nullable
        || field.is_optional()
        || field
            .decorators
            .iter()
            .any(|d| matches!(d, Decorator::Default(_)))
        || matches!(
            &field.type_expr,
            TypeExpr::Reference(r) if r.is_optional()
                || matches!(r, ReferenceType::HasMany { .. } | ReferenceType::ManyToMany { .. })
        )
}

fn infer_create_tool(entity: &Entity) -> CreateTool {
    let (optional, required): (Vec<&Field>, Vec<&Field>) = entity
        .fields
        .values()
        .filter(|f| is_input(deciding_field(entity, f)))
        .partition(|f| may_be_omitted(deciding_field(entity, f)));
    let names = |fields: Vec<&Field>| fields.into_iter().map(|f| f.name.clone()).collect();
    CreateTool {
        required_fields: names(required),
        optional_fields: names(optional),
        defaults: IndexMap::new(),
    }
}

fn infer_update_tool(entity: &Entity) -> UpdateTool {
    let mutable_fields = entity
        .fields
        .values()
        .filter(|field| {
            let field = deciding_field(entity, field);
            is_input(field) && !has(field, &Decorator::Immutable)
        })
        .map(|field| field.name.clone())
        .collect();
    UpdateTool { mutable_fields }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::decorator::{Expression, FieldPath, LiteralValue};
    use crate::types::type_expr::EnumRef;
    use indexmap::IndexMap;

    fn make_entity(name: &str, meta: Vec<Decorator>, fields: Vec<Field>) -> Entity {
        let mut field_map = IndexMap::new();
        for f in fields {
            field_map.insert(f.name.clone(), f);
        }
        Entity {
            name: name.into(),
            meta,
            fields: field_map,
            coherence_groups: IndexMap::new(),
            triggers: Vec::new(),
            indexes: Vec::new(),
        }
    }

    #[test]
    fn test_readonly_entity() {
        let entity = make_entity(
            "AuditLog",
            vec![Decorator::Readonly],
            vec![
                Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid))
                    .with_decorators(vec![Decorator::Primary]),
                Field::new("message", TypeExpr::Primitive(PrimitiveType::String(None))),
            ],
        );

        let tools = infer_tools(&entity);
        assert_eq!(tools.entity_name, "AuditLog");
        assert!(tools.list.is_some());
        assert!(tools.get.is_some());
        assert!(tools.create.is_none());
        assert!(tools.update.is_none());
        assert!(tools.delete.is_none());
    }

    #[test]
    fn test_immutable_entity() {
        let entity = make_entity(
            "Event",
            vec![Decorator::Immutable],
            vec![
                Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid))
                    .with_decorators(vec![Decorator::Primary]),
                Field::new("payload", TypeExpr::Primitive(PrimitiveType::String(None))),
            ],
        );

        let tools = infer_tools(&entity);
        assert!(tools.list.is_some());
        assert!(tools.get.is_some());
        assert!(tools.create.is_some());
        assert!(tools.update.is_none());
        assert!(tools.delete.is_none());
    }

    #[test]
    fn test_normal_entity_full_crud() {
        let entity = make_entity(
            "User",
            vec![],
            vec![
                Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid))
                    .with_decorators(vec![Decorator::Primary]),
                Field::new("email", TypeExpr::Primitive(PrimitiveType::String(None)))
                    .with_decorators(vec![Decorator::Unique, Decorator::Searchable]),
                Field::new("name", TypeExpr::Primitive(PrimitiveType::String(None)))
                    .with_decorators(vec![Decorator::Searchable]),
                Field::new("is_active", TypeExpr::Primitive(PrimitiveType::Bool)),
                Field::new("created_at", TypeExpr::Primitive(PrimitiveType::DateTime))
                    .with_decorators(vec![Decorator::Auto]),
                Field::new(
                    "status",
                    TypeExpr::Enum(EnumRef::Inline(vec!["active".into(), "inactive".into()])),
                ),
                Field::new("bio", TypeExpr::Primitive(PrimitiveType::String(None)))
                    .with_decorators(vec![Decorator::Optional]),
                Field::new("score", TypeExpr::Primitive(PrimitiveType::Int(None))).with_decorators(
                    vec![Decorator::Index, Decorator::Default(LiteralValue::Int(0))],
                ),
            ],
        );

        let tools = infer_tools(&entity);

        // All CRUD tools should be present
        assert!(tools.list.is_some());
        assert!(tools.get.is_some());
        assert!(tools.create.is_some());
        assert!(tools.update.is_some());
        assert!(tools.delete.is_some());

        let list = tools.list.unwrap();
        // is_active (bool), created_at (datetime), status (enum), score (@index) should be filterable
        assert!(list.filters.contains(&"is_active".into()));
        assert!(list.filters.contains(&"created_at".into()));
        assert!(list.filters.contains(&"created_at_after".into()));
        assert!(list.filters.contains(&"created_at_before".into()));
        assert!(list.filters.contains(&"status".into()));
        assert!(list.filters.contains(&"score".into()));

        // Search fields
        assert!(list.search_fields.contains(&"email".into()));
        assert!(list.search_fields.contains(&"name".into()));

        // Sorts: id (@primary), created_at (datetime), score (numeric @index)
        assert!(list.sorts.contains(&"id".into()));
        assert!(list.sorts.contains(&"created_at".into()));
        assert!(list.sorts.contains(&"score".into()));

        // Create: @auto and @primary excluded
        let create = tools.create.unwrap();
        assert!(create.required_fields.contains(&"email".into()));
        assert!(create.required_fields.contains(&"name".into()));
        assert!(create.required_fields.contains(&"status".into()));
        assert!(create.required_fields.contains(&"is_active".into()));
        // @optional and @default fields are optional
        assert!(create.optional_fields.contains(&"bio".into()));
        assert!(create.optional_fields.contains(&"score".into()));
        // @auto field excluded entirely
        assert!(!create.required_fields.contains(&"created_at".into()));
        assert!(!create.optional_fields.contains(&"created_at".into()));
        // @primary field excluded entirely
        assert!(!create.required_fields.contains(&"id".into()));

        // Update: exclude @auto, @primary, @immutable, @derived
        let update = tools.update.unwrap();
        assert!(update.mutable_fields.contains(&"email".into()));
        assert!(update.mutable_fields.contains(&"name".into()));
        assert!(!update.mutable_fields.contains(&"id".into()));
        assert!(!update.mutable_fields.contains(&"created_at".into()));

        // Delete: hard (no @soft_delete)
        let delete = tools.delete.unwrap();
        assert_eq!(delete.strategy, "hard");
    }

    #[test]
    fn test_soft_delete_entity() {
        let entity = make_entity(
            "Post",
            vec![Decorator::SoftDelete],
            vec![
                Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid))
                    .with_decorators(vec![Decorator::Primary]),
                Field::new("title", TypeExpr::Primitive(PrimitiveType::String(None))),
            ],
        );

        let tools = infer_tools(&entity);
        let delete = tools.delete.unwrap();
        assert_eq!(delete.strategy, "soft");
    }

    #[test]
    fn test_no_delete_entity() {
        let entity = make_entity(
            "LegalRecord",
            vec![Decorator::NoDelete],
            vec![
                Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid))
                    .with_decorators(vec![Decorator::Primary]),
                Field::new("content", TypeExpr::Primitive(PrimitiveType::String(None))),
            ],
        );

        let tools = infer_tools(&entity);
        assert!(tools.list.is_some());
        assert!(tools.get.is_some());
        assert!(tools.create.is_some());
        assert!(tools.update.is_some());
        assert!(tools.delete.is_none());
    }

    #[test]
    fn test_derived_and_immutable_fields() {
        let entity = make_entity(
            "OrderLine",
            vec![],
            vec![
                Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid))
                    .with_decorators(vec![Decorator::Primary]),
                Field::new("qty", TypeExpr::Primitive(PrimitiveType::Int(None))),
                Field::new("price", TypeExpr::Primitive(PrimitiveType::Decimal(10, 2)))
                    .with_decorators(vec![Decorator::Immutable]),
                Field::new("total", TypeExpr::Primitive(PrimitiveType::Decimal(10, 2)))
                    .with_decorators(vec![Decorator::Derived(Expression::FieldRef(
                        FieldPath::parse("qty"),
                    ))]),
            ],
        );

        let tools = infer_tools(&entity);

        // Create: derived excluded, immutable field is still included
        let create = tools.create.unwrap();
        assert!(create.required_fields.contains(&"qty".into()));
        assert!(create.required_fields.contains(&"price".into()));
        assert!(!create.required_fields.contains(&"total".into()));
        assert!(!create.optional_fields.contains(&"total".into()));

        // Update: @immutable and @derived fields excluded
        let update = tools.update.unwrap();
        assert!(update.mutable_fields.contains(&"qty".into()));
        assert!(!update.mutable_fields.contains(&"price".into()));
        assert!(!update.mutable_fields.contains(&"total".into()));
    }

    #[test]
    fn test_paginated_entity() {
        let entity = make_entity(
            "Product",
            vec![Decorator::Paginated(50)],
            vec![
                Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid))
                    .with_decorators(vec![Decorator::Primary]),
                Field::new("name", TypeExpr::Primitive(PrimitiveType::String(None)))
                    .with_decorators(vec![Decorator::Sortable]),
            ],
        );

        let tools = infer_tools(&entity);
        let list = tools.list.unwrap();
        assert_eq!(list.page_size, 50);
        assert!(list.sorts.contains(&"name".into()));
        assert!(list.sorts.contains(&"id".into()));
    }
}
