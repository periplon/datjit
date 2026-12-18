//! Pattern template expansion (`{AA}`, `{0000}`, `{uuid}`, `{seq}`, `{word}`, `{WORD}`, `{####}`).

use rand::Rng;

use crate::rng::random_uuid_v4;

const WORD_LIST: &[&str] = &[
    "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india", "juliet",
    "kilo", "lima", "mike", "november", "oscar", "papa", "quebec", "romeo", "sierra", "tango",
    "uniform", "victor", "whiskey", "xray", "yankee", "zulu",
];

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
            let w = WORD_LIST[rng.gen_range(0..WORD_LIST.len())];
            out.push_str(w);
        }
        "WORD" => {
            let w = WORD_LIST[rng.gen_range(0..WORD_LIST.len())];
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::SeededRng;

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
        assert!(WORD_LIST.contains(&w.as_str()));

        let w_up = expand_pattern("{WORD}", &mut r, &mut seq);
        assert!(WORD_LIST.contains(&w_up.to_lowercase().as_str()));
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
}
