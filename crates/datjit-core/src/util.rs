//! Small pure-domain parsing and string utility helpers shared across crates.

use std::cell::Cell;

use crate::error::DatjitError;

/// Deepest nesting accepted by the type, expression and pattern parsers, so that
/// hostile schemas cannot overflow the stack.
pub const MAX_NESTING_DEPTH: usize = 128;

/// Strip matching surrounding single or double quotes after trimming whitespace
/// (e.g. `"\"ES\""` -> `"ES"`, `"'FR'"` -> `"FR"`).
///
/// Single-character quote strings (`"\""`, `"'"`) are returned unchanged.
pub fn strip_quotes(s: &str) -> &str {
    let s = s.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

/// Read a decorator argument: a quoted string loses its quotes and has `\"`, `\'`, `\\`,
/// `\n`, `\t` and `\r` resolved (other escapes are kept verbatim); bare text is only trimmed.
pub fn unquote(s: &str) -> String {
    let inner = strip_quotes(s);
    if inner.len() == s.trim().len() || !inner.contains('\\') {
        return inner.to_string();
    }
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some(quoted @ ('"' | '\'' | '\\')) => out.push(quoted),
            Some(other) => out.extend(['\\', other]),
            None => out.push('\\'),
        }
    }
    out
}

/// Parse a seed string accepting either unsigned `u64` or signed `i64`
/// (bit-cast via `i as u64` for consistent negative seed support across YAML, CLI,
/// REPL, and MCP). Rejects empty or non-integer inputs.
pub fn parse_seed_str(s: &str) -> Result<u64, DatjitError> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(DatjitError::validation(format!(
            "invalid seed {s:?}: expected integer"
        )));
    }
    if let Ok(u) = trimmed.parse::<u64>() {
        return Ok(u);
    }
    if let Ok(i) = trimmed.parse::<i64>() {
        return Ok(i as u64);
    }
    Err(DatjitError::validation(format!(
        "invalid seed {s:?}: expected integer"
    )))
}

/// Take `n` from `left`, which becomes 0 if there is less; false in that case.
pub(crate) fn take(left: &Cell<usize>, n: usize) -> bool {
    let rest = left.get().checked_sub(n);
    left.set(rest.unwrap_or(0));
    rest.is_some()
}

/// Join names for a message, showing only the first few of a long list and only the start of
/// a long name.
pub(crate) fn join_some<I>(names: I) -> String
where
    I: IntoIterator<Item: AsRef<str>, IntoIter: ExactSizeIterator>,
{
    const SHOWN: usize = 10;
    const NAME_CHARS: usize = 100;
    let names = names.into_iter();
    let more = names.len().saturating_sub(SHOWN);
    let mut text = String::new();
    for name in names.take(SHOWN) {
        if !text.is_empty() {
            text.push_str(", ");
        }
        let name = name.as_ref();
        match name.char_indices().nth(NAME_CHARS) {
            Some((end, _)) => text.extend([&name[..end], "..."]),
            None => text.push_str(name),
        }
    }
    if more > 0 {
        text.push_str(&format!(" and {more} more"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_quotes() {
        assert_eq!(strip_quotes("\""), "\"");
        assert_eq!(strip_quotes("'"), "'");
        assert_eq!(strip_quotes("\"\""), "");
        assert_eq!(strip_quotes("''"), "");
        assert_eq!(strip_quotes("\"ES\""), "ES");
        assert_eq!(strip_quotes("  'FR'  "), "FR");
        assert_eq!(strip_quotes("DE"), "DE");
        assert_eq!(strip_quotes("\"mixed'"), "\"mixed'");
    }

    #[test]
    fn test_unquote() {
        assert_eq!(unquote(r#""say \"hi\"""#), r#"say "hi""#);
        assert_eq!(unquote(r"'it\'s \\ \d\n'"), "it's \\ \\d\n");
        assert_eq!(unquote(r"  bare\n "), r"bare\n");
        assert_eq!(unquote("\"\""), "");
    }

    #[test]
    fn test_parse_seed_str() {
        assert_eq!(parse_seed_str("0").unwrap(), 0);
        assert_eq!(parse_seed_str("42").unwrap(), 42);
        assert_eq!(parse_seed_str(" 12345 ").unwrap(), 12345);
        assert_eq!(parse_seed_str(&u64::MAX.to_string()).unwrap(), u64::MAX);
        assert_eq!(parse_seed_str("-1").unwrap(), (-1_i64) as u64);
        assert_eq!(parse_seed_str("-42").unwrap(), (-42_i64) as u64);
        assert_eq!(
            parse_seed_str(&i64::MIN.to_string()).unwrap(),
            i64::MIN as u64
        );

        assert!(parse_seed_str("").is_err());
        assert!(parse_seed_str("   ").is_err());
        assert!(parse_seed_str("abc").is_err());
        assert!(parse_seed_str("3.14").is_err());
        assert!(parse_seed_str("999999999999999999999999999999").is_err());
    }
}
