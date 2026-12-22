//! Download public reference datasets into a corpus directory.
//!
//! Each dataset is one `Source`: where it comes from, the file it becomes, and a function
//! that turns the download into JSON rows. Everything else happens in one place here. A
//! source that fails, or that yields suspiciously little, leaves its installed file alone.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::Duration;

use datjit_core::error::DatjitError;
use serde_json::{json, Value as Json};

use crate::fetch::{cell, corpus_error, csv_table, parse_json, str_at, xml_records, Fetcher};
use crate::install::Staging;
use crate::overlay::reason;

pub use crate::status::{
    check_corpus_status, check_corpus_status_in, default_corpus_dir, CorpusStatus,
};

/// Timeout for connecting and for each read.
const TIMEOUT: Duration = Duration::from_secs(120);

/// Report of what was updated during a corpus update operation.
pub struct CorpusUpdateReport {
    pub files_updated: Vec<String>,
    pub files_failed: Vec<(String, String)>,
    pub total_size_bytes: u64,
}

/// Known corpus sources with their metadata.
pub struct CorpusSource {
    pub name: String,
    pub description: String,
    pub url: String,
    pub license: String,
    pub category: String,
}

/// Dataset that `corpus update` can install.
pub(crate) struct Source {
    pub(crate) name: &'static str,
    pub(crate) description: &'static str,
    pub(crate) url: &'static str,
    pub(crate) license: &'static str,
    pub(crate) category: &'static str,
    /// Installed file, relative to the corpus directory.
    pub(crate) file: &'static str,
    /// Fewest rows of a usable download. Set well below the size the dataset is known to
    /// have, or to the row limit of its builder, so that only a broken download misses it.
    pub(crate) min_rows: usize,
    /// Downloads `url` and returns an array of rows, or an object of such arrays.
    pub(crate) build: fn(&Fetcher, &str) -> Result<Json, DatjitError>,
}

const SOURCES: &[Source] = &[
    Source {
        name: "US Census First Names",
        description: "US Census Bureau 1990 first name frequency data",
        url: "https://www2.census.gov/topics/genealogy/1990surnames/",
        license: "Public Domain",
        category: "person",
        file: "en-US/person_first.json",
        min_rows: 5_000,
        build: census_first_names,
    },
    Source {
        name: "US Census Surnames",
        description: "US Census Bureau 2010 surname frequency data",
        url: "https://www2.census.gov/topics/genealogy/2010surnames/names.zip",
        license: "Public Domain",
        category: "person",
        file: "en-US/person_last.json",
        min_rows: MAX_SURNAMES,
        build: census_surnames,
    },
    Source {
        name: "GeoNames Cities",
        description: "GeoNames geographical database of cities worldwide",
        url: "https://download.geonames.org/export/dump/cities15000.zip",
        license: "CC BY 4.0",
        category: "address",
        file: "en-US/cities.json",
        min_rows: 20_000,
        build: cities,
    },
    Source {
        name: "O*NET Job Titles",
        description: "O*NET occupational titles, alternate titles, job zones and descriptions",
        url: "https://www.onetcenter.org/dl_files/database/db_28_3_text/",
        license: "CC BY 4.0",
        category: "job",
        file: "shared/job_titles.json",
        min_rows: 10_000,
        build: job_titles,
    },
    Source {
        name: "GeoNames Time Zones",
        description: "GeoNames list of IANA time zones with country and GMT offset",
        url: "https://download.geonames.org/export/dump/timeZones.txt",
        license: "CC BY 4.0",
        category: "shared",
        file: "shared/timezones.json",
        min_rows: 300,
        build: timezones,
    },
    Source {
        name: "GeoNames Countries",
        description: "GeoNames country information database",
        url: "https://download.geonames.org/export/dump/countryInfo.txt",
        license: "CC BY 4.0",
        category: "shared",
        file: "shared/countries.json",
        min_rows: 240,
        build: countries,
    },
    Source {
        name: "GeoNames Admin1 Regions",
        description: "GeoNames first-level administrative divisions",
        url: "https://download.geonames.org/export/dump/admin1CodesASCII.txt",
        license: "CC BY 4.0",
        category: "shared",
        file: "shared/admin1.json",
        min_rows: 3_000,
        build: admin1,
    },
    Source {
        name: "US Postal Codes",
        description: "GeoNames US postal/ZIP code database",
        url: "https://download.geonames.org/export/zip/US.zip",
        license: "CC BY 4.0",
        category: "address",
        file: "en-US/postal_codes.json",
        min_rows: 35_000,
        build: postal_codes,
    },
    Source {
        name: "Google Product Categories",
        description: "Google product taxonomy with IDs",
        url: "https://www.google.com/basepages/producttype/taxonomy-with-ids.en-US.txt",
        license: "Public Domain",
        category: "shared",
        file: "shared/product_categories.json",
        min_rows: 5_000,
        build: product_categories,
    },
    Source {
        name: "CLDR Currencies",
        description: "Unicode CLDR currency codes, names, symbols, and decimal digits",
        url: "https://raw.githubusercontent.com/unicode-org/cldr-json/main/cldr-json/",
        license: "Unicode License",
        category: "shared",
        file: "shared/currencies.json",
        min_rows: 150,
        build: currencies,
    },
    Source {
        name: "ISO 639 Languages",
        description: "ISO 639 language codes and names",
        url: "https://www.loc.gov/standards/iso639-2/ISO-639-2_utf-8.txt",
        license: "Public Domain",
        category: "shared",
        file: "shared/languages.json",
        min_rows: 150,
        build: languages,
    },
    Source {
        name: "IANA MIME Types",
        description: "IANA registered media types (MIME types)",
        url: "https://www.iana.org/assignments/media-types/media-types.xml",
        license: "Public Domain",
        category: "shared",
        file: "shared/mime_types.json",
        min_rows: 1_000,
        build: mime_types,
    },
    Source {
        name: "OurAirports",
        description: "OurAirports worldwide airport database",
        url: "https://davidmegginson.github.io/ourairports-data/airports.csv",
        license: "Public Domain",
        category: "shared",
        file: "shared/airports.json",
        min_rows: 2_000,
        build: airports,
    },
    Source {
        name: "OpenFlights Airlines",
        description: "OpenFlights active airline database",
        url: "https://raw.githubusercontent.com/jpatokal/openflights/master/data/airlines.dat",
        license: "Open Database License",
        category: "shared",
        file: "shared/airlines.json",
        min_rows: 500,
        build: airlines,
    },
];

pub(crate) fn all_sources() -> impl Iterator<Item = &'static Source> {
    [
        SOURCES,
        crate::updater_extra::SOURCES,
        crate::updater_github::SOURCES,
        crate::updater_odoo::SOURCES,
        crate::updater_taxonomy::SOURCES,
        crate::updater_taxonomy2::SOURCES,
        crate::updater_media::SOURCES,
        crate::updater_catalogs::SOURCES,
    ]
    .into_iter()
    .flatten()
}

/// List all known corpus sources.
pub fn known_sources() -> Vec<CorpusSource> {
    all_sources()
        .map(|s| CorpusSource {
            name: s.name.into(),
            description: s.description.into(),
            url: s.url.into(),
            license: s.license.into(),
            category: s.category.into(),
        })
        .collect()
}

/// Download every known source and install the results in `corpus_dir`.
///
/// Sources that fail are listed in the report and keep their installed file. The files that
/// succeed are installed together: if one cannot be written, none is.
pub fn update_corpus(
    corpus_dir: &Path,
    on_progress: &dyn Fn(&str),
) -> Result<CorpusUpdateReport, DatjitError> {
    let fetch = Fetcher::new(TIMEOUT, on_progress)?;
    update_from(&fetch, all_sources(), corpus_dir)
}

pub(crate) fn update_from<'s>(
    fetch: &Fetcher,
    sources: impl Iterator<Item = &'s Source>,
    corpus_dir: &Path,
) -> Result<CorpusUpdateReport, DatjitError> {
    let mut staging = Staging::new(corpus_dir)?;
    let mut report = CorpusUpdateReport {
        files_updated: Vec::new(),
        files_failed: Vec::new(),
        total_size_bytes: 0,
    };
    for source in sources {
        fetch.note(&format!("Downloading {}...", source.name));
        match build_file(fetch, source, corpus_dir) {
            Ok(content) => {
                staging.add(source.file, &content)?;
                fetch.note(&format!("  {} ({} KB)", source.file, content.len() / 1024));
                report.files_updated.push(source.file.into());
                report.total_size_bytes += content.len() as u64;
            }
            Err(e) => {
                let problem = reason(e);
                fetch.note(&format!("  FAILED: {problem}"));
                report.files_failed.push((source.name.into(), problem));
            }
        }
    }
    if report.files_updated.is_empty() {
        return Err(corpus_error("all downloads failed — no files installed"));
    }
    staging.commit()?;
    fetch.note(&format!(
        "Installed {} files to {}",
        report.files_updated.len(),
        corpus_dir.display()
    ));
    Ok(report)
}

/// New content of the file of `source`, refused if it holds too few rows.
fn build_file(fetch: &Fetcher, source: &Source, corpus_dir: &Path) -> Result<Vec<u8>, DatjitError> {
    let data = (source.build)(fetch, source.url)?;
    let rows = row_count(&data);
    if rows == 0 || rows < source.min_rows {
        return Err(corpus_error(format!(
            "download has {rows} rows, expected at least {}",
            source.min_rows
        )));
    }
    let path = corpus_dir.join(source.file);
    let installed = std::fs::read(&path)
        .ok()
        .and_then(|raw| parse_json(&raw).ok())
        .map_or(0, |data| row_count(&data));
    // Datasets do shrink a little between releases.
    if rows < installed - installed / 10 {
        return Err(corpus_error(format!(
            "download has {rows} rows, keeping the {installed} already installed \
             (delete {} to accept fewer)",
            path.display()
        )));
    }
    serde_json::to_vec_pretty(&data).map_err(|e| corpus_error(format!("encode JSON: {e}")))
}

/// Rows of an array, or of all arrays in an object.
fn row_count(data: &Json) -> usize {
    match data {
        Json::Array(rows) => rows.len(),
        Json::Object(map) => map.values().map(|v| v.as_array().map_or(0, Vec::len)).sum(),
        _ => 0,
    }
}

/// Order rows by a string field, so that a file does not depend on the upstream order.
pub(crate) fn sort_by_field(rows: &mut [Json], field: &str) {
    rows.sort_by(|a, b| a[field].as_str().cmp(&b[field].as_str()));
}

/// `row` without its `null` and `""` fields.
pub(crate) fn without_empty(mut row: Json) -> Json {
    if let Some(fields) = row.as_object_mut() {
        fields.retain(|_, value| !value.is_null() && value.as_str() != Some(""));
    }
    row
}

fn number(text: &str) -> f64 {
    text.trim().parse().unwrap_or(0.0)
}

/// Rows of `text` with at least `min_columns` tab-separated columns.
fn tsv(text: &str, min_columns: usize) -> impl Iterator<Item = Vec<&str>> {
    text.lines()
        .map(|line| line.split('\t').collect::<Vec<_>>())
        .filter(move |columns| columns.len() >= min_columns)
}

/// Refuses `text` unless its tab-separated header starts with `columns`.
fn expect_columns(text: &str, columns: &[&str]) -> Result<(), DatjitError> {
    let mut found = text.lines().next().unwrap_or("").split('\t').map(str::trim);
    for column in columns {
        if found.next() != Some(column) {
            return Err(corpus_error(format!(
                "download has no `{column}` column where expected"
            )));
        }
    }
    Ok(())
}

fn by_weight(mut rows: Vec<(f64, Json)>) -> Vec<Json> {
    rows.sort_by(|a, b| b.0.total_cmp(&a.0));
    rows.into_iter().map(|(_, row)| row).collect()
}

/// Census lines look like `MARY           2.629  2.629      1`: name, frequency in percent,
/// cumulative frequency, rank.
fn census_first_names(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let mut rows = Vec::new();
    for gender in ["female", "male"] {
        let text = fetch.text(&format!("{url}dist.{gender}.first"))?;
        for line in text.lines() {
            let mut columns = line.split_whitespace();
            let (Some(name), Some(weight)) = (columns.next(), columns.next()) else {
                continue;
            };
            let Some(weight) = parse_non_negative_weight(weight) else {
                continue;
            };
            let row = json!({"name": title_case(name), "weight": weight, "gender": gender});
            rows.push((weight, row));
        }
    }
    Ok(by_weight(rows).into())
}

/// Parse a finite, non-negative corpus weight, rejecting `NaN`, `±inf`, and `< 0.0`.
fn parse_non_negative_weight(raw: &str) -> Option<f64> {
    let w: f64 = raw.trim().trim_matches('"').parse().ok()?;
    (w.is_finite() && w >= 0.0).then_some(w)
}

const MAX_SURNAMES: usize = 5_000;

fn census_surnames(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let text = fetch.unzip(url, |name| name.ends_with(".csv"))?;
    let (header, records) = csv_table(&text, b',')?;
    let name = Some(header.need("name")?);
    // Bearers per 100,000 people.
    let frequency = Some(header.need("prop100k")?);
    let mut rows = Vec::new();
    for record in &records {
        let name = cell(record, name);
        // "ALL OTHER NAMES" is an aggregate.
        if name.is_empty() || name.contains(' ') {
            continue;
        }
        if let Some(weight) = parse_non_negative_weight(cell(record, frequency)) {
            rows.push((weight, json!({"name": title_case(name), "weight": weight})));
        }
    }
    let mut rows = by_weight(rows);
    rows.truncate(MAX_SURNAMES);
    Ok(rows.into())
}

fn cities(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let text = fetch.unzip(url, |name| name.ends_with(".txt"))?;
    let mut rows: Vec<(u64, Json)> = tsv(&text, 18)
        .filter_map(|c| {
            let population: u64 = c[14].parse().ok().filter(|p| *p >= 15_000)?;
            let row = json!({
                "name": c[1],
                "ascii_name": c[2],
                "lat": number(c[4]),
                "lng": number(c[5]),
                "country": c[8],
                "admin1": c[10],
                "population": population,
                "timezone": c[17],
            });
            Some((population, row))
        })
        .collect();
    rows.sort_by_key(|(population, _)| std::cmp::Reverse(*population));
    Ok(rows.into_iter().map(|(_, row)| row).collect())
}

fn job_titles(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let occupations = fetch.text(&format!("{url}Occupation%20Data.txt"))?;
    let zones = fetch.text(&format!("{url}Job%20Zones.txt"))?;
    let alternates = fetch.text(&format!("{url}Alternate%20Titles.txt"))?;
    let code = "O*NET-SOC Code";
    expect_columns(&occupations, &[code, "Title", "Description"])?;
    expect_columns(&zones, &[code, "Job Zone"])?;
    expect_columns(&alternates, &[code, "Alternate Title"])?;

    let zones: HashMap<&str, u8> = tsv(&zones, 2)
        .skip(1)
        .filter_map(|c| Some((c[0], c[1].trim().parse().ok()?)))
        .collect();
    let occupations: Vec<Json> = tsv(&occupations, 3)
        .skip(1)
        .map(|c| {
            let description: String = c[2].chars().take(200).collect();
            let mut row = json!({"soc_code": c[0], "title": c[1], "description": description});
            if let Some(zone) = zones.get(c[0]) {
                row["zone"] = json!(zone);
            }
            row
        })
        .collect();
    let alternates: Vec<Json> = tsv(&alternates, 2)
        .skip(1)
        .map(|c| json!({"soc_code": c[0], "title": c[1]}))
        .collect();
    if occupations.is_empty() || alternates.is_empty() {
        return Err(corpus_error("occupations or alternate titles are empty"));
    }
    Ok(json!({"occupations": occupations, "alternate_titles": alternates}))
}

/// The third column is the GMT offset on 1 January of the year in its name.
fn timezones(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let text = fetch.text(url)?;
    expect_columns(&text, &["CountryCode", "TimeZoneId"])?;
    let zones: BTreeMap<&str, Json> = tsv(&text, 3)
        .skip(1)
        .filter(|c| c[1].contains('/'))
        .map(|c| {
            let offset = number(c[2]);
            (
                c[1],
                json!({"timezone": c[1], "country": c[0], "gmt_offset": offset}),
            )
        })
        .collect();
    Ok(zones.into_values().collect())
}

fn countries(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let text = fetch.text(url)?;
    let mut rows: Vec<(u64, Json)> = tsv(&text, 16)
        .filter(|c| !c[0].starts_with('#'))
        .map(|c| {
            let population: u64 = c[7].parse().unwrap_or(0);
            let row = json!({
                "code": c[0],
                "iso3": c[1],
                "name": c[4],
                "capital": c[5],
                "population": population,
                "continent": c[8],
                "currency_code": c[10],
                "currency_name": c[11],
                "phone_prefix": c[12],
                "languages": c[15],
            });
            (population, row)
        })
        .collect();
    rows.sort_by_key(|(population, _)| std::cmp::Reverse(*population));
    Ok(rows.into_iter().map(|(_, row)| row).collect())
}

/// Columns: code such as `US.CA`, name, ...
fn admin1(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let text = fetch.text(url)?;
    let mut regions: Vec<(&str, &str, &str)> = tsv(&text, 2)
        .filter_map(|c| {
            let (country, code) = c[0].split_once('.')?;
            Some((country, code, c[1]))
        })
        .collect();
    regions.sort_unstable();
    Ok(regions
        .into_iter()
        .map(|(country, code, name)| json!({"country": country, "code": code, "name": name}))
        .collect())
}

fn postal_codes(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let text = fetch.unzip(url, |name| {
        name.ends_with(".txt") && !name.contains("readme")
    })?;
    let mut rows: Vec<Json> = tsv(&text, 11)
        .map(|c| {
            json!({
                "zip": c[1],
                "city": c[2],
                "state": c[3],
                "state_code": c[4],
                "lat": number(c[9]),
                "lng": number(c[10]),
            })
        })
        .collect();
    sort_by_field(&mut rows, "zip");
    Ok(rows.into())
}

/// Lines look like `3237 - Animals & Pet Supplies > Live Animals`.
fn product_categories(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let text = fetch.text(url)?;
    Ok(text
        .lines()
        .filter_map(|line| {
            let (id, path) = line.split_once(" - ")?;
            let id: u32 = id.trim().parse().ok()?;
            let path = path.trim();
            let name = path.rsplit(" > ").next().unwrap_or(path);
            Some(json!({"id": id, "name": name, "path": path}))
        })
        .collect())
}

fn currencies(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let digits = fetch.json(&format!("{url}cldr-core/supplemental/currencyData.json"))?;
    let names = fetch.json(&format!("{url}cldr-numbers-full/main/en/currencies.json"))?;
    let digits = &digits["supplemental"]["currencyData"]["fractions"];
    let currencies = names
        .pointer("/main/en/numbers/currencies")
        .and_then(Json::as_object)
        .ok_or_else(|| corpus_error("CLDR data has no currencies"))?;
    let mut rows: Vec<Json> = currencies
        .iter()
        .filter(|(_, info)| !str_at(info, "/displayName").is_empty())
        .map(|(code, info)| {
            json!({
                "code": code,
                "name": info["displayName"],
                "symbol": info["symbol"].as_str().unwrap_or(code),
                "decimal_digits": str_at(&digits[code], "/_digits").parse::<u8>().unwrap_or(2),
            })
        })
        .collect();
    sort_by_field(&mut rows, "code");
    Ok(rows.into())
}

/// Columns: alpha-3 (bibliographic), alpha-3 (terminologic), alpha-2, English, French.
fn languages(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let text = fetch.text(url)?;
    let mut rows: Vec<Json> = text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(|line| line.split('|').map(str::trim).collect::<Vec<_>>())
        .filter(|c| c.len() >= 5 && !c[2].is_empty())
        .map(|c| json!({"code": c[2], "alpha3": c[0], "name": c[3]}))
        .collect();
    sort_by_field(&mut rows, "code");
    Ok(rows.into())
}

fn mime_types(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    const CATEGORIES: &[&str] = &[
        "application",
        "audio",
        "font",
        "image",
        "message",
        "model",
        "multipart",
        "text",
        "video",
    ];
    let mut rows = Vec::new();
    xml_records(&fetch.get(url)?[..], "record", |record| {
        let (category, name) = (record.parent_id.as_str(), record.text("name"));
        if CATEGORIES.contains(&category) && !name.is_empty() {
            rows.push(json!({"mime_type": format!("{category}/{name}"), "category": category}));
        }
        true
    })?;
    sort_by_field(&mut rows, "mime_type");
    Ok(rows.into())
}

fn airports(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let (header, records) = csv_table(&fetch.text(url)?, b',')?;
    let column = |name: &str| header.need(name).map(Some);
    let (iata, kind) = (column("iata_code")?, column("type")?);
    let (name, city, country) = (
        column("name")?,
        column("municipality")?,
        column("iso_country")?,
    );
    let (lat, lng) = (column("latitude_deg")?, column("longitude_deg")?);
    let mut rows: Vec<Json> = records
        .iter()
        .filter(|r| !cell(r, iata).is_empty())
        .filter(|r| matches!(cell(r, kind), "large_airport" | "medium_airport"))
        .map(|r| {
            json!({
                "iata_code": cell(r, iata),
                "name": cell(r, name),
                "city": cell(r, city),
                "country": cell(r, country),
                "lat": number(cell(r, lat)),
                "lng": number(cell(r, lng)),
                "airport_type": cell(r, kind),
            })
        })
        .collect();
    sort_by_field(&mut rows, "iata_code");
    Ok(rows.into())
}

/// Columns, without a header: id, name, alias, IATA, ICAO, callsign, country, active.
fn airlines(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let text = format!(
        "id,name,alias,iata,icao,callsign,country,active\n{}",
        fetch.text(url)?
    );
    let (_, records) = csv_table(&text, b',')?;
    let mut rows: Vec<Json> = records
        .iter()
        .filter(|r| cell(r, Some(7)) == "Y" && !matches!(cell(r, Some(3)), "" | "\\N" | "-"))
        .map(|r| {
            json!({
                "name": cell(r, Some(1)),
                "iata": cell(r, Some(3)),
                "icao": cell(r, Some(4)),
                "country": cell(r, Some(6)),
            })
        })
        .collect();
    sort_by_field(&mut rows, "iata");
    Ok(rows.into())
}

fn title_case(s: &str) -> String {
    let lower = s.to_lowercase();
    let mut chars = lower.chars();
    match chars.next() {
        None => String::new(),
        Some(c) => c.to_uppercase().to_string() + chars.as_str(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_title_case() {
        assert_eq!(title_case("SMITH"), "Smith");
        assert_eq!(title_case("GARCIA"), "Garcia");
        assert_eq!(title_case("o'brien"), "O'brien");
        assert_eq!(title_case(""), "");
    }

    #[test]
    fn test_parse_census_weight_rejects_non_finite_and_negative() {
        assert_eq!(parse_non_negative_weight("2.629"), Some(2.629));
        assert!(parse_non_negative_weight("0.0").is_some());
        for bad in ["-0.1", "-1.5", "NaN", "inf", ""] {
            assert!(parse_non_negative_weight(bad).is_none(), "{bad}");
        }
    }
}
