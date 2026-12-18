//! Pure domain entity dependency planning: Kahn's topological sort and
//! deterministic 3-color DFS cycle path extraction.

use std::collections::{HashMap, HashSet, VecDeque};

use indexmap::{IndexMap, IndexSet};

use crate::error::DatjitError;
use crate::model::{DdlDocument, Field, VolumeSpec};
use crate::types::{CompoundType, ReferenceType, TypeExpr};

/// Canonical default per-entity row count when neither runtime overrides nor
/// the DDL document specify a volume for an entity.
pub const DEFAULT_ENTITY_VOLUME: usize = 100;

/// Resolve the effective row count for a single entity using canonical precedence:
/// `overrides > doc.volume > DEFAULT_ENTITY_VOLUME`.
///
/// For [`VolumeSpec::Range`], uses exact overflow-free [`usize::midpoint`].
pub fn resolve_entity_volume(
    doc: &DdlDocument,
    entity_name: &str,
    overrides: &IndexMap<String, usize>,
) -> usize {
    if let Some(&n) = overrides.get(entity_name) {
        return n;
    }
    doc.volume
        .get(entity_name)
        .map(|spec| match spec {
            VolumeSpec::Exact(n) => *n,
            VolumeSpec::Range(lo, hi) => lo.midpoint(*hi),
            VolumeSpec::Inferred => DEFAULT_ENTITY_VOLUME,
        })
        .unwrap_or(DEFAULT_ENTITY_VOLUME)
}

/// Collect every entity reference target reachable from `fields`, descending all
/// composite types (`List`, `Map`, `Tuple`, `Nullable`, `Union`).
pub fn collect_refs(fields: &IndexMap<String, Field>) -> IndexSet<String> {
    let mut seen = IndexSet::new();
    for field in fields.values() {
        walk_type_refs(&field.type_expr, &mut seen);
    }
    seen
}

/// Recursively walk `ty` and insert every referenced entity target into `seen`.
pub fn walk_type_refs(ty: &TypeExpr, seen: &mut IndexSet<String>) {
    match ty {
        TypeExpr::Reference(ref_type) => match ref_type {
            ReferenceType::BelongsTo { target, .. }
            | ReferenceType::HasMany { target, .. }
            | ReferenceType::ManyToMany { target, .. } => {
                seen.insert(target.clone());
            }
            ReferenceType::SelfRef { .. } => {
                seen.insert("self".to_string());
            }
            ReferenceType::Polymorphic { targets } => {
                for target in targets {
                    seen.insert(target.clone());
                }
            }
        },
        TypeExpr::Compound(compound) => match compound {
            CompoundType::List(inner) | CompoundType::Nullable(inner) => {
                walk_type_refs(inner, seen);
            }
            CompoundType::Map(k, v) => {
                walk_type_refs(k, seen);
                walk_type_refs(v, seen);
            }
            CompoundType::Tuple(elems) | CompoundType::Union(elems) => {
                for elem in elems {
                    walk_type_refs(elem, seen);
                }
            }
        },
        TypeExpr::Primitive(_) | TypeExpr::Semantic(_) | TypeExpr::Enum(_) | TypeExpr::Named(_) => {
        }
    }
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
            let refs = collect_refs(&entity.fields);
            for target in &refs {
                if target == "self" || target == name {
                    continue;
                }
                if let Some((target_key, _)) = doc.entities.get_key_value(target.as_str()) {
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
            let refs = collect_refs(&entity.fields);
            for target in &refs {
                if target == "self" || target == name {
                    continue;
                }
                if let Some((target_key, _)) = doc.entities.get_key_value(target.as_str()) {
                    targets.push(target_key.as_str());
                }
            }
        }
        targets.sort_by_key(|t| rank.get(t).copied().unwrap_or(usize::MAX));
        adj.insert(name.as_str(), targets);
    }

    struct CycleFinder<'a> {
        adj: &'a HashMap<&'a str, Vec<&'a str>>,
        color: HashMap<&'a str, Color>,
        stack: Vec<&'a str>,
        cycles: Vec<Vec<String>>,
        reported: HashSet<&'a str>,
    }

    impl<'a> CycleFinder<'a> {
        fn dfs(&mut self, node: &'a str) {
            self.color.insert(node, Color::Gray);
            self.stack.push(node);

            if let Some(targets) = self.adj.get(node) {
                for &target in targets {
                    match self.color.get(target).copied().unwrap_or(Color::White) {
                        Color::White => self.dfs(target),
                        Color::Gray => {
                            if !self.reported.contains(target) {
                                let start =
                                    self.stack.iter().position(|&s| s == target).unwrap_or(0);
                                let mut path: Vec<String> = self.stack[start..]
                                    .iter()
                                    .map(|s| (*s).to_string())
                                    .collect();
                                path.push(target.to_string());
                                self.cycles.push(path);
                                self.reported.insert(target);
                            }
                        }
                        Color::Black => {}
                    }
                }
            }

            self.stack.pop();
            self.color.insert(node, Color::Black);
        }
    }

    let mut finder = CycleFinder {
        adj: &adj,
        color: order.iter().map(|n| (n.as_str(), Color::White)).collect(),
        stack: Vec::new(),
        cycles: Vec::new(),
        reported: HashSet::new(),
    };

    for name in &order {
        if finder
            .color
            .get(name.as_str())
            .copied()
            .unwrap_or(Color::White)
            == Color::White
        {
            finder.dfs(name.as_str());
        }
    }

    finder.cycles
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Entity;
    use crate::types::PrimitiveType;

    fn belongs_to(target: &str) -> TypeExpr {
        TypeExpr::Reference(ReferenceType::BelongsTo {
            target: target.into(),
            target_field: None,
            optional: false,
        })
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
