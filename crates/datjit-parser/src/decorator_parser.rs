use indexmap::IndexMap;

use datjit_core::arguments::{is_time_literal, relative_offset_secs};
use datjit_core::error::DatjitError;
use datjit_core::expr;
use datjit_core::model::decorator::*;

use crate::type_parser::{split_top_level, strip_quotes, unquote};

/// Split a field definition string into the type portion and decorator tokens.
///
/// Quote-aware (`"..."` / `'...'` with `\` escapes) and bracket-aware (`()`, `[]`, `{}`).
/// Unbalanced brackets, unterminated strings and text after the first decorator that is not
/// itself a decorator are parse errors.
pub fn split_type_and_decorators_checked(
    input: &str,
) -> Result<(String, Vec<String>), DatjitError> {
    let input = input.trim();
    if input.is_empty() {
        return Ok((String::new(), Vec::new()));
    }

    let mut type_part = String::new();
    let mut decorators = Vec::new();
    let mut current_decorator = String::new();
    let mut in_decorator = false;
    let mut depth = 0i32;
    let mut in_quote: Option<char> = None;
    let mut escaped = false;

    for ch in input.chars() {
        let is_stray = !in_decorator && !decorators.is_empty() && ch != '@';
        if is_stray && !ch.is_whitespace() {
            return Err(DatjitError::parse(
                "decorator",
                format!("unexpected text after a decorator in {input:?}"),
            ));
        }
        if let Some(q) = in_quote {
            if in_decorator {
                current_decorator.push(ch);
            } else {
                type_part.push(ch);
            }
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_quote = None;
            }
            continue;
        }

        match ch {
            '"' | '\'' => {
                in_quote = Some(ch);
                if in_decorator {
                    current_decorator.push(ch);
                } else {
                    type_part.push(ch);
                }
            }
            '@' if depth == 0 => {
                if in_decorator && !current_decorator.trim().is_empty() {
                    decorators.push(current_decorator.trim().to_string());
                }
                current_decorator = String::from("@");
                in_decorator = true;
            }
            '(' | '[' | '{' => {
                depth += 1;
                if in_decorator {
                    current_decorator.push(ch);
                } else {
                    type_part.push(ch);
                }
            }
            ')' | ']' | '}' => {
                depth -= 1;
                if depth < 0 {
                    return Err(DatjitError::parse(
                        "decorator",
                        format!("unbalanced brackets in {input:?}"),
                    ));
                }
                if in_decorator {
                    current_decorator.push(ch);
                } else {
                    type_part.push(ch);
                }
            }
            c if c.is_ascii_whitespace()
                && in_decorator
                && depth == 0
                && current_decorator.len() > 1 =>
            {
                decorators.push(current_decorator.trim().to_string());
                current_decorator.clear();
                in_decorator = false;
            }
            _ => {
                if in_decorator {
                    current_decorator.push(ch);
                } else {
                    type_part.push(ch);
                }
            }
        }
    }

    if in_quote.is_some() {
        return Err(DatjitError::parse(
            "decorator",
            format!("unterminated string in {input:?}"),
        ));
    }
    if depth != 0 {
        return Err(DatjitError::parse(
            "decorator",
            format!("unbalanced brackets in {input:?}"),
        ));
    }

    if in_decorator && !current_decorator.trim().is_empty() {
        decorators.push(current_decorator.trim().to_string());
    }

    Ok((type_part.trim().to_string(), decorators))
}

/// Parse a single decorator string like `@range(1..5000)` into a [`Decorator`].
///
/// A known decorator with missing, surplus or malformed arguments is an error; an unknown
/// one becomes [`Decorator::Custom`] and is reported by `lint_document`.
pub fn parse_decorator(input: &str) -> Result<Decorator, DatjitError> {
    let input = input.trim();
    let Some(rest) = input.strip_prefix('@') else {
        return Err(error(format!("expected '@', got: {input}")));
    };
    let (name, args) = match rest.split_once('(') {
        None => (rest.trim(), None),
        Some((name, args)) => match args.strip_suffix(')') {
            Some(args) => (name.trim(), Some(args)),
            None => return Err(error(format!("unclosed decorator arguments: @{rest}"))),
        },
    };
    if name.is_empty() {
        return Err(error("empty decorator name"));
    }

    if let Some(decorator) = parse_flag(name) {
        return match args {
            None => Ok(decorator),
            Some(_) => Err(error(format!("@{name} takes no arguments"))),
        };
    }
    match name {
        "compute" | "default_chain" => {
            return Err(error(format!(
                "@{name} is not a decorator: use the mapping form of the field with a '{name}:' key"
            )));
        }
        "probability" => {
            return Err(error(
                "@probability is a rule modifier, not a field decorator",
            ));
        }
        _ => {}
    }
    match args {
        Some(args) => parse_with_args(name, args),
        None => match name {
            "dirty" => Ok(Decorator::Dirty {
                rate: None,
                kinds: Vec::new(),
            }),
            "render" => parse_with_args(name, "text"),
            "coverage" => parse_with_args(name, "all"),
            "profile" => parse_with_args(name, "realistic"),
            _ if DECORATORS_WITH_ARGS.contains(&name) => {
                Err(error(format!("@{name} requires arguments")))
            }
            _ => Ok(Decorator::Custom {
                name: name.to_string(),
                raw_args: Vec::new(),
            }),
        },
    }
}

fn error(message: impl Into<String>) -> DatjitError {
    DatjitError::parse("decorator", message)
}

/// Checks compare the decorators of a field with each other, so their number is limited.
const MAX_DECORATORS: usize = 64;

const DECORATORS_WITH_ARGS: &[&str] = &[
    "range",
    "min",
    "max",
    "emin",
    "emax",
    "multiple_of",
    "len",
    "pattern",
    "values",
    "default",
    "dist",
    "null_rate",
    "count",
    "from",
    "after",
    "before",
    "within",
    "correlated",
    "derived",
    "paginated",
    "cacheable",
    "dependent_required",
    "examples",
    "domain",
    "locale",
    "lookup",
    "map",
    "series",
    "walk",
    "chain",
    "llm",
    "llm_values",
];

fn parse_with_args(name: &str, args: &str) -> Result<Decorator, DatjitError> {
    let one = || -> Result<String, DatjitError> { Ok(split_args(name, args, 1, 1)?.remove(0)) };
    let list = || split_args(name, args, 1, usize::MAX);
    let texts =
        || -> Result<Vec<String>, DatjitError> { Ok(list()?.iter().map(|s| unquote(s)).collect()) };
    let mode = |allowed: &str| -> Result<String, DatjitError> {
        let mode = unquote(&one()?);
        if mode == allowed {
            Ok(mode)
        } else {
            Err(error(format!(
                "@{name}({mode}): unknown mode (expected {allowed})"
            )))
        }
    };

    Ok(match name {
        "range" => parse_range(args)?,
        "min" | "emin" => Decorator::Min {
            value: parse_bound_target(&one()?)?,
            exclusive: name == "emin",
        },
        "max" | "emax" => Decorator::Max {
            value: parse_bound_target(&one()?)?,
            exclusive: name == "emax",
        },
        "multiple_of" => Decorator::MultipleOf(parse_number(name, &one()?)?),
        "len" => {
            let (lo, hi) = parse_size_range(name, &one()?)?;
            Decorator::Len(lo, hi)
        }
        "pattern" => {
            if args.trim().is_empty() {
                return Err(error("@pattern requires arguments"));
            }
            Decorator::Pattern(PatternKind::parse(&read_pattern(args))?)
        }
        "values" => Decorator::Values(texts()?),
        "default" => Decorator::Default(parse_literal_value(&one()?)),
        "dist" => Decorator::Dist(parse_distribution(args)?),
        "null_rate" => Decorator::NullRate(parse_number(name, &one()?)?),
        "count" => {
            let arg = one()?;
            let (lo, hi) = parse_size_range(name, &arg)?;
            Decorator::Count(if arg.contains("..") {
                CountSpec::Range(lo, hi)
            } else {
                CountSpec::Exact(lo)
            })
        }
        "from" => Decorator::From(list()?),
        "after" => parse_date_rel(name, args)?,
        "before" => parse_date_rel(name, args)?,
        "within" => {
            let parts = split_args(name, args, 2, 2)?;
            Decorator::Within(
                DurationLiteral {
                    value: unquote(&parts[0]),
                },
                FieldPath::parse(&parts[1]),
            )
        }
        "correlated" => {
            let mut parts = split_args(name, args, 2, 2)?;
            let coefficient = parts.remove(1);
            let r = match split_kv(&coefficient) {
                Some(("r", value)) => value,
                Some(_) => return Err(error("@correlated requires (field, r=value)")),
                None => coefficient.as_str(),
            };
            Decorator::Correlated(parts.remove(0), parse_number(name, r)?)
        }
        "derived" => Decorator::Derived(expr::parse_expr(args.trim())?),
        "paginated" => Decorator::Paginated(parse_integer(name, &one()?)?),
        "cacheable" => Decorator::Cacheable(parse_integer(name, &one()?)?),
        "dependent_required" => Decorator::DependentRequired(list()?),
        "examples" => Decorator::Examples(texts()?),
        "domain" => Decorator::Domain(unquote(&one()?)),
        "locale" => Decorator::Locale(unquote(&one()?)),
        "render" => Decorator::Render {
            mode: mode("text")?,
        },
        "coverage" => Decorator::Coverage { mode: mode("all")? },
        "profile" => Decorator::Profile(mode("realistic")?),
        "lookup" => {
            let mut parts = split_args(name, args, 2, 2)?;
            Decorator::Lookup {
                take_field: parts.remove(1),
                ref_field: parts.remove(0),
            }
        }
        "map" => parse_map(args)?,
        "series" => parse_series(args)?,
        "walk" => parse_walk(args)?,
        "chain" => parse_chain(args)?,
        "dirty" => parse_dirty(args)?,
        "llm" => parse_llm(args)?,
        "llm_values" => parse_llm_values(args)?,
        other => Decorator::Custom {
            name: other.to_string(),
            raw_args: split_args(name, args, 0, usize::MAX)?,
        },
    })
}

/// The text of a pattern: `\"` stands for a quote, all other escapes belong to the pattern.
fn read_pattern(args: &str) -> String {
    let mut out = String::with_capacity(args.len());
    let mut chars = strip_quotes(args).chars();
    while let Some(c) = chars.next() {
        match (c, chars.clone().next()) {
            ('\\', Some('"')) => out.extend(chars.next()),
            ('\\', Some(next)) => {
                out.extend([c, next]);
                chars.next();
            }
            _ => out.push(c),
        }
    }
    out
}

/// Split comma-separated arguments and check how many there are. A trailing comma is
/// allowed; any other empty argument is an error.
fn split_args(name: &str, args: &str, min: usize, max: usize) -> Result<Vec<String>, DatjitError> {
    let mut parts: Vec<String> = split_top_level(args, ',')?
        .iter()
        .map(|part| part.trim().to_string())
        .collect();
    if parts.last().is_some_and(String::is_empty) {
        parts.pop();
    }
    if parts.iter().any(String::is_empty) {
        return Err(error(format!("@{name} has an empty argument")));
    }
    if parts.is_empty() && min > 0 {
        return Err(error(format!("@{name} requires arguments")));
    }
    if parts.len() < min || parts.len() > max {
        let expected = if parts.len() < min { min } else { max };
        return Err(error(format!(
            "@{name} takes {}{expected} argument(s), got {}",
            match (min == max, parts.len() < min) {
                (true, _) => "",
                (false, true) => "at least ",
                (false, false) => "at most ",
            },
            parts.len()
        )));
    }
    Ok(parts)
}

fn parse_number(name: &str, text: &str) -> Result<f64, DatjitError> {
    unquote(text)
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite())
        .ok_or_else(|| error(format!("@{name}: {text} is not a number")))
}

fn parse_integer<T: std::str::FromStr>(name: &str, text: &str) -> Result<T, DatjitError> {
    text.trim()
        .parse()
        .map_err(|_| error(format!("@{name}: {text} is not a non-negative integer")))
}

/// Parse `n`, `lo..hi`, `lo<..hi`, `lo..<hi` or `lo<..<hi` into inclusive bounds.
fn parse_size_range(name: &str, text: &str) -> Result<(usize, usize), DatjitError> {
    if !text.contains("..") {
        let n = parse_integer(name, text)?;
        return Ok((n, n));
    }
    let (lo, hi, lo_exclusive, hi_exclusive) = split_range(text)?;
    let lo: usize = parse_integer(name, &lo)?;
    let hi: usize = parse_integer(name, &hi)?;
    let bounds = (
        lo.checked_add(usize::from(lo_exclusive)),
        hi.checked_sub(usize::from(hi_exclusive)),
    );
    match bounds {
        (Some(lo), Some(hi)) if lo <= hi => Ok((lo, hi)),
        _ => Err(error(format!("@{name}({text}) is an empty range"))),
    }
}

/// Decorators that never take arguments.
fn parse_flag(name: &str) -> Option<Decorator> {
    Some(match name {
        "auto" => Decorator::Auto,
        "unique" => Decorator::Unique,
        "primary" => Decorator::Primary,
        "id" => Decorator::Id,
        "index" => Decorator::Index,
        "immutable" => Decorator::Immutable,
        "internal" => Decorator::Internal,
        "not_empty" => Decorator::NotEmpty,
        "optional" => Decorator::Optional,
        "readonly" => Decorator::Readonly,
        "no_delete" => Decorator::NoDelete,
        "soft_delete" => Decorator::SoftDelete,
        "sortable" => Decorator::Sortable,
        "filterable" => Decorator::Filterable,
        "searchable" => Decorator::Searchable,
        "hidden" => Decorator::Hidden,
        "sensitive" => Decorator::Sensitive,
        "cascade" => Decorator::Cascade,
        "restrict" => Decorator::Restrict,
        "set_null" => Decorator::SetNull,
        "eager" => Decorator::Eager,
        "lazy" => Decorator::Lazy,
        "unique_items" => Decorator::UniqueItems,
        "deprecated" => Decorator::Deprecated,
        "write_only" => Decorator::WriteOnly,
        "timestamps" => Decorator::Timestamps,
        "versioned" => Decorator::Versioned,
        _ => return None,
    })
}

/// Parse decorators from a list of strings.
pub fn parse_decorators(inputs: &[String]) -> Result<Vec<Decorator>, DatjitError> {
    if inputs.len() > MAX_DECORATORS {
        return Err(error(format!(
            "more than {MAX_DECORATORS} decorators in one place"
        )));
    }
    inputs.iter().map(|s| parse_decorator(s)).collect()
}

/// Parse the decorators of a field that holds text: a `@default` keeps its spelling, so
/// that `02134`, `1.50` and `true` are not read as numbers or booleans.
pub(crate) fn parse_text_field_decorators(
    inputs: &[String],
) -> Result<Vec<Decorator>, DatjitError> {
    let mut decorators = parse_decorators(inputs)?;
    for (input, decorator) in inputs.iter().zip(&mut decorators) {
        let Decorator::Default(value) = decorator else {
            continue;
        };
        let argument = input
            .split_once('(')
            .and_then(|(_, rest)| rest.trim_end().strip_suffix(')'))
            .unwrap_or_default();
        if *value != LiteralValue::Null {
            *value = LiteralValue::String(unquote(&split_args("default", argument, 1, 1)?[0]));
        }
    }
    Ok(decorators)
}

fn parse_date_rel(name: &str, args: &str) -> Result<Decorator, DatjitError> {
    let parts = split_args(name, args, 1, 2)?;
    let target = FieldPath::parse(&parts[0]);
    let days = |text: &str| -> Result<i64, DatjitError> {
        text.trim()
            .parse()
            .map_err(|_| error(format!("@{name}: {text} is not a number of days")))
    };
    let day_range = match parts.get(1) {
        None => None,
        Some(range) => Some(match range.split_once("..") {
            Some((lo, hi)) => (days(lo)?, days(hi)?),
            None => (days(range)?, days(range)?),
        }),
    };
    Ok(if name == "after" {
        Decorator::After { target, day_range }
    } else {
        Decorator::Before { target, day_range }
    })
}

fn parse_map(args_str: &str) -> Result<Decorator, DatjitError> {
    let parts = split_top_level(args_str, ',')?;
    let mut non_empty = parts.iter().map(|s| s.trim()).filter(|s| !s.is_empty());

    let source_field = non_empty
        .next()
        .map(unquote)
        .ok_or_else(|| DatjitError::parse("decorator", "@map requires a source field"))?;

    let mut entries = IndexMap::new();
    let mut default = None;

    for part in non_empty {
        let Some(eq_idx) = find_top_level_equals(part) else {
            return Err(DatjitError::parse(
                "decorator",
                format!("@map entry must be key=value, got: {part}"),
            ));
        };
        let raw_key = part[..eq_idx].trim();
        if eq_idx == 0 || raw_key.is_empty() {
            return Err(DatjitError::parse(
                "decorator",
                format!("@map entry missing key before '=': {part}"),
            ));
        }
        let key = unquote(raw_key);
        let val = unquote(&part[eq_idx + 1..]);
        if key == "default" {
            default = Some(val);
        } else {
            entries.insert(key, val);
        }
    }

    Ok(Decorator::Map {
        source_field,
        entries,
        default,
    })
}

fn parse_series(args_str: &str) -> Result<Decorator, DatjitError> {
    let parts = split_top_level(args_str, ',')?;
    let mut start = String::new();
    let mut interval = String::new();
    let mut jitter = None;

    for part in parts {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((k, v)) = split_kv(trimmed) else {
            return Err(DatjitError::parse(
                "decorator",
                format!("@series expects key=value args, got: {trimmed}"),
            ));
        };
        let val = unquote(v);
        match k {
            "start" => start = val,
            "interval" => interval = val,
            "jitter" => jitter = Some(val),
            other => {
                return Err(DatjitError::parse(
                    "decorator",
                    format!("@series: unknown parameter: {other}"),
                ));
            }
        }
    }

    Ok(Decorator::Series {
        start,
        interval,
        jitter,
    })
}

fn parse_walk(args_str: &str) -> Result<Decorator, DatjitError> {
    let parts = split_top_level(args_str, ',')?;
    let mut start: Option<f64> = None;
    let mut drift: f64 = 0.0;
    let mut volatility: f64 = 1.0;
    let mut min: Option<f64> = None;
    let mut max: Option<f64> = None;

    for part in parts {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((k, v)) = split_kv(trimmed) else {
            return Err(DatjitError::parse(
                "decorator",
                format!("@walk expects key=value args, got: {trimmed}"),
            ));
        };
        let f = parse_number("walk", v)?;
        match k {
            "start" => start = Some(f),
            "drift" => drift = f,
            "volatility" => volatility = f,
            "min" => min = Some(f),
            "max" => max = Some(f),
            other => {
                return Err(DatjitError::parse(
                    "decorator",
                    format!("@walk: unknown parameter: {other}"),
                ));
            }
        }
    }

    let start = start.ok_or_else(|| {
        DatjitError::parse("decorator", "@walk: missing required start= parameter")
    })?;

    Ok(Decorator::Walk {
        start,
        drift,
        volatility,
        min,
        max,
    })
}

fn parse_chain(args_str: &str) -> Result<Decorator, DatjitError> {
    let parts = split_top_level(args_str, ',')?;
    let non_empty: Vec<&str> = parts
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if non_empty.is_empty() {
        return Err(DatjitError::parse(
            "decorator",
            "@chain requires a transition table",
        ));
    }

    let transitions = unquote(non_empty[0]);
    let mut start = None;

    for part in &non_empty[1..] {
        if let Some((k, v)) = split_kv(part) {
            if k == "start" {
                start = Some(unquote(v));
                continue;
            }
        }
        return Err(DatjitError::parse(
            "decorator",
            format!("@chain: unexpected argument: {part}"),
        ));
    }

    Ok(Decorator::Chain { transitions, start })
}

const DIRTY_KINDS: &[&str] = &[
    "typo",
    "case",
    "whitespace",
    "null",
    "format_mix",
    "duplicate",
];

fn parse_dirty(args_str: &str) -> Result<Decorator, DatjitError> {
    let parts = split_top_level(args_str, ',')?;
    let mut rate = None;
    let mut kinds = Vec::new();

    for part in parts {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((k, v)) = split_kv(trimmed) {
            if k == "rate" {
                let r = parse_number("dirty", v)?;
                if !(0.0..=1.0).contains(&r) {
                    return Err(error(format!(
                        "@dirty: rate must be between 0 and 1, got {r}"
                    )));
                }
                rate = Some(r);
                continue;
            }
        }
        let kind = unquote(trimmed);
        if !DIRTY_KINDS.contains(&kind.as_str()) {
            return Err(error(format!(
                "@dirty: unknown kind {kind} (expected {})",
                DIRTY_KINDS.join(", ")
            )));
        }
        kinds.push(kind);
    }

    Ok(Decorator::Dirty { rate, kinds })
}

fn parse_llm(args_str: &str) -> Result<Decorator, DatjitError> {
    let parts = split_top_level(args_str, ',')?;
    let non_empty: Vec<&str> = parts
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if non_empty.is_empty() {
        return Err(DatjitError::parse("decorator", "@llm requires a prompt"));
    }

    let prompt = unquote(non_empty[0]);
    let overrides = parse_llm_overrides(&non_empty[1..])?;
    Ok(Decorator::Llm { prompt, overrides })
}

fn parse_llm_values(args_str: &str) -> Result<Decorator, DatjitError> {
    let parts = split_top_level(args_str, ',')?;
    let non_empty: Vec<&str> = parts
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if non_empty.is_empty() {
        return Err(DatjitError::parse(
            "decorator",
            "@llm_values requires a prompt",
        ));
    }

    // Support:
    //   @llm_values(10, "prompt", ...)
    //   @llm_values("prompt", 20, ...)
    //   @llm_values("prompt", count=10, ...)
    if let Ok(count) = non_empty[0].parse::<usize>() {
        let prompt = non_empty
            .get(1)
            .map(|s| unquote(s))
            .ok_or_else(|| DatjitError::parse("decorator", "@llm_values requires a prompt"))?;
        let overrides = parse_llm_overrides(&non_empty[2..])?;
        Ok(Decorator::LlmValues {
            count,
            prompt,
            overrides,
        })
    } else {
        let prompt = unquote(non_empty[0]);
        let mut count: usize = 10;
        let mut rest = Vec::new();
        let mut start_idx = 1usize;
        if let Some(second) = non_empty.get(1) {
            if let Ok(n) = second.parse::<usize>() {
                count = n;
                start_idx = 2;
            }
        }
        for &arg in &non_empty[start_idx..] {
            if let Some(("count", v)) = split_kv(arg) {
                count = strip_quotes(v).parse().map_err(|_| {
                    DatjitError::parse("decorator", format!("@llm_values: invalid count: {v}"))
                })?;
            } else {
                rest.push(arg);
            }
        }
        let overrides = parse_llm_overrides(&rest)?;
        Ok(Decorator::LlmValues {
            count,
            prompt,
            overrides,
        })
    }
}

fn parse_llm_overrides(args: &[&str]) -> Result<LlmOverrides, DatjitError> {
    let mut overrides = LlmOverrides::default();
    for &arg in args {
        match split_kv(arg) {
            Some(("model", v)) => overrides.model = Some(unquote(v)),
            Some(("temperature", v)) => {
                overrides.temperature = Some(parse_number("llm temperature", v)?);
            }
            Some(("max_tokens", v)) => {
                overrides.max_tokens = Some(parse_integer("llm max_tokens", &unquote(v))?);
            }
            _ => {
                return Err(error(format!(
                    "unexpected LLM argument {arg} (expected model, temperature or max_tokens)"
                )));
            }
        }
    }
    Ok(overrides)
}

fn parse_range(args: &str) -> Result<Decorator, DatjitError> {
    let (lo_str, hi_str, lo_exclusive, hi_exclusive) = split_range(args)?;
    let lo = parse_range_value(&lo_str)?;
    let hi = parse_range_value(&hi_str)?;
    Ok(Decorator::Range {
        lo,
        hi,
        lo_exclusive,
        hi_exclusive,
    })
}

/// Split a range into its bounds and whether each one is exclusive.
fn split_range(input: &str) -> Result<(String, String, bool, bool), DatjitError> {
    let (lo_exclusive, hi_exclusive, split_pos) = if let Some(pos) = input.find("<..<") {
        (true, true, pos)
    } else if let Some(pos) = input.find("<..") {
        (true, false, pos)
    } else if let Some(pos) = input.find("..<") {
        (false, true, pos)
    } else if let Some(pos) = input.find("..") {
        (false, false, pos)
    } else {
        return Err(DatjitError::parse(
            "decorator",
            format!("expected range with '..' separator, got: {input}"),
        ));
    };

    let lo_str = input[..split_pos].trim().to_string();
    let sep_len = if lo_exclusive && hi_exclusive {
        4
    } else if lo_exclusive || hi_exclusive {
        3
    } else {
        2
    };
    let hi_str = input[split_pos + sep_len..].trim().to_string();

    Ok((lo_str, hi_str, lo_exclusive, hi_exclusive))
}

fn parse_bound_target(text: &str) -> Result<BoundTarget, DatjitError> {
    match parse_range_value(text) {
        Ok(value) => Ok(BoundTarget::Literal(value)),
        Err(_) if is_ident(text) => Ok(BoundTarget::Field(text.to_string())),
        Err(e) => Err(e),
    }
}

fn parse_range_value(text: &str) -> Result<RangeValue, DatjitError> {
    let value = unquote(text);
    if value == "now" {
        return Ok(RangeValue::Now);
    }
    if relative_offset_secs(&value).is_some() {
        return Ok(RangeValue::Relative(value));
    }
    if let Ok(n) = value.parse::<i64>() {
        return Ok(RangeValue::Int(n));
    }
    if let Some(n) = value.parse::<f64>().ok().filter(|n| n.is_finite()) {
        return Ok(RangeValue::Float(n));
    }
    if is_time_literal(&value) {
        return Ok(RangeValue::Date(value));
    }
    Err(error(format!(
        "invalid bound {text:?} (expected a number, now, now-30d, YYYY-MM-DD, an ISO 8601 date-time, HH:MM or HH:MM:SS)"
    )))
}

fn parse_literal_value(s: &str) -> LiteralValue {
    let s = s.trim();
    if s == "null" {
        return LiteralValue::Null;
    }
    if s == "true" {
        return LiteralValue::Bool(true);
    }
    if s == "false" {
        return LiteralValue::Bool(false);
    }
    if let Ok(n) = s.parse::<i64>() {
        return LiteralValue::Int(n);
    }
    if let Some(n) = s.parse::<f64>().ok().filter(|n| n.is_finite()) {
        return LiteralValue::Float(n);
    }
    LiteralValue::String(unquote(s))
}

fn parse_distribution(args: &str) -> Result<Distribution, DatjitError> {
    let parts = split_args("dist", args, 1, usize::MAX)?;

    // Categorical percentages: @dist(70, 25, 5)
    if let Ok(weights) = parts.iter().map(|p| parse_number("dist", p)).collect() {
        return Ok(Distribution::Categorical(weights));
    }

    let (name, params) = (parts[0].as_str(), &parts[1..]);
    Ok(match name {
        "uniform" => {
            dist_params(name, params, &[])?;
            Distribution::Uniform
        }
        "normal" | "lognormal" => {
            let allowed: &[&[&str]] = &[&["μ", "mu", "mean"], &["σ", "sigma", "sd", "std"]];
            let values = dist_params(name, params, allowed)?;
            let mu = values[0].unwrap_or(0.0);
            let sigma = values[1].unwrap_or(1.0);
            if name == "normal" {
                Distribution::Normal { mu, sigma }
            } else {
                Distribution::LogNormal { mu, sigma }
            }
        }
        "exponential" => Distribution::Exponential {
            lambda: dist_params(name, params, &[&["λ", "lambda"]])?[0].unwrap_or(1.0),
        },
        "geometric" => Distribution::Geometric {
            p: dist_params(name, params, &[&["p"]])?[0].unwrap_or(0.5),
        },
        "zipf" => {
            let values = dist_params(name, params, &[&["s"], &["N", "n"]])?;
            let n = match values[1] {
                Some(n) if n < 0.0 || n.fract() != 0.0 => {
                    return Err(error("@dist(zipf): N must be a non-negative integer"));
                }
                n => n.map(|n| n as u64),
            };
            Distribution::Zipf {
                s: values[0].unwrap_or(1.0),
                n,
            }
        }
        "bimodal" => Distribution::Bimodal {
            peaks: parse_peaks(params)?,
        },
        "weighted" => Distribution::Weighted(parse_weights(params)?),
        _ => return Err(error(format!("unknown distribution: {name}"))),
    })
}

/// Read numeric `key=value` parameters; `allowed` lists the spellings of each one.
fn dist_params(
    dist: &str,
    params: &[String],
    allowed: &[&[&str]],
) -> Result<Vec<Option<f64>>, DatjitError> {
    let mut values = vec![None; allowed.len()];
    for param in params {
        let known = split_kv(param).and_then(|(key, value)| {
            let slot = allowed.iter().position(|names| names.contains(&key))?;
            Some((slot, value))
        });
        let Some((slot, value)) = known else {
            return Err(error(format!("@dist({dist}): unexpected argument {param}")));
        };
        if values[slot].replace(parse_number("dist", value)?).is_some() {
            return Err(error(format!("@dist({dist}): {param} is given twice")));
        }
    }
    Ok(values)
}

/// Read `peaks=a,b`, `peaks=(a,b)` or `peaks=[a,b]`; the first form arrives as two arguments.
fn parse_peaks(params: &[String]) -> Result<(f64, f64), DatjitError> {
    if params.is_empty() {
        return Ok((0.0, 1.0));
    }
    let joined = params.join(",");
    let Some(("peaks", list)) = split_kv(&joined) else {
        return Err(error("@dist(bimodal) takes peaks=a,b"));
    };
    let list = list
        .strip_prefix('(')
        .and_then(|l| l.strip_suffix(')'))
        .or_else(|| list.strip_prefix('[').and_then(|l| l.strip_suffix(']')))
        .unwrap_or(list);
    let peaks = split_args("dist", list, 2, 2)?;
    Ok((
        parse_number("dist", &peaks[0])?,
        parse_number("dist", &peaks[1])?,
    ))
}

/// Read `{a: 1, b: 2}` or `a=1, b=2`, with quoted or bare value names.
fn parse_weights(params: &[String]) -> Result<Vec<(String, f64)>, DatjitError> {
    let entries = match params {
        [body] if body.starts_with('{') && body.ends_with('}') => {
            split_args("dist", &body[1..body.len() - 1], 1, usize::MAX)?
        }
        [] => return Err(error("@dist(weighted) requires value: weight pairs")),
        entries => entries.to_vec(),
    };
    entries
        .iter()
        .map(|entry| {
            let at = find_top_level_equals(entry)
                .or_else(|| find_top_level_colon(entry))
                .filter(|&at| at > 0)
                .ok_or_else(|| {
                    error(format!(
                        "@dist(weighted): expected value: weight, got {entry}"
                    ))
                })?;
            Ok((
                unquote(&entry[..at]),
                parse_number("dist", &entry[at + 1..])?,
            ))
        })
        .collect()
}

/// Split an argument of the form `key=val` or `key: val` when the key is identifier-shaped
/// (including Greek letters `μ`, `σ`, `λ`).
fn split_kv(s: &str) -> Option<(&str, &str)> {
    if let Some(eq) = find_top_level_equals(s) {
        let k = s[..eq].trim();
        let v = s[eq + 1..].trim();
        if is_kv_ident(k) {
            return Some((k, v));
        }
    }
    if let Some(colon) = find_top_level_colon(s) {
        let k = s[..colon].trim();
        let v = s[colon + 1..].trim();
        if is_kv_ident(k) {
            return Some((k, v));
        }
    }
    None
}

fn find_top_level_equals(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    let mut in_quote: Option<char> = None;
    let mut escaped = false;

    for (i, ch) in s.char_indices() {
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => in_quote = Some(ch),
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            '=' if depth == 0 => {
                let next_eq = bytes.get(i + 1) == Some(&b'=');
                let prev_cmp = i > 0 && matches!(bytes[i - 1], b'!' | b'<' | b'>' | b'=');
                if !next_eq && !prev_cmp {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn find_top_level_colon(s: &str) -> Option<usize> {
    let mut depth = 0i32;
    let mut in_quote: Option<char> = None;
    let mut escaped = false;

    for (i, ch) in s.char_indices() {
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => in_quote = Some(ch),
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ':' if depth == 0 => {
                // Do not treat URL schemes (`http://...`, `https://...`) as KV colons.
                if s[i + 1..].starts_with("//") {
                    continue;
                }
                return Some(i);
            }
            _ => {}
        }
    }
    None
}

fn is_ident(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .enumerate()
            .all(|(i, c)| c == '_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit()))
}

fn is_kv_ident(s: &str) -> bool {
    !s.is_empty()
        && s.chars().enumerate().all(|(i, c)| {
            c == '_'
                || c.is_ascii_alphabetic()
                || ('\u{0370}'..='\u{03FF}').contains(&c)
                || (i > 0 && c.is_ascii_digit())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_split_type_and_decorators() {
        let (ty, decs) =
            split_type_and_decorators_checked("currency.usd @range(1..5000) @dist(lognormal)")
                .unwrap();
        assert_eq!(ty, "currency.usd");
        assert_eq!(decs, vec!["@range(1..5000)", "@dist(lognormal)"]);
    }

    #[test]
    fn test_split_quote_and_bracket_aware() {
        let (ty, decs) = split_type_and_decorators_checked(
            r#"string @pattern("user@example.com") @default("hello world") @llm("prompt, with commas", temperature: 0.7)"#,
        )
        .unwrap();
        assert_eq!(ty, "string");
        assert_eq!(decs.len(), 3);
        assert_eq!(decs[0], r#"@pattern("user@example.com")"#);
        assert_eq!(decs[1], r#"@default("hello world")"#);
        assert_eq!(decs[2], r#"@llm("prompt, with commas", temperature: 0.7)"#);
    }

    #[test]
    fn test_split_no_decorators() {
        let (ty, decs) = split_type_and_decorators_checked("string").unwrap();
        assert_eq!(ty, "string");
        assert!(decs.is_empty());
    }

    #[test]
    fn test_split_complex() {
        let (ty, decs) =
            split_type_and_decorators_checked("enum(free, pro, enterprise) @dist(70, 25, 5)")
                .unwrap();
        assert_eq!(ty, "enum(free, pro, enterprise)");
        assert_eq!(decs, vec!["@dist(70, 25, 5)"]);
    }

    #[test]
    fn test_simple_and_new_bare_decorators() {
        assert!(matches!(parse_decorator("@auto").unwrap(), Decorator::Auto));
        assert!(matches!(
            parse_decorator("@unique").unwrap(),
            Decorator::Unique
        ));
        assert!(matches!(
            parse_decorator("@primary").unwrap(),
            Decorator::Primary
        ));
        assert!(matches!(parse_decorator("@id").unwrap(), Decorator::Id));
        assert!(matches!(
            parse_decorator("@internal").unwrap(),
            Decorator::Internal
        ));
        assert!(matches!(
            parse_decorator("@optional").unwrap(),
            Decorator::Optional
        ));
        assert!(matches!(
            parse_decorator("@searchable").unwrap(),
            Decorator::Searchable
        ));
        // @strict must NOT map to Readonly
        assert!(matches!(
            parse_decorator("@strict").unwrap(),
            Decorator::Custom { ref name, .. } if name == "strict"
        ));
        // Unknown decorators fall back to Custom
        assert_eq!(
            parse_decorator("@future_flag(foo, bar)").unwrap(),
            Decorator::Custom {
                name: "future_flag".into(),
                raw_args: vec!["foo".into(), "bar".into()],
            }
        );
    }

    #[test]
    fn test_range_and_bounds() {
        assert_eq!(
            parse_decorator("@range(1..5000)").unwrap(),
            Decorator::Range {
                lo: RangeValue::Int(1),
                hi: RangeValue::Int(5000),
                lo_exclusive: false,
                hi_exclusive: false,
            }
        );
        assert_eq!(
            parse_decorator("@range(0<..<100)").unwrap(),
            Decorator::Range {
                lo: RangeValue::Int(0),
                hi: RangeValue::Int(100),
                lo_exclusive: true,
                hi_exclusive: true,
            }
        );
        assert_eq!(
            parse_decorator("@emin(0)").unwrap(),
            Decorator::Min {
                value: BoundTarget::Literal(RangeValue::Int(0)),
                exclusive: true,
            }
        );
        assert_eq!(
            parse_decorator("@min(netamount)").unwrap(),
            Decorator::Min {
                value: BoundTarget::Field("netamount".into()),
                exclusive: false,
            }
        );
        assert_eq!(
            parse_decorator("@emax(max_cap)").unwrap(),
            Decorator::Max {
                value: BoundTarget::Field("max_cap".into()),
                exclusive: true,
            }
        );
    }

    #[test]
    fn test_pattern_regex_quantifiers_are_not_templates() {
        assert_eq!(
            parse_decorator(r#"@pattern("[A-Z]{3}-\d{4}")"#).unwrap(),
            Decorator::Pattern(PatternKind::Regex(r"[A-Z]{3}-\d{4}".into()))
        );
        assert_eq!(
            parse_decorator(r#"@pattern("SKU-{AA}-{0000}")"#).unwrap(),
            Decorator::Pattern(PatternKind::Template("SKU-{AA}-{0000}".into()))
        );
        assert!(parse_decorator(r#"@pattern("[A-Z")"#).is_err());
    }

    #[test]
    fn test_len_exact_and_range() {
        assert_eq!(
            parse_decorator("@len(3..60)").unwrap(),
            Decorator::Len(3, 60)
        );
        assert_eq!(parse_decorator("@len(8)").unwrap(), Decorator::Len(8, 8));
    }

    #[test]
    fn test_after_before_with_day_range() {
        assert_eq!(
            parse_decorator("@after(start_date)").unwrap(),
            Decorator::After {
                target: FieldPath::parse("start_date"),
                day_range: None,
            }
        );
        assert_eq!(
            parse_decorator("@after(creation, 3..60)").unwrap(),
            Decorator::After {
                target: FieldPath::parse("creation"),
                day_range: Some((3, 60)),
            }
        );
        assert_eq!(
            parse_decorator("@before(deadline, 5)").unwrap(),
            Decorator::Before {
                target: FieldPath::parse("deadline"),
                day_range: Some((5, 5)),
            }
        );
    }

    #[test]
    fn test_schema_fidelity_decorators() {
        assert_eq!(
            parse_decorator("@render(text)").unwrap(),
            Decorator::Render {
                mode: "text".into()
            }
        );
        assert_eq!(
            parse_decorator("@lookup(supervisorid, displayname)").unwrap(),
            Decorator::Lookup {
                ref_field: "supervisorid".into(),
                take_field: "displayname".into(),
            }
        );
        assert_eq!(
            parse_decorator("@coverage(all)").unwrap(),
            Decorator::Coverage { mode: "all".into() }
        );
        let map_dec = parse_decorator(
            r#"@map(shorttext, "001"=Electronics, A-1=Hardware, N/A=None, default=General)"#,
        )
        .unwrap();
        match map_dec {
            Decorator::Map {
                source_field,
                entries,
                default,
            } => {
                assert_eq!(source_field, "shorttext");
                assert_eq!(entries.get("001").map(String::as_str), Some("Electronics"));
                assert_eq!(entries.get("A-1").map(String::as_str), Some("Hardware"));
                assert_eq!(entries.get("N/A").map(String::as_str), Some("None"));
                assert_eq!(default.as_deref(), Some("General"));
            }
            other => panic!("expected Map, got {other:?}"),
        }
    }

    #[test]
    fn test_stateful_dirty_profile_llm_decorators() {
        assert_eq!(
            parse_decorator("@series(start=2026-01-01T00:00:00Z, interval=1m, jitter=10s)")
                .unwrap(),
            Decorator::Series {
                start: "2026-01-01T00:00:00Z".into(),
                interval: "1m".into(),
                jitter: Some("10s".into()),
            }
        );
        assert_eq!(
            parse_decorator("@walk(start=100, drift=0.5, volatility=2.5, min=0, max=200)").unwrap(),
            Decorator::Walk {
                start: 100.0,
                drift: 0.5,
                volatility: 2.5,
                min: Some(0.0),
                max: Some(200.0),
            }
        );
        assert_eq!(
            parse_decorator(
                r#"@chain("pending>shipped:0.8, shipped>delivered:1.0", start=pending)"#
            )
            .unwrap(),
            Decorator::Chain {
                transitions: "pending>shipped:0.8, shipped>delivered:1.0".into(),
                start: Some("pending".into()),
            }
        );
        assert_eq!(
            parse_decorator("@dirty(rate=0.3, typo, case, null, duplicate)").unwrap(),
            Decorator::Dirty {
                rate: Some(0.3),
                kinds: vec![
                    "typo".into(),
                    "case".into(),
                    "null".into(),
                    "duplicate".into()
                ],
            }
        );
        assert_eq!(
            parse_decorator("@profile(realistic)").unwrap(),
            Decorator::Profile("realistic".into())
        );
        assert_eq!(
            parse_decorator(
                r#"@llm("Short tagline, max 8 words", temperature: 1.2, model: "llama3")"#
            )
            .unwrap(),
            Decorator::Llm {
                prompt: "Short tagline, max 8 words".into(),
                overrides: LlmOverrides {
                    model: Some("llama3".into()),
                    temperature: Some(1.2),
                    max_tokens: None,
                },
            }
        );
        assert_eq!(
            parse_decorator(r#"@llm_values(15, "Generate job titles", max_tokens: 500)"#).unwrap(),
            Decorator::LlmValues {
                count: 15,
                prompt: "Generate job titles".into(),
                overrides: LlmOverrides {
                    model: None,
                    temperature: None,
                    max_tokens: Some(500),
                },
            }
        );
    }

    #[test]
    fn test_dist_zipf_and_derived_expr() {
        assert_eq!(
            parse_decorator("@dist(zipf, s=1.5, N=100)").unwrap(),
            Decorator::Dist(Distribution::Zipf {
                s: 1.5,
                n: Some(100),
            })
        );
        let derived = parse_decorator("@derived(base_price * tax_rate)").unwrap();
        assert!(matches!(
            derived,
            Decorator::Derived(Expression::BinaryOp {
                op: BinaryOp::Mul,
                ..
            })
        ));
    }

    #[test]
    fn test_url_vs_kv_colon() {
        assert_eq!(split_kv("http://localhost:11434"), None);
        assert_eq!(split_kv("https://example.com/v1"), None);
        assert_eq!(
            split_kv("endpoint: http://localhost:11434"),
            Some(("endpoint", "http://localhost:11434"))
        );
    }

    #[test]
    fn test_bare_render_and_llm_values_positional_and_map_empty_key() {
        // Bare @render defaults to mode = "text"
        assert_eq!(
            parse_decorator("@render").unwrap(),
            Decorator::Render {
                mode: "text".into()
            }
        );

        // @llm_values("prompt", 20)
        assert_eq!(
            parse_decorator(r#"@llm_values("Generate tags", 20, temperature: 0.8)"#).unwrap(),
            Decorator::LlmValues {
                count: 20,
                prompt: "Generate tags".into(),
                overrides: LlmOverrides {
                    model: None,
                    temperature: Some(0.8),
                    max_tokens: None,
                },
            }
        );

        // @map rejects empty unquoted key `=val`, allows quoted empty key `""=val`
        assert!(parse_decorator("@map(code, =Empty)").is_err());
        let ok_map = parse_decorator(r#"@map(code, ""=Empty, A=Alpha)"#).unwrap();
        match ok_map {
            Decorator::Map { entries, .. } => {
                assert_eq!(entries.get("").map(String::as_str), Some("Empty"));
                assert_eq!(entries.get("A").map(String::as_str), Some("Alpha"));
            }
            other => panic!("expected Map, got {other:?}"),
        }

        // Empty bound target and non-finite float
        assert!(parse_decorator("@min()").is_err());
        assert_eq!(
            parse_decorator("@min(NaN)").unwrap(),
            Decorator::Min {
                value: BoundTarget::Field("NaN".into()),
                exclusive: false,
            }
        );
    }

    #[test]
    fn test_split_unbalanced_brackets_and_unterminated_strings() {
        assert!(split_type_and_decorators_checked("string @range(1..10").is_err());
        assert!(split_type_and_decorators_checked("string @range(1..10))").is_err());
        assert!(split_type_and_decorators_checked(r#"string @pattern("unterminated)"#).is_err());
    }
}
