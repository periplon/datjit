use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Runtime value produced by generators.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    /// Fixed-point decimal preserving exact scale representation.
    Decimal(Decimal),
    String(String),
    DateTime(String), // ISO 8601 string representation
    Date(String),     // ISO 8601 date string
    Time(String),     // ISO 8601 time string
    Duration(String), // ISO 8601 duration string
    Uuid(String),
    Bytes(Vec<u8>),
    List(Vec<Value>),
    Map(Vec<(String, Value)>),
    Tuple(Vec<Value>),
    /// A reference to another entity: (entity_name, pk_value)
    Ref(String, Box<Value>),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            Value::DateTime(s) => Some(s),
            Value::Date(s) => Some(s),
            Value::Time(s) => Some(s),
            Value::Duration(s) => Some(s),
            Value::Uuid(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Float(n) => Some(*n),
            Value::Int(n) => Some(*n as f64),
            Value::Decimal(d) => d.to_f64(),
            _ => None,
        }
    }

    pub fn as_decimal(&self) -> Option<Decimal> {
        match self {
            Value::Decimal(d) => Some(*d),
            Value::Int(n) => Some(Decimal::from(*n)),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Recursively unwrap nested [`Value::Ref`] wrappers to the underlying value.
    pub fn unwrap_ref(&self) -> &Value {
        let mut cur = self;
        while let Value::Ref(_, inner) = cur {
            cur = inner;
        }
        cur
    }

    /// Convert to a display string for output formats.
    pub fn to_output_string(&self) -> String {
        match self {
            Value::Null => String::new(),
            Value::Bool(b) => b.to_string(),
            Value::Int(n) => n.to_string(),
            Value::Float(n) => n.to_string(),
            Value::Decimal(d) => d.to_string(),
            Value::String(s) => s.clone(),
            Value::DateTime(s)
            | Value::Date(s)
            | Value::Time(s)
            | Value::Duration(s)
            | Value::Uuid(s) => s.clone(),
            Value::Bytes(b) => format_bytes_array(b),
            Value::List(items) => {
                let inner: Vec<String> = items.iter().map(|v| v.to_output_string()).collect();
                format!("[{}]", inner.join(", "))
            }
            Value::Map(pairs) => {
                let inner: Vec<String> = pairs
                    .iter()
                    .map(|(k, v)| format!("{}: {}", k, v.to_output_string()))
                    .collect();
                format!("{{{}}}", inner.join(", "))
            }
            Value::Tuple(items) => {
                let inner: Vec<String> = items.iter().map(|v| v.to_output_string()).collect();
                format!("({})", inner.join(", "))
            }
            Value::Ref(_, pk) => pk.to_output_string(),
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_output_string())
    }
}

#[inline]
fn canonical_f64_bits(n: f64) -> u64 {
    if n == 0.0 {
        0.0_f64.to_bits()
    } else if n.is_nan() {
        f64::NAN.to_bits()
    } else {
        n.to_bits()
    }
}

fn format_bytes_array(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len().saturating_mul(4).saturating_add(2));
    out.push('[');
    for (i, byte) in bytes.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{byte}");
    }
    out.push(']');
    out
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Value::Null, Value::Null) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Int(a), Value::Int(b)) => a == b,
            (Value::Float(a), Value::Float(b)) => canonical_f64_bits(*a) == canonical_f64_bits(*b),
            (Value::Decimal(a), Value::Decimal(b)) => a == b,
            (Value::String(a), Value::String(b)) => a == b,
            (Value::DateTime(a), Value::DateTime(b)) => a == b,
            (Value::Date(a), Value::Date(b)) => a == b,
            (Value::Time(a), Value::Time(b)) => a == b,
            (Value::Duration(a), Value::Duration(b)) => a == b,
            (Value::Uuid(a), Value::Uuid(b)) => a == b,
            (Value::Bytes(a), Value::Bytes(b)) => a == b,
            (Value::List(a), Value::List(b)) => a == b,
            (Value::Map(a), Value::Map(b)) => a == b,
            (Value::Tuple(a), Value::Tuple(b)) => a == b,
            (Value::Ref(e1, pk1), Value::Ref(e2, pk2)) => e1 == e2 && pk1 == pk2,
            _ => false,
        }
    }
}

impl Eq for Value {}

impl std::hash::Hash for Value {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        core::mem::discriminant(self).hash(state);
        match self {
            Value::Null => {}
            Value::Bool(b) => b.hash(state),
            Value::Int(n) => n.hash(state),
            Value::Float(n) => canonical_f64_bits(*n).hash(state),
            Value::Decimal(d) => d.hash(state),
            Value::String(s) => s.hash(state),
            Value::DateTime(s)
            | Value::Date(s)
            | Value::Time(s)
            | Value::Duration(s)
            | Value::Uuid(s) => s.hash(state),
            Value::Bytes(b) => b.hash(state),
            Value::List(items) => items.hash(state),
            Value::Map(pairs) => pairs.hash(state),
            Value::Tuple(items) => items.hash(state),
            Value::Ref(entity, pk) => {
                entity.hash(state);
                pk.hash(state);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[test]
    fn test_null() {
        let v = Value::Null;
        assert!(v.is_null());
        assert_eq!(v.to_output_string(), "");
    }

    #[test]
    fn test_string_accessors() {
        let v = Value::String("hello".into());
        assert_eq!(v.as_str(), Some("hello"));
        assert!(v.as_i64().is_none());
    }

    #[test]
    fn test_numeric_accessors() {
        let v = Value::Int(42);
        assert_eq!(v.as_i64(), Some(42));
        assert_eq!(v.as_f64(), Some(42.0));

        let v = Value::Float(12.5);
        assert_eq!(v.as_f64(), Some(12.5));
        assert!(v.as_i64().is_none());

        let d = Decimal::from_str("19.90").unwrap();
        let v = Value::Decimal(d);
        assert_eq!(v.as_decimal(), Some(d));
        assert_eq!(v.as_f64(), Some(19.9));
        assert_eq!(v.to_output_string(), "19.90");
    }

    #[test]
    fn test_ref_display() {
        let v = Value::Ref("User".into(), Box::new(Value::Uuid("abc-123".into())));
        assert_eq!(v.to_output_string(), "abc-123");
    }

    #[test]
    fn test_display_trait() {
        let v = Value::Int(42);
        assert_eq!(format!("{v}"), "42");
    }

    #[test]
    fn test_hash_equality() {
        use std::collections::HashSet;
        let mut set = HashSet::new();
        set.insert(Value::Int(42));
        set.insert(Value::Int(42));
        set.insert(Value::Decimal(Decimal::new(1234, 2)));
        set.insert(Value::Decimal(Decimal::new(1234, 2)));
        set.insert(Value::Map(vec![
            ("a".into(), Value::Int(1)),
            ("b".into(), Value::String("x".into())),
        ]));
        set.insert(Value::Map(vec![
            ("a".into(), Value::Int(1)),
            ("b".into(), Value::String("x".into())),
        ]));
        set.insert(Value::Map(vec![]));
        assert_eq!(set.len(), 4);
    }

    #[test]
    fn test_float_eq_and_hash_soundness() {
        use std::collections::HashSet;

        assert_eq!(Value::Float(0.0), Value::Float(-0.0));
        assert_eq!(Value::Float(f64::NAN), Value::Float(f64::NAN));
        assert_eq!(
            Value::Float(f64::NAN),
            Value::Float(f64::from_bits(0x7ff8_0000_0000_0001))
        );

        let mut set = HashSet::new();
        set.insert(Value::Float(0.0));
        set.insert(Value::Float(-0.0));
        set.insert(Value::Float(f64::NAN));
        set.insert(Value::Float(f64::from_bits(0x7ff8_0000_0000_0001)));
        set.insert(Value::Float(1.5));
        assert_eq!(set.len(), 3);
        assert!(set.contains(&Value::Float(0.0)));
        assert!(set.contains(&Value::Float(-0.0)));
        assert!(set.contains(&Value::Float(f64::NAN)));
    }

    #[test]
    fn test_bytes_output_string_and_unwrap_ref() {
        assert_eq!(Value::Bytes(vec![]).to_output_string(), "[]");
        assert_eq!(
            Value::Bytes(vec![1, 2, 255]).to_output_string(),
            "[1,2,255]"
        );

        let nested = Value::Ref(
            "A".into(),
            Box::new(Value::Ref("B".into(), Box::new(Value::Int(7)))),
        );
        assert_eq!(nested.unwrap_ref(), &Value::Int(7));
        assert_eq!(Value::Int(7).unwrap_ref(), &Value::Int(7));
    }
}
