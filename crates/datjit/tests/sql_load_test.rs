//! Loads generated SQLite SQL into a real SQLite database.
//!
//! Every valid fixture is loaded under each generation profile and with dirty data, and
//! must keep all its rows. Small inline schemas cover DDL that no fixture exercises.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use datjit::{
    DatjitService, GenerateOptions, GeneratedDataSet, GenerationProfile, SqlIndexMode, WriteOptions,
};
use rusqlite::Connection;

const SEED: u64 = 42;

fn fixtures() -> Vec<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    let mut paths: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .map(|entry| entry.expect("read dir entry").path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "yaml"))
        .filter(|p| p.file_name().is_some_and(|name| name != "invalid.yaml"))
        .collect();
    paths.sort();
    assert!(paths.len() >= 30, "found only {} fixtures", paths.len());
    paths
}

fn generate(
    schema: &str,
    opts: &GenerateOptions,
    indexes: SqlIndexMode,
) -> (GeneratedDataSet, String) {
    let svc = DatjitService::new_default();
    let doc = svc.parse(schema).expect("parse");
    svc.validate(&doc).expect("validate");
    let ds = svc.generate_with_options(&doc, opts).expect("generate");
    let mut sql = Vec::new();
    let write_opts = WriteOptions {
        sql_dialect: Some("sqlite".into()),
        sql_indexes: indexes,
        ..WriteOptions::default()
    };
    svc.write(&ds, Some(&doc), "sql", &mut sql, &write_opts)
        .expect("write sql");
    (ds, String::from_utf8(sql).expect("UTF-8 sql"))
}

fn load(sql: &str) -> rusqlite::Result<Connection> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("PRAGMA foreign_keys = ON;")?;
    // Without this SQLite reads an unknown quoted column in an index as a string constant.
    db.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DQS_DDL, false)?;
    db.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DQS_DML, false)?;
    db.execute_batch(sql)?;
    Ok(db)
}

fn count(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |row| row.get(0))
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn load_inline(entities: &str) -> (Connection, String) {
    let schema = format!("domain: t\nversion: 0.1.0\nseed: 42\n{entities}");
    let (_, sql) = generate(&schema, &GenerateOptions::default(), SqlIndexMode::Auto);
    let db = load(&sql).unwrap_or_else(|e| panic!("{e}\n{sql}"));
    (db, sql)
}

#[test]
fn every_fixture_loads_into_sqlite_in_every_mode() {
    let modes = [
        ("realistic", GenerationProfile::Realistic, None),
        ("edge", GenerationProfile::Edge, None),
        ("hostile", GenerationProfile::Hostile, None),
        ("dirty", GenerationProfile::Realistic, Some(0.5)),
    ];
    let mut failures = Vec::new();
    for path in fixtures() {
        let schema = fs::read_to_string(&path).expect("read fixture");
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        for (mode, profile, dirty_rate) in modes {
            for indexes in [SqlIndexMode::Manual, SqlIndexMode::Auto] {
                let opts = GenerateOptions {
                    seed: Some(SEED),
                    profile: Some(profile),
                    dirty_rate,
                    ..GenerateOptions::default()
                };
                let (ds, sql) = generate(&schema, &opts, indexes);
                let db = match load(&sql) {
                    Ok(db) => db,
                    Err(e) => {
                        failures.push(format!("{stem} {mode} {indexes}: {e}"));
                        continue;
                    }
                };
                for (entity, data) in &ds.entities {
                    let rows = count(&db, &format!("SELECT count(*) FROM \"{entity}\""));
                    if rows != data.rows.len() as i64 {
                        failures.push(format!(
                            "{stem} {mode} {indexes}: {entity} has {rows} of {} rows",
                            data.rows.len()
                        ));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn primary_fields_become_the_primary_key() {
    let (db, sql) = load_inline(
        "volume: {A: 3}\nentities:\n  A:\n    id: uuid @primary\n    code: string @unique\n",
    );
    assert_eq!(
        count(&db, "SELECT count(*) FROM pragma_table_info('A') WHERE pk = 1 AND name = 'id' AND \"notnull\" = 1"),
        1,
        "{sql}"
    );
}

#[test]
fn equal_index_names_in_two_entities_load() {
    let (db, sql) = load_inline(
        r#"volume: {A: 2, B: 2, user: 2, user_a: 2}
entities:
  A:
    id: uuid @primary
    code: string
    _indexes: {by_code: {fields: [code]}}
  B:
    id: uuid @primary
    code: string
    _indexes: {by_code: {fields: [code]}}
  user:
    id: uuid @primary
    a_b: ->A
  user_a:
    id: uuid @primary
    b: ->A
"#,
    );
    let declared = "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND sql IS NOT NULL";
    assert_eq!(count(&db, declared), 4, "{sql}");
}

#[test]
fn indexes_on_internal_columns_are_omitted() {
    let (db, sql) = load_inline(
        "volume: {A: 3}\nentities:\n  A:\n    id: uuid @primary\n    code: string @internal @unique\n",
    );
    assert_eq!(count(&db, "SELECT count(*) FROM \"A\""), 3);
    let on_code = "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND sql LIKE '%code%'";
    assert_eq!(count(&db, on_code), 0, "{sql}");
}

#[test]
fn rendered_text_stays_text() {
    let (db, sql) = load_inline(
        "volume: {A: 5}\nentities:\n  A:\n    id: uuid @primary\n    n: int @render(text)\n    ok: bool @render(text)\n",
    );
    let texts = "SELECT count(*) FROM \"A\" WHERE typeof(n) = 'text' AND typeof(ok) = 'text'";
    assert_eq!(count(&db, texts), 5, "{sql}");
}

#[test]
fn entities_without_output_columns_do_not_break_the_script() {
    let (db, sql) = load_inline(
        "volume: {A: 2, B: 2}\nentities:\n  A:\n    id: int @internal @primary\n  B:\n    id: uuid @primary\n",
    );
    assert_eq!(count(&db, "SELECT count(*) FROM \"B\""), 2, "{sql}");
    assert_eq!(
        count(&db, "SELECT count(*) FROM sqlite_master WHERE name = 'A'"),
        0
    );
}

#[test]
fn index_decorator_creates_an_index_in_manual_and_auto_mode() {
    let schema = "domain: t\nversion: 0.1.0\nseed: 42\nvolume: {A: 3}\nentities:\n  A:\n    \
                  id: uuid @primary\n    n: int @index\n    secret: int @index @internal\n";
    for (mode, expected) in [
        (SqlIndexMode::Manual, 1),
        (SqlIndexMode::Auto, 1),
        (SqlIndexMode::None, 0),
    ] {
        let (_, sql) = generate(schema, &GenerateOptions::default(), mode);
        let db = load(&sql).unwrap_or_else(|e| panic!("{e}\n{sql}"));
        let declared =
            "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND sql IS NOT NULL";
        assert_eq!(count(&db, declared), expected, "{mode}:\n{sql}");
    }
}

/// Each key is a union of references to every key of the next layer, so the number of paths
/// to a column type is exponential in the number of layers.
#[test]
fn layered_polymorphic_keys_do_not_multiply_the_work() {
    const LAYERS: usize = 5;
    const WIDTH: usize = 40;
    let mut volume = String::new();
    let mut entities = String::new();
    for layer in 0..LAYERS {
        let key = if layer + 1 == LAYERS {
            "uuid".to_string()
        } else {
            let refs: Vec<String> = (0..WIDTH)
                .map(|i| format!("->L{}x{i}", layer + 1))
                .collect();
            refs.join(" | ")
        };
        for i in 0..WIDTH {
            volume.push_str(&format!("  L{layer}x{i}: 1\n"));
            entities.push_str(&format!("  L{layer}x{i}:\n    id: \"{key} @primary\"\n"));
        }
    }
    let schema = format!("domain: t\nvolume:\n{volume}entities:\n{entities}");

    let start = Instant::now();
    let (_, sql) = generate(&schema, &GenerateOptions::default(), SqlIndexMode::Auto);
    let elapsed = start.elapsed();

    assert!(sql.contains("\"id\" CHAR(36) NOT NULL"), "{sql}");
    assert!(elapsed < Duration::from_secs(10), "took {elapsed:?}");
}
