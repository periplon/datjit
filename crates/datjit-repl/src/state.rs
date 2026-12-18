//! Mutable REPL session configuration separated from I/O for pure unit testing.

use std::collections::BTreeMap;
use std::path::PathBuf;

use datjit_core::model::DdlDocument;
use datjit_core::ports::{GenerationProfile, SqlIndexMode};

/// Active state of a REPL session.
#[derive(Debug, Clone)]
pub struct SessionState {
    /// Most recently parsed DDL schema, if any.
    pub doc: Option<DdlDocument>,
    /// Filesystem path of `doc`, used by `reload`.
    pub path: Option<PathBuf>,
    /// Active output format (`json`, `csv`, `ndjson`, `yaml`, `sql`).
    pub format: String,
    /// Pretty-print toggle for formats that support it.
    pub pretty: bool,
    /// Optional deterministic seed override.
    pub seed: Option<u64>,
    /// Optional locale override.
    pub locale: Option<String>,
    /// Per-entity row count overrides (sorted deterministically).
    pub volumes: BTreeMap<String, usize>,
    /// SQL dialect forwarded to the SQL writer (`postgres`, `mysql`, `sqlite`).
    pub sql_dialect: String,
    /// SQL index emission mode (`manual`, `auto`, `none`).
    pub sql_indexes: SqlIndexMode,
    /// Output destination (`"stdout"` or a filesystem path).
    pub output: String,
    /// Optional entity filter restricting write output to one entity.
    pub entity_filter: Option<String>,
    /// Active generation profile (`realistic`, `edge`, `hostile`).
    pub profile: GenerationProfile,
    /// Optional global dirty-data corruption rate in `0.0..=1.0`.
    pub dirty_rate: Option<f64>,
    /// In-memory history of dispatched non-empty commands.
    pub history: Vec<String>,
}

impl SessionState {
    /// Construct a [`SessionState`] with documented REPL defaults.
    pub fn new() -> Self {
        Self {
            doc: None,
            path: None,
            format: "json".to_string(),
            pretty: false,
            seed: None,
            locale: None,
            volumes: BTreeMap::new(),
            sql_dialect: "postgres".to_string(),
            sql_indexes: SqlIndexMode::Manual,
            output: "stdout".to_string(),
            entity_filter: None,
            profile: GenerationProfile::Realistic,
            dirty_rate: None,
            history: Vec::new(),
        }
    }

    /// Build the interactive prompt string (`datjit[<domain>]> ` when loaded).
    pub fn prompt(&self) -> String {
        if let Some(doc) = &self.doc {
            if !doc.domain.is_empty() {
                return format!("datjit[{}]> ", doc.domain);
            }
        }
        "datjit> ".to_string()
    }
}

impl Default for SessionState {
    fn default() -> Self {
        Self::new()
    }
}
