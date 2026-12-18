use indexmap::IndexMap;
use serde_yaml::Value as YamlValue;

use datjit_core::error::DatjitError;
use datjit_core::expr;
use datjit_core::model::decorator::{ComputeBranch, Expression, FieldPath};
use datjit_core::model::mcp_tool::{McpToolDef, McpToolKind};
use datjit_core::model::rule::ViolationAction;
use datjit_core::model::trigger::Trigger;
use datjit_core::model::*;
use datjit_core::normalize::normalize_document;
use datjit_core::ports::DdlParser;

use crate::decorator_parser::{parse_decorators, split_type_and_decorators_checked};
use crate::index_parser::parse_indexes;
use crate::type_parser::parse_type;

pub struct YamlParser;

impl DdlParser for YamlParser {
    fn parse(&self, input: &str) -> Result<DdlDocument, DatjitError> {
        let yaml: YamlValue =
            serde_yaml::from_str(input).map_err(|e| DatjitError::parse("yaml", e.to_string()))?;

        let mapping = yaml
            .as_mapping()
            .ok_or_else(|| DatjitError::parse("root", "expected YAML mapping at root"))?;

        let domain = get_string(mapping, "domain")
            .ok_or_else(|| DatjitError::parse("root", "missing required field: domain"))?;

        let mut doc = DdlDocument::new(domain);
        doc.version = get_scalar_string(mapping, "version");
        doc.seed = parse_seed_field(mapping, "seed", "root")?;
        doc.locale = get_string(mapping, "locale").unwrap_or_else(|| "en-US".into());

        // Parse volume
        if let Some(vol) = mapping.get(yaml_key("volume")) {
            doc.volume = parse_volume(vol)?;
        }

        // Parse generation config
        if let Some(gen) = mapping.get(yaml_key("generation")) {
            doc.generation = parse_generation_config(gen)?;
        }

        // Propagate top-level seed to generation config
        if doc.seed.is_some() && doc.generation.seed.is_none() {
            doc.generation.seed = doc.seed;
        }

        // Parse enums
        if let Some(enums) = mapping.get(yaml_key("enums")) {
            doc.enums = parse_enums(enums)?;
        }

        // Parse types
        if let Some(types) = mapping.get(yaml_key("types")) {
            doc.types = parse_types(types)?;
        }

        // Parse entities
        if let Some(entities) = mapping.get(yaml_key("entities")) {
            doc.entities = parse_entities(entities)?;
        }

        // Parse rules
        if let Some(rules) = mapping.get(yaml_key("rules")) {
            doc.rules = parse_rules(rules)?;
        }

        // Parse tools
        if let Some(tools) = mapping.get(yaml_key("tools")) {
            doc.tools = parse_tools(tools)?;
        }

        // Parse mcp_tools
        if let Some(mcp) = mapping.get(yaml_key("mcp_tools")) {
            doc.mcp_tools = parse_mcp_tools(mcp)?;
        }

        // Run idempotent normalization passes (polymorphic discriminators + inferred indexes)
        normalize_document(&mut doc);

        Ok(doc)
    }
}

fn yaml_key(key: &str) -> YamlValue {
    YamlValue::String(key.into())
}

fn get_string(mapping: &serde_yaml::Mapping, key: &str) -> Option<String> {
    mapping
        .get(yaml_key(key))
        .and_then(|v| v.as_str())
        .map(String::from)
}

/// Read a YAML scalar as a string, accepting string, integer, float, or bool scalars
/// (e.g. `version: 1.0` -> `"1.0"` or `version: 1` -> `"1"`).
fn get_scalar_string(mapping: &serde_yaml::Mapping, key: &str) -> Option<String> {
    let val = mapping.get(yaml_key(key))?;
    yaml_scalar_to_string(val)
}

fn yaml_scalar_to_string(val: &YamlValue) -> Option<String> {
    match val {
        YamlValue::String(s) => Some(s.clone()),
        YamlValue::Number(n) => Some(n.to_string()),
        YamlValue::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn parse_seed_field(
    mapping: &serde_yaml::Mapping,
    key: &str,
    location: &str,
) -> Result<Option<u64>, DatjitError> {
    let Some(val) = mapping.get(yaml_key(key)) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    if let Some(u) = val.as_u64() {
        return Ok(Some(u));
    }
    if let Some(i) = val.as_i64() {
        return Ok(Some(i as u64));
    }
    if let Some(s) = val.as_str() {
        return datjit_core::util::parse_seed_str(s)
            .map(Some)
            .map_err(|e| DatjitError::parse(location, e.to_string()));
    }
    Err(DatjitError::parse(
        location,
        format!("invalid {key}: expected integer"),
    ))
}

fn parse_volume(value: &YamlValue) -> Result<IndexMap<String, VolumeSpec>, DatjitError> {
    let mapping = value
        .as_mapping()
        .ok_or_else(|| DatjitError::parse("volume", "expected mapping"))?;

    let mut result = IndexMap::new();
    for (k, v) in mapping {
        let name = k
            .as_str()
            .ok_or_else(|| DatjitError::parse("volume", "expected string key"))?;

        let spec = if v.is_null() || v.as_str() == Some("~") {
            VolumeSpec::Inferred
        } else if let Some(n) = v.as_i64() {
            if n < 0 {
                return Err(DatjitError::parse(
                    "volume",
                    format!("volume for {name} cannot be negative: {n}"),
                ));
            }
            VolumeSpec::Exact(n as usize)
        } else if let Some(n) = v.as_u64() {
            VolumeSpec::Exact(n as usize)
        } else if let Some(s) = v.as_str() {
            if let Some((lo_s, hi_s)) = s.split_once("..") {
                let lo: i64 = lo_s.trim().parse().map_err(|_| {
                    DatjitError::parse("volume", format!("invalid range lo: {lo_s}"))
                })?;
                let hi: i64 = hi_s.trim().parse().map_err(|_| {
                    DatjitError::parse("volume", format!("invalid range hi: {hi_s}"))
                })?;
                if lo < 0 || hi < 0 {
                    return Err(DatjitError::parse(
                        "volume",
                        format!("volume range for {name} cannot be negative: {s}"),
                    ));
                }
                if lo > hi {
                    return Err(DatjitError::parse(
                        "volume",
                        format!("volume range for {name} lower bound exceeds upper bound: {s}"),
                    ));
                }
                VolumeSpec::Range(lo as usize, hi as usize)
            } else {
                let n: i64 = s
                    .trim()
                    .parse()
                    .map_err(|_| DatjitError::parse("volume", format!("invalid volume: {s}")))?;
                if n < 0 {
                    return Err(DatjitError::parse(
                        "volume",
                        format!("volume for {name} cannot be negative: {n}"),
                    ));
                }
                VolumeSpec::Exact(n as usize)
            }
        } else {
            return Err(DatjitError::parse(
                "volume",
                format!("invalid volume spec for {name}"),
            ));
        };

        result.insert(name.to_string(), spec);
    }
    Ok(result)
}

fn parse_generation_config(value: &YamlValue) -> Result<GenerationConfig, DatjitError> {
    let mapping = value
        .as_mapping()
        .ok_or_else(|| DatjitError::parse("generation", "expected mapping"))?;

    let mut cfg = GenerationConfig::default();

    if let Some(seed) = parse_seed_field(mapping, "seed", "generation")? {
        cfg.seed = Some(seed);
    }
    if let Some(locale) = get_string(mapping, "locale") {
        cfg.locale = locale;
    }
    if let Some(locales_val) = mapping.get(yaml_key("locales")) {
        if let Some(lm) = locales_val.as_mapping() {
            let mut locales = IndexMap::new();
            for (lk, lv) in lm {
                if let (Some(k), Some(w)) = (lk.as_str(), lv.as_u64()) {
                    locales.insert(k.to_string(), w as u32);
                }
            }
            cfg.locales = Some(locales);
        }
    }
    if let Some(ns) = get_string(mapping, "null_strategy") {
        cfg.null_strategy = match ns.as_str() {
            "realistic" => NullStrategy::Realistic,
            "never" => NullStrategy::Never,
            "sparse" => NullStrategy::Sparse,
            _ => {
                return Err(DatjitError::parse(
                    "generation",
                    format!("unknown null_strategy: {ns}"),
                ));
            }
        };
    }
    if let Some(fmt) = get_string(mapping, "id_format") {
        cfg.id_format = match fmt.as_str() {
            "uuid" => IdFormat::Uuid,
            "sequential" => IdFormat::Sequential,
            "cuid" => IdFormat::Cuid,
            "ulid" => IdFormat::Ulid,
            _ => {
                return Err(DatjitError::parse(
                    "generation",
                    format!("unknown id_format: {fmt}"),
                ));
            }
        };
    }
    if let Some(df) = get_string(mapping, "date_format") {
        cfg.date_format = df;
    }
    if let Some(cf) = get_string(mapping, "currency_format") {
        cfg.currency_format = match cf.as_str() {
            "decimal" => CurrencyFormat::Decimal,
            "integer_cents" => CurrencyFormat::IntegerCents,
            _ => {
                return Err(DatjitError::parse(
                    "generation",
                    format!("unknown currency_format: {cf}"),
                ));
            }
        };
    }
    if let Some(llm_val) = mapping.get(yaml_key("llm")) {
        cfg.llm = Some(parse_llm_config(llm_val)?);
    }

    Ok(cfg)
}

fn parse_llm_config(value: &YamlValue) -> Result<LlmConfig, DatjitError> {
    let mapping = value
        .as_mapping()
        .ok_or_else(|| DatjitError::parse("generation.llm", "expected mapping"))?;

    Ok(LlmConfig {
        provider: get_string(mapping, "provider"),
        endpoint: get_string(mapping, "endpoint"),
        model: get_string(mapping, "model"),
        api_key: get_string(mapping, "api_key"),
        temperature: mapping
            .get(yaml_key("temperature"))
            .and_then(|v| v.as_f64()),
        timeout_secs: mapping
            .get(yaml_key("timeout_secs"))
            .and_then(|v| v.as_u64()),
        max_tokens: mapping
            .get(yaml_key("max_tokens"))
            .and_then(|v| v.as_u64())
            .map(|n| n as usize),
    })
}

fn parse_enums(value: &YamlValue) -> Result<IndexMap<String, EnumDef>, DatjitError> {
    let mapping = value
        .as_mapping()
        .ok_or_else(|| DatjitError::parse("enums", "expected mapping"))?;

    let mut result = IndexMap::new();
    for (k, v) in mapping {
        let name = k
            .as_str()
            .ok_or_else(|| DatjitError::parse("enums", "expected string key"))?;

        let variants = if let Some(seq) = v.as_sequence() {
            parse_enum_variants(seq)?
        } else {
            return Err(DatjitError::parse(
                "enums",
                format!("expected sequence for enum {name}"),
            ));
        };

        result.insert(
            name.to_string(),
            EnumDef {
                name: name.to_string(),
                variants,
            },
        );
    }
    Ok(result)
}

fn parse_enum_variants(seq: &[YamlValue]) -> Result<Vec<EnumVariant>, DatjitError> {
    let mut variants = Vec::new();
    for item in seq {
        if let Some(s) = yaml_scalar_to_string(item) {
            variants.push(EnumVariant::simple(s));
        } else if let Some(mapping) = item.as_mapping() {
            let value = get_scalar_string(mapping, "value")
                .ok_or_else(|| DatjitError::parse("enum", "weighted variant missing 'value'"))?;
            let label = get_string(mapping, "label");
            let weight = mapping.get(yaml_key("weight")).and_then(|v| v.as_f64());
            let description = get_string(mapping, "description");
            variants.push(EnumVariant {
                value,
                label,
                weight,
                description,
            });
        } else {
            return Err(DatjitError::parse("enum", "invalid variant format"));
        }
    }
    Ok(variants)
}

fn parse_types(value: &YamlValue) -> Result<IndexMap<String, TypeDef>, DatjitError> {
    let mapping = value
        .as_mapping()
        .ok_or_else(|| DatjitError::parse("types", "expected mapping"))?;

    let mut result = IndexMap::new();
    for (k, v) in mapping {
        let name = k
            .as_str()
            .ok_or_else(|| DatjitError::parse("types", "expected string key"))?;

        let fields_mapping = v.as_mapping().ok_or_else(|| {
            DatjitError::parse("types", format!("expected mapping for type {name}"))
        })?;

        let fields = parse_fields(fields_mapping)?;

        result.insert(
            name.to_string(),
            TypeDef {
                name: name.to_string(),
                fields,
            },
        );
    }
    Ok(result)
}

fn parse_entities(value: &YamlValue) -> Result<IndexMap<String, Entity>, DatjitError> {
    let mapping = value
        .as_mapping()
        .ok_or_else(|| DatjitError::parse("entities", "expected mapping"))?;

    let mut result = IndexMap::new();
    for (k, v) in mapping {
        let name = k
            .as_str()
            .ok_or_else(|| DatjitError::parse("entities", "expected string key"))?;

        let entity_mapping = v.as_mapping().ok_or_else(|| {
            DatjitError::parse("entities", format!("expected mapping for entity {name}"))
        })?;

        let mut entity = Entity::new(name);

        // Parse _meta (entity-level decorators)
        if let Some(meta_val) = entity_mapping.get(yaml_key("_meta")) {
            if let Some(meta_str) = meta_val.as_str() {
                let (_, dec_strs) = split_type_and_decorators_checked(&format!("_ {meta_str}"))
                    .map_err(|e| {
                        DatjitError::parse(format!("entities.{name}._meta"), e.to_string())
                    })?;
                entity.meta = parse_decorators(&dec_strs).map_err(|e| {
                    DatjitError::parse(format!("entities.{name}._meta"), e.to_string())
                })?;
            }
        }

        // Parse _coherence
        if let Some(coh_val) = entity_mapping.get(yaml_key("_coherence")) {
            if let Some(coh_mapping) = coh_val.as_mapping() {
                for (gk, gv) in coh_mapping {
                    let group_name = gk.as_str().unwrap_or("").to_string();
                    let fields: Vec<String> = gv
                        .as_sequence()
                        .map(|seq| {
                            seq.iter()
                                .filter_map(|v| v.as_str().map(String::from))
                                .collect()
                        })
                        .unwrap_or_default();
                    entity.coherence_groups.insert(group_name, fields);
                }
            }
        }

        // Parse _triggers
        if let Some(trig_val) = entity_mapping.get(yaml_key("_triggers")) {
            entity.triggers = parse_triggers(trig_val)?;
        }

        // Parse _indexes
        if let Some(idx_val) = entity_mapping.get(yaml_key("_indexes")) {
            entity.indexes = parse_indexes(name, idx_val)?;
        }

        // Parse fields (skip reserved underscore metadata keys)
        let fields = parse_fields_excluding(
            entity_mapping,
            &["_meta", "_coherence", "_triggers", "_indexes"],
        )?;
        entity.fields = fields;

        result.insert(name.to_string(), entity);
    }
    Ok(result)
}

fn parse_fields(mapping: &serde_yaml::Mapping) -> Result<IndexMap<String, Field>, DatjitError> {
    parse_fields_excluding(mapping, &[])
}

fn parse_fields_excluding(
    mapping: &serde_yaml::Mapping,
    exclude: &[&str],
) -> Result<IndexMap<String, Field>, DatjitError> {
    let mut fields = IndexMap::new();

    for (k, v) in mapping {
        let name = k
            .as_str()
            .ok_or_else(|| DatjitError::parse("field", "expected string key"))?;

        if exclude.contains(&name) {
            continue;
        }

        // Accept both string format ("type @decorators") and mapping format
        // ({ type: "type @decorators", label: "...", description: "..." })
        let (field_str, label, description) = if let Some(s) = v.as_str() {
            (s.to_string(), None, None)
        } else if let Some(mapping) = v.as_mapping() {
            let type_val = get_string(mapping, "type").ok_or_else(|| {
                DatjitError::parse(
                    "field",
                    format!("mapping format for field {name} requires 'type' key"),
                )
            })?;
            let label = get_string(mapping, "label");
            let description = get_string(mapping, "description");
            (type_val, label, description)
        } else {
            return Err(DatjitError::parse(
                "field",
                format!("expected string or mapping for field {name}"),
            ));
        };

        let (type_str, decorator_strs) = split_type_and_decorators_checked(&field_str)
            .map_err(|e| DatjitError::parse(format!("field.{name}"), e.to_string()))?;

        let type_expr = parse_type(&type_str)
            .map_err(|e| DatjitError::parse(format!("field.{name}"), e.to_string()))?;

        let mut decorators = parse_decorators(&decorator_strs)
            .map_err(|e| DatjitError::parse(format!("field.{name}"), e.to_string()))?;

        // Parse default_chain and compute from mapping format
        if let Some(mapping) = v.as_mapping() {
            if let Some(chain) = parse_default_chain_from_mapping(mapping)? {
                decorators.push(chain);
            }
            if let Some(compute) = parse_compute_from_mapping(mapping)? {
                decorators.push(compute);
            }
        }

        fields.insert(
            name.to_string(),
            Field {
                name: name.to_string(),
                type_expr,
                decorators,
                label,
                description,
                discriminator: None,
                discriminator_for: None,
            },
        );
    }

    Ok(fields)
}

fn parse_rules(value: &YamlValue) -> Result<Vec<Rule>, DatjitError> {
    let seq = value
        .as_sequence()
        .ok_or_else(|| DatjitError::parse("rules", "expected sequence"))?;

    let mut rules = Vec::new();
    for item in seq {
        if let Some(s) = item.as_str() {
            let rule = parse_rule_string(s)?;
            rules.push(rule);
        } else if let Some(mapping) = item.as_mapping() {
            if mapping.contains_key(yaml_key("cross_row")) {
                let rule = parse_cross_row_rule(mapping)?;
                rules.push(rule);
            } else if mapping.contains_key(yaml_key("when"))
                || mapping.contains_key(yaml_key("assert"))
            {
                let rule = parse_mapping_rule(mapping)?;
                rules.push(rule);
            } else {
                return Err(DatjitError::parse(
                    "rules",
                    "mapping rule must contain 'assert', 'when', or 'cross_row'",
                ));
            }
        } else {
            return Err(DatjitError::parse(
                "rules",
                "rule entry must be a string or mapping",
            ));
        }
    }
    Ok(rules)
}

fn parse_rule_string(input: &str) -> Result<Rule, DatjitError> {
    let input = input.trim();
    let (expr_str, modifier) = strip_trailing_rule_modifier(input)?;
    let expression = parse_rule_expr(expr_str)?;

    Ok(Rule {
        expression,
        modifier,
        message: None,
        raw_expr: Some(expr_str.to_string()),
    })
}

/// Strip a trailing rule modifier (`@strict`, `@warn`, `@probability(p)`) only
/// when it sits outside single/double quoted strings at bracket depth 0 and is
/// anchored at start-of-string or preceded by whitespace.
fn strip_trailing_rule_modifier(input: &str) -> Result<(&str, RuleModifier), DatjitError> {
    let bytes = input.as_bytes();
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    let mut depth = 0i32;
    let mut last_at: Option<usize> = None;

    for (idx, ch) in input.char_indices() {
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
            '@' if depth == 0 && (idx == 0 || bytes[idx - 1].is_ascii_whitespace()) => {
                last_at = Some(idx);
            }
            _ => {}
        }
    }

    let Some(at_idx) = last_at else {
        return Ok((input, RuleModifier::default()));
    };

    let tail = input[at_idx..].trim();
    let prefix = input[..at_idx].trim();

    if tail == "@strict" {
        return Ok((prefix, RuleModifier::Strict));
    }
    if tail == "@warn" {
        return Ok((prefix, RuleModifier::Warn));
    }
    if let Some(rest) = tail.strip_prefix("@probability(") {
        let Some(inner) = rest.strip_suffix(')') else {
            return Err(DatjitError::parse(
                "rule",
                "unterminated @probability() modifier",
            ));
        };
        let prob_str = inner.trim();
        let prob: f64 = prob_str
            .parse()
            .map_err(|_| DatjitError::parse("rule", format!("invalid probability: {prob_str}")))?;
        return Ok((prefix, RuleModifier::Probability(prob)));
    }

    Ok((input, RuleModifier::default()))
}

fn parse_rule_expr(expr_str: &str) -> Result<RuleExpression, DatjitError> {
    if let Some(rest) = expr_str.strip_prefix("if ") {
        if let Some(then_idx) = rest.find(" then ") {
            let condition_str = &rest[..then_idx];
            let then_str = &rest[then_idx + 6..];
            if let (Ok(cond), Ok(then)) =
                (parse_comparison(condition_str), parse_comparison(then_str))
            {
                return Ok(RuleExpression::Conditional {
                    condition: Box::new(cond),
                    then: Box::new(then),
                });
            }
            return Ok(RuleExpression::Expr(expr_str.to_string()));
        }
        return Err(DatjitError::parse("rule", "conditional missing 'then'"));
    }

    if expr_str.starts_with("unique(") && expr_str.ends_with(')') {
        let inner = &expr_str[7..expr_str.len() - 1];
        let paths: Vec<FieldPath> = inner
            .split(',')
            .map(|s| FieldPath::parse(s.trim()))
            .collect();
        return Ok(RuleExpression::UniqueComposite(paths));
    }

    if expr_str.starts_with("count(") {
        if let Some(close_paren) = expr_str.find(')') {
            let path_str = &expr_str[6..close_paren];
            let rest = expr_str[close_paren + 1..].trim();
            if let Ok((op, value)) = parse_op_and_operand(rest) {
                return Ok(RuleExpression::CountConstraint {
                    path: FieldPath::parse(path_str),
                    op,
                    value,
                });
            }
        }
    }

    if let Ok(cmp) = parse_comparison(expr_str) {
        return Ok(cmp);
    }

    // Fall back to general expression rule (validated in `validate_document` via `expr::parse_expr`)
    Ok(RuleExpression::Expr(expr_str.to_string()))
}

fn parse_comparison(input: &str) -> Result<RuleExpression, DatjitError> {
    let input = input.trim();

    let (idx, op_len, op) = find_top_level_comp_op(input).ok_or_else(|| {
        DatjitError::parse("rule", format!("cannot parse rule expression: {input}"))
    })?;

    let left = input[..idx].trim();
    let right = input[idx + op_len..].trim();

    if !is_valid_dotted_path(left) {
        return Err(DatjitError::parse(
            "rule",
            format!("left-hand side is not a simple field path: {left}"),
        ));
    }

    let right_operand = try_parse_rule_operand(right).ok_or_else(|| {
        DatjitError::parse(
            "rule",
            format!("right-hand side is not a simple operand: {right}"),
        )
    })?;

    Ok(RuleExpression::Comparison {
        left: FieldPath::parse(left),
        op,
        right: right_operand,
    })
}

fn find_top_level_comp_op(input: &str) -> Option<(usize, usize, CompOp)> {
    let bytes = input.as_bytes();
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    let mut depth = 0i32;

    for (i, ch) in input.char_indices() {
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
            _ if depth == 0 => {
                let rem = &input[i..];
                if rem.starts_with("==") {
                    return Some((i, 2, CompOp::Eq));
                }
                if rem.starts_with("!=") {
                    return Some((i, 2, CompOp::Neq));
                }
                if rem.starts_with(">=") {
                    return Some((i, 2, CompOp::Gte));
                }
                if rem.starts_with("<=") {
                    return Some((i, 2, CompOp::Lte));
                }
                if ch == '>' && bytes.get(i + 1) != Some(&b'=') {
                    return Some((i, 1, CompOp::Gt));
                }
                if ch == '<' && bytes.get(i + 1) != Some(&b'=') {
                    return Some((i, 1, CompOp::Lt));
                }
            }
            _ => {}
        }
    }
    None
}

fn is_valid_dotted_path(s: &str) -> bool {
    !s.is_empty()
        && s.split('.').all(|seg| {
            !seg.is_empty()
                && seg.chars().enumerate().all(|(i, c)| {
                    c == '_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit())
                })
        })
}

fn parse_op_and_operand(input: &str) -> Result<(CompOp, RuleOperand), DatjitError> {
    let input = input.trim();
    let ops = [">=", "<=", "==", "!=", ">", "<", "in"];
    for op_str in ops {
        if let Some(stripped) = input.strip_prefix(op_str) {
            let rest = stripped.trim();
            let op = match op_str {
                "==" => CompOp::Eq,
                "!=" => CompOp::Neq,
                ">=" => CompOp::Gte,
                "<=" => CompOp::Lte,
                ">" => CompOp::Gt,
                "<" => CompOp::Lt,
                "in" => CompOp::In,
                _ => unreachable!(),
            };
            let operand = try_parse_rule_operand(rest).ok_or_else(|| {
                DatjitError::parse("rule", format!("invalid rule operand: {rest}"))
            })?;
            return Ok((op, operand));
        }
    }
    Err(DatjitError::parse(
        "rule",
        format!("cannot parse operator in: {input}"),
    ))
}

fn try_parse_rule_operand(input: &str) -> Option<RuleOperand> {
    let input = input.trim();
    if input.is_empty() {
        return None;
    }
    if input == "null" {
        return Some(RuleOperand::Null);
    }
    if input == "true" {
        return Some(RuleOperand::Bool(true));
    }
    if input == "false" {
        return Some(RuleOperand::Bool(false));
    }
    if let Ok(n) = input.parse::<i64>() {
        return Some(RuleOperand::Int(n));
    }
    if let Ok(f) = input.parse::<f64>() {
        if f.is_finite() {
            return Some(RuleOperand::Float(f));
        }
    }
    if is_single_quoted_string_literal(input) {
        return Some(RuleOperand::String(input[1..input.len() - 1].to_string()));
    }
    if let Some((lo_s, hi_s)) = input.split_once("..") {
        if let (Ok(lo), Ok(hi)) = (lo_s.trim().parse::<i64>(), hi_s.trim().parse::<i64>()) {
            return Some(RuleOperand::Range(lo, hi));
        }
    }
    if is_valid_dotted_path(input) {
        return Some(RuleOperand::FieldPath(FieldPath::parse(input)));
    }
    None
}

fn is_single_quoted_string_literal(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(quote) = chars.next() else {
        return false;
    };
    if quote != '"' && quote != '\'' {
        return false;
    }
    let last_idx = s.len() - quote.len_utf8();
    if !s.ends_with(quote) || s.len() < 2 {
        return false;
    }
    let mut escaped = false;
    for (idx, ch) in s.char_indices().skip(1) {
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == quote {
            return idx == last_idx;
        }
    }
    false
}

fn parse_tools(value: &YamlValue) -> Result<IndexMap<String, ToolOverrides>, DatjitError> {
    let mapping = value
        .as_mapping()
        .ok_or_else(|| DatjitError::parse("tools", "expected mapping"))?;

    let mut result = IndexMap::new();
    for (k, v) in mapping {
        let name = k
            .as_str()
            .ok_or_else(|| DatjitError::parse("tools", "expected string key"))?;

        let tool_mapping = v
            .as_mapping()
            .ok_or_else(|| DatjitError::parse("tools", format!("expected mapping for {name}")))?;

        let overrides = ToolOverrides {
            list: parse_list_override(tool_mapping)?,
            create: parse_mutation_override(tool_mapping, "create")?,
            update: parse_mutation_override(tool_mapping, "update")?,
            delete: parse_delete_override(tool_mapping)?,
        };

        result.insert(name.to_string(), overrides);
    }
    Ok(result)
}

fn parse_list_override(mapping: &serde_yaml::Mapping) -> Result<Option<ListOverride>, DatjitError> {
    let list_val = match mapping.get(yaml_key("list")) {
        Some(v) => v,
        None => return Ok(None),
    };

    let list_mapping = list_val
        .as_mapping()
        .ok_or_else(|| DatjitError::parse("tools", "expected mapping for list"))?;

    Ok(Some(ListOverride {
        filters: list_mapping
            .get(yaml_key("filters"))
            .and_then(|v| v.as_sequence())
            .map(|seq| {
                seq.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            }),
        sorts: list_mapping
            .get(yaml_key("sorts"))
            .and_then(|v| v.as_sequence())
            .map(|seq| {
                seq.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            }),
        page_size: list_mapping
            .get(yaml_key("page_size"))
            .and_then(|v| v.as_u64())
            .map(|n| n as usize),
        max_page_size: list_mapping
            .get(yaml_key("max_page_size"))
            .and_then(|v| v.as_u64())
            .map(|n| n as usize),
    }))
}

fn parse_mutation_override(
    mapping: &serde_yaml::Mapping,
    key: &str,
) -> Result<Option<MutationOverride>, DatjitError> {
    let val = match mapping.get(yaml_key(key)) {
        Some(v) => v,
        None => return Ok(None),
    };

    if val.as_str() == Some("disabled") {
        return Ok(Some(MutationOverride {
            disabled: true,
            required: None,
            optional: None,
            mutable: None,
            immutable: None,
            defaults: None,
        }));
    }

    let m = val
        .as_mapping()
        .ok_or_else(|| DatjitError::parse("tools", format!("expected mapping for {key}")))?;

    fn get_string_vec(m: &serde_yaml::Mapping, key: &str) -> Option<Vec<String>> {
        m.get(YamlValue::String(key.into()))
            .and_then(|v| v.as_sequence())
            .map(|seq| {
                seq.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
    }

    Ok(Some(MutationOverride {
        disabled: false,
        required: get_string_vec(m, "required"),
        optional: get_string_vec(m, "optional"),
        mutable: get_string_vec(m, "mutable"),
        immutable: get_string_vec(m, "immutable"),
        defaults: m
            .get(yaml_key("defaults"))
            .and_then(|v| v.as_mapping())
            .map(|dm| {
                dm.iter()
                    .filter_map(|(k, v)| Some((k.as_str()?.to_string(), v.as_str()?.to_string())))
                    .collect()
            }),
    }))
}

fn parse_delete_override(
    mapping: &serde_yaml::Mapping,
) -> Result<Option<DeleteOverride>, DatjitError> {
    let val = match mapping.get(yaml_key("delete")) {
        Some(v) => v,
        None => return Ok(None),
    };

    if val.as_str() == Some("disabled") {
        return Ok(Some(DeleteOverride {
            disabled: true,
            strategy: None,
        }));
    }

    let m = val
        .as_mapping()
        .ok_or_else(|| DatjitError::parse("tools", "expected mapping for delete"))?;

    let strategy = match get_string(m, "strategy").as_deref() {
        None => None,
        Some("soft") => Some(DeleteStrategy::Soft),
        Some("hard") => Some(DeleteStrategy::Hard),
        Some(other) => {
            return Err(DatjitError::parse(
                "tools",
                format!("unknown delete strategy: {other:?} (expected soft|hard)"),
            ));
        }
    };

    Ok(Some(DeleteOverride {
        disabled: false,
        strategy,
    }))
}

// --- GL String business rules parsers ---

fn parse_triggers(value: &YamlValue) -> Result<Vec<Trigger>, DatjitError> {
    let seq = value
        .as_sequence()
        .ok_or_else(|| DatjitError::parse("_triggers", "expected sequence"))?;

    let mut triggers = Vec::new();
    for item in seq {
        let mapping = item
            .as_mapping()
            .ok_or_else(|| DatjitError::parse("_triggers", "expected mapping for trigger"))?;

        let on = if let Some(on_val) = mapping.get(yaml_key("on")) {
            if let Some(s) = on_val.as_str() {
                vec![s.to_string()]
            } else if let Some(seq) = on_val.as_sequence() {
                seq.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            } else {
                return Err(DatjitError::parse(
                    "_triggers",
                    "on must be a string or list",
                ));
            }
        } else {
            return Err(DatjitError::parse("_triggers", "trigger missing 'on'"));
        };

        let recompute = mapping
            .get(yaml_key("recompute"))
            .and_then(|v| v.as_sequence())
            .map(|seq| {
                seq.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();

        let validate = mapping
            .get(yaml_key("validate"))
            .and_then(|v| v.as_sequence())
            .map(|seq| {
                seq.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();

        triggers.push(Trigger {
            on,
            recompute,
            validate,
        });
    }
    Ok(triggers)
}

fn parse_mcp_tools(value: &YamlValue) -> Result<IndexMap<String, McpToolDef>, DatjitError> {
    let mapping = value
        .as_mapping()
        .ok_or_else(|| DatjitError::parse("mcp_tools", "expected mapping"))?;

    let mut result = IndexMap::new();
    for (k, v) in mapping {
        let name = k
            .as_str()
            .ok_or_else(|| DatjitError::parse("mcp_tools", "expected string key"))?;

        let tool_mapping = v.as_mapping().ok_or_else(|| {
            DatjitError::parse("mcp_tools", format!("expected mapping for {name}"))
        })?;

        let description = get_string(tool_mapping, "description").unwrap_or_default();

        let input = tool_mapping
            .get(yaml_key("input"))
            .and_then(|v| v.as_mapping())
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| Some((k.as_str()?.to_string(), v.as_str()?.to_string())))
                    .collect::<IndexMap<String, String>>()
            })
            .unwrap_or_default();

        let output = tool_mapping
            .get(yaml_key("output"))
            .and_then(|v| v.as_mapping())
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| Some((k.as_str()?.to_string(), v.as_str()?.to_string())))
                    .collect::<IndexMap<String, String>>()
            })
            .unwrap_or_default();

        let kind = match get_string(tool_mapping, "kind").as_deref() {
            None | Some("action") => McpToolKind::Action,
            Some("lookup") => McpToolKind::Lookup,
            Some("validation") => McpToolKind::Validation,
            Some("dropdown") => McpToolKind::Dropdown,
            Some(other) => {
                return Err(DatjitError::parse(
                    "mcp_tools",
                    format!(
                        "unknown kind for {name}: {other:?} (expected lookup|validation|dropdown|action)"
                    ),
                ));
            }
        };

        result.insert(
            name.to_string(),
            McpToolDef {
                name: name.to_string(),
                description,
                input,
                output,
                kind,
            },
        );
    }
    Ok(result)
}

fn parse_default_chain_from_mapping(
    mapping: &serde_yaml::Mapping,
) -> Result<Option<Decorator>, DatjitError> {
    let chain_val = match mapping.get(yaml_key("default_chain")) {
        Some(v) => v,
        None => return Ok(None),
    };

    let seq = chain_val
        .as_sequence()
        .ok_or_else(|| DatjitError::parse("default_chain", "expected sequence"))?;

    let sources: Vec<FieldPath> = seq
        .iter()
        .filter_map(|v| v.as_str())
        .map(FieldPath::parse)
        .collect();

    if sources.is_empty() {
        return Err(DatjitError::parse(
            "default_chain",
            "at least one source required",
        ));
    }

    let when = get_string(mapping, "when")
        .map(|s| parse_expression_string(&s))
        .transpose()?;
    let fallback = get_scalar_string(mapping, "fallback")
        .map(|s| parse_expression_string(&s))
        .transpose()?;

    Ok(Some(Decorator::DefaultChain {
        sources,
        when,
        fallback,
    }))
}

fn parse_compute_from_mapping(
    mapping: &serde_yaml::Mapping,
) -> Result<Option<Decorator>, DatjitError> {
    let compute_val = match mapping.get(yaml_key("compute")) {
        Some(v) => v,
        None => return Ok(None),
    };

    let seq = compute_val
        .as_sequence()
        .ok_or_else(|| DatjitError::parse("compute", "expected sequence"))?;

    let mut branches = Vec::new();
    for item in seq {
        let branch_mapping = item
            .as_mapping()
            .ok_or_else(|| DatjitError::parse("compute", "expected mapping for branch"))?;

        if let Some(else_val) = get_scalar_string(branch_mapping, "else") {
            branches.push(ComputeBranch {
                when: None,
                value: parse_expression_string(&else_val)?,
            });
        } else {
            let when_str = get_string(branch_mapping, "when").ok_or_else(|| {
                DatjitError::parse("compute", "branch must have 'when' or 'else'")
            })?;
            let value_str = get_scalar_string(branch_mapping, "value")
                .ok_or_else(|| DatjitError::parse("compute", "branch must have 'value'"))?;
            branches.push(ComputeBranch {
                when: Some(parse_expression_string(&when_str)?),
                value: parse_expression_string(&value_str)?,
            });
        }
    }

    if branches.is_empty() {
        return Err(DatjitError::parse(
            "compute",
            "at least one branch required",
        ));
    }

    Ok(Some(Decorator::Compute(branches)))
}

fn parse_mapping_rule(mapping: &serde_yaml::Mapping) -> Result<Rule, DatjitError> {
    let when_str = get_string(mapping, "when");
    let assert_str = get_string(mapping, "assert")
        .ok_or_else(|| DatjitError::parse("rule", "mapping rule requires 'assert'"))?;
    let error = get_string(mapping, "error");

    let severity = match get_string(mapping, "severity").as_deref() {
        Some("strict") => RuleModifier::Strict,
        Some("warn") => RuleModifier::Warn,
        Some(other) if other.starts_with("probability(") => {
            let p_str = other
                .trim_start_matches("probability(")
                .trim_end_matches(')');
            let p: f64 = p_str
                .parse()
                .map_err(|_| DatjitError::parse("rule", format!("invalid probability: {p_str}")))?;
            RuleModifier::Probability(p)
        }
        Some(other) => {
            return Err(DatjitError::parse(
                "rule",
                format!("unknown severity: {other}"),
            ));
        }
        None => {
            if let Some(prob_val) = mapping.get(yaml_key("probability")) {
                let p = prob_val
                    .as_f64()
                    .ok_or_else(|| DatjitError::parse("rule", "probability must be a number"))?;
                RuleModifier::Probability(p)
            } else {
                RuleModifier::Strict
            }
        }
    };

    let raw_expr = match &when_str {
        Some(w) => format!("if {w} then {assert_str}"),
        None => assert_str.clone(),
    };

    let expression = match &when_str {
        Some(w) => match (parse_comparison(w), parse_comparison(&assert_str)) {
            (Ok(condition), Ok(then)) => RuleExpression::Conditional {
                condition: Box::new(condition),
                then: Box::new(then),
            },
            _ => RuleExpression::Expr(raw_expr.clone()),
        },
        None => parse_rule_expr(&assert_str)?,
    };

    Ok(Rule {
        expression,
        modifier: severity,
        message: error,
        raw_expr: Some(raw_expr),
    })
}

fn parse_cross_row_rule(mapping: &serde_yaml::Mapping) -> Result<Rule, DatjitError> {
    let cross_row_val = mapping
        .get(yaml_key("cross_row"))
        .ok_or_else(|| DatjitError::parse("rule", "missing cross_row key"))?;

    let cr_mapping = cross_row_val
        .as_mapping()
        .ok_or_else(|| DatjitError::parse("cross_row", "expected mapping"))?;

    let entity = get_string(cr_mapping, "entity")
        .ok_or_else(|| DatjitError::parse("cross_row", "missing 'entity'"))?;

    let group_by = get_string(cr_mapping, "group_by");

    let check_str = get_string(cr_mapping, "check")
        .ok_or_else(|| DatjitError::parse("cross_row", "missing 'check'"))?;
    let check = parse_expression_string(&check_str)?;

    let probability = cr_mapping
        .get(yaml_key("probability"))
        .and_then(|v| v.as_f64());

    let on_violation = if let Some(ov_val) = cr_mapping.get(yaml_key("on_violation")) {
        let ov_mapping = ov_val
            .as_mapping()
            .ok_or_else(|| DatjitError::parse("cross_row", "on_violation must be a mapping"))?;

        let error = get_string(ov_mapping, "error");

        let set_fields = if let Some(set_val) = ov_mapping.get(yaml_key("set")) {
            if let Some(set_mapping) = set_val.as_mapping() {
                let mut pairs = Vec::with_capacity(set_mapping.len());
                for (k, v) in set_mapping {
                    if let Some(key_str) = k.as_str() {
                        let field_path = FieldPath::parse(key_str);
                        let raw = yaml_scalar_to_string(v).unwrap_or_else(|| "null".into());
                        let expr = parse_expression_string(&raw)?;
                        pairs.push((field_path, expr));
                    }
                }
                pairs
            } else {
                vec![]
            }
        } else {
            vec![]
        };

        Some(ViolationAction { set_fields, error })
    } else {
        None
    };

    Ok(Rule {
        expression: RuleExpression::CrossRow {
            entity,
            group_by,
            check,
            on_violation,
            probability,
        },
        modifier: RuleModifier::Strict,
        message: None,
        raw_expr: None,
    })
}

/// Parse an expression string via `datjit_core::expr::parse_expr`, propagating
/// syntax errors cleanly.
fn parse_expression_string(input: &str) -> Result<Expression, DatjitError> {
    expr::parse_expr(input.trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use datjit_core::validate::validate_document;

    #[test]
    fn test_minimal_document() {
        let yaml = r#"
domain: test
entities:
  User:
    id: uuid @primary
    name: string
"#;
        let parser = YamlParser;
        let doc = parser.parse(yaml).unwrap();
        assert_eq!(doc.domain, "test");
        assert_eq!(doc.locale, "en-US");
        assert_eq!(doc.entities.len(), 1);

        let user = &doc.entities["User"];
        assert_eq!(user.name, "User");
        assert_eq!(user.fields.len(), 2);
        assert!(user.fields["id"].is_primary());
    }

    #[test]
    fn test_numeric_version_scalar() {
        let yaml = r#"
domain: test
version: 1.0
entities:
  User:
    id: uuid @primary
"#;
        let doc = YamlParser.parse(yaml).unwrap();
        assert_eq!(doc.version.as_deref(), Some("1.0"));
    }

    #[test]
    fn test_volume_validation() {
        let neg = r#"
domain: test
volume:
  User: -5
entities:
  User:
    id: uuid @primary
"#;
        assert!(YamlParser.parse(neg).is_err());

        let reversed = r#"
domain: test
volume:
  User: "100..10"
entities:
  User:
    id: uuid @primary
"#;
        assert!(YamlParser.parse(reversed).is_err());
    }

    #[test]
    fn test_full_document() {
        let yaml = r#"
domain: project_management
version: 0.1.0
seed: 42
locale: en-US

volume:
  User: 200
  Project: 50

enums:
  Priority: [critical, high, medium, low]
  TaskStatus: [backlog, todo, in_progress, review, done, cancelled]

entities:
  User:
    _meta: "@timestamps @soft_delete"
    id: uuid @primary
    name: person.full
    email: email @unique
    role: enum(admin, manager, member, viewer) @dist(5, 15, 70, 10)

  Project:
    id: uuid @primary
    name: string @len(3..60) @searchable
    lead: ->User @filterable
    status: enum(planning, active, paused, completed, archived) @dist(10, 50, 10, 20, 10)

rules:
  - Task.assignee.org == Task.project.org @strict
"#;
        let parser = YamlParser;
        let doc = parser.parse(yaml).unwrap();

        assert_eq!(doc.domain, "project_management");
        assert_eq!(doc.version, Some("0.1.0".into()));
        assert_eq!(doc.seed, Some(42));
        assert_eq!(doc.entities.len(), 2);
        assert!(matches!(doc.volume["User"], VolumeSpec::Exact(200)));
        assert!(matches!(doc.volume["Project"], VolumeSpec::Exact(50)));
        assert_eq!(doc.enums["Priority"].variants.len(), 4);
        assert_eq!(doc.enums["TaskStatus"].variants.len(), 6);
        assert_eq!(doc.entities["User"].fields.len(), 4);
        assert!(doc.entities["User"].fields["email"].is_unique());
        assert!(matches!(
            doc.entities["Project"].fields["lead"].type_expr,
            datjit_core::types::TypeExpr::Reference(
                datjit_core::types::ReferenceType::BelongsTo { .. }
            )
        ));
        assert_eq!(doc.rules.len(), 1);
    }

    #[test]
    fn test_enums_weighted() {
        let yaml = r#"
domain: test
enums:
  Continent:
    - value: NA
      label: "North America"
      weight: 25
    - value: EU
      label: "Europe"
      weight: 30
entities:
  Item:
    id: uuid @primary
"#;
        let doc = YamlParser.parse(yaml).unwrap();
        let continent = &doc.enums["Continent"];
        assert_eq!(continent.variants.len(), 2);
        assert_eq!(continent.variants[0].weight, Some(25.0));
        assert_eq!(continent.variants[1].label, Some("Europe".into()));
    }

    #[test]
    fn test_volume_range() {
        let yaml = r#"
domain: test
volume:
  Order: "4000..6000"
  LineItem: ~
entities:
  Order:
    id: uuid @primary
"#;
        let doc = YamlParser.parse(yaml).unwrap();
        assert!(matches!(doc.volume["Order"], VolumeSpec::Range(4000, 6000)));
        assert!(matches!(doc.volume["LineItem"], VolumeSpec::Inferred));
    }

    #[test]
    fn test_missing_domain() {
        let yaml = r#"
entities:
  User:
    id: uuid @primary
"#;
        assert!(YamlParser.parse(yaml).is_err());
    }

    #[test]
    fn test_types_section() {
        let yaml = r#"
domain: test
types:
  Address:
    line1: address.street
    city: address.city
    zip: address.zip
entities:
  Customer:
    id: uuid @primary
    billing_address: Address
"#;
        let doc = YamlParser.parse(yaml).unwrap();
        assert!(doc.types.contains_key("Address"));
        assert_eq!(doc.types["Address"].fields.len(), 3);
        let billing = &doc.entities["Customer"].fields["billing_address"];
        assert!(
            matches!(billing.type_expr, datjit_core::types::TypeExpr::Named(ref s) if s == "Address")
        );
    }

    #[test]
    fn test_tools_section() {
        let yaml = r#"
domain: test
entities:
  Task:
    id: uuid @primary
tools:
  Task:
    list:
      filters: [project, status]
      sorts: [created_at]
      page_size: 50
    update:
      mutable: [title, status]
    delete: disabled
"#;
        let doc = YamlParser.parse(yaml).unwrap();
        let task_tools = &doc.tools["Task"];
        assert_eq!(task_tools.list.as_ref().unwrap().page_size, Some(50));
        assert!(!task_tools.update.as_ref().unwrap().disabled);
        assert!(task_tools.delete.as_ref().unwrap().disabled);
    }

    #[test]
    fn test_coherence_groups() {
        let yaml = r#"
domain: test
entities:
  Employee:
    _coherence:
      identity: [first_name, last_name, email]
      location: [office, timezone]
    id: uuid @primary
    first_name: person.first
    last_name: person.last
    email: email
    office: string
    timezone: timezone
"#;
        let doc = YamlParser.parse(yaml).unwrap();
        let emp = &doc.entities["Employee"];
        assert_eq!(emp.coherence_groups.len(), 2);
        assert_eq!(emp.coherence_groups["identity"].len(), 3);
        assert_eq!(emp.coherence_groups["location"].len(), 2);
    }

    #[test]
    fn test_parse_triggers() {
        let yaml = r#"
domain: test
entities:
  PRLine:
    _triggers:
      - on: wo
        recompute: [pcbu, project_id, glacct]
      - on: [itemnum, linetype]
        recompute: [cc]
      - on: project_id
        validate: [glacct_rule]
    id: uuid @primary
    wo: string
    pcbu: string
    project_id: string
    glacct: string
    cc: string
    itemnum: string
    linetype: string
"#;
        let doc = YamlParser.parse(yaml).unwrap();
        let pr = &doc.entities["PRLine"];
        assert_eq!(pr.triggers.len(), 3);
        assert_eq!(pr.triggers[0].on, vec!["wo"]);
        assert_eq!(
            pr.triggers[0].recompute,
            vec!["pcbu", "project_id", "glacct"]
        );
    }

    #[test]
    fn test_parse_mcp_tools() {
        let yaml = r#"
domain: test
entities:
  Item:
    id: uuid @primary
mcp_tools:
  load_default_pcbu:
    description: "Load default PCBU from WO"
    input:
      wo_id: string
      plant: string
    output:
      pcbu: string
    kind: lookup
  validate_gl:
    description: "Validate GL string"
    input:
      gl_string: string
    output:
      valid: bool
    kind: validation
"#;
        let doc = YamlParser.parse(yaml).unwrap();
        assert_eq!(doc.mcp_tools.len(), 2);
        assert_eq!(doc.mcp_tools["load_default_pcbu"].kind, McpToolKind::Lookup);
        assert_eq!(doc.mcp_tools["validate_gl"].kind, McpToolKind::Validation);
    }

    #[test]
    fn test_parse_default_chain_and_compute() {
        let yaml = r#"
domain: test
entities:
  PRLine:
    id: uuid @primary
    wo_id: string
    linetype: string
    glacct:
      type: string
      default_chain:
        - wo.gl_acct
        - location.gl_acct
    cc:
      type: string
      compute:
        - when: "starts_with(wo_id, 'L')"
          value: "'999'"
        - when: "linetype == 'STDSERVICE'"
          value: "'392'"
        - else: "'000'"
"#;
        let doc = YamlParser.parse(yaml).unwrap();
        let glacct = &doc.entities["PRLine"].fields["glacct"];
        assert!(glacct.is_default_chain());
        let cc = &doc.entities["PRLine"].fields["cc"];
        assert!(cc.is_computed());
        if let Some(Decorator::Compute(branches)) = cc
            .decorators
            .iter()
            .find(|d| matches!(d, Decorator::Compute(_)))
        {
            assert_eq!(branches.len(), 3);
            assert!(matches!(
                branches[1].when,
                Some(Expression::BinaryOp {
                    op: BinaryOp::Eq,
                    ..
                })
            ));
        } else {
            panic!("expected Compute decorator");
        }
    }

    #[test]
    fn test_parse_mapping_rule_and_cross_row_rule() {
        let yaml = r#"
domain: test
entities:
  PRLine:
    id: uuid @primary
    pr_id: string
    glacct: string
    linetype: string
    x1aeplegal: string
rules:
  - when: "PRLine.linetype == \"MATERIAL\""
    assert: "PRLine.glacct != null"
    error: "GLACCT is required for Material lines"
    severity: strict
  - cross_row:
      entity: PRLine
      group_by: pr_id
      check: "all_equal(x1aeplegal)"
      probability: 0.2
      on_violation:
        error: "Legal entity mismatch"
"#;
        let doc = YamlParser.parse(yaml).unwrap();
        assert_eq!(doc.rules.len(), 2);
        assert!(matches!(
            doc.rules[0].expression,
            RuleExpression::Conditional { .. }
        ));
        assert!(matches!(
            doc.rules[1].expression,
            RuleExpression::CrossRow { .. }
        ));
        validate_document(&doc, None).unwrap();
    }

    #[test]
    fn test_parse_and_validate_new_feature_schemas() {
        // 1. dirty_data
        let dirty_yaml = r#"
domain: test_dirty_data
version: 0.1.0
seed: 42
volume:
  Customer: 12
  Order: 15
entities:
  Customer:
    _meta: "@dirty(rate=0.3, typo, case, null, duplicate)"
    id: uuid @primary
    name: person.full
    email: email @unique @dirty(rate=0.4, typo, whitespace)
    city: address.city
    signup_date: datetime @dirty(rate=0.5, format_mix)
    status: enum(active, inactive, banned)
  Order:
    id: uuid @primary
    customer: ->Customer
    sku: string @pattern("SKU-{AA}-{0000}")
    note: text.sentence @dirty(rate=0.5, whitespace, null)
    total: float @range(5..500)
"#;
        let doc = YamlParser.parse(dirty_yaml).unwrap();
        validate_document(&doc, None).unwrap();
        assert!(matches!(
            doc.entities["Customer"].meta.first(),
            Some(Decorator::Dirty { rate: Some(_), kinds }) if kinds.len() == 4
        ));

        // 2. indexes
        let indexes_yaml = r#"
domain: test_indexes
version: 0.1.0
seed: 42
volume:
  Org: 2
  User: 3
entities:
  Org:
    id: uuid @primary
    name: company.name
  User:
    id: uuid @primary
    email: email @unique
    org: ->Org
    created_at: datetime
    _indexes:
      by_email:
        fields: [email]
        unique: true
      by_org_recent:
        fields: [org, created_at]
        where: "deleted_at IS NULL"
        method: btree
"#;
        let doc = YamlParser.parse(indexes_yaml).unwrap();
        validate_document(&doc, None).unwrap();
        let user_idxs = &doc.entities["User"].indexes;
        // 2 manual + 1 inferred (`idx_user_org`); `email` manual wins over inferred
        assert_eq!(user_idxs.len(), 3);
        assert_eq!(user_idxs[0].source, IndexSource::Manual);
        assert_eq!(user_idxs[1].source, IndexSource::Manual);
        assert_eq!(user_idxs[2].source, IndexSource::Inferred);
        assert_eq!(user_idxs[2].name, "idx_user_org");

        // 3. json_type
        let json_yaml = r#"
domain: test_json_type
version: 0.1.0
seed: 42
volume:
  Event: 12
entities:
  Event:
    id: uuid @primary
    payload: json
    metadata: object
    samples: "[json] @count(2..4)"
    attributes: "{string: json}"
    extra: json?
"#;
        let doc = YamlParser.parse(json_yaml).unwrap();
        validate_document(&doc, None).unwrap();
        assert_eq!(
            doc.entities["Event"].fields["payload"].type_expr,
            datjit_core::types::TypeExpr::Primitive(datjit_core::types::PrimitiveType::Json)
        );
        assert_eq!(
            doc.entities["Event"].fields["metadata"].type_expr,
            datjit_core::types::TypeExpr::Primitive(datjit_core::types::PrimitiveType::Json)
        );

        // 4. polymorphic
        let poly_yaml = r#"
domain: test_polymorphic
version: 0.1.0
seed: 42
volume:
  User: 5
  Org: 5
  Comment: 8
entities:
  User:
    id: uuid @primary
    name: person.full
  Org:
    id: uuid @primary
    name: string
  Comment:
    id: uuid @primary
    body: string
    author: "->User | ->Org"
"#;
        let doc = YamlParser.parse(poly_yaml).unwrap();
        validate_document(&doc, None).unwrap();
        let comment = &doc.entities["Comment"];
        assert!(comment.fields.contains_key("author_type"));
        assert_eq!(
            comment.fields["author"].discriminator.as_deref(),
            Some("author_type")
        );

        // 5. profiles
        let profiles_yaml = r#"
domain: test_profiles
version: 0.1.0
seed: 42
volume:
  Account: 8
entities:
  Account:
    id: uuid @primary
    motto: string @profile(realistic)
    balance: decimal(10, 2) @range(0..10000)
"#;
        let doc = YamlParser.parse(profiles_yaml).unwrap();
        validate_document(&doc, None).unwrap();

        // 6. scalar_arrays
        let arrays_yaml = r#"
domain: test_scalar_arrays
version: 0.1.0
seed: 42
volume:
  Sample: 12
entities:
  Sample:
    id: uuid @primary
    scores: "[int] @count(2..4)"
    labels: "[string] @count(2..4)"
    counts: "{string: int}"
"#;
        let doc = YamlParser.parse(arrays_yaml).unwrap();
        validate_document(&doc, None).unwrap();

        // 7. schema_fidelity
        let fidelity_yaml = r#"
domain: schema_fidelity
version: 0.1.0
seed: 42
locale: en-US
volume:
  User: 8
  Plant: 4
  Material: 6
  PurchaseOrder: 12
entities:
  User:
    id: uuid @primary
    custom_userid: string @pattern("U-{0000}") @unique
    displayname: person.full
  Plant:
    id: uuid @primary
    plant_code: string @pattern("PL-{000}") @unique
  Material:
    id: uuid @primary
    shorttext: enum(ELEC, FOOD, TOOL, MISC)
    commodity: string @map(shorttext, ELEC=Electronics, FOOD=Groceries, TOOL=Hardware, default=General)
  PurchaseOrder:
    id: uuid @primary
    supervisorid: ->User
    supervisorname: string @lookup(supervisorid, displayname)
    requester: ->User.custom_userid
    plant: ->Plant @coverage(all)
    creation: date @range(2024-01-01..2024-06-30)
    delivery: date @after(creation, 3..60) @render(text)
    netamount: int @range(50..250000) @dist(lognormal) @render(text)
    supervisorauthamt: int @range(50..250000) @min(netamount) @render(text)
"#;
        let doc = YamlParser.parse(fidelity_yaml).unwrap();
        validate_document(&doc, None).unwrap();

        // 8. time_series
        let ts_yaml = r#"
domain: test_time_series
version: 0.1.0
seed: 42
volume:
  Metric: 24
  Control: 5
enums:
  OrderStatus: [pending, shipped, delivered, cancelled]
entities:
  Metric:
    id: uuid @primary
    ts: datetime @series(start=2026-01-01T00:00:00Z, interval=1m, jitter=10s)
    day: date @series(start=2026-01-01, interval=1d)
    value: float @walk(start=100, drift=0.5, volatility=2.5, min=0, max=200)
    count: int @walk(start=10, drift=2, volatility=3, min=0, max=500)
    status: OrderStatus @chain("pending>shipped:0.8, pending>cancelled:0.2, shipped>delivered:1.0", start=pending)
  Control:
    id: uuid @primary
    name: string
    score: int @range(0..100)
"#;
        let doc = YamlParser.parse(ts_yaml).unwrap();
        validate_document(&doc, None).unwrap();

        // 9. LLM config + field/entity decorators
        let llm_yaml = r#"
domain: test_llm_openai
version: 0.1.0
seed: 42
generation:
  llm:
    provider: lmstudio
    endpoint: http://localhost:1234/v1
    model: zai-org/glm-4.7-flash
    temperature: 0.5
    timeout_secs: 90
    max_tokens: 4000
volume:
  Startup: 5
  Investor: 3
entities:
  Investor:
    _meta: '@llm("Generate a realistic venture capital investor")'
    id: uuid @primary
    name: person.full
    firm: company.name
  Startup:
    id: uuid @primary
    name: 'string @llm("Invent a creative startup name, one or two words") @unique'
    pitch: 'string @llm("Write a one-sentence startup elevator pitch", temperature: 1.0)'
    lead_investor: ->Investor
"#;
        let doc = YamlParser.parse(llm_yaml).unwrap();
        validate_document(&doc, None).unwrap();
        let llm = doc.generation.llm.as_ref().unwrap();
        assert_eq!(llm.provider.as_deref(), Some("lmstudio"));
        assert_eq!(llm.timeout_secs, Some(90));
        assert_eq!(llm.max_tokens, Some(4000));
    }

    #[test]
    fn test_rule_email_with_at_strict_and_arithmetic_fallback() {
        let yaml = r#"
domain: test_rules_edge
entities:
  User:
    id: uuid @primary
    email: email
  Order:
    id: uuid @primary
    price: float
    qty: int
    total: float
rules:
  - 'User.email != "admin@strict.com"'
  - 'User.email != "admin@warn.com" @warn'
  - 'Order.total == Order.price * Order.qty @strict'
  - assert: "Order.total > 0"
    probability: 0.75
"#;
        let doc = YamlParser.parse(yaml).unwrap();
        validate_document(&doc, None).unwrap();
        assert_eq!(doc.rules.len(), 4);

        // Rule 1: `@strict` inside email literal must NOT be stripped!
        assert_eq!(
            doc.rules[0].raw_expr.as_deref(),
            Some(r#"User.email != "admin@strict.com""#)
        );
        assert_eq!(doc.rules[0].modifier, RuleModifier::Strict);
        assert!(matches!(
            &doc.rules[0].expression,
            RuleExpression::Comparison {
                right: RuleOperand::String(s),
                ..
            } if s == "admin@strict.com"
        ));

        // Rule 2: trailing `@warn` outside quotes stripped, `@warn` inside quotes preserved
        assert_eq!(
            doc.rules[1].raw_expr.as_deref(),
            Some(r#"User.email != "admin@warn.com""#)
        );
        assert_eq!(doc.rules[1].modifier, RuleModifier::Warn);

        // Rule 3: arithmetic RHS falls back cleanly to RuleExpression::Expr
        assert_eq!(
            doc.rules[2].expression,
            RuleExpression::Expr("Order.total == Order.price * Order.qty".into())
        );

        // Rule 4: top-level probability key honored on mapping rule
        assert_eq!(doc.rules[3].modifier, RuleModifier::Probability(0.75));
    }

    #[test]
    fn test_invalid_rules_and_malformed_compute_rejected() {
        let bad_rule_item = r#"
domain: test
entities:
  User:
    id: uuid @primary
rules:
  - 12345
"#;
        assert!(YamlParser.parse(bad_rule_item).is_err());

        let unknown_rule_map = r#"
domain: test
entities:
  User:
    id: uuid @primary
rules:
  - unknown_key: foo
"#;
        assert!(YamlParser.parse(unknown_rule_map).is_err());

        let bad_compute = r#"
domain: test
entities:
  User:
    id: uuid @primary
    tier:
      type: string
      compute:
        - when: "age >="
          value: "'ok'"
"#;
        assert!(YamlParser.parse(bad_compute).is_err());
    }

    #[test]
    fn test_signed_and_invalid_seed_parsing() {
        let neg_top = r#"
domain: test
seed: -42
entities:
  User:
    id: uuid @primary
"#;
        let doc = YamlParser.parse(neg_top).unwrap();
        assert_eq!(doc.seed, Some((-42_i64) as u64));
        assert_eq!(doc.generation.seed, Some((-42_i64) as u64));

        let neg_gen = r#"
domain: test
generation:
  seed: -7
entities:
  User:
    id: uuid @primary
"#;
        let doc2 = YamlParser.parse(neg_gen).unwrap();
        assert_eq!(doc2.generation.seed, Some((-7_i64) as u64));

        for bad in [
            "domain: test\nseed: not_an_int\nentities:\n  User:\n    id: uuid\n",
            "domain: test\nseed: 3.14\nentities:\n  User:\n    id: uuid\n",
            "domain: test\ngeneration:\n  seed: true\nentities:\n  User:\n    id: uuid\n",
        ] {
            let err = YamlParser.parse(bad).unwrap_err();
            assert!(
                matches!(err, DatjitError::Parse { .. }),
                "expected parse error for {bad:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn test_unknown_delete_strategy_and_mcp_tool_kind_rejected() {
        let bad_delete = r#"
domain: test
entities:
  User:
    id: uuid @primary
tools:
  User:
    delete:
      strategy: archive
"#;
        let err = YamlParser.parse(bad_delete).unwrap_err();
        assert!(err.to_string().contains("unknown delete strategy"));

        let bad_mcp = r#"
domain: test
entities:
  User:
    id: uuid @primary
mcp_tools:
  do_thing:
    kind: teleport
    description: bad kind
"#;
        let err = YamlParser.parse(bad_mcp).unwrap_err();
        assert!(err.to_string().contains("unknown kind"));
    }
}
