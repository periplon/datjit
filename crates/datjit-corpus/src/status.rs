//! What is installed in a corpus directory.

use std::fs;
use std::path::PathBuf;

use datjit_core::error::DatjitError;

/// Status of the local corpus installation.
pub struct CorpusStatus {
    pub corpus_dir: PathBuf,
    pub installed_locales: Vec<String>,
    pub installed_files: Vec<(String, u64)>,
    pub total_size_bytes: u64,
}

/// Get the default corpus directory.
///
/// Delegates to [`crate::overlay::default_overlay_dir`] so `DATJIT_CORPUS_DIR`
/// and `XDG_DATA_HOME` are respected consistently across CLI and library code.
pub fn default_corpus_dir() -> PathBuf {
    crate::overlay::default_overlay_dir()
}

/// Check corpus status in the default corpus directory (~/.datjit/corpus/).
pub fn check_corpus_status() -> Result<CorpusStatus, DatjitError> {
    check_corpus_status_in(default_corpus_dir())
}

/// Check corpus status in an explicit corpus directory.
pub fn check_corpus_status_in(corpus_dir: PathBuf) -> Result<CorpusStatus, DatjitError> {
    if !corpus_dir.exists() {
        return Ok(CorpusStatus {
            corpus_dir,
            installed_locales: Vec::new(),
            installed_files: Vec::new(),
            total_size_bytes: 0,
        });
    }

    let mut installed_locales = Vec::new();
    let mut installed_files = Vec::new();
    let mut total_size_bytes = 0u64;

    let entries = fs::read_dir(&corpus_dir).map_err(DatjitError::Io)?;

    for entry in entries {
        let entry = entry.map_err(DatjitError::Io)?;
        let path = entry.path();
        // `corpus update` works in a hidden directory next to the installed ones.
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }

        if path.is_dir() {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                // `data` holds overlays that apply to every locale.
                if name != "data" {
                    installed_locales.push(name.to_string());
                }
            }
            if let Ok(sub_entries) = fs::read_dir(&path) {
                for sub in sub_entries.flatten() {
                    if sub.path().is_file() {
                        if let Ok(meta) = sub.metadata() {
                            let size = meta.len();
                            let fname = sub
                                .path()
                                .strip_prefix(&corpus_dir)
                                .unwrap_or(&sub.path())
                                .to_string_lossy()
                                .to_string();
                            installed_files.push((fname, size));
                            total_size_bytes += size;
                        }
                    }
                }
            }
        } else if path.is_file() {
            if let Ok(meta) = entry.metadata() {
                let size = meta.len();
                let fname = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                installed_files.push((fname, size));
                total_size_bytes += size;
            }
        }
    }

    installed_locales.sort();
    installed_files.sort_by(|a, b| a.0.cmp(&b.0));

    Ok(CorpusStatus {
        corpus_dir,
        installed_locales,
        installed_files,
        total_size_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_corpus_dir() {
        assert_eq!(default_corpus_dir(), crate::overlay::default_overlay_dir());
    }

    #[test]
    fn test_check_corpus_status_nonexistent_and_sorted() {
        let dir = tempfile::tempdir().unwrap();
        let nonexistent = dir.path().join("does_not_exist");
        let status = check_corpus_status_in(nonexistent).unwrap();
        assert!(status.installed_locales.is_empty());
        assert!(status.installed_files.is_empty());
        assert_eq!(status.total_size_bytes, 0);

        let root = dir.path().join("corpus");
        fs::create_dir_all(root.join("shared")).unwrap();
        fs::write(root.join("shared").join("z_file.json"), b"[]").unwrap();
        fs::write(root.join("shared").join("a_file.json"), b"[1]").unwrap();
        fs::create_dir_all(root.join("data")).unwrap();
        fs::write(root.join("data").join("custom.x.json"), b"[1]").unwrap();
        fs::create_dir_all(root.join(".staging-x")).unwrap();
        fs::write(root.join(".staging-x").join("a.json"), b"[1]").unwrap();
        let status = check_corpus_status_in(root).unwrap();
        assert_eq!(status.installed_locales, ["shared"]);
        let names: Vec<&str> = status
            .installed_files
            .iter()
            .map(|(n, _)| n.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "data/custom.x.json",
                "shared/a_file.json",
                "shared/z_file.json"
            ]
        );
    }
}
