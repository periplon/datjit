# Datjit Corpus Sources

Reference for the 46 public datasets that `datjit corpus update` downloads, and for the overlay files you can add yourself.

## Overview

`datjit` generates with an embedded corpus (27 keys, 936 entries: names, US cities, job titles, companies, texts). It needs no files and no network.

Downloaded data and overlay files are used as soon as they are installed. The output of a schema and seed therefore depends on the installed data. To use embedded data only, for example for results that must be the same on every machine, name an empty directory with `--corpus-dir`.

```bash
# Download every dataset
datjit corpus update

# Use them
datjit generate schema.yaml

# Use the data in another directory
datjit generate schema.yaml --corpus-dir ./corpus
DATJIT_CORPUS_DIR=./corpus datjit generate schema.yaml

# Show what is installed, and the known sources
datjit corpus info
datjit corpus list
```

`generate`, `validate`, `repl` and the `corpus` commands use the directory given by `--corpus-dir`, else by `$DATJIT_CORPUS_DIR`, else `$XDG_DATA_HOME/datjit/corpus`, else `~/.datjit/corpus`.

`--corpus-dir` must name an existing directory. If `DATJIT_CORPUS_DIR` names a missing one, `generate`, `validate` and `repl` print a warning and use the embedded corpus. `datjit mcp` always uses the embedded corpus.

## Overlay Files

An overlay replaces the data of one semantic type, built-in or new. It is a JSON array of strings, or of objects with `name` (or `value`) and an optional `weight`:

```json
["Mars", {"name": "Venus", "weight": 3}]
```

Saved as `custom.planet.json` in the corpus directory, it makes `custom.planet` a valid type:

```yaml
domain: space
entities:
  Probe:
    id: uuid @primary
    target: custom.planet
```

Entries without a positive weight count as weight 1. A key is letters, digits and `_` in segments separated by `.`; the file may also be named with `_` in place of `.` (`custom_planet.json`).

For each type, the first of these that exists is used:

1. `<locale>/` in the corpus directory, such as `de-DE/person.first.json`
2. the corpus directory itself
3. `data/`
4. the files written by `corpus update` (`shared/`, and four files in `en-US/`)
5. the embedded corpus

In each directory the plural name of a built-in type works as well (`company.names.json` for `company.name`). A file that exists but cannot be read, or has no usable entries, is an error.

`corpus update` also installs overlays from URLs, up to 16 MiB each:

```bash
datjit corpus update --source custom.planet=https://example.com/planets.json
```

`--source` can be repeated or given a comma-separated list. Without it, the variables `DATJIT_CORPUS_SOURCES` (comma-separated) and `DATJIT_CORPUS_SOURCE` are read. When sources are given, only those are downloaded, and if one fails none is installed.

## Downloads

- Every source becomes one JSON file. "Least rows" in the tables is the smallest download that is accepted: one with fewer rows is refused, and so is one that is more than 10% smaller than the installed file.
- A source that fails keeps its installed file. The others are installed together, and the command exits with 1. It lists each failed source with the reason, such as the HTTP status or an HTML page in place of data.
- Requests identify themselves as `datjit/<version>`; the one to Wikidata adds the address of the project. Nothing about you or your schemas is sent.
- The hidden file `.lock` in the corpus directory shows running updates to each other and stays there.
- A download may have up to 256 MiB, an unpacked archive member 1 GiB, and a streamed file 2 GiB.
- Large files (Open Food Facts, German Handelsregister and similar) are decompressed as a stream and read only up to the row limit of the source.
- Files marked — under "Used by" are installed for reference; no semantic type reads them.

## Sources

The licenses are those of the publishers. Check them before you redistribute the data.

"Checked 12/2026" says whether the start of the live file (64 KB; 1 MB for the German Handelsregister and MusicBrainz) had the format that `corpus update` expects in December 2026. Complete downloads were not tested. "Not in the sample" means that the service answered, but the data to compare lies further back in the file. A refused request does not show that a source is gone.

`taxonomy.sic_*`, `taxonomy.cip_*`, `taxonomy.elf_*`, `taxonomy.cpv_*`, `taxonomy.mesh_*`, `erp.tax_rate`, `ecommerce.aisle`, `ecommerce.department` and `ecommerce.product_category` no longer have a source, because the files are gone from their publishers. They use the embedded corpus or your overlay files. Files that an earlier `corpus update` installed for them are still read.

### Person names

| File | Source | License | Least rows | Fields | Used by | Checked 12/2026 |
|------|--------|---------|-----------:|--------|---------|-----------------|
| `en-US/person_first.json` | [US Census First Names](https://www2.census.gov/topics/genealogy/1990surnames/) | Public Domain | 5,000 | `name`, `weight`, `gender` | `person.first`, `person.full`, usernames, emails | yes |
| `en-US/person_last.json` | [US Census Surnames](https://www2.census.gov/topics/genealogy/2010surnames/names.zip) | Public Domain | 5,000 | `name`, `weight` | `person.last`, `person.full`, usernames, emails | no: refused with an HTML page |

### Places

| File | Source | License | Least rows | Fields | Used by | Checked 12/2026 |
|------|--------|---------|-----------:|--------|---------|-----------------|
| `en-US/cities.json` | [GeoNames Cities](https://download.geonames.org/export/dump/cities15000.zip) | CC BY 4.0 | 20,000 | `name`, `ascii_name`, `lat`, `lng`, `country`, `admin1`, `population`, `timezone` | `address.city` (US cities only) | yes |
| `en-US/postal_codes.json` | [US Postal Codes](https://download.geonames.org/export/zip/US.zip) | CC BY 4.0 | 35,000 | `zip`, `city`, `state`, `state_code`, `lat`, `lng` | `address.zip` | yes |

### Jobs

| File | Source | License | Least rows | Fields | Used by | Checked 12/2026 |
|------|--------|---------|-----------:|--------|---------|-----------------|
| `shared/job_titles.json` | [O*NET Job Titles](https://www.onetcenter.org/dl_files/database/db_28_3_text/) | CC BY 4.0 | 10,000 | `occupations`: `soc_code`, `title`, `description`, `zone`; `alternate_titles`: `soc_code`, `title` | `job.title` | yes, except `Job Zones.txt` |

### Companies and products

| File | Source | License | Least rows | Fields | Used by | Checked 12/2026 |
|------|--------|---------|-----------:|--------|---------|-----------------|
| `shared/products.json` | [Best Buy Open Products](https://raw.githubusercontent.com/BestBuyAPIs/open-data-set/master/products.json) | Public Domain | 10,000 | `name`, `sku`, `price`, `manufacturer`, `category`, `description` | — | yes |
| `shared/companies.json` | [Wikidata Companies](https://query.wikidata.org/sparql) | CC0 | 500 | `name`, `country`, `industry` | `company.name`, `company.industry` | no: no answer within 20 s |
| `shared/german_companies.json` | [German Handelsregister](https://daten.offeneregister.de/de_companies_ocdata.jsonl.bz2) | CC0 | 10,000 | `name`, `city`, `state`, `register`, `status` | — | yes |

### Shared reference data

| File | Source | License | Least rows | Fields | Used by | Checked 12/2026 |
|------|--------|---------|-----------:|--------|---------|-----------------|
| `shared/timezones.json` | [GeoNames Time Zones](https://download.geonames.org/export/dump/timeZones.txt) | CC BY 4.0 | 300 | `timezone`, `country`, `gmt_offset` | `timezone` | yes |
| `shared/countries.json` | [GeoNames Countries](https://download.geonames.org/export/dump/countryInfo.txt) | CC BY 4.0 | 240 | `code`, `iso3`, `name`, `capital`, `population`, `continent`, `currency_code`, `currency_name`, `phone_prefix`, `languages` | `address.country` | yes |
| `shared/admin1.json` | [GeoNames Admin1 Regions](https://download.geonames.org/export/dump/admin1CodesASCII.txt) | CC BY 4.0 | 3,000 | `country`, `code`, `name` | `address.state` (US states only) | yes |
| `shared/product_categories.json` | [Google Product Categories](https://www.google.com/basepages/producttype/taxonomy-with-ids.en-US.txt) | Public Domain | 5,000 | `id`, `name`, `path` | — | yes |
| `shared/currencies.json` | [CLDR Currencies](https://raw.githubusercontent.com/unicode-org/cldr-json/main/cldr-json/) | Unicode License | 150 | `code`, `name`, `symbol`, `decimal_digits` | — | yes |
| `shared/languages.json` | [ISO 639 Languages](https://www.loc.gov/standards/iso639-2/ISO-639-2_utf-8.txt) | Public Domain | 150 | `code`, `alpha3`, `name` | — | yes |
| `shared/mime_types.json` | [IANA MIME Types](https://www.iana.org/assignments/media-types/media-types.xml) | Public Domain | 1,000 | `mime_type`, `category` | `file.mime` | yes |
| `shared/airports.json` | [OurAirports](https://davidmegginson.github.io/ourairports-data/airports.csv) | Public Domain | 2,000 | `iata_code`, `name`, `city`, `country`, `lat`, `lng`, `airport_type` | — | yes |
| `shared/airlines.json` | [OpenFlights Airlines](https://raw.githubusercontent.com/jpatokal/openflights/master/data/airlines.dat) | Open Database License | 500 | `name`, `iata`, `icao`, `country` | — | yes |
| `shared/foods.json` | [USDA Foods](https://fdc.nal.usda.gov/fdc-datasets/FoodData_Central_foundation_food_csv_2024-10-31.zip) | Public Domain | 100 | `name`, `category` | — | no: tables not in the sample |
| `shared/institutions.json` | [IPEDS Institutions](https://nces.ed.gov/ipeds/datacenter/data/HD2023.zip) | Public Domain | 5,000 | `name`, `city`, `state`, `control`, `level` | — | yes |
| `shared/iso4217_currencies.json` | [ISO 4217 Currencies](https://www.six-group.com/dam/download/financial-information/data-center/iso-currrency/lists/list-one.xml) | Public Domain | 150 | `code`, `name`, `numeric_code`, `minor_units` | — | yes |
| `shared/stock_tickers.json` | [SEC Stock Tickers](https://www.sec.gov/files/company_tickers_exchange.json) | Public Domain | 5,000 | `ticker`, `name`, `cik`, `exchange` | — | no: refused with HTTP 403 |
| `shared/color_names.json` | [CSS Color Names](https://raw.githubusercontent.com/bahamas10/css-color-names/master/css-color-names.json) | MIT | 140 | `name`, `hex` | `color.name` | yes |
| `shared/cryptocurrencies.json` | [Cryptocurrencies](https://raw.githubusercontent.com/crypti/cryptocurrencies/master/cryptocurrencies.json) | MIT | 1,000 | `symbol`, `name` | — | yes |

### Accounting

| File | Source | License | Least rows | Fields | Used by | Checked 12/2026 |
|------|--------|---------|-----------:|--------|---------|-----------------|
| `shared/accounting_plans.json` | [European Accounting Plans](https://raw.githubusercontent.com/odoo/odoo/18.0/addons/) | LGPL-3 | 100 | `country`, `code`, `name`, `name_en`, `level` | `accounting.*` | ES and DE; not FR, PT, BE, IT |

### ERP (Odoo)

| File | Source | License | Least rows | Fields | Used by | Checked 12/2026 |
|------|--------|---------|-----------:|--------|---------|-----------------|
| `shared/erp_countries.json` | [Odoo Countries](https://raw.githubusercontent.com/odoo/odoo/17.0/odoo/addons/base/data/res_country_data.xml) | LGPL-3.0 | 200 | `name`, `code`, `phone_code`, `currency_code`, `vat_label` | — | yes |
| `shared/erp_states.json` | [Odoo States/Provinces](https://raw.githubusercontent.com/odoo/odoo/17.0/odoo/addons/base/data/res.country.state.csv) | LGPL-3.0 | 500 | `name`, `code`, `country_code` | — | yes |
| `shared/erp_currencies.json` | [Odoo Currencies](https://raw.githubusercontent.com/odoo/odoo/17.0/odoo/addons/base/data/res_currency_data.xml) | LGPL-3.0 | 100 | `name`, `code`, `symbol`, `rounding`, `position` | — | yes |
| `shared/erp_uom.json` | [Odoo Units of Measure](https://raw.githubusercontent.com/odoo/odoo/17.0/addons/uom/data/uom_data.xml) | LGPL-3.0 | 10 | `name`, `category`, `uom_type`, `factor` | `erp.uom` | yes |
| `shared/erp_payment_terms.json` | [Odoo Payment Terms](https://raw.githubusercontent.com/odoo/odoo/17.0/addons/account/data/account_data.xml) | LGPL-3.0 | 5 | `name`, `note` | `erp.payment_term` | yes |
| `shared/erp_incoterms.json` | [Odoo Incoterms](https://raw.githubusercontent.com/odoo/odoo/17.0/addons/account/data/account_incoterms_data.xml) | LGPL-3.0 | 10 | `name`, `code` | `erp.incoterm` | yes |

### E-commerce

| File | Source | License | Least rows | Fields | Used by | Checked 12/2026 |
|------|--------|---------|-----------:|--------|---------|-----------------|
| `shared/beauty_products.json` | [Open Beauty Facts](https://static.openbeautyfacts.org/data/en.openbeautyfacts.org.products.csv.gz) | ODbL | 10,000 | `name`, `brand`, `category` | — | yes |
| `shared/consumer_products.json` | [Open Products Facts](https://static.openproductsfacts.org/data/en.openproductsfacts.org.products.csv.gz) | ODbL | 5,000 | `name`, `brand`, `category` | — | yes |

### Food

| File | Source | License | Least rows | Fields | Used by | Checked 12/2026 |
|------|--------|---------|-----------:|--------|---------|-----------------|
| `shared/food_products.json` | [Open Food Facts](https://static.openfoodfacts.org/data/en.openfoodfacts.org.products.csv.gz) | ODbL | 50,000 | `name`, `brand`, `category`, `country`, `barcode` | — | yes |

### Codes and classifications

| File | Source | License | Least rows | Fields | Used by | Checked 12/2026 |
|------|--------|---------|-----------:|--------|---------|-----------------|
| `shared/naics_codes.json` | [NAICS Industry Codes](https://data.bls.gov/cew/doc/titles/industry/industry_titles.csv) | Public Domain | 1,000 | `code`, `description` | `taxonomy.naics_*` | yes |
| `shared/isic_codes.json` | [ISIC Rev.4 Codes](https://unstats.un.org/unsd/classifications/Econ/Download/In%20Text/ISIC_Rev_4_english_structure.Txt) | Public Domain | 700 | `code`, `description` | `taxonomy.isic_*` | yes |
| `shared/hs_codes.json` | [HS Codes](https://raw.githubusercontent.com/datasets/harmonized-system/master/data/harmonized-system.csv) | Public Domain | 1,000 | `code`, `description` | `taxonomy.hs_*` | yes |
| `shared/mcc_codes.json` | [MCC Codes](https://raw.githubusercontent.com/greggles/mcc-codes/main/mcc_codes.csv) | MIT | 500 | `code`, `description` | `taxonomy.mcc_*` | yes |
| `shared/lei_registry.json` | [LEI Registry](https://api.gleif.org/api/v1/lei-records) | CC0 | 4,000 | `lei`, `name`, `country` | `taxonomy.lei_*` | yes |
| `shared/cofog_codes.json` | [COFOG Codes](https://raw.githubusercontent.com/datasets/cofog/master/data/cofog.csv) | Public Domain | 50 | `code`, `description` | `taxonomy.cofog_*` | yes |
| `shared/atc_codes.json` | [ATC Codes](https://raw.githubusercontent.com/fabkury/atcd/master/WHO%20ATC-DDD%202021-12-03.csv) | Public Domain | 5,000 | `code`, `name` | `taxonomy.atc_*` | yes |
| `shared/un_m49.json` | [UN M.49 Regions](https://raw.githubusercontent.com/lukes/ISO-3166-Countries-with-Regional-Codes/master/all/all.csv) | Public Domain | 240 | `code`, `name`, `region`, `sub_region` | `taxonomy.unm49_*` | yes |
| `shared/iso_3166_2.json` | [ISO 3166-2 Subdivisions](https://raw.githubusercontent.com/olahol/iso-3166-2.json/master/iso-3166-2.json) | MIT | 3,000 | `code`, `name`, `country` | `taxonomy.iso3166_2_*` | yes |
| `shared/ncbi_taxonomy.json` | [NCBI Taxonomy](https://ftp.ncbi.nlm.nih.gov/pub/taxonomy/taxdmp.zip) | Public Domain | 10,000 | `taxon_id`, `scientific_name`, `rank` | `taxonomy.ncbi_*` | no: tables not in the sample |

### Media

| File | Source | License | Least rows | Fields | Used by | Checked 12/2026 |
|------|--------|---------|-----------:|--------|---------|-----------------|
| `shared/musicbrainz_artists.json` | [MusicBrainz Artists](https://data.metabrainz.org/pub/musicbrainz/data/fullexport/) | CC0 | 20,000 | `name`, `sort_name`, `artist_type` | — | no: table not in the sample |
| `shared/imdb_names.json` | [IMDb Names](https://datasets.imdbws.com/name.basics.tsv.gz) | Non-commercial | 20,000 | `name`, `birth_year`, `professions` | — | yes |

### Science

| File | Source | License | Least rows | Fields | Used by | Checked 12/2026 |
|------|--------|---------|-----------:|--------|---------|-----------------|
| `shared/pubchem_compounds.json` | [PubChem Compounds](https://ftp.ncbi.nlm.nih.gov/pubchem/Compound/Extras/CID-Title.gz) | Public Domain | 50,000 | `cid`, `name` | — | yes |

## Formats

Each file is an array of objects with the fields shown above, except `shared/job_titles.json`, which holds two arrays:

```json
{"occupations": [
  {"soc_code": "15-1252.00", "title": "Software Developers", "description": "...", "zone": 4}
], "alternate_titles": [
  {"soc_code": "15-1252.00", "title": "Full Stack Developer"}
]}
```

Some sources leave out fields that have no value. Classification codes are strings, so that leading zeros are kept.
