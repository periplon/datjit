use std::fmt;
use std::str::FromStr;
use std::sync::Mutex;

use chrono::{DateTime, TimeZone, Utc};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::error::DatjitError;

/// Generation profile controlling realism vs boundary/adversarial stress testing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GenerationProfile {
    #[default]
    Realistic,
    Edge,
    Hostile,
}

impl fmt::Display for GenerationProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GenerationProfile::Realistic => write!(f, "realistic"),
            GenerationProfile::Edge => write!(f, "edge"),
            GenerationProfile::Hostile => write!(f, "hostile"),
        }
    }
}

impl FromStr for GenerationProfile {
    type Err = DatjitError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" => Ok(Self::default()),
            "realistic" => Ok(GenerationProfile::Realistic),
            "edge" => Ok(GenerationProfile::Edge),
            "hostile" => Ok(GenerationProfile::Hostile),
            other => Err(DatjitError::validation(format!(
                "unknown generation profile: {other} (expected realistic|edge|hostile)"
            ))),
        }
    }
}

/// Controls which SQL `CREATE INDEX` statements are emitted by SQL writers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SqlIndexMode {
    #[default]
    Manual,
    Auto,
    None,
}

impl fmt::Display for SqlIndexMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SqlIndexMode::Manual => write!(f, "manual"),
            SqlIndexMode::Auto => write!(f, "auto"),
            SqlIndexMode::None => write!(f, "none"),
        }
    }
}

impl FromStr for SqlIndexMode {
    type Err = DatjitError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" => Ok(Self::default()),
            "manual" => Ok(SqlIndexMode::Manual),
            "auto" => Ok(SqlIndexMode::Auto),
            "none" => Ok(SqlIndexMode::None),
            other => Err(DatjitError::validation(format!(
                "unknown sql index mode: {other} (expected manual|auto|none)"
            ))),
        }
    }
}

/// Runtime options passed to a generation run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GenerateOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
    #[serde(default)]
    pub volumes: IndexMap<String, usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<GenerationProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty_rate: Option<f64>,
    #[serde(default)]
    pub dirty_kinds: Vec<String>,
    /// Optional entity name filter: generate full dependency graph for determinism,
    /// then return only this entity in the output dataset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_filter: Option<String>,
    /// Stop with a generation error after this many deterministic work steps: values
    /// generated over all attempts, rows visited, and elements copied. No limit by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_work: Option<u64>,
}

impl GenerateOptions {
    /// Return the configured profile or [`GenerationProfile::Realistic`] when unset.
    pub fn effective_profile(&self) -> GenerationProfile {
        self.profile.unwrap_or_default()
    }
}

/// Runtime options passed to output writers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql_dialect: Option<String>,
    #[serde(default)]
    pub sql_indexes: SqlIndexMode,
    #[serde(default = "default_sql_batch_size")]
    pub sql_batch_size: usize,
    #[serde(default = "default_sql_create_tables")]
    pub sql_create_tables: bool,
    #[serde(default = "default_pretty")]
    pub pretty: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_filter: Option<String>,
    #[serde(default)]
    pub standalone_entity: bool,
}

fn default_pretty() -> bool {
    true
}

fn default_sql_batch_size() -> usize {
    100
}

fn default_sql_create_tables() -> bool {
    true
}

impl Default for WriteOptions {
    fn default() -> Self {
        Self {
            sql_dialect: None,
            sql_indexes: SqlIndexMode::Manual,
            sql_batch_size: default_sql_batch_size(),
            sql_create_tables: default_sql_create_tables(),
            pretty: default_pretty(),
            entity_filter: None,
            standalone_entity: false,
        }
    }
}

/// Port trait abstracting wall-clock time for deterministic generation.
pub trait Clock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

/// Real UTC system clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// Deterministic fixed clock returning a constant timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixedClock {
    now: DateTime<Utc>,
}

impl FixedClock {
    pub fn new(now: DateTime<Utc>) -> Self {
        Self { now }
    }

    /// Construct a fixed clock at midnight UTC on `year-month-day`.
    pub fn from_ymd(year: i32, month: u32, day: u32) -> Option<Self> {
        Utc.with_ymd_and_hms(year, month, day, 0, 0, 0)
            .single()
            .map(Self::new)
    }
}

impl Default for FixedClock {
    /// Canonical deterministic clock fixed at `2026-01-15T10:30:00Z`.
    fn default() -> Self {
        let dt = Utc
            .with_ymd_and_hms(2026, 1, 15, 10, 30, 0)
            .single()
            .unwrap_or(DateTime::UNIX_EPOCH);
        Self { now: dt }
    }
}

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.now
    }
}

/// Port trait for collecting non-fatal runtime warnings (e.g. `@warn` rules).
pub trait WarningSink: Send + Sync {
    fn warn(&self, warning: &str);
}

/// A warning sink that discards all warnings.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopWarningSink;

impl WarningSink for NoopWarningSink {
    fn warn(&self, _warning: &str) {}
}

/// Thread-safe warning sink that records warnings in order.
#[derive(Debug, Default)]
pub struct CollectingWarningSink {
    warnings: Mutex<Vec<String>>,
}

impl CollectingWarningSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn warnings(&self) -> Vec<String> {
        self.warnings
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

impl WarningSink for CollectingWarningSink {
    fn warn(&self, warning: &str) {
        if let Ok(mut guard) = self.warnings.lock() {
            guard.push(warning.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generation_profile_from_str() {
        assert_eq!(
            "".parse::<GenerationProfile>().unwrap(),
            GenerationProfile::Realistic
        );
        assert_eq!(
            "   ".parse::<GenerationProfile>().unwrap(),
            GenerationProfile::Realistic
        );
        assert_eq!(
            "realistic".parse::<GenerationProfile>().unwrap(),
            GenerationProfile::Realistic
        );
        assert_eq!(
            "EDGE".parse::<GenerationProfile>().unwrap(),
            GenerationProfile::Edge
        );
        assert_eq!(
            "Hostile".parse::<GenerationProfile>().unwrap(),
            GenerationProfile::Hostile
        );
        assert!("invalid".parse::<GenerationProfile>().is_err());

        assert_eq!(
            GenerateOptions::default().effective_profile(),
            GenerationProfile::Realistic
        );
        let opts = GenerateOptions {
            profile: Some(GenerationProfile::Edge),
            ..Default::default()
        };
        assert_eq!(opts.effective_profile(), GenerationProfile::Edge);
    }

    #[test]
    fn test_sql_index_mode_from_str() {
        assert_eq!("".parse::<SqlIndexMode>().unwrap(), SqlIndexMode::Manual);
        assert_eq!("  ".parse::<SqlIndexMode>().unwrap(), SqlIndexMode::Manual);
        assert_eq!(
            "manual".parse::<SqlIndexMode>().unwrap(),
            SqlIndexMode::Manual
        );
        assert_eq!("auto".parse::<SqlIndexMode>().unwrap(), SqlIndexMode::Auto);
        assert_eq!("NONE".parse::<SqlIndexMode>().unwrap(), SqlIndexMode::None);
        assert!("bogus".parse::<SqlIndexMode>().is_err());
    }

    #[test]
    fn test_fixed_clock_and_warning_sink() {
        let default_clock = FixedClock::default();
        assert_eq!(
            default_clock.now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            "2026-01-15T10:30:00Z"
        );

        let clock = FixedClock::from_ymd(2026, 1, 15).unwrap();
        assert_eq!(clock.now().format("%Y-%m-%d").to_string(), "2026-01-15");

        let sink = CollectingWarningSink::new();
        sink.warn("rule 1 violated");
        sink.warn("rule 2 violated");
        assert_eq!(sink.warnings(), vec!["rule 1 violated", "rule 2 violated"]);
    }
}
