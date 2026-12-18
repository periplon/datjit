//! Per-run mutable generation state, completely decoupled from concrete corpus/LLM adapters.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use indexmap::IndexMap;

use datjit_core::model::DdlDocument;
use datjit_core::ports::{Clock, CorpusProvider, GenerationProfile, LlmProvider, WarningSink};
use datjit_core::value::Value;

use crate::expr_eval::EvalEnv;

/// Snapshot of an entity's uniqueness sets for transactional rollback across `@strict` rule retries.
pub type UniqueSnapshot = Vec<(String, HashSet<Value>)>;

/// Snapshot of an entity's `{seq}` / `@auto` counters for transactional rollback across `@strict` rule retries.
pub type CounterSnapshot = Vec<(String, u64)>;

/// Mutable state scoped to a single `generate_with_options` invocation.
pub struct GenerationContext<'a> {
    /// Immutable schema document being generated.
    pub doc: &'a DdlDocument,
    /// Resolved active locale for this run.
    pub locale: String,
    /// Already-generated rows per entity.
    pub generated: IndexMap<String, Vec<IndexMap<String, Value>>>,
    /// Primary-key field name per entity (for entities declaring `@primary` or `@id`).
    pub pk_map: IndexMap<String, String>,
    /// Unique value sets: `(entity_name, field_name) -> set of used non-null values`.
    pub unique_sets: HashMap<(String, String), HashSet<Value>>,
    /// Per-field `{seq}` and `@auto` counters keyed by `"{entity}.{field}"`.
    pub counters: HashMap<String, u64>,
    /// Optional injected corpus provider port.
    pub corpus: Option<Arc<dyn CorpusProvider>>,
    /// Optional injected LLM provider port.
    pub llm: Option<Arc<dyn LlmProvider>>,
    /// Deterministic clock port.
    pub clock: Arc<dyn Clock>,
    /// Warning sink port for `@warn` rules and runtime notices (e.g. `@coverage`).
    pub warnings: Arc<dyn WarningSink>,
    /// Active generation profile (`realistic`, `edge`, or `hostile`).
    pub profile: GenerationProfile,
    /// Entities whose full row set (including post-passes) is final.
    ///
    /// Lookup indexes are ONLY memoized for entities in `completed`; in-progress
    /// entities (self-references) always perform a fresh linear scan so partial
    /// snapshots never poison later rows or downstream entities.
    pub completed: HashSet<String>,
    /// Memoized lookup index keyed by `"{entity}\0{join_col}"` -> `(lookup_key -> row_index)`
    /// into `self.generated[entity]`. Populated lazily only for `completed` entities.
    pub lookup_index: HashMap<String, HashMap<String, usize>>,
}

impl<'a> GenerationContext<'a> {
    /// Construct a fresh run context from an immutable document and injected ports.
    pub fn new(
        doc: &'a DdlDocument,
        locale: String,
        corpus: Option<Arc<dyn CorpusProvider>>,
        llm: Option<Arc<dyn LlmProvider>>,
        clock: Arc<dyn Clock>,
        warnings: Arc<dyn WarningSink>,
    ) -> Self {
        let pk_map = build_primary_key_map(doc);
        Self {
            doc,
            locale,
            generated: IndexMap::new(),
            pk_map,
            unique_sets: HashMap::new(),
            counters: HashMap::new(),
            corpus,
            llm,
            clock,
            warnings,
            profile: GenerationProfile::Realistic,
            completed: HashSet::new(),
            lookup_index: HashMap::new(),
        }
    }

    /// Configure the active [`GenerationProfile`] for this generation context.
    pub fn with_profile(mut self, profile: GenerationProfile) -> Self {
        self.profile = profile;
        self
    }

    /// Mark `entity` as completed so cross-row lookup indexes may be memoized for it.
    pub fn mark_completed(&mut self, entity: &str) {
        self.completed.insert(entity.to_string());
    }

    /// Increment and return the next 1-based counter for `key` (typically `"{entity}.{field}"`).
    pub fn next_counter(&mut self, key: &str) -> u64 {
        let counter = self.counters.entry(key.to_string()).or_insert(0);
        *counter += 1;
        *counter
    }

    /// Check if `value` is unique for `(entity, field)` and record it.
    ///
    /// `Value::Null` is exempt from uniqueness collisions (matching SQL `UNIQUE`
    /// semantics so `@unique @null_rate(p)` works cleanly).
    pub fn check_and_insert_unique(&mut self, entity: &str, field: &str, value: &Value) -> bool {
        if value.is_null() {
            return true;
        }
        let key = (entity.to_string(), field.to_string());
        let set = self.unique_sets.entry(key).or_default();
        set.insert(value.clone())
    }

    /// Capture a transactional snapshot of all uniqueness sets belonging to `entity`.
    pub fn snapshot_entity_unique(&self, entity: &str) -> UniqueSnapshot {
        self.unique_sets
            .iter()
            .filter(|((ent, _), _)| ent == entity)
            .map(|((_, field), set)| (field.clone(), set.clone()))
            .collect()
    }

    /// Restore `entity`'s uniqueness sets from a previously captured [`UniqueSnapshot`].
    pub fn restore_entity_unique(&mut self, entity: &str, snapshot: UniqueSnapshot) {
        self.unique_sets.retain(|(ent, _), _| ent != entity);
        for (field, set) in snapshot {
            self.unique_sets.insert((entity.to_string(), field), set);
        }
    }

    /// Capture a transactional snapshot of all counters belonging to `entity` (`"{entity}.*"`).
    pub fn snapshot_entity_counters(&self, entity: &str) -> CounterSnapshot {
        let prefix = format!("{entity}.");
        self.counters
            .iter()
            .filter(|(k, _)| k.starts_with(&prefix))
            .map(|(k, v)| (k.clone(), *v))
            .collect()
    }

    /// Restore `entity`'s counters from a previously captured [`CounterSnapshot`].
    pub fn restore_entity_counters(&mut self, entity: &str, snapshot: CounterSnapshot) {
        let prefix = format!("{entity}.");
        self.counters.retain(|k, _| !k.starts_with(&prefix));
        for (k, v) in snapshot {
            self.counters.insert(k, v);
        }
    }

    /// Build an [`EvalEnv`] bound to this context, `entity_name`, and `row`.
    pub fn eval_env<'b>(
        &'b self,
        entity_name: Option<&'b str>,
        row: &'b IndexMap<String, Value>,
    ) -> EvalEnv<'b> {
        EvalEnv {
            entity_name,
            row,
            all_data: &self.generated,
            pk_map: &self.pk_map,
            doc: Some(self.doc),
            now: self.clock.now(),
        }
    }

    /// Get all already-generated rows for `entity`.
    pub fn entity_rows(&self, entity: &str) -> &[IndexMap<String, Value>] {
        self.generated.get(entity).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Resolve the foreign-key cell value from a target `row`:
    /// 1. Alternate-key `target_field` when explicitly specified (`->Entity.col`),
    /// 2. Declared `@primary` / `@id` field from `pk_map`,
    /// 3. Positional first-field fallback.
    pub fn resolve_ref_cell(
        &self,
        target_entity: &str,
        row: &IndexMap<String, Value>,
        target_field: Option<&str>,
    ) -> Value {
        if let Some(col) = target_field {
            return row.get(col).cloned().unwrap_or(Value::Null);
        }
        if let Some(pk) = self.pk_map.get(target_entity) {
            if let Some(v) = row.get(pk) {
                return v.clone();
            }
        }
        row.values().next().cloned().unwrap_or(Value::Null)
    }
}

/// Precompute `entity_name -> primary_key_field_name` for every entity declaring
/// `@primary` or `@id`.
pub fn build_primary_key_map(doc: &DdlDocument) -> IndexMap<String, String> {
    let mut map = IndexMap::new();
    for (name, entity) in &doc.entities {
        if let Some(pk) = entity.primary_key() {
            map.insert(name.clone(), pk.name.clone());
        }
    }
    map
}
