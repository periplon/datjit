//! Pure domain entity dependency planning: Kahn's topological sort and
//! deterministic 3-color DFS cycle path extraction.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use indexmap::{IndexMap, IndexSet};

use crate::error::DatjitError;
use crate::expr::{collect_field_paths, decorator_expressions};
use crate::model::{
    BoundTarget, CountSpec, DdlDocument, Decorator, Entity, Field, FieldPath, VolumeSpec,
};
use crate::types::{CompoundType, ReferenceType, TypeExpr};

/// Canonical default per-entity row count when neither runtime overrides nor
/// the DDL document specify a volume for an entity.
pub const DEFAULT_ENTITY_VOLUME: usize = 100;

/// Resolve the effective row count for a single entity. See [`resolve_volumes`], which is
/// cheaper for several entities.
pub fn resolve_entity_volume(
    doc: &DdlDocument,
    entity_name: &str,
    overrides: &IndexMap<String, usize>,
) -> usize {
    declared_volume(doc, entity_name, overrides).unwrap_or_else(|| {
        resolve_volumes(doc, overrides)
            .get(entity_name)
            .copied()
            .unwrap_or(DEFAULT_ENTITY_VOLUME)
    })
}

/// Resolve the effective row count of every entity, in document order, with the precedence
/// `overrides > doc.volume > DEFAULT_ENTITY_VOLUME`.
///
/// A [`VolumeSpec::Range`] stands for its midpoint. For [`VolumeSpec::Inferred`] (`Item: ~`),
/// the `@count` of the entity that owns it decides: the rows of the owner times the middle
/// of the count, rounded down after multiplying and saturating at `usize::MAX`. The owner is the first entity with a counted
/// reverse has-many (`items: [Item] @count(1..5)`), or else with another counted to-many
/// reference. Its own volume may be inferred in turn. Without an owner, and for entities
/// that own each other in a circle, the default applies.
pub fn resolve_volumes(
    doc: &DdlDocument,
    overrides: &IndexMap<String, usize>,
) -> IndexMap<String, usize> {
    let mut known: IndexMap<&str, Option<usize>> = doc
        .entities
        .keys()
        .map(|name| (name.as_str(), declared_volume(doc, name, overrides)))
        .collect();

    if known.values().any(Option::is_none) {
        let owners = counted_owners(doc);
        let names: Vec<&str> = known.keys().copied().collect();
        for name in names {
            // Walk up to an entity with a known volume, then fill in the way back.
            let mut chain: IndexSet<&str> = IndexSet::new();
            let mut at = name;
            let mut volume = loop {
                if let Some(Some(volume)) = known.get(at) {
                    break *volume;
                }
                let (position, is_new) = chain.insert_full(at);
                if !is_new {
                    for on_cycle in chain.split_off(position) {
                        known.insert(on_cycle, Some(DEFAULT_ENTITY_VOLUME));
                    }
                    break DEFAULT_ENTITY_VOLUME;
                }
                match owners.get(at) {
                    Some((owner, _)) => at = owner,
                    None => {
                        chain.pop();
                        known.insert(at, Some(DEFAULT_ENTITY_VOLUME));
                        break DEFAULT_ENTITY_VOLUME;
                    }
                }
            };
            while let Some(owned) = chain.pop() {
                let (lo, hi) = owners.get(owned).map_or((1, 1), |(_, count)| *count);
                let doubled = (lo as u128 + hi as u128).saturating_mul(volume as u128);
                volume = usize::try_from(doubled / 2).unwrap_or(usize::MAX);
                known.insert(owned, Some(volume));
            }
        }
    }

    known
        .into_iter()
        .map(|(name, volume)| (name.to_string(), volume.unwrap_or(DEFAULT_ENTITY_VOLUME)))
        .collect()
}

/// The volume that the overrides or the document state, or `None` if it is to be inferred.
fn declared_volume(
    doc: &DdlDocument,
    entity_name: &str,
    overrides: &IndexMap<String, usize>,
) -> Option<usize> {
    if let Some(&n) = overrides.get(entity_name) {
        return Some(n);
    }
    match doc.volume.get(entity_name) {
        Some(VolumeSpec::Exact(n)) => Some(*n),
        Some(VolumeSpec::Range(lo, hi)) => Some(lo.midpoint(*hi)),
        Some(VolumeSpec::Inferred) => None,
        None => Some(DEFAULT_ENTITY_VOLUME),
    }
}

/// For every entity that a counted to-many field refers to: its owner and the least and most
/// rows per owner.
fn counted_owners(doc: &DdlDocument) -> HashMap<&str, (&str, (usize, usize))> {
    let mut owners = HashMap::new();
    for reverse in [true, false] {
        for (owner, entity) in &doc.entities {
            for field in entity.fields.values() {
                let TypeExpr::Reference(
                    ReferenceType::HasMany { target, .. }
                    | ReferenceType::ManyToMany { target, .. },
                ) = field.type_expr.unwrap_nullable()
                else {
                    continue;
                };
                let count = field.decorators.iter().find_map(|d| match d {
                    Decorator::Count(CountSpec::Exact(n)) => Some((*n, *n)),
                    Decorator::Count(CountSpec::Range(lo, hi)) => Some((*lo, *hi)),
                    _ => None,
                });
                if let Some(count) = count {
                    if field.inverse_field.is_some() == reverse
                        && target != "self"
                        && target != owner
                    {
                        owners
                            .entry(target.as_str())
                            .or_insert((owner.as_str(), count));
                    }
                }
            }
        }
    }
    owners
}

/// One entity reference found inside a type expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntityRef<'a> {
    /// Target entity name, or `"self"`.
    pub target: &'a str,
    pub many_to_many: bool,
}

/// Collect every entity reference reachable from `ty` in source order, descending into
/// composite types and into the reusable `types:` of `doc` (each at most once).
pub fn type_refs<'a>(doc: &'a DdlDocument, ty: &'a TypeExpr) -> Vec<EntityRef<'a>> {
    collect_refs(doc, ty, &mut usize::MAX.clone()).unwrap_or_default()
}

/// Fail if the fields of all entities together reach too much through reusable `types:`.
/// Every field that uses a type stands for all the references in it, so a few thousand
/// fields and references would otherwise make a graph of many millions of edges.
pub fn check_type_use(doc: &DdlDocument) -> Result<(), DatjitError> {
    let mut steps = MAX_TYPE_STEPS;
    for (name, entity) in &doc.entities {
        for field in entity.fields.values() {
            if collect_refs(doc, &field.type_expr, &mut steps).is_none() {
                return Err(DatjitError::validation(format!(
                    "{name}.{}: the fields up to here use too many nested types; \
                     use fewer fields with a large type",
                    field.name
                )));
            }
        }
    }
    Ok(())
}

/// Most type expressions that all fields together may reach through reusable types.
const MAX_TYPE_STEPS: usize = 2_000_000;

/// What a reference counts among them: it becomes an edge of the dependency graph.
const REFERENCE_STEPS: usize = 20;

/// The references of [`type_refs`], or `None` when `steps` run out. What `ty` spells out
/// itself is free, because the size of the schema limits it.
fn collect_refs<'a>(
    doc: &'a DdlDocument,
    ty: &'a TypeExpr,
    steps: &mut usize,
) -> Option<Vec<EntityRef<'a>>> {
    let mut refs = Vec::new();
    let mut entered: HashSet<&str> = HashSet::new();
    let mut pending = vec![ty];
    while let Some(ty) = pending.pop() {
        if !entered.is_empty() {
            let cost = match ty {
                TypeExpr::Reference(r) => REFERENCE_STEPS * r.targets().len(),
                _ => 1,
            };
            *steps = steps.checked_sub(cost)?;
        }
        match ty {
            TypeExpr::Reference(ref_type) => {
                let single = |target| EntityRef {
                    target,
                    many_to_many: false,
                };
                match ref_type {
                    ReferenceType::BelongsTo { target, .. }
                    | ReferenceType::HasMany { target, .. } => refs.push(single(target.as_str())),
                    ReferenceType::ManyToMany { target, .. } => refs.push(EntityRef {
                        target: target.as_str(),
                        many_to_many: true,
                    }),
                    ReferenceType::SelfRef { .. } => refs.push(single("self")),
                    ReferenceType::Polymorphic { targets } => {
                        refs.extend(targets.iter().map(|t| single(t.as_str())));
                    }
                }
            }
            TypeExpr::Compound(compound) => match compound {
                CompoundType::List(inner) | CompoundType::Nullable(inner) => pending.push(inner),
                CompoundType::Map(k, v) => pending.extend([v.as_ref(), k.as_ref()]),
                CompoundType::Tuple(elems) | CompoundType::Union(elems) => {
                    pending.extend(elems.iter().rev());
                }
            },
            TypeExpr::Named(name) => {
                if let Some(typedef) = doc.types.get(name) {
                    if entered.insert(name) {
                        pending.extend(typedef.fields.values().rev().map(|f| &f.type_expr));
                    }
                }
            }
            TypeExpr::Primitive(_) | TypeExpr::Semantic(_) | TypeExpr::Enum(_) => {}
        }
    }
    Some(refs)
}

/// Names of the other declared or undeclared entities that must be generated before
/// `entity`, in field order. Self-references and reverse has-many fields are excluded.
pub fn entity_dependencies<'a>(doc: &'a DdlDocument, entity: &'a Entity) -> IndexSet<&'a str> {
    entity
        .fields
        .values()
        .filter(|field| field.inverse_field.is_none())
        .flat_map(|field| type_refs(doc, &field.type_expr))
        .map(|r| r.target)
        .filter(|target| *target != "self" && *target != entity.name)
        .collect()
}

/// Return entity names in topological generation order (dependencies before
/// dependents) using Kahn's algorithm.
///
/// Self-references (`->self` or `->Entity` referencing itself) and undeclared
/// targets are ignored. Ties are broken deterministically by document order.
/// Returns `DatjitError::CircularDependency` with an exemplar cycle path when a
/// cycle exists.
///
/// # Example
///
/// ```
/// use datjit_core::model::{DdlDocument, Entity, Field};
/// use datjit_core::plan::topological_sort;
/// use datjit_core::types::{ReferenceType, TypeExpr};
///
/// let mut doc = DdlDocument::new("shop");
/// let mut order = Entity::new("Order");
/// order.fields.insert(
///     "user".into(),
///     Field::new(
///         "user",
///         TypeExpr::Reference(ReferenceType::BelongsTo {
///             target: "User".into(),
///             target_field: None,
///             optional: false,
///         }),
///     ),
/// );
/// doc.entities.insert("Order".into(), order);
/// doc.entities.insert("User".into(), Entity::new("User"));
///
/// let sorted = topological_sort(&doc).unwrap();
/// assert_eq!(sorted, vec!["User", "Order"]);
/// ```
pub fn topological_sort(doc: &DdlDocument) -> Result<Vec<String>, DatjitError> {
    let order: Vec<String> = doc.entities.keys().cloned().collect();
    let rank: HashMap<&str, usize> = order
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i))
        .collect();

    let mut indeg: HashMap<&str, usize> = order.iter().map(|n| (n.as_str(), 0)).collect();
    let mut out_edges: HashMap<&str, Vec<&str>> =
        order.iter().map(|n| (n.as_str(), Vec::new())).collect();

    for name in &order {
        if let Some(entity) = doc.entities.get(name) {
            for target in entity_dependencies(doc, entity) {
                if let Some((target_key, _)) = doc.entities.get_key_value(target) {
                    if let Some(deps) = out_edges.get_mut(target_key.as_str()) {
                        deps.push(name.as_str());
                    }
                    if let Some(deg) = indeg.get_mut(name.as_str()) {
                        *deg += 1;
                    }
                }
            }
        }
    }

    let mut queue: VecDeque<&str> = VecDeque::with_capacity(order.len());
    for name in &order {
        if indeg.get(name.as_str()).copied().unwrap_or(0) == 0 {
            queue.push_back(name.as_str());
        }
    }

    let mut result = Vec::with_capacity(order.len());
    while let Some(node) = queue.pop_front() {
        result.push(node.to_string());
        let mut ready = Vec::new();
        if let Some(dependents) = out_edges.get(node) {
            for &dep in dependents {
                if let Some(deg) = indeg.get_mut(dep) {
                    *deg -= 1;
                    if *deg == 0 {
                        ready.push(dep);
                    }
                }
            }
        }
        ready.sort_by_key(|n| rank.get(n).copied().unwrap_or(usize::MAX));
        for dep in ready {
            queue.push_back(dep);
        }
    }

    if result.len() != order.len() {
        let cycles = find_cycles(doc);
        let msg = cycles
            .first()
            .map(|c| c.join(" -> "))
            .unwrap_or_else(|| "cycle detected in entity references".to_string());
        return Err(DatjitError::CircularDependency(msg));
    }

    Ok(result)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Color {
    White,
    Gray,
    Black,
}

/// Extract one deterministic exemplar cycle path per strongly-connected
/// component containing a cycle (e.g. `["A", "B", "A"]`).
///
/// Self-references and undeclared entity targets are ignored, matching
/// [`topological_sort`]. Entities and edges are visited in document order.
pub fn find_cycles(doc: &DdlDocument) -> Vec<Vec<String>> {
    let order: Vec<String> = doc.entities.keys().cloned().collect();
    let rank: HashMap<&str, usize> = order
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i))
        .collect();

    // Forward adjacency (from -> targets sorted by document rank)
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::with_capacity(order.len());
    for name in &order {
        let mut targets = Vec::new();
        if let Some(entity) = doc.entities.get(name) {
            for target in entity_dependencies(doc, entity) {
                if let Some((target_key, _)) = doc.entities.get_key_value(target) {
                    targets.push(target_key.as_str());
                }
            }
        }
        targets.sort_by_key(|t| rank.get(t).copied().unwrap_or(usize::MAX));
        adj.insert(name.as_str(), targets);
    }

    let mut color: HashMap<&str, Color> =
        order.iter().map(|n| (n.as_str(), Color::White)).collect();
    let mut cycles = Vec::new();
    let mut reported: HashSet<&str> = HashSet::new();

    for root in &order {
        if color.get(root.as_str()) != Some(&Color::White) {
            continue;
        }
        // Depth-first walk: each entry is a node on the current path and its next edge.
        let mut path: Vec<(&str, usize)> = vec![(root.as_str(), 0)];
        color.insert(root.as_str(), Color::Gray);
        while let Some((node, next)) = path.last_mut() {
            let Some(&target) = adj.get(node).and_then(|targets| targets.get(*next)) else {
                color.insert(node, Color::Black);
                path.pop();
                continue;
            };
            *next += 1;
            match color.get(target) {
                Some(Color::White) => {
                    color.insert(target, Color::Gray);
                    path.push((target, 0));
                }
                Some(Color::Gray) if reported.insert(target) => {
                    let start = path.iter().position(|&(n, _)| n == target).unwrap_or(0);
                    let mut cycle: Vec<String> = path[start..]
                        .iter()
                        .map(|(n, _)| (*n).to_string())
                        .collect();
                    cycle.push(target.to_string());
                    cycles.push(cycle);
                }
                _ => {}
            }
        }
    }

    cycles
}

/// Order in which the fields of one row can be computed: indices into `fields`, each after
/// the sibling fields it reads, otherwise in declaration order.
///
/// Expressions (`@derived`, `compute:`, `default_chain:`), `@from`, `@lookup`, `@map` and
/// synthetic discriminators need their sources first; a cycle among those is an error.
/// `@after`, `@before`, `@within`, `@correlated`, `@min`/`@max` siblings and
/// `@dependent_required` are preferences: `lo @max(hi)` next to `hi @min(lo)` is legal, so
/// they give way, earliest declared field first, when they contradict each other.
///
/// `owner` is the entity (or reusable type) name, used for qualified paths and errors.
pub fn field_order(
    owner: &str,
    fields: &IndexMap<String, Field>,
) -> Result<Vec<usize>, DatjitError> {
    let mut hard: Vec<IndexSet<usize>> = vec![IndexSet::new(); fields.len()];
    let mut soft: Vec<IndexSet<usize>> = vec![IndexSet::new(); fields.len()];
    let sibling = |path: &FieldPath| {
        let segments = match path.segments.as_slice() {
            [first, rest @ ..] if first == owner && !rest.is_empty() => rest,
            all => all,
        };
        segments.first().and_then(|name| fields.get_index_of(name))
    };

    for (i, field) in fields.values().enumerate() {
        if let Some(source) = &field.discriminator_for {
            hard[i].extend(fields.get_index_of(source));
        }
        for decorator in &field.decorators {
            match decorator {
                Decorator::Derived(_) | Decorator::Compute(_) | Decorator::DefaultChain { .. } => {
                    for source in decorator_expressions(decorator)
                        .into_iter()
                        .flat_map(collect_field_paths)
                    {
                        hard[i].extend(sibling(&source));
                    }
                    if let Decorator::DefaultChain { sources, .. } = decorator {
                        hard[i].extend(sources.iter().filter_map(sibling));
                    }
                }
                Decorator::From(sources) => {
                    hard[i].extend(sources.iter().filter_map(|s| fields.get_index_of(s)));
                }
                Decorator::Lookup { ref_field, .. } => {
                    hard[i].extend(fields.get_index_of(ref_field));
                }
                Decorator::Map { source_field, .. } => {
                    // `@map` may translate the field's own generated value.
                    hard[i].extend(fields.get_index_of(source_field).filter(|&s| s != i));
                }
                Decorator::After { target, .. }
                | Decorator::Before { target, .. }
                | Decorator::Within(_, target) => soft[i].extend(sibling(target)),
                Decorator::Correlated(source, _)
                | Decorator::Min {
                    value: BoundTarget::Field(source),
                    ..
                }
                | Decorator::Max {
                    value: BoundTarget::Field(source),
                    ..
                } => soft[i].extend(fields.get_index_of(source)),
                Decorator::DependentRequired(dependents) => {
                    for dependent in dependents.iter().filter_map(|d| fields.get_index_of(d)) {
                        soft[dependent].insert(i);
                    }
                }
                _ => {}
            }
        }
        soft[i].swap_remove(&i);
    }

    let mut readers: Vec<Vec<(usize, bool)>> = vec![Vec::new(); fields.len()];
    for i in 0..fields.len() {
        readers_of(&hard[i], i, true, &mut readers);
        readers_of(&soft[i], i, false, &mut readers);
    }
    let mut waiting_hard: Vec<usize> = hard.iter().map(IndexSet::len).collect();
    let mut waiting_soft: Vec<usize> = soft.iter().map(IndexSet::len).collect();
    let mut ready: BTreeSet<usize> = BTreeSet::new();
    let mut possible: BTreeSet<usize> = BTreeSet::new();
    for i in 0..fields.len() {
        if waiting_hard[i] == 0 {
            possible.insert(i);
            if waiting_soft[i] == 0 {
                ready.insert(i);
            }
        }
    }

    let mut order = Vec::with_capacity(fields.len());
    while let Some(&next) = ready.first().or_else(|| possible.first()) {
        ready.remove(&next);
        possible.remove(&next);
        order.push(next);
        for &(reader, is_hard) in &readers[next] {
            let waiting = if is_hard {
                &mut waiting_hard
            } else {
                &mut waiting_soft
            };
            waiting[reader] -= 1;
            if waiting_hard[reader] == 0 {
                if is_hard {
                    possible.insert(reader);
                }
                if waiting_soft[reader] == 0 && possible.contains(&reader) {
                    ready.insert(reader);
                }
            }
        }
    }

    if order.len() < fields.len() {
        let done: HashSet<usize> = order.into_iter().collect();
        return Err(DatjitError::CircularDependency(field_cycle(
            owner, fields, &hard, &done,
        )));
    }
    Ok(order)
}

fn readers_of(
    sources: &IndexSet<usize>,
    reader: usize,
    is_hard: bool,
    readers: &mut [Vec<(usize, bool)>],
) {
    for &source in sources {
        readers[source].push((reader, is_hard));
    }
}

/// Describe one cycle among the fields not in `done`, each of which has a source outside it.
fn field_cycle(
    owner: &str,
    fields: &IndexMap<String, Field>,
    hard: &[IndexSet<usize>],
    done: &HashSet<usize>,
) -> String {
    let mut walk: IndexSet<usize> = IndexSet::new();
    let mut at = (0..fields.len()).find(|i| !done.contains(i));
    while let Some(i) = at {
        let (position, is_new) = walk.insert_full(i);
        if !is_new {
            return walk
                .iter()
                .skip(position)
                .chain([&i])
                .filter_map(|&n| fields.get_index(n))
                .map(|(name, _)| format!("{owner}.{name}"))
                .collect::<Vec<_>>()
                .join(" -> ");
        }
        at = hard[i].iter().copied().find(|s| !done.contains(s));
    }
    format!("cycle among the fields of {owner}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::expr::parse_expr;
    use crate::model::TypeDef;
    use crate::types::PrimitiveType;

    fn belongs_to(target: &str) -> TypeExpr {
        TypeExpr::Reference(ReferenceType::BelongsTo {
            target: target.into(),
            target_field: None,
            optional: false,
        })
    }

    /// Entities with inferred volumes; `owns` lists `(owner, owned, count, is reverse)`.
    fn owned_doc(names: &[&str], owns: &[(&str, &str, CountSpec, bool)]) -> DdlDocument {
        let mut doc = DdlDocument::new("d");
        for name in names {
            doc.entities.insert((*name).into(), Entity::new(*name));
            doc.volume.insert((*name).into(), VolumeSpec::Inferred);
        }
        for (n, (owner, owned, count, reverse)) in owns.iter().enumerate() {
            let has_many = TypeExpr::Reference(ReferenceType::HasMany {
                target: (*owned).into(),
                target_field: None,
            });
            let name = format!("f{n}");
            let mut field =
                Field::new(&name, has_many).with_decorators(vec![Decorator::Count(count.clone())]);
            field.inverse_field = reverse.then(|| "back".into());
            doc.entities[*owner].fields.insert(name, field);
        }
        doc
    }

    #[test]
    fn test_inferred_volumes_follow_their_owners() {
        let exact = CountSpec::Exact;
        let mut doc = owned_doc(
            &["Item", "Order", "User", "Tag", "Free", "A", "B", "OnA"],
            &[
                ("Order", "Item", CountSpec::Range(1, 5), true),
                ("User", "Order", exact(4), true),
                ("User", "Tag", exact(7), false),
                ("Order", "Tag", exact(2), true),
                ("Free", "Free", exact(9), true),
                ("A", "B", exact(2), true),
                ("B", "A", exact(3), true),
                ("A", "OnA", exact(5), true),
            ],
        );
        doc.volume.insert("User".into(), VolumeSpec::Exact(10));
        let none = IndexMap::new();
        let volumes = resolve_volumes(&doc, &none);
        assert_eq!(
            volumes.values().copied().collect::<Vec<_>>(),
            [120, 40, 10, 80, 100, 100, 100, 500]
        );

        let overrides = IndexMap::from([("User".to_string(), 3)]);
        assert_eq!(resolve_entity_volume(&doc, "Item", &overrides), 36);
        let overrides = IndexMap::from([("Item".to_string(), 5)]);
        assert_eq!(resolve_entity_volume(&doc, "Item", &overrides), 5);

        let half = owned_doc(&["U", "P"], &[("U", "P", CountSpec::Range(0, 1), true)]);
        assert_eq!(resolve_volumes(&half, &none)["P"], 50);

        doc.entities.reverse();
        for (name, volume) in &volumes {
            assert_eq!(resolve_entity_volume(&doc, name, &none), *volume, "{name}");
        }
    }

    #[test]
    fn test_inferred_volumes_saturate_and_handle_long_chains() {
        let names: Vec<String> = (0..20_000).map(|n| format!("E{n}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let owns: Vec<_> = names
            .windows(2)
            .map(|pair| (pair[1], pair[0], CountSpec::Exact(3), true))
            .collect();
        let volumes = resolve_volumes(&owned_doc(&names, &owns), &IndexMap::new());
        assert_eq!(volumes["E0"], usize::MAX);
        assert_eq!(volumes["E19998"], 300);

        let huge = CountSpec::Range(usize::MAX - 1, usize::MAX);
        let doc = owned_doc(&["A", "B"], &[("A", "B", huge, true)]);
        assert_eq!(resolve_volumes(&doc, &IndexMap::new())["B"], usize::MAX);
    }

    #[test]
    fn test_topological_sort_chain_and_ties() {
        let mut doc = DdlDocument::new("test");
        let mut order = Entity::new("Order");
        order
            .fields
            .insert("user".into(), Field::new("user", belongs_to("User")));
        let user = Entity::new("User");
        let org = Entity::new("Org");

        doc.entities.insert("Order".into(), order);
        doc.entities.insert("User".into(), user);
        doc.entities.insert("Org".into(), org);

        let sorted = topological_sort(&doc).unwrap();
        assert_eq!(sorted, vec!["User", "Org", "Order"]);
    }

    #[test]
    fn test_composite_refs_included() {
        let mut doc = DdlDocument::new("test");
        let mut comment = Entity::new("Comment");
        comment.fields.insert(
            "author".into(),
            Field::new(
                "author",
                TypeExpr::Compound(CompoundType::Nullable(Box::new(TypeExpr::Compound(
                    CompoundType::Union(vec![belongs_to("User"), belongs_to("Org")]),
                )))),
            ),
        );
        doc.entities.insert("Comment".into(), comment);
        doc.entities.insert("User".into(), Entity::new("User"));
        doc.entities.insert("Org".into(), Entity::new("Org"));

        let sorted = topological_sort(&doc).unwrap();
        assert_eq!(sorted, vec!["User", "Org", "Comment"]);
    }

    #[test]
    fn test_self_ref_not_a_cycle() {
        let mut doc = DdlDocument::new("test");
        let mut node = Entity::new("Node");
        node.fields.insert(
            "parent".into(),
            Field::new(
                "parent",
                TypeExpr::Reference(ReferenceType::SelfRef {
                    target_field: None,
                    optional: true,
                }),
            ),
        );
        node.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid)),
        );
        doc.entities.insert("Node".into(), node);

        assert_eq!(topological_sort(&doc).unwrap(), vec!["Node"]);
        assert!(find_cycles(&doc).is_empty());
    }

    #[test]
    fn test_cycle_detection_and_exemplar_path() {
        let mut doc = DdlDocument::new("test");
        let mut a = Entity::new("A");
        a.fields
            .insert("b".into(), Field::new("b", belongs_to("B")));
        let mut b = Entity::new("B");
        b.fields
            .insert("a".into(), Field::new("a", belongs_to("A")));

        doc.entities.insert("A".into(), a);
        doc.entities.insert("B".into(), b);

        let cycles = find_cycles(&doc);
        assert_eq!(cycles, vec![vec!["A", "B", "A"]]);

        let err = topological_sort(&doc).unwrap_err();
        assert!(matches!(err, DatjitError::CircularDependency(_)));
        assert!(err.to_string().contains("A -> B -> A"));
    }

    #[test]
    fn test_references_inside_reusable_types_are_dependencies() {
        let mut doc = DdlDocument::new("test");
        let mut holder = Entity::new("Holder");
        let own = TypeExpr::Compound(CompoundType::List(Box::new(TypeExpr::Named("Own".into()))));
        holder.fields.insert("own".into(), Field::new("own", own));
        doc.entities.insert("Holder".into(), holder);
        doc.entities.insert("User".into(), Entity::new("User"));
        let nested = TypeExpr::Compound(CompoundType::Nullable(Box::new(TypeExpr::Named(
            "Own".into(),
        ))));
        let fields = IndexMap::from([
            ("owner".to_string(), Field::new("owner", belongs_to("User"))),
            ("parent".to_string(), Field::new("parent", nested)),
        ]);
        let name = "Own".to_string();
        doc.types.insert(name.clone(), TypeDef { name, fields });

        assert_eq!(topological_sort(&doc).unwrap(), vec!["User", "Holder"]);
    }

    fn order_of(specs: &[(&str, Vec<Decorator>)]) -> Result<Vec<usize>, DatjitError> {
        let fields = specs
            .iter()
            .map(|(name, decorators)| {
                let ty = TypeExpr::Primitive(PrimitiveType::Int(None));
                let field = Field::new(*name, ty).with_decorators(decorators.clone());
                (name.to_string(), field)
            })
            .collect();
        field_order("E", &fields)
    }

    fn derived(src: &str) -> Vec<Decorator> {
        vec![Decorator::Derived(parse_expr(src).unwrap())]
    }

    #[test]
    fn test_field_order_follows_sources_and_keeps_declaration_order() {
        let order = order_of(&[
            ("total", derived("sub * 2")),
            ("sub", derived("E.qty + 1")),
            ("a", vec![]),
            ("qty", vec![]),
            ("b", vec![Decorator::From(vec!["c".into()])]),
            ("c", vec![]),
        ]);
        assert_eq!(order.unwrap(), vec![2, 3, 1, 0, 5, 4]);
        let plain = order_of(&[("x", vec![]), ("y", vec![]), ("z", derived("x"))]);
        assert_eq!(plain.unwrap(), vec![0, 1, 2]);
    }

    #[test]
    fn test_field_order_contradictory_preferences_and_real_cycles() {
        let bound = |name: &str| BoundTarget::Field(name.into());
        let lo_max = Decorator::Max {
            value: bound("hi"),
            exclusive: false,
        };
        let hi_min = Decorator::Min {
            value: bound("lo"),
            exclusive: false,
        };
        assert_eq!(
            order_of(&[("lo", vec![lo_max]), ("hi", vec![hi_min])]).unwrap(),
            vec![0, 1]
        );
        let requires = |name: &str| vec![Decorator::DependentRequired(vec![name.into()])];
        assert_eq!(
            order_of(&[("b", vec![]), ("a", requires("b"))]).unwrap(),
            vec![1, 0]
        );
        assert!(order_of(&[("a", requires("b")), ("b", requires("a"))]).is_ok());

        let err = order_of(&[("x", vec![]), ("a", derived("b")), ("b", derived("a"))]).unwrap_err();
        assert!(err.to_string().contains("E.a -> E.b -> E.a"), "{err}");
        let err = order_of(&[("a", derived("a + 1"))]).unwrap_err();
        assert!(err.to_string().contains("E.a -> E.a"), "{err}");
    }

    #[test]
    fn test_long_dependency_cycle_does_not_overflow() {
        let mut doc = DdlDocument::new("test");
        for i in 0..50_000 {
            let mut entity = Entity::new(format!("E{i}"));
            let target = format!("E{}", (i + 1) % 50_000);
            entity
                .fields
                .insert("next".into(), Field::new("next", belongs_to(&target)));
            doc.entities.insert(entity.name.clone(), entity);
        }
        assert_eq!(find_cycles(&doc)[0].len(), 50_001);
    }

    #[test]
    fn test_resolve_entity_volume_overflow_free_midpoint() {
        let mut doc = DdlDocument::new("vol");
        doc.volume.insert("Exact".into(), VolumeSpec::Exact(7));
        doc.volume.insert("Mid".into(), VolumeSpec::Range(10, 20));
        doc.volume
            .insert("Huge".into(), VolumeSpec::Range(usize::MAX - 2, usize::MAX));
        doc.volume.insert("Inf".into(), VolumeSpec::Inferred);

        let empty = IndexMap::new();
        assert_eq!(resolve_entity_volume(&doc, "Exact", &empty), 7);
        assert_eq!(resolve_entity_volume(&doc, "Mid", &empty), 15);
        assert_eq!(resolve_entity_volume(&doc, "Huge", &empty), usize::MAX - 1);
        assert_eq!(
            resolve_entity_volume(&doc, "Inf", &empty),
            DEFAULT_ENTITY_VOLUME
        );
        assert_eq!(
            resolve_entity_volume(&doc, "Missing", &empty),
            DEFAULT_ENTITY_VOLUME
        );

        let mut overrides = IndexMap::new();
        overrides.insert("Huge".into(), 42);
        assert_eq!(resolve_entity_volume(&doc, "Huge", &overrides), 42);
    }
}
