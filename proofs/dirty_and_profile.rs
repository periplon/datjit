//! Formal verification of dirty-data injection and generation-profile substitution.
//!
//! Models `crates/datjit-generator/src/passes/dirty.rs` (`scale_dirty_index`,
//! `dirty_exempt`, `build_dirty_plan`) and `crates/datjit-generator/src/passes/profile.rs`
//! (`profile_eligible`, `apply_profile_substitution`).
//!
//! Proven properties:
//! 1. **Index scaling bounds safety**: for all `0 <= numer < denom` and `0 < n <= u64::MAX`,
//!    `scale_dirty_index(numer, denom, n)` satisfies `0 <= idx < n` with zero overflow
//!    and monotonicity in `numer`.
//! 2. **Dirty safety exemption soundness**: under entity/global dirty configuration
//!    (`!field_override`), every exempt field (`@primary`, `@auto`, `@internal`,
//!    reference, or synthetic discriminator) is guaranteed non-corruptible (`rate == 0`).
//!    Moreover, `@internal` is ALWAYS exempt even with a field-level override.
//! 3. **Dirty zero-rate identity**: when effective dirty rate is `0`, `apply_dirty_pass`
//!    consumes `0` RNG draws and leaves every row byte-for-byte identical.
//! 4. **Profile eligibility & fixed-draw substitution** (`passes/profile.rs`):
//!    - `profile_eligible` rejects fields carrying any exclusion flag (`primary`, `auto`,
//!      `unique`, `pattern`, `derived`, `compute`, `default_chain`, `profile_realistic`,
//!      `has_reference`, `stateful`, `in_coherence`, or `is_discriminator`).
//!    - `apply_profile_substitution` consumes **0 RNG draws** and returns `original`
//!      unchanged when `profile == ProfileKind::Realistic`, `!profile_eligible(flags)`,
//!      or `table.len() == 0`.
//!    - When eligible under `Edge`/`Hostile` with `table.len() > 0`, it consumes
//!      **exact 2 RNG draws** (`u`, `idx`), substituting `table[idx]` (`0 <= idx < table.len()`)
//!      when `u < threshold` and preserving `original` otherwise.

use vstd::prelude::*;

verus! {

// ---------------------------------------------------------------------------
// Part 1: Dirty-data index scaling, safety exemptions, and zero-rate identity
// ---------------------------------------------------------------------------

/// Exact rational uniform scaling modelling `scale_dirty_index(f, n)` where `f = numer / denom ∈ [0, 1)`.
///
/// Computes `floor((numer * n) / denom)` using widened `u128` arithmetic so overflow is impossible
/// for all `u64` numerators/denominators and `usize` lengths `n <= u64::MAX`.
pub fn scale_dirty_index(numer: u64, denom: u64, n: usize) -> (idx: usize)
    requires
        denom > 0,
        numer < denom,
        0 < n && (n as nat) <= u64::MAX as nat,
    ensures
        idx < n,
        (idx as int) == ((numer as int) * (n as int)) / (denom as int),
{
    proof {
        assert((numer as u128) * (n as u128) <= (u64::MAX as u128) * (u64::MAX as u128)) by (nonlinear_arith)
            requires
                numer <= u64::MAX,
                (n as u128) <= (u64::MAX as u128);
    }
    let prod: u128 = (numer as u128) * (n as u128);
    let q: u128 = prod / (denom as u128);
    proof {
        let num_i = numer as int;
        let den_i = denom as int;
        let n_i = n as int;
        assert(num_i * n_i < den_i * n_i) by (nonlinear_arith)
            requires
                0 <= num_i < den_i,
                n_i > 0;
        assert((num_i * n_i) / den_i < n_i) by (nonlinear_arith)
            requires
                den_i > 0,
                0 <= num_i * n_i,
                num_i * n_i < den_i * n_i;
    }
    q as usize
}

/// Monotonicity of `scale_dirty_index` in the uniform draw `numer`.
pub proof fn lemma_scale_dirty_index_monotone(
    numer1: int,
    numer2: int,
    denom: int,
    n: int,
)
    requires
        denom > 0,
        0 <= numer1 <= numer2 < denom,
        n > 0,
    ensures
        (numer1 * n) / denom <= (numer2 * n) / denom,
{
    assert(numer1 * n <= numer2 * n) by (nonlinear_arith)
        requires
            numer1 <= numer2,
            n > 0;
    assert((numer1 * n) / denom <= (numer2 * n) / denom) by (nonlinear_arith)
        requires
            denom > 0,
            0 <= numer1 * n <= numer2 * n;
}

/// Static field metadata relevant to dirty-data safety exemptions.
#[derive(Clone, Copy)]
pub struct FieldDirtyMeta {
    pub is_primary: bool,
    pub is_auto: bool,
    pub is_internal: bool,
    pub is_reference: bool,
    pub is_discriminator: bool,
    pub has_field_override: bool,
    /// Rate in basis points `0..=10_000` (0 = disabled, 10_000 = 100%).
    pub field_rate_bps: u32,
    pub entity_rate_bps: u32,
}

/// Static safety exemption predicate mirroring `dirty.rs::dirty_exempt`.
pub open spec fn is_exempt(f: FieldDirtyMeta) -> bool {
    f.is_primary || f.is_auto || f.is_internal || f.is_reference || f.is_discriminator
}

/// Specification of resolved dirty rate in basis points (`0..=10_000`).
pub open spec fn resolved_rate_spec(f: FieldDirtyMeta) -> u32 {
    if f.is_internal {
        0u32
    } else if f.has_field_override {
        if f.field_rate_bps > 10_000u32 { 10_000u32 } else { f.field_rate_bps }
    } else if is_exempt(f) {
        0u32
    } else {
        if f.entity_rate_bps > 10_000u32 { 10_000u32 } else { f.entity_rate_bps }
    }
}

/// Whether `f` is corruptible under its resolved dirty plan.
pub open spec fn corruptible(f: FieldDirtyMeta) -> bool {
    resolved_rate_spec(f) > 0
}

/// Compute the effective dirty rate (basis points) for `f`, enforcing all safety exemptions.
pub fn resolve_dirty_rate_bps(f: FieldDirtyMeta) -> (rate: u32)
    ensures
        rate == resolved_rate_spec(f),
        rate <= 10_000u32,
        // `@internal` is ALWAYS non-corruptible, even with an explicit field override:
        f.is_internal ==> (rate == 0 && !corruptible(f)),
        // Safety exemption theorem: without a field override, exempt fields are NEVER corruptible:
        (!f.has_field_override && is_exempt(f)) ==> (rate == 0 && !corruptible(f)),
{
    if f.is_internal {
        0
    } else if f.has_field_override {
        if f.field_rate_bps > 10_000 { 10_000 } else { f.field_rate_bps }
    } else if f.is_primary || f.is_auto || f.is_reference || f.is_discriminator {
        0
    } else if f.entity_rate_bps > 10_000 {
        10_000
    } else {
        f.entity_rate_bps
    }
}

/// Outcome of running a dirty pass over `rows`: `(output_rows, rng_draws_consumed)`.
pub struct DirtyPassResult {
    pub rows: Vec<u64>,
    pub draws: usize,
}

/// Apply dirty-data corruption over `rows` at `rate_bps` (in `0..=10_000`) using pre-sampled
/// threshold draws `roll_bps[i] < 10_000` and corruption payloads `corrupted[i]`.
///
/// Proves **zero-rate identity**: when `rate_bps == 0`, the pass performs **0 RNG draws**
/// and returns `rows` completely unchanged (`res.rows@ == rows@`).
pub fn apply_dirty_pass(
    rows: &Vec<u64>,
    rate_bps: u32,
    roll_bps: &Vec<u32>,
    corrupted: &Vec<u64>,
) -> (res: DirtyPassResult)
    requires
        rate_bps <= 10_000,
        roll_bps@.len() == rows@.len(),
        corrupted@.len() == rows@.len(),
        forall|i: int| 0 <= i < roll_bps@.len() ==> roll_bps@[i] < 10_000,
    ensures
        res.rows@.len() == rows@.len(),
        // Zero-rate identity theorem: zero draws and exact data preservation!
        (rate_bps == 0) ==> (res.draws == 0 && res.rows@ == rows@),
        // Non-zero rate uses fixed content-independent draw count `rows.len()`:
        (rate_bps > 0) ==> (res.draws == rows@.len()),
        // Full-rate (100%) corrupts every row:
        (rate_bps == 10_000) ==> (res.rows@ == corrupted@),
{
    let mut out: Vec<u64> = Vec::new();
    let mut i: usize = 0;

    if rate_bps == 0 {
        while i < rows.len()
            invariant
                0 <= i <= rows@.len(),
                out@.len() == i,
                forall|k: int| 0 <= k < i ==> out@[k] == rows@[k],
            decreases rows@.len() - i,
        {
            out.push(rows[i]);
            i = i + 1;
        }
        proof {
            assert(out@ =~= rows@);
        }
        return DirtyPassResult { rows: out, draws: 0 };
    }

    let mut draws: usize = 0;
    while i < rows.len()
        invariant
            0 <= i <= rows@.len(),
            rate_bps > 0,
            rate_bps <= 10_000,
            roll_bps@.len() == rows@.len(),
            corrupted@.len() == rows@.len(),
            forall|k: int| 0 <= k < roll_bps@.len() ==> roll_bps@[k] < 10_000,
            out@.len() == i,
            draws == i,
            (rate_bps == 10_000) ==>
                (forall|k: int| 0 <= k < i ==> out@[k] == corrupted@[k]),
        decreases rows@.len() - i,
    {
        let r = roll_bps[i];
        draws = draws + 1;
        if r < rate_bps {
            out.push(corrupted[i]);
        } else {
            out.push(rows[i]);
        }
        i = i + 1;
    }

    proof {
        if rate_bps == 10_000 {
            assert(out@ =~= corrupted@);
        }
    }

    DirtyPassResult { rows: out, draws }
}

// ---------------------------------------------------------------------------
// Part 2: Generation profile substitution (`passes/profile.rs`)
// ---------------------------------------------------------------------------

/// Generation profile mirroring `datjit_core::ports::GenerationProfile`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProfileKind {
    Realistic,
    Edge,
    Hostile,
}

/// Static per-field exclusion flags mirroring `passes/profile.rs::profile_eligible`.
#[derive(Clone, Copy)]
pub struct ProfileFieldFlags {
    pub primary: bool,
    pub auto: bool,
    pub unique: bool,
    pub pattern: bool,
    pub derived: bool,
    pub compute: bool,
    pub default_chain: bool,
    pub profile_realistic: bool,
    pub has_reference: bool,
    pub stateful: bool,
    pub in_coherence: bool,
    pub is_discriminator: bool,
}

/// Pure specification of `passes/profile.rs::profile_eligible`.
pub open spec fn profile_eligible_spec(f: ProfileFieldFlags) -> bool {
    !f.primary
    && !f.auto
    && !f.unique
    && !f.pattern
    && !f.derived
    && !f.compute
    && !f.default_chain
    && !f.profile_realistic
    && !f.has_reference
    && !f.stateful
    && !f.in_coherence
    && !f.is_discriminator
}

/// Executable eligibility check mirroring `passes/profile.rs::profile_eligible`.
pub fn profile_eligible(f: ProfileFieldFlags) -> (ok: bool)
    ensures
        ok == profile_eligible_spec(f),
        (f.primary || f.auto || f.unique || f.pattern || f.derived || f.compute
            || f.default_chain || f.profile_realistic || f.has_reference
            || f.stateful || f.in_coherence || f.is_discriminator) ==> !ok,
{
    if f.is_discriminator {
        return false;
    }
    if f.derived || f.compute || f.default_chain {
        return false;
    }
    if f.primary || f.auto || f.unique {
        return false;
    }
    if f.pattern || f.profile_realistic || f.stateful || f.has_reference || f.in_coherence {
        return false;
    }
    true
}

/// Outcome of a single profile boundary substitution attempt: `(resulting_value, rng_draws)`.
pub struct ProfileSubResult {
    pub value: u64,
    pub draws: usize,
}

/// Verified profile substitution pass mirroring `passes/profile.rs::apply_profile_substitution`.
///
/// Models the two RNG draws as:
/// - Draw 1: `u` in `0..u_denom` compared against `threshold` (`u < threshold`, e.g., `0.5`).
/// - Draw 2: `idx` mapped onto `0..table.len()` via `scale_dirty_index(idx_numer, idx_denom, table.len())`.
///
/// Proves:
/// 1. **Zero-draw identity**: returns `original` with `draws == 0` whenever
///    `profile == ProfileKind::Realistic`, `!profile_eligible_spec(flags)`, or `table.len() == 0`.
/// 2. **Exact 2-draw substitution**: when eligible under `Edge`/`Hostile` with `table.len() > 0`,
///    consumes **exact 2 draws** (`draws == 2`), substitutes `table[idx]` with `0 <= idx < table.len()`
///    iff `u < threshold`, and preserves `original` otherwise.
pub fn apply_profile_substitution(
    profile: ProfileKind,
    flags: ProfileFieldFlags,
    original: u64,
    table: &Vec<u64>,
    u: u64,
    threshold: u64,
    idx_numer: u64,
    idx_denom: u64,
) -> (res: ProfileSubResult)
    requires
        table@.len() <= u64::MAX as nat,
        idx_denom > 0,
        idx_numer < idx_denom,
    ensures
        // Case 1: Realistic, ineligible, or empty boundary table -> 0 draws, original untouched.
        (profile == ProfileKind::Realistic
            || !profile_eligible_spec(flags)
            || table@.len() == 0)
            ==> (res.draws == 0 && res.value == original),
        // Case 2: Active Edge/Hostile on eligible field with non-empty table -> exact 2 draws.
        (profile != ProfileKind::Realistic
            && profile_eligible_spec(flags)
            && table@.len() > 0)
            ==> (
                res.draws == 2
                && (if u < threshold {
                    exists|idx: int|
                        0 <= idx < table@.len()
                        && idx == ((idx_numer as int) * (table@.len() as int)) / (idx_denom as int)
                        && res.value == table@[idx]
                } else {
                    res.value == original
                })
            ),
{
    match profile {
        ProfileKind::Realistic => {
            return ProfileSubResult { value: original, draws: 0 };
        },
        ProfileKind::Edge | ProfileKind::Hostile => {},
    }
    if !profile_eligible(flags) {
        return ProfileSubResult { value: original, draws: 0 };
    }
    if table.len() == 0 {
        return ProfileSubResult { value: original, draws: 0 };
    }

    // Draw 1: `u` (threshold coin flip); Draw 2: `idx` (uniform index into `table`).
    let idx = scale_dirty_index(idx_numer, idx_denom, table.len());
    let draws: usize = 2;

    if u < threshold {
        let chosen = table[idx];
        ProfileSubResult { value: chosen, draws }
    } else {
        ProfileSubResult { value: original, draws }
    }
}

} // verus!
