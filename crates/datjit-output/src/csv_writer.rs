use std::io::Write;

use datjit_core::error::DatjitError;
use datjit_core::model::DdlDocument;
use datjit_core::ports::generator::{EntityData, GeneratedDataSet};
use datjit_core::ports::{OutputWriter, WriteOptions};

use crate::encode::{render_value_csv_cell, resolve_entity_order, resolve_field_order};

pub struct CsvWriter;

impl CsvWriter {
    pub fn new() -> Self {
        Self
    }
}

impl Default for CsvWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl OutputWriter for CsvWriter {
    fn format(&self) -> &'static str {
        "csv"
    }

    fn write_with_options(
        &self,
        data: &GeneratedDataSet,
        doc: Option<&DdlDocument>,
        dest: &mut dyn Write,
        opts: &WriteOptions,
    ) -> Result<(), DatjitError> {
        let order = resolve_entity_order(data, doc, opts.entity_filter.as_deref())?;
        for (i, entity_name) in order.iter().enumerate() {
            if i > 0 {
                dest.write_all(b"\n")
                    .map_err(|e| DatjitError::Output(e.to_string()))?;
            }
            if let Some(entity_data) = data.entities.get(*entity_name) {
                let columns = resolve_field_order(entity_data, doc, entity_name);
                write_entity_csv(entity_data, &columns, dest)?;
            }
        }
        Ok(())
    }
}

fn write_entity_csv(
    entity_data: &EntityData,
    columns: &[&str],
    dest: &mut dyn Write,
) -> Result<(), DatjitError> {
    let mut wtr = csv::WriterBuilder::new()
        .terminator(csv::Terminator::Any(b'\n'))
        .from_writer(dest);

    wtr.write_record(columns)
        .map_err(|e| DatjitError::Output(e.to_string()))?;

    for row in &entity_data.rows {
        let record: Vec<String> = columns
            .iter()
            .map(|col| row.get(*col).map(render_value_csv_cell).unwrap_or_default())
            .collect();
        wtr.write_record(&record)
            .map_err(|e| DatjitError::Output(e.to_string()))?;
    }

    wtr.flush()
        .map_err(|e| DatjitError::Output(e.to_string()))?;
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
        let mut entity = EntityData::new("User", vec!["id".into(), "name".into(), "age".into()]);

        let mut row1 = IndexMap::new();
        row1.insert("id".into(), Value::Int(1));
        row1.insert("name".into(), Value::String("Alice".into()));
        row1.insert("age".into(), Value::Int(30));
        entity.rows.push(row1);

        let mut row2 = IndexMap::new();
        row2.insert("id".into(), Value::Int(2));
        row2.insert("name".into(), Value::String("Bob".into()));
        row2.insert("age".into(), Value::Null);
        entity.rows.push(row2);

        dataset.entities.insert("User".into(), entity);
        dataset
    }

    #[test]
    fn test_csv_output_headers_and_rows() {
        let dataset = sample_dataset();
        let writer = CsvWriter::new();
        assert_eq!(writer.format(), "csv");
        let mut buf = Vec::new();
        writer.write(&dataset, &mut buf).unwrap();

        let output = String::from_utf8(buf).unwrap();
        assert!(!output.contains("\r\n"), "CSV must use LF line endings");
        let lines: Vec<&str> = output.trim().lines().collect();
        assert_eq!(lines[0], "id,name,age");
        assert_eq!(lines[1], "1,Alice,30");
    }

    #[test]
    fn test_csv_null_as_empty() {
        let dataset = sample_dataset();
        let writer = CsvWriter::new();
        let mut buf = Vec::new();
        writer.write(&dataset, &mut buf).unwrap();

        let output = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = output.trim().lines().collect();
        assert_eq!(lines[2], "2,Bob,");
    }

    #[test]
    fn test_csv_write_entity() {
        let dataset = sample_dataset();
        let writer = CsvWriter::new();
        let mut buf = Vec::new();
        writer.write_entity("User", &dataset, &mut buf).unwrap();

        let output = String::from_utf8(buf).unwrap();
        assert!(output.starts_with("id,name,age"));
    }

    #[test]
    fn test_csv_full_precision_float_decimal_and_json_compounds() {
        let mut dataset = GeneratedDataSet::new();
        let mut entity = EntityData::new(
            "Metric",
            vec!["lat".into(), "price".into(), "tags".into(), "meta".into()],
        );
        let mut row = IndexMap::new();
        row.insert("lat".into(), Value::Float(37.7749295));
        row.insert(
            "price".into(),
            Value::Decimal(Decimal::from_str("19.90").unwrap()),
        );
        row.insert(
            "tags".into(),
            Value::List(vec![Value::String("a".into()), Value::Int(2)]),
        );
        row.insert(
            "meta".into(),
            Value::Map(vec![("ok".into(), Value::Bool(true))]),
        );
        entity.rows.push(row);
        dataset.entities.insert("Metric".into(), entity);

        let writer = CsvWriter::new();
        let mut buf = Vec::new();
        writer.write(&dataset, &mut buf).unwrap();
        let output = String::from_utf8(buf).unwrap();

        // Parse back with csv::Reader to verify exact cell contents.
        let mut rdr = csv::Reader::from_reader(output.as_bytes());
        let record = rdr.records().next().unwrap().unwrap();
        assert_eq!(&record[0], "37.7749295");
        assert_eq!(&record[1], "19.90");
        assert_eq!(&record[2], r#"["a",2]"#);
        assert_eq!(&record[3], r#"{"ok":true}"#);
    }

    #[test]
    fn test_csv_multi_entity_blank_line_separator() {
        let mut dataset = sample_dataset();
        let mut orders = EntityData::new("Order", vec!["oid".into()]);
        let mut row = IndexMap::new();
        row.insert("oid".into(), Value::Int(99));
        orders.rows.push(row);
        dataset.entities.insert("Order".into(), orders);

        let writer = CsvWriter::new();
        let mut buf = Vec::new();
        writer.write(&dataset, &mut buf).unwrap();
        let output = String::from_utf8(buf).unwrap();

        assert_eq!(output, "id,name,age\n1,Alice,30\n2,Bob,\n\noid\n99\n");
    }
}
