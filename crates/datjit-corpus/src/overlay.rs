//! Arbitrary JSON corpus overlay loading, key validation, deterministic weighted
//! sampling, and atomic `--source key=url` overlay updating.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use datjit_core::error::DatjitError;
use datjit_core::ports::CorpusEntry;
use datjit_core::value::Value;
use indexmap::IndexMap;
use rand::Rng;
use serde::Serialize;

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

/// Canonical underscore filename for a corpus key (e.g. `custom.widget` -> `custom_widget.json`).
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

/// Parse a `key=url` source specification.
pub fn parse_overlay_source(raw: &str) -> Result<(String, String), DatjitError> {
    let Some((key, url)) = raw.split_once('=') else {
        return Err(DatjitError::Corpus(format!(
            "invalid corpus source {raw:?} (expected key=url)"
        )));
    };
    let key = key.trim();
    let url = url.trim();
    if key.is_empty() || url.is_empty() {
        return Err(DatjitError::Corpus(format!(
            "invalid corpus source {raw:?} (key and url are required)"
        )));
    }
    if !valid_overlay_key(key) {
        return Err(DatjitError::Corpus(format!(
            "invalid corpus source key {key:?}"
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

#[derive(Serialize)]
struct NormalizedOverlayEntry<'a> {
    name: &'a str,
    weight: f64,
}

/// Download, validate, and atomically install `--source key=url` JSON overlays into
/// `<overlay_dir>/data/<key_underscored>.json`.
///
/// Enforces a 16 MiB per-source size cap, 30s HTTP timeout, strict key validation
/// (no path traversal), and atomic temp-file + rename persistence.
pub fn update_overlay_sources(
    overlay_dir: &Path,
    sources: &[(String, String)],
) -> Result<Vec<String>, DatjitError> {
    if sources.is_empty() {
        return Err(DatjitError::Corpus(
            "no corpus overlay sources configured".into(),
        ));
    }

    let data_dir = overlay_dir.join("data");
    std::fs::create_dir_all(&data_dir)?;

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(OVERLAY_DOWNLOAD_TIMEOUT_SECS))
        .build()
        .map_err(|e| DatjitError::Corpus(format!("create HTTP client: {e}")))?;

    let mut updated = Vec::with_capacity(sources.len());
    for (raw_key, raw_url) in sources {
        let key = raw_key.trim();
        let url = raw_url.trim();
        if key.is_empty() || url.is_empty() {
            return Err(DatjitError::Corpus(
                "invalid corpus source: key and url are required".into(),
            ));
        }
        if !valid_overlay_key(key) {
            return Err(DatjitError::Corpus(format!(
                "invalid corpus source key {key:?}"
            )));
        }

        let payload = download_overlay(&client, url)
            .map_err(|e| DatjitError::Corpus(format!("download {key}: {e}")))?;
        let entries = parse_overlay_entries(&payload)
            .map_err(|e| DatjitError::Corpus(format!("parse {key}: {e}")))?;

        let normalized: Vec<NormalizedOverlayEntry<'_>> = entries
            .iter()
            .map(|e| NormalizedOverlayEntry {
                name: &e.value,
                weight: effective_weight(e.weight),
            })
            .collect();

        let mut encoded = serde_json::to_vec_pretty(&normalized)
            .map_err(|e| DatjitError::Corpus(format!("encode {key}: {e}")))?;
        encoded.push(b'\n');

        let target = data_dir.join(corpus_filename(key));
        atomic_write(&target, &encoded)
            .map_err(|e| DatjitError::Corpus(format!("write {key}: {e}")))?;
        updated.push(key.to_string());
    }

    Ok(updated)
}

fn download_overlay(client: &reqwest::blocking::Client, url: &str) -> Result<Vec<u8>, DatjitError> {
    let resp = client
        .get(url)
        .send()
        .map_err(|e| DatjitError::Corpus(e.to_string()))?;

    let status = resp.status();
    let mut limited = resp.take((MAX_OVERLAY_DOWNLOAD_BYTES + 1) as u64);
    let mut buf = Vec::new();
    limited
        .read_to_end(&mut buf)
        .map_err(|e| DatjitError::Corpus(e.to_string()))?;

    if buf.len() > MAX_OVERLAY_DOWNLOAD_BYTES {
        return Err(DatjitError::Corpus(format!(
            "response exceeded {} byte limit",
            MAX_OVERLAY_DOWNLOAD_BYTES
        )));
    }
    if !status.is_success() {
        let body = String::from_utf8_lossy(&buf);
        return Err(DatjitError::Corpus(format!("{status}: {}", body.trim())));
    }
    Ok(buf)
}

/// Atomically write `data` to `path` via a sibling temporary file + rename.
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<(), DatjitError> {
    let parent = path
        .parent()
        .ok_or_else(|| DatjitError::Corpus(format!("path has no parent: {}", path.display())))?;
    std::fs::create_dir_all(parent)?;

    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(data)?;
    tmp.flush()?;
    tmp.persist(path)
        .map_err(|e| DatjitError::Corpus(format!("atomic rename failed: {}", e.error)))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;
    use rand_chacha::ChaCha8Rng;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::thread;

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

    #[test]
    fn test_atomic_write_creates_and_replaces_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data").join("custom_widget.json");
        atomic_write(&path, b"[\"first\"]\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[\"first\"]\n");

        atomic_write(&path, b"[\"second\"]\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[\"second\"]\n");

        // No leftover temp files in directory.
        let count = std::fs::read_dir(dir.path().join("data")).unwrap().count();
        assert_eq!(count, 1);
    }

    #[test]
    fn test_update_overlay_sources_downloads_validates_and_writes_atomically() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&mut stream);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
            }
            let body = r#"["WidgetB", {"name": "WidgetA", "weight": 3.0}]"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        });

        let tmp = tempfile::tempdir().unwrap();
        let updated = update_overlay_sources(
            tmp.path(),
            &[(
                "custom.widget".to_string(),
                format!("http://{addr}/widgets.json"),
            )],
        )
        .unwrap();
        server.join().unwrap();

        assert_eq!(updated, vec!["custom.widget"]);
        let written = std::fs::read(tmp.path().join("data").join("custom_widget.json")).unwrap();
        let entries = parse_overlay_entries(&written).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].value, "WidgetA");
        assert_eq!(entries[0].weight, Some(3.0));
        assert_eq!(entries[1].value, "WidgetB");
        assert_eq!(entries[1].weight, Some(1.0));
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
        // Non-2xx status error
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&mut stream);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
            }
            let body = "upstream error";
            let resp = format!(
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        });

        let tmp = tempfile::tempdir().unwrap();
        let err = update_overlay_sources(
            tmp.path(),
            &[("custom.fail".to_string(), format!("http://{addr}/fail"))],
        )
        .unwrap_err();
        server.join().unwrap();
        assert!(err.to_string().contains("500"), "unexpected error: {err}");

        // 16 MiB download overflow rejection
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&mut stream);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
            }
            let total_len = MAX_OVERLAY_DOWNLOAD_BYTES + 64;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {total_len}\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(header.as_bytes());
            let chunk = vec![b' '; 64 * 1024];
            let mut remaining = total_len;
            while remaining > 0 {
                let n = remaining.min(chunk.len());
                if stream.write_all(&chunk[..n]).is_err() {
                    break;
                }
                remaining -= n;
            }
        });

        let err = update_overlay_sources(
            tmp.path(),
            &[("custom.huge".to_string(), format!("http://{addr}/huge"))],
        )
        .unwrap_err();
        server.join().unwrap();
        assert!(
            err.to_string().contains("byte limit"),
            "expected byte limit error, got: {err}"
        );
    }
}
