//! Formal verification of MCP stdio framing (`CappedLineReader`) and JSON-RPC 2.0
//! dispatch + protocol version negotiation invariants.
//!
//! Models `crates/datjit-mcp/src/rpc.rs` (`CappedLineReader::read_line_capped`,
//! `trim_newline`, `RpcRequest`, `RpcResponse`) and `crates/datjit-mcp/src/server.rs`
//! (`Session::handle_batch`, `handle_message`, `dispatch`, `handle_tools_call`,
//! `negotiate_version`, `SUPPORTED_PROTOCOL_VERSIONS`, `DEFAULT_PROTOCOL_VERSION`).
//!
//! Proven properties:
//! 1. **Strict bounded memory**: during `read_line_capped`, `buf.len() <= max_bytes` holds
//!    at EVERY step, and once overflow triggers `buf.len() == 0`.
//! 2. **Chunk-split invariance & exact drain recovery**: over ANY arbitrary chunking
//!    `chunks: Vec<Vec<u8>>` of a byte stream `flat = flatten(chunks)`:
//!    - Both `Line` and `TooLong` advance the stream cursor by EXACT `next_raw_line(flat, pos).len()`,
//!      draining cleanly through `\n` so subsequent messages recover without desynchronization.
//!    - The returned `LineRead` depends ONLY on `flat` and `pos` (invariant to chunk splits).
//! 3. **CRLF trimming soundness**: `trim_newline` strips trailing `\r` if and only if
//!    a trailing `\n` was present (preserving bare trailing `\r` at EOF).
//! 4. **MCP JSON-RPC 2.0 dispatch invariants**:
//!    - **Exact silence**: `handle_message` returns no response if and only if the message is
//!      a well-formed notification (absent `id`, `jsonrpc` 2.0, method present). A request
//!      naming a `notifications/*` method is answered with an error.
//!    - **ID-echo & strict result-XOR-error**: every response carries the message's own id
//!      (`null` when the id has an invalid type) and exactly one of `result` and `error`.
//!    - **Batches**: accepted only under protocol version 2025-03-26, answered with exactly one
//!      response per message that is not a well-formed notification, in message order.
//!    - **Protocol version negotiation**: `negotiate_protocol_version` ALWAYS returns a version
//!      in `SUPPORTED_PROTOCOL_VERSIONS`, echoing the client's version iff supported and falling
//!      back to `DEFAULT_PROTOCOL_VERSION` otherwise.
//!
//! Not modeled: JSON parsing (malformed JSON, non-object messages, and id recovery from an
//! object that is not a valid envelope), the empty batch, and the tools themselves.

use vstd::prelude::*;

verus! {

// ---------------------------------------------------------------------------
// Part 1: CappedLineReader bounded framing, chunk invariance, and CRLF trimming
// ---------------------------------------------------------------------------

/// Result of reading a single newline-delimited frame (`rpc.rs::LineRead`).
pub enum LineRead {
    Line(Vec<u8>),
    TooLong,
    Eof,
}

/// View helper converting `Vec<Vec<u8>>` to `Seq<Seq<u8>>`.
pub open spec fn chunks_view(chunks: &Vec<Vec<u8>>) -> Seq<Seq<u8>> {
    Seq::new(chunks@.len(), |i: int| chunks@[i]@)
}

/// Concatenation of the first `k` chunks (`chunks[0] + ... + chunks[k - 1]`).
pub open spec fn flatten_prefix(cv: Seq<Seq<u8>>, k: int) -> Seq<u8>
    decreases k,
{
    if k <= 0 {
        Seq::empty()
    } else {
        flatten_prefix(cv, k - 1) + cv[k - 1]
    }
}

/// Full flattened byte stream across all chunks.
pub open spec fn flatten_chunks(cv: Seq<Seq<u8>>) -> Seq<u8> {
    flatten_prefix(cv, cv.len() as int)
}

/// Well-formed cursor `(chunk_idx, byte_off)` into a chunked stream `cv`.
pub open spec fn cursor_wf(cv: Seq<Seq<u8>>, chunk_idx: usize, byte_off: usize) -> bool {
    (chunk_idx as int) <= cv.len()
    && ((chunk_idx as int) < cv.len() ==> (byte_off as int) <= cv[chunk_idx as int].len())
    && ((chunk_idx as int) == cv.len() ==> byte_off == 0)
}

/// Flattened byte offset corresponding to cursor `(chunk_idx, byte_off)`.
pub open spec fn flat_pos(cv: Seq<Seq<u8>>, chunk_idx: usize, byte_off: usize) -> int {
    flatten_prefix(cv, chunk_idx as int).len() + byte_off as int
}

/// Smallest index `>= pos` where `stream[idx] == b'\n'`, or `stream.len()` if none exists.
pub open spec fn first_nl_from(stream: Seq<u8>, pos: int) -> int
    decreases stream.len() - pos,
{
    if pos < 0 || pos >= stream.len() {
        stream.len() as int
    } else if stream[pos] == b'\n' {
        pos
    } else {
        first_nl_from(stream, pos + 1)
    }
}

/// Exact raw byte slice of the next newline-delimited line starting at `pos`
/// (including the terminating `\n` if present, or running through EOF if not).
pub open spec fn next_raw_line(stream: Seq<u8>, pos: int) -> Seq<u8> {
    if pos >= stream.len() {
        Seq::empty()
    } else {
        let nl = first_nl_from(stream, pos);
        let end = if nl < stream.len() { nl + 1 } else { stream.len() as int };
        stream.subrange(pos, end)
    }
}

/// Pure specification of `rpc.rs::trim_newline`:
/// strips trailing `\n`, and strips preceding `\r` IF AND ONLY IF `\n` was present.
pub open spec fn trim_crlf_spec(raw: Seq<u8>) -> Seq<u8> {
    if raw.len() >= 1 && raw[raw.len() - 1] == b'\n' {
        let without_lf = raw.drop_last();
        if without_lf.len() >= 1 && without_lf[without_lf.len() - 1] == b'\r' {
            without_lf.drop_last()
        } else {
            without_lf
        }
    } else {
        raw
    }
}

proof fn lemma_flatten_prefix_len_mono(cv: Seq<Seq<u8>>, a: int, b: int)
    requires
        0 <= a <= b <= cv.len(),
    ensures
        flatten_prefix(cv, a).len() <= flatten_prefix(cv, b).len(),
    decreases b - a,
{
    if a < b {
        lemma_flatten_prefix_len_mono(cv, a, b - 1);
    }
}

proof fn lemma_flatten_prefix_subrange(cv: Seq<Seq<u8>>, k: int)
    requires
        0 <= k <= cv.len(),
    ensures
        flatten_prefix(cv, k).len() <= flatten_chunks(cv).len(),
        flatten_chunks(cv).subrange(0, flatten_prefix(cv, k).len() as int) =~= flatten_prefix(cv, k),
    decreases cv.len() - k,
{
    if k == cv.len() {
        assert(flatten_chunks(cv) =~= flatten_prefix(cv, k));
    } else {
        lemma_flatten_prefix_subrange(cv, k + 1);
        let p_k = flatten_prefix(cv, k);
        let p_k1 = flatten_prefix(cv, k + 1);
        assert(p_k1 =~= p_k + cv[k]);
        assert(p_k1.subrange(0, p_k.len() as int) =~= p_k);
        assert(flatten_chunks(cv).subrange(0, p_k.len() as int)
            =~= flatten_chunks(cv).subrange(0, p_k1.len() as int).subrange(0, p_k.len() as int));
    }
}

proof fn lemma_flatten_chunk_slice(cv: Seq<Seq<u8>>, c: int)
    requires
        0 <= c < cv.len(),
    ensures
        flatten_prefix(cv, c).len() + cv[c].len() <= flatten_chunks(cv).len(),
        flatten_chunks(cv).subrange(
            flatten_prefix(cv, c).len() as int,
            (flatten_prefix(cv, c).len() + cv[c].len()) as int,
        ) =~= cv[c],
{
    lemma_flatten_prefix_subrange(cv, c + 1);
    let base = flatten_prefix(cv, c).len() as int;
    let p_c1 = flatten_prefix(cv, c + 1);
    assert(p_c1 =~= flatten_prefix(cv, c) + cv[c]);
    assert(p_c1.subrange(base, base + cv[c].len()) =~= cv[c]);
    assert(flatten_chunks(cv).subrange(base, base + cv[c].len())
        =~= flatten_chunks(cv).subrange(0, p_c1.len() as int).subrange(base, base + cv[c].len()));
}

proof fn lemma_first_nl_from_char(stream: Seq<u8>, pos: int, k: int)
    requires
        0 <= pos <= k <= stream.len(),
        forall|j: int| pos <= j < k ==> stream[j] != b'\n',
        k == stream.len() || stream[k] == b'\n',
    ensures
        first_nl_from(stream, pos) == k,
    decreases k - pos,
{
    if pos == k {
    } else {
        assert(stream[pos] != b'\n');
        lemma_first_nl_from_char(stream, pos + 1, k);
    }
}

/// Verified CRLF trimmer mirroring `rpc.rs::trim_newline`.
///
/// Proves:
/// - Output equals `trim_crlf_spec(old(buf)@)` and `final(buf)@.len() <= old(buf)@.len()`.
/// - Trailing `\r` is stripped IF AND ONLY IF trailing `\n` was present!
pub fn trim_newline(buf: &mut Vec<u8>)
    ensures
        final(buf)@ =~= trim_crlf_spec(old(buf)@),
        final(buf)@.len() <= old(buf)@.len(),
        (old(buf)@.len() == 0 || old(buf)@.last() != b'\n') ==> (final(buf)@ =~= old(buf)@),
        (old(buf)@.len() >= 2
            && old(buf)@[old(buf)@.len() - 2] == b'\r'
            && old(buf)@[old(buf)@.len() - 1] == b'\n')
            ==> (final(buf)@ =~= old(buf)@.subrange(0, old(buf)@.len() - 2)),
{
    let n = buf.len();
    if n >= 1 && buf[n - 1] == b'\n' {
        let _ = buf.pop();
        let m = buf.len();
        if m >= 1 && buf[m - 1] == b'\r' {
            let _ = buf.pop();
        }
    }
}

/// Find the first `b'\n'` in `chunk[start..]` returning its offset relative to `start`.
fn find_nl_from(chunk: &Vec<u8>, start: usize) -> (rel: Option<usize>)
    requires
        start <= chunk@.len(),
    ensures
        match rel {
            Some(r) => {
                start + r < chunk@.len()
                && chunk@[(start + r) as int] == b'\n'
                && (forall|k: int| start as int <= k < (start + r) as int ==> chunk@[k] != b'\n')
            },
            None => {
                forall|k: int| start as int <= k < chunk@.len() ==> chunk@[k] != b'\n'
            },
        },
{
    let mut i: usize = start;
    while i < chunk.len()
        invariant
            start <= i <= chunk@.len(),
            forall|k: int| start as int <= k < i ==> chunk@[k] != b'\n',
        decreases chunk@.len() - i,
    {
        if chunk[i] == b'\n' {
            return Some(i - start);
        }
        i = i + 1;
    }
    None
}

fn extend_slice(dst: &mut Vec<u8>, src: &Vec<u8>, start: usize, len: usize)
    requires
        start + len <= src@.len(),
        old(dst)@.len() + len <= usize::MAX,
    ensures
        final(dst)@ =~= old(dst)@ + src@.subrange(start as int, (start + len) as int),
{
    let src_len = src.len();
    let mut k: usize = 0;
    while k < len
        invariant
            0 <= k <= len,
            start + len <= src_len,
            src_len == src@.len(),
            old(dst)@.len() + len <= usize::MAX,
            dst@ =~= old(dst)@ + src@.subrange(start as int, (start + k) as int),
        decreases len - k,
    {
        let b = src[start + k];
        dst.push(b);
        proof {
            assert(src@.subrange(start as int, (start + k + 1) as int)
                =~= src@.subrange(start as int, (start + k) as int).push(b));
        }
        k = k + 1;
    }
}

/// Convert an executable `LineRead` into its canonical abstract observation:
/// `None => Eof`, `Some(None) => TooLong`, `Some(Some(body)) => Line(body)`.
pub open spec fn line_read_view(res: &LineRead) -> Option<Option<Seq<u8>>> {
    match res {
        LineRead::Eof => None,
        LineRead::TooLong => Some(None),
        LineRead::Line(body) => Some(Some(body@)),
    }
}

/// Pure specification of `read_line_capped`'s observable outcome as a function ONLY of
/// the flattened byte stream `flat`, starting position `pos`, and `max_bytes`.
pub open spec fn expected_line_read_bytes(
    flat: Seq<u8>,
    pos: int,
    max_bytes: usize,
) -> Option<Option<Seq<u8>>> {
    if pos >= flat.len() {
        None
    } else {
        let raw = next_raw_line(flat, pos);
        if raw.len() <= max_bytes {
            Some(Some(trim_crlf_spec(raw)))
        } else {
            Some(None)
        }
    }
}

/// Verified `CappedLineReader::read_line_capped` over arbitrary chunk boundaries
/// (`rpc.rs:53-98`).
///
/// Proves ALL THREE framing invariants:
/// 1. **Strict bounded memory**: `buf.len() <= max_bytes` at EVERY loop step, and
///    `overflow ==> buf.len() == 0` (no unbounded allocation on oversized lines).
/// 2. **Exact drain recovery**: in BOTH `Line` and `TooLong`, the cursor advances by
///    exact `next_raw_line(flat, start_pos).len()`, leaving the stream positioned at the
///    first byte of the next line.
/// 3. **Chunk-split invariance**: `line_read_view(&res) == expected_line_read_bytes(flat, start_pos, max_bytes)`
///    — the returned `LineRead` depends ONLY on `flatten_chunks(chunks_view(chunks))` and `start_pos`!
pub fn read_line_capped(
    chunks: &Vec<Vec<u8>>,
    chunk_idx: &mut usize,
    byte_off: &mut usize,
    max_bytes: usize,
) -> (res: LineRead)
    requires
        cursor_wf(chunks_view(chunks), *old(chunk_idx), *old(byte_off)),
    ensures
        cursor_wf(chunks_view(chunks), *final(chunk_idx), *final(byte_off)),
        ({
            let cv = chunks_view(chunks);
            let flat = flatten_chunks(cv);
            let start_pos = flat_pos(cv, *old(chunk_idx), *old(byte_off));
            let end_pos = flat_pos(cv, *final(chunk_idx), *final(byte_off));
            let raw = next_raw_line(flat, start_pos);
            line_read_view(&res) == expected_line_read_bytes(flat, start_pos, max_bytes)
            && if start_pos == flat.len() {
                (match res { LineRead::Eof => true, _ => false }) && end_pos == start_pos
            } else {
                end_pos == start_pos + raw.len()
                && if raw.len() <= max_bytes {
                    match res {
                        LineRead::Line(body) => body@ =~= trim_crlf_spec(raw) && body@.len() <= max_bytes,
                        _ => false,
                    }
                } else {
                    match res { LineRead::TooLong => true, _ => false }
                }
            }
        }),
{
    let ghost cv = chunks_view(chunks);
    let ghost flat = flatten_chunks(cv);
    let ghost start_pos = flat_pos(cv, *chunk_idx, *byte_off);

    let mut buf: Vec<u8> = Vec::new();
    let mut overflow: bool = false;
    let mut saw_any: bool = false;
    let ghost mut consumed: int = 0;

    proof {
        lemma_flatten_prefix_subrange(cv, (*chunk_idx) as int);
        if (*chunk_idx as int) < cv.len() {
            lemma_flatten_chunk_slice(cv, (*chunk_idx) as int);
        }
        assert(0 <= start_pos <= flat.len());
    }

    while *chunk_idx < chunks.len()
        invariant
            cv == chunks_view(chunks),
            flat == flatten_chunks(cv),
            start_pos == flat_pos(cv, *old(chunk_idx), *old(byte_off)),
            cursor_wf(cv, *chunk_idx, *byte_off),
            0 <= start_pos <= flat.len(),
            consumed >= 0,
            start_pos + consumed == flat_pos(cv, *chunk_idx, *byte_off),
            start_pos + consumed <= flat.len(),
            // Zero newlines in the already-consumed prefix of the current line:
            forall|j: int| start_pos <= j < start_pos + consumed ==> flat[j] != b'\n',
            // STRICT BOUNDED MEMORY INVARIANT:
            buf@.len() <= max_bytes,
            overflow <==> (consumed > max_bytes as int),
            overflow ==> buf@.len() == 0,
            !overflow ==> buf@ =~= flat.subrange(start_pos, start_pos + consumed),
            saw_any <==> (consumed > 0),
        decreases chunks@.len() - *chunk_idx,
    {
        let c = *chunk_idx;
        let off = *byte_off;
        let chunk = &chunks[c];

        proof {
            lemma_flatten_chunk_slice(cv, c as int);
        }

        if off == chunk.len() {
            let ghost p_c = flatten_prefix(cv, c as int);
            let ghost p_c1 = flatten_prefix(cv, (c + 1) as int);
            proof {
                assert(p_c1 =~= p_c + cv[c as int]);
                assert(p_c1.len() == p_c.len() + cv[c as int].len());
            }
            *chunk_idx = c + 1;
            *byte_off = 0;
            continue;
        }

        saw_any = true;
        let ghost base = flatten_prefix(cv, c as int).len() as int;
        let ghost avail_len = chunk@.len() - off;
        proof {
            assert(start_pos + consumed == base + off as int);
            assert(flat.subrange(base, base + chunk@.len()) =~= chunk@);
            assert forall|k: int| 0 <= k < chunk@.len() implies flat[base + k] == chunk@[k] by {
                assert(flat.subrange(base, base + chunk@.len())[k] == chunk@[k]);
            };
        }

        match find_nl_from(chunk, off) {
            Some(rel) => {
                let take = rel + 1;
                let ghost nl_flat = start_pos + consumed + rel as int;
                proof {
                    assert(flat[nl_flat] == chunk@[(off + rel) as int]);
                    assert(flat[nl_flat] == b'\n');
                    assert forall|j: int| start_pos <= j < nl_flat implies flat[j] != b'\n' by {
                        if j >= start_pos + consumed {
                            let idx_in_chunk = (off as int) + (j - (start_pos + consumed));
                            assert(flat[j] == chunk@[idx_in_chunk]);
                        }
                    };
                    lemma_first_nl_from_char(flat, start_pos, nl_flat);
                    assert(first_nl_from(flat, start_pos) == nl_flat);
                    assert(next_raw_line(flat, start_pos) =~= flat.subrange(start_pos, nl_flat + 1));
                    assert(next_raw_line(flat, start_pos).len() == consumed + take as int);
                }

                // Advance cursor cleanly past `\n` (in BOTH `Line` and `TooLong`!).
                let new_off = off + take;
                if new_off == chunk.len() {
                    let ghost p_c1 = flatten_prefix(cv, (c + 1) as int);
                    proof {
                        assert(p_c1 =~= flatten_prefix(cv, c as int) + cv[c as int]);
                    }
                    *chunk_idx = c + 1;
                    *byte_off = 0;
                } else {
                    *byte_off = new_off;
                }

                proof {
                    assert(start_pos < flat.len());
                    assert(flat_pos(cv, *chunk_idx, *byte_off) == nl_flat + 1);
                    assert(flat_pos(cv, *chunk_idx, *byte_off) == start_pos + next_raw_line(flat, start_pos).len());
                }

                if !overflow && take <= max_bytes - buf.len() {
                    extend_slice(&mut buf, chunk, off, take);
                    proof {
                        assert(chunk@.subrange(off as int, (off + take) as int)
                            =~= flat.subrange(start_pos + consumed, nl_flat + 1));
                        assert(buf@ =~= flat.subrange(start_pos, nl_flat + 1));
                        assert(buf@ =~= next_raw_line(flat, start_pos));
                        assert(buf@.len() <= max_bytes);
                        assert(next_raw_line(flat, start_pos).len() <= max_bytes);
                    }
                    trim_newline(&mut buf);
                    return LineRead::Line(buf);
                } else {
                    proof {
                        assert(next_raw_line(flat, start_pos).len() > max_bytes);
                    }
                    return LineRead::TooLong;
                }
            },
            None => {
                let len = chunk.len() - off;
                proof {
                    assert(len > 0);
                    assert forall|j: int| start_pos <= j < start_pos + consumed + len as int
                        implies flat[j] != b'\n'
                    by {
                        if j >= start_pos + consumed {
                            let idx_in_chunk = (off as int) + (j - (start_pos + consumed));
                            assert(flat[j] == chunk@[idx_in_chunk]);
                        }
                    };
                }

                if !overflow && len <= max_bytes - buf.len() {
                    extend_slice(&mut buf, chunk, off, len);
                    proof {
                        assert(chunk@.subrange(off as int, (off + len) as int)
                            =~= flat.subrange(start_pos + consumed, start_pos + consumed + len as int));
                        assert(buf@ =~= flat.subrange(start_pos, start_pos + consumed + len as int));
                    }
                } else if !overflow {
                    overflow = true;
                    buf = Vec::new();
                }

                let ghost p_c1 = flatten_prefix(cv, (c + 1) as int);
                proof {
                    assert(p_c1 =~= flatten_prefix(cv, c as int) + cv[c as int]);
                    consumed = consumed + len as int;
                }
                *chunk_idx = c + 1;
                *byte_off = 0;
            },
        }
    }

    // Reached EOF (`*chunk_idx == chunks.len()`).
    proof {
        assert(start_pos + consumed == flat.len());
    }

    if !saw_any {
        proof {
            assert(consumed == 0);
            assert(start_pos == flat.len());
        }
        return LineRead::Eof;
    }

    proof {
        lemma_first_nl_from_char(flat, start_pos, flat.len() as int);
        assert(next_raw_line(flat, start_pos) =~= flat.subrange(start_pos, flat.len() as int));
        assert(next_raw_line(flat, start_pos).len() == consumed);
    }

    if overflow {
        LineRead::TooLong
    } else {
        trim_newline(&mut buf);
        LineRead::Line(buf)
    }
}

/// Spec-level chunk-split invariance lemma: any two chunkings `cv1` and `cv2` with identical
/// flattened byte stream share identical `next_raw_line` and `expected_line_read_bytes`.
pub proof fn lemma_chunk_split_invariance(
    cv1: Seq<Seq<u8>>,
    cv2: Seq<Seq<u8>>,
    pos: int,
    max_bytes: usize,
)
    requires
        flatten_chunks(cv1) =~= flatten_chunks(cv2),
    ensures
        next_raw_line(flatten_chunks(cv1), pos) =~= next_raw_line(flatten_chunks(cv2), pos),
        expected_line_read_bytes(flatten_chunks(cv1), pos, max_bytes)
            == expected_line_read_bytes(flatten_chunks(cv2), pos, max_bytes),
{
}

/// End-to-end executable chunk-split invariance theorem:
/// running `read_line_capped` on ANY two chunkings `chunks1` and `chunks2` with the same
/// flattened byte stream and the same starting flat position produces the EXACT same
/// `LineRead` outcome AND advances both cursors to the EXACT same flat position!
pub fn read_line_capped_chunk_split_invariant(
    chunks1: &Vec<Vec<u8>>,
    c1: &mut usize,
    b1: &mut usize,
    chunks2: &Vec<Vec<u8>>,
    c2: &mut usize,
    b2: &mut usize,
    max_bytes: usize,
) -> (pair: (LineRead, LineRead))
    requires
        cursor_wf(chunks_view(chunks1), *old(c1), *old(b1)),
        cursor_wf(chunks_view(chunks2), *old(c2), *old(b2)),
        flatten_chunks(chunks_view(chunks1)) =~= flatten_chunks(chunks_view(chunks2)),
        flat_pos(chunks_view(chunks1), *old(c1), *old(b1))
            == flat_pos(chunks_view(chunks2), *old(c2), *old(b2)),
    ensures
        line_read_view(&pair.0) == line_read_view(&pair.1),
        flat_pos(chunks_view(chunks1), *final(c1), *final(b1))
            == flat_pos(chunks_view(chunks2), *final(c2), *final(b2)),
{
    let ghost start_pos = flat_pos(chunks_view(chunks1), *c1, *b1);
    let r1 = read_line_capped(chunks1, c1, b1, max_bytes);
    let r2 = read_line_capped(chunks2, c2, b2, max_bytes);
    proof {
        lemma_chunk_split_invariance(
            chunks_view(chunks1),
            chunks_view(chunks2),
            start_pos,
            max_bytes,
        );
    }
    (r1, r2)
}

// ---------------------------------------------------------------------------
// Part 2: MCP JSON-RPC 2.0 dispatch invariants & protocol version negotiation
// ---------------------------------------------------------------------------

/// Canonical MCP protocol version tags mirroring `server.rs::SUPPORTED_PROTOCOL_VERSIONS`.
pub const PROTO_2025_03_26: u64 = 20250326;
pub const PROTO_2024_11_05: u64 = 20241105;
pub const PROTO_2025_06_18: u64 = 20250618;
/// Fallback protocol version mirroring `server.rs::DEFAULT_PROTOCOL_VERSION`.
pub const DEFAULT_PROTOCOL_VERSION: u64 = PROTO_2025_06_18;

/// JSON-RPC 2.0 standard error codes mirroring `rpc.rs`.
pub const CODE_INVALID_REQUEST: i32 = -32600;
pub const CODE_METHOD_NOT_FOUND: i32 = -32601;
pub const CODE_INVALID_PARAMS: i32 = -32602;

/// Pure membership predicate for `SUPPORTED_PROTOCOL_VERSIONS`.
pub open spec fn is_supported_protocol(v: u64) -> bool {
    v == PROTO_2025_03_26 || v == PROTO_2024_11_05 || v == PROTO_2025_06_18
}

/// Verified protocol version negotiation mirroring `server.rs::negotiate_version`.
///
/// Proves:
/// 1. Always returns a version in `SUPPORTED_PROTOCOL_VERSIONS`.
/// 2. Echoes the client's requested version iff it is supported; otherwise returns
///    `DEFAULT_PROTOCOL_VERSION`.
pub fn negotiate_protocol_version(requested: Option<u64>) -> (ver: u64)
    ensures
        is_supported_protocol(ver),
        match requested {
            Some(r) if is_supported_protocol(r) => ver == r,
            _ => ver == DEFAULT_PROTOCOL_VERSION,
        },
{
    match requested {
        Some(r) => {
            if r == PROTO_2025_03_26 || r == PROTO_2024_11_05 || r == PROTO_2025_06_18 {
                r
            } else {
                DEFAULT_PROTOCOL_VERSION
            }
        },
        None => DEFAULT_PROTOCOL_VERSION,
    }
}

/// RPC methods dispatched by `server.rs::dispatch`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RpcMethod {
    Initialize,
    NotificationsInitialized,
    NotificationsCancelled,
    Ping,
    ToolsList,
    ToolsCall,
    Unknown,
}

/// Whether `method` is a pure server-side notification method (`notifications/*`).
pub open spec fn is_notification_method(m: RpcMethod) -> bool {
    m == RpcMethod::NotificationsInitialized || m == RpcMethod::NotificationsCancelled
}

/// Model of an incoming parsed JSON-RPC 2.0 request/notification envelope.
#[derive(Clone, Copy)]
pub struct RpcRequest {
    /// `None` denotes a JSON-RPC notification (absent `id` field); `Some(id)` denotes a request.
    pub id: Option<u64>,
    /// Whether a present `id` is a string, number, or `null`.
    pub id_type_valid: bool,
    pub jsonrpc_is_2_0: bool,
    pub method_present: bool,
    pub method: RpcMethod,
    pub requested_protocol: Option<u64>,
    pub params_valid: bool,
    pub args_is_object: bool,
    pub tool_name_nonempty: bool,
    pub tool_exists: bool,
    pub tool_succeeded: bool,
}

/// Typed success payload for MCP responses.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RpcResultPayload {
    Initialize { protocol_version: u64 },
    Empty,
    ToolsList,
    ToolCall { is_error: bool },
}

/// Outgoing JSON-RPC 2.0 response envelope (`rpc.rs::RpcResponse`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RpcResponse {
    pub id: Option<u64>,
    pub result: Option<RpcResultPayload>,
    pub error: Option<i32>,
}

/// Verified JSON-RPC 2.0 response constructors enforcing result-XOR-error.
fn rpc_ok(id: Option<u64>, payload: RpcResultPayload) -> (resp: RpcResponse)
    ensures
        resp.id == id,
        resp.result == Some(payload),
        resp.error.is_none(),
        resp.result.is_some() != resp.error.is_some(),
{
    RpcResponse {
        id,
        result: Some(payload),
        error: None,
    }
}

fn rpc_err(id: Option<u64>, code: i32) -> (resp: RpcResponse)
    ensures
        resp.id == id,
        resp.result.is_none(),
        resp.error == Some(code),
        resp.result.is_some() != resp.error.is_some(),
{
    RpcResponse {
        id,
        result: None,
        error: Some(code),
    }
}

/// Verified MCP JSON-RPC 2.0 dispatcher mirroring `server.rs::Session::dispatch`.
///
/// Proves:
/// 1. **Exact silence**: `req.id.is_none() <==> resp.is_none()` across ALL methods.
/// 2. **Exact ID-echo & strict result-XOR-error** for every request.
/// 3. **Notification methods sent as requests are errors**, not silently dropped.
/// 4. **Initialize protocol negotiation soundness**.
pub fn dispatch_rpc(req: &RpcRequest) -> (resp: Option<RpcResponse>)
    ensures
        req.id.is_none() <==> resp.is_none(),
        req.id.is_some() ==> (
            resp.unwrap().id == req.id
            && (resp.unwrap().result.is_some() != resp.unwrap().error.is_some())
        ),
        (req.id.is_some() && is_notification_method(req.method)) ==> (
            resp.unwrap().error == Some(CODE_METHOD_NOT_FOUND)
        ),
        (req.id.is_some() && req.method == RpcMethod::Initialize) ==> (
            match resp {
                Some(RpcResponse {
                    result: Some(RpcResultPayload::Initialize { protocol_version }),
                    error: None,
                    ..
                }) => is_supported_protocol(protocol_version),
                _ => false,
            }
        ),
{
    if req.id.is_none() {
        return None;
    }
    Some(match req.method {
        RpcMethod::Initialize => {
            let ver = negotiate_protocol_version(req.requested_protocol);
            rpc_ok(req.id, RpcResultPayload::Initialize { protocol_version: ver })
        },
        RpcMethod::Ping => rpc_ok(req.id, RpcResultPayload::Empty),
        RpcMethod::ToolsList => rpc_ok(req.id, RpcResultPayload::ToolsList),
        RpcMethod::ToolsCall => {
            if !req.params_valid || !req.args_is_object || !req.tool_name_nonempty
                || !req.tool_exists {
                rpc_err(req.id, CODE_INVALID_PARAMS)
            } else {
                rpc_ok(req.id, RpcResultPayload::ToolCall { is_error: !req.tool_succeeded })
            }
        },
        RpcMethod::NotificationsInitialized | RpcMethod::NotificationsCancelled
        | RpcMethod::Unknown => rpc_err(req.id, CODE_METHOD_NOT_FOUND),
    })
}

/// A message that must not be answered: no `id`, and an otherwise valid envelope.
pub open spec fn is_well_formed_notification(req: RpcRequest) -> bool {
    req.id.is_none() && req.jsonrpc_is_2_0 && req.method_present
}

/// Id a response to `req` must carry.
pub open spec fn echoed_id(req: RpcRequest) -> Option<u64> {
    if req.id_type_valid { req.id } else { None }
}

/// Verified envelope checks mirroring `server.rs::Session::handle_message` after parsing.
pub fn handle_message(req: &RpcRequest, in_batch: bool) -> (resp: Option<RpcResponse>)
    ensures
        resp.is_none() <==> is_well_formed_notification(*req),
        resp.is_some() ==> (
            resp.unwrap().id == echoed_id(*req)
            && (resp.unwrap().result.is_some() != resp.unwrap().error.is_some())
        ),
        (in_batch && req.method == RpcMethod::Initialize && resp.is_some())
            ==> resp.unwrap().error.is_some(),
{
    if req.id.is_some() && !req.id_type_valid {
        return Some(rpc_err(None, CODE_INVALID_REQUEST));
    }
    if !req.jsonrpc_is_2_0 || !req.method_present {
        return Some(rpc_err(req.id, CODE_INVALID_REQUEST));
    }
    if in_batch && req.id.is_some() {
        if let RpcMethod::Initialize = req.method {
            return Some(rpc_err(req.id, CODE_INVALID_REQUEST));
        }
    }
    dispatch_rpc(req)
}

/// Batch gate mirroring the version check in `server.rs::Session::handle_batch`.
pub fn batch_allowed(negotiated: Option<u64>) -> (ok: bool)
    ensures
        ok <==> negotiated == Some(PROTO_2025_03_26),
{
    match negotiated {
        Some(v) => v == PROTO_2025_03_26,
        None => false,
    }
}

/// Ids of the responses owed for a batch, in message order.
pub open spec fn expected_batch_ids(messages: Seq<RpcRequest>) -> Seq<Option<u64>>
    decreases messages.len(),
{
    if messages.len() == 0 {
        Seq::empty()
    } else {
        let before = expected_batch_ids(messages.drop_last());
        if is_well_formed_notification(messages.last()) {
            before
        } else {
            before.push(echoed_id(messages.last()))
        }
    }
}

/// Verified batch loop mirroring `server.rs::Session::handle_batch` (which writes each
/// response as it is produced instead of collecting them).
pub fn handle_batch(messages: &Vec<RpcRequest>) -> (responses: Vec<RpcResponse>)
    ensures
        responses@.map_values(|r: RpcResponse| r.id) == expected_batch_ids(messages@),
{
    let mut responses: Vec<RpcResponse> = Vec::new();
    let mut i: usize = 0;
    proof {
        assert(messages@.take(0) =~= Seq::<RpcRequest>::empty());
        assert(responses@.map_values(|r: RpcResponse| r.id) =~= Seq::<Option<u64>>::empty());
    }
    while i < messages.len()
        invariant
            i <= messages.len(),
            responses@.map_values(|r: RpcResponse| r.id)
                == expected_batch_ids(messages@.take(i as int)),
        decreases messages.len() - i,
    {
        let ghost before = responses@;
        let resp = handle_message(&messages[i], true);
        proof {
            let next = messages@.take(i + 1);
            assert(next.drop_last() =~= messages@.take(i as int));
            assert(next.last() == messages@[i as int]);
        }
        if let Some(r) = resp {
            responses.push(r);
            proof {
                assert(responses@.map_values(|r: RpcResponse| r.id)
                    =~= before.map_values(|r: RpcResponse| r.id).push(r.id));
            }
        }
        i += 1;
    }
    proof {
        assert(messages@.take(messages@.len() as int) =~= messages@);
    }
    responses
}

} // verus!
