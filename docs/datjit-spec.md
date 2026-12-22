# DDL — Data Domain Language v0.1

A compact language for defining data domains with enough semantic and statistical hints to enable high-quality synthetic data generation and automatic tool surface inference.

In this document, a YAML block that starts with `domain:` is a complete schema that can be generated as it stands. Blocks that start with `# fragment` show only a part of a schema.

---

## 1. Document Structure

```yaml
# fragment
domain: <name>                    # required — domain identifier
version: <semver>                 # optional — schema version
seed: <int>                       # optional — deterministic generation, default 0
locale: <bcp47>                   # optional — default "en-US"
volume:                           # optional — rows per entity, default 100
  <Entity>: <int|range|~>
generation:                       # optional — see §10
  <setting>: <value>

entities:
  <EntityName>:                   # PascalCase
    <field>: <type> <decorators>  # fields
    _meta: "<decorators>"         # optional — entity decorators, see §5
    _coherence: {...}             # optional — see §11
    _indexes: {...}               # optional — see §5.1
    _triggers: [...]              # optional — see §9.6

enums:                            # optional — shared enum definitions
  <EnumName>: [val, val, ...]

types:                            # optional — reusable compound types
  <TypeName>:
    <field>: <type> <decorators>

rules:                            # optional — constraints on rows
  - <rule_expression>

tools:                            # optional — override auto-inferred tools
  <EntityName>:
    <override_block>

mcp_tools:                        # optional — extra tool definitions, see §9.6
  <tool_name>: {...}
```

Unknown keys, entities, fields and functions are errors. Top-level keys that start with `x-` are ignored; use them for notes or YAML anchors. `datjit validate` and `datjit generate` also warn on stderr about things that are allowed but probably a mistake: an unknown decorator, a decorator that does nothing on the type of its field, or a comparison with a value that an enum does not have. Warnings do not change the exit code.

### 1.1 YAML Quoting

A field is a YAML string, so YAML's own rules apply. Quote a value that

- starts with `[`, `{` or `@`: `"[string] @count(1..5)"`, `"{string: int}"`, `_meta: "@timestamps"`
- contains a colon followed by a space: `"string @dist(weighted, {a: 1, b: 3})"`
- is the word `null`: `"null"`

Write regular expressions without extra escaping in plain or single-quoted values: `string @pattern("^\d{5}$")`. Inside double-quoted YAML, `\` has to be doubled.

---

## 2. Type System

### 2.1 Primitive Types

| Type        | Description                    | Default generator                         |
|-------------|--------------------------------|-------------------------------------------|
| `string`    | UTF-8 text                     | a few English words                       |
| `int`       | 64-bit signed integer          | uniform, −1,000,000 to 1,000,000          |
| `float`     | 64-bit IEEE 754                | uniform, −1,000,000 to 1,000,000, 2 decimals |
| `bool`      | true / false                   | 50/50                                     |
| `datetime`  | ISO 8601 timestamp; seconds are optional in the schema | uniform, 10 years before to 1 year after `now` |
| `date`      | ISO 8601 date only             | same period as `datetime`                 |
| `time`      | ISO 8601 time only             | any time of day                           |
| `duration`  | ISO 8601 duration              | up to a few days, such as `PT34H54M`      |
| `uuid`      | UUID v4                        | random                                    |
| `bytes`     | binary data, written as hex, also in text expressions | 16 random bytes    |
| `null`      | explicit null                  | always null                               |
| `any`       | untyped value                  | random text, number or boolean            |
| `json`      | free-form JSON (alias `object`)| random nested value                       |

`now` is a fixed instant, `2026-01-15T10:30:00Z`, so that a schema and a seed always give the same output. Programs that embed `datjit` can pass another clock with `ServiceBuilder::with_clock`.

### 2.2 Parameterized Types

```
int(8)                    # bit width: int(8) stays within -128..127
float(32)                 # 32-bit
string(maxlen)            # max character length
bytes(maxlen)             # max byte length
decimal(precision, scale) # fixed-point: decimal(10,2)
```

### 2.3 Compound Types

```
[T]                       # list of T
{K: V}                    # map with key type K, value type V
(T1, T2, ...)             # tuple
T?                        # nullable (equivalent to T | null)
T1 | T2                   # union type
```

A `T?` field is null in 20% of the rows, a reference `->Entity?` in 15% and `->self?` in 70%, unless `@null_rate` says otherwise (see also `null_strategy` in §10). A list without `@count` or `@len` has up to 4 items and may be empty.

### 2.4 Enum Types

Inline:
```yaml
# fragment
status: enum(active, inactive, suspended)
```

Named (reusable):
```yaml
domain: enum_example
enums:
  Color: [red, green, blue, yellow]

entities:
  Widget:
    id: uuid @primary
    color: Color
```

Enum values are strings: `enum(0, 1)` gives `"0"` and `"1"`.

### 2.5 Reference Types

```yaml
# fragment
customer: ->Customer              # required foreign reference
reviewer: ->Customer?             # optional foreign reference
country: ->Country.code           # reference to another unique column
tags: ->[Tag]                     # list of references
parent: ->self?                   # self-referential
```

A reference holds the primary key of the row it points to, or the named column. That column must be `@unique` or `@primary`. A key written in the schema, as in `@default(3)`, `@values(1, 2)` or `@derived(2)`, must name an existing row. See §4 for all relationships.

### 2.6 Semantic Types

Semantic types replace bare primitives with domain-meaningful tags that guide data generation. They use dot-notation namespaces.

#### Person
| Tag                  | Output example                  |
|----------------------|---------------------------------|
| `person.full`        | "Maria Santos"                  |
| `person.first`       | "Maria"                         |
| `person.last`        | "Santos"                        |
| `person.prefix`      | "Dr."                           |
| `person.suffix`      | "Jr."                           |
| `person.username`    | "maria182"                      |
| `person.bio`         | one-sentence bio                |
| `person.avatar`      | URL of a placeholder avatar     |
| `person.gender`      | "female" / "male" / "nonbinary" |
| `person.dob`         | "1987-03-14"                    |
| `person.age`         | 36                              |
| `person.ssn`         | "557-49-6343" (US format)       |

#### Contact
| Tag                  | Output example                  |
|----------------------|---------------------------------|
| `email`              | "maria.santos@example.com"      |
| `phone`              | "+1-502-674-6222"               |
| `phone.mobile`       | "(502) 674-6222"                |
| `phone.landline`     | "(502) 674-6222"                |
| `url`                | "https://house.example.com/market" |
| `url.image`          | "https://picsum.photos/seed/5091/800/600" |
| `url.avatar`         | "https://i.pravatar.cc/150?u=5091" |
| `ipv4`               | "192.168.1.42"                  |
| `ipv6`               | "2001:0db8:..."                 |
| `mac`                | "3D:F2:C9:A6:..."               |

#### Location
| Tag                  | Output example                  |
|----------------------|---------------------------------|
| `address.full`       | "3154 River Rd, Fort Worth, TX 76101" |
| `address.street`     | "8269 Oak Way"                  |
| `address.city`       | "Dallas"                        |
| `address.state`      | "TX"                            |
| `address.zip`        | "75201"                         |
| `address.country`    | "Portugal"                      |
| `geo.lat`            | 39.7817                         |
| `geo.lng`            | -89.6501                        |
| `geo.point`          | [39.7817, -89.6501]             |
| `timezone`           | "America/Chicago"               |

#### Finance
| Tag                  | Output example                  |
|----------------------|---------------------------------|
| `currency.usd`       | 49.99                           |
| `currency.eur`       | 42.50                           |
| `currency(CODE)`     | amount with the decimals of the currency: 5803 for `currency(JPY)` |
| `credit_card`        | "4203-0350-1373-5116" (valid check digit) |
| `credit_card.type`   | "visa"                          |
| `iban`               | "GB30NLPP49383333644988" (valid check digits) |
| `swift`              | "NLPPKY38"                      |

#### Text / Content
| Tag                  | Output example                  |
|----------------------|---------------------------------|
| `text.word`          | "house"                         |
| `text.sentence`      | one sentence                    |
| `text.paragraph`     | one paragraph                   |
| `text.paragraphs(n)` | n paragraphs                    |
| `text.slug`          | "my-great-post"                 |
| `text.markdown`      | formatted markdown content      |
| `text.html`          | formatted HTML content          |
| `text.lorem(n)`      | n words of lorem ipsum          |

#### Products, Companies, Files
| Tag                    | Output example                |
|------------------------|-------------------------------|
| `product.title`        | "Wireless Noise-Canceling..." |
| `product.description`  | product marketing copy        |
| `product.sku`, `sku`   | "SKU-NL-6343"                 |
| `company.name`         | "Apex Dynamics Inc."          |
| `company.industry`     | "Manufacturing"               |
| `company.catch_phrase` | "Transform sustainable frameworks." |
| `job.title`            | "Product Manager"             |
| `job.department`       | "Engineering"                 |
| `color.hex`            | "#3B82F6"                     |
| `color.rgb`            | "rgb(59, 130, 246)"           |
| `color.name`           | "gold"                        |
| `file.name`            | "house_name.xml"              |
| `file.extension`       | ".pdf"                        |
| `file.mime`            | "application/pdf"             |

#### Identifiers
| Tag                  | Output example                  |
|----------------------|---------------------------------|
| `slug`               | "team-power-job"                |
| `code`               | "NLP621"                        |
| `hash.md5`           | 32 hex chars                    |
| `hash.sha256`        | 64 hex chars                    |

#### Business Data
| Namespace     | Tags |
|---------------|------|
| `ecommerce.*` | `order_status`, `payment_method`, `shipping_carrier`, `tracking_number`, `return_reason`, `discount_type`, `fulfillment_status`, `department`, `aisle`, `product_category` |
| `erp.*`       | `payment_term`, `incoterm`, `uom`, `tax_rate`, `account_type` |
| `accounting.*`| `country`, `group`, `group_name`, `group_name_en`, `subgroup`, `subgroup_name`, `subgroup_name_en`, `account`, `account_name`, `account_name_en`, `account_full`, `account_full_name` |
| `taxonomy.*`  | `<system>_code` and `<system>_description` for `naics`, `isic`, `sic`, `unspsc`, `hs`, `mcc`, `cip`, `isced`, `elf`, `cofog`, `cpv`, `dewey`, `atc`, `mesh`, `ipcc`; `<system>_code` and `<system>_name` for `lei`, `unm49`, `iso3166_2`, `ncbi`; `swift_code`, `swift_bank` |

#### Custom Semantic Tags

A corpus overlay file adds a type of its own: with `custom.planet.json` in the corpus directory, `custom.planet` is a valid type. See [corpus-sources.md](corpus-sources.md).

### 2.7 Field Labels and Descriptions

Fields support an optional `label` (human-readable name) and `description` (documentation text). To use them, write the field as a mapping with a `type` key instead of the shorthand string:

```yaml
domain: labels_example
entities:
  Material:
    id: uuid @primary                              # shorthand — still works
    number:
      type: string @unique @pattern("MAT-{0000000}")
      label: "Material Number"
      description: "Unique identifier assigned by the ERP system"
    name:
      type: product.title
      label: "Material Name"
    inspection_required:
      type: enum(0, 1) @dist(80, 20)
      description: "Whether incoming inspection is mandatory"
```

Both `label` and `description` are optional and can be used independently. They appear in `inspect` output and serve as documentation — they do not affect generation.

---

## 3. Decorators

Decorators are annotations prefixed with `@` that modify field behavior for generation, validation, and tool inference. Multiple decorators are space-separated.

### 3.1 Identity & Uniqueness

| Decorator         | Meaning                                       |
|-------------------|-----------------------------------------------|
| `@primary`        | Primary key: unique, never null, excluded from create inputs |
| `@id`             | Same as `@primary` for generation and tools    |
| `@unique`         | All generated values are unique                |
| `@auto`           | System-generated, excluded from create inputs. On an `int` it counts 1, 2, 3; on a `date` or `datetime` it is `now`; a `uuid` is random. Bounds and `@multiple_of` beside it are errors on `int`, `date` and `datetime` |
| `@index`          | Creates an index in SQL output (see §5.1). Field is filterable in the list tool, and sortable if it is a number |
| `@immutable`      | Set once, excluded from update inputs          |
| `@internal`       | Usable by other fields and rules of the entity, but left out of the output and the tools |

If a `@unique` field cannot find a new value after 20,000 attempts, generation fails. Give it at least as many possible values as rows. This also applies to `@from`: a full name or a copied `string` is always the same for the same source, so the source must not repeat. A repeated `slug` is numbered (`my-title-2`), and an `email` gets another domain or a number.

### 3.2 Value Constraints

| Decorator                      | Meaning                                         |
|--------------------------------|-------------------------------------------------|
| `@range(lo..hi)`               | Inclusive number, date or time range             |
| `@range(lo<..hi)`              | Exclusive lower bound (lo < value ≤ hi)         |
| `@range(lo..<hi)`              | Exclusive upper bound (lo ≤ value < hi)         |
| `@range(lo<..<hi)`             | Both bounds exclusive (lo < value < hi)         |
| `@min(n)`                      | Minimum value (inclusive)                       |
| `@max(n)`                      | Maximum value (inclusive)                       |
| `@emin(n)`                     | Minimum value (exclusive, i.e. value > n)       |
| `@emax(n)`                     | Maximum value (exclusive, i.e. value < n)       |
| `@multiple_of(n)`              | Value is a multiple of n (e.g. 0.05 for cents); each multiple within the bounds is equally likely |
| `@len(lo..hi)`                 | String/list length range (minItems/maxItems for lists) |
| `@pattern("regex")`            | String that matches a regular expression (see §3.7) |
| `@pattern("SKU-{AA}-{0000}")`  | Template pattern (see §3.7)                      |
| `@values(a,b,c)`               | Allowed values (non-enum shorthand); single value = JSON Schema `const` |
| `@unique_items`                | List elements must be unique (JSON Schema `uniqueItems`) |
| `@not_empty`                   | String/list must have length ≥ 1                |
| `@optional`                    | Field may be null (in 15% of the rows)           |
| `@null_rate(p)`                | Share of rows in which the field is null (0.0–1.0) |
| `@default(val)`                | Replaces a null, and is the start value of a column that rules set (see §6.3). `@default([])` on a list is an empty list, `@default({})` on a map an empty map |
| `@dependent_required(f1,f2)`   | If this field is non-null, f1 and f2 must also be non-null |
| `@locale(xx-XX)`               | Generate this field in another locale; `@locale(field)` takes the locale from a field of the row |
| `@deprecated`                  | Marks field as deprecated (metadata only)       |
| `@write_only`                  | Field is set-only: no filter or sort in the list tool |
| `@examples("v1","v2")`         | Example values for documentation                |

Values are drawn inside the bounds; a distribution keeps its shape there. The bounds also limit computed fields (`@derived`, `@lookup`, `@map`, `default_chain`): a value outside becomes the nearest bound. An empty range, or a bound on a type without an order, is an error.

The values in `@default` and `@values` must fit the type of the field, its bounds, its length, its enum and `@multiple_of`; those in `@values` also `@pattern`. `string(3)? @default("abcd")` is an error. Dates and times count by their value: `17:00` is the same as `17:00:00`. Text does not fit a map, a tuple or a reusable type, and `@pattern` neither fits these nor references.

A computed text that is too long is cut in a `string(n)` field. Where it does not have the length of `@len`, it stays as it is, with a warning.

`@min`, `@max`, `@emin` and `@emax` also take the name of another field in the row: `end: int @min(start)`. Such a bound applies together with the literal ones. If no value satisfies both, the literal bounds win and a warning gives the number of rows.

**Date and time bounds:**

| Bound                  | Meaning                                                   |
|------------------------|-----------------------------------------------------------|
| `2024-01-31`           | that day                                                  |
| `2024-01-31T12:00:00Z` | that instant                                              |
| `2020..2022`           | whole years, 2020-01-01 to 2022-12-31                     |
| `now`                  | the generation instant (§2.1)                             |
| `now-90d`, `now+3m`    | relative to `now`; units `s`, `h`, `d`, `w`, `m` (30 days) and `y` (365 days) |
| `09:00..17:30`         | time of day, for `time` fields                            |
| `22:00..06:00`         | a range that crosses midnight                             |

`@locale` and the locale of the document need corpus data for that locale. The embedded corpus has en-US only; for any other locale `datjit` uses its default data and prints one warning. Add data as overlay files (see [corpus-sources.md](corpus-sources.md)).

### 3.3 Distribution Hints

Control statistical shape of generated data.

| Decorator                       | Meaning                                     |
|---------------------------------|---------------------------------------------|
| `@dist(p1, p2, ...)`           | Weights for the values of an enum, or of `true` and `false` for a `bool` |
| `@dist(uniform)`               | Uniform random (default)                     |
| `@dist(normal, μ=X, σ=Y)`     | Normal / Gaussian                            |
| `@dist(lognormal)`             | Log-normal (right-skewed)                    |
| `@dist(lognormal, μ=X, σ=Y)`  | Parameterized log-normal                     |
| `@dist(exponential, λ=X)`     | Exponential decay                            |
| `@dist(geometric, p=X)`       | Geometric (discrete)                         |
| `@dist(zipf, s=X)`            | Zipf / power-law                             |
| `@dist(bimodal, peaks=X,Y)`   | Two-peak distribution                        |
| `@dist(weighted, {v1: w, v2: w})` | Weighted discrete values                 |

`mu`, `sigma` and `lambda` can be written instead of the Greek letters.

**Enum distribution shorthand:**
```yaml
# fragment
tier: enum(free, pro, enterprise) @dist(70, 25, 5)   # 70% free, 25% pro, 5% enterprise
edited: bool @dist(10, 90)                           # 10% true
size: "string @dist(weighted, {S: 1, M: 3, L: 2})"
```

There must be one weight per value.

**Numeric distributions:**
```yaml
# fragment
price: currency.usd @range(1..5000) @dist(lognormal, μ=3.5, σ=1.2)
age: int @range(18..95) @dist(normal, μ=35, σ=12)
```

### 3.4 Relational Decorators

| Decorator                     | Meaning                                     |
|-------------------------------|---------------------------------------------|
| `@count(lo..hi)`              | Number of related or list items to generate |
| `@count(n)`                   | Exact count                                 |
| `@from(f1, f2, ...)`          | Value derived from other fields of the row  |
| `@after(ref)`                 | Date 0 to 30 days after another date        |
| `@after(ref, lo..hi)`         | Date lo to hi days after it                 |
| `@before(ref)`, `@before(ref, lo..hi)` | The same, before it                |
| `@within(duration, ref)`      | Date at most `duration` before or after another date |
| `@correlated(field, r=0.8)`   | Statistical correlation with another field  |
| `@lookup(ref, column)`        | Copy a column of the row that `ref` points to. If `ref` is a list of references, the field needs a list type: `"[int] @lookup(refs, score)"` |
| `@coverage(all)`              | On a reference: every target row is referenced at least once, if there are enough rows. With `@values`, every listed one |

**`@from`** derives by the type of the field, whatever its name is:

| Type                                     | Derived from                                      |
|------------------------------------------|---------------------------------------------------|
| `email`, `slug`, `person.username`, `person.full`, `person.first`, `person.last` | a name, or several name parts |
| `phone.*`, `timezone`, `address.*` except `address.street` | text that names a known city, also as `NYC`, `SF`, `LON`, `TYO` |
| `phone.*`, `timezone`                    | an `address.country`, or text with the English name of a country. Codes such as `DE` are understood if the name of the source field contains `country` |
| `person.age`                             | a date of birth                                   |
| numbers, dates, `string`, `currency.*`   | the source value, converted                       |

`validate` warns when a type cannot be derived from its source; the values are then unrelated.

**`@after`, `@before`, `@within`**: the reference is a date in the row, or one of a referenced row (`@after(project.start_date)`). Several of them on one field must all hold; one without an offset then only sets the order, so that `@after(a) @before(b)` covers the whole time between the two. With the default offset the date may equal the reference; write `@after(ref, 1..30)` to exclude that. The date also stays inside the bounds of the field itself (`@range`, `@min`, `@max`). If the two have no date in common, the row is drawn again; if that does not help, the order wins over the bounds and a warning gives the number of rows. If the reference is null the decorator does not apply, and a null field stays null. Durations are written `90s`, `30m`, `12h`, `7d`, `2w` or `1y`. Note that `m` is minutes here, but months in `now-3m`.

**`@correlated`** works on numbers, dates and enums (in declaration order). The field keeps its own distribution and bounds, and follows the other field with the given Pearson correlation, from -1 to 1. If that correlation cannot be reached, for example between two very different distributions, there is a warning. Where the source is null the value is independent.

```yaml
domain: relational_example
seed: 7
volume: { Project: 20, Task: 200 }
entities:
  Project:
    id: uuid @primary
    name: company.name
    office: enum(NYC, SF, LON, TYO)
    timezone: timezone @from(office)
    start: date @range(2024..2025)
    end: date @after(start, 30..300) @within(1y, start)
  Task:
    id: uuid @primary
    project: ->Project @coverage(all)
    project_name: string @lookup(project, name)
    due: date @after(project.start) @before(project.end)
    estimate: float @range(1..40) @dist(lognormal, μ=2, σ=0.6)
    actual: float @range(1..60) @correlated(estimate, r=0.8)
```

### 3.5 Derivation

Derived fields are computed from other fields. They are excluded from create/update inputs.

```yaml
# fragment
subtotal: float @derived(qty * product.price)
full_name: string @derived(concat(first_name, " ", last_name))
age: int @derived(years_since(dob))
item_count: int @derived(count(items))
total: float @derived(sum(items.amount))
is_premium: bool @derived(tier in [pro, enterprise])
code: string @derived(concat("T-", seq))
```

A path may follow references, such as `project.owner.name`, and read a collection of a has-many field, such as `items.amount`. A list that is read this way, also with `@lookup`, leaves out nulls unless its items may be null: `[int?]`. The order in which fields are declared does not matter; a cycle is an error.

`seq` is the number of the row, starting at 1, unless the entity has a field of that name.

**Derivation functions:**

| Function                 | Meaning                            |
|--------------------------|------------------------------------|
| `concat(a, sep, b, ...)` | String concatenation; null is empty text |
| `sum(collection.field)`  | Sum over related collection; 0 if empty |
| `count(collection)`      | Count of related items             |
| `avg(collection.field)`  | Average over collection; 0.0 if empty |
| `min(collection.field)`  | Minimum in collection; also `min(a, b, ...)` |
| `max(collection.field)`  | Maximum in collection; also `max(a, b, ...)` |
| `all_equal(collection.field)` | True if all values are the same; also `all_equal(a, b, ...)` |
| `years_since(date)`      | Integer years from date to now     |
| `days_between(a, b)`     | Integer days from a to b           |
| `date_diff(a, b)`        | Integer days from b to a           |
| `add_days(date, n)`      | The date n days later              |
| `now()`                  | The generation instant (§2.1)      |
| `if(cond, then, else)`   | Conditional                        |
| `coalesce(a, b, ...)`    | First value that is not null       |
| `round(expr, decimals)`  | Rounding                           |
| `abs(n)`                 | Absolute value                     |
| `len(s)`                 | Length of a string or list         |
| `lower(s)` / `upper(s)`  | Case transform                     |
| `starts_with(s, prefix)` / `ends_with(s, suffix)` | Text test |
| `slug(s)`                | Slugify string (also `slugify`)    |

Arithmetic operators: `+`, `-`, `*`, `/`, `%`
Comparison: `==`, `!=`, `<`, `>`, `<=`, `>=`
Logic: `and`, `or`, `not`, `in`

- Dividing two integers gives an integer: `7 / 2` is 3. Write `7 / 2.0` for 3.5. Division by zero is an error.
- Arithmetic with null gives null. Use `coalesce(discount, 0)` where a field may be null.
- `==`, `!=` and `in [..]` accept null. `<`, `<=`, `>`, `>=` and `in 1..3` do not: a null there is an error that names the field. Test for null first: `if(discount != null, discount > 5, false)`, or `if Order.discount != null then Order.discount > 5` in a rule. A row that has a null there in a `@strict` rule is drawn again.
- `sum` and `avg` calculate amounts without rounding errors. A comparison (`==`, `!=`, `<`, `<=`, `>`, `>=`) of a `decimal` or `currency.*` field with a computed value rounds the computed value to the decimals of the field, so `total == net / 3` holds if `total` was computed that way.
- Dates need quotes: `placed_at > "2024-01-01"`. Without them, the date is an error, because it would be a subtraction.
- `in` takes a list, `tier in [pro, enterprise]`, or an inclusive range, `qty in 1..3`. In a list, a bare word that is not a field is a string. There is no `not in`; write `not (tier in [free, trial])`.

**Branches and fallbacks** are written in the mapping form of a field. The first `when` that holds gives the value. `default_chain` takes the first source that is not null, then `fallback`; with a `when`, it does so only in rows where the condition holds.

```yaml
domain: compute_example
entities:
  Ticket:
    id: uuid @primary
    score: int @range(1..100)
    nickname: person.first?
    name: person.full
    level:
      type: string
      compute:
        - when: score > 66
          value: '"high"'
        - when: score > 33
          value: '"mid"'
        - else: '"low"'
    display:
      type: string
      default_chain: [nickname, name]
      fallback: '"anonymous"'
```

`compute` values are expressions, so text needs its own quotes.

**Lookup table:** `@map(field, k=v, ..., default=v)` translates a field of the same row. A value that is not listed gives `default`, or null if there is none.

```yaml
# fragment
status: enum(A, B, C)
status_text: string @map(status, A=Active, B=Blocked, default=Unknown)
```

**Text output:** `@render(text)` generates by the declared type and writes the result as a string, for schemas that store dates or numbers as text: `amount: decimal(10,2) @range(1..500) @render(text)`. Datetimes end in `Z`. The conversion is the last step, when all entities are finished. Until then every rule and expression, also of other entities, reads the typed value. A `string` field that copies the column with `@lookup` gets the same text.

### 3.6 Tool Behavior Decorators

| Decorator             | Meaning                                          |
|-----------------------|--------------------------------------------------|
| `@sortable`           | Field appears in sort options                      |
| `@filterable`         | Field appears in filter options                    |
| `@searchable`         | Field included in full-text search                 |

The decorators that control tools for a whole entity (`@readonly`, `@no_delete`, `@paginated` and others) belong in `_meta`, see §5.

The following decorators are accepted but not implemented. They have no effect, and `validate` says so: `@domain`, `@hidden`, `@sensitive`, `@cascade`, `@restrict`, `@set_null`, `@eager`, `@lazy`, `@cacheable`.

### 3.7 Patterns

**Templates** use `{}` placeholders for structured identifiers:

| Placeholder | Meaning                    | Example   |
|-------------|----------------------------|-----------|
| `{A}`       | One uppercase letter       | "K"       |
| `{AA}`      | Two uppercase letters      | "KM"      |
| `{a}`       | One lowercase letter       | "k"       |
| `{0}`       | One digit                  | "7"       |
| `{0000}`    | N digits, zero-padded      | "0042"    |
| `{####}`    | N hex digits               | "3FA1"    |
| `{word}`    | One lowercase word         | "alpha"   |
| `{WORD}`    | One uppercase word         | "ALPHA"   |
| `{uuid}`    | UUID v4                    | "a3f1..." |
| `{seq}`     | Auto-incrementing integer  | "1"       |
| `{first}`, `{last}` | First and last name from the `@from` sources, in lower case | "maria" |

```yaml
# fragment
sku: string @pattern("SKU-{AA}-{0000}")       # "SKU-KM-0042"
code: string @pattern("{AAA}-{000}")          # "FGX-014"
slug: string @pattern("{word}-{word}-{0000}") # "blue-widget-0391"
first_name: person.first
last_name: person.last
email: email @from(first_name, last_name) @pattern("{first}.{last}@company.com")
```

**Regular expressions** generate a string that matches. This subset is supported:

- literals and escaped punctuation, `.`, `\d`, `\w`, `\s`
- classes with ranges and negation: `[A-Z]`, `[^0-9]`
- groups `(...)` and `(?:...)`, alternation `a|b`
- quantifiers `?`, `*`, `+`, `{n}`, `{n,}`, `{n,m}`; the ones without an upper limit stop at 8 above their minimum
- `^` at the start and `$` at the end

Look-around, back-references and anything else outside the subset are errors.

```yaml
# fragment
plate: string @pattern("^[A-Z]{2}\d{3}-(foo|bar)$")
```

### 3.8 Sequences

These decorators make a field depend on the row before it, in the order in which rows are generated.

| Decorator | Meaning |
|-----------|---------|
| `@series(start=, interval=, jitter=)` | On `datetime` or `date`: `start`, then one `interval` later per row, shifted by at most `jitter` |
| `@walk(start=, drift=, volatility=, min=, max=)` | On a number: random walk that stays between `min` and `max` |
| `@chain("a>b:0.8, a>c:0.2", start=a)` | On an enum: next state by probability; a state without transitions repeats |

The start value must lie within the bounds of the field, such as `@range`. `@walk` stays inside them. `@series` goes on past the end, with a warning that gives the number of rows.

```yaml
domain: sequence_example
volume: { Metric: 50 }
entities:
  Metric:
    id: uuid @primary
    at: datetime @series(start=2026-01-01T00:00:00Z, interval=1m, jitter=10s)
    value: float @walk(start=100, drift=0.5, volatility=2.5, min=0, max=200)
    state: enum(idle, busy, done) @chain("idle>busy:1.0, busy>idle:0.7, busy>done:0.3", start=idle)
```

### 3.9 LLM Text

| Decorator | Meaning |
|-----------|---------|
| `@llm("prompt")` | One text per row, written for the prompt |
| `@llm_values("prompt", 20)` | Ask once for 20 values, then pick from them |
| `_meta: '@llm("prompt")'` | Fill the plain `string` fields of the entity that have no source of their own |

The field needs a type that can hold text, such as `string`, `[string]`, a text semantic type, `json` or `any`; on other types these decorators are errors.

Without `--llm-live`, these fields get fixed placeholder sentences and nothing is sent anywhere. `model`, `temperature` and `max_tokens` can be given after the prompt: `@llm("Write a tagline", temperature=1.2)`. The endpoint is configured in `generation.llm`, see §10.

### 3.10 Test Data With Faults

- `@dirty(rate=0.2, typo, case, whitespace, null, format_mix, duplicate)` damages a share of the values of a field, or of an entity when in `_meta`. Without kinds it uses `typo`, `case` and `whitespace`; the default rate is 0.05. Primary keys, references and columns that other rows refer to are left alone (`@dirty` on such a column gives a warning), and `@unique` values stay unique. `--dirty-rate` does the same for all entities. The damage is the last step: rules, computed fields and other entities see the undamaged values, so a `@lookup` copy stays clean.
- `--profile edge` and `--profile hostile` replace values by boundary cases and injection strings. `@profile(realistic)` keeps a field out of it. A number computed from such values may be too large for its type; it then becomes the nearest value the type allows, with a warning. Without a profile that is an error. `@strict` rules hold under every profile.

---

## 4. Relationships

### 4.1 Reference Syntax

```yaml
domain: relationship_example
seed: 1
volume: { User: 10, Tag: 6, Post: ~ }

entities:
  User:
    id: uuid @primary
    name: person.full
    posts: "[Post] @count(0..20)"     # has-many: the posts whose author is this user
    post_count: int @derived(count(posts))
    friends: ->[User] @count(0..3)    # list of references, stored here

  Post:
    id: uuid @primary
    author: ->User                    # belongs-to: required reference
    reviewer: ->User?                 # optional reference
    parent: ->self?                   # self-referential tree
    tags: <->Tag @count(1..5)         # many-to-many

  Tag:
    id: uuid @primary
    label: text.word @unique
```

- `->Entity` picks a random row of the target.
- `->self` points to an earlier row. The first row has none, so it is null there even when the field is required.
- `<->Entity` is a list of keys, generated like `->[Entity]`; no join table is written. Declare it on one side only, because the other side would depend on itself.
- `[Post]` is the reverse side of `Post.author`. It holds the keys of the child rows and is filled after all entities have been generated. The child must have a reference back; without one, use `->[Post]`. If it has several, one named after the owner (`user` for `User`) is used, else the first, and `validate` names it. `[Post.author]` chooses.
- `@count` on a has-many decides how many children each parent gets, as far as the number of child rows allows. Without it, children are spread at random.
- Fields that read a has-many (`count(posts)`) are computed after it is filled. In SQL output a has-many is not a column, since the child table holds the reference.

### 4.2 Polymorphic References

```yaml
# fragment
commentable: ->Post | ->Photo | ->Video
```

The field holds the key, and a column `commentable_type` is added with the name of the entity.

---

## 5. Entity-Level Decorators

Applied to the entity as a whole using a `_meta` field. The value needs quotes, because YAML does not allow a plain value to start with `@`.

```yaml
domain: audit_example
entities:
  User:
    id: uuid @primary
    name: person.full
  AuditLog:
    _meta: "@readonly @paginated(100)"
    id: uuid @primary
    actor: ->User
    action: enum(create, update, delete)
    entity_type: string
    entity_id: uuid
    timestamp: datetime @auto
    diff: any?
```

| Entity Decorator       | Meaning                                       |
|------------------------|-----------------------------------------------|
| `@readonly`            | No create, update or delete tools              |
| `@immutable`           | Can be created but never updated or deleted    |
| `@no_delete`           | No delete tool                                 |
| `@paginated(size)`     | Default page size for list operations          |
| `@timestamps`          | Adds `created_at` and `updated_at`             |
| `@soft_delete`         | Adds `deleted_at`, set in 10% of the rows and null in the others; the delete tool is soft |
| `@versioned`           | Adds `version`, always 1                       |
| `@dirty(...)`          | See §3.10                                      |
| `@llm("prompt")`       | See §3.9                                       |

`deleted_at` lies in the 90 days before `now` and is never earlier than `created_at` or `updated_at`. Added columns come after the declared ones. A field that the entity declares itself is used instead of the added one.

### 5.1 Indexes

`_indexes` declares indexes for the SQL output.

```yaml
domain: index_example
entities:
  Order:
    _indexes:
      by_status_date:
        fields: [status, placed_at]
      one_open_code:
        fields: [code]
        unique: true
        where: "status = 'open'"
    id: uuid @primary
    code: string @unique @pattern("O-{000000}")
    status: enum(open, closed)
    placed_at: datetime
```

Each index has `fields`, and optionally `unique`, `where` and `method`. `@index` on a field declares a plain index of that field, unless an index that starts with it exists; together with `@unique` the index is unique.

`--sql-indexes manual`, the default, writes the declared indexes; `auto` adds indexes for `@unique` fields, references and the type column of polymorphic references; `none` writes none.

`where` and `method` are copied into the SQL, so they are checked, whatever the output format:

- `where` is one SQL expression on one line, with balanced parentheses and closed quotes. Outside quotes it cannot contain `;`, comments (`--`, `/*`, `#`), `$`, backticks or square brackets. Backslashes are not allowed anywhere.
- `method` is a plain name, such as `gin`.

Every table gets its `PRIMARY KEY`. Where a dialect cannot do what the schema asks, the SQL has a comment that starts with `-- datjit:` and says what was changed: an index that MySQL cannot make unique, partial or with that method, a PostgreSQL `hash` index that is unique or has several columns, an index on a column that is not in the output, a shortened name, or a table without columns. A date or time column with values that `@dirty(format_mix)` has damaged is `TEXT`, so that they load as they are. Date-times are written in UTC, whatever the time zone of the session that loads them, and with microseconds at most. An index with `unique: true` does not make the values unique; put `@unique` on the field or use a `unique(...)` rule. A name or value that contains a NUL character is an error in SQL output. SQLite stores decimals with about 15 digits, so longer `@unique` ones can collide when they are loaded there.

---

## 6. Rules

Rules constrain the rows of an entity, across fields and references.

```yaml
domain: rules_example
seed: 3
volume: { Customer: 20, Order: 200, Employee: 30 }

entities:
  Customer:
    id: uuid @primary
    country: enum(US, DE)
    orders: "[Order] @count(2..20)"
    lifetime_value: float @derived(round(sum(orders.total), 2))
  Order:
    id: uuid @primary
    customer: ->Customer
    country: enum(US, DE)
    total: float @range(5..500)
    status: enum(open, shipped, delivered)
    tracking_number: string? @pattern("TN-{000000}")
    placed_at: datetime @range(now-1y..now-60d)
    shipped_at: datetime @range(now-1y..now)
  Employee:
    id: uuid @primary
    department: enum(sales, support, it)
    badge_number: int @range(1..40)

rules:
  # Order of dates
  - Order.shipped_at > Order.placed_at

  # Consistency across references
  - Order.country == Order.customer.country @probability(0.85)

  # Conditions
  - if Order.status == "shipped" then Order.tracking_number != null

  # Uniqueness across fields
  - unique(Employee.department, Employee.badge_number)

  # Size of a has-many
  - count(Customer.orders) >= 2

  # With an error message
  - when: Order.total > 450
    assert: Order.status != "open"
    error: "large orders are never open"
    severity: warn
```

**Rule modifiers:**

| Modifier              | Meaning                                       |
|-----------------------|-----------------------------------------------|
| `@strict` (default)   | Must hold in every row; otherwise generation fails |
| `@probability(p)`     | Enforced in a share `p` of the rows; the others may satisfy it by chance |
| `@warn`               | Not enforced; one warning if any row violates it at the end, after all other rules |

In the mapping form, `severity: strict` or `warn`, or `probability: 0.85`, takes the place of the modifier.

### 6.1 How Rules Are Enforced

A rule is checked when a row is complete. If a `@strict` rule does not hold, the row is drawn again. The first 10 times this is the whole row. Then only the fields that the rule reads change, and what is computed from them; a reference moves to a row for which the rule holds. After 1,000 retries generation fails. Two independent numbers with many possible values are hardly ever equal, so use `b: int @derived(a)` instead of a rule `T.a == T.b`. A `@probability` rule has 10 retries; then the row that misses the fewest of these rules passes, with a warning.

So a rule between references, such as `Task.assignee.team == Task.project.team`, works also with many teams. Between numbers, a good row still has to be likely enough. To make one value depend on another, use a decorator or `@derived`: `Order.total == Order.net * 1.2` will never hold by chance.

A rule about several entities is checked on the one that is generated last, the child. `unique(...)` compares the combination of values over all rows of an entity.

### 6.2 Rules Over a Has-Many

A has-many is complete only when all rows exist, so its rows cannot be drawn again. A `@strict` rule such as `count(Customer.orders) >= 2` therefore needs a matching `@count` on the field and enough child rows. An equality such as `lifetime_value == sum(orders.total)` has to be written with `@derived`.

### 6.3 Cross-Row Rules

A `cross_row` rule checks a group of rows together, and can mark the ones that fail.

```yaml
domain: cross_row_example
seed: 5
volume: { Invoice: 10, Line: 40 }

entities:
  Invoice:
    id: uuid @primary
    mixed_currencies: bool @default(false)
  Line:
    id: uuid @primary
    invoice: ->Invoice
    currency: enum(USD, EUR) @dist(90, 10)

rules:
  - cross_row:
      entity: Line
      group_by: invoice
      check: all_equal(currency)
      probability: 0.5
      on_violation:
        set:
          Invoice.mixed_currencies: true
        error: "lines of an invoice use different currencies"
```

- `entity` is the entity whose rows are checked. `group_by` forms the groups; rows where it is null are left out, and without it all rows are one group.
- In `check`, a field stands for the list of its values in the group.
- `probability` is the chance that a violating group is flagged. Without it every violating group is.
- `set` writes to the rows of the group, or to the parent row that the group refers to. A column that a rule sets starts with its `@default` value in every row.
- The rule prints one warning with the `error` text and the number of flagged groups. It never makes generation fail.

---

## 7. Reusable Types

```yaml
domain: types_example
types:
  Address:
    line1: address.street
    line2: string? @null_rate(0.6)
    city: address.city
    state: address.state @from(city)
    zip: address.zip @from(city)
    country: address.country? @default("United States") @null_rate(1.0)

  Money:
    amount: decimal(10,2) @range(0..999999)
    currency: enum(USD, EUR, GBP, JPY) @dist(60, 20, 10, 10)

  DateRange:
    start: date
    end: date @after(start)

entities:
  Customer:
    id: uuid @primary
    billing_address: Address
    shipping_address: Address
    credit: Money
    contract: DateRange
    past_contracts: "[DateRange] @count(0..3)"
```

The fields of a type are written as a nested object, and their decorators refer to fields of the same type. Paths reach into it: `billing_address.city`. A type cannot contain itself, and cannot have the name of an enum.

`@primary`, `@id`, `@unique`, `@coverage` and `@dependent_required` belong to the rows of an entity and are errors in a type. `@auto` works there for `date`, `datetime` and `uuid`.

---

## 8. Shared Enums

```yaml
domain: enums_example
enums:
  Priority: [critical, high, medium, low]
  Continent:
    - value: NA
      label: "North America"
      weight: 25
    - value: EU
      label: "Europe"
      weight: 30
    - value: AS
      label: "Asia"
      weight: 35
    - value: other
      label: "Other"
      weight: 10

entities:
  Office:
    id: uuid @primary
    continent: Continent
    priority: Priority @dist(5, 15, 50, 30)
```

Weighted enum syntax provides inline distribution without a separate `@dist`.

### 8.1 Variant Descriptions

Each variant can carry an optional `description` for documentation purposes. Descriptions appear in `inspect` output and help collaborators understand domain-specific codes.

```yaml
# fragment
enums:
  MaterialType:
    - value: STDMATERIAL
      description: "Standard direct materials for production"
    - value: STDSERVICE
      description: "Standard services (consulting, maintenance, etc.)"
    - value: NONSTD
      description: "Non-standard or one-off purchases"
    - value: MRO
      description: "Maintenance, Repair, and Operations supplies"
```

All variant fields (`label`, `weight`, `description`) are optional and can be combined freely:

```yaml
# fragment
enums:
  Region:
    - value: NA
      label: "North America"
      weight: 25
      description: "US, Canada, and Mexico operations"
    - value: APAC
      label: "Asia-Pacific"
      weight: 35
      description: "Includes ANZ, SEA, and Greater China"
```

---

## 9. Tool Inference Rules

Tools are inferred from entity definitions and shown by `datjit inspect --infer-tools`. They describe an API for the data; `datjit` does not serve it.

### 9.1 Default Tool Surface per Entity

Every non-`@readonly` entity produces:

| Tool       | Verb     | Description                              |
|------------|----------|------------------------------------------|
| `list`     | `GET`    | Paginated list with filter/sort          |
| `get`      | `GET`    | Fetch single record by primary key       |
| `create`   | `POST`   | Create new record                        |
| `update`   | `PATCH`  | Partial update of mutable fields         |
| `delete`   | `DELETE` | Remove record (or soft-delete)           |

`@readonly` entities get only `list` and `get`.
`@immutable` entities get `list`, `get`, and `create`.
`@no_delete` entities get no `delete`.

### 9.2 Field → Tool Input Mapping

| Field                      | In `create` | In `update` |
|----------------------------|-------------|-------------|
| `@auto`                    | no          | no          |
| `@primary`                 | no          | no (used as key) |
| `@derived`, `compute`, `default_chain` | no | no       |
| has-many `[Entity]`        | no          | no          |
| `@internal`                | no          | no          |
| `@immutable`               | yes         | no          |
| `@optional`, `T?`, `@default(v)` | optional | optional |
| lists of references        | optional    | optional    |
| (none)                     | required    | optional    |

### 9.3 Filter & Sort Inference

The `list` tool automatically includes:

**Filters for:**
- All `@filterable` fields
- All `@index` fields
- All enum fields
- All reference (`->`) fields, and the type column of polymorphic ones
- All `bool` fields
- `datetime` / `date` fields, also as range filters: `_after`, `_before`

**Sort by:**
- All `@sortable` fields
- `@primary` field
- `datetime` / `date` fields
- Numeric fields with `@index`

**Search:**
- All `@searchable` fields contribute to a full-text parameter

The page size is 25 unless `@paginated` or an override sets it. The date columns of `@timestamps` and `@soft_delete` can be filtered and sorted. `@write_only` and `@internal` fields appear in none of the lists.

### 9.4 Relationship-Derived Tools

References automatically produce sub-tools:

```yaml
# fragment
Customer:
  orders: "[Order] @count(0..50)"   # tool Customer.orders: list the orders of a customer
Post:
  tags: <->Tag @count(1..5)         # tools Post.tags.list, Post.tags.link, Post.tags.unlink
```

A `@readonly` or `@immutable` entity gets only the tools that list.

### 9.5 Tool Override Syntax

Override any inferred behavior:

```yaml
domain: tools_example
entities:
  Customer:
    _meta: "@timestamps"
    id: uuid @primary
    name: person.full
    email: email @unique
    phone: phone?
    tier: enum(free, pro)
  Order:
    id: uuid @primary
    customer: ->Customer
    status: enum(open, shipped)

tools:
  Customer:
    list:
      filters: [tier, created_at, email]   # explicit filter set
      sorts: [name, created_at]            # explicit sort set
      page_size: 25                        # override default
      max_page_size: 100
    create:
      required: [name, email]              # override required fields
      optional: [tier, phone]
      defaults: { tier: free }
    update:
      mutable: [name, email, tier, phone]  # explicit mutable set
      immutable: [created_at]
    delete:
      strategy: soft                       # soft | hard | disabled

  Order:
    create: disabled                       # orders created via workflow only
    update:
      mutable: [status]                    # only status can change
```

`list`, `create`, `update` and `delete` can each be `disabled`.

### 9.6 Triggers and Extra Tools

`_triggers` documents what a change of a field sets off, and `mcp_tools` describes tools that do not come from an entity. Both appear in `inspect --infer-tools` and do not affect the generated data.

```yaml
domain: triggers_example
entities:
  Claim:
    _triggers:
      - on: status
        recompute: [payout]
      - on: [kind, amount]
        validate: [amount_limit]
    id: uuid @primary
    kind: enum(car, home)
    status: enum(open, approved)
    amount: float @range(100..5000)
    payout: float @derived(if(status == "approved", amount * 0.8, 0.0))

mcp_tools:
  verify_coverage:
    description: "Check that the policy covers a claim"
    kind: validation                       # lookup | validation | dropdown | action
    input: { claim_id: string }
    output: { covered: bool }
```

---

## 10. Volume & Generation Control

```yaml
domain: volume_example
volume:
  Customer: 100
  Order: 400..600                # a range stands for its midpoint: 500 rows
  LineItem: ~                    # inferred: 500 orders × midpoint of @count = 1500 rows

generation:
  seed: 42                       # overrides the top-level seed
  locale: en-US                  # overrides the top-level locale
  null_strategy: realistic       # realistic | never | sparse

entities:
  Customer:
    id: uuid @primary
    name: person.full
  Order:
    id: uuid @primary
    customer: ->Customer
    items: "[LineItem] @count(1..5)"
  LineItem:
    id: uuid @primary
    order: ->Order
    quantity: int @range(1..10)
```

- **Volume.** An entity that is not listed has 100 rows. `~` takes the number of rows from the entity whose field with `@count` refers to it, a has-many first; without such a field it is 100. `--volume` overrides all of this.
- **Seed.** The first of these counts: the `--seed` option (or the options of the library), `generation.seed`, `seed`, 0.
- **`null_strategy`.** `never` leaves out every null drawn by chance, also from `@null_rate`. `sparse` makes optional fields without a `@null_rate` null in 80% of the rows.
- `locales`, `id_format`, `date_format` and `currency_format` are accepted in `generation` but not implemented. `validate` warns about them.

### 10.1 LLM Settings

Used only with `datjit generate --llm-live`:

```yaml
# fragment
generation:
  llm:
    provider: ollama             # openai (default) | lmstudio | vllm | ollama
    endpoint: http://localhost:11434
    model: llama3
    temperature: 0.7
    max_tokens: 200
    timeout_secs: 90             # default 60
```

`--llm-endpoint <URL>`, or else `DATJIT_LLM_ENDPOINT`, replaces the endpoint of the schema. An API key is sent only where it belongs:

| Key | Sent to |
|-----|---------|
| `OPENAI_API_KEY` | `https://api.openai.com` only |
| `DATJIT_LLM_API_KEY` | the endpoint that you set yourself, else `https://api.openai.com`; never an endpoint from the schema |
| `api_key` in `generation.llm` | the endpoint of the request |

Replies are not cached, and live output is not reproducible.

---

## 11. Coherence Groups

Coherence groups ensure correlated fields are generated together so they make sense as a unit.

```yaml
domain: coherence_example
seed: 9
volume: { Employee: 20 }
entities:
  Employee:
    _coherence:
      identity: [first_name, last_name, email, username]
      location: [city, state, zip, timezone, phone]

    id: uuid @primary
    first_name: person.first
    last_name: person.last
    email: email
    username: person.username
    city: address.city
    state: address.state
    zip: address.zip
    timezone: timezone
    phone: phone
    salary: currency.usd @range(45000..350000)
    level: enum(junior, mid, senior, staff, principal) @correlated(salary, r=0.9)
```

The fields of a group are filled by their type, from one person or one US city. Group names are free. Types that belong to neither, such as `job.title`, are generated on their own.

Outside a group, `@from` gives the same connection for a single field: `email: email @from(name)`, `phone: phone @from(city)`. Without either, `city`, `state` and `zip` are independent.

---

## 12. Complete Example

This is the test fixture `tests/fixtures/spec_complete_example.yaml`.

```yaml
domain: project_management
version: 0.1.0
seed: 42
locale: en-US

volume:
  Organization: 3
  User: 18
  Project: 6
  Label: 9
  Task: 24
  Comment: 30

enums:
  Priority: [critical, high, medium, low]
  TaskStatus: [backlog, todo, in_progress, review, done, cancelled]

types:
  Billing:
    currency: enum(USD, EUR, GBP) @dist(60, 30, 10)
    seats: int @range(10..250) @multiple_of(5)

entities:
  Organization:
    _meta: "@timestamps"
    id: uuid @primary
    name: company.name @unique
    slug: slug @derived(slug(name)) @unique
    plan: enum(free, team, business, enterprise) @dist(40, 30, 20, 10)
    billing: Billing
    members: "[User] @count(2..12)"
    member_count: int @derived(count(members))

  User:
    _meta: "@timestamps @soft_delete"
    id: uuid @primary
    org: ->Organization
    name: person.full
    email: email @unique @from(name)
    avatar: url.avatar? @null_rate(0.3)
    role: enum(admin, manager, member, viewer) @dist(5, 15, 70, 10)
    last_login: datetime? @range(now-90d..now) @null_rate(0.1)

  Project:
    _meta: "@timestamps @soft_delete"
    id: uuid @primary
    org: ->Organization
    name: string @len(3..60) @searchable
    key: string @pattern("{AAA}") @unique @immutable
    description: text.paragraph? @null_rate(0.2)
    lead: ->User @filterable
    status: enum(planning, active, paused, completed, archived) @dist(10, 50, 10, 20, 10)
    start_date: date @range(now-1y..now+3m)
    target_date: date? @after(start_date) @within(1y, start_date) @null_rate(0.2)
    tasks: "[Task] @count(2..8)"
    task_count: int @derived(count(tasks))
    planned_hours: float @derived(round(sum(tasks.estimate_hours), 2))

  Task:
    _meta: "@timestamps"
    id: uuid @primary
    project: ->Project
    key: string @derived(concat(project.key, "-", seq)) @unique
    title: string @len(5..120) @searchable
    description: text.paragraph? @null_rate(0.4)
    status: TaskStatus @dist(10, 15, 20, 15, 35, 5)
    priority: Priority @dist(5, 15, 50, 30)
    assignee: ->User? @null_rate(0.15)
    reporter: ->User
    estimate_hours: float @range(0.5..40) @dist(lognormal, μ=1.5, σ=0.8)
    actual_hours: float @range(0.5..60) @correlated(estimate_hours, r=0.8)
    due_date: date? @after(project.start_date) @before(project.target_date) @null_rate(0.4)
    parent: ->self? @null_rate(0.7)
    labels: <->Label @count(0..4)
    comments: "[Comment] @count(0..6)"

  Label:
    id: uuid @primary
    project: ->Project
    name: string @values(bug, feature, improvement, docs, tech-debt, ux, perf)
    color: color.hex

  Comment:
    _meta: "@timestamps"
    id: uuid @primary
    task: ->Task
    author: ->User
    body: text.paragraph @len(10..500)
    edited: bool @dist(10, 90)

rules:
  - Project.lead.org == Project.org @strict
  - Task.assignee == null or Task.assignee.org == Task.project.org @strict
  - Task.reporter.org == Task.project.org @strict
  - Comment.author.org == Comment.task.project.org @strict
  - if Task.status == "done" then Task.assignee != null @strict
  - if Task.due_date != null then Task.due_date >= Task.project.start_date
  - if Project.target_date != null then days_between(Project.start_date, Project.target_date) <= 365
  - Task.updated_at >= Task.created_at
  - Comment.created_at >= Comment.task.created_at

tools:
  Task:
    list:
      filters: [project, status, priority, assignee, labels, due_date]
      sorts: [created_at, updated_at, priority, due_date]
      page_size: 50
    update:
      mutable: [title, description, status, priority, assignee, estimate_hours, due_date, parent]
  Comment:
    delete: disabled
```

---

## 13. Formal Grammar (EBNF Sketch)

```ebnf
document      = domain , { header_field } , entities , { section } ;
domain        = "domain:" , identifier ;
header_field  = ( "version:" | "seed:" | "locale:" | "volume:" | "generation:" ) , value ;
section       = enums | types | rules | tools | mcp_tools ;

entities      = "entities:" , { entity_def } ;
entity_def    = entity_name , ":" , { entity_key | field_def } ;
entity_key    = ( "_meta:" | "_coherence:" | "_indexes:" | "_triggers:" ) , value ;
field_def     = field_name , ":" , ( field_spec | field_mapping ) ;
field_spec    = type_expr , { decorator } ;
field_mapping = "type:" , field_spec , [ "label:" , text ] , [ "description:" , text ] ,
                [ "compute:" , { branch } ]
              , [ "default_chain:" , "[" , path , { "," , path } , "]" ,
                  [ "when:" , expression ] , [ "fallback:" , expression ] ] ;
branch        = "-" , ( "when:" , expression , "value:" , expression | "else:" , expression ) ;

type_expr     = primitive | semantic | enum_inline | reference | compound | named_type ;
primitive     = ( "string" | "int" | "float" | "bytes" ) , [ "(" , number , ")" ]
              | "decimal(" , number , "," , number , ")"
              | "bool" | "datetime" | "date" | "time" | "duration" | "uuid"
              | "json" | "object" | "any" | "null" ;
semantic      = tag , { "." , tag } , [ "(" , params , ")" ] ;
enum_inline   = "enum(" , value , { "," , value } , ")" ;
reference     = "->" , ( entity_name | "self" ) , [ "." , column ]
              | "->[" , entity_name , [ "." , column ] , "]"
              | "[" , entity_name , [ "." , field_name ] , "]"
              | "<->" , entity_name , [ "." , column ] ;
compound      = "[" , type_expr , "]"
              | "{" , type_expr , ":" , type_expr , "}"
              | "(" , type_expr , { "," , type_expr } , ")"
              | type_expr , "?"
              | type_expr , "|" , type_expr ;

decorator     = "@" , decorator_name , [ "(" , decorator_args , ")" ] ;
decorator_name = identifier ;
decorator_args = value | range | distribution | expression | key_values ;
range         = value , [ "<" ] , ".." , [ "<" ] , value ;
distribution  = dist_name , { "," , param_assign } ;

expression    = or_expr ;
or_expr       = and_expr , { "or" , and_expr } ;
and_expr      = not_expr , { "and" , not_expr } ;
not_expr      = [ "not" ] , comparison ;
comparison    = sum , [ ( "==" | "!=" | "<" | "<=" | ">" | ">=" ) , sum
                      | "in" , ( list | sum , ".." , sum ) ] ;
sum           = product , { ( "+" | "-" ) , product } ;
product       = unary , { ( "*" | "/" | "%" ) , unary } ;
unary         = [ "-" ] , ( literal | path | call | list | "(" , expression , ")" ) ;
call          = function_name , "(" , [ expression , { "," , expression } ] , ")" ;
path          = identifier , { "." , identifier } ;

rules         = "rules:" , { "-" , ( rule_text | rule_mapping | cross_row ) } ;
rule_text     = ( expression
                | "if" , expression , "then" , expression
                | "unique(" , path , { "," , path } , ")" ) , [ rule_modifier ] ;
rule_modifier = "@strict" | "@warn" | "@probability(" , number , ")" ;
```

---

## 14. Limits

| What | Limit |
|------|-------|
| Nesting of brackets in types, decorators, expressions and YAML | 128 levels |
| Decorators on one field or `_meta` | 64 |
| Size of an expression | 20,000 nodes, height 256 |
| Nesting of reusable types | 16 levels |
| Fields of reusable types, counted for every entity field that uses the type | 2,000,000 in all; a reference counts as 20 |
| Length of a name | 1,024 bytes |
| Text that YAML aliases (`*name`) repeat | 4 times the size of the schema plus 1 MB |
| Expected elements of one value with nested lists, maps, tuples or reusable types | 1,000,000 |
| Repetition in a `@pattern` regular expression | `{n,m}` up to 1000; minimum length 10,000 characters |

A plain list such as `[int]` may be as long as its `@count` says.

The MCP server has further limits, see the README.

---

## 15. Design Principles

1. **Semantic over structural.** A field tagged `person.full` carries more information than `string @len(5..50)`. Prefer semantic types wherever they exist.

2. **Defaults are realistic.** Without any decorators, generators should produce plausible data. Decorators *refine*, not *enable*.

3. **Derivation over duplication.** If a value can be computed from other fields, use `@derived`. This keeps the schema as the single source of truth and prevents contradictions in generated data.

4. **Coherence over independence.** Fields within an entity should make sense together. An employee in Dallas should have a phone number and a timezone of Dallas. Coherence groups and `@from` decorators encode these relationships.

5. **Tools are a projection of schema.** The tool surface is a view over the entity graph. Overrides are for policy (who can do what), not for structure.

6. **Constraints are for generators too.** Rules aren't just validation — they guide generation. A rule like `order.shipped > order.placed` tells the generator to produce temporally consistent data.
