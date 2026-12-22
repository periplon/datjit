# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.1] - 2026-12-22

Schemas need no changes. JSON, CSV, YAML and NDJSON output is the same as in 0.2.0 for the same seed,
except for the bank codes and names below.

### Changed
- `taxonomy.swift_code` and `taxonomy.swift_bank` no longer give banks that have merged into another
  one (Dresdner Bank, Credit Suisse, and Hana Bank under its old code `HNBNKRSE`). `KOEXKRSE` is now
  "Hana Bank", `CCFRFRPP` "HSBC Continental Europe" and `HATRUS44` "BMO Bank". The same seed gives
  other values for these two types.
- SQL output, tested on PostgreSQL 14 and 18, MySQL 8.4 and 9, and MariaDB 11: date-times for
  PostgreSQL end in `Z`; a date or time column with values damaged by `@dirty(format_mix)` is
  `TEXT`; every value of a `TEXT` column is quoted.

### Fixed
- SQL for MySQL: numbers over 65 digits, such as `1.7976931348623157e308`, were stored as `1e65`;
  fractions of a second were rounded away; bytes in a column of mixed types and damaged dates
  stopped the load.
- SQL for PostgreSQL: date-times without a zone moved by some hours if the session was not in UTC;
  a `hash` index that is unique or has several columns, and damaged times, stopped the load.
- `true` and `false` in a column of mixed types are written as in the other formats, not as `1`
  and `0` in MySQL and SQLite.

## [0.2.0] - 2026-12-22

### Upgrading from 0.1.0

Run `datjit validate` on each schema first. It reports what is now an error or has no effect; a few
errors, such as a rule that cannot be satisfied, appear only in `datjit generate`. Then compare the
output if you depend on exact values: the same seed gives other values for what the second table
lists, and the same values for the rest.

### Breaking: schemas

These were ignored before, or wrote values that did not fit. They are errors now.

| Now an error | Details |
|---|---|
| Unknown names | keys of any block (top-level keys that start with `x-` are free for your own use), fields in decorators and rules, entities in rules and `volume:`, words in `@derived` that are neither a field nor quoted. An unknown decorator is only a warning |
| Decorator arguments | missing, surplus or malformed ones, such as `@optional(3)` or `@coverage(some)`; an empty `@range`; weights that do not match the number of values |
| Decorators on types they cannot apply to | bounds on text or `bool`; numeric `@dist` on anything but numbers, currencies and dates; `@after`, `@before`, `@within` and `@correlated` on types without dates or an order; `@llm` and `@llm_values` on types that cannot hold text, such as `int`, enums and references; `@pattern` where no value can match, as on `int` |
| Values in `@values` and `@default`, constants in `@derived` and `@map` | must fit the type and the enum; the first two also the bounds, the length and `@multiple_of`, `@values` also `@pattern`; keys of references must exist |
| `@pattern("regex")` outside the supported subset | look-around, back-references and similar |
| Null primary keys | a nullable type or `@null_rate` on `@primary`, or a computed key that becomes null |
| Computed values too large for the type | `int(8) @derived(300)` |
| Dates in expressions | need quotes, and must be dates: `d > "2024-01-01"` |
| `@lookup` | through a list of references into a field that is not a list; of an `@internal` column |
| `@walk` and `@series` | a start outside the bounds of the field |
| `@auto` on `int`, `date` and `datetime` | together with a bound or `@multiple_of` |
| Reusable types | `@unique`, `@primary`, `@id`, `@coverage` and `@dependent_required` in them, and `@auto` except on `date`, `datetime` and `uuid`; a type with the name of an enum |
| `@derived` fields that depend on each other in a circle | |
| `unique(A.x, A.y)` that cannot be satisfied | the rule had no effect before |
| `where` and `method` of an index | `where` is one SQL expression on one line, `method` a plain name |
| Type sizes | `int(n)` only with 8, 16, 32 or 64; `decimal(p, s)` with `s` up to `p` |
| Limits on nesting and size | see §14 of the specification |

### Breaking: the same seed gives other values

| Used in the schema | What changes |
|---|---|
| `credit_card`, `iban`, `swift` | valid numbers and codes |
| `currency(CODE)` | an amount instead of a placeholder text |
| `accounting.subgroup*`, and `taxonomy.*` for `unspsc`, `isced`, `elf`, `lei`, `cpv`, `dewey`, `iso3166_2`, `swift` and `ipcc` | corrected embedded data |
| `json` | `null` only if the type is nullable |
| `T?` with `@null_rate`; `null_strategy` | the declared share is exact; the setting has an effect |
| `@min`, `@max`, `@emin`, `@emax` with a literal | values are drawn inside the bounds instead of being cut off there |
| `@range` on `time`, `currency.*`, `person.age`, `person.dob`, `geo.*` and `int(n)`, or on dates with years (`2020..2021` includes all of 2021) | the same |
| `@multiple_of` with bounds | every multiple is equally likely |
| `@dist` with bounds, on `currency.*` and on dates; `@dist(weighted, ...)` on text | the shape is kept, and the decorator has an effect |
| `@len`, `@pattern("regex")`, `@not_empty` on lists | whole words, a text that matches, a list drawn with at least one item |
| `@from` | derived by the declared type, not by the name of the field; `phone` and `timezone` also from a country |
| `location` groups in `_coherence` | the city without its state |
| `@after` and `@before` with `@range`; `@within`; `@correlated`; `@locale` with corpus data | all conditions hold; if a date window and `@range` have no date in common even after new draws, the date order wins, with a warning |
| `@derived`, `@map`, `sum`, `avg`, `round` | the result has the declared type (numbers instead of text, two decimals for `decimal(p, 2)`); decimal amounts are calculated without rounding errors; `seq` works |
| Rows that a rule rejects | under `@unique`, `@coverage` and `@count` they get another parent; among rows that miss a `@probability` rule, the one that misses the fewest is kept |
| `unique(A.x, A.y)`; columns that a `cross_row` rule sets | rows are drawn again; the column starts with its `@default` |
| `@llm_values`, `@render(text)` on lists, `string @auto` | other values |
| `@len`, `@min`, `@null_rate`, `@from`, `@derived`, `@after` and `@render(text)` in reusable types | they have an effect |
| `--profile`, `@dirty`, `--dirty-rate` | profile values fit type, length and bounds; damage no longer reaches rules, computed fields or other entities |
| `@soft_delete`, `@versioned` | a new column `deleted_at` or `version` |
| `Entity: ~` in `volume:` | the number of rows follows `@count` instead of being 100 |

### Breaking: everything else
- **MSRV** is Rust `1.100` (was `1.87`).
- **Corpus**: 46 downloadable sources instead of 80. Sources that nothing could read, or whose files
  are gone (SIC, CIP, ELF, CPV, MeSH, Discogs, Instacart, Odoo tax rates and account types), were
  dropped; the semantic types keep their embedded data. `german_companies.json` has `register`
  instead of `company_type`. Overlays are stored as `<key>.json`, and a broken corpus file is an
  error. `generate`, `validate`, `repl` and `corpus list` use installed data automatically, from
  `DATJIT_CORPUS_DIR` or the directory that `corpus update` writes to, so the same seed can give
  other values on a machine with installed data. An empty `--corpus-dir` turns that off.
- **LLM keys** from the environment are no longer sent to an endpoint that only the schema names.
  Set the endpoint with `--llm-endpoint` or `DATJIT_LLM_ENDPOINT`.
- **Exit codes**: `corpus update` with failed sources, and a REPL script with a failed command, exit
  with 1.
- **Library**, removed:
  - `datjit`, `datjit-output`: `OutputFormat`, `value_to_json`, `sql_writer::sql_type_for` and
    `sql_writer::is_json_column`
  - `datjit-core`: `AggFunc`, `collect_refs`, `walk_type_refs`, `SourceLocation`,
    `Entity::has_meta`, `Field::has_decorator`, `Rule::is_cross_row`, `rules::rule_target_entities`,
    and the variants `Conditional`, `Aggregate` and
    `CountConstraint` of `RuleExpression` (such rules are now `Expr`)
  - `datjit-parser`: `split_type_and_decorators`
  - `datjit-generator`: module `derived_gen`, `primitive_gen::scale_decimal_bound`, and the pass functions that the engine no longer calls
  - `datjit-corpus`: the `updater_*` modules and their row types; `updater` needs the feature of
    the same name, which is on by default
  - `datjit-llm`: `resolve_api_key`
- **Library**, changed: `HttpLlmProvider::with_endpoint` checks the URL and returns a `Result`.

### Added
- Reverse has-many fields: `posts: "[Post]"` lists the keys of the rows that refer back, and
  `[Post.author]` says through which field. `@count` distributes them, and `@derived` and rules can
  read them.
- `unique(A.x, A.y)` rules, `{first}`/`{last}` in `@pattern`, `seq` in expressions, `in 1..3`, and
  `@default([])`.
- `@within`, `@correlated` (keeps the distribution and bounds of the field), `@locale`,
  `generation.null_strategy`, `HH:MM` times and ranges that cross midnight, and `@auto` in reusable
  types.
- `cross_row` rules evaluate `check` for each group, and `probability` is the chance that a
  violating group is flagged.
- `validate`, `generate` (also with `--dry-run`), the REPL and MCP `generate` warn about unknown
  decorators, naming a similar one, about decorators and settings without effect, about comparisons
  with values that an enum does not have, and about references to columns that may repeat.
- `@index` creates an index in SQL output. Tables have a `PRIMARY KEY`, and `-- datjit:` comments
  say what a dialect cannot express.
- Inferred tools include relationships, triggers and `tools:` overrides.
- `schema diff` sees types, metadata, enum weights and the details of rules.
- `generate --llm-endpoint`, `repl --corpus-dir`, quoted arguments in the REPL, and warnings in MCP
  tool results.
- `GenerateOptions::max_work` limits the work of a run.
- Golden JSON snapshots (`crates/datjit/tests/golden_test.rs`) for all 32 valid fixtures plus
  `profile_edge.json` and `profile_hostile.json` (34 in total). The complete example of the
  specification is one of the fixtures, and the SQL of every fixture is loaded into SQLite.
- Release workflow (`.github/workflows/release.yml`) for `v*` tags, with Linux and macOS archives,
  `SHA256SUMS` and release notes. It runs the tests first. CI checks the MSRV.
- `LICENSE` (MIT), also in the release archives.
- `CONTRIBUTING.md`, `SECURITY.md`, this changelog, and the `justfile` targets `cover`, `install`
  and `ci-full`.
- Verus suite: 427 verified obligations (was 385).

### Performance
- Unique keys, paths and aggregates over references no longer take time that grows with the square
  of the rows. CPU seconds of `datjit generate` (release build, Apple M5 Pro, median of three to
  five runs, one run for 220):

  | Schema | 0.1.0 | 0.2.0 |
  |---|---:|---:|
  | 100,000 rows with a `uuid` key, a name, an `int` and a `bool` | 220 | 0.21 |
  | 20,000 rows with `@derived(project.org.name)`, over 2,000 projects and 100 organizations | 4.8 | 0.04 |
  | 20,000 rows with `sum(lines.amount)` over `->[Line]`, 20,000 lines | 19 | 0.11 |
  | 100,000 lines with `amount / sum(invoice.lines.amount)`, 1,000 invoices | not possible | 0.37 |

### Fixed
- The fields of a row are computed in the order of their dependencies, so that `@derived`,
  `@lookup`, `@map`, bounds, date windows and rules read the final, typed values. The declaration
  order no longer matters.
- `@strict` rules between references, such as `Task.assignee.team == Task.project.team`, find a
  valid row also among hundreds of parents.
- `@unique` holds for the values that are written, also after `@derived` and `@render`. Repeated
  `@from` slugs and email addresses get a number instead of ending in an error.
- `@after`, `@before`, `@derived` and `@map` keep nulls.
- Errors in expressions name the field.
- Wrong rows in the embedded tables are corrected.
- SQL output follows the target dialect: escaping and key types for MySQL, index names and scope.
  Tests load it into SQLite only.
- YAML output quotes strings that a loader would read as numbers, dates or booleans. CSV writes
  numbers that are not finite as empty cells.
- `not` binds looser than comparisons: `not a == b`.
- `==`, `!=` and `in` compare dates and times by value, so `at == "2024-01-01T00:00:00Z"` holds for
  that instant, as `>=` and `<=` already did.
- The library accepts input with a byte order mark, and schema summaries in YAML.
- A closed output pipe ends the CLI quietly, and `schema export -o <path>` creates missing parent
  directories.
- `Hash` for `Value::Map` matches `Value::List` and `Value::Tuple`.

### Security
- LLM API keys are sent only where the user chose, see above. Redirects are not followed, an
  endpoint must name its host, failed requests are retried at most 3 times, and error messages
  leave out the URL query.
- Index `where` and `method` cannot end their SQL statement, and a NUL character in SQL output is an
  error.
- The MCP server estimates a request before it generates (5,000,000 values, 256 MiB), stops after
  10,000,000 work steps, and limits the output to 32 MiB.
- Nesting and size of schemas are limited, YAML aliases included.
- Corpus downloads are limited in size and installed only when complete. An HTML page in place of
  data is an error. The facade and MCP crates contain no network code.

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
