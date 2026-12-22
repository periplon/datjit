//! What PostgreSQL and MySQL accept, and keep unchanged, in generated SQL.
//!
//! The tests on servers run if these name a command that reads SQL from its standard input and
//! stops at the first error; otherwise they pass without doing anything:
//!
//! - `DATJIT_TEST_POSTGRES`, such as `psql -qAt -v ON_ERROR_STOP=1 -h localhost -U postgres`
//! - `DATJIT_TEST_MYSQL`, such as `mysql -N --default-character-set=utf8mb4 -h 127.0.0.1 -u root`

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use datjit::{
    DatjitService, GenerateOptions, GeneratedDataSet, GenerationProfile, SqlIndexMode, Value,
    WriteOptions,
};

/// Values that a server refuses or changes if the SQL is careless.
const DELICATE: &str = r#"
domain: t
seed: 42
volume: {V: 1, D: 40}
entities:
  V:
    id: 'int @primary @auto'
    big: 'float @values(1.7976931348623157e308)'
    small: 'float @values(5e-324)'
    plain: 'float @values(0.1)'
    at: 'datetime @values("2024-06-30T12:00:00")'
    zoned: 'datetime @values("2024-06-30T12:00:00+02:00")'
    clock: 'time @values("10:11:12")'
    mixed: 'bool | date @values(true)'
    exact: 'datetime @series(start=2024-06-30T12:00:00Z, interval=1h, jitter=10s)'
    _indexes:
      hash_two: {fields: [id, at], method: hash}
      hash_unique: {fields: [id], method: hash, unique: true}
      hash_one: {fields: [id], method: hash}
  D:
    id: 'int @primary @auto'
    day: 'date @dirty(rate=0.5, format_mix)'
    clock: 'time @dirty(rate=0.5, format_mix)'
    clean: date
"#;

fn generate(
    schema: &str,
    dialect: &str,
    indexes: SqlIndexMode,
    opts: &GenerateOptions,
) -> (GeneratedDataSet, String) {
    let svc = DatjitService::new_default();
    let doc = svc.parse(schema).expect("parse");
    svc.validate(&doc).expect("validate");
    let data = svc.generate_with_options(&doc, opts).expect("generate");
    let write_opts = WriteOptions {
        sql_dialect: Some(dialect.into()),
        sql_indexes: indexes,
        ..WriteOptions::default()
    };
    let mut sql = Vec::new();
    svc.write(&data, Some(&doc), "sql", &mut sql, &write_opts)
        .expect("write");
    (data, String::from_utf8(sql).expect("UTF-8"))
}

fn delicate(dialect: &str) -> String {
    let opts = GenerateOptions::default();
    generate(DELICATE, dialect, SqlIndexMode::Manual, &opts).1
}

fn assert_has(sql: &str, parts: &[&str]) {
    for part in parts {
        assert!(sql.contains(part), "no {part} in:\n{sql}");
    }
}

#[test]
fn postgres_text_keeps_delicate_values() {
    let sql = delicate("postgres");
    assert_has(
        &sql,
        &[
            "(1, 1.7976931348623157e308, 5e-324, 0.1, '2024-06-30T12:00:00Z', \
             '2024-06-30T10:00:00Z', '10:11:12', 'true', '2024-06-30T1",
            "-- datjit: index \"hash_two\": a PostgreSQL \"hash\" index has only one column",
            "CREATE INDEX \"hash_two\" ON \"V\" (\"id\", \"at\");",
            "-- datjit: index \"hash_unique\": a PostgreSQL \"hash\" index cannot be UNIQUE",
            "CREATE UNIQUE INDEX \"hash_unique\" ON \"V\" (\"id\");",
            "CREATE INDEX \"hash_one\" ON \"V\" USING hash (\"id\");",
            "-- datjit: column \"day\" is TEXT",
            "\"day\" TEXT",
            "\"clock\" TEXT",
            "\"clean\" DATE",
        ],
    );
}

#[test]
fn mysql_text_keeps_delicate_values() {
    let sql = delicate("mysql");
    assert_has(
        &sql,
        &[
            "(1, 1.7976931348623157e308, 5e-324, 0.1, '2024-06-30T12:00:00', \
             '2024-06-30T10:00:00', '10:11:12', 'true', '2024-06-30T1",
            "`at` DATETIME,",
            "`exact` DATETIME(6)",
            "`clock` TIME,",
            "`day` TEXT",
            "`clean` DATE",
        ],
    );
}

/// Run `sql` with the client that `variable` names. `None` without a client.
fn run_on_server(variable: &str, sql: &str, what: &str) -> Option<String> {
    let client = std::env::var(variable).ok().filter(|c| !c.is_empty())?;
    let mut words = client.split_whitespace();
    let mut child = Command::new(words.next()?)
        .args(words)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("{variable}: {e}"));
    let mut stdin = child.stdin.take().expect("stdin");
    let input = sql.to_string();
    // A client that stops at an error does not read the rest.
    let writer = std::thread::spawn(move || drop(stdin.write_all(input.as_bytes())));
    let out = child.wait_with_output().expect("wait");
    writer.join().expect("writer");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{what}: {stderr}");
    Some(String::from_utf8(out.stdout).expect("UTF-8"))
}

/// Load `sql` in a session of another time zone, run `query` and remove everything again.
fn load(dialect: &str, sql: &str, query: &str, what: &str) -> Option<String> {
    match dialect {
        "postgres" => {
            let script = format!(
                "BEGIN; CREATE SCHEMA datjit_test; SET search_path = datjit_test;\n\
                 SET timezone = 'America/New_York';\n{sql}\nSET timezone = 'UTC';\n\
                 {query}\nROLLBACK;\n"
            );
            run_on_server("DATJIT_TEST_POSTGRES", &script, what)
        }
        _ => {
            let db = format!("datjit_test_{:?}", std::thread::current().id())
                .replace(|c: char| !c.is_ascii_alphanumeric() && c != '_', "");
            let script = format!(
                "DROP DATABASE IF EXISTS {db}; CREATE DATABASE {db} CHARACTER SET utf8mb4;\n\
                 USE {db}; SET time_zone = '+05:30';\n{sql}\n{query}\nDROP DATABASE {db};\n"
            );
            run_on_server("DATJIT_TEST_MYSQL", &script, what)
        }
    }
}

fn servers_keep_delicate_values(dialect: &str, query: &str) {
    let opts = GenerateOptions::default();
    let (data, sql) = generate(DELICATE, dialect, SqlIndexMode::Manual, &opts);
    let days = data.entities["D"].rows.iter().map(|row| &row["day"]);
    let damaged = days.filter(|day| matches!(day, Value::String(_))).count();
    assert!(damaged > 0);
    if let Some(out) = load(dialect, &sql, query, "delicate values") {
        let counts: Vec<&str> = out.split_whitespace().collect();
        assert_eq!(counts, ["1", &damaged.to_string()]);
    }
}

#[test]
fn postgres_server_keeps_delicate_values() {
    servers_keep_delicate_values(
        "postgres",
        "SELECT count(*) FROM \"V\" WHERE big = 1.7976931348623157e308 AND small = 5e-324 \
         AND plain = 0.1 AND at = '2024-06-30T12:00:00Z' AND zoned = '2024-06-30T10:00:00Z' \
         AND exact <> date_trunc('second', exact) AND clock = '10:11:12' AND mixed = 'true'; \
         SELECT count(*) FROM \"D\" WHERE day !~ '^\\d{4}-\\d\\d-\\d\\d$';",
    );
}

#[test]
fn mysql_server_keeps_delicate_values() {
    servers_keep_delicate_values(
        "mysql",
        "SELECT count(*) FROM V WHERE big = 1.7976931348623157e308 AND small = 5e-324 \
         AND plain = 0.1 AND at = '2024-06-30 12:00:00' AND zoned = '2024-06-30 10:00:00' \
         AND microsecond(exact) <> 0 AND clock = '10:11:12' AND mixed = 'true'; \
         SELECT count(*) FROM D WHERE day NOT RLIKE '^[0-9]{4}-[0-9]{2}-[0-9]{2}$';",
    );
}

/// Every valid fixture, under each profile and with dirty data, keeps all its rows.
fn servers_load_every_fixture(dialect: &str) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    let quote = if dialect == "mysql" { '`' } else { '"' };
    for entry in fs::read_dir(&dir).expect("fixtures") {
        let path = entry.expect("entry").path();
        let name = path.file_name().expect("name").to_string_lossy();
        if name == "invalid.yaml" || path.extension().is_none_or(|e| e != "yaml") {
            continue;
        }
        let schema = fs::read_to_string(&path).expect("read");
        for (profile, dirty, indexes) in [
            (GenerationProfile::Realistic, 0.3, SqlIndexMode::Auto),
            (GenerationProfile::Edge, 0.0, SqlIndexMode::Auto),
            (GenerationProfile::Hostile, 0.0, SqlIndexMode::Manual),
        ] {
            let what = format!("{name}, {profile:?}, {dialect}");
            let opts = GenerateOptions {
                seed: Some(42),
                profile: Some(profile),
                dirty_rate: Some(dirty),
                ..GenerateOptions::default()
            };
            let (data, sql) = generate(&schema, dialect, indexes, &opts);
            let tables: Vec<_> = data
                .entities
                .iter()
                .filter(|(name, _)| sql.contains(&format!("CREATE TABLE {quote}{name}{quote} ")))
                .collect();
            let query: String = tables
                .iter()
                .map(|(name, _)| format!("SELECT count(*) FROM {quote}{name}{quote};\n"))
                .collect();
            let Some(out) = load(dialect, &sql, &query, &what) else {
                return;
            };
            let rows: Vec<String> = tables
                .iter()
                .map(|(_, table)| table.rows.len().to_string())
                .collect();
            assert_eq!(out.lines().collect::<Vec<_>>(), rows, "{what}");
        }
    }
}

#[test]
fn postgres_server_loads_every_fixture() {
    servers_load_every_fixture("postgres");
}

#[test]
fn mysql_server_loads_every_fixture() {
    servers_load_every_fixture("mysql");
}
