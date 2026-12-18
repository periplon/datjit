use serde::{Deserialize, Serialize};

use super::decorator::FieldPath;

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

    /// Return whether this rule is a cross-row rule.
    pub fn is_cross_row(&self) -> bool {
        matches!(self.expression, RuleExpression::CrossRow { .. })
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
        RuleExpression::Conditional { condition, then } => Some(format!(
            "if {} then {}",
            render_rule_expression(condition)?,
            render_rule_expression(then)?
        )),
        RuleExpression::Aggregate {
            func,
            path,
            op,
            value,
        } => Some(format!(
            "{}({}) {} {}",
            func.as_str(),
            path.to_dotted(),
            op.as_str(),
            render_rule_operand(value)
        )),
        RuleExpression::UniqueComposite(paths) => {
            let inner: Vec<String> = paths.iter().map(FieldPath::to_dotted).collect();
            Some(format!("unique({})", inner.join(", ")))
        }
        RuleExpression::CountConstraint { path, op, value } => Some(format!(
            "count({}) {} {}",
            path.to_dotted(),
            op.as_str(),
            render_rule_operand(value)
        )),
        RuleExpression::Expr(s) => Some(s.clone()),
        RuleExpression::CrossRow { .. } => None,
    }
}

fn render_rule_operand(op: &RuleOperand) -> String {
    match op {
        RuleOperand::FieldPath(fp) => fp.to_dotted(),
        RuleOperand::Int(n) => n.to_string(),
        RuleOperand::Float(f) => f.to_string(),
        RuleOperand::String(s) => format!("\"{s}\""),
        RuleOperand::Bool(b) => b.to_string(),
        RuleOperand::Null => "null".into(),
        RuleOperand::Range(lo, hi) => format!("{lo}..{hi}"),
    }
}

/// The parsed expression of a rule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RuleExpression {
    /// `A.field op B.field` or `A.field op literal`
    Comparison {
        left: FieldPath,
        op: CompOp,
        right: RuleOperand,
    },
    /// `if condition then consequent`
    Conditional {
        condition: Box<RuleExpression>,
        then: Box<RuleExpression>,
    },
    /// `sum(Entity.collection.field) op value`
    Aggregate {
        func: AggFunc,
        path: FieldPath,
        op: CompOp,
        value: RuleOperand,
    },
    /// `unique(Entity.field1, Entity.field2)`
    UniqueComposite(Vec<FieldPath>),
    /// `count(Entity.collection) op value`
    CountConstraint {
        path: FieldPath,
        op: CompOp,
        value: RuleOperand,
    },
    /// General boolean expression rule (evaluated via `datjit_core::expr`).
    Expr(String),
    /// Cross-row validation that runs after all rows of an entity are generated.
    CrossRow {
        entity: String,
        group_by: Option<String>,
        check: super::decorator::Expression,
        on_violation: Option<ViolationAction>,
        /// Probability of intentionally generating violations (for test data).
        probability: Option<f64>,
    },
}

/// Action to take when a cross-row rule is violated.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViolationAction {
    /// Fields to set on violation, e.g. `PR.x1aeplegalerror = 1`.
    pub set_fields: Vec<(FieldPath, super::decorator::Expression)>,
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
    Range(i64, i64),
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
    In,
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
            CompOp::In => "in",
        }
    }
}

/// Aggregate function.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AggFunc {
    Sum,
    Count,
    Avg,
    Min,
    Max,
}

impl AggFunc {
    pub fn as_str(&self) -> &'static str {
        match self {
            AggFunc::Sum => "sum",
            AggFunc::Count => "count",
            AggFunc::Avg => "avg",
            AggFunc::Min => "min",
            AggFunc::Max => "max",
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
