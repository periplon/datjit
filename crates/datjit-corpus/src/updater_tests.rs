//! Every source is built from a small fixture, and the update as a whole runs against a
//! local server that stands in for all hosts.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use datjit_core::error::DatjitError;
use serde_json::{json, Value as Json};

use crate::fetch::test_server::{Route, TestServer};
use crate::fetch::Fetcher;
use crate::updater::{all_sources, known_sources, update_from, CorpusUpdateReport, Source};

fn gz(text: &str) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(text.as_bytes()).unwrap();
    encoder.finish().unwrap()
}

fn bz2(data: &[u8]) -> Vec<u8> {
    let mut encoder = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn zipped(files: &[(&str, &str)]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, text) in files {
        let options = zip::write::SimpleFileOptions::default();
        writer.start_file(*name, options).unwrap();
        writer.write_all(text.as_bytes()).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn tarred(files: &[(&str, &str)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (name, text) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, name, text.as_bytes())
            .unwrap();
    }
    builder.into_inner().unwrap()
}

/// Tab-separated text from `|`-separated columns.
fn tabs(text: &str) -> String {
    text.replace('|', "\t")
}

fn source(name: &str) -> &'static Source {
    all_sources().find(|s| s.name == name).unwrap()
}

fn fetcher<'a>(server: &TestServer, progress: &'a dyn Fn(&str)) -> Fetcher<'a> {
    let mut fetch = Fetcher::new(Duration::from_secs(10), progress).unwrap();
    fetch.origin = Some(server.origin());
    fetch
}

/// Rows that `name` builds when each `(URL, body)` is available.
fn build(name: &str, bodies: Vec<(&str, Vec<u8>)>) -> Result<Json, DatjitError> {
    let routes = bodies
        .into_iter()
        .map(|(url, body)| Route::new(url.strip_prefix("https:/").unwrap(), body))
        .collect();
    let server = TestServer::start(routes);
    let source = source(name);
    (source.build)(&fetcher(&server, &|_| {}), source.url)
}

#[track_caller]
fn check(name: &str, body: impl Into<Vec<u8>>, expected: Json) {
    let built = build(name, vec![(source(name).url, body.into())]).unwrap();
    assert_eq!(built, expected, "{name}");
}

#[test]
fn test_sources_are_unique_and_complete() {
    let sources: Vec<&Source> = all_sources().collect();
    assert_eq!(known_sources().len(), sources.len());
    for pick in [|s: &Source| s.name, |s: &Source| s.file] {
        let distinct: BTreeSet<&str> = sources.iter().map(|s| pick(s)).collect();
        assert_eq!(distinct.len(), sources.len());
    }
    for s in &sources {
        assert!(s.url.starts_with("https://"), "{}", s.name);
        assert!(s.min_rows > 0, "{}", s.name);
        for text in [s.description, s.license, s.category] {
            assert!(!text.is_empty(), "{}", s.name);
        }
        let dir = s.file.split('/').next();
        assert!(matches!(dir, Some("shared" | "en-US")), "{}", s.name);
    }
}

#[test]
fn test_people_and_places() {
    let names = "https://www2.census.gov/topics/genealogy/1990surnames/";
    let built = build(
        "US Census First Names",
        vec![
            (
                &format!("{names}dist.female.first"),
                b"MARY  2.629  2.629  1\n".to_vec(),
            ),
            (
                &format!("{names}dist.male.first"),
                b"JAMES 3.318 3.318 1\nX NaN 1 2\n".to_vec(),
            ),
        ],
    );
    assert_eq!(
        built.unwrap(),
        json!([
            {"name": "James", "weight": 3.318, "gender": "male"},
            {"name": "Mary", "weight": 2.629, "gender": "female"},
        ])
    );
    check(
        "US Census Surnames",
        zipped(&[
            ("Names.xlsx", "-"),
            (
                "Names.csv",
                "name,rank,count,prop100k\nLEE,2,5,1.5\nSMITH,1,9,8\nALL OTHER NAMES,0,1,99\n",
            ),
        ]),
        json!([{"name": "Smith", "weight": 8.0}, {"name": "Lee", "weight": 1.5}]),
    );
    check(
        "GeoNames Cities",
        zipped(&[(
            "cities15000.txt",
            &tabs(
                "1|Bern|Bern||46.9|7.4|P|PPLC|CH||BE|||x|121631|||Europe/Zurich|d\n\
                 2|Small|Small||1|2|P|PPL|CH||BE|||x|10|||Europe/Zurich|d\n",
            ),
        )]),
        json!([{"name": "Bern", "ascii_name": "Bern", "lat": 46.9, "lng": 7.4, "country": "CH",
                "admin1": "BE", "population": 121_631, "timezone": "Europe/Zurich"}]),
    );
    check(
        "GeoNames Time Zones",
        tabs("CountryCode|TimeZoneId|GMT offset 1. Jan 2026|DST offset 1. Jul 2026|rawOffset (independant of DST)\nCH|Europe/Zurich|1.0|2.0|1.0\nXX|UTC|0|0|0\n"),
        json!([{"timezone": "Europe/Zurich", "country": "CH", "gmt_offset": 1.0}]),
    );
    check(
        "GeoNames Countries",
        tabs("# comment\nCH|CHE|756|SZ|Switzerland|Bern|41290|8516543|EU|.ch|CHF|Franc|41|####|x|de-CH,fr-CH|1||\n"),
        json!([{"code": "CH", "iso3": "CHE", "name": "Switzerland", "capital": "Bern",
                "population": 8_516_543, "continent": "EU", "currency_code": "CHF",
                "currency_name": "Franc", "phone_prefix": "41", "languages": "de-CH,fr-CH"}]),
    );
    check(
        "GeoNames Admin1 Regions",
        tabs("US.CA|California|California|1\nCH.BE|Bern|Bern|2\n"),
        json!([{"country": "CH", "code": "BE", "name": "Bern"},
               {"country": "US", "code": "CA", "name": "California"}]),
    );
    check(
        "US Postal Codes",
        zipped(&[
            ("readme.txt", "read me"),
            (
                "US.txt",
                &tabs("US|99553|Akutan|Alaska|AK|East|013|||54.1|-165.7|1\n"),
            ),
        ]),
        json!([{"zip": "99553", "city": "Akutan", "state": "Alaska", "state_code": "AK",
                "lat": 54.1, "lng": -165.7}]),
    );
}

#[test]
fn test_jobs_categories_and_codes() {
    let onet = source("O*NET Job Titles").url;
    let onet_files = |alternates: &str| {
        let occupations = "O*NET-SOC Code|Title|Description\n11-1|Boss|Leads.\n11-2|Aide|Helps.\n";
        build(
            "O*NET Job Titles",
            vec![
                (&format!("{onet}Occupation"), tabs(occupations).into_bytes()),
                (
                    &format!("{onet}Job"),
                    tabs("O*NET-SOC Code|Job Zone\n11-1|5\n").into_bytes(),
                ),
                (&format!("{onet}Alternate"), tabs(alternates).into_bytes()),
            ],
        )
    };
    assert_eq!(
        onet_files("O*NET-SOC Code|Alternate Title|Short Title|Source(s)\n11-1|Chief|n/a|08\n")
            .unwrap(),
        json!({
            "occupations": [
                {"soc_code": "11-1", "title": "Boss", "description": "Leads.", "zone": 5},
                {"soc_code": "11-2", "title": "Aide", "description": "Helps."},
            ],
            "alternate_titles": [{"soc_code": "11-1", "title": "Chief"}],
        })
    );
    assert!(onet_files("O*NET-SOC Code|Alternate Title\n").is_err());

    check(
        "Google Product Categories",
        "# Version\n1 - Animals & Pet Supplies\n3237 - Animals & Pet Supplies > Live Animals\n",
        json!([
            {"id": 1, "name": "Animals & Pet Supplies", "path": "Animals & Pet Supplies"},
            {"id": 3237, "name": "Live Animals", "path": "Animals & Pet Supplies > Live Animals"},
        ]),
    );
    let cldr = source("CLDR Currencies").url;
    let digits =
        json!({"supplemental": {"currencyData": {"fractions": {"JPY": {"_digits": "0"}}}}});
    let names = json!({"main": {"en": {"numbers": {"currencies": {
        "JPY": {"displayName": "Japanese Yen", "symbol": "¥"},
        "CHF": {"displayName": "Swiss Franc"},
    }}}}});
    let built = build(
        "CLDR Currencies",
        vec![
            (
                &format!("{cldr}cldr-core/"),
                digits.to_string().into_bytes(),
            ),
            (
                &format!("{cldr}cldr-numbers-full/"),
                names.to_string().into_bytes(),
            ),
        ],
    );
    assert_eq!(
        built.unwrap(),
        json!([
            {"code": "CHF", "name": "Swiss Franc", "symbol": "CHF", "decimal_digits": 2},
            {"code": "JPY", "name": "Japanese Yen", "symbol": "¥", "decimal_digits": 0},
        ])
    );
    check(
        "ISO 639 Languages",
        "\u{feff}ger|deu|de|German|allemand\nace|||Achinese|aceh\n",
        json!([{"code": "de", "alpha3": "ger", "name": "German"}]),
    );
    check(
        "IANA MIME Types",
        r#"<registry xmlns="http://www.iana.org/assignments" id="media-types"><title>T</title>
           <registry id="text"><record><name>csv</name><file type="template">text/csv</file></record></registry>
           <registry id="other"><record><name>x</name></record></registry></registry>"#,
        json!([{"mime_type": "text/csv", "category": "text"}]),
    );
    check(
        "OurAirports",
        "id,type,name,latitude_deg,longitude_deg,iso_country,municipality,iata_code\n\
         1,large_airport,\"Zurich, Airport\",47.4,8.5,CH,Zurich,ZRH\n\
         2,heliport,Pad,1,2,CH,Bern,XXX\n3,medium_airport,None,1,2,CH,Bern,\n",
        json!([{"iata_code": "ZRH", "name": "Zurich, Airport", "city": "Zurich", "country": "CH",
                "lat": 47.4, "lng": 8.5, "airport_type": "large_airport"}]),
    );
    check(
        "OpenFlights Airlines",
        "4559,\"Swiss\",\\N,\"LX\",\"SWR\",\"SWISS\",\"Switzerland\",\"Y\"\n\
         2,\"Gone\",\\N,\"GG\",\"GGG\",\"G\",\"X\",\"N\"\n3,\"NoCode\",\\N,\"-\",\"N\",\"G\",\"X\",\"Y\"\n",
        json!([{"name": "Swiss", "iata": "LX", "icao": "SWR", "country": "Switzerland"}]),
    );
    check(
        "CSS Color Names",
        r##"{"red": "#ff0000", "aqua": "#00ffff"}"##,
        json!([{"name": "aqua", "hex": "#00ffff"}, {"name": "red", "hex": "#ff0000"}]),
    );
    check(
        "Cryptocurrencies",
        r#"{"BTC": "Bitcoin"}"#,
        json!([{"symbol": "BTC", "name": "Bitcoin"}]),
    );
}

#[test]
fn test_foods_institutions_and_companies() {
    check(
        "USDA Foods",
        zipped(&[
            (
                "d/food_category.csv",
                "id,code,description\n9,0900,Fruits\n",
            ),
            ("d/input_food.csv", "description\nno\n"),
            (
                "d/food.csv",
                "fdc_id,data_type,description,food_category_id\n\
                 1,foundation_food,\"Figs, raw\",9\n2,sub_sample_food,no,9\n",
            ),
        ]),
        json!([{"name": "Figs, raw", "category": "Fruits"}]),
    );
    check(
        "IPEDS Institutions",
        zipped(&[(
            "hd2023.csv",
            "\u{feff}UNITID,INSTNM,CITY,STABBR,ICLEVEL,CONTROL\n1,Reed College,Portland,OR,1,2\n",
        )]),
        json!([{"name": "Reed College", "city": "Portland", "state": "OR",
                "control": "Private nonprofit", "level": "Four-year"}]),
    );
    check(
        "ISO 4217 Currencies",
        "<ISO_4217><CcyTbl>\
         <CcyNtry><CtryNm>FRANCE</CtryNm><CcyNm>Euro</CcyNm><Ccy>EUR</Ccy><CcyNbr>978</CcyNbr><CcyMnrUnts>2</CcyMnrUnts></CcyNtry>\
         <CcyNtry><CtryNm>ITALY</CtryNm><CcyNm>Euro</CcyNm><Ccy>EUR</Ccy><CcyNbr>978</CcyNbr><CcyMnrUnts>2</CcyMnrUnts></CcyNtry>\
         <CcyNtry><CtryNm>ANTARCTICA</CtryNm><CcyNm>No universal currency</CcyNm></CcyNtry>\
         <CcyNtry><CtryNm>X</CtryNm><CcyNm>Gold</CcyNm><Ccy>XAU</Ccy><CcyNbr>959</CcyNbr><CcyMnrUnts>N.A.</CcyMnrUnts></CcyNtry>\
         </CcyTbl></ISO_4217>",
        json!([{"code": "EUR", "name": "Euro", "numeric_code": "978", "minor_units": 2},
               {"code": "XAU", "name": "Gold", "numeric_code": "959"}]),
    );
    check(
        "SEC Stock Tickers",
        r#"{"fields": ["cik", "name", "ticker", "exchange"],
            "data": [[320193, "Apple Inc.", "AAPL", "Nasdaq"], [1, "None", "", null]]}"#,
        json!([{"ticker": "AAPL", "name": "Apple Inc.", "cik": 320_193, "exchange": "Nasdaq"}]),
    );
    check(
        "Best Buy Open Products",
        r#"[{"name": "AAA", "sku": 43900, "price": 5.49, "manufacturer": "D",
             "category": [{"name": "All"}, {"name": "Batteries"}], "description": "x"}, {"sku": 1}]"#,
        json!([{"name": "AAA", "sku": "43900", "price": 5.49, "manufacturer": "D",
                "category": "Batteries", "description": "x"}]),
    );
    let company = |name: &str| json!({"companyLabel": {"value": name}});
    check(
        "Wikidata Companies",
        json!({"results": {"bindings": [company("Q312"), company("Qantas"), company("Qantas")]}})
            .to_string(),
        json!([{"name": "Qantas", "country": "", "industry": ""}]),
    );
    check(
        "German Handelsregister",
        bz2(concat!(
            r#"{"all_attributes": {"_registerArt": "HRB", "federal_state": "Hamburg", "registered_office": "Hamburg"}, "#,
            r#""company_number": "K1101R_HRB150148", "current_status": "currently registered", "#,
            r#""name": "olly UG (haftungsbeschränkt)", "registered_address": "Waidmannstraße 1, 22769 Hamburg."}"#,
            "\n{}\n",
        )
        .as_bytes()),
        json!([{"name": "olly UG (haftungsbeschränkt)", "city": "Hamburg", "state": "Hamburg",
                "register": "HRB", "status": "currently registered"}]),
    );
}

#[test]
fn test_accounting_plans_leave_out_and_report_missing_countries() {
    let url = "/raw.githubusercontent.com/odoo/odoo/18.0/addons/";
    let server = TestServer::start(vec![
        Route::new(
            &format!("{url}l10n_es/"),
            "id,code_prefix_start,name,name@es\na,1,Financing,Financiación\nb,10,Capital,\n",
        ),
        Route::new(
            &format!("{url}l10n_de/"),
            "code,name,name@de\n0027,Software,EDV-Software\n0135,Rights,Rechte\n",
        ),
    ]);
    let notes = std::cell::RefCell::new(Vec::new());
    let progress = |note: &str| notes.borrow_mut().push(note.to_string());
    let source = source("European Accounting Plans");
    let built = (source.build)(&fetcher(&server, &progress), source.url).unwrap();
    let row = |country: &str, code: &str, name: &str, name_en: &str, level: usize| json!({"country": country, "code": code, "name": name, "name_en": name_en, "level": level});
    assert_eq!(
        built,
        json!([
            row("DE", "0", "EDV-Software", "Software", 1),
            row("DE", "00", "EDV-Software", "Software", 2),
            row("DE", "01", "Rechte", "Rights", 2),
            row("ES", "1", "Financiación", "Financing", 1),
            row("ES", "10", "Capital", "Capital", 2),
        ])
    );
    let notes = notes.borrow();
    assert_eq!(notes.len(), 4, "{notes:?}");
    assert!(notes[0].contains("without FR") && notes[0].contains("404"));
}

#[test]
fn test_odoo_sources() {
    check(
        "Odoo Countries",
        r#"<odoo><data noupdate="1"><record id="ad" model="res.country">
           <field name="name">Andorra</field><field name="code">ad</field>
           <field name="currency_id" ref="EUR" /><field eval="376" name="phone_code" />
           </record></data></odoo>"#,
        json!([{"name": "Andorra", "code": "AD", "phone_code": "376", "currency_code": "EUR"}]),
    );
    check(
        "Odoo States/Provinces",
        "\"id\",\"country_id:id\",\"name\",\"code\"\nstate_au_2,au,\"New South Wales\",\"NSW\"\n",
        json!([{"name": "New South Wales", "code": "NSW", "country_code": "AU"}]),
    );
    check(
        "Odoo Currencies",
        r#"<odoo><data noupdate="1"><record id="VEF" model="res.currency">
           <field name="name">VEF</field><field name="full_name">Venezuelan bolívar fuerte</field>
           <field name="symbol">Bs.F</field><field name="rounding">0.01</field>
           <field name="active" eval="False"/></record></data></odoo>"#,
        json!([{"name": "Venezuelan bolívar fuerte", "code": "VEF", "symbol": "Bs.F",
                "rounding": 0.01, "position": "before"}]),
    );
    let account_data = r#"<odoo>
        <record id="t15" model="account.payment.term"><field name="name">15 Days</field>
          <field name="note">Due &amp; payable</field></record></odoo>"#;
    check(
        "Odoo Payment Terms",
        account_data,
        json!([{"name": "15 Days", "note": "Due & payable"}]),
    );
    check(
        "Odoo Incoterms",
        r#"<odoo><record id="i" model="account.incoterms"><field name="name">EX WORKS</field>
           <field name="code">EXW</field></record></odoo>"#,
        json!([{"name": "EX WORKS", "code": "EXW"}]),
    );
}

#[test]
fn test_unit_factors_are_relative_to_the_reference_unit() {
    let unit = |name: &str, kind: &str, factor: &str| {
        format!(
            r#"<record id="{name}" model="uom.uom"><field name="name">{name}</field>
               <field name="category_id" ref="categ"/><field name="uom_type">{kind}</field>
               {factor}</record>"#
        )
    };
    let xml = format!(
        r#"<odoo><record id="categ" model="uom.category"><field name="name">Weight</field></record>
           {}{}{}{}{}</odoo>"#,
        unit("kg", "reference", ""),
        unit("g", "smaller", r#"<field name="factor" eval="1000"/>"#),
        unit("t", "bigger", r#"<field name="factor_inv" eval="1000"/>"#),
        unit("half", "smaller", r#"<field name="factor" eval="4 / 2"/>"#),
        unit(
            "odd",
            "bigger",
            r#"<field name="factor_inv" eval="len(x)"/>"#
        ),
    );
    let row = |name: &str, kind: &str, factor: f64| json!({"name": name, "category": "Weight", "uom_type": kind, "factor": factor});
    check(
        "Odoo Units of Measure",
        xml,
        json!([
            row("kg", "reference", 1.0),
            row("g", "smaller", 1000.0),
            row("t", "bigger", 0.001),
            row("half", "smaller", 2.0),
        ]),
    );
}

#[test]
fn test_code_lists() {
    let one = |code: &str, text: &str| json!([{"code": code, "description": text}]);
    check(
        "NAICS Industry Codes",
        "\"industry_code\",\"industry_title\"\r\n\"10\",\"10 Total, all industries\"\r\n\
         \"1011\",\"1011 Natural resources and mining\"\r\n\
         \"11\",\"NAICS 11 Agriculture, forestry, fishing and hunting\"\r\n\
         \"335911\",\"NAICS17 335911 Storage battery manufacturing\"\r\n",
        one("11", "Agriculture, forestry, fishing and hunting"),
    );
    check(
        "ISIC Rev.4 Codes",
        "Code\tDescription\nA\tFarming\n",
        one("A", "Farming"),
    );
    check(
        "ISIC Rev.4 Codes",
        "\"Code\",\"Description\"\r\n\"A\",\"Agriculture, forestry and fishing\"\r\n",
        one("A", "Agriculture, forestry and fishing"),
    );
    check(
        "HS Codes",
        "section,hscode,description,parent,level\nI,01,Animals; live,TOTAL,2\n\
         I,010121,\"Horses; live, pure-bred breeding animals\",0101,6\n",
        one("01", "Animals; live"),
    );
    check(
        "MCC Codes",
        "mcc,edited_description,combined_description,usda_description,irs_description,irs_reportable\n\
         0763,Agricultural Co-operatives,Agricultural Co-operatives,Agricultural Co-operatives,Agricultural Cooperative,Yes\n",
        one("0763", "Agricultural Co-operatives"),
    );
    check(
        "COFOG Codes",
        "Code,Description_EN,Description_FR,Description_ES,ExplanatoryNote\r\n\
         01,General public services,Services généraux des administrations publiques,Servicios públicos generales,\r\n",
        one("01", "General public services"),
    );
    check(
        "ATC Codes",
        "atc_code,atc_name,ddd,uom,adm_r,note\nB,blood,1,g,O,NA\nA,gut,NA,NA,NA,NA\nB,other,3,g,P,NA\n",
        json!([{"code": "A", "name": "gut"}, {"code": "B", "name": "blood"}]),
    );
    check(
        "UN M.49 Regions",
        "name,alpha-2,alpha-3,country-code,iso_3166-2,region,sub-region,intermediate-region,region-code\n\
         Albania,AL,ALB,008,ISO 3166-2:AL,Europe,Southern Europe,\"\",150\n",
        json!([{"code": "008", "name": "Albania", "region": "Europe", "sub_region": "Southern Europe"}]),
    );
    check(
        "ISO 3166-2 Subdivisions",
        r#"{"AF": {"name": "Afghanistan", "divisions": {"AF-BDS": "Badakhshān", "AF-BAL": "Balkh"}}}"#,
        json!([{"code": "AF-BAL", "name": "Balkh", "country": "AF"},
               {"code": "AF-BDS", "name": "Badakhshān", "country": "AF"}]),
    );
    check(
        "NCBI Taxonomy",
        zipped(&[
            ("names.dmp", "9606\t|\thuman\t|\t\t|\tcommon name\t|\n9606\t|\tHomo sapiens\t|\t\t|\tscientific name\t|\n2\t|\tBacteria\t|\t\t|\tscientific name\t|\n"),
            ("nodes.dmp", "9606\t|\t9605\t|\tspecies\t|\tHS\t|\n2\t|\t1\t|\tsuperkingdom\t|\t\t|\n"),
        ]),
        json!([{"taxon_id": 9606, "scientific_name": "Homo sapiens", "rank": "species"}]),
    );
}

/// A renamed column must not turn into data of another column.
#[test]
fn test_missing_columns_are_errors() {
    let table = "id,label,other,more\n1,a,b,c\n2,d,e,f\n";
    for name in [
        "NAICS Industry Codes",
        "ISIC Rev.4 Codes",
        "HS Codes",
        "MCC Codes",
        "COFOG Codes",
        "ATC Codes",
        "UN M.49 Regions",
        "OurAirports",
        "Odoo States/Provinces",
    ] {
        let err = build(name, vec![(source(name).url, table.into())]).unwrap_err();
        assert!(err.to_string().contains("column"), "{name}: {err}");
    }
    let tabbed = table.replace(',', "\t");
    let name = "GeoNames Time Zones";
    let err = build(name, vec![(source(name).url, tabbed.clone().into())]).unwrap_err();
    assert!(err.to_string().contains("column"), "{err}");
    let onet = source("O*NET Job Titles");
    let err = build(onet.name, vec![(onet.url, tabbed.clone().into())]).unwrap_err();
    assert!(err.to_string().contains("column"), "{err}");
    for name in ["IMDb Names", "Open Food Facts", "Open Beauty Facts"] {
        let without_brand = tabbed
            .replace("label", "product_name")
            .replace("other", "primaryName");
        let err = build(name, vec![(source(name).url, gz(&without_brand))]).unwrap_err();
        assert!(err.to_string().contains("column"), "{name}: {err}");
    }
    for (name, file) in [
        ("US Census Surnames", "Names.csv"),
        ("IPEDS Institutions", "hd2023.csv"),
    ] {
        let text = table.replace("label", "instnm").replace("id,", "name,");
        let body = zipped(&[(file, &text)]);
        let err = build(name, vec![(source(name).url, body)]).unwrap_err();
        assert!(err.to_string().contains("column"), "{name}: {err}");
    }
    let foods = |categories: &str, foods: &str| {
        let body = zipped(&[("food_category.csv", categories), ("food.csv", foods)]);
        build("USDA Foods", vec![(source("USDA Foods").url, body)])
    };
    assert!(foods("id,code,title\n1,2,x\n", "description\nFig\n").is_err());
    assert!(foods("id,code,description\n1,2,x\n", "description\nFig\n").is_err());
    let sec = r#"{"fields": ["name", "ticker"], "data": [["Apple", "AAPL"]]}"#;
    let name = "SEC Stock Tickers";
    assert!(build(name, vec![(source(name).url, sec.into())]).is_err());
}

#[test]
fn test_lei_pages_end_at_an_empty_page_but_not_at_a_failed_one() {
    let base = source("LEI Registry").url;
    let page = |n: usize| format!("{base}?page[size]=100&page[number]={n}");
    let record = json!({"data": [{"attributes": {"lei": "L1", "entity": {
        "legalName": {"name": "Acme"}, "jurisdiction": "US-WY"}}}]});
    let first = (page(1), record.to_string().into_bytes());
    let empty = (page(2), br#"{"data": []}"#.to_vec());
    let pages = |list: Vec<&(String, Vec<u8>)>| {
        let bodies = list.iter().map(|(url, body)| (url.as_str(), body.clone()));
        build("LEI Registry", bodies.collect())
    };
    let built = pages(vec![&first, &empty]).unwrap();
    assert_eq!(
        built,
        json!([{"lei": "L1", "name": "Acme", "country": "US"}])
    );
    assert!(pages(vec![&first]).is_err());
}

#[test]
fn test_musicbrainz_reads_the_artist_table_of_the_latest_dump() {
    let base = source("MusicBrainz Artists").url;
    let artists = tabs(
        "1|g|Björk|Björk|||||||1|x\n2|g|\\N|x|||||||1|x\n3|g|日本|x|||||||1|x\n\
         4|g|Queen|Queen|||||||2|x\n\\.\n",
    );
    let dump = bz2(&tarred(&[
        ("mbdump/area", "1\tx\ty\tz\n"),
        ("mbdump/artist", &artists),
        ("mbdump/artist_alias", "1\tx\tNot this\tz\n"),
    ]));
    let built = build(
        "MusicBrainz Artists",
        vec![
            (&format!("{base}LATEST"), b"20250604-001234\n".to_vec()),
            (&format!("{base}20250604-001234/mbdump.tar.bz2"), dump),
        ],
    );
    assert_eq!(
        built.unwrap(),
        json!([{"name": "Björk", "sort_name": "Björk", "artist_type": "Person"},
               {"name": "Queen", "sort_name": "Queen", "artist_type": "Group"}])
    );
    let latest = format!("{base}LATEST");
    assert!(build("MusicBrainz Artists", vec![(&latest, b"<html>".to_vec())]).is_err());
}

#[test]
fn test_streamed_catalogs() {
    check(
        "Open Food Facts",
        gz(&tabs(
            "code|product_name|brands|categories|categories_en|countries_en\n\
             1|\"Quote bar|B|en:x|Snacks|France\n2|日本|B|||\n3|Tea||||\n\
             4|Broken\nline|Not a name|\n",
        )),
        json!([
            {"name": "\"Quote bar", "brand": "B", "category": "Snacks", "country": "France",
             "barcode": "1"},
            {"name": "Tea", "brand": "", "category": "", "country": "", "barcode": "3"},
        ]),
    );
    for name in ["Open Beauty Facts", "Open Products Facts"] {
        check(
            name,
            gz(&tabs(
                "code|product_name|brands_tags|brands_en|categories_tags|categories_en|countries_en\n\
                 1|Soap|xx:b|B|en:soaps|Soaps|France\n2|Comb|||||\n\
                 3|Broken|a line\nbreak|Not a name|c\n",
            )),
            json!([{"name": "Soap", "brand": "B", "category": "Soaps"}, {"name": "Comb"}]),
        );
    }
    check(
        "PubChem Compounds",
        gz("1\tAcetylcarnitine\nbad\n6\t1-Chloro-2,4-dinitrobenzene\n"),
        json!([{"cid": 1, "name": "Acetylcarnitine"},
               {"cid": 6, "name": "1-Chloro-2,4-dinitrobenzene"}]),
    );
    check(
        "IMDb Names",
        gz(&tabs(
            "nconst|primaryName|birthYear|deathYear|primaryProfession|knownForTitles\n\
             nm1|Fred Astaire|1899|1987|actor|tt1\nnm2|Ann \"A|\\N|\\N|\\N|\\N\n",
        )),
        json!([{"name": "Fred Astaire", "birth_year": 1899, "professions": "actor"},
               {"name": "Ann \"A"}]),
    );
}

const COLORS: &str = "/raw.githubusercontent.com/bahamas10/";
const COINS: &str = "/raw.githubusercontent.com/crypti/";

fn names_json(rows: usize) -> String {
    let map: serde_json::Map<String, Json> =
        (0..rows).map(|i| (format!("n{i}"), json!("x"))).collect();
    Json::Object(map).to_string()
}

/// Update colors and cryptocurrencies in `dir` from `routes`.
fn update(dir: &Path, routes: Vec<Route>) -> Result<CorpusUpdateReport, DatjitError> {
    let server = TestServer::start(routes);
    let sources = [source("CSS Color Names"), source("Cryptocurrencies")];
    update_from(&fetcher(&server, &|_| {}), sources.into_iter(), dir)
}

fn installed_rows(dir: &Path, file: &str) -> usize {
    let raw = fs::read(dir.join(file)).unwrap();
    serde_json::from_slice::<Vec<Json>>(&raw).unwrap().len()
}

#[test]
fn test_bad_downloads_never_replace_an_installed_file() {
    let dir = tempfile::tempdir().unwrap();
    let good = |rows: usize| Route::new(COLORS, names_json(rows));
    let coins = |rows: usize| Route::new(COINS, names_json(rows));
    let report = update(dir.path(), vec![good(400), coins(1000)]).unwrap();
    assert_eq!(
        report.files_updated,
        ["shared/color_names.json", "shared/cryptocurrencies.json"]
    );
    assert!(report.files_failed.is_empty());

    let bad = [
        (Route::new(COLORS, "{}"), "0 rows"),
        (good(139), "139 rows, expected at least 140"),
        (good(359), "keeping the 400 already installed"),
        (Route::new(COLORS, "not JSON"), "parse JSON"),
        (Route::new(COLORS, "<html></html>"), "HTML page"),
        (Route::new(COLORS, names_json(400)).status(503), "503"),
        (
            Route::new(COLORS, names_json(400)).cut_off(),
            "read download",
        ),
    ];
    for (route, problem) in bad {
        let report = update(dir.path(), vec![route, coins(1001)]).unwrap();
        assert_eq!(report.files_updated, ["shared/cryptocurrencies.json"]);
        let (name, error) = &report.files_failed[0];
        assert_eq!(name, "CSS Color Names");
        assert!(error.contains(problem), "{problem}: {error}");
        assert_eq!(installed_rows(dir.path(), "shared/color_names.json"), 400);
    }
    assert_eq!(
        installed_rows(dir.path(), "shared/cryptocurrencies.json"),
        1001
    );

    // A dataset may shrink a little.
    update(dir.path(), vec![good(360), coins(1001)]).unwrap();
    assert_eq!(installed_rows(dir.path(), "shared/color_names.json"), 360);
    assert_eq!(files_in(dir.path()), ["shared"]);
}

/// Names in a corpus directory, apart from the lock file that an update leaves there.
fn files_in(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != crate::install::LOCK_FILE)
        .collect()
}

#[test]
fn test_update_that_cannot_install_everything_installs_nothing() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("shared/cryptocurrencies.json")).unwrap();
    let routes = vec![
        Route::new(COLORS, names_json(200)),
        Route::new(COINS, names_json(1000)),
    ];
    assert!(update(dir.path(), routes).is_err());
    assert!(!dir.path().join("shared/color_names.json").exists());
}

/// A service that refuses is named with its answer, and its installed file stays.
#[test]
fn test_every_source_reports_a_refusal() {
    let page = "\n<!DOCTYPE html>\n<html><title>Request Rejected</title></html>";
    let refusals = [
        (Route::new("/", "denied").status(403), "HTTP 403"),
        (Route::new("/", page).status(429), "HTTP 429"),
        (Route::new("/", page), "answered with an HTML page"),
    ];
    for (refusal, expected) in refusals {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("shared")).unwrap();
        fs::create_dir_all(dir.path().join("en-US")).unwrap();
        let refused = || all_sources().filter(|s| s.name != "Cryptocurrencies");
        for source in refused() {
            fs::write(dir.path().join(source.file), "[1]").unwrap();
        }
        let server = TestServer::start(vec![Route::new(COINS, names_json(1000)), refusal]);
        let report = update_from(&fetcher(&server, &|_| {}), all_sources(), dir.path()).unwrap();
        assert_eq!(report.files_failed.len(), refused().count());
        for (source, (name, problem)) in refused().zip(&report.files_failed) {
            assert_eq!(name, source.name);
            assert!(problem.contains(expected), "{name}: {problem}");
            let host = source.url.split('/').nth(2).unwrap();
            assert!(problem.contains(host), "{name}: {problem}");
            let kept = fs::read_to_string(dir.path().join(source.file)).unwrap();
            assert_eq!(kept, "[1]", "{name}");
        }
    }
}

#[test]
fn test_user_agent_names_the_program_and_nobody() {
    let program = concat!("datjit/", env!("CARGO_PKG_VERSION"));
    let server = TestServer::start(Vec::new());
    for source in all_sources() {
        assert!((source.build)(&fetcher(&server, &|_| {}), source.url).is_err());
    }
    let allowed = [
        program.to_string(),
        format!("{program} (+https://github.com/periplon/datjit)"),
    ];
    let sent = server.user_agents();
    assert!(sent.len() >= all_sources().count());
    for user_agent in sent {
        assert!(allowed.contains(&user_agent), "{user_agent}");
    }
}

#[test]
fn test_update_without_any_usable_download_fails() {
    let dir = tempfile::tempdir().unwrap();
    let err = update(dir.path(), Vec::new()).err().unwrap();
    assert!(err.to_string().contains("all downloads failed"), "{err}");
    assert_eq!(files_in(dir.path()), [""; 0]);
}
