use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use datjit_core::error::DatjitError;
use datjit_core::ports::corpus::{CorpusEntry, CorpusProvider};
use datjit_core::types::SemanticType;
use datjit_core::value::Value;
use rand::Rng;

use crate::embedded;
use crate::overlay::{
    corpus_filename, default_overlay_dir, effective_weight, parse_overlay_entries,
    sample_weighted_entries, valid_locale, valid_overlay_key,
};

/// Canonical embedded corpus keys exposed by [`CorpusRegistry::keys`] and [`CorpusRegistry::list`].
const EMBEDDED_KEYS: &[&str] = &[
    "address.cities",
    "address.countries",
    "address.states",
    "address.streets",
    "address.zip_prefixes",
    "color.names",
    "company.catch_phrases",
    "company.industries",
    "company.names",
    "email_domains",
    "file.extensions",
    "job.departments",
    "job.titles",
    "mime.types",
    "person.bios",
    "person.first_names",
    "person.last_names",
    "person.prefixes",
    "person.suffixes",
    "person.usernames",
    "phone_area_codes",
    "product.descriptions",
    "product.titles",
    "text.paragraphs",
    "text.sentences",
    "text.words",
    "timezones",
];

/// Thread-safe lazy loader for structured built-in corpus JSON array files.
struct LazyJsonArrayCache {
    base_dir: Option<PathBuf>,
    entries: RwLock<HashMap<String, Option<Arc<Vec<serde_json::Value>>>>>,
}

impl LazyJsonArrayCache {
    fn new(base_dir: Option<PathBuf>) -> Self {
        Self {
            base_dir,
            entries: RwLock::new(HashMap::new()),
        }
    }

    fn get(&self, rel_path: &str) -> Option<Arc<Vec<serde_json::Value>>> {
        if let Ok(guard) = self.entries.read() {
            if let Some(cached) = guard.get(rel_path) {
                return cached.clone();
            }
        }
        let loaded = self.base_dir.as_ref().and_then(|dir| {
            let path = dir.join(rel_path);
            let data = std::fs::read_to_string(&path).ok()?;
            let value = serde_json::from_str::<serde_json::Value>(&data).ok()?;
            value.as_array().cloned().map(Arc::new)
        });
        if let Ok(mut guard) = self.entries.write() {
            guard.insert(rel_path.to_string(), loaded.clone());
        }
        loaded
    }
}

/// Corpus registry that provides data for semantic type generation.
///
/// Lazily loads arbitrary overlay JSON files and downloaded structured corpus datasets
/// from the configured overlay directory (defaulting to [`default_overlay_dir`]),
/// falling back to the rich embedded corpus for zero-config offline operation.
pub struct CorpusRegistry {
    locale: String,
    overlay_dir: Option<PathBuf>,
    raw_cache: LazyJsonArrayCache,
    overlay_cache: RwLock<HashMap<String, Option<Arc<Vec<CorpusEntry>>>>>,
}

impl CorpusRegistry {
    /// Construct a registry bound to `locale` using [`default_overlay_dir`] with lazy loading.
    pub fn new(locale: &str) -> Self {
        Self::with_overlay_dir(locale, default_overlay_dir())
    }

    /// Construct a registry bound to `locale` reading overlays from an explicit `overlay_dir`.
    pub fn with_overlay_dir(locale: &str, overlay_dir: impl Into<PathBuf>) -> Self {
        let dir = overlay_dir.into();
        Self {
            locale: locale.to_string(),
            overlay_dir: Some(dir.clone()),
            raw_cache: LazyJsonArrayCache::new(Some(dir)),
            overlay_cache: RwLock::new(HashMap::new()),
        }
    }

    /// Construct a purely embedded registry that performs zero filesystem reads.
    pub fn embedded_only(locale: &str) -> Self {
        Self {
            locale: locale.to_string(),
            overlay_dir: None,
            raw_cache: LazyJsonArrayCache::new(None),
            overlay_cache: RwLock::new(HashMap::new()),
        }
    }

    /// Active overlay directory, if enabled.
    pub fn overlay_dir(&self) -> Option<&Path> {
        self.overlay_dir.as_deref()
    }

    /// Lazily load and cache normalized overlay entries for `(locale, key)`.
    fn load_overlay_entries(&self, locale: &str, key: &str) -> Option<Arc<Vec<CorpusEntry>>> {
        let dir = self.overlay_dir.as_ref()?;
        if !valid_overlay_key(key) {
            return None;
        }
        let effective_locale = if locale.is_empty() {
            self.locale.as_str()
        } else {
            locale
        };
        let cache_key = format!("{effective_locale}\0{key}");
        if let Ok(guard) = self.overlay_cache.read() {
            if let Some(cached) = guard.get(&cache_key) {
                return cached.clone();
            }
        }

        let loaded = read_overlay_entries(dir, effective_locale, key).map(Arc::new);
        if let Ok(mut guard) = self.overlay_cache.write() {
            guard.insert(cache_key, loaded.clone());
        }
        loaded
    }

    /// Sample a weighted string from the first matching overlay key in `candidates`.
    fn sample_overlay_any(
        &self,
        locale: &str,
        candidates: &[&str],
        rng: &mut dyn rand::RngCore,
    ) -> Option<String> {
        for &key in candidates {
            if let Some(entries) = self.load_overlay_entries(locale, key) {
                if let Some(val) = sample_weighted_entries(&entries, rng) {
                    return Some(val);
                }
            }
        }
        None
    }

    /// Try to sample an accounting plan entry from the external corpus.
    /// Returns (code, local_name, english_name) if found.
    /// `level` filters by code digit length: 1 = groups, 2 = subgroups, 3+ = accounts.
    fn sample_accounting_plan(
        &self,
        country: &str,
        level: u64,
        rng: &mut dyn rand::RngCore,
    ) -> Option<(String, String, String)> {
        let arr = self.raw_cache.get("shared/accounting_plans.json")?;
        let filtered: Vec<_> = arr
            .iter()
            .filter(|v| {
                let c = v.get("country").and_then(|c| c.as_str()).unwrap_or("");
                let l = v.get("level").and_then(|l| l.as_u64()).unwrap_or(0);
                c == country && l == level
            })
            .collect();
        if filtered.is_empty() {
            return None;
        }
        let entry = filtered[rng.gen_range(0..filtered.len())];
        let code = entry.get("code").and_then(|v| v.as_str())?.to_string();
        let name = entry
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let name_en = entry
            .get("name_en")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        Some((code, name, name_en))
    }

    /// Try to sample a first name from overlay or downloaded corpus (weighted).
    fn sample_first_name_from_corpus(
        &self,
        locale: &str,
        rng: &mut dyn rand::RngCore,
    ) -> Option<String> {
        if let Some(val) =
            self.sample_overlay_any(locale, &["person.first", "person.first_names"], rng)
        {
            return Some(val);
        }
        if valid_locale(locale) {
            let loc_path = format!("{locale}/person_first.json");
            if let Some(arr) = self.raw_cache.get(&loc_path) {
                if let Some(val) = sample_weighted_name(&arr, rng) {
                    return Some(val);
                }
            }
        }
        let arr = self.raw_cache.get("en-US/person_first.json")?;
        sample_weighted_name(&arr, rng)
    }

    /// Try to sample a last name from overlay or downloaded corpus (weighted).
    fn sample_last_name_from_corpus(
        &self,
        locale: &str,
        rng: &mut dyn rand::RngCore,
    ) -> Option<String> {
        if let Some(val) =
            self.sample_overlay_any(locale, &["person.last", "person.last_names"], rng)
        {
            return Some(val);
        }
        if valid_locale(locale) {
            let loc_path = format!("{locale}/person_last.json");
            if let Some(arr) = self.raw_cache.get(&loc_path) {
                if let Some(val) = sample_weighted_name(&arr, rng) {
                    return Some(val);
                }
            }
        }
        let arr = self.raw_cache.get("en-US/person_last.json")?;
        sample_weighted_name(&arr, rng)
    }

    fn discover_overlay_keys(&self) -> Vec<String> {
        let Some(dir) = self.overlay_dir.as_ref() else {
            return Vec::new();
        };
        let mut reverse = HashMap::new();
        for &k in EMBEDDED_KEYS {
            if let Some(stem) = corpus_filename(k).strip_suffix(".json") {
                reverse.insert(stem.to_string(), k.to_string());
            }
        }

        let mut search_dirs = Vec::with_capacity(4);
        if valid_locale(&self.locale) {
            search_dirs.push(dir.join(&self.locale));
        }
        search_dirs.push(dir.clone());
        search_dirs.push(dir.join("data"));
        search_dirs.push(dir.join("shared"));

        let mut discovered = BTreeSet::new();
        for search_dir in search_dirs {
            let Ok(read_dir) = std::fs::read_dir(&search_dir) else {
                continue;
            };
            for entry in read_dir.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let Some(stem) = file_name.strip_suffix(".json") else {
                    continue;
                };
                let key = if let Some(known) = reverse.get(stem) {
                    known.clone()
                } else if stem.contains('.') {
                    stem.to_string()
                } else {
                    stem.replace('_', ".")
                };
                if valid_overlay_key(&key)
                    && self.load_overlay_entries(&self.locale, &key).is_some()
                {
                    discovered.insert(key);
                }
            }
        }
        discovered.into_iter().collect()
    }
}

fn read_overlay_entries(dir: &Path, locale: &str, key: &str) -> Option<Vec<CorpusEntry>> {
    let underscored = corpus_filename(key);
    let dotted = format!("{key}.json");
    let mut candidates = Vec::with_capacity(8);
    if valid_locale(locale) {
        candidates.push(dir.join(locale).join(&underscored));
        candidates.push(dir.join(locale).join(&dotted));
    }
    candidates.push(dir.join(&underscored));
    candidates.push(dir.join(&dotted));
    candidates.push(dir.join("data").join(&underscored));
    candidates.push(dir.join("data").join(&dotted));
    candidates.push(dir.join("shared").join(&underscored));
    candidates.push(dir.join("shared").join(&dotted));

    for path in candidates {
        if let Ok(raw) = std::fs::read(&path) {
            if let Ok(entries) = parse_overlay_entries(&raw) {
                if !entries.is_empty() {
                    return Some(entries);
                }
            }
        }
    }
    None
}

/// Sample from a JSON array using weighted selection on a `weight` field,
/// returning the value of the `name` field.
fn sample_weighted_name(arr: &[serde_json::Value], rng: &mut dyn rand::RngCore) -> Option<String> {
    if arr.is_empty() {
        return None;
    }
    let weights: Vec<f64> = arr
        .iter()
        .map(|v| effective_weight(v.get("weight").and_then(|w| w.as_f64())))
        .collect();
    let total: f64 = weights.iter().sum();
    if !total.is_finite() || total <= 0.0 {
        return None;
    }
    let mut roll = rng.gen_range(0.0..total);
    for (i, w) in weights.iter().enumerate() {
        roll -= w;
        if roll <= 0.0 {
            return arr[i]
                .get("name")
                .and_then(|v| v.as_str())
                .map(String::from);
        }
    }
    arr.last()
        .and_then(|v| v.get("name"))
        .and_then(|v| v.as_str())
        .map(String::from)
}

/// Sample from a JSON array weighted by a numeric field (e.g. `population`),
/// returning the value of the given `name_field`.
fn sample_weighted_by(
    arr: &[serde_json::Value],
    weight_field: &str,
    name_field: &str,
    rng: &mut dyn rand::RngCore,
) -> Option<String> {
    if arr.is_empty() {
        return None;
    }
    let weights: Vec<f64> = arr
        .iter()
        .map(|v| effective_weight(v.get(weight_field).and_then(|w| w.as_f64())))
        .collect();
    let total: f64 = weights.iter().sum();
    if !total.is_finite() || total <= 0.0 {
        return None;
    }
    let mut roll = rng.gen_range(0.0..total);
    for (i, w) in weights.iter().enumerate() {
        roll -= w;
        if roll <= 0.0 {
            return arr[i]
                .get(name_field)
                .and_then(|v| v.as_str())
                .map(String::from);
        }
    }
    arr.last()
        .and_then(|v| v.get(name_field))
        .and_then(|v| v.as_str())
        .map(String::from)
}

/// Sample uniformly from a JSON array, returning the value of the given field.
fn sample_uniform(
    arr: &[serde_json::Value],
    field: &str,
    rng: &mut dyn rand::RngCore,
) -> Option<String> {
    if arr.is_empty() {
        return None;
    }
    let idx = rng.gen_range(0..arr.len());
    arr[idx]
        .get(field)
        .and_then(|v| v.as_str())
        .map(String::from)
}

impl CorpusProvider for CorpusRegistry {
    fn sample(
        &self,
        semantic: &SemanticType,
        rng: &mut dyn rand::RngCore,
    ) -> Result<Value, DatjitError> {
        self.sample_for_locale(semantic, &self.locale, rng)
    }

    fn sample_for_locale(
        &self,
        semantic: &SemanticType,
        locale: &str,
        rng: &mut dyn rand::RngCore,
    ) -> Result<Value, DatjitError> {
        let locale = if locale.is_empty() {
            self.locale.as_str()
        } else {
            locale
        };
        let full = semantic.full_name();
        let val = match full.as_str() {
            // ── Person ──────────────────────────────────────────────
            "person.full" => {
                let first = self
                    .sample_first_name_from_corpus(locale, rng)
                    .unwrap_or_else(|| sample_first_name(rng).to_string());
                let last = self
                    .sample_last_name_from_corpus(locale, rng)
                    .unwrap_or_else(|| pick(embedded::LAST_NAMES, rng).to_string());
                Value::String(format!("{first} {last}"))
            }
            "person.first" => {
                if let Some(name) = self.sample_first_name_from_corpus(locale, rng) {
                    Value::String(name)
                } else {
                    Value::String(sample_first_name(rng).to_string())
                }
            }
            "person.last" => {
                if let Some(name) = self.sample_last_name_from_corpus(locale, rng) {
                    Value::String(name)
                } else {
                    Value::String(pick(embedded::LAST_NAMES, rng).to_string())
                }
            }
            "person.username" => {
                if let Some(handle) =
                    self.sample_overlay_any(locale, &["person.username", "person.usernames"], rng)
                {
                    Value::String(handle)
                } else {
                    let handle = pick(embedded::PERSON_USERNAMES, rng);
                    let num = rng.gen_range(1..999);
                    Value::String(format!("{handle}{num}"))
                }
            }
            "person.prefix" => Value::String(
                self.sample_overlay_any(locale, &["person.prefix", "person.prefixes"], rng)
                    .unwrap_or_else(|| pick(embedded::PERSON_PREFIXES, rng).to_string()),
            ),
            "person.suffix" => Value::String(
                self.sample_overlay_any(locale, &["person.suffix", "person.suffixes"], rng)
                    .unwrap_or_else(|| pick(embedded::PERSON_SUFFIXES, rng).to_string()),
            ),
            "person.gender" => Value::String(pick(embedded::GENDERS, rng).to_string()),
            "person.dob" => {
                let year = rng.gen_range(1950..=2005);
                let month = rng.gen_range(1..=12);
                let day = rng.gen_range(1..=28);
                Value::Date(format!("{year:04}-{month:02}-{day:02}"))
            }
            "person.age" => Value::Int(rng.gen_range(18..=85)),
            "person.bio" => Value::String(
                self.sample_overlay_any(locale, &["person.bio", "person.bios"], rng)
                    .unwrap_or_else(|| pick(embedded::PERSON_BIOS, rng).to_string()),
            ),
            "person.avatar" => {
                let n = rng.gen_range(1..10000);
                Value::String(format!("https://i.pravatar.cc/150?u={n}"))
            }
            "person.ssn" => {
                let a = rng.gen_range(100..999);
                let b = rng.gen_range(10..99);
                let c = rng.gen_range(1000..9999);
                Value::String(format!("{a}-{b}-{c}"))
            }

            // ── Email ───────────────────────────────────────────────
            "email" => {
                let first = self
                    .sample_first_name_from_corpus(locale, rng)
                    .unwrap_or_else(|| sample_first_name(rng).to_string())
                    .to_lowercase();
                let last = self
                    .sample_last_name_from_corpus(locale, rng)
                    .unwrap_or_else(|| pick(embedded::LAST_NAMES, rng).to_string())
                    .to_lowercase();
                let domain = self
                    .sample_overlay_any(locale, &["email_domains", "email.domains"], rng)
                    .unwrap_or_else(|| pick_email_domain(rng).to_string());
                Value::String(format!("{first}.{last}@{domain}"))
            }

            // ── Phone ───────────────────────────────────────────────
            "phone" => {
                let area = self
                    .sample_overlay_any(locale, &["phone_area_codes", "phone.area_codes"], rng)
                    .unwrap_or_else(|| pick(embedded::PHONE_AREA_CODES, rng).to_string());
                let ex = pick_phone_exchange(rng);
                let num = rng.gen_range(1000..9999);
                Value::String(format!("+1-{area}-{ex}-{num}"))
            }
            "phone.mobile" | "phone.landline" => {
                let area = self
                    .sample_overlay_any(locale, &["phone_area_codes", "phone.area_codes"], rng)
                    .unwrap_or_else(|| pick(embedded::PHONE_AREA_CODES, rng).to_string());
                let ex = pick_phone_exchange(rng);
                let num = rng.gen_range(1000..9999);
                Value::String(format!("({area}) {ex}-{num}"))
            }

            // ── URL ─────────────────────────────────────────────────
            "url" => {
                let word = pick(embedded::WORDS, rng);
                let slug = gen_slug(rng);
                Value::String(format!("https://{word}.example.com/{slug}"))
            }
            "url.image" => {
                let n = rng.gen_range(1..10000);
                Value::String(format!("https://picsum.photos/seed/{n}/800/600"))
            }
            "url.avatar" => {
                let n = rng.gen_range(1..10000);
                Value::String(format!("https://i.pravatar.cc/150?u={n}"))
            }

            // ── IP & MAC ────────────────────────────────────────────
            "ipv4" => {
                let a = rng.gen_range(1..255);
                let b = rng.gen_range(0..255);
                let c = rng.gen_range(0..255);
                let d = rng.gen_range(1..255);
                Value::String(format!("{a}.{b}.{c}.{d}"))
            }
            "ipv6" => {
                let groups: Vec<String> = (0..8)
                    .map(|_| format!("{:04x}", rng.gen_range(0..=0xFFFFu32)))
                    .collect();
                Value::String(groups.join(":"))
            }
            "mac" => {
                let octets: Vec<String> = (0..6)
                    .map(|_| format!("{:02X}", rng.gen_range(0..=0xFFu32)))
                    .collect();
                Value::String(octets.join(":"))
            }

            // ── Address ─────────────────────────────────────────────
            "address.full" => {
                let (city, state, zip, _) = pick_city(rng);
                let num = rng.gen_range(100..9999);
                let street = pick(embedded::STREET_NAMES, rng);
                let suffix = pick(embedded::STREET_SUFFIXES, rng);
                Value::String(format!("{num} {street} {suffix}, {city}, {state} {zip}"))
            }
            "address.street" => {
                if let Some(street) =
                    self.sample_overlay_any(locale, &["address.street", "address.streets"], rng)
                {
                    Value::String(street)
                } else {
                    let num = rng.gen_range(100..9999);
                    let street = pick(embedded::STREET_NAMES, rng);
                    let suffix = pick(embedded::STREET_SUFFIXES, rng);
                    Value::String(format!("{num} {street} {suffix}"))
                }
            }
            "address.city" => {
                if let Some(city) =
                    self.sample_overlay_any(locale, &["address.city", "address.cities"], rng)
                {
                    Value::String(city)
                } else if let Some(arr) = self.raw_cache.get("en-US/cities.json") {
                    if let Some(name) = sample_weighted_by(&arr, "population", "name", rng) {
                        Value::String(name)
                    } else {
                        let (city, _, _, _) = pick_city(rng);
                        Value::String(city.to_string())
                    }
                } else {
                    let (city, _, _, _) = pick_city(rng);
                    Value::String(city.to_string())
                }
            }
            "address.state" => {
                if let Some(state) =
                    self.sample_overlay_any(locale, &["address.state", "address.states"], rng)
                {
                    Value::String(state)
                } else if let Some(arr) = self.raw_cache.get("shared/admin1.json") {
                    let us_states: Vec<&serde_json::Value> = arr
                        .iter()
                        .filter(|v| v.get("country").and_then(|c| c.as_str()) == Some("US"))
                        .collect();
                    if !us_states.is_empty() {
                        let entry = us_states[rng.gen_range(0..us_states.len())];
                        if let Some(name) = entry.get("name").and_then(|v| v.as_str()) {
                            Value::String(name.to_string())
                        } else {
                            let (_, state, _, _) = pick_city(rng);
                            Value::String(state.to_string())
                        }
                    } else {
                        let (_, state, _, _) = pick_city(rng);
                        Value::String(state.to_string())
                    }
                } else {
                    let (_, state, _, _) = pick_city(rng);
                    Value::String(state.to_string())
                }
            }
            "address.zip" => {
                if let Some(zip) =
                    self.sample_overlay_any(locale, &["address.zip", "address.zip_prefixes"], rng)
                {
                    Value::String(zip)
                } else if let Some(arr) = self.raw_cache.get("en-US/postal_codes.json") {
                    if let Some(zip) = sample_uniform(&arr, "zip", rng) {
                        Value::String(zip)
                    } else {
                        let (_, _, zip, _) = pick_city(rng);
                        Value::String(zip.to_string())
                    }
                } else {
                    let (_, _, zip, _) = pick_city(rng);
                    Value::String(zip.to_string())
                }
            }
            "address.country" => {
                if let Some(name) =
                    self.sample_overlay_any(locale, &["address.country", "address.countries"], rng)
                {
                    Value::String(name)
                } else if let Some(arr) = self.raw_cache.get("shared/countries.json") {
                    if let Some(name) = sample_uniform(&arr, "name", rng) {
                        Value::String(name)
                    } else {
                        Value::String(pick(embedded::COUNTRIES, rng).to_string())
                    }
                } else {
                    Value::String(pick(embedded::COUNTRIES, rng).to_string())
                }
            }

            // ── Geo ─────────────────────────────────────────────────
            "geo.lat" => {
                let lat = rng.gen_range(-90.0_f64..=90.0);
                Value::Float((lat * 1_000_000.0).round() / 1_000_000.0)
            }
            "geo.lng" => {
                let lng = rng.gen_range(-180.0_f64..=180.0);
                Value::Float((lng * 1_000_000.0).round() / 1_000_000.0)
            }
            "geo.point" => {
                let lat = rng.gen_range(-90.0_f64..=90.0);
                let lng = rng.gen_range(-180.0_f64..=180.0);
                let lat_r = (lat * 1_000_000.0).round() / 1_000_000.0;
                let lng_r = (lng * 1_000_000.0).round() / 1_000_000.0;
                Value::Tuple(vec![Value::Float(lat_r), Value::Float(lng_r)])
            }

            // ── Timezone ────────────────────────────────────────────
            "timezone" => {
                if let Some(tz) = self.sample_overlay_any(locale, &["timezone", "timezones"], rng) {
                    Value::String(tz)
                } else if let Some(arr) = self.raw_cache.get("shared/timezones.json") {
                    if let Some(tz) = sample_uniform(&arr, "timezone", rng) {
                        Value::String(tz)
                    } else {
                        let (_, _, _, tz) = pick_city(rng);
                        Value::String(tz.to_string())
                    }
                } else {
                    let (_, _, _, tz) = pick_city(rng);
                    Value::String(tz.to_string())
                }
            }

            // ── Currency ────────────────────────────────────────────
            "currency.usd" | "currency.eur" => {
                let cents = rng.gen_range(1..=999999);
                Value::Float(cents as f64 / 100.0)
            }

            // ── Credit Card ─────────────────────────────────────────
            "credit_card" => Value::String(gen_credit_card(rng)),
            "credit_card.type" => {
                let (name, _) = embedded::CREDIT_CARD_TYPES
                    [rng.gen_range(0..embedded::CREDIT_CARD_TYPES.len())];
                Value::String(name.to_string())
            }

            // ── IBAN ────────────────────────────────────────────────
            "iban" => {
                let bank: String = (0..4).map(|_| rng.gen_range(b'A'..=b'Z') as char).collect();
                let account: String = (0..14)
                    .map(|_| rng.gen_range(b'0'..=b'9') as char)
                    .collect();
                let check = rng.gen_range(10..99);
                Value::String(format!("GB{check}{bank}{account}"))
            }

            // ── SWIFT ───────────────────────────────────────────────
            "swift" => {
                let bank: String = (0..4).map(|_| rng.gen_range(b'A'..=b'Z') as char).collect();
                let country: String = (0..2).map(|_| rng.gen_range(b'A'..=b'Z') as char).collect();
                let location: String = (0..2).map(|_| rng.gen_range(b'0'..=b'9') as char).collect();
                Value::String(format!("{bank}{country}{location}"))
            }

            // ── Text ────────────────────────────────────────────────
            "text.word" => Value::String(
                self.sample_overlay_any(locale, &["text.word", "text.words"], rng)
                    .unwrap_or_else(|| pick(embedded::WORDS, rng).to_string()),
            ),
            "text.sentence" | "text.sentences" => Value::String(
                self.sample_overlay_any(locale, &["text.sentences", "text.sentence"], rng)
                    .unwrap_or_else(|| pick(embedded::TEXT_SENTENCES, rng).to_string()),
            ),
            "text.paragraph" => Value::String(
                self.sample_overlay_any(locale, &["text.paragraphs", "text.paragraph"], rng)
                    .unwrap_or_else(|| pick(embedded::TEXT_PARAGRAPHS, rng).to_string()),
            ),
            "text.paragraphs" => {
                let count = semantic
                    .params
                    .first()
                    .and_then(|p| p.parse::<usize>().ok())
                    .unwrap_or(3);
                let paragraphs: Vec<String> = (0..count)
                    .map(|_| {
                        self.sample_overlay_any(locale, &["text.paragraphs", "text.paragraph"], rng)
                            .unwrap_or_else(|| pick(embedded::TEXT_PARAGRAPHS, rng).to_string())
                    })
                    .collect();
                Value::String(paragraphs.join("\n\n"))
            }
            "text.slug" => Value::String(gen_slug(rng)),
            "text.markdown" => {
                let heading_word = pick(embedded::WORDS, rng);
                let heading = format!(
                    "# {}{}",
                    heading_word[..1].to_uppercase(),
                    &heading_word[1..]
                );
                let body = pick(embedded::TEXT_PARAGRAPHS, rng);
                Value::String(format!("{heading}\n\n{body}"))
            }
            "text.html" => {
                let body = pick(embedded::TEXT_PARAGRAPHS, rng);
                Value::String(format!("<p>{body}</p>"))
            }
            "text.lorem" => {
                let count = semantic
                    .params
                    .first()
                    .and_then(|p| p.parse::<usize>().ok())
                    .unwrap_or(20);
                let words: Vec<&str> = (0..count)
                    .map(|_| pick(embedded::LOREM_WORDS, rng))
                    .collect();
                let mut text = words.join(" ");
                if let Some(first) = text.get_mut(..1) {
                    first.make_ascii_uppercase();
                }
                text.push('.');
                Value::String(text)
            }

            // ── Product ─────────────────────────────────────────────
            "product.title" => {
                if let Some(title) =
                    self.sample_overlay_any(locale, &["product.title", "product.titles"], rng)
                {
                    Value::String(title)
                } else {
                    let adj = pick(embedded::PRODUCT_ADJECTIVES, rng);
                    let mat = pick(embedded::PRODUCT_MATERIALS, rng);
                    let noun = pick(embedded::PRODUCT_NOUNS, rng);
                    Value::String(format!("{adj} {mat} {noun}"))
                }
            }
            "product.description" => Value::String(
                self.sample_overlay_any(
                    locale,
                    &["product.description", "product.descriptions"],
                    rng,
                )
                .unwrap_or_else(|| pick(embedded::PRODUCT_DESCRIPTIONS, rng).to_string()),
            ),
            "product.sku" => Value::String(gen_sku(rng)),

            // ── Company ─────────────────────────────────────────────
            "company.name" => {
                if let Some(name) =
                    self.sample_overlay_any(locale, &["company.name", "company.names"], rng)
                {
                    Value::String(name)
                } else if let Some(arr) = self.raw_cache.get("shared/companies.json") {
                    if let Some(name) = sample_uniform(&arr, "name", rng) {
                        Value::String(name)
                    } else {
                        let prefix = pick(embedded::COMPANY_PREFIXES, rng);
                        let core = pick(embedded::COMPANY_CORES, rng);
                        let suffix = pick(embedded::COMPANY_SUFFIXES, rng);
                        Value::String(format!("{prefix} {core} {suffix}"))
                    }
                } else {
                    let prefix = pick(embedded::COMPANY_PREFIXES, rng);
                    let core = pick(embedded::COMPANY_CORES, rng);
                    let suffix = pick(embedded::COMPANY_SUFFIXES, rng);
                    Value::String(format!("{prefix} {core} {suffix}"))
                }
            }
            "company.industry" => {
                if let Some(industry) = self.sample_overlay_any(
                    locale,
                    &["company.industry", "company.industries"],
                    rng,
                ) {
                    Value::String(industry)
                } else if let Some(arr) = self.raw_cache.get("shared/companies.json") {
                    // Filter to entries with a non-empty industry field
                    let with_industry: Vec<&serde_json::Value> = arr
                        .iter()
                        .filter(|v| {
                            v.get("industry")
                                .and_then(|i| i.as_str())
                                .map(|s| !s.is_empty())
                                .unwrap_or(false)
                        })
                        .collect();
                    if !with_industry.is_empty() {
                        let idx = rng.gen_range(0..with_industry.len());
                        let industry = with_industry[idx]
                            .get("industry")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        if !industry.is_empty() {
                            Value::String(industry)
                        } else {
                            Value::String(pick(embedded::INDUSTRIES, rng).to_string())
                        }
                    } else {
                        Value::String(pick(embedded::INDUSTRIES, rng).to_string())
                    }
                } else {
                    Value::String(pick(embedded::INDUSTRIES, rng).to_string())
                }
            }
            "company.catch_phrase" => {
                if let Some(phrase) = self.sample_overlay_any(
                    locale,
                    &["company.catch_phrase", "company.catch_phrases"],
                    rng,
                ) {
                    Value::String(phrase)
                } else {
                    let verb = pick(embedded::CATCH_PHRASE_VERBS, rng);
                    let adj = pick(embedded::CATCH_PHRASE_ADJECTIVES, rng);
                    let noun = pick(embedded::CATCH_PHRASE_NOUNS, rng);
                    Value::String(format!("{verb} {adj} {noun}."))
                }
            }

            // ── Job ─────────────────────────────────────────────────
            "job.title" => {
                if let Some(title) =
                    self.sample_overlay_any(locale, &["job.title", "job.titles"], rng)
                {
                    Value::String(title)
                } else if let Some(arr) = self.raw_cache.get("shared/job_titles.json") {
                    if let Some(title) = sample_uniform(&arr, "title", rng) {
                        Value::String(title)
                    } else {
                        let (title, _) =
                            embedded::JOB_TITLES[rng.gen_range(0..embedded::JOB_TITLES.len())];
                        Value::String(title.to_string())
                    }
                } else {
                    let (title, _) =
                        embedded::JOB_TITLES[rng.gen_range(0..embedded::JOB_TITLES.len())];
                    Value::String(title.to_string())
                }
            }
            "job.department" => {
                if let Some(dept) =
                    self.sample_overlay_any(locale, &["job.department", "job.departments"], rng)
                {
                    Value::String(dept)
                } else {
                    // External corpus has SOC codes, not departments — use embedded fallback
                    let (_, dept) =
                        embedded::JOB_TITLES[rng.gen_range(0..embedded::JOB_TITLES.len())];
                    Value::String(dept.to_string())
                }
            }

            // ── Color ───────────────────────────────────────────────
            "color.name" => {
                if let Some(name) =
                    self.sample_overlay_any(locale, &["color.name", "color.names"], rng)
                {
                    Value::String(name)
                } else {
                    let (name, _) =
                        embedded::COLOR_NAMES[rng.gen_range(0..embedded::COLOR_NAMES.len())];
                    Value::String(name.to_string())
                }
            }
            "color.hex" => {
                let (_, hex) = embedded::COLOR_NAMES[rng.gen_range(0..embedded::COLOR_NAMES.len())];
                Value::String(hex.to_string())
            }
            "color.rgb" => {
                let r = rng.gen_range(0..=255);
                let g = rng.gen_range(0..=255);
                let b = rng.gen_range(0..=255);
                Value::String(format!("rgb({r}, {g}, {b})"))
            }

            // ── File ────────────────────────────────────────────────
            "file.name" => {
                let w1 = pick(embedded::WORDS, rng);
                let w2 = pick(embedded::WORDS, rng);
                let (ext, _) = embedded::FILE_TYPES[rng.gen_range(0..embedded::FILE_TYPES.len())];
                Value::String(format!("{w1}_{w2}.{ext}"))
            }
            "file.extension" => {
                if let Some(ext) =
                    self.sample_overlay_any(locale, &["file.extension", "file.extensions"], rng)
                {
                    Value::String(ext)
                } else {
                    let (ext, _) =
                        embedded::FILE_TYPES[rng.gen_range(0..embedded::FILE_TYPES.len())];
                    Value::String(format!(".{ext}"))
                }
            }
            "file.mime" => {
                if let Some(mime) =
                    self.sample_overlay_any(locale, &["file.mime", "mime.types"], rng)
                {
                    Value::String(mime)
                } else {
                    let (_, mime) =
                        embedded::FILE_TYPES[rng.gen_range(0..embedded::FILE_TYPES.len())];
                    Value::String(mime.to_string())
                }
            }

            // ── Identifiers ─────────────────────────────────────────
            "sku" => Value::String(gen_sku(rng)),
            "slug" => Value::String(gen_slug(rng)),
            "code" => {
                let letters: String = (0..3).map(|_| rng.gen_range(b'A'..=b'Z') as char).collect();
                let digits = rng.gen_range(100..999);
                Value::String(format!("{letters}{digits}"))
            }

            // ── Hashes ──────────────────────────────────────────────
            "hash.md5" => Value::String(gen_hex_string(32, rng)),
            "hash.sha256" => Value::String(gen_hex_string(64, rng)),

            // ── Accounting ─────────────────────────────────────────
            "accounting.country" => {
                let country = pick(embedded::ACCOUNTING_COUNTRIES, rng);
                Value::String(country.to_string())
            }
            "accounting.group" => {
                let country = semantic
                    .params
                    .first()
                    .map(|s| strip_quotes(s.as_str()))
                    .unwrap_or_else(|| pick(embedded::ACCOUNTING_COUNTRIES, rng));
                if let Some(entry) = self.sample_accounting_plan(country, 1, rng) {
                    Value::String(entry.0.to_string())
                } else {
                    let entries: Vec<_> = embedded::ACCOUNTING_GROUPS
                        .iter()
                        .filter(|(c, _, _, _)| *c == country)
                        .collect();
                    if entries.is_empty() {
                        Value::String("1".into())
                    } else {
                        let e = entries[rng.gen_range(0..entries.len())];
                        Value::String(e.1.to_string())
                    }
                }
            }
            "accounting.group_name" => {
                let country = semantic
                    .params
                    .first()
                    .map(|s| strip_quotes(s.as_str()))
                    .unwrap_or_else(|| pick(embedded::ACCOUNTING_COUNTRIES, rng));
                if let Some(entry) = self.sample_accounting_plan(country, 1, rng) {
                    Value::String(entry.1.to_string())
                } else {
                    let entries: Vec<_> = embedded::ACCOUNTING_GROUPS
                        .iter()
                        .filter(|(c, _, _, _)| *c == country)
                        .collect();
                    if entries.is_empty() {
                        Value::String("Capital Accounts".into())
                    } else {
                        let e = entries[rng.gen_range(0..entries.len())];
                        Value::String(e.2.to_string())
                    }
                }
            }
            "accounting.group_name_en" => {
                let country = semantic
                    .params
                    .first()
                    .map(|s| strip_quotes(s.as_str()))
                    .unwrap_or_else(|| pick(embedded::ACCOUNTING_COUNTRIES, rng));
                if let Some(entry) = self.sample_accounting_plan(country, 1, rng) {
                    Value::String(entry.2.to_string())
                } else {
                    let entries: Vec<_> = embedded::ACCOUNTING_GROUPS
                        .iter()
                        .filter(|(c, _, _, _)| *c == country)
                        .collect();
                    if entries.is_empty() {
                        Value::String("Capital Accounts".into())
                    } else {
                        let e = entries[rng.gen_range(0..entries.len())];
                        Value::String(e.3.to_string())
                    }
                }
            }
            "accounting.subgroup" => {
                let country = semantic
                    .params
                    .first()
                    .map(|s| strip_quotes(s.as_str()))
                    .unwrap_or_else(|| pick(embedded::ACCOUNTING_COUNTRIES, rng));
                if let Some(entry) = self.sample_accounting_plan(country, 2, rng) {
                    Value::String(entry.0.to_string())
                } else {
                    let entries: Vec<_> = embedded::ACCOUNTING_SUBGROUPS
                        .iter()
                        .filter(|(c, _, _, _)| *c == country)
                        .collect();
                    if entries.is_empty() {
                        Value::String("10".into())
                    } else {
                        let e = entries[rng.gen_range(0..entries.len())];
                        Value::String(e.1.to_string())
                    }
                }
            }
            "accounting.subgroup_name" => {
                let country = semantic
                    .params
                    .first()
                    .map(|s| strip_quotes(s.as_str()))
                    .unwrap_or_else(|| pick(embedded::ACCOUNTING_COUNTRIES, rng));
                if let Some(entry) = self.sample_accounting_plan(country, 2, rng) {
                    Value::String(entry.1.to_string())
                } else {
                    let entries: Vec<_> = embedded::ACCOUNTING_SUBGROUPS
                        .iter()
                        .filter(|(c, _, _, _)| *c == country)
                        .collect();
                    if entries.is_empty() {
                        Value::String("Capital".into())
                    } else {
                        let e = entries[rng.gen_range(0..entries.len())];
                        Value::String(e.2.to_string())
                    }
                }
            }
            "accounting.subgroup_name_en" => {
                let country = semantic
                    .params
                    .first()
                    .map(|s| strip_quotes(s.as_str()))
                    .unwrap_or_else(|| pick(embedded::ACCOUNTING_COUNTRIES, rng));
                if let Some(entry) = self.sample_accounting_plan(country, 2, rng) {
                    Value::String(entry.2.to_string())
                } else {
                    let entries: Vec<_> = embedded::ACCOUNTING_SUBGROUPS
                        .iter()
                        .filter(|(c, _, _, _)| *c == country)
                        .collect();
                    if entries.is_empty() {
                        Value::String("Capital".into())
                    } else {
                        let e = entries[rng.gen_range(0..entries.len())];
                        Value::String(e.3.to_string())
                    }
                }
            }

            "accounting.account" => {
                let country = semantic
                    .params
                    .first()
                    .map(|s| strip_quotes(s.as_str()))
                    .unwrap_or_else(|| pick(embedded::ACCOUNTING_COUNTRIES, rng));
                // Try external corpus level 3, then 4, then embedded
                if let Some(entry) = self
                    .sample_accounting_plan(country, 3, rng)
                    .or_else(|| self.sample_accounting_plan(country, 4, rng))
                {
                    Value::String(entry.0)
                } else {
                    let entries: Vec<_> = embedded::ACCOUNTING_ACCOUNTS
                        .iter()
                        .filter(|(c, _, _, _)| *c == country)
                        .collect();
                    if entries.is_empty() {
                        // Fall back to 4-digit
                        let entries4: Vec<_> = embedded::ACCOUNTING_ACCOUNTS_4
                            .iter()
                            .filter(|(c, _, _, _)| *c == country)
                            .collect();
                        if entries4.is_empty() {
                            Value::String("100".into())
                        } else {
                            let e = entries4[rng.gen_range(0..entries4.len())];
                            Value::String(e.1.to_string())
                        }
                    } else {
                        let e = entries[rng.gen_range(0..entries.len())];
                        Value::String(e.1.to_string())
                    }
                }
            }
            "accounting.account_name" => {
                let country = semantic
                    .params
                    .first()
                    .map(|s| strip_quotes(s.as_str()))
                    .unwrap_or_else(|| pick(embedded::ACCOUNTING_COUNTRIES, rng));
                if let Some(entry) = self
                    .sample_accounting_plan(country, 3, rng)
                    .or_else(|| self.sample_accounting_plan(country, 4, rng))
                {
                    Value::String(entry.1)
                } else {
                    let entries: Vec<_> = embedded::ACCOUNTING_ACCOUNTS
                        .iter()
                        .filter(|(c, _, _, _)| *c == country)
                        .collect();
                    if entries.is_empty() {
                        let entries4: Vec<_> = embedded::ACCOUNTING_ACCOUNTS_4
                            .iter()
                            .filter(|(c, _, _, _)| *c == country)
                            .collect();
                        if entries4.is_empty() {
                            Value::String("Capital social".into())
                        } else {
                            let e = entries4[rng.gen_range(0..entries4.len())];
                            Value::String(e.2.to_string())
                        }
                    } else {
                        let e = entries[rng.gen_range(0..entries.len())];
                        Value::String(e.2.to_string())
                    }
                }
            }
            "accounting.account_name_en" => {
                let country = semantic
                    .params
                    .first()
                    .map(|s| strip_quotes(s.as_str()))
                    .unwrap_or_else(|| pick(embedded::ACCOUNTING_COUNTRIES, rng));
                if let Some(entry) = self
                    .sample_accounting_plan(country, 3, rng)
                    .or_else(|| self.sample_accounting_plan(country, 4, rng))
                {
                    Value::String(entry.2)
                } else {
                    let entries: Vec<_> = embedded::ACCOUNTING_ACCOUNTS
                        .iter()
                        .filter(|(c, _, _, _)| *c == country)
                        .collect();
                    if entries.is_empty() {
                        let entries4: Vec<_> = embedded::ACCOUNTING_ACCOUNTS_4
                            .iter()
                            .filter(|(c, _, _, _)| *c == country)
                            .collect();
                        if entries4.is_empty() {
                            Value::String("Share capital".into())
                        } else {
                            let e = entries4[rng.gen_range(0..entries4.len())];
                            Value::String(e.3.to_string())
                        }
                    } else {
                        let e = entries[rng.gen_range(0..entries.len())];
                        Value::String(e.3.to_string())
                    }
                }
            }
            "accounting.account_full" => {
                let country = semantic
                    .params
                    .first()
                    .map(|s| strip_quotes(s.as_str()))
                    .unwrap_or_else(|| pick(embedded::ACCOUNTING_COUNTRIES, rng));
                // Pick the deepest available level: 5 → 4 → 3
                if let Some(entry) = self
                    .sample_accounting_plan(country, 5, rng)
                    .or_else(|| self.sample_accounting_plan(country, 4, rng))
                    .or_else(|| self.sample_accounting_plan(country, 3, rng))
                {
                    Value::String(entry.0)
                } else {
                    // Try embedded: 5 → 4 → 3
                    let e5: Vec<_> = embedded::ACCOUNTING_ACCOUNTS_5
                        .iter()
                        .filter(|(c, _, _, _)| *c == country)
                        .collect();
                    if !e5.is_empty() {
                        let e = e5[rng.gen_range(0..e5.len())];
                        Value::String(e.1.to_string())
                    } else {
                        let e4: Vec<_> = embedded::ACCOUNTING_ACCOUNTS_4
                            .iter()
                            .filter(|(c, _, _, _)| *c == country)
                            .collect();
                        if !e4.is_empty() {
                            let e = e4[rng.gen_range(0..e4.len())];
                            Value::String(e.1.to_string())
                        } else {
                            let e3: Vec<_> = embedded::ACCOUNTING_ACCOUNTS
                                .iter()
                                .filter(|(c, _, _, _)| *c == country)
                                .collect();
                            if e3.is_empty() {
                                Value::String("1000".into())
                            } else {
                                let e = e3[rng.gen_range(0..e3.len())];
                                Value::String(e.1.to_string())
                            }
                        }
                    }
                }
            }
            "accounting.account_full_name" => {
                let country = semantic
                    .params
                    .first()
                    .map(|s| strip_quotes(s.as_str()))
                    .unwrap_or_else(|| pick(embedded::ACCOUNTING_COUNTRIES, rng));
                if let Some(entry) = self
                    .sample_accounting_plan(country, 5, rng)
                    .or_else(|| self.sample_accounting_plan(country, 4, rng))
                    .or_else(|| self.sample_accounting_plan(country, 3, rng))
                {
                    Value::String(entry.1)
                } else {
                    let e5: Vec<_> = embedded::ACCOUNTING_ACCOUNTS_5
                        .iter()
                        .filter(|(c, _, _, _)| *c == country)
                        .collect();
                    if !e5.is_empty() {
                        let e = e5[rng.gen_range(0..e5.len())];
                        Value::String(e.2.to_string())
                    } else {
                        let e4: Vec<_> = embedded::ACCOUNTING_ACCOUNTS_4
                            .iter()
                            .filter(|(c, _, _, _)| *c == country)
                            .collect();
                        if !e4.is_empty() {
                            let e = e4[rng.gen_range(0..e4.len())];
                            Value::String(e.2.to_string())
                        } else {
                            let e3: Vec<_> = embedded::ACCOUNTING_ACCOUNTS
                                .iter()
                                .filter(|(c, _, _, _)| *c == country)
                                .collect();
                            if e3.is_empty() {
                                Value::String("Capital social".into())
                            } else {
                                let e = e3[rng.gen_range(0..e3.len())];
                                Value::String(e.2.to_string())
                            }
                        }
                    }
                }
            }

            // ── ERP domain types (Odoo corpus) ──────────────────────
            "erp.payment_term" => {
                if let Some(arr) = self.raw_cache.get("shared/erp_payment_terms.json") {
                    if let Some(name) = sample_uniform(&arr, "name", rng) {
                        Value::String(name)
                    } else {
                        Value::String("Net 30".into())
                    }
                } else {
                    Value::String(pick(embedded::ERP_PAYMENT_TERMS, rng).to_string())
                }
            }
            "erp.incoterm" => {
                if let Some(arr) = self.raw_cache.get("shared/erp_incoterms.json") {
                    if let Some(code) = sample_uniform(&arr, "code", rng) {
                        Value::String(code)
                    } else {
                        Value::String("FOB".into())
                    }
                } else {
                    Value::String(pick(embedded::ERP_INCOTERMS, rng).to_string())
                }
            }
            "erp.uom" => {
                if let Some(arr) = self.raw_cache.get("shared/erp_uom.json") {
                    if let Some(name) = sample_uniform(&arr, "name", rng) {
                        Value::String(name)
                    } else {
                        Value::String("Unit(s)".into())
                    }
                } else {
                    Value::String(pick(embedded::ERP_UOM, rng).to_string())
                }
            }
            "erp.tax_rate" => {
                if let Some(arr) = self.raw_cache.get("shared/erp_tax_rates.json") {
                    if let Some(name) = sample_uniform(&arr, "name", rng) {
                        Value::String(name)
                    } else {
                        Value::String("VAT 21%".into())
                    }
                } else {
                    Value::String(pick(embedded::ERP_TAX_RATES, rng).to_string())
                }
            }
            "erp.account_type" => {
                if let Some(arr) = self.raw_cache.get("shared/erp_account_types.json") {
                    if let Some(name) = sample_uniform(&arr, "name", rng) {
                        Value::String(name)
                    } else {
                        Value::String("Asset Receivable".into())
                    }
                } else {
                    Value::String(pick(embedded::ERP_ACCOUNT_TYPES, rng).to_string())
                }
            }

            // ── Ecommerce ──────────────────────────────────────────
            "ecommerce.order_status" => {
                Value::String(pick(embedded::ORDER_STATUSES, rng).to_string())
            }
            "ecommerce.payment_method" => {
                Value::String(pick(embedded::PAYMENT_METHODS, rng).to_string())
            }
            "ecommerce.shipping_carrier" => {
                let idx = rng.gen_range(0..embedded::SHIPPING_CARRIERS.len());
                let (name, _) = embedded::SHIPPING_CARRIERS[idx];
                Value::String(name.to_string())
            }
            "ecommerce.tracking_number" => {
                let idx = rng.gen_range(0..embedded::SHIPPING_CARRIERS.len());
                let (_, prefix) = embedded::SHIPPING_CARRIERS[idx];
                Value::String(format!(
                    "{}{:012}",
                    prefix,
                    rng.gen_range(100_000_000_000u64..999_999_999_999u64)
                ))
            }
            "ecommerce.return_reason" => {
                Value::String(pick(embedded::RETURN_REASONS, rng).to_string())
            }
            "ecommerce.discount_type" => {
                Value::String(pick(embedded::DISCOUNT_TYPES, rng).to_string())
            }
            "ecommerce.fulfillment_status" => {
                Value::String(pick(embedded::FULFILLMENT_STATUSES, rng).to_string())
            }
            "ecommerce.department" => {
                if let Some(arr) = self.raw_cache.get("shared/instacart_departments.json") {
                    if let Some(name) = sample_uniform(&arr, "name", rng) {
                        Value::String(name)
                    } else {
                        Value::String(pick(embedded::ECOMMERCE_DEPARTMENTS, rng).to_string())
                    }
                } else {
                    Value::String(pick(embedded::ECOMMERCE_DEPARTMENTS, rng).to_string())
                }
            }
            "ecommerce.aisle" => {
                if let Some(arr) = self.raw_cache.get("shared/instacart_aisles.json") {
                    if let Some(name) = sample_uniform(&arr, "name", rng) {
                        Value::String(name)
                    } else {
                        Value::String(pick(embedded::ECOMMERCE_AISLES, rng).to_string())
                    }
                } else {
                    Value::String(pick(embedded::ECOMMERCE_AISLES, rng).to_string())
                }
            }
            "ecommerce.product_category" => {
                if let Some(arr) = self.raw_cache.get("shared/instacart_products.json") {
                    if let Some(dept) = sample_uniform(&arr, "department", rng) {
                        Value::String(dept)
                    } else {
                        Value::String("General Merchandise".into())
                    }
                } else {
                    Value::String(pick(embedded::ECOMMERCE_DEPARTMENTS, rng).to_string())
                }
            }

            // ── Taxonomy ─────────────────────────────────────────────
            "taxonomy.naics_code" => {
                if let Some(arr) = self.raw_cache.get("shared/naics_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "code", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::NAICS_CODES[rng.gen_range(0..embedded::NAICS_CODES.len())]
                                .0
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::NAICS_CODES[rng.gen_range(0..embedded::NAICS_CODES.len())]
                            .0
                            .into(),
                    )
                }
            }
            "taxonomy.naics_description" => {
                if let Some(arr) = self.raw_cache.get("shared/naics_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "description", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::NAICS_CODES[rng.gen_range(0..embedded::NAICS_CODES.len())]
                                .1
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::NAICS_CODES[rng.gen_range(0..embedded::NAICS_CODES.len())]
                            .1
                            .into(),
                    )
                }
            }
            "taxonomy.isic_code" => {
                if let Some(arr) = self.raw_cache.get("shared/isic_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "code", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::ISIC_CODES[rng.gen_range(0..embedded::ISIC_CODES.len())]
                                .0
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::ISIC_CODES[rng.gen_range(0..embedded::ISIC_CODES.len())]
                            .0
                            .into(),
                    )
                }
            }
            "taxonomy.isic_description" => {
                if let Some(arr) = self.raw_cache.get("shared/isic_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "description", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::ISIC_CODES[rng.gen_range(0..embedded::ISIC_CODES.len())]
                                .1
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::ISIC_CODES[rng.gen_range(0..embedded::ISIC_CODES.len())]
                            .1
                            .into(),
                    )
                }
            }
            "taxonomy.sic_code" => {
                if let Some(arr) = self.raw_cache.get("shared/sic_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "code", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::SIC_CODES[rng.gen_range(0..embedded::SIC_CODES.len())]
                                .0
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::SIC_CODES[rng.gen_range(0..embedded::SIC_CODES.len())]
                            .0
                            .into(),
                    )
                }
            }
            "taxonomy.sic_description" => {
                if let Some(arr) = self.raw_cache.get("shared/sic_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "description", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::SIC_CODES[rng.gen_range(0..embedded::SIC_CODES.len())]
                                .1
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::SIC_CODES[rng.gen_range(0..embedded::SIC_CODES.len())]
                            .1
                            .into(),
                    )
                }
            }
            "taxonomy.unspsc_code" => {
                if let Some(arr) = self.raw_cache.get("shared/unspsc_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "code", rng) {
                        Value::String(val)
                    } else {
                        Value::String("54000000".into())
                    }
                } else {
                    Value::String("54000000".into())
                }
            }
            "taxonomy.unspsc_description" => {
                if let Some(arr) = self.raw_cache.get("shared/unspsc_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "description", rng) {
                        Value::String(val)
                    } else {
                        Value::String("Timepieces and Jewelry and Gemstone Products".into())
                    }
                } else {
                    Value::String("Timepieces and Jewelry and Gemstone Products".into())
                }
            }
            "taxonomy.hs_code" => {
                if let Some(arr) = self.raw_cache.get("shared/hs_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "code", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::HS_CODES[rng.gen_range(0..embedded::HS_CODES.len())]
                                .0
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::HS_CODES[rng.gen_range(0..embedded::HS_CODES.len())]
                            .0
                            .into(),
                    )
                }
            }
            "taxonomy.hs_description" => {
                if let Some(arr) = self.raw_cache.get("shared/hs_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "description", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::HS_CODES[rng.gen_range(0..embedded::HS_CODES.len())]
                                .1
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::HS_CODES[rng.gen_range(0..embedded::HS_CODES.len())]
                            .1
                            .into(),
                    )
                }
            }
            "taxonomy.mcc_code" => {
                if let Some(arr) = self.raw_cache.get("shared/mcc_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "code", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::MCC_CODES[rng.gen_range(0..embedded::MCC_CODES.len())]
                                .0
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::MCC_CODES[rng.gen_range(0..embedded::MCC_CODES.len())]
                            .0
                            .into(),
                    )
                }
            }
            "taxonomy.mcc_description" => {
                if let Some(arr) = self.raw_cache.get("shared/mcc_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "description", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::MCC_CODES[rng.gen_range(0..embedded::MCC_CODES.len())]
                                .1
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::MCC_CODES[rng.gen_range(0..embedded::MCC_CODES.len())]
                            .1
                            .into(),
                    )
                }
            }
            "taxonomy.cip_code" => {
                if let Some(arr) = self.raw_cache.get("shared/cip_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "code", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::CIP_CODES[rng.gen_range(0..embedded::CIP_CODES.len())]
                                .0
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::CIP_CODES[rng.gen_range(0..embedded::CIP_CODES.len())]
                            .0
                            .into(),
                    )
                }
            }
            "taxonomy.cip_description" => {
                if let Some(arr) = self.raw_cache.get("shared/cip_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "title", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::CIP_CODES[rng.gen_range(0..embedded::CIP_CODES.len())]
                                .1
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::CIP_CODES[rng.gen_range(0..embedded::CIP_CODES.len())]
                            .1
                            .into(),
                    )
                }
            }
            "taxonomy.isced_code" => {
                if let Some(arr) = self.raw_cache.get("shared/isced_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "code", rng) {
                        Value::String(val)
                    } else {
                        Value::String("6".into())
                    }
                } else {
                    Value::String("6".into())
                }
            }
            "taxonomy.isced_description" => {
                if let Some(arr) = self.raw_cache.get("shared/isced_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "description", rng) {
                        Value::String(val)
                    } else {
                        Value::String("Bachelor's or equivalent level".into())
                    }
                } else {
                    Value::String("Bachelor's or equivalent level".into())
                }
            }
            "taxonomy.elf_code" => {
                if let Some(arr) = self.raw_cache.get("shared/elf_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "code", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::ELF_CODES[rng.gen_range(0..embedded::ELF_CODES.len())]
                                .0
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::ELF_CODES[rng.gen_range(0..embedded::ELF_CODES.len())]
                            .0
                            .into(),
                    )
                }
            }
            "taxonomy.elf_description" => {
                if let Some(arr) = self.raw_cache.get("shared/elf_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "name", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::ELF_CODES[rng.gen_range(0..embedded::ELF_CODES.len())]
                                .1
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::ELF_CODES[rng.gen_range(0..embedded::ELF_CODES.len())]
                            .1
                            .into(),
                    )
                }
            }
            "taxonomy.lei_code" => {
                if let Some(arr) = self.raw_cache.get("shared/lei_registry.json") {
                    if let Some(val) = sample_uniform(&arr, "lei", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::LEI_ENTRIES[rng.gen_range(0..embedded::LEI_ENTRIES.len())]
                                .0
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::LEI_ENTRIES[rng.gen_range(0..embedded::LEI_ENTRIES.len())]
                            .0
                            .into(),
                    )
                }
            }
            "taxonomy.lei_name" => {
                if let Some(arr) = self.raw_cache.get("shared/lei_registry.json") {
                    if let Some(val) = sample_uniform(&arr, "name", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::LEI_ENTRIES[rng.gen_range(0..embedded::LEI_ENTRIES.len())]
                                .1
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::LEI_ENTRIES[rng.gen_range(0..embedded::LEI_ENTRIES.len())]
                            .1
                            .into(),
                    )
                }
            }
            "taxonomy.cofog_code" => {
                if let Some(arr) = self.raw_cache.get("shared/cofog_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "code", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::COFOG_CODES[rng.gen_range(0..embedded::COFOG_CODES.len())]
                                .0
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::COFOG_CODES[rng.gen_range(0..embedded::COFOG_CODES.len())]
                            .0
                            .into(),
                    )
                }
            }
            "taxonomy.cofog_description" => {
                if let Some(arr) = self.raw_cache.get("shared/cofog_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "description", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::COFOG_CODES[rng.gen_range(0..embedded::COFOG_CODES.len())]
                                .1
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::COFOG_CODES[rng.gen_range(0..embedded::COFOG_CODES.len())]
                            .1
                            .into(),
                    )
                }
            }
            "taxonomy.cpv_code" => {
                if let Some(arr) = self.raw_cache.get("shared/cpv_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "code", rng) {
                        Value::String(val)
                    } else {
                        Value::String("72000000".into())
                    }
                } else {
                    Value::String("72000000".into())
                }
            }
            "taxonomy.cpv_description" => {
                if let Some(arr) = self.raw_cache.get("shared/cpv_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "description", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            "IT services: consulting, software development, Internet and support"
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        "IT services: consulting, software development, Internet and support"
                            .into(),
                    )
                }
            }
            "taxonomy.dewey_code" => {
                if let Some(arr) = self.raw_cache.get("shared/dewey_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "code", rng) {
                        Value::String(val)
                    } else {
                        Value::String("500".into())
                    }
                } else {
                    Value::String("500".into())
                }
            }
            "taxonomy.dewey_description" => {
                if let Some(arr) = self.raw_cache.get("shared/dewey_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "description", rng) {
                        Value::String(val)
                    } else {
                        Value::String("Science".into())
                    }
                } else {
                    Value::String("Science".into())
                }
            }
            "taxonomy.atc_code" => {
                if let Some(arr) = self.raw_cache.get("shared/atc_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "code", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::ATC_CODES[rng.gen_range(0..embedded::ATC_CODES.len())]
                                .0
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::ATC_CODES[rng.gen_range(0..embedded::ATC_CODES.len())]
                            .0
                            .into(),
                    )
                }
            }
            "taxonomy.atc_description" => {
                if let Some(arr) = self.raw_cache.get("shared/atc_codes.json") {
                    if let Some(val) = sample_uniform(&arr, "name", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::ATC_CODES[rng.gen_range(0..embedded::ATC_CODES.len())]
                                .1
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::ATC_CODES[rng.gen_range(0..embedded::ATC_CODES.len())]
                            .1
                            .into(),
                    )
                }
            }
            "taxonomy.mesh_code" => {
                if let Some(arr) = self.raw_cache.get("shared/mesh_terms.json") {
                    if let Some(val) = sample_uniform(&arr, "ui", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::MESH_TERMS[rng.gen_range(0..embedded::MESH_TERMS.len())]
                                .0
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::MESH_TERMS[rng.gen_range(0..embedded::MESH_TERMS.len())]
                            .0
                            .into(),
                    )
                }
            }
            "taxonomy.mesh_description" => {
                if let Some(arr) = self.raw_cache.get("shared/mesh_terms.json") {
                    if let Some(val) = sample_uniform(&arr, "name", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::MESH_TERMS[rng.gen_range(0..embedded::MESH_TERMS.len())]
                                .1
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::MESH_TERMS[rng.gen_range(0..embedded::MESH_TERMS.len())]
                            .1
                            .into(),
                    )
                }
            }
            "taxonomy.unm49_code" => {
                if let Some(arr) = self.raw_cache.get("shared/un_m49.json") {
                    if let Some(val) = sample_uniform(&arr, "code", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::UN_M49[rng.gen_range(0..embedded::UN_M49.len())]
                                .0
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::UN_M49[rng.gen_range(0..embedded::UN_M49.len())]
                            .0
                            .into(),
                    )
                }
            }
            "taxonomy.unm49_name" => {
                if let Some(arr) = self.raw_cache.get("shared/un_m49.json") {
                    if let Some(val) = sample_uniform(&arr, "name", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::UN_M49[rng.gen_range(0..embedded::UN_M49.len())]
                                .1
                                .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::UN_M49[rng.gen_range(0..embedded::UN_M49.len())]
                            .1
                            .into(),
                    )
                }
            }
            "taxonomy.iso3166_2_code" => {
                if let Some(arr) = self.raw_cache.get("shared/iso_3166_2.json") {
                    if let Some(val) = sample_uniform(&arr, "code", rng) {
                        Value::String(val)
                    } else {
                        Value::String("US-CA".into())
                    }
                } else {
                    Value::String("US-CA".into())
                }
            }
            "taxonomy.iso3166_2_name" => {
                if let Some(arr) = self.raw_cache.get("shared/iso_3166_2.json") {
                    if let Some(val) = sample_uniform(&arr, "name", rng) {
                        Value::String(val)
                    } else {
                        Value::String("California".into())
                    }
                } else {
                    Value::String("California".into())
                }
            }
            "taxonomy.swift_code" => {
                if let Some(arr) = self.raw_cache.get("shared/swift_bic.json") {
                    if let Some(val) = sample_uniform(&arr, "bic", rng) {
                        Value::String(val)
                    } else {
                        Value::String("CHASUS33".into())
                    }
                } else {
                    Value::String("CHASUS33".into())
                }
            }
            "taxonomy.swift_bank" => {
                if let Some(arr) = self.raw_cache.get("shared/swift_bic.json") {
                    if let Some(val) = sample_uniform(&arr, "bank_name", rng) {
                        Value::String(val)
                    } else {
                        Value::String("JPMorgan Chase".into())
                    }
                } else {
                    Value::String("JPMorgan Chase".into())
                }
            }
            "taxonomy.ncbi_code" => {
                if let Some(arr) = self.raw_cache.get("shared/ncbi_taxonomy.json") {
                    if let Some(val) = sample_uniform(&arr, "taxon_id", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::NCBI_TAXONOMY
                                [rng.gen_range(0..embedded::NCBI_TAXONOMY.len())]
                            .0
                            .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::NCBI_TAXONOMY[rng.gen_range(0..embedded::NCBI_TAXONOMY.len())]
                            .0
                            .into(),
                    )
                }
            }
            "taxonomy.ncbi_name" => {
                if let Some(arr) = self.raw_cache.get("shared/ncbi_taxonomy.json") {
                    if let Some(val) = sample_uniform(&arr, "scientific_name", rng) {
                        Value::String(val)
                    } else {
                        Value::String(
                            embedded::NCBI_TAXONOMY
                                [rng.gen_range(0..embedded::NCBI_TAXONOMY.len())]
                            .1
                            .into(),
                        )
                    }
                } else {
                    Value::String(
                        embedded::NCBI_TAXONOMY[rng.gen_range(0..embedded::NCBI_TAXONOMY.len())]
                            .1
                            .into(),
                    )
                }
            }
            "taxonomy.ipcc_code" => {
                if let Some(arr) = self.raw_cache.get("shared/ipcc_categories.json") {
                    if let Some(val) = sample_uniform(&arr, "code", rng) {
                        Value::String(val)
                    } else {
                        Value::String("1.A.3".into())
                    }
                } else {
                    Value::String("1.A.3".into())
                }
            }
            "taxonomy.ipcc_description" => {
                if let Some(arr) = self.raw_cache.get("shared/ipcc_categories.json") {
                    if let Some(val) = sample_uniform(&arr, "description", rng) {
                        Value::String(val)
                    } else {
                        Value::String("Transport".into())
                    }
                } else {
                    Value::String("Transport".into())
                }
            }

            _ => {
                if let Some(val) = self.sample_overlay_any(locale, &[full.as_str()], rng) {
                    Value::String(val)
                } else {
                    return Err(DatjitError::Corpus(format!(
                        "no corpus data for semantic type: {full}"
                    )));
                }
            }
        };
        Ok(val)
    }

    fn available_locales(&self) -> Vec<String> {
        let mut locales = BTreeSet::new();
        locales.insert("en-US".to_string());
        if valid_locale(&self.locale) {
            locales.insert(self.locale.clone());
        }
        locales.into_iter().collect()
    }

    fn set_locale(&mut self, locale: &str) -> Result<(), DatjitError> {
        if !valid_locale(locale) {
            return Err(DatjitError::Corpus(format!("invalid locale: {locale:?}")));
        }
        self.locale = locale.to_string();
        Ok(())
    }

    fn has(&self, key: &str) -> bool {
        if EMBEDDED_KEYS.contains(&key) || embedded_entries_for_key(key).is_some() {
            return true;
        }
        if self.load_overlay_entries(&self.locale, key).is_some() {
            return true;
        }
        if let Some(alias) = alias_for_key(key) {
            if self.load_overlay_entries(&self.locale, alias).is_some() {
                return true;
            }
        }
        false
    }

    fn keys(&self) -> Vec<String> {
        let mut all = BTreeSet::new();
        for &k in EMBEDDED_KEYS {
            all.insert(k.to_string());
        }
        for k in self.discover_overlay_keys() {
            all.insert(k);
        }
        all.into_iter().collect()
    }

    fn list(&self, locale: &str, key: &str) -> Result<Vec<CorpusEntry>, DatjitError> {
        let effective_locale = if locale.is_empty() {
            self.locale.as_str()
        } else {
            locale
        };
        if let Some(entries) = self.load_overlay_entries(effective_locale, key) {
            return Ok((*entries).clone());
        }
        if let Some(alias) = alias_for_key(key) {
            if let Some(entries) = self.load_overlay_entries(effective_locale, alias) {
                return Ok((*entries).clone());
            }
        }
        if let Some(entries) = embedded_entries_for_key(key) {
            return Ok(entries);
        }
        Err(DatjitError::Corpus(format!("unknown corpus key: {key}")))
    }

    fn sample_key(
        &self,
        key: &str,
        rng: &mut dyn rand::RngCore,
    ) -> Result<Option<Value>, DatjitError> {
        self.sample_key_for_locale(key, &self.locale, rng)
    }

    fn sample_key_for_locale(
        &self,
        key: &str,
        locale: &str,
        rng: &mut dyn rand::RngCore,
    ) -> Result<Option<Value>, DatjitError> {
        let effective_locale = if locale.is_empty() {
            self.locale.as_str()
        } else {
            locale
        };

        // 1. Direct overlay lookup first (supports custom domain overlays like `custom.widget`).
        if let Some(val) = self.sample_overlay_any(effective_locale, &[key], rng) {
            return Ok(Some(Value::String(val)));
        }

        // 2. Direct non-semantic embedded utility keys.
        match key {
            "email_domains" | "email.domains" => {
                return Ok(Some(Value::String(pick_email_domain(rng).to_string())));
            }
            "phone_area_codes" | "phone.area_codes" => {
                return Ok(Some(Value::String(
                    pick(embedded::PHONE_AREA_CODES, rng).to_string(),
                )));
            }
            _ => {}
        }

        // 3. Map plural/dataset key aliases onto canonical semantic types.
        let normalized = match key {
            "text.sentences" => "text.sentence",
            "text.paragraphs" => "text.paragraph",
            "text.words" => "text.word",
            "address.countries" => "address.country",
            "address.cities" => "address.city",
            "address.states" => "address.state",
            "address.streets" => "address.street",
            "address.zip_prefixes" => "address.zip",
            "person.first_names" => "person.first",
            "person.last_names" => "person.last",
            "person.bios" => "person.bio",
            "person.usernames" => "person.username",
            "person.prefixes" => "person.prefix",
            "person.suffixes" => "person.suffix",
            "product.descriptions" => "product.description",
            "product.titles" => "product.title",
            "company.names" => "company.name",
            "company.industries" => "company.industry",
            "company.catch_phrases" => "company.catch_phrase",
            "job.titles" => "job.title",
            "job.departments" => "job.department",
            "color.names" => "color.name",
            "file.extensions" => "file.extension",
            "mime.types" => "file.mime",
            "timezones" => "timezone",
            other => other,
        };

        let semantic = if let Some((cat, sub)) = normalized.split_once('.') {
            SemanticType::new(cat, sub)
        } else {
            SemanticType::new(normalized, "")
        };
        match self.sample_for_locale(&semantic, effective_locale, rng) {
            Ok(v) => Ok(Some(v)),
            Err(_) => Ok(None),
        }
    }
}

fn alias_for_key(key: &str) -> Option<&'static str> {
    match key {
        "person.first" => Some("person.first_names"),
        "person.first_names" => Some("person.first"),
        "person.last" => Some("person.last_names"),
        "person.last_names" => Some("person.last"),
        "person.bio" => Some("person.bios"),
        "person.bios" => Some("person.bio"),
        "person.username" => Some("person.usernames"),
        "person.usernames" => Some("person.username"),
        "person.prefix" => Some("person.prefixes"),
        "person.prefixes" => Some("person.prefix"),
        "person.suffix" => Some("person.suffixes"),
        "person.suffixes" => Some("person.suffix"),
        "address.country" => Some("address.countries"),
        "address.countries" => Some("address.country"),
        "address.city" => Some("address.cities"),
        "address.cities" => Some("address.city"),
        "address.state" => Some("address.states"),
        "address.states" => Some("address.state"),
        "address.street" => Some("address.streets"),
        "address.streets" => Some("address.street"),
        "address.zip" => Some("address.zip_prefixes"),
        "address.zip_prefixes" => Some("address.zip"),
        "company.name" => Some("company.names"),
        "company.names" => Some("company.name"),
        "company.industry" => Some("company.industries"),
        "company.industries" => Some("company.industry"),
        "company.catch_phrase" => Some("company.catch_phrases"),
        "company.catch_phrases" => Some("company.catch_phrase"),
        "job.title" => Some("job.titles"),
        "job.titles" => Some("job.title"),
        "job.department" => Some("job.departments"),
        "job.departments" => Some("job.department"),
        "color.name" => Some("color.names"),
        "color.names" => Some("color.name"),
        "file.extension" => Some("file.extensions"),
        "file.extensions" => Some("file.extension"),
        "file.mime" => Some("mime.types"),
        "mime.types" => Some("file.mime"),
        "email_domains" => Some("email.domains"),
        "email.domains" => Some("email_domains"),
        "phone_area_codes" => Some("phone.area_codes"),
        "phone.area_codes" => Some("phone_area_codes"),
        "text.sentence" => Some("text.sentences"),
        "text.sentences" => Some("text.sentence"),
        "text.paragraph" => Some("text.paragraphs"),
        "text.paragraphs" => Some("text.paragraph"),
        "text.word" => Some("text.words"),
        "text.words" => Some("text.word"),
        "product.description" => Some("product.descriptions"),
        "product.descriptions" => Some("product.description"),
        "product.title" => Some("product.titles"),
        "product.titles" => Some("product.title"),
        "timezone" => Some("timezones"),
        "timezones" => Some("timezone"),
        _ => None,
    }
}

fn sorted_string_entries(items: &[&str]) -> Vec<CorpusEntry> {
    let mut entries: Vec<CorpusEntry> = items
        .iter()
        .map(|&s| CorpusEntry {
            value: s.to_string(),
            weight: Some(1.0),
            meta: None,
        })
        .collect();
    entries.sort_by(|a, b| a.value.cmp(&b.value));
    entries
}

fn embedded_entries_for_key(key: &str) -> Option<Vec<CorpusEntry>> {
    let entries = match key {
        "address.countries" | "address.country" => sorted_string_entries(embedded::COUNTRIES),
        "address.cities" | "address.city" => {
            let names: Vec<&str> = embedded::CITIES.iter().map(|(c, _, _, _)| *c).collect();
            sorted_string_entries(&names)
        }
        "address.states" | "address.state" => {
            let mut set = BTreeSet::new();
            for (_, s, _, _) in embedded::CITIES {
                set.insert(*s);
            }
            set.into_iter()
                .map(|s| CorpusEntry {
                    value: s.to_string(),
                    weight: Some(1.0),
                    meta: None,
                })
                .collect()
        }
        "address.streets" | "address.street" => sorted_string_entries(embedded::STREET_NAMES),
        "address.zip_prefixes" => {
            let zips: Vec<&str> = embedded::CITIES.iter().map(|(_, _, z, _)| *z).collect();
            sorted_string_entries(&zips)
        }
        "color.names" | "color.name" => {
            let names: Vec<&str> = embedded::COLOR_NAMES.iter().map(|(n, _)| *n).collect();
            sorted_string_entries(&names)
        }
        "company.industries" | "company.industry" => sorted_string_entries(embedded::INDUSTRIES),
        "company.names" | "company.name" => sorted_string_entries(embedded::COMPANY_PREFIXES),
        "company.catch_phrases" | "company.catch_phrase" => {
            sorted_string_entries(embedded::CATCH_PHRASE_VERBS)
        }
        "email_domains" | "email.domains" => {
            let mut list: Vec<CorpusEntry> = embedded::EMAIL_DOMAINS
                .iter()
                .map(|(d, w)| CorpusEntry {
                    value: (*d).to_string(),
                    weight: Some(*w),
                    meta: None,
                })
                .collect();
            list.sort_by(|a, b| a.value.cmp(&b.value));
            list
        }
        "file.extensions" | "file.extension" => {
            let exts: Vec<&str> = embedded::FILE_TYPES.iter().map(|(e, _)| *e).collect();
            sorted_string_entries(&exts)
        }
        "mime.types" | "file.mime" => {
            let mimes: Vec<&str> = embedded::FILE_TYPES.iter().map(|(_, m)| *m).collect();
            sorted_string_entries(&mimes)
        }
        "job.titles" | "job.title" => {
            let titles: Vec<&str> = embedded::JOB_TITLES.iter().map(|(t, _)| *t).collect();
            sorted_string_entries(&titles)
        }
        "job.departments" | "job.department" => {
            let mut set = BTreeSet::new();
            for (_, d) in embedded::JOB_TITLES {
                set.insert(*d);
            }
            set.into_iter()
                .map(|s| CorpusEntry {
                    value: s.to_string(),
                    weight: Some(1.0),
                    meta: None,
                })
                .collect()
        }
        "person.bios" | "person.bio" => sorted_string_entries(embedded::PERSON_BIOS),
        "person.first_names" | "person.first" => {
            let mut all = Vec::with_capacity(
                embedded::FIRST_NAMES_MALE.len() + embedded::FIRST_NAMES_FEMALE.len(),
            );
            all.extend_from_slice(embedded::FIRST_NAMES_MALE);
            all.extend_from_slice(embedded::FIRST_NAMES_FEMALE);
            sorted_string_entries(&all)
        }
        "person.last_names" | "person.last" => sorted_string_entries(embedded::LAST_NAMES),
        "person.prefixes" | "person.prefix" => sorted_string_entries(embedded::PERSON_PREFIXES),
        "person.suffixes" | "person.suffix" => sorted_string_entries(embedded::PERSON_SUFFIXES),
        "person.usernames" | "person.username" => sorted_string_entries(embedded::PERSON_USERNAMES),
        "phone_area_codes" | "phone.area_codes" => {
            sorted_string_entries(embedded::PHONE_AREA_CODES)
        }
        "product.descriptions" | "product.description" => {
            sorted_string_entries(embedded::PRODUCT_DESCRIPTIONS)
        }
        "product.titles" | "product.title" => sorted_string_entries(embedded::PRODUCT_NOUNS),
        "text.paragraphs" | "text.paragraph" => sorted_string_entries(embedded::TEXT_PARAGRAPHS),
        "text.sentences" | "text.sentence" => sorted_string_entries(embedded::TEXT_SENTENCES),
        "text.words" | "text.word" => sorted_string_entries(embedded::WORDS),
        "timezones" | "timezone" => {
            let mut set = BTreeSet::new();
            for (_, _, _, tz) in embedded::CITIES {
                set.insert(*tz);
            }
            set.into_iter()
                .map(|s| CorpusEntry {
                    value: s.to_string(),
                    weight: Some(1.0),
                    meta: None,
                })
                .collect()
        }
        _ => return None,
    };
    Some(entries)
}

/// Generate a realistic 3-digit US exchange code avoiding the fictional `555` prefix.
fn pick_phone_exchange(rng: &mut dyn rand::RngCore) -> u16 {
    let n = rng.gen_range(200..998u16);
    if n >= 555 {
        n + 1
    } else {
        n
    }
}

fn sample_first_name(rng: &mut dyn rand::RngCore) -> &'static str {
    if rng.gen_bool(0.5) {
        pick(embedded::FIRST_NAMES_MALE, rng)
    } else {
        pick(embedded::FIRST_NAMES_FEMALE, rng)
    }
}

fn pick<'a>(items: &'a [&str], rng: &mut dyn rand::RngCore) -> &'a str {
    items[rng.gen_range(0..items.len())]
}

/// Strip surrounding quotes from a string parameter (e.g. `"ES"` → `ES`).
fn strip_quotes(s: &str) -> &str {
    let s = s.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn pick_city(
    rng: &mut dyn rand::RngCore,
) -> &'static (&'static str, &'static str, &'static str, &'static str) {
    &embedded::CITIES[rng.gen_range(0..embedded::CITIES.len())]
}

fn pick_email_domain(rng: &mut dyn rand::RngCore) -> &'static str {
    let total: f64 = embedded::EMAIL_DOMAINS.iter().map(|(_, w)| w).sum();
    let mut roll = rng.gen_range(0.0..total);
    for (domain, weight) in embedded::EMAIL_DOMAINS {
        roll -= weight;
        if roll <= 0.0 {
            return domain;
        }
    }
    embedded::EMAIL_DOMAINS
        .last()
        .map(|(d, _)| *d)
        .unwrap_or("example.com")
}

fn gen_slug(rng: &mut dyn rand::RngCore) -> String {
    let count = rng.gen_range(2..=4);
    let words: Vec<&str> = (0..count).map(|_| pick(embedded::WORDS, rng)).collect();
    words.join("-")
}

fn gen_sku(rng: &mut dyn rand::RngCore) -> String {
    let letters: String = (0..2).map(|_| rng.gen_range(b'A'..=b'Z') as char).collect();
    let digits = rng.gen_range(1000..9999);
    format!("SKU-{letters}-{digits}")
}

fn gen_hex_string(len: usize, rng: &mut dyn rand::RngCore) -> String {
    (0..len)
        .map(|_| format!("{:x}", rng.gen_range(0..16u8)))
        .collect()
}

fn gen_credit_card(rng: &mut dyn rand::RngCore) -> String {
    let (_, prefix) =
        embedded::CREDIT_CARD_TYPES[rng.gen_range(0..embedded::CREDIT_CARD_TYPES.len())];
    // Generate 15 digits (prefix + 14 random), then compute Luhn check digit
    let mut digits: Vec<u8> = vec![prefix.as_bytes()[0] - b'0'];
    for _ in 1..15 {
        digits.push(rng.gen_range(0..10));
    }
    // Luhn check digit
    let check = luhn_check_digit(&digits);
    digits.push(check);
    let s: String = digits.iter().map(|d| (b'0' + d) as char).collect();
    format!("{}-{}-{}-{}", &s[0..4], &s[4..8], &s[8..12], &s[12..16])
}

fn luhn_check_digit(digits: &[u8]) -> u8 {
    let mut sum: u32 = 0;
    for (i, &d) in digits.iter().rev().enumerate() {
        let mut val = d as u32;
        if i % 2 == 0 {
            val *= 2;
            if val > 9 {
                val -= 9;
            }
        }
        sum += val;
    }
    ((10 - (sum % 10)) % 10) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;
    use rand_chacha::ChaCha8Rng;

    fn rng() -> ChaCha8Rng {
        ChaCha8Rng::seed_from_u64(42)
    }

    fn sample_type(ns: &str, tag: &str) -> Value {
        let registry = CorpusRegistry::new("en-US");
        let st = SemanticType::new(ns, tag);
        registry.sample(&st, &mut rng()).unwrap()
    }

    fn sample_type_str(ns: &str, tag: &str) -> String {
        match sample_type(ns, tag) {
            Value::String(s) => s,
            Value::Date(s) => s,
            other => panic!("expected String, got {other:?}"),
        }
    }

    #[test]
    fn test_person_full() {
        let s = sample_type_str("person", "full");
        assert!(s.contains(' '), "should have first and last name");
    }

    #[test]
    fn test_person_prefix() {
        let s = sample_type_str("person", "prefix");
        assert!(s.ends_with('.'), "prefix should end with period");
    }

    #[test]
    fn test_person_dob() {
        let s = sample_type_str("person", "dob");
        assert_eq!(s.len(), 10, "dob should be YYYY-MM-DD");
        assert!(s.starts_with("19") || s.starts_with("20"));
    }

    #[test]
    fn test_person_age() {
        match sample_type("person", "age") {
            Value::Int(n) => assert!((18..=85).contains(&n)),
            other => panic!("expected Int, got {other:?}"),
        }
    }

    #[test]
    fn test_person_ssn() {
        let s = sample_type_str("person", "ssn");
        assert_eq!(s.len(), 11, "SSN should be NNN-NN-NNNN");
        assert_eq!(s.matches('-').count(), 2);
    }

    #[test]
    fn test_email() {
        let s = sample_type_str("email", "");
        assert!(s.contains('@'));
    }

    #[test]
    fn test_phone() {
        let s = sample_type_str("phone", "");
        assert!(s.starts_with("+1-"));
    }

    #[test]
    fn test_phone_mobile() {
        let s = sample_type_str("phone", "mobile");
        assert!(s.starts_with('('));
    }

    #[test]
    fn test_url() {
        let s = sample_type_str("url", "");
        assert!(s.starts_with("https://"));
    }

    #[test]
    fn test_ipv4() {
        let s = sample_type_str("ipv4", "");
        assert_eq!(s.split('.').count(), 4);
    }

    #[test]
    fn test_ipv6() {
        let s = sample_type_str("ipv6", "");
        assert_eq!(s.split(':').count(), 8);
    }

    #[test]
    fn test_mac() {
        let s = sample_type_str("mac", "");
        assert_eq!(s.split(':').count(), 6);
    }

    #[test]
    fn test_geo_lat() {
        match sample_type("geo", "lat") {
            Value::Float(n) => assert!((-90.0..=90.0).contains(&n)),
            other => panic!("expected Float, got {other:?}"),
        }
    }

    #[test]
    fn test_geo_point() {
        match sample_type("geo", "point") {
            Value::Tuple(items) => assert_eq!(items.len(), 2),
            other => panic!("expected Tuple, got {other:?}"),
        }
    }

    #[test]
    fn test_credit_card() {
        let s = sample_type_str("credit_card", "");
        let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
        assert_eq!(digits.len(), 16);
        // Verify Luhn
        let d: Vec<u8> = digits.bytes().map(|b| b - b'0').collect();
        assert!(luhn_validate(&d));
    }

    #[test]
    fn test_iban() {
        let s = sample_type_str("iban", "");
        assert!(s.starts_with("GB"));
        assert_eq!(s.len(), 22);
    }

    #[test]
    fn test_swift() {
        let s = sample_type_str("swift", "");
        assert_eq!(s.len(), 8);
    }

    #[test]
    fn test_text_word() {
        let s = sample_type_str("text", "word");
        assert!(!s.is_empty());
    }

    #[test]
    fn test_text_sentence() {
        let s = sample_type_str("text", "sentence");
        assert!(s.ends_with('.'));
        assert!(s.chars().next().unwrap().is_uppercase());
    }

    #[test]
    fn test_text_slug() {
        let s = sample_type_str("text", "slug");
        assert!(s.contains('-'));
        assert!(!s.contains(' '));
    }

    #[test]
    fn test_text_html() {
        let s = sample_type_str("text", "html");
        assert!(s.starts_with("<p>"));
        assert!(s.ends_with("</p>"));
    }

    #[test]
    fn test_product_title() {
        let s = sample_type_str("product", "title");
        assert!(s.split_whitespace().count() >= 3);
    }

    #[test]
    fn test_product_sku() {
        let s = sample_type_str("product", "sku");
        assert!(s.starts_with("SKU-"));
    }

    #[test]
    fn test_company_name() {
        let s = sample_type_str("company", "name");
        assert!(!s.is_empty());
    }

    #[test]
    fn test_company_industry() {
        let s = sample_type_str("company", "industry");
        assert!(!s.is_empty());
    }

    #[test]
    fn test_color_name() {
        let s = sample_type_str("color", "name");
        assert!(!s.is_empty());
    }

    #[test]
    fn test_color_hex() {
        let s = sample_type_str("color", "hex");
        assert!(s.starts_with('#'));
    }

    #[test]
    fn test_color_rgb() {
        let s = sample_type_str("color", "rgb");
        assert!(s.starts_with("rgb("));
    }

    #[test]
    fn test_file_name() {
        let s = sample_type_str("file", "name");
        assert!(s.contains('.'));
    }

    #[test]
    fn test_file_extension() {
        let s = sample_type_str("file", "extension");
        assert!(s.starts_with('.'));
    }

    #[test]
    fn test_file_mime() {
        let s = sample_type_str("file", "mime");
        assert!(s.contains('/'));
    }

    #[test]
    fn test_sku() {
        let s = sample_type_str("sku", "");
        assert!(s.starts_with("SKU-"));
    }

    #[test]
    fn test_slug() {
        let s = sample_type_str("slug", "");
        assert!(s.contains('-'));
    }

    #[test]
    fn test_code() {
        let s = sample_type_str("code", "");
        assert_eq!(s.len(), 6);
    }

    #[test]
    fn test_hash_md5() {
        let s = sample_type_str("hash", "md5");
        assert_eq!(s.len(), 32);
        assert!(s.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn test_hash_sha256() {
        let s = sample_type_str("hash", "sha256");
        assert_eq!(s.len(), 64);
        assert!(s.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn test_unknown_semantic() {
        let registry = CorpusRegistry::embedded_only("en-US");
        let st = SemanticType::new("unknown", "type");
        assert!(registry.sample(&st, &mut rng()).is_err());
        assert!(!registry.has("unknown.type"));
    }

    #[test]
    fn test_rich_embedded_countries_sentences_paragraphs_and_area_codes() {
        let registry = CorpusRegistry::embedded_only("en-US");
        let mut r = rng();

        // Countries: diverse real countries, never stuck on "US"
        let mut countries = BTreeSet::new();
        for _ in 0..80 {
            let v = registry
                .sample(&SemanticType::new("address", "country"), &mut r)
                .unwrap();
            if let Value::String(c) = v {
                assert!(embedded::COUNTRIES.contains(&c.as_str()));
                countries.insert(c);
            }
        }
        assert!(
            countries.len() >= 15,
            "expected diverse countries, got {}",
            countries.len()
        );

        // Text sentences & paragraphs draw from rich curated corpora
        let sent = registry
            .sample_key("text.sentences", &mut r)
            .unwrap()
            .unwrap();
        assert!(
            matches!(sent, Value::String(ref s) if embedded::TEXT_SENTENCES.contains(&s.as_str()))
        );

        let para = registry
            .sample(&SemanticType::new("text", "paragraph"), &mut r)
            .unwrap();
        assert!(
            matches!(para, Value::String(ref p) if embedded::TEXT_PARAGRAPHS.contains(&p.as_str()))
        );

        // Person bio & product description draw from curated corpora
        let bio = registry
            .sample(&SemanticType::new("person", "bio"), &mut r)
            .unwrap();
        assert!(matches!(bio, Value::String(ref b) if embedded::PERSON_BIOS.contains(&b.as_str())));

        let desc = registry
            .sample(&SemanticType::new("product", "description"), &mut r)
            .unwrap();
        assert!(
            matches!(desc, Value::String(ref d) if embedded::PRODUCT_DESCRIPTIONS.contains(&d.as_str()))
        );

        // Phone area codes are always real US area codes (never 555 or 911) and exchange != 555
        for _ in 0..100 {
            let phone = registry
                .sample(&SemanticType::new("phone", ""), &mut r)
                .unwrap();
            let Value::String(p) = phone else {
                panic!("expected string phone");
            };
            let parts: Vec<&str> = p.split('-').collect();
            assert_eq!(parts.len(), 4);
            assert!(
                embedded::PHONE_AREA_CODES.contains(&parts[1]),
                "unexpected area code: {}",
                parts[1]
            );
            assert_ne!(parts[1], "555");
            assert_ne!(parts[1], "911");
            assert_ne!(parts[2], "555");
        }

        // Expanded email domains list has 22 weighted domains
        let domains = registry.list("en-US", "email_domains").unwrap();
        assert_eq!(domains.len(), 22);
    }

    #[test]
    fn test_arbitrary_overlay_custom_key_validation_and_sampling() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::write(
            data_dir.join("custom_widget.json"),
            r#"["Sprocket", {"name": "Bolt", "weight": 4.0}, {"name": "Gear", "weight": 0.0}]"#,
        )
        .unwrap();

        let registry = CorpusRegistry::with_overlay_dir("en-US", dir.path());

        assert!(registry.has("custom.widget"));
        assert!(registry.keys().contains(&"custom.widget".to_string()));
        assert!(datjit_core::validate::is_known_semantic(
            &SemanticType::new("custom", "widget"),
            Some(&registry),
        ));

        let listed = registry.list("en-US", "custom.widget").unwrap();
        let names: Vec<&str> = listed.iter().map(|e| e.value.as_str()).collect();
        assert_eq!(names, vec!["Bolt", "Gear", "Sprocket"]);
        assert_eq!(listed[0].weight, Some(4.0));
        assert_eq!(listed[1].weight, Some(1.0));

        // Deterministic sampling via both sample_key and sample
        let mut r1 = rng();
        let mut r2 = rng();
        let mut bolt_count = 0usize;
        for _ in 0..100 {
            let v1 = registry
                .sample_key("custom.widget", &mut r1)
                .unwrap()
                .unwrap();
            let v2 = registry
                .sample(&SemanticType::new("custom", "widget"), &mut r2)
                .unwrap();
            assert_eq!(v1, v2);
            if v1 == Value::String("Bolt".into()) {
                bolt_count += 1;
            }
        }
        assert!(
            bolt_count > 45,
            "weighted Bolt should dominate: {bolt_count}"
        );
    }

    #[test]
    fn test_locale_overlay_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let es_dir = dir.path().join("es-ES");
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&es_dir).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();

        std::fs::write(es_dir.join("custom_greeting.json"), r#"["Hola"]"#).unwrap();
        std::fs::write(data_dir.join("custom_greeting.json"), r#"["Hello"]"#).unwrap();

        let registry = CorpusRegistry::with_overlay_dir("en-US", dir.path());
        let mut r = rng();

        let es = registry
            .sample_key_for_locale("custom.greeting", "es-ES", &mut r)
            .unwrap()
            .unwrap();
        assert_eq!(es, Value::String("Hola".into()));

        let en = registry
            .sample_key_for_locale("custom.greeting", "en-US", &mut r)
            .unwrap()
            .unwrap();
        assert_eq!(en, Value::String("Hello".into()));
    }

    #[test]
    fn test_invalid_locale_rejected_and_traversal_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let parent_dir = dir.path().join("outside");
        let overlay_dir = parent_dir.join("sub").join("corpus");
        std::fs::create_dir_all(&overlay_dir).unwrap();
        // Plant an "escaped" file outside overlay_dir.
        std::fs::write(parent_dir.join("secret_key.json"), r#"["LEAKED"]"#).unwrap();

        let mut registry = CorpusRegistry::with_overlay_dir("en-US", &overlay_dir);
        assert!(registry.set_locale("../../etc").is_err());
        assert!(registry.set_locale("/tmp/evil").is_err());
        assert!(registry.set_locale("").is_err());
        assert!(registry.set_locale("es-ES").is_ok());

        // Passing traversal locale directly into sample_key_for_locale must NOT read outside overlay_dir.
        let mut r = rng();
        assert_eq!(
            registry
                .sample_key_for_locale("secret.key", "../..", &mut r)
                .unwrap(),
            None
        );
        assert_eq!(
            registry
                .sample_key_for_locale("secret.key", parent_dir.to_str().unwrap(), &mut r)
                .unwrap(),
            None
        );
    }

    #[test]
    fn test_strip_quotes_single_char_and_pairs() {
        assert_eq!(strip_quotes("\""), "\"");
        assert_eq!(strip_quotes("'"), "'");
        assert_eq!(strip_quotes("\"\""), "");
        assert_eq!(strip_quotes("''"), "");
        assert_eq!(strip_quotes("\"ES\""), "ES");
        assert_eq!(strip_quotes("'FR'"), "FR");
        assert_eq!(strip_quotes("DE"), "DE");
    }

    #[test]
    fn test_overflowing_weights_do_not_panic() {
        let huge = serde_json::json!([
            {"name": "A", "weight": 1e308, "population": 1e308},
            {"name": "B", "weight": 1e308, "population": 1e308}
        ]);
        let arr = huge.as_array().unwrap();
        let mut r = rng();
        assert_eq!(sample_weighted_name(arr, &mut r), None);
        assert_eq!(sample_weighted_by(arr, "population", "name", &mut r), None);
    }

    #[test]
    fn test_canonical_overlay_overrides_builtin_semantics() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::write(data_dir.join("company_names.json"), r#"["Acme Corp"]"#).unwrap();
        std::fs::write(data_dir.join("job_titles.json"), r#"["Chief Wizard"]"#).unwrap();
        std::fs::write(data_dir.join("color_names.json"), r#"["Octarine"]"#).unwrap();
        std::fs::write(data_dir.join("timezones.json"), r#"["UTC"]"#).unwrap();

        let registry = CorpusRegistry::with_overlay_dir("en-US", dir.path());
        let mut r = rng();

        assert_eq!(
            registry
                .sample(&SemanticType::new("company", "name"), &mut r)
                .unwrap(),
            Value::String("Acme Corp".into())
        );
        assert_eq!(
            registry
                .sample(&SemanticType::new("job", "title"), &mut r)
                .unwrap(),
            Value::String("Chief Wizard".into())
        );
        assert_eq!(
            registry
                .sample(&SemanticType::new("color", "name"), &mut r)
                .unwrap(),
            Value::String("Octarine".into())
        );
        assert_eq!(
            registry
                .sample(&SemanticType::new("timezone", ""), &mut r)
                .unwrap(),
            Value::String("UTC".into())
        );

        // Verify bidirectional list lookup via singular & plural aliases
        let listed = registry.list("en-US", "company.name").unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].value, "Acme Corp");
    }

    fn luhn_validate(digits: &[u8]) -> bool {
        let mut sum: u32 = 0;
        for (i, &d) in digits.iter().rev().enumerate() {
            let mut val = d as u32;
            if i % 2 == 1 {
                val *= 2;
                if val > 9 {
                    val -= 9;
                }
            }
            sum += val;
        }
        sum.is_multiple_of(10)
    }
}
