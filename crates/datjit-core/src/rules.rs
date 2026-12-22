//! AST-based rule scoping: determines which entities a rule applies to.

use std::cell::OnceCell;
use std::collections::HashMap;

use indexmap::IndexSet;

use crate::expr::{collect_field_paths, normalize_expr, parse_expr};
use crate::model::{DdlDocument, Expression};
use crate::plan::topological_sort;

/// Finds the entities that rules apply to. What it needs from the whole document is worked
/// out once, on first use.
pub struct RuleScope<'a> {
    doc: &'a DdlDocument,
    /// Position of each entity in generation order; `None` when the order is circular.
    order: OnceCell<Option<HashMap<String, usize>>>,
    /// Indexes of the entities that have a column, by column name.
    owners: OnceCell<HashMap<&'a str, Vec<usize>>>,
}

impl<'a> RuleScope<'a> {
    pub fn new(doc: &'a DdlDocument) -> Self {
        Self {
            doc,
            order: OnceCell::new(),
            owners: OnceCell::new(),
        }
    }

    /// Entities that a rule applies to: all if `expr` cannot be parsed, so that evaluation
    /// reports the error.
    fn of_text(&self, expr: &str) -> IndexSet<String> {
        match parse_expr(&normalize_expr(expr)) {
            Ok(ast) => self.targets(&ast),
            Err(_) => self.doc.entities.keys().cloned().collect(),
        }
    }

    /// Indexes, in declaration order, of the entities that have the column `name`.
    pub(crate) fn owners(&self, name: &str) -> &[usize] {
        let owners = self.owners.get_or_init(|| {
            let mut owners: HashMap<&str, Vec<usize>> = HashMap::new();
            for (i, entity) in self.doc.entities.values().enumerate() {
                let fields = entity.fields.keys().map(String::as_str);
                for column in fields.chain(entity.implicit_columns()) {
                    let entities = owners.entry(column).or_default();
                    if entities.last() != Some(&i) {
                        entities.push(i);
                    }
                }
            }
            owners
        });
        owners.get(name).map_or(&[], Vec::as_slice)
    }

    /// Entities whose rows `condition` is checked against.
    ///
    /// - Qualified paths (`Entity.field`) naming one entity target that entity. When they
    ///   name several, only the one generated last is targeted, because the rows of the
    ///   others do not exist earlier.
    /// - Otherwise every entity that has all the referenced bare columns is targeted.
    /// - A condition that references no field targets nothing.
    pub fn targets(&self, condition: &Expression) -> IndexSet<String> {
        let mut qualified: IndexSet<String> = IndexSet::new();
        let mut bare: IndexSet<String> = IndexSet::new();
        for path in collect_field_paths(condition) {
            let is_qualified = path.segments.len() >= 2;
            if let Some(first) = path.segments.into_iter().next() {
                if is_qualified && self.doc.entities.contains_key(&first) {
                    qualified.insert(first);
                } else {
                    bare.insert(first);
                }
            }
        }

        if qualified.len() > 1 {
            let order = self.order.get_or_init(|| {
                let order = topological_sort(self.doc).ok()?;
                Some(order.into_iter().enumerate().map(|(i, e)| (e, i)).collect())
            });
            if let Some(order) = order {
                let last = qualified.into_iter().max_by_key(|name| order.get(name));
                return last.into_iter().collect();
            }
        }
        if !qualified.is_empty() {
            return qualified;
        }
        let rarest = bare.iter().min_by_key(|column| self.owners(column).len());
        let candidates = rarest.map_or(&[][..], |column| self.owners(column));
        candidates
            .iter()
            .filter_map(|i| self.doc.entities.get_index(*i))
            .filter(|(_, entity)| bare.iter().all(|column| entity.has_column(column)))
            .map(|(name, _)| name.clone())
            .collect()
    }
}

/// Precompute the target entity set for every rule in `doc`, aligned with
/// `doc.rules` by index. Cross-row rules carry no scalar expression and map to
/// an empty set here.
pub fn compute_rule_scope(doc: &DdlDocument) -> Vec<IndexSet<String>> {
    let scope = RuleScope::new(doc);
    doc.rules
        .iter()
        .map(|rule| match rule.expr_string() {
            Some(expr) if !expr.trim().is_empty() => scope.of_text(&expr),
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
        let targets = RuleScope::new(&doc).of_text("User.age >= 18");
        assert_eq!(targets.into_iter().collect::<Vec<_>>(), vec!["User"]);
    }

    #[test]
    fn test_bare_rule_targets_entities_with_all_fields() {
        let doc = sample_doc();
        // Both User and Order have `status`
        let both = RuleScope::new(&doc).of_text(r#"status != "deleted""#);
        assert_eq!(both.into_iter().collect::<Vec<_>>(), vec!["User", "Order"]);

        // Only Order has `amount`
        let only_order = RuleScope::new(&doc).of_text("amount > 0 and status != null");
        assert_eq!(only_order.into_iter().collect::<Vec<_>>(), vec!["Order"]);
    }

    #[test]
    fn test_cross_entity_rule_targets_the_dependent_entity() {
        let mut doc = sample_doc();
        let user = TypeExpr::Reference(crate::types::ReferenceType::BelongsTo {
            target: "User".into(),
            target_field: None,
            optional: false,
        });
        doc.entities["Order"]
            .fields
            .insert("user".into(), Field::new("user", user));
        doc.entities.move_index(1, 0);
        let targets = RuleScope::new(&doc).of_text("User.age < Order.amount");
        assert_eq!(targets.into_iter().collect::<Vec<_>>(), vec!["Order"]);
    }

    #[test]
    fn test_malformed_rule_targets_all_entities() {
        let doc = sample_doc();
        let targets = RuleScope::new(&doc).of_text("amount >=");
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
