# datjit

Deterministic synthetic data generation from declarative YAML schemas (**DDL** — Data Domain Language). Define entities, relationships, statistical distributions, temporal sequences, schema-fidelity rules, and negative-testing profiles once, then emit reproducible datasets in **JSON**, **CSV**, **NDJSON/JSONL**, **YAML**, or **SQL** (`postgres`, `mysql`, `sqlite`).

- **Offline-by-default & deterministic**: seeded `ChaCha8Rng` with per-entity substreams and zero RNG draws for disabled opt-in features.
- **Memory-safe & formally verified**: `#![forbid(unsafe_code)]` across all 11 workspace crates and **16 Verus proof modules (427 verified obligations, 0 errors)** covering core algorithms and security boundaries.
- **Multi-surface**: CLI binary (`datjit`), embeddable Rust facade & runtime (`datjit`), golden-testing crate (`datjit-test`), hardened offline MCP server (`datjit mcp`), and interactive/scripted REPL (`datjit repl`).

## Quick Start

Install from source (MSRV **Rust 1.100**):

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

Fields combine a **type expression** with **decorators** that control distribution, constraints, cross-field fidelity, stateful sequences, and corruption. The [language specification](docs/datjit-spec.md) describes all of them. YAML blocks that start with `# fragment` show only a part of a schema.

### Types

| Category | Examples |
|----------|----------|
| Primitives | `string`, `string(50)`, `int`, `int(32)`, `float`, `float(32)`, `decimal(10, 2)`, `bool`, `datetime`, `date`, `time`, `duration`, `uuid`, `bytes`, `json` (alias `object`) |
| Semantic | `person.full`, `email`, `phone`, `address.city`, `company.name`, `job.title`, `currency.usd`, `currency(JPY)`, `ecommerce.order_status`, `erp.uom`, `taxonomy.naics_code`, `accounting.group`, custom overlays (`custom.planet`) |
| Enums | `enum(active, inactive, suspended)` or named `enums:` blocks |
| References | `->User`, `->User?`, `->User.custom_userid` (alternate key), `->[Tag]`, `<->Tag`, `->self?`, `->User \| ->Org` (polymorphic with automatic `<field>_type` discriminator), `[Post]` or `[Post.author]` (the posts that refer to this row) |
| Compound | `[int]`, `[json]`, `{string: int}`, `(float, float)`, `string?`, `string \| int` |
| Named | `Address` (reusable structs declared under `types:`) |

### Core Decorators & Distributions

```yaml
# fragment
id: uuid @primary                                        # primary key
name: person.full
email: email @unique @from(name)                         # unique + derived from sibling
age: int @range(18..95) @dist(normal, mu=35, sigma=12)   # constrained + distributed
tier: enum(free, pro, enterprise) @dist(70, 25, 5)       # weighted enum
sku: string @pattern("SKU-{AA}-{0000}")                  # template pattern
plate: string @pattern("^[A-Z]{2}\d{3}$")                # regular expression
price: decimal(10, 2) @range(0.05..5000) @multiple_of(0.05)
score: float @emin(0) @emax(10)                          # exclusive bounds
tags: "[string] @count(1..5) @unique_items"              # bounded unique array
avatar: url.avatar? @null_rate(0.3)                      # 30% null
api_version: string @values("v2")                        # constant / enumerated values
total: float @derived(round(price * 1.21, 2))            # computed expression
rating: float @range(1..5) @correlated(score, r=0.8)     # statistical correlation
```

Supported distributions: `uniform`, `normal`, `lognormal`, `exponential`, `geometric`, `zipf`, `bimodal`, `weighted`.

### Schema-Fidelity Primitives

Opt-in decorators keep replicated or all-text schemas typed during generation (consuming zero RNG draws when unused):

- `@render(text)` — sample through the typed generator, then stringify at emit (e.g., stringified dates or amounts). Rules and other fields read the typed value.
- `@lookup(refField, takeField)` — copy a column from the target row referenced by `refField` (across a to-many reference, into a list field).
- `->Entity.column` + `@coverage(all)` — join on an alternate business key and guarantee every target row is referenced (bijection when volumes match).
- `[Post] @count(2..5)` — the reverse side of a reference: lists of child keys that `@derived(count(posts))` and `sum(posts.score)` can read. `Post: ~` under `volume:` infers the number of posts from it.
- `@min` / `@max` / `@emin` / `@emax` (literal or sibling field) and `@after` / `@before(src[, lo..hi])` — cross-field numeric and date ordering, `@within(30d, src)` for dates near another one, plus expression helpers `add_days(date, n)` and `date_diff(a, b)`.
- `@map(srcField, k=v, ..., default=...)` — deterministic in-row lookup table.

### Time-Series & Stateful Sequences

Generate ordered temporal/stateful progressions per entity from isolated seeded substreams:

```yaml
domain: metrics
enums:
  OrderStatus: [pending, shipped, delivered, cancelled]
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
- **Dirty data** (`@dirty(rate=0.2, typo, case, whitespace, null, format_mix, duplicate)` per field or entity `_meta`, or global `--dirty-rate R`): injects deterministic real-world messiness as the last step, while leaving primary keys, references, computed fields and `@unique` values intact.

### Indexes, Coherence, Rules, and LLM Fields

- **`_indexes`**: declare entity SQL indexes (`fields`, `unique`, `where`, `method`), or a single-field index with `@index`, emitted by the SQL writer under `--sql-indexes manual|auto|none` (`auto` also infers indexes for `@unique` fields, references, and polymorphic discriminators).
- **`_coherence`**: correlate sibling fields (e.g., `location: [city, state, zip, timezone, phone]` or `identity: [first_name, last_name, email]`). The members are recognized by their type.
- **`rules:`**: cross-field and cross-entity invariants. Rules are `@strict` by default: a row that breaks one is drawn again, first as a whole and then only in the fields that the rule reads, and generation fails if none can be found after 1,000 retries. `@probability(p)` enforces a rule in a share of the rows, and `@warn` only reports it on stderr / `WarningSink`. `unique(A.x, A.y)` and `cross_row` rules look at several rows.
- **`@llm("...")` & `@llm_values(...)`**: offline-by-default deterministic stub synthesis; pass `--llm-live` to call a configured OpenAI-compatible HTTP endpoint via `datjit-llm` (4 MiB body cap, failed requests retried up to 3 times). Replies are not cached.

## CLI Reference

`datjit` ships **8 subcommands** with structured exit codes (`0` success, `1` runtime/validation error, `2` CLI usage error). A failed corpus update, a REPL script with a failed command, and `schema diff --strict` with breaking changes also exit with `1`.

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
      --corpus-dir <dir>        Load corpus data and overlays from this directory
                                (default: $DATJIT_CORPUS_DIR, else installed data)
      --llm-live                Enable live HTTP LLM calls instead of offline stubs
      --llm-endpoint <url>      Send LLM requests here instead of to the schema's endpoint
                                (default: $DATJIT_LLM_ENDPOINT; requires --llm-live;
                                an http(s) URL with a host)
      --dirty-rate <0..1>       Global dirty-data corruption rate (default: 0.0)
```

The same schema, options and seed always give the same output. The date `now` is fixed at `2026-01-15T10:30:00Z`, and without any seed the seed is `0`. Warnings go to stderr.

With `--llm-live`, API keys come from the environment. `OPENAI_API_KEY` is sent only to `https://api.openai.com`. `DATJIT_LLM_API_KEY` is sent to the endpoint you set with `--llm-endpoint` or `DATJIT_LLM_ENDPOINT`, or else to `https://api.openai.com`, and never to an endpoint that only the schema names. A key written in the schema (`generation.llm.api_key`) goes to the endpoint in use.

SQL output has a `PRIMARY KEY` for every table with a primary key. A comment that starts with `-- datjit:` marks what the dialect could not express, such as a partial index in MySQL. A NUL character in a name or value is an error.

### `validate`

```bash
datjit validate <schema.yaml> [--corpus-dir <dir>]
```

Parses and statically validates a DDL schema (cycles with explicit paths, unknown names of keys, fields, entities and functions, type/decorator compatibility, corpus keys). Prints `OK` and exits `0` on success. It also warns on stderr about parts of the schema that are probably a mistake, such as an unknown decorator or one that has no effect on its field. `generate`, also with `--dry-run`, prints the same warnings; the exit code stays `0`.

### `inspect`

```bash
datjit inspect <schema.yaml> [--infer-tools]
```

Prints domain metadata, entities, fields/decorators, dependency graph, volume plan (100 rows by default), enums, rules, and (with `--infer-tools`) inferred CRUD & MCP tool definitions.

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

Lists active embedded and overlay corpus keys, reports installed data statistics, or downloads the 46 built-in sources or custom overlay JSON sources (at most 16 MiB each).

Installed data is used automatically. `corpus update` writes to, and the other commands read from, the directory given by `--corpus-dir`, else by the environment variable `DATJIT_CORPUS_DIR`, else `~/.datjit/corpus` (`$XDG_DATA_HOME/datjit/corpus` if set). Whatever is not installed comes from the embedded corpus. The same schema and seed can therefore give other values on a machine with other data; name an empty directory with `--corpus-dir` to use embedded data only. `datjit mcp` always uses embedded data only, and so does the Rust library unless you give it a directory. See [docs/corpus-sources.md](docs/corpus-sources.md).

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

Hard safety limits enforced on every request: **4 MiB** JSON-RPC line, **512 KiB** schema, **100,000** total rows, **32 MiB** of output, an estimate of at most **5,000,000** values and **256 MiB** of data before generation starts, and **10,000,000** work steps during generation (values generated, rows visited, retries). The step limit uses no clock, so a request passes or fails in the same way on every machine.

Supported protocol versions are `2025-06-18` (default), `2025-03-26` and `2024-11-05`; JSON-RPC batches are accepted with `2025-03-26` only. Warnings are part of the tool result.

### `repl`

```bash
datjit repl [schema.yaml] [--corpus-dir <dir>]
```

Starts an interactive `rustyline` shell (with tab completion and persistent history) when stdin is a TTY, or executes newline-delimited scripts when stdin is piped. Quote arguments that contain spaces. Supported commands: `load`, `reload`, `show`, `set`, `generate`, `validate`, `inspect`, `schema`, `corpus`, `formats`, `sample`, `help`, `history`, `clear`, `exit`/`quit`.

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
datjit-llm         Optional live OpenAI-compatible HTTP LLM provider, and a cache for library use
datjit             Public facade (DatjitService), helpers, and Send+Sync DatjitRuntime
datjit-test        Reusable test helpers & golden JSON snapshot assertions
datjit-mcp         Hardened offline stdio JSON-RPC 2.0 MCP server
datjit-repl        Interactive (rustyline) and scripted REPL
datjit-cli         Clap CLI binary exposing all 8 subcommands
```

Dependencies strictly flow inward: adapters depend on `datjit-core` (or the `datjit` facade), and `datjit-core` depends on no internal workspace crates.

## Formal Verification (Verus)

`datjit` includes a machine-checked [Verus](https://github.com/verus-lang/verus) formal verification suite under [`proofs/`](proofs/README.md):

- **16 proof modules**, **427 verified obligations**, **0 errors**, **0 `assume`/`admit`/`external` bypasses**.
- Covers Kahn topological sort & constructive cycle witnesses, numeric bounds & Euclidean multiple snapping, weighted CDF equivalence, Fisher-Yates `@coverage(all)` bijections, `@series`/`@walk`/`@chain` state machines, dirty-data rollback & profile substitution, SQL escaping & UTF-8 identifier clamping, ISO/IEC 7812 Luhn check digits, schema-diff algebra, index/discriminator normalization idempotence, MCP framing/dispatch & overlay path-traversal safety, bounded JSON trees, transactional `@strict`/`@unique` rollback, `@lookup`/date offsets, and YAML/pattern expansion.

Run locally with:

```bash
just verify
# or: ./scripts/verify-verus.sh
```

## Development & Governance

```bash
just ci              # fmt-check + clippy (-D warnings) + cargo test --workspace --all-features
just test-golden     # Run all 34 deterministic golden JSON snapshots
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
- [docs/corpus-sources.md](docs/corpus-sources.md) — downloadable corpus data and overlay files
- [docs/datjit-sources.md](docs/datjit-sources.md) — where to find more data

## License

[MIT](LICENSE)
