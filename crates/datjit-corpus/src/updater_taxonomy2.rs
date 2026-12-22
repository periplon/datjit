//! Classification codes for medicine, geography and biology.
//!
//! The MeSH, SWIFT/BIC and IPCC tables are compiled in (see [`crate::embedded`]).

use std::collections::{BTreeMap, HashMap};

use datjit_core::error::DatjitError;
use serde_json::{json, Value as Json};

use crate::fetch::{cell, corpus_error, csv_table, Fetcher, Zip};
use crate::updater::{sort_by_field, Source};

const MAX_TAXA: usize = 10_000;

pub(crate) const SOURCES: &[Source] = &[
    Source {
        name: "ATC Codes",
        description: "WHO Anatomical Therapeutic Chemical classification codes",
        url: "https://raw.githubusercontent.com/fabkury/atcd/master/WHO%20ATC-DDD%202021-12-03.csv",
        license: "Public Domain",
        category: "taxonomy",
        file: "shared/atc_codes.json",
        min_rows: 5_000,
        build: atc_codes,
    },
    Source {
        name: "UN M.49 Regions",
        description: "UN M.49 standard country/region codes",
        url: "https://raw.githubusercontent.com/lukes/ISO-3166-Countries-with-Regional-Codes/master/all/all.csv",
        license: "Public Domain",
        category: "taxonomy",
        file: "shared/un_m49.json",
        min_rows: 240,
        build: un_m49,
    },
    Source {
        name: "ISO 3166-2 Subdivisions",
        description: "ISO 3166-2 country subdivision codes",
        url: "https://raw.githubusercontent.com/olahol/iso-3166-2.json/master/iso-3166-2.json",
        license: "MIT",
        category: "taxonomy",
        file: "shared/iso_3166_2.json",
        min_rows: 3_000,
        build: iso_3166_2,
    },
    Source {
        name: "NCBI Taxonomy",
        description: "NCBI taxonomy species and genus names",
        url: "https://ftp.ncbi.nlm.nih.gov/pub/taxonomy/taxdmp.zip",
        license: "Public Domain",
        category: "taxonomy",
        file: "shared/ncbi_taxonomy.json",
        min_rows: MAX_TAXA,
        build: ncbi_taxonomy,
    },
];

fn atc_codes(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let (header, records) = csv_table(&fetch.text(url)?, b',')?;
    let code = Some(header.need("atc_code")?);
    let name = Some(header.need("atc_name")?);
    // A code is repeated for each of its daily doses; the first row names it.
    let mut names: BTreeMap<&str, &str> = BTreeMap::new();
    for record in &records {
        let (code, name) = (cell(record, code), cell(record, name));
        if !code.is_empty() && !name.is_empty() {
            names.entry(code).or_insert(name);
        }
    }
    Ok(names
        .into_iter()
        .map(|(code, name)| json!({"code": code, "name": name}))
        .collect())
}

fn un_m49(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let (header, records) = csv_table(&fetch.text(url)?, b',')?;
    let (code, name) = (
        Some(header.need("country-code")?),
        Some(header.need("name")?),
    );
    let region = Some(header.need("region")?);
    let sub_region = Some(header.need("sub-region")?);
    let mut rows: Vec<Json> = records
        .iter()
        .filter(|r| !cell(r, code).is_empty() && !cell(r, name).is_empty())
        .map(|r| {
            json!({
                "code": cell(r, code),
                "name": cell(r, name),
                "region": cell(r, region),
                "sub_region": cell(r, sub_region),
            })
        })
        .collect();
    sort_by_field(&mut rows, "code");
    Ok(rows.into())
}

/// The download looks like
/// `{"US": {"name": "United States", "divisions": {"US-CA": "California", ...}}, ...}`.
fn iso_3166_2(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let data = fetch.json(url)?;
    let countries = data
        .as_object()
        .ok_or_else(|| corpus_error("download is not an object of countries"))?;
    let mut rows = Vec::new();
    for (country, entry) in countries {
        let divisions = entry["divisions"]
            .as_object()
            .ok_or_else(|| corpus_error(format!("{country} has no divisions")))?;
        for (code, name) in divisions {
            rows.push(json!({"code": code, "name": name, "country": country}));
        }
    }
    sort_by_field(&mut rows, "code");
    Ok(rows.into())
}

/// Species and genera. Columns are separated by `\t|\t`; `nodes.dmp` has the id, the parent
/// and the rank, `names.dmp` the id, the name, a unique variant and the class of the name.
fn ncbi_taxonomy(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    fn columns(line: &str) -> Vec<&str> {
        let line = line.trim_end_matches("\t|");
        line.split("\t|\t").map(str::trim).collect()
    }
    let mut archive = Zip::new(fetch.get(url)?)?;
    let nodes = archive.member(|name| name == "nodes.dmp")?;
    let ranks: HashMap<u64, &str> = nodes
        .lines()
        .map(columns)
        .filter(|c| c.len() >= 3 && matches!(c[2], "species" | "genus"))
        .filter_map(|c| Some((c[0].parse().ok()?, c[2])))
        .collect();
    let names = archive.member(|name| name == "names.dmp")?;
    Ok(names
        .lines()
        .map(columns)
        .filter(|c| c.len() >= 4 && c[3] == "scientific name" && !c[1].is_empty())
        .filter_map(|c| {
            let id: u64 = c[0].parse().ok()?;
            let rank = ranks.get(&id)?;
            Some(json!({"taxon_id": id, "scientific_name": c[1], "rank": rank}))
        })
        .take(MAX_TAXA)
        .collect())
}
