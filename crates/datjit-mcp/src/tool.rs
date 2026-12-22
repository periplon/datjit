//! Extensible MCP tool trait and registry (Open/Closed Principle).

use std::fmt;
use std::sync::Arc;

use datjit::{CollectingWarningSink, DatjitRuntime, DatjitService};
use serde_json::{json, Map, Value};

use crate::tools;

/// Tool-level failure surfaced as a successful JSON-RPC result with `isError: true`
/// so AI agents can read the diagnostic and self-correct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolError(pub String);

impl ToolError {
    pub fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

impl fmt::Display for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ToolError {}

/// Execution context passed to every [`McpTool::call`] invocation.
pub struct ToolContext<'a> {
    /// Service whose generation warnings are collected in `warnings`.
    pub service: &'a DatjitService,
    pub runtime: &'a DatjitRuntime,
    /// Non-fatal diagnostics of this call, returned as an extra text block after the result.
    pub warnings: &'a CollectingWarningSink,
}

/// Strategy trait implemented by every MCP tool exposed by the server.
pub trait McpTool: Send + Sync {
    /// Unique tool identifier reported in `tools/list` and dispatched via `tools/call`.
    fn name(&self) -> &'static str;

    /// Human-readable description teaching AI agents how to invoke the tool.
    fn description(&self) -> &'static str;

    /// JSON Schema describing the tool's `arguments` object.
    ///
    /// With `"additionalProperties": false`, the server rejects unlisted arguments itself.
    fn input_schema(&self) -> Value;

    /// Execute the tool against validated `arguments` and return a text payload.
    fn call(
        &self,
        ctx: &ToolContext<'_>,
        arguments: &Map<String, Value>,
    ) -> Result<String, ToolError>;
}

/// Ordered registry of [`McpTool`] implementations.
#[derive(Default)]
pub struct ToolRegistry {
    tools: Vec<Arc<dyn McpTool>>,
}

impl ToolRegistry {
    /// Construct an empty registry.
    pub fn new() -> Self {
        Self { tools: Vec::new() }
    }

    /// Construct the default offline 4-tool registry (`generate`, `validate`, `inspect`, `sample`).
    pub fn with_default_tools() -> Self {
        let mut reg = Self::new();
        reg.register(Arc::new(tools::GenerateTool));
        reg.register(Arc::new(tools::ValidateTool));
        reg.register(Arc::new(tools::InspectTool));
        reg.register(Arc::new(tools::SampleTool));
        reg
    }

    /// Register or replace a tool by name, preserving registration order.
    pub fn register(&mut self, tool: Arc<dyn McpTool>) {
        if let Some(existing) = self.tools.iter_mut().find(|t| t.name() == tool.name()) {
            *existing = tool;
        } else {
            self.tools.push(tool);
        }
    }

    /// Look up a registered tool by name.
    pub fn get(&self, name: &str) -> Option<&Arc<dyn McpTool>> {
        self.tools.iter().find(|t| t.name() == name)
    }

    /// Render the `tools/list` payload array in registration order.
    pub fn list(&self) -> Vec<Value> {
        self.tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name(),
                    "description": t.description(),
                    "inputSchema": t.input_schema(),
                })
            })
            .collect()
    }
}
