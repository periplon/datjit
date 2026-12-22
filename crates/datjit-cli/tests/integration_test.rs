use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use datjit::{DataGenerator, DdlParser, GeneratedDataSet, OutputWriter, Value};
use datjit_corpus::CorpusRegistry;
use datjit_generator::GenerationEngine;
use datjit_output::JsonWriter;
use datjit_parser::YamlParser;

fn test_engine(seed: u64) -> GenerationEngine {
    GenerationEngine::new(Arc::new(CorpusRegistry::new("en-US"))).with_seed(seed)
}

/// Helper: parse a fixture, generate data, and return the dataset.
/// Panics with a clear message on failure.
fn parse_and_generate(fixture: &str) -> GeneratedDataSet {
    let yaml = fs::read_to_string(fixtures_dir().join(fixture))
        .unwrap_or_else(|_| panic!("failed to read {fixture}"));
    let parser = YamlParser;
    let doc = parser
        .parse(&yaml)
        .unwrap_or_else(|e| panic!("failed to parse {fixture}: {e}"));
    let engine = test_engine(42);
    engine
        .generate(&doc)
        .unwrap_or_else(|e| panic!("failed to generate {fixture}: {e}"))
}

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tests")
        .join("fixtures")
}

#[test]
fn test_parse_minimal_yaml_and_generate_json() {
    let yaml = fs::read_to_string(fixtures_dir().join("minimal.yaml"))
        .expect("failed to read minimal.yaml");

    let parser = YamlParser;
    let doc = parser.parse(&yaml).expect("failed to parse minimal.yaml");

    assert_eq!(doc.domain, "test_minimal");
    assert_eq!(doc.entities.len(), 1);
    assert!(doc.entities.contains_key("User"));

    let engine = test_engine(42);
    let dataset = engine.generate(&doc).expect("failed to generate data");

    assert!(dataset.entities.contains_key("User"));
    let user_data = &dataset.entities["User"];
    assert_eq!(user_data.row_count(), 10); // volume: User: 10

    // Write as JSON and verify it is valid
    let writer = JsonWriter::new(false);
    let mut buf = Vec::new();
    writer
        .write(&dataset, &mut buf)
        .expect("failed to write JSON");

    let output = String::from_utf8(buf).expect("output is not valid UTF-8");
    let parsed: serde_json::Value =
        serde_json::from_str(&output).expect("output is not valid JSON");

    assert!(parsed["User"].is_array());
    assert_eq!(parsed["User"].as_array().unwrap().len(), 10);

    // Each user row should have the expected fields
    let first_user = &parsed["User"][0];
    assert!(first_user.get("id").is_some());
    assert!(first_user.get("name").is_some());
    assert!(first_user.get("email").is_some());
    assert!(first_user.get("age").is_some());
    assert!(first_user.get("active").is_some());
}

#[test]
fn test_parse_project_management_yaml_entity_counts() {
    let yaml = fs::read_to_string(fixtures_dir().join("project_management.yaml"))
        .expect("failed to read project_management.yaml");

    let parser = YamlParser;
    let doc = parser
        .parse(&yaml)
        .expect("failed to parse project_management.yaml");

    assert_eq!(doc.domain, "project_management");
    assert_eq!(doc.entities.len(), 4);
    assert!(doc.entities.contains_key("Organization"));
    assert!(doc.entities.contains_key("User"));
    assert!(doc.entities.contains_key("Project"));
    assert!(doc.entities.contains_key("Task"));

    // Verify enum definitions
    assert!(doc.enums.contains_key("Priority"));
    assert_eq!(doc.enums["Priority"].variants.len(), 4);
    assert!(doc.enums.contains_key("TaskStatus"));
    assert_eq!(doc.enums["TaskStatus"].variants.len(), 6);

    let engine = test_engine(42);
    let dataset = engine
        .generate(&doc)
        .expect("failed to generate project_management data");

    // Verify entity row counts match the volume spec
    assert_eq!(dataset.entities["Organization"].row_count(), 5);
    assert_eq!(dataset.entities["User"].row_count(), 50);
    assert_eq!(dataset.entities["Project"].row_count(), 20);
    assert_eq!(dataset.entities["Task"].row_count(), 200);
}

#[test]
fn test_deterministic_output_same_seed() {
    let yaml = fs::read_to_string(fixtures_dir().join("minimal.yaml"))
        .expect("failed to read minimal.yaml");

    let parser = YamlParser;
    let doc = parser.parse(&yaml).expect("failed to parse minimal.yaml");

    let writer = JsonWriter::new(false);

    // Generate twice with the same seed — MUST be byte-for-byte identical including UUIDs!
    let engine1 = test_engine(12345);
    let dataset1 = engine1.generate(&doc).expect("first generation failed");
    let mut buf1 = Vec::new();
    writer
        .write(&dataset1, &mut buf1)
        .expect("first write failed");
    let output1 = String::from_utf8(buf1).unwrap();

    let engine2 = test_engine(12345);
    let dataset2 = engine2.generate(&doc).expect("second generation failed");
    let mut buf2 = Vec::new();
    writer
        .write(&dataset2, &mut buf2)
        .expect("second write failed");
    let output2 = String::from_utf8(buf2).unwrap();

    assert_eq!(
        output1, output2,
        "same seed must produce byte-identical output including UUIDs"
    );

    // Verify a different seed produces different output
    let engine3 = test_engine(99999);
    let dataset3 = engine3.generate(&doc).expect("third generation failed");
    let mut buf3 = Vec::new();
    writer
        .write(&dataset3, &mut buf3)
        .expect("third write failed");
    let output3 = String::from_utf8(buf3).unwrap();

    assert_ne!(
        output1, output3,
        "different seeds should produce different output"
    );
}

#[test]
fn test_named_enums_generate_valid_variants() {
    let yaml = fs::read_to_string(fixtures_dir().join("project_management.yaml"))
        .expect("failed to read project_management.yaml");

    let parser = YamlParser;
    let doc = parser.parse(&yaml).expect("failed to parse");

    let engine = test_engine(42);
    let dataset = engine.generate(&doc).unwrap();
    let tasks = &dataset.entities["Task"];

    let valid_priorities: std::collections::HashSet<&str> = ["critical", "high", "medium", "low"]
        .iter()
        .copied()
        .collect();
    let valid_statuses: std::collections::HashSet<&str> = [
        "backlog",
        "todo",
        "in_progress",
        "review",
        "done",
        "cancelled",
    ]
    .iter()
    .copied()
    .collect();

    for row in &tasks.rows {
        let priority = row["priority"].to_output_string();
        let status = row["status"].to_output_string();
        assert!(
            valid_priorities.contains(priority.as_str()),
            "Task priority '{}' is not a valid Priority variant",
            priority
        );
        assert!(
            valid_statuses.contains(status.as_str()),
            "Task status '{}' is not a valid TaskStatus variant",
            status
        );
    }
}

#[test]
fn test_from_decorator_derives_email_from_name() {
    let yaml = fs::read_to_string(fixtures_dir().join("minimal.yaml"))
        .expect("failed to read minimal.yaml");

    let parser = YamlParser;
    let doc = parser.parse(&yaml).expect("failed to parse");

    let engine = test_engine(42);
    let dataset = engine.generate(&doc).unwrap();
    let users = &dataset.entities["User"];

    for row in &users.rows {
        let name = row["name"].to_output_string();
        let email = row["email"].to_output_string();
        let name_parts: Vec<&str> = name.split_whitespace().collect();
        if name_parts.len() >= 2 {
            let expected_local = format!(
                "{}.{}",
                name_parts[0].to_lowercase(),
                name_parts[1].to_lowercase()
            );
            assert!(
                email.starts_with(&expected_local),
                "Row email '{}' should derive from name '{}' (expected prefix '{}')",
                email,
                name,
                expected_local
            );
        }
        assert!(email.contains('@'));
    }
}

// ---------------------------------------------------------------------------
// Fixture coverage tests: ensure every DDL feature fixture parses & generates
// ---------------------------------------------------------------------------

#[test]
fn test_fixture_primitives_and_params() {
    let ds = parse_and_generate("primitives_and_params.yaml");
    let rows = &ds.entities["AllPrimitives"];
    assert_eq!(rows.row_count(), 20);
    // Verify all primitive fields are present
    let r = &rows.rows[0];
    for field in &[
        "id",
        "label",
        "label_bounded",
        "count",
        "count_32",
        "ratio",
        "ratio_32",
        "price",
        "active",
        "created",
        "birthday",
        "alarm",
        "elapsed",
        "token",
        "payload",
        "payload_small",
    ] {
        assert!(r.contains_key(*field), "missing field: {field}");
    }
}

#[test]
fn test_fixture_semantic_types() {
    let ds = parse_and_generate("semantic_types.yaml");
    assert_eq!(ds.entities.len(), 9);
    for (name, data) in &ds.entities {
        assert_eq!(data.row_count(), 10, "{name} should have 10 rows");
    }
    // Spot-check a few semantic values
    let person = &ds.entities["Person"].rows[0];
    let name = person["full_name"].to_output_string();
    assert!(
        name.contains(' '),
        "person.full should have first+last: {name}"
    );

    let contact = &ds.entities["Contact"].rows[0];
    let email = contact["email"].to_output_string();
    assert!(email.contains('@'), "email should contain @: {email}");
}

#[test]
fn test_fixture_enums_and_distributions() {
    let ds = parse_and_generate("enums_and_distributions.yaml");
    let enums = &ds.entities["EnumSampler"];
    assert_eq!(enums.row_count(), 100);

    let valid_colors: std::collections::HashSet<&str> =
        ["red", "green", "blue", "yellow"].iter().copied().collect();
    let valid_tiers: std::collections::HashSet<&str> =
        ["free", "pro", "enterprise"].iter().copied().collect();
    let valid_priorities: std::collections::HashSet<&str> = ["critical", "high", "medium", "low"]
        .iter()
        .copied()
        .collect();

    for row in &enums.rows {
        let color = row["color"].to_output_string();
        assert!(
            valid_colors.contains(color.as_str()),
            "invalid color: {color}"
        );
        let tier = row["tier"].to_output_string();
        assert!(valid_tiers.contains(tier.as_str()), "invalid tier: {tier}");
        let priority = row["priority"].to_output_string();
        assert!(
            valid_priorities.contains(priority.as_str()),
            "invalid priority: {priority}"
        );
    }

    // Verify distributions produce values in range
    let dists = &ds.entities["DistSampler"];
    for row in &dists.rows {
        if let Value::Int(score) = &row["score"] {
            assert!(*score >= 0 && *score <= 100, "score out of range: {score}");
        }
    }
}

#[test]
fn test_fixture_decorators() {
    let ds = parse_and_generate("decorators.yaml");
    let constrained = &ds.entities["Constrained"];
    assert_eq!(constrained.row_count(), 50);

    // Verify range constraints
    for row in &constrained.rows {
        if let Value::Int(age) = &row["age"] {
            assert!(*age >= 18 && *age <= 65, "age out of range: {age}");
        }
        // Verify length constraints
        let title = row["title"].to_output_string();
        assert!(title.len() >= 5, "title too short: '{title}'");
    }

    // Verify uniqueness on emails
    let emails: Vec<_> = constrained
        .rows
        .iter()
        .map(|r| r["email"].to_output_string())
        .collect();
    let unique: std::collections::HashSet<_> = emails.iter().collect();
    assert_eq!(emails.len(), unique.len(), "emails should be unique");

    // Verify pattern templates
    let patterned = &ds.entities["Patterned"];
    for row in &patterned.rows {
        let sku = row["sku"].to_output_string();
        assert!(sku.starts_with("SKU-"), "sku should start with SKU-: {sku}");
    }
}

#[test]
fn test_fixture_references() {
    let ds = parse_and_generate("references.yaml");
    assert_eq!(ds.entities["Department"].row_count(), 5);
    assert_eq!(ds.entities["Employee"].row_count(), 30);
    assert_eq!(ds.entities["Project"].row_count(), 10);
    assert_eq!(ds.entities["Task"].row_count(), 50);

    // Verify references are present (either Ref or Null for optionals)
    for row in &ds.entities["Task"].rows {
        assert!(row.contains_key("project"));
        assert!(row.contains_key("assignee"));
        assert!(row.contains_key("parent"));
    }
}

#[test]
fn test_fixture_coherence_groups() {
    let ds = parse_and_generate("coherence_groups.yaml");

    // Verify location coherence: timezone matches city/state
    let offices = &ds.entities["Office"];
    for row in &offices.rows {
        let tz = row["timezone"].to_output_string();
        assert!(tz.contains('/'), "timezone should be IANA format: {tz}");
        let phone = row["phone"].to_output_string();
        assert!(
            phone.starts_with("+1-"),
            "phone should start with +1-: {phone}"
        );
    }

    // Verify identity coherence: email derived from first+last
    let employees = &ds.entities["Employee"];
    for row in &employees.rows {
        let first = row["first_name"].to_output_string();
        let email = row["email"].to_output_string();
        assert!(
            email.starts_with(&first.to_lowercase()),
            "email '{email}' should start with first name '{first}'"
        );
    }
}

#[test]
fn test_fixture_entity_meta() {
    let ds = parse_and_generate("entity_meta.yaml");

    // Verify @timestamps adds created_at and updated_at
    let users = &ds.entities["User"];
    assert_eq!(users.row_count(), 10);
    for row in &users.rows {
        assert!(
            row.contains_key("created_at"),
            "User should have created_at from @timestamps"
        );
        assert!(
            row.contains_key("updated_at"),
            "User should have updated_at from @timestamps"
        );
    }
}

#[test]
fn test_fixture_rules() {
    let ds = parse_and_generate("rules.yaml");
    let users = &ds.entities["User"];
    assert_eq!(users.row_count(), 10);

    // @strict rule: age >= 18
    for row in &users.rows {
        if let Value::Int(age) = &row["age"] {
            assert!(*age >= 18, "strict rule violated: age {age} < 18");
        }
    }

    // @strict rule: amount > 0
    let orders = &ds.entities["Order"];
    for row in &orders.rows {
        if let Value::Float(amount) = &row["amount"] {
            assert!(*amount > 0.0, "strict rule violated: amount {amount} <= 0");
        }
    }
}

#[test]
fn test_fixture_derived_fields() {
    let ds = parse_and_generate("derived_fields.yaml");
    let products = &ds.entities["Product"];
    assert_eq!(products.row_count(), 20);

    for row in &products.rows {
        // Verify slug is derived from name
        assert!(row.contains_key("slug"), "Product should have derived slug");
        assert!(
            row.contains_key("name_lower"),
            "Product should have derived name_lower"
        );
        assert!(
            row.contains_key("tax_amount"),
            "Product should have derived tax_amount"
        );
    }
}

#[test]
fn test_fixture_compound_types() {
    let ds = parse_and_generate("compound_types.yaml");
    let records = &ds.entities["Record"];
    assert_eq!(records.row_count(), 15);

    for row in &records.rows {
        // List field should be a List
        assert!(
            matches!(&row["tags"], Value::List(_)),
            "tags should be a list, got: {:?}",
            row["tags"]
        );
        // Tuple should be a Tuple
        assert!(
            matches!(&row["coordinates"], Value::Tuple(_)),
            "coordinates should be a tuple, got: {:?}",
            row["coordinates"]
        );
    }
}

#[test]
fn test_fixture_named_types() {
    let ds = parse_and_generate("named_types.yaml");
    assert_eq!(ds.entities["Customer"].row_count(), 10);
    assert_eq!(ds.entities["Vendor"].row_count(), 5);

    // Named enum Tier should resolve to valid variants
    let valid_tiers: std::collections::HashSet<&str> = ["free", "basic", "premium", "enterprise"]
        .iter()
        .copied()
        .collect();
    for row in &ds.entities["Customer"].rows {
        let tier = row["tier"].to_output_string();
        assert!(valid_tiers.contains(tier.as_str()), "invalid tier: {tier}");
    }
}

#[test]
fn test_fixture_json_schema_constraints() {
    let ds = parse_and_generate("json_schema_constraints.yaml");
    let products = &ds.entities["Product"];
    assert_eq!(products.row_count(), 20);

    for row in &products.rows {
        // exclusive lower bound: price > 0 (not >= 0)
        if let Value::Float(price) = &row["price"] {
            assert!(
                *price > 0.0,
                "price should be > 0 (exclusive), got: {price}"
            );
        }

        // exclusive upper bound: discount_pct < 100
        if let Value::Float(d) = &row["discount_pct"] {
            assert!(
                *d < 100.0,
                "discount_pct should be < 100 (exclusive), got: {d}"
            );
        }

        // both exclusive: 0 < internal_score < 10
        if let Value::Float(s) = &row["internal_score"] {
            assert!(
                *s > 0.0 && *s < 10.0,
                "internal_score should be in (0,10), got: {s}"
            );
        }

        // multipleOf(0.05): wholesale_price should be a multiple of 0.05
        if let Value::Float(wp) = &row["wholesale_price"] {
            let remainder = (*wp / 0.05).round() * 0.05 - *wp;
            assert!(
                remainder.abs() < 1e-9,
                "wholesale_price {wp} is not a multiple of 0.05"
            );
        }

        // multipleOf(5): quantity_pack should be a multiple of 5
        if let Value::Int(qp) = &row["quantity_pack"] {
            assert!(*qp % 5 == 0, "quantity_pack {qp} is not a multiple of 5");
        }

        // emin(0): min_order should be > 0 (exclusive)
        if let Value::Int(mo) = &row["min_order"] {
            assert!(*mo >= 1, "min_order should be > 0 (exclusive), got: {mo}");
        }

        // uniqueItems: tags should have no duplicates
        if let Value::List(tags) = &row["tags"] {
            let tag_strs: Vec<_> = tags.iter().map(|t| t.to_output_string()).collect();
            let unique: std::collections::HashSet<_> = tag_strs.iter().collect();
            assert_eq!(
                tag_strs.len(),
                unique.len(),
                "tags should have unique items"
            );
            assert!(!tag_strs.is_empty(), "tags should have at least 1 item");
            assert!(tag_strs.len() <= 5, "tags should have at most 5 items");
        }

        // const via @values: api_version should always be "v2"
        let api = row["api_version"].to_output_string();
        assert_eq!(api, "v2", "api_version should be const 'v2', got: {api}");
    }

    // Test dependentRequired: when method is non-null, shipped_at and tracking_number should also be non-null
    let shipments = &ds.entities["Shipment"];
    assert_eq!(shipments.row_count(), 15);
    for row in &shipments.rows {
        let method = &row["method"];
        if !method.is_null() {
            let shipped_at = &row["shipped_at"];
            let tracking = &row["tracking_number"];
            assert!(
                !shipped_at.is_null(),
                "shipped_at should be non-null when method is non-null"
            );
            assert!(
                !tracking.is_null(),
                "tracking_number should be non-null when method is non-null"
            );
        }
    }
}

#[test]
fn test_fixture_json_type() {
    let ds = parse_and_generate("json_type.yaml");
    let events = &ds.entities["Event"];
    assert_eq!(events.row_count(), 12);

    for row in &events.rows {
        assert!(row.contains_key("payload"));
        assert!(row.contains_key("metadata"));
        match &row["samples"] {
            Value::List(items) => assert!((2..=4).contains(&items.len())),
            other => panic!("expected List for samples, got {other:?}"),
        }
        assert!(matches!(&row["attributes"], Value::Map(_)));
        assert!(row.contains_key("extra"));
    }
}

#[test]
fn test_fixture_polymorphic() {
    let ds = parse_and_generate("polymorphic.yaml");
    assert_eq!(ds.entities["User"].row_count(), 5);
    assert_eq!(ds.entities["Org"].row_count(), 5);
    assert_eq!(ds.entities["Comment"].row_count(), 8);

    let user_ids: std::collections::HashSet<String> = ds.entities["User"]
        .rows
        .iter()
        .map(|r| r["id"].to_output_string())
        .collect();
    let org_ids: std::collections::HashSet<String> = ds.entities["Org"]
        .rows
        .iter()
        .map(|r| r["id"].to_output_string())
        .collect();

    for row in &ds.entities["Comment"].rows {
        let author_type = row["author_type"].to_output_string();
        let author_id = row["author"].to_output_string();
        match author_type.as_str() {
            "User" => assert!(user_ids.contains(&author_id)),
            "Org" => assert!(org_ids.contains(&author_id)),
            other => panic!("unexpected author_type discriminator: {other}"),
        }
    }
}

#[test]
fn test_fixture_scalar_arrays() {
    let ds = parse_and_generate("scalar_arrays.yaml");
    let samples = &ds.entities["Sample"];
    assert_eq!(samples.row_count(), 12);

    for row in &samples.rows {
        match &row["scores"] {
            Value::List(items) => {
                assert!((2..=4).contains(&items.len()));
                assert!(items.iter().all(|v| matches!(v, Value::Int(_))));
            }
            other => panic!("expected List of Int for scores, got {other:?}"),
        }
        match &row["labels"] {
            Value::List(items) => {
                assert!((2..=4).contains(&items.len()));
                assert!(items.iter().all(|v| matches!(v, Value::String(_))));
            }
            other => panic!("expected List of String for labels, got {other:?}"),
        }
        assert!(matches!(&row["counts"], Value::Map(_)));
    }
}

#[test]
fn test_fixture_llm_schemas_offline_deterministic() {
    for fixture in [
        "llm_field_level.yaml",
        "llm_entity_level.yaml",
        "llm_content_generation.yaml",
        "llm_openai_provider.yaml",
        "llm_lmstudio_restaurant.yaml",
    ] {
        let ds1 = parse_and_generate(fixture);
        let ds2 = parse_and_generate(fixture);
        assert!(ds1.total_rows() > 0, "{fixture} generated 0 rows");
        for (entity, data1) in &ds1.entities {
            assert_eq!(
                data1.rows, ds2.entities[entity].rows,
                "{fixture}.{entity} offline LLM generation must be deterministic"
            );
        }
    }
}

#[test]
fn test_fixture_gl_string_rules() {
    let ds = parse_and_generate("gl_string_rules.yaml");
    assert_eq!(ds.entities["Region"].row_count(), 5);
    assert_eq!(ds.entities["Policy"].row_count(), 50);
    assert_eq!(ds.entities["Claim"].row_count(), 120);
    assert_eq!(ds.entities["ClaimLine"].row_count(), 300);

    // Region PK uses @pattern("REG-{000}") (NOT a UUID!)
    for row in &ds.entities["Region"].rows {
        assert!(row["id"].to_output_string().starts_with("REG-"));
    }
    // Policy deductible uses typed float @values(...)
    for row in &ds.entities["Policy"].rows {
        assert!(matches!(row["deductible"], Value::Float(_)));
        assert!(row["id"].to_output_string().starts_with("POL-"));
    }
}

#[test]
fn test_fixture_ecommerce() {
    let ds = parse_and_generate("ecommerce.yaml");
    assert_eq!(ds.entities["Order"].row_count(), 20);
    assert_eq!(ds.entities["OrderItem"].row_count(), 50);
    assert_eq!(ds.entities["Return"].row_count(), 10);
    assert_eq!(ds.entities["Shipment"].row_count(), 15);

    for row in &ds.entities["Order"].rows {
        for field in ["status", "payment_method", "fulfillment", "discount"] {
            assert!(
                !row[field].to_output_string().is_empty(),
                "Order.{field} must be non-empty"
            );
        }
    }
    for row in &ds.entities["OrderItem"].rows {
        for field in ["department", "aisle", "category"] {
            assert!(
                !row[field].to_output_string().is_empty(),
                "OrderItem.{field} must be non-empty"
            );
        }
    }
    for row in &ds.entities["Return"].rows {
        assert!(!row["reason"].to_output_string().is_empty());
    }
    for row in &ds.entities["Shipment"].rows {
        assert!(!row["carrier"].to_output_string().is_empty());
        assert!(!row["tracking"].to_output_string().is_empty());
    }
}

#[test]
fn test_fixture_indexes_sql_modes() {
    use datjit::{DatjitService, SqlIndexMode, WriteOptions};

    let yaml = fs::read_to_string(fixtures_dir().join("indexes.yaml")).expect("read indexes.yaml");
    let svc = DatjitService::builder().with_seed(42).build().unwrap();
    let doc = svc.parse(&yaml).unwrap();
    svc.validate(&doc).unwrap();
    let ds = svc.generate(&doc).unwrap();

    assert_eq!(ds.entities["Org"].row_count(), 2);
    assert_eq!(ds.entities["User"].row_count(), 3);

    let render_sql = |mode: SqlIndexMode| -> String {
        let mut buf = Vec::new();
        let opts = WriteOptions {
            sql_dialect: Some("postgres".to_string()),
            sql_indexes: mode,
            ..WriteOptions::default()
        };
        svc.write(&ds, Some(&doc), "sql", &mut buf, &opts).unwrap();
        String::from_utf8(buf).unwrap()
    };

    let sql_manual = render_sql(SqlIndexMode::Manual);
    assert!(sql_manual.contains("CREATE UNIQUE INDEX"));
    assert!(sql_manual.contains("by_email"));
    assert!(sql_manual.contains("by_org_recent"));
    assert!(sql_manual.contains("USING btree"));
    assert!(sql_manual.contains("WHERE created_at IS NOT NULL"));
    let manual_idx_count = sql_manual
        .lines()
        .filter(|l| l.starts_with("CREATE INDEX") || l.starts_with("CREATE UNIQUE INDEX"))
        .count();
    assert_eq!(
        manual_idx_count, 2,
        "manual mode should emit only the 2 declared indexes:\n{sql_manual}"
    );

    let sql_auto = render_sql(SqlIndexMode::Auto);
    let auto_idx_count = sql_auto
        .lines()
        .filter(|l| l.starts_with("CREATE INDEX") || l.starts_with("CREATE UNIQUE INDEX"))
        .count();
    assert!(
        auto_idx_count > manual_idx_count,
        "auto mode should emit inferred FK index in addition to manual indexes:\n{sql_auto}"
    );
    assert!(
        sql_auto.contains("\"org\""),
        "auto mode should infer index on User.org reference:\n{sql_auto}"
    );

    let sql_none = render_sql(SqlIndexMode::None);
    assert!(sql_none.contains("CREATE TABLE"));
    assert!(sql_none.contains("INSERT INTO"));
    assert!(
        !sql_none.contains("CREATE INDEX") && !sql_none.contains("CREATE UNIQUE INDEX"),
        "none mode must suppress all CREATE INDEX statements:\n{sql_none}"
    );
}

/// Convert a `YYYY-MM-DD` date string to days since 1970-01-01 (Hinnant algorithm).
fn parse_ymd_days(s: &str) -> i64 {
    let mut parts = s.split('-');
    let y: i64 = parts
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("invalid YYYY-MM-DD year: {s}"));
    let m: i64 = parts
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("invalid YYYY-MM-DD month: {s}"));
    let d: i64 = parts
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("invalid YYYY-MM-DD day: {s}"));
    assert!(parts.next().is_none(), "trailing components in date: {s}");
    let y_adj = y - i64::from(m <= 2);
    let era = y_adj.div_euclid(400);
    let yoe = y_adj.rem_euclid(400);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[test]
fn test_fixture_time_series() {
    let ds = parse_and_generate("time_series.yaml");
    let metrics = &ds.entities["Metric"];
    let controls = &ds.entities["Control"];
    assert_eq!(metrics.row_count(), 24);
    assert_eq!(controls.row_count(), 5);

    // @series monotonic timestamps & exact daily progression
    let mut prev_ts: Option<String> = None;
    let mut prev_day: Option<i64> = None;
    let mut prev_status: Option<String> = None;

    for (idx, row) in metrics.rows.iter().enumerate() {
        let ts = row["ts"].to_output_string();
        if let Some(prev) = &prev_ts {
            assert!(
                ts >= *prev,
                "Metric.ts must be monotonically non-decreasing at row {idx}: {prev} -> {ts}"
            );
        }
        prev_ts = Some(ts);

        let day_str = row["day"].to_output_string();
        let day = parse_ymd_days(&day_str);
        if let Some(prev) = prev_day {
            assert_eq!(
                day,
                prev + 1,
                "Metric.day should step by 1 day at row {idx}"
            );
        } else {
            assert_eq!(day_str, "2026-01-01");
        }
        prev_day = Some(day);

        // @walk float & int bounds + row-0 exact start
        let val = row["value"].as_f64().expect("float walk value");
        assert!((0.0..=200.0).contains(&val), "value out of clamp: {val}");
        if idx == 0 {
            assert!(
                (val - 100.0).abs() < 1e-9,
                "row 0 value should start at 100"
            );
        }

        let cnt = row["count"].as_i64().expect("int walk count");
        assert!((0..=500).contains(&cnt), "count out of clamp: {cnt}");
        if idx == 0 {
            assert_eq!(cnt, 10, "row 0 count should start at 10");
        }

        // @chain valid Markov progression with absorbing terminal states
        let status = row["status"].to_output_string();
        if idx == 0 {
            assert_eq!(status, "pending");
        }
        if let Some(prev) = &prev_status {
            match prev.as_str() {
                "pending" => assert!(
                    status == "shipped" || status == "cancelled",
                    "invalid transition from pending: {status}"
                ),
                "shipped" => assert_eq!(status, "delivered"),
                "delivered" => assert_eq!(status, "delivered"),
                "cancelled" => assert_eq!(status, "cancelled"),
                other => panic!("unexpected state: {other}"),
            }
        }
        prev_status = Some(status);
    }
}

#[test]
fn test_fixture_dirty_data() {
    let ds1 = parse_and_generate("dirty_data.yaml");
    let ds2 = parse_and_generate("dirty_data.yaml");

    assert_eq!(ds1.entities["Customer"].row_count(), 12);
    assert_eq!(ds1.entities["Order"].row_count(), 15);
    assert_eq!(
        ds1.entities["Customer"].rows, ds2.entities["Customer"].rows,
        "dirty_data Customer generation must be deterministic"
    );
    assert_eq!(
        ds1.entities["Order"].rows, ds2.entities["Order"].rows,
        "dirty_data Order generation must be deterministic"
    );

    let mut customer_ids = std::collections::HashSet::new();
    let mut non_null_emails = std::collections::HashSet::new();
    for row in &ds1.entities["Customer"].rows {
        assert!(!row["id"].is_null(), "@primary id must never be dirtied");
        customer_ids.insert(row["id"].to_output_string());
        if !row["email"].is_null() {
            let email = row["email"].to_output_string();
            assert!(
                non_null_emails.insert(email.clone()),
                "@unique Customer.email collision after dirty pass: {email}"
            );
        }
    }

    for row in &ds1.entities["Order"].rows {
        assert!(!row["id"].is_null());
        let cust_ref = row["customer"].to_output_string();
        assert!(
            customer_ids.contains(&cust_ref),
            "Order.customer FK must remain clean and valid: {cust_ref}"
        );
        assert!(
            row["sku"].to_output_string().starts_with("SKU-"),
            "Order.sku pattern field without @dirty must remain clean"
        );
    }

    // Confirm dirty mutations actually fired (e.g. non-ISO signup_date or null/whitespace note).
    let has_dirty_signal = ds1.entities["Customer"].rows.iter().any(|r| {
        let dt = r["signup_date"].to_output_string();
        r["name"].is_null()
            || r["city"].is_null()
            || r["status"].is_null()
            || (!dt.is_empty() && !dt.contains('T'))
    }) || ds1.entities["Order"].rows.iter().any(|r| {
        let note = r["note"].to_output_string();
        r["note"].is_null() || note != note.trim() || note.contains("  ")
    });
    assert!(
        has_dirty_signal,
        "expected dirty_data.yaml to produce observable corruption with seed 42"
    );
}

#[test]
fn test_fixture_schema_fidelity() {
    let ds = parse_and_generate("schema_fidelity.yaml");
    assert_eq!(ds.entities["User"].row_count(), 8);
    assert_eq!(ds.entities["Plant"].row_count(), 4);
    assert_eq!(ds.entities["Material"].row_count(), 6);
    assert_eq!(ds.entities["PurchaseOrder"].row_count(), 12);

    // Build User lookup maps by PK and by alternate key custom_userid.
    let mut user_display_by_pk = std::collections::HashMap::new();
    let mut user_custom_ids = std::collections::HashSet::new();
    for row in &ds.entities["User"].rows {
        user_display_by_pk.insert(
            row["id"].to_output_string(),
            row["displayname"].to_output_string(),
        );
        let custom_id = row["custom_userid"].to_output_string();
        assert!(custom_id.starts_with("U-"));
        user_custom_ids.insert(custom_id);
    }

    let plant_ids: std::collections::HashSet<String> = ds.entities["Plant"]
        .rows
        .iter()
        .map(|r| r["id"].to_output_string())
        .collect();

    // F5: @map on Material.commodity
    for row in &ds.entities["Material"].rows {
        let short = row["shorttext"].to_output_string();
        let expected = match short.as_str() {
            "ELEC" => "Electronics",
            "FOOD" => "Groceries",
            "TOOL" => "Hardware",
            _ => "General",
        };
        assert_eq!(row["commodity"].to_output_string(), expected);
    }

    // F1-F4 on PurchaseOrder
    let mut covered_plants = std::collections::HashSet::new();
    for row in &ds.entities["PurchaseOrder"].rows {
        // F1: @render(text) emits Value::String
        assert!(matches!(&row["delivery"], Value::String(_)));
        assert!(matches!(&row["netamount"], Value::String(_)));
        assert!(matches!(&row["supervisorauthamt"], Value::String(_)));

        // F2: @lookup(supervisorid, displayname)
        let sup_id = row["supervisorid"].to_output_string();
        assert_eq!(
            row["supervisorname"].to_output_string(),
            user_display_by_pk[&sup_id]
        );

        // F3: alternate-key reference ->User.custom_userid + @coverage(all) on Plant
        let requester = row["requester"].to_output_string();
        assert!(
            user_custom_ids.contains(&requester),
            "requester {requester} must be a valid User.custom_userid"
        );
        covered_plants.insert(row["plant"].to_output_string());

        // F4: @after(creation, 3..60) and @min(netamount)
        let creation = parse_ymd_days(&row["creation"].to_output_string());
        let delivery = parse_ymd_days(&row["delivery"].to_output_string());
        let delta_days = delivery - creation;
        assert!(
            (3..=60).contains(&delta_days),
            "delivery must be 3..=60 days after creation, got {delta_days}"
        );

        let net: i64 = row["netamount"].to_output_string().parse().expect("int");
        let auth: i64 = row["supervisorauthamt"]
            .to_output_string()
            .parse()
            .expect("int");
        assert!(
            auth >= net,
            "supervisorauthamt ({auth}) must be >= netamount ({net})"
        );
    }

    assert_eq!(
        covered_plants, plant_ids,
        "@coverage(all) must cover every Plant"
    );
}

#[test]
fn test_fixture_profiles_realistic_edge_hostile() {
    use datjit::{DatjitService, GenerationProfile, WriteOptions};

    let yaml =
        fs::read_to_string(fixtures_dir().join("profiles.yaml")).expect("read profiles.yaml");

    let run_profile = |profile: GenerationProfile| {
        let svc = DatjitService::builder()
            .with_seed(42)
            .with_profile(profile)
            .build()
            .unwrap();
        let doc = svc.parse(&yaml).unwrap();
        svc.validate(&doc).unwrap();
        let ds = svc.generate(&doc).unwrap();
        (svc, doc, ds)
    };

    let (_, _, realistic) = run_profile(GenerationProfile::Realistic);
    let (_, _, edge) = run_profile(GenerationProfile::Edge);
    let (hostile_svc, hostile_doc, hostile) = run_profile(GenerationProfile::Hostile);
    let (_, _, hostile_repeat) = run_profile(GenerationProfile::Hostile);

    assert_eq!(
        hostile.entities["Account"].rows, hostile_repeat.entities["Account"].rows,
        "hostile profile must be deterministic"
    );
    assert_ne!(
        realistic.entities["Account"].rows, edge.entities["Account"].rows,
        "edge profile must diverge from realistic"
    );
    assert_ne!(
        edge.entities["Account"].rows, hostile.entities["Account"].rows,
        "hostile profile must diverge from edge"
    );

    // Check exemptions and declared-range respect across both edge and hostile.
    for (label, ds) in [("edge", &edge), ("hostile", &hostile)] {
        let accounts = &ds.entities["Account"];
        let devices = &ds.entities["Device"];
        assert_eq!(accounts.row_count(), 8);
        assert_eq!(devices.row_count(), 5);

        let mut account_ids = std::collections::HashSet::new();
        let mut api_keys = std::collections::HashSet::new();

        for (idx, row) in accounts.rows.iter().enumerate() {
            account_ids.insert(row["id"].to_output_string());
            assert!(
                row["referral_code"].to_output_string().starts_with("RF-"),
                "{label}: @pattern field must not be substituted"
            );
            assert!(
                api_keys.insert(row["api_key"].to_output_string()),
                "{label}: @unique api_key must remain unique"
            );
            assert_eq!(
                row["motto"], realistic.entities["Account"].rows[idx]["motto"],
                "{label}: @profile(realistic) motto must stay identical to realistic"
            );
            if let Value::Int(age) = row["age"] {
                assert!(
                    (18..=99).contains(&age),
                    "{label}: Account.age must respect @range(18..99), got {age}"
                );
            }
        }

        for row in &devices.rows {
            let acc_id = row["account"].to_output_string();
            assert!(
                account_ids.contains(&acc_id),
                "{label}: Device.account FK must remain valid: {acc_id}"
            );
        }
    }

    // Hostile payloads must serialize cleanly across JSON, CSV, YAML, NDJSON, and SQL.
    for fmt in ["json", "csv", "yaml", "ndjson", "sql"] {
        let mut buf = Vec::new();
        hostile_svc
            .write(
                &hostile,
                Some(&hostile_doc),
                fmt,
                &mut buf,
                &WriteOptions::default(),
            )
            .unwrap_or_else(|e| panic!("hostile write failed for {fmt}: {e}"));
        let text = String::from_utf8(buf).expect("valid utf-8");
        assert!(!text.is_empty(), "empty output for {fmt}");
        if fmt == "json" {
            let _: serde_json::Value =
                serde_json::from_str(&text).expect("hostile JSON output must parse cleanly");
        }
    }
}
