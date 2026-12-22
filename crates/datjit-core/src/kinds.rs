//! What the values of a type are, as far as decorators need to know before generation.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

use indexmap::IndexSet;

use crate::model::{DdlDocument, LiteralValue};
use crate::types::{CompoundType, EnumRef, PrimitiveType, ReferenceType, SemanticType, TypeExpr};
use crate::util::{take, unquote};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Number,
    /// A date or a date-time.
    Date,
    /// A time of day.
    Time,
    Text,
    /// `json` and `any`, which hold anything.
    Untyped,
    Other,
}

/// The kinds of value of `ty`: several for a union, `Other` for composite types.
pub fn kinds(ty: &TypeExpr) -> Vec<Kind> {
    let kind = match ty.unwrap_nullable() {
        TypeExpr::Compound(CompoundType::Union(members)) => {
            return members.iter().flat_map(kinds).collect();
        }
        TypeExpr::Primitive(primitive) => match primitive {
            PrimitiveType::Int(_) | PrimitiveType::Float(_) | PrimitiveType::Decimal(..) => {
                Kind::Number
            }
            PrimitiveType::Date | PrimitiveType::DateTime => Kind::Date,
            PrimitiveType::Time => Kind::Time,
            PrimitiveType::String(_) => Kind::Text,
            PrimitiveType::Any | PrimitiveType::Json => Kind::Untyped,
            _ => Kind::Other,
        },
        TypeExpr::Semantic(semantic) => semantic_kind(semantic),
        _ => Kind::Other,
    };
    vec![kind]
}

fn semantic_kind(semantic: &SemanticType) -> Kind {
    match (semantic.namespace.as_str(), semantic.tag.as_str()) {
        ("currency", "" | "usd" | "eur") | ("person", "age") | ("geo", "lat" | "lng") => {
            Kind::Number
        }
        ("person", "dob") => Kind::Date,
        _ => Kind::Text,
    }
}

/// Inclusive limits of `int(bits)`.
pub fn int_limits(bits: Option<u8>) -> (i64, i64) {
    match bits {
        Some(b @ 1..=63) => {
            let half = 1i64 << (b - 1);
            (-half, half - 1)
        }
        _ => (i64::MIN, i64::MAX),
    }
}

/// Effective `(precision, scale)` of `decimal(precision, scale)`.
pub fn decimal_shape(precision: u8, scale: u8) -> (u32, u32) {
    let precision = u32::from(precision).clamp(1, 28);
    (precision, u32::from(scale).min(precision))
}

/// Largest mantissa of a decimal with `precision` digits.
pub fn decimal_limit(precision: u32) -> i128 {
    10i128.pow(precision.min(28)) - 1
}

/// `ty` without the nullable and list layers, which field decorators look through.
pub(crate) fn element_type(ty: &TypeExpr) -> &TypeExpr {
    let mut ty = ty.unwrap_nullable();
    while let TypeExpr::Compound(CompoundType::List(item)) = ty {
        ty = item.unwrap_nullable();
    }
    ty
}

/// Whether a literal given to a field of this type is text, however it looks: `02134` for
/// a string, an enum or a textual semantic type.
pub fn holds_text(ty: &TypeExpr) -> bool {
    let ty = element_type(ty);
    matches!(ty, TypeExpr::Enum(_) | TypeExpr::Named(_)) || kinds(ty) == [Kind::Text]
}

/// The items of a list such as `[a, "b, c"]` that `@default` gives a type that holds a list.
/// A map can be given as `{}`, which has none.
pub fn list_items(value: &LiteralValue, ty: &TypeExpr) -> Option<Vec<String>> {
    let is_list = matches!(
        ty.unwrap_nullable(),
        TypeExpr::Compound(CompoundType::List(_))
            | TypeExpr::Reference(ReferenceType::HasMany { .. } | ReferenceType::ManyToMany { .. })
    );
    let LiteralValue::String(text) = value else {
        return None;
    };
    if matches!(
        ty.unwrap_nullable(),
        TypeExpr::Compound(CompoundType::Map(..))
    ) {
        let inner = text.trim().strip_prefix('{')?.strip_suffix('}')?;
        return inner.trim().is_empty().then(Vec::new);
    }
    let inner = text.trim().strip_prefix('[')?.strip_suffix(']')?;
    if !is_list {
        return None;
    }
    if inner.trim().is_empty() {
        return Some(Vec::new());
    }
    let mut quote = None;
    let mut is_escaped = false;
    let items = inner.split(|c: char| {
        match quote {
            _ if is_escaped => is_escaped = false,
            Some(_) if c == '\\' => is_escaped = true,
            Some(open) if c == open => quote = None,
            None if matches!(c, '"' | '\'') => quote = Some(c),
            None => return c == ',',
            Some(_) => {}
        }
        false
    });
    Some(items.map(unquote).collect())
}

pub(crate) struct EnumSet<'a> {
    pub values: IndexSet<&'a str>,
    /// Every character that some value has.
    pub characters: BTreeSet<char>,
    pub shortest: &'a str,
    pub longest: &'a str,
}

impl<'a> FromIterator<&'a str> for EnumSet<'a> {
    fn from_iter<I: IntoIterator<Item = &'a str>>(values: I) -> Self {
        let values: IndexSet<&str> = values.into_iter().collect();
        let length = |v: &&&str| v.chars().count();
        Self {
            shortest: values.iter().min_by_key(length).unwrap_or(&""),
            longest: values.iter().max_by_key(length).unwrap_or(&""),
            characters: values.iter().flat_map(|v| v.chars()).collect(),
            values,
        }
    }
}

/// Work on the literals of a document. What is left when it is used up goes unchecked, so that
/// no schema can keep validation busy.
const LITERAL_STEPS: usize = 10_000_000;

/// The values of the enums of a document. Each set is built once, however many fields and
/// rules use the enum.
pub(crate) struct EnumSets<'a> {
    /// What is left of [`LITERAL_STEPS`].
    pub steps: Cell<usize>,
    doc: &'a DdlDocument,
    /// By the address of the enum's values, which stay in place while `doc` is borrowed.
    sets: RefCell<HashMap<usize, Rc<EnumSet<'a>>>>,
}

impl<'a> EnumSets<'a> {
    pub fn new(doc: &'a DdlDocument) -> Self {
        Self {
            steps: Cell::new(LITERAL_STEPS),
            doc,
            sets: RefCell::default(),
        }
    }

    /// Take `n` steps; false if there are not enough left.
    pub fn spend(&self, n: usize) -> bool {
        take(&self.steps, n)
    }

    /// The values of `ty`, when it is an enum, inline or named.
    pub fn get(&self, ty: &'a TypeExpr) -> Option<Rc<EnumSet<'a>>> {
        let (address, values): (usize, Box<dyn Iterator<Item = &'a str> + 'a>) = match ty {
            TypeExpr::Enum(EnumRef::Inline(values)) => (
                std::ptr::from_ref(ty) as usize,
                Box::new(values.iter().map(String::as_str)),
            ),
            TypeExpr::Enum(EnumRef::Named(name)) | TypeExpr::Named(name) => {
                let def = self.doc.enums.get(name)?;
                (
                    std::ptr::from_ref(def) as usize,
                    Box::new(def.variants.iter().map(|v| v.value.as_str())),
                )
            }
            _ => return None,
        };
        let mut sets = self.sets.borrow_mut();
        let set = sets
            .entry(address)
            .or_insert_with(|| Rc::new(values.collect()));
        Some(Rc::clone(set))
    }
}
