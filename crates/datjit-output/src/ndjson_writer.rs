use std::io::Write;

use datjit_core::error::DatjitError;
use datjit_core::model::DdlDocument;
use datjit_core::ports::generator::{EntityData, GeneratedDataSet};
use datjit_core::ports::{OutputWriter, WriteOptions};

use crate::encode::{resolve_entity_order, resolve_field_order, OrderedJsonRow};

pub struct NdJsonWriter;

impl NdJsonWriter {
    pub fn new() -> Self {
        Self
    }
}

impl Default for NdJsonWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl OutputWriter for NdJsonWriter {
    fn format(&self) -> &'static str {
        "ndjson"
    }

    fn write_with_options(
        &self,
        data: &GeneratedDataSet,
        doc: Option<&DdlDocument>,
        dest: &mut dyn Write,
        opts: &WriteOptions,
    ) -> Result<(), DatjitError> {
        let order = resolve_entity_order(data, doc, opts.entity_filter.as_deref())?;
        for entity_name in order {
            if let Some(entity_data) = data.entities.get(entity_name) {
                let columns = resolve_field_order(entity_data, doc, entity_name);
                write_entity_ndjson(entity_data, &columns, dest)?;
            }
        }
        Ok(())
    }
}

fn write_entity_ndjson(
    entity_data: &EntityData,
    columns: &[&str],
    dest: &mut dyn Write,
) -> Result<(), DatjitError> {
    for row in &entity_data.rows {
        let payload = OrderedJsonRow { columns, row };
        let line =
            serde_json::to_string(&payload).map_err(|e| DatjitError::Output(e.to_string()))?;
        dest.write_all(line.as_bytes())
            .map_err(|e| DatjitError::Output(e.to_string()))?;
        dest.write_all(b"\n")
            .map_err(|e| DatjitError::Output(e.to_string()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use datjit_core::ports::generator::EntityData;
    use datjit_core::value::Value;
    use indexmap::IndexMap;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    fn sample_dataset() -> GeneratedDataSet {
        let mut dataset = GeneratedDataSet::new();
        let mut entity = EntityData::new("User", vec!["id".into(), "name".into()]);

        let mut row1 = IndexMap::new();
        row1.insert("id".into(), Value::Int(1));
        row1.insert("name".into(), Value::String("Alice".into()));
        entity.rows.push(row1);

        let mut row2 = IndexMap::new();
        row2.insert("id".into(), Value::Int(2));
        row2.insert("name".into(), Value::String("Bob".into()));
        entity.rows.push(row2);

        dataset.entities.insert("User".into(), entity);
        dataset
    }

    #[test]
    fn test_ndjson_one_line_per_row() {
        let dataset = sample_dataset();
        let writer = NdJsonWriter::new();
        assert_eq!(writer.format(), "ndjson");
        let mut buf = Vec::new();
        writer.write(&dataset, &mut buf).unwrap();

        let output = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = output.trim().lines().collect();
        assert_eq!(lines.len(), 2);

        let parsed: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(parsed["name"], "Alice");
    }

    #[test]
    fn test_ndjson_no_pretty_printing() {
        let dataset = sample_dataset();
        let writer = NdJsonWriter::new();
        let mut buf = Vec::new();
        writer.write(&dataset, &mut buf).unwrap();

        let output = String::from_utf8(buf).unwrap();
        for line in output.trim().lines() {
            assert!(!line.starts_with(' '));
            assert!(!line.contains('\n'));
        }
    }

    #[test]
    fn test_ndjson_write_entity() {
        let dataset = sample_dataset();
        let writer = NdJsonWriter::new();
        let mut buf = Vec::new();
        writer.write_entity("User", &dataset, &mut buf).unwrap();

        let output = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = output.trim().lines().collect();
        assert_eq!(lines.len(), 2);
    }

    #[test]
    fn test_ndjson_preserves_field_order_and_exact_decimal() {
        let mut dataset = GeneratedDataSet::new();
        let mut entity = EntityData::new("Item", vec!["z_key".into(), "price".into()]);
        let mut row = IndexMap::new();
        row.insert("z_key".into(), Value::Int(9));
        row.insert(
            "price".into(),
            Value::Decimal(Decimal::from_str("42.50").unwrap()),
        );
        entity.rows.push(row);
        dataset.entities.insert("Item".into(), entity);

        let writer = NdJsonWriter::new();
        let mut buf = Vec::new();
        writer.write(&dataset, &mut buf).unwrap();

        let output = String::from_utf8(buf).unwrap();
        assert_eq!(output.trim(), r#"{"z_key":9,"price":42.50}"#);
    }
}
