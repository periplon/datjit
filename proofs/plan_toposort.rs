//! Formal verification of Kahn's topological sort and cycle-witness soundness.
//!
//! Models `crates/datjit-core/src/plan.rs::topological_sort` on an abstract dependency
//! matrix. How the edges are found (`type_refs`, `entity_dependencies`), the cycle that
//! `find_cycles` reports, and `field_order` with its optional edges are not modelled.
//!
//! Scheduling note: production `plan.rs::topological_sort` maintains a FIFO `VecDeque`
//! populated in rank-sorted ready batches, whereas `kahn_toposort` below selects the
//! minimum-rank zero-in-degree vertex directly. Both are valid Kahn's algorithm
//! schedules and satisfy every proven theorem below (termination, permutation soundness,
//! topological dependency ordering, and constructive cycle existence).
//!
//! Proven properties:
//! 1. **Termination**: `kahn_toposort` always terminates in at most `n` outer iterations.
//! 2. **Permutation soundness**: on `Ok(order)`, `order` is a bijection on `0..n`
//!    (length `n`, every element `< n`, pairwise distinct, every `0 <= v < n` present).
//! 3. **Dependency ordering soundness**: on `Ok(order)`, for every dependency edge
//!    `u -> v` (`u` depends on `v`, `u != v`), `pos(order, v) < pos(order, u)` so
//!    dependencies are always generated strictly before their dependents.
//! 4. **Cycle-witness soundness**: on `Err(remaining)`, the remaining vertex set is
//!    non-empty and every remaining vertex depends on at least one remaining vertex,
//!    which constructs an explicit directed cycle (`lemma_closed_nonempty_has_cycle`).

use vstd::prelude::*;

verus! {

/// Well-formed `n x n` adjacency matrix.
pub open spec fn is_valid_graph(n: nat, adj: Seq<Seq<bool>>) -> bool {
    adj.len() == n && forall|u: int| 0 <= u < n ==> (#[trigger] adj[u]).len() == n
}

/// Entity `u` depends on entity `v` (self-references ignored, matching `plan.rs`).
pub open spec fn has_dep(adj: Seq<Seq<bool>>, u: int, v: int) -> bool {
    0 <= u < adj.len() && 0 <= v < adj[u].len() && u != v && adj[u][v]
}

/// Number of active (`remaining[v] == true`) dependencies of `u` among `0..k`.
pub open spec fn in_deg_prefix(
    adj: Seq<Seq<bool>>,
    remaining: Seq<bool>,
    u: int,
    k: nat,
) -> nat
    decreases k,
{
    if k == 0 {
        0
    } else {
        let prev = in_deg_prefix(adj, remaining, u, (k - 1) as nat);
        let v = (k - 1) as int;
        if remaining[v] && has_dep(adj, u, v) {
            prev + 1
        } else {
            prev
        }
    }
}

/// Count of `true` entries in `remaining[0..k]`.
pub open spec fn count_true_prefix(remaining: Seq<bool>, k: nat) -> nat
    decreases k,
{
    if k == 0 {
        0
    } else {
        let prev = count_true_prefix(remaining, (k - 1) as nat);
        if remaining[(k - 1) as int] {
            prev + 1
        } else {
            prev
        }
    }
}

/// All elements of `s` are strictly less than `n` and pairwise distinct.
pub open spec fn distinct_in_range(s: Seq<usize>, n: nat) -> bool {
    (forall|i: int| 0 <= i < s.len() ==> (#[trigger] s[i]) < n)
    && (forall|i: int, j: int|
        0 <= i < s.len() && 0 <= j < s.len() && i != j ==> s[i] != s[j])
}

/// Membership predicate with a clean trigger for surjectivity quantifiers.
pub open spec fn order_contains(order: Seq<usize>, x: int) -> bool {
    exists|i: int| 0 <= i < order.len() && order[i] == x
}

/// `order` is a permutation of `0..n`.
pub open spec fn is_permutation_of_range(order: Seq<usize>, n: nat) -> bool {
    order.len() == n
    && distinct_in_range(order, n)
    && forall|x: int| 0 <= x < n ==> #[trigger] order_contains(order, x)
}

/// Position of `x` in `order` (first index where `order[i] == x`, or `order.len()` if absent).
pub open spec fn pos_of_from(order: Seq<usize>, x: usize, start: nat) -> nat
    decreases order.len() - start,
{
    if start >= order.len() {
        order.len()
    } else if order[start as int] == x {
        start
    } else {
        pos_of_from(order, x, start + 1)
    }
}

pub open spec fn pos_of(order: Seq<usize>, x: usize) -> nat {
    pos_of_from(order, x, 0)
}

/// View helper converting `Vec<Vec<bool>>` into `Seq<Seq<bool>>`.
pub open spec fn adj_view(adj: &Vec<Vec<bool>>) -> Seq<Seq<bool>> {
    Seq::new(adj@.len(), |i: int| adj@[i]@)
}

proof fn lemma_pos_of_from_eq(order: Seq<usize>, idx: int, start: nat)
    requires
        0 <= start <= idx < order.len(),
        forall|i: int, j: int|
            0 <= i < order.len() && 0 <= j < order.len() && i != j ==> order[i] != order[j],
    ensures
        pos_of_from(order, order[idx], start) == idx,
    decreases idx - start,
{
    if start < idx {
        assert(order[start as int] != order[idx]);
        lemma_pos_of_from_eq(order, idx, start + 1);
    }
}

pub proof fn lemma_pos_of_index(order: Seq<usize>, idx: int)
    requires
        0 <= idx < order.len(),
        forall|i: int, j: int|
            0 <= i < order.len() && 0 <= j < order.len() && i != j ==> order[i] != order[j],
    ensures
        pos_of(order, order[idx]) == idx,
{
    lemma_pos_of_from_eq(order, idx, 0);
}

proof fn lemma_in_deg_prefix_bounded(
    adj: Seq<Seq<bool>>,
    remaining: Seq<bool>,
    u: int,
    k: nat,
)
    requires
        k <= remaining.len(),
    ensures
        in_deg_prefix(adj, remaining, u, k) <= k,
    decreases k,
{
    if k > 0 {
        lemma_in_deg_prefix_bounded(adj, remaining, u, (k - 1) as nat);
    }
}

proof fn lemma_in_deg_zero_iff_no_dep(
    adj: Seq<Seq<bool>>,
    remaining: Seq<bool>,
    u: int,
    k: nat,
)
    requires
        k <= remaining.len(),
    ensures
        (in_deg_prefix(adj, remaining, u, k) == 0)
            <==> (forall|v: int| 0 <= v < k ==> !(remaining[v] && has_dep(adj, u, v))),
    decreases k,
{
    if k > 0 {
        lemma_in_deg_zero_iff_no_dep(adj, remaining, u, (k - 1) as nat);
    }
}

proof fn lemma_in_deg_pos_implies_exists_dep(
    adj: Seq<Seq<bool>>,
    remaining: Seq<bool>,
    u: int,
    k: nat,
)
    requires
        k <= remaining.len(),
        in_deg_prefix(adj, remaining, u, k) > 0,
    ensures
        exists|v: int| 0 <= v < k && remaining[v] && has_dep(adj, u, v),
    decreases k,
{
    let v = (k - 1) as int;
    if remaining[v] && has_dep(adj, u, v) {
        assert(0 <= v < k && remaining[v] && has_dep(adj, u, v));
    } else {
        lemma_in_deg_pos_implies_exists_dep(adj, remaining, u, (k - 1) as nat);
    }
}

proof fn lemma_in_deg_clear_vertex(
    adj: Seq<Seq<bool>>,
    rem_old: Seq<bool>,
    rem_new: Seq<bool>,
    u: int,
    target: int,
    k: nat,
)
    requires
        rem_old.len() == rem_new.len(),
        0 <= target < rem_old.len(),
        rem_old[target] == true,
        rem_new == rem_old.update(target, false),
        k <= rem_old.len(),
    ensures
        if target < k && has_dep(adj, u, target) {
            in_deg_prefix(adj, rem_old, u, k) == in_deg_prefix(adj, rem_new, u, k) + 1
        } else {
            in_deg_prefix(adj, rem_old, u, k) == in_deg_prefix(adj, rem_new, u, k)
        },
    decreases k,
{
    if k > 0 {
        lemma_in_deg_clear_vertex(adj, rem_old, rem_new, u, target, (k - 1) as nat);
    }
}

proof fn lemma_count_true_all_true(remaining: Seq<bool>, k: nat)
    requires
        k <= remaining.len(),
        forall|i: int| 0 <= i < k ==> remaining[i],
    ensures
        count_true_prefix(remaining, k) == k,
    decreases k,
{
    if k > 0 {
        lemma_count_true_all_true(remaining, (k - 1) as nat);
    }
}

proof fn lemma_count_true_clear(
    rem_old: Seq<bool>,
    rem_new: Seq<bool>,
    target: int,
    k: nat,
)
    requires
        rem_old.len() == rem_new.len(),
        0 <= target < rem_old.len(),
        rem_old[target] == true,
        rem_new == rem_old.update(target, false),
        k <= rem_old.len(),
    ensures
        if target < k {
            count_true_prefix(rem_old, k) == count_true_prefix(rem_new, k) + 1
        } else {
            count_true_prefix(rem_old, k) == count_true_prefix(rem_new, k)
        },
    decreases k,
{
    if k > 0 {
        lemma_count_true_clear(rem_old, rem_new, target, (k - 1) as nat);
    }
}

proof fn lemma_count_true_zero_iff(remaining: Seq<bool>, k: nat)
    requires
        k <= remaining.len(),
    ensures
        (count_true_prefix(remaining, k) == 0) <==> (forall|i: int| 0 <= i < k ==> !remaining[i]),
    decreases k,
{
    if k > 0 {
        lemma_count_true_zero_iff(remaining, (k - 1) as nat);
    }
}

proof fn lemma_count_true_pos_implies_exists(remaining: Seq<bool>, k: nat)
    requires
        k <= remaining.len(),
        count_true_prefix(remaining, k) > 0,
    ensures
        exists|i: int| 0 <= i < k && remaining[i],
    decreases k,
{
    let idx = (k - 1) as int;
    if remaining[idx] {
        assert(0 <= idx < k && remaining[idx]);
    } else {
        lemma_count_true_pos_implies_exists(remaining, (k - 1) as nat);
    }
}

/// Verified Kahn's topological sort with deterministic document-order tie breaking.
///
/// - Returns `Ok(order)` where `order` is a permutation of `0..n` and every
///   dependency `v` of `u` appears strictly before `u`: `pos_of(order@, v) < pos_of(order@, u)`.
/// - Returns `Err(remaining)` where `remaining` is a non-empty subset of `0..n`
///   closed under outgoing dependencies (guaranteeing a directed cycle exists).
pub fn kahn_toposort(n: usize, adj: &Vec<Vec<bool>>) -> (res: Result<Vec<usize>, Vec<bool>>)
    requires
        is_valid_graph(n as nat, adj_view(adj)),
    ensures
        match res {
            Ok(order) => {
                is_permutation_of_range(order@, n as nat)
                && (forall|u: usize, v: usize|
                    u < n && v < n && has_dep(adj_view(adj), u as int, v as int)
                        ==> pos_of(order@, v) < pos_of(order@, u))
            },
            Err(remaining) => {
                remaining@.len() == n
                && (exists|u: int| 0 <= u < n && remaining@[u])
                && (forall|u: int| 0 <= u < n && remaining@[u] ==>
                    exists|v: int| 0 <= v < n && remaining@[v] && has_dep(adj_view(adj), u, v))
            },
        },
{
    let ghost g = adj_view(adj);

    let mut remaining: Vec<bool> = Vec::new();
    let mut i: usize = 0;
    while i < n
        invariant
            0 <= i <= n,
            remaining@.len() == i,
            forall|k: int| 0 <= k < i ==> remaining@[k],
        decreases n - i,
    {
        remaining.push(true);
        i = i + 1;
    }

    proof {
        lemma_count_true_all_true(remaining@, n as nat);
    }

    let mut in_deg: Vec<usize> = Vec::new();
    let mut u: usize = 0;
    while u < n
        invariant
            0 <= u <= n,
            is_valid_graph(n as nat, g),
            g == adj_view(adj),
            remaining@.len() == n,
            forall|k: int| 0 <= k < n ==> remaining@[k],
            in_deg@.len() == u,
            forall|w: int| 0 <= w < u ==> in_deg@[w] == in_deg_prefix(g, remaining@, w, n as nat),
        decreases n - u,
    {
        let mut deg: usize = 0;
        let mut v: usize = 0;
        while v < n
            invariant
                0 <= v <= n,
                0 <= u < n,
                is_valid_graph(n as nat, g),
                g == adj_view(adj),
                remaining@.len() == n,
                forall|k: int| 0 <= k < n ==> remaining@[k],
                deg == in_deg_prefix(g, remaining@, u as int, v as nat),
            decreases n - v,
        {
            proof {
                lemma_in_deg_prefix_bounded(g, remaining@, u as int, v as nat);
            }
            if v != u && adj[u][v] {
                deg = deg + 1;
            }
            v = v + 1;
        }
        in_deg.push(deg);
        u = u + 1;
    }

    let mut order: Vec<usize> = Vec::new();

    loop
        invariant
            is_valid_graph(n as nat, g),
            g == adj_view(adj),
            remaining@.len() == n,
            in_deg@.len() == n,
            order@.len() + count_true_prefix(remaining@, n as nat) == n,
            distinct_in_range(order@, n as nat),
            // Exact correspondence between `order` and `!remaining`:
            forall|k: int| 0 <= k < order@.len() ==> !remaining@[order@[k] as int],
            forall|x: int| 0 <= x < n && !remaining@[x] ==> #[trigger] order_contains(order@, x),
            // `in_deg` tracks remaining dependencies for every remaining vertex:
            forall|w: int| 0 <= w < n && remaining@[w] ==>
                in_deg@[w] == in_deg_prefix(g, remaining@, w, n as nat),
            // Topological ordering invariant:
            // 1. No already-emitted vertex depends on any later-emitted vertex.
            forall|a: int, b: int| 0 <= a < b < order@.len() ==>
                !has_dep(g, order@[a] as int, order@[b] as int),
            // 2. No already-emitted vertex depends on any still-remaining vertex.
            forall|a: int, w: int| 0 <= a < order@.len() && 0 <= w < n && remaining@[w] ==>
                !has_dep(g, order@[a] as int, w),
        decreases count_true_prefix(remaining@, n as nat),
    {
        // Deterministic scan: smallest index `v` with `remaining[v] && in_deg[v] == 0`.
        let mut found: Option<usize> = None;
        let mut scan: usize = 0;
        while scan < n
            invariant
                0 <= scan <= n,
                remaining@.len() == n,
                in_deg@.len() == n,
                match found {
                    Some(v) => v < n && remaining@[v as int] && in_deg@[v as int] == 0,
                    None => forall|k: int| 0 <= k < scan ==> !(remaining@[k] && in_deg@[k] == 0),
                },
            decreases n - scan,
        {
            if found.is_none() && remaining[scan] && in_deg[scan] == 0 {
                found = Some(scan);
            }
            scan = scan + 1;
        }

        match found {
            Some(chosen) => {
                let ghost rem_old = remaining@;
                proof {
                    lemma_in_deg_zero_iff_no_dep(g, rem_old, chosen as int, n as nat);
                    // Therefore `chosen` has no dependency in `rem_old`.
                }
                remaining.set(chosen, false);
                let ghost rem_new = remaining@;
                proof {
                    lemma_count_true_clear(rem_old, rem_new, chosen as int, n as nat);
                }

                // Update `in_deg` for all remaining vertices that depended on `chosen`.
                let mut w: usize = 0;
                while w < n
                    invariant
                        0 <= w <= n,
                        is_valid_graph(n as nat, g),
                        g == adj_view(adj),
                        rem_old.len() == n,
                        rem_new.len() == n,
                        remaining@ == rem_new,
                        chosen < n,
                        rem_old[chosen as int],
                        rem_new == rem_old.update(chosen as int, false),
                        in_deg@.len() == n,
                        forall|z: int| 0 <= z < w && rem_new[z] ==>
                            in_deg@[z] == in_deg_prefix(g, rem_new, z, n as nat),
                        forall|z: int| w <= z < n && rem_new[z] ==>
                            in_deg@[z] == in_deg_prefix(g, rem_old, z, n as nat),
                    decreases n - w,
                {
                    if remaining[w] {
                        proof {
                            lemma_in_deg_clear_vertex(g, rem_old, rem_new, w as int, chosen as int, n as nat);
                        }
                        if w != chosen && adj[w][chosen] {
                            let cur = in_deg[w];
                            in_deg.set(w, cur - 1);
                        }
                    }
                    w = w + 1;
                }

                // Push `chosen` onto `order`.
                let ghost prev_order = order@;
                assert(forall|k: int| 0 <= k < order@.len() ==> order@[k] != chosen);
                order.push(chosen);
                proof {
                    assert forall|x: int| 0 <= x < n && !remaining@[x] implies
                        #[trigger] order_contains(order@, x)
                    by {
                        if x == chosen as int {
                            let last = (order@.len() - 1) as int;
                            assert(order@[last] == chosen);
                        } else {
                            assert(!rem_old[x]);
                            assert(order_contains(prev_order, x));
                            let k = choose|k: int| 0 <= k < prev_order.len() && prev_order[k] == x;
                            assert(order@[k] == x);
                        }
                    };
                }
            },
            None => {
                if order.len() == n {
                    proof {
                        lemma_count_true_zero_iff(remaining@, n as nat);
                        assert forall|x: int| 0 <= x < n implies #[trigger] order_contains(order@, x) by {
                            assert(!remaining@[x]);
                        };
                        assert(is_permutation_of_range(order@, n as nat));
                        assert forall|u: usize, v: usize|
                            u < n && v < n && has_dep(g, u as int, v as int)
                            implies pos_of(order@, v) < pos_of(order@, u)
                        by {
                            assert(order_contains(order@, u as int));
                            assert(order_contains(order@, v as int));
                            let iu = choose|k: int| 0 <= k < order@.len() && order@[k] == u;
                            let iv = choose|k: int| 0 <= k < order@.len() && order@[k] == v;
                            lemma_pos_of_index(order@, iu);
                            lemma_pos_of_index(order@, iv);
                            assert(iu != iv);
                            if iu < iv {
                                assert(!has_dep(g, order@[iu] as int, order@[iv] as int));
                            }
                        };
                    }
                    return Ok(order);
                } else {
                    proof {
                        lemma_count_true_pos_implies_exists(remaining@, n as nat);
                        assert forall|w: int| 0 <= w < n && remaining@[w] implies
                            exists|v: int| 0 <= v < n && remaining@[v] && has_dep(g, w, v)
                        by {
                            assert(in_deg@[w] != 0);
                            assert(in_deg_prefix(g, remaining@, w, n as nat) > 0);
                            lemma_in_deg_pos_implies_exists_dep(g, remaining@, w, n as nat);
                        };
                    }
                    return Err(remaining);
                }
            },
        }
    }
}

/// Helper: extend a dependency walk inside `remaining` by one step.
pub closed spec fn step_in_remaining(
    adj: Seq<Seq<bool>>,
    remaining: Seq<bool>,
    u: int,
) -> int {
    choose|v: int| 0 <= v < remaining.len() && remaining[v] && has_dep(adj, u, v)
}

/// Construct a walk of length `len + 1` starting at `start` inside `remaining`.
pub closed spec fn build_walk(
    adj: Seq<Seq<bool>>,
    remaining: Seq<bool>,
    start: int,
    len: nat,
) -> Seq<int>
    decreases len,
{
    if len == 0 {
        seq![start]
    } else {
        let prev = build_walk(adj, remaining, start, (len - 1) as nat);
        let last = prev[prev.len() - 1];
        prev.push(step_in_remaining(adj, remaining, last))
    }
}

proof fn lemma_build_walk_props(
    adj: Seq<Seq<bool>>,
    remaining: Seq<bool>,
    start: int,
    len: nat,
)
    requires
        0 <= start < remaining.len(),
        remaining[start],
        forall|u: int| 0 <= u < remaining.len() && remaining[u] ==>
            exists|v: int| 0 <= v < remaining.len() && remaining[v] && has_dep(adj, u, v),
    ensures
        build_walk(adj, remaining, start, len).len() == len + 1,
        forall|i: int| 0 <= i <= len ==>
            0 <= (#[trigger] build_walk(adj, remaining, start, len)[i]) < remaining.len()
            && remaining[build_walk(adj, remaining, start, len)[i]],
        forall|i: int| 0 <= i < len ==>
            has_dep(
                adj,
                #[trigger] build_walk(adj, remaining, start, len)[i],
                build_walk(adj, remaining, start, len)[i + 1],
            ),
    decreases len,
{
    if len > 0 {
        lemma_build_walk_props(adj, remaining, start, (len - 1) as nat);
        let prev = build_walk(adj, remaining, start, (len - 1) as nat);
        let last = prev[prev.len() - 1];
        assert(0 <= last < remaining.len() && remaining[last]);
        let next = step_in_remaining(adj, remaining, last);
        assert(0 <= next < remaining.len() && remaining[next] && has_dep(adj, last, next));
    }
}

/// Pigeonhole principle on sequences into `0..n`: a sequence of length `> n`
/// with all elements in `0..n` must contain a repeated element.
pub proof fn lemma_pigeonhole_seq(s: Seq<int>, n: nat)
    requires
        s.len() > n,
        forall|i: int| 0 <= i < s.len() ==> 0 <= (#[trigger] s[i]) < n,
    ensures
        exists|i: int, j: int| 0 <= i < j < s.len() && s[i] == s[j],
    decreases n,
{
    if n == 0 {
        assert(0 <= s[0] && s[0] < n as int);
    } else {
        // Check whether `n - 1` appears at least twice, once, or zero times.
        let top = (n - 1) as int;
        if exists|i: int, j: int| 0 <= i < j < s.len() && s[i] == top && s[j] == top {
            let (i, j) = choose|i: int, j: int| 0 <= i < j < s.len() && s[i] == top && s[j] == top;
            assert(0 <= i < j < s.len() && s[i] == s[j]);
        } else if exists|k: int| 0 <= k < s.len() && s[k] == top {
            let k = choose|k: int| 0 <= k < s.len() && s[k] == top;
            // Remove index `k`: remaining elements are all in `0..(n - 1)` and length is `s.len() - 1 > n - 1`.
            let s2 = s.subrange(0, k) + s.subrange(k + 1, s.len() as int);
            assert(s2.len() == s.len() - 1);
            assert forall|m: int| 0 <= m < s2.len() implies 0 <= (#[trigger] s2[m]) < (n - 1) by {
                let orig = if m < k { m } else { m + 1 };
                assert(s2[m] == s[orig]);
                if s[orig] == top {
                    if orig < k {
                        assert(0 <= orig < k < s.len() && s[orig] == top && s[k] == top);
                    } else {
                        assert(0 <= k < orig < s.len() && s[k] == top && s[orig] == top);
                    }
                }
            };
            lemma_pigeonhole_seq(s2, (n - 1) as nat);
            let (a, b) = choose|a: int, b: int| 0 <= a < b < s2.len() && s2[a] == s2[b];
            let oa = if a < k { a } else { a + 1 };
            let ob = if b < k { b } else { b + 1 };
            assert(0 <= oa < ob < s.len() && s[oa] == s[ob]);
        } else {
            // `top` does not appear at all; all elements are in `0..(n - 1)`.
            assert forall|m: int| 0 <= m < s.len() implies 0 <= (#[trigger] s[m]) < (n - 1) by {
                assert(s[m] != top);
            };
            lemma_pigeonhole_seq(s, (n - 1) as nat);
        }
    }
}

/// Extract a directed cycle from any walk of length `n + 1` inside `0..n` whose
/// consecutive vertices are connected by `has_dep`.
proof fn lemma_extract_cycle_from_walk(
    n: nat,
    adj: Seq<Seq<bool>>,
    walk: Seq<int>,
) -> (cycle: Seq<int>)
    requires
        walk.len() == n + 1,
        forall|i: int| 0 <= i < walk.len() ==> 0 <= (#[trigger] walk[i]) < n,
        forall|i: int| 0 <= i < walk.len() - 1 ==>
            has_dep(adj, #[trigger] walk[i], walk[i + 1]),
    ensures
        cycle.len() >= 2,
        cycle[0] == cycle[cycle.len() - 1],
        forall|k: int| 0 <= k < cycle.len() - 1 ==>
            has_dep(adj, #[trigger] cycle[k], cycle[k + 1]),
{
    lemma_pigeonhole_seq(walk, n);
    let (i, j) = choose|i: int, j: int| 0 <= i < j < walk.len() && walk[i] == walk[j];
    let cycle = walk.subrange(i, j + 1);
    assert(cycle.len() == j - i + 1);
    assert(cycle[0] == walk[i]);
    assert(cycle[cycle.len() - 1] == walk[j]);
    assert forall|k: int| 0 <= k < cycle.len() - 1 implies has_dep(adj, #[trigger] cycle[k], cycle[k + 1]) by {
        assert(cycle[k] == walk[i + k]);
        assert(cycle[k + 1] == walk[i + k + 1]);
    };
    cycle
}

/// Constructive cycle existence theorem: whenever `kahn_toposort` returns `Err(remaining)`,
/// there exists an explicit directed cycle `cycle` (`cycle.len() >= 2`, `cycle[0] == cycle.last()`,
/// and every consecutive pair is a dependency edge in `adj`).
pub proof fn lemma_closed_nonempty_has_cycle(
    n: nat,
    adj: Seq<Seq<bool>>,
    remaining: Seq<bool>,
) -> (cycle: Seq<int>)
    requires
        is_valid_graph(n, adj),
        remaining.len() == n,
        exists|u: int| 0 <= u < n && remaining[u],
        forall|u: int| 0 <= u < n && remaining[u] ==>
            exists|v: int| 0 <= v < n && remaining[v] && has_dep(adj, u, v),
    ensures
        cycle.len() >= 2,
        cycle[0] == cycle[cycle.len() - 1],
        forall|k: int| 0 <= k < cycle.len() - 1 ==>
            has_dep(adj, #[trigger] cycle[k], cycle[k + 1]),
{
    let start = choose|u: int| 0 <= u < n && remaining[u];
    let walk = build_walk(adj, remaining, start, n);
    lemma_build_walk_props(adj, remaining, start, n);
    lemma_extract_cycle_from_walk(n, adj, walk)
}

} // verus!
