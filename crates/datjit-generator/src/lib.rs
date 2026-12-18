//! Deterministic synthetic data generation engine implementing
//! [`datjit_core::ports::DataGenerator`].
//!
//! Coordinates topological entity planning, domain-separated seeded `ChaCha8Rng`
//! substreams, primitive/semantic/reference field generation, derived/compute
//! evaluation, constraint satisfaction, stateful time-series passes, generation
//! profiles (`realistic`/`edge`/`hostile`), and opt-in dirty-data injection.

pub mod coherence;
pub mod constraint;
pub mod context;
pub mod decorator_apply;
pub mod derived_gen;
pub mod distribution;
pub mod engine;
pub mod expr_eval;
pub mod field_gen;
pub mod llm;
pub mod passes;
pub mod pattern;
pub mod plan;
pub mod primitive_gen;
pub mod rng;

pub use engine::GenerationEngine;
