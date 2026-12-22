//! `@strict` rules, plans and value lists on random small schemas that have a solution.
//!
//! The parents of every schema get their group from their id, so the test knows which pairs of
//! parents a row may have before anything is generated, and asks only for what fits with room to
//! spare. Generation has to succeed, and the rows are checked without the generator's help.
//!
//! A longer run, which also prints the failures by kind:
//! `REPAIR_CASES=20000 cargo test --release -p datjit-generator --test repair_property_test -- --nocapture`

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use chrono::NaiveDate;
use datjit_core::error::DatjitError;
use datjit_core::ports::generator::{DataGenerator, GeneratedDataSet};
use datjit_core::ports::{CollectingWarningSink, DdlParser};
use datjit_core::value::Value;
use datjit_corpus::CorpusRegistry;
use datjit_generator::GenerationEngine;
use datjit_parser::YamlParser;

const CASES: u64 = 800;

static CORPUS: LazyLock<Arc<CorpusRegistry>> =
    LazyLock::new(|| Arc::new(CorpusRegistry::new("en-US")));

/// `@coverage(all)` gives up a parent that several rows could not take, with a warning. That may
/// happen to a few parents that a later row could have taken.
const MISSED: &str = "missed @coverage";
const MAX_MISSED_PERCENT: i64 = 1;

/// SplitMix64, so that the cases do not depend on the generator under test.
struct Draw(u64);

impl Draw {
    fn below(&mut self, limit: i64) -> i64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % limit as u64) as i64
    }

    fn between(&mut self, lo: i64, hi: i64) -> i64 {
        lo + self.below(hi - lo + 1)
    }

    fn chance(&mut self, percent: i64) -> bool {
        self.below(100) < percent
    }
}

/// What a reference of `T` is asked to do besides satisfying the rules.
#[derive(Debug, Clone, PartialEq)]
enum Plan {
    Free,
    Coverage,
    Unique,
    /// Children for each parent.
    Count(i64, i64),
}

struct Reference {
    parents: i64,
    groups: i64,
    plan: Plan,
    values: Option<Vec<i64>>,
    /// The type and decorators, and whether null is allowed.
    optional: Option<(&'static str, bool)>,
}

impl Reference {
    fn draw(draw: &mut Draw, may_plan: bool) -> Self {
        let parents = draw.between(2, 40);
        let plan = match draw.below(8) {
            0..=2 if may_plan => Plan::Coverage,
            3 if may_plan => Plan::Unique,
            4..=5 if may_plan => {
                let lo = draw.between(0, 2);
                Plan::Count(lo, lo + draw.between(1, 4))
            }
            _ => Plan::Free,
        };
        let values = draw.chance(20).then(|| {
            let mut ids: Vec<i64> = (1..=parents).filter(|_| draw.chance(50)).collect();
            if ids.is_empty() {
                ids.push(1);
            }
            ids
        });
        let is_planned = plan != Plan::Free;
        let optional = match draw.below(8) {
            0 => Some(("? @null_rate(0)", false)),
            1 if values.is_none() => Some(("? @default(1)", false)),
            2 if !is_planned => Some(("? @null_rate(0.3)", true)),
            3 if !is_planned => Some(("?", true)),
            _ => None,
        };
        Self {
            parents,
            groups: draw.between(1, 6).min(parents),
            plan,
            values,
            optional,
        }
    }

    fn is_listed(&self, id: i64) -> bool {
        self.values.as_ref().is_none_or(|ids| ids.contains(&id))
    }

    fn group(&self, id: i64) -> i64 {
        (id - 1) % self.groups + 1
    }

    fn declaration(&self, target: &str) -> String {
        let mut text = format!("->{target}");
        text += self.optional.map_or("", |(suffix, _)| suffix);
        match self.plan {
            Plan::Coverage => text += " @coverage(all)",
            Plan::Unique => text += " @unique",
            Plan::Free | Plan::Count(..) => {}
        }
        if let Some(ids) = &self.values {
            let ids: Vec<String> = ids.iter().map(i64::to_string).collect();
            text += &format!(" @values({})", ids.join(", "));
        }
        text
    }

    fn collection(&self) -> String {
        match self.plan {
            Plan::Count(lo, hi) => format!("    ts: \"[T] @count({lo}..{hi})\"\n"),
            _ => String::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Rule {
    SameGroup,
    OwnGroup,
    Cap,
    UniquePair,
    Rank(i64),
    /// Two drawn numbers that seldom match.
    Sum,
}

/// A `@probability(0.8)` rule beside the `@strict` ones. It may never make a row impossible.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Soft {
    /// About a field that no other rule reads.
    Kind,
    /// About fields that `@strict` rules read as well.
    Amount,
    Group,
}

/// Share of the rows that a soft rule applies to.
const SOFT_SHARE: f64 = 0.8;

struct Case {
    rows: i64,
    soft: Option<Soft>,
    /// Whether the soft rule comes before the others.
    is_soft_first: bool,
    p: Reference,
    u: Reference,
    rules: Vec<Rule>,
    /// Pairs of parents with which every rule can hold.
    pairs: Vec<(i64, i64)>,
}

fn cap(id: i64) -> i64 {
    id * 7 % 40 + 5
}

impl Case {
    fn draw(seed: u64) -> Option<Self> {
        let draw = &mut Draw(seed.wrapping_mul(0x5851_f42d_4c95_7f2d));
        let u = Reference::draw(draw, true);
        // Two plans that fix the number of children of every parent rarely agree.
        let is_fixed = matches!(u.plan, Plan::Count(..) | Plan::Unique);
        let p = Reference::draw(draw, true);
        if is_fixed && matches!(p.plan, Plan::Count(..) | Plan::Unique) {
            return None;
        }
        let mut pool = vec![
            Rule::SameGroup,
            Rule::OwnGroup,
            Rule::Cap,
            Rule::UniquePair,
            Rule::Rank(draw.between(1, 8)),
            Rule::Sum,
        ];
        let mut rules = Vec::new();
        for _ in 0..draw.between(1, 3) {
            rules.push(pool.swap_remove(draw.below(pool.len() as i64) as usize));
        }

        let mut pairs = Vec::new();
        for p_id in (1..=p.parents).filter(|&id| p.is_listed(id)) {
            for u_id in (1..=u.parents).filter(|&id| u.is_listed(id)) {
                let fits = rules.iter().all(|rule| match rule {
                    Rule::SameGroup => p.group(p_id) == u.group(u_id),
                    Rule::Rank(rank) => u_id % 10 >= *rank,
                    _ => true,
                });
                if fits {
                    pairs.push((p_id, u_id));
                }
            }
        }
        let rows = draw.between(5, 120);
        let soft = match draw.below(8) {
            0..=1 => Some(Soft::Kind),
            2 => Some(Soft::Amount),
            3 => Some(Soft::Group),
            _ => None,
        };
        let mut case = Self {
            rows,
            soft,
            is_soft_first: draw.chance(50),
            p,
            u,
            rules,
            pairs,
        };
        let capacity = case.capacity();
        case.rows = case.rows.min(capacity);
        (case.rows > 0).then_some(case)
    }

    /// Rows that fit without looking ahead: whatever pairs the first ones take, the others still
    /// find one.
    fn capacity(&self) -> i64 {
        if self.pairs.is_empty() {
            return 0;
        }
        let mut capacity = i64::MAX;
        if self.rules.contains(&Rule::UniquePair) {
            capacity = (self.pairs.len() as i64 * 9 / 10).max(1);
        }
        for (reference, ids) in [
            (&self.p, self.partners(true)),
            (&self.u, self.partners(false)),
        ] {
            match reference.plan {
                Plan::Unique => capacity = capacity.min(ids.len() as i64),
                // Every row has a place, but the plan may name parents that fit no rule.
                Plan::Count(_, hi) => capacity = capacity.min(ids.len() as i64 * hi),
                Plan::Free | Plan::Coverage => {}
            }
        }
        let is_unique = self.p.plan == Plan::Unique || self.u.plan == Plan::Unique;
        if is_unique && self.rules.contains(&Rule::UniquePair) {
            // Unique parents make the pairs unique as well.
            let of_p = self.p.plan == Plan::Unique;
            return self.partners(of_p).len() as i64;
        }
        capacity
    }

    /// The parents that some pair has, with the number of its partners.
    fn partners(&self, of_p: bool) -> BTreeMap<i64, i64> {
        let mut partners = BTreeMap::new();
        for (p, u) in &self.pairs {
            *partners.entry(if of_p { *p } else { *u }).or_insert(0) += 1;
        }
        partners
    }

    fn schema(&self) -> String {
        let (p, u) = (&self.p, &self.u);
        let mut rules = String::new();
        for rule in &self.rules {
            let text = match rule {
                Rule::SameGroup if u.optional.is_some_and(|(_, null)| null) => {
                    "T.u == null or T.u.g == T.p.g".to_string()
                }
                Rule::SameGroup => "T.u.g == T.p.g".to_string(),
                Rule::OwnGroup => "T.g == T.p.g".to_string(),
                Rule::Cap => "T.amt <= T.p.cap".to_string(),
                Rule::UniquePair => "unique(T.u, T.p)".to_string(),
                Rule::Rank(rank) => format!("T.u.rank >= {rank}"),
                Rule::Sum => "T.n + T.m == 60".to_string(),
            };
            rules += &format!("  - {text} @strict\n");
        }
        if let Some(soft) = self.soft {
            let text = match soft {
                Soft::Kind => "T.k == \"x\"",
                Soft::Amount => "T.amt > 60",
                Soft::Group => "T.p.g == 1",
            };
            let rule = format!("  - {text} @probability({SOFT_SHARE})\n");
            let at = if self.is_soft_first { 0 } else { rules.len() };
            rules.insert_str(at, &rule);
        }
        format!(
            r#"domain: t
volume: {{P: {}, U: {}, T: {}}}
entities:
  P:
    id: int @primary @auto
    g: int @derived((id - 1) % {} + 1)
    cap: int @derived(id * 7 % 40 + 5)
{}  U:
    id: int @primary @auto
    g: int @derived((id - 1) % {} + 1)
    rank: int @derived(id % 10)
{}  T:
    id: int @primary @auto
    p: "{}"
    u: "{}"
    g: int @range(1..6)
    amt: int @range(1..100)
    n: int @range(1..60)
    m: int @range(1..60)
    k: enum(x, y, z)
rules:
{rules}"#,
            p.parents,
            u.parents,
            self.rows,
            p.groups,
            p.collection(),
            u.groups,
            u.collection(),
            p.declaration("P"),
            u.declaration("U"),
        )
    }

    /// What is wrong with `rows`, by kind.
    fn problems(&self, rows: &[HashMap<&str, Option<i64>>], warnings: &[String]) -> Vec<String> {
        let mut problems = Vec::new();
        let mut pairs = HashSet::new();
        for row in rows {
            let (p, u) = (row["p"], row["u"]);
            for (name, id, reference) in [("p", p, &self.p), ("u", u, &self.u)] {
                match id {
                    Some(id) if !(1..=reference.parents).contains(&id) => {
                        problems.push(format!("{name} dangles"));
                    }
                    Some(id) if !reference.is_listed(id) => problems.push("@values".into()),
                    None if !reference.optional.is_some_and(|(_, null)| null) => {
                        problems.push("null".into());
                    }
                    _ => {}
                }
            }
            for rule in &self.rules {
                let p_group = p.map(|id| self.p.group(id));
                let u_group = u.map(|id| self.u.group(id));
                let holds = match rule {
                    Rule::SameGroup => {
                        (u.is_none() && self.u.optional.is_some_and(|(_, null)| null))
                            || p_group == u_group
                    }
                    Rule::OwnGroup => row["g"] == p_group,
                    Rule::Cap => p.is_some_and(|id| row["amt"].is_some_and(|a| a <= cap(id))),
                    Rule::UniquePair => p.is_none() || u.is_none() || pairs.insert((p, u)),
                    Rule::Rank(rank) => u.is_some_and(|id| id % 10 >= *rank),
                    Rule::Sum => row["n"].zip(row["m"]).is_some_and(|(n, m)| n + m == 60),
                };
                if !holds {
                    problems.push(format!("rule {rule:?}"));
                }
            }
        }
        for (name, reference) in [("p", &self.p), ("u", &self.u)] {
            let mut children: BTreeMap<i64, i64> = BTreeMap::new();
            for id in rows.iter().filter_map(|row| row[name]) {
                *children.entry(id).or_insert(0) += 1;
            }
            let partners = self.partners(name == "p");
            let children_of = |id: &i64| children.get(id).copied().unwrap_or(0);
            match reference.plan {
                Plan::Unique if children.values().any(|&n| n > 1) => {
                    problems.push(format!("@unique {name}"));
                }
                Plan::Coverage if self.covers(name == "p") => {
                    let missing = partners.keys().filter(|id| children_of(id) == 0).count();
                    let start = format!("@coverage(all) on T.{name} ");
                    let is_reported = warnings.iter().any(|w| w.starts_with(&start));
                    if missing > 0 && is_reported {
                        problems.push(MISSED.into());
                    } else if missing > 0 {
                        problems.push(format!("silent @coverage {name}"));
                    }
                }
                Plan::Count(lo, hi) if self.counts(name == "p") => {
                    let listed = (1..=reference.parents).filter(|&id| reference.is_listed(id));
                    if listed
                        .clone()
                        .any(|id| !(lo..=hi).contains(&children_of(&id)))
                    {
                        problems.push(format!("@count {name}"));
                    }
                }
                _ => {}
            }
        }
        problems.sort();
        problems.dedup();
        problems
    }

    /// Whether there are enough rows to cover every parent that a rule accepts.
    fn covers(&self, of_p: bool) -> bool {
        let (own, other) = if of_p {
            (&self.p, &self.u)
        } else {
            (&self.u, &self.p)
        };
        let needed = |reference: &Reference, is_p: bool| match reference.plan {
            Plan::Coverage => self.partners(is_p).len() as i64,
            _ => 0,
        };
        let may_be_null = own.optional.is_some_and(|(_, null)| null);
        let is_other_free = matches!(other.plan, Plan::Free | Plan::Coverage);
        let is_tight =
            self.rules.contains(&Rule::UniquePair) && self.rows * 2 > self.pairs.len() as i64;
        // Most rows then have a parent of one group.
        let is_narrowed = self.soft == Some(Soft::Group);
        !may_be_null
            && !is_narrowed
            && is_other_free
            && !is_tight
            && self.rows >= 2 * (needed(own, of_p) + needed(other, !of_p))
    }

    /// Whether every parent can have a number of rows within its `@count`.
    fn counts(&self, of_p: bool) -> bool {
        let reference = if of_p { &self.p } else { &self.u };
        let Plan::Count(lo, hi) = reference.plan else {
            return false;
        };
        let partners = self.partners(of_p);
        let listed = (1..=reference.parents)
            .filter(|&id| reference.is_listed(id))
            .count() as i64;
        let enough = if self.rules.contains(&Rule::UniquePair) {
            hi
        } else {
            1
        };
        partners.len() as i64 == listed
            && partners.values().all(|&n| n >= enough)
            && (listed * lo..=listed * hi).contains(&self.rows)
    }
}

fn generate(schema: &str, seed: u64) -> (Result<GeneratedDataSet, DatjitError>, Vec<String>) {
    let doc = YamlParser.parse(schema).expect("schema parses");
    let sink = Arc::new(CollectingWarningSink::new());
    let engine = GenerationEngine::new(CORPUS.clone())
        .with_warning_sink(sink.clone())
        .with_seed(seed);
    (engine.generate(&doc), sink.warnings())
}

/// The problems of one case, and how many of its rows have the value `x` in `k`.
fn run(case: &Case, seed: u64) -> (Vec<String>, i64) {
    let (result, warnings) = generate(&case.schema(), seed);
    let ds = match result {
        Ok(ds) => ds,
        Err(error) => {
            let text = error.to_string();
            let kind = if text.contains("attempts") {
                "gave up"
            } else {
                text.as_str()
            };
            return (vec![format!("error: {kind}")], 0);
        }
    };
    let cell = |value: &Value| value.unwrap_ref().as_i64();
    let rows: Vec<HashMap<&str, Option<i64>>> = ds.entities["T"]
        .rows
        .iter()
        .map(|row| {
            ["p", "u", "g", "amt", "n", "m"]
                .map(|name| (name, cell(&row[name])))
                .into()
        })
        .collect();
    if rows.len() as i64 != case.rows {
        return (vec!["number of rows".into()], 0);
    }
    let kinds = ds.entities["T"].rows.iter();
    let kinds = kinds.filter(|row| row["k"].as_str() == Some("x")).count();
    (case.problems(&rows, &warnings), kinds as i64)
}

#[test]
fn test_random_satisfiable_schemas_are_satisfied() {
    let requested = std::env::var("REPAIR_CASES").ok();
    let cases = requested
        .as_ref()
        .and_then(|n| n.parse().ok())
        .unwrap_or(CASES);
    let mut found: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let (mut tested, mut covered, mut counted) = (0, 0, 0);
    let (mut soft_rows, mut soft_kept) = (0, 0);
    for seed in 0..cases {
        let Some(case) = Case::draw(seed) else {
            continue;
        };
        tested += 1;
        let checked = |plan: fn(&Plan) -> bool, is_checked: &dyn Fn(bool) -> bool| {
            i64::from(plan(&case.p.plan) && is_checked(true))
                + i64::from(plan(&case.u.plan) && is_checked(false))
        };
        covered += checked(|plan| *plan == Plan::Coverage, &|of_p| case.covers(of_p));
        counted += checked(|plan| matches!(plan, Plan::Count(..)), &|of_p| {
            case.counts(of_p)
        });
        let (problems, kinds) = run(&case, seed);
        if case.soft == Some(Soft::Kind) && problems.is_empty() {
            soft_rows += case.rows;
            soft_kept += kinds;
        }
        for problem in problems {
            found.entry(problem).or_default().push(seed);
        }
    }
    println!("{tested} schemas, {covered} coverage and {counted} count plans checked");
    for (problem, seeds) in &found {
        let first = &seeds[..seeds.len().min(5)];
        println!("{problem}: {} cases, seeds {first:?}", seeds.len());
    }
    // Enough of the cases have to be about something.
    assert!(tested * 2 > cases && covered > 0 && counted > 0 && soft_rows > 0);
    let kept = soft_kept as f64 / soft_rows as f64;
    println!("a soft rule holds for {kept:.3} of {soft_rows} rows");
    let expected = SOFT_SHARE + (1.0 - SOFT_SHARE) / 3.0;
    assert!((kept - expected).abs() < 0.04, "{kept}, not {expected}");
    let missed = found.remove(MISSED).map_or(0, |seeds| seeds.len() as i64);
    assert!(missed * 100 <= covered * MAX_MISSED_PERCENT);
    if let Some((problem, seeds)) = found.first_key_value() {
        let schema = Case::draw(seeds[0]).map(|case| case.schema());
        panic!(
            "{problem}, seed {}\n{}",
            seeds[0],
            schema.unwrap_or_default()
        );
    }
}

/// A column of `T` that depends on `base`, and what has to hold for its text and that of `base`.
struct Dependent {
    ty: &'static str,
    decorators: &'static str,
    /// Position in [`BASES`].
    base: usize,
    holds: fn(&str, &str) -> bool,
}

/// Columns that a cross-row rule sets: the declaration, and the value it sets.
const BASES: [(&str, &str); 3] = [
    ("num: int @default(50)", "T.num: 10"),
    (
        "day: date @default(\"2024-06-01\")",
        "T.day: \"'2025-03-01'\"",
    ),
    ("nm: string @default(\"Zed Young\")", "T.nm: \"'Al Bo'\""),
];

fn number(text: &str) -> i64 {
    text.parse().expect("a number")
}

fn day(text: &str) -> NaiveDate {
    NaiveDate::parse_from_str(&text[..10], "%Y-%m-%d").expect("a date")
}

const DEPENDENTS: [Dependent; 6] = [
    Dependent {
        ty: "int",
        decorators: "@range(1..100) @max(num)",
        base: 0,
        holds: |own, base| number(own) <= number(base),
    },
    Dependent {
        ty: "int",
        decorators: "@range(1..100) @min(num)",
        base: 0,
        holds: |own, base| number(own) >= number(base),
    },
    Dependent {
        ty: "date",
        decorators: "@after(day, 1..5)",
        base: 1,
        holds: |own, base| (1..=5).contains(&(day(own) - day(base)).num_days()),
    },
    Dependent {
        ty: "date",
        decorators: "@before(day, 1..5)",
        base: 1,
        holds: |own, base| (1..=5).contains(&(day(base) - day(own)).num_days()),
    },
    Dependent {
        ty: "datetime",
        decorators: "@within(5d, day)",
        base: 1,
        holds: |own, base| (day(own) - day(base)).num_days().abs() <= 5,
    },
    Dependent {
        ty: "slug",
        decorators: "@from(nm)",
        base: 2,
        holds: |own, base| {
            let first = base[..2].to_lowercase();
            own.to_lowercase().starts_with(&first)
        },
    },
];

/// Every constraint of a field holds after a cross-row rule set a value that it depends on,
/// whether another field requires it or not and whether it was null before.
#[test]
fn test_random_dependents_of_set_values_keep_their_constraints() {
    let mut found: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for seed in 0..CASES / 2 {
        let draw = &mut Draw(seed.wrapping_mul(0x2545_f491_4f6c_dd1d));
        let columns: Vec<&Dependent> = DEPENDENTS.iter().filter(|_| draw.chance(60)).collect();
        // `tr` requires some columns: always, or only once the rule sets it.
        let is_set = draw.chance(50);
        let (mut fields, mut required) = (String::new(), Vec::new());
        for (at, column) in columns.iter().enumerate() {
            let null = [None, None, Some("0.4"), Some("1")][draw.below(4) as usize];
            let rate = null.map_or(String::new(), |rate| format!(" @null_rate({rate})"));
            let (ty, decorators) = (column.ty, column.decorators);
            let mark = if null.is_some() { "?" } else { "" };
            fields += &format!("    c{at}: \"{ty}{mark} {decorators}{rate}\"\n");
            if draw.chance(50) {
                required.push(at);
            }
        }
        let names: Vec<String> = required.iter().map(|at| format!("c{at}")).collect();
        let trigger = match names.is_empty() {
            true => String::new(),
            false => format!(" @dependent_required({})", names.join(", ")),
        };
        let rate = i64::from(is_set);
        let bases: String = BASES.map(|(base, _)| format!("    {base}\n")).concat();
        let mut sets = BASES.map(|(_, set)| set).to_vec();
        if is_set {
            sets.push("T.tr: \"'y'\"");
        }
        let sets = sets.join(", ");
        let schema = format!(
            r#"domain: t
volume: {{T: 30}}
entities:
  T:
    id: int @primary @auto
    grp: int @range(1..3)
{bases}    tr: string? @len(3..5) @null_rate({rate}){trigger}
{fields}rules:
  - cross_row:
      entity: T
      group_by: grp
      check: count(id) <= 2
      on_violation:
        set: {{{sets}}}
"#
        );
        let (result, warnings) = generate(&schema, seed);
        let mut problems: BTreeSet<String> = warnings.into_iter().collect();
        problems.retain(|w| !w.starts_with("cross_row rule on T: check violated"));
        match result {
            Err(error) => drop(problems.insert(error.to_string())),
            Ok(ds) => {
                for row in &ds.entities["T"].rows {
                    for (at, column) in columns.iter().enumerate() {
                        let value = &row[&format!("c{at}")];
                        let base = BASES[column.base].0.split(':').next().unwrap_or_default();
                        let base = row[base].to_output_string();
                        if value.is_null() {
                            if required.contains(&at) && !row["tr"].is_null() {
                                problems.insert(format!("null {}", column.decorators));
                            }
                        } else if !(column.holds)(&value.to_output_string(), &base) {
                            problems.insert(column.decorators.to_string());
                        }
                    }
                }
            }
        }
        for problem in problems {
            found.entry(problem).or_default().push(seed);
        }
    }
    assert!(found.is_empty(), "{found:#?}");
}

/// Rules that few parents satisfy leave the chances of those parents, relative to each other, as
/// the reference alone has them: what drawing whole rows until one fits would give.
#[test]
fn test_random_repaired_references_keep_their_distribution() {
    const ROWS: usize = 1000;
    let mut found = Vec::new();
    for seed in 0..60u64 {
        let draw = &mut Draw(seed.wrapping_mul(0x9fb2_1c65_1e98_df25));
        let is_listed = draw.chance(50);
        let values = if is_listed { 8 } else { draw.between(60, 100) };
        let parents = values * if is_listed { 1 } else { draw.between(1, 3) };
        let low = values - draw.between(2, 4);
        let other = draw.below(low - 1);
        let (rule, fits): (String, Box<dyn Fn(i64) -> bool>) = match draw.below(6) {
            0 => (format!("T.p.v >= {low}"), Box::new(move |v| v >= low)),
            1 => (
                format!("T.p.v > {low} or T.p.v == {other}"),
                Box::new(move |v| v > low || v == other),
            ),
            2 => (
                format!("T.p.v >= {} and T.p.v != {low}", low - 1),
                Box::new(move |v| v >= low - 1 && v != low),
            ),
            3 => ("T.p.v >= T.q".into(), Box::new(move |v| v >= low)),
            4 => (
                format!("T.p.v == T.q or T.p.v == {other}"),
                Box::new(move |v| v == low || v == other),
            ),
            _ => (
                format!("T.p.v in [{low}, {other}]"),
                Box::new(move |v| v == low || v == other),
            ),
        };
        // Parents that do not fit get nearly all of the weight.
        let weight = |id: i64| match is_listed {
            true if fits(id - 1) => [0.001, 0.004, 0.0005, 0.002][(id % 4) as usize],
            true => 1.0,
            false => 1.0,
        };
        let list = match is_listed {
            true => {
                let ids: Vec<String> = (1..=parents).map(|id| id.to_string()).collect();
                let weights = (1..=parents).map(|id| format!("{id}: {}", weight(id)));
                let weights: Vec<String> = weights.collect();
                let (ids, weights) = (ids.join(", "), weights.join(", "));
                format!(" @values({ids}) @dist(weighted, {weights})")
            }
            false => String::new(),
        };
        let schema = format!(
            r#"domain: t
volume: {{P: {parents}, T: {ROWS}}}
entities:
  P:
    id: int @primary @auto
    v: int @derived((id - 1) % {values})
  T:
    id: int @primary @auto
    p: "->P{list}"
    q: int @range({low}..{low})
rules:
  - {rule} @strict
"#
        );
        let ds = generate(&schema, seed).0.expect("the rule can hold");
        let mut counts: BTreeMap<i64, f64> = BTreeMap::new();
        for row in &ds.entities["T"].rows {
            let id = row["p"].unwrap_ref().as_i64().expect("a parent");
            *counts.entry(id).or_default() += 1.0 / ROWS as f64;
        }
        let fitting: Vec<i64> = (1..=parents).filter(|id| fits((id - 1) % values)).collect();
        let total: f64 = fitting.iter().map(|&id| weight(id)).sum();
        let difference = |id: &i64| {
            let share = counts.get(id).copied().unwrap_or(0.0);
            (share - weight(*id) / total).abs()
        };
        let distance = fitting.iter().map(difference).sum::<f64>() / 2.0;
        if distance > 0.12 {
            found.push(format!(
                "seed {seed}: {distance:.2} for {rule}{list}, {} parents",
                fitting.len()
            ));
        }
    }
    assert!(found.is_empty(), "{found:#?}");
}

/// How a rule reads the parent, none of them directly.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Indirect {
    Lookup,
    Derived,
    After,
    From,
}

/// A planned reference beside a rule that turns down some of its parents, always or depending on
/// a drawn field.
struct IndirectCase {
    parents: i64,
    rows: i64,
    plan: Plan,
    kind: Indirect,
    /// The drawn field is at most this; parents have a value up to 99.
    limit: i64,
    null_rate: f64,
}

const NULL_RATE: f64 = 0.35;

impl IndirectCase {
    fn draw(seed: u64) -> Self {
        let draw = &mut Draw(seed.wrapping_mul(0xd134_2543_de82_ef95));
        let parents = match draw.chance(50) {
            true => draw.between(20, 60),
            false => draw.between(260, 500),
        };
        let kind = match draw.below(4) {
            0 => Indirect::Lookup,
            1 => Indirect::Derived,
            2 => Indirect::After,
            _ => Indirect::From,
        };
        // Either every parent fits some rows, or the last ones fit none.
        let limit = [129, 69][draw.below(2) as usize];
        let mut case = Self {
            parents,
            rows: 0,
            plan: Plan::Unique,
            kind,
            limit,
            null_rate: 0.0,
        };
        let fitting = (1..=parents).filter(|&id| case.share(id) > 0.0).count() as i64;
        match draw.below(6) {
            0 => {
                case.plan = Plan::Coverage;
                case.rows = parents * 2;
            }
            1 if fitting == parents => {
                let lo = draw.between(0, 1);
                case.plan = Plan::Count(lo, lo + 2);
                case.rows = parents * (lo + 1);
            }
            2..=3 => {
                case.null_rate = NULL_RATE;
                case.rows = parents * draw.between(50, 100) / 100;
            }
            _ => {
                let most = if fitting == parents { 100 } else { 90 };
                case.rows = (parents * draw.between(50, 100) / 100).min(fitting * most / 100);
            }
        }
        case
    }

    fn value(id: i64) -> i64 {
        id * 37 % 100
    }

    fn holds(&self, id: i64, drawn: i64) -> bool {
        match self.kind {
            Indirect::From => Self::value(id) % 5 != 0,
            Indirect::After => (id - 1) * 100 <= drawn * self.parents,
            _ => Self::value(id) <= drawn,
        }
    }

    /// The share of rows that the parent fits.
    fn share(&self, id: i64) -> f64 {
        let fits = (0..=self.limit).filter(|&drawn| self.holds(id, drawn));
        fits.count() as f64 / (self.limit + 1) as f64
    }

    fn schema(&self) -> String {
        let plan = match self.plan {
            Plan::Unique => " @unique",
            Plan::Coverage => " @coverage(all)",
            _ => "",
        };
        let collection = match self.plan {
            Plan::Count(lo, hi) => format!("    ts: \"[T] @count({lo}..{hi})\"\n"),
            _ => String::new(),
        };
        let null = match self.null_rate > 0.0 {
            true => format!("? @null_rate({})", self.null_rate),
            false => String::new(),
        };
        let (field, rule) = match self.kind {
            Indirect::Lookup => ("int? @lookup(p, v)", "T.x <= T.h"),
            Indirect::Derived => ("int? @derived(p.v * 2)", "T.x <= 2 * T.h"),
            Indirect::After => (
                "date @after(p.d, 0..0)",
                "days_between(\"2024-01-01\", T.x) * 100 <= T.h * T.size",
            ),
            Indirect::From => ("slug? @from(nm) @null_rate(0)", "T.x != \"name-0\""),
        };
        format!(
            r#"domain: t
volume: {{P: {}, T: {}}}
entities:
  P:
    id: int @primary @auto
    v: int @derived(id * 37 % 100)
    w: int @derived(v % 5)
    nm: string @derived(concat("name ", w))
    d: date @series(start="2024-01-01", interval="1d")
{collection}  T:
    id: int @primary @auto
    p: "->P{null}{plan}"
    h: int @range(0..{})
    size: int @derived({})
    nm: string? @lookup(p, nm)
    x: "{field}"
rules:
  - T.p == null or {rule} @strict
"#,
            self.parents, self.rows, self.limit, self.parents,
        )
    }

    /// The share of nulls when whole rows are drawn, with a parent that is not taken yet, until
    /// one fits.
    fn expected_nulls(&self, draw: &mut Draw) -> i64 {
        let mut free: Vec<i64> = (1..=self.parents).collect();
        let mut nulls = 0;
        for _ in 0..self.rows {
            loop {
                if draw.chance((self.null_rate * 100.0) as i64) {
                    nulls += 1;
                    break;
                }
                let at = draw.below(free.len() as i64) as usize;
                if self.holds(free[at], draw.between(0, self.limit)) {
                    free.swap_remove(at);
                    break;
                }
            }
        }
        nulls
    }
}

#[test]
fn test_random_plans_hold_beside_rules_that_read_the_parent_indirectly() {
    let requested = std::env::var("REPAIR_CASES").ok();
    let cases = requested.and_then(|n| n.parse().ok()).unwrap_or(CASES) / 4;
    let mut found: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let (mut covered, mut missed) = (0, 0);
    let (mut nullable, mut nulls, mut expected) = (0, 0, 0);
    for seed in 0..cases {
        let case = IndirectCase::draw(seed);
        let (result, warnings) = generate(&case.schema(), seed);
        let ds = match result {
            Ok(ds) => ds,
            Err(error) => {
                let text = error.to_string();
                let text = text.split(" by row").next().unwrap_or_default();
                let kind = format!("{:?} {}: {text}", case.plan, case.parents > 256);
                found.entry(kind).or_default().push(seed);
                continue;
            }
        };
        let mut children: BTreeMap<i64, i64> = BTreeMap::new();
        let rows = &ds.entities["T"].rows;
        for row in rows {
            let Some(id) = row["p"].unwrap_ref().as_i64() else {
                nulls += 1;
                continue;
            };
            *children.entry(id).or_default() += 1;
            let drawn = row["h"].as_i64().expect("a number");
            if !case.holds(id, drawn) {
                found
                    .entry(format!("rule {:?}", case.kind))
                    .or_default()
                    .push(seed);
            }
        }
        let children_of = |id: i64| children.get(&id).copied().unwrap_or(0);
        match case.plan {
            Plan::Coverage => {
                let reachable: Vec<i64> = (1..=case.parents)
                    .filter(|&id| case.share(id) > 0.0)
                    .collect();
                covered += reachable.len();
                missed += reachable.iter().filter(|&&id| children_of(id) == 0).count();
            }
            Plan::Count(lo, hi) => {
                if (1..=case.parents).any(|id| !(lo..=hi).contains(&children_of(id))) {
                    found.entry("@count".into()).or_default().push(seed);
                }
            }
            _ => {
                if children.values().any(|&n| n > 1) {
                    found.entry("@unique".into()).or_default().push(seed);
                }
                if !warnings.is_empty() {
                    found.entry(warnings.join("; ")).or_default().push(seed);
                }
            }
        }
        if case.null_rate > 0.0 {
            nullable += case.rows;
            expected += case.expected_nulls(&mut Draw(seed));
        }
    }
    for (problem, seeds) in &found {
        println!(
            "{problem}: {} cases, {:?}",
            seeds.len(),
            &seeds[..seeds.len().min(5)]
        );
    }
    let (share, expected) = (
        nulls as f64 / nullable as f64,
        expected as f64 / nullable as f64,
    );
    println!("{cases} schemas; {missed} of {covered} parents missed; {share:.3} nulls, {expected:.3} expected");
    assert!(found.is_empty());
    assert!(
        covered > 0 && missed * 100 <= covered,
        "{missed} of {covered}"
    );
    assert!((share - expected).abs() < 0.03, "{share}, not {expected}");
}

/// Rows without a date for a window are drawn again, but not at the cost of the soft rules.
#[test]
fn test_random_date_windows_leave_the_soft_rules_their_retries() {
    const ROWS: i32 = 500;
    for seed in 0..40u64 {
        let draw = &mut Draw(seed.wrapping_mul(0xa076_1d64_78bd_642f));
        let (month, limit) = (draw.between(2, 11), draw.between(30, 90));
        let schema = format!(
            r#"domain: t
volume: {{T: {ROWS}}}
entities:
  T:
    id: int @primary @auto
    a: int @range(1..100)
    start: date @range(2020-01-01..2020-12-31)
    end: date @range(2020-01-01..2020-{month:02}-01) @after(start)
rules:
  - T.a <= {limit} @probability(1.0)
"#
        );
        let ds = generate(&schema, seed).0.expect("no rule is strict");
        let rows = ds.entities["T"].rows.iter();
        let broken = rows.filter(|row| row["a"].as_i64() > Some(limit)).count() as f64;
        // All of the first eleven draws of a row break the rule.
        let expected = (1.0 - limit as f64 / 100.0).powi(11) * f64::from(ROWS);
        assert!(
            broken <= 2.0 * expected + 4.0,
            "seed {seed}: {broken}, {expected}"
        );
    }
}
