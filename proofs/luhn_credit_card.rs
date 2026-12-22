//! Formal verification of Luhn credit-card check digit generation and validation.
//!
//! Models `crates/datjit-corpus/src/registry.rs::luhn_check_digit` (production), the final
//! step of `gen_credit_card` that appends it (`luhn_append_check`), and `luhn_validate`
//! (`#[cfg(test)]` verification helper in `registry.rs`). Network prefixes and grouping are
//! covered by unit tests, not by this proof.
//!
//! Proven properties:
//! 1. **Check-digit range**: `luhn_check_digit(digits)` always returns `c < 10`.
//! 2. **Luhn validity**: for ANY decimal digit payload `d` (in particular the
//!    14-digit payload of a 15-digit amex number and the 15-digit payload of the others), `luhn_valid(d.push(luhn_check_digit(d))) == true`!
//! 3. **Uniqueness**: `luhn_check_digit(d)` is the UNIQUE digit `c ∈ 0..10` such that
//!    `luhn_valid(d.push(c)) == true`.

use vstd::prelude::*;

verus! {

/// Contribution of a single decimal digit `d < 10` under Luhn weighting:
/// doubled (with `val - 9` when `> 9`) when `double == true`, unchanged otherwise.
pub open spec fn luhn_contrib(d: int, double: bool) -> int {
    if double {
        if 2 * d > 9 { 2 * d - 9 } else { 2 * d }
    } else {
        d
    }
}

/// Every entry of `digits` is a decimal digit `0..=9`.
pub open spec fn all_decimal_digits(digits: Seq<u8>) -> bool {
    forall|i: int| 0 <= i < digits.len() ==> (#[trigger] digits[i]) < 10
}

/// Luhn weighted sum of `digits` when the rightmost digit has doubling flag `right_double`.
///
/// - When validating a complete card number (including check digit), `right_double == false`
///   (check digit is at right-index 0 -> NOT doubled; index 1 -> doubled; index 2 -> not doubled; ...).
/// - When computing the check digit for a payload (before appending the check digit),
///   `right_double == true` (the rightmost payload digit will sit at right-index 1 -> doubled!).
pub open spec fn luhn_sum(digits: Seq<u8>, right_double: bool) -> int
    decreases digits.len(),
{
    if digits.len() == 0 {
        0
    } else {
        luhn_contrib(digits.last() as int, right_double)
            + luhn_sum(digits.drop_last(), !right_double)
    }
}

/// Standard ISO/IEC 7812 Luhn validity predicate over a complete card digit sequence.
pub open spec fn luhn_valid(digits: Seq<u8>) -> bool {
    digits.len() > 0
    && all_decimal_digits(digits)
    && luhn_sum(digits, false) % 10 == 0
}

proof fn lemma_luhn_sum_bounds(digits: Seq<u8>, right_double: bool)
    requires
        all_decimal_digits(digits),
    ensures
        0 <= luhn_sum(digits, right_double) <= 9 * digits.len(),
    decreases digits.len(),
{
    if digits.len() > 0 {
        lemma_luhn_sum_bounds(digits.drop_last(), !right_double);
    }
}

/// Core algebraic bridge: appending check digit `c` to `payload` shifts every payload
/// digit's right-parity by 1, so `luhn_sum(payload.push(c), false) == c + luhn_sum(payload, true)`.
pub proof fn lemma_luhn_push_check(payload: Seq<u8>, c: u8)
    ensures
        luhn_sum(payload.push(c), false) == (c as int) + luhn_sum(payload, true),
{
    assert(payload.push(c).last() == c);
    assert(payload.push(c).drop_last() =~= payload);
}

/// Compute the Luhn check digit for any decimal digit payload (matching `registry.rs::luhn_check_digit`).
///
/// Works for any payload length up to `1_000_000` (credit card payloads have 14 or 15)
/// and guarantees `c < 10` AND `luhn_valid(digits@.push(c)) == true`.
pub fn luhn_check_digit(digits: &Vec<u8>) -> (check: u8)
    requires
        digits@.len() <= 1_000_000,
        all_decimal_digits(digits@),
    ensures
        check < 10,
        luhn_valid(digits@.push(check)),
{
    let mut sum: u32 = 0;
    let n = digits.len();
    let mut k: usize = 0;
    proof {
        assert(digits@.subrange(0, n as int) =~= digits@);
    }

    // Walk right-to-left: `k = 0` visits `digits[n - 1]` (doubled), `k = 1` visits `digits[n - 2]` (not doubled), ...
    while k < n
        invariant
            0 <= k <= n,
            n == digits@.len(),
            n <= 1_000_000,
            all_decimal_digits(digits@),
            sum as int <= 9 * (k as int),
            // Exact suffix relation: `sum + luhn_sum(digits[0..n-k], (k % 2 == 0)) == luhn_sum(digits, true)`
            (sum as int) + luhn_sum(digits@.subrange(0, (n - k) as int), k % 2 == 0)
                == luhn_sum(digits@, true),
        decreases n - k,
    {
        let idx = n - 1 - k;
        let d = digits[idx];
        let mut val: u32 = d as u32;
        if k % 2 == 0 {
            val = val * 2;
            if val > 9 {
                val = val - 9;
            }
        }
        proof {
            let prefix = digits@.subrange(0, (n - k) as int);
            assert(prefix.len() == n - k);
            assert(prefix.last() == d);
            assert(prefix.drop_last() =~= digits@.subrange(0, (n - (k + 1)) as int));
            assert(val as int == luhn_contrib(d as int, k % 2 == 0));
            assert(0 <= val <= 9);
            assert(((k + 1) % 2 == 0) == !(k % 2 == 0));
        }
        sum = sum + val;
        k = k + 1;
    }

    proof {
        assert(digits@.subrange(0, 0) =~= Seq::empty());
        assert(sum as int == luhn_sum(digits@, true));
    }

    let rem: u32 = sum % 10;
    let check: u8 = ((10 - rem) % 10) as u8;

    proof {
        lemma_luhn_push_check(digits@, check);
        let s = sum as int;
        let c = check as int;
        assert(0 <= c < 10);
        assert((c + s) % 10 == 0) by {
            let r = s % 10;
            assert(rem as int == r);
            if r == 0 {
                assert(c == 0);
                assert((0 + s) % 10 == 0);
            } else {
                assert(1 <= r <= 9);
                assert(c == 10 - r);
                assert((c + s) % 10 == 0);
            }
        };
        assert(all_decimal_digits(digits@.push(check)));
    }

    check
}

/// Appending the check digit, as `registry.rs::gen_credit_card` does for its 14-digit (amex)
/// and 15-digit payloads, keeps the payload and yields a Luhn-valid number one digit longer.
pub fn luhn_append_check(payload: &Vec<u8>) -> (card: Vec<u8>)
    requires
        payload@.len() <= 1_000_000,
        all_decimal_digits(payload@),
    ensures
        card@.len() == payload@.len() + 1,
        card@.drop_last() =~= payload@,
        luhn_valid(card@),
{
    let c = luhn_check_digit(payload);
    let mut card = Vec::new();
    let mut i: usize = 0;
    while i < payload.len()
        invariant
            0 <= i <= payload@.len(),
            card@.len() == i,
            forall|j: int| 0 <= j < i ==> card@[j] == payload@[j],
        decreases payload@.len() - i,
    {
        card.push(payload[i]);
        i = i + 1;
    }
    card.push(c);
    proof {
        assert(card@ =~= payload@.push(c));
    }
    card
}

/// Uniqueness theorem: for any decimal payload, there is at most one check digit in `0..10`
/// making `payload.push(c)` Luhn-valid.
pub proof fn lemma_luhn_check_digit_unique(payload: Seq<u8>, c1: u8, c2: u8)
    requires
        all_decimal_digits(payload),
        c1 < 10,
        c2 < 10,
        luhn_valid(payload.push(c1)),
        luhn_valid(payload.push(c2)),
    ensures
        c1 == c2,
{
    lemma_luhn_push_check(payload, c1);
    lemma_luhn_push_check(payload, c2);
    let s = luhn_sum(payload, true);
    assert((c1 as int + s) % 10 == 0);
    assert((c2 as int + s) % 10 == 0);
    assert((c1 as int - c2 as int) % 10 == 0);
}

} // verus!
