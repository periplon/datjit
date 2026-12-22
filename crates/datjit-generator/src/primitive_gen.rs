//! Deterministic primitive value generators (including exact `Decimal` and bounded `json`/`object`).

use chrono::{DateTime, Duration, Utc};
use rand::Rng;
use rust_decimal::{Decimal, RoundingStrategy};

use datjit_core::types::PrimitiveType;
use datjit_core::value::Value;

use crate::interval::default_ints;
use crate::rng::random_uuid_v4;

const WORDS: &[&str] = &[
    "account",
    "action",
    "admin",
    "alert",
    "alpha",
    "analytics",
    "app",
    "archive",
    "asset",
    "audit",
    "auto",
    "backup",
    "batch",
    "beta",
    "billing",
    "build",
    "cache",
    "channel",
    "check",
    "client",
    "cloud",
    "cluster",
    "config",
    "content",
    "core",
    "custom",
    "daily",
    "dashboard",
    "data",
    "debug",
    "default",
    "deploy",
    "design",
    "device",
    "display",
    "domain",
    "draft",
    "driver",
    "edge",
    "email",
    "engine",
    "entry",
    "error",
    "event",
    "export",
    "feature",
    "field",
    "file",
    "filter",
    "final",
    "first",
    "fix",
    "flow",
    "form",
    "gateway",
    "global",
    "group",
    "handler",
    "health",
    "host",
    "import",
    "index",
    "initial",
    "input",
    "install",
    "internal",
    "item",
    "job",
    "key",
    "label",
    "launch",
    "layer",
    "legacy",
    "level",
    "limit",
    "link",
    "list",
    "load",
    "local",
    "log",
    "main",
    "manage",
    "manual",
    "market",
    "master",
    "match",
    "media",
    "merge",
    "metric",
    "migrate",
    "mobile",
    "model",
    "module",
    "monitor",
    "network",
    "node",
    "note",
    "notify",
    "object",
    "online",
    "open",
    "option",
    "order",
    "output",
    "package",
    "panel",
    "parser",
    "patch",
    "path",
    "payment",
    "plan",
    "platform",
    "plugin",
    "policy",
    "portal",
    "preview",
    "primary",
    "process",
    "product",
    "profile",
    "project",
    "proxy",
    "public",
    "query",
    "queue",
    "quota",
    "record",
    "region",
    "release",
    "remote",
    "render",
    "report",
    "request",
    "reset",
    "resource",
    "review",
    "role",
    "route",
    "rule",
    "runtime",
    "sample",
    "schema",
    "scope",
    "script",
    "search",
    "secure",
    "server",
    "service",
    "session",
    "setup",
    "share",
    "signal",
    "simple",
    "single",
    "snapshot",
    "source",
    "stage",
    "standard",
    "start",
    "state",
    "static",
    "status",
    "step",
    "storage",
    "stream",
    "style",
    "submit",
    "support",
    "sync",
    "system",
    "table",
    "target",
    "task",
    "team",
    "template",
    "tenant",
    "test",
    "theme",
    "token",
    "tool",
    "trace",
    "track",
    "transfer",
    "trigger",
    "unit",
    "update",
    "upload",
    "user",
    "value",
    "vendor",
    "verify",
    "version",
    "view",
    "volume",
    "widget",
    "worker",
    "zone",
];

/// Generate a readable string of words up to `max_len` characters.
fn generate_readable_string(max_len: usize, rng: &mut impl Rng) -> String {
    if max_len == 0 {
        return String::new();
    }
    let mut result = String::new();
    let first = pick_word_fitting(max_len, rng);
    let mut capitalized = String::with_capacity(first.len());
    for (i, c) in first.chars().enumerate() {
        if i == 0 {
            capitalized.extend(c.to_uppercase());
        } else {
            capitalized.push(c);
        }
    }
    result.push_str(&capitalized);

    loop {
        let word = WORDS[rng.gen_range(0..WORDS.len())];
        if result.len() + 1 + word.len() > max_len {
            break;
        }
        result.push(' ');
        result.push_str(word);
    }
    result
}

/// Pick a word that fits within `max_len`, truncating safely if necessary.
fn pick_word_fitting(max_len: usize, rng: &mut impl Rng) -> String {
    let word = WORDS[rng.gen_range(0..WORDS.len())];
    if word.chars().count() <= max_len {
        word.to_string()
    } else {
        word.chars().take(max_len).collect()
    }
}

/// Readable text of exactly `len` characters.
pub(crate) fn generate_text(len: usize, rng: &mut impl Rng) -> String {
    let text = extend_with_words(String::new(), len, rng);
    let mut chars = text.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// Append words to `text` until it has `len` characters.
pub(crate) fn extend_with_words(mut text: String, len: usize, rng: &mut impl Rng) -> String {
    let mut missing = len.saturating_sub(text.chars().count());
    while missing > 0 {
        // A separator needs a letter after it, or the text would end in a space.
        if !text.is_empty() && missing > 1 {
            text.push(' ');
            missing -= 1;
        }
        let word = pick_word_leaving_room(missing, rng);
        text.push_str(&word);
        missing -= word.len();
    }
    text
}

/// Pick a word that fills `space` exactly or leaves room for a separator and another
/// word; a cut word only when `space` is too short for any.
fn pick_word_leaving_room(space: usize, rng: &mut impl Rng) -> String {
    const SHORTEST_WORD: usize = 3;
    let fitting: Vec<&str> = WORDS
        .iter()
        .copied()
        .filter(|w| w.len() == space || w.len() + 1 + SHORTEST_WORD <= space)
        .collect();
    if fitting.is_empty() {
        return pick_word_fitting(space, rng);
    }
    fitting[rng.gen_range(0..fitting.len())].to_string()
}

/// Round/rescale `d` half away from zero to exact scale `scale` (clamped to `Decimal`'s
/// max 28).
pub fn to_exact_scale(d: Decimal, scale: u32) -> Decimal {
    let target = scale.min(28);
    let rounded = d.round_dp_with_strategy(target, RoundingStrategy::MidpointAwayFromZero);
    pad_exact_scale(rounded, target)
}

fn pad_exact_scale(mut rounded: Decimal, target: u32) -> Decimal {
    if rounded.scale() < target {
        let diff = target - rounded.scale();
        if let Some(factor) = 10i128.checked_pow(diff) {
            if let Some(scaled_mantissa) = rounded.mantissa().checked_mul(factor) {
                if let Ok(exact) = Decimal::try_from_i128_with_scale(scaled_mantissa, target) {
                    rounded = exact;
                }
            }
        }
    }
    rounded
}

/// Generate a bounded, seeded random JSON value for `json`/`object` primitives.
///
/// `depth` caps nesting (top-level call passes `depth = 2`); at `depth == 0`
/// only scalar leaves are emitted. Object keys are emitted in deterministic
/// order `k0..k{n-1}` with `1..=4` keys or array elements.
pub fn generate_random_json(rng: &mut impl Rng, depth: usize) -> Value {
    if depth == 0 {
        return random_json_leaf(rng);
    }
    match rng.gen_range(0..4) {
        0 => {
            let n = rng.gen_range(1..=4);
            let mut pairs = Vec::with_capacity(n);
            for i in 0..n {
                pairs.push((format!("k{i}"), generate_random_json(rng, depth - 1)));
            }
            Value::Map(pairs)
        }
        1 => {
            let n = rng.gen_range(1..=4);
            let mut items = Vec::with_capacity(n);
            for _ in 0..n {
                items.push(generate_random_json(rng, depth - 1));
            }
            Value::List(items)
        }
        _ => random_json_leaf(rng),
    }
}

fn random_json_leaf(rng: &mut impl Rng) -> Value {
    match rng.gen_range(0..5) {
        0 => Value::Int(rng.gen_range(0..1000)),
        1 => Value::String(format!("v{}", rng.gen_range(0..1000))),
        2 => Value::Bool(rng.gen_bool(0.5)),
        3 => Value::Float(rng.gen::<f64>()),
        _ => Value::Null,
    }
}

/// Generate a default value for a primitive type anchored at reference time `now`.
pub fn generate_primitive_at(
    prim: &PrimitiveType,
    now: DateTime<Utc>,
    rng: &mut impl Rng,
) -> Value {
    match prim {
        PrimitiveType::String(max_len) => {
            let max = max_len.unwrap_or(30).min(200);
            Value::String(generate_readable_string(max, rng))
        }

        PrimitiveType::Int(bits) => {
            let (lo, hi) = default_ints(*bits);
            Value::Int(rng.gen_range(lo..=hi))
        }

        PrimitiveType::Float(bits) => {
            let val = match bits {
                Some(32) => rng.gen_range(-1000.0f64..1000.0),
                _ => rng.gen_range(-1_000_000.0f64..1_000_000.0),
            };
            Value::Float((val * 100.0).round() / 100.0)
        }

        PrimitiveType::Decimal(precision, scale) => {
            let prec = u32::from((*precision).max(1)).min(28);
            let sc = u32::from(*scale).min(prec);
            let max_scaled = 10i128.checked_pow(prec).unwrap_or(10_000_000_000);
            let mantissa = rng.gen_range(0..max_scaled);
            let dec = Decimal::try_from_i128_with_scale(mantissa, sc)
                .unwrap_or_else(|_| to_exact_scale(Decimal::ZERO, sc));
            Value::Decimal(dec)
        }

        PrimitiveType::Bool => Value::Bool(rng.gen_bool(0.5)),

        PrimitiveType::DateTime => {
            let start = now - Duration::days(3650);
            let end = now + Duration::days(365);
            let span_secs = (end - start).num_seconds().max(1);
            let offset = rng.gen_range(0..span_secs);
            let dt = start + Duration::seconds(offset);
            Value::DateTime(dt.format("%Y-%m-%dT%H:%M:%S").to_string())
        }

        PrimitiveType::Date => {
            let start = now.date_naive() - Duration::days(3650);
            let days = rng.gen_range(0..4015);
            let date = start + Duration::days(days);
            Value::Date(date.format("%Y-%m-%d").to_string())
        }

        PrimitiveType::Time => {
            let h = rng.gen_range(0u32..24);
            let m = rng.gen_range(0u32..60);
            let s = rng.gen_range(0u32..60);
            Value::Time(format!("{h:02}:{m:02}:{s:02}"))
        }

        PrimitiveType::Duration => {
            let hours = rng.gen_range(0..72);
            let minutes = rng.gen_range(0..60);
            Value::Duration(format!("PT{hours}H{minutes}M"))
        }

        PrimitiveType::Uuid => Value::Uuid(random_uuid_v4(rng).to_string()),

        PrimitiveType::Bytes(max_len) => {
            let len = max_len.unwrap_or(16).min(256);
            let bytes: Vec<u8> = (0..len).map(|_| rng.gen()).collect();
            Value::Bytes(bytes)
        }

        PrimitiveType::Null => Value::Null,

        PrimitiveType::Any => match rng.gen_range(0..3) {
            0 => Value::Int(rng.gen_range(0..1000)),
            1 => Value::String(format!("val_{}", rng.gen_range(0..1000))),
            _ => Value::Bool(rng.gen_bool(0.5)),
        },

        // A bare `null` would read as a missing value.
        PrimitiveType::Json => match generate_random_json(rng, 2) {
            Value::Null => Value::Map(vec![("k0".into(), Value::Null)]),
            json => json,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::SeededRng;
    use datjit_core::ports::{Clock, FixedClock};

    fn now() -> DateTime<Utc> {
        FixedClock::default().now()
    }

    fn rng() -> SeededRng {
        SeededRng::new(42)
    }

    #[test]
    fn test_string_gen() {
        let val = generate_primitive_at(&PrimitiveType::String(Some(5)), now(), &mut rng());
        match val {
            Value::String(s) => assert!(s.len() <= 5),
            _ => panic!("expected String"),
        }
    }

    #[test]
    fn test_int_float_bool_null_gen() {
        assert!(matches!(
            generate_primitive_at(&PrimitiveType::Int(None), now(), &mut rng()),
            Value::Int(_)
        ));
        assert!(matches!(
            generate_primitive_at(&PrimitiveType::Float(None), now(), &mut rng()),
            Value::Float(_)
        ));
        assert!(matches!(
            generate_primitive_at(&PrimitiveType::Bool, now(), &mut rng()),
            Value::Bool(_)
        ));
        assert!(generate_primitive_at(&PrimitiveType::Null, now(), &mut rng()).is_null());
    }

    #[test]
    fn test_uuid_seeded_deterministic() {
        let v1 = generate_primitive_at(&PrimitiveType::Uuid, now(), &mut rng());
        let v2 = generate_primitive_at(&PrimitiveType::Uuid, now(), &mut rng());
        assert_eq!(v1, v2);
        match v1 {
            Value::Uuid(s) => assert_eq!(s.len(), 36),
            _ => panic!("expected Uuid"),
        }
    }

    #[test]
    fn test_date_datetime_time_gen() {
        let d = generate_primitive_at(&PrimitiveType::Date, now(), &mut rng());
        assert!(matches!(d, Value::Date(s) if s.contains('-')));
        let dt = generate_primitive_at(&PrimitiveType::DateTime, now(), &mut rng());
        assert!(matches!(dt, Value::DateTime(s) if s.contains('T')));
        let t = generate_primitive_at(&PrimitiveType::Time, now(), &mut rng());
        assert!(matches!(t, Value::Time(s) if s.len() == 8));
    }

    #[test]
    fn test_decimal_exact_scale() {
        let mut r = rng();
        for _ in 0..20 {
            let val = generate_primitive_at(&PrimitiveType::Decimal(10, 2), now(), &mut r);
            match val {
                Value::Decimal(d) => {
                    assert_eq!(d.scale(), 2, "decimal should have exact scale 2: {d}");
                    assert!(d >= Decimal::ZERO);
                }
                other => panic!("expected Value::Decimal, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_random_json_bounded_and_deterministic() {
        fn max_depth(v: &Value) -> usize {
            match v {
                Value::Map(pairs) => {
                    assert!((1..=4).contains(&pairs.len()));
                    for (i, (k, _)) in pairs.iter().enumerate() {
                        assert_eq!(k, &format!("k{i}"));
                    }
                    1 + pairs
                        .iter()
                        .map(|(_, val)| max_depth(val))
                        .max()
                        .unwrap_or(0)
                }
                Value::List(items) => {
                    assert!((1..=4).contains(&items.len()));
                    1 + items.iter().map(max_depth).max().unwrap_or(0)
                }
                _ => 0,
            }
        }

        let mut r1 = rng();
        let mut r2 = rng();
        for _ in 0..50 {
            let v1 = generate_primitive_at(&PrimitiveType::Json, now(), &mut r1);
            let v2 = generate_primitive_at(&PrimitiveType::Json, now(), &mut r2);
            assert_eq!(v1, v2);
            assert!(max_depth(&v1) <= 2);
        }
    }

    #[test]
    fn test_string_generates_readable_words() {
        let val = generate_primitive_at(&PrimitiveType::String(Some(60)), now(), &mut rng());
        match val {
            Value::String(s) => {
                assert!(s.chars().all(|c| c.is_alphabetic() || c == ' '));
                assert!(s.contains(' '));
            }
            _ => panic!("expected String"),
        }
    }
}
