//! Hardened offline stdio JSON-RPC 2.0 MCP server for `datjit`.
//!
//! Speaks newline-delimited JSON-RPC 2.0 over caller-supplied `BufRead` / `Write`
//! streams with zero global stdin/stdout access and zero live network exposure.

mod budget;
pub mod rpc;
pub mod server;
pub mod tool;
pub mod tools;

pub use budget::{MAX_GENERATED_BYTES, MAX_GENERATED_VALUES};
pub use rpc::{
    CappedLineReader, LineRead, CODE_INTERNAL, CODE_INVALID_PARAMS, CODE_INVALID_REQUEST,
    CODE_METHOD_NOT_FOUND, CODE_PARSE, MAX_LINE_BYTES,
};
pub use server::{
    serve, serve_with_registry, McpOptions, DEFAULT_PROTOCOL_VERSION, SUPPORTED_PROTOCOL_VERSIONS,
};
pub use tool::{McpTool, ToolContext, ToolError, ToolRegistry};
pub use tools::{
    GenerateTool, InspectTool, SampleTool, ValidateTool, DEFAULT_SAMPLE_COUNT, MAX_GENERATION_WORK,
    MAX_OUTPUT_BYTES, MAX_SAMPLE_COUNT, MAX_SCHEMA_BYTES, MAX_TOTAL_ROWS,
};
