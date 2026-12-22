//! All-or-nothing installation of files into a corpus directory.

use std::fs;
use std::path::{Path, PathBuf};

use datjit_core::error::DatjitError;

use crate::fetch::corpus_error;

const STAGING_PREFIX: &str = ".staging-";

/// Locked by running updates. It stays in place: were it deleted, two updates could each hold
/// a lock on a different file of this name.
pub(crate) const LOCK_FILE: &str = ".lock";

/// New files for a corpus directory, collected in a hidden directory inside it and moved
/// into place together by [`Staging::commit`].
pub(crate) struct Staging {
    target: PathBuf,
    dir: tempfile::TempDir,
    files: Vec<String>,
    /// Marks this update as running. Last, so that `dir` is gone before it is released.
    _running: fs::File,
}

impl Staging {
    pub(crate) fn new(target: &Path) -> Result<Self, DatjitError> {
        Self::prepare(target).map_err(|e| {
            corpus_error(format!(
                "prepare corpus directory {}: {e}",
                target.display()
            ))
        })
    }

    /// Every update holds a shared lock while its staging directory exists. Whoever gets the
    /// exclusive lock is therefore alone, and the staging directories it finds were left
    /// behind by updates that were interrupted.
    fn prepare(target: &Path) -> std::io::Result<Self> {
        fs::create_dir_all(target)?;
        let running = open_lock(&target.join(LOCK_FILE))?;
        if running.try_lock().is_ok() {
            remove_leftovers(target)?;
            running.unlock()?;
        }
        // On a file system without locks nobody gets the exclusive lock either, so nothing is
        // removed there.
        let _ = running.lock_shared();
        let dir = tempfile::Builder::new()
            .prefix(STAGING_PREFIX)
            .tempdir_in(target)?;
        Ok(Self {
            target: target.to_path_buf(),
            dir,
            files: Vec::new(),
            _running: running,
        })
    }

    /// Stage `content` for `file`, a `/`-separated path below the corpus directory.
    pub(crate) fn add(&mut self, file: &str, content: &[u8]) -> Result<(), DatjitError> {
        let staged = self.files.iter().find(|f| f.eq_ignore_ascii_case(file));
        if let Some(other) = staged.filter(|f| *f != file) {
            return Err(corpus_error(format!(
                "files {other} and {file} differ only in case"
            )));
        }
        let is_new = staged.is_none();
        write_new(&self.dir.path().join("new").join(file), content)
            .map_err(|e| corpus_error(format!("write {file}: {e}")))?;
        if is_new {
            self.files.push(file.to_string());
        }
        Ok(())
    }

    /// Install every staged file, or restore the previous state if one of them fails.
    pub(crate) fn commit(mut self) -> Result<(), DatjitError> {
        let files = std::mem::take(&mut self.files);
        let mut installed: Vec<&str> = Vec::new();
        for file in &files {
            if let Err(e) = self.install(file) {
                let problem = format!("install {file}: {e}");
                for done in installed.iter().rev() {
                    if let Err(undo) = self.restore(done) {
                        let backup = self.keep_backup();
                        return Err(corpus_error(format!(
                            "{problem}; could not restore {done} ({undo}), the previous files \
                             are in {}",
                            backup.display()
                        )));
                    }
                }
                return Err(corpus_error(format!("{problem}; no file was changed")));
            }
            installed.push(file);
        }
        Ok(())
    }

    /// Back up `file` and replace it in one step, so that readers always find a whole file.
    fn install(&self, file: &str) -> std::io::Result<()> {
        let target = self.target.join(file);
        if target.symlink_metadata().is_ok() {
            let backup = self.dir.path().join("old").join(file);
            create_parent(&backup)?;
            if fs::hard_link(&target, &backup).is_err() {
                // `create_new` refuses to overwrite the backup of another file.
                let mut copy = fs::File::create_new(&backup)?;
                std::io::copy(&mut fs::File::open(&target)?, &mut copy)?;
            }
        }
        create_parent(&target)?;
        fs::rename(self.dir.path().join("new").join(file), target)
    }

    /// Move the backup out of the staging directory, which this or a later update removes.
    fn keep_backup(&mut self) -> PathBuf {
        let backup = self.dir.path().join("old");
        let moved = tempfile::Builder::new()
            .prefix(".previous-")
            .disable_cleanup(true)
            .tempdir_in(&self.target)
            .and_then(|kept| {
                let kept = kept.path().join("old");
                fs::rename(&backup, &kept).map(|()| kept)
            });
        moved.unwrap_or_else(|_| {
            self.dir.disable_cleanup(true);
            backup
        })
    }

    fn restore(&self, file: &str) -> std::io::Result<()> {
        let backup = self.dir.path().join("old").join(file);
        let target = self.target.join(file);
        if backup.symlink_metadata().is_ok() {
            fs::rename(backup, target)
        } else {
            fs::remove_file(target)
        }
    }
}

/// Open the lock file, creating it if needed. A link could lead to a file of the user, so only
/// a regular file will do, and its content is never touched.
fn open_lock(path: &Path) -> std::io::Result<fs::File> {
    match path.symlink_metadata() {
        Ok(found) if !found.is_file() => {
            return Err(std::io::Error::other(format!(
                "{} is not a regular file; remove it and try again",
                path.display()
            )));
        }
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

fn remove_leftovers(target: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(target)?.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(STAGING_PREFIX) {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

fn create_parent(path: &Path) -> std::io::Result<()> {
    path.parent().map_or(Ok(()), fs::create_dir_all)
}

fn write_new(path: &Path, content: &[u8]) -> std::io::Result<()> {
    create_parent(path)?;
    fs::write(path, content)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn test_commit_creates_and_replaces_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        for content in ["first", "second"] {
            let mut staging = Staging::new(dir.path()).unwrap();
            staging.add("data/a.json", b"draft").unwrap();
            staging.add("data/a.json", content.as_bytes()).unwrap();
            staging.commit().unwrap();
            let installed = fs::read_to_string(dir.path().join("data/a.json")).unwrap();
            assert_eq!(installed, content);
        }
        assert_eq!(names(dir.path()), [LOCK_FILE, "data"]);
        assert_eq!(names(&dir.path().join("data")), ["a.json"]);
    }

    #[test]
    fn test_failed_commit_restores_every_file() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("shared/blocked.json")).unwrap();
        fs::write(dir.path().join("shared/old.json"), "old").unwrap();

        let mut staging = Staging::new(dir.path()).unwrap();
        for file in ["shared/old.json", "shared/new.json", "shared/blocked.json"] {
            staging.add(file, b"new").unwrap();
        }
        let err = staging.commit().unwrap_err().to_string();
        assert!(err.contains("blocked.json"), "{err}");
        let old = fs::read_to_string(dir.path().join("shared/old.json")).unwrap();
        assert_eq!(old, "old");
        assert_eq!(
            names(&dir.path().join("shared")),
            ["blocked.json", "old.json"]
        );
        assert_eq!(names(dir.path()), [LOCK_FILE, "shared"]);
    }

    #[test]
    fn test_a_backup_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.json"), "original").unwrap();
        let mut staging = Staging::new(dir.path()).unwrap();
        staging.add("a.json", b"first").unwrap();
        staging.install("a.json").unwrap();
        staging.add("a.json", b"second").unwrap();
        assert!(staging.install("a.json").is_err());
        staging.restore("a.json").unwrap();
        let restored = fs::read_to_string(dir.path().join("a.json")).unwrap();
        assert_eq!(restored, "original");
    }

    #[test]
    fn test_files_that_differ_only_in_case_cannot_be_staged_together() {
        let dir = tempfile::tempdir().unwrap();
        let mut staging = Staging::new(dir.path()).unwrap();
        staging.add("data/a.json", b"a").unwrap();
        assert!(staging.add("data/A.json", b"A").is_err());
    }

    fn staging_dirs(dir: &Path) -> usize {
        let is_staging = |name: &&String| name.starts_with(".staging-");
        names(dir).iter().filter(is_staging).count()
    }

    #[test]
    fn test_leftovers_are_removed_unless_another_update_is_running() {
        let dir = tempfile::tempdir().unwrap();
        let leave_behind = || {
            let mut staging = Staging::new(dir.path()).unwrap();
            staging.add("a.json", b"[]").unwrap();
            staging.dir.disable_cleanup(true);
        };
        leave_behind();
        assert_eq!(staging_dirs(dir.path()), 1);

        let mut running = Staging::new(dir.path()).unwrap();
        assert_eq!(staging_dirs(dir.path()), 1);
        running.add("b.json", b"[]").unwrap();
        leave_behind();
        let other = Staging::new(dir.path()).unwrap();
        assert_eq!(staging_dirs(dir.path()), 3);
        drop(other);
        running.commit().unwrap();
        assert!(dir.path().join("b.json").is_file());

        drop(Staging::new(dir.path()).unwrap());
        assert_eq!(staging_dirs(dir.path()), 0);
    }

    #[test]
    fn test_a_kept_backup_survives_the_next_update() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.json"), "original").unwrap();
        let mut staging = Staging::new(dir.path()).unwrap();
        staging.add("a.json", b"new").unwrap();
        staging.install("a.json").unwrap();
        let backup = staging.keep_backup();
        drop(staging);
        drop(Staging::new(dir.path()).unwrap());
        let kept = fs::read_to_string(backup.join("a.json")).unwrap();
        assert_eq!(kept, "original");
        assert_eq!(staging_dirs(dir.path()), 0);
    }

    #[test]
    fn test_lock_must_be_a_regular_file_and_is_never_emptied() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join(LOCK_FILE);
        fs::write(&lock, "kept").unwrap();
        drop(Staging::new(dir.path()).unwrap());
        assert_eq!(fs::read_to_string(&lock).unwrap(), "kept");

        fs::remove_file(&lock).unwrap();
        fs::create_dir(&lock).unwrap();
        let err = Staging::new(dir.path()).err().unwrap().to_string();
        assert!(err.contains("not a regular file"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn test_symlinked_lock_is_refused_and_its_target_kept() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let file = outside.path().join("a.json");
        fs::write(&file, "kept").unwrap();
        let lock = dir.path().join(LOCK_FILE);
        for target in [&file, &outside.path().join("missing")] {
            symlink(target, &lock).unwrap();
            let err = Staging::new(dir.path()).err().unwrap().to_string();
            assert!(err.contains("not a regular file"), "{err}");
            fs::remove_file(&lock).unwrap();
        }
        assert_eq!(names(outside.path()), ["a.json"]);
        assert_eq!(fs::read_to_string(&file).unwrap(), "kept");
    }

    /// Links to directories are followed; a link in place of a file is replaced, or put back
    /// if the update fails, and what it points to is left alone.
    #[cfg(unix)]
    #[test]
    fn test_symlinks_in_a_corpus_directory() {
        use std::os::unix::fs::symlink;
        let outside = tempfile::tempdir().unwrap();
        let root = outside.path();
        for sub in ["corpus", "shared", "precious"] {
            fs::create_dir(root.join(sub)).unwrap();
        }
        fs::write(root.join("precious/a.json"), "kept").unwrap();
        symlink(root.join("corpus"), root.join("link")).unwrap();
        let corpus = root.join("link");
        symlink(root.join("shared"), corpus.join("shared")).unwrap();
        symlink(root.join("precious"), corpus.join(".staging-link")).unwrap();
        let linked = root.join("shared/a.json");
        symlink(root.join("precious/a.json"), &linked).unwrap();

        fs::create_dir(root.join("shared/blocked.json")).unwrap();
        let mut staging = Staging::new(&corpus).unwrap();
        staging.add("shared/a.json", b"new").unwrap();
        staging.add("shared/blocked.json", b"new").unwrap();
        assert!(staging.commit().is_err());
        assert!(linked.symlink_metadata().unwrap().is_symlink());

        let mut staging = Staging::new(&corpus).unwrap();
        staging.add("shared/a.json", b"new").unwrap();
        staging.commit().unwrap();
        assert!(linked.symlink_metadata().unwrap().is_file());
        assert_eq!(fs::read_to_string(&linked).unwrap(), "new");
        assert!(corpus.join("shared").is_symlink());
        assert_eq!(names(&root.join("precious")), ["a.json"]);
        let kept = fs::read_to_string(root.join("precious/a.json")).unwrap();
        assert_eq!(kept, "kept");
    }

    #[cfg(unix)]
    #[test]
    fn test_installed_files_have_default_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("plain"), "x").unwrap();
        let mut staging = Staging::new(dir.path()).unwrap();
        staging.add("shared/a.json", b"[]").unwrap();
        staging.commit().unwrap();
        assert_eq!(
            mode(&dir.path().join("shared/a.json")),
            mode(&dir.path().join("plain"))
        );
    }
}
