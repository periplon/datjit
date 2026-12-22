//! Formal verification of cross-row `@lookup` non-poisoning memoization, first-insertion-wins
//! cache equivalence, to-many list null-alignment, and `@after`/`@before` checked date offsets.
//!
//! Models `crates/datjit-generator/src/passes/lookup.rs` (`row_by_key`, `resolve_lookup`,
//! `take_from_row`) and `crates/datjit-generator/src/passes/bounds.rs` (`sample_offset_days`,
//! `compute_date_offset`).
//!
//! Proven properties:
//! 1. **`@lookup` non-poisoning cache invariant**: whenever `!completed` (in-progress entity /
//!    self-reference), `row_by_key` leaves `cache` completely untouched (`None`), extends the
//!    separate partial index with the rows emitted since the last query, and returns
//!    `first_match(rows, k)`.
//! 2. **Self-reference immediate visibility**: appending a row to an in-progress entity is
//!    immediately visible to subsequent `row_by_key` calls without poisoning the cache.
//! 3. **Completed-entity first-insertion-wins cache equivalence**: `build_lookup_cache` builds
//!    a memoized index where `cache_lookup(cache, k) == first_match(rows, k)` for ALL keys `k`,
//!    and `row_by_key` on a completed entity returns the exact same result as linear scan.
//! 4. **To-many list length & null alignment**: `resolve_to_many_lookup` preserves exact list
//!    length, maps every `None` element to `None`, and resolves every `Some(k)` via `first_match`.
//!    `passes::conform` afterwards removes the nulls if the field's item type is not nullable;
//!    that step is not modelled.
//! 5. **`@after`/`@before` checked date offsets**:
//!    - Zero RNG draws when `hi <= lo` (returns exact `lo`); exact 1 draw when `hi > lo` (and `hi - lo` fits in `i64`).
//!    - Checked arithmetic never panics on `i64` overflow.
//!    - Sampled offset satisfies `lo <= lo + offset <= hi`.
//!    - Temporal ordering: `src + lo <= after_res <= src + hi` and `src - hi <= before_res <= src - lo`.

//! 6. **Window intersection** (`bounds.rs::apply_date_window`): the instant sampled between the
//!    latest start and the earliest end of several windows lies in every one of them, and none
//!    is returned exactly when the windows have no common instant. That the row is then drawn
//!    again, or the bounds of the field given up, is not modelled.

use vstd::prelude::*;

verus! {

// ---------------------------------------------------------------------------
// Part 1: `@lookup` non-poisoning cache, first-insertion-wins & to-many alignment
// ---------------------------------------------------------------------------

/// Abstract target row storing join key `key` and projected `take_field` payload `val`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct LookupRow {
    pub key: u64,
    pub val: Option<u64>,
}

/// Pure earliest-row-wins specification: smallest index `i` in `rows` with `rows[i].key == k`.
pub open spec fn first_match_from(rows: Seq<LookupRow>, k: u64, start: int) -> Option<int>
    decreases rows.len() - start,
{
    if start < 0 || start >= rows.len() {
        None
    } else if rows[start].key == k {
        Some(start)
    } else {
        first_match_from(rows, k, start + 1)
    }
}

pub open spec fn first_match(rows: Seq<LookupRow>, k: u64) -> Option<int> {
    first_match_from(rows, k, 0)
}

/// Lookup key `k` in a list-backed cache map `(key, row_idx)` (first entry wins).
pub open spec fn cache_lookup_from(entries: Seq<(u64, usize)>, k: u64, start: int) -> Option<usize>
    decreases entries.len() - start,
{
    if start < 0 || start >= entries.len() {
        None
    } else if entries[start].0 == k {
        Some(entries[start].1)
    } else {
        cache_lookup_from(entries, k, start + 1)
    }
}

pub open spec fn cache_lookup(entries: Seq<(u64, usize)>, k: u64) -> Option<usize> {
    cache_lookup_from(entries, k, 0)
}

/// Convert `Option<int>` index (guaranteed in `0..rows.len()`) to `Option<usize>`.
pub open spec fn opt_int_to_usize(o: Option<int>) -> Option<usize> {
    match o {
        Some(i) => Some(i as usize),
        None => None,
    }
}

/// Exact equivalence between memoized `entries` and `first_match(rows, _)`.
pub open spec fn cache_equiv_rows(entries: Seq<(u64, usize)>, rows: Seq<LookupRow>) -> bool {
    forall|k: u64| #[trigger] cache_lookup(entries, k) == opt_int_to_usize(first_match(rows, k))
}

proof fn lemma_first_match_from_bounds(rows: Seq<LookupRow>, k: u64, start: int)
    requires
        0 <= start <= rows.len(),
    ensures
        match first_match_from(rows, k, start) {
            Some(idx) => {
                start <= idx < rows.len()
                && rows[idx].key == k
                && forall|j: int| start <= j < idx ==> rows[j].key != k
            },
            None => forall|j: int| start <= j < rows.len() ==> rows[j].key != k,
        },
    decreases rows.len() - start,
{
    if start < rows.len() && rows[start].key != k {
        lemma_first_match_from_bounds(rows, k, start + 1);
    }
}

proof fn lemma_first_match_char(rows: Seq<LookupRow>, k: u64, idx: int)
    requires
        0 <= idx < rows.len(),
        rows[idx].key == k,
        forall|j: int| 0 <= j < idx ==> rows[j].key != k,
    ensures
        first_match(rows, k) == Some(idx),
{
    lemma_first_match_from_bounds(rows, k, 0);
}

proof fn lemma_first_match_none(rows: Seq<LookupRow>, k: u64)
    requires
        forall|j: int| 0 <= j < rows.len() ==> rows[j].key != k,
    ensures
        first_match(rows, k).is_none(),
{
    lemma_first_match_from_bounds(rows, k, 0);
}

proof fn lemma_first_match_prefix_push(rows: Seq<LookupRow>, r: LookupRow, k: u64)
    ensures
        first_match(rows.push(r), k) == match first_match(rows, k) {
            Some(idx) => Some(idx),
            None => if r.key == k { Some(rows.len() as int) } else { None },
        },
{
    let ext = rows.push(r);
    lemma_first_match_from_bounds(rows, k, 0);
    match first_match(rows, k) {
        Some(idx) => {
            assert(ext[idx].key == k);
            assert forall|j: int| 0 <= j < idx implies ext[j].key != k by {
                assert(ext[j] == rows[j]);
            };
            lemma_first_match_char(ext, k, idx);
        },
        None => {
            if r.key == k {
                assert(ext[rows.len() as int].key == k);
                assert forall|j: int| 0 <= j < rows.len() implies ext[j].key != k by {
                    assert(ext[j] == rows[j]);
                };
                lemma_first_match_char(ext, k, rows.len() as int);
            } else {
                assert forall|j: int| 0 <= j < ext.len() implies ext[j].key != k by {
                    if j < rows.len() {
                        assert(ext[j] == rows[j]);
                    }
                };
                lemma_first_match_none(ext, k);
            }
        },
    }
}

proof fn lemma_cache_lookup_from_push(entries: Seq<(u64, usize)>, entry: (u64, usize), k: u64, start: int)
    requires
        0 <= start <= entries.len(),
    ensures
        cache_lookup_from(entries.push(entry), k, start) == match cache_lookup_from(entries, k, start) {
            Some(v) => Some(v),
            None => if entry.0 == k { Some(entry.1) } else { None },
        },
    decreases entries.len() - start,
{
    let ext = entries.push(entry);
    if start == entries.len() {
        assert(ext[start] == entry);
    } else {
        assert(ext[start] == entries[start]);
        if entries[start].0 != k {
            lemma_cache_lookup_from_push(entries, entry, k, start + 1);
        }
    }
}

/// Executable cache query returning `cache_lookup(entries@, k)`.
pub fn cache_get(entries: &Vec<(u64, usize)>, k: u64) -> (res: Option<usize>)
    ensures
        res == cache_lookup(entries@, k),
{
    let mut i: usize = 0;
    while i < entries.len()
        invariant
            0 <= i <= entries@.len(),
            cache_lookup(entries@, k) == cache_lookup_from(entries@, k, i as int),
        decreases entries@.len() - i,
    {
        if entries[i].0 == k {
            return Some(entries[i].1);
        }
        i = i + 1;
    }
    None
}

/// Index over the rows an in-progress entity has emitted so far (`context.rs::PartialIndex`).
pub struct PartialIndex {
    pub rows_seen: usize,
    pub entries: Vec<(u64, usize)>,
}

/// `p` agrees with a linear scan over the first `p.rows_seen` rows.
pub open spec fn partial_ok(p: PartialIndex, rows: Seq<LookupRow>) -> bool {
    p.rows_seen <= rows.len()
    && cache_equiv_rows(p.entries@, rows.subrange(0, p.rows_seen as int))
}

/// Build a first-insertion-wins memoized lookup index over `rows` (`lookup.rs::row_index_by_key`,
/// completed entity).
pub fn build_lookup_cache(rows: &Vec<LookupRow>) -> (cache: Vec<(u64, usize)>)
    ensures
        cache_equiv_rows(cache@, rows@),
{
    let mut index = PartialIndex { rows_seen: 0, entries: Vec::new() };
    extend_partial_index(&mut index, rows);
    index.entries
}

/// Index the rows emitted since the last query (`lookup.rs::row_index_by_key`, in-progress
/// entity).
///
/// Proves exact equivalence `cache_lookup(entries, k) == first_match(rows@, k)` for ALL `k: u64`!
pub fn extend_partial_index(index: &mut PartialIndex, rows: &Vec<LookupRow>)
    requires
        partial_ok(*old(index), rows@),
    ensures
        final(index).rows_seen == rows@.len(),
        partial_ok(*final(index), rows@),
        cache_equiv_rows(final(index).entries@, rows@),
{
    let mut i: usize = index.rows_seen;
    let mut cache: Vec<(u64, usize)> = Vec::new();
    std::mem::swap(&mut cache, &mut index.entries);

    while i < rows.len()
        invariant
            0 <= i <= rows@.len(),
            cache_equiv_rows(cache@, rows@.subrange(0, i as int)),
        decreases rows@.len() - i,
    {
        let r = rows[i];
        let ghost prev_sub = rows@.subrange(0, i as int);
        let ghost next_sub = rows@.subrange(0, (i + 1) as int);
        let ghost prev_cache = cache@;

        proof {
            assert(next_sub =~= prev_sub.push(r));
        }

        if cache_get(&cache, r.key).is_none() {
            cache.push((r.key, i));
            proof {
                assert forall|k: u64|
                    #[trigger] cache_lookup(cache@, k) == opt_int_to_usize(first_match(next_sub, k))
                by {
                    lemma_first_match_prefix_push(prev_sub, r, k);
                    lemma_cache_lookup_from_push(prev_cache, (r.key, i), k, 0);
                    assert(cache_lookup(prev_cache, k) == opt_int_to_usize(first_match(prev_sub, k)));
                };
            }
        } else {
            proof {
                assert forall|k: u64|
                    #[trigger] cache_lookup(cache@, k) == opt_int_to_usize(first_match(next_sub, k))
                by {
                    lemma_first_match_prefix_push(prev_sub, r, k);
                    assert(cache_lookup(prev_cache, k) == opt_int_to_usize(first_match(prev_sub, k)));
                    if k == r.key {
                        assert(cache_lookup(prev_cache, r.key).is_some());
                        assert(first_match(prev_sub, r.key).is_some());
                    }
                };
            }
        }

        i = i + 1;
    }

    proof {
        assert(rows@.subrange(0, rows@.len() as int) =~= rows@);
    }
    index.entries = cache;
    index.rows_seen = rows.len();
}

/// Verified `row_by_key` mirroring `lookup.rs::row_index_by_key`.
///
/// Proves:
/// 1. **Non-poisoning cache invariant**: `!completed ==> (*final(cache) == *old(cache) && final(cache).is_none())`.
/// 2. **Completed-entity first-insertion-wins equivalence**: returns `first_match(rows@, k)`
///    whether extending the partial index (`!completed`) or querying the memoized cache (`completed`).
/// 3. **Cache validity preservation**: whenever `cache` is populated, `completed` holds and
///    `cache_equiv_rows(cache, rows)` holds! The partial index stays valid too.
pub fn row_by_key(
    rows: &Vec<LookupRow>,
    completed: bool,
    cache: &mut Option<Vec<(u64, usize)>>,
    partial: &mut PartialIndex,
    key: Option<u64>,
) -> (res: Option<usize>)
    requires
        old(cache).is_some() ==> (completed && cache_equiv_rows(old(cache).unwrap()@, rows@)),
        partial_ok(*old(partial), rows@),
    ensures
        partial_ok(*final(partial), rows@),
        !completed ==> (*final(cache) == *old(cache) && final(cache).is_none()),
        final(cache).is_some() ==> (completed && cache_equiv_rows(final(cache).unwrap()@, rows@)),
        key.is_none() ==> (res.is_none() && *final(cache) == *old(cache)),
        match key {
            None => res.is_none(),
            Some(k) => {
                res == opt_int_to_usize(first_match(rows@, k))
                && match res {
                    Some(idx) => idx < rows@.len() && rows@[idx as int].key == k,
                    None => true,
                }
            },
        },
{
    let Some(k) = key else {
        return None;
    };

    if !completed {
        extend_partial_index(partial, rows);
        let found = cache_get(&partial.entries, k);
        proof {
            lemma_first_match_from_bounds(rows@, k, 0);
        }
        return found;
    }

    if cache.is_none() {
        let built = build_lookup_cache(rows);
        *cache = Some(built);
    }

    let rows_len = rows.len();
    let idx = match cache {
        Some(entries) => cache_get(entries, k),
        None => None,
    };

    proof {
        lemma_first_match_from_bounds(rows@, k, 0);
        assert(rows@.len() == rows_len);
    }

    idx
}

/// Self-reference non-poisoning & immediate visibility theorem:
/// querying an in-progress entity (`completed == false`) leaves `cache == None`, and
/// immediately after appending `new_row`, `row_by_key` sees `new_row` (returning the
/// newly appended index if no earlier row carried `new_row.key`, or the earliest prior row)!
pub fn self_ref_append_immediately_visible(
    rows: &mut Vec<LookupRow>,
    cache: &mut Option<Vec<(u64, usize)>>,
    partial: &mut PartialIndex,
    probe_key: u64,
    new_row: LookupRow,
) -> (found_after: Option<usize>)
    requires
        old(cache).is_none(),
        partial_ok(*old(partial), old(rows)@),
    ensures
        final(cache).is_none(),
        partial_ok(*final(partial), final(rows)@),
        final(rows)@ =~= old(rows)@.push(new_row),
        found_after == opt_int_to_usize(first_match(final(rows)@, new_row.key)),
        found_after.is_some(),
        first_match(old(rows)@, new_row.key).is_none() ==> found_after == Some(old(rows)@.len() as usize),
{
    // Query BEFORE append while entity is still generating (`completed == false`):
    let _before = row_by_key(rows, false, cache, partial, Some(probe_key));

    // Append newly generated row to `ctx.generated[entity]`:
    let ghost prev_rows = rows@;
    rows.push(new_row);
    proof {
        assert(rows@.subrange(0, partial.rows_seen as int)
            =~= prev_rows.subrange(0, partial.rows_seen as int));
    }

    // Query AFTER append: newly appended row is IMMEDIATELY visible!
    let found = row_by_key(rows, false, cache, partial, Some(new_row.key));
    proof {
        lemma_first_match_prefix_push(prev_rows, new_row, new_row.key);
        lemma_first_match_from_bounds(rows@, new_row.key, 0);
    }
    found
}

/// Verified to-many `@lookup` list resolution mirroring `lookup.rs::resolve_lookup`.
///
/// Proves:
/// 1. **Exact length preservation**: `out@.len() == keys@.len()`.
/// 2. **Exact null alignment**: `keys@[i].is_none() ==> out@[i].is_none()`.
/// 3. **Exact elementwise resolution**: every `Some(k)` resolves to `rows[first_match(rows, k)].val` (or `None`).
/// 4. **Non-poisoning preserved**: `!completed ==> *final(cache) == *old(cache)`.
pub fn resolve_to_many_lookup(
    rows: &Vec<LookupRow>,
    completed: bool,
    cache: &mut Option<Vec<(u64, usize)>>,
    partial: &mut PartialIndex,
    keys: &Vec<Option<u64>>,
) -> (out: Vec<Option<u64>>)
    requires
        old(cache).is_some() ==> (completed && cache_equiv_rows(old(cache).unwrap()@, rows@)),
        partial_ok(*old(partial), rows@),
    ensures
        partial_ok(*final(partial), rows@),
        out@.len() == keys@.len(),
        !completed ==> (*final(cache) == *old(cache) && final(cache).is_none()),
        final(cache).is_some() ==> (completed && cache_equiv_rows(final(cache).unwrap()@, rows@)),
        forall|i: int| 0 <= i < keys@.len() && keys@[i].is_none() ==> out@[i].is_none(),
        forall|i: int| 0 <= i < keys@.len() && keys@[i].is_some() ==>
            out@[i] == match first_match(rows@, keys@[i].unwrap()) {
                Some(idx) => rows@[idx].val,
                None => None,
            },
{
    let rows_len = rows.len();
    let mut out: Vec<Option<u64>> = Vec::new();
    let mut i: usize = 0;

    while i < keys.len()
        invariant
            0 <= i <= keys@.len(),
            rows@.len() == rows_len,
            out@.len() == i,
            partial_ok(*partial, rows@),
            !completed ==> (*cache == *old(cache) && cache.is_none()),
            cache.is_some() ==> (completed && cache_equiv_rows(cache.unwrap()@, rows@)),
            forall|k: int| 0 <= k < i && keys@[k].is_none() ==> out@[k].is_none(),
            forall|k: int| 0 <= k < i && keys@[k].is_some() ==>
                out@[k] == match first_match(rows@, keys@[k].unwrap()) {
                    Some(idx) => rows@[idx].val,
                    None => None,
                },
        decreases keys@.len() - i,
    {
        let elem = keys[i];
        match row_by_key(rows, completed, cache, partial, elem) {
            Some(idx) => {
                proof {
                    lemma_first_match_from_bounds(rows@, elem.unwrap(), 0);
                }
                out.push(rows[idx].val);
            },
            None => {
                out.push(None);
            },
        }
        i = i + 1;
    }

    out
}

// ---------------------------------------------------------------------------
// Part 2: `@after` / `@before` checked date offset arithmetic (`bounds.rs`)
// ---------------------------------------------------------------------------

/// Result of sampling an offset in days along with RNG draws consumed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct OffsetDaysResult {
    pub days: Option<i64>,
    pub draws: usize,
}

/// Verified checked offset sampler mirroring `bounds.rs::sample_offset_days`.
///
/// Proves:
/// 1. **Zero draws when `hi <= lo`**: returns `Some(lo)` with `draws == 0`.
/// 2. **Exact 1 draw & containment when `hi > lo` (fitting in `i64`)**:
///    returns `Some(d)` with `draws == 1` and `lo <= d <= hi` (`d == lo + offset`).
/// 3. **Overflow safety**: if `hi - lo > i64::MAX`, returns `None` without panicking.
pub fn sample_offset_days(lo: i64, hi: i64, raw_draw: u64) -> (res: OffsetDaysResult)
    ensures
        (hi <= lo) ==> (res.days == Some(lo) && res.draws == 0),
        (hi > lo && (hi as int) - (lo as int) <= i64::MAX as int) ==> (
            res.draws == 1
            && res.days.is_some()
            && lo <= res.days.unwrap()
            && res.days.unwrap() <= hi
        ),
        (hi > lo && (hi as int) - (lo as int) > i64::MAX as int) ==> (
            res.days.is_none() && res.draws == 0
        ),
{
    if hi <= lo {
        return OffsetDaysResult { days: Some(lo), draws: 0 };
    }

    let Some(span) = hi.checked_sub(lo) else {
        return OffsetDaysResult { days: None, draws: 0 };
    };

    // `span >= 1` and `span <= i64::MAX`, so `span as u64 + 1 <= (i64::MAX as u64) + 1 <= u64::MAX`.
    let modulus: u64 = (span as u64) + 1u64;
    let offset_u64: u64 = raw_draw % modulus;
    let offset: i64 = offset_u64 as i64;
    let days = lo.checked_add(offset);

    OffsetDaysResult { days, draws: 1 }
}

/// Result of shifting a base timestamp `src_days` via `@after` or `@before`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct DateOffsetResult {
    pub shifted_days: Option<i64>,
    pub draws: usize,
}

/// Verified `@after` / `@before` checked temporal offset computation mirroring
/// `bounds.rs::compute_date_offset`.
///
/// Proves:
/// 1. **Exact draw accounting**: `0` draws when `hi <= lo`; `1` draw when `hi > lo` (and `hi - lo <= i64::MAX`).
/// 2. **Completeness (in-range inputs ALWAYS produce `Some`)**:
///    - When `hi <= lo` and `src_days ± lo` fits in `i64`: `res.shifted_days == Some(src_days ± lo)`.
///    - When `hi > lo`, `hi - lo <= i64::MAX`, and the entire shifted interval
///      (`[src_days + lo, src_days + hi]` for `@after` / `[src_days - hi, src_days - lo]` for `@before`)
///      fits in `i64`: `res.shifted_days.is_some()`.
/// 3. **Exact temporal range bounds**:
///    - For `@after` (`is_after == true`) with `lo <= hi`:
///      `src_days + lo <= res <= src_days + hi` (and `res >= src_days` whenever `lo >= 0`).
///    - For `@before` (`is_after == false`) with `lo <= hi`:
///      `src_days - hi <= res <= src_days - lo` (and `res <= src_days` whenever `lo >= 0`).
/// 4. **Overflow safety**: checked addition/subtraction never panics on `i64::MIN`/`i64::MAX`.
pub fn compute_date_offset(
    src_days: i64,
    lo: i64,
    hi: i64,
    is_after: bool,
    raw_draw: u64,
) -> (res: DateOffsetResult)
    ensures
        (hi <= lo) ==> (res.draws == 0),
        (hi > lo && (hi as int) - (lo as int) <= i64::MAX as int) ==> (res.draws == 1),
        // Completeness when `hi <= lo`:
        (hi <= lo && (
            if is_after {
                i64::MIN as int <= (src_days as int) + (lo as int)
                && (src_days as int) + (lo as int) <= i64::MAX as int
            } else {
                i64::MIN as int <= (src_days as int) - (lo as int)
                && (src_days as int) - (lo as int) <= i64::MAX as int
            }
        )) ==> (
            res.shifted_days == Some((
                if is_after {
                    (src_days as int) + (lo as int)
                } else {
                    (src_days as int) - (lo as int)
                }
            ) as i64)
        ),
        // Completeness when `hi > lo` and the full shifted range fits in `i64`:
        (hi > lo && (hi as int) - (lo as int) <= i64::MAX as int && (
            if is_after {
                i64::MIN as int <= (src_days as int) + (lo as int)
                && (src_days as int) + (hi as int) <= i64::MAX as int
            } else {
                i64::MIN as int <= (src_days as int) - (hi as int)
                && (src_days as int) - (lo as int) <= i64::MAX as int
            }
        )) ==> res.shifted_days.is_some(),
        (lo <= hi && res.shifted_days.is_some()) ==> (
            if is_after {
                (src_days as int) + (lo as int) <= (res.shifted_days.unwrap() as int)
                && (res.shifted_days.unwrap() as int) <= (src_days as int) + (hi as int)
            } else {
                (src_days as int) - (hi as int) <= (res.shifted_days.unwrap() as int)
                && (res.shifted_days.unwrap() as int) <= (src_days as int) - (lo as int)
            }
        ),
        (lo >= 0 && lo <= hi && is_after && res.shifted_days.is_some()) ==>
            (res.shifted_days.unwrap() >= src_days),
        (lo >= 0 && lo <= hi && !is_after && res.shifted_days.is_some()) ==>
            (res.shifted_days.unwrap() <= src_days),
{
    let sampled = sample_offset_days(lo, hi, raw_draw);
    let Some(days) = sampled.days else {
        return DateOffsetResult { shifted_days: None, draws: sampled.draws };
    };
    let shifted_days = if is_after {
        src_days.checked_add(days)
    } else {
        src_days.checked_sub(days)
    };
    DateOffsetResult {
        shifted_days,
        draws: sampled.draws,
    }
}

/// Latest of `starts` (`constraints.iter().filter_map(|c| c.lo).max()` in `common_window`).
pub fn latest(starts: &Vec<i64>) -> (res: i64)
    requires
        starts@.len() > 0,
    ensures
        starts@.contains(res),
        forall|i: int| 0 <= i < starts@.len() ==> starts@[i] <= res,
{
    let mut best = starts[0];
    let mut i: usize = 1;
    while i < starts.len()
        invariant
            1 <= i <= starts@.len(),
            starts@.contains(best),
            forall|k: int| 0 <= k < i ==> starts@[k] <= best,
        decreases starts@.len() - i,
    {
        if starts[i] > best {
            best = starts[i];
        }
        i = i + 1;
    }
    best
}

/// Earliest of `ends`.
pub fn earliest(ends: &Vec<i64>) -> (res: i64)
    requires
        ends@.len() > 0,
    ensures
        ends@.contains(res),
        forall|i: int| 0 <= i < ends@.len() ==> res <= ends@[i],
{
    let mut best = ends[0];
    let mut i: usize = 1;
    while i < ends.len()
        invariant
            1 <= i <= ends@.len(),
            ends@.contains(best),
            forall|k: int| 0 <= k < i ==> best <= ends@[k],
        decreases ends@.len() - i,
    {
        if ends[i] < best {
            best = ends[i];
        }
        i = i + 1;
    }
    best
}

/// Instant in the intersection of the windows `[starts[i], ends[i]]`, in seconds
/// (`bounds.rs::sample_instant` with `whole_days == false`; `offset` is the sampled value).
pub fn sample_common_instant(starts: &Vec<i64>, ends: &Vec<i64>, offset: u64) -> (res: Option<i64>)
    requires
        starts@.len() == ends@.len(),
        starts@.len() > 0,
        forall|i: int| 0 <= i < starts@.len() ==>
            -0x4000_0000_0000_0000 <= #[trigger] starts@[i] <= 0x3fff_ffff_ffff_ffff,
        forall|i: int| 0 <= i < ends@.len() ==>
            -0x4000_0000_0000_0000 <= #[trigger] ends@[i] <= 0x3fff_ffff_ffff_ffff,
    ensures
        match res {
            Some(t) => forall|i: int| 0 <= i < starts@.len() ==>
                #[trigger] starts@[i] <= t <= ends@[i],
            // Some window starts after another one ends: they have no common instant.
            None => exists|a: int, b: int| 0 <= a < starts@.len() && 0 <= b < ends@.len()
                && #[trigger] starts@[a] > #[trigger] ends@[b],
        },
{
    let lo = latest(starts);
    let hi = earliest(ends);
    if hi < lo {
        proof {
            let a = choose|i: int| 0 <= i < starts@.len() && starts@[i] == lo;
            let b = choose|i: int| 0 <= i < ends@.len() && ends@[i] == hi;
            assert(starts@[a] > ends@[b]);
        }
        return None;
    }
    let span = (hi - lo) as u64;
    let step = if offset <= span { offset } else { span };
    Some(lo + step as i64)
}

} // verus!
