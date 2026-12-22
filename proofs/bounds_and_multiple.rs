//! Formal verification of numeric range clamping and signed Euclidean multiple snapping.
//!
//! Models `crates/datjit-generator/src/decorator_apply.rs` (`apply_bounds`, `ceil_multiple`,
//! `floor_multiple`, `snap_to_multiple`), which bounds drawn values and, through
//! `passes/bounds.rs`, the values of finished rows.
//!
//! Proven properties:
//! 1. **Range clamping soundness**: `clamp_range(x, lo, hi, lo_excl, hi_excl)`
//!    satisfies inclusive/exclusive lower and upper bounds, preserves in-range values,
//!    and is idempotent (`clamp_range(clamp_range(x)) == clamp_range(x)`).
//! 2. **Signed Euclidean ceiling/floor multiples**: `ceil_multiple` and `floor_multiple`
//!    work across ALL signed `i128` (negative, zero, positive), returning the tightest
//!    multiple `>= x` (resp. `<= x`).
//! 3. **Joint range + multiple soundness**: `snap_to_multiple` returns a value `r` with
//!    BOTH `r % step == 0` AND `lo <= r <= hi` whenever any multiple of `step` exists in
//!    `[lo, hi]`, and `None` exactly when there is none (the generator then reports an
//!    error). A multiple that is already in range is returned unchanged.

use vstd::arithmetic::div_mod::{
    lemma_fundamental_div_mod, lemma_fundamental_div_mod_converse, lemma_mod_multiples_vanish,
};
use vstd::prelude::*;

verus! {

/// Effective inclusive lower bound for `(lo, lo_excl)`.
pub open spec fn eff_lo_spec(lo: int, lo_excl: bool) -> int {
    if lo_excl { lo + 1 } else { lo }
}

/// Effective inclusive upper bound for `(hi, hi_excl)`.
pub open spec fn eff_hi_spec(hi: int, hi_excl: bool) -> int {
    if hi_excl { hi - 1 } else { hi }
}

/// Pure mathematical specification of `clamp_range`.
pub open spec fn clamp_range_spec(
    x: int,
    lo: int,
    hi: int,
    lo_excl: bool,
    hi_excl: bool,
) -> int {
    let elo = eff_lo_spec(lo, lo_excl);
    let ehi = eff_hi_spec(hi, hi_excl);
    if x < elo {
        elo
    } else if x > ehi {
        ehi
    } else {
        x
    }
}

/// Clamp `x` into `[lo, hi]` with optional strict exclusivity on either bound.
pub fn clamp_range(
    x: i64,
    lo: i64,
    hi: i64,
    lo_excl: bool,
    hi_excl: bool,
) -> (r: i64)
    requires
        (!lo_excl || lo < i64::MAX),
        (!hi_excl || hi > i64::MIN),
        eff_lo_spec(lo as int, lo_excl) <= eff_hi_spec(hi as int, hi_excl),
    ensures
        r as int == clamp_range_spec(x as int, lo as int, hi as int, lo_excl, hi_excl),
        lo_excl ==> r > lo,
        !lo_excl ==> r >= lo,
        hi_excl ==> r < hi,
        !hi_excl ==> r <= hi,
        (eff_lo_spec(lo as int, lo_excl) <= x as int <= eff_hi_spec(hi as int, hi_excl)) ==> r == x,
{
    let elo = if lo_excl { lo + 1 } else { lo };
    let ehi = if hi_excl { hi - 1 } else { hi };
    if x < elo {
        elo
    } else if x > ehi {
        ehi
    } else {
        x
    }
}

/// Idempotence theorem: applying `clamp_range` twice is identical to applying it once.
pub proof fn lemma_clamp_range_idempotent(
    x: int,
    lo: int,
    hi: int,
    lo_excl: bool,
    hi_excl: bool,
)
    requires
        eff_lo_spec(lo, lo_excl) <= eff_hi_spec(hi, hi_excl),
    ensures
        clamp_range_spec(
            clamp_range_spec(x, lo, hi, lo_excl, hi_excl),
            lo,
            hi,
            lo_excl,
            hi_excl,
        ) == clamp_range_spec(x, lo, hi, lo_excl, hi_excl),
{
}

/// Mathematical divisibility predicate (`step > 0`).
pub open spec fn is_multiple_of(v: int, step: int) -> bool {
    step > 0 && v % step == 0
}

/// Pure mathematical Euclidean ceiling multiple of `step > 0` at or above `x`.
pub open spec fn ceil_multiple_spec(x: int, step: int) -> int {
    let rem = x % step;
    if rem == 0 {
        x
    } else {
        x + (step - rem)
    }
}

/// Pure mathematical Euclidean floor multiple of `step > 0` at or below `x`.
pub open spec fn floor_multiple_spec(x: int, step: int) -> int {
    x - (x % step)
}

/// Helper: any two multiples of `step > 0` that differ by less than `step` are equal,
/// and if `a < b` are both multiples of `step` then `b >= a + step`.
proof fn lemma_multiples_gap(a: int, b: int, step: int)
    requires
        step > 0,
        a % step == 0,
        b % step == 0,
        a < b,
    ensures
        b >= a + step,
{
    lemma_fundamental_div_mod(a, step);
    lemma_fundamental_div_mod(b, step);
    let qa = a / step;
    let qb = b / step;
    assert(a == step * qa);
    assert(b == step * qb);
    assert(qa < qb) by (nonlinear_arith)
        requires step > 0, a == step * qa, b == step * qb, a < b;
    assert(qb >= qa + 1);
    assert(b >= a + step) by (nonlinear_arith)
        requires step > 0, a == step * qa, b == step * qb, qb >= qa + 1;
}

proof fn lemma_ceil_multiple_props(x: int, step: int)
    requires
        step > 0,
    ensures
        x <= ceil_multiple_spec(x, step) < x + step,
        ceil_multiple_spec(x, step) % step == 0,
        forall|m: int| m >= x && is_multiple_of(m, step) ==> ceil_multiple_spec(x, step) <= m,
{
    lemma_fundamental_div_mod(x, step);
    let q = x / step;
    let rem = x % step;
    let c = ceil_multiple_spec(x, step);
    if rem == 0 {
        assert(c == x);
        assert(c % step == 0);
    } else {
        assert(0 < rem < step);
        assert(c == x + (step - rem));
        assert(c == (q + 1) * step + 0) by (nonlinear_arith)
            requires x == step * q + rem, c == x + (step - rem);
        lemma_fundamental_div_mod_converse(c, step, q + 1, 0);
        assert(c % step == 0);
    }
    assert forall|m: int| m >= x && is_multiple_of(m, step) implies c <= m by {
        if m < c {
            lemma_multiples_gap(m, c, step);
            // `c >= m + step >= x + step`, contradicting `c < x + step`.
            assert(false);
        }
    };
}

proof fn lemma_floor_multiple_props(x: int, step: int)
    requires
        step > 0,
    ensures
        x - step < floor_multiple_spec(x, step) <= x,
        floor_multiple_spec(x, step) % step == 0,
        forall|m: int| m <= x && is_multiple_of(m, step) ==> m <= floor_multiple_spec(x, step),
{
    lemma_fundamental_div_mod(x, step);
    let q = x / step;
    let rem = x % step;
    let f = floor_multiple_spec(x, step);
    assert(0 <= rem < step);
    assert(f == q * step + 0) by (nonlinear_arith)
        requires x == step * q + rem, f == x - rem;
    lemma_fundamental_div_mod_converse(f, step, q, 0);
    assert(f % step == 0);
    assert forall|m: int| m <= x && is_multiple_of(m, step) implies m <= f by {
        if f < m {
            lemma_multiples_gap(f, m, step);
            // `m >= f + step > x`, contradicting `m <= x`.
            assert(false);
        }
    };
}

/// Euclidean remainder in `0..step` for ANY signed `i128` (including `i128::MIN` and all
/// negative values), using only non-negative machine division so there is zero ambiguity
/// or overflow.
pub fn rem_euclid_i128(x: i128, step: i128) -> (rem: i128)
    requires
        step > 0,
    ensures
        0 <= rem < step,
        rem as int == (x as int) % (step as int),
{
    if x >= 0 {
        let r_u = (x as u128) % (step as u128);
        let res = r_u as i128;
        proof {
            assert(r_u as int == (x as int) % (step as int));
            assert(0 <= r_u && r_u < step as u128);
        }
        res
    } else {
        // Since `x < 0` and `0 < step <= i128::MAX`, `x + step` never overflows and is `> i128::MIN`.
        let shifted = x + step;
        if shifted >= 0 {
            // `0 <= shifted < step`, and `x == (-1) * step + shifted`.
            proof {
                assert(0 <= shifted as int && (shifted as int) < (step as int));
                assert((x as int) == (-1) * (step as int) + (shifted as int));
                lemma_fundamental_div_mod_converse(x as int, step as int, -1, shifted as int);
                assert(shifted as int == (x as int) % (step as int));
            }
            shifted
        } else {
            // `shifted < 0` and `shifted >= i128::MIN + 1`, so `-shifted > 0` fits in `i128`.
            let pos = -shifted;
            let r_u = (pos as u128) % (step as u128);
            let r = r_u as i128;
            let ghost q_pos = (pos as int) / (step as int);
            proof {
                lemma_fundamental_div_mod(pos as int, step as int);
                assert(r as int == (pos as int) % (step as int));
                assert(0 <= r as int && (r as int) < (step as int));
                if r == 0 {
                    assert((x as int) == (-q_pos - 1) * (step as int) + 0) by (nonlinear_arith)
                        requires
                            (pos as int) == (step as int) * q_pos + 0,
                            (x as int) == -(pos as int) - (step as int);
                    lemma_fundamental_div_mod_converse(x as int, step as int, -q_pos - 1, 0);
                    assert(0 == (x as int) % (step as int));
                } else {
                    assert((x as int) == (-q_pos - 2) * (step as int) + ((step as int) - (r as int)))
                        by (nonlinear_arith)
                        requires
                            (pos as int) == (step as int) * q_pos + (r as int),
                            (x as int) == -(pos as int) - (step as int);
                    lemma_fundamental_div_mod_converse(
                        x as int,
                        step as int,
                        -q_pos - 2,
                        (step as int) - (r as int),
                    );
                    assert((step - r) as int == (x as int) % (step as int));
                }
            }
            if r == 0 {
                0
            } else {
                step - r
            }
        }
    }
}

/// Smallest multiple of `step` that is `>= x` across ALL signed `i128`.
pub fn ceil_multiple(x: i128, step: i128) -> (r: i128)
    requires
        step > 0,
        (x as int) + (step as int) - 1 <= i128::MAX as int,
    ensures
        r as int == ceil_multiple_spec(x as int, step as int),
        r >= x,
        (r as int) < (x as int) + (step as int),
        is_multiple_of(r as int, step as int),
        forall|m: int| m >= x as int && is_multiple_of(m, step as int) ==> r as int <= m,
{
    let rem = rem_euclid_i128(x, step);
    proof {
        lemma_ceil_multiple_props(x as int, step as int);
    }
    if rem == 0 {
        x
    } else {
        x + (step - rem)
    }
}

/// Largest multiple of `step` that is `<= x` across ALL signed `i128`.
pub fn floor_multiple(x: i128, step: i128) -> (r: i128)
    requires
        step > 0,
        (x as int) - (step as int) + 1 >= i128::MIN as int,
    ensures
        r as int == floor_multiple_spec(x as int, step as int),
        r <= x,
        (r as int) > (x as int) - (step as int),
        is_multiple_of(r as int, step as int),
        forall|m: int| m <= x as int && is_multiple_of(m, step as int) ==> m <= r as int,
{
    let rem = rem_euclid_i128(x, step);
    proof {
        lemma_floor_multiple_props(x as int, step as int);
    }
    x - rem
}

/// Existence of a multiple of `step` inside `[lo, hi]` implies both
/// `lo <= ceil_multiple_spec(lo, step) <= hi` and `lo <= floor_multiple_spec(hi, step) <= hi`.
pub proof fn lemma_multiple_in_range_equiv(lo: int, hi: int, step: int)
    requires
        step > 0,
        lo <= hi,
    ensures
        (exists|m: int| lo <= m <= hi && is_multiple_of(m, step))
            ==> (lo <= ceil_multiple_spec(lo, step) <= hi
                 && lo <= floor_multiple_spec(hi, step) <= hi
                 && is_multiple_of(ceil_multiple_spec(lo, step), step)
                 && is_multiple_of(floor_multiple_spec(hi, step), step)),
{
    if exists|m: int| lo <= m <= hi && is_multiple_of(m, step) {
        let m = choose|m: int| lo <= m <= hi && is_multiple_of(m, step);
        lemma_ceil_multiple_props(lo, step);
        lemma_floor_multiple_props(hi, step);
        assert(ceil_multiple_spec(lo, step) <= m);
        assert(m <= floor_multiple_spec(hi, step));
    }
}

/// Multiple of `step` nearest to `n` (ties away from zero), moved into `[lo, hi]`.
///
/// Directly models `decorator_apply.rs::snap_to_multiple` with both bounds present, for
/// integers and for decimals scaled to integers. `None` is returned exactly when the
/// interval holds no multiple.
pub fn snap_to_multiple(n: i128, lo: i128, hi: i128, step: i128) -> (r: Option<i128>)
    requires
        step > 0,
        (lo as int) + (step as int) - 1 <= i128::MAX as int,
        (hi as int) - (step as int) + 1 >= i128::MIN as int,
        (n as int) + (step as int) <= i128::MAX as int,
        (n as int) - (step as int) + 1 >= i128::MIN as int,
    ensures
        r is None <==> !(exists|m: int|
            lo as int <= m <= hi as int && is_multiple_of(m, step as int)),
        r matches Some(v) ==> lo <= v <= hi && is_multiple_of(v as int, step as int),
        (lo <= n <= hi && is_multiple_of(n as int, step as int)) ==> r == Some(n),
{
    let first = ceil_multiple(lo, step);
    let last = floor_multiple(hi, step);
    if first > last {
        proof {
            assert forall|m: int| !(lo as int <= m <= hi as int && is_multiple_of(m, step as int)) by {
                if lo as int <= m <= hi as int && is_multiple_of(m, step as int) {
                    assert(first as int <= m);
                    assert(m <= last as int);
                }
            };
        }
        return None;
    }
    proof {
        assert(lo as int <= first as int <= hi as int && is_multiple_of(first as int, step as int));
    }
    let below = floor_multiple(n, step);
    let rem = n - below;
    let round_up = if n < 0 { rem > step - rem } else { rem >= step - rem };
    let ghost q = below as int / step as int;
    proof {
        lemma_fundamental_div_mod(below as int, step as int);
        assert(below as int + step as int == (q + 1) * step as int + 0) by (nonlinear_arith)
            requires below as int == (step as int) * q + 0;
        lemma_fundamental_div_mod_converse(below as int + step as int, step as int, q + 1, 0);
    }
    let nearest = if rem != 0 && round_up { below + step } else { below };
    let raised = if nearest < first { first } else { nearest };
    let snapped = if raised > last { last } else { raised };
    proof {
        if lo <= n && n <= hi && is_multiple_of(n as int, step as int) {
            assert(below == n);
            assert(first <= n);
            assert(n <= last);
        }
    }
    Some(snapped)
}

/// Helper lemma proving that `lemma_mod_multiples_vanish` preserves divisibility
/// across range shifts (`(x + k * step) % step == x % step`).
pub proof fn lemma_shift_preserves_mod(x: int, k: int, step: int)
    requires
        step > 0,
    ensures
        (k * step + x) % step == x % step,
{
    assert(k * step + x == step * k + x) by (nonlinear_arith);
    lemma_mod_multiples_vanish(k, x, step);
}

} // verus!
