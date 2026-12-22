use std::collections::{BTreeSet, HashMap};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use datjit_core::error::DatjitError;
use datjit_core::ports::corpus::{CorpusEntry, CorpusProvider};
use datjit_core::types::SemanticType;
use datjit_core::util::strip_quotes;
use datjit_core::value::Value;
use rand::Rng;

use crate::embedded;
use crate::overlay::{
    corpus_filename, default_overlay_dir, effective_weight, overlay_entries, parse_overlay_entries,
    reason, sample_weighted_entries, valid_locale, valid_overlay_key,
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

/// Thread-safe lazy loader for structured built-in corpus JSON files.
struct LazyJsonCache {
    base_dir: Option<PathBuf>,
    entries: RwLock<HashMap<String, Option<Arc<serde_json::Value>>>>,
}

/// Files that `corpus update` installs into `en-US/`. They rank below the user's own files,
/// like everything in `shared/`. Other locale directories hold only files of the user.
const DOWNLOADED_LOCALE_FILES: &[&str] = &[
    "person_first.json",
    "person_last.json",
    "cities.json",
    "postal_codes.json",
];

impl LazyJsonCache {
    fn new(base_dir: Option<PathBuf>) -> Self {
        Self {
            base_dir,
            entries: RwLock::new(HashMap::new()),
        }
    }

    /// Parsed JSON of `rel_path`, or `None` when the file does not exist.
    fn get_value(&self, rel_path: &str) -> Result<Option<Arc<serde_json::Value>>, DatjitError> {
        let Some(dir) = self.base_dir.as_ref() else {
            return Ok(None);
        };
        if let Ok(guard) = self.entries.read() {
            if let Some(cached) = guard.get(rel_path) {
                return Ok(cached.clone());
            }
        }
        let path = dir.join(rel_path);
        let loaded = match read_corpus_file(&path)? {
            Some(raw) => Some(Arc::new(
                serde_json::from_slice(&raw).map_err(|e| corpus_file_error(&path, e))?,
            )),
            None => None,
        };
        if let Ok(mut guard) = self.entries.write() {
            guard.insert(rel_path.to_string(), loaded.clone());
        }
        Ok(loaded)
    }

    /// Like [`Self::get_value`], but `None` when the top level is not an array.
    fn get(&self, rel_path: &str) -> Result<Option<Arc<serde_json::Value>>, DatjitError> {
        Ok(self.get_value(rel_path)?.filter(|v| v.is_array()))
    }
}

/// Bytes of a corpus file, or `None` when it does not exist.
fn read_corpus_file(path: &Path) -> Result<Option<Vec<u8>>, DatjitError> {
    match std::fs::read(path) {
        Ok(raw) => Ok(Some(raw)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(corpus_file_error(path, e)),
    }
}

fn corpus_file_error(path: &Path, problem: impl std::fmt::Display) -> DatjitError {
    DatjitError::Corpus(format!("corpus file {}: {problem}", path.display()))
}

/// Corpus registry that provides data for semantic type generation.
///
/// Lazily loads arbitrary overlay JSON files and downloaded structured corpus datasets
/// from the configured overlay directory (defaulting to [`default_overlay_dir`]),
/// falling back to the rich embedded corpus for zero-config offline operation.
///
/// A key and its alias (`company.name` and `company.names`) are looked up in one directory
/// before the next: `<locale>/`, the overlay directory itself, `data/`, and last the files
/// written by `corpus update` (`shared/` and a few in `en-US/`). A file that exists but
/// cannot be read or parsed is an error, never a silent fallback to embedded data.
pub struct CorpusRegistry {
    locale: String,
    overlay_dir: Option<PathBuf>,
    raw_cache: LazyJsonCache,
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
            raw_cache: LazyJsonCache::new(Some(dir)),
            overlay_cache: RwLock::new(HashMap::new()),
        }
    }

    /// Construct a purely embedded registry that performs zero filesystem reads.
    pub fn embedded_only(locale: &str) -> Self {
        Self {
            locale: locale.to_string(),
            overlay_dir: None,
            raw_cache: LazyJsonCache::new(None),
            overlay_cache: RwLock::new(HashMap::new()),
        }
    }

    /// Lazily load and cache the overlay entries of `key` or its alias for `locale`.
    fn load_overlay_entries(
        &self,
        locale: &str,
        key: &str,
    ) -> Result<Option<Arc<Vec<CorpusEntry>>>, DatjitError> {
        let Some(dir) = self.overlay_dir.as_ref() else {
            return Ok(None);
        };
        if !valid_overlay_key(key) {
            return Ok(None);
        }
        let effective_locale = if locale.is_empty() {
            self.locale.as_str()
        } else {
            locale
        };
        let cache_key = format!("{effective_locale}\0{key}");
        if let Ok(guard) = self.overlay_cache.read() {
            if let Some(cached) = guard.get(&cache_key) {
                return Ok(cached.clone());
            }
        }

        let loaded = self
            .read_overlay_entries(dir, effective_locale, key)?
            .map(Arc::new);
        if let Ok(mut guard) = self.overlay_cache.write() {
            guard.insert(cache_key, loaded.clone());
        }
        Ok(loaded)
    }

    fn read_overlay_entries(
        &self,
        dir: &Path,
        locale: &str,
        key: &str,
    ) -> Result<Option<Vec<CorpusEntry>>, DatjitError> {
        let semantic = canonical_semantic_key(key);
        let mut names = Vec::with_capacity(4);
        for k in std::iter::once(semantic).chain(alias_for_key(semantic)) {
            names.push(format!("{k}.json"));
            names.push(corpus_filename(k));
        }

        let locale = Some(locale).filter(|l| valid_locale(l));
        let mut downloaded = Vec::new();
        for sub in locale.into_iter().chain(["", "data"]) {
            for name in &names {
                // File systems that ignore case find `en-US/` for `en-us` too.
                if sub.eq_ignore_ascii_case("en-US")
                    && DOWNLOADED_LOCALE_FILES.contains(&name.as_str())
                {
                    downloaded.push(format!("{sub}/{name}"));
                    continue;
                }
                let path = dir.join(sub).join(name);
                let Some(raw) = read_corpus_file(&path)? else {
                    continue;
                };
                let entries =
                    parse_overlay_entries(&raw).map_err(|e| corpus_file_error(&path, reason(e)))?;
                if entries.is_empty() {
                    return Err(corpus_file_error(
                        &path,
                        "no usable entries (expected strings, or objects with `name` or `value`)",
                    ));
                }
                return Ok(Some(entries));
            }
        }

        downloaded.extend(names.iter().map(|name| format!("shared/{name}")));
        for rel_path in downloaded {
            // Reference datasets without a `name` have their own reader in `sample_builtin`.
            if let Some(raw) = self.raw_cache.get(&rel_path)? {
                let entries = overlay_entries(&raw)
                    .map_err(|e| corpus_file_error(&dir.join(&rel_path), reason(e)))?;
                if !entries.is_empty() {
                    return Ok(Some(entries));
                }
            }
        }
        Ok(None)
    }

    /// Sample a weighted string from the overlay of `key`, drawing nothing without one.
    fn sample_overlay(
        &self,
        locale: &str,
        key: &str,
        rng: &mut dyn rand::RngCore,
    ) -> Result<Option<String>, DatjitError> {
        let entries = self.load_overlay_entries(locale, key)?;
        Ok(entries.and_then(|e| sample_weighted_entries(&e, rng)))
    }

    /// Try to sample an accounting plan entry from the external corpus.
    /// Returns (code, local_name, english_name) if found.
    /// `level` filters by code digit length: 1 = groups, 2 = subgroups, 3+ = accounts.
    fn sample_accounting_plan(
        &self,
        country: &str,
        level: u64,
        rng: &mut dyn rand::RngCore,
    ) -> Result<Option<(String, String, String)>, DatjitError> {
        let raw = self.raw_cache.get("shared/accounting_plans.json")?;
        let Some(arr) = raw.as_deref().and_then(|v| v.as_array()) else {
            return Ok(None);
        };
        let filtered: Vec<_> = arr
            .iter()
            .filter(|v| {
                let c = v.get("country").and_then(|c| c.as_str()).unwrap_or("");
                let l = v.get("level").and_then(|l| l.as_u64()).unwrap_or(0);
                c == country && l == level
            })
            .collect();
        if filtered.is_empty() {
            return Ok(None);
        }
        let entry = filtered[rng.gen_range(0..filtered.len())];
        let text = |field: &str| {
            let value = entry.get(field).and_then(|v| v.as_str());
            value.unwrap_or("").to_string()
        };
        Ok(Some((text("code"), text("name"), text("name_en"))))
    }

    /// Sample an accounting plan field (`code`, local `name`, or English `name_en`)
    /// trying external corpus `levels` first, then `embedded_tables`.
    fn sample_accounting(
        &self,
        semantic: &SemanticType,
        levels: &[u64],
        embedded_tables: &[&[(&str, &str, &str, &str)]],
        field: AccountingField,
        rng: &mut dyn rand::RngCore,
    ) -> Result<Value, DatjitError> {
        let country = semantic
            .params
            .first()
            .map(|s| strip_quotes(s.as_str()))
            .unwrap_or_else(|| pick(embedded::ACCOUNTING_COUNTRIES, rng));

        for &level in levels {
            if let Some(entry) = self.sample_accounting_plan(country, level, rng)? {
                let s = match field {
                    AccountingField::Code => entry.0,
                    AccountingField::LocalName => entry.1,
                    AccountingField::EnglishName => entry.2,
                };
                return Ok(Value::String(s));
            }
        }

        for table in embedded_tables {
            let entries: Vec<_> = table.iter().filter(|(c, _, _, _)| *c == country).collect();
            if !entries.is_empty() {
                let e = entries[rng.gen_range(0..entries.len())];
                let s = match field {
                    AccountingField::Code => e.1,
                    AccountingField::LocalName => e.2,
                    AccountingField::EnglishName => e.3,
                };
                return Ok(Value::String(s.to_string()));
            }
        }

        Err(DatjitError::Corpus(format!(
            "no accounting plan for country {country:?} (available: {})",
            embedded::ACCOUNTING_COUNTRIES.join(", ")
        )))
    }

    /// Sample a string field uniformly from a downloaded JSON array, if installed.
    fn sample_shared(
        &self,
        rel_path: &str,
        field: &str,
        rng: &mut dyn rand::RngCore,
    ) -> Result<Option<String>, DatjitError> {
        let raw = self.raw_cache.get(rel_path)?;
        let rows = raw.as_deref().and_then(|v| v.as_array());
        Ok(rows.and_then(|rows| sample_uniform(rows, field, rng)))
    }

    /// Call `sample` with the downloaded rows whose `field` satisfies `keep`, if there are any.
    fn with_shared_rows<T>(
        &self,
        rel_path: &str,
        field: &str,
        keep: impl Fn(&str) -> bool,
        sample: impl FnOnce(&[&serde_json::Value]) -> Option<T>,
    ) -> Result<Option<T>, DatjitError> {
        let raw = self.raw_cache.get(rel_path)?;
        let rows: Vec<&serde_json::Value> = raw
            .as_deref()
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter(|row| row.get(field).and_then(|v| v.as_str()).is_some_and(&keep))
            .collect();
        Ok(if rows.is_empty() { None } else { sample(&rows) })
    }

    /// Sample a string field from a shared JSON array, falling back to an embedded tuple table.
    fn sample_shared_or_pair<T: PairFields>(
        &self,
        rel_path: &str,
        field: &str,
        pairs: &[T],
        pick_second: bool,
        rng: &mut dyn rand::RngCore,
    ) -> Result<Value, DatjitError> {
        Ok(match self.sample_shared(rel_path, field, rng)? {
            Some(val) => Value::String(val),
            None => pick_pair(pairs, pick_second, rng),
        })
    }

    /// Sample a job title from `shared/job_titles.json`, supporting both a JSON array
    /// of objects/strings and a `JobCorpus { occupations, alternate_titles }` object.
    fn sample_job_title_from_corpus(
        &self,
        rng: &mut dyn rand::RngCore,
    ) -> Result<Option<String>, DatjitError> {
        let raw = self.raw_cache.get_value("shared/job_titles.json")?;
        Ok(raw.and_then(|raw| sample_job_title(&raw, rng)))
    }

    /// Sample `key` (`person.first` or `person.last`) for `locale`, then for `en-US`.
    fn sample_name_from_corpus(
        &self,
        locale: &str,
        key: &str,
        rng: &mut dyn rand::RngCore,
    ) -> Result<Option<String>, DatjitError> {
        match self.sample_overlay(locale, key, rng)? {
            Some(name) => Ok(Some(name)),
            None => self.sample_overlay("en-US", key, rng),
        }
    }

    fn first_name(&self, locale: &str, rng: &mut dyn rand::RngCore) -> Result<String, DatjitError> {
        let name = self.sample_name_from_corpus(locale, "person.first", rng)?;
        Ok(name.unwrap_or_else(|| sample_first_name(rng).to_string()))
    }

    fn last_name(&self, locale: &str, rng: &mut dyn rand::RngCore) -> Result<String, DatjitError> {
        let name = self.sample_name_from_corpus(locale, "person.last", rng)?;
        Ok(name.unwrap_or_else(|| pick(embedded::LAST_NAMES, rng).to_string()))
    }

    fn area_code(&self, locale: &str, rng: &mut dyn rand::RngCore) -> Result<String, DatjitError> {
        let code = self.sample_overlay(locale, "phone.area_codes", rng)?;
        Ok(code.unwrap_or_else(|| pick(embedded::PHONE_AREA_CODES, rng).to_string()))
    }

    /// Sample a built-in semantic type, or return `None` when `full` is not one.
    fn sample_builtin(
        &self,
        semantic: &SemanticType,
        full: &str,
        locale: &str,
        rng: &mut dyn rand::RngCore,
    ) -> Result<Option<Value>, DatjitError> {
        let val = match full {
            // ── Person ──────────────────────────────────────────────
            "person.full" => {
                let first = self.first_name(locale, rng)?;
                let last = self.last_name(locale, rng)?;
                Value::String(format!("{first} {last}"))
            }
            "person.first" => Value::String(self.first_name(locale, rng)?),
            "person.last" => Value::String(self.last_name(locale, rng)?),
            "person.username" => {
                let handle = pick(embedded::PERSON_USERNAMES, rng);
                let num = rng.gen_range(1..999);
                Value::String(format!("{handle}{num}"))
            }
            "person.prefix" => pick_value(embedded::PERSON_PREFIXES, rng),
            "person.suffix" => pick_value(embedded::PERSON_SUFFIXES, rng),
            "person.gender" => Value::String(pick(embedded::GENDERS, rng).to_string()),
            "person.dob" => {
                let year = rng.gen_range(1950..=2005);
                let month = rng.gen_range(1..=12);
                let day = rng.gen_range(1..=28);
                Value::Date(format!("{year:04}-{month:02}-{day:02}"))
            }
            "person.age" => Value::Int(rng.gen_range(18..=85)),
            "person.bio" => pick_value(embedded::PERSON_BIOS, rng),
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
                let first = self.first_name(locale, rng)?.to_lowercase();
                let last = self.last_name(locale, rng)?.to_lowercase();
                let domain = self
                    .sample_overlay(locale, "email_domains", rng)?
                    .unwrap_or_else(|| pick_email_domain(rng).to_string());
                Value::String(format!("{first}.{last}@{domain}"))
            }

            // ── Phone ───────────────────────────────────────────────
            "phone" => {
                let area = self.area_code(locale, rng)?;
                let ex = pick_phone_exchange(rng);
                let num = rng.gen_range(1000..9999);
                Value::String(format!("+1-{area}-{ex}-{num}"))
            }
            "phone.mobile" | "phone.landline" => {
                let area = self.area_code(locale, rng)?;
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
                let num = rng.gen_range(100..9999);
                let street = pick(embedded::STREET_NAMES, rng);
                let suffix = pick(embedded::STREET_SUFFIXES, rng);
                Value::String(format!("{num} {street} {suffix}"))
            }
            // City, state and ZIP code all come from the United States.
            "address.city" => {
                let city = self.with_shared_rows(
                    "en-US/cities.json",
                    "country",
                    |country| country == "US",
                    |rows| sample_weighted_by(rows, "population", "name", rng),
                )?;
                Value::String(city.unwrap_or_else(|| pick_city(rng).0.to_string()))
            }
            "address.state" => {
                let state = self.with_shared_rows(
                    "shared/admin1.json",
                    "country",
                    |country| country == "US",
                    |rows| sample_uniform(rows, "name", rng),
                )?;
                Value::String(state.unwrap_or_else(|| pick_city(rng).1.to_string()))
            }
            "address.zip" => {
                let zip = self.sample_shared("en-US/postal_codes.json", "zip", rng)?;
                Value::String(zip.unwrap_or_else(|| pick_city(rng).2.to_string()))
            }
            "address.country" => {
                let country = self.sample_shared("shared/countries.json", "name", rng)?;
                Value::String(country.unwrap_or_else(|| pick(embedded::COUNTRIES, rng).to_string()))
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
                let tz = self.sample_shared("shared/timezones.json", "timezone", rng)?;
                Value::String(tz.unwrap_or_else(|| pick_city(rng).3.to_string()))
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
                // Unused draw: keeps later values of existing schemas unchanged.
                let _ = rng.gen_range(10..99);
                let check = iban_check_digits("GB", &format!("{bank}{account}"));
                Value::String(format!("GB{check:02}{bank}{account}"))
            }

            // ── SWIFT ───────────────────────────────────────────────
            "swift" => {
                let bank: String = (0..4).map(|_| rng.gen_range(b'A'..=b'Z') as char).collect();
                let mut letter = || usize::from(rng.gen_range(b'A'..=b'Z') - b'A');
                let roll = letter() * 26 + letter();
                let country = embedded::COUNTRY_CODES[roll * embedded::COUNTRY_CODES.len() / 676];
                let location: String = (0..2).map(|_| rng.gen_range(b'0'..=b'9') as char).collect();
                Value::String(format!("{bank}{country}{location}"))
            }

            // ── Text ────────────────────────────────────────────────
            "text.word" => pick_value(embedded::WORDS, rng),
            "text.sentence" | "text.sentences" => pick_value(embedded::TEXT_SENTENCES, rng),
            "text.paragraph" => pick_value(embedded::TEXT_PARAGRAPHS, rng),
            "text.paragraphs" => {
                let count = semantic
                    .params
                    .first()
                    .and_then(|p| p.parse::<usize>().ok())
                    .unwrap_or(3);
                let paragraphs = (0..count)
                    .map(|_| {
                        let overlay = self.sample_overlay(locale, "text.paragraphs", rng)?;
                        Ok(overlay
                            .unwrap_or_else(|| pick(embedded::TEXT_PARAGRAPHS, rng).to_string()))
                    })
                    .collect::<Result<Vec<String>, DatjitError>>()?;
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
                let adj = pick(embedded::PRODUCT_ADJECTIVES, rng);
                let mat = pick(embedded::PRODUCT_MATERIALS, rng);
                let noun = pick(embedded::PRODUCT_NOUNS, rng);
                Value::String(format!("{adj} {mat} {noun}"))
            }
            "product.description" => pick_value(embedded::PRODUCT_DESCRIPTIONS, rng),
            "product.sku" => Value::String(gen_sku(rng)),

            // ── Company ─────────────────────────────────────────────
            "company.name" => match self.sample_shared("shared/companies.json", "name", rng)? {
                Some(name) => Value::String(name),
                None => {
                    let prefix = pick(embedded::COMPANY_PREFIXES, rng);
                    let core = pick(embedded::COMPANY_CORES, rng);
                    let suffix = pick(embedded::COMPANY_SUFFIXES, rng);
                    Value::String(format!("{prefix} {core} {suffix}"))
                }
            },
            "company.industry" => {
                let industry = self.with_shared_rows(
                    "shared/companies.json",
                    "industry",
                    |industry| !industry.is_empty(),
                    |rows| sample_uniform(rows, "industry", rng),
                )?;
                Value::String(
                    industry.unwrap_or_else(|| pick(embedded::INDUSTRIES, rng).to_string()),
                )
            }
            "company.catch_phrase" => {
                let verb = pick(embedded::CATCH_PHRASE_VERBS, rng);
                let adj = pick(embedded::CATCH_PHRASE_ADJECTIVES, rng);
                let noun = pick(embedded::CATCH_PHRASE_NOUNS, rng);
                Value::String(format!("{verb} {adj} {noun}."))
            }

            // ── Job ─────────────────────────────────────────────────
            "job.title" => match self.sample_job_title_from_corpus(rng)? {
                Some(title) => Value::String(title),
                None => pick_pair(embedded::JOB_TITLES, false, rng),
            },
            // The downloaded corpus has SOC codes, not departments.
            "job.department" => pick_pair(embedded::JOB_TITLES, true, rng),

            // ── Color ───────────────────────────────────────────────
            "color.name" => pick_pair(embedded::COLOR_NAMES, false, rng),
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
                let (ext, _) = embedded::FILE_TYPES[rng.gen_range(0..embedded::FILE_TYPES.len())];
                Value::String(format!(".{ext}"))
            }
            "file.mime" => self.sample_shared_or_pair(
                "shared/mime_types.json",
                "mime_type",
                embedded::FILE_TYPES,
                true,
                rng,
            )?,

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
                Value::String(pick(embedded::ACCOUNTING_COUNTRIES, rng).to_string())
            }
            "accounting.group" => self.sample_accounting(
                semantic,
                &[1],
                &[embedded::ACCOUNTING_GROUPS],
                AccountingField::Code,
                rng,
            )?,
            "accounting.group_name" => self.sample_accounting(
                semantic,
                &[1],
                &[embedded::ACCOUNTING_GROUPS],
                AccountingField::LocalName,
                rng,
            )?,
            "accounting.group_name_en" => self.sample_accounting(
                semantic,
                &[1],
                &[embedded::ACCOUNTING_GROUPS],
                AccountingField::EnglishName,
                rng,
            )?,
            "accounting.subgroup" => self.sample_accounting(
                semantic,
                &[2],
                &[embedded::ACCOUNTING_SUBGROUPS],
                AccountingField::Code,
                rng,
            )?,
            "accounting.subgroup_name" => self.sample_accounting(
                semantic,
                &[2],
                &[embedded::ACCOUNTING_SUBGROUPS],
                AccountingField::LocalName,
                rng,
            )?,
            "accounting.subgroup_name_en" => self.sample_accounting(
                semantic,
                &[2],
                &[embedded::ACCOUNTING_SUBGROUPS],
                AccountingField::EnglishName,
                rng,
            )?,
            "accounting.account" => self.sample_accounting(
                semantic,
                &[3, 4],
                &[
                    embedded::ACCOUNTING_ACCOUNTS,
                    embedded::ACCOUNTING_ACCOUNTS_4,
                ],
                AccountingField::Code,
                rng,
            )?,
            "accounting.account_name" => self.sample_accounting(
                semantic,
                &[3, 4],
                &[
                    embedded::ACCOUNTING_ACCOUNTS,
                    embedded::ACCOUNTING_ACCOUNTS_4,
                ],
                AccountingField::LocalName,
                rng,
            )?,
            "accounting.account_name_en" => self.sample_accounting(
                semantic,
                &[3, 4],
                &[
                    embedded::ACCOUNTING_ACCOUNTS,
                    embedded::ACCOUNTING_ACCOUNTS_4,
                ],
                AccountingField::EnglishName,
                rng,
            )?,
            "accounting.account_full" => self.sample_accounting(
                semantic,
                &[5, 4, 3],
                &[
                    embedded::ACCOUNTING_ACCOUNTS_5,
                    embedded::ACCOUNTING_ACCOUNTS_4,
                    embedded::ACCOUNTING_ACCOUNTS,
                ],
                AccountingField::Code,
                rng,
            )?,
            "accounting.account_full_name" => self.sample_accounting(
                semantic,
                &[5, 4, 3],
                &[
                    embedded::ACCOUNTING_ACCOUNTS_5,
                    embedded::ACCOUNTING_ACCOUNTS_4,
                    embedded::ACCOUNTING_ACCOUNTS,
                ],
                AccountingField::LocalName,
                rng,
            )?,

            // ── ERP domain types (Odoo corpus) ──────────────────────
            "erp.payment_term" => Value::String(
                self.sample_shared("shared/erp_payment_terms.json", "name", rng)?
                    .unwrap_or_else(|| pick(embedded::ERP_PAYMENT_TERMS, rng).to_string()),
            ),
            "erp.incoterm" => Value::String(
                self.sample_shared("shared/erp_incoterms.json", "code", rng)?
                    .unwrap_or_else(|| pick(embedded::ERP_INCOTERMS, rng).to_string()),
            ),
            "erp.uom" => Value::String(
                self.sample_shared("shared/erp_uom.json", "name", rng)?
                    .unwrap_or_else(|| pick(embedded::ERP_UOM, rng).to_string()),
            ),
            "erp.tax_rate" => Value::String(
                self.sample_shared("shared/erp_tax_rates.json", "name", rng)?
                    .unwrap_or_else(|| pick(embedded::ERP_TAX_RATES, rng).to_string()),
            ),
            "erp.account_type" => Value::String(pick(embedded::ERP_ACCOUNT_TYPES, rng).to_string()),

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
            "ecommerce.department" => Value::String(
                self.sample_shared("shared/instacart_departments.json", "name", rng)?
                    .unwrap_or_else(|| pick(embedded::ECOMMERCE_DEPARTMENTS, rng).to_string()),
            ),
            "ecommerce.aisle" => Value::String(
                self.sample_shared("shared/instacart_aisles.json", "name", rng)?
                    .unwrap_or_else(|| pick(embedded::ECOMMERCE_AISLES, rng).to_string()),
            ),
            "ecommerce.product_category" => Value::String(
                self.sample_shared("shared/instacart_products.json", "department", rng)?
                    .unwrap_or_else(|| pick(embedded::ECOMMERCE_DEPARTMENTS, rng).to_string()),
            ),

            // ── Taxonomy ─────────────────────────────────────────────
            "taxonomy.naics_code" => self.sample_shared_or_pair(
                "shared/naics_codes.json",
                "code",
                embedded::NAICS_CODES,
                false,
                rng,
            )?,
            "taxonomy.naics_description" => self.sample_shared_or_pair(
                "shared/naics_codes.json",
                "description",
                embedded::NAICS_CODES,
                true,
                rng,
            )?,
            "taxonomy.isic_code" => self.sample_shared_or_pair(
                "shared/isic_codes.json",
                "code",
                embedded::ISIC_CODES,
                false,
                rng,
            )?,
            "taxonomy.isic_description" => self.sample_shared_or_pair(
                "shared/isic_codes.json",
                "description",
                embedded::ISIC_CODES,
                true,
                rng,
            )?,
            "taxonomy.sic_code" => self.sample_shared_or_pair(
                "shared/sic_codes.json",
                "code",
                embedded::SIC_CODES,
                false,
                rng,
            )?,
            "taxonomy.sic_description" => self.sample_shared_or_pair(
                "shared/sic_codes.json",
                "description",
                embedded::SIC_CODES,
                true,
                rng,
            )?,
            "taxonomy.unspsc_code" => pick_pair(embedded::UNSPSC_CODES, false, rng),
            "taxonomy.unspsc_description" => pick_pair(embedded::UNSPSC_CODES, true, rng),
            "taxonomy.hs_code" => self.sample_shared_or_pair(
                "shared/hs_codes.json",
                "code",
                embedded::HS_CODES,
                false,
                rng,
            )?,
            "taxonomy.hs_description" => self.sample_shared_or_pair(
                "shared/hs_codes.json",
                "description",
                embedded::HS_CODES,
                true,
                rng,
            )?,
            "taxonomy.mcc_code" => self.sample_shared_or_pair(
                "shared/mcc_codes.json",
                "code",
                embedded::MCC_CODES,
                false,
                rng,
            )?,
            "taxonomy.mcc_description" => self.sample_shared_or_pair(
                "shared/mcc_codes.json",
                "description",
                embedded::MCC_CODES,
                true,
                rng,
            )?,
            "taxonomy.cip_code" => self.sample_shared_or_pair(
                "shared/cip_codes.json",
                "code",
                embedded::CIP_CODES,
                false,
                rng,
            )?,
            "taxonomy.cip_description" => self.sample_shared_or_pair(
                "shared/cip_codes.json",
                "title",
                embedded::CIP_CODES,
                true,
                rng,
            )?,
            "taxonomy.isced_code" => pick_pair(embedded::ISCED_CODES, false, rng),
            "taxonomy.isced_description" => pick_pair(embedded::ISCED_CODES, true, rng),
            "taxonomy.elf_code" => self.sample_shared_or_pair(
                "shared/elf_codes.json",
                "code",
                embedded::ELF_CODES,
                false,
                rng,
            )?,
            "taxonomy.elf_description" => self.sample_shared_or_pair(
                "shared/elf_codes.json",
                "name",
                embedded::ELF_CODES,
                true,
                rng,
            )?,
            "taxonomy.lei_code" => self.sample_shared_or_pair(
                "shared/lei_registry.json",
                "lei",
                embedded::LEI_ENTRIES,
                false,
                rng,
            )?,
            "taxonomy.lei_name" => self.sample_shared_or_pair(
                "shared/lei_registry.json",
                "name",
                embedded::LEI_ENTRIES,
                true,
                rng,
            )?,
            "taxonomy.cofog_code" => self.sample_shared_or_pair(
                "shared/cofog_codes.json",
                "code",
                embedded::COFOG_CODES,
                false,
                rng,
            )?,
            "taxonomy.cofog_description" => self.sample_shared_or_pair(
                "shared/cofog_codes.json",
                "description",
                embedded::COFOG_CODES,
                true,
                rng,
            )?,
            "taxonomy.cpv_code" => self.sample_shared_or_pair(
                "shared/cpv_codes.json",
                "code",
                embedded::CPV_CODES,
                false,
                rng,
            )?,
            "taxonomy.cpv_description" => self.sample_shared_or_pair(
                "shared/cpv_codes.json",
                "description",
                embedded::CPV_CODES,
                true,
                rng,
            )?,
            "taxonomy.dewey_code" => pick_pair(embedded::DEWEY_CODES, false, rng),
            "taxonomy.dewey_description" => pick_pair(embedded::DEWEY_CODES, true, rng),
            "taxonomy.atc_code" => self.sample_shared_or_pair(
                "shared/atc_codes.json",
                "code",
                embedded::ATC_CODES,
                false,
                rng,
            )?,
            "taxonomy.atc_description" => self.sample_shared_or_pair(
                "shared/atc_codes.json",
                "name",
                embedded::ATC_CODES,
                true,
                rng,
            )?,
            "taxonomy.mesh_code" => self.sample_shared_or_pair(
                "shared/mesh_terms.json",
                "ui",
                embedded::MESH_TERMS,
                false,
                rng,
            )?,
            "taxonomy.mesh_description" => self.sample_shared_or_pair(
                "shared/mesh_terms.json",
                "name",
                embedded::MESH_TERMS,
                true,
                rng,
            )?,
            "taxonomy.unm49_code" => self.sample_shared_or_pair(
                "shared/un_m49.json",
                "code",
                embedded::UN_M49,
                false,
                rng,
            )?,
            "taxonomy.unm49_name" => self.sample_shared_or_pair(
                "shared/un_m49.json",
                "name",
                embedded::UN_M49,
                true,
                rng,
            )?,
            "taxonomy.iso3166_2_code" => self.sample_shared_or_pair(
                "shared/iso_3166_2.json",
                "code",
                embedded::ISO_3166_2,
                false,
                rng,
            )?,
            "taxonomy.iso3166_2_name" => self.sample_shared_or_pair(
                "shared/iso_3166_2.json",
                "name",
                embedded::ISO_3166_2,
                true,
                rng,
            )?,
            "taxonomy.swift_code" => pick_pair(embedded::SWIFT_BICS, false, rng),
            "taxonomy.swift_bank" => pick_pair(embedded::SWIFT_BICS, true, rng),
            "taxonomy.ncbi_code" => self.sample_shared_or_pair(
                "shared/ncbi_taxonomy.json",
                "taxon_id",
                embedded::NCBI_TAXONOMY,
                false,
                rng,
            )?,
            "taxonomy.ncbi_name" => self.sample_shared_or_pair(
                "shared/ncbi_taxonomy.json",
                "scientific_name",
                embedded::NCBI_TAXONOMY,
                true,
                rng,
            )?,
            "taxonomy.ipcc_code" => pick_pair(embedded::IPCC_CATEGORIES, false, rng),
            "taxonomy.ipcc_description" => pick_pair(embedded::IPCC_CATEGORIES, true, rng),

            _ => return Ok(None),
        };
        Ok(Some(val))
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
                // A broken file is listed too: using the key then reports what is wrong.
                if valid_overlay_key(&key)
                    && !matches!(self.load_overlay_entries(&self.locale, &key), Ok(None))
                {
                    discovered.insert(key);
                }
            }
        }
        discovered.into_iter().collect()
    }
}

fn sample_job_title(raw: &serde_json::Value, rng: &mut dyn rand::RngCore) -> Option<String> {
    match raw {
        serde_json::Value::Array(arr) => {
            if arr.is_empty() {
                return None;
            }
            let idx = rng.gen_range(0..arr.len());
            match &arr[idx] {
                serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
                obj => obj
                    .get("title")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(String::from),
            }
        }
        serde_json::Value::Object(map) => {
            let mut titles: Vec<&str> = Vec::new();
            for section in ["occupations", "alternate_titles"] {
                if let Some(arr) = map.get(section).and_then(|v| v.as_array()) {
                    for item in arr {
                        if let Some(title) = item
                            .get("title")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                        {
                            titles.push(title);
                        }
                    }
                }
            }
            if titles.is_empty() {
                return None;
            }
            Some(titles[rng.gen_range(0..titles.len())].to_string())
        }
        _ => None,
    }
}

#[derive(Clone, Copy)]
enum AccountingField {
    Code,
    LocalName,
    EnglishName,
}

trait PairFields {
    fn first(&self) -> &str;
    fn second(&self) -> &str;
}

impl PairFields for (&str, &str) {
    fn first(&self) -> &str {
        self.0
    }
    fn second(&self) -> &str {
        self.1
    }
}

impl PairFields for (&str, &str, &str) {
    fn first(&self) -> &str {
        self.0
    }
    fn second(&self) -> &str {
        self.1
    }
}

impl PairFields for (&str, &str, &str, &str) {
    fn first(&self) -> &str {
        self.0
    }
    fn second(&self) -> &str {
        self.1
    }
}

/// Sample from a JSON array weighted by a numeric field (e.g. `population`),
/// returning the value of the given `name_field`.
fn sample_weighted_by(
    arr: &[&serde_json::Value],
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

/// Sample uniformly from a JSON array, returning the value of `field` as a string
/// (supporting both JSON strings and JSON numbers such as integer `taxon_id`).
fn sample_uniform<V: std::borrow::Borrow<serde_json::Value>>(
    arr: &[V],
    field: &str,
    rng: &mut dyn rand::RngCore,
) -> Option<String> {
    if arr.is_empty() {
        return None;
    }
    let idx = rng.gen_range(0..arr.len());
    match arr[idx].borrow().get(field) {
        Some(serde_json::Value::String(s)) => Some(s.clone()),
        Some(serde_json::Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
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
        // `text.paragraphs(n)` joins several entries, so it reads its overlay itself.
        if full != "text.paragraphs" {
            if let Some(val) = self.sample_overlay(locale, &full, rng)? {
                return Ok(Value::String(val));
            }
        }
        self.sample_builtin(semantic, &full, locale, rng)?
            .ok_or_else(|| DatjitError::Corpus(format!("no corpus data for semantic type: {full}")))
    }

    /// `en-US`, which the embedded data is for, and every locale with overlay files.
    fn available_locales(&self) -> Vec<String> {
        let mut locales = BTreeSet::new();
        locales.insert("en-US".to_string());
        let dirs = self
            .overlay_dir
            .iter()
            .filter_map(|d| std::fs::read_dir(d).ok());
        for entry in dirs.flat_map(|entries| entries.flatten()) {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let has_data = std::fs::read_dir(entry.path()).is_ok_and(|files| {
                files
                    .flatten()
                    .any(|f| f.path().extension().is_some_and(|e| e == "json"))
            });
            if has_data && valid_locale(&name) && !matches!(name.as_str(), "data" | "shared") {
                locales.insert(name);
            }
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
        EMBEDDED_KEYS.contains(&key)
            || embedded_entries(key).is_some()
            // A broken overlay counts, so that using it reports what is wrong with it.
            || !matches!(self.load_overlay_entries(&self.locale, key), Ok(None))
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
        if let Some(entries) = self.load_overlay_entries(effective_locale, key)? {
            return Ok((*entries).clone());
        }
        embedded_entries(key)
            .ok_or_else(|| DatjitError::Corpus(format!("unknown corpus key: {key}")))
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
        if let Some(val) = self.sample_overlay(effective_locale, key, rng)? {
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
        let normalized = canonical_semantic_key(key);

        let semantic = if let Some((cat, sub)) = normalized.split_once('.') {
            SemanticType::new(cat, sub)
        } else {
            SemanticType::new(normalized, "")
        };
        self.sample_builtin(&semantic, normalized, effective_locale, rng)
    }
}

/// Unified bidirectional alias table mapping `(canonical_semantic_key, dataset_key)`.
const KEY_ALIASES: &[(&str, &str)] = &[
    ("person.first", "person.first_names"),
    ("person.last", "person.last_names"),
    ("person.bio", "person.bios"),
    ("person.username", "person.usernames"),
    ("person.prefix", "person.prefixes"),
    ("person.suffix", "person.suffixes"),
    ("address.country", "address.countries"),
    ("address.city", "address.cities"),
    ("address.state", "address.states"),
    ("address.street", "address.streets"),
    ("address.zip", "address.zip_prefixes"),
    ("company.name", "company.names"),
    ("company.industry", "company.industries"),
    ("company.catch_phrase", "company.catch_phrases"),
    ("job.title", "job.titles"),
    ("job.department", "job.departments"),
    ("color.name", "color.names"),
    ("file.extension", "file.extensions"),
    ("file.mime", "mime.types"),
    ("email.domains", "email_domains"),
    ("phone.area_codes", "phone_area_codes"),
    ("text.sentence", "text.sentences"),
    ("text.paragraph", "text.paragraphs"),
    ("text.word", "text.words"),
    ("product.description", "product.descriptions"),
    ("product.title", "product.titles"),
    ("timezone", "timezones"),
];

fn alias_for_key(key: &str) -> Option<&'static str> {
    for &(semantic, dataset) in KEY_ALIASES {
        if key == semantic {
            return Some(dataset);
        }
        if key == dataset {
            return Some(semantic);
        }
    }
    None
}

fn canonical_semantic_key(key: &str) -> &str {
    for &(semantic, dataset) in KEY_ALIASES {
        if key == dataset {
            return semantic;
        }
    }
    key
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

/// Embedded entries of `key` or its alias.
fn embedded_entries(key: &str) -> Option<Vec<CorpusEntry>> {
    embedded_entries_for_key(key).or_else(|| alias_for_key(key).and_then(embedded_entries_for_key))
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

fn pick_value(items: &[&str], rng: &mut dyn rand::RngCore) -> Value {
    Value::String(pick(items, rng).to_string())
}

/// First or second column of a random row of `pairs`.
fn pick_pair<T: PairFields>(pairs: &[T], pick_second: bool, rng: &mut dyn rand::RngCore) -> Value {
    let pair = &pairs[rng.gen_range(0..pairs.len())];
    let text = if pick_second {
        pair.second()
    } else {
        pair.first()
    };
    Value::String(text.to_string())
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

/// Generate a Luhn-valid number with the length and prefix of a random card network.
fn gen_credit_card(rng: &mut dyn rand::RngCore) -> String {
    let (network, prefix) =
        embedded::CREDIT_CARD_TYPES[rng.gen_range(0..embedded::CREDIT_CARD_TYPES.len())];
    let mut digits: Vec<u8> = vec![prefix.as_bytes()[0] - b'0'];
    for _ in 1..15 {
        digits.push(rng.gen_range(0..10));
    }
    match network {
        // 51-55
        "mastercard" => digits[1] = 1 + digits[1] % 5,
        // 34 or 37, with 15 digits in total
        "amex" => {
            digits[1] = if digits[1] < 5 { 4 } else { 7 };
            digits.pop();
        }
        // 6011 or 65
        "discover" if digits[1] < 5 => digits[1..4].copy_from_slice(&[0, 1, 1]),
        "discover" => digits[1] = 5,
        _ => {}
    }
    digits.push(luhn_check_digit(&digits));
    let s: String = digits.iter().map(|d| (b'0' + d) as char).collect();
    if network == "amex" {
        format!("{}-{}-{}", &s[..4], &s[4..10], &s[10..])
    } else {
        format!("{}-{}-{}-{}", &s[..4], &s[4..8], &s[8..12], &s[12..])
    }
}

/// ISO 13616 check digits of `country` + `bban` (ASCII letters and digits only).
fn iban_check_digits(country: &str, bban: &str) -> u32 {
    98 - iban_mod97(&format!("{bban}{country}00"))
}

/// Value modulo 97 of `text`, reading `A` to `Z` as 10 to 35 (ISO 7064 mod 97-10).
fn iban_mod97(text: &str) -> u32 {
    text.chars()
        .filter_map(|c| c.to_digit(36))
        .fold(0, |acc, v| (acc * if v > 9 { 100 } else { 10 } + v) % 97)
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

    /// 2,000 values of one semantic type drawn from one stream.
    fn many(ns: &str, tag: &str) -> Vec<String> {
        let registry = CorpusRegistry::embedded_only("en-US");
        let (st, mut r) = (SemanticType::new(ns, tag), rng());
        (0..2000)
            .map(|_| match registry.sample(&st, &mut r).unwrap() {
                Value::String(s) => s,
                other => panic!("expected String, got {other:?}"),
            })
            .collect()
    }

    #[test]
    fn test_credit_card_length_and_prefix_per_network() {
        let mut networks = BTreeSet::new();
        for card in many("credit_card", "") {
            let d: Vec<u8> = card
                .bytes()
                .filter(u8::is_ascii_digit)
                .map(|b| b - b'0')
                .collect();
            assert!(luhn_validate(&d), "{card}");
            let (network, len) = match (d[0], d[1]) {
                (4, _) => ("visa", 16),
                (5, 1..=5) => ("mastercard", 16),
                (3, 4 | 7) => ("amex", 15),
                (6, 5) => ("discover 65", 16),
                (6, 0) if d[2..4] == [1, 1] => ("discover 6011", 16),
                _ => panic!("no network issues {card}"),
            };
            assert_eq!(d.len(), len, "{card}");
            networks.insert(network);
        }
        assert_eq!(networks.len(), 5, "{networks:?}");
    }

    #[test]
    fn test_iban_check_digits() {
        // Published ISO 13616 example.
        assert_eq!(iban_check_digits("GB", "WEST12345698765432"), 82);
        for iban in many("iban", "") {
            assert!(iban.starts_with("GB") && iban.len() == 22, "{iban}");
            let rotated = format!("{}{}", &iban[4..], &iban[..4]);
            assert_eq!(iban_mod97(&rotated), 1, "{iban}");
        }
    }

    #[test]
    fn test_swift_uses_real_country_codes() {
        let mut countries = BTreeSet::new();
        for bic in many("swift", "") {
            assert_valid_bic(&bic);
            countries.insert(bic[4..6].to_string());
        }
        assert_eq!(countries.len(), embedded::COUNTRY_CODES.len());
    }

    fn assert_valid_bic(bic: &str) {
        assert_eq!(bic.len(), 8, "{bic}");
        assert!(bic[..4].bytes().all(|b| b.is_ascii_uppercase()), "{bic}");
        assert!(embedded::COUNTRY_CODES.contains(&&bic[4..6]), "{bic}");
        assert!(
            bic[6..]
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()),
            "{bic}"
        );
    }

    #[test]
    fn test_embedded_code_tables_are_well_formed() {
        let tables = [
            ("unspsc", embedded::UNSPSC_CODES, 56),
            ("isced", embedded::ISCED_CODES, 46),
            ("cpv", embedded::CPV_CODES, 45),
            ("dewey", embedded::DEWEY_CODES, 99),
            ("ipcc", embedded::IPCC_CATEGORIES, 50),
            ("swift", embedded::SWIFT_BICS, 97),
            ("iso3166_2", embedded::ISO_3166_2, 88),
        ];
        for (name, table, rows) in tables {
            assert_eq!(table.len(), rows, "{name}");
            let codes: BTreeSet<&str> = table.iter().map(|(code, _)| *code).collect();
            assert_eq!(codes.len(), rows, "duplicate code in {name}");
            assert!(table.iter().all(|(_, text)| !text.is_empty()), "{name}");
        }
        for (bic, _) in embedded::SWIFT_BICS {
            assert_valid_bic(bic);
        }
        for (lei, name, _) in embedded::LEI_ENTRIES {
            assert_eq!(lei.len(), 20, "{name}");
            assert_eq!(iban_mod97(lei), 1, "{name}");
        }
    }

    #[test]
    fn test_accounting_tables_have_no_blank_or_ragged_names() {
        for table in [
            embedded::ACCOUNTING_GROUPS,
            embedded::ACCOUNTING_SUBGROUPS,
            embedded::ACCOUNTING_ACCOUNTS,
            embedded::ACCOUNTING_ACCOUNTS_4,
            embedded::ACCOUNTING_ACCOUNTS_5,
        ] {
            for (country, code, local, english) in table {
                for name in [local, english] {
                    assert!(!name.is_empty(), "{country} {code}");
                    assert_eq!(name.trim(), *name, "{country} {code}");
                    assert!(!name.contains("  "), "{country} {code}");
                }
            }
        }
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
        let arr: Vec<_> = huge.as_array().unwrap().iter().collect();
        let mut r = rng();
        assert_eq!(sample_weighted_by(&arr, "weight", "name", &mut r), None);
        assert_eq!(sample_weighted_by(&arr, "population", "name", &mut r), None);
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

    /// Registry for a corpus directory with the given `(relative path, content)` files.
    fn registry_with(files: &[(&str, &str)]) -> (tempfile::TempDir, CorpusRegistry) {
        let dir = tempfile::tempdir().unwrap();
        for (name, content) in files {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        let registry = CorpusRegistry::with_overlay_dir("en-US", dir.path());
        (dir, registry)
    }

    fn sample_key(registry: &CorpusRegistry, key: &str) -> Result<Option<Value>, DatjitError> {
        registry.sample_key(key, &mut rng())
    }

    #[test]
    fn test_overlay_overrides_every_kind_of_builtin() {
        for (ns, tag) in [
            ("iban", ""),
            ("person", "full"),
            ("person", "gender"),
            ("address", "full"),
            ("company", "name"),
            ("file", "mime"),
            ("erp", "uom"),
            ("ecommerce", "aisle"),
            ("taxonomy", "swift_code"),
            ("accounting", "group"),
        ] {
            let st = SemanticType::new(ns, tag);
            let file = format!("data/{}.json", st.full_name());
            let (_dir, registry) = registry_with(&[(&file, r#"["mine"]"#)]);
            assert_eq!(
                registry.sample(&st, &mut rng()).unwrap(),
                Value::String("mine".into()),
                "{file}"
            );
        }
    }

    #[test]
    fn test_overlay_directory_order_beats_alias_order() {
        let ordered = [
            "en-US/company_names.json",
            "company.name.json",
            "data/company_names.json",
            "shared/company.name.json",
        ];
        for first in 0..ordered.len() {
            let files: Vec<(&str, String)> = ordered[first..]
                .iter()
                .map(|f| (*f, format!("[{f:?}]")))
                .collect();
            let files: Vec<(&str, &str)> = files.iter().map(|(f, c)| (*f, c.as_str())).collect();
            let (_dir, registry) = registry_with(&files);
            for key in ["company.name", "company.names"] {
                assert_eq!(
                    sample_key(&registry, key).unwrap(),
                    Some(Value::String(ordered[first].into())),
                    "{key}"
                );
            }
        }
    }

    #[test]
    fn test_user_names_beat_downloaded_names() {
        let (_dir, registry) = registry_with(&[
            ("en-US/person_first.json", r#"[{"name": "Downloaded"}]"#),
            ("data/person.first_names.json", r#"["Mine"]"#),
        ]);
        assert_eq!(
            sample_key(&registry, "person.first").unwrap(),
            Some(Value::String("Mine".into()))
        );
    }

    /// A file of this name in a corpus directory may hold cash flow categories.
    #[test]
    fn test_account_types_ignore_an_installed_file() {
        let file = r#"[{"name": "Operating Activities"}]"#;
        let (_dir, registry) = registry_with(&[("shared/erp_account_types.json", file)]);
        let sampled = sample_key(&registry, "erp.account_type").unwrap();
        assert!(sampled.is_some());
        assert_ne!(sampled, Some(Value::String("Operating Activities".into())));
    }

    /// `corpus update` has no source for these types.
    #[test]
    fn test_types_without_a_source_use_embedded_installed_and_own_data() {
        for (key, file, field) in [
            ("taxonomy.sic_code", "sic_codes", "code"),
            ("taxonomy.sic_description", "sic_codes", "description"),
            ("taxonomy.cip_code", "cip_codes", "code"),
            ("taxonomy.cip_description", "cip_codes", "title"),
            ("taxonomy.elf_code", "elf_codes", "code"),
            ("taxonomy.elf_description", "elf_codes", "name"),
            ("taxonomy.cpv_code", "cpv_codes", "code"),
            ("taxonomy.cpv_description", "cpv_codes", "description"),
            ("taxonomy.mesh_code", "mesh_terms", "ui"),
            ("taxonomy.mesh_description", "mesh_terms", "name"),
            ("erp.tax_rate", "erp_tax_rates", "name"),
            ("ecommerce.aisle", "instacart_aisles", "name"),
            ("ecommerce.department", "instacart_departments", "name"),
            (
                "ecommerce.product_category",
                "instacart_products",
                "department",
            ),
        ] {
            let sampled = |files: &[(&str, &str)]| {
                let (_dir, registry) = registry_with(files);
                match sample_key(&registry, key).unwrap() {
                    Some(Value::String(text)) => text,
                    other => panic!("{key}: {other:?}"),
                }
            };
            let embedded = sampled(&[]);
            assert!(!embedded.is_empty(), "{key}");
            let installed = format!("shared/{file}.json");
            let installed = (
                installed.as_str(),
                &*format!(r#"[{{"{field}": "Installed"}}]"#),
            );
            assert_eq!(sampled(&[installed]), "Installed", "{key}");
            let own = format!("data/{key}.json");
            assert_eq!(sampled(&[installed, (&own, r#"["Own"]"#)]), "Own", "{key}");
        }
    }

    #[test]
    fn test_only_en_us_name_files_count_as_downloaded() {
        let (_dir, registry) = registry_with(&[
            ("es-ES/person_first.json", r#"["Lucía"]"#),
            ("en-US/person_first.json", r#"["Mary"]"#),
            ("data/person.first.json", r#"["Mine"]"#),
        ]);
        for (locale, name) in [("es-ES", "Lucía"), ("en-US", "Mine"), ("fr-FR", "Mine")] {
            let sampled = registry.sample_key_for_locale("person.first", locale, &mut rng());
            assert_eq!(
                sampled.unwrap(),
                Some(Value::String(name.into())),
                "{locale}"
            );
        }
    }

    #[test]
    fn test_broken_corpus_files_are_errors() {
        for (file, content, key) in [
            ("data/custom.widget.json", "[\"a\",", "custom.widget"),
            ("data/custom.widget.json", "{}", "custom.widget"),
            ("data/custom.widget.json", "[]", "custom.widget"),
            ("data/person.first.json", "<html>", "person.first"),
            ("en-US/person_last.json", "<html>", "person.full"),
            ("en-US/cities.json", "<html>", "address.city"),
            ("shared/airports.json", "<html>", "airports"),
            ("shared/job_titles.json", "<html>", "job.title"),
            ("shared/naics_codes.json", "<html>", "taxonomy.naics_code"),
        ] {
            let (_dir, registry) = registry_with(&[(file, content)]);
            let err = sample_key(&registry, key).unwrap_err().to_string();
            assert!(err.contains(file), "{key}: {err}");
            assert_eq!(err.matches("Corpus error").count(), 1, "{err}");
        }

        let (_dir, registry) = registry_with(&[("data/custom.widget.json", "nope")]);
        assert!(registry.has("custom.widget"));
        assert!(registry.keys().contains(&"custom.widget".to_string()));
        assert!(registry.list("en-US", "custom.widget").is_err());
    }

    #[test]
    fn test_downloaded_city_matches_country_of_states_and_zips() {
        let (_dir, registry) = registry_with(&[(
            "en-US/cities.json",
            r#"[{"name": "Tokyo", "country": "JP", "population": 9000000},
                {"name": "Boise", "country": "US", "population": 10}]"#,
        )]);
        let mut r = rng();
        for _ in 0..50 {
            let city = registry
                .sample(&SemanticType::new("address", "city"), &mut r)
                .unwrap();
            assert_eq!(city, Value::String("Boise".into()));
        }
    }

    #[test]
    fn test_mime_types_come_from_the_downloaded_file() {
        let (_dir, registry) = registry_with(&[(
            "shared/mime_types.json",
            r#"[{"mime_type": "application/x-mine", "extensions": []}]"#,
        )]);
        assert_eq!(
            sample_key(&registry, "file.mime").unwrap(),
            Some(Value::String("application/x-mine".into()))
        );
    }

    #[test]
    fn test_unknown_accounting_country_is_an_error() {
        let registry = CorpusRegistry::embedded_only("en-US");
        for tag in ["group", "subgroup_name", "account_name_en", "account_full"] {
            for country in embedded::ACCOUNTING_COUNTRIES {
                let mut st = SemanticType::new("accounting", tag);
                st.params = vec![country.to_string()];
                assert!(registry.sample(&st, &mut rng()).is_ok(), "{tag} {country}");
            }
            let mut st = SemanticType::new("accounting", tag);
            st.params = vec!["XX".into()];
            let err = registry.sample(&st, &mut rng()).unwrap_err().to_string();
            assert!(err.contains("\"XX\"") && err.contains("DE"), "{err}");
        }
    }

    #[test]
    fn test_job_corpus_object_and_ncbi_integer_taxon_id_and_address_zip_list() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared");
        std::fs::create_dir_all(&shared).unwrap();

        // JobCorpus object format ({ occupations, alternate_titles })
        std::fs::write(
            shared.join("job_titles.json"),
            r#"{
                "occupations": [{"soc_code": "15-1252", "title": "Software Developer", "description": "Builds software"}],
                "alternate_titles": [{"soc_code": "15-1252", "title": "Systems Architect"}]
            }"#,
        )
        .unwrap();

        // NCBI taxonomy with integer taxon_id
        std::fs::write(
            shared.join("ncbi_taxonomy.json"),
            r#"[{"taxon_id": 9606, "scientific_name": "Homo sapiens"}]"#,
        )
        .unwrap();

        let registry = CorpusRegistry::with_overlay_dir("en-US", dir.path());
        let mut r = rng();

        let job = registry
            .sample(&SemanticType::new("job", "title"), &mut r)
            .unwrap();
        assert!(
            job == Value::String("Software Developer".into())
                || job == Value::String("Systems Architect".into()),
            "unexpected job title: {job:?}"
        );

        let tax = registry
            .sample(&SemanticType::new("taxonomy", "ncbi_code"), &mut r)
            .unwrap();
        assert_eq!(tax, Value::String("9606".into()));

        // Embedded fallback checks alias_for_key for `address.zip` -> `address.zip_prefixes`
        let embedded_only = CorpusRegistry::embedded_only("en-US");
        assert!(embedded_only.has("address.zip"));
        let zips = embedded_only.list("en-US", "address.zip").unwrap();
        assert!(!zips.is_empty());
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
