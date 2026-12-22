//! End-to-end integration tests for schema-fidelity primitives, stateful time-series
//! sequences, generation profiles, dirty-data injection, and indexes fixtures.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{Duration, NaiveDate};
use rust_decimal::Decimal;

use datjit_core::model::decorator::{
    BinaryOp, BoundTarget, ComputeBranch, Decorator, Expression, FieldPath, LiteralValue,
    RangeValue,
};
use datjit_core::model::{DdlDocument, Entity, Field, VolumeSpec};
use datjit_core::ports::generator::{DataGenerator, GeneratedDataSet};
use datjit_core::ports::parser::DdlParser;
use datjit_core::ports::{CollectingWarningSink, GenerateOptions, GenerationProfile};
use datjit_core::types::{PrimitiveType, ReferenceType, TypeExpr};
use datjit_core::value::Value;
use datjit_corpus::CorpusRegistry;
use datjit_generator::passes::profile::{edge_strings, hostile_strings};
use datjit_generator::GenerationEngine;
use datjit_parser::YamlParser;

fn assert_datasets_eq(a: &GeneratedDataSet, b: &GeneratedDataSet, msg: &str) {
    let keys_a: Vec<&String> = a.entities.keys().collect();
    let keys_b: Vec<&String> = b.entities.keys().collect();
    assert_eq!(keys_a, keys_b, "{msg}: entity keys differ");
    for (k, ea) in &a.entities {
        let eb = &b.entities[k];
        assert_eq!(ea.name, eb.name, "{msg}: entity name differs");
        assert_eq!(ea.columns, eb.columns, "{msg}: columns differ for {k}");
        assert_eq!(ea.rows, eb.rows, "{msg}: rows differ for {k}");
    }
}

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

fn load_fixture(name: &str) -> DdlDocument {
    let path = fixture_path(name);
    let content = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", path.display()));
    YamlParser
        .parse(&content)
        .unwrap_or_else(|e| panic!("failed to parse fixture {name}: {e}"))
}

fn corpus_engine() -> GenerationEngine {
    GenerationEngine::new(Arc::new(CorpusRegistry::new("en-US")))
}

fn unwrap_ref(v: &Value) -> &Value {
    match v {
        Value::Ref(_, inner) => unwrap_ref(inner),
        other => other,
    }
}

#[test]
fn test_fixture_schema_fidelity_end_to_end_and_deterministic() {
    let doc = load_fixture("schema_fidelity.yaml");
    let engine = corpus_engine();

    let ds1 = engine.generate(&doc).expect("schema_fidelity generation");
    let ds2 = engine.generate(&doc).expect("schema_fidelity second run");
    assert_datasets_eq(&ds1, &ds2, "schema_fidelity must be 100% deterministic");

    let users = &ds1.entities["User"];
    let plants = &ds1.entities["Plant"];
    let materials = &ds1.entities["Material"];
    let pos = &ds1.entities["PurchaseOrder"];

    assert_eq!(users.rows.len(), 8);
    assert_eq!(plants.rows.len(), 4);
    assert_eq!(materials.rows.len(), 6);
    assert_eq!(pos.rows.len(), 12);

    // Index users by id and custom_userid
    let mut user_display_by_id: HashMap<String, String> = HashMap::new();
    let mut user_codes: HashSet<String> = HashSet::new();
    for u in &users.rows {
        let id = u["id"].to_output_string();
        let display = u["displayname"].to_output_string();
        let code = u["custom_userid"].to_output_string();
        user_display_by_id.insert(id, display);
        user_codes.insert(code);
    }

    // F5: @map on Material.commodity
    for m in &materials.rows {
        let short = m["shorttext"].as_str().expect("shorttext string");
        let expected = match short {
            "ELEC" => "Electronics",
            "FOOD" => "Groceries",
            "TOOL" => "Hardware",
            _ => "General",
        };
        assert_eq!(m["commodity"], Value::String(expected.into()));
    }

    // F3: @coverage(all) on PurchaseOrder.plant -> all 4 Plant IDs must be covered
    let all_plant_ids: HashSet<String> = plants
        .rows
        .iter()
        .map(|p| p["id"].to_output_string())
        .collect();
    let mut referenced_plant_ids: HashSet<String> = HashSet::new();

    for po in &pos.rows {
        // F2: @lookup(supervisorid, displayname)
        let sup_id = unwrap_ref(&po["supervisorid"]).to_output_string();
        let expected_name = user_display_by_id
            .get(&sup_id)
            .expect("supervisorid must reference a generated User");
        assert_eq!(po["supervisorname"], Value::String(expected_name.clone()));

        // F3: ->User.custom_userid alt-key reference
        let req_code = unwrap_ref(&po["requester"]).to_output_string();
        assert!(
            user_codes.contains(&req_code),
            "requester {req_code} must be a valid User.custom_userid"
        );

        // Track covered plants
        referenced_plant_ids.insert(unwrap_ref(&po["plant"]).to_output_string());

        // F4 + F1: delivery = @after(creation, 3..60) @render(text)
        let creation_str = match &po["creation"] {
            Value::Date(s) => s.as_str(),
            other => panic!("expected Date for creation, got {other:?}"),
        };
        let delivery_str = match &po["delivery"] {
            Value::String(s) => s.as_str(),
            other => panic!("expected String for @render(text) delivery, got {other:?}"),
        };
        let creation_date =
            NaiveDate::parse_from_str(creation_str, "%Y-%m-%d").expect("valid creation date");
        let delivery_date =
            NaiveDate::parse_from_str(delivery_str, "%Y-%m-%d").expect("valid delivery date");
        let min_delivery = creation_date + Duration::days(3);
        let max_delivery = creation_date + Duration::days(60);
        assert!(
            delivery_date >= min_delivery && delivery_date <= max_delivery,
            "delivery {delivery_date} must be within 3..60 days after {creation_date}"
        );

        // F1 + F4: netamount & supervisorauthamt @min(netamount) @render(text)
        let net_str = match &po["netamount"] {
            Value::String(s) => s,
            other => panic!("expected String for @render(text) netamount, got {other:?}"),
        };
        let auth_str = match &po["supervisorauthamt"] {
            Value::String(s) => s,
            other => panic!("expected String for @render(text) supervisorauthamt, got {other:?}"),
        };
        let net: i64 = net_str.parse().expect("netamount parses as i64");
        let auth: i64 = auth_str.parse().expect("supervisorauthamt parses as i64");
        assert!((50..=250_000).contains(&net));
        assert!(
            auth >= net,
            "supervisorauthamt ({auth}) must be >= netamount ({net})"
        );
    }

    assert_eq!(
        referenced_plant_ids, all_plant_ids,
        "@coverage(all) must reference every Plant row at least once"
    );
}

#[test]
fn test_fixture_time_series_and_zero_rng_control_isolation() {
    let doc = load_fixture("time_series.yaml");
    let engine = corpus_engine();

    let ds1 = engine.generate(&doc).expect("time_series generation");
    let ds2 = engine.generate(&doc).expect("time_series second run");
    assert_datasets_eq(&ds1, &ds2, "time_series must be deterministic");

    let metrics = &ds1.entities["Metric"];
    assert_eq!(metrics.rows.len(), 24);

    let start_day = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let mut prev_ts = String::new();
    let mut prev_status: Option<String> = None;

    for (i, row) in metrics.rows.iter().enumerate() {
        // @series datetime with jitter=10s < interval/2=30s -> monotonic RFC3339 UTC
        match &row["ts"] {
            Value::DateTime(ts) => {
                assert!(ts.ends_with('Z'), "expected RFC3339 UTC, got {ts}");
                if !prev_ts.is_empty() {
                    assert!(
                        ts >= &prev_ts,
                        "ts must be monotonically non-decreasing: {prev_ts} -> {ts}"
                    );
                }
                prev_ts = ts.clone();
            }
            other => panic!("expected DateTime for Metric.ts, got {other:?}"),
        }

        // @series date without jitter -> exact daily sequence
        let expected_day = (start_day + Duration::days(i as i64))
            .format("%Y-%m-%d")
            .to_string();
        assert_eq!(row["day"], Value::Date(expected_day));

        // @walk float
        match row["value"] {
            Value::Float(v) => {
                if i == 0 {
                    assert_eq!(v, 100.0);
                }
                assert!((0.0..=200.0).contains(&v), "walk float out of bounds: {v}");
            }
            ref other => panic!("expected Float for Metric.value, got {other:?}"),
        }

        // @walk int
        match row["count"] {
            Value::Int(c) => {
                if i == 0 {
                    assert_eq!(c, 10);
                }
                assert!((0..=500).contains(&c), "walk int out of bounds: {c}");
            }
            ref other => panic!("expected Int for Metric.count, got {other:?}"),
        }

        // @chain status: pending -> shipped/cancelled; shipped -> delivered; delivered/cancelled absorbing
        let status = match &row["status"] {
            Value::String(s) => s.clone(),
            other => panic!("expected String for Metric.status, got {other:?}"),
        };
        if i == 0 {
            assert_eq!(status, "pending");
        }
        if let Some(ref prev) = prev_status {
            match prev.as_str() {
                "pending" => assert!(status == "shipped" || status == "cancelled"),
                "shipped" => assert_eq!(status, "delivered"),
                "delivered" => assert_eq!(status, "delivered", "delivered is absorbing"),
                "cancelled" => assert_eq!(status, "cancelled", "cancelled is absorbing"),
                other => panic!("unexpected state: {other}"),
            }
        }
        prev_status = Some(status);
    }

    // Zero-RNG isolation: Control entity without stateful fields must be identical
    // when generated in isolation (same seed) vs alongside Metric!
    let mut control_only = DdlDocument::new("test_time_series");
    control_only.seed = doc.seed;
    control_only
        .entities
        .insert("Control".into(), doc.entities["Control"].clone());
    control_only
        .volume
        .insert("Control".into(), doc.volume["Control"].clone());
    let ds_control = engine
        .generate(&control_only)
        .expect("control-only generation");
    assert_eq!(
        ds1.entities["Control"].rows, ds_control.entities["Control"].rows,
        "Control entity must be unaffected by stateful pass on Metric"
    );
}

#[test]
fn test_invalid_stateful_schema_rejected_early() {
    let mut doc = DdlDocument::new("bad_stateful");
    let mut e = Entity::new("Bad");
    e.fields.insert(
        "n".into(),
        Field::new("n", TypeExpr::Primitive(PrimitiveType::Int(None))).with_decorators(vec![
            Decorator::Series {
                start: "2026-01-01".into(),
                interval: "1d".into(),
                jitter: None,
            },
        ]),
    );
    doc.entities.insert("Bad".into(), e);
    doc.volume.insert("Bad".into(), VolumeSpec::Exact(3));

    let err = GenerationEngine::without_corpus()
        .generate(&doc)
        .expect_err("invalid @series on int must be rejected");
    assert!(err.to_string().contains("@series"));
}

#[test]
fn test_fixture_profiles_realistic_edge_and_hostile() {
    let doc = load_fixture("profiles.yaml");
    let engine = corpus_engine();

    // Realistic matches default options identically
    let ds_default = engine.generate(&doc).expect("default profile");
    let ds_realistic = engine
        .generate_with_options(
            &doc,
            &GenerateOptions {
                profile: Some(GenerationProfile::Realistic),
                ..Default::default()
            },
        )
        .expect("realistic profile");
    assert_datasets_eq(&ds_default, &ds_realistic, "realistic matches default");

    // Edge & Hostile with larger volume so boundary entries are guaranteed to trigger
    let mut vols = indexmap::IndexMap::new();
    vols.insert("Account".into(), 60);
    vols.insert("Device".into(), 20);

    let edge_opts = GenerateOptions {
        profile: Some(GenerationProfile::Edge),
        volumes: vols.clone(),
        ..Default::default()
    };
    let ds_edge = engine
        .generate_with_options(&doc, &edge_opts)
        .expect("edge profile");
    let ds_edge_2 = engine
        .generate_with_options(&doc, &edge_opts)
        .expect("edge profile repeat");
    assert_datasets_eq(&ds_edge, &ds_edge_2, "edge must be deterministic");

    let hostile_opts = GenerateOptions {
        profile: Some(GenerationProfile::Hostile),
        volumes: vols,
        ..Default::default()
    };
    let ds_hostile = engine
        .generate_with_options(&doc, &hostile_opts)
        .expect("hostile profile");
    let ds_hostile_2 = engine
        .generate_with_options(&doc, &hostile_opts)
        .expect("hostile profile repeat");
    assert_datasets_eq(&ds_hostile, &ds_hostile_2, "hostile must be deterministic");

    let edge_set: HashSet<String> = edge_strings().into_iter().collect();
    let hostile_only: HashSet<String> = hostile_strings().into_iter().skip(9).collect();

    let mut saw_edge_note = false;
    let mut saw_hostile_only_note = false;
    let mut saw_nil_uuid = false;

    for row in &ds_edge.entities["Account"].rows {
        if let Value::String(s) = &row["note"] {
            if edge_set.contains(s) {
                saw_edge_note = true;
            }
        }
        // @range(18..99) honored on age
        if let Value::Int(age) = row["age"] {
            assert!((18..=99).contains(&age), "edge age out of range: {age}");
        }
        // @range(0..10000) honored on balance
        if let Value::Decimal(bal) = row["balance"] {
            assert!(
                bal >= Decimal::ZERO && bal <= Decimal::from(10_000),
                "edge balance out of range: {bal}"
            );
        }
        // @range(2020-01-01..2025-12-31) honored on joined
        if let Value::Date(d) = &row["joined"] {
            assert!(
                d.as_str() >= "2020-01-01" && d.as_str() <= "2025-12-31",
                "edge joined out of range: {d}"
            );
        }
        // Always-realistic fields must not receive hostile/edge substitutions
        if let Value::String(code) = &row["referral_code"] {
            assert!(
                code.starts_with("RF-"),
                "pattern field must stay realistic: {code}"
            );
        }
        if let Value::String(motto) = &row["motto"] {
            assert!(
                !edge_set.contains(motto),
                "@profile(realistic) field must stay realistic: {motto:?}"
            );
        }
    }

    for row in &ds_hostile.entities["Account"].rows {
        for v in row.values() {
            if let Value::String(s) = v {
                assert!(!s.contains('\0'), "hostile output must never contain NUL");
            }
        }
        if let Value::String(s) = &row["note"] {
            if hostile_only.contains(s) {
                saw_hostile_only_note = true;
            }
        }
    }

    for row in &ds_edge.entities["Device"].rows {
        if row["hardware_uuid"] == Value::Uuid("00000000-0000-0000-0000-000000000000".into()) {
            saw_nil_uuid = true;
        }
        // Reference stays valid
        assert!(matches!(row["account"], Value::Ref(_, _)));
    }

    assert!(
        saw_edge_note,
        "expected edge boundary strings in Account.note"
    );
    assert!(
        saw_hostile_only_note,
        "expected hostile-only payloads in Account.note under hostile profile"
    );
    assert!(saw_nil_uuid, "expected nil UUID in Device.hardware_uuid");

    // Verify @len does NOT constrain substituted boundary strings under hostile
    let mut len_doc = DdlDocument::new("len_hostile");
    len_doc.seed = Some(42);
    let mut ent = Entity::new("Box");
    ent.fields.insert(
        "label".into(),
        Field::new("label", TypeExpr::Primitive(PrimitiveType::String(None)))
            .with_decorators(vec![Decorator::Len(5, 8)]),
    );
    len_doc.entities.insert("Box".into(), ent);
    len_doc.volume.insert("Box".into(), VolumeSpec::Exact(30));

    let ds_len = GenerationEngine::without_corpus()
        .generate_with_options(
            &len_doc,
            &GenerateOptions {
                profile: Some(GenerationProfile::Hostile),
                ..Default::default()
            },
        )
        .unwrap();
    let saw_unconstrained = ds_len.entities["Box"].rows.iter().any(|r| {
        if let Value::String(s) = &r["label"] {
            s.is_empty() || s.len() > 8
        } else {
            false
        }
    });
    assert!(
        saw_unconstrained,
        "substituted boundary strings must not be constrained by @len"
    );
}

#[test]
fn test_fixture_dirty_data_and_global_dirty_rate_and_zero_rng_when_disabled() {
    let doc = load_fixture("dirty_data.yaml");
    let engine = corpus_engine();

    let ds1 = engine.generate(&doc).expect("dirty_data generation");
    let ds2 = engine.generate(&doc).expect("dirty_data second run");
    assert_datasets_eq(&ds1, &ds2, "dirty pass must be deterministic");

    let customers = &ds1.entities["Customer"];
    let orders = &ds1.entities["Order"];
    assert_eq!(customers.rows.len(), 12);
    assert_eq!(orders.rows.len(), 15);

    let mut customer_ids = HashSet::new();
    let mut emails = HashSet::new();
    let mut saw_mixed_date = false;
    let mut saw_clean_date = false;

    for row in &customers.rows {
        // @primary id is safety-exempt -> stays valid UUID
        match &row["id"] {
            Value::Uuid(u) => {
                assert!(uuid::Uuid::parse_str(u).is_ok());
                assert!(customer_ids.insert(u.clone()));
            }
            other => panic!("expected Uuid for Customer.id, got {other:?}"),
        }

        // @unique email must remain unique even after dirty corruption
        assert!(
            emails.insert(row["email"].clone()),
            "Customer.email must remain unique post-corruption: {:?}",
            row["email"]
        );

        match &row["signup_date"] {
            Value::String(_) => saw_mixed_date = true,
            Value::DateTime(_) => saw_clean_date = true,
            other => panic!("unexpected signup_date variant: {other:?}"),
        }
    }
    assert!(
        saw_mixed_date,
        "expected format_mix to degrade some signup_date to String"
    );
    assert!(
        saw_clean_date,
        "expected some signup_date to remain DateTime"
    );

    let mut saw_corrupted_note = false;
    for row in &orders.rows {
        // Reference field stays valid
        let fk = unwrap_ref(&row["customer"]).to_output_string();
        assert!(
            customer_ids.contains(&fk),
            "Order.customer FK must stay valid"
        );
        // Pattern field stays clean
        if let Value::String(sku) = &row["sku"] {
            assert!(sku.starts_with("SKU-"), "Order.sku must stay clean: {sku}");
        }
        match &row["note"] {
            Value::Null => saw_corrupted_note = true,
            Value::String(s) if s.starts_with(' ') || s.ends_with(' ') || s.contains("  ") => {
                saw_corrupted_note = true;
            }
            _ => {}
        }
    }
    assert!(
        saw_corrupted_note,
        "expected dirty corruptions on Order.note"
    );

    // Global opts.dirty_rate on a clean schema (indexes.yaml)
    let clean_doc = load_fixture("indexes.yaml");
    let ds_clean_none = engine
        .generate_with_options(&clean_doc, &GenerateOptions::default())
        .expect("indexes clean");
    let ds_clean_zero = engine
        .generate_with_options(
            &clean_doc,
            &GenerateOptions {
                dirty_rate: Some(0.0),
                ..Default::default()
            },
        )
        .expect("indexes dirty_rate=0");
    assert_datasets_eq(
        &ds_clean_none,
        &ds_clean_zero,
        "dirty_rate=0 must produce byte-identical output to dirty_rate=None",
    );

    let ds_global_dirty = engine
        .generate_with_options(
            &clean_doc,
            &GenerateOptions {
                dirty_rate: Some(1.0),
                ..Default::default()
            },
        )
        .expect("indexes global dirty_rate=1.0");
    // Org.id (@primary) stays untouched, while Org.name gets corrupted
    assert_eq!(
        ds_clean_none.entities["Org"].rows[0]["id"],
        ds_global_dirty.entities["Org"].rows[0]["id"]
    );
    assert_ne!(
        ds_clean_none.entities["Org"].rows,
        ds_global_dirty.entities["Org"].rows
    );
}

#[test]
fn test_coverage_reassignment_updates_lookup_and_render_text() {
    let mut doc = DdlDocument::new("cov_lookup_render");
    doc.seed = Some(77);

    let mut plant = Entity::new("Plant");
    plant.fields.insert(
        "id".into(),
        Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
            .with_decorators(vec![Decorator::Primary, Decorator::Auto]),
    );
    plant.fields.insert(
        "code".into(),
        Field::new("code", TypeExpr::Primitive(PrimitiveType::Int(None)))
            .with_decorators(vec![Decorator::Auto]),
    );
    doc.entities.insert("Plant".into(), plant);

    let mut po = Entity::new("PO");
    po.fields.insert(
        "id".into(),
        Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
            .with_decorators(vec![Decorator::Primary, Decorator::Auto]),
    );
    po.fields.insert(
        "plant".into(),
        Field::new(
            "plant",
            TypeExpr::Reference(ReferenceType::BelongsTo {
                target: "Plant".into(),
                target_field: None,
                optional: false,
            }),
        )
        .with_decorators(vec![Decorator::Coverage { mode: "all".into() }]),
    );
    po.fields.insert(
        "plant_code_text".into(),
        Field::new(
            "plant_code_text",
            TypeExpr::Primitive(PrimitiveType::Int(None)),
        )
        .with_decorators(vec![
            Decorator::Lookup {
                ref_field: "plant".into(),
                take_field: "code".into(),
            },
            Decorator::Render {
                mode: "text".into(),
            },
        ]),
    );
    doc.entities.insert("PO".into(), po);

    doc.volume.insert("Plant".into(), VolumeSpec::Exact(5));
    doc.volume.insert("PO".into(), VolumeSpec::Exact(5));

    let sink = Arc::new(CollectingWarningSink::new());
    let engine = GenerationEngine::without_corpus().with_warning_sink(sink.clone());
    let ds = engine.generate(&doc).unwrap();

    assert!(sink.warnings().is_empty());
    let mut seen_plants = HashSet::new();
    for row in &ds.entities["PO"].rows {
        let plant_id = unwrap_ref(&row["plant"]).as_i64().unwrap();
        seen_plants.insert(plant_id);
        // Because Plant.id and Plant.code are both 1..=5 auto counters, plant_code_text MUST
        // equal plant_id rendered as Value::String after coverage reassignment!
        assert_eq!(row["plant_code_text"], Value::String(plant_id.to_string()));
    }
    assert_eq!(seen_plants, HashSet::from([1, 2, 3, 4, 5]));
}

#[test]
fn test_two_pass_bounds_and_maps_after_derived_and_compute() {
    let mut doc = DdlDocument::new("two_pass");
    doc.seed = Some(13);

    let mut ent = Entity::new("Line");
    ent.fields.insert(
        "qty".into(),
        Field::new("qty", TypeExpr::Primitive(PrimitiveType::Int(None)))
            .with_decorators(vec![Decorator::Values(vec!["10".into()])]),
    );
    ent.fields.insert(
        "subtotal".into(),
        Field::new("subtotal", TypeExpr::Primitive(PrimitiveType::Int(None))).with_decorators(
            vec![Decorator::Derived(Expression::BinaryOp {
                left: Box::new(Expression::FieldRef(FieldPath::parse("qty"))),
                op: BinaryOp::Mul,
                right: Box::new(Expression::Literal(LiteralValue::Int(20))),
            })],
        ),
    );
    // Clamped AFTER @derived populates subtotal (200) -> clamped to max 150
    ent.fields.insert(
        "capped".into(),
        Field::new("capped", TypeExpr::Primitive(PrimitiveType::Int(None))).with_decorators(vec![
            Decorator::Derived(Expression::FieldRef(FieldPath::parse("subtotal"))),
            Decorator::Max {
                value: BoundTarget::Literal(RangeValue::Int(150)),
                exclusive: false,
            },
        ]),
    );
    // Regular field bounded by a @derived sibling (min = subtotal = 200)
    ent.fields.insert(
        "floor_at_subtotal".into(),
        Field::new(
            "floor_at_subtotal",
            TypeExpr::Primitive(PrimitiveType::Int(None)),
        )
        .with_decorators(vec![
            Decorator::Values(vec!["5".into()]),
            Decorator::Min {
                value: BoundTarget::Field("subtotal".into()),
                exclusive: false,
            },
        ]),
    );
    // Computed tier mapped in pass 2
    ent.fields.insert(
        "tier".into(),
        Field::new("tier", TypeExpr::Primitive(PrimitiveType::String(None))).with_decorators(vec![
            Decorator::Compute(vec![ComputeBranch {
                when: None,
                value: Expression::Literal(LiteralValue::String("GOLD".into())),
            }]),
        ]),
    );
    let mut map_entries = indexmap::IndexMap::new();
    map_entries.insert("GOLD".into(), "Priority".into());
    ent.fields.insert(
        "tier_label".into(),
        Field::new(
            "tier_label",
            TypeExpr::Primitive(PrimitiveType::String(None)),
        )
        .with_decorators(vec![Decorator::Map {
            source_field: "tier".into(),
            entries: map_entries,
            default: Some("Standard".into()),
        }]),
    );

    doc.entities.insert("Line".into(), ent);
    doc.volume.insert("Line".into(), VolumeSpec::Exact(3));

    let ds = GenerationEngine::without_corpus().generate(&doc).unwrap();
    for row in &ds.entities["Line"].rows {
        assert_eq!(row["subtotal"], Value::Int(200));
        assert_eq!(row["capped"], Value::Int(150));
        assert_eq!(row["floor_at_subtotal"], Value::Int(200));
        assert_eq!(row["tier"], Value::String("GOLD".into()));
        assert_eq!(row["tier_label"], Value::String("Priority".into()));
    }
}

#[test]
fn test_self_ref_lookup_chain_resolves_without_stale_cache() {
    let mut doc = DdlDocument::new("self_chain");
    doc.seed = Some(5);

    let mut node = Entity::new("Node");
    node.fields.insert(
        "id".into(),
        Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
            .with_decorators(vec![Decorator::Primary, Decorator::Auto]),
    );
    node.fields.insert(
        "label".into(),
        Field::new("label", TypeExpr::Primitive(PrimitiveType::String(None))).with_decorators(
            vec![Decorator::Pattern(
                datjit_core::model::decorator::PatternKind::Template("N-{seq}".into()),
            )],
        ),
    );
    node.fields.insert(
        "parent".into(),
        Field::new(
            "parent",
            TypeExpr::Reference(ReferenceType::SelfRef {
                target_field: None,
                optional: false,
            }),
        ),
    );
    node.fields.insert(
        "parent_label".into(),
        Field::new(
            "parent_label",
            TypeExpr::Primitive(PrimitiveType::String(None)),
        )
        .with_decorators(vec![Decorator::Lookup {
            ref_field: "parent".into(),
            take_field: "label".into(),
        }]),
    );

    doc.entities.insert("Node".into(), node);
    doc.volume.insert("Node".into(), VolumeSpec::Exact(10));

    let ds = GenerationEngine::without_corpus().generate(&doc).unwrap();
    let rows = &ds.entities["Node"].rows;
    assert_eq!(rows[0]["parent"], Value::Null);
    assert_eq!(rows[0]["parent_label"], Value::Null);

    let mut label_by_id = HashMap::new();
    for r in rows {
        label_by_id.insert(r["id"].as_i64().unwrap(), r["label"].clone());
    }
    for r in &rows[1..] {
        let pid = unwrap_ref(&r["parent"]).as_i64().unwrap();
        assert_eq!(
            r["parent_label"], label_by_id[&pid],
            "self-ref lookup must always resolve to exact parent label"
        );
    }
}

#[test]
fn test_coverage_resync_does_not_leak_internal_or_clobber_unrelated_lookups() {
    let mut doc = DdlDocument::new("cov_internal_guard");
    doc.seed = Some(99);

    let mut plant = Entity::new("Plant");
    plant.fields.insert(
        "id".into(),
        Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
            .with_decorators(vec![Decorator::Primary, Decorator::Auto]),
    );
    plant.fields.insert(
        "name".into(),
        Field::new("name", TypeExpr::Primitive(PrimitiveType::String(None))).with_decorators(vec![
            Decorator::Pattern(datjit_core::model::decorator::PatternKind::Template(
                "P-{seq}".into(),
            )),
        ]),
    );
    doc.entities.insert("Plant".into(), plant);

    let mut vendor = Entity::new("Vendor");
    vendor.fields.insert(
        "id".into(),
        Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
            .with_decorators(vec![Decorator::Primary, Decorator::Auto]),
    );
    vendor.fields.insert(
        "code".into(),
        Field::new("code", TypeExpr::Primitive(PrimitiveType::String(None))).with_decorators(vec![
            Decorator::Pattern(datjit_core::model::decorator::PatternKind::Template(
                "V-{seq}".into(),
            )),
        ]),
    );
    doc.entities.insert("Vendor".into(), vendor);

    let mut order = Entity::new("Order");
    order.fields.insert(
        "id".into(),
        Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
            .with_decorators(vec![Decorator::Primary, Decorator::Auto]),
    );
    // Reassigned by @coverage(all) AND carrying @render(text)
    order.fields.insert(
        "plant".into(),
        Field::new(
            "plant",
            TypeExpr::Reference(ReferenceType::BelongsTo {
                target: "Plant".into(),
                target_field: None,
                optional: false,
            }),
        )
        .with_decorators(vec![
            Decorator::Coverage { mode: "all".into() },
            Decorator::Render {
                mode: "text".into(),
            },
        ]),
    );
    // Visible lookup depending on reassigned `plant` -> MUST be updated
    order.fields.insert(
        "plant_name".into(),
        Field::new(
            "plant_name",
            TypeExpr::Primitive(PrimitiveType::String(None)),
        )
        .with_decorators(vec![Decorator::Lookup {
            ref_field: "plant".into(),
            take_field: "name".into(),
        }]),
    );
    // @internal lookup depending on `plant` -> MUST NOT leak back into row!
    order.fields.insert(
        "internal_plant_lookup".into(),
        Field::new(
            "internal_plant_lookup",
            TypeExpr::Primitive(PrimitiveType::String(None)),
        )
        .with_decorators(vec![
            Decorator::Internal,
            Decorator::Lookup {
                ref_field: "plant".into(),
                take_field: "name".into(),
            },
        ]),
    );
    // @internal ref + visible lookup over that @internal ref -> MUST NOT be clobbered to Null!
    order.fields.insert(
        "secret_vendor".into(),
        Field::new(
            "secret_vendor",
            TypeExpr::Reference(ReferenceType::BelongsTo {
                target: "Vendor".into(),
                target_field: None,
                optional: false,
            }),
        )
        .with_decorators(vec![Decorator::Internal]),
    );
    order.fields.insert(
        "vendor_code".into(),
        Field::new(
            "vendor_code",
            TypeExpr::Primitive(PrimitiveType::String(None)),
        )
        .with_decorators(vec![Decorator::Lookup {
            ref_field: "secret_vendor".into(),
            take_field: "code".into(),
        }]),
    );
    // Unrelated @render(text) ref + visible lookup -> MUST NOT be clobbered!
    order.fields.insert(
        "rendered_vendor".into(),
        Field::new(
            "rendered_vendor",
            TypeExpr::Reference(ReferenceType::BelongsTo {
                target: "Vendor".into(),
                target_field: None,
                optional: false,
            }),
        )
        .with_decorators(vec![Decorator::Render {
            mode: "text".into(),
        }]),
    );
    order.fields.insert(
        "rendered_vendor_code".into(),
        Field::new(
            "rendered_vendor_code",
            TypeExpr::Primitive(PrimitiveType::String(None)),
        )
        .with_decorators(vec![Decorator::Lookup {
            ref_field: "rendered_vendor".into(),
            take_field: "code".into(),
        }]),
    );
    doc.entities.insert("Order".into(), order);

    doc.volume.insert("Plant".into(), VolumeSpec::Exact(4));
    doc.volume.insert("Vendor".into(), VolumeSpec::Exact(3));
    doc.volume.insert("Order".into(), VolumeSpec::Exact(6));

    let ds = GenerationEngine::without_corpus().generate(&doc).unwrap();
    let plant_names: HashMap<String, Value> = ds.entities["Plant"]
        .rows
        .iter()
        .map(|r| (r["id"].to_output_string(), r["name"].clone()))
        .collect();
    let vendor_codes: HashSet<Value> = ds.entities["Vendor"]
        .rows
        .iter()
        .map(|r| r["code"].clone())
        .collect();

    let mut covered_plants = HashSet::new();
    for row in &ds.entities["Order"].rows {
        assert!(
            !row.contains_key("internal_plant_lookup"),
            "@internal @lookup must NEVER leak back after @coverage resync"
        );
        assert!(
            !row.contains_key("secret_vendor"),
            "@internal ref must NEVER leak back after @coverage resync"
        );
        // Reassigned `plant` must be rendered back as Value::String and match `plant_name`
        let plant_str = match &row["plant"] {
            Value::String(s) => s.clone(),
            other => panic!("expected @render(text) String for plant, got {other:?}"),
        };
        covered_plants.insert(plant_str.clone());
        assert_eq!(row["plant_name"], plant_names[&plant_str]);
        // Unrelated lookups over @internal ref and @render(text) ref must NOT be clobbered!
        assert!(
            vendor_codes.contains(&row["vendor_code"]),
            "lookup over @internal ref was clobbered: {:?}",
            row["vendor_code"]
        );
        assert!(
            vendor_codes.contains(&row["rendered_vendor_code"]),
            "lookup over @render(text) ref was clobbered: {:?}",
            row["rendered_vendor_code"]
        );
    }
    assert_eq!(covered_plants.len(), 4, "all 4 plants must be covered");
}

#[test]
fn test_high_scale_decimal_38_30_under_edge_and_hostile_profiles() {
    let mut doc = DdlDocument::new("high_scale_dec");
    doc.seed = Some(17);

    let mut ent = Entity::new("Ledger");
    ent.fields.insert(
        "id".into(),
        Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
            .with_decorators(vec![Decorator::Primary, Decorator::Auto]),
    );
    ent.fields.insert(
        "raw_amount".into(),
        Field::new(
            "raw_amount",
            TypeExpr::Primitive(PrimitiveType::Decimal(38, 30)),
        ),
    );
    ent.fields.insert(
        "ranged_amount".into(),
        Field::new(
            "ranged_amount",
            TypeExpr::Primitive(PrimitiveType::Decimal(38, 30)),
        )
        .with_decorators(vec![Decorator::Range {
            lo: RangeValue::Int(0),
            hi: RangeValue::Int(100),
            lo_exclusive: false,
            hi_exclusive: false,
        }]),
    );
    doc.entities.insert("Ledger".into(), ent);
    doc.volume.insert("Ledger".into(), VolumeSpec::Exact(15));

    for profile in [GenerationProfile::Edge, GenerationProfile::Hostile] {
        let ds = GenerationEngine::without_corpus()
            .generate_with_options(
                &doc,
                &GenerateOptions {
                    profile: Some(profile),
                    ..Default::default()
                },
            )
            .expect("decimal(38, 30) must not panic under Edge/Hostile");
        assert_eq!(ds.entities["Ledger"].rows.len(), 15);
        for row in &ds.entities["Ledger"].rows {
            assert!(matches!(row["raw_amount"], Value::Decimal(_)));
            match row["ranged_amount"] {
                Value::Decimal(d) => {
                    assert!(d >= Decimal::ZERO && d <= Decimal::from(100));
                }
                ref other => panic!("expected Decimal, got {other:?}"),
            }
        }
    }
}

#[test]
fn test_internal_stateful_field_excluded_from_output() {
    let mut doc = DdlDocument::new("internal_stateful");
    doc.seed = Some(3);

    let mut ent = Entity::new("Sample");
    ent.fields.insert(
        "id".into(),
        Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
            .with_decorators(vec![Decorator::Primary, Decorator::Auto]),
    );
    ent.fields.insert(
        "hidden_ts".into(),
        Field::new("hidden_ts", TypeExpr::Primitive(PrimitiveType::Date)).with_decorators(vec![
            Decorator::Internal,
            Decorator::Series {
                start: "2026-01-01".into(),
                interval: "1d".into(),
                jitter: None,
            },
        ]),
    );
    doc.entities.insert("Sample".into(), ent);
    doc.volume.insert("Sample".into(), VolumeSpec::Exact(4));

    let ds = GenerationEngine::without_corpus().generate(&doc).unwrap();
    assert!(!ds.entities["Sample"]
        .columns
        .contains(&"hidden_ts".to_string()));
    for row in &ds.entities["Sample"].rows {
        assert!(
            !row.contains_key("hidden_ts"),
            "@internal stateful field must remain excluded from output rows"
        );
    }
}

#[test]
fn test_downstream_lookup_keeps_the_clean_parent_value() {
    let mut doc = DdlDocument::new("dirty_sync");
    doc.seed = Some(21);

    let mut parent = Entity::new("Parent");
    parent.fields.insert(
        "id".into(),
        Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
            .with_decorators(vec![Decorator::Primary, Decorator::Auto]),
    );
    parent.fields.insert(
        "tag".into(),
        Field::new("tag", TypeExpr::Primitive(PrimitiveType::String(None))).with_decorators(vec![
            Decorator::Values(vec!["clean_value".into()]),
            Decorator::Dirty {
                rate: Some(1.0),
                kinds: vec!["whitespace".into()],
            },
        ]),
    );
    doc.entities.insert("Parent".into(), parent);

    let mut child = Entity::new("Child");
    child.fields.insert(
        "id".into(),
        Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
            .with_decorators(vec![Decorator::Primary, Decorator::Auto]),
    );
    child.fields.insert(
        "parent".into(),
        Field::new(
            "parent",
            TypeExpr::Reference(ReferenceType::BelongsTo {
                target: "Parent".into(),
                target_field: None,
                optional: false,
            }),
        ),
    );
    child.fields.insert(
        "parent_tag".into(),
        Field::new(
            "parent_tag",
            TypeExpr::Primitive(PrimitiveType::String(None)),
        )
        .with_decorators(vec![Decorator::Lookup {
            ref_field: "parent".into(),
            take_field: "tag".into(),
        }]),
    );
    doc.entities.insert("Child".into(), child);

    doc.volume.insert("Parent".into(), VolumeSpec::Exact(4));
    doc.volume.insert("Child".into(), VolumeSpec::Exact(8));

    let ds = GenerationEngine::without_corpus().generate(&doc).unwrap();
    for row in &ds.entities["Parent"].rows {
        assert_ne!(row["tag"], Value::String("clean_value".into()));
    }
    for row in &ds.entities["Child"].rows {
        assert_eq!(row["parent_tag"], Value::String("clean_value".into()));
    }
}

#[test]
fn test_dirt_in_one_column_changes_nothing_else() {
    let is_dirty = |d: &Decorator| matches!(d, Decorator::Dirty { .. });
    let engine = corpus_engine();
    let mut damaged = 0;
    for entry in std::fs::read_dir(fixture_path("")).expect("fixtures") {
        let path = entry.expect("fixture").path();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if !name.ends_with(".yaml") || name == "invalid.yaml" {
            continue;
        }
        let mut clean = load_fixture(&name);
        for volume in clean.volume.values_mut() {
            if matches!(volume, VolumeSpec::Exact(n) if *n > 12) {
                *volume = VolumeSpec::Exact(12);
            }
        }
        for entity in clean.entities.values_mut() {
            entity.meta.retain(|d| !is_dirty(d));
            for field in entity.fields.values_mut() {
                field.decorators.retain(|d| !is_dirty(d));
            }
        }
        let Ok(expected) = engine.generate(&clean) else {
            continue;
        };
        for (entity, def) in &clean.entities {
            for field in def.fields.keys() {
                let mut doc = clean.clone();
                doc.entities[entity].fields[field]
                    .decorators
                    .push(Decorator::Dirty {
                        rate: Some(0.7),
                        kinds: vec!["null".into(), "typo".into(), "format_mix".into()],
                    });
                let mut ds = engine
                    .generate(&doc)
                    .unwrap_or_else(|e| panic!("{name}: @dirty on {entity}.{field}: {e}"));
                let clean_rows = &expected.entities[entity].rows;
                for (row, clean_row) in ds.entities[entity].rows.iter_mut().zip(clean_rows) {
                    if let (Some(cell), Some(was)) = (row.get_mut(field), clean_row.get(field)) {
                        damaged += usize::from(cell != was);
                        *cell = was.clone();
                    }
                }
                assert_datasets_eq(&ds, &expected, &format!("{name}: {entity}.{field}"));
            }
        }
    }
    assert!(damaged > 1000, "{damaged}");
}
