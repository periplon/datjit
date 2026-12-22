//! Mistakes in a schema must be reported, not ignored.

use datjit_core::model::tool_inference::infer_tools;
use datjit_core::model::{
    DdlDocument, Decorator, Distribution, Expression, LiteralValue, LlmOverrides, RuleExpression,
};
use datjit_core::plan::topological_sort;
use datjit_core::ports::DdlParser;
use datjit_core::render::{render_decorator, render_field_type, render_type};
use datjit_core::temporal::parse_temporal_utc;
use datjit_core::types::{EnumRef, ReferenceType, TypeExpr};
use datjit_core::validate::{lint_document, validate_document};
use datjit_parser::decorator_parser::{parse_decorator, split_type_and_decorators_checked};
use datjit_parser::type_parser::parse_type;
use datjit_parser::yaml_parser::YamlParser;

fn load(yaml: &str) -> Result<DdlDocument, String> {
    let doc = YamlParser.parse(yaml).map_err(|e| e.to_string())?;
    validate_document(&doc, None).map_err(|e| e.to_string())?;
    Ok(doc)
}

/// A document with a `User`, an `Order` and room for one more field and top-level section.
fn shop(order_field: &str, sections: &str) -> String {
    format!(
        "domain: shop
entities:
  User:
    id: uuid @primary
    name: string
    age: int
  Order:
    _meta: \"@timestamps\"
    id: uuid @primary
    user: ->User
    amount: int
    due: date
    status: enum(open, closed)
    extra: {order_field}
{sections}
"
    )
}

fn check(cases: &[(&str, &str)], yaml: impl Fn(&str) -> String) {
    for (case, expected) in cases {
        let result = load(&yaml(case)).map(|_| ());
        match (result, *expected) {
            (Ok(()), "ok") => {}
            (Err(e), expected) if expected != "ok" && e.contains(expected) => {}
            (result, expected) => panic!("{case}: expected {expected:?}, got {result:?}"),
        }
    }
}

#[test]
fn test_decorator_arguments() {
    let cases = [
        ("int @unique()", "takes no arguments"),
        ("int @index(btree)", "takes no arguments"),
        ("int @range", "requires arguments"),
        ("int @min()", "requires arguments"),
        ("int @min(1, 2)", "takes 1 argument"),
        ("int @max (8)", "after a decorator"),
        ("int @optional nonsense", "after a decorator"),
        ("int @values(1,,2)", "empty argument"),
        ("int @values(1, 2,)", "ok"),
        ("int @null_rate(often)", "not a number"),
        ("int @compute(1)", "mapping form"),
        ("int @range(1..abc)", "invalid bound"),
        ("date @range(2024-13-01..now)", "invalid bound"),
        ("date @range('2024-01-01'..now+3m)", "ok"),
        ("string @len(1..<1)", "empty range"),
        ("string @render(html)", "unknown mode"),
        ("string @profile(edge)", "unknown mode"),
        ("enum(a, b) @coverage", "ok"),
        ("string @dirty(rate=0.1, tpyo)", "unknown kind"),
        ("string @dirty(rate=3)", "between 0 and 1"),
        ("string @llm('x', temprature: 1)", "unexpected LLM argument"),
        ("date @after(due, 3, 4)", "at most 2"),
        ("date @correlated(amount, q=0.5)", "r=value"),
        ("float @dist(normal, 5, 2)", "unexpected argument"),
        ("float @dist(normal, sigm=2)", "unexpected argument"),
        ("float @dist(normal, mu=x)", "not a number"),
        ("float @dist(normal, mean=5, sd=2)", "ok"),
        ("float @dist(bimodal, peaks=20,80)", "ok"),
        ("float @dist(bimodal, peaks=(20,80))", "ok"),
        ("float @dist(bimodal, peaks=20)", "takes 2 argument"),
        ("enum(a, b) @dist(weighted, {a: 1, b: x})", "not a number"),
        ("enum(a, b) @dist(weighted, {a: 1, c: 2})", "not one of"),
        ("enum(a, 'b-1') @dist(weighted, a=1, 'b-1'=2)", "ok"),
        ("enum(a, b) @dist(70, 20, 10)", "3 weights for 2 values"),
    ];
    check(&cases, |field| shop(&format!("\"{field}\""), ""));
}

#[test]
fn test_unknown_names_in_field_decorators() {
    let cases = [
        ("int @min(amuont)", "unknown field amuont"),
        ("int @min(amount)", "ok"),
        ("date @after(created)", "unknown field created"),
        ("date @after(created_at)", "ok"),
        ("string @from(nme)", "unknown field nme"),
        ("string @lookup(user, nme)", "unknown field nme"),
        ("string @lookup(user, name)", "ok"),
        ("string @lookup(amount, name)", "not a reference"),
        ("int @dependent_required(nope)", "unknown field nope"),
        ("int @derived(amount * 2)", "ok"),
        ("int @derived(User.age + user.age)", "ok"),
        ("int @derived(user.agee)", "unknown field agee"),
        ("int @derived(amount.cents)", "no fields to look up cents"),
        ("int @derived(amonut * 2)", "quote it if it is text"),
        ("int @derived(sqrt(amount))", "unknown function sqrt()"),
        ("int @derived(round())", "1 to 2 argument"),
        ("int @derived(extra + 1)", "Order.extra -> Order.extra"),
    ];
    check(&cases, |field| shop(&format!("\"{field}\""), ""));
}

#[test]
fn test_decorators_without_meaning_in_reusable_types() {
    let cases = [
        (
            "int @unique",
            "@unique is not supported on fields of reusable",
        ),
        ("int @primary", "@primary is not supported on"),
        ("int @id", "@id is not supported on"),
        ("enum(p, q) @coverage(all)", "@coverage is not supported on"),
        (
            "int? @dependent_required(other)",
            "@dependent_required is not supported on",
        ),
        ("int @auto", "@auto is only supported on date"),
        ("string @auto", "@auto is only supported on date"),
        ("datetime @auto @immutable", "ok"),
        ("date? @auto", "ok"),
        ("uuid @auto", "ok"),
        ("[int] @unique_items", "ok"),
    ];
    check(&cases, |field| {
        shop(
            "Part",
            &format!("types:\n  Part:\n    other: int?\n    part: \"{field}\""),
        )
    });
}

#[test]
fn test_pattern_has_a_match_of_the_allowed_length() {
    let cases = [
        ("[date?] @len(0..0) @not_empty", "@not_empty contradicts"),
        ("string @len(0..3) @not_empty", "ok"),
        (
            "string(3) @len(5..8)",
            "at least 5 characters but allows at most 3",
        ),
        ("[string(3)] @len(5..8)", "ok"),
        (
            "string @pattern('{AAA}-{000}') @len(3..4)",
            "no match with 3 to 4",
        ),
        ("string @pattern('{AAA}-{000}') @len(7..9)", "ok"),
        ("string(6) @pattern('{AAA}-{000}')", "no match with 0 to 6"),
        ("string(6) @pattern('[a-z]+')", "ok"),
        (
            "string @pattern('(ab){2,3}') @len(5..5)",
            "no match with 5 to 5",
        ),
        ("string @pattern('(ab){2,3}') @len(5..6)", "ok"),
        ("string @pattern('{word}') @len(9..20)", "no match with"),
        ("string @pattern('A{seq}') @len(4..8)", "ok"),
        (
            "string @pattern('[a-c]{1,3}') @len(4..5000)",
            "no match with",
        ),
        ("[string] @pattern('{AAA}') @len(1..2)", "ok"),
        ("[string(2)] @pattern('{AAA}')", "no match with 0 to 2"),
        ("string @pattern('') @not_empty", "at least 1"),
    ];
    check(&cases, |field| shop(&format!("\"{field}\""), ""));
}

#[test]
fn test_literals_on_references_name_one_row() {
    let cases = [
        ("->User? @default('x')", "ok"),
        ("->User @values(a, b)", "ok"),
        ("[->User] @values(a, b)", "ok"),
        ("->self? @default('x')", "ok"),
        (
            "->[User] @default('x')",
            "@default does not fit a reference",
        ),
        ("<->User @default('x')", "@default does not fit a reference"),
        (
            "[->User]? @default('x')",
            "@default does not fit a reference",
        ),
        ("->User | ->Order @default('x')", "@default does not fit"),
        ("->User | ->Order @values(a, b)", "@values does not fit"),
        ("->User | ->Order? @default(null)", "ok"),
        ("[int]? @default(1)", "ok"),
    ];
    check(&cases, |field| shop(&format!("\"{field}\""), ""));
}

#[test]
fn test_rules() {
    let cases = [
        ("Order.amount > 0 @strict", "ok"),
        ("Order.amount in 1..3", "ok"),
        ("Order.status in [open, closed]", "ok"),
        ("not Order.amount == 3", "ok"),
        (
            "if Order.status == \\\"open\\\" then Order.amount > 0",
            "ok",
        ),
        ("if Order.amount > 0", "missing 'then'"),
        ("Order.amount > 0 @sometimes", "unknown rule modifier"),
        ("Order.amount > 0 @probability(1.5)", "between 0.0 and 1.0"),
        ("Order.amuont > 0", "unknown field amuont"),
        ("Ordr.amount > 0", "unknown entity or field Ordr"),
        ("amount > 0", "ok"),
        ("1 < 2", "references no field"),
        ("unique(Order.user, Order.due)", "ok"),
        ("unique(Order.user, Order.nope)", "unknown field nope"),
        ("unique(user, due)", "Entity.field"),
        ("Order.amount >", "rule #1"),
    ];
    check(&cases, |rule| shop("int", &format!("rules: [\"{rule}\"]")));
}

#[test]
fn test_unknown_keys_and_names_in_blocks() {
    let cases = [
        ("volumes: {User: 3}", "unknown key 'volumes'"),
        ("volumes: {User: 3}", "mcp_tools, x-*)"),
        ("x-shared: &shared [1, {any: thing}]\nx-: *shared", "ok"),
        ("generation: {x-a: 1}", "unknown key 'x-a'"),
        ("volume: {Usr: 3}", "unknown entity Usr"),
        ("generation: {sed: 3}", "unknown key 'sed'"),
        ("generation: {llm: {modle: x}}", "unknown key 'modle'"),
        ("generation: {llm: {temperature: hot}}", "expected a number"),
        (
            "enums: {E: [{value: a, wieght: 2}]}",
            "unknown key 'wieght'",
        ),
        ("enums: {E: [{value: a, weight: -2}]}", "negative"),
        (
            "rules: [{assert: \"Order.amount > 0\", message: x}]",
            "unknown key 'message'",
        ),
        (
            "rules: [{assert: \"Order.amount > 0\", severity: warn, probability: 0.5}]",
            "not both",
        ),
        (
            "rules: [{cross_row: {entity: Ordr, check: \"count(amount) > 1\"}}]",
            "unknown entity Ordr",
        ),
        (
            "rules: [{cross_row: {entity: Order, group_by: usr, check: \"count(amount) > 1\"}}]",
            "unknown field usr",
        ),
        ("tools: {Order: {remove: disabled}}", "unknown key 'remove'"),
        (
            "tools: {Order: {update: {mutable: [nope]}}}",
            "unknown field nope",
        ),
        (
            "tools: {Order: {list: {filters: [created_at_after]}}}",
            "ok",
        ),
        ("tools: {Order: {delete: {strategy: disabled}}}", "ok"),
        ("tools: {Nope: {delete: disabled}}", "unknown entity Nope"),
        ("mcp_tools: {t: {desc: x}}", "unknown key 'desc'"),
        (
            "types: {T: {a: {type: int, lable: x}}}",
            "unknown key 'lable'",
        ),
        (
            "types: {T: {a: {type: int, fallback: 3}}}",
            "needs a default_chain",
        ),
        (
            "types: {T: {a: {type: int, compute: [{else: 1}, {when: \"a > 1\", value: 2}]}}}",
            "last branch",
        ),
        (
            "types: {T: {a: int}}\nenums: {T: [a]}",
            "both types: and enums:",
        ),
    ];
    check(&cases, |section| shop("int", section));
}

#[test]
fn test_entity_blocks() {
    let cases = [
        ("_meta: [timestamps]", "expected a string of decorators"),
        ("_meta: \"timestamps\"", "expected only decorators"),
        ("_coherence: {g: [id, nope]}", "unknown field nope"),
        (
            "_triggers: [{on: id, recomputes: [id]}]",
            "unknown key 'recomputes'",
        ),
        ("_triggers: [{on: nope}]", "unknown field nope"),
        ("_indexes: {i: {fields: [secret]}}", "@internal"),
        (
            "_indexes: {i: {fields: [updated_at]}}",
            "unknown field updated_at",
        ),
        (
            "_meta: \"@timestamps\"\n    _indexes: {i: {fields: [updated_at]}}",
            "ok",
        ),
        ("_id: int", "ok"),
    ];
    check(&cases, |block| {
        format!(
            "domain: t\nentities:\n  A:\n    id: uuid @primary\n    secret: string @unique @internal\n    {block}\n"
        )
    });
}

#[test]
fn test_bare_words_in_lists_are_strings_unless_they_name_a_field() {
    let yaml = shop(
        "\"bool @derived(status in [open, amount])\"",
        "rules: [\"Order.status in [open, closed]\"]",
    );
    let doc = load(&yaml).unwrap();
    let Decorator::Derived(Expression::InList { list, .. }) =
        &doc.entities["Order"].fields["extra"].decorators[0]
    else {
        panic!("expected a derived list test");
    };
    assert_eq!(
        list[0],
        Expression::Literal(LiteralValue::String("open".into()))
    );
    assert!(matches!(list[1], Expression::FieldRef(_)));
    let RuleExpression::Expr(rule) = &doc.rules[0].expression else {
        panic!("expected an expression rule");
    };
    assert_eq!(rule, r#"Order.status in ["open", "closed"]"#);
}

const BLOG: &str = "domain: blog
entities:
  User:
    id: uuid @primary
    posts: \"[Post] @count(0..5)\"
    post_count: int @derived(count(posts))
  Post:
    id: uuid @primary
    editor: ->User
    user: ->User
";

#[test]
fn test_list_of_a_referring_entity_is_a_reverse_has_many() {
    let doc = load(BLOG).unwrap();
    let posts = &doc.entities["User"].fields["posts"];
    assert_eq!(posts.inverse_field.as_deref(), Some("user"));
    assert!(matches!(
        &posts.type_expr,
        TypeExpr::Reference(ReferenceType::HasMany { target, .. }) if target == "Post"
    ));
    assert_eq!(topological_sort(&doc).unwrap(), ["User", "Post"]);
    // The name of the reference decides, so there is nothing to warn about.
    assert!(lint_document(&doc).is_empty());

    let unrelated = BLOG
        .replace("editor: ->User", "a: int")
        .replace("user: ->User", "b: int");
    let err = load(&unrelated).unwrap_err();
    assert!(err.contains("->[Post]"), "{err}");
}

#[test]
fn test_escapes_in_quoted_arguments() {
    let doc = load(&shop(
        "'string @values(\"say \\\"hi\\\"\", \"a\\\\b\")'",
        "",
    ))
    .unwrap();
    let field = &doc.entities["Order"].fields["extra"];
    assert_eq!(
        field.decorators,
        vec![Decorator::Values(vec!["say \"hi\"".into(), "a\\b".into()])]
    );
}

#[test]
fn test_lint_reports_what_has_no_effect() {
    let doc = load(&shop(
        "string @future_flag @cascade @timestamps",
        "generation: {id_format: ulid, null_strategy: never}",
    ))
    .unwrap();
    let warnings = lint_document(&doc).join("\n");
    for expected in [
        "unknown decorator @future_flag",
        "@cascade is not implemented",
        "@timestamps belongs in _meta",
        "(on Order.extra)",
        "generation.id_format",
    ] {
        assert!(warnings.contains(expected), "{expected}: {warnings}");
    }
    assert!(!warnings.contains("null_strategy"), "{warnings}");
    // `@deprecated` and `@examples` are documentation, as the spec says.
    for quiet in ["int", "string @deprecated @examples('a', 'b')"] {
        assert!(lint_document(&load(&shop(quiet, "")).unwrap()).is_empty());
    }

    // String fields inherit an entity-level `@llm`, so it is not reported.
    let entity_llm = load(
        "domain: d\nentities:\n  E:\n    _meta: '@llm(\"A hero\")'\n    id: uuid @primary\n    name: string\n",
    )
    .unwrap();
    assert_eq!(lint_document(&entity_llm), Vec::<String>::new());
}

#[test]
fn test_correlated_needs_ordered_fields() {
    let check = |fields: &str| {
        let schema = format!("domain: d\nentities:\n  E:\n    id: uuid @primary\n{fields}");
        load(&schema).map(|_| ()).map_err(|e| e.to_string())
    };
    assert_eq!(
        check("    a: int\n    x: date @correlated(a, r=0.5)\n"),
        Ok(())
    );
    assert_eq!(
        check("    a: enum(s, m)\n    x: currency.usd @correlated(a, r=-1)\n"),
        Ok(())
    );
    for (fields, expected) in [
        (
            "    a: string\n    x: int @correlated(a, r=1)\n",
            "but a is not one",
        ),
        (
            "    a: int\n    x: bool @correlated(a, r=1)\n",
            "but x is not one",
        ),
        ("    x: int @correlated(x, r=1)\n", "follow itself"),
        (
            "    a: int\n    x: int @derived(a) @correlated(a, r=1)\n",
            "sets the value",
        ),
    ] {
        let err = check(fields).unwrap_err();
        assert!(err.contains(expected), "{fields}: {err}");
    }
}

#[test]
fn test_bounds_must_fit_the_type() {
    let cases = [
        ("bool @range(1..5)", "needs a number, date or time type"),
        ("string @min(1)", "@min needs a number, date or time type"),
        ("uuid @emax(now)", "@emax needs a number"),
        ("(int, int) @range(1..5)", "@range needs a number"),
        ("[int] @range(1..5)", "ok"),
        ("int | string @range(1..5)", "ok"),
        ("json @range(1..5)", "ok"),
        ("int @range(2024-01-01..now)", "2024-01-01 is not a number"),
        ("currency.usd @min(now)", "now is not a number"),
        ("currency(EUR) @min(1.5)", "ok"),
        ("geo.lat @range(1..5)", "ok"),
        ("date @range(2020..now)", "ok"),
        ("person.dob @range(1970-01-01..now-18y)", "ok"),
        ("date @min(1.5)", "1.5 is not a date"),
        ("datetime @min(10:00)", "10:00 is not a date"),
        ("time @range(9..17)", "9 is not a time"),
        ("time @min(2024-01-01)", "2024-01-01 is not a time"),
        ("time @range(22:00..06:00)", "ok"),
        ("time @min(now-2h)", "ok"),
        ("int | date @min(2024-01-01)", "2024-01-01 is not a number"),
        ("date @min(due)", "use @after or @before"),
        ("int @min(due)", "due is not a number"),
        ("[int] @min(amount)", "needs a number type"),
        ("decimal(8,2) @max(amount)", "ok"),
    ];
    check(&cases, |field| shop(&format!("\"{field}\""), ""));
}

#[test]
fn test_date_windows() {
    let cases = [
        ("date @within(1y, due)", "ok"),
        ("date @within(2w, created_at)", "ok"),
        ("date @within(1h30m, due)", "ok"),
        ("date @within('7d', due)", "ok"),
        (
            "date @within(1 year, due)",
            "@within: not a duration: 1 year",
        ),
        ("date @within(1month, due)", "@within: not a duration"),
        ("date @within(-2w, due)", "must not be negative"),
        ("date @within(99999999999999999y, due)", "not a duration"),
        ("int @after(due)", "@after needs a date or datetime field"),
        ("[date] @before(due)", "@before needs a date"),
        ("string @after(due)", "ok"),
        ("date @after(amount)", "@after: amount is not a date"),
        ("date @before(user.age)", "@before: user.age is not a date"),
        ("date @before(user.name)", "ok"),
    ];
    check(&cases, |field| shop(&format!("\"{field}\""), ""));
}

#[test]
fn test_lookup_must_be_able_to_read_the_column() {
    let schema = |field: &str| {
        format!(
            "domain: d
entities:
  A:
    id: uuid @primary
    name: string
    secret: string @internal
  C:
    id: uuid @primary
    name: string
  B:
    id: uuid @primary
    a: ->A
    any: ->A | ->C
    own: int @internal
    extra: \"{field}\"
rules:
  - B.own > 0 @warn
"
        )
    };
    let cases = [
        ("string @lookup(a, name)", "ok"),
        ("string @lookup(any, name)", "use @derived(any.name)"),
        ("string @derived(any.name)", "ok"),
        ("string @lookup(a, secret)", "secret is @internal to A"),
        ("string @derived(a.secret)", "secret is @internal to A"),
        ("string @derived(A.secret)", "secret is @internal to A"),
        ("int @derived(own + B.own)", "ok"),
    ];
    check(&cases, schema);

    // Rows of a reverse collection are read before they lose their `@internal` fields.
    let collection = "domain: d
entities:
  A:
    id: uuid @primary
    items: '[B]'
    total: int @derived(sum(items.cost))
  B:
    id: uuid @primary
    a: ->A
    cost: int @internal
";
    if let Err(e) = load(collection) {
        assert!(!e.contains("@internal"), "{e}");
    }
}

#[test]
fn test_values_and_defaults_belong_to_the_enum() {
    let cases = [
        ("Tier @values(free)", "ok"),
        ("Tier @values(free, gold)", "@values: gold is not one of"),
        ("Tier? @default(pro)", "ok"),
        ("Tier? @default(null)", "ok"),
        ("Tier? @default(prro)", "@default: prro is not one of"),
        ("Tier? @default(007)", "ok"),
        ("Tier? @default(7)", "@default: 7 is not one of"),
        ("[Tier] @values(gold)", "@values: gold is not one of"),
        ("enum(a, b)? @default(c)", "@default: c is not one of"),
        ("string @default(gold)", "ok"),
    ];
    check(&cases, |field| {
        shop(
            &format!("\"{field}\""),
            "enums: {Tier: [free, pro, \"007\"]}",
        )
    });
}

#[test]
fn test_text_fields_keep_the_spelling_of_literals() {
    let default = |field: &str| {
        let doc = load(&shop(&format!("'{field}'"), "")).unwrap();
        let decorators = &doc.entities["Order"].fields["extra"].decorators;
        decorators.iter().find_map(|d| match d {
            Decorator::Default(value) => Some(value.clone()),
            _ => None,
        })
    };
    let text = |s: &str| Some(LiteralValue::String(s.into()));
    assert_eq!(default("string @default(02134)"), text("02134"));
    assert_eq!(default("string? @default(1.50)"), text("1.50"));
    assert_eq!(default("string @default(true)"), text("true"));
    assert_eq!(default("string @default(\"a (b)\")"), text("a (b)"));
    assert_eq!(default("address.zip @default(02134)"), text("02134"));
    assert_eq!(default("string? @default(null)"), Some(LiteralValue::Null));
    assert_eq!(
        default("int @default(02134)"),
        Some(LiteralValue::Int(2134))
    );
    assert_eq!(
        default("currency.usd @default(5)"),
        Some(LiteralValue::Int(5))
    );

    let doc = load(&shop("string @values(02134, 1.50)", "")).unwrap();
    assert_eq!(
        doc.entities["Order"].fields["extra"].decorators,
        [Decorator::Values(vec!["02134".into(), "1.50".into()])]
    );
}

#[test]
fn test_seq_is_a_name_in_expression_fields_only() {
    let cases = [
        ("string @derived(concat(status, '-', seq))", "ok"),
        ("int @derived(Order.seq)", "unknown field seq"),
        ("int @derived(user.seq)", "unknown field seq"),
        ("int @min(seq)", "unknown field seq"),
    ];
    check(&cases, |field| shop(&format!("\"{field}\""), ""));

    let mapping = "{type: int, default_chain: [amount, seq], when: seq > 1, fallback: seq}";
    assert!(load(&shop(mapping, "")).is_ok());
    let compute = "{type: int, compute: [{when: seq > 1, value: seq}, {else: 0}]}";
    assert!(load(&shop(compute, "")).is_ok());

    let rule = |rule: &str| load(&shop("int", &format!("rules: [\"{rule}\"]")));
    assert!(rule("Order.amount > seq").is_err());
    assert!(rule("seq > 1").is_err());

    let in_list = load(&shop("bool @derived(amount in [seq, open])", "")).unwrap();
    let Decorator::Derived(Expression::InList { list, .. }) =
        &in_list.entities["Order"].fields["extra"].decorators[0]
    else {
        panic!("not an in-list");
    };
    assert!(matches!(list[0], Expression::FieldRef(_)));
    assert!(matches!(list[1], Expression::Literal(_)));
}

#[test]
fn test_lint_reports_relations_without_effect() {
    let cases = [
        (
            "date @derived(due) @after(due)",
            "@after has no effect on a computed field",
        ),
        (
            "datetime @series(start=2024-01-01, interval=1d) @before(due)",
            "@before has no effect on a @series",
        ),
        (
            "date @derived(due) @within(3d, due)",
            "@within has no effect",
        ),
        ("date @after(due) @within(3d, due)", ""),
        (
            "job.title @from(status)",
            "no known way to derive job.title from enum(open, closed)",
        ),
        ("bool @from(amount)", "no known way to derive bool from int"),
        ("address.city @from(amount)", "no known way"),
        ("person.age @from(amount)", "no known way"),
        ("person.first @from(status)", "no known way"),
        ("person.first @from(status, user)", "no known way"),
        ("phone @from(amount, status)", ""),
        ("person.age @from(due)", ""),
        ("int @from(due)", ""),
        ("email @from(status)", ""),
        ("phone @from(status)", ""),
        ("string @from(due)", ""),
        ("date @from(due)", ""),
        (
            "job.title? @from(status) @values(x)",
            "@from has no effect together with @values",
        ),
        ("email @from(status) @pattern('{first}@x.io')", ""),
        (
            "email @from(status) @pattern('{AA}@x.io')",
            "together with @pattern",
        ),
    ];
    for (field, expected) in cases {
        let warnings = lint_document(&load(&shop(&format!("\"{field}\""), "")).unwrap());
        if expected.is_empty() {
            assert_eq!(warnings, Vec::<String>::new(), "{field}");
        } else {
            assert_eq!(warnings.len(), 1, "{field}: {warnings:?}");
            assert!(warnings[0].contains(expected), "{field}: {warnings:?}");
        }
    }
}

/// Decorators and settings that generation honours.
#[test]
fn test_lint_is_quiet_about_implemented_features() {
    let doc = load(&shop(
        "int @correlated(amount, r=0.8) @locale(de-DE)",
        "  Item:
    _meta: \"@soft_delete @versioned\"
    id: uuid @primary
generation: {null_strategy: never}",
    ))
    .unwrap();
    assert_eq!(lint_document(&doc), Vec::<String>::new());

    let inert =
        "generation: {locales: {en-US: 1}, id_format: ulid, date_format: x, currency_format: integer_cents}";
    let warnings = lint_document(&load(&shop("product.title @domain(food)", inert)).unwrap());
    assert_eq!(warnings.len(), 5, "{warnings:?}");
}

#[test]
fn test_literals_must_fit_the_field() {
    let cases = [
        ("int @default(abc)", "@default: abc is not a number"),
        ("int @default(true)", "true is not a number"),
        ("int @default(1.5)", "ok"),
        ("[int] @values(1, x)", "@values: x is not a number"),
        ("currency.usd @values(5, free)", "free is not a number"),
        ("bool @values(yes)", "yes is not true or false"),
        ("bool @default(1)", "ok"),
        ("bool @default(2)", "2 is not true or false"),
        ("date @default(now)", "now is not a date"),
        ("datetime @default(2024-01-01T10:00:00)", "ok"),
        ("time @values(09:00, 17:30:00)", "ok"),
        ("time @values(9)", "9 is not a time"),
        ("uuid @default(x)", "x is not a UUID"),
        ("json @default(x)", "ok"),
        ("int | bool @default(x)", "fits none of the types"),
        (
            "int @values(9) @range(1..5)",
            "@values: 9 is outside @range",
        ),
        ("int @values(1, 5) @range(1..5)", "ok"),
        ("int @values(5) @range(1..<5)", "5 is outside @range"),
        (
            "float? @default(0) @min(0.5)",
            "@default: 0 is outside @min",
        ),
        ("date @values(2024-02-01) @max(2024-01-31)", "outside @max"),
        (
            "datetime @values(2024-01-31T10:00:00) @max(2024-01-31)",
            "ok",
        ),
        ("time @values(23:00) @range(22:00..06:00)", "ok"),
        ("string(3) @values(abcd)", "longer than string(3)"),
        (
            "string @values(abcd) @len(1..3)",
            "abcd does not have the length",
        ),
        ("[string] @values(abcd) @len(1..3)", "ok"),
        (
            "enum(a, bb) @len(2)",
            "@len(2) does not fit the enum value a",
        ),
        (
            "Tier @derived(\\\"gold\\\")",
            "@derived: gold is not one of",
        ),
        (
            "Tier @map(status, open=free, closed=gold)",
            "@map: gold is not one of",
        ),
    ];
    check(&cases, |field| {
        shop(&format!("\"{field}\""), "enums: {Tier: [free, pro]}")
    });
}

#[test]
fn test_dates_in_expressions_need_quotes() {
    let cases = [
        ("Order.due > 2020-01-31", "write \"2020-01-31\""),
        ("Order.due > \\\"2020-01-31\\\"", "ok"),
        (
            "if Order.amount > 1 then Order.due < 2020-12-01",
            "2020-12-01",
        ),
        ("Order.amount - 2020 - 1 > 3", "ok"),
        ("Order.amount > 2020 - 13 - 1", "ok"),
    ];
    check(&cases, |rule| shop("int", &format!("rules: [\"{rule}\"]")));
    check(
        &[("bool @derived(due > 2024-05-06)", "write \"2024-05-06\"")],
        |field| shop(&format!("\"{field}\""), ""),
    );
}

#[test]
fn test_locale_names_a_locale_or_a_field() {
    let cases = [
        ("phone @locale(de-DE)", "ok"),
        ("phone @locale(ja)", "ok"),
        ("phone @locale(status)", "ok"),
        (
            "phone @locale(sttus)",
            "sttus is neither a locale such as de-DE nor a field",
        ),
    ];
    check(&cases, |field| shop(&format!("\"{field}\""), ""));
}

fn assert_warnings(cases: &[(&str, &str)], yaml: impl Fn(&str) -> String) {
    for (case, expected) in cases {
        let warnings = lint_document(&load(&yaml(case)).unwrap());
        let expected: Vec<&str> = if expected.is_empty() {
            vec![]
        } else {
            vec![expected]
        };
        assert_eq!(warnings, expected, "{case}");
    }
}

#[test]
fn test_lint_reports_decorators_that_do_nothing_on_the_type() {
    let cases = [
        (
            "int @count(3)",
            "@count has no effect on int (on Order.extra)",
        ),
        (
            "bool @len(3)",
            "@len has no effect on bool (on Order.extra)",
        ),
        (
            "string @multiple_of(3)",
            "@multiple_of has no effect on string (on Order.extra)",
        ),
        (
            "string? @unique_items",
            "@unique_items has no effect on string (on Order.extra)",
        ),
        (
            "{string: int} @dist(normal)",
            "@dist has no effect on {string: int} (on Order.extra)",
        ),
        (
            "[int] @count(3) @unique_items @multiple_of(2) @len(1..2)",
            "",
        ),
        ("<->User @count(1..2)", ""),
        ("json @count(3) @len(2) @multiple_of(3)", ""),
        ("int | string @len(3) @multiple_of(3)", ""),
        ("bytes @len(3)", ""),
        ("email @len(3)", ""),
        ("status2 @len(1..9) @dist(1, 1)", ""),
        ("person.age @multiple_of(5) @dist(normal)", ""),
    ];
    assert_warnings(&cases, |field| {
        shop(
            &format!("\"{}\"", field.replace("status2", "Tier")),
            "enums: {Tier: [a, b]}",
        )
    });
}

#[test]
fn test_lint_reports_comparisons_with_unknown_enum_values() {
    let sections = "enums: {Tier: [free, pro]}";
    let cases = [
        (
            "bool @derived(status == 'opne')",
            "status is compared with \"opne\", which is not one of its values open, closed (on Order.extra)",
        ),
        (
            "bool @derived(status in [open, shut])",
            "status is compared with \"shut\", which is not one of its values open, closed (on Order.extra)",
        ),
        (
            "int @map(status, open=1, shut=2)",
            "status is compared with \"shut\", which is not one of its values open, closed (on Order.extra)",
        ),
        ("bool @derived(status == 'open' or status != 'closed')", ""),
        ("bool @derived(user.name == 'open')", ""),
        ("bool @derived(status == null)", ""),
    ];
    assert_warnings(&cases, |field| shop(&format!("\"{field}\""), sections));

    let cases = [
        ("Order.extra == 'pro'", ""),
        (
            "Order.extra == 'gold'",
            "Order.extra is compared with \"gold\", which is not one of its values free, pro (on rule #1)",
        ),
        (
            "if 'gold' != extra then Order.amount > 1",
            "extra is compared with \"gold\", which is not one of its values free, pro (on rule #1)",
        ),
    ];
    assert_warnings(&cases, |rule| {
        shop("Tier", &format!("{sections}\nrules: [\"{rule}\"]"))
    });
}

#[test]
fn test_lint_suggests_the_decorator_that_was_meant() {
    let cases = [
        (
            "int @uniqe",
            "unknown decorator @uniqe has no effect (did you mean @unique?) (on Order.extra)",
        ),
        (
            "int @rnage(1..5)",
            "unknown decorator @rnage has no effect (did you mean @range?) (on Order.extra)",
        ),
        (
            "int @pii",
            "unknown decorator @pii has no effect (on Order.extra)",
        ),
    ];
    assert_warnings(&cases, |field| shop(&format!("\"{field}\""), ""));
}

/// The names that suggestions come from are the ones the parser knows.
#[test]
fn test_every_listed_decorator_is_known() {
    for name in datjit_core::lint::DECORATOR_NAMES {
        let parsed = datjit_parser::decorator_parser::parse_decorator(&format!("@{name}"));
        assert!(!matches!(parsed, Ok(Decorator::Custom { .. })), "{name}");
    }
}

#[test]
fn test_quoted_numbers_stay_text_in_text_fields() {
    let text = |t: &str| Expression::Literal(LiteralValue::String(t.into()));
    let extra = |field: &str| {
        let doc = load(&shop(field, "enums: {Code: [\"007\", \"1\"]}")).unwrap();
        doc.entities["Order"].fields["extra"].decorators.clone()
    };
    for value in ["007", "1.50", "1e3", "+49 30 1234", "555-1234", "-07"] {
        for ty in ["string", "string(20)?", "phone", "[string]"] {
            let branches = format!("{{type: '{ty}', compute: [{{else: \"{value}\"}}]}}");
            let [Decorator::Compute(branches)] = &extra(&branches)[..] else {
                panic!("{ty} {value}");
            };
            assert_eq!(branches[0].value, text(value), "{ty} {value}");

            let chain = format!("{{type: '{ty}', default_chain: [user], fallback: \"{value}\"}}");
            let [Decorator::DefaultChain { fallback, .. }] = &extra(&chain)[..] else {
                panic!("{ty} {value}");
            };
            assert_eq!(*fallback, Some(text(value)), "{ty} {value}");
        }
    }
    extra("{type: Code, compute: [{else: \"007\"}]}");

    // Everything else is an expression, as before.
    let rendered = |field: &str| match &extra(field)[..] {
        [Decorator::Compute(branches)] => branches[0].value.clone(),
        other => panic!("{other:?}"),
    };
    let int = Expression::Literal(LiteralValue::Int(7));
    assert_eq!(rendered("{type: int, compute: [{else: \"007\"}]}"), int);
    for (source, expected) in [
        ("'\"x\"'", text("x")),
        ("\"null\"", Expression::Literal(LiteralValue::Null)),
        ("\"[]\"", Expression::List(vec![])),
    ] {
        let field = format!("{{type: '[string]', compute: [{{else: {source}}}]}}");
        assert_eq!(rendered(&field), expected);
    }
}

#[test]
fn test_quoted_numbers_stay_text_in_violation_actions() {
    let set = |ty: &str, value: &str| {
        let rule = "rules: [{cross_row: {entity: Order, group_by: user, check: all_equal(status), \
                    on_violation: {set: {Order.extra: VALUE}}}}]";
        let doc = load(&shop(ty, &rule.replace("VALUE", value))).unwrap();
        match &doc.rules[0].expression {
            RuleExpression::CrossRow { on_violation, .. } => {
                on_violation.as_ref().unwrap().set_fields[0].1.clone()
            }
            other => panic!("{other:?}"),
        }
    };
    let text = Expression::Literal(LiteralValue::String("007".into()));
    let int = Expression::Literal(LiteralValue::Int(7));
    assert_eq!(set("string", "\"007\""), text);
    assert_eq!(set("int", "\"007\""), int);
    assert_eq!(set("int", "7"), int);
}

#[test]
fn test_lint_reports_references_to_columns_that_do_not_identify_a_row() {
    let shop = |key: &str, users: &str| {
        format!("domain: d\nentities:\n  Tag:\n    {key}\n    n: int\n  Item:\n    id: uuid @primary\n{users}")
    };
    let base = "Tag has no @primary field, so references to it hold Tag.k, which may";
    let problem = format!("{base} repeat");
    let one = "    a: ->Tag\n";
    let many = "    a: '->Tag?'\n    b: '<->Tag'\n    c: '->Tag | ->Item'\n    d: '[->Tag]'\n";
    let cases = [
        ("k: string", one, format!("{problem} (on Item.a)")),
        (
            "k: string",
            many,
            format!("{problem} (on Item.a, Item.b, Item.c and 1 more)"),
        ),
        ("k: 'datetime @auto'", one, format!("{problem} (on Item.a)")),
        (
            "k: 'string? @unique'",
            one,
            format!("{base} be null (on Item.a)"),
        ),
        (
            "k: 'int @auto @null_rate(0.5)'",
            one,
            format!("{base} be null (on Item.a)"),
        ),
        ("k: string", "    a: ->Tag.u\n", String::new()),
        ("k: string @unique", one, String::new()),
        ("k: int @auto", many, String::new()),
        ("k: uuid", one, String::new()),
        ("k: string @primary", one, String::new()),
        ("k: string", "    n: int\n", String::new()),
    ];
    for (key, users, expected) in cases {
        let extra = if users.contains("Tag.u") {
            "\n    u: int @unique"
        } else {
            ""
        };
        let warnings = lint_document(&load(&shop(&format!("{key}{extra}"), users)).unwrap());
        let expected: Vec<String> = Some(expected)
            .filter(|e| !e.is_empty())
            .into_iter()
            .collect();
        assert_eq!(warnings, expected, "{key} {users}");
    }

    let itself = "domain: d\nentities:\n  Node:\n    k: string\n    up: ->self?\n";
    let expected = "Node has no @primary field, so references to it hold Node.k, which may repeat (on Node.up)";
    assert_eq!(lint_document(&load(itself).unwrap()), [expected]);
}

#[test]
fn test_compared_dates_are_dates() {
    let cases = [
        (
            r#"due > "2024-13-01""#,
            r#"due is compared with "2024-13-01""#,
        ),
        (r#""soon" == due"#, r#"due is compared with "soon""#),
        (
            r#"created_at in ["2024-01-01", "2024-02-30"]"#,
            r#""2024-02-30""#,
        ),
        (r#"due < "10:30""#, r#""10:30""#),
        (r#"due > "2024-12-01""#, "ok"),
        (r#"created_at > "2024-12-01T10:00:00Z""#, "ok"),
        (r#"created_at > "2024-12-01 10:00:00""#, "ok"),
        (r#"user.name == "2024-13-01""#, "ok"),
    ];
    check(&cases, |c| shop(&format!("'bool @derived({c})'"), ""));
    check(&cases[..1], |c| {
        shop("int", &format!("rules:\n  - 'Order.{c}'\n")).replace("Order.due is", "due is")
    });
}

#[test]
fn test_literals_of_computed_fields_have_the_allowed_length() {
    let cases = [
        (
            "string @derived('abcd') @len(1..3)",
            "@derived: abcd does not have the length",
        ),
        ("string @derived('abc') @len(1..3)", "ok"),
        (
            "string @map(status, open=x, closed=long) @len(1..3)",
            "@map: long does not",
        ),
        ("string @map(status, open=x) @len(1..3)", "ok"),
        ("string(3) @derived('abcd')", "longer than string(3)"),
        ("string @derived(user.name) @len(1..3)", "ok"),
        (
            "int @values(5, 3) @multiple_of(5)",
            "@values: 3 is not a multiple of 5",
        ),
        ("int @values(5, -10, 0) @multiple_of(5)", "ok"),
        ("decimal(4, 2) @values(0.15) @multiple_of(0.05)", "ok"),
        (
            "float @default(0.12) @multiple_of(0.05)",
            "@default: 0.12 is not a multiple",
        ),
    ];
    check(&cases, |field| shop(&format!("\"{field}\""), ""));
}

#[test]
fn test_literals_are_compared_with_bounds_as_points_in_time() {
    let cases = [
        ("time @range(09:00..17:00) @default(17:00:00)", "ok"),
        (
            "time @range(09:00..17:00) @default(17:00:01)",
            "outside @range",
        ),
        ("time @min(09:00:00) @default(09:00)", "ok"),
        ("time @range(22:00..06:00) @values(23:00, 05:00:00)", "ok"),
        (
            "time @range(22:00..06:00) @default(12:00)",
            "outside @range",
        ),
        ("time @range(22:00..06:00) @min(07:00)", "ok"),
        (
            "time @range(09:00..17:00) @min(17:30)",
            "leave no possible value",
        ),
        ("time @range(09:00:00..09:00)", "ok"),
        ("time @range(09:00:00..<09:00)", "@range is empty"),
        ("time @emax(00:00)", "@emax leaves no possible value"),
        ("time @emin(23:59:59)", "@emin leaves no possible value"),
        ("time @default(2024-01-01T10:00:00)", "is not a time"),
        (
            "datetime @min(2024-01-01T00:00:00) @default(2024-01-01)",
            "ok",
        ),
        (
            "datetime @min(2024-01-01T00:00:01) @default(2024-01-01)",
            "outside @min",
        ),
        (
            "datetime @min(2024-01-01T00:00:00) @default(2024-01-01 08:00:00)",
            "ok",
        ),
        (
            "datetime @min(2024-01-01 09:00:00) @default(2024-01-01T08:00:00)",
            "outside @min",
        ),
        (
            "datetime @min(2024-01-01T09:00:00Z) @default(2024-01-01T10:00:00+02:00)",
            "outside @min",
        ),
        ("datetime @range(2024-01-01T09:00:00..2024-01-01)", "ok"),
        (
            "datetime @max(2024-01-01) @default(2024-01-01T23:59:59)",
            "ok",
        ),
        (
            "datetime @emax(2024-01-01) @default(2024-01-01T00:00:00)",
            "outside @emax",
        ),
        ("datetime @default(2024-01-01T10)", "is not a date"),
        ("date @min(2024-01-01T12:00:00) @default(2024-01-01)", "ok"),
        ("date @range(2023..2024) @default(2024-12-31)", "ok"),
        (
            "date @range(2023..2024) @default(2025-01-01)",
            "outside @range",
        ),
        ("date @range(2024..2023)", "@range is empty"),
        ("date @range(2024-01-01..now) @default(2024-01-01)", "ok"),
    ];
    check(&cases, |field| shop(&format!("\"{field}\""), ""));
}

#[test]
fn test_default_can_be_an_empty_list() {
    let cases = [
        ("[int]? @default([])", "ok"),
        ("[date]? @default([ ])", "ok"),
        ("[Tier]? @default([])", "ok"),
        ("[bool]? @default([])", "ok"),
        ("[string]? @default([])", "ok"),
        ("[->User]? @default([])", "ok"),
        ("->[User] @default([])", "ok"),
        ("int? @default([])", "[] is not a number"),
        ("[int]? @default([x])", "is not a number"),
    ];
    check(&cases, |field| {
        shop(&format!("\"{field}\""), "enums: {Tier: [free, pro]}")
    });
}

#[test]
fn test_literals_set_by_rules_must_fit_the_field() {
    let cases = [
        ("Order.status: closed", "ok"),
        (
            "Order.status: \"'gone'\"",
            "gone is not one of the enum values open, closed",
        ),
        ("Order.status: 5", "5 is not one of the enum values"),
        ("Order.status: null", "ok"),
        ("Order.amount: \"'many'\"", "many is not a number"),
        ("Order.amount: \"1 + 2\"", "ok"),
        ("Order.due: \"'soon'\"", "soon is not a date"),
        ("User.name: 7", "ok"),
        ("Order.extra: 1", "ok"),
        ("Order.extra: 2", "2 is not true or false"),
    ];
    check(&cases, |set| {
        let rule = format!(
            "{{entity: Order, group_by: user, check: all_equal(status), on_violation: {{set: {{{set}}}}}}}"
        );
        // A bare word names a field, so the enum value is written as text.
        let rule = rule.replace("status: closed", "status: \"'closed'\"");
        shop("bool", &format!("rules: [{{cross_row: {rule}}}]"))
    });
}

#[test]
fn test_lint_looks_inside_unions() {
    let cases = [
        ("[int] | string @count(3)", ""),
        ("int | [int] @len(2)", ""),
        ("(int | [int])? @unique_items", ""),
        (
            "int | bool @count(3)",
            "@count has no effect on int | bool (on Order.extra)",
        ),
        (
            "bool | [bool] @multiple_of(3)",
            "@multiple_of has no effect on bool | [bool] (on Order.extra)",
        ),
    ];
    assert_warnings(&cases, |field| shop(&format!("\"{field}\""), ""));
}

#[test]
fn test_reverse_side_can_name_the_reference() {
    let blog = |posts: &str, refs: &str| {
        format!(
            "domain: d
entities:
  User:
    id: uuid @primary
    posts: \"{posts}\"
  Post:
    id: uuid @primary
    title: string
{refs}"
        )
    };
    let two = "    author: ->User\n    reviewer: ->User?\n";
    let posts = |yaml: &str| load(yaml).unwrap().entities["User"].fields["posts"].clone();
    for (ty, inverse) in [
        ("[Post]", "author"),
        ("[Post.author]", "author"),
        ("[Post.reviewer]", "reviewer"),
        ("[Post.reviewer]? @count(1..3)", "reviewer"),
    ] {
        let field = posts(&blog(ty, two));
        assert_eq!(field.inverse_field.as_deref(), Some(inverse), "{ty}");
        assert_eq!(render_field_type(&field), ty.split(" @").next().unwrap());
    }

    let warnings = |ty: &str, refs: &str| lint_document(&load(&blog(ty, refs)).unwrap());
    assert_eq!(
        warnings("[Post]", two),
        ["User.posts: Post refers to User through author, reviewer; using author (write [Post.author] to choose it)"]
    );
    let none: [&str; 0] = [];
    assert_eq!(warnings("[Post.author]", two), none);
    assert_eq!(
        warnings("[Post]", "    editor: ->User\n    user: ->User\n"),
        none
    );

    for (ty, problem) in [
        (
            "[Post.title]",
            "[Post.title] needs a field title of type ->User on Post",
        ),
        (
            "[Post.nobody]",
            "[Post.nobody] needs a field nobody of type ->User on Post",
        ),
        ("[Nobody.author]", "named type not found: Nobody.author"),
    ] {
        let error = load(&blog(ty, two)).unwrap_err();
        assert!(error.contains(problem), "{ty}: {error}");
    }
}

const AWKWARD_TEXTS: &[&str] = &[
    "a\"b",
    "a'b",
    "\"q\"",
    "'q'",
    "a\\b",
    "a\\",
    "\\",
    "\\\"",
    "\\d{3}",
    "a, b",
    "(a",
    "a)",
    "[x",
    "y]",
    "{z",
    "a\nb",
    "a\tb",
    "a\rb",
    "\n",
    "a=b",
    "a: b",
    "http://x",
    " lead",
    "trail ",
    "",
    "@x",
    "a @b",
    "a #b",
    "null",
    "true",
    "12",
    "02134",
    "1..5",
    "a > b",
    "a | b",
    "a; b",
    "->x",
    "\u{e9}\u{2028}",
    "count=3",
];

#[test]
fn test_rendered_text_arguments_read_back() {
    let other = || "z".to_string();
    for text in AWKWARD_TEXTS {
        let t = || text.to_string();
        let overrides = LlmOverrides {
            model: Some(t()),
            ..Default::default()
        };
        let decorators = [
            Decorator::Values(vec![t(), other()]),
            Decorator::Examples(vec![other(), t()]),
            Decorator::Default(LiteralValue::String(t())),
            Decorator::Domain(t()),
            Decorator::Locale(t()),
            Decorator::Map {
                source_field: "s".into(),
                entries: [(t(), other()), ("k".into(), t())].into_iter().collect(),
                default: Some(t()),
            },
            Decorator::Dist(Distribution::Weighted(vec![(t(), 1.0), (other(), 2.0)])),
            Decorator::Chain {
                transitions: t(),
                start: Some(t()),
            },
            Decorator::Llm {
                prompt: t(),
                overrides: overrides.clone(),
            },
            Decorator::LlmValues {
                count: 3,
                prompt: t(),
                overrides,
            },
            Decorator::Derived(Expression::Literal(LiteralValue::String(t()))),
        ];
        for decorator in decorators {
            let rendered = render_decorator(&decorator);
            let read = parse_decorator(&rendered).map_err(|e| e.to_string());
            assert_eq!(read, Ok(decorator), "{rendered}");
            let both = format!("string {rendered} @unique");
            assert_eq!(
                split_type_and_decorators_checked(&both).unwrap().1.len(),
                2,
                "{both}"
            );
        }
        let ty = TypeExpr::Enum(EnumRef::Inline(vec![t(), other()]));
        assert_eq!(parse_type(&render_type(&ty)).unwrap(), ty);
    }
}

#[test]
fn test_rendered_patterns_read_back() {
    let patterns = [
        r#""\d{3}""#,
        r#""\\d""#,
        r#""a\"b\\\"c""#,
        r#"'a"b\'c'"#,
        r#"'a\\"b'"#,
        r#""[^\]\\]+\(x, y\)""#,
        "\"a\nb\"",
        r#""{AAA}-{000}, \"{word}\"""#,
        r#"[A-Z]{2}"#,
        r#""""#,
    ];
    for source in patterns {
        let decorator = parse_decorator(&format!("@pattern({source})")).unwrap();
        let rendered = render_decorator(&decorator);
        assert_eq!(parse_decorator(&rendered).unwrap(), decorator, "{source}");
        let both = format!("string {rendered} @unique");
        assert_eq!(
            split_type_and_decorators_checked(&both).unwrap().1.len(),
            2,
            "{both}"
        );
    }
    let digits = parse_decorator(r#"@pattern("\d{3}")"#).unwrap();
    assert_eq!(render_decorator(&digits), r#"@pattern("\d{3}")"#);
}

#[test]
fn test_text_and_literals_need_a_type_that_holds_them() {
    let cases = [
        (
            "'->User @pattern(\"[a-z]{4}\")'",
            "@pattern matches no value of the type ->User",
        ),
        (
            "'[->User] @pattern(\"[a-z]{4}\")'",
            "@pattern matches no value",
        ),
        (
            "'{string: int} @pattern(\"[a-z]{4}\")'",
            "@pattern matches no value",
        ),
        ("'int @pattern(\"[a-z]{4}\")'", "@pattern matches no value"),
        ("'date @pattern(\"[a-z]{4}\")'", "@pattern matches no value"),
        (
            "'enum(ab, cd) @pattern(\"[x-z]{2}\")'",
            "@pattern matches no value",
        ),
        ("'int @pattern(\"[1-9][0-9]{2}\")'", "ok"),
        ("'date @pattern(\"202[0-4]-0[1-9]-1[0-9]\")'", "ok"),
        ("'uuid @pattern(\"{uuid}\")'", "ok"),
        ("'enum(ab, cd) @pattern(\"ab|cd\")'", "ok"),
        ("'->User | string @pattern(\"[a-z]{4}\")'", "ok"),
        ("'json @pattern(\"[a-z]{4}\")'", "ok"),
        ("'email @pattern(\"[a-z]{4}@x.org\")'", "ok"),
        (
            "'->User @llm(\"x\")'",
            "@llm writes text, which does not fit the type ->User",
        ),
        ("'{string: int} @llm(\"x\")'", "@llm writes text"),
        ("'int @llm(\"x\")'", "@llm writes text"),
        (
            "'enum(a, b) @llm_values(\"x\", 5)'",
            "@llm_values writes text",
        ),
        ("'[string] @llm(\"x\")'", "ok"),
        ("'int | string? @llm(\"x\")'", "ok"),
        ("'(int | string)? @llm(\"x\")'", "ok"),
        ("'person.username @llm(\"x\")'", "ok"),
        ("'{string: int} @values(5, 7)'", "is not a map"),
        ("'{string: int}? @default(5)'", "is not a map"),
        ("'{string: int}? @default(null)'", "ok"),
        ("'(int, string) @values(5)'", "is not a tuple"),
        ("'Money? @default(5)'", "is not an object"),
        ("'Money | string? @default(5)'", "ok"),
        ("'[Money]? @default([])'", "ok"),
        ("'int | bool @values(1, yes)'", "fits none of the types"),
        ("'int | bool @values(1, true)'", "ok"),
        (
            "'<->User @map(status, open=1, default=2)'",
            "is not a list of rows",
        ),
        ("'duration @values(5)'", "is not a duration"),
        ("'duration @values(PT5H)'", "ok"),
    ];
    check(&cases, |field| {
        shop(field, "types:\n  Money: {amount: int}\n")
    });
}

#[test]
fn test_sequences_start_within_the_bounds() {
    let cases = [
        (
            "'date @series(start=2024-01-01, interval=1d) @range(2025..2026)'",
            "is outside @range",
        ),
        (
            "'date @series(start=2024-06-01, interval=1d) @range(2024..2024)'",
            "ok",
        ),
        (
            "'date @series(start=2024-01-01, interval=1d) @range(2024-01-01<..2025-01-01)'",
            "is outside @range",
        ),
        (
            "'date @series(start=2024-01-01, interval=1d) @max(2023-01-01)'",
            "is outside @max",
        ),
        ("'float @walk(start=0) @range(0<..10)'", "is outside @range"),
        ("'float @walk(start=0) @range(0..<10)'", "ok"),
        ("'float @walk(start=5) @min(8)'", "is outside @min"),
        ("'float @walk(start=5) @multiple_of(2)'", "ok"),
    ];
    check(&cases, |field| shop(field, ""));
}

#[test]
fn test_repeated_entity_decorators_add_their_columns_once() {
    let yaml = "domain: d
entities:
  E:
    _meta: \"@timestamps @soft_delete @versioned @timestamps @soft_delete @versioned\"
    id: int @primary
";
    let entity = &load(yaml).unwrap().entities["E"];
    let columns = ["created_at", "updated_at", "deleted_at", "version"];
    assert_eq!(entity.implicit_columns(), columns);
    let filters = infer_tools(entity).list.unwrap().filters;
    assert_eq!(filters.iter().filter(|f| *f == "created_at").count(), 1);
}

#[test]
fn test_date_times_without_seconds() {
    for time in [
        "T09:30",
        " 09:30",
        "T09:30Z",
        "T09:30+02:00",
        " 09:30-05:00",
        "T09:30:15Z",
    ] {
        let at = format!("2024-01-01{time}");
        let field = format!("'datetime @min(\"{at}\") @default(\"{at}\")'");
        assert_eq!(load(&shop(&field, "")).map(|_| ()), Ok(()), "{at}");
        let field = format!("'datetime @series(start=\"{at}\", interval=1d)'");
        assert_eq!(load(&shop(&field, "")).map(|_| ()), Ok(()), "{at}");
    }
    let (at, is_date) = parse_temporal_utc("2024-01-01T09:30+02:00").unwrap();
    assert_eq!(
        (at.to_rfc3339().as_str(), is_date),
        ("2024-01-01T07:30:00+00:00", false)
    );
    for text in [
        "2024-01-01T9:30",
        "2024-01-01T25:00",
        "2024-01-01T09:30x",
        "2024-01-01T09:3",
    ] {
        assert_eq!(parse_temporal_utc(text), None, "{text}");
    }
}

#[test]
fn test_values_and_distributions_must_suit_the_type() {
    let cases = [
        ("'{string: int}? @default({})'", "ok"),
        ("'{string: ->User}? @default({})'", "ok"),
        ("'{string: int}? @default({a: 1})'", "is not a map"),
        ("'string @default({})'", "ok"),
        ("'int(8) @values(127, -128)'", "ok"),
        ("'int(8) @values(5, 128)'", "128 does not fit int(8)"),
        ("'int(8)? @default(300)'", "does not fit int(8)"),
        ("'int @values(9223372036854775807)'", "ok"),
        ("'int @values(9223372036854775808)'", "does not fit int"),
        ("'decimal(5,2) @values(999.99, -999.994)'", "ok"),
        (
            "'decimal(5,2) @values(999.995)'",
            "does not fit decimal(5, 2)",
        ),
        (
            "'decimal(5,2) @values(1000.00)'",
            "does not fit decimal(5, 2)",
        ),
        ("'int @dist(weighted, a: 1)'", "a is not a number"),
        (
            "'string @dist(normal, mu=1, sigma=2)'",
            "needs a number or date type",
        ),
        ("'[string] @dist(zipf)'", "needs a number or date type"),
        ("'int | string @dist(zipf)'", "needs a number or date type"),
        ("'[int] @dist(normal, mu=1, sigma=2)'", "ok"),
        ("'int | decimal(5,2) @dist(zipf)'", "ok"),
        ("'{string: int} @dist(weighted, a: 1)'", "ok"),
        ("'datetime @dist(zipf)'", "ok"),
        ("'string @dist(uniform)'", "ok"),
        (
            "'enum(a, b) @dist(zipf)'",
            "cannot choose among fixed values",
        ),
        (
            "'int @values(1, 2) @dist(zipf)'",
            "cannot choose among fixed values",
        ),
    ];
    check(&cases, |field| shop(field, ""));

    let weighted = "'->User @values(1, 2) @dist(weighted, 1: 0.9, 2: 0.1)'";
    assert!(lint_document(&load(&shop(weighted, "")).unwrap()).is_empty());
}

#[test]
fn test_numbered_keys_do_not_repeat() {
    let warnings = |key: &str| {
        let yaml =
            format!("domain: d\nentities:\n  Node:\n    k: '{key}'\n  Leaf:\n    up: ->Node\n");
        lint_document(&load(&yaml).unwrap()).len()
    };
    for key in [
        "string @pattern(\"N-{seq}\")",
        "string @pattern(\"{uuid}\")",
        "string @derived(concat(\"N\", seq))",
        "int @derived(seq + 1000)",
        "date @series(start=2024-01-01, interval=1d)",
        "datetime @series(start=2024-01-01, interval=1h)",
    ] {
        assert_eq!(warnings(key), 0, "{key}");
    }
    for key in [
        "string @pattern(\"N-{000}\")",
        "int @derived(seq % 3)",
        "date @series(start=2024-01-01, interval=1h)",
        "datetime @series(start=2024-01-01, interval=1h, jitter=2h)",
    ] {
        assert_eq!(warnings(key), 1, "{key}");
    }
}

#[test]
fn test_default_lists_have_the_length_of_the_field() {
    let cases = [
        ("[int]? @default([1, 2]) @len(1..2)", "ok"),
        (
            "[int]? @default([1, 2, 3]) @len(1..2)",
            "3 items, but the field takes at most 2",
        ),
        (
            "[int]? @default([1]) @len(2..3)",
            "1 items, but the field takes at least 2",
        ),
        ("[int]? @default([1, 2, 3]) @count(2)", "at most 2"),
        ("[int]? @default([1, 2]) @count(1..3) @len(5)", "ok"),
        ("[int]? @default([1, 2, 3, 4, 5, 6])", "ok"),
        ("[int]? @default([1, 2, 3, 4, 5, 6]) @not_empty", "ok"),
        ("[int]? @default([]) @not_empty", "at least 1"),
        ("[int]? @default([]) @len(0..2)", "ok"),
        ("[[int]]? @default([]) @len(2)", "at least 2"),
        ("[->User]? @default([1]) @count(2)", "at least 2"),
        ("[int]? @default(null) @len(3)", "ok"),
        ("{string: int}? @default({}) @not_empty", "at least 1"),
        ("{string: int}? @default({}) @len(2)", "ok"),
        ("[int]? @default([1, 2]) @unique_items", "ok"),
        (
            "[int]? @default([1, 1.0]) @unique_items",
            "1.0 is given twice",
        ),
        ("[string]? @default([1, 1.0]) @unique_items", "ok"),
        (
            "[string]? @default([a, \"a\"]) @unique_items",
            "a is given twice",
        ),
    ];
    check(&cases, |field| shop(&format!("'{field}'"), ""));
}
