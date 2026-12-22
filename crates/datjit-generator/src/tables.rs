//! Tables that the generator derives from the lists of the schema: once per list, so that a
//! value costs about the same however many variants, weights or literals its field has.
//!
//! A table is found by the address of the field or list that it belongs to. Only parts that
//! are borrowed for as long as the tables live, or that the tables keep themselves, are entered,
//! so no other field or list can have the same address. For temporary copies, tables are made
//! for the occasion.

use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::marker::PhantomData;
use std::rc::Rc;

use chrono::{DateTime, NaiveTime, Utc};
use datjit_core::error::DatjitError;
use datjit_core::model::decorator::{Decorator, Expression};
use datjit_core::model::entity::{Entity, Field};
use datjit_core::model::enum_def::EnumDef;
use datjit_core::model::rule::RuleExpression;
use datjit_core::model::{DdlDocument, TypeDef};
use datjit_core::types::{CompoundType, EnumRef, TypeExpr};
use datjit_core::value::{decimal_to_f64, Value};
use indexmap::IndexMap;
use rand::Rng;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;

use crate::decorator_apply::parse_time_of_day;
use crate::distribution::WeightedIndex;
use crate::expr_eval::{evaluate_constant, parse_datetime_utc, to_decimal};
use crate::passes::order::{evaluation_order, EvaluationOrder};
use crate::passes::typedefs::is_computed;
use crate::pattern::Pattern;
use crate::work::Work;

/// The address of a field or list, by which its table is found.
pub(crate) fn address<T: ?Sized>(part: &T) -> usize {
    std::ptr::from_ref(part).cast::<()>() as usize
}

/// How one of a fixed number of values is chosen.
#[derive(Debug)]
pub(crate) enum Choice {
    Uniform(usize),
    Weighted(WeightedIndex),
}

impl Choice {
    /// Index of a value. There must be at least one.
    pub fn draw(&self, rng: &mut impl Rng) -> usize {
        match self {
            Self::Uniform(len) => rng.gen_range(0..*len),
            Self::Weighted(weights) => weights.sample(rng),
        }
    }

    /// How often `idx` is drawn, compared with the others.
    pub fn weight(&self, idx: usize) -> f64 {
        match self {
            Self::Uniform(_) => 1.0,
            Self::Weighted(weights) => weights.weight(idx),
        }
    }
}

/// The variants of an enum type.
pub(crate) enum EnumValues<'d> {
    Inline(&'d [String]),
    Named(&'d EnumDef),
}

impl EnumValues<'_> {
    pub fn address(&self) -> usize {
        match self {
            Self::Inline(values) => address(*values),
            Self::Named(def) => address(def.variants.as_slice()),
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Inline(values) => values.len(),
            Self::Named(def) => def.variants.len(),
        }
    }

    pub fn get(&self, idx: usize) -> Option<&str> {
        match self {
            Self::Inline(values) => values.get(idx).map(String::as_str),
            Self::Named(def) => def.variants.get(idx).map(|v| v.value.as_str()),
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &str> {
        (0..self.len()).filter_map(|idx| self.get(idx))
    }

    /// The choice by the weights of the variants.
    pub fn choice(&self) -> Choice {
        match self {
            Self::Named(def) if def.variants.iter().any(|v| v.weight.is_some()) => {
                let weights = def.variants.iter().map(|v| v.weight.unwrap_or(1.0));
                Choice::Weighted(WeightedIndex::new(weights.enumerate(), self.len()))
            }
            _ => Choice::Uniform(self.len()),
        }
    }
}

/// The table of one enum.
#[derive(Debug)]
pub(crate) struct Labels {
    /// The first position of every label.
    positions: HashMap<String, usize>,
    pub choice: Rc<Choice>,
}

impl Labels {
    pub fn contains(&self, label: &str) -> bool {
        self.positions.contains_key(label)
    }

    pub fn position(&self, label: &str) -> Option<usize> {
        self.positions.get(label).copied()
    }
}

/// The literals of an `in [...]` list, for a lookup that agrees with
/// [`values_equal`](crate::expr_eval::values_equal).
#[derive(Debug, Default)]
pub(crate) struct Literals {
    has_null: bool,
    bools: HashSet<bool>,
    texts: HashSet<String>,
    times: HashSet<NaiveTime>,
    instants: HashSet<DateTime<Utc>>,
    ints: HashSet<i64>,
    /// Bits of the integers as floats, which is how they are compared with floats.
    ints_as_floats: HashSet<u64>,
    floats: HashSet<u64>,
    /// The floats that have an exact decimal reading.
    decimals: HashSet<Decimal>,
    /// Bits of the floats that have none.
    other_floats: HashSet<u64>,
}

/// Equal for equal floats: `-0.0` equals `0.0`.
fn float_bits(n: f64) -> u64 {
    (n + 0.0).to_bits()
}

impl Literals {
    /// `None` if the list holds anything but literals.
    fn new(list: &[Expression]) -> Option<Self> {
        let mut literals = Self::default();
        for item in list {
            match evaluate_constant(item)? {
                Value::Null => literals.has_null = true,
                Value::Bool(b) => {
                    literals.bools.insert(b);
                }
                Value::Int(n) => {
                    literals.ints.insert(n);
                    literals.ints_as_floats.insert(float_bits(n as f64));
                }
                Value::Float(n) if n.is_nan() => {}
                Value::Float(n) => {
                    literals.floats.insert(float_bits(n));
                    match to_decimal(&Value::Float(n)) {
                        Some(d) => literals.decimals.insert(d),
                        None => literals.other_floats.insert(float_bits(n)),
                    };
                }
                Value::String(s) => {
                    literals.times.extend(parse_time_of_day(&s));
                    literals.instants.extend(parse_datetime_utc(&s));
                    literals.texts.insert(s);
                }
                _ => return None,
            }
        }
        Some(literals)
    }

    pub fn contain(&self, value: &Value) -> bool {
        match value.unwrap_ref() {
            Value::Null => self.has_null,
            Value::Bool(b) => self.bools.contains(b),
            Value::Int(n) => self.ints.contains(n) || self.floats.contains(&float_bits(*n as f64)),
            Value::Float(n) => {
                let bits = float_bits(*n);
                self.ints_as_floats.contains(&bits) || self.floats.contains(&bits)
            }
            Value::Decimal(d) => {
                let int = d.fract().is_zero().then(|| d.to_i64()).flatten();
                int.is_some_and(|n| self.ints.contains(&n))
                    || self.decimals.contains(d)
                    || self.other_floats.contains(&float_bits(decimal_to_f64(*d)))
            }
            Value::Time(text) => {
                parse_time_of_day(text).is_some_and(|time| self.times.contains(&time))
            }
            Value::Date(text) | Value::DateTime(text) => match parse_datetime_utc(text) {
                Some(instant) => self.instants.contains(&instant),
                None => self.texts.contains(text),
            },
            other => other.as_str().is_some_and(|text| self.texts.contains(text)),
        }
    }
}

/// The tables of one field.
#[derive(Default)]
pub(crate) struct FieldTables {
    /// Whether the field stays where it is until the end of the run.
    is_entered: bool,
    /// Choices by `@dist`, or among `@values`, by the address of the values.
    choices: RefCell<HashMap<usize, Rc<Choice>>>,
    /// The weights of `@dist(weighted, ...)` in declared order.
    pub weights: OnceCell<WeightedIndex>,
    pub pattern: OnceCell<Pattern>,
    /// Fields that stand for the items of a list, tuple or map, by the address of their type.
    elements: RefCell<HashMap<usize, Rc<Field>>>,
    required: OnceCell<Rc<Field>>,
}

impl FieldTables {
    /// The choice among the values at the address `key`.
    pub fn choice(
        &self,
        key: usize,
        make: impl FnOnce() -> Result<Rc<Choice>, DatjitError>,
    ) -> Result<Rc<Choice>, DatjitError> {
        if let Some(choice) = self.choices.borrow().get(&key) {
            return Ok(choice.clone());
        }
        let choice = make()?;
        self.choices.borrow_mut().insert(key, choice.clone());
        Ok(choice)
    }
}

/// A reusable type as the entity that its fields are generated for.
pub(crate) struct Shell {
    pub entity: Entity,
    /// The order in which its fields are resolved, if any of them reads another.
    pub order: Option<EvaluationOrder>,
    /// The sources of its `@from` fields.
    pub sources: HashSet<String>,
}

impl Shell {
    fn new(typedef: &TypeDef) -> Result<Self, DatjitError> {
        let entity = Entity {
            name: typedef.name.clone(),
            meta: Vec::new(),
            fields: typedef.fields.clone(),
            coherence_groups: IndexMap::new(),
            triggers: Vec::new(),
            indexes: Vec::new(),
        };
        let order = is_computed(&entity)
            .then(|| evaluation_order(&entity))
            .transpose()?;
        let sources = entity
            .fields
            .values()
            .flat_map(|f| &f.decorators)
            .filter_map(|d| match d {
                Decorator::From(sources) => Some(sources),
                _ => None,
            })
            .flatten()
            .cloned()
            .collect();
        Ok(Self {
            entity,
            order,
            sources,
        })
    }
}

/// The tables of one run over the document and rules borrowed for `'d`.
pub(crate) struct Tables<'d> {
    fields: RefCell<HashMap<usize, Rc<FieldTables>>>,
    labels: RefCell<HashMap<usize, Option<Rc<Labels>>>>,
    literals: RefCell<HashMap<usize, Rc<OnceCell<Option<Literals>>>>>,
    shells: RefCell<HashMap<String, Rc<Shell>>>,
    /// Entered fields that nothing else keeps.
    kept: RefCell<Vec<Rc<Field>>>,
    pub work: Rc<Work>,
    entered: PhantomData<&'d DdlDocument>,
}

impl<'d> Tables<'d> {
    /// Enter the fields, enums and rules of `doc`.
    pub fn new(doc: &'d DdlDocument, work: Rc<Work>) -> Self {
        let tables = Self {
            fields: RefCell::default(),
            labels: RefCell::default(),
            literals: RefCell::default(),
            shells: RefCell::default(),
            kept: RefCell::default(),
            work,
            entered: PhantomData,
        };
        for def in doc.enums.values() {
            tables.enter_labels(&EnumValues::Named(def));
        }
        for field in doc.entities.values().flat_map(|e| e.fields.values()) {
            tables.enter(field);
        }
        for rule in &doc.rules {
            if let RuleExpression::CrossRow {
                check,
                on_violation,
                ..
            } = &rule.expression
            {
                tables.enter_expression(check);
                let actions = on_violation.iter().flat_map(|action| &action.set_fields);
                actions.for_each(|(_, expr)| tables.enter_expression(expr));
            }
        }
        tables
    }

    fn enter_labels(&self, values: &EnumValues<'_>) {
        // Empty lists have no address of their own.
        if values.len() > 0 {
            self.labels.borrow_mut().insert(values.address(), None);
        }
    }

    /// Enter the lists in `expr`, a part of a compiled rule.
    pub fn enter_condition(&mut self, expr: &'d Expression) {
        self.enter_expression(expr);
    }

    /// Enter `field`, which is a part of the document or kept by the tables.
    fn enter(&self, field: &Field) {
        let tables = FieldTables {
            is_entered: true,
            ..FieldTables::default()
        };
        self.fields
            .borrow_mut()
            .insert(address(field), Rc::new(tables));
        self.enter_type(&field.type_expr);
        for decorator in &field.decorators {
            match decorator {
                Decorator::Derived(expr) => self.enter_expression(expr),
                Decorator::Compute(branches) => {
                    for branch in branches {
                        let parts = branch.when.iter().chain([&branch.value]);
                        parts.for_each(|expr| self.enter_expression(expr));
                    }
                }
                Decorator::DefaultChain { when, fallback, .. } => {
                    let parts = when.iter().chain(fallback);
                    parts.for_each(|expr| self.enter_expression(expr));
                }
                _ => {}
            }
        }
    }

    fn enter_type(&self, ty: &TypeExpr) {
        match ty {
            TypeExpr::Enum(EnumRef::Inline(values)) => {
                self.enter_labels(&EnumValues::Inline(values))
            }
            TypeExpr::Compound(compound) => match compound {
                CompoundType::Nullable(inner) | CompoundType::List(inner) => {
                    self.enter_type(inner);
                }
                CompoundType::Union(parts) | CompoundType::Tuple(parts) => {
                    parts.iter().for_each(|part| self.enter_type(part));
                }
                CompoundType::Map(key, value) => {
                    self.enter_type(key);
                    self.enter_type(value);
                }
            },
            _ => {}
        }
    }

    /// Enter the lists in `expr`, a part of an entered field or rule.
    fn enter_expression(&self, expr: &Expression) {
        match expr {
            Expression::Literal(_) | Expression::FieldRef(_) => {}
            Expression::List(items) | Expression::FunctionCall { args: items, .. } => {
                items.iter().for_each(|item| self.enter_expression(item));
            }
            Expression::BinaryOp { left, right, .. } => {
                self.enter_expression(left);
                self.enter_expression(right);
            }
            Expression::UnaryOp { operand, .. } => self.enter_expression(operand),
            Expression::InList { value, list } => {
                self.enter_expression(value);
                list.iter().for_each(|item| self.enter_expression(item));
                if !list.is_empty() {
                    let mut literals = self.literals.borrow_mut();
                    literals.insert(address(list.as_slice()), Rc::default());
                }
            }
        }
    }

    /// Keep `field` until the end of the run and enter it.
    pub fn keep(&self, field: Field) -> Rc<Field> {
        let field = Rc::new(field);
        self.enter(&field);
        self.kept.borrow_mut().push(field.clone());
        field
    }

    /// The tables of `field`: new ones if it is not entered.
    pub fn of(&self, field: &Field) -> Rc<FieldTables> {
        let fields = self.fields.borrow();
        fields.get(&address(field)).cloned().unwrap_or_default()
    }

    /// The field that stands for the items of type `ty` in a value of `field`.
    pub fn element(
        &self,
        field: &Field,
        ty: &TypeExpr,
        decorators: impl FnOnce() -> Vec<Decorator>,
    ) -> Rc<Field> {
        let tables = self.of(field);
        let key = address(ty);
        if let Some(element) = tables.elements.borrow().get(&key) {
            return element.clone();
        }
        let element = Field::new(&field.name, ty.clone()).with_decorators(decorators());
        if !tables.is_entered {
            return Rc::new(element);
        }
        let element = self.keep(element);
        tables.elements.borrow_mut().insert(key, element.clone());
        element
    }

    /// The copy of `field` that `make` gives.
    pub fn required(&self, field: &Field, make: impl FnOnce(&Field) -> Field) -> Rc<Field> {
        let tables = self.of(field);
        if !tables.is_entered {
            return Rc::new(make(field));
        }
        let required = tables.required.get_or_init(|| self.keep(make(field)));
        required.clone()
    }

    /// The table of the enum with these `values`, if it is entered.
    pub fn labels(&self, values: &EnumValues<'_>) -> Option<Rc<Labels>> {
        let mut entered = self.labels.borrow_mut();
        let labels = entered.get_mut(&values.address())?.get_or_insert_with(|| {
            let mut positions = HashMap::with_capacity(values.len());
            for (idx, label) in values.iter().enumerate() {
                positions.entry(label.to_string()).or_insert(idx);
            }
            Rc::new(Labels {
                positions,
                choice: Rc::new(values.choice()),
            })
        });
        Some(labels.clone())
    }

    /// Whether `value` is in `list`; `None` if that takes a look at each item.
    pub fn is_listed(&self, value: &Value, list: &[Expression]) -> Option<bool> {
        let cell = self.literals.borrow().get(&address(list)).cloned()?;
        let literals = cell.get_or_init(|| Literals::new(list)).as_ref()?;
        Some(literals.contain(value))
    }

    /// The entity that stands for `typedef`.
    pub fn shell(&self, typedef: &TypeDef) -> Result<Rc<Shell>, DatjitError> {
        if let Some(shell) = self.shells.borrow().get(&typedef.name) {
            return Ok(shell.clone());
        }
        let shell = Rc::new(Shell::new(typedef)?);
        shell.entity.fields.values().for_each(|f| self.enter(f));
        let mut shells = self.shells.borrow_mut();
        shells.insert(typedef.name.clone(), shell.clone());
        Ok(shell)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::expr_eval::values_equal;
    use datjit_core::expr::parse_expr;

    #[test]
    fn literals_contain_what_equals_one_of_them() {
        let list = "[1, -2, 2.50, 0.0, 123456789012345678901234567890123.5, 9007199254740993, 0.1, true, \"3\", \"08:30\", \"2024-01-05\", \"2024-01-05T09:00:00+01:00\", null]";
        let Expression::InList { list, .. } = parse_expr(&format!("x in {list}")).unwrap() else {
            panic!("no list");
        };
        let decimal = |s: &str| Value::Decimal(s.parse().unwrap());
        let text = |s: &str| s.to_string();
        let mut values = vec![
            Value::Null,
            Value::Bool(true),
            Value::Bool(false),
            decimal("1.00"),
            decimal("2.5"),
            decimal("-2"),
            decimal("0.10"),
            decimal("0.11"),
            Value::String(text("3")),
            Value::String(text("1")),
            Value::String(text("08:30:00")),
            Value::Time(text("08:30:00")),
            Value::Time(text("08:31:00")),
            Value::Date(text("2024-01-05")),
            Value::DateTime(text("2024-01-05T00:00:00")),
            Value::DateTime(text("2024-01-05T08:00:00Z")),
            Value::DateTime(text("2024-01-05T09:00:00")),
            Value::Uuid(text("3")),
            Value::Ref(text("E"), Box::new(Value::Int(1))),
            Value::List(vec![Value::Int(1)]),
        ];
        let ints = [0, 1, -2, 2, 3, 9_007_199_254_740_992, 9_007_199_254_740_993];
        values.extend(ints.map(Value::Int));
        let floats = [
            0.0,
            -0.0,
            1.0,
            2.5,
            0.1,
            1e300,
            f64::NAN,
            9_007_199_254_740_992.0,
        ];
        values.extend(floats.map(Value::Float));

        for only in 0..=list.len() {
            let list = if only < list.len() {
                &list[only..=only]
            } else {
                &list
            };
            let literals = Literals::new(list).unwrap();
            for value in &values {
                let by_scan = list
                    .iter()
                    .any(|item| values_equal(value, &evaluate_constant(item).unwrap()));
                assert_eq!(literals.contain(value), by_scan, "{value:?} in {list:?}");
            }
        }
        let field = parse_expr("a").unwrap();
        assert!(Literals::new(&[field]).is_none());
    }
}
