# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What is datjit

Deterministic synthetic data generator taking declarative YAML schemas (DDL — Data Domain Language) and producing test data in JSON, CSV, SQL (`postgres`, `mysql`, `sqlite`), YAML, or NDJSON. Shipped as an 11-crate hexagonal Rust workspace (`edition = "2021"`, MSRV `1.87`, `unsafe_code = "forbid"`) with a CLI, embeddable Rust facade/runtime, golden test harness, offline MCP server, interactive/scripted REPL, and a 16-module Verus formal verification suite.

## Commands

```bash
# Build
cargo build                                                      # all 11 crates
cargo build --release -p datjit-cli                              # release binary

# Test
cargo test --workspace --all-features                            # full workspace test suite
cargo test -p datjit-generator                                   # single crate
just test-golden                                                 # 33 golden JSON snapshots
just update-golden                                               # UPDATE_GOLDENS=1 refresh

# Lint & format
cargo fmt --all
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings

# Formal verification (Verus — 16 modules, 385 verified, 0 errors)
just verify                                                      # ./scripts/verify-verus.sh
VERUS_BIN=/path/to/verus ./scripts/verify-verus.sh               # explicit verus binary

# Combined CI gates
just ci                                                          # fmt-check + lint + test
just ci-full                                                     # fmt-check + lint + test + verify
just cover                                                       # cargo-llvm-cov summary
just install                                                     # cargo install --path crates/datjit-cli

# CLI during development
cargo run -- generate tests/fixtures/minimal.yaml --seed 42
cargo run -- validate tests/fixtures/project_management.yaml
cargo run -- inspect tests/fixtures/project_management.yaml --infer-tools
cargo run -- schema deps tests/fixtures/polymorphic.yaml --format mermaid
```

## Architecture (11-Crate Hexagonal Workspace)

Dependencies strictly flow inward toward `datjit-core`, which has **zero** internal or infrastructure dependencies:

```text
datjit-core        Domain model, Value, pure domain logic (plan, validate, normalize,
                   introspect), DatjitError, and port traits (DdlParser, DataGenerator,
                   OutputWriter, CorpusProvider, LlmProvider, Clock, WarningSink).
datjit-parser      YAML + recursive-descent DDL type/decorator/rule parser -> datjit-core
datjit-corpus      Embedded + filesystem overlay corpus + remote updater -> datjit-core
datjit-generator   Seeded ChaCha8Rng generation engine & passes -> datjit-core
datjit-output      Format writers (JSON, CSV, SQL, YAML, NDJSON) -> datjit-core
datjit-llm         Optional live OpenAI-compatible HTTP LLM provider & cache -> datjit-core
datjit             Public facade (DatjitService, ServiceBuilder), helpers, and Send+Sync
                   DatjitRuntime / DocumentCompiler -> core, parser, generator, output, corpus
datjit-test        Test helpers (must_generate, must_rows, assert_golden_json) -> datjit
datjit-mcp         Hardened offline stdio JSON-RPC 2.0 MCP server -> datjit
datjit-repl        Interactive (rustyline) & scripted REPL -> datjit
datjit-cli         Clap CLI binary (8 subcommands: generate, validate, inspect, schema,
                   corpus, mcp, repl, version) -> datjit, corpus, llm, mcp, repl
```

### Hexagonal & Code Invariants

- Never add infrastructure, filesystem, network, or adapter dependencies to `datjit-core`.
- `unsafe_code = "forbid"` is enforced workspace-wide in `Cargo.toml`.
- Unified error type `DatjitError` (`crates/datjit-core/src/error.rs`); avoid `unwrap()`/`expect()` in library production code.
- `DEFAULT_ENTITY_VOLUME = 100` (`crates/datjit/src/service.rs` & `crates/datjit-generator`) is the default row count when an entity omits an explicit `volume:` entry.
- **Determinism contract**:
  - All randomness uses seeded `ChaCha8Rng` (including deterministic UUIDv4 generation and per-entity substreams).
  - Opt-in passes (`@series`/`@walk`/`@chain`, schema-fidelity decorators, `--profile`, `@dirty`) consume **0 RNG draws** when disabled.
  - Use `IndexMap` / `BTreeMap` / `BTreeSet` everywhere iteration order matters; never iterate `HashMap`/`HashSet` in order-sensitive code.
- Commit hygiene: never add `Co-Authored-By` trailers.

### Generation Pipeline (`crates/datjit-generator/src/engine.rs`)

1. Normalize schema (`normalize.rs`: polymorphic `<field>_type` discriminators, index normalization).
2. Plan entity order via Kahn's topological sort (`datjit-core/src/plan.rs`; self-references excluded; ties broken by declaration order).
3. For each entity in topological order:
   - Run row-generation loop with transactional snapshot/restore of `@unique` sets and `@auto` counters for `@strict` rule retries (`MAX_RULE_RETRIES = 10`, `MAX_UNIQUE_ATTEMPTS = 100`):
     - Coherence groups -> primary/auto/regular fields (including generation profile substitution `edge`/`hostile`) -> `@dependent_required` -> `@lookup` -> `@after`/`@before` -> `@min`/`@max`/`@emin`/`@emax` (pass 1) -> `@map` (pass 1) -> `@derived` / `@default_chain` / `@compute` -> `@min`/`@max`/`@emin`/`@emax` (pass 2) -> `@map` (pass 2) -> `@render(text)` -> `@timestamps` -> strip `@internal` -> `@strict`/`@probability` rules.
   - Apply post-row entity passes in deterministic order: stateful sequences (`@series`/`@walk`/`@chain`), `@coverage(all)` assignment (with scoped `@lookup` + `@render(text)` refresh), dataset-level `@warn` rules, cross-row rules, and `@dirty` corruption (with `@unique` collision rollback).

### Security Boundaries

- Offline by default; `--llm-live` is explicit opt-in (`datjit mcp` is permanently offline).
- Corpus traversal guards: `valid_locale` and `valid_overlay_key` (`crates/datjit-corpus/src/overlay.rs`).
- Hard caps: 4 MiB MCP line framing (`MAX_LINE_BYTES`), 4 MiB LLM HTTP response (`MAX_RESPONSE_BYTES`), 16 MiB overlay download (`MAX_OVERLAY_DOWNLOAD_BYTES`), 512 KiB MCP schema (`MAX_SCHEMA_BYTES`), 100,000 MCP rows (`MAX_TOTAL_ROWS`).

## Testing & Golden Snapshots

- **Golden suite** (`crates/datjit/tests/golden_test.rs`): auto-discovers every valid `tests/fixtures/*.yaml` (excluding `invalid.yaml`), generates with seed `42` (using documented small volume overrides only for `gl_string_rules` and `project_management` so every snapshot stays under 55 KiB), asserts byte-for-byte against `tests/golden/<stem>.json` plus `profile_edge.json` and `profile_hostile.json` (33 goldens total), and checks for orphan golden files.
- **CLI & E2E tests**: `crates/datjit-cli/tests/integration_test.rs`, `cli_binary_test.rs`, `corpus_integration_test.rs`.
- **Verus formal verification**: `proofs/` contains 16 standalone proof modules verified by `./scripts/verify-verus.sh` (which also enforces zero `assume`/`admit`/`external` bypasses). Whenever modifying a modeled algorithm (see `proofs/README.md`), update the corresponding proof module and run `just verify`.

## Specifications & Docs

- `docs/datjit-spec.md` — full DDL specification
- `docs/datjit-sources.md` — corpus data sources
- `proofs/README.md` — Verus theorem index
- `CHANGELOG.md`, `CONTRIBUTING.md`, `SECURITY.md` — release history and governance
