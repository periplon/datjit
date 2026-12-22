//! Stdio JSON-RPC 2.0 MCP server dispatch loop.

use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::sync::Arc;

use datjit::{CollectingWarningSink, DatjitRuntime, DatjitService};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{json, Map, Value};

use crate::rpc::{
    is_batch_array, write_response, CappedLineReader, LineRead, RpcRequest, RpcResponse,
    CODE_INVALID_PARAMS, CODE_INVALID_REQUEST, CODE_METHOD_NOT_FOUND, CODE_PARSE,
};
use crate::tool::{McpTool, ToolContext, ToolError, ToolRegistry};

/// MCP protocol versions negotiated during `initialize`.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
/// Fallback protocol version returned when the client requests an unknown version.
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";
/// The only supported protocol version with JSON-RPC batches (added in it, removed after it).
const BATCH_PROTOCOL_VERSION: &str = "2025-03-26";
/// Warnings listed individually in one tool result.
const MAX_REPORTED_WARNINGS: usize = 50;

/// Configuration for [`serve`].
#[derive(Debug, Clone)]
pub struct McpOptions {
    /// Server version string advertised in `initialize.serverInfo.version`.
    pub version: String,
}

impl Default for McpOptions {
    fn default() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

/// Run the offline MCP stdio server using the default 4-tool registry
/// (`generate`, `validate`, `inspect`, `sample`).
pub fn serve<R: BufRead, W: Write>(
    reader: R,
    writer: W,
    svc: &DatjitService,
    opts: McpOptions,
) -> io::Result<()> {
    let registry = ToolRegistry::with_default_tools();
    serve_with_registry(reader, writer, svc, &registry, opts)
}

/// Run the MCP stdio server with a custom [`ToolRegistry`] (Open/Closed Principle).
///
/// Generation warnings are returned to the client with the tool result rather than sent to
/// a warning sink configured on `svc`.
pub fn serve_with_registry<R: BufRead, W: Write>(
    reader: R,
    mut writer: W,
    svc: &DatjitService,
    registry: &ToolRegistry,
    opts: McpOptions,
) -> io::Result<()> {
    let mut session = Session {
        svc,
        runtime: DatjitRuntime::new(svc.clone()),
        registry,
        opts,
        protocol: None,
    };
    let mut lines = CappedLineReader::new(reader);

    loop {
        match lines.read_line_capped()? {
            LineRead::Eof => return Ok(()),
            LineRead::TooLong => {
                let resp = RpcResponse::err(None, CODE_PARSE, "request exceeds 4 MiB limit");
                write_response(&mut writer, &resp)?;
            }
            LineRead::Line(line) => {
                if line.iter().all(|b| b.is_ascii_whitespace()) {
                    continue;
                }
                if is_batch_array(&line) {
                    session.handle_batch(&line, &mut writer)?;
                } else if let Some(resp) = session.handle_message(&line, false) {
                    write_response(&mut writer, &resp)?;
                }
            }
        }
    }
}

struct Session<'a> {
    svc: &'a DatjitService,
    runtime: DatjitRuntime,
    registry: &'a ToolRegistry,
    opts: McpOptions,
    /// Version negotiated by `initialize`.
    protocol: Option<&'static str>,
}

impl Session<'_> {
    /// Answer a batch array. Responses are written as they are produced, so a batch never
    /// holds more than one of them in memory.
    fn handle_batch<W: Write>(&mut self, line: &[u8], writer: &mut W) -> io::Result<()> {
        if self.protocol != Some(BATCH_PROTOCOL_VERSION) {
            let resp = RpcResponse::err(
                None,
                CODE_INVALID_REQUEST,
                format!("batch requests require protocol version {BATCH_PROTOCOL_VERSION}"),
            );
            return write_response(writer, &resp);
        }
        let messages: Vec<Box<RawValue>> = serde_json::from_slice(line)?;
        if messages.is_empty() {
            let resp = RpcResponse::err(None, CODE_INVALID_REQUEST, "empty batch");
            return write_response(writer, &resp);
        }

        let mut open = false;
        for message in &messages {
            let Some(resp) = self.handle_message(message.get().as_bytes(), true) else {
                continue;
            };
            writer.write_all(if open { b"," } else { b"[" })?;
            open = true;
            writer.write_all(&serde_json::to_vec(&resp)?)?;
        }
        if open {
            writer.write_all(b"]\n")?;
            writer.flush()?;
        }
        Ok(())
    }

    fn handle_message(&mut self, raw: &[u8], in_batch: bool) -> Option<RpcResponse> {
        let req: RpcRequest = match serde_json::from_slice(raw) {
            Ok(r) => r,
            Err(err) => {
                // Distinguish malformed JSON objects from valid non-object JSON primitives.
                let resp = match serde_json::from_slice::<Value>(raw) {
                    Ok(Value::Object(_)) => RpcResponse::err(
                        recover_id(raw).as_deref(),
                        CODE_INVALID_REQUEST,
                        "invalid request envelope",
                    ),
                    Ok(_) => RpcResponse::err(
                        None,
                        CODE_INVALID_REQUEST,
                        "request must be a JSON object",
                    ),
                    Err(_) => RpcResponse::err(None, CODE_PARSE, format!("parse error: {err}")),
                };
                return Some(resp);
            }
        };

        let id = req.id.as_deref();
        if id.is_some_and(|id| !is_valid_id(id)) {
            return Some(RpcResponse::err(
                None,
                CODE_INVALID_REQUEST,
                "id must be a string, a number, or null",
            ));
        }
        if req.jsonrpc != "2.0" {
            return Some(RpcResponse::err(
                id,
                CODE_INVALID_REQUEST,
                "jsonrpc must be \"2.0\"",
            ));
        }
        if req.method.is_empty() {
            return Some(RpcResponse::err(id, CODE_INVALID_REQUEST, "missing method"));
        }
        if in_batch && req.method == "initialize" && !req.is_notification() {
            return Some(RpcResponse::err(
                id,
                CODE_INVALID_REQUEST,
                "initialize must not be part of a batch",
            ));
        }

        self.dispatch(&req)
    }

    fn dispatch(&mut self, req: &RpcRequest) -> Option<RpcResponse> {
        // Notifications never receive a response; every method is free of side effects
        // without one, so skipping execution is observably identical.
        if req.is_notification() {
            return None;
        }
        let id = req.id.as_deref();
        Some(match req.method.as_str() {
            "initialize" => {
                let version = negotiate_version(req);
                self.protocol = Some(version);
                initialize_result(id, version, &self.opts)
            }
            "ping" => RpcResponse::ok(id, json!({})),
            "tools/list" => RpcResponse::ok(id, json!({ "tools": self.registry.list() })),
            "tools/call" => self.handle_tools_call(req),
            other => RpcResponse::err(
                id,
                CODE_METHOD_NOT_FOUND,
                format!("method not found: {other}"),
            ),
        })
    }

    fn handle_tools_call(&self, req: &RpcRequest) -> RpcResponse {
        let id = req.id.as_deref();
        let invalid = |message: String| RpcResponse::err(id, CODE_INVALID_PARAMS, message);

        let params = match req.params.as_deref() {
            None => ToolCallParams {
                name: String::new(),
                arguments: None,
            },
            Some(raw) => match serde_json::from_str::<ToolCallParams>(raw.get()) {
                Ok(p) => p,
                Err(err) => return invalid(format!("invalid params: {err}")),
            },
        };

        let empty_map = Map::new();
        let args_map = match &params.arguments {
            None | Some(Value::Null) => &empty_map,
            Some(Value::Object(map)) => map,
            Some(_) => return invalid("invalid params: arguments must be an object".into()),
        };

        if params.name.is_empty() {
            return invalid("tools/call: missing tool name".into());
        }
        let Some(tool) = self.registry.get(&params.name) else {
            return invalid(format!("unknown tool: {}", params.name));
        };

        let warnings = Arc::new(CollectingWarningSink::new());
        let service = self.svc.with_warning_sink(warnings.clone());
        let ctx = ToolContext {
            service: &service,
            runtime: &self.runtime,
            warnings: &warnings,
        };
        let outcome =
            check_argument_names(tool.as_ref(), args_map).and_then(|()| tool.call(&ctx, args_map));
        match outcome {
            Ok(text) => tool_result(id, text, &warnings.warnings(), false),
            Err(tool_err) => tool_result(id, tool_err.0, &warnings.warnings(), true),
        }
    }
}

/// JSON-RPC ids are strings, numbers, or `null`.
fn is_valid_id(id: &RawValue) -> bool {
    !matches!(id.get().as_bytes().first(), Some(b'{' | b'[' | b't' | b'f'))
}

/// Usable `id` of an object that is not a valid request envelope.
fn recover_id(raw: &[u8]) -> Option<Box<RawValue>> {
    let mut members: BTreeMap<String, Box<RawValue>> = serde_json::from_slice(raw).ok()?;
    members.remove("id").filter(|id| is_valid_id(id))
}

#[derive(Deserialize)]
struct InitializeParams {
    #[serde(rename = "protocolVersion", default)]
    protocol_version: String,
}

fn negotiate_version(req: &RpcRequest) -> &'static str {
    let requested = req
        .params
        .as_deref()
        .and_then(|raw| serde_json::from_str::<InitializeParams>(raw.get()).ok());
    SUPPORTED_PROTOCOL_VERSIONS
        .iter()
        .copied()
        .find(|v| requested.as_ref().is_some_and(|r| r.protocol_version == *v))
        .unwrap_or(DEFAULT_PROTOCOL_VERSION)
}

fn initialize_result(
    id: Option<&RawValue>,
    version: &'static str,
    opts: &McpOptions,
) -> RpcResponse {
    RpcResponse::ok(
        id,
        json!({
            "protocolVersion": version,
            "capabilities": { "tools": {} },
            "serverInfo": {
                "name": "datjit",
                "version": opts.version,
            }
        }),
    )
}

#[derive(Deserialize)]
struct ToolCallParams {
    #[serde(default)]
    name: String,
    #[serde(default)]
    arguments: Option<Value>,
}

/// Reject arguments a closed (`"additionalProperties": false`) input schema does not list.
fn check_argument_names(tool: &dyn McpTool, args: &Map<String, Value>) -> Result<(), ToolError> {
    let schema = tool.input_schema();
    if schema["additionalProperties"] != Value::Bool(false) {
        return Ok(());
    }
    let known = schema["properties"].as_object();
    let is_known = |name: &str| known.is_some_and(|k| k.contains_key(name));
    let Some(unknown) = args.keys().find(|name| !is_known(name)) else {
        return Ok(());
    };
    let accepted: Vec<&str> = known
        .into_iter()
        .flat_map(|k| k.keys().map(String::as_str))
        .collect();
    Err(ToolError::new(format!(
        "unknown argument {unknown:?} (accepted: {})",
        accepted.join(", ")
    )))
}

fn tool_result(
    id: Option<&RawValue>,
    text: String,
    warnings: &[String],
    is_error: bool,
) -> RpcResponse {
    let mut content = vec![json!({ "type": "text", "text": text })];
    if !warnings.is_empty() {
        let mut note: Vec<String> = warnings
            .iter()
            .take(MAX_REPORTED_WARNINGS)
            .map(|w| format!("warning: {w}"))
            .collect();
        if warnings.len() > MAX_REPORTED_WARNINGS {
            note.push(format!(
                "... and {} more warnings",
                warnings.len() - MAX_REPORTED_WARNINGS
            ));
        }
        content.push(json!({ "type": "text", "text": note.join("\n") }));
    }
    RpcResponse::ok(id, json!({ "content": content, "isError": is_error }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::MAX_LINE_BYTES;
    use crate::tools::MAX_SCHEMA_BYTES;
    use std::io::Cursor;

    const VALID_SCHEMA: &str = "\
domain: mcp_demo
volume:
  User: 2
entities:
  User:
    id: uuid @primary
    name: person.full
    email: email
";

    fn run_script(lines: &[String]) -> Vec<Value> {
        let mut input = String::new();
        for line in lines {
            input.push_str(line);
            input.push('\n');
        }
        let svc = DatjitService::new_default();
        let mut out = Vec::new();
        serve(
            Cursor::new(input.into_bytes()),
            &mut out,
            &svc,
            McpOptions {
                version: "0.1.0-test".into(),
            },
        )
        .expect("serve");
        let text = String::from_utf8(out).expect("utf8");
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<Value>(l).expect("valid json line"))
            .collect()
    }

    #[test]
    fn lifecycle_negotiation_and_notifications() {
        let resps = run_script(&[
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2024-11-05" }
            })
            .to_string(),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "initialize",
                "params": { "protocolVersion": "1999-01-01" }
            })
            .to_string(),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string(),
            json!({ "jsonrpc": "2.0", "method": "notifications/cancelled" }).to_string(),
            json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "validate", "arguments": {} } }).to_string(),
            json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" }).to_string(),
            json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/list" }).to_string(),
        ]);

        assert_eq!(resps.len(), 4, "notifications must produce zero responses");
        assert_eq!(resps[0]["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(resps[0]["result"]["serverInfo"]["name"], "datjit");
        assert_eq!(resps[0]["result"]["serverInfo"]["version"], "0.1.0-test");
        assert_eq!(
            resps[1]["result"]["protocolVersion"],
            DEFAULT_PROTOCOL_VERSION
        );
        assert_eq!(resps[2]["result"], json!({}));

        let tools = resps[3]["result"]["tools"].as_array().expect("tools array");
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(names, vec!["generate", "validate", "inspect", "sample"]);
    }

    #[test]
    fn rpc_error_codes_and_oversized_line_recovery() {
        let mut oversized = String::with_capacity(MAX_LINE_BYTES + 64);
        oversized.push_str("{\"jsonrpc\":\"2.0\",\"id\":99,\"method\":\"ping\",\"pad\":\"");
        oversized.extend(std::iter::repeat_n('x', MAX_LINE_BYTES));
        oversized.push_str("\"}");

        let resps = run_script(&[
            "{not valid json".to_string(),
            r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#.to_string(),
            r#"{"jsonrpc":"1.0","id":2,"method":"ping"}"#.to_string(),
            r#"{"jsonrpc":"2.0","id":3,"method":"no/such"}"#.to_string(),
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"generate","arguments":"bad"}}"#.to_string(),
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"unknown_tool"}}"#.to_string(),
            oversized,
            r#"{"jsonrpc":"2.0","id":6,"method":"ping"}"#.to_string(),
        ]);

        assert_eq!(resps.len(), 8);
        assert_eq!(resps[0]["error"]["code"], CODE_PARSE);
        assert_eq!(resps[0]["id"], Value::Null);

        assert_eq!(resps[1]["error"]["code"], CODE_INVALID_REQUEST);
        assert_eq!(resps[2]["error"]["code"], CODE_INVALID_REQUEST);
        assert_eq!(resps[2]["id"], 2);

        assert_eq!(resps[3]["error"]["code"], CODE_METHOD_NOT_FOUND);
        assert_eq!(resps[4]["error"]["code"], CODE_INVALID_PARAMS);
        assert_eq!(resps[5]["error"]["code"], CODE_INVALID_PARAMS);

        assert_eq!(resps[6]["error"]["code"], CODE_PARSE);
        assert_eq!(resps[6]["id"], Value::Null);
        assert_eq!(resps[6]["error"]["message"], "request exceeds 4 MiB limit");

        // Recovery after oversized 4 MiB line!
        assert_eq!(resps[7]["id"], 6);
        assert_eq!(resps[7]["result"], json!({}));
    }

    #[test]
    fn generate_exact_64bit_seed_precision_and_caps() {
        let seed_a: i64 = 1_i64 << 53;
        let seed_b: i64 = (1_i64 << 53) + 1;
        let huge_schema = format!("domain: big\n# {}", "a".repeat(MAX_SCHEMA_BYTES));

        let resps = run_script(&[
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "generate",
                    "arguments": { "schema": VALID_SCHEMA, "seed": seed_a }
                }
            })
            .to_string(),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "generate",
                    "arguments": { "schema": VALID_SCHEMA, "seed": seed_b }
                }
            })
            .to_string(),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "generate",
                    "arguments": {
                        "schema": VALID_SCHEMA,
                        "volumes": { "User": 100_001 }
                    }
                }
            })
            .to_string(),
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "generate",
                    "arguments": {
                        "schema": VALID_SCHEMA,
                        "volumes": { "User": i64::MAX }
                    }
                }
            })
            .to_string(),
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "generate",
                    "arguments": { "schema": huge_schema }
                }
            })
            .to_string(),
        ]);

        assert_eq!(resps[0]["result"]["isError"], false);
        assert_eq!(resps[1]["result"]["isError"], false);
        let text_a = resps[0]["result"]["content"][0]["text"]
            .as_str()
            .expect("text a");
        let text_b = resps[1]["result"]["content"][0]["text"]
            .as_str()
            .expect("text b");
        assert_ne!(
            text_a, text_b,
            "2^53 and 2^53+1 seeds must not collide from float64 rounding"
        );

        assert_eq!(resps[2]["result"]["isError"], true);
        assert!(resps[2]["result"]["content"][0]["text"]
            .as_str()
            .expect("cap err")
            .contains("exceeds cap"));

        assert_eq!(resps[3]["result"]["isError"], true);
        assert!(resps[3]["result"]["content"][0]["text"]
            .as_str()
            .expect("saturating cap err")
            .contains("exceeds cap"));

        assert_eq!(resps[4]["result"]["isError"], true);
        assert!(resps[4]["result"]["content"][0]["text"]
            .as_str()
            .expect("schema cap err")
            .contains("exceeds"));
    }

    #[test]
    fn validate_inspect_and_sample_tools() {
        let invalid_schema = "domain: bad\nentities:\n  Post:\n    author: ->Ghost\n";
        let resps = run_script(&[
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "validate", "arguments": { "schema": VALID_SCHEMA } }
            })
            .to_string(),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "validate", "arguments": { "schema": invalid_schema } }
            })
            .to_string(),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "validate", "arguments": {} }
            })
            .to_string(),
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": { "name": "inspect", "arguments": { "schema": VALID_SCHEMA } }
            })
            .to_string(),
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": { "name": "sample", "arguments": { "semantic": "email", "count": 3, "seed": 42 } }
            })
            .to_string(),
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": { "name": "sample", "arguments": { "semantic": "email", "count": 3, "seed": 42 } }
            })
            .to_string(),
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": { "name": "sample", "arguments": { "semantic": "bogus.unknown" } }
            })
            .to_string(),
        ]);

        assert_eq!(resps[0]["result"]["isError"], false);
        assert_eq!(
            resps[0]["result"]["content"][0]["text"],
            "schema is valid (1 entities)"
        );

        // Invalid schema returns isError: false with diagnostic text.
        assert_eq!(resps[1]["result"]["isError"], false);
        assert!(resps[1]["result"]["content"][0]["text"]
            .as_str()
            .expect("diag")
            .contains("Ghost"));

        // Missing schema parameter returns isError: true.
        assert_eq!(resps[2]["result"]["isError"], true);

        // Inspect returns pretty JSON Inspection.
        assert_eq!(resps[3]["result"]["isError"], false);
        let insp: Value = serde_json::from_str(
            resps[3]["result"]["content"][0]["text"]
                .as_str()
                .expect("inspect text"),
        )
        .expect("inspect json");
        assert_eq!(insp["domain"], "mcp_demo");
        assert_eq!(insp["entity_count"], 1);

        // Sample is deterministic for same seed.
        assert_eq!(resps[4]["result"]["isError"], false);
        assert_eq!(
            resps[4]["result"]["content"][0]["text"],
            resps[5]["result"]["content"][0]["text"]
        );
        let samples: Vec<String> = serde_json::from_str(
            resps[4]["result"]["content"][0]["text"]
                .as_str()
                .expect("samples"),
        )
        .expect("json array");
        assert_eq!(samples.len(), 3);
        assert!(samples.iter().all(|s| s.contains('@')));

        // Unknown semantic returns isError: true.
        assert_eq!(resps[6]["result"]["isError"], true);
    }

    #[test]
    fn adversarial_seeds_volumes_sample_bounds_null_args_and_ids() {
        let resps = run_script(&[
            // Negative seed (-42) twice for determinism, plus +42 to verify distinctness.
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "generate",
                    "arguments": { "schema": VALID_SCHEMA, "seed": -42 }
                }
            })
            .to_string(),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "generate",
                    "arguments": { "schema": VALID_SCHEMA, "seed": -42 }
                }
            })
            .to_string(),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "generate",
                    "arguments": { "schema": VALID_SCHEMA, "seed": 42 }
                }
            })
            .to_string(),
            // Negative volume rejected with tool-level isError: true.
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "generate",
                    "arguments": { "schema": VALID_SCHEMA, "volumes": { "User": -1 } }
                }
            })
            .to_string(),
            // Sample count 0 and 101 rejected with isError: true.
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "sample",
                    "arguments": { "semantic": "email", "count": 0 }
                }
            })
            .to_string(),
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "sample",
                    "arguments": { "semantic": "email", "count": 101 }
                }
            })
            .to_string(),
            // Sample with seed = i64::MAX wraps cleanly without panicking.
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {
                    "name": "sample",
                    "arguments": { "semantic": "email", "count": 3, "seed": i64::MAX }
                }
            })
            .to_string(),
            // "arguments": null treated as empty object -> tool-level isError: true, NOT -32602.
            json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": { "name": "validate", "arguments": null }
            })
            .to_string(),
            // Explicit "id": null emits a response with "id": null.
            r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#.to_string(),
            // Omitted "id" is a notification and produces no response.
            r#"{"jsonrpc":"2.0","method":"ping"}"#.to_string(),
            // Non-object JSON primitive vs malformed object envelope error messages.
            "123".to_string(),
            r#"{"jsonrpc":2,"method":"ping"}"#.to_string(),
        ]);

        assert_eq!(
            resps.len(),
            11,
            "omitted-id ping notification must be silent"
        );

        // Negative seed determinism & distinctness from +42.
        assert_eq!(resps[0]["result"]["isError"], false);
        assert_eq!(resps[1]["result"]["isError"], false);
        assert_eq!(resps[2]["result"]["isError"], false);
        let neg_a = resps[0]["result"]["content"][0]["text"]
            .as_str()
            .expect("neg a");
        let neg_b = resps[1]["result"]["content"][0]["text"]
            .as_str()
            .expect("neg b");
        let pos = resps[2]["result"]["content"][0]["text"]
            .as_str()
            .expect("pos");
        assert_eq!(neg_a, neg_b, "negative seed -42 must be deterministic");
        assert_ne!(neg_a, pos, "seed -42 must differ from seed +42");

        // Negative volume.
        assert_eq!(resps[3]["result"]["isError"], true);
        assert!(resps[3]["result"]["content"][0]["text"]
            .as_str()
            .expect("neg vol")
            .contains("negative"));

        // Sample bounds 0 and 101.
        assert_eq!(resps[4]["result"]["isError"], true);
        assert_eq!(resps[5]["result"]["isError"], true);

        // Sample wrapping at i64::MAX.
        assert_eq!(resps[6]["result"]["isError"], false);
        let wrapped: Vec<String> = serde_json::from_str(
            resps[6]["result"]["content"][0]["text"]
                .as_str()
                .expect("wrapped"),
        )
        .expect("wrapped json array");
        assert_eq!(wrapped.len(), 3);

        // "arguments": null -> tool-level isError: true (no RPC error).
        assert!(resps[7].get("error").is_none());
        assert_eq!(resps[7]["result"]["isError"], true);

        // Explicit "id": null produces a response echoing "id": null.
        assert_eq!(resps[8]["id"], Value::Null);
        assert_eq!(resps[8]["result"], json!({}));

        // Non-object vs malformed envelope distinction.
        assert_eq!(resps[9]["error"]["code"], CODE_INVALID_REQUEST);
        assert_eq!(
            resps[9]["error"]["message"],
            "request must be a JSON object"
        );
        assert_eq!(resps[10]["error"]["code"], CODE_INVALID_REQUEST);
        assert_eq!(resps[10]["error"]["message"], "invalid request envelope");
    }

    fn call(id: i64, tool: &str, arguments: Value) -> String {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments }
        })
        .to_string()
    }

    fn init(version: &str) -> String {
        json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "initialize",
            "params": { "protocolVersion": version }
        })
        .to_string()
    }

    fn text(resp: &Value) -> &str {
        resp["result"]["content"][0]["text"].as_str().expect("text")
    }

    #[test]
    fn batches_follow_the_negotiated_version() {
        let ping_batch = r#"[{"jsonrpc":"2.0","id":1,"method":"ping"},{"jsonrpc":"2.0","method":"ping"},7,{"jsonrpc":"2.0","id":2,"method":"initialize"}]"#;
        let resps = run_script(&[
            init("2025-03-26"),
            ping_batch.into(),
            r#"[{"jsonrpc":"2.0","method":"ping"}]"#.into(),
            "[]".into(),
            r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#.into(),
        ]);
        assert_eq!(resps.len(), 4, "all-notification batch must be silent");
        let batch = resps[1].as_array().expect("array response");
        assert_eq!(batch.len(), 3);
        assert_eq!(batch[0]["id"], 1);
        assert_eq!(batch[0]["result"], json!({}));
        assert_eq!(batch[1]["error"]["code"], CODE_INVALID_REQUEST);
        assert_eq!(batch[2]["id"], 2);
        assert_eq!(batch[2]["error"]["code"], CODE_INVALID_REQUEST);
        assert_eq!(resps[2]["error"]["code"], CODE_INVALID_REQUEST);
        assert_eq!(resps[3]["id"], 3);

        for version in ["2024-11-05", "2025-06-18"] {
            let resps = run_script(&[init(version), ping_batch.into()]);
            assert_eq!(resps[0]["result"]["protocolVersion"], version);
            assert_eq!(resps[1]["error"]["code"], CODE_INVALID_REQUEST);
        }
    }

    #[test]
    fn every_request_with_an_id_is_answered_with_that_id() {
        let resps = run_script(&[
            r#"{"jsonrpc":2,"id":7,"method":"ping"}"#.into(),
            r#"{"jsonrpc":"2.0","id":"a"}"#.into(),
            r#"{"jsonrpc":"2.0","id":8,"method":"notifications/initialized"}"#.into(),
            r#"{"jsonrpc":"2.0","id":{"x":1},"method":"ping"}"#.into(),
        ]);
        assert_eq!(resps.len(), 4);
        assert_eq!(resps[0]["id"], 7);
        assert_eq!(resps[0]["error"]["code"], CODE_INVALID_REQUEST);
        assert_eq!(resps[1]["id"], "a");
        assert_eq!(resps[1]["error"]["code"], CODE_INVALID_REQUEST);
        assert_eq!(resps[2]["id"], 8);
        assert_eq!(resps[2]["error"]["code"], CODE_METHOD_NOT_FOUND);
        assert_eq!(resps[3]["id"], Value::Null);
        assert_eq!(resps[3]["error"]["code"], CODE_INVALID_REQUEST);
    }

    #[test]
    fn unknown_arguments_and_volume_names_are_tool_errors() {
        let resps = run_script(&[
            call(1, "generate", json!({ "schema": VALID_SCHEMA, "sede": 1 })),
            call(2, "sample", json!({ "semantic": "email", "n": 3 })),
            call(
                3,
                "generate",
                json!({ "schema": VALID_SCHEMA, "volumes": { "Usr": 1 } }),
            ),
        ]);
        for (resp, expected) in resps.iter().zip(["\"sede\"", "\"n\"", "\"Usr\""]) {
            assert_eq!(resp["result"]["isError"], true);
            assert!(text(resp).contains(expected), "{resp}");
        }
    }

    #[test]
    fn integral_floats_and_unsigned_seeds_are_accepted() {
        let resps = run_script(&[
            call(1, "generate", json!({ "schema": VALID_SCHEMA, "seed": 42 })),
            call(
                2,
                "generate",
                json!({ "schema": VALID_SCHEMA, "seed": 42.0, "volumes": { "User": 2.0 } }),
            ),
            call(
                3,
                "generate",
                json!({ "schema": VALID_SCHEMA, "seed": u64::MAX }),
            ),
            call(4, "sample", json!({ "semantic": "email", "count": 2.0 })),
        ]);
        assert!(
            resps.iter().all(|r| r["result"]["isError"] == false),
            "{resps:?}"
        );
        assert_eq!(text(&resps[0]), text(&resps[1]));
    }

    #[test]
    fn rule_warnings_are_returned_per_call() {
        let schema = "domain: w\nvolume: {U: 2}\nentities:\n  U:\n    id: uuid @primary\n    a: int @range(1..5)\nrules:\n  - \"U.a > 10 @warn\"\n";
        let resps = run_script(&[
            call(1, "generate", json!({ "schema": schema })),
            call(2, "generate", json!({ "schema": VALID_SCHEMA })),
        ]);
        assert_eq!(resps[0]["result"]["isError"], false);
        let content = resps[0]["result"]["content"].as_array().expect("content");
        assert_eq!(content.len(), 2);
        assert!(serde_json::from_str::<Value>(text(&resps[0])).is_ok());
        assert!(content[1]["text"]
            .as_str()
            .expect("note")
            .starts_with("warning: "));
        assert_eq!(
            resps[1]["result"]["content"].as_array().map(Vec::len),
            Some(1)
        );
    }

    #[test]
    fn generate_returns_the_same_schema_warnings_as_validate() {
        let schema = "domain: w\nvolume: {U: 1}\nentities:\n  U:\n    id: uuid @primary\n    a: int @sensitive\n";
        let resps = run_script(&[
            call(1, "validate", json!({ "schema": schema })),
            call(2, "generate", json!({ "schema": schema })),
        ]);
        let note = |i: usize| resps[i]["result"]["content"][1]["text"].clone();
        assert!(note(0).as_str().is_some_and(|n| n.contains("@sensitive")));
        assert_eq!(note(0), note(1));
    }

    #[test]
    fn oversized_expansion_is_refused_before_generating() {
        let schema = "domain: d\nvolume: {E: 1}\nentities:\n  E:\n    id: uuid @primary\n    f: \"[int] @count(900000000000)\"\n";
        let resps = run_script(&[call(1, "generate", json!({ "schema": schema }))]);
        assert_eq!(resps[0]["result"]["isError"], true);
        assert!(text(&resps[0]).contains("exceeds cap"), "{}", resps[0]);
    }

    #[test]
    fn inferred_volumes_count_towards_the_row_cap() {
        let schema = |count: u64| {
            format!(
                "domain: d\nvolume: {{A: 1000, B: ~}}\nentities:\n  A:\n    id: int @primary @auto\n    bs: \"[B] @count({count})\"\n  B:\n    id: int @primary @auto\n    a: ->A\n"
            )
        };
        let resps = run_script(&[
            call(1, "generate", json!({ "schema": schema(1000) })),
            call(2, "generate", json!({ "schema": schema(u64::MAX / 2) })),
            call(
                3,
                "generate",
                json!({ "schema": schema(1000), "volumes": { "A": 2 } }),
            ),
        ]);
        assert_eq!(resps[0]["result"]["isError"], true);
        assert!(
            text(&resps[0]).contains("requested volume 1001000 exceeds cap"),
            "{}",
            resps[0]
        );
        assert_eq!(resps[1]["result"]["isError"], true);
        assert!(text(&resps[1]).contains("exceeds cap"), "{}", resps[1]);
        assert_eq!(resps[2]["result"]["isError"], false, "{}", resps[2]);
    }

    #[test]
    fn deeply_nested_schemas_are_tool_errors_and_the_server_survives() {
        let nested_type = format!("{}int{}", "[".repeat(1_000), "]".repeat(1_000));
        let nested_expr = format!("{}1{}", "(".repeat(20_000), ")".repeat(20_000));
        let schema = |field: &str| {
            format!("domain: d\nvolume: {{E: 1}}\nentities:\n  E:\n    id: uuid @primary\n    f: \"{field}\"\n")
        };
        let resps = run_script(&[
            call(1, "generate", json!({ "schema": schema(&nested_type) })),
            call(
                2,
                "generate",
                json!({ "schema": schema(&format!("int @derived({nested_expr})")) }),
            ),
            json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" }).to_string(),
        ]);
        assert_eq!(resps[0]["result"]["isError"], true);
        assert_eq!(resps[1]["result"]["isError"], true);
        assert_eq!(resps[2]["id"], 3);
        assert!(resps[2].get("error").is_none(), "{}", resps[2]);
    }
}
