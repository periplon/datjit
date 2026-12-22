//! Classification codes for industry, trade and government, and the registry of legal entities.
//!
//! Other classifications have no source here; their tables are compiled in (see
//! [`crate::embedded`]).

use datjit_core::error::DatjitError;
use serde_json::{json, Value as Json};

use crate::fetch::{cell, csv_table, str_at, Fetcher};
use crate::updater::Source;

const LEI_PAGES: usize = 50;

pub(crate) const SOURCES: &[Source] = &[
    Source {
        name: "NAICS Industry Codes",
        description: "North American Industry Classification System codes",
        url: "https://data.bls.gov/cew/doc/titles/industry/industry_titles.csv",
        license: "Public Domain",
        category: "taxonomy",
        file: "shared/naics_codes.json",
        min_rows: 1_000,
        build: naics_codes,
    },
    Source {
        name: "ISIC Rev.4 Codes",
        description: "International Standard Industrial Classification of All Economic Activities",
        url: "https://unstats.un.org/unsd/classifications/Econ/Download/In%20Text/ISIC_Rev_4_english_structure.Txt",
        license: "Public Domain",
        category: "taxonomy",
        file: "shared/isic_codes.json",
        min_rows: 700,
        build: |fetch, url| {
            // Accept a tab-separated and a comma-separated edition.
            let text = fetch.text(url)?;
            let tabs = text.lines().next().is_some_and(|l| l.contains('\t'));
            let delimiter = if tabs { b'\t' } else { b',' };
            codes(&text, delimiter, ["code", "description"])
        },
    },
    Source {
        name: "HS Codes",
        description: "Harmonized System commodity classification codes",
        url: "https://raw.githubusercontent.com/datasets/harmonized-system/master/data/harmonized-system.csv",
        license: "Public Domain",
        category: "taxonomy",
        file: "shared/hs_codes.json",
        min_rows: 1_000,
        build: hs_codes,
    },
    Source {
        name: "MCC Codes",
        description: "Merchant Category Codes for payment card transactions",
        url: "https://raw.githubusercontent.com/greggles/mcc-codes/main/mcc_codes.csv",
        license: "MIT",
        category: "taxonomy",
        file: "shared/mcc_codes.json",
        min_rows: 500,
        build: |fetch, url| {
            let columns = ["mcc", "edited_description"];
            codes(&fetch.text(url)?, b',', columns)
        },
    },
    Source {
        name: "LEI Registry",
        description: "Legal Entity Identifier registry from GLEIF API",
        url: "https://api.gleif.org/api/v1/lei-records",
        license: "CC0",
        category: "taxonomy",
        file: "shared/lei_registry.json",
        min_rows: 4_000,
        build: lei_records,
    },
    Source {
        name: "COFOG Codes",
        description: "Classification of the Functions of Government",
        url: "https://raw.githubusercontent.com/datasets/cofog/master/data/cofog.csv",
        license: "Public Domain",
        category: "taxonomy",
        file: "shared/cofog_codes.json",
        min_rows: 50,
        build: |fetch, url| {
            codes(&fetch.text(url)?, b',', ["code", "description_en"])
        },
    },
];

/// Rows with the code and the description from the two named `columns`.
fn codes(text: &str, delimiter: u8, columns: [&str; 2]) -> Result<Json, DatjitError> {
    let (header, records) = csv_table(text, delimiter)?;
    let [code, text] = columns.map(|name| header.need(name));
    let (code, text) = (Some(code?), Some(text?));
    Ok(records
        .iter()
        .filter(|r| !cell(r, code).is_empty() && !cell(r, text).is_empty())
        .map(|r| json!({"code": cell(r, code), "description": cell(r, text)}))
        .collect())
}

/// Titles look like `NAICS 11 Agriculture, forestry, fishing and hunting`. The file also has
/// codes of retired editions (`NAICS17 335911 ...`) and aggregates that are not NAICS codes
/// (`1011 Natural resources and mining`).
fn naics_codes(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let (header, records) = csv_table(&fetch.text(url)?, b',')?;
    let code = Some(header.need("industry_code")?);
    let title = Some(header.need("industry_title")?);
    Ok(records
        .iter()
        .filter_map(|r| {
            let code = cell(r, code);
            let title = cell(r, title).strip_prefix("NAICS ")?;
            let description = title.strip_prefix(code)?.strip_prefix(' ')?;
            Some(json!({"code": code, "description": description}))
        })
        .collect())
}

/// Chapters and headings, which have two and four digits.
fn hs_codes(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let columns = ["hscode", "description"];
    let mut rows = codes(&fetch.text(url)?, b',', columns)?;
    if let Some(rows) = rows.as_array_mut() {
        rows.retain(|row| str_at(row, "/code").len() <= 4);
    }
    Ok(rows)
}

fn lei_records(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let mut rows = Vec::new();
    for page in 1..=LEI_PAGES {
        let data = fetch.json(&format!("{url}?page[size]=100&page[number]={page}"))?;
        let records = data["data"].as_array().map_or(&[][..], Vec::as_slice);
        if records.is_empty() {
            break;
        }
        for record in records {
            let lei = str_at(record, "/attributes/lei").trim();
            let name = str_at(record, "/attributes/entity/legalName/name").trim();
            // Some jurisdictions are subdivisions, such as `US-WY`.
            let jurisdiction = str_at(record, "/attributes/entity/jurisdiction").trim();
            let country = jurisdiction.split('-').next().unwrap_or("");
            if !lei.is_empty() && !name.is_empty() {
                rows.push(json!({"lei": lei, "name": name, "country": country}));
            }
        }
    }
    Ok(rows.into())
}
