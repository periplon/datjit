//! Formal verification of full structural schema diff algebra: reflexivity, exact
//! breaking-change biconditional, additive monotonicity, and exact multiset rule diffing.
//!
//! Models `crates/datjit-core/src/introspect.rs::diff_schema_summaries`: domain, entities,
//! enums, volumes and rules in `diff_schema_summaries` below, and its composition with the
//! `types:` section and with metadata in `diff_summaries_with_types_and_metadata`.
//!
//! Change kinds:
//! - `domain-changed` (breaking)
//! - `entity-removed` (breaking), `entity-added` (non-breaking)
//! - `field-removed` (breaking), `field-added` (non-breaking), `field-type-changed` (breaking),
//!   `field-decorators-changed` (non-breaking)
//! - `enum-removed` (breaking), `enum-added` (non-breaking), `enum-variants-changed`
//!   (single change per differing enum; breaking iff at least one old variant was removed)
//! - `volume-changed` (non-breaking)
//! - `rule-removed` (breaking), `rule-added` (non-breaking) with exact multiset difference
//! - metadata: `version-changed`, `locale-changed`, `entity-meta-changed`, `indexes-changed`,
//!   `enum-weights-changed` (all non-breaking), modelled as one `MetadataChanged` kind
//!
//! Abstractions: names, types, decorators, rules and metadata are opaque `u64` digests, so
//! nothing here covers how `render.rs` turns them into text. A `types:` section is modelled as
//! a `SchemaModel` with entities only, because production runs `diff_entities` on both. The
//! metadata pass receives the old and new digest of every item present on both sides; matching
//! those items by name is not modelled. Changes are emitted in a different order.
//!
//! Proven properties:
//! 1. **Reflexivity**: `schemas_equal(prev, next) ==> changes.len() == 0 && !diff_is_breaking(changes)`.
//! 2. **Full breaking-change biconditional**:
//!    `diff_is_breaking(changes) <==> !is_pure_extension_full(prev, next)`, where
//!    `is_pure_extension_full` holds iff domain matches, all entities and field types are
//!    preserved, all enums and enum variants are preserved, and every rule's multiplicity
//!    is non-decreasing (`mult(prev.rules, r) <= mult(next.rules, r)`).
//! 3. **Exact multiset rule diff laws** (for every rule `r: u64`):
//!    - `count_removed(changes, r) == max(0, mult(prev.rules, r) - mult(next.rules, r))`
//!    - `count_added(changes, r) == max(0, mult(next.rules, r) - mult(prev.rules, r))`
//!    - **Conservation**: `count_added - count_removed == mult(next.rules, r) - mult(prev.rules, r)`
//!    - **Mutual exclusion**: `!(count_removed(changes, r) > 0 && count_added(changes, r) > 0)`
//! 4. **Composition**: with types and metadata included, equal summaries still give an empty
//!    diff, the diff is breaking iff the schema or its types are not a pure extension, and a
//!    metadata difference is always reported but never breaking.

use vstd::prelude::*;

verus! {

/// Canonical field signature (unique field id + type id + canonical decorator digest).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FieldSig {
    pub name_id: u64,
    pub type_id: u64,
    pub decorators_hash: u64,
}

/// Canonical entity signature (unique entity id + fields with unique names + volume spec digest).
pub struct EntitySig {
    pub name_id: u64,
    pub fields: Vec<FieldSig>,
    pub volume_id: u64,
}

/// Canonical enum signature (unique enum id + ordered variant ids).
pub struct EnumSig {
    pub name_id: u64,
    pub variants: Vec<u64>,
}

/// Schema summary without metadata, mirroring `introspect.rs::SchemaSummary`.
pub struct SchemaModel {
    pub domain: u64,
    pub entities: Vec<EntitySig>,
    pub enums: Vec<EnumSig>,
    pub rules: Vec<u64>,
}

/// Classification of the diff entry kinds in `introspect.rs::diff_schema_summaries`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    DomainChanged,
    EntityRemoved,
    EntityAdded,
    FieldRemoved,
    FieldAdded,
    FieldTypeChanged,
    FieldDecoratorsChanged,
    EnumRemoved,
    EnumAdded,
    EnumVariantsChanged,
    VolumeChanged,
    RuleRemoved,
    RuleAdded,
    MetadataChanged,
}

/// A structural schema change with its breaking flag.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Change {
    pub kind: ChangeKind,
    pub target_id: u64,
    pub sub_id: u64,
    pub breaking: bool,
}

/// Well-formedness: unique entity names, unique field names per entity, unique enum names.
pub open spec fn fields_unique(fs: Seq<FieldSig>) -> bool {
    forall|i: int, j: int|
        0 <= i < fs.len() && 0 <= j < fs.len() && i != j ==> fs[i].name_id != fs[j].name_id
}

pub open spec fn schema_well_formed(s: &SchemaModel) -> bool {
    (forall|i: int, j: int|
        0 <= i < s.entities@.len() && 0 <= j < s.entities@.len() && i != j ==>
            s.entities@[i].name_id != s.entities@[j].name_id)
    && (forall|i: int| 0 <= i < s.entities@.len() ==> fields_unique((#[trigger] s.entities@[i]).fields@))
    && (forall|i: int, j: int|
        0 <= i < s.enums@.len() && 0 <= j < s.enums@.len() && i != j ==>
            s.enums@[i].name_id != s.enums@[j].name_id)
}

/// Helper predicates for looking up entities, fields, enums, and variants by id.
pub open spec fn has_entity(s: &SchemaModel, eid: u64) -> bool {
    exists|i: int| 0 <= i < s.entities@.len() && (#[trigger] s.entities@[i]).name_id == eid
}

pub open spec fn has_field(e: &EntitySig, fid: u64) -> bool {
    exists|i: int| 0 <= i < e.fields@.len() && (#[trigger] e.fields@[i]).name_id == fid
}

pub open spec fn has_field_with_type(e: &EntitySig, fid: u64, tid: u64) -> bool {
    exists|i: int|
        0 <= i < e.fields@.len()
        && (#[trigger] e.fields@[i]).name_id == fid
        && e.fields@[i].type_id == tid
}

pub open spec fn has_enum(s: &SchemaModel, en_id: u64) -> bool {
    exists|i: int| 0 <= i < s.enums@.len() && (#[trigger] s.enums@[i]).name_id == en_id
}

pub open spec fn has_variant(en: &EnumSig, vid: u64) -> bool {
    exists|i: int| 0 <= i < en.variants@.len() && (#[trigger] en.variants@[i]) == vid
}

/// Multiset multiplicity of rule `r` in a rule sequence.
pub open spec fn mult(rules: Seq<u64>, r: u64) -> nat
    decreases rules.len(),
{
    if rules.len() == 0 {
        0
    } else {
        mult(rules.drop_last(), r) + if rules.last() == r { 1nat } else { 0nat }
    }
}

/// Number of `RuleRemoved` changes emitted for rule `r`.
pub open spec fn count_removed(changes: Seq<Change>, r: u64) -> nat
    decreases changes.len(),
{
    if changes.len() == 0 {
        0
    } else {
        let last = changes.last();
        count_removed(changes.drop_last(), r)
            + if last.kind == ChangeKind::RuleRemoved && last.target_id == r { 1nat } else { 0nat }
    }
}

/// Number of `RuleAdded` changes emitted for rule `r`.
pub open spec fn count_added(changes: Seq<Change>, r: u64) -> nat
    decreases changes.len(),
{
    if changes.len() == 0 {
        0
    } else {
        let last = changes.last();
        count_added(changes.drop_last(), r)
            + if last.kind == ChangeKind::RuleAdded && last.target_id == r { 1nat } else { 0nat }
    }
}

/// Truncated subtraction `max(0, a - b)` on `nat`.
pub open spec fn nat_sub_pos(a: nat, b: nat) -> nat {
    if a > b { (a - b) as nat } else { 0nat }
}

/// Minimum of two natural numbers.
pub open spec fn nat_min(a: nat, b: nat) -> nat {
    if a <= b { a } else { b }
}

/// Single entity `pe` is preserved in `next` (same name and every field preserved with same type).
pub open spec fn entity_preserved_in(pe: &EntitySig, next: &SchemaModel) -> bool {
    exists|j: int| 0 <= j < next.entities@.len()
        && (#[trigger] next.entities@[j]).name_id == pe.name_id
        && (forall|k: int| 0 <= k < pe.fields@.len() ==>
            has_field_with_type(
                &next.entities@[j],
                (#[trigger] pe.fields@[k]).name_id,
                pe.fields@[k].type_id,
            ))
}

/// Single enum `pen` is preserved in `next` (same name and every variant preserved).
pub open spec fn enum_preserved_in(pen: &EnumSig, next: &SchemaModel) -> bool {
    exists|j: int| 0 <= j < next.enums@.len()
        && (#[trigger] next.enums@[j]).name_id == pen.name_id
        && (forall|k: int| 0 <= k < pen.variants@.len() ==>
            has_variant(&next.enums@[j], #[trigger] pen.variants@[k]))
}

pub open spec fn all_entities_preserved(prev: &SchemaModel, next: &SchemaModel) -> bool {
    forall|i: int| 0 <= i < prev.entities@.len() ==>
        entity_preserved_in(#[trigger] &prev.entities@[i], next)
}

pub open spec fn all_enums_preserved(prev: &SchemaModel, next: &SchemaModel) -> bool {
    forall|i: int| 0 <= i < prev.enums@.len() ==>
        enum_preserved_in(#[trigger] &prev.enums@[i], next)
}

/// Multiset rule preservation: no rule has strictly fewer occurrences in `next` than in `prev`.
pub open spec fn all_rules_preserved(prev: &SchemaModel, next: &SchemaModel) -> bool {
    forall|r: u64| #[trigger] mult(prev.rules@, r) <= mult(next.rules@, r)
}

/// Full purely additive extension relation `prev <= next` across ALL 13 change kinds:
/// domain unchanged, every entity + field type preserved, every enum + variant preserved,
/// and every rule's multiplicity is non-decreasing.
/// (Changes to field decorators, entity volumes, variant order, or new entities/fields/enums/
/// variants/rules are non-breaking.)
pub open spec fn is_pure_extension_full(prev: &SchemaModel, next: &SchemaModel) -> bool {
    prev.domain == next.domain
    && all_entities_preserved(prev, next)
    && all_enums_preserved(prev, next)
    && all_rules_preserved(prev, next)
}

/// Whether any change in `changes` is marked breaking.
pub open spec fn diff_is_breaking(changes: Seq<Change>) -> bool {
    exists|i: int| 0 <= i < changes.len() && (#[trigger] changes[i]).breaking
}

/// Full structural equality of two schemas (same domain, entities/fields/decorators/volumes,
/// enums/variants, and rules in order).
pub open spec fn schemas_equal(a: &SchemaModel, b: &SchemaModel) -> bool {
    a.domain == b.domain
    && a.entities@.len() == b.entities@.len()
    && (forall|i: int| 0 <= i < a.entities@.len() ==>
        a.entities@[i].name_id == b.entities@[i].name_id
        && a.entities@[i].volume_id == b.entities@[i].volume_id
        && a.entities@[i].fields@ =~= b.entities@[i].fields@)
    && a.enums@.len() == b.enums@.len()
    && (forall|i: int| 0 <= i < a.enums@.len() ==>
        a.enums@[i].name_id == b.enums@[i].name_id
        && a.enums@[i].variants@ =~= b.enums@[i].variants@)
    && a.rules@ =~= b.rules@
}

proof fn lemma_mult_prefix_le(s: Seq<u64>, i: int, r: u64)
    requires
        0 <= i <= s.len(),
    ensures
        mult(s.subrange(0, i), r) <= mult(s, r),
    decreases s.len() - i,
{
    if i == s.len() {
        assert(s.subrange(0, i) =~= s);
    } else {
        lemma_mult_prefix_le(s.drop_last(), i, r);
        assert(s.drop_last().subrange(0, i) =~= s.subrange(0, i));
    }
}

proof fn lemma_mult_prefix_lt_when_elem(s: Seq<u64>, i: int)
    requires
        0 <= i < s.len(),
    ensures
        mult(s.subrange(0, i), s[i]) + 1 <= mult(s, s[i]),
{
    let r = s[i];
    let sub_next = s.subrange(0, i + 1);
    assert(sub_next.drop_last() =~= s.subrange(0, i));
    assert(sub_next.last() == r);
    assert(mult(sub_next, r) == mult(s.subrange(0, i), r) + 1);
    lemma_mult_prefix_le(s, i + 1, r);
}

proof fn lemma_mult_pos_implies_exists(s: Seq<u64>, r: u64)
    requires
        mult(s, r) > 0,
    ensures
        exists|i: int| 0 <= i < s.len() && s[i] == r,
    decreases s.len(),
{
    if s.len() > 0 {
        if s.last() == r {
            assert(s[s.len() - 1] == r);
        } else {
            lemma_mult_pos_implies_exists(s.drop_last(), r);
            let i = choose|i: int| 0 <= i < s.drop_last().len() && s.drop_last()[i] == r;
            assert(s[i] == r);
        }
    }
}

proof fn lemma_push_preserves_breaking(cs: Seq<Change>, c: Change)
    ensures
        diff_is_breaking(cs) ==> diff_is_breaking(cs.push(c)),
        c.breaking ==> diff_is_breaking(cs.push(c)),
        (!diff_is_breaking(cs) && !c.breaking) ==> !diff_is_breaking(cs.push(c)),
{
    if diff_is_breaking(cs) {
        let i = choose|i: int| 0 <= i < cs.len() && (#[trigger] cs[i]).breaking;
        assert(cs.push(c)[i].breaking);
    }
    if c.breaking {
        assert(cs.push(c)[cs.len() as int].breaking);
    }
}

proof fn lemma_push_non_rule_preserves_rule_counts(cs: Seq<Change>, c: Change)
    requires
        c.kind != ChangeKind::RuleRemoved,
        c.kind != ChangeKind::RuleAdded,
    ensures
        forall|r: u64| count_removed(cs.push(c), r) == count_removed(cs, r),
        forall|r: u64| count_added(cs.push(c), r) == count_added(cs, r),
{
    assert(cs.push(c).drop_last() =~= cs);
    assert(cs.push(c).last() == c);
}

proof fn lemma_count_removed_pos_implies_breaking(cs: Seq<Change>, r: u64)
    requires
        count_removed(cs, r) > 0,
        forall|i: int| 0 <= i < cs.len() && (#[trigger] cs[i]).kind == ChangeKind::RuleRemoved ==> cs[i].breaking,
    ensures
        diff_is_breaking(cs),
    decreases cs.len(),
{
    if cs.len() > 0 {
        let last = cs.last();
        if last.kind == ChangeKind::RuleRemoved && last.target_id == r {
            assert(cs[cs.len() - 1].kind == ChangeKind::RuleRemoved);
            assert(cs[cs.len() - 1].breaking);
        } else {
            lemma_count_removed_pos_implies_breaking(cs.drop_last(), r);
            let i = choose|i: int| 0 <= i < cs.drop_last().len() && (#[trigger] cs.drop_last()[i]).breaking;
            assert(cs[i].breaking);
        }
    }
}

fn find_entity(s: &SchemaModel, eid: u64) -> (idx: Option<usize>)
    requires
        schema_well_formed(s),
    ensures
        match idx {
            Some(j) => j < s.entities@.len() && s.entities@[j as int].name_id == eid && has_entity(s, eid),
            None => !has_entity(s, eid),
        },
{
    let mut i: usize = 0;
    while i < s.entities.len()
        invariant
            0 <= i <= s.entities@.len(),
            forall|k: int| 0 <= k < i ==> (#[trigger] s.entities@[k]).name_id != eid,
        decreases s.entities@.len() - i,
    {
        if s.entities[i].name_id == eid {
            return Some(i);
        }
        i = i + 1;
    }
    None
}

fn find_field(e: &EntitySig, fid: u64) -> (idx: Option<usize>)
    requires
        fields_unique(e.fields@),
    ensures
        match idx {
            Some(j) => j < e.fields@.len() && e.fields@[j as int].name_id == fid && has_field(e, fid),
            None => !has_field(e, fid),
        },
{
    let mut i: usize = 0;
    while i < e.fields.len()
        invariant
            0 <= i <= e.fields@.len(),
            forall|k: int| 0 <= k < i ==> (#[trigger] e.fields@[k]).name_id != fid,
        decreases e.fields@.len() - i,
    {
        if e.fields[i].name_id == fid {
            return Some(i);
        }
        i = i + 1;
    }
    None
}

fn find_enum(s: &SchemaModel, en_id: u64) -> (idx: Option<usize>)
    requires
        schema_well_formed(s),
    ensures
        match idx {
            Some(j) => j < s.enums@.len() && s.enums@[j as int].name_id == en_id && has_enum(s, en_id),
            None => !has_enum(s, en_id),
        },
{
    let mut i: usize = 0;
    while i < s.enums.len()
        invariant
            0 <= i <= s.enums@.len(),
            forall|k: int| 0 <= k < i ==> (#[trigger] s.enums@[k]).name_id != en_id,
        decreases s.enums@.len() - i,
    {
        if s.enums[i].name_id == en_id {
            return Some(i);
        }
        i = i + 1;
    }
    None
}

fn contains_variant(en: &EnumSig, vid: u64) -> (found: bool)
    ensures
        found == has_variant(en, vid),
{
    let mut i: usize = 0;
    while i < en.variants.len()
        invariant
            0 <= i <= en.variants@.len(),
            forall|k: int| 0 <= k < i ==> (#[trigger] en.variants@[k]) != vid,
        decreases en.variants@.len() - i,
    {
        if en.variants[i] == vid {
            return true;
        }
        i = i + 1;
    }
    false
}

fn vecs_equal_u64(a: &Vec<u64>, b: &Vec<u64>) -> (eq: bool)
    ensures
        eq <==> (a@ =~= b@),
{
    if a.len() != b.len() {
        return false;
    }
    let mut i: usize = 0;
    while i < a.len()
        invariant
            0 <= i <= a@.len(),
            a@.len() == b@.len(),
            forall|k: int| 0 <= k < i ==> a@[k] == b@[k],
        decreases a@.len() - i,
    {
        if a[i] != b[i] {
            return false;
        }
        i = i + 1;
    }
    true
}

/// Check whether `old_en` contains any variant missing from `new_en`.
fn enum_removes_variant(old_en: &EnumSig, new_en: &EnumSig) -> (removes: bool)
    ensures
        removes <==> (exists|k: int| 0 <= k < old_en.variants@.len()
            && !has_variant(new_en, #[trigger] old_en.variants@[k])),
{
    let mut i: usize = 0;
    while i < old_en.variants.len()
        invariant
            0 <= i <= old_en.variants@.len(),
            forall|k: int| 0 <= k < i ==> has_variant(new_en, #[trigger] old_en.variants@[k]),
        decreases old_en.variants@.len() - i,
    {
        let vid = old_en.variants[i];
        if !contains_variant(new_en, vid) {
            proof {
                assert(!has_variant(new_en, old_en.variants@[i as int]));
            }
            return true;
        }
        i = i + 1;
    }
    false
}

fn count_rule_exec(rules: &Vec<u64>, r: u64) -> (cnt: usize)
    ensures
        cnt as nat == mult(rules@, r),
{
    let mut cnt: usize = 0;
    let mut i: usize = 0;
    while i < rules.len()
        invariant
            0 <= i <= rules@.len(),
            cnt <= i,
            cnt as nat == mult(rules@.subrange(0, i as int), r),
        decreases rules@.len() - i,
    {
        let ghost sub_next = rules@.subrange(0, (i + 1) as int);
        proof {
            assert(sub_next.drop_last() =~= rules@.subrange(0, i as int));
            assert(sub_next.last() == rules@[i as int]);
        }
        if rules[i] == r {
            cnt = cnt + 1;
        }
        i = i + 1;
    }
    proof {
        assert(rules@.subrange(0, rules@.len() as int) =~= rules@);
    }
    cnt
}

fn count_removed_exec(changes: &Vec<Change>, r: u64) -> (cnt: usize)
    ensures
        cnt as nat == count_removed(changes@, r),
{
    let mut cnt: usize = 0;
    let mut i: usize = 0;
    while i < changes.len()
        invariant
            0 <= i <= changes@.len(),
            cnt <= i,
            cnt as nat == count_removed(changes@.subrange(0, i as int), r),
        decreases changes@.len() - i,
    {
        let ghost sub_next = changes@.subrange(0, (i + 1) as int);
        proof {
            assert(sub_next.drop_last() =~= changes@.subrange(0, i as int));
            assert(sub_next.last() == changes@[i as int]);
        }
        let is_match = match changes[i].kind {
            ChangeKind::RuleRemoved => changes[i].target_id == r,
            _ => false,
        };
        if is_match {
            cnt = cnt + 1;
        }
        i = i + 1;
    }
    proof {
        assert(changes@.subrange(0, changes@.len() as int) =~= changes@);
    }
    cnt
}

fn count_added_exec(changes: &Vec<Change>, r: u64) -> (cnt: usize)
    ensures
        cnt as nat == count_added(changes@, r),
{
    let mut cnt: usize = 0;
    let mut i: usize = 0;
    while i < changes.len()
        invariant
            0 <= i <= changes@.len(),
            cnt <= i,
            cnt as nat == count_added(changes@.subrange(0, i as int), r),
        decreases changes@.len() - i,
    {
        let ghost sub_next = changes@.subrange(0, (i + 1) as int);
        proof {
            assert(sub_next.drop_last() =~= changes@.subrange(0, i as int));
            assert(sub_next.last() == changes@[i as int]);
        }
        let is_match = match changes[i].kind {
            ChangeKind::RuleAdded => changes[i].target_id == r,
            _ => false,
        };
        if is_match {
            cnt = cnt + 1;
        }
        i = i + 1;
    }
    proof {
        assert(changes@.subrange(0, changes@.len() as int) =~= changes@);
    }
    cnt
}

/// Helper pushing a change while explicitly proving `diff_is_breaking` monotonicity
/// and rule-count updates.
fn push_change(changes: &mut Vec<Change>, c: Change)
    ensures
        final(changes)@ == old(changes)@.push(c),
        diff_is_breaking(old(changes)@) ==> diff_is_breaking(final(changes)@),
        c.breaking ==> diff_is_breaking(final(changes)@),
        (!diff_is_breaking(old(changes)@) && !c.breaking) ==> !diff_is_breaking(final(changes)@),
        forall|r: u64| count_removed(final(changes)@, r) == count_removed(old(changes)@, r)
            + if c.kind == ChangeKind::RuleRemoved && c.target_id == r { 1nat } else { 0nat },
        forall|r: u64| count_added(final(changes)@, r) == count_added(old(changes)@, r)
            + if c.kind == ChangeKind::RuleAdded && c.target_id == r { 1nat } else { 0nat },
{
    let ghost prev_cs = changes@;
    changes.push(c);
    proof {
        lemma_push_preserves_breaking(prev_cs, c);
        assert(changes@.drop_last() =~= prev_cs);
        assert(changes@.last() == c);
    }
}

/// Verified multiset rule diff mirroring `introspect.rs::diff_rules`.
///
/// Proves ALL FOUR exact multiset laws for every rule `r: u64`:
/// 1. `count_removed(final(changes), r) == max(0, mult(prev_rules, r) - mult(next_rules, r))`
/// 2. `count_added(final(changes), r) == max(0, mult(next_rules, r) - mult(prev_rules, r))`
/// 3. **Conservation**: `count_added - count_removed == mult(next_rules, r) - mult(prev_rules, r)`
/// 4. **Mutual exclusion**: `!(count_removed > 0 && count_added > 0)`
/// Plus breaking-change soundness (`diff_is_breaking` transitions to `true` iff some rule lost multiplicity).
pub fn diff_rules(
    prev_rules: &Vec<u64>,
    next_rules: &Vec<u64>,
    changes: &mut Vec<Change>,
)
    requires
        forall|r: u64| count_removed(old(changes)@, r) == 0,
        forall|r: u64| count_added(old(changes)@, r) == 0,
        forall|i: int| 0 <= i < old(changes)@.len() && (#[trigger] old(changes)@[i]).kind == ChangeKind::RuleRemoved
            ==> old(changes)@[i].breaking,
    ensures
        forall|r: u64|
            #[trigger] count_removed(final(changes)@, r)
                == nat_sub_pos(mult(prev_rules@, r), mult(next_rules@, r)),
        forall|r: u64|
            #[trigger] count_added(final(changes)@, r)
                == nat_sub_pos(mult(next_rules@, r), mult(prev_rules@, r)),
        forall|r: u64|
            (#[trigger] count_added(final(changes)@, r) as int)
                - (count_removed(final(changes)@, r) as int)
                == (mult(next_rules@, r) as int) - (mult(prev_rules@, r) as int),
        forall|r: u64|
            !(#[trigger] count_removed(final(changes)@, r) > 0
                && count_added(final(changes)@, r) > 0),
        (prev_rules@ =~= next_rules@) ==> (final(changes)@ =~= old(changes)@),
        diff_is_breaking(old(changes)@) ==> diff_is_breaking(final(changes)@),
        (forall|r: u64| #[trigger] mult(prev_rules@, r) <= mult(next_rules@, r))
            ==> (diff_is_breaking(final(changes)@) == diff_is_breaking(old(changes)@)),
        !(forall|r: u64| #[trigger] mult(prev_rules@, r) <= mult(next_rules@, r))
            ==> diff_is_breaking(final(changes)@),
{
    let ghost init_len = changes@.len();
    let ghost init_changes = changes@;
    let ghost rules_eq = prev_rules@ =~= next_rules@;
    let ghost rules_preserved = forall|r: u64| #[trigger] mult(prev_rules@, r) <= mult(next_rules@, r);

    // Pass A: emit `RuleRemoved` (breaking: true) for each excess occurrence in `prev_rules`.
    let mut i: usize = 0;
    while i < prev_rules.len()
        invariant
            0 <= i <= prev_rules@.len(),
            rules_eq == (prev_rules@ =~= next_rules@),
            rules_preserved == (forall|r: u64| #[trigger] mult(prev_rules@, r) <= mult(next_rules@, r)),
            rules_eq ==> changes@ =~= init_changes,
            diff_is_breaking(init_changes) ==> diff_is_breaking(changes@),
            rules_preserved ==> (diff_is_breaking(changes@) == diff_is_breaking(init_changes)),
            forall|k: int| 0 <= k < changes@.len() && (#[trigger] changes@[k]).kind == ChangeKind::RuleRemoved
                ==> changes@[k].breaking,
            forall|r: u64|
                #[trigger] count_removed(changes@, r)
                    == nat_min(
                        mult(prev_rules@.subrange(0, i as int), r),
                        nat_sub_pos(mult(prev_rules@, r), mult(next_rules@, r)),
                    ),
            forall|r: u64| #[trigger] count_added(changes@, r) == 0,
        decreases prev_rules@.len() - i,
    {
        let r = prev_rules[i];
        let oc = count_rule_exec(prev_rules, r);
        let nc = count_rule_exec(next_rules, r);
        let emitted = count_removed_exec(changes, r);

        let ghost prev_sub = prev_rules@.subrange(0, i as int);
        let ghost next_sub = prev_rules@.subrange(0, (i + 1) as int);

        proof {
            assert(next_sub.drop_last() =~= prev_sub);
            assert(next_sub.last() == r);
            assert(mult(next_sub, r) == mult(prev_sub, r) + 1);
            assert forall|x: u64| x != r implies mult(next_sub, x) == mult(prev_sub, x) by {};
        }

        if oc > nc && emitted < oc - nc {
            proof {
                assert(mult(prev_rules@, r) > mult(next_rules@, r));
                assert(!rules_eq);
                assert(!rules_preserved);
                let excess = nat_sub_pos(mult(prev_rules@, r), mult(next_rules@, r));
                assert(emitted as nat == nat_min(mult(prev_sub, r), excess));
                assert((emitted as nat) < excess);
                assert(mult(prev_sub, r) < excess);
                assert(emitted as nat == mult(prev_sub, r));
            }
            push_change(changes, Change {
                kind: ChangeKind::RuleRemoved,
                target_id: r,
                sub_id: 0,
                breaking: true,
            });
        } else {
            proof {
                let excess = nat_sub_pos(mult(prev_rules@, r), mult(next_rules@, r));
                assert(emitted as nat == nat_min(mult(prev_sub, r), excess));
                assert(emitted as nat >= excess);
                assert(emitted as nat == excess);
                assert(mult(prev_sub, r) >= excess);
                assert(nat_min(mult(next_sub, r), excess) == excess);
            }
        }
        i = i + 1;
    }

    proof {
        assert(prev_rules@.subrange(0, prev_rules@.len() as int) =~= prev_rules@);
        assert forall|r: u64|
            #[trigger] count_removed(changes@, r)
                == nat_sub_pos(mult(prev_rules@, r), mult(next_rules@, r))
        by {
            let excess = nat_sub_pos(mult(prev_rules@, r), mult(next_rules@, r));
            assert(excess <= mult(prev_rules@, r));
            assert(nat_min(mult(prev_rules@, r), excess) == excess);
        };
    }

    let ghost after_removed = changes@;

    // Pass B: emit `RuleAdded` (breaking: false) for each excess occurrence in `next_rules`.
    let mut j: usize = 0;
    while j < next_rules.len()
        invariant
            0 <= j <= next_rules@.len(),
            rules_eq == (prev_rules@ =~= next_rules@),
            rules_preserved == (forall|r: u64| #[trigger] mult(prev_rules@, r) <= mult(next_rules@, r)),
            rules_eq ==> changes@ =~= init_changes,
            diff_is_breaking(changes@) == diff_is_breaking(after_removed),
            diff_is_breaking(init_changes) ==> diff_is_breaking(changes@),
            rules_preserved ==> (diff_is_breaking(changes@) == diff_is_breaking(init_changes)),
            forall|k: int| 0 <= k < changes@.len() && (#[trigger] changes@[k]).kind == ChangeKind::RuleRemoved
                ==> changes@[k].breaking,
            forall|r: u64|
                #[trigger] count_removed(changes@, r)
                    == nat_sub_pos(mult(prev_rules@, r), mult(next_rules@, r)),
            forall|r: u64|
                #[trigger] count_added(changes@, r)
                    == nat_min(
                        mult(next_rules@.subrange(0, j as int), r),
                        nat_sub_pos(mult(next_rules@, r), mult(prev_rules@, r)),
                    ),
        decreases next_rules@.len() - j,
    {
        let r = next_rules[j];
        let oc = count_rule_exec(prev_rules, r);
        let nc = count_rule_exec(next_rules, r);
        let emitted = count_added_exec(changes, r);

        let ghost prev_sub = next_rules@.subrange(0, j as int);
        let ghost next_sub = next_rules@.subrange(0, (j + 1) as int);

        proof {
            assert(next_sub.drop_last() =~= prev_sub);
            assert(next_sub.last() == r);
            assert(mult(next_sub, r) == mult(prev_sub, r) + 1);
            assert forall|x: u64| x != r implies mult(next_sub, x) == mult(prev_sub, x) by {};
        }

        if nc > oc && emitted < nc - oc {
            proof {
                assert(mult(next_rules@, r) > mult(prev_rules@, r));
                assert(!rules_eq);
                let excess = nat_sub_pos(mult(next_rules@, r), mult(prev_rules@, r));
                assert(emitted as nat == nat_min(mult(prev_sub, r), excess));
                assert((emitted as nat) < excess);
                assert(mult(prev_sub, r) < excess);
                assert(emitted as nat == mult(prev_sub, r));
            }
            push_change(changes, Change {
                kind: ChangeKind::RuleAdded,
                target_id: r,
                sub_id: 0,
                breaking: false,
            });
        } else {
            proof {
                let excess = nat_sub_pos(mult(next_rules@, r), mult(prev_rules@, r));
                assert(emitted as nat == nat_min(mult(prev_sub, r), excess));
                assert(emitted as nat >= excess);
                assert(emitted as nat == excess);
                assert(mult(prev_sub, r) >= excess);
                assert(nat_min(mult(next_sub, r), excess) == excess);
            }
        }
        j = j + 1;
    }

    proof {
        assert(next_rules@.subrange(0, next_rules@.len() as int) =~= next_rules@);
        assert forall|r: u64|
            #[trigger] count_added(changes@, r)
                == nat_sub_pos(mult(next_rules@, r), mult(prev_rules@, r))
        by {
            let excess = nat_sub_pos(mult(next_rules@, r), mult(prev_rules@, r));
            assert(excess <= mult(next_rules@, r));
            assert(nat_min(mult(next_rules@, r), excess) == excess);
        };
        if !rules_preserved {
            let r_bad = choose|r: u64| mult(prev_rules@, r) > mult(next_rules@, r);
            assert(count_removed(changes@, r_bad) > 0);
            lemma_count_removed_pos_implies_breaking(changes@, r_bad);
        }
    }
}

/// Verified full schema diff mirroring ALL 13 change kinds of
/// `introspect.rs::diff_schema_summaries`.
///
/// Proves:
/// 1. **Reflexivity**: `schemas_equal(prev, next) ==> changes@.len() == 0`.
/// 2. **Full breaking-change biconditional**:
///    `diff_is_breaking(changes@) <==> !is_pure_extension_full(prev, next)`.
/// 3. **Exact multiset rule diff laws** (removed count, added count, conservation, mutual exclusion).
pub fn diff_schema_summaries(prev: &SchemaModel, next: &SchemaModel) -> (changes: Vec<Change>)
    requires
        schema_well_formed(prev),
        schema_well_formed(next),
    ensures
        schemas_equal(prev, next) ==> changes@.len() == 0,
        diff_is_breaking(changes@) <==> !is_pure_extension_full(prev, next),
        forall|r: u64|
            #[trigger] count_removed(changes@, r)
                == nat_sub_pos(mult(prev.rules@, r), mult(next.rules@, r)),
        forall|r: u64|
            #[trigger] count_added(changes@, r)
                == nat_sub_pos(mult(next.rules@, r), mult(prev.rules@, r)),
        forall|r: u64|
            (#[trigger] count_added(changes@, r) as int)
                - (count_removed(changes@, r) as int)
                == (mult(next.rules@, r) as int) - (mult(prev.rules@, r) as int),
        forall|r: u64|
            !(#[trigger] count_removed(changes@, r) > 0
                && count_added(changes@, r) > 0),
{
    let mut changes: Vec<Change> = Vec::new();
    let ghost eq = schemas_equal(prev, next);
    let ghost ext = is_pure_extension_full(prev, next);

    // --- Pass 0: Domain change (breaking: true) ---
    if prev.domain != next.domain {
        push_change(&mut changes, Change {
            kind: ChangeKind::DomainChanged,
            target_id: prev.domain,
            sub_id: next.domain,
            breaking: true,
        });
    }

    proof {
        assert(prev.domain == next.domain || diff_is_breaking(changes@));
    }

    // --- Pass 1: Entity removals, field removals, field type changes, & decorator changes ---
    let mut ei: usize = 0;
    while ei < prev.entities.len()
        invariant
            0 <= ei <= prev.entities@.len(),
            schema_well_formed(prev),
            schema_well_formed(next),
            eq == schemas_equal(prev, next),
            ext == is_pure_extension_full(prev, next),
            eq ==> changes@.len() == 0,
            ext ==> !diff_is_breaking(changes@),
            prev.domain == next.domain || diff_is_breaking(changes@),
            forall|a: int| 0 <= a < ei ==>
                entity_preserved_in(#[trigger] &prev.entities@[a], next) || diff_is_breaking(changes@),
            forall|r: u64| count_removed(changes@, r) == 0,
            forall|r: u64| count_added(changes@, r) == 0,
            forall|k: int| 0 <= k < changes@.len() ==> changes@[k].kind != ChangeKind::RuleRemoved,
        decreases prev.entities@.len() - ei,
    {
        let pe = &prev.entities[ei];
        match find_entity(next, pe.name_id) {
            None => {
                proof {
                    if eq {
                        assert(next.entities@[ei as int].name_id == pe.name_id);
                        assert(has_entity(next, pe.name_id));
                    }
                    if ext {
                        assert(entity_preserved_in(&prev.entities@[ei as int], next));
                        let j = choose|j: int| 0 <= j < next.entities@.len()
                            && (#[trigger] next.entities@[j]).name_id == pe.name_id;
                        assert(has_entity(next, pe.name_id));
                    }
                }
                push_change(&mut changes, Change {
                    kind: ChangeKind::EntityRemoved,
                    target_id: pe.name_id,
                    sub_id: 0,
                    breaking: true,
                });
            },
            Some(nj) => {
                let ne = &next.entities[nj];
                proof {
                    if eq {
                        assert(next.entities@[ei as int].name_id == pe.name_id);
                        assert(nj as int == ei as int);
                    }
                }
                let mut fi: usize = 0;
                while fi < pe.fields.len()
                    invariant
                        0 <= fi <= pe.fields@.len(),
                        0 <= ei < prev.entities@.len(),
                        0 <= nj < next.entities@.len(),
                        pe == &prev.entities@[ei as int],
                        ne == &next.entities@[nj as int],
                        ne.name_id == pe.name_id,
                        schema_well_formed(prev),
                        schema_well_formed(next),
                        eq == schemas_equal(prev, next),
                        ext == is_pure_extension_full(prev, next),
                        eq ==> (nj as int == ei as int && pe.fields@ =~= ne.fields@),
                        eq ==> changes@.len() == 0,
                        ext ==> !diff_is_breaking(changes@),
                        prev.domain == next.domain || diff_is_breaking(changes@),
                        forall|a: int| 0 <= a < ei ==>
                            entity_preserved_in(#[trigger] &prev.entities@[a], next)
                            || diff_is_breaking(changes@),
                        forall|k: int| 0 <= k < fi ==>
                            has_field_with_type(
                                ne,
                                (#[trigger] pe.fields@[k]).name_id,
                                pe.fields@[k].type_id,
                            ) || diff_is_breaking(changes@),
                        forall|r: u64| count_removed(changes@, r) == 0,
                        forall|r: u64| count_added(changes@, r) == 0,
                        forall|k: int| 0 <= k < changes@.len() ==> changes@[k].kind != ChangeKind::RuleRemoved,
                    decreases pe.fields@.len() - fi,
                {
                    let pf = pe.fields[fi];
                    match find_field(ne, pf.name_id) {
                        None => {
                            proof {
                                if eq {
                                    assert(ne.fields@[fi as int] == pf);
                                    assert(has_field(ne, pf.name_id));
                                }
                                if ext {
                                    assert(entity_preserved_in(&prev.entities@[ei as int], next));
                                    let j2 = choose|j2: int| 0 <= j2 < next.entities@.len()
                                        && (#[trigger] next.entities@[j2]).name_id == pe.name_id
                                        && (forall|k: int| 0 <= k < pe.fields@.len() ==>
                                            has_field_with_type(
                                                &next.entities@[j2],
                                                (#[trigger] pe.fields@[k]).name_id,
                                                pe.fields@[k].type_id,
                                            ));
                                    assert(j2 == nj as int);
                                    assert(has_field_with_type(ne, pf.name_id, pf.type_id));
                                    let idx_f = choose|idx_f: int| 0 <= idx_f < ne.fields@.len()
                                        && (#[trigger] ne.fields@[idx_f]).name_id == pf.name_id
                                        && ne.fields@[idx_f].type_id == pf.type_id;
                                    assert(has_field(ne, pf.name_id));
                                }
                            }
                            push_change(&mut changes, Change {
                                kind: ChangeKind::FieldRemoved,
                                target_id: pe.name_id,
                                sub_id: pf.name_id,
                                breaking: true,
                            });
                        },
                        Some(nf_idx) => {
                            let nf = ne.fields[nf_idx];
                            if nf.type_id != pf.type_id {
                                proof {
                                    if eq {
                                        assert(ne.fields@[fi as int] == pf);
                                        assert(nf_idx as int == fi as int);
                                    }
                                    if ext {
                                        assert(entity_preserved_in(&prev.entities@[ei as int], next));
                                        let j2 = choose|j2: int| 0 <= j2 < next.entities@.len()
                                            && (#[trigger] next.entities@[j2]).name_id == pe.name_id
                                            && (forall|k: int| 0 <= k < pe.fields@.len() ==>
                                                has_field_with_type(
                                                    &next.entities@[j2],
                                                    (#[trigger] pe.fields@[k]).name_id,
                                                    pe.fields@[k].type_id,
                                                ));
                                        assert(j2 == nj as int);
                                        assert(has_field_with_type(ne, pf.name_id, pf.type_id));
                                        let idx_f = choose|idx_f: int| 0 <= idx_f < ne.fields@.len()
                                            && (#[trigger] ne.fields@[idx_f]).name_id == pf.name_id
                                            && ne.fields@[idx_f].type_id == pf.type_id;
                                        assert(idx_f == nf_idx as int);
                                    }
                                }
                                push_change(&mut changes, Change {
                                    kind: ChangeKind::FieldTypeChanged,
                                    target_id: pe.name_id,
                                    sub_id: pf.name_id,
                                    breaking: true,
                                });
                            } else {
                                proof {
                                    assert(ne.fields@[nf_idx as int].name_id == pf.name_id
                                        && ne.fields@[nf_idx as int].type_id == pf.type_id);
                                    assert(has_field_with_type(ne, pf.name_id, pf.type_id));
                                }
                            }
                            // Non-breaking field decorator change.
                            if nf.decorators_hash != pf.decorators_hash {
                                proof {
                                    if eq {
                                        assert(ne.fields@[fi as int] == pf);
                                        assert(nf_idx as int == fi as int);
                                    }
                                }
                                push_change(&mut changes, Change {
                                    kind: ChangeKind::FieldDecoratorsChanged,
                                    target_id: pe.name_id,
                                    sub_id: pf.name_id,
                                    breaking: false,
                                });
                            }
                        },
                    }
                    fi = fi + 1;
                }
                proof {
                    if !diff_is_breaking(changes@) {
                        assert(next.entities@[nj as int].name_id == pe.name_id);
                        assert(entity_preserved_in(&prev.entities@[ei as int], next));
                    }
                }
            },
        }
        ei = ei + 1;
    }

    proof {
        assert(all_entities_preserved(prev, next) || diff_is_breaking(changes@));
    }

    // --- Pass 2: Entity additions, field additions, & volume changes (all non-breaking) ---
    let mut nei: usize = 0;
    while nei < next.entities.len()
        invariant
            0 <= nei <= next.entities@.len(),
            schema_well_formed(prev),
            schema_well_formed(next),
            eq == schemas_equal(prev, next),
            ext == is_pure_extension_full(prev, next),
            eq ==> changes@.len() == 0,
            ext ==> !diff_is_breaking(changes@),
            prev.domain == next.domain || diff_is_breaking(changes@),
            all_entities_preserved(prev, next) || diff_is_breaking(changes@),
            forall|r: u64| count_removed(changes@, r) == 0,
            forall|r: u64| count_added(changes@, r) == 0,
            forall|k: int| 0 <= k < changes@.len() ==> changes@[k].kind != ChangeKind::RuleRemoved,
        decreases next.entities@.len() - nei,
    {
        let ne = &next.entities[nei];
        match find_entity(prev, ne.name_id) {
            None => {
                proof {
                    if eq {
                        assert(prev.entities@[nei as int].name_id == ne.name_id);
                        assert(has_entity(prev, ne.name_id));
                    }
                }
                push_change(&mut changes, Change {
                    kind: ChangeKind::EntityAdded,
                    target_id: ne.name_id,
                    sub_id: 0,
                    breaking: false,
                });
            },
            Some(pj) => {
                let pe = &prev.entities[pj];
                proof {
                    if eq {
                        assert(prev.entities@[nei as int].name_id == ne.name_id);
                        assert(pj as int == nei as int);
                    }
                }
                let mut nfi: usize = 0;
                while nfi < ne.fields.len()
                    invariant
                        0 <= nfi <= ne.fields@.len(),
                        0 <= nei < next.entities@.len(),
                        0 <= pj < prev.entities@.len(),
                        ne == &next.entities@[nei as int],
                        pe == &prev.entities@[pj as int],
                        schema_well_formed(prev),
                        schema_well_formed(next),
                        eq == schemas_equal(prev, next),
                        ext == is_pure_extension_full(prev, next),
                        eq ==> (pj as int == nei as int && pe.fields@ =~= ne.fields@ && pe.volume_id == ne.volume_id),
                        eq ==> changes@.len() == 0,
                        ext ==> !diff_is_breaking(changes@),
                        prev.domain == next.domain || diff_is_breaking(changes@),
                        all_entities_preserved(prev, next) || diff_is_breaking(changes@),
                        forall|r: u64| count_removed(changes@, r) == 0,
                        forall|r: u64| count_added(changes@, r) == 0,
                        forall|k: int| 0 <= k < changes@.len() ==> changes@[k].kind != ChangeKind::RuleRemoved,
                    decreases ne.fields@.len() - nfi,
                {
                    let nf = ne.fields[nfi];
                    if find_field(pe, nf.name_id).is_none() {
                        proof {
                            if eq {
                                assert(pe.fields@[nfi as int] == nf);
                                assert(has_field(pe, nf.name_id));
                            }
                        }
                        push_change(&mut changes, Change {
                            kind: ChangeKind::FieldAdded,
                            target_id: ne.name_id,
                            sub_id: nf.name_id,
                            breaking: false,
                        });
                    }
                    nfi = nfi + 1;
                }
                // Non-breaking volume change.
                if pe.volume_id != ne.volume_id {
                    push_change(&mut changes, Change {
                        kind: ChangeKind::VolumeChanged,
                        target_id: ne.name_id,
                        sub_id: 0,
                        breaking: false,
                    });
                }
            },
        }
        nei = nei + 1;
    }

    // --- Pass 3: Enum removals and production-faithful `enum-variants-changed` ---
    let mut eni: usize = 0;
    while eni < prev.enums.len()
        invariant
            0 <= eni <= prev.enums@.len(),
            schema_well_formed(prev),
            schema_well_formed(next),
            eq == schemas_equal(prev, next),
            ext == is_pure_extension_full(prev, next),
            eq ==> changes@.len() == 0,
            ext ==> !diff_is_breaking(changes@),
            prev.domain == next.domain || diff_is_breaking(changes@),
            all_entities_preserved(prev, next) || diff_is_breaking(changes@),
            forall|a: int| 0 <= a < eni ==>
                enum_preserved_in(#[trigger] &prev.enums@[a], next) || diff_is_breaking(changes@),
            forall|r: u64| count_removed(changes@, r) == 0,
            forall|r: u64| count_added(changes@, r) == 0,
            forall|k: int| 0 <= k < changes@.len() ==> changes@[k].kind != ChangeKind::RuleRemoved,
        decreases prev.enums@.len() - eni,
    {
        let pen = &prev.enums[eni];
        match find_enum(next, pen.name_id) {
            None => {
                proof {
                    if eq {
                        assert(next.enums@[eni as int].name_id == pen.name_id);
                        assert(has_enum(next, pen.name_id));
                    }
                    if ext {
                        assert(enum_preserved_in(&prev.enums@[eni as int], next));
                        let j = choose|j: int| 0 <= j < next.enums@.len()
                            && (#[trigger] next.enums@[j]).name_id == pen.name_id;
                        assert(has_enum(next, pen.name_id));
                    }
                }
                push_change(&mut changes, Change {
                    kind: ChangeKind::EnumRemoved,
                    target_id: pen.name_id,
                    sub_id: 0,
                    breaking: true,
                });
            },
            Some(nj) => {
                let nen = &next.enums[nj];
                proof {
                    if eq {
                        assert(next.enums@[eni as int].name_id == pen.name_id);
                        assert(nj as int == eni as int);
                        assert(pen.variants@ =~= nen.variants@);
                    }
                }
                if !vecs_equal_u64(&pen.variants, &nen.variants) {
                    let removes = enum_removes_variant(pen, nen);
                    proof {
                        if ext {
                            assert(enum_preserved_in(&prev.enums@[eni as int], next));
                            let j2 = choose|j2: int| 0 <= j2 < next.enums@.len()
                                && (#[trigger] next.enums@[j2]).name_id == pen.name_id
                                && (forall|k: int| 0 <= k < pen.variants@.len() ==>
                                    has_variant(&next.enums@[j2], #[trigger] pen.variants@[k]));
                            assert(j2 == nj as int);
                            assert(!removes);
                        }
                    }
                    push_change(&mut changes, Change {
                        kind: ChangeKind::EnumVariantsChanged,
                        target_id: pen.name_id,
                        sub_id: 0,
                        breaking: removes,
                    });
                    proof {
                        if !diff_is_breaking(changes@) {
                            assert(!removes);
                            assert(next.enums@[nj as int].name_id == pen.name_id);
                            assert(enum_preserved_in(&prev.enums@[eni as int], next));
                        }
                    }
                } else {
                    proof {
                        assert(pen.variants@ =~= nen.variants@);
                        assert forall|k: int| 0 <= k < pen.variants@.len() implies
                            has_variant(nen, #[trigger] pen.variants@[k])
                        by {
                            assert(nen.variants@[k] == pen.variants@[k]);
                        };
                        assert(next.enums@[nj as int].name_id == pen.name_id);
                        assert(enum_preserved_in(&prev.enums@[eni as int], next));
                    }
                }
            },
        }
        eni = eni + 1;
    }

    proof {
        assert(all_enums_preserved(prev, next) || diff_is_breaking(changes@));
    }

    // --- Pass 4: Enum additions (always non-breaking) ---
    let mut neni: usize = 0;
    while neni < next.enums.len()
        invariant
            0 <= neni <= next.enums@.len(),
            schema_well_formed(prev),
            schema_well_formed(next),
            eq == schemas_equal(prev, next),
            ext == is_pure_extension_full(prev, next),
            eq ==> changes@.len() == 0,
            ext ==> !diff_is_breaking(changes@),
            prev.domain == next.domain || diff_is_breaking(changes@),
            all_entities_preserved(prev, next) || diff_is_breaking(changes@),
            all_enums_preserved(prev, next) || diff_is_breaking(changes@),
            forall|r: u64| count_removed(changes@, r) == 0,
            forall|r: u64| count_added(changes@, r) == 0,
            forall|k: int| 0 <= k < changes@.len() ==> changes@[k].kind != ChangeKind::RuleRemoved,
        decreases next.enums@.len() - neni,
    {
        let nen = &next.enums[neni];
        if find_enum(prev, nen.name_id).is_none() {
            proof {
                if eq {
                    assert(prev.enums@[neni as int].name_id == nen.name_id);
                    assert(has_enum(prev, nen.name_id));
                }
            }
            push_change(&mut changes, Change {
                kind: ChangeKind::EnumAdded,
                target_id: nen.name_id,
                sub_id: 0,
                breaking: false,
            });
        }
        neni = neni + 1;
    }

    // --- Pass 5: Exact multiset rule diff (`rule-removed` / `rule-added`) ---
    diff_rules(&prev.rules, &next.rules, &mut changes);

    changes
}

/// Corollary 1: Reflexivity (`diff_schema_summaries(s, s)` is empty and non-breaking).
pub fn diff_reflexive(s: &SchemaModel) -> (changes: Vec<Change>)
    requires
        schema_well_formed(s),
    ensures
        changes@.len() == 0,
        !diff_is_breaking(changes@),
{
    diff_schema_summaries(s, s)
}

/// Old and new digest of one piece of metadata present in both summaries.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct MetadataPair {
    pub item_id: u64,
    pub old: u64,
    pub new: u64,
}

/// Every piece of metadata is the same on both sides.
pub open spec fn metadata_equal(pairs: Seq<MetadataPair>) -> bool {
    forall|i: int| 0 <= i < pairs.len() ==> (#[trigger] pairs[i]).old == pairs[i].new
}

/// Metadata diff mirroring the `introspect.rs::diff_metadata` calls: reports every
/// difference, reports nothing else, and is never breaking.
pub fn diff_metadata(pairs: &Vec<MetadataPair>) -> (changes: Vec<Change>)
    ensures
        metadata_equal(pairs@) <==> changes@.len() == 0,
        !diff_is_breaking(changes@),
{
    let mut changes: Vec<Change> = Vec::new();
    let mut i: usize = 0;
    while i < pairs.len()
        invariant
            0 <= i <= pairs@.len(),
            changes@.len() == 0 <==>
                (forall|k: int| 0 <= k < i ==> (#[trigger] pairs@[k]).old == pairs@[k].new),
            !diff_is_breaking(changes@),
        decreases pairs@.len() - i,
    {
        let pair = pairs[i];
        if pair.old != pair.new {
            push_change(&mut changes, Change {
                kind: ChangeKind::MetadataChanged,
                target_id: pair.item_id,
                sub_id: 0,
                breaking: false,
            });
            assert(pairs@[i as int].old != pairs@[i as int].new);
        }
        i = i + 1;
    }
    changes
}

/// Joining two diffs is breaking iff one of them is.
pub proof fn lemma_breaking_of_concat(a: Seq<Change>, b: Seq<Change>)
    ensures
        diff_is_breaking(a + b) <==> (diff_is_breaking(a) || diff_is_breaking(b)),
{
    let joined = a + b;
    if diff_is_breaking(a) {
        let i = choose|i: int| 0 <= i < a.len() && (#[trigger] a[i]).breaking;
        assert(joined[i] == a[i]);
    }
    if diff_is_breaking(b) {
        let i = choose|i: int| 0 <= i < b.len() && (#[trigger] b[i]).breaking;
        assert(joined[a.len() + i] == b[i]);
    }
    if diff_is_breaking(joined) {
        let i = choose|i: int| 0 <= i < joined.len() && (#[trigger] joined[i]).breaking;
        if i < a.len() {
            assert(a[i].breaking);
        } else {
            assert(b[i - a.len()].breaking);
        }
    }
}

/// The complete diff: the schema, its reusable types (compared like entities) and metadata.
pub fn diff_summaries_with_types_and_metadata(
    prev: &SchemaModel,
    next: &SchemaModel,
    prev_types: &SchemaModel,
    next_types: &SchemaModel,
    metadata: &Vec<MetadataPair>,
) -> (changes: Vec<Change>)
    requires
        schema_well_formed(prev),
        schema_well_formed(next),
        schema_well_formed(prev_types),
        schema_well_formed(next_types),
    ensures
        (schemas_equal(prev, next) && schemas_equal(prev_types, next_types)
            && metadata_equal(metadata@)) ==> changes@.len() == 0,
        !metadata_equal(metadata@) ==> changes@.len() > 0,
        diff_is_breaking(changes@) <==> !(is_pure_extension_full(prev, next)
            && is_pure_extension_full(prev_types, next_types)),
{
    let mut changes = diff_schema_summaries(prev, next);
    let mut type_changes = diff_schema_summaries(prev_types, next_types);
    let mut metadata_changes = diff_metadata(metadata);
    proof {
        lemma_breaking_of_concat(changes@, type_changes@);
        lemma_breaking_of_concat(changes@ + type_changes@, metadata_changes@);
    }
    changes.append(&mut type_changes);
    changes.append(&mut metadata_changes);
    changes
}

} // verus!
