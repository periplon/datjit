//! Stdio JSON-RPC 2.0 MCP server dispatch loop.

use std::io::{self, BufRead, Write};

use datjit::{DatjitRuntime, DatjitService};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::rpc::{
    is_batch_array, write_response, CappedLineReader, LineRead, RpcRequest, RpcResponse,
    CODE_INVALID_PARAMS, CODE_INVALID_REQUEST, CODE_METHOD_NOT_FOUND, CODE_PARSE,
};
use crate::tool::{ToolContext, ToolRegistry};

/// MCP protocol versions negotiated during `initialize`.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-03-26", "2024-11-05", "2025-06-18"];
/// Fallback protocol version returned when the client requests an unknown version.
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";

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
pub fn serve_with_registry<R: BufRead, W: Write>(
    reader: R,
    mut writer: W,
    svc: &DatjitService,
    registry: &ToolRegistry,
    opts: McpOptions,
) -> io::Result<()> {
    let runtime = DatjitRuntime::new(svc.clone());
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
                if let Some(resp) = handle_line(&line, svc, &runtime, registry, &opts) {
                    write_response(&mut writer, &resp)?;
                }
            }
        }
    }
}

fn handle_line(
    line: &[u8],
    svc: &DatjitService,
    runtime: &DatjitRuntime,
    registry: &ToolRegistry,
    opts: &McpOptions,
) -> Option<RpcResponse> {
    if is_batch_array(line) {
        return Some(RpcResponse::err(
            None,
            CODE_INVALID_REQUEST,
            "batch requests are not supported",
        ));
    }

    let req: RpcRequest = match serde_json::from_slice(line) {
        Ok(r) => r,
        Err(err) => {
            // Distinguish malformed JSON objects from valid non-object JSON primitives.
            match serde_json::from_slice::<Value>(line) {
                Ok(Value::Object(_)) => {
                    return Some(RpcResponse::err(
                        None,
                        CODE_INVALID_REQUEST,
                        "invalid request envelope",
                    ));
                }
                Ok(_) => {
                    return Some(RpcResponse::err(
                        None,
                        CODE_INVALID_REQUEST,
                        "request must be a JSON object",
                    ));
                }
                Err(_) => {
                    return Some(RpcResponse::err(
                        None,
                        CODE_PARSE,
                        format!("parse error: {err}"),
                    ));
                }
            }
        }
    };

    if req.jsonrpc != "2.0" {
        return Some(RpcResponse::err(
            req.id.as_deref(),
            CODE_INVALID_REQUEST,
            "jsonrpc must be \"2.0\"",
        ));
    }

    dispatch(&req, svc, runtime, registry, opts)
}

fn dispatch(
    req: &RpcRequest,
    svc: &DatjitService,
    runtime: &DatjitRuntime,
    registry: &ToolRegistry,
    opts: &McpOptions,
) -> Option<RpcResponse> {
    match req.method.as_str() {
        "initialize" => handle_initialize(req, opts),
        "notifications/initialized" | "notifications/cancelled" => None,
        "ping" => {
            if req.is_notification() {
                None
            } else {
                Some(RpcResponse::ok(req.id.as_deref(), json!({})))
            }
        }
        "tools/list" => {
            if req.is_notification() {
                None
            } else {
                Some(RpcResponse::ok(
                    req.id.as_deref(),
                    json!({ "tools": registry.list() }),
                ))
            }
        }
        "tools/call" => handle_tools_call(req, svc, runtime, registry),
        other => {
            if req.is_notification() {
                None
            } else {
                Some(RpcResponse::err(
                    req.id.as_deref(),
                    CODE_METHOD_NOT_FOUND,
                    format!("method not found: {other}"),
                ))
            }
        }
    }
}

#[derive(Deserialize)]
struct InitializeParams {
    #[serde(rename = "protocolVersion", default)]
    protocol_version: String,
}

fn handle_initialize(req: &RpcRequest, opts: &McpOptions) -> Option<RpcResponse> {
    if req.is_notification() {
        return None;
    }

    let mut version = DEFAULT_PROTOCOL_VERSION;
    if let Some(raw_params) = req.params.as_deref() {
        if let Ok(parsed) = serde_json::from_str::<InitializeParams>(raw_params.get()) {
            if let Some(&matched) = SUPPORTED_PROTOCOL_VERSIONS
                .iter()
                .find(|&&v| v == parsed.protocol_version)
            {
                version = matched;
            }
        }
    }

    Some(RpcResponse::ok(
        req.id.as_deref(),
        json!({
            "protocolVersion": version,
            "capabilities": { "tools": {} },
            "serverInfo": {
                "name": "datjit",
                "version": opts.version,
            }
        }),
    ))
}

#[derive(Deserialize)]
struct ToolCallParams {
    #[serde(default)]
    name: String,
    #[serde(default)]
    arguments: Option<Value>,
}

fn handle_tools_call(
    req: &RpcRequest,
    svc: &DatjitService,
    runtime: &DatjitRuntime,
    registry: &ToolRegistry,
) -> Option<RpcResponse> {
    // Notifications never receive a response; tools are pure, so skipping execution
    // is observably identical to running and discarding.
    if req.is_notification() {
        return None;
    }

    let params = match req.params.as_deref() {
        None => ToolCallParams {
            name: String::new(),
            arguments: None,
        },
        Some(raw) => match serde_json::from_str::<ToolCallParams>(raw.get()) {
            Ok(p) => p,
            Err(err) => {
                return Some(RpcResponse::err(
                    req.id.as_deref(),
                    CODE_INVALID_PARAMS,
                    format!("invalid params: {err}"),
                ));
            }
        },
    };

    let empty_map = Map::new();
    let args_map = match &params.arguments {
        None | Some(Value::Null) => &empty_map,
        Some(Value::Object(map)) => map,
        Some(_) => {
            return Some(RpcResponse::err(
                req.id.as_deref(),
                CODE_INVALID_PARAMS,
                "invalid params: arguments must be an object",
            ));
        }
    };

    if params.name.is_empty() {
        return Some(RpcResponse::err(
            req.id.as_deref(),
            CODE_INVALID_PARAMS,
            "tools/call: missing tool name",
        ));
    }

    let Some(tool) = registry.get(&params.name) else {
        return Some(RpcResponse::err(
            req.id.as_deref(),
            CODE_METHOD_NOT_FOUND,
            format!("unknown tool: {}", params.name),
        ));
    };

    let ctx = ToolContext {
        service: svc,
        runtime,
    };

    match tool.call(&ctx, args_map) {
        Ok(text) => Some(tool_result(req.id.as_deref(), text, false)),
        Err(tool_err) => Some(tool_result(req.id.as_deref(), tool_err.0, true)),
    }
}

fn tool_result(
    id: Option<&serde_json::value::RawValue>,
    text: String,
    is_error: bool,
) -> RpcResponse {
    RpcResponse::ok(
        id,
        json!({
            "content": [{ "type": "text", "text": text }],
            "isError": is_error,
        }),
    )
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
        assert_eq!(resps[5]["error"]["code"], CODE_METHOD_NOT_FOUND);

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
}
