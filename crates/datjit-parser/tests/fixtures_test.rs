use std::fs;
use std::path::PathBuf;

use datjit_core::introspect::{
    build_dependency_graph, build_schema_summary, diff_schema_summaries,
};
use datjit_core::model::{Decorator, IndexSource};
use datjit_core::normalize::normalize_document;
use datjit_core::ports::DdlParser;
use datjit_core::types::{PrimitiveType, ReferenceType, TypeExpr};
use datjit_core::validate::validate_document;
use datjit_parser::YamlParser;

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tests")
        .join("fixtures")
}

#[test]
fn test_parse_and_validate_all_fixtures() {
    let dir = fixtures_dir();
    let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
        .expect("read fixtures dir")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("yaml"))
        .collect();
    entries.sort();
    assert!(
        entries.len() >= 31,
        "expected at least 31 fixtures, found {}",
        entries.len()
    );

    let parser = YamlParser;
    for path in entries {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let yaml =
            fs::read_to_string(&path).unwrap_or_else(|e| panic!("failed to read {name}: {e}"));
        let mut doc = parser
            .parse(&yaml)
            .unwrap_or_else(|e| panic!("failed to parse {name}: {e}"));

        // Normalization must be idempotent
        let before = doc.clone();
        normalize_document(&mut doc);
        assert_eq!(doc, before, "normalize_document not idempotent on {name}");

        if name == "invalid.yaml" {
            let err = validate_document(&doc, None)
                .expect_err("invalid.yaml must fail static validation");
            assert!(
                err.to_string().contains("Ghost"),
                "expected Ghost reference diagnostic, got: {err}"
            );
            continue;
        }

        // Static validation must pass on every valid fixture
        validate_document(&doc, None)
            .unwrap_or_else(|e| panic!("validation failed on {name}: {e}"));

        // Introspection must be deterministic and self-diff must be empty
        let sum1 = build_schema_summary(&doc, None, None);
        let sum2 = build_schema_summary(&doc, None, None);
        assert_eq!(sum1, sum2, "non-deterministic SchemaSummary on {name}");
        let diff = diff_schema_summaries(&sum1, &sum2);
        assert!(diff.is_empty(), "self-diff non-empty on {name}");

        // Dependency graph must have no cycles for all valid fixtures
        let graph = build_dependency_graph(&doc);
        assert!(
            graph.cycles.is_empty(),
            "unexpected cycles in {name}: {:?}",
            graph.cycles
        );
    }
}

#[test]
fn test_new_fixtures_detailed_assertions() {
    let parser = YamlParser;
    let load = |file: &str| {
        let yaml = fs::read_to_string(fixtures_dir().join(file))
            .unwrap_or_else(|e| panic!("read {file}: {e}"));
        parser
            .parse(&yaml)
            .unwrap_or_else(|e| panic!("parse {file}: {e}"))
    };

    // 1. dirty_data.yaml
    let dirty = load("dirty_data.yaml");
    assert!(matches!(
        dirty.entities["Customer"].meta.first(),
        Some(Decorator::Dirty {
            rate: Some(r),
            kinds
        }) if (*r - 0.3).abs() < f64::EPSILON && kinds.len() == 4
    ));

    // 2. indexes.yaml
    let indexes = load("indexes.yaml");
    let user_idxs = &indexes.entities["User"].indexes;
    assert_eq!(user_idxs.len(), 3);
    assert_eq!(user_idxs[0].name, "by_email");
    assert_eq!(user_idxs[0].source, IndexSource::Manual);
    assert_eq!(user_idxs[1].name, "by_org_recent");
    assert_eq!(user_idxs[1].method.as_deref(), Some("btree"));
    assert_eq!(
        user_idxs[1].where_clause.as_deref(),
        Some("created_at IS NOT NULL")
    );
    assert_eq!(user_idxs[2].name, "idx_user_org");
    assert_eq!(user_idxs[2].source, IndexSource::Inferred);

    // 3. json_type.yaml
    let json_doc = load("json_type.yaml");
    assert_eq!(
        json_doc.entities["Event"].fields["payload"].type_expr,
        TypeExpr::Primitive(PrimitiveType::Json)
    );
    assert_eq!(
        json_doc.entities["Event"].fields["metadata"].type_expr,
        TypeExpr::Primitive(PrimitiveType::Json)
    );

    // 4. polymorphic.yaml
    let poly = load("polymorphic.yaml");
    let comment = &poly.entities["Comment"];
    let keys: Vec<&str> = comment.fields.keys().map(String::as_str).collect();
    assert_eq!(keys, vec!["id", "body", "author", "author_type"]);
    assert_eq!(
        comment.fields["author"].discriminator.as_deref(),
        Some("author_type")
    );
    assert_eq!(
        comment.fields["author_type"].discriminator_for.as_deref(),
        Some("author")
    );

    // 5. profiles.yaml
    let profiles = load("profiles.yaml");
    assert!(profiles.entities["Account"].fields["motto"]
        .decorators
        .contains(&Decorator::Profile("realistic".into())));

    // 6. scalar_arrays.yaml
    let arrays = load("scalar_arrays.yaml");
    assert_eq!(arrays.entities["Sample"].fields.len(), 4);

    // 7. schema_fidelity.yaml
    let fidelity = load("schema_fidelity.yaml");
    let po = &fidelity.entities["PurchaseOrder"];
    assert_eq!(
        po.fields["requester"].type_expr,
        TypeExpr::Reference(ReferenceType::BelongsTo {
            target: "User".into(),
            target_field: Some("custom_userid".into()),
            optional: false,
        })
    );
    assert!(po.fields["plant"]
        .decorators
        .contains(&Decorator::Coverage { mode: "all".into() }));
    assert!(po.fields["supervisorname"]
        .decorators
        .contains(&Decorator::Lookup {
            ref_field: "supervisorid".into(),
            take_field: "displayname".into(),
        }));

    // 8. time_series.yaml
    let ts = load("time_series.yaml");
    let metric = &ts.entities["Metric"];
    assert!(datjit_core::stateful::is_stateful(&metric.fields["ts"]));
    assert!(datjit_core::stateful::is_stateful(&metric.fields["day"]));
    assert!(datjit_core::stateful::is_stateful(&metric.fields["value"]));
    assert!(datjit_core::stateful::is_stateful(&metric.fields["count"]));
    assert!(datjit_core::stateful::is_stateful(&metric.fields["status"]));

    // 9. LLM fixtures
    for llm_file in [
        "llm_content_generation.yaml",
        "llm_entity_level.yaml",
        "llm_field_level.yaml",
        "llm_lmstudio_restaurant.yaml",
        "llm_openai_provider.yaml",
    ] {
        let doc = load(llm_file);
        assert!(
            doc.generation.llm.is_some(),
            "{llm_file} should have generation.llm config"
        );
    }
}
