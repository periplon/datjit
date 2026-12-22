//! Hexagonal deterministic [`GenerationEngine`] implementing [`DataGenerator`].

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use indexmap::IndexMap;
use rand::Rng;

use datjit_core::error::DatjitError;
use datjit_core::model::decorator::Decorator;
use datjit_core::model::entity::{Entity, Field};
use datjit_core::model::rule::RuleExpression;
use datjit_core::model::DdlDocument;
use datjit_core::ports::generator::{DataGenerator, EntityData, GeneratedDataSet};
use datjit_core::ports::{
    Clock, CorpusProvider, FixedClock, GenerateOptions, GenerationProfile, LlmProvider,
    NoopWarningSink, WarningSink,
};
use datjit_core::stateful::{is_stateful, validate_stateful};
use datjit_core::types::{CompoundType, PrimitiveType, ReferenceType, TypeExpr};
use datjit_core::value::Value;

use crate::coherence::{derive_field, generate_coherence_groups, numbered};
use crate::constraint::{
    compile_rules, enforce_cross_row_rules, enforce_late_rules, enforce_row_rules,
    enforce_unique_rules, enforce_warn_rules, rule_label, severity, CompiledRule, Culprit, Row,
    RowRejection,
};
use crate::context::GenerationContext;
use crate::correlated::prepare_correlations;
use crate::decorator_apply::{coerce_to_type, default_value};
use crate::field_gen::{distinct_values, generate_field, room_for, FieldGenOutcome};
use crate::keys::{listed_parents, ListedParents, RenderedKeys};
use crate::llm::find_entity_llm;
use crate::locale::warn_missing_locales;
use crate::passes::coverage::Coverage;
use crate::passes::deferred::{collections, Collection, Deferred};
use crate::passes::dirty::apply_dirty;
use crate::passes::evaluate::resolve_fields;
use crate::passes::maps::apply_own_maps;
use crate::passes::order::{evaluation_order, EvaluationOrder};
use crate::passes::parse_temporal_utc;
use crate::passes::recompute::Dependents;
use crate::passes::render::{apply_render_text, apply_render_text_value};
use crate::passes::stateful::{stateful_columns, warn_series_range};
use crate::plan::GenerationPlan;
use crate::repair::{Rejected, Repair, RowStreams};
use crate::rng::{random_uuid_v4, SeededRng};
use crate::work::Work;

/// Retries of a row for `@strict` rules and for `@unique` on final values.
const MAX_ROW_RETRIES: usize = 1000;
/// Whole-row retries after which only fields that violated rules read are changed.
const MAX_WHOLE_ROWS: usize = 10;
/// Rows that only `@probability` rules and empty windows of dates turn down before one is let
/// through with a warning.
const MAX_SOFT_RETRIES: usize = 10;
/// Redraws of a single `@unique` field. Large enough to find the last free value of a domain
/// of about a thousand values.
const MAX_UNIQUE_ATTEMPTS: usize = 20_000;
/// Both budgets when every retry may be a request to a live LLM.
const MAX_LLM_ROW_RETRIES: usize = 10;
const MAX_LLM_UNIQUE_ATTEMPTS: usize = 100;

/// Share of the rows of a `@soft_delete` entity that are deleted.
const SOFT_DELETED_SHARE: f64 = 0.1;
/// How far before the clock a row without `created_at` may have been deleted.
const SOFT_DELETE_WINDOW: Duration = Duration::days(90);

/// Immutable, `Send + Sync` synthetic data generation engine.
///
/// Decoupled from concrete infrastructure via injected ports:
/// - `CorpusProvider` (optional; falls back to built-in semantic synthesizers when absent)
/// - `LlmProvider` (optional; defaults to deterministic offline stub)
/// - `Clock` (defaults to [`FixedClock::default`] = `2026-01-15T10:30:00Z`)
/// - `WarningSink` (defaults to [`NoopWarningSink`])
pub struct GenerationEngine {
    corpus: Option<Arc<dyn CorpusProvider>>,
    llm: Option<Arc<dyn LlmProvider>>,
    clock: Arc<dyn Clock>,
    warnings: Arc<dyn WarningSink>,
    seed: Option<u64>,
    locale: Option<String>,
}

impl GenerationEngine {
    /// Create a generation engine backed by an injected [`CorpusProvider`].
    pub fn new(corpus: Arc<dyn CorpusProvider>) -> Self {
        Self {
            corpus: Some(corpus),
            llm: None,
            clock: Arc::new(FixedClock::default()),
            warnings: Arc::new(NoopWarningSink),
            seed: None,
            locale: None,
        }
    }

    /// Create a lightweight generation engine with no corpus; schemas with semantic types then fail to generate.
    pub fn without_corpus() -> Self {
        Self {
            corpus: None,
            llm: None,
            clock: Arc::new(FixedClock::default()),
            warnings: Arc::new(NoopWarningSink),
            seed: None,
            locale: None,
        }
    }

    /// Inject an optional [`LlmProvider`] adapter.
    pub fn with_llm(mut self, llm: Arc<dyn LlmProvider>) -> Self {
        self.llm = Some(llm);
        self
    }

    /// Inject a custom [`Clock`] port (defaults to `FixedClock::default()`).
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Inject a custom [`WarningSink`] port (defaults to `NoopWarningSink`).
    pub fn with_warning_sink(mut self, warnings: Arc<dyn WarningSink>) -> Self {
        self.warnings = warnings;
        self
    }

    /// Set a default seed override on this engine instance.
    pub fn with_seed(mut self, seed: u64) -> Self {
        self.seed = Some(seed);
        self
    }

    /// Set a default locale override on this engine instance.
    pub fn with_locale(mut self, locale: impl Into<String>) -> Self {
        self.locale = Some(locale.into());
        self
    }

    /// Resolve effective seed with precedence:
    /// `opts.seed -> self.seed -> doc.generation.seed -> doc.seed -> 0`.
    fn resolve_seed(&self, doc: &DdlDocument, opts: &GenerateOptions) -> u64 {
        opts.seed
            .or(self.seed)
            .or(doc.generation.seed)
            .or(doc.seed)
            .unwrap_or(0)
    }

    /// Resolve effective locale with precedence:
    /// `opts.locale -> self.locale -> doc.generation.locale -> doc.locale -> "en-US"`.
    fn resolve_locale(&self, doc: &DdlDocument, opts: &GenerateOptions) -> String {
        if let Some(loc) = opts.locale.as_deref().filter(|s| !s.is_empty()) {
            return loc.to_string();
        }
        if let Some(loc) = self.locale.as_deref().filter(|s| !s.is_empty()) {
            return loc.to_string();
        }
        let gen_loc = doc.generation.locale.as_str();
        let doc_loc = doc.locale.as_str();
        if !gen_loc.is_empty() && (gen_loc != "en-US" || doc_loc.is_empty() || doc_loc == "en-US") {
            return gen_loc.to_string();
        }
        if !doc_loc.is_empty() {
            return doc_loc.to_string();
        }
        "en-US".to_string()
    }
}

impl DataGenerator for GenerationEngine {
    fn generate_with_options(
        &self,
        doc: &DdlDocument,
        opts: &GenerateOptions,
    ) -> Result<GeneratedDataSet, DatjitError> {
        let work = Rc::new(Work::new(opts.max_work));
        let result = self.generate_within(doc, opts, work.clone());
        // Whatever failed because it was cut short, this is why.
        work.check()?;
        result
    }
}

impl GenerationEngine {
    fn generate_within(
        &self,
        doc: &DdlDocument,
        opts: &GenerateOptions,
        work: Rc<Work>,
    ) -> Result<GeneratedDataSet, DatjitError> {
        if let Some(filter_entity) = &opts.entity_filter {
            if !doc.entities.contains_key(filter_entity.as_str()) {
                return Err(DatjitError::UnknownEntity(filter_entity.clone()));
            }
        }

        // Validate all `@series` / `@walk` / `@chain` declarations before generating any rows.
        validate_stateful(doc)?;

        let seed = self.resolve_seed(doc, opts);
        let locale = self.resolve_locale(doc, opts);

        let plan = GenerationPlan::from_document_with_options(doc, opts)?;
        let deferred = Deferred::new(doc)?;
        let (late_rules, compiled_rules): (Vec<_>, Vec<_>) = compile_rules(doc)
            .into_iter()
            .partition(|rule| deferred.defers_rule(doc, rule));
        let root_rng = SeededRng::new(seed);

        let mut ctx = GenerationContext::new(
            doc,
            locale,
            self.corpus.clone(),
            self.llm.clone(),
            self.clock.clone(),
            self.warnings.clone(),
        )
        .with_profile(opts.effective_profile())
        .with_work(work);
        let dependents = Dependents::new(doc, &late_rules, &ctx.referenced)?;
        ctx.enter_rules(&compiled_rules);
        ctx.enter_rules(&late_rules);
        warn_missing_locales(&ctx);

        let mut dataset = GeneratedDataSet::new();
        let mut filled_by: HashMap<&str, Vec<Collection<'_>>> = HashMap::new();
        for collection in collections(doc) {
            let child = collection.child.name.as_str();
            filled_by.entry(child).or_default().push(collection);
        }

        for entity_name in &plan.entity_order {
            let Some(entity) = doc.entities.get(entity_name.as_str()) else {
                continue;
            };
            let volume = plan
                .volumes
                .get(entity_name)
                .copied()
                .unwrap_or(datjit_core::plan::DEFAULT_ENTITY_VOLUME);
            ctx.work.start(entity_name);
            ctx.work.spend(volume)?;
            room_for::<IndexMap<String, Value>>(volume)
                .map_err(|e| DatjitError::Generation(format!("{entity_name}: {e}")))?;
            let implicit = implicit_columns(entity);

            // Visible columns exclude `@internal` fields and append those that `_meta` adds.
            let mut columns: Vec<String> = entity
                .fields
                .iter()
                .filter(|(_, f)| !f.is_internal())
                .map(|(k, _)| k.clone())
                .collect();
            columns.extend(implicit.iter().map(|c| c.to_string()));

            let ent_rng = root_rng.substream(&format!("entity:{entity_name}"));

            let live_llm = ctx.llm.is_some() && uses_llm(entity);
            let listed: IndexMap<String, ListedParents> = entity
                .fields
                .iter()
                .filter_map(|(name, field)| {
                    Some((name.clone(), listed_parents(field, entity, &mut ctx)?))
                })
                .collect();
            let mut plan = EntityPlan {
                entity,
                implicit,
                order: evaluation_order(entity)?.without(|idx| {
                    entity
                        .fields
                        .get_index(idx)
                        .is_some_and(|(name, _)| deferred.contains(entity_name, name))
                }),
                initial: values_before_rules(doc, entity)?,
                stateful: stateful_columns(entity, volume, &ent_rng, &doc.enums)?,
                coverage: Coverage::new(
                    entity,
                    volume,
                    &listed,
                    filled_by
                        .get(entity_name.as_str())
                        .map_or(&[], Vec::as_slice),
                    &ent_rng,
                    &ctx,
                ),
                row_retries: if live_llm {
                    MAX_LLM_ROW_RETRIES
                } else {
                    MAX_ROW_RETRIES
                },
                unique_attempts: if live_llm {
                    MAX_LLM_UNIQUE_ATTEMPTS
                } else {
                    MAX_UNIQUE_ATTEMPTS
                },
            };

            warn_series_range(entity, &plan.stateful, &ctx)?;
            check_domains(&plan, volume, &ctx)?;
            prepare_correlations(entity, &plan.stateful, volume, &mut ctx)?;

            let mut repair: Option<Repair<'_>> = None;
            for row_idx in 0..volume {
                let row_rng = ent_rng.substream(&format!("row:{row_idx}"));
                let mut streams = RowStreams::new(row_rng.clone());
                let mut attempt = 0;
                let mut soft_retries = 0;
                // The least bad of the rows that nothing turned down for good, by what gave them.
                let mut settled: Option<(u16, RowStreams)> = None;
                let mut is_last = false;
                let row = loop {
                    let mut draft = Draft {
                        plan: &plan,
                        rules: &compiled_rules,
                        row_idx,
                        row_rng: &row_rng,
                        only: None,
                        soft_retries_left: !is_last,
                    };
                    let mut outcome = None;
                    if attempt > 0 && !live_llm {
                        // Settle the fields that the rules read before drawing the others. An LLM
                        // would be asked for their texts twice.
                        draft.only = repair.as_ref().and_then(Repair::decisive);
                        if draft.only.is_some() {
                            outcome = draft.check(&streams, &mut ctx)?.err();
                            draft.only = None;
                        }
                    }
                    let rejected = match outcome {
                        Some(rejected) => rejected,
                        None => match draft.check(&streams, &mut ctx)? {
                            Ok(row) => break row,
                            Err(rejected) => rejected,
                        },
                    };
                    let (row, rejection) = *rejected;
                    if let Some(severity) = rejection.soft {
                        if settled.as_ref().is_none_or(|(least, _)| severity <= *least) {
                            settled = Some((severity, streams.clone()));
                        }
                        soft_retries += 1;
                    }
                    let is_spent = attempt == plan.row_retries;
                    if is_spent || soft_retries > MAX_SOFT_RETRIES {
                        if let Some((_, settled)) = settled.take() {
                            streams = settled;
                            is_last = true;
                            continue;
                        }
                    }
                    if !rejection.retry || is_spent {
                        return Err(give_up(rejection, &compiled_rules, row_idx, attempt + 1));
                    }
                    attempt += 1;
                    let next_rng = row_rng.substream(&format!("attempt:{attempt}"));
                    let repair = repair.get_or_insert_with(|| {
                        Repair::new(entity, &compiled_rules, &listed, |field| {
                            plan.stateful.contains_key(&field.name)
                                || plan.initial.contains_key(field.name.as_str())
                        })
                    });
                    let rejected = Rejected {
                        row: &row,
                        culprit: &rejection.culprit,
                        for_good: rejection.soft.is_none(),
                        misses: if settled.is_none() { attempt } else { 0 },
                        ctx: &ctx,
                    };
                    let coverage = &mut plan.coverage;
                    if live_llm || attempt <= MAX_WHOLE_ROWS {
                        repair.redraw_row(&mut streams, rejected, coverage, &next_rng);
                    } else {
                        let repairs = attempt - MAX_WHOLE_ROWS - 1;
                        repair.adjust(&mut streams, rejected, repairs, coverage, &next_rng);
                    }
                };

                plan.coverage.commit(&row, &ctx.work);
                ctx.commit_notices();
                ctx.generated
                    .entry(entity_name.clone())
                    .or_default()
                    .push(row);
            }
            plan.coverage.warn_uncovered(entity, &ctx);
            ctx.flush_notices();

            // Cross-row rules (deterministic IndexMap grouping).
            let mut cross_rng = ent_rng.substream("cross_row");
            enforce_cross_row_rules(
                &compiled_rules,
                entity_name,
                &mut ctx,
                &mut cross_rng,
                |set, ctx| {
                    let rules = compiled_rules.iter();
                    dependents.refresh(set, rules, Some(&deferred), ctx, &root_rng)
                },
            )?;

            // Mark entity complete so downstream lookups may safely memoize its index.
            ctx.mark_completed(entity_name);
            dataset.entities.insert(
                entity_name.clone(),
                EntityData::new(entity_name.clone(), columns),
            );
        }

        if !deferred.is_empty() {
            deferred.resolve(&mut ctx, &root_rng)?;
            for entity in dataset
                .entities
                .keys()
                .filter_map(|name| doc.entities.get(name))
            {
                let ent_rng = root_rng.substream(&format!("entity:{}", entity.name));
                enforce_late_rules(&late_rules, &entity.name, &mut ctx, &ent_rng)?;
                let mut cross_rng = ent_rng.substream("late_cross_row");
                enforce_cross_row_rules(
                    &late_rules,
                    &entity.name,
                    &mut ctx,
                    &mut cross_rng,
                    |set, ctx| {
                        let rules = compiled_rules.iter().chain(&late_rules);
                        dependents.refresh(set, rules, None, ctx, &root_rng)
                    },
                )?;
            }
        }

        // Dataset-level `@warn` rules look at the values that the other rules left.
        for name in dataset.entities.keys() {
            for rules in [&compiled_rules, &late_rules] {
                enforce_warn_rules(rules, name, ctx.entity_rows(name), &ctx);
            }
            if let Some(entity) = doc.entities.get(name) {
                warn_missing_computed(entity, ctx.entity_rows(name), &ctx);
            }
        }

        // Nothing reads the rows from here on, so `@dirty` / `--dirty-rate` cannot change others.
        for entity in doc.entities.values() {
            if let Some(mut rows) = ctx.generated.get_mut(&entity.name).map(std::mem::take) {
                let ent_rng = root_rng.substream(&format!("entity:{}", entity.name));
                apply_dirty(entity, &mut rows, &ent_rng, opts, &mut ctx);
                ctx.generated.insert(entity.name.clone(), rows);
            }
        }
        let keys = RenderedKeys::new(doc);
        for (name, rows) in &mut ctx.generated {
            if let Some(entity) = doc.entities.get(name) {
                finish_rows(entity, rows, &keys);
            }
        }

        // Rows move out only now: later entities read them, and cross-row rules may update them.
        for (name, data) in &mut dataset.entities {
            data.rows = ctx
                .generated
                .get_mut(name)
                .map(std::mem::take)
                .unwrap_or_default();
        }

        if let Some(filter_entity) = &opts.entity_filter {
            let mut filtered = GeneratedDataSet::new();
            if let Some(data) = dataset.entities.shift_remove(filter_entity.as_str()) {
                filtered.entities.insert(filter_entity.clone(), data);
            }
            return Ok(filtered);
        }

        Ok(dataset)
    }
}

/// One attempt at a row.
struct Draft<'d> {
    plan: &'d EntityPlan<'d>,
    rules: &'d [CompiledRule<'d>],
    row_idx: usize,
    row_rng: &'d SeededRng,
    /// The fields to generate, if not all: enough to check the `@strict` rules, but not a row to
    /// emit.
    only: Option<&'d HashSet<usize>>,
    soft_retries_left: bool,
}

impl Draft<'_> {
    /// Generate the row that `streams` give and check it. A row that is rejected, or only a part
    /// of one, leaves no trace in `ctx`.
    fn check(
        &self,
        streams: &RowStreams,
        ctx: &mut GenerationContext<'_>,
    ) -> Result<Result<Row, Box<(Row, RowRejection)>>, DatjitError> {
        let entity = self.plan.entity;
        ctx.begin_attempt();
        let counters = ctx.snapshot_entity_counters(&entity.name);
        ctx.work.spend(1)?;
        let row = generate_row(self.plan, self.row_idx, streams, self.only, ctx)?;

        // Rules that are not `@strict` may read fields that are missing from a part of a row.
        let soft_retries_left = self.soft_retries_left && self.only.is_none();
        let empty_window = ctx.empty_window.take().filter(|_| soft_retries_left);
        let verdict = enforce_row_rules(
            self.rules,
            &entity.name,
            &row,
            ctx,
            &mut self.row_rng.substream("rules"),
            soft_retries_left,
        )
        .and_then(|mut soft| {
            if self.only.is_none() {
                register_final_uniques(self.plan, &row, ctx)?;
            }
            let repeated = enforce_unique_rules(
                self.rules,
                &entity.name,
                &row,
                ctx,
                self.row_rng,
                soft_retries_left,
            )?;
            soft.extend(repeated);
            let severity = severity(soft.len(), empty_window.is_some());
            let rule = soft.first().map(|&rule| Culprit::Rule(rule));
            let Some(culprit) = rule.or(empty_window.map(Culprit::Window)) else {
                return Ok(());
            };
            Err(RowRejection {
                error: DatjitError::Generation(format!("{}: no row fits", entity.name)),
                culprit,
                retry: true,
                soft: Some(severity),
            })
        });
        ctx.work.check()?;
        if let (Ok(()), None) = (&verdict, self.only) {
            check_primary_key(entity, &row, self.row_idx)?;
        }
        if verdict.is_err() || self.only.is_some() {
            ctx.rollback_attempt();
            ctx.restore_entity_counters(&entity.name, counters);
        }
        Ok(match verdict {
            Ok(()) => Ok(row),
            Err(rejection) => Err(Box::new((row, rejection))),
        })
    }
}

/// Fail if `row` has no primary key, for which there is no reason to try again.
fn check_primary_key(entity: &Entity, row: &Row, row_idx: usize) -> Result<(), DatjitError> {
    let is_null = |key: &&Field| row.get(&key.name).is_none_or(Value::is_null);
    let mut keys = entity.fields.values().filter(|field| field.is_primary());
    match keys.find(is_null) {
        Some(key) => Err(DatjitError::validation_field(
            &entity.name,
            &key.name,
            format!("the primary key of row {} is null", row_idx + 1),
        )),
        None => Ok(()),
    }
}

/// The error for a row that no attempt could make valid.
fn give_up(
    rejection: RowRejection,
    rules: &[CompiledRule<'_>],
    row_idx: usize,
    attempts: usize,
) -> DatjitError {
    let (
        DatjitError::ConstraintViolationAnnotated {
            entity, message, ..
        },
        Culprit::Rule(idx),
    ) = (&rejection.error, &rejection.culprit)
    else {
        return rejection.error;
    };
    if !rejection.retry {
        return rejection.error;
    }
    let label = rule_label(rules[*idx].rule);
    let detail = if message.contains(&label) {
        String::new()
    } else {
        format!(" ({message})")
    };
    DatjitError::ConstraintViolationAnnotated {
        entity: entity.clone(),
        message: format!(
            "@strict rule '{label}' still violated by row {} after {attempts} attempts{detail}",
            row_idx + 1
        ),
        fields: vec![],
    }
}

/// What is known about an entity before its rows are generated.
struct EntityPlan<'e> {
    entity: &'e Entity,
    /// Columns that `_meta` adds to the declared fields.
    implicit: Vec<&'static str>,
    order: EvaluationOrder,
    /// Fields that start at their `@default`, because a cross-row rule sets them on violation.
    initial: IndexMap<&'e str, Value>,
    /// Values of every `@series`/`@walk`/`@chain` field, by row.
    stateful: IndexMap<String, Vec<Value>>,
    coverage: Coverage,
    row_retries: usize,
    unique_attempts: usize,
}

/// The literal `@default` of every field of `entity` that a cross-row rule sets on violation.
///
/// Such a field tells violating rows from the others, so it must not be random. Fields that are
/// computed or `@unique` keep their own value.
fn values_before_rules<'e>(
    doc: &DdlDocument,
    entity: &'e Entity,
) -> Result<IndexMap<&'e str, Value>, DatjitError> {
    let mut initial = IndexMap::new();
    let set_fields = doc.rules.iter().filter_map(|rule| match &rule.expression {
        RuleExpression::CrossRow { on_violation, .. } => on_violation.as_ref(),
        _ => None,
    });
    for (path, _) in set_fields.flat_map(|action| &action.set_fields) {
        let [owner, name, ..] = path.segments.as_slice() else {
            continue;
        };
        let Some(field) = entity.fields.get(name).filter(|_| owner == &entity.name) else {
            continue;
        };
        if is_replaced(field) || field.is_default_chain() || field.is_unique() {
            continue;
        }
        let default = field.decorators.iter().find_map(|d| match d {
            Decorator::Default(literal) => Some(default_value(literal, &field.type_expr)),
            _ => None,
        });
        if let Some(value) = default {
            let value = coerce_to_type(value, &field.type_expr, doc)
                .map_err(|e| DatjitError::validation_field(&entity.name, name, e.to_string()))?;
            initial.insert(field.name.as_str(), value);
        }
    }
    Ok(initial)
}

/// Whether generating a row of `entity` calls the LLM provider.
fn uses_llm(entity: &Entity) -> bool {
    find_entity_llm(entity).is_some()
        || entity.fields.values().any(|f| {
            f.decorators
                .iter()
                .any(|d| matches!(d, Decorator::Llm { .. } | Decorator::LlmValues { .. }))
        })
}

/// Whether the value drawn for `field` always gives way to one computed from siblings.
pub(crate) fn is_replaced(field: &Field) -> bool {
    field.is_derived()
        || field.decorators.iter().any(|d| {
            matches!(
                d,
                Decorator::Lookup { .. } | Decorator::Map { .. } | Decorator::Compute(_)
            )
        })
}

/// Whether the emitted value of `field` can differ from the one drawn for it.
fn is_adjusted(plan: &EntityPlan<'_>, field: &Field) -> bool {
    is_replaced(field)
        || field.is_default_chain()
        || plan.stateful.contains_key(&field.name)
        || field.is_render_text()
        || field.decorators.iter().any(|d| {
            matches!(
                d,
                Decorator::After { .. }
                    | Decorator::Before { .. }
                    | Decorator::Within(..)
                    | Decorator::From(_)
                    | Decorator::Correlated(..)
                    | Decorator::Min { .. }
                    | Decorator::Max { .. }
            )
        })
}

/// Fail if a `@unique` list has fewer values than `rows` need. Finding out by drawing would
/// take thousands of whole lists. Other fields, which are cheap to draw, are left to that, and
/// so are lists that may be null or come from elsewhere.
fn check_domains(
    plan: &EntityPlan<'_>,
    rows: usize,
    ctx: &GenerationContext<'_>,
) -> Result<(), DatjitError> {
    let is_list =
        |field: &Field| matches!(field.type_expr, TypeExpr::Compound(CompoundType::List(_)));
    let may_be_null = |field: &Field| {
        field.decorators.iter().any(|d| {
            matches!(
                d,
                Decorator::NullRate(_) | Decorator::Optional | Decorator::Default(_)
            )
        })
    };
    if ctx.profile != GenerationProfile::Realistic {
        return Ok(());
    }
    for field in plan.entity.fields.values() {
        if !field.is_unique() || !is_list(field) || is_adjusted(plan, field) || may_be_null(field) {
            continue;
        }
        if let Some(values) = distinct_values(field, ctx).filter(|&n| n < rows as u128) {
            return Err(DatjitError::ConstraintViolationAnnotated {
                entity: plan.entity.name.clone(),
                message: format!(
                    "{}.{}: @unique needs {rows} different values, but there are only {values}",
                    plan.entity.name, field.name
                ),
                fields: vec![field.name.clone()],
            });
        }
    }
    Ok(())
}

/// Record `value` as drawn for the `@unique` field `field`; `false` if it was drawn before.
///
/// The set named after the field always holds emitted values. A field that is adjusted
/// afterwards keeps its draws in a set of their own, so that a draw which was never emitted
/// does not block an emitted value.
fn claim_draw(
    plan: &EntityPlan<'_>,
    field: &Field,
    value: &Value,
    ctx: &mut GenerationContext<'_>,
) -> bool {
    let entity = plan.entity.name.as_str();
    if is_replaced(field) {
        true
    } else if is_adjusted(plan, field) {
        ctx.check_and_insert_unique(entity, &format!("{}\0drawn", field.name), value)
    } else {
        ctx.check_and_insert_unique(entity, &field.name, value)
    }
}

/// Check and record the emitted value of every `@unique` field that was adjusted after its draw.
fn register_final_uniques(
    plan: &EntityPlan<'_>,
    row: &IndexMap<String, Value>,
    ctx: &mut GenerationContext<'_>,
) -> Result<(), RowRejection> {
    let entity = plan.entity;
    for (name, field) in &entity.fields {
        if !field.is_unique() || !is_adjusted(plan, field) {
            continue;
        }
        // Different values may be emitted as the same text.
        let value = row.get(name).cloned().unwrap_or(Value::Null);
        let value = apply_render_text_value(value, field);
        if !ctx.check_and_insert_unique(&entity.name, name, &value) {
            return Err(RowRejection {
                error: DatjitError::UniquenessExhausted {
                    entity: entity.name.clone(),
                    field: name.clone(),
                    attempts: plan.row_retries + 1,
                },
                culprit: Culprit::Field(name.clone()),
                retry: true,
                soft: None,
            });
        }
    }
    Ok(())
}

/// Generate a single row, including its `@internal` fields, or only the given fields of it.
fn generate_row(
    plan: &EntityPlan<'_>,
    row_idx: usize,
    streams: &RowStreams,
    only: Option<&HashSet<usize>>,
    ctx: &mut GenerationContext<'_>,
) -> Result<IndexMap<String, Value>, DatjitError> {
    let entity = plan.entity;
    let mut row = IndexMap::with_capacity(entity.fields.len());

    // Step 1: Coherence groups and on-demand `@from` sibling derivations
    let mut coh_rng = streams.coherence().substream("coherence");
    let coherence_values = generate_coherence_groups(entity, ctx, &mut coh_rng)?;
    let coherence_field_set: HashSet<String> = coherence_values.keys().cloned().collect();
    // Fields whose value is no longer the one that `@from` fields were derived from.
    let mut replaced = HashSet::new();
    for (k, v) in coherence_values {
        let drawn = v.clone();
        let v = choose_parent(plan, streams, &k, v);
        if v != drawn {
            replaced.insert(k.clone());
        }
        if let Some(field) = entity.fields.get(&k) {
            if field.is_unique() && !v.is_null() {
                let mut val = v.clone();
                let mut attempts = 0usize;
                let field_rng = streams.field(&k).substream(&format!("field:{k}"));
                while !claim_draw(plan, field, &val, ctx) {
                    attempts += 1;
                    ctx.work.check()?;
                    if attempts > plan.unique_attempts {
                        return Err(DatjitError::UniquenessExhausted {
                            entity: entity.name.clone(),
                            field: k.clone(),
                            attempts,
                        });
                    }
                    replaced.insert(k.clone());
                    let mut retry_rng = field_rng.substream(&format!("unique:{attempts}"));
                    // Preserve `@from` derivation semantics when disambiguating collisions
                    if let Some(next) = numbered(&v, field, attempts) {
                        val = next;
                        continue;
                    }
                    if field
                        .decorators
                        .iter()
                        .any(|d| matches!(d, Decorator::From(_)))
                    {
                        val = derive_field(field, entity, &row, ctx, &mut retry_rng)?;
                        continue;
                    }
                    val = generate_single_row_field(field, entity, ctx, &mut retry_rng)?.0;
                }
                row.insert(k, val);
                continue;
            }
        }
        row.insert(k, v);
    }

    // Step 2: Generate remaining non-derived fields in definition order with per-field substreams
    for (idx, (field_name, field)) in entity.fields.iter().enumerate() {
        if only.is_some_and(|only| !only.contains(&idx)) {
            continue;
        }
        if let Some(value) = plan.initial.get(field_name.as_str()) {
            if row.insert(field_name.clone(), value.clone()).is_some() {
                replaced.insert(field_name.clone());
            }
            continue;
        }
        if coherence_field_set.contains(field_name) && row.contains_key(field_name) {
            continue;
        }

        // Synthetic discriminator field: populated as side effect of its source polymorphic ref.
        if field.discriminator_for.is_some() {
            row.entry(field_name.clone()).or_insert(Value::Null);
            continue;
        }

        if let Some(column) = plan.stateful.get(field_name) {
            let value = column.get(row_idx).cloned().unwrap_or(Value::Null);
            row.insert(field_name.clone(), value);
            continue;
        }

        // Fields evaluated later, from their siblings or from the rows of other entities
        if field.is_derived()
            || field.is_computed()
            || field.is_default_chain()
            || field.inverse_field.is_some()
        {
            row.insert(field_name.clone(), Value::Null);
            continue;
        }

        let mut field_rng = streams
            .field(field_name)
            .substream(&format!("field:{field_name}"));
        let (mut value, mut disc_update) =
            generate_single_row_field(field, entity, ctx, &mut field_rng)?;
        value = choose_parent(plan, streams, field_name, value);

        // Enforce uniqueness (Value::Null is exempt inside `check_and_insert_unique`).
        // Derive a fresh per-attempt substream so substream-based generators (TypeDef, @llm)
        // produce distinct candidates on every retry.
        if field.is_unique() {
            let mut attempts = 0usize;
            while !claim_draw(plan, field, &value, ctx) {
                attempts += 1;
                ctx.work.check()?;
                if attempts > plan.unique_attempts {
                    return Err(DatjitError::UniquenessExhausted {
                        entity: entity.name.clone(),
                        field: field_name.clone(),
                        attempts,
                    });
                }
                let mut retry_rng = field_rng.substream(&format!("unique:{attempts}"));
                let (next_val, next_disc) =
                    generate_single_row_field(field, entity, ctx, &mut retry_rng)?;
                // The planned parent is taken, if there is one.
                value = next_val;
                disc_update = next_disc;
            }
        }

        row.insert(field_name.clone(), value);
        if let Some((disc_name, disc_val)) = disc_update {
            row.insert(disc_name, disc_val);
        }
    }

    // Columns of `@timestamps`, `@versioned` and `@soft_delete`, which siblings may read
    add_implicit_columns(plan, &mut row, ctx, streams.row());

    // Step 3: Resolve lookups, date windows, bounds, maps and expressions in dependency order.
    // A trigger of `@dependent_required` may itself be resolved here, so fill again afterwards.
    replaced.extend(apply_own_maps(entity, &mut row));
    let order = match only {
        Some(only) => &plan.order.clone().without(|idx| !only.contains(&idx)),
        None => &plan.order,
    };
    fill_required_dependents(plan, &mut row, ctx, streams)?;
    loop {
        resolve_fields(
            entity,
            order,
            &mut row,
            ctx,
            streams,
            std::mem::take(&mut replaced),
        )?;
        if !fill_required_dependents(plan, &mut row, ctx, streams)? {
            break;
        }
    }

    if plan.implicit.contains(&"deleted_at") {
        keep_deletion_last(&mut row, ctx);
    }

    Ok(row)
}

/// The reference that `field` holds in this row: the one chosen for the row, the next parent to
/// cover, or `drawn`.
fn choose_parent(plan: &EntityPlan<'_>, streams: &RowStreams, field: &str, drawn: Value) -> Value {
    match streams.chosen(field) {
        Some(parent) => parent.clone(),
        None => plan.coverage.assign(field, drawn, streams.offer(field)),
    }
}

/// Columns that the `_meta` decorators of `entity` add, each once, except those it declares
/// itself.
fn implicit_columns(entity: &Entity) -> Vec<&'static str> {
    let mut columns = entity.implicit_columns();
    let mut seen = HashSet::new();
    columns.retain(|c| !entity.fields.contains_key(*c) && seen.insert(*c));
    columns
}

/// Add the implicit columns to `row`: timestamps hold the injected clock, `version` is 1, and
/// `deleted_at` is null except for a share of [`SOFT_DELETED_SHARE`].
fn add_implicit_columns(
    plan: &EntityPlan<'_>,
    row: &mut IndexMap<String, Value>,
    ctx: &GenerationContext<'_>,
    rng: &SeededRng,
) {
    let now = ctx.clock.now();
    for &column in &plan.implicit {
        let value = match column {
            "version" => Value::Int(1),
            "deleted_at" => {
                let mut rng = rng.substream("deleted_at");
                if rng.gen_bool(SOFT_DELETED_SHARE) {
                    let earliest = last_change(row).unwrap_or(now - SOFT_DELETE_WINDOW);
                    let span = (now - earliest).num_seconds().max(0);
                    datetime_value(earliest + Duration::seconds(rng.gen_range(0..=span)))
                } else {
                    Value::Null
                }
            }
            _ => datetime_value(now),
        };
        row.insert(column.to_string(), value);
    }
}

/// Move `deleted_at` forward if `created_at` or `updated_at` got a later value after its draw.
fn keep_deletion_last(row: &mut IndexMap<String, Value>, ctx: &GenerationContext<'_>) {
    let Some(last) = last_change(row) else {
        return;
    };
    let deleted = temporal(row, "deleted_at");
    if deleted.is_some_and(|d| d < last) {
        let at = last.max(ctx.clock.now());
        row.insert("deleted_at".into(), datetime_value(at));
    }
}

/// The later of the row's `created_at` and `updated_at`.
fn last_change(row: &IndexMap<String, Value>) -> Option<DateTime<Utc>> {
    temporal(row, "created_at").max(temporal(row, "updated_at"))
}

fn temporal(row: &IndexMap<String, Value>, column: &str) -> Option<DateTime<Utc>> {
    match row.get(column)?.unwrap_ref() {
        Value::DateTime(s) | Value::Date(s) | Value::String(s) => {
            parse_temporal_utc(s).map(|(at, _)| at)
        }
        _ => None,
    }
}

fn datetime_value(at: DateTime<Utc>) -> Value {
    Value::DateTime(at.format("%Y-%m-%dT%H:%M:%S").to_string())
}

/// Give every null dependent of a present `@dependent_required` field a value, transitively.
///
/// Returns whether any value was filled in. Dependents that are computed from siblings are
/// left alone.
fn fill_required_dependents(
    plan: &EntityPlan<'_>,
    row: &mut IndexMap<String, Value>,
    ctx: &mut GenerationContext<'_>,
    streams: &RowStreams,
) -> Result<bool, DatjitError> {
    let entity = plan.entity;
    let mut filled = false;
    loop {
        let mut progress = false;
        for (field_name, field) in &entity.fields {
            for dec in &field.decorators {
                let Decorator::DependentRequired(deps) = dec else {
                    continue;
                };
                if row.get(field_name).is_none_or(Value::is_null) {
                    continue;
                }
                ctx.work.glance(4 * deps.len());
                for dep_name in deps {
                    if !row.get(dep_name).is_some_and(Value::is_null) {
                        continue;
                    }
                    let Some(dep) = null_source(entity, dep_name, row) else {
                        continue;
                    };
                    let dep_name = &dep.name;
                    if is_replaced(dep)
                        || dep.is_default_chain()
                        || plan.stateful.contains_key(dep_name)
                    {
                        continue;
                    }
                    if let Some(outcome) = generate_required(plan, dep, ctx, streams)? {
                        row.insert(dep_name.clone(), outcome.value);
                        if let Some((disc_name, disc_val)) = outcome.discriminator {
                            row.insert(disc_name, disc_val);
                        }
                        progress = true;
                    } else {
                        ctx.note(format!(
                            "{}.{dep_name}: no value available although {field_name} requires one",
                            entity.name
                        ));
                    }
                }
            }
        }
        if !progress {
            return Ok(filled);
        }
        filled = true;
    }
}

/// The field to give a value so that the null field `name` gets one: itself, or the reference
/// that its `@lookup` follows if that is null.
fn null_source<'e>(
    entity: &'e Entity,
    name: &str,
    row: &IndexMap<String, Value>,
) -> Option<&'e Field> {
    let mut field = entity.fields.get(name)?;
    // Lookups that follow each other in a circle have no source.
    for _ in 0..entity.fields.len() {
        let reference = field.decorators.iter().find_map(|d| match d {
            Decorator::Lookup { ref_field, .. } => Some(ref_field),
            _ => None,
        });
        match reference.filter(|name| row.get(*name).is_some_and(Value::is_null)) {
            Some(reference) => field = entity.fields.get(reference)?,
            None => break,
        }
    }
    Some(field)
}

/// Warn about the rows in which a field that `@dependent_required` names is null although it is
/// computed: such a field cannot be given another value.
fn warn_missing_computed(entity: &Entity, rows: &[Row], ctx: &GenerationContext<'_>) {
    let is_computed = |field: &Field| {
        is_replaced(field)
            || field.is_default_chain()
            || is_stateful(field)
            || field.inverse_field.is_some()
    };
    let is_null = |row: &Row, name: &str| row.get(name).is_none_or(Value::is_null);
    for (trigger, field) in &entity.fields {
        for dec in &field.decorators {
            let Decorator::DependentRequired(names) = dec else {
                continue;
            };
            let computed = names
                .iter()
                .filter(|name| entity.fields.get(*name).is_some_and(is_computed));
            for name in computed {
                let is_missing = |row: &&Row| !is_null(row, trigger) && is_null(row, name);
                let missing = rows.iter().filter(is_missing).count();
                if missing > 0 {
                    ctx.warnings.warn(&format!(
                        "{}.{name} is null in {missing} row(s) although {trigger} requires a value: it is computed",
                        entity.name
                    ));
                }
            }
        }
    }
}

/// Generate a non-null value for `dep`, or `None` when its type has none to offer (such as a
/// self-reference on the first row).
fn generate_required(
    plan: &EntityPlan<'_>,
    dep: &Field,
    ctx: &mut GenerationContext<'_>,
    streams: &RowStreams,
) -> Result<Option<FieldGenOutcome>, DatjitError> {
    let entity = plan.entity;
    let base_rng = streams
        .field(&dep.name)
        .substream(&format!("dep_req:{}", dep.name));
    let mut outcome = generate_field(dep, entity, ctx, &mut base_rng.clone())?;
    for retry in 1..=8usize {
        if !outcome.value.is_null() {
            break;
        }
        let mut r = base_rng.substream(&format!("nonnull:{retry}"));
        outcome = generate_field(dep, entity, ctx, &mut r)?;
    }
    let required = ctx.tables.required(dep, without_nulls);
    if outcome.value.is_null() {
        let mut r = base_rng.substream("required");
        outcome = generate_field(&required, entity, ctx, &mut r)?;
    }

    outcome.value = choose_parent(plan, streams, &dep.name, outcome.value);
    let mut attempts = 0usize;
    loop {
        if outcome.value.is_null() {
            return Ok(None);
        }
        if !dep.is_unique() || claim_draw(plan, dep, &outcome.value, ctx) {
            return Ok(Some(outcome));
        }
        attempts += 1;
        if attempts > plan.unique_attempts {
            return Err(DatjitError::UniquenessExhausted {
                entity: entity.name.clone(),
                field: dep.name.clone(),
                attempts,
            });
        }
        let mut r = base_rng.substream(&format!("unique:{attempts}"));
        outcome = generate_field(dep, entity, ctx, &mut r)?;
        if outcome.value.is_null() {
            outcome = generate_field(&required, entity, ctx, &mut r)?;
        }
    }
}

/// A copy of `field` that cannot come out null by chance.
pub(crate) fn without_nulls(field: &Field) -> Field {
    let mut required = field.clone();
    required
        .decorators
        .retain(|d| !matches!(d, Decorator::NullRate(_) | Decorator::Optional));
    required.type_expr = field.type_expr.unwrap_nullable().clone();
    if let TypeExpr::Reference(
        ReferenceType::BelongsTo { optional, .. } | ReferenceType::SelfRef { optional, .. },
    ) = &mut required.type_expr
    {
        *optional = false;
    }
    required
}

/// Turn the generated rows of `entity` into the ones to emit: without `@internal` fields, and
/// with `@render(text)` applied, also to references to such a column.
fn finish_rows(entity: &Entity, rows: &mut [Row], keys: &RenderedKeys<'_>) {
    for field in entity.fields.values() {
        if field.is_internal() {
            for row in &mut *rows {
                row.shift_remove(&field.name);
            }
            continue;
        }
        if !keys.is_empty() {
            for value in rows.iter_mut().filter_map(|row| row.get_mut(&field.name)) {
                keys.apply(value, &field.type_expr);
            }
        }
        if field.is_render_text() {
            for row in &mut *rows {
                apply_render_text(field, row);
            }
        }
    }
}

pub(crate) fn generate_single_row_field(
    field: &Field,
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
) -> Result<(Value, Option<(String, Value)>), DatjitError> {
    if field.is_primary() {
        let val = generate_primary_key_field(field, entity, ctx, rng)?;
        return Ok((val, None));
    }
    if field.is_auto() {
        if let Some(val) = generate_auto_field(field, entity, ctx, rng) {
            return Ok((val, None));
        }
    }
    let outcome = generate_field(field, entity, ctx, rng)?;
    Ok((outcome.value, outcome.discriminator))
}

/// Generate a `@primary`/`@id` field respecting its declared type and decorators.
///
/// Only emits a seeded UUID when the declared type is `uuid` (with no overriding
/// pattern/values/llm) or a bare `string` with no overriding pattern/values/auto/len/llm.
/// All other declared types (e.g. `int @primary @auto`, `string @primary @pattern(...)`,
/// `int @primary @range(...)`) use their declared type & decorators.
fn generate_primary_key_field(
    field: &Field,
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
) -> Result<Value, DatjitError> {
    if field.is_auto() {
        if let Some(val) = generate_auto_field(field, entity, ctx, rng) {
            return Ok(val);
        }
    }

    let has_value_override = field.decorators.iter().any(|d| {
        matches!(
            d,
            Decorator::Pattern(_)
                | Decorator::Values(_)
                | Decorator::Llm { .. }
                | Decorator::LlmValues { .. }
                | Decorator::Len(_, _)
        )
    });

    if !has_value_override {
        match &field.type_expr {
            TypeExpr::Primitive(PrimitiveType::Uuid) => {
                return Ok(Value::Uuid(random_uuid_v4(rng).to_string()));
            }
            TypeExpr::Primitive(PrimitiveType::String(None)) => {
                return Ok(Value::String(random_uuid_v4(rng).to_string()));
            }
            TypeExpr::Primitive(PrimitiveType::String(Some(max))) if *max >= 36 => {
                return Ok(Value::String(random_uuid_v4(rng).to_string()));
            }
            _ => {}
        }
    }

    Ok(generate_field(field, entity, ctx, rng)?.value)
}

/// Generate the value of an `@auto` field: a counter, UUID or clock timestamp.
///
/// Returns `None` when `@auto` has no meaning for the declared type, which is then generated
/// like any other field.
fn generate_auto_field(
    field: &Field,
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
) -> Option<Value> {
    let ty = field.type_expr.unwrap_nullable();
    let val = match (ty, field.name.as_str()) {
        (TypeExpr::Primitive(PrimitiveType::Int(_)), "version") => Value::Int(1),
        (TypeExpr::Primitive(PrimitiveType::Int(_)), _) => {
            let key = format!("{}.{}", entity.name, field.name);
            Value::Int(ctx.next_counter(&key) as i64)
        }
        (TypeExpr::Primitive(PrimitiveType::Uuid), _) => {
            Value::Uuid(random_uuid_v4(rng).to_string())
        }
        (TypeExpr::Primitive(PrimitiveType::DateTime), _) => {
            Value::DateTime(ctx.clock.now().format("%Y-%m-%dT%H:%M:%S").to_string())
        }
        (TypeExpr::Primitive(PrimitiveType::Date), _) => {
            Value::Date(ctx.clock.now().format("%Y-%m-%d").to_string())
        }
        (_, "created_at" | "updated_at") => {
            Value::DateTime(ctx.clock.now().format("%Y-%m-%dT%H:%M:%S").to_string())
        }
        (TypeExpr::Primitive(PrimitiveType::String(_)), "version") => Value::String("1".into()),
        _ => return None,
    };
    Some(val)
}

#[cfg(test)]
mod tests {
    use super::*;
    use datjit_core::model::decorator::{
        Decorator, Expression, FieldPath, LiteralValue, PatternKind, RangeValue,
    };
    use datjit_core::model::rule::{Rule, RuleExpression, RuleModifier};
    use datjit_core::model::{Entity, Field, TypeDef, VolumeSpec};
    use datjit_core::ports::{CollectingWarningSink, LlmRequest};
    use datjit_core::types::{CompoundType, PrimitiveType, ReferenceType, SemanticType, TypeExpr};
    use datjit_corpus::CorpusRegistry;

    fn corpus_engine() -> GenerationEngine {
        GenerationEngine::new(Arc::new(CorpusRegistry::new("en-US")))
    }

    fn make_simple_doc() -> DdlDocument {
        let mut doc = DdlDocument::new("test");
        doc.seed = Some(42);

        let mut user = Entity::new("User");
        user.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid))
                .with_decorators(vec![Decorator::Primary]),
        );
        user.fields.insert(
            "name".into(),
            Field::new(
                "name",
                TypeExpr::Semantic(SemanticType::new("person", "full")),
            ),
        );
        user.fields.insert(
            "email".into(),
            Field::new("email", TypeExpr::Semantic(SemanticType::new("email", "")))
                .with_decorators(vec![Decorator::Unique]),
        );

        doc.entities.insert("User".into(), user);
        doc.volume.insert("User".into(), VolumeSpec::Exact(10));
        doc
    }

    #[test]
    fn test_engine_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<GenerationEngine>();
    }

    #[test]
    fn test_basic_generation_and_full_uuid_determinism() {
        let doc = make_simple_doc();
        let before = doc.clone();
        let engine = corpus_engine().with_seed(42);
        let ds1 = engine.generate(&doc).unwrap();
        let ds2 = engine.generate(&doc).unwrap();

        // Doc must NEVER be mutated
        assert_eq!(doc, before);

        // Full determinism INCLUDING UUID primary keys!
        assert_eq!(ds1.entities["User"].rows, ds2.entities["User"].rows);
        assert_eq!(ds1.entities["User"].row_count(), 10);
        assert_eq!(ds1.entities["User"].columns, vec!["id", "name", "email"]);
    }

    #[test]
    fn test_seed_and_locale_precedence() {
        let mut doc = make_simple_doc();
        doc.seed = Some(10);
        doc.generation.seed = Some(20);

        let engine = corpus_engine();
        // generation.seed beats doc.seed
        let ds_gen_seed = engine.generate(&doc).unwrap();
        let mut opts = GenerateOptions {
            seed: Some(20),
            ..Default::default()
        };
        let ds_explicit_20 = engine.generate_with_options(&doc, &opts).unwrap();
        assert_eq!(
            ds_gen_seed.entities["User"].rows,
            ds_explicit_20.entities["User"].rows
        );

        // opts.seed beats doc.generation.seed
        opts.seed = Some(99);
        let ds_explicit_99 = engine.generate_with_options(&doc, &opts).unwrap();
        assert_ne!(
            ds_gen_seed.entities["User"].rows,
            ds_explicit_99.entities["User"].rows
        );

        // No seed anywhere -> deterministic seed 0
        doc.seed = None;
        doc.generation.seed = None;
        let ds_zero_a = engine.generate(&doc).unwrap();
        let ds_zero_b = engine.generate(&doc).unwrap();
        assert_eq!(
            ds_zero_a.entities["User"].rows,
            ds_zero_b.entities["User"].rows
        );
    }

    #[test]
    fn test_unique_null_rate_exempts_nulls() {
        let mut doc = DdlDocument::new("test_null_unique");
        doc.seed = Some(7);
        let mut item = Entity::new("Item");
        item.fields.insert(
            "code".into(),
            Field::new("code", TypeExpr::Primitive(PrimitiveType::String(None)))
                .with_decorators(vec![Decorator::Unique, Decorator::NullRate(0.6)]),
        );
        doc.entities.insert("Item".into(), item);
        doc.volume.insert("Item".into(), VolumeSpec::Exact(30));

        let ds = GenerationEngine::without_corpus().generate(&doc).unwrap();
        let rows = &ds.entities["Item"].rows;
        assert_eq!(rows.len(), 30);

        let null_count = rows.iter().filter(|r| r["code"].is_null()).count();
        assert!(null_count >= 5, "expected multiple nulls, got {null_count}");

        // Non-null values must all be distinct
        let non_nulls: Vec<_> = rows
            .iter()
            .filter(|r| !r["code"].is_null())
            .map(|r| r["code"].to_output_string())
            .collect();
        let unique: HashSet<_> = non_nulls.iter().collect();
        assert_eq!(non_nulls.len(), unique.len());
    }

    #[test]
    fn test_transactional_unique_rollback_across_rule_retries() {
        // An entity has a tiny unique space `id: int @unique @range(1..3)` (3 rows)
        // plus a strict rule `flag == true`. On retries, failed row attempts must
        // roll back their consumed unique `id` so the 3-value space is not exhausted!
        let mut doc = DdlDocument::new("rollback");
        doc.seed = Some(42);

        let mut e = Entity::new("Slot");
        e.fields.insert(
            "slot_id".into(),
            Field::new("slot_id", TypeExpr::Primitive(PrimitiveType::Int(None))).with_decorators(
                vec![
                    Decorator::Unique,
                    Decorator::Range {
                        lo: RangeValue::Int(1),
                        hi: RangeValue::Int(3),
                        lo_exclusive: false,
                        hi_exclusive: false,
                    },
                ],
            ),
        );
        e.fields.insert(
            "ok".into(),
            Field::new("ok", TypeExpr::Primitive(PrimitiveType::Bool)),
        );
        doc.entities.insert("Slot".into(), e);
        doc.volume.insert("Slot".into(), VolumeSpec::Exact(3));
        doc.rules.push(Rule {
            expression: RuleExpression::Expr("Slot.ok == true".into()),
            modifier: RuleModifier::Strict,
            message: None,
            raw_expr: Some("Slot.ok == true".into()),
        });

        // Verify across seeds 0..10 (multiple seeds trigger rule retries on row 0/1/2)
        // that failed attempts roll back `unique_sets` so the 3-slot space is never exhausted.
        for seed in 0..10u64 {
            doc.seed = Some(seed);
            let ds = GenerationEngine::without_corpus().generate(&doc).unwrap();
            assert_eq!(ds.entities["Slot"].row_count(), 3);
            let ids: HashSet<_> = ds.entities["Slot"]
                .rows
                .iter()
                .map(|r| r["slot_id"].as_i64().unwrap())
                .collect();
            assert_eq!(ids, HashSet::from([1, 2, 3]));
            assert!(ds.entities["Slot"]
                .rows
                .iter()
                .all(|r| r["ok"] == Value::Bool(true)));
        }
    }

    #[test]
    fn test_primary_key_declared_type_and_fk_pk_map_resolution() {
        let mut doc = DdlDocument::new("pk_test");
        doc.seed = Some(1);

        // Non-PK field comes FIRST; PK is `code: string @primary @pattern("REG-{000}")`
        let mut region = Entity::new("Region");
        region.fields.insert(
            "label".into(),
            Field::new("label", TypeExpr::Primitive(PrimitiveType::String(None))),
        );
        region.fields.insert(
            "code".into(),
            Field::new("code", TypeExpr::Primitive(PrimitiveType::String(None))).with_decorators(
                vec![
                    Decorator::Primary,
                    Decorator::Pattern(PatternKind::Template("REG-{000}".into())),
                ],
            ),
        );
        region.fields.insert(
            "alt_code".into(),
            Field::new("alt_code", TypeExpr::Primitive(PrimitiveType::String(None)))
                .with_decorators(vec![Decorator::Pattern(PatternKind::Template(
                    "ALT-{seq}".into(),
                ))]),
        );

        let mut office = Entity::new("Office");
        office.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
                .with_decorators(vec![Decorator::Primary, Decorator::Auto]),
        );
        office.fields.insert(
            "region".into(),
            Field::new(
                "region",
                TypeExpr::Reference(ReferenceType::BelongsTo {
                    target: "Region".into(),
                    target_field: None,
                    optional: false,
                }),
            ),
        );
        office.fields.insert(
            "region_alt".into(),
            Field::new(
                "region_alt",
                TypeExpr::Reference(ReferenceType::BelongsTo {
                    target: "Region".into(),
                    target_field: Some("alt_code".into()),
                    optional: false,
                }),
            ),
        );

        doc.entities.insert("Region".into(), region);
        doc.entities.insert("Office".into(), office);
        doc.volume.insert("Region".into(), VolumeSpec::Exact(4));
        doc.volume.insert("Office".into(), VolumeSpec::Exact(6));

        let ds = GenerationEngine::without_corpus().generate(&doc).unwrap();
        let region_codes: HashSet<String> = ds.entities["Region"]
            .rows
            .iter()
            .map(|r| {
                let c = r["code"].to_output_string();
                assert!(c.starts_with("REG-"), "PK should honor @pattern, got {c}");
                c
            })
            .collect();
        let alt_codes: HashSet<String> = ds.entities["Region"]
            .rows
            .iter()
            .map(|r| r["alt_code"].to_output_string())
            .collect();

        for (i, row) in ds.entities["Office"].rows.iter().enumerate() {
            assert_eq!(row["id"], Value::Int((i + 1) as i64));
            assert!(region_codes.contains(&row["region"].to_output_string()));
            assert!(alt_codes.contains(&row["region_alt"].to_output_string()));
        }
    }

    #[test]
    fn test_per_field_seq_counters_do_not_collide() {
        let mut doc = DdlDocument::new("seq");
        doc.seed = Some(1);
        let mut e = Entity::new("Widget");
        e.fields.insert(
            "a".into(),
            Field::new("a", TypeExpr::Primitive(PrimitiveType::String(None))).with_decorators(
                vec![Decorator::Pattern(PatternKind::Template("A-{seq}".into()))],
            ),
        );
        e.fields.insert(
            "b".into(),
            Field::new("b", TypeExpr::Primitive(PrimitiveType::String(None))).with_decorators(
                vec![Decorator::Pattern(PatternKind::Template("B-{seq}".into()))],
            ),
        );
        doc.entities.insert("Widget".into(), e);
        doc.volume.insert("Widget".into(), VolumeSpec::Exact(3));

        let ds = GenerationEngine::without_corpus().generate(&doc).unwrap();
        let rows = &ds.entities["Widget"].rows;
        assert_eq!(rows[0]["a"], Value::String("A-1".into()));
        assert_eq!(rows[0]["b"], Value::String("B-1".into()));
        assert_eq!(rows[2]["a"], Value::String("A-3".into()));
        assert_eq!(rows[2]["b"], Value::String("B-3".into()));
    }

    #[test]
    fn test_reusable_typedefs_and_nested_named_enums() {
        let mut doc = DdlDocument::new("typedefs");
        doc.seed = Some(42);

        let mut addr = TypeDef {
            name: "Address".into(),
            fields: IndexMap::new(),
        };
        addr.fields.insert(
            "city".into(),
            Field::new(
                "city",
                TypeExpr::Semantic(SemanticType::new("address", "city")),
            ),
        );
        addr.fields.insert(
            "zip".into(),
            Field::new(
                "zip",
                TypeExpr::Semantic(SemanticType::new("address", "zip")),
            ),
        );
        doc.types.insert("Address".into(), addr);

        doc.enums.insert(
            "Tag".into(),
            datjit_core::model::enum_def::EnumDef::simple("Tag", vec!["vip", "new", "beta"]),
        );

        let mut customer = Entity::new("Customer");
        customer.fields.insert(
            "billing".into(),
            Field::new("billing", TypeExpr::Named("Address".into())),
        );
        customer.fields.insert(
            "tags".into(),
            Field::new(
                "tags",
                TypeExpr::Compound(CompoundType::List(Box::new(TypeExpr::Named("Tag".into())))),
            )
            .with_decorators(vec![Decorator::Count(
                datjit_core::model::decorator::CountSpec::Exact(3),
            )]),
        );
        doc.entities.insert("Customer".into(), customer);
        doc.volume.insert("Customer".into(), VolumeSpec::Exact(5));

        let ds = corpus_engine().generate(&doc).unwrap();
        for row in &ds.entities["Customer"].rows {
            match &row["billing"] {
                Value::Map(pairs) => {
                    assert_eq!(pairs.len(), 2);
                    assert_eq!(pairs[0].0, "city");
                    assert_eq!(pairs[1].0, "zip");
                }
                other => panic!("expected Value::Map for Address, got {other:?}"),
            }
            match &row["tags"] {
                Value::List(items) => {
                    assert_eq!(items.len(), 3);
                    for item in items {
                        let s = item.to_output_string();
                        assert!(["vip", "new", "beta"].contains(&s.as_str()));
                    }
                }
                other => panic!("expected Value::List for tags, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_to_many_refs_without_replacement_and_entity_filter() {
        let mut doc = DdlDocument::new("many");
        doc.seed = Some(42);

        let mut tag = Entity::new("Tag");
        tag.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
                .with_decorators(vec![Decorator::Primary, Decorator::Auto]),
        );
        tag.fields.insert(
            "slug".into(),
            Field::new("slug", TypeExpr::Primitive(PrimitiveType::String(None))).with_decorators(
                vec![Decorator::Pattern(PatternKind::Template(
                    "tag-{seq}".into(),
                ))],
            ),
        );

        let mut post = Entity::new("Post");
        post.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
                .with_decorators(vec![Decorator::Primary, Decorator::Auto]),
        );
        post.fields.insert(
            "tags".into(),
            Field::new(
                "tags",
                TypeExpr::Reference(ReferenceType::ManyToMany {
                    target: "Tag".into(),
                    target_field: Some("slug".into()),
                }),
            )
            .with_decorators(vec![Decorator::Count(
                datjit_core::model::decorator::CountSpec::Range(2, 4),
            )]),
        );

        doc.entities.insert("Tag".into(), tag);
        doc.entities.insert("Post".into(), post);
        doc.volume.insert("Tag".into(), VolumeSpec::Exact(5));
        doc.volume.insert("Post".into(), VolumeSpec::Exact(8));

        let engine = GenerationEngine::without_corpus();
        let full = engine.generate(&doc).unwrap();
        let filtered = engine
            .generate_with_options(
                &doc,
                &GenerateOptions {
                    entity_filter: Some("Post".into()),
                    ..Default::default()
                },
            )
            .unwrap();

        // Filtered output contains ONLY Post, and rows are byte-identical to full run!
        assert_eq!(filtered.entities.len(), 1);
        assert!(filtered.entities.contains_key("Post"));
        assert_eq!(filtered.entities["Post"].rows, full.entities["Post"].rows);

        for row in &filtered.entities["Post"].rows {
            if let Value::List(tags) = &row["tags"] {
                assert!((2..=4).contains(&tags.len()));
                let strs: Vec<String> = tags.iter().map(Value::to_output_string).collect();
                let uniq: HashSet<&String> = strs.iter().collect();
                assert_eq!(
                    strs.len(),
                    uniq.len(),
                    "to-many must sample without replacement"
                );
                assert!(strs.iter().all(|s| s.starts_with("tag-")));
            } else {
                panic!("expected List for many-to-many tags");
            }
        }
    }

    #[test]
    fn test_internal_stripping_and_warn_sink_and_custom_llm_provider() {
        struct MockLlm;
        impl LlmProvider for MockLlm {
            fn complete(&self, request: &LlmRequest) -> Result<String, DatjitError> {
                Ok(format!("LLM({})", request.prompt))
            }
            fn provider_name(&self) -> &str {
                "mock"
            }
        }

        let mut doc = DdlDocument::new("features");
        doc.seed = Some(42);
        let mut e = Entity::new("Article");
        e.fields.insert(
            "secret_base".into(),
            Field::new("secret_base", TypeExpr::Primitive(PrimitiveType::Int(None)))
                .with_decorators(vec![
                    Decorator::Internal,
                    Decorator::Values(vec!["10".into()]),
                ]),
        );
        e.fields.insert(
            "doubled".into(),
            Field::new("doubled", TypeExpr::Primitive(PrimitiveType::Int(None))).with_decorators(
                vec![Decorator::Derived(Expression::BinaryOp {
                    left: Box::new(Expression::FieldRef(FieldPath::parse("secret_base"))),
                    op: datjit_core::model::decorator::BinaryOp::Mul,
                    right: Box::new(Expression::Literal(LiteralValue::Int(2))),
                })],
            ),
        );
        e.fields.insert(
            "summary".into(),
            Field::new("summary", TypeExpr::Primitive(PrimitiveType::String(None)))
                .with_decorators(vec![Decorator::Llm {
                    prompt: "summarize".into(),
                    overrides: Default::default(),
                }]),
        );
        doc.entities.insert("Article".into(), e);
        doc.volume.insert("Article".into(), VolumeSpec::Exact(5));
        // Always-violated @warn rule -> must emit ONCE (not 5x or 50x)
        doc.rules.push(Rule {
            expression: RuleExpression::Expr("Article.doubled > 100".into()),
            modifier: RuleModifier::Warn,
            message: Some("doubled too small".into()),
            raw_expr: Some("Article.doubled > 100".into()),
        });

        let sink = Arc::new(CollectingWarningSink::new());
        let engine = GenerationEngine::without_corpus()
            .with_llm(Arc::new(MockLlm))
            .with_warning_sink(sink.clone());

        let ds = engine.generate(&doc).unwrap();
        let articles = &ds.entities["Article"];
        assert!(!articles.columns.contains(&"secret_base".to_string()));
        for row in &articles.rows {
            assert!(
                !row.contains_key("secret_base"),
                "@internal must be stripped"
            );
            assert_eq!(row["doubled"], Value::Int(20));
            assert_eq!(row["summary"], Value::String("LLM(summarize)".into()));
        }
        // Emitted once in dataset post-pass (zero retry spam)
        assert_eq!(sink.warnings(), vec!["doubled too small"]);
    }

    #[test]
    fn test_locale_precedence_passed_to_corpus_provider() {
        use std::sync::Mutex;

        struct LocaleRecordingCorpus {
            seen: Mutex<Vec<String>>,
        }
        impl CorpusProvider for LocaleRecordingCorpus {
            fn sample(
                &self,
                _semantic: &SemanticType,
                _rng: &mut dyn datjit_core::ports::corpus::RngCore,
            ) -> Result<Value, DatjitError> {
                Ok(Value::String("default".into()))
            }
            fn sample_for_locale(
                &self,
                _semantic: &SemanticType,
                locale: &str,
                _rng: &mut dyn datjit_core::ports::corpus::RngCore,
            ) -> Result<Value, DatjitError> {
                self.seen.lock().unwrap().push(locale.to_string());
                Ok(Value::String(format!("name:{locale}")))
            }
            fn available_locales(&self) -> Vec<String> {
                vec![
                    "en-US".into(),
                    "es-ES".into(),
                    "fr-FR".into(),
                    "de-DE".into(),
                ]
            }
            fn set_locale(&mut self, _locale: &str) -> Result<(), DatjitError> {
                Ok(())
            }
        }

        let mut doc = DdlDocument::new("loc");
        doc.seed = Some(1);
        let mut e = Entity::new("Person");
        e.fields.insert(
            "name".into(),
            Field::new(
                "name",
                TypeExpr::Semantic(SemanticType::new("person", "full")),
            ),
        );
        doc.entities.insert("Person".into(), e);
        doc.volume.insert("Person".into(), VolumeSpec::Exact(1));

        // 1. Default -> "en-US"
        let c1 = Arc::new(LocaleRecordingCorpus {
            seen: Mutex::new(Vec::new()),
        });
        let ds = GenerationEngine::new(c1.clone()).generate(&doc).unwrap();
        assert_eq!(
            ds.entities["Person"].rows[0]["name"],
            Value::String("name:en-US".into())
        );

        // 2. doc.locale -> "es-ES"
        doc.locale = "es-ES".into();
        let c2 = Arc::new(LocaleRecordingCorpus {
            seen: Mutex::new(Vec::new()),
        });
        let ds = GenerationEngine::new(c2.clone()).generate(&doc).unwrap();
        assert_eq!(
            ds.entities["Person"].rows[0]["name"],
            Value::String("name:es-ES".into())
        );

        // 3. doc.generation.locale beats doc.locale -> "de-DE"
        doc.generation.locale = "de-DE".into();
        let c3 = Arc::new(LocaleRecordingCorpus {
            seen: Mutex::new(Vec::new()),
        });
        let ds = GenerationEngine::new(c3.clone()).generate(&doc).unwrap();
        assert_eq!(
            ds.entities["Person"].rows[0]["name"],
            Value::String("name:de-DE".into())
        );

        // 4. engine.with_locale beats doc.generation.locale -> "ja-JP"
        let c4 = Arc::new(LocaleRecordingCorpus {
            seen: Mutex::new(Vec::new()),
        });
        let ds = GenerationEngine::new(c4.clone())
            .with_locale("ja-JP")
            .generate(&doc)
            .unwrap();
        assert_eq!(
            ds.entities["Person"].rows[0]["name"],
            Value::String("name:ja-JP".into())
        );

        // 5. opts.locale beats everything -> "fr-FR"
        let c5 = Arc::new(LocaleRecordingCorpus {
            seen: Mutex::new(Vec::new()),
        });
        let ds = GenerationEngine::new(c5.clone())
            .with_locale("ja-JP")
            .generate_with_options(
                &doc,
                &GenerateOptions {
                    locale: Some("fr-FR".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            ds.entities["Person"].rows[0]["name"],
            Value::String("name:fr-FR".into())
        );
    }

    #[test]
    fn test_uniqueness_exhausted_and_unknown_entity_filter() {
        let mut doc = DdlDocument::new("err_cases");
        doc.seed = Some(1);
        let mut e = Entity::new("Bit");
        e.fields.insert(
            "flag".into(),
            Field::new("flag", TypeExpr::Primitive(PrimitiveType::Bool))
                .with_decorators(vec![Decorator::Unique]),
        );
        doc.entities.insert("Bit".into(), e);
        doc.volume.insert("Bit".into(), VolumeSpec::Exact(5));

        let err = GenerationEngine::without_corpus()
            .generate(&doc)
            .unwrap_err();
        assert!(
            matches!(err, DatjitError::UniquenessExhausted { .. }),
            "expected UniquenessExhausted, got {err:?}"
        );

        let filter_err = GenerationEngine::without_corpus()
            .generate_with_options(
                &doc,
                &GenerateOptions {
                    entity_filter: Some("NoSuchEntity".into()),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(
            matches!(filter_err, DatjitError::UnknownEntity(ref n) if n == "NoSuchEntity"),
            "expected UnknownEntity, got {filter_err:?}"
        );
    }

    #[test]
    fn test_dependent_required_with_unique_and_unique_items() {
        let mut doc = DdlDocument::new("deps");
        doc.seed = Some(42);
        let mut e = Entity::new("Shipment");
        e.fields.insert(
            "method".into(),
            Field::new("method", TypeExpr::Primitive(PrimitiveType::String(None))).with_decorators(
                vec![
                    Decorator::Values(vec!["air".into()]),
                    Decorator::DependentRequired(vec!["tracking".into()]),
                ],
            ),
        );
        e.fields.insert(
            "tracking".into(),
            Field::new("tracking", TypeExpr::Primitive(PrimitiveType::String(None)))
                .with_decorators(vec![
                    Decorator::Unique,
                    Decorator::NullRate(0.9),
                    Decorator::Pattern(PatternKind::Template("TRK-{000000}".into())),
                ]),
        );
        e.fields.insert(
            "tags".into(),
            Field::new(
                "tags",
                TypeExpr::Compound(CompoundType::List(Box::new(TypeExpr::Enum(
                    datjit_core::types::EnumRef::Inline(vec![
                        "a".into(),
                        "b".into(),
                        "c".into(),
                        "d".into(),
                        "e".into(),
                    ]),
                )))),
            )
            .with_decorators(vec![
                Decorator::UniqueItems,
                Decorator::Count(datjit_core::model::decorator::CountSpec::Exact(4)),
            ]),
        );
        doc.entities.insert("Shipment".into(), e);
        doc.volume.insert("Shipment".into(), VolumeSpec::Exact(15));

        let ds = GenerationEngine::without_corpus().generate(&doc).unwrap();
        let mut trackings = HashSet::new();
        for row in &ds.entities["Shipment"].rows {
            assert!(!row["tracking"].is_null());
            assert!(
                trackings.insert(row["tracking"].to_output_string()),
                "regenerated @dependent_required @unique tracking must remain unique"
            );
            if let Value::List(tags) = &row["tags"] {
                assert_eq!(tags.len(), 4);
                let uniq: HashSet<_> = tags.iter().map(Value::to_output_string).collect();
                assert_eq!(uniq.len(), 4);
            } else {
                panic!("expected List for tags");
            }
        }
    }

    #[test]
    fn test_counter_rollback_no_gaps_on_rule_retry() {
        let mut doc = DdlDocument::new("counter_rb");
        doc.seed = Some(7);
        let mut e = Entity::new("Ticket");
        e.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
                .with_decorators(vec![Decorator::Primary, Decorator::Auto]),
        );
        e.fields.insert(
            "code".into(),
            Field::new("code", TypeExpr::Primitive(PrimitiveType::String(None))).with_decorators(
                vec![Decorator::Pattern(PatternKind::Template("T-{seq}".into()))],
            ),
        );
        e.fields.insert(
            "ok".into(),
            Field::new("ok", TypeExpr::Primitive(PrimitiveType::Bool)),
        );
        doc.entities.insert("Ticket".into(), e);
        doc.volume.insert("Ticket".into(), VolumeSpec::Exact(5));
        doc.rules.push(Rule {
            expression: RuleExpression::Expr("Ticket.ok == true".into()),
            modifier: RuleModifier::Strict,
            message: None,
            raw_expr: Some("Ticket.ok == true".into()),
        });

        let ds = GenerationEngine::without_corpus().generate(&doc).unwrap();
        for (i, row) in ds.entities["Ticket"].rows.iter().enumerate() {
            assert_eq!(row["id"], Value::Int((i + 1) as i64));
            assert_eq!(row["code"], Value::String(format!("T-{}", i + 1)));
        }
    }
}
