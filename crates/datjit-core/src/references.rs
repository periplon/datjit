//! Checks that every name a schema mentions exists: fields read by decorators,
//! expressions, rules, coherence groups, triggers and tool overrides, entities in
//! `volume:` / `tools:`, and functions in expressions.

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;

use indexmap::{IndexMap, IndexSet};

use crate::error::DatjitError;
use crate::expr::{
    collect_calls, collect_field_paths, decorator_expressions, find_bare_date, visit_expressions,
};
use crate::kinds::{kinds, EnumSet, EnumSets, Kind};
use crate::literals::check_set_value;
use crate::model::{
    BoundTarget, DdlDocument, Decorator, Entity, Expression, Field, FieldPath, LiteralValue, Rule,
    RuleExpression,
};
use crate::render::render_decorator;
use crate::rules::RuleScope;
use crate::stateful::is_stateful;
use crate::temporal::parse_temporal_utc;
use crate::types::{CompoundType, EnumRef, PrimitiveType, ReferenceType, TypeExpr};
use crate::util::join_some;

/// Functions callable from expressions, with their minimum and maximum argument counts.
pub const FUNCTIONS: &[(&str, usize, usize)] = &[
    ("abs", 1, 1),
    ("add_days", 2, 2),
    ("all_equal", 1, usize::MAX),
    ("avg", 1, usize::MAX),
    ("coalesce", 1, usize::MAX),
    ("concat", 1, usize::MAX),
    ("count", 1, 1),
    ("date_diff", 2, 2),
    ("days_between", 2, 2),
    ("ends_with", 2, 2),
    ("if", 3, 3),
    ("len", 1, 1),
    ("lower", 1, 1),
    ("max", 1, usize::MAX),
    ("min", 1, usize::MAX),
    ("now", 0, 0),
    ("round", 1, 2),
    ("slug", 1, 1),
    ("slugify", 1, 1),
    ("starts_with", 2, 2),
    ("sum", 1, usize::MAX),
    ("upper", 1, 1),
    ("years_since", 1, 1),
];

/// The row's sequence number, for expression fields of an entity without a field of that name.
pub(crate) const SEQ: &str = "seq";

/// The type of `created_at`, `updated_at` and `deleted_at` when `_meta` adds them.
static IMPLICIT_TIME: TypeExpr = TypeExpr::Primitive(PrimitiveType::DateTime);

/// Where a path is resolved: the entity or reusable type whose row is being evaluated.
#[derive(Clone, Copy)]
struct Scope<'a> {
    doc: &'a DdlDocument,
    name: &'a str,
    fields: &'a IndexMap<String, Field>,
    entity: Option<&'a Entity>,
    /// Steps taken so far to follow the paths of the document.
    steps: &'a Cell<usize>,
}

/// How many steps following all paths may take: far more than any real schema needs, but
/// a bound for one whose paths each lead through thousands of types.
const MAX_PATH_STEPS: usize = 2_000_000;

/// Check that the value of `field` can follow the one its `@correlated` names.
pub fn check_correlated(
    doc: &DdlDocument,
    fields: &IndexMap<String, Field>,
    field: &Field,
) -> Result<(), String> {
    let mut sources = field.decorators.iter().filter_map(|d| match d {
        Decorator::Correlated(source, _) => Some(source),
        _ => None,
    });
    let Some(source_name) = sources.next() else {
        return Ok(());
    };
    if sources.next().is_some() {
        return Err("@correlated can be given only once".into());
    }
    if source_name == &field.name {
        return Err("@correlated: a field cannot follow itself".into());
    }
    let source = fields
        .get(source_name)
        .ok_or_else(|| format!("@correlated: unknown field {source_name}"))?;
    let sets_value = |d: &Decorator| {
        matches!(
            d,
            Decorator::Auto
                | Decorator::From(_)
                | Decorator::Derived(_)
                | Decorator::Compute(_)
                | Decorator::DefaultChain { .. }
                | Decorator::Lookup { .. }
                | Decorator::Map { .. }
                | Decorator::After { .. }
                | Decorator::Before { .. }
                | Decorator::Within(..)
        )
    };
    if is_stateful(field) || field.decorators.iter().any(sets_value) {
        return Err(
            "@correlated cannot be combined with a decorator that sets the value or date \
             itself (@auto, @from, @derived, compute:, default_chain:, @lookup, @map, @series, \
             @walk, @chain, @after, @before, @within)"
                .into(),
        );
    }
    match [field, source].iter().find(|f| !has_rank(doc, f)) {
        Some(f) => Err(format!(
            "@correlated needs number, date or enum fields, but {} is not one",
            f.name
        )),
        None => Ok(()),
    }
}

/// Whether `@auto` gives `field` a value that needs no count of the rows.
fn is_system_value(field: &Field) -> bool {
    matches!(
        field.type_expr.unwrap_nullable(),
        TypeExpr::Primitive(PrimitiveType::Date | PrimitiveType::DateTime | PrimitiveType::Uuid)
    )
}

/// Whether the values of `field` have an order that `@correlated` can follow.
fn has_rank(doc: &DdlDocument, field: &Field) -> bool {
    let is_text = |d: &Decorator| {
        matches!(
            d,
            Decorator::Pattern(_) | Decorator::Llm { .. } | Decorator::LlmValues { .. }
        )
    };
    let ty = field.type_expr.unwrap_nullable();
    let ordered = match ty {
        TypeExpr::Enum(EnumRef::Inline(_)) => true,
        TypeExpr::Enum(EnumRef::Named(name)) | TypeExpr::Named(name) => {
            doc.enums.contains_key(name)
        }
        _ => matches!(kinds(ty)[..], [Kind::Number | Kind::Date]),
    };
    ordered && !field.decorators.iter().any(is_text)
}

/// Whether a list is a value of `ty`.
fn holds_list(ty: &TypeExpr) -> bool {
    match ty.unwrap_nullable() {
        TypeExpr::Compound(CompoundType::Union(members)) => members.iter().any(holds_list),
        TypeExpr::Compound(CompoundType::List(_) | CompoundType::Tuple(_)) => true,
        TypeExpr::Reference(ReferenceType::HasMany { .. } | ReferenceType::ManyToMany { .. }) => {
            true
        }
        other => kinds(other) == [Kind::Untyped],
    }
}

/// Whether `ty` is a list or refers to several rows.
fn is_many(ty: &TypeExpr) -> bool {
    matches!(
        ty.unwrap_nullable(),
        TypeExpr::Compound(CompoundType::List(_))
            | TypeExpr::Reference(ReferenceType::HasMany { .. } | ReferenceType::ManyToMany { .. })
    )
}

/// What the next path segment can be looked up in.
enum Shape<'a> {
    Fields(Scope<'a>),
    /// Untyped data (`json`, `any`, maps), where any key may exist.
    Open,
}

pub(crate) fn check_references(doc: &DdlDocument) -> Result<(), DatjitError> {
    let steps = &Cell::new(0);
    for (name, entity) in &doc.entities {
        let scope = Scope::entity(doc, name, entity, steps);
        scope.check_fields()?;
        scope.check_groups_and_triggers(entity)?;
    }
    for (name, typedef) in &doc.types {
        Scope {
            doc,
            name,
            fields: &typedef.fields,
            entity: None,
            steps,
        }
        .check_fields()?;
    }
    for name in doc.volume.keys() {
        if !doc.entities.contains_key(name) {
            return Err(DatjitError::validation(format!(
                "volume: unknown entity {name}"
            )));
        }
    }
    check_tools(doc)?;
    let rules = Rules {
        doc,
        scope: RuleScope::new(doc),
        enums: EnumSets::new(doc),
        steps,
    };
    for (i, rule) in doc.rules.iter().enumerate() {
        rules
            .check(rule)
            .map_err(|message| DatjitError::validation(format!("rule #{}: {message}", i + 1)))?;
    }
    Ok(())
}

impl<'a> Scope<'a> {
    fn entity(
        doc: &'a DdlDocument,
        name: &'a str,
        entity: &'a Entity,
        steps: &'a Cell<usize>,
    ) -> Self {
        Self {
            doc,
            name,
            fields: &entity.fields,
            entity: Some(entity),
            steps,
        }
    }

    fn check_fields(&self) -> Result<(), DatjitError> {
        for (fname, field) in self.fields {
            for decorator in &field.decorators {
                self.check_decorator(field, decorator)
                    .map_err(|message| DatjitError::validation_field(self.name, fname, message))?;
            }
        }
        Ok(())
    }

    fn check_decorator(&self, field: &Field, decorator: &Decorator) -> Result<(), String> {
        for expr in decorator_expressions(decorator) {
            check_calls(expr)?;
            collect_field_paths(expr)
                .iter()
                .filter(|path| !self.is_seq(path))
                .try_for_each(|path| self.path(path))?;
        }
        match decorator {
            Decorator::Min {
                value: BoundTarget::Field(name),
                ..
            } => self.sibling("@min", name),
            Decorator::Max {
                value: BoundTarget::Field(name),
                ..
            } => self.sibling("@max", name),
            Decorator::Locale(name) if !self.fields.contains_key(name) && !is_locale_tag(name) => {
                Err(format!(
                    "@locale: {name} is neither a locale such as de-DE nor a field"
                ))
            }
            Decorator::Correlated(..)
            | Decorator::Unique
            | Decorator::Primary
            | Decorator::Id
            | Decorator::Coverage { .. }
            | Decorator::DependentRequired(_)
                if self.entity.is_none() =>
            {
                let shown = render_decorator(decorator);
                let name = shown.split('(').next().unwrap_or_default();
                Err(format!(
                    "{name} is not supported on fields of reusable types"
                ))
            }
            Decorator::Auto if self.entity.is_none() && !is_system_value(field) => Err(
                "@auto is only supported on date, datetime and uuid fields of reusable types"
                    .into(),
            ),
            Decorator::Correlated(..) => check_correlated(self.doc, self.fields, field),
            Decorator::Map { source_field, .. } => self.sibling("@map", source_field),
            Decorator::From(names) => names.iter().try_for_each(|n| self.sibling("@from", n)),
            Decorator::DependentRequired(names) => names
                .iter()
                .try_for_each(|n| self.sibling("@dependent_required", n)),
            Decorator::After { target, .. } => self.date_window("@after", field, target),
            Decorator::Before { target, .. } => self.date_window("@before", field, target),
            Decorator::Within(_, target) => self.date_window("@within", field, target),
            Decorator::Lookup {
                ref_field,
                take_field,
            } => {
                self.sibling("@lookup", ref_field)?;
                match self
                    .fields
                    .get(ref_field)
                    .map(|f| f.type_expr.unwrap_nullable())
                {
                    Some(TypeExpr::Reference(ReferenceType::Polymorphic { .. })) => {
                        return Err(polymorphic_lookup(ref_field, take_field));
                    }
                    Some(TypeExpr::Reference(
                        ReferenceType::HasMany { .. } | ReferenceType::ManyToMany { .. },
                    )) if !holds_list(&field.type_expr) => {
                        return Err(format!(
                            "@lookup: {ref_field} refers to many rows, so {} needs a list type; \
                             for a single value use an aggregate such as \
                             @derived(count({ref_field}))",
                            field.name
                        ));
                    }
                    Some(TypeExpr::Reference(_)) => {}
                    Some(TypeExpr::Compound(CompoundType::Union(members)))
                        if members.iter().any(|m| matches!(m, TypeExpr::Reference(_))) =>
                    {
                        return Err(polymorphic_lookup(ref_field, take_field));
                    }
                    _ => return Err(format!("@lookup: {ref_field} is not a reference")),
                }
                self.path(&FieldPath::new(vec![ref_field.clone(), take_field.clone()]))
                    .map_err(|e| format!("@lookup: {e}"))
            }
            Decorator::DefaultChain { sources, .. } => sources
                .iter()
                .filter(|source| !self.is_seq(source))
                .try_for_each(|s| self.path(s))
                .map_err(|e| format!("default_chain: {e}")),
            _ => Ok(()),
        }
    }

    fn is_seq(&self, path: &FieldPath) -> bool {
        self.entity.is_some() && !self.has_column(SEQ) && path.segments == [SEQ]
    }

    /// Check `@after`, `@before` or `@within`: dates on a field and a source that hold dates.
    fn date_window(&self, name: &str, field: &Field, target: &FieldPath) -> Result<(), String> {
        let holds_date = |ty: &TypeExpr| {
            kinds(ty)
                .iter()
                .any(|kind| matches!(kind, Kind::Date | Kind::Text | Kind::Untyped))
        };
        let types = self.resolve(target).map_err(|e| format!("{name}: {e}"))?;
        if !holds_date(&field.type_expr) {
            return Err(format!("{name} needs a date or datetime field"));
        }
        if !types.is_empty() && !types.iter().any(|ty| holds_date(ty)) {
            return Err(format!("{name}: {} is not a date", target.to_dotted()));
        }
        for length in 1..=target.segments.len() {
            let part = FieldPath::new(target.segments[..length].to_vec());
            if self
                .resolve(&part)
                .is_ok_and(|t| t.iter().any(|ty| is_many(ty)))
            {
                let part = part.to_dotted();
                return Err(format!(
                    "{name}: {part} holds many values, but it takes a single date; name a field \
                     that picks one, such as @derived(max({}))",
                    target.to_dotted()
                ));
            }
        }
        Ok(())
    }

    fn check_groups_and_triggers(&self, entity: &Entity) -> Result<(), DatjitError> {
        let in_entity = |message| DatjitError::validation_entity(self.name, message);
        for (group, members) in &entity.coherence_groups {
            for member in members {
                self.sibling(&format!("_coherence.{group}"), member)
                    .map_err(in_entity)?;
            }
        }
        for trigger in &entity.triggers {
            for name in trigger.on.iter().chain(&trigger.recompute) {
                self.path(&FieldPath::parse(name))
                    .map_err(|e| in_entity(format!("_triggers: {e}")))?;
            }
        }
        Ok(())
    }

    fn sibling(&self, user: &str, name: &str) -> Result<(), String> {
        if self.fields.contains_key(name) {
            Ok(())
        } else {
            Err(format!("{user}: unknown field {name}"))
        }
    }

    fn check_expression(&self, expr: &Expression) -> Result<(), String> {
        check_calls(expr)?;
        collect_field_paths(expr)
            .iter()
            .try_for_each(|path| self.path(path))
    }

    /// Check a dotted path the way the evaluator resolves it: an `Entity.` prefix naming
    /// this scope is dropped, then a field of this row wins over another entity's name.
    fn path(&self, path: &FieldPath) -> Result<(), String> {
        self.resolve(path).map(|_| ())
    }

    /// Check a path like [`Scope::path`] and return the declared types it can end in. None
    /// when they are unknown: the implicit `version` column or untyped data.
    fn resolve(&self, path: &FieldPath) -> Result<Vec<&'a TypeExpr>, String> {
        let mut segments = path.segments.as_slice();
        let mut scope = *self;
        let mut sees_internal = true;
        if let [first, rest @ ..] = segments {
            if !rest.is_empty() && first == self.name {
                segments = rest;
            } else if !rest.is_empty() && !self.has_column(first) {
                if let Some((name, entity)) = self.doc.entities.get_key_value(first) {
                    scope = Scope::entity(self.doc, name, entity, self.steps);
                    segments = rest;
                    sees_internal = false;
                }
            }
        }
        scope
            .walk(segments, sees_internal)
            .map_err(|problem| match path.segments.as_slice() {
                [_] => format!("{problem} (quote it if it is text)"),
                _ => format!("{problem} in {}", path.to_dotted()),
            })
    }

    /// `sees_internal`: whether `self` is the row being generated, whose `@internal` fields
    /// are still there. Other rows have lost theirs, except those read through a reverse
    /// collection, which is resolved before they are dropped.
    fn walk(
        self,
        segments: &[String],
        mut sees_internal: bool,
    ) -> Result<Vec<&'a TypeExpr>, String> {
        let mut shapes = vec![Shape::Fields(self)];
        let mut types = Vec::new();
        let mut collected = false;
        let mut previous = self.name.to_string();
        for segment in segments {
            let mut next = NextShapes::default();
            let mut found = false;
            let mut internal = false;
            types.clear();
            let mut owners = Vec::new();
            take_steps(self.steps, shapes.len())?;
            for shape in shapes {
                let Shape::Fields(scope) = shape else {
                    return Ok(Vec::new());
                };
                owners.push(scope.name);
                if let Some(field) = scope.fields.get(segment) {
                    if field.is_internal() && scope.entity.is_some() && !sees_internal {
                        internal = true;
                        continue;
                    }
                    found = true;
                    types.push(&field.type_expr);
                    collected |= field.inverse_field.is_some();
                    scope.shapes_of(&field.type_expr, &mut next);
                } else if scope.has_column(segment) {
                    found = true;
                    if segment.ends_with("_at") {
                        types.push(&IMPLICIT_TIME);
                    }
                }
            }
            if owners.is_empty() {
                return Err(format!("{previous} has no fields to look up {segment}"));
            }
            if internal && !found {
                return Err(format!(
                    "{segment} is @internal to {}, so other rows cannot read it",
                    join_some(&owners)
                ));
            }
            if !found {
                return Err(format!("unknown field {segment} of {}", join_some(&owners)));
            }
            shapes = next.shapes;
            previous.clone_from(segment);
            sees_internal = collected;
        }
        Ok(types)
    }

    fn has_column(&self, name: &str) -> bool {
        match self.entity {
            Some(entity) => entity.has_column(name),
            None => self.fields.contains_key(name),
        }
    }

    fn shapes_of(&self, ty: &'a TypeExpr, out: &mut NextShapes<'a>) {
        match ty {
            TypeExpr::Reference(reference) => {
                let targets = match reference.targets() {
                    targets if targets.is_empty() => vec!["self"],
                    targets => targets,
                };
                self.steps.set(self.steps.get() + targets.len());
                for target in targets {
                    if target == "self" {
                        out.push(Shape::Fields(*self));
                    } else if let Some((name, entity)) = self.doc.entities.get_key_value(target) {
                        out.push(Shape::Fields(Scope::entity(
                            self.doc, name, entity, self.steps,
                        )));
                    }
                }
            }
            TypeExpr::Named(name) => {
                if let Some(typedef) = self.doc.types.get(name) {
                    out.push(Shape::Fields(Scope {
                        doc: self.doc,
                        name,
                        fields: &typedef.fields,
                        entity: None,
                        steps: self.steps,
                    }));
                }
            }
            TypeExpr::Compound(compound) => match compound {
                CompoundType::List(inner) | CompoundType::Nullable(inner) => {
                    self.shapes_of(inner, out);
                }
                CompoundType::Tuple(elems) | CompoundType::Union(elems) => {
                    self.steps.set(self.steps.get() + elems.len());
                    for elem in elems {
                        self.shapes_of(elem, out);
                    }
                }
                CompoundType::Map(_, _) => out.push(Shape::Open),
            },
            TypeExpr::Primitive(PrimitiveType::Json | PrimitiveType::Any) => out.push(Shape::Open),
            TypeExpr::Primitive(_) | TypeExpr::Semantic(_) | TypeExpr::Enum(_) => {}
        }
    }
}

/// The distinct shapes that a path segment leads to. Types that contain themselves, or
/// several members with a common target, reach the same shape in many ways.
#[derive(Default)]
struct NextShapes<'a> {
    shapes: Vec<Shape<'a>>,
    seen: HashSet<Option<*const IndexMap<String, Field>>>,
}

impl<'a> NextShapes<'a> {
    fn push(&mut self, shape: Shape<'a>) {
        let key = match &shape {
            Shape::Fields(scope) => Some(std::ptr::from_ref(scope.fields)),
            Shape::Open => None,
        };
        if self.seen.insert(key) {
            self.shapes.push(shape);
        }
    }
}

fn take_steps(steps: &Cell<usize>, count: usize) -> Result<(), String> {
    steps.set(steps.get() + count);
    if steps.get() > MAX_PATH_STEPS {
        return Err("the fields and rules of the schema lead to too many types to check".into());
    }
    Ok(())
}

fn polymorphic_lookup(ref_field: &str, take_field: &str) -> String {
    format!(
        "@lookup: {ref_field} is a polymorphic reference (use @derived({ref_field}.{take_field}))"
    )
}

fn check_calls(expr: &Expression) -> Result<(), String> {
    if let Some(date) = find_bare_date(expr) {
        return Err(format!(
            "{date} is a subtraction without quotes; write \"{date}\""
        ));
    }
    for (name, count) in collect_calls(expr) {
        let Some((_, min, max)) = FUNCTIONS.iter().find(|(known, _, _)| *known == name) else {
            return Err(format!("unknown function {name}()"));
        };
        if count < *min || count > *max {
            let expected = match (*min, *max) {
                (min, usize::MAX) => format!("at least {min}"),
                (min, max) if min == max => min.to_string(),
                (min, max) => format!("{min} to {max}"),
            };
            return Err(format!(
                "{name}() takes {expected} argument(s), got {count}"
            ));
        }
    }
    Ok(())
}

/// Checks the rules of a document.
struct Rules<'a> {
    doc: &'a DdlDocument,
    scope: RuleScope<'a>,
    enums: EnumSets<'a>,
    steps: &'a Cell<usize>,
}

impl<'a> Rules<'a> {
    fn check(&self, rule: &Rule) -> Result<(), String> {
        match &rule.expression {
            RuleExpression::CrossRow {
                entity,
                group_by,
                check,
                on_violation,
                ..
            } => {
                let scope = self.entity(entity)?;
                if let Some(name) = group_by.as_deref().filter(|name| !scope.has_column(name)) {
                    return Err(format!("group_by: unknown field {name} of {entity}"));
                }
                scope.check_expression(check)?;
                for (target, value) in on_violation.iter().flat_map(|v| &v.set_fields) {
                    let [owner, field] = target.segments.as_slice() else {
                        return Err(format!(
                            "on_violation.set: {} must be Entity.field",
                            target.to_dotted()
                        ));
                    };
                    let owner = self.entity(owner)?;
                    owner.sibling("on_violation.set", field)?;
                    if let Some(column) = owner.fields.get(field) {
                        check_set_value(&self.enums, column, value)
                            .map_err(|e| format!("on_violation.set: {e}"))?;
                    }
                    owner.check_expression(value)?;
                }
                Ok(())
            }
            RuleExpression::UniqueComposite(paths) => {
                let owners: Vec<&str> = paths
                    .iter()
                    .filter(|path| path.segments.len() == 2)
                    .map(|path| path.segments[0].as_str())
                    .collect();
                let Some(owner) = owners.first() else {
                    return Err("unique(...) needs Entity.field arguments".into());
                };
                if owners.len() < paths.len() || owners.iter().any(|o| o != owner) {
                    return Err("unique(...) needs Entity.field arguments of one entity".into());
                }
                let scope = self.entity(owner)?;
                paths.iter().try_for_each(|path| scope.path(path))
            }
            RuleExpression::Comparison { .. } | RuleExpression::Expr(_) => {
                let condition = match rule.condition() {
                    Some(Ok(condition)) => condition,
                    Some(Err(e)) => return Err(e.to_string()),
                    None => return Ok(()),
                };
                check_calls(&condition)?;
                self.check_paths(&condition)
            }
        }
    }

    fn check_paths(&self, condition: &Expression) -> Result<(), String> {
        let paths = collect_field_paths(condition);
        if paths.is_empty() {
            return Err("references no field, so it applies to no entity".into());
        }
        let targets = self.scope.targets(condition);
        if targets.is_empty() {
            let names: IndexSet<&str> = paths.iter().map(|p| p.segments[0].as_str()).collect();
            let names: Vec<&str> = names.into_iter().collect();
            return Err(match names.as_slice() {
                [name] => format!("unknown entity or field {name}"),
                names => format!("no entity has all the fields {}", join_some(names)),
            });
        }
        take_steps(self.steps, targets.len())?;
        // Entities are targeted for having the bare columns.
        if paths.iter().all(|path| path.segments.len() == 1) {
            return Ok(());
        }
        for target in &targets {
            let scope = self.entity(target)?;
            paths.iter().try_for_each(|path| scope.path(path))?;
        }
        Ok(())
    }

    fn entity(&self, name: &str) -> Result<Scope<'a>, String> {
        self.doc
            .entities
            .get_key_value(name)
            .map(|(name, entity)| Scope::entity(self.doc, name, entity, self.steps))
            .ok_or_else(|| format!("unknown entity {name}"))
    }
}

/// Whether `name` has the form of a locale: a language, then parts such as a country.
fn is_locale_tag(name: &str) -> bool {
    let mut parts = name.split(['-', '_']);
    let language = parts.next().unwrap_or_default();
    (2..=3).contains(&language.len())
        && language.bytes().all(|b| b.is_ascii_alphabetic())
        && parts.all(|p| (1..=8).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Places where the value of an enum field is compared with text that the enum does not
/// have, as `(problem, place)`.
pub(crate) fn enum_mismatches(doc: &DdlDocument) -> Vec<(String, String)> {
    let (steps, enums) = (Cell::new(0), EnumSets::new(doc));
    comparison_problems(doc, &steps, true, |scopes, path, text| {
        enum_mismatch(&enums, scopes, path, text)
    })
}

/// Fail if a date is compared with text that is no date: no value would ever match it.
pub(crate) fn check_compared_dates(doc: &DdlDocument) -> Result<(), DatjitError> {
    match comparison_problems(doc, &Cell::new(0), false, date_mismatch).first() {
        Some((problem, place)) => Err(DatjitError::validation(format!("{place}: {problem}"))),
        None => Ok(()),
    }
}

/// What `judge` finds wrong with each comparison of a field with text, and with the keys of
/// each `@map` if `with_maps`, as `(problem, place)`.
fn comparison_problems<'a>(
    doc: &'a DdlDocument,
    steps: &'a Cell<usize>,
    with_maps: bool,
    judge: impl Fn(&[Scope<'a>], &FieldPath, &str) -> Option<String>,
) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let entities = doc
        .entities
        .iter()
        .map(|(name, entity)| Scope::entity(doc, name, entity, steps));
    let types = doc.types.iter().map(|(name, typedef)| Scope {
        doc,
        name,
        fields: &typedef.fields,
        entity: None,
        steps,
    });
    for scope in entities.chain(types) {
        for (fname, field) in scope.fields {
            let mut report = |path: &FieldPath, text: &str| {
                if let Some(problem) = judge(&[scope], path, text) {
                    found.push((problem, format!("{}.{fname}", scope.name)));
                }
            };
            for decorator in &field.decorators {
                for expr in decorator_expressions(decorator) {
                    visit_comparisons(expr, &mut report);
                }
                let map = with_maps.then_some(decorator);
                if let Some(Decorator::Map {
                    source_field,
                    entries,
                    ..
                }) = map
                {
                    let source = FieldPath::new(vec![source_field.clone()]);
                    entries.keys().for_each(|key| report(&source, key));
                }
            }
        }
    }
    let rule_scope = RuleScope::new(doc);
    for (i, rule) in doc.rules.iter().enumerate() {
        let scope_of = |name: &str| {
            let (name, entity) = doc.entities.get_key_value(name)?;
            Some(Scope::entity(doc, name, entity, steps))
        };
        let condition = match &rule.expression {
            RuleExpression::CrossRow { check, .. } => check.clone(),
            _ => match rule.condition() {
                Some(Ok(condition)) => condition,
                _ => continue,
            },
        };
        let mut comparisons = Vec::new();
        visit_comparisons(&condition, &mut |path, text| {
            comparisons.push((path.clone(), text.to_string()));
        });
        if comparisons.is_empty() {
            continue;
        }
        let scopes: Vec<Scope> = match &rule.expression {
            RuleExpression::CrossRow { entity, .. } => scope_of(entity).into_iter().collect(),
            _ => {
                let targets = rule_scope.targets(&condition);
                if take_steps(steps, targets.len()).is_err() {
                    break;
                }
                targets.iter().filter_map(|t| scope_of(t)).collect()
            }
        };
        for (path, text) in comparisons {
            if let Some(problem) = judge(&scopes, &path, &text) {
                found.push((problem, format!("rule #{}", i + 1)));
            }
        }
    }
    found
}

/// Call `report` for every comparison of a field with text.
fn visit_comparisons(expr: &Expression, report: &mut dyn FnMut(&FieldPath, &str)) {
    visit_expressions(expr, &mut |expr| match expr {
        Expression::BinaryOp { left, op, right } if op.is_comparison() => {
            match (&**left, &**right) {
                (Expression::FieldRef(path), Expression::Literal(LiteralValue::String(text)))
                | (Expression::Literal(LiteralValue::String(text)), Expression::FieldRef(path)) => {
                    report(path, text)
                }
                _ => {}
            }
        }
        Expression::InList { value, list } => {
            if let Expression::FieldRef(path) = &**value {
                for item in list {
                    if let Expression::Literal(LiteralValue::String(text)) = item {
                        report(path, text);
                    }
                }
            }
        }
        _ => {}
    });
}

fn enum_mismatch<'a>(
    enums: &EnumSets<'a>,
    scopes: &[Scope<'a>],
    path: &FieldPath,
    text: &str,
) -> Option<String> {
    let mut names: Option<Rc<EnumSet>> = None;
    for scope in scopes {
        for ty in scope.resolve(path).ok()? {
            let values = enums.get(ty.unwrap_nullable())?;
            if values.values.contains(text) {
                return None;
            }
            names.get_or_insert(values);
        }
    }
    Some(format!(
        "{} is compared with \"{text}\", which is not one of its values {}",
        path.to_dotted(),
        join_some(&names?.values)
    ))
}

fn date_mismatch(scopes: &[Scope<'_>], path: &FieldPath, text: &str) -> Option<String> {
    if scopes.is_empty() || parse_temporal_utc(text).is_some() {
        return None;
    }
    for scope in scopes {
        let types = scope.resolve(path).ok()?;
        if types.is_empty() || !types.iter().all(|ty| kinds(ty)[..] == [Kind::Date]) {
            return None;
        }
    }
    Some(format!(
        "{} is compared with \"{text}\", which is not a date (YYYY-MM-DD or an ISO 8601 date-time)",
        path.to_dotted()
    ))
}

fn check_tools(doc: &DdlDocument) -> Result<(), DatjitError> {
    for (name, tools) in &doc.tools {
        let Some(entity) = doc.entities.get(name) else {
            return Err(DatjitError::validation(format!(
                "tools: unknown entity {name}"
            )));
        };
        let is_range_filter = |filter: &str| {
            filter
                .strip_suffix("_after")
                .or_else(|| filter.strip_suffix("_before"))
                .is_some_and(|column| entity.has_column(column))
        };
        let list = tools.list.iter();
        let mutations = || tools.create.iter().chain(&tools.update);
        let filters = list.clone().flat_map(|l| &l.filters).flatten();
        let columns = list
            .flat_map(|l| &l.sorts)
            .chain(mutations().flat_map(|m| &m.required))
            .chain(mutations().flat_map(|m| &m.optional))
            .chain(mutations().flat_map(|m| &m.mutable))
            .chain(mutations().flat_map(|m| &m.immutable))
            .flatten()
            .chain(
                mutations()
                    .flat_map(|m| &m.defaults)
                    .flat_map(IndexMap::keys),
            )
            .chain(filters.filter(|f| !is_range_filter(f)));
        for column in columns {
            if !entity.has_column(column) {
                return Err(DatjitError::validation(format!(
                    "tools.{name}: unknown field {column}"
                )));
            }
        }
    }
    Ok(())
}
