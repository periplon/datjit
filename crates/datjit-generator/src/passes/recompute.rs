//! What follows from the values that cross-row rules set (`on_violation: {set: ...}`).
//!
//! Such a value replaces one that other fields, of the same row or of rows that refer to it,
//! may have been computed from. Those are computed again, in dependency order and only where
//! they read a changed cell; a value that a rule set itself stays. Schemas whose rules set
//! nothing do no work here.

use std::collections::{BTreeSet, HashSet};

use indexmap::{IndexMap, IndexSet};

use datjit_core::error::DatjitError;
use datjit_core::expr::collect_field_paths;
use datjit_core::model::decorator::{Decorator, FieldPath, PatternKind};
use datjit_core::model::entity::{Entity, Field};
use datjit_core::model::rule::{Rule, RuleExpression, RuleModifier};
use datjit_core::model::DdlDocument;
use datjit_core::stateful::is_stateful;
use datjit_core::value::Value;

use crate::coherence::refresh_derived;
use crate::constraint::{composite_key, rule_label, violates, CompiledRule, Row};
use crate::context::GenerationContext;
use crate::engine::{is_replaced, without_nulls};
use crate::field_gen::generate_field;
use crate::passes::deferred::{field_paths, field_reads, path_reads, Column, Deferred};
use crate::passes::evaluate::resolve_field;
use crate::passes::lookup::{ref_target, row_index_by_key};
use crate::passes::render::apply_render_text_value;
use crate::rng::SeededRng;

/// Draws of a value that a field which a rule set requires.
const MAX_REQUIRED_ATTEMPTS: usize = 100;

/// Changed cells: the rows by `(entity, field)`.
pub type Cells = IndexMap<(String, String), BTreeSet<usize>>;

/// A field to compute again when something it reads has changed.
struct Step<'d> {
    entity: &'d Entity,
    /// Without `@correlated`, which relates the drawn values.
    field: Field,
    paths: Vec<FieldPath>,
    /// The siblings whose `@dependent_required` names this field, if it is a drawn one. It is
    /// computed again like any other field, and gets a value if it is null then.
    required_by: Vec<String>,
}

/// The fields computed, directly or not, from the columns that cross-row rules set.
#[derive(Default)]
pub struct Dependents<'d> {
    /// Each after the ones it reads.
    steps: Vec<Step<'d>>,
}

impl<'d> Dependents<'d> {
    /// Fails if a rule sets a column that has to stay as it is, or one that such a column is
    /// computed from.
    pub fn new(
        doc: &'d DdlDocument,
        late_rules: &[CompiledRule<'d>],
        referenced: &IndexMap<(String, String), String>,
    ) -> Result<Self, DatjitError> {
        let set: IndexSet<Column<'d>> =
            doc.rules.iter().flat_map(|r| set_columns(doc, r)).collect();
        if set.is_empty() {
            return Ok(Self::default());
        }
        let mut pending: IndexMap<Column<'d>, (Step<'d>, Vec<Column<'d>>)> = IndexMap::new();
        for entity in doc.entities.values() {
            for field in entity.fields.values() {
                let mut field = field.clone();
                field
                    .decorators
                    .retain(|d| !matches!(d, Decorator::Correlated(..)));
                let paths = field_paths(&field);
                let mut reads = field_reads(doc, entity, &field);
                let required_by = required_by(entity, &field);
                let requiring = required_by.iter();
                reads.extend(requiring.filter_map(|name| column(doc, &entity.name, name)));
                if let Some(column) = column(doc, &entity.name, &field.name) {
                    let step = Step {
                        entity,
                        field,
                        paths,
                        required_by,
                    };
                    pending.insert(column, (step, reads));
                }
            }
        }
        let affected = |start: IndexSet<Column<'d>>| {
            let mut columns = start;
            loop {
                let known = columns.len();
                for (column, (_, reads)) in &pending {
                    if reads.iter().any(|read| columns.contains(read)) {
                        columns.insert(*column);
                    }
                }
                if columns.len() == known {
                    return columns;
                }
            }
        };

        let columns = affected(set.clone());
        for &(entity, field) in &columns {
            let fail = |reason: String| {
                let what = if set.contains(&(entity, field)) {
                    "a cross_row rule sets this field"
                } else {
                    "a cross_row rule sets a value that this field is computed from"
                };
                Err(DatjitError::validation_field(
                    entity,
                    field,
                    format!("{what}, but {reason}"),
                ))
            };
            if let Some(user) = referenced.get(&(entity.to_string(), field.to_string())) {
                return fail(format!("{user} refers to its rows by it"));
            }
            let draws_number = |d: &Decorator| matches!(d, Decorator::Pattern(PatternKind::Template(t)) if t.contains("{seq}"));
            let field_def = pending.get(&(entity, field)).map(|(step, _)| &step.field);
            let is_from = |d: &Decorator| matches!(d, Decorator::From(_));
            if !set.contains(&(entity, field))
                && field_def.is_some_and(|f| {
                    f.decorators.iter().any(is_from) && f.decorators.iter().any(draws_number)
                })
            {
                return fail("its {seq} cannot be drawn again".into());
            }
        }
        let late = late_rules.iter().flat_map(|cr| set_columns(doc, cr.rule));
        for (entity, field) in affected(late.collect()) {
            let is_collection = |f: &Field| f.inverse_field.is_some();
            if pending
                .get(&(entity, field))
                .is_some_and(|(step, _)| is_collection(&step.field))
            {
                return Err(DatjitError::validation_field(
                    entity,
                    field,
                    "a cross_row rule that reads a reverse collection sets the reference that \
                     this one is filled from",
                ));
            }
        }

        pending.retain(|column, _| columns.contains(column));
        let mut steps = Vec::new();
        while !pending.is_empty() {
            // Fields that read each other in a circle have no order; any of them may start.
            let next = pending
                .iter()
                .position(|(column, (_, reads))| {
                    !reads.iter().any(|r| r != column && pending.contains_key(r))
                })
                .unwrap_or(0);
            if let Some((_, (step, reads))) = pending.shift_remove_index(next) {
                if !reads.is_empty() && step.field.inverse_field.is_none() {
                    steps.push(step);
                }
            }
        }
        Ok(Self { steps })
    }

    /// Compute again what was computed from the cells that a rule has just `set`, then check
    /// what the new values may have broken.
    ///
    /// `@unique` columns that got the same value twice are an error. Rows that no longer satisfy
    /// a `@strict` rule are reported: the action of the rule asked for these values.
    pub fn refresh<'r>(
        &self,
        set: Cells,
        rules: impl Iterator<Item = &'r CompiledRule<'r>>,
        deferred: Option<&Deferred<'d>>,
        ctx: &mut GenerationContext<'_>,
        root_rng: &SeededRng,
    ) -> Result<(), DatjitError> {
        if set.is_empty() {
            return Ok(());
        }
        let mut changed = set;
        for step in &self.steps {
            let entity = step.entity.name.as_str();
            let field = step.field.name.as_str();
            if deferred.is_some_and(|deferred| deferred.contains(entity, field)) {
                continue;
            }
            self.refresh_field(step, &mut changed, ctx, root_rng)?;
            fill_required(step, &mut changed, ctx, root_rng)?;
        }
        for ((entity, field), rows) in &changed {
            check_unique(entity, field, rows, ctx)?;
        }
        for rule in rules {
            check_rule(rule, &changed, ctx);
        }
        Ok(())
    }

    fn refresh_field(
        &self,
        step: &Step<'d>,
        changed: &mut Cells,
        ctx: &mut GenerationContext<'_>,
        root_rng: &SeededRng,
    ) -> Result<(), DatjitError> {
        let (entity, field) = (step.entity, &step.field);
        let reads = Reads::new(ctx.doc, Some(entity), &step.paths);
        let ent_rng = root_rng.substream(&format!("entity:{}", entity.name));
        ctx.work.start(&entity.name);
        for idx in 0..ctx.entity_rows(&entity.name).len() {
            ctx.work.spend(1)?;
            if !reads.touch(entity, idx, changed, ctx) || ctx.is_set(&entity.name, idx, &field.name)
            {
                continue;
            }
            // Other rows may read this one through a reference, so it stays in place.
            let mut row = ctx.entity_rows(&entity.name)[idx].clone();
            ctx.number_row(&entity.name, idx, &mut row);
            let row_rng = ent_rng.substream(&format!("row:{idx}"));
            let replaced: HashSet<String> = entity
                .fields
                .keys()
                .filter(|name| {
                    let column = (entity.name.clone(), name.to_string());
                    changed.get(&column).is_some_and(|rows| rows.contains(&idx))
                })
                .cloned()
                .collect();
            ctx.begin_attempt();
            refresh_derived(field, entity, &mut row, ctx, &row_rng, &replaced)?;
            resolve_field(entity, field, &mut row, ctx, &row_rng, true)?;
            ctx.commit_notices();
            let value = row.swap_remove(&field.name).unwrap_or(Value::Null);
            if write_cell(&entity.name, idx, &field.name, value, ctx) {
                changed
                    .entry((entity.name.clone(), field.name.clone()))
                    .or_default()
                    .insert(idx);
            }
        }
        ctx.flush_notices();
        Ok(())
    }
}

/// The siblings of `field` that need it to have a value. Computed fields are left alone, as they
/// are when a row is generated.
fn required_by(entity: &Entity, field: &Field) -> Vec<String> {
    if is_replaced(field) || field.is_default_chain() || is_stateful(field) {
        return Vec::new();
    }
    let requires = |other: &&Field| {
        other.decorators.iter().any(|d| match d {
            Decorator::DependentRequired(names) => names.contains(&field.name),
            _ => false,
        })
    };
    let requiring = entity.fields.values().filter(requires);
    requiring.map(|other| other.name.clone()).collect()
}

/// Draw a value for a field that is null in rows where a sibling requires one, if either of them
/// has changed.
fn fill_required(
    step: &Step<'_>,
    changed: &mut Cells,
    ctx: &mut GenerationContext<'_>,
    root_rng: &SeededRng,
) -> Result<(), DatjitError> {
    if step.required_by.is_empty() {
        return Ok(());
    }
    let (entity, field) = (step.entity, &step.field);
    let required = without_nulls(field);
    let ent_rng = root_rng.substream(&format!("entity:{}", entity.name));
    let mut rows = BTreeSet::new();
    // The field itself may have lost its value when it was computed again.
    for name in step.required_by.iter().chain([&field.name]) {
        let column = (entity.name.clone(), name.clone());
        rows.extend(changed.get(&column).into_iter().flatten().copied());
    }
    let all: HashSet<String> = entity.fields.keys().cloned().collect();
    ctx.work.start(&entity.name);
    for idx in rows {
        let row = &ctx.entity_rows(&entity.name)[idx];
        let is_null = |name: &String| row.get(name).is_none_or(Value::is_null);
        if !is_null(&field.name) || step.required_by.iter().all(is_null) {
            continue;
        }
        let mut row = row.clone();
        ctx.number_row(&entity.name, idx, &mut row);
        let rng = ent_rng.substream(&format!("row:{idx}"));
        let rng = rng.substream(&format!("set_req:{}", field.name));
        ctx.begin_attempt();
        let mut value = Value::Null;
        if !ctx.is_set(&entity.name, idx, &field.name) {
            for attempt in 0..MAX_REQUIRED_ATTEMPTS {
                let mut rng = rng.substream(&format!("attempt:{attempt}"));
                ctx.begin_attempt();
                let drawn = generate_field(&required, entity, ctx, &mut rng)?.value;
                row.insert(field.name.clone(), drawn);
                refresh_derived(&required, entity, &mut row, ctx, &rng, &all)?;
                resolve_field(entity, &required, &mut row, ctx, &rng, true)?;
                value = row.get(&field.name).cloned().unwrap_or(Value::Null);
                let is_free =
                    !field.is_unique() || ctx.is_unused(&entity.name, &field.name, &value);
                if !value.is_null() && is_free {
                    break;
                }
            }
        }
        if value.is_null() {
            ctx.note(format!(
                "{}.{}: null although a field that a cross_row rule set requires a value",
                entity.name, field.name
            ));
        }
        ctx.commit_notices();
        if field.is_unique() {
            ctx.check_and_insert_unique(&entity.name, &field.name, &value);
        }
        if write_cell(&entity.name, idx, &field.name, value, ctx) {
            let column = (entity.name.clone(), field.name.clone());
            changed.entry(column).or_default().insert(idx);
        }
    }
    ctx.flush_notices();
    Ok(())
}

/// Store `value` in a generated row. Returns whether that changes it.
pub fn write_cell(
    entity: &str,
    idx: usize,
    field: &str,
    value: Value,
    ctx: &mut GenerationContext<'_>,
) -> bool {
    let row = ctx.generated.get_mut(entity).and_then(|r| r.get_mut(idx));
    let Some(row) = row.filter(|row| row.get(field) != Some(&value)) else {
        return false;
    };
    row.insert(field.to_string(), value);
    ctx.aggregates.forget(field);
    true
}

/// The declared columns that `rule` sets on violation.
fn set_columns<'d>(doc: &'d DdlDocument, rule: &'d Rule) -> impl Iterator<Item = Column<'d>> {
    let action = match &rule.expression {
        RuleExpression::CrossRow { on_violation, .. } => on_violation.as_ref(),
        _ => None,
    };
    action
        .into_iter()
        .flat_map(|action| &action.set_fields)
        .filter_map(|(path, _)| match path.segments.as_slice() {
            [entity, field, ..] => column(doc, entity, field),
            _ => None,
        })
}

fn column<'d>(doc: &'d DdlDocument, entity: &str, field: &str) -> Option<Column<'d>> {
    let entity = doc.entities.get(entity)?;
    let field = entity.fields.get(field)?;
    Some((entity.name.as_str(), field.name.as_str()))
}

/// The cells behind some paths, all read from the same row.
struct Reads<'p> {
    paths: &'p [FieldPath],
    /// Columns of paths that start at another entity, whichever row they read.
    elsewhere: Vec<(String, String)>,
    columns: Vec<(String, String)>,
}

impl<'p> Reads<'p> {
    fn new(doc: &DdlDocument, entity: Option<&Entity>, paths: &'p [FieldPath]) -> Self {
        let (mut elsewhere, mut columns) = (Vec::new(), Vec::new());
        for path in paths {
            let mut read = Vec::new();
            path_reads(doc, entity, path, &mut read);
            let read = read
                .into_iter()
                .map(|(entity, field)| (entity.to_string(), field.to_string()));
            let first = path.segments.first();
            let is_own = entity.is_some_and(|entity| {
                first
                    .is_some_and(|first| *first == entity.name || entity.fields.contains_key(first))
            });
            if is_own {
                columns.extend(read);
            } else {
                elsewhere.extend(read);
            }
        }
        Self {
            paths,
            elsewhere,
            columns,
        }
    }

    /// Whether row `idx` of `entity` reads a cell in `changed`.
    fn touch(
        &self,
        entity: &Entity,
        idx: usize,
        changed: &Cells,
        ctx: &mut GenerationContext<'_>,
    ) -> bool {
        if self.elsewhere.iter().any(|c| changed.contains_key(c)) {
            return true;
        }
        self.columns.iter().any(|c| changed.contains_key(c))
            && self.paths.iter().any(|path| {
                let segments = match path.segments.as_slice() {
                    [first, rest @ ..] if *first == entity.name && !rest.is_empty() => rest,
                    all => all,
                };
                row_touches(&entity.name, idx, segments, changed, ctx)
            })
    }
}

fn row_touches(
    entity: &str,
    idx: usize,
    segments: &[String],
    changed: &Cells,
    ctx: &mut GenerationContext<'_>,
) -> bool {
    let Some((name, rest)) = segments.split_first() else {
        return false;
    };
    let column = (entity.to_string(), name.clone());
    if changed.get(&column).is_some_and(|rows| rows.contains(&idx)) {
        return true;
    }
    if rest.is_empty() {
        return false;
    }
    let value = ctx.entity_rows(entity).get(idx).and_then(|r| r.get(name));
    let Some(value) = value.filter(|value| ctx.work.add_copy(value)).cloned() else {
        return false;
    };
    let join_col = ctx
        .doc
        .entities
        .get(entity)
        .and_then(|entity| ref_target(entity, name)?.1);
    value_touches(&value, join_col.as_deref(), rest, changed, ctx)
}

fn value_touches(
    value: &Value,
    join_col: Option<&str>,
    rest: &[String],
    changed: &Cells,
    ctx: &mut GenerationContext<'_>,
) -> bool {
    match value {
        Value::Ref(target, key) => row_index_by_key(ctx, target, join_col, key)
            .is_some_and(|idx| row_touches(target, idx, rest, changed, ctx)),
        Value::List(items) => items
            .iter()
            .any(|item| value_touches(item, join_col, rest, changed, ctx)),
        Value::Map(pairs) => {
            let Some((name, rest)) = rest.split_first() else {
                return false;
            };
            let part = pairs.iter().find(|(key, _)| key == name);
            part.is_some_and(|(_, part)| value_touches(part, None, rest, changed, ctx))
        }
        _ => false,
    }
}

/// Fail if a `@unique` column holds a value twice after the cells in `rows` changed.
fn check_unique(
    entity: &str,
    field: &str,
    rows: &BTreeSet<usize>,
    ctx: &mut GenerationContext<'_>,
) -> Result<(), DatjitError> {
    let field = ctx
        .doc
        .entities
        .get(entity)
        .and_then(|e| e.fields.get(field));
    let Some(field) = field.filter(|f| f.is_unique()) else {
        return Ok(());
    };
    let shown = |row: &Row| {
        let value = row.get(&field.name).cloned().unwrap_or(Value::Null);
        apply_render_text_value(value, field)
    };
    let mut seen = HashSet::new();
    ctx.work.spend(ctx.entity_rows(entity).len())?;
    for row in ctx.entity_rows(entity) {
        let value = shown(row);
        if !value.is_null() && !seen.insert(value.clone()) {
            return Err(DatjitError::validation_field(
                entity,
                &field.name,
                format!(
                    "a cross_row rule gives several rows the value {}, but the field is @unique",
                    value.to_output_string()
                ),
            ));
        }
    }
    let changed: Vec<Value> = rows
        .iter()
        .map(|&i| shown(&ctx.entity_rows(entity)[i]))
        .collect();
    for value in changed {
        ctx.check_and_insert_unique(entity, &field.name, &value);
    }
    Ok(())
}

/// Report the rows that violate the `@strict` rule `cr` and read a cell in `changed`.
fn check_rule(cr: &CompiledRule<'_>, changed: &Cells, ctx: &mut GenerationContext<'_>) {
    if !matches!(cr.rule.modifier, RuleModifier::Strict) {
        return;
    }
    let paths = match (&cr.rule.expression, &cr.parsed) {
        (RuleExpression::UniqueComposite(paths), _) => paths.clone(),
        (_, Some(Ok(condition))) => collect_field_paths(condition),
        _ => return,
    };
    let doc = ctx.doc;
    for entity in cr
        .target_entities
        .iter()
        .filter_map(|e| doc.entities.get(e))
    {
        let name = entity.name.as_str();
        let reads = Reads::new(doc, Some(entity), &paths);
        let touched: Vec<usize> = (0..ctx.entity_rows(name).len())
            .filter(|&idx| reads.touch(entity, idx, changed, ctx))
            .collect();
        if touched.is_empty() {
            continue;
        }
        let rows = ctx.entity_rows(name);
        let broken = if matches!(cr.rule.expression, RuleExpression::UniqueComposite(_)) {
            let mut seen = HashSet::new();
            rows.iter()
                .filter_map(|row| composite_key(&paths, &ctx.eval_env(Some(name), row)))
                .filter(|key| !seen.insert(key.clone()))
                .count()
        } else {
            let is_broken = |idx: &&usize| violates(cr, name, &rows[**idx], ctx);
            touched.iter().filter(is_broken).count()
        };
        if broken > 0 {
            ctx.warnings.warn(&format!(
                "cross_row: {broken} {name} row(s) no longer satisfy the @strict rule '{}' with \
                 the values that a rule set",
                rule_label(cr.rule)
            ));
        }
    }
}
