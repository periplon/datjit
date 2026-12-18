//! Formal verification of MCP volume cap enforcement (overflow-free saturating sum) and
//! corpus overlay key / locale path-traversal freedom.
//!
//! Models `crates/datjit/src/service.rs::planned_total_rows`,
//! `crates/datjit-mcp/src/tools.rs::GenerateTool::call`, and
//! `crates/datjit-corpus/src/overlay.rs` (`valid_overlay_key`, `valid_locale`).
//!
//! Proven properties:
//! 1. **Overflow-free capped total rows**: `planned_total_capped(vols, cap)` NEVER
//!    overflows even on adversarial `usize::MAX` inputs, and satisfies:
//!    - `Ok(t) ==> t <= cap && (t as int) == sum_vols(vols@)`
//!    - `Err(()) <==> sum_vols(vols@) > (cap as int)`
//! 2. **Exact specification & path-traversal freedom for `valid_locale_bytes`**:
//!    `ok <==> valid_locale_spec(s@)` (biconditional — neither false positives nor
//!    false negatives), and `ok ==> is_path_traversal_safe(s@)` (zero `'/'`, `'\\'`,
//!    `0` (NUL), or `".."`).
//! 3. **Exact specification & path-traversal freedom for `valid_overlay_key_bytes`**:
//!    `ok <==> valid_overlay_key_spec(s@)` for `[A-Za-z][A-Za-z0-9_]*(\.[A-Za-z][A-Za-z0-9_]*)*`,
//!    and `ok ==> is_path_traversal_safe(s@)` (zero `'/'`, `'\\'`, `0` (NUL), or `".."`).

use vstd::prelude::*;

verus! {

/// Mathematical sum of planned per-entity volumes (unbounded `int`).
pub open spec fn sum_vols(vols: Seq<usize>) -> int
    decreases vols.len(),
{
    if vols.len() == 0 {
        0
    } else {
        sum_vols(vols.drop_last()) + vols.last() as int
    }
}

proof fn lemma_sum_vols_nonneg(vols: Seq<usize>)
    ensures
        sum_vols(vols) >= 0,
    decreases vols.len(),
{
    if vols.len() > 0 {
        lemma_sum_vols_nonneg(vols.drop_last());
    }
}

/// Overflow-free saturating volume summation with cap enforcement (`cap < usize::MAX`,
/// e.g. MCP `MAX_TOTAL_ROWS = 100_000`).
pub fn planned_total_capped(vols: &Vec<usize>, cap: usize) -> (res: Result<usize, ()>)
    requires
        cap < usize::MAX,
    ensures
        match res {
            Ok(t) => t <= cap && (t as int) == sum_vols(vols@),
            Err(()) => sum_vols(vols@) > cap as int,
        },
{
    let mut acc: usize = 0;
    let mut i: usize = 0;

    while i < vols.len()
        invariant
            0 <= i <= vols@.len(),
            cap < usize::MAX,
            // Exact saturating invariant:
            // Either `acc` equals the exact mathematical prefix sum, OR the prefix sum
            // already reached/exceeded `usize::MAX` and `acc == usize::MAX`!
            (acc as int == sum_vols(vols@.subrange(0, i as int)))
            || (acc == usize::MAX && sum_vols(vols@.subrange(0, i as int)) >= usize::MAX as int),
        decreases vols@.len() - i,
    {
        let v = vols[i];
        let ghost prev_sub = vols@.subrange(0, i as int);
        let ghost next_sub = vols@.subrange(0, (i + 1) as int);
        proof {
            assert(next_sub.drop_last() =~= prev_sub);
            assert(next_sub.last() == v);
            assert(sum_vols(next_sub) == sum_vols(prev_sub) + v as int);
        }
        // Saturating addition matching `acc.saturating_add(v)` in `service.rs::planned_total_rows`:
        if v > usize::MAX - acc {
            acc = usize::MAX;
        } else {
            acc = acc + v;
        }
        i = i + 1;
    }

    proof {
        assert(vols@.subrange(0, vols@.len() as int) =~= vols@);
    }

    if acc > cap {
        Err(())
    } else {
        Ok(acc)
    }
}

// ---------------------------------------------------------------------------
// Corpus overlay key & locale path-traversal freedom
// ---------------------------------------------------------------------------

pub open spec fn is_ascii_alpha(b: u8) -> bool {
    (b'A' <= b && b <= b'Z') || (b'a' <= b && b <= b'z')
}

pub open spec fn is_ascii_digit(b: u8) -> bool {
    b'0' <= b && b <= b'9'
}

pub open spec fn is_ascii_alnum(b: u8) -> bool {
    is_ascii_alpha(b) || is_ascii_digit(b)
}

/// Path-traversal safety predicates.
pub open spec fn no_slash(s: Seq<u8>) -> bool {
    forall|i: int| 0 <= i < s.len() ==> s[i] != b'/'
}

pub open spec fn no_backslash(s: Seq<u8>) -> bool {
    forall|i: int| 0 <= i < s.len() ==> s[i] != b'\\'
}

pub open spec fn no_nul(s: Seq<u8>) -> bool {
    forall|i: int| 0 <= i < s.len() ==> s[i] != 0u8
}

pub open spec fn no_dot_dot(s: Seq<u8>) -> bool {
    forall|i: int| 0 <= i && i + 1 < s.len() ==> !(#[trigger] s[i] == b'.' && s[i + 1] == b'.')
}

pub open spec fn is_path_traversal_safe(s: Seq<u8>) -> bool {
    s.len() > 0 && no_slash(s) && no_backslash(s) && no_nul(s) && no_dot_dot(s)
}

fn check_ascii_alpha(b: u8) -> (ok: bool)
    ensures
        ok == is_ascii_alpha(b),
{
    (b'A' <= b && b <= b'Z') || (b'a' <= b && b <= b'z')
}

fn check_ascii_alnum(b: u8) -> (ok: bool)
    ensures
        ok == is_ascii_alnum(b),
{
    check_ascii_alpha(b) || (b'0' <= b && b <= b'9')
}

/// Exact grammatical specification of `overlay.rs::valid_locale`:
/// non-empty ASCII sequence over `[A-Za-z0-9_-]`.
pub open spec fn valid_locale_spec(s: Seq<u8>) -> bool {
    s.len() > 0
    && forall|i: int| 0 <= i < s.len() ==>
        is_ascii_alnum(s[i]) || s[i] == b'-' || s[i] == b'_'
}

/// Exact grammatical specification of `overlay.rs::valid_overlay_key`:
/// `[A-Za-z][A-Za-z0-9_]*(\.[A-Za-z][A-Za-z0-9_]*)*`.
pub open spec fn valid_overlay_key_spec(s: Seq<u8>) -> bool {
    s.len() > 0
    && is_ascii_alpha(s[0])
    && s[s.len() - 1] != b'.'
    && (forall|i: int| 0 <= i < s.len() ==>
        is_ascii_alnum(s[i]) || s[i] == b'_' || s[i] == b'.')
    && (forall|i: int| 0 <= i && i + 1 < s.len() && #[trigger] s[i] == b'.' ==>
        is_ascii_alpha(s[i + 1]))
}

/// Verified locale validator mirroring `overlay.rs::valid_locale`.
///
/// Proves exact biconditional equivalence `ok <==> valid_locale_spec(s@)` AND the
/// path-traversal safety corollary `ok ==> is_path_traversal_safe(s@)` (zero `'/'`,
/// `'\\'`, NUL `0`, or `".."`).
pub fn valid_locale_bytes(s: &Vec<u8>) -> (ok: bool)
    ensures
        ok <==> valid_locale_spec(s@),
        ok ==> is_path_traversal_safe(s@),
{
    if s.len() == 0 {
        return false;
    }
    let mut i: usize = 0;
    while i < s.len()
        invariant
            0 <= i <= s@.len(),
            s@.len() > 0,
            forall|k: int| 0 <= k < i ==>
                is_ascii_alnum(s@[k]) || s@[k] == b'-' || s@[k] == b'_',
        decreases s@.len() - i,
    {
        let b = s[i];
        if !(check_ascii_alnum(b) || b == b'-' || b == b'_') {
            proof {
                assert(!(is_ascii_alnum(s@[i as int]) || s@[i as int] == b'-' || s@[i as int] == b'_'));
            }
            return false;
        }
        i = i + 1;
    }
    true
}

/// Verified overlay key validator mirroring `overlay.rs::valid_overlay_key`:
/// `[A-Za-z][A-Za-z0-9_]*(\.[A-Za-z][A-Za-z0-9_]*)*`.
///
/// Proves exact biconditional equivalence `ok <==> valid_overlay_key_spec(s@)` AND
/// the path-traversal safety corollary `ok ==> is_path_traversal_safe(s@)` (never
/// contains `'/'`, `'\\'`, NUL `0`, or `".."`).
pub fn valid_overlay_key_bytes(s: &Vec<u8>) -> (ok: bool)
    ensures
        ok <==> valid_overlay_key_spec(s@),
        ok ==> is_path_traversal_safe(s@),
{
    if s.len() == 0 {
        return false;
    }
    let mut expect_alpha: bool = true;
    let mut i: usize = 0;

    while i < s.len()
        invariant
            0 <= i <= s@.len(),
            s@.len() > 0,
            i == 0 ==> expect_alpha,
            i > 0 ==> is_ascii_alpha(s@[0]),
            i > 0 ==> (expect_alpha == (s@[i - 1] == b'.')),
            forall|k: int| 0 <= k < i ==>
                is_ascii_alnum(s@[k]) || s@[k] == b'_' || s@[k] == b'.',
            forall|k: int| 0 <= k && k + 1 < i && #[trigger] s@[k] == b'.' ==>
                is_ascii_alpha(s@[k + 1]),
        decreases s@.len() - i,
    {
        let b = s[i];
        if expect_alpha {
            if !check_ascii_alpha(b) {
                proof {
                    if i == 0 {
                        assert(!is_ascii_alpha(s@[0]));
                    } else {
                        assert(s@[i - 1] == b'.' && !is_ascii_alpha(s@[(i - 1) + 1]));
                    }
                }
                return false;
            }
            expect_alpha = false;
        } else if b == b'.' {
            expect_alpha = true;
        } else if !(check_ascii_alnum(b) || b == b'_') {
            proof {
                assert(!(is_ascii_alnum(s@[i as int]) || s@[i as int] == b'_' || s@[i as int] == b'.'));
            }
            return false;
        }
        i = i + 1;
    }

    // Trailing dot leaves `expect_alpha == true`, which is rejected (empty segment).
    if expect_alpha {
        proof {
            assert(s@[s@.len() - 1] == b'.');
        }
        return false;
    }

    true
}

} // verus!
