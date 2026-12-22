//! Product catalogs of the Open Food Facts family and chemical compounds from PubChem.

use datjit_core::error::DatjitError;
use serde_json::{json, Value as Json};

use crate::fetch::{corpus_error, lines, Fetcher, Header};
use crate::updater::{without_empty, Source};

const MAX_FOOD_PRODUCTS: usize = 50_000;
const MAX_OTHER_PRODUCTS: usize = 20_000;
const MAX_COMPOUNDS: usize = 50_000;

pub(crate) const SOURCES: &[Source] = &[
    Source {
        name: "Open Food Facts",
        description: "Food products worldwide with name, brand, category, barcode",
        url: "https://static.openfoodfacts.org/data/en.openfoodfacts.org.products.csv.gz",
        license: "ODbL",
        category: "food",
        file: "shared/food_products.json",
        min_rows: MAX_FOOD_PRODUCTS,
        build: |fetch, url| {
            let products = open_facts(fetch, url, MAX_FOOD_PRODUCTS)?;
            Ok(products.into_iter().collect())
        },
    },
    Source {
        name: "Open Beauty Facts",
        description: "Cosmetics and beauty products from Open Beauty Facts",
        url: "https://static.openbeautyfacts.org/data/en.openbeautyfacts.org.products.csv.gz",
        license: "ODbL",
        category: "ecommerce",
        file: "shared/beauty_products.json",
        min_rows: 10_000,
        build: name_brand_category,
    },
    Source {
        name: "Open Products Facts",
        description: "Non-food consumer products from Open Products Facts",
        url: "https://static.openproductsfacts.org/data/en.openproductsfacts.org.products.csv.gz",
        license: "ODbL",
        category: "ecommerce",
        file: "shared/consumer_products.json",
        min_rows: 5_000,
        build: name_brand_category,
    },
    Source {
        name: "PubChem Compounds",
        description: "Chemical compound names from NIH PubChem",
        url: "https://ftp.ncbi.nlm.nih.gov/pubchem/Compound/Extras/CID-Title.gz",
        license: "Public Domain",
        category: "science",
        file: "shared/pubchem_compounds.json",
        min_rows: MAX_COMPOUNDS,
        build: compounds,
    },
];

fn name_brand_category(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let products = open_facts(fetch, url, MAX_OTHER_PRODUCTS)?;
    Ok(products
        .iter()
        .map(|p| {
            without_empty(json!({
                "name": p["name"],
                "brand": p["brand"],
                "category": p["category"],
            }))
        })
        .collect())
}

/// The first `max` products with a name in Latin script. The export is tab-separated and
/// does not quote, so quotation marks in it are ordinary characters.
fn open_facts(fetch: &Fetcher, url: &str, max: usize) -> Result<Vec<Json>, DatjitError> {
    let mut lines = lines(fetch.gunzip(url)?);
    let header = lines
        .next()
        .ok_or_else(|| corpus_error("download is empty"))??;
    let width = header.split('\t').count();
    let header = Header::from_tsv(&header);
    let name = header.need("product_name")?;
    // Only the food export has the names as printed.
    let brand = match header.get("brands") {
        Some(brand) => Some(brand),
        None => Some(header.need("brands_en")?),
    };
    let category = Some(header.need("categories_en")?);
    let country = Some(header.need("countries_en")?);
    let barcode = Some(header.need("code")?);

    let mut rows = Vec::new();
    for line in lines {
        let line = line?;
        let columns: Vec<&str> = line.split('\t').collect();
        // Some texts contain a line break, which cuts their record in two.
        if columns.len() != width {
            continue;
        }
        let column = |i: Option<usize>, max_chars: usize| -> String {
            let text = i.and_then(|i| columns.get(i)).copied().unwrap_or("");
            text.trim().chars().take(max_chars).collect()
        };
        let name = column(Some(name), usize::MAX);
        if name.len() < 3 || !name.chars().any(|c| c.is_ascii_alphabetic()) {
            continue;
        }
        rows.push(json!({
            "name": name,
            "brand": column(brand, usize::MAX),
            "category": column(category, 100),
            "country": column(country, 50),
            "barcode": column(barcode, usize::MAX),
        }));
        if rows.len() == max {
            break;
        }
    }
    Ok(rows)
}

/// Lines hold a compound id and a title, separated by a tab.
fn compounds(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let mut rows = Vec::new();
    for line in lines(fetch.gunzip(url)?) {
        let line = line?;
        let Some((cid, name)) = line.split_once('\t') else {
            continue;
        };
        let (Ok(cid), name) = (cid.parse::<u64>(), name.trim()) else {
            continue;
        };
        if name.len() >= 2 {
            rows.push(json!({"cid": cid, "name": name}));
        }
        if rows.len() == MAX_COMPOUNDS {
            break;
        }
    }
    Ok(rows.into())
}
