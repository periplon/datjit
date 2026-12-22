//! Pure domain models, value objects, static validation, entity planning,
//! introspection, and hexagonal port traits for the `datjit` synthetic data engine.
//!
//! This crate intentionally has **zero infrastructure dependencies** (no YAML/JSON
//! codecs, no filesystem I/O, no HTTP clients). Concrete adapters (`datjit-parser`,
//! `datjit-generator`, `datjit-output`, `datjit-corpus`, `datjit-llm`, and the
//! `datjit` facade) depend inward on the models and traits defined here.

pub mod arguments;
pub mod error;
pub mod expr;
pub mod introspect;
pub mod kinds;
pub mod lint;
mod literals;
pub mod model;
pub mod normalize;
pub mod plan;
pub mod ports;
pub mod references;
pub mod regex_subset;
pub mod render;
pub mod rules;
mod sizes;
pub mod sql_fragment;
pub mod stateful;
pub mod temporal;
pub mod types;
pub mod util;
pub mod validate;
pub mod value;
