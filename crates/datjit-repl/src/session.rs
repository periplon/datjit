//! Interactive (`rustyline`) and scripted (`BufRead`) REPL session drivers.

use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use datjit::DatjitService;
use rustyline::error::ReadlineError;
use rustyline::history::DefaultHistory;
use rustyline::Editor;

use crate::commands::{dispatch_line, load_path, DispatchOutcome};
use crate::completer::ReplHelper;
use crate::state::SessionState;

/// Interactive and scripted REPL session bound to a [`DatjitService`].
pub struct Session {
    svc: DatjitService,
    state: Arc<RwLock<SessionState>>,
}

impl Session {
    /// Construct a new REPL session backed by `svc`.
    pub fn new(svc: DatjitService) -> Self {
        Self {
            svc,
            state: Arc::new(RwLock::new(SessionState::new())),
        }
    }

    /// Snapshot the current [`SessionState`] (useful for tests and inspection).
    pub fn state_snapshot(&self) -> SessionState {
        self.state
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// Return the current interactive prompt (`datjit[<domain>]> ` or `datjit> `).
    pub fn prompt(&self) -> String {
        self.state
            .read()
            .map(|guard| guard.prompt())
            .unwrap_or_else(|_| "datjit> ".to_string())
    }

    /// Preload a schema file before entering the loop (non-fatal on error).
    pub fn preload_schema(&mut self, path: &Path, out: &mut dyn Write, err: &mut dyn Write) {
        let path_str = path.to_string_lossy().into_owned();
        if let Ok(mut guard) = self.state.write() {
            load_path(&mut guard, &self.svc, &path_str, out, err);
        }
    }

    /// Run the REPL in non-interactive scripted mode reading lines from `reader`.
    ///
    /// Skips blank lines and `#` comments. Stops cleanly on `exit`/`quit` or EOF.
    pub fn run_scripted<R: BufRead, W: Write, E: Write>(
        &mut self,
        mut reader: R,
        out: &mut W,
        err: &mut E,
    ) -> io::Result<()> {
        let mut line = String::new();
        loop {
            line.clear();
            let read = reader.read_line(&mut line)?;
            if read == 0 {
                return Ok(());
            }
            let outcome = if let Ok(mut guard) = self.state.write() {
                dispatch_line(&line, &mut guard, &self.svc, out, err)
            } else {
                DispatchOutcome::Exit
            };
            out.flush()?;
            err.flush()?;
            if outcome == DispatchOutcome::Exit {
                return Ok(());
            }
        }
    }

    /// Run the interactive terminal REPL using [`rustyline`] with tab completion
    /// and history persistence (`$XDG_STATE_HOME/datjit/history` -> `~/.datjit_history`).
    pub fn run_interactive(&mut self) -> io::Result<()> {
        let helper = ReplHelper::new(Arc::clone(&self.state), self.svc.clone());
        let mut rl: Editor<ReplHelper, DefaultHistory> =
            Editor::new().map_err(|e| io::Error::other(e.to_string()))?;
        rl.set_helper(Some(helper));

        let hist_path = history_file_path();
        if let Some(ref path) = hist_path {
            let _ = rl.load_history(path);
        }

        let stdout = io::stdout();
        let stderr = io::stderr();

        loop {
            let prompt = self.prompt();
            match rl.readline(&prompt) {
                Ok(line) => {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() && !trimmed.starts_with('#') {
                        let _ = rl.add_history_entry(trimmed);
                    }
                    let mut out_lock = stdout.lock();
                    let mut err_lock = stderr.lock();
                    let outcome = if let Ok(mut guard) = self.state.write() {
                        dispatch_line(&line, &mut guard, &self.svc, &mut out_lock, &mut err_lock)
                    } else {
                        DispatchOutcome::Exit
                    };
                    let _ = out_lock.flush();
                    let _ = err_lock.flush();
                    if outcome == DispatchOutcome::Exit {
                        break;
                    }
                }
                Err(ReadlineError::Interrupted) => continue,
                Err(ReadlineError::Eof) => break,
                Err(e) => return Err(io::Error::other(e.to_string())),
            }
        }

        if let Some(ref path) = hist_path {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = rl.save_history(path);
        }

        Ok(())
    }
}

/// Resolve the interactive REPL history file path:
/// `$XDG_STATE_HOME/datjit/history` -> `~/.datjit_history`.
pub fn history_file_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("datjit").join("history"));
    }
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))?;
    Some(PathBuf::from(home).join(".datjit_history"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const SCHEMA_V1: &str = r#"
domain: repl_demo
version: "1.0"
volume:
  User: 2
entities:
  User:
    id: uuid @primary
    name: person.full
    email: email
"#;

    const SCHEMA_V2: &str = r#"
domain: repl_demo
version: "2.0"
volume:
  User: 2
entities:
  User:
    id: uuid @primary
    name: person.full
"#;

    #[test]
    fn scripted_session_runs_core_and_superset_commands() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p1 = dir.path().join("v1.yaml");
        let p2 = dir.path().join("v2.yaml");
        fs::write(&p1, SCHEMA_V1).expect("write v1");
        fs::write(&p2, SCHEMA_V2).expect("write v2");

        let script = format!(
            "\
# comment line should be ignored

formats
help set
load {}
show schema
show entities
validate
inspect --infer-tools
set seed 42
set pretty on
set profile edge
set dirty-rate 0.1
set sql-indexes auto
set volume User=1
generate
schema export json
schema deps mermaid
schema diff {} --format text
sample email 2
corpus list
corpus info
corpus info person.first_names
corpus info nonexistent.key
history
quit
# after quit must not run
formats
",
            p1.display(),
            p2.display()
        );

        let mut sess = Session::new(DatjitService::new_default());
        let mut out = Vec::new();
        let mut err = Vec::new();
        sess.run_scripted(Cursor::new(script.into_bytes()), &mut out, &mut err)
            .expect("run_scripted");

        let stdout = String::from_utf8(out).expect("utf8 stdout");
        let stderr = String::from_utf8(err).expect("utf8 stderr");
        assert!(stderr.is_empty(), "unexpected stderr: {stderr}");

        assert!(stdout.contains("loaded "));
        assert!(stdout.contains("domain: repl_demo"));
        assert!(stdout.contains("ok\n"));
        assert!(stdout.contains("tools:\nUser: list, get, create, update, delete"));
        assert!(stdout.contains("profile=edge"));
        assert!(stdout.contains("dirty-rate=0.1"));
        assert!(stdout.contains("sql-indexes=auto"));
        assert!(stdout.contains("flowchart LR"));
        assert!(stdout.contains("[breaking] field-removed User.email"));
        assert!(stdout.contains("keys: "));
        assert!(stdout.contains("person.first_names: available"));
        assert!(stdout.contains("nonexistent.key: missing"));
        assert_eq!(sess.prompt(), "datjit[repl_demo]> ");

        // Verify `quit` halted before trailing `formats`.
        assert!(!sess
            .state_snapshot()
            .history
            .last()
            .is_some_and(|l| l == "formats"));
    }

    #[test]
    fn scripted_session_reports_errors_to_err_stream_without_crashing() {
        let script = "validate\nunknown_verb\nset dirty-rate 5.0\nset format bogus\n";
        let mut sess = Session::new(DatjitService::new_default());
        let mut out = Vec::new();
        let mut err = Vec::new();
        sess.run_scripted(Cursor::new(script.as_bytes()), &mut out, &mut err)
            .expect("scripted");

        let stderr = String::from_utf8(err).expect("utf8");
        assert!(stderr.contains("no schema loaded"));
        assert!(stderr.contains("unknown command"));
        assert!(stderr.contains("dirty-rate must be between 0.0 and 1.0"));
        assert!(stderr.contains("unknown format"));
    }

    #[test]
    fn set_output_creates_nested_parent_dirs_and_writes_valid_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        let schema_path = dir.path().join("schema.yaml");
        fs::write(&schema_path, SCHEMA_V1).expect("write schema");
        let nested_out = dir.path().join("nested/nonexistent/dir/out.json");
        assert!(!nested_out.parent().expect("parent").exists());

        let script = format!(
            "load {}\nset seed 7\nset output {}\ngenerate\n",
            schema_path.display(),
            nested_out.display()
        );
        let mut sess = Session::new(DatjitService::new_default());
        let mut out = Vec::new();
        let mut err = Vec::new();
        sess.run_scripted(Cursor::new(script.into_bytes()), &mut out, &mut err)
            .expect("run_scripted");

        let stderr = String::from_utf8(err).expect("utf8 stderr");
        assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
        assert!(nested_out.exists(), "nested output file must be created");

        let raw = fs::read_to_string(&nested_out).expect("read output json");
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid json output");
        assert_eq!(parsed["User"].as_array().map(Vec::len), Some(2));
    }

    #[test]
    fn set_volume_is_atomic_on_parse_error() {
        let script = "set volume User=3\nset volume User=99 Order=notanumber\n";
        let mut sess = Session::new(DatjitService::new_default());
        let mut out = Vec::new();
        let mut err = Vec::new();
        sess.run_scripted(Cursor::new(script.as_bytes()), &mut out, &mut err)
            .expect("scripted");

        let stderr = String::from_utf8(err).expect("utf8");
        assert!(stderr.contains("bad volume override"));
        assert_eq!(sess.state_snapshot().volumes.get("User"), Some(&3));
        assert!(!sess.state_snapshot().volumes.contains_key("Order"));
    }

    #[test]
    fn set_negative_seed_and_generate_prechecks_before_creating_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        let schema_path = dir.path().join("schema.yaml");
        fs::write(&schema_path, SCHEMA_V1).expect("write schema");

        // Unknown entity filter must fail before creating/truncating output file
        let untouched_out = dir.path().join("should_not_exist/out.json");
        let script = format!(
            "load {}\nset seed -42\nset entity NonExistent\nset output {}\ngenerate\n",
            schema_path.display(),
            untouched_out.display()
        );
        let mut sess = Session::new(DatjitService::new_default());
        let mut out = Vec::new();
        let mut err = Vec::new();
        sess.run_scripted(Cursor::new(script.into_bytes()), &mut out, &mut err)
            .expect("scripted");
        let stderr = String::from_utf8(err).expect("utf8");
        assert!(stderr.contains("unknown entity"), "stderr: {stderr}");
        assert_eq!(sess.state_snapshot().seed, Some((-42_i64) as u64));
        assert!(
            !untouched_out.exists(),
            "output file must not be created on invalid entity"
        );

        // Invalid schema (unknown semantic type) must fail validation before creating output file
        let bad_schema = dir.path().join("bad.yaml");
        fs::write(
            &bad_schema,
            "domain: bad\nentities:\n  X:\n    id: uuid @primary\n    t: bogus.unknown\n",
        )
        .expect("write bad");
        let bad_out = dir.path().join("should_not_exist_2/out.json");
        let script2 = format!(
            "load {}\nset output {}\ngenerate\n",
            bad_schema.display(),
            bad_out.display()
        );
        let mut sess2 = Session::new(DatjitService::new_default());
        let mut out2 = Vec::new();
        let mut err2 = Vec::new();
        sess2
            .run_scripted(Cursor::new(script2.into_bytes()), &mut out2, &mut err2)
            .expect("scripted");
        let stderr2 = String::from_utf8(err2).expect("utf8");
        assert!(stderr2.contains("validate"), "stderr2: {stderr2}");
        assert!(
            !bad_out.exists(),
            "output file must not be created on validation failure"
        );
    }

    #[test]
    fn corpus_info_uses_session_locale() {
        let dir = tempfile::tempdir().expect("tempdir");
        let es_dir = dir.path().join("es-ES");
        fs::create_dir_all(&es_dir).expect("mkdir");
        // Put 2 custom entries in es-ES vs 1 in data so entry count reflects active locale
        fs::write(
            es_dir.join("person_first_names.json"),
            r#"["Sofia","Mateo"]"#,
        )
        .expect("write es");
        let svc = DatjitService::builder()
            .with_overlay_dir(dir.path())
            .build()
            .expect("build");
        let mut sess = Session::new(svc);
        let mut out1 = Vec::new();
        let mut err1 = Vec::new();
        sess.run_scripted(Cursor::new("corpus info\n"), &mut out1, &mut err1)
            .expect("en-US");
        let mut out2 = Vec::new();
        let mut err2 = Vec::new();
        sess.run_scripted(
            Cursor::new("set locale es-ES\ncorpus info\n"),
            &mut out2,
            &mut err2,
        )
        .expect("es-ES");
        assert!(err1.is_empty());
        assert!(err2.is_empty());
        let s1 = String::from_utf8(out1).unwrap();
        let s2 = String::from_utf8(out2).unwrap();
        assert_ne!(
            s1, s2,
            "locale override must affect corpus info entry count"
        );
    }
}
