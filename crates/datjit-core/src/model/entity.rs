use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use super::decorator::Decorator;
use super::trigger::Trigger;
use crate::types::TypeExpr;

/// Origin of an entity index definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IndexSource {
    Manual,
    Inferred,
}

/// An index definition on an entity (either declared via `_indexes` or inferred during normalization).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Index {
    pub name: String,
    pub fields: Vec<String>,
    #[serde(default)]
    pub unique: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub where_clause: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    pub source: IndexSource,
}

/// An entity definition from the `entities:` section.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entity {
    pub name: String,
    /// Entity-level decorators from `_meta`
    pub meta: Vec<Decorator>,
    /// Fields in definition order
    pub fields: IndexMap<String, Field>,
    /// Coherence groups from `_coherence`
    pub coherence_groups: IndexMap<String, Vec<String>>,
    /// Triggers from `_triggers`
    pub triggers: Vec<Trigger>,
    /// Manual (`_indexes`) and inferred indexes
    #[serde(default)]
    pub indexes: Vec<Index>,
}

/// A field within an entity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Field {
    pub name: String,
    pub type_expr: TypeExpr,
    pub decorators: Vec<Decorator>,
    pub label: Option<String>,
    pub description: Option<String>,
    /// Synthetic companion discriminator field name for polymorphic references.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discriminator: Option<String>,
    /// Source polymorphic reference field name if this field is a synthetic discriminator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discriminator_for: Option<String>,
    /// For a reverse has-many (`posts: [Post]`), the reference field on the target entity
    /// that points back here. The field's type is then a `HasMany` reference that is not a
    /// generation dependency: its value is the set of target rows referring to this row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inverse_field: Option<String>,
    /// Whether the schema names that field, as in `[Post.author]`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_inverse_named: bool,
}

impl Entity {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            meta: Vec::new(),
            fields: IndexMap::new(),
            coherence_groups: IndexMap::new(),
            triggers: Vec::new(),
            indexes: Vec::new(),
        }
    }

    /// Columns that entity-level decorators add to the declared fields, each once.
    pub fn implicit_columns(&self) -> Vec<&'static str> {
        let mut columns = Vec::new();
        for decorator in &self.meta {
            let added: &[&str] = match decorator {
                Decorator::Timestamps => &["created_at", "updated_at"],
                Decorator::SoftDelete => &["deleted_at"],
                Decorator::Versioned => &["version"],
                _ => &[],
            };
            for column in added {
                if !columns.contains(column) {
                    columns.push(*column);
                }
            }
        }
        columns
    }

    /// Whether `name` is a declared field or an implicit column.
    pub fn has_column(&self, name: &str) -> bool {
        self.fields.contains_key(name) || self.implicit_columns().contains(&name)
    }

    /// Check if entity is readonly.
    pub fn is_readonly(&self) -> bool {
        self.meta.iter().any(|d| matches!(d, Decorator::Readonly))
    }

    /// Check if entity is immutable.
    pub fn is_immutable(&self) -> bool {
        self.meta.iter().any(|d| matches!(d, Decorator::Immutable))
    }

    /// The field whose value a reference to this entity holds when it names no column: the
    /// primary key, or else the first declared field that is part of the output.
    pub fn key_field(&self) -> Option<&Field> {
        let is_emitted = |field: &&Field| !field.is_internal() && field.inverse_field.is_none();
        self.primary_key()
            .filter(is_emitted)
            .or_else(|| self.fields.values().find(is_emitted))
    }

    /// Get the primary key field, if any.
    pub fn primary_key(&self) -> Option<&Field> {
        self.fields.values().find(|f| {
            f.decorators
                .iter()
                .any(|d| matches!(d, Decorator::Primary | Decorator::Id))
        })
    }
}

impl Field {
    pub fn new(name: impl Into<String>, type_expr: TypeExpr) -> Self {
        Self {
            name: name.into(),
            type_expr,
            decorators: Vec::new(),
            label: None,
            description: None,
            discriminator: None,
            discriminator_for: None,
            inverse_field: None,
            is_inverse_named: false,
        }
    }

    pub fn with_decorators(mut self, decorators: Vec<Decorator>) -> Self {
        self.decorators = decorators;
        self
    }

    pub fn is_auto(&self) -> bool {
        self.decorators.iter().any(|d| matches!(d, Decorator::Auto))
    }

    pub fn is_primary(&self) -> bool {
        self.decorators
            .iter()
            .any(|d| matches!(d, Decorator::Primary | Decorator::Id))
    }

    pub fn is_unique(&self) -> bool {
        self.decorators
            .iter()
            .any(|d| matches!(d, Decorator::Unique | Decorator::Primary | Decorator::Id))
    }

    pub fn is_optional(&self) -> bool {
        self.decorators
            .iter()
            .any(|d| matches!(d, Decorator::Optional))
    }

    pub fn is_derived(&self) -> bool {
        self.decorators
            .iter()
            .any(|d| matches!(d, Decorator::Derived(_)))
    }

    pub fn is_computed(&self) -> bool {
        self.decorators
            .iter()
            .any(|d| matches!(d, Decorator::Compute(_)))
    }

    pub fn is_default_chain(&self) -> bool {
        self.decorators
            .iter()
            .any(|d| matches!(d, Decorator::DefaultChain { .. }))
    }

    pub fn is_internal(&self) -> bool {
        self.decorators
            .iter()
            .any(|d| matches!(d, Decorator::Internal))
    }

    /// Report whether this field selects text rendering (`@render` or `@render(text)`).
    pub fn is_render_text(&self) -> bool {
        self.decorators.iter().any(|d| match d {
            Decorator::Render { mode } => mode.is_empty() || mode == "text",
            Decorator::Custom { name, raw_args } if name == "render" => {
                raw_args.is_empty() || raw_args[0] == "text"
            }
            _ => false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PrimitiveType;

    #[test]
    fn test_entity_new() {
        let e = Entity::new("User");
        assert_eq!(e.name, "User");
        assert!(e.fields.is_empty());
        assert!(e.meta.is_empty());
        assert!(e.indexes.is_empty());
    }

    #[test]
    fn test_primary_key() {
        let mut e = Entity::new("User");
        e.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid))
                .with_decorators(vec![Decorator::Primary]),
        );
        e.fields.insert(
            "name".into(),
            Field::new("name", TypeExpr::Primitive(PrimitiveType::String(None))),
        );
        let pk = e.primary_key().unwrap();
        assert_eq!(pk.name, "id");
    }

    #[test]
    fn test_field_flags() {
        let f = Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid))
            .with_decorators(vec![Decorator::Primary]);
        assert!(f.is_primary());
        assert!(f.is_unique());
        assert!(!f.is_auto());
        assert!(!f.is_optional());
    }
}
