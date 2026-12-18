use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use datjit_core::ports::{DataGenerator, DdlParser, OutputWriter};
use datjit_core::value::Value;
use datjit_corpus::CorpusRegistry;
use datjit_generator::GenerationEngine;
use datjit_output::JsonWriter;
use datjit_parser::YamlParser;

fn test_engine(seed: u64) -> GenerationEngine {
    GenerationEngine::new(Arc::new(CorpusRegistry::new("en-US"))).with_seed(seed)
}

/// Helper: parse a fixture, generate data, and return the dataset.
/// Panics with a clear message on failure.
fn parse_and_generate(fixture: &str) -> datjit_core::ports::generator::GeneratedDataSet {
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
