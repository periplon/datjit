//! Coherence groups and `@from`: values that agree with their sibling fields.
//!
//! What a field receives depends on its declared type; the field name only decides for
//! plain `string` fields. Built-in tables couple cities with their state, zip code,
//! timezone and dialling prefix. Names come from the injected `CorpusProvider`.

use std::collections::HashSet;

use indexmap::IndexMap;
use rand::Rng;

use datjit_core::arguments::text_length_bounds;
use datjit_core::error::DatjitError;
use datjit_core::model::decorator::{Decorator, PatternKind};
use datjit_core::model::entity::{Entity, Field};
use datjit_core::model::DdlDocument;
use datjit_core::stateful::is_stateful;
use datjit_core::types::{EnumRef, PrimitiveType, SemanticType, TypeExpr};
use datjit_core::validate::has_known_derivation;
use datjit_core::value::Value;

use crate::context::GenerationContext;
use crate::decorator_apply::coerce_to_type;
use crate::engine::generate_single_row_field;
use crate::expr_eval::{compute_years_since, slugify};
use crate::field_gen::{
    finish_derived_value, generate_field, generate_from_pattern, sample_semantic,
    uses_name_placeholders,
};
use crate::locale::own_locale;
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

/// More US cities recognised in source values: `(city, state, zip, timezone, area code)`.
const OTHER_US_CITIES: &[(&str, &str, &str, &str, &str)] = &[
    ("Jacksonville", "FL", "32099", "America/New_York", "904"),
    ("Fort Worth", "TX", "76101", "America/Chicago", "817"),
    ("Columbus", "OH", "43085", "America/New_York", "614"),
    ("Charlotte", "NC", "28201", "America/New_York", "704"),
    (
        "Indianapolis",
        "IN",
        "46201",
        "America/Indiana/Indianapolis",
        "317",
    ),
    ("Memphis", "TN", "38101", "America/Chicago", "901"),
    (
        "Louisville",
        "KY",
        "40201",
        "America/Kentucky/Louisville",
        "502",
    ),
    ("Baltimore", "MD", "21201", "America/New_York", "410"),
    ("Milwaukee", "WI", "53201", "America/Chicago", "414"),
    ("Albuquerque", "NM", "87101", "America/Denver", "505"),
    ("Tucson", "AZ", "85701", "America/Phoenix", "520"),
    ("Fresno", "CA", "93701", "America/Los_Angeles", "559"),
    ("Sacramento", "CA", "95801", "America/Los_Angeles", "916"),
    ("Mesa", "AZ", "85201", "America/Phoenix", "480"),
    ("Kansas City", "MO", "64101", "America/Chicago", "816"),
    ("Omaha", "NE", "68101", "America/Chicago", "402"),
    ("Colorado Springs", "CO", "80901", "America/Denver", "719"),
    ("Raleigh", "NC", "27601", "America/New_York", "919"),
    ("Tampa", "FL", "33601", "America/New_York", "813"),
    ("Cleveland", "OH", "44101", "America/New_York", "216"),
    ("Pittsburgh", "PA", "15201", "America/New_York", "412"),
    ("Cincinnati", "OH", "45201", "America/New_York", "513"),
    ("St. Louis", "MO", "63101", "America/Chicago", "314"),
    ("Orlando", "FL", "32801", "America/New_York", "407"),
    ("Richmond", "VA", "23219", "America/New_York", "804"),
    ("Washington", "DC", "20001", "America/New_York", "202"),
];

/// Cities elsewhere: `(city, country code, country, timezone, dialling prefix)`.
const WORLD_CITIES: &[(&str, &str, &str, &str, &str)] = &[
    ("London", "GB", "United Kingdom", "Europe/London", "44-20"),
    ("Dublin", "IE", "Ireland", "Europe/Dublin", "353-1"),
    ("Paris", "FR", "France", "Europe/Paris", "33-1"),
    ("Berlin", "DE", "Germany", "Europe/Berlin", "49-30"),
    ("Munich", "DE", "Germany", "Europe/Berlin", "49-89"),
    ("Frankfurt", "DE", "Germany", "Europe/Berlin", "49-69"),
    ("Zurich", "CH", "Switzerland", "Europe/Zurich", "41-44"),
    (
        "Amsterdam",
        "NL",
        "Netherlands",
        "Europe/Amsterdam",
        "31-20",
    ),
    ("Brussels", "BE", "Belgium", "Europe/Brussels", "32-2"),
    ("Madrid", "ES", "Spain", "Europe/Madrid", "34-91"),
    ("Barcelona", "ES", "Spain", "Europe/Madrid", "34-93"),
    ("Lisbon", "PT", "Portugal", "Europe/Lisbon", "351-21"),
    ("Rome", "IT", "Italy", "Europe/Rome", "39-06"),
    ("Milan", "IT", "Italy", "Europe/Rome", "39-02"),
    ("Vienna", "AT", "Austria", "Europe/Vienna", "43-1"),
    ("Warsaw", "PL", "Poland", "Europe/Warsaw", "48-22"),
    ("Stockholm", "SE", "Sweden", "Europe/Stockholm", "46-8"),
    ("Copenhagen", "DK", "Denmark", "Europe/Copenhagen", "45-33"),
    ("Toronto", "CA", "Canada", "America/Toronto", "1-416"),
    ("Vancouver", "CA", "Canada", "America/Vancouver", "1-604"),
    (
        "Mexico City",
        "MX",
        "Mexico",
        "America/Mexico_City",
        "52-55",
    ),
    ("Sao Paulo", "BR", "Brazil", "America/Sao_Paulo", "55-11"),
    (
        "Buenos Aires",
        "AR",
        "Argentina",
        "America/Argentina/Buenos_Aires",
        "54-11",
    ),
    ("Tokyo", "JP", "Japan", "Asia/Tokyo", "81-3"),
    ("Seoul", "KR", "South Korea", "Asia/Seoul", "82-2"),
    ("Beijing", "CN", "China", "Asia/Shanghai", "86-10"),
    ("Shanghai", "CN", "China", "Asia/Shanghai", "86-21"),
    ("Hong Kong", "HK", "Hong Kong", "Asia/Hong_Kong", "852"),
    ("Singapore", "SG", "Singapore", "Asia/Singapore", "65"),
    ("Mumbai", "IN", "India", "Asia/Kolkata", "91-22"),
    ("Bangalore", "IN", "India", "Asia/Kolkata", "91-80"),
    ("Dubai", "AE", "United Arab Emirates", "Asia/Dubai", "971-4"),
    ("Tel Aviv", "IL", "Israel", "Asia/Jerusalem", "972-3"),
    ("Sydney", "AU", "Australia", "Australia/Sydney", "61-2"),
    (
        "Melbourne",
        "AU",
        "Australia",
        "Australia/Melbourne",
        "61-3",
    ),
    (
        "Johannesburg",
        "ZA",
        "South Africa",
        "Africa/Johannesburg",
        "27-11",
    ),
];

/// `(name, code, timezone, dialling prefix)`; countries with several zones use the most
/// populous one.
const COUNTRIES: &[(&str, &str, &str, &str)] = &[
    ("Argentina", "AR", "America/Argentina/Buenos_Aires", "54"),
    ("Australia", "AU", "Australia/Sydney", "61"),
    ("Austria", "AT", "Europe/Vienna", "43"),
    ("Belgium", "BE", "Europe/Brussels", "32"),
    ("Brazil", "BR", "America/Sao_Paulo", "55"),
    ("Canada", "CA", "America/Toronto", "1"),
    ("Chile", "CL", "America/Santiago", "56"),
    ("China", "CN", "Asia/Shanghai", "86"),
    ("Colombia", "CO", "America/Bogota", "57"),
    ("Croatia", "HR", "Europe/Zagreb", "385"),
    ("Czech Republic", "CZ", "Europe/Prague", "420"),
    ("Denmark", "DK", "Europe/Copenhagen", "45"),
    ("Egypt", "EG", "Africa/Cairo", "20"),
    ("Estonia", "EE", "Europe/Tallinn", "372"),
    ("Finland", "FI", "Europe/Helsinki", "358"),
    ("France", "FR", "Europe/Paris", "33"),
    ("Germany", "DE", "Europe/Berlin", "49"),
    ("Greece", "GR", "Europe/Athens", "30"),
    ("Hong Kong", "HK", "Asia/Hong_Kong", "852"),
    ("Hungary", "HU", "Europe/Budapest", "36"),
    ("Iceland", "IS", "Atlantic/Reykjavik", "354"),
    ("India", "IN", "Asia/Kolkata", "91"),
    ("Indonesia", "ID", "Asia/Jakarta", "62"),
    ("Ireland", "IE", "Europe/Dublin", "353"),
    ("Israel", "IL", "Asia/Jerusalem", "972"),
    ("Italy", "IT", "Europe/Rome", "39"),
    ("Japan", "JP", "Asia/Tokyo", "81"),
    ("Kenya", "KE", "Africa/Nairobi", "254"),
    ("Luxembourg", "LU", "Europe/Luxembourg", "352"),
    ("Malaysia", "MY", "Asia/Kuala_Lumpur", "60"),
    ("Mexico", "MX", "America/Mexico_City", "52"),
    ("Morocco", "MA", "Africa/Casablanca", "212"),
    ("Netherlands", "NL", "Europe/Amsterdam", "31"),
    ("New Zealand", "NZ", "Pacific/Auckland", "64"),
    ("Nigeria", "NG", "Africa/Lagos", "234"),
    ("Norway", "NO", "Europe/Oslo", "47"),
    ("Peru", "PE", "America/Lima", "51"),
    ("Philippines", "PH", "Asia/Manila", "63"),
    ("Poland", "PL", "Europe/Warsaw", "48"),
    ("Portugal", "PT", "Europe/Lisbon", "351"),
    ("Romania", "RO", "Europe/Bucharest", "40"),
    ("Russia", "RU", "Europe/Moscow", "7"),
    ("Saudi Arabia", "SA", "Asia/Riyadh", "966"),
    ("Singapore", "SG", "Asia/Singapore", "65"),
    ("South Africa", "ZA", "Africa/Johannesburg", "27"),
    ("South Korea", "KR", "Asia/Seoul", "82"),
    ("Spain", "ES", "Europe/Madrid", "34"),
    ("Sweden", "SE", "Europe/Stockholm", "46"),
    ("Switzerland", "CH", "Europe/Zurich", "41"),
    ("Thailand", "TH", "Asia/Bangkok", "66"),
    ("Turkey", "TR", "Europe/Istanbul", "90"),
    ("Ukraine", "UA", "Europe/Kyiv", "380"),
    ("United Arab Emirates", "AE", "Asia/Dubai", "971"),
    ("United Kingdom", "GB", "Europe/London", "44"),
    ("United States", "US", "America/New_York", "1-555"),
    ("Uruguay", "UY", "America/Montevideo", "598"),
    ("Venezuela", "VE", "America/Caracas", "58"),
    ("Vietnam", "VN", "Asia/Ho_Chi_Minh", "84"),
];

/// Common short forms of city names, matched as whole words in the given case.
const CITY_ALIASES: &[(&str, &str)] = &[
    ("NYC", "New York"),
    ("SF", "San Francisco"),
    ("SFO", "San Francisco"),
    ("LAX", "Los Angeles"),
    ("DC", "Washington"),
    ("LON", "London"),
    ("PAR", "Paris"),
    ("BER", "Berlin"),
    ("AMS", "Amsterdam"),
    ("TYO", "Tokyo"),
    ("HK", "Hong Kong"),
    ("SIN", "Singapore"),
    ("SYD", "Sydney"),
];

/// `(code, name, timezone)`; states with several zones use the most populous one.
const US_STATES: &[(&str, &str, &str)] = &[
    ("AK", "Alaska", "America/Anchorage"),
    ("AL", "Alabama", "America/Chicago"),
    ("AR", "Arkansas", "America/Chicago"),
    ("AZ", "Arizona", "America/Phoenix"),
    ("CA", "California", "America/Los_Angeles"),
    ("CO", "Colorado", "America/Denver"),
    ("CT", "Connecticut", "America/New_York"),
    ("DC", "District of Columbia", "America/New_York"),
    ("DE", "Delaware", "America/New_York"),
    ("FL", "Florida", "America/New_York"),
    ("GA", "Georgia", "America/New_York"),
    ("HI", "Hawaii", "Pacific/Honolulu"),
    ("IA", "Iowa", "America/Chicago"),
    ("ID", "Idaho", "America/Denver"),
    ("IL", "Illinois", "America/Chicago"),
    ("IN", "Indiana", "America/New_York"),
    ("KS", "Kansas", "America/Chicago"),
    ("KY", "Kentucky", "America/New_York"),
    ("LA", "Louisiana", "America/Chicago"),
    ("MA", "Massachusetts", "America/New_York"),
    ("MD", "Maryland", "America/New_York"),
    ("ME", "Maine", "America/New_York"),
    ("MI", "Michigan", "America/Detroit"),
    ("MN", "Minnesota", "America/Chicago"),
    ("MO", "Missouri", "America/Chicago"),
    ("MS", "Mississippi", "America/Chicago"),
    ("MT", "Montana", "America/Denver"),
    ("NC", "North Carolina", "America/New_York"),
    ("ND", "North Dakota", "America/Chicago"),
    ("NE", "Nebraska", "America/Chicago"),
    ("NH", "New Hampshire", "America/New_York"),
    ("NJ", "New Jersey", "America/New_York"),
    ("NM", "New Mexico", "America/Denver"),
    ("NV", "Nevada", "America/Los_Angeles"),
    ("NY", "New York", "America/New_York"),
    ("OH", "Ohio", "America/New_York"),
    ("OK", "Oklahoma", "America/Chicago"),
    ("OR", "Oregon", "America/Los_Angeles"),
    ("PA", "Pennsylvania", "America/New_York"),
    ("RI", "Rhode Island", "America/New_York"),
    ("SC", "South Carolina", "America/New_York"),
    ("SD", "South Dakota", "America/Chicago"),
    ("TN", "Tennessee", "America/Chicago"),
    ("TX", "Texas", "America/Chicago"),
    ("UT", "Utah", "America/Denver"),
    ("VA", "Virginia", "America/New_York"),
    ("VT", "Vermont", "America/New_York"),
    ("WA", "Washington", "America/Los_Angeles"),
    ("WI", "Wisconsin", "America/Chicago"),
    ("WV", "West Virginia", "America/New_York"),
    ("WY", "Wyoming", "America/Denver"),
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

const EMAIL_DOMAINS: &[&str] = &[
    "example.com",
    "mail.example.org",
    "acme.io",
    "workmail.net",
    "demo.co",
];

/// Generate values for coherence groups and `@from` fields in `entity`, returning a
/// partial row with the coherent field values.
///
/// Group members whose type has no counterpart in the group are left to the normal field
/// generator.
pub fn generate_coherence_groups(
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
) -> Result<IndexMap<String, Value>, DatjitError> {
    let mut row = IndexMap::new();
    for (group_name, members) in &entity.coherence_groups {
        ctx.work.spend(1 + 2 * members.len())?;
        // The names in a group belong to one person, so they share one locale.
        let run_locale = members
            .iter()
            .filter_map(|m| own_locale(entity.fields.get(m)?, &entity.fields))
            .next()
            .map(|own| std::mem::replace(&mut ctx.locale, own.to_string()));
        let filled = generate_group(group_name, members, entity, ctx, rng, &mut row);
        if let Some(locale) = run_locale {
            ctx.locale = locale;
        }
        filled?;
    }
    for field in entity.fields.values() {
        if from_sources(field).is_some() {
            resolve_field(field, entity, ctx, rng, &mut row, &mut Vec::new())?;
        }
    }
    Ok(row)
}

/// The `@from` sources of a field that takes its value from them. A field with its own
/// value-producing decorator does not.
fn from_sources(field: &Field) -> Option<&[String]> {
    let overridden = field.decorators.iter().any(|d| {
        matches!(
            d,
            Decorator::Values(_)
                | Decorator::Llm { .. }
                | Decorator::LlmValues { .. }
                | Decorator::Pattern(PatternKind::Regex(_))
        )
    });
    let patterned = field
        .decorators
        .iter()
        .any(|d| matches!(d, Decorator::Pattern(_)));
    if overridden || (patterned && !uses_name_placeholders(field)) || is_set_later(field) {
        return None;
    }
    field.decorators.iter().find_map(|d| match d {
        Decorator::From(sources) if !sources.is_empty() => Some(sources.as_slice()),
        _ => None,
    })
}

/// Fields that the engine fills in after or apart from normal field generation.
fn is_set_later(field: &Field) -> bool {
    field.is_derived() || field.is_computed() || field.is_default_chain() || is_stateful(field)
}

/// Ensure `row` holds a value for `field`, generating or deriving it on demand.
/// `pending` lists the `@from` fields being resolved, to detect cycles.
fn resolve_field(
    field: &Field,
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
    row: &mut IndexMap<String, Value>,
    pending: &mut Vec<String>,
) -> Result<(), DatjitError> {
    if row.contains_key(&field.name) {
        return Ok(());
    }
    let error = |message: String| DatjitError::validation_field(&entity.name, &field.name, message);
    let Some(sources) = from_sources(field) else {
        // `refresh_derived` derives from these once they have a value.
        if !is_set_later(field) {
            let mut field_rng = rng.substream(&format!("field:{}", field.name));
            let (value, discriminator) =
                generate_single_row_field(field, entity, ctx, &mut field_rng)?;
            row.extend(discriminator);
            row.insert(field.name.clone(), value);
        }
        return Ok(());
    };
    if pending.contains(&field.name) {
        return Err(error("@from refers back to the field itself".into()));
    }
    pending.push(field.name.clone());
    for name in sources {
        let source = entity
            .fields
            .get(name)
            .ok_or_else(|| error(format!("@from source '{name}' is not a field")))?;
        resolve_field(source, entity, ctx, rng, row, pending)?;
    }
    pending.pop();
    let value = derive_field(field, entity, row, ctx, rng)?;
    row.insert(field.name.clone(), value);
    Ok(())
}

/// Derive `field` again if one of its `@from` sources only got its value, or got another
/// one (`replaced`), after `field` was derived.
pub(crate) fn refresh_derived(
    field: &Field,
    entity: &Entity,
    row: &mut IndexMap<String, Value>,
    ctx: &mut GenerationContext<'_>,
    row_rng: &SeededRng,
    replaced: &HashSet<String>,
) -> Result<(), DatjitError> {
    let is_stale = from_sources(field)
        .unwrap_or_default()
        .iter()
        .any(|name| replaced.contains(name) || entity.fields.get(name).is_some_and(is_set_later));
    if is_stale {
        // The same row takes the same `{seq}` numbers again.
        let used = field
            .decorators
            .iter()
            .map(|d| match d {
                Decorator::Pattern(PatternKind::Template(t)) => t.matches("{seq}").count() as u64,
                _ => 0,
            })
            .sum();
        let key = format!("{}.{}", entity.name, field.name);
        if let Some(counter) = ctx.counters.get_mut(&key) {
            *counter = counter.saturating_sub(used);
        }
        let mut rng = row_rng.substream(&format!("refresh:{}", field.name));
        let drawn = derive_field(field, entity, row, ctx, &mut rng)?;
        let mut value = drawn.clone();
        let mut attempt = 0;
        while field.is_unique() && attempt < MAX_NUMBERED && is_taken(&value, field, entity, ctx) {
            attempt += 1;
            ctx.work.spend(1)?;
            value = match numbered(&drawn, field, attempt) {
                Some(numbered) => numbered,
                None => {
                    let mut rng = rng.substream(&format!("unique:{attempt}"));
                    derive_field(field, entity, row, ctx, &mut rng)?
                }
            };
        }
        row.insert(field.name.clone(), value);
    }
    Ok(())
}

/// Values tried for a `@unique` field that is derived again, before the row is given up.
const MAX_NUMBERED: usize = 20_000;

/// Redraws of a username, which ends in a random number below 1000, before it is numbered.
const USERNAME_DRAWS: usize = 1_000;

/// The `n`th variant of `drawn`, the value first derived for a `@unique` field: a number after
/// the local part of an email address, the words of a slug or the name in a username. `None` if
/// a number makes no sense in the field, or if drawing again may still give a free value.
pub(crate) fn numbered(drawn: &Value, field: &Field, n: usize) -> Option<Value> {
    let text = drawn.as_str()?;
    let with = |stem: &str, end: &str| {
        let (_, max) = text_length_bounds(field);
        let room = max.saturating_sub(end.chars().count());
        let stem: String = stem.chars().take(room).collect();
        let stem = stem.trim_end_matches('-');
        Some(Value::String(format!("{stem}{end}")))
    };
    if let Some((local, domain)) = text.split_once('@') {
        return with(local, &format!("{n}@{domain}"));
    }
    from_sources(field)?;
    match role_of(field)? {
        Role::Slug if !text.is_empty() => with(text, &format!("-{}", n + 1)),
        Role::Username if n >= USERNAME_DRAWS => with(
            text.trim_end_matches(|c: char| c.is_ascii_digit()),
            &n.to_string(),
        ),
        _ => None,
    }
}

/// Whether an emitted row already holds `value` in the `@unique` field `field`.
fn is_taken(value: &Value, field: &Field, entity: &Entity, ctx: &GenerationContext<'_>) -> bool {
    ctx.unique_sets
        .get(&(entity.name.clone(), field.name.clone()))
        .is_some_and(|taken| taken.contains(value))
}

/// Derive the value of a `@from` field from its sources in `row`, then apply the field's
/// own null chance, decorators and type. A null or missing source gives a null value.
pub fn derive_field(
    field: &Field,
    entity: &Entity,
    row: &IndexMap<String, Value>,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
) -> Result<Value, DatjitError> {
    let sources = from_sources(field).unwrap_or_default();
    let values: Vec<&Value> = sources
        .iter()
        .map(|name| row.get(name).unwrap_or(&Value::Null))
        .collect();
    // Nulls and decorators draw from their own stream, so `rng` advances by a fixed amount
    // per derived email, phone or username.
    let mut own_rng = rng.substream(&format!("from:{}", field.name));

    let derived = if uses_name_placeholders(field) {
        let null = values.iter().take(2).any(|v| v.is_null());
        let names = (!null).then(|| {
            let mut slugs = name_words(&values).into_iter().map(|w| name_slug(&w));
            let first = slugs.next().unwrap_or_default();
            let last = slugs.next().unwrap_or_else(|| first.clone());
            (first, last)
        });
        generate_from_pattern(field, entity, names.as_ref(), ctx, &mut own_rng)?
    } else {
        // This draws the same from `rng` whether or not the value is used.
        let derived = relate(field, sources, &values, entity, ctx, rng);
        if values.iter().any(|v| v.is_null()) {
            Some(Value::Null)
        } else {
            match (derived, plain_type(field, sources, entity)) {
                (None, Some(semantic)) => Some(sample_semantic(&semantic, ctx, &mut own_rng)?),
                (derived, _) => derived,
            }
        }
    };
    match derived {
        Some(value) => finish_derived_value(value, field, entity, ctx, &mut own_rng),
        // The type has no known relation to its sources.
        None => {
            let mut field_rng = rng.substream(&format!("field:{}", field.name));
            Ok(generate_field(field, entity, ctx, &mut field_rng)?.value)
        }
    }
}

/// The value that the sources determine for `field`, if there is a known relation.
fn relate(
    field: &Field,
    sources: &[String],
    values: &[&Value],
    entity: &Entity,
    ctx: &GenerationContext<'_>,
    rng: &mut impl Rng,
) -> Option<Value> {
    let types = || {
        let known = sources.iter().filter_map(|name| entity.fields.get(name));
        known.map(|source| &source.type_expr)
    };
    let country = match sources {
        [source] => entity.fields.get(source).filter(|f| holds_country(f)),
        _ => None,
    };
    let derived = derive_by_role(role_of(field), values, country.is_some(), ctx, rng);
    if let TypeExpr::Semantic(_) = field.type_expr.unwrap_nullable() {
        if types().next().is_some()
            && !types().any(|source| has_known_derivation(&field.type_expr, source))
        {
            return None;
        }
    }
    match plain_type(field, sources, entity) {
        Some(_) if matches!(role_of(field), Some(Role::FirstName | Role::LastName)) => None,
        Some(_) => derived,
        None => derived.or_else(|| copy_source(field, sources, values, entity, ctx.doc)),
    }
}

fn holds_country(field: &Field) -> bool {
    match field.type_expr.unwrap_nullable() {
        TypeExpr::Semantic(st) => st.full_name() == "address.country",
        TypeExpr::Primitive(PrimitiveType::String(_)) | TypeExpr::Enum(_) => {
            name_tokens(&field.name).iter().any(|w| w == "country")
        }
        _ => false,
    }
}

/// The semantic type to generate for a plain string that is, by its name, a phone number, a
/// first name and so on, when its source is of another meaning and so is no text to copy.
fn plain_type(field: &Field, sources: &[String], entity: &Entity) -> Option<SemanticType> {
    if !matches!(
        field.type_expr.unwrap_nullable(),
        TypeExpr::Primitive(PrimitiveType::String(_))
    ) {
        return None;
    }
    let source = entity.fields.get(sources.first()?)?;
    let role = role_of(field)?;
    let source_role = role_of(source);
    if source_role == Some(role) {
        return None;
    }
    let semantic = match role {
        Role::Phone => SemanticType::new("phone", ""),
        Role::Timezone => SemanticType::new("timezone", ""),
        Role::State if source_role.is_some() => SemanticType::new("address", "state"),
        Role::Zip if source_role.is_some() => SemanticType::new("address", "zip"),
        Role::FirstName => return unrelated_name("first", source),
        Role::LastName => return unrelated_name("last", source),
        _ => return None,
    };
    Some(semantic)
}

fn unrelated_name(part: &str, source: &Field) -> Option<SemanticType> {
    let name = SemanticType::new("person", part);
    let ty = TypeExpr::Semantic(name.clone());
    (!has_known_derivation(&ty, &source.type_expr)).then_some(name)
}

/// Copy the source when the target can hold it as is.
fn copy_source(
    field: &Field,
    sources: &[String],
    values: &[&Value],
    entity: &Entity,
    doc: &DdlDocument,
) -> Option<Value> {
    let ty = field.type_expr.unwrap_nullable();
    if matches!(ty, TypeExpr::Primitive(PrimitiveType::String(_))) && values.len() > 1 {
        return Some(Value::String(join(values)));
    }
    let source = entity.fields.get(sources.first()?)?;
    let same_type = source.type_expr.unwrap_nullable() == ty;
    let convertible = match ty {
        TypeExpr::Primitive(_) | TypeExpr::Enum(EnumRef::Inline(_)) => true,
        TypeExpr::Semantic(st) => st.namespace == "currency",
        _ => false,
    };
    if convertible {
        coerce_to_type(values.first()?.unwrap_ref().clone(), ty, doc).ok()
    } else {
        same_type.then(|| values.first().map(|v| (*v).clone()))?
    }
}

/// What a field means within a group or a derivation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Email,
    Username,
    FullName,
    FirstName,
    LastName,
    Slug,
    Age,
    Phone,
    Timezone,
    /// Bare city name.
    City,
    /// `City, ST`, the form used for plain strings.
    CityAndState,
    State,
    Zip,
    Country,
    CountryCode,
    Address,
    CardNetwork,
}

impl Role {
    fn is_location(self) -> bool {
        matches!(
            self,
            Role::Phone
                | Role::Timezone
                | Role::City
                | Role::CityAndState
                | Role::State
                | Role::Zip
                | Role::Country
                | Role::CountryCode
                | Role::Address
        )
    }

    fn is_identity(self) -> bool {
        matches!(
            self,
            Role::Email | Role::Username | Role::FullName | Role::FirstName | Role::LastName
        )
    }
}

fn role_of(field: &Field) -> Option<Role> {
    match field.type_expr.unwrap_nullable() {
        TypeExpr::Semantic(st) => match st.full_name().as_str() {
            "email" => Some(Role::Email),
            "person.username" => Some(Role::Username),
            "person.full" => Some(Role::FullName),
            "person.first" => Some(Role::FirstName),
            "person.last" => Some(Role::LastName),
            "person.age" => Some(Role::Age),
            "slug" => Some(Role::Slug),
            "phone" | "phone.mobile" | "phone.landline" => Some(Role::Phone),
            "timezone" => Some(Role::Timezone),
            "address.city" => Some(Role::City),
            "address.state" => Some(Role::State),
            "address.zip" => Some(Role::Zip),
            "address.country" => Some(Role::Country),
            "address.full" => Some(Role::Address),
            "credit_card.type" => Some(Role::CardNetwork),
            _ => None,
        },
        TypeExpr::Primitive(PrimitiveType::String(_)) => role_of_name(&field.name),
        TypeExpr::Primitive(PrimitiveType::Int(_)) => Some(Role::Age),
        _ => None,
    }
}

/// Role of a plain string field, judged by the words of its name.
fn role_of_name(name: &str) -> Option<Role> {
    let words = name_tokens(name);
    let has = |options: &[&str]| words.iter().any(|w| options.contains(&w.as_str()));
    let pair = |a: &str, b: &str| words.windows(2).any(|w| w[0] == a && w[1] == b);
    Some(if has(&["email", "emails"]) {
        Role::Email
    } else if has(&["username", "handle"]) || pair("user", "name") {
        Role::Username
    } else if has(&["timezone", "tz"]) || pair("time", "zone") {
        Role::Timezone
    } else if has(&["phone", "tel", "telephone"]) {
        Role::Phone
    } else if has(&["zip", "zipcode", "postal", "postcode"]) {
        Role::Zip
    } else if has(&["firstname"]) || pair("first", "name") || words == ["first"] {
        Role::FirstName
    } else if has(&["lastname", "surname"]) || pair("last", "name") || words == ["last"] {
        Role::LastName
    } else if has(&["fullname"])
        || pair("full", "name")
        || pair("display", "name")
        || words == ["name"]
    {
        Role::FullName
    } else if has(&["slug"]) {
        Role::Slug
    } else if has(&["address", "street"]) {
        Role::Address
    } else if has(&["office", "city", "location"]) {
        Role::CityAndState
    } else if has(&["state", "region"]) {
        Role::State
    } else if has(&["country"]) {
        Role::CountryCode
    } else {
        return None;
    })
}

/// Lowercase words of a snake_case, kebab-case or camelCase name.
fn name_tokens(name: &str) -> Vec<String> {
    let mut words = vec![String::new()];
    let mut after_lowercase = false;
    for c in name.chars() {
        if !c.is_alphanumeric() || (c.is_uppercase() && after_lowercase) {
            words.push(String::new());
        }
        if c.is_alphanumeric() {
            if let Some(word) = words.last_mut() {
                word.extend(c.to_lowercase());
            }
        }
        after_lowercase = c.is_lowercase();
    }
    words.retain(|w| !w.is_empty());
    words
}

fn generate_group(
    group_name: &str,
    members: &[String],
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
    rng: &mut SeededRng,
    row: &mut IndexMap<String, Value>,
) -> Result<(), DatjitError> {
    let fields: Vec<&Field> = members
        .iter()
        .filter_map(|m| entity.fields.get(m))
        .collect();
    let roles: Vec<Option<Role>> = fields.iter().map(|f| role_of(f)).collect();
    let group_words = name_tokens(group_name);
    let named = |options: &[&str]| group_words.iter().any(|w| options.contains(&w.as_str()));
    let count = |belongs: fn(Role) -> bool| roles.iter().flatten().filter(|r| belongs(**r)).count();

    let location = named(&["location", "address", "geo"]) || count(Role::is_location) >= 2;
    let identity = named(&["identity", "person", "name"]) || count(Role::is_identity) >= 2;

    // Members that keep their own generator, or are derived from a source by name.
    let fillable = |field: &Field| {
        !is_set_later(field)
            && !field.is_auto()
            && !field.is_primary()
            && !field.decorators.iter().any(|d| {
                matches!(
                    d,
                    Decorator::From(_)
                        | Decorator::Pattern(_)
                        | Decorator::Values(_)
                        | Decorator::Llm { .. }
                        | Decorator::LlmValues { .. }
                )
            })
    };

    if location {
        let (city, state, zip, timezone) = COUPLED_CITIES[rng.gen_range(0..COUPLED_CITIES.len())];
        let mut place = Place::in_us(city, state, zip, timezone, derive_area_code(zip));
        // A city member with a fixed set of values decides the place for the others.
        for field in &fields {
            if role_of(field).is_none() && role_of_name(&field.name) == Some(Role::CityAndState) {
                resolve_field(field, entity, ctx, rng, row, &mut Vec::new())?;
                if let Some(found) = row
                    .get(&field.name)
                    .and_then(|v| find_place(&v.to_output_string()))
                {
                    place = found;
                }
            }
        }
        for (field, role) in fields.iter().zip(&roles) {
            let Some(role) = role.filter(|r| r.is_location() && fillable(field)) else {
                continue;
            };
            if let Some(value) = place.value(role, rng) {
                insert_member(value, field, entity, ctx, rng, row)?;
            }
        }
    }

    if identity {
        let first = sample_name("first", ctx, rng)?;
        let last = sample_name("last", ctx, rng)?;
        let domain = EMAIL_DOMAINS[rng.gen_range(0..EMAIL_DOMAINS.len())];
        let number: u32 = rng.gen_range(1..999);
        for (field, role) in fields.iter().zip(&roles) {
            if !fillable(field) {
                continue;
            }
            let value = match role {
                Some(Role::FirstName) => first.clone(),
                Some(Role::LastName) => last.clone(),
                Some(Role::FullName) => format!("{first} {last}"),
                Some(Role::Email) => {
                    format!("{}.{}@{domain}", name_slug(&first), name_slug(&last))
                }
                Some(Role::Username) => format!("{}{number}", name_slug(&first)),
                _ => continue,
            };
            insert_member(Value::String(value), field, entity, ctx, rng, row)?;
        }
    }

    if !location && !identity {
        for field in fields {
            if fillable(field) && !row.contains_key(&field.name) && !is_filled_by_other(field) {
                resolve_field(field, entity, ctx, rng, row, &mut Vec::new())?;
            }
        }
    }
    Ok(())
}

/// Discriminator columns are written together with their polymorphic reference.
fn is_filled_by_other(field: &Field) -> bool {
    field.discriminator_for.is_some()
}

fn insert_member(
    value: Value,
    field: &Field,
    entity: &Entity,
    ctx: &mut GenerationContext<'_>,
    rng: &SeededRng,
    row: &mut IndexMap<String, Value>,
) -> Result<(), DatjitError> {
    let mut own_rng = rng.substream(&format!("from:{}", field.name));
    let value = finish_derived_value(value, field, entity, ctx, &mut own_rng)?;
    row.insert(field.name.clone(), value);
    Ok(())
}

fn sample_name(
    part: &str,
    ctx: &GenerationContext<'_>,
    rng: &mut SeededRng,
) -> Result<String, DatjitError> {
    let value = sample_semantic(&SemanticType::new("person", part), ctx, rng)?;
    Ok(value.to_output_string())
}

/// Derive a value for `role` from the sources. `None` when they do not determine one.
fn derive_by_role(
    role: Option<Role>,
    values: &[&Value],
    is_country: bool,
    ctx: &GenerationContext<'_>,
    rng: &mut impl Rng,
) -> Option<Value> {
    match (role?, values.first()?.unwrap_ref()) {
        (Role::Age, Value::Date(date) | Value::DateTime(date)) => {
            Some(Value::Int(compute_years_since(date, ctx.clock.now())))
        }
        (role, _) => derive_text(role, values, is_country, rng),
    }
}

fn derive_text(
    role: Role,
    values: &[&Value],
    is_country: bool,
    rng: &mut impl Rng,
) -> Option<Value> {
    if role.is_location() {
        let text = join(values);
        let place = if is_country {
            find_country(&text)
        } else {
            find_place(&text)
        };
        if place.is_none() && role == Role::Phone {
            // Unused draws: fields derived later keep their values.
            phone_number("", rng);
        }
        return place?.value(role, rng);
    }
    let words = name_words(values);
    let first = words.first().cloned().unwrap_or_default();
    let last = words.last().cloned().unwrap_or_default();
    match role {
        Role::Email => {
            let domain = EMAIL_DOMAINS[rng.gen_range(0..EMAIL_DOMAINS.len())];
            if values.len() == 1 && first.contains('@') {
                return Some(Value::String(first));
            }
            let local: Vec<String> = words.iter().map(|w| name_slug(w)).collect();
            Some(Value::String(format!("{}@{domain}", local.join("."))))
        }
        Role::Username => {
            let number: u32 = rng.gen_range(1..999);
            Some(Value::String(format!("{}{number}", name_slug(&first))))
        }
        Role::FullName => Some(Value::String(join(values))),
        Role::FirstName => Some(Value::String(first)),
        Role::LastName => Some(Value::String(last)),
        Role::Slug => Some(Value::String(slugify(&join(values)))),
        Role::CardNetwork => {
            let network = match first.chars().next()? {
                '3' => "amex",
                '4' => "visa",
                '5' => "mastercard",
                '6' => "discover",
                _ => return None,
            };
            Some(Value::String(network.into()))
        }
        _ => None,
    }
}

fn join(values: &[&Value]) -> String {
    let texts: Vec<String> = values.iter().map(|v| v.to_output_string()).collect();
    texts.join(" ")
}

/// The words that name a person: the first and last word of a single source, or the first
/// two sources as a whole. One word when there is no more.
fn name_words(values: &[&Value]) -> Vec<String> {
    if values.len() > 1 {
        return values
            .iter()
            .take(2)
            .map(|v| v.to_output_string())
            .collect();
    }
    let text = join(values);
    let mut words = text.split_whitespace();
    let ends = [words.next(), words.next_back()];
    ends.into_iter().flatten().map(str::to_string).collect()
}

/// Lowercase ASCII letters and digits of a name, without accents. A name with none, such
/// as one in another script, becomes `user` plus the code of its first character.
fn name_slug(name: &str) -> String {
    let mut slug = String::with_capacity(name.len());
    for c in name.to_lowercase().chars() {
        match c {
            'a'..='z' | '0'..='9' => slug.push(c),
            'à'..='å' | 'ā' | 'ă' | 'ą' => slug.push('a'),
            'æ' => slug.push_str("ae"),
            'ç' | 'ć' | 'č' => slug.push('c'),
            'ď' | 'đ' | 'ð' => slug.push('d'),
            'è'..='ë' | 'ē' | 'ė' | 'ę' | 'ě' => slug.push('e'),
            'ğ' => slug.push('g'),
            'ì'..='ï' | 'ī' | 'į' | 'ı' => slug.push('i'),
            'ł' => slug.push('l'),
            'ñ' | 'ń' | 'ň' => slug.push('n'),
            'ò'..='ö' | 'ø' | 'ō' | 'ő' => slug.push('o'),
            'œ' => slug.push_str("oe"),
            'ř' => slug.push('r'),
            'ś' | 'š' | 'ş' | 'ș' => slug.push('s'),
            'ß' => slug.push_str("ss"),
            'ť' | 'ţ' | 'ț' => slug.push('t'),
            'ù'..='ü' | 'ū' | 'ů' | 'ű' => slug.push('u'),
            'ý' | 'ÿ' => slug.push('y'),
            'ź' | 'ż' | 'ž' => slug.push('z'),
            _ => {}
        }
    }
    if slug.is_empty() {
        let code = name.trim().chars().next().map_or(0, u32::from);
        slug = format!("user{code:x}");
    }
    slug
}

/// A city with everything that must agree with it.
#[derive(Debug, Clone, PartialEq)]
struct Place {
    /// Empty when only the state or the country is known.
    city: &'static str,
    state: &'static str,
    zip: &'static str,
    country_code: &'static str,
    country: &'static str,
    timezone: &'static str,
    dialling: String,
}

impl Place {
    fn in_us(
        city: &'static str,
        state: &'static str,
        zip: &'static str,
        timezone: &'static str,
        area_code: &str,
    ) -> Self {
        Self {
            city,
            state,
            zip,
            country_code: "US",
            country: "United States",
            timezone,
            dialling: format!("1-{area_code}"),
        }
    }

    fn in_country(
        &(country, country_code, timezone, dialling): &(
            &'static str,
            &'static str,
            &'static str,
            &'static str,
        ),
    ) -> Self {
        Self {
            city: "",
            state: "",
            zip: "",
            country_code,
            country,
            timezone,
            dialling: dialling.to_string(),
        }
    }

    fn value(&self, role: Role, rng: &mut impl Rng) -> Option<Value> {
        let known = |text: &str| (!text.is_empty()).then(|| Value::String(text.to_string()));
        match role {
            Role::Phone => Some(phone_number(&self.dialling, rng)),
            Role::Timezone => known(self.timezone),
            Role::City => known(self.city),
            Role::CityAndState if self.city.is_empty() => None,
            Role::CityAndState if self.state.is_empty() => known(self.city),
            Role::CityAndState => known(&format!("{}, {}", self.city, self.state)),
            Role::State => known(self.state),
            Role::Zip => known(self.zip),
            Role::Country => known(self.country),
            Role::CountryCode => known(self.country_code),
            Role::Address if self.city.is_empty() => None,
            Role::Address => {
                let number = rng.gen_range(100..9999);
                let street = STREET_NAMES[rng.gen_range(0..STREET_NAMES.len())];
                let suffix = STREET_SUFFIXES[rng.gen_range(0..STREET_SUFFIXES.len())];
                let region = if self.state.is_empty() {
                    self.country.to_string()
                } else {
                    format!("{} {}", self.state, self.zip)
                };
                known(&format!(
                    "{number} {street} {suffix}, {}, {region}",
                    self.city
                ))
            }
            _ => None,
        }
    }
}

fn phone_number(dialling: &str, rng: &mut impl Rng) -> Value {
    Value::String(format!(
        "+{dialling}-{:03}-{:04}",
        rng.gen_range(200..999),
        rng.gen_range(1000..9999)
    ))
}

fn words_of(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
}

/// Whether the words of `name` appear next to each other in `words`.
fn mentions(words: &[&str], name: &str, same: fn(&str, &str) -> bool) -> bool {
    (0..words.len()).any(|start| {
        let mut rest = words[start..].iter();
        words_of(name).all(|n| rest.next().is_some_and(|w| same(w, n)))
    })
}

/// Find the place that a text such as `Austin, TX`, `Tokyo` or `NYC` names. Only whole
/// words match: "Chicago" does not contain the state "CA".
fn find_place(text: &str) -> Option<Place> {
    let words: Vec<&str> = words_of(text).collect();
    let exactly = |name: &str| mentions(&words, name, |a, b| a == b);
    let alias = CITY_ALIASES
        .iter()
        .find(|(short, _)| exactly(short))
        .map(|(_, city)| *city);
    let names =
        |city: &str| alias == Some(city) || mentions(&words, city, str::eq_ignore_ascii_case);

    let coded = US_STATES
        .iter()
        .find(|(code, ..)| exactly(code))
        .filter(|(code, ..)| alias.is_none() || *code != "DC");
    let agrees = |state: &str| coded.is_none_or(|(code, ..)| *code == state);

    let us_city = COUPLED_CITIES
        .iter()
        .find(|(city, state, ..)| names(city) && agrees(state))
        .map(|&(city, state, zip, tz)| Place::in_us(city, state, zip, tz, derive_area_code(zip)))
        .or_else(|| {
            OTHER_US_CITIES
                .iter()
                .find(|(city, state, ..)| names(city) && agrees(state))
                .map(|&(city, state, zip, tz, area)| Place::in_us(city, state, zip, tz, area))
        });
    if us_city.is_some() {
        return us_city;
    }
    let world_city = WORLD_CITIES.iter().find(|(city, ..)| names(city));
    if let Some(&(city, country_code, country, timezone, dialling)) = world_city {
        return Some(Place {
            city,
            state: "",
            zip: "",
            country_code,
            country,
            timezone,
            dialling: dialling.to_string(),
        });
    }
    coded
        .or_else(|| US_STATES.iter().find(|(_, name, _)| names(name)))
        .map(|&(code, _, timezone)| Place::in_us("", code, "", timezone, "555"))
        .or_else(|| {
            let country = COUNTRIES.iter().find(|(name, ..)| names(name));
            country.map(Place::in_country)
        })
}

/// The country whose name or code is `text`.
fn find_country(text: &str) -> Option<Place> {
    let text = text.trim();
    let is_named =
        |name: &str, code: &str| text.eq_ignore_ascii_case(name) || text.eq_ignore_ascii_case(code);
    let country = COUNTRIES
        .iter()
        .find(|(name, code, ..)| is_named(name, code));
    country.map(Place::in_country)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use datjit_core::model::entity::{Entity, Field};
    use datjit_core::ports::{FixedClock, NoopWarningSink};
    use datjit_core::types::{PrimitiveType, SemanticType, TypeExpr};
    use datjit_core::validate::BUILTIN_SEMANTIC_TYPES;
    use datjit_corpus::CorpusRegistry;

    fn make_ctx(doc: &DdlDocument) -> GenerationContext<'_> {
        GenerationContext::new(
            doc,
            "en-US".into(),
            Some(Arc::new(CorpusRegistry::new("en-US"))),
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

    /// `has_known_derivation` and the generator must agree on every pair of semantic types.
    #[test]
    fn test_known_derivations_are_the_ones_made() {
        let doc = DdlDocument::new("test");
        let types: Vec<SemanticType> = BUILTIN_SEMANTIC_TYPES
            .iter()
            .map(|name| name.split_once('.').unwrap_or((name, "")))
            .map(|(namespace, tag)| SemanticType::new(namespace, tag))
            .collect();
        let ctx = make_ctx(&doc);
        let mut entity = Entity::new("E");
        let mut drifted = Vec::new();
        for source_type in &types {
            let source = Field::new("source", TypeExpr::Semantic(source_type.clone()));
            entity.fields.insert("source".into(), source.clone());
            let mut rng = SeededRng::new(3);
            let samples: Vec<Value> = (0..60)
                .map(|_| sample_semantic(source_type, &ctx, &mut rng).unwrap())
                .collect();
            for target_type in &types {
                let target = Field::new("target", TypeExpr::Semantic(target_type.clone()));
                let made = samples.iter().any(|value| {
                    let names = ["source".to_string()];
                    relate(&target, &names, &[value], &entity, &ctx, &mut rng).is_some()
                });
                if made != has_known_derivation(&target.type_expr, &source.type_expr) {
                    drifted.push(format!("{target_type:?} from {source_type:?}: {made}"));
                }
            }
        }
        assert!(drifted.is_empty(), "{drifted:#?}");
    }
}
