//! Pre-generation cost estimate bounding what a single `generate` call may produce.
//!
//! The row cap alone does not bound work: `@count(5000000)`, nested lists, reusable types,
//! and chained `@derived` concatenation multiply values inside one row. [`check_budget`]
//! computes a saturating upper bound from the schema before any row is generated.

use std::collections::{BTreeMap, BTreeSet};

use datjit::{
    list_len, parse_regex, planned_entity_rows, resolve_volumes, BinaryOp, CompoundType,
    DdlDocument, Decorator, Entity, EnumRef, Expression, Field, GenerationProfile, IndexMap,
    LiteralValue, PatternKind, PrimitiveType, ReferenceType, RegexNode, RuleExpression, TypeExpr,
};

use crate::tool::ToolError;

/// Maximum scalar values (upper bound) a single `generate` call may produce.
pub const MAX_GENERATED_VALUES: u64 = 5_000_000;
/// Maximum estimated in-memory/serialized size of the values of a single `generate` call.
pub const MAX_GENERATED_BYTES: u64 = 256 * 1024 * 1024;

/// Nominal size of a generated scalar; explicit lengths and literals are added on top.
const SCALAR_BYTES: u64 = 64;
/// Extra size of one unit of a `text.*` semantic value such as `text.paragraph`.
const PROSE_BYTES: u64 = 512;
/// Most entries in a `{K: V}` map.
const MAX_MAP_ENTRIES: u64 = 4;
/// Most nodes in one free-form `json` value (depth 2, fan-out 4).
const JSON_NODES: u64 = 21;
/// Size of one free-form `json` value.
const JSON_BYTES: u64 = 512;
/// Longest expansion of one `@pattern` template byte.
const PATTERN_EXPANSION: u64 = 8;
/// Most optional characters the generator adds to the shortest match of a regex pattern.
const REGEX_EXTRA_LEN: u64 = 1_000;
/// Rounds the generator adds to the minimum of `*`, `+`, and `{n,}`.
const REGEX_OPEN_REPEAT: u32 = 8;
/// Characters drawn one by one, for `@len` and regex patterns, in the time of one value.
const CHARS_PER_VALUE: u64 = 8;
/// `@unique_items` draws at most this many candidates per requested item.
const UNIQUE_ATTEMPTS: u64 = 100;
/// Average extra size per scalar under the `edge` and `hostile` boundary tables.
const BOUNDARY_BYTES: u64 = 128;
/// Longest chain of not-yet-measured expression fields the estimate follows.
const MAX_EXPRESSION_CHAIN: usize = 128;
/// Depth at which the generator itself rejects nested reusable types.
const MAX_TYPE_DEPTH: usize = 16;

/// Upper-bound cost of generating one field, row, or dataset.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Cost {
    values: u64,
    bytes: u64,
}

impl Cost {
    const SCALAR: Self = Self {
        values: 1,
        bytes: SCALAR_BYTES,
    };

    fn plus(self, other: Self) -> Self {
        Self {
            values: self.values.saturating_add(other.values),
            bytes: self.bytes.saturating_add(other.bytes),
        }
    }

    fn times(self, n: u64) -> Self {
        Self {
            values: self.values.saturating_mul(n),
            bytes: self.bytes.saturating_mul(n),
        }
    }

    fn max(self, other: Self) -> Self {
        Self {
            values: self.values.max(other.values),
            bytes: self.bytes.max(other.bytes),
        }
    }

    fn with_characters(self, n: u64) -> Self {
        Self {
            values: self.values.saturating_add(n / CHARS_PER_VALUE),
            bytes: self.bytes.saturating_add(n),
        }
    }

    fn with_bytes(self, extra: u64) -> Self {
        Self {
            bytes: self.bytes.saturating_add(extra),
            ..self
        }
    }
}

/// Reject `doc` when generating it with `volumes` could exceed the value or byte budget.
pub(crate) fn check_budget(
    doc: &DdlDocument,
    volumes: &IndexMap<String, usize>,
    profile: GenerationProfile,
) -> Result<(), ToolError> {
    // Resolved once: the estimate looks volumes up for every reference.
    let volumes = &resolve_volumes(doc, volumes);
    let mut estimator = Estimator {
        doc,
        volumes,
        types: BTreeMap::new(),
        sizes: BTreeMap::new(),
        active: BTreeSet::new(),
        set_by_rules: set_by_rules(doc),
        boundary_values: profile != GenerationProfile::Realistic,
    };
    let estimate = estimator.dataset();
    let refuse = |total: u64, unit: &str, cap: u64, (largest, source): &(u64, String)| {
        Err(ToolError::new(format!(
            "schema may generate up to {total} {unit}, which exceeds cap {cap}; \
             most come from {source} (up to {largest}): lower the volumes or simplify it"
        )))
    };
    let total = estimate.total;
    if total.values > MAX_GENERATED_VALUES {
        return refuse(
            total.values,
            "values",
            MAX_GENERATED_VALUES,
            &estimate.most_values,
        );
    }
    if total.bytes > MAX_GENERATED_BYTES {
        return refuse(
            total.bytes,
            "bytes",
            MAX_GENERATED_BYTES,
            &estimate.most_bytes,
        );
    }
    Ok(())
}

/// Cost of the whole dataset, and the largest contributor to each part of it.
#[derive(Default)]
struct Estimate {
    total: Cost,
    most_values: (u64, String),
    most_bytes: (u64, String),
}

impl Estimate {
    fn add(&mut self, cost: Cost, source: impl Fn() -> String) {
        self.total = self.total.plus(cost);
        if cost.values > self.most_values.0 {
            self.most_values = (cost.values, source());
        }
        if cost.bytes > self.most_bytes.0 {
            self.most_bytes = (cost.bytes, source());
        }
    }
}

struct Estimator<'a> {
    doc: &'a DdlDocument,
    volumes: &'a IndexMap<String, usize>,
    /// Reusable type cost by `(name, nesting depth)`.
    types: BTreeMap<(&'a str, usize), Cost>,
    /// Cell size by `(entity, field)`.
    sizes: BTreeMap<(&'a str, &'a str), u64>,
    /// Fields whose size is being computed, to stop on reference cycles.
    active: BTreeSet<(&'a str, &'a str)>,
    set_by_rules: BTreeMap<(&'a str, &'a str), Vec<&'a Expression>>,
    /// The `edge` or `hostile` profile replaces values by longer ones.
    boundary_values: bool,
}

impl<'a> Estimator<'a> {
    fn dataset(&mut self) -> Estimate {
        // Every rule is evaluated against rows; long expressions cost proportionally more.
        let rules = self.doc.rules.iter().fold(0u64, |acc, rule| {
            let len = rule.raw_expr.as_deref().map_or(0, str::len) as u64;
            acc.saturating_add(1 + len / 64)
        });
        let mut estimate = Estimate::default();
        for (name, entity) in &self.doc.entities {
            let rows = self.rows(name);
            let rules = Cost {
                values: rules / 8,
                bytes: 0,
            };
            estimate.add(rules.times(rows), || format!("the rules on {name}"));
            for (field_name, field) in &entity.fields {
                let values = self.field(entity, field, 0).values;
                let mut bytes = self
                    .cell_bytes(entity, field_name)
                    .saturating_add(field_name.len() as u64);
                if self.boundary_values {
                    bytes = bytes.saturating_add(values.saturating_mul(BOUNDARY_BYTES));
                }
                let cost = Cost { values, bytes };
                estimate.add(cost.times(rows), || format!("{name}.{field_name}"));
            }
        }
        estimate
    }

    fn rows(&self, entity: &str) -> u64 {
        planned_entity_rows(entity, self.doc, self.volumes) as u64
    }

    /// Size of one cell, following `@derived`-style expressions and `@lookup` into other cells.
    fn cell_bytes(&mut self, entity: &'a Entity, field_name: &str) -> u64 {
        let Some((name, field)) = entity.fields.get_key_value(field_name) else {
            return SCALAR_BYTES;
        };
        let key = (entity.name.as_str(), name.as_str());
        if let Some(&known) = self.sizes.get(&key) {
            return known;
        }
        if self.active.contains(&key) {
            return SCALAR_BYTES;
        }
        if self.active.len() >= MAX_EXPRESSION_CHAIN {
            return u64::MAX;
        }
        self.active.insert(key);
        let mut size = self.field(entity, field, 0).bytes;
        for dec in &field.decorators {
            let computed = match dec {
                Decorator::Derived(expr) => self.expr_bytes(entity, expr),
                Decorator::Compute(branches) => branches
                    .iter()
                    .map(|b| self.expr_bytes(entity, &b.value))
                    .max()
                    .unwrap_or(0),
                Decorator::DefaultChain {
                    sources, fallback, ..
                } => {
                    let from_sources = sources
                        .iter()
                        .map(|path| self.path_bytes(entity, &path.segments))
                        .max()
                        .unwrap_or(0);
                    let from_fallback = fallback
                        .as_ref()
                        .map_or(0, |expr| self.expr_bytes(entity, expr));
                    from_sources.max(from_fallback)
                }
                Decorator::Lookup {
                    ref_field,
                    take_field,
                } => self.lookup_bytes(entity, ref_field, take_field),
                _ => 0,
            };
            size = size.max(computed);
        }
        for expr in self.set_by_rules.get(&key).cloned().unwrap_or_default() {
            size = size.max(self.expr_bytes(entity, expr));
        }
        self.active.remove(&key);
        self.sizes.insert(key, size);
        size
    }

    fn lookup_bytes(&mut self, entity: &'a Entity, ref_field: &str, take_field: &str) -> u64 {
        self.walk(entity, &[ref_field, take_field]).0
    }

    fn entity(&self, current: &'a Entity, name: &str) -> Option<&'a Entity> {
        if name == "self" {
            Some(current)
        } else {
            self.doc.entities.get(name)
        }
    }

    /// Follow a path from a row of `entity` through its references. Returns the size of
    /// the largest value found on the way, copies included, and the largest single item.
    fn walk<S: AsRef<str>>(&mut self, entity: &'a Entity, segments: &[S]) -> (u64, u64) {
        let (mut total, mut largest) = (SCALAR_BYTES, SCALAR_BYTES);
        // Entities the path may have reached, with the number of rows it reaches there.
        let mut reached = BTreeMap::from([(entity.name.as_str(), (entity, 1u64))]);
        for segment in segments {
            let segment = segment.as_ref();
            let mut next = BTreeMap::new();
            for (current, rows) in reached.into_values() {
                let Some(field) = current.fields.get(segment) else {
                    continue;
                };
                let bytes = self.cell_bytes(current, segment);
                let items = self.item_count(current, field);
                total = total.max(bytes.saturating_mul(rows));
                largest = largest.max(bytes / items.max(1));
                let rows = rows.saturating_mul(items);
                let mut targets = Vec::new();
                reference_targets(&field.type_expr, &mut targets);
                for target in targets {
                    if let Some(target) = self.entity(current, target) {
                        let known = next.entry(target.name.as_str()).or_insert((target, rows));
                        known.1 = known.1.max(rows);
                    }
                }
            }
            reached = next;
        }
        (total, largest)
    }

    /// Most items one cell of `field` holds.
    fn item_count(&self, entity: &Entity, field: &Field) -> u64 {
        match field.type_expr.unwrap_nullable() {
            TypeExpr::Reference(
                ReferenceType::HasMany { target, .. } | ReferenceType::ManyToMany { target, .. },
            ) => match field.inverse_field {
                Some(_) => self.inverse_items(entity, target),
                None => max_items(&field.decorators).min(self.rows(own_name(entity, target))),
            },
            TypeExpr::Compound(CompoundType::List(_)) => max_items(&field.decorators),
            _ => 1,
        }
    }

    /// Items per row of a reverse collection. Every row of the other entity is listed by at
    /// most one row of this one.
    fn inverse_items(&self, entity: &Entity, target: &str) -> u64 {
        self.rows(target).div_ceil(self.rows(&entity.name).max(1))
    }

    /// `walk` for a path in an expression, which may start with an entity name.
    fn walk_path(&mut self, entity: &'a Entity, segments: &[String]) -> (u64, u64) {
        match segments {
            [first, rest @ ..] if !rest.is_empty() && !entity.fields.contains_key(first) => {
                match self.doc.entities.get(first) {
                    Some(start) => self.walk(start, rest),
                    None => self.walk(entity, segments),
                }
            }
            _ => self.walk(entity, segments),
        }
    }

    fn path_bytes(&mut self, entity: &'a Entity, segments: &[String]) -> u64 {
        self.walk_path(entity, segments).0
    }

    fn expr_bytes(&mut self, entity: &'a Entity, expr: &Expression) -> u64 {
        match expr {
            Expression::Literal(LiteralValue::String(s)) => s.len() as u64,
            Expression::Literal(_) => 8,
            Expression::FieldRef(path) => self.path_bytes(entity, &path.segments),
            Expression::List(items) => self.expr_sum(entity, items),
            Expression::FunctionCall { name, args } => match name.as_str() {
                "concat" | "lower" | "upper" | "slug" | "slugify" => {
                    self.expr_sum(entity, args).saturating_add(SCALAR_BYTES)
                }
                "coalesce" => self.expr_max(entity, args),
                "if" => self.expr_max(entity, args.get(1..).unwrap_or_default()),
                // One of the items, which may be a long string.
                "min" | "max" => match args.as_slice() {
                    [Expression::FieldRef(path)] => self.walk_path(entity, &path.segments).1,
                    _ => self.expr_max(entity, args),
                },
                // Every other function returns one number, date, or boolean.
                _ => SCALAR_BYTES,
            },
            Expression::BinaryOp {
                left,
                op: BinaryOp::Add,
                right,
            } => self
                .expr_bytes(entity, left)
                .saturating_add(self.expr_bytes(entity, right)),
            Expression::BinaryOp { .. } => SCALAR_BYTES,
            Expression::UnaryOp { .. } => SCALAR_BYTES,
            Expression::InList { .. } => 8,
        }
    }

    fn expr_max(&mut self, entity: &'a Entity, items: &[Expression]) -> u64 {
        items
            .iter()
            .map(|item| self.expr_bytes(entity, item))
            .max()
            .unwrap_or(0)
            .max(SCALAR_BYTES)
    }

    fn expr_sum(&mut self, entity: &'a Entity, items: &[Expression]) -> u64 {
        items.iter().fold(0, |acc: u64, item| {
            acc.saturating_add(self.expr_bytes(entity, item))
        })
    }

    /// Cost of the field's own type and decorators, excluding expressions over other fields.
    fn field(&mut self, entity: &Entity, field: &'a Field, depth: usize) -> Cost {
        let mut cost = match (&field.inverse_field, field.type_expr.unwrap_nullable()) {
            (Some(_), TypeExpr::Reference(ReferenceType::HasMany { target, .. })) => Cost::SCALAR
                .times(self.inverse_items(entity, target))
                .plus(Cost::SCALAR),
            _ => self.type_cost(entity, &field.type_expr, &field.decorators, depth),
        };
        for dec in &field.decorators {
            match dec {
                Decorator::Len(lo, hi) => {
                    cost = cost.with_characters((*lo).max(*hi) as u64);
                }
                Decorator::Pattern(PatternKind::Regex(_)) => {
                    cost = cost.with_characters(literal_bytes(dec));
                    continue;
                }
                Decorator::LlmValues { count, .. } => {
                    cost = cost.plus(Cost::SCALAR.times(*count as u64));
                }
                Decorator::Profile(_) => {
                    cost = cost.with_bytes(cost.values.saturating_mul(BOUNDARY_BYTES));
                }
                _ => {}
            }
            cost = cost.with_bytes(literal_bytes(dec));
        }
        cost
    }

    fn type_cost(
        &mut self,
        entity: &Entity,
        ty: &'a TypeExpr,
        decorators: &[Decorator],
        depth: usize,
    ) -> Cost {
        match ty {
            TypeExpr::Primitive(PrimitiveType::Json) => Cost {
                values: JSON_NODES,
                bytes: JSON_BYTES,
            },
            TypeExpr::Primitive(PrimitiveType::String(Some(n)) | PrimitiveType::Bytes(Some(n))) => {
                Cost::SCALAR.with_bytes((*n as u64).min(512))
            }
            TypeExpr::Semantic(semantic) if semantic.namespace == "text" => {
                // `text.paragraphs(N)` and `text.lorem(N)` repeat their unit N times.
                let repeat = semantic
                    .params
                    .first()
                    .and_then(|p| p.trim_matches(['"', '\'']).parse::<u64>().ok())
                    .unwrap_or(1);
                Cost::SCALAR.with_bytes(PROSE_BYTES.saturating_mul(repeat.max(1)))
            }
            TypeExpr::Primitive(_) | TypeExpr::Semantic(_) => Cost::SCALAR,
            TypeExpr::Enum(EnumRef::Inline(variants)) => {
                Cost::SCALAR.with_bytes(max_len(variants.iter().map(|v| v.to_string())))
            }
            TypeExpr::Enum(EnumRef::Named(name)) => self.named(name, depth),
            TypeExpr::Named(name) => self.named(name, depth),
            TypeExpr::Reference(reference) => self.reference(entity, reference, decorators),
            TypeExpr::Compound(compound) => match compound {
                CompoundType::Nullable(inner) => self.type_cost(entity, inner, decorators, depth),
                CompoundType::List(inner) => {
                    let item = self.type_cost(entity, inner, &[], depth);
                    let count = max_items(decorators);
                    let unique = decorators
                        .iter()
                        .any(|d| matches!(d, Decorator::UniqueItems));
                    let mut list = item.times(count).plus(Cost::SCALAR);
                    if unique && self.distinct_values(inner).is_some_and(|n| n < count) {
                        // The pool runs dry, so every allowed attempt is spent.
                        list.values = list.values.saturating_mul(UNIQUE_ATTEMPTS);
                    }
                    list
                }
                CompoundType::Map(key, value) => {
                    let key = self.type_cost(entity, key, &[], depth);
                    let value = self.type_cost(entity, value, &[], depth);
                    key.plus(value).times(MAX_MAP_ENTRIES).plus(Cost::SCALAR)
                }
                CompoundType::Tuple(items) => items.iter().fold(Cost::SCALAR, |acc, item| {
                    acc.plus(self.type_cost(entity, item, &[], depth))
                }),
                CompoundType::Union(variants) => variants.iter().fold(Cost::SCALAR, |acc, v| {
                    acc.max(self.type_cost(entity, v, decorators, depth))
                }),
            },
        }
    }

    fn named(&mut self, name: &str, depth: usize) -> Cost {
        if let Some(def) = self.doc.enums.get(name) {
            return Cost::SCALAR.with_bytes(max_len(def.variants.iter().map(|v| &v.value)));
        }
        let Some((key, def)) = self.doc.types.get_key_value(name) else {
            return Cost::SCALAR;
        };
        if depth >= MAX_TYPE_DEPTH {
            return Cost::SCALAR;
        }
        if let Some(&known) = self.types.get(&(key.as_str(), depth)) {
            return known;
        }
        let shell = Entity::new(def.name.clone());
        let mut cost = Cost::SCALAR;
        for (field_name, field) in &def.fields {
            cost = cost
                .plus(self.field(&shell, field, depth + 1))
                .with_bytes(field_name.len() as u64);
        }
        self.types.insert((key.as_str(), depth), cost);
        cost
    }

    fn reference(
        &self,
        entity: &Entity,
        reference: &ReferenceType,
        decorators: &[Decorator],
    ) -> Cost {
        match reference {
            ReferenceType::HasMany { target, .. } | ReferenceType::ManyToMany { target, .. } => {
                let rows = self.rows(own_name(entity, target));
                let items = max_items(decorators).min(rows);
                // Sampling without replacement first indexes every target row.
                let mut cost = Cost::SCALAR
                    .with_bytes(target.len() as u64)
                    .times(items)
                    .plus(Cost::SCALAR);
                cost.values = cost.values.saturating_add(rows / 64);
                cost
            }
            _ => {
                let longest = reference.targets().iter().map(|t| t.len()).max();
                Cost::SCALAR.with_bytes(longest.unwrap_or(0) as u64)
            }
        }
    }

    /// Number of distinct values for types with a small closed domain.
    fn distinct_values(&self, ty: &TypeExpr) -> Option<u64> {
        match ty {
            TypeExpr::Primitive(PrimitiveType::Bool) => Some(2),
            TypeExpr::Primitive(PrimitiveType::Null) => Some(1),
            TypeExpr::Primitive(PrimitiveType::Int(Some(8))) => Some(256),
            TypeExpr::Enum(EnumRef::Inline(variants)) => Some(variants.len() as u64),
            TypeExpr::Enum(EnumRef::Named(name)) | TypeExpr::Named(name) => {
                self.doc.enums.get(name).map(|d| d.variants.len() as u64)
            }
            TypeExpr::Semantic(_) => Some(0),
            _ => None,
        }
    }
}

/// The values that cross-row rules set on violation, by `(entity, field)`.
fn set_by_rules(doc: &DdlDocument) -> BTreeMap<(&str, &str), Vec<&Expression>> {
    let mut set = BTreeMap::<_, Vec<_>>::new();
    for rule in &doc.rules {
        let RuleExpression::CrossRow {
            on_violation: Some(action),
            ..
        } = &rule.expression
        else {
            continue;
        };
        for (path, expr) in &action.set_fields {
            if let [entity, field, ..] = path.segments.as_slice() {
                let column = (entity.as_str(), field.as_str());
                set.entry(column).or_default().push(expr);
            }
        }
    }
    set
}

/// Resolve the `self` target of a reference declared by `entity`.
fn own_name<'t>(entity: &'t Entity, target: &'t str) -> &'t str {
    if target == "self" {
        &entity.name
    } else {
        target
    }
}

fn reference_targets<'t>(ty: &'t TypeExpr, out: &mut Vec<&'t str>) {
    match ty {
        TypeExpr::Reference(ReferenceType::SelfRef { .. }) => out.push("self"),
        TypeExpr::Reference(reference) => out.extend(reference.targets()),
        TypeExpr::Compound(CompoundType::List(inner) | CompoundType::Nullable(inner)) => {
            reference_targets(inner, out);
        }
        TypeExpr::Compound(CompoundType::Union(items) | CompoundType::Tuple(items)) => {
            for item in items {
                reference_targets(item, out);
            }
        }
        _ => {}
    }
}

/// Longest list `decorators` allow.
fn max_items(decorators: &[Decorator]) -> u64 {
    list_len(decorators).1 as u64
}

/// Longest literal text a decorator can copy into the generated value.
fn literal_bytes(dec: &Decorator) -> u64 {
    match dec {
        Decorator::Values(values) => max_len(values),
        Decorator::Map {
            entries, default, ..
        } => max_len(entries.values().chain(default)),
        Decorator::Default(LiteralValue::String(s)) => s.len() as u64,
        Decorator::Pattern(PatternKind::Template(s)) => {
            (s.len() as u64).saturating_mul(PATTERN_EXPANSION)
        }
        Decorator::Pattern(PatternKind::Regex(s)) => parse_regex(s).map_or(0, |regex| {
            let limit = (regex.min_len() as u64).saturating_add(REGEX_EXTRA_LEN);
            regex_len(&regex).min(limit)
        }),
        Decorator::Llm { prompt, .. } | Decorator::LlmValues { prompt, .. } => prompt.len() as u64,
        _ => 0,
    }
}

/// Longest text the generator produces for `node`, before the limit on optional characters.
fn regex_len(node: &RegexNode) -> u64 {
    match node {
        RegexNode::Literal(_) | RegexNode::Any | RegexNode::Class(_) => 1,
        RegexNode::Concat(items) => items
            .iter()
            .fold(0, |sum: u64, item| sum.saturating_add(regex_len(item))),
        RegexNode::Alternate(items) => items.iter().map(regex_len).max().unwrap_or(0),
        RegexNode::Repeat { node, min, max } => {
            let rounds = max.unwrap_or(min.saturating_add(REGEX_OPEN_REPEAT));
            regex_len(node).saturating_mul(u64::from(rounds))
        }
    }
}

fn max_len<S: AsRef<str>>(items: impl IntoIterator<Item = S>) -> u64 {
    items
        .into_iter()
        .map(|s| s.as_ref().len() as u64)
        .max()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use datjit::DatjitService;

    fn check(yaml: &str) -> Result<(), ToolError> {
        let doc = DatjitService::new_default().parse(yaml).expect("parse");
        check_budget(&doc, &IndexMap::new(), GenerationProfile::Realistic)
    }

    fn one_field(volume: usize, field: &str) -> String {
        format!(
            "domain: d\nvolume: {{E: {volume}}}\nentities:\n  E:\n    id: uuid @primary\n    f: {field}\n"
        )
    }

    #[test]
    fn counts_lists_types_and_rows() {
        assert!(check(&one_field(100_000, "'[int] @count(10)'")).is_ok());
        assert!(check(&one_field(1, "'[int] @count(1000000)'")).is_ok());
        for (volume, field) in [
            (1, "'[int] @count(6000000)'".to_string()),
            (100_000, "'[int] @count(1..100)'".to_string()),
            (1, "'[bool] @count(100000) @unique_items'".to_string()),
            (1, format!("'{}int{}'", "[".repeat(12), "]".repeat(12))),
            (1, "string @len(1..1000000000)".to_string()),
            (1, "text.lorem(1000000000)".to_string()),
        ] {
            let err = check(&one_field(volume, &field)).expect_err(&field);
            assert!(err.0.contains("exceeds cap"), "{field}: {err}");
        }
    }

    #[test]
    fn follows_nested_reusable_types() {
        let mut yaml = String::from("domain: d\nvolume: {E: 1}\ntypes:\n");
        for i in 0..8 {
            yaml.push_str(&format!("  T{i}:\n    a: '[T{}] @count(10)'\n", i + 1));
        }
        yaml.push_str("  T8:\n    a: int\nentities:\n  E:\n    id: uuid @primary\n    f: T0\n");
        assert!(check(&yaml).is_err());
    }

    #[test]
    fn follows_doubling_derived_fields() {
        let chain = |n: usize| {
            let mut yaml = String::from(
                "domain: d\nvolume: {E: 1}\nentities:\n  E:\n    id: uuid @primary\n    f0: string\n",
            );
            for i in 1..=n {
                let p = i - 1;
                yaml.push_str(&format!("    f{i}: string @derived(f{p} + f{p})\n"));
            }
            yaml
        };
        assert!(check(&chain(5)).is_ok());
        assert!(check(&chain(40)).is_err());
    }

    #[test]
    fn long_reverse_expression_chain_does_not_overflow_the_stack() {
        let mut yaml =
            String::from("domain: d\nvolume: {E: 1}\nentities:\n  E:\n    id: uuid @primary\n");
        for i in 0..5_000 {
            yaml.push_str(&format!("    f{i}: int @derived(f{})\n", i + 1));
        }
        yaml.push_str("    f5000: int\n");
        assert!(check(&yaml).is_err());
    }

    #[test]
    fn checked_in_fixtures_stay_within_budget() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/fixtures");
        let svc = DatjitService::new_default();
        for entry in std::fs::read_dir(dir).expect("fixtures") {
            let path = entry.expect("entry").path();
            if path.extension().is_none_or(|e| e != "yaml") {
                continue;
            }
            let text = std::fs::read_to_string(&path).expect("read");
            let Ok(doc) = svc.parse(&text) else { continue };
            if datjit::planned_total_rows(&doc, &IndexMap::new()) > crate::MAX_TOTAL_ROWS {
                continue;
            }
            for profile in [GenerationProfile::Realistic, GenerationProfile::Hostile] {
                check_budget(&doc, &IndexMap::new(), profile)
                    .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            }
        }
    }

    fn users_and_posts(users: usize, posts: usize, user: &str, post: &str) -> String {
        format!(
            "domain: d\nvolume: {{U: {users}, P: {posts}}}\nentities:\n  U:\n    id: uuid @primary\n    ps: '[P]'\n{user}  P:\n    id: uuid @primary\n    u: ->U\n    a: int @range(1..9)\n{post}"
        )
    }

    #[test]
    fn functions_and_operators_that_return_one_value_cost_one_value() {
        for expr in [
            "a / sum(u.ps.a)",
            "avg(u.ps.a) - min(u.ps.a) * max(u.ps.a)",
            "count(u.ps)",
            "len(u.ps)",
            "if(sum(u.ps.a) > 3, 1, 2)",
        ] {
            let field = format!("    t: float @derived({expr})\n");
            check(&users_and_posts(1_000, 95_000, "", &field))
                .unwrap_or_else(|e| panic!("{expr}: {e}"));
        }
        // The collection itself, and text built from it, are still charged in full.
        for expr in ["u.ps.a", "concat(u.ps.a, a)", "coalesce(u.ps.a, a)"] {
            let field = format!("    t: any @derived({expr})\n");
            let err = check(&users_and_posts(100, 95_000, "", &field)).expect_err(expr);
            assert!(err.0.contains("P.t"), "{expr}: {err}");
        }
    }

    #[test]
    fn paths_multiply_through_every_collection_they_cross() {
        let field = "    n: any @derived(ps.u.ps)\n";
        assert!(check(&users_and_posts(1, 100, field, "")).is_ok());
        let err = check(&users_and_posts(1, 8_000, field, "")).expect_err("64M references");
        assert!(err.0.contains("U.n"), "{err}");
    }

    #[test]
    fn refusals_name_the_dominant_field() {
        let yaml = "domain: d\nvolume: {Small: 10, Big: 1000}\nentities:\n  Small:\n    id: uuid @primary\n    f: '[int] @count(100)'\n  Big:\n    id: uuid @primary\n    name: person.full\n    tags: '[int] @count(9000)'\n";
        let err = check(yaml).expect_err("values");
        assert!(
            err.0.contains("values") && err.0.contains("Big.tags"),
            "{err}"
        );
        let err =
            check(&yaml.replace("'[int] @count(9000)'", "text.lorem(900)")).expect_err("bytes");
        assert!(
            err.0.contains("bytes") && err.0.contains("Big.tags"),
            "{err}"
        );
    }

    #[test]
    fn values_set_by_cross_row_rules_count_for_their_column() {
        let schema = |column: &str| {
            let text = "z".repeat(10_000);
            format!(
                "domain: d\nvolume: {{E: 15000}}\nentities:\n  E:\n    id: int @primary @auto\n    \
                 v: enum(x, y)\n    t: string\n    u: string @derived(t)\nrules:\n  - cross_row:\n      \
                 entity: E\n      check: all_equal(v)\n      on_violation:\n        \
                 set: {{E.{column}: '\"{text}\"'}}\n        error: bad\n"
            )
        };
        // Only `t` and its copy `u` together are too large.
        assert!(check(&schema("t")).is_err());
        assert!(check(&schema("missing")).is_ok());
    }

    #[test]
    fn long_patterns_are_charged_by_their_longest_match() {
        let pattern = |p: &str| one_field(100_000, &format!("'string @pattern(\"{p}\")'"));
        assert!(check(&pattern("^[A-Z]{2}-[0-9]{4,8}$")).is_ok());
        assert!(check(&pattern("^[a-z]+(x|y{20})?$")).is_ok());
        assert!(check(&pattern("^[a-z]{1000}$")).is_err());
        assert!(check(&pattern("^([a-z]{30}){30}$")).is_err());
    }

    #[test]
    fn reverse_collections_cost_as_much_as_the_other_entity() {
        let yaml = |posts: usize| {
            format!("domain: d\nvolume: {{User: 1000, Post: {posts}}}\nentities:\n  User:\n    id: uuid @primary\n    posts: '[Post]'\n  Post:\n    id: uuid @primary\n    user: ->User\n")
        };
        let values = |posts: usize| {
            let doc = DatjitService::new_default()
                .parse(&yaml(posts))
                .expect("parse");
            assert!(doc.entities["User"].fields["posts"].inverse_field.is_some());
            Estimator {
                doc: &doc,
                volumes: &IndexMap::new(),
                types: BTreeMap::new(),
                sizes: BTreeMap::new(),
                active: BTreeSet::new(),
                set_by_rules: BTreeMap::new(),
                boundary_values: false,
            }
            .dataset()
            .total
            .values
        };
        assert_eq!(values(50_000) - values(10_000), 3 * 40_000);
    }
}
