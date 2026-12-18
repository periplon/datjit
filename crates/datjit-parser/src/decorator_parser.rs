use indexmap::IndexMap;

use datjit_core::error::DatjitError;
use datjit_core::expr;
use datjit_core::model::decorator::*;

use crate::type_parser::{split_top_level, strip_quotes};

/// Split a field definition string into the type portion and decorator tokens.
///
/// Quote-aware (`"..."` / `'...'` with `\` escapes) and bracket-aware (`()`, `[]`, `{}`).
/// For syntax error checking on unbalanced brackets or unterminated quotes, use
/// [`split_type_and_decorators_checked`].
pub fn split_type_and_decorators(input: &str) -> (String, Vec<String>) {
    match split_type_and_decorators_checked(input) {
        Ok(pair) => pair,
        Err(_) => {
            // Preserve non-panicking behavior for callers using the unchecked API.
            (input.trim().to_string(), Vec::new())
        }
    }
}

/// Checked variant of [`split_type_and_decorators`] returning a parse error on
/// unbalanced brackets or unterminated string literals.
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
pub fn parse_decorator(input: &str) -> Result<Decorator, DatjitError> {
    let input = input.trim();
    let Some(rest) = input.strip_prefix('@') else {
        return Err(DatjitError::parse(
            "decorator",
            format!("expected '@', got: {input}"),
        ));
    };

    // Simple decorators (no args)
    let Some(paren_start) = rest.find('(') else {
        return parse_bare_decorator(rest.trim());
    };

    if !rest.ends_with(')') {
        return Err(DatjitError::parse(
            "decorator",
            format!("unclosed decorator arguments: @{rest}"),
        ));
    }

    let name = rest[..paren_start].trim();
    let args_str = &rest[paren_start + 1..rest.len() - 1];

    match name {
        "range" => parse_range(args_str),
        "min" => Ok(Decorator::Min {
            value: parse_bound_target(args_str.trim())?,
            exclusive: false,
        }),
        "max" => Ok(Decorator::Max {
            value: parse_bound_target(args_str.trim())?,
            exclusive: false,
        }),
        "emin" => Ok(Decorator::Min {
            value: parse_bound_target(args_str.trim())?,
            exclusive: true,
        }),
        "emax" => Ok(Decorator::Max {
            value: parse_bound_target(args_str.trim())?,
            exclusive: true,
        }),
        "multiple_of" => {
            let step: f64 = args_str.trim().parse().map_err(|_| {
                DatjitError::parse("decorator", format!("invalid multiple_of: {args_str}"))
            })?;
            Ok(Decorator::MultipleOf(step))
        }
        "len" => parse_len(args_str),
        "pattern" => {
            let pat = strip_quotes(args_str.trim()).to_string();
            if pat.contains('{') && pat.contains('}') {
                Ok(Decorator::Pattern(PatternKind::Template(pat)))
            } else {
                Ok(Decorator::Pattern(PatternKind::Regex(pat)))
            }
        }
        "values" => {
            let parts = split_top_level(args_str, ',')?;
            let values: Vec<String> = parts
                .iter()
                .map(|s| strip_quotes(s.trim()).to_string())
                .filter(|s| !s.is_empty())
                .collect();
            Ok(Decorator::Values(values))
        }
        "default" => Ok(Decorator::Default(parse_literal_value(args_str.trim()))),
        "dist" => parse_distribution(args_str),
        "null_rate" => {
            let rate: f64 = args_str.trim().parse().map_err(|_| {
                DatjitError::parse("decorator", format!("invalid null_rate: {args_str}"))
            })?;
            Ok(Decorator::NullRate(rate))
        }
        "count" => parse_count(args_str),
        "from" => {
            let parts = split_top_level(args_str, ',')?;
            let fields: Vec<String> = parts
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            Ok(Decorator::From(fields))
        }
        "after" => parse_date_rel(args_str, true),
        "before" => parse_date_rel(args_str, false),
        "within" => {
            let parts = split_top_level(args_str, ',')?;
            if parts.len() != 2 {
                return Err(DatjitError::parse(
                    "decorator",
                    "@within requires (duration, field)",
                ));
            }
            Ok(Decorator::Within(
                DurationLiteral {
                    value: strip_quotes(parts[0].trim()).to_string(),
                },
                FieldPath::parse(parts[1].trim()),
            ))
        }
        "correlated" => {
            let parts = split_top_level(args_str, ',')?;
            if parts.len() < 2 {
                return Err(DatjitError::parse(
                    "decorator",
                    "@correlated requires (field, r=value)",
                ));
            }
            let field = parts[0].trim().to_string();
            let r_str = parts[1].trim();
            let r_val = r_str
                .strip_prefix("r=")
                .or_else(|| r_str.strip_prefix("r:"))
                .unwrap_or(r_str)
                .trim();
            let r: f64 = r_val.parse().map_err(|_| {
                DatjitError::parse("decorator", format!("invalid correlation: {r_str}"))
            })?;
            Ok(Decorator::Correlated(field, r))
        }
        "derived" => {
            let parsed = expr::parse_expr(args_str.trim())?;
            Ok(Decorator::Derived(parsed))
        }
        "paginated" => {
            let size: usize = args_str.trim().parse().map_err(|_| {
                DatjitError::parse("decorator", format!("invalid page size: {args_str}"))
            })?;
            Ok(Decorator::Paginated(size))
        }
        "cacheable" => {
            let ttl: u64 = args_str
                .trim()
                .parse()
                .map_err(|_| DatjitError::parse("decorator", format!("invalid ttl: {args_str}")))?;
            Ok(Decorator::Cacheable(ttl))
        }
        "dependent_required" => {
            let parts = split_top_level(args_str, ',')?;
            let fields: Vec<String> = parts
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            Ok(Decorator::DependentRequired(fields))
        }
        "examples" => {
            let parts = split_top_level(args_str, ',')?;
            let values: Vec<String> = parts
                .iter()
                .map(|s| strip_quotes(s.trim()).to_string())
                .filter(|s| !s.is_empty())
                .collect();
            Ok(Decorator::Examples(values))
        }
        "domain" => Ok(Decorator::Domain(strip_quotes(args_str.trim()).to_string())),
        "locale" => Ok(Decorator::Locale(strip_quotes(args_str.trim()).to_string())),
        "render" => Ok(Decorator::Render {
            mode: strip_quotes(args_str.trim()).to_string(),
        }),
        "lookup" => parse_lookup(args_str),
        "coverage" => Ok(Decorator::Coverage {
            mode: strip_quotes(args_str.trim()).to_string(),
        }),
        "map" => parse_map(args_str),
        "series" => parse_series(args_str),
        "walk" => parse_walk(args_str),
        "chain" => parse_chain(args_str),
        "dirty" => parse_dirty(args_str),
        "profile" => Ok(Decorator::Profile(
            strip_quotes(args_str.trim()).to_string(),
        )),
        "llm" => parse_llm(args_str),
        "llm_values" => parse_llm_values(args_str),
        "probability" => Err(DatjitError::parse(
            "decorator",
            "@probability is a rule modifier, not a field decorator",
        )),
        other => {
            let parts = if args_str.trim().is_empty() {
                Vec::new()
            } else {
                split_top_level(args_str, ',')?
                    .into_iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            };
            Ok(Decorator::Custom {
                name: other.to_string(),
                raw_args: parts,
            })
        }
    }
}

fn parse_bare_decorator(name: &str) -> Result<Decorator, DatjitError> {
    if name.is_empty() {
        return Err(DatjitError::parse("decorator", "empty decorator name"));
    }
    let dec = match name {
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
        "dirty" => Decorator::Dirty {
            rate: None,
            kinds: Vec::new(),
        },
        "render" => Decorator::Render {
            mode: "text".to_string(),
        },
        other => Decorator::Custom {
            name: other.to_string(),
            raw_args: Vec::new(),
        },
    };
    Ok(dec)
}

/// Parse decorators from a list of strings.
pub fn parse_decorators(inputs: &[String]) -> Result<Vec<Decorator>, DatjitError> {
    inputs.iter().map(|s| parse_decorator(s)).collect()
}

fn parse_len(args_str: &str) -> Result<Decorator, DatjitError> {
    let trimmed = args_str.trim();
    if trimmed.contains("..") {
        let (lo, hi) = parse_range_pair(trimmed)?;
        let lo: usize = lo
            .parse()
            .map_err(|_| DatjitError::parse("decorator", format!("invalid len lo: {lo}")))?;
        let hi: usize = hi
            .parse()
            .map_err(|_| DatjitError::parse("decorator", format!("invalid len hi: {hi}")))?;
        Ok(Decorator::Len(lo, hi))
    } else {
        let exact: usize = trimmed
            .parse()
            .map_err(|_| DatjitError::parse("decorator", format!("invalid len: {trimmed}")))?;
        Ok(Decorator::Len(exact, exact))
    }
}

fn parse_count(args_str: &str) -> Result<Decorator, DatjitError> {
    if args_str.contains("..") {
        let (lo, hi) = parse_range_pair(args_str)?;
        let lo: usize = lo
            .parse()
            .map_err(|_| DatjitError::parse("decorator", format!("invalid count lo: {lo}")))?;
        let hi: usize = hi
            .parse()
            .map_err(|_| DatjitError::parse("decorator", format!("invalid count hi: {hi}")))?;
        Ok(Decorator::Count(CountSpec::Range(lo, hi)))
    } else {
        let n: usize = args_str
            .trim()
            .parse()
            .map_err(|_| DatjitError::parse("decorator", format!("invalid count: {args_str}")))?;
        Ok(Decorator::Count(CountSpec::Exact(n)))
    }
}

fn parse_date_rel(args_str: &str, is_after: bool) -> Result<Decorator, DatjitError> {
    let parts = split_top_level(args_str, ',')?;
    let target_raw = parts
        .first()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| DatjitError::parse("decorator", "missing target field"))?;
    let target = FieldPath::parse(target_raw);

    let day_range = if let Some(second) = parts.get(1).map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if let Some((lo_s, hi_s)) = second.split_once("..") {
            let lo: i64 = lo_s.trim().parse().map_err(|_| {
                DatjitError::parse("decorator", format!("invalid day range lo: {lo_s}"))
            })?;
            let hi: i64 = hi_s.trim().parse().map_err(|_| {
                DatjitError::parse("decorator", format!("invalid day range hi: {hi_s}"))
            })?;
            Some((lo, hi))
        } else {
            let days: i64 = second.parse().map_err(|_| {
                DatjitError::parse("decorator", format!("invalid day offset: {second}"))
            })?;
            Some((days, days))
        }
    } else {
        None
    };

    if is_after {
        Ok(Decorator::After { target, day_range })
    } else {
        Ok(Decorator::Before { target, day_range })
    }
}

fn parse_lookup(args_str: &str) -> Result<Decorator, DatjitError> {
    let parts = split_top_level(args_str, ',')?;
    if parts.len() != 2 {
        return Err(DatjitError::parse(
            "decorator",
            "@lookup requires (ref_field, take_field)",
        ));
    }
    let ref_field = parts[0].trim().to_string();
    let take_field = parts[1].trim().to_string();
    if ref_field.is_empty() || take_field.is_empty() {
        return Err(DatjitError::parse(
            "decorator",
            "@lookup requires non-empty (ref_field, take_field)",
        ));
    }
    Ok(Decorator::Lookup {
        ref_field,
        take_field,
    })
}

fn parse_map(args_str: &str) -> Result<Decorator, DatjitError> {
    let parts = split_top_level(args_str, ',')?;
    let mut non_empty = parts.iter().map(|s| s.trim()).filter(|s| !s.is_empty());

    let source_field = non_empty
        .next()
        .map(|s| strip_quotes(s).to_string())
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
        let key = strip_quotes(raw_key).to_string();
        let val = strip_quotes(part[eq_idx + 1..].trim()).to_string();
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
        let val = strip_quotes(v).to_string();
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
        let f: f64 = strip_quotes(v).parse().map_err(|_| {
            DatjitError::parse("decorator", format!("@walk: {k} is not a number: {v}"))
        })?;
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

    let transitions = strip_quotes(non_empty[0]).to_string();
    let mut start = None;

    for part in &non_empty[1..] {
        if let Some((k, v)) = split_kv(part) {
            if k == "start" {
                start = Some(strip_quotes(v).to_string());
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
                let r: f64 = strip_quotes(v).parse().map_err(|_| {
                    DatjitError::parse("decorator", format!("@dirty: invalid rate: {v}"))
                })?;
                rate = Some(r);
                continue;
            }
        }
        kinds.push(strip_quotes(trimmed).to_string());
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

    let prompt = strip_quotes(non_empty[0]).to_string();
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
            .map(|s| strip_quotes(s).to_string())
            .ok_or_else(|| DatjitError::parse("decorator", "@llm_values requires a prompt"))?;
        let overrides = parse_llm_overrides(&non_empty[2..])?;
        Ok(Decorator::LlmValues {
            count,
            prompt,
            overrides,
        })
    } else {
        let prompt = strip_quotes(non_empty[0]).to_string();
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
        let Some((k, v)) = split_kv(arg) else {
            continue;
        };
        let val = strip_quotes(v);
        match k {
            "model" => overrides.model = Some(val.to_string()),
            "temperature" => {
                let t: f64 = val.parse().map_err(|_| {
                    DatjitError::parse("decorator", format!("invalid temperature: {val}"))
                })?;
                overrides.temperature = Some(t);
            }
            "max_tokens" => {
                let mt: usize = val.parse().map_err(|_| {
                    DatjitError::parse("decorator", format!("invalid max_tokens: {val}"))
                })?;
                overrides.max_tokens = Some(mt);
            }
            _ => {}
        }
    }
    Ok(overrides)
}

fn parse_range(args: &str) -> Result<Decorator, DatjitError> {
    let (lo_str, hi_str, lo_exclusive, hi_exclusive) = parse_range_pair_with_exclusivity(args)?;
    let lo = parse_range_value(&lo_str)?;
    let hi = parse_range_value(&hi_str)?;
    Ok(Decorator::Range {
        lo,
        hi,
        lo_exclusive,
        hi_exclusive,
    })
}

fn parse_range_pair(input: &str) -> Result<(String, String), DatjitError> {
    let (lo, hi, _, _) = parse_range_pair_with_exclusivity(input)?;
    Ok((lo, hi))
}

fn parse_range_pair_with_exclusivity(
    input: &str,
) -> Result<(String, String, bool, bool), DatjitError> {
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

fn parse_bound_target(s: &str) -> Result<BoundTarget, DatjitError> {
    let s = s.trim();
    if s.is_empty() {
        return Err(DatjitError::parse("decorator", "empty bound target"));
    }
    if s == "now" {
        return Ok(BoundTarget::Literal(RangeValue::Now));
    }
    if s.starts_with("now+") || s.starts_with("now-") {
        return Ok(BoundTarget::Literal(RangeValue::Relative(s.to_string())));
    }
    if let Ok(n) = s.parse::<i64>() {
        return Ok(BoundTarget::Literal(RangeValue::Int(n)));
    }
    if let Ok(f) = s.parse::<f64>() {
        if f.is_finite() {
            return Ok(BoundTarget::Literal(RangeValue::Float(f)));
        }
    }
    if looks_like_date(s) {
        return Ok(BoundTarget::Literal(RangeValue::Date(s.to_string())));
    }
    if is_ident(s) {
        return Ok(BoundTarget::Field(s.to_string()));
    }
    Ok(BoundTarget::Literal(RangeValue::Date(s.to_string())))
}

fn looks_like_date(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 10
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
}

fn parse_range_value(s: &str) -> Result<RangeValue, DatjitError> {
    let s = s.trim();
    if s == "now" {
        return Ok(RangeValue::Now);
    }
    if s.starts_with("now") {
        return Ok(RangeValue::Relative(s.to_string()));
    }
    if let Ok(n) = s.parse::<i64>() {
        return Ok(RangeValue::Int(n));
    }
    if let Ok(n) = s.parse::<f64>() {
        return Ok(RangeValue::Float(n));
    }
    Ok(RangeValue::Date(s.to_string()))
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
    if let Ok(n) = s.parse::<f64>() {
        return LiteralValue::Float(n);
    }
    LiteralValue::String(strip_quotes(s).to_string())
}

fn parse_distribution(args: &str) -> Result<Decorator, DatjitError> {
    let args = args.trim();
    let parts = split_top_level(args, ',')?;
    let trimmed_parts: Vec<&str> = parts
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if trimmed_parts.is_empty() {
        return Err(DatjitError::parse("decorator", "@dist requires arguments"));
    }

    // Categorical percentages: @dist(70, 25, 5)
    if trimmed_parts.iter().all(|p| p.parse::<f64>().is_ok()) {
        let probs: Vec<f64> = trimmed_parts
            .iter()
            .filter_map(|p| p.parse::<f64>().ok())
            .collect();
        return Ok(Decorator::Dist(Distribution::Categorical(probs)));
    }

    let first = trimmed_parts[0];
    let params: Vec<(&str, &str)> = trimmed_parts[1..]
        .iter()
        .filter_map(|p| split_kv(p))
        .collect();

    fn find_f64(params: &[(&str, &str)], keys: &[&str]) -> Option<f64> {
        for key in keys {
            if let Some((_, v)) = params.iter().find(|(k, _)| k == key) {
                if let Ok(val) = strip_quotes(v).parse::<f64>() {
                    return Some(val);
                }
            }
        }
        None
    }

    fn find_u64(params: &[(&str, &str)], keys: &[&str]) -> Option<u64> {
        for key in keys {
            if let Some((_, v)) = params.iter().find(|(k, _)| k == key) {
                if let Ok(val) = strip_quotes(v).parse::<u64>() {
                    return Some(val);
                }
            }
        }
        None
    }

    match first {
        "uniform" => Ok(Decorator::Dist(Distribution::Uniform)),
        "normal" => {
            let mu = find_f64(&params, &["μ", "mu", "mean"]).unwrap_or(0.0);
            let sigma = find_f64(&params, &["σ", "sigma", "sd", "std"]).unwrap_or(1.0);
            Ok(Decorator::Dist(Distribution::Normal { mu, sigma }))
        }
        "lognormal" => {
            let mu = find_f64(&params, &["μ", "mu"]).unwrap_or(0.0);
            let sigma = find_f64(&params, &["σ", "sigma"]).unwrap_or(1.0);
            Ok(Decorator::Dist(Distribution::LogNormal { mu, sigma }))
        }
        "exponential" => {
            let lambda = find_f64(&params, &["λ", "lambda"]).unwrap_or(1.0);
            Ok(Decorator::Dist(Distribution::Exponential { lambda }))
        }
        "geometric" => {
            let p = find_f64(&params, &["p"]).unwrap_or(0.5);
            Ok(Decorator::Dist(Distribution::Geometric { p }))
        }
        "zipf" => {
            let s = find_f64(&params, &["s"]).unwrap_or(1.0);
            let n = find_u64(&params, &["N", "n"]);
            Ok(Decorator::Dist(Distribution::Zipf { s, n }))
        }
        "bimodal" => {
            let peaks_str = args
                .split("peaks=")
                .nth(1)
                .or_else(|| args.split("peaks:").nth(1))
                .unwrap_or("0,1");
            let peak_vals: Vec<f64> = peaks_str
                .trim_matches(|c| c == '(' || c == ')' || c == '[' || c == ']')
                .split(',')
                .filter_map(|s| s.trim().parse().ok())
                .collect();
            let p1 = peak_vals.first().copied().unwrap_or(0.0);
            let p2 = peak_vals.get(1).copied().unwrap_or(1.0);
            Ok(Decorator::Dist(Distribution::Bimodal { peaks: (p1, p2) }))
        }
        "weighted" => {
            let mut weighted = Vec::new();
            if let Some(second) = trimmed_parts.get(1) {
                if second.starts_with('{') && second.ends_with('}') {
                    let body = &second[1..second.len() - 1];
                    for entry in split_top_level(body, ',')? {
                        if let Some((k, v)) = split_kv(entry.trim()) {
                            let w = strip_quotes(v).parse::<f64>().unwrap_or(1.0);
                            weighted.push((strip_quotes(k).to_string(), w));
                        }
                    }
                    return Ok(Decorator::Dist(Distribution::Weighted(weighted)));
                }
            }
            for (k, v) in params {
                let w = strip_quotes(v).parse::<f64>().unwrap_or(1.0);
                weighted.push((strip_quotes(k).to_string(), w));
            }
            Ok(Decorator::Dist(Distribution::Weighted(weighted)))
        }
        _ => Err(DatjitError::parse(
            "decorator",
            format!("unknown distribution: {first}"),
        )),
    }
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
        let (ty, decs) = split_type_and_decorators("currency.usd @range(1..5000) @dist(lognormal)");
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
        let (ty, decs) = split_type_and_decorators("string");
        assert_eq!(ty, "string");
        assert!(decs.is_empty());
    }

    #[test]
    fn test_split_complex() {
        let (ty, decs) = split_type_and_decorators("enum(free, pro, enterprise) @dist(70, 25, 5)");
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
