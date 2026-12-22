//! Repair of rows that `@strict` rules keep rejecting.
//!
//! Drawing a whole row again finds a valid one quickly while most rows are valid. It does not
//! when a rule ties several draws together (`Task.assignee.org == Task.project.org` among many
//! organizations). After some whole rows, only the fields that the violated rule reads are
//! changed, those that no other rule relies on first. A reference moves to one of the parents
//! for which the rule holds, with the chances that a draw gives them; other fields are drawn
//! again. Everything computed from a changed field follows, because the row is generated anew
//! from the same random streams except for those of the changed fields.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use indexmap::IndexMap;
use rand::Rng;

use datjit_core::expr::collect_field_paths;
use datjit_core::model::decorator::{BinaryOp, Decorator, Expression, FieldPath};
use datjit_core::model::entity::{Entity, Field};
use datjit_core::model::rule::{RuleExpression, RuleModifier};
use datjit_core::types::ReferenceType;
use datjit_core::validate::null_cause;
use datjit_core::value::Value;

use crate::constraint::{holds, CompiledRule, Culprit, Row};
use crate::context::GenerationContext;
use crate::distribution::WeightedIndex;
use crate::expr_eval::{evaluate_expr, is_truthy, resolve_field_path, EvalEnv};
use crate::keys::ListedParents;
use crate::passes::coverage::{shuffle, Coverage};
use crate::passes::evaluate::is_set_from_siblings;
use crate::passes::lookup::{lookup_key, ref_target, underlying_reference};
use crate::passes::order::sibling_reads;
use crate::rng::SeededRng;
use crate::work::Work;

/// Repairs after which a row is drawn from scratch again.
const MAX_REPAIRS: usize = 100;
/// Repairs in a row that spare the same kinds of fields, see [`Repair::adjust`].
const PATIENCE: usize = 5;
/// Parents to draw from a longer list for one reference in one repair.
const MAX_CANDIDATES: usize = 256;
/// Parents that may be looked at to list the fitting ones, before draws have cost as much.
const FREE_SCANS: usize = 20_000;
/// Positions to keep in lists of fitting parents.
const MAX_LISTED: usize = 4_000_000;

/// Key of the stream shared by coherence groups and `@from` fields.
const COHERENCE: &str = "\0coherence";

/// The random streams that one attempt at a row draws from.
#[derive(Debug, Clone)]
pub struct RowStreams {
    base: SeededRng,
    redrawn: HashMap<String, SeededRng>,
    chosen: HashMap<String, Value>,
    /// Which of the parents that the plan of a field offers one after the other the row gets.
    offers: HashMap<String, usize>,
}

impl RowStreams {
    pub fn new(base: SeededRng) -> Self {
        Self {
            base,
            redrawn: HashMap::new(),
            chosen: HashMap::new(),
            offers: HashMap::new(),
        }
    }

    /// The parent of the streams of whatever belongs to the row as a whole.
    pub fn row(&self) -> &SeededRng {
        &self.base
    }

    /// The parent of the streams of the field `name`.
    pub fn field(&self, name: &str) -> &SeededRng {
        self.redrawn.get(name).unwrap_or(&self.base)
    }

    /// The parent of the stream of coherence groups.
    pub fn coherence(&self) -> &SeededRng {
        self.field(COHERENCE)
    }

    /// The reference to use for `name` whatever is drawn for it.
    pub fn chosen(&self, name: &str) -> Option<&Value> {
        self.chosen.get(name)
    }

    /// The offer of the plan for `name` that the row gets, for [`Coverage::assign`].
    pub fn offer(&self, name: &str) -> usize {
        self.offers.get(name).copied().unwrap_or(0)
    }

    fn turn_down(&mut self, name: &str, coverage: &mut Coverage, rejected: Rejected<'_, '_>) {
        if let Some(offer) = coverage.turn_down(name, self.offer(name), rejected) {
            self.offers.insert(name.to_string(), offer);
        }
    }

    fn redraw(&mut self, name: &str, rng: &SeededRng) {
        self.chosen.remove(name);
        self.redrawn.insert(name.to_string(), rng.clone());
    }
}

/// The rejected row, and why it was.
#[derive(Clone, Copy)]
pub struct Rejected<'r, 'c> {
    pub row: &'r Row,
    pub culprit: &'r Culprit,
    /// Whether the row cannot be emitted, however many follow.
    pub for_good: bool,
    /// The number of attempts if none could be emitted, and 0 otherwise.
    pub misses: usize,
    pub ctx: &'r GenerationContext<'c>,
}

/// What a rule reads from the row it is checked on.
#[derive(Default)]
struct RuleReads {
    is_strict: bool,
    /// Paths of the rule, starting at a field of the row.
    paths: Vec<Vec<String>>,
    /// Whether the rule gives the same result for the same values of `paths`.
    is_pure: bool,
    /// The drawn fields behind them. `true` if the rule reads the field itself and nothing that
    /// is computed from it.
    drawn: Vec<(usize, bool)>,
}

/// Rows of the target of a reference, by the value that a path has when it starts there.
#[derive(Default)]
struct ParentIndex {
    rows_seen: usize,
    rows: HashMap<String, Parents>,
    /// The kinds of the values, except null.
    kinds: HashSet<String>,
}

/// Some rows of the target of a reference, by position.
type Parents = Rc<Vec<usize>>;

/// What a list of fitting parents depends on: the reference, the rule, and what the rule reads
/// besides the parent.
type FittingKey = (usize, usize, Vec<String>);

/// Repair of the rows of one entity.
pub struct Repair<'e> {
    entity: &'e Entity,
    rules: &'e [CompiledRule<'e>],
    /// By position in `rules`; `None` for rules that never reject a row here.
    reads: Vec<Option<RuleReads>>,
    /// Fields that decide whether the rules hold, if others can be left out.
    decisive: Option<HashSet<usize>>,
    is_drawn: Vec<bool>,
    index: HashMap<(usize, Vec<String>), ParentIndex>,
    /// The parents that `@values` leaves for a reference, by field name.
    listed: &'e IndexMap<String, ListedParents>,
    /// All parents that a reference may have, by field.
    allowed: HashMap<usize, Parents>,
    fitting: HashMap<FittingKey, Parents>,
    /// Length of the lists in `fitting`.
    listed_positions: usize,
    /// Parents that draws have looked at, less those looked at for `fitting`.
    scans_left: usize,
}

impl<'e> Repair<'e> {
    /// `is_fixed` tells the fields whose value does not depend on the draws of the row.
    pub fn new(
        entity: &'e Entity,
        rules: &'e [CompiledRule<'e>],
        listed: &'e IndexMap<String, ListedParents>,
        is_fixed: impl Fn(&Field) -> bool,
    ) -> Self {
        let is_drawn: Vec<bool> = entity
            .fields
            .values()
            .map(|field| {
                !(is_set_from_siblings(field)
                    || field.is_auto()
                    || field.inverse_field.is_some()
                    || field.discriminator_for.is_some()
                    || is_fixed(field))
            })
            .collect();
        let mut repair = Self {
            entity,
            rules,
            reads: Vec::new(),
            decisive: None,
            is_drawn,
            index: HashMap::new(),
            listed,
            allowed: HashMap::new(),
            fitting: HashMap::new(),
            listed_positions: 0,
            scans_left: FREE_SCANS,
        };
        repair.reads = rules.iter().map(|rule| repair.rule_reads(rule)).collect();
        repair.decisive = Some(repair.decisive_fields())
            .filter(|fields| !fields.is_empty())
            .filter(|fields| {
                let others = entity.fields.values().enumerate();
                others
                    .into_iter()
                    .any(|(idx, field)| field.inverse_field.is_none() && !fields.contains(&idx))
            });
        repair
    }

    /// The fields to generate for checking the rules before the rest of the row, unless that is
    /// all of them.
    pub fn decisive(&self) -> Option<&HashSet<usize>> {
        self.decisive.as_ref()
    }

    fn rule_reads(&self, rule: &CompiledRule<'_>) -> Option<RuleReads> {
        if matches!(rule.rule.modifier, RuleModifier::Warn)
            || !rule.target_entities.contains(&self.entity.name)
        {
            return None;
        }
        let mut reads = RuleReads {
            is_strict: matches!(rule.rule.modifier, RuleModifier::Strict),
            ..RuleReads::default()
        };
        let paths = match (&rule.rule.expression, &rule.parsed) {
            (RuleExpression::UniqueComposite(paths), _) => paths.clone(),
            (_, Some(Ok(condition))) => collect_field_paths(condition),
            _ => return None,
        };
        reads.paths = paths
            .iter()
            .filter_map(|path| self.own_path(path))
            .collect();
        let is_unique = matches!(rule.rule.expression, RuleExpression::UniqueComposite(_));
        reads.is_pure = !is_unique && reads.paths.len() == paths.len();
        let direct: HashSet<&str> = reads.paths.iter().map(|path| path[0].as_str()).collect();
        reads.drawn = self.drawn_behind(reads.paths.iter().map(|path| path[0].as_str()));
        for (idx, is_direct) in &mut reads.drawn {
            let name = self.entity.fields[*idx].name.as_str();
            let mut others = direct.iter().filter(|other| **other != name);
            *is_direct = *is_direct
                && !others.any(|&other| {
                    let sources = self.sources(std::iter::once(other));
                    sources.iter().any(|(source, _)| source == idx)
                });
        }
        Some(reads)
    }

    /// The segments of `path` from a field of the row on, if it starts at one.
    fn own_path(&self, path: &FieldPath) -> Option<Vec<String>> {
        let segments = match path.segments.as_slice() {
            [first, rest @ ..] if *first == self.entity.name && !rest.is_empty() => rest,
            all => all,
        };
        let first = segments.first()?;
        self.entity
            .fields
            .contains_key(first)
            .then(|| segments.to_vec())
    }

    /// The drawn fields that decide the values of the fields `names`.
    fn drawn_behind<'n>(&self, names: impl Iterator<Item = &'n str>) -> Vec<(usize, bool)> {
        let mut found = Vec::new();
        for (idx, is_direct) in self.sources(names) {
            if self.is_drawn[idx] {
                found.push((idx, is_direct));
            }
        }
        found
    }

    /// The fields `names` and all siblings that their values depend on.
    fn sources<'n>(&self, names: impl Iterator<Item = &'n str>) -> Vec<(usize, bool)> {
        let mut found: Vec<(usize, bool)> = Vec::new();
        let mut pending: Vec<(usize, bool)> = names
            .filter_map(|name| Some((self.entity.fields.get_index_of(name)?, true)))
            .collect();
        pending.reverse();
        while let Some((idx, is_direct)) = pending.pop() {
            if found.iter().any(|(known, _)| *known == idx) {
                continue;
            }
            found.push((idx, is_direct));
            let field = &self.entity.fields[idx];
            let siblings = sibling_reads(self.entity, field)
                .into_iter()
                .chain(field.discriminator_for.as_deref())
                .filter_map(|name| self.entity.fields.get_index_of(name));
            pending.extend(siblings.map(|sibling| (sibling, false)));
            // A null may be filled in because another field has a value.
            let fields = self.entity.fields.values().enumerate();
            let requiring = fields.filter(|(_, other)| {
                other.decorators.iter().any(|d| match d {
                    Decorator::DependentRequired(names) => names.contains(&field.name),
                    _ => false,
                })
            });
            pending.extend(requiring.map(|(other, _)| (other, false)));
        }
        found
    }

    fn decisive_fields(&self) -> HashSet<usize> {
        let strict = self.reads.iter().flatten().filter(|reads| reads.is_strict);
        let paths = strict.flat_map(|reads| &reads.paths);
        let sources = self.sources(paths.map(|path| path[0].as_str()));
        sources.into_iter().map(|(idx, _)| idx).collect()
    }

    /// Change `streams` to those of `rng`. What the row was rejected for turns down the parents
    /// that plans offered, if they had to do with it.
    pub fn redraw_row(
        &self,
        streams: &mut RowStreams,
        rejected: Rejected<'_, '_>,
        coverage: &mut Coverage,
        rng: &SeededRng,
    ) {
        *streams = RowStreams {
            offers: std::mem::take(&mut streams.offers),
            ..RowStreams::new(rng.clone())
        };
        for (idx, _) in self.drawn(rejected.culprit) {
            streams.turn_down(self.name(idx), coverage, rejected);
        }
    }

    /// Change `streams` so that the row they gave may be accepted, drawing from `rng`, after
    /// `repairs` other changes.
    ///
    /// Fields that other rules rely on, references that follow a plan and the other rules on a
    /// reference are spared if something else can change. Sparing them can lead in a circle,
    /// though, so what is spared alternates with the number of the repair, whatever happened
    /// before.
    pub fn adjust(
        &mut self,
        streams: &mut RowStreams,
        rejected: Rejected<'_, '_>,
        repairs: usize,
        coverage: &mut Coverage,
        rng: &SeededRng,
    ) {
        let drawn = self.drawn(rejected.culprit);
        if drawn.is_empty() || (repairs + 1).is_multiple_of(MAX_REPAIRS) {
            self.redraw_row(streams, rejected, coverage, rng);
            return;
        }

        let mut choice = rng.substream("repair");
        let relied_on = self.relied_on(rejected.row, rejected.ctx);
        // Fields that other rules rely on and references with a plan come last, at first.
        let first = (repairs / PATIENCE) % 3;
        let mut order = drawn.clone();
        shuffle(&mut order, &mut choice);
        order.sort_by_key(|(idx, _)| match coverage.is_steered(self.name(*idx)) {
            true => 2,
            false => first.max(usize::from(relied_on.contains(idx))),
        });
        for (idx, is_direct) in order {
            let name = self.name(idx);
            match rejected.culprit {
                Culprit::Rule(rule) if is_direct && self.is_reference(idx) => {
                    let found =
                        self.find_parent(idx, *rule, rejected, coverage, first == 2, &mut choice);
                    if let Some(parent) = found {
                        streams.turn_down(name, coverage, rejected);
                        streams.chosen.insert(name.to_string(), parent);
                        return;
                    }
                    // No parent fits as things are, but a null might.
                    if null_cause(&self.entity.fields[idx]).is_some() {
                        self.redraw(idx, streams, rejected, coverage, rng);
                    }
                }
                _ => {
                    self.redraw(idx, streams, rejected, coverage, rng);
                    return;
                }
            }
        }

        // No single change is known to help.
        for (idx, _) in drawn {
            self.redraw(idx, streams, rejected, coverage, rng);
        }
    }

    /// The drawn fields behind what a row was rejected for.
    fn drawn(&self, culprit: &Culprit) -> Vec<(usize, bool)> {
        match culprit {
            Culprit::Rule(idx) => match &self.reads[*idx] {
                Some(reads) => reads.drawn.clone(),
                None => Vec::new(),
            },
            Culprit::Field(name) | Culprit::Window(name) => {
                self.drawn_behind(std::iter::once(name.as_str()))
            }
        }
    }

    fn name(&self, idx: usize) -> &'e str {
        self.entity.fields[idx].name.as_str()
    }

    fn redraw(
        &self,
        idx: usize,
        streams: &mut RowStreams,
        rejected: Rejected<'_, '_>,
        coverage: &mut Coverage,
        rng: &SeededRng,
    ) {
        let name = self.name(idx);
        streams.redraw(name, rng);
        streams.turn_down(name, coverage, rejected);
        let is_source = self.entity.fields.values().any(|field| {
            field.decorators.iter().any(|d| match d {
                Decorator::From(sources) => {
                    field.name == name || sources.iter().any(|source| source == name)
                }
                _ => false,
            })
        });
        let mut groups = self.entity.coherence_groups.values();
        if is_source || groups.any(|members| members.iter().any(|member| member == name)) {
            streams.redraw(COHERENCE, rng);
        }
    }

    /// The drawn fields behind the `@strict` rules that `row` satisfies.
    fn relied_on(&self, row: &Row, ctx: &GenerationContext<'_>) -> HashSet<usize> {
        let mut fields = HashSet::new();
        for (rule, reads) in self.rules.iter().zip(&self.reads) {
            let Some(reads) = reads.as_ref().filter(|reads| reads.is_strict) else {
                continue;
            };
            if holds(rule, &self.entity.name, row, ctx) {
                fields.extend(reads.drawn.iter().map(|(idx, _)| *idx));
            }
        }
        fields
    }

    /// Whether the field refers to a single row of a known entity. The rows that `@values` lists
    /// for a reference to the entity itself may not exist yet, so those are drawn.
    fn is_reference(&self, idx: usize) -> bool {
        let field = &self.entity.fields[idx];
        let has_values = || {
            let mut decorators = field.decorators.iter();
            decorators.any(|d| matches!(d, Decorator::Values(_)))
        };
        matches!(
            underlying_reference(&field.type_expr),
            Some(ReferenceType::BelongsTo { .. } | ReferenceType::SelfRef { .. })
        ) && (self.listed.contains_key(&field.name) || !has_values())
    }

    /// The parents that the reference at `idx` may have as far as its own decorators go.
    fn allowed(&mut self, idx: usize, parents: usize) -> Parents {
        let name = &self.entity.fields[idx].name;
        let allowed = self.allowed.entry(idx).or_default();
        match self.listed.get(name) {
            Some(listed) if allowed.is_empty() => {
                Rc::make_mut(allowed).extend(listed.keys());
            }
            Some(_) => {}
            // A reference to the entity itself gets more of them with every row.
            None if allowed.len() < parents => {
                let known = allowed.len();
                Rc::make_mut(allowed).extend(known..parents);
            }
            None => {}
        }
        allowed.clone()
    }

    /// A parent for the reference at `idx` with which `rule` holds on `row` and, unless it
    /// `may_violate` them, all the rules that hold now: one that waits for a row in the plan for
    /// the reference, or if it may leave that, any other. Among those, each has the chance that a
    /// draw of the field gives it.
    fn find_parent(
        &mut self,
        idx: usize,
        rule: usize,
        rejected: Rejected<'_, '_>,
        coverage: &Coverage,
        may_violate: bool,
        rng: &mut SeededRng,
    ) -> Option<Value> {
        let Rejected { row, ctx, .. } = rejected;
        let field = &self.entity.fields[idx];
        let name = field.name.as_str();
        let entity = self.entity.name.as_str();
        let (target, join_col) = ref_target(self.entity, name)?;
        let parents = ctx.entity_rows(&target);
        let parent_at = |position: usize| {
            let cell = ctx.resolve_ref_cell(&target, &parents[position], join_col.as_deref());
            Value::Ref(target.clone(), Box::new(cell))
        };

        let rules = self.rules;
        let is_kept = |other: &usize| {
            let reads = self.reads[*other].as_ref();
            let reads = reads.filter(|reads| reads.is_strict && reads.drawn.contains(&(idx, true)));
            *other != rule
                && !may_violate
                && reads.is_some()
                && holds(&rules[*other], entity, row, ctx)
        };
        let kept = (0..rules.len()).filter(is_kept);
        let wanted: Vec<usize> = std::iter::once(rule).chain(kept).collect();

        // Every parent that fits is in each of these lists.
        let equal = self.equal_parents(idx, rule, rejected, parents.len(), &parent_at);
        let equal = equal.unwrap_or_else(|| self.allowed(idx, parents.len()));
        let key = self.fitting_key(idx, rule, &target, row, ctx);
        let known = key.as_ref().and_then(|key| self.fitting.get(key)).cloned();
        let mut may_scan = known.is_none();
        let mut candidates = known.unwrap_or_else(|| equal.clone());
        for &other in &wanted[1..] {
            let equal = self.equal_parents(idx, other, rejected, parents.len(), &parent_at);
            if let Some(equal) = equal.filter(|equal| equal.len() < candidates.len()) {
                candidates = equal;
            }
        }

        let is_steered = coverage.is_steered(name);
        let may_leave = coverage.may_leave(name, rejected.misses);
        for only_waiting in [true, false] {
            if only_waiting && !is_steered || !only_waiting && !may_leave {
                continue;
            }
            let mut trial = row.clone();
            let mut holds_with = |parent: &Value, rule: usize| {
                trial.insert(name.to_string(), parent.clone());
                holds(&rules[rule], entity, &trial, ctx)
            };
            loop {
                let mut fits = |parent: &Value| {
                    (!only_waiting || coverage.is_waiting(name, parent))
                        && (!field.is_unique() || ctx.is_unused(entity, name, parent))
                        && wanted.iter().all(|&rule| holds_with(parent, rule))
                };
                let waiting = coverage.waiting(name);
                let found = if only_waiting && waiting.len() < candidates.len() {
                    let at = |at: usize| waiting.clone().nth(at).cloned().unwrap_or(Value::Null);
                    pick(waiting.len(), at, None, &mut fits, &ctx.work, rng)
                } else {
                    let at = |at: usize| parent_at(candidates[at]);
                    let weights = self.listed.get(name).filter(|_| !is_steered);
                    let weights = weights.map(|listed| candidates.iter().map(|at| listed[at]));
                    let weights = weights.map(Iterator::collect);
                    pick(candidates.len(), at, weights, &mut fits, &ctx.work, rng)
                };
                if found.is_some() {
                    return found;
                }
                let Some(key) = key.as_ref().filter(|_| may_scan) else {
                    break;
                };
                if candidates.len() <= MAX_CANDIDATES {
                    break;
                }
                self.scans_left += MAX_CANDIDATES;
                if self.scans_left < equal.len() {
                    break;
                }
                self.scans_left -= equal.len();
                let positions = equal.iter().copied();
                let fitting = positions
                    .filter(|&position| ctx.work.add(1) && holds_with(&parent_at(position), rule));
                candidates = Rc::new(fitting.collect());
                self.remember(key.clone(), candidates.clone());
                may_scan = false;
            }
        }
        None
    }

    /// The key of the list of parents for which `rule` holds on `row`, if a later row can have
    /// the same list.
    fn fitting_key(
        &self,
        idx: usize,
        rule: usize,
        target: &str,
        row: &Row,
        ctx: &GenerationContext<'_>,
    ) -> Option<FittingKey> {
        let reads = self.reads[rule].as_ref()?;
        if !reads.is_pure || target == self.entity.name {
            return None;
        }
        let name = self.entity.fields[idx].name.as_str();
        let env = ctx.eval_env(Some(self.entity.name.as_str()), row);
        let others = reads.paths.iter().filter(|path| path[0] != name);
        let values = others.map(|segments| {
            let segments = segments.clone();
            lookup_key(&resolve_field_path(&FieldPath { segments }, &env))
        });
        Some((idx, rule, values.collect()))
    }

    fn remember(&mut self, key: FittingKey, fitting: Parents) {
        if self.listed_positions > MAX_LISTED {
            self.fitting.clear();
            self.listed_positions = 0;
        }
        self.listed_positions += fitting.len();
        self.fitting.insert(key, fitting);
    }

    /// The parents with which `rule` can hold on the row, as far as something it demands to be
    /// equal tells: the shortest such list, or `None` if there is no usable one.
    fn equal_parents(
        &mut self,
        idx: usize,
        rule: usize,
        rejected: Rejected<'_, '_>,
        parents: usize,
        parent_at: &impl Fn(usize) -> Value,
    ) -> Option<Parents> {
        let Rejected { row, ctx, .. } = rejected;
        let name = self.entity.fields[idx].name.as_str();
        let entity = Some(self.entity.name.as_str());
        let Some(Ok(condition)) = &self.rules[rule].parsed else {
            return None;
        };
        let mut equalities = Vec::new();
        self.demands(condition, name, &ctx.eval_env(entity, row), &mut equalities);

        let mut found: Option<Parents> = None;
        for (segments, value) in equalities {
            let index = self.index.entry((idx, segments.clone())).or_default();
            let path = FieldPath { segments };
            ctx.work.add(parents.saturating_sub(index.rows_seen));
            let mut start = Row::new();
            for position in index.rows_seen..parents {
                let listed = self.listed.get(name);
                if listed.is_some_and(|listed| !listed.contains_key(&position)) {
                    continue;
                }
                start.insert(name.to_string(), parent_at(position));
                let key = lookup_key(&resolve_field_path(&path, &ctx.eval_env(entity, &start)));
                index.kinds.extend(kind(&key).map(str::to_string));
                let rows = index.rows.entry(key).or_default();
                Rc::make_mut(rows).push(position);
            }
            index.rows_seen = parents;
            let key = lookup_key(&value);
            // Values of different kinds, and decimals, can be equal although their keys differ.
            let is_exact =
                kind(&key).is_none_or(|own| own != "D" && index.kinds.iter().all(|k| k == own));
            if is_exact {
                let equal = index.rows.get(&key).cloned().unwrap_or_default();
                if found.as_ref().is_none_or(|found| equal.len() < found.len()) {
                    found = Some(equal);
                }
            }
        }
        found
    }

    /// Collect the paths through the reference `name` that have to equal a value for `condition`
    /// to hold on the row of `env`, whatever parent the row has, with that value.
    fn demands(
        &self,
        condition: &Expression,
        name: &str,
        env: &EvalEnv<'_>,
        out: &mut Vec<(Vec<String>, Value)>,
    ) {
        let Expression::BinaryOp { op, left, right } = condition else {
            return;
        };
        let through = |path: &FieldPath| self.own_path(path).filter(|path| path[0] == name);
        let is_apart = |side: &Expression| {
            let paths = collect_field_paths(side);
            !paths.iter().any(|path| through(path).is_some())
        };
        for (side, other) in [(left, right), (right, left)] {
            match (op, side.as_ref()) {
                (BinaryOp::And, side) => self.demands(side, name, env, out),
                (BinaryOp::Or, side) if is_apart(other) => {
                    if !evaluate_expr(other, env).is_ok_and(|value| is_truthy(&value)) {
                        self.demands(side, name, env, out);
                    }
                }
                (BinaryOp::Eq, Expression::FieldRef(path)) if is_apart(other) => {
                    out.extend(through(path).zip(evaluate_expr(other, env).ok()));
                }
                _ => {}
            }
        }
    }
}

/// The part of a [`lookup_key`] that tells the kind of the value, unless it is null.
fn kind(key: &str) -> Option<&str> {
    key.split_once(':').map(|(kind, _)| kind)
}

/// One of `len` values that `fits`, with the chance that its weight gives it among those. Tries
/// all of them if there are few, and [`MAX_CANDIDATES`] otherwise.
fn pick(
    len: usize,
    value_at: impl Fn(usize) -> Value,
    mut weights: Option<Vec<f64>>,
    fits: &mut impl FnMut(&Value) -> bool,
    work: &Work,
    rng: &mut SeededRng,
) -> Option<Value> {
    let mut left: Vec<usize> = Vec::new();
    if len <= MAX_CANDIDATES {
        left.extend(0..len);
    }
    for _ in 0..len.min(MAX_CANDIDATES) {
        let at = match &mut weights {
            Some(weights) => {
                work.add(len);
                let positive = weights.iter().copied().enumerate();
                let at = WeightedIndex::new(positive, len).sample(rng);
                if std::mem::take(&mut weights[at]) == 0.0 {
                    return None;
                }
                at
            }
            None if left.is_empty() => rng.gen_range(0..len),
            None => left.swap_remove(rng.gen_range(0..left.len())),
        };
        if !work.add(1) {
            return None;
        }
        let value = value_at(at);
        if fits(&value) {
            return Some(value);
        }
    }
    None
}
