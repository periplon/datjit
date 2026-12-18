//! Deterministic golden JSON snapshot regression suite driven by `datjit-test`.
//!
//! Refresh checked-in snapshots intentionally via:
//! `UPDATE_GOLDENS=1 cargo test -p datjit --test golden_test` (or `just update-golden`).

use std::fs;
use std::path::PathBuf;

use datjit::{GenerateOptions, GenerationProfile};
use datjit_test::assert_golden_json;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn fixture_yaml(name: &str) -> String {
    let path = workspace_root().join("tests").join("fixtures").join(name);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read fixture {}: {e}", path.display()))
}

fn golden_path(name: &str) -> PathBuf {
    workspace_root().join("tests").join("golden").join(name)
}

fn seed_opts(seed: u64, volumes: &[(&str, usize)]) -> GenerateOptions {
    let mut opts = GenerateOptions {
        seed: Some(seed),
        ..Default::default()
    };
    for &(entity, count) in volumes {
        opts.volumes.insert(entity.to_string(), count);
    }
    opts
}

#[test]
fn golden_minimal() {
    let schema = fixture_yaml("minimal.yaml");
    let opts = seed_opts(42, &[("User", 5)]);
    assert_golden_json(golden_path("minimal.json"), &schema, &opts);
}

#[test]
fn golden_polymorphic() {
    let schema = fixture_yaml("polymorphic.yaml");
    let opts = seed_opts(42, &[("User", 3), ("Org", 2), ("Comment", 5)]);
    assert_golden_json(golden_path("polymorphic.json"), &schema, &opts);
}

#[test]
fn golden_indexes() {
    let schema = fixture_yaml("indexes.yaml");
    let opts = seed_opts(42, &[]);
    assert_golden_json(golden_path("indexes.json"), &schema, &opts);
}

#[test]
fn golden_time_series() {
    let schema = fixture_yaml("time_series.yaml");
    let opts = seed_opts(42, &[("Metric", 6), ("Control", 3)]);
    assert_golden_json(golden_path("time_series.json"), &schema, &opts);
}

#[test]
fn golden_dirty_data() {
    let schema = fixture_yaml("dirty_data.yaml");
    let opts = seed_opts(42, &[("Customer", 5), ("Order", 5)]);
    assert_golden_json(golden_path("dirty_data.json"), &schema, &opts);
}

#[test]
fn golden_schema_fidelity() {
    let schema = fixture_yaml("schema_fidelity.yaml");
    let opts = seed_opts(
        42,
        &[
            ("User", 4),
            ("Plant", 3),
            ("Material", 4),
            ("PurchaseOrder", 6),
        ],
    );
    assert_golden_json(golden_path("schema_fidelity.json"), &schema, &opts);
}

#[test]
fn golden_profiles_realistic_edge_hostile() {
    let schema = fixture_yaml("profiles.yaml");
    for (profile, filename) in [
        (GenerationProfile::Realistic, "profile_realistic.json"),
        (GenerationProfile::Edge, "profile_edge.json"),
        (GenerationProfile::Hostile, "profile_hostile.json"),
    ] {
        let mut opts = seed_opts(42, &[("Account", 5), ("Device", 3)]);
        opts.profile = Some(profile);
        assert_golden_json(golden_path(filename), &schema, &opts);
    }
}
