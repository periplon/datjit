//! Formal verification of Fisher-Yates permutation preservation and `@coverage(all)`
//! surjection/bijection guarantees.
//!
//! Models `crates/datjit-generator/src/passes/coverage.rs::Coverage` (`new`, `assign`, `commit`):
//! `rank` below is `CoveredField::next`, which `commit` advances once per emitted row that took
//! one of the planned parents. The model takes them in their shuffled order. In production a
//! row can be rejected: it is then offered the parents after the next one, those that it turned
//! down get random places among the waiting ones, and a parent of `@coverage` is given up after
//! `MAX_REJECTIONS`. That is outside this model, and so are the rows that end up with a parent
//! that was not waiting.
//!
//! Proven properties:
//! 1. **Identity permutation**: `[0, 1, ..., n - 1]` is a valid permutation of `0..n`.
//! 2. **Swap preservation & full reverse Fisher-Yates shuffle**: swapping any two indices
//!    `i, j < n` preserves `is_permutation`, and the full reverse loop
//!    `for i in (1..n).rev() { swap(i, swaps[i - 1]); }` produces a valid permutation of `0..n`.
//! 3. **Surjectivity**: when `host_count >= target_count > 0`, `assign_coverage` hits
//!    EVERY target `0 <= t < target_count` at least once.
//! 4. **Bijectivity**: when `host_count == target_count > 0`, `assign_coverage` is both
//!    surjective and injective (a true bijection onto `0..target_count`).
//! 5. **Null-preserving coverage assignment**: `assign_coverage_preserving_nulls` leaves
//!    every `None` host untouched (`None`), assigns every non-null host into `0..target_count`,
//!    guarantees surjectivity whenever `non_null_hosts >= target_count`, and guarantees
//!    injectivity across non-null hosts whenever `non_null_hosts == target_count`.
//! 6. **`@count` planning** (`coverage.rs::plan_counts`): when `owners * lo <= volume <=
//!    owners * hi`, the planned picks add up to `volume` and every owner gets between `lo` and
//!    `hi` of them, whatever the draws. The surplus and shortfall branches, which production
//!    reports when it fills the collection, are outside the model.

use vstd::arithmetic::div_mod::lemma_small_mod;
use vstd::prelude::*;

verus! {

/// Membership predicate with a clean trigger for surjectivity quantifiers.
pub open spec fn seq_contains_val(p: Seq<usize>, t: int) -> bool {
    exists|i: int| 0 <= i < p.len() && p[i] == t
}

/// `p` is a permutation (bijection) of `0..n`.
pub open spec fn is_permutation(p: Seq<usize>, n: nat) -> bool {
    p.len() == n
    && (forall|i: int| 0 <= i < n ==> (#[trigger] p[i]) < n)
    && (forall|i: int, j: int| 0 <= i < n && 0 <= j < n && i != j ==> p[i] != p[j])
    && (forall|t: int| 0 <= t < n ==> #[trigger] seq_contains_val(p, t))
}

/// Construct the identity permutation `[0, 1, ..., n - 1]`.
pub fn identity_perm(n: usize) -> (p: Vec<usize>)
    ensures
        is_permutation(p@, n as nat),
        forall|i: int| 0 <= i < n ==> p@[i] == i,
{
    let mut p: Vec<usize> = Vec::new();
    let mut i: usize = 0;
    while i < n
        invariant
            0 <= i <= n,
            p@.len() == i,
            forall|k: int| 0 <= k < i ==> p@[k] == k,
        decreases n - i,
    {
        p.push(i);
        i = i + 1;
    }

    proof {
        assert forall|t: int| 0 <= t < n implies #[trigger] seq_contains_val(p@, t) by {
            assert(p@[t] == t);
        };
    }

    p
}

/// Swap two positions in a permutation (one step of Fisher-Yates shuffle) and prove
/// that `is_permutation` is preserved.
pub fn swap_perm(p: &mut Vec<usize>, i: usize, j: usize)
    requires
        i < old(p)@.len(),
        j < old(p)@.len(),
        is_permutation(old(p)@, old(p)@.len()),
    ensures
        final(p)@.len() == old(p)@.len(),
        is_permutation(final(p)@, final(p)@.len()),
        final(p)@[i as int] == old(p)@[j as int],
        final(p)@[j as int] == old(p)@[i as int],
        forall|k: int| 0 <= k < final(p)@.len() && k != i as int && k != j as int ==>
            final(p)@[k] == old(p)@[k],
{
    let ghost old_p = p@;
    let vi = p[i];
    let vj = p[j];
    p.set(i, vj);
    p.set(j, vi);

    proof {
        let n = old_p.len();
        assert(p@.len() == n);
        assert forall|a: int, b: int| 0 <= a < n && 0 <= b < n && a != b implies p@[a] != p@[b] by {
            let src_a = if a == i as int { j as int } else if a == j as int { i as int } else { a };
            let src_b = if b == i as int { j as int } else if b == j as int { i as int } else { b };
            assert(p@[a] == old_p[src_a]);
            assert(p@[b] == old_p[src_b]);
            assert(src_a != src_b);
        };
        assert forall|t: int| 0 <= t < n implies #[trigger] seq_contains_val(p@, t) by {
            assert(seq_contains_val(old_p, t));
            let orig = choose|k: int| 0 <= k < n && old_p[k] == t;
            let dst = if orig == i as int { j as int } else if orig == j as int { i as int } else { orig };
            assert(0 <= dst < n && p@[dst] == t);
        };
    }
}

/// Full reverse Fisher-Yates shuffle mirroring `coverage.rs::Coverage::new`:
/// `for i in (1..n).rev() { let j = swaps[i - 1]; perm.swap(i, j); }`.
///
/// Proves that for ANY sequence of valid swap draws `swaps[k] <= k + 1`,
/// the output is a valid permutation (bijection) of `0..n`.
pub fn fisher_yates_shuffle(n: usize, swaps: &Vec<usize>) -> (perm: Vec<usize>)
    requires
        swaps@.len() == (if n > 0 { (n - 1) as nat } else { 0nat }),
        forall|k: int| 0 <= k < swaps@.len() ==> swaps@[k] <= k + 1,
    ensures
        is_permutation(perm@, n as nat),
{
    let mut perm = identity_perm(n);
    if n <= 1 {
        return perm;
    }

    let mut i: usize = n - 1;
    while i >= 1
        invariant
            0 <= i < n,
            perm@.len() == n,
            is_permutation(perm@, n as nat),
            swaps@.len() == n - 1,
            forall|k: int| 0 <= k < swaps@.len() ==> swaps@[k] <= k + 1,
        decreases i,
    {
        let j = swaps[i - 1];
        swap_perm(&mut perm, i, j);
        i = i - 1;
    }

    perm
}

/// Assign each of `host_count` hosts to `perm[i % target_count]`.
///
/// Proves:
/// - All assigned targets are in `0..target_count`.
/// - **Surjectivity** when `host_count >= target_count`: every target `0..target_count` is assigned.
/// - **Bijectivity** when `host_count == target_count`: injective + surjective (`is_permutation`).
pub fn assign_coverage(
    host_count: usize,
    target_count: usize,
    perm: &Vec<usize>,
) -> (out: Vec<usize>)
    requires
        target_count > 0,
        is_permutation(perm@, target_count as nat),
    ensures
        out@.len() == host_count,
        forall|i: int| 0 <= i < host_count ==>
            out@[i] == perm@[i % (target_count as int)] && out@[i] < target_count,
        // Surjectivity whenever host_count >= target_count:
        (host_count >= target_count) ==>
            (forall|t: int| 0 <= t < target_count ==> #[trigger] seq_contains_val(out@, t)),
        // Bijectivity whenever host_count == target_count:
        (host_count == target_count) ==> is_permutation(out@, target_count as nat),
{
    let mut out: Vec<usize> = Vec::new();
    let mut i: usize = 0;

    while i < host_count
        invariant
            0 <= i <= host_count,
            target_count > 0,
            is_permutation(perm@, target_count as nat),
            out@.len() == i,
            forall|k: int| 0 <= k < i ==>
                out@[k] == perm@[k % (target_count as int)] && out@[k] < target_count,
        decreases host_count - i,
    {
        let idx = i % target_count;
        let target = perm[idx];
        out.push(target);
        i = i + 1;
    }

    proof {
        if host_count >= target_count {
            assert forall|t: int| 0 <= t < target_count implies #[trigger] seq_contains_val(out@, t) by {
                assert(seq_contains_val(perm@, t));
                let p_idx = choose|k: int| 0 <= k < target_count && perm@[k] == t;
                assert(0 <= p_idx < host_count);
                lemma_small_mod(p_idx as nat, target_count as nat);
                assert(p_idx % (target_count as int) == p_idx);
                assert(out@[p_idx] == perm@[p_idx]);
                assert(out@[p_idx] == t);
            };
        }
        if host_count == target_count {
            assert forall|a: int, b: int|
                0 <= a < target_count && 0 <= b < target_count && a != b
                implies out@[a] != out@[b]
            by {
                lemma_small_mod(a as nat, target_count as nat);
                lemma_small_mod(b as nat, target_count as nat);
                assert(out@[a] == perm@[a]);
                assert(out@[b] == perm@[b]);
            };
        }
    }

    out
}

/// Count non-null (`Some(_)`) entries in `hosts`.
pub open spec fn count_non_null(hosts: Seq<Option<usize>>) -> nat
    decreases hosts.len(),
{
    if hosts.len() == 0 {
        0
    } else {
        count_non_null(hosts.drop_last()) + if hosts.last().is_some() { 1nat } else { 0nat }
    }
}

/// Membership predicate for `Option<usize>` sequences.
pub open spec fn opt_seq_contains_val(s: Seq<Option<usize>>, t: usize) -> bool {
    exists|i: int| 0 <= i < s.len() && s[i] == Some(t)
}

proof fn lemma_count_non_null_strict_mono(hosts: Seq<Option<usize>>, a: int, b: int)
    requires
        0 <= a < b < hosts.len(),
        hosts[a].is_some(),
    ensures
        count_non_null(hosts.subrange(0, a)) < count_non_null(hosts.subrange(0, b)),
    decreases b - a,
{
    let sub_a = hosts.subrange(0, a);
    let sub_a1 = hosts.subrange(0, a + 1);
    assert(sub_a1.drop_last() =~= sub_a);
    assert(sub_a1.last() == hosts[a]);
    assert(count_non_null(sub_a1) == count_non_null(sub_a) + 1);
    if b == a + 1 {
        assert(hosts.subrange(0, b) =~= sub_a1);
    } else {
        lemma_count_non_null_le(hosts, a + 1, b);
    }
}

proof fn lemma_count_non_null_le(hosts: Seq<Option<usize>>, a: int, b: int)
    requires
        0 <= a <= b <= hosts.len(),
    ensures
        count_non_null(hosts.subrange(0, a)) <= count_non_null(hosts.subrange(0, b)),
    decreases b - a,
{
    if a == b {
    } else {
        lemma_count_non_null_le(hosts, a, b - 1);
        let sub_b = hosts.subrange(0, b);
        assert(sub_b.drop_last() =~= hosts.subrange(0, b - 1));
    }
}

/// Every rank `0 <= r < count_non_null(hosts)` is realized by a unique non-null index `idx`
/// where `hosts[idx].is_some()` and `count_non_null(hosts[0..idx]) == r`.
proof fn lemma_rank_witness(hosts: Seq<Option<usize>>, r: nat)
    requires
        r < count_non_null(hosts),
    ensures
        exists|idx: int|
            0 <= idx < hosts.len()
            && hosts[idx].is_some()
            && count_non_null(hosts.subrange(0, idx)) == r,
    decreases hosts.len(),
{
    if hosts.len() > 0 {
        let init = hosts.drop_last();
        let last_idx = hosts.len() - 1;
        assert(hosts.subrange(0, last_idx) =~= init);
        if hosts.last().is_some() && r == count_non_null(init) {
            assert(hosts[last_idx].is_some());
            assert(count_non_null(hosts.subrange(0, last_idx)) == r);
        } else {
            assert(r < count_non_null(init));
            lemma_rank_witness(init, r);
            let idx = choose|idx: int|
                0 <= idx < init.len()
                && init[idx].is_some()
                && count_non_null(init.subrange(0, idx)) == r;
            assert(init.subrange(0, idx) =~= hosts.subrange(0, idx));
            assert(hosts[idx].is_some());
        }
    }
}

/// Null-preserving `@coverage(all)` assignment mirroring `coverage.rs::Coverage::assign`/`commit`.
///
/// Proves:
/// 1. **Null preservation**: `out@[i].is_none() <==> hosts@[i].is_none()` (nulls untouched).
/// 2. **Bounds safety**: every non-null host receives `Some(perm[rank % target_count])` with `< target_count`.
/// 3. **Surjectivity**: whenever `count_non_null(hosts@) >= target_count`, every target
///    `0 <= t < target_count` is covered by at least one non-null host!
/// 4. **Injectivity on non-null hosts**: whenever `count_non_null(hosts@) == target_count`,
///    every pair of distinct non-null hosts maps to distinct targets (a bijection on non-null rows).
pub fn assign_coverage_preserving_nulls(
    hosts: &Vec<Option<usize>>,
    target_count: usize,
    perm: &Vec<usize>,
) -> (out: Vec<Option<usize>>)
    requires
        target_count > 0,
        is_permutation(perm@, target_count as nat),
    ensures
        out@.len() == hosts@.len(),
        forall|i: int| 0 <= i < hosts@.len() ==> (out@[i].is_none() <==> hosts@[i].is_none()),
        forall|i: int| 0 <= i < hosts@.len() && hosts@[i].is_some() ==>
            out@[i] == Some(perm@[(count_non_null(hosts@.subrange(0, i)) as int) % (target_count as int)])
            && out@[i].unwrap() < target_count,
        (count_non_null(hosts@) >= target_count as nat) ==>
            (forall|t: int| 0 <= t < target_count ==> #[trigger] opt_seq_contains_val(out@, t as usize)),
        (count_non_null(hosts@) == target_count as nat) ==>
            (forall|a: int, b: int|
                0 <= a < hosts@.len() && 0 <= b < hosts@.len() && a != b
                && hosts@[a].is_some() && hosts@[b].is_some() ==> out@[a] != out@[b]),
{
    let mut out: Vec<Option<usize>> = Vec::new();
    let mut rank: usize = 0;
    let mut i: usize = 0;

    while i < hosts.len()
        invariant
            0 <= i <= hosts@.len(),
            0 <= rank <= i,
            rank as nat == count_non_null(hosts@.subrange(0, i as int)),
            target_count > 0,
            is_permutation(perm@, target_count as nat),
            out@.len() == i,
            forall|k: int| 0 <= k < i ==> (out@[k].is_none() <==> hosts@[k].is_none()),
            forall|k: int| 0 <= k < i && hosts@[k].is_some() ==>
                out@[k] == Some(perm@[(count_non_null(hosts@.subrange(0, k)) as int) % (target_count as int)])
                && out@[k].unwrap() < target_count,
        decreases hosts@.len() - i,
    {
        let ghost sub_i = hosts@.subrange(0, i as int);
        let ghost sub_next = hosts@.subrange(0, (i + 1) as int);
        proof {
            assert(sub_next.drop_last() =~= sub_i);
            assert(sub_next.last() == hosts@[i as int]);
        }
        match hosts[i] {
            None => {
                out.push(None);
            },
            Some(_) => {
                let target = perm[rank % target_count];
                out.push(Some(target));
                rank = rank + 1;
            },
        }
        i = i + 1;
    }

    proof {
        assert(hosts@.subrange(0, hosts@.len() as int) =~= hosts@);
        if count_non_null(hosts@) >= target_count as nat {
            assert forall|t: int| 0 <= t < target_count implies #[trigger] opt_seq_contains_val(out@, t as usize) by {
                assert(seq_contains_val(perm@, t));
                let p_idx = choose|k: int| 0 <= k < target_count && perm@[k] == t;
                assert((p_idx as nat) < count_non_null(hosts@));
                lemma_rank_witness(hosts@, p_idx as nat);
                let host_idx = choose|idx: int|
                    0 <= idx < hosts@.len()
                    && hosts@[idx].is_some()
                    && count_non_null(hosts@.subrange(0, idx)) == p_idx as nat;
                lemma_small_mod(p_idx as nat, target_count as nat);
                assert(out@[host_idx] == Some(perm@[p_idx]));
                assert(out@[host_idx] == Some(t as usize));
            };
        }
        if count_non_null(hosts@) == target_count as nat {
            assert forall|a: int, b: int|
                0 <= a < hosts@.len() && 0 <= b < hosts@.len() && a != b
                && hosts@[a].is_some() && hosts@[b].is_some()
                implies out@[a] != out@[b]
            by {
                let ra = count_non_null(hosts@.subrange(0, a));
                let rb = count_non_null(hosts@.subrange(0, b));
                lemma_count_non_null_le(hosts@, a + 1, hosts@.len() as int);
                let sub_a1 = hosts@.subrange(0, a + 1);
                assert(sub_a1.drop_last() =~= hosts@.subrange(0, a));
                assert(sub_a1.last() == hosts@[a]);
                assert(ra < count_non_null(hosts@));
                lemma_count_non_null_le(hosts@, b + 1, hosts@.len() as int);
                let sub_b1 = hosts@.subrange(0, b + 1);
                assert(sub_b1.drop_last() =~= hosts@.subrange(0, b));
                assert(sub_b1.last() == hosts@[b]);
                assert(rb < count_non_null(hosts@));
                if a < b {
                    lemma_count_non_null_strict_mono(hosts@, a, b);
                } else {
                    lemma_count_non_null_strict_mono(hosts@, b, a);
                }
                assert(ra != rb);
                lemma_small_mod(ra, target_count as nat);
                lemma_small_mod(rb, target_count as nat);
                assert(out@[a] == Some(perm@[ra as int]));
                assert(out@[b] == Some(perm@[rb as int]));
            };
        }
    }

    out
}

pub open spec fn total(counts: Seq<usize>) -> nat
    decreases counts.len(),
{
    if counts.len() == 0 {
        0
    } else {
        total(counts.drop_last()) + counts.last() as nat
    }
}

proof fn lemma_total_increment(counts: Seq<usize>, i: int, v: usize)
    requires
        0 <= i < counts.len(),
        v == counts[i] + 1,
    ensures
        total(counts.update(i, v)) == total(counts) + 1,
    decreases counts.len(),
{
    let next = counts.update(i, v);
    if i == counts.len() - 1 {
        assert(next.drop_last() =~= counts.drop_last());
    } else {
        assert(next.drop_last() =~= counts.drop_last().update(i, v));
        lemma_total_increment(counts.drop_last(), i, v);
    }
}

proof fn lemma_total_at_least(counts: Seq<usize>, c: usize)
    requires
        forall|i: int| 0 <= i < counts.len() ==> #[trigger] counts[i] >= c,
    ensures
        total(counts) >= counts.len() * c,
    decreases counts.len(),
{
    if counts.len() > 0 {
        let init = counts.drop_last();
        assert forall|i: int| 0 <= i < init.len() implies #[trigger] init[i] >= c by {
            assert(init[i] == counts[i]);
        }
        lemma_total_at_least(init, c);
        assert((counts.len() - 1) * c + c == counts.len() * c) by (nonlinear_arith);
    }
}

proof fn lemma_total_constant(counts: Seq<usize>, c: usize)
    requires
        forall|i: int| 0 <= i < counts.len() ==> #[trigger] counts[i] == c,
    ensures
        total(counts) == counts.len() * c,
    decreases counts.len(),
{
    if counts.len() > 0 {
        let init = counts.drop_last();
        assert forall|i: int| 0 <= i < init.len() implies #[trigger] init[i] == c by {
            assert(init[i] == counts[i]);
        }
        lemma_total_constant(init, c);
        assert((counts.len() - 1) * c + c == counts.len() * c) by (nonlinear_arith);
    }
}

/// `open` lists every owner below `hi` exactly once, and no other.
pub open spec fn lists_open_owners(open: Seq<usize>, counts: Seq<usize>, hi: usize) -> bool {
    &&& forall|k: int| 0 <= k < open.len() ==> (#[trigger] open[k]) < counts.len()
            && counts[open[k] as int] < hi
    &&& forall|a: int, b: int| 0 <= a < open.len() && 0 <= b < open.len() && a != b
            ==> open[a] != open[b]
    &&& forall|o: int| 0 <= o < counts.len() && #[trigger] counts[o] < hi
            ==> seq_contains_val(open, o)
}

/// Counts per owner after the mandatory `lo` picks and the random picks up to `volume`,
/// mirroring `coverage.rs::plan_counts` for volumes that `@count(lo..hi)` allows.
pub fn plan_counts(
    order: &Vec<usize>,
    lo: usize,
    hi: usize,
    volume: usize,
    draws: &Vec<usize>,
) -> (counts: Vec<usize>)
    requires
        lo <= hi,
        is_permutation(order@, order@.len()),
        order@.len() * lo <= volume <= order@.len() * hi,
        draws@.len() == volume - order@.len() * lo,
    ensures
        counts@.len() == order@.len(),
        total(counts@) == volume,
        forall|o: int| 0 <= o < counts@.len() ==> lo <= #[trigger] counts@[o] <= hi,
{
    let mut counts: Vec<usize> = Vec::new();
    while counts.len() < order.len()
        invariant
            counts@.len() <= order@.len(),
            forall|o: int| 0 <= o < counts@.len() ==> #[trigger] counts@[o] == lo,
        decreases order@.len() - counts@.len(),
    {
        counts.push(lo);
    }
    proof {
        lemma_total_constant(counts@, lo);
    }

    let mut open: Vec<usize> = Vec::new();
    if lo < hi {
        let mut i: usize = 0;
        while i < order.len()
            invariant
                0 <= i <= order@.len(),
                open@ == order@.subrange(0, i as int),
            decreases order@.len() - i,
        {
            open.push(order[i]);
            i = i + 1;
            assert(open@ =~= order@.subrange(0, i as int));
        }
        assert(open@ =~= order@);
        assert(lists_open_owners(open@, counts@, hi));
    }

    let mut picked: usize = 0;
    while picked < draws.len()
        invariant
            0 <= picked <= draws@.len(),
            lo <= hi,
            counts@.len() == order@.len(),
            volume <= order@.len() * hi,
            draws@.len() == volume - order@.len() * lo,
            total(counts@) == order@.len() * lo + picked,
            forall|o: int| 0 <= o < counts@.len() ==> lo <= #[trigger] counts@[o] <= hi,
            lists_open_owners(open@, counts@, hi),
        decreases draws@.len() - picked,
    {
        proof {
            if open@.len() == 0 {
                assert forall|o: int| 0 <= o < counts@.len() implies #[trigger] counts@[o] >= hi by {
                    if counts@[o] < hi {
                        assert(seq_contains_val(open@, o));
                    }
                }
                lemma_total_at_least(counts@, hi);
                assert(false);
            }
        }
        let at = draws[picked] % open.len();
        let owner = open[at];
        let ghost old_counts = counts@;
        let ghost old_open = open@;
        let next = counts[owner] + 1;
        counts.set(owner, next);
        proof {
            lemma_total_increment(old_counts, owner as int, next);
        }
        if next >= hi {
            open.swap_remove(at);
            proof {
                let last = old_open.len() - 1;
                assert forall|k: int| 0 <= k < open@.len() implies (#[trigger] open@[k]) < counts@.len()
                    && counts@[open@[k] as int] < hi by {
                    let from = if k == at { last } else { k };
                    assert(open@[k] == old_open[from]);
                    assert(from != at);
                    assert(old_open[from] != old_open[at as int]);
                }
                assert forall|o: int| 0 <= o < counts@.len() && #[trigger] counts@[o] < hi
                    implies seq_contains_val(open@, o) by {
                    assert(o != owner);
                    assert(old_counts[o] < hi);
                    assert(seq_contains_val(old_open, o));
                    let k = choose|k: int| 0 <= k < old_open.len() && old_open[k] == o;
                    let to = if k == last { at as int } else { k };
                    assert(open@[to] == o);
                }
            }
        } else {
            assert forall|o: int| 0 <= o < counts@.len() && #[trigger] counts@[o] < hi
                implies seq_contains_val(open@, o) by {
                assert(old_counts[o] < hi);
            }
        }
        picked = picked + 1;
    }
    counts
}

} // verus!
