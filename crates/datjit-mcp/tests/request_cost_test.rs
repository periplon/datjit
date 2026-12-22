//! Requests that cost far more than their size suggests: many retries, long lists and texts,
//! deep nesting. Each must be answered, by a result or by a refusal, within a limit that only
//! a runaway computation exceeds.

use std::io::Cursor;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use datjit::DatjitService;
use datjit_mcp::{serve, McpOptions, MAX_GENERATION_WORK};
use serde_json::{json, Value};

/// Release builds answer within seconds; the rest is for debug builds on busy machines.
const TIME_LIMIT: Duration = Duration::from_secs(120);

/// Call `tool` on a fresh server. Returns the text of the answer and its `isError` flag.
fn answer(tool: &str, schema: &str) -> (String, bool) {
    let request = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": tool, "arguments": { "schema": schema } }
    });
    let (tx, rx) = mpsc::channel();
    // A thread that overruns the limit is abandoned and dies with the test process.
    thread::spawn(move || {
        let mut out = Vec::new();
        let served = serve(
            Cursor::new(format!("{request}\n")),
            &mut out,
            &DatjitService::new_default(),
            McpOptions {
                version: "test".into(),
            },
        );
        let _ = tx.send(served.map(|()| out));
    });
    let out = rx
        .recv_timeout(TIME_LIMIT)
        .unwrap_or_else(|e| panic!("no answer within {TIME_LIMIT:?}: {e}"))
        .expect("serve");
    let response: Value = serde_json::from_slice(&out).expect("json");
    let result = &response["result"];
    (
        result["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("no text in {response}"))
            .to_string(),
        result["isError"].as_bool().expect("isError"),
    )
}

fn start(text: &str) -> String {
    text.chars().take(300).collect()
}

fn assert_work_limited(schema: &str) {
    let (text, is_error) = answer("generate", schema);
    let expected = format!("work limit of {MAX_GENERATION_WORK} steps exceeded");
    assert!(is_error && text.contains(&expected), "{}", start(&text));
}

fn assert_generated(schema: &str) {
    let (text, is_error) = answer("generate", schema);
    assert!(!is_error, "{}", start(&text));
}

fn assert_refused(schema: &str, reason: &str) {
    let (text, is_error) = answer("generate", schema);
    assert!(is_error && text.contains(reason), "{}", start(&text));
}

fn assert_valid(schema: &str) {
    let (text, _) = answer("validate", schema);
    assert!(text.starts_with("schema is valid"), "{}", start(&text));
}

fn one_entity(rows: usize, fields: &str, rules: &str) -> String {
    format!(
        "domain: d\nvolume: {{E: {rows}}}\nentities:\n  E:\n    id: uuid @primary\n{fields}{rules}"
    )
}

/// `P` rows that point to `U`, which lists them in the reverse collection `ps`.
fn reverse(users: usize, posts: usize, user: &str, post: &str) -> String {
    format!(
        "domain: d\nvolume: {{U: {users}, P: {posts}}}\nentities:\n  U:\n    id: uuid @primary\n    ps: '[P]'\n{user}  P:\n    id: uuid @primary\n    u: ->U\n    a: int @range(1..9)\n{post}"
    )
}

#[test]
fn retries_of_a_large_row() {
    assert_refused(
        &one_entity(
            1,
            "    f: '[int] @count(200000)'\n    n: int @range(1..5)\n",
            "rules:\n  - E.n > 10 @strict\n",
        ),
        "rule 'E.n > 10' still violated by row 1",
    );
}

#[test]
fn retries_for_a_rare_match_in_every_row() {
    let names: String = (0..5).map(|i| format!("    f{i}: person.full\n")).collect();
    assert_work_limited(&one_entity(
        100_000,
        &format!("    n: int @range(1..100)\n{names}"),
        "rules:\n  - E.n == 7 @strict\n",
    ));
}

#[test]
fn retries_of_a_large_unique_value() {
    assert_refused(
        &one_entity(2, "    f: '[enum(a)] @count(1000000) @unique'\n", ""),
        "@unique needs 2 different values",
    );
}

#[test]
fn aggregate_over_all_siblings_in_every_row() {
    let field = "    t: int @derived(sum(u.ps.a))\n";
    assert_generated(&reverse(1, 8_000, "", field));
}

#[test]
fn collection_read_through_its_own_items() {
    let field = "    n: int @derived(count(ps.u.ps))\n";
    assert_generated(&reverse(1, 8_000, field, ""));
}

#[test]
fn rule_with_an_aggregate_over_all_siblings() {
    let rule = "rules:\n  - P.a <= sum(P.u.ps.a)\n";
    assert_generated(&reverse(1, 20_000, "", rule));
}

/// The total is computed once per user, so this ordinary schema stays far below the limit.
#[test]
fn share_of_a_total_at_the_row_cap() {
    let field = "    t: float @derived(a / sum(u.ps.a))\n";
    assert_generated(&reverse(1_000, 95_000, "", field));
}

/// Neither limit sees the size of a class, so drawing from it must not list its characters.
#[test]
fn pattern_with_a_large_character_class() {
    let field = "    f: string @pattern(\"^[\u{a1}-\u{10FFFF}]{1000}$\")\n";
    let (text, is_error) = answer("generate", &one_entity(1_000, field, ""));
    assert!(!is_error, "{}", start(&text));
}

fn variants(count: usize) -> String {
    let names: Vec<String> = (0..count).map(|i| format!("v{i}")).collect();
    names.join(",")
}

/// A long list costs its length once, not for every value.
#[test]
fn long_lists_of_values_at_the_row_cap() {
    let long = variants(50_000);
    let half = variants(20_000);
    let weights: Vec<String> = (0..20_000).map(|i| format!("v{i}: {}", i % 7)).collect();
    let weights = weights.join(", ");
    for field in [
        format!("enum({long})"),
        format!("string @values({long})"),
        format!("string @values({half}) @dist(weighted, {{{weights}}})"),
        format!("[enum({long})] @count(1)"),
        format!("(enum({long}), int)"),
        format!("string @pattern(\"({})\")", long.replace(',', "|")),
    ] {
        assert_generated(&one_entity(90_000, &format!("    f: '{field}'\n"), ""));
    }
}

#[test]
fn named_enums_and_reusable_types_with_many_values_at_the_row_cap() {
    let long = variants(50_000);
    let schema = one_entity(90_000, "    f: C\n    g: T\n", "");
    let shared = format!("enums:\n  C: [{long}]\ntypes:\n  T:\n    v: 'C @dist(uniform)'\n");
    assert_generated(&schema.replace("entities:", &format!("{shared}entities:")));
}

#[test]
fn membership_in_long_lists_at_the_row_cap() {
    let ints: Vec<String> = (0..19_000).map(|i| i.to_string()).collect();
    let texts: Vec<String> = ints.iter().map(|i| format!("\"{i}\"")).collect();
    let fields = format!(
        "    n: int\n    a: 'bool @derived(n in [{}])'\n    b: 'bool @derived(id in [{}])'\n",
        ints.join(", "),
        texts.join(", ")
    );
    assert_generated(&one_entity(90_000, &fields, ""));
}

#[test]
fn lists_that_are_read_for_every_row_count_as_work() {
    let names = vec!["n"; 19_000].join(", ");
    let member = format!("    n: int\n    a: 'bool @derived(id in [{names}])'\n");
    let union = format!("    f: '{}'\n", vec!["int"; 60_000].join(" | "));
    for fields in [member, union] {
        assert_work_limited(&one_entity(90_000, &fields, ""));
    }
}

#[test]
fn long_text_in_expressions_and_prompts_counts_as_work() {
    let text = "z".repeat(400_000);
    let prompts = format!(
        "    l: '[string] @count(100) @llm(\"{}\")'\n",
        &text[..100_000]
    );
    assert_work_limited(&one_entity(1_000, &prompts, ""));
    let mapped = format!("    t: 'string @map(id, default={})'\n", &text[..2_800]);
    assert_work_limited(&one_entity(90_000, &mapped, ""));
    for expr in [
        format!("len(slug(\"{text}\"))"),
        format!("len(\"{text}\" + id)"),
        format!("if(id == \"{text}\", 1, 2)"),
    ] {
        let field = format!("    b: 'int @derived({expr})'\n");
        assert_work_limited(&one_entity(99_000, &field, ""));
    }
}

#[test]
fn long_text_set_by_a_cross_row_rule_is_refused() {
    let rules = format!(
        "rules:\n  - cross_row:\n      entity: E\n      check: all_equal(v)\n      \
         on_violation:\n        set: {{E.t: '\"{}\"'}}\n        error: bad\n",
        "z".repeat(100_000)
    );
    let schema = one_entity(90_000, "    v: enum(x, y)\n    t: string\n", &rules);
    assert_refused(&schema, "exceeds cap");
}

#[test]
fn wide_request_at_the_row_cap_is_generated() {
    let mut fields: String = (0..10)
        .map(|i| format!("    f{i}: int @range(1..9)\n"))
        .collect();
    fields.push_str("    name: person.full\n    at: date\n    twice: int @derived(f0 * 2)\n");
    let rules: String = (0..10)
        .map(|i| format!("  - E.f{i} >= 1 @strict\n"))
        .collect();
    let schema = one_entity(100_000, &fields, &format!("rules:\n{rules}"));
    let (text, is_error) = answer("generate", &schema);
    assert!(!is_error, "{}", start(&text));
}

#[test]
fn path_through_a_union_of_equal_types() {
    let path = "a.".repeat(40);
    assert_valid(&format!(
        "domain: d\nvolume: {{E: 1}}\ntypes:\n  T:\n    v: int\n    a: '[T] | [T]'\nentities:\n  E:\n    id: uuid @primary\n    f: T\n    g: int? @derived(f.{path}v)\n"
    ));
}

#[test]
fn deeply_nested_yaml_flow_sequence() {
    let nested = format!("{}{}", "[".repeat(200_000), "]".repeat(200_000));
    let (text, _) = answer("validate", &format!("domain: d\nx: {nested}\n"));
    assert!(text.contains("yaml"), "{}", start(&text));
}

#[test]
fn schemas_with_thousands_of_parts_validate() {
    let mut chain = String::from("domain: d\nentities:\n  E0:\n    id: uuid @primary\n");
    for i in 1..9_000 {
        chain.push_str(&format!(
            "  E{i}:\n    id: uuid @primary\n    r: ->E{}\n",
            i - 1
        ));
    }
    let rules = "  - E.n > 0\n".repeat(30_000);
    let mut star = String::from("domain: d\nentities:\n  U:\n    id: uuid @primary\n");
    let mut spokes = String::new();
    for i in 0..5_000 {
        star.push_str(&format!("    p{i}: '[P{i}]'\n"));
        spokes.push_str(&format!("  P{i}:\n    id: uuid @primary\n    u: ->U\n"));
    }
    star.push_str(&spokes);
    for schema in [
        &chain,
        &one_entity(1, "    n: int\n", &format!("rules:\n{rules}")),
        &star,
    ] {
        assert_valid(schema);
        let (text, is_error) = answer("inspect", schema);
        assert!(!is_error && text.starts_with('{'), "{}", start(&text));
    }
}
