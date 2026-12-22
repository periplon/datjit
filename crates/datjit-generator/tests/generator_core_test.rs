//! End-to-end tests for PR #3: Hexagonal generator decoupling, hierarchical
//! determinism, exact Decimal/JSON/types/polymorphic/to-many/alt-key refs,
//! unified expr/rules evaluator, offline LLM stub + custom LlmProvider, and
//! all core generator bug fixes.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use rust_decimal::Decimal;

use datjit_core::error::DatjitError;
use datjit_core::ports::{
    CollectingWarningSink, DataGenerator, DdlParser, FixedClock, GenerateOptions, LlmProvider,
    LlmRequest,
};
use datjit_core::value::Value;
use datjit_corpus::CorpusRegistry;
use datjit_generator::GenerationEngine;
use datjit_parser::YamlParser;

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tests")
        .join("fixtures")
}

fn corpus_engine() -> GenerationEngine {
    GenerationEngine::new(Arc::new(CorpusRegistry::new("en-US")))
}

fn parse_yaml(yaml: &str) -> datjit_core::model::DdlDocument {
    YamlParser
        .parse(yaml)
        .unwrap_or_else(|e| panic!("failed to parse yaml: {e}"))
}

#[test]
fn test_polymorphic_nullable_and_self_discriminator() {
    let yaml = r#"
domain: poly_extra
seed: 42
volume:
  User: 4
  Comment: 25
entities:
  User:
    id: uuid @primary
    name: string
  Comment:
    id: uuid @primary
    parent: "(->User | ->self)?"
"#;
    let doc = parse_yaml(yaml);
    let ds = corpus_engine().generate(&doc).unwrap();
    let user_ids: HashSet<String> = ds.entities["User"]
        .rows
        .iter()
        .map(|r| r["id"].to_output_string())
        .collect();

    let mut saw_null = false;
    let mut saw_user = false;
    let mut saw_self = false;
    let mut seen_comment_ids: HashSet<String> = HashSet::new();

    for row in &ds.entities["Comment"].rows {
        let p = &row["parent"];
        let disc = &row["parent_type"];
        if p.is_null() {
            saw_null = true;
            assert!(
                disc.is_null(),
                "discriminator must be Null when polymorphic ref is Null, got {disc:?}"
            );
        } else {
            let disc_str = disc.to_output_string();
            let pid = p.to_output_string();
            match disc_str.as_str() {
                "User" => {
                    saw_user = true;
                    assert!(user_ids.contains(&pid));
                }
                "Comment" => {
                    // "self" must be resolved to "Comment"
                    saw_self = true;
                    assert!(seen_comment_ids.contains(&pid));
                }
                other => panic!("unexpected discriminator: {other}"),
            }
        }
        seen_comment_ids.insert(row["id"].to_output_string());
    }

    assert!(saw_null, "nullable polymorphic ref should emit some nulls");
    assert!(saw_user, "polymorphic ref should target User");
    assert!(saw_self, "polymorphic ref should resolve self -> Comment");
}

#[test]
fn test_decimal_exact_range_and_time_range_with_custom_clock() {
    let yaml = r#"
domain: exact_ranges
seed: 7
volume:
  Sample: 30
entities:
  Sample:
    id: uuid @primary
    price: decimal(8, 2) @range(1.00..9.99)
    strict_dec: decimal(6, 2) @range(0<..1)
    event_date: date @range(2024-03-01..2024-03-15)
    recent_ts: datetime @range(now-7d..now)
    work_time: time @range(09:00:00..17:00:00)
"#;
    let doc = parse_yaml(yaml);
    let clock = Arc::new(FixedClock::from_ymd(2026, 6, 15).unwrap());
    let ds = GenerationEngine::without_corpus()
        .with_clock(clock)
        .generate(&doc)
        .unwrap();

    let min_price = Decimal::from_str("1.00").unwrap();
    let max_price = Decimal::from_str("9.99").unwrap();
    let min_strict = Decimal::from_str("0.01").unwrap();
    let max_strict = Decimal::from_str("1.00").unwrap();

    for row in &ds.entities["Sample"].rows {
        match &row["price"] {
            Value::Decimal(d) => {
                assert_eq!(d.scale(), 2);
                assert!(
                    *d >= min_price && *d <= max_price,
                    "price out of range: {d}"
                );
            }
            other => panic!("expected Value::Decimal, got {other:?}"),
        }
        match &row["strict_dec"] {
            Value::Decimal(d) => {
                assert_eq!(d.scale(), 2);
                assert!(
                    *d >= min_strict && *d <= max_strict,
                    "strict_dec out of range: {d}"
                );
            }
            other => panic!("expected Value::Decimal, got {other:?}"),
        }
        let d = row["event_date"].to_output_string();
        assert!(
            d.as_str() >= "2024-03-01" && d.as_str() <= "2024-03-15",
            "event_date out of range: {d}"
        );
        let ts = row["recent_ts"].to_output_string();
        assert!(
            ts.as_str() >= "2026-06-08T00:00:00" && ts.as_str() <= "2026-06-15T00:00:00",
            "recent_ts out of range for custom clock: {ts}"
        );
        let t = row["work_time"].to_output_string();
        assert!(
            t.as_str() >= "09:00:00" && t.as_str() <= "17:00:00",
            "work_time out of range: {t}"
        );
    }
}

#[test]
fn test_unified_expr_rules_bare_rhs_dates_in_and_warn() {
    let yaml = r#"
domain: unified_rules
seed: 12
volume:
  Exam: 20
entities:
  Exam:
    id: uuid @primary
    score: int @range(-20..100)
    grade: enum(A, B, C, F)
    start_date: date @range(2025-01-01..2025-01-10)
    end_date: date @derived(add_days(start_date, 5))
    span_days: int @derived(date_diff(end_date, start_date))
    bonus: int @internal @values(5)
    total: int @derived(score + bonus)
rules:
  - score >= 0 @strict
  - 0 <= Exam.total @strict
  - grade in ["A", "B", "C"] @strict
  - Exam.score > 1000 @warn
"#;
    let doc = parse_yaml(yaml);
    let sink = Arc::new(CollectingWarningSink::new());
    let ds = GenerationEngine::without_corpus()
        .with_warning_sink(sink.clone())
        .generate(&doc)
        .unwrap();

    let exams = &ds.entities["Exam"];
    assert_eq!(exams.row_count(), 20);
    assert!(!exams.columns.contains(&"bonus".to_string()));

    for row in &exams.rows {
        assert!(!row.contains_key("bonus"));
        let score = row["score"].as_i64().unwrap();
        assert!(score >= 0, "bare rule score >= 0 violated: {score}");
        assert_eq!(row["total"].as_i64().unwrap(), score + 5);
        assert_eq!(row["span_days"].as_i64().unwrap(), 5);
        let grade = row["grade"].to_output_string();
        assert!(
            ["A", "B", "C"].contains(&grade.as_str()),
            "in-list rule violated: {grade}"
        );
    }

    // @warn emitted once in dataset post-pass (zero retry spam)
    assert_eq!(sink.warnings().len(), 1);
}

#[test]
fn test_llm_entity_inheritance_llm_values_and_mock_provider() {
    struct MockLlm {
        seen: Mutex<Vec<LlmRequest>>,
    }

    impl LlmProvider for MockLlm {
        fn complete(&self, request: &LlmRequest) -> Result<String, DatjitError> {
            let n = {
                let mut g = self.seen.lock().unwrap();
                g.push(request.clone());
                g.len()
            };
            Ok(format!(
                "gen-{n}:{}",
                request.model.as_deref().unwrap_or("none")
            ))
        }

        fn provider_name(&self) -> &str {
            "mock"
        }
    }

    let yaml = r#"
domain: llm_test
seed: 42
generation:
  llm:
    model: gpt-test
    temperature: 0.4
volume:
  Hero: 3
entities:
  Hero:
    _meta: '@llm("Create a hero attribute")'
    id: uuid @primary
    bio: string
    code: string @pattern("H-{seq}")
    title: 'string @llm("Hero title", temperature: 0.9)'
    motto: 'string @llm_values(3, "Hero motto")'
    level: int @range(1..10)
"#;
    let doc = parse_yaml(yaml);

    // 1. Offline mode (no LlmProvider): deterministic corpus/lorem stub
    let offline1 = corpus_engine().generate(&doc).unwrap();
    let offline2 = corpus_engine().generate(&doc).unwrap();
    assert_eq!(
        offline1.entities["Hero"].rows,
        offline2.entities["Hero"].rows
    );
    for (i, row) in offline1.entities["Hero"].rows.iter().enumerate() {
        // @pattern must NOT be overridden by entity-level _meta @llm
        assert_eq!(row["code"], Value::String(format!("H-{}", i + 1)));
        assert!(!row["bio"].to_output_string().is_empty());
        assert!(!row["title"].to_output_string().is_empty());
        assert!(!row["motto"].to_output_string().is_empty());
    }

    // 2. Live mock LlmProvider: merges generation.llm + decorator overrides
    let mock = Arc::new(MockLlm {
        seen: Mutex::new(Vec::new()),
    });
    let live = GenerationEngine::without_corpus()
        .with_llm(mock.clone())
        .generate(&doc)
        .unwrap();

    for row in &live.entities["Hero"].rows {
        assert!(row["bio"].to_output_string().contains(":gpt-test"));
        assert!(row["title"].to_output_string().contains(":gpt-test"));
        assert!(row["motto"].to_output_string().contains(":gpt-test"));
    }

    let reqs = mock.seen.lock().unwrap();
    // 3 rows * (1 inherited bio + 1 title + 3 llm_values motto) = 15 calls
    assert_eq!(reqs.len(), 15);
    let title_reqs: Vec<_> = reqs.iter().filter(|r| r.prompt == "Hero title").collect();
    assert_eq!(title_reqs.len(), 3);
    assert!(title_reqs.iter().all(|r| r.temperature == Some(0.9)));
    assert!(title_reqs
        .iter()
        .all(|r| r.model.as_deref() == Some("gpt-test")));
}

#[test]
fn test_all_new_fixtures_generate_deterministically() {
    let fixtures = [
        "json_type.yaml",
        "polymorphic.yaml",
        "scalar_arrays.yaml",
        "llm_field_level.yaml",
        "llm_entity_level.yaml",
        "llm_content_generation.yaml",
        "llm_openai_provider.yaml",
        "llm_lmstudio_restaurant.yaml",
    ];
    let engine = corpus_engine();
    for name in fixtures {
        let yaml = fs::read_to_string(fixtures_dir().join(name))
            .unwrap_or_else(|e| panic!("failed to read {name}: {e}"));
        let doc = parse_yaml(&yaml);
        let ds1 = engine
            .generate_with_options(
                &doc,
                &GenerateOptions {
                    seed: Some(42),
                    ..Default::default()
                },
            )
            .unwrap_or_else(|e| panic!("failed to generate {name}: {e}"));
        let ds2 = engine
            .generate_with_options(
                &doc,
                &GenerateOptions {
                    seed: Some(42),
                    ..Default::default()
                },
            )
            .unwrap_or_else(|e| panic!("failed to generate {name} (run 2): {e}"));
        assert!(ds1.total_rows() > 0, "{name} produced 0 rows");
        for (entity, d1) in &ds1.entities {
            assert_eq!(
                d1.rows, ds2.entities[entity].rows,
                "{name}.{entity} not deterministic"
            );
        }
    }
}

#[test]
fn test_c1_substream_uniqueness_typedef_meta_llm_and_unique_llm() {
    let yaml = r#"
domain: substream_uniqueness
seed: 42
volume:
  Customer: 4
types:
  Address:
    street: address.street
    city: address.city
    zip: address.zip
entities:
  Customer:
    _meta: '@llm("Generate persona details")'
    id: uuid @primary
    billing_address: Address
    shipping_address: Address
    history: "[Address] @count(3)"
    bio: string
    tagline: string
    unique_blurb: 'string @unique @llm("Write a unique blurb")'
"#;
    let doc = parse_yaml(yaml);
    let ds = corpus_engine().generate(&doc).unwrap();
    let rows = &ds.entities["Customer"].rows;
    assert_eq!(rows.len(), 4);

    let mut any_addr_diff = false;
    let mut any_meta_llm_diff = false;
    let mut unique_blurbs = HashSet::new();

    for row in rows {
        if row["billing_address"] != row["shipping_address"] {
            any_addr_diff = true;
        }
        if let Value::List(hist) = &row["history"] {
            assert_eq!(hist.len(), 3);
            let distinct: HashSet<String> = hist.iter().map(Value::to_output_string).collect();
            assert!(
                distinct.len() >= 2,
                "[Address] @count(3) items should not all be identical: {hist:?}"
            );
        } else {
            panic!("expected List for history");
        }
        if row["bio"] != row["tagline"] {
            any_meta_llm_diff = true;
        }
        assert!(
            unique_blurbs.insert(row["unique_blurb"].to_output_string()),
            "@unique @llm(...) produced duplicate blurbs"
        );
    }

    assert!(
        any_addr_diff,
        "two fields of same TypeDef must produce distinct maps"
    );
    assert!(
        any_meta_llm_diff,
        "two inherited _meta @llm fields must produce distinct strings"
    );
}

#[test]
fn test_c2_default_and_not_empty_on_nullable_and_optional_fields() {
    let yaml = r#"
domain: null_recovery
seed: 42
volume:
  Record: 40
entities:
  Record:
    id: uuid @primary
    nullable_default: string? @default("pending")
    optional_default: string @optional @default("pending")
    nullable_not_empty: string? @not_empty
    pure_nullable: string?
"#;
    let doc = parse_yaml(yaml);
    let ds = GenerationEngine::without_corpus().generate(&doc).unwrap();
    let rows = &ds.entities["Record"].rows;

    let mut saw_nullable_pending = false;
    let mut saw_optional_pending = false;
    let mut saw_pure_null = false;

    for row in rows {
        assert!(!row["nullable_default"].is_null());
        if row["nullable_default"] == Value::String("pending".into()) {
            saw_nullable_pending = true;
        }
        assert!(!row["optional_default"].is_null());
        if row["optional_default"] == Value::String("pending".into()) {
            saw_optional_pending = true;
        }
        let ne = &row["nullable_not_empty"];
        assert!(!ne.is_null() && !ne.to_output_string().is_empty());
        if row["pure_nullable"].is_null() {
            saw_pure_null = true;
        }
    }

    assert!(
        saw_nullable_pending,
        "string? @default should recover nulls to 'pending'"
    );
    assert!(
        saw_optional_pending,
        "string @optional @default should recover nulls to 'pending'"
    );
    assert!(
        saw_pure_null,
        "plain string? without @default/@not_empty must still emit nulls"
    );
}

#[test]
fn test_c3_count_and_sum_rules_on_list_fields_multi_row() {
    let yaml = r#"
domain: list_rules
seed: 42
volume:
  Post: 8
  Order: 8
entities:
  Post:
    id: uuid @primary
    tags: "[string] @count(0..4)"
  Order:
    id: uuid @primary
    scores: "[int] @count(2..4)"
rules:
  - count(Post.tags) >= 2 @strict
  - sum(Order.scores) >= 0 @strict
"#;
    let doc = parse_yaml(yaml);
    let ds = GenerationEngine::without_corpus().generate(&doc).unwrap();

    assert_eq!(ds.entities["Post"].row_count(), 8);
    for row in &ds.entities["Post"].rows {
        match &row["tags"] {
            Value::List(items) => assert!(
                items.len() >= 2,
                "count(Post.tags) >= 2 violated: len={}",
                items.len()
            ),
            other => panic!("expected List, got {other:?}"),
        }
    }

    assert_eq!(ds.entities["Order"].row_count(), 8);
    for row in &ds.entities["Order"].rows {
        match &row["scores"] {
            Value::List(items) => {
                let s: i64 = items.iter().filter_map(Value::as_i64).sum();
                assert!(s >= 0, "sum(Order.scores) >= 0 violated: sum={s}");
            }
            other => panic!("expected List, got {other:?}"),
        }
    }
}

#[test]
fn test_m4_m5_m6_m7_time_wrap_short_pk_narrow_float_and_cross_row_mutations() {
    let yaml = r#"
domain: edge_fixes
seed: 42
volume:
  Parent: 3
  Item: 12
entities:
  Parent:
    id: string(12) @primary
    flagged: int @default(0)
  Item:
    id: uuid @primary
    parent: ->Parent
    tiny_rate: float @range(0.001..0.004)
    dec_inward: decimal(6, 1) @range(1.01..2.99)
    midnight_excl: time @range(00:00:00<..00:00:02)
rules:
  - cross_row:
      entity: Item
      group_by: parent
      check: "all_equal(tiny_rate)"
      probability: 1.0
      on_violation:
        set:
          Parent.flagged: "1"
"#;
    let doc = parse_yaml(yaml);
    let ds = GenerationEngine::without_corpus().generate(&doc).unwrap();

    // M5: string(12) @primary must honor length <= 12 (not 36-char UUID)
    for row in &ds.entities["Parent"].rows {
        let id = row["id"].to_output_string();
        assert!(
            id.len() <= 12,
            "string(12) @primary exceeded 12 chars: {id}"
        );
    }

    // M7: CrossRow on_violation mutation is preserved in the returned GeneratedDataSet, on the
    // parents whose items differ and on no other
    for parent in &ds.entities["Parent"].rows {
        let id = parent["id"].to_output_string();
        let rates: HashSet<String> = ds.entities["Item"]
            .rows
            .iter()
            .filter(|item| item["parent"].to_output_string() == id)
            .map(|item| item["tiny_rate"].to_output_string())
            .collect();
        assert_eq!(
            parent["flagged"] == Value::Int(1),
            rates.len() > 1,
            "parent {id} has rates {rates:?}"
        );
    }

    // M6 & M4 & inward decimal rounding
    let mut saw_nonzero_tiny = false;
    let min_dec = Decimal::from_str("1.1").unwrap();
    let max_dec = Decimal::from_str("2.9").unwrap();
    for row in &ds.entities["Item"].rows {
        let rate = row["tiny_rate"].as_f64().unwrap();
        assert!(
            (0.001..=0.004).contains(&rate),
            "narrow float out of range: {rate}"
        );
        if rate > 0.0 {
            saw_nonzero_tiny = true;
        }
        match &row["dec_inward"] {
            Value::Decimal(d) => {
                assert_eq!(d.scale(), 1);
                assert!(
                    *d >= min_dec && *d <= max_dec,
                    "decimal inward bound violated: {d}"
                );
            }
            other => panic!("expected Decimal, got {other:?}"),
        }
        let t = row["midnight_excl"].to_output_string();
        assert!(
            t == "00:00:01" || t == "00:00:02",
            "exclusive midnight time range should be in 00:00:01..=00:00:02, got {t}"
        );
    }
    assert!(saw_nonzero_tiny);
}
