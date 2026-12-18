//! Hexagonal deterministic [`GenerationEngine`] implementing [`DataGenerator`].

use std::collections::HashSet;
use std::sync::Arc;

use indexmap::IndexMap;

use datjit_core::error::DatjitError;
use datjit_core::model::decorator::Decorator;
use datjit_core::model::entity::{Entity, Field};
use datjit_core::model::DdlDocument;
use datjit_core::ports::generator::{DataGenerator, EntityData, GeneratedDataSet};
use datjit_core::ports::{
    Clock, CorpusProvider, FixedClock, GenerateOptions, LlmProvider, NoopWarningSink, WarningSink,
};
use datjit_core::stateful::{is_stateful, validate_stateful};
use datjit_core::types::{PrimitiveType, TypeExpr};
use datjit_core::value::Value;

use crate::coherence::{derive_from_value, generate_coherence_groups};
use crate::constraint::{
    compile_rules, enforce_cross_row_rules, enforce_row_rules, enforce_warn_rules,
};
use crate::context::GenerationContext;
use crate::expr_eval::{evaluate_expr, is_truthy, resolve_field_path};
use crate::field_gen::generate_field;
use crate::passes::bounds::{apply_date_offsets, apply_numeric_bounds};
use crate::passes::coverage::apply_coverage;
use crate::passes::dirty::apply_dirty;
use crate::passes::lookup::{apply_lookups, reapply_lookups_for_refs};
use crate::passes::maps::apply_value_maps;
use crate::passes::render::{apply_render_text_row, apply_render_text_value, is_render_text};
use crate::passes::stateful::apply_stateful_sequences;
use crate::plan::GenerationPlan;
use crate::rng::{random_uuid_v4, SeededRng};

const MAX_RULE_RETRIES: usize = 10;
const MAX_UNIQUE_ATTEMPTS: usize = 100;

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

    /// Create a lightweight generation engine with no external corpus (uses built-in fallbacks).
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
        let compiled_rules = compile_rules(doc);
        let root_rng = SeededRng::new(seed);

        let mut ctx = GenerationContext::new(
            doc,
            locale,
            self.corpus.clone(),
            self.llm.clone(),
            self.clock.clone(),
            self.warnings.clone(),
        )
        .with_profile(opts.effective_profile());

        let mut dataset = GeneratedDataSet::new();

        for entity_name in &plan.entity_order {
            let Some(entity) = doc.entities.get(entity_name.as_str()) else {
                continue;
            };
            let volume = plan
                .volumes
                .get(entity_name)
                .copied()
                .unwrap_or(datjit_core::plan::DEFAULT_ENTITY_VOLUME);
            let has_timestamps = entity
                .meta
                .iter()
                .any(|d| matches!(d, Decorator::Timestamps));

            // Visible columns exclude `@internal` fields and append `@timestamps` columns.
            let mut columns: Vec<String> = entity
                .fields
                .iter()
                .filter(|(_, f)| !f.is_internal())
                .map(|(k, _)| k.clone())
                .collect();
            if has_timestamps {
                if !columns.iter().any(|c| c == "created_at") {
                    columns.push("created_at".into());
                }
                if !columns.iter().any(|c| c == "updated_at") {
                    columns.push("updated_at".into());
                }
            }

            let mut entity_data = EntityData::new(entity_name.clone(), columns);
            let ent_rng = root_rng.substream(&format!("entity:{entity_name}"));

            for row_idx in 0..volume {
                let row_rng = ent_rng.substream(&format!("row:{row_idx}"));
                let mut row = IndexMap::new();

                for attempt in 0..=MAX_RULE_RETRIES {
                    let unique_snapshot = ctx.snapshot_entity_unique(entity_name);
                    let counter_snapshot = ctx.snapshot_entity_counters(entity_name);
                    let mut attempt_rng = if attempt == 0 {
                        row_rng.clone()
                    } else {
                        row_rng.substream(&format!("attempt:{attempt}"))
                    };

                    row = generate_row(entity, has_timestamps, &mut ctx, &mut attempt_rng)?;

                    let mut rule_rng = row_rng.substream("rules");
                    match enforce_row_rules(&compiled_rules, entity_name, &row, &ctx, &mut rule_rng)
                    {
                        Ok(()) => break,
                        Err(e) => {
                            ctx.restore_entity_unique(entity_name, unique_snapshot);
                            ctx.restore_entity_counters(entity_name, counter_snapshot);
                            if attempt == MAX_RULE_RETRIES {
                                return Err(e);
                            }
                        }
                    }
                }

                entity_data.rows.push(row.clone());
                ctx.generated
                    .entry(entity_name.clone())
                    .or_default()
                    .push(row);
            }

            // Entity post-pass 1: stateful time-series sequences (`@series`, `@walk`, `@chain`).
            if apply_stateful_sequences(entity, &mut entity_data.rows, &ent_rng, &ctx)? {
                ctx.generated
                    .insert(entity_name.clone(), entity_data.rows.clone());
            }

            // Entity post-pass 2: `@coverage(all)` single belongs-to reference coverage.
            let reassigned_refs = apply_coverage(entity, &mut entity_data.rows, &ent_rng, &ctx);
            if !reassigned_refs.is_empty() {
                for row in &mut entity_data.rows {
                    let updated_lookups =
                        reapply_lookups_for_refs(entity, row, &mut ctx, &reassigned_refs);
                    for fname in updated_lookups.iter().chain(reassigned_refs.iter()) {
                        if let Some(field) = entity.fields.get(fname) {
                            if !field.is_internal() && is_render_text(field) {
                                if let Some(val) = row.get(fname).cloned() {
                                    row.insert(fname.clone(), apply_render_text_value(val, field));
                                }
                            }
                        }
                    }
                }
                ctx.generated
                    .insert(entity_name.clone(), entity_data.rows.clone());
            }

            // Entity post-pass 3: dataset-level `@warn` rules (no retry spam).
            enforce_warn_rules(&compiled_rules, entity_name, &entity_data.rows, &ctx);

            // Entity post-pass 4: cross-row rules (deterministic IndexMap grouping).
            let mut cross_rng = ent_rng.substream("cross_row");
            enforce_cross_row_rules(
                &doc.rules,
                entity_name,
                &mut entity_data.rows,
                &mut dataset,
                &mut ctx,
                &mut cross_rng,
            );

            // Entity post-pass 5: dirty-data injection (`@dirty` / `--dirty-rate`).
            if apply_dirty(entity, &mut entity_data.rows, &ent_rng, opts, &mut ctx) {
                ctx.generated
                    .insert(entity_name.clone(), entity_data.rows.clone());
            }

            // Mark entity complete so downstream lookups may safely memoize its index.
            ctx.mark_completed(entity_name);
            dataset.entities.insert(entity_name.clone(), entity_data);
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

/// Generate a single row for `entity` before `@internal` stripping.
fn generate_row(
    entity: &Entity,
    has_timestamps: bool,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
) -> Result<IndexMap<String, Value>, DatjitError> {
    let mut row = IndexMap::with_capacity(entity.fields.len());

    // Step 1: Coherence groups and on-demand `@from` sibling derivations
    let mut coh_rng = rng.substream("coherence");
    let coherence_values = generate_coherence_groups(entity, ctx, &mut coh_rng)?;
    let coherence_field_set: HashSet<String> = coherence_values.keys().cloned().collect();
    for (k, v) in coherence_values {
        if let Some(field) = entity.fields.get(&k) {
            if field.is_unique() && !v.is_null() {
                let mut val = v;
                let mut attempts = 0usize;
                let field_rng = rng.substream(&format!("field:{k}"));
                while !ctx.check_and_insert_unique(&entity.name, &k, &val) {
                    attempts += 1;
                    if attempts > MAX_UNIQUE_ATTEMPTS {
                        return Err(DatjitError::UniquenessExhausted {
                            entity: entity.name.clone(),
                            field: k.clone(),
                            attempts,
                        });
                    }
                    let mut retry_rng = field_rng.substream(&format!("unique:{attempts}"));
                    // Preserve `@from` derivation semantics when disambiguating collisions
                    if let Value::String(s) = &val {
                        if let Some((local, domain)) = s.split_once('@') {
                            val = Value::String(format!("{local}{attempts}@{domain}"));
                            continue;
                        }
                    }
                    if let Some(src_name) = field.decorators.iter().find_map(|d| match d {
                        Decorator::From(srcs) => srcs.first().cloned(),
                        _ => None,
                    }) {
                        if let Some(src_val) = row.get(&src_name) {
                            val = derive_from_value(&k, src_val, &mut retry_rng);
                            continue;
                        }
                    }
                    val = generate_field(field, entity, ctx, &mut retry_rng)?.value;
                }
                row.insert(k, val);
                continue;
            }
        }
        row.insert(k, v);
    }

    // Step 2: Generate remaining non-derived fields in definition order with per-field substreams
    for (field_name, field) in &entity.fields {
        if coherence_field_set.contains(field_name) && row.contains_key(field_name) {
            continue;
        }

        // Synthetic discriminator field: populated as side effect of its source polymorphic ref.
        if field.discriminator_for.is_some() {
            row.entry(field_name.clone()).or_insert(Value::Null);
            continue;
        }

        // Deferred evaluation fields and stateful sequence fields (populated in entity post-pass)
        if field.is_derived()
            || field.is_computed()
            || field.is_default_chain()
            || is_stateful(field)
        {
            row.insert(field_name.clone(), Value::Null);
            continue;
        }

        let mut field_rng = rng.substream(&format!("field:{field_name}"));
        let (mut value, mut disc_update) =
            generate_single_row_field(field, entity, ctx, &mut field_rng)?;

        // Enforce uniqueness (Value::Null is exempt inside `check_and_insert_unique`).
        // Derive a fresh per-attempt substream so substream-based generators (TypeDef, @llm)
        // produce distinct candidates on every retry.
        if field.is_unique() {
            let mut attempts = 0usize;
            while !ctx.check_and_insert_unique(&entity.name, field_name, &value) {
                attempts += 1;
                if attempts > MAX_UNIQUE_ATTEMPTS {
                    return Err(DatjitError::UniquenessExhausted {
                        entity: entity.name.clone(),
                        field: field_name.clone(),
                        attempts,
                    });
                }
                let mut retry_rng = field_rng.substream(&format!("unique:{attempts}"));
                let (next_val, next_disc) =
                    generate_single_row_field(field, entity, ctx, &mut retry_rng)?;
                value = next_val;
                disc_update = next_disc;
            }
        }

        row.insert(field_name.clone(), value);
        if let Some((disc_name, disc_val)) = disc_update {
            row.insert(disc_name, disc_val);
        }
    }

    // Step 2.5: Enforce `@dependent_required` (also honoring `@unique` on regenerated dependents)
    for (field_name, field) in &entity.fields {
        for dec in &field.decorators {
            if let Decorator::DependentRequired(deps) = dec {
                let is_present = row.get(field_name).map(|v| !v.is_null()).unwrap_or(false);
                if !is_present {
                    continue;
                }
                for dep_name in deps {
                    let is_null = row.get(dep_name).map(Value::is_null).unwrap_or(false);
                    if is_null {
                        if let Some(dep_field) = entity.fields.get(dep_name) {
                            let dep_base_rng = rng.substream(&format!("dep_req:{dep_name}"));
                            let mut outcome =
                                generate_field(dep_field, entity, ctx, &mut dep_base_rng.clone())?;
                            for retry in 1..=8usize {
                                if !outcome.value.is_null() {
                                    break;
                                }
                                let mut r = dep_base_rng.substream(&format!("nonnull:{retry}"));
                                outcome = generate_field(dep_field, entity, ctx, &mut r)?;
                            }
                            let mut final_val = if outcome.value.is_null() {
                                Value::String("required".into())
                            } else {
                                outcome.value
                            };
                            let mut final_disc = outcome.discriminator;
                            if dep_field.is_unique() {
                                let mut attempts = 0usize;
                                while !ctx.check_and_insert_unique(
                                    &entity.name,
                                    dep_name,
                                    &final_val,
                                ) {
                                    attempts += 1;
                                    if attempts > MAX_UNIQUE_ATTEMPTS {
                                        return Err(DatjitError::UniquenessExhausted {
                                            entity: entity.name.clone(),
                                            field: dep_name.clone(),
                                            attempts,
                                        });
                                    }
                                    let mut r =
                                        dep_base_rng.substream(&format!("unique:{attempts}"));
                                    let next = generate_field(dep_field, entity, ctx, &mut r)?;
                                    if !next.value.is_null() {
                                        final_val = next.value;
                                        final_disc = next.discriminator;
                                    } else {
                                        final_val = Value::String(format!("required_{attempts}"));
                                        final_disc = None;
                                    }
                                }
                            }
                            row.insert(dep_name.clone(), final_val);
                            if let Some((disc_name, disc_val)) = final_disc {
                                row.insert(disc_name, disc_val);
                            }
                        }
                    }
                }
            }
        }
    }

    // Step 3: Schema-fidelity passes (pass 1) before derived / default_chain / compute
    apply_lookups(entity, &mut row, ctx, Some(&coherence_field_set));
    apply_date_offsets(entity, &mut row, ctx, rng, Some(&coherence_field_set));
    apply_numeric_bounds(entity, &mut row, Some(&coherence_field_set));
    apply_value_maps(entity, &mut row, Some(&coherence_field_set));

    // Step 4a: Evaluate `@derived` fields
    for (field_name, field) in &entity.fields {
        if !field.is_derived() {
            continue;
        }
        for dec in &field.decorators {
            if let Decorator::Derived(expr) = dec {
                let env = ctx.eval_env(Some(entity.name.as_str()), &row);
                let derived_val = evaluate_expr(expr, &env)?;
                row.insert(field_name.clone(), derived_val);
                break;
            }
        }
    }

    // Step 4b: Evaluate `@default_chain` fields
    for (field_name, field) in &entity.fields {
        if !field.is_default_chain() {
            continue;
        }
        for dec in &field.decorators {
            if let Decorator::DefaultChain {
                sources,
                when,
                fallback,
            } = dec
            {
                let should_eval = match when {
                    Some(cond_expr) => {
                        let env = ctx.eval_env(Some(entity.name.as_str()), &row);
                        let cond = evaluate_expr(cond_expr, &env)?;
                        is_truthy(&cond)
                    }
                    None => true,
                };

                if should_eval {
                    let env = ctx.eval_env(Some(entity.name.as_str()), &row);
                    let mut resolved = None;
                    for source in sources {
                        let val = resolve_field_path(source, &env);
                        if !val.is_null() {
                            resolved = Some(val);
                            break;
                        }
                    }
                    let val = match resolved {
                        Some(v) => v,
                        None => match fallback {
                            Some(fb) => evaluate_expr(fb, &env).unwrap_or(Value::Null),
                            None => Value::Null,
                        },
                    };
                    row.insert(field_name.clone(), val);
                }
                break;
            }
        }
    }

    // Step 4c: Evaluate `@compute` fields
    for (field_name, field) in &entity.fields {
        if !field.is_computed() {
            continue;
        }
        for dec in &field.decorators {
            if let Decorator::Compute(branches) = dec {
                let mut matched = false;
                for branch in branches {
                    let env = ctx.eval_env(Some(entity.name.as_str()), &row);
                    if let Some(when_expr) = &branch.when {
                        let cond = evaluate_expr(when_expr, &env)?;
                        if is_truthy(&cond) {
                            let val = evaluate_expr(&branch.value, &env)?;
                            row.insert(field_name.clone(), val);
                            matched = true;
                            break;
                        }
                    } else {
                        let val = evaluate_expr(&branch.value, &env)?;
                        row.insert(field_name.clone(), val);
                        matched = true;
                        break;
                    }
                }
                if !matched {
                    row.insert(field_name.clone(), Value::Null);
                }
                break;
            }
        }
    }

    // Step 5: Re-apply numeric bounds and value maps (pass 2) after derived / default_chain / compute
    apply_numeric_bounds(entity, &mut row, Some(&coherence_field_set));
    apply_value_maps(entity, &mut row, Some(&coherence_field_set));

    // Step 6: `@render(text)` stringification (after all typed passes)
    apply_render_text_row(entity, &mut row);

    // Step 7: Add `@timestamps` fields anchored to the injected `Clock`
    if has_timestamps {
        let ts = ctx.clock.now().format("%Y-%m-%dT%H:%M:%S").to_string();
        row.entry("created_at".into())
            .or_insert_with(|| Value::DateTime(ts.clone()));
        row.entry("updated_at".into())
            .or_insert_with(|| Value::DateTime(ts));
    }

    // Step 8: Strip `@internal` fields before `@strict` / `@probability` rules
    strip_internal_fields(entity, &mut row);

    Ok(row)
}

fn strip_internal_fields(entity: &Entity, row: &mut IndexMap<String, Value>) {
    for (field_name, field) in &entity.fields {
        if field.is_internal() {
            row.shift_remove(field_name);
        }
    }
}

fn generate_single_row_field(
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
        let val = generate_auto_field(field, entity, ctx, rng);
        return Ok((val, None));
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
        return Ok(generate_auto_field(field, entity, ctx, rng));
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

fn generate_auto_field(
    field: &Field,
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
) -> Value {
    match field.name.as_str() {
        "created_at" | "updated_at" => {
            return Value::DateTime(ctx.clock.now().format("%Y-%m-%dT%H:%M:%S").to_string());
        }
        "version" => return Value::Int(1),
        _ => {}
    }
    match &field.type_expr {
        TypeExpr::Primitive(PrimitiveType::Int(_)) => {
            let key = format!("{}.{}", entity.name, field.name);
            Value::Int(ctx.next_counter(&key) as i64)
        }
        TypeExpr::Primitive(PrimitiveType::Uuid) => Value::Uuid(random_uuid_v4(rng).to_string()),
        TypeExpr::Primitive(PrimitiveType::DateTime) => {
            Value::DateTime(ctx.clock.now().format("%Y-%m-%dT%H:%M:%S").to_string())
        }
        TypeExpr::Primitive(PrimitiveType::Date) => {
            Value::Date(ctx.clock.now().format("%Y-%m-%d").to_string())
        }
        _ => Value::Null,
    }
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

        let engine = GenerationEngine::without_corpus();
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

        let ds = GenerationEngine::without_corpus().generate(&doc).unwrap();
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
