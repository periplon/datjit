use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::error::DatjitError;
use crate::types::SemanticType;
use crate::value::Value;

/// A single entry returned from a corpus listing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CorpusEntry {
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<IndexMap<String, Value>>,
}

/// Port for providing corpus data for semantic type generation.
pub trait CorpusProvider {
    /// Sample a single value for a semantic type.
    fn sample(&self, semantic: &SemanticType, rng: &mut dyn RngCore) -> Result<Value, DatjitError>;

    /// Get available locales.
    fn available_locales(&self) -> Vec<String>;

    /// Set the active locale.
    fn set_locale(&mut self, locale: &str) -> Result<(), DatjitError>;

    /// Report whether this corpus provider can serve a semantic/custom key.
    fn has(&self, _key: &str) -> bool {
        false
    }

    /// Return all available keys served by this corpus provider.
    fn keys(&self) -> Vec<String> {
        Vec::new()
    }

    /// List entries for a locale and key.
    fn list(&self, _locale: &str, _key: &str) -> Result<Vec<CorpusEntry>, DatjitError> {
        Ok(Vec::new())
    }

    /// Sample a single value directly by corpus key name.
    fn sample_key(&self, _key: &str, _rng: &mut dyn RngCore) -> Result<Option<Value>, DatjitError> {
        Ok(None)
    }
}

/// Re-export rand::RngCore so adapters don't need to depend on rand directly.
pub use rand::RngCore;
