//! Small pure-domain parsing and string utility helpers shared across crates.

use crate::error::DatjitError;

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
