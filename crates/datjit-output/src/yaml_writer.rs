use std::fmt::Write as _;
use std::io::Write;

use datjit_core::error::DatjitError;
use datjit_core::model::DdlDocument;
use datjit_core::ports::generator::{EntityData, GeneratedDataSet};
use datjit_core::ports::{OutputWriter, WriteOptions};
use datjit_core::value::Value;

use crate::encode::{hex_encode, resolve_entity_order, resolve_field_order};

pub struct YamlWriter;

impl YamlWriter {
    pub fn new() -> Self {
        Self
    }
}

impl Default for YamlWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl OutputWriter for YamlWriter {
    fn format(&self) -> &'static str {
        "yaml"
    }

    fn write_with_options(
        &self,
        data: &GeneratedDataSet,
        doc: Option<&DdlDocument>,
        dest: &mut dyn Write,
        opts: &WriteOptions,
    ) -> Result<(), DatjitError> {
        let order = resolve_entity_order(data, doc, opts.entity_filter.as_deref())?;
        let mut out = String::new();

        if opts.standalone_entity {
            let entity_name = order
                .first()
                .copied()
                .ok_or_else(|| DatjitError::Output("no entity selected for YAML output".into()))?;
            let entity_data = data
                .entities
                .get(entity_name)
                .ok_or_else(|| DatjitError::Output(format!("entity not found: {entity_name}")))?;
            let columns = resolve_field_order(entity_data, doc, entity_name);
            write_entity_rows_yaml(&mut out, entity_data, &columns, 0);
        } else if order.is_empty() {
            out.push_str("{}\n");
        } else {
            for entity_name in order {
                if let Some(entity_data) = data.entities.get(entity_name) {
                    let columns = resolve_field_order(entity_data, doc, entity_name);
                    let key = format_yaml_key(entity_name);
                    if entity_data.rows.is_empty() {
                        let _ = writeln!(&mut out, "{key}: []");
                    } else {
                        let _ = writeln!(&mut out, "{key}:");
                        write_entity_rows_yaml(&mut out, entity_data, &columns, 2);
                    }
                }
            }
        }

        dest.write_all(out.as_bytes())
            .map_err(|e| DatjitError::Output(e.to_string()))?;
        Ok(())
    }
}

fn write_entity_rows_yaml(
    out: &mut String,
    entity_data: &EntityData,
    columns: &[&str],
    indent: usize,
) {
    if entity_data.rows.is_empty() {
        let _ = writeln!(out, "{}[]", " ".repeat(indent));
        return;
    }

    for row in &entity_data.rows {
        let present: Vec<(&str, &Value)> = columns
            .iter()
            .filter_map(|&col| row.get(col).map(|v| (col, v)))
            .collect();
        write_row_mapping_in_seq(out, &present, indent);
    }
}

fn write_row_mapping_in_seq(out: &mut String, pairs: &[(&str, &Value)], indent: usize) {
    let pad = " ".repeat(indent);
    if pairs.is_empty() {
        let _ = writeln!(out, "{pad}- {{}}");
        return;
    }
    let child_indent = indent + 2;
    for (idx, (k, v)) in pairs.iter().enumerate() {
        let prefix = if idx == 0 {
            format!("{pad}- ")
        } else {
            " ".repeat(child_indent)
        };
        write_kv_entry(out, &prefix, k, v, child_indent);
    }
}

fn write_kv_entry(out: &mut String, prefix: &str, key: &str, value: &Value, key_indent: usize) {
    let key_str = format_yaml_key(key);
    match value.unwrap_ref() {
        Value::List(items) | Value::Tuple(items) => {
            if items.is_empty() {
                let _ = writeln!(out, "{prefix}{key_str}: []");
            } else {
                let _ = writeln!(out, "{prefix}{key_str}:");
                write_yaml_sequence(out, items, key_indent + 2);
            }
        }
        Value::Map(pairs) => {
            if pairs.is_empty() {
                let _ = writeln!(out, "{prefix}{key_str}: {{}}");
            } else {
                let _ = writeln!(out, "{prefix}{key_str}:");
                write_yaml_mapping(out, pairs, key_indent + 2);
            }
        }
        scalar => {
            let _ = writeln!(out, "{prefix}{key_str}: {}", format_yaml_scalar(scalar));
        }
    }
}

fn write_yaml_sequence(out: &mut String, items: &[Value], indent: usize) {
    let pad = " ".repeat(indent);
    for item in items {
        match item.unwrap_ref() {
            Value::List(nested) | Value::Tuple(nested) => {
                if nested.is_empty() {
                    let _ = writeln!(out, "{pad}- []");
                } else {
                    let _ = writeln!(out, "{pad}-");
                    write_yaml_sequence(out, nested, indent + 2);
                }
            }
            Value::Map(pairs) => {
                let borrowed: Vec<(&str, &Value)> =
                    pairs.iter().map(|(k, v)| (k.as_str(), v)).collect();
                write_row_mapping_in_seq(out, &borrowed, indent);
            }
            scalar => {
                let _ = writeln!(out, "{pad}- {}", format_yaml_scalar(scalar));
            }
        }
    }
}

fn write_yaml_mapping(out: &mut String, pairs: &[(String, Value)], indent: usize) {
    let pad = " ".repeat(indent);
    for (k, v) in pairs {
        write_kv_entry(out, &pad, k, v, indent);
    }
}

fn format_yaml_key(key: &str) -> String {
    if yaml_needs_quoting(key) {
        quote_yaml_string(key)
    } else {
        key.to_string()
    }
}

fn format_yaml_scalar(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Value::Int(n) => n.to_string(),
        // YAML can represent non-finite floats, so they are kept here although CSV, JSON
        // and SQL have to write them as empty or null.
        Value::Float(f) => {
            if f.is_nan() {
                ".nan".to_string()
            } else if f.is_infinite() {
                if f.is_sign_positive() {
                    ".inf".to_string()
                } else {
                    "-.inf".to_string()
                }
            } else {
                // Without a fraction `5` would load as an integer. An exponent form is no
                // alternative: YAML 1.1 reads `1e308` as a string.
                let s = f.to_string();
                if s.contains('.') {
                    s
                } else {
                    s + ".0"
                }
            }
        }
        // Emit Decimal verbatim as a bare YAML numeric scalar so exact scale is preserved
        // without IEEE 754 float rounding.
        Value::Decimal(d) => d.to_string(),
        Value::String(s) | Value::Duration(s) | Value::Uuid(s) => {
            if yaml_needs_quoting(s) {
                quote_yaml_string(s)
            } else {
                s.clone()
            }
        }
        // Always quote ISO date/time strings so YAML 1.1/1.2 loaders never coerce them.
        Value::DateTime(s) | Value::Date(s) | Value::Time(s) => quote_yaml_string(s),
        Value::Bytes(b) => {
            let hex = hex_encode(b);
            if yaml_needs_quoting(&hex) {
                quote_yaml_string(&hex)
            } else {
                hex
            }
        }
        Value::Ref(_, pk) => format_yaml_scalar(pk),
        // Containers are handled by the block emitter above; included for exhaustiveness.
        Value::List(_) | Value::Map(_) | Value::Tuple(_) => "null".to_string(),
    }
}

/// Report whether a string must be double-quoted in YAML to prevent silent
/// type coercion (YAML 1.1/1.2 booleans, nulls, numbers, dates, leading/trailing
/// whitespace, or YAML indicator syntax).
///
/// Everything starting with a digit, `+` or `.` is quoted rather than matched against
/// number and date grammars, because YAML 1.1 loaders also retype `1_000`, `2024-07-29`
/// and `+0b1`.
pub fn yaml_needs_quoting(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    let trimmed = s.trim();
    if trimmed != s {
        return true;
    }

    match trimmed.to_ascii_lowercase().as_str() {
        "true" | "false" | "null" | "~" | "yes" | "no" | "on" | "off" | "y" | "n" | ".inf"
        | "+.inf" | "-.inf" | ".nan" | "inf" | "infinity" | "nan" | "---" | "..." => return true,
        _ => {}
    }

    // Leading YAML indicators, number and date starts, and the YAML 1.1 `=` and `<<` tags.
    if let Some(first) = s.chars().next() {
        if matches!(
            first,
            '0'..='9'
                | '+'
                | '.'
                | '='
                | '<'
                | '!'
                | '&'
                | '*'
                | '-'
                | '?'
                | ':'
                | '|'
                | '>'
                | '\''
                | '"'
                | '%'
                | '@'
                | '`'
                | '#'
                | ','
                | '['
                | ']'
                | '{'
                | '}'
        ) {
            return true;
        }
    }

    // Mapping/comment/flow indicators, Unicode line/paragraph separators, or control chars.
    s.chars().any(|c| {
        matches!(
            c,
            ':' | '#' | '\n' | '\r' | '\t' | '[' | ']' | '{' | '}' | ',' | '\u{2028}' | '\u{2029}'
        ) || c.is_control()
    })
}

fn quote_yaml_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c if c.is_control() => {
                let _ = write!(&mut out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use datjit_core::ports::generator::EntityData;
    use indexmap::IndexMap;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    fn sample_dataset() -> GeneratedDataSet {
        let mut dataset = GeneratedDataSet::new();
        let mut entity = EntityData::new("User", vec!["id".into(), "name".into(), "active".into()]);

        let mut row1 = IndexMap::new();
        row1.insert("id".into(), Value::Int(1));
        row1.insert("name".into(), Value::String("Alice".into()));
        row1.insert("active".into(), Value::Bool(true));
        entity.rows.push(row1);

        let mut row2 = IndexMap::new();
        row2.insert("id".into(), Value::Int(2));
        row2.insert("name".into(), Value::Null);
        row2.insert("active".into(), Value::Bool(false));
        entity.rows.push(row2);

        dataset.entities.insert("User".into(), entity);
        dataset
    }

    #[test]
    fn test_yaml_output_structure() {
        let dataset = sample_dataset();
        let writer = YamlWriter::new();
        assert_eq!(writer.format(), "yaml");
        let mut buf = Vec::new();
        writer.write(&dataset, &mut buf).unwrap();

        let output = String::from_utf8(buf).unwrap();
        assert!(output.contains("User:"));
        assert!(output.contains("name: Alice"));
        assert!(output.contains("active: true"));

        // Must round-trip cleanly via serde_yaml.
        let parsed: serde_yaml::Value = serde_yaml::from_str(&output).unwrap();
        assert_eq!(parsed["User"][0]["name"].as_str(), Some("Alice"));
        assert_eq!(parsed["User"][0]["active"].as_bool(), Some(true));
    }

    #[test]
    fn test_yaml_null_handling() {
        let dataset = sample_dataset();
        let writer = YamlWriter::new();
        let mut buf = Vec::new();
        writer.write(&dataset, &mut buf).unwrap();

        let output = String::from_utf8(buf).unwrap();
        assert!(output.contains("name: null") || output.contains("name: ~"));
    }

    #[test]
    fn test_yaml_floats_stay_floats() {
        for (value, expected) in [
            (5.0, "5.0"),
            (-0.0, "-0.0"),
            (0.25, "0.25"),
            (f64::NAN, ".nan"),
            (f64::INFINITY, ".inf"),
            (f64::NEG_INFINITY, "-.inf"),
        ] {
            assert_eq!(format_yaml_scalar(&Value::Float(value)), expected);
        }
        let max = format_yaml_scalar(&Value::Float(f64::MAX));
        assert!(max.ends_with(".0") && !max.contains('e'), "{max}");
        assert_eq!(max.parse::<f64>().unwrap(), f64::MAX);
    }

    #[test]
    fn test_yaml_write_entity() {
        let dataset = sample_dataset();
        let writer = YamlWriter::new();
        let mut buf = Vec::new();
        writer.write_entity("User", &dataset, &mut buf).unwrap();

        let output = String::from_utf8(buf).unwrap();
        assert!(output.contains("name: Alice"));
        assert!(!output.contains("User:"));
    }

    #[test]
    fn test_yaml_needs_quoting_and_roundtrip_no_coercion() {
        for risky in [
            "",
            "true",
            "TRUE",
            "False",
            "null",
            "NULL",
            "~",
            "yes",
            "YES",
            "no",
            "No",
            "on",
            "OFF",
            "---",
            "...",
            "a\u{2028}b",
            "a\u{2029}b",
            " leading",
            "trailing ",
            "-dash",
            ":colon",
            "a: b",
            "123",
            "02101",
            "3.14",
            "line1\nline2",
            "2024-07-29",
            "1_000",
            "+0b1",
            "-0x1F",
            ".5",
            "=",
            "<<",
            "nan",
            "Infinity",
        ] {
            assert!(
                yaml_needs_quoting(risky),
                "expected {risky:?} to require quoting"
            );
        }
        assert!(!yaml_needs_quoting("Alice"));
        assert!(!yaml_needs_quoting("hello world"));

        let mut dataset = GeneratedDataSet::new();
        let mut entity = EntityData::new(
            "Edge",
            vec![
                "s_yes".into(),
                "s_null".into(),
                "s_empty".into(),
                "s_zip".into(),
                "s_doc_start".into(),
                "s_doc_end".into(),
                "s_ls_ps".into(),
                "price".into(),
                "tags".into(),
            ],
        );
        let mut row = IndexMap::new();
        row.insert("s_yes".into(), Value::String("yes".into()));
        row.insert("s_null".into(), Value::String("NULL".into()));
        row.insert("s_empty".into(), Value::String(String::new()));
        row.insert("s_zip".into(), Value::String("02101".into()));
        row.insert("s_doc_start".into(), Value::String("---".into()));
        row.insert("s_doc_end".into(), Value::String("...".into()));
        row.insert(
            "s_ls_ps".into(),
            Value::String("a\u{2028}b\u{2029}c".into()),
        );
        row.insert(
            "price".into(),
            Value::Decimal(Decimal::from_str("19.90").unwrap()),
        );
        row.insert(
            "tags".into(),
            Value::List(vec![Value::String("on".into()), Value::Int(7)]),
        );
        entity.rows.push(row);
        dataset.entities.insert("Edge".into(), entity);

        let writer = YamlWriter::new();
        let mut buf = Vec::new();
        writer.write(&dataset, &mut buf).unwrap();
        let output = String::from_utf8(buf).unwrap();

        // Exact decimal scale preserved verbatim.
        assert!(output.contains("price: 19.90\n"), "output:\n{output}");
        assert!(output.contains("s_yes: \"yes\"\n"), "output:\n{output}");
        assert!(output.contains("s_null: \"NULL\"\n"), "output:\n{output}");
        assert!(output.contains("s_empty: \"\"\n"), "output:\n{output}");
        assert!(output.contains("s_zip: \"02101\"\n"), "output:\n{output}");
        assert!(
            output.contains("s_doc_start: \"---\"\n"),
            "output:\n{output}"
        );
        assert!(output.contains("s_doc_end: \"...\"\n"), "output:\n{output}");
        assert!(
            output.contains("s_ls_ps: \"a\\u2028b\\u2029c\"\n"),
            "output:\n{output}"
        );

        // Round-trip via serde_yaml keeps strings as strings!
        let parsed: serde_yaml::Value = serde_yaml::from_str(&output).unwrap();
        assert_eq!(parsed["Edge"][0]["s_yes"].as_str(), Some("yes"));
        assert_eq!(parsed["Edge"][0]["s_null"].as_str(), Some("NULL"));
        assert_eq!(parsed["Edge"][0]["s_empty"].as_str(), Some(""));
        assert_eq!(parsed["Edge"][0]["s_zip"].as_str(), Some("02101"));
        assert_eq!(parsed["Edge"][0]["s_doc_start"].as_str(), Some("---"));
        assert_eq!(parsed["Edge"][0]["s_doc_end"].as_str(), Some("..."));
        assert_eq!(
            parsed["Edge"][0]["s_ls_ps"].as_str(),
            Some("a\u{2028}b\u{2029}c")
        );
        assert_eq!(parsed["Edge"][0]["tags"][0].as_str(), Some("on"));
        assert_eq!(parsed["Edge"][0]["tags"][1].as_i64(), Some(7));
    }
}
