# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What is datjit

Deterministic synthetic data generator taking declarative YAML schemas (DDL — Data Domain Language) and producing test data in JSON, CSV, SQL (`postgres`, `mysql`, `sqlite`), YAML, or NDJSON. Shipped as an 11-crate hexagonal Rust workspace (`edition = "2021"`, MSRV `1.100`, `unsafe_code = "forbid"`) with a CLI, embeddable Rust facade/runtime, golden test harness, offline MCP server, interactive/scripted REPL, and a 16-module Verus formal verification suite.

## Commands

```bash
# Build
cargo build                                                      # all 11 crates
cargo build --release -p datjit-cli                              # release binary

# Test (the dev profile compiles datjit-core and datjit-generator with opt-level 2)
cargo test --workspace --all-features                            # full workspace test suite
cargo test -p datjit-generator                                   # single crate
just test-golden                                                 # 34 golden JSON snapshots
just update-golden                                               # UPDATE_GOLDENS=1 refresh

# Lint & format
cargo fmt --all
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings

# Formal verification (Verus — 16 modules, 427 verified, 0 errors)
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
datjit-corpus      Embedded + filesystem overlay corpus + remote updater (feature `updater`)
                   -> datjit-core
datjit-generator   Seeded ChaCha8Rng generation engine & passes -> datjit-core
datjit-output      Format writers (JSON, CSV, SQL, YAML, NDJSON) -> datjit-core
datjit-llm         Optional live OpenAI-compatible HTTP LLM provider -> datjit-core
                   (`CachedLlmProvider` is a library type; the CLI does not cache)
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
- `DEFAULT_ENTITY_VOLUME = 100` (`crates/datjit-core/src/plan.rs`, re-exported by `datjit`) is the default row count when an entity omits an explicit `volume:` entry. `Entity: ~` infers it from the `@count` of the owner (`resolve_volumes`).
- **Determinism contract**:
  - All randomness uses seeded `ChaCha8Rng` (including deterministic UUIDv4 generation and per-entity substreams).
  - Opt-in passes (`@series`/`@walk`/`@chain`, schema-fidelity decorators, `--profile`, `@dirty`) consume **0 RNG draws** when disabled.
  - Use `IndexMap` / `BTreeMap` / `BTreeSet` everywhere iteration order matters; never iterate `HashMap`/`HashSet` in order-sensitive code.
- Commit hygiene: never add `Co-Authored-By` trailers.

### Generation Pipeline (`crates/datjit-generator/src/engine.rs`)

1. Normalize schema (`normalize.rs`: polymorphic `<field>_type` discriminators, index normalization).
2. Plan entity order via Kahn's topological sort (`datjit-core/src/plan.rs`; self-references and reverse has-many fields excluded; ties broken by declaration order), and the order of the computed fields in a row (`plan::field_order`).
3. For each entity in topological order:
   - Prepare what must be known before the rows: stateful sequences (`@series`/`@walk`/`@chain`), the parents that `@coverage(all)` and `@count` hand out, and `@correlated` calibration.
   - Run the row loop. Each attempt is transactional: `@unique` sets (undo log) and `@auto` counters are rolled back when a `@strict` or `@probability` rule or a final `@unique` check rejects the row.
     - Coherence groups -> remaining fields in declaration order, each with its own substream (including profile substitution `edge`/`hostile`) -> implicit columns of `_meta` -> `@dependent_required` -> computed fields in dependency order (`@lookup`, `@from`, `@correlated`, `@after`/`@before`/`@within`, `@min`/`@max`/`@emin`/`@emax`, `@map`, `@derived`/`default_chain`/`compute`) -> rules and `unique(...)`. Rows stay typed: `@render(text)` and `@internal` are not applied here.
     - A row that is rejected is drawn again: 10 times as a whole (`MAX_WHOLE_ROWS`), then `repair.rs` changes only the fields that the violated rule reads. Which fields it may change next (those of other rules, references steered by `@coverage`, `@count` or a tight `@unique`) depends only on the number of the repair. A steered reference gets the next waiting parent after each rejection. The fields that decide the rules are settled before the rest of the row is drawn.
     - Limits (`engine.rs`): `MAX_ROW_RETRIES = 1000` in all for `@strict` rules and the final `@unique` check, `MAX_SOFT_RETRIES = 10` for `@probability` rules (the row that violates the fewest then passes with a warning), `MAX_UNIQUE_ATTEMPTS = 20_000` per value; with a live LLM 10 row retries and 100 unique attempts.
   - After the rows: `cross_row` rules; what reads a column that they set is computed again.
4. After all entities: fill reverse has-many fields (`[Child]`), compute the fields that read them, then run the rules that had to wait for them, and last the `@warn` rules.
5. When nothing reads the rows any more: `@dirty` corruption of all entities (with `@unique` collision rollback), then `finish_rows` applies `@render(text)` and strips `@internal`. Nothing may read a row after this step.

`GenerateOptions::max_work` limits the steps of a run (`work.rs`): values, visited rows and list elements, path hops and all retries. New loops over rows or elements must count their steps with `ctx.work`.

### Security Boundaries

- Offline by default; `--llm-live` is explicit opt-in (`datjit mcp` is permanently offline). The facade and MCP crates must not pull in network code (checked in CI).
- LLM keys (`crates/datjit-llm/src/http.rs`): `OPENAI_API_KEY` only to `https://api.openai.com`; `DATJIT_LLM_API_KEY` only to an endpoint set by the user, else OpenAI; never to an endpoint chosen by the schema. Redirects are not followed.
- The CLI reads installed corpus data from `--corpus-dir`, else `DATJIT_CORPUS_DIR`, else the user's data directory if it exists (`default_overlay_dir`). The facade and MCP server use embedded data unless given a directory. CLI tests must not see installed data (`bin()` in `cli_binary_test.rs`).
- Corpus traversal guards: `valid_locale` and `valid_overlay_key` (`crates/datjit-corpus/src/overlay.rs`).
- Index `where` and `method` are the only schema text copied into SQL unquoted; `crates/datjit-core/src/sql_fragment.rs` checks both.
- Hard caps: 4 MiB MCP line framing (`MAX_LINE_BYTES`), 4 MiB LLM HTTP response (`MAX_RESPONSE_BYTES`), 16 MiB overlay download (`MAX_OVERLAY_DOWNLOAD_BYTES`), 256 MiB corpus download (`MAX_DOWNLOAD_BYTES`), 512 KiB MCP schema (`MAX_SCHEMA_BYTES`), 100,000 MCP rows (`MAX_TOTAL_ROWS`), 32 MiB MCP output (`MAX_OUTPUT_BYTES`), 5,000,000 values and 256 MiB estimated before MCP generation (`MAX_GENERATED_VALUES`, `MAX_GENERATED_BYTES`), 10,000,000 work steps per MCP generation (`MAX_GENERATION_WORK`), 128 nested brackets (`MAX_NESTING_DEPTH`), 64 decorators in one place (`MAX_DECORATORS`), names of 1,024 bytes (`MAX_NAME_BYTES`), YAML aliases that repeat 4 times the text plus 1 MB (`yaml_guard.rs`), 1,000,000 expected elements in a nested value (`MAX_EXPECTED_ELEMENTS`).

## Testing & Golden Snapshots

- **Golden suite** (`crates/datjit/tests/golden_test.rs`): auto-discovers every valid `tests/fixtures/*.yaml` (excluding `invalid.yaml`), generates with seed `42` (using documented small volume overrides only for `gl_string_rules` and `project_management` so every snapshot stays under 55 KiB), asserts byte-for-byte against `tests/golden/<stem>.json` plus `profile_edge.json` and `profile_hostile.json` (34 goldens total), and checks for orphan golden files.
- **CLI & E2E tests**: `crates/datjit-cli/tests/integration_test.rs`, `cli_binary_test.rs`, `corpus_integration_test.rs`.
- **Verus formal verification**: `proofs/` contains 16 standalone proof modules verified by `./scripts/verify-verus.sh` (which also enforces zero `assume`/`admit`/`external` bypasses). Whenever modifying a modeled algorithm (see `proofs/README.md`), update the corresponding proof module and run `just verify`.

## Specifications & Docs

- `docs/datjit-spec.md` — full DDL specification
- `docs/corpus-sources.md` — downloadable corpus data and overlay files
- `docs/datjit-sources.md` — where to find more data
- `proofs/README.md` — Verus theorem index
- `CHANGELOG.md`, `CONTRIBUTING.md`, `SECURITY.md` — release history and governance
