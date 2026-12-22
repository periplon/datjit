//! Steered single belongs-to references: `@coverage` / `@coverage(all)`, which refers to every
//! target row at least once, and `@count(lo..hi)` on the reverse collection of the target.
//!
//! The target indices are Fisher-Yates shuffled once per entity with
//! `ent_rng.substream("coverage:{field}")`. The i-th emitted row whose reference is non-null
//! takes `targets[perm[i % M]]` (a bijection when there are M such rows, a surjection when
//! there are more). The parent is chosen while the row is generated, before anything that
//! depends on it, and nulls are left untouched.
//!
//! A row that is turned down for something computed from the reference is offered the next
//! parent of the list, whatever the reason, until it is accepted or its patience ends and it
//! takes any parent. The parent it ends up with loses its place in the list; those that it was
//! offered in vain get random places among the ones that wait for the next rows.
//!
//! With `@count`, a list as long as the entity has rows names every target `lo` times and then
//! random targets that are still below `hi`, drawn from
//! `ent_rng.substream("count:{Target}.{collection}")`. It is handed out in the same way.
//! Self-references cannot be steered, because their targets do not exist yet.
//!
//! A `@unique` reference to many parents of which more than half are needed gets a shuffled list
//! of them as well, from `ent_rng.substream("unique:{field}")`: random draws would hardly ever
//! hit the last free ones.
//!
//! Consumes zero RNG draws for entities without any of these.

use std::collections::HashMap;

use indexmap::IndexMap;
use rand::Rng;

use datjit_core::model::decorator::Decorator;
use datjit_core::model::entity::{Entity, Field};
use datjit_core::types::ReferenceType;
use datjit_core::value::Value;

use crate::context::GenerationContext;
use crate::keys::ListedParents;
use crate::passes::deferred::Collection;
use crate::passes::lookup::{lookup_key, ref_target, underlying_reference};
use crate::repair::Rejected;
use crate::rng::SeededRng;
use crate::work::Work;

/// Report whether `field` selects `@coverage` / `@coverage(all)`.
pub fn is_coverage_all(field: &Field) -> bool {
    field.decorators.iter().any(|d| match d {
        Decorator::Coverage { mode } => mode.is_empty() || mode == "all",
        Decorator::Custom { name, raw_args } if name == "coverage" => {
            raw_args.is_empty() || raw_args[0] == "all"
        }
        _ => false,
    })
}

/// Rows that may turn down a parent of `@coverage` before it is given up.
const MAX_REJECTIONS: usize = 50;

/// Rejections after which a row leaves the plan of `@coverage`.
const COVERAGE_PATIENCE: usize = 100;

/// Rejections after which the first row leaves the plan of `@count`, whose every slip can put two
/// parents out of their range.
const COUNT_PATIENCE: usize = 600;

/// The offer to a row that takes any parent.
const ANY_PARENT: usize = usize::MAX;

/// Parents up to which random draws find the last one that a `@unique` reference can take.
const MANY_PARENTS: usize = 256;

/// What the plan for a reference is for, which decides about parents that no row takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    /// Every parent gets a row: one that too many rows turned down is given up.
    Cover,
    /// Every parent gets a number of rows, which is checked when the collection is filled.
    Count,
    /// No parent gets two rows. Only the parents of the plan are free, so no row leaves it.
    Unique,
}

/// A row planned for `parent`.
struct Place {
    parent: Value,
    /// The number of rows that turned it down.
    rejections: usize,
    is_covered: bool,
}

/// The parents to hand out for one steered reference field.
struct CoveredField {
    purpose: Purpose,
    target: String,
    /// One per target row in shuffled order, or one per host row under `@count`.
    places: Vec<Place>,
    /// The first of the places that wait for a row. Starts over at the end.
    next: usize,
    /// How many of `places[next..]` each parent has, by lookup key.
    open: HashMap<String, usize>,
    /// Offers that the current row turned down.
    turned_down: usize,
    /// Orders the places again that a row turned down.
    rng: SeededRng,
    /// Number of parents to cover, and how many of them were.
    targets: usize,
    covered: usize,
    /// Emitted rows with a parent, and those whose parent did not wait for one.
    hosts: usize,
    strays: usize,
}

impl CoveredField {
    fn new(purpose: Purpose, target: &str, parents: Vec<Value>, rng: &SeededRng) -> Self {
        let mut field = Self {
            purpose,
            target: target.to_string(),
            targets: parents.len(),
            places: parents
                .into_iter()
                .map(|parent| Place {
                    parent,
                    rejections: 0,
                    is_covered: false,
                })
                .collect(),
            next: 0,
            open: HashMap::new(),
            turned_down: 0,
            rng: rng.substream("again"),
            covered: 0,
            hosts: 0,
            strays: 0,
        };
        field.open_all();
        field
    }

    fn open_all(&mut self) {
        self.open.clear();
        for Place { parent, .. } in &self.places {
            *self.open.entry(lookup_key(parent)).or_insert(0) += 1;
        }
    }

    /// Whether `parent` has a place that waits.
    fn is_open(&self, parent: &Value) -> bool {
        let places = self.open.get(&lookup_key(parent));
        places.is_some_and(|places| *places > 0)
    }

    fn close(&mut self, at: usize) {
        if let Some(places) = self.open.get_mut(&lookup_key(&self.places[at].parent)) {
            *places -= 1;
        }
    }

    /// How often a row may be rejected before it takes any parent.
    fn patience(&self) -> usize {
        match self.purpose {
            Purpose::Cover => COVERAGE_PATIENCE,
            // Once a row had to leave, the plan cannot be met, and others are likely to follow.
            Purpose::Count => COUNT_PATIENCE >> self.strays.min(6),
            Purpose::Unique => usize::MAX,
        }
    }

    /// The place of the parent that is the given `offer` to a row.
    fn place(&self, offer: usize) -> Option<usize> {
        let waiting = self.places.len() - self.next;
        (waiting > 0 && offer != ANY_PARENT).then(|| self.next + offer % waiting)
    }

    /// Record a row that was emitted with `parent`.
    fn commit(&mut self, parent: &Value, work: &Work) {
        let offers = std::mem::take(&mut self.turned_down);
        if !parent.unwrap_ref().is_null() {
            self.hosts += 1;
            if self.is_open(parent) {
                let mut waiting = self.places[self.next..].iter();
                if let Some(offset) = waiting.position(|place| place.parent == *parent) {
                    work.add(offset);
                    self.close(self.next + offset);
                    self.places.swap(self.next, self.next + offset);
                    let covered = &mut self.places[self.next].is_covered;
                    self.covered += usize::from(!std::mem::replace(covered, true));
                    self.next += 1;
                }
            } else {
                self.strays += 1;
            }
        }
        // Left where they are, the parents that most rows turn down would soon be the only ones
        // to be offered.
        let offers = offers.min(self.places.len() - self.next);
        work.add(offers);
        for at in (self.next..self.next + offers).rev() {
            let place = &self.places[at];
            let is_hopeless = place.rejections >= MAX_REJECTIONS && !place.is_covered;
            if is_hopeless && self.purpose == Purpose::Cover {
                self.close(at);
                self.places.swap_remove(at);
            } else {
                let to = self.rng.gen_range(self.next..self.places.len());
                self.places.swap(at, to);
            }
        }
        if self.next >= self.places.len() {
            self.next = 0;
            self.open_all();
        }
    }
}

/// Coverage state of one entity while its rows are generated.
#[derive(Default)]
pub struct Coverage {
    fields: IndexMap<String, CoveredField>,
}

impl Coverage {
    /// Shuffle the parents of every covered field of `entity`, warning about references on
    /// which `@coverage(all)` is not supported, and plan the parents of the `volume` rows for
    /// every reference that a `@count` steers. References with a `@values` list only get the
    /// parents in `listed`. `collections` are those that the rows of `entity` fill.
    pub fn new(
        entity: &Entity,
        volume: usize,
        listed: &IndexMap<String, ListedParents>,
        collections: &[Collection<'_>],
        ent_rng: &SeededRng,
        ctx: &GenerationContext<'_>,
    ) -> Self {
        let mut coverage = Self::default();

        for (fname, field) in &entity.fields {
            if !is_coverage_all(field) {
                continue;
            }
            let unsupported = |what: &str| {
                ctx.warnings.warn(&format!(
                    "@coverage(all) on {}.{} ignored: not supported for {what}",
                    entity.name, fname
                ));
            };
            // Polymorphic references are normalized to a plain column plus a discriminator.
            if field.discriminator.is_some() {
                unsupported("polymorphic references");
                continue;
            }
            let (target, target_field) = match underlying_reference(&field.type_expr) {
                Some(ReferenceType::BelongsTo {
                    target,
                    target_field,
                    ..
                }) if target != "self" && target != &entity.name => {
                    (target.as_str(), target_field.as_deref())
                }
                Some(ReferenceType::BelongsTo { .. } | ReferenceType::SelfRef { .. }) => {
                    unsupported("self-references");
                    continue;
                }
                Some(ReferenceType::HasMany { .. } | ReferenceType::ManyToMany { .. }) => {
                    unsupported("to-many references");
                    continue;
                }
                Some(ReferenceType::Polymorphic { .. }) => {
                    unsupported("polymorphic references");
                    continue;
                }
                None => {
                    unsupported("fields that are not references");
                    continue;
                }
            };

            let target_rows = ctx.entity_rows(target);
            if target_rows.is_empty() {
                continue;
            }

            let mut rng = ent_rng.substream(&format!("coverage:{fname}"));
            let parents = shuffled_parents(target, target_field, listed.get(fname), &mut rng, ctx);
            coverage.fields.insert(
                fname.clone(),
                CoveredField::new(Purpose::Cover, target, parents, &rng),
            );
        }

        for (fname, field) in &entity.fields {
            let is_planned = coverage.is_steered(fname) || field.discriminator.is_some();
            let Some(ReferenceType::BelongsTo {
                target,
                target_field,
                ..
            }) = underlying_reference(&field.type_expr).filter(|_| !is_planned)
            else {
                continue;
            };
            let listed = listed.get(fname);
            let parents = listed.map_or(ctx.entity_rows(target).len(), ListedParents::len);
            let is_close = parents > MANY_PARENTS && volume > parents / 2;
            if !field.is_unique() || !is_close || target == "self" || target == &entity.name {
                continue;
            }
            let mut rng = ent_rng.substream(&format!("unique:{fname}"));
            let parents = shuffled_parents(target, target_field.as_deref(), listed, &mut rng, ctx);
            let plan = CoveredField::new(Purpose::Unique, target, parents, &rng);
            coverage.fields.insert(fname.clone(), plan);
        }
        for collection in collections {
            if collection.owner.name != entity.name {
                coverage.steer_count(collection, volume, listed, ent_rng, ctx);
            }
        }
        coverage
    }

    /// Plan the parents of `volume` rows so that each has a number of them within the `@count`
    /// of `collection`, as far as the volumes allow.
    fn steer_count(
        &mut self,
        collection: &Collection<'_>,
        volume: usize,
        listed: &IndexMap<String, ListedParents>,
        ent_rng: &SeededRng,
        ctx: &GenerationContext<'_>,
    ) {
        let entity = collection.child;
        let owner = collection.owner.name.as_str();
        let owner_rows = ctx.entity_rows(owner);
        let (Some((mut lo, mut hi)), Some(field)) =
            (collection.count(), entity.fields.get(collection.inverse))
        else {
            return;
        };
        let listed = listed.get(collection.inverse);
        let listed: Option<Vec<usize>> = listed.map(|listed| listed.keys().copied().collect());
        let owners = listed.as_ref().map_or(owner_rows.len(), Vec::len);
        if volume == 0 || owners == 0 {
            return;
        }
        if is_coverage_all(field) {
            lo = lo.max(1);
        }
        if field.is_unique() {
            hi = hi.min(1);
        }

        ctx.work.add(volume.saturating_add(owner_rows.len()));
        let mut rng = ent_rng.substream(&format!("count:{owner}.{}", collection.field.name));
        let picks = plan_counts(owners, lo.min(hi), hi, volume, &mut rng);
        let join_col = ref_target(entity, collection.inverse).and_then(|(_, col)| col);
        let parents = picks
            .into_iter()
            .map(|pick| {
                let idx = listed.as_ref().map_or(pick, |listed| listed[pick]);
                let cell = ctx.resolve_ref_cell(owner, &owner_rows[idx], join_col.as_deref());
                Value::Ref(owner.to_string(), Box::new(cell))
            })
            .collect();
        self.fields.insert(
            collection.inverse.to_string(),
            CoveredField::new(Purpose::Count, owner, parents, &rng),
        );
    }

    /// Replace the randomly chosen reference `val` of `fname` by the parent that the plan offers to
    /// a row as the given `offer`, 0 for the first. Nulls (`@null_rate`, optional references) and
    /// fields without a plan pass through, and so does the parent of a row that lost its patience.
    pub fn assign(&self, fname: &str, val: Value, offer: usize) -> Value {
        match self.fields.get(fname) {
            Some(cov) if !val.unwrap_ref().is_null() => match cov.place(offer) {
                Some(place) => cov.places[place].parent.clone(),
                None => val,
            },
            _ => val,
        }
    }

    /// Record that the row turned down the `offer` for `fname`, and return the next one. `None` if
    /// the field has no plan.
    pub fn turn_down(
        &mut self,
        fname: &str,
        offer: usize,
        rejected: Rejected<'_, '_>,
    ) -> Option<usize> {
        let cov = self.fields.get_mut(fname)?;
        // Once per row, whose other fields may be what rules out all parents.
        let waiting = cov.next..cov.places.len();
        if rejected.for_good && offer < waiting.len() {
            let place = &mut cov.places[cov.next + offer];
            place.rejections += usize::from(rejected.row.get(fname) == Some(&place.parent));
        }
        cov.turned_down += 1;
        // The parents that wait may still fit when other fields changed.
        let may_leave = rejected.misses >= cov.patience() && cov.turned_down % 2 == 0;
        Some(if may_leave {
            ANY_PARENT
        } else {
            cov.turned_down
        })
    }

    pub fn is_steered(&self, fname: &str) -> bool {
        self.fields.contains_key(fname)
    }

    /// Whether a row after so many [`misses`](Rejected::misses) may take a parent that its plan does not
    /// offer. One that needs a certain parent only waits for `@count`.
    pub fn may_leave(&self, fname: &str, misses: usize) -> bool {
        self.fields
            .get(fname)
            .is_none_or(|cov| cov.purpose != Purpose::Count || misses >= cov.patience())
    }

    /// The parents that still wait for a row, for a field that [`is_steered`](Self::is_steered).
    pub fn waiting(&self, fname: &str) -> impl ExactSizeIterator<Item = &Value> + Clone {
        let places = self.fields.get(fname).map(|cov| &cov.places[cov.next..]);
        places.unwrap_or_default().iter().map(|place| &place.parent)
    }

    /// Whether `parent` is among the [`waiting`](Self::waiting) ones.
    pub fn is_waiting(&self, fname: &str, parent: &Value) -> bool {
        self.fields
            .get(fname)
            .is_some_and(|cov| cov.is_open(parent))
    }

    /// Record that `row` was emitted, whatever parents it has in the end.
    pub fn commit(&mut self, row: &IndexMap<String, Value>, work: &Work) {
        for (fname, cov) in &mut self.fields {
            cov.commit(row.get(fname).unwrap_or(&Value::Null), work);
        }
    }

    /// Warn about every covered field that had too few rows to reach all its parents.
    pub fn warn_uncovered(&self, entity: &Entity, ctx: &GenerationContext<'_>) {
        for (fname, cov) in &self.fields {
            if cov.purpose != Purpose::Cover || cov.covered >= cov.targets || cov.hosts == 0 {
                continue;
            }
            if cov.hosts >= cov.targets {
                ctx.warnings.warn(&format!(
                    "@coverage(all) on {}.{} covers only {} of {} {} rows: rules reject the other parents",
                    entity.name, fname, cov.covered, cov.targets, cov.target
                ));
            } else {
                ctx.warnings.warn(&format!(
                    "@coverage(all) on {}.{} cannot cover all {} {} rows with only {} non-null host rows",
                    entity.name, fname, cov.targets, cov.target, cov.hosts
                ));
            }
        }
    }
}

/// References to all rows of `target`, or to the `listed` ones, in random order.
fn shuffled_parents(
    target: &str,
    target_field: Option<&str>,
    listed: Option<&ListedParents>,
    rng: &mut SeededRng,
    ctx: &GenerationContext<'_>,
) -> Vec<Value> {
    let rows = ctx.entity_rows(target);
    ctx.work.add(rows.len());
    let mut order: Vec<usize> = match listed {
        Some(listed) => listed.keys().copied().collect(),
        None => (0..rows.len()).collect(),
    };
    shuffle(&mut order, rng);
    let parents = order.into_iter().map(|idx| {
        let cell = ctx.resolve_ref_cell(target, &rows[idx], target_field);
        Value::Ref(target.to_string(), Box::new(cell))
    });
    parents.collect()
}

pub fn shuffle<T>(items: &mut [T], rng: &mut SeededRng) {
    // Fisher-Yates
    for i in (1..items.len()).rev() {
        let j = rng.gen_range(0..=i);
        items.swap(i, j);
    }
}

/// Choose one of `owners` for each of `volume` rows: every owner `lo` times, in random order,
/// then random owners that have fewer than `hi`.
///
/// With too few rows, as many owners as possible get `lo` of them. With too many, the surplus
/// is spread over all owners.
fn plan_counts(
    owners: usize,
    lo: usize,
    hi: usize,
    volume: usize,
    rng: &mut SeededRng,
) -> Vec<usize> {
    let mut order: Vec<usize> = (0..owners).collect();
    shuffle(&mut order, rng);
    let mut picks: Vec<usize> = order
        .iter()
        .flat_map(|&owner| std::iter::repeat_n(owner, lo))
        .take(volume)
        .collect();
    shuffle(&mut picks, rng);

    let mut counts = vec![lo; owners];
    let mut open = if lo < hi { order } else { Vec::new() };
    while picks.len() < volume {
        if open.is_empty() {
            picks.push(rng.gen_range(0..owners));
            continue;
        }
        let at = rng.gen_range(0..open.len());
        let owner = open[at];
        picks.push(owner);
        counts[owner] += 1;
        if counts[owner] >= hi {
            open.swap_remove(at);
        }
    }
    picks
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use datjit_core::model::{DdlDocument, Decorator, Entity, Field};
    use datjit_core::ports::{CollectingWarningSink, FixedClock};
    use datjit_core::types::{PrimitiveType, ReferenceType, TypeExpr};

    use super::*;

    /// Generates `rows` one after another under coverage; returns the covered fields.
    fn apply_coverage(
        entity: &Entity,
        rows: &mut [IndexMap<String, Value>],
        ent_rng: &SeededRng,
        ctx: &GenerationContext<'_>,
    ) -> Vec<String> {
        let mut coverage = Coverage::new(entity, rows.len(), &IndexMap::new(), &[], ent_rng, ctx);
        for row in rows.iter_mut() {
            for (fname, val) in row.iter_mut() {
                *val = coverage.assign(fname, val.clone(), 0);
            }
            coverage.commit(row, &ctx.work);
        }
        coverage.warn_uncovered(entity, ctx);
        coverage.fields.into_keys().collect()
    }

    fn make_row(pairs: Vec<(&str, Value)>) -> IndexMap<String, Value> {
        pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
    }

    #[test]
    fn test_coverage_surjection_preserves_nulls_and_warns_when_short() {
        let mut doc = DdlDocument::new("cov");
        let mut plant = Entity::new("Plant");
        plant.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
                .with_decorators(vec![Decorator::Primary]),
        );
        doc.entities.insert("Plant".into(), plant);

        let mut order = Entity::new("Order");
        order.fields.insert(
            "plant".into(),
            Field::new(
                "plant",
                TypeExpr::Reference(ReferenceType::BelongsTo {
                    target: "Plant".into(),
                    target_field: None,
                    optional: true,
                }),
            )
            .with_decorators(vec![Decorator::Coverage { mode: "all".into() }]),
        );
        doc.entities.insert("Order".into(), order.clone());

        let sink = Arc::new(CollectingWarningSink::new());
        let mut ctx = GenerationContext::new(
            &doc,
            "en-US".into(),
            None,
            None,
            Arc::new(FixedClock::default()),
            sink.clone(),
        );
        ctx.generated.insert(
            "Plant".into(),
            vec![
                make_row(vec![("id", Value::Int(1))]),
                make_row(vec![("id", Value::Int(2))]),
                make_row(vec![("id", Value::Int(3))]),
            ],
        );

        // 4 non-null hosts + 1 null host covering 3 plants -> surjection + null preserved
        let mut rows = vec![
            make_row(vec![(
                "plant",
                Value::Ref("Plant".into(), Box::new(Value::Int(1))),
            )]),
            make_row(vec![("plant", Value::Null)]),
            make_row(vec![(
                "plant",
                Value::Ref("Plant".into(), Box::new(Value::Int(1))),
            )]),
            make_row(vec![(
                "plant",
                Value::Ref("Plant".into(), Box::new(Value::Int(1))),
            )]),
            make_row(vec![(
                "plant",
                Value::Ref("Plant".into(), Box::new(Value::Int(1))),
            )]),
        ];
        let rng = SeededRng::new(7);
        assert_eq!(
            apply_coverage(&order, &mut rows, &rng, &ctx),
            vec!["plant".to_string()]
        );
        assert_eq!(rows[1]["plant"], Value::Null);
        let covered: HashSet<i64> = rows
            .iter()
            .filter_map(|r| r["plant"].unwrap_ref().as_i64())
            .collect();
        assert_eq!(covered, HashSet::from([1, 2, 3]));
        assert!(sink.warnings().is_empty());

        // Only 2 non-null hosts for 3 plants -> emits warning
        let mut short_rows = vec![
            make_row(vec![(
                "plant",
                Value::Ref("Plant".into(), Box::new(Value::Int(1))),
            )]),
            make_row(vec![(
                "plant",
                Value::Ref("Plant".into(), Box::new(Value::Int(1))),
            )]),
        ];
        assert_eq!(
            apply_coverage(&order, &mut short_rows, &rng, &ctx),
            vec!["plant".to_string()]
        );
        assert_eq!(sink.warnings().len(), 1);
        assert!(sink.warnings()[0].contains("cannot cover all 3 Plant rows"));
    }

    #[test]
    fn test_planned_counts_stay_in_range_when_the_volume_allows() {
        let count = |owners, lo, hi, volume| {
            let picks = plan_counts(owners, lo, hi, volume, &mut SeededRng::new(3));
            assert_eq!(picks.len(), volume);
            let mut counts = vec![0usize; owners];
            for owner in picks {
                counts[owner] += 1;
            }
            counts
        };
        for volume in [20, 37, 50] {
            assert!(count(10, 2, 5, volume).iter().all(|n| (2..=5).contains(n)));
        }
        let short = count(10, 3, 5, 13);
        assert_eq!(short.iter().filter(|&&n| n >= 3).count(), 4);
        assert!(count(10, 1, 2, 60).iter().all(|&n| n >= 2));
    }

    #[test]
    fn test_coverage_self_ref_warns_and_skips() {
        let mut doc = DdlDocument::new("self_cov");
        let mut node = Entity::new("Node");
        node.fields.insert(
            "parent".into(),
            Field::new(
                "parent",
                TypeExpr::Reference(ReferenceType::SelfRef {
                    target_field: None,
                    optional: true,
                }),
            )
            .with_decorators(vec![Decorator::Coverage { mode: "all".into() }]),
        );
        doc.entities.insert("Node".into(), node.clone());

        let sink = Arc::new(CollectingWarningSink::new());
        let ctx = GenerationContext::new(
            &doc,
            "en-US".into(),
            None,
            None,
            Arc::new(FixedClock::default()),
            sink.clone(),
        );
        let mut rows = vec![make_row(vec![("parent", Value::Null)])];
        let rng = SeededRng::new(1);
        assert!(apply_coverage(&node, &mut rows, &rng, &ctx).is_empty());
        assert_eq!(sink.warnings().len(), 1);
        assert!(sink.warnings()[0].contains("not supported for self-references"));
    }
}
