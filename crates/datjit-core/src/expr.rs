//! Unified Pratt expression parser and AST helpers for `@derived`, `compute:`,
//! `default_chain:`, and `rules:` expressions.

use crate::error::DatjitError;
use crate::model::decorator::{BinaryOp, Decorator, Expression, FieldPath, LiteralValue, UnaryOp};
use crate::util::MAX_NESTING_DEPTH;

/// Tallest accepted AST. Left-associative chains (`1 + 1 + ...`) grow the tree without
/// nesting in the source, so evaluation, rendering and drop need this bound as well.
pub const MAX_EXPR_HEIGHT: usize = 256;

/// Largest accepted AST, in nodes.
pub const MAX_EXPR_NODES: usize = 20_000;

/// Operator precedences (higher binds tighter).
const PREC_NONE: u8 = 0;
const PREC_OR: u8 = 1;
const PREC_AND: u8 = 2;
/// `not x`: looser than comparisons and `in`, tighter than `and`. (`!x` binds as unary.)
const PREC_NOT: u8 = 3;
const PREC_EQ: u8 = 4;
const PREC_ORD: u8 = 5;
const PREC_IN: u8 = 6;
const PREC_ADD: u8 = 7;
const PREC_MUL: u8 = 8;
const PREC_UNARY: u8 = 9;

/// Rewrite DSL `if X then Y` shorthand into `not (X) or (Y)`.
/// Returns `None` if `src` is not an `if ... then ...` expression.
pub fn normalize_if_then(src: &str) -> Option<String> {
    let (cond, then) = split_if_then(src)?;
    Some(format!("not ({cond}) or ({then})"))
}

/// Split `if X then Y` into `X` and `Y`.
pub(crate) fn split_if_then(src: &str) -> Option<(&str, &str)> {
    let trimmed = src.trim();
    let rest = trimmed.strip_prefix("if ")?;
    let idx = find_unquoted(rest, " then ")?;
    let cond = rest[..idx].trim();
    let then = rest[idx + " then ".len()..].trim();
    if cond.is_empty() || then.is_empty() {
        return None;
    }
    Some((cond, then))
}

/// Byte index of the first `needle` outside string literals.
fn find_unquoted(src: &str, needle: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (idx, ch) in src.char_indices() {
        match quote {
            Some(_) if escaped => escaped = false,
            Some(_) if ch == '\\' => escaped = true,
            Some(q) if ch == q => quote = None,
            Some(_) => {}
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if src[idx..].starts_with(needle) => return Some(idx),
            None => {}
        }
    }
    None
}

/// Normalize a rule expression string, rewriting `if X then Y` to `not (X) or (Y)`
/// and returning plain expressions unchanged.
pub fn normalize_expr(src: &str) -> String {
    normalize_if_then(src).unwrap_or_else(|| src.to_string())
}

/// Parse an expression string into an `Expression` AST using a Pratt parser.
pub fn parse_expr(src: &str) -> Result<Expression, DatjitError> {
    let mut parser = ExprParser::new(src);
    let node = parser.parse_expression(PREC_NONE)?;
    parser.skip_space();
    if parser.pos != parser.bytes.len() {
        return Err(DatjitError::parse(
            "expr",
            format!("trailing input at byte {} in {:?}", parser.pos, src),
        ));
    }
    Ok(node)
}

/// Walk an `Expression` AST in source order and collect all referenced `FieldPath`s.
pub fn collect_field_paths(expr: &Expression) -> Vec<FieldPath> {
    let mut out = Vec::new();
    collect_paths_into(expr, &mut out);
    out
}

fn collect_paths_into(expr: &Expression, out: &mut Vec<FieldPath>) {
    match expr {
        Expression::Literal(_) => {}
        Expression::FieldRef(fp) => out.push(fp.clone()),
        Expression::List(items) => {
            for item in items {
                collect_paths_into(item, out);
            }
        }
        Expression::FunctionCall { args, .. } => {
            for arg in args {
                collect_paths_into(arg, out);
            }
        }
        Expression::BinaryOp { left, right, .. } => {
            collect_paths_into(left, out);
            collect_paths_into(right, out);
        }
        Expression::UnaryOp { operand, .. } => collect_paths_into(operand, out),
        Expression::InList { value, list } => {
            collect_paths_into(value, out);
            for item in list {
                collect_paths_into(item, out);
            }
        }
    }
}

/// The expressions evaluated by `@derived`, `compute:` or `default_chain:`.
pub(crate) fn decorator_expressions(decorator: &Decorator) -> Vec<&Expression> {
    match decorator {
        Decorator::Derived(expr) => vec![expr],
        Decorator::Compute(branches) => branches
            .iter()
            .flat_map(|branch| branch.when.iter().chain([&branch.value]))
            .collect(),
        Decorator::DefaultChain { when, fallback, .. } => when.iter().chain(fallback).collect(),
        _ => Vec::new(),
    }
}

/// Mutable counterpart of [`decorator_expressions`].
pub(crate) fn decorator_expressions_mut(decorator: &mut Decorator) -> Vec<&mut Expression> {
    match decorator {
        Decorator::Derived(expr) => vec![expr],
        Decorator::Compute(branches) => branches
            .iter_mut()
            .flat_map(|branch| branch.when.iter_mut().chain([&mut branch.value]))
            .collect(),
        Decorator::DefaultChain { when, fallback, .. } => when.iter_mut().chain(fallback).collect(),
        _ => Vec::new(),
    }
}

/// Call `visit` for `expr` and every expression within it.
pub(crate) fn visit_expressions<'e>(expr: &'e Expression, visit: &mut dyn FnMut(&'e Expression)) {
    let mut pending = vec![expr];
    while let Some(expr) = pending.pop() {
        visit(expr);
        match expr {
            Expression::Literal(_) | Expression::FieldRef(_) => {}
            Expression::List(items) | Expression::FunctionCall { args: items, .. } => {
                pending.extend(items);
            }
            Expression::BinaryOp { left, right, .. } => pending.extend([&**left, &**right]),
            Expression::UnaryOp { operand, .. } => pending.push(operand),
            Expression::InList { value, list } => {
                pending.push(value);
                pending.extend(list);
            }
        }
    }
}

/// A date written without quotes: `2024-01-31` parses as `2024 - 1 - 31`.
pub(crate) fn find_bare_date(expr: &Expression) -> Option<String> {
    fn difference(expr: &Expression) -> Option<(&Expression, i64)> {
        match expr {
            Expression::BinaryOp {
                left,
                op: BinaryOp::Sub,
                right,
            } => match **right {
                Expression::Literal(LiteralValue::Int(n)) => Some((left, n)),
                _ => None,
            },
            _ => None,
        }
    }
    let mut found = None;
    visit_expressions(expr, &mut |expr| {
        if let Some((Expression::Literal(LiteralValue::Int(year)), month, day)) = difference(expr)
            .and_then(|(rest, day)| difference(rest).map(|(year, month)| (year, month, day)))
        {
            if (1000..=9999).contains(year) && (1..=12).contains(&month) && (1..=31).contains(&day)
            {
                found = Some(format!("{year}-{month:02}-{day:02}"));
            }
        }
    });
    found
}

/// Collect the name and argument count of every function call in `expr`.
pub(crate) fn collect_calls(expr: &Expression) -> Vec<(&str, usize)> {
    let mut calls = Vec::new();
    visit_expressions(expr, &mut |expr| {
        if let Expression::FunctionCall { name, args } = expr {
            calls.push((name.as_str(), args.len()));
        }
    });
    calls
}

/// Turn each bare word in an `in [...]` list into a string literal unless `is_field` knows
/// it. Reports whether anything changed.
pub(crate) fn resolve_bare_words(expr: &mut Expression, is_field: &dyn Fn(&str) -> bool) -> bool {
    let mut changed = false;
    match expr {
        Expression::Literal(_) | Expression::FieldRef(_) => {}
        Expression::List(items) | Expression::FunctionCall { args: items, .. } => {
            for item in items {
                changed |= resolve_bare_words(item, is_field);
            }
        }
        Expression::BinaryOp { left, right, .. } => {
            changed |= resolve_bare_words(left, is_field);
            changed |= resolve_bare_words(right, is_field);
        }
        Expression::UnaryOp { operand, .. } => changed |= resolve_bare_words(operand, is_field),
        Expression::InList { value, list } => {
            changed |= resolve_bare_words(value, is_field);
            for item in list {
                let word = match &*item {
                    Expression::FieldRef(path) => match path.segments.as_slice() {
                        [word] if !is_field(word) => Some(word.clone()),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(word) = word {
                    *item = Expression::Literal(LiteralValue::String(word));
                    changed = true;
                } else {
                    changed |= resolve_bare_words(item, is_field);
                }
            }
        }
    }
    changed
}

/// Render an `Expression` AST back into a canonical, precedence-preserving string
/// that round-trips losslessly through [`parse_expr`].
pub fn render_expr(expr: &Expression) -> String {
    match expr {
        Expression::Literal(lit) => match lit {
            LiteralValue::String(s) => format!("\"{}\"", escape_quoted_string(s)),
            LiteralValue::Int(n) => n.to_string(),
            LiteralValue::Float(f) => render_float(*f),
            LiteralValue::Bool(b) => b.to_string(),
            LiteralValue::Null => "null".into(),
        },
        Expression::FieldRef(fp) => fp.to_dotted(),
        Expression::List(items) => {
            let parts: Vec<String> = items.iter().map(render_expr).collect();
            format!("[{}]", parts.join(", "))
        }
        Expression::FunctionCall { name, args } => {
            let parts: Vec<String> = args.iter().map(render_expr).collect();
            format!("{name}({})", parts.join(", "))
        }
        Expression::BinaryOp { left, op, right } => {
            let op_prec = binary_op_precedence(*op);
            let left_str = render_with_parens(left, expr_precedence(left) < op_prec);
            // Parenthesize right operand on equal precedence so left-associative
            // ops like `a - (b - c)` or `a / (b * c)` round-trip identically.
            let right_str = render_with_parens(right, expr_precedence(right) <= op_prec);
            let op_str = match op {
                BinaryOp::Add => "+",
                BinaryOp::Sub => "-",
                BinaryOp::Mul => "*",
                BinaryOp::Div => "/",
                BinaryOp::Mod => "%",
                BinaryOp::Eq => "==",
                BinaryOp::Neq => "!=",
                BinaryOp::Lt => "<",
                BinaryOp::Gt => ">",
                BinaryOp::Lte => "<=",
                BinaryOp::Gte => ">=",
                BinaryOp::And => "and",
                BinaryOp::Or => "or",
            };
            format!("{left_str} {op_str} {right_str}")
        }
        Expression::UnaryOp { op, operand } => {
            let needs_parens = expr_precedence(operand) < expr_precedence(expr)
                || (matches!(op, UnaryOp::Neg)
                    && matches!(
                        operand.as_ref(),
                        Expression::UnaryOp {
                            op: UnaryOp::Neg,
                            ..
                        }
                    ));
            let inner = render_with_parens(operand, needs_parens);
            match op {
                UnaryOp::Not => format!("not {inner}"),
                UnaryOp::Neg => format!("-{inner}"),
            }
        }
        Expression::InList { value, list } => {
            let val_str = render_with_parens(value, expr_precedence(value) < PREC_IN);
            let parts: Vec<String> = list.iter().map(render_expr).collect();
            format!("{val_str} in [{}]", parts.join(", "))
        }
    }
}

/// Render a float so that it parses back as a float (`2.0`, not `2`).
pub(crate) fn render_float(f: f64) -> String {
    let rendered = f.to_string();
    if f.is_finite() && !rendered.contains('.') {
        format!("{rendered}.0")
    } else {
        rendered
    }
}

fn render_with_parens(expr: &Expression, parenthesize: bool) -> String {
    let rendered = render_expr(expr);
    if parenthesize {
        format!("({rendered})")
    } else {
        rendered
    }
}

fn expr_precedence(expr: &Expression) -> u8 {
    match expr {
        Expression::Literal(_)
        | Expression::FieldRef(_)
        | Expression::List(_)
        | Expression::FunctionCall { .. } => 10,
        Expression::UnaryOp {
            op: UnaryOp::Not, ..
        } => PREC_NOT,
        Expression::UnaryOp {
            op: UnaryOp::Neg, ..
        } => PREC_UNARY,
        Expression::BinaryOp { op, .. } => binary_op_precedence(*op),
        Expression::InList { .. } => PREC_IN,
    }
}

fn binary_op_precedence(op: BinaryOp) -> u8 {
    match op {
        BinaryOp::Or => PREC_OR,
        BinaryOp::And => PREC_AND,
        BinaryOp::Eq | BinaryOp::Neq => PREC_EQ,
        BinaryOp::Lt | BinaryOp::Gt | BinaryOp::Lte | BinaryOp::Gte => PREC_ORD,
        BinaryOp::Add | BinaryOp::Sub => PREC_ADD,
        BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => PREC_MUL,
    }
}

/// Escape special characters inside a double-quoted string literal.
pub fn escape_quoted_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}

enum InfixOp {
    Binary(BinaryOp),
    In,
}

struct ExprParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
    /// Nodes built so far.
    nodes: usize,
    /// Height of the most recently returned node.
    height: usize,
}

impl<'a> ExprParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            depth: 0,
            nodes: 0,
            height: 0,
        }
    }

    /// Account for a new parent node whose tallest child has height `child_height`.
    fn grow(&mut self, child_height: usize, added_nodes: usize) -> Result<(), DatjitError> {
        self.height = child_height + 1;
        self.nodes += added_nodes;
        if self.height > MAX_EXPR_HEIGHT {
            return Err(DatjitError::parse(
                "expr",
                format!("expression has more than {MAX_EXPR_HEIGHT} chained or nested operations"),
            ));
        }
        if self.nodes > MAX_EXPR_NODES {
            return Err(DatjitError::parse(
                "expr",
                format!("expression has more than {MAX_EXPR_NODES} terms"),
            ));
        }
        Ok(())
    }

    fn parse_expression(&mut self, min_prec: u8) -> Result<Expression, DatjitError> {
        self.depth += 1;
        if self.depth > MAX_NESTING_DEPTH {
            return Err(DatjitError::parse(
                "expr",
                format!("expression nested deeper than {MAX_NESTING_DEPTH} levels"),
            ));
        }
        let parsed = self.parse_operators(min_prec);
        self.depth -= 1;
        parsed
    }

    fn parse_operators(&mut self, min_prec: u8) -> Result<Expression, DatjitError> {
        let nodes_before = self.nodes;
        let mut left = self.parse_prefix()?;

        loop {
            self.skip_space();
            let Some((prec, op, width)) = self.peek_op() else {
                break;
            };
            if prec < min_prec {
                break;
            }
            self.pos += width;
            let left_height = self.height;

            match op {
                InfixOp::In if !self.at_list() => {
                    let (lo, hi) = self.parse_in_range()?;
                    let copied = self.nodes - nodes_before;
                    self.grow(left_height + 1, copied + 4)?;
                    left = in_range(left, lo, hi);
                }
                InfixOp::In => {
                    let list = self.parse_in_list()?;
                    self.grow(left_height.max(self.height), 1)?;
                    left = Expression::InList {
                        value: Box::new(left),
                        list,
                    };
                }
                InfixOp::Binary(bin_op) => {
                    let right = self.parse_expression(prec + 1)?;
                    self.grow(left_height.max(self.height), 1)?;
                    left = Expression::BinaryOp {
                        left: Box::new(left),
                        op: bin_op,
                        right: Box::new(right),
                    };
                }
            }
        }

        Ok(left)
    }

    fn parse_prefix(&mut self) -> Result<Expression, DatjitError> {
        self.skip_space();
        if self.pos >= self.bytes.len() {
            return Err(DatjitError::parse("expr", "unexpected end of input"));
        }

        self.height = 0;
        let b = self.bytes[self.pos];
        match b {
            b'(' => {
                self.pos += 1;
                let inner = self.parse_expression(PREC_NONE)?;
                self.skip_space();
                if self.pos >= self.bytes.len() || self.bytes[self.pos] != b')' {
                    return Err(DatjitError::parse("expr", "expected ')'"));
                }
                self.pos += 1;
                Ok(inner)
            }
            b'[' => {
                self.pos += 1;
                let items = self.parse_delimited(b']')?;
                self.grow(self.height, 1)?;
                Ok(Expression::List(items))
            }
            b'-' => {
                self.pos += 1;
                let operand = self.parse_expression(PREC_UNARY)?;
                self.grow(self.height, 1)?;
                Ok(Expression::UnaryOp {
                    op: UnaryOp::Neg,
                    operand: Box::new(operand),
                })
            }
            b'!' if self.pos + 1 >= self.bytes.len() || self.bytes[self.pos + 1] != b'=' => {
                self.pos += 1;
                let operand = self.parse_expression(PREC_UNARY)?;
                self.grow(self.height, 1)?;
                Ok(Expression::UnaryOp {
                    op: UnaryOp::Not,
                    operand: Box::new(operand),
                })
            }
            b'"' | b'\'' => self.parse_string(b),
            b'0'..=b'9' => self.parse_number(),
            _ if is_ident_start(b) => self.parse_ident_or_call(),
            _ => Err(DatjitError::parse(
                "expr",
                format!(
                    "unexpected character '{}' at byte {}",
                    self.src[self.pos..].chars().next().unwrap_or('?'),
                    self.pos
                ),
            )),
        }
    }

    fn parse_ident_or_call(&mut self) -> Result<Expression, DatjitError> {
        let start = self.pos;
        while self.pos < self.bytes.len() && is_ident_part(self.bytes[self.pos]) {
            self.pos += 1;
        }
        let word = &self.src[start..self.pos];
        self.grow(0, 1)?;

        match word {
            "null" => return Ok(Expression::Literal(LiteralValue::Null)),
            "true" => return Ok(Expression::Literal(LiteralValue::Bool(true))),
            "false" => return Ok(Expression::Literal(LiteralValue::Bool(false))),
            "not" => {
                let operand = self.parse_expression(PREC_NOT)?;
                self.grow(self.height, 1)?;
                return Ok(Expression::UnaryOp {
                    op: UnaryOp::Not,
                    operand: Box::new(operand),
                });
            }
            _ => {}
        }

        // Check for function call `name(...)` (allow optional whitespace before '(').
        let saved = self.pos;
        self.skip_space();
        if self.pos < self.bytes.len() && self.bytes[self.pos] == b'(' {
            self.pos += 1;
            let args = self.parse_delimited(b')')?;
            self.grow(self.height, 0)?;
            return Ok(Expression::FunctionCall {
                name: word.to_string(),
                args,
            });
        }
        self.pos = saved;

        // Dotted field path: `seg1.seg2.seg3`
        let mut segments = vec![word.to_string()];
        while self.pos < self.bytes.len() && self.bytes[self.pos] == b'.' {
            self.pos += 1;
            let seg_start = self.pos;
            while self.pos < self.bytes.len() && is_ident_part(self.bytes[self.pos]) {
                self.pos += 1;
            }
            if self.pos == seg_start {
                return Err(DatjitError::parse("expr", "invalid path after '.'"));
            }
            segments.push(self.src[seg_start..self.pos].to_string());
        }

        Ok(Expression::FieldRef(FieldPath::new(segments)))
    }

    /// Parse comma-separated expressions up to `closer`, leaving `height` at the tallest.
    fn parse_delimited(&mut self, closer: u8) -> Result<Vec<Expression>, DatjitError> {
        self.height = 0;
        self.skip_space();
        if self.pos < self.bytes.len() && self.bytes[self.pos] == closer {
            self.pos += 1;
            return Ok(Vec::new());
        }

        let mut items = Vec::new();
        let mut tallest = 0;
        loop {
            let expr = self.parse_expression(PREC_NONE)?;
            items.push(expr);
            tallest = tallest.max(self.height);
            self.height = tallest;
            self.skip_space();
            if self.pos >= self.bytes.len() {
                return Err(DatjitError::parse(
                    "expr",
                    format!("unclosed delimiter, expected '{}'", closer as char),
                ));
            }
            let c = self.bytes[self.pos];
            if c == b',' {
                self.pos += 1;
                continue;
            }
            if c == closer {
                self.pos += 1;
                return Ok(items);
            }
            return Err(DatjitError::parse(
                "expr",
                format!(
                    "expected ',' or '{}', got '{}'",
                    closer as char,
                    self.src[self.pos..].chars().next().unwrap_or('?')
                ),
            ));
        }
    }

    fn at_list(&mut self) -> bool {
        self.skip_space();
        self.bytes.get(self.pos) == Some(&b'[')
    }

    fn parse_in_list(&mut self) -> Result<Vec<Expression>, DatjitError> {
        self.pos += 1;
        self.parse_delimited(b']')
    }

    /// Parse the inclusive numeric range of `x in lo..hi`.
    fn parse_in_range(&mut self) -> Result<(Expression, Expression), DatjitError> {
        let usage = || DatjitError::parse("expr", "'in' requires '[list]' or a 'lo..hi' range");
        let lo = self.parse_bound()?.ok_or_else(usage)?;
        self.skip_space();
        if !self.src[self.pos..].starts_with("..") {
            return Err(usage());
        }
        self.pos += 2;
        let hi = self.parse_bound()?.ok_or_else(usage)?;
        if bound_value(&lo) > bound_value(&hi) {
            return Err(DatjitError::parse(
                "expr",
                "'in' range lower bound exceeds upper bound",
            ));
        }
        Ok((lo, hi))
    }

    fn parse_bound(&mut self) -> Result<Option<Expression>, DatjitError> {
        self.skip_space();
        let negative = self.bytes.get(self.pos) == Some(&b'-');
        self.pos += usize::from(negative);
        if !self.bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
            return Ok(None);
        }
        Ok(Some(match self.parse_number()? {
            Expression::Literal(LiteralValue::Int(n)) if negative => {
                Expression::Literal(LiteralValue::Int(-n))
            }
            Expression::Literal(LiteralValue::Float(f)) if negative => {
                Expression::Literal(LiteralValue::Float(-f))
            }
            other => other,
        }))
    }

    fn parse_string(&mut self, quote: u8) -> Result<Expression, DatjitError> {
        self.grow(0, 1)?;
        self.pos += 1; // opening quote
        let start = self.pos;
        while self.pos < self.bytes.len() && self.bytes[self.pos] != quote {
            if self.bytes[self.pos] == b'\\' && self.pos + 1 < self.bytes.len() {
                self.pos += 2;
                continue;
            }
            self.pos += 1;
        }
        if self.pos >= self.bytes.len() {
            return Err(DatjitError::parse("expr", "unterminated string literal"));
        }
        let raw = &self.src[start..self.pos];
        self.pos += 1; // closing quote
        Ok(Expression::Literal(LiteralValue::String(unescape(raw))))
    }

    fn parse_number(&mut self) -> Result<Expression, DatjitError> {
        self.grow(0, 1)?;
        let start = self.pos;
        let mut is_float = false;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b.is_ascii_digit() {
                self.pos += 1;
            } else if b == b'.' && !is_float {
                // Stop before range operator `..`
                if self.pos + 1 < self.bytes.len() && self.bytes[self.pos + 1] == b'.' {
                    break;
                }
                is_float = true;
                self.pos += 1;
            } else {
                break;
            }
        }
        let raw = &self.src[start..self.pos];
        if is_float {
            let f: f64 = raw
                .parse()
                .ok()
                .filter(|f: &f64| f.is_finite())
                .ok_or_else(|| {
                    DatjitError::parse("expr", format!("invalid float literal: {raw}"))
                })?;
            Ok(Expression::Literal(LiteralValue::Float(f)))
        } else {
            let n: i64 = raw.parse().map_err(|_| {
                DatjitError::parse("expr", format!("invalid integer literal: {raw}"))
            })?;
            Ok(Expression::Literal(LiteralValue::Int(n)))
        }
    }

    fn peek_op(&self) -> Option<(u8, InfixOp, usize)> {
        let rem = &self.src[self.pos..];
        if rem.is_empty() {
            return None;
        }
        if rem.starts_with("==") {
            return Some((PREC_EQ, InfixOp::Binary(BinaryOp::Eq), 2));
        }
        if rem.starts_with("!=") {
            return Some((PREC_EQ, InfixOp::Binary(BinaryOp::Neq), 2));
        }
        if rem.starts_with("<=") {
            return Some((PREC_ORD, InfixOp::Binary(BinaryOp::Lte), 2));
        }
        if rem.starts_with(">=") {
            return Some((PREC_ORD, InfixOp::Binary(BinaryOp::Gte), 2));
        }
        if rem.starts_with("&&") {
            return Some((PREC_AND, InfixOp::Binary(BinaryOp::And), 2));
        }
        if rem.starts_with("||") {
            return Some((PREC_OR, InfixOp::Binary(BinaryOp::Or), 2));
        }
        if rem.starts_with("and") && !has_ident_after(rem, 3) {
            return Some((PREC_AND, InfixOp::Binary(BinaryOp::And), 3));
        }
        if rem.starts_with("or") && !has_ident_after(rem, 2) {
            return Some((PREC_OR, InfixOp::Binary(BinaryOp::Or), 2));
        }
        if rem.starts_with("in") && !has_ident_after(rem, 2) {
            return Some((PREC_IN, InfixOp::In, 2));
        }

        match rem.as_bytes()[0] {
            b'+' => Some((PREC_ADD, InfixOp::Binary(BinaryOp::Add), 1)),
            b'-' => Some((PREC_ADD, InfixOp::Binary(BinaryOp::Sub), 1)),
            b'*' => Some((PREC_MUL, InfixOp::Binary(BinaryOp::Mul), 1)),
            b'/' => Some((PREC_MUL, InfixOp::Binary(BinaryOp::Div), 1)),
            b'%' => Some((PREC_MUL, InfixOp::Binary(BinaryOp::Mod), 1)),
            b'<' => Some((PREC_ORD, InfixOp::Binary(BinaryOp::Lt), 1)),
            b'>' => Some((PREC_ORD, InfixOp::Binary(BinaryOp::Gt), 1)),
            _ => None,
        }
    }

    fn skip_space(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }
}

/// Desugar `value in lo..hi` to `value >= lo and value <= hi`.
fn in_range(value: Expression, lo: Expression, hi: Expression) -> Expression {
    let compare = |left, op, right| Expression::BinaryOp {
        left: Box::new(left),
        op,
        right: Box::new(right),
    };
    compare(
        compare(value.clone(), BinaryOp::Gte, lo),
        BinaryOp::And,
        compare(value, BinaryOp::Lte, hi),
    )
}

fn bound_value(bound: &Expression) -> f64 {
    match bound {
        Expression::Literal(LiteralValue::Int(n)) => *n as f64,
        Expression::Literal(LiteralValue::Float(f)) => *f,
        _ => f64::NAN,
    }
}

fn has_ident_after(s: &str, offset: usize) -> bool {
    s.as_bytes().get(offset).copied().is_some_and(is_ident_part)
}

fn is_ident_start(b: u8) -> bool {
    b == b'_' || b.is_ascii_alphabetic()
}

fn is_ident_part(b: u8) -> bool {
    b == b'_' || b.is_ascii_alphanumeric()
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                match next {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    '\'' => out.push('\''),
                    other => out.push(other),
                }
            } else {
                out.push('\\');
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hostile_nesting_and_length_are_rejected() {
        for src in [
            "(".repeat(100_000),
            "-".repeat(100_000),
            "not ".repeat(100_000),
            "[".repeat(100_000),
            "f(".repeat(100_000),
            format!("1{}", " + 1".repeat(100_000)),
            format!("a{}", " in 1..2".repeat(100)),
            format!("[{}1]", "1, ".repeat(100_000)),
        ] {
            assert!(parse_expr(&src).is_err());
        }
        assert!(parse_expr(&format!("1{}", " + 1".repeat(200))).is_ok());
        assert!(parse_expr(&format!("x in [{}1]", "1, ".repeat(5_000))).is_ok());
    }

    #[test]
    fn test_not_binds_looser_than_comparison() {
        for (src, canonical) in [
            ("not a == b", "not a == b"),
            ("not (a == b)", "not a == b"),
            ("not x in [1, 2]", "not x in [1, 2]"),
            ("not a and b", "not a and b"),
            ("not (a and b)", "not (a and b)"),
            ("!a == b", "(not a) == b"),
            ("-(not a)", "-(not a)"),
        ] {
            let ast = parse_expr(src).unwrap();
            assert_eq!(render_expr(&ast), canonical, "{src}");
            assert_eq!(parse_expr(canonical).unwrap(), ast, "{src}");
        }
        assert_eq!(
            parse_expr("not a == b").unwrap(),
            parse_expr("!(a == b)").unwrap()
        );
    }

    #[test]
    fn test_in_range_desugars_to_bounds() {
        assert_eq!(
            parse_expr("count(Team.leads) in 1..3").unwrap(),
            parse_expr("count(Team.leads) >= 1 and count(Team.leads) <= 3").unwrap()
        );
        let mixed = parse_expr("a in -2..1.5 or b").unwrap();
        assert_eq!(render_expr(&mixed), "a >= -2 and a <= 1.5 or b");
        for bad in ["a in 3..1", "a in 1", "a in b..3", "a in 1.."] {
            assert!(parse_expr(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn test_float_literals_render_as_floats() {
        let ast = parse_expr("a / 2.0").unwrap();
        assert_eq!(render_expr(&ast), "a / 2.0");
        assert_ne!(
            render_expr(&ast),
            render_expr(&parse_expr("a / 2").unwrap())
        );
        assert!(parse_expr(&format!("{}.0", "9".repeat(400))).is_err());
    }

    #[test]
    fn test_if_then_ignores_quoted_then() {
        assert_eq!(
            normalize_expr(r#"if a == "x then y" then b"#),
            r#"not (a == "x then y") or (b)"#
        );
    }

    #[test]
    fn test_parse_arithmetic_precedence() {
        let expr = parse_expr("a + b * c").unwrap();
        assert_eq!(
            expr,
            Expression::BinaryOp {
                left: Box::new(Expression::FieldRef(FieldPath::parse("a"))),
                op: BinaryOp::Add,
                right: Box::new(Expression::BinaryOp {
                    left: Box::new(Expression::FieldRef(FieldPath::parse("b"))),
                    op: BinaryOp::Mul,
                    right: Box::new(Expression::FieldRef(FieldPath::parse("c"))),
                }),
            }
        );
    }

    #[test]
    fn test_parse_grouping_and_unary() {
        let expr = parse_expr("-(a + 1) * 2").unwrap();
        assert!(matches!(
            expr,
            Expression::BinaryOp {
                op: BinaryOp::Mul,
                ..
            }
        ));

        let not_kw = parse_expr("not active").unwrap();
        let not_bang = parse_expr("!active").unwrap();
        assert_eq!(not_kw, not_bang);
    }

    #[test]
    fn test_parse_logical_operators() {
        let a = parse_expr("x > 0 and y < 10 or z == null").unwrap();
        let b = parse_expr("x > 0 && y < 10 || z == null").unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn test_parse_in_list_and_standalone_list() {
        let expr = parse_expr(r#"status in ["active", "pending"]"#).unwrap();
        assert!(matches!(expr, Expression::InList { .. }));

        let list = parse_expr("[1, 2, 3]").unwrap();
        assert!(matches!(list, Expression::List(items) if items.len() == 3));
    }

    #[test]
    fn test_parse_function_call_and_paths() {
        let expr = parse_expr(r#"if(Order.total > 100, concat(name, " - vip"), "std")"#).unwrap();
        let paths = collect_field_paths(&expr);
        assert_eq!(
            paths,
            vec![FieldPath::parse("Order.total"), FieldPath::parse("name")]
        );
    }

    #[test]
    fn test_normalize_if_then() {
        assert_eq!(
            normalize_if_then(r#"if Order.status == "shipped" then Order.shipped_at != null"#),
            Some(r#"not (Order.status == "shipped") or (Order.shipped_at != null)"#.into())
        );
        assert_eq!(normalize_if_then("User.age >= 18"), None);
        assert_eq!(
            normalize_expr("User.age >= 18"),
            "User.age >= 18".to_string()
        );
    }

    #[test]
    fn test_parse_errors() {
        assert!(parse_expr("").is_err());
        assert!(parse_expr("a +").is_err());
        assert!(parse_expr("(a + b").is_err());
        assert!(parse_expr(r#""unterminated"#).is_err());
        assert!(parse_expr("a in 123").is_err());
        assert!(parse_expr("a.").is_err());
        assert!(parse_expr("a b").is_err());
    }

    #[test]
    fn test_string_escapes() {
        let expr = parse_expr(r#""hello \"world\"\nline2""#).unwrap();
        assert_eq!(
            expr,
            Expression::Literal(LiteralValue::String("hello \"world\"\nline2".into()))
        );
    }

    #[test]
    fn test_render_expr_precedence_round_trip() {
        for src in [
            "(a + b) * c",
            "a + b * c",
            "a - (b - c)",
            "-(a + b)",
            "not (a and b)",
            "(a or b) and c",
        ] {
            let ast = parse_expr(src).unwrap();
            let rendered = render_expr(&ast);
            let reparsed = parse_expr(&rendered).unwrap();
            assert_eq!(ast, reparsed, "failed round-trip for {src} -> {rendered}");
        }
        assert_ne!(
            render_expr(&parse_expr("(a + b) * c").unwrap()),
            render_expr(&parse_expr("a + b * c").unwrap())
        );
    }
}
