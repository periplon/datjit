//! AST-based rule scoping: determines which entities a rule applies to.

use indexmap::IndexSet;

use crate::expr::{collect_field_paths, normalize_expr, parse_expr};
use crate::model::DdlDocument;

/// Determine the set of entities targeted by a single rule expression string.
///
/// - If the expression fails to parse, conservatively targets every entity in
///   `doc` so malformed rules surface errors loudly during evaluation.
/// - If the expression contains entity-qualified paths (`Entity.field`), it
///   targets only those explicitly named entities.
/// - Otherwise, if it references bare field names, it targets every entity
///   declaring ALL referenced bare fields.
/// - If no field paths are referenced at all, returns an empty set.
pub fn rule_target_entities(expr: &str, doc: &DdlDocument) -> IndexSet<String> {
    let all_entities: IndexSet<String> = doc.entities.keys().cloned().collect();
    if all_entities.is_empty() {
        return IndexSet::new();
    }

    let normalized = normalize_expr(expr);
    let parsed = match parse_expr(&normalized) {
        Ok(ast) => ast,
        Err(_) => return all_entities,
    };

    let mut qualified = IndexSet::new();
    let mut bare = IndexSet::new();

    for path in collect_field_paths(&parsed) {
        if path.segments.len() >= 2 && all_entities.contains(&path.segments[0]) {
            qualified.insert(path.segments[0].clone());
        } else if let Some(first) = path.segments.first() {
            bare.insert(first.clone());
        }
    }

    if !qualified.is_empty() {
        // Preserve document entity order
        return all_entities
            .into_iter()
            .filter(|name| qualified.contains(name))
            .collect();
    }

    if bare.is_empty() {
        return IndexSet::new();
    }

    let mut targets = IndexSet::new();
    for (name, entity) in &doc.entities {
        if bare.iter().all(|field| entity.fields.contains_key(field)) {
            targets.insert(name.clone());
        }
    }
    targets
}

/// Precompute the target entity set for every rule in `doc`, aligned with
/// `doc.rules` by index. Cross-row rules carry no scalar expression and map to
/// an empty set here.
pub fn compute_rule_scope(doc: &DdlDocument) -> Vec<IndexSet<String>> {
    doc.rules
        .iter()
        .map(|rule| match rule.expr_string() {
            Some(expr) if !expr.trim().is_empty() => rule_target_entities(&expr, doc),
            _ => IndexSet::new(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Entity, Field, Rule, RuleExpression, RuleModifier};
    use crate::types::PrimitiveType;

    fn sample_doc() -> DdlDocument {
        let mut doc = DdlDocument::new("shop");

        let mut user = Entity::new("User");
        user.fields.insert(
            "age".into(),
            Field::new("age", TypeExpr::Primitive(PrimitiveType::Int(None))),
        );
        user.fields.insert(
            "status".into(),
            Field::new("status", TypeExpr::Primitive(PrimitiveType::String(None))),
        );

        let mut order = Entity::new("Order");
        order.fields.insert(
            "amount".into(),
            Field::new("amount", TypeExpr::Primitive(PrimitiveType::Float(None))),
        );
        order.fields.insert(
            "status".into(),
            Field::new("status", TypeExpr::Primitive(PrimitiveType::String(None))),
        );

        doc.entities.insert("User".into(), user);
        doc.entities.insert("Order".into(), order);
        doc
    }

    use crate::types::TypeExpr;

    #[test]
    fn test_qualified_rule_targets_named_entity() {
        let doc = sample_doc();
        let targets = rule_target_entities("User.age >= 18", &doc);
        assert_eq!(targets.into_iter().collect::<Vec<_>>(), vec!["User"]);
    }

    #[test]
    fn test_bare_rule_targets_entities_with_all_fields() {
        let doc = sample_doc();
        // Both User and Order have `status`
        let both = rule_target_entities(r#"status != "deleted""#, &doc);
        assert_eq!(both.into_iter().collect::<Vec<_>>(), vec!["User", "Order"]);

        // Only Order has `amount`
        let only_order = rule_target_entities("amount > 0 and status != null", &doc);
        assert_eq!(only_order.into_iter().collect::<Vec<_>>(), vec!["Order"]);
    }

    #[test]
    fn test_malformed_rule_targets_all_entities() {
        let doc = sample_doc();
        let targets = rule_target_entities("amount >=", &doc);
        assert_eq!(
            targets.into_iter().collect::<Vec<_>>(),
            vec!["User", "Order"]
        );
    }

    #[test]
    fn test_compute_rule_scope_alignment() {
        let mut doc = sample_doc();
        doc.rules.push(Rule {
            expression: RuleExpression::Expr("User.age >= 18".into()),
            modifier: RuleModifier::Strict,
            message: None,
            raw_expr: Some("User.age >= 18".into()),
        });
        doc.rules.push(Rule {
            expression: RuleExpression::CrossRow {
                entity: "Order".into(),
                group_by: None,
                check: crate::model::Expression::Literal(crate::model::LiteralValue::Bool(true)),
                on_violation: None,
                probability: None,
            },
            modifier: RuleModifier::Strict,
            message: None,
            raw_expr: None,
        });

        let scope = compute_rule_scope(&doc);
        assert_eq!(scope.len(), 2);
        assert_eq!(
            scope[0].iter().cloned().collect::<Vec<_>>(),
            vec!["User".to_string()]
        );
        assert!(scope[1].is_empty());
    }
}
