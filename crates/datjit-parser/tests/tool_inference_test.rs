//! Tool inference on whole documents (spec section 9).

use datjit_core::model::tool_inference::{infer_document_tools, InferredTools, RelationshipAction};
use datjit_core::ports::DdlParser;
use datjit_parser::yaml_parser::YamlParser;

const SHOP: &str = r#"domain: shop
enums:
  Tier: [free, pro]
entities:
  Customer:
    _meta: "@timestamps"
    id: uuid @primary
    name: string
    tier: Tier
    active: bool?
    born: date?
    secret: string @internal
    label: string @derived(upper(name))
    orders: "[Order] @count(0..5)"
  Order:
    id: uuid @primary
    customer: ->Customer
    coupon: ->Coupon?
    status: enum(open, closed) @default(open)
    owner: "->Customer | ->Coupon"
    tags: "<->Tag @count(0..3)"
  Coupon:
    _meta: "@readonly"
    id: uuid @primary
    tags: "<->Tag"
  Tag:
    id: uuid @primary
"#;

fn tools(entity: &str, overrides: &str) -> InferredTools {
    let doc = YamlParser.parse(&format!("{SHOP}{overrides}")).unwrap();
    infer_document_tools(&doc)
        .into_iter()
        .find(|t| t.entity_name == entity)
        .unwrap()
}

#[test]
fn test_filters_and_sorts_see_through_nullable_and_named_types() {
    let list = tools("Customer", "").list.unwrap();
    assert_eq!(
        list.filters,
        [
            "tier",
            "active",
            "born",
            "born_after",
            "born_before",
            "created_at",
            "created_at_after",
            "created_at_before",
            "updated_at",
            "updated_at_after",
            "updated_at_before"
        ]
    );
    assert_eq!(list.sorts, ["id", "born", "created_at", "updated_at"]);
}

#[test]
fn test_create_and_update_inputs() {
    let customer = tools("Customer", "");
    let create = customer.create.unwrap();
    assert_eq!(create.required_fields, ["name", "tier"]);
    assert_eq!(create.optional_fields, ["active", "born"]);
    assert_eq!(
        customer.update.unwrap().mutable_fields,
        ["name", "tier", "active", "born"]
    );
    let create = tools("Order", "").create.unwrap();
    assert_eq!(create.required_fields, ["customer", "owner", "owner_type"]);
    assert_eq!(create.optional_fields, ["coupon", "status", "tags"]);
}

#[test]
fn test_relationship_tools() {
    let orders = tools("Customer", "").relationships;
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].name, "Customer.orders");
    assert_eq!(orders[0].action, RelationshipAction::List);
    assert_eq!(orders[0].target, "Order");
    assert_eq!(orders[0].filter.as_deref(), Some("customer"));

    let names = |entity| -> Vec<String> {
        let tools = tools(entity, "").relationships;
        tools.into_iter().map(|t| t.name).collect()
    };
    assert_eq!(
        names("Order"),
        ["Order.tags.list", "Order.tags.link", "Order.tags.unlink"]
    );
    assert_eq!(names("Coupon"), ["Coupon.tags.list"]);
}

#[test]
fn test_overrides() {
    let customer = tools(
        "Customer",
        "tools:
  Customer:
    list: {filters: [name], page_size: 10, max_page_size: 50}
    create: {optional: [name], defaults: {tier: free}}
    update: {immutable: [name]}
    delete: {strategy: soft}
",
    );
    let list = customer.list.unwrap();
    assert_eq!(list.filters, ["name"]);
    assert_eq!((list.page_size, list.max_page_size), (10, Some(50)));
    let create = customer.create.unwrap();
    assert!(create.required_fields.is_empty());
    assert_eq!(create.optional_fields, ["name", "tier"]);
    assert_eq!(create.defaults["tier"], "free");
    assert_eq!(
        customer.update.unwrap().mutable_fields,
        ["tier", "active", "born"]
    );
    assert_eq!(customer.delete.unwrap().strategy, "soft");

    let coupon = tools(
        "Coupon",
        "tools: {Coupon: {list: disabled, delete: {strategy: hard}}}\n",
    );
    assert!(coupon.list.is_none() && coupon.create.is_none());
    assert_eq!(coupon.delete.unwrap().strategy, "hard");
}

#[test]
fn test_polymorphic_references_are_filters() {
    assert_eq!(
        tools("Order", "").list.unwrap().filters,
        [
            "customer",
            "coupon",
            "status",
            "owner",
            "owner_type",
            "tags"
        ]
    );

    let hidden = "domain: d
entities:
  A: {id: uuid @primary}
  B: {id: uuid @primary}
  C:
    id: uuid @primary
    maybe: \"(->A | ->B)?\"
    secret: \"->A | ->B @internal\"
    token: \"->A | ->B @write_only\"
";
    let doc = YamlParser.parse(hidden).unwrap();
    let list = infer_document_tools(&doc).remove(2).list.unwrap();
    assert_eq!(list.filters, ["maybe", "maybe_type"]);
}
