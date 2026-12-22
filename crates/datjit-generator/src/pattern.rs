//! Pattern template expansion (`{AA}`, `{0000}`, `{uuid}`, `{seq}`, `{word}`, `{WORD}`, `{####}`)
//! and string generation from the `@pattern` regex subset.

use std::collections::BTreeMap;

use rand::Rng;

use datjit_core::regex_subset::{LengthSet, RegexNode, TEMPLATE_WORDS};

use crate::rng::random_uuid_v4;
use crate::work::Work;

/// Expand a pattern template, replacing placeholders like `{AA}`, `{0000}`, `{uuid}`, etc.
///
/// `seq_counter` is incremented each time `{seq}` is encountered.
/// Uses `rng` exclusively (including for `{uuid}`) so expansion is 100% deterministic.
pub fn expand_pattern(template: &str, rng: &mut impl Rng, seq_counter: &mut u64) -> String {
    let mut result = String::with_capacity(template.len() + 16);
    let mut rest = template;

    while !rest.is_empty() {
        if let Some(after_open) = rest.strip_prefix('{') {
            if let Some(close) = after_open.find('}') {
                let placeholder = &after_open[..close];
                expand_placeholder(placeholder, rng, seq_counter, &mut result);
                rest = &after_open[close + 1..];
            } else {
                // Unclosed brace: emit remaining literal verbatim.
                result.push_str(rest);
                break;
            }
        } else if let Some(next_open) = rest.find('{') {
            result.push_str(&rest[..next_open]);
            rest = &rest[next_open..];
        } else {
            result.push_str(rest);
            break;
        }
    }

    result
}

fn expand_placeholder(ph: &str, rng: &mut impl Rng, seq_counter: &mut u64, out: &mut String) {
    if ph.is_empty() {
        out.push_str("{}");
        return;
    }

    match ph {
        "uuid" => {
            out.push_str(&random_uuid_v4(rng).to_string());
        }
        "seq" => {
            *seq_counter += 1;
            out.push_str(&seq_counter.to_string());
        }
        "word" => {
            let w = TEMPLATE_WORDS[rng.gen_range(0..TEMPLATE_WORDS.len())];
            out.push_str(w);
        }
        "WORD" => {
            let w = TEMPLATE_WORDS[rng.gen_range(0..TEMPLATE_WORDS.len())];
            out.push_str(&w.to_uppercase());
        }
        _ => {
            if ph.bytes().all(|b| b == b'A') {
                for _ in 0..ph.len() {
                    out.push((b'A' + rng.gen_range(0u8..26)) as char);
                }
            } else if ph.bytes().all(|b| b == b'a') {
                for _ in 0..ph.len() {
                    out.push((b'a' + rng.gen_range(0u8..26)) as char);
                }
            } else if ph.bytes().all(|b| b == b'0') {
                // Generate each digit individually so arbitrarily long `{000...}` never overflows.
                for _ in 0..ph.len() {
                    out.push((b'0' + rng.gen_range(0u8..10)) as char);
                }
            } else if ph.bytes().all(|b| b == b'#') {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                for _ in 0..ph.len() {
                    out.push(HEX[rng.gen_range(0..16)] as char);
                }
            } else {
                out.push('{');
                out.push_str(ph);
                out.push('}');
            }
        }
    }
}

/// Repetitions that `*`, `+` and `{n,}` may add to their minimum.
const MAX_UNBOUNDED_EXTRA: u32 = 8;

/// Default allowance of [`Pattern::generate`]: characters beyond the shortest match.
pub const MAX_REGEX_EXTRA_LEN: usize = 1_000;

/// A regex prepared for generating many texts.
#[derive(Debug)]
pub struct Pattern {
    pub regex: RegexNode,
    min_len: usize,
    node: Node,
}

/// [`RegexNode`] with the lengths and counts that a draw needs.
#[derive(Debug)]
enum Node {
    Literal(char),
    Any,
    /// The ranges to sample from, each after the number of characters in the earlier ones.
    Class {
        ranges: Vec<(usize, char)>,
        count: usize,
    },
    Concat(Vec<Node>),
    Alternate {
        /// Each with the characters that its shortest match has more than that of all.
        items: Vec<(usize, Node)>,
        longest: usize,
    },
    Repeat {
        node: Box<Node>,
        /// The shortest match of `node`.
        len: usize,
        min: u32,
        max: Option<u32>,
    },
}

impl Node {
    fn new(regex: &RegexNode) -> Self {
        match regex {
            RegexNode::Literal(c) => Self::Literal(*c),
            RegexNode::Any => Self::Any,
            RegexNode::Class(class) => {
                let mut count = 0;
                let mut ranges = Vec::new();
                for (first, len) in class.candidate_runs() {
                    ranges.push((count, first));
                    count += len;
                }
                Self::Class { ranges, count }
            }
            RegexNode::Concat(items) => Self::Concat(items.iter().map(Self::new).collect()),
            RegexNode::Alternate(items) => {
                let shortest = regex.min_len();
                let items: Vec<_> = items
                    .iter()
                    .map(|item| (item.min_len() - shortest, Self::new(item)))
                    .collect();
                let longest = items.iter().map(|(more, _)| *more).max().unwrap_or(0);
                Self::Alternate { items, longest }
            }
            RegexNode::Repeat { node, min, max } => Self::Repeat {
                len: node.min_len(),
                node: Box::new(Self::new(node)),
                min: *min,
                max: *max,
            },
        }
    }
}

impl Pattern {
    pub fn new(regex: RegexNode) -> Self {
        let node = Node::new(&regex);
        Self {
            min_len: regex.min_len(),
            regex,
            node,
        }
    }

    /// Characters in the shortest match.
    pub fn min_len(&self) -> usize {
        self.min_len
    }

    /// Generate a match that is at most `extra` characters longer than the shortest one.
    pub fn generate(&self, mut extra: usize, rng: &mut impl Rng, work: &Work) -> String {
        let mut out = String::new();
        append_match(&self.node, &mut extra, rng, work, &mut out);
        out
    }
}

fn append_match(node: &Node, extra: &mut usize, rng: &mut impl Rng, work: &Work, out: &mut String) {
    match node {
        Node::Literal(c) => out.push(*c),
        Node::Any => out.push(any_char(rng)),
        Node::Class { ranges, count } => {
            if *count > 0 {
                let drawn = rng.gen_range(0..*count);
                let (before, first) = ranges[ranges.partition_point(|(n, _)| *n <= drawn) - 1];
                let code = u32::try_from(drawn - before).map(|offset| first as u32 + offset);
                out.extend(code.ok().and_then(char::from_u32));
            }
        }
        Node::Concat(items) => {
            for item in items {
                append_match(item, extra, rng, work, out);
            }
        }
        Node::Alternate { items, longest } => {
            let chosen = if longest <= extra {
                (!items.is_empty()).then(|| &items[rng.gen_range(0..items.len())])
            } else {
                work.glance(items.len());
                let affordable: Vec<_> = items.iter().filter(|(more, _)| more <= extra).collect();
                (!affordable.is_empty()).then(|| affordable[rng.gen_range(0..affordable.len())])
            };
            if let Some((more, chosen)) = chosen {
                *extra -= more;
                append_match(chosen, extra, rng, work, out);
            }
        }
        Node::Repeat {
            node,
            len,
            min,
            max,
        } => {
            // A node that can match nothing needs no mandatory rounds. Every optional
            // round costs at least one character of allowance, which bounds the work of
            // nested repeats.
            let min = if *len == 0 { 0 } else { *min };
            let max = max.unwrap_or(min.saturating_add(MAX_UNBOUNDED_EXTRA));
            let affordable = u32::try_from(*extra / (*len).max(1)).unwrap_or(u32::MAX);
            let optional = max.saturating_sub(min).min(affordable);
            let optional = if optional > 0 {
                rng.gen_range(0..=optional)
            } else {
                0
            };
            *extra -= optional as usize * (*len).max(1);
            for _ in 0..min + optional {
                append_match(node, extra, rng, work, out);
            }
        }
    }
}

fn any_char(rng: &mut impl Rng) -> char {
    rng.gen_range(b' '..=b'~') as char
}

/// Lengths looked at for a match of a given length: the second only if the first finds none.
const EXACT_LENS: [usize; 2] = [1_000, 10_000];

/// Generate a match of `regex` with `lo` to `hi` characters, or `None` if it has none of at
/// most 10,000 characters.
pub fn generate_with_length(
    regex: &RegexNode,
    (lo, hi): (usize, usize),
    rng: &mut impl Rng,
    work: &Work,
) -> Option<String> {
    let fitting = EXACT_LENS
        .into_iter()
        .filter(|&limit| limit >= lo)
        .map(|limit| -> Vec<usize> {
            let lengths = lengths_of(regex, limit.min(hi), work);
            lengths.iter().filter(|&len| len >= lo).collect()
        })
        .find(|fitting| !fitting.is_empty())?;
    let len = pick(&fitting, rng)?;
    let mut out = String::new();
    append_exact(regex, len, rng, work, &mut out);
    Some(out)
}

/// [`RegexNode::lengths`], or none once there was too much work.
fn lengths_of(regex: &RegexNode, limit: usize, work: &Work) -> LengthSet {
    // Two sets of lengths are combined by going over one of them for each word of the other.
    let combined = 2 + limit * (limit / 64 + 1) / 32;
    if work.glance(combinations(regex).saturating_mul(combined)) {
        regex.lengths(limit)
    } else {
        RegexNode::Alternate(Vec::new()).lengths(limit)
    }
}

/// About how many sets of lengths are combined to find those of `regex`.
fn combinations(regex: &RegexNode) -> usize {
    match regex {
        RegexNode::Literal(_) | RegexNode::Any | RegexNode::Class(_) => 1,
        RegexNode::Concat(items) | RegexNode::Alternate(items) => {
            1 + items.iter().map(combinations).sum::<usize>()
        }
        RegexNode::Repeat { node, .. } => 16 + combinations(node),
    }
}

fn pick(lengths: &[usize], rng: &mut impl Rng) -> Option<usize> {
    (!lengths.is_empty()).then(|| lengths[rng.gen_range(0..lengths.len())])
}

/// Length of the first part when `len` characters are split between two parts.
fn split(len: usize, first: &LengthSet, second: &LengthSet, rng: &mut impl Rng) -> usize {
    let ways: Vec<usize> = first
        .iter()
        .take_while(|&l| l <= len)
        .filter(|&l| second.contains(len - l))
        .collect();
    pick(&ways, rng).unwrap_or(0)
}

/// Append a match of exactly `len` characters, which must be one of `node.lengths(len)`.
fn append_exact(node: &RegexNode, len: usize, rng: &mut impl Rng, work: &Work, out: &mut String) {
    if len == 0 {
        return;
    }
    match node {
        RegexNode::Literal(c) => out.push(*c),
        RegexNode::Any => out.push(any_char(rng)),
        RegexNode::Class(class) => {
            work.glance(class.ranges.len());
            let count = class.candidate_count();
            if count > 0 {
                out.extend(class.candidate(rng.gen_range(0..count)));
            }
        }
        RegexNode::Concat(items) => {
            // `after[i]` holds the lengths of everything behind item `i`.
            let mut after = vec![RegexNode::Concat(Vec::new()).lengths(len)];
            for item in items.iter().skip(1).rev() {
                let next = lengths_of(item, len, work).then(&after[after.len() - 1]);
                after.push(next);
            }
            let mut left = len;
            for (item, after) in items.iter().zip(after.iter().rev()) {
                let part = split(left, &lengths_of(item, left, work), after, rng);
                append_exact(item, part, rng, work, out);
                left -= part;
            }
        }
        RegexNode::Alternate(items) => {
            let fitting: Vec<&RegexNode> = items
                .iter()
                .filter(|item| lengths_of(item, len, work).contains(len))
                .collect();
            if !fitting.is_empty() {
                append_exact(
                    fitting[rng.gen_range(0..fitting.len())],
                    len,
                    rng,
                    work,
                    out,
                );
            }
        }
        RegexNode::Repeat { node, min, max } => {
            let once = lengths_of(node, len, work);
            let or_none = once.clone().or_empty();
            let required = *min as usize;
            let optional = max.map_or(len, |max| (max - min) as usize);
            // The rounds are combined in halves, as `lengths` does.
            let (mut first, mut second) = (BTreeMap::new(), BTreeMap::new());
            add_rounds(&once, required, &mut first);
            add_rounds(&or_none, optional, &mut second);
            let part = split(len, &first[&required], &second[&optional], rng);
            append_rounds(node, &first, required, part, rng, work, out);
            append_rounds(node, &second, optional, len - part, rng, work, out);
        }
    }
}

/// Put the lengths of `rounds` texts of `once`, and of each half that
/// [`append_rounds`] splits them into, in `sets`.
fn add_rounds(once: &LengthSet, rounds: usize, sets: &mut BTreeMap<usize, LengthSet>) {
    if sets.contains_key(&rounds) {
        return;
    }
    let set = if rounds < 2 {
        once.repeated(rounds)
    } else {
        let half = rounds / 2;
        add_rounds(once, half, sets);
        add_rounds(once, rounds - half, sets);
        sets[&half].then(&sets[&(rounds - half)])
    };
    sets.insert(rounds, set);
}

/// Append `rounds` matches of `node`, of `len` characters in all. `sets` holds the possible
/// lengths by number of rounds.
fn append_rounds(
    node: &RegexNode,
    sets: &BTreeMap<usize, LengthSet>,
    rounds: usize,
    len: usize,
    rng: &mut impl Rng,
    work: &Work,
    out: &mut String,
) {
    if len == 0 || rounds == 0 {
        return;
    }
    if rounds == 1 {
        return append_exact(node, len, rng, work, out);
    }
    let half = rounds / 2;
    let part = split(len, &sets[&half], &sets[&(rounds - half)], rng);
    append_rounds(node, sets, half, part, rng, work, out);
    append_rounds(node, sets, rounds - half, len - part, rng, work, out);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::SeededRng;
    use datjit_core::regex_subset::{parse_regex, template_regex};

    fn rng() -> SeededRng {
        SeededRng::new(42)
    }

    #[test]
    fn test_single_uppercase() {
        let mut r = rng();
        let mut seq = 0u64;
        let result = expand_pattern("{A}", &mut r, &mut seq);
        assert_eq!(result.len(), 1);
        assert!(result.chars().next().unwrap().is_ascii_uppercase());
    }

    #[test]
    fn test_multiple_uppercase() {
        let mut r = rng();
        let mut seq = 0u64;
        let result = expand_pattern("{AAA}", &mut r, &mut seq);
        assert_eq!(result.len(), 3);
        assert!(result.chars().all(|c| c.is_ascii_uppercase()));
    }

    #[test]
    fn test_single_lowercase() {
        let mut r = rng();
        let mut seq = 0u64;
        let result = expand_pattern("{a}", &mut r, &mut seq);
        assert_eq!(result.len(), 1);
        assert!(result.chars().next().unwrap().is_ascii_lowercase());
    }

    #[test]
    fn test_multiple_lowercase() {
        let mut r = rng();
        let mut seq = 0u64;
        let result = expand_pattern("{aaa}", &mut r, &mut seq);
        assert_eq!(result.len(), 3);
        assert!(result.chars().all(|c| c.is_ascii_lowercase()));
    }

    #[test]
    fn test_zero_padded_digits_and_long_digits() {
        let mut r = rng();
        let mut seq = 0u64;
        let result = expand_pattern("{0000}", &mut r, &mut seq);
        assert_eq!(result.len(), 4);
        assert!(result.chars().all(|c| c.is_ascii_digit()));

        // Must not overflow on >19 zeros
        let long = expand_pattern("{000000000000000000000000}", &mut r, &mut seq);
        assert_eq!(long.len(), 24);
        assert!(long.chars().all(|c| c.is_ascii_digit()));
    }

    #[test]
    fn test_hex_digits() {
        let mut r = rng();
        let mut seq = 0u64;
        let result = expand_pattern("{####}", &mut r, &mut seq);
        assert_eq!(result.len(), 4);
        assert!(result
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase()));
    }

    #[test]
    fn test_word_and_uppercase_word() {
        let mut r = rng();
        let mut seq = 0u64;
        let w = expand_pattern("{word}", &mut r, &mut seq);
        assert!(TEMPLATE_WORDS.contains(&w.as_str()));

        let w_up = expand_pattern("{WORD}", &mut r, &mut seq);
        assert!(TEMPLATE_WORDS.contains(&w_up.to_lowercase().as_str()));
    }

    #[test]
    fn test_seeded_uuid_deterministic() {
        let mut r1 = rng();
        let mut r2 = rng();
        let mut seq1 = 0u64;
        let mut seq2 = 0u64;
        let u1 = expand_pattern("{uuid}", &mut r1, &mut seq1);
        let u2 = expand_pattern("{uuid}", &mut r2, &mut seq2);
        assert_eq!(u1, u2);
        assert_eq!(u1.len(), 36);
        assert!(u1.contains('-'));
    }

    #[test]
    fn test_empty_braces_literal_and_utf8_preserved() {
        let mut r = rng();
        let mut seq = 0u64;
        assert_eq!(expand_pattern("{}", &mut r, &mut seq), "{}");
        assert_eq!(
            expand_pattern("prefix-{}-suffix", &mut r, &mut seq),
            "prefix-{}-suffix"
        );
        let euro = expand_pattern("€-{000}", &mut r, &mut seq);
        assert!(euro.starts_with("€-"));
        assert_eq!(euro.chars().count(), 5);
    }

    #[test]
    fn test_seq_increments() {
        let mut r = rng();
        let mut seq = 0u64;
        assert_eq!(expand_pattern("{seq}", &mut r, &mut seq), "1");
        assert_eq!(expand_pattern("{seq}", &mut r, &mut seq), "2");
        assert_eq!(expand_pattern("{seq}", &mut r, &mut seq), "3");
    }

    #[test]
    fn test_combined_unknown_and_unclosed() {
        let mut r = rng();
        let mut seq = 0u64;
        let result = expand_pattern("SKU-{AA}-{0000}", &mut r, &mut seq);
        assert!(result.starts_with("SKU-"));
        assert_eq!(result.len(), 11);
        assert_eq!(expand_pattern("plain-text", &mut r, &mut seq), "plain-text");
        assert_eq!(expand_pattern("{unknown}", &mut r, &mut seq), "{unknown}");
        assert_eq!(expand_pattern("test{AA", &mut r, &mut seq), "test{AA");
    }

    #[test]
    fn test_regex_output_matches_and_is_bounded() {
        let work = Work::new(None);
        let mut r = rng();
        for source in [
            "PLAIN",
            "^[A-Z]{3}-[0-9]{4}$",
            r"\d{3}-\d{2}-\d{4}",
            "(foo|ba[rz]+|)x?",
            "[^a-z]{2,5}.*",
            "((a?){30}){30}",
            "((ab*)*c+)*",
            "(a|b{900}){3}",
        ] {
            let regex = parse_regex(source).unwrap();
            let pattern = Pattern::new(regex.clone());
            for extra in [0, 3, MAX_REGEX_EXTRA_LEN] {
                for _ in 0..20 {
                    let text = pattern.generate(extra, &mut r, &work);
                    assert!(regex.matches(&text), "{source}: {text:?}");
                    assert!(text.chars().count() <= regex.min_len() + extra);
                }
            }
        }
        // A million empty rounds are not walked one by one.
        let nested = Pattern::new(parse_regex("(((a?){1000}){1000}){1000}").unwrap());
        assert!(nested.generate(50, &mut r, &work).len() <= 50);
        let plain = Pattern::new(parse_regex("PLAIN").unwrap());
        assert_eq!(plain.generate(0, &mut r, &work), "PLAIN");
    }

    #[test]
    fn test_template_regex_describes_the_expansion() {
        let mut r = rng();
        let mut seq = 7u64;
        for template in [
            "SKU-{AA}{aaa}-{0000}{##}",
            "{word}_{WORD}",
            "{uuid}/{seq}",
            "plain",
        ] {
            for _ in 0..50 {
                let regex = template_regex(template, |_| None);
                let text = expand_pattern(template, &mut r, &mut seq);
                assert!(regex.matches(&text), "{template}: {text}");
                assert!(regex.lengths(100).contains(text.chars().count()));
            }
        }
    }

    #[test]
    fn test_matches_of_every_possible_length() {
        let work = Work::new(None);
        let mut r = rng();
        for source in [
            "((ab){2,3}|c{5})*x?",
            "(a|bcd){2,4}",
            "((a?){3}b){2}",
            "(foo|ba[rz]+|)x?",
        ] {
            let regex = parse_regex(source).unwrap();
            let pattern = Pattern::new(regex.clone());
            let lengths = regex.lengths(40);
            for len in 0..=40 {
                let text = generate_with_length(&regex, (len, len), &mut r, &work);
                assert_eq!(text.is_some(), lengths.contains(len), "{source} {len}");
                if let Some(text) = text {
                    assert_eq!(text.chars().count(), len);
                    assert!(regex.matches(&text), "{source}: {text}");
                }
            }
            for _ in 0..200 {
                let text = pattern.generate(20, &mut r, &work);
                assert!(lengths.contains(text.chars().count()), "{source}: {text}");
            }
        }
    }
}
