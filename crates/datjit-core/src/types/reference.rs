use serde::{Deserialize, Serialize};

/// Reference types that express relationships between entities.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReferenceType {
    /// `->Entity`, `->Entity?`, `->Entity.col`, `->Entity.col?` — foreign key (belongs-to)
    BelongsTo {
        target: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_field: Option<String>,
        optional: bool,
    },
    /// `->self`, `->self?`, `->self.col`, `->self.col?` — self-referential
    SelfRef {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_field: Option<String>,
        optional: bool,
    },
    /// `->[Entity]` or `->[Entity.col]` — has-many (reverse side)
    HasMany {
        target: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_field: Option<String>,
    },
    /// `<->Entity` or `<->Entity.col` — bidirectional many-to-many
    ManyToMany {
        target: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_field: Option<String>,
    },
    /// Legacy polymorphic reference representation (prefer `TypeExpr::Compound(CompoundType::Union)`).
    Polymorphic { targets: Vec<String> },
}

impl ReferenceType {
    /// Get the target entity name(s) for this reference.
    pub fn targets(&self) -> Vec<&str> {
        match self {
            ReferenceType::BelongsTo { target, .. } => vec![target.as_str()],
            ReferenceType::SelfRef { .. } => vec![],
            ReferenceType::HasMany { target, .. } => vec![target.as_str()],
            ReferenceType::ManyToMany { target, .. } => vec![target.as_str()],
            ReferenceType::Polymorphic { targets } => targets.iter().map(|s| s.as_str()).collect(),
        }
    }

    /// Get the alternate-key target column, if specified (`->Entity.col`).
    pub fn target_field(&self) -> Option<&str> {
        match self {
            ReferenceType::BelongsTo { target_field, .. }
            | ReferenceType::SelfRef { target_field, .. }
            | ReferenceType::HasMany { target_field, .. }
            | ReferenceType::ManyToMany { target_field, .. } => target_field.as_deref(),
            ReferenceType::Polymorphic { .. } => None,
        }
    }

    /// Whether this reference is optional (can be null).
    pub fn is_optional(&self) -> bool {
        match self {
            ReferenceType::BelongsTo { optional, .. } => *optional,
            ReferenceType::SelfRef { optional, .. } => *optional,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_belongs_to() {
        let r = ReferenceType::BelongsTo {
            target: "User".into(),
            target_field: None,
            optional: false,
        };
        assert_eq!(r.targets(), vec!["User"]);
        assert_eq!(r.target_field(), None);
        assert!(!r.is_optional());
    }

    #[test]
    fn test_belongs_to_alt_key() {
        let r = ReferenceType::BelongsTo {
            target: "User".into(),
            target_field: Some("custom_userid".into()),
            optional: false,
        };
        assert_eq!(r.targets(), vec!["User"]);
        assert_eq!(r.target_field(), Some("custom_userid"));
    }

    #[test]
    fn test_optional_belongs_to() {
        let r = ReferenceType::BelongsTo {
            target: "User".into(),
            target_field: None,
            optional: true,
        };
        assert!(r.is_optional());
    }

    #[test]
    fn test_self_ref() {
        let r = ReferenceType::SelfRef {
            target_field: None,
            optional: true,
        };
        assert!(r.targets().is_empty());
        assert!(r.is_optional());
    }

    #[test]
    fn test_polymorphic() {
        let r = ReferenceType::Polymorphic {
            targets: vec!["Post".into(), "Photo".into(), "Video".into()],
        };
        assert_eq!(r.targets(), vec!["Post", "Photo", "Video"]);
    }
}
