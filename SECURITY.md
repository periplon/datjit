# Security Policy

## Supported Versions

Only the latest tagged release on the `master` branch is supported with security fixes.

## Reporting a Vulnerability

Please report security issues privately by emailing **joanmarc.carbo@gmail.com**.

- Do **not** open public GitHub issues, discussions, or pull requests for undisclosed
  security vulnerabilities.
- Include reproduction steps, affected crate/subcommand, and impact assessment.
- You can expect an acknowledgement within **7 days**, and we target a coordinated
  disclosure window of up to **90 days**.

## Threat Model & Built-in Mitigations

`datjit` is designed to process untrusted or third-party YAML DDL schemas safely in
CI pipelines, developer workstations, and AI agent sandboxes.

### Offline-by-Default Execution

- **No implicit network access**: `datjit generate`, `datjit validate`, `datjit inspect`,
  `datjit schema`, `datjit mcp`, and `datjit repl` run strictly offline by default.
- **Explicit LLM opt-in**: `@llm` and `@llm_values` decorators use deterministic offline
  stubs unless the caller explicitly passes `--llm-live` on the CLI (or explicitly wires
  `datjit_llm::HttpLlmProvider` in Rust code). The MCP server (`datjit mcp`) is
  permanently offline and never performs outbound HTTP requests.
- **Explicit corpus downloads**: Remote corpus fetches occur only when the user invokes
  `datjit corpus update`.

### Filesystem & Path-Traversal Guards

- All corpus locale identifiers and overlay keys are validated by `valid_locale` and
  `valid_overlay_key` (`crates/datjit-corpus/src/overlay.rs`) before any path join,
  rejecting `/`, `\`, NUL (`\0`), `..`, and non-conforming characters.
- These exact grammatical predicates are machine-checked for path-traversal freedom in
  [`proofs/mcp_and_overlay_safety.rs`](proofs/mcp_and_overlay_safety.rs).

### Hard Memory, Payload, and Volume Caps

| Boundary | Limit | Enforcement Point |
|---|---|---|
| MCP JSON-RPC line framing | **4 MiB** (`MAX_LINE_BYTES`) | `crates/datjit-mcp/src/rpc.rs` (`CappedLineReader`) |
| Live HTTP LLM response body | **4 MiB** (`MAX_RESPONSE_BYTES`) | `crates/datjit-llm/src/http.rs` (`HttpLlmProvider`) |
| Remote corpus overlay download | **16 MiB** (`MAX_OVERLAY_DOWNLOAD_BYTES`) | `crates/datjit-corpus/src/overlay.rs` |
| MCP schema YAML input | **512 KiB** (`MAX_SCHEMA_BYTES`) | `crates/datjit-mcp/src/tools.rs` |
| MCP single-call total rows | **100,000 rows** (`MAX_TOTAL_ROWS`) | `crates/datjit-mcp/src/tools.rs` |

### Memory Safety & Formal Verification

- **Zero `unsafe` code**: `[workspace.lints.rust] unsafe_code = "forbid"` is enforced
  across all 11 crates in the workspace.
- **Formal verification**: **16 Verus proof modules** (`385` verified obligations, `0`
  errors, `0` `assume`/`admit`/`external` bypasses) under [`proofs/`](proofs/README.md)
  verify critical security and algorithmic invariants including SQL string/identifier
  escaping, YAML scalar quoting, MCP bounded line framing and JSON-RPC dispatch,
  overflow-free volume caps, and corpus path-traversal guards.

## Scope

### In Scope

- All 11 crates in this workspace (`datjit-core` through `datjit-cli`).
- The embedded corpus shipped in `datjit-corpus`.
- Prebuilt release binaries published by `.github/workflows/release.yml`.

### Out of Scope

- Third-party LLM endpoints configured by users via `--llm-live` (OpenAI, Ollama, vLLM,
  LM Studio, etc.); report issues in those services to their respective vendors.
- Downstream applications that embed `datjit`.
