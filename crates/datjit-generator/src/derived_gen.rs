//! Derived expression evaluation entry point — delegates to the unified [`crate::expr_eval`] evaluator.

use indexmap::IndexMap;

use datjit_core::error::DatjitError;
use datjit_core::model::decorator::Expression;
use datjit_core::ports::{Clock, FixedClock};
use datjit_core::value::Value;

use crate::expr_eval::{evaluate_expr, EvalEnv};

/// Evaluate a `@derived` expression against the current row and generated dataset
/// using the canonical fixed clock.
pub fn evaluate_derived(
    expr: &Expression,
    row: &IndexMap<String, Value>,
    all_data: &IndexMap<String, Vec<IndexMap<String, Value>>>,
) -> Result<Value, DatjitError> {
    let empty_pk = IndexMap::new();
    let env = EvalEnv {
        entity_name: None,
        row,
        all_data,
        pk_map: &empty_pk,
        doc: None,
        now: FixedClock::default().now(),
    };
    evaluate_expr(expr, &env)
}

#[cfg(test)]
mod tests {
    use super::*;
    use datjit_core::model::decorator::{BinaryOp, FieldPath, LiteralValue};

    fn make_row() -> IndexMap<String, Value> {
        let mut row = IndexMap::new();
        row.insert("qty".into(), Value::Int(5));
        row.insert("price".into(), Value::Float(10.50));
        row.insert("name".into(), Value::String("Hello World".into()));
        row.insert("active".into(), Value::Bool(true));
        row.insert("dob".into(), Value::Date("2000-01-15".into()));
        row
    }

    #[test]
    fn test_evaluate_derived_delegates_to_expr_eval() {
        let row = make_row();
        let empty = IndexMap::new();

        let expr = Expression::BinaryOp {
            left: Box::new(Expression::FieldRef(FieldPath::parse("qty"))),
            op: BinaryOp::Mul,
            right: Box::new(Expression::FieldRef(FieldPath::parse("price"))),
        };
        assert_eq!(
            evaluate_derived(&expr, &row, &empty).unwrap(),
            Value::Float(52.5)
        );

        let slug_expr = Expression::FunctionCall {
            name: "slug".into(),
            args: vec![Expression::FieldRef(FieldPath::parse("name"))],
        };
        assert_eq!(
            evaluate_derived(&slug_expr, &row, &empty).unwrap(),
            Value::String("hello-world".into())
        );

        let years_expr = Expression::FunctionCall {
            name: "years_since".into(),
            args: vec![Expression::FieldRef(FieldPath::parse("dob"))],
        };
        // Deterministic against FixedClock::default() (2026-01-15)
        assert_eq!(
            evaluate_derived(&years_expr, &row, &empty).unwrap(),
            Value::Int(26)
        );

        let lit_add = Expression::BinaryOp {
            left: Box::new(Expression::FieldRef(FieldPath::parse("qty"))),
            op: BinaryOp::Add,
            right: Box::new(Expression::Literal(LiteralValue::Int(3))),
        };
        assert_eq!(
            evaluate_derived(&lit_add, &row, &empty).unwrap(),
            Value::Int(8)
        );
    }
}
