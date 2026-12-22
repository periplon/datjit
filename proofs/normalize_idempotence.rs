//! Formal verification of document normalization: index deduplication idempotence and
//! collision-free polymorphic discriminator suffix selection.
//!
//! Models `crates/datjit-core/src/normalize.rs`
//! (`normalize_entity_indexes`, `free_discriminator_name`) on abstract index keys. Which
//! indexes are inferred, and the `normalize_reverse_references` and `normalize_bare_words`
//! passes, are not modelled.
//!
//! Proven properties:
//! 1. **Manual prefix preservation**: when `manual` index keys are distinct, `manual`
//!    appears verbatim as the exact prefix of `normalize_indexes_dedup(manual, inferred)`.
//! 2. **Zero duplicate keys**: the output of `normalize_indexes_dedup` has pairwise distinct keys.
//! 3. **Idempotence**: `normalize_indexes_dedup(&out, inferred) == out` — running
//!    normalization twice produces the exact same index list as running it once!
//! 4. **Collision-free discriminator suffix selection**: `select_free_discriminator_suffix`
//!    terminates in at most `used.len() + 1` steps and ALWAYS picks a suffix disjoint
//!    from every existing field name.

use vstd::prelude::*;

verus! {

/// Pairwise distinctness of a sequence of canonical index keys.
pub open spec fn no_duplicates(s: Seq<u64>) -> bool {
    forall|i: int, j: int| 0 <= i < s.len() && 0 <= j < s.len() && i != j ==> s[i] != s[j]
}

/// Element membership predicate with a clean trigger.
pub open spec fn key_in_seq(s: Seq<u64>, key: u64) -> bool {
    exists|i: int| 0 <= i < s.len() && s[i] == key
}

fn contains_key(xs: &Vec<u64>, key: u64) -> (found: bool)
    ensures
        found == key_in_seq(xs@, key),
{
    let mut i: usize = 0;
    while i < xs.len()
        invariant
            0 <= i <= xs@.len(),
            forall|k: int| 0 <= k < i ==> xs@[k] != key,
        decreases xs@.len() - i,
    {
        if xs[i] == key {
            return true;
        }
        i = i + 1;
    }
    false
}

/// Deduplicating index normalizer modelling `normalize.rs::normalize_entity_indexes`.
///
/// Manual indexes always win: all distinct manual keys appear first in original order,
/// followed by each inferred key not already present.
pub fn normalize_indexes_dedup(manual: &Vec<u64>, inferred: &Vec<u64>) -> (out: Vec<u64>)
    ensures
        no_duplicates(out@),
        // Manual prefix preservation: if `manual` already has no duplicates, it is preserved verbatim!
        no_duplicates(manual@) ==> (
            out@.len() >= manual@.len()
            && out@.subrange(0, manual@.len() as int) =~= manual@
        ),
        // Coverage: every manual or inferred key is present in `out`, and no extraneous key is added.
        forall|i: int| 0 <= i < manual@.len() ==> #[trigger] key_in_seq(out@, manual@[i]),
        forall|i: int| 0 <= i < inferred@.len() ==> #[trigger] key_in_seq(out@, inferred@[i]),
        forall|i: int| 0 <= i < out@.len() ==>
            key_in_seq(manual@, #[trigger] out@[i]) || key_in_seq(inferred@, out@[i]),
        // Fixed-point property: if `manual` is already deduplicated and covers all `inferred`, `out == manual`!
        (no_duplicates(manual@)
         && (forall|i: int| 0 <= i < inferred@.len() ==> #[trigger] key_in_seq(manual@, inferred@[i])))
            ==> (out@ =~= manual@),
{
    let mut out: Vec<u64> = Vec::new();
    let ghost manual_uniq = no_duplicates(manual@);

    // Phase 1: copy manual indexes (deduplicating if manual itself contained duplicates).
    let mut i: usize = 0;
    while i < manual.len()
        invariant
            0 <= i <= manual@.len(),
            manual_uniq == no_duplicates(manual@),
            no_duplicates(out@),
            manual_uniq ==> (out@.len() == i && out@ =~= manual@.subrange(0, i as int)),
            forall|k: int| 0 <= k < i ==> #[trigger] key_in_seq(out@, manual@[k]),
            forall|k: int| 0 <= k < out@.len() ==> key_in_seq(manual@, #[trigger] out@[k]),
        decreases manual@.len() - i,
    {
        let key = manual[i];
        if !contains_key(&out, key) {
            let ghost prev_out = out@;
            out.push(key);
            proof {
                assert forall|k: int| 0 <= k < i implies #[trigger] key_in_seq(out@, manual@[k]) by {
                    assert(key_in_seq(prev_out, manual@[k]));
                    let idx = choose|idx: int| 0 <= idx < prev_out.len() && prev_out[idx] == manual@[k];
                    assert(out@[idx] == manual@[k]);
                };
                assert(out@[out@.len() - 1] == key);
                assert(key_in_seq(out@, manual@[i as int]));
                assert forall|k: int| 0 <= k < out@.len() implies key_in_seq(manual@, #[trigger] out@[k]) by {
                    if k < prev_out.len() {
                        assert(out@[k] == prev_out[k]);
                    } else {
                        assert(manual@[i as int] == key);
                    }
                };
            }
        } else {
            proof {
                if manual_uniq {
                    let idx = choose|idx: int| 0 <= idx < out@.len() && out@[idx] == key;
                    assert(manual@[idx] == key && manual@[i as int] == key && idx != i as int);
                }
            }
        }
        i = i + 1;
    }

    let ghost after_manual = out@;
    proof {
        if manual_uniq {
            assert(manual@.subrange(0, manual@.len() as int) =~= manual@);
            assert(after_manual =~= manual@);
        }
    }

    // Phase 2: append inferred indexes whose key is not yet seen.
    let mut j: usize = 0;
    while j < inferred.len()
        invariant
            0 <= j <= inferred@.len(),
            manual_uniq == no_duplicates(manual@),
            manual_uniq ==> after_manual =~= manual@,
            no_duplicates(out@),
            out@.len() >= after_manual.len(),
            out@.subrange(0, after_manual.len() as int) =~= after_manual,
            forall|k: int| 0 <= k < manual@.len() ==> #[trigger] key_in_seq(out@, manual@[k]),
            forall|k: int| 0 <= k < j ==> #[trigger] key_in_seq(out@, inferred@[k]),
            forall|k: int| 0 <= k < out@.len() ==>
                key_in_seq(manual@, #[trigger] out@[k]) || key_in_seq(inferred@, out@[k]),
            (manual_uniq
             && (forall|k: int| 0 <= k < inferred@.len() ==> #[trigger] key_in_seq(manual@, inferred@[k])))
                ==> (out@ =~= manual@),
        decreases inferred@.len() - j,
    {
        let key = inferred[j];
        if !contains_key(&out, key) {
            let ghost prev_out = out@;
            out.push(key);
            proof {
                assert forall|k: int| 0 <= k < manual@.len() implies #[trigger] key_in_seq(out@, manual@[k]) by {
                    assert(key_in_seq(prev_out, manual@[k]));
                    let idx = choose|idx: int| 0 <= idx < prev_out.len() && prev_out[idx] == manual@[k];
                    assert(out@[idx] == manual@[k]);
                };
                assert forall|k: int| 0 <= k < j implies #[trigger] key_in_seq(out@, inferred@[k]) by {
                    assert(key_in_seq(prev_out, inferred@[k]));
                    let idx = choose|idx: int| 0 <= idx < prev_out.len() && prev_out[idx] == inferred@[k];
                    assert(out@[idx] == inferred@[k]);
                };
                assert(out@[out@.len() - 1] == key);
                assert(key_in_seq(out@, inferred@[j as int]));
                assert forall|k: int| 0 <= k < out@.len() implies
                    key_in_seq(manual@, #[trigger] out@[k]) || key_in_seq(inferred@, out@[k])
                by {
                    if k < prev_out.len() {
                        assert(out@[k] == prev_out[k]);
                    } else {
                        assert(inferred@[j as int] == key);
                    }
                };
            }
        }
        j = j + 1;
    }

    out
}

/// Idempotence theorem: normalizing twice yields the EXACT same vector as normalizing once.
pub fn normalize_indexes_idempotent(manual: &Vec<u64>, inferred: &Vec<u64>) -> (pair: (Vec<u64>, Vec<u64>))
    ensures
        pair.0@ =~= pair.1@,
{
    let once = normalize_indexes_dedup(manual, inferred);
    let twice = normalize_indexes_dedup(&once, inferred);
    (once, twice)
}

/// Membership helper for `usize` suffix sets.
pub open spec fn suffix_in_seq(used: Seq<usize>, s: usize) -> bool {
    exists|i: int| 0 <= i < used.len() && used[i] == s
}

fn contains_suffix(used: &Vec<usize>, cand: usize) -> (found: bool)
    ensures
        found == suffix_in_seq(used@, cand),
{
    let mut i: usize = 0;
    while i < used.len()
        invariant
            0 <= i <= used@.len(),
            forall|k: int| 0 <= k < i ==> used@[k] != cand,
        decreases used@.len() - i,
    {
        if used[i] == cand {
            return true;
        }
        i = i + 1;
    }
    false
}

/// Pigeonhole guarantee: in `2..(used.len() + 3)` (which has `used.len() + 1` distinct candidates),
/// there MUST exist at least one candidate not present in `used`!
proof fn lemma_free_suffix_exists(used: Seq<usize>)
    requires
        used.len() + 3 <= usize::MAX,
    ensures
        exists|c: int| 2 <= c <= used.len() + 2 && !#[trigger] suffix_in_seq(used, c as usize),
{
    lemma_missing_in_range(used, 2, used.len() + 1);
}

proof fn lemma_missing_in_range(used: Seq<usize>, start: int, count: nat)
    requires
        count > used.len(),
        start >= 0,
        start + count <= usize::MAX,
    ensures
        exists|c: int| start <= c < start + count && !#[trigger] suffix_in_seq(used, c as usize),
    decreases used.len(),
{
    if used.len() == 0 {
        assert(start <= start < start + count && !suffix_in_seq(used, start as usize));
    } else if !suffix_in_seq(used, start as usize) {
        assert(start <= start < start + count && !suffix_in_seq(used, start as usize));
    } else {
        let p = choose|p: int| 0 <= p < used.len() && used[p] == start as usize;
        let used2 = used.subrange(0, p) + used.subrange(p + 1, used.len() as int);
        assert(used2.len() == used.len() - 1);
        lemma_missing_in_range(used2, start + 1, (count - 1) as nat);
        let c = choose|c: int|
            start + 1 <= c < start + count && !#[trigger] suffix_in_seq(used2, c as usize);
        assert(!suffix_in_seq(used, c as usize)) by {
            if suffix_in_seq(used, c as usize) {
                let q = choose|q: int| 0 <= q < used.len() && used[q] == c as usize;
                assert(q != p);
                if q < p {
                    assert(used2[q] == c as usize);
                } else {
                    assert(used2[q - 1] == c as usize);
                }
            }
        };
    }
}

/// Collision-free polymorphic discriminator suffix selection mirroring
/// `normalize.rs::free_discriminator_name`.
///
/// - Returns `0` (`<field>_type`) whenever the base name is unused.
/// - Otherwise returns the smallest integer `k >= 2` (`<field>_type_{k}`) not present
///   in `used_suffixes`, proven to terminate in at most `used_suffixes.len() + 1` iterations.
pub fn select_free_discriminator_suffix(used_base: bool, used_suffixes: &Vec<usize>) -> (choice: usize)
    requires
        used_suffixes@.len() + 3 <= usize::MAX,
    ensures
        !used_base ==> choice == 0,
        used_base ==> (
            choice >= 2
            && choice <= used_suffixes@.len() + 2
            && !suffix_in_seq(used_suffixes@, choice)
            && forall|k: usize| 2 <= k < choice ==> #[trigger] suffix_in_seq(used_suffixes@, k)
        ),
{
    if !used_base {
        return 0;
    }

    proof {
        lemma_free_suffix_exists(used_suffixes@);
    }

    let limit = used_suffixes.len() + 2;
    let mut cand: usize = 2;
    while cand <= limit
        invariant
            used_base,
            2 <= cand <= limit + 1,
            limit == used_suffixes@.len() + 2,
            limit < usize::MAX,
            forall|k: usize| 2 <= k < cand ==> #[trigger] suffix_in_seq(used_suffixes@, k),
            exists|c: int| 2 <= c <= limit && !#[trigger] suffix_in_seq(used_suffixes@, c as usize),
        decreases limit + 1 - cand,
    {
        if !contains_suffix(used_suffixes, cand) {
            return cand;
        }
        cand = cand + 1;
    }

    // Unreachable by pigeonhole: every `c in 2..=limit` was in `used_suffixes`, contradicting `exists|c|`.
    proof {
        let c = choose|c: int| 2 <= c <= limit && !#[trigger] suffix_in_seq(used_suffixes@, c as usize);
        assert(2 <= (c as usize) < cand);
        assert(suffix_in_seq(used_suffixes@, c as usize));
    }
    2
}

} // verus!
