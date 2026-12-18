//! Shared value encoding and entity/field ordering utilities for output writers.

use std::str::FromStr;

use datjit_core::error::DatjitError;
use datjit_core::model::DdlDocument;
use datjit_core::ports::generator::{EntityData, GeneratedDataSet};
use datjit_core::value::Value;
use indexmap::IndexMap;
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Serialize, Serializer};

/// Encode a byte slice as a lowercase hexadecimal string.
pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Convert a [`Value`] into a [`serde_json::Value`].
///
/// - `Value::Decimal(d)` is parsed via [`serde_json::Number::from_str`] (falling back to string only on failure).
/// - `Value::Bytes(b)` is rendered as a lowercase hex string.
/// - `Value::Ref(_, inner)` is recursively unwrapped.
pub fn value_to_json(value: &Value) -> serde_json::Value {
    match value {
        Value::Null => serde_json::Value::Null,
        Value::Bool(b) => serde_json::Value::Bool(*b),
        Value::Int(n) => serde_json::Value::Number((*n).into()),
        Value::Float(n) => serde_json::Number::from_f64(*n)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        Value::Decimal(d) => {
            let s = d.to_string();
            serde_json::Number::from_str(&s)
                .map(serde_json::Value::Number)
                .unwrap_or(serde_json::Value::String(s))
        }
        Value::String(s)
        | Value::DateTime(s)
        | Value::Date(s)
        | Value::Time(s)
        | Value::Duration(s)
        | Value::Uuid(s) => serde_json::Value::String(s.clone()),
        Value::Bytes(b) => serde_json::Value::String(hex_encode(b)),
        Value::List(items) | Value::Tuple(items) => {
            serde_json::Value::Array(items.iter().map(value_to_json).collect())
        }
        Value::Map(pairs) => {
            let obj: serde_json::Map<String, serde_json::Value> = pairs
                .iter()
                .map(|(k, v)| (k.clone(), value_to_json(v)))
                .collect();
            serde_json::Value::Object(obj)
        }
        Value::Ref(_entity, pk) => value_to_json(pk),
    }
}

/// Wrapper implementing [`serde::Serialize`] for [`Value`] that emits
/// `Value::Decimal` as a verbatim JSON number preserving exact scale without
/// float rounding (via [`serde_json::value::RawValue`]).
pub(crate) struct JsonValueRef<'a>(pub &'a Value);

impl Serialize for JsonValueRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Value::Null => serializer.serialize_unit(),
            Value::Bool(b) => serializer.serialize_bool(*b),
            Value::Int(n) => serializer.serialize_i64(*n),
            Value::Float(n) => {
                if n.is_finite() {
                    serializer.serialize_f64(*n)
                } else {
                    serializer.serialize_unit()
                }
            }
            Value::Decimal(d) => {
                let s = d.to_string();
                match serde_json::value::RawValue::from_string(s.clone()) {
                    Ok(raw) => raw.serialize(serializer),
                    Err(_) => serializer.serialize_str(&s),
                }
            }
            Value::String(s)
            | Value::DateTime(s)
            | Value::Date(s)
            | Value::Time(s)
            | Value::Duration(s)
            | Value::Uuid(s) => serializer.serialize_str(s),
            Value::Bytes(b) => serializer.serialize_str(&hex_encode(b)),
            Value::List(items) | Value::Tuple(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(&JsonValueRef(item))?;
                }
                seq.end()
            }
            Value::Map(pairs) => {
                let mut map = serializer.serialize_map(Some(pairs.len()))?;
                for (k, v) in pairs {
                    map.serialize_entry(k, &JsonValueRef(v))?;
                }
                map.end()
            }
            Value::Ref(_, pk) => JsonValueRef(pk).serialize(serializer),
        }
    }
}

/// Ordered row wrapper for deterministic JSON serialization with verbatim Decimal numbers.
pub(crate) struct OrderedJsonRow<'a> {
    pub columns: &'a [&'a str],
    pub row: &'a IndexMap<String, Value>,
}

impl Serialize for OrderedJsonRow<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        for &col in self.columns {
            if let Some(v) = self.row.get(col) {
                map.serialize_entry(col, &JsonValueRef(v))?;
            }
        }
        map.end()
    }
}

/// Ordered entity array wrapper for standalone JSON serialization.
pub(crate) struct OrderedJsonRows<'a> {
    pub columns: Vec<&'a str>,
    pub rows: &'a [IndexMap<String, Value>],
}

impl Serialize for OrderedJsonRows<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.rows.len()))?;
        for row in self.rows {
            seq.serialize_element(&OrderedJsonRow {
                columns: &self.columns,
                row,
            })?;
        }
        seq.end()
    }
}

/// Ordered top-level dataset map `{ "Entity": [ ... ] }` for JSON serialization.
pub(crate) struct OrderedJsonDataset<'a> {
    pub entities: Vec<(&'a str, OrderedJsonRows<'a>)>,
}

impl Serialize for OrderedJsonDataset<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.entities.len()))?;
        for (name, rows) in &self.entities {
            map.serialize_entry(name, rows)?;
        }
        map.end()
    }
}

/// Render any [`Value`] — scalar leaf or compound container — as compact valid JSON text.
///
/// Used for CSV compound cells and SQL JSON/JSONB columns (where even scalar leaves like
/// `"v753"`, `639`, `false` must be valid JSON documents).
pub fn render_value_json_text(value: &Value) -> String {
    serde_json::to_string(&JsonValueRef(value)).unwrap_or_else(|_| "null".to_string())
}

/// Render a [`Value`] for a CSV cell.
///
/// - `Null` -> empty string
/// - `Float` -> full precision (`f.to_string()`, no `.2` truncation)
/// - `Decimal` -> exact scale (`d.to_string()`)
/// - `Bytes` -> lowercase hex string
/// - `List` / `Map` / `Tuple` -> valid compact JSON
/// - `Ref` -> unwrapped target value
pub fn render_value_csv_cell(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Value::Int(n) => n.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Decimal(d) => d.to_string(),
        Value::String(s)
        | Value::DateTime(s)
        | Value::Date(s)
        | Value::Time(s)
        | Value::Duration(s)
        | Value::Uuid(s) => s.clone(),
        Value::Bytes(b) => hex_encode(b),
        Value::List(_) | Value::Map(_) | Value::Tuple(_) => render_value_json_text(value),
        Value::Ref(_, pk) => render_value_csv_cell(pk),
    }
}

/// Recursively unwrap nested [`Value::Ref`] wrappers to the underlying value.
pub(crate) fn unwrap_ref(mut value: &Value) -> &Value {
    while let Value::Ref(_, inner) = value {
        value = inner;
    }
    value
}

/// Resolve entity emission order, honoring optional `entity_filter` and schema declaration order.
pub fn resolve_entity_order<'a>(
    data: &'a GeneratedDataSet,
    doc: Option<&'a DdlDocument>,
    entity_filter: Option<&str>,
) -> Result<Vec<&'a str>, DatjitError> {
    if let Some(target) = entity_filter.filter(|s| !s.is_empty()) {
        let (key, _) = data
            .entities
            .get_key_value(target)
            .ok_or_else(|| DatjitError::Output(format!("entity not found: {target}")))?;
        return Ok(vec![key.as_str()]);
    }

    if let Some(d) = doc {
        let mut order = Vec::with_capacity(data.entities.len());
        for ent_name in d.entities.keys() {
            if let Some((key, _)) = data.entities.get_key_value(ent_name) {
                order.push(key.as_str());
            }
        }
        // Append any extra entities present in dataset but not declared in `doc`
        // so data is never silently dropped.
        for key in data.entities.keys() {
            if !d.entities.contains_key(key) {
                order.push(key.as_str());
            }
        }
        Ok(order)
    } else {
        Ok(data.entities.keys().map(String::as_str).collect())
    }
}

/// Resolve field column order for an entity, preserving non-internal column order.
pub fn resolve_field_order<'a>(
    entity_data: &'a EntityData,
    doc: Option<&'a DdlDocument>,
    entity_name: &str,
) -> Vec<&'a str> {
    if !entity_data.columns.is_empty() {
        return entity_data.columns.iter().map(String::as_str).collect();
    }
    if let Some(d) = doc {
        if let Some(ent) = d.entities.get(entity_name) {
            let fields: Vec<&str> = ent
                .fields
                .values()
                .filter(|f| !f.is_internal())
                .map(|f| f.name.as_str())
                .collect();
            if !fields.is_empty() {
                return fields;
            }
        }
    }
    if let Some(first) = entity_data.rows.first() {
        return first.keys().map(String::as_str).collect();
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;

    #[test]
    fn test_render_json_text_preserves_exact_decimal_scale() {
        let d = Decimal::from_str("19.90").unwrap();
        assert_eq!(render_value_json_text(&Value::Decimal(d)), "19.90");

        let big = Decimal::from_str("12345678901234567890.123456").unwrap();
        assert_eq!(
            render_value_json_text(&Value::Decimal(big)),
            "12345678901234567890.123456"
        );
    }

    #[test]
    fn test_render_csv_cell_full_float_precision_and_json_compounds() {
        assert_eq!(
            render_value_csv_cell(&Value::Float(12.3456789)),
            "12.3456789"
        );
        assert_eq!(
            render_value_csv_cell(&Value::Decimal(Decimal::from_str("12.50").unwrap())),
            "12.50"
        );
        assert_eq!(
            render_value_csv_cell(&Value::Bytes(vec![0xde, 0xad, 0x0f])),
            "dead0f"
        );
        assert_eq!(
            render_value_csv_cell(&Value::List(vec![Value::Int(1), Value::String("a".into())])),
            r#"[1,"a"]"#
        );
        assert_eq!(
            render_value_csv_cell(&Value::Map(vec![
                ("k".into(), Value::Bool(true)),
                (
                    "p".into(),
                    Value::Decimal(Decimal::from_str("1.50").unwrap())
                ),
            ])),
            r#"{"k":true,"p":1.50}"#
        );
        assert_eq!(
            render_value_csv_cell(&Value::Ref("User".into(), Box::new(Value::Int(42)))),
            "42"
        );
        assert_eq!(render_value_csv_cell(&Value::Null), "");
    }
}
