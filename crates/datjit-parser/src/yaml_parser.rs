use indexmap::IndexMap;
use serde_yaml::Value as YamlValue;

use datjit_core::error::DatjitError;
use datjit_core::expr::{normalize_if_then, parse_expr};
use datjit_core::kinds::holds_text;
use datjit_core::model::decorator::{ComputeBranch, FieldPath};
use datjit_core::model::mcp_tool::{McpToolDef, McpToolKind};
use datjit_core::model::rule::ViolationAction;
use datjit_core::model::trigger::Trigger;
use datjit_core::model::*;
use datjit_core::normalize::normalize_document;
use datjit_core::ports::DdlParser;
use datjit_core::types::TypeExpr;

use crate::block::{entries, scalar_text, Block};
use crate::decorator_parser::{
    parse_decorators, parse_text_field_decorators, split_type_and_decorators_checked,
};
use crate::index_parser::parse_indexes;
use crate::type_parser::{parse_type, split_top_level};
use crate::yaml_guard::check_yaml;

pub struct YamlParser;

const DOCUMENT_KEYS: &[&str] = &[
    "domain",
    "version",
    "seed",
    "locale",
    "volume",
    "generation",
    "enums",
    "types",
    "entities",
    "rules",
    "tools",
    "mcp_tools",
    "x-*",
];

impl DdlParser for YamlParser {
    fn parse(&self, input: &str) -> Result<DdlDocument, DatjitError> {
        check_yaml(input)?;
        let yaml: YamlValue =
            serde_yaml::from_str(input).map_err(|e| DatjitError::parse("yaml", e.to_string()))?;
        if !yaml.is_mapping() {
            return Err(DatjitError::parse("root", "expected YAML mapping at root"));
        }
        let root = Block::open(&yaml, "root", DOCUMENT_KEYS)?;

        let domain = root
            .text("domain")?
            .ok_or_else(|| root.error("missing required field: domain"))?;

        let mut doc = DdlDocument::new(domain);
        doc.version = root.text("version")?;
        doc.seed = parse_seed(&root)?;
        if let Some(locale) = root.text("locale")? {
            doc.locale = locale;
        }
        if let Some(volume) = root.get("volume") {
            doc.volume = parse_volume(volume)?;
        }
        if let Some(generation) = root.get("generation") {
            doc.generation = parse_generation_config(generation)?;
        }
        if doc.generation.seed.is_none() {
            doc.generation.seed = doc.seed;
        }
        if let Some(enums) = root.get("enums") {
            doc.enums = parse_enums(enums)?;
        }
        if let Some(types) = root.get("types") {
            doc.types = parse_types(types)?;
        }
        if let Some(entities) = root.get("entities") {
            doc.entities = parse_entities(entities)?;
        }
        if let Some(rules) = root.list("rules")? {
            let parse = |rule| parse_rule(rule, &doc.entities);
            doc.rules = rules.iter().map(parse).collect::<Result<_, _>>()?;
        }
        if let Some(tools) = root.get("tools") {
            doc.tools = parse_tools(tools)?;
        }
        if let Some(mcp_tools) = root.get("mcp_tools") {
            doc.mcp_tools = parse_mcp_tools(mcp_tools)?;
        }

        // Idempotent passes: discriminators, reverse references, bare words, inferred indexes.
        normalize_document(&mut doc);
        datjit_core::plan::check_type_use(&doc)?;

        Ok(doc)
    }
}

fn parse_seed(block: &Block) -> Result<Option<u64>, DatjitError> {
    let Some(value) = block.get("seed") else {
        return Ok(None);
    };
    if let Some(seed) = value.as_u64() {
        return Ok(Some(seed));
    }
    if let Some(seed) = value.as_i64() {
        return Ok(Some(seed as u64));
    }
    match value.as_str() {
        Some(text) => datjit_core::util::parse_seed_str(text)
            .map(Some)
            .map_err(|e| block.error(e.to_string())),
        None => Err(block.error("invalid seed: expected integer")),
    }
}

fn parse_volume(value: &YamlValue) -> Result<IndexMap<String, VolumeSpec>, DatjitError> {
    let mut result = IndexMap::new();
    for (name, v) in entries(value, "volume")? {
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
    let block = Block::open(
        value,
        "generation",
        &[
            "seed",
            "locale",
            "locales",
            "null_strategy",
            "id_format",
            "date_format",
            "currency_format",
            "llm",
        ],
    )?;

    let mut cfg = GenerationConfig {
        seed: parse_seed(&block)?,
        ..GenerationConfig::default()
    };
    if let Some(locale) = block.text("locale")? {
        cfg.locale = locale;
    }
    if let Some(locales) = block.get("locales") {
        let at = block.at("locales");
        let mut weights = IndexMap::new();
        for (locale, weight) in entries(locales, &at)? {
            let weight = weight
                .as_u64()
                .and_then(|w| u32::try_from(w).ok())
                .ok_or_else(|| {
                    DatjitError::parse(
                        at.as_str(),
                        format!("weight of {locale} must be a non-negative integer"),
                    )
                })?;
            weights.insert(locale.to_string(), weight);
        }
        cfg.locales = Some(weights);
    }
    if let Some(strategy) = block.text("null_strategy")? {
        cfg.null_strategy = match strategy.as_str() {
            "realistic" => NullStrategy::Realistic,
            "never" => NullStrategy::Never,
            "sparse" => NullStrategy::Sparse,
            _ => return Err(block.error(format!("unknown null_strategy: {strategy}"))),
        };
    }
    if let Some(format) = block.text("id_format")? {
        cfg.id_format = match format.as_str() {
            "uuid" => IdFormat::Uuid,
            "sequential" => IdFormat::Sequential,
            "cuid" => IdFormat::Cuid,
            "ulid" => IdFormat::Ulid,
            _ => return Err(block.error(format!("unknown id_format: {format}"))),
        };
    }
    if let Some(format) = block.text("date_format")? {
        cfg.date_format = format;
    }
    if let Some(format) = block.text("currency_format")? {
        cfg.currency_format = match format.as_str() {
            "decimal" => CurrencyFormat::Decimal,
            "integer_cents" => CurrencyFormat::IntegerCents,
            _ => return Err(block.error(format!("unknown currency_format: {format}"))),
        };
    }
    if let Some(llm) = block.get("llm") {
        cfg.llm = Some(parse_llm_config(llm)?);
    }
    Ok(cfg)
}

fn parse_llm_config(value: &YamlValue) -> Result<LlmConfig, DatjitError> {
    let block = Block::open(
        value,
        "generation.llm",
        &[
            "provider",
            "endpoint",
            "model",
            "api_key",
            "temperature",
            "timeout_secs",
            "max_tokens",
        ],
    )?;
    Ok(LlmConfig {
        provider: block.text("provider")?,
        endpoint: block.text("endpoint")?,
        model: block.text("model")?,
        api_key: block.text("api_key")?,
        temperature: block.number("temperature")?,
        timeout_secs: block.integer("timeout_secs")?,
        max_tokens: block.size("max_tokens")?,
    })
}

fn parse_enums(value: &YamlValue) -> Result<IndexMap<String, EnumDef>, DatjitError> {
    let mut result = IndexMap::new();
    for (name, variants) in entries(value, "enums")? {
        let at = format!("enums.{name}");
        let variants = variants
            .as_sequence()
            .ok_or_else(|| DatjitError::parse(at.as_str(), "expected a list of values"))?
            .iter()
            .map(|variant| parse_enum_variant(variant, &at))
            .collect::<Result<_, _>>()?;
        let name = name.to_string();
        result.insert(name.clone(), EnumDef { name, variants });
    }
    Ok(result)
}

fn parse_enum_variant(value: &YamlValue, at: &str) -> Result<EnumVariant, DatjitError> {
    if let Some(value) = scalar_text(value) {
        return Ok(EnumVariant::simple(value));
    }
    let block = Block::open(value, at, &["value", "label", "weight", "description"])?;
    Ok(EnumVariant {
        value: block.required_text("value")?,
        label: block.text("label")?,
        weight: block.number("weight")?,
        description: block.text("description")?,
    })
}

fn parse_types(value: &YamlValue) -> Result<IndexMap<String, TypeDef>, DatjitError> {
    let mut result = IndexMap::new();
    for (name, body) in entries(value, "types")? {
        let mut fields = IndexMap::new();
        for (field, spec) in entries(body, &format!("types.{name}"))? {
            fields.insert(field.to_string(), parse_field(field, spec)?);
        }
        let name = name.to_string();
        result.insert(name.clone(), TypeDef { name, fields });
    }
    Ok(result)
}

fn parse_entities(value: &YamlValue) -> Result<IndexMap<String, Entity>, DatjitError> {
    let mut result = IndexMap::new();
    for (name, body) in entries(value, "entities")? {
        let at = format!("entities.{name}");
        let mut entity = Entity::new(name);
        for (key, spec) in entries(body, &at)? {
            let is_block = matches!(key, "_meta" | "_coherence" | "_triggers" | "_indexes");
            if is_block && spec.is_null() {
                continue;
            }
            let at = format!("{at}.{key}");
            match key {
                "_meta" => entity.meta = parse_meta(spec, &at)?,
                "_coherence" => {
                    let groups = Block::open_any(spec, at.as_str())?;
                    for (group, _) in entries(spec, &at)? {
                        let members = groups.texts(group)?.unwrap_or_default();
                        entity.coherence_groups.insert(group.to_string(), members);
                    }
                }
                "_triggers" => entity.triggers = parse_triggers(spec, &at)?,
                "_indexes" => entity.indexes = parse_indexes(name, spec)?,
                field => {
                    entity
                        .fields
                        .insert(field.to_string(), parse_field(field, spec)?);
                }
            }
        }
        result.insert(name.to_string(), entity);
    }
    Ok(result)
}

fn parse_meta(value: &YamlValue, at: &str) -> Result<Vec<Decorator>, DatjitError> {
    let error = |message: String| DatjitError::parse(at, message);
    let text = value
        .as_str()
        .ok_or_else(|| error("expected a string of decorators".into()))?;
    let (rest, decorators) =
        split_type_and_decorators_checked(text).map_err(|e| error(e.to_string()))?;
    if !rest.is_empty() {
        return Err(error(format!("expected only decorators, found {rest:?}")));
    }
    parse_decorators(&decorators).map_err(|e| error(e.to_string()))
}

/// Parse a field from its string form (`type @decorators`) or its mapping form.
fn parse_field(name: &str, value: &YamlValue) -> Result<Field, DatjitError> {
    let at = format!("field.{name}");
    let block = if value.is_mapping() {
        Some(Block::open(
            value,
            at.as_str(),
            &[
                "type",
                "label",
                "description",
                "default_chain",
                "when",
                "fallback",
                "compute",
            ],
        )?)
    } else {
        None
    };
    let spec = match (&block, value.as_str()) {
        (Some(block), _) => block.required_text("type")?,
        (None, Some(spec)) => spec.to_string(),
        (None, None) => return Err(DatjitError::parse(at, "expected string or mapping")),
    };

    let located = |e: DatjitError| DatjitError::parse(at.as_str(), e.to_string());
    let (type_str, decorators) = split_type_and_decorators_checked(&spec).map_err(located)?;
    let mut field = Field::new(name, parse_type(&type_str).map_err(located)?);
    field.decorators = if holds_text(&field.type_expr) {
        parse_text_field_decorators(&decorators)
    } else {
        parse_decorators(&decorators)
    }
    .map_err(located)?;

    if let Some(block) = block {
        field.label = block.text("label")?;
        field.description = block.text("description")?;
        let ty = &field.type_expr;
        field.decorators.extend(parse_default_chain(&block, ty)?);
        field.decorators.extend(parse_compute(&block, ty)?);
    }
    Ok(field)
}

/// Parse the expression for a value of type `ty`. A field that holds text takes numbers as
/// they are written, so that `"007"`, `"1.50"` and `"555-1234"` are not calculated.
fn parse_value(text: &str, ty: Option<&TypeExpr>) -> Result<Expression, DatjitError> {
    let has_syntax = |c: char| c.is_alphabetic() || "_'\"[]".contains(c);
    let source = text.trim();
    let is_number = source.starts_with(|c: char| c.is_ascii_digit() || "+-.".contains(c))
        && source.parse::<f64>().is_ok_and(f64::is_finite);
    if ty.is_some_and(holds_text) && (is_number || !source.contains(has_syntax)) {
        return Ok(Expression::Literal(LiteralValue::String(text.into())));
    }
    parse_expr(source)
}

fn parse_default_chain(block: &Block, ty: &TypeExpr) -> Result<Option<Decorator>, DatjitError> {
    let Some(sources) = block.texts("default_chain")? else {
        return match ["when", "fallback"].into_iter().find(|key| block.has(key)) {
            Some(key) => Err(block.error(format!("'{key}' needs a default_chain"))),
            None => Ok(None),
        };
    };
    if sources.is_empty() {
        return Err(block.error("default_chain needs at least one source"));
    }
    let when = block.text("when")?;
    let fallback = block.text("fallback")?;
    Ok(Some(Decorator::DefaultChain {
        sources: sources.iter().map(|s| FieldPath::parse(s)).collect(),
        when: when.map(|text| parse_expr(text.trim())).transpose()?,
        fallback: fallback
            .map(|text| parse_value(&text, Some(ty)))
            .transpose()?,
    }))
}

fn parse_compute(block: &Block, ty: &TypeExpr) -> Result<Option<Decorator>, DatjitError> {
    let Some(items) = block.list("compute")? else {
        return Ok(None);
    };
    if items.is_empty() {
        return Err(block.error("compute needs at least one branch"));
    }
    let mut branches = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let branch = Block::open(item, block.at("compute"), &["when", "value", "else"])?;
        let result = |key: &str| {
            if !branch.has(key) {
                return Err(branch.error(format!("branch must have '{key}'")));
            }
            let text = branch.text(key)?.unwrap_or_else(|| "null".into());
            parse_value(&text, Some(ty))
        };
        if !branch.has("else") {
            let when = branch
                .text("when")?
                .ok_or_else(|| branch.error("branch must have 'when' or 'else'"))?;
            branches.push(ComputeBranch {
                when: Some(parse_expr(when.trim())?),
                value: result("value")?,
            });
        } else if branch.has("when") || branch.has("value") {
            return Err(branch.error("'else' cannot be combined with 'when' or 'value'"));
        } else if i + 1 < items.len() {
            return Err(branch.error("'else' must be the last branch"));
        } else {
            branches.push(ComputeBranch {
                when: None,
                value: result("else")?,
            });
        }
    }
    Ok(Some(Decorator::Compute(branches)))
}

fn parse_rule(value: &YamlValue, entities: &IndexMap<String, Entity>) -> Result<Rule, DatjitError> {
    if let Some(text) = value.as_str() {
        let (source, modifier) = strip_trailing_rule_modifier(text.trim())?;
        return Ok(Rule {
            expression: parse_rule_expr(source)?,
            modifier,
            message: None,
            raw_expr: Some(source.to_string()),
        });
    }
    if !value.is_mapping() {
        return Err(DatjitError::parse(
            "rules",
            "rule entry must be a string or mapping",
        ));
    }
    if value.get("cross_row").is_some() {
        let rule = Block::open(value, "rule", &["cross_row"])?;
        return match rule.get("cross_row") {
            Some(body) => parse_cross_row_rule(body, entities),
            None => Err(rule.error("cross_row is empty")),
        };
    }
    parse_mapping_rule(value)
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
        return Ok((prefix, RuleModifier::Probability(parse_probability(inner)?)));
    }

    Err(DatjitError::parse(
        "rule",
        format!("unknown rule modifier {tail} (expected @strict, @warn or @probability(p))"),
    ))
}

fn parse_probability(text: &str) -> Result<f64, DatjitError> {
    text.trim()
        .parse()
        .map_err(|_| DatjitError::parse("rule", format!("invalid probability: {text}")))
}

/// Classify a rule source. Its condition is parsed later, by [`Rule::condition`], so that
/// syntax errors are reported by `validate_document` together with the rule number.
fn parse_rule_expr(source: &str) -> Result<RuleExpression, DatjitError> {
    if source.starts_with("if ") && normalize_if_then(source).is_none() {
        return Err(DatjitError::parse("rule", "conditional missing 'then'"));
    }
    if let Some(fields) = source
        .strip_prefix("unique(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let paths = split_top_level(fields, ',')?;
        return Ok(RuleExpression::UniqueComposite(
            paths.iter().map(|p| FieldPath::parse(p.trim())).collect(),
        ));
    }
    Ok(RuleExpression::Expr(source.to_string()))
}

fn parse_mapping_rule(value: &YamlValue) -> Result<Rule, DatjitError> {
    let block = Block::open(
        value,
        "rule",
        &["when", "assert", "error", "severity", "probability"],
    )?;
    let assertion = block
        .text("assert")?
        .ok_or_else(|| block.error("mapping rule requires 'assert' or 'cross_row'"))?;

    let modifier = match (block.text("severity")?, block.number("probability")?) {
        (Some(_), Some(_)) => {
            return Err(block.error("use either 'severity' or 'probability', not both"));
        }
        (None, None) => RuleModifier::Strict,
        (None, Some(p)) => RuleModifier::Probability(p),
        (Some(severity), None) => match severity.as_str() {
            "strict" => RuleModifier::Strict,
            "warn" => RuleModifier::Warn,
            other => match other
                .strip_prefix("probability(")
                .and_then(|rest| rest.strip_suffix(')'))
            {
                Some(p) => RuleModifier::Probability(parse_probability(p)?),
                None => return Err(block.error(format!("unknown severity: {other}"))),
            },
        },
    };

    let (expression, source) = match block.text("when")? {
        Some(when) => {
            let source = format!("if {when} then {assertion}");
            (RuleExpression::Expr(source.clone()), source)
        }
        None => (parse_rule_expr(assertion.trim())?, assertion),
    };
    Ok(Rule {
        expression,
        modifier,
        message: block.text("error")?,
        raw_expr: Some(source),
    })
}

fn parse_cross_row_rule(
    value: &YamlValue,
    entities: &IndexMap<String, Entity>,
) -> Result<Rule, DatjitError> {
    let block = Block::open(
        value,
        "cross_row",
        &["entity", "group_by", "check", "probability", "on_violation"],
    )?;
    let on_violation = match block.get("on_violation") {
        None => None,
        Some(action) => {
            let action = Block::open(action, block.at("on_violation"), &["set", "error"])?;
            let mut set_fields = Vec::new();
            if let Some(set) = action.get("set") {
                let at = action.at("set");
                for (target, value) in entries(set, &at)? {
                    let text = if value.is_null() {
                        "null".into()
                    } else {
                        scalar_text(value).ok_or_else(|| {
                            DatjitError::parse(at.as_str(), format!("{target}: expected a value"))
                        })?
                    };
                    let target = FieldPath::parse(target);
                    let field = match target.segments.as_slice() {
                        [entity, field] => entities.get(entity).and_then(|e| e.fields.get(field)),
                        _ => None,
                    };
                    let value = parse_value(&text, field.map(|f| &f.type_expr))?;
                    set_fields.push((target, value));
                }
            }
            Some(ViolationAction {
                set_fields,
                error: action.text("error")?,
            })
        }
    };
    Ok(Rule {
        expression: RuleExpression::CrossRow {
            entity: block.required_text("entity")?,
            group_by: block.text("group_by")?,
            check: parse_expr(block.required_text("check")?.trim())?,
            on_violation,
            probability: block.number("probability")?,
        },
        modifier: RuleModifier::Strict,
        message: None,
        raw_expr: None,
    })
}

fn parse_tools(value: &YamlValue) -> Result<IndexMap<String, ToolOverrides>, DatjitError> {
    let mut result = IndexMap::new();
    for (name, body) in entries(value, "tools")? {
        let tools = Block::open(
            body,
            format!("tools.{name}"),
            &["list", "create", "update", "delete"],
        )?;
        let overrides = ToolOverrides {
            list: parse_list_override(&tools)?,
            create: parse_mutation_override(
                &tools,
                "create",
                &["required", "optional", "defaults"],
            )?,
            update: parse_mutation_override(&tools, "update", &["mutable", "immutable"])?,
            delete: parse_delete_override(&tools)?,
        };
        result.insert(name.to_string(), overrides);
    }
    Ok(result)
}

fn is_disabled(value: &YamlValue) -> bool {
    value.as_str() == Some("disabled")
}

fn parse_list_override(tools: &Block) -> Result<Option<ListOverride>, DatjitError> {
    let Some(value) = tools.get("list") else {
        return Ok(None);
    };
    if is_disabled(value) {
        return Ok(Some(ListOverride {
            disabled: true,
            ..ListOverride::default()
        }));
    }
    let block = Block::open(
        value,
        tools.at("list"),
        &["filters", "sorts", "page_size", "max_page_size"],
    )?;
    let list = ListOverride {
        disabled: false,
        filters: block.texts("filters")?,
        sorts: block.texts("sorts")?,
        page_size: block.size("page_size")?,
        max_page_size: block.size("max_page_size")?,
    };
    if list.page_size == Some(0) || list.max_page_size == Some(0) {
        return Err(block.error("page sizes must be at least 1"));
    }
    if matches!((list.page_size, list.max_page_size), (Some(size), Some(max)) if size > max) {
        return Err(block.error("page_size exceeds max_page_size"));
    }
    Ok(Some(list))
}

fn parse_mutation_override(
    tools: &Block,
    key: &str,
    allowed: &[&str],
) -> Result<Option<MutationOverride>, DatjitError> {
    let Some(value) = tools.get(key) else {
        return Ok(None);
    };
    if is_disabled(value) {
        return Ok(Some(MutationOverride {
            disabled: true,
            ..MutationOverride::default()
        }));
    }
    let block = Block::open(value, tools.at(key), allowed)?;
    Ok(Some(MutationOverride {
        disabled: false,
        required: block.texts("required")?,
        optional: block.texts("optional")?,
        mutable: block.texts("mutable")?,
        immutable: block.texts("immutable")?,
        defaults: block.text_map("defaults")?,
    }))
}

fn parse_delete_override(tools: &Block) -> Result<Option<DeleteOverride>, DatjitError> {
    let Some(value) = tools.get("delete") else {
        return Ok(None);
    };
    let strategy = if is_disabled(value) {
        Some("disabled".to_string())
    } else {
        Block::open(value, tools.at("delete"), &["strategy"])?.text("strategy")?
    };
    let (disabled, strategy) = match strategy.as_deref() {
        None => (false, None),
        Some("disabled") => (true, None),
        Some("soft") => (false, Some(DeleteStrategy::Soft)),
        Some("hard") => (false, Some(DeleteStrategy::Hard)),
        Some(other) => {
            return Err(tools.error(format!(
                "unknown delete strategy: {other:?} (expected soft|hard|disabled)"
            )));
        }
    };
    Ok(Some(DeleteOverride { disabled, strategy }))
}

fn parse_triggers(value: &YamlValue, at: &str) -> Result<Vec<Trigger>, DatjitError> {
    value
        .as_sequence()
        .ok_or_else(|| DatjitError::parse(at, "expected a list"))?
        .iter()
        .map(|item| {
            let block = Block::open(item, at, &["on", "recompute", "validate"])?;
            let on = match block.get("on") {
                None => return Err(block.error("trigger missing 'on'")),
                Some(YamlValue::Sequence(_)) => block.texts("on")?.unwrap_or_default(),
                Some(_) => block.text("on")?.into_iter().collect(),
            };
            Ok(Trigger {
                on,
                recompute: block.texts("recompute")?.unwrap_or_default(),
                validate: block.texts("validate")?.unwrap_or_default(),
            })
        })
        .collect()
}

fn parse_mcp_tools(value: &YamlValue) -> Result<IndexMap<String, McpToolDef>, DatjitError> {
    let mut result = IndexMap::new();
    for (name, body) in entries(value, "mcp_tools")? {
        let block = Block::open(
            body,
            format!("mcp_tools.{name}"),
            &["description", "input", "output", "kind"],
        )?;
        let kind = match block.text("kind")?.as_deref() {
            None | Some("action") => McpToolKind::Action,
            Some("lookup") => McpToolKind::Lookup,
            Some("validation") => McpToolKind::Validation,
            Some("dropdown") => McpToolKind::Dropdown,
            Some(other) => {
                return Err(block.error(format!(
                    "unknown kind for {name}: {other:?} (expected lookup|validation|dropdown|action)"
                )));
            }
        };
        let tool = McpToolDef {
            name: name.to_string(),
            description: block.text("description")?.unwrap_or_default(),
            input: block.text_map("input")?.unwrap_or_default(),
            output: block.text_map("output")?.unwrap_or_default(),
            kind,
        };
        result.insert(name.to_string(), tool);
    }
    Ok(result)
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
        assert_eq!(
            doc.rules[0].expression,
            RuleExpression::Expr(
                r#"if PRLine.linetype == "MATERIAL" then PRLine.glacct != null"#.into()
            )
        );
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
        assert_eq!(
            doc.rules[0].expression,
            RuleExpression::Expr(r#"User.email != "admin@strict.com""#.into())
        );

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
