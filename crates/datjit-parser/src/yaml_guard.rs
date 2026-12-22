//! Guards against small YAML texts that take the YAML library a lot of time or memory.
//!
//! Deeply nested flow collections (`[[[[...`) need quadratic time before the library reports
//! them, so they are found here, in one pass over the text. Aliases repeat what their anchor
//! holds, so the size of the result is counted before it is built.

use std::cell::Cell;
use std::fmt;

use serde::de::{DeserializeSeed, Deserializer, EnumAccess, Error, MapAccess, SeqAccess, Visitor};

use datjit_core::error::DatjitError;
use datjit_core::util::MAX_NESTING_DEPTH;

/// Reject YAML text that would take far more time or memory to read than its size suggests.
pub fn check_yaml(text: &str) -> Result<(), DatjitError> {
    check_flow_nesting(text)?;
    check_aliases(text)
}

/// Reject YAML text whose aliases expand to much more than was written. Text without
/// aliases always passes, and so do anchors that share a few settings among many entities.
fn check_aliases(text: &str) -> Result<(), DatjitError> {
    if !text.contains('*') {
        return Ok(());
    }
    let budget = Budget {
        nodes: Cell::new(text.len() + 100_000),
        bytes: Cell::new(4 * text.len() + 1_000_000),
        is_spent: Cell::new(false),
    };
    // Any other error is reported when the text is read for good.
    let _ = budget.deserialize(serde_yaml::Deserializer::from_str(text));
    if budget.is_spent.get() {
        return Err(DatjitError::parse(
            "yaml",
            "aliases (*name) repeat too much of the document",
        ));
    }
    Ok(())
}

/// Reads any value and keeps nothing, until the document turns out to be too large.
struct Budget {
    nodes: Cell<usize>,
    bytes: Cell<usize>,
    is_spent: Cell<bool>,
}

impl Budget {
    fn spend<E: Error>(&self, bytes: usize) -> Result<(), E> {
        let nodes = self.nodes.get().checked_sub(1);
        match (nodes, self.bytes.get().checked_sub(bytes)) {
            (Some(nodes), Some(bytes)) => {
                self.nodes.set(nodes);
                self.bytes.set(bytes);
                Ok(())
            }
            _ => {
                self.is_spent.set(true);
                Err(E::custom("too large"))
            }
        }
    }
}

impl<'de> DeserializeSeed<'de> for &Budget {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for &Budget {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("any YAML value")
    }

    fn visit_bool<E: Error>(self, _: bool) -> Result<(), E> {
        self.spend(0)
    }

    fn visit_i64<E: Error>(self, _: i64) -> Result<(), E> {
        self.spend(0)
    }

    fn visit_u64<E: Error>(self, _: u64) -> Result<(), E> {
        self.spend(0)
    }

    fn visit_f64<E: Error>(self, _: f64) -> Result<(), E> {
        self.spend(0)
    }

    fn visit_str<E: Error>(self, text: &str) -> Result<(), E> {
        self.spend(text.len())
    }

    fn visit_unit<E: Error>(self) -> Result<(), E> {
        self.spend(0)
    }

    fn visit_none<E: Error>(self) -> Result<(), E> {
        self.spend(0)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        self.deserialize(deserializer)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<(), A::Error> {
        self.spend(0)?;
        while items.next_element_seed(self)?.is_some() {}
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<(), A::Error> {
        self.spend(0)?;
        while entries.next_key_seed(self)?.is_some() {
            entries.next_value_seed(self)?;
        }
        Ok(())
    }

    /// A value with a tag, as in `!name [1, 2]`.
    fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<(), A::Error> {
        use serde::de::VariantAccess;
        self.spend(0)?;
        let ((), value) = data.variant_seed(self)?;
        value.newtype_variant_seed(self)
    }
}

/// Reject YAML text whose brackets are nested deeper than the YAML library accepts.
///
/// The scan follows YAML's rules for where a bracket opens a collection, so brackets in
/// strings, comments, block scalars and plain text do not count. Where the text is not
/// valid YAML, the result does not matter: the library reports that.
fn check_flow_nesting(text: &str) -> Result<(), DatjitError> {
    match deepest_flow(text, MAX_NESTING_DEPTH) {
        Ok(_) => Ok(()),
        Err(line) => Err(DatjitError::parse(
            "yaml",
            format!("brackets nested deeper than {MAX_NESTING_DEPTH} levels at line {line}"),
        )),
    }
}

/// How deep flow collections go in `text`, or the line on which they pass `limit`.
fn deepest_flow(text: &str, limit: usize) -> Result<usize, usize> {
    let mut scan = Scan::default();
    let mut deepest = 0;
    for (i, line) in lines(text).enumerate() {
        scan.line(line.as_bytes(), limit).map_err(|()| i + 1)?;
        deepest = deepest.max(scan.deepest);
    }
    Ok(deepest)
}

/// The lines of `text`, ended by any of the line breaks that the YAML library knows.
fn lines(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = Some(text);
    std::iter::from_fn(move || {
        let current = rest?;
        let is_break = |c| matches!(c, '\n' | '\r' | '\u{85}' | '\u{2028}' | '\u{2029}');
        let Some(end) = current.find(is_break) else {
            rest = None;
            return Some(current);
        };
        let (line, after) = current.split_at(end);
        let after = after.strip_prefix("\r\n").or_else(|| {
            let mut chars = after.chars();
            chars.next();
            Some(chars.as_str())
        });
        rest = after;
        Some(line)
    })
}

#[derive(Default)]
struct Scan {
    depth: usize,
    deepest: usize,
    /// The quote that ends the current quoted scalar.
    quote: Option<u8>,
    place: Place,
    /// Columns of the block collections around the current position, innermost last.
    parents: Vec<usize>,
    /// Column of the current node, which is that of its mapping when it turns out to be a key.
    node_column: usize,
    /// Column of the anchor or tag in front of the current node.
    properties: Option<usize>,
    /// Inside a block scalar or a multi-line plain scalar: lines indented deeper than this
    /// many columns are text. `None` within is the document level, where every line is.
    text: Option<TextBlock>,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// A node can begin here, so a quote or bracket is not text.
    #[default]
    Start,
    /// Within plain text.
    Plain,
    /// After a quoted scalar, a flow collection or an alias.
    After,
}

struct TextBlock {
    parent: Option<usize>,
    is_plain: bool,
    /// Indentation of a block scalar, which its first line sets.
    indent: Option<usize>,
    has_explicit_indent: bool,
}

impl Scan {
    /// Enter the block collection at `column`, leaving the ones further right.
    fn enter(&mut self, column: usize) {
        while self.parents.last().is_some_and(|c| *c > column) {
            self.parents.pop();
        }
        if self.parents.last() != Some(&column) {
            self.parents.push(column);
        }
        self.place = Place::Start;
        self.properties = None;
    }

    fn line(&mut self, line: &[u8], limit: usize) -> Result<(), ()> {
        // The library skips a byte order mark at the start of any line outside text.
        let marked = line.strip_prefix(b"\xEF\xBB\xBF");
        let marked = marked
            .filter(|_| self.quote.is_none() && self.text.as_ref().is_none_or(|t| !t.is_plain));
        let line = marked.unwrap_or(line);
        let mut i = 0;
        self.properties = None;
        if self.quote.is_none() && self.depth == 0 {
            let is_marker = marked.is_none() && line.starts_with(b"---") && ends_token(line, 3);
            if is_marker {
                self.text = None;
            }
            let indent = line.iter().take_while(|c| **c == b' ').count();
            let rest = &line[indent..];
            let is_blank = rest.iter().all(u8::is_ascii_whitespace);
            if let Some(text) = &mut self.text {
                let is_comment = text.is_plain && rest.first() == Some(&b'#');
                let is_inside = match text.indent {
                    Some(own) => indent >= own,
                    None => text.parent.is_none_or(|c| indent > c),
                };
                if is_blank || (is_inside && !is_comment) {
                    if !is_blank && !text.is_plain && !text.has_explicit_indent {
                        text.indent.get_or_insert(indent);
                    }
                    if text.is_plain && has_comment(rest) {
                        self.text = None;
                    }
                    return Ok(());
                }
                self.text = None;
            }
            if is_blank || line.starts_with(b"%") {
                return Ok(());
            }
            while self.parents.last().is_some_and(|c| *c > indent) {
                self.parents.pop();
            }
            self.place = Place::Start;
            i = indent;
            if is_marker {
                self.parents.clear();
                i = 3;
            }
        }
        while i < line.len() {
            i = if let Some(quote) = self.quote {
                self.quoted(line, i, quote)
            } else if self.depth > 0 {
                self.flow(line, i, limit)?
            } else {
                self.block(line, i, limit)?
            };
        }
        Ok(())
    }

    fn quoted(&mut self, line: &[u8], i: usize, quote: u8) -> usize {
        match line[i] {
            b'\\' if quote == b'"' => i + 2,
            c if c == quote => {
                if quote == b'\'' && line.get(i + 1) == Some(&quote) {
                    return i + 2;
                }
                self.quote = None;
                i + 1
            }
            _ => i + 1,
        }
    }

    fn open(&mut self, limit: usize) -> Result<(), ()> {
        self.depth += 1;
        self.deepest = self.deepest.max(self.depth);
        self.place = Place::Start;
        if self.depth > limit {
            return Err(());
        }
        Ok(())
    }

    /// One step inside a flow collection, where brackets always open or close one.
    fn flow(&mut self, line: &[u8], i: usize, limit: usize) -> Result<usize, ()> {
        let after_space = i == 0 || line[i - 1].is_ascii_whitespace();
        match line[i] {
            b'#' if after_space || self.place != Place::Plain => return Ok(line.len()),
            c if c.is_ascii_whitespace() => {}
            b'[' | b'{' => self.open(limit)?,
            b']' | b'}' => {
                self.depth -= 1;
                self.place = Place::After;
            }
            b',' => self.place = Place::Start,
            b':' | b'?' if ends_token(line, i + 1) || is_flow_mark(line.get(i + 1)) => {
                self.place = Place::Start;
            }
            // `"key":value` needs no space.
            b':' if i > 0 && matches!(line[i - 1], b'"' | b'\'' | b']' | b'}') => {
                self.place = Place::Start;
            }
            c @ (b'"' | b'\'') if self.place == Place::Start => {
                self.quote = Some(c);
                self.place = Place::After;
            }
            b'&' | b'!' if self.place == Place::Start => {
                let length = line[i..]
                    .iter()
                    .take_while(|c| !c.is_ascii_whitespace() && !is_flow_mark(Some(*c)))
                    .count();
                return Ok(i + length);
            }
            _ => self.place = Place::Plain,
        }
        Ok(i + 1)
    }

    /// One token outside flow collections.
    fn block(&mut self, line: &[u8], i: usize, limit: usize) -> Result<usize, ()> {
        let c = line[i];
        if c.is_ascii_whitespace() {
            return Ok(i + 1);
        }
        if c == b'#' {
            return Ok(line.len());
        }
        if self.place != Place::Start {
            match c {
                b':' if ends_token(line, i + 1) => self.enter(self.node_column),
                // Not valid here, but the library scans on before it says so.
                b'[' | b'{' => self.open(limit)?,
                _ => {}
            }
            return Ok(i + 1);
        }
        match c {
            b'-' | b'?' | b':' if ends_token(line, i + 1) => {
                self.enter(self.properties.unwrap_or(i));
                return Ok(i + 1);
            }
            b'&' | b'!' => {
                self.properties.get_or_insert(i);
                return Ok(token_end(line, i));
            }
            b'|' | b'>' => {
                self.text = Some(TextBlock {
                    parent: self.parents.last().copied(),
                    is_plain: false,
                    indent: None,
                    has_explicit_indent: line[i..].iter().any(u8::is_ascii_digit),
                });
                return Ok(line.len());
            }
            _ => {}
        }
        self.node_column = self.properties.unwrap_or(i);
        match c {
            b'[' | b'{' => self.open(limit)?,
            b'"' | b'\'' => {
                self.quote = Some(c);
                self.place = Place::After;
            }
            b'*' => {
                self.place = Place::After;
                return Ok(token_end(line, i));
            }
            _ => {
                let is_end = |j: &usize| match line[*j] {
                    b':' => ends_token(line, j + 1),
                    b'#' => *j > i && line[j - 1].is_ascii_whitespace(),
                    _ => false,
                };
                return Ok(match (i..line.len()).find(is_end) {
                    Some(end) if line[end] == b':' => {
                        self.enter(self.node_column);
                        end + 1
                    }
                    Some(_) => line.len(),
                    None => {
                        self.text = Some(TextBlock {
                            parent: self.parents.last().copied(),
                            is_plain: true,
                            indent: None,
                            has_explicit_indent: false,
                        });
                        line.len()
                    }
                });
            }
        }
        Ok(i + 1)
    }
}

fn ends_token(line: &[u8], i: usize) -> bool {
    line.get(i).is_none_or(u8::is_ascii_whitespace)
}

fn token_end(line: &[u8], i: usize) -> usize {
    let length = line[i..].iter().take_while(|c| !c.is_ascii_whitespace());
    i + length.count()
}

fn is_flow_mark(c: Option<&u8>) -> bool {
    matches!(c, Some(b'[' | b']' | b'{' | b'}' | b','))
}

fn has_comment(line: &[u8]) -> bool {
    line.windows(2)
        .any(|pair| pair[0].is_ascii_whitespace() && pair[1] == b'#')
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_yaml::Value;

    fn depth(text: &str) -> usize {
        deepest_flow(text, usize::MAX).unwrap()
    }

    #[test]
    fn test_brackets_that_open_collections() {
        for (text, expected) in [
            ("[[[", 3),
            ("a: [1, [2, 3], {b: [4]}]", 3),
            ("- - [[1]]", 2),
            ("- a: [\n  [1],\n  {b: 2}]\n  c: [[[3]]]", 3),
            ("a:\n  [[1]]", 2),
            ("a: &x !!seq [[1]]", 2),
            ("? [[1]]\n: [[[2]]]", 3),
            ("--- [[1]]", 2),
            ("{\"a\":[[1]]}", 3),
            ("a: 'x'\nb: [[1]]", 2),
            ("a: |\n  [[[\nb: [1]", 1),
            ("a: text\n  [[[ more\nb: [1]", 1),
            ("- a: |\n    [[[\n  b: [[1]]", 2),
            ("&x a: |\n [[[\nb: [[1]]", 2),
            ("|\n  [[[\n--- [[1]]", 2),
            ("? \n|\na: [[1]]", 2),
            ("# c\r[[1]]", 2),
            ("# c\r\n[[1]]", 2),
            ("# c\u{85}[[1]]", 2),
            ("# c\u{2028}[[1]]", 2),
            ("# c\u{2029}[[1]]", 2),
            ("\u{feff}[[1]]", 2),
            ("# c\n\u{feff}[[1]]", 2),
        ] {
            assert_eq!(depth(text), expected, "{text}");
        }
    }

    #[test]
    fn test_brackets_in_text() {
        for text in [
            "a: x[[[[",
            "a: \"[[[[\"",
            "a: 'it''s [[[['",
            "a: \"\\\"[[[[\"",
            "a: \"two\n  lines [[[[\"",
            "a: 1 # [[[[",
            "# [[[[",
            "a: |\n  [[[[\n\n  {{{{",
            "- >-\n  [[[[",
            "a:\n  b: |+2\n      [[[[",
            "a: |1\n    x\n  [[[[",
            "&x a: |\n [[[[",
            "a: some\n  [[[[",
            "a:\n  some\n  [[[[",
            "a: string @pattern([[[[)",
            "%TAG ! [[[[",
        ] {
            assert_eq!(depth(text), 0, "{text}");
        }
        assert_eq!(depth("a: [it's [[, b]"), 3);
        assert_eq!(depth("a: ['[[', \"[[\", # [[\n b]"), 1);
    }

    /// Nesting of the collections in `value`, flow or not.
    fn value_depth(value: &Value) -> usize {
        match value {
            Value::Sequence(items) => 1 + items.iter().map(value_depth).max().unwrap_or(0),
            Value::Mapping(map) => {
                let parts = map.iter().flat_map(|(k, v)| [k, v]);
                1 + parts.map(value_depth).max().unwrap_or(0)
            }
            Value::Tagged(tagged) => value_depth(&tagged.value),
            _ => 0,
        }
    }

    /// Whatever the library accepts must not look deeper to the scan than it is.
    #[test]
    fn test_scan_never_overcounts_valid_yaml() {
        const PARTS: &[&str] = &[
            "a",
            "b: ",
            ": ",
            ":",
            "- ",
            "? ",
            "[",
            "[",
            "]",
            "]",
            "{",
            "}",
            ", ",
            "\n",
            "\n",
            "\n  ",
            "\n    ",
            " ",
            "\"",
            "\"",
            "'",
            "'",
            "#",
            " # ",
            "|",
            "|\n",
            ">-\n  ",
            "\\",
            "!t ",
            "&x ",
            "c d",
            "--- ",
            "-",
            "it's",
            "\r",
            "\r\n  ",
            "\u{85}",
            "\u{2028}  ",
            "\u{2029}",
            "\u{feff}",
            "é",
        ];
        let mut state = 42u64;
        let mut next = |n: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) as usize % n
        };
        let mut nested = 0;
        for _ in 0..60_000 {
            let text: String = (0..3 + next(12))
                .map(|_| PARTS[next(PARTS.len())])
                .collect();
            let Ok(value) = serde_yaml::from_str::<Value>(&text) else {
                continue;
            };
            let actual = value_depth(&value);
            assert!(
                depth(&text) <= actual,
                "{text:?}: {} > {actual}",
                depth(&text)
            );
            nested += usize::from(depth(&text) > 0);
        }
        assert!(nested > 100, "only {nested} samples had brackets");
    }
}
