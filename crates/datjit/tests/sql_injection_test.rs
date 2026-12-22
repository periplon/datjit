//! Schema text must not be able to add statements to the SQL output.

use datjit::{DatjitError, DatjitService, WriteOptions};
use rusqlite::Connection;

const DIALECTS: [&str; 3] = ["postgres", "mysql", "sqlite"];

fn schema(index: &str, code: &str) -> String {
    format!(
        "domain: t\nversion: 0.1.0\nseed: 42\nvolume: {{users: 1, A: 3}}\nentities:\n  \
         users:\n    id: uuid @primary\n  A:\n    id: int @auto @primary\n    n: int\n    \
         code: {code}\n    _indexes:\n      by_n: {{fields: [n], {index}}}\n"
    )
}

/// Write `schema` as SQL without validating it, as an embedding program may do.
fn write_unvalidated(schema: &str, dialect: &str) -> (Result<(), DatjitError>, String) {
    let svc = DatjitService::new_default();
    let doc = svc.parse(schema).expect("parse");
    let ds = svc.generate(&doc).expect("generate");
    let opts = WriteOptions {
        sql_dialect: Some(dialect.into()),
        ..WriteOptions::default()
    };
    let mut sql = Vec::new();
    let result = svc.write(&ds, Some(&doc), "sql", &mut sql, &opts);
    (result, String::from_utf8(sql).expect("UTF-8 sql"))
}

fn validate(schema: &str) -> Result<(), DatjitError> {
    let svc = DatjitService::new_default();
    let doc = svc.parse(schema)?;
    svc.validate(&doc)
}

#[test]
fn index_fragments_that_leave_their_statement_are_refused() {
    for fragment in [
        r#"where: "n > 1 -- recent only""#,
        r#"where: "n > 1; DROP TABLE users""#,
        r#"where: "n > 1\ngo\nDROP TABLE users""#,
        r#"where: "[x'] > 1; DROP TABLE users; --'""#,
        r#"method: "btree (id); DROP TABLE users; --""#,
    ] {
        let schema = schema(fragment, "string");
        let err = validate(&schema).expect_err(fragment).to_string();
        assert!(
            err.contains("A") && err.contains("by_n"),
            "{fragment}: {err}"
        );
        for dialect in DIALECTS {
            let (result, sql) = write_unvalidated(&schema, dialect);
            assert!(result.is_err(), "{dialect} accepted {fragment}:\n{sql}");
            assert_eq!(sql, "", "{dialect} wrote output before refusing {fragment}");
        }
    }
}

#[test]
fn ordinary_index_predicates_still_load() {
    for predicate in [
        "n > 1 AND code <> 'a;b -- c'",
        "(n > 1 OR n < -1) AND code IS NOT NULL",
        "code <> 'it''s /* fine */'",
    ] {
        let schema = schema(&format!("where: \"{predicate}\", method: btree"), "string");
        validate(&schema).unwrap_or_else(|e| panic!("{predicate}: {e}"));
        let (result, sql) = write_unvalidated(&schema, "sqlite");
        result.unwrap_or_else(|e| panic!("{predicate}: {e}"));
        assert!(sql.contains(&format!("WHERE {predicate};\n")), "{sql}");
        let db = Connection::open_in_memory().expect("open");
        db.execute_batch(&sql)
            .unwrap_or_else(|e| panic!("{predicate}: {e}\n{sql}"));
    }
}

#[test]
fn nul_characters_are_refused_before_anything_is_written() {
    let value = schema("unique: false", r#""string @values(\"a\0b\")""#);
    let nested = schema("unique: false", r#""[enum(\"a\0b\")] @len(1..2)""#);
    let name = "domain: t\nversion: 0.1.0\nseed: 42\nvolume: {A: 1}\nentities:\n  A:\n    \
                id: int @auto @primary\n    \"b\\0c\": int\n";
    for (schema, place) in [(&*value, "A.code"), (&*nested, "A.code"), (name, "b\\0c")] {
        for dialect in DIALECTS {
            let (result, sql) = write_unvalidated(schema, dialect);
            let err = result.expect_err(schema).to_string();
            assert!(err.contains("NUL") && err.contains(place), "{err}");
            assert_eq!(sql, "");
        }
    }
}
