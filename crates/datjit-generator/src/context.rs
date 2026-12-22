//! Per-run mutable generation state, completely decoupled from concrete corpus/LLM adapters.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use indexmap::IndexMap;

use datjit_core::model::DdlDocument;
use datjit_core::ports::{Clock, CorpusProvider, GenerationProfile, LlmProvider, WarningSink};
use datjit_core::value::Value;

use crate::constraint::CompiledRule;
use crate::correlated::Correlation;
use crate::expr_eval::{EvalEnv, ROW_NUMBER};
use crate::keys::referenced_columns;
use crate::passes::aggregates::Aggregates;
use crate::passes::key_index::KeyIndexes;
use crate::tables::Tables;
use crate::work::Work;

/// One uniqueness insertion made by the row attempt in progress: `(entity, field, value)`.
type UniqueInsertion = (String, String, Value);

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
    /// Name of the field that references without a column hold, per entity.
    pub pk_map: IndexMap<String, String>,
    /// Unique value sets: `(entity_name, field_name) -> set of used non-null values`.
    pub unique_sets: HashMap<(String, String), HashSet<Value>>,
    /// Undo log of the row attempt in progress: every value it added to `unique_sets`.
    unique_log: Vec<UniqueInsertion>,
    /// Notices raised by the row attempt in progress.
    attempt_notices: Vec<String>,
    /// The first field of the current attempt that its date window leaves no date.
    pub empty_window: Option<String>,
    /// Notices of the rows emitted so far for the current entity, with their row counts.
    notice_counts: IndexMap<String, usize>,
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
    /// `lookup_index` only holds entities in `completed`; in-progress entities
    /// (self-references) use `partial_index`, so partial snapshots never poison later rows
    /// or downstream entities.
    pub completed: HashSet<String>,
    /// Memoized lookup index keyed by `"{entity}\0{join_col}"` -> `(lookup_key -> row_index)`
    /// into `self.generated[entity]`. Populated lazily only for `completed` entities.
    pub lookup_index: HashMap<String, HashMap<String, usize>>,
    /// Lookup indexes of the entity in progress, with the same keys as `lookup_index`.
    pub partial_index: HashMap<String, PartialIndex>,
    /// Indexes for reference traversal in expressions.
    key_indexes: KeyIndexes,
    /// The `@correlated` fields of the entity in progress, by name.
    pub(crate) correlations: HashMap<String, Correlation>,
    /// Columns that references hold values of, with a field that does.
    pub(crate) referenced: IndexMap<(String, String), String>,
    /// Cells that cross-row rules have set: row, entity and field.
    pub(crate) set_cells: HashSet<(String, usize, String)>,
    /// Aggregates over `generated` that expressions computed before.
    pub(crate) aggregates: Aggregates,
    /// Counter of the work that the run has done.
    pub(crate) work: Rc<Work>,
    /// Tables over the lists in `doc` and in the rules compiled from it.
    pub(crate) tables: Tables<'a>,
}

/// Lookup index over the rows emitted so far by an entity still in progress.
#[derive(Default)]
pub struct PartialIndex {
    /// Number of leading rows already in `index`.
    pub rows_seen: usize,
    pub index: HashMap<String, usize>,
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
        let work = Rc::new(Work::new(None));
        Self {
            doc,
            locale,
            generated: IndexMap::new(),
            pk_map,
            unique_sets: HashMap::new(),
            unique_log: Vec::new(),
            attempt_notices: Vec::new(),
            empty_window: None,
            notice_counts: IndexMap::new(),
            counters: HashMap::new(),
            corpus,
            llm,
            clock,
            warnings,
            profile: GenerationProfile::Realistic,
            completed: HashSet::new(),
            lookup_index: HashMap::new(),
            partial_index: HashMap::new(),
            key_indexes: KeyIndexes::default(),
            correlations: HashMap::new(),
            referenced: referenced_columns(doc),
            set_cells: HashSet::new(),
            aggregates: Aggregates::default(),
            tables: Tables::new(doc, work.clone()),
            work,
        }
    }

    /// Configure the active [`GenerationProfile`] for this generation context.
    pub fn with_profile(mut self, profile: GenerationProfile) -> Self {
        self.profile = profile;
        self
    }

    /// Count the work of the run in `work`.
    pub(crate) fn with_work(mut self, work: Rc<Work>) -> Self {
        self.tables.work = work.clone();
        self.work = work;
        self
    }

    /// Prepare the lists in the conditions of `rules`.
    pub(crate) fn enter_rules(&mut self, rules: &'a [CompiledRule<'a>]) {
        for condition in rules.iter().filter_map(|rule| rule.parsed.as_ref()) {
            condition
                .iter()
                .for_each(|expr| self.tables.enter_condition(expr));
        }
    }

    /// Mark `entity` as completed so cross-row lookup indexes may be memoized for it.
    pub fn mark_completed(&mut self, entity: &str) {
        self.completed.insert(entity.to_string());
        self.partial_index.clear();
        self.key_indexes.forget(entity);
        self.aggregates.clear();
    }

    /// Whether a cross-row rule has set the cell.
    pub(crate) fn is_set(&self, entity: &str, idx: usize, field: &str) -> bool {
        !self.set_cells.is_empty()
            && self
                .set_cells
                .contains(&(entity.to_string(), idx, field.to_string()))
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
        self.work.add_copy(value);
        let key = (entity.to_string(), field.to_string());
        let set = self.unique_sets.entry(key).or_default();
        if !set.insert(value.clone()) {
            return false;
        }
        self.unique_log
            .push((entity.to_string(), field.to_string(), value.clone()));
        true
    }

    /// Whether no emitted row has `value` for `(entity, field)`.
    pub fn is_unused(&self, entity: &str, field: &str, value: &Value) -> bool {
        let key = (entity.to_string(), field.to_string());
        self.unique_sets
            .get(&key)
            .is_none_or(|used| !used.contains(value))
    }

    /// Start a row attempt: values inserted and notices raised from here on are undone by
    /// [`rollback_attempt`](Self::rollback_attempt).
    pub fn begin_attempt(&mut self) {
        self.unique_log.clear();
        self.attempt_notices.clear();
        self.empty_window = None;
    }

    /// Raise a warning about the row being generated. It is counted if the row is emitted and
    /// reported once per entity by [`flush_notices`](Self::flush_notices).
    pub fn note(&mut self, message: String) {
        if !self.attempt_notices.contains(&message) {
            self.attempt_notices.push(message);
        }
    }

    /// Keep the notices of the current attempt: its row is emitted.
    pub fn commit_notices(&mut self) {
        for message in self.attempt_notices.drain(..) {
            *self.notice_counts.entry(message).or_insert(0) += 1;
        }
    }

    /// Send every counted notice to the warning sink, with the number of rows it concerns.
    pub fn flush_notices(&mut self) {
        for (message, rows) in std::mem::take(&mut self.notice_counts) {
            self.warnings.warn(&format!("{message} ({rows} row(s))"));
        }
    }

    /// Remove every value the current row attempt added to the uniqueness sets, and its notices.
    ///
    /// Costs O(values inserted by the attempt), independent of how many rows exist.
    pub fn rollback_attempt(&mut self) {
        self.attempt_notices.clear();
        while let Some((entity, field, value)) = self.unique_log.pop() {
            if let Some(set) = self.unique_sets.get_mut(&(entity, field)) {
                set.remove(&value);
            }
        }
    }

    /// Whether the counter `key` can advance while a row of `entity` is generated: it belongs to
    /// a field of the entity or of a reusable type.
    fn advances_with(&self, entity: &str, key: &str) -> bool {
        key.split_once('.')
            .is_some_and(|(owner, _)| owner == entity || !self.doc.entities.contains_key(owner))
    }

    /// Capture a transactional snapshot of all counters that a row of `entity` can advance.
    pub fn snapshot_entity_counters(&self, entity: &str) -> CounterSnapshot {
        self.counters
            .iter()
            .filter(|(k, _)| self.advances_with(entity, k))
            .map(|(k, v)| (k.clone(), *v))
            .collect()
    }

    /// Restore the counters of a previously captured [`CounterSnapshot`].
    pub fn restore_entity_counters(&mut self, entity: &str, snapshot: CounterSnapshot) {
        let mut counters = std::mem::take(&mut self.counters);
        counters.retain(|k, _| !self.advances_with(entity, k));
        self.counters = counters;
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
            key_indexes: Some(&self.key_indexes),
            aggregates: Some(&self.aggregates),
            work: Some(&self.work),
            widens: self.profile != GenerationProfile::Realistic,
            tables: Some(&self.tables),
        }
    }

    /// Get all already-generated rows for `entity`.
    pub fn entity_rows(&self, entity: &str) -> &[IndexMap<String, Value>] {
        self.generated.get(entity).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Give the emitted `row` of `entity` at `idx` the number that `seq` stands for: expressions
    /// would count the emitted rows. Returns `false` if the entity has a column of that name.
    pub fn number_row(&self, entity: &str, idx: usize, row: &mut IndexMap<String, Value>) -> bool {
        let entity = self.doc.entities.get(entity);
        let is_free = entity.is_none_or(|entity| !entity.has_column(ROW_NUMBER));
        if is_free {
            row.insert(ROW_NUMBER.into(), Value::Int(idx as i64 + 1));
        }
        is_free
    }

    /// Resolve the foreign-key cell value from a target `row`:
    /// 1. Alternate-key `target_field` when explicitly specified (`->Entity.col`),
    /// 2. The key field of the entity from `pk_map`,
    /// 3. The first value of the row.
    ///
    /// Where that is a reference itself, this is the key at its end, so that a chain of such
    /// entities does not nest one reference per hop.
    pub fn resolve_ref_cell(
        &self,
        target_entity: &str,
        row: &IndexMap<String, Value>,
        target_field: Option<&str>,
    ) -> Value {
        let key_at_end = |value: &Value| value.unwrap_ref().clone();
        if let Some(col) = target_field {
            return row.get(col).map_or(Value::Null, key_at_end);
        }
        if let Some(pk) = self.pk_map.get(target_entity) {
            if let Some(v) = row.get(pk) {
                return key_at_end(v);
            }
        }
        row.values().next().map_or(Value::Null, key_at_end)
    }
}

/// Precompute the name of the key field of every entity.
pub fn build_primary_key_map(doc: &DdlDocument) -> IndexMap<String, String> {
    let mut map = IndexMap::new();
    for (name, entity) in &doc.entities {
        if let Some(pk) = entity.key_field() {
            map.insert(name.clone(), pk.name.clone());
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use datjit_core::ports::{FixedClock, NoopWarningSink};

    #[test]
    fn test_rollback_removes_only_values_inserted_by_the_attempt() {
        let doc = DdlDocument::new("undo");
        let mut ctx = GenerationContext::new(
            &doc,
            "en-US".into(),
            None,
            None,
            Arc::new(FixedClock::default()),
            Arc::new(NoopWarningSink),
        );

        ctx.begin_attempt();
        assert!(ctx.check_and_insert_unique("A", "x", &Value::Int(1)));
        assert!(ctx.check_and_insert_unique("B", "x", &Value::Int(1)));

        ctx.begin_attempt();
        // A collision must not be logged, or rollback would drop the committed value.
        assert!(!ctx.check_and_insert_unique("A", "x", &Value::Int(1)));
        assert!(ctx.check_and_insert_unique("A", "x", &Value::Int(2)));
        assert!(ctx.check_and_insert_unique("A", "y", &Value::Int(2)));
        assert!(ctx.check_and_insert_unique("A", "x", &Value::Null));
        ctx.rollback_attempt();

        assert!(!ctx.check_and_insert_unique("A", "x", &Value::Int(1)));
        assert!(!ctx.check_and_insert_unique("B", "x", &Value::Int(1)));
        assert!(ctx.check_and_insert_unique("A", "x", &Value::Int(2)));
        assert!(ctx.check_and_insert_unique("A", "y", &Value::Int(2)));
    }
}
