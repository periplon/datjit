//! Schema introspection, structural diffing, dependency graph extraction,
//! and pure text/DOT/Mermaid formatters.

use std::collections::{HashMap, HashSet};
use std::fmt;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::expr::render_expr;
use crate::model::{
    DdlDocument, Entity, EnumDef, Field, Index, IndexSource, Rule, RuleExpression, RuleModifier,
    VolumeSpec,
};
use crate::plan;
use crate::render::{render_decorators, render_field_type, render_volume, render_word};
use crate::types::TypeExpr;

/// Default per-entity row volume when neither the document nor runtime options
/// specify one. Re-exported from [`plan::DEFAULT_ENTITY_VOLUME`] as the single
/// source of truth across introspection, planning, and generation.
pub const DEFAULT_VOLUME: usize = plan::DEFAULT_ENTITY_VOLUME;

/// Stable, ordered, machine-readable schema signature suitable for CI drift
/// fixtures and structural diffing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaSummary {
    pub domain: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub locale: String,
    /// Entities in document order.
    pub entities: Vec<SchemaEntitySummary>,
    /// Reusable `types:` in document order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub types: Vec<SchemaEntitySummary>,
    /// Enums sorted by name.
    pub enums: Vec<EnumSummary>,
    /// Canonical rule strings in document order.
    pub rules: Vec<String>,
    /// Volume plans sorted by entity name.
    pub volumes: Vec<VolumeSummary>,
}

/// Per-entity projection in a [`SchemaSummary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaEntitySummary {
    pub name: String,
    /// Fields in declaration order.
    pub fields: Vec<FieldSummary>,
    /// `_meta` decorators and `_coherence` groups.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub meta: Vec<String>,
    /// Indexes declared in `_indexes`; inferred ones follow from the fields.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub indexes: Vec<String>,
}

/// Canonical field signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldSummary {
    pub name: String,
    #[serde(rename = "type")]
    pub field_type: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decorators: Vec<String>,
}

/// Canonical enum signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumSummary {
    pub name: String,
    pub variants: Vec<String>,
    /// `value=weight` for each weighted variant.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub weights: Vec<String>,
}

/// Canonical entity volume signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeSummary {
    pub entity: String,
    pub spec: String,
}

/// Structural comparison between two [`SchemaSummary`] values.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaDiff {
    pub changes: Vec<SchemaChange>,
}

impl SchemaDiff {
    /// Report whether any change in this diff is breaking.
    pub fn is_breaking(&self) -> bool {
        self.changes.iter().any(|c| c.breaking)
    }

    /// Report whether there are no changes.
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }
}

/// A single structural change between two schema summaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaChange {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new: Option<String>,
    pub breaking: bool,
}

/// Classification of a dependency edge between entities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EdgeKind {
    #[serde(rename = "reference")]
    Reference,
    #[serde(rename = "many-to-many")]
    ManyToMany,
    #[serde(rename = "polymorphic")]
    Polymorphic,
    #[serde(rename = "self")]
    SelfRef,
}

impl EdgeKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            EdgeKind::Reference => "reference",
            EdgeKind::ManyToMany => "many-to-many",
            EdgeKind::Polymorphic => "polymorphic",
            EdgeKind::SelfRef => "self",
        }
    }
}

impl fmt::Display for EdgeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A single directed reference edge in a [`DependencyGraph`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DepEdge {
    pub from: String,
    pub to: String,
    pub field: String,
    pub kind: EdgeKind,
}

/// Entity-reference dependency graph of a document.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyGraph {
    /// Entity names in document order.
    pub nodes: Vec<String>,
    /// One edge per referencing field / polymorphic target.
    pub edges: Vec<DepEdge>,
    /// Exemplar cycle paths, e.g. `["A", "B", "A"]`.
    pub cycles: Vec<Vec<String>>,
}

/// Per-entity inspection record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntityInspection {
    pub name: String,
    pub field_count: usize,
    pub dependencies: Vec<String>,
    pub volume_plan: VolumeSpec,
}

/// Structured read-only inspection of a [`DdlDocument`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Inspection {
    pub domain: String,
    pub version: Option<String>,
    pub entity_count: usize,
    pub entities: Vec<EntityInspection>,
    pub enums: Vec<EnumDef>,
    pub rules: Vec<Rule>,
}

/// Build a deterministic [`SchemaSummary`] from `doc`.
pub fn build_schema_summary(
    doc: &DdlDocument,
    locale_override: Option<&str>,
    volume_overrides: Option<&IndexMap<String, usize>>,
) -> SchemaSummary {
    let locale = locale_override
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| doc.locale.clone());

    let entities = doc
        .entities
        .iter()
        .map(|(name, ent)| SchemaEntitySummary {
            name: name.clone(),
            fields: summarize_fields(&ent.fields),
            meta: summarize_meta(ent),
            indexes: ent
                .indexes
                .iter()
                .filter(|index| index.source == IndexSource::Manual)
                .map(render_index)
                .collect(),
        })
        .collect();
    let types = doc
        .types
        .iter()
        .map(|(name, typedef)| SchemaEntitySummary {
            name: name.clone(),
            fields: summarize_fields(&typedef.fields),
            meta: Vec::new(),
            indexes: Vec::new(),
        })
        .collect();

    let mut enums: Vec<EnumSummary> = doc
        .enums
        .iter()
        .map(|(name, def)| EnumSummary {
            name: name.clone(),
            variants: def.variants.iter().map(|v| v.value.clone()).collect(),
            weights: def
                .variants
                .iter()
                .filter_map(|v| v.weight.map(|w| format!("{}={w}", render_word(&v.value))))
                .collect(),
        })
        .collect();
    enums.sort_by(|a, b| a.name.cmp(&b.name));

    let rules: Vec<String> = doc.rules.iter().map(canonical_rule_string).collect();

    let mut volumes: Vec<VolumeSummary> = doc
        .entities
        .keys()
        .map(|name| {
            let vol = resolve_volume_plan(name, doc, volume_overrides);
            VolumeSummary {
                entity: name.clone(),
                spec: render_volume(&vol),
            }
        })
        .collect();
    volumes.sort_by(|a, b| a.entity.cmp(&b.entity));

    SchemaSummary {
        domain: doc.domain.clone(),
        version: doc.version.clone(),
        locale,
        entities,
        types,
        enums,
        rules,
        volumes,
    }
}

fn summarize_fields(fields: &IndexMap<String, Field>) -> Vec<FieldSummary> {
    fields
        .iter()
        .map(|(name, field)| FieldSummary {
            name: name.clone(),
            field_type: render_field_type(field),
            decorators: render_decorators(&field.decorators),
        })
        .collect()
}

fn summarize_meta(entity: &Entity) -> Vec<String> {
    let groups = entity
        .coherence_groups
        .iter()
        .map(|(group, members)| format!("coherence {group}: {}", members.join(", ")));
    render_decorators(&entity.meta)
        .into_iter()
        .chain(groups)
        .collect()
}

fn render_index(index: &Index) -> String {
    let mut out = format!("{}({})", index.name, index.fields.join(", "));
    if index.unique {
        out.push_str(" unique");
    }
    if let Some(method) = &index.method {
        out.push_str(&format!(" method {method}"));
    }
    if let Some(condition) = &index.where_clause {
        out.push_str(&format!(" where {condition}"));
    }
    out
}

fn canonical_rule_string(rule: &Rule) -> String {
    if let RuleExpression::CrossRow {
        entity,
        group_by,
        check,
        on_violation,
        probability,
    } = &rule.expression
    {
        let mut out = format!("cross_row {entity}");
        if let Some(group) = group_by {
            out.push_str(&format!(" group_by {group}"));
        }
        out.push_str(&format!(" check {}", render_expr(check)));
        for (target, value) in on_violation.iter().flat_map(|v| &v.set_fields) {
            out.push_str(&format!(
                " set {} = {}",
                target.to_dotted(),
                render_expr(value)
            ));
        }
        if let Some(p) = probability {
            out.push_str(&format!(" @probability({p})"));
        }
        return out;
    }
    let body = rule.expr_string().unwrap_or_default();
    match rule.modifier {
        RuleModifier::Probability(p) => format!("{body} @probability({p})"),
        RuleModifier::Warn => format!("{body} @warn"),
        RuleModifier::Strict => format!("{body} @strict"),
    }
}

fn resolve_volume_plan(
    name: &str,
    doc: &DdlDocument,
    overrides: Option<&IndexMap<String, usize>>,
) -> VolumeSpec {
    if let Some(map) = overrides {
        if let Some(&n) = map.get(name) {
            return VolumeSpec::Exact(n);
        }
    }
    if let Some(spec) = doc.volume.get(name) {
        return spec.clone();
    }
    VolumeSpec::Exact(DEFAULT_VOLUME)
}

/// Build the entity-reference [`DependencyGraph`] of `doc`.
pub fn build_dependency_graph(doc: &DdlDocument) -> DependencyGraph {
    let nodes: Vec<String> = doc.entities.keys().cloned().collect();
    let known: HashSet<&str> = nodes.iter().map(String::as_str).collect();
    let cycles = plan::find_cycles(doc);

    let mut edges = Vec::new();
    for (from, ent) in &doc.entities {
        for (fname, field) in &ent.fields {
            if field.inverse_field.is_some() {
                continue; // the edge is the reference on the other entity
            }
            for edge in field_edges(doc, from, fname, &field.type_expr) {
                if edge.kind == EdgeKind::SelfRef || known.contains(edge.to.as_str()) {
                    edges.push(edge);
                }
            }
        }
    }

    DependencyGraph {
        nodes,
        edges,
        cycles,
    }
}

fn field_edges(doc: &DdlDocument, from: &str, field: &str, ty: &TypeExpr) -> Vec<DepEdge> {
    let refs = plan::type_refs(doc, ty);
    let distinct_targets: HashSet<&str> = refs.iter().map(|r| r.target).collect();
    let polymorphic = distinct_targets.len() >= 2;

    refs.into_iter()
        .map(|r| {
            let kind = if r.target == "self" || r.target == from {
                EdgeKind::SelfRef
            } else if r.many_to_many {
                EdgeKind::ManyToMany
            } else if polymorphic {
                EdgeKind::Polymorphic
            } else {
                EdgeKind::Reference
            };
            let to = if r.target == "self" {
                from.to_string()
            } else {
                r.target.to_string()
            };
            DepEdge {
                from: from.to_string(),
                to,
                field: field.to_string(),
                kind,
            }
        })
        .collect()
}

/// Compare two [`SchemaSummary`] snapshots and classify every change as
/// breaking or compatible.
///
/// Entries of `types:` are compared like entities and located as `types.<Name>`. Changes
/// to metadata (version, locale, `_meta`, indexes, enum weights) are never breaking.
pub fn diff_schema_summaries(prev: &SchemaSummary, next: &SchemaSummary) -> SchemaDiff {
    let mut changes = Vec::new();

    if prev.domain != next.domain {
        changes.push(SchemaChange {
            kind: "domain-changed".into(),
            entity: None,
            field: None,
            old: Some(prev.domain.clone()),
            new: Some(next.domain.clone()),
            breaking: true,
        });
    }

    diff_metadata(
        "version-changed",
        None,
        prev.version.as_deref().unwrap_or_default(),
        next.version.as_deref().unwrap_or_default(),
        &mut changes,
    );
    diff_metadata(
        "locale-changed",
        None,
        &prev.locale,
        &next.locale,
        &mut changes,
    );
    diff_entities("", &prev.entities, &next.entities, &mut changes);
    diff_entities("types.", &prev.types, &next.types, &mut changes);
    diff_enums(prev, next, &mut changes);
    diff_volumes(prev, next, &mut changes);
    diff_rules(prev, next, &mut changes);

    SchemaDiff { changes }
}

/// Record a non-breaking change unless `old` and `new` are the same text.
fn diff_metadata(
    kind: &str,
    entity: Option<&str>,
    old: &str,
    new: &str,
    changes: &mut Vec<SchemaChange>,
) {
    if old != new {
        let shown = |text: &str| (!text.is_empty()).then(|| text.to_string());
        changes.push(SchemaChange {
            kind: kind.into(),
            entity: entity.map(String::from),
            field: None,
            old: shown(old),
            new: shown(new),
            breaking: false,
        });
    }
}

/// Compare entities or reusable types; `prefix` is put before their names in the changes.
fn diff_entities(
    prefix: &str,
    prev: &[SchemaEntitySummary],
    next: &[SchemaEntitySummary],
    changes: &mut Vec<SchemaChange>,
) {
    let old_ents: HashMap<&str, &SchemaEntitySummary> =
        prev.iter().map(|e| (e.name.as_str(), e)).collect();
    let new_ents: HashMap<&str, &SchemaEntitySummary> =
        next.iter().map(|e| (e.name.as_str(), e)).collect();

    for e in prev {
        if !new_ents.contains_key(e.name.as_str()) {
            changes.push(SchemaChange {
                kind: "entity-removed".into(),
                entity: Some(format!("{prefix}{}", e.name)),
                field: None,
                old: None,
                new: None,
                breaking: true,
            });
        }
    }

    for e in next {
        let location = format!("{prefix}{}", e.name);
        let Some(old_ent) = old_ents.get(e.name.as_str()) else {
            changes.push(SchemaChange {
                kind: "entity-added".into(),
                entity: Some(location),
                field: None,
                old: None,
                new: None,
                breaking: false,
            });
            continue;
        };
        diff_fields(&location, old_ent, e, changes);
        diff_metadata(
            "entity-meta-changed",
            Some(&location),
            &old_ent.meta.join(" "),
            &e.meta.join(" "),
            changes,
        );
        diff_metadata(
            "indexes-changed",
            Some(&location),
            &old_ent.indexes.join("; "),
            &e.indexes.join("; "),
            changes,
        );
    }
}

fn diff_fields(
    entity: &str,
    old_ent: &SchemaEntitySummary,
    new_ent: &SchemaEntitySummary,
    changes: &mut Vec<SchemaChange>,
) {
    let old_fields: HashMap<&str, &FieldSummary> = old_ent
        .fields
        .iter()
        .map(|f| (f.name.as_str(), f))
        .collect();
    let new_fields: HashMap<&str, &FieldSummary> = new_ent
        .fields
        .iter()
        .map(|f| (f.name.as_str(), f))
        .collect();

    for f in &old_ent.fields {
        if !new_fields.contains_key(f.name.as_str()) {
            changes.push(SchemaChange {
                kind: "field-removed".into(),
                entity: Some(entity.to_string()),
                field: Some(f.name.clone()),
                old: Some(f.field_type.clone()),
                new: None,
                breaking: true,
            });
        }
    }

    for f in &new_ent.fields {
        let Some(old_f) = old_fields.get(f.name.as_str()) else {
            changes.push(SchemaChange {
                kind: "field-added".into(),
                entity: Some(entity.to_string()),
                field: Some(f.name.clone()),
                old: None,
                new: Some(f.field_type.clone()),
                breaking: false,
            });
            continue;
        };

        if old_f.field_type != f.field_type {
            changes.push(SchemaChange {
                kind: "field-type-changed".into(),
                entity: Some(entity.to_string()),
                field: Some(f.name.clone()),
                old: Some(old_f.field_type.clone()),
                new: Some(f.field_type.clone()),
                breaking: true,
            });
        }

        let old_d = old_f.decorators.join(" ");
        let new_d = f.decorators.join(" ");
        if old_d != new_d {
            changes.push(SchemaChange {
                kind: "field-decorators-changed".into(),
                entity: Some(entity.to_string()),
                field: Some(f.name.clone()),
                old: if old_d.is_empty() { None } else { Some(old_d) },
                new: if new_d.is_empty() { None } else { Some(new_d) },
                breaking: false,
            });
        }
    }
}

fn diff_enums(prev: &SchemaSummary, next: &SchemaSummary, changes: &mut Vec<SchemaChange>) {
    let old_enums: HashMap<&str, &EnumSummary> =
        prev.enums.iter().map(|e| (e.name.as_str(), e)).collect();
    let new_enums: HashMap<&str, &EnumSummary> =
        next.enums.iter().map(|e| (e.name.as_str(), e)).collect();

    for e in &prev.enums {
        if !new_enums.contains_key(e.name.as_str()) {
            changes.push(SchemaChange {
                kind: "enum-removed".into(),
                entity: Some(e.name.clone()),
                field: None,
                old: None,
                new: None,
                breaking: true,
            });
        }
    }

    for e in &next.enums {
        let Some(old_e) = old_enums.get(e.name.as_str()) else {
            changes.push(SchemaChange {
                kind: "enum-added".into(),
                entity: Some(e.name.clone()),
                field: None,
                old: None,
                new: None,
                breaking: false,
            });
            continue;
        };

        if old_e.variants != e.variants {
            let next_set: HashSet<&str> = e.variants.iter().map(String::as_str).collect();
            let removes_variant = old_e
                .variants
                .iter()
                .any(|v| !next_set.contains(v.as_str()));
            changes.push(SchemaChange {
                kind: "enum-variants-changed".into(),
                entity: Some(e.name.clone()),
                field: None,
                old: Some(old_e.variants.join(", ")),
                new: Some(e.variants.join(", ")),
                breaking: removes_variant,
            });
        }
        diff_metadata(
            "enum-weights-changed",
            Some(&e.name),
            &old_e.weights.join(", "),
            &e.weights.join(", "),
            changes,
        );
    }
}

fn diff_volumes(prev: &SchemaSummary, next: &SchemaSummary, changes: &mut Vec<SchemaChange>) {
    let old_vols: HashMap<&str, &str> = prev
        .volumes
        .iter()
        .map(|v| (v.entity.as_str(), v.spec.as_str()))
        .collect();
    for v in &next.volumes {
        if let Some(&old_spec) = old_vols.get(v.entity.as_str()) {
            if old_spec != v.spec {
                changes.push(SchemaChange {
                    kind: "volume-changed".into(),
                    entity: Some(v.entity.clone()),
                    field: None,
                    old: Some(old_spec.to_string()),
                    new: Some(v.spec.clone()),
                    breaking: false,
                });
            }
        }
    }
}

fn diff_rules(prev: &SchemaSummary, next: &SchemaSummary, changes: &mut Vec<SchemaChange>) {
    let mut old_count: HashMap<&str, usize> = HashMap::new();
    for r in &prev.rules {
        *old_count.entry(r.as_str()).or_insert(0) += 1;
    }
    let mut new_count: HashMap<&str, usize> = HashMap::new();
    for r in &next.rules {
        *new_count.entry(r.as_str()).or_insert(0) += 1;
    }

    for r in &prev.rules {
        let oc = old_count.get(r.as_str()).copied().unwrap_or(0);
        let nc = new_count.get(r.as_str()).copied().unwrap_or(0);
        if oc > nc {
            if let Some(c) = old_count.get_mut(r.as_str()) {
                *c -= 1;
            }
            changes.push(SchemaChange {
                kind: "rule-removed".into(),
                entity: None,
                field: None,
                old: Some(r.clone()),
                new: None,
                breaking: true,
            });
        }
    }

    for r in &next.rules {
        let nc = new_count.get(r.as_str()).copied().unwrap_or(0);
        let oc = old_count.get(r.as_str()).copied().unwrap_or(0);
        if nc > oc {
            if let Some(c) = new_count.get_mut(r.as_str()) {
                *c -= 1;
            }
            changes.push(SchemaChange {
                kind: "rule-added".into(),
                entity: None,
                field: None,
                old: None,
                new: Some(r.clone()),
                breaking: false,
            });
        }
    }
}

/// Produce a structured [`Inspection`] summary of `doc`.
pub fn inspect_document(
    doc: &DdlDocument,
    volume_overrides: Option<&IndexMap<String, usize>>,
) -> Inspection {
    let entities = doc
        .entities
        .iter()
        .map(|(name, ent)| EntityInspection {
            name: name.clone(),
            field_count: ent.fields.len(),
            dependencies: plan::entity_dependencies(doc, ent)
                .into_iter()
                .map(String::from)
                .collect(),
            volume_plan: resolve_volume_plan(name, doc, volume_overrides),
        })
        .collect();

    let enums = doc.enums.values().cloned().collect();
    let rules = doc.rules.clone();

    Inspection {
        domain: doc.domain.clone(),
        version: doc.version.clone(),
        entity_count: doc.entities.len(),
        entities,
        enums,
        rules,
    }
}

/// Format a [`DependencyGraph`] as human-readable text.
pub fn format_deps_text(graph: &DependencyGraph) -> String {
    let mut out = String::new();
    for e in &graph.edges {
        out.push_str(&format!(
            "{} -> {} ({}, {})\n",
            e.from, e.to, e.field, e.kind
        ));
    }
    if graph.cycles.is_empty() {
        out.push_str("cycles: none\n");
    } else {
        out.push_str("cycles:\n");
        for cyc in &graph.cycles {
            out.push_str(&format!("  {}\n", cyc.join(" -> ")));
        }
    }
    out
}

/// Format a [`DependencyGraph`] as a Graphviz DOT digraph.
pub fn format_deps_dot(graph: &DependencyGraph) -> String {
    let mut out = String::from("digraph schema {\n");
    for n in &graph.nodes {
        out.push_str(&format!("  {};\n", dot_quote(n)));
    }
    for e in &graph.edges {
        let label = format!("{} ({})", e.field, e.kind);
        out.push_str(&format!(
            "  {} -> {} [label={}];\n",
            dot_quote(&e.from),
            dot_quote(&e.to),
            dot_quote(&label)
        ));
    }
    out.push_str("}\n");
    out
}

fn dot_quote(s: &str) -> String {
    let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// Format a [`DependencyGraph`] as a Mermaid flowchart.
pub fn format_deps_mermaid(graph: &DependencyGraph) -> String {
    let mut out = String::from("flowchart LR\n");
    let mut id_map: HashMap<&str, String> = HashMap::with_capacity(graph.nodes.len());
    let mut used_ids: HashSet<String> = HashSet::with_capacity(graph.nodes.len());

    let mut assign_id = |name: &str| -> String {
        let base = mermaid_sanitize_id(name);
        if used_ids.insert(base.clone()) {
            return base;
        }
        let mut suffix = 2usize;
        loop {
            let candidate = format!("{base}_{suffix}");
            if used_ids.insert(candidate.clone()) {
                return candidate;
            }
            suffix += 1;
        }
    };

    for n in &graph.nodes {
        let id = assign_id(n);
        let escaped = mermaid_escape(n);
        out.push_str(&format!("  {id}[\"{escaped}\"]\n"));
        id_map.insert(n.as_str(), id);
    }
    for e in &graph.edges {
        let from_id = id_map
            .get(e.from.as_str())
            .cloned()
            .unwrap_or_else(|| mermaid_sanitize_id(&e.from));
        let to_id = id_map
            .get(e.to.as_str())
            .cloned()
            .unwrap_or_else(|| mermaid_sanitize_id(&e.to));
        let escaped_field = mermaid_escape(&e.field);
        out.push_str(&format!(
            "  {from_id} -->|\"{escaped_field} ({})\"| {to_id}\n",
            e.kind
        ));
    }
    out
}

fn mermaid_sanitize_id(name: &str) -> String {
    let mut sanitized: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        sanitized.push_str("node");
    } else if sanitized.as_bytes()[0].is_ascii_digit() {
        sanitized.insert(0, '_');
    }
    sanitized
}

fn mermaid_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Format a [`SchemaDiff`] as human-readable text lines.
pub fn format_diff_text(diff: &SchemaDiff) -> String {
    if diff.is_empty() {
        return "no changes\n".to_string();
    }
    let mut out = String::new();
    for c in &diff.changes {
        let tag = if c.breaking { "[breaking]" } else { "[ok]" };
        out.push_str(tag);
        out.push(' ');
        out.push_str(&c.kind);
        if let Some(loc) = change_location(c) {
            out.push(' ');
            out.push_str(&loc);
        }
        if let Some(detail) = change_detail(c) {
            out.push(' ');
            out.push_str(&detail);
        }
        out.push('\n');
    }
    out
}

fn change_location(c: &SchemaChange) -> Option<String> {
    let entity = c.entity.as_deref()?;
    match c.field.as_deref() {
        Some(field) => Some(format!("{entity}.{field}")),
        None => Some(entity.to_string()),
    }
}

fn change_detail(c: &SchemaChange) -> Option<String> {
    match (c.old.as_deref(), c.new.as_deref()) {
        (Some(old), Some(new)) => Some(format!("({old} -> {new})")),
        (None, Some(new)) => Some(format!("(now: {new})")),
        (Some(old), None) => Some(format!("(was: {old})")),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Decorator;
    use crate::types::{PrimitiveType, ReferenceType};

    fn sample_doc() -> DdlDocument {
        let mut doc = DdlDocument::new("shop");
        doc.version = Some("1.0".into());

        doc.enums.insert(
            "Status".into(),
            EnumDef::simple("Status", vec!["pending", "paid"]),
        );

        let mut user = Entity::new("User");
        user.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid))
                .with_decorators(vec![Decorator::Primary]),
        );
        user.fields.insert(
            "email".into(),
            Field::new("email", TypeExpr::Primitive(PrimitiveType::String(None)))
                .with_decorators(vec![Decorator::Unique]),
        );

        let mut order = Entity::new("Order");
        order.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid))
                .with_decorators(vec![Decorator::Primary]),
        );
        order.fields.insert(
            "user".into(),
            Field::new(
                "user",
                TypeExpr::Reference(ReferenceType::BelongsTo {
                    target: "User".into(),
                    target_field: None,
                    optional: false,
                }),
            ),
        );
        order.fields.insert(
            "parent".into(),
            Field::new(
                "parent",
                TypeExpr::Reference(ReferenceType::SelfRef {
                    target_field: None,
                    optional: true,
                }),
            ),
        );

        doc.entities.insert("User".into(), user);
        doc.entities.insert("Order".into(), order);
        doc.volume.insert("User".into(), VolumeSpec::Exact(25));
        doc.rules.push(Rule {
            expression: RuleExpression::Expr("Order.id != null".into()),
            modifier: RuleModifier::Strict,
            message: None,
            raw_expr: Some("Order.id != null".into()),
        });
        doc
    }

    #[test]
    fn test_summary_and_diff_all_breaking_and_compatible_cases() {
        let doc1 = sample_doc();
        let sum1 = build_schema_summary(&doc1, None, None);

        // Identical diff is empty
        let empty = diff_schema_summaries(&sum1, &sum1);
        assert!(empty.is_empty());
        assert!(!empty.is_breaking());
        assert_eq!(format_diff_text(&empty), "no changes\n");

        // Modify doc2 with breaking and compatible changes
        let mut doc2 = sample_doc();
        doc2.domain = "shop_v2".into();
        doc2.entities["User"].fields.shift_remove("email");
        doc2.entities["User"].fields.insert(
            "name".into(),
            Field::new("name", TypeExpr::Primitive(PrimitiveType::String(None))),
        );
        doc2.entities["Order"].fields["id"].type_expr =
            TypeExpr::Primitive(PrimitiveType::Int(None));
        doc2.entities["Order"].fields["id"].decorators = vec![Decorator::Primary, Decorator::Auto];
        doc2.enums["Status"].variants.pop(); // removes "paid" -> breaking
        doc2.enums
            .insert("Tier".into(), EnumDef::simple("Tier", vec!["free", "pro"]));
        doc2.volume.insert("User".into(), VolumeSpec::Exact(100));
        doc2.rules.clear();
        doc2.rules.push(Rule {
            expression: RuleExpression::Expr("User.name != null".into()),
            modifier: RuleModifier::Warn,
            message: None,
            raw_expr: Some("User.name != null".into()),
        });

        let sum2 = build_schema_summary(&doc2, None, None);
        let diff = diff_schema_summaries(&sum1, &sum2);
        assert!(diff.is_breaking());

        let kinds: Vec<&str> = diff.changes.iter().map(|c| c.kind.as_str()).collect();
        assert!(kinds.contains(&"domain-changed"));
        assert!(kinds.contains(&"field-removed"));
        assert!(kinds.contains(&"field-added"));
        assert!(kinds.contains(&"field-type-changed"));
        assert!(kinds.contains(&"field-decorators-changed"));
        assert!(kinds.contains(&"enum-variants-changed"));
        assert!(kinds.contains(&"enum-added"));
        assert!(kinds.contains(&"volume-changed"));
        assert!(kinds.contains(&"rule-removed"));
        assert!(kinds.contains(&"rule-added"));

        let text = format_diff_text(&diff);
        assert!(text.contains("[breaking] domain-changed (shop -> shop_v2)"));
        assert!(text.contains("[ok] volume-changed User (25 -> 100)"));
    }

    #[test]
    fn test_diff_sees_metadata_types_and_rule_details() {
        use crate::model::TypeDef;

        let mut base = sample_doc();
        let name = "Address".to_string();
        let city = Field::new("city", TypeExpr::Primitive(PrimitiveType::String(None)));
        let fields = IndexMap::from([("city".to_string(), city)]);
        base.types.insert(name.clone(), TypeDef { name, fields });
        let rule = |p| Rule {
            expression: RuleExpression::Expr("User.id != null".into()),
            modifier: RuleModifier::Probability(p),
            message: None,
            raw_expr: None,
        };
        base.rules = vec![rule(0.5)];

        type Edit = fn(&mut DdlDocument);
        let cases: [(&str, Option<&str>, bool, Edit); 8] = [
            ("version-changed", None, false, |d| {
                d.version = Some("2".into())
            }),
            ("locale-changed", None, false, |d| d.locale = "de-DE".into()),
            ("entity-meta-changed", Some("User"), false, |d| {
                d.entities["User"].meta.push(Decorator::Timestamps)
            }),
            ("entity-meta-changed", Some("User"), false, |d| {
                let group = vec!["id".into(), "email".into()];
                d.entities["User"]
                    .coherence_groups
                    .insert("g".into(), group);
            }),
            ("indexes-changed", Some("User"), false, |d| {
                d.entities["User"].indexes.push(Index {
                    name: "by_id".into(),
                    fields: vec!["id".into()],
                    unique: false,
                    where_clause: None,
                    method: None,
                    source: IndexSource::Manual,
                })
            }),
            ("enum-weights-changed", Some("Status"), false, |d| {
                d.enums["Status"].variants[0].weight = Some(2.0)
            }),
            ("field-removed", Some("types.Address"), true, |d| {
                d.types["Address"].fields.clear()
            }),
            ("rule-removed", None, true, |d| {
                d.rules[0].modifier = RuleModifier::Probability(0.9)
            }),
        ];
        for (kind, entity, breaking, edit) in cases {
            let mut doc = base.clone();
            edit(&mut doc);
            let diff = diff_schema_summaries(
                &build_schema_summary(&base, None, None),
                &build_schema_summary(&doc, None, None),
            );
            let change = &diff.changes[0];
            assert_eq!(change.kind, kind);
            assert_eq!(change.entity.as_deref(), entity, "{kind}");
            assert_eq!(diff.is_breaking(), breaking, "{kind}");
        }
    }

    #[test]
    fn test_values_that_contain_separators_are_told_apart() {
        let summary = |values: Vec<&str>| {
            let mut doc = sample_doc();
            let values = values.into_iter().map(String::from).collect();
            doc.entities["User"].fields["id"].decorators = vec![Decorator::Values(values)];
            build_schema_summary(&doc, None, None)
        };
        let diff = diff_schema_summaries(&summary(vec!["a, b"]), &summary(vec!["a", "b"]));
        assert_eq!(diff.changes.len(), 1);
    }

    #[test]
    fn test_enum_variant_addition_is_compatible() {
        let doc1 = sample_doc();
        let mut doc2 = sample_doc();
        doc2.enums["Status"]
            .variants
            .push(crate::model::EnumVariant::simple("refunded"));
        let diff = diff_schema_summaries(
            &build_schema_summary(&doc1, None, None),
            &build_schema_summary(&doc2, None, None),
        );
        assert_eq!(diff.changes.len(), 1);
        assert_eq!(diff.changes[0].kind, "enum-variants-changed");
        assert!(!diff.changes[0].breaking);
    }

    #[test]
    fn test_dependency_graph_and_formatters() {
        let doc = sample_doc();
        let g = build_dependency_graph(&doc);
        assert_eq!(g.nodes, vec!["User", "Order"]);
        assert_eq!(g.edges.len(), 2);
        assert_eq!(g.edges[0].kind, EdgeKind::Reference);
        assert_eq!(g.edges[1].kind, EdgeKind::SelfRef);
        assert!(g.cycles.is_empty());

        let text = format_deps_text(&g);
        assert!(text.contains("Order -> User (user, reference)"));
        assert!(text.contains("Order -> Order (parent, self)"));
        assert!(text.contains("cycles: none"));

        let dot = format_deps_dot(&g);
        assert!(dot.starts_with("digraph schema {"));
        assert!(dot.contains(r#""Order" -> "User" [label="user (reference)"];"#));

        let mmd = format_deps_mermaid(&g);
        assert!(mmd.starts_with("flowchart LR"));
        assert!(mmd.contains(r#"Order -->|"user (reference)"| User"#));
    }

    #[test]
    fn test_inspect_document() {
        let doc = sample_doc();
        let insp = inspect_document(&doc, None);
        assert_eq!(insp.domain, "shop");
        assert_eq!(insp.entity_count, 2);
        assert_eq!(insp.entities[0].name, "User");
        assert_eq!(insp.entities[0].volume_plan, VolumeSpec::Exact(25));
        assert_eq!(insp.entities[1].name, "Order");
        assert_eq!(insp.entities[1].dependencies, vec!["User"]);
        assert_eq!(
            insp.entities[1].volume_plan,
            VolumeSpec::Exact(DEFAULT_VOLUME)
        );
    }

    #[test]
    fn test_diff_entity_enum_removals_and_additions() {
        let doc1 = sample_doc();
        let mut doc2 = sample_doc();
        doc2.entities.shift_remove("Order");
        doc2.entities
            .insert("Invoice".into(), Entity::new("Invoice"));
        doc2.enums.shift_remove("Status");

        let diff = diff_schema_summaries(
            &build_schema_summary(&doc1, None, None),
            &build_schema_summary(&doc2, None, None),
        );
        assert!(diff.is_breaking());

        let entity_removed = diff
            .changes
            .iter()
            .find(|c| c.kind == "entity-removed")
            .expect("entity-removed");
        assert_eq!(entity_removed.entity.as_deref(), Some("Order"));
        assert!(entity_removed.breaking);

        let entity_added = diff
            .changes
            .iter()
            .find(|c| c.kind == "entity-added")
            .expect("entity-added");
        assert_eq!(entity_added.entity.as_deref(), Some("Invoice"));
        assert!(!entity_added.breaking);

        let enum_removed = diff
            .changes
            .iter()
            .find(|c| c.kind == "enum-removed")
            .expect("enum-removed");
        assert_eq!(enum_removed.entity.as_deref(), Some("Status"));
        assert!(enum_removed.breaking);
    }

    #[test]
    fn test_diff_duplicate_rules_multiset() {
        let mut doc1 = sample_doc();
        let rule_a = Rule {
            expression: RuleExpression::Expr("User.id != null".into()),
            modifier: RuleModifier::Strict,
            message: None,
            raw_expr: Some("User.id != null".into()),
        };
        doc1.rules = vec![rule_a.clone(), rule_a.clone()];

        let mut doc2 = sample_doc();
        doc2.rules = vec![rule_a];

        let sum1 = build_schema_summary(&doc1, None, None);
        let sum2 = build_schema_summary(&doc2, None, None);

        let removal_diff = diff_schema_summaries(&sum1, &sum2);
        assert_eq!(removal_diff.changes.len(), 1);
        assert_eq!(removal_diff.changes[0].kind, "rule-removed");
        assert!(removal_diff.changes[0].breaking);

        let add_diff = diff_schema_summaries(&sum2, &sum1);
        assert_eq!(add_diff.changes.len(), 1);
        assert_eq!(add_diff.changes[0].kind, "rule-added");
        assert!(!add_diff.changes[0].breaking);
    }

    #[test]
    fn test_diff_derived_precedence_and_compute_edits() {
        use crate::expr::parse_expr;
        use crate::model::ComputeBranch;

        let mut doc1 = DdlDocument::new("calc");
        let mut e1 = Entity::new("Item");
        e1.fields.insert(
            "total".into(),
            Field::new("total", TypeExpr::Primitive(PrimitiveType::Float(None)))
                .with_decorators(vec![Decorator::Derived(parse_expr("(a + b) * c").unwrap())]),
        );
        e1.fields.insert(
            "tier".into(),
            Field::new("tier", TypeExpr::Primitive(PrimitiveType::String(None))).with_decorators(
                vec![Decorator::Compute(vec![
                    ComputeBranch {
                        when: Some(parse_expr("total > 100").unwrap()),
                        value: parse_expr("'gold'").unwrap(),
                    },
                    ComputeBranch {
                        when: None,
                        value: parse_expr("'std'").unwrap(),
                    },
                ])],
            ),
        );
        doc1.entities.insert("Item".into(), e1);

        let mut doc2 = doc1.clone();
        doc2.entities["Item"].fields["total"].decorators =
            vec![Decorator::Derived(parse_expr("a + b * c").unwrap())];
        doc2.entities["Item"].fields["tier"].decorators = vec![Decorator::Compute(vec![
            ComputeBranch {
                when: Some(parse_expr("total > 200").unwrap()),
                value: parse_expr("'platinum'").unwrap(),
            },
            ComputeBranch {
                when: None,
                value: parse_expr("'std'").unwrap(),
            },
        ])];

        let diff = diff_schema_summaries(
            &build_schema_summary(&doc1, None, None),
            &build_schema_summary(&doc2, None, None),
        );
        assert_eq!(diff.changes.len(), 2);
        assert!(diff
            .changes
            .iter()
            .all(|c| c.kind == "field-decorators-changed" && !c.breaking));
    }

    #[test]
    fn test_format_deps_mermaid_escapes_quotes() {
        let g = DependencyGraph {
            nodes: vec!["A".into(), "B".into()],
            edges: vec![DepEdge {
                from: "A".into(),
                to: "B".into(),
                field: r#"ref"x"#.into(),
                kind: EdgeKind::Reference,
            }],
            cycles: vec![],
        };
        let mmd = format_deps_mermaid(&g);
        assert!(mmd.contains(r#"A -->|"ref\"x (reference)"| B"#));
    }

    #[test]
    fn test_format_deps_mermaid_sanitizes_node_ids() {
        let g = DependencyGraph {
            nodes: vec!["Order-Item".into(), "User Profile".into()],
            edges: vec![DepEdge {
                from: "Order-Item".into(),
                to: "User Profile".into(),
                field: "owner".into(),
                kind: EdgeKind::Reference,
            }],
            cycles: vec![],
        };
        let mmd = format_deps_mermaid(&g);
        assert!(mmd.contains("  Order_Item[\"Order-Item\"]\n"));
        assert!(mmd.contains("  User_Profile[\"User Profile\"]\n"));
        assert!(mmd.contains("  Order_Item -->|\"owner (reference)\"| User_Profile\n"));
    }
}
