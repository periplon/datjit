//! Unified rule compilation, row-level `@strict`/`@probability` enforcement,
//! dataset-level `@warn` post-pass via [`WarningSink`], and deterministic `CrossRow` rules.

use indexmap::{IndexMap, IndexSet};
use rand::Rng;

use datjit_core::error::DatjitError;
use datjit_core::expr::{normalize_expr, parse_expr};
use datjit_core::model::decorator::Expression;
use datjit_core::model::rule::{Rule, RuleExpression, RuleModifier};
use datjit_core::model::DdlDocument;
use datjit_core::ports::generator::GeneratedDataSet;
use datjit_core::ports::{Clock, FixedClock};
use datjit_core::rules::compute_rule_scope;
use datjit_core::value::Value;

use crate::context::GenerationContext;
use crate::expr_eval::{eval_rule_str, evaluate_expr, is_truthy, EvalEnv};

pub type Row = IndexMap<String, Value>;

/// A pre-scoped, pre-parsed rule ready for fast row/dataset evaluation.
pub struct CompiledRule<'a> {
    pub rule: &'a Rule,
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
        .map(|(rule, target_entities)| {
            let parsed = match &rule.expression {
                RuleExpression::CrossRow { .. } | RuleExpression::UniqueComposite(_) => None,
                _ => rule.expr_string().map(|expr| {
                    let normalized = normalize_expr(&expr);
                    parse_expr(&normalized).map_err(|e| e.to_string())
                }),
            };
            CompiledRule {
                rule,
                target_entities,
                parsed,
            }
        })
        .collect()
}

/// Enforce all row-level (`@strict` and `@probability`) rules scoped to `entity_name`.
///
/// `@warn` rules are intentionally skipped here and run once in [`enforce_warn_rules`]
/// after entity generation finishes (no retry spam).
pub fn enforce_row_rules(
    compiled: &[CompiledRule<'_>],
    entity_name: &str,
    row: &Row,
    ctx: &GenerationContext<'_>,
    rng: &mut impl Rng,
) -> Result<(), DatjitError> {
    let env = ctx.eval_env(Some(entity_name), row);

    for cr in compiled {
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

        let ast = match parsed {
            Ok(ast) => ast,
            Err(parse_err) => {
                return Err(DatjitError::ConstraintViolationAnnotated {
                    entity: entity_name.to_string(),
                    message: format!("malformed rule expression: {parse_err}"),
                    fields: vec![],
                });
            }
        };

        let val =
            evaluate_expr(ast, &env).map_err(|e| DatjitError::ConstraintViolationAnnotated {
                entity: entity_name.to_string(),
                message: format!("rule evaluation failed: {e}"),
                fields: vec![],
            })?;

        if !is_truthy(&val) {
            let msg = cr.rule.message.clone().unwrap_or_else(|| {
                let expr_desc = cr
                    .rule
                    .expr_string()
                    .unwrap_or_else(|| format!("{:?}", cr.rule.expression));
                format!("rule '{expr_desc}' violated")
            });
            return Err(DatjitError::ConstraintViolationAnnotated {
                entity: entity_name.to_string(),
                message: msg,
                fields: vec![],
            });
        }
    }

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

/// Enforce cross-row rules after all rows for an entity are generated.
///
/// Groups rows deterministically using `IndexMap` (preserving first-seen group order)
/// so probabilistic violation injection is 100% reproducible for a given seed.
/// Applies `on_violation.set_fields` to `ctx.generated`, `rows` (for the current entity),
/// and `dataset.entities` (for already-finalized entities) so mutations are preserved
/// in the returned [`GeneratedDataSet`].
pub fn enforce_cross_row_rules(
    rules: &[Rule],
    entity_name: &str,
    rows: &mut [Row],
    dataset: &mut GeneratedDataSet,
    ctx: &mut GenerationContext<'_>,
    rng: &mut impl Rng,
) {
    for rule in rules {
        let RuleExpression::CrossRow {
            entity,
            group_by,
            check: _check,
            on_violation,
            probability,
        } = &rule.expression
        else {
            continue;
        };

        if entity != entity_name {
            continue;
        }

        let violation_rate = probability.unwrap_or(0.0);
        if violation_rate <= 0.0 {
            continue;
        }

        // Group rows deterministically by `group_by` field (preserving row appearance order).
        let mut groups: IndexMap<String, Vec<usize>> = IndexMap::new();
        for (idx, row) in rows.iter().enumerate() {
            let group_key = if let Some(gb_field) = group_by {
                row.get(gb_field)
                    .map(Value::to_output_string)
                    .unwrap_or_else(|| idx.to_string())
            } else {
                "all".to_string()
            };
            groups.entry(group_key).or_default().push(idx);
        }

        for indices in groups.values() {
            if indices.len() < 2 {
                continue;
            }
            if !rng.gen_bool(violation_rate.clamp(0.0, 1.0)) {
                continue;
            }
            if let Some(on_v) = on_violation {
                for (field_path, expr) in &on_v.set_fields {
                    if field_path.segments.len() >= 2 {
                        let target_entity = &field_path.segments[0];
                        let target_field = &field_path.segments[1];
                        let empty_row = IndexMap::new();
                        let val = {
                            let env = ctx.eval_env(Some(target_entity.as_str()), &empty_row);
                            evaluate_expr(expr, &env).unwrap_or(Value::Int(1))
                        };
                        if let Some(target_rows) = ctx.generated.get_mut(target_entity.as_str()) {
                            if let Some(last) = target_rows.last_mut() {
                                last.insert(target_field.clone(), val.clone());
                            }
                        }
                        if target_entity == entity_name {
                            if let Some(last) = rows.last_mut() {
                                last.insert(target_field.clone(), val.clone());
                            }
                        } else if let Some(ed) = dataset.entities.get_mut(target_entity.as_str()) {
                            if let Some(last) = ed.rows.last_mut() {
                                last.insert(target_field.clone(), val);
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Evaluate a single rule against a row using the unified expression evaluator.
pub fn evaluate_rule(
    rule: &Rule,
    entity_name: &str,
    row: &Row,
    all_data: &IndexMap<String, Vec<Row>>,
) -> bool {
    if matches!(
        rule.expression,
        RuleExpression::CrossRow { .. } | RuleExpression::UniqueComposite(_)
    ) {
        return true;
    }
    let Some(expr_str) = rule.expr_string() else {
        return true;
    };
    let empty_pk = IndexMap::new();
    let env = EvalEnv {
        entity_name: Some(entity_name),
        row,
        all_data,
        pk_map: &empty_pk,
        doc: None,
        now: FixedClock::default().now(),
    };
    eval_rule_str(&expr_str, &env)
        .map(|v| is_truthy(&v))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use datjit_core::model::decorator::FieldPath;
    use datjit_core::model::rule::{CompOp, RuleOperand};

    fn make_row(pairs: Vec<(&str, Value)>) -> Row {
        pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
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
        let all = IndexMap::new();
        assert!(evaluate_rule(
            &rule,
            "Task",
            &make_row(vec![("status", Value::String("done".into()))]),
            &all
        ));
        assert!(!evaluate_rule(
            &rule,
            "Task",
            &make_row(vec![("status", Value::String("pending".into()))]),
            &all
        ));

        let cond_rule = Rule {
            expression: RuleExpression::Expr(
                r#"if Task.status == "shipped" then Task.shipped_at != null"#.into(),
            ),
            modifier: RuleModifier::Strict,
            message: None,
            raw_expr: Some(r#"if Task.status == "shipped" then Task.shipped_at != null"#.into()),
        };
        assert!(evaluate_rule(
            &cond_rule,
            "Task",
            &make_row(vec![
                ("status", Value::String("shipped".into())),
                ("shipped_at", Value::DateTime("2026-01-15T10:30:00".into())),
            ]),
            &all
        ));
        assert!(!evaluate_rule(
            &cond_rule,
            "Task",
            &make_row(vec![
                ("status", Value::String("shipped".into())),
                ("shipped_at", Value::Null),
            ]),
            &all
        ));
        assert!(evaluate_rule(
            &cond_rule,
            "Task",
            &make_row(vec![
                ("status", Value::String("pending".into())),
                ("shipped_at", Value::Null),
            ]),
            &all
        ));
    }

    #[test]
    fn test_bare_and_rhs_entity_rules_and_in_list() {
        let all = IndexMap::new();
        let bare = Rule {
            expression: RuleExpression::Expr("score >= 0".into()),
            modifier: RuleModifier::Strict,
            message: None,
            raw_expr: Some("score >= 0".into()),
        };
        assert!(evaluate_rule(
            &bare,
            "Exam",
            &make_row(vec![("score", Value::Int(10))]),
            &all
        ));
        assert!(!evaluate_rule(
            &bare,
            "Exam",
            &make_row(vec![("score", Value::Int(-1))]),
            &all
        ));

        let rhs_ref = Rule {
            expression: RuleExpression::Expr("18 <= User.age".into()),
            modifier: RuleModifier::Strict,
            message: None,
            raw_expr: Some("18 <= User.age".into()),
        };
        assert!(evaluate_rule(
            &rhs_ref,
            "User",
            &make_row(vec![("age", Value::Int(21))]),
            &all
        ));
        assert!(!evaluate_rule(
            &rhs_ref,
            "User",
            &make_row(vec![("age", Value::Int(16))]),
            &all
        ));

        let in_rule = Rule {
            expression: RuleExpression::Expr(r#"status in ["open", "closed"]"#.into()),
            modifier: RuleModifier::Strict,
            message: None,
            raw_expr: Some(r#"status in ["open", "closed"]"#.into()),
        };
        assert!(evaluate_rule(
            &in_rule,
            "Ticket",
            &make_row(vec![("status", Value::String("open".into()))]),
            &all
        ));
        assert!(!evaluate_rule(
            &in_rule,
            "Ticket",
            &make_row(vec![("status", Value::String("deleted".into()))]),
            &all
        ));
    }

    #[test]
    fn test_enforce_strict_probability_warn_and_malformed_rules() {
        use crate::rng::SeededRng;
        use datjit_core::model::{Entity, Field};
        use datjit_core::ports::CollectingWarningSink;
        use datjit_core::types::{PrimitiveType, TypeExpr};
        use std::sync::Arc;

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
        let ctx = GenerationContext::new(
            &doc,
            "en-US".into(),
            None,
            None,
            Arc::new(FixedClock::default()),
            sink.clone(),
        );
        let compiled = compile_rules(&doc);
        let err = enforce_row_rules(&compiled, "Task", &bad_row, &ctx, &mut rng).unwrap_err();
        assert!(err.to_string().contains("priority must be positive"));

        // 2. Probability(0.0) never triggers; Probability(1.0) always triggers
        doc.rules = vec![Rule {
            expression: RuleExpression::Expr("Task.priority > 0".into()),
            modifier: RuleModifier::Probability(0.0),
            message: None,
            raw_expr: Some("Task.priority > 0".into()),
        }];
        let ctx0 = GenerationContext::new(
            &doc,
            "en-US".into(),
            None,
            None,
            Arc::new(FixedClock::default()),
            sink.clone(),
        );
        let c0 = compile_rules(&doc);
        assert!(enforce_row_rules(&c0, "Task", &bad_row, &ctx0, &mut rng).is_ok());

        doc.rules = vec![Rule {
            expression: RuleExpression::Expr("Task.priority > 0".into()),
            modifier: RuleModifier::Probability(1.0),
            message: None,
            raw_expr: Some("Task.priority > 0".into()),
        }];
        let ctx1 = GenerationContext::new(
            &doc,
            "en-US".into(),
            None,
            None,
            Arc::new(FixedClock::default()),
            sink.clone(),
        );
        let c1 = compile_rules(&doc);
        assert!(enforce_row_rules(&c1, "Task", &bad_row, &ctx1, &mut rng).is_err());

        // 3. Warn rule is skipped by row enforcement and emitted once by post-pass
        doc.rules = vec![Rule {
            expression: RuleExpression::Expr("Task.priority > 0".into()),
            modifier: RuleModifier::Warn,
            message: Some("low priority warning".into()),
            raw_expr: Some("Task.priority > 0".into()),
        }];
        let ctx_w = GenerationContext::new(
            &doc,
            "en-US".into(),
            None,
            None,
            Arc::new(FixedClock::default()),
            sink.clone(),
        );
        let cw = compile_rules(&doc);
        assert!(enforce_row_rules(&cw, "Task", &bad_row, &ctx_w, &mut rng).is_ok());
        enforce_warn_rules(&cw, "Task", &[bad_row.clone(), bad_row.clone()], &ctx_w);
        assert_eq!(sink.warnings(), vec!["low priority warning"]);

        // 4. Malformed rule surfaces a loud ConstraintViolationAnnotated error
        doc.rules = vec![Rule {
            expression: RuleExpression::Expr("Task.priority >=".into()),
            modifier: RuleModifier::Strict,
            message: None,
            raw_expr: Some("Task.priority >=".into()),
        }];
        let ctx_bad = GenerationContext::new(
            &doc,
            "en-US".into(),
            None,
            None,
            Arc::new(FixedClock::default()),
            sink.clone(),
        );
        let cbad = compile_rules(&doc);
        let parse_err = enforce_row_rules(&cbad, "Task", &bad_row, &ctx_bad, &mut rng).unwrap_err();
        assert!(parse_err.to_string().contains("malformed rule expression"));
    }

    #[test]
    fn test_cross_row_on_violation_mutates_returned_dataset() {
        use crate::rng::SeededRng;
        use datjit_core::model::decorator::LiteralValue;
        use datjit_core::model::rule::ViolationAction;
        use datjit_core::ports::generator::EntityData;
        use datjit_core::ports::NoopWarningSink;
        use std::sync::Arc;

        let mut doc = DdlDocument::new("cross");
        doc.rules.push(Rule {
            expression: RuleExpression::CrossRow {
                entity: "Line".into(),
                group_by: Some("claim".into()),
                check: Expression::Literal(LiteralValue::Bool(true)),
                on_violation: Some(ViolationAction {
                    set_fields: vec![
                        (
                            FieldPath::parse("Claim.mismatch"),
                            Expression::Literal(LiteralValue::Int(1)),
                        ),
                        (
                            FieldPath::parse("Line.flagged"),
                            Expression::Literal(LiteralValue::Bool(true)),
                        ),
                    ],
                    error: None,
                }),
                probability: Some(1.0),
            },
            modifier: RuleModifier::Strict,
            message: None,
            raw_expr: None,
        });

        let mut dataset = GeneratedDataSet::new();
        let mut claim_data = EntityData::new("Claim", vec!["id".into(), "mismatch".into()]);
        let claim_row = make_row(vec![("id", Value::Int(1)), ("mismatch", Value::Int(0))]);
        claim_data.rows.push(claim_row.clone());
        dataset.entities.insert("Claim".into(), claim_data);

        let mut line_rows = vec![
            make_row(vec![
                ("claim", Value::Int(1)),
                ("flagged", Value::Bool(false)),
            ]),
            make_row(vec![
                ("claim", Value::Int(1)),
                ("flagged", Value::Bool(false)),
            ]),
        ];

        let mut ctx = GenerationContext::new(
            &doc,
            "en-US".into(),
            None,
            None,
            Arc::new(FixedClock::default()),
            Arc::new(NoopWarningSink),
        );
        ctx.generated.insert("Claim".into(), vec![claim_row]);
        ctx.generated.insert("Line".into(), line_rows.clone());

        let mut rng = SeededRng::new(42);
        enforce_cross_row_rules(
            &doc.rules,
            "Line",
            &mut line_rows,
            &mut dataset,
            &mut ctx,
            &mut rng,
        );

        assert_eq!(dataset.entities["Claim"].rows[0]["mismatch"], Value::Int(1));
        assert_eq!(line_rows[1]["flagged"], Value::Bool(true));
    }
}
