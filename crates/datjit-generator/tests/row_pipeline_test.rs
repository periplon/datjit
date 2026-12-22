//! Behaviour of the row pipeline: evaluation order, coverage, stateful columns, rules and
//! uniqueness on the rows that are finally emitted.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::NaiveDate;
use datjit_core::error::DatjitError;
use datjit_core::ports::generator::{DataGenerator, GeneratedDataSet};
use datjit_core::ports::{CollectingWarningSink, DdlParser, GenerateOptions};
use datjit_core::validate::validate_document;
use datjit_core::value::Value;
use datjit_corpus::CorpusRegistry;
use datjit_generator::GenerationEngine;
use datjit_parser::YamlParser;
use indexmap::IndexMap;

type Row = IndexMap<String, Value>;

fn try_generate(
    yaml: &str,
    seed: u64,
    opts: GenerateOptions,
) -> (Result<GeneratedDataSet, DatjitError>, Vec<String>) {
    let doc = YamlParser.parse(yaml).expect("schema parses");
    let sink = Arc::new(CollectingWarningSink::new());
    let result = corpus_engine()
        .with_warning_sink(sink.clone())
        .with_seed(seed)
        .generate_with_options(&doc, &opts);
    (result, sink.warnings())
}

fn corpus_engine() -> GenerationEngine {
    GenerationEngine::new(Arc::new(CorpusRegistry::new("en-US")))
}

fn generate(yaml: &str, seed: u64) -> (GeneratedDataSet, Vec<String>) {
    let (result, warnings) = try_generate(yaml, seed, GenerateOptions::default());
    (result.expect("generation succeeds"), warnings)
}

fn rows<'a>(ds: &'a GeneratedDataSet, entity: &str) -> &'a [Row] {
    &ds.entities[entity].rows
}

fn int(row: &Row, field: &str) -> i64 {
    match row[field].unwrap_ref() {
        Value::Int(n) => *n,
        other => panic!("{field}: expected Int, got {other:?}"),
    }
}

fn text(row: &Row, field: &str) -> String {
    row[field].to_output_string()
}

fn date(row: &Row, field: &str) -> NaiveDate {
    let raw = text(row, field);
    NaiveDate::parse_from_str(&raw[..10], "%Y-%m-%d").expect("ISO date")
}

fn days_between(row: &Row, from: &str, to: &str) -> i64 {
    (date(row, to) - date(row, from)).num_days()
}

#[test]
fn test_stateful_columns_are_visible_to_siblings_and_rules() {
    let yaml = r#"
domain: t
volume: {M: 20}
entities:
  M:
    id: int @primary @auto
    double: float @derived(v * 2)
    v: "float @walk(start=100, drift=0, volatility=1)"
    ts: "datetime @series(start=2026-01-01, interval=1d)"
    hidden: "datetime @internal @series(start=2026-01-01, interval=1d)"
    end: date @after(ts, 1..2)
    end2: date @after(hidden, 1..2)
    capped: "float @walk(start=100, drift=50, volatility=1) @max(120)"
rules:
  - "M.v > 0 @strict"
"#;
    let (ds, warnings) = generate(yaml, 42);
    assert!(warnings.is_empty(), "{warnings:?}");
    for row in rows(&ds, "M") {
        let v = row["v"].as_f64().unwrap();
        assert!((row["double"].as_f64().unwrap() - 2.0 * v).abs() < 1e-9);
        assert!((1..=2).contains(&days_between(row, "ts", "end")));
        assert!((1..=2).contains(&days_between(row, "ts", "end2")));
        assert!(row["capped"].as_f64().unwrap() <= 120.0);
        assert!(!row.contains_key("hidden"));
    }
}

#[test]
fn test_covered_parent_is_chosen_before_its_dependents() {
    let yaml = r#"
domain: t
volume: {P: 30, C: 200}
entities:
  P:
    id: int @primary @auto
    region: enum(eu, us)
    d: date @range(2020-01-01..2025-01-01)
    cap: int @range(1..1000)
  C:
    id: int @primary @auto
    p: "->P @coverage(all)"
    lab: string @derived(concat("r-", reg))
    reg: string @lookup(p, region)
    reg2: string @map(reg, eu=EU, us=US)
    dd: date @after(p.d, 1..5)
    amt: int @range(1..1000) @max(cap)
    cap: int @lookup(p, cap)
"#;
    let (ds, warnings) = generate(yaml, 42);
    assert!(warnings.is_empty(), "{warnings:?}");
    let parents: HashMap<i64, &Row> = rows(&ds, "P").iter().map(|r| (int(r, "id"), r)).collect();
    let mut covered = std::collections::HashSet::new();
    for row in rows(&ds, "C") {
        let parent = parents[&int(row, "p")];
        covered.insert(int(row, "p"));
        let region = text(parent, "region");
        assert_eq!(text(row, "reg"), region);
        assert_eq!(text(row, "lab"), format!("r-{region}"));
        assert_eq!(text(row, "reg2"), region.to_uppercase());
        assert_eq!(int(row, "cap"), int(parent, "cap"));
        assert!(int(row, "amt") <= int(parent, "cap"));
        let offset = (date(row, "dd") - date(parent, "d")).num_days();
        assert!((1..=5).contains(&offset), "offset {offset}");
    }
    assert_eq!(covered.len(), 30);
}

#[test]
fn test_unsupported_coverage_warns() {
    let yaml = r#"
domain: t
volume: {A: 3, D: 3, B: 3}
entities:
  A:
    id: int @primary @auto
  D:
    id: int @primary @auto
  B:
    poly: ->A | ->D @coverage(all)
    many: <->A @coverage(all)
"#;
    let (_, warnings) = generate(yaml, 42);
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings[0].contains("B.poly") && warnings[0].contains("polymorphic"));
    assert!(warnings[1].contains("B.many") && warnings[1].contains("to-many"));
}

#[test]
fn test_fields_are_resolved_in_dependency_order() {
    let yaml = r#"
domain: t
volume: {A: 20}
entities:
  A:
    c: int @derived(b + 1)
    b: int @derived(a + 1)
    a: int @range(1..5)
    y: string @derived(concat("v-", z))
    k: string @values(K)
    z:
      type: string
      default_chain: [k]
    w1: int @range(1..100) @max(w2)
    w2: int @range(1..100) @max(w3)
    w3: int @range(1..100) @max(10)
    late: date @after(mid, 1..2)
    mid: date @after(start, 100..101)
    start: date @range(2024-01-01..2024-01-10)
"#;
    let (ds, _) = generate(yaml, 42);
    for row in rows(&ds, "A") {
        assert_eq!(int(row, "b"), int(row, "a") + 1);
        assert_eq!(int(row, "c"), int(row, "a") + 2);
        assert_eq!(text(row, "y"), "v-K");
        let (w1, w2, w3) = (int(row, "w1"), int(row, "w2"), int(row, "w3"));
        assert!(
            1 <= w1 && w1 <= w2 && w2 <= w3 && w3 <= 10,
            "{w1} {w2} {w3}"
        );
        assert!((100..=101).contains(&days_between(row, "start", "mid")));
        assert!((1..=2).contains(&days_between(row, "mid", "late")));
    }
}

#[test]
fn test_mutually_bounded_fields_converge() {
    let yaml = r#"
domain: t
volume: {A: 50}
entities:
  A:
    spread: int @derived(hi - lo)
    lo: int @range(0..100) @max(hi)
    hi: int @range(0..100) @min(lo)
"#;
    let (ds, warnings) = generate(yaml, 42);
    assert!(warnings.is_empty(), "{warnings:?}");
    for row in rows(&ds, "A") {
        assert!(int(row, "lo") <= int(row, "hi"));
        assert_eq!(int(row, "spread"), int(row, "hi") - int(row, "lo"));
    }
}

#[test]
fn test_date_windows_intersect_and_keep_nulls() {
    let yaml = r#"
domain: t
volume: {A: 200}
entities:
  A:
    start: date @range(2024-01-01..2024-01-10)
    end: date @after(start, 20..30)
    due: date @after(start, 1..30) @before(end, 0..30)
    between: datetime @after(start) @before(end)
    opt: date? @after(start, 1..3) @null_rate(0.5)
"#;
    let (ds, warnings) = generate(yaml, 42);
    assert!(warnings.is_empty(), "{warnings:?}");
    let mut nulls = 0;
    for row in rows(&ds, "A") {
        assert!((1..=30).contains(&days_between(row, "start", "due")));
        assert!(days_between(row, "due", "end") >= 0);
        assert!(days_between(row, "start", "between") >= 0);
        assert!(days_between(row, "between", "end") >= 0);
        if row["opt"].is_null() {
            nulls += 1;
        } else {
            assert!((1..=3).contains(&days_between(row, "start", "opt")));
        }
    }
    assert!((60..=140).contains(&nulls), "{nulls} nulls of 200");
}

#[test]
fn test_within_limits_distance_to_the_referenced_field() {
    let yaml = r#"
domain: t
volume: {A: 200}
entities:
  A:
    start: date @range(2024-01-01..2024-01-10)
    near: date @within(3d, start)
    target: date @after(start) @within(1y, start)
    soon: datetime @within(90m, start)
"#;
    let (ds, warnings) = generate(yaml, 42);
    assert!(warnings.is_empty(), "{warnings:?}");
    let mut seen_before = false;
    let mut max_target = 0;
    for row in rows(&ds, "A") {
        let near = days_between(row, "start", "near");
        assert!((-3..=3).contains(&near), "near {near}");
        seen_before |= near < 0;
        let target = days_between(row, "start", "target");
        assert!((0..=365).contains(&target), "target {target}");
        max_target = max_target.max(target);
        assert!((-1..=0).contains(&days_between(row, "start", "soon")));
    }
    assert!(seen_before, "@within is symmetric");
    assert!(max_target > 30, "@within replaces the default 30-day span");

    let bad = yaml.replace("@within(3d, start)", "@within(soonish, start)");
    let (result, _) = try_generate(&bad, 42, GenerateOptions::default());
    let err = result.unwrap_err().to_string();
    assert!(err.contains("@within: not a duration"), "{err}");
}

#[test]
fn test_unsatisfiable_windows_and_bounds_warn_once_with_a_count() {
    let yaml = r#"
domain: t
volume: {A: 4}
entities:
  A:
    start: date @range(2024-01-01..2024-01-10)
    d: date @after(start, 10..20) @before(start, 10..20)
    twenty: int @range(20..20)
    cf: int @min(twenty) @max(10)
    step: int @range(0..100) @multiple_of(10) @min(k)
    k: int @range(1..99)
"#;
    let (ds, warnings) = generate(yaml, 42);
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings[0].contains("A.d") && warnings[0].contains("4 row(s)"));
    assert!(warnings[1].contains("A.cf") && warnings[1].contains("4 row(s)"));
    for row in rows(&ds, "A") {
        assert_eq!(int(row, "step") % 10, 0);
        assert!(int(row, "step") >= int(row, "k"));
    }
}

#[test]
fn test_probability_rules_never_abort_and_report_the_violations() {
    let yaml = r#"
domain: t
volume: {P: 200}
entities:
  P:
    id: int @primary @auto
    x: int @range(1..10)
rules:
  - P.x <= 3 @probability(0.8)
"#;
    for seed in 1..=5 {
        let (ds, warnings) = generate(yaml, seed);
        let holds = rows(&ds, "P").iter().filter(|r| int(r, "x") <= 3).count();
        assert!(holds >= 150, "rule holds on {holds} of 200 rows");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("P.x <= 3") && warnings[0].contains("row(s)"));
    }
}

#[test]
fn test_strict_equality_between_references_is_reachable() {
    let yaml = r#"
domain: t
volume: {O: 5, U: 50, P: 20, T: 50}
entities:
  O:
    id: int @primary @auto
  U:
    id: int @primary @auto
    org: ->O
  P:
    id: int @primary @auto
    org: ->O
  T:
    id: int @primary @auto
    project: ->P
    assignee: ->U
    a_org: int @lookup(assignee, org)
    p_org: int @lookup(project, org)
rules:
  - T.assignee.org == T.project.org @strict
"#;
    for seed in 1..=5 {
        let (ds, _) = generate(yaml, seed);
        for (i, row) in rows(&ds, "T").iter().enumerate() {
            assert_eq!(int(row, "a_org"), int(row, "p_org"));
            assert_eq!(int(row, "id"), i as i64 + 1);
        }
    }
}

#[test]
fn test_strict_rules_win_over_coverage_and_see_internal_fields() {
    let yaml = r#"
domain: t
volume: {P: 3, C: 6}
entities:
  P:
    id: int @primary @auto
  C:
    p: "->P @coverage(all)"
    secret: int @internal @range(1..100)
    shown: int @derived(secret)
rules:
  - "C.p == 1 @strict"
  - "C.secret > 50 @strict"
"#;
    let (ds, warnings) = generate(yaml, 42);
    for row in rows(&ds, "C") {
        assert_eq!(int(row, "p"), 1);
        assert!(int(row, "shown") > 50);
        assert!(!row.contains_key("secret"));
    }
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("C.p") && warnings[0].contains("of 3 P rows"));
}

#[test]
fn test_unique_holds_on_the_emitted_value() {
    let yaml = r#"
domain: t
volume: {A: 6}
entities:
  A:
    x: int @range(1..6)
    d: int @derived(x * 2) @unique
    m: string @map(x, 1=a, 2=b, 3=c, 4=d, 5=e, 6=f) @unique
    floor: int @values(7)
    b: int @range(1..12) @min(floor) @unique
"#;
    for seed in 1..=5 {
        let (ds, _) = generate(yaml, seed);
        for field in ["d", "m", "b"] {
            let distinct: std::collections::HashSet<String> =
                rows(&ds, "A").iter().map(|r| text(r, field)).collect();
            assert_eq!(distinct.len(), 6, "{field}");
        }
    }

    let too_many = yaml.replace("A: 6", "A: 7");
    let walk = "domain: t\nvolume: {A: 6}\nentities:\n  A:\n    v: int @unique @walk(start=1, drift=0, volatility=0.1)\n";
    for (schema, field) in [(too_many.as_str(), "d"), (walk, "v")] {
        let (result, _) = try_generate(schema, 1, GenerateOptions::default());
        match result {
            Err(DatjitError::UniquenessExhausted { field: f, .. }) => assert_eq!(f, field),
            other => panic!("expected UniquenessExhausted for {field}, got {other:?}"),
        }
    }
}

#[test]
fn test_small_unique_domain_can_be_used_up() {
    let yaml = r#"
domain: t
volume: {A: 1000}
entities:
  A:
    n: int @range(1..1000) @unique
"#;
    let (ds, _) = generate(yaml, 42);
    let mut seen: Vec<i64> = rows(&ds, "A").iter().map(|r| int(r, "n")).collect();
    seen.sort_unstable();
    assert_eq!(seen, (1..=1000).collect::<Vec<_>>());
}

#[test]
fn test_composite_unique_rule_is_enforced() {
    let yaml = r#"
domain: t
volume: {A: 4}
entities:
  A:
    id: int @primary @auto
    dept: enum(a, b)
    n: enum(x, y)
rules:
  - "unique(A.dept, A.n) @strict"
"#;
    let (ds, warnings) = generate(yaml, 42);
    assert!(warnings.is_empty(), "{warnings:?}");
    let keys: std::collections::HashSet<_> = rows(&ds, "A")
        .iter()
        .map(|r| (text(r, "dept"), text(r, "n")))
        .collect();
    assert_eq!(keys.len(), 4);
    // Rejected rows give their counter values back.
    let ids: Vec<i64> = rows(&ds, "A").iter().map(|r| int(r, "id")).collect();
    assert_eq!(ids, vec![1, 2, 3, 4]);

    let five = yaml.replace("A: 4", "A: 5");
    let (result, _) = try_generate(&five, 42, GenerateOptions::default());
    let err = result.unwrap_err().to_string();
    assert!(err.contains("unique(A.dept, A.n)"), "{err}");

    let warn = five.replace("@strict", "@warn");
    let (_, warnings) = generate(&warn, 42);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("unique(A.dept, A.n)"));
}

#[test]
fn test_cross_row_evaluates_its_check() {
    let yaml = r#"
domain: t
volume: {J: 6, L: 24}
entities:
  J:
    id: int @primary @auto
    bad: int @values(0)
  L:
    j: ->J
    cur: string @values(EUR)
rules:
  - cross_row:
      entity: L
      group_by: j
      check: "all_equal(cur)"
      probability: 1.0
      on_violation:
        set:
          J.bad: "1"
"#;
    let (ds, warnings) = generate(yaml, 42);
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(rows(&ds, "J").iter().all(|r| int(r, "bad") == 0));

    let (ds, warnings) = generate(&yaml.replace("EUR", "EUR, USD"), 42);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let mut flagged = 0;
    for parent in rows(&ds, "J") {
        let currencies: std::collections::HashSet<String> = rows(&ds, "L")
            .iter()
            .filter(|l| int(l, "j") == int(parent, "id"))
            .map(|l| text(l, "cur"))
            .collect();
        assert_eq!(int(parent, "bad") == 1, currencies.len() > 1);
        flagged += int(parent, "bad");
    }
    assert!(flagged > 0);
}

#[test]
fn test_dependent_required_keeps_types_and_is_transitive() {
    let yaml = r#"
domain: t
volume: {A: 300}
entities:
  A:
    a: string @dependent_required(b)
    b: int? @null_rate(0.95)
    t: string? @null_rate(0.9)
    p: string @dependent_required(q)
    q: string? @null_rate(0.9) @dependent_required(r)
    r: string? @null_rate(0.9)
    up: string? @map(t, zz=z) @dependent_required(late)
    never: string @values(k)
    by_map: string @map(never, k=v) @dependent_required(late)
    late: int @null_rate(1.0)
"#;
    let (ds, warnings) = generate(yaml, 42);
    assert!(warnings.is_empty(), "{warnings:?}");
    for row in rows(&ds, "A") {
        assert!(matches!(row["b"], Value::Int(_)), "{:?}", row["b"]);
        assert!(!row["q"].is_null() && !row["r"].is_null());
        assert!(matches!(row["late"], Value::Int(_)));
    }
}

#[test]
fn test_auto_on_other_types_generates_a_value() {
    let yaml = r#"
domain: t
volume: {A: 3, B: 3}
entities:
  A:
    id: string @primary @auto
    code: string @auto @pattern("X-{seq}")
    amount: decimal(10,2) @auto
    maybe: int? @auto
    version: string @auto
    created_at: date @auto
  B:
    a: ->A
"#;
    let (ds, _) = generate(yaml, 42);
    for (i, row) in rows(&ds, "A").iter().enumerate() {
        assert!(row.values().all(|v| !v.is_null()), "{row:?}");
        assert_eq!(text(row, "code"), format!("X-{}", i + 1));
        assert_eq!(int(row, "maybe"), i as i64 + 1);
        assert_eq!(row["version"], Value::String("1".into()));
        assert!(matches!(row["created_at"], Value::Date(_)));
    }
    assert!(rows(&ds, "B")
        .iter()
        .all(|r| !r["a"].unwrap_ref().is_null()));
}

#[test]
fn test_live_llm_is_not_called_for_every_large_budget_retry() {
    use datjit_core::ports::{LlmProvider, LlmRequest};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingLlm(AtomicUsize);
    impl LlmProvider for CountingLlm {
        fn complete(&self, _request: &LlmRequest) -> Result<String, DatjitError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok("same".into())
        }
        fn provider_name(&self) -> &str {
            "counting"
        }
    }

    let yaml = r#"
domain: t
volume: {A: 1}
entities:
  A:
    note: string @llm("a note")
    x: int @range(1..5)
rules:
  - "A.x > 9 @strict"
"#;
    let doc = YamlParser.parse(yaml).expect("schema parses");
    let llm = Arc::new(CountingLlm(AtomicUsize::new(0)));
    let result = corpus_engine().with_llm(llm.clone()).generate(&doc);
    assert!(result.is_err());
    assert_eq!(llm.0.load(Ordering::Relaxed), 11);
}

#[test]
fn test_dirty_data_keeps_alternate_key_self_references() {
    let yaml = r#"
domain: t
volume: {N: 60}
entities:
  N:
    id: int @primary @auto
    code: string @pattern("{AAAA}") @unique
    parent: ->self.code?
    label: person.full
"#;
    let opts = GenerateOptions {
        dirty_rate: Some(0.5),
        ..Default::default()
    };
    let (result, _) = try_generate(yaml, 42, opts);
    let ds = result.expect("generation succeeds");
    let codes: std::collections::HashSet<String> =
        rows(&ds, "N").iter().map(|r| text(r, "code")).collect();
    let parents: Vec<String> = rows(&ds, "N")
        .iter()
        .filter(|r| !r["parent"].is_null())
        .map(|r| text(r, "parent"))
        .collect();
    assert!(parents.len() > 10);
    assert!(parents.iter().all(|p| codes.contains(p)), "{parents:?}");
}

#[test]
fn test_profile_values_fit_the_declared_type() {
    use datjit_core::ports::GenerationProfile;
    use rust_decimal::Decimal;

    let yaml = r#"
domain: t
volume: {A: 300}
entities:
  A:
    dob: person.dob
    age: person.age
    lat: geo.lat
    usd: currency.usd
    status: string @values(a, b)
    s: string(5)
    i: int(32)
    d: decimal(6,2)
    f: float(32)
    tens: int @range(1..100) @multiple_of(10)
    pair: "[int] @count(2..3)"
    named: string @not_empty
"#;
    let max = Decimal::new(999_999, 2);
    for profile in [GenerationProfile::Edge, GenerationProfile::Hostile] {
        let opts = GenerateOptions {
            profile: Some(profile),
            ..Default::default()
        };
        let (result, _) = try_generate(yaml, 42, opts);
        let ds = result.expect("generation succeeds");
        let mut extremes = std::collections::HashSet::new();
        for row in rows(&ds, "A") {
            assert!(matches!(row["dob"], Value::Date(_)), "{:?}", row["dob"]);
            assert!(matches!(row["age"], Value::Int(_)), "{:?}", row["age"]);
            assert!(row["lat"].as_f64().unwrap().abs() <= 90.0);
            assert!(matches!(row["usd"], Value::Float(_)), "{:?}", row["usd"]);
            assert!(["a", "b"].contains(&text(row, "status").as_str()));
            assert!(text(row, "s").chars().count() <= 5);
            assert!(i32::try_from(int(row, "i")).is_ok());
            match row["d"] {
                Value::Decimal(d) => {
                    assert!(d.abs() <= max && d.scale() == 2, "{d}");
                    if d.abs() == max {
                        extremes.insert(d);
                    }
                }
                ref other => panic!("expected Decimal, got {other:?}"),
            }
            assert!(row["f"].as_f64().unwrap().abs() <= f64::from(f32::MAX));
            assert_eq!(int(row, "tens") % 10, 0);
            assert!(matches!(&row["pair"], Value::List(l) if (2..=3).contains(&l.len())));
            assert!(!text(row, "named").is_empty());
        }
        assert_eq!(extremes.len(), 2, "both decimal(6,2) limits occur");
    }
}

const SHOP: &str = r#"
domain: t
volume: {Customer: 20, Order: 100, Item: 300}
entities:
  Customer:
    id: uuid @primary
    orders: "[Order] @count(2..8)"
    order_count: int @derived(count(orders))
    tag: string @derived(concat(seq, "/", order_count))
    spent: decimal(12,2) @derived(sum(orders.total))
    tier:
      type: enum(low, high)
      compute:
        - when: spent > 700
          value: '"high"'
        - else: '"low"'
  Order:
    id: int @primary @auto
    customer: ->Customer
    items: "[Item] @count(1..5)"
    total: decimal(12,2) @derived(sum(items.price)) @render(text)
    margin: decimal(12,2) @derived(total - sum(items.cost))
    siblings: int @lookup(customer, order_count)
  Item:
    id: int @primary @auto
    order: ->Order
    price: decimal(8,2) @range(1..100)
    cost: decimal(8,2) @internal @range(1..1)
rules:
  - "count(Customer.orders) in 2..8"
"#;

fn list_len(row: &Row, field: &str) -> usize {
    match &row[field] {
        Value::List(items) => items.len(),
        other => panic!("{field}: expected a list, got {other:?}"),
    }
}

fn number(row: &Row, field: &str) -> f64 {
    text(row, field).parse().expect("a number")
}

#[test]
fn test_reverse_collections_and_their_readers_are_filled() {
    let (ds, warnings) = generate(SHOP, 42);
    assert!(warnings.is_empty(), "{warnings:?}");

    let mut totals: HashMap<i64, f64> = HashMap::new();
    for item in rows(&ds, "Item") {
        *totals.entry(int(item, "order")).or_default() += number(item, "price");
        assert!(!item.contains_key("cost"));
    }
    let mut spent: HashMap<String, (i64, f64)> = HashMap::new();
    for order in rows(&ds, "Order") {
        let total = totals[&int(order, "id")];
        assert!(matches!(order["total"], Value::String(_)));
        assert!((number(order, "total") - total).abs() < 1e-6);
        let items = list_len(order, "items");
        assert!((1..=5).contains(&items));
        assert!((number(order, "margin") - (total - items as f64)).abs() < 1e-6);
        let customer = spent.entry(text(order, "customer")).or_default();
        customer.0 += 1;
        customer.1 += total;
    }
    for (n, customer) in rows(&ds, "Customer").iter().enumerate() {
        let (orders, sum) = spent[&text(customer, "id")];
        assert_eq!(list_len(customer, "orders") as i64, orders);
        assert_eq!(int(customer, "order_count"), orders);
        assert_eq!(text(customer, "tag"), format!("{}/{orders}", n + 1));
        assert!((2..=8).contains(&orders));
        assert!((number(customer, "spent") - sum).abs() < 1e-6);
        let tier = if sum > 700.0 { "high" } else { "low" };
        assert_eq!(text(customer, "tier"), tier);
    }
    for order in rows(&ds, "Order") {
        let orders = spent[&text(order, "customer")].0;
        assert_eq!(int(order, "siblings"), orders);
    }
}

#[test]
fn test_counts_that_the_volumes_rule_out_are_reported() {
    let yaml = SHOP.replace("Order: 100", "Order: 21");
    let (result, warnings) = try_generate(&yaml, 42, GenerateOptions::default());
    let err = result.unwrap_err().to_string();
    assert!(err.contains("'count(Customer.orders) in 2..8'"), "{err}");
    assert!(err.contains("@count"), "{err}");
    assert!(
        warnings
            .iter()
            .any(|w| w.starts_with("Customer.orders: 10 of 20")),
        "{warnings:?}"
    );

    let warned = yaml.replace("in 2..8", "in 2..8 @warn");
    let (_, warnings) = generate(&warned, 42);
    assert!(
        warnings.iter().any(|w| w.contains("in 2..8' violated")),
        "{warnings:?}"
    );
}

#[test]
fn test_self_referential_collections_hold_the_children() {
    let yaml = r#"
domain: t
volume: {Node: 40}
entities:
  Node:
    id: int @primary @auto
    parent: "->self? @null_rate(0.2)"
    children: "[Node]"
    child_count: int @derived(count(children))
"#;
    let (ds, _) = generate(yaml, 42);
    let nodes = rows(&ds, "Node");
    let with_parent = nodes.iter().filter(|r| !r["parent"].is_null()).count();
    let children: i64 = nodes.iter().map(|r| int(r, "child_count")).sum();
    assert!(with_parent > 0);
    assert_eq!(children as usize, with_parent);
}

#[test]
fn test_fields_that_cannot_wait_for_a_collection_are_errors() {
    let fail = |from: &str, to: &str| {
        let yaml = SHOP.replace(from, to);
        assert_ne!(yaml, SHOP);
        let (result, _) = try_generate(&yaml, 1, GenerateOptions::default());
        result.unwrap_err().to_string()
    };
    let err = fail(
        "price: decimal(8,2) @range(1..100)",
        "price: decimal(8,2) @derived(order.total)",
    );
    assert!(
        err.contains("Order.total -> Item.price -> Order.total"),
        "{err}"
    );
    let err = fail("@derived(count(orders))", "@derived(count(orders)) @unique");
    assert!(err.contains("@unique is not supported"), "{err}");
    let err = fail("[Order] @count(2..8)", "[Order] @null_rate(0.5)");
    assert!(err.contains("only @count"), "{err}");
}

#[test]
fn test_dirty_data_does_not_reach_values_computed_from_collections() {
    let yaml = SHOP.replace(
        "price: decimal(8,2) @range(1..100)",
        "price: decimal(8,2) @range(1..100) @dirty(null)",
    );
    assert_ne!(yaml, SHOP);
    let (dirty, _) = generate(&yaml, 42);
    let (clean, _) = generate(SHOP, 42);
    assert!(rows(&dirty, "Item").iter().any(|r| r["price"].is_null()));
    assert_eq!(rows(&dirty, "Order"), rows(&clean, "Order"));
}

#[test]
fn test_soft_delete_and_versioned_add_their_columns() {
    let yaml = r#"
domain: t
volume: {A: 300, B: 300, C: 5}
entities:
  A:
    _meta: "@timestamps @soft_delete @versioned"
    id: int @primary @auto
    gone: bool @derived(deleted_at != null)
    name: string @len(5..9)
  B:
    _meta: "@soft_delete"
    id: int @primary @auto
    first_seen: date @range(2025-01-01..2025-06-30)
    created_at: datetime @after(first_seen, 1..90)
  C:
    _meta: "@soft_delete @versioned"
    id: int @primary @auto
    deleted_at: date
    version: string @values(v1)
"#;
    let (ds, warnings) = generate(yaml, 42);
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(ds.entities["A"]
        .columns
        .ends_with(&["deleted_at".into(), "version".into()]));
    for entity in ["A", "B"] {
        let deleted: Vec<&Row> = rows(&ds, entity)
            .iter()
            .filter(|r| !r["deleted_at"].is_null())
            .collect();
        assert!((10..=60).contains(&deleted.len()), "{}", deleted.len());
        for row in deleted {
            assert!(matches!(row["deleted_at"], Value::DateTime(_)));
            assert!(text(row, "deleted_at").as_str() >= &text(row, "created_at")[..19]);
        }
    }
    for row in rows(&ds, "A") {
        assert_eq!(int(row, "version"), 1);
        assert_eq!(row["gone"], Value::Bool(!row["deleted_at"].is_null()));
    }
    for row in rows(&ds, "C") {
        assert!(matches!(row["deleted_at"], Value::Date(_)));
        assert_eq!(text(row, "version"), "v1");
    }

    let plain = yaml.replace(" @soft_delete @versioned", "");
    let (without, _) = generate(&plain, 42);
    let names = |ds| -> Vec<String> { rows(ds, "A").iter().map(|r| text(r, "name")).collect() };
    assert_eq!(names(&ds), names(&without));
}

#[test]
fn test_fields_of_reusable_types_read_their_siblings() {
    let yaml = r#"
domain: t
volume: {A: 40}
types:
  Range:
    span: int @derived(hi - lo)
    lo: int @range(1..100)
    hi: int @range(1..100) @min(lo)
  Person:
    age_label:
      type: string
      compute:
        - when: score >= 5
          value: '"high"'
        - else: '"low"'
    label: string @map(kind, a=Alpha, b=Beta)
    kind: enum(a, b)
    nick: string? @null_rate(0.5)
    shown_name:
      type: string
      default_chain: [nick, first]
    email: email @from(first, last)
    first: person.first
    last: person.last
    score: int @internal @range(1..9)
    range: Range
    total: int @derived(score + range.span)
    joined: date @range(2020-01-01..2024-01-01)
    left: date @after(joined, 1..5)
entities:
  A:
    id: int @primary @auto
    one: Person
    many: "[Person] @count(2)"
    span: int @derived(one.range.span)
"#;
    let (ds, warnings) = generate(yaml, 42);
    assert!(warnings.is_empty(), "{warnings:?}");
    let as_row = |v: &Value| -> Row {
        let Value::Map(pairs) = v else {
            panic!("expected a map, got {v:?}")
        };
        pairs.iter().cloned().collect()
    };
    for row in rows(&ds, "A") {
        let Value::List(many) = &row["many"] else {
            panic!("expected a list")
        };
        for person in many.iter().chain([&row["one"]]).map(as_row) {
            let range = as_row(&person["range"]);
            let span = int(&range, "hi") - int(&range, "lo");
            assert!(span >= 0);
            assert_eq!(int(&range, "span"), span);
            assert!(!person.contains_key("score"));
            let score = int(&person, "total") - span;
            let label = if score >= 5 { "high" } else { "low" };
            assert_eq!(text(&person, "age_label"), label);
            let kind = text(&person, "kind");
            assert_eq!(
                text(&person, "label"),
                if kind == "a" { "Alpha" } else { "Beta" }
            );
            let name = if person["nick"].is_null() {
                "first"
            } else {
                "nick"
            };
            assert_eq!(person["shown_name"].as_str(), person[name].as_str());
            assert!((1..=5).contains(&days_between(&person, "joined", "left")));
            let first = text(&person, "first").to_lowercase();
            assert!(
                text(&person, "email").starts_with(&first[..1]),
                "{person:?}"
            );
        }
        let range = as_row(&as_row(&row["one"])["range"]);
        assert_eq!(int(row, "span"), int(&range, "span"));
    }
}

#[test]
fn test_reusable_types_cannot_read_collections() {
    let yaml = SHOP
        .replace(
            "entities:",
            "types:\n  Note:\n    order: ->Order\n    n: int @lookup(order, total)\nentities:",
        )
        .replace("  Item:\n", "  Item:\n    note: Note\n");
    let (result, _) = try_generate(&yaml, 42, GenerateOptions::default());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("Note.n") && err.contains("Order.total"),
        "{err}"
    );
}

#[test]
fn test_columns_set_by_a_rule_start_at_their_default() {
    let yaml = r#"
domain: t
volume: {Claim: 30, Line: 90}
entities:
  Claim:
    id: int @primary @auto
    mixed: int @default(0)
    other: int @default(0)
    after: int
  Line:
    id: int @primary @auto
    claim: ->Claim
    currency: enum(EUR, USD) @dist(90, 10)
rules:
  - cross_row:
      entity: Line
      group_by: claim
      check: max(currency) == min(currency)
      on_violation:
        set:
          Claim.mixed: "1"
"#;
    let (ds, warnings) = generate(yaml, 42);
    let mut currencies: HashMap<i64, Vec<String>> = HashMap::new();
    for line in rows(&ds, "Line") {
        let of_claim = currencies.entry(int(line, "claim")).or_default();
        of_claim.push(text(line, "currency"));
    }
    let mut violations = 0;
    for claim in rows(&ds, "Claim") {
        let seen = currencies.get(&int(claim, "id"));
        let mixed = seen.is_some_and(|c| c.iter().any(|v| v != &c[0]));
        assert_eq!(int(claim, "mixed"), i64::from(mixed));
        violations += usize::from(mixed);
    }
    assert!((1..30).contains(&violations), "{violations}");
    assert!(warnings[0].contains(&format!("({violations} group(s))")));

    let (plain, _) = generate(yaml.split("rules:").next().unwrap(), 42);
    for (a, b) in rows(&ds, "Claim").iter().zip(rows(&plain, "Claim")) {
        assert_eq!(int(a, "other"), int(b, "other"));
        assert_eq!(int(a, "after"), int(b, "after"));
    }
}

#[test]
fn test_inferred_volume_follows_the_count_of_the_owner() {
    let yaml = SHOP.replace("Order: 100, Item: 300", "Order: ~, Item: ~");
    let (ds, warnings) = generate(&yaml, 42);
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(rows(&ds, "Order").len(), 20 * 5);
    assert_eq!(rows(&ds, "Item").len(), 100 * 3);

    let opts = GenerateOptions {
        volumes: IndexMap::from([("Customer".to_string(), 2)]),
        ..Default::default()
    };
    let (result, _) = try_generate(&yaml, 42, opts);
    assert_eq!(rows(&result.unwrap(), "Item").len(), 30);
}

#[test]
fn test_correlations_apply_to_the_declaring_field_only() {
    let with = |decorator: &str| {
        format!(
            r#"
domain: t
volume: {{A: 50}}
types:
  Part:
    lo: int @range(1..9)
    level: int @range(100..200) @min(lo)
    base: int @range(1..9)
entities:
  A:
    id: int @primary @auto
    part: Part
    base: int @range(1..1000)
    level: "int @range(1..50) {decorator}"
"#
        )
    };
    let (ds, _) = generate(&with("@correlated(base, r=0.9)"), 42);
    let (plain, _) = generate(&with(""), 42);
    let parts = |ds| -> Vec<Value> { rows(ds, "A").iter().map(|r| r["part"].clone()).collect() };
    assert_eq!(parts(&ds), parts(&plain));
}

#[test]
fn test_counts_hold_next_to_rules_that_reject_most_rows() {
    let yaml = r#"
domain: t
volume: {Team: 10, User: 100, Task: 50}
entities:
  Team:
    id: int @primary @auto
    tasks: "[Task] @count(5)"
  User:
    id: int @primary @auto
    team: ->Team @coverage(all)
  Task:
    id: int @primary @auto
    team: ->Team
    user: ->User
rules:
  - "Task.user.team == Task.team @strict"
"#;
    for seed in 1..=5 {
        let (ds, warnings) = generate(yaml, seed);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(rows(&ds, "Team").iter().all(|r| list_len(r, "tasks") == 5));
    }
}

#[test]
fn test_date_windows_stay_inside_the_bounds_of_the_field() {
    let yaml = r#"
domain: t
volume: {E: 200}
entities:
  E:
    id: int @primary @auto
    a: date @range(2024-01-01..2024-12-31)
    after: date @range(2024-03-01..2024-10-31) @after(a)
    before: date @range(2024-03-01..2024-10-31) @before(a, 0..60)
    within: datetime @range(2024-03-01..2024-10-31) @within(20d, a)
    literal: date @after(a, 1..90) @min("2024-03-01") @emax("2024-10-31")
    sibling: datetime @after(a, 0..40) @max(cap)
    cap: date @after(a, 0..40)
"#;
    let (ds, warnings) = generate(yaml, 42);
    let day = |s: &str| NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap();
    let (first, last) = (day("2024-03-01"), day("2024-10-31"));
    for row in rows(&ds, "E") {
        let a = date(row, "a");
        for (name, lo, hi) in [
            ("after", 0, 366),
            ("before", -60, 0),
            ("within", -20, 20),
            ("literal", 1, 90),
        ] {
            let d = date(row, name);
            assert!((first..=last).contains(&d), "{name}: {d}");
            assert!(name != "literal" || d < last);
            assert!((lo..=hi).contains(&(d - a).num_days()), "{name}: {d}, {a}");
        }
        assert!(date(row, "sibling") <= date(row, "cap"));
        assert!(date(row, "sibling") >= a);
    }
    assert_eq!(warnings, Vec::<String>::new());
}

#[test]
fn test_sibling_bounds_hold_together_with_the_other_constraints() {
    let yaml = r#"
domain: t
volume: {E: 300}
entities:
  E:
    lo: int @range(30..60)
    a: int @range(0..50) @min(lo)
    b: int @multiple_of(2.5) @min(lo) @range(0..200)
    c: float @multiple_of(0.1) @min(lo) @range(0..200)
    big: decimal(28,10) @range(1000000000..2000000000)
    exact: decimal(28,10) @range(0..3000000000) @min(big) @max(big)
    small: int(8) @min(wide)
    wide: int @range(100..200)
"#;
    let (ds, warnings) = generate(yaml, 42);
    let mut kept = 0;
    let mut wide = 0;
    for row in rows(&ds, "E") {
        let (lo, a) = (int(row, "lo"), int(row, "a"));
        assert!((0..=50).contains(&a));
        assert_eq!(a >= lo, lo <= 50, "a {a}, lo {lo}");
        kept += usize::from(lo > 50);
        assert!(int(row, "b") >= lo && int(row, "b") % 5 == 0);
        let c = text(row, "c");
        assert!(c.split_once('.').is_none_or(|(_, d)| d.len() == 1), "{c}");
        assert!(row["c"].as_f64().unwrap() >= lo as f64);
        assert_eq!(row["exact"], row["big"], "decimal siblings are exact");
        assert!(int(row, "small") <= 127);
        wide += usize::from(int(row, "wide") > 127);
    }
    let reported = |name: &str, count: usize| {
        warnings
            .iter()
            .any(|w| w.contains(name) && w.ends_with(&format!("({count} row(s))")))
    };
    assert!(kept > 0 && reported("E.a:", kept), "{kept}: {warnings:?}");
    assert!(
        wide > 0 && reported("E.small:", wide),
        "{wide}: {warnings:?}"
    );
}

#[test]
fn test_values_set_from_siblings_have_the_declared_type() {
    let yaml = r#"
domain: t
volume: {P: 4, A: 60}
enums:
  Colour: [red, blue]
types:
  T:
    x: int @range(1..3)
    y: int @map(x, 1=10, 2=20, 3=30)
entities:
  P:
    id: int @primary @auto
    f: float @range(0..100)
  A:
    id: int @primary @auto
    p: ->P
    n: int @range(1..3)
    int: int @map(n, 1=10, default=0)
    flag: bool @map(n, 1=true, default=false)
    price: decimal(6,2) @map(n, 1=1.5, default=0)
    colour: Colour @map(n, 1=blue, default=red)
    rounded: int @lookup(p, f)
    parent: string @derived(p)
    capped: int @derived(n * 10) @range(0..15)
    phone: phone @derived(n)
    t: T
"#;
    let (ds, warnings) = generate(yaml, 42);
    assert!(warnings.is_empty(), "{warnings:?}");
    for row in rows(&ds, "A") {
        let first = int(row, "n") == 1;
        assert_eq!(int(row, "int"), if first { 10 } else { 0 });
        assert_eq!(row["flag"], Value::Bool(first));
        assert!(matches!(&row["price"], Value::Decimal(d) if d.scale() == 2));
        assert_eq!(text(row, "colour"), if first { "blue" } else { "red" });
        assert!(matches!(row["rounded"], Value::Int(_)));
        assert_eq!(row["parent"], Value::String(text(row, "p")));
        assert!(int(row, "capped") <= 15);
        assert!(matches!(row["phone"], Value::String(_)));
        let Value::Map(t) = &row["t"] else { panic!() };
        assert!(t.iter().all(|(_, v)| matches!(v, Value::Int(_))), "{t:?}");
    }

    let undeclared = yaml.replace("default=red", "default=purple");
    let (result, _) = try_generate(&undeclared, 42, GenerateOptions::default());
    let message = result.unwrap_err().to_string();
    assert!(
        message.contains("A.colour") && message.contains("'purple'"),
        "{message}"
    );
}

#[test]
fn test_field_that_maps_itself_is_translated_once() {
    let yaml = r#"
domain: t
volume: {A: 60}
entities:
  A:
    id: int @primary @auto
    step: string @values(a) @map(step, a=b, b=c)
    trigger: int @derived(id) @dependent_required(late)
    late: int? @null_rate(0.5)
"#;
    let (ds, _) = generate(yaml, 42);
    assert!(rows(&ds, "A").iter().all(|r| text(r, "step") == "b"));
}

#[test]
fn test_lookup_through_a_to_many_reference_needs_a_list_type() {
    let schema = |ty: &str| {
        format!(
            r#"
domain: t
volume: {{P: 3, A: 5}}
entities:
  P:
    id: int @primary @auto
    n: string @values(a, b)
  A:
    id: int @primary @auto
    ps: "<->P @count(1..2)"
    names: "{ty} @lookup(ps, n)"
"#
        )
    };
    for ty in ["[string]", "json"] {
        let (ds, _) = generate(&schema(ty), 42);
        let lists = rows(&ds, "A")
            .iter()
            .all(|r| matches!(r["names"], Value::List(_)));
        assert!(lists, "{ty}");
    }
    let scalar = YamlParser.parse(&schema("string")).unwrap();
    let error = validate_document(&scalar, None).unwrap_err().to_string();
    assert!(error.contains("names needs a list type"), "{error}");
}

#[test]
fn test_coverage_offers_a_rejected_parent_to_few_rows() {
    let yaml = |rows: usize| {
        format!(
            r#"
domain: t
volume: {{U: 20, P: {rows}}}
entities:
  U:
    id: int @primary @auto
  P:
    id: int @primary @auto
    u: ->U @coverage(all)
rules:
  - P.u != 7 @strict
"#
        )
    };
    for (seed, volume) in (0..20).map(|s| (s, 20)).chain([(1, 200), (2, 15)]) {
        let (ds, warnings) = generate(&yaml(volume), seed);
        let covered: std::collections::HashSet<i64> =
            rows(&ds, "P").iter().map(|r| int(r, "u")).collect();
        assert_eq!(covered.len(), volume.min(19), "seed {seed}");
        let expected = if volume < 20 {
            "with only 15 non-null host rows"
        } else {
            "covers only 19 of 20 U rows"
        };
        assert!(
            warnings.len() == 1 && warnings[0].contains(expected),
            "{warnings:?}"
        );
    }
}

#[test]
fn test_row_that_leaves_the_plan_takes_the_place_of_its_parent() {
    for steering in ["@unique @coverage(all)", "@unique"] {
        let yaml = format!(
            r#"
domain: t
volume: {{U: 10, P: 8}}
entities:
  U:
    id: int @primary @auto
    cap: int @range(1..100)
    ps: "[P] @count(0..1)"
  P:
    id: int @primary @auto
    amt: int @range(1..100)
    u: ->U {steering}
rules:
  - P.amt <= P.u.cap @strict
"#
        );
        for seed in 0..60 {
            let (result, _) = try_generate(&yaml, seed, GenerateOptions::default());
            let ds = result.unwrap_or_else(|e| panic!("{steering}, seed {seed}: {e}"));
            let parents: std::collections::HashSet<i64> =
                rows(&ds, "P").iter().map(|r| int(r, "u")).collect();
            assert_eq!(parents.len(), 8, "{steering}, seed {seed}");
        }
    }
}

#[test]
fn test_planned_parents_are_exchanged_for_rules_on_what_is_computed_from_them() {
    let plans = [
        ("@unique", "", 500, 260),
        ("@coverage(all)", "", 300, 600),
        ("", "ts: \"[T] @count(0..3)\"", 300, 400),
    ];
    for (steering, collection, parents, volume) in plans {
        let yaml = format!(
            r#"
domain: t
volume: {{P: {parents}, T: {volume}}}
entities:
  P:
    id: int @primary @auto
    size: int @derived(id % 100 + 1)
    {collection}
  T:
    id: int @primary @auto
    p: "->P {steering}"
    need: int @lookup(p, size)
    have: int @range(1..60)
rules:
  - T.need <= T.have @strict
"#
        );
        for seed in 0..5 {
            let (result, _) = try_generate(&yaml, seed, GenerateOptions::default());
            let ds = result.unwrap_or_else(|e| panic!("{steering}{collection}: {e}"));
            let used: std::collections::HashSet<i64> =
                rows(&ds, "T").iter().map(|r| int(r, "p")).collect();
            match steering {
                "@unique" => assert_eq!(used.len(), volume, "seed {seed}"),
                // 60 of 100 parents fit some rows, the last ones hardly any.
                "@coverage(all)" => assert!(used.len() >= 178, "seed {seed}: {}", used.len()),
                _ => {}
            }
        }
    }
}

#[test]
fn test_rejected_parents_do_not_make_unique_references_null() {
    let yaml = r#"
domain: t
volume: {P: 1000, T: 600}
entities:
  P:
    id: int @primary @auto
    is_open: int @derived(id % 5)
  T:
    id: int @primary @auto
    p: "->P? @unique @null_rate(0.3)"
rules:
  - T.p == null or T.p.is_open != 0 @strict
"#;
    // A fifth of the parents is rejected: 0.3 / (0.3 + 0.7 * 0.8), and a bit more at the end.
    let nulls: usize = (0..10)
        .map(|seed| {
            let (ds, _) = generate(yaml, seed);
            rows(&ds, "T").iter().filter(|r| r["p"].is_null()).count()
        })
        .sum();
    let share = nulls as f64 / 6000.0;
    assert!((0.32..0.39).contains(&share), "{share}");
}

#[test]
fn test_a_row_gets_a_null_where_no_value_is_left_for_it() {
    // Eight pairs have no null, so the other rows need one. A note rules out a null for `c`.
    let fields = [
        "p: \"->P? @null_rate(0.02)\"\n    c: enum(x, y)",
        "note: string? @dependent_required(c)\n    p: ->P\n    c: \"enum(x, y)? @null_rate(0.1)\"",
    ];
    for fields in fields {
        let yaml = format!(
            r#"
domain: t
volume: {{P: 4, T: 40}}
entities:
  P:
    id: int @primary @auto
  T:
    id: int @primary @auto
    {fields}
rules:
  - unique(T.p, T.c) @strict
"#
        );
        for seed in 0..10 {
            let (result, _) = try_generate(&yaml, seed, GenerateOptions::default());
            let ds = result.unwrap_or_else(|e| panic!("seed {seed}: {e}\n{fields}"));
            let full = rows(&ds, "T")
                .iter()
                .filter(|r| !r["p"].is_null() && !r["c"].is_null());
            assert!(full.count() <= 8, "seed {seed}");
        }
    }
}

#[test]
fn test_empty_windows_do_not_use_up_the_retries_of_soft_rules() {
    let yaml = r#"
domain: t
volume: {E: 1000}
entities:
  E:
    a: int @range(0..100)
    b: int @range(0..100)
    start: date @range(2020-01-01..2020-12-31)
    end: date @range(2020-01-01..2020-03-01) @after(start)
rules:
  - E.a <= E.b @probability(1.0)
"#;
    for seed in 0..5 {
        let (ds, _) = generate(yaml, seed);
        let rows = rows(&ds, "E").iter();
        let broken = rows.filter(|r| int(r, "a") > int(r, "b")).count();
        assert!(broken <= 3, "seed {seed}: {broken}");
    }
}

#[test]
fn test_the_row_with_the_fewest_broken_soft_rules_is_kept() {
    let yaml = r#"
domain: t
volume: {E: 1000}
entities:
  E:
    a: int @range(1..10)
    b: int @range(1..10)
    c: int @range(1..10)
rules:
  - E.a == 1 @probability(1.0)
  - E.b == 1 @probability(1.0)
  - E.c == 1 @probability(1.0)
"#;
    let (ds, _) = generate(yaml, 1);
    let is_better = |r: &&_| ["a", "b", "c"].iter().any(|name| int(r, name) == 1);
    // One of the first eleven draws has a one almost always; a single draw in 27 % of the rows.
    let better = rows(&ds, "E").iter().filter(is_better).count();
    assert!(better >= 950, "{better}");
}

#[test]
fn test_strict_rules_across_references_hold_among_many_parents() {
    let yaml = r#"
domain: t
volume: {Org: 200, User: 600, Project: 300, Task: 400}
entities:
  Org:
    id: uuid @primary
    projects: "[Project] @count(1..2)"
    users: "[User] @count(1..6)"
  User:
    id: uuid @primary
    org: ->Org
  Project:
    id: uuid @primary
    org: ->Org
    min: int @range(1..500)
    tasks: "[Task] @count(1..2)"
  Task:
    id: uuid @primary
    project: ->Project
    title: string
    assignee: ->User?
    reporter: ->User
    size: int @range(1..1000)
    org: string @lookup(project, org)
rules:
  - Task.assignee == null or Task.assignee.org == Task.project.org @strict
  - Task.project.org == Task.reporter.org @strict
  - Task.size >= Task.project.min @strict
"#;
    let find = |ds: &GeneratedDataSet, entity: &str| -> HashMap<String, Row> {
        rows(ds, entity)
            .iter()
            .map(|r| (text(r, "id"), r.clone()))
            .collect()
    };
    for seed in 0..5 {
        let (result, warnings) = try_generate(yaml, seed, GenerateOptions::default());
        let ds = result.unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        assert!(warnings.is_empty(), "the counts hold too: {warnings:?}");
        let (users, projects) = (find(&ds, "User"), find(&ds, "Project"));
        for task in rows(&ds, "Task") {
            let project = &projects[&text(task, "project")];
            assert_eq!(text(task, "org"), text(project, "org"));
            assert_eq!(users[&text(task, "reporter")]["org"], project["org"]);
            if !task["assignee"].is_null() {
                assert_eq!(users[&text(task, "assignee")]["org"], project["org"]);
            }
            assert!(int(task, "size") >= int(project, "min"));
        }
        let assigned = rows(&ds, "Task")
            .iter()
            .filter(|t| !t["assignee"].is_null());
        assert!(assigned.count() > 200, "a null is the last resort");
    }
}

#[test]
fn test_unsatisfiable_rule_names_the_row_and_the_attempts() {
    let yaml = r#"
domain: t
volume: {E: 3}
entities:
  E:
    id: int @primary @auto
    n: int @range(1..5)
    words: "[int] @count(3000)"
rules:
  - E.id < 3 or E.n > 10 @strict
"#;
    let (result, _) = try_generate(yaml, 1, GenerateOptions::default());
    let error = result.unwrap_err().to_string();
    for part in ["E.id < 3 or E.n > 10", "row 3", "1001 attempts"] {
        assert!(error.contains(part), "{error}");
    }
}

#[test]
fn test_numbers_inside_types_have_no_gaps_after_retries() {
    let yaml = r#"
domain: t
volume: {E: 40}
types:
  Label:
    code: string @pattern("L-{seq}")
entities:
  E:
    id: int @primary @auto
    label: Label
    n: int @range(1..10)
rules:
  - E.n > 5 @strict
"#;
    let (ds, _) = generate(yaml, 1);
    for (i, row) in rows(&ds, "E").iter().enumerate() {
        let expected = Value::Map(vec![("code".into(), Value::String(format!("L-{}", i + 1)))]);
        assert_eq!(row["label"], expected);
    }
}

#[test]
fn test_unused_collection_changes_nothing_else() {
    let yaml = |posts: &str| {
        format!(
            r#"
domain: t
volume: {{U: 40, P: 80}}
entities:
  U:
{posts}
    alt: string @pattern("ALT-{{0000}}") @unique
    joined: date @range(2020-01-01..2024-01-01) @render(text)
    secret: int @internal
  P:
    id: int @primary @auto
    u: ->U.alt
    v: ->U @internal
    since: date @lookup(u, joined)
"#
        )
    };
    let options = GenerateOptions {
        dirty_rate: Some(1.0),
        ..Default::default()
    };
    let (plain, plain_notes) = try_generate(&yaml(""), 1, options.clone());
    let (listed, listed_notes) = try_generate(&yaml("    posts: \"[P]\""), 1, options);
    let (plain, mut listed) = (plain.unwrap(), listed.unwrap());
    let keys: Vec<Value> = rows(&listed, "U")
        .iter()
        .map(|r| r["alt"].clone())
        .collect();
    for row in rows(&listed, "P") {
        assert!(keys.contains(row["u"].unwrap_ref()), "{row:?}");
    }
    for row in &mut listed.entities["U"].rows {
        assert!(row.shift_remove("posts").is_some());
    }
    for entity in ["U", "P"] {
        assert_eq!(rows(&plain, entity), rows(&listed, entity));
    }
    assert_eq!(plain_notes, listed_notes);
}

#[test]
fn test_fields_read_through_a_collection_are_computed_from_clean_values() {
    let yaml = r#"
domain: t
volume: {U: 10, P: 60}
entities:
  U:
    id: int @primary @auto
    posts: "[P]"
    total: int @derived(sum(posts.amt))
    label: string @derived(concat(total, "-", first)) @dirty(rate=1.0, case)
    first: string @pattern("{aaa}")
  P:
    id: int @primary @auto
    u: ->U
    amt: int @range(1..9) @dirty(rate=0.5, null)
rules:
  - U.total <= sum(U.posts.amt) @strict
"#;
    let (ds, _) = generate(yaml, 1);
    let missing = rows(&ds, "P").iter().filter(|r| r["amt"].is_null()).count();
    assert!(missing > 10);
    let shown: i64 = rows(&ds, "P")
        .iter()
        .filter_map(|r| r["amt"].as_i64())
        .sum();
    let total: i64 = rows(&ds, "U").iter().map(|r| int(r, "total")).sum();
    assert!(
        total > shown,
        "{total} includes the {missing} amounts that are missing"
    );
    let changed =
        |r: &&Row| text(r, "label") != format!("{}-{}", int(r, "total"), text(r, "first"));
    assert!(rows(&ds, "U").iter().filter(changed).count() > 3);
}

#[test]
fn test_rendered_fields_are_read_with_their_type() {
    let yaml = r#"
domain: t
volume: {Product: 20, Line: 60}
entities:
  Product:
    id: int @primary @auto
    price: decimal(6,2) @range(10..90) @render(text)
    code: float @range(0..1) @unique @render(text)
  Line:
    id: int @primary @auto
    product: ->Product
    cost: decimal(8,2) @derived(product.price * 2)
rules:
  - Product.price < 50 @strict
  - Line.cost <= Line.product.price + 40 @strict
"#;
    let (ds, _) = generate(yaml, 1);
    let price = |row: &Row| -> f64 { text(row, "price").parse().unwrap() };
    for row in rows(&ds, "Product") {
        assert!(price(row) < 50.0);
    }
    for row in rows(&ds, "Line") {
        let parent = &rows(&ds, "Product")[int(row, "product") as usize - 1];
        let cost = row["cost"].as_f64().unwrap();
        assert!((cost - 2.0 * price(parent)).abs() < 0.001 && cost <= price(parent) + 40.0);
    }
}

#[test]
fn test_reference_to_an_entity_without_a_key_holds_its_first_declared_field() {
    let yaml = r#"
domain: t
volume: {U: 10, P: 20}
entities:
  U:
    secret: int @internal
    code: int @range(1..1000) @unique
    first: person.first
    email: email @from(first)
    _coherence:
      person: [first, email]
  P:
    id: int @primary @auto
    u: ->U
    first: string @lookup(u, first)
"#;
    let (ds, _) = generate(yaml, 1);
    for row in rows(&ds, "P") {
        let parent = rows(&ds, "U")
            .iter()
            .find(|u| int(u, "code") == int(row, "u"));
        assert_eq!(text(parent.unwrap(), "first"), text(row, "first"));
    }
}

#[test]
fn test_null_primary_key_is_an_error() {
    let yaml = r#"
domain: t
volume: {E: 30}
entities:
  E:
    n: int? @null_rate(0.2)
    key: int? @primary @derived(n)
"#;
    let (result, _) = try_generate(yaml, 1, GenerateOptions::default());
    let error = result.unwrap_err().to_string();
    assert!(
        error.contains("E.key") && error.contains("primary key of row "),
        "{error}"
    );
}

/// `P` rows grouped by `U`; groups with more than two rows violate the rule and get `set`.
fn with_set(user: &str, post: &str, set: &str, rules: &str) -> String {
    format!(
        r#"
domain: t
volume: {{U: 8, P: 20, Q: 30}}
entities:
  U:
    id: int @primary @auto
{user}
  P:
    id: int @primary @auto
    u: ->U
{post}
  Q:
    id: int @primary @auto
    u: ->U
    seen: string? @lookup(u, note)
    p: ->P
rules:
  - cross_row:
      entity: P
      group_by: u
      check: "count(id) <= 2"
      on_violation:
        set: {{{set}}}
{rules}"#
    )
}

#[test]
fn test_values_set_by_a_rule_get_the_declared_type() {
    let post = r#"
    amount: decimal(8,2) @default(0)
    code: string @default("0")
    state: enum(open, closed) @default(open)
    closed: bool @default(false)
    u2: ->U? @default(1)"#;
    let set =
        r#"P.amount: 1000.123, P.code: "7", P.state: "'closed'", P.closed: "1 == 1", P.u2: 3"#;
    let (ds, _) = generate(&with_set("    note: string", post, set, ""), 1);
    let changed: Vec<&Row> = rows(&ds, "P")
        .iter()
        .filter(|r| text(r, "state") == "closed")
        .collect();
    assert!(!changed.is_empty() && changed.len() < 20);
    for row in changed {
        assert_eq!(row["amount"], Value::Decimal("1000.12".parse().unwrap()));
        assert_eq!(row["code"], Value::String("7".into()));
        assert_eq!(row["closed"], Value::Bool(true));
        assert_eq!(row["u2"], Value::Ref("U".into(), Box::new(Value::Int(3))));
    }
    for (field, value) in [
        ("closed: bool", "'zzz'"),
        ("state: enum(open, closed)", "'lost'"),
        ("u2: ->U", "99"),
        ("n: int", "1 / 0"),
    ] {
        let name = field.split(':').next().unwrap();
        let set = format!(r#"P.{name}: "{value}""#);
        let yaml = with_set("    note: string", &format!("    {field}"), &set, "");
        let error = try_generate(&yaml, 1, GenerateOptions::default())
            .0
            .unwrap_err();
        assert!(error.to_string().contains(&format!("P.{name}")), "{error}");
    }
}

#[test]
fn test_fields_that_read_a_value_set_by_a_rule_are_computed_again() {
    let user = r#"
    flag: bool @default(false)
    name: string @pattern("{aaaa}")
    note: string @derived(concat(name, if(flag, "!", ".")))
    since: date @range(2024-01-01..2024-12-31) @default(2024-02-01)
    ps: "[P]"
    late: string @derived(concat(note, count(ps)))"#;
    let post = r#"
    big: bool @default(false) @internal
    cost: int @derived(if(big, 100, 1))
    twice: int @derived(cost * 2) @render(text)
    fixed: int @derived(cost)
    due: date @after(u.since, 1..5)
    noted: string @lookup(u, note)"#;
    let set = r#"U.flag: "1 == 1", U.since: "'2024-06-01'", P.big: "1 == 1", P.fixed: 5"#;
    let yaml = with_set(user, post, set, "");
    for dirty_rate in [None, Some(0.5)] {
        let options = GenerateOptions {
            dirty_rate,
            ..Default::default()
        };
        let ds = try_generate(&yaml, 1, options).0.unwrap();
        let mut flagged = 0;
        for user in rows(&ds, "U") {
            let is_flagged = user["flag"] == Value::Bool(true);
            let mark = if is_flagged { "!" } else { "." };
            let count = rows(&ds, "P")
                .iter()
                .filter(|p| int(p, "u") == int(user, "id"))
                .count();
            assert_eq!(is_flagged, count > 2);
            flagged += usize::from(is_flagged);
            if dirty_rate.is_none() {
                assert_eq!(text(user, "note"), format!("{}{mark}", text(user, "name")));
                assert_eq!(text(user, "late"), format!("{}{count}", text(user, "note")));
            }
            for post in rows(&ds, "P")
                .iter()
                .filter(|p| int(p, "u") == int(user, "id"))
            {
                assert!(post.get("big").is_none());
                let cost = if is_flagged { 100 } else { 1 };
                assert_eq!(int(post, "cost"), cost);
                assert_eq!(post["twice"], Value::String((cost * 2).to_string()));
                assert_eq!(int(post, "fixed"), if is_flagged { 5 } else { 1 });
                let days = (date(post, "due") - date(user, "since")).num_days();
                assert!((1..=5).contains(&days), "{days}");
                if dirty_rate.is_none() {
                    assert_eq!(post["noted"], user["note"]);
                }
            }
        }
        assert!(flagged > 0 && flagged < 8);
        if dirty_rate.is_none() {
            for row in rows(&ds, "Q") {
                assert_eq!(
                    row["seen"],
                    rows(&ds, "U")[int(row, "u") as usize - 1]["note"]
                );
            }
        }
    }
}

#[test]
fn test_rule_that_sets_what_must_not_change_is_an_error() {
    let fails = |post: &str, set: &str, expected: &str| {
        let yaml = with_set("    note: string", post, set, "");
        let error = try_generate(&yaml, 1, GenerateOptions::default())
            .0
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{error}");
    };
    fails("    code: string @unique", r#"P.code: "'x'""#, "is @unique");
    fails("    n: int", "P.id: 7", "Q.p refers to its rows by it");
    fails(
        "    n: int @default(0)\n    code: string @unique @derived(concat(n, \"x\"))\n    up: ->self.code?",
        "P.n: 7",
        "P.up refers to its rows by it",
    );
}

#[test]
fn test_rule_that_breaks_another_rule_is_reported() {
    let rules = "  - P.n <= P.u.cap @strict\n  - unique(P.u, P.n) @strict\n";
    let yaml = with_set(
        "    note: string\n    cap: int @range(50..60)",
        "    n: int @range(1..40)",
        "P.n: 99",
        rules,
    );
    let (_, warnings) = generate(&yaml, 1);
    let broken = |rule: &str| {
        warnings
            .iter()
            .any(|w| w.contains("no longer satisfy") && w.contains(rule))
    };
    assert!(
        broken("P.n <= P.u.cap") && broken("unique(P.u, P.n)"),
        "{warnings:?}"
    );
}

#[test]
fn test_date_windows_start_at_any_single_date() {
    let schema = |target: &str| {
        format!(
            r#"
domain: t
volume: {{O: 3, U: 5, P: 40}}
types:
  Span:
    start: date @range(2020-01-01..2020-12-31)
entities:
  O:
    id: int @primary @auto
    founded: date @range(2001-01-01..2001-12-31)
  U:
    id: int @primary @auto
    org: ->O
    ps: "[P]"
    last: date @after({target}, 1..2)
  P:
    id: int @primary @auto
    u: ->U
    span: Span
    a: date @after(u.org.founded, 1..2)
    b: date @after(span.start, 1..2)
"#
        )
    };
    let (ds, _) = generate(&schema("org.founded"), 1);
    let day = |v: &Value| NaiveDate::parse_from_str(&v.to_output_string(), "%Y-%m-%d").unwrap();
    for row in rows(&ds, "P") {
        let user = &rows(&ds, "U")[int(row, "u") as usize - 1];
        let founded = date(&rows(&ds, "O")[int(user, "org") as usize - 1], "founded");
        let Value::Map(span) = &row["span"] else {
            panic!("{row:?}")
        };
        for (start, end) in [
            (founded, date(user, "last")),
            (founded, date(row, "a")),
            (day(&span[0].1), date(row, "b")),
        ] {
            assert!((1..=2).contains(&(end - start).num_days()), "{start} {end}");
        }
    }
    let doc = YamlParser.parse(&schema("ps.a")).unwrap();
    let error = validate_document(&doc, None).unwrap_err().to_string();
    assert!(error.contains("ps holds many values"), "{error}");
}

/// `P` rows that refer to `U`, which lists them in `ps`.
fn posts_of_users(users: usize, posts: usize, user: &str, post: &str) -> String {
    format!(
        r#"
domain: t
volume: {{U: {users}, P: {posts}}}
entities:
  U:
    id: int @primary @auto
    ps: "[P]"
{user}
  P:
    id: int @primary @auto
    u: ->U
    a: int @range(1..9)
{post}
"#
    )
}

fn with_limit(yaml: &str, max_work: u64) -> Result<GeneratedDataSet, DatjitError> {
    let options = GenerateOptions {
        max_work: Some(max_work),
        ..Default::default()
    };
    try_generate(yaml, 1, options).0
}

#[test]
fn test_aggregates_shared_by_many_rows_are_computed_once() {
    let yaml = posts_of_users(
        20,
        4_000,
        "    hops: int @derived(count(ps.u.ps))\n    weight: int @derived(sum(ps.u.ps.a))\n    mean: float @derived(avg(ps.u.ps.a))",
        "    peers: int @derived(count(u.ps))\n    total: int @derived(sum(u.ps.a))\n    top: int @derived(max(u.ps.a))\n    all: int @derived(sum(P.a))",
    ) + "rules:\n  - P.a <= sum(P.u.ps.a) @strict\n";
    // About a hundred steps per row; 200 siblings per row would take a million for each field.
    let ds = with_limit(&yaml, 400_000).unwrap();
    let posts = rows(&ds, "P");
    for user in rows(&ds, "U") {
        let own: Vec<&Row> = posts
            .iter()
            .filter(|p| int(p, "u") == int(user, "id"))
            .collect();
        let total: i64 = own.iter().map(|p| int(p, "a")).sum();
        let count = own.len() as i64;
        assert_eq!(int(user, "hops"), count);
        assert_eq!(int(user, "weight"), count * total);
        let mean = user["mean"].as_f64().unwrap();
        assert!((mean - total as f64 / count as f64).abs() < 1e-9);
        for post in own {
            assert_eq!((int(post, "peers"), int(post, "total")), (count, total));
            assert_eq!(Some(int(post, "top")), posts_max(posts, int(user, "id")));
        }
    }
}

fn posts_max(posts: &[Row], user: i64) -> Option<i64> {
    let own = posts.iter().filter(|p| int(p, "u") == user);
    own.map(|p| int(p, "a")).max()
}

#[test]
fn test_aggregates_follow_the_values_that_rules_set() {
    let rule = |field: &str| {
        format!(
            "  - cross_row:\n      entity: P\n      group_by: u\n      check: \"sum(P.u.ps.a) < 0\"\n      on_violation:\n        set: {{P.{field}: 1}}\n"
        )
    };
    let post = "    share: int @derived(sum(u.ps.a))\n    b: int @derived(u.id)";
    let yaml = posts_of_users(5, 50, "    total: int @derived(sum(ps.a))", post);
    let yaml = format!("{yaml}rules:\n{}{}", rule("a"), rule("b"));
    let (ds, _) = generate(&yaml, 1);
    for user in rows(&ds, "U") {
        let own = rows(&ds, "P")
            .iter()
            .filter(|p| int(p, "u") == int(user, "id"));
        let count = own.clone().count() as i64;
        assert_eq!(int(user, "total"), count);
        assert!(own
            .clone()
            .all(|p| int(p, "share") == count && int(p, "b") == 1));
    }
}

#[test]
fn test_work_limit_stops_a_run_that_takes_too_long() {
    let entity = |rows: usize, fields: &str, rules: &str| {
        format!(
            "domain: t\nvolume: {{E: {rows}}}\nentities:\n  E:\n    id: int @primary @auto\n{fields}{rules}"
        )
    };
    let limited = [
        entity(
            1,
            "    f: \"[int] @count(200000)\"\n    n: int @range(1..5)\n",
            "rules:\n  - E.n > 10 @strict\n",
        ),
        entity(1, "    f: \"[[int] @count(1)] @count(1000000000)\"\n", ""),
        entity(1_000_000_000, "", ""),
        entity(1, "    f: string @len(100000000..100000001)\n", ""),
        entity(
            3000,
            "    n: int @range(1..100)\n",
            "rules:\n  - E.n == 7 @strict\n",
        ),
        entity(9000, "    n: int @range(1..9000) @unique\n", ""),
    ];
    for yaml in &limited {
        let error = with_limit(yaml, 100_000).unwrap_err().to_string();
        let expected = "work limit of 100000 steps exceeded while generating E; ";
        assert!(error.contains(expected), "{yaml}\n{error}");
        assert_eq!(error, with_limit(yaml, 100_000).unwrap_err().to_string());
    }
    let small = entity(1000, "    n: int @range(1..100)\n    s: string\n", "");
    let unlimited = generate(&small, 1).0;
    assert_eq!(
        rows(&with_limit(&small, 100_000).unwrap(), "E"),
        rows(&unlimited, "E")
    );
}

#[test]
fn test_unique_list_with_too_few_values_is_reported_at_once() {
    for ty in ["enum(a)] @count(20000)", "int] @range(1..3) @count(1)"] {
        let yaml =
            format!("domain: t\nvolume: {{E: 4}}\nentities:\n  E:\n    f: \"[{ty} @unique\"\n");
        let error = try_generate(&yaml, 1, GenerateOptions::default())
            .0
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("E.f: @unique needs 4 different values"),
            "{error}"
        );
    }
    let fits = "domain: t\nvolume: {E: 4}\nentities:\n  E:\n    f: \"[bool] @count(2) @unique\"\n";
    assert_eq!(rows(&generate(fits, 1).0, "E").len(), 4);
}

#[test]
fn test_lists_read_through_references_hold_nulls_only_if_declared() {
    let yaml = r#"
domain: t
volume: {P: 40, U: 10, C: 60}
entities:
  P:
    id: int @primary @auto
    x: "int? @null_rate(0.5)"
  U:
    id: int @primary @auto
    some: "->[P] @count(6)"
    seen: "[int] @lookup(some, x)"
    all: "[int?] @lookup(some, x)"
    sums: "[int] @derived(some.x)"
    raw: "[int?] @derived(some.x)"
    cs: "[C]"
    late: "[int] @derived(cs.y)"
  C:
    id: int @primary @auto
    u: ->U
    y: "int? @null_rate(0.5)"
"#;
    let (ds, _) = generate(yaml, 1);
    let list = |row: &Row, field: &str| match &row[field] {
        Value::List(items) => items.clone(),
        other => panic!("{field} is {other:?}"),
    };
    let mut skipped = 0;
    for user in rows(&ds, "U") {
        let all = list(user, "all");
        assert_eq!((all.len(), &all), (6, &list(user, "raw")));
        let known: Vec<Value> = all.into_iter().filter(|v| !v.is_null()).collect();
        skipped += 6 - known.len();
        assert_eq!((&list(user, "seen"), &list(user, "sums")), (&known, &known));
        assert!(list(user, "late").iter().all(|v| !v.is_null()));
    }
    assert!(skipped > 0);
}

#[test]
fn test_references_hold_the_rendered_key() {
    let yaml = r#"
domain: t
volume: {A: 4, B: 8, C: 4}
types:
  Link:
    to: ->A.code
entities:
  A:
    id: datetime @primary @render(text)
    code: decimal(6,2) @unique @render(text)
    bs: "[B]"
  B:
    id: int @primary @auto @render(text)
    a: ->A
    many: "->[A] @count(2)"
    code: "->A.code?"
    any: ->A | ->B2
    link: Link
    copy: ->A @lookup(a, id)
  C:
    a: ->A @primary @unique
  B2:
    c: ->C
"#;
    let (ds, _) = generate(yaml, 1);
    let column = |entity: &str, field: &str| -> Vec<Value> {
        let rows = rows(&ds, entity).iter();
        rows.map(|r| r[field].unwrap_ref().clone()).collect()
    };
    let (ids, codes, bs) = (column("A", "id"), column("A", "code"), column("B", "id"));
    assert!([&ids, &codes, &bs]
        .iter()
        .all(|c| c.iter().all(|v| matches!(v, Value::String(_)))));
    let refers = |value: &Value, keys: &[Value]| keys.contains(value.unwrap_ref());
    for row in rows(&ds, "A") {
        let Value::List(items) = &row["bs"] else {
            panic!("{row:?}")
        };
        assert!(items.iter().all(|b| refers(b, &bs)));
    }
    for row in rows(&ds, "B") {
        assert!(
            refers(&row["a"], &ids) && refers(&row["copy"], &ids),
            "{row:?}"
        );
        let Value::List(items) = &row["many"] else {
            panic!("{row:?}")
        };
        assert!(items.iter().all(|a| refers(a, &ids)), "{row:?}");
        assert!(row["code"].unwrap_ref().is_null() || refers(&row["code"], &codes));
        let Value::Map(link) = &row["link"] else {
            panic!("{row:?}")
        };
        assert!(refers(&link[0].1, &codes), "{row:?}");
    }
    let keys = [ids, column("B2", "c")].concat();
    assert!(rows(&ds, "B").iter().all(|row| refers(&row["any"], &keys)));
    let shared = column("C", "a");
    assert!(rows(&ds, "B2").iter().all(|row| refers(&row["c"], &shared)));
}

#[test]
fn test_discriminator_names_the_entity_of_the_reference() {
    let yaml = r#"
domain: t
volume: {U: 4, N: 4, I: 12, P: 40}
types:
  Link:
    item: ->I
    to: (->U | ->N)? @lookup(item, any)
entities:
  U:
    id: uuid @primary
  N:
    id: int @primary @auto
  I:
    id: int @primary @auto
    any: (->U | ->N)?
    ps: "[P]"
  P:
    id: int @primary @auto
    item: ->I
    looked: (->U | ->N)? @lookup(item, any)
    copied: (->U | ->N)? @derived(item.any)
    kind: string? @derived(looked_type)
    late: (->U | ->N)? @derived(if(count(item.ps) > 0, item.any, null))
    given: (->U | ->N)?
    plain: ->U | ->N
    link: Link
rules:
  - cross_row:
      entity: P
      group_by: item
      check: "count(P.id) < 0"
      on_violation:
        set: {P.given: P.item.any, P.plain: 3}
"#;
    let (ds, _) = generate(yaml, 1);
    let mut seen = std::collections::HashSet::new();
    for row in rows(&ds, "P") {
        let item = &rows(&ds, "I")[int(row, "item") as usize - 1];
        let expected = (item["any"].unwrap_ref(), &item["any_type"]);
        seen.insert(item["any_type"].to_output_string());
        for field in ["looked", "copied", "late", "given"] {
            let kind = &row[&format!("{field}_type")];
            assert_eq!((row[field].unwrap_ref(), kind), expected, "{field} {row:?}");
        }
        assert_eq!(&row["kind"], expected.1);
        assert_eq!(
            (int(row, "plain"), text(row, "plain_type")),
            (3, "N".into())
        );
        let Value::Map(link) = &row["link"] else {
            panic!("{row:?}")
        };
        let part = |name: &str| {
            link.iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.unwrap_ref())
        };
        let item = part("item").and_then(Value::as_i64).unwrap();
        let item = &rows(&ds, "I")[item as usize - 1];
        assert_eq!(part("to"), Some(item["any"].unwrap_ref()));
        assert_eq!(part("to_type"), Some(&item["any_type"]));
    }
    assert_eq!(seen.len(), 3);

    let twice = yaml
        .replace("id: uuid", "id: int")
        .replace("P.plain: 3", "P.plain: 900");
    let error = try_generate(&twice, 1, GenerateOptions::default())
        .0
        .unwrap_err()
        .to_string();
    assert!(error.contains("900 names no row of U or N"), "{error}");
}

#[test]
fn test_field_that_a_rule_sets_gets_what_it_requires() {
    let yaml = r#"
domain: t
volume: {P: 60}
entities:
  P:
    id: int @primary @auto
    g: int @range(1..3)
    card: string? @null_rate(0.5) @dependent_required(expiry)
    expiry: date? @null_rate(0.5) @dependent_required(code)
    code: int? @range(1..9) @null_rate(0.5)
    double: int? @derived(code * 2)
rules:
  - cross_row:
      entity: P
      group_by: g
      check: "count(P.id) < 0"
      on_violation:
        set: {P.card: "'x'"}
"#;
    let (ds, _) = generate(yaml, 1);
    for row in rows(&ds, "P") {
        assert!(
            !row["card"].is_null() && !row["expiry"].is_null() && !row["code"].is_null(),
            "{row:?}"
        );
        assert_eq!(int(row, "double"), 2 * int(row, "code"));
    }
}

#[test]
fn test_sums_and_averages_of_large_values_are_exact() {
    let generate_with = |values: &str, ty: &str| {
        let yaml = format!(
            "domain: t\nvolume: {{E: 1}}\nentities:\n  E:\n    v: \"[{ty}?]\"\n    s: {ty} @derived(sum({values}))\n    a: {ty} @derived(avg({values}))\n    f: float @derived(avg({values}))\n"
        );
        let (ds, _) = generate(&yaml, 1);
        let row = rows(&ds, "E")[0].clone();
        [text(&row, "s"), text(&row, "a"), text(&row, "f")]
    };
    let check = |values: &str, ty: &str, expected: [&str; 3]| {
        assert_eq!(generate_with(values, ty), expected, "{values}");
    };
    let max = "9223372036854775807";
    check(
        &format!("[{max}, -9223372036854775800, 5]"),
        "int",
        ["12", "4", "4"],
    );
    check(
        &format!("[{max}, 1, -5]"),
        "int",
        [
            "9223372036854775803",
            "3074457345618258601",
            "3074457345618258400",
        ],
    );
    check(
        &format!("[{max}, {max}]"),
        "int",
        [max, max, "9223372036854776000"],
    );
    check(
        "[9007199254740993, null, 9007199254740993]",
        "int",
        ["18014398509481986", "9007199254740993", "9007199254740992"],
    );
    check("[1, 2]", "int", ["3", "2", "1.5"]);
}

#[test]
fn test_repair_leaves_its_plans_and_the_other_rules_when_it_has_to() {
    let schema = |volumes: &str, count: &str, coverage: &str, rules: &str| {
        format!(
            "domain: t\nvolume: {volumes}\nentities:\n  O: {{id: int @primary @auto}}\n  U: {{id: int @primary @auto, org: ->O{count}}}\n  P: {{id: int @primary @auto, org: ->O}}\n  T: {{id: int @primary @auto, p: ->P{coverage}, u: ->U}}\nrules:\n  - T.u.org == T.p.org @strict\n{rules}"
        )
    };
    // The plan of `@count` may offer only parents of organizations without a project.
    let count = schema(
        "{O: 3, U: 6, P: 3, T: 12}",
        ", ts: \"[T] @count(1..4)\"",
        "",
        "",
    );
    // Two rules that reject the row in turn.
    let pairs = schema(
        "{O: 15, U: 60, P: 30, T: 60}",
        "",
        " @coverage(all)",
        "  - unique(T.u, T.p) @strict\n",
    );
    for (yaml, seeds) in [(count, 40), (pairs, 10)] {
        for seed in 0..seeds {
            let (result, _) = try_generate(&yaml, seed, GenerateOptions::default());
            assert!(result.is_ok(), "seed {seed}: {:?}", result.err());
        }
    }
}

#[test]
fn test_repair_keeps_to_the_values_of_a_reference() {
    let yaml = |plan: &str| {
        format!(
            "domain: t\nvolume: {{U: 40, T: 100}}\nentities:\n  U: {{id: int @primary @auto, age: int @range(1..50)}}\n  T:\n    id: int @primary @auto\n    u: \"->U @values(2, 3, 5, 7, 11, 13) {plan}\"\n    age: int @range(1..50)\nrules:\n  - T.age == T.u.age @strict\n"
        )
    };
    for plan in ["", "@coverage(all)"] {
        let (ds, warnings) = generate(&yaml(plan), 1);
        assert!(warnings.is_empty(), "{warnings:?}");
        let used: std::collections::BTreeSet<i64> =
            rows(&ds, "T").iter().map(|row| int(row, "u")).collect();
        assert_eq!(used.into_iter().collect::<Vec<_>>(), [2, 3, 5, 7, 11, 13]);
    }
}

#[test]
fn test_count_shares_the_rows_among_the_listed_parents() {
    let yaml = "domain: t\nvolume: {U: 20, T: 9}\nentities:\n  U: {id: int @primary @auto, ts: \"[T] @count(2..4)\"}\n  T: {id: int @primary @auto, u: \"->U @values(4, 8, 15)\"}\n";
    let (ds, _) = generate(yaml, 1);
    let mut children: std::collections::BTreeMap<i64, usize> = Default::default();
    for row in rows(&ds, "T") {
        *children.entry(int(row, "u")).or_default() += 1;
    }
    assert_eq!(children.keys().copied().collect::<Vec<_>>(), [4, 8, 15]);
    assert!(
        children.values().all(|n| (2..=4).contains(n)),
        "{children:?}"
    );
}

#[test]
fn test_repair_chooses_null_only_where_the_field_allows_it() {
    let nulls = |decorator: &str, options: &str| {
        let yaml = format!(
            "domain: t\n{options}volume: {{U: 100, T: 100}}\nentities:\n  U: {{id: int @primary @auto, age: int @range(1..50)}}\n  T: {{id: int @primary @auto, u: \"->U? {decorator}\"}}\nrules:\n  - T.u == null or T.u.age > 45 @strict\n"
        );
        let (ds, _) = generate(&yaml, 1);
        let is_null = |row: &&Row| row["u"].is_null();
        rows(&ds, "T").iter().filter(is_null).count()
    };
    assert_eq!(nulls("@default(1)", ""), 0);
    assert_eq!(nulls("@null_rate(0)", ""), 0);
    assert_eq!(nulls("", "generation: {null_strategy: never}\n"), 0);

    let impossible = |decorator: &str| {
        let yaml = format!(
            "domain: t\nvolume: {{U: 20, T: 20}}\nentities:\n  U: {{id: int @primary @auto, age: int @range(1..50)}}\n  T: {{id: int @primary @auto, u: \"->U? {decorator}\"}}\nrules:\n  - T.u == null or T.u.age > 99 @strict\n"
        );
        try_generate(&yaml, 1, GenerateOptions::default())
            .0
            .is_err()
    };
    assert!(impossible("@default(1)"));
    assert!(impossible("@null_rate(0)"));
    assert!(!impossible(""));
}

#[test]
fn test_repair_gives_every_fitting_parent_the_same_chance() {
    let yaml = r#"
domain: t
volume: {U: 2000, T: 5000}
entities:
  U: {id: int @primary @auto, age: int @range(1..100)}
  T: {id: int @primary @auto, u: ->U}
rules:
  - T.u.age > 99 @strict
"#;
    let (ds, _) = generate(yaml, 1);
    let fitting = rows(&ds, "U").iter().filter(|u| int(u, "age") > 99).count();
    let mut children: HashMap<i64, usize> = HashMap::new();
    for row in rows(&ds, "T") {
        *children.entry(int(row, "u")).or_default() += 1;
    }
    let expected = 5000 / fitting;
    assert_eq!(children.len(), fitting);
    for (parent, n) in children {
        assert!(
            (expected / 2..expected * 2).contains(&n),
            "{parent}: {n} children, about {expected} expected"
        );
    }
}

#[test]
fn test_field_that_depends_on_a_set_value_keeps_its_row_number() {
    let yaml = r#"
domain: t
volume: {E: 4}
entities:
  E:
    id: int @primary @auto
    st: string @default("ok")
    code: string @derived(concat(st, "-", seq))
rules:
  - cross_row:
      entity: E
      check: count(st) < 2
      on_violation:
        set: {E.st: '"bad"'}
"#;
    let (ds, _) = generate(yaml, 1);
    let codes: Vec<String> = rows(&ds, "E").iter().map(|r| text(r, "code")).collect();
    assert_eq!(codes, ["bad-1", "bad-2", "bad-3", "bad-4"]);
}

#[test]
fn test_strict_rejections_do_not_use_up_the_retries_of_probability_rules() {
    let yaml = r#"
domain: t
volume: {T: 1000}
entities:
  T: {id: int @primary @auto, a: int @range(1..100), b: int @range(1..100)}
rules:
  - T.a > 95 @strict
  - T.b > 50 @probability(0.95)
"#;
    let (ds, _) = generate(yaml, 1);
    let kept = rows(&ds, "T").iter().filter(|r| int(r, "b") > 50).count();
    assert!(kept > 940, "{kept} of 1000");
}

#[test]
fn test_dirt_does_not_reach_rules_and_lookups() {
    let yaml = |dirt: &str| {
        format!(
            "domain: shop\nvolume: {{C: 20, O: 100}}\nenums: {{Tier: [free, pro, enterprise]}}\nentities:\n  C: {{id: uuid @primary, tier: Tier {dirt}}}\n  O: {{id: uuid @primary, customer: ->C, tier: \"Tier @lookup(customer, tier)\"}}\nrules:\n  - O.customer.tier != \"free\" @strict\n"
        )
    };
    let (clean, _) = generate(&yaml(""), 1);
    let (dirty, _) = generate(&yaml("@dirty(rate=0.9)"), 1);
    assert_ne!(rows(&dirty, "C"), rows(&clean, "C"));
    assert_eq!(rows(&dirty, "O"), rows(&clean, "O"));
}

#[test]
fn test_dirt_spares_every_column_that_references_hold() {
    let yaml = "domain: t\nvolume: {N: 40, M: 40}\nentities:\n  N: {name: \"string @pattern(\\\"{AAAA}\\\")\", up: ->self?, label: person.full}\n  M: {id: int @primary @auto, code: \"string @pattern(\\\"{AAAA}\\\") @dirty(rate=1)\", up: ->self.code?}\n";
    let opts = GenerateOptions {
        dirty_rate: Some(1.0),
        ..Default::default()
    };
    let (result, warnings) = try_generate(yaml, 1, opts);
    let ds = result.expect("generation succeeds");
    for (entity, key) in [("N", "name"), ("M", "code")] {
        let keys: Vec<String> = rows(&ds, entity).iter().map(|r| text(r, key)).collect();
        let parents = rows(&ds, entity).iter().filter(|r| !r["up"].is_null());
        let parents: Vec<String> = parents.map(|r| text(r, "up")).collect();
        assert!(parents.len() > 5);
        assert!(parents.iter().all(|parent| keys.contains(parent)));
    }
    let ignored = "@dirty on M.code ignored: M.up refers to its rows by it";
    assert_eq!(warnings, [ignored]);
}

#[test]
fn test_warn_rules_see_the_values_that_other_rules_set() {
    let yaml = |flag: bool| {
        format!(
            "domain: d\nvolume: {{A: 6}}\nentities:\n  A: {{id: int @primary @auto, flag: bool @default(false)}}\nrules:\n  - A.flag == {flag} @warn\n  - cross_row: {{entity: A, check: count(id) < 5, on_violation: {{set: {{A.flag: true}}}}}}\n"
        )
    };
    let violated = |flag: bool| {
        let (_, warnings) = generate(&yaml(flag), 1);
        warnings.iter().any(|w| w.starts_with("entity 'A': rule"))
    };
    assert!(violated(false));
    assert!(!violated(true));
}

#[test]
fn test_required_lookup_gets_a_reference_to_follow() {
    let yaml = |f: &str| {
        format!(
            "domain: d\nvolume: {{U: 3, O: 40}}\nentities:\n  U: {{id: int @primary @auto, f: {f}}}\n  O: {{trig: \"string? @dependent_required(lk)\", lk: \"int? @lookup(user, f)\", user: ->U?}}\n"
        )
    };
    let missing = |ds: &GeneratedDataSet| {
        let is_missing = |r: &&Row| !r["trig"].is_null() && r["lk"].is_null();
        rows(ds, "O").iter().filter(is_missing).count()
    };
    let (ds, warnings) = generate(&yaml("int"), 1);
    assert_eq!(missing(&ds), 0);
    assert!(warnings.is_empty(), "{warnings:?}");

    // Nothing can be done about a parent without a value.
    let (ds, warnings) = generate(&yaml("int? @null_rate(1)"), 1);
    let expected = format!(
        "O.lk is null in {} row(s) although trig requires a value: it is computed",
        missing(&ds)
    );
    assert_eq!(warnings, [expected]);
}

#[test]
fn test_repeated_meta_decorators_add_their_columns_once() {
    let yaml = "domain: d\nvolume: {T: 1}\nentities:\n  T: {_meta: \"@timestamps @soft_delete @timestamps @soft_delete\", id: int @primary @auto}\n";
    let (ds, _) = generate(yaml, 1);
    assert_eq!(
        ds.entities["T"].columns,
        ["id", "created_at", "updated_at", "deleted_at"]
    );
}

#[test]
fn test_every_primary_key_column_needs_a_value() {
    let yaml = "domain: d\nvolume: {T: 3}\nentities:\n  T: {id: int @primary @auto, k: \"int? @primary @derived(null)\"}\n";
    let (result, _) = try_generate(yaml, 1, GenerateOptions::default());
    let error = result.expect_err("k is null").to_string();
    assert!(
        error.contains("the primary key of row 1 is null"),
        "{error}"
    );
}

#[test]
fn test_sequences_start_inside_the_range() {
    let run = |field: &str| {
        let yaml = format!(
            "domain: d\nvolume: {{T: 20}}\nentities:\n  T: {{id: int @primary @auto, v: \"{field}\"}}\n"
        );
        let (result, warnings) = try_generate(&yaml, 1, GenerateOptions::default());
        result.map(|ds| (rows(&ds, "T").to_vec(), warnings))
    };
    for outside in [
        "float @walk(start=5) @range(100..200)",
        "float @walk(start=5, min=10)",
        "int @walk(start=5, min=0, max=8) @range(10..20)",
        "date @series(start=2019-01-01, interval=1d) @range(2020-01-01..2020-02-01)",
        "datetime @series(start=2020-02-02, interval=1h) @range(2020-01-01..2020-02-01)",
    ] {
        let error = run(outside).expect_err(outside).to_string();
        assert!(error.contains("start"), "{outside}: {error}");
    }
    // The tighter of the two limits holds on either side.
    let (walk, _) = run("float @walk(start=5, volatility=9, min=0) @range(-10..10)").unwrap();
    let inside = |row: &Row| (0.0..=10.0).contains(&row["v"].as_f64().unwrap());
    assert!(walk.iter().all(inside));

    let (_, warnings) =
        run("date @series(start=2020-01-01, interval=2d) @range(2020-01-01..2020-01-31)").unwrap();
    let expected = "@series on T.v leaves the @range in 4 of 20 rows";
    assert_eq!(warnings, [expected]);
}

#[test]
fn test_chain_of_reference_keys_does_not_nest() {
    let yaml = "domain: t\nvolume: {A: 3, B: 3, C: 3, D: 9}\nentities:\n  A: {code: \"string @pattern(\\\"{AAAA}\\\")\", n: int @range(1..9)}\n  B: {a: ->A @unique}\n  C: {b: ->B @unique}\n  D: {c: ->C, n: \"int @derived(c.b.a.n)\"}\n";
    let (ds, _) = generate(yaml, 1);
    let sizes: HashMap<String, i64> = rows(&ds, "A")
        .iter()
        .map(|a| (text(a, "code"), int(a, "n")))
        .collect();
    for row in rows(&ds, "D") {
        let Value::Ref(target, key) = &row["c"] else {
            panic!("{:?}", row["c"]);
        };
        assert_eq!(target, "C");
        assert!(matches!(**key, Value::String(_)), "{key:?}");
        assert_eq!(int(row, "n"), sizes[&text(row, "c")]);
    }
}

#[test]
fn test_walk_steps_on_multiples_within_its_limits() {
    let run = |field: &str| {
        let yaml = format!(
            "domain: d\nvolume: {{T: 200}}\nentities:\n  T: {{id: int @primary @auto, v: \"{field}\"}}\n"
        );
        let (result, _) = try_generate(&yaml, 1, GenerateOptions::default());
        result.map(|ds| {
            let values = rows(&ds, "T").iter().map(|r| r["v"].as_f64().unwrap());
            values.collect::<Vec<f64>>()
        })
    };
    for (ty, step, lo, hi) in [
        ("int", 5.0, 5.0, 25.0),
        ("float", 0.25, 3.0, 27.0),
        ("decimal(6,2)", 2.5, 5.0, 25.0),
    ] {
        let values = run(&format!(
            "{ty} @walk(start=11, volatility=6, min=3, max=27) @multiple_of({step})"
        ))
        .expect(ty);
        assert!(values.iter().all(|v| v % step == 0.0), "{ty}: {values:?}");
        assert!(
            values.contains(&lo) && values.contains(&hi),
            "{ty}: {values:?}"
        );
        assert!(
            values.iter().all(|v| (lo..=hi).contains(v)),
            "{ty}: {values:?}"
        );
    }
    assert!(run("int @walk(start=12, min=11, max=14) @multiple_of(5)").is_err());
}

#[test]
fn test_empty_map_default_and_repeated_unique_rule() {
    let yaml = "
domain: d
volume: {E: 9}
entities:
  E:
    a: int @range(1..3)
    b: int @range(1..3)
    m: '{string: int}? @default({}) @null_rate(1)'
rules:
  - unique(E.a, E.b) @warn
  - unique(E.a, E.b)
  - unique(E.a, E.b)
";
    let (ds, warnings) = generate(yaml, 1);
    assert_eq!(warnings, Vec::<String>::new());
    let pairs: HashSet<(i64, i64)> = rows(&ds, "E")
        .iter()
        .map(|row| (int(row, "a"), int(row, "b")))
        .collect();
    assert_eq!(pairs.len(), 9);
    assert!(rows(&ds, "E")
        .iter()
        .all(|row| row["m"] == Value::Map(Vec::new())));
}

#[test]
fn test_probability_rules_never_make_strict_ones_fail() {
    let yaml = |rules: &str| {
        format!(
            r#"
domain: t
volume: {{T: 100}}
entities:
  T:
    id: int @primary @auto
    a: int @range(0..100)
    b: int @range(0..100)
    k: enum(x, y, z)
rules:
{rules}
"#
        )
    };
    let sum = "  - T.a + T.b == 100 @strict";
    let kind = "  - T.k == \"x\" @probability(0.8)";
    for rules in [format!("{sum}\n{kind}"), format!("{kind}\n{sum}")] {
        for seed in 1..=5 {
            let (ds, _) = generate(&yaml(&rules), seed);
            let rows = rows(&ds, "T");
            assert!(rows.iter().all(|r| int(r, "a") + int(r, "b") == 100));
            let kept = rows.iter().filter(|r| text(r, "k") == "x").count();
            assert!(kept > 72, "{kept} of 100 with\n{rules}");
        }
    }

    // No row can satisfy both.
    let rules = format!("{sum}\n  - T.a + T.b == 99 @probability(1)");
    let (ds, warnings) = generate(&yaml(&rules), 1);
    assert_eq!(rows(&ds, "T").len(), 100);
    assert_eq!(
        warnings,
        ["entity 'T': rule 'T.a + T.b == 99' violated (100 row(s))"]
    );
}

#[test]
fn test_unique_reference_finds_the_last_parents() {
    let yaml = |rows: usize, rules: &str| {
        format!(
            r#"
domain: t
volume: {{U: 20000, T: {rows}}}
entities:
  U: {{id: int @primary @auto, g: int @derived(id % 50)}}
  T: {{id: int @primary @auto, u: ->U @unique, g: int @range(0..49)}}
{rules}
"#
        )
    };
    for seed in 1..=4 {
        for (rows_wanted, rules) in [
            (20_000, ""),
            (19_500, ""),
            (12_000, "rules: [T.u.g > 5 @strict, T.u.g != 9 @strict]"),
        ] {
            let (ds, warnings) = generate(&yaml(rows_wanted, rules), seed);
            let parents: HashSet<i64> = rows(&ds, "T").iter().map(|r| int(r, "u")).collect();
            assert_eq!(parents.len(), rows_wanted);
            assert!(warnings.is_empty(), "{warnings:?}");
        }
    }
}

#[test]
fn test_rare_parents_are_listed_once_for_all_rows() {
    let yaml = r#"
domain: t
volume: {P: 20000, T: 1000}
entities:
  P: {id: int @primary @auto, v: int @derived(id % 5000)}
  T: {id: int @primary @auto, p: ->P, q: int @range(1..3)}
rules:
  - T.p.v > 4998 @strict
  - T.p.v > 4990 + T.q @strict
"#;
    // One look at every parent for each rule, and few for each row. Without the lists, a row
    // needs about 5000 draws to find one of the four.
    let ds = with_limit(yaml, 600_000).unwrap();
    let parents = rows(&ds, "T").iter().map(|row| int(row, "p"));
    let parents: HashSet<i64> = parents.collect();
    assert_eq!(parents, HashSet::from([4999, 9999, 14999, 19999]));
}

#[test]
fn test_dates_keep_their_order_when_the_bounds_leave_no_room() {
    let yaml = |start: &str, end: &str| {
        format!(
            r#"
domain: t
volume: {{T: 400}}
entities:
  T:
    id: int @primary @auto
    start: date {start}
    end: date @after(start, 3..21) {end}
"#
        )
    };
    let year = "@range(2024-01-01..2024-12-31)";
    for seed in 1..=5 {
        let (ds, warnings) = generate(&yaml(year, year), seed);
        for row in rows(&ds, "T") {
            assert!((3..=21).contains(&days_between(row, "start", "end")));
            assert!(text(row, "end").as_str() <= "2024-12-31");
        }
        assert_eq!(warnings, Vec::<String>::new());
    }

    // No start leaves room before the bound.
    for bound in [
        year,
        "@max(2024-12-31)",
        "@min(2024-01-01) @max(2024-12-31)",
    ] {
        let (ds, warnings) = generate(&yaml("@range(2025-02-01..2025-03-01)", bound), 1);
        for row in rows(&ds, "T") {
            assert!((3..=21).contains(&days_between(row, "start", "end")));
        }
        assert_eq!(
            warnings,
            ["T.end: @after/@before/@within and its bounds leave no common date (400 row(s))"]
        );
    }
}
