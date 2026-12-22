//! Formal verification of weighted cumulative distribution construction, binary-search
//! CDF selection, and linear-scan weighted selection (with zero-weight skipping).
//!
//! Models `crates/datjit-corpus/src/overlay.rs::sample_weighted_entries` and
//! `crates/datjit-generator/src/distribution.rs`: the linear scan of `sample_weighted_index`,
//! and the binary search over prefix sums of `WeightedIndex::sample`, which must choose the same
//! index. The weights here are integers. With floating point the two can differ next to a sum,
//! where `WeightedIndex::sample` falls back to the scan; that is tested, not proved.
//!
//! Proven properties:
//! 1. **Strict & non-decreasing CDF monotonicity**: positive weights produce a strictly
//!    increasing CDF (`build_cdf`), and arbitrary non-negative weights with `sum > 0`
//!    produce a non-decreasing CDF (`build_cdf_nonneg`).
//! 2. **Total weight conservation**: `cdf[n - 1] == sum(weights)`.
//! 3. **Bounds safety**: `select_by_cdf` and `select_by_cdf_nonneg` always return `idx < weights.len()`.
//! 4. **Exact CDF interval membership & uniqueness**:
//!    `(idx == 0 || cdf[idx - 1] <= draw) && draw < cdf[idx]`, and `idx` is unique even
//!    for non-decreasing CDFs with zero weights!
//! 5. **Linear-scan equivalence, zero-weight skipping & `last_positive` fallback**:
//!    `select_by_linear_scan` (matching `distribution.rs::scan`, which also skips weights of zero)
//!    - ALWAYS guarantees `weights[idx] > 0`, even when `draw >= sum_weights(weights)`
//!      (via `last_positive` fallback to the last positive entry)!
//!    - For `draw < sum_weights(weights)`, lands in the exact half-open prefix-sum interval
//!      `[sum(0..idx), sum(0..idx+1))` and returns the EXACT same index as
//!      `select_by_cdf_nonneg(&build_cdf_nonneg(weights), draw)` for ALL non-negative weights
//!      with `sum > 0`!

use vstd::prelude::*;

verus! {

/// Recursive sum of weights in `weights`.
pub open spec fn sum_weights(weights: Seq<u64>) -> int
    decreases weights.len(),
{
    if weights.len() == 0 {
        0
    } else {
        sum_weights(weights.drop_last()) + weights.last() as int
    }
}

/// Strictly increasing sequence predicate.
pub open spec fn is_strictly_increasing(s: Seq<u64>) -> bool {
    forall|i: int, j: int| 0 <= i < j < s.len() ==> s[i] < s[j]
}

/// Non-decreasing sequence predicate (allows zero weights in generalized CDFs).
pub open spec fn is_non_decreasing(s: Seq<u64>) -> bool {
    forall|i: int, j: int| 0 <= i < j < s.len() ==> s[i] <= s[j]
}

proof fn lemma_sum_weights_nonneg(weights: Seq<u64>)
    ensures
        sum_weights(weights) >= 0,
    decreases weights.len(),
{
    if weights.len() > 0 {
        lemma_sum_weights_nonneg(weights.drop_last());
    }
}

proof fn lemma_sum_weights_prefix_le_total(weights: Seq<u64>, k: int)
    requires
        0 <= k <= weights.len(),
    ensures
        sum_weights(weights.subrange(0, k)) <= sum_weights(weights),
    decreases weights.len() - k,
{
    if k == weights.len() {
        assert(weights.subrange(0, k) =~= weights);
    } else {
        lemma_sum_weights_prefix_le_total(weights.drop_last(), k);
        assert(weights.drop_last().subrange(0, k) =~= weights.subrange(0, k));
    }
}

/// Build cumulative distribution function `cdf` from strictly positive weights.
pub fn build_cdf(weights: &Vec<u64>) -> (cdf: Vec<u64>)
    requires
        weights@.len() > 0,
        forall|i: int| 0 <= i < weights@.len() ==> (#[trigger] weights@[i]) > 0,
        sum_weights(weights@) <= u64::MAX as int,
    ensures
        cdf@.len() == weights@.len(),
        is_strictly_increasing(cdf@),
        forall|i: int| 0 <= i < cdf@.len() ==>
            cdf@[i] as int == sum_weights(weights@.subrange(0, i + 1)),
        cdf@[cdf@.len() - 1] as int == sum_weights(weights@),
{
    let mut cdf: Vec<u64> = Vec::new();
    let mut acc: u64 = 0;
    let mut i: usize = 0;

    while i < weights.len()
        invariant
            0 <= i <= weights@.len(),
            cdf@.len() == i,
            acc as int == sum_weights(weights@.subrange(0, i as int)),
            forall|k: int| 0 <= k < weights@.len() ==> (#[trigger] weights@[k]) > 0,
            sum_weights(weights@) <= u64::MAX as int,
            forall|k: int| 0 <= k < i ==>
                cdf@[k] as int == sum_weights(weights@.subrange(0, k + 1)),
            is_strictly_increasing(cdf@),
            i > 0 ==> acc == cdf@[i - 1],
        decreases weights@.len() - i,
    {
        let w = weights[i];
        proof {
            let sub_next = weights@.subrange(0, (i + 1) as int);
            assert(sub_next.drop_last() =~= weights@.subrange(0, i as int));
            assert(sub_next.last() == w);
            lemma_sum_weights_prefix_le_total(weights@, (i + 1) as int);
            assert(acc as int + w as int == sum_weights(sub_next));
            assert(acc as int + w as int <= u64::MAX as int);
        }
        acc = acc + w;
        cdf.push(acc);
        i = i + 1;
    }

    proof {
        assert(weights@.subrange(0, weights@.len() as int) =~= weights@);
    }

    cdf
}

/// Binary-search selection over a strictly increasing `cdf` for `draw < cdf[n - 1]`.
///
/// Returns the unique `idx < cdf.len()` such that
/// `(idx == 0 || cdf[idx - 1] <= draw) && draw < cdf[idx]`.
pub fn select_by_cdf(cdf: &Vec<u64>, draw: u64) -> (idx: usize)
    requires
        cdf@.len() > 0,
        is_strictly_increasing(cdf@),
        draw < cdf@[cdf@.len() - 1],
    ensures
        idx < cdf@.len(),
        (idx == 0 || cdf@[idx - 1] <= draw) && draw < cdf@[idx as int],
{
    let mut lo: usize = 0;
    let mut hi: usize = cdf.len() - 1;

    while lo < hi
        invariant
            0 <= lo <= hi < cdf@.len(),
            is_strictly_increasing(cdf@),
            draw < cdf@[hi as int],
            lo == 0 || cdf@[lo - 1] <= draw,
        decreases hi - lo,
    {
        let mid = lo + (hi - lo) / 2;
        if draw < cdf[mid] {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }

    lo
}

/// Uniqueness theorem for general non-decreasing CDFs (allowing zero weights):
/// for any non-decreasing `cdf` and `draw`, at most one index satisfies
/// `(i == 0 || cdf[i - 1] <= draw) && draw < cdf[i]`.
pub proof fn lemma_nonneg_cdf_interval_unique(cdf: Seq<u64>, draw: u64, i: int, j: int)
    requires
        is_non_decreasing(cdf),
        0 <= i < cdf.len(),
        0 <= j < cdf.len(),
        (i == 0 || cdf[i - 1] <= draw) && draw < cdf[i],
        (j == 0 || cdf[j - 1] <= draw) && draw < cdf[j],
    ensures
        i == j,
{
    if i < j {
        assert(i <= j - 1);
        if i == j - 1 {
            assert(cdf[i] == cdf[j - 1]);
        } else {
            assert(cdf[i] <= cdf[j - 1]);
        }
    } else if j < i {
        assert(j <= i - 1);
        if j == i - 1 {
            assert(cdf[j] == cdf[i - 1]);
        } else {
            assert(cdf[j] <= cdf[i - 1]);
        }
    }
}

/// Uniqueness theorem for strictly increasing CDFs (special case of `lemma_nonneg_cdf_interval_unique`).
pub proof fn lemma_cdf_interval_unique(cdf: Seq<u64>, draw: u64, i: int, j: int)
    requires
        is_strictly_increasing(cdf),
        0 <= i < cdf.len(),
        0 <= j < cdf.len(),
        (i == 0 || cdf[i - 1] <= draw) && draw < cdf[i],
        (j == 0 || cdf[j - 1] <= draw) && draw < cdf[j],
    ensures
        i == j,
{
    lemma_nonneg_cdf_interval_unique(cdf, draw, i, j);
}

/// Generalized CDF construction for arbitrary non-negative weights with `sum_weights > 0`.
pub fn build_cdf_nonneg(weights: &Vec<u64>) -> (cdf: Vec<u64>)
    requires
        weights@.len() > 0,
        sum_weights(weights@) > 0,
        sum_weights(weights@) <= u64::MAX as int,
    ensures
        cdf@.len() == weights@.len(),
        is_non_decreasing(cdf@),
        forall|i: int| 0 <= i < cdf@.len() ==>
            cdf@[i] as int == sum_weights(weights@.subrange(0, i + 1)),
        cdf@[cdf@.len() - 1] as int == sum_weights(weights@),
{
    let mut cdf: Vec<u64> = Vec::new();
    let mut acc: u64 = 0;
    let mut i: usize = 0;

    while i < weights.len()
        invariant
            0 <= i <= weights@.len(),
            cdf@.len() == i,
            acc as int == sum_weights(weights@.subrange(0, i as int)),
            sum_weights(weights@) <= u64::MAX as int,
            forall|k: int| 0 <= k < i ==>
                cdf@[k] as int == sum_weights(weights@.subrange(0, k + 1)),
            is_non_decreasing(cdf@),
            i > 0 ==> acc == cdf@[i - 1],
        decreases weights@.len() - i,
    {
        let w = weights[i];
        proof {
            let sub_next = weights@.subrange(0, (i + 1) as int);
            assert(sub_next.drop_last() =~= weights@.subrange(0, i as int));
            assert(sub_next.last() == w);
            lemma_sum_weights_prefix_le_total(weights@, (i + 1) as int);
            assert(acc as int + w as int == sum_weights(sub_next));
            assert(acc as int + w as int <= u64::MAX as int);
        }
        acc = acc + w;
        cdf.push(acc);
        i = i + 1;
    }

    proof {
        assert(weights@.subrange(0, weights@.len() as int) =~= weights@);
    }

    cdf
}

/// Generalized binary-search CDF selection over any non-decreasing `cdf` (`draw < cdf[n - 1]`).
///
/// Automatically skips all zero-weight plateaus because `(idx == 0 || cdf[idx - 1] <= draw) && draw < cdf[idx]`
/// implies `cdf[idx] > cdf[idx - 1]` (or `cdf[0] > 0`), i.e., `weights[idx] > 0`!
pub fn select_by_cdf_nonneg(cdf: &Vec<u64>, draw: u64) -> (idx: usize)
    requires
        cdf@.len() > 0,
        is_non_decreasing(cdf@),
        draw < cdf@[cdf@.len() - 1],
    ensures
        idx < cdf@.len(),
        (idx == 0 || cdf@[idx - 1] <= draw) && draw < cdf@[idx as int],
{
    let mut lo: usize = 0;
    let mut hi: usize = cdf.len() - 1;

    while lo < hi
        invariant
            0 <= lo <= hi < cdf@.len(),
            is_non_decreasing(cdf@),
            draw < cdf@[hi as int],
            lo == 0 || cdf@[lo - 1] <= draw,
        decreases hi - lo,
    {
        let mid = lo + (hi - lo) / 2;
        if draw < cdf[mid] {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }

    lo
}

/// Linear-scan weighted selection directly matching `distribution.rs::scan` as called by
/// `sample_weighted_index` (with zero-weight skipping AND `last_positive` fallback):
///
/// ```text
/// let mut last_positive = 0;
/// for (i, &w) in weights.iter().enumerate() {
///     if w == 0 { continue; }
///     last_positive = i;
///     if pick < w { return i; }
///     pick -= w;
/// }
/// last_positive
/// ```
///
/// Proves for ANY `draw: u64` (including `draw >= sum_weights(weights)`):
/// 1. Bounds safety: `idx < weights.len()`.
/// 2. **Zero-weight exclusion ALWAYS**: `weights[idx] > 0`, even on `last_positive` fallback!
/// 3. Exact CDF interval membership when `draw < sum_weights(weights)`:
///    `sum_weights(weights[0..idx]) <= draw < sum_weights(weights[0..idx+1])`.
/// 4. Exact `last_positive` fallback when `draw >= sum_weights(weights)`:
///    `forall j: idx < j < weights.len() ==> weights[j] == 0`.
pub fn select_by_linear_scan(weights: &Vec<u64>, draw: u64) -> (idx: usize)
    requires
        weights@.len() > 0,
        sum_weights(weights@) > 0,
    ensures
        idx < weights@.len(),
        weights@[idx as int] > 0,
        ((draw as int) < sum_weights(weights@)) ==> (
            sum_weights(weights@.subrange(0, idx as int)) <= draw as int
            && (draw as int) < sum_weights(weights@.subrange(0, idx as int + 1))
        ),
        ((draw as int) >= sum_weights(weights@)) ==> (
            forall|j: int| idx < j < weights@.len() ==> weights@[j] == 0
        ),
{
    let mut pick: u64 = draw;
    let mut last_positive: usize = 0;
    let ghost mut saw_positive: bool = false;
    let mut i: usize = 0;

    while i < weights.len()
        invariant
            0 <= i <= weights@.len(),
            sum_weights(weights@) > 0,
            // Exact subtraction invariant: `pick + sum(weights[0..i]) == draw`!
            (pick as int) + sum_weights(weights@.subrange(0, i as int)) == draw as int,
            saw_positive <==> sum_weights(weights@.subrange(0, i as int)) > 0,
            saw_positive ==> (
                last_positive < i
                && weights@[last_positive as int] > 0
                && forall|j: int| last_positive < j < i ==> weights@[j] == 0
            ),
        decreases weights@.len() - i,
    {
        let w = weights[i];
        let ghost sub_i = weights@.subrange(0, i as int);
        let ghost sub_next = weights@.subrange(0, (i + 1) as int);
        proof {
            assert(sub_next.drop_last() =~= sub_i);
            assert(sub_next.last() == w);
            assert(sum_weights(sub_next) == sum_weights(sub_i) + w as int);
            lemma_sum_weights_nonneg(sub_i);
        }
        if w == 0 {
            i = i + 1;
            continue;
        }
        last_positive = i;
        proof {
            saw_positive = true;
        }
        if pick < w {
            proof {
                lemma_sum_weights_prefix_le_total(weights@, (i + 1) as int);
                assert((draw as int) < sum_weights(sub_next));
                assert((draw as int) < sum_weights(weights@));
            }
            return i;
        }
        pick = pick - w;
        i = i + 1;
    }

    proof {
        assert(weights@.subrange(0, weights@.len() as int) =~= weights@);
        assert(saw_positive);
        assert((pick as int) + sum_weights(weights@) == draw as int);
        assert((draw as int) >= sum_weights(weights@));
    }
    last_positive
}

/// Generalized weighted sampling equivalence theorem for ALL non-negative weights
/// (`sum_weights(weights@) > 0`, including weights containing zeros!):
/// `select_by_linear_scan(weights, draw)` returns the EXACT same unique index as
/// `select_by_cdf_nonneg(&build_cdf_nonneg(weights), draw)` and guarantees `weights[idx] > 0`.
pub fn weighted_sample_linear_equals_cdf_nonneg(weights: &Vec<u64>, draw: u64) -> (pair: (usize, usize))
    requires
        weights@.len() > 0,
        sum_weights(weights@) > 0,
        sum_weights(weights@) <= u64::MAX as int,
        (draw as int) < sum_weights(weights@),
    ensures
        pair.0 == pair.1,
        pair.0 < weights@.len(),
        weights@[pair.0 as int] > 0,
        sum_weights(weights@.subrange(0, pair.0 as int)) <= draw as int,
        (draw as int) < sum_weights(weights@.subrange(0, pair.0 as int + 1)),
{
    let cdf = build_cdf_nonneg(weights);
    let idx_cdf = select_by_cdf_nonneg(&cdf, draw);
    let idx_lin = select_by_linear_scan(weights, draw);
    proof {
        assert((idx_lin == 0 || cdf@[idx_lin - 1] <= draw) && draw < cdf@[idx_lin as int]) by {
            assert(cdf@[idx_lin as int] as int == sum_weights(weights@.subrange(0, idx_lin as int + 1)));
            if idx_lin > 0 {
                assert(cdf@[idx_lin - 1] as int == sum_weights(weights@.subrange(0, idx_lin as int)));
            }
        };
        lemma_nonneg_cdf_interval_unique(cdf@, draw, idx_cdf as int, idx_lin as int);
    }
    (idx_lin, idx_cdf)
}

/// Strictly-positive specialization: `select_by_linear_scan` equals `select_by_cdf(&build_cdf(weights), draw)`.
pub fn weighted_sample_linear_equals_cdf(weights: &Vec<u64>, draw: u64) -> (pair: (usize, usize))
    requires
        weights@.len() > 0,
        forall|i: int| 0 <= i < weights@.len() ==> (#[trigger] weights@[i]) > 0,
        sum_weights(weights@) <= u64::MAX as int,
        (draw as int) < sum_weights(weights@),
    ensures
        pair.0 == pair.1,
        pair.0 < weights@.len(),
        (pair.0 == 0 || sum_weights(weights@.subrange(0, pair.0 as int)) <= draw as int),
        (draw as int) < sum_weights(weights@.subrange(0, pair.0 as int + 1)),
{
    let cdf = build_cdf(weights);
    let idx_cdf = select_by_cdf(&cdf, draw);
    let idx_lin = select_by_linear_scan(weights, draw);
    proof {
        assert((idx_lin == 0 || cdf@[idx_lin - 1] <= draw) && draw < cdf@[idx_lin as int]) by {
            assert(cdf@[idx_lin as int] as int == sum_weights(weights@.subrange(0, idx_lin as int + 1)));
            if idx_lin > 0 {
                assert(cdf@[idx_lin - 1] as int == sum_weights(weights@.subrange(0, idx_lin as int)));
            }
        };
        lemma_cdf_interval_unique(cdf@, draw, idx_cdf as int, idx_lin as int);
    }
    (idx_lin, idx_cdf)
}

/// End-to-end weighted sampling theorem combining `build_cdf` and `select_by_cdf`.
pub fn weighted_sample_index(weights: &Vec<u64>, draw: u64) -> (idx: usize)
    requires
        weights@.len() > 0,
        forall|i: int| 0 <= i < weights@.len() ==> (#[trigger] weights@[i]) > 0,
        sum_weights(weights@) <= u64::MAX as int,
        (draw as int) < sum_weights(weights@),
    ensures
        idx < weights@.len(),
        (idx == 0 || sum_weights(weights@.subrange(0, idx as int)) <= draw as int),
        (draw as int) < sum_weights(weights@.subrange(0, idx as int + 1)),
{
    let cdf = build_cdf(weights);
    select_by_cdf(&cdf, draw)
}

} // verus!
