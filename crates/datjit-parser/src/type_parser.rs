use datjit_core::error::DatjitError;
use datjit_core::types::*;
use datjit_core::util::MAX_NESTING_DEPTH;

/// Parse a type expression string into a [`TypeExpr`].
///
/// Precedence (loosest to tightest):
/// 1. Union: `T1 | T2` (including polymorphic references `->A | ->B`)
/// 2. Nullable: `T?` (including `(->A | ->B)?`)
/// 3. Compound: `[T]`, `{K: V}`, `(T1, T2)` (or parenthesized `(T)`)
/// 4. Reference: `->E`, `->E?`, `->E.col`, `->E.col?`, `->[E]`, `->[E.col]`, `<->E`, `<->E.col`, `->self`, `->self.col?`
/// 5. Inline enum: `enum(a, b, "001", "A-1")`
/// 6. Parameterized primitive/semantic: `int(32)`, `decimal(10, 2)`, `string(100)`, `currency(EUR)`
/// 7. Bare primitive: `string`, `int`, `float`, `decimal`, `json`, `object`, etc.
/// 8. Semantic (built-in or open lowercase/dotted custom corpus keys): `person.full`, `email`, `custom.tag`
/// 9. Named type / enum reference: `Address`, `OrderStatus`
pub fn parse_type(input: &str) -> Result<TypeExpr, DatjitError> {
    parse_type_at(input, 0)
}

fn parse_type_at(input: &str, depth: usize) -> Result<TypeExpr, DatjitError> {
    if depth > MAX_NESTING_DEPTH {
        return Err(DatjitError::parse(
            "type",
            format!("type nested deeper than {MAX_NESTING_DEPTH} levels"),
        ));
    }
    let nested = |inner: &str| parse_type_at(inner, depth + 1);
    let input = input.trim();

    if input.is_empty() {
        return Err(DatjitError::parse("type", "empty type expression"));
    }

    // 1. Union: T1 | T2 (split on top-level `|`)
    let union_parts = split_top_level(input, '|')?;
    if union_parts.len() > 1 {
        let variants = union_parts
            .iter()
            .map(|p| nested(p.trim()))
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(TypeExpr::Compound(CompoundType::Union(variants)));
    }

    // 2. Nullable: T? (references handle their own trailing `?`)
    if let Some(stripped) = input.strip_suffix('?') {
        if !input.starts_with("->") && !input.starts_with("<->") {
            let inner = nested(stripped.trim())?;
            return Ok(TypeExpr::Compound(CompoundType::Nullable(Box::new(inner))));
        }
    }

    // 3. Compound types: list `[T]`, map `{K: V}`, tuple `(T1, T2)` / grouping `(T)`
    if matches_enclosure(input, '[', ']') {
        let inner = input[1..input.len() - 1].trim();
        let inner_type = nested(inner)?;
        return Ok(TypeExpr::Compound(CompoundType::List(Box::new(inner_type))));
    }

    if matches_enclosure(input, '{', '}') {
        let body = &input[1..input.len() - 1];
        let colon_idx = first_top_level(body, ':')?
            .ok_or_else(|| DatjitError::parse("type", format!("map type missing ':': {input}")))?;
        let key_type = nested(body[..colon_idx].trim())?;
        let value_type = nested(body[colon_idx + 1..].trim())?;
        return Ok(TypeExpr::Compound(CompoundType::Map(
            Box::new(key_type),
            Box::new(value_type),
        )));
    }

    if matches_enclosure(input, '(', ')') {
        let body = &input[1..input.len() - 1];
        let parts = split_top_level(body, ',')?;
        if parts.len() == 1 {
            // Parenthesized grouping expression, e.g. `(->A | ->B)?`
            return nested(parts[0].trim());
        }
        let types = parts
            .iter()
            .map(|s| nested(s.trim()))
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(TypeExpr::Compound(CompoundType::Tuple(types)));
    }

    // 4. References
    if let Some(stripped) = input.strip_prefix("<->") {
        let body = stripped.trim();
        let (body, nullable) = match body.strip_suffix('?') {
            Some(rest) => (rest.trim(), true),
            None => (body, false),
        };
        if body.is_empty() {
            return Err(DatjitError::parse(
                "type",
                "many-to-many reference missing target",
            ));
        }
        let (target, target_field) = split_ref_target(body);
        let m2m = TypeExpr::Reference(ReferenceType::ManyToMany {
            target,
            target_field,
        });
        return if nullable {
            Ok(TypeExpr::Compound(CompoundType::Nullable(Box::new(m2m))))
        } else {
            Ok(m2m)
        };
    }

    if let Some(stripped) = input.strip_prefix("->") {
        return parse_reference(stripped);
    }

    // 5. Inline enum: enum(a, b, "001", "A-1", "")
    if input.starts_with("enum(") && input.ends_with(')') {
        let body = &input[5..input.len() - 1];
        if body.trim().is_empty() {
            return Ok(TypeExpr::Enum(EnumRef::Inline(Vec::new())));
        }
        let parts = split_top_level(body, ',')?;
        let values: Vec<String> = parts
            .iter()
            .filter(|s| !s.trim().is_empty())
            .map(|s| unquote(s))
            .collect();
        return Ok(TypeExpr::Enum(EnumRef::Inline(values)));
    }

    // 6. Parameterized primitives & semantic types: `name(args)`
    if let Some(paren_start) = input.find('(') {
        if input.ends_with(')') && paren_start > 0 {
            let name = input[..paren_start].trim();
            let params_str = &input[paren_start + 1..input.len() - 1];

            if let Some(res) = try_parse_parameterized_primitive(name, params_str)? {
                return Ok(res);
            }

            if let Some(mut st) = SemanticType::parse_open(name) {
                let parts = split_top_level(params_str, ',')?;
                st.params = parts
                    .iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                return Ok(TypeExpr::Semantic(st));
            }
        }
    }

    // 7. Bare primitives (includes `decimal` -> Decimal(10, 2) and `json`/`object` -> Json)
    if let Some(prim) = PrimitiveType::from_name(input) {
        return Ok(TypeExpr::Primitive(prim));
    }

    // 8. Semantic types (built-in or open lowercase/dotted custom corpus keys)
    if let Some(st) = SemanticType::parse_open(input) {
        return Ok(TypeExpr::Semantic(st));
    }

    // 9. Named type or enum reference (PascalCase)
    Ok(TypeExpr::Named(input.to_string()))
}

fn try_parse_parameterized_primitive(
    name: &str,
    params_str: &str,
) -> Result<Option<TypeExpr>, DatjitError> {
    match name {
        "int" => {
            let bits: u8 = params_str.trim().parse().map_err(|_| {
                DatjitError::parse("type", format!("invalid bit width: {params_str}"))
            })?;
            Ok(Some(TypeExpr::Primitive(PrimitiveType::Int(Some(bits)))))
        }
        "float" => {
            let bits: u8 = params_str.trim().parse().map_err(|_| {
                DatjitError::parse("type", format!("invalid bit width: {params_str}"))
            })?;
            Ok(Some(TypeExpr::Primitive(PrimitiveType::Float(Some(bits)))))
        }
        "string" => {
            let maxlen: usize = params_str.trim().parse().map_err(|_| {
                DatjitError::parse("type", format!("invalid max length: {params_str}"))
            })?;
            Ok(Some(TypeExpr::Primitive(PrimitiveType::String(Some(
                maxlen,
            )))))
        }
        "bytes" => {
            let maxlen: usize = params_str.trim().parse().map_err(|_| {
                DatjitError::parse("type", format!("invalid max length: {params_str}"))
            })?;
            Ok(Some(TypeExpr::Primitive(PrimitiveType::Bytes(Some(
                maxlen,
            )))))
        }
        "decimal" => {
            let parts = split_top_level(params_str, ',')?;
            if parts.len() != 2 {
                return Err(DatjitError::parse(
                    "type",
                    "decimal requires (precision, scale)",
                ));
            }
            let precision: u8 = parts[0].trim().parse().map_err(|_| {
                DatjitError::parse("type", format!("invalid precision: {}", parts[0].trim()))
            })?;
            let scale: u8 = parts[1].trim().parse().map_err(|_| {
                DatjitError::parse("type", format!("invalid scale: {}", parts[1].trim()))
            })?;
            Ok(Some(TypeExpr::Primitive(PrimitiveType::Decimal(
                precision, scale,
            ))))
        }
        _ => Ok(None),
    }
}

fn parse_reference(input: &str) -> Result<TypeExpr, DatjitError> {
    let input = input.trim();
    if input.is_empty() {
        return Err(DatjitError::parse("type", "empty reference target"));
    }

    // ->[Entity], ->[Entity.col], ->[Entity]?, ->[Entity.col]?
    let (body_no_q, optional) = match input.strip_suffix('?') {
        Some(rest) => (rest.trim(), true),
        None => (input, false),
    };
    if matches_enclosure(body_no_q, '[', ']') {
        let inner = body_no_q[1..body_no_q.len() - 1].trim();
        if inner.is_empty() {
            return Err(DatjitError::parse(
                "type",
                "has-many reference missing target",
            ));
        }
        let (target, target_field) = split_ref_target(inner);
        let has_many = TypeExpr::Reference(ReferenceType::HasMany {
            target,
            target_field,
        });
        return if optional {
            Ok(TypeExpr::Compound(CompoundType::Nullable(Box::new(
                has_many,
            ))))
        } else {
            Ok(has_many)
        };
    }

    if body_no_q.is_empty() {
        return Err(DatjitError::parse("type", "empty reference target"));
    }

    let (target, target_field) = split_ref_target(body_no_q);
    if target == "self" {
        return Ok(TypeExpr::Reference(ReferenceType::SelfRef {
            target_field,
            optional,
        }));
    }

    Ok(TypeExpr::Reference(ReferenceType::BelongsTo {
        target,
        target_field,
        optional,
    }))
}

/// Separate `Entity.col` into `("Entity", Some("col"))`; bare `Entity` into `("Entity", None)`.
fn split_ref_target(s: &str) -> (String, Option<String>) {
    if let Some((entity, col)) = s.split_once('.') {
        if !entity.is_empty() && !col.is_empty() {
            return (entity.to_string(), Some(col.to_string()));
        }
    }
    (s.to_string(), None)
}

/// Split `input` on `delim` only at bracket depth 0 and outside single/double
/// quoted strings (respecting backslash escapes). Returns an error on
/// unbalanced brackets or unterminated string literals.
pub(crate) fn split_top_level(input: &str, delim: char) -> Result<Vec<String>, DatjitError> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut depth = 0usize;
    let mut in_quote: Option<char> = None;
    let mut escaped = false;

    for ch in input.chars() {
        if let Some(q) = in_quote {
            current.push(ch);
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
                current.push(ch);
            }
            '(' | '[' | '{' => {
                depth += 1;
                if depth > MAX_NESTING_DEPTH {
                    return Err(DatjitError::parse(
                        "type",
                        format!("brackets nested deeper than {MAX_NESTING_DEPTH} levels"),
                    ));
                }
                current.push(ch);
            }
            ')' | ']' | '}' => {
                depth = depth.checked_sub(1).ok_or_else(|| {
                    DatjitError::parse("type", format!("unbalanced brackets in {input:?}"))
                })?;
                current.push(ch);
            }
            c if c == delim && depth == 0 => {
                parts.push(std::mem::take(&mut current));
            }
            _ => {
                current.push(ch);
            }
        }
    }

    if in_quote.is_some() {
        return Err(DatjitError::parse(
            "type",
            format!("unterminated string in {input:?}"),
        ));
    }
    if depth != 0 {
        return Err(DatjitError::parse(
            "type",
            format!("unbalanced brackets in {input:?}"),
        ));
    }

    parts.push(current);
    Ok(parts)
}

/// Return the byte index of the first occurrence of `sep` at bracket depth 0
/// and outside quotes, or `None` if absent.
pub(crate) fn first_top_level(input: &str, sep: char) -> Result<Option<usize>, DatjitError> {
    let mut depth = 0i32;
    let mut in_quote: Option<char> = None;
    let mut escaped = false;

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
            ')' | ']' | '}' => {
                depth -= 1;
                if depth < 0 {
                    return Err(DatjitError::parse(
                        "type",
                        format!("unbalanced brackets in {input:?}"),
                    ));
                }
            }
            c if c == sep && depth == 0 => return Ok(Some(idx)),
            _ => {}
        }
    }

    if in_quote.is_some() {
        return Err(DatjitError::parse(
            "type",
            format!("unterminated string in {input:?}"),
        ));
    }
    if depth != 0 {
        return Err(DatjitError::parse(
            "type",
            format!("unbalanced brackets in {input:?}"),
        ));
    }

    Ok(None)
}

/// Check whether `src` starts with `open` and its matching closer is the final
/// character (avoiding misclassifying `[int] | [string]` as a single list).
pub(crate) fn matches_enclosure(src: &str, open: char, close: char) -> bool {
    if !src.starts_with(open) || !src.ends_with(close) {
        return false;
    }
    let last_idx = src.len() - close.len_utf8();
    let mut depth = 0i32;
    let mut in_quote: Option<char> = None;
    let mut escaped = false;

    for (idx, ch) in src.char_indices() {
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
            ')' | ']' | '}' => {
                depth -= 1;
                if depth == 0 && idx != last_idx {
                    return false;
                }
                if depth < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }

    in_quote.is_none() && depth == 0
}

pub(crate) use datjit_core::util::{strip_quotes, unquote};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_deep_nesting_is_an_error_not_an_abort() {
        for src in [
            format!("{}int{}", "[".repeat(5_000), "]".repeat(5_000)),
            format!("{}int{}", "(".repeat(5_000), ")".repeat(5_000)),
            format!("int{}", "?".repeat(5_000)),
        ] {
            assert!(parse_type(&src).unwrap_err().to_string().contains("nested"));
        }
        assert!(parse_type(&format!("{}int{}", "[".repeat(50), "]".repeat(50))).is_ok());
    }

    #[test]
    fn test_primitive_types() {
        assert_eq!(
            parse_type("string").unwrap(),
            TypeExpr::Primitive(PrimitiveType::String(None))
        );
        assert_eq!(
            parse_type("int").unwrap(),
            TypeExpr::Primitive(PrimitiveType::Int(None))
        );
        assert_eq!(
            parse_type("float").unwrap(),
            TypeExpr::Primitive(PrimitiveType::Float(None))
        );
        assert_eq!(
            parse_type("bool").unwrap(),
            TypeExpr::Primitive(PrimitiveType::Bool)
        );
        assert_eq!(
            parse_type("datetime").unwrap(),
            TypeExpr::Primitive(PrimitiveType::DateTime)
        );
        assert_eq!(
            parse_type("uuid").unwrap(),
            TypeExpr::Primitive(PrimitiveType::Uuid)
        );
        assert_eq!(
            parse_type("json").unwrap(),
            TypeExpr::Primitive(PrimitiveType::Json)
        );
        assert_eq!(
            parse_type("object").unwrap(),
            TypeExpr::Primitive(PrimitiveType::Json)
        );
        assert_eq!(
            parse_type("decimal").unwrap(),
            TypeExpr::Primitive(PrimitiveType::Decimal(10, 2))
        );
    }

    #[test]
    fn test_parameterized_primitives() {
        assert_eq!(
            parse_type("int(32)").unwrap(),
            TypeExpr::Primitive(PrimitiveType::Int(Some(32)))
        );
        assert_eq!(
            parse_type("string(100)").unwrap(),
            TypeExpr::Primitive(PrimitiveType::String(Some(100)))
        );
        assert_eq!(
            parse_type("decimal(10, 2)").unwrap(),
            TypeExpr::Primitive(PrimitiveType::Decimal(10, 2))
        );
    }

    #[test]
    fn test_semantic_types_and_open_custom_keys() {
        let result = parse_type("person.full").unwrap();
        assert_eq!(
            result,
            TypeExpr::Semantic(SemanticType::new("person", "full"))
        );

        let result = parse_type("email").unwrap();
        assert_eq!(result, TypeExpr::Semantic(SemanticType::new("email", "")));

        let custom = parse_type("custom.tag").unwrap();
        assert_eq!(
            custom,
            TypeExpr::Semantic(SemanticType::new("custom", "tag"))
        );
    }

    #[test]
    fn test_enum_inline_and_quoted() {
        let result = parse_type("enum(active, inactive, suspended)").unwrap();
        assert_eq!(
            result,
            TypeExpr::Enum(EnumRef::Inline(vec![
                "active".into(),
                "inactive".into(),
                "suspended".into()
            ]))
        );

        let quoted = parse_type(r#"enum("001", "A-1", 'a,b', "")"#).unwrap();
        assert_eq!(
            quoted,
            TypeExpr::Enum(EnumRef::Inline(vec![
                "001".into(),
                "A-1".into(),
                "a,b".into(),
                "".into(),
            ]))
        );
        assert_eq!(
            parse_type("enum()").unwrap(),
            TypeExpr::Enum(EnumRef::Inline(vec![]))
        );
    }

    #[test]
    fn test_references_and_alt_keys() {
        assert_eq!(
            parse_type("->User").unwrap(),
            TypeExpr::Reference(ReferenceType::BelongsTo {
                target: "User".into(),
                target_field: None,
                optional: false,
            })
        );
        assert_eq!(
            parse_type("->User?").unwrap(),
            TypeExpr::Reference(ReferenceType::BelongsTo {
                target: "User".into(),
                target_field: None,
                optional: true,
            })
        );
        assert_eq!(
            parse_type("->User.custom_userid").unwrap(),
            TypeExpr::Reference(ReferenceType::BelongsTo {
                target: "User".into(),
                target_field: Some("custom_userid".into()),
                optional: false,
            })
        );
        assert_eq!(
            parse_type("->User.email?").unwrap(),
            TypeExpr::Reference(ReferenceType::BelongsTo {
                target: "User".into(),
                target_field: Some("email".into()),
                optional: true,
            })
        );
        assert_eq!(
            parse_type("->self").unwrap(),
            TypeExpr::Reference(ReferenceType::SelfRef {
                target_field: None,
                optional: false,
            })
        );
        assert_eq!(
            parse_type("->self.code?").unwrap(),
            TypeExpr::Reference(ReferenceType::SelfRef {
                target_field: Some("code".into()),
                optional: true,
            })
        );
        assert_eq!(
            parse_type("->[Tag.slug]").unwrap(),
            TypeExpr::Reference(ReferenceType::HasMany {
                target: "Tag".into(),
                target_field: Some("slug".into()),
            })
        );
        assert_eq!(
            parse_type("<->Tag.slug").unwrap(),
            TypeExpr::Reference(ReferenceType::ManyToMany {
                target: "Tag".into(),
                target_field: Some("slug".into()),
            })
        );
        assert_eq!(
            parse_type("->[Tag]?").unwrap(),
            TypeExpr::Compound(CompoundType::Nullable(Box::new(TypeExpr::Reference(
                ReferenceType::HasMany {
                    target: "Tag".into(),
                    target_field: None,
                }
            ))))
        );
        assert_eq!(
            parse_type("<->Tag?").unwrap(),
            TypeExpr::Compound(CompoundType::Nullable(Box::new(TypeExpr::Reference(
                ReferenceType::ManyToMany {
                    target: "Tag".into(),
                    target_field: None,
                }
            ))))
        );
    }

    #[test]
    fn test_compound_list_map_tuple_nullable() {
        assert_eq!(
            parse_type("[int]").unwrap(),
            TypeExpr::Compound(CompoundType::List(Box::new(TypeExpr::Primitive(
                PrimitiveType::Int(None)
            ))))
        );
        assert_eq!(
            parse_type("{string: json}").unwrap(),
            TypeExpr::Compound(CompoundType::Map(
                Box::new(TypeExpr::Primitive(PrimitiveType::String(None))),
                Box::new(TypeExpr::Primitive(PrimitiveType::Json)),
            ))
        );
        assert_eq!(
            parse_type("string?").unwrap(),
            TypeExpr::Compound(CompoundType::Nullable(Box::new(TypeExpr::Primitive(
                PrimitiveType::String(None)
            ))))
        );
        assert_eq!(
            parse_type("(int, string)").unwrap(),
            TypeExpr::Compound(CompoundType::Tuple(vec![
                TypeExpr::Primitive(PrimitiveType::Int(None)),
                TypeExpr::Primitive(PrimitiveType::String(None)),
            ]))
        );
    }

    #[test]
    fn test_union_and_polymorphic_references() {
        let result = parse_type("string | int").unwrap();
        assert!(matches!(result, TypeExpr::Compound(CompoundType::Union(v)) if v.len() == 2));

        let poly = parse_type("->Post | ->Photo | ->Video").unwrap();
        assert_eq!(
            poly,
            TypeExpr::Compound(CompoundType::Union(vec![
                TypeExpr::Reference(ReferenceType::BelongsTo {
                    target: "Post".into(),
                    target_field: None,
                    optional: false,
                }),
                TypeExpr::Reference(ReferenceType::BelongsTo {
                    target: "Photo".into(),
                    target_field: None,
                    optional: false,
                }),
                TypeExpr::Reference(ReferenceType::BelongsTo {
                    target: "Video".into(),
                    target_field: None,
                    optional: false,
                }),
            ]))
        );

        let nullable_poly = parse_type("(->User.code | ->Org.code)?").unwrap();
        assert!(matches!(
            nullable_poly,
            TypeExpr::Compound(CompoundType::Nullable(inner))
                if matches!(*inner, TypeExpr::Compound(CompoundType::Union(_)))
        ));
    }

    #[test]
    fn test_named_type() {
        assert_eq!(
            parse_type("Address").unwrap(),
            TypeExpr::Named("Address".into())
        );
    }

    #[test]
    fn test_semantic_with_params() {
        let result = parse_type("currency(EUR)").unwrap();
        match result {
            TypeExpr::Semantic(st) => {
                assert_eq!(st.namespace, "currency");
                assert_eq!(st.params, vec!["EUR"]);
            }
            _ => panic!("expected Semantic with params"),
        }
    }

    #[test]
    fn test_empty_and_unbalanced_errors() {
        assert!(parse_type("").is_err());
        assert!(parse_type("   ").is_err());
        assert!(parse_type("[int").is_err());
        assert!(parse_type("enum(\"unterminated)").is_err());
        assert!(parse_type("->").is_err());
    }
}
