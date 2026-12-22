//! YAML DDL schema, type-expression, decorator, and index parser implementing
//! [`datjit_core::ports::DdlParser`].
//!
//! Converts human-authored YAML DDL documents into normalized
//! [`datjit_core::model::DdlDocument`] values with structured source-location
//! parse diagnostics.

mod block;
pub mod decorator_parser;
pub mod index_parser;
pub mod type_parser;
mod yaml_guard;
pub mod yaml_parser;

pub use yaml_guard::check_yaml;
pub use yaml_parser::YamlParser;
