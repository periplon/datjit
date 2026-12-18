//! Reusable test helpers for deterministic `datjit` fixture generation and
//! golden JSON snapshot assertions.
//!
//! Set `UPDATE_GOLDENS=1` in the environment to refresh golden files in place
//! when running [`assert_golden_json`].

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use indexmap::IndexMap;

use datjit_core::ports::{GenerateOptions, GeneratedDataSet};
use datjit_core::value::Value;

/// Parse, validate, and generate a [`GeneratedDataSet`] from `schema`.
///
/// Panics with a clear diagnostic pointing at the caller if any stage fails.
#[track_caller]
pub fn must_generate(schema: &str, opts: &GenerateOptions) -> GeneratedDataSet {
    match datjit::generate_string(schema, opts) {
        Ok((ds, _)) => ds,
        Err(err) => panic!("datjit-test: failed to generate schema: {err}"),
    }
}

/// Parse, validate, generate, and return rows for `entity`.
///
/// Panics with a clear diagnostic pointing at the caller if generation fails or
/// `entity` is absent from the generated dataset.
#[track_caller]
pub fn must_rows(
    schema: &str,
    entity: &str,
    opts: &GenerateOptions,
) -> Vec<IndexMap<String, Value>> {
    match datjit::generate_rows_string(schema, entity, opts) {
        Ok(rows) => rows,
        Err(err) => panic!("datjit-test: failed to generate rows for {entity:?}: {err}"),
    }
}

/// Write the deterministic pretty JSON generated from `schema` to `golden_path`,
/// creating parent directories as needed.
#[track_caller]
pub fn update_golden_json(golden_path: impl AsRef<Path>, schema: &str, opts: &GenerateOptions) {
    let path = golden_path.as_ref();
    let got = generate_pretty_json(schema, opts);
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(err) = fs::create_dir_all(parent) {
                panic!(
                    "datjit-test: failed to create golden directory {}: {err}",
                    parent.display()
                );
            }
        }
    }
    if let Err(err) = fs::write(path, got.as_bytes()) {
        panic!(
            "datjit-test: failed to write golden {}: {err}",
            path.display()
        );
    }
}

/// Assert that the deterministic pretty JSON generated from `schema` matches
/// the snapshot stored at `golden_path` byte-for-byte.
///
/// When `UPDATE_GOLDENS=1` (or `true`) is set in the environment, writes the
/// freshly generated snapshot to `golden_path` instead of failing.
#[track_caller]
pub fn assert_golden_json(golden_path: impl AsRef<Path>, schema: &str, opts: &GenerateOptions) {
    let path = golden_path.as_ref();
    if should_update_goldens() {
        update_golden_json(path, schema, opts);
        return;
    }

    let got = generate_pretty_json(schema, opts);
    let want = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) => panic!(
            "datjit-test: failed to read golden {} ({err}); run with UPDATE_GOLDENS=1 to create it",
            path.display()
        ),
    };

    if got != want {
        let diff = format_line_diff(&want, &got);
        panic!(
            "datjit-test: golden JSON mismatch for {}\n\
             Run with UPDATE_GOLDENS=1 to refresh snapshots.\n\n{diff}",
            path.display()
        );
    }
}

fn should_update_goldens() -> bool {
    std::env::var("UPDATE_GOLDENS")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

#[track_caller]
fn generate_pretty_json(schema: &str, opts: &GenerateOptions) -> String {
    match datjit::generate_json_string(schema, opts) {
        Ok(json) => json,
        Err(err) => panic!("datjit-test: failed to generate JSON: {err}"),
    }
}

/// Produce a compact, deterministic unified-style line diff highlighting the
/// first differing region between `want` and `got`.
fn format_line_diff(want: &str, got: &str) -> String {
    let want_lines: Vec<&str> = want.lines().collect();
    let got_lines: Vec<&str> = got.lines().collect();
    let max_len = want_lines.len().max(got_lines.len());

    let mut out = String::new();
    let mut diffs_shown = 0usize;
    const MAX_DIFF_LINES: usize = 40;

    for idx in 0..max_len {
        let w = want_lines.get(idx).copied();
        let g = got_lines.get(idx).copied();
        if w != g {
            if diffs_shown == 0 {
                let _ = writeln!(out, "--- want ({} lines)", want_lines.len());
                let _ = writeln!(out, "+++ got ({} lines)", got_lines.len());
                let _ = writeln!(out, "@@ first difference at line {} @@", idx + 1);
            }
            if diffs_shown >= MAX_DIFF_LINES {
                let _ = writeln!(out, "... (additional differing lines omitted)");
                break;
            }
            if let Some(line) = w {
                let _ = writeln!(out, "-{:>4}: {line}", idx + 1);
            }
            if let Some(line) = g {
                let _ = writeln!(out, "+{:>4}: {line}", idx + 1);
            }
            diffs_shown += 1;
        }
    }

    if diffs_shown == 0 && want != got {
        let _ = writeln!(
            out,
            "content differs only in trailing newline/line endings (want {} bytes, got {} bytes)",
            want.len(),
            got.len()
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
domain: test_helpers
seed: 42
volume:
  User: 2
entities:
  User:
    id: uuid @primary
    name: person.full
"#;

    #[test]
    fn must_generate_and_must_rows_succeed() {
        let opts = GenerateOptions {
            seed: Some(42),
            ..Default::default()
        };
        let ds = must_generate(SAMPLE, &opts);
        assert_eq!(ds.entities["User"].row_count(), 2);

        let rows = must_rows(SAMPLE, "User", &opts);
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn update_and_assert_golden_roundtrip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join("sample.json");
        let opts = GenerateOptions {
            seed: Some(42),
            ..Default::default()
        };
        update_golden_json(&path, SAMPLE, &opts);
        assert_golden_json(&path, SAMPLE, &opts);
    }

    #[test]
    #[should_panic(expected = "golden JSON mismatch")]
    fn assert_golden_panics_on_mismatch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("mismatch.json");
        fs::write(&path, "{\n  \"User\": []\n}\n").expect("write");
        let opts = GenerateOptions {
            seed: Some(42),
            ..Default::default()
        };
        assert_golden_json(&path, SAMPLE, &opts);
    }
}
