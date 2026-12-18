//! Unified Pratt expression parser and AST helpers for `@derived`, `compute:`,
//! `default_chain:`, and `rules:` expressions.

use crate::error::DatjitError;
use crate::model::decorator::{BinaryOp, Expression, FieldPath, LiteralValue, UnaryOp};

/// Operator precedences (higher binds tighter).
const PREC_NONE: u8 = 0;
const PREC_OR: u8 = 1;
const PREC_AND: u8 = 2;
const PREC_EQ: u8 = 3;
const PREC_ORD: u8 = 4;
const PREC_IN: u8 = 5;
const PREC_ADD: u8 = 6;
const PREC_MUL: u8 = 7;
const PREC_UNARY: u8 = 8;

/// Rewrite DSL `if X then Y` shorthand into `not (X) or (Y)`.
/// Returns `None` if `src` is not an `if ... then ...` expression.
pub fn normalize_if_then(src: &str) -> Option<String> {
    let trimmed = src.trim();
    let rest = trimmed.strip_prefix("if ")?;
    let idx = rest.find(" then ")?;
    let cond = rest[..idx].trim();
    let then = rest[idx + " then ".len()..].trim();
    if cond.is_empty() || then.is_empty() {
        return None;
    }
    Some(format!("not ({cond}) or ({then})"))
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

/// Render an `Expression` AST back into a canonical, precedence-preserving string
/// that round-trips losslessly through [`parse_expr`].
pub fn render_expr(expr: &Expression) -> String {
    match expr {
        Expression::Literal(lit) => match lit {
            LiteralValue::String(s) => format!("\"{}\"", escape_quoted_string(s)),
            LiteralValue::Int(n) => n.to_string(),
            LiteralValue::Float(f) => f.to_string(),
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
            let needs_parens = expr_precedence(operand) < PREC_UNARY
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
        Expression::UnaryOp { .. } => PREC_UNARY,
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
}

impl<'a> ExprParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn parse_expression(&mut self, min_prec: u8) -> Result<Expression, DatjitError> {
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

            match op {
                InfixOp::In => {
                    let list = self.parse_in_list()?;
                    left = Expression::InList {
                        value: Box::new(left),
                        list,
                    };
                }
                InfixOp::Binary(bin_op) => {
                    let right = self.parse_expression(prec + 1)?;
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
                Ok(Expression::List(items))
            }
            b'-' => {
                self.pos += 1;
                let operand = self.parse_expression(PREC_UNARY)?;
                Ok(Expression::UnaryOp {
                    op: UnaryOp::Neg,
                    operand: Box::new(operand),
                })
            }
            b'!' if self.pos + 1 >= self.bytes.len() || self.bytes[self.pos + 1] != b'=' => {
                self.pos += 1;
                let operand = self.parse_expression(PREC_UNARY)?;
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

        match word {
            "null" => return Ok(Expression::Literal(LiteralValue::Null)),
            "true" => return Ok(Expression::Literal(LiteralValue::Bool(true))),
            "false" => return Ok(Expression::Literal(LiteralValue::Bool(false))),
            "not" => {
                let operand = self.parse_expression(PREC_UNARY)?;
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

    fn parse_delimited(&mut self, closer: u8) -> Result<Vec<Expression>, DatjitError> {
        self.skip_space();
        if self.pos < self.bytes.len() && self.bytes[self.pos] == closer {
            self.pos += 1;
            return Ok(Vec::new());
        }

        let mut items = Vec::new();
        loop {
            let expr = self.parse_expression(PREC_NONE)?;
            items.push(expr);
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

    fn parse_in_list(&mut self) -> Result<Vec<Expression>, DatjitError> {
        self.skip_space();
        if self.pos >= self.bytes.len() || self.bytes[self.pos] != b'[' {
            return Err(DatjitError::parse("expr", "'in' requires '[list]'"));
        }
        self.pos += 1;
        self.parse_delimited(b']')
    }

    fn parse_string(&mut self, quote: u8) -> Result<Expression, DatjitError> {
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
                .map_err(|_| DatjitError::parse("expr", format!("invalid float literal: {raw}")))?;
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
