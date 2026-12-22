//! `@render` / `@render(text)` stringification pass.
//!
//! Runs after value generation, lookups, bounds, maps, and derived/compute/default_chain
//! so all upstream passes operate on strongly typed values ("generate typed, stringify at
//! emit"). Converts non-null, non-string values into canonical [`Value::String`] forms
//! with zero RNG draws.

use chrono::{NaiveTime, Timelike};
use indexmap::IndexMap;

use datjit_core::model::entity::Field;
use datjit_core::types::{PrimitiveType, TypeExpr};
use datjit_core::value::Value;

use crate::passes::{format_datetime_rfc3339_utc, parse_temporal_utc, value_display};

/// Convert a single value to canonical [`Value::String`] when `field` carries `@render(text)`.
///
/// Unwraps [`Value::Ref`] before rendering. Null and already-string values pass through
/// unchanged. Consumes zero RNG draws.
pub fn apply_render_text_value(val: Value, field: &Field) -> Value {
    if !field.is_render_text() {
        return val;
    }
    let unwrapped = val.unwrap_ref();
    if unwrapped.is_null() {
        return Value::Null;
    }
    if let Value::String(s) = unwrapped {
        return Value::String(s.clone());
    }
    Value::String(render_value_text(unwrapped, &field.type_expr))
}

/// Render a non-null, non-ref value into its canonical text representation.
pub fn render_value_text(v: &Value, ty: &TypeExpr) -> String {
    match v.unwrap_ref() {
        Value::Bool(b) => b.to_string(),
        Value::Int(n) => n.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Decimal(d) => d.to_string(),
        Value::String(s) | Value::Uuid(s) | Value::Duration(s) => s.clone(),
        Value::Date(s) => parse_temporal_utc(s)
            .map(|(dt, _)| dt.format("%Y-%m-%d").to_string())
            .unwrap_or_else(|| s.clone()),
        Value::Time(s) => {
            if let Ok(nt) = NaiveTime::parse_from_str(s.trim(), "%H:%M:%S%.f")
                .or_else(|_| NaiveTime::parse_from_str(s.trim(), "%H:%M:%S"))
            {
                format!("{:02}:{:02}:{:02}", nt.hour(), nt.minute(), nt.second())
            } else if let Some((dt, _)) = parse_temporal_utc(s) {
                dt.format("%H:%M:%S").to_string()
            } else {
                s.clone()
            }
        }
        Value::DateTime(s) => match ty.unwrap_nullable() {
            TypeExpr::Primitive(PrimitiveType::Date) => parse_temporal_utc(s)
                .map(|(dt, _)| dt.format("%Y-%m-%d").to_string())
                .unwrap_or_else(|| s.clone()),
            TypeExpr::Primitive(PrimitiveType::Time) => parse_temporal_utc(s)
                .map(|(dt, _)| dt.format("%H:%M:%S").to_string())
                .unwrap_or_else(|| s.clone()),
            _ => parse_temporal_utc(s)
                .map(|(dt, _)| format_datetime_rfc3339_utc(dt))
                .unwrap_or_else(|| s.clone()),
        },
        bytes @ Value::Bytes(_) => bytes.to_output_string(),
        // Compound values read as compact JSON, as in CSV output.
        other => json_text(other),
    }
}

/// Compact JSON text of `v`, with byte strings as hex.
fn json_text(v: &Value) -> String {
    match v.unwrap_ref() {
        Value::Null => "null".to_string(),
        Value::Float(f) if !f.is_finite() => "null".to_string(),
        scalar @ (Value::Bool(_) | Value::Int(_) | Value::Float(_) | Value::Decimal(_)) => {
            value_display(scalar)
        }
        Value::List(items) | Value::Tuple(items) => {
            let parts: Vec<String> = items.iter().map(json_text).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Map(pairs) => {
            let parts: Vec<String> = pairs
                .iter()
                .map(|(k, val)| format!("{}:{}", json_string(k), json_text(val)))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        other => json_string(&render_value_text(
            other,
            &TypeExpr::Primitive(PrimitiveType::Any),
        )),
    }
}

fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < ' ' => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Apply the `@render(text)` of `field`, if any, to its value in `row`. Consumes zero RNG draws.
pub fn apply_render_text(field: &Field, row: &mut IndexMap<String, Value>) {
    if !field.is_render_text() {
        return;
    }
    if let Some(val) = row.get_mut(&field.name) {
        *val = apply_render_text_value(std::mem::replace(val, Value::Null), field);
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use rust_decimal::Decimal;

    use datjit_core::model::{Decorator, Entity, Field};
    use datjit_core::types::{PrimitiveType, TypeExpr};

    use super::*;

    #[test]
    fn test_render_text_all_scalar_types_and_ref_unwrap() {
        let render_dec = vec![Decorator::Render {
            mode: "text".into(),
        }];

        let mut entity = Entity::new("Invoice");
        entity.fields.insert(
            "amount".into(),
            Field::new("amount", TypeExpr::Primitive(PrimitiveType::Int(None)))
                .with_decorators(render_dec.clone()),
        );
        entity.fields.insert(
            "price".into(),
            Field::new("price", TypeExpr::Primitive(PrimitiveType::Decimal(10, 2)))
                .with_decorators(render_dec.clone()),
        );
        entity.fields.insert(
            "rate".into(),
            Field::new("rate", TypeExpr::Primitive(PrimitiveType::Float(None)))
                .with_decorators(render_dec.clone()),
        );
        entity.fields.insert(
            "day".into(),
            Field::new("day", TypeExpr::Primitive(PrimitiveType::Date))
                .with_decorators(render_dec.clone()),
        );
        entity.fields.insert(
            "at_time".into(),
            Field::new("at_time", TypeExpr::Primitive(PrimitiveType::Time))
                .with_decorators(render_dec.clone()),
        );
        entity.fields.insert(
            "created".into(),
            Field::new("created", TypeExpr::Primitive(PrimitiveType::DateTime))
                .with_decorators(render_dec.clone()),
        );
        entity.fields.insert(
            "flag".into(),
            Field::new("flag", TypeExpr::Primitive(PrimitiveType::Bool))
                .with_decorators(render_dec.clone()),
        );
        entity.fields.insert(
            "ref_id".into(),
            Field::new("ref_id", TypeExpr::Primitive(PrimitiveType::Uuid))
                .with_decorators(render_dec.clone()),
        );
        entity.fields.insert(
            "opt_null".into(),
            Field::new("opt_null", TypeExpr::Primitive(PrimitiveType::Int(None)))
                .with_decorators(render_dec),
        );
        entity.fields.insert(
            "untouched".into(),
            Field::new("untouched", TypeExpr::Primitive(PrimitiveType::Int(None))),
        );

        let mut row = IndexMap::new();
        row.insert("amount".into(), Value::Int(1250));
        row.insert(
            "price".into(),
            Value::Decimal(Decimal::from_str("19.90").unwrap()),
        );
        row.insert("rate".into(), Value::Float(0.125));
        row.insert("day".into(), Value::Date("2026-01-15".into()));
        row.insert("at_time".into(), Value::Time("09:05:03.456".into()));
        row.insert(
            "created".into(),
            Value::DateTime("2026-01-15T10:30:00".into()),
        );
        row.insert("flag".into(), Value::Bool(true));
        row.insert(
            "ref_id".into(),
            Value::Ref(
                "User".into(),
                Box::new(Value::Uuid("00000000-0000-0000-0000-000000000001".into())),
            ),
        );
        row.insert("opt_null".into(), Value::Null);
        row.insert("untouched".into(), Value::Int(7));

        for field in entity.fields.values() {
            apply_render_text(field, &mut row);
        }

        assert_eq!(row["amount"], Value::String("1250".into()));
        assert_eq!(row["price"], Value::String("19.90".into()));
        assert_eq!(row["rate"], Value::String("0.125".into()));
        assert_eq!(row["day"], Value::String("2026-01-15".into()));
        assert_eq!(row["at_time"], Value::String("09:05:03".into()));
        assert_eq!(row["created"], Value::String("2026-01-15T10:30:00Z".into()));
        assert_eq!(row["flag"], Value::String("true".into()));
        assert_eq!(
            row["ref_id"],
            Value::String("00000000-0000-0000-0000-000000000001".into())
        );
        assert_eq!(row["opt_null"], Value::Null);
        assert_eq!(row["untouched"], Value::Int(7));
    }

    #[test]
    fn test_render_text_of_bytes_and_compound_values() {
        let field = Field::new("v", TypeExpr::Primitive(PrimitiveType::Any)).with_decorators(vec![
            Decorator::Render {
                mode: "text".into(),
            },
        ]);
        let render = |v: Value| match apply_render_text_value(v, &field) {
            Value::String(s) => s,
            other => panic!("expected String, got {other:?}"),
        };

        assert_eq!(render(Value::Bytes(vec![73, 117, 0])), "497500");
        assert_eq!(
            render(Value::List(vec![
                Value::Int(1),
                Value::String("a \"b\"\n".into()),
                Value::Null,
                Value::Date("2026-01-15".into()),
                Value::Bytes(vec![255]),
            ])),
            r#"[1,"a \"b\"\n",null,"2026-01-15","ff"]"#
        );
        assert_eq!(
            render(Value::Map(
                vec![("k".into(), Value::Bool(true))].into_iter().collect()
            )),
            r#"{"k":true}"#
        );
    }
}
