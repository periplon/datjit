//! Machine-checked Verus formal verification suite for `datjit`.
//!
//! Covers 16 load-bearing algorithmic and safety-critical modules across `datjit`
//! with constructive, machine-checked proofs (no unproven axioms or skipped obligations).
//!
//! Run verification with:
//! ```sh
//! ./scripts/verify-verus.sh
//! ```
//! or directly:
//! ```sh
//! verus --crate-type=lib proofs/lib.rs
//! ```

pub mod bounds_and_multiple;
pub mod coverage_bijection;
pub mod dirty_and_profile;
pub mod engine_rollback_and_retries;
pub mod json_bounded_and_utf8;
pub mod lookup_and_dates;
pub mod luhn_credit_card;
pub mod mcp_and_overlay_safety;
pub mod mcp_framing_and_dispatch;
pub mod normalize_idempotence;
pub mod plan_toposort;
pub mod schema_diff_algebra;
pub mod sql_escaping_and_clamp;
pub mod timeseries_stateful;
pub mod weighted_cdf;
pub mod yaml_and_pattern;
