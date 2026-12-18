//! Hardened newline-delimited JSON-RPC 2.0 wire codec and bounded line reader.

use std::io::{self, BufRead, Write};

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;

/// JSON-RPC 2.0 Parse error (malformed JSON or oversized line).
pub const CODE_PARSE: i32 = -32700;
/// JSON-RPC 2.0 Invalid Request (batch arrays, wrong `jsonrpc` version, non-object envelope).
pub const CODE_INVALID_REQUEST: i32 = -32600;
/// JSON-RPC 2.0 Method not found (unknown RPC method or unknown MCP tool).
pub const CODE_METHOD_NOT_FOUND: i32 = -32601;
/// JSON-RPC 2.0 Invalid params (malformed method params or non-object tool arguments).
pub const CODE_INVALID_PARAMS: i32 = -32602;
/// JSON-RPC 2.0 Internal error.
pub const CODE_INTERNAL: i32 = -32603;

/// Maximum permitted byte length of a single JSON-RPC line (4 MiB).
pub const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

/// Result of reading a single line from [`CappedLineReader`].
#[derive(Debug, PartialEq, Eq)]
pub enum LineRead {
    /// Complete line with trailing `\n` (and optional `\r`) stripped.
    Line(Vec<u8>),
    /// Line exceeded [`MAX_LINE_BYTES`]; remainder through `\n` was drained cleanly.
    TooLong,
    /// Underlying stream reached EOF with no pending bytes.
    Eof,
}

/// Bounded newline-delimited line reader that enforces [`MAX_LINE_BYTES`] (or a
/// custom test cap) without ever allocating more than `max_bytes` on overflow.
pub struct CappedLineReader<R: BufRead> {
    reader: R,
    max_bytes: usize,
}

impl<R: BufRead> CappedLineReader<R> {
    /// Construct a reader enforcing the default 4 MiB [`MAX_LINE_BYTES`] cap.
    pub fn new(reader: R) -> Self {
        Self::with_limit(reader, MAX_LINE_BYTES)
    }

    /// Construct a reader enforcing a custom `max_bytes` limit.
    pub fn with_limit(reader: R, max_bytes: usize) -> Self {
        Self { reader, max_bytes }
    }

    /// Read the next newline-delimited line, draining through `\n` on overflow
    /// so subsequent lines recover cleanly.
    pub fn read_line_capped(&mut self) -> io::Result<LineRead> {
        let mut buf = Vec::new();
        let mut overflow = false;
        let mut saw_any = false;

        loop {
            let available = match self.reader.fill_buf() {
                Ok(slice) => slice,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if available.is_empty() {
                if !saw_any {
                    return Ok(LineRead::Eof);
                }
                if overflow {
                    return Ok(LineRead::TooLong);
                }
                trim_newline(&mut buf);
                return Ok(LineRead::Line(buf));
            }
            saw_any = true;

            if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
                let take = nl_pos + 1;
                if !overflow && buf.len().saturating_add(take) <= self.max_bytes {
                    buf.extend_from_slice(&available[..take]);
                    self.reader.consume(take);
                    trim_newline(&mut buf);
                    return Ok(LineRead::Line(buf));
                }
                // Oversized: drain through the newline so the next message starts cleanly.
                self.reader.consume(take);
                return Ok(LineRead::TooLong);
            }

            let len = available.len();
            if !overflow && buf.len().saturating_add(len) <= self.max_bytes {
                buf.extend_from_slice(available);
            } else if !overflow {
                overflow = true;
                buf = Vec::new();
            }
            self.reader.consume(len);
        }
    }
}

fn trim_newline(buf: &mut Vec<u8>) {
    if buf.last() == Some(&b'\n') {
        buf.pop();
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
    }
}

/// Deserialize an optional JSON field while distinguishing absent from explicit `null`.
fn deserialize_present_raw<'de, D>(deserializer: D) -> Result<Option<Box<RawValue>>, D::Error>
where
    D: Deserializer<'de>,
{
    Box::<RawValue>::deserialize(deserializer).map(Some)
}

/// Incoming JSON-RPC 2.0 request or notification envelope.
#[derive(Debug, Deserialize)]
pub struct RpcRequest {
    #[serde(default)]
    pub jsonrpc: String,
    #[serde(default, deserialize_with = "deserialize_present_raw")]
    pub id: Option<Box<RawValue>>,
    #[serde(default)]
    pub method: String,
    #[serde(default, deserialize_with = "deserialize_present_raw")]
    pub params: Option<Box<RawValue>>,
}

impl RpcRequest {
    /// Report whether this message omitted `id` (a JSON-RPC notification that must
    /// never receive a response).
    pub fn is_notification(&self) -> bool {
        self.id.is_none()
    }
}

/// JSON-RPC 2.0 error object.
#[derive(Debug, Serialize)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
}

/// Outgoing JSON-RPC 2.0 response envelope.
#[derive(Debug, Serialize)]
pub struct RpcResponse {
    pub jsonrpc: &'static str,
    pub id: Box<RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl RpcResponse {
    /// Construct a success response echoing `id` (or `null` if absent).
    pub fn ok(id: Option<&RawValue>, result: serde_json::Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id: clone_id_or_null(id),
            result: Some(result),
            error: None,
        }
    }

    /// Construct an error response echoing `id` (or `null` if absent).
    pub fn err(id: Option<&RawValue>, code: i32, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id: clone_id_or_null(id),
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
            }),
        }
    }
}

fn clone_id_or_null(id: Option<&RawValue>) -> Box<RawValue> {
    if let Some(raw) = id {
        raw.to_owned()
    } else {
        // "null" is guaranteed valid JSON; RawValue::from_string cannot fail here.
        RawValue::from_string("null".to_string()).unwrap_or_else(|_| unreachable!())
    }
}

/// Report whether `line` represents a valid JSON batch array (`[...]`).
pub fn is_batch_array(line: &[u8]) -> bool {
    let first = line
        .iter()
        .copied()
        .find(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'));
    if first != Some(b'[') {
        return false;
    }
    serde_json::from_slice::<Vec<serde_json::Value>>(line).is_ok()
}

/// Serialize `response` as a single newline-terminated JSON line and flush `writer`.
pub fn write_response<W: Write>(writer: &mut W, response: &RpcResponse) -> io::Result<()> {
    let mut encoded =
        serde_json::to_vec(response).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    encoded.push(b'\n');
    writer.write_all(&encoded)?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn capped_reader_recovers_after_oversized_line() {
        let input = b"short1\n0123456789abcdef\nshort2\r\n";
        let mut reader = CappedLineReader::with_limit(Cursor::new(input), 10);

        assert_eq!(
            reader.read_line_capped().expect("line 1"),
            LineRead::Line(b"short1".to_vec())
        );
        assert_eq!(
            reader.read_line_capped().expect("oversized"),
            LineRead::TooLong
        );
        assert_eq!(
            reader.read_line_capped().expect("line 2"),
            LineRead::Line(b"short2".to_vec())
        );
        assert_eq!(reader.read_line_capped().expect("eof"), LineRead::Eof);
    }

    #[test]
    fn request_distinguishes_absent_id_from_null_id() {
        let notif: RpcRequest =
            serde_json::from_str(r#"{"jsonrpc":"2.0","method":"ping"}"#).expect("notif");
        assert!(notif.is_notification());

        let with_null: RpcRequest =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#)
                .expect("null id");
        assert!(!with_null.is_notification());
        assert_eq!(with_null.id.as_deref().map(RawValue::get), Some("null"));
    }

    #[test]
    fn batch_detection_distinguishes_valid_array_from_broken_json() {
        assert!(is_batch_array(b" [{\"jsonrpc\":\"2.0\"}] "));
        assert!(!is_batch_array(b"[not valid json"));
        assert!(!is_batch_array(b"{\"jsonrpc\":\"2.0\"}"));
    }

    #[test]
    fn capped_reader_drains_multi_chunk_and_handles_eof_without_newline() {
        use std::io::BufReader;

        let input = b"ok1\n0123456789abcdefghijklmnopqrstuvwxyz0123456789\nok2\ntrail";
        let buf_reader = BufReader::with_capacity(8, Cursor::new(input));
        let mut reader = CappedLineReader::with_limit(buf_reader, 10);

        assert_eq!(
            reader.read_line_capped().expect("line 1"),
            LineRead::Line(b"ok1".to_vec())
        );
        assert_eq!(
            reader.read_line_capped().expect("multi-chunk oversized"),
            LineRead::TooLong
        );
        assert_eq!(
            reader.read_line_capped().expect("line 2"),
            LineRead::Line(b"ok2".to_vec())
        );
        // Trailing line terminated by EOF without '\n'.
        assert_eq!(
            reader.read_line_capped().expect("eof line"),
            LineRead::Line(b"trail".to_vec())
        );
        assert_eq!(reader.read_line_capped().expect("eof"), LineRead::Eof);

        // Oversized line terminated by EOF without '\n'.
        let oversized_eof = b"0123456789abcdef0123456789";
        let buf_reader2 = BufReader::with_capacity(8, Cursor::new(oversized_eof));
        let mut reader2 = CappedLineReader::with_limit(buf_reader2, 10);
        assert_eq!(
            reader2.read_line_capped().expect("oversized eof"),
            LineRead::TooLong
        );
        assert_eq!(reader2.read_line_capped().expect("eof 2"), LineRead::Eof);
    }

    #[test]
    fn capped_reader_retries_on_interrupted() {
        use std::io::{BufReader, Read};

        struct InterruptOnceReader<'a> {
            inner: &'a [u8],
            pos: usize,
            interrupted: bool,
        }

        impl Read for InterruptOnceReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if !self.interrupted {
                    self.interrupted = true;
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "EINTR"));
                }
                let rem = &self.inner[self.pos..];
                let n = rem.len().min(buf.len());
                buf[..n].copy_from_slice(&rem[..n]);
                self.pos += n;
                Ok(n)
            }
        }

        let src = InterruptOnceReader {
            inner: b"hello\n",
            pos: 0,
            interrupted: false,
        };
        let mut reader = CappedLineReader::with_limit(BufReader::with_capacity(8, src), 32);
        assert_eq!(
            reader.read_line_capped().expect("retry on EINTR"),
            LineRead::Line(b"hello".to_vec())
        );
        assert_eq!(reader.read_line_capped().expect("eof"), LineRead::Eof);
    }
}
