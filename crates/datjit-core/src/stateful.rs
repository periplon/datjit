//! Pure parser and static validator for stateful sequence decorators
//! (`@series`, `@walk`, `@chain`).

use std::collections::HashSet;

use chrono::{DateTime, Duration, Utc};
use indexmap::{IndexMap, IndexSet};

use crate::error::DatjitError;
use crate::literals::{check_literal_bounds, outside};
use crate::model::{DdlDocument, Decorator, EnumDef, Field, RangeValue};
use crate::temporal::{parse_temporal_utc, Limits};
use crate::types::{EnumRef, PrimitiveType, TypeExpr};

/// Parsed configuration for `@series(start=..., interval=..., jitter=...)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeriesConfig {
    pub start: DateTime<Utc>,
    pub interval: Duration,
    pub jitter: Duration,
}

/// Parsed configuration for `@walk(start=..., drift=..., volatility=..., min=..., max=...)`.
#[derive(Debug, Clone, PartialEq)]
pub struct WalkConfig {
    pub start: f64,
    pub drift: f64,
    pub volatility: f64,
    pub min: Option<f64>,
    pub max: Option<f64>,
}

/// One normalized outgoing transition edge of a `@chain` Markov state.
#[derive(Debug, Clone, PartialEq)]
pub struct ChainEdge {
    pub to: String,
    pub prob: f64,
}

/// Parsed configuration for `@chain("from>to:prob, ...", start=...)`.
#[derive(Debug, Clone, PartialEq)]
pub struct ChainConfig {
    /// Explicit start state; `None` defaults to the enum's first variant.
    pub start: Option<String>,
    /// Map from source state to outgoing edges whose probabilities sum to 1.0.
    pub transitions: IndexMap<String, Vec<ChainEdge>>,
    /// Every state mentioned in the transition table (and `start`), in first-mention order.
    pub states: Vec<String>,
}

/// Report whether `field` carries any stateful sequence decorator.
pub fn is_stateful(field: &Field) -> bool {
    field.decorators.iter().any(|d| {
        matches!(
            d,
            Decorator::Series { .. } | Decorator::Walk { .. } | Decorator::Chain { .. }
        )
    })
}

/// Parse a `@series` start timestamp: see [`parse_temporal_utc`].
pub fn parse_stateful_time(raw: &str) -> Result<DateTime<Utc>, String> {
    let s = strip_quotes(raw.trim());
    if s.is_empty() {
        return Err("missing timestamp".to_string());
    }
    parse_temporal_utc(s)
        .map(|(at, _)| at)
        .ok_or_else(|| format!("not a date or ISO 8601 date-time: {s}"))
}

/// Parse the span of `@within`: a duration that is not negative, as accepted by
/// [`parse_stateful_duration`], or whole weeks or 365-day years (`2w`, `1y`).
pub fn parse_within_duration(raw: &str) -> Result<Duration, String> {
    let s = strip_quotes(raw.trim());
    let whole_days = [('w', 7i64), ('y', 365)]
        .into_iter()
        .find_map(|(unit, days)| Some((s.strip_suffix(unit)?, days)));
    let span = match whole_days {
        Some((count, days)) => count
            .trim()
            .parse::<i64>()
            .ok()
            .and_then(|count| Duration::try_days(count.checked_mul(days)?))
            .ok_or_else(|| format!("not a duration: {s}"))?,
        None => parse_stateful_duration(s)?,
    };
    if span < Duration::zero() {
        return Err(format!("duration must not be negative: {s}"));
    }
    Ok(span)
}

/// Parse a Go-style duration (`"90s"`, `"1h30m"`, `"500ms"`, `"-5s"`) or an
/// `Nd` day count (`"7d"` = 168h).
pub fn parse_stateful_duration(raw: &str) -> Result<Duration, String> {
    let s = strip_quotes(raw.trim());
    if s.is_empty() {
        return Err("empty duration".to_string());
    }
    if s == "0" {
        return Ok(Duration::zero());
    }

    let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (false, r)
    } else {
        (false, s)
    };

    if rest.is_empty() {
        return Err(format!("not a duration: {s}"));
    }
    if rest == "0" {
        return Ok(Duration::zero());
    }

    // Fast path for Nd day count (e.g. "7d", "-2d")
    if let Some(days_str) = rest.strip_suffix('d') {
        if !days_str.is_empty() && days_str.bytes().all(|b| b.is_ascii_digit()) {
            let days: u64 = days_str
                .parse()
                .map_err(|_| format!("duration overflow: {s}"))?;
            let signed = if neg {
                let pos_days =
                    i64::try_from(days).map_err(|_| format!("duration overflow: {s}"))?;
                pos_days
                    .checked_neg()
                    .ok_or_else(|| format!("duration overflow: {s}"))?
            } else {
                i64::try_from(days).map_err(|_| format!("duration overflow: {s}"))?
            };
            return Duration::try_days(signed).ok_or_else(|| format!("duration overflow: {s}"));
        }
    }

    // Compound duration parser: sequence of <number><unit> where unit is ns|us|µs|μs|ms|s|m|h|d
    let bytes = rest.as_bytes();
    let mut pos = 0usize;
    let mut total_nanos: f64 = 0.0;

    while pos < bytes.len() {
        // Parse numeric portion (digits with optional decimal point)
        let num_start = pos;
        let mut saw_digit = false;
        let mut saw_dot = false;
        while pos < bytes.len() {
            let b = bytes[pos];
            if b.is_ascii_digit() {
                saw_digit = true;
                pos += 1;
            } else if b == b'.' && !saw_dot {
                saw_dot = true;
                pos += 1;
            } else {
                break;
            }
        }
        if !saw_digit {
            return Err(format!("not a duration: {s}"));
        }
        let val: f64 = rest[num_start..pos]
            .parse()
            .map_err(|_| format!("not a duration: {s}"))?;

        // Parse unit portion (non-digit, non-dot characters)
        let unit_start = pos;
        while pos < bytes.len() && !bytes[pos].is_ascii_digit() && bytes[pos] != b'.' {
            pos += 1;
        }
        let unit = &rest[unit_start..pos];
        let multiplier: f64 = match unit {
            "ns" => 1.0,
            "us" | "µs" | "μs" => 1_000.0,
            "ms" => 1_000_000.0,
            "s" => 1_000_000_000.0,
            "m" => 60.0 * 1_000_000_000.0,
            "h" => 3_600.0 * 1_000_000_000.0,
            "d" => 86_400.0 * 1_000_000_000.0,
            _ => return Err(format!("not a duration: {s}")),
        };
        total_nanos += val * multiplier;
    }

    if !total_nanos.is_finite() || total_nanos >= i64::MAX as f64 {
        return Err(format!("duration overflow: {s}"));
    }
    let nanos = total_nanos.round() as i64;
    let signed = if neg { -nanos } else { nanos };
    Ok(Duration::nanoseconds(signed))
}

/// Parse and validate `@series` parameters.
pub fn parse_series_config(
    start: &str,
    interval: &str,
    jitter: Option<&str>,
) -> Result<SeriesConfig, String> {
    if start.trim().is_empty() {
        return Err("@series: missing required start=".to_string());
    }
    let start_dt = parse_stateful_time(start).map_err(|e| format!("@series: {e}"))?;

    if interval.trim().is_empty() {
        return Err("@series: missing required interval=".to_string());
    }
    let interval_dur =
        parse_stateful_duration(interval).map_err(|e| format!("@series: interval: {e}"))?;

    let jitter_dur = match jitter {
        Some(raw) if !raw.trim().is_empty() => {
            let d = parse_stateful_duration(raw).map_err(|e| format!("@series: jitter: {e}"))?;
            if d < Duration::zero() {
                return Err(format!("@series: jitter must not be negative: {raw}"));
            }
            d
        }
        _ => Duration::zero(),
    };

    Ok(SeriesConfig {
        start: start_dt,
        interval: interval_dur,
        jitter: jitter_dur,
    })
}

/// Validate and build `@walk` configuration.
pub fn parse_walk_config(
    start: f64,
    drift: f64,
    volatility: f64,
    min: Option<f64>,
    max: Option<f64>,
) -> Result<WalkConfig, String> {
    if !start.is_finite() {
        return Err("@walk: start must be a finite number".to_string());
    }
    if !drift.is_finite() {
        return Err("@walk: drift must be a finite number".to_string());
    }
    if !volatility.is_finite() {
        return Err("@walk: volatility must be a finite number".to_string());
    }
    if let Some(lo) = min {
        if !lo.is_finite() {
            return Err("@walk: min must be a finite number".to_string());
        }
    }
    if let Some(hi) = max {
        if !hi.is_finite() {
            return Err("@walk: max must be a finite number".to_string());
        }
    }
    if let (Some(lo), Some(hi)) = (min, max) {
        if lo > hi {
            return Err(format!("@walk: min {lo} exceeds max {hi}"));
        }
    }
    Ok(WalkConfig {
        start,
        drift,
        volatility,
        min,
        max,
    })
}

impl WalkConfig {
    /// The limits of the walk: its own `min` and `max`, within the `@range` of the field. Fails
    /// if `start` is outside.
    pub fn limits(&self, decorators: &[Decorator]) -> Result<(Option<f64>, Option<f64>), String> {
        let number = |value: &RangeValue| match value {
            RangeValue::Int(n) => Some(*n as f64),
            RangeValue::Float(f) => Some(*f),
            _ => None,
        };
        let (mut lo, mut hi) = (self.min, self.max);
        for decorator in decorators {
            if let Decorator::Range {
                lo: from, hi: to, ..
            } = decorator
            {
                let (from, to) = (number(from), number(to));
                lo = lo.map_or(from, |lo| Some(from.map_or(lo, |from| from.max(lo))));
                hi = hi.map_or(to, |hi| Some(to.map_or(hi, |to| to.min(hi))));
            }
        }
        let start = self.start;
        if lo.is_some_and(|lo| start < lo) || hi.is_some_and(|hi| start > hi) {
            let limit = |limit: Option<f64>| limit.map_or(String::new(), |limit| limit.to_string());
            return Err(format!(
                "@walk: start {start} is outside {}..{}",
                limit(lo),
                limit(hi)
            ));
        }
        Ok((lo, hi))
    }
}

/// Parse and normalize a `@chain` transition table (`"from>to:prob, ..."`).
pub fn parse_chain_config(transitions: &str, start: Option<&str>) -> Result<ChainConfig, String> {
    let mut table: IndexMap<String, Vec<ChainEdge>> = IndexMap::new();
    let mut mentioned: IndexSet<String> = IndexSet::new();

    for raw_entry in transitions.split(',') {
        let entry = raw_entry.trim();
        if entry.is_empty() {
            continue;
        }
        let Some(arrow) = entry.find('>') else {
            return Err(format!(
                "@chain: malformed transition {entry:?} (want from>to:prob)"
            ));
        };
        let Some(colon) = entry.rfind(':') else {
            return Err(format!(
                "@chain: malformed transition {entry:?} (want from>to:prob)"
            ));
        };
        if arrow == 0 || colon <= arrow + 1 || colon == entry.len() - 1 {
            return Err(format!(
                "@chain: malformed transition {entry:?} (want from>to:prob)"
            ));
        }

        let from = entry[..arrow].trim();
        let to = entry[arrow + 1..colon].trim();
        let prob_raw = entry[colon + 1..].trim();
        if from.is_empty() || to.is_empty() {
            return Err(format!(
                "@chain: malformed transition {entry:?} (want from>to:prob)"
            ));
        }

        let prob: f64 = prob_raw.parse().map_err(|_| {
            format!("@chain: transition {entry:?}: probability not a number: {prob_raw}")
        })?;
        if prob <= 0.0 || !prob.is_finite() {
            return Err(format!(
                "@chain: transition {entry:?}: probability must be a finite number > 0"
            ));
        }

        mentioned.insert(from.to_string());
        mentioned.insert(to.to_string());
        table.entry(from.to_string()).or_default().push(ChainEdge {
            to: to.to_string(),
            prob,
        });
    }

    if table.is_empty() {
        return Err("@chain: transition table is empty".to_string());
    }

    // Normalize each state's outgoing probabilities to sum to 1.0
    for edges in table.values_mut() {
        let sum: f64 = edges.iter().map(|e| e.prob).sum();
        for edge in edges.iter_mut() {
            edge.prob /= sum;
        }
    }

    let resolved_start = start.map(|s| strip_quotes(s.trim()).to_string());
    if let Some(ref s) = resolved_start {
        if !s.is_empty() {
            mentioned.insert(s.clone());
        }
    }

    Ok(ChainConfig {
        start: resolved_start.filter(|s| !s.is_empty()),
        transitions: table,
        states: mentioned.into_iter().collect(),
    })
}

/// Statically validate every `@series`, `@walk`, and `@chain` decorator in `doc`.
pub fn validate_stateful(doc: &DdlDocument) -> Result<(), DatjitError> {
    for (ename, entity) in &doc.entities {
        let mut coherent: HashSet<&str> = HashSet::new();
        for members in entity.coherence_groups.values() {
            for m in members {
                coherent.insert(m.as_str());
            }
        }
        for (fname, field) in &entity.fields {
            check_stateful_field(ename, fname, field, &coherent, &doc.enums)?;
        }
    }

    for (tname, typedef) in &doc.types {
        for (fname, field) in &typedef.fields {
            if is_stateful(field) {
                return Err(DatjitError::validation_field(
                    tname,
                    fname,
                    "stateful decorators are not supported on reusable type fields",
                ));
            }
        }
    }

    Ok(())
}

fn check_stateful_field(
    ename: &str,
    fname: &str,
    field: &Field,
    coherent: &HashSet<&str>,
    enums: &IndexMap<String, EnumDef>,
) -> Result<(), DatjitError> {
    let mut present: Vec<&str> = Vec::new();
    let mut series_dec = None;
    let mut walk_dec = None;
    let mut chain_dec = None;

    for dec in &field.decorators {
        match dec {
            Decorator::Series {
                start,
                interval,
                jitter,
            } => {
                present.push("@series");
                series_dec = Some((start.as_str(), interval.as_str(), jitter.as_deref()));
            }
            Decorator::Walk {
                start,
                drift,
                volatility,
                min,
                max,
            } => {
                present.push("@walk");
                walk_dec = Some((*start, *drift, *volatility, *min, *max));
            }
            Decorator::Chain { transitions, start } => {
                present.push("@chain");
                chain_dec = Some((transitions.as_str(), start.as_deref()));
            }
            _ => {}
        }
    }

    if present.is_empty() {
        return Ok(());
    }
    if present.len() > 1 {
        return Err(DatjitError::validation_field(
            ename,
            fname,
            format!(
                "field declares multiple stateful decorators: {}",
                present.join(", ")
            ),
        ));
    }

    let dec_name = present[0];
    if coherent.contains(fname) {
        return Err(DatjitError::validation_field(
            ename,
            fname,
            format!("{dec_name} is not allowed on a coherence-group member"),
        ));
    }

    match &field.type_expr {
        TypeExpr::Reference(_) => {
            return Err(DatjitError::validation_field(
                ename,
                fname,
                format!("{dec_name} is not allowed on a reference field"),
            ));
        }
        TypeExpr::Compound(_) => {
            return Err(DatjitError::validation_field(
                ename,
                fname,
                format!("{dec_name} is not allowed on a compound type"),
            ));
        }
        _ => {}
    }

    if let Some((start, interval, jitter)) = series_dec {
        if !matches!(
            field.type_expr,
            TypeExpr::Primitive(PrimitiveType::Date | PrimitiveType::DateTime)
        ) {
            return Err(DatjitError::validation_field(
                ename,
                fname,
                "@series requires a date or datetime field",
            ));
        }
        parse_series_config(start, interval, jitter)
            .and_then(|_| {
                let limits = Limits::of(field);
                match limits.as_ref().and_then(|limits| limits.excluding(start)) {
                    Some(limit) => Err(format!(
                        "@series: start {start} {}",
                        outside(limit.name, limit.bound)
                    )),
                    None => Ok(()),
                }
            })
            .map_err(|msg| DatjitError::validation_field(ename, fname, msg))?;
    } else if let Some((start, drift, volatility, min, max)) = walk_dec {
        if !matches!(
            field.type_expr,
            TypeExpr::Primitive(
                PrimitiveType::Int(_) | PrimitiveType::Float(_) | PrimitiveType::Decimal(_, _)
            )
        ) {
            return Err(DatjitError::validation_field(
                ename,
                fname,
                "@walk requires an int, float or decimal field",
            ));
        }
        parse_walk_config(start, drift, volatility, min, max)
            .and_then(|cfg| {
                cfg.limits(&field.decorators)?;
                check_literal_bounds(field, &RangeValue::Float(cfg.start))
                    .map_err(|e| format!("@walk: start {} {e}", cfg.start))
            })
            .map_err(|msg| DatjitError::validation_field(ename, fname, msg))?;
    } else if let Some((transitions, start)) = chain_dec {
        let variants = chain_enum_values(field, enums).ok_or_else(|| {
            DatjitError::validation_field(ename, fname, "@chain requires an enum field")
        })?;
        let cfg = parse_chain_config(transitions, start)
            .map_err(|msg| DatjitError::validation_field(ename, fname, msg))?;
        let variant_set: HashSet<&str> = variants.iter().map(String::as_str).collect();
        for state in &cfg.states {
            if !variant_set.contains(state.as_str()) {
                return Err(DatjitError::validation_field(
                    ename,
                    fname,
                    format!("@chain: state {state} is not a variant of the field's enum"),
                ));
            }
        }
    }

    Ok(())
}

/// Resolve the enum variant values behind a `@chain` field's type.
pub fn chain_enum_values(field: &Field, enums: &IndexMap<String, EnumDef>) -> Option<Vec<String>> {
    match &field.type_expr {
        TypeExpr::Enum(EnumRef::Inline(vals)) => Some(vals.clone()),
        TypeExpr::Enum(EnumRef::Named(name)) | TypeExpr::Named(name) => enums
            .get(name)
            .map(|def| def.variants.iter().map(|v| v.value.clone()).collect()),
        _ => None,
    }
}

use crate::util::strip_quotes;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Entity, TypeDef};
    use crate::types::CompoundType;

    #[test]
    fn test_parse_stateful_duration() {
        assert_eq!(parse_stateful_duration("1m").unwrap(), Duration::minutes(1));
        assert_eq!(
            parse_stateful_duration("1h30m").unwrap(),
            Duration::minutes(90)
        );
        assert_eq!(parse_stateful_duration("7d").unwrap(), Duration::days(7));
        assert_eq!(
            parse_stateful_duration("500ms").unwrap(),
            Duration::milliseconds(500)
        );
        assert_eq!(
            parse_stateful_duration("-10s").unwrap(),
            Duration::seconds(-10)
        );
        assert_eq!(parse_stateful_duration("-0").unwrap(), Duration::zero());
        assert_eq!(parse_stateful_duration("+0").unwrap(), Duration::zero());
        assert!(parse_stateful_duration("--7d").is_err());
        assert!(parse_stateful_duration("--9223372036854775808d").is_err());
        assert!(parse_stateful_duration("-9223372036854775808d").is_err());
        assert!(parse_stateful_duration("9223372036854775808ns").is_err());
        assert!(parse_stateful_duration("bogus").is_err());
    }

    #[test]
    fn test_parse_series_config() {
        let cfg =
            parse_series_config("2026-01-01T00:00:00Z", "1m", Some("10s")).expect("valid series");
        assert_eq!(cfg.interval, Duration::minutes(1));
        assert_eq!(cfg.jitter, Duration::seconds(10));

        // Date-only start
        let cfg2 = parse_series_config("2026-01-01", "1d", None).expect("valid date series");
        assert_eq!(cfg2.interval, Duration::days(1));
        assert_eq!(cfg2.jitter, Duration::zero());

        // Negative jitter rejected
        assert!(parse_series_config("2026-01-01", "1d", Some("-5s")).is_err());
    }

    #[test]
    fn test_parse_walk_config() {
        let cfg = parse_walk_config(100.0, 0.5, 2.5, Some(0.0), Some(200.0)).unwrap();
        assert_eq!(cfg.start, 100.0);

        assert!(parse_walk_config(100.0, 0.0, 1.0, Some(200.0), Some(100.0)).is_err());
        assert!(parse_walk_config(f64::NAN, 0.0, 1.0, None, None).is_err());
    }

    #[test]
    fn test_parse_chain_config_normalization() {
        let cfg = parse_chain_config("a>b:2, a>c:6, b>c:1", Some("a")).unwrap();
        assert_eq!(cfg.start.as_deref(), Some("a"));
        assert_eq!(cfg.states, vec!["a", "b", "c"]);
        let a_edges = &cfg.transitions["a"];
        assert!((a_edges[0].prob - 0.25).abs() < 1e-12);
        assert!((a_edges[1].prob - 0.75).abs() < 1e-12);

        // Negative/zero prob rejected
        assert!(parse_chain_config("a>b:0", None).is_err());
        assert!(parse_chain_config("a>b:-0.5", None).is_err());
        assert!(parse_chain_config("a>b:NaN", None).is_err());
        assert!(parse_chain_config("", None).is_err());
    }

    #[test]
    fn test_validate_stateful_rejections() {
        // Wrong type for @series
        let mut doc = DdlDocument::new("test");
        let mut e = Entity::new("M");
        e.fields.insert(
            "x".into(),
            Field::new("x", TypeExpr::Primitive(PrimitiveType::Int(None))).with_decorators(vec![
                Decorator::Series {
                    start: "2026-01-01".into(),
                    interval: "1d".into(),
                    jitter: None,
                },
            ]),
        );
        doc.entities.insert("M".into(), e);
        assert!(validate_stateful(&doc).is_err());

        // Multiple stateful decorators
        let mut doc2 = DdlDocument::new("test");
        let mut e2 = Entity::new("M");
        e2.fields.insert(
            "x".into(),
            Field::new("x", TypeExpr::Primitive(PrimitiveType::DateTime)).with_decorators(vec![
                Decorator::Series {
                    start: "2026-01-01".into(),
                    interval: "1d".into(),
                    jitter: None,
                },
                Decorator::Walk {
                    start: 0.0,
                    drift: 0.0,
                    volatility: 1.0,
                    min: None,
                    max: None,
                },
            ]),
        );
        doc2.entities.insert("M".into(), e2);
        assert!(validate_stateful(&doc2).is_err());

        // Compound type rejected
        let mut doc3 = DdlDocument::new("test");
        let mut e3 = Entity::new("M");
        e3.fields.insert(
            "x".into(),
            Field::new(
                "x",
                TypeExpr::Compound(CompoundType::Nullable(Box::new(TypeExpr::Primitive(
                    PrimitiveType::Int(None),
                )))),
            )
            .with_decorators(vec![Decorator::Walk {
                start: 1.0,
                drift: 0.0,
                volatility: 1.0,
                min: None,
                max: None,
            }]),
        );
        doc3.entities.insert("M".into(), e3);
        assert!(validate_stateful(&doc3).is_err());

        // Reusable type rejected
        let mut doc4 = DdlDocument::new("test");
        let mut fields = IndexMap::new();
        fields.insert(
            "v".into(),
            Field::new("v", TypeExpr::Primitive(PrimitiveType::Float(None))).with_decorators(vec![
                Decorator::Walk {
                    start: 1.0,
                    drift: 0.0,
                    volatility: 1.0,
                    min: None,
                    max: None,
                },
            ]),
        );
        doc4.types.insert(
            "Metric".into(),
            TypeDef {
                name: "Metric".into(),
                fields,
            },
        );
        assert!(validate_stateful(&doc4).is_err());

        // Unknown @chain enum state rejected
        let mut doc5 = DdlDocument::new("test");
        doc5.enums.insert(
            "Status".into(),
            EnumDef::simple("Status", vec!["open", "closed"]),
        );
        let mut e5 = Entity::new("Ticket");
        e5.fields.insert(
            "status".into(),
            Field::new("status", TypeExpr::Named("Status".into())).with_decorators(vec![
                Decorator::Chain {
                    transitions: "open>archived:1.0".into(),
                    start: Some("open".into()),
                },
            ]),
        );
        doc5.entities.insert("Ticket".into(), e5);
        assert!(validate_stateful(&doc5).is_err());
    }
}
