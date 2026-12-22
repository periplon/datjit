//! Reference data of the Odoo ERP: countries, currencies, units and accounting terms.

use datjit_core::error::DatjitError;
use serde_json::{json, Value as Json};

use crate::fetch::{cell, csv_table, xml_records, Fetcher, XmlRecord};
use crate::updater::{without_empty, Source};

macro_rules! odoo {
    ($file:literal) => {
        concat!("https://raw.githubusercontent.com/odoo/odoo/17.0/", $file)
    };
}

pub(crate) const SOURCES: &[Source] = &[
    Source {
        name: "Odoo Countries",
        description: "200+ countries with phone codes and VAT labels from Odoo ERP",
        url: odoo!("odoo/addons/base/data/res_country_data.xml"),
        license: "LGPL-3.0",
        category: "erp",
        file: "shared/erp_countries.json",
        min_rows: 200,
        build: countries,
    },
    Source {
        name: "Odoo States/Provinces",
        description: "700+ states/provinces for 40+ countries from Odoo ERP",
        url: odoo!("odoo/addons/base/data/res.country.state.csv"),
        license: "LGPL-3.0",
        category: "erp",
        file: "shared/erp_states.json",
        min_rows: 500,
        build: states,
    },
    Source {
        name: "Odoo Currencies",
        description: "190+ currencies with symbols and rounding from Odoo ERP",
        url: odoo!("odoo/addons/base/data/res_currency_data.xml"),
        license: "LGPL-3.0",
        category: "erp",
        file: "shared/erp_currencies.json",
        min_rows: 100,
        build: currencies,
    },
    Source {
        name: "Odoo Units of Measure",
        description: "Units of measure with conversion factors from Odoo ERP",
        url: odoo!("addons/uom/data/uom_data.xml"),
        license: "LGPL-3.0",
        category: "erp",
        file: "shared/erp_uom.json",
        min_rows: 10,
        build: units,
    },
    Source {
        name: "Odoo Payment Terms",
        description: "Standard payment terms from Odoo ERP accounting",
        url: odoo!("addons/account/data/account_data.xml"),
        license: "LGPL-3.0",
        category: "erp",
        file: "shared/erp_payment_terms.json",
        min_rows: 5,
        build: payment_terms,
    },
    Source {
        name: "Odoo Incoterms",
        description: "International commercial terms from Odoo ERP",
        url: odoo!("addons/account/data/account_incoterms_data.xml"),
        license: "LGPL-3.0",
        category: "erp",
        file: "shared/erp_incoterms.json",
        min_rows: 10,
        build: incoterms,
    },
];

/// Records of `model` in an Odoo data file.
fn records(xml: &[u8], model: &str) -> Result<Vec<XmlRecord>, DatjitError> {
    let mut found = Vec::new();
    xml_records(xml, "record", |record| {
        if record.attribute("model") == model {
            found.push(record);
        }
        true
    })?;
    Ok(found)
}

/// Value of a `<field>`: its text or, for a computed field, its Python expression.
fn field<'r>(record: &'r XmlRecord, name: &str) -> &'r str {
    let field = record.children.iter().find(|c| c.attribute("name") == name);
    field.map_or("", |f| match f.text.trim() {
        "" => f.attribute("eval"),
        text => text,
    })
}

/// External id that a `<field>` refers to.
fn reference<'r>(record: &'r XmlRecord, name: &str) -> &'r str {
    let field = record.children.iter().find(|c| c.attribute("name") == name);
    field.map_or("", |f| f.attribute("ref"))
}

/// Strip module prefix from an Odoo external ID: "base.EUR" → "EUR"
fn strip_module_prefix(ref_id: &str) -> &str {
    ref_id.rsplit('.').next().unwrap_or(ref_id)
}

/// Value of a number or of a quotient such as `1/2.54`.
fn eval_number(expression: &str) -> Option<f64> {
    let number = |text: &str| text.trim().parse::<f64>().ok();
    let value = match expression.split_once('/') {
        Some((a, b)) => number(a)? / number(b)?,
        None => number(expression)?,
    };
    value.is_finite().then_some(value)
}

fn countries(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    Ok(records(&fetch.get(url)?, "res.country")?
        .iter()
        .filter(|r| !field(r, "name").is_empty() && !field(r, "code").is_empty())
        .map(|r| {
            without_empty(json!({
                "name": field(r, "name"),
                "code": field(r, "code").to_uppercase(),
                "phone_code": field(r, "phone_code"),
                "currency_code": strip_module_prefix(reference(r, "currency_id")),
                "vat_label": field(r, "vat_label"),
            }))
        })
        .collect())
}

fn states(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let (header, rows) = csv_table(&fetch.text(url)?, b',')?;
    let (name, code) = (Some(header.need("name")?), Some(header.need("code")?));
    let country = Some(header.need("country_id:id")?);
    Ok(rows
        .iter()
        .filter(|r| !cell(r, name).is_empty())
        .map(|r| {
            json!({
                "name": cell(r, name),
                "code": cell(r, code),
                "country_code": strip_module_prefix(cell(r, country)).to_uppercase(),
            })
        })
        .collect())
}

fn currencies(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let or = |text: &str, default: &str| -> String {
        if text.is_empty() { default } else { text }.to_string()
    };
    Ok(records(&fetch.get(url)?, "res.currency")?
        .iter()
        .map(|r| {
            let code = strip_module_prefix(r.attribute("id"));
            json!({
                "name": or(field(r, "full_name"), code),
                "code": code,
                "symbol": or(field(r, "symbol"), code),
                "rounding": eval_number(field(r, "rounding")).unwrap_or(0.01),
                "position": or(field(r, "position"), "before"),
            })
        })
        .collect())
}

/// `factor` says how many of a unit make up the reference unit of its category; larger
/// units give the inverse, `factor_inv`, instead. Units with neither are left out.
fn units(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    let xml = fetch.get(url)?;
    let categories = records(&xml, "uom.category")?;
    let category_name = |id: &str| -> String {
        let id = strip_module_prefix(id);
        let category = categories
            .iter()
            .find(|c| strip_module_prefix(c.attribute("id")) == id);
        category.map_or(id, |c| field(c, "name")).to_string()
    };
    Ok(records(&xml, "uom.uom")?
        .iter()
        .filter_map(|r| {
            let uom_type = match field(r, "uom_type") {
                "" => "reference",
                other => other,
            };
            let inverse = || eval_number(field(r, "factor_inv")).map(|f| 1.0 / f);
            let factor = match (field(r, "factor"), field(r, "factor_inv")) {
                ("", "") if uom_type == "reference" => Some(1.0),
                ("", _) => inverse(),
                (factor, _) => eval_number(factor),
            };
            let factor = factor.filter(|f| f.is_finite() && *f > 0.0)?;
            let category = reference(r, "category_id");
            if field(r, "name").is_empty() || category.is_empty() {
                return None;
            }
            Some(json!({
                "name": field(r, "name"),
                "category": category_name(category),
                "uom_type": uom_type,
                "factor": factor,
            }))
        })
        .collect())
}

fn payment_terms(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    Ok(records(&fetch.get(url)?, "account.payment.term")?
        .iter()
        .filter(|r| !field(r, "name").is_empty())
        .map(|r| without_empty(json!({"name": field(r, "name"), "note": field(r, "note")})))
        .collect())
}

fn incoterms(fetch: &Fetcher, url: &str) -> Result<Json, DatjitError> {
    Ok(records(&fetch.get(url)?, "account.incoterms")?
        .iter()
        .filter(|r| !field(r, "name").is_empty() && !field(r, "code").is_empty())
        .map(|r| json!({"name": field(r, "name"), "code": field(r, "code")}))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_odoo_xml_records() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<odoo>
    <record id="base.es" model="res.country">
        <field name="name">Spain</field>
        <field name="code">ES</field>
        <field name="phone_code">34</field>
        <field name="currency_id" ref="base.EUR"/>
        <field name="vat_label">NIF</field>
    </record>
    <record id="base.fr" model="res.country">
        <field name="name">France</field>
        <field name="code">FR</field>
        <field name="phone_code">33</field>
        <field name="currency_id" ref="base.EUR"/>
    </record>
    <record id="base.other" model="res.partner">
        <field name="name">Should be skipped</field>
    </record>
</odoo>"#;

        let found = records(xml.as_bytes(), "res.country").unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(field(&found[0], "name"), "Spain");
        assert_eq!(field(&found[0], "code"), "ES");
        assert_eq!(field(&found[0], "phone_code"), "34");
        assert_eq!(reference(&found[0], "currency_id"), "base.EUR");
        assert_eq!(field(&found[0], "vat_label"), "NIF");
        assert_eq!(field(&found[1], "name"), "France");
    }

    #[test]
    fn test_parse_odoo_xml_eval() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<odoo>
    <record id="base.EUR" model="res.currency">
        <field name="name">EUR</field>
        <field name="symbol">€</field>
        <field name="rounding" eval="0.01"/>
        <field name="position">before</field>
    </record>
</odoo>"#;

        let found = records(xml.as_bytes(), "res.currency").unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(field(&found[0], "rounding"), "0.01");
        assert_eq!(field(&found[0], "symbol"), "€");
    }

    #[test]
    fn test_strip_module_prefix() {
        assert_eq!(strip_module_prefix("base.EUR"), "EUR");
        assert_eq!(strip_module_prefix("base.us"), "us");
        assert_eq!(
            strip_module_prefix("uom.product_uom_categ_unit"),
            "product_uom_categ_unit"
        );
        assert_eq!(strip_module_prefix("standalone"), "standalone");
    }

    #[test]
    fn test_parse_odoo_xml_self_closing_field() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<odoo>
    <record id="uom.product_uom_kgm" model="uom.uom">
        <field name="name">kg</field>
        <field name="category_id" ref="uom.product_uom_categ_kgm"/>
        <field name="uom_type">reference</field>
        <field name="factor" eval="1.0"/>
    </record>
</odoo>"#;

        let found = records(xml.as_bytes(), "uom.uom").unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(field(&found[0], "name"), "kg");
        assert_eq!(
            reference(&found[0], "category_id"),
            "uom.product_uom_categ_kgm"
        );
        assert_eq!(field(&found[0], "factor"), "1.0");
    }
}
