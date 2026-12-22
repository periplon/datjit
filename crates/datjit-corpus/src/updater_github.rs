//! Color and cryptocurrency names from GitHub datasets.

use std::collections::BTreeMap;

use datjit_core::error::DatjitError;
use serde_json::{json, Value as Json};

use crate::fetch::{corpus_error, Fetcher};
use crate::updater::Source;

pub(crate) const SOURCES: &[Source] = &[
    Source {
        name: "CSS Color Names",
        description: "CSS named colors with hex values",
        url: "https://raw.githubusercontent.com/bahamas10/css-color-names/master/css-color-names.json",
        license: "MIT",
        category: "shared",
        file: "shared/color_names.json",
        min_rows: 140,
        build: |fetch, url| {
            let colors = string_map(fetch, url)?;
            let rows = colors.iter().map(|(name, hex)| json!({"name": name, "hex": hex}));
            Ok(rows.collect())
        },
    },
    Source {
        name: "Cryptocurrencies",
        description: "Cryptocurrency symbols and names",
        url: "https://raw.githubusercontent.com/crypti/cryptocurrencies/master/cryptocurrencies.json",
        license: "MIT",
        category: "shared",
        file: "shared/cryptocurrencies.json",
        min_rows: 1_000,
        build: |fetch, url| {
            let coins = string_map(fetch, url)?;
            let rows = coins.iter().map(|(symbol, name)| json!({"symbol": symbol, "name": name}));
            Ok(rows.collect())
        },
    },
];

fn string_map(fetch: &Fetcher, url: &str) -> Result<BTreeMap<String, String>, DatjitError> {
    let data: Json = fetch.json(url)?;
    serde_json::from_value(data).map_err(|e| corpus_error(format!("parse JSON: {e}")))
}
