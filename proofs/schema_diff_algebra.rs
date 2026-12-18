//! Formal verification of structural schema diff algebra: reflexivity, breaking-change
//! soundness, and additive monotonicity.
//!
//! Models the core structural subset of `crates/datjit-core/src/introspect.rs::diff_schema_summaries`
//! (entities, fields, field types, enums, and enum variants). Full `diff_schema_summaries`
//! additionally tracks `domain-changed`, multiset `rule-removed`/`rule-added`,
//! `field-decorators-changed`, and `volume-changed`.
//!
//! Proven properties:
//! 1. **Reflexivity**: `diff_schema_summaries(s, s)` produces ZERO changes and is non-breaking.
//! 2. **Breaking-change soundness**:
//!    - Removing an entity from `prev` ALWAYS sets `diff_is_breaking(changes) == true`.
//!    - Removing a field from a surviving entity ALWAYS sets `diff_is_breaking(changes) == true`.
//!    - Changing the type of an existing field ALWAYS sets `diff_is_breaking(changes) == true`.
//!    - Removing an enum or removing a variant from a surviving enum ALWAYS sets `diff_is_breaking(changes) == true`.
//! 3. **Additive monotonicity**: pure extensions (adding new entities, fields, enums, or
//!    enum variants while preserving all existing entities, field types, enums, and variants)
//!    NEVER break (`diff_is_breaking(changes) == false`).

use vstd::prelude::*;

verus! {

/// Canonical field signature (unique field id + type id).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FieldSig {
    pub name_id: u64,
    pub type_id: u64,
}

/// Canonical entity signature (unique entity id + fields with unique names).
pub struct EntitySig {
    pub name_id: u64,
    pub fields: Vec<FieldSig>,
}

/// Canonical enum signature (unique enum id + variant ids).
pub struct EnumSig {
    pub name_id: u64,
    pub variants: Vec<u64>,
}

/// Canonical schema summary for structural diffing.
pub struct SchemaModel {
    pub entities: Vec<EntitySig>,
    pub enums: Vec<EnumSig>,
}

/// Classification of a single schema diff entry.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    EntityRemoved,
    EntityAdded,
    FieldRemoved,
    FieldAdded,
    FieldTypeChanged,
    EnumRemoved,
    EnumAdded,
    EnumVariantRemoved,
    EnumVariantAdded,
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

/// Purely additive extension relation `prev <= next`:
/// every entity, field+type, enum, and enum variant in `prev` is preserved in `next`.
pub open spec fn is_pure_extension(prev: &SchemaModel, next: &SchemaModel) -> bool {
    all_entities_preserved(prev, next) && all_enums_preserved(prev, next)
}

/// Whether any change in `changes` is marked breaking.
pub open spec fn diff_is_breaking(changes: Seq<Change>) -> bool {
    exists|i: int| 0 <= i < changes.len() && (#[trigger] changes[i]).breaking
}

/// Structural equality of two schemas (same entities/fields/enums/variants in order).
pub open spec fn schemas_equal(a: &SchemaModel, b: &SchemaModel) -> bool {
    a.entities@.len() == b.entities@.len()
    && (forall|i: int| 0 <= i < a.entities@.len() ==>
        a.entities@[i].name_id == b.entities@[i].name_id
        && a.entities@[i].fields@ =~= b.entities@[i].fields@)
    && a.enums@.len() == b.enums@.len()
    && (forall|i: int| 0 <= i < a.enums@.len() ==>
        a.enums@[i].name_id == b.enums@[i].name_id
        && a.enums@[i].variants@ =~= b.enums@[i].variants@)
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

/// Helper pushing a change while explicitly proving `diff_is_breaking` monotonicity.
fn push_change(changes: &mut Vec<Change>, c: Change)
    ensures
        final(changes)@ == old(changes)@.push(c),
        diff_is_breaking(old(changes)@) ==> diff_is_breaking(final(changes)@),
        c.breaking ==> diff_is_breaking(final(changes)@),
        (!diff_is_breaking(old(changes)@) && !c.breaking) ==> !diff_is_breaking(final(changes)@),
{
    let ghost prev_cs = changes@;
    changes.push(c);
    proof {
        lemma_push_preserves_breaking(prev_cs, c);
    }
}

/// Verified structural schema diff mirroring the entity/field/enum subset of
/// `introspect.rs::diff_schema_summaries`.
///
/// Proves ALL THREE algebraic laws:
/// 1. **Reflexivity**: `schemas_equal(prev, next) ==> changes.len() == 0 && !diff_is_breaking(changes)`.
/// 2. **Breaking-change soundness**: `!is_pure_extension(prev, next) ==> diff_is_breaking(changes)`.
/// 3. **Additive monotonicity**: `is_pure_extension(prev, next) ==> !diff_is_breaking(changes)`.
pub fn diff_schema_summaries(prev: &SchemaModel, next: &SchemaModel) -> (changes: Vec<Change>)
    requires
        schema_well_formed(prev),
        schema_well_formed(next),
    ensures
        schemas_equal(prev, next) ==> changes@.len() == 0,
        diff_is_breaking(changes@) <==> !is_pure_extension(prev, next),
{
    let mut changes: Vec<Change> = Vec::new();
    let ghost eq = schemas_equal(prev, next);
    let ghost ext = is_pure_extension(prev, next);

    // --- Pass 1: Entity removals, field removals, and field type changes ---
    let mut ei: usize = 0;
    while ei < prev.entities.len()
        invariant
            0 <= ei <= prev.entities@.len(),
            schema_well_formed(prev),
            schema_well_formed(next),
            eq == schemas_equal(prev, next),
            ext == is_pure_extension(prev, next),
            eq ==> changes@.len() == 0,
            ext ==> !diff_is_breaking(changes@),
            forall|a: int| 0 <= a < ei ==>
                entity_preserved_in(#[trigger] &prev.entities@[a], next) || diff_is_breaking(changes@),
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
                        ext == is_pure_extension(prev, next),
                        eq ==> (nj as int == ei as int && pe.fields@ =~= ne.fields@),
                        eq ==> changes@.len() == 0,
                        ext ==> !diff_is_breaking(changes@),
                        forall|a: int| 0 <= a < ei ==>
                            entity_preserved_in(#[trigger] &prev.entities@[a], next)
                            || diff_is_breaking(changes@),
                        forall|k: int| 0 <= k < fi ==>
                            has_field_with_type(
                                ne,
                                (#[trigger] pe.fields@[k]).name_id,
                                pe.fields@[k].type_id,
                            ) || diff_is_breaking(changes@),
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

    // --- Pass 2: Entity additions and field additions (always non-breaking) ---
    let mut nei: usize = 0;
    while nei < next.entities.len()
        invariant
            0 <= nei <= next.entities@.len(),
            schema_well_formed(prev),
            schema_well_formed(next),
            eq == schemas_equal(prev, next),
            ext == is_pure_extension(prev, next),
            eq ==> changes@.len() == 0,
            ext ==> !diff_is_breaking(changes@),
            all_entities_preserved(prev, next) || diff_is_breaking(changes@),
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
                        ext == is_pure_extension(prev, next),
                        eq ==> (pj as int == nei as int && pe.fields@ =~= ne.fields@),
                        eq ==> changes@.len() == 0,
                        ext ==> !diff_is_breaking(changes@),
                        all_entities_preserved(prev, next) || diff_is_breaking(changes@),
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
            },
        }
        nei = nei + 1;
    }

    // --- Pass 3: Enum removals and variant removals ---
    let mut eni: usize = 0;
    while eni < prev.enums.len()
        invariant
            0 <= eni <= prev.enums@.len(),
            schema_well_formed(prev),
            schema_well_formed(next),
            eq == schemas_equal(prev, next),
            ext == is_pure_extension(prev, next),
            eq ==> changes@.len() == 0,
            ext ==> !diff_is_breaking(changes@),
            all_entities_preserved(prev, next) || diff_is_breaking(changes@),
            forall|a: int| 0 <= a < eni ==>
                enum_preserved_in(#[trigger] &prev.enums@[a], next) || diff_is_breaking(changes@),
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
                    }
                }
                let mut vi: usize = 0;
                while vi < pen.variants.len()
                    invariant
                        0 <= vi <= pen.variants@.len(),
                        0 <= eni < prev.enums@.len(),
                        0 <= nj < next.enums@.len(),
                        pen == &prev.enums@[eni as int],
                        nen == &next.enums@[nj as int],
                        nen.name_id == pen.name_id,
                        schema_well_formed(prev),
                        schema_well_formed(next),
                        eq == schemas_equal(prev, next),
                        ext == is_pure_extension(prev, next),
                        eq ==> (nj as int == eni as int && pen.variants@ =~= nen.variants@),
                        eq ==> changes@.len() == 0,
                        ext ==> !diff_is_breaking(changes@),
                        all_entities_preserved(prev, next) || diff_is_breaking(changes@),
                        forall|a: int| 0 <= a < eni ==>
                            enum_preserved_in(#[trigger] &prev.enums@[a], next)
                            || diff_is_breaking(changes@),
                        forall|k: int| 0 <= k < vi ==>
                            has_variant(nen, #[trigger] pen.variants@[k]) || diff_is_breaking(changes@),
                    decreases pen.variants@.len() - vi,
                {
                    let vid = pen.variants[vi];
                    if !contains_variant(nen, vid) {
                        proof {
                            if eq {
                                assert(nen.variants@[vi as int] == vid);
                                assert(has_variant(nen, vid));
                            }
                            if ext {
                                assert(enum_preserved_in(&prev.enums@[eni as int], next));
                                let j2 = choose|j2: int| 0 <= j2 < next.enums@.len()
                                    && (#[trigger] next.enums@[j2]).name_id == pen.name_id
                                    && (forall|k: int| 0 <= k < pen.variants@.len() ==>
                                        has_variant(&next.enums@[j2], #[trigger] pen.variants@[k]));
                                assert(j2 == nj as int);
                                assert(has_variant(nen, vid));
                            }
                        }
                        push_change(&mut changes, Change {
                            kind: ChangeKind::EnumVariantRemoved,
                            target_id: pen.name_id,
                            sub_id: vid,
                            breaking: true,
                        });
                    }
                    vi = vi + 1;
                }
                proof {
                    if !diff_is_breaking(changes@) {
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

    // --- Pass 4: Enum additions and variant additions (always non-breaking) ---
    let mut neni: usize = 0;
    while neni < next.enums.len()
        invariant
            0 <= neni <= next.enums@.len(),
            schema_well_formed(prev),
            schema_well_formed(next),
            eq == schemas_equal(prev, next),
            ext == is_pure_extension(prev, next),
            eq ==> changes@.len() == 0,
            ext ==> !diff_is_breaking(changes@),
            all_entities_preserved(prev, next) || diff_is_breaking(changes@),
            all_enums_preserved(prev, next) || diff_is_breaking(changes@),
        decreases next.enums@.len() - neni,
    {
        let nen = &next.enums[neni];
        match find_enum(prev, nen.name_id) {
            None => {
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
            },
            Some(pj) => {
                let pen = &prev.enums[pj];
                proof {
                    if eq {
                        assert(prev.enums@[neni as int].name_id == nen.name_id);
                        assert(pj as int == neni as int);
                    }
                }
                let mut nvi: usize = 0;
                while nvi < nen.variants.len()
                    invariant
                        0 <= nvi <= nen.variants@.len(),
                        0 <= neni < next.enums@.len(),
                        0 <= pj < prev.enums@.len(),
                        nen == &next.enums@[neni as int],
                        pen == &prev.enums@[pj as int],
                        schema_well_formed(prev),
                        schema_well_formed(next),
                        eq == schemas_equal(prev, next),
                        ext == is_pure_extension(prev, next),
                        eq ==> (pj as int == neni as int && pen.variants@ =~= nen.variants@),
                        eq ==> changes@.len() == 0,
                        ext ==> !diff_is_breaking(changes@),
                        all_entities_preserved(prev, next) || diff_is_breaking(changes@),
                        all_enums_preserved(prev, next) || diff_is_breaking(changes@),
                    decreases nen.variants@.len() - nvi,
                {
                    let vid = nen.variants[nvi];
                    if !contains_variant(pen, vid) {
                        proof {
                            if eq {
                                assert(pen.variants@[nvi as int] == vid);
                                assert(has_variant(pen, vid));
                            }
                        }
                        push_change(&mut changes, Change {
                            kind: ChangeKind::EnumVariantAdded,
                            target_id: nen.name_id,
                            sub_id: vid,
                            breaking: false,
                        });
                    }
                    nvi = nvi + 1;
                }
            },
        }
        neni = neni + 1;
    }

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

} // verus!
