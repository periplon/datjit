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
  `datjit corpus update`. The CLI then reads the downloaded data from that directory
  (`--corpus-dir`, `DATJIT_CORPUS_DIR` or the user's data directory). The MCP server reads
  embedded data only.

### API Keys

A schema may name an LLM endpoint, so keys are not sent to an endpoint only because the
schema asks for it:

- `OPENAI_API_KEY` is sent only to `https://api.openai.com`.
- `DATJIT_LLM_API_KEY`, or a key passed to `HttpLlmProvider`, is sent only to the endpoint
  that the user set (`--llm-endpoint` or `DATJIT_LLM_ENDPOINT`), or else to
  `https://api.openai.com`.
- A key written in the schema (`generation.llm.api_key`) is sent to the endpoint in use.
- An endpoint must be an `http://` or `https://` URL that names its host.
- HTTP redirects are not followed. Error messages contain neither the query of the URL nor
  more than 500 characters of the response.

With `--llm-live`, a schema still decides which prompts are sent and, unless you set an
endpoint, where. Read third-party schemas before you use that option.

### Filesystem & Path-Traversal Guards

- All corpus locale identifiers and overlay keys are validated by `valid_locale` and
  `valid_overlay_key` (`crates/datjit-corpus/src/overlay.rs`) before any path join,
  rejecting `/`, `\`, NUL (`\0`), `..`, and non-conforming characters.
- These exact grammatical predicates are machine-checked for path-traversal freedom in
  [`proofs/mcp_and_overlay_safety.rs`](proofs/mcp_and_overlay_safety.rs).

### SQL Output

- Names are quoted and values are escaped for the chosen dialect. The escaping is
  machine-checked, see below.
- `where` and `method` of an index are the only schema text that is copied into SQL without
  quotes. Both are checked when the schema is validated: `where` must be one expression on
  one line, without `;`, comments, `$`, backticks or square brackets outside quotes and
  without backslashes anywhere; `method` must be a plain name.
- A NUL character in a name or value is an error, because SQL text cannot hold it.

### Hard Memory, Payload, and Volume Caps

| Boundary | Limit | Enforcement Point |
|---|---|---|
| MCP JSON-RPC line framing | **4 MiB** (`MAX_LINE_BYTES`) | `crates/datjit-mcp/src/rpc.rs` (`CappedLineReader`) |
| Live HTTP LLM response body | **4 MiB** (`MAX_RESPONSE_BYTES`) | `crates/datjit-llm/src/http.rs` (`HttpLlmProvider`) |
| Remote corpus overlay download | **16 MiB** (`MAX_OVERLAY_DOWNLOAD_BYTES`) | `crates/datjit-corpus/src/overlay.rs` |
| Built-in corpus source | **256 MiB** download, **1 GiB** unpacked, **2 GiB** streamed | `crates/datjit-corpus/src/fetch.rs` |
| MCP schema YAML input | **512 KiB** (`MAX_SCHEMA_BYTES`) | `crates/datjit-mcp/src/tools.rs` |
| MCP single-call total rows | **100,000 rows** (`MAX_TOTAL_ROWS`) | `crates/datjit-mcp/src/tools.rs` |
| MCP single-call output | **32 MiB** (`MAX_OUTPUT_BYTES`) | `crates/datjit-mcp/src/tools.rs` |
| MCP estimated data, checked before generation | **5,000,000 values** (`MAX_GENERATED_VALUES`), **256 MiB** (`MAX_GENERATED_BYTES`) | `crates/datjit-mcp/src/budget.rs` |
| MCP work during generation, including retries | **10,000,000** steps (`MAX_GENERATION_WORK`) | `crates/datjit-mcp/src/tools.rs`, `crates/datjit-generator/src/work.rs` |
| Nesting of brackets in types, decorators, expressions and YAML | **128** levels (`MAX_NESTING_DEPTH`) | `crates/datjit-core/src/util.rs`, `crates/datjit-parser/src/yaml_guard.rs` |
| Text that YAML aliases repeat | **4** times the size of the schema plus **1 MB** | `crates/datjit-parser/src/yaml_guard.rs` |
| Length of a name in a schema | **1,024 bytes** (`MAX_NAME_BYTES`) | `crates/datjit-parser/src/block.rs` |
| Decorators on one field or `_meta` | **64** (`MAX_DECORATORS`) | `crates/datjit-parser/src/decorator_parser.rs` |
| Expected elements of one nested value | **1,000,000** (`MAX_EXPECTED_ELEMENTS`) | `crates/datjit-core/src/sizes.rs` |
| Fields of reusable types, counted for every use | **2,000,000** (`MAX_TYPE_STEPS`) | `crates/datjit-core/src/plan.rs` |
| Expression size | **20,000** terms (`MAX_EXPR_NODES`), **256** chained operations (`MAX_EXPR_HEIGHT`) | `crates/datjit-core/src/expr.rs` |

The row, output and work limits apply to the MCP server. The CLI generates as many rows as
the schema asks for. Library users can set a work limit with `GenerateOptions::max_work`.

### Memory Safety & Formal Verification

- **Zero `unsafe` code**: `[workspace.lints.rust] unsafe_code = "forbid"` is enforced
  across all 11 crates in the workspace.
- **Formal verification**: **16 Verus proof modules** (`427` verified obligations, `0`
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
