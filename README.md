# datjit

Deterministic synthetic data generation from declarative YAML schemas (**DDL** — Data Domain Language). Define entities, relationships, statistical distributions, temporal sequences, schema-fidelity rules, and negative-testing profiles once, then emit reproducible datasets in **JSON**, **CSV**, **NDJSON/JSONL**, **YAML**, or **SQL** (`postgres`, `mysql`, `sqlite`).

- **Offline-by-default & deterministic**: seeded `ChaCha8Rng` with per-entity substreams and zero RNG draws for disabled opt-in features.
- **Memory-safe & formally verified**: `#![forbid(unsafe_code)]` across all 11 workspace crates and **16 Verus proof modules (385 verified obligations, 0 errors)** covering core algorithms and security boundaries.
- **Multi-surface**: CLI binary (`datjit`), embeddable Rust facade & runtime (`datjit`), golden-testing crate (`datjit-test`), hardened offline MCP server (`datjit mcp`), and interactive/scripted REPL (`datjit repl`).

## Quick Start

Install from source (MSRV **Rust 1.87**):

```bash
cargo install --path crates/datjit-cli
# or: just install
```

Define a schema (`schema.yaml`):

```yaml
domain: my_app
seed: 42

volume:
  User: 100

entities:
  User:
    id: uuid @primary
    name: person.full
    email: email @unique @from(name)
    age: int @range(18..65)
    active: bool
```

Generate data:

```bash
datjit generate schema.yaml --seed 42                           # Compact JSON to stdout
datjit generate schema.yaml --seed 42 --pretty                  # Pretty JSON
datjit generate schema.yaml -f csv -o out.csv                   # CSV to file
datjit generate schema.yaml -f sql --sql-indexes auto           # SQL DDL + indexes + INSERTs
datjit generate schema.yaml --profile hostile --dirty-rate 0.1  # Negative-testing & messy data
```

## The DDL Language

Fields combine a **type expression** with **decorators** that control distribution, constraints, cross-field fidelity, stateful sequences, and corruption.

### Types

| Category | Examples |
|----------|----------|
| Primitives | `string`, `string(50)`, `int`, `int(32)`, `float`, `float(32)`, `decimal(10, 2)`, `bool`, `datetime`, `date`, `time`, `duration`, `uuid`, `bytes`, `json` (alias `object`) |
| Semantic | `person.full`, `email`, `phone`, `address.city`, `company.name`, `job.title`, `currency.usd`, `ecommerce.order_status`, `accounting.group`, custom overlays (`custom.planet`) |
| Enums | `enum(active, inactive, suspended)` or named `enums:` blocks |
| References | `->User`, `->User?`, `->User.custom_userid` (alternate key), `->[Tag]`, `<->Tag`, `->self?`, `->User \| ->Org` (polymorphic with automatic `<field>_type` discriminator) |
| Compound | `[int]`, `[json]`, `{string: int}`, `(float, float)`, `string?`, `string \| int` |
| Named | `Address` (reusable structs declared under `types:`) |

### Core Decorators & Distributions

```yaml
id: uuid @primary                                        # primary key
email: email @unique @from(name)                         # unique + derived from sibling
age: int @range(18..95) @dist(normal, mu=35, sigma=12)   # constrained + distributed
tier: enum(free, pro, enterprise) @dist(70, 25, 5)       # weighted enum
sku: string @pattern("SKU-{AA}-{0000}")                  # template pattern
price: decimal(10, 2) @range(0.05..5000) @multiple_of(0.05)
score: float @emin(0) @emax(10)                          # exclusive bounds
tags: "[string] @count(1..5) @unique_items"              # bounded unique array
avatar: url.avatar? @null_rate(0.3)                      # 30% null
api_version: string @values("v2")                        # constant / enumerated values
total: float @derived(base_price + tax_amount)           # computed expression
```

Supported distributions: `uniform`, `normal`, `lognormal`, `exponential`, `geometric`, `zipf`, `bimodal`, `weighted`.

### Schema-Fidelity Primitives

Opt-in decorators keep replicated or all-text schemas typed during generation (consuming zero RNG draws when unused):

- `@render(text)` — sample through the typed generator, then stringify at emit (e.g., stringified dates or amounts).
- `@lookup(refField, takeField)` — copy a column from the target row referenced by `refField` (including across to-many references).
- `->Entity.column` + `@coverage(all)` — join on an alternate business key and guarantee every target row is referenced (bijection when volumes match).
- `@min` / `@max` / `@emin` / `@emax` (literal or sibling field) and `@after` / `@before(src[, lo..hi])` — cross-field numeric and date ordering, plus expression helpers `add_days(date, n)` and `date_diff(a, b)`.
- `@map(srcField, k=v, ..., default=...)` — deterministic in-row lookup table.

### Time-Series & Stateful Sequences

Generate ordered temporal/stateful progressions per entity from isolated seeded substreams:

```yaml
entities:
  Metric:
    id: uuid @primary
    ts: datetime @series(start=2026-01-01T00:00:00Z, interval=1m, jitter=10s)
    value: float @walk(start=100, drift=0.5, volatility=2.5, min=0, max=200)
    status: OrderStatus @chain("pending>shipped:0.8, pending>cancelled:0.2, shipped>delivered:1.0", start=pending)
```

### Negative-Testing Profiles & Dirty-Data Injection

- **Generation profiles** (`--profile realistic|edge|hostile`):
  - `realistic` (default): normal statistical sampling.
  - `edge`: boundary values (empty/long strings, RTL/emoji/combining Unicode, numeric min/max honoring `@range`, epoch dates, all-zero UUIDs).
  - `hostile`: adds adversarial SQL/CSV/spreadsheet injection shapes, 4 KiB payloads, and mixed-script homoglyphs (no NUL bytes).
  - Keys, references, discriminators, coherence members, `@unique`, `@pattern`, `@derived`, and `@profile(realistic)` fields remain protected.
- **Dirty data** (`@dirty(rate=0.2, typo, case, whitespace, null, format_mix, duplicate)` per field or entity `_meta`, or global `--dirty-rate R`): injects deterministic real-world messiness while protecting primary keys, references, and rolling back `@unique` collisions.

### Indexes, Coherence, Rules, and LLM Fields

- **`_indexes`**: declare entity SQL indexes (`fields`, `unique`, `where`, `method`) emitted by the SQL writer under `--sql-indexes manual|auto|none` (`auto` also infers indexes for `@unique` fields, references, and polymorphic discriminators).
- **`_coherence`**: correlate sibling fields (e.g., `location: [city, state, zip, timezone, phone]` or `identity: [first_name, last_name, email]`).
- **`rules:`**: cross-field and cross-entity invariants with `@strict` (transactional row retry with rollback) or `@warn` (diagnostics emitted to stderr / `WarningSink`).
- **`@llm("...")` & `@llm_values(...)`**: offline-by-default deterministic stub synthesis; pass `--llm-live` to call a configured OpenAI-compatible HTTP endpoint via `datjit-llm` (with response caching and a 4 MiB body cap).

## CLI Reference

`datjit` ships **8 subcommands** with structured exit codes (`0` success, `1` runtime/validation error, `2` CLI usage error):

### `generate`

```text
datjit generate <schema.yaml> [OPTIONS]

Options:
  -o, --output <path>           Output file (default or '-': stdout; auto-creates parent dirs)
  -f, --format <fmt>            json | csv | ndjson (jsonl) | yaml (yml) | sql (default: json)
      --seed <N>                Override seed (signed or unsigned integer)
      --locale <bcp47>          Override locale (e.g. en-US)
      --profile <profile>       realistic | edge | hostile (default: realistic)
      --volume <Entity=N,...>   Override row count per entity (repeatable or comma-separated)
      --entity <name>           Emit only this entity (full graph generated for determinism)
      --sql-dialect <dialect>   postgres (pg/postgresql) | mysql | sqlite (default: postgres)
      --sql-indexes <mode>      manual | auto | none (default: manual)
      --pretty                  Pretty-print output where supported
      --dry-run                 Validate and print generation plan without emitting data
      --corpus-dir <dir>        Load custom corpus JSON overlays from this directory
      --llm-live                Enable live HTTP LLM calls instead of offline stubs
      --dirty-rate <0..1>       Global dirty-data corruption rate (default: 0.0)
```

### `validate`

```bash
datjit validate <schema.yaml> [--corpus-dir <dir>]
```

Parses and statically validates a DDL schema (cycles with explicit paths, unknown references, type/decorator compatibility, corpus keys). Prints `OK` and exits `0` on success.

### `inspect`

```bash
datjit inspect <schema.yaml> [--infer-tools]
```

Prints domain metadata, entities, fields/decorators, dependency graph, volume plan (`DEFAULT_ENTITY_VOLUME = 100`), enums, rules, and (with `--infer-tools`) inferred CRUD & MCP tool definitions.

### `schema`

```bash
datjit schema export <schema.yaml> [-o <path>] [--format json|yaml]
datjit schema diff <old> <new> [--format text|json] [--strict]
datjit schema deps <schema.yaml> [--format text|dot|mermaid]
```

- `export`: writes a canonical, CI-committable schema summary signature.
- `diff`: compares YAML schemas or exported JSON summaries, classifying each change as breaking or compatible (`--strict` exits `1` on breaking changes).
- `deps`: prints the entity dependency graph in text, Graphviz `dot`, or Mermaid `flowchart LR`.

### `corpus`

```bash
datjit corpus list [--corpus-dir <dir>]
datjit corpus info [--corpus-dir <dir>]
datjit corpus update [--corpus-dir <dir>] [--source key=url,...]
```

Lists active embedded and overlay corpus keys, reports installed data statistics, or downloads built-in / custom overlay JSON sources (subject to `valid_locale` / `valid_overlay_key` traversal guards and a 16 MiB cap).

### `mcp`

```bash
datjit mcp
```

Runs a hardened, permanently offline **Model Context Protocol (MCP)** server over stdio using newline-delimited JSON-RPC 2.0. Exposes four tools:

| Tool | Purpose |
|------|---------|
| `generate` | Parse, validate, and generate formatted output (seed defaults to `0`, never wall-clock) |
| `validate` | Statically validate a YAML DDL schema |
| `inspect` | Inspect schema summary, volumes, and dependency graph |
| `sample` | Sample `1..=100` deterministic values for any semantic type |

Hard safety limits enforced on every request: **4 MiB** JSON-RPC line cap, **512 KiB** schema cap, and **100,000** total rows per call.

### `repl`

```bash
datjit repl [schema.yaml]
```

Starts an interactive `rustyline` shell (with tab completion and persistent history) when stdin is a TTY, or executes newline-delimited scripts when stdin is piped. Supported commands: `load`, `reload`, `show`, `set`, `generate`, `validate`, `inspect`, `schema`, `corpus`, `formats`, `sample`, `help`, `history`, `clear`, `exit`/`quit`.

### `version`

```bash
datjit version
```

Prints `datjit v<version>` and exits.

## Rust Library API

Depend on the root `datjit` facade crate (and `datjit-test` in `[dev-dependencies]`):

```rust
use datjit::{DatjitRuntime, DatjitService, RunOptions, Runtime, ValueRequest};

// High-level service facade
let svc = DatjitService::builder().with_seed(42).build()?;
let doc = svc.parse(schema_yaml)?;
svc.validate(&doc)?;
let dataset = svc.generate(&doc)?;

// Immutable Send + Sync embeddable runtime
let runtime = DatjitRuntime::new_default();
let rows = runtime.generate_entity(&doc, "User", &RunOptions::new().with_seed(42))?;
let mut req = ValueRequest::semantic("email");
req.seed = Some(42);
let email = runtime.generate_value(&req)?;
```

In integration tests, `datjit-test` provides `must_generate`, `must_rows`, `assert_golden_json`, and `update_golden_json` (refreshable via `UPDATE_GOLDENS=1`).

## Architecture

Hexagonal architecture across **11 Cargo workspace crates** (`unsafe_code = "forbid"`):

```text
datjit-core        Domain model, value types, pure domain logic, errors, port traits (zero infra deps)
datjit-parser      YAML + recursive-descent DDL type, decorator, and rule parser
datjit-corpus      Embedded & filesystem overlay corpus registry + remote source updater
datjit-generator   Seeded ChaCha8Rng engine (toposort, coherence, passes, time-series, dirty, profiles)
datjit-output      Format writers implementing OutputWriter (JSON, CSV, SQL, YAML, NDJSON)
datjit-llm         Optional live OpenAI-compatible HTTP LLM provider & cache
datjit             Public facade (DatjitService), helpers, and Send+Sync DatjitRuntime
datjit-test        Reusable test helpers & golden JSON snapshot assertions
datjit-mcp         Hardened offline stdio JSON-RPC 2.0 MCP server
datjit-repl        Interactive (rustyline) and scripted REPL
datjit-cli         Clap CLI binary exposing all 8 subcommands
```

Dependencies strictly flow inward: adapters depend on `datjit-core` (or the `datjit` facade), and `datjit-core` depends on no internal workspace crates.

## Formal Verification (Verus)

`datjit` includes a machine-checked [Verus](https://github.com/verus-lang/verus) formal verification suite under [`proofs/`](proofs/README.md):

- **16 proof modules**, **385 verified obligations**, **0 errors**, **0 `assume`/`admit`/`external` bypasses**.
- Covers Kahn topological sort & constructive cycle witnesses, numeric bounds & Euclidean multiple snapping, weighted CDF equivalence, Fisher-Yates `@coverage(all)` bijections, `@series`/`@walk`/`@chain` state machines, dirty-data rollback & profile substitution, SQL escaping & UTF-8 identifier clamping, ISO/IEC 7812 Luhn check digits, schema-diff algebra, index/discriminator normalization idempotence, MCP framing/dispatch & overlay path-traversal safety, bounded JSON trees, transactional `@strict`/`@unique` rollback, `@lookup`/date offsets, and YAML/pattern expansion.

Run locally with:

```bash
just verify
# or: ./scripts/verify-verus.sh
```

## Development & Governance

```bash
just ci              # fmt-check + clippy (-D warnings) + cargo test --workspace --all-features
just test-golden     # Run all 33 deterministic golden JSON snapshots
just update-golden   # Refresh golden snapshots (UPDATE_GOLDENS=1)
just verify          # Run all 16 Verus formal proof modules
just ci-full         # Full CI + Verus verification
just cover           # Workspace line coverage (requires cargo-llvm-cov)
```

- [CHANGELOG.md](CHANGELOG.md) — release history and notable changes
- [CONTRIBUTING.md](CONTRIBUTING.md) — architecture rules, workflow, and PR conventions
- [SECURITY.md](SECURITY.md) — vulnerability reporting, offline threat model, and safety caps
- [proofs/README.md](proofs/README.md) — Verus theorem index and verified invariants
- [docs/datjit-spec.md](docs/datjit-spec.md) — full DDL language specification
- [docs/datjit-sources.md](docs/datjit-sources.md) — corpus data sources

## License

MIT
