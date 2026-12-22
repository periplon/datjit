//! Formal verification of SQL string/identifier quoting (literals cannot be left early &
//! round-trip), identifier byte clamping, and batch-insert partitioning.
//!
//! Models `crates/datjit-output/src/sql_writer.rs`
//! (`escape_sql_string`, `quote_identifier`, `clamp_ident`, `write_entity_sql` chunking).
//!
//! Two literal rules are modelled. Properties 1 and 2 cover backends where only the
//! delimiter is special: PostgreSQL (with `standard_conforming_strings = on`) and SQLite
//! strings, and identifiers in all dialects. Property 5 covers MySQL strings, where `\` is
//! special too (without `NO_BACKSLASH_ESCAPES`). The theorems are about these lexer models,
//! not about the servers, and say nothing about raw SQL from the schema (index `where` and
//! `method`), which `datjit_core::sql_fragment` checks and the writer then copies verbatim.
//!
//! Proven properties:
//! 1. **SQL quoting outer delimiters & zero unescaped interior delimiters**:
//!    `quote_delimited(s, d)` starts and ends with `d`, and its interior is a valid
//!    doubled-delimiter byte stream (no unescaped `d` can break out of the literal/identifier).
//! 2. **Lossless round-trip bijection**:
//!    `unquote_delimited(quote_delimited(s, d), d) == Some(s)` AND
//!    `unquote_delimited(q, d) == Some(s) ==> quote_delimited(s, d) == q`.
//! 3. **Identifier byte & UTF-8 clamping**: `clamp_ident_bytes(name, limit, hash8)` guarantees
//!    `out.len() <= limit`, exact identity when `name.len() <= limit`, and exact length
//!    `limit` with `'_'` + 8-byte hash suffix on ASCII overflow; `clamp_ident_utf8` directly
//!    composes `crate::json_bounded_and_utf8::clamp_utf8_boundary(name, limit - 9)` to prove
//!    `out.len() <= limit`, valid & maximal UTF-8 char-boundary cut, and exact `_<hash8>` suffix!
//! 4. **Batch insert partitioning**: `batch_insert_partition(n, batch_size)` yields exact
//!    batch count `ceil(n / batch_size)`, every batch in `1..=batch_size`, and exact row
//!    conservation `sum(batches) == n`.
//! 5. **MySQL string literals**: `escape_mysql(s)` doubles `'` and `\`, and the MySQL lexer
//!    model decodes the result to exactly `s` without ending the literal early
//!    (`lemma_mysql_escape_roundtrip`). `lemma_quote_doubling_is_unsafe_for_mysql` shows that
//!    doubling only `'` does not have this property.

use crate::json_bounded_and_utf8::{clamp_utf8_boundary, is_utf8_char_boundary};
use vstd::prelude::*;

verus! {

/// Pure specification of doubling every occurrence of `delim` in `s`.
pub open spec fn escape_interior_spec(s: Seq<u8>, delim: u8) -> Seq<u8>
    decreases s.len(),
{
    if s.len() == 0 {
        Seq::empty()
    } else {
        let rest = escape_interior_spec(s.drop_last(), delim);
        let b = s.last();
        if b == delim {
            rest.push(delim).push(delim)
        } else {
            rest.push(b)
        }
    }
}

/// Pure specification of `quote_delimited(s, delim)`: `[delim] + escape_interior(s, delim) + [delim]`.
pub open spec fn quote_delimited_spec(s: Seq<u8>, delim: u8) -> Seq<u8> {
    seq![delim] + escape_interior_spec(s, delim) + seq![delim]
}

/// Count occurrences of byte `delim` in `s`.
pub open spec fn count_byte(s: Seq<u8>, delim: u8) -> nat
    decreases s.len(),
{
    if s.len() == 0 {
        0
    } else {
        count_byte(s.drop_last(), delim) + if s.last() == delim { 1nat } else { 0nat }
    }
}

/// Inductive predicate: `interior` contains ZERO unescaped `delim` bytes
/// (every `delim` appears exclusively in adjacent doubled pairs `delim, delim`).
pub open spec fn is_properly_escaped(interior: Seq<u8>, delim: u8) -> bool
    decreases interior.len(),
{
    if interior.len() == 0 {
        true
    } else if interior[0] == delim {
        interior.len() >= 2
        && interior[1] == delim
        && is_properly_escaped(interior.subrange(2, interior.len() as int), delim)
    } else {
        is_properly_escaped(interior.subrange(1, interior.len() as int), delim)
    }
}

/// Specification of parsing an escaped interior back to raw bytes.
pub open spec fn unescape_interior_spec(interior: Seq<u8>, delim: u8) -> Option<Seq<u8>>
    decreases interior.len(),
{
    if interior.len() == 0 {
        Some(Seq::empty())
    } else if interior[0] == delim {
        if interior.len() >= 2 && interior[1] == delim {
            match unescape_interior_spec(interior.subrange(2, interior.len() as int), delim) {
                Some(rest) => Some(seq![delim] + rest),
                None => None,
            }
        } else {
            None
        }
    } else {
        match unescape_interior_spec(interior.subrange(1, interior.len() as int), delim) {
            Some(rest) => Some(seq![interior[0]] + rest),
            None => None,
        }
    }
}

/// Specification of `unquote_delimited(quoted, delim)`.
pub open spec fn unquote_delimited_spec(quoted: Seq<u8>, delim: u8) -> Option<Seq<u8>> {
    if quoted.len() >= 2 && quoted[0] == delim && quoted[quoted.len() - 1] == delim {
        unescape_interior_spec(quoted.subrange(1, quoted.len() - 1), delim)
    } else {
        None
    }
}

proof fn lemma_escape_interior_len(s: Seq<u8>, delim: u8)
    ensures
        escape_interior_spec(s, delim).len() == s.len() + count_byte(s, delim),
        count_byte(s, delim) <= s.len(),
    decreases s.len(),
{
    if s.len() > 0 {
        lemma_escape_interior_len(s.drop_last(), delim);
    }
}

proof fn lemma_escape_interior_concat(a: Seq<u8>, b: Seq<u8>, delim: u8)
    ensures
        escape_interior_spec(a + b, delim) =~= escape_interior_spec(a, delim) + escape_interior_spec(b, delim),
    decreases b.len(),
{
    if b.len() == 0 {
        assert(a + b =~= a);
    } else {
        let b_init = b.drop_last();
        assert((a + b).drop_last() =~= a + b_init);
        assert((a + b).last() == b.last());
        lemma_escape_interior_concat(a, b_init, delim);
    }
}

proof fn lemma_escape_head_decomp(s: Seq<u8>, delim: u8)
    requires
        s.len() > 0,
    ensures
        escape_interior_spec(s, delim) =~=
            (if s[0] == delim { seq![delim, delim] } else { seq![s[0]] })
            + escape_interior_spec(s.subrange(1, s.len() as int), delim),
{
    let head = seq![s[0]];
    let tail = s.subrange(1, s.len() as int);
    assert(s =~= head + tail);
    lemma_escape_interior_concat(head, tail, delim);
    assert(head.drop_last() =~= Seq::empty());
    assert(head.last() == s[0]);
    reveal_with_fuel(escape_interior_spec, 2);
    assert(escape_interior_spec(head, delim) =~=
        if s[0] == delim { seq![delim, delim] } else { seq![s[0]] });
}

/// Every escaped interior has ZERO unescaped `delim` bytes (`is_properly_escaped`),
/// and `unescape_interior_spec` recovers the exact original input!
pub proof fn lemma_escape_roundtrip(s: Seq<u8>, delim: u8)
    ensures
        is_properly_escaped(escape_interior_spec(s, delim), delim),
        unescape_interior_spec(escape_interior_spec(s, delim), delim) == Some(s),
    decreases s.len(),
{
    if s.len() == 0 {
        assert(escape_interior_spec(s, delim) =~= Seq::empty());
    } else {
        let tail = s.subrange(1, s.len() as int);
        lemma_escape_head_decomp(s, delim);
        lemma_escape_roundtrip(tail, delim);
        let esc = escape_interior_spec(s, delim);
        let esc_tail = escape_interior_spec(tail, delim);
        if s[0] == delim {
            assert(esc[0] == delim);
            assert(esc[1] == delim);
            assert(esc.subrange(2, esc.len() as int) =~= esc_tail);
            assert(seq![delim] + tail =~= s);
        } else {
            assert(esc[0] == s[0]);
            assert(esc.subrange(1, esc.len() as int) =~= esc_tail);
            assert(seq![s[0]] + tail =~= s);
        }
    }
}

/// Inverse direction of bijection: any byte sequence that unescapes to `Some(s)`
/// MUST equal `escape_interior_spec(s, delim)`.
pub proof fn lemma_unescape_sound(interior: Seq<u8>, delim: u8, s: Seq<u8>)
    requires
        unescape_interior_spec(interior, delim) == Some(s),
    ensures
        is_properly_escaped(interior, delim),
        escape_interior_spec(s, delim) =~= interior,
    decreases interior.len(),
{
    if interior.len() == 0 {
        assert(s =~= Seq::empty());
    } else if interior[0] == delim {
        let rest_in = interior.subrange(2, interior.len() as int);
        let rest_out = unescape_interior_spec(rest_in, delim).unwrap();
        lemma_unescape_sound(rest_in, delim, rest_out);
        assert(s =~= seq![delim] + rest_out);
        lemma_escape_head_decomp(s, delim);
        assert(s.subrange(1, s.len() as int) =~= rest_out);
    } else {
        let rest_in = interior.subrange(1, interior.len() as int);
        let rest_out = unescape_interior_spec(rest_in, delim).unwrap();
        lemma_unescape_sound(rest_in, delim, rest_out);
        assert(s =~= seq![interior[0]] + rest_out);
        lemma_escape_head_decomp(s, delim);
        assert(s.subrange(1, s.len() as int) =~= rest_out);
    }
}

/// Full SQL quoting bijection theorem (`quote_delimited_spec` <-> `unquote_delimited_spec`).
pub proof fn lemma_quote_unquote_bijection(s: Seq<u8>, delim: u8)
    ensures
        quote_delimited_spec(s, delim).len() >= 2,
        quote_delimited_spec(s, delim)[0] == delim,
        quote_delimited_spec(s, delim)[quote_delimited_spec(s, delim).len() - 1] == delim,
        is_properly_escaped(
            quote_delimited_spec(s, delim).subrange(1, quote_delimited_spec(s, delim).len() - 1),
            delim,
        ),
        unquote_delimited_spec(quote_delimited_spec(s, delim), delim) == Some(s),
{
    lemma_escape_roundtrip(s, delim);
    let q = quote_delimited_spec(s, delim);
    assert(q.subrange(1, q.len() - 1) =~= escape_interior_spec(s, delim));
}

/// Executable SQL delimiter quoting (`'` for Postgres/SQLite string literals, `"` for their idents,
/// `` ` `` for MySQL idents).
pub fn quote_delimited(input: &Vec<u8>, delim: u8) -> (out: Vec<u8>)
    requires
        2 + 2 * input@.len() <= usize::MAX,
    ensures
        out@ =~= quote_delimited_spec(input@, delim),
        out@.len() >= 2,
        out@[0] == delim,
        out@[out@.len() - 1] == delim,
        out@.len() == 2 + input@.len() + count_byte(input@, delim),
        is_properly_escaped(out@.subrange(1, out@.len() - 1), delim),
        unquote_delimited_spec(out@, delim) == Some(input@),
{
    let mut out: Vec<u8> = Vec::new();
    out.push(delim);
    let mut i: usize = 0;

    while i < input.len()
        invariant
            0 <= i <= input@.len(),
            2 + 2 * input@.len() <= usize::MAX,
            out@ =~= seq![delim] + escape_interior_spec(input@.subrange(0, i as int), delim),
        decreases input@.len() - i,
    {
        let b = input[i];
        proof {
            let sub_next = input@.subrange(0, (i + 1) as int);
            assert(sub_next.drop_last() =~= input@.subrange(0, i as int));
            assert(sub_next.last() == b);
        }
        if b == delim {
            out.push(delim);
            out.push(delim);
        } else {
            out.push(b);
        }
        i = i + 1;
    }

    out.push(delim);

    proof {
        assert(input@.subrange(0, input@.len() as int) =~= input@);
        lemma_escape_interior_len(input@, delim);
        lemma_quote_unquote_bijection(input@, delim);
    }

    out
}

/// Executable inverse parser `unquote_delimited` proving round-trip recovery and rejecting
/// any unescaped interior delimiter.
pub fn unquote_delimited(quoted: &Vec<u8>, delim: u8) -> (res: Option<Vec<u8>>)
    ensures
        match res {
            Some(decoded) => {
                unquote_delimited_spec(quoted@, delim) == Some(decoded@)
                && quote_delimited_spec(decoded@, delim) =~= quoted@
            },
            None => unquote_delimited_spec(quoted@, delim).is_none(),
        },
{
    if quoted.len() < 2 || quoted[0] != delim || quoted[quoted.len() - 1] != delim {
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
            quoted@[0] == delim,
            quoted@[end as int] == delim,
            interior == quoted@.subrange(1, end as int),
            // Key relational invariant connecting prefix `decoded@` and suffix `quoted@[i..end]`:
            unescape_interior_spec(interior, delim) ==
                match unescape_interior_spec(quoted@.subrange(i as int, end as int), delim) {
                    Some(tail) => Some(decoded@ + tail),
                    None => None,
                },
        decreases end - i,
    {
        let ghost rem = quoted@.subrange(i as int, end as int);
        assert(rem.len() == end - i);
        assert(rem[0] == quoted@[i as int]);
        if quoted[i] == delim {
            if i + 1 >= end || quoted[i + 1] != delim {
                proof {
                    assert(unescape_interior_spec(rem, delim).is_none());
                }
                return None;
            }
            proof {
                let rem2 = quoted@.subrange((i + 2) as int, end as int);
                assert(rem.subrange(2, rem.len() as int) =~= rem2);
                match unescape_interior_spec(rem2, delim) {
                    Some(tail) => {
                        assert(decoded@ + (seq![delim] + tail) =~= decoded@.push(delim) + tail);
                    },
                    None => {},
                }
            }
            decoded.push(delim);
            i = i + 2;
        } else {
            let b = quoted[i];
            proof {
                let rem1 = quoted@.subrange((i + 1) as int, end as int);
                assert(rem.subrange(1, rem.len() as int) =~= rem1);
                match unescape_interior_spec(rem1, delim) {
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
        assert(unquote_delimited_spec(quoted@, delim) == Some(decoded@));
        lemma_unescape_sound(interior, delim, decoded@);
        assert(quote_delimited_spec(decoded@, delim) =~= quoted@);
    }

    Some(decoded)
}

// --- MySQL string literals ---

/// Bytes that `escape_sql_string` doubles for MySQL.
pub open spec fn is_mysql_special(b: u8) -> bool {
    b == b'\'' || b == b'\\'
}

/// Pure specification of the MySQL branch of `escape_sql_string` (literal interior).
pub open spec fn escape_mysql_spec(s: Seq<u8>) -> Seq<u8>
    decreases s.len(),
{
    if s.len() == 0 {
        Seq::empty()
    } else {
        let rest = escape_mysql_spec(s.drop_last());
        let b = s.last();
        if is_mysql_special(b) {
            rest.push(b).push(b)
        } else {
            rest.push(b)
        }
    }
}

/// Bytes that the MySQL escape sequence `\` + `b` stands for.
pub open spec fn mysql_escape_value(b: u8) -> Seq<u8> {
    if b == b'0' {
        seq![0u8]
    } else if b == b'b' {
        seq![8u8]
    } else if b == b'n' {
        seq![b'\n']
    } else if b == b'r' {
        seq![b'\r']
    } else if b == b't' {
        seq![b'\t']
    } else if b == b'Z' {
        seq![26u8]
    } else if b == b'%' || b == b'_' {
        seq![b'\\', b]
    } else {
        seq![b]
    }
}

/// MySQL lexer model for the interior of a `'...'` literal. `None` means that the literal
/// does not end at its last quote: a lone `'` ends it early, and a final `\` escapes the
/// closing quote.
pub open spec fn unescape_mysql_spec(interior: Seq<u8>) -> Option<Seq<u8>>
    decreases interior.len(),
{
    if interior.len() == 0 {
        Some(Seq::empty())
    } else if is_mysql_special(interior[0]) {
        if interior.len() < 2 || (interior[0] == b'\'' && interior[1] != b'\'') {
            None
        } else {
            let decoded = if interior[0] == b'\'' {
                seq![b'\'']
            } else {
                mysql_escape_value(interior[1])
            };
            match unescape_mysql_spec(interior.subrange(2, interior.len() as int)) {
                Some(rest) => Some(decoded + rest),
                None => None,
            }
        }
    } else {
        match unescape_mysql_spec(interior.subrange(1, interior.len() as int)) {
            Some(rest) => Some(seq![interior[0]] + rest),
            None => None,
        }
    }
}

proof fn lemma_escape_mysql_concat(a: Seq<u8>, b: Seq<u8>)
    ensures
        escape_mysql_spec(a + b) =~= escape_mysql_spec(a) + escape_mysql_spec(b),
    decreases b.len(),
{
    if b.len() == 0 {
        assert(a + b =~= a);
    } else {
        assert((a + b).drop_last() =~= a + b.drop_last());
        assert((a + b).last() == b.last());
        lemma_escape_mysql_concat(a, b.drop_last());
    }
}

/// Escaping for MySQL and lexing the literal again yields exactly the original bytes, so no
/// value can end its literal early or change under MySQL's backslash rules.
pub proof fn lemma_mysql_escape_roundtrip(s: Seq<u8>)
    ensures
        unescape_mysql_spec(escape_mysql_spec(s)) == Some(s),
    decreases s.len(),
{
    if s.len() == 0 {
        assert(escape_mysql_spec(s) =~= Seq::empty());
    } else {
        let head = seq![s[0]];
        let tail = s.subrange(1, s.len() as int);
        assert(s =~= head + tail);
        lemma_escape_mysql_concat(head, tail);
        lemma_mysql_escape_roundtrip(tail);
        assert(head.drop_last() =~= Seq::empty());
        reveal_with_fuel(escape_mysql_spec, 2);
        let esc = escape_mysql_spec(s);
        let esc_tail = escape_mysql_spec(tail);
        if is_mysql_special(s[0]) {
            assert(escape_mysql_spec(head) =~= seq![s[0], s[0]]);
            assert(esc[0] == s[0] && esc[1] == s[0]);
            assert(esc.subrange(2, esc.len() as int) =~= esc_tail);
            assert(mysql_escape_value(b'\\') =~= seq![b'\\']);
        } else {
            assert(escape_mysql_spec(head) =~= seq![s[0]]);
            assert(esc[0] == s[0]);
            assert(esc.subrange(1, esc.len() as int) =~= esc_tail);
        }
        assert(seq![s[0]] + tail =~= s);
    }
}

/// Doubling only the quote is not enough for MySQL: a value ending in `\` escapes its own
/// closing quote.
pub proof fn lemma_quote_doubling_is_unsafe_for_mysql()
    ensures
        unescape_mysql_spec(escape_interior_spec(seq![b'\\'], b'\'')).is_none(),
{
    let s = seq![b'\\'];
    reveal_with_fuel(escape_interior_spec, 2);
    assert(s.drop_last() =~= Seq::empty());
    assert(escape_interior_spec(s, b'\'') =~= s);
}

/// Executable MySQL literal quoting mirroring the MySQL branch of `escape_sql_string`.
pub fn escape_mysql(input: &Vec<u8>) -> (out: Vec<u8>)
    ensures
        out@.len() >= 2,
        out@[0] == b'\'',
        out@[out@.len() - 1] == b'\'',
        out@.subrange(1, out@.len() - 1) =~= escape_mysql_spec(input@),
        unescape_mysql_spec(out@.subrange(1, out@.len() - 1)) == Some(input@),
{
    let mut out: Vec<u8> = Vec::new();
    out.push(b'\'');
    let mut i: usize = 0;

    while i < input.len()
        invariant
            0 <= i <= input@.len(),
            out@ =~= seq![b'\''] + escape_mysql_spec(input@.subrange(0, i as int)),
        decreases input@.len() - i,
    {
        let b = input[i];
        proof {
            let next = input@.subrange(0, (i + 1) as int);
            assert(next.drop_last() =~= input@.subrange(0, i as int));
            assert(next.last() == b);
        }
        if b == b'\'' || b == b'\\' {
            out.push(b);
        }
        out.push(b);
        i = i + 1;
    }

    out.push(b'\'');

    proof {
        assert(input@.subrange(0, input@.len() as int) =~= input@);
        assert(out@.subrange(1, out@.len() - 1) =~= escape_mysql_spec(input@));
        lemma_mysql_escape_roundtrip(input@);
    }

    out
}

/// Verified identifier byte clamping mirroring `sql_writer.rs::clamp_ident`.
///
/// Guarantees:
/// - `out.len() <= limit`
/// - When `name.len() <= limit`: exact identity `out@ == name@`
/// - When `name.len() > limit`: exact length `limit`, preserving `limit - 9` prefix bytes,
///   followed by `b'_'` and the 8-byte hex hash suffix `hash8`.
pub fn clamp_ident_bytes(name: &Vec<u8>, limit: usize, hash8: &Vec<u8>) -> (out: Vec<u8>)
    requires
        hash8@.len() == 8,
        limit >= 9,
    ensures
        out@.len() <= limit,
        (name@.len() <= limit) ==> (out@ =~= name@),
        (name@.len() > limit) ==> (
            out@.len() == limit
            && out@.subrange(0, (limit - 9) as int) =~= name@.subrange(0, (limit - 9) as int)
            && out@[(limit - 9) as int] == b'_'
            && out@.subrange((limit - 8) as int, limit as int) =~= hash8@
        ),
{
    let mut out: Vec<u8> = Vec::new();
    if name.len() <= limit {
        let mut i: usize = 0;
        while i < name.len()
            invariant
                0 <= i <= name@.len(),
                out@.len() == i,
                forall|k: int| 0 <= k < i ==> out@[k] == name@[k],
            decreases name@.len() - i,
        {
            out.push(name[i]);
            i = i + 1;
        }
        return out;
    }

    let prefix_len = limit - 9;
    let mut i: usize = 0;
    while i < prefix_len
        invariant
            0 <= i <= prefix_len,
            prefix_len == limit - 9,
            name@.len() > limit,
            out@.len() == i,
            forall|k: int| 0 <= k < i ==> out@[k] == name@[k],
        decreases prefix_len - i,
    {
        out.push(name[i]);
        i = i + 1;
    }

    out.push(b'_');

    let mut j: usize = 0;
    while j < 8
        invariant
            0 <= j <= 8,
            hash8@.len() == 8,
            prefix_len == limit - 9,
            out@.len() == prefix_len + 1 + j,
            forall|k: int| 0 <= k < prefix_len ==> out@[k] == name@[k],
            out@[prefix_len as int] == b'_',
            forall|k: int| 0 <= k < j ==> out@[prefix_len + 1 + k] == hash8@[k],
        decreases 8 - j,
    {
        out.push(hash8[j]);
        j = j + 1;
    }

    out
}

/// Verified UTF-8-aware identifier clamping directly composing
/// `crate::json_bounded_and_utf8::clamp_utf8_boundary(name, limit - 9)`,
/// matching `sql_writer.rs::clamp_ident` line-for-line.
///
/// Guarantees:
/// - `out.len() <= limit`
/// - When `name.len() <= limit`: exact identity `out@ == name@`
/// - When `name.len() > limit`: cuts at the maximal valid UTF-8 boundary `cut <= limit - 9`,
///   preserving `name[0..cut]`, followed by `b'_'` and the exact 8-byte hash suffix `hash8`.
pub fn clamp_ident_utf8(name: &Vec<u8>, limit: usize, hash8: &Vec<u8>) -> (out: Vec<u8>)
    requires
        hash8@.len() == 8,
        limit >= 9,
    ensures
        out@.len() <= limit,
        (name@.len() <= limit) ==> (out@ =~= name@),
        (name@.len() > limit) ==> exists|cut: int|
            0 <= cut <= (limit - 9) as int
            && is_utf8_char_boundary(name@, cut)
            && (forall|k: int| cut < k <= (limit - 9) as int ==> !is_utf8_char_boundary(name@, k))
            && out@.len() == cut + 9
            && out@.subrange(0, cut) =~= name@.subrange(0, cut)
            && out@[cut] == b'_'
            && out@.subrange(cut + 1, cut + 9) =~= hash8@,
{
    let mut out: Vec<u8> = Vec::new();
    if name.len() <= limit {
        let mut i: usize = 0;
        while i < name.len()
            invariant
                0 <= i <= name@.len(),
                out@.len() == i,
                forall|k: int| 0 <= k < i ==> out@[k] == name@[k],
            decreases name@.len() - i,
        {
            out.push(name[i]);
            i = i + 1;
        }
        return out;
    }

    let cut = clamp_utf8_boundary(name, limit - 9);
    let mut i: usize = 0;
    while i < cut
        invariant
            0 <= i <= cut,
            cut <= limit - 9,
            name@.len() > limit,
            out@.len() == i,
            forall|k: int| 0 <= k < i ==> out@[k] == name@[k],
        decreases cut - i,
    {
        out.push(name[i]);
        i = i + 1;
    }

    out.push(b'_');

    let mut j: usize = 0;
    while j < 8
        invariant
            0 <= j <= 8,
            hash8@.len() == 8,
            cut <= limit - 9,
            out@.len() == cut + 1 + j,
            forall|k: int| 0 <= k < cut ==> out@[k] == name@[k],
            out@[cut as int] == b'_',
            forall|k: int| 0 <= k < j ==> out@[cut + 1 + k] == hash8@[k],
        decreases 8 - j,
    {
        out.push(hash8[j]);
        j = j + 1;
    }

    proof {
        let c = cut as int;
        assert(0 <= c <= (limit - 9) as int);
        assert(is_utf8_char_boundary(name@, c));
        assert(out@.len() == c + 9);
        assert(out@.subrange(0, c) =~= name@.subrange(0, c));
        assert(out@[c] == b'_');
        assert(out@.subrange(c + 1, c + 9) =~= hash8@);
    }

    out
}

/// Sum of batch sizes in a sequence.
pub open spec fn sum_usize(s: Seq<usize>) -> int
    decreases s.len(),
{
    if s.len() == 0 {
        0
    } else {
        sum_usize(s.drop_last()) + s.last() as int
    }
}

/// Partition `n` rows into SQL `INSERT` batches of at most `batch_size` rows.
///
/// Proves exact batch count `ceil(n / batch_size)`, each batch size in `1..=batch_size`,
/// and exact row conservation `sum_usize(batches@) == n`.
pub fn batch_insert_partition(n: usize, batch_size: usize) -> (batches: Vec<usize>)
    requires
        batch_size > 0,
    ensures
        forall|i: int| 0 <= i < batches@.len() ==> 1 <= batches@[i] && batches@[i] <= batch_size,
        sum_usize(batches@) == n as int,
        (n == 0) ==> batches@.len() == 0,
        (n > 0) ==> batches@.len() as int == ((n as int) + (batch_size as int) - 1) / (batch_size as int),
{
    let mut batches: Vec<usize> = Vec::new();
    let mut rem: usize = n;

    while rem > 0
        invariant
            0 <= rem <= n,
            batch_size > 0,
            (n == 0) ==> batches@.len() == 0,
            forall|i: int| 0 <= i < batches@.len() ==> 1 <= batches@[i] && batches@[i] <= batch_size,
            sum_usize(batches@) + (rem as int) == n as int,
            // Every emitted batch before the last full chunk has size `batch_size`:
            (rem > 0) ==> (forall|i: int| 0 <= i < batches@.len() ==> batches@[i] == batch_size),
            (rem > 0) ==> (sum_usize(batches@) == (batches@.len() as int) * (batch_size as int)),
            (rem == 0 && n > 0) ==> (
                ((batches@.len() as int) - 1) * (batch_size as int) < (n as int)
                && (n as int) <= (batches@.len() as int) * (batch_size as int)
            ),
        decreases rem,
    {
        let take = if rem > batch_size { batch_size } else { rem };
        let ghost prev_batches = batches@;
        let ghost prev_sum = sum_usize(prev_batches);
        batches.push(take);
        rem = rem - take;
        proof {
            assert(batches@.drop_last() =~= prev_batches);
            assert(batches@.last() == take);
            assert(sum_usize(batches@) == prev_sum + take as int);
            if rem > 0 {
                assert(take == batch_size);
                assert((batches@.len() as int) * (batch_size as int)
                    == (prev_batches.len() as int) * (batch_size as int) + (batch_size as int))
                    by (nonlinear_arith)
                    requires batches@.len() == prev_batches.len() + 1;
            } else {
                assert(n > 0);
                assert(((batches@.len() as int) - 1) * (batch_size as int) == prev_sum);
                assert(prev_sum + (take as int) == n as int);
                assert((batches@.len() as int) * (batch_size as int)
                    == prev_sum + (batch_size as int))
                    by (nonlinear_arith)
                    requires
                        batches@.len() == prev_batches.len() + 1,
                        prev_sum == (prev_batches.len() as int) * (batch_size as int);
            }
        }
    }

    proof {
        if n > 0 {
            let k = batches@.len() as int;
            let b = batch_size as int;
            let ni = n as int;
            // `(k - 1) * b < n <= k * b` implies `k * b <= n + b - 1 < (k + 1) * b`,
            // hence `(n + b - 1) / b == k`.
            assert(k * b <= ni + b - 1 && ni + b - 1 < (k + 1) * b) by (nonlinear_arith)
                requires
                    b > 0,
                    (k - 1) * b < ni,
                    ni <= k * b;
            assert((ni + b - 1) / b == k) by (nonlinear_arith)
                requires
                    b > 0,
                    k * b <= ni + b - 1,
                    ni + b - 1 < (k + 1) * b;
        }
    }

    batches
}

} // verus!
