use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Optional source location for parse and validation diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SourceLocation {
    pub file: Option<String>,
    pub line: usize,
    pub col: usize,
}

impl SourceLocation {
    pub fn new(file: Option<String>, line: usize, col: usize) -> Self {
        Self { file, line, col }
    }
}

impl fmt::Display for SourceLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.file {
            Some(file) if !file.is_empty() => write!(f, "{file}:{}:{}", self.line, self.col),
            _ => write!(f, "{}:{}", self.line, self.col),
        }
    }
}

fn format_validation_error(entity: Option<&str>, field: Option<&str>, message: &str) -> String {
    match (entity, field) {
        (Some(e), Some(f)) => format!("Validation error in {e}.{f}: {message}"),
        (Some(e), None) => format!("Validation error in {e}: {message}"),
        (None, Some(f)) => format!("Validation error in {f}: {message}"),
        (None, None) => format!("Validation error: {message}"),
    }
}

/// Central error type for the datjit system.
#[derive(Debug, Error)]
pub enum DatjitError {
    #[error("Parse error at {location}: {message}")]
    Parse { location: String, message: String },

    #[error("{}", format_validation_error(entity.as_deref(), field.as_deref(), message))]
    Validation {
        entity: Option<String>,
        field: Option<String>,
        message: String,
    },

    #[error("Unknown type: {0}")]
    UnknownType(String),

    #[error("Unknown entity reference: {0}")]
    UnknownEntity(String),

    #[error("Unknown enum reference: {0}")]
    UnknownEnum(String),

    #[error("Generation error: {0}")]
    Generation(String),

    #[error("Constraint violation: {0}")]
    ConstraintViolation(String),

    #[error("Constraint violation in {entity}: {message}")]
    ConstraintViolationAnnotated {
        entity: String,
        message: String,
        fields: Vec<String>,
    },

    #[error("Uniqueness exhausted for {entity}.{field} after {attempts} attempts")]
    UniquenessExhausted {
        entity: String,
        field: String,
        attempts: usize,
    },

    #[error("Circular dependency detected: {0}")]
    CircularDependency(String),

    #[error("Corpus error: {0}")]
    Corpus(String),

    #[error("Output error: {0}")]
    Output(String),

    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl DatjitError {
    pub fn parse(location: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Parse {
            location: location.into(),
            message: message.into(),
        }
    }

    pub fn validation(message: impl Into<String>) -> Self {
        Self::Validation {
            entity: None,
            field: None,
            message: message.into(),
        }
    }

    pub fn validation_entity(entity: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Validation {
            entity: Some(entity.into()),
            field: None,
            message: message.into(),
        }
    }

    pub fn validation_field(
        entity: impl Into<String>,
        field: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self::Validation {
            entity: Some(entity.into()),
            field: Some(field.into()),
            message: message.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_error_display() {
        let err = DatjitError::parse("entities.User.name", "invalid type expression");
        assert_eq!(
            err.to_string(),
            "Parse error at entities.User.name: invalid type expression"
        );
    }

    #[test]
    fn test_validation_error() {
        let err = DatjitError::validation("missing entity: Foo");
        assert_eq!(err.to_string(), "Validation error: missing entity: Foo");

        let err_ent = DatjitError::validation_entity("User", "duplicate index by_email");
        assert_eq!(
            err_ent.to_string(),
            "Validation error in User: duplicate index by_email"
        );

        let err_fld = DatjitError::validation_field("Order", "user", "reference target not found");
        assert_eq!(
            err_fld.to_string(),
            "Validation error in Order.user: reference target not found"
        );
    }

    #[test]
    fn test_source_location_display() {
        let loc = SourceLocation::new(Some("schema.yaml".into()), 12, 5);
        assert_eq!(loc.to_string(), "schema.yaml:12:5");

        let loc_no_file = SourceLocation::new(None, 3, 9);
        assert_eq!(loc_no_file.to_string(), "3:9");
    }
}
