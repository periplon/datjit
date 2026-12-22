use serde::{Deserialize, Serialize};

/// A semantic type that carries domain meaning beyond its underlying primitive.
/// Uses dot-notation namespaces: `person.full`, `address.city`, `email`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SemanticType {
    /// Top-level namespace: "person", "address", "email", "text", etc.
    pub namespace: String,
    /// Sub-tag within namespace: "full", "city", "". Empty for top-level like "email".
    pub tag: String,
    /// Parameters: e.g., currency("EUR"), text.paragraphs("3")
    pub params: Vec<String>,
    /// Domain scope from @domain() decorator
    pub domain: Option<String>,
}

impl SemanticType {
    pub fn new(namespace: impl Into<String>, tag: impl Into<String>) -> Self {
        Self {
            namespace: namespace.into(),
            tag: tag.into(),
            params: Vec::new(),
            domain: None,
        }
    }

    /// Full dotted name, e.g., "person.full" or "email"
    pub fn full_name(&self) -> String {
        if self.tag.is_empty() {
            self.namespace.clone()
        } else {
            format!("{}.{}", self.namespace, self.tag)
        }
    }

    /// Parse any lowercase identifier or lowercase dotted identifier (e.g. `custom.tag`
    /// or `email`) into a SemanticType without restricting to built-in namespaces.
    /// Validation against known semantic types and custom corpus overlays happens
    /// later in `validate_document`.
    pub fn parse_open(input: &str) -> Option<Self> {
        if input.is_empty() {
            return None;
        }
        let is_lower_ident = |seg: &str| {
            !seg.is_empty()
                && seg.chars().enumerate().all(|(i, c)| {
                    c.is_ascii_lowercase() || c == '_' || (i > 0 && c.is_ascii_digit())
                })
        };
        if !input.split('.').all(is_lower_ident) {
            return None;
        }
        if let Some((ns, tag)) = input.split_once('.') {
            Some(Self::new(ns, tag))
        } else {
            Some(Self::new(input, ""))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_dotted() {
        let st = SemanticType::parse_open("person.full").unwrap();
        assert_eq!(st.namespace, "person");
        assert_eq!(st.tag, "full");
        assert_eq!(st.full_name(), "person.full");
    }

    #[test]
    fn test_parse_top_level() {
        let st = SemanticType::parse_open("email").unwrap();
        assert_eq!(st.namespace, "email");
        assert_eq!(st.tag, "");
        assert_eq!(st.full_name(), "email");
    }

    #[test]
    fn test_parse_rejects_non_identifiers() {
        for bad in ["", "Person", "person..full", "1st", "a b"] {
            assert!(SemanticType::parse_open(bad).is_none(), "{bad:?}");
        }
    }
}
