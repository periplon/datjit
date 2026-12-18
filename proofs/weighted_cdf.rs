//! Formal verification of weighted cumulative distribution construction, binary-search
//! CDF selection, and linear-scan weighted selection (with zero-weight skipping).
//!
//! Models `crates/datjit-corpus/src/overlay.rs::sample_weighted_entries` and
//! `crates/datjit-generator/src/distribution.rs::sample_weighted_index`.
//!
//! Proven properties:
//! 1. **Strict CDF monotonicity**: positive weights produce a strictly increasing CDF.
//! 2. **Total weight conservation**: `cdf[n - 1] == sum(weights)`.
//! 3. **Bounds safety**: `select_by_cdf(cdf, draw)` always returns `idx < weights.len()`.
//! 4. **Exact CDF interval membership & uniqueness**:
//!    `(idx == 0 || cdf[idx - 1] <= draw) && draw < cdf[idx]`, and `idx` is unique.
//! 5. **Linear-scan equivalence & zero-weight skipping**: `select_by_linear_scan`
//!    (matching the exact production `if pick < w { return i } else { pick -= w }` loop
//!    with `if w == 0 { continue }`) never selects a zero-weight entry, lands in the exact
//!    half-open prefix-sum interval `[sum(0..idx), sum(0..idx+1))`, and returns the EXACT
//!    same index as `select_by_cdf(&build_cdf(weights), draw)` for all positive weights!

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

/// Uniqueness theorem: for any strictly increasing `cdf` and `draw < cdf[n - 1]`,
/// at most one index satisfies the half-open CDF interval condition.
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
    if i < j {
        assert(i <= j - 1);
        if i == j - 1 {
            assert(cdf[i] == cdf[j - 1]);
        } else {
            assert(cdf[i] < cdf[j - 1]);
        }
    } else if j < i {
        assert(j <= i - 1);
        if j == i - 1 {
            assert(cdf[j] == cdf[i - 1]);
        } else {
            assert(cdf[j] < cdf[i - 1]);
        }
    }
}

/// Linear-scan weighted selection directly matching `distribution.rs::sample_weighted_index`
/// (with zero-weight skipping) and `overlay.rs::sample_weighted_entries` (positive-only):
///
/// ```text
/// if w == 0 { continue; }
/// if pick < w { return i; }
/// pick -= w;
/// ```
///
/// Proves:
/// 1. Bounds safety: `idx < weights.len()`.
/// 2. Zero-weight exclusion: `weights[idx] > 0`.
/// 3. Exact CDF interval membership:
///    `sum_weights(weights[0..idx]) <= draw < sum_weights(weights[0..idx+1])`.
pub fn select_by_linear_scan(weights: &Vec<u64>, draw: u64) -> (idx: usize)
    requires
        weights@.len() > 0,
        sum_weights(weights@) > 0,
        (draw as int) < sum_weights(weights@),
    ensures
        idx < weights@.len(),
        weights@[idx as int] > 0,
        sum_weights(weights@.subrange(0, idx as int)) <= draw as int,
        (draw as int) < sum_weights(weights@.subrange(0, idx as int + 1)),
{
    let mut pick: u64 = draw;
    let mut i: usize = 0;

    while i < weights.len()
        invariant
            0 <= i <= weights@.len(),
            (draw as int) < sum_weights(weights@),
            // Exact subtraction invariant: `pick + sum(weights[0..i]) == draw`!
            (pick as int) + sum_weights(weights@.subrange(0, i as int)) == draw as int,
        decreases weights@.len() - i,
    {
        let w = weights[i];
        let ghost sub_i = weights@.subrange(0, i as int);
        let ghost sub_next = weights@.subrange(0, (i + 1) as int);
        proof {
            assert(sub_next.drop_last() =~= sub_i);
            assert(sub_next.last() == w);
            assert(sum_weights(sub_next) == sum_weights(sub_i) + w as int);
        }
        if w == 0 {
            i = i + 1;
            continue;
        }
        if pick < w {
            return i;
        }
        pick = pick - w;
        i = i + 1;
    }

    // Unreachable: at `i == weights.len()`, `pick + sum_weights(weights) == draw < sum_weights(weights)`,
    // contradicting `pick >= 0`.
    proof {
        assert(weights@.subrange(0, weights@.len() as int) =~= weights@);
        assert((pick as int) + sum_weights(weights@) == draw as int);
        assert(false);
    }
    0
}

/// End-to-end weighted sampling equivalence theorem:
/// for all strictly positive weights and `draw < sum(weights)`, the production linear scan
/// (`select_by_linear_scan`) returns the EXACT same unique index as binary-search CDF
/// selection (`select_by_cdf(&build_cdf(weights), draw)`)!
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
        // Connect `idx_lin`'s prefix-sum interval to `cdf@`:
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
