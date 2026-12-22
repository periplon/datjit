//! Schemas made to be expensive must be checked, or rejected, quickly.

use std::fmt::Write;
use std::time::{Duration, Instant};

use datjit_core::introspect::{
    build_dependency_graph, build_schema_summary, diff_schema_summaries,
};
use datjit_core::model::tool_inference::infer_document_tools;
use datjit_core::ports::DdlParser;
use datjit_core::validate::{lint_document, validate_document};
use datjit_parser::yaml_parser::YamlParser;

/// Far more than an unoptimised build needs, and far less than quadratic work would take.
const LIMIT: Duration = Duration::from_secs(10);

/// Run every check on `yaml` and return the validation error, if any.
fn check(name: &str, yaml: &str) -> Option<String> {
    let start = Instant::now();
    let result = YamlParser.parse(yaml).and_then(|doc| {
        lint_document(&doc);
        infer_document_tools(&doc);
        build_dependency_graph(&doc);
        let summary = build_schema_summary(&doc, None, None);
        diff_schema_summaries(&summary, &summary);
        validate_document(&doc, None)
    });
    let elapsed = start.elapsed();
    assert!(elapsed < LIMIT, "{name} took {elapsed:?}");
    result.err().map(|e| e.to_string())
}

fn lines(count: usize, line: impl Fn(usize) -> String) -> String {
    (0..count).fold(String::new(), |mut text, i| {
        let _ = writeln!(text, "{}", line(i));
        text
    })
}

const ENTITY: &str = "entities:\n  E:\n    id: uuid @primary\n";

#[test]
fn test_paths_through_types_that_branch() {
    let types = "domain: d\ntypes:\n  T: {v: int, a: '[T] | [T]'}\n";
    for steps in [1, 40, 5_000] {
        let path = ".a".repeat(steps);
        let yaml = format!("{types}{ENTITY}    f: T\n    g: int? @derived(f{path}.v)\n");
        assert_eq!(check("doubling path", &yaml), None);
        let yaml = format!("{types}{ENTITY}    f: T\n    g: int? @derived(f{path}.w)\n");
        assert!(check("bad path", &yaml)
            .unwrap()
            .contains("unknown field w of T"));
    }

    // Every type leads to every other one.
    let members: Vec<String> = (0..150).map(|i| format!("[T{i}]")).collect();
    let types = lines(150, |i| format!("  T{i}: {{a: '{}'}}", members.join(" | ")));
    let path = ".a".repeat(20_000);
    let yaml =
        format!("domain: d\ntypes:\n{types}{ENTITY}    f: T0\n    g: int? @derived(f{path})\n");
    assert!(check("wide types", &yaml)
        .unwrap()
        .contains("too many types"));
}

#[test]
fn test_rules_over_many_entities() {
    let entities = lines(2_000, |i| format!("  E{i}: {{id: uuid @primary, f: int}}"));
    let words: Vec<String> = (0..4_000).map(|i| format!("w{i}")).collect();
    let bare = format!("  - f in [{}]\n", words.join(", "));
    let qualified = lines(2_000, |_| "  - E1.f > E2.f".into());
    let everywhere = lines(400, |_| "  - f > 0".into());
    for (name, rules) in [("words", bare), ("pairs", qualified), ("all", everywhere)] {
        let yaml = format!("domain: d\nentities:\n{entities}rules:\n{rules}");
        assert_eq!(check(name, &yaml), None);
    }
    let rules = lines(5_000, |_| "  - f > 0".into());
    let yaml = format!("domain: d\nentities:\n{entities}rules:\n{rules}");
    assert!(check("too many", &yaml).unwrap().contains("too many"));
}

#[test]
fn test_many_references_between_two_entities() {
    let lists = lines(4_000, |i| format!("    m{i}: '[F]'"));
    let refs = lines(4_000, |i| format!("    r{i}: ->E"));
    let yaml = format!("domain: d\n{ENTITY}{lists}  F:\n    id: uuid @primary\n{refs}");
    check("reverse references", &yaml);
}

#[test]
fn test_large_enums() {
    let names: Vec<String> = (0..20_000).map(|i| format!("v{i}")).collect();
    let enums = format!("domain: d\nenums:\n  X: [{}]\n", names.join(", "));
    let reversed: Vec<&str> = names.iter().rev().map(String::as_str).collect();
    let values = format!("    f: X @values({})\n", reversed.join(", "));
    let fields = lines(5_000, |i| {
        format!("    f{i}: X @default(v19999) @len(1..9) @dist(weighted, v19999=1)")
    });
    let rules = lines(2_000, |i| format!("  - f == \"z{i}\""));
    for (name, rest) in [
        ("values", values),
        ("fields", fields),
        ("rules", format!("    f: X\nrules:\n{rules}")),
    ] {
        assert_eq!(check(name, &format!("{enums}{ENTITY}{rest}")), None);
    }
}

#[test]
fn test_deep_nesting() {
    for (name, yaml) in [
        ("lists", "[".repeat(500_000)),
        ("maps", "{a: ".repeat(120_000)),
        (
            "list in entity",
            format!("domain: d\nentities: {}", "[".repeat(500_000)),
        ),
        (
            "types",
            format!("domain: d\n{ENTITY}    f: '{}'\n", "[".repeat(250_000)),
        ),
        (
            "unions",
            format!("domain: d\n{ENTITY}    f: '{}'\n", "(int | ".repeat(80_000)),
        ),
    ] {
        assert!(check(name, &yaml).is_some(), "{name}");
    }
}

#[test]
fn test_brackets_in_text_are_not_nesting() {
    let brackets = "[{".repeat(200);
    let yaml = format!(
        "# {brackets}
domain: \"{brackets}\"
entities:
  E: # {brackets}
    id: uuid @primary
    f:
      type: int
      description: |
        {brackets}

        {brackets}
      label: text {brackets}
        {brackets}
"
    );
    assert_eq!(check("text", &yaml), None);
}

#[test]
fn test_repeated_decorators() {
    let field = |n: usize| format!("domain: d\n{ENTITY}    f: int {}\n", "@min(1) ".repeat(n));
    assert_eq!(check("some", &field(60)), None);
    assert!(check("many", &field(60_000))
        .unwrap()
        .contains("more than 64 decorators"));
}

#[test]
fn test_nested_lists_multiply_elements() {
    let list = |levels: usize| format!("{}int{}", "[".repeat(levels), "]".repeat(levels));
    let maps = |levels: usize| format!("{}int{}", "{string: ".repeat(levels), "}".repeat(levels));
    let tower = |levels: usize| {
        let types = lines(levels, |i| format!("  T{i}: {{a: '[T{}]'}}", i + 1));
        format!("types:\n{types}  T{levels}: {{a: '[[[[[[[[int]]]]]]]]'}}\n")
    };
    let recursive = |field: &str| format!("types:\n  T0: {{v: int, a: {field}}}\n");
    let too_large = Some("elements, more than 1000000");
    for (name, types, field, expected) in [
        ("16 levels", String::new(), list(16), None),
        ("20 levels", String::new(), list(20), too_large),
        ("64 levels", String::new(), list(64), too_large),
        ("120 levels", String::new(), list(120), too_large),
        ("maps", String::new(), maps(64), too_large),
        (
            "union",
            String::new(),
            format!("{} | int", list(64)),
            too_large,
        ),
        (
            "nullable",
            String::new(),
            format!("{}?", list(64)),
            too_large,
        ),
        ("long", String::new(), "[int] @count(200000)".into(), None),
        (
            "longer",
            String::new(),
            "[int?]? @count(5000000)".into(),
            None,
        ),
        (
            "never",
            String::new(),
            format!("{} @count(0)", list(64)),
            None,
        ),
        (
            "product",
            String::new(),
            "[[[int]]] @count(400000)".into(),
            too_large,
        ),
        ("types", tower(4), "T0".into(), None),
        ("more types", tower(14), "[T0]".into(), too_large),
        ("tree", recursive("'[T0] @count(0..1)'"), "T0".into(), None),
        ("chain", recursive("'T0?'"), "[T0]".into(), None),
        (
            "bush",
            recursive("'[T0] @count(9)'"),
            "T0".into(),
            too_large,
        ),
    ] {
        let yaml = format!("domain: d\n{types}{ENTITY}    f: '{field}'\n");
        let error = check(name, &yaml);
        match expected {
            None => assert_eq!(error, None, "{name}"),
            Some(text) => {
                let error = error.expect(name);
                assert!(
                    error.contains(text) && error.contains("E.f"),
                    "{name}: {error}"
                );
            }
        }
    }
}

#[test]
fn test_aliases_that_multiply() {
    let expansion = |fields: usize, users: usize| {
        let fields = lines(fields, |i| format!("    f{i}: int"));
        let users = lines(users, |i| format!("  F{i}: *e"));
        format!("domain: d\nentities:\n  E: &e\n    id: uuid @primary\n{fields}{users}")
    };
    assert_eq!(check("shared fields", &expansion(20, 200)), None);
    for (fields, users) in [(4_000, 1_000), (20_000, 9_000)] {
        let error = check("aliases", &expansion(fields, users)).unwrap();
        assert!(error.contains("aliases (*name) repeat too much"), "{error}");
    }

    let long = "x".repeat(100_000);
    let users = lines(10_000, |i| format!("  k{i}: *t"));
    let yaml = format!("domain: &t {long}\nenums:\n{users}");
    assert!(check("long text", &yaml).unwrap().contains("aliases"));

    // Text with asterisks but no aliases is as large as it looks.
    let fields = lines(20_000, |i| format!("    f{i}: int @derived(id_ * {i})"));
    let yaml = format!("domain: d\nentities:\n  E:\n    id_: int @primary\n{fields}");
    assert_eq!(check("products", &yaml), None);
}

#[test]
fn test_brackets_after_any_line_break() {
    for end in ["\n", "\r", "\r\n", "\u{85}", "\u{2028}", "\u{2029}"] {
        let yaml = format!("# c{end}{}", "[a: ".repeat(130_000));
        let error = check("line break", &yaml).unwrap();
        assert!(error.contains("brackets nested deeper"), "{end:?}: {error}");
    }
}

#[test]
fn test_index_names_that_differ_only_in_case() {
    // 2^13 spellings of one name.
    let name = |i: usize| -> String {
        let spell = |bit: usize| if (i >> bit) & 1 == 1 { 'A' } else { 'a' };
        (0..13).map(spell).collect()
    };
    let fields = lines(8_000, |i| format!("    {}: int @index", name(i)));
    let yaml = format!("domain: d\n{ENTITY}{fields}");
    assert_eq!(check("index names", &yaml), None);

    let doc = YamlParser.parse(&yaml).unwrap();
    let names: Vec<&str> = doc.entities["E"]
        .indexes
        .iter()
        .map(|i| i.name.as_str())
        .collect();
    let base = "idx_e_aaaaaaaaaaaaa";
    assert_eq!(names[0], base);
    assert_eq!(names[1], format!("{base}_2"));
    assert_eq!(names[7_999], format!("{base}_8000"));
}

#[test]
fn test_many_groups_and_polymorphic_references() {
    let groups = lines(120_000, |i| format!("      g{i}: [id]"));
    let yaml = format!("domain: d\n{ENTITY}    _coherence:\n{groups}");
    assert_eq!(check("coherence groups", &yaml), None);

    let fields = lines(45_000, |i| format!("    p{i}: \"->A | ->B\""));
    let targets = "  A: {id: int @id}\n  B: {id: int @id}\n";
    let yaml = format!("domain: d\n{ENTITY}{fields}{targets}");
    assert_eq!(check("polymorphic references", &yaml), None);
}

#[test]
fn test_types_that_hold_each_other() {
    let chain = lines(14_000, |i| format!("  T{i}: {{a: 'T{}'}}\n", i + 1));
    let yaml = format!("domain: d\ntypes:\n{chain}  T14000: {{v: int}}\n{ENTITY}");
    assert_eq!(check("chain of types", &yaml), None);

    // Every field stands for all the references of its type.
    let references = lines(6_000, |i| format!("    r{i}: ->A?"));
    let fields = lines(6_000, |i| format!("    f{i}: T"));
    let target = "  A: {id: int @id}\n";
    let yaml = format!("domain: d\ntypes:\n  T:\n{references}{ENTITY}{fields}{target}");
    let error = check("references in types", &yaml).unwrap();
    assert!(error.contains("too many nested types"), "{error}");

    let few = lines(50, |i| format!("    f{i}: T"));
    let references = lines(20, |i| format!("    r{i}: ->A?"));
    let yaml = format!("domain: d\ntypes:\n  T:\n{references}{ENTITY}{few}{target}");
    assert_eq!(check("some references in types", &yaml), None);
}

#[test]
fn test_many_values_of_a_long_union() {
    let types = "int | ".repeat(25_000);
    let values = "true, ".repeat(25_000);
    let yaml = format!("domain: d\n{ENTITY}    x: \"{types}bool @values({values})\"\n");
    assert_eq!(check("values of a union", &yaml), None);
}

#[test]
fn test_long_names() {
    let name = "N".repeat(1_025);
    let yaml = format!("domain: d\nentities:\n  ? {name}\n  : {{id: int @id}}\n");
    let error = check("long name", &yaml).unwrap();
    assert!(error.contains("longer than 1024 bytes"), "{error}");

    let long = "v".repeat(5_000);
    let values: String = (0..10).map(|i| format!("{long}{i}, ")).collect();
    let rules = lines(100, |i| format!("  - e == 'z{i}'"));
    let yaml = format!("domain: d\nenums:\n  X: [{values}]\n{ENTITY}    e: X\nrules:\n{rules}");
    let doc = YamlParser.parse(&yaml).unwrap();
    let warnings = lint_document(&doc);
    assert_eq!(warnings.len(), 100);
    assert!(warnings.iter().all(|warning| warning.len() < 2_000));
}

#[test]
fn test_literals_that_are_expensive_to_compare() {
    let shared = |first: &str, users: usize| {
        let users = lines(users, |i| format!("    s{i}: *a"));
        format!("domain: d\n{ENTITY}    s: &a '{first}'\n{users}")
    };
    let stars = "b*".repeat(1_500);
    let value = "b".repeat(3_100);
    let yaml = shared(
        &format!("string @pattern(\"{stars}\") @values({value})"),
        150,
    );
    assert_eq!(check("shared pattern", &yaml), None);

    let value = "b".repeat(400_000);
    let yaml = shared(
        &format!("string @pattern(\"b*b{{1000}}\") @values({value})"),
        0,
    );
    assert_eq!(check("repeat count", &yaml), None);

    let dates = "date | ".repeat(62);
    let values = "a, ".repeat(170_000);
    let yaml = shared(&format!("{dates}string @values({values})"), 0);
    assert_eq!(check("values of a union", &yaml), None);

    let types = "int | ".repeat(40_000);
    let pattern = "x".repeat(9_000);
    let yaml = shared(&format!("{types}bool @pattern(\"{pattern}\")"), 0);
    assert_eq!(check("pattern on a union", &yaml), None);
}
