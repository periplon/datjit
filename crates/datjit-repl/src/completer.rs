//! Pure tab-completion engine plus thin [`rustyline`] helper adapter.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::{Arc, RwLock};

use datjit::DatjitService;
use rustyline::completion::{Completer, Pair};
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::validate::Validator;
use rustyline::{Context, Helper};

use crate::commands::{quote_word, split_words, COMMAND_NAMES};
use crate::state::SessionState;

const SHOW_TARGETS: &[&str] = &["entities", "enums", "rules", "schema", "volume"];
const CORPUS_SUBCOMMANDS: &[&str] = &["info", "list"];
const SCHEMA_SUBCOMMANDS: &[&str] = &["deps", "diff", "export"];
const SET_OPTIONS: &[&str] = &[
    "dirty-rate",
    "entity",
    "format",
    "locale",
    "output",
    "pretty",
    "profile",
    "seed",
    "sql-dialect",
    "sql-indexes",
    "volume",
];
const PRETTY_VALUES: &[&str] = &["off", "on"];
const SQL_DIALECT_VALUES: &[&str] = &["mysql", "postgres", "sqlite"];
const SQL_INDEX_VALUES: &[&str] = &["auto", "manual", "none"];
const PROFILE_VALUES: &[&str] = &["edge", "hostile", "realistic"];

/// Pure, I/O-independent tab-completion engine.
pub struct CompletionEngine;

impl CompletionEngine {
    /// Compute `(start_byte_offset, sorted_unique_candidates)` for `line` at cursor byte `pos`.
    pub fn complete(
        state: &SessionState,
        svc: &DatjitService,
        line: &str,
        pos: usize,
    ) -> (usize, Vec<String>) {
        let mut clamped = pos.min(line.len());
        while clamped > 0 && !line.is_char_boundary(clamped) {
            clamped -= 1;
        }
        let prefix = &line[..clamped];
        let split = split_words(prefix);
        let quoted = split.open_quote.is_some();
        let trailing_space = !quoted && prefix.ends_with(char::is_whitespace);
        let tokens: Vec<&str> = split.words.iter().map(|(_, w)| w.as_str()).collect();
        let start = match split.words.last() {
            Some((pos, _)) if !trailing_space => *pos,
            _ => clamped,
        };

        if tokens.is_empty() || (tokens.len() == 1 && !trailing_space) {
            let cur = tokens.first().copied().unwrap_or("");
            return (start, filter_sorted(cur, COMMAND_NAMES.iter().copied()));
        }

        let cmd = tokens[0];
        let cur = if trailing_space {
            ""
        } else {
            tokens[tokens.len() - 1]
        };

        let candidates = match cmd {
            "load" => complete_path(cur, quoted),
            "show" => filter_sorted(cur, SHOW_TARGETS.iter().copied()),
            "corpus" => complete_corpus(svc, &tokens, trailing_space, cur),
            "schema" => complete_schema(&tokens, trailing_space, cur, quoted),
            "help" => filter_sorted(cur, COMMAND_NAMES.iter().copied()),
            "set" => complete_set(state, svc, &tokens, trailing_space, cur, quoted),
            _ => Vec::new(),
        };

        (start, candidates)
    }
}

fn complete_corpus(
    svc: &DatjitService,
    tokens: &[&str],
    trailing_space: bool,
    cur: &str,
) -> Vec<String> {
    if (tokens.len() == 1 && trailing_space) || (tokens.len() == 2 && !trailing_space) {
        return filter_sorted(cur, CORPUS_SUBCOMMANDS.iter().copied());
    }
    if tokens.len() >= 2 && tokens[1] == "info" {
        let keys = svc.corpus_keys();
        return filter_sorted(cur, keys.iter().map(String::as_str));
    }
    Vec::new()
}

fn complete_schema(tokens: &[&str], trailing_space: bool, cur: &str, quoted: bool) -> Vec<String> {
    if (tokens.len() == 1 && trailing_space) || (tokens.len() == 2 && !trailing_space) {
        return filter_sorted(cur, SCHEMA_SUBCOMMANDS.iter().copied());
    }
    if tokens.len() >= 2 {
        match tokens[1] {
            "export" => return filter_sorted(cur, ["json", "yaml"]),
            "deps" => return filter_sorted(cur, ["dot", "mermaid", "text"]),
            "diff" => return complete_path(cur, quoted),
            _ => {}
        }
    }
    Vec::new()
}

fn complete_set(
    state: &SessionState,
    svc: &DatjitService,
    tokens: &[&str],
    trailing_space: bool,
    cur: &str,
    quoted: bool,
) -> Vec<String> {
    if (tokens.len() == 1 && trailing_space) || (tokens.len() == 2 && !trailing_space) {
        return filter_sorted(cur, SET_OPTIONS.iter().copied());
    }
    if tokens.len() < 2 {
        return Vec::new();
    }
    match tokens[1] {
        "format" => filter_sorted(cur, svc.formats()),
        "pretty" => filter_sorted(cur, PRETTY_VALUES.iter().copied()),
        "sql-dialect" => filter_sorted(cur, SQL_DIALECT_VALUES.iter().copied()),
        "sql-indexes" => filter_sorted(cur, SQL_INDEX_VALUES.iter().copied()),
        "profile" => filter_sorted(cur, PROFILE_VALUES.iter().copied()),
        "volume" => {
            let cands: Vec<String> = entity_names(state)
                .into_iter()
                .map(|name| format!("{name}="))
                .collect();
            filter_sorted(cur, cands.iter().map(String::as_str))
        }
        "entity" => {
            let mut cands = vec!["none".to_string()];
            cands.extend(entity_names(state));
            filter_sorted(cur, cands.iter().map(String::as_str))
        }
        "output" => complete_path(cur, quoted),
        _ => Vec::new(),
    }
}

fn entity_names(state: &SessionState) -> Vec<String> {
    state
        .doc
        .as_ref()
        .map(|doc| doc.entities.keys().cloned().collect())
        .unwrap_or_default()
}

fn filter_sorted<'a>(prefix: &str, items: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut set = BTreeSet::new();
    for item in items {
        if item.starts_with(prefix) {
            set.insert(item.to_string());
        }
    }
    set.into_iter().collect()
}

/// Complete a path, quoting candidates that need it or whose word was started with a quote.
/// The quote of a directory is left open, so that typing can go on inside it.
fn complete_path(prefix: &str, quoted: bool) -> Vec<String> {
    let (dir_prefix, base) = match prefix.rfind('/') {
        Some(idx) => (&prefix[..=idx], &prefix[idx + 1..]),
        None => ("", prefix),
    };
    let search_dir = if dir_prefix.is_empty() {
        Path::new(".")
    } else {
        Path::new(dir_prefix)
    };
    let Ok(entries) = fs::read_dir(search_dir) else {
        return Vec::new();
    };
    let mut set = BTreeSet::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(base) {
            continue;
        }
        let mut candidate = format!("{dir_prefix}{name_str}");
        let is_dir = entry.path().is_dir();
        if is_dir {
            candidate.push('/');
        }
        if quoted || candidate.contains(|c: char| c.is_whitespace() || matches!(c, '"' | '\'')) {
            candidate = quote_word(&candidate);
            if is_dir {
                candidate.pop();
            }
        }
        set.insert(candidate);
    }
    set.into_iter().collect()
}

/// Thin [`rustyline::Helper`] adapter delegating completion to [`CompletionEngine`].
pub(crate) struct ReplHelper {
    state: Arc<RwLock<SessionState>>,
    svc: DatjitService,
}

impl ReplHelper {
    pub(crate) fn new(state: Arc<RwLock<SessionState>>, svc: DatjitService) -> Self {
        Self { state, svc }
    }
}

impl Completer for ReplHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let Ok(guard) = self.state.read() else {
            return Ok((pos, Vec::new()));
        };
        let (start, matches) = CompletionEngine::complete(&guard, &self.svc, line, pos);
        let pairs = matches
            .into_iter()
            .map(|c| Pair {
                display: c.clone(),
                replacement: c,
            })
            .collect();
        Ok((start, pairs))
    }
}

impl Hinter for ReplHelper {
    type Hint = String;
}

impl Highlighter for ReplHelper {}

impl Validator for ReplHelper {}

impl Helper for ReplHelper {}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
domain: shop
entities:
  User:
    id: uuid @primary
  Order:
    id: uuid @primary
"#;

    #[test]
    fn completes_commands_set_options_and_entities() {
        let svc = DatjitService::new_default();
        let mut state = SessionState::new();
        state.doc = Some(svc.parse(SAMPLE).expect("parse"));

        let (start, cmds) = CompletionEngine::complete(&state, &svc, "sh", 2);
        assert_eq!(start, 0);
        assert_eq!(cmds, vec!["show"]);

        let (start, show_sub) = CompletionEngine::complete(&state, &svc, "show ", 5);
        assert_eq!(start, 5);
        assert_eq!(
            show_sub,
            vec!["entities", "enums", "rules", "schema", "volume"]
        );

        let (start, set_opts) = CompletionEngine::complete(&state, &svc, "set p", 5);
        assert_eq!(start, 4);
        assert_eq!(set_opts, vec!["pretty", "profile"]);

        let (start, formats) = CompletionEngine::complete(&state, &svc, "set format ", 11);
        assert_eq!(start, 11);
        assert_eq!(formats, vec!["csv", "json", "ndjson", "sql", "yaml"]);

        let (start, vols) = CompletionEngine::complete(&state, &svc, "set volume ", 11);
        assert_eq!(start, 11);
        assert_eq!(vols, vec!["Order=", "User="]);

        let (start, ents) = CompletionEngine::complete(&state, &svc, "set entity ", 11);
        assert_eq!(start, 11);
        assert_eq!(ents, vec!["Order", "User", "none"]);

        let (start, schema_sub) = CompletionEngine::complete(&state, &svc, "schema ", 7);
        assert_eq!(start, 7);
        assert_eq!(schema_sub, vec!["deps", "diff", "export"]);
    }

    #[test]
    fn complete_handles_multibyte_utf8_mid_char_and_out_of_bounds_pos() {
        let svc = DatjitService::new_default();
        let state = SessionState::new();

        // "café" is 5 bytes: 'c'(0) 'a'(1) 'f'(2) 'é'(3..5). Byte 4 is mid-character.
        let word = "café";
        assert!(!word.is_char_boundary(4));
        let (start, cands) = CompletionEngine::complete(&state, &svc, word, 4);
        assert_eq!(start, 0);
        assert!(cands.is_empty());

        // Mid-character pos inside a multi-token line ("set locale café").
        let line = "set locale café";
        let mid_e = line.len() - 1;
        assert!(!line.is_char_boundary(mid_e));
        let (start, cands) = CompletionEngine::complete(&state, &svc, line, mid_e);
        assert!(line.is_char_boundary(start));
        assert_eq!(start, "set locale ".len());
        assert!(cands.is_empty());

        // pos > line.len() must clamp cleanly without panicking.
        let (start, cands) = CompletionEngine::complete(&state, &svc, word, word.len() + 42);
        assert_eq!(start, 0);
        assert!(cands.is_empty());

        let (start, cmds) = CompletionEngine::complete(&state, &svc, "sh", 999);
        assert_eq!(start, 0);
        assert_eq!(cmds, vec!["show"]);
    }

    #[test]
    fn paths_with_spaces_are_completed_in_quotes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_str().expect("utf8 path");
        fs::create_dir(dir.path().join("my dir")).expect("mkdir");
        fs::write(dir.path().join("my dir/a b.yaml"), "").expect("write");
        fs::write(dir.path().join("plain.yaml"), "").expect("write");
        let svc = DatjitService::new_default();
        let state = SessionState::new();
        let complete = |line: &str| CompletionEngine::complete(&state, &svc, line, line.len());

        let (start, found) = complete(&format!("load {root}/my"));
        assert_eq!((start, found), (5, vec![format!("\"{root}/my dir/")]));

        // Typing goes on inside the open quote, up to a line the tokenizer accepts.
        let (start, found) = complete(&format!("load \"{root}/my dir/a b"));
        assert_eq!(
            (start, &found),
            (5, &vec![format!("\"{root}/my dir/a b.yaml\"")])
        );
        let words = split_words(&format!("load {}", found[0]));
        assert!(words.open_quote.is_none());
        assert_eq!(words.words[1].1, format!("{root}/my dir/a b.yaml"));

        let (_, found) = complete(&format!("set output {root}/pl"));
        assert_eq!(found, vec![format!("{root}/plain.yaml")]);
    }
}
