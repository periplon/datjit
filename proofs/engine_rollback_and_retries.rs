//! Formal verification of transactional snapshot/restore rollback, bounded `@unique`
//! retries, and `@strict` row-retry transactions across multi-row generation.
//!
//! Models `crates/datjit-generator/src/context.rs` (`begin_attempt`, `rollback_attempt`,
//! `snapshot_entity_counters`, `restore_entity_counters`, `check_and_insert_unique`,
//! `next_counter`) and `crates/datjit-generator/src/engine.rs`
//! (`MAX_UNIQUE_ATTEMPTS = 20_000`, `MAX_ROW_RETRIES = 1000`, row commit loop).
//!
//! Proven properties:
//! 1. **Undo-log rollback & frame isolation**: replaying an undo log of any length backwards
//!    recovers entity `e`'s exact unique sets from before the attempt (`rollback_attempt`), and
//!    restoring the counter snapshot recovers its counters, while every other entity
//!    `e' != e` is bit-for-bit untouched.
//! 2. **Bounded `@unique` retry loop (`MAX_UNIQUE_ATTEMPTS = 20_000`)**:
//!    - `None` (SQL `NULL`) is exempt from uniqueness collisions with **0 state mutations**.
//!    - Non-null success inserts a value strictly absent before the call, preserving
//!      duplicate-free unique sets.
//!    - Exhaustion after `MAX_UNIQUE_ATTEMPTS + 1` collisions returns `Err` with **0 mutations**.
//! 3. **Bounded `@strict` row retry transaction (`MAX_ROW_RETRIES = 1000`)**:
//!    - Failed attempts roll back BOTH `unique_sets` and `counters` for entity `e` with
//!      **zero ghost unique leakage** and **zero counter drift**.
//!    - Committed rows advance `seq` by exact `+1` (regardless of how many attempts rolled back)
//!      and insert at most one fresh non-null unique value.
//! 4. **Multi-row entity theorem (`generate_entity_rows`)**:
//!    - Across `N` committed rows, ALL non-null `@unique` values are **pairwise distinct**,
//!      AND `seq` counters have **zero gaps** (`rows[i].seq_val == i + 1` for all `0 <= i < N`).
//!
//! Scope: `rule_ok` stands for the whole verdict on an attempt (rules, `unique(...)` keys and
//! `@unique` on final values); its own insertions go through the same undo log. An attempt may
//! draw the whole row or, after `MAX_WHOLE_ROWS` attempts, only the fields that the violated rule
//! reads (`repair.rs`), and may be preceded by a check of those fields alone; each of them is
//! rolled back like any other attempt, but which fields are drawn is not modelled. The counters
//! include those of `{seq}` patterns inside types. The smaller budgets used with a live LLM
//! follow the same loops. The work limit (`work.rs`), which can end any loop earlier with an
//! error, is not modelled.

use vstd::prelude::*;

verus! {

pub const MAX_ROW_RETRIES: usize = 1000;
pub const MAX_UNIQUE_ATTEMPTS: usize = 20_000;

/// Executable per-run generation state indexed by `[entity][field]`.
pub struct EngineState {
    pub unique_sets: Vec<Vec<Vec<u64>>>,
    pub counters: Vec<Vec<u64>>,
}

/// One value the current attempt added to unique set `f` (`context.rs::UniqueInsertion`;
/// the entity is fixed within an attempt).
pub struct UniqueInsertion {
    pub f: usize,
    pub v: u64,
}

/// Snapshot of a single entity's per-field counters.
pub struct CounterSnapshot {
    pub fields: Vec<u64>,
}

/// A single `@strict` row generation attempt (candidate stream for `@unique` + rule verdict).
pub struct RowAttempt {
    pub unique_cands: Vec<Option<u64>>,
    pub rule_ok: bool,
}

/// Committed row output tracking sequential counter value and `@unique` field value.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct CommittedRow {
    pub seq_val: u64,
    pub unique_val: Option<u64>,
}

/// Membership predicate for a `Seq<u64>`.
pub open spec fn seq_has(s: Seq<u64>, v: u64) -> bool {
    exists|i: int| 0 <= i < s.len() && s[i] == v
}

/// No duplicate entries in a `Seq<u64>`.
pub open spec fn seq_no_dups(s: Seq<u64>) -> bool {
    forall|i: int, j: int| 0 <= i < s.len() && 0 <= j < s.len() && i != j ==> s[i] != s[j]
}

/// Rectangular shape invariant for `EngineState`.
pub open spec fn state_wf(st: &EngineState, num_entities: nat, num_fields: nat) -> bool {
    st.unique_sets@.len() == num_entities
    && st.counters@.len() == num_entities
    && (forall|e: int| 0 <= e < num_entities ==> (#[trigger] st.unique_sets@[e])@.len() == num_fields)
    && (forall|e: int| 0 <= e < num_entities ==> (#[trigger] st.counters@[e])@.len() == num_fields)
}

/// Spec view of entity `e`, field `f`'s unique set.
pub open spec fn u_view(st: &EngineState, e: int, f: int) -> Seq<u64> {
    st.unique_sets@[e]@[f]@
}

/// Spec view of entity `e`, field `f`'s counter.
pub open spec fn c_view(st: &EngineState, e: int, f: int) -> u64 {
    st.counters@[e]@[f]
}

/// Exact equality of entity `e`'s unique sets between two states.
pub open spec fn entity_unique_eq(a: &EngineState, b: &EngineState, e: int, num_fields: nat) -> bool {
    forall|f: int| 0 <= f < num_fields ==> u_view(a, e, f) == u_view(b, e, f)
}

/// Exact equality of entity `e`'s counters between two states.
pub open spec fn entity_counters_eq(a: &EngineState, b: &EngineState, e: int, num_fields: nat) -> bool {
    forall|f: int| 0 <= f < num_fields ==> c_view(a, e, f) == c_view(b, e, f)
}

/// Frame isolation: every entity `e' != e` is identical across `a` and `b`.
pub open spec fn other_entities_unchanged(
    a: &EngineState,
    b: &EngineState,
    e: int,
    num_entities: nat,
    num_fields: nat,
) -> bool {
    (forall|e2: int, f: int| 0 <= e2 < num_entities && e2 != e && 0 <= f < num_fields ==>
        u_view(a, e2, f) == u_view(b, e2, f))
    && (forall|e2: int, f: int| 0 <= e2 < num_entities && e2 != e && 0 <= f < num_fields ==>
        c_view(a, e2, f) == c_view(b, e2, f))
}

fn clone_vec_u64(src: &Vec<u64>) -> (dst: Vec<u64>)
    ensures
        dst@ == src@,
{
    let mut dst: Vec<u64> = Vec::new();
    let mut i: usize = 0;
    while i < src.len()
        invariant
            0 <= i <= src@.len(),
            dst@.len() == i,
            forall|k: int| 0 <= k < i ==> dst@[k] == src@[k],
        decreases src@.len() - i,
    {
        dst.push(src[i]);
        i = i + 1;
    }
    proof {
        assert(dst@ =~= src@);
    }
    dst
}

fn contains_u64(s: &Vec<u64>, v: u64) -> (found: bool)
    ensures
        found == seq_has(s@, v),
{
    let mut i: usize = 0;
    while i < s.len()
        invariant
            0 <= i <= s@.len(),
            forall|k: int| 0 <= k < i ==> s@[k] != v,
        decreases s@.len() - i,
    {
        if s[i] == v {
            return true;
        }
        i = i + 1;
    }
    false
}

/// Entity `e`'s unique sets as one sequence per field.
pub open spec fn ent_view(st: &EngineState, e: int, num_fields: nat) -> Seq<Seq<u64>> {
    Seq::new(num_fields, |f: int| u_view(st, e, f))
}

/// The unique sets obtained by performing the insertions in `log`, in order, on `base`.
pub open spec fn replay(base: Seq<Seq<u64>>, log: Seq<UniqueInsertion>) -> Seq<Seq<u64>>
    decreases log.len(),
{
    if log.len() == 0 {
        base
    } else {
        let prev = replay(base, log.drop_last());
        let last = log.last();
        prev.update(last.f as int, prev[last.f as int].push(last.v))
    }
}

/// Every logged insertion targets an existing field.
pub open spec fn log_wf(log: Seq<UniqueInsertion>, num_fields: nat) -> bool {
    forall|i: int| 0 <= i < log.len() ==> (#[trigger] log[i]).f < num_fields
}

/// Logging nothing, or one more insertion, extends `replay` by exactly that insertion.
proof fn lemma_replay_step(base: Seq<Seq<u64>>, before: Seq<UniqueInsertion>, after: Seq<UniqueInsertion>)
    ensures
        before.len() == 0 ==> replay(base, before) == base,
        after.len() == before.len() + 1 && after.drop_last() =~= before ==>
            replay(base, after) == replay(base, before).update(
                after.last().f as int,
                replay(base, before)[after.last().f as int].push(after.last().v),
            ),
{
    if after.len() == before.len() + 1 && after.drop_last() =~= before {
        assert(after.drop_last() == before);
    }
}

proof fn lemma_replay_len(base: Seq<Seq<u64>>, log: Seq<UniqueInsertion>)
    ensures
        replay(base, log).len() == base.len(),
    decreases log.len(),
{
    if log.len() > 0 {
        lemma_replay_len(base, log.drop_last());
    }
}

/// Modelling device: replace one nested set of the executable state.
fn set_unique_field(
    st: &mut EngineState,
    e: usize,
    f: usize,
    set_f: Vec<u64>,
    Ghost(num_entities): Ghost<nat>,
    Ghost(num_fields): Ghost<nat>,
)
    requires
        state_wf(old(st), num_entities, num_fields),
        e < num_entities,
        f < num_fields,
    ensures
        state_wf(final(st), num_entities, num_fields),
        u_view(final(st), e as int, f as int) == set_f@,
        forall|f2: int| 0 <= f2 < num_fields && f2 != f as int ==>
            u_view(final(st), e as int, f2) == u_view(old(st), e as int, f2),
        entity_counters_eq(old(st), final(st), e as int, num_fields),
        other_entities_unchanged(old(st), final(st), e as int, num_entities, num_fields),
{
    let ent = &st.unique_sets[e];
    let mut fields: Vec<Vec<u64>> = Vec::new();
    let mut k: usize = 0;
    while k < ent.len()
        invariant
            0 <= k <= ent@.len(),
            ent == &st.unique_sets@[e as int],
            ent@.len() == num_fields,
            fields@.len() == k,
            forall|j: int| 0 <= j < k ==> fields@[j]@ == u_view(st, e as int, j),
        decreases ent@.len() - k,
    {
        let cloned = clone_vec_u64(&ent[k]);
        fields.push(cloned);
        proof {
            assert(fields@[k as int]@ == ent@[k as int]@);
            assert(ent@[k as int]@ == u_view(st, e as int, k as int));
        }
        k = k + 1;
    }
    fields.set(f, set_f);
    st.unique_sets.set(e, fields);
}

/// Undo every insertion of the current attempt, newest first (`context.rs::rollback_attempt`).
///
/// The code removes each logged value from a `HashSet`. In this ordered model the value logged
/// last is the last element of its set, so removing it is a pop.
///
/// Proves that the sets return to `base` for a log of ANY length, and frame isolation (all
/// `e' != e` and all counters untouched).
pub fn rollback_attempt(
    st: &mut EngineState,
    e: usize,
    log: Vec<UniqueInsertion>,
    Ghost(base): Ghost<Seq<Seq<u64>>>,
    Ghost(num_entities): Ghost<nat>,
    Ghost(num_fields): Ghost<nat>,
)
    requires
        state_wf(old(st), num_entities, num_fields),
        e < num_entities,
        base.len() == num_fields,
        log_wf(log@, num_fields),
        ent_view(old(st), e as int, num_fields) =~= replay(base, log@),
    ensures
        state_wf(final(st), num_entities, num_fields),
        ent_view(final(st), e as int, num_fields) =~= base,
        forall|f: int| 0 <= f < num_fields ==> u_view(final(st), e as int, f) == base[f],
        entity_counters_eq(old(st), final(st), e as int, num_fields),
        other_entities_unchanged(old(st), final(st), e as int, num_entities, num_fields),
{
    let mut log = log;
    while log.len() > 0
        invariant
            state_wf(st, num_entities, num_fields),
            e < num_entities,
            base.len() == num_fields,
            log_wf(log@, num_fields),
            ent_view(st, e as int, num_fields) =~= replay(base, log@),
            entity_counters_eq(old(st), st, e as int, num_fields),
            other_entities_unchanged(old(st), st, e as int, num_entities, num_fields),
        decreases log@.len(),
    {
        let ghost before = log@;
        let ghost view_before = ent_view(st, e as int, num_fields);
        let ghost prev = replay(base, before.drop_last());
        proof {
            lemma_replay_len(base, before.drop_last());
            assert(before[before.len() - 1].f < num_fields);
        }
        let Some(last) = log.pop() else {
            return;
        };
        let f = last.f;
        proof {
            assert(log@ =~= before.drop_last());
            assert(view_before[f as int] == prev[f as int].push(last.v));
            assert(view_before[f as int] == u_view(st, e as int, f as int));
        }
        let mut set_f = clone_vec_u64(&st.unique_sets[e][f]);
        let _ = set_f.pop();
        proof {
            assert(set_f@ =~= prev[f as int]);
        }
        set_unique_field(st, e, f, set_f, Ghost(num_entities), Ghost(num_fields));
        proof {
            assert forall|k: int| 0 <= k < num_fields implies
                ent_view(st, e as int, num_fields)[k] == prev[k]
            by {
                if k != f as int {
                    assert(view_before[k] == prev[k]);
                }
            };
        }
    }
    proof {
        assert forall|f: int| 0 <= f < num_fields implies u_view(st, e as int, f) == base[f] by {
            assert(ent_view(st, e as int, num_fields)[f] == u_view(st, e as int, f));
        };
    }
}

/// Capture a snapshot of entity `e`'s counters (`context.rs::snapshot_entity_counters`).
pub fn snapshot_entity_counters(
    st: &EngineState,
    e: usize,
    Ghost(num_entities): Ghost<nat>,
    Ghost(num_fields): Ghost<nat>,
) -> (snap: CounterSnapshot)
    requires
        state_wf(st, num_entities, num_fields),
        e < num_entities,
    ensures
        snap.fields@.len() == num_fields,
        forall|f: int| 0 <= f < num_fields ==> snap.fields@[f] == c_view(st, e as int, f),
{
    let fields = clone_vec_u64(&st.counters[e]);
    CounterSnapshot { fields }
}

/// Restore entity `e`'s counters from `snap` (`context.rs::restore_entity_counters`).
///
/// Proves exact restoration of `e`'s counters AND frame isolation (all `e' != e` and all unique sets untouched).
pub fn restore_entity_counters(
    st: &mut EngineState,
    e: usize,
    snap: CounterSnapshot,
    Ghost(num_entities): Ghost<nat>,
    Ghost(num_fields): Ghost<nat>,
)
    requires
        state_wf(old(st), num_entities, num_fields),
        e < num_entities,
        snap.fields@.len() == num_fields,
    ensures
        state_wf(final(st), num_entities, num_fields),
        forall|f: int| 0 <= f < num_fields ==> c_view(final(st), e as int, f) == snap.fields@[f],
        entity_unique_eq(old(st), final(st), e as int, num_fields),
        other_entities_unchanged(old(st), final(st), e as int, num_entities, num_fields),
{
    st.counters.set(e, snap.fields);
}

/// Rollback round-trip executable check: incrementing a counter and inserting a unique value on
/// `e`, then rolling both back, recovers `e`'s exact original state while keeping every other
/// entity `e' != e` completely untouched.
pub fn verify_rollback_roundtrip(
    st: &mut EngineState,
    e: usize,
    f: usize,
    probe: u64,
    Ghost(num_entities): Ghost<nat>,
    Ghost(num_fields): Ghost<nat>,
)
    requires
        state_wf(old(st), num_entities, num_fields),
        e < num_entities,
        f < num_fields,
        c_view(old(st), e as int, f as int) < u64::MAX,
    ensures
        state_wf(final(st), num_entities, num_fields),
        entity_unique_eq(old(st), final(st), e as int, num_fields),
        entity_counters_eq(old(st), final(st), e as int, num_fields),
        other_entities_unchanged(old(st), final(st), e as int, num_entities, num_fields),
{
    let mut log: Vec<UniqueInsertion> = Vec::new();
    let ghost base = ent_view(st, e as int, num_fields);
    let c_snap = snapshot_entity_counters(st, e, Ghost(num_entities), Ghost(num_fields));
    let _ = next_counter(st, e, f, Ghost(num_entities), Ghost(num_fields));
    let _ = check_and_insert_unique(st, e, f, Some(probe), &mut log, Ghost(num_entities), Ghost(num_fields));
    proof {
        lemma_replay_step(base, Seq::<UniqueInsertion>::empty(), log@);
        assert(ent_view(st, e as int, num_fields) =~= replay(base, log@));
    }
    rollback_attempt(st, e, log, Ghost(base), Ghost(num_entities), Ghost(num_fields));
    proof {
        assert forall|k: int| 0 <= k < num_fields implies
            u_view(st, e as int, k) == u_view(old(st), e as int, k)
        by {
            assert(ent_view(st, e as int, num_fields)[k] == base[k]);
        };
    }
    restore_entity_counters(st, e, c_snap, Ghost(num_entities), Ghost(num_fields));
}

/// Increment and return the next 1-based counter for `(e, f)` (`context.rs::next_counter`).
pub fn next_counter(
    st: &mut EngineState,
    e: usize,
    f: usize,
    Ghost(num_entities): Ghost<nat>,
    Ghost(num_fields): Ghost<nat>,
) -> (val: u64)
    requires
        state_wf(old(st), num_entities, num_fields),
        e < num_entities,
        f < num_fields,
        c_view(old(st), e as int, f as int) < u64::MAX,
    ensures
        state_wf(final(st), num_entities, num_fields),
        val == c_view(old(st), e as int, f as int) + 1,
        c_view(final(st), e as int, f as int) == val,
        forall|f2: int| 0 <= f2 < num_fields && f2 != f as int ==>
            c_view(final(st), e as int, f2) == c_view(old(st), e as int, f2),
        entity_unique_eq(old(st), final(st), e as int, num_fields),
        other_entities_unchanged(old(st), final(st), e as int, num_entities, num_fields),
{
    let mut ent_counters = clone_vec_u64(&st.counters[e]);
    let next_val = ent_counters[f] + 1;
    ent_counters.set(f, next_val);
    st.counters.set(e, ent_counters);
    next_val
}

/// Check if `value` is unique for `(e, f)` and insert it (`context.rs::check_and_insert_unique`).
///
/// Proves:
/// - `None` (SQL `NULL`) ALWAYS succeeds with **0 mutations**.
/// - `Some(v)` already in set returns `false` with **0 mutations**.
/// - `Some(v)` absent inserts `v`, preserves `seq_no_dups`, and isolates all other fields/entities.
pub fn check_and_insert_unique(
    st: &mut EngineState,
    e: usize,
    f: usize,
    value: Option<u64>,
    log: &mut Vec<UniqueInsertion>,
    Ghost(num_entities): Ghost<nat>,
    Ghost(num_fields): Ghost<nat>,
) -> (inserted: bool)
    requires
        state_wf(old(st), num_entities, num_fields),
        e < num_entities,
        f < num_fields,
    ensures
        state_wf(final(st), num_entities, num_fields),
        final(log)@ == (if inserted && value.is_some() {
            old(log)@.push(UniqueInsertion { f, v: value.unwrap() })
        } else {
            old(log)@
        }),
        entity_counters_eq(old(st), final(st), e as int, num_fields),
        other_entities_unchanged(old(st), final(st), e as int, num_entities, num_fields),
        forall|f2: int| 0 <= f2 < num_fields && f2 != f as int ==>
            u_view(final(st), e as int, f2) == u_view(old(st), e as int, f2),
        match value {
            None => inserted && u_view(final(st), e as int, f as int) == u_view(old(st), e as int, f as int),
            Some(v) => {
                (inserted <==> !seq_has(u_view(old(st), e as int, f as int), v))
                && (if inserted {
                    u_view(final(st), e as int, f as int) == u_view(old(st), e as int, f as int).push(v)
                    && seq_has(u_view(final(st), e as int, f as int), v)
                    && (seq_no_dups(u_view(old(st), e as int, f as int))
                        ==> seq_no_dups(u_view(final(st), e as int, f as int)))
                } else {
                    u_view(final(st), e as int, f as int) == u_view(old(st), e as int, f as int)
                })
            },
        },
{
    let Some(v) = value else {
        return true;
    };

    if contains_u64(&st.unique_sets[e][f], v) {
        return false;
    }

    let mut set_f = clone_vec_u64(&st.unique_sets[e][f]);
    let ghost old_set = set_f@;
    set_f.push(v);
    set_unique_field(st, e, f, set_f, Ghost(num_entities), Ghost(num_fields));
    log.push(UniqueInsertion { f, v });

    proof {
        assert(u_view(st, e as int, f as int) =~= old_set.push(v));
        assert(u_view(st, e as int, f as int)[old_set.len() as int] == v);
        assert(seq_has(u_view(st, e as int, f as int), v));
    }

    true
}

/// Bounded `@unique` retry loop mirroring `engine.rs::generate_row` (`MAX_UNIQUE_ATTEMPTS = 20_000`).
///
/// Proves:
/// 1. Terminates in at most `MAX_UNIQUE_ATTEMPTS + 1` attempts.
/// 2. `candidates[0].is_none()` (NULL) succeeds immediately with **0 mutations**.
/// 3. On `Ok(Some(v))`: `v` was absent from `old_set`, is now inserted (`old_set.push(v)`),
///    preserving `seq_no_dups`.
/// 4. On `Err(attempts)`: `attempts == MAX_UNIQUE_ATTEMPTS + 1`, every candidate collided,
///    and `st` is **completely unchanged** (zero leakage).
pub fn generate_unique_field_bounded(
    st: &mut EngineState,
    e: usize,
    f: usize,
    candidates: &Vec<Option<u64>>,
    log: &mut Vec<UniqueInsertion>,
    Ghost(num_entities): Ghost<nat>,
    Ghost(num_fields): Ghost<nat>,
) -> (res: Result<Option<u64>, usize>)
    requires
        state_wf(old(st), num_entities, num_fields),
        e < num_entities,
        f < num_fields,
        candidates@.len() == MAX_UNIQUE_ATTEMPTS + 1,
    ensures
        state_wf(final(st), num_entities, num_fields),
        entity_counters_eq(old(st), final(st), e as int, num_fields),
        other_entities_unchanged(old(st), final(st), e as int, num_entities, num_fields),
        forall|f2: int| 0 <= f2 < num_fields && f2 != f as int ==>
            u_view(final(st), e as int, f2) == u_view(old(st), e as int, f2),
        candidates@[0].is_none() ==> (
            res == Ok(None::<u64>)
            && u_view(final(st), e as int, f as int) == u_view(old(st), e as int, f as int)
        ),
        match res {
            Ok(None) => {
                u_view(final(st), e as int, f as int) == u_view(old(st), e as int, f as int)
                && final(log)@ == old(log)@
            },
            Ok(Some(v)) => {
                !seq_has(u_view(old(st), e as int, f as int), v)
                && final(log)@ == old(log)@.push(UniqueInsertion { f, v })
                && u_view(final(st), e as int, f as int) == u_view(old(st), e as int, f as int).push(v)
                && seq_has(u_view(final(st), e as int, f as int), v)
                && (seq_no_dups(u_view(old(st), e as int, f as int))
                    ==> seq_no_dups(u_view(final(st), e as int, f as int)))
            },
            Err(attempts) => {
                attempts == MAX_UNIQUE_ATTEMPTS + 1
                && final(log)@ == old(log)@
                && u_view(final(st), e as int, f as int) == u_view(old(st), e as int, f as int)
                && (forall|k: int| 0 <= k <= MAX_UNIQUE_ATTEMPTS ==>
                    candidates@[k].is_some()
                    && seq_has(u_view(old(st), e as int, f as int), candidates@[k].unwrap()))
            },
        },
{
    let mut attempt: usize = 0;

    while attempt <= MAX_UNIQUE_ATTEMPTS
        invariant
            0 <= attempt <= MAX_UNIQUE_ATTEMPTS + 1,
            state_wf(st, num_entities, num_fields),
            e < num_entities,
            f < num_fields,
            candidates@.len() == MAX_UNIQUE_ATTEMPTS + 1,
            log@ == old(log)@,
            entity_unique_eq(old(st), st, e as int, num_fields),
            entity_counters_eq(old(st), st, e as int, num_fields),
            other_entities_unchanged(old(st), st, e as int, num_entities, num_fields),
            forall|k: int| 0 <= k < attempt ==>
                candidates@[k].is_some()
                && seq_has(u_view(old(st), e as int, f as int), candidates@[k].unwrap()),
        decreases (MAX_UNIQUE_ATTEMPTS + 1) - attempt,
    {
        let cand = candidates[attempt];
        if check_and_insert_unique(st, e, f, cand, log, Ghost(num_entities), Ghost(num_fields)) {
            return Ok(cand);
        }
        attempt = attempt + 1;
    }

    Err(attempt)
}

/// Predicate stating every `@unique` candidate in `att` collided with `used`.
pub open spec fn attempt_unique_exhausted(att: &RowAttempt, used: Seq<u64>) -> bool {
    forall|k: int| 0 <= k <= MAX_UNIQUE_ATTEMPTS ==>
        att.unique_cands@[k].is_some()
        && seq_has(used, att.unique_cands@[k].unwrap())
}

/// Predicate stating a row's attempt schedule legitimately failed against unique set `used`:
/// either every attempt's `@strict` rule failed or some attempt exhausted all unique retries.
pub open spec fn row_schedule_failed(attempts: Seq<RowAttempt>, used: Seq<u64>) -> bool {
    (forall|a: int| 0 <= a <= MAX_ROW_RETRIES ==> !(#[trigger] attempts[a]).rule_ok)
    || (exists|a: int| 0 <= a <= MAX_ROW_RETRIES
        && attempt_unique_exhausted(#[trigger] &attempts[a], used))
}

/// Bounded `@strict` row-retry transaction mirroring the row loop in `engine.rs` (`MAX_ROW_RETRIES = 1000`).
///
/// Each attempt snapshots entity `e`'s unique sets and counters, increments `seq_f`, runs
/// `generate_unique_field_bounded` on `unique_f`, and evaluates `rule_ok`:
/// - On `rule_ok == true`: commits the row and returns `Ok(CommittedRow)`.
/// - On `rule_ok == false` (or unique exhaustion): rolls back BOTH `unique_sets` and
///   `counters` for entity `e` from the snapshot!
///
/// Proves:
/// 1. **Frame isolation**: all entities `e' != e` untouched in BOTH `Ok` and `Err`.
/// 2. **Zero ghost leakage, zero counter drift & failure justification on `Err`**: exact pre-call
///    `unique_sets` and `counters` restored for entity `e`, AND either every attempt's rule failed
///    or some attempt exhausted all `MAX_UNIQUE_ATTEMPTS + 1` unique candidates.
/// 3. **Exact +1 counter advance, fresh unique insertion & rule witness on `Ok`**: regardless of
///    how many earlier attempts failed and rolled back, some attempt satisfied `rule_ok`.
pub fn try_commit_row(
    st: &mut EngineState,
    e: usize,
    unique_f: usize,
    seq_f: usize,
    attempts: &Vec<RowAttempt>,
    Ghost(num_entities): Ghost<nat>,
    Ghost(num_fields): Ghost<nat>,
) -> (res: Result<CommittedRow, ()>)
    requires
        state_wf(old(st), num_entities, num_fields),
        e < num_entities,
        unique_f < num_fields,
        seq_f < num_fields,
        c_view(old(st), e as int, seq_f as int) < u64::MAX,
        attempts@.len() == MAX_ROW_RETRIES + 1,
        forall|a: int| 0 <= a <= MAX_ROW_RETRIES ==>
            (#[trigger] attempts@[a]).unique_cands@.len() == MAX_UNIQUE_ATTEMPTS + 1,
    ensures
        state_wf(final(st), num_entities, num_fields),
        other_entities_unchanged(old(st), final(st), e as int, num_entities, num_fields),
        match res {
            Ok(row) => {
                (exists|a: int| 0 <= a <= MAX_ROW_RETRIES && (#[trigger] attempts@[a]).rule_ok)
                && row.seq_val == c_view(old(st), e as int, seq_f as int) + 1
                && c_view(final(st), e as int, seq_f as int) == row.seq_val
                && (forall|f2: int| 0 <= f2 < num_fields && f2 != seq_f as int ==>
                    c_view(final(st), e as int, f2) == c_view(old(st), e as int, f2))
                && (forall|f2: int| 0 <= f2 < num_fields && f2 != unique_f as int ==>
                    u_view(final(st), e as int, f2) =~= u_view(old(st), e as int, f2))
                && match row.unique_val {
                    None => u_view(final(st), e as int, unique_f as int)
                        =~= u_view(old(st), e as int, unique_f as int),
                    Some(v) => {
                        !seq_has(u_view(old(st), e as int, unique_f as int), v)
                        && u_view(final(st), e as int, unique_f as int)
                            =~= u_view(old(st), e as int, unique_f as int).push(v)
                        && seq_has(u_view(final(st), e as int, unique_f as int), v)
                    },
                }
            },
            Err(()) => {
                // Zero ghost unique leakage, zero counter drift, AND non-vacuous failure justification!
                entity_unique_eq(old(st), final(st), e as int, num_fields)
                && entity_counters_eq(old(st), final(st), e as int, num_fields)
                && (
                    (forall|a: int| 0 <= a <= MAX_ROW_RETRIES ==> !(#[trigger] attempts@[a]).rule_ok)
                    || (exists|a: int| 0 <= a <= MAX_ROW_RETRIES
                        && attempt_unique_exhausted(
                            #[trigger] &attempts@[a],
                            u_view(old(st), e as int, unique_f as int),
                        ))
                )
            },
        },
{
    let mut attempt: usize = 0;

    while attempt <= MAX_ROW_RETRIES
        invariant
            0 <= attempt <= MAX_ROW_RETRIES + 1,
            state_wf(st, num_entities, num_fields),
            e < num_entities,
            unique_f < num_fields,
            seq_f < num_fields,
            c_view(old(st), e as int, seq_f as int) < u64::MAX,
            attempts@.len() == MAX_ROW_RETRIES + 1,
            forall|a: int| 0 <= a <= MAX_ROW_RETRIES ==>
                (#[trigger] attempts@[a]).unique_cands@.len() == MAX_UNIQUE_ATTEMPTS + 1,
            forall|a: int| 0 <= a < attempt ==> !(#[trigger] attempts@[a]).rule_ok,
            entity_unique_eq(old(st), st, e as int, num_fields),
            entity_counters_eq(old(st), st, e as int, num_fields),
            other_entities_unchanged(old(st), st, e as int, num_entities, num_fields),
        decreases (MAX_ROW_RETRIES + 1) - attempt,
    {
        let mut log: Vec<UniqueInsertion> = Vec::new();
        let ghost base = ent_view(st, e as int, num_fields);
        proof {
            assert forall|f: int| 0 <= f < num_fields implies
                #[trigger] base[f] == u_view(old(st), e as int, f)
            by {
                assert(u_view(old(st), e as int, f) == u_view(st, e as int, f));
            };
        }
        let c_snap = snapshot_entity_counters(st, e, Ghost(num_entities), Ghost(num_fields));

        let seq_val = next_counter(st, e, seq_f, Ghost(num_entities), Ghost(num_fields));
        let u_res = generate_unique_field_bounded(
            st,
            e,
            unique_f,
            &attempts[attempt].unique_cands,
            &mut log,
            Ghost(num_entities),
            Ghost(num_fields),
        );

        proof {
            lemma_replay_step(base, Seq::<UniqueInsertion>::empty(), log@);
            assert(ent_view(st, e as int, num_fields) =~= replay(base, log@));
        }

        match u_res {
            Err(_) => {
                proof {
                    assert(attempt_unique_exhausted(
                        &attempts@[attempt as int],
                        u_view(old(st), e as int, unique_f as int),
                    ));
                }
                rollback_attempt(st, e, log, Ghost(base), Ghost(num_entities), Ghost(num_fields));
                proof {
                    assert forall|f: int| 0 <= f < num_fields implies
                        u_view(old(st), e as int, f) == u_view(st, e as int, f)
                    by {
                        assert(base[f] == u_view(old(st), e as int, f));
                    };
                }
                restore_entity_counters(st, e, c_snap, Ghost(num_entities), Ghost(num_fields));
                return Err(());
            },
            Ok(unique_val) => {
                if attempts[attempt].rule_ok {
                    proof {
                        assert(attempts@[attempt as int].rule_ok);
                    }
                    return Ok(CommittedRow { seq_val, unique_val });
                } else {
                    rollback_attempt(st, e, log, Ghost(base), Ghost(num_entities), Ghost(num_fields));
                    proof {
                        assert forall|f: int| 0 <= f < num_fields implies
                            u_view(old(st), e as int, f) == u_view(st, e as int, f)
                        by {
                            assert(base[f] == u_view(old(st), e as int, f));
                        };
                    }
                    restore_entity_counters(st, e, c_snap, Ghost(num_entities), Ghost(num_fields));
                }
            },
        }

        attempt = attempt + 1;
    }

    Err(())
}

/// Pairwise distinctness of non-null `@unique` values across committed rows.
pub open spec fn committed_rows_unique(rows: Seq<CommittedRow>) -> bool {
    forall|i: int, j: int|
        0 <= i < rows.len() && 0 <= j < rows.len() && i != j
        && rows[i].unique_val.is_some() && rows[j].unique_val.is_some()
            ==> rows[i].unique_val != rows[j].unique_val
}

/// Multi-row entity generation theorem (row loop in `engine.rs`):
/// across `N = schedules.len()` committed rows (each allowing up to `MAX_ROW_RETRIES`
/// `@strict` rollbacks and `MAX_UNIQUE_ATTEMPTS` `@unique` retries):
/// 1. **Pairwise distinct non-null `@unique` values**: `committed_rows_unique(rows@)`.
/// 2. **Zero counter gaps**: `rows@[i].seq_val == i + 1` for every `0 <= i < N`, and
///    `c_view(final(st), e, seq_f) == N`.
/// 3. **Frame isolation**: all entities `e' != e` remain completely untouched.
pub fn generate_entity_rows(
    st: &mut EngineState,
    e: usize,
    unique_f: usize,
    seq_f: usize,
    schedules: &Vec<Vec<RowAttempt>>,
    Ghost(num_entities): Ghost<nat>,
    Ghost(num_fields): Ghost<nat>,
) -> (res: Result<Vec<CommittedRow>, ()>)
    requires
        state_wf(old(st), num_entities, num_fields),
        e < num_entities,
        unique_f < num_fields,
        seq_f < num_fields,
        c_view(old(st), e as int, seq_f as int) == 0,
        u_view(old(st), e as int, unique_f as int).len() == 0,
        schedules@.len() < u64::MAX as nat,
        forall|r: int| 0 <= r < schedules@.len() ==>
            (#[trigger] schedules@[r])@.len() == MAX_ROW_RETRIES + 1
            && (forall|a: int| 0 <= a <= MAX_ROW_RETRIES ==>
                (#[trigger] schedules@[r]@[a]).unique_cands@.len() == MAX_UNIQUE_ATTEMPTS + 1),
    ensures
        state_wf(final(st), num_entities, num_fields),
        other_entities_unchanged(old(st), final(st), e as int, num_entities, num_fields),
        match res {
            Ok(rows) => {
                rows@.len() == schedules@.len()
                && committed_rows_unique(rows@)
                && (forall|i: int| 0 <= i < rows@.len() ==> rows@[i].seq_val as int == i + 1)
                && c_view(final(st), e as int, seq_f as int) as nat == schedules@.len()
            },
            Err(()) => {
                // Non-vacuous failure justification: some row `r` exhausted all rule retries
                // or exhausted all unique candidates against the committed unique set.
                exists|r: int| 0 <= r < schedules@.len()
                    && row_schedule_failed(
                        (#[trigger] schedules@[r])@,
                        u_view(final(st), e as int, unique_f as int),
                    )
            },
        },
{
    let mut rows: Vec<CommittedRow> = Vec::new();
    let mut r: usize = 0;

    while r < schedules.len()
        invariant
            0 <= r <= schedules@.len(),
            state_wf(st, num_entities, num_fields),
            e < num_entities,
            unique_f < num_fields,
            seq_f < num_fields,
            schedules@.len() < u64::MAX as nat,
            forall|idx: int| 0 <= idx < schedules@.len() ==>
                (#[trigger] schedules@[idx])@.len() == MAX_ROW_RETRIES + 1
                && (forall|a: int| 0 <= a <= MAX_ROW_RETRIES ==>
                    (#[trigger] schedules@[idx]@[a]).unique_cands@.len() == MAX_UNIQUE_ATTEMPTS + 1),
            other_entities_unchanged(old(st), st, e as int, num_entities, num_fields),
            rows@.len() == r,
            c_view(st, e as int, seq_f as int) as nat == r as nat,
            committed_rows_unique(rows@),
            forall|i: int| 0 <= i < rows@.len() ==> rows@[i].seq_val as int == i + 1,
            // Soundness bridge: every already-committed non-null `@unique` value is recorded in `st`:
            forall|i: int| 0 <= i < rows@.len() && (#[trigger] rows@[i]).unique_val.is_some() ==>
                seq_has(u_view(st, e as int, unique_f as int), rows@[i].unique_val.unwrap()),
        decreases schedules@.len() - r,
    {
        let ghost prev_u = u_view(st, e as int, unique_f as int);
        let ghost prev_rows = rows@;

        match try_commit_row(
            st,
            e,
            unique_f,
            seq_f,
            &schedules[r],
            Ghost(num_entities),
            Ghost(num_fields),
        ) {
            Err(()) => {
                proof {
                    assert(0 <= r as int && (r as int) < schedules@.len());
                    assert(row_schedule_failed(
                        schedules@[r as int]@,
                        u_view(st, e as int, unique_f as int),
                    ));
                }
                return Err(());
            },
            Ok(row) => {
                rows.push(row);
                proof {
                    // Every previously tracked value remains in `u_view(st, e, unique_f)`.
                    assert forall|i: int| 0 <= i < rows@.len() && (#[trigger] rows@[i]).unique_val.is_some() implies
                        seq_has(u_view(st, e as int, unique_f as int), rows@[i].unique_val.unwrap())
                    by {
                        if i < prev_rows.len() {
                            let prev_v = prev_rows[i].unique_val.unwrap();
                            assert(seq_has(prev_u, prev_v));
                            let w = choose|w: int| 0 <= w < prev_u.len() && prev_u[w] == prev_v;
                            assert(u_view(st, e as int, unique_f as int)[w] == prev_v);
                        }
                    };
                    // Pairwise uniqueness extends to the newly committed row.
                    assert forall|i: int, j: int|
                        0 <= i < rows@.len() && 0 <= j < rows@.len() && i != j
                        && rows@[i].unique_val.is_some() && rows@[j].unique_val.is_some()
                        implies rows@[i].unique_val != rows@[j].unique_val
                    by {
                        if i < prev_rows.len() && j < prev_rows.len() {
                            assert(rows@[i] == prev_rows[i] && rows@[j] == prev_rows[j]);
                        } else if i < prev_rows.len() && j == prev_rows.len() {
                            let v_new = row.unique_val.unwrap();
                            let v_old = prev_rows[i].unique_val.unwrap();
                            assert(!seq_has(prev_u, v_new));
                            assert(seq_has(prev_u, v_old));
                        } else if j < prev_rows.len() && i == prev_rows.len() {
                            let v_new = row.unique_val.unwrap();
                            let v_old = prev_rows[j].unique_val.unwrap();
                            assert(!seq_has(prev_u, v_new));
                            assert(seq_has(prev_u, v_old));
                        }
                    };
                }
            },
        }
        r = r + 1;
    }

    Ok(rows)
}

} // verus!
