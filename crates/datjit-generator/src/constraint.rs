//! Unified rule compilation, row-level `@strict`/`@probability` enforcement,
//! dataset-level `@warn` post-pass via `WarningSink`, and deterministic `CrossRow` rules.

use std::collections::BTreeSet;

use indexmap::{IndexMap, IndexSet};
use rand::Rng;

use datjit_core::error::DatjitError;
use datjit_core::expr::{normalize_expr, parse_expr};
use datjit_core::model::decorator::{Expression, FieldPath};
use datjit_core::model::rule::{Rule, RuleExpression, RuleModifier};
use datjit_core::model::{DdlDocument, Entity};
use datjit_core::rules::compute_rule_scope;
use datjit_core::value::Value;

use crate::context::GenerationContext;
use crate::expr_eval::{evaluate_expr, is_truthy, resolve_field_path, EvalEnv};
use crate::field_gen::in_field;
use crate::passes::conform;
use crate::passes::lookup::{ref_target, row_index_by_key};
use crate::passes::recompute::{write_cell, Cells};
use crate::rng::SeededRng;

pub type Row = IndexMap<String, Value>;

/// A pre-scoped, pre-parsed rule ready for fast row/dataset evaluation.
pub struct CompiledRule<'a> {
    pub rule: &'a Rule,
    /// Where the keys of a `unique(...)` rule are recorded. The same rule may be written twice.
    pub key_set: String,
    pub target_entities: IndexSet<String>,
    /// Pre-parsed AST for scalar expression rules, or parse error to surface on evaluation.
    /// `None` for non-scalar rules (`CrossRow`, `UniqueComposite`).
    pub parsed: Option<Result<Expression, String>>,
}

/// Precompute rule scopes (via [`datjit_core::rules::compute_rule_scope`]) and parse
/// all scalar rule expressions once per generation run.
pub fn compile_rules(doc: &DdlDocument) -> Vec<CompiledRule<'_>> {
    let scopes = compute_rule_scope(doc);
    doc.rules
        .iter()
        .zip(scopes)
        .enumerate()
        .map(|(position, (rule, target_entities))| {
            let parsed = match &rule.expression {
                RuleExpression::CrossRow { .. } | RuleExpression::UniqueComposite(_) => None,
                _ => rule.expr_string().map(|expr| {
                    let normalized = normalize_expr(&expr);
                    parse_expr(&normalized).map_err(|e| e.to_string())
                }),
            };
            CompiledRule {
                rule,
                key_set: format!("unique_rule:{position}"),
                target_entities,
                parsed,
            }
        })
        .collect()
}

/// What a row was rejected for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Culprit {
    /// The rule at this position among the compiled rules.
    Rule(usize),
    /// A field whose final value is not unique.
    Field(String),
    /// A field with `@after`, `@before` or `@within` that they and its bounds leave no date.
    Window(String),
}

/// Why a generated row cannot be emitted.
#[derive(Debug)]
pub struct RowRejection {
    pub error: DatjitError,
    pub culprit: Culprit,
    /// Whether another draw of the row may be accepted.
    pub retry: bool,
    /// How bad it is to emit the row, see [`severity`]. `None` if that is out of the question.
    pub soft: Option<u16>,
}

/// How bad a row is that violates so many `@probability` rules. Any of them counts more than a
/// window that leaves no date.
pub fn severity(violated: usize, has_empty_window: bool) -> u16 {
    let severity = violated
        .saturating_mul(2)
        .saturating_add(usize::from(has_empty_window));
    u16::try_from(severity).unwrap_or(u16::MAX)
}

/// Whether the scalar or `unique(...)` rule `cr` holds on `row`, which is not emitted yet.
pub fn holds(
    cr: &CompiledRule<'_>,
    entity_name: &str,
    row: &Row,
    ctx: &GenerationContext<'_>,
) -> bool {
    let env = ctx.eval_env(Some(entity_name), row);
    match (&cr.rule.expression, &cr.parsed) {
        (RuleExpression::UniqueComposite(paths), _) => composite_key(paths, &env)
            .is_none_or(|key| ctx.is_unused(entity_name, &cr.key_set, &key)),
        (_, Some(Ok(condition))) => evaluate_expr(condition, &env).is_ok_and(|v| is_truthy(&v)),
        _ => false,
    }
}

/// Whether the scalar rule `cr` can be evaluated on `row` and does not hold.
pub fn violates(
    cr: &CompiledRule<'_>,
    entity_name: &str,
    row: &Row,
    ctx: &GenerationContext<'_>,
) -> bool {
    let env = ctx.eval_env(Some(entity_name), row);
    let Some(Ok(condition)) = &cr.parsed else {
        return false;
    };
    evaluate_expr(condition, &env).is_ok_and(|v| !is_truthy(&v))
}

/// The values of a `unique(...)` rule on one row, or `None` if one of them is null: as in SQL,
/// such a key never collides.
pub fn composite_key(paths: &[FieldPath], env: &EvalEnv<'_>) -> Option<Value> {
    let key: Vec<Value> = paths
        .iter()
        .map(|path| resolve_field_path(path, env).unwrap_ref().clone())
        .collect();
    (!key.iter().any(Value::is_null)).then_some(Value::Tuple(key))
}

pub fn rule_label(rule: &Rule) -> String {
    rule.expr_string()
        .unwrap_or_else(|| format!("{:?}", rule.expression))
}

fn violation(entity_name: &str, message: String) -> DatjitError {
    DatjitError::ConstraintViolationAnnotated {
        entity: entity_name.to_string(),
        message,
        fields: vec![],
    }
}

/// Enforce all row-level (`@strict` and `@probability`) rules scoped to `entity_name`.
///
/// A violated `@strict` rule always rejects the row. For a row that satisfies all of them, the
/// positions of the violated `@probability` rules are returned while `soft_retries_left`;
/// afterwards the row passes and the violations become counted notices.
///
/// `@warn` rules are intentionally skipped here and run once in [`enforce_warn_rules`]
/// after entity generation finishes (no retry spam).
pub fn enforce_row_rules(
    compiled: &[CompiledRule<'_>],
    entity_name: &str,
    row: &Row,
    ctx: &mut GenerationContext<'_>,
    rng: &mut impl Rng,
    soft_retries_left: bool,
) -> Result<Vec<usize>, RowRejection> {
    let mut notices = Vec::new();
    let mut soft = Vec::new();
    let env = ctx.eval_env(Some(entity_name), row);

    for (idx, cr) in compiled.iter().enumerate() {
        if matches!(cr.rule.modifier, RuleModifier::Warn) {
            continue;
        }
        if !cr.target_entities.contains(entity_name) {
            continue;
        }
        let Some(parsed) = &cr.parsed else {
            continue;
        };

        if let RuleModifier::Probability(p) = cr.rule.modifier {
            if p <= 0.0 || !rng.gen_bool(p.clamp(0.0, 1.0)) {
                continue;
            }
        }

        let ast = parsed.as_ref().map_err(|parse_err| RowRejection {
            error: violation(
                entity_name,
                format!("malformed rule expression: {parse_err}"),
            ),
            culprit: Culprit::Rule(idx),
            retry: false,
            soft: None,
        })?;

        let message = match evaluate_expr(ast, &env) {
            Ok(val) if is_truthy(&val) => continue,
            Ok(_) => cr
                .rule
                .message
                .clone()
                .unwrap_or_else(|| format!("rule '{}' violated", rule_label(cr.rule))),
            Err(e) => format!("rule evaluation failed: {e}"),
        };
        if !matches!(cr.rule.modifier, RuleModifier::Probability(_)) {
            return Err(rejection(entity_name, idx, message));
        }
        if soft_retries_left {
            soft.push(idx);
        } else {
            notices.push(format!("entity '{entity_name}': {message}"));
        }
    }

    for notice in notices {
        ctx.note(notice);
    }
    Ok(soft)
}

fn rejection(entity_name: &str, rule: usize, message: String) -> RowRejection {
    RowRejection {
        error: violation(entity_name, message),
        culprit: Culprit::Rule(rule),
        retry: true,
        soft: None,
    }
}

/// Check and record the key of every `unique(Entity.a, Entity.b)` rule on `entity_name`.
///
/// Keys live in the same per-attempt undo log as `@unique` values. As in SQL, a key with a null
/// component never collides. A repeated key rejects the row under `@strict`. Under
/// `@probability(p)` the rule is returned for a share `p` of the rows while
/// `soft_retries_left`; otherwise it becomes a counted notice.
pub fn enforce_unique_rules(
    compiled: &[CompiledRule<'_>],
    entity_name: &str,
    row: &Row,
    ctx: &mut GenerationContext<'_>,
    row_rng: &SeededRng,
    soft_retries_left: bool,
) -> Result<Vec<usize>, RowRejection> {
    let mut soft = Vec::new();
    for (idx, cr) in compiled.iter().enumerate() {
        let RuleExpression::UniqueComposite(paths) = &cr.rule.expression else {
            continue;
        };
        if !cr.target_entities.contains(entity_name) {
            continue;
        }
        if let RuleModifier::Probability(p) = cr.rule.modifier {
            let mut rng = row_rng.substream(&format!("unique_rule:{idx}"));
            if p <= 0.0 || !rng.gen_bool(p.clamp(0.0, 1.0)) {
                continue;
            }
        }

        let Some(key) = composite_key(paths, &ctx.eval_env(Some(entity_name), row)) else {
            continue;
        };
        if ctx.check_and_insert_unique(entity_name, &cr.key_set, &key) {
            continue;
        }

        let message = cr
            .rule
            .message
            .clone()
            .unwrap_or_else(|| format!("rule '{}' violated", rule_label(cr.rule)));
        match cr.rule.modifier {
            RuleModifier::Strict => return Err(rejection(entity_name, idx, message)),
            RuleModifier::Probability(_) if soft_retries_left => soft.push(idx),
            _ => ctx.note(format!("entity '{entity_name}': {message}")),
        }
    }
    Ok(soft)
}

/// Enforce the row rules in `compiled` on the finished rows of `entity_name`, for rules that
/// read a reverse collection. No row can be drawn again at that point, so a violated `@strict`
/// rule is an error and a violated `@probability` rule becomes a counted notice.
pub fn enforce_late_rules(
    compiled: &[CompiledRule<'_>],
    entity_name: &str,
    ctx: &mut GenerationContext<'_>,
    ent_rng: &SeededRng,
) -> Result<(), DatjitError> {
    if !compiled
        .iter()
        .any(|cr| cr.target_entities.contains(entity_name))
    {
        return Ok(());
    }
    for idx in 0..ctx.entity_rows(entity_name).len() {
        let row = &ctx.entity_rows(entity_name)[idx];
        row.values().all(|value| ctx.work.add_copy(value));
        ctx.work.check()?;
        let row = row.clone();
        let row_rng = ent_rng.substream(&format!("row:{idx}"));
        let mut rng = row_rng.substream("late_rules");
        ctx.begin_attempt();
        for cr in compiled {
            let rule = std::slice::from_ref(cr);
            enforce_row_rules(rule, entity_name, &row, ctx, &mut rng, false)
                .and_then(|_| enforce_unique_rules(rule, entity_name, &row, ctx, &row_rng, false))
                .map_err(|rejection| {
                    let label = rule_label(cr.rule);
                    let detail = match rejection.error {
                        DatjitError::ConstraintViolationAnnotated { message, .. }
                            if !message.contains(&label) =>
                        {
                            format!(" ({message})")
                        }
                        _ => String::new(),
                    };
                    violation(
                        entity_name,
                        format!(
                            "@strict rule '{label}' does not hold on row {}{detail}; it reads a \
                             reverse collection, which is complete only when all rows exist, so \
                             no row can be drawn again: give the collection a matching @count \
                             and enough rows, or derive the compared field from it",
                            idx + 1
                        ),
                    )
                })?;
        }
        ctx.commit_notices();
    }
    ctx.flush_notices();
    Ok(())
}

/// Run `@warn` rules once in a dataset post-pass per entity, emitting at most one
/// warning per violated rule to `ctx.warnings` (zero retry spam).
pub fn enforce_warn_rules(
    compiled: &[CompiledRule<'_>],
    entity_name: &str,
    rows: &[Row],
    ctx: &GenerationContext<'_>,
) {
    for cr in compiled {
        if !matches!(cr.rule.modifier, RuleModifier::Warn) {
            continue;
        }
        if !cr.target_entities.contains(entity_name) {
            continue;
        }
        let Some(Ok(ast)) = &cr.parsed else {
            continue;
        };

        for row in rows {
            let env = ctx.eval_env(Some(entity_name), row);
            if let Ok(val) = evaluate_expr(ast, &env) {
                if !is_truthy(&val) {
                    let msg = cr.rule.message.clone().unwrap_or_else(|| {
                        let expr_desc = cr.rule.expr_string().unwrap_or_else(|| "rule".to_string());
                        format!("entity '{entity_name}': rule '{expr_desc}' violated")
                    });
                    ctx.warnings.warn(&msg);
                    break;
                }
            }
        }
    }
}

/// Apply the `on_violation` action of every cross-row rule on `entity_name` to the groups that
/// violate its `check`.
///
/// Rows are grouped by the value of `group_by` (one single group without it; rows whose key is
/// null belong to no group), and `check` sees each field as the list of its values in the
/// group. With `probability: p`, a violating group is acted upon with probability `p`; without
/// it, always.
///
/// `set: {Entity.field: expr}` writes to the rows of the group when `Entity` is the checked
/// entity, and otherwise to the row the group refers to. Each rule with violations also emits
/// one warning. Groups are visited in order of appearance, so the draws are reproducible.
///
/// `after_set` gets the cells that each rule has set.
pub fn enforce_cross_row_rules(
    compiled: &[CompiledRule<'_>],
    entity_name: &str,
    ctx: &mut GenerationContext<'_>,
    rng: &mut impl Rng,
    mut after_set: impl FnMut(Cells, &mut GenerationContext<'_>) -> Result<(), DatjitError>,
) -> Result<(), DatjitError> {
    let Some(source) = ctx.doc.entities.get(entity_name) else {
        return Ok(());
    };
    for rule in compiled.iter().map(|cr| cr.rule) {
        let RuleExpression::CrossRow {
            entity,
            group_by,
            check,
            on_violation,
            probability,
        } = &rule.expression
        else {
            continue;
        };
        if entity != entity_name || probability.is_some_and(|p| p <= 0.0) {
            continue;
        }

        ctx.work.spend(ctx.entity_rows(entity_name).len())?;
        let mut groups: IndexMap<String, Vec<usize>> = IndexMap::new();
        for (idx, row) in ctx.entity_rows(entity_name).iter().enumerate() {
            let key = match group_by {
                Some(field) => match row.get(field) {
                    Some(v) if !v.unwrap_ref().is_null() => v.to_output_string(),
                    _ => continue,
                },
                None => String::new(),
            };
            groups.entry(key).or_default().push(idx);
        }

        let mut violations = 0usize;
        let mut cells = Cells::new();
        for indices in groups.values() {
            let satisfied = group_satisfies(check, entity_name, indices, ctx);
            ctx.work.check()?;
            let holds = match satisfied {
                Ok(holds) => holds,
                Err(e) => {
                    ctx.warnings.warn(&format!(
                        "cross_row rule on {entity_name}: check cannot be evaluated: {e}"
                    ));
                    break;
                }
            };
            // Drawn for every group of several rows, violating or not, so that the outcome for
            // one group does not depend on the values in another.
            let selected = match probability {
                Some(p) if indices.len() > 1 || !holds => rng.gen_bool(p.clamp(0.0, 1.0)),
                _ => true,
            };
            if holds || !selected {
                continue;
            }
            violations += 1;
            for (path, expr) in on_violation.iter().flat_map(|v| &v.set_fields) {
                let [target_entity, target_field, ..] = path.segments.as_slice() else {
                    continue;
                };
                for idx in violation_targets(source, group_by, indices, target_entity, ctx) {
                    set_field(target_entity, idx, target_field, expr, &mut cells, ctx)?;
                }
            }
        }

        if violations > 0 {
            let message = on_violation
                .as_ref()
                .and_then(|v| v.error.clone())
                .or_else(|| rule.message.clone())
                .unwrap_or_else(|| "check violated".to_string());
            ctx.warnings.warn(&format!(
                "cross_row rule on {entity_name}: {message} ({violations} group(s))"
            ));
        }
        after_set(cells, ctx)?;
    }
    Ok(())
}

/// Evaluate `check` with every field bound to the list of its values in the group.
fn group_satisfies(
    check: &Expression,
    entity_name: &str,
    indices: &[usize],
    ctx: &GenerationContext<'_>,
) -> Result<bool, DatjitError> {
    let rows = ctx.entity_rows(entity_name);
    ctx.work
        .spend(indices.len().saturating_mul(rows[indices[0]].len()))?;
    let mut columns = Row::new();
    for name in rows[indices[0]].keys() {
        let values = indices
            .iter()
            .map(|&i| rows[i].get(name).cloned().unwrap_or(Value::Null))
            .collect();
        columns.insert(name.clone(), Value::List(values));
    }
    let env = ctx.eval_env(Some(entity_name), &columns);
    Ok(is_truthy(&evaluate_expr(check, &env)?))
}

/// Indices of the `target_entity` rows that a violating group of `source` rows refers to:
/// the group itself, the parent named by `group_by`, or else the parents its rows reach
/// through another reference.
fn violation_targets(
    source: &Entity,
    group_by: &Option<String>,
    indices: &[usize],
    target_entity: &str,
    ctx: &mut GenerationContext<'_>,
) -> BTreeSet<usize> {
    if target_entity == source.name {
        return indices.iter().copied().collect();
    }
    let ref_field = group_by
        .iter()
        .chain(source.fields.keys())
        .find_map(|name| {
            let (target, join_col) = ref_target(source, name)?;
            (target == target_entity).then(|| (name.clone(), join_col))
        });
    let Some((ref_field, join_col)) = ref_field else {
        return BTreeSet::new();
    };
    let mut targets = BTreeSet::new();
    for &idx in indices {
        let key = ctx.entity_rows(&source.name)[idx].get(&ref_field).cloned();
        if let Some(found) =
            key.and_then(|k| row_index_by_key(ctx, target_entity, join_col.as_deref(), &k))
        {
            targets.insert(found);
        }
    }
    targets
}

/// Set one cell to the value of `expr` on its row, converted to the declared type, and add it to
/// `cells`.
fn set_field(
    entity_name: &str,
    idx: usize,
    name: &str,
    expr: &Expression,
    cells: &mut Cells,
    ctx: &mut GenerationContext<'_>,
) -> Result<(), DatjitError> {
    let (Some(entity), Some(row)) = (
        ctx.doc.entities.get(entity_name),
        ctx.entity_rows(entity_name).get(idx),
    ) else {
        return Ok(());
    };
    let value = evaluate_expr(expr, &ctx.eval_env(Some(entity_name), row));
    // Columns that `_meta` adds have no declaration.
    let value = match entity.fields.get(name) {
        Some(field) => {
            let value = value.map_err(|e| in_field(entity, field, e))?;
            conform(value, entity, field, ctx)?
        }
        None => value?,
    };
    ctx.set_cells
        .insert((entity_name.to_string(), idx, name.to_string()));
    if write_cell(entity_name, idx, name, value, ctx) {
        let column = (entity_name.to_string(), name.to_string());
        cells.entry(column).or_default().insert(idx);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use datjit_core::model::decorator::FieldPath;
    use datjit_core::model::rule::{CompOp, RuleOperand};
    use datjit_core::model::Field;
    use datjit_core::ports::{FixedClock, NoopWarningSink, WarningSink};
    use datjit_core::types::{PrimitiveType, TypeExpr};
    use std::sync::Arc;

    fn make_row(pairs: Vec<(&str, Value)>) -> Row {
        pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
    }

    fn holds(rule: &Rule, entity_name: &str, row: Row) -> bool {
        let mut doc = DdlDocument::new("rule");
        let mut entity = Entity::new(entity_name);
        for name in row.keys() {
            entity.fields.insert(
                name.clone(),
                Field::new(name, TypeExpr::Primitive(PrimitiveType::Any)),
            );
        }
        doc.entities.insert(entity_name.into(), entity);
        doc.rules.push(rule.clone());
        let mut ctx = make_ctx(&doc, Arc::new(NoopWarningSink));
        enforce_row_rules(
            &compile_rules(&doc),
            entity_name,
            &row,
            &mut ctx,
            &mut SeededRng::new(1),
            true,
        )
        .is_ok()
    }

    fn make_ctx(doc: &DdlDocument, sink: Arc<dyn WarningSink>) -> GenerationContext<'_> {
        GenerationContext::new(
            doc,
            "en-US".into(),
            None,
            None,
            Arc::new(FixedClock::default()),
            sink,
        )
    }

    #[test]
    fn test_comparison_and_conditional_rules() {
        let rule = Rule {
            expression: RuleExpression::Comparison {
                left: FieldPath::parse("Task.status"),
                op: CompOp::Eq,
                right: RuleOperand::String("done".into()),
            },
            modifier: RuleModifier::Strict,
            message: None,
            raw_expr: None,
        };
        assert!(holds(
            &rule,
            "Task",
            make_row(vec![("status", Value::String("done".into()))])
        ));
        assert!(!holds(
            &rule,
            "Task",
            make_row(vec![("status", Value::String("pending".into()))])
        ));

        let cond_rule = Rule {
            expression: RuleExpression::Expr(
                r#"if Task.status == "shipped" then Task.shipped_at != null"#.into(),
            ),
            modifier: RuleModifier::Strict,
            message: None,
            raw_expr: Some(r#"if Task.status == "shipped" then Task.shipped_at != null"#.into()),
        };
        assert!(holds(
            &cond_rule,
            "Task",
            make_row(vec![
                ("status", Value::String("shipped".into())),
                ("shipped_at", Value::DateTime("2026-01-15T10:30:00".into())),
            ])
        ));
        assert!(!holds(
            &cond_rule,
            "Task",
            make_row(vec![
                ("status", Value::String("shipped".into())),
                ("shipped_at", Value::Null),
            ])
        ));
        assert!(holds(
            &cond_rule,
            "Task",
            make_row(vec![
                ("status", Value::String("pending".into())),
                ("shipped_at", Value::Null),
            ])
        ));
    }

    #[test]
    fn test_bare_and_rhs_entity_rules_and_in_list() {
        let bare = Rule {
            expression: RuleExpression::Expr("score >= 0".into()),
            modifier: RuleModifier::Strict,
            message: None,
            raw_expr: Some("score >= 0".into()),
        };
        assert!(holds(
            &bare,
            "Exam",
            make_row(vec![("score", Value::Int(10))])
        ));
        assert!(!holds(
            &bare,
            "Exam",
            make_row(vec![("score", Value::Int(-1))])
        ));

        let rhs_ref = Rule {
            expression: RuleExpression::Expr("18 <= User.age".into()),
            modifier: RuleModifier::Strict,
            message: None,
            raw_expr: Some("18 <= User.age".into()),
        };
        assert!(holds(
            &rhs_ref,
            "User",
            make_row(vec![("age", Value::Int(21))])
        ));
        assert!(!holds(
            &rhs_ref,
            "User",
            make_row(vec![("age", Value::Int(16))])
        ));

        let in_rule = Rule {
            expression: RuleExpression::Expr(r#"status in ["open", "closed"]"#.into()),
            modifier: RuleModifier::Strict,
            message: None,
            raw_expr: Some(r#"status in ["open", "closed"]"#.into()),
        };
        assert!(holds(
            &in_rule,
            "Ticket",
            make_row(vec![("status", Value::String("open".into()))])
        ));
        assert!(!holds(
            &in_rule,
            "Ticket",
            make_row(vec![("status", Value::String("deleted".into()))])
        ));
    }

    #[test]
    fn test_enforce_strict_probability_warn_and_malformed_rules() {
        use datjit_core::ports::CollectingWarningSink;

        let mut doc = DdlDocument::new("test");
        let mut task = Entity::new("Task");
        task.fields.insert(
            "priority".into(),
            Field::new("priority", TypeExpr::Primitive(PrimitiveType::Int(None))),
        );
        doc.entities.insert("Task".into(), task);

        let sink = Arc::new(CollectingWarningSink::new());
        let bad_row = make_row(vec![("priority", Value::Int(-5))]);
        let mut rng = SeededRng::new(1);

        // 1. Strict violation returns error
        doc.rules = vec![Rule {
            expression: RuleExpression::Expr("Task.priority > 0".into()),
            modifier: RuleModifier::Strict,
            message: Some("priority must be positive".into()),
            raw_expr: Some("Task.priority > 0".into()),
        }];
        let mut ctx = make_ctx(&doc, sink.clone());
        let compiled = compile_rules(&doc);
        let err =
            enforce_row_rules(&compiled, "Task", &bad_row, &mut ctx, &mut rng, true).unwrap_err();
        assert!(err.error.to_string().contains("priority must be positive"));

        // 2. Probability(0.0) never triggers; Probability(1.0) always triggers
        doc.rules = vec![Rule {
            expression: RuleExpression::Expr("Task.priority > 0".into()),
            modifier: RuleModifier::Probability(0.0),
            message: None,
            raw_expr: Some("Task.priority > 0".into()),
        }];
        let mut ctx0 = make_ctx(&doc, sink.clone());
        let c0 = compile_rules(&doc);
        assert!(
            enforce_row_rules(&c0, "Task", &bad_row, &mut ctx0, &mut rng, true)
                .is_ok_and(|soft| soft.is_empty())
        );

        doc.rules = vec![Rule {
            expression: RuleExpression::Expr("Task.priority > 0".into()),
            modifier: RuleModifier::Probability(1.0),
            message: None,
            raw_expr: Some("Task.priority > 0".into()),
        }];
        let mut ctx1 = make_ctx(&doc, sink.clone());
        let c1 = compile_rules(&doc);
        assert!(
            enforce_row_rules(&c1, "Task", &bad_row, &mut ctx1, &mut rng, true)
                .is_ok_and(|soft| soft == [0])
        );

        // 3. Warn rule is skipped by row enforcement and emitted once by post-pass
        doc.rules = vec![Rule {
            expression: RuleExpression::Expr("Task.priority > 0".into()),
            modifier: RuleModifier::Warn,
            message: Some("low priority warning".into()),
            raw_expr: Some("Task.priority > 0".into()),
        }];
        let mut ctx_w = make_ctx(&doc, sink.clone());
        let cw = compile_rules(&doc);
        assert!(
            enforce_row_rules(&cw, "Task", &bad_row, &mut ctx_w, &mut rng, true)
                .is_ok_and(|soft| soft.is_empty())
        );
        enforce_warn_rules(&cw, "Task", &[bad_row.clone(), bad_row.clone()], &ctx_w);
        assert_eq!(sink.warnings(), vec!["low priority warning"]);

        // 4. Malformed rule surfaces a loud ConstraintViolationAnnotated error
        doc.rules = vec![Rule {
            expression: RuleExpression::Expr("Task.priority >=".into()),
            modifier: RuleModifier::Strict,
            message: None,
            raw_expr: Some("Task.priority >=".into()),
        }];
        let mut ctx_bad = make_ctx(&doc, sink.clone());
        let cbad = compile_rules(&doc);
        let parse_err =
            enforce_row_rules(&cbad, "Task", &bad_row, &mut ctx_bad, &mut rng, true).unwrap_err();
        assert!(!parse_err.retry);
        assert!(parse_err
            .error
            .to_string()
            .contains("malformed rule expression"));
    }

    #[test]
    fn test_cross_row_flags_the_group_and_its_own_parent() {
        use datjit_core::model::decorator::LiteralValue;
        use datjit_core::model::rule::ViolationAction;
        use datjit_core::types::ReferenceType;

        let flag = Expression::Literal(LiteralValue::Int(1));
        let mut doc = DdlDocument::new("cross");
        doc.entities.insert("Claim".into(), Entity::new("Claim"));
        let mut line = Entity::new("Line");
        line.fields.insert(
            "claim".into(),
            Field::new(
                "claim",
                TypeExpr::Reference(ReferenceType::BelongsTo {
                    target: "Claim".into(),
                    target_field: None,
                    optional: true,
                }),
            ),
        );
        doc.entities.insert("Line".into(), line);
        doc.rules.push(Rule {
            expression: RuleExpression::CrossRow {
                entity: "Line".into(),
                group_by: Some("claim".into()),
                check: parse_expr("all_equal(currency)").unwrap(),
                on_violation: Some(ViolationAction {
                    set_fields: vec![
                        (FieldPath::parse("Claim.mismatch"), flag.clone()),
                        (FieldPath::parse("Line.flagged"), flag),
                    ],
                    error: None,
                }),
                probability: None,
            },
            modifier: RuleModifier::Strict,
            message: None,
            raw_expr: None,
        });

        let line_row = |claim: Value, currency: &str| {
            make_row(vec![
                ("claim", claim),
                ("currency", Value::String(currency.into())),
                ("flagged", Value::Int(0)),
            ])
        };
        let claim_ref = |id| Value::Ref("Claim".into(), Box::new(Value::Int(id)));
        let mut ctx = make_ctx(&doc, Arc::new(NoopWarningSink));
        ctx.generated.insert(
            "Claim".into(),
            (1..=3)
                .map(|id| make_row(vec![("id", Value::Int(id)), ("mismatch", Value::Int(0))]))
                .collect(),
        );
        ctx.mark_completed("Claim");
        ctx.generated.insert(
            "Line".into(),
            vec![
                line_row(claim_ref(1), "EUR"),
                line_row(claim_ref(2), "EUR"),
                line_row(claim_ref(2), "USD"),
                line_row(claim_ref(1), "EUR"),
                line_row(Value::Null, "EUR"),
                line_row(Value::Null, "USD"),
                line_row(claim_ref(3), "USD"),
            ],
        );

        enforce_cross_row_rules(
            &compile_rules(&doc),
            "Line",
            &mut ctx,
            &mut SeededRng::new(42),
            |_, _| Ok(()),
        )
        .unwrap();

        let column = |entity: &str, field: &str| -> Vec<i64> {
            ctx.entity_rows(entity)
                .iter()
                .filter_map(|r| r[field].as_i64())
                .collect()
        };
        assert_eq!(column("Claim", "mismatch"), vec![0, 1, 0]);
        assert_eq!(column("Line", "flagged"), vec![0, 1, 1, 0, 0, 0, 0]);
    }
}
