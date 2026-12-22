//! Formal verification of dirty-data injection and generation-profile substitution.
//!
//! Models `crates/datjit-generator/src/passes/dirty.rs` (`scale_dirty_index`,
//! `dirty_exempt`, `dirty_type_allows`, `filter_dirty_kinds`, `build_dirty_plan`,
//! `apply_dirty`) and `crates/datjit-generator/src/passes/profile.rs`
//! (`profile_eligible`, `apply_profile_substitution`).
//!
//! Proven properties:
//! 1. **Index scaling bounds safety**: for all `0 <= numer < denom` and `0 < n <= u64::MAX`,
//!    `scale_dirty_index(numer, denom, n)` satisfies `0 <= idx < n` with zero overflow
//!    and monotonicity in `numer`.
//! 2. **Dirty safety exemption soundness**: under entity/global dirty configuration
//!    (`!field_override`), every exempt field (`@primary`, `@auto`, `@internal`,
//!    reference, synthetic discriminator, or column that references hold values of) is guaranteed non-corruptible (`rate == 0`).
//!    Moreover, `@internal` and referenced columns are ALWAYS exempt even with a field-level override,
//!    `dirty_duplicate_exempt` excludes both `dirty_exempt` and `@unique` fields, and
//!    `filter_dirty_kinds` drops `Duplicate` always and `Null` whenever `drop_unique_unsafe`
//!    holds (`@unique` under entity/global config).
//! 3. **Dirty zero-rate identity, pointwise exactness & `@unique` collision rollback**:
//!    - `apply_dirty_pass` proves exact pointwise output:
//!      `res.rows[k] == if roll_bps[k] < rate_bps { corrupted[k] } else { rows[k] }`,
//!      with zero draws and byte-for-byte identity at `rate_bps == 0`.
//!    - `apply_dirty_unique_rollback` proves pairwise uniqueness of all non-null values is
//!      preserved across corruption + collision rollback (`dirty.rs::apply_dirty`).
//! 4. **Profile eligibility & fixed-draw substitution** (`passes/profile.rs`):
//!    - `profile_eligible` rejects fields carrying any exclusion flag (`primary`, `auto`,
//!      `unique`, `pattern`, `values`, `derived`, `compute`, `default_chain`, `profile_realistic`,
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
    /// References hold values of it (`keys.rs::referenced_columns`).
    pub is_referenced: bool,
    pub is_unique: bool,
    pub has_field_override: bool,
    /// Rate in basis points `0..=10_000` (0 = disabled, 10_000 = 100%).
    pub field_rate_bps: u32,
    pub entity_rate_bps: u32,
}

/// Static safety exemption predicate mirroring `dirty.rs::dirty_exempt` and the referenced
/// columns that `build_dirty_plan` leaves alone.
pub open spec fn is_exempt(f: FieldDirtyMeta) -> bool {
    f.is_primary || f.is_auto || f.is_internal || f.is_reference || f.is_discriminator || f.is_referenced
}

/// Duplicate-row copy exemption predicate mirroring `dirty.rs::build_dirty_plan`
/// (exempt fields and `@unique` fields).
pub open spec fn is_duplicate_exempt(f: FieldDirtyMeta) -> bool {
    is_exempt(f) || f.is_unique
}

/// Executable duplicate-row field exemption check: excludes BOTH `dirty_exempt` and `@unique`.
pub fn dirty_duplicate_exempt(f: FieldDirtyMeta) -> (exempt: bool)
    ensures
        exempt <==> is_duplicate_exempt(f),
        is_exempt(f) ==> exempt,
        f.is_unique ==> exempt,
{
    f.is_primary || f.is_auto || f.is_internal || f.is_reference || f.is_discriminator || f.is_referenced || f.is_unique
}

/// Dirty corruption operators mirroring `dirty.rs::DirtyKind`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DirtyKind {
    Typo,
    Case,
    Whitespace,
    Null,
    FormatMix,
    Duplicate,
}

/// Type classes relevant to `dirty.rs::dirty_type_allows`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DirtyTypeClass {
    /// Enums and primitive or semantic types that hold text.
    StringLike,
    /// Primitive or semantic types that hold a date, a date-time or a time.
    Temporal,
    /// Other primitive and semantic types, and references.
    NumericOrRef,
    /// Compound / named types (unknown statically).
    Other,
}

/// Pure specification of `dirty.rs::dirty_type_allows`.
pub open spec fn dirty_type_allows_spec(ty: DirtyTypeClass, kind: DirtyKind) -> bool {
    match kind {
        DirtyKind::Duplicate => false,
        DirtyKind::Null => true,
        DirtyKind::Typo | DirtyKind::Case | DirtyKind::Whitespace => match ty {
            DirtyTypeClass::StringLike | DirtyTypeClass::Other => true,
            DirtyTypeClass::Temporal | DirtyTypeClass::NumericOrRef => false,
        },
        DirtyKind::FormatMix => match ty {
            DirtyTypeClass::Temporal | DirtyTypeClass::Other => true,
            DirtyTypeClass::StringLike | DirtyTypeClass::NumericOrRef => false,
        },
    }
}

/// Exact filter predicate for `dirty.rs::filter_dirty_kinds`.
pub open spec fn dirty_kind_permitted(
    ty: DirtyTypeClass,
    kind: DirtyKind,
    drop_unique_unsafe: bool,
) -> bool {
    kind != DirtyKind::Duplicate
    && !(drop_unique_unsafe && kind == DirtyKind::Null)
    && dirty_type_allows_spec(ty, kind)
}

/// Membership helper for `Seq<DirtyKind>`.
pub open spec fn has_dirty_kind(ks: Seq<DirtyKind>, k: DirtyKind) -> bool {
    exists|i: int| 0 <= i < ks.len() && ks[i] == k
}

/// Executable static type compatibility filter mirroring `dirty.rs::dirty_type_allows`.
pub fn dirty_type_allows(ty: DirtyTypeClass, kind: DirtyKind) -> (ok: bool)
    ensures
        ok == dirty_type_allows_spec(ty, kind),
{
    match kind {
        DirtyKind::Duplicate => false,
        DirtyKind::Null => true,
        DirtyKind::Typo | DirtyKind::Case | DirtyKind::Whitespace => match ty {
            DirtyTypeClass::StringLike | DirtyTypeClass::Other => true,
            DirtyTypeClass::Temporal | DirtyTypeClass::NumericOrRef => false,
        },
        DirtyKind::FormatMix => match ty {
            DirtyTypeClass::Temporal | DirtyTypeClass::Other => true,
            DirtyTypeClass::StringLike | DirtyTypeClass::NumericOrRef => false,
        },
    }
}

/// Executable kind filter mirroring `dirty.rs::filter_dirty_kinds`.
///
/// Proves:
/// - `DirtyKind::Duplicate` is NEVER retained.
/// - When `drop_unique_unsafe` is true (`@unique` under entity/global config),
///   `DirtyKind::Null` is NEVER retained.
/// - Exact membership biconditional: `k in out <==> k in kinds && dirty_kind_permitted(ty, k, drop_unique_unsafe)`.
pub fn filter_dirty_kinds(
    kinds: &Vec<DirtyKind>,
    ty: DirtyTypeClass,
    drop_unique_unsafe: bool,
) -> (out: Vec<DirtyKind>)
    ensures
        forall|i: int| 0 <= i < out@.len() ==>
            dirty_kind_permitted(ty, out@[i], drop_unique_unsafe) && has_dirty_kind(kinds@, out@[i]),
        forall|k: DirtyKind|
            #[trigger] has_dirty_kind(out@, k) <==>
                (has_dirty_kind(kinds@, k) && dirty_kind_permitted(ty, k, drop_unique_unsafe)),
        !has_dirty_kind(out@, DirtyKind::Duplicate),
        drop_unique_unsafe ==> !has_dirty_kind(out@, DirtyKind::Null),
{
    let mut out: Vec<DirtyKind> = Vec::new();
    let mut i: usize = 0;

    while i < kinds.len()
        invariant
            0 <= i <= kinds@.len(),
            forall|j: int| 0 <= j < out@.len() ==>
                dirty_kind_permitted(ty, out@[j], drop_unique_unsafe)
                && has_dirty_kind(kinds@.subrange(0, i as int), out@[j]),
            forall|k: DirtyKind|
                #[trigger] has_dirty_kind(out@, k) <==>
                    (has_dirty_kind(kinds@.subrange(0, i as int), k)
                        && dirty_kind_permitted(ty, k, drop_unique_unsafe)),
        decreases kinds@.len() - i,
    {
        let k = kinds[i];
        let ghost prev_out = out@;
        let ghost prev_sub = kinds@.subrange(0, i as int);
        let ghost next_sub = kinds@.subrange(0, (i + 1) as int);

        let keep = match k {
            DirtyKind::Duplicate => false,
            DirtyKind::Null => !drop_unique_unsafe && dirty_type_allows(ty, k),
            _ => dirty_type_allows(ty, k),
        };

        if keep {
            out.push(k);
        }

        proof {
            assert forall|j: int| 0 <= j < out@.len() implies
                dirty_kind_permitted(ty, out@[j], drop_unique_unsafe)
                && has_dirty_kind(next_sub, out@[j])
            by {
                if j < prev_out.len() {
                    let witness = choose|w: int| 0 <= w < prev_sub.len() && prev_sub[w] == prev_out[j];
                    assert(next_sub[witness] == prev_out[j]);
                } else {
                    assert(next_sub[i as int] == k);
                }
            };
            assert forall|x: DirtyKind|
                #[trigger] has_dirty_kind(out@, x) <==>
                    (has_dirty_kind(next_sub, x) && dirty_kind_permitted(ty, x, drop_unique_unsafe))
            by {
                if has_dirty_kind(out@, x) {
                    let j = choose|j: int| 0 <= j < out@.len() && out@[j] == x;
                    assert(dirty_kind_permitted(ty, out@[j], drop_unique_unsafe));
                    assert(has_dirty_kind(next_sub, out@[j]));
                }
                if has_dirty_kind(next_sub, x) && dirty_kind_permitted(ty, x, drop_unique_unsafe) {
                    let w = choose|w: int| 0 <= w < next_sub.len() && next_sub[w] == x;
                    if w < i as int {
                        assert(prev_sub[w] == x);
                        assert(has_dirty_kind(prev_sub, x));
                        assert(has_dirty_kind(prev_out, x));
                        let j = choose|j: int| 0 <= j < prev_out.len() && prev_out[j] == x;
                        assert(out@[j] == x);
                    } else {
                        assert(w == i as int);
                        assert(x == k);
                        assert(keep);
                        assert(out@[prev_out.len() as int] == k);
                    }
                }
            };
        }

        i = i + 1;
    }

    proof {
        assert(kinds@.subrange(0, kinds@.len() as int) =~= kinds@);
    }

    out
}

/// Specification of resolved dirty rate in basis points (`0..=10_000`).
pub open spec fn resolved_rate_spec(f: FieldDirtyMeta) -> u32 {
    if f.is_internal || f.is_referenced {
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
        // `@internal` and referenced columns are ALWAYS non-corruptible, even with an explicit
        // field override:
        (f.is_internal || f.is_referenced) ==> (rate == 0 && !corruptible(f)),
        // Safety exemption theorem: without a field override, exempt fields are NEVER corruptible:
        (!f.has_field_override && is_exempt(f)) ==> (rate == 0 && !corruptible(f)),
{
    if f.is_internal || f.is_referenced {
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
/// Proves:
/// - **Exact pointwise corruption**:
///   `res.rows@[k] == if roll_bps@[k] < rate_bps { corrupted@[k] } else { rows@[k] }`.
/// - **Zero-rate identity**: when `rate_bps == 0`, the pass performs **0 RNG draws**
///   and returns `rows` completely unchanged (`res.rows@ == rows@`).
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
        // Exact pointwise corruption specification:
        forall|k: int| 0 <= k < rows@.len() ==>
            res.rows@[k] == (if roll_bps@[k] < rate_bps { corrupted@[k] } else { rows@[k] }),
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
                rate_bps == 0,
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
            forall|k: int| 0 <= k < i ==>
                out@[k] == (if roll_bps@[k] < rate_bps { corrupted@[k] } else { rows@[k] }),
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

/// Pairwise uniqueness of all non-null values in a column (SQL `UNIQUE` semantics:
/// multiple `None` / `NULL` entries are permitted, all `Some(v)` entries are distinct).
pub open spec fn pairwise_unique_nonnull(rows: Seq<Option<u64>>) -> bool {
    forall|i: int, j: int|
        0 <= i < rows.len() && 0 <= j < rows.len() && i != j
        && rows[i].is_some() && rows[j].is_some() ==> rows[i] != rows[j]
}

/// Membership predicate for a `Vec<u64>` backing `ctx.unique_sets[(entity, field)]`.
pub open spec fn seq_has_u64(s: Seq<u64>, v: u64) -> bool {
    exists|i: int| 0 <= i < s.len() && s[i] == v
}

fn contains_u64(s: &Vec<u64>, v: u64) -> (found: bool)
    ensures
        found == seq_has_u64(s@, v),
{
    let mut i: usize = 0;
    while i < s.len()
        invariant
            0 <= i <= s@.len(),
            forall|k: int| 0 <= k < i ==> s@[k] != v,
        decreases s@.len() - i,
    {
        if s[i] == v {
            return true;
        }
        i = i + 1;
    }
    false
}

/// Verified `@unique` collision-rollback dirty pass mirroring `dirty.rs::apply_dirty`.
///
/// Given a column `rows` whose non-null values are pairwise distinct and all tracked in
/// `used` (`ctx.unique_sets[(entity, field)]`), attempts to apply `corrupted[i]` whenever
/// `rate_bps > 0 && roll_bps[i] < rate_bps`:
/// - If `corrupted[i] == Some(v)` and `v` is already in `used`, **rolls back** to `rows[i]`.
/// - If `corrupted[i] == Some(v)` and `v` is fresh, inserts `v` into `used` and writes `Some(v)`.
/// - If `corrupted[i] == None`, writes `None`.
///
/// Proves:
/// 1. **Pairwise uniqueness preservation**: `pairwise_unique_nonnull(out@)` holds post-corruption.
/// 2. **Unique-set completeness**: every non-null value in `out@` is tracked in `final(used)@`.
/// 3. **Monotone tracking**: `old(used)@` is a prefix of `final(used)@`.
/// 4. **Zero-rate identity**: `rate_bps == 0 ==> out@ == rows@ && final(used)@ == old(used)@`.
pub fn apply_dirty_unique_rollback(
    rows: &Vec<Option<u64>>,
    used: &mut Vec<u64>,
    rate_bps: u32,
    roll_bps: &Vec<u32>,
    corrupted: &Vec<Option<u64>>,
) -> (out: Vec<Option<u64>>)
    requires
        rate_bps <= 10_000,
        roll_bps@.len() == rows@.len(),
        corrupted@.len() == rows@.len(),
        forall|i: int| 0 <= i < roll_bps@.len() ==> roll_bps@[i] < 10_000,
        pairwise_unique_nonnull(rows@),
        forall|i: int| 0 <= i < rows@.len() && (#[trigger] rows@[i]).is_some() ==>
            seq_has_u64(old(used)@, rows@[i].unwrap()),
    ensures
        out@.len() == rows@.len(),
        pairwise_unique_nonnull(out@),
        forall|i: int| 0 <= i < out@.len() && (#[trigger] out@[i]).is_some() ==>
            seq_has_u64(final(used)@, out@[i].unwrap()),
        forall|v: u64| seq_has_u64(old(used)@, v) ==> seq_has_u64(final(used)@, v),
        (rate_bps == 0) ==> (out@ =~= rows@ && final(used)@ =~= old(used)@),
        forall|k: int| 0 <= k < rows@.len() ==>
            (out@[k] == rows@[k] || (roll_bps@[k] < rate_bps && out@[k] == corrupted@[k])),
{
    let mut out: Vec<Option<u64>> = Vec::new();
    let mut i: usize = 0;

    while i < rows.len()
        invariant
            0 <= i <= rows@.len(),
            rate_bps <= 10_000,
            roll_bps@.len() == rows@.len(),
            corrupted@.len() == rows@.len(),
            pairwise_unique_nonnull(rows@),
            out@.len() == i,
            pairwise_unique_nonnull(out@),
            forall|k: int| 0 <= k < out@.len() && (#[trigger] out@[k]).is_some() ==>
                seq_has_u64(used@, out@[k].unwrap()),
            forall|k: int| 0 <= k < rows@.len() && (#[trigger] rows@[k]).is_some() ==>
                seq_has_u64(used@, rows@[k].unwrap()),
            forall|v: u64| seq_has_u64(old(used)@, v) ==> seq_has_u64(used@, v),
            // Cross-boundary separation: no already-emitted non-null value equals any remaining original row:
            forall|a: int, b: int|
                0 <= a < i && i <= b < rows@.len()
                && (#[trigger] out@[a]).is_some() && (#[trigger] rows@[b]).is_some() ==>
                    out@[a] != rows@[b],
            (rate_bps == 0) ==> (used@ =~= old(used)@ && forall|k: int| 0 <= k < i ==> out@[k] == rows@[k]),
            forall|k: int| 0 <= k < i ==>
                (out@[k] == rows@[k] || (roll_bps@[k] < rate_bps && out@[k] == corrupted@[k])),
        decreases rows@.len() - i,
    {
        let ghost prev_used = used@;
        let ghost prev_out = out@;
        let orig = rows[i];

        if rate_bps == 0 || roll_bps[i] >= rate_bps {
            out.push(orig);
        } else {
            let cand = corrupted[i];
            match cand {
                None => {
                    out.push(None);
                },
                Some(v) => {
                    if contains_u64(used, v) {
                        // Collision rollback: keep original value so `@unique` holds post-corruption.
                        out.push(orig);
                    } else {
                        used.push(v);
                        out.push(Some(v));
                        proof {
                            assert(used@[prev_used.len() as int] == v);
                            assert(seq_has_u64(used@, v));
                            assert forall|x: u64| seq_has_u64(prev_used, x) implies seq_has_u64(used@, x) by {
                                let idx = choose|idx: int| 0 <= idx < prev_used.len() && prev_used[idx] == x;
                                assert(used@[idx] == x);
                            };
                        }
                    }
                },
            }
        }

        proof {
            // Re-establish pairwise uniqueness of `out@` and cross-boundary separation.
            assert forall|a: int, b: int|
                0 <= a < out@.len() && 0 <= b < out@.len() && a != b
                && out@[a].is_some() && out@[b].is_some()
                implies out@[a] != out@[b]
            by {
                if a < i as int && b < i as int {
                    assert(out@[a] == prev_out[a] && out@[b] == prev_out[b]);
                } else if a < i as int && b == i as int {
                    assert(out@[a] == prev_out[a]);
                    if out@[i as int] == orig {
                        assert(prev_out[a] != rows@[i as int]);
                    } else {
                        let v = out@[i as int].unwrap();
                        assert(!seq_has_u64(prev_used, v));
                        assert(seq_has_u64(prev_used, prev_out[a].unwrap()));
                    }
                } else if b < i as int && a == i as int {
                    assert(out@[b] == prev_out[b]);
                    if out@[i as int] == orig {
                        assert(prev_out[b] != rows@[i as int]);
                    } else {
                        let v = out@[i as int].unwrap();
                        assert(!seq_has_u64(prev_used, v));
                        assert(seq_has_u64(prev_used, prev_out[b].unwrap()));
                    }
                }
            };
            assert forall|a: int, b: int|
                0 <= a < (i + 1) as int && (i + 1) as int <= b < rows@.len()
                && (#[trigger] out@[a]).is_some() && (#[trigger] rows@[b]).is_some()
                implies out@[a] != rows@[b]
            by {
                if a < i as int {
                    assert(out@[a] == prev_out[a]);
                } else {
                    assert(a == i as int);
                    if out@[i as int] == orig {
                        assert(rows@[i as int] != rows@[b]);
                    } else {
                        let v = out@[i as int].unwrap();
                        assert(!seq_has_u64(prev_used, v));
                        assert(seq_has_u64(prev_used, rows@[b].unwrap()));
                    }
                }
            };
        }

        i = i + 1;
    }

    out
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
    pub values: bool,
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
    && !f.values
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
        (f.primary || f.auto || f.unique || f.pattern || f.values || f.derived || f.compute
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
    if f.pattern || f.values || f.profile_realistic || f.stateful || f.has_reference || f.in_coherence {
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
