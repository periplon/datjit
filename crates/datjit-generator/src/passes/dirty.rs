//! Dirty-data injection (`@dirty` / `--dirty-rate`).
//!
//! Runs last, once all entities, rules and deferred fields are done: every value is computed
//! from clean rows, so outside the damaged cells the output is that of a run without dirt.
//!
//! Precedence: field `@dirty` > entity `_meta: "@dirty(...)"` > global `opts.dirty_rate`.
//! When no dirty configuration applies to an entity, returns immediately with **zero**
//! substreams and **zero** RNG draws.
//!
//! All 6 corruption operators (`typo`, `case`, `whitespace`, `null`, `format_mix`,
//! `duplicate`) use content-independent fixed RNG draw counts (`scale_dirty_index`),
//! static type filtering (`dirty_type_allows`), safety exemptions, and `@unique`
//! collision rollback after corruption.

use chrono::{NaiveDate, NaiveTime};
use indexmap::IndexMap;
use rand::Rng;

use datjit_core::kinds::{kinds, Kind};
use datjit_core::model::decorator::Decorator;
use datjit_core::model::entity::{Entity, Field};
use datjit_core::ports::GenerateOptions;
use datjit_core::types::TypeExpr;
use datjit_core::value::Value;

use crate::context::GenerationContext;
use crate::passes::render::apply_render_text_value;
use crate::passes::{parse_temporal_utc, type_has_reference};
use crate::rng::SeededRng;

const DEFAULT_DIRTY_RATE: f64 = 0.05;

/// Supported dirty-data corruption operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DirtyKind {
    Typo,
    Case,
    Whitespace,
    Null,
    FormatMix,
    Duplicate,
}

impl DirtyKind {
    fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "typo" => Some(DirtyKind::Typo),
            "case" => Some(DirtyKind::Case),
            "whitespace" => Some(DirtyKind::Whitespace),
            "null" => Some(DirtyKind::Null),
            "format_mix" => Some(DirtyKind::FormatMix),
            "duplicate" => Some(DirtyKind::Duplicate),
            _ => None,
        }
    }
}

fn default_dirty_kinds() -> Vec<DirtyKind> {
    vec![DirtyKind::Typo, DirtyKind::Case, DirtyKind::Whitespace]
}

fn clamp_dirty_rate(rate: f64) -> f64 {
    if !rate.is_finite() || rate < 0.0 {
        0.0
    } else if rate > 1.0 {
        1.0
    } else {
        rate
    }
}

#[derive(Debug, Clone)]
struct DirtyConfig {
    rate: f64,
    kinds: Vec<DirtyKind>,
}

fn parse_dirty_decorator(rate: Option<f64>, raw_kinds: &[String]) -> DirtyConfig {
    let resolved_rate = clamp_dirty_rate(rate.unwrap_or(DEFAULT_DIRTY_RATE));
    let mut kinds: Vec<DirtyKind> = raw_kinds
        .iter()
        .filter_map(|k| DirtyKind::from_name(k))
        .collect();
    if kinds.is_empty() {
        kinds = default_dirty_kinds();
    }
    DirtyConfig {
        rate: resolved_rate,
        kinds,
    }
}

#[derive(Debug, Clone)]
struct DirtyFieldPlan {
    name: String,
    rate: f64,
    kinds: Vec<DirtyKind>,
    unique: bool,
}

/// Resolved dirty-data plan for a single entity.
#[derive(Debug, Clone)]
struct DirtyPlan {
    fields: Vec<DirtyFieldPlan>,
    dup_rate: f64,
    copy_fields: Vec<String>,
    corrupt_fields: Vec<String>,
}

/// Build the dirty plan for `entity` honoring precedence:
/// field `@dirty` > entity `_meta` `@dirty` > global `opts.dirty_rate`.
///
/// Columns that references hold values of are left alone, or the references would dangle.
/// Returns `None` when nothing is configured (zero substreams / zero RNG draws).
fn build_dirty_plan(
    entity: &Entity,
    opts: &GenerateOptions,
    ctx: &GenerationContext<'_>,
) -> Option<DirtyPlan> {
    let entity_cfg: Option<DirtyConfig> = entity
        .meta
        .iter()
        .find_map(|d| match d {
            Decorator::Dirty { rate, kinds } => Some(parse_dirty_decorator(*rate, kinds)),
            _ => None,
        })
        .or_else(|| {
            let r = clamp_dirty_rate(opts.dirty_rate.unwrap_or(0.0));
            if r > 0.0 {
                let mut kinds: Vec<DirtyKind> = opts
                    .dirty_kinds
                    .iter()
                    .filter_map(|k| DirtyKind::from_name(k))
                    .collect();
                if kinds.is_empty() {
                    kinds = default_dirty_kinds();
                }
                Some(DirtyConfig { rate: r, kinds })
            } else {
                None
            }
        });

    let referrer = |field: &str| {
        let column = (entity.name.clone(), field.to_string());
        ctx.referenced.get(&column)
    };
    let mut plan = DirtyPlan {
        fields: Vec::new(),
        dup_rate: 0.0,
        copy_fields: Vec::new(),
        corrupt_fields: Vec::new(),
    };

    for (fname, field) in &entity.fields {
        // `@internal` fields are stripped before the post-pass and always excluded.
        if field.is_internal() {
            continue;
        }
        let unique = field.is_unique();

        if let Some((rate, raw_kinds)) = field.decorators.iter().find_map(|d| match d {
            Decorator::Dirty { rate, kinds } => Some((*rate, kinds.as_slice())),
            _ => None,
        }) {
            // Explicit field-level `@dirty` overrides safety exemptions (except `@internal`).
            let cfg = parse_dirty_decorator(rate, raw_kinds);
            let kinds = filter_dirty_kinds(&cfg.kinds, &field.type_expr, false);
            if let Some(user) = referrer(fname).filter(|_| cfg.rate > 0.0) {
                ctx.warnings.warn(&format!(
                    "@dirty on {}.{fname} ignored: {user} refers to its rows by it",
                    entity.name
                ));
                continue;
            }
            if cfg.rate > 0.0 && !kinds.is_empty() {
                plan.fields.push(DirtyFieldPlan {
                    name: fname.clone(),
                    rate: cfg.rate,
                    kinds,
                    unique,
                });
            }
            continue;
        }

        let Some(ref ecfg) = entity_cfg else {
            continue;
        };
        if dirty_exempt(field) || referrer(fname).is_some() {
            continue;
        }
        let kinds = filter_dirty_kinds(&ecfg.kinds, &field.type_expr, unique);
        if ecfg.rate > 0.0 && !kinds.is_empty() {
            plan.fields.push(DirtyFieldPlan {
                name: fname.clone(),
                rate: ecfg.rate,
                kinds,
                unique,
            });
        }
    }

    if let Some(ref ecfg) = entity_cfg {
        if ecfg.rate > 0.0 && ecfg.kinds.contains(&DirtyKind::Duplicate) {
            for (fname, field) in &entity.fields {
                if dirty_exempt(field) || field.is_unique() || referrer(fname).is_some() {
                    continue;
                }
                plan.copy_fields.push(fname.clone());
                if dirty_type_allows(&field.type_expr, DirtyKind::Typo) {
                    plan.corrupt_fields.push(fname.clone());
                }
            }
            if !plan.copy_fields.is_empty() {
                plan.dup_rate = ecfg.rate;
            }
        }
    }

    if plan.fields.is_empty() && plan.dup_rate == 0.0 {
        None
    } else {
        Some(plan)
    }
}

/// Static safety exemptions under entity/global dirty configuration:
/// `@primary`, `@id`, `@auto`, `@internal`, references, and synthetic discriminators.
pub fn dirty_exempt(field: &Field) -> bool {
    if field.discriminator_for.is_some() {
        return true;
    }
    if field.is_primary() || field.is_auto() || field.is_internal() {
        return true;
    }
    type_has_reference(&field.type_expr)
}

/// Static type compatibility filter for a single dirty corruption kind.
pub fn dirty_type_allows(ty: &TypeExpr, kind: DirtyKind) -> bool {
    if kind == DirtyKind::Duplicate {
        return false;
    }
    if kind == DirtyKind::Null {
        return true;
    }
    let is_text = matches!(
        kind,
        DirtyKind::Typo | DirtyKind::Case | DirtyKind::Whitespace
    );
    match ty.unwrap_nullable() {
        TypeExpr::Primitive(_) | TypeExpr::Semantic(_) => kinds(ty).iter().any(|k| match k {
            Kind::Text => is_text,
            Kind::Date | Kind::Time => kind == DirtyKind::FormatMix,
            _ => false,
        }),
        TypeExpr::Enum(_) => is_text,
        TypeExpr::Reference(_) => false,
        // Named/compound types are unknown statically; allow operators (runtime no-ops still draw).
        _ => true,
    }
}

fn filter_dirty_kinds(
    kinds: &[DirtyKind],
    ty: &TypeExpr,
    drop_unique_unsafe: bool,
) -> Vec<DirtyKind> {
    kinds
        .iter()
        .copied()
        .filter(|&k| {
            if k == DirtyKind::Duplicate {
                return false;
            }
            if drop_unique_unsafe && k == DirtyKind::Null {
                return false;
            }
            dirty_type_allows(ty, k)
        })
        .collect()
}

/// Apply dirty-data corruption to `rows` for `entity`.
///
/// Returns `true` if a dirty plan was active (even if no individual row triggered),
/// `false` if unconfigured (consuming **zero** substreams and **zero** RNG draws).
///
/// A field with `@render(text)` is corrupted as the text it is emitted as.
pub fn apply_dirty(
    entity: &Entity,
    rows: &mut [IndexMap<String, Value>],
    ent_rng: &SeededRng,
    opts: &GenerateOptions,
    ctx: &mut GenerationContext<'_>,
) -> bool {
    let Some(plan) = build_dirty_plan(entity, opts, ctx) else {
        return false;
    };

    let mut sub = ent_rng.substream("dirty");

    for i in 0..rows.len() {
        if plan.dup_rate > 0.0 {
            // Always draw 1 trigger per row (including row 0, where duplicate is a no-op).
            if sub.gen::<f64>() < plan.dup_rate && i > 0 {
                dirty_duplicate_row(entity, rows, i, &plan, &mut sub);
            }
        }

        for fp in &plan.fields {
            if sub.gen::<f64>() >= fp.rate {
                continue;
            }
            let kind = fp.kinds[sub.gen_range(0..fp.kinds.len())];
            let Some(corrupted) = corrupt(entity, &rows[i], &fp.name, kind, &mut sub) else {
                continue;
            };
            if fp.unique && !corrupted.is_null() {
                let key = (entity.name.clone(), fp.name.clone());
                let set = ctx.unique_sets.entry(key).or_default();
                if set.contains(&corrupted) {
                    // Collision rollback: keep original value so `@unique` holds post-corruption.
                    continue;
                }
                set.insert(corrupted.clone());
            }
            rows[i].insert(fp.name.clone(), corrupted);
        }
    }

    true
}

/// The value of `field` in `row` after `kind`, or `None` if that changes nothing.
fn corrupt(
    entity: &Entity,
    row: &IndexMap<String, Value>,
    field: &str,
    kind: DirtyKind,
    rng: &mut impl Rng,
) -> Option<Value> {
    let typed = row.get(field).cloned().unwrap_or(Value::Null);
    let shown = match entity.fields.get(field) {
        Some(field) => apply_render_text_value(typed, field),
        None => typed,
    };
    let corrupted = apply_dirty_op(kind, shown.clone(), rng);
    (corrupted != shown).then_some(corrupted)
}

/// Make row `idx` a near copy of the one before it.
fn dirty_duplicate_row(
    entity: &Entity,
    rows: &mut [IndexMap<String, Value>],
    idx: usize,
    plan: &DirtyPlan,
    sub: &mut impl Rng,
) {
    for name in &plan.copy_fields {
        if let Some(value) = rows[idx - 1].get(name).cloned() {
            rows[idx].insert(name.clone(), value);
        }
    }
    let n = plan.corrupt_fields.len();
    if n == 0 {
        return;
    }
    let count = 1 + scale_dirty_index(sub.gen::<f64>(), 2);
    for _ in 0..count {
        let name = &plan.corrupt_fields[scale_dirty_index(sub.gen::<f64>(), n)];
        let kind = if sub.gen::<f64>() < 0.5 {
            DirtyKind::Typo
        } else {
            DirtyKind::Whitespace
        };
        if let Some(value) = corrupt(entity, &rows[idx], name, kind, sub) {
            rows[idx].insert(name.clone(), value);
        }
    }
}

/// Apply one corruption operator with content-independent fixed RNG draws.
pub fn apply_dirty_op(kind: DirtyKind, val: Value, rng: &mut impl Rng) -> Value {
    match kind {
        DirtyKind::Typo => dirty_typo_op(val, rng),
        DirtyKind::Case => dirty_case_op(val, rng),
        DirtyKind::Whitespace => dirty_whitespace_op(val, rng),
        DirtyKind::Null => Value::Null,
        DirtyKind::FormatMix => dirty_format_mix_op(val, rng),
        DirtyKind::Duplicate => val,
    }
}

/// Typo operator (always 2 draws: `op`, `pos`): swap adjacent / drop char / double char.
fn dirty_typo_op(val: Value, rng: &mut impl Rng) -> Value {
    let op = scale_dirty_index(rng.gen::<f64>(), 3);
    let pos = rng.gen::<f64>();
    let Value::String(s) = val else {
        return val;
    };
    let mut chars: Vec<char> = s.chars().collect();
    if chars.len() < 2 {
        return Value::String(s);
    }
    match op {
        0 => {
            // Swap two adjacent Unicode scalar values
            let i = scale_dirty_index(pos, chars.len() - 1);
            chars.swap(i, i + 1);
        }
        1 => {
            // Drop one character
            let i = scale_dirty_index(pos, chars.len());
            chars.remove(i);
        }
        _ => {
            // Double one character
            let i = scale_dirty_index(pos, chars.len());
            let ch = chars[i];
            chars.insert(i, ch);
        }
    }
    Value::String(chars.into_iter().collect())
}

/// Case operator (always 1 draw: `op`): UPPER / lower / flip first alphabetic char.
fn dirty_case_op(val: Value, rng: &mut impl Rng) -> Value {
    let op = scale_dirty_index(rng.gen::<f64>(), 3);
    let Value::String(s) = val else {
        return val;
    };
    if !s.chars().any(char::is_alphabetic) {
        return Value::String(s);
    }
    let out = match op {
        0 => s.to_uppercase(),
        1 => s.to_lowercase(),
        _ => {
            let mut res = String::with_capacity(s.len());
            let mut flipped = false;
            for c in s.chars() {
                if !flipped && c.is_alphabetic() {
                    if c.is_uppercase() {
                        res.extend(c.to_lowercase());
                    } else {
                        res.extend(c.to_uppercase());
                    }
                    flipped = true;
                } else {
                    res.push(c);
                }
            }
            res
        }
    };
    Value::String(out)
}

/// Whitespace operator (always 2 draws: `op`, `boundary`):
/// leading space / trailing space / double ASCII space (fallback trailing).
fn dirty_whitespace_op(val: Value, rng: &mut impl Rng) -> Value {
    let op = scale_dirty_index(rng.gen::<f64>(), 3);
    let boundary = rng.gen::<f64>();
    let Value::String(s) = val else {
        return val;
    };
    let out = match op {
        0 => format!(" {s}"),
        1 => format!("{s} "),
        _ => {
            let offsets: Vec<usize> = s.match_indices(' ').map(|(i, _)| i).collect();
            if offsets.is_empty() {
                format!("{s} ")
            } else {
                let idx = offsets[scale_dirty_index(boundary, offsets.len())];
                format!("{} {}", &s[..idx], &s[idx..])
            }
        }
    };
    Value::String(out)
}

/// Format-mix operator (always 1 draw: `layout`): degrades `Date`/`DateTime`/`Time`
/// into `Value::String` in one of `MM/DD/YYYY`, `YYYY-MM-DD HH:MM:SS`, or `Jan 2, 2006`.
fn dirty_format_mix_op(val: Value, rng: &mut impl Rng) -> Value {
    let pick = scale_dirty_index(rng.gen::<f64>(), 3);
    let dt = match &val {
        Value::Date(s) | Value::DateTime(s) => parse_temporal_utc(s).map(|(dt, _)| dt),
        Value::Time(s) => NaiveTime::parse_from_str(s.trim(), "%H:%M:%S%.f")
            .or_else(|_| NaiveTime::parse_from_str(s.trim(), "%H:%M:%S"))
            .ok()
            .and_then(|nt| NaiveDate::from_ymd_opt(2026, 1, 15).map(|d| d.and_time(nt).and_utc())),
        _ => return val,
    };
    let Some(dt) = dt else {
        return val;
    };
    let formatted = match pick {
        0 => dt.format("%m/%d/%Y").to_string(),
        1 => dt.format("%Y-%m-%d %H:%M:%S").to_string(),
        _ => dt.format("%b %-d, %Y").to_string(),
    };
    Value::String(formatted)
}

/// Map uniform `f ∈ [0, 1)` onto `[0, n)` without value-dependent rejection sampling.
pub(crate) fn scale_dirty_index(f: f64, n: usize) -> usize {
    if n == 0 || !f.is_finite() || f <= 0.0 {
        return 0;
    }
    let scaled = (f * (n as f64)).floor();
    if scaled >= (n as f64) {
        n - 1
    } else {
        scaled as usize
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use datjit_core::model::{DdlDocument, Decorator, Entity, Field};
    use datjit_core::ports::{FixedClock, GenerateOptions, NoopWarningSink};
    use datjit_core::types::{PrimitiveType, ReferenceType, SemanticType, TypeExpr};

    use super::*;

    struct CountingRng(SeededRng, usize);
    impl rand::RngCore for CountingRng {
        fn next_u32(&mut self) -> u32 {
            self.1 += 1;
            self.0.next_u32()
        }
        fn next_u64(&mut self) -> u64 {
            self.1 += 1;
            self.0.next_u64()
        }
        fn fill_bytes(&mut self, dest: &mut [u8]) {
            self.1 += 1;
            self.0.fill_bytes(dest);
        }
        fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand::Error> {
            self.1 += 1;
            self.0.try_fill_bytes(dest)
        }
    }

    #[test]
    fn test_dirty_ops_content_independent_draw_counts_and_unicode_safety() {
        // Typo: always 2 draws even on non-string or 1-char string
        let mut r_str = CountingRng(SeededRng::new(1), 0);
        let mut r_short = CountingRng(SeededRng::new(1), 0);
        let mut r_int = CountingRng(SeededRng::new(1), 0);
        let out = apply_dirty_op(DirtyKind::Typo, Value::String("héllo".into()), &mut r_str);
        assert!(matches!(out, Value::String(_)));
        assert_eq!(
            apply_dirty_op(DirtyKind::Typo, Value::String("a".into()), &mut r_short),
            Value::String("a".into())
        );
        assert_eq!(
            apply_dirty_op(DirtyKind::Typo, Value::Int(5), &mut r_int),
            Value::Int(5)
        );
        assert_eq!(r_str.1, r_short.1);
        assert_eq!(r_str.1, r_int.1);

        // Case: always 1 draw even on digit-only string
        let mut r_c1 = CountingRng(SeededRng::new(2), 0);
        let mut r_c2 = CountingRng(SeededRng::new(2), 0);
        let _ = apply_dirty_op(DirtyKind::Case, Value::String("Alice".into()), &mut r_c1);
        assert_eq!(
            apply_dirty_op(DirtyKind::Case, Value::String("12345".into()), &mut r_c2),
            Value::String("12345".into())
        );
        assert_eq!(r_c1.1, r_c2.1);

        // Null: 0 draws
        let mut r_n = CountingRng(SeededRng::new(3), 0);
        assert_eq!(
            apply_dirty_op(DirtyKind::Null, Value::String("x".into()), &mut r_n),
            Value::Null
        );
        assert_eq!(r_n.1, 0);

        // FormatMix: degrades DateTime -> Value::String
        let mut r_fm = CountingRng(SeededRng::new(4), 0);
        let mixed = apply_dirty_op(
            DirtyKind::FormatMix,
            Value::DateTime("2026-01-05T14:30:00Z".into()),
            &mut r_fm,
        );
        match mixed {
            Value::String(s) => assert!(
                s == "01/05/2026" || s == "2026-01-05 14:30:00" || s == "Jan 5, 2026",
                "unexpected format_mix: {s}"
            ),
            other => panic!("expected Value::String, got {other:?}"),
        }
    }

    #[test]
    fn test_dirty_unconfigured_zero_draws_and_unique_rollback() {
        let mut doc = DdlDocument::new("dirty");
        let mut ent = Entity::new("Item");
        ent.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
                .with_decorators(vec![Decorator::Primary]),
        );
        ent.fields.insert(
            "code".into(),
            Field::new("code", TypeExpr::Primitive(PrimitiveType::String(None))).with_decorators(
                vec![
                    Decorator::Unique,
                    Decorator::Dirty {
                        rate: Some(1.0),
                        kinds: vec!["case".into()],
                    },
                ],
            ),
        );
        ent.fields.insert(
            "parent".into(),
            Field::new(
                "parent",
                TypeExpr::Reference(ReferenceType::BelongsTo {
                    target: "Other".into(),
                    target_field: None,
                    optional: false,
                }),
            ),
        );
        doc.entities.insert("Item".into(), ent.clone());

        let mut ctx = GenerationContext::new(
            &doc,
            "en-US".into(),
            None,
            None,
            Arc::new(FixedClock::default()),
            Arc::new(NoopWarningSink),
        );
        // Pre-populate unique set with all case variants of "aa" ("AA", "aa", "Aa") so corruption collides
        ctx.unique_sets.insert(
            ("Item".into(), "code".into()),
            HashSet::from([
                Value::String("aa".into()),
                Value::String("AA".into()),
                Value::String("Aa".into()),
            ]),
        );

        let mut rows = vec![{
            let mut r = IndexMap::new();
            r.insert("id".into(), Value::Int(1));
            r.insert("code".into(), Value::String("aa".into()));
            r
        }];

        let rng = SeededRng::new(10);
        assert!(apply_dirty(
            &ent,
            &mut rows,
            &rng,
            &GenerateOptions::default(),
            &mut ctx,
        ));
        // Collision must roll back to original value "aa"
        assert_eq!(rows[0]["code"], Value::String("aa".into()));

        // Clean entity returns false (zero substreams / zero draws)
        let clean = Entity::new("Clean");
        assert!(!apply_dirty(
            &clean,
            &mut rows,
            &rng,
            &GenerateOptions::default(),
            &mut ctx,
        ));
    }

    #[test]
    fn test_dirty_duplicate_copies_non_exempt_non_unique_fields() {
        let mut doc = DdlDocument::new("dup");
        let mut ent = Entity::new("Customer");
        ent.meta.push(Decorator::Dirty {
            rate: Some(1.0),
            kinds: vec!["duplicate".into()],
        });
        ent.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
                .with_decorators(vec![Decorator::Primary]),
        );
        ent.fields.insert(
            "email".into(),
            Field::new("email", TypeExpr::Primitive(PrimitiveType::String(None)))
                .with_decorators(vec![Decorator::Unique]),
        );
        ent.fields.insert(
            "name".into(),
            Field::new("name", TypeExpr::Primitive(PrimitiveType::String(None))),
        );
        ent.fields.insert(
            "score".into(),
            Field::new("score", TypeExpr::Primitive(PrimitiveType::Int(None))),
        );
        doc.entities.insert("Customer".into(), ent.clone());

        let mut ctx = GenerationContext::new(
            &doc,
            "en-US".into(),
            None,
            None,
            Arc::new(FixedClock::default()),
            Arc::new(NoopWarningSink),
        );
        let mut r0 = IndexMap::new();
        r0.insert("id".into(), Value::Int(1));
        r0.insert("email".into(), Value::String("a@example.com".into()));
        r0.insert("name".into(), Value::String("Alice Smith".into()));
        r0.insert("score".into(), Value::Int(42));

        let mut r1 = IndexMap::new();
        r1.insert("id".into(), Value::Int(2));
        r1.insert("email".into(), Value::String("b@example.com".into()));
        r1.insert("name".into(), Value::String("Bob Jones".into()));
        r1.insert("score".into(), Value::Int(99));

        let mut rows = vec![r0, r1];
        let rng = SeededRng::new(7);
        assert!(apply_dirty(
            &ent,
            &mut rows,
            &rng,
            &GenerateOptions::default(),
            &mut ctx,
        ));

        // id (@primary) and email (@unique) must NOT be copied from row 0
        assert_eq!(rows[1]["id"], Value::Int(2));
        assert_eq!(rows[1]["email"], Value::String("b@example.com".into()));
        // score (non-exempt, non-unique, non-string) copied verbatim from row 0
        assert_eq!(rows[1]["score"], Value::Int(42));
        // name copied from row 0 and re-corrupted with typo/whitespace (near-duplicate, not Bob Jones)
        assert_ne!(rows[1]["name"], Value::String("Bob Jones".into()));
    }

    #[test]
    fn test_dirty_whitespace_and_format_mix_draw_counts_and_duplicate_type_filter() {
        assert!(!dirty_type_allows(
            &TypeExpr::Primitive(PrimitiveType::String(None)),
            DirtyKind::Duplicate
        ));
        assert!(!dirty_type_allows(
            &TypeExpr::Named("Custom".into()),
            DirtyKind::Duplicate
        ));

        for (namespace, tag, text, date) in [
            ("person", "dob", false, true),
            ("person", "age", false, false),
            ("currency", "usd", false, false),
            ("person", "name", true, false),
        ] {
            let ty = TypeExpr::Semantic(SemanticType::new(namespace, tag));
            assert_eq!(dirty_type_allows(&ty, DirtyKind::Typo), text, "{tag}");
            assert_eq!(dirty_type_allows(&ty, DirtyKind::FormatMix), date, "{tag}");
        }

        // Whitespace: always 2 draws across single-word, multi-word, and non-string
        for seed in 0..10u64 {
            let mut r_single = CountingRng(SeededRng::new(seed), 0);
            let mut r_multi = CountingRng(SeededRng::new(seed), 0);
            let mut r_int = CountingRng(SeededRng::new(seed), 0);
            let _ = apply_dirty_op(
                DirtyKind::Whitespace,
                Value::String("single".into()),
                &mut r_single,
            );
            let _ = apply_dirty_op(
                DirtyKind::Whitespace,
                Value::String("two words here".into()),
                &mut r_multi,
            );
            assert_eq!(
                apply_dirty_op(DirtyKind::Whitespace, Value::Int(9), &mut r_int),
                Value::Int(9)
            );
            assert_eq!(r_single.1, 2);
            assert_eq!(r_multi.1, 2);
            assert_eq!(r_int.1, 2);
        }

        // FormatMix: always 1 draw across temporal (Date/DateTime/Time) and non-temporal
        for seed in 0..10u64 {
            let mut r_dt = CountingRng(SeededRng::new(seed), 0);
            let mut r_d = CountingRng(SeededRng::new(seed), 0);
            let mut r_t = CountingRng(SeededRng::new(seed), 0);
            let mut r_str = CountingRng(SeededRng::new(seed), 0);
            let _ = apply_dirty_op(
                DirtyKind::FormatMix,
                Value::DateTime("2026-01-15T10:30:00Z".into()),
                &mut r_dt,
            );
            let _ = apply_dirty_op(
                DirtyKind::FormatMix,
                Value::Date("2026-01-15".into()),
                &mut r_d,
            );
            let _ = apply_dirty_op(
                DirtyKind::FormatMix,
                Value::Time("10:30:00".into()),
                &mut r_t,
            );
            assert_eq!(
                apply_dirty_op(
                    DirtyKind::FormatMix,
                    Value::String("plain".into()),
                    &mut r_str
                ),
                Value::String("plain".into())
            );
            assert_eq!(r_dt.1, 1);
            assert_eq!(r_d.1, 1);
            assert_eq!(r_t.1, 1);
            assert_eq!(r_str.1, 1);
        }
    }

    #[test]
    fn test_dirty_precedence_field_over_meta_over_global() {
        let mut doc = DdlDocument::new("prec");

        // Entity 1: _meta @dirty(rate=1.0), but field `clean` opts out with @dirty(rate=0.0)
        let mut e1 = Entity::new("E1");
        e1.meta.push(Decorator::Dirty {
            rate: Some(1.0),
            kinds: vec!["null".into()],
        });
        e1.fields.insert(
            "clean".into(),
            Field::new("clean", TypeExpr::Primitive(PrimitiveType::String(None))).with_decorators(
                vec![Decorator::Dirty {
                    rate: Some(0.0),
                    kinds: vec!["null".into()],
                }],
            ),
        );
        e1.fields.insert(
            "dirty_col".into(),
            Field::new(
                "dirty_col",
                TypeExpr::Primitive(PrimitiveType::String(None)),
            ),
        );
        doc.entities.insert("E1".into(), e1.clone());

        // Entity 2: _meta @dirty(rate=0.0) opts out of global opts.dirty_rate = Some(1.0)
        let mut e2 = Entity::new("E2");
        e2.meta.push(Decorator::Dirty {
            rate: Some(0.0),
            kinds: vec!["null".into()],
        });
        e2.fields.insert(
            "name".into(),
            Field::new("name", TypeExpr::Primitive(PrimitiveType::String(None))),
        );
        doc.entities.insert("E2".into(), e2.clone());

        let mut ctx = GenerationContext::new(
            &doc,
            "en-US".into(),
            None,
            None,
            Arc::new(FixedClock::default()),
            Arc::new(NoopWarningSink),
        );
        let opts = GenerateOptions {
            dirty_rate: Some(1.0),
            dirty_kinds: vec!["null".into()],
            ..Default::default()
        };
        let rng = SeededRng::new(1);

        let mut rows1 = vec![{
            let mut r = IndexMap::new();
            r.insert("clean".into(), Value::String("keep".into()));
            r.insert("dirty_col".into(), Value::String("corrupt".into()));
            r
        }];
        assert!(apply_dirty(&e1, &mut rows1, &rng, &opts, &mut ctx));
        assert_eq!(rows1[0]["clean"], Value::String("keep".into()));
        assert_eq!(rows1[0]["dirty_col"], Value::Null);

        let mut rows2 = vec![{
            let mut r = IndexMap::new();
            r.insert("name".into(), Value::String("untouched".into()));
            r
        }];
        assert!(
            !apply_dirty(&e2, &mut rows2, &rng, &opts, &mut ctx),
            "_meta @dirty(rate=0) must override global dirty_rate=1.0 and return None plan"
        );
        assert_eq!(rows2[0]["name"], Value::String("untouched".into()));
    }
}
