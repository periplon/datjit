//! Which corpus overlay directory a command loads, and what is wrong with its files.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use datjit::CorpusProvider;
use datjit_corpus::overlay::{default_overlay_dir, valid_locale, valid_overlay_key};
use datjit_corpus::CorpusRegistry;

use crate::error::{CliExit, CliResult};
use crate::output;

/// Locale without a directory of its own ("undetermined" in BCP 47).
const NO_LOCALE: &str = "und";

/// Corpus overlay directory of a command: `--corpus-dir`, else the one that `corpus update`
/// installs to. It may not exist.
pub fn effective_corpus_dir(flag: Option<PathBuf>) -> PathBuf {
    flag.unwrap_or_else(default_overlay_dir)
}

/// [`effective_corpus_dir`] for commands that read the corpus, or `None` for the embedded corpus
/// only. A missing directory is an error when named by the flag, a warning when named by the
/// environment, and otherwise means that nothing is installed.
pub fn existing_corpus_dir(flag: Option<PathBuf>) -> CliResult<Option<PathBuf>> {
    let from_flag = flag.is_some();
    let dir = effective_corpus_dir(flag);
    if dir.is_dir() {
        return Ok(Some(dir));
    }
    let shown = dir.display();
    if from_flag {
        return Err(CliExit::runtime(format!(
            "--corpus-dir {shown}: not a directory"
        )));
    }
    if std::env::var_os("DATJIT_CORPUS_DIR").is_some_and(|v| !v.is_empty()) {
        output::warn(&format!(
            "DATJIT_CORPUS_DIR {shown} is not a directory; using the embedded corpus only"
        ));
    }
    Ok(None)
}

/// Problems with the overlay files in `dir` that cannot be read or parsed, in path order.
pub fn overlay_problems(dir: &Path) -> io::Result<Vec<String>> {
    let registry = CorpusRegistry::with_overlay_dir(NO_LOCALE, dir);
    let mut problems = Vec::new();
    check_files(&registry, dir, NO_LOCALE, &mut problems)?;
    for path in sorted_entries(dir)? {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !path.is_dir() || !valid_locale(name) {
            continue;
        }
        let locale = match name {
            "data" | "shared" => NO_LOCALE,
            locale => locale,
        };
        if let Err(e) = check_files(&registry, &path, locale, &mut problems) {
            problems.push(format!("corpus directory {}: {e}", path.display()));
        }
    }
    Ok(problems)
}

fn check_files(
    registry: &CorpusRegistry,
    dir: &Path,
    locale: &str,
    problems: &mut Vec<String>,
) -> io::Result<()> {
    for path in sorted_entries(dir)? {
        let stem = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".json"));
        let Some(stem) = stem.filter(|_| !path.is_dir()) else {
            continue;
        };
        let key = if stem.contains('.') {
            stem.to_string()
        } else {
            stem.replace('_', ".")
        };
        if !valid_overlay_key(&key) {
            continue;
        }
        // The registry applies its own rules to each kind of file. Other errors, such as a
        // reference dataset that is not a corpus key, do not name the file.
        if let Err(e) = registry.list(locale, &key) {
            let problem = e.to_string();
            if problem.contains(&path.display().to_string()) {
                problems.push(problem);
            }
        }
    }
    Ok(())
}

fn sorted_entries(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = fs::read_dir(dir)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<io::Result<Vec<_>>>()?;
    paths.sort();
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_problems_name_each_broken_file_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        for (path, text) in [
            ("custom.widget.json", "[\"a\"]"),
            ("custom_gadget.json", "{\"not\": \"a list\"}"),
            ("data/person_first_names.json", "[\"cut off"),
            ("es-ES/person.last.json", "[]"),
            ("es-ES/person_first.json", "[{\"name\": \"Sofia\"}]"),
            ("shared/bins.json", "[{\"bin\": \"411111\"}]"),
            ("shared/airports.json", "nope"),
            ("notes.txt", "not a corpus file"),
        ] {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            fs::write(path, text).expect("write");
        }
        let problems = overlay_problems(dir.path()).expect("readable");
        let broken = [
            "custom_gadget.json",
            "data/person_first_names.json",
            "es-ES/person.last.json",
            "shared/airports.json",
        ];
        assert_eq!(problems.len(), broken.len(), "{problems:#?}");
        for (problem, file) in problems.iter().zip(broken) {
            assert!(problem.contains(file), "{problem}");
        }
    }
}
