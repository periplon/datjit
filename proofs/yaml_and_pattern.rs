//! Formal verification of YAML plain-scalar quoting safety, YAML backslash-escape
//! round-trip bijection, and pattern template expansion (`expand_pattern`).
//!
//! Models `crates/datjit-output/src/yaml_writer.rs` (`yaml_needs_quoting`,
//! `quote_yaml_string`) and `crates/datjit-generator/src/pattern.rs` (`expand_pattern`,
//! `expand_placeholder`).
//!
//! Proven properties:
//! 1. **YAML plain-scalar safety soundness (ASCII-byte conservative model)**:
//!    `!yaml_needs_quoting_bytes(s)` guarantees `s` is non-empty, has no leading/trailing
//!    ASCII whitespace, does not start with any YAML indicator, digit, `+`, `.`, `=` or `<`
//!    (so YAML 1.1 numbers, dates, `=` and `<<` are never plain), is not a YAML
//!    1.1/1.2 boolean/null/special/float keyword (including `inf`, `infinity`, `nan`,
//!    making it a sound conservative superset of `s.parse::<f64>().is_ok()` on all ASCII
//!    inputs), and contains zero interior forbidden syntax bytes or ASCII control bytes.
//!    *(Unicode `\u{2028}`/`\u{2029}` are handled at `char` level in `yaml_writer.rs`.)*
//! 2. **YAML backslash-escape round-trip bijection**:
//!    - `quote_yaml_string(s)` ALWAYS starts and ends with `b'"'`, has ZERO unescaped
//!      interior `b'"'`, and contains ZERO raw ASCII control/newline bytes anywhere.
//!    - Lossless bijection: `unquote_yaml_spec(quote_yaml_spec(s)) == Some(s)` AND
//!      `unquote_yaml_spec(q) == Some(s) ==> quote_yaml_spec(s) =~= q` (with executable
//!      `quote_yaml_string` / `unquote_yaml_string` verified against the specs).
//! 3. **`expand_pattern` strict termination, `{}` preservation, placeholder alphabet & `{seq}` accounting**:
//!    - Strict termination (`decreases template@.len() - pos`) on arbitrary byte templates.
//!    - Non-vacuous `{}` literal preservation (`b"{}"` and any template with only literals
//!      and `{}` emit `template` verbatim with **0 draws** and **0 seq changes**).
//!    - Placeholder alphabet, length, and exact RNG draw soundness for `{AA..}`, `{aa..}`,
//!      `{00..}`, `{##..}`, `{word}`, `{WORD}`, `{uuid}`, `{seq}`, `{}`, and unknown `{...}`.
//!    - Exact `{seq}` counter accounting: `*final(seq) == *old(seq) + count_seq(template)`.

use vstd::prelude::*;

verus! {

// ---------------------------------------------------------------------------
// Part 1: YAML plain-scalar safety & backslash-escape round-trip bijection
// ---------------------------------------------------------------------------

pub open spec fn is_ascii_control(b: u8) -> bool {
    b < 0x20u8 || b == 0x7Fu8
}

pub open spec fn is_ascii_ws(b: u8) -> bool {
    b == b' ' || b == b'\t' || b == b'\n' || b == b'\r' || b == 0x0Bu8 || b == 0x0Cu8
}

pub open spec fn is_ascii_digit(b: u8) -> bool {
    b'0' <= b && b <= b'9'
}

pub open spec fn is_lower_hex(b: u8) -> bool {
    (b'0' <= b && b <= b'9') || (b'a' <= b && b <= b'f')
}

pub open spec fn is_upper_hex(b: u8) -> bool {
    (b'0' <= b && b <= b'9') || (b'A' <= b && b <= b'F')
}

pub open spec fn to_ascii_lower_byte(b: u8) -> u8 {
    if b'A' <= b && b <= b'Z' { (b + 32u8) as u8 } else { b }
}

pub open spec fn seq_lower(s: Seq<u8>) -> Seq<u8> {
    Seq::new(s.len(), |i: int| to_ascii_lower_byte(s[i]))
}

/// Non-digit leading characters that force quoting in `yaml_needs_quoting`.
pub open spec fn is_yaml_leading_indicator(b: u8) -> bool {
    b == b'!' || b == b'&' || b == b'*' || b == b'-' || b == b'?' || b == b':'
    || b == b'|' || b == b'>' || b == b'\'' || b == b'"' || b == b'%' || b == b'@'
    || b == b'`' || b == b'#' || b == b',' || b == b'[' || b == b']' || b == b'{'
    || b == b'}' || b == b'+' || b == b'.' || b == b'=' || b == b'<'
}

/// Characters that force quoting anywhere in `yaml_needs_quoting`.
pub open spec fn is_yaml_interior_forbidden(b: u8) -> bool {
    b == b':' || b == b'#' || b == b'\n' || b == b'\r' || b == b'\t'
    || b == b'[' || b == b']' || b == b'{' || b == b'}' || b == b','
    || is_ascii_control(b)
}

/// Case-insensitive YAML 1.1/1.2 boolean, null, special, and ASCII float keywords of
/// `yaml_needs_quoting`.
pub open spec fn is_yaml_keyword(s: Seq<u8>) -> bool {
    let lo = seq_lower(s);
    lo =~= seq![b't', b'r', b'u', b'e']
    || lo =~= seq![b'f', b'a', b'l', b's', b'e']
    || lo =~= seq![b'n', b'u', b'l', b'l']
    || lo =~= seq![b'~']
    || lo =~= seq![b'y', b'e', b's']
    || lo =~= seq![b'n', b'o']
    || lo =~= seq![b'o', b'n']
    || lo =~= seq![b'o', b'f', b'f']
    || lo =~= seq![b'y']
    || lo =~= seq![b'n']
    || lo =~= seq![b'.', b'i', b'n', b'f']
    || lo =~= seq![b'+', b'.', b'i', b'n', b'f']
    || lo =~= seq![b'-', b'.', b'i', b'n', b'f']
    || lo =~= seq![b'.', b'n', b'a', b'n']
    || lo =~= seq![b'i', b'n', b'f']
    || lo =~= seq![b'i', b'n', b'f', b'i', b'n', b'i', b't', b'y']
    || lo =~= seq![b'n', b'a', b'n']
    || lo =~= seq![b'-', b'-', b'-']
    || lo =~= seq![b'.', b'.', b'.']
}

/// Plain-scalar safety guarantee: safe to emit unquoted in YAML without coercion or syntax breakage.
pub open spec fn is_safe_yaml_plain_scalar(s: Seq<u8>) -> bool {
    s.len() > 0
    && !is_ascii_ws(s[0])
    && !is_ascii_ws(s[s.len() - 1])
    && !is_yaml_leading_indicator(s[0])
    && !is_ascii_digit(s[0])
    && !is_yaml_keyword(s)
    && forall|i: int| 0 <= i < s.len() ==>
        !is_yaml_interior_forbidden(s[i]) && !is_ascii_control(s[i])
}

fn lower_byte(b: u8) -> (out: u8)
    ensures
        out == to_ascii_lower_byte(b),
{
    if b'A' <= b && b <= b'Z' { b + 32 } else { b }
}

fn eq_lower_1(s: &Vec<u8>, c0: u8) -> (eq: bool)
    ensures
        eq <==> (seq_lower(s@) =~= seq![c0]),
{
    let res = s.len() == 1 && lower_byte(s[0]) == c0;
    proof {
        if res {
            assert(seq_lower(s@) =~= seq![c0]);
        } else if s@.len() == 1 {
            assert(seq_lower(s@)[0] == to_ascii_lower_byte(s@[0]));
            assert(seq![c0][0] == c0);
            assert(seq_lower(s@)[0] != seq![c0][0]);
        }
    }
    res
}

fn eq_lower_2(s: &Vec<u8>, c0: u8, c1: u8) -> (eq: bool)
    ensures
        eq <==> (seq_lower(s@) =~= seq![c0, c1]),
{
    s.len() == 2 && lower_byte(s[0]) == c0 && lower_byte(s[1]) == c1
}

fn eq_lower_3(s: &Vec<u8>, c0: u8, c1: u8, c2: u8) -> (eq: bool)
    ensures
        eq <==> (seq_lower(s@) =~= seq![c0, c1, c2]),
{
    s.len() == 3 && lower_byte(s[0]) == c0 && lower_byte(s[1]) == c1 && lower_byte(s[2]) == c2
}

fn eq_lower_4(s: &Vec<u8>, c0: u8, c1: u8, c2: u8, c3: u8) -> (eq: bool)
    ensures
        eq <==> (seq_lower(s@) =~= seq![c0, c1, c2, c3]),
{
    s.len() == 4
        && lower_byte(s[0]) == c0
        && lower_byte(s[1]) == c1
        && lower_byte(s[2]) == c2
        && lower_byte(s[3]) == c3
}

fn eq_lower_5(s: &Vec<u8>, c0: u8, c1: u8, c2: u8, c3: u8, c4: u8) -> (eq: bool)
    ensures
        eq <==> (seq_lower(s@) =~= seq![c0, c1, c2, c3, c4]),
{
    s.len() == 5
        && lower_byte(s[0]) == c0
        && lower_byte(s[1]) == c1
        && lower_byte(s[2]) == c2
        && lower_byte(s[3]) == c3
        && lower_byte(s[4]) == c4
}

fn eq_lower_8(
    s: &Vec<u8>,
    c0: u8,
    c1: u8,
    c2: u8,
    c3: u8,
    c4: u8,
    c5: u8,
    c6: u8,
    c7: u8,
) -> (eq: bool)
    ensures
        eq <==> (seq_lower(s@) =~= seq![c0, c1, c2, c3, c4, c5, c6, c7]),
{
    s.len() == 8
        && lower_byte(s[0]) == c0
        && lower_byte(s[1]) == c1
        && lower_byte(s[2]) == c2
        && lower_byte(s[3]) == c3
        && lower_byte(s[4]) == c4
        && lower_byte(s[5]) == c5
        && lower_byte(s[6]) == c6
        && lower_byte(s[7]) == c7
}

fn check_ascii_ws(b: u8) -> (ok: bool)
    ensures
        ok == is_ascii_ws(b),
{
    b == b' ' || b == b'\t' || b == b'\n' || b == b'\r' || b == 0x0B || b == 0x0C
}

fn check_yaml_leading_indicator(b: u8) -> (ok: bool)
    ensures
        ok == is_yaml_leading_indicator(b),
{
    b == b'!' || b == b'&' || b == b'*' || b == b'-' || b == b'?' || b == b':'
    || b == b'|' || b == b'>' || b == b'\'' || b == b'"' || b == b'%' || b == b'@'
    || b == b'`' || b == b'#' || b == b',' || b == b'[' || b == b']' || b == b'{'
    || b == b'}' || b == b'+' || b == b'.' || b == b'=' || b == b'<'
}

fn check_yaml_interior_forbidden(b: u8) -> (ok: bool)
    ensures
        ok == is_yaml_interior_forbidden(b),
{
    b == b':' || b == b'#' || b == b'\n' || b == b'\r' || b == b'\t'
    || b == b'[' || b == b']' || b == b'{' || b == b'}' || b == b','
    || b < 0x20 || b == 0x7F
}

/// Verified plain-scalar quoting predicate mirroring `yaml_writer.rs::yaml_needs_quoting`.
///
/// Proves exact biconditional soundness:
/// `!needs <==> is_safe_yaml_plain_scalar(s@)`!
pub fn yaml_needs_quoting_bytes(s: &Vec<u8>) -> (needs: bool)
    ensures
        !needs <==> is_safe_yaml_plain_scalar(s@),
{
    if s.len() == 0 {
        return true;
    }
    if check_ascii_ws(s[0]) || check_ascii_ws(s[s.len() - 1]) {
        return true;
    }
    if check_yaml_leading_indicator(s[0]) || (b'0' <= s[0] && s[0] <= b'9') {
        return true;
    }
    if eq_lower_4(s, b't', b'r', b'u', b'e')
        || eq_lower_5(s, b'f', b'a', b'l', b's', b'e')
        || eq_lower_4(s, b'n', b'u', b'l', b'l')
        || eq_lower_1(s, b'~')
        || eq_lower_3(s, b'y', b'e', b's')
        || eq_lower_2(s, b'n', b'o')
        || eq_lower_2(s, b'o', b'n')
        || eq_lower_3(s, b'o', b'f', b'f')
        || eq_lower_1(s, b'y')
        || eq_lower_1(s, b'n')
        || eq_lower_4(s, b'.', b'i', b'n', b'f')
        || eq_lower_5(s, b'+', b'.', b'i', b'n', b'f')
        || eq_lower_5(s, b'-', b'.', b'i', b'n', b'f')
        || eq_lower_4(s, b'.', b'n', b'a', b'n')
        || eq_lower_3(s, b'i', b'n', b'f')
        || eq_lower_8(s, b'i', b'n', b'f', b'i', b'n', b'i', b't', b'y')
        || eq_lower_3(s, b'n', b'a', b'n')
        || eq_lower_3(s, b'-', b'-', b'-')
        || eq_lower_3(s, b'.', b'.', b'.')
    {
        return true;
    }

    let mut i: usize = 0;
    while i < s.len()
        invariant
            0 <= i <= s@.len(),
            forall|k: int| 0 <= k < i ==> !is_yaml_interior_forbidden(s@[k]),
        decreases s@.len() - i,
    {
        if check_yaml_interior_forbidden(s[i]) {
            proof {
                assert(is_yaml_interior_forbidden(s@[i as int]));
            }
            return true;
        }
        i = i + 1;
    }

    false
}

// --- YAML double-quoted backslash escaping & exact round-trip bijection ---

/// Lowercase hex ASCII byte for nibble `0..16`.
pub open spec fn lower_hex_digit(n: u8) -> u8 {
    if n < 10u8 { (b'0' + n) as u8 } else { (b'a' + (n - 10u8)) as u8 }
}

/// Inverse nibble value for a lowercase hex ASCII byte.
pub open spec fn parse_lower_hex_digit(b: u8) -> Option<u8> {
    if b'0' <= b && b <= b'9' {
        Some((b - b'0') as u8)
    } else if b'a' <= b && b <= b'f' {
        Some((b - b'a' + 10u8) as u8)
    } else {
        None
    }
}

/// Whether `b` is an "other" ASCII control byte encoded via `\u00xx` (not `\n`, `\r`, `\t`, `\0`).
pub open spec fn is_other_control(b: u8) -> bool {
    is_ascii_control(b) && b != b'\n' && b != b'\r' && b != b'\t' && b != 0u8
}

/// Exact per-byte YAML double-quoted escape encoding (`yaml_writer.rs:292-305`).
pub open spec fn escape_yaml_byte_spec(b: u8) -> Seq<u8> {
    if b == b'\\' {
        seq![b'\\', b'\\']
    } else if b == b'"' {
        seq![b'\\', b'"']
    } else if b == b'\n' {
        seq![b'\\', b'n']
    } else if b == b'\r' {
        seq![b'\\', b'r']
    } else if b == b'\t' {
        seq![b'\\', b't']
    } else if b == 0u8 {
        seq![b'\\', b'0']
    } else if is_ascii_control(b) {
        seq![b'\\', b'u', b'0', b'0', lower_hex_digit((b / 16u8) as u8), lower_hex_digit((b % 16u8) as u8)]
    } else {
        seq![b]
    }
}

/// Full escaped YAML interior specification.
pub open spec fn escape_yaml_interior_spec(s: Seq<u8>) -> Seq<u8>
    decreases s.len(),
{
    if s.len() == 0 {
        Seq::empty()
    } else {
        escape_yaml_interior_spec(s.drop_last()) + escape_yaml_byte_spec(s.last())
    }
}

/// Full quoted YAML string specification: `"` + escaped_interior + `"`.
pub open spec fn quote_yaml_spec(s: Seq<u8>) -> Seq<u8> {
    seq![b'"'] + escape_yaml_interior_spec(s) + seq![b'"']
}

/// Inductive safety predicate for a YAML double-quoted interior:
/// - ZERO unescaped `b'"'` bytes,
/// - ZERO raw ASCII control bytes (including `\n`, `\r`, `\t`, `\0`),
/// - every `b'\\'` introduces a valid canonical escape sequence.
pub open spec fn is_valid_yaml_interior(interior: Seq<u8>) -> bool
    decreases interior.len(),
{
    if interior.len() == 0 {
        true
    } else if interior[0] == b'"' || is_ascii_control(interior[0]) {
        false
    } else if interior[0] == b'\\' {
        if interior.len() >= 2 && (
            interior[1] == b'\\'
            || interior[1] == b'"'
            || interior[1] == b'n'
            || interior[1] == b'r'
            || interior[1] == b't'
            || interior[1] == b'0'
        ) {
            is_valid_yaml_interior(interior.subrange(2, interior.len() as int))
        } else if interior.len() >= 6
            && interior[1] == b'u'
            && interior[2] == b'0'
            && interior[3] == b'0'
            && is_lower_hex(interior[4])
            && is_lower_hex(interior[5])
        {
            let hi = parse_lower_hex_digit(interior[4]).unwrap();
            let lo = parse_lower_hex_digit(interior[5]).unwrap();
            let b = (hi * 16u8 + lo) as u8;
            is_other_control(b)
            && is_valid_yaml_interior(interior.subrange(6, interior.len() as int))
        } else {
            false
        }
    } else {
        is_valid_yaml_interior(interior.subrange(1, interior.len() as int))
    }
}

/// Canonical YAML interior decoder specification (inverse of `escape_yaml_interior_spec`).
pub open spec fn unescape_yaml_interior_spec(interior: Seq<u8>) -> Option<Seq<u8>>
    decreases interior.len(),
{
    if interior.len() == 0 {
        Some(Seq::empty())
    } else if interior[0] == b'"' || is_ascii_control(interior[0]) {
        None
    } else if interior[0] == b'\\' {
        if interior.len() >= 2 && interior[1] == b'\\' {
            match unescape_yaml_interior_spec(interior.subrange(2, interior.len() as int)) {
                Some(rest) => Some(seq![b'\\'] + rest),
                None => None,
            }
        } else if interior.len() >= 2 && interior[1] == b'"' {
            match unescape_yaml_interior_spec(interior.subrange(2, interior.len() as int)) {
                Some(rest) => Some(seq![b'"'] + rest),
                None => None,
            }
        } else if interior.len() >= 2 && interior[1] == b'n' {
            match unescape_yaml_interior_spec(interior.subrange(2, interior.len() as int)) {
                Some(rest) => Some(seq![b'\n'] + rest),
                None => None,
            }
        } else if interior.len() >= 2 && interior[1] == b'r' {
            match unescape_yaml_interior_spec(interior.subrange(2, interior.len() as int)) {
                Some(rest) => Some(seq![b'\r'] + rest),
                None => None,
            }
        } else if interior.len() >= 2 && interior[1] == b't' {
            match unescape_yaml_interior_spec(interior.subrange(2, interior.len() as int)) {
                Some(rest) => Some(seq![b'\t'] + rest),
                None => None,
            }
        } else if interior.len() >= 2 && interior[1] == b'0' {
            match unescape_yaml_interior_spec(interior.subrange(2, interior.len() as int)) {
                Some(rest) => Some(seq![0u8] + rest),
                None => None,
            }
        } else if interior.len() >= 6
            && interior[1] == b'u'
            && interior[2] == b'0'
            && interior[3] == b'0'
            && is_lower_hex(interior[4])
            && is_lower_hex(interior[5])
        {
            let hi = parse_lower_hex_digit(interior[4]).unwrap();
            let lo = parse_lower_hex_digit(interior[5]).unwrap();
            let b = (hi * 16u8 + lo) as u8;
            if is_other_control(b) {
                match unescape_yaml_interior_spec(interior.subrange(6, interior.len() as int)) {
                    Some(rest) => Some(seq![b] + rest),
                    None => None,
                }
            } else {
                None
            }
        } else {
            None
        }
    } else {
        match unescape_yaml_interior_spec(interior.subrange(1, interior.len() as int)) {
            Some(rest) => Some(seq![interior[0]] + rest),
            None => None,
        }
    }
}

/// Full quoted YAML decoder specification.
pub open spec fn unquote_yaml_spec(q: Seq<u8>) -> Option<Seq<u8>> {
    if q.len() >= 2 && q[0] == b'"' && q[q.len() - 1] == b'"' {
        unescape_yaml_interior_spec(q.subrange(1, q.len() - 1))
    } else {
        None
    }
}

proof fn lemma_hex_nibble_roundtrip(n: u8)
    requires
        n < 16u8,
    ensures
        is_lower_hex(lower_hex_digit(n)),
        !is_ascii_control(lower_hex_digit(n)),
        parse_lower_hex_digit(lower_hex_digit(n)) == Some(n),
{
}

proof fn lemma_parse_hex_roundtrip(b: u8)
    requires
        is_lower_hex(b),
    ensures
        parse_lower_hex_digit(b).is_some(),
        parse_lower_hex_digit(b).unwrap() < 16u8,
        lower_hex_digit(parse_lower_hex_digit(b).unwrap()) == b,
{
}

proof fn lemma_escape_byte_no_control(b: u8)
    ensures
        escape_yaml_byte_spec(b).len() >= 1,
        escape_yaml_byte_spec(b).len() <= 6,
        forall|i: int| 0 <= i < escape_yaml_byte_spec(b).len() ==>
            !is_ascii_control(escape_yaml_byte_spec(b)[i]),
{
    if is_other_control(b) {
        lemma_hex_nibble_roundtrip((b / 16u8) as u8);
        lemma_hex_nibble_roundtrip((b % 16u8) as u8);
    }
}

proof fn lemma_escape_yaml_concat(a: Seq<u8>, b: Seq<u8>)
    ensures
        escape_yaml_interior_spec(a + b) =~= escape_yaml_interior_spec(a) + escape_yaml_interior_spec(b),
    decreases b.len(),
{
    if b.len() == 0 {
        assert(a + b =~= a);
    } else {
        let b_init = b.drop_last();
        assert((a + b).drop_last() =~= a + b_init);
        assert((a + b).last() == b.last());
        lemma_escape_yaml_concat(a, b_init);
    }
}

proof fn lemma_escape_yaml_head_decomp(s: Seq<u8>)
    requires
        s.len() > 0,
    ensures
        escape_yaml_interior_spec(s) =~=
            escape_yaml_byte_spec(s[0]) + escape_yaml_interior_spec(s.subrange(1, s.len() as int)),
{
    let head = seq![s[0]];
    let tail = s.subrange(1, s.len() as int);
    assert(s =~= head + tail);
    lemma_escape_yaml_concat(head, tail);
    assert(head.drop_last() =~= Seq::empty());
    assert(head.last() == s[0]);
    reveal_with_fuel(escape_yaml_interior_spec, 2);
    assert(escape_yaml_interior_spec(head) =~= escape_yaml_byte_spec(s[0]));
}

proof fn lemma_escape_yaml_no_control(s: Seq<u8>)
    ensures
        escape_yaml_interior_spec(s).len() <= 6 * s.len(),
        forall|i: int| 0 <= i < escape_yaml_interior_spec(s).len() ==>
            !is_ascii_control(escape_yaml_interior_spec(s)[i]),
    decreases s.len(),
{
    if s.len() > 0 {
        lemma_escape_yaml_no_control(s.drop_last());
        lemma_escape_byte_no_control(s.last());
    }
}

/// Forward bijection + injection freedom: `escape_yaml_interior_spec(s)` has ZERO unescaped
/// quotes, ZERO raw control bytes, and `unescape_yaml_interior_spec` recovers `Some(s)`.
pub proof fn lemma_yaml_escape_roundtrip(s: Seq<u8>)
    ensures
        is_valid_yaml_interior(escape_yaml_interior_spec(s)),
        unescape_yaml_interior_spec(escape_yaml_interior_spec(s)) == Some(s),
    decreases s.len(),
{
    if s.len() == 0 {
        assert(escape_yaml_interior_spec(s) =~= Seq::empty());
    } else {
        let b = s[0];
        let tail = s.subrange(1, s.len() as int);
        lemma_escape_yaml_head_decomp(s);
        lemma_yaml_escape_roundtrip(tail);
        let esc = escape_yaml_interior_spec(s);
        let esc_tail = escape_yaml_interior_spec(tail);
        assert(seq![b] + tail =~= s);
        if b == b'\\' || b == b'"' || b == b'\n' || b == b'\r' || b == b'\t' || b == 0u8 {
            assert(esc.subrange(2, esc.len() as int) =~= esc_tail);
        } else if is_ascii_control(b) {
            let hi = (b / 16u8) as u8;
            let lo = (b % 16u8) as u8;
            lemma_hex_nibble_roundtrip(hi);
            lemma_hex_nibble_roundtrip(lo);
            assert((hi * 16u8 + lo) as u8 == b);
            assert(esc.subrange(6, esc.len() as int) =~= esc_tail);
        } else {
            assert(esc.subrange(1, esc.len() as int) =~= esc_tail);
        }
    }
}

/// Inverse bijection: any byte sequence decoding via `unescape_yaml_interior_spec` to `Some(s)`
/// MUST be valid AND equal to `escape_yaml_interior_spec(s)`.
pub proof fn lemma_yaml_unescape_sound(interior: Seq<u8>, s: Seq<u8>)
    requires
        unescape_yaml_interior_spec(interior) == Some(s),
    ensures
        is_valid_yaml_interior(interior),
        escape_yaml_interior_spec(s) =~= interior,
    decreases interior.len(),
{
    if interior.len() == 0 {
        assert(s =~= Seq::empty());
    } else if interior[0] == b'\\' {
        if interior.len() >= 2 && (
            interior[1] == b'\\'
            || interior[1] == b'"'
            || interior[1] == b'n'
            || interior[1] == b'r'
            || interior[1] == b't'
            || interior[1] == b'0'
        ) {
            let rest_in = interior.subrange(2, interior.len() as int);
            let rest_out = unescape_yaml_interior_spec(rest_in).unwrap();
            lemma_yaml_unescape_sound(rest_in, rest_out);
            lemma_escape_yaml_head_decomp(s);
            assert(s.subrange(1, s.len() as int) =~= rest_out);
        } else {
            let rest_in = interior.subrange(6, interior.len() as int);
            let rest_out = unescape_yaml_interior_spec(rest_in).unwrap();
            lemma_yaml_unescape_sound(rest_in, rest_out);
            let hi = parse_lower_hex_digit(interior[4]).unwrap();
            let lo = parse_lower_hex_digit(interior[5]).unwrap();
            lemma_parse_hex_roundtrip(interior[4]);
            lemma_parse_hex_roundtrip(interior[5]);
            let b = (hi * 16u8 + lo) as u8;
            assert((b / 16u8) as u8 == hi);
            assert((b % 16u8) as u8 == lo);
            assert(escape_yaml_byte_spec(b) =~= interior.subrange(0, 6));
            lemma_escape_yaml_head_decomp(s);
            assert(s.subrange(1, s.len() as int) =~= rest_out);
        }
    } else {
        let rest_in = interior.subrange(1, interior.len() as int);
        let rest_out = unescape_yaml_interior_spec(rest_in).unwrap();
        lemma_yaml_unescape_sound(rest_in, rest_out);
        lemma_escape_yaml_head_decomp(s);
        assert(s.subrange(1, s.len() as int) =~= rest_out);
    }
}

/// Full YAML quote/unquote bijection theorem.
pub proof fn lemma_yaml_quote_unquote_bijection(s: Seq<u8>)
    ensures
        quote_yaml_spec(s).len() >= 2,
        quote_yaml_spec(s)[0] == b'"',
        quote_yaml_spec(s)[quote_yaml_spec(s).len() - 1] == b'"',
        is_valid_yaml_interior(quote_yaml_spec(s).subrange(1, quote_yaml_spec(s).len() - 1)),
        forall|i: int| 0 <= i < quote_yaml_spec(s).len() ==> !is_ascii_control(quote_yaml_spec(s)[i]),
        unquote_yaml_spec(quote_yaml_spec(s)) == Some(s),
{
    lemma_yaml_escape_roundtrip(s);
    lemma_escape_yaml_no_control(s);
    let q = quote_yaml_spec(s);
    assert(q.subrange(1, q.len() - 1) =~= escape_yaml_interior_spec(s));
}

fn hex_nibble_exec(n: u8) -> (b: u8)
    requires
        n < 16u8,
    ensures
        b == lower_hex_digit(n),
{
    if n < 10 { b'0' + n } else { b'a' + (n - 10) }
}

fn parse_hex_nibble_exec(b: u8) -> (res: Option<u8>)
    ensures
        res == parse_lower_hex_digit(b),
        res.is_some() <==> is_lower_hex(b),
{
    if b'0' <= b && b <= b'9' {
        Some(b - b'0')
    } else if b'a' <= b && b <= b'f' {
        Some(b - b'a' + 10)
    } else {
        None
    }
}

/// Executable YAML double-quote encoder mirroring `yaml_writer.rs::quote_yaml_string`.
///
/// Proves outer `"`, zero unescaped interior `"`, zero raw control/newline bytes, and
/// exact round-trip recovery `unquote_yaml_spec(out@) == Some(input@)`!
pub fn quote_yaml_string(input: &Vec<u8>) -> (out: Vec<u8>)
    requires
        2 + 6 * input@.len() <= usize::MAX,
    ensures
        out@ =~= quote_yaml_spec(input@),
        out@.len() >= 2,
        out@[0] == b'"',
        out@[out@.len() - 1] == b'"',
        is_valid_yaml_interior(out@.subrange(1, out@.len() - 1)),
        forall|i: int| 0 <= i < out@.len() ==> !is_ascii_control(out@[i]),
        unquote_yaml_spec(out@) == Some(input@),
{
    let mut out: Vec<u8> = Vec::new();
    out.push(b'"');
    let mut i: usize = 0;

    while i < input.len()
        invariant
            0 <= i <= input@.len(),
            2 + 6 * input@.len() <= usize::MAX,
            out@ =~= seq![b'"'] + escape_yaml_interior_spec(input@.subrange(0, i as int)),
        decreases input@.len() - i,
    {
        let b = input[i];
        proof {
            let sub_next = input@.subrange(0, (i + 1) as int);
            assert(sub_next.drop_last() =~= input@.subrange(0, i as int));
            assert(sub_next.last() == b);
        }
        if b == b'\\' {
            out.push(b'\\');
            out.push(b'\\');
        } else if b == b'"' {
            out.push(b'\\');
            out.push(b'"');
        } else if b == b'\n' {
            out.push(b'\\');
            out.push(b'n');
        } else if b == b'\r' {
            out.push(b'\\');
            out.push(b'r');
        } else if b == b'\t' {
            out.push(b'\\');
            out.push(b't');
        } else if b == 0 {
            out.push(b'\\');
            out.push(b'0');
        } else if b < 0x20 || b == 0x7F {
            out.push(b'\\');
            out.push(b'u');
            out.push(b'0');
            out.push(b'0');
            out.push(hex_nibble_exec(b / 16));
            out.push(hex_nibble_exec(b % 16));
        } else {
            out.push(b);
        }
        i = i + 1;
    }

    out.push(b'"');

    proof {
        assert(input@.subrange(0, input@.len() as int) =~= input@);
        lemma_yaml_quote_unquote_bijection(input@);
    }

    out
}

/// Executable YAML double-quote decoder proving full round-trip bijection with `quote_yaml_string`.
pub fn unquote_yaml_string(quoted: &Vec<u8>) -> (res: Option<Vec<u8>>)
    ensures
        match res {
            Some(decoded) => {
                unquote_yaml_spec(quoted@) == Some(decoded@)
                && quote_yaml_spec(decoded@) =~= quoted@
            },
            None => unquote_yaml_spec(quoted@).is_none(),
        },
{
    if quoted.len() < 2 || quoted[0] != b'"' || quoted[quoted.len() - 1] != b'"' {
        return None;
    }
    let end = quoted.len() - 1;
    let ghost interior = quoted@.subrange(1, end as int);
    let mut decoded: Vec<u8> = Vec::new();
    let mut i: usize = 1;

    while i < end
        invariant
            1 <= i <= end,
            end == quoted@.len() - 1,
            quoted@[0] == b'"',
            quoted@[end as int] == b'"',
            interior == quoted@.subrange(1, end as int),
            unescape_yaml_interior_spec(interior) ==
                match unescape_yaml_interior_spec(quoted@.subrange(i as int, end as int)) {
                    Some(tail) => Some(decoded@ + tail),
                    None => None,
                },
        decreases end - i,
    {
        let ghost rem = quoted@.subrange(i as int, end as int);
        let b = quoted[i];
        if b == b'"' || b < 0x20 || b == 0x7F {
            proof {
                assert(unescape_yaml_interior_spec(rem).is_none());
            }
            return None;
        }
        if b == b'\\' {
            if i + 1 >= end {
                proof {
                    assert(unescape_yaml_interior_spec(rem).is_none());
                }
                return None;
            }
            let esc = quoted[i + 1];
            if esc == b'\\' || esc == b'"' || esc == b'n' || esc == b'r' || esc == b't' || esc == b'0' {
                let ch: u8 = if esc == b'\\' {
                    b'\\'
                } else if esc == b'"' {
                    b'"'
                } else if esc == b'n' {
                    b'\n'
                } else if esc == b'r' {
                    b'\r'
                } else if esc == b't' {
                    b'\t'
                } else {
                    0
                };
                proof {
                    let rem2 = quoted@.subrange((i + 2) as int, end as int);
                    assert(rem.subrange(2, rem.len() as int) =~= rem2);
                    match unescape_yaml_interior_spec(rem2) {
                        Some(tail) => {
                            assert(decoded@ + (seq![ch] + tail) =~= decoded@.push(ch) + tail);
                        },
                        None => {},
                    }
                }
                decoded.push(ch);
                i = i + 2;
            } else if esc == b'u' && end - i >= 6 && quoted[i + 2] == b'0' && quoted[i + 3] == b'0' {
                let Some(hi) = parse_hex_nibble_exec(quoted[i + 4]) else {
                    proof { assert(unescape_yaml_interior_spec(rem).is_none()); }
                    return None;
                };
                let Some(lo) = parse_hex_nibble_exec(quoted[i + 5]) else {
                    proof { assert(unescape_yaml_interior_spec(rem).is_none()); }
                    return None;
                };
                let ch: u8 = hi * 16 + lo;
                if !((ch < 0x20 || ch == 0x7F) && ch != b'\n' && ch != b'\r' && ch != b'\t' && ch != 0) {
                    proof { assert(unescape_yaml_interior_spec(rem).is_none()); }
                    return None;
                }
                proof {
                    let rem6 = quoted@.subrange((i + 6) as int, end as int);
                    assert(rem.subrange(6, rem.len() as int) =~= rem6);
                    match unescape_yaml_interior_spec(rem6) {
                        Some(tail) => {
                            assert(decoded@ + (seq![ch] + tail) =~= decoded@.push(ch) + tail);
                        },
                        None => {},
                    }
                }
                decoded.push(ch);
                i = i + 6;
            } else {
                proof {
                    assert(unescape_yaml_interior_spec(rem).is_none());
                }
                return None;
            }
        } else {
            proof {
                let rem1 = quoted@.subrange((i + 1) as int, end as int);
                assert(rem.subrange(1, rem.len() as int) =~= rem1);
                match unescape_yaml_interior_spec(rem1) {
                    Some(tail) => {
                        assert(decoded@ + (seq![b] + tail) =~= decoded@.push(b) + tail);
                    },
                    None => {},
                }
            }
            decoded.push(b);
            i = i + 1;
        }
    }

    proof {
        let empty_rem = quoted@.subrange(end as int, end as int);
        assert(empty_rem =~= Seq::empty());
        assert(decoded@ + Seq::empty() =~= decoded@);
        assert(unquote_yaml_spec(quoted@) == Some(decoded@));
        lemma_yaml_unescape_sound(interior, decoded@);
        assert(quote_yaml_spec(decoded@) =~= quoted@);
    }

    Some(decoded)
}

// ---------------------------------------------------------------------------
// Part 2: `expand_pattern` termination, `{}` preservation, alphabet & `{seq}`
// ---------------------------------------------------------------------------

/// Find the smallest index `>= start` where `s[idx] == target`, or `None`.
pub open spec fn find_byte_spec(s: Seq<u8>, target: u8, start: int) -> Option<int>
    decreases s.len() - start,
{
    if start < 0 || start >= s.len() {
        None
    } else if s[start] == target {
        Some(start)
    } else {
        find_byte_spec(s, target, start + 1)
    }
}

proof fn lemma_find_byte_bounds(s: Seq<u8>, target: u8, start: int)
    requires
        0 <= start <= s.len(),
    ensures
        match find_byte_spec(s, target, start) {
            Some(idx) => {
                start <= idx < s.len()
                && s[idx] == target
                && forall|j: int| start <= j < idx ==> s[j] != target
            },
            None => forall|j: int| start <= j < s.len() ==> s[j] != target,
        },
    decreases s.len() - start,
{
    if start < s.len() && s[start] != target {
        lemma_find_byte_bounds(s, target, start + 1);
    }
}

fn find_byte_exec(s: &Vec<u8>, target: u8, start: usize) -> (res: Option<usize>)
    requires
        start <= s@.len(),
    ensures
        match res {
            Some(idx) => find_byte_spec(s@, target, start as int) == Some(idx as int)
                && start <= idx < s@.len() && s@[idx as int] == target,
            None => find_byte_spec(s@, target, start as int).is_none(),
        },
{
    let mut i: usize = start;
    while i < s.len()
        invariant
            start <= i <= s@.len(),
            find_byte_spec(s@, target, start as int) == find_byte_spec(s@, target, i as int),
        decreases s@.len() - i,
    {
        if s[i] == target {
            return Some(i);
        }
        i = i + 1;
    }
    None
}

/// Placeholder classification mirroring `pattern.rs::expand_placeholder`.
pub open spec fn all_byte_spec(s: Seq<u8>, b: u8) -> bool {
    s.len() > 0 && forall|i: int| 0 <= i < s.len() ==> s[i] == b
}

pub open spec fn is_seq_placeholder(ph: Seq<u8>) -> bool {
    ph =~= seq![b's', b'e', b'q']
}

pub open spec fn is_uuid_placeholder(ph: Seq<u8>) -> bool {
    ph =~= seq![b'u', b'u', b'i', b'd']
}

pub open spec fn is_word_placeholder(ph: Seq<u8>) -> bool {
    ph =~= seq![b'w', b'o', b'r', b'd']
}

pub open spec fn is_upper_word_placeholder(ph: Seq<u8>) -> bool {
    ph =~= seq![b'W', b'O', b'R', b'D']
}

/// Exact number of RNG draws required by a single placeholder `ph`.
pub open spec fn placeholder_draws_spec(ph: Seq<u8>) -> nat {
    if ph.len() == 0 {
        0nat
    } else if is_uuid_placeholder(ph) {
        16nat
    } else if is_seq_placeholder(ph) {
        0nat
    } else if is_word_placeholder(ph) || is_upper_word_placeholder(ph) {
        1nat
    } else if all_byte_spec(ph, b'A')
        || all_byte_spec(ph, b'a')
        || all_byte_spec(ph, b'0')
        || all_byte_spec(ph, b'#')
    {
        ph.len()
    } else {
        0nat
    }
}

/// Exact number of `{seq}` increments performed by a single placeholder `ph`.
pub open spec fn placeholder_seq_inc_spec(ph: Seq<u8>) -> nat {
    if is_seq_placeholder(ph) { 1nat } else { 0nat }
}

/// Exact `{seq}` placeholder count in `tpl[pos..]`.
pub open spec fn count_seq_from(tpl: Seq<u8>, pos: int) -> nat
    decreases tpl.len() - pos,
{
    if pos < 0 || pos >= tpl.len() {
        0nat
    } else if tpl[pos] == b'{' {
        match find_byte_spec(tpl, b'}', pos + 1) {
            Some(close) => {
                if close >= pos + 1 && close < tpl.len() {
                    placeholder_seq_inc_spec(tpl.subrange(pos + 1, close))
                        + count_seq_from(tpl, close + 1)
                } else {
                    0nat
                }
            },
            None => 0nat,
        }
    } else {
        match find_byte_spec(tpl, b'{', pos) {
            Some(next_open) => {
                if next_open > pos && next_open < tpl.len() {
                    count_seq_from(tpl, next_open)
                } else {
                    0nat
                }
            },
            None => 0nat,
        }
    }
}

/// Exact total RNG draws required by `tpl[pos..]`.
pub open spec fn required_draws_from(tpl: Seq<u8>, pos: int) -> nat
    decreases tpl.len() - pos,
{
    if pos < 0 || pos >= tpl.len() {
        0nat
    } else if tpl[pos] == b'{' {
        match find_byte_spec(tpl, b'}', pos + 1) {
            Some(close) => {
                if close >= pos + 1 && close < tpl.len() {
                    placeholder_draws_spec(tpl.subrange(pos + 1, close))
                        + required_draws_from(tpl, close + 1)
                } else {
                    0nat
                }
            },
            None => 0nat,
        }
    } else {
        match find_byte_spec(tpl, b'{', pos) {
            Some(next_open) => {
                if next_open > pos && next_open < tpl.len() {
                    required_draws_from(tpl, next_open)
                } else {
                    0nat
                }
            },
            None => 0nat,
        }
    }
}

/// Predicate characterizing templates containing ONLY literals, unclosed braces, and `{}`
/// (empty braces — which must be preserved verbatim with 0 draws and 0 seq changes!).
pub open spec fn only_literals_and_empty_braces(tpl: Seq<u8>, pos: int) -> bool
    decreases tpl.len() - pos,
{
    if pos < 0 || pos >= tpl.len() {
        true
    } else if tpl[pos] == b'{' {
        match find_byte_spec(tpl, b'}', pos + 1) {
            Some(close) => {
                if close >= pos + 1 && close < tpl.len() {
                    tpl.subrange(pos + 1, close).len() == 0
                    && only_literals_and_empty_braces(tpl, close + 1)
                } else {
                    true
                }
            },
            None => true,
        }
    } else {
        match find_byte_spec(tpl, b'{', pos) {
            Some(next_open) => {
                if next_open > pos && next_open < tpl.len() {
                    only_literals_and_empty_braces(tpl, next_open)
                } else {
                    true
                }
            },
            None => true,
        }
    }
}

fn check_all_byte(tpl: &Vec<u8>, start: usize, end: usize, target: u8) -> (ok: bool)
    requires
        start <= end <= tpl@.len(),
    ensures
        ok <==> all_byte_spec(tpl@.subrange(start as int, end as int), target),
{
    if start == end {
        return false;
    }
    let mut i: usize = start;
    while i < end
        invariant
            start <= i <= end <= tpl@.len(),
            start < end,
            forall|k: int| start as int <= k < i ==> tpl@[k] == target,
        decreases end - i,
    {
        if tpl[i] != target {
            proof {
                assert(tpl@.subrange(start as int, end as int)[(i - start) as int] != target);
            }
            return false;
        }
        i = i + 1;
    }
    true
}

fn slice_eq_3(tpl: &Vec<u8>, start: usize, end: usize, c0: u8, c1: u8, c2: u8) -> (eq: bool)
    requires
        start <= end <= tpl@.len(),
    ensures
        eq <==> (tpl@.subrange(start as int, end as int) =~= seq![c0, c1, c2]),
{
    end - start == 3 && tpl[start] == c0 && tpl[start + 1] == c1 && tpl[start + 2] == c2
}

fn slice_eq_4(tpl: &Vec<u8>, start: usize, end: usize, c0: u8, c1: u8, c2: u8, c3: u8) -> (eq: bool)
    requires
        start <= end <= tpl@.len(),
    ensures
        eq <==> (tpl@.subrange(start as int, end as int) =~= seq![c0, c1, c2, c3]),
{
    end - start == 4
        && tpl[start] == c0
        && tpl[start + 1] == c1
        && tpl[start + 2] == c2
        && tpl[start + 3] == c3
}

/// Emit decimal digits of `n` (`n >= 1`) into `out`, proving every emitted byte is `'0'..='9'`.
fn push_u64_decimal(n: u64, out: &mut Vec<u8>)
    ensures
        final(out)@.len() > old(out)@.len(),
        final(out)@.subrange(0, old(out)@.len() as int) =~= old(out)@,
        forall|i: int| old(out)@.len() <= i < final(out)@.len() ==> is_ascii_digit(final(out)@[i]),
{
    if n == 0 {
        out.push(b'0');
        return;
    }
    let mut rev: Vec<u8> = Vec::new();
    let mut rem: u64 = n;
    while rem > 0
        invariant
            rem == 0 ==> rev@.len() > 0,
            forall|i: int| 0 <= i < rev@.len() ==> is_ascii_digit(rev@[i]),
        decreases rem,
    {
        let d: u8 = (rem % 10) as u8;
        rev.push(b'0' + d);
        rem = rem / 10;
    }
    let mut k: usize = rev.len();
    while k > 0
        invariant
            0 <= k <= rev@.len(),
            rev@.len() > 0,
            forall|i: int| 0 <= i < rev@.len() ==> is_ascii_digit(rev@[i]),
            out@.len() == old(out)@.len() + (rev@.len() - k),
            out@.subrange(0, old(out)@.len() as int) =~= old(out)@,
            forall|i: int| old(out)@.len() <= i < out@.len() ==> is_ascii_digit(out@[i]),
        decreases k,
    {
        k = k - 1;
        out.push(rev[k]);
    }
}

/// Push a single 36-byte UUID (`8-4-4-4-12` lowercase hex) consuming 16 draw bytes.
fn push_uuid_bytes(draws: &Vec<u8>, draw_pos: &mut usize, out: &mut Vec<u8>)
    requires
        *old(draw_pos) + 16 <= draws@.len(),
    ensures
        *final(draw_pos) == *old(draw_pos) + 16,
        final(out)@.len() == old(out)@.len() + 36,
        final(out)@.subrange(0, old(out)@.len() as int) =~= old(out)@,
        forall|i: int| old(out)@.len() <= i < final(out)@.len() ==>
            is_lower_hex(final(out)@[i]) || final(out)@[i] == b'-',
{
    let draws_len = draws.len();
    let start_d = *draw_pos;
    let mut k: usize = 0;
    while k < 16
        invariant
            0 <= k <= 16,
            draws@.len() == draws_len,
            start_d + 16 <= draws_len,
            out@.len() == old(out)@.len() + 2 * k
                + (if k > 4 { 1nat } else { 0nat })
                + (if k > 6 { 1nat } else { 0nat })
                + (if k > 8 { 1nat } else { 0nat })
                + (if k > 10 { 1nat } else { 0nat }),
            out@.subrange(0, old(out)@.len() as int) =~= old(out)@,
            forall|i: int| old(out)@.len() <= i < out@.len() ==>
                is_lower_hex(out@[i]) || out@[i] == b'-',
        decreases 16 - k,
    {
        if k == 4 || k == 6 || k == 8 || k == 10 {
            out.push(b'-');
        }
        let b = draws[start_d + k];
        let hi = hex_nibble_exec(b / 16);
        let lo = hex_nibble_exec(b % 16);
        proof {
            lemma_hex_nibble_roundtrip(b / 16);
            lemma_hex_nibble_roundtrip(b % 16);
        }
        out.push(hi);
        out.push(lo);
        k = k + 1;
    }
    *draw_pos = start_d + 16;
}

/// Uppercase hex byte for nibble `0..16` (for `{####}` placeholders).
fn upper_hex_nibble_exec(n: u8) -> (b: u8)
    requires
        n < 16u8,
    ensures
        is_upper_hex(b),
{
    if n < 10 { b'0' + n } else { b'A' + (n - 10) }
}

/// Whether `ph` matches any recognized placeholder class (as opposed to an unknown literal).
pub open spec fn is_known_placeholder(ph: Seq<u8>) -> bool {
    ph.len() == 0
    || is_uuid_placeholder(ph)
    || is_seq_placeholder(ph)
    || is_word_placeholder(ph)
    || is_upper_word_placeholder(ph)
    || all_byte_spec(ph, b'A')
    || all_byte_spec(ph, b'a')
    || all_byte_spec(ph, b'0')
    || all_byte_spec(ph, b'#')
}

/// Verified placeholder expander mirroring `pattern.rs::expand_placeholder`.
///
/// Proves exact output length, exact alphabet constraints (`{AA..}`, `{aa..}`, `{00..}`,
/// `{##..}`, `{word}`, `{WORD}`, `{uuid}`, `{seq}`), exact `{}` and unknown `{ph}` preservation,
/// exact draw consumption, and exact `{seq}` counter increment!
pub fn expand_placeholder_bytes(
    tpl: &Vec<u8>,
    start: usize,
    end: usize,
    draws: &Vec<u8>,
    draw_pos: &mut usize,
    seq_counter: &mut u64,
    out: &mut Vec<u8>,
)
    requires
        start <= end <= tpl@.len(),
        *old(draw_pos) + placeholder_draws_spec(tpl@.subrange(start as int, end as int)) <= draws@.len(),
        *old(seq_counter) + placeholder_seq_inc_spec(tpl@.subrange(start as int, end as int)) <= u64::MAX,
    ensures
        ({
            let ph = tpl@.subrange(start as int, end as int);
            let old_len = old(out)@.len();
            *final(draw_pos) as nat == (*old(draw_pos) as nat) + placeholder_draws_spec(ph)
            && *final(seq_counter) as nat == (*old(seq_counter) as nat) + placeholder_seq_inc_spec(ph)
            && final(out)@.len() >= old_len
            && final(out)@.subrange(0, old_len as int) =~= old(out)@
            // 1. Empty `{}` preserves literal `"{}"` with 0 draws and 0 seq changes:
            && (ph.len() == 0 ==> final(out)@ =~= old(out)@ + seq![b'{', b'}'])
            // 2. `{AA..}` produces exact `ph.len()` uppercase ASCII letters:
            && (all_byte_spec(ph, b'A') ==> (
                final(out)@.len() == old_len + ph.len()
                && forall|k: int| old_len <= k < final(out)@.len() ==>
                    b'A' <= final(out)@[k] && final(out)@[k] <= b'Z'
            ))
            // 3. `{aa..}` produces exact `ph.len()` lowercase ASCII letters:
            && (all_byte_spec(ph, b'a') ==> (
                final(out)@.len() == old_len + ph.len()
                && forall|k: int| old_len <= k < final(out)@.len() ==>
                    b'a' <= final(out)@[k] && final(out)@[k] <= b'z'
            ))
            // 4. `{00..}` produces exact `ph.len()` ASCII digits:
            && (all_byte_spec(ph, b'0') ==> (
                final(out)@.len() == old_len + ph.len()
                && forall|k: int| old_len <= k < final(out)@.len() ==>
                    is_ascii_digit(final(out)@[k])
            ))
            // 5. `{##..}` produces exact `ph.len()` uppercase hex digits:
            && (all_byte_spec(ph, b'#') ==> (
                final(out)@.len() == old_len + ph.len()
                && forall|k: int| old_len <= k < final(out)@.len() ==>
                    is_upper_hex(final(out)@[k])
            ))
            // 6. `{uuid}` produces exact 36-byte UUID shape:
            && (is_uuid_placeholder(ph) ==> (
                final(out)@.len() == old_len + 36
                && forall|k: int| old_len <= k < final(out)@.len() ==>
                    is_lower_hex(final(out)@[k]) || final(out)@[k] == b'-'
            ))
            // 7. `{seq}` produces non-empty decimal digits:
            && (is_seq_placeholder(ph) ==> (
                final(out)@.len() > old_len
                && forall|k: int| old_len <= k < final(out)@.len() ==>
                    is_ascii_digit(final(out)@[k])
            ))
            // 8. `{word}` produces lowercase ASCII word output:
            && (is_word_placeholder(ph) ==> (
                final(out)@.len() == old_len + 1
                && b'a' <= final(out)@[old_len as int] && final(out)@[old_len as int] <= b'z'
            ))
            // 9. `{WORD}` produces uppercase ASCII word output:
            && (is_upper_word_placeholder(ph) ==> (
                final(out)@.len() == old_len + 1
                && b'A' <= final(out)@[old_len as int] && final(out)@[old_len as int] <= b'Z'
            ))
            // 10. Unknown placeholder `{ph}` is preserved verbatim with 0 draws & 0 seq changes:
            && (!is_known_placeholder(ph) ==>
                final(out)@ =~= old(out)@ + seq![b'{'] + ph + seq![b'}'])
        }),
{
    let draws_len = draws.len();
    let len = end - start;
    if len == 0 {
        out.push(b'{');
        out.push(b'}');
        return;
    }

    if slice_eq_4(tpl, start, end, b'u', b'u', b'i', b'd') {
        push_uuid_bytes(draws, draw_pos, out);
        return;
    }
    if slice_eq_3(tpl, start, end, b's', b'e', b'q') {
        *seq_counter = *seq_counter + 1;
        push_u64_decimal(*seq_counter, out);
        return;
    }
    if slice_eq_4(tpl, start, end, b'w', b'o', b'r', b'd') {
        let d = draws[*draw_pos];
        *draw_pos = *draw_pos + 1;
        // Model deterministic word emission (non-empty lowercase ASCII word from draw).
        out.push(b'a' + (d % 26));
        return;
    }
    if slice_eq_4(tpl, start, end, b'W', b'O', b'R', b'D') {
        let d = draws[*draw_pos];
        *draw_pos = *draw_pos + 1;
        out.push(b'A' + (d % 26));
        return;
    }

    if check_all_byte(tpl, start, end, b'A') {
        proof {
            let ph = tpl@.subrange(start as int, end as int);
            assert(ph[0] == b'A');
        }
        let start_d = *draw_pos;
        let mut k: usize = 0;
        while k < len
            invariant
                0 <= k <= len,
                draws@.len() == draws_len,
                start_d + len <= draws_len,
                out@.len() == old(out)@.len() + k,
                out@.subrange(0, old(out)@.len() as int) =~= old(out)@,
                forall|j: int| old(out)@.len() <= j < out@.len() ==>
                    b'A' <= out@[j] && out@[j] <= b'Z',
            decreases len - k,
        {
            let d = draws[start_d + k];
            out.push(b'A' + (d % 26));
            k = k + 1;
        }
        *draw_pos = start_d + len;
    } else if check_all_byte(tpl, start, end, b'a') {
        proof {
            let ph = tpl@.subrange(start as int, end as int);
            assert(ph[0] == b'a');
        }
        let start_d = *draw_pos;
        let mut k: usize = 0;
        while k < len
            invariant
                0 <= k <= len,
                draws@.len() == draws_len,
                start_d + len <= draws_len,
                out@.len() == old(out)@.len() + k,
                out@.subrange(0, old(out)@.len() as int) =~= old(out)@,
                forall|j: int| old(out)@.len() <= j < out@.len() ==>
                    b'a' <= out@[j] && out@[j] <= b'z',
            decreases len - k,
        {
            let d = draws[start_d + k];
            out.push(b'a' + (d % 26));
            k = k + 1;
        }
        *draw_pos = start_d + len;
    } else if check_all_byte(tpl, start, end, b'0') {
        proof {
            let ph = tpl@.subrange(start as int, end as int);
            assert(ph[0] == b'0');
        }
        let start_d = *draw_pos;
        let mut k: usize = 0;
        while k < len
            invariant
                0 <= k <= len,
                draws@.len() == draws_len,
                start_d + len <= draws_len,
                out@.len() == old(out)@.len() + k,
                out@.subrange(0, old(out)@.len() as int) =~= old(out)@,
                forall|j: int| old(out)@.len() <= j < out@.len() ==> is_ascii_digit(out@[j]),
            decreases len - k,
        {
            let d = draws[start_d + k];
            out.push(b'0' + (d % 10));
            k = k + 1;
        }
        *draw_pos = start_d + len;
    } else if check_all_byte(tpl, start, end, b'#') {
        proof {
            let ph = tpl@.subrange(start as int, end as int);
            assert(ph[0] == b'#');
        }
        let start_d = *draw_pos;
        let mut k: usize = 0;
        while k < len
            invariant
                0 <= k <= len,
                draws@.len() == draws_len,
                start_d + len <= draws_len,
                out@.len() == old(out)@.len() + k,
                out@.subrange(0, old(out)@.len() as int) =~= old(out)@,
                forall|j: int| old(out)@.len() <= j < out@.len() ==> is_upper_hex(out@[j]),
            decreases len - k,
        {
            let d = draws[start_d + k];
            out.push(upper_hex_nibble_exec(d % 16));
            k = k + 1;
        }
        *draw_pos = start_d + len;
    } else {
        // Unknown placeholder: preserve `{ph}` verbatim with 0 draws & 0 seq changes.
        out.push(b'{');
        let mut k: usize = start;
        while k < end
            invariant
                start <= k <= end <= tpl@.len(),
                out@ =~= old(out)@ + seq![b'{'] + tpl@.subrange(start as int, k as int),
            decreases end - k,
        {
            let b = tpl[k];
            out.push(b);
            proof {
                assert(tpl@.subrange(start as int, (k + 1) as int)
                    =~= tpl@.subrange(start as int, k as int).push(b));
            }
            k = k + 1;
        }
        out.push(b'}');
        proof {
            assert(out@ =~= old(out)@ + seq![b'{'] + tpl@.subrange(start as int, end as int) + seq![b'}']);
        }
    }
}

/// Outcome of `expand_pattern_bytes`: emitted bytes and total RNG draws consumed.
pub struct PatternResult {
    pub out: Vec<u8>,
    pub draws_used: usize,
}

fn push_slice_range(dst: &mut Vec<u8>, src: &Vec<u8>, start: usize, end: usize)
    requires
        start <= end <= src@.len(),
    ensures
        final(dst)@ =~= old(dst)@ + src@.subrange(start as int, end as int),
{
    let mut i: usize = start;
    while i < end
        invariant
            start <= i <= end <= src@.len(),
            dst@ =~= old(dst)@ + src@.subrange(start as int, i as int),
        decreases end - i,
    {
        let b = src[i];
        dst.push(b);
        proof {
            assert(src@.subrange(start as int, (i + 1) as int)
                =~= src@.subrange(start as int, i as int).push(b));
        }
        i = i + 1;
    }
}

/// Verified pattern template expander mirroring `pattern.rs::expand_pattern` lines 17-42.
///
/// Proves ALL FOUR properties:
/// 1. **Strict termination** (`decreases template@.len() - pos`) on arbitrary byte templates.
/// 2. **Exact `{seq}` counter accounting**:
///    `*final(seq_counter) == *old(seq_counter) + count_seq_from(template@, 0)`.
/// 3. **Exact RNG draw accounting**:
///    `res.draws_used == required_draws_from(template@, 0)`.
/// 4. **Literal & `{}` preservation**: whenever `only_literals_and_empty_braces(template@, 0)`,
///    `res.out@ =~= template@`, `res.draws_used == 0`, and `*final(seq_counter) == *old(seq_counter)`.
pub fn expand_pattern_bytes(
    template: &Vec<u8>,
    draws: &Vec<u8>,
    seq_counter: &mut u64,
) -> (res: PatternResult)
    requires
        required_draws_from(template@, 0) <= draws@.len(),
        (*old(seq_counter) as nat) + count_seq_from(template@, 0) <= u64::MAX,
    ensures
        res.draws_used as nat == required_draws_from(template@, 0),
        *final(seq_counter) as nat == (*old(seq_counter) as nat) + count_seq_from(template@, 0),
        only_literals_and_empty_braces(template@, 0) ==> (
            res.out@ =~= template@
            && res.draws_used == 0
            && *final(seq_counter) == *old(seq_counter)
        ),
{
    let mut out: Vec<u8> = Vec::new();
    let mut pos: usize = 0;
    let mut draw_pos: usize = 0;
    let ghost is_lit_empty = only_literals_and_empty_braces(template@, 0);

    while pos < template.len()
        invariant
            0 <= pos <= template@.len(),
            (draw_pos as nat) + required_draws_from(template@, pos as int)
                == required_draws_from(template@, 0),
            required_draws_from(template@, 0) <= draws@.len(),
            (*seq_counter as nat) + count_seq_from(template@, pos as int)
                == (*old(seq_counter) as nat) + count_seq_from(template@, 0),
            (*old(seq_counter) as nat) + count_seq_from(template@, 0) <= u64::MAX,
            is_lit_empty == only_literals_and_empty_braces(template@, 0),
            is_lit_empty ==> only_literals_and_empty_braces(template@, pos as int),
            is_lit_empty ==> (
                out@ =~= template@.subrange(0, pos as int)
                && draw_pos == 0
                && *seq_counter == *old(seq_counter)
            ),
        decreases template@.len() - pos,
    {
        if template[pos] == b'{' {
            match find_byte_exec(template, b'}', pos + 1) {
                Some(close) => {
                    proof {
                        lemma_find_byte_bounds(template@, b'}', (pos + 1) as int);
                    }
                    let ghost prev_out = out@;
                    expand_placeholder_bytes(
                        template,
                        pos + 1,
                        close,
                        draws,
                        &mut draw_pos,
                        seq_counter,
                        &mut out,
                    );
                    proof {
                        if is_lit_empty {
                            assert(template@.subrange((pos + 1) as int, close as int).len() == 0);
                            assert(close == pos + 1);
                            assert(template@[pos as int] == b'{');
                            assert(template@[(pos + 1) as int] == b'}');
                            assert(template@.subrange(0, (close + 1) as int)
                                =~= template@.subrange(0, pos as int) + seq![b'{', b'}']);
                            assert(out@ =~= prev_out + seq![b'{', b'}']);
                        }
                    }
                    pos = close + 1;
                },
                None => {
                    push_slice_range(&mut out, template, pos, template.len());
                    proof {
                        if is_lit_empty {
                            assert(template@.subrange(0, template@.len() as int)
                                =~= template@.subrange(0, pos as int)
                                    + template@.subrange(pos as int, template@.len() as int));
                        }
                    }
                    pos = template.len();
                },
            }
        } else {
            match find_byte_exec(template, b'{', pos) {
                Some(next_open) => {
                    proof {
                        lemma_find_byte_bounds(template@, b'{', pos as int);
                        assert(template@[pos as int] != b'{');
                        assert(next_open > pos);
                    }
                    push_slice_range(&mut out, template, pos, next_open);
                    proof {
                        if is_lit_empty {
                            assert(template@.subrange(0, next_open as int)
                                =~= template@.subrange(0, pos as int)
                                    + template@.subrange(pos as int, next_open as int));
                        }
                    }
                    pos = next_open;
                },
                None => {
                    push_slice_range(&mut out, template, pos, template.len());
                    proof {
                        if is_lit_empty {
                            assert(template@.subrange(0, template@.len() as int)
                                =~= template@.subrange(0, pos as int)
                                    + template@.subrange(pos as int, template@.len() as int));
                        }
                    }
                    pos = template.len();
                },
            }
        }
    }

    proof {
        if is_lit_empty {
            assert(template@.subrange(0, template@.len() as int) =~= template@);
        }
    }

    PatternResult { out, draws_used: draw_pos }
}

/// Non-vacuous witness proving `{}` satisfies `only_literals_and_empty_braces`, consumes
/// 0 draws, leaves `seq_counter` unchanged, and outputs `b"{}"` verbatim!
pub fn witness_empty_braces_literal(seq_counter: &mut u64) -> (res: PatternResult)
    ensures
        res.out@ =~= seq![b'{', b'}'],
        res.draws_used == 0,
        *final(seq_counter) == *old(seq_counter),
{
    let mut tpl: Vec<u8> = Vec::new();
    tpl.push(b'{');
    tpl.push(b'}');
    let draws: Vec<u8> = Vec::new();

    proof {
        assert(tpl@ =~= seq![b'{', b'}']);
        reveal_with_fuel(find_byte_spec, 3);
        reveal_with_fuel(required_draws_from, 3);
        reveal_with_fuel(count_seq_from, 3);
        reveal_with_fuel(only_literals_and_empty_braces, 3);
        assert(find_byte_spec(tpl@, b'}', 1) == Some(1int));
        assert(tpl@.subrange(1, 1) =~= Seq::empty());
        assert(required_draws_from(tpl@, 0) == 0);
        assert(count_seq_from(tpl@, 0) == 0);
        assert(only_literals_and_empty_braces(tpl@, 0));
    }

    expand_pattern_bytes(&tpl, &draws, seq_counter)
}

} // verus!
