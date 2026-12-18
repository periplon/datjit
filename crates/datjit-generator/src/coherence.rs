//! Geographic & identity coherence groups plus on-demand `@from` sibling derivations.
//!
//! Decoupled from `datjit-corpus`: queries the injected `CorpusProvider` port for
//! person names when available, with compact built-in coupled geographic/identity
//! tables so geographic tuples (city/state/zip/timezone/area code) stay internally
//! consistent even without an external corpus.

use indexmap::IndexMap;
use rand::Rng;

use datjit_core::error::DatjitError;
use datjit_core::model::decorator::Decorator;
use datjit_core::model::entity::Entity;
use datjit_core::types::SemanticType;
use datjit_core::value::Value;

use crate::context::GenerationContext;
use crate::field_gen::generate_field;
use crate::rng::SeededRng;

/// Coupled US city tuples: `(city, state, zip, iana_timezone)`.
const COUPLED_CITIES: &[(&str, &str, &str, &str)] = &[
    ("New York", "NY", "10001", "America/New_York"),
    ("Los Angeles", "CA", "90001", "America/Los_Angeles"),
    ("Chicago", "IL", "60601", "America/Chicago"),
    ("Houston", "TX", "77001", "America/Chicago"),
    ("Phoenix", "AZ", "85001", "America/Phoenix"),
    ("Philadelphia", "PA", "19101", "America/New_York"),
    ("San Antonio", "TX", "78201", "America/Chicago"),
    ("San Diego", "CA", "92101", "America/Los_Angeles"),
    ("Dallas", "TX", "75201", "America/Chicago"),
    ("San Jose", "CA", "95101", "America/Los_Angeles"),
    ("Austin", "TX", "78701", "America/Chicago"),
    ("San Francisco", "CA", "94102", "America/Los_Angeles"),
    ("Seattle", "WA", "98101", "America/Los_Angeles"),
    ("Denver", "CO", "80201", "America/Denver"),
    ("Boston", "MA", "02101", "America/New_York"),
    ("Nashville", "TN", "37201", "America/Chicago"),
    ("Portland", "OR", "97201", "America/Los_Angeles"),
    ("Las Vegas", "NV", "89101", "America/Los_Angeles"),
    ("Atlanta", "GA", "30301", "America/New_York"),
    ("Miami", "FL", "33101", "America/New_York"),
    ("Minneapolis", "MN", "55401", "America/Chicago"),
    ("Detroit", "MI", "48201", "America/Detroit"),
    ("Honolulu", "HI", "96801", "Pacific/Honolulu"),
    ("Salt Lake City", "UT", "84101", "America/Denver"),
    ("New Orleans", "LA", "70112", "America/Chicago"),
];

const STREET_NAMES: &[&str] = &[
    "Main",
    "Oak",
    "Pine",
    "Maple",
    "Cedar",
    "Elm",
    "Park",
    "Lake",
    "Hill",
    "River",
    "Market",
    "Broadway",
    "Washington",
    "Lincoln",
    "Franklin",
    "Sunset",
];

const STREET_SUFFIXES: &[&str] = &["St", "Ave", "Blvd", "Dr", "Ln", "Way", "Rd", "Pl"];

const FALLBACK_FIRST_NAMES: &[&str] = &[
    "James", "Maria", "Liam", "Sofia", "Noah", "Emma", "Lucas", "Olivia", "Mateo", "Ava", "Ethan",
    "Maya", "Daniel", "Chloe", "Alex", "Priya", "Omar", "Yuki", "Elena", "David",
];

const FALLBACK_LAST_NAMES: &[&str] = &[
    "Smith", "Garcia", "Johnson", "Patel", "Wang", "Kim", "Brown", "Jones", "Miller", "Davis",
    "Wilson", "Santos", "Mueller", "Taylor", "Anderson", "Thomas", "Moore", "Martin", "Lee",
    "Clark",
];

const EMAIL_DOMAINS: &[&str] = &[
    "example.com",
    "mail.example.org",
    "acme.io",
    "workmail.net",
    "demo.co",
];

/// Generate values for coherence groups and on-demand `@from` sibling derivations
/// in `entity`, returning a partial row with the coherent field values.
pub fn generate_coherence_groups(
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
) -> Result<IndexMap<String, Value>, DatjitError> {
    let mut partial_row = IndexMap::new();

    for (group_name, field_names) in &entity.coherence_groups {
        let group_values = generate_single_group(group_name, field_names, entity, ctx, rng)?;
        for (k, v) in group_values {
            partial_row.insert(k, v);
        }
    }

    // Handle @from decorators for fields not already in coherence groups.
    // If the source field hasn't been generated yet, generate it on-demand
    // so @from works without requiring an explicit coherence group.
    for (field_name, field) in &entity.fields {
        if partial_row.contains_key(field_name) {
            continue;
        }
        for dec in &field.decorators {
            if let Decorator::From(sources) = dec {
                if let Some(source_field_name) = sources.first() {
                    if !partial_row.contains_key(source_field_name.as_str()) {
                        if let Some(source_field) = entity.fields.get(source_field_name.as_str()) {
                            let mut field_rng =
                                rng.substream(&format!("field:{source_field_name}"));
                            let outcome =
                                generate_field(source_field, entity, ctx, &mut field_rng)?;
                            if let Some((disc_name, disc_val)) = outcome.discriminator {
                                partial_row.insert(disc_name, disc_val);
                            }
                            partial_row.insert(source_field_name.clone(), outcome.value);
                        }
                    }
                    if let Some(source_val) = partial_row.get(source_field_name.as_str()).cloned() {
                        let derived = derive_from_value(field_name, &source_val, rng);
                        partial_row.insert(field_name.clone(), derived);
                    }
                }
            }
        }
    }

    Ok(partial_row)
}

fn generate_single_group(
    group_name: &str,
    field_names: &[String],
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
) -> Result<IndexMap<String, Value>, DatjitError> {
    let lower_group = group_name.to_lowercase();
    let lower_fields: Vec<String> = field_names.iter().map(|f| f.to_lowercase()).collect();

    if is_location_group(&lower_group, &lower_fields) {
        return Ok(generate_location_group(field_names, rng));
    }

    if is_identity_group(&lower_group, &lower_fields) {
        return Ok(generate_identity_group(field_names, ctx, rng));
    }

    generate_default_group(field_names, entity, ctx, rng)
}

fn is_location_group(group_name: &str, fields: &[String]) -> bool {
    if group_name.contains("location")
        || group_name.contains("address")
        || group_name.contains("geo")
    {
        return true;
    }
    let location_keywords = [
        "office", "city", "state", "zip", "timezone", "phone", "address", "location",
    ];
    let matches = fields
        .iter()
        .filter(|f| location_keywords.iter().any(|kw| f.contains(kw)))
        .count();
    matches >= 2
}

fn is_identity_group(group_name: &str, fields: &[String]) -> bool {
    if group_name.contains("identity")
        || group_name.contains("person")
        || group_name.contains("name")
    {
        return true;
    }
    let identity_keywords = ["first_name", "last_name", "email", "username", "name"];
    let matches = fields
        .iter()
        .filter(|f| identity_keywords.iter().any(|kw| f.contains(kw)))
        .count();
    matches >= 2
}

/// Generate a location-coherent group: pick a coupled city tuple and derive timezone, phone, etc.
fn generate_location_group(field_names: &[String], rng: &mut SeededRng) -> IndexMap<String, Value> {
    let idx = rng.gen_range(0..COUPLED_CITIES.len());
    let (city, state, zip, tz) = COUPLED_CITIES[idx];
    let area_code = derive_area_code(zip);

    let mut result = IndexMap::new();

    for field_name in field_names {
        let lower = field_name.to_lowercase();
        let value =
            if lower.contains("office") || lower.contains("city") || lower.contains("location") {
                Value::String(format!("{city}, {state}"))
            } else if lower.contains("state") || lower.contains("region") {
                Value::String(state.to_string())
            } else if lower.contains("zip") || lower.contains("postal") {
                Value::String(zip.to_string())
            } else if lower.contains("timezone") || lower.contains("tz") || lower == "time_zone" {
                Value::String(tz.to_string())
            } else if lower.contains("phone") || lower.contains("tel") {
                Value::String(format!(
                    "+1-{area_code}-{:03}-{:04}",
                    rng.gen_range(200..999),
                    rng.gen_range(1000..9999)
                ))
            } else if lower.contains("address") || lower.contains("street") {
                let street_num = rng.gen_range(100..9999);
                let sn = STREET_NAMES[rng.gen_range(0..STREET_NAMES.len())];
                let ss = STREET_SUFFIXES[rng.gen_range(0..STREET_SUFFIXES.len())];
                Value::String(format!("{street_num} {sn} {ss}, {city}, {state} {zip}"))
            } else if lower.contains("country") {
                Value::String("US".to_string())
            } else {
                Value::String(format!("{city}, {state}"))
            };

        result.insert(field_name.clone(), value);
    }

    result
}

/// Generate an identity-coherent group: sample first+last via `CorpusProvider` (with fallback),
/// then derive matching email and username.
fn generate_identity_group(
    field_names: &[String],
    ctx: &GenerationContext<'_>,
    rng: &mut SeededRng,
) -> IndexMap<String, Value> {
    let first = sample_corpus_string(ctx, &SemanticType::new("person", "first"), rng)
        .unwrap_or_else(|| {
            FALLBACK_FIRST_NAMES[rng.gen_range(0..FALLBACK_FIRST_NAMES.len())].to_string()
        });
    let last =
        sample_corpus_string(ctx, &SemanticType::new("person", "last"), rng).unwrap_or_else(|| {
            FALLBACK_LAST_NAMES[rng.gen_range(0..FALLBACK_LAST_NAMES.len())].to_string()
        });
    let domain = EMAIL_DOMAINS[rng.gen_range(0..EMAIL_DOMAINS.len())];
    let num_suffix: u32 = rng.gen_range(1..999);

    let mut result = IndexMap::new();

    for field_name in field_names {
        let lower = field_name.to_lowercase();
        let value = if lower.contains("first") {
            Value::String(first.clone())
        } else if lower.contains("last") || lower.contains("surname") {
            Value::String(last.clone())
        } else if lower == "name" || lower.contains("full_name") || lower.contains("display_name") {
            Value::String(format!("{first} {last}"))
        } else if lower.contains("email") {
            Value::String(format!(
                "{}.{}@{domain}",
                first.to_lowercase(),
                last.to_lowercase(),
            ))
        } else if lower.contains("username")
            || lower.contains("user_name")
            || lower.contains("handle")
        {
            Value::String(format!("{}{num_suffix}", first.to_lowercase()))
        } else {
            Value::String(format!("{first} {last}"))
        };

        result.insert(field_name.clone(), value);
    }

    result
}

fn sample_corpus_string(
    ctx: &GenerationContext<'_>,
    semantic: &SemanticType,
    rng: &mut SeededRng,
) -> Option<String> {
    let corpus = ctx.corpus.as_ref()?;
    match corpus.sample_for_locale(semantic, &ctx.locale, rng) {
        Ok(Value::String(s)) if !s.is_empty() => Some(s),
        _ => None,
    }
}

fn generate_default_group(
    field_names: &[String],
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
) -> Result<IndexMap<String, Value>, DatjitError> {
    let mut result = IndexMap::new();

    for field_name in field_names {
        if let Some(field) = entity.fields.get(field_name) {
            let mut field_rng = rng.substream(&format!("field:{field_name}"));
            let outcome = generate_field(field, entity, ctx, &mut field_rng)?;
            if let Some((disc_name, disc_val)) = outcome.discriminator {
                result.insert(disc_name, disc_val);
            }
            result.insert(field_name.clone(), outcome.value);
        }
    }

    Ok(result)
}

/// Derive a value from another field's value using semantic field-name matching.
pub fn derive_from_value(target_field: &str, source_value: &Value, rng: &mut impl Rng) -> Value {
    let lower_target = target_field.to_lowercase();
    let source_str = source_value.to_output_string();

    if lower_target.contains("email") {
        let parts: Vec<&str> = source_str.split_whitespace().collect();
        let domain = EMAIL_DOMAINS[rng.gen_range(0..EMAIL_DOMAINS.len())];
        return if parts.len() >= 2 {
            Value::String(format!(
                "{}.{}@{domain}",
                parts[0].to_lowercase(),
                parts[1].to_lowercase(),
            ))
        } else {
            Value::String(format!(
                "{}@{domain}",
                source_str.to_lowercase().replace(' ', "."),
            ))
        };
    }

    if lower_target.contains("timezone")
        || lower_target.contains("tz")
        || lower_target == "time_zone"
    {
        return Value::String(lookup_timezone_for_location(&source_str));
    }

    if lower_target.contains("phone") || lower_target.contains("tel") {
        let area = derive_area_code_from_location(&source_str);
        return Value::String(format!(
            "+1-{area}-{:03}-{:04}",
            rng.gen_range(200..999),
            rng.gen_range(1000..9999)
        ));
    }

    if lower_target.contains("username") || lower_target.contains("handle") {
        let parts: Vec<&str> = source_str.split_whitespace().collect();
        let num: u32 = rng.gen_range(1..999);
        return if !parts.is_empty() {
            Value::String(format!("{}{num}", parts[0].to_lowercase()))
        } else {
            Value::String(format!("user{num}"))
        };
    }

    source_value.clone()
}

fn lookup_timezone_for_location(location: &str) -> String {
    let lower = location.to_lowercase();
    for (city, state, _zip, tz) in COUPLED_CITIES {
        if lower.contains(&city.to_lowercase()) || lower.contains(&state.to_lowercase()) {
            return (*tz).to_string();
        }
    }
    "America/New_York".to_string()
}

fn derive_area_code(zip: &str) -> &'static str {
    let prefix = zip.get(..2).unwrap_or("");
    match prefix {
        "10" | "11" | "12" => "212",
        "90" | "91" | "92" => "213",
        "60" | "61" => "312",
        "77" | "78" | "73" | "75" | "76" => "214",
        "85" => "480",
        "19" | "15" => "215",
        "94" | "95" => "415",
        "98" => "206",
        "80" => "303",
        "37" => "615",
        "97" => "503",
        "89" => "702",
        "30" => "404",
        "33" => "305",
        "55" => "612",
        "48" => "313",
        "02" => "617",
        "96" => "808",
        "84" => "801",
        "70" => "504",
        _ => "555",
    }
}

fn derive_area_code_from_location(location: &str) -> &'static str {
    let lower = location.to_lowercase();
    for (city, _state, zip, _tz) in COUPLED_CITIES {
        if lower.contains(&city.to_lowercase()) {
            return derive_area_code(zip);
        }
    }
    "555"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use datjit_core::model::entity::{Entity, Field};
    use datjit_core::model::DdlDocument;
    use datjit_core::ports::{FixedClock, NoopWarningSink};
    use datjit_core::types::{PrimitiveType, SemanticType, TypeExpr};

    fn make_ctx(doc: &DdlDocument) -> GenerationContext<'_> {
        GenerationContext::new(
            doc,
            "en-US".into(),
            None,
            None,
            Arc::new(FixedClock::default()),
            Arc::new(NoopWarningSink),
        )
    }

    #[test]
    fn test_location_coherence_group() {
        let doc = DdlDocument::new("test");
        let mut entity = Entity::new("Employee");
        entity.fields.insert(
            "office".into(),
            Field::new("office", TypeExpr::Primitive(PrimitiveType::String(None))),
        );
        entity.fields.insert(
            "timezone".into(),
            Field::new("timezone", TypeExpr::Primitive(PrimitiveType::String(None))),
        );
        entity.fields.insert(
            "phone".into(),
            Field::new("phone", TypeExpr::Primitive(PrimitiveType::String(None))),
        );
        entity.coherence_groups.insert(
            "location".into(),
            vec!["office".into(), "timezone".into(), "phone".into()],
        );

        let mut ctx = make_ctx(&doc);
        let mut rng = SeededRng::new(42);
        let result = generate_coherence_groups(&entity, &mut ctx, &mut rng).unwrap();

        let office_str = result["office"].to_output_string();
        let tz_str = result["timezone"].to_output_string();
        let phone_str = result["phone"].to_output_string();
        assert!(office_str.contains(','));
        assert!(tz_str.starts_with("America/") || tz_str.starts_with("Pacific/"));
        assert!(phone_str.starts_with("+1-"));
    }

    #[test]
    fn test_identity_coherence_group() {
        let doc = DdlDocument::new("test");
        let mut entity = Entity::new("User");
        entity.fields.insert(
            "first_name".into(),
            Field::new(
                "first_name",
                TypeExpr::Semantic(SemanticType::new("person", "first")),
            ),
        );
        entity.fields.insert(
            "last_name".into(),
            Field::new(
                "last_name",
                TypeExpr::Semantic(SemanticType::new("person", "last")),
            ),
        );
        entity.fields.insert(
            "email".into(),
            Field::new("email", TypeExpr::Semantic(SemanticType::new("email", ""))),
        );
        entity.fields.insert(
            "username".into(),
            Field::new(
                "username",
                TypeExpr::Semantic(SemanticType::new("person", "username")),
            ),
        );
        entity.coherence_groups.insert(
            "identity".into(),
            vec![
                "first_name".into(),
                "last_name".into(),
                "email".into(),
                "username".into(),
            ],
        );

        let mut ctx = make_ctx(&doc);
        let mut rng = SeededRng::new(42);
        let result = generate_coherence_groups(&entity, &mut ctx, &mut rng).unwrap();

        let first = result["first_name"].to_output_string();
        let last = result["last_name"].to_output_string();
        let email = result["email"].to_output_string();
        let username = result["username"].to_output_string();

        assert!(email.contains(&format!("{}.{}", first.to_lowercase(), last.to_lowercase())));
        assert!(username.starts_with(&first.to_lowercase()));
    }

    #[test]
    fn test_location_group_exact_city_timezone_correspondence() {
        let doc = DdlDocument::new("test");
        let mut entity = Entity::new("Branch");
        for name in ["city", "state", "zip", "timezone", "phone"] {
            entity.fields.insert(
                name.into(),
                Field::new(name, TypeExpr::Primitive(PrimitiveType::String(None))),
            );
        }
        entity.coherence_groups.insert(
            "location".into(),
            vec![
                "city".into(),
                "state".into(),
                "zip".into(),
                "timezone".into(),
                "phone".into(),
            ],
        );

        let mut ctx = make_ctx(&doc);
        let mut rng = SeededRng::new(99);
        for _ in 0..20 {
            let res = generate_coherence_groups(&entity, &mut ctx, &mut rng).unwrap();
            let city_state = res["city"].to_output_string();
            let state = res["state"].to_output_string();
            let zip = res["zip"].to_output_string();
            let tz = res["timezone"].to_output_string();

            let matched = COUPLED_CITIES.iter().any(|(c, st, z, t)| {
                city_state == format!("{c}, {st}") && state == *st && zip == *z && tz == *t
            });
            assert!(
                matched,
                "city/state/zip/tz tuple must match COUPLED_CITIES: ({city_state}, {state}, {zip}, {tz})"
            );
        }
    }

    #[test]
    fn test_from_email_without_coherence_group_and_unknown_fallback() {
        let doc = DdlDocument::new("test");
        let mut entity = Entity::new("Member");
        entity.fields.insert(
            "name".into(),
            Field::new(
                "name",
                TypeExpr::Semantic(SemanticType::new("person", "full")),
            ),
        );
        entity.fields.insert(
            "email".into(),
            Field::new("email", TypeExpr::Semantic(SemanticType::new("email", "")))
                .with_decorators(vec![Decorator::From(vec!["name".into()])]),
        );
        entity.fields.insert(
            "note_copy".into(),
            Field::new(
                "note_copy",
                TypeExpr::Primitive(PrimitiveType::String(None)),
            )
            .with_decorators(vec![Decorator::From(vec!["name".into()])]),
        );

        let mut ctx = make_ctx(&doc);
        let mut rng = SeededRng::new(7);
        let res = generate_coherence_groups(&entity, &mut ctx, &mut rng).unwrap();

        let name = res["name"].to_output_string();
        let email = res["email"].to_output_string();
        let parts: Vec<&str> = name.split_whitespace().collect();
        assert!(parts.len() >= 2);
        let expected_prefix = format!("{}.{}@", parts[0].to_lowercase(), parts[1].to_lowercase());
        assert!(
            email.starts_with(&expected_prefix),
            "email '{email}' should derive from name '{name}'"
        );
        // Unknown target field falls back to copying source value
        assert_eq!(res["note_copy"], res["name"]);
    }
}
