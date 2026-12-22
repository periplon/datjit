use serde::{Deserialize, Serialize};

use super::decorator::{Expression, FieldPath};
use crate::error::DatjitError;
use crate::expr::{escape_quoted_string, normalize_expr, parse_expr};

/// A cross-entity rule from the `rules:` section.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rule {
    pub expression: RuleExpression,
    pub modifier: RuleModifier,
    /// Optional user-facing error message when the rule is violated.
    pub message: Option<String>,
    /// Original raw rule expression string (without trailing modifier), when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_expr: Option<String>,
}

impl Rule {
    /// Return the canonical expression string for this rule, or `None` for cross-row rules.
    pub fn expr_string(&self) -> Option<String> {
        if matches!(self.expression, RuleExpression::CrossRow { .. }) {
            return None;
        }
        if let Some(raw) = &self.raw_expr {
            return Some(raw.clone());
        }
        render_rule_expression(&self.expression)
    }

    /// Parse the boolean condition checked on each row, expanding `if X then Y`.
    /// Returns `None` for cross-row and `unique(...)` rules, which have no row condition.
    pub fn condition(&self) -> Option<Result<Expression, DatjitError>> {
        match self.expression {
            RuleExpression::CrossRow { .. } | RuleExpression::UniqueComposite(_) => None,
            _ => self
                .expr_string()
                .map(|src| parse_expr(&normalize_expr(&src))),
        }
    }
}

fn render_rule_expression(expr: &RuleExpression) -> Option<String> {
    match expr {
        RuleExpression::Comparison { left, op, right } => Some(format!(
            "{} {} {}",
            left.to_dotted(),
            op.as_str(),
            render_rule_operand(right)
        )),
        RuleExpression::UniqueComposite(paths) => {
            let inner: Vec<String> = paths.iter().map(FieldPath::to_dotted).collect();
            Some(format!("unique({})", inner.join(", ")))
        }
        RuleExpression::Expr(s) => Some(s.clone()),
        RuleExpression::CrossRow { .. } => None,
    }
}

fn render_rule_operand(op: &RuleOperand) -> String {
    match op {
        RuleOperand::FieldPath(fp) => fp.to_dotted(),
        RuleOperand::Int(n) => n.to_string(),
        RuleOperand::Float(f) => f.to_string(),
        RuleOperand::String(s) => format!("\"{}\"", escape_quoted_string(s)),
        RuleOperand::Bool(b) => b.to_string(),
        RuleOperand::Null => "null".into(),
    }
}

/// The parsed expression of a rule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RuleExpression {
    /// `A.field op B.field` or `A.field op literal`, for documents built in code;
    /// the YAML parser produces [`RuleExpression::Expr`].
    Comparison {
        left: FieldPath,
        op: CompOp,
        right: RuleOperand,
    },
    /// `unique(Entity.field1, Entity.field2)`
    UniqueComposite(Vec<FieldPath>),
    /// General boolean expression rule (evaluated via `datjit_core::expr`).
    Expr(String),
    /// Cross-row validation that runs after all rows of an entity are generated.
    CrossRow {
        entity: String,
        group_by: Option<String>,
        check: Expression,
        on_violation: Option<ViolationAction>,
        /// Probability of intentionally generating violations (for test data).
        probability: Option<f64>,
    },
}

/// Action to take when a cross-row rule is violated.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViolationAction {
    /// Fields to set on violation, e.g. `PR.x1aeplegalerror = 1`.
    pub set_fields: Vec<(FieldPath, Expression)>,
    /// User-facing error message template.
    pub error: Option<String>,
}

/// The right-hand side of a rule comparison.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RuleOperand {
    FieldPath(FieldPath),
    Int(i64),
    Float(f64),
    String(String),
    Bool(bool),
    Null,
}

/// Comparison operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CompOp {
    Eq,
    Neq,
    Lt,
    Gt,
    Lte,
    Gte,
}

impl CompOp {
    pub fn as_str(&self) -> &'static str {
        match self {
            CompOp::Eq => "==",
            CompOp::Neq => "!=",
            CompOp::Lt => "<",
            CompOp::Gt => ">",
            CompOp::Lte => "<=",
            CompOp::Gte => ">=",
        }
    }
}

/// Rule enforcement modifier.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub enum RuleModifier {
    /// Must always hold (default)
    #[default]
    Strict,
    /// Holds with probability p
    Probability(f64),
    /// Log warning if violated
    Warn,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rule_modifier_default() {
        let m = RuleModifier::default();
        assert!(matches!(m, RuleModifier::Strict));
    }

    #[test]
    fn test_comparison_rule() {
        let rule = Rule {
            expression: RuleExpression::Comparison {
                left: FieldPath::parse("Order.shipped_at"),
                op: CompOp::Gt,
                right: RuleOperand::FieldPath(FieldPath::parse("Order.placed_at")),
            },
            modifier: RuleModifier::Strict,
            message: None,
            raw_expr: None,
        };
        assert!(matches!(rule.expression, RuleExpression::Comparison { .. }));
        assert_eq!(
            rule.expr_string().as_deref(),
            Some("Order.shipped_at > Order.placed_at")
        );
    }
}
