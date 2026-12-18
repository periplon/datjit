# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- Full auto-discovered golden JSON snapshot regression suite (`crates/datjit/tests/golden_test.rs`)
  covering all 31 valid fixtures under `tests/fixtures/` plus `profile_edge.json` and
  `profile_hostile.json` (33 snapshots total), with deterministic seed `42` and an orphan-file
  guard.
- End-to-end integration tests for `ecommerce.yaml`, `indexes.yaml` (SQL `CREATE INDEX` in
  `manual`/`auto`/`none` modes), `time_series.yaml`, `dirty_data.yaml`, `schema_fidelity.yaml`,
  and `profiles.yaml` (`realistic`/`edge`/`hostile` across all output writers).
- Cross-platform release automation workflow (`.github/workflows/release.yml`) triggered on `v*`
  tags building native Linux (`x86_64`, `aarch64`) and macOS (`aarch64`, `x86_64`) archives with
  `SHA256SUMS` and automatic changelog release notes.
- Project governance documentation: `CHANGELOG.md`, `CONTRIBUTING.md`, and `SECURITY.md`.
- `justfile` targets `cover`, `install`, and `ci-full`.

### Fixed
- `datjit schema export -o <path>` now creates missing parent directories automatically.
- `Hash` implementation for `Value::Map` now delegates directly to `pairs.hash(state)` to match
  `Value::List` and `Value::Tuple`.

## [0.1.0] - 2026-12-18

### Added
- **11-crate hexagonal Rust workspace** (`unsafe_code = "forbid"`, MSRV `1.87`): `datjit-core`,
  `datjit-parser`, `datjit-corpus`, `datjit-generator`, `datjit-output`, `datjit-llm`, `datjit`,
  `datjit-test`, `datjit-mcp`, `datjit-repl`, and `datjit-cli`.
- **DDL language & parser (`datjit-parser`)**:
  - Primitives including `string`, `int`, `float`, `decimal(p, s)`, `bool`, `datetime`, `date`,
    `time`, `duration`, `uuid`, `bytes`, and free-form `json` (alias `object`).
  - Compound types (`[T]`, `{K: V}`, `(T1, T2)`, `T?`, `T1 | T2`), named types, inline & named
    enums, and entity references (`->Entity`, `->Entity.col`, `->[Entity]`, `<->Entity`, `->self?`,
    and polymorphic unions `->A | ->B` with automatic `<field>_type` discriminators).
  - Semantic types across `person`, `email`, `phone`, `address`, `geo`, `currency`, `text`,
    `product`, `company`, `job`, `color`, `file`, `hash`, `ecommerce`, `accounting`, and custom
    corpus overlays.
  - Statistical distributions (`uniform`, `normal`, `lognormal`, `exponential`, `geometric`,
    `zipf`, `bimodal`, `weighted`) and JSON-Schema-style constraints (`@range`, `@min`, `@max`,
    `@emin`, `@emax`, `@len`, `@multiple_of`, `@unique`, `@unique_items`, `@pattern`, `@values`,
    `@default`, `@null_rate`, `@dependent_required`).
  - Coherence groups (`_coherence`), derived/computed fields (`@derived`, `@from`), entity
    metadata (`@timestamps`, `@dirty`, `@llm`), `_indexes` declarations, and `@strict`/`@warn`
    cross-field and cross-entity rules.
- **Deterministic generation engine (`datjit-generator`)**:
  - Seeded `ChaCha8Rng` with per-entity substreams and Kahn topological ordering
    (`DEFAULT_ENTITY_VOLUME = 100`).
  - Schema-fidelity primitives: `@render(text)`, `@lookup(ref, field)`, alternate-key references
    `->Entity.col` + `@coverage(all)`, sibling/date bounds `@min`/`@max`/`@emin`/`@emax` +
    `@after`/`@before`, and in-row `@map(...)` tables.
  - Time-series & stateful decorators: `@series(start=, interval=, jitter=)`,
    `@walk(start=, drift=, volatility=, min=, max=)`, and `@chain("...", start=)`.
  - Negative-testing generation profiles (`realistic`, `edge`, `hostile`) with `@profile(realistic)`
    opt-outs and key/reference exemptions.
  - Deterministic dirty-data injection (`@dirty` per field, per entity, or global `--dirty-rate`)
    with safety exemptions and `@unique` collision rollback.
  - Offline-by-default deterministic LLM stubs (`@llm`, `@llm_values`) with optional live
    OpenAI-compatible HTTP provider and caching (`datjit-llm`, enabled only via `--llm-live`).
- **Output writers (`datjit-output`)**: JSON (compact & pretty), CSV, NDJSON/JSONL, YAML, and
  SQL (`postgres`, `mysql`, `sqlite`) with type-aware JSON column quoting and dialect-aware
  `CREATE [UNIQUE] INDEX` emission (`manual`, `auto`, `none`).
- **Corpus management (`datjit-corpus`)**: Embedded weighted corpus with filesystem overlay
  loading (`--corpus-dir` / `DATJIT_CORPUS_DIR`), strict `valid_locale` / `valid_overlay_key`
  path-traversal guards, and downloadable remote sources with a 16 MiB download cap.
- **Public facade, runtime & test harness (`datjit`, `datjit-test`)**: `DatjitService`,
  `ServiceBuilder`, one-call helpers, `Send + Sync` `DatjitRuntime` + `DocumentCompiler`, schema
  introspection (`SchemaSummary`, `diff_schema_summaries`, `DependencyGraph`), and
  `assert_golden_json` / `must_generate` / `must_rows`.
- **Hardened offline MCP server (`datjit-mcp`)**: Stdio JSON-RPC 2.0 server exposing `generate`,
  `validate`, `inspect`, and `sample` with 4 MiB line cap, 512 KiB schema cap, and 100,000-row
  volume cap.
- **Interactive & scripted REPL (`datjit-repl`)**: Line-edited interactive shell with tab
  completion plus piped scripted mode.
- **CLI (`datjit-cli`)**: 8 subcommands (`generate`, `validate`, `inspect`, `schema`, `corpus`,
  `mcp`, `repl`, `version`) with structured exit codes (`0` success, `1` runtime/validation error,
  `2` usage error).
- **Verus formal verification suite (`proofs/`)**: 16 proof modules with 385 machine-checked
  obligations and 0 errors covering topological sort, bounds/multiples, weighted CDF, coverage
  bijection, time-series state machines, dirty/profile passes, SQL escaping/clamping, Luhn check
  digits, schema-diff algebra, normalization idempotence, MCP/overlay safety, bounded JSON & UTF-8
  clamping, engine rollback/retries, MCP framing/dispatch, `@lookup`/date offsets, and YAML/pattern
  expansion.
