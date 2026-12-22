//! Pure canonical rendering of types, decorators, and volume specs back to DDL strings.

use crate::expr::{escape_quoted_string, render_expr, render_float};
use crate::model::{
    BoundTarget, CountSpec, Decorator, Distribution, Field, LiteralValue, PatternKind, RangeValue,
    VolumeSpec,
};
use crate::types::{CompoundType, EnumRef, PrimitiveType, ReferenceType, SemanticType, TypeExpr};

/// Render a [`TypeExpr`] into its canonical DDL string representation.
pub fn render_type(ty: &TypeExpr) -> String {
    match ty {
        TypeExpr::Primitive(p) => render_primitive(p),
        TypeExpr::Semantic(st) => render_semantic(st),
        TypeExpr::Enum(EnumRef::Inline(vals)) => format!("enum({})", render_words(vals)),
        TypeExpr::Enum(EnumRef::Named(name)) | TypeExpr::Named(name) => name.clone(),
        TypeExpr::Reference(r) => render_reference(r),
        TypeExpr::Compound(c) => match c {
            CompoundType::List(inner) => format!("[{}]", render_type(inner)),
            CompoundType::Map(k, v) => format!("{{{}: {}}}", render_type(k), render_type(v)),
            CompoundType::Tuple(elems) => {
                let parts: Vec<String> = elems.iter().map(render_type).collect();
                format!("({})", parts.join(", "))
            }
            CompoundType::Nullable(inner) => match inner.as_ref() {
                TypeExpr::Compound(CompoundType::Union(_)) => format!("({})?", render_type(inner)),
                _ => format!("{}?", render_type(inner)),
            },
            CompoundType::Union(variants) => {
                let parts: Vec<String> = variants.iter().map(render_type).collect();
                parts.join(" | ")
            }
        },
    }
}

/// Render a bare word, quoted when its text would otherwise read as something else.
pub(crate) fn render_word(word: &str) -> String {
    let is_plain = !word.is_empty()
        && word.trim().len() == word.len()
        && !word.contains([
            ',', '"', '\'', '(', ')', '[', ']', '{', '}', '=', ':', '\\', '\n',
        ]);
    if is_plain {
        word.to_string()
    } else {
        format!("\"{}\"", escape_quoted_string(word))
    }
}

/// Escape the double quotes of a pattern. All other escapes belong to the pattern itself.
fn escape_pattern(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.extend([c].into_iter().chain(chars.next())),
            _ => out.push(c),
        }
    }
    out
}

fn render_words(words: &[String]) -> String {
    let words: Vec<String> = words.iter().map(|w| render_word(w)).collect();
    words.join(", ")
}

/// Render the type of `field` as written: a reverse has-many is `[Post]` or `[Post.author]`,
/// not `->[Post]`.
pub fn render_field_type(field: &Field) -> String {
    let rendered = render_type(&field.type_expr);
    match (&field.inverse_field, rendered.strip_prefix("->")) {
        (Some(inverse), Some(list)) if field.is_inverse_named => {
            list.replacen(']', &format!(".{inverse}]"), 1)
        }
        (Some(_), Some(list)) => list.to_string(),
        _ => rendered,
    }
}

fn render_primitive(p: &PrimitiveType) -> String {
    match p {
        PrimitiveType::String(None) => "string".into(),
        PrimitiveType::String(Some(n)) => format!("string({n})"),
        PrimitiveType::Int(None) => "int".into(),
        PrimitiveType::Int(Some(b)) => format!("int({b})"),
        PrimitiveType::Float(None) => "float".into(),
        PrimitiveType::Float(Some(b)) => format!("float({b})"),
        PrimitiveType::Decimal(prec, scale) => format!("decimal({prec}, {scale})"),
        PrimitiveType::Bool => "bool".into(),
        PrimitiveType::DateTime => "datetime".into(),
        PrimitiveType::Date => "date".into(),
        PrimitiveType::Time => "time".into(),
        PrimitiveType::Duration => "duration".into(),
        PrimitiveType::Uuid => "uuid".into(),
        PrimitiveType::Bytes(None) => "bytes".into(),
        PrimitiveType::Bytes(Some(n)) => format!("bytes({n})"),
        PrimitiveType::Null => "null".into(),
        PrimitiveType::Any => "any".into(),
        PrimitiveType::Json => "json".into(),
    }
}

fn render_semantic(st: &SemanticType) -> String {
    let base = st.full_name();
    if st.params.is_empty() {
        base
    } else {
        format!("{base}({})", st.params.join(", "))
    }
}

fn render_reference(r: &ReferenceType) -> String {
    match r {
        ReferenceType::BelongsTo {
            target,
            target_field,
            optional,
        } => {
            let mut out = format!("->{target}");
            if let Some(tf) = target_field {
                out.push('.');
                out.push_str(tf);
            }
            if *optional {
                out.push('?');
            }
            out
        }
        ReferenceType::SelfRef {
            target_field,
            optional,
        } => {
            let mut out = String::from("->self");
            if let Some(tf) = target_field {
                out.push('.');
                out.push_str(tf);
            }
            if *optional {
                out.push('?');
            }
            out
        }
        ReferenceType::HasMany {
            target,
            target_field,
        } => match target_field {
            Some(tf) => format!("->[{target}.{tf}]"),
            None => format!("->[{target}]"),
        },
        ReferenceType::ManyToMany {
            target,
            target_field,
        } => match target_field {
            Some(tf) => format!("<->{target}.{tf}"),
            None => format!("<->{target}"),
        },
        ReferenceType::Polymorphic { targets } => targets
            .iter()
            .map(|t| format!("->{t}"))
            .collect::<Vec<_>>()
            .join(" | "),
    }
}

/// Render a slice of decorators to canonical strings preserving declaration order.
pub fn render_decorators(decs: &[Decorator]) -> Vec<String> {
    decs.iter().map(render_decorator).collect()
}

/// Render a single [`Decorator`] to its canonical `@name` / `@name(args)` string.
pub fn render_decorator(dec: &Decorator) -> String {
    match dec {
        Decorator::Auto => "@auto".into(),
        Decorator::Unique => "@unique".into(),
        Decorator::Primary => "@primary".into(),
        Decorator::Id => "@id".into(),
        Decorator::Index => "@index".into(),
        Decorator::Immutable => "@immutable".into(),
        Decorator::Internal => "@internal".into(),
        Decorator::Range {
            lo,
            hi,
            lo_exclusive,
            hi_exclusive,
        } => {
            let sep = match (lo_exclusive, hi_exclusive) {
                (true, true) => "<..<",
                (true, false) => "<..",
                (false, true) => "..<",
                (false, false) => "..",
            };
            format!(
                "@range({}{sep}{})",
                render_range_val(lo),
                render_range_val(hi)
            )
        }
        Decorator::Min { value, exclusive } => {
            let name = if *exclusive { "@emin" } else { "@min" };
            format!("{name}({})", render_bound_target(value))
        }
        Decorator::Max { value, exclusive } => {
            let name = if *exclusive { "@emax" } else { "@max" };
            format!("{name}({})", render_bound_target(value))
        }
        Decorator::Len(lo, hi) => {
            if lo == hi {
                format!("@len({lo})")
            } else {
                format!("@len({lo}..{hi})")
            }
        }
        Decorator::Pattern(PatternKind::Regex(s) | PatternKind::Template(s)) => {
            format!("@pattern(\"{}\")", escape_pattern(s))
        }
        Decorator::Values(vals) => format!("@values({})", render_words(vals)),
        Decorator::MultipleOf(step) => format!("@multiple_of({step})"),
        Decorator::UniqueItems => "@unique_items".into(),
        Decorator::NotEmpty => "@not_empty".into(),
        Decorator::Optional => "@optional".into(),
        Decorator::Default(lit) => format!("@default({})", render_literal(lit)),
        Decorator::Dist(dist) => format!("@dist({})", render_distribution(dist)),
        Decorator::NullRate(rate) => format!("@null_rate({rate})"),
        Decorator::Count(CountSpec::Exact(n)) => format!("@count({n})"),
        Decorator::Count(CountSpec::Range(lo, hi)) => format!("@count({lo}..{hi})"),
        Decorator::From(fields) => format!("@from({})", fields.join(", ")),
        Decorator::After { target, day_range } => render_date_rel("@after", target, *day_range),
        Decorator::Before { target, day_range } => render_date_rel("@before", target, *day_range),
        Decorator::Within(dur, fp) => format!("@within({}, {})", dur.value, fp.to_dotted()),
        Decorator::Correlated(field, r) => format!("@correlated({field}, r={r})"),
        Decorator::Render { mode } => format!("@render({mode})"),
        Decorator::Lookup {
            ref_field,
            take_field,
        } => format!("@lookup({ref_field}, {take_field})"),
        Decorator::Coverage { mode } => format!("@coverage({mode})"),
        Decorator::Map {
            source_field,
            entries,
            default,
        } => {
            let mut parts = vec![source_field.clone()];
            for (k, v) in entries {
                parts.push(format!("{}={}", render_word(k), render_word(v)));
            }
            if let Some(def) = default {
                parts.push(format!("default={}", render_word(def)));
            }
            format!("@map({})", parts.join(", "))
        }
        Decorator::Series {
            start,
            interval,
            jitter,
        } => {
            let mut parts = vec![format!("start={start}"), format!("interval={interval}")];
            if let Some(j) = jitter {
                parts.push(format!("jitter={j}"));
            }
            format!("@series({})", parts.join(", "))
        }
        Decorator::Walk {
            start,
            drift,
            volatility,
            min,
            max,
        } => {
            let mut parts = vec![
                format!("start={start}"),
                format!("drift={drift}"),
                format!("volatility={volatility}"),
            ];
            if let Some(lo) = min {
                parts.push(format!("min={lo}"));
            }
            if let Some(hi) = max {
                parts.push(format!("max={hi}"));
            }
            format!("@walk({})", parts.join(", "))
        }
        Decorator::Chain { transitions, start } => {
            let escaped = escape_quoted_string(transitions);
            match start {
                Some(s) => format!("@chain(\"{escaped}\", start={})", render_word(s)),
                None => format!("@chain(\"{escaped}\")"),
            }
        }
        Decorator::Dirty { rate, kinds } => {
            let mut parts = Vec::new();
            if let Some(r) = rate {
                parts.push(format!("rate={r}"));
            }
            parts.extend(kinds.iter().cloned());
            if parts.is_empty() {
                "@dirty".into()
            } else {
                format!("@dirty({})", parts.join(", "))
            }
        }
        Decorator::Profile(p) => format!("@profile({p})"),
        Decorator::Llm { prompt, overrides } => {
            let mut parts = vec![format!("\"{}\"", escape_quoted_string(prompt))];
            push_llm_overrides(&mut parts, overrides);
            format!("@llm({})", parts.join(", "))
        }
        Decorator::LlmValues {
            count,
            prompt,
            overrides,
        } => {
            let mut parts = vec![
                count.to_string(),
                format!("\"{}\"", escape_quoted_string(prompt)),
            ];
            push_llm_overrides(&mut parts, overrides);
            format!("@llm_values({})", parts.join(", "))
        }
        Decorator::Derived(expr) => format!("@derived({})", render_expr(expr)),
        Decorator::Readonly => "@readonly".into(),
        Decorator::NoDelete => "@no_delete".into(),
        Decorator::SoftDelete => "@soft_delete".into(),
        Decorator::Sortable => "@sortable".into(),
        Decorator::Filterable => "@filterable".into(),
        Decorator::Searchable => "@searchable".into(),
        Decorator::Hidden => "@hidden".into(),
        Decorator::Sensitive => "@sensitive".into(),
        Decorator::Paginated(n) => format!("@paginated({n})"),
        Decorator::Cascade => "@cascade".into(),
        Decorator::Restrict => "@restrict".into(),
        Decorator::SetNull => "@set_null".into(),
        Decorator::Eager => "@eager".into(),
        Decorator::Lazy => "@lazy".into(),
        Decorator::Timestamps => "@timestamps".into(),
        Decorator::Versioned => "@versioned".into(),
        Decorator::Cacheable(ttl) => format!("@cacheable({ttl})"),
        Decorator::Domain(d) => format!("@domain({})", render_word(d)),
        Decorator::Locale(l) => format!("@locale({})", render_word(l)),
        Decorator::DependentRequired(fields) => {
            format!("@dependent_required({})", fields.join(", "))
        }
        Decorator::Deprecated => "@deprecated".into(),
        Decorator::WriteOnly => "@write_only".into(),
        Decorator::Examples(vals) => format!("@examples({})", render_words(vals)),
        Decorator::DefaultChain {
            sources,
            when,
            fallback,
        } => {
            let mut parts: Vec<String> = sources.iter().map(|s| s.to_dotted()).collect();
            if let Some(cond) = when {
                parts.push(format!("when={}", render_expr(cond)));
            }
            if let Some(fb) = fallback {
                parts.push(format!("fallback={}", render_expr(fb)));
            }
            format!("@default_chain({})", parts.join(", "))
        }
        Decorator::Compute(branches) => {
            let rendered: Vec<String> = branches
                .iter()
                .map(|b| match &b.when {
                    Some(cond) => {
                        format!("when {} => {}", render_expr(cond), render_expr(&b.value))
                    }
                    None => format!("else => {}", render_expr(&b.value)),
                })
                .collect();
            format!("@compute({})", rendered.join("; "))
        }
        Decorator::Custom { name, raw_args } => {
            if raw_args.is_empty() {
                format!("@{name}")
            } else {
                format!("@{name}({})", raw_args.join(", "))
            }
        }
    }
}

fn push_llm_overrides(parts: &mut Vec<String>, overrides: &crate::model::LlmOverrides) {
    if let Some(m) = &overrides.model {
        parts.push(format!("model={}", render_word(m)));
    }
    if let Some(t) = overrides.temperature {
        parts.push(format!("temperature={t}"));
    }
    if let Some(mt) = overrides.max_tokens {
        parts.push(format!("max_tokens={mt}"));
    }
}

fn render_date_rel(
    name: &str,
    target: &crate::model::FieldPath,
    day_range: Option<(i64, i64)>,
) -> String {
    match day_range {
        None => format!("{name}({})", target.to_dotted()),
        Some((lo, hi)) if lo == hi => format!("{name}({}, {lo})", target.to_dotted()),
        Some((lo, hi)) => format!("{name}({}, {lo}..{hi})", target.to_dotted()),
    }
}

fn render_bound_target(target: &BoundTarget) -> String {
    match target {
        BoundTarget::Literal(v) => render_range_val(v),
        BoundTarget::Field(name) => name.clone(),
    }
}

pub(crate) fn render_range_val(v: &RangeValue) -> String {
    match v {
        RangeValue::Int(n) => n.to_string(),
        RangeValue::Float(f) => render_float(*f),
        RangeValue::Date(s) => s.clone(),
        RangeValue::Now => "now".into(),
        RangeValue::Relative(s) => s.clone(),
    }
}

pub(crate) fn render_literal(lit: &LiteralValue) -> String {
    match lit {
        LiteralValue::String(s) => format!("\"{}\"", escape_quoted_string(s)),
        LiteralValue::Int(n) => n.to_string(),
        LiteralValue::Float(f) => render_float(*f),
        LiteralValue::Bool(b) => b.to_string(),
        LiteralValue::Null => "null".into(),
    }
}

fn render_distribution(dist: &Distribution) -> String {
    match dist {
        Distribution::Uniform => "uniform".into(),
        Distribution::Normal { mu, sigma } => format!("normal, mu={mu}, sigma={sigma}"),
        Distribution::LogNormal { mu, sigma } => format!("lognormal, mu={mu}, sigma={sigma}"),
        Distribution::Exponential { lambda } => format!("exponential, lambda={lambda}"),
        Distribution::Geometric { p } => format!("geometric, p={p}"),
        Distribution::Zipf { s, n } => match n {
            Some(n_val) => format!("zipf, s={s}, N={n_val}"),
            None => format!("zipf, s={s}"),
        },
        Distribution::Bimodal { peaks: (a, b) } => format!("bimodal, peaks={a},{b}"),
        Distribution::Categorical(probs) => probs
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", "),
        Distribution::Weighted(items) => {
            let pairs: Vec<String> = items
                .iter()
                .map(|(k, w)| format!("{}={w}", render_word(k)))
                .collect();
            format!("weighted, {}", pairs.join(", "))
        }
    }
}

/// Render a [`VolumeSpec`] to its canonical string (`"10"`, `"10..20"`, `"~"`).
pub fn render_volume(vol: &VolumeSpec) -> String {
    match vol {
        VolumeSpec::Exact(n) => n.to_string(),
        VolumeSpec::Range(lo, hi) => format!("{lo}..{hi}"),
        VolumeSpec::Inferred => "~".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::FieldPath;

    #[test]
    fn test_render_types() {
        assert_eq!(
            render_type(&TypeExpr::Primitive(PrimitiveType::Json)),
            "json"
        );
        assert_eq!(
            render_type(&TypeExpr::Primitive(PrimitiveType::Decimal(10, 2))),
            "decimal(10, 2)"
        );
        assert_eq!(
            render_type(&TypeExpr::Reference(ReferenceType::BelongsTo {
                target: "User".into(),
                target_field: Some("custom_userid".into()),
                optional: false,
            })),
            "->User.custom_userid"
        );
        let poly = TypeExpr::Compound(CompoundType::Union(vec![
            TypeExpr::Reference(ReferenceType::BelongsTo {
                target: "User".into(),
                target_field: None,
                optional: false,
            }),
            TypeExpr::Reference(ReferenceType::BelongsTo {
                target: "Org".into(),
                target_field: None,
                optional: false,
            }),
        ]));
        assert_eq!(render_type(&poly), "->User | ->Org");
        let nullable_poly = TypeExpr::Compound(CompoundType::Nullable(Box::new(poly)));
        assert_eq!(render_type(&nullable_poly), "(->User | ->Org)?");
    }

    #[test]
    fn test_render_decorators_and_volume() {
        assert_eq!(render_decorator(&Decorator::Unique), "@unique");
        assert_eq!(render_decorator(&Decorator::Len(5, 5)), "@len(5)");
        assert_eq!(render_decorator(&Decorator::Len(3, 60)), "@len(3..60)");
        assert_eq!(
            render_decorator(&Decorator::After {
                target: FieldPath::parse("creation"),
                day_range: Some((3, 60)),
            }),
            "@after(creation, 3..60)"
        );
        assert_eq!(render_volume(&VolumeSpec::Exact(100)), "100");
        assert_eq!(render_volume(&VolumeSpec::Range(10, 20)), "10..20");
        assert_eq!(render_volume(&VolumeSpec::Inferred), "~");
    }

    #[test]
    fn test_render_escaping_and_compute_default_chain() {
        use crate::expr::parse_expr;
        use crate::model::{ComputeBranch, LlmOverrides};

        assert_eq!(
            render_decorator(&Decorator::Pattern(PatternKind::Regex(
                r#"foo\"bar\d"#.into()
            ))),
            r#"@pattern("foo\"bar\d")"#
        );
        assert_eq!(
            render_decorator(&Decorator::Default(LiteralValue::String(
                r#"say "hi""#.into()
            ))),
            r#"@default("say \"hi\"")"#
        );
        assert_eq!(
            render_decorator(&Decorator::Llm {
                prompt: r#"Use "quotes" & \slashes"#.into(),
                overrides: LlmOverrides::default(),
            }),
            r#"@llm("Use \"quotes\" & \\slashes")"#
        );
        assert_eq!(
            render_decorator(&Decorator::DefaultChain {
                sources: vec![FieldPath::parse("a.b")],
                when: Some(parse_expr("x == 1").unwrap()),
                fallback: Some(parse_expr("'none'").unwrap()),
            }),
            r#"@default_chain(a.b, when=x == 1, fallback="none")"#
        );
        assert_eq!(
            render_decorator(&Decorator::Compute(vec![
                ComputeBranch {
                    when: Some(parse_expr("a > 0").unwrap()),
                    value: parse_expr("1").unwrap(),
                },
                ComputeBranch {
                    when: None,
                    value: parse_expr("0").unwrap(),
                },
            ])),
            "@compute(when a > 0 => 1; else => 0)"
        );
    }
}
