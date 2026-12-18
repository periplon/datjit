//! Deterministic golden JSON snapshot regression suite driven by `datjit-test`.
//!
//! Every valid `*.yaml` schema under `tests/fixtures/` (everything except
//! `invalid.yaml`) is auto-discovered in deterministic sorted order, generated
//! with seed `42`, and asserted byte-for-byte against `tests/golden/<stem>.json`.
//! `profiles.yaml` is additionally snapshotted under `GenerationProfile::Edge`
//! (`profile_edge.json`) and `GenerationProfile::Hostile` (`profile_hostile.json`).
//!
//! ## Snapshot size policy
//! Fixtures run with their schema-declared volumes unless their default pretty
//! JSON output exceeds ~50 KiB (`gl_string_rules.yaml` at ~174 KiB and
//! `project_management.yaml` at ~70 KiB). Those two fixtures use small
//! deterministic volume overrides in [`volume_overrides_for_fixture`] so the
//! checked-in snapshot suite stays compact and fast while exercising every
//! entity and relationship.
//!
//! Refresh checked-in snapshots intentionally via:
//! `UPDATE_GOLDENS=1 cargo test -p datjit --test golden_test` (or `just update-golden`).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use datjit::{GenerateOptions, GenerationProfile};
use datjit_test::assert_golden_json;

/// Seed used for all checked-in golden snapshots.
const GOLDEN_SEED: u64 = 42;

/// Soft byte ceiling enforced on checked-in golden snapshots to keep diffs crisp.
const MAX_GOLDEN_BYTES: u64 = 55 * 1024;

/// Fixtures intentionally excluded from golden generation (expected to fail
/// parsing or validation).
const SKIPPED_FIXTURES: &[&str] = &["invalid.yaml"];

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn fixtures_dir() -> PathBuf {
    workspace_root().join("tests").join("fixtures")
}

fn golden_dir() -> PathBuf {
    workspace_root().join("tests").join("golden")
}

fn golden_path(name: &str) -> PathBuf {
    golden_dir().join(name)
}

fn discover_fixtures() -> Vec<PathBuf> {
    let dir = fixtures_dir();
    let mut paths: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read fixtures dir {}: {e}", dir.display()))
        .map(|entry| {
            entry
                .unwrap_or_else(|e| panic!("read dir entry: {e}"))
                .path()
        })
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("yaml"))
        .filter(|path| {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            !SKIPPED_FIXTURES.contains(&name)
        })
        .collect();
    paths.sort();
    assert!(
        !paths.is_empty(),
        "no YAML fixtures discovered under {}",
        dir.display()
    );
    paths
}

/// Deterministic volume overrides applied ONLY to fixtures whose default
/// schema volumes would otherwise exceed ~50 KiB of pretty-printed JSON.
fn volume_overrides_for_fixture(stem: &str) -> &'static [(&'static str, usize)] {
    match stem {
        "gl_string_rules" => &[
            ("Region", 3),
            ("Agent", 5),
            ("Policyholder", 6),
            ("Policy", 8),
            ("Claim", 12),
            ("ClaimLine", 16),
        ],
        "project_management" => &[
            ("Organization", 3),
            ("User", 10),
            ("Project", 6),
            ("Task", 20),
        ],
        _ => &[],
    }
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

fn assert_golden_within_budget(target: &Path, schema: &str, opts: &GenerateOptions) {
    assert_golden_json(target, schema, opts);

    let size = fs::metadata(target)
        .unwrap_or_else(|e| panic!("stat golden {}: {e}", target.display()))
        .len();
    assert!(
        size <= MAX_GOLDEN_BYTES,
        "golden {} is {size} bytes (exceeds {MAX_GOLDEN_BYTES}-byte budget); \
         add a volume override in volume_overrides_for_fixture",
        target.display()
    );
}

#[test]
fn golden_all_fixtures() {
    let fixtures = discover_fixtures();
    assert!(
        fixtures.len() >= 30,
        "expected at least 30 valid fixtures, found {}",
        fixtures.len()
    );

    for path in fixtures {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_else(|| panic!("non-UTF-8 fixture stem: {}", path.display()));
        let schema = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read fixture {}: {e}", path.display()));
        let opts = seed_opts(GOLDEN_SEED, volume_overrides_for_fixture(stem));
        let target = golden_path(&format!("{stem}.json"));
        assert_golden_within_budget(&target, &schema, &opts);
    }
}

#[test]
fn golden_profiles_edge_and_hostile() {
    let path = fixtures_dir().join("profiles.yaml");
    let schema = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read fixture {}: {e}", path.display()));

    for (profile, filename) in [
        (GenerationProfile::Edge, "profile_edge.json"),
        (GenerationProfile::Hostile, "profile_hostile.json"),
    ] {
        let mut opts = seed_opts(GOLDEN_SEED, &[]);
        opts.profile = Some(profile);
        let target = golden_path(filename);
        assert_golden_within_budget(&target, &schema, &opts);
    }
}

#[test]
fn golden_directory_has_no_orphan_snapshots() {
    let mut expected: BTreeSet<String> = discover_fixtures()
        .into_iter()
        .map(|p| {
            let stem = p
                .file_stem()
                .and_then(|s| s.to_str())
                .expect("utf-8 fixture stem");
            format!("{stem}.json")
        })
        .collect();
    expected.insert("profile_edge.json".to_string());
    expected.insert("profile_hostile.json".to_string());

    let actual: BTreeSet<String> = fs::read_dir(golden_dir())
        .expect("read golden dir")
        .map(|entry| entry.expect("dir entry").path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
        .map(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .expect("utf-8 golden filename")
                .to_string()
        })
        .collect();

    let updating = std::env::var("UPDATE_GOLDENS")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    if updating {
        // When updating in parallel with the other tests, newly created files
        // may still be flushing; only verify no unexpected/orphan files exist.
        let orphans: Vec<&String> = actual.difference(&expected).collect();
        assert!(
            orphans.is_empty(),
            "unexpected orphan golden files in tests/golden/: {orphans:?}"
        );
    } else {
        assert_eq!(
            actual, expected,
            "tests/golden/ snapshots must match discovered fixtures + profile_edge/profile_hostile"
        );
    }
}
