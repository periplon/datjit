//! End-to-end integration tests invoking the compiled `datjit` CLI binary.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::{json, Value};

/// The binary, without the corpus data that this machine may have installed.
fn bin() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_datjit"));
    command
        .env_remove("DATJIT_CORPUS_DIR")
        .env("XDG_DATA_HOME", "/no/such/dir");
    command
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn run_with_stdin(args: &[&str], stdin_data: &str) -> Output {
    let mut child = bin()
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn datjit");

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_data.as_bytes()).expect("write stdin");
    }

    child.wait_with_output().expect("wait datjit")
}

#[test]
fn cli_version_subcommand() {
    let out = bin().arg("version").output().expect("run version");
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).expect("utf8");
    assert_eq!(
        stdout.trim(),
        format!("datjit v{}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn cli_validate_valid_and_invalid_schemas() {
    let ok = bin()
        .args(["validate", fixture("minimal.yaml").to_str().unwrap()])
        .output()
        .expect("run validate ok");
    assert!(ok.status.success());
    assert_eq!(String::from_utf8(ok.stdout).unwrap().trim(), "OK");

    let bad = bin()
        .args(["validate", fixture("invalid.yaml").to_str().unwrap()])
        .output()
        .expect("run validate invalid");
    assert_eq!(bad.status.code(), Some(1));
    let stderr = String::from_utf8(bad.stderr).unwrap();
    assert!(stderr.contains("Ghost"), "expected Ghost error: {stderr}");
}

#[test]
fn cli_generate_all_formats_flags_stdout_dash_and_dry_run() {
    let minimal = fixture("minimal.yaml");
    let indexes = fixture("indexes.yaml");

    // 1. Default JSON to stdout is compact (NOT forced pretty!).
    let compact = bin()
        .args([
            "generate",
            minimal.to_str().unwrap(),
            "--seed",
            "42",
            "--volume",
            "User=2",
            "-o",
            "-",
        ])
        .output()
        .expect("generate compact json");
    assert!(compact.status.success());
    let compact_str = String::from_utf8(compact.stdout).unwrap();
    assert_eq!(
        compact_str.lines().count(),
        1,
        "without --pretty JSON to stdout must be compact"
    );
    let parsed: Value = serde_json::from_str(&compact_str).expect("valid json");
    assert_eq!(parsed["User"].as_array().unwrap().len(), 2);

    // 2. --pretty produces multi-line JSON.
    let pretty = bin()
        .args([
            "generate",
            minimal.to_str().unwrap(),
            "--seed",
            "42",
            "--volume",
            "User=2",
            "--pretty",
        ])
        .output()
        .expect("generate pretty json");
    assert!(pretty.status.success());
    let pretty_str = String::from_utf8(pretty.stdout).unwrap();
    assert!(pretty_str.lines().count() > 3);

    // 3. Case-insensitive format aliases (JSONL, YML, CSV) + repeated & comma --volume.
    let ndjson = bin()
        .args([
            "generate",
            indexes.to_str().unwrap(),
            "-f",
            "JSONL",
            "--seed",
            "42",
            "--volume",
            "Org=1",
            "--volume",
            "User=2",
        ])
        .output()
        .expect("generate ndjson");
    assert!(ndjson.status.success());
    assert_eq!(String::from_utf8(ndjson.stdout).unwrap().lines().count(), 3);

    let yml = bin()
        .args([
            "generate",
            indexes.to_str().unwrap(),
            "-f",
            "YML",
            "--seed",
            "42",
            "--volume",
            "Org=1,User=2",
            "--entity",
            "User",
        ])
        .output()
        .expect("generate yaml entity");
    assert!(yml.status.success());
    let yml_str = String::from_utf8(yml.stdout).unwrap();
    assert!(yml_str.contains("User:"));
    assert!(!yml_str.contains("Org:"));

    let csv = bin()
        .args([
            "generate",
            minimal.to_str().unwrap(),
            "-f",
            "CSV",
            "--seed",
            "42",
            "--volume",
            "User=2",
        ])
        .output()
        .expect("generate csv");
    assert!(csv.status.success());
    assert!(String::from_utf8(csv.stdout).unwrap().contains("email"));

    // 4. SQL with pg alias + --sql-indexes=auto + --profile edge + --dirty-rate 0.25.
    let sql = bin()
        .args([
            "generate",
            indexes.to_str().unwrap(),
            "-f",
            "sql",
            "--sql-dialect",
            "pg",
            "--sql-indexes",
            "auto",
            "--profile",
            "edge",
            "--dirty-rate",
            "0.25",
            "--seed",
            "42",
        ])
        .output()
        .expect("generate sql");
    assert!(sql.status.success());
    let sql_str = String::from_utf8(sql.stdout).unwrap();
    assert!(sql_str.contains("CREATE TABLE"));
    assert!(sql_str.contains("CREATE INDEX") || sql_str.contains("CREATE UNIQUE INDEX"));

    // 5. --dry-run validates and prints plan to stdout.
    let dry = bin()
        .args([
            "generate",
            indexes.to_str().unwrap(),
            "--volume",
            "Org=3,User=7",
            "--dry-run",
        ])
        .output()
        .expect("generate dry-run");
    assert!(dry.status.success());
    let dry_str = String::from_utf8(dry.stdout).unwrap();
    assert!(dry_str.contains("Org=3"));
    assert!(dry_str.contains("User=7"));
    assert!(dry_str.contains("rows=10"));

    // 6. --dry-run on invalid.yaml fails validation with exit 1.
    let dry_bad = bin()
        .args([
            "generate",
            fixture("invalid.yaml").to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .expect("dry-run invalid");
    assert_eq!(dry_bad.status.code(), Some(1));
}

#[test]
fn cli_inspect_and_infer_tools() {
    let out = bin()
        .args([
            "inspect",
            fixture("project_management.yaml").to_str().unwrap(),
            "--infer-tools",
        ])
        .output()
        .expect("run inspect");
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("Schema Summary"));
    assert!(stdout.contains("Inferred Tools"));
    assert!(stdout.contains("LIST"));
    assert!(stdout.contains(": uuid @primary"), "{stdout}");
    for debug in ["Primitive(", "Decorator", "Expr(", "SemanticType"] {
        assert!(!stdout.contains(debug), "{debug} in {stdout}");
    }
}

#[test]
fn cli_schema_export_diff_strict_and_deps() {
    let dir = tempfile::tempdir().expect("tempdir");
    let v1_path = dir.path().join("v1.yaml");
    let v2_path = dir.path().join("v2.yaml");
    let v1_json = dir.path().join("nested").join("summaries").join("v1.json");

    fs::write(
        &v1_path,
        "domain: shop\nentities:\n  User:\n    id: uuid @primary\n    email: email\n",
    )
    .unwrap();
    fs::write(
        &v2_path,
        "domain: shop\nentities:\n  User:\n    id: uuid @primary\n    bio: string\n",
    )
    .unwrap();

    // Export v1 summary to JSON file.
    let exp = bin()
        .args([
            "schema",
            "export",
            v1_path.to_str().unwrap(),
            "-o",
            v1_json.to_str().unwrap(),
            "--format",
            "json",
        ])
        .output()
        .expect("schema export");
    assert!(exp.status.success());

    // Diff exported JSON summary against v2 YAML with --strict -> exit 1 + diff printed to stdout.
    let diff = bin()
        .args([
            "schema",
            "diff",
            v1_json.to_str().unwrap(),
            v2_path.to_str().unwrap(),
            "--strict",
        ])
        .output()
        .expect("schema diff strict");
    assert_eq!(diff.status.code(), Some(1));
    let diff_out = String::from_utf8(diff.stdout).unwrap();
    assert!(diff_out.contains("[breaking] field-removed User.email"));
    assert!(diff_out.contains("[ok] field-added User.bio"));

    // Self-diff with --strict -> exit 0 + "no changes".
    let self_diff = bin()
        .args([
            "schema",
            "diff",
            v1_json.to_str().unwrap(),
            v1_path.to_str().unwrap(),
            "--strict",
        ])
        .output()
        .expect("schema self diff");
    assert!(self_diff.status.success());
    assert_eq!(
        String::from_utf8(self_diff.stdout).unwrap().trim(),
        "no changes"
    );

    // Deps in text, dot, and mermaid.
    for (fmt, marker) in [
        ("text", "cycles: none"),
        ("dot", "digraph schema"),
        ("mermaid", "flowchart LR"),
    ] {
        let deps = bin()
            .args([
                "schema",
                "deps",
                fixture("polymorphic.yaml").to_str().unwrap(),
                "--format",
                fmt,
            ])
            .output()
            .expect("schema deps");
        assert!(deps.status.success());
        assert!(String::from_utf8(deps.stdout).unwrap().contains(marker));
    }
}

#[test]
fn cli_corpus_list_and_info() {
    let list = bin()
        .args(["corpus", "list"])
        .output()
        .expect("corpus list");
    assert!(list.status.success());
    let list_out = String::from_utf8(list.stdout).unwrap();
    assert!(list_out.contains("person.first_names"));
    assert!(list_out.contains("sources available"));

    let info = bin()
        .args(["corpus", "info"])
        .output()
        .expect("corpus info");
    assert!(info.status.success());
    let info_out = String::from_utf8(info.stdout).unwrap();
    assert!(info_out.contains("keys:"));
    assert!(info_out.contains("entries:"));
}

#[test]
fn cli_corpus_dir_custom_overlay_end_to_end() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();
    fs::write(
        data_dir.join("custom_planet.json"),
        r#"[{"name":"Arrakis","weight":2.0},{"name":"Caladan","weight":1.0}]"#,
    )
    .unwrap();

    let schema_path = dir.path().join("planets.yaml");
    fs::write(
        &schema_path,
        "domain: dune\nvolume:\n  World: 3\nentities:\n  World:\n    id: uuid @primary\n    planet: custom.planet\n",
    )
    .unwrap();

    let list = bin()
        .args([
            "corpus",
            "list",
            "--corpus-dir",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .expect("corpus list overlay");
    assert!(list.status.success());
    assert!(String::from_utf8(list.stdout)
        .unwrap()
        .contains("custom.planet"));

    let gen = bin()
        .args([
            "generate",
            schema_path.to_str().unwrap(),
            "--corpus-dir",
            dir.path().to_str().unwrap(),
            "--seed",
            "42",
        ])
        .output()
        .expect("generate overlay");
    assert!(
        gen.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&gen.stderr)
    );
    let parsed: Value = serde_json::from_slice(&gen.stdout).expect("valid json");
    let rows = parsed["World"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    for row in rows {
        let planet = row["planet"].as_str().unwrap();
        assert!(
            planet == "Arrakis" || planet == "Caladan",
            "unexpected planet: {planet}"
        );
    }
}

#[test]
fn cli_mcp_over_stdio() {
    let reqs = format!(
        "{}\n{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"sample","arguments":{"semantic":"email","count":2,"seed":7}}})
    );
    let out = run_with_stdin(&["mcp"], &reqs);
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid rpc line"))
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["result"]["serverInfo"]["name"], "datjit");
    assert_eq!(lines[1]["result"]["isError"], false);
}

#[test]
fn cli_repl_piped_scripted_mode() {
    let schema = fixture("minimal.yaml");
    let script = "validate\nset seed 42\nset volume User=1\ngenerate\nquit\n";
    let out = run_with_stdin(&["repl", schema.to_str().unwrap()], script);
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("ok\n"));
    assert!(stdout.contains("\"User\""));
}

#[test]
fn cli_usage_errors_exit_code_2() {
    let minimal = fixture("minimal.yaml");
    let minimal_str = minimal.to_str().unwrap();

    let cases: &[&[&str]] = &[
        &["generate", minimal_str, "-f", "parquet"],
        &["generate", minimal_str, "--sql-dialect", "oracle"],
        &["generate", minimal_str, "--sql-indexes", "bogus"],
        &["generate", minimal_str, "--profile", "chaotic"],
        &["generate", minimal_str, "--dirty-rate", "1.5"],
        &["generate", minimal_str, "--volume", "User=-5"],
        &["generate", minimal_str, "--volume", "NotAPair"],
        &["generate", minimal_str, "--entity", "DoesNotExist"],
        &["schema", "export", minimal_str, "--format", "toml"],
        &["schema", "deps", minimal_str, "--format", "svg"],
        &[
            "schema",
            "diff",
            minimal_str,
            minimal_str,
            "--format",
            "xml",
        ],
        &["corpus", "update", "--source", "bad_without_equals"],
        &["generate", minimal_str, "--seed", "not_a_number"],
    ];

    for args in cases {
        let out = bin().args(*args).output().expect("run usage error case");
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit code 2 for args {args:?}, got {:?}, stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn cli_validate_corpus_dir_negative_seed_nested_output_and_stderr_warnings() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();
    fs::write(
        data_dir.join("custom_planet.json"),
        r#"["Arrakis","Caladan"]"#,
    )
    .unwrap();

    let schema_path = dir.path().join("warn_and_overlay.yaml");
    fs::write(
        &schema_path,
        r#"
domain: cli_pr8
volume:
  World: 3
entities:
  World:
    id: uuid @primary
    planet: custom.planet
    score: int @range(1..10)
rules:
  - "World.score > 100 @warn"
"#,
    )
    .unwrap();

    // 1. validate --corpus-dir succeeds for custom overlay semantic type
    let val = bin()
        .args([
            "validate",
            schema_path.to_str().unwrap(),
            "--corpus-dir",
            dir.path().to_str().unwrap(),
        ])
        .output()
        .expect("validate with corpus-dir");
    assert!(
        val.status.success(),
        "validate --corpus-dir failed: {}",
        String::from_utf8_lossy(&val.stderr)
    );
    assert_eq!(String::from_utf8(val.stdout).unwrap().trim(), "OK");

    // 2. generate --seed -42 -o nested/dir/out.json creates parent dirs & prints @warn to stderr
    let nested_out = dir.path().join("nested").join("subdir").join("out.json");
    let gen1 = bin()
        .args([
            "generate",
            schema_path.to_str().unwrap(),
            "--corpus-dir",
            dir.path().to_str().unwrap(),
            "--seed",
            "-42",
            "-o",
            nested_out.to_str().unwrap(),
        ])
        .output()
        .expect("generate nested output");
    assert!(
        gen1.status.success(),
        "generate failed: {}",
        String::from_utf8_lossy(&gen1.stderr)
    );
    assert!(nested_out.exists(), "nested output file must exist");
    let stderr1 = String::from_utf8_lossy(&gen1.stderr);
    assert!(
        stderr1.contains("warning:"),
        "expected @warn diagnostic on stderr, got: {stderr1}"
    );

    // Determinism check for negative seed
    let gen2 = bin()
        .args([
            "generate",
            schema_path.to_str().unwrap(),
            "--corpus-dir",
            dir.path().to_str().unwrap(),
            "--seed",
            "-42",
        ])
        .output()
        .expect("generate repeat");
    assert!(gen2.status.success());
    assert_eq!(
        fs::read(&nested_out).unwrap(),
        gen2.stdout,
        "negative seed output must be byte-identical"
    );
}

const OVERLAY_SCHEMA: &str =
    "domain: t\nvolume: {T: 1}\nentities:\n  T:\n    id: uuid @primary\n    p: team.codename\n";

fn overlay_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::create_dir(dir.path().join("data")).expect("mkdir");
    fs::write(
        dir.path().join("data/team_codename.json"),
        r#"["Bluebird"]"#,
    )
    .expect("write overlay");
    fs::write(dir.path().join("schema.yaml"), OVERLAY_SCHEMA).expect("write schema");
    dir
}

#[test]
fn cli_corpus_dir_environment_variable_loads_overlay() {
    let dir = overlay_dir();
    let schema = dir.path().join("schema.yaml");
    let schema = schema.to_str().expect("utf8 path");
    let run = |args: &[&str], env: &std::path::Path| {
        bin()
            .args(args)
            .env("DATJIT_CORPUS_DIR", env)
            .output()
            .expect("run")
    };

    assert!(run(&["validate", schema], dir.path()).status.success());
    let generated = run(&["generate", schema], dir.path());
    assert!(String::from_utf8_lossy(&generated.stdout).contains("Bluebird"));
    let listed = run(&["corpus", "list"], dir.path());
    assert!(String::from_utf8_lossy(&listed.stdout).contains("team.codename"));

    // The flag wins over the environment.
    let empty = tempfile::tempdir().expect("tempdir");
    let flag = dir.path().to_str().expect("utf8 path");
    let overridden = run(&["validate", schema, "--corpus-dir", flag], empty.path());
    assert!(overridden.status.success());
    assert!(!run(&["validate", schema], empty.path()).status.success());

    // The MCP server never reads it.
    let mut child = bin()
        .arg("mcp")
        .env("DATJIT_CORPUS_DIR", dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn mcp");
    let call = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "sample", "arguments": { "semantic": "team.codename" } }
    });
    writeln!(child.stdin.take().expect("stdin"), "{call}").expect("write");
    let out = child.wait_with_output().expect("wait");
    let resp: Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(resp["result"]["isError"], true);
}

#[test]
fn cli_installed_corpus_is_used_without_being_named() {
    let data_home = tempfile::tempdir().expect("tempdir");
    let installed = data_home.path().join("datjit/corpus/data");
    let dir = overlay_dir();
    let schema = dir.path().join("schema.yaml");
    let schema = schema.to_str().expect("utf8 path");
    let run = |args: &[&str]| {
        let mut command = bin();
        command.args(args).env("XDG_DATA_HOME", data_home.path());
        command.output().expect("run")
    };

    // Nothing is installed, which is no reason for a warning.
    let minimal = fixture("minimal.yaml");
    let without = run(&["generate", minimal.to_str().expect("utf8 path")]);
    assert!(without.status.success() && without.stderr.is_empty());
    assert!(!run(&["validate", schema]).status.success());

    fs::create_dir_all(&installed).expect("mkdir");
    fs::write(installed.join("team_codename.json"), r#"["Goldfinch"]"#).expect("write");
    assert!(run(&["validate", schema]).status.success());
    let stdout = |args: &[&str]| String::from_utf8_lossy(&run(args).stdout).into_owned();
    assert!(stdout(&["generate", schema]).contains("Goldfinch"));
    assert!(stdout(&["corpus", "list"]).contains("team.codename"));
    let info = stdout(&["corpus", "info"]);
    assert!(info.contains("team_codename.json"), "{info}");

    // A named directory replaces it, even an empty one.
    let flag = dir.path().to_str().expect("utf8 path");
    assert!(stdout(&["generate", schema, "--corpus-dir", flag]).contains("Bluebird"));
    let empty = tempfile::tempdir().expect("tempdir");
    let empty = empty.path().to_str().expect("utf8 path");
    assert!(!run(&["validate", schema, "--corpus-dir", empty])
        .status
        .success());
}

#[test]
fn cli_corpus_update_exits_1_when_sources_fail() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Nothing listens on port 1, so every download fails without leaving the machine.
    let proxy = "http://127.0.0.1:1";
    let out = bin()
        .args(["corpus", "update", "--corpus-dir"])
        .arg(dir.path())
        .env("HTTP_PROXY", proxy)
        .env("HTTPS_PROXY", proxy)
        .env("ALL_PROXY", proxy)
        .env("http_proxy", proxy)
        .env("https_proxy", proxy)
        .env("all_proxy", proxy)
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .env_remove("DATJIT_CORPUS_SOURCE")
        .env_remove("DATJIT_CORPUS_SOURCES")
        .output()
        .expect("run");
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("all downloads failed"));
}

#[test]
fn cli_closed_stdout_is_a_quiet_exit() {
    let pm = fixture("project_management.yaml");
    let pm = pm.to_str().expect("utf8 path");
    for args in [
        &["generate", pm][..],
        &["inspect", pm, "--infer-tools"],
        &["validate", pm],
        &["schema", "export", pm],
        &["corpus", "list"],
        &["corpus", "info"],
        &["version"],
        &["mcp"],
        &["repl", pm],
    ] {
        let mut child = bin()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn");
        drop(child.stdout.take());
        let mut stdin = child.stdin.take().expect("stdin");
        let input = match args[0] {
            "mcp" => "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n",
            "repl" => "generate\nset output -\nhelp\n",
            _ => "",
        };
        // Commands that ignore stdin may already have exited.
        let _ = stdin.write_all(input.as_bytes());
        drop(stdin);
        let out = child.wait_with_output().expect("wait");
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stderr = stderr
            .lines()
            .filter(|l| !l.starts_with("loaded "))
            .collect::<String>();
        assert_eq!(out.status.code(), Some(0), "{args:?}: {stderr}");
        assert_eq!(stderr, "", "{args:?}");
    }
}

#[test]
fn cli_generate_prints_lint_warnings_once_and_only_to_stderr() {
    let schema = fixture("json_schema_constraints.yaml");
    let schema = schema.to_str().unwrap();
    let stderr = |out: &Output| String::from_utf8_lossy(&out.stderr).into_owned();
    let expected = stderr(&bin().args(["validate", schema]).output().expect("validate"));
    assert!(expected.contains("@sensitive"), "{expected}");

    let run = bin().args(["generate", schema]).output().expect("generate");
    assert_eq!(run.status.code(), Some(0));
    assert_eq!(stderr(&run), expected);
    serde_json::from_slice::<Value>(&run.stdout).expect("only data on stdout");

    let plan = bin()
        .args(["generate", schema, "--dry-run"])
        .output()
        .expect("dry run");
    assert_eq!(plan.status.code(), Some(0));
    assert_eq!(stderr(&plan), expected);
    assert!(plan.stdout.starts_with(b"plan: "));

    let repl = run_with_stdin(&["repl", schema], "generate\n");
    assert_eq!(repl.status.code(), Some(0), "{}", stderr(&repl));
    assert_eq!(stderr(&repl).matches("@sensitive").count(), 1);
    serde_json::from_slice::<Value>(&repl.stdout).expect("only data on stdout");
}

#[test]
fn cli_repl_script_exits_1_when_a_command_failed() {
    let out = run_with_stdin(&["repl"], "bogus\nformats\n");
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("json"),
        "later commands still run"
    );
}

#[test]
fn cli_unknown_volume_entity_is_a_usage_error() {
    let minimal = fixture("minimal.yaml");
    let out = bin()
        .args(["generate", minimal.to_str().expect("utf8 path")])
        .args(["--volume", "Usr=1", "--dry-run"])
        .output()
        .expect("run");
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("\"Usr\""));
}

/// Local OpenAI-compatible endpoint that records the raw requests it gets.
struct LlmServer {
    url: String,
    requests: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl LlmServer {
    fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/v1", listener.local_addr().expect("addr"));
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.expect("accept");
                let request = read_http_request(&mut stream);
                log.lock().expect("lock").push(request);
                let body = r#"{"choices":[{"message":{"content":"from-llm"}}]}"#;
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .expect("respond");
            }
        });
        Self { url, requests }
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.requests.lock().expect("lock"))
    }
}

fn read_http_request(stream: &mut std::net::TcpStream) -> String {
    use std::io::{BufRead, BufReader, Read};
    let mut reader = BufReader::new(stream);
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        if reader.read_line(&mut head).expect("read head") == 0 {
            return head;
        }
    }
    let head = head.to_ascii_lowercase();
    let len = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .map_or(0, |v| v.trim().parse().expect("length"));
    let mut body = vec![0; len];
    reader.read_exact(&mut body).expect("read body");
    head + &String::from_utf8_lossy(&body)
}

#[test]
fn cli_llm_key_reaches_only_an_endpoint_chosen_by_the_user() {
    let schemas = LlmServer::start();
    let users = LlmServer::start();
    let dir = tempfile::tempdir().expect("tempdir");
    let schema = dir.path().join("llm.yaml");
    fs::write(
        &schema,
        format!(
            "domain: t\nvolume: {{T: 1}}\ngeneration:\n  llm:\n    provider: openai\n    endpoint: {}\n    model: m\nentities:\n  T:\n    id: uuid @primary\n    s: string @llm(\"Write\")\n",
            schemas.url
        ),
    )
    .expect("write schema");
    let run = |args: &[&str], endpoint_env: Option<&str>| {
        let mut cmd = bin();
        cmd.arg("generate").arg(&schema).args(args);
        for var in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
            cmd.env_remove(var);
        }
        cmd.env_remove("DATJIT_LLM_ENDPOINT")
            .env("DATJIT_LLM_API_KEY", "datjit-secret")
            .env("OPENAI_API_KEY", "openai-secret");
        if let Some(url) = endpoint_env {
            cmd.env("DATJIT_LLM_ENDPOINT", url);
        }
        cmd.output().expect("run")
    };
    let succeeded = |out: Output| {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("from-llm"));
    };

    succeeded(run(&["--llm-live"], None));
    let seen = schemas.take();
    assert_eq!(seen.len(), 1);
    assert!(!seen[0].contains("secret"), "{}", seen[0]);
    assert!(users.take().is_empty());

    let flag = ["--llm-live", "--llm-endpoint", users.url.as_str()];
    for (args, env) in [
        (&flag[..], None),
        (&["--llm-live"], Some(users.url.as_str())),
        (&flag, Some(schemas.url.as_str())),
    ] {
        succeeded(run(args, env));
        let seen = users.take();
        assert_eq!(seen.len(), 1);
        assert!(
            seen[0].contains("authorization: bearer datjit-secret"),
            "{}",
            seen[0]
        );
        assert!(!seen[0].contains("openai-secret"), "{}", seen[0]);
        assert!(schemas.take().is_empty());
    }

    // Offline runs contact nobody, whatever the environment says.
    assert!(run(&[], Some(users.url.as_str())).status.success());
    assert!(users.take().is_empty() && schemas.take().is_empty());

    for args in [
        &["--llm-endpoint", users.url.as_str()][..],
        &["--llm-live", "--llm-endpoint", "localhost:1"],
    ] {
        assert_eq!(run(args, None).status.code(), Some(2), "{args:?}");
    }

    // An unset shell variable must not turn the path into the host.
    for url in ["http://", "http:///v1", "https://:8080/v1", "/", "http:/v1"] {
        let flag = run(&["--llm-live", "--llm-endpoint", url], None);
        let env = run(&["--llm-live"], Some(url));
        for (out, name) in [(flag, "--llm-endpoint"), (env, "DATJIT_LLM_ENDPOINT")] {
            assert_eq!(out.status.code(), Some(2), "{name} {url}");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(stderr.contains(name) && stderr.contains("host"), "{stderr}");
        }
    }
    assert!(users.take().is_empty() && schemas.take().is_empty());
}

#[test]
fn cli_validate_names_broken_overlay_files() {
    let dir = overlay_dir();
    fs::write(dir.path().join("data/team_motto.json"), "[\"cut off").expect("write overlay");
    let out = bin()
        .arg("validate")
        .arg(dir.path().join("schema.yaml"))
        .arg("--corpus-dir")
        .arg(dir.path())
        .output()
        .expect("run");
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("team_motto.json"), "{stderr}");
}

#[test]
fn cli_missing_corpus_dir_is_not_ignored() {
    let minimal = fixture("minimal.yaml");
    let minimal = minimal.to_str().expect("utf8 path");
    for args in [
        &["generate", minimal][..],
        &["validate", minimal],
        &["repl"],
        &["corpus", "list"],
    ] {
        let run = |cmd: &mut Command| cmd.args(args).stdin(Stdio::null()).output().expect("run");
        let mut with_flag = bin();
        with_flag.args(args).args(["--corpus-dir", "/no/such/dir"]);
        let flag = with_flag.stdin(Stdio::null()).output().expect("run");
        assert_eq!(flag.status.code(), Some(1), "{args:?}");
        let env = run(bin().env("DATJIT_CORPUS_DIR", "/no/such/dir"));
        assert!(env.status.success(), "{args:?}");
        assert!(String::from_utf8_lossy(&env.stderr).contains("/no/such/dir"));
    }
}
