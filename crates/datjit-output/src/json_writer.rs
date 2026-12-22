use std::io::Write;

use datjit_core::error::DatjitError;
use datjit_core::model::DdlDocument;
use datjit_core::ports::generator::GeneratedDataSet;
use datjit_core::ports::{OutputWriter, WriteOptions};

use crate::encode::{
    option_or_builder, resolve_entity_order, resolve_field_order, OrderedJsonDataset,
    OrderedJsonRows,
};

pub struct JsonWriter {
    pub pretty: bool,
}

impl JsonWriter {
    pub fn new(pretty: bool) -> Self {
        Self { pretty }
    }

    fn default_options(&self) -> WriteOptions {
        WriteOptions {
            pretty: self.pretty,
            ..WriteOptions::default()
        }
    }
}

impl Default for JsonWriter {
    fn default() -> Self {
        Self { pretty: true }
    }
}

impl OutputWriter for JsonWriter {
    fn format(&self) -> &'static str {
        "json"
    }

    fn write_with_options(
        &self,
        data: &GeneratedDataSet,
        doc: Option<&DdlDocument>,
        dest: &mut dyn Write,
        opts: &WriteOptions,
    ) -> Result<(), DatjitError> {
        let order = resolve_entity_order(data, doc, opts.entity_filter.as_deref())?;
        let pretty = option_or_builder(opts.pretty, WriteOptions::default().pretty, self.pretty);

        let output =
            if opts.standalone_entity {
                let entity_name = order.first().copied().ok_or_else(|| {
                    DatjitError::Output("no entity selected for JSON output".into())
                })?;
                let entity_data = data.entities.get(entity_name).ok_or_else(|| {
                    DatjitError::Output(format!("entity not found: {entity_name}"))
                })?;
                let columns = resolve_field_order(entity_data, doc, entity_name);
                let payload = OrderedJsonRows {
                    columns,
                    rows: &entity_data.rows,
                };
                serialize_json(&payload, pretty)?
            } else {
                let mut entities = Vec::with_capacity(order.len());
                for entity_name in order {
                    if let Some(entity_data) = data.entities.get(entity_name) {
                        let columns = resolve_field_order(entity_data, doc, entity_name);
                        entities.push((
                            entity_name,
                            OrderedJsonRows {
                                columns,
                                rows: &entity_data.rows,
                            },
                        ));
                    }
                }
                let payload = OrderedJsonDataset { entities };
                serialize_json(&payload, pretty)?
            };

        dest.write_all(output.as_bytes())
            .map_err(|e| DatjitError::Output(e.to_string()))?;
        dest.write_all(b"\n")
            .map_err(|e| DatjitError::Output(e.to_string()))?;

        Ok(())
    }

    fn write(&self, data: &GeneratedDataSet, dest: &mut dyn Write) -> Result<(), DatjitError> {
        self.write_with_options(data, None, dest, &self.default_options())
    }

    fn write_entity(
        &self,
        entity_name: &str,
        data: &GeneratedDataSet,
        dest: &mut dyn Write,
    ) -> Result<(), DatjitError> {
        let opts = WriteOptions {
            entity_filter: Some(entity_name.to_string()),
            standalone_entity: true,
            ..self.default_options()
        };
        self.write_with_options(data, None, dest, &opts)
    }
}

fn serialize_json<T: serde::Serialize>(value: &T, pretty: bool) -> Result<String, DatjitError> {
    if pretty {
        serde_json::to_string_pretty(value)
    } else {
        serde_json::to_string(value)
    }
    .map_err(|e| DatjitError::Output(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::render_value_json_text;
    use datjit_core::ports::generator::EntityData;
    use datjit_core::value::Value;
    use indexmap::IndexMap;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    fn sample_dataset() -> GeneratedDataSet {
        let mut dataset = GeneratedDataSet::new();

        let mut entity = EntityData::new("User", vec!["id".into(), "name".into(), "active".into()]);
        let mut row = IndexMap::new();
        row.insert("id".into(), Value::Uuid("abc-123".into()));
        row.insert("name".into(), Value::String("Alice".into()));
        row.insert("active".into(), Value::Bool(true));
        entity.rows.push(row);

        let mut row2 = IndexMap::new();
        row2.insert("id".into(), Value::Uuid("def-456".into()));
        row2.insert("name".into(), Value::String("Bob".into()));
        row2.insert("active".into(), Value::Bool(false));
        entity.rows.push(row2);

        dataset.entities.insert("User".into(), entity);
        dataset
    }

    #[test]
    fn test_json_output() {
        let dataset = sample_dataset();
        let writer = JsonWriter::new(false);
        assert_eq!(writer.format(), "json");
        let mut buf = Vec::new();
        writer.write(&dataset, &mut buf).unwrap();

        let output = String::from_utf8(buf).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();

        assert!(parsed["User"].is_array());
        assert_eq!(parsed["User"].as_array().unwrap().len(), 2);
        assert_eq!(parsed["User"][0]["name"], "Alice");
        assert_eq!(parsed["User"][1]["active"], false);
    }

    #[test]
    fn test_json_pretty() {
        let dataset = sample_dataset();
        let writer = JsonWriter::new(true);
        let mut buf = Vec::new();
        writer.write(&dataset, &mut buf).unwrap();

        let output = String::from_utf8(buf).unwrap();
        assert!(output.contains('\n'));
        assert!(output.contains("  "));
    }

    #[test]
    fn test_write_entity() {
        let dataset = sample_dataset();
        let writer = JsonWriter::new(false);
        let mut buf = Vec::new();
        writer.write_entity("User", &dataset, &mut buf).unwrap();

        let output = String::from_utf8(buf).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert!(parsed.is_array());
        assert_eq!(parsed.as_array().unwrap().len(), 2);
    }

    #[test]
    fn test_builder_pretty_applies_through_write_with_options() {
        let dataset = sample_dataset();
        let render = |writer: JsonWriter, opts: &WriteOptions| {
            let mut buf = Vec::new();
            writer
                .write_with_options(&dataset, None, &mut buf, opts)
                .unwrap();
            String::from_utf8(buf).unwrap()
        };
        let unset = WriteOptions::default();
        let compact = WriteOptions {
            pretty: false,
            ..WriteOptions::default()
        };
        assert_eq!(render(JsonWriter::new(false), &unset).lines().count(), 1);
        assert!(render(JsonWriter::new(true), &unset).lines().count() > 1);
        assert_eq!(render(JsonWriter::new(true), &compact).lines().count(), 1);
    }

    #[test]
    fn test_json_value_unwraps_refs_and_null() {
        let val = Value::Ref("User".into(), Box::new(Value::Uuid("abc".into())));
        assert_eq!(render_value_json_text(&val), "\"abc\"");
        assert_eq!(render_value_json_text(&Value::Null), "null");
    }

    #[test]
    fn test_json_preserves_entity_and_field_order() {
        let mut dataset = GeneratedDataSet::new();

        let mut z_entity = EntityData::new("Zeta", vec!["z_col".into(), "a_col".into()]);
        let mut z_row = IndexMap::new();
        z_row.insert("z_col".into(), Value::Int(1));
        z_row.insert("a_col".into(), Value::Int(2));
        z_entity.rows.push(z_row);

        let mut a_entity = EntityData::new("Alpha", vec!["m_col".into(), "b_col".into()]);
        let mut a_row = IndexMap::new();
        a_row.insert("m_col".into(), Value::String("x".into()));
        a_row.insert("b_col".into(), Value::String("y".into()));
        a_entity.rows.push(a_row);

        dataset.entities.insert("Zeta".into(), z_entity);
        dataset.entities.insert("Alpha".into(), a_entity);

        let writer = JsonWriter::new(false);
        let mut buf = Vec::new();
        writer.write(&dataset, &mut buf).unwrap();

        let output = String::from_utf8(buf).unwrap();
        assert_eq!(
            output.trim(),
            r#"{"Zeta":[{"z_col":1,"a_col":2}],"Alpha":[{"m_col":"x","b_col":"y"}]}"#
        );
    }

    #[test]
    fn test_json_verbatim_decimal_and_entity_filter() {
        let mut dataset = GeneratedDataSet::new();
        let mut orders = EntityData::new("Order", vec!["id".into(), "total".into(), "raw".into()]);
        let mut row = IndexMap::new();
        row.insert("id".into(), Value::Int(1));
        row.insert(
            "total".into(),
            Value::Decimal(Decimal::from_str("19.90").unwrap()),
        );
        row.insert("raw".into(), Value::Bytes(vec![0x0a, 0xff]));
        orders.rows.push(row);
        dataset.entities.insert("Order".into(), orders);

        let mut other = EntityData::new("Other", vec!["x".into()]);
        let mut orow = IndexMap::new();
        orow.insert("x".into(), Value::Int(9));
        other.rows.push(orow);
        dataset.entities.insert("Other".into(), other);

        let writer = JsonWriter::default();
        let mut buf = Vec::new();
        let opts = WriteOptions {
            pretty: false,
            entity_filter: Some("Order".into()),
            standalone_entity: false,
            ..WriteOptions::default()
        };
        writer
            .write_with_options(&dataset, None, &mut buf, &opts)
            .unwrap();
        let output = String::from_utf8(buf).unwrap();
        assert_eq!(
            output.trim(),
            r#"{"Order":[{"id":1,"total":19.90,"raw":"0aff"}]}"#
        );
    }
}
