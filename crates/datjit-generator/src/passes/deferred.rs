//! Reverse has-many fields (`User.posts: [Post]`) and everything that reads them.
//!
//! A reverse collection holds the rows that refer back to its owner, so it is filled once every
//! entity has its rows. Fields that read one, directly or through another such field
//! (`total: decimal @derived(sum(items.price))`, `spent: decimal @derived(sum(orders.total))`),
//! and the rules that do, are resolved after that, in dependency order across entities.
//! Schemas without reverse has-many fields defer nothing and draw nothing here.
//!
//! `@count(lo..hi)` on the collection steers how many rows refer to each owner while the
//! referring entity is generated (see [`Coverage`](crate::passes::coverage::Coverage)).

use std::collections::HashSet;

use indexmap::{IndexMap, IndexSet};

use datjit_core::error::DatjitError;
use datjit_core::expr::collect_field_paths;
use datjit_core::model::decorator::{BoundTarget, CountSpec, Decorator, FieldPath};
use datjit_core::model::entity::{Entity, Field};
use datjit_core::model::rule::RuleExpression;
use datjit_core::model::DdlDocument;
use datjit_core::types::{CompoundType, ReferenceType, TypeExpr};
use datjit_core::value::Value;

use crate::constraint::CompiledRule;
use crate::context::GenerationContext;
use crate::expr_eval::ROW_NUMBER;
use crate::passes::evaluate::resolve_field;
use crate::passes::lookup::{lookup_key, ref_target};
use crate::rng::SeededRng;

/// A field of an entity, by name.
pub type Column<'d> = (&'d str, &'d str);

/// One reverse has-many field.
#[derive(Clone, Copy)]
pub struct Collection<'d> {
    pub owner: &'d Entity,
    pub field: &'d Field,
    /// The entity whose rows are collected.
    pub child: &'d Entity,
    /// The reference on `child` that points back to `owner`.
    pub inverse: &'d str,
}

impl Collection<'_> {
    /// How many rows may refer to one owner, when `@count` or `@not_empty` says so.
    pub fn count(&self) -> Option<(usize, usize)> {
        let declared = self.field.decorators.iter().find_map(|d| match d {
            Decorator::Count(CountSpec::Exact(n)) => Some((*n, *n)),
            Decorator::Count(CountSpec::Range(lo, hi)) => Some((*lo, *hi)),
            _ => None,
        });
        if self.field.decorators.contains(&Decorator::NotEmpty) {
            let (lo, hi) = declared.unwrap_or((1, usize::MAX));
            return Some((lo.max(1), hi.max(1)));
        }
        declared
    }
}

/// Every reverse has-many field of `doc`, in declaration order.
pub fn collections(doc: &DdlDocument) -> impl Iterator<Item = Collection<'_>> {
    doc.entities.values().flat_map(move |owner| {
        owner.fields.values().filter_map(move |field| {
            let inverse = field.inverse_field.as_deref()?;
            let (child, _) = ref_target(owner, &field.name)?;
            Some(Collection {
                owner,
                field,
                child: doc.entities.get(&child)?,
                inverse,
            })
        })
    })
}

/// The fields of a document that only have a value once all entities are generated.
#[derive(Default)]
pub struct Deferred<'d> {
    collections: Vec<Collection<'d>>,
    /// Fields that read a collection, directly or not, each after the ones it reads.
    steps: Vec<(&'d Entity, &'d Field)>,
    /// All of the above.
    columns: HashSet<Column<'d>>,
}

impl<'d> Deferred<'d> {
    /// Collect the deferred fields of `doc`.
    ///
    /// Fails when they read each other in a circle, or when a decorator needs their value while
    /// rows are still being generated.
    pub fn new(doc: &'d DdlDocument) -> Result<Self, DatjitError> {
        let collections: Vec<_> = collections(doc).collect();
        if collections.is_empty() {
            return Ok(Self::default());
        }

        let mut reads: IndexMap<Column<'d>, Vec<Column<'d>>> = IndexMap::new();
        for entity in doc.entities.values() {
            for field in entity.fields.values() {
                let column = (entity.name.as_str(), field.name.as_str());
                reads.insert(column, field_reads(doc, entity, field));
            }
        }
        let mut columns: HashSet<Column<'d>> = collections
            .iter()
            .map(|c| (c.owner.name.as_str(), c.field.name.as_str()))
            .collect();
        loop {
            let known = columns.len();
            for (column, sources) in &reads {
                if sources.iter().any(|s| columns.contains(s)) {
                    columns.insert(*column);
                }
            }
            if columns.len() == known {
                break;
            }
        }

        let mut deferred = Self {
            collections,
            columns,
            ..Self::default()
        };
        deferred.check_supported(doc)?;

        let mut pending: IndexMap<Column<'d>, Vec<Column<'d>>> = reads
            .into_iter()
            .filter(|(column, _)| deferred.columns.contains(column))
            .collect();
        for sources in pending.values_mut() {
            sources.retain(|s| deferred.columns.contains(s));
        }
        while !pending.is_empty() {
            let ready = pending
                .iter()
                .find(|(_, sources)| !sources.iter().any(|s| pending.contains_key(s)))
                .map(|(column, _)| *column);
            let Some((owner, name)) = ready else {
                return Err(DatjitError::CircularDependency(describe_cycle(&pending)));
            };
            pending.shift_remove(&(owner, name));
            if let Some(entity) = doc.entities.get(owner) {
                let field = entity.fields.get(name);
                let step = field.filter(|f| f.inverse_field.is_none());
                deferred.steps.extend(step.map(|f| (entity, f)));
            }
        }
        Ok(deferred)
    }

    fn check_supported(&self, doc: &DdlDocument) -> Result<(), DatjitError> {
        for typedef in doc.types.values() {
            let mut shell = Entity::new(&typedef.name);
            shell.fields = typedef.fields.clone();
            for field in shell.fields.values() {
                let source = field_reads(doc, &shell, field)
                    .into_iter()
                    .find(|(entity, name)| self.contains(entity, name));
                if let Some((entity, name)) = source {
                    return Err(DatjitError::validation_field(
                        &typedef.name,
                        &field.name,
                        format!(
                            "reads {entity}.{name}, which has no value until all rows are \
                             generated; only entity fields can read it"
                        ),
                    ));
                }
            }
        }
        for entity in doc.entities.values() {
            for field in entity.fields.values() {
                let fail = |reason: String| {
                    Err(DatjitError::validation_field(
                        &entity.name,
                        &field.name,
                        reason,
                    ))
                };
                let key = ref_target(entity, &field.name).and_then(|(target, column)| {
                    let key = || Some(doc.entities.get(&target)?.key_field()?.name.clone());
                    let column = column.or_else(key)?;
                    Some((target, column))
                });
                if let Some((target, key)) = key {
                    if self.contains(&target, &key) {
                        return fail(format!(
                            "refers to {target}.{key}, which reads a reverse collection and has \
                             no value until all rows are generated"
                        ));
                    }
                }
                if !self.contains(&entity.name, &field.name) {
                    continue;
                }
                let blocking = field.decorators.iter().find_map(|d| match d {
                    Decorator::Unique => Some("@unique"),
                    Decorator::Primary | Decorator::Id => Some("a primary key"),
                    Decorator::From(_) => Some("@from"),
                    Decorator::Correlated(..) => Some("@correlated"),
                    Decorator::DependentRequired(_) => Some("@dependent_required"),
                    _ => None,
                });
                if let Some(what) = blocking {
                    return fail(format!(
                        "{what} is not supported on a field that reads a reverse collection, \
                         because it has no value until all rows are generated"
                    ));
                }
                let to_many = field.inverse_field.is_some();
                let ignored = |d: &&Decorator| {
                    matches!(
                        d,
                        Decorator::NullRate(_)
                            | Decorator::Optional
                            | Decorator::Default(_)
                            | Decorator::Values(_)
                            | Decorator::Len(..)
                            | Decorator::Coverage { .. }
                            | Decorator::Derived(_)
                            | Decorator::DefaultChain { .. }
                            | Decorator::Compute(_)
                            | Decorator::Lookup { .. }
                            | Decorator::Map { .. }
                    )
                };
                if to_many && field.decorators.iter().any(|d| ignored(&d)) {
                    return fail(
                        "a reverse collection holds the rows that refer back to this one; only \
                         @count and @not_empty can shape it"
                            .into(),
                    );
                }
            }
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.collections.is_empty()
    }

    /// Whether `entity.field` gets its final value only from [`resolve`](Self::resolve).
    pub fn contains(&self, entity: &str, field: &str) -> bool {
        !self.is_empty() && self.columns.contains(&(entity, field))
    }

    /// Whether `rule` reads or sets a deferred field, so that it can only be evaluated after
    /// [`resolve`](Self::resolve).
    pub fn defers_rule(&self, doc: &'d DdlDocument, rule: &CompiledRule<'d>) -> bool {
        if self.is_empty() {
            return false;
        }
        let mut read = Vec::new();
        match &rule.rule.expression {
            RuleExpression::UniqueComposite(paths) => {
                for path in paths {
                    path_reads(doc, None, path, &mut read);
                }
            }
            RuleExpression::CrossRow {
                entity,
                group_by,
                check,
                on_violation,
                ..
            } => {
                let owner = doc.entities.get(entity);
                let set = on_violation.iter().flat_map(|v| &v.set_fields);
                for path in collect_field_paths(check)
                    .iter()
                    .chain(set.clone().map(|(path, _)| path))
                {
                    path_reads(doc, owner, path, &mut read);
                }
                for path in set.flat_map(|(_, expr)| collect_field_paths(expr)) {
                    path_reads(doc, owner, &path, &mut read);
                }
                if let Some((name, field)) =
                    owner.and_then(|o| Some((o, o.fields.get(group_by.as_ref()?)?)))
                {
                    read.push((name.name.as_str(), field.name.as_str()));
                }
            }
            _ => {
                let Some(Ok(condition)) = &rule.parsed else {
                    return false;
                };
                for path in collect_field_paths(condition) {
                    path_reads(doc, None, &path, &mut read);
                    for target in &rule.target_entities {
                        path_reads(doc, doc.entities.get(target), &path, &mut read);
                    }
                }
            }
        }
        read.iter().any(|column| self.columns.contains(column))
    }

    /// Fill the reverse collections from the generated rows, then resolve the fields that read
    /// them. Warns about owners whose collection is outside its `@count`.
    pub fn resolve(
        &self,
        ctx: &mut GenerationContext<'_>,
        root_rng: &SeededRng,
    ) -> Result<(), DatjitError> {
        for collection in &self.collections {
            fill_collection(collection, ctx)?;
        }
        for (entity, field) in &self.steps {
            ctx.work.start(&entity.name);
            let ent_rng = root_rng.substream(&format!("entity:{}", entity.name));
            for idx in 0..ctx.entity_rows(&entity.name).len() {
                // Other rows may read this one through a reference, so it stays in place.
                let row = &ctx.entity_rows(&entity.name)[idx];
                row.values().all(|value| ctx.work.add_copy(value));
                ctx.work.check()?;
                let mut row = row.clone();
                let numbered = ctx.number_row(&entity.name, idx, &mut row);
                let row_rng = ent_rng.substream(&format!("row:{idx}"));
                ctx.begin_attempt();
                resolve_field(entity, field, &mut row, ctx, &row_rng, true)?;
                ctx.commit_notices();
                if numbered {
                    row.shift_remove(ROW_NUMBER);
                }
                if let Some(rows) = ctx.generated.get_mut(&entity.name) {
                    rows[idx] = row;
                }
            }
            ctx.aggregates.forget(&field.name);
            ctx.flush_notices();
        }
        Ok(())
    }
}

/// Collect into every owner row the rows of the child entity that refer to it.
fn fill_collection(
    collection: &Collection<'_>,
    ctx: &mut GenerationContext<'_>,
) -> Result<(), DatjitError> {
    let owner = collection.owner.name.as_str();
    let child = collection.child.name.as_str();
    let join_col = ref_target(collection.child, collection.inverse).and_then(|(_, col)| col);

    ctx.work.start(owner);
    ctx.work
        .spend(ctx.entity_rows(owner).len() + ctx.entity_rows(child).len())?;
    let owner_rows = ctx.entity_rows(owner);
    let mut members: Vec<Vec<Value>> = vec![Vec::new(); owner_rows.len()];
    let mut index: IndexMap<String, usize> = IndexMap::with_capacity(owner_rows.len());
    for (idx, row) in owner_rows.iter().enumerate() {
        let key = ctx.resolve_ref_cell(owner, row, join_col.as_deref());
        index.entry(lookup_key(&key)).or_insert(idx);
    }
    for row in ctx.entity_rows(child) {
        let Some(key) = row
            .get(collection.inverse)
            .filter(|v| !v.unwrap_ref().is_null())
        else {
            continue;
        };
        if let Some(&idx) = index.get(&lookup_key(key)) {
            let cell = ctx.resolve_ref_cell(child, row, None);
            members[idx].push(Value::Ref(child.to_string(), Box::new(cell)));
        }
    }

    if let Some((lo, hi)) = collection.count() {
        let outside = members
            .iter()
            .filter(|m| !(lo..=hi).contains(&m.len()))
            .count();
        if outside > 0 {
            ctx.warnings.warn(&format!(
                "{owner}.{}: {outside} of {} {owner} row(s) have a number of {child} rows \
                 outside its @count",
                collection.field.name,
                members.len()
            ));
        }
    }
    for (row, refs) in ctx
        .generated
        .get_mut(owner)
        .into_iter()
        .flatten()
        .zip(members)
    {
        row.insert(collection.field.name.clone(), Value::List(refs));
    }
    ctx.aggregates.forget(&collection.field.name);
    Ok(())
}

/// Name the columns of one cycle among `pending`, each of which reads another one in it.
fn describe_cycle(pending: &IndexMap<Column<'_>, Vec<Column<'_>>>) -> String {
    let mut walk: IndexSet<Column<'_>> = IndexSet::new();
    let mut at = pending.keys().next().copied();
    while let Some(column) = at {
        let (start, is_new) = walk.insert_full(column);
        if !is_new {
            return walk
                .iter()
                .skip(start)
                .chain([&column])
                .map(|(entity, field)| format!("{entity}.{field}"))
                .collect::<Vec<_>>()
                .join(" -> ");
        }
        at = pending[&column]
            .iter()
            .find(|s| pending.contains_key(*s))
            .copied();
    }
    "fields that read a reverse collection".into()
}

/// Columns, of any entity, that the value of `field` is computed from.
pub fn field_reads<'d>(doc: &'d DdlDocument, entity: &'d Entity, field: &Field) -> Vec<Column<'d>> {
    let mut out = Vec::new();
    if let (Some(inverse), Some((child, _))) =
        (&field.inverse_field, ref_target(entity, &field.name))
    {
        let child = doc.entities.get(&child);
        if let Some((child, inverse)) = child.and_then(|c| Some((c, c.fields.get(inverse)?))) {
            out.push((child.name.as_str(), inverse.name.as_str()));
        }
    }
    for path in field_paths(field) {
        path_reads(doc, Some(entity), &path, &mut out);
    }
    out
}

/// The paths, starting at its own row, that the value of `field` is computed from.
pub fn field_paths(field: &Field) -> Vec<FieldPath> {
    let mut out = Vec::new();
    let path = |segments: &[&String]| FieldPath {
        segments: segments.iter().map(|s| s.to_string()).collect(),
    };
    for decorator in &field.decorators {
        match decorator {
            Decorator::Derived(expr) => out.extend(collect_field_paths(expr)),
            Decorator::Compute(branches) => {
                for branch in branches {
                    for expr in branch.when.iter().chain([&branch.value]) {
                        out.extend(collect_field_paths(expr));
                    }
                }
            }
            Decorator::DefaultChain {
                sources,
                when,
                fallback,
            } => {
                out.extend(sources.iter().cloned());
                for expr in when.iter().chain(fallback) {
                    out.extend(collect_field_paths(expr));
                }
            }
            Decorator::After { target, .. }
            | Decorator::Before { target, .. }
            | Decorator::Within(_, target) => out.push(target.clone()),
            Decorator::Lookup {
                ref_field,
                take_field,
            } => out.push(path(&[ref_field, take_field])),
            // `@map` of the field itself translates the value drawn for it.
            Decorator::Map { source_field, .. } if source_field == &field.name => {}
            Decorator::Map { source_field, .. } => out.push(path(&[source_field])),
            Decorator::Correlated(source, _)
            | Decorator::Min {
                value: BoundTarget::Field(source),
                ..
            }
            | Decorator::Max {
                value: BoundTarget::Field(source),
                ..
            } => out.push(path(&[source])),
            Decorator::From(sources) => out.extend(sources.iter().map(|s| path(&[s]))),
            _ => {}
        }
    }
    out.extend(field.discriminator_for.iter().map(|source| path(&[source])));
    out
}

/// Add the columns that `path` passes through when read from a row of `entity`.
pub fn path_reads<'d>(
    doc: &'d DdlDocument,
    entity: Option<&'d Entity>,
    path: &FieldPath,
    out: &mut Vec<Column<'d>>,
) {
    let [first, rest @ ..] = path.segments.as_slice() else {
        return;
    };
    match entity {
        Some(entity) if first == &entity.name && !rest.is_empty() => {
            column_reads(doc, entity, rest, out);
        }
        Some(entity) if entity.fields.contains_key(first) => {
            column_reads(doc, entity, &path.segments, out);
        }
        _ => {
            if let Some(other) = doc.entities.get(first) {
                column_reads(doc, other, rest, out);
            }
        }
    }
}

fn column_reads<'d>(
    doc: &'d DdlDocument,
    entity: &'d Entity,
    segments: &[String],
    out: &mut Vec<Column<'d>>,
) {
    let Some((name, rest)) = segments.split_first() else {
        return;
    };
    if let Some(field) = entity.fields.get(name) {
        out.push((entity.name.as_str(), field.name.as_str()));
        value_reads(doc, entity, &field.type_expr, rest, out);
    }
}

/// Follow `segments` into a value of type `ty` held by a row of `entity`.
fn value_reads<'d>(
    doc: &'d DdlDocument,
    entity: &'d Entity,
    ty: &'d TypeExpr,
    segments: &[String],
    out: &mut Vec<Column<'d>>,
) {
    let Some((name, rest)) = segments.split_first() else {
        return;
    };
    match ty {
        TypeExpr::Compound(CompoundType::Nullable(inner) | CompoundType::List(inner)) => {
            value_reads(doc, entity, inner, segments, out);
        }
        TypeExpr::Named(typedef) => {
            if let Some(field) = doc.types.get(typedef).and_then(|t| t.fields.get(name)) {
                value_reads(doc, entity, &field.type_expr, rest, out);
            }
        }
        TypeExpr::Compound(CompoundType::Union(variants)) => {
            for variant in variants {
                value_reads(doc, entity, variant, segments, out);
            }
        }
        TypeExpr::Reference(ReferenceType::SelfRef { .. }) => {
            column_reads(doc, entity, segments, out);
        }
        TypeExpr::Reference(reference) => {
            for target in reference.targets() {
                let target = if target == "self" {
                    Some(entity)
                } else {
                    doc.entities.get(target)
                };
                if let Some(target) = target {
                    column_reads(doc, target, segments, out);
                }
            }
        }
        _ => {}
    }
}
