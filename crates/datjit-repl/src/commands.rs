//! REPL command dispatch covering all 14 core verbs plus Rust superset verbs.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::str::FromStr;

use datjit::{
    check_volume_overrides, diff_schema_summaries, format_deps_dot, format_deps_mermaid,
    format_deps_text, format_diff_text, load_schema_summary, parse_seed_str, schema_diff_to_json,
    schema_summary_to_json, schema_summary_to_yaml, values_to_json_pretty, DatjitRuntime,
    DatjitService, GenerateOptions, GenerationProfile, IndexMap, Runtime, SqlDialect, SqlIndexMode,
    ValueRequest, VolumeSpec, WriteOptions,
};

use crate::state::SessionState;

/// Sorted list of all supported REPL command verbs.
pub const COMMAND_NAMES: &[&str] = &[
    "clear", "corpus", "exit", "formats", "generate", "help", "history", "inspect", "load", "quit",
    "reload", "sample", "schema", "set", "show", "validate",
];

/// Command execution outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchOutcome {
    Continue,
    Exit,
}

fn help_text(name: &str) -> Option<&'static str> {
    match name {
        "load" => Some("load <path> - parse a schema file and make it the active document (quote paths containing spaces)"),
        "reload" => Some("reload - re-parse the last loaded schema"),
        "show" => Some(
            "show schema|entities|enums|rules|volume - display a section of the loaded schema",
        ),
        "set" => Some(
            "set <option> <value> - configure session state (seed/locale/format/volume/pretty/output/sql-dialect/sql-indexes/entity/profile/dirty-rate); `none` clears seed, locale, volume and entity; quote values containing spaces",
        ),
        "generate" => Some("generate - produce a dataset using the current session state"),
        "validate" => Some("validate - run static checks against the loaded schema"),
        "inspect" => Some(
            "inspect [--infer-tools] - summarise the loaded schema (entities, deps, volumes)",
        ),
        "corpus" => Some("corpus list|info [key] - inspect the configured corpus"),
        "formats" => Some("formats - list available output formats"),
        "schema" => Some(
            "schema export [json|yaml] | diff <other> [--format text|json] | deps [text|dot|mermaid] - introspect the loaded schema",
        ),
        "sample" => Some(
            "sample <semantic> [N] - sample N values (1..=100, default 5) for a semantic type",
        ),
        "help" => Some("help [<command>] - show command list or one command's help"),
        "history" => Some("history - print the in-memory command history"),
        "clear" => Some("clear - clear the terminal screen"),
        "exit" => Some("exit - leave the REPL"),
        "quit" => Some("quit - alias for exit"),
        _ => None,
    }
}

/// A command line split into words, possibly in the middle of one.
pub(crate) struct Words {
    /// Byte offset and unquoted text of each word.
    pub(crate) words: Vec<(usize, String)>,
    /// Quote character left open at the end of the line.
    pub(crate) open_quote: Option<char>,
}

fn tokenize(line: &str) -> Result<Vec<String>, String> {
    let split = split_words(line);
    match split.open_quote {
        Some(quote) => Err(format!("unterminated {quote} quote")),
        None => Ok(split.words.into_iter().map(|(_, word)| word).collect()),
    }
}

/// Quote `word` so that [`split_words`] reads it back as one word.
pub(crate) fn quote_word(word: &str) -> String {
    format!("\"{}\"", word.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Split a command line on whitespace, keeping `'...'` and `"..."` sections together.
/// Inside double quotes, `\"` and `\\` are escapes; other backslashes are literal.
pub(crate) fn split_words(line: &str) -> Words {
    let mut words = Vec::new();
    let mut current: Option<(usize, String)> = None;
    let mut open_quote = None;
    let mut chars = line.char_indices().peekable();
    while let Some((pos, c)) = chars.next() {
        if c.is_whitespace() {
            words.extend(current.take());
            continue;
        }
        let (_, token) = current.get_or_insert_with(|| (pos, String::new()));
        if c != '"' && c != '\'' {
            token.push(c);
            continue;
        }
        loop {
            match chars.next().map(|(_, next)| next) {
                None => {
                    open_quote = Some(c);
                    break;
                }
                Some(q) if q == c => break,
                Some('\\') if c == '"' => match chars.next_if(|(_, n)| matches!(n, '"' | '\\')) {
                    Some((_, escaped)) => token.push(escaped),
                    None => token.push('\\'),
                },
                Some(other) => token.push(other),
            }
        }
    }
    words.extend(current);
    Words { words, open_quote }
}

/// Report leftover arguments; returns `true` when `args` has at most `max` entries.
fn accept_args(usage: &str, args: &[&str], max: usize, err: &mut dyn Write) -> bool {
    let Some(extra) = args.get(max) else {
        return true;
    };
    let _ = writeln!(err, "error: unexpected argument {extra:?} (usage: {usage})");
    false
}

/// Dispatch one trimmed REPL line against `state` and `svc`.
pub(crate) fn dispatch_line(
    line: &str,
    state: &mut SessionState,
    svc: &DatjitService,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> DispatchOutcome {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return DispatchOutcome::Continue;
    }

    state.history.push(trimmed.to_string());

    let tokens = match tokenize(trimmed) {
        Ok(t) => t,
        Err(e) => {
            let _ = writeln!(err, "error: {e}");
            return DispatchOutcome::Continue;
        }
    };
    let parts: Vec<&str> = tokens.iter().map(String::as_str).collect();
    let Some((&cmd, args)) = parts.split_first() else {
        return DispatchOutcome::Continue;
    };

    let takes_no_args = matches!(
        cmd,
        "reload" | "generate" | "validate" | "formats" | "history" | "clear" | "exit" | "quit"
    );
    if takes_no_args && !accept_args(cmd, args, 0, err) {
        return DispatchOutcome::Continue;
    }

    match cmd {
        "load" => cmd_load(state, svc, args, out, err),
        "reload" => cmd_reload(state, svc, out, err),
        "show" => cmd_show(state, args, out, err),
        "set" => cmd_set(state, svc, args, out, err),
        "generate" => cmd_generate(state, svc, out, err),
        "validate" => cmd_validate(state, svc, out, err),
        "inspect" => cmd_inspect(state, svc, args, out, err),
        "corpus" => cmd_corpus(state, svc, args, out, err),
        "formats" => cmd_formats(svc, out),
        "schema" => cmd_schema(state, svc, args, out, err),
        "sample" => cmd_sample(state, svc, args, out, err),
        "help" => cmd_help(args, out, err),
        "history" => cmd_history(state, out),
        "clear" => {
            let _ = write!(out, "\x1b[2J\x1b[H");
            let _ = out.flush();
        }
        "exit" | "quit" => return DispatchOutcome::Exit,
        other => {
            let _ = writeln!(err, "error: unknown command {other:?} (try `help`)");
        }
    }

    DispatchOutcome::Continue
}

fn ensure_doc(state: &SessionState, err: &mut dyn Write) -> bool {
    if state.doc.is_none() {
        let _ = writeln!(err, "error: no schema loaded (use `load <path>`)");
        return false;
    }
    true
}

pub(crate) fn load_path(
    state: &mut SessionState,
    svc: &DatjitService,
    path: &str,
    out: &mut dyn Write,
    err: &mut dyn Write,
) {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(err, "error: open {path}: {e}");
            return;
        }
    };
    let doc = match svc.parse(&raw) {
        Ok(d) => d,
        Err(e) => {
            let _ = writeln!(err, "error: parse {path}: {e}");
            return;
        }
    };
    let domain = doc.domain.clone();
    let ent_count = doc.entities.len();
    state.doc = Some(doc);
    state.path = Some(PathBuf::from(path));
    let _ = writeln!(out, "loaded {path} (domain={domain}, entities={ent_count})");
}

fn cmd_load(
    state: &mut SessionState,
    svc: &DatjitService,
    args: &[&str],
    out: &mut dyn Write,
    err: &mut dyn Write,
) {
    if args.len() != 1 {
        let _ = writeln!(err, "usage: load <path>");
        return;
    }
    load_path(state, svc, args[0], out, err);
}

fn cmd_reload(
    state: &mut SessionState,
    svc: &DatjitService,
    out: &mut dyn Write,
    err: &mut dyn Write,
) {
    let Some(path) = state.path.clone() else {
        let _ = writeln!(err, "error: nothing to reload (use `load <path>` first)");
        return;
    };
    let path_str = path.to_string_lossy().into_owned();
    load_path(state, svc, &path_str, out, err);
}

fn format_volume(v: &VolumeSpec) -> String {
    match v {
        VolumeSpec::Exact(n) => n.to_string(),
        VolumeSpec::Range(lo, hi) => format!("{lo}..{hi}"),
        VolumeSpec::Inferred => "(inferred)".to_string(),
    }
}

fn cmd_show(state: &SessionState, args: &[&str], out: &mut dyn Write, err: &mut dyn Write) {
    if args.len() != 1 {
        let _ = writeln!(err, "usage: show schema|entities|enums|rules|volume");
        return;
    }
    if !ensure_doc(state, err) {
        return;
    }
    let Some(doc) = &state.doc else {
        return;
    };

    match args[0] {
        "schema" => {
            let ver = doc.version.as_deref().unwrap_or("");
            let _ = writeln!(out, "domain: {}", doc.domain);
            let _ = writeln!(out, "version: {ver}");
            let _ = writeln!(out, "entities: {}", doc.entities.len());
            let _ = writeln!(out, "enums: {}", doc.enums.len());
            let _ = writeln!(out, "rules: {}", doc.rules.len());
        }
        "entities" => {
            for (name, ent) in &doc.entities {
                let _ = writeln!(out, "{name} ({} fields)", ent.fields.len());
            }
        }
        "enums" => {
            if doc.enums.is_empty() {
                let _ = writeln!(out, "(no enums)");
                return;
            }
            for (name, def) in &doc.enums {
                let variants: Vec<&str> = def.variants.iter().map(|v| v.value.as_str()).collect();
                let _ = writeln!(out, "{name}: {}", variants.join(", "));
            }
        }
        "rules" => {
            if doc.rules.is_empty() {
                let _ = writeln!(out, "(no rules)");
                return;
            }
            for (i, rule) in doc.rules.iter().enumerate() {
                let expr = rule
                    .expr_string()
                    .unwrap_or_else(|| format!("{:?}", rule.expression));
                let _ = writeln!(out, "#{}: {expr}", i + 1);
            }
        }
        "volume" => {
            if doc.volume.is_empty() && state.volumes.is_empty() {
                let _ = writeln!(out, "(no volume overrides)");
                return;
            }
            let mut names: Vec<&String> = doc.volume.keys().collect();
            names.sort();
            for name in names {
                if let Some(spec) = doc.volume.get(name) {
                    let _ = writeln!(out, "{name}: {}", format_volume(spec));
                }
            }
            if !state.volumes.is_empty() {
                let _ = writeln!(out, "-- session overrides --");
                for (k, v) in &state.volumes {
                    let _ = writeln!(out, "{k}: {v}");
                }
            }
        }
        other => {
            let _ = writeln!(err, "error: unknown `show` target {other:?}");
        }
    }
}

fn cmd_set(
    state: &mut SessionState,
    svc: &DatjitService,
    args: &[&str],
    out: &mut dyn Write,
    err: &mut dyn Write,
) {
    if args.len() < 2 {
        let _ = writeln!(err, "usage: set <option> <value>");
        return;
    }
    let key = args[0];
    let rest = &args[1..];
    if key != "volume" && !accept_args("set <option> <value>", rest, 1, err) {
        return;
    }
    match key {
        "seed" if rest[0] == "none" => {
            state.seed = None;
            let _ = writeln!(out, "seed=(none)");
        }
        "locale" if rest[0] == "none" => {
            state.locale = None;
            let _ = writeln!(out, "locale=(none)");
        }
        "volume" if rest == ["none"] => {
            state.volumes.clear();
            let _ = writeln!(out, "volume=(none)");
        }
        "seed" => match parse_seed_str(rest[0]) {
            Ok(n) => {
                state.seed = Some(n);
                let _ = writeln!(out, "seed={n}");
            }
            Err(e) => {
                let _ = writeln!(err, "error: invalid seed {:?}: {e}", rest[0]);
            }
        },
        "locale" => {
            state.locale = Some(rest[0].to_string());
            let _ = writeln!(out, "locale={}", rest[0]);
        }
        "format" => match svc.resolve_format(rest[0]) {
            Some(fmt) => {
                state.format = fmt.to_string();
                let _ = writeln!(out, "format={fmt}");
            }
            None => {
                let _ = writeln!(
                    err,
                    "error: unknown format {:?} (available: {})",
                    rest[0],
                    svc.formats().join(", ")
                );
            }
        },
        "volume" => {
            let mut parsed = IndexMap::with_capacity(rest.len());
            for &pair in rest {
                let Some((name, val_str)) = pair.split_once('=') else {
                    let _ = writeln!(err, "error: bad volume override {pair:?} (want Entity=N)");
                    return;
                };
                if name.is_empty() {
                    let _ = writeln!(err, "error: bad volume override {pair:?} (want Entity=N)");
                    return;
                }
                match val_str.parse::<usize>() {
                    Ok(n) => {
                        parsed.insert(name.to_string(), n);
                    }
                    Err(e) => {
                        let _ = writeln!(err, "error: bad volume override {pair:?}: {e}");
                        return;
                    }
                }
            }
            if let Some(doc) = &state.doc {
                if let Err(e) = check_volume_overrides(doc, &parsed) {
                    let _ = writeln!(err, "error: {e}");
                    return;
                }
            }
            for (name, count) in parsed {
                state.volumes.insert(name, count);
            }
            let summary: Vec<String> = state
                .volumes
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            let _ = writeln!(out, "volume={}", summary.join(","));
        }
        "pretty" => {
            match rest[0].to_ascii_lowercase().as_str() {
                "on" | "true" | "yes" | "1" => state.pretty = true,
                "off" | "false" | "no" | "0" => state.pretty = false,
                _ => {
                    let _ = writeln!(err, "error: pretty must be on|off, got {:?}", rest[0]);
                    return;
                }
            }
            let _ = writeln!(out, "pretty={}", state.pretty);
        }
        "output" => {
            state.output = match rest[0] {
                "-" => "stdout".to_string(),
                path => path.to_string(),
            };
            let _ = writeln!(out, "output={}", state.output);
        }
        "sql-dialect" => match SqlDialect::from_str(rest[0]) {
            Ok(d) => {
                state.sql_dialect = d.as_str().to_string();
                let _ = writeln!(out, "sql-dialect={}", state.sql_dialect);
            }
            Err(e) => {
                let _ = writeln!(err, "error: {e}");
            }
        },
        "sql-indexes" => match SqlIndexMode::from_str(rest[0]) {
            Ok(mode) => {
                state.sql_indexes = mode;
                let _ = writeln!(out, "sql-indexes={mode}");
            }
            Err(e) => {
                let _ = writeln!(err, "error: {e}");
            }
        },
        "entity" => {
            if rest[0] == "none" {
                state.entity_filter = None;
                let _ = writeln!(out, "entity=(none)");
            } else {
                state.entity_filter = Some(rest[0].to_string());
                let _ = writeln!(out, "entity={}", rest[0]);
            }
        }
        "profile" => match GenerationProfile::from_str(rest[0]) {
            Ok(p) => {
                state.profile = p;
                let _ = writeln!(out, "profile={p}");
            }
            Err(e) => {
                let _ = writeln!(err, "error: {e}");
            }
        },
        "dirty-rate" => match rest[0].parse::<f64>() {
            Ok(r) if r.is_finite() && (0.0..=1.0).contains(&r) => {
                state.dirty_rate = (r > 0.0).then_some(r);
                let _ = writeln!(out, "dirty-rate={r}");
            }
            _ => {
                let _ = writeln!(
                    err,
                    "error: dirty-rate must be between 0.0 and 1.0, got {:?}",
                    rest[0]
                );
            }
        },
        other => {
            let _ = writeln!(err, "error: unknown set option {other:?}");
        }
    }
}

fn cmd_generate(
    state: &SessionState,
    svc: &DatjitService,
    out: &mut dyn Write,
    err: &mut dyn Write,
) {
    if !ensure_doc(state, err) {
        return;
    }
    let Some(doc) = &state.doc else {
        return;
    };

    if let Some(ref target_entity) = state.entity_filter {
        if !doc.entities.contains_key(target_entity.as_str()) {
            let avail: Vec<&str> = doc.entities.keys().map(String::as_str).collect();
            let _ = writeln!(
                err,
                "error: unknown entity {target_entity:?} (available: {})",
                avail.join(", ")
            );
            return;
        }
    }

    if let Err(e) = svc.validate(doc) {
        let _ = writeln!(err, "error: validate: {e}");
        return;
    }
    for warning in svc.lint(doc) {
        let _ = err.write_all(format!("warning: {warning}\n").as_bytes());
    }

    let gen_opts = GenerateOptions {
        seed: state.seed,
        locale: state.locale.clone(),
        volumes: state.volumes.iter().map(|(k, v)| (k.clone(), *v)).collect(),
        profile: Some(state.profile),
        dirty_rate: state.dirty_rate,
        dirty_kinds: Vec::new(),
        entity_filter: None,
        max_work: None,
    };

    let ds = match svc.generate_with_options(doc, &gen_opts) {
        Ok(d) => d,
        Err(e) => {
            let _ = writeln!(err, "error: generate: {e}");
            return;
        }
    };

    let write_opts = WriteOptions {
        sql_dialect: Some(state.sql_dialect.clone()),
        sql_indexes: state.sql_indexes,
        pretty: state.pretty,
        entity_filter: state.entity_filter.clone(),
        standalone_entity: false,
        ..WriteOptions::default()
    };

    if state.output.is_empty() || state.output == "stdout" {
        if let Err(e) = svc.write(&ds, Some(doc), &state.format, out, &write_opts) {
            let _ = writeln!(err, "error: write: {e}");
        }
        return;
    }

    let path = PathBuf::from(&state.output);
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = fs::create_dir_all(parent) {
                let _ = writeln!(err, "error: open output: {e}");
                return;
            }
        }
    }
    let mut file = match fs::File::create(&path) {
        Ok(f) => f,
        Err(e) => {
            let _ = writeln!(err, "error: open output: {e}");
            return;
        }
    };
    if let Err(e) = svc.write(&ds, Some(doc), &state.format, &mut file, &write_opts) {
        let _ = writeln!(err, "error: write: {e}");
    }
}

fn cmd_validate(
    state: &SessionState,
    svc: &DatjitService,
    out: &mut dyn Write,
    err: &mut dyn Write,
) {
    if !ensure_doc(state, err) {
        return;
    }
    let Some(doc) = &state.doc else {
        return;
    };
    match svc.validate(doc) {
        Ok(()) => {
            let _ = writeln!(out, "ok");
            for warning in svc.lint(doc) {
                let _ = writeln!(out, "warning: {warning}");
            }
        }
        Err(e) => {
            let _ = writeln!(err, "error: validate: {e}");
        }
    }
}

fn cmd_inspect(
    state: &SessionState,
    svc: &DatjitService,
    args: &[&str],
    out: &mut dyn Write,
    err: &mut dyn Write,
) {
    if !ensure_doc(state, err) {
        return;
    }
    let Some(doc) = &state.doc else {
        return;
    };

    let mut infer_tools = false;
    for &arg in args {
        match arg {
            "--infer-tools" => infer_tools = true,
            other => {
                let _ = writeln!(err, "error: unknown inspect flag {other:?}");
                return;
            }
        }
    }

    let insp = svc.inspect(doc);
    let _ = writeln!(out, "domain: {}", insp.domain);
    let _ = writeln!(out, "version: {}", insp.version.as_deref().unwrap_or(""));
    let _ = writeln!(out, "entities: {}", insp.entity_count);
    for e in &insp.entities {
        let _ = writeln!(
            out,
            "- {} (fields={}, deps=[{}], volume={})",
            e.name,
            e.field_count,
            e.dependencies.join(","),
            format_volume(&e.volume_plan)
        );
    }

    if infer_tools {
        let _ = writeln!(out, "tools:");
        for inferred in svc.infer_tools(doc) {
            let mut verbs = Vec::new();
            if inferred.list.is_some() {
                verbs.push("list");
            }
            if inferred.get.is_some() {
                verbs.push("get");
            }
            if inferred.create.is_some() {
                verbs.push("create");
            }
            if inferred.update.is_some() {
                verbs.push("update");
            }
            if inferred.delete.is_some() {
                verbs.push("delete");
            }
            verbs.extend(inferred.relationships.iter().map(|r| r.name.as_str()));
            let _ = writeln!(out, "{}: {}", inferred.entity_name, verbs.join(", "));
        }
    }
}

fn cmd_corpus(
    state: &SessionState,
    svc: &DatjitService,
    args: &[&str],
    out: &mut dyn Write,
    err: &mut dyn Write,
) {
    if args.is_empty() {
        let _ = writeln!(err, "usage: corpus list|info [key]");
        return;
    }
    match args[0] {
        "list" => {
            if args.len() != 1 {
                let _ = writeln!(err, "usage: corpus list");
                return;
            }
            for key in svc.corpus_keys() {
                let _ = writeln!(out, "{key}");
            }
        }
        "info" => {
            if args.len() > 2 {
                let _ = writeln!(err, "usage: corpus info [key]");
                return;
            }
            if args.len() == 2 {
                let status = if svc.corpus().has(args[1]) {
                    "available"
                } else {
                    "missing"
                };
                let _ = writeln!(out, "{}: {status}", args[1]);
                return;
            }
            let locale = state.locale.as_deref().unwrap_or("en-US");
            let keys = svc.corpus_keys();
            let mut total = 0usize;
            for key in &keys {
                match svc.corpus().list(locale, key) {
                    Ok(entries) => total += entries.len(),
                    Err(e) => {
                        let _ = writeln!(err, "error: corpus info {key}: {e}");
                        return;
                    }
                }
            }
            let _ = writeln!(out, "keys: {}", keys.len());
            let _ = writeln!(out, "entries: {total}");
        }
        other => {
            let _ = writeln!(err, "error: unknown corpus subcommand {other:?}");
        }
    }
}

fn cmd_formats(svc: &DatjitService, out: &mut dyn Write) {
    for fmt in svc.formats() {
        let _ = writeln!(out, "{fmt}");
    }
}

fn cmd_schema(
    state: &SessionState,
    svc: &DatjitService,
    args: &[&str],
    out: &mut dyn Write,
    err: &mut dyn Write,
) {
    if args.is_empty() {
        let _ = writeln!(
            err,
            "usage: schema export [json|yaml] | diff <other> [--format text|json] | deps [text|dot|mermaid]"
        );
        return;
    }
    if !ensure_doc(state, err) {
        return;
    }
    let Some(doc) = &state.doc else {
        return;
    };

    match args[0] {
        "export" => {
            if !accept_args("schema export [json|yaml]", args, 2, err) {
                return;
            }
            let fmt = args.get(1).copied().unwrap_or("json");
            let summary = svc.schema_summary(doc);
            let rendered = match fmt {
                "json" => schema_summary_to_json(&summary),
                "yaml" | "yml" => schema_summary_to_yaml(&summary),
                other => {
                    let _ = writeln!(
                        err,
                        "error: unknown export format {other:?} (want json|yaml)"
                    );
                    return;
                }
            };
            match rendered {
                Ok(text) => {
                    let _ = write!(out, "{text}");
                }
                Err(e) => {
                    let _ = writeln!(err, "error: schema export: {e}");
                }
            }
        }
        "deps" => {
            if !accept_args("schema deps [text|dot|mermaid]", args, 2, err) {
                return;
            }
            let fmt = args.get(1).copied().unwrap_or("text");
            let graph = svc.dependency_graph(doc);
            let rendered = match fmt {
                "text" => format_deps_text(&graph),
                "dot" => format_deps_dot(&graph),
                "mermaid" => format_deps_mermaid(&graph),
                other => {
                    let _ = writeln!(
                        err,
                        "error: unknown deps format {other:?} (want text|dot|mermaid)"
                    );
                    return;
                }
            };
            let _ = write!(out, "{rendered}");
        }
        "diff" => {
            let (other_path, fmt) = match args {
                [_, path] => (*path, "text"),
                [_, path, "--format", fmt] => (*path, *fmt),
                _ => {
                    let _ = writeln!(err, "usage: schema diff <other_path> [--format text|json]");
                    return;
                }
            };
            let cur_sum = svc.schema_summary(doc);
            let other_sum = match load_schema_summary(svc, other_path) {
                Ok(s) => s,
                Err(e) => {
                    let _ = writeln!(err, "error: schema diff: {e}");
                    return;
                }
            };
            let diff = diff_schema_summaries(&cur_sum, &other_sum);
            match fmt {
                "text" => {
                    let _ = write!(out, "{}", format_diff_text(&diff));
                }
                "json" => match schema_diff_to_json(&diff) {
                    Ok(s) => {
                        let _ = write!(out, "{s}");
                    }
                    Err(e) => {
                        let _ = writeln!(err, "error: schema diff: {e}");
                    }
                },
                other => {
                    let _ = writeln!(err, "error: unknown diff format {other:?} (want text|json)");
                }
            }
        }
        other => {
            let _ = writeln!(err, "error: unknown schema subcommand {other:?}");
        }
    }
}

fn cmd_sample(
    state: &SessionState,
    svc: &DatjitService,
    args: &[&str],
    out: &mut dyn Write,
    err: &mut dyn Write,
) {
    if args.is_empty() || args.len() > 2 {
        let _ = writeln!(err, "usage: sample <semantic> [N]");
        return;
    }
    let semantic = args[0];
    let count: usize = match args.get(1) {
        Some(n_str) => match n_str.parse::<usize>() {
            Ok(n) if (1..=100).contains(&n) => n,
            _ => {
                let _ = writeln!(err, "error: sample count must be between 1 and 100");
                return;
            }
        },
        None => 5,
    };

    let rt = DatjitRuntime::new(svc.clone());
    let base_seed = state.seed.unwrap_or(0);
    let mut vals = Vec::with_capacity(count);
    for i in 0..count {
        match rt.generate_value(&ValueRequest {
            semantic: Some(semantic.to_string()),
            seed: Some(base_seed.wrapping_add(i as u64)),
            locale: state.locale.clone(),
            profile: Some(state.profile),
            ..ValueRequest::default()
        }) {
            Ok(v) => vals.push(v),
            Err(e) => {
                let _ = writeln!(err, "error: sample: {e}");
                return;
            }
        }
    }

    match values_to_json_pretty(&vals) {
        Ok(rendered) => {
            let _ = writeln!(out, "{rendered}");
        }
        Err(e) => {
            let _ = writeln!(err, "error: sample: {e}");
        }
    }
}

fn cmd_help(args: &[&str], out: &mut dyn Write, err: &mut dyn Write) {
    if args.is_empty() {
        for &name in COMMAND_NAMES {
            if let Some(text) = help_text(name) {
                let _ = writeln!(out, "{text}");
            }
        }
        return;
    }
    if !accept_args("help [<command>]", args, 1, err) {
        return;
    }
    match help_text(args[0]) {
        Some(text) => {
            let _ = writeln!(out, "{text}");
        }
        None => {
            let _ = writeln!(err, "error: no help for {:?}", args[0]);
        }
    }
}

fn cmd_history(state: &SessionState, out: &mut dyn Write) {
    for (idx, entry) in state.history.iter().enumerate() {
        let _ = writeln!(out, "{:>4}  {entry}", idx + 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizer_handles_quotes() {
        let ok = |line: &str| tokenize(line).expect(line);
        assert_eq!(ok(r#"load "a b.yaml"  x"#), ["load", "a b.yaml", "x"]);
        assert_eq!(ok(r"load 'a b'.yaml"), ["load", "a b.yaml"]);
        assert_eq!(
            ok(r#"set output "a \"b\" \c""#),
            ["set", "output", r#"a "b" \c"#]
        );
        assert_eq!(ok(r"load C:\x.yaml ''"), ["load", r"C:\x.yaml", ""]);
        assert!(tokenize("load 'a").is_err());
    }
}
