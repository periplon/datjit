//! Arbitrary JSON corpus overlay loading, key validation, deterministic weighted
//! sampling, and atomic `--source key=url` overlay updating.

use std::path::PathBuf;

use datjit_core::error::DatjitError;
use datjit_core::ports::CorpusEntry;
use datjit_core::value::Value;
use indexmap::IndexMap;
use rand::Rng;

/// Maximum permitted download size for a single overlay JSON source (16 MiB).
pub const MAX_OVERLAY_DOWNLOAD_BYTES: usize = 16 * 1024 * 1024;

/// HTTP download timeout for overlay updates (30 seconds).
pub const OVERLAY_DOWNLOAD_TIMEOUT_SECS: u64 = 30;

/// Resolve the default writable corpus overlay directory.
///
/// Precedence:
/// 1. `DATJIT_CORPUS_DIR`
/// 2. `$XDG_DATA_HOME/datjit/corpus`
/// 3. `~/.datjit/corpus` (`HOME` or `USERPROFILE`)
/// 4. `./.datjit/corpus`
pub fn default_overlay_dir() -> PathBuf {
    resolve_overlay_dir(
        std::env::var_os("DATJIT_CORPUS_DIR"),
        std::env::var_os("XDG_DATA_HOME"),
        std::env::var_os("HOME"),
        std::env::var_os("USERPROFILE"),
    )
}

fn resolve_overlay_dir(
    datjit_corpus_dir: Option<std::ffi::OsString>,
    xdg_data_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
    userprofile: Option<std::ffi::OsString>,
) -> PathBuf {
    if let Some(dir) = datjit_corpus_dir.filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(xdg) = xdg_data_home.filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("datjit").join("corpus");
    }
    if let Some(home) = home
        .filter(|v| !v.is_empty())
        .or_else(|| userprofile.filter(|v| !v.is_empty()))
    {
        return PathBuf::from(home).join(".datjit").join("corpus");
    }
    PathBuf::from(".").join(".datjit").join("corpus")
}

/// Validate a locale identifier (e.g. `"en-US"`, `"es_ES"`, `"fr"`).
///
/// Must be non-empty and consist solely of ASCII alphanumeric characters, `-`, or `_`,
/// preventing path traversal (`/`, `\`, `..`, `\0`).
pub fn valid_locale(locale: &str) -> bool {
    !locale.is_empty()
        && locale
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Validate a corpus overlay key against `[A-Za-z][A-Za-z0-9_]*(\.[A-Za-z][A-Za-z0-9_]*)*`.
///
/// Rejects path traversal (`..`, `/`, `\`, `\0`), leading digits/underscores, and empty segments.
pub fn valid_overlay_key(key: &str) -> bool {
    if key.is_empty() {
        return false;
    }
    for segment in key.split('.') {
        let mut chars = segment.chars();
        let Some(first) = chars.next() else {
            return false;
        };
        if !first.is_ascii_alphabetic() {
            return false;
        }
        if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return false;
        }
    }
    true
}

/// Underscore filename for a corpus key (e.g. `custom.widget` -> `custom_widget.json`).
///
/// Different keys can share it, so new files are named after the key itself
/// (`custom.widget.json`); this form is still read.
pub fn corpus_filename(key: &str) -> String {
    format!("{}.json", key.replace('.', "_"))
}

/// Return the effective sampling weight, treating missing, non-positive, or non-finite weights as `1.0`.
pub fn effective_weight(weight: Option<f64>) -> f64 {
    match weight {
        Some(w) if w.is_finite() && w > 0.0 => w,
        _ => 1.0,
    }
}

/// Parse an overlay JSON array mixing bare strings (`"Sofia"`) and weighted objects
/// (`{"name": "Maria", "weight": 2.0}` or `{"value": "Maria", "weight": 2.0}`).
///
/// - Non-positive or non-finite weights are normalized to `1.0`.
/// - Empty strings/names are skipped.
/// - Output entries are stably sorted alphabetically by value for deterministic weighted sampling.
pub fn parse_overlay_entries(raw: &[u8]) -> Result<Vec<CorpusEntry>, DatjitError> {
    let parsed: serde_json::Value = serde_json::from_slice(raw)
        .map_err(|e| DatjitError::Corpus(format!("invalid overlay JSON: {e}")))?;
    overlay_entries(&parsed)
}

/// [`parse_overlay_entries`] for JSON that is already parsed.
pub(crate) fn overlay_entries(parsed: &serde_json::Value) -> Result<Vec<CorpusEntry>, DatjitError> {
    let items = parsed
        .as_array()
        .ok_or_else(|| DatjitError::Corpus("overlay JSON must be a top-level array".into()))?;

    let mut entries = Vec::with_capacity(items.len());
    for item in items {
        match item {
            serde_json::Value::String(s) => {
                if s.is_empty() {
                    continue;
                }
                entries.push(CorpusEntry {
                    value: s.clone(),
                    weight: Some(1.0),
                    meta: None,
                });
            }
            serde_json::Value::Object(map) => {
                let name = map
                    .get("name")
                    .or_else(|| map.get("value"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if name.is_empty() {
                    continue;
                }
                let raw_weight = match map.get("weight") {
                    None | Some(serde_json::Value::Null) => None,
                    Some(serde_json::Value::Number(n)) => n.as_f64(),
                    Some(other) => {
                        return Err(DatjitError::Corpus(format!(
                            "overlay entry weight must be numeric, got: {other}"
                        )));
                    }
                };
                let weight = effective_weight(raw_weight);

                let mut meta = IndexMap::new();
                for (k, v) in map {
                    if k == "name" || k == "value" || k == "weight" {
                        continue;
                    }
                    if let Some(val) = json_to_meta_value(v) {
                        meta.insert(k.clone(), val);
                    }
                }
                entries.push(CorpusEntry {
                    value: name.to_string(),
                    weight: Some(weight),
                    meta: if meta.is_empty() { None } else { Some(meta) },
                });
            }
            other => {
                return Err(DatjitError::Corpus(format!(
                    "unexpected overlay entry token: {other}"
                )));
            }
        }
    }

    // Stable alphabetical sort guarantees deterministic weighted sampling regardless of input order.
    entries.sort_by(|a, b| a.value.cmp(&b.value));
    Ok(entries)
}

/// Message of `error` without the prefix that [`DatjitError`] would repeat when nested.
pub(crate) fn reason(error: DatjitError) -> String {
    match error {
        DatjitError::Corpus(message) => message,
        other => other.to_string(),
    }
}

fn json_to_meta_value(v: &serde_json::Value) -> Option<Value> {
    match v {
        serde_json::Value::Null => Some(Value::Null),
        serde_json::Value::Bool(b) => Some(Value::Bool(*b)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(Value::Int(i))
            } else {
                n.as_f64().map(Value::Float)
            }
        }
        serde_json::Value::String(s) => Some(Value::String(s.clone())),
        _ => None,
    }
}

/// Sample a single entry value using deterministic weighted selection.
pub fn sample_weighted_entries(
    entries: &[CorpusEntry],
    rng: &mut dyn rand::RngCore,
) -> Option<String> {
    if entries.is_empty() {
        return None;
    }
    let total: f64 = entries.iter().map(|e| effective_weight(e.weight)).sum();
    if !total.is_finite() || total <= 0.0 {
        return Some(entries[0].value.clone());
    }
    let mut pick = rng.gen_range(0.0..total);
    for entry in entries {
        let w = effective_weight(entry.weight);
        if pick < w {
            return Some(entry.value.clone());
        }
        pick -= w;
    }
    entries.last().map(|e| e.value.clone())
}

/// `text` for an error message, without anything that follows a URL scheme: a URL can hold
/// credentials.
fn without_url(text: &str) -> String {
    match text.split_once("://") {
        Some((before, _)) => format!("{before}://..."),
        None => text.to_string(),
    }
}

/// Parse a `key=url` source specification.
pub fn parse_overlay_source(raw: &str) -> Result<(String, String), DatjitError> {
    let Some((key, url)) = raw.split_once('=') else {
        return Err(DatjitError::Corpus(format!(
            "invalid corpus source {:?} (expected key=url)",
            without_url(raw)
        )));
    };
    let key = key.trim();
    let url = url.trim();
    if key.is_empty() || url.is_empty() {
        return Err(DatjitError::Corpus(format!(
            "invalid corpus source {:?} (key and url are required)",
            without_url(raw)
        )));
    }
    if !valid_overlay_key(key) {
        return Err(DatjitError::Corpus(format!(
            "invalid corpus source key {:?}",
            without_url(key)
        )));
    }
    Ok((key.to_string(), url.to_string()))
}

/// Read configured `key=url` overlay sources from `DATJIT_CORPUS_SOURCES` and `DATJIT_CORPUS_SOURCE`.
pub fn default_overlay_sources_from_env() -> Result<Vec<(String, String)>, DatjitError> {
    let mut out = Vec::new();
    if let Ok(multi) = std::env::var("DATJIT_CORPUS_SOURCES") {
        for part in multi.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            out.push(parse_overlay_source(part)?);
        }
    }
    if let Ok(single) = std::env::var("DATJIT_CORPUS_SOURCE") {
        let trimmed = single.trim();
        if !trimmed.is_empty() {
            out.push(parse_overlay_source(trimmed)?);
        }
    }
    Ok(out)
}

/// Download, validate, and install `--source key=url` JSON overlays into
/// `<overlay_dir>/data/<key>.json`.
///
/// Enforces a 16 MiB per-source size cap, 30s HTTP timeout and strict key validation (no
/// path traversal), and rejects lists without entries. The overlays are installed together
/// once all of them are valid: if any source fails, no file changes.
#[cfg(feature = "updater")]
pub fn update_overlay_sources(
    overlay_dir: &std::path::Path,
    sources: &[(String, String)],
) -> Result<Vec<String>, DatjitError> {
    if sources.is_empty() {
        return Err(DatjitError::Corpus(
            "no corpus overlay sources configured".into(),
        ));
    }
    for (key, url) in sources {
        if key.trim().is_empty() || url.trim().is_empty() {
            return Err(DatjitError::Corpus(
                "invalid corpus source: key and url are required".into(),
            ));
        }
        if !valid_overlay_key(key.trim()) {
            return Err(DatjitError::Corpus(format!(
                "invalid corpus source key {:?}",
                without_url(key.trim())
            )));
        }
    }
    reject_keys_that_differ_in_case(&overlay_dir.join("data"), sources)?;

    let timeout = std::time::Duration::from_secs(OVERLAY_DOWNLOAD_TIMEOUT_SECS);
    let fetch = crate::fetch::Fetcher::new(timeout, &|_| {})?;
    let mut files = Vec::with_capacity(sources.len());
    for (key, url) in sources {
        let key = key.trim();
        let content = download_overlay(&fetch, url.trim())
            .map_err(|e| DatjitError::Corpus(format!("corpus source {key}: {}", reason(e))))?;
        files.push((key, content));
    }

    let mut staging = crate::install::Staging::new(overlay_dir)?;
    for (key, content) in &files {
        staging.add(&format!("data/{key}.json"), content)?;
    }
    staging.commit()?;
    Ok(files.iter().map(|(key, _)| key.to_string()).collect())
}

/// `custom.a` and `custom.A` are different keys, but one file where the file system ignores
/// case, and installing one would replace the data of the other.
#[cfg(feature = "updater")]
fn reject_keys_that_differ_in_case(
    data_dir: &std::path::Path,
    sources: &[(String, String)],
) -> Result<(), DatjitError> {
    let mut installed: Vec<String> = std::fs::read_dir(data_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter_map(|name| name.strip_suffix(".json").map(String::from))
        .collect();
    installed.sort();
    let keys: Vec<&str> = sources.iter().map(|(key, _)| key.trim()).collect();
    for key in &keys {
        let differs = |other: &&str| other.eq_ignore_ascii_case(key) && other != key;
        // The file of `key` exists without being listed only under another spelling.
        let shares_file = !installed.iter().any(|name| name == key)
            && data_dir.join(format!("{key}.json")).exists();
        let on_disk = installed.iter().map(String::as_str).filter(|_| shares_file);
        if let Some(other) = keys.iter().copied().chain(on_disk).find(differs) {
            return Err(DatjitError::Corpus(format!(
                "corpus keys {key:?} and {other:?} differ only in case"
            )));
        }
    }
    Ok(())
}

/// Download an overlay and return it as a normalized list of names with weights.
#[cfg(feature = "updater")]
fn download_overlay(fetch: &crate::fetch::Fetcher, url: &str) -> Result<Vec<u8>, DatjitError> {
    let entries =
        parse_overlay_entries(&fetch.get_capped(url, MAX_OVERLAY_DOWNLOAD_BYTES as u64)?)?;
    if entries.is_empty() {
        return Err(DatjitError::Corpus("the list has no entries".into()));
    }
    let entries: Vec<serde_json::Value> = entries
        .iter()
        .map(|e| serde_json::json!({"name": e.value, "weight": effective_weight(e.weight)}))
        .collect();
    let mut encoded = serde_json::to_vec_pretty(&entries)
        .map_err(|e| DatjitError::Corpus(format!("encode overlay: {e}")))?;
    encoded.push(b'\n');
    Ok(encoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;
    use rand_chacha::ChaCha8Rng;

    #[test]
    fn test_valid_overlay_key_and_path_traversal_rejection() {
        for good in [
            "custom.widget",
            "person.first_names",
            "timezones",
            "a.b.c_1",
            "Domain2.Sub_Key3",
        ] {
            assert!(valid_overlay_key(good), "expected valid key: {good}");
        }

        for bad in [
            "",
            ".leading",
            "trailing.",
            "double..dot",
            "../etc/passwd",
            "a/b",
            r"a\b",
            "a\0b",
            "1starts_with_digit",
            "_starts_with_underscore",
            "has-hyphen",
            "has space",
        ] {
            assert!(!valid_overlay_key(bad), "expected invalid key: {bad:?}");
        }
    }

    #[test]
    fn test_parse_overlay_entries_mixed_and_sorted() {
        let raw = br#"[
            {"name": "Zoe", "weight": 0.0},
            "Sofia",
            {"name": "Maria", "weight": 2.5},
            {"name": "Liam", "weight": -4.0},
            {"name": ""},
            ""
        ]"#;
        let entries = parse_overlay_entries(raw).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.value.as_str()).collect();
        assert_eq!(names, vec!["Liam", "Maria", "Sofia", "Zoe"]);
        assert_eq!(entries[0].weight, Some(1.0)); // negative normalized to 1.0
        assert_eq!(entries[1].weight, Some(2.5));
        assert_eq!(entries[2].weight, Some(1.0));
        assert_eq!(entries[3].weight, Some(1.0)); // zero normalized to 1.0
    }

    #[test]
    fn test_parse_overlay_entries_rejects_invalid_tokens() {
        assert!(parse_overlay_entries(br#"{"not": "an array"}"#).is_err());
        assert!(parse_overlay_entries(br#"[123]"#).is_err());
        assert!(parse_overlay_entries(br#"[true]"#).is_err());
        let err = parse_overlay_entries(br#"[{"name": "Alice", "weight": "bad"}]"#).unwrap_err();
        assert!(err.to_string().contains("weight must be numeric"));
    }

    #[test]
    fn test_valid_locale_and_default_overlay_dir_precedence() {
        for ok in ["en-US", "es_ES", "fr", "zh-Hans-CN", "pt_BR"] {
            assert!(valid_locale(ok), "expected valid locale: {ok}");
        }
        for bad in [
            "",
            "..",
            "../../etc",
            "/tmp/evil",
            "en/US",
            r"en\US",
            "en\0US",
            "en US",
            "en.US",
        ] {
            assert!(!valid_locale(bad), "expected invalid locale: {bad:?}");
        }

        use std::ffi::OsString;
        let os = OsString::from;
        // 1. DATJIT_CORPUS_DIR wins
        assert_eq!(
            resolve_overlay_dir(
                Some(os("/custom/dir")),
                Some(os("/xdg")),
                Some(os("/home/u")),
                Some(os("/users/u")),
            ),
            PathBuf::from("/custom/dir")
        );
        // 2. XDG_DATA_HOME wins when DATJIT_CORPUS_DIR empty/none
        assert_eq!(
            resolve_overlay_dir(
                Some(os("")),
                Some(os("/xdg")),
                Some(os("/home/u")),
                Some(os("/users/u")),
            ),
            PathBuf::from("/xdg/datjit/corpus")
        );
        // 3. HOME wins over USERPROFILE; empty HOME falls through to USERPROFILE
        assert_eq!(
            resolve_overlay_dir(None, None, Some(os("/home/u")), Some(os("/users/u"))),
            PathBuf::from("/home/u/.datjit/corpus")
        );
        assert_eq!(
            resolve_overlay_dir(None, None, Some(os("")), Some(os("/users/u"))),
            PathBuf::from("/users/u/.datjit/corpus")
        );
        // 4. Fallback ./.datjit/corpus
        assert_eq!(
            resolve_overlay_dir(None, None, None, Some(os(""))),
            PathBuf::from("./.datjit/corpus")
        );
    }

    #[test]
    fn test_sample_weighted_entries_deterministic_and_weighted() {
        let raw = br#"[
            {"name": "Rare", "weight": 1.0},
            {"name": "Common", "weight": 99.0}
        ]"#;
        let entries = parse_overlay_entries(raw).unwrap();
        let mut rng1 = ChaCha8Rng::seed_from_u64(42);
        let mut rng2 = ChaCha8Rng::seed_from_u64(42);
        let mut common_hits = 0usize;
        for _ in 0..200 {
            let v1 = sample_weighted_entries(&entries, &mut rng1).unwrap();
            let v2 = sample_weighted_entries(&entries, &mut rng2).unwrap();
            assert_eq!(v1, v2);
            if v1 == "Common" {
                common_hits += 1;
            }
        }
        assert!(
            common_hits > 170,
            "expected Common to dominate: {common_hits}"
        );
    }
}

#[cfg(all(test, feature = "updater"))]
mod update_tests {
    use super::*;
    use crate::fetch::test_server::{Route, TestServer};

    fn sources(server: &TestServer, keys: &[(&str, &str)]) -> Vec<(String, String)> {
        keys.iter()
            .map(|(key, path)| (key.to_string(), format!("{}{path}", server.origin())))
            .collect()
    }

    #[test]
    fn test_update_overlay_sources_downloads_validates_and_writes_atomically() {
        let server = TestServer::start(vec![Route::new(
            "/widgets.json",
            r#"["WidgetB", {"name": "WidgetA", "weight": 3.0}]"#,
        )]);
        let tmp = tempfile::tempdir().unwrap();
        let from = sources(&server, &[("custom.widget", "/widgets.json")]);
        let updated = update_overlay_sources(tmp.path(), &from).unwrap();

        assert_eq!(updated, vec!["custom.widget"]);
        let written = std::fs::read(tmp.path().join("data").join("custom.widget.json")).unwrap();
        let entries = parse_overlay_entries(&written).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].value, "WidgetA");
        assert_eq!(entries[0].weight, Some(3.0));
        assert_eq!(entries[1].value, "WidgetB");
        assert_eq!(entries[1].weight, Some(1.0));
    }

    #[test]
    fn test_keys_that_differ_in_dots_get_their_own_files() {
        let server = TestServer::start(vec![
            Route::new("/dot", r#"["dot"]"#),
            Route::new("/line", r#"["line"]"#),
        ]);
        let tmp = tempfile::tempdir().unwrap();
        let from = sources(&server, &[("a.b_c", "/dot"), ("a_b.c", "/line")]);
        update_overlay_sources(tmp.path(), &from).unwrap();
        for (key, value) in [("a.b_c", "dot"), ("a_b.c", "line")] {
            let written = std::fs::read(tmp.path().join(format!("data/{key}.json"))).unwrap();
            assert_eq!(parse_overlay_entries(&written).unwrap()[0].value, value);
        }
    }

    #[test]
    fn test_keys_that_differ_only_in_case_are_refused() {
        let server = TestServer::start(vec![Route::new("/new", r#"["new"]"#)]);
        let tmp = tempfile::tempdir().unwrap();
        let installed = tmp.path().join("data").join("custom.a.json");
        std::fs::create_dir_all(tmp.path().join("data")).unwrap();
        std::fs::write(&installed, r#"["old"]"#).unwrap();
        let both = [("custom.a", "/new"), ("custom.A", "/new")];
        let err = update_overlay_sources(tmp.path(), &sources(&server, &both)).unwrap_err();
        assert!(err.to_string().contains("only in case"), "{err}");

        // On its own the second key is fine unless it would land in the file of the first.
        let ignores_case = tmp.path().join("DATA").exists();
        let updated = update_overlay_sources(tmp.path(), &sources(&server, &both[1..]));
        assert_eq!(updated.is_err(), ignores_case, "{updated:?}");
        let kept = std::fs::read_to_string(&installed).unwrap();
        assert_eq!(kept, r#"["old"]"#);
    }

    #[test]
    fn test_source_errors_hide_credentials() {
        for raw in [
            "https://me:secret@host/list.json",
            "https://me:secret@host/list.json?a=b",
            "=https://me:secret@host/list.json",
            "bad key=https://me:secret@host/list.json",
        ] {
            let err = parse_overlay_source(raw).unwrap_err().to_string();
            assert!(!err.contains("secret"), "{err}");
        }
    }

    #[test]
    fn test_one_bad_overlay_source_changes_nothing() {
        let server = TestServer::start(vec![
            Route::new("/good", r#"["new"]"#),
            Route::new("/empty", "[]"),
            Route::new("/page", "<html></html>"),
            Route::new("/cut", r#"["new"]"#).cut_off(),
        ]);
        let tmp = tempfile::tempdir().unwrap();
        let good = tmp.path().join("data").join("custom.good.json");
        update_overlay_sources(tmp.path(), &sources(&server, &[("custom.good", "/good")])).unwrap();
        std::fs::write(&good, r#"["old"]"#).unwrap();

        for bad in ["/empty", "/page", "/cut", "/missing"] {
            let from = sources(&server, &[("custom.good", "/good"), ("custom.bad", bad)]);
            let err = update_overlay_sources(tmp.path(), &from).unwrap_err();
            assert!(err.to_string().contains("custom.bad"), "{bad}: {err}");
            assert_eq!(std::fs::read_to_string(&good).unwrap(), r#"["old"]"#);
            let left: Vec<_> = std::fs::read_dir(tmp.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .filter(|name| name != crate::install::LOCK_FILE)
                .collect();
            assert_eq!(left, ["data"], "{bad}");
        }
    }

    #[test]
    fn test_update_overlay_sources_rejects_traversal_key() {
        let tmp = tempfile::tempdir().unwrap();
        let err = update_overlay_sources(
            tmp.path(),
            &[("../escape".to_string(), "http://127.0.0.1:1/x".to_string())],
        )
        .unwrap_err();
        assert!(err.to_string().contains("invalid corpus source key"));
    }

    #[test]
    fn test_update_overlay_sources_non_2xx_and_16_mib_cap() {
        let server = TestServer::start(vec![
            Route::new("/fail", r#"["upstream error"]"#).status(500),
            Route::new("/huge", vec![b' '; MAX_OVERLAY_DOWNLOAD_BYTES + 64]),
        ]);
        let tmp = tempfile::tempdir().unwrap();
        for (path, problem) in [("/fail", "500"), ("/huge", "byte limit")] {
            let from = sources(&server, &[("custom.fail", path)]);
            let err = update_overlay_sources(tmp.path(), &from).unwrap_err();
            assert!(err.to_string().contains(problem), "unexpected error: {err}");
        }
    }
}
