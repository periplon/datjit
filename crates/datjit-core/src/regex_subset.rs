//! The regular-expression subset accepted by `@pattern("...")`.
//!
//! Supported: literals, `\d` `\w` `\s`, escaped punctuation, `.`, character classes
//! with ranges and negation, groups (`(...)`, `(?:...)`), alternation, the quantifiers
//! `?` `*` `+` `{n}` `{n,}` `{n,m}`, and the anchors `^` / `$` at the ends of the
//! pattern or of a top-level alternative. A pattern always describes the whole value,
//! so anchors carry no information and do not appear in the AST.

use std::cell::Cell;
use std::collections::BTreeSet;

use crate::error::DatjitError;
use crate::util::{take, MAX_NESTING_DEPTH};

/// Largest bound accepted in `{n}`, `{n,}` and `{n,m}`.
pub const MAX_REPEAT: u32 = 1_000;

/// Largest minimum match length, in characters, that a pattern may demand.
pub const MAX_MIN_LEN: usize = 10_000;

const PRINTABLE: (char, char) = (' ', '~');

/// Parsed pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegexNode {
    Literal(char),
    /// `.`: any character except a newline.
    Any,
    /// `[...]`, `\d`, `\w` or `\s`.
    Class(CharClass),
    /// Sequence; empty for an empty pattern, group or alternative.
    Concat(Vec<RegexNode>),
    /// Two or more alternatives.
    Alternate(Vec<RegexNode>),
    /// `max: None` means unbounded.
    Repeat {
        node: Box<RegexNode>,
        min: u32,
        max: Option<u32>,
    },
}

/// Set of characters, stored as sorted, non-overlapping inclusive ranges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CharClass {
    pub ranges: Vec<(char, char)>,
    pub negated: bool,
}

impl CharClass {
    fn new(mut ranges: Vec<(char, char)>, negated: bool) -> Self {
        ranges.sort_unstable();
        let mut merged: Vec<(char, char)> = Vec::with_capacity(ranges.len());
        for (lo, hi) in ranges {
            match merged.last_mut() {
                Some(last) if lo as u32 <= last.1 as u32 + 1 => last.1 = last.1.max(hi),
                _ => merged.push((lo, hi)),
            }
        }
        Self {
            ranges: merged,
            negated,
        }
    }

    pub fn contains(&self, c: char) -> bool {
        self.ranges.iter().any(|&(lo, hi)| lo <= c && c <= hi) != self.negated
    }

    /// Number of characters a generator should sample from: the printable ASCII members,
    /// or every member when the class has no printable ASCII ones. Never 0 for a class
    /// produced by [`parse_regex`].
    pub fn candidate_count(&self) -> usize {
        self.candidate_ranges().map(range_len).sum()
    }

    /// The candidate at `index` in ascending order.
    pub fn candidate(&self, mut index: usize) -> Option<char> {
        for (lo, hi) in self.candidate_ranges() {
            let len = range_len((lo, hi));
            if index < len {
                let offset = u32::try_from(index).ok()?;
                let code = lo as u32 + offset;
                let skips_surrogates = lo <= SURROGATES.0 && code > SURROGATES.0 as u32;
                return char::from_u32(code + if skips_surrogates { SURROGATE_COUNT } else { 0 });
            }
            index -= len;
        }
        None
    }

    /// The candidates as runs of consecutive characters: the first of each and their number.
    pub fn candidate_runs(&self) -> impl Iterator<Item = (char, usize)> + '_ {
        let runs = self.candidate_ranges().flat_map(|(lo, hi)| {
            if lo <= SURROGATES.0 && hi >= SURROGATES.1 {
                [Some((lo, SURROGATES.0)), Some((SURROGATES.1, hi))]
            } else {
                [Some((lo, hi)), None]
            }
        });
        runs.flatten().map(|run| (run.0, range_len(run)))
    }

    fn candidate_ranges(&self) -> impl Iterator<Item = (char, char)> + '_ {
        let printable = |&(lo, hi): &(char, char)| {
            let clipped = (lo.max(PRINTABLE.0), hi.min(PRINTABLE.1));
            (clipped.0 <= clipped.1).then_some(clipped)
        };
        let has_printable = self.ranges.iter().any(|range| printable(range).is_some());
        let listed = self.ranges.iter().filter_map(move |range| {
            if has_printable {
                printable(range)
            } else {
                Some(*range)
            }
        });
        // The gaps of a negated class, within printable ASCII.
        let mut next = PRINTABLE.0 as u8;
        let ends = self.ranges.iter().map(|&(lo, hi)| (lo as u32, hi as u32));
        let gaps = ends.chain([(PRINTABLE.1 as u32 + 1, u32::MAX)]);
        let gaps = gaps.filter_map(move |(lo, hi)| {
            let gap = (next, lo.min(PRINTABLE.1 as u32 + 1) as u8);
            next = next.max(hi.saturating_add(1).min(PRINTABLE.1 as u32 + 1) as u8);
            (gap.0 < gap.1).then(|| (char::from(gap.0), char::from(gap.1 - 1)))
        });
        let (listed, gaps) = match self.negated {
            true => (None, Some(gaps)),
            false => (Some(listed), None),
        };
        listed
            .into_iter()
            .flatten()
            .chain(gaps.into_iter().flatten())
    }
}

/// The characters on either side of the code points that are not characters.
const SURROGATES: (char, char) = ('\u{D7FF}', '\u{E000}');
const SURROGATE_COUNT: u32 = SURROGATES.1 as u32 - SURROGATES.0 as u32 - 1;

fn range_len((lo, hi): (char, char)) -> usize {
    let spans_surrogates = lo <= SURROGATES.0 && hi >= SURROGATES.1;
    let skipped = if spans_surrogates { SURROGATE_COUNT } else { 0 };
    (hi as u32 - lo as u32 + 1 - skipped) as usize
}

/// Longest length that validation decides exactly.
const MAX_CHECKED_LEN: usize = 1_000;

/// A set of text lengths from 0 to a limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LengthSet {
    bits: Vec<u64>,
    limit: usize,
}

impl LengthSet {
    fn new(lengths: &[usize], limit: usize) -> Self {
        let mut set = Self {
            bits: vec![0; limit / 64 + 1],
            limit,
        };
        for &len in lengths.iter().filter(|&&len| len <= limit) {
            set.bits[len / 64] |= 1 << (len % 64);
        }
        set
    }

    pub fn contains(&self, len: usize) -> bool {
        len <= self.limit && self.bits[len / 64] & (1 << (len % 64)) != 0
    }

    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        (0..=self.limit).filter(|&len| self.contains(len))
    }

    fn or(mut self, other: &Self) -> Self {
        for (word, more) in self.bits.iter_mut().zip(&other.bits) {
            *word |= more;
        }
        self
    }

    /// The lengths of a text of this set followed by one of `other`.
    pub fn then(&self, other: &Self) -> Self {
        let mut out = Self::new(&[], self.limit);
        let count = |set: &Self| {
            set.bits
                .iter()
                .map(|w| w.count_ones() as usize)
                .sum::<usize>()
        };
        // Ranges without gaps, the usual case, add up without looking at every length.
        let range = |set: &Self| {
            let first = set.bits.iter().position(|w| *w != 0)?;
            let last = set.bits.iter().rposition(|w| *w != 0)?;
            let lo = first * 64 + set.bits[first].trailing_zeros() as usize;
            let hi = last * 64 + 63 - set.bits[last].leading_zeros() as usize;
            (hi - lo + 1 == count(set)).then_some((lo, hi))
        };
        if let (Some(a), Some(b)) = (range(self), range(other)) {
            for len in a.0 + b.0..=(a.1 + b.1).min(self.limit) {
                out.bits[len / 64] |= 1 << (len % 64);
            }
            return out;
        }
        let (few, many) = if count(self) <= count(other) {
            (self, other)
        } else {
            (other, self)
        };
        for len in few.iter() {
            let (words, shift) = (len / 64, len % 64);
            for (i, &word) in many.bits.iter().enumerate() {
                if let Some(target) = out.bits.get_mut(i + words) {
                    *target |= word << shift;
                }
                if let Some(target) = out.bits.get_mut(i + words + 1).filter(|_| shift > 0) {
                    *target |= word >> (64 - shift);
                }
            }
        }
        if let Some(last) = out.bits.last_mut() {
            *last &= u64::MAX >> (63 - self.limit % 64);
        }
        out
    }

    /// The lengths of `rounds` texts of this set, one after the other.
    pub fn repeated(&self, rounds: usize) -> Self {
        let mut out = Self::new(&[0], self.limit);
        let mut power = self.clone();
        let mut left = rounds;
        while left > 0 {
            if left % 2 == 1 {
                out = out.then(&power);
            }
            left /= 2;
            if left > 0 {
                power = power.then(&power);
            }
        }
        out
    }

    /// This set and the length 0.
    #[must_use]
    pub fn or_empty(self) -> Self {
        let empty = Self::new(&[0], self.limit);
        self.or(&empty)
    }
}

impl RegexNode {
    /// Length in characters of the shortest match (saturating).
    pub fn min_len(&self) -> usize {
        match self {
            RegexNode::Literal(_) | RegexNode::Any | RegexNode::Class(_) => 1,
            RegexNode::Concat(items) => items
                .iter()
                .fold(0, |sum: usize, n| sum.saturating_add(n.min_len())),
            RegexNode::Alternate(items) => items.iter().map(RegexNode::min_len).min().unwrap_or(0),
            RegexNode::Repeat { node, min, .. } => node.min_len().saturating_mul(*min as usize),
        }
    }

    /// Length in characters of the longest match (saturating).
    pub fn max_len(&self) -> usize {
        match self {
            RegexNode::Literal(_) | RegexNode::Any | RegexNode::Class(_) => 1,
            RegexNode::Concat(items) => items
                .iter()
                .fold(0, |sum: usize, n| sum.saturating_add(n.max_len())),
            RegexNode::Alternate(items) => items.iter().map(RegexNode::max_len).max().unwrap_or(0),
            RegexNode::Repeat { node, max, .. } => {
                let max = max.map_or(usize::MAX, |m| m as usize);
                node.max_len().saturating_mul(max)
            }
        }
    }

    /// The lengths of all matches of at most `limit` characters.
    pub fn lengths(&self, limit: usize) -> LengthSet {
        let only = |len| LengthSet::new(&[len], limit);
        match self {
            RegexNode::Literal(_) | RegexNode::Any | RegexNode::Class(_) => only(1),
            RegexNode::Concat(items) => items
                .iter()
                .fold(only(0), |set, item| set.then(&item.lengths(limit))),
            RegexNode::Alternate(items) => {
                items.iter().fold(LengthSet::new(&[], limit), |set, item| {
                    set.or(&item.lengths(limit))
                })
            }
            RegexNode::Repeat { node, min, max } => {
                let once = node.lengths(limit);
                let optional = max.map_or(limit, |max| (max - min) as usize);
                let required = once.repeated(*min as usize);
                required.then(&once.or_empty().repeated(optional))
            }
        }
    }

    /// Whether some match has no characters other than `allowed`.
    pub fn can_consist_of(&self, allowed: &BTreeSet<char>) -> bool {
        match self {
            RegexNode::Literal(l) => allowed.contains(l),
            RegexNode::Any => !allowed.is_empty(),
            RegexNode::Class(class) if class.negated => allowed.iter().any(|&c| class.contains(c)),
            RegexNode::Class(class) => {
                let mut ranges = class.ranges.iter();
                ranges.any(|&(lo, hi)| allowed.range(lo..=hi).next().is_some())
            }
            RegexNode::Concat(items) => items.iter().all(|item| item.can_consist_of(allowed)),
            RegexNode::Alternate(items) => items.iter().any(|item| item.can_consist_of(allowed)),
            RegexNode::Repeat { node, min, .. } => *min == 0 || node.can_consist_of(allowed),
        }
    }

    /// Whether some match has `lo` to `hi` characters. Beyond `MAX_CHECKED_LEN` this only
    /// compares with the shortest and the longest match.
    pub fn has_length_in(&self, lo: usize, hi: usize) -> bool {
        if lo > hi || self.min_len() > hi || self.max_len() < lo {
            return false;
        }
        if hi > MAX_CHECKED_LEN {
            return true;
        }
        let lengths = self.lengths(hi);
        (lo..=hi).any(|len| lengths.contains(len))
    }

    /// Report whether the whole of `text` matches.
    pub fn matches(&self, text: &str) -> bool {
        self.matches_within(text, &Cell::new(usize::MAX)) == Some(true)
    }

    /// As [`RegexNode::matches`], or `None` when `steps` run out.
    pub fn matches_within(&self, text: &str, steps: &Cell<usize>) -> Option<bool> {
        let chars: Vec<char> = text.chars().collect();
        let ends = self.ends_from(&chars, &BTreeSet::from([0]), steps)?;
        Some(ends.contains(&chars.len()))
    }

    /// Every position at which a match starting at one of `starts` can end.
    fn ends_from(
        &self,
        text: &[char],
        starts: &BTreeSet<usize>,
        steps: &Cell<usize>,
    ) -> Option<BTreeSet<usize>> {
        if !take(steps, starts.len() + 1) {
            return None;
        }
        let one = |accepts: &dyn Fn(char) -> bool| -> BTreeSet<usize> {
            starts
                .iter()
                .filter(|&&i| text.get(i).is_some_and(|&c| accepts(c)))
                .map(|&i| i + 1)
                .collect()
        };
        Some(match self {
            RegexNode::Literal(l) => one(&|c| c == *l),
            RegexNode::Any => one(&|c| c != '\n'),
            RegexNode::Class(class) => one(&|c| class.contains(c)),
            RegexNode::Concat(items) => items
                .iter()
                .try_fold(starts.clone(), |at, item| item.ends_from(text, &at, steps))?,
            RegexNode::Alternate(items) => {
                let mut ends = BTreeSet::new();
                for item in items {
                    ends.extend(item.ends_from(text, starts, steps)?);
                }
                ends
            }
            RegexNode::Repeat { node, min, max } => {
                let mut at = starts.clone();
                for _ in 0..*min {
                    let next = node.ends_from(text, &at, steps)?;
                    if next == at {
                        break;
                    }
                    at = next;
                }
                let mut reached = at.clone();
                let mut rounds = max.map(|m| m - min);
                while !at.is_empty() && rounds != Some(0) {
                    at = node
                        .ends_from(text, &at, steps)?
                        .difference(&reached)
                        .copied()
                        .collect();
                    reached.extend(&at);
                    rounds = rounds.map(|r| r - 1);
                }
                reached
            }
        })
    }
}

/// The words that `{word}` and, in capitals, `{WORD}` stand for in a template.
pub const TEMPLATE_WORDS: &[&str] = &[
    "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india", "juliet",
    "kilo", "lima", "mike", "november", "oscar", "papa", "quebec", "romeo", "sierra", "tango",
    "uniform", "victor", "whiskey", "xray", "yankee", "zulu",
];

/// The texts that a `@pattern` template stands for, as a pattern. `known` gives the text of
/// `{uuid}`, `{seq}`, `{first}` and `{last}`; without it they are of any possible length.
pub fn template_regex(template: &str, mut known: impl FnMut(&str) -> Option<String>) -> RegexNode {
    let literal = |text: &str| RegexNode::Concat(text.chars().map(RegexNode::Literal).collect());
    let any = |min, max| RegexNode::Repeat {
        node: Box::new(RegexNode::Any),
        min,
        max,
    };
    let class = |ranges: &[(char, char)], n: usize| {
        let class = RegexNode::Class(CharClass::new(ranges.to_vec(), false));
        RegexNode::Concat(vec![class; n])
    };
    let mut items = Vec::new();
    let mut rest = template;
    while let Some((before, (name, after))) = rest
        .split_once('{')
        .and_then(|(before, tail)| Some((before, tail.split_once('}')?)))
    {
        items.push(literal(before));
        items.push(match name {
            "word" | "WORD" => RegexNode::Alternate(
                TEMPLATE_WORDS
                    .iter()
                    .map(|word| match name {
                        "word" => literal(word),
                        _ => literal(&word.to_uppercase()),
                    })
                    .collect(),
            ),
            "uuid" | "seq" | "first" | "last" => match (known(name), name) {
                (Some(text), _) => literal(&text),
                (None, "uuid") => any(36, Some(36)),
                (None, "seq") => any(1, Some(20)),
                (None, _) => any(1, None),
            },
            _ => match name.chars().next() {
                Some('A') => class(&[('A', 'Z')], name.len()),
                Some('a') => class(&[('a', 'z')], name.len()),
                Some('0') => class(&[('0', '9')], name.len()),
                Some('#') => class(&[('0', '9'), ('A', 'F')], name.len()),
                _ => literal(&format!("{{{name}}}")),
            },
        });
        rest = after;
    }
    items.push(literal(rest));
    RegexNode::Concat(items)
}

/// Parse `src`, rejecting everything outside the supported subset.
///
/// ```
/// use datjit_core::regex_subset::parse_regex;
///
/// let re = parse_regex(r"^[A-Z]{3}-\d{4}$").unwrap();
/// assert!(re.matches("ABC-0042"));
/// assert!(!re.matches("ABC-42"));
/// assert!(parse_regex("(?=lookahead)").is_err());
/// ```
pub fn parse_regex(src: &str) -> Result<RegexNode, DatjitError> {
    let mut parser = Parser {
        src,
        chars: src.chars().collect(),
        pos: 0,
    };
    let node = parser.alternation(0)?;
    if parser.pos < parser.chars.len() {
        return Err(parser.error("unmatched ')'"));
    }
    if node.min_len() > MAX_MIN_LEN {
        return Err(parser.error(&format!(
            "shortest match is longer than {MAX_MIN_LEN} characters"
        )));
    }
    Ok(node)
}

struct Parser<'a> {
    src: &'a str,
    chars: Vec<char>,
    pos: usize,
}

impl Parser<'_> {
    fn error(&self, message: &str) -> DatjitError {
        DatjitError::parse(
            "pattern",
            format!(
                "unsupported regular expression {:?} at character {}: {message}",
                self.src,
                self.pos + 1
            ),
        )
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn eat(&mut self, c: char) -> bool {
        let found = self.peek() == Some(c);
        self.pos += usize::from(found);
        found
    }

    fn alternation(&mut self, depth: usize) -> Result<RegexNode, DatjitError> {
        if depth > MAX_NESTING_DEPTH {
            return Err(self.error(&format!("groups nested deeper than {MAX_NESTING_DEPTH}")));
        }
        let mut branches = vec![self.sequence(depth)?];
        while self.eat('|') {
            branches.push(self.sequence(depth)?);
        }
        Ok(match branches.len() {
            1 => branches.remove(0),
            _ => RegexNode::Alternate(branches),
        })
    }

    fn sequence(&mut self, depth: usize) -> Result<RegexNode, DatjitError> {
        if depth == 0 {
            self.eat('^');
        }
        let mut items = Vec::new();
        while let Some(c) = self.peek() {
            if c == '|' || c == ')' {
                break;
            }
            if c == '$' && depth == 0 && matches!(self.chars.get(self.pos + 1), None | Some('|')) {
                self.pos += 1;
                break;
            }
            let atom = self.atom(depth)?;
            items.push(self.quantified(atom)?);
        }
        Ok(match items.len() {
            1 => items.remove(0),
            _ => RegexNode::Concat(items),
        })
    }

    fn atom(&mut self, depth: usize) -> Result<RegexNode, DatjitError> {
        let Some(c) = self.peek() else {
            return Err(self.error("unexpected end"));
        };
        match c {
            '^' | '$' => return Err(self.error("anchors are only allowed at the ends")),
            '?' | '*' | '+' => return Err(self.error("quantifier has nothing to repeat")),
            '{' | '}' => {
                return Err(self.error(
                    "not a quantifier or a template placeholder (escape it for a literal brace)",
                ))
            }
            _ => {}
        }
        self.pos += 1;
        match c {
            '.' => Ok(RegexNode::Any),
            '[' => self.class().map(RegexNode::Class),
            '(' => {
                if self.eat('?') && !self.eat(':') {
                    return Err(self.error("only (...) and (?:...) groups are supported"));
                }
                let inner = self.alternation(depth + 1)?;
                if !self.eat(')') {
                    return Err(self.error("unclosed group"));
                }
                Ok(inner)
            }
            '\\' => Ok(match self.escape()? {
                Escape::Char(c) => RegexNode::Literal(c),
                Escape::Set(ranges) => RegexNode::Class(CharClass::new(ranges, false)),
            }),
            _ => Ok(RegexNode::Literal(c)),
        }
    }

    fn quantified(&mut self, node: RegexNode) -> Result<RegexNode, DatjitError> {
        let (min, max) = match self.peek() {
            Some('?') => (0, Some(1)),
            Some('*') => (0, None),
            Some('+') => (1, None),
            Some('{') => self.bounds()?,
            _ => return Ok(node),
        };
        self.pos += 1;
        if matches!(self.peek(), Some('?' | '*' | '+' | '{')) {
            return Err(self.error("a quantifier cannot follow another quantifier"));
        }
        Ok(RegexNode::Repeat {
            node: Box::new(node),
            min,
            max,
        })
    }

    /// Read `{n}`, `{n,}` or `{n,m}`, leaving the position on the closing brace.
    fn bounds(&mut self) -> Result<(u32, Option<u32>), DatjitError> {
        self.pos += 1;
        let min = self.number()?;
        let max = if !self.eat(',') {
            Some(min)
        } else if self.peek() == Some('}') {
            None
        } else {
            Some(self.number()?)
        };
        if self.peek() != Some('}') {
            return Err(self.error("expected {n}, {n,} or {n,m}"));
        }
        if max == Some(0) {
            return Err(self.error(
                "repeats zero times (template placeholders cannot be mixed with regular-expression syntax)",
            ));
        }
        if max.is_some_and(|m| m < min) {
            return Err(self.error("repetition lower bound exceeds upper bound"));
        }
        Ok((min, max))
    }

    fn number(&mut self) -> Result<u32, DatjitError> {
        let start = self.pos;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.pos += 1;
        }
        let digits: String = self.chars[start..self.pos].iter().collect();
        match digits.parse::<u32>() {
            Ok(n) if n <= MAX_REPEAT => Ok(n),
            _ if digits.is_empty() => Err(self.error("expected {n}, {n,} or {n,m}")),
            _ => Err(self.error(&format!("repetition bound exceeds {MAX_REPEAT}"))),
        }
    }

    fn class(&mut self) -> Result<CharClass, DatjitError> {
        let negated = self.eat('^');
        let mut ranges = Vec::new();
        loop {
            let lo = match self.class_item()? {
                None if ranges.is_empty() => {
                    return Err(self.error("empty character class (escape a literal ']')"))
                }
                None => break,
                Some(Escape::Set(set)) => {
                    ranges.extend(set);
                    continue;
                }
                Some(Escape::Char(c)) => c,
            };
            let is_range =
                self.peek() == Some('-') && self.chars.get(self.pos + 1).is_some_and(|&c| c != ']');
            if !is_range {
                ranges.push((lo, lo));
                continue;
            }
            self.pos += 1;
            match self.class_item()? {
                Some(Escape::Char(hi)) if lo <= hi => ranges.push((lo, hi)),
                _ => return Err(self.error("invalid character range")),
            }
        }
        let class = CharClass::new(ranges, negated);
        if class.candidate_count() == 0 {
            return Err(self.error("character class excludes every printable character"));
        }
        Ok(class)
    }

    /// Next class member, or `None` after consuming the closing bracket.
    fn class_item(&mut self) -> Result<Option<Escape>, DatjitError> {
        let Some(c) = self.peek() else {
            return Err(self.error("unclosed character class"));
        };
        self.pos += 1;
        match c {
            ']' => Ok(None),
            '\\' => self.escape().map(Some),
            '[' => Err(self.error("escape a literal '[' inside a character class")),
            _ => Ok(Some(Escape::Char(c))),
        }
    }

    fn escape(&mut self) -> Result<Escape, DatjitError> {
        let Some(c) = self.peek() else {
            return Err(self.error("trailing backslash"));
        };
        let escape = match c {
            'd' => Escape::Set(vec![('0', '9')]),
            'w' => Escape::Set(vec![('0', '9'), ('A', 'Z'), ('_', '_'), ('a', 'z')]),
            's' => Escape::Set(vec![('\t', '\r'), (' ', ' ')]),
            c if c.is_ascii_punctuation() || c == ' ' => Escape::Char(c),
            _ => return Err(self.error("only \\d, \\w, \\s and escaped punctuation are supported")),
        };
        self.pos += 1;
        Ok(escape)
    }
}

enum Escape {
    Char(char),
    Set(Vec<(char, char)>),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(pattern: &str, text: &str) -> bool {
        parse_regex(pattern).unwrap().matches(text)
    }

    #[test]
    fn matches_whole_values() {
        for (pattern, yes, no) in [
            ("[A-Z]{3}-[0-9]{4}", "ABC-1234", "AB-1234"),
            (r"^\d{5}(-\d{4})?$", "12345-6789", "12345-"),
            ("^(foo|ba[rz])+$", "foobarbaz", "foobax"),
            ("^a$|^b$", "b", "ab"),
            ("[^a-z]+", "ABC9", "ABc"),
            (r"\w+\.\w{2,3}", "site.com", "site.info"),
            ("(?:ab){2,}", "ababab", "ab"),
            ("a.c", "a-c", "a\nc"),
            (r"[\d\-x]*", "1-x", "1_x"),
            ("(a*)*b", "aaab", "aaa"),
            ("[a-]", "-", "b"),
            ("é+", "éé", "e"),
            ("", "", "x"),
        ] {
            assert!(matches(pattern, yes), "{pattern} should match {yes:?}");
            assert!(!matches(pattern, no), "{pattern} should not match {no:?}");
        }
    }

    #[test]
    fn rejects_unsupported_syntax() {
        for pattern in [
            "(",
            ")",
            "(a",
            "a)",
            "[a",
            "[]",
            "[z-a]",
            "*a",
            "a**",
            "a+?",
            "a{2",
            "a{3,1}",
            "a{,3}",
            "a{1001}",
            "a{3}-{0000}",
            "a{3}{0}",
            "{first}.{last}",
            "{",
            "}",
            r"\b",
            r"\1",
            r"\p{L}",
            "\\",
            "(?=a)",
            "(?i)a",
            "a^b",
            "a$b",
            "(^a)",
            "[[:alpha:]]",
            r"[^ -~]",
            "((a{1000}){1000})",
        ] {
            assert!(
                parse_regex(pattern).is_err(),
                "{pattern:?} should be rejected"
            );
        }
        assert!(parse_regex(&"(".repeat(100_000)).is_err());
    }

    #[test]
    fn class_candidates_prefer_printable_ascii() {
        let class = |src: &str| match parse_regex(src).unwrap() {
            RegexNode::Class(class) => class,
            other => panic!("expected a class, got {other:?}"),
        };
        let candidates = |class: &CharClass| -> Vec<char> {
            let count = class.candidate_count();
            assert_eq!(class.candidate(count), None);
            (0..count).filter_map(|i| class.candidate(i)).collect()
        };
        assert_eq!(candidates(&class(r"\s")), vec![' ']);
        assert_eq!(class("[c-ea-dx]").ranges, vec![('a', 'e'), ('x', 'x')]);
        assert_eq!(candidates(&class("[é-ë]")), vec!['é', 'ê', 'ë']);

        // The list that indexes were drawn for before; the order decides seeded values.
        let listed = |class: &CharClass| -> Vec<char> {
            let printable: Vec<char> = (' '..='~').filter(|&c| class.contains(c)).collect();
            if !printable.is_empty() || class.negated {
                return printable;
            }
            class.ranges.iter().flat_map(|&(lo, hi)| lo..=hi).collect()
        };
        for source in [
            r"\d",
            r"\w",
            r"\s",
            "[a-cx-z5]",
            "[^!-~]",
            "[^0-9]",
            "[^ -.a-z]",
            r"[^\wé-ü]",
            r"[^\s~]",
            "[^é]",
            "[\u{1}-!é]",
            "[z-é]",
            "[é-ëö]",
            "[\u{D7FF}\u{E000}]",
            "[\u{D7F0}-\u{E010}]",
            "[\u{D7FF}-\u{E000}\u{1F600}-\u{1F610}]",
            "[¡-\u{10FFFF}]",
        ] {
            let class = class(source);
            assert_eq!(candidates(&class), listed(&class), "{source}");
        }
        assert!(parse_regex("[^ -~]").is_err());
    }

    #[test]
    fn test_candidate_runs_list_the_candidates_in_order() {
        for src in [
            "[a-cx]",
            "[^a-z]",
            "[\u{D000}-\u{E100}é]",
            "[\u{400}-\u{4ff}]",
        ] {
            let RegexNode::Class(class) = parse_regex(src).unwrap() else {
                panic!("{src} is no class");
            };
            let listed: Vec<char> = class
                .candidate_runs()
                .flat_map(|(first, len)| (first as u32..).take(len))
                .filter_map(char::from_u32)
                .collect();
            let count = class.candidate_count();
            let expected: Vec<char> = (0..count).filter_map(|i| class.candidate(i)).collect();
            assert_eq!(listed.len(), count);
            assert_eq!(listed, expected, "{src}");
        }
    }
}
