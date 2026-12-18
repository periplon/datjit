//! Formal verification of Fisher-Yates permutation preservation and `@coverage(all)`
//! surjection/bijection guarantees.
//!
//! Models `crates/datjit-generator/src/passes/coverage.rs::apply_coverage`.
//!
//! Proven properties:
//! 1. **Identity permutation**: `[0, 1, ..., n - 1]` is a valid permutation of `0..n`.
//! 2. **Swap preservation**: swapping any two indices `i, j < n` preserves `is_permutation`
//!    (establishing the loop invariant of Fisher-Yates shuffle).
//! 3. **Surjectivity**: when `host_count >= target_count > 0`, `assign_coverage` hits
//!    EVERY target `0 <= t < target_count` at least once.
//! 4. **Bijectivity**: when `host_count == target_count > 0`, `assign_coverage` is both
//!    surjective and injective (a true bijection onto `0..target_count`).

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

} // verus!
