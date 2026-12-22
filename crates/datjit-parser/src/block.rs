//! Typed access to one YAML mapping whose keys are known in advance.

use indexmap::IndexMap;
use serde_yaml::{Mapping, Value as YamlValue};

use datjit_core::error::DatjitError;

/// Longest name of an entity, field, enum or the like. Names are repeated in messages, index
/// names and dependency edges, so a huge one would multiply the size of the schema.
const MAX_NAME_BYTES: usize = 1024;

/// A YAML mapping with its location for error messages. A key with a null value reads as
/// absent; a value of the wrong kind is an error, never ignored.
pub(crate) struct Block<'a> {
    mapping: &'a Mapping,
    at: String,
}

impl<'a> Block<'a> {
    /// Open `value` as a mapping that may contain only `allowed` keys, where `x-*` stands for
    /// every key that starts with `x-`.
    pub fn open(
        value: &'a YamlValue,
        at: impl Into<String>,
        allowed: &[&str],
    ) -> Result<Self, DatjitError> {
        let block = Self::open_any(value, at)?;
        for (key, _) in entries(value, &block.at)? {
            let is_extension = key.starts_with("x-") && allowed.contains(&"x-*");
            if !is_extension && !allowed.contains(&key) {
                return Err(block.error(format!(
                    "unknown key '{key}' (allowed: {})",
                    allowed.join(", ")
                )));
            }
        }
        Ok(block)
    }

    /// Open `value` as a mapping whose keys are the caller's to check.
    pub fn open_any(value: &'a YamlValue, at: impl Into<String>) -> Result<Self, DatjitError> {
        let at = at.into();
        match value.as_mapping() {
            Some(mapping) => Ok(Self { mapping, at }),
            None => Err(DatjitError::parse(at, "expected mapping")),
        }
    }

    pub fn at(&self, key: &str) -> String {
        format!("{}.{key}", self.at)
    }

    pub fn error(&self, message: impl Into<String>) -> DatjitError {
        DatjitError::parse(self.at.clone(), message)
    }

    pub fn get(&self, key: &str) -> Option<&'a YamlValue> {
        self.mapping.get(key).filter(|v| !v.is_null())
    }

    /// Whether `key` is present, even with a null value.
    pub fn has(&self, key: &str) -> bool {
        self.mapping.contains_key(key)
    }

    fn read<T>(
        &self,
        key: &str,
        expected: &str,
        read: impl Fn(&YamlValue) -> Option<T>,
    ) -> Result<Option<T>, DatjitError> {
        match self.get(key) {
            None => Ok(None),
            Some(value) => match read(value) {
                Some(read) => Ok(Some(read)),
                None => Err(DatjitError::parse(
                    self.at(key),
                    format!("expected {expected}"),
                )),
            },
        }
    }

    /// Read a string; numbers and booleans are taken as their text.
    pub fn text(&self, key: &str) -> Result<Option<String>, DatjitError> {
        self.read(key, "a string", scalar_text)
    }

    pub fn required_text(&self, key: &str) -> Result<String, DatjitError> {
        self.text(key)?
            .ok_or_else(|| self.error(format!("missing '{key}'")))
    }

    pub fn number(&self, key: &str) -> Result<Option<f64>, DatjitError> {
        self.read(key, "a number", |v| v.as_f64().filter(|n| n.is_finite()))
    }

    pub fn integer(&self, key: &str) -> Result<Option<u64>, DatjitError> {
        self.read(key, "a non-negative integer", YamlValue::as_u64)
    }

    pub fn size(&self, key: &str) -> Result<Option<usize>, DatjitError> {
        self.read(key, "a non-negative integer", |v| {
            v.as_u64().and_then(|n| usize::try_from(n).ok())
        })
    }

    pub fn list(&self, key: &str) -> Result<Option<&'a [YamlValue]>, DatjitError> {
        match self.get(key) {
            None => Ok(None),
            Some(value) => value
                .as_sequence()
                .map(|items| Some(items.as_slice()))
                .ok_or_else(|| DatjitError::parse(self.at(key), "expected a list")),
        }
    }

    pub fn texts(&self, key: &str) -> Result<Option<Vec<String>>, DatjitError> {
        self.read(key, "a list of names", |v| {
            v.as_sequence()?.iter().map(scalar_text).collect()
        })
    }

    pub fn text_map(&self, key: &str) -> Result<Option<IndexMap<String, String>>, DatjitError> {
        self.read(key, "a mapping of names to values", |v| {
            v.as_mapping()?
                .iter()
                .map(|(k, v)| Some((scalar_text(k)?, scalar_text(v)?)))
                .collect()
        })
    }
}

/// The text of a string, number or boolean.
pub(crate) fn scalar_text(value: &YamlValue) -> Option<String> {
    match value {
        YamlValue::String(s) => Some(s.clone()),
        YamlValue::Number(n) => Some(n.to_string()),
        YamlValue::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Entries of a mapping with free-form string keys.
pub(crate) fn entries<'a>(
    value: &'a YamlValue,
    at: &str,
) -> Result<Vec<(&'a str, &'a YamlValue)>, DatjitError> {
    value
        .as_mapping()
        .ok_or_else(|| DatjitError::parse(at, "expected mapping"))?
        .iter()
        .map(|(key, value)| match key.as_str() {
            Some(key) if key.len() > MAX_NAME_BYTES => Err(DatjitError::parse(
                at,
                format!("a name is longer than {MAX_NAME_BYTES} bytes"),
            )),
            Some(key) => Ok((key, value)),
            None => Err(DatjitError::parse(at, "expected string key")),
        })
        .collect()
}
