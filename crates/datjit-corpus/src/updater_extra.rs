//! Foods, institutions, currencies, stock tickers, products, companies and charts of
//! accounts.

use std::collections::{BTreeMap, HashMap, HashSet};

use datjit_core::error::DatjitError;
use serde_json::{json, Value as Json};

use crate::fetch::{
    cell, corpus_error, csv_table, lines, parse_json, str_at, xml_records, Fetcher, Zip,
};
use crate::overlay::reason;
use crate::updater::{sort_by_field, Source};

const MAX_GERMAN_COMPANIES: usize = 10_000;

pub(crate) const SOURCES: &[Source] = &[
    Source {
        name: "USDA Foods",
        description: "USDA FoodData Central foundation food descriptions",
        url: "https://fdc.nal.usda.gov/fdc-datasets/FoodData_Central_foundation_food_csv_2024-10-31.zip",
        license: "Public Domain",
        category: "shared",
        file: "shared/foods.json",
        min_rows: 100,
        build: foods,
    },
    Source {
        name: "IPEDS Institutions",
        description: "NCES IPEDS higher-education institution directory",
        url: "https://nces.ed.gov/ipeds/datacenter/data/HD2023.zip",
        license: "Public Domain",
        category: "shared",
        file: "shared/institutions.json",
        min_rows: 5_000,
        build: institutions,
    },
    Source {
        name: "ISO 4217 Currencies",
        description: "ISO 4217 currency codes from SIX Group",
        url: "https://www.six-group.com/dam/download/financial-information/data-center/iso-currrency/lists/list-one.xml",
        license: "Public Domain",
        category: "shared",
        file: "shared/iso4217_currencies.json",
        min_rows: 150,
        build: iso4217,
    },
    Source {
        name: "SEC Stock Tickers",
        description: "SEC EDGAR company ticker list",
        url: "https://www.sec.gov/files/company_tickers_exchange.json",
        license: "Public Domain",
        category: "shared",
        file: "shared/stock_tickers.json",
        min_rows: 5_000,
        build: stock_tickers,
    },
    Source {
        name: "Best Buy Open Products",
        description: "Best Buy open product catalog data",
        url: "https://raw.githubusercontent.com/BestBuyAPIs/open-data-set/master/products.json",
        license: "Public Domain",
        category: "product",
        file: "shared/products.json",
        min_rows: 10_000,
        build: products,
    },
    Source {
        name: "Wikidata Companies",
        description: "Company names, countries, and industries from Wikidata",
        url: "https://query.wikidata.org/sparql",
        license: "CC0",
        category: "company",
        file: "shared/companies.json",
        min_rows: 500,
        build: companies,
    },
    Source {
        name: "German Handelsregister",
        description: "German company register with name, city, type, status",
        url: "https://daten.offeneregister.de/de_companies_ocdata.jsonl.bz2",
        license: "CC0",
        category: "company",
        file: "shared/german_companies.json",
        min_rows: MAX_GERMAN_COMPANIES,
        build: german_companies,
    },
    Source {
        name: "European Accounting Plans",
        description: "Charts of accounts for ES, FR, DE, IT, PT, BE from Odoo ERP localizations",
        url: "https://raw.githubusercontent.com/odoo/odoo/18.0/addons/",
        license: "LGPL-3",
        category: "accounting",
        file: "shared/accounting_plans.json",
        min_rows: 100,
        build: accounting_plans,
    },
];

fn foods(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let mut archive = Zip::new(fetch.get(url)?)?;
    let categories = archive.member(|name| name.ends_with("food_category.csv"))?;
    let (header, categories) = csv_table(&categories, b',')?;
    let (id, name) = (Some(header.need("id")?), Some(header.need("description")?));
    let categories: HashMap<&str, &str> = categories
        .iter()
        .map(|r| (cell(r, id), cell(r, name)))
        .collect();

    let foods = archive.member(|name| name == "food.csv" || name.ends_with("/food.csv"))?;
    let (header, records) = csv_table(&foods, b',')?;
    let name = Some(header.need("description")?);
    let kind = Some(header.need("data_type")?);
    let category = Some(header.need("food_category_id")?);
    Ok(records
        .iter()
        .filter(|r| cell(r, kind) == "foundation_food")
        .filter(|r| !cell(r, name).is_empty())
        .map(|r| {
            let category = categories.get(cell(r, category)).copied().unwrap_or("");
            json!({"name": cell(r, name), "category": category})
        })
        .collect())
}

fn map_control(val: &str) -> &str {
    match val {
        "1" => "Public",
        "2" => "Private nonprofit",
        "3" => "Private for-profit",
        other => other,
    }
}

fn map_iclevel(val: &str) -> &str {
    match val {
        "1" => "Four-year",
        "2" => "Two-year",
        "3" => "Less than two-year",
        other => other,
    }
}

fn institutions(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let text = fetch.unzip(url, |name| name.ends_with(".csv"))?;
    let (header, records) = csv_table(&text, b',')?;
    let column = |name: &str| header.need(name).map(Some);
    let name = column("instnm")?;
    let (city, state) = (column("city")?, column("stabbr")?);
    let (control, level) = (column("control")?, column("iclevel")?);
    Ok(records
        .iter()
        .filter(|r| !cell(r, name).is_empty())
        .map(|r| {
            json!({
                "name": cell(r, name),
                "city": cell(r, city),
                "state": cell(r, state),
                "control": map_control(cell(r, control)),
                "level": map_iclevel(cell(r, level)),
            })
        })
        .collect())
}

/// The list has one entry per country, so most currencies of several countries repeat.
fn iso4217(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let mut currencies: BTreeMap<String, Json> = BTreeMap::new();
    xml_records(&fetch.get(url)?[..], "CcyNtry", |entry| {
        let code = entry.text("Ccy");
        if !code.is_empty() {
            currencies.entry(code.to_string()).or_insert_with(|| {
                let mut row = json!({
                    "code": code,
                    "name": entry.text("CcyNm"),
                    "numeric_code": entry.text("CcyNbr"),
                });
                if let Ok(units) = entry.text("CcyMnrUnts").parse::<u8>() {
                    row["minor_units"] = json!(units);
                }
                row
            });
        }
        true
    })?;
    Ok(currencies.into_values().collect())
}

/// Format: `{"fields": ["cik","name","ticker","exchange"], "data": [[320193, ...], ...]}`.
fn stock_tickers(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let data = fetch.json(url)?;
    let companies = data["data"]
        .as_array()
        .ok_or_else(|| corpus_error("SEC response has no data"))?;
    if data["fields"] != json!(["cik", "name", "ticker", "exchange"]) {
        return Err(corpus_error("SEC response has other columns than expected"));
    }
    let mut rows: Vec<Json> = companies
        .iter()
        .filter(|c| !str_at(c, "/2").is_empty())
        .map(|c| {
            json!({
                "ticker": str_at(c, "/2"),
                "name": str_at(c, "/1"),
                "cik": c[0].as_u64().unwrap_or(0),
                "exchange": str_at(c, "/3"),
            })
        })
        .collect();
    sort_by_field(&mut rows, "ticker");
    Ok(rows.into())
}

fn products(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let data = fetch.json(url)?;
    let products = data
        .as_array()
        .ok_or_else(|| corpus_error("product list is not an array"))?;
    Ok(products
        .iter()
        .filter(|p| !str_at(p, "/name").is_empty())
        .map(|p| {
            let sku = match &p["sku"] {
                Json::Number(n) => n.to_string(),
                other => other.as_str().unwrap_or("").to_string(),
            };
            let description: String = str_at(p, "/description").chars().take(200).collect();
            let categories = p["category"].as_array();
            let category = categories
                .and_then(|c| c.last())
                .map_or("", |c| str_at(c, "/name"));
            json!({
                "name": p["name"],
                "sku": sku,
                "price": p["price"].as_f64(),
                "manufacturer": str_at(p, "/manufacturer"),
                "category": category,
                "description": description,
            })
        })
        .collect())
}

const COMPANIES_QUERY: &str = r#"SELECT DISTINCT ?companyLabel ?countryLabel ?industryLabel WHERE {
  ?company wdt:P31/wdt:P279* wd:Q4830453.
  ?company wdt:P17 ?country.
  OPTIONAL { ?company wdt:P452 ?industry. }
  SERVICE wikibase:label { bd:serviceParam wikibase:language "en". }
} LIMIT 10000"#;

/// Whether `name` is an item id such as `Q42`, which stands in for a missing label.
fn is_wikidata_id(name: &str) -> bool {
    name.strip_prefix('Q')
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
}

fn companies(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let mut query =
        reqwest::Url::parse(url).map_err(|e| corpus_error(format!("invalid URL {url}: {e}")))?;
    query
        .query_pairs_mut()
        .append_pair("format", "json")
        .append_pair("query", COMPANIES_QUERY);
    let data = parse_json(&fetch.get_with_contact(query.as_str())?)?;
    let bindings = data["results"]["bindings"]
        .as_array()
        .ok_or_else(|| corpus_error("Wikidata response has no results"))?;
    let mut seen = HashSet::new();
    Ok(bindings
        .iter()
        .filter(|b| {
            let name = str_at(b, "/companyLabel/value");
            !name.is_empty() && !is_wikidata_id(name) && seen.insert(name)
        })
        .map(|b| {
            json!({
                "name": str_at(b, "/companyLabel/value"),
                "country": str_at(b, "/countryLabel/value"),
                "industry": str_at(b, "/industryLabel/value"),
            })
        })
        .collect())
}

/// Lines hold one JSON object each. The address is free text or missing, so the city is the
/// registered office. `_registerArt` is the kind of register, such as `HRB`.
fn german_companies(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let mut rows = Vec::new();
    for line in lines(fetch.bunzip2(url)?) {
        let Ok(company) = parse_json(line?.as_bytes()) else {
            continue;
        };
        if str_at(&company, "/name").is_empty() {
            continue;
        }
        rows.push(json!({
            "name": company["name"],
            "city": str_at(&company, "/all_attributes/registered_office"),
            "state": str_at(&company, "/all_attributes/federal_state"),
            "register": str_at(&company, "/all_attributes/_registerArt"),
            "status": str_at(&company, "/current_status"),
        }));
        if rows.len() == MAX_GERMAN_COMPANIES {
            break;
        }
    }
    Ok(rows.into())
}

/// Odoo files with the groups of a chart of accounts: country, file, column of the local
/// name.
const ACCOUNT_GROUP_FILES: &[(&str, &str, &str)] = &[
    (
        "ES",
        "l10n_es/data/template/account.group-es_common.csv",
        "name@es",
    ),
    (
        "FR",
        "l10n_fr_account/data/template/account.group-fr.csv",
        "name@fr",
    ),
    (
        "PT",
        "l10n_pt/data/template/account.group-pt.csv",
        "name@pt",
    ),
    (
        "BE",
        "l10n_be/data/template/account.group-be.csv",
        "name@fr",
    ),
];

/// Odoo files with single accounts, for countries without a group file.
const ACCOUNT_FILES: &[(&str, &str, &str)] = &[
    (
        "DE",
        "l10n_de/data/template/account.account-de_skr03.csv",
        "name@de",
    ),
    (
        "IT",
        "l10n_it/data/template/account.account-it.csv",
        "name@it",
    ),
];

/// Codes with their local and English names from an Odoo CSV file.
fn account_names(
    fetch: &Fetcher,
    url: &str,
    code: &str,
    local_name: &str,
) -> Result<Vec<(String, String, String)>, DatjitError> {
    let (header, records) = csv_table(&fetch.text(url)?, b',')?;
    let (code, name) = (Some(header.need(code)?), Some(header.need("name")?));
    let local = header.get(local_name).or(name);
    let mut names = Vec::new();
    for record in &records {
        let (code, english) = (cell(record, code), cell(record, name));
        if !code.is_empty() {
            let local = match cell(record, local) {
                "" => english,
                local => local,
            };
            names.push((code.to_string(), local.to_string(), english.to_string()));
        }
    }
    if names.is_empty() {
        return Err(corpus_error("file has no accounts"));
    }
    Ok(names)
}

/// Countries whose file is unavailable are left out, with a note, unless that is all of them.
fn accounting_plans(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let mut plan: Vec<(&str, String, String, String)> = Vec::new();
    let mut last_problem = None;
    let mut leave_out = |country: &str, error: DatjitError| {
        let problem = reason(error);
        fetch.note(&format!("  without {country}: {problem}"));
        last_problem = Some(problem);
    };
    for &(country, file, local) in ACCOUNT_GROUP_FILES {
        match account_names(fetch, &format!("{url}{file}"), "code_prefix_start", local) {
            Ok(names) => plan.extend(names.into_iter().map(|(c, l, e)| (country, c, l, e))),
            Err(e) => leave_out(country, e),
        }
    }
    for &(country, file, local) in ACCOUNT_FILES {
        match account_names(fetch, &format!("{url}{file}"), "code", local) {
            Ok(names) => {
                // Classes and groups are the first one and two characters of the codes; the
                // first account in each stands for its name.
                let mut groups = BTreeMap::new();
                for (code, local, english) in names {
                    for len in 1..=2 {
                        let prefix: String = code.chars().take(len).collect();
                        if prefix.chars().count() == len {
                            let name = || (local.clone(), english.clone());
                            groups.entry(prefix).or_insert_with(name);
                        }
                    }
                }
                plan.extend(groups.into_iter().map(|(c, (l, e))| (country, c, l, e)));
            }
            Err(e) => leave_out(country, e),
        }
    }
    if let (true, Some(problem)) = (plan.is_empty(), last_problem) {
        return Err(corpus_error(problem));
    }
    plan.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    Ok(plan
        .into_iter()
        .map(|(country, code, name, name_en)| {
            let level = code.chars().count();
            json!({
                "country": country,
                "code": code,
                "name": name,
                "name_en": name_en,
                "level": level,
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_map_control() {
        assert_eq!(map_control("1"), "Public");
        assert_eq!(map_control("2"), "Private nonprofit");
        assert_eq!(map_control("3"), "Private for-profit");
        assert_eq!(map_control("99"), "99");
    }

    #[test]
    fn test_map_iclevel() {
        assert_eq!(map_iclevel("1"), "Four-year");
        assert_eq!(map_iclevel("2"), "Two-year");
        assert_eq!(map_iclevel("3"), "Less than two-year");
        assert_eq!(map_iclevel("0"), "0");
    }

    #[test]
    fn test_only_item_ids_count_as_missing_labels() {
        assert!(is_wikidata_id("Q312"));
        for name in ["Qantas", "Qualcomm", "Q", "Q8 Oils", "IBM"] {
            assert!(!is_wikidata_id(name), "{name}");
        }
    }
}
