//! Values follow the declared type, bounds, distribution and `@from` sources of a field.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rust_decimal::Decimal;

use datjit_core::error::DatjitError;
use datjit_core::model::decorator::{Decorator, Distribution};
use datjit_core::ports::corpus::RngCore;
use datjit_core::ports::{
    CollectingWarningSink, CorpusProvider, DataGenerator, DdlParser, GenerateOptions,
    GeneratedDataSet, GenerationProfile,
};
use datjit_core::regex_subset::parse_regex;
use datjit_core::types::SemanticType;
use datjit_core::validate::validate_document;
use datjit_core::value::Value;
use datjit_corpus::CorpusRegistry;
use datjit_generator::GenerationEngine;
use datjit_parser::YamlParser;

fn engine() -> GenerationEngine {
    GenerationEngine::new(Arc::new(CorpusRegistry::new("en-US")))
}

/// Generate entity `S` with the given `name: type` field lines and return its columns.
fn try_columns(rows: usize, fields: &str) -> Result<BTreeMap<String, Vec<Value>>, DatjitError> {
    let body: String = fields
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|line| match line.split_once(": ") {
            Some((name, ty)) if !ty.starts_with('{') => {
                format!("    {name}: '{}'\n", ty.replace('\'', "''"))
            }
            _ => format!("    {line}\n"),
        })
        .collect();
    let yaml = format!("domain: t\nseed: 42\nvolume:\n  S: {rows}\nentities:\n  S:\n{body}");
    let doc = YamlParser.parse(&yaml)?;
    let data = engine().generate(&doc)?;
    let mut columns: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for row in &data.entities["S"].rows {
        for (name, value) in row {
            columns.entry(name.clone()).or_default().push(value.clone());
        }
    }
    Ok(columns)
}

fn columns(rows: usize, fields: &str) -> BTreeMap<String, Vec<Value>> {
    try_columns(rows, fields).unwrap_or_else(|e| panic!("{fields}: {e}"))
}

/// Values of a single field of type `ty`.
fn sample(rows: usize, ty: &str) -> Vec<Value> {
    columns(rows, &format!("x: {ty}")).remove("x").unwrap()
}

fn error_of(ty: &str) -> String {
    try_columns(20, &format!("x: {ty}"))
        .err()
        .unwrap_or_else(|| panic!("{ty} should fail"))
        .to_string()
}

fn numbers(values: &[Value]) -> Vec<f64> {
    values
        .iter()
        .map(|v| v.as_f64().unwrap_or_else(|| panic!("not a number: {v:?}")))
        .collect()
}

fn texts(values: &[Value]) -> Vec<String> {
    values.iter().map(Value::to_output_string).collect()
}

fn share(values: &[Value], pred: impl Fn(&Value) -> bool) -> f64 {
    values.iter().filter(|v| pred(v)).count() as f64 / values.len() as f64
}

/// All values lie in `[lo, hi]` and no more than 5% sit on either end.
fn assert_spread(ty: &str, lo: f64, hi: f64) {
    let values = numbers(&sample(1000, ty));
    assert!(values.iter().all(|v| (lo..=hi).contains(v)), "{ty}");
    for end in [lo, hi] {
        let at_end = values.iter().filter(|v| **v == end).count();
        assert!(at_end <= 50, "{ty}: {at_end} values at {end}");
    }
}

#[test]
fn bounds_on_numbers_are_sampled_not_clamped() {
    assert_spread("currency.usd @range(1..50)", 1.0, 50.0);
    assert_spread(
        "currency.usd @range(1..5000) @dist(lognormal, mu=3.5, sigma=1.2)",
        1.0,
        5000.0,
    );
    assert_spread("geo.lat @range(40..41)", 40.0, 41.0);
    assert_spread("int @min(1) @max(1000)", 1.0, 1000.0);
    assert_spread("int @min(100)", 100.0, 1_000_000.0);
    assert_spread("float @min(0.5) @max(2.5)", 0.5, 2.5);
    assert_spread("decimal(8, 2) @min(10) @max(20)", 10.0, 20.0);
    assert_spread(
        "int @range(0..100) @dist(normal, mu=100, sigma=20)",
        0.0,
        100.0,
    );
}

#[test]
fn small_integer_domains_are_uniform() {
    for ty in [
        "int @range(1..3) @dist(uniform)",
        "person.age @min(30) @max(32)",
    ] {
        let values = sample(3000, ty);
        let mut counts = BTreeMap::new();
        for v in &values {
            *counts.entry(v.to_output_string()).or_insert(0) += 1;
        }
        assert_eq!(counts.len(), 3, "{ty}: {counts:?}");
        assert!(
            counts.values().all(|c| (850..1150).contains(c)),
            "{ty}: {counts:?}"
        );
    }
}

#[test]
fn bounds_combine_and_round_inward() {
    let distinct = |ty| texts(&sample(300, ty)).into_iter().collect::<BTreeSet<_>>();
    let set = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>();
    assert_eq!(distinct("int @range(0.5..3.5)"), set(&["1", "2", "3"]));
    assert_eq!(distinct("int @range(1..100) @max(2)"), set(&["1", "2"]));
    assert!(sample(50, "int @min(0.5)")
        .iter()
        .all(|v| matches!(v, Value::Int(1..))));
    assert!(error_of("int @range(1..5) @min(9)").contains("no value satisfies"));
    assert!(error_of("int(8) @min(500)").contains("no value satisfies"));
    assert!(error_of("int @range(2024-01-01..2024-02-01)").contains("does not fit"));
}

#[test]
fn temporal_bounds_accept_years_times_and_min_max() {
    let within = |ty: &str, lo: &str, hi: &str| {
        for text in texts(&sample(500, ty)) {
            assert!(lo <= text.as_str() && text.as_str() <= hi, "{ty}: {text}");
        }
    };
    within("date @range(2020..now)", "2020-01-01", "2026-01-15");
    within("date @range(2020..2021)", "2020-01-01", "2021-12-31");
    within(
        "date @min(2024-01-01) @max(2024-01-31)",
        "2024-01-01",
        "2024-01-31",
    );
    within(
        "person.dob @range(1990-01-01..1990-12-31)",
        "1990-01-01",
        "1990-12-31",
    );
    within("time @range(09:00..17:00)", "09:00:00", "17:00:00");
    // An exclusive date stops before that day, an inclusive one covers it.
    within(
        "datetime @range(2024-01-01..<2024-01-02)",
        "2024-01-01T00:00:00",
        "2024-01-01T23:59:59",
    );
    let inclusive = texts(&sample(500, "datetime @range(2024-01-01..2024-01-02)"));
    assert!(inclusive.iter().any(|t| t.as_str() > "2024-01-02T12:00:00"));
    // Overnight windows cross midnight.
    let night = texts(&sample(500, "time @range(22:00..06:00)"));
    assert!(night
        .iter()
        .all(|t| t.as_str() >= "22:00:00" || t.as_str() <= "06:00:00"));
    assert!(night.iter().any(|t| t.as_str() >= "22:00:00"));
    assert!(night.iter().any(|t| t.as_str() <= "06:00:00"));
}

#[test]
fn declared_widths_hold() {
    assert_spread("int(8) @dist(normal, mu=0, sigma=500)", -128.0, 127.0);
    assert_spread("decimal(3, 2) @range(0..1000)", 0.0, 9.99);
    for v in sample(100, "bytes @len(4..5)") {
        assert!(
            matches!(&v, Value::Bytes(b) if (4..=5).contains(&b.len())),
            "{v:?}"
        );
    }
}

#[test]
fn dist_picks_declared_values() {
    let mut doc = YamlParser
        .parse("domain: t\nseed: 42\nvolume: { S: 1000 }\nentities:\n  S:\n    x: int\n")
        .unwrap();
    let weights = vec![("10".to_string(), 90.0), ("20".to_string(), 10.0)];
    doc.entities["S"].fields["x"].decorators =
        vec![Decorator::Dist(Distribution::Weighted(weights))];
    let data = engine().generate(&doc).unwrap();
    let tens: Vec<Value> = data.entities["S"]
        .rows
        .iter()
        .map(|r| r["x"].clone())
        .collect();
    assert!(tens.iter().all(|v| matches!(v, Value::Int(10 | 20))));
    assert!(share(&tens, |v| *v == Value::Int(10)) > 0.85);

    let values = sample(1000, "int @values(1, 2, 3) @dist(80, 10, 10)");
    assert!((0.75..0.85).contains(&share(&values, |v| *v == Value::Int(1))));

    let flags = sample(1000, "bool @dist(weighted, {true: 90, false: 10})");
    assert!((0.85..0.95).contains(&share(&flags, |v| *v == Value::Bool(true))));

    assert!(error_of("enum(a, b, c) @dist(50, 50)").contains("one probability per value"));
    assert!(error_of("enum(a, b) @dist(weighted, {a: 1, z: 1})").contains("unknown value"));
    assert!(error_of("enum(a, b) @dist(normal, mu=1, sigma=1)").contains("fixed values"));
    assert!(error_of("string @dist(normal, mu=1, sigma=1)").contains("numeric or date"));
}

#[test]
fn null_rate_replaces_the_implicit_chance() {
    let nulls = |ty| share(&sample(3000, ty), Value::is_null);
    assert_eq!(nulls("int? @null_rate(0)"), 0.0);
    assert!((0.27..0.33).contains(&nulls("url.avatar? @null_rate(0.3)")));
    assert!((0.17..0.23).contains(&nulls("int?")));
    assert_eq!(nulls("datetime? @not_empty"), 0.0);
}

#[test]
fn values_have_the_declared_type() {
    for v in sample(50, "[string] @values(a, b, c) @len(2..3)") {
        let Value::List(items) = v else {
            panic!("expected a list")
        };
        assert!((2..=3).contains(&items.len()));
        assert!(items
            .iter()
            .all(|i| ["a", "b", "c"].contains(&i.as_str().unwrap())));
    }
    for v in sample(50, "[int] @range(5..7) @not_empty") {
        let Value::List(items) = v else {
            panic!("expected a list")
        };
        assert!(!items.is_empty());
        assert!(
            items.iter().all(|i| matches!(i, Value::Int(5..=7))),
            "{items:?}"
        );
    }
    let decimals = sample(50, "decimal(6, 2) @values(1.5, 2)");
    assert!(decimals
        .iter()
        .all(|v| matches!(v, Value::Decimal(d) if d.scale() == 2)));
    assert!(sample(50, "datetime? @not_empty")
        .iter()
        .all(|v| matches!(v, Value::DateTime(_))));
    assert!(error_of("int @values(one, two)").contains("not a valid int"));
    assert!(error_of("[enum(a, b)] @unique_items @len(3..3)").contains("distinct"));
}

#[test]
fn currency_code_gives_an_amount() {
    assert_spread("currency(EUR) @range(5..10)", 5.0, 10.0);
    let yen = numbers(&sample(100, "currency(JPY)"));
    assert!(yen.iter().all(|v| *v >= 1.0 && v.fract() == 0.0));
}

#[test]
fn multiples_are_exact_and_inside_the_bounds() {
    for v in texts(&sample(300, "float @range(0..10) @multiple_of(0.1)")) {
        assert!(v.len() <= 4, "{v}");
    }
    assert!(numbers(&sample(300, "int @range(1..99) @multiple_of(2.5)"))
        .iter()
        .all(|v| *v > 0.0 && v % 5.0 == 0.0));
    let ends = numbers(&sample(300, "float @range(0.3..0.7) @multiple_of(0.1)"));
    assert!(ends.contains(&0.3) && ends.contains(&0.7), "{ends:?}");
    assert!(error_of("int @range(1..4) @multiple_of(5)").contains("no multiple"));
}

#[test]
fn len_covers_its_range_with_words() {
    let values = texts(&sample(500, "string @len(3..60)"));
    let lens: BTreeSet<usize> = values.iter().map(String::len).collect();
    assert!(lens.first() < Some(&6) && lens.last() > Some(&57) && lens.len() > 50);
    assert!(values.iter().all(|v| v.trim() == v));
}

#[test]
fn regex_patterns_generate_matching_strings() {
    for source in ["^[A-Z]{3}-[0-9]{4}$", r"\d+(\.\d{2})?", "PLAIN"] {
        let regex = parse_regex(source).unwrap();
        let values = texts(&sample(50, &format!("string @pattern(\"{source}\")")));
        assert!(
            values.iter().all(|v| regex.matches(v)),
            "{source}: {values:?}"
        );
    }
    let limited = texts(&sample(50, "string(6) @pattern(\"[a-z]+\") @len(4..20)"));
    assert!(
        limited.iter().all(|v| (4..=6).contains(&v.len())),
        "{limited:?}"
    );
    assert!(error_of("string(3) @pattern(\"[a-z]{5}\")").contains("longer"));
    assert!(error_of("string(3) @pattern(\"{AAAAA}\")").contains("longer"));
}

#[test]
fn from_follows_the_declared_type() {
    let c = columns(
        200,
        "name: person.full
         dob: date @range(1960-01-01..2000-12-31)
         city: address.city
         contact: email @from(name)
         age: int @from(dob)
         hotel_name: string @from(name)
         given: person.first @from(name)
         code: string @from(name) @len(4)
         title: job.title @from(city)
         tz: timezone @from(city)",
    );
    for i in 0..200 {
        let name = c["name"][i].to_output_string();
        let local = name.to_lowercase().replace(' ', ".");
        assert!(c["contact"][i]
            .to_output_string()
            .starts_with(&format!("{local}@")));
        assert!(
            matches!(c["age"][i], Value::Int(25..=66)),
            "{:?}",
            c["age"][i]
        );
        assert_eq!(c["hotel_name"][i], c["name"][i]);
        assert!(name.starts_with(c["given"][i].as_str().unwrap()));
        assert_eq!(c["code"][i].to_output_string().len(), 4);
        assert_ne!(c["title"][i], c["city"][i]);
        if c["city"][i].as_str() == Some("Chicago") {
            assert_eq!(c["tz"][i].as_str(), Some("America/Chicago"));
        }
    }
}

#[test]
fn from_handles_null_and_several_sources() {
    let c = columns(
        200,
        "first_name: person.first
         last_name: person.last
         nick: person.first? @null_rate(0.5)
         full: person.full @from(first_name, last_name)
         mail: email @from(first_name, last_name)
         nick_mail: email @from(nick)
         rare: email @from(first_name) @null_rate(0.5)
         chained: slug @from(full)",
    );
    for i in 0..200 {
        let first = c["first_name"][i].to_output_string();
        let last = c["last_name"][i].to_output_string();
        assert_eq!(c["full"][i].to_output_string(), format!("{first} {last}"));
        assert!(c["mail"][i].to_output_string().contains('.'));
        assert_eq!(c["nick_mail"][i].is_null(), c["nick"][i].is_null());
        assert!(c["chained"][i]
            .to_output_string()
            .starts_with(&first.to_lowercase()[..1]));
    }
    assert!((0.4..0.6).contains(&share(&c["rare"], Value::is_null)));

    let cycle = try_columns(1, "a: string @from(b)\nb: string @from(a)").unwrap_err();
    assert!(cycle.to_string().contains("S.a -> S.b -> S.a"), "{cycle}");
}

#[test]
fn from_reads_the_final_value_of_its_source() {
    let c = columns(
        50,
        "id: uuid @primary
         n: int @primary @auto
         id_copy: string @from(id)
         n_copy: int @from(n)
         mail: email @from(full)
         tag: string @from(full) @pattern(\"{first}-{seq}\")
         full: string @derived(concat(given, \" \", family))
         given: person.first
         family: person.last
         age: int @from(dob)
         dob: date @before(hired, 9000..9100)
         hired: date @range(2020-01-01..2020-12-31)
         pick: enum(ann, bob, cid, dan, eve) @unique @null_rate(0.95)
         pick_copy: string @from(pick)",
    );
    let copies = [("id", "id_copy"), ("n", "n_copy"), ("pick", "pick_copy")];
    for i in 0..50 {
        for (source, copy) in copies {
            assert_eq!(texts(&c[source])[i], texts(&c[copy])[i], "{source}");
        }
        assert_eq!(c["n"][i], Value::Int(i as i64 + 1));
        let first = c["given"][i].to_output_string().to_lowercase();
        let mail = c["mail"][i].to_output_string();
        assert!(mail.starts_with(&format!("{first}.")), "{mail} {first}");
        assert_eq!(texts(&c["tag"])[i], format!("{first}-{}", i + 1));
        let born: i64 = texts(&c["dob"])[i][..4].parse().unwrap();
        let age = c["age"][i].as_i64().unwrap();
        assert!((2025 - born..=2026 - born).contains(&age), "{born} {age}");
    }
}

#[test]
fn group_members_keep_their_date_window() {
    let c = columns(
        200,
        "_coherence: { dates: [start, end], contact: [mail, joined] }
         start: date @range(2024-01-01..2024-12-31)
         end: date @after(start, 1..5)
         name: person.full
         mail: email @from(name)
         joined: date @from(start) @after(start, 10..20)",
    );
    let days = |name: &str, i: usize| {
        let text = c[name][i].to_output_string();
        let date = chrono::NaiveDate::parse_from_str(&text, "%Y-%m-%d").unwrap();
        chrono::Datelike::num_days_from_ce(&date)
    };
    for i in 0..200 {
        let start = days("start", i);
        assert!((1..=5).contains(&(days("end", i) - start)));
        assert!((10..=20).contains(&(days("joined", i) - start)));
    }
}

#[test]
fn name_placeholders_come_from_the_source() {
    let c = columns(
        100,
        "name: person.full
         solo: string @values(\"Müller\", \"O'Brien\")
         gone: person.full? @null_rate(1)
         first_name: string @values(\"Ana María\")
         last_name: string @values(\"de la Cruz\")
         a: email @from(name) @pattern(\"{first}.{last}@company.com\")
         b: email @from(solo) @pattern(\"{first}.{last}@company.com\")
         c: email @from(gone) @pattern(\"{first}@company.com\")
         d: email @from(first_name, last_name) @pattern(\"{last}.{first}@company.com\")
         e: string @from(name) @pattern(\"{first}-{seq}-{00}\")",
    );
    for i in 0..100 {
        let name = c["name"][i].to_output_string().to_lowercase();
        let words: Vec<&str> = name.split(' ').collect();
        let expected = format!("{}.{}@company.com", words[0], words[words.len() - 1]);
        assert_eq!(c["a"][i].to_output_string(), expected);
        let solo = match c["solo"][i].as_str() {
            Some("Müller") => "muller.muller@company.com",
            _ => "obrien.obrien@company.com",
        };
        assert_eq!(c["b"][i].to_output_string(), solo);
        assert!(c["c"][i].is_null());
        assert_eq!(
            c["d"][i].to_output_string(),
            "delacruz.anamaria@company.com"
        );
        let e = c["e"][i].to_output_string();
        assert!(e.starts_with(&format!("{}-{}-", words[0], i + 1)), "{e}");
    }
}

#[test]
fn groups_fill_only_members_they_understand() {
    let c = columns(
        200,
        "_coherence: { ship_location: [office, tz, phone, qty, active, note, region_city] }
         office: enum(NYC, SF, LON, TYO)
         tz: timezone
         phone: phone
         qty: int @range(1..5)
         active: bool
         note: string
         region_city: address.city",
    );
    let expected = BTreeMap::from([
        ("NYC", ("America/New_York", "+1-212-", "New York")),
        ("SF", ("America/Los_Angeles", "+1-415-", "San Francisco")),
        ("LON", ("Europe/London", "+44-20-", "London")),
        ("TYO", ("Asia/Tokyo", "+81-3-", "Tokyo")),
    ]);
    for i in 0..200 {
        let (tz, phone, city) = expected[c["office"][i].as_str().unwrap()];
        assert_eq!(c["tz"][i].as_str(), Some(tz));
        assert!(c["phone"][i].as_str().unwrap().starts_with(phone));
        assert_eq!(c["region_city"][i].as_str(), Some(city));
        assert!(matches!(c["qty"][i], Value::Int(1..=5)));
        assert!(matches!(c["active"][i], Value::Bool(_)));
        assert!(!c["note"][i].as_str().unwrap().contains(','));
    }
}

#[test]
fn spec_employee_example_is_coherent() {
    let c = columns(
        100,
        "_coherence: { identity: [first_name, last_name, email, username], location: [office, timezone, phone] }
         first_name: person.first
         last_name: person.last
         email: email @from(first_name, last_name) @pattern(\"{first}.{last}@company.com\")
         username: person.username @from(first_name, last_name)
         office: enum(NYC, SF, LON, TYO)
         timezone: timezone @from(office)
         phone: phone @from(office)",
    );
    for i in 0..100 {
        let slug = |k: &str| {
            c[k][i]
                .to_output_string()
                .to_lowercase()
                .replace([' ', '\''], "")
        };
        let email = format!("{}.{}@company.com", slug("first_name"), slug("last_name"));
        assert_eq!(c["email"][i].to_output_string(), email);
        assert!(slug("username").starts_with(&slug("first_name")));
        let tokyo = c["office"][i].as_str() == Some("TYO");
        assert_eq!(c["timezone"][i].as_str() == Some("Asia/Tokyo"), tokyo);
        assert_eq!(c["phone"][i].as_str().unwrap().starts_with("+81"), tokyo);
    }
}

#[test]
fn null_operands_make_derived_arithmetic_null() {
    let c = columns(
        200,
        "qty: int? @range(1..5)
         price: decimal(6, 2) @range(1..10)
         total: decimal(8, 2)? @derived(qty * price)
         debt: int? @derived(-qty)",
    );
    for i in 0..200 {
        assert_eq!(c["total"][i].is_null(), c["qty"][i].is_null());
        assert_eq!(c["debt"][i].is_null(), c["qty"][i].is_null());
    }
    assert!(share(&c["total"], Value::is_null) > 0.1);
}

#[test]
fn llm_values_pick_from_one_pool_per_field() {
    let values = texts(&sample(200, "string @llm_values(3, \"Pick a tagline\")"));
    let distinct: BTreeSet<_> = values.iter().collect();
    assert!((2..=3).contains(&distinct.len()), "{distinct:?}");
}

#[test]
fn semantic_types_need_a_corpus() {
    let doc = YamlParser
        .parse("domain: t\nseed: 1\nvolume: { S: 1 }\nentities:\n  S:\n    x: person.full\n")
        .unwrap();
    let err = GenerationEngine::without_corpus()
        .generate(&doc)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("person.full") && err.contains("corpus"),
        "{err}"
    );
}

#[test]
fn a_decimal_becomes_the_closest_float() {
    let columns = columns(
        1,
        "d: decimal(18,2) @values(9802703377953497.71)\nf: float @derived(d)",
    );
    assert_eq!(columns["f"], [Value::Float(9_802_703_377_953_497.71)]);
}

#[test]
fn decimals_round_half_away_from_zero() {
    let to_scale =
        |raw: &str| datjit_generator::primitive_gen::to_exact_scale(raw.parse().unwrap(), 0);
    assert_eq!(to_scale("2.5"), Decimal::from(3));
    assert_eq!(to_scale("-2.5"), Decimal::from(-3));
}

fn pearson(x: &[f64], y: &[f64]) -> f64 {
    let n = x.len() as f64;
    let (mx, my) = (x.iter().sum::<f64>() / n, y.iter().sum::<f64>() / n);
    let dot = |a: &[f64], ma: f64, b: &[f64], mb: f64| -> f64 {
        a.iter().zip(b).map(|(a, b)| (a - ma) * (b - mb)).sum()
    };
    dot(x, mx, y, my) / (dot(x, mx, x, mx) * dot(y, my, y, my)).sqrt()
}

/// Numbers, dates as days and grades by rank.
fn scale(values: &[Value]) -> Vec<f64> {
    let grades = ["junior", "mid", "senior", "staff", "principal"];
    let day = |s: &str| {
        let date = chrono::NaiveDate::parse_from_str(&s[..10], "%Y-%m-%d").unwrap();
        f64::from(chrono::Datelike::num_days_from_ce(&date))
    };
    let number = |v: &Value| match v {
        Value::Date(s) | Value::DateTime(s) => day(s),
        Value::String(s) => grades.iter().position(|g| g == s).unwrap() as f64,
        other => other.as_f64().unwrap(),
    };
    values.iter().map(number).collect()
}

#[test]
fn correlated_fields_reach_the_declared_correlation() {
    let c = columns(
        4000,
        "salary: decimal(10, 2) @range(30000..250000) @dist(lognormal, mu=11.3, sigma=0.4)
         age: int @range(18..70)
         hired: date @range(2010-01-01..2025-12-31)
         level: enum(junior, mid, senior, staff, principal) @correlated(salary, r=0.9)
         bonus: currency.usd @range(0..1000) @correlated(salary, r=0.8)
         rest: float @range(0..1) @correlated(age, r=-0.8)
         score: int @dist(normal, mu=50, sigma=10) @correlated(age, r=0.5)
         stock: int @range(0..100) @multiple_of(5) @correlated(hired, r=-0.6)
         seen: datetime @range(2020-01-01..2021-01-01) @correlated(hired, r=0.95)
         chained: float @range(0..1) @correlated(rest, r=0.7)
         none: int @range(1..9) @correlated(age, r=0)
         total: decimal(12, 2) @derived(salary + bonus)
         tax: decimal(12, 2) @range(0..100) @correlated(total, r=0.7)
         n: int @auto
         by_n: int @range(0..1000) @correlated(n, r=0.8)
         day: date @series(start=2024-01-01, interval=1d)
         by_day: float @range(0..10) @correlated(day, r=0.8)",
    );
    for (field, source, r) in [
        ("level", "salary", 0.9),
        ("bonus", "salary", 0.8),
        ("rest", "age", -0.8),
        ("score", "age", 0.5),
        ("stock", "hired", -0.6),
        ("seen", "hired", 0.95),
        ("chained", "rest", 0.7),
        ("none", "age", 0.0),
        ("tax", "total", 0.7),
        ("by_n", "n", 0.8),
        ("by_day", "day", 0.8),
    ] {
        let measured = pearson(&scale(&c[field]), &scale(&c[source]));
        assert!((measured - r).abs() < 0.05, "{field}: {measured} for {r}");
    }
}

#[test]
fn correlated_fields_keep_their_own_distribution() {
    let ty = |own: &str, r: &str| format!("a: float @range(0..1)\nx: {own} {r}");
    for own in [
        "int @range(1..5)",
        "int @range(0..100) @multiple_of(10)",
        "int @values(1, 5, 25)",
        "decimal(8, 2) @range(10..20)",
        "int @range(0..100) @dist(normal, mu=30, sigma=10)",
        "currency.usd @dist(lognormal, mu=3, sigma=1)",
        "enum(junior, mid, senior) @dist(70, 20, 10)",
    ] {
        let plain = columns(4000, &ty(own, "")).remove("x").unwrap();
        let other = columns(4000, &ty(own, "@correlated(a, r=0.8)"))
            .remove("x")
            .unwrap();
        let sorted = |v: &[Value]| {
            let mut v = scale(v);
            v.sort_by(f64::total_cmp);
            v
        };
        let (p, o) = (sorted(&plain), sorted(&other));
        for i in (100..4000).step_by(300) {
            // Position of the same value in the other sample, allowing for ties.
            let (lo, hi) = (
                p.partition_point(|v| *v < o[i]),
                p.partition_point(|v| *v <= o[i]),
            );
            assert!(
                lo <= i + 160 && i <= hi + 160,
                "{own}: {i} is at {lo}..{hi}"
            );
        }
        let distinct = |v: &[f64]| v.windows(2).filter(|w| w[0] != w[1]).count();
        if distinct(&p) < 20 {
            assert_eq!(distinct(&p), distinct(&o), "{own}");
        }
    }
}

#[test]
fn correlated_handles_nulls_and_rejects_what_it_cannot_do() {
    let c = columns(
        4000,
        "a: int? @range(0..100) @null_rate(0.5)
         x: int? @range(0..100) @null_rate(0.2) @correlated(a, r=1)",
    );
    assert!((0.17..0.23).contains(&share(&c["x"], Value::is_null)));
    for (a, x) in c["a"].iter().zip(&c["x"]) {
        if let (Value::Int(a), Value::Int(x)) = (a, x) {
            assert!((a - x).abs() <= 3, "{a} {x}");
        }
    }
    let free: Vec<Value> = (0..4000)
        .filter(|&i| c["a"][i].is_null() && !c["x"][i].is_null())
        .map(|i| c["x"][i].clone())
        .collect();
    let mean = numbers(&free).iter().sum::<f64>() / free.len() as f64;
    assert!((45.0..55.0).contains(&mean), "{mean}");

    for (fields, problem) in [
        ("a: string\nx: int @correlated(a, r=1)", "but a is not one"),
        ("a: int\nx: bool @correlated(a, r=1)", "but x is not one"),
        ("x: int @correlated(x, r=1)", "follow itself"),
        (
            "a: int\nx: int @derived(a) @correlated(a, r=1)",
            "cannot be combined",
        ),
        (
            "a: date\nx: date @after(a) @correlated(a, r=1)",
            "cannot be combined",
        ),
    ] {
        let error = try_columns(5, fields).unwrap_err().to_string();
        assert!(error.contains(problem), "{fields}: {error}");
    }
}

#[test]
fn unreachable_correlation_is_reported() {
    let yaml = "domain: t\nvolume: {S: 50}\nentities:\n  S:\n    a: 'float @range(0..1)'\n    \
                x: 'float @dist(lognormal, mu=0, sigma=2) @correlated(a, r=0.9)'\n";
    let sink = Arc::new(CollectingWarningSink::new());
    let doc = YamlParser.parse(yaml).unwrap();
    engine()
        .with_warning_sink(sink.clone())
        .generate(&doc)
        .unwrap();
    let warnings = sink.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("S.x: @correlated asks for r=0.9"),
        "{warnings:?}"
    );
}

#[test]
fn null_strategy_sets_how_often_values_are_missing() {
    let column = |strategy: &str, field: &str, profile| {
        let yaml = format!(
            "domain: t\nvolume: {{S: 1000}}\ngeneration: {{null_strategy: {strategy}}}\n\
             entities:\n  S:\n    id: uuid @primary\n    x: '{field}'\n"
        );
        let doc = YamlParser.parse(&yaml).unwrap();
        let options = GenerateOptions {
            profile,
            ..GenerateOptions::default()
        };
        let data = engine().generate_with_options(&doc, &options).unwrap();
        let rows = &data.entities["S"].rows;
        rows.iter().map(|r| r["x"].clone()).collect::<Vec<_>>()
    };
    let nulls = |strategy: &str, field: &str| {
        share(&column(strategy, field, Default::default()), Value::is_null)
    };
    for optional in ["int?", "int @optional", "->self?", "int? @null_rate(0.5)"] {
        let never = nulls("never", optional);
        // Only the first row has no earlier row to refer to.
        assert!(never <= 0.001, "{optional}: {never}");
        let (usual, sparse) = (nulls("realistic", optional), nulls("sparse", optional));
        if optional.contains("null_rate") {
            assert_eq!(usual, sparse);
        } else {
            assert!((0.76..0.84).contains(&sparse), "{optional}: {sparse}");
            assert!(usual < sparse, "{optional}: {usual}");
        }
    }
    let edge = column("never", "int?", Some(GenerationProfile::Edge));
    assert_eq!(share(&edge, Value::is_null), 0.0);
    assert_eq!(nulls("sparse", "int"), 0.0);
    assert_eq!(nulls("sparse", "string? @not_empty"), 0.0);
}

#[test]
fn seq_in_expressions_is_the_row_number() {
    let yaml = "domain: t\nvolume: {P: 3, T: 50, U: 5}\nentities:\n  P:\n    key: 'string @pattern(\"{AAA}\") @primary'\n  \
                T:\n    project: '->P'\n    key: 'string @derived(concat(project.key, \"-\", seq)) @unique'\n    \
                n: 'int @range(0..1)'\n    half: 'int @derived(seq / 2)'\n  \
                U:\n    seq: 'int @range(70..79)'\n    key: 'string @derived(concat(\"T-\", seq))'\n\
                rules:\n  - 'T.n == 1 @strict'\n";
    let data = engine().generate(&YamlParser.parse(yaml).unwrap()).unwrap();
    for (i, row) in data.entities["T"].rows.iter().enumerate() {
        let project = row["project"].to_output_string();
        assert_eq!(row["key"], Value::String(format!("{project}-{}", i + 1)));
        assert_eq!(row["half"], Value::Int((i as i64 + 1) / 2));
        assert_eq!(row["n"], Value::Int(1), "retried rows keep their number");
    }
    for row in &data.entities["U"].rows {
        let own = row["seq"].to_output_string();
        assert_eq!(row["key"], Value::String(format!("T-{own}")));
    }
}

/// Serves the locale it is asked for as every value.
struct LocaleEcho;

impl CorpusProvider for LocaleEcho {
    fn sample(&self, _: &SemanticType, _: &mut dyn RngCore) -> Result<Value, DatjitError> {
        Ok(Value::String("unset".into()))
    }

    fn sample_for_locale(
        &self,
        _: &SemanticType,
        locale: &str,
        _: &mut dyn RngCore,
    ) -> Result<Value, DatjitError> {
        Ok(Value::String(locale.into()))
    }

    fn available_locales(&self) -> Vec<String> {
        vec!["en-US".into(), "de-DE".into()]
    }

    fn set_locale(&mut self, _: &str) -> Result<(), DatjitError> {
        Ok(())
    }
}

#[test]
fn field_locale_applies_to_that_field_and_is_reported_when_missing() {
    let yaml = "domain: t\nvolume: {S: 3, U: 3}\ntypes:\n  Address:\n    city: address.city\nentities:\n  S:\n    \
                _coherence: {person: [given, family]}\n    \
                plain: company.name\n    \
                german: company.name @locale(de-DE)\n    \
                same: phone @locale(german)\n    \
                other: phone @locale(plain)\n    \
                home: Address @locale(de-DE)\n    \
                many: '[company.name] @count(2) @locale(ja-JP)'\n    \
                given: person.first @locale(ja-JP)\n    \
                family: person.last\n    \
                after: company.name\n  \
                U:\n    x: company.name @locale(ja-JP)\n    n: int @locale(xx)\n";
    let doc = YamlParser.parse(yaml).unwrap();
    let run = |locale: &str| {
        let sink = Arc::new(CollectingWarningSink::new());
        let engine = GenerationEngine::new(Arc::new(LocaleEcho))
            .with_warning_sink(sink.clone())
            .with_locale(locale);
        let data = engine.generate(&doc).unwrap();
        (data.entities["S"].rows[0].clone(), sink.warnings())
    };
    let (row, warnings) = run("en-US");
    for (field, locale) in [
        ("plain", "en-US"),
        ("german", "de-DE"),
        ("same", "de-DE"),
        ("other", "en-US"),
        ("given", "ja-JP"),
        ("family", "ja-JP"),
        ("after", "en-US"),
    ] {
        assert_eq!(row[field].as_str(), Some(locale), "{field}");
    }
    assert!(row["home"].to_output_string().contains("de-DE"));
    assert!(row["many"].to_output_string().contains("ja-JP"));
    assert_eq!(
        warnings,
        ["no corpus data for locale ja-JP, using the default data"]
    );
    let (row, warnings) = run("fr-FR");
    assert_eq!(row["plain"].as_str(), Some("fr-FR"));
    assert_eq!(warnings.len(), 2, "{warnings:?}");
}

#[test]
fn profile_values_stay_within_what_the_field_allows() {
    let in_text = |lo: &'static str, hi: &'static str| {
        move |v: &Value| (lo..hi).contains(&v.to_output_string().as_str())
    };
    let is_night = |v: &Value| {
        let time = v.to_output_string();
        time.as_str() >= "22:00:00" || time.as_str() <= "06:00:00"
    };
    let has_items =
        |v: &Value| matches!(v, Value::List(items) if !items.is_empty() && items.len() < 10);
    let regex = parse_regex("[a-z]{2}-\\d+").unwrap();
    type Check = Box<dyn Fn(&Value) -> bool>;
    let cases: Vec<(&str, Check)> = vec![
        (
            "currency(GBP) @range(1..50)",
            Box::new(|v| matches!(v, Value::Float(n) if (1.0..=50.0).contains(n))),
        ),
        (
            "date @range(2020..2021)",
            Box::new(in_text("2020-", "2022-")),
        ),
        ("date @min(2024-01-01)", Box::new(in_text("2024-", "9999-"))),
        (
            "datetime @min(2024-01-01) @max(2024-06-30)",
            Box::new(in_text("2024-01-", "2024-07-")),
        ),
        (
            "int @dist(weighted, {10: 90, 20: 10})",
            Box::new(|v| matches!(v, Value::Int(10 | 20))),
        ),
        ("[email] @not_empty", Box::new(has_items)),
        (
            "[int] @len(2..3)",
            Box::new(|v| matches!(v, Value::List(items) if (2..=3).contains(&items.len()))),
        ),
        ("json", Box::new(|v| !v.is_null())),
        ("time @range(22:00..06:00)", Box::new(is_night)),
        (
            "string @pattern(\"[a-z]{2}-\\d+\")",
            Box::new(move |v| regex.matches(v.as_str().unwrap())),
        ),
    ];
    for (ty, allowed) in cases {
        let yaml = format!(
            "domain: t\nvolume: {{S: 300}}\nentities:\n  S:\n    id: uuid @primary\n    x: '{ty}'\n"
        );
        let doc = YamlParser.parse(&yaml).unwrap();
        for profile in [
            GenerationProfile::Realistic,
            GenerationProfile::Edge,
            GenerationProfile::Hostile,
        ] {
            let options = GenerateOptions {
                profile: Some(profile),
                ..GenerateOptions::default()
            };
            let data = engine().generate_with_options(&doc, &options).unwrap();
            for row in &data.entities["S"].rows {
                assert!(allowed(&row["x"]), "{ty} {profile:?}: {:?}", row["x"]);
            }
        }
    }
}

#[test]
fn values_of_textual_types_keep_leading_zeros() {
    for text in texts(&sample(50, "address.zip @values(02134, 00501)")) {
        assert!(text == "02134" || text == "00501", "{text}");
    }
}

/// Generate a whole document; returns its rows by entity and the warnings.
fn try_generate(yaml: &str) -> Result<(GeneratedDataSet, Vec<String>), DatjitError> {
    let sink = Arc::new(CollectingWarningSink::new());
    let data = engine()
        .with_warning_sink(sink.clone())
        .generate(&YamlParser.parse(yaml)?)?;
    Ok((data, sink.warnings()))
}

#[test]
fn literals_on_references_become_references() {
    let yaml = "domain: t\nvolume: {I: 5, S: 200}\nentities:\n  \
                I:\n    id: int @primary @auto\n    name: person.full\n    \
                code: string @pattern(\"C-{seq}\") @unique\n  \
                S:\n    id: int @primary @auto\n    \
                by_default: ->I? @null_rate(0.5) @default(1)\n    \
                by_code: ->I.code? @null_rate(1) @default(\"C-2\")\n    \
                listed: ->I @values(3, 4)\n    \
                computed: ->I @derived(1 + 4)\n    \
                many: '[->I] @values(3, 4) @count(2)'\n    \
                parent: ->self? @null_rate(1) @default(3)\n    \
                a: string @derived(by_default.name)\n    \
                b: string @derived(by_code.name)\n    \
                c: string @derived(listed.name)\n    \
                d: string @derived(computed.name)\n    \
                e: string @lookup(by_default, name)\n    \
                p: int? @derived(parent.id)\n";
    let (data, warnings) = try_generate(yaml).unwrap();
    let names: Vec<&Value> = data.entities["I"].rows.iter().map(|r| &r["name"]).collect();
    for (i, row) in data.entities["S"].rows.iter().enumerate() {
        assert_eq!(&row["b"], names[1]);
        assert_eq!(row["a"], row["e"]);
        let listed = row["listed"].unwrap_ref().as_i64().unwrap() as usize;
        assert!([3, 4].contains(&listed));
        assert_eq!(&row["c"], names[listed - 1]);
        assert_eq!(&row["d"], names[4]);
        for field in ["by_default", "by_code", "listed", "computed"] {
            assert!(
                matches!(&row[field], Value::Ref(e, _) if e == "I"),
                "{field}"
            );
        }
        let Value::List(many) = &row["many"] else {
            panic!("not a list");
        };
        assert!(many.iter().all(|v| matches!(v, Value::Ref(..))));
        // The first three rows have no row 3 to refer to yet.
        assert_eq!(row["parent"].is_null(), i < 3);
        assert_eq!(row["p"].is_null(), i < 3);
    }
    assert_eq!(
        warnings,
        ["S.parent: 3 names no earlier row of S, using null (3 row(s))"]
    );

    for (ty, problem) in [
        ("->I? @null_rate(1) @default(9)", "9 names no row of I"),
        (
            "->I.code? @null_rate(1) @default(\"x\")",
            "x names no row of I",
        ),
        ("->I @values(1, 9)", "9 names no row of I"),
        ("->I? @null_rate(1) @default(\"x\")", "x is no key of I"),
    ] {
        let start = yaml.find("  S:").unwrap();
        let yaml = format!("{}  S:\n    x: {ty}\n", &yaml[..start]);
        let error = try_generate(&yaml).unwrap_err().to_string();
        assert!(
            error.contains("S.x") && error.contains(problem),
            "{ty}: {error}"
        );
    }
}

#[test]
fn errors_from_expressions_name_the_field() {
    for (fields, place) in [
        ("a: int @range(0..0)\nx: float @derived(1 / a)", "S.x"),
        ("x: int @derived(\"abc\")", "S.x"),
    ] {
        let error = try_columns(3, fields).unwrap_err().to_string();
        assert!(error.contains(place), "{fields}: {error}");
    }
    let nested = "domain: t\nvolume: {S: 1}\ntypes:\n  T:\n    a: int @range(0..0)\n    \
                  x: float @derived(1 / a)\nentities:\n  S:\n    t: T\n";
    let error = try_generate(nested).unwrap_err().to_string();
    assert!(error.contains("T.x"), "{error}");
}

#[test]
fn unique_emails_from_a_computed_name_do_not_run_out() {
    let c = columns(
        2000,
        "f: string @values(\"Ann\", \"Bob\")
         l: string @values(\"Lee\", \"Ray\")
         name: string @derived(concat(f, \" \", l))
         mail: email @unique @from(name)
         work: string @unique @from(name) @pattern(\"{first}.{last}@company.com\")",
    );
    for field in ["mail", "work"] {
        let distinct: BTreeSet<String> = texts(&c[field]).into_iter().collect();
        assert_eq!(distinct.len(), 2000, "{field}");
    }
    let names = texts(&c["f"]);
    for (mail, first) in texts(&c["mail"]).iter().zip(&names) {
        assert!(mail.starts_with(&first.to_lowercase()), "{mail} {first}");
    }
}

#[test]
fn auto_in_reusable_types_is_the_system_value() {
    let yaml = "domain: t\nvolume: {S: 3}\ntypes:\n  Stamps:\n    created: datetime @auto @immutable\n    \
                day: date @auto\nentities:\n  S:\n    at: Stamps\n";
    let (data, _) = try_generate(yaml).unwrap();
    for row in &data.entities["S"].rows {
        let text = row["at"].to_output_string();
        assert!(text.contains("2026-01-15T10:30:00"), "{text}");
        assert!(text.contains("day: 2026-01-15}"), "{text}");
    }
}

#[test]
fn date_times_have_one_reading() {
    let c = columns(
        1,
        "raw: string @default(\"2026-01-15 22:00:00\") @null_rate(1)
         at: datetime @from(raw)
         late: bool @derived(at > \"2026-01-15T12:00:00\")
         day: date @from(raw)",
    );
    assert_eq!(texts(&c["at"]), ["2026-01-15T22:00:00"]);
    assert_eq!(c["late"], [Value::Bool(true)]);
    assert_eq!(texts(&c["day"]), ["2026-01-15"]);
}

#[test]
fn a_source_of_another_meaning_is_not_copied() {
    let c = columns(
        60,
        "gender: person.gender
         sex: enum(male, female)
         first: person.first @from(gender)
         first_name: string @from(gender)
         last: person.last @from(sex)
         mail: email @from(gender)
         company: company.name
         phone: phone @from(company)
         tel: string @from(company)
         tz: string @from(company)",
    );
    for (field, wrong) in [
        ("first", "male"),
        ("first_name", "male"),
        ("last", "male"),
        ("mail", "male@"),
        ("phone", "+1-555"),
        ("tel", "+1-555"),
    ] {
        for text in texts(&c[field]) {
            assert!(!text.contains(wrong), "{field}: {text}");
        }
    }
    assert!(texts(&c["tel"]).iter().all(|t| t.starts_with("+1-")));
    let zones: BTreeSet<String> = texts(&c["tz"]).into_iter().collect();
    assert!(zones.len() > 3, "{zones:?}");
}

#[test]
fn a_country_decides_the_timezone_and_the_dialling_code() {
    let c = columns(
        400,
        "country: address.country
         phone: phone @from(country)
         tz: timezone @from(country)
         country_code: enum(DE, CA, IN, US)
         tel: string @from(country_code)
         zone: timezone @from(country_code)
         office: string @values(\"Lyon, France\", \"Austin, TX\", \"Texas\", \"New Mexico\")
         office_tz: timezone @from(office)",
    );
    let pairs = |a: &str, b: &str| -> BTreeSet<(String, String)> {
        let b = texts(&c[b]).into_iter();
        texts(&c[a]).into_iter().zip(b).collect()
    };
    let has = |set: &BTreeSet<(String, String)>, a: &str, b: &str| {
        let mut of_a = set.iter().filter(|(x, _)| x == a).peekable();
        assert!(of_a.peek().is_some(), "{a}");
        assert!(of_a.all(|(_, y)| y.starts_with(b)), "{a} {b}");
    };
    let zones = pairs("country", "tz");
    has(&zones, "Japan", "Asia/Tokyo");
    has(&zones, "United States", "America/New_York");
    assert_eq!(
        zones.len(),
        zones.iter().map(|(c, _)| c).collect::<BTreeSet<_>>().len()
    );
    has(&pairs("country", "phone"), "Germany", "+49-");
    has(&pairs("country", "phone"), "United States", "+1-555-");
    has(&pairs("country_code", "tel"), "IN", "+91-");
    has(&pairs("country_code", "zone"), "CA", "America/Toronto");
    has(&pairs("country_code", "zone"), "DE", "Europe/Berlin");
    let offices = pairs("office", "office_tz");
    has(&offices, "Lyon, France", "Europe/Paris");
    has(&offices, "Texas", "America/Chicago");
    has(&offices, "New Mexico", "America/Denver");
}

#[test]
fn a_card_number_decides_its_network() {
    let c = columns(
        200,
        "card: credit_card\nnetwork: credit_card.type @from(card)",
    );
    for (card, network) in texts(&c["card"]).iter().zip(texts(&c["network"])) {
        let first = match network.as_str() {
            "amex" => "3",
            "visa" => "4",
            "mastercard" => "5",
            _ => "6",
        };
        assert!(card.starts_with(first), "{card} {network}");
    }
}

#[test]
fn stored_amounts_equal_the_expressions_they_come_from() {
    let shop = |seed: u64, total: &str, sum: &str| {
        format!(
            "domain: t\nseed: {seed}\nvolume: {{Customer: 5, Order: 40}}\nentities:\n  \
             Customer:\n    id: uuid @primary\n    orders: \"[Order]\"\n    \
             total: {sum} @derived(sum(orders.total))\n    \
             mean: {sum} @derived(avg(orders.total))\n  \
             Order:\n    id: uuid @primary\n    customer: ->Customer\n    \
             total: {total} @range(1..100)\nrules:\n  \
             - Customer.total == sum(Customer.orders.total) @strict\n  \
             - Customer.mean == avg(Customer.orders.total) @strict\n"
        )
    };
    for seed in 0..20 {
        for (total, sum) in [
            ("currency.usd", "currency.usd"),
            ("currency.usd", "decimal(12,2)"),
            ("decimal(8,2)", "currency.usd"),
            ("float", "currency.eur"),
            ("float", "float"),
        ] {
            let result = try_generate(&shop(seed, total, sum));
            assert!(result.is_ok(), "{seed} {total} {sum}: {:?}", result.err());
        }
    }
}

#[test]
fn equality_of_amounts_ignores_rounding_errors_only() {
    let c = columns(
        500,
        "a: currency.usd @range(0..100)
         b: currency.usd @range(0..100)
         qty: int @range(1..9)
         c: currency.usd @derived(a + b)
         line: decimal(10,2) @derived(qty * a * 1.075)
         tax: currency.usd @derived(a * 0.075)
         third: decimal(10,1) @derived(a / 3)
         same_third: bool @derived(third == round(a / 3, 1))
         off: currency.usd @derived(a + b + 0.01)
         same_c: bool @derived(c == a + b)
         same_line: bool @derived(line == round(qty * a * 1.075, 2))
         same_tax: bool @derived(round(a * 0.075, 2) == tax and tax == a * 0.075)
         same_way: bool @derived(a + b == sum([a, b]) and all_equal(c, sum([b, a])))
         listed: bool @derived(c in [0, a + b])
         different: bool @derived(off != a + b)
         literal: bool @derived(a == 0.001 or c == 50.001)",
    );
    for field in [
        "same_c",
        "same_third",
        "same_line",
        "same_tax",
        "same_way",
        "listed",
        "different",
    ] {
        assert!(c[field].iter().all(|v| *v == Value::Bool(true)), "{field}");
    }
    let half = columns(
        1,
        "up: float @derived(round(1.005, 2))
         noise: float @derived(round(372.45 / 3, 1))
         big: float @derived(round(123456789012345.67, 2))
         neg: float @derived(round(0 - 2.5))",
    );
    assert_eq!(numbers(&half["up"]), [1.01]);
    assert_eq!(numbers(&half["noise"]), [124.2]);
    assert_eq!(numbers(&half["big"]), [123_456_789_012_345.67]);
    assert_eq!(numbers(&half["neg"]), [-3.0]);
    assert!(c["literal"].iter().all(|v| *v == Value::Bool(false)));
}

#[test]
fn computed_values_belong_to_a_named_enum() {
    let schema = |fields: &str| {
        format!(
            "domain: t\nvolume: {{P: 2, S: 3}}\nenums:\n  C: [r, g]\nentities:\n  \
             P:\n    id: int @primary @auto\n    hue: string @values(r)\n    \
             bad: string @values(blue)\n  S:\n    p: ->P\n    s: string @values(r)\n{fields}"
        )
    };
    let good = schema(
        "    a: C @derived(\"r\")\n    b: '[C] @derived([\"r\", \"g\"])'\n    \
         c: C @lookup(p, hue)\n    d: C @map(s, r=g)\n    e: C? @derived(null)\n",
    );
    let (data, _) = try_generate(&good).unwrap();
    for row in &data.entities["S"].rows {
        assert_eq!(row["a"], Value::String("r".into()));
        assert_eq!(row["d"], Value::String("g".into()));
    }
    for field in [
        "C @derived(\"blue\")",
        "C? @derived(\"blue\")",
        "'[C] @derived([\"r\", \"blue\"])'",
        "C @lookup(p, bad)",
        "C @map(s, r=blue)",
        "C @map(s, q=r, default=blue)",
        "\n      default_chain: [p.bad]\n      type: C",
    ] {
        let error = match try_generate(&schema(&format!("    x: {field}\n"))) {
            Ok(_) => panic!("{field}: no error"),
            Err(e) => e.to_string(),
        };
        assert!(
            error.contains("blue") && error.contains("r, g"),
            "{field}: {error}"
        );
    }
}

#[test]
fn mapped_values_have_the_declared_type() {
    let c = columns(3, "s: string @values(b)\nx: int @map(s, a=1, b=2)");
    assert!(c["x"].iter().all(|v| *v == Value::Int(2)));
    let error = try_columns(3, "s: string @values(b)\nx: int @map(s, b=two)").unwrap_err();
    assert!(error.to_string().contains("S.x"), "{error}");
}

#[test]
fn pattern_and_len_hold_together() {
    for (pattern, len, regex) in [
        ("{word}-{WORD}", "16..17", "[a-z]{8,9}|[a-z]+-[A-Z]+"),
        ("{word}{0}", "9..9", "november[0-9]"),
        ("[a-z]*", "30..31", "[a-z]{30,31}"),
        ("(ab|cde){1,20}x?", "39..39", "(ab|cde){1,20}x?"),
        ("(a{10})*b{3}", "93..99", "(a{10})*b{3}"),
        ("((ab){2}|c)+", "41..41", "((ab){2}|c)+"),
        ("[a-z]+", "2000..2001", "[a-z]+"),
    ] {
        let (lo, hi) = len.split_once("..").unwrap();
        let (lo, hi): (usize, usize) = (lo.parse().unwrap(), hi.parse().unwrap());
        let regex = parse_regex(regex).unwrap();
        for text in texts(&sample(
            40,
            &format!("string @pattern(\"{pattern}\") @len({len})"),
        )) {
            assert!(
                (lo..=hi).contains(&text.chars().count()),
                "{pattern}: {text}"
            );
            assert!(regex.matches(&text), "{pattern}: {text}");
        }
    }
    let filled = texts(&sample(100, "string @pattern(\"[a-z]*\") @not_empty"));
    assert!(filled.iter().all(|t| !t.is_empty()));
    // Only some rows can satisfy both: the pattern wins and the conflict is reported.
    let yaml = "domain: t\nvolume: {S: 12}\nentities:\n  S:\n    \
                x: string @pattern(\"A{seq}\") @len(3..4)\n";
    let (data, warnings) = try_generate(yaml).unwrap();
    assert_eq!(data.entities["S"].rows[0]["x"], Value::String("A1".into()));
    assert_eq!(data.entities["S"].rows[9]["x"], Value::String("A10".into()));
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("9 row(s)"), "{warnings:?}");
}

#[test]
fn map_keys_are_distinct() {
    for (key, most) in [("bool", 2), ("enum(a, b, c)", 3), ("int", 4), ("string", 4)] {
        let mut largest = 0;
        let yaml =
            format!("domain: t\nvolume: {{S: 300}}\nentities:\n  S:\n    x: '{{{key}: int}}'\n");
        for row in &try_generate(&yaml).unwrap().0.entities["S"].rows {
            let Value::Map(pairs) = &row["x"] else {
                panic!("not a map");
            };
            let keys: BTreeSet<&String> = pairs.iter().map(|(k, _)| k).collect();
            assert_eq!(keys.len(), pairs.len());
            largest = largest.max(pairs.len());
        }
        assert_eq!(largest, most, "{key}");
    }
}

#[test]
fn profile_values_stay_in_the_bounds_of_elements_and_nested_fields() {
    let yaml = "domain: t\nvolume: {S: 300}\ntypes:\n  T:\n    n: int @min(1)\n    \
                m: decimal(6,2) @max(5) @min(-2)\n    f: float @emin(0)\n    \
                d: date @min(2024-01-01) @max(2024-02-01)\n    u: currency.usd @range(1..2)\n\
                entities:\n  S:\n    t: T\n    ints: '[int] @range(1..6)'\n    \
                dates: '[date] @range(2024-01-01..2024-01-09)'\n    \
                threes: '[int] @range(1..20) @multiple_of(3)'\n    \
                low: int @min(10)\n    lat: geo.lat @range(1..2)\n";
    let doc = YamlParser.parse(yaml).unwrap();
    for profile in [GenerationProfile::Edge, GenerationProfile::Hostile] {
        let options = GenerateOptions {
            profile: Some(profile),
            ..Default::default()
        };
        let data = engine().generate_with_options(&doc, &options).unwrap();
        for row in &data.entities["S"].rows {
            let Value::Map(t) = &row["t"] else {
                panic!("not a map");
            };
            let t = |name: &str| &t.iter().find(|(k, _)| k == name).unwrap().1;
            assert!(t("n").as_i64().unwrap() >= 1);
            assert!((-2.0..=5.0).contains(&t("m").as_f64().unwrap()));
            assert!(t("f").as_f64().unwrap() > 0.0);
            assert!((1.0..=2.0).contains(&t("u").as_f64().unwrap()));
            let day = t("d").to_output_string();
            assert!(
                ("2024-01-01"..="2024-02-01").contains(&day.as_str()),
                "{day}"
            );
            assert!(row["low"].as_i64().unwrap() >= 10);
            assert!((1.0..=2.0).contains(&row["lat"].as_f64().unwrap()));
            for (field, check) in [
                (
                    "ints",
                    (|v| (1..=6).contains(&v.as_i64().unwrap())) as fn(&Value) -> bool,
                ),
                ("threes", |v| {
                    v.as_i64().is_some_and(|n| n % 3 == 0 && n > 0)
                }),
                ("dates", |v| v.to_output_string().starts_with("2024-01-0")),
            ] {
                let Value::List(items) = &row[field] else {
                    panic!("not a list");
                };
                assert!(items.iter().all(check), "{field}: {items:?}");
            }
        }
    }
}

#[test]
fn a_computed_zero_has_no_sign() {
    let fields = "
        f: float @values(-5.0)
        d: decimal(4, 1) @values(-5.0)
        i: int @values(0)
        a: string @derived(concat(f % 2.5))
        b: string @derived(concat(f * 0))
        c: string @derived(concat(d % 2.5))
        e: string @derived(concat(d * 0))
        g: string @derived(concat(-(f * 0)))
        h: string @derived(concat(-(d * 0)))
        j: string @derived(concat(round(f / 100, 0)))
        k: string @derived(concat(round(d / 100, 0)))
    ";
    for (name, values) in columns(1, fields) {
        if !["f", "d", "i"].contains(&name.as_str()) {
            assert!(!texts(&values)[0].starts_with('-'), "{name}: {values:?}");
        }
    }
}

#[test]
fn a_lookup_of_many_rows_needs_a_list() {
    for (column, copy, ok) in [
        ("int", "int", false),
        ("address.street", "address.street", false),
        ("int", "[int]", true),
        ("address.street", "[address.street]", true),
    ] {
        let yaml = format!(
            "domain: t\nvolume: {{Tag: 3, User: 5}}\nentities:\n  Tag:\n    id: uuid @primary\n    c: {column}\n  User:\n    tags: '->[Tag] @count(1..2)'\n    x: '{copy} @lookup(tags, c)'\n"
        );
        let result = try_generate(&yaml);
        assert_eq!(result.is_ok(), ok, "{copy}: {:?}", result.err());
    }
}

#[test]
fn an_average_of_equal_amounts_is_that_amount() {
    for (ty, value) in [
        ("float", "0.1"),
        ("decimal(6, 2)", "0.10"),
        ("float", "0.00001"),
    ] {
        let yaml = format!(
            "domain: t\nvolume: {{P: 1, C: 3}}\nentities:\n  P:\n    id: int @primary @auto\n    cs: '[C]'\n    a: 'float @derived(avg(cs.v))'\n  C:\n    p: '->P'\n    v: '{ty} @values({value})'\n"
        );
        let average = &try_generate(&yaml).unwrap().0.entities["P"].rows[0]["a"];
        assert_eq!(average.as_f64(), value.parse().ok(), "{ty} {value}");
    }
}

#[test]
fn order_agrees_with_equality_at_the_scale_of_the_field() {
    let columns = columns(
        500,
        "
        d: decimal(8, 2) @range(0.01..100)
        t: decimal(8, 2) @derived(d / 3)
        eq: bool @derived(t == d / 3)
        ge: bool @derived(t >= d / 3)
        le: bool @derived(d / 3 >= t)
        lt: bool @derived(t < d / 3)
        gt: bool @derived(t > d / 3)
        more: bool @derived(t + 0.01 > d / 3)
        less: bool @derived(t < d / 3 + 0.02)
        ",
    );
    for (name, expected) in [
        ("eq", true),
        ("ge", true),
        ("le", true),
        ("lt", false),
        ("gt", false),
        ("more", true),
        ("less", true),
    ] {
        let expected = Value::Bool(expected);
        assert!(columns[name].iter().all(|v| *v == expected), "{name}");
    }
}

#[test]
fn unique_derived_values_are_numbered_from_the_first_one() {
    let columns = columns(
        1_200,
        "
        title: enum(My Title)
        slug: slug @unique @from(title)
        short: slug @unique @from(title) @len(1..10)
        first: enum(Bo)
        mail: email @unique @from(first)
        nick: person.username @unique @from(first)
        ",
    );
    let slugs = texts(&columns["slug"]);
    assert_eq!(slugs[..3], ["my-title", "my-title-2", "my-title-3"]);
    let short = texts(&columns["short"]);
    assert_eq!((&*short[9], &*short[99]), ("my-titl-10", "my-tit-100"));
    // The numbers of one domain follow each other.
    let numbers: Vec<usize> = texts(&columns["mail"])
        .iter()
        .filter_map(|mail| mail.strip_suffix("@acme.io")?.strip_prefix("bo"))
        .map(|number| number.parse().unwrap_or(0))
        .collect();
    assert_eq!(numbers, (0..numbers.len()).collect::<Vec<_>>());
    let nicks: BTreeSet<String> = texts(&columns["nick"]).into_iter().collect();
    assert_eq!(nicks.len(), 1_200);

    let error = try_columns(
        9,
        "t: string @values(Bo Li)\nx: person.full @unique @from(t)",
    )
    .unwrap_err();
    assert!(error.to_string().contains("x"), "{error}");
}

#[test]
fn computed_values_of_another_length_are_reported() {
    let yaml = "domain: t\nvolume: {S: 6}\nentities:\n  S:\n    a: 'enum(ab, abcd)'\n    d: 'string @derived(a) @len(1..3)'\n    ok: 'string @derived(a) @len(2..4)'\n";
    let (data, warnings) = try_generate(yaml).unwrap();
    let rows = data.entities["S"].rows.iter();
    let long = rows.filter(|r| r["d"].as_str() == Some("abcd")).count();
    assert!(long > 0);
    let expected = "S.d: the computed value does not have the length that the field asks for";
    assert_eq!(warnings, [format!("{expected} ({long} row(s))")]);
}

#[test]
fn text_looked_up_from_a_rendered_field_reads_the_same() {
    let yaml = "domain: t\nvolume: {A: 3, B: 9}\nentities:\n  A:\n    id: int @primary @auto\n    d: datetime @render(text)\n    f: float @values(5.0) @render(text)\n  B:\n    a: '->A'\n    all: '->[A]'\n    d: 'string @lookup(a, d)'\n    f: 'string @lookup(a, f)'\n    ds: '[string] @lookup(all, d)'\n    t: 'datetime @lookup(a, d)'\n";
    let data = try_generate(yaml).unwrap().0;
    let sources = &data.entities["A"].rows;
    let shown: Vec<&Value> = sources.iter().map(|row| &row["d"]).collect();
    for row in &data.entities["B"].rows {
        assert!(shown.contains(&&row["d"]), "{:?} {shown:?}", row["d"]);
        assert_eq!(row["f"], sources[0]["f"]);
        let Value::List(items) = &row["ds"] else {
            panic!("{:?}", row["ds"]);
        };
        assert!(items.iter().all(|item| shown.contains(&item)));
        assert!(matches!(row["t"], Value::DateTime(_)));
    }
}

fn try_profile(
    yaml: &str,
    profile: GenerationProfile,
) -> Result<(GeneratedDataSet, Vec<String>), DatjitError> {
    let sink = Arc::new(CollectingWarningSink::new());
    let options = GenerateOptions {
        profile: Some(profile),
        ..GenerateOptions::default()
    };
    let data = engine()
        .with_warning_sink(sink.clone())
        .generate_with_options(&YamlParser.parse(yaml)?, &options)?;
    Ok((data, sink.warnings()))
}

#[test]
fn computed_numbers_stop_at_the_limit_of_the_type_under_a_profile() {
    const LARGEST: i64 = 9_999_999_999;
    let yaml = "domain: t\nseed: 1\nvolume: {P: 20, L: 200}\nentities:\n  P:\n    id: int @primary @auto\n    price: 'decimal(10,2) @range(1..500)'\n    stock: int\n    huge: float\n  L:\n    p: '->P'\n    qty: int\n    total: 'decimal(12,2) @derived(qty * p.price)'\n    stock: 'decimal(12,2) @lookup(p, stock)'\n    small: 'int(8) @derived(qty * 3) @multiple_of(10)'\n    capped: 'int(16) @derived(qty * 3) @range(0..500)'\n    lat: 'geo.lat @derived(qty * 2)'\n    list: '[int(8)] @lookup(p, stock)'\n    mixed: 'decimal(18,4) @derived(p.price * p.huge)'\n";
    for profile in [GenerationProfile::Edge, GenerationProfile::Hostile] {
        let (data, warnings) = try_profile(yaml, profile).unwrap();
        let rows = &data.entities["L"].rows;
        let extremes: Vec<_> = rows
            .iter()
            .filter(|row| matches!(row["qty"], Value::Int(i64::MIN | i64::MAX)))
            .collect();
        assert!(!extremes.is_empty());
        for row in extremes {
            let sign = row["qty"].as_i64().unwrap().signum();
            let limit = Decimal::from(LARGEST * sign) + Decimal::new(99 * sign, 2);
            assert_eq!(row["total"], Value::Decimal(limit));
            assert_eq!(row["small"], Value::Int(120 * sign));
            assert_eq!(row["capped"], Value::Int(if sign > 0 { 500 } else { 0 }));
            assert_eq!(row["lat"], Value::Float(90.0 * sign as f64));
        }
        for name in ["total", "stock", "small", "capped", "lat", "list", "mixed"] {
            let count = warnings
                .iter()
                .filter(|w| w.starts_with(&format!("L.{name}: computed values outgrow the type")));
            assert_eq!(count.count(), 1, "{name}: {warnings:?}");
        }
    }

    let field =
        "domain: t\nvolume: {S: 5}\nentities:\n  S:\n    n: int @range(1000..2000)\n    x: ";
    for (ty, message) in [
        ("'int(8) @derived(n)'", "is not a valid int(8)"),
        (
            "'decimal(28,2) @derived(n * 9999999999999999999999999.99)'",
            "S.x",
        ),
    ] {
        let error = try_generate(&format!("{field}{ty}\n"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("S.x") && error.contains(message), "{error}");
    }
}

#[test]
fn a_strict_rule_on_a_computed_number_holds_under_a_profile() {
    let yaml = "domain: t\nseed: 1\nvolume: {P: 20, L: 500}\nentities:\n  P: {id: 'int @primary @auto', price: 'decimal(10,2) @range(1..500)'}\n  L:\n    p: '->P'\n    qty: int\n    total: 'decimal(12,2) @derived(qty * p.price)'\nrules:\n  - L.total == L.qty * L.p.price @strict\n";
    let (data, warnings) = try_profile(yaml, GenerationProfile::Edge).unwrap();
    assert_eq!(warnings, Vec::<String>::new());
    let rows = &data.entities["L"].rows;
    assert_eq!(rows.len(), 500);
    // Rows whose total does not fit are drawn again, with a smaller quantity.
    for row in rows {
        let quantity = row["qty"].as_i64().unwrap();
        assert!(quantity.abs() < 10_000_000_000, "{quantity}");
    }
}

#[test]
fn bytes_become_hexadecimal_text() {
    let yaml = "domain: t\nvolume: {A: 3, B: 9}\nentities:\n  A: {id: 'int @primary @auto', b: 'bytes(4)'}\n  B:\n    a: '->A'\n    own: 'bytes(4)'\n    looked: 'string @lookup(a, b)'\n    derived: 'string @derived(a.b)'\n    joined: 'string @derived(concat(\"x\", a.b))'\n    from: 'string @from(own)'\n";
    let data = try_generate(yaml).unwrap().0;
    let hex = |value: &Value| match value {
        Value::Bytes(bytes) => bytes.iter().map(|b| format!("{b:02x}")).collect::<String>(),
        other => panic!("{other:?}"),
    };
    let sources: Vec<String> = data.entities["A"]
        .rows
        .iter()
        .map(|r| hex(&r["b"]))
        .collect();
    for row in &data.entities["B"].rows {
        let looked = row["looked"].as_str().unwrap().to_string();
        assert!(sources.contains(&looked), "{looked}");
        assert_eq!(row["derived"].as_str(), Some(looked.as_str()));
        assert_eq!(row["joined"].as_str(), Some(format!("x{looked}").as_str()));
        assert_eq!(row["from"].as_str(), Some(hex(&row["own"]).as_str()));
    }
}

#[test]
fn multiples_at_the_ends_of_a_range_are_as_frequent_as_the_others() {
    for ty in [
        "int @range(0..20) @multiple_of(10)",
        "decimal(6, 2) @range(0..20) @multiple_of(10)",
        "currency.usd @range(0..20) @multiple_of(10)",
        "float @range(0..0.2) @multiple_of(0.1)",
        "float @range(-1..24) @multiple_of(10)",
    ] {
        let mut counts = BTreeMap::new();
        for text in texts(&sample(3000, ty)) {
            *counts.entry(text).or_insert(0) += 1;
        }
        assert_eq!(counts.len(), 3, "{ty}: {counts:?}");
        assert!(
            counts.values().all(|c| (850..1150).contains(c)),
            "{ty}: {counts:?}"
        );
    }
}

#[test]
fn values_beside_a_pattern_come_from_the_list() {
    let values = texts(&sample(
        60,
        "string @pattern(AB-{000}) @values(AB-001, AB-002)",
    ));
    let found: BTreeSet<&str> = values.iter().map(String::as_str).collect();
    assert_eq!(found, BTreeSet::from(["AB-001", "AB-002"]));
    let yaml =
        "domain: t\nentities:\n  S: {x: 'string @pattern(AB-{000}) @values(AB-001, AB-2)'}\n";
    let error = validate_document(&YamlParser.parse(yaml).unwrap(), None).unwrap_err();
    let expected = "@values: AB-2 does not match @pattern";
    assert!(error.to_string().contains(expected), "{error}");
}

#[test]
fn sizes_that_cannot_be_allocated_are_errors() {
    const MAX: usize = i64::MAX as usize;
    for ty in [
        format!("[int] @count(2..{MAX})"),
        format!("[int] @len({MAX})"),
        format!("string @len({MAX})"),
        format!("bytes @len({MAX})"),
        format!("string @llm_values(\"x\", {MAX})"),
    ] {
        let error = error_of(&ty);
        assert!(
            error.contains("S.x") && error.contains("do not fit into memory"),
            "{error}"
        );
    }
    for ty in ["int @auto", "float @walk(start=1, drift=0, volatility=1)"] {
        let error = try_columns(MAX, &format!("x: {ty}"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("do not fit into memory"), "{error}");
    }
}

#[test]
fn the_warning_states_the_correlation_that_rare_values_allow() {
    let yaml = "domain: t\nseed: 5\nvolume: {E: 20000}\nentities:\n  E:\n    a: 'enum(lo, top) @dist(78, 22)'\n    b: 'enum(lo, mid) @dist(0.5, 70) @correlated(a, r=-0.9)'\n";
    let (data, warnings) = try_generate(yaml).unwrap();
    let stated: f64 = warnings[0]
        .split("allow only ")
        .nth(1)
        .and_then(|rest| rest.split(' ').next()?.parse().ok())
        .unwrap_or_else(|| panic!("{warnings:?}"));
    let rank = |field: &str, second: &str| -> Vec<f64> {
        let rows = data.entities["E"].rows.iter();
        rows.map(|r| f64::from(u8::from(r[field].as_str() == Some(second))))
            .collect()
    };
    let reached = pearson(&rank("a", "top"), &rank("b", "mid"));
    assert!(reached < -0.1, "{reached}");
    assert!((stated - reached).abs() < 0.03, "{stated} {reached}");
}

#[test]
fn computed_values_have_the_type_of_unions_lists_and_tuples() {
    let make = |ty: &str| {
        try_generate(&format!("domain: t\nvolume: {{U: 3, A: 9}}\nentities:\n  U: {{id: 'int @primary @auto', d: 'date @range(2020..2021)', n: int}}\n  A:\n    k: 'enum(a, b)'\n    n: 'int @range(1..3)'\n    u: '->U'\n    x: '{ty}'\n"))
        .map(|(data, _)| data.entities["A"].rows.clone())
    };
    let is_ref = |value: &Value| matches!(value, Value::Ref(target, key) if target == "U" && matches!(**key, Value::Int(_)));
    for ty in [
        "[->U] @map(k, a=1, b=2)",
        "[->U] @derived(n)",
        "[->U] @derived(u)",
    ] {
        for row in make(ty).unwrap() {
            assert!(
                matches!(&row["x"], Value::List(items) if items.len() == 1 && is_ref(&items[0])),
                "{ty}: {:?}",
                row["x"]
            );
        }
    }
    for row in make("datetime | float @after(u.d)").unwrap() {
        assert!(matches!(row["x"], Value::DateTime(_)), "{:?}", row["x"]);
    }
    for row in make("string | bool @derived(n)").unwrap() {
        assert!(matches!(row["x"], Value::String(_)), "{:?}", row["x"]);
    }
    for (ty, message) in [
        ("[->U] @derived(9)", "9 names no row of U"),
        (
            "(int, string) @derived(n)",
            "is not a valid tuple of 2 values",
        ),
        (
            "(int, string) @lookup(u, n)",
            "is not a valid tuple of 2 values",
        ),
        ("{string: int} @derived(n)", "is not a valid map"),
        ("bool | date @derived(n)", "is not a valid bool | date"),
    ] {
        let error = make(ty).unwrap_err().to_string();
        assert!(error.contains("A.x") && error.contains(message), "{error}");
    }
}

fn validation_error(ty: &str) -> String {
    let yaml = format!(
        "domain: t\nentities:\n  U: {{id: int @primary}}\n  S:\n    b: int\n    x: '{ty}'\n"
    );
    let doc = YamlParser.parse(&yaml).unwrap();
    let error = validate_document(&doc, None).err();
    error.map(|e| e.to_string()).unwrap_or_default()
}

#[test]
fn equality_of_dates_and_times_compares_instants() {
    let yaml = "domain: t\nvolume: {A: 1}\nentities:\n  A:\n    at: 'datetime @values(2024-01-01T00:00:00)'\n    d: 'date @values(2024-01-01)'\n    t: 'time @values(10:30:00)'\n    a: 'bool @derived(at == \"2024-01-01T00:00:00Z\")'\n    b: 'bool @derived(at == \"2024-01-01T01:00:00+01:00\")'\n    c: 'bool @derived(at == d)'\n    e: 'bool @derived(at in [\"2024-01-01T00:00:00Z\"])'\n    f: 'bool @derived(d in [\"2024-01-01T00:00:00\"])'\n    g: 'bool @derived(all_equal(at, d, \"2024-01-01\"))'\n    h: 'bool @derived(t == \"10:30\")'\n    i: 'bool @derived(not (at != d))'\n";
    let row = try_generate(yaml).unwrap().0.entities["A"].rows[0].clone();
    for name in ["a", "b", "c", "e", "f", "g", "h", "i"] {
        assert_eq!(row[name], Value::Bool(true), "{name}");
    }
}

#[test]
fn auto_refuses_bounds_that_it_cannot_follow() {
    for (ty, bound) in [
        ("int @auto @min(50)", "@min"),
        ("int @auto @emax(b)", "@emax"),
        ("int @primary @auto @range(5..9)", "@range"),
        ("datetime @auto @max(2024-01-01)", "@max"),
        ("int @auto @multiple_of(10)", "@multiple_of"),
    ] {
        let error = validation_error(ty);
        let expected = format!("@auto sets the values, so it cannot follow {bound}");
        assert!(error.contains(&expected), "{ty}: {error:?}");
    }
    assert_eq!(validation_error("float @auto @range(5..9)"), "");
}

#[test]
fn a_list_literal_is_the_default_of_a_list() {
    let texts = |items: &[&str]| items.iter().map(|s| Value::String(s.to_string())).collect();
    let cases: [(&str, Vec<Value>); 5] = [
        ("[string]? @default([a, b])", texts(&["a", "b"])),
        (
            r#"[string]? @default(["a, b", 02])"#,
            texts(&["a, b", "02"]),
        ),
        ("[enum(a, b)]? @default([b])", texts(&["b"])),
        (
            "[int]? @default([1, 2])",
            vec![Value::Int(1), Value::Int(2)],
        ),
        ("[int]? @default([])", vec![]),
    ];
    for (ty, items) in cases {
        assert_eq!(validation_error(ty), "", "{ty}");
        let ty = format!("{ty} @null_rate(1.0)");
        assert!(
            sample(3, &ty)
                .iter()
                .all(|v| *v == Value::List(items.clone())),
            "{ty}"
        );
    }
    let yaml = "domain: t\nvolume: {U: 3, A: 3}\nentities:\n  U: {id: 'int @primary @auto'}\n  A: {x: '[->U] @default([1, 3]) @null_rate(1.0)'}\n";
    let is_ref = |item: &Value| matches!(item, Value::Ref(target, _) if target == "U");
    for row in &try_generate(yaml).unwrap().0.entities["A"].rows {
        assert!(
            matches!(&row["x"], Value::List(items) if items.len() == 2 && items.iter().all(is_ref))
        );
    }
    for (ty, message) in [
        ("[int] @default([1, a])", "@default: a is not a number"),
        ("[string(2)] @default([ab, abc])", "@default: abc"),
        ("[enum(a, b)] @default([a, c])", "@default: c is not one of"),
        ("[[int]] @default([[1]])", "a list of lists can only be []"),
    ] {
        let error = validation_error(ty);
        assert!(error.contains(message), "{ty}: {error:?}");
    }
}

#[test]
fn a_computed_null_in_a_field_that_is_not_nullable_is_reported() {
    let yaml = "domain: t\nvolume: {A: 4}\nentities:\n  A:\n    k: 'enum(a, b) @values(a)'\n    n: 'int? @null_rate(1.0)'\n    d: 'int @derived(n)'\n    m: 'string @map(k, b=x)'\n    own: 'string @values(q) @map(own, r=s)'\n    ok: 'int? @derived(n)'\n    opt: 'int @optional @derived(n)'\n    any: 'json @derived(n)'\n    full: 'string @map(k, a=x)'\n";
    let (_, warnings) = try_generate(yaml).unwrap();
    let message = "the computed value is null, but the type is not nullable (4 row(s))";
    let expected = ["d", "m", "own"].map(|name| format!("A.{name}: {message}"));
    assert_eq!(
        warnings.into_iter().collect::<BTreeSet<_>>(),
        BTreeSet::from(expected)
    );
}
