//! Dedicated SRP parser for entity `_indexes:` YAML blocks.

use serde_yaml::Value as YamlValue;

use datjit_core::error::DatjitError;
use datjit_core::model::{Index, IndexSource};

/// Parse an entity's `_indexes:` YAML mapping into manual [`Index`] definitions.
///
/// Allowed keys per index specification: `fields`, `unique`, `where`, `method`.
/// Unknown keys are rejected with a descriptive parse error.
pub fn parse_indexes(entity_name: &str, value: &YamlValue) -> Result<Vec<Index>, DatjitError> {
    let mapping = value.as_mapping().ok_or_else(|| {
        DatjitError::parse(
            format!("entities.{entity_name}._indexes"),
            "expected mapping",
        )
    })?;

    let mut indexes = Vec::with_capacity(mapping.len());

    for (k, v) in mapping {
        let idx_name = k.as_str().ok_or_else(|| {
            DatjitError::parse(
                format!("entities.{entity_name}._indexes"),
                "index name must be a string",
            )
        })?;

        let spec = v.as_mapping().ok_or_else(|| {
            DatjitError::parse(
                format!("entities.{entity_name}._indexes.{idx_name}"),
                format!("entity {entity_name} index '{idx_name}': expected mapping"),
            )
        })?;

        let mut fields = Vec::new();
        let mut unique = false;
        let mut where_clause = None;
        let mut method = None;

        for (sk, sv) in spec {
            let key = sk.as_str().ok_or_else(|| {
                DatjitError::parse(
                    format!("entities.{entity_name}._indexes.{idx_name}"),
                    "index spec key must be a string",
                )
            })?;

            match key {
                "fields" => {
                    let seq = sv.as_sequence().ok_or_else(|| {
                        DatjitError::parse(
                            format!("entities.{entity_name}._indexes.{idx_name}"),
                            format!(
                                "entity {entity_name} index '{idx_name}': 'fields' must be a list"
                            ),
                        )
                    })?;
                    for item in seq {
                        let fname = item.as_str().ok_or_else(|| {
                            DatjitError::parse(
                                format!("entities.{entity_name}._indexes.{idx_name}"),
                                format!(
                                    "entity {entity_name} index '{idx_name}': field name must be a string"
                                ),
                            )
                        })?;
                        fields.push(fname.to_string());
                    }
                }
                "unique" => {
                    unique = sv.as_bool().ok_or_else(|| {
                        DatjitError::parse(
                            format!("entities.{entity_name}._indexes.{idx_name}"),
                            format!(
                                "entity {entity_name} index '{idx_name}': 'unique' must be a boolean"
                            ),
                        )
                    })?;
                }
                "where" => {
                    let w = sv.as_str().ok_or_else(|| {
                        DatjitError::parse(
                            format!("entities.{entity_name}._indexes.{idx_name}"),
                            format!(
                                "entity {entity_name} index '{idx_name}': 'where' must be a string"
                            ),
                        )
                    })?;
                    where_clause = Some(w.to_string());
                }
                "method" => {
                    let m = sv.as_str().ok_or_else(|| {
                        DatjitError::parse(
                            format!("entities.{entity_name}._indexes.{idx_name}"),
                            format!(
                                "entity {entity_name} index '{idx_name}': 'method' must be a string"
                            ),
                        )
                    })?;
                    method = Some(m.to_string());
                }
                unknown => {
                    return Err(DatjitError::parse(
                        format!("entities.{entity_name}._indexes.{idx_name}"),
                        format!(
                            "entity {entity_name} index '{idx_name}': unknown key '{unknown}' (allowed: fields, unique, where, method)"
                        ),
                    ));
                }
            }
        }

        indexes.push(Index {
            name: idx_name.to_string(),
            fields,
            unique,
            where_clause,
            method,
            source: IndexSource::Manual,
        });
    }

    Ok(indexes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_valid_indexes() {
        let yaml: YamlValue = serde_yaml::from_str(
            r#"
by_email:
  fields: [email]
  unique: true
by_org_recent:
  fields: [org, created_at]
  where: "deleted_at IS NULL"
  method: btree
"#,
        )
        .unwrap();

        let idxs = parse_indexes("User", &yaml).unwrap();
        assert_eq!(idxs.len(), 2);
        assert_eq!(idxs[0].name, "by_email");
        assert_eq!(idxs[0].fields, vec!["email"]);
        assert!(idxs[0].unique);
        assert_eq!(idxs[0].source, IndexSource::Manual);

        assert_eq!(idxs[1].name, "by_org_recent");
        assert_eq!(idxs[1].fields, vec!["org", "created_at"]);
        assert!(!idxs[1].unique);
        assert_eq!(idxs[1].where_clause.as_deref(), Some("deleted_at IS NULL"));
        assert_eq!(idxs[1].method.as_deref(), Some("btree"));
        assert_eq!(idxs[1].source, IndexSource::Manual);
    }

    #[test]
    fn test_reject_unknown_index_key() {
        let yaml: YamlValue = serde_yaml::from_str(
            r#"
bad:
  fields: [email]
  bogus_key: 123
"#,
        )
        .unwrap();

        let err = parse_indexes("User", &yaml).unwrap_err();
        assert!(err.to_string().contains("unknown key 'bogus_key'"));
    }
}
