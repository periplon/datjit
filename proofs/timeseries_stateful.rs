//! Formal verification of stateful time-series sequences (`@series`, `@walk`, `@chain`).
//!
//! Models `crates/datjit-generator/src/passes/stateful.rs`
//! (`series_column`, `walk_column`, `format_walk_value`, `chain_column`).
//!
//! Proven properties:
//! 1. **`@series` monotonicity**:
//!    - Half-open jitter `[-jitter, jitter)` (`jitter > 0`): `2 * jitter <= interval`
//!      guarantees strictly increasing timestamps (`ts(i) < ts(i + 1)`).
//!    - Closed jitter `[-jitter, jitter]` (`jitter >= 0`): `2 * jitter <= interval`
//!      guarantees non-decreasing timestamps (`ts(i) <= ts(i + 1)`), and `2 * jitter < interval`
//!      guarantees strictly increasing timestamps (`ts(i) < ts(i + 1)`).
//! 2. **`@series` zero-jitter identity**: when `jitter == 0`, `ts(i) == start + i * interval`
//!    exactly (consuming zero RNG draws).
//! 3. **`@walk` clamping & draw accounting**: whenever `min <= max`, every step output
//!    satisfies `min <= walk_step(cur, delta, Some(min), Some(max)) <= max`, and one-sided
//!    bounds are similarly preserved. Across a trajectory of length `n = deltas.len() + 1`,
//!    row `0` emits `start` unclamped with `0` draws, rows `k >= 1` are clamped to `[lo, hi]`,
//!    and total RNG draws equal exact `n - 1` (matching `stateful.rs::walk_column`).
//!    Rounding to the declared precision keeps a value within its bounds whenever some value of
//!    that precision lies between them (`round_walk_value`, over exact scaled integers).
//! 4. **`@chain` transition-table validity, exact cumulative-weight selection & fixed-draw accounting**:
//!    - Models a real transition table `transitions: Vec<Vec<(usize, u64)>>` where a state
//!      is absorbing iff `transitions[cur].is_empty()`.
//!    - Every step produces a valid state `< num_states` that either stays fixed on an
//!      absorbing state or follows a declared outgoing transition edge.
//!    - Exact cumulative-weight interval selection: when `edges.len() > 0 && draw < sum_edge_weights(edges)`,
//!      `exists k: sum(0..k) <= draw < sum(0..k+1) && next_state == edges[k].0`; when
//!      `draw >= sum_edge_weights(edges)`, `next_state == edges.last().0`.
//!    - A trajectory of length `n >= 1` consumes **exact `n - 1` RNG draws** (0 draws on row 0,
//!      exactly 1 draw on every subsequent step — even when the current state is absorbing).

use vstd::prelude::*;

verus! {

// ---------------------------------------------------------------------------
// Part 1: `@series` timestamp monotonicity and zero-jitter exactness
// ---------------------------------------------------------------------------

/// Ideal mathematical timestamp for row `i` in a `@series` sequence.
pub open spec fn series_ts(start: int, interval: int, i: int, off: int) -> int {
    start + i * interval + off
}

/// `@series` monotonicity for half-open jitter `[-jitter, jitter)` with `jitter > 0`
/// (matching `u ∈ [-1, 1)` when `cfg.jitter > Duration::zero()`):
/// `2 * jitter <= interval` guarantees strictly increasing timestamps!
pub proof fn lemma_series_monotone_half_open(
    start: int,
    interval: int,
    jitter: int,
    i: int,
    off0: int,
    off1: int,
)
    requires
        interval >= 0,
        jitter > 0,
        2 * jitter <= interval,
        -jitter <= off0 && off0 < jitter,
        -jitter <= off1 && off1 < jitter,
    ensures
        series_ts(start, interval, i, off0) <= series_ts(start, interval, i + 1, off1),
        series_ts(start, interval, i, off0) < series_ts(start, interval, i + 1, off1),
{
    assert((i + 1) * interval == i * interval + interval) by (nonlinear_arith);
}

/// `@series` monotonicity for closed jitter `[-jitter, jitter]` (`jitter >= 0`):
/// - `2 * jitter <= interval` guarantees non-decreasing timestamps (`<=`).
/// - `2 * jitter < interval` guarantees strictly increasing timestamps (`<`).
pub proof fn lemma_series_monotone_closed(
    start: int,
    interval: int,
    jitter: int,
    i: int,
    off0: int,
    off1: int,
)
    requires
        interval >= 0,
        jitter >= 0,
        2 * jitter <= interval,
        -jitter <= off0 && off0 <= jitter,
        -jitter <= off1 && off1 <= jitter,
    ensures
        series_ts(start, interval, i, off0) <= series_ts(start, interval, i + 1, off1),
        (2 * jitter < interval) ==>
            series_ts(start, interval, i, off0) < series_ts(start, interval, i + 1, off1),
{
    assert((i + 1) * interval == i * interval + interval) by (nonlinear_arith);
}

/// `@series` zero-jitter exactness: when `jitter == 0`, the timestamp is exactly
/// `start + i * interval`.
pub proof fn lemma_series_zero_jitter_exact(
    start: int,
    interval: int,
    jitter: int,
    i: int,
    off: int,
)
    requires
        jitter == 0,
        -jitter <= off && off <= jitter,
    ensures
        series_ts(start, interval, i, off) == start + i * interval,
{
}

/// Multi-step `@series` monotonicity across arbitrary indices `i < j`.
pub proof fn lemma_series_monotone_any_pair(
    start: int,
    interval: int,
    jitter: int,
    i: int,
    j: int,
    off_i: int,
    off_j: int,
)
    requires
        interval >= 0,
        jitter >= 0,
        2 * jitter <= interval,
        i < j,
        -jitter <= off_i && off_i <= jitter,
        -jitter <= off_j && off_j <= jitter,
    ensures
        series_ts(start, interval, i, off_i) <= series_ts(start, interval, j, off_j),
        (2 * jitter < interval) ==>
            series_ts(start, interval, i, off_i) < series_ts(start, interval, j, off_j),
{
    assert((j - i) * interval >= interval) by (nonlinear_arith)
        requires
            interval >= 0,
            j - i >= 1;
    assert(j * interval - i * interval == (j - i) * interval) by (nonlinear_arith);
}

/// Executable checked `@series` timestamp computation matching `apply_series`.
pub fn compute_series_ts(start: i64, interval: i64, i: i64, off: i64) -> (ts: i64)
    requires
        interval >= 0,
        i >= 0,
        i64::MIN as int <= (i as int) * (interval as int) <= i64::MAX as int,
        i64::MIN as int <= (start as int) + (i as int) * (interval as int) <= i64::MAX as int,
        i64::MIN as int <= (start as int) + (i as int) * (interval as int) + (off as int) <= i64::MAX as int,
    ensures
        ts as int == series_ts(start as int, interval as int, i as int, off as int),
{
    let step = i * interval;
    let base = start + step;
    base + off
}

// ---------------------------------------------------------------------------
// Part 2: `@walk` step clamping and trajectory range preservation
// ---------------------------------------------------------------------------

/// Executable `@walk` step with optional lower and upper clamping bounds.
///
/// Uses checked addition (modelling finite-checked arithmetic in `apply_walk`)
/// followed by `min` then `max` clamping.
pub fn walk_step(cur: i64, delta: i64, lo: Option<i64>, hi: Option<i64>) -> (next: i64)
    requires
        match (lo, hi) {
            (Some(l), Some(h)) => l <= h,
            _ => true,
        },
    ensures
        match (lo, hi) {
            (Some(l), Some(h)) => l <= next && next <= h,
            (Some(l), None) => l <= next,
            (None, Some(h)) => next <= h,
            (None, None) => true,
        },
{
    let sum: i64 = match cur.checked_add(delta) {
        Some(v) => v,
        None => cur, // Mirrors `if next.is_finite() { x = next; }` in `apply_walk`
    };
    let mut x = sum;
    if let Some(min_bound) = lo {
        if x < min_bound {
            x = min_bound;
        }
    }
    if let Some(max_bound) = hi {
        if x > max_bound {
            x = max_bound;
        }
    }
    x
}

/// Trajectory output of `walk_trajectory` tracking emitted values and total RNG draws.
pub struct WalkTrajectory {
    pub vals: Vec<i64>,
    pub total_draws: usize,
}

/// Multi-step `@walk` trajectory matching `stateful.rs::walk_column`:
/// - Row `0` emits `start` verbatim (unclamped, **0 draws**), even if `start` lies outside `[lo, hi]`.
/// - Every row `k >= 1` consumes **exact 1 draw** (`deltas[k - 1]`) and is clamped to `[lo, hi]`.
/// - Total draws equal exact `n - 1` (where `n = deltas.len() + 1`).
/// - Corollary: if `lo <= start <= hi`, every row `0 <= k < n` lies in `[lo, hi]`.
pub fn walk_trajectory(
    start: i64,
    deltas: &Vec<i64>,
    lo: i64,
    hi: i64,
) -> (out: WalkTrajectory)
    requires
        lo <= hi,
    ensures
        out.vals@.len() == deltas@.len() + 1,
        out.vals@[0] == start,
        out.total_draws == deltas@.len(),
        out.total_draws == out.vals@.len() - 1,
        forall|k: int| 1 <= k < out.vals@.len() ==> lo <= out.vals@[k] && out.vals@[k] <= hi,
        (lo <= start && start <= hi) ==>
            (forall|k: int| 0 <= k < out.vals@.len() ==> lo <= out.vals@[k] && out.vals@[k] <= hi),
{
    let mut vals: Vec<i64> = Vec::new();
    let mut cur = start;
    vals.push(cur);
    let mut total_draws: usize = 0;

    let mut i: usize = 0;
    while i < deltas.len()
        invariant
            0 <= i <= deltas@.len(),
            lo <= hi,
            vals@.len() == i + 1,
            vals@[0] == start,
            total_draws == i,
            forall|k: int| 1 <= k < vals@.len() ==> lo <= vals@[k] && vals@[k] <= hi,
        decreases deltas@.len() - i,
    {
        cur = walk_step(cur, deltas[i], Some(lo), Some(hi));
        total_draws = total_draws + 1;
        vals.push(cur);
        i = i + 1;
    }

    WalkTrajectory { vals, total_draws }
}

/// Round `x == q * unit + r` to a multiple of `unit`, inwards where the nearest multiple would
/// leave `[lo, hi]` (`stateful.rs::format_walk_value`). `up` says whether the nearest multiple
/// is the one above.
pub fn round_walk_value(q: i64, r: i64, unit: i64, up: bool, lo: i64, hi: i64) -> (res: i64)
    requires
        0 <= r < unit,
        up ==> r > 0,
        lo <= q * unit + r <= hi,
        i64::MIN <= q * unit,
        (q + 1) * unit <= i64::MAX,
    ensures
        res == q * unit || (r > 0 && res == (q + 1) * unit),
        forall|j: int| lo <= #[trigger] (j * unit) <= hi ==> lo <= res <= hi,
{
    proof {
        assert((q + 1) * unit == q * unit + unit) by (nonlinear_arith);
        assert forall|j: int| lo <= #[trigger] (j * unit) <= hi implies
            (q * unit < lo ==> (q + 1) * unit <= hi) && ((q + 1) * unit > hi ==> q * unit >= lo)
        by {
            if j <= q {
                assert(j * unit <= q * unit) by (nonlinear_arith)
                    requires j <= q, unit > 0;
            } else {
                assert((q + 1) * unit <= j * unit) by (nonlinear_arith)
                    requires q + 1 <= j, unit > 0;
            }
        };
    }
    let below = q * unit;
    if up {
        let above = below + unit;
        if above > hi { below } else { above }
    } else if below < lo {
        below + unit
    } else {
        below
    }
}

// ---------------------------------------------------------------------------
// Part 3: `@chain` Markov transition table validity & fixed-draw accounting
// ---------------------------------------------------------------------------

/// Sum of edge weights `(target, weight)` in a single state's transition row.
pub open spec fn sum_edge_weights(edges: Seq<(usize, u64)>) -> int
    decreases edges.len(),
{
    if edges.len() == 0 {
        0
    } else {
        sum_edge_weights(edges.drop_last()) + edges.last().1 as int
    }
}

proof fn lemma_sum_edge_weights_prefix_le_total(edges: Seq<(usize, u64)>, k: int)
    requires
        0 <= k <= edges.len(),
    ensures
        sum_edge_weights(edges.subrange(0, k)) <= sum_edge_weights(edges),
    decreases edges.len() - k,
{
    if k == edges.len() {
        assert(edges.subrange(0, k) =~= edges);
    } else {
        lemma_sum_edge_weights_prefix_le_total(edges.drop_last(), k);
        assert(edges.drop_last().subrange(0, k) =~= edges.subrange(0, k));
    }
}

/// View helper converting `Vec<Vec<(usize, u64)>>` into `Seq<Seq<(usize, u64)>>`.
pub open spec fn trans_view(transitions: &Vec<Vec<(usize, u64)>>) -> Seq<Seq<(usize, u64)>> {
    Seq::new(transitions@.len(), |s: int| transitions@[s]@)
}

/// Well-formed Markov transition table over `num_states = t.len() > 0`:
/// every outgoing edge `(target, weight)` targets a valid state `< t.len()` and has
/// row weight sum fitting in `u64`.
pub open spec fn valid_transition_table(t: Seq<Seq<(usize, u64)>>) -> bool {
    t.len() > 0
    && forall|s: int| 0 <= s < t.len() ==> {
        let edges = #[trigger] t[s];
        sum_edge_weights(edges) <= u64::MAX as int
        && forall|k: int| 0 <= k < edges.len() ==>
            (#[trigger] edges[k]).0 < t.len() && edges[k].1 > 0
    }
}

/// Whether `target` appears as a declared outgoing edge in `edges`.
pub open spec fn is_declared_edge(edges: Seq<(usize, u64)>, target: usize) -> bool {
    exists|k: int| 0 <= k < edges.len() && (#[trigger] edges[k]).0 == target
}

/// Whether `next` is a valid single-step transition from `cur` under `t`:
/// - if `t[cur]` is empty (absorbing state), `next == cur`;
/// - otherwise `next` is a declared outgoing edge in `t[cur]`.
pub open spec fn valid_markov_transition(
    t: Seq<Seq<(usize, u64)>>,
    cur: usize,
    next: usize,
) -> bool {
    cur < t.len()
    && next < t.len()
    && if t[cur as int].len() == 0 {
        next == cur
    } else {
        is_declared_edge(t[cur as int], next)
    }
}

/// Single Markov transition step mirroring `stateful.rs::chain_column`:
/// - If `transitions[cur_state]` is empty (absorbing), stays at `cur_state`.
/// - Otherwise scans outgoing edges accumulating `acc += edge.1`, selecting the exact
///   edge `k` whose half-open cumulative-weight interval `[sum(0..k), sum(0..k+1))`
///   contains `draw`, or falling back to `edges.last().0` when `draw >= sum_edge_weights(edges)`.
pub fn markov_step(
    cur_state: usize,
    transitions: &Vec<Vec<(usize, u64)>>,
    draw: u64,
) -> (next_state: usize)
    requires
        valid_transition_table(trans_view(transitions)),
        cur_state < transitions@.len(),
    ensures
        valid_markov_transition(trans_view(transitions), cur_state, next_state),
        ({
            let edges = trans_view(transitions)[cur_state as int];
            (edges.len() > 0 && (draw as int) < sum_edge_weights(edges)) ==>
                exists|k: int|
                    0 <= k < edges.len()
                    && sum_edge_weights(edges.subrange(0, k)) <= draw as int
                    && (draw as int) < sum_edge_weights(edges.subrange(0, k + 1))
                    && next_state == (#[trigger] edges[k]).0
        }),
        ({
            let edges = trans_view(transitions)[cur_state as int];
            (edges.len() > 0 && (draw as int) >= sum_edge_weights(edges)) ==>
                next_state == edges.last().0
        }),
{
    let ghost t = trans_view(transitions);
    let edges = &transitions[cur_state];
    let num_edges = edges.len();
    if num_edges == 0 {
        return cur_state;
    }

    let mut acc: u64 = 0;
    let next: usize = edges[num_edges - 1].0;
    let mut k: usize = 0;

    proof {
        assert(edges@[num_edges - 1].0 == next);
        assert(edges@.last().0 == next);
        assert(is_declared_edge(t[cur_state as int], next));
    }

    while k < num_edges
        invariant
            0 <= k <= num_edges,
            num_edges == edges@.len(),
            num_edges > 0,
            t == trans_view(transitions),
            edges@ == t[cur_state as int],
            valid_transition_table(t),
            cur_state < t.len(),
            acc as int == sum_edge_weights(edges@.subrange(0, k as int)),
            (draw as int) >= acc as int,
            next == edges@.last().0,
            next < t.len(),
            is_declared_edge(t[cur_state as int], next),
        decreases num_edges - k,
    {
        let (target, weight) = edges[k];
        let ghost prev_acc = acc;
        proof {
            let sub_next = edges@.subrange(0, (k + 1) as int);
            assert(sub_next.drop_last() =~= edges@.subrange(0, k as int));
            assert(sub_next.last() == edges@[k as int]);
            lemma_sum_edge_weights_prefix_le_total(edges@, (k + 1) as int);
            assert(acc as int + weight as int == sum_edge_weights(sub_next));
            assert(acc as int + weight as int <= u64::MAX as int);
        }
        acc = acc + weight;
        if draw < acc {
            proof {
                assert(edges@[k as int].0 == target);
                assert(is_declared_edge(t[cur_state as int], target));
                assert(sum_edge_weights(edges@.subrange(0, k as int)) == prev_acc as int);
                assert(sum_edge_weights(edges@.subrange(0, k as int)) <= draw as int);
                assert((draw as int) < sum_edge_weights(edges@.subrange(0, k as int + 1)));
                lemma_sum_edge_weights_prefix_le_total(edges@, (k + 1) as int);
                assert((draw as int) < sum_edge_weights(edges@));
            }
            return target;
        }
        k = k + 1;
    }

    proof {
        assert(edges@.subrange(0, num_edges as int) =~= edges@);
        assert((draw as int) >= sum_edge_weights(edges@));
    }

    next
}

/// Trajectory output of `run_markov_chain` tracking both emitted states and total RNG draws.
pub struct ChainTrajectory {
    pub states: Vec<usize>,
    pub total_draws: usize,
}

/// Execute an `n`-row `@chain` trajectory matching `stateful.rs::chain_column`:
/// - Row `0` emits `start` with **0 draws**.
/// - Every row `i >= 1` ALWAYS consumes **exact 1 draw** (even when the current state
///   is absorbing!) and transitions via `markov_step`.
///
/// Proves:
/// 1. `out.states.len() == n` and `out.states[0] == start`.
/// 2. `out.total_draws == n - 1` (fixed 1-draw-per-step accounting even on absorbing states).
/// 3. Every emitted state is `< transitions.len()`.
/// 4. Every consecutive pair `(states[k], states[k + 1])` satisfies `valid_markov_transition`.
pub fn run_markov_chain(
    start: usize,
    transitions: &Vec<Vec<(usize, u64)>>,
    draws: &Vec<u64>,
    n: usize,
) -> (out: ChainTrajectory)
    requires
        n >= 1,
        draws@.len() == n - 1,
        valid_transition_table(trans_view(transitions)),
        start < transitions@.len(),
    ensures
        out.states@.len() == n,
        out.states@[0] == start,
        out.total_draws == n - 1,
        forall|k: int| 0 <= k < n ==> out.states@[k] < transitions@.len(),
        forall|k: int| 0 <= k < n - 1 ==>
            valid_markov_transition(trans_view(transitions), #[trigger] out.states@[k], out.states@[k + 1]),
{
    let ghost t = trans_view(transitions);
    let mut states: Vec<usize> = Vec::new();
    let mut state: usize = start;
    let mut total_draws: usize = 0;

    let mut i: usize = 0;
    while i < n
        invariant
            0 <= i <= n,
            n >= 1,
            draws@.len() == n - 1,
            t == trans_view(transitions),
            valid_transition_table(t),
            state < t.len(),
            states@.len() == i,
            i == 0 ==> state == start && total_draws == 0,
            i > 0 ==> states@[0] == start && states@[i - 1] == state && total_draws == i - 1,
            forall|k: int| 0 <= k < i ==> states@[k] < t.len(),
            forall|k: int| 0 <= k < i - 1 ==>
                valid_markov_transition(t, #[trigger] states@[k], states@[k + 1]),
        decreases n - i,
    {
        if i > 0 {
            let draw = draws[i - 1];
            total_draws = total_draws + 1;
            state = markov_step(state, transitions, draw);
        }
        states.push(state);
        i = i + 1;
    }

    ChainTrajectory { states, total_draws }
}

} // verus!
