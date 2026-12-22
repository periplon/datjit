# Contributing to `datjit`

Thank you for your interest in contributing to `datjit`. This guide documents the
architecture rules, quality gates, and conventions every pull request is expected
to follow.

## Prerequisites

- **Rust toolchain**: MSRV is **Rust `1.100`** (edition `2021`, see [`Cargo.toml`](Cargo.toml)),
  with `rustfmt` and `clippy` components installed.
- **[`just`](https://github.com/casey/just)** (optional but recommended) for running
  workspace tasks defined in [`justfile`](justfile).
- **[Verus](https://github.com/verus-lang/verus)** (optional locally, enforced in CI)
  if you modify formally verified algorithms or files under [`proofs/`](proofs/).

## Hexagonal Workspace Architecture

`datjit` is an **11-crate** Cargo workspace organized around hexagonal architecture.
Dependencies strictly flow inward toward `datjit-core`:

```text
datjit-core        Domain model, value types, pure domain logic, errors, and port traits
                   (ZERO internal or infrastructure dependencies)
  ▲
  ├── datjit-parser      YAML + recursive-descent DDL parser
  ├── datjit-corpus      Embedded & overlay corpus registry + remote source updater
  ├── datjit-generator   Seeded ChaCha8Rng generation engine & passes
  ├── datjit-output      Format writers (JSON, CSV, SQL, YAML, NDJSON)
  └── datjit-llm         Optional live OpenAI-compatible HTTP provider
        ▲
        └── datjit       Public facade (DatjitService), helpers, and DatjitRuntime
              ▲
              ├── datjit-test   Reusable test helpers & golden JSON snapshot assertions
              ├── datjit-mcp    Hardened offline stdio JSON-RPC 2.0 MCP server
              ├── datjit-repl   Interactive & scripted REPL
              └── datjit-cli    CLI binary (8 subcommands via clap)
```

### Dependency & Code Rules

- **`datjit-core` stays pure**: never add infrastructure, networking, filesystem, or
  adapter crate dependencies to `datjit-core`.
- **No `unsafe`**: `#![forbid(unsafe_code)]` is enforced workspace-wide via
  `[workspace.lints.rust]`.
- **Explicit errors**: return `Result<T, DatjitError>` across library APIs; avoid
  `unwrap()` / `expect()` in library production code.
- **Determinism contract**:
  - All randomness flows through seeded `ChaCha8Rng` (or injected port traits).
  - Opt-in features (`@series`, `@walk`, `@chain`, `@dirty`, `--profile`, schema-fidelity
    decorators) must consume **zero RNG draws** when disabled so untouched schemas remain
    byte-for-byte identical.
  - Use `IndexMap` or `BTreeMap` / `BTreeSet` wherever iteration order affects output;
    never iterate a `HashMap` or `HashSet` in order-sensitive code.
- **Superset preservation**: do not break or remove existing DDL syntax, CLI flags,
  output formats, or public facade APIs without a documented migration plan.

## Local Workflow & Quality Gates

Run the standard CI gate from the repository root before opening a PR:

```bash
just ci
```

This runs:

1. `cargo fmt --all -- --check`
2. `cargo clippy --workspace --all-targets --all-features -- -D warnings`
3. `cargo test --workspace --all-features`

The `dev` profile compiles `datjit-core` and `datjit-generator` with `opt-level = 2`
(see [`Cargo.toml`](Cargo.toml)). Without it, the tests that bring the MCP server to its work
limit are slow.

Additional useful targets:

```bash
just test-golden     # Run the 34-snapshot golden JSON regression suite
just update-golden   # Intentionally refresh golden snapshots (UPDATE_GOLDENS=1)
just verify          # Run all 16 Verus formal proof modules (427 obligations)
just ci-full         # fmt-check + lint + test + Verus verification
just cover           # Line coverage via cargo-llvm-cov (when installed)
```

The property tests in `crates/datjit-generator/tests/repair_property_test.rs` generate random
schemas with rules that have a solution. After a change to row repair, run them longer:

```bash
REPAIR_CASES=20000 cargo test --release -p datjit-generator --test repair_property_test -- --nocapture
```

SQL output can be loaded into real servers. Name a client for each; CI does this too:

```bash
DATJIT_TEST_POSTGRES="psql -qAt -v ON_ERROR_STOP=1 -h localhost -U postgres" \
DATJIT_TEST_MYSQL="mysql -N --default-character-set=utf8mb4 -h 127.0.0.1 -u root" \
  cargo test -p datjit --test sql_dialect_test
```

## Golden Snapshots

Every valid fixture in `tests/fixtures/*.yaml` (everything except `invalid.yaml`) is
auto-discovered by [`crates/datjit/tests/golden_test.rs`](crates/datjit/tests/golden_test.rs)
and compared byte-for-byte against `tests/golden/<stem>.json` (plus `profile_edge.json`
and `profile_hostile.json`).

- Do not silently alter golden snapshots.
- If a change intentionally alters generated output, refresh snapshots via
  `just update-golden`, inspect `git diff tests/golden/`, and explain the exact reason
  for the diff in your PR description.

## Pull Requests & Commit Style

- Keep PRs focused on a single cohesive change.
- Use concise imperative conventional commits in lowercase present tense:
  - `feat: add ...`
  - `fix: handle ...`
  - `refactor: simplify ...`
  - `test: cover ...`
  - `docs: update ...`
  - `chore: bump ...`
- Do **not** include `Co-Authored-By` trailers in commit messages.
- If you change a formally verified algorithm in `datjit-core`, `datjit-generator`,
  `datjit-output`, `datjit-corpus`, `datjit-mcp`, or `datjit-repl`, update the
  corresponding proof under [`proofs/`](proofs/) and verify `just verify` passes with
  0 errors.
