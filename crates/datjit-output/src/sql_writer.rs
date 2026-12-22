use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::Write;

use datjit_core::error::DatjitError;
use datjit_core::model::{DdlDocument, Decorator, Entity, Field, Index, IndexSource};
use datjit_core::ports::generator::{EntityData, GeneratedDataSet};
use datjit_core::ports::{OutputWriter, SqlIndexMode, WriteOptions};
use datjit_core::sql_fragment::check_index_sql;
use datjit_core::temporal::parse_temporal_utc;
use datjit_core::types::{CompoundType, PrimitiveType, ReferenceType, TypeExpr};
use datjit_core::value::Value;
use indexmap::IndexMap;

use crate::encode::{
    hex_encode, option_or_builder, render_value_csv_cell, render_value_json_text,
    resolve_entity_order, resolve_field_order,
};

/// Maximum depth when recursively resolving SQL types across entity references.
const MAX_REF_TYPE_DEPTH: usize = 8;

/// InnoDB's limit on the total width of one index (`DYNAMIC` row format, 16 KiB pages).
const MYSQL_MAX_KEY_BYTES: usize = 3072;

/// `VARCHAR`/`VARBINARY` length of a MySQL key column whose schema declares no maximum.
const MYSQL_DEFAULT_KEY_LEN: usize = 255;

/// Charset and collation of MySQL string key columns. The default `_ci` collations would
/// reject generated values that differ only in case or accents as duplicates.
const MYSQL_KEY_COLLATION: &str = "CHARACTER SET utf8mb4 COLLATE utf8mb4_bin";

/// SQL dialect for output generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SqlDialect {
    Postgres,
    Mysql,
    Sqlite,
}

impl SqlDialect {
    /// Canonical lowercase dialect identifier.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Mysql => "mysql",
            Self::Sqlite => "sqlite",
        }
    }

    /// Maximum identifier byte length enforced by the backend.
    pub fn ident_byte_limit(&self) -> usize {
        match self {
            Self::Postgres => 63,
            Self::Mysql | Self::Sqlite => 64,
        }
    }
}

impl fmt::Display for SqlDialect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for SqlDialect {
    type Err = DatjitError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "postgres" | "pg" | "postgresql" => Ok(Self::Postgres),
            "mysql" => Ok(Self::Mysql),
            "sqlite" => Ok(Self::Sqlite),
            other => Err(DatjitError::Output(format!(
                "unsupported SQL dialect: {other}"
            ))),
        }
    }
}

pub struct SqlWriter {
    pub dialect: SqlDialect,
    pub batch_size: usize,
    pub create_tables: bool,
    pub sql_indexes: SqlIndexMode,
}

impl SqlWriter {
    pub fn new(dialect: SqlDialect) -> Self {
        Self {
            dialect,
            batch_size: 100,
            create_tables: true,
            sql_indexes: SqlIndexMode::Manual,
        }
    }

    pub fn with_batch_size(mut self, size: usize) -> Self {
        self.batch_size = size;
        self
    }

    pub fn with_create_tables(mut self, create: bool) -> Self {
        self.create_tables = create;
        self
    }

    pub fn with_indexes(mut self, mode: SqlIndexMode) -> Self {
        self.sql_indexes = mode;
        self
    }

    fn default_options(&self) -> WriteOptions {
        WriteOptions {
            sql_dialect: Some(self.dialect.as_str().to_string()),
            sql_indexes: self.sql_indexes,
            sql_batch_size: self.batch_size,
            sql_create_tables: self.create_tables,
            ..WriteOptions::default()
        }
    }
}

impl Default for SqlWriter {
    fn default() -> Self {
        Self::new(SqlDialect::Postgres)
    }
}

struct SqlEmitConfig {
    dialect: SqlDialect,
    batch_size: usize,
    create_tables: bool,
    sql_indexes: SqlIndexMode,
}

impl OutputWriter for SqlWriter {
    fn format(&self) -> &'static str {
        "sql"
    }

    fn write_with_options(
        &self,
        data: &GeneratedDataSet,
        doc: Option<&DdlDocument>,
        dest: &mut dyn Write,
        opts: &WriteOptions,
    ) -> Result<(), DatjitError> {
        let dialect = match opts.sql_dialect.as_deref() {
            Some(d) if !d.is_empty() => d.parse::<SqlDialect>()?,
            _ => self.dialect,
        };
        let unset = WriteOptions::default();
        let batch_size = match opts.sql_batch_size {
            0 => self.batch_size,
            n => option_or_builder(n, unset.sql_batch_size, self.batch_size),
        };
        let cfg = SqlEmitConfig {
            dialect,
            batch_size: batch_size.max(1),
            create_tables: option_or_builder(
                opts.sql_create_tables,
                unset.sql_create_tables,
                self.create_tables,
            ),
            sql_indexes: option_or_builder(opts.sql_indexes, unset.sql_indexes, self.sql_indexes),
        };

        let order = resolve_entity_order(data, doc, opts.entity_filter.as_deref())?;
        check_schema_text(&order, data, doc)?;
        check_case_collisions(&order, data, doc, dialect)?;
        let index_names = resolve_index_names(doc, &cfg);
        let mut types = SqlTypes::new(doc);

        for (idx, entity_name) in order.iter().enumerate() {
            if idx > 0 {
                write_str(dest, "\n")?;
            }
            if let Some(entity_data) = data.entities.get(*entity_name) {
                let columns = sql_columns(entity_data, doc, entity_name);
                write_entity_sql(
                    entity_name,
                    entity_data,
                    &mut types,
                    &columns,
                    &index_names,
                    &cfg,
                    dest,
                )?;
            }
        }
        Ok(())
    }

    fn write(&self, data: &GeneratedDataSet, dest: &mut dyn Write) -> Result<(), DatjitError> {
        self.write_with_options(data, None, dest, &self.default_options())
    }

    fn write_entity(
        &self,
        entity_name: &str,
        data: &GeneratedDataSet,
        dest: &mut dyn Write,
    ) -> Result<(), DatjitError> {
        let opts = WriteOptions {
            entity_filter: Some(entity_name.to_string()),
            standalone_entity: true,
            ..self.default_options()
        };
        self.write_with_options(data, None, dest, &opts)
    }
}

/// Columns of a table: the output fields without reverse has-many collections, whose foreign
/// key is a column of the other table.
fn sql_columns<'a>(
    entity_data: &'a EntityData,
    doc: Option<&'a DdlDocument>,
    entity_name: &str,
) -> Vec<&'a str> {
    let schema = doc.and_then(|d| d.entities.get(entity_name));
    let is_reverse = |name: &str| {
        schema
            .and_then(|ent| ent.fields.get(name))
            .is_some_and(|f| f.inverse_field.is_some())
    };
    let mut columns = resolve_field_order(entity_data, doc, entity_name);
    columns.retain(|name| !is_reverse(name));
    columns
}

/// Reject, before anything is written, text that no quoting can make safe: raw index SQL
/// that leaves its statement, and NUL characters. PostgreSQL cannot store NUL and SQLite
/// stops reading there, so it is refused in every dialect and at any depth of a value.
fn check_schema_text(
    order: &[&str],
    data: &GeneratedDataSet,
    doc: Option<&DdlDocument>,
) -> Result<(), DatjitError> {
    let nul = |place: String| {
        Err(DatjitError::Output(format!(
            "{place} contains a NUL character, which SQL text cannot hold"
        )))
    };
    for &entity_name in order {
        if entity_name.contains('\0') {
            return nul(format!("entity name {entity_name:?}"));
        }
        if let Some(entity) = doc.and_then(|d| d.entities.get(entity_name)) {
            check_index_sql(entity_name, entity)?;
            if let Some(idx) = entity.indexes.iter().find(|i| i.name.contains('\0')) {
                return nul(format!("{entity_name} index name {:?}", idx.name));
            }
        }
        let Some(entity_data) = data.entities.get(entity_name) else {
            continue;
        };
        for column in sql_columns(entity_data, doc, entity_name) {
            if column.contains('\0') {
                return nul(format!("{entity_name} column name {column:?}"));
            }
            let mut values = entity_data.rows.iter().filter_map(|row| row.get(column));
            if values.any(contains_nul) {
                return nul(format!("a value of {entity_name}.{column}"));
            }
        }
    }
    Ok(())
}

fn contains_nul(value: &Value) -> bool {
    match value.unwrap_ref() {
        Value::List(items) | Value::Tuple(items) => items.iter().any(contains_nul),
        Value::Map(pairs) => pairs
            .iter()
            .any(|(k, v)| k.contains('\0') || contains_nul(v)),
        other => other.as_str().is_some_and(|s| s.contains('\0')),
    }
}

/// Reject names that are distinct in the schema but equal to a case-insensitive backend.
fn check_case_collisions(
    order: &[&str],
    data: &GeneratedDataSet,
    doc: Option<&DdlDocument>,
    dialect: SqlDialect,
) -> Result<(), DatjitError> {
    let check = |what: &str, names: &[&str]| -> Result<(), DatjitError> {
        let mut seen: HashMap<String, &str> = HashMap::new();
        for &name in names {
            if let Some(first) = seen.insert(fold_ident(name, dialect), name) {
                return Err(DatjitError::Output(format!(
                    "{what} names {first:?} and {name:?} collide: {dialect} compares them without case"
                )));
            }
        }
        Ok(())
    };

    // MySQL table names follow the server's file system, so only its columns are checked.
    if dialect == SqlDialect::Sqlite {
        check("table", order)?;
    }
    if dialect != SqlDialect::Postgres {
        for entity_name in order {
            if let Some(entity_data) = data.entities.get(*entity_name) {
                let columns = sql_columns(entity_data, doc, entity_name);
                check(&format!("{entity_name} column"), &columns)?;
            }
        }
    }
    Ok(())
}

/// Fold an identifier the way `dialect` compares quoted identifiers.
fn fold_ident(name: &str, dialect: SqlDialect) -> String {
    match dialect {
        SqlDialect::Postgres => name.to_string(),
        SqlDialect::Mysql => name.to_lowercase(),
        SqlDialect::Sqlite => name.to_ascii_lowercase(),
    }
}

/// Indexes of `entity` selected by `mode`, in declaration order.
fn selected_indexes(entity: &Entity, mode: SqlIndexMode) -> impl Iterator<Item = &Index> {
    entity.indexes.iter().filter(move |idx| {
        !idx.fields.is_empty()
            && match mode {
                SqlIndexMode::None => false,
                SqlIndexMode::Manual => idx.source == IndexSource::Manual,
                SqlIndexMode::Auto => true,
            }
    })
}

/// Emitted index names per entity, parallel to [`selected_indexes`].
type IndexNames = HashMap<String, Vec<String>>;

/// Choose index names for the whole document.
///
/// PostgreSQL (per schema) and SQLite (per database) keep tables and indexes in one
/// namespace, so a name used more than once there is qualified with its table name. Names
/// depend on the document only, never on which entities are written. MySQL scopes index
/// names to the table and keeps them as declared.
fn resolve_index_names(doc: Option<&DdlDocument>, cfg: &SqlEmitConfig) -> IndexNames {
    let mut names = IndexNames::new();
    let Some(doc) = doc else {
        return names;
    };
    let fold = |name: &str| fold_ident(name, cfg.dialect);

    let mut uses: HashMap<String, usize> = HashMap::new();
    if cfg.dialect != SqlDialect::Mysql {
        for table in doc.entities.keys() {
            *uses
                .entry(fold(&object_name(table, cfg.dialect)))
                .or_default() += 1;
        }
        for entity in doc.entities.values() {
            for idx in selected_indexes(entity, cfg.sql_indexes) {
                *uses
                    .entry(fold(&clamp_ident(&idx.name, cfg.dialect)))
                    .or_default() += 1;
            }
        }
    }

    // `uses` only grows, so names that fold alike can resume where the last one stopped. A
    // clamped name ends in a hash of its own spelling and has to be tried from the start.
    let mut next_suffix: HashMap<String, usize> = HashMap::new();
    for (table, entity) in &doc.entities {
        let mut entity_names = Vec::new();
        for idx in selected_indexes(entity, cfg.sql_indexes) {
            let declared = clamp_ident(&idx.name, cfg.dialect);
            if uses.get(&fold(&declared)).is_none_or(|&n| n <= 1) {
                entity_names.push(declared);
                continue;
            }
            let qualified = format!("{table}_{}", idx.name);
            let mut candidate = clamp_ident(&qualified, cfg.dialect);
            if uses.contains_key(&fold(&candidate)) {
                let next = next_suffix.entry(fold(&qualified)).or_insert(2);
                let resumed = format!("{qualified}_{next}");
                let mut suffix = if resumed.len() <= cfg.dialect.ident_byte_limit() {
                    *next
                } else {
                    2
                };
                while uses.contains_key(&fold(&candidate)) {
                    candidate = clamp_ident(&format!("{qualified}_{suffix}"), cfg.dialect);
                    suffix += 1;
                }
                *next = suffix.max(*next);
            }
            uses.insert(fold(&candidate), 1);
            entity_names.push(candidate);
        }
        names.insert(table.clone(), entity_names);
    }
    names
}

/// How a column takes part in MySQL indexes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyUse {
    /// Usable at full width.
    Full,
    /// Values exceed the index limit, so only a prefix of this length can be indexed.
    Prefix(usize),
    /// The column type cannot be indexed.
    Unsupported,
}

/// One emitted column.
struct Column<'a> {
    name: &'a str,
    quoted: String,
    sql_type: String,
    /// Values must be JSON documents.
    json: bool,
    primary: bool,
    key_use: KeyUse,
    /// The column would hold dates or times, but some values are neither.
    is_damaged: bool,
}

impl Column<'_> {
    fn literal(&self, value: &Value, dialect: SqlDialect) -> String {
        if self.json {
            return json_sql_literal(value, dialect);
        }
        let value = value.unwrap_ref();
        let sql_type = self.sql_type.as_str();
        if matches!(value, Value::Null) {
            "NULL".to_string()
        } else if sql_type.starts_with("TEXT") || sql_type.starts_with("VARCHAR") {
            escape_sql_string(&render_value_csv_cell(value), dialect)
        } else if sql_type == "TIMESTAMPTZ" || sql_type.starts_with("DATETIME") {
            datetime_literal(value, dialect)
        } else {
            value_to_sql(value, dialect)
        }
    }
}

fn write_entity_sql<'a>(
    entity_name: &str,
    entity_data: &EntityData,
    types: &mut SqlTypes<'a>,
    columns: &[&str],
    index_names: &IndexNames,
    cfg: &SqlEmitConfig,
    dest: &mut dyn Write,
) -> Result<(), DatjitError> {
    let schema = types.entity(entity_name);
    let table_q = quote_object(entity_name, cfg.dialect);

    if columns.is_empty() {
        return write_note(
            dest,
            &format!("table {table_q} omitted: it has no output columns"),
        );
    }
    for name in std::iter::once(&entity_name).chain(columns) {
        let short = object_name(name, cfg.dialect);
        if short != *name {
            write_note(
                dest,
                &format!(
                    "name {name:?} exceeds the {} limit, shortened to {short:?}",
                    cfg.dialect
                ),
            )?;
        }
    }

    let primary: Vec<&str> = match schema {
        Some(ent) => columns
            .iter()
            .copied()
            .filter(|c| ent.fields.get(*c).is_some_and(Field::is_primary))
            .collect(),
        None => Vec::new(),
    };
    // Indexes on columns that are not written (`@internal`) cannot be created.
    let written: HashSet<&str> = columns.iter().copied().collect();
    let mut indexes: Vec<(&Index, &str)> = Vec::new();
    if let (Some(ent), Some(names)) = (schema, index_names.get(entity_name)) {
        for (idx, name) in selected_indexes(ent, cfg.sql_indexes).zip(names) {
            match idx.fields.iter().find(|f| !written.contains(f.as_str())) {
                Some(missing) => write_note(
                    dest,
                    &format!("index {name:?} omitted: column {missing:?} is not in the output"),
                )?,
                None => indexes.push((idx, name.as_str())),
            }
        }
    }

    let mut keys: Vec<Vec<&str>> = Vec::new();
    if !primary.is_empty() {
        keys.push(primary);
    }
    keys.extend(
        indexes
            .iter()
            .map(|(idx, _)| idx.fields.iter().map(String::as_str).collect()),
    );
    let cols = plan_columns(schema, entity_data, types, columns, &keys, cfg.dialect);
    for col in cols.iter().filter(|col| col.is_damaged) {
        write_note(
            dest,
            &format!(
                "column {} is TEXT: some of its values are not valid dates or times",
                col.quoted
            ),
        )?;
    }
    let by_name = columns_by_name(&cols);

    if cfg.create_tables {
        write_create_table(&table_q, &cols, dest)?;
    }
    for (idx, name) in indexes {
        write_index(idx, name, &table_q, &by_name, cfg.dialect, dest)?;
    }
    for chunk in entity_data.rows.chunks(cfg.batch_size) {
        write_insert_batch(&table_q, &cols, chunk, cfg.dialect, dest)?;
    }
    Ok(())
}

/// The columns by name, for the parts of a table that refer to them.
fn columns_by_name<'c, 'n>(cols: &'c [Column<'n>]) -> HashMap<&'n str, &'c Column<'n>> {
    cols.iter().map(|c| (c.name, c)).collect()
}

fn plan_columns<'a, 'n>(
    schema: Option<&'a Entity>,
    entity_data: &EntityData,
    types: &mut SqlTypes<'a>,
    columns: &[&'n str],
    keys: &[Vec<&str>],
    dialect: SqlDialect,
) -> Vec<Column<'n>> {
    let mut cols: Vec<Column<'n>> = columns
        .iter()
        .map(|&name| {
            let field = schema.and_then(|ent| ent.fields.get(name));
            let (mut sql_type, json) = match field {
                Some(f) => (
                    types.of_field(f, dialect, schema, 0),
                    types.of_field(f, SqlDialect::Postgres, schema, 0)
                        == json_sql_type(SqlDialect::Postgres),
                ),
                None => (infer_sql_type(name, entity_data, dialect), false),
            };
            let values = || entity_data.rows.iter().filter_map(|row| row.get(name));
            let is_damaged = is_temporal(&sql_type) && values().any(is_not_temporal);
            if is_damaged {
                sql_type = "TEXT".to_string();
            } else if matches!(sql_type.as_str(), "DATETIME" | "TIME")
                && dialect == SqlDialect::Mysql
                && values().any(has_fraction)
            {
                // Without a precision MySQL rounds to whole seconds.
                sql_type.push_str("(6)");
            }
            Column {
                name,
                quoted: quote_object(name, dialect),
                sql_type,
                json,
                primary: field.is_some_and(Field::is_primary),
                key_use: KeyUse::Full,
                is_damaged,
            }
        })
        .collect();

    if dialect == SqlDialect::Mysql {
        let limits = mysql_key_limits(&cols, keys);
        for col in &mut cols {
            if let Some(&limit) = limits.get(col.name) {
                let field = schema.and_then(|ent| ent.fields.get(col.name));
                size_mysql_key_column(col, limit, field, entity_data);
            }
        }
    }
    cols
}

fn is_temporal(sql_type: &str) -> bool {
    matches!(sql_type, "DATE" | "TIME" | "DATETIME" | "TIMESTAMPTZ")
}

/// Whether `value` is what `@dirty(format_mix)` leaves of a date or time.
fn is_not_temporal(value: &Value) -> bool {
    matches!(value.unwrap_ref(), Value::String(_))
}

fn has_fraction(value: &Value) -> bool {
    value.unwrap_ref().as_str().is_some_and(|s| s.contains('.'))
}

/// Bytes one character of a variable-width MySQL column takes in an index.
fn mysql_unit_bytes(sql_type: &str) -> Option<usize> {
    match sql_type {
        "TEXT" => Some(4),
        "BLOB" => Some(1),
        _ => None,
    }
}

/// Largest length each key column may have so that every index containing it stays within
/// [`MYSQL_MAX_KEY_BYTES`], sharing an index's budget equally among its variable columns.
fn mysql_key_limits(cols: &[Column<'_>], keys: &[Vec<&str>]) -> HashMap<String, usize> {
    let by_name = columns_by_name(cols);
    let type_of = |name: &str| by_name.get(name).map_or("", |c| c.sql_type.as_str());
    let mut limits: HashMap<String, usize> = HashMap::new();
    for key in keys {
        let variable = key
            .iter()
            .filter(|c| mysql_unit_bytes(type_of(c)).is_some())
            .count();
        // CHAR(36) is 144 bytes in utf8mb4; every other fixed type fits in 32.
        let fixed: usize = key
            .iter()
            .filter(|c| mysql_unit_bytes(type_of(c)).is_none())
            .map(|c| if type_of(c) == "CHAR(36)" { 144 } else { 32 })
            .sum();
        for col in key {
            let limit = match mysql_unit_bytes(type_of(col)) {
                Some(unit) => MYSQL_MAX_KEY_BYTES.saturating_sub(fixed) / variable.max(1) / unit,
                None => 0,
            };
            limits
                .entry((*col).to_string())
                .and_modify(|l| *l = limit.min(*l))
                .or_insert(limit);
        }
    }
    limits
}

/// Give a MySQL key column a bounded type: `TEXT` and `BLOB` need an explicit key length
/// (error 1170) and `JSON` cannot be a key at all (error 3152).
fn size_mysql_key_column(
    col: &mut Column<'_>,
    limit: usize,
    field: Option<&Field>,
    entity_data: &EntityData,
) {
    if col.sql_type == json_sql_type(SqlDialect::Mysql) {
        col.key_use = KeyUse::Unsupported;
        return;
    }
    if mysql_unit_bytes(&col.sql_type).is_none() {
        return;
    }

    let longest = entity_data
        .rows
        .iter()
        .filter_map(|row| row.get(col.name))
        .map(|v| match v.unwrap_ref() {
            Value::Bytes(b) => b.len(),
            other => render_value_csv_cell(other).chars().count(),
        })
        .max()
        .unwrap_or(0);
    if longest > limit {
        col.key_use = KeyUse::Prefix(limit);
        return;
    }

    let declared = field
        .and_then(declared_max_len)
        .unwrap_or(MYSQL_DEFAULT_KEY_LEN);
    let len = declared.max(longest).min(limit).max(1);
    col.sql_type = if col.sql_type == "BLOB" {
        format!("VARBINARY({len})")
    } else {
        format!("VARCHAR({len}) {MYSQL_KEY_COLLATION}")
    };
}

/// Maximum length declared by `@len(lo..hi)`, `string(n)` or `bytes(n)`.
fn declared_max_len(field: &Field) -> Option<usize> {
    let from_len = field.decorators.iter().find_map(|d| match d {
        Decorator::Len(_, hi) => Some(*hi),
        _ => None,
    });
    from_len.or(match field.type_expr.unwrap_nullable() {
        TypeExpr::Primitive(PrimitiveType::String(n) | PrimitiveType::Bytes(n)) => *n,
        _ => None,
    })
}

fn write_create_table(
    table_q: &str,
    cols: &[Column<'_>],
    dest: &mut dyn Write,
) -> Result<(), DatjitError> {
    let key_cols: Vec<&Column<'_>> = cols.iter().filter(|c| c.primary).collect();
    let blocked = key_cols.iter().find(|c| c.key_use != KeyUse::Full);
    if let Some(col) = blocked {
        write_note(
            dest,
            &format!(
                "PRIMARY KEY of {table_q} omitted: MySQL cannot index all of {}",
                col.quoted
            ),
        )?;
    }

    let mut lines: Vec<String> = cols
        .iter()
        .map(|c| {
            // SQLite allows NULL in a PRIMARY KEY unless NOT NULL is explicit.
            let not_null = if c.primary { " NOT NULL" } else { "" };
            format!("  {} {}{not_null}", c.quoted, c.sql_type)
        })
        .collect();
    if !key_cols.is_empty() && blocked.is_none() {
        let names: Vec<&str> = key_cols.iter().map(|c| c.quoted.as_str()).collect();
        lines.push(format!("  PRIMARY KEY ({})", names.join(", ")));
    }
    write_str(
        dest,
        &format!("CREATE TABLE {table_q} (\n{}\n);\n", lines.join(",\n")),
    )
}

/// Emit one `CREATE [UNIQUE ]INDEX`, with a note for every part the dialect cannot express.
fn write_index(
    idx: &Index,
    name: &str,
    table_q: &str,
    cols: &HashMap<&str, &Column<'_>>,
    dialect: SqlDialect,
    dest: &mut dyn Write,
) -> Result<(), DatjitError> {
    let name_q = quote_identifier(name, dialect);
    let mut method = idx
        .method
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty());
    let where_clause = idx
        .where_clause
        .as_deref()
        .map(str::trim)
        .filter(|w| !w.is_empty());
    let mut unique = idx.unique;
    let mut parts = Vec::with_capacity(idx.fields.len());

    for field in &idx.fields {
        let Some(col) = cols.get(field.as_str()) else {
            continue;
        };
        match col.key_use {
            KeyUse::Full => parts.push(col.quoted.clone()),
            KeyUse::Prefix(len) => {
                if unique {
                    unique = false;
                    write_note(
                        dest,
                        &format!(
                            "index {name_q} is not UNIQUE: values of {} exceed the MySQL key limit",
                            col.quoted
                        ),
                    )?;
                }
                parts.push(format!("{}({len})", col.quoted));
            }
            KeyUse::Unsupported => {
                return write_note(
                    dest,
                    &format!(
                        "index {name_q} omitted: MySQL cannot index {} column {}",
                        col.sql_type, col.quoted
                    ),
                );
            }
        }
    }

    if dialect == SqlDialect::Mysql {
        if where_clause.is_some() {
            let effect = if unique {
                "it covers all rows and is not UNIQUE"
            } else {
                "it covers all rows"
            };
            write_note(
                dest,
                &format!("index {name_q}: MySQL has no partial indexes, so {effect}"),
            )?;
            unique = false;
        }
        if let Some(m) =
            method.filter(|m| !["btree", "hash"].contains(&m.to_ascii_lowercase().as_str()))
        {
            write_note(
                dest,
                &format!("index {name_q}: MySQL has no {m:?} index method, using the default"),
            )?;
            method = None;
        }
    }

    if dialect == SqlDialect::Postgres {
        if let Some((m, reason)) =
            method.and_then(|m| Some((m, postgres_method_conflict(m, unique, parts.len())?)))
        {
            write_note(
                dest,
                &format!("index {name_q}: a PostgreSQL {m:?} index {reason}, using the default"),
            )?;
            method = None;
        }
    }

    let unique = if unique { "UNIQUE " } else { "" };
    let using = method.map_or(String::new(), |m| format!(" USING {m}"));
    let filter = where_clause.map_or(String::new(), |w| format!(" WHERE {w}"));
    let col_list = parts.join(", ");
    let stmt = match dialect {
        SqlDialect::Mysql => {
            format!("CREATE {unique}INDEX {name_q}{using} ON {table_q} ({col_list});\n")
        }
        SqlDialect::Postgres => {
            format!("CREATE {unique}INDEX {name_q} ON {table_q}{using} ({col_list}){filter};\n")
        }
        // SQLite has no index methods.
        SqlDialect::Sqlite => {
            format!("CREATE {unique}INDEX {name_q} ON {table_q} ({col_list}){filter};\n")
        }
    };
    write_str(dest, &stmt)
}

/// What keeps PostgreSQL from creating an index of `columns` columns with `method`.
fn postgres_method_conflict(method: &str, unique: bool, columns: usize) -> Option<&'static str> {
    let method = method.to_ascii_lowercase();
    if unique && ["hash", "gin", "gist", "spgist", "brin"].contains(&method.as_str()) {
        Some("cannot be UNIQUE")
    } else if columns > 1 && ["hash", "spgist"].contains(&method.as_str()) {
        Some("has only one column")
    } else {
        None
    }
}

/// Write a one-line SQL comment; control characters are blanked so names cannot end it.
fn write_note(dest: &mut dyn Write, text: &str) -> Result<(), DatjitError> {
    let line: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    write_str(dest, &format!("-- datjit: {line}\n"))
}

/// Table or column name as the backend stores it.
///
/// PostgreSQL truncates names over 63 bytes, which can merge two columns, and MySQL rejects
/// names over 64 characters. SQLite has no limit.
fn object_name(name: &str, dialect: SqlDialect) -> String {
    let too_long = match dialect {
        SqlDialect::Postgres => name.len() > dialect.ident_byte_limit(),
        SqlDialect::Mysql => name.chars().count() > dialect.ident_byte_limit(),
        SqlDialect::Sqlite => false,
    };
    if too_long {
        clamp_ident(name, dialect)
    } else {
        name.to_string()
    }
}

fn quote_object(name: &str, dialect: SqlDialect) -> String {
    quote_identifier(&object_name(name, dialect), dialect)
}

/// Clamp an identifier to the dialect's byte budget (`63` on Postgres, `64` on MySQL/SQLite).
///
/// On overflow, truncates on a valid UTF-8 character boundary to at most `limit - 9` bytes
/// and appends `"_"` + 8 lowercase hex digits of the FNV-1a-32 hash of the full `name`.
pub fn clamp_ident(name: &str, dialect: SqlDialect) -> String {
    let limit = dialect.ident_byte_limit();
    if name.len() <= limit {
        return name.to_string();
    }

    let suffix = format!("_{:08x}", fnv1a_32(name.as_bytes()));
    let max_prefix = limit.saturating_sub(suffix.len());
    let mut cut = max_prefix.min(name.len());
    while cut > 0 && !name.is_char_boundary(cut) {
        cut -= 1;
    }

    let mut out = String::with_capacity(cut + suffix.len());
    out.push_str(&name[..cut]);
    out.push_str(&suffix);
    out
}

fn fnv1a_32(bytes: &[u8]) -> u32 {
    const OFFSET_BASIS: u32 = 0x811c_9dc5;
    const PRIME: u32 = 0x0100_0193;

    let mut hash = OFFSET_BASIS;
    for &b in bytes {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

fn write_insert_batch(
    table_q: &str,
    cols: &[Column<'_>],
    rows: &[IndexMap<String, Value>],
    dialect: SqlDialect,
    dest: &mut dyn Write,
) -> Result<(), DatjitError> {
    let names: Vec<&str> = cols.iter().map(|c| c.quoted.as_str()).collect();
    write_str(
        dest,
        &format!("INSERT INTO {table_q} ({}) VALUES\n", names.join(", ")),
    )?;

    for (row_idx, row) in rows.iter().enumerate() {
        let values: Vec<String> = cols
            .iter()
            .map(|col| {
                let value = row.get(col.name).unwrap_or(&Value::Null);
                col.literal(value, dialect)
            })
            .collect();

        let separator = if row_idx + 1 < rows.len() { "," } else { ";" };
        write_str(dest, &format!("  ({}){separator}\n", values.join(", ")))?;
    }

    Ok(())
}

/// Format a value destined for a JSON/JSONB SQL column.
///
/// `Null` stays SQL `NULL`; any other value (including scalar leaves like strings,
/// ints, or bools) is rendered as valid compact JSON inside a single-quoted SQL literal.
pub fn json_sql_literal(value: &Value, dialect: SqlDialect) -> String {
    match value.unwrap_ref() {
        Value::Null => "NULL".to_string(),
        other => escape_sql_string(&render_value_json_text(other), dialect),
    }
}

/// An instant in UTC, whatever the time zone of the session that loads it. MySQL `DATETIME` has
/// no zone and rejects the `Z` designator (error 1292).
fn datetime_literal(value: &Value, dialect: SqlDialect) -> String {
    let instant = value.as_str().and_then(parse_temporal_utc);
    let Some((instant, _)) = instant else {
        return value_to_sql(value, dialect);
    };
    let zone = if dialect == SqlDialect::Mysql {
        ""
    } else {
        "Z"
    };
    let text = format!("{}{zone}", instant.format("%Y-%m-%dT%H:%M:%S%.f"));
    escape_sql_string(&text, dialect)
}

/// MySQL reads a number without an exponent as a `DECIMAL`, which has at most 65 digits.
fn float_literal(n: f64) -> String {
    match n.abs() {
        size if size != 0.0 && !(1e-15..1e30).contains(&size) => format!("{n:e}"),
        _ => n.to_string(),
    }
}

fn value_to_sql(value: &Value, dialect: SqlDialect) -> String {
    match value {
        Value::Null => "NULL".to_string(),
        Value::Bool(b) => match dialect {
            SqlDialect::Postgres => if *b { "TRUE" } else { "FALSE" }.to_string(),
            SqlDialect::Mysql | SqlDialect::Sqlite => if *b { "1" } else { "0" }.to_string(),
        },
        Value::Int(n) => n.to_string(),
        Value::Float(n) => {
            if n.is_finite() {
                float_literal(*n)
            } else {
                "NULL".to_string()
            }
        }
        Value::Decimal(d) => d.to_string(),
        Value::String(s)
        | Value::DateTime(s)
        | Value::Date(s)
        | Value::Time(s)
        | Value::Duration(s)
        | Value::Uuid(s) => escape_sql_string(s, dialect),
        Value::Bytes(b) => {
            let hex = hex_encode(b);
            match dialect {
                SqlDialect::Postgres => format!("'\\x{hex}'"),
                SqlDialect::Mysql | SqlDialect::Sqlite => format!("X'{hex}'"),
            }
        }
        Value::List(_) | Value::Map(_) | Value::Tuple(_) => {
            escape_sql_string(&render_value_json_text(value), dialect)
        }
        Value::Ref(_entity, pk) => value_to_sql(pk, dialect),
    }
}

/// Quote a string literal for `dialect`.
///
/// MySQL also treats `\` as an escape character inside literals (unless the session enables
/// `NO_BACKSLASH_ESCAPES`), so it is doubled there. PostgreSQL (with its default
/// `standard_conforming_strings`) and SQLite take it literally.
fn escape_sql_string(s: &str, dialect: SqlDialect) -> String {
    let quoted = s.replace('\'', "''");
    match dialect {
        SqlDialect::Mysql => format!("'{}'", quoted.replace('\\', "\\\\")),
        SqlDialect::Postgres | SqlDialect::Sqlite => format!("'{quoted}'"),
    }
}

/// Quote a SQL identifier safely for `dialect`, doubling embedded quote characters.
pub fn quote_identifier(name: &str, dialect: SqlDialect) -> String {
    match dialect {
        SqlDialect::Postgres | SqlDialect::Sqlite => {
            format!("\"{}\"", name.replace('"', "\"\""))
        }
        SqlDialect::Mysql => format!("`{}`", name.replace('`', "``")),
    }
}

/// Column types of one document.
///
/// A reference has the type of the column it points to, which may be a union of further
/// references. Each column is therefore resolved once per depth and remembered: following
/// every path again would take time exponential in [`MAX_REF_TYPE_DEPTH`].
struct SqlTypes<'a> {
    doc: Option<&'a DdlDocument>,
    /// Keyed by the address of an entity borrowed from `doc`.
    key_fields: HashMap<*const Entity, Option<&'a Field>>,
    /// Keyed by the address of a field borrowed from `doc`.
    fields: HashMap<(*const Field, SqlDialect, usize), String>,
}

impl<'a> SqlTypes<'a> {
    fn new(doc: Option<&'a DdlDocument>) -> Self {
        Self {
            doc,
            key_fields: HashMap::new(),
            fields: HashMap::new(),
        }
    }

    fn entity(&self, name: &str) -> Option<&'a Entity> {
        self.doc?.entities.get(name)
    }

    fn of(
        &mut self,
        ty: &TypeExpr,
        dialect: SqlDialect,
        current: Option<&'a Entity>,
        depth: usize,
    ) -> String {
        if depth >= MAX_REF_TYPE_DEPTH {
            return "TEXT".to_string();
        }

        match ty {
            TypeExpr::Compound(CompoundType::Nullable(inner)) => {
                self.of(inner, dialect, current, depth + 1)
            }
            TypeExpr::Primitive(prim) => primitive_sql_type(prim, dialect),
            TypeExpr::Compound(
                CompoundType::List(_) | CompoundType::Map(_, _) | CompoundType::Tuple(_),
            ) => json_sql_type(dialect).to_string(),
            TypeExpr::Compound(CompoundType::Union(members)) => common_sql_type(
                members
                    .iter()
                    .filter(|m| !matches!(m, TypeExpr::Primitive(PrimitiveType::Null)))
                    .map(|m| self.of(m, dialect, current, depth + 1)),
            ),
            TypeExpr::Semantic(st) => {
                let full = st.full_name();
                match full.as_str() {
                    "uuid" => uuid_sql_type(dialect).to_string(),
                    "person.age" => int_sql_type(dialect).to_string(),
                    "person.dob" => date_sql_type(dialect).to_string(),
                    "geo.lat" | "geo.lng" | "currency.usd" | "currency.eur" => {
                        float_sql_type(dialect).to_string()
                    }
                    "geo.point" => json_sql_type(dialect).to_string(),
                    _ => "TEXT".to_string(),
                }
            }
            TypeExpr::Enum(_) => "TEXT".to_string(),
            TypeExpr::Named(name) => {
                if self.doc.is_some_and(|d| d.types.contains_key(name)) {
                    json_sql_type(dialect).to_string()
                } else {
                    "TEXT".to_string()
                }
            }
            TypeExpr::Reference(ref_ty) => self.of_reference(ref_ty, dialect, current, depth),
        }
    }

    /// Type of a declared field of `entity`: `@render(text)` stores text whatever the
    /// declared type is.
    fn of_field(
        &mut self,
        field: &'a Field,
        dialect: SqlDialect,
        entity: Option<&'a Entity>,
        depth: usize,
    ) -> String {
        let key = (std::ptr::from_ref(field), dialect, depth);
        if let Some(known) = self.fields.get(&key) {
            return known.clone();
        }
        let sql_type = if field.is_render_text() {
            "TEXT".to_string()
        } else {
            self.of(&field.type_expr, dialect, entity, depth)
        };
        self.fields.insert(key, sql_type.clone());
        sql_type
    }

    /// Type of the column a reference to `target` holds: `column`, or else its key field.
    fn of_target(
        &mut self,
        target: Option<&'a Entity>,
        column: Option<&str>,
        dialect: SqlDialect,
        depth: usize,
    ) -> String {
        let field = target.and_then(|entity| match column {
            Some(name) => entity.fields.get(name),
            None => *self
                .key_fields
                .entry(std::ptr::from_ref(entity))
                .or_insert_with(|| entity.key_field()),
        });
        match field {
            Some(field) => self.of_field(field, dialect, target, depth + 1),
            None => "TEXT".to_string(),
        }
    }

    fn of_reference(
        &mut self,
        ref_ty: &ReferenceType,
        dialect: SqlDialect,
        current: Option<&'a Entity>,
        depth: usize,
    ) -> String {
        match ref_ty {
            ReferenceType::BelongsTo {
                target,
                target_field,
                ..
            } => {
                let entity = if target == "self" {
                    current
                } else {
                    self.entity(target)
                };
                self.of_target(entity, target_field.as_deref(), dialect, depth)
            }
            ReferenceType::SelfRef { target_field, .. } => {
                self.of_target(current, target_field.as_deref(), dialect, depth)
            }
            ReferenceType::HasMany { .. } | ReferenceType::ManyToMany { .. } => {
                json_sql_type(dialect).to_string()
            }
            ReferenceType::Polymorphic { targets } => common_sql_type(
                targets
                    .iter()
                    .map(|t| self.of_target(self.entity(t), None, dialect, depth)),
            ),
        }
    }
}

/// The type all alternatives share, or `TEXT` if they differ or there are none.
fn common_sql_type(mut types: impl Iterator<Item = String>) -> String {
    match types.next() {
        Some(first) if types.all(|t| t == first) => first,
        _ => "TEXT".to_string(),
    }
}

fn primitive_sql_type(prim: &PrimitiveType, dialect: SqlDialect) -> String {
    match prim {
        PrimitiveType::Decimal(p, s) => match dialect {
            SqlDialect::Postgres => format!("NUMERIC({p}, {s})"),
            SqlDialect::Mysql => format!("DECIMAL({p}, {s})"),
            SqlDialect::Sqlite => "REAL".to_string(),
        },
        PrimitiveType::Bool => bool_sql_type(dialect).to_string(),
        PrimitiveType::DateTime => datetime_sql_type(dialect).to_string(),
        PrimitiveType::Date => date_sql_type(dialect).to_string(),
        PrimitiveType::Time => time_sql_type(dialect).to_string(),
        PrimitiveType::Uuid => uuid_sql_type(dialect).to_string(),
        PrimitiveType::Json | PrimitiveType::Any => json_sql_type(dialect).to_string(),
        PrimitiveType::Int(_) => int_sql_type(dialect).to_string(),
        PrimitiveType::Float(_) => float_sql_type(dialect).to_string(),
        PrimitiveType::Bytes(_) => bytes_sql_type(dialect).to_string(),
        PrimitiveType::String(_) | PrimitiveType::Duration | PrimitiveType::Null => {
            "TEXT".to_string()
        }
    }
}

fn bool_sql_type(dialect: SqlDialect) -> &'static str {
    match dialect {
        SqlDialect::Postgres => "BOOLEAN",
        SqlDialect::Mysql => "TINYINT(1)",
        SqlDialect::Sqlite => "INTEGER",
    }
}

fn datetime_sql_type(dialect: SqlDialect) -> &'static str {
    match dialect {
        SqlDialect::Postgres => "TIMESTAMPTZ",
        SqlDialect::Mysql => "DATETIME",
        SqlDialect::Sqlite => "TEXT",
    }
}

fn date_sql_type(dialect: SqlDialect) -> &'static str {
    match dialect {
        SqlDialect::Postgres | SqlDialect::Mysql => "DATE",
        SqlDialect::Sqlite => "TEXT",
    }
}

fn time_sql_type(dialect: SqlDialect) -> &'static str {
    match dialect {
        SqlDialect::Postgres | SqlDialect::Mysql => "TIME",
        SqlDialect::Sqlite => "TEXT",
    }
}

fn uuid_sql_type(dialect: SqlDialect) -> &'static str {
    match dialect {
        SqlDialect::Postgres => "UUID",
        SqlDialect::Mysql | SqlDialect::Sqlite => "CHAR(36)",
    }
}

fn json_sql_type(dialect: SqlDialect) -> &'static str {
    match dialect {
        SqlDialect::Postgres => "JSONB",
        SqlDialect::Mysql => "JSON",
        SqlDialect::Sqlite => "TEXT",
    }
}

fn int_sql_type(dialect: SqlDialect) -> &'static str {
    match dialect {
        SqlDialect::Postgres | SqlDialect::Mysql => "BIGINT",
        SqlDialect::Sqlite => "INTEGER",
    }
}

fn float_sql_type(dialect: SqlDialect) -> &'static str {
    match dialect {
        SqlDialect::Postgres | SqlDialect::Mysql => "DOUBLE PRECISION",
        SqlDialect::Sqlite => "REAL",
    }
}

fn bytes_sql_type(dialect: SqlDialect) -> &'static str {
    match dialect {
        SqlDialect::Postgres => "BYTEA",
        SqlDialect::Mysql | SqlDialect::Sqlite => "BLOB",
    }
}

/// Fallback SQL type inference from row values when no [`DdlDocument`] is available.
fn infer_sql_type(col: &str, entity_data: &EntityData, dialect: SqlDialect) -> String {
    let first_value = entity_data
        .rows
        .iter()
        .find_map(|row| row.get(col).filter(|&v| !v.is_null()));

    match first_value {
        Some(value) => value_to_sql_type(value, dialect),
        None => "TEXT".to_string(),
    }
}

fn value_to_sql_type(value: &Value, dialect: SqlDialect) -> String {
    match value {
        Value::Null | Value::String(_) | Value::Duration(_) => "TEXT".to_string(),
        Value::Bool(_) => bool_sql_type(dialect).to_string(),
        Value::Int(_) => int_sql_type(dialect).to_string(),
        Value::Float(_) => float_sql_type(dialect).to_string(),
        Value::Decimal(_) => match dialect {
            SqlDialect::Postgres => "NUMERIC".to_string(),
            SqlDialect::Mysql => "DECIMAL(18, 6)".to_string(),
            SqlDialect::Sqlite => "REAL".to_string(),
        },
        Value::DateTime(_) => datetime_sql_type(dialect).to_string(),
        Value::Date(_) => date_sql_type(dialect).to_string(),
        Value::Time(_) => time_sql_type(dialect).to_string(),
        Value::Uuid(_) => uuid_sql_type(dialect).to_string(),
        Value::Bytes(_) => bytes_sql_type(dialect).to_string(),
        Value::List(_) | Value::Map(_) | Value::Tuple(_) => json_sql_type(dialect).to_string(),
        Value::Ref(_, pk) => value_to_sql_type(pk, dialect),
    }
}

fn write_str(dest: &mut dyn Write, s: &str) -> Result<(), DatjitError> {
    dest.write_all(s.as_bytes())
        .map_err(|e| DatjitError::Output(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use datjit_core::model::{Decorator, Field};
    use datjit_core::ports::generator::EntityData;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    fn sample_dataset() -> GeneratedDataSet {
        let mut dataset = GeneratedDataSet::new();
        let mut entity = EntityData::new(
            "users",
            vec!["id".into(), "name".into(), "email".into(), "age".into()],
        );

        let mut row1 = IndexMap::new();
        row1.insert("id".into(), Value::Int(1));
        row1.insert("name".into(), Value::String("Alice".into()));
        row1.insert("email".into(), Value::String("alice@example.com".into()));
        row1.insert("age".into(), Value::Int(30));
        entity.rows.push(row1);

        let mut row2 = IndexMap::new();
        row2.insert("id".into(), Value::Int(2));
        row2.insert("name".into(), Value::String("Bob's Place".into()));
        row2.insert("email".into(), Value::String("bob@example.com".into()));
        row2.insert("age".into(), Value::Null);
        entity.rows.push(row2);

        dataset.entities.insert("users".into(), entity);
        dataset
    }

    /// Map a schema [`TypeExpr`] to the target SQL column type for `dialect`.
    ///
    /// Resolves [`ReferenceType`] targets recursively through `doc` (supporting both
    /// primary keys and alternate-key columns `->Entity.col`).
    fn sql_type_for(
        ty: &TypeExpr,
        dialect: SqlDialect,
        doc: Option<&DdlDocument>,
        current_entity: Option<&str>,
    ) -> String {
        let mut types = SqlTypes::new(doc);
        let current = current_entity.and_then(|name| types.entity(name));
        types.of(ty, dialect, current, 0)
    }

    #[test]
    fn test_sql_create_table_and_inserts() {
        let dataset = sample_dataset();
        let writer = SqlWriter::new(SqlDialect::Postgres);
        assert_eq!(writer.format(), "sql");
        let mut buf = Vec::new();
        writer.write(&dataset, &mut buf).unwrap();

        let output = String::from_utf8(buf).unwrap();
        assert!(output.contains("CREATE TABLE \"users\""));
        assert!(output.contains("\"id\" BIGINT"));
        assert!(output.contains("\"name\" TEXT"));
        assert!(output.contains("INSERT INTO \"users\""));
        assert!(output.contains("'Alice'"));
        assert!(output.contains("NULL"));
    }

    #[test]
    fn test_sql_escaping_single_quotes() {
        let dataset = sample_dataset();
        let writer = SqlWriter::new(SqlDialect::Postgres);
        let mut buf = Vec::new();
        writer.write(&dataset, &mut buf).unwrap();

        let output = String::from_utf8(buf).unwrap();
        assert!(output.contains("'Bob''s Place'"));
    }

    #[test]
    fn test_sql_identifier_escaping_injection_safe() {
        assert_eq!(
            quote_identifier(r#"users"; DROP TABLE x; --"#, SqlDialect::Postgres),
            r#""users""; DROP TABLE x; --""#
        );
        assert_eq!(
            quote_identifier(r#"users"; DROP TABLE x; --"#, SqlDialect::Sqlite),
            r#""users""; DROP TABLE x; --""#
        );
        assert_eq!(
            quote_identifier("users`; DROP TABLE x; --", SqlDialect::Mysql),
            "`users``; DROP TABLE x; --`"
        );
    }

    #[test]
    fn test_sql_mysql_dialect() {
        let dataset = sample_dataset();
        let writer = SqlWriter::new(SqlDialect::Mysql);
        let mut buf = Vec::new();
        writer.write(&dataset, &mut buf).unwrap();

        let output = String::from_utf8(buf).unwrap();
        assert!(output.contains("CREATE TABLE `users`"));
        assert!(output.contains("`id` BIGINT"));
    }

    #[test]
    fn test_sql_batch_inserts() {
        let mut dataset = GeneratedDataSet::new();
        let mut entity = EntityData::new("items", vec!["id".into()]);
        for i in 0..5 {
            let mut row = IndexMap::new();
            row.insert("id".into(), Value::Int(i));
            entity.rows.push(row);
        }
        dataset.entities.insert("items".into(), entity);

        let writer = SqlWriter::new(SqlDialect::Sqlite).with_batch_size(2);
        let mut buf = Vec::new();
        writer.write(&dataset, &mut buf).unwrap();

        let output = String::from_utf8(buf).unwrap();
        assert_eq!(output.matches("INSERT INTO").count(), 3);
    }

    #[test]
    fn test_schema_driven_sql_types_and_recursive_references() {
        let mut doc = DdlDocument::new("shop");

        let mut user = Entity::new("User");
        user.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid))
                .with_decorators(vec![Decorator::Primary]),
        );
        user.fields.insert(
            "code".into(),
            Field::new("code", TypeExpr::Primitive(PrimitiveType::Int(None))),
        );
        doc.entities.insert("User".into(), user);

        let mut order = Entity::new("Order");
        order.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
                .with_decorators(vec![Decorator::Primary]),
        );
        order.fields.insert(
            "user_id".into(),
            Field::new(
                "user_id",
                TypeExpr::Reference(ReferenceType::BelongsTo {
                    target: "User".into(),
                    target_field: None,
                    optional: false,
                }),
            ),
        );
        order.fields.insert(
            "user_code".into(),
            Field::new(
                "user_code",
                TypeExpr::Reference(ReferenceType::BelongsTo {
                    target: "User".into(),
                    target_field: Some("code".into()),
                    optional: false,
                }),
            ),
        );
        order.fields.insert(
            "parent_id".into(),
            Field::new(
                "parent_id",
                TypeExpr::Reference(ReferenceType::SelfRef {
                    target_field: None,
                    optional: true,
                }),
            ),
        );
        order.fields.insert(
            "total".into(),
            Field::new("total", TypeExpr::Primitive(PrimitiveType::Decimal(10, 2))),
        );
        order.fields.insert(
            "paid".into(),
            Field::new("paid", TypeExpr::Primitive(PrimitiveType::Bool)),
        );
        order.fields.insert(
            "created_at".into(),
            Field::new("created_at", TypeExpr::Primitive(PrimitiveType::DateTime)),
        );
        order.fields.insert(
            "ship_date".into(),
            Field::new("ship_date", TypeExpr::Primitive(PrimitiveType::Date)),
        );
        order.fields.insert(
            "ship_time".into(),
            Field::new("ship_time", TypeExpr::Primitive(PrimitiveType::Time)),
        );
        order.fields.insert(
            "payload".into(),
            Field::new("payload", TypeExpr::Primitive(PrimitiveType::Json)),
        );
        order.fields.insert(
            "extra".into(),
            Field::new("extra", TypeExpr::Primitive(PrimitiveType::Any)),
        );
        order.fields.insert(
            "tags".into(),
            Field::new(
                "tags",
                TypeExpr::Compound(CompoundType::List(Box::new(TypeExpr::Primitive(
                    PrimitiveType::String(None),
                )))),
            ),
        );
        order.fields.insert(
            "weight".into(),
            Field::new("weight", TypeExpr::Primitive(PrimitiveType::Float(None))),
        );
        order.fields.insert(
            "sig".into(),
            Field::new("sig", TypeExpr::Primitive(PrimitiveType::Bytes(None))),
        );
        doc.entities.insert("Order".into(), order);

        let check = |field_name: &str, dialect: SqlDialect| -> String {
            let f = &doc.entities["Order"].fields[field_name];
            sql_type_for(&f.type_expr, dialect, Some(&doc), Some("Order"))
        };

        // Postgres
        assert_eq!(check("user_id", SqlDialect::Postgres), "UUID");
        assert_eq!(check("user_code", SqlDialect::Postgres), "BIGINT");
        assert_eq!(check("parent_id", SqlDialect::Postgres), "BIGINT");
        assert_eq!(check("total", SqlDialect::Postgres), "NUMERIC(10, 2)");
        assert_eq!(check("paid", SqlDialect::Postgres), "BOOLEAN");
        assert_eq!(check("created_at", SqlDialect::Postgres), "TIMESTAMPTZ");
        assert_eq!(check("ship_date", SqlDialect::Postgres), "DATE");
        assert_eq!(check("ship_time", SqlDialect::Postgres), "TIME");
        assert_eq!(check("payload", SqlDialect::Postgres), "JSONB");
        assert_eq!(check("extra", SqlDialect::Postgres), "JSONB");
        assert_eq!(check("tags", SqlDialect::Postgres), "JSONB");
        assert_eq!(check("weight", SqlDialect::Postgres), "DOUBLE PRECISION");
        assert_eq!(check("sig", SqlDialect::Postgres), "BYTEA");

        // MySQL
        assert_eq!(check("user_id", SqlDialect::Mysql), "CHAR(36)");
        assert_eq!(check("user_code", SqlDialect::Mysql), "BIGINT");
        assert_eq!(check("total", SqlDialect::Mysql), "DECIMAL(10, 2)");
        assert_eq!(check("paid", SqlDialect::Mysql), "TINYINT(1)");
        assert_eq!(check("created_at", SqlDialect::Mysql), "DATETIME");
        assert_eq!(check("ship_date", SqlDialect::Mysql), "DATE");
        assert_eq!(check("ship_time", SqlDialect::Mysql), "TIME");
        assert_eq!(check("payload", SqlDialect::Mysql), "JSON");
        assert_eq!(check("extra", SqlDialect::Mysql), "JSON");
        assert_eq!(check("tags", SqlDialect::Mysql), "JSON");
        assert_eq!(check("weight", SqlDialect::Mysql), "DOUBLE PRECISION");
        assert_eq!(check("sig", SqlDialect::Mysql), "BLOB");

        // SQLite
        assert_eq!(check("user_id", SqlDialect::Sqlite), "CHAR(36)");
        assert_eq!(check("user_code", SqlDialect::Sqlite), "INTEGER");
        assert_eq!(check("total", SqlDialect::Sqlite), "REAL");
        assert_eq!(check("paid", SqlDialect::Sqlite), "INTEGER");
        assert_eq!(check("created_at", SqlDialect::Sqlite), "TEXT");
        assert_eq!(check("ship_date", SqlDialect::Sqlite), "TEXT");
        assert_eq!(check("ship_time", SqlDialect::Sqlite), "TEXT");
        assert_eq!(check("payload", SqlDialect::Sqlite), "TEXT");
        assert_eq!(check("extra", SqlDialect::Sqlite), "TEXT");
        assert_eq!(check("tags", SqlDialect::Sqlite), "TEXT");
        assert_eq!(check("weight", SqlDialect::Sqlite), "REAL");
        assert_eq!(check("sig", SqlDialect::Sqlite), "BLOB");
    }

    #[test]
    fn test_sql_jsonb_scalar_and_object_literals_and_dialect_booleans() {
        let mut doc = DdlDocument::new("json_test");
        let mut ent = Entity::new("Event");
        ent.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None))),
        );
        ent.fields.insert(
            "ok".into(),
            Field::new("ok", TypeExpr::Primitive(PrimitiveType::Bool)),
        );
        ent.fields.insert(
            "meta".into(),
            Field::new("meta", TypeExpr::Primitive(PrimitiveType::Json)),
        );
        ent.fields.insert(
            "amount".into(),
            Field::new("amount", TypeExpr::Primitive(PrimitiveType::Decimal(10, 2))),
        );
        doc.entities.insert("Event".into(), ent);

        let mut ds = GeneratedDataSet::new();
        let mut ed = EntityData::new(
            "Event",
            vec!["id".into(), "ok".into(), "meta".into(), "amount".into()],
        );
        for (id, ok, meta) in [
            (1, true, Value::String("v753".into())),
            (2, false, Value::Int(639)),
            (3, true, Value::Bool(false)),
            (
                4,
                false,
                Value::Map(vec![
                    ("note".into(), Value::String("Bob's".into())),
                    (
                        "price".into(),
                        Value::Decimal(Decimal::from_str("19.90").unwrap()),
                    ),
                ]),
            ),
            (5, true, Value::Null),
        ] {
            let mut row = IndexMap::new();
            row.insert("id".into(), Value::Int(id));
            row.insert("ok".into(), Value::Bool(ok));
            row.insert("meta".into(), meta);
            row.insert(
                "amount".into(),
                Value::Decimal(Decimal::from_str("10.50").unwrap()),
            );
            ed.rows.push(row);
        }
        ds.entities.insert("Event".into(), ed);

        // Postgres: TRUE/FALSE and JSONB column literals
        let writer = SqlWriter::default();
        let mut pg_buf = Vec::new();
        writer
            .write_with_options(
                &ds,
                Some(&doc),
                &mut pg_buf,
                &WriteOptions {
                    sql_dialect: Some("postgres".into()),
                    ..WriteOptions::default()
                },
            )
            .unwrap();
        let pg = String::from_utf8(pg_buf).unwrap();
        assert!(pg.contains("\"meta\" JSONB"), "pg:\n{pg}");
        assert!(pg.contains("(1, TRUE, '\"v753\"', 10.50)"), "pg:\n{pg}");
        assert!(pg.contains("(2, FALSE, '639', 10.50)"), "pg:\n{pg}");
        assert!(pg.contains("(3, TRUE, 'false', 10.50)"), "pg:\n{pg}");
        assert!(
            pg.contains(r#"(4, FALSE, '{"note":"Bob''s","price":19.90}', 10.50)"#),
            "pg:\n{pg}"
        );
        assert!(pg.contains("(5, TRUE, NULL, 10.50)"), "pg:\n{pg}");

        // MySQL: 1/0 booleans
        let mut my_buf = Vec::new();
        writer
            .write_with_options(
                &ds,
                Some(&doc),
                &mut my_buf,
                &WriteOptions {
                    sql_dialect: Some("mysql".into()),
                    ..WriteOptions::default()
                },
            )
            .unwrap();
        let my = String::from_utf8(my_buf).unwrap();
        assert!(my.contains("`ok` TINYINT(1)"), "my:\n{my}");
        assert!(my.contains("(1, 1, '\"v753\"', 10.50)"), "my:\n{my}");
        assert!(my.contains("(2, 0, '639', 10.50)"), "my:\n{my}");

        // SQLite: 1/0 booleans
        let mut sq_buf = Vec::new();
        writer
            .write_with_options(
                &ds,
                Some(&doc),
                &mut sq_buf,
                &WriteOptions {
                    sql_dialect: Some("sqlite".into()),
                    ..WriteOptions::default()
                },
            )
            .unwrap();
        let sq = String::from_utf8(sq_buf).unwrap();
        assert!(sq.contains("\"ok\" INTEGER"), "sq:\n{sq}");
        assert!(sq.contains("(1, 1, '\"v753\"', 10.50)"), "sq:\n{sq}");
        assert!(sq.contains("(2, 0, '639', 10.50)"), "sq:\n{sq}");
    }

    #[test]
    fn test_sql_create_indexes_across_dialects_and_modes() {
        let mut doc = DdlDocument::new("idx_test");
        let mut ent = Entity::new("User");
        ent.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid))
                .with_decorators(vec![Decorator::Primary]),
        );
        ent.fields.insert(
            "email".into(),
            Field::new("email", TypeExpr::Primitive(PrimitiveType::String(None))),
        );
        ent.fields.insert(
            "status".into(),
            Field::new("status", TypeExpr::Primitive(PrimitiveType::String(None))),
        );
        ent.indexes.push(Index {
            name: "idx_user_email".into(),
            fields: vec!["email".into()],
            unique: true,
            where_clause: Some("status = 'active'".into()),
            method: Some("btree".into()),
            source: IndexSource::Manual,
        });
        ent.indexes.push(Index {
            name: "idx_user_status_inferred".into(),
            fields: vec!["status".into()],
            unique: false,
            where_clause: None,
            method: None,
            source: IndexSource::Inferred,
        });
        doc.entities.insert("User".into(), ent);

        let mut ds = GeneratedDataSet::new();
        ds.entities.insert(
            "User".into(),
            EntityData::new("User", vec!["id".into(), "email".into(), "status".into()]),
        );

        let writer = SqlWriter::default();

        // Postgres Manual: includes manual only, keeps USING and WHERE
        let mut buf = Vec::new();
        writer
            .write_with_options(
                &ds,
                Some(&doc),
                &mut buf,
                &WriteOptions {
                    sql_dialect: Some("postgres".into()),
                    sql_indexes: SqlIndexMode::Manual,
                    ..WriteOptions::default()
                },
            )
            .unwrap();
        let pg_manual = String::from_utf8(buf).unwrap();
        assert!(
            pg_manual.contains(
                "CREATE UNIQUE INDEX \"idx_user_email\" ON \"User\" USING btree (\"email\") WHERE status = 'active';"
            ),
            "pg_manual:\n{pg_manual}"
        );
        assert!(!pg_manual.contains("idx_user_status_inferred"));

        // Postgres Auto: includes both manual + inferred
        let mut buf = Vec::new();
        writer
            .write_with_options(
                &ds,
                Some(&doc),
                &mut buf,
                &WriteOptions {
                    sql_dialect: Some("postgres".into()),
                    sql_indexes: SqlIndexMode::Auto,
                    ..WriteOptions::default()
                },
            )
            .unwrap();
        let pg_auto = String::from_utf8(buf).unwrap();
        assert!(pg_auto.contains("idx_user_email"));
        assert!(
            pg_auto.contains("CREATE INDEX \"idx_user_status_inferred\" ON \"User\" (\"status\");"),
            "pg_auto:\n{pg_auto}"
        );

        // None: omits all indexes
        let mut buf = Vec::new();
        writer
            .write_with_options(
                &ds,
                Some(&doc),
                &mut buf,
                &WriteOptions {
                    sql_dialect: Some("postgres".into()),
                    sql_indexes: SqlIndexMode::None,
                    ..WriteOptions::default()
                },
            )
            .unwrap();
        let pg_none = String::from_utf8(buf).unwrap();
        assert!(!pg_none.contains("CREATE UNIQUE INDEX"));
        assert!(!pg_none.contains("CREATE INDEX"));

        // MySQL: USING precedes ON. Without WHERE a UNIQUE index would cover rows the schema
        // excludes, so it is emitted as a plain index with a note.
        let mut buf = Vec::new();
        writer
            .write_with_options(
                &ds,
                Some(&doc),
                &mut buf,
                &WriteOptions {
                    sql_dialect: Some("mysql".into()),
                    sql_indexes: SqlIndexMode::Manual,
                    ..WriteOptions::default()
                },
            )
            .unwrap();
        let my = String::from_utf8(buf).unwrap();
        assert!(
            my.contains("CREATE INDEX `idx_user_email` USING btree ON `User` (`email`);"),
            "my:\n{my}"
        );
        assert!(!my.contains("WHERE"));
        assert!(
            my.contains("-- datjit: index `idx_user_email`"),
            "my:\n{my}"
        );

        // SQLite: USING omitted, WHERE kept!
        let mut buf = Vec::new();
        writer
            .write_with_options(
                &ds,
                Some(&doc),
                &mut buf,
                &WriteOptions {
                    sql_dialect: Some("sqlite".into()),
                    sql_indexes: SqlIndexMode::Manual,
                    ..WriteOptions::default()
                },
            )
            .unwrap();
        let sq = String::from_utf8(buf).unwrap();
        assert!(
            sq.contains(
                "CREATE UNIQUE INDEX \"idx_user_email\" ON \"User\" (\"email\") WHERE status = 'active';"
            ),
            "sq:\n{sq}"
        );
        assert!(!sq.contains("USING"));
    }

    #[test]
    fn test_clamp_ident_limits_uniqueness_and_utf8_safety() {
        let short = "idx_short";
        assert_eq!(clamp_ident(short, SqlDialect::Postgres), short);

        let exact_63 = "a".repeat(63);
        assert_eq!(clamp_ident(&exact_63, SqlDialect::Postgres), exact_63);

        let exact_64 = "a".repeat(64);
        assert_eq!(clamp_ident(&exact_64, SqlDialect::Mysql), exact_64);
        assert_eq!(clamp_ident(&exact_64, SqlDialect::Sqlite), exact_64);
        let clamped_pg = clamp_ident(&exact_64, SqlDialect::Postgres);
        assert_eq!(clamped_pg.len(), 63);
        assert_eq!(clamped_pg.as_bytes()[54], b'_');

        // Distinct long names with identical prefix stay distinct.
        let long_a = format!("idx_{}_alpha", "x".repeat(60));
        let long_b = format!("idx_{}_beta", "x".repeat(60));
        let ca = clamp_ident(&long_a, SqlDialect::Postgres);
        let cb = clamp_ident(&long_b, SqlDialect::Postgres);
        assert!(ca.len() <= 63);
        assert!(cb.len() <= 63);
        assert_ne!(ca, cb);

        // Multi-byte UTF-8 boundary safety (3-byte CJK / 2-byte accented chars straddling cut point).
        let utf8_name = format!("idx_{}_end", "é".repeat(35)); // 4 + 70 + 4 = 78 bytes
        let clamped_utf8 = clamp_ident(&utf8_name, SqlDialect::Postgres);
        assert!(clamped_utf8.len() <= 63);
        assert!(std::str::from_utf8(clamped_utf8.as_bytes()).is_ok());
        assert!(clamped_utf8.ends_with(&format!("_{:08x}", fnv1a_32(utf8_name.as_bytes()))));
    }

    #[test]
    fn test_sql_dialect_from_str_variants_and_aliases() {
        assert_eq!(
            "postgres".parse::<SqlDialect>().unwrap(),
            SqlDialect::Postgres
        );
        assert_eq!("pg".parse::<SqlDialect>().unwrap(), SqlDialect::Postgres);
        assert_eq!(
            "postgresql".parse::<SqlDialect>().unwrap(),
            SqlDialect::Postgres
        );
        assert_eq!("mysql".parse::<SqlDialect>().unwrap(), SqlDialect::Mysql);
        assert_eq!("sqlite".parse::<SqlDialect>().unwrap(), SqlDialect::Sqlite);
    }

    #[test]
    fn test_sql_dialect_from_str_case_insensitive() {
        assert_eq!(
            "POSTGRES".parse::<SqlDialect>().unwrap(),
            SqlDialect::Postgres
        );
        assert_eq!("PG".parse::<SqlDialect>().unwrap(), SqlDialect::Postgres);
        assert_eq!(
            "PostgreSQL".parse::<SqlDialect>().unwrap(),
            SqlDialect::Postgres
        );
        assert_eq!("MySQL".parse::<SqlDialect>().unwrap(), SqlDialect::Mysql);
        assert_eq!("SQLite".parse::<SqlDialect>().unwrap(), SqlDialect::Sqlite);
    }

    #[test]
    fn test_reference_to_an_entity_without_primary_key_has_the_type_of_its_key_field() {
        let ty = TypeExpr::Primitive(PrimitiveType::Int(None));
        let mut target = Entity::new("T");
        target.fields.insert("k".into(), Field::new("k", ty));
        let doc = document(vec![target]);
        let reference = TypeExpr::Reference(ReferenceType::BelongsTo {
            target: "T".into(),
            target_field: None,
            optional: false,
        });
        let sql_type = sql_type_for(&reference, SqlDialect::Postgres, Some(&doc), None);
        assert_eq!(sql_type, int_sql_type(SqlDialect::Postgres));
    }

    #[test]
    fn test_sql_cyclic_refs_union_geo_point_polymorphic_and_named_types() {
        use datjit_core::model::TypeDef;
        use datjit_core::types::SemanticType;

        let mut doc = DdlDocument::new("edge_sql");

        let mut addr_td = TypeDef {
            name: "Address".into(),
            fields: IndexMap::new(),
        };
        addr_td.fields.insert(
            "city".into(),
            Field::new("city", TypeExpr::Primitive(PrimitiveType::String(None))),
        );
        doc.types.insert("Address".into(), addr_td);

        // Self-referential PK cycle: SelfCycle.id -> self
        let mut self_cycle = Entity::new("SelfCycle");
        self_cycle.fields.insert(
            "id".into(),
            Field::new(
                "id",
                TypeExpr::Reference(ReferenceType::SelfRef {
                    target_field: None,
                    optional: false,
                }),
            )
            .with_decorators(vec![Decorator::Primary]),
        );
        doc.entities.insert("SelfCycle".into(), self_cycle);

        // Mutually cyclic PKs: CycleA.id -> CycleB, CycleB.id -> CycleA
        let mut cycle_a = Entity::new("CycleA");
        cycle_a.fields.insert(
            "id".into(),
            Field::new(
                "id",
                TypeExpr::Reference(ReferenceType::BelongsTo {
                    target: "CycleB".into(),
                    target_field: None,
                    optional: false,
                }),
            )
            .with_decorators(vec![Decorator::Primary]),
        );
        doc.entities.insert("CycleA".into(), cycle_a);

        let mut cycle_b = Entity::new("CycleB");
        cycle_b.fields.insert(
            "id".into(),
            Field::new(
                "id",
                TypeExpr::Reference(ReferenceType::BelongsTo {
                    target: "CycleA".into(),
                    target_field: None,
                    optional: false,
                }),
            )
            .with_decorators(vec![Decorator::Primary]),
        );
        doc.entities.insert("CycleB".into(), cycle_b);

        // Polymorphic targets: Post (Uuid PK) and Photo (Uuid PK) vs Note (Int PK)
        let mut post = Entity::new("Post");
        post.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid))
                .with_decorators(vec![Decorator::Primary]),
        );
        doc.entities.insert("Post".into(), post);

        let mut photo = Entity::new("Photo");
        photo.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid))
                .with_decorators(vec![Decorator::Primary]),
        );
        doc.entities.insert("Photo".into(), photo);

        let mut note = Entity::new("Note");
        note.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Int(None)))
                .with_decorators(vec![Decorator::Primary]),
        );
        doc.entities.insert("Note".into(), note);

        // Cyclic references terminate cleanly as TEXT
        assert_eq!(
            sql_type_for(
                &doc.entities["SelfCycle"].fields["id"].type_expr,
                SqlDialect::Postgres,
                Some(&doc),
                Some("SelfCycle")
            ),
            "TEXT"
        );
        assert_eq!(
            sql_type_for(
                &doc.entities["CycleA"].fields["id"].type_expr,
                SqlDialect::Postgres,
                Some(&doc),
                Some("CycleA")
            ),
            "TEXT"
        );

        // Polymorphic same-PK-type resolves to UUID; mixed PK types resolve to TEXT
        let same_poly = TypeExpr::Reference(ReferenceType::Polymorphic {
            targets: vec!["Post".into(), "Photo".into()],
        });
        assert_eq!(
            sql_type_for(&same_poly, SqlDialect::Postgres, Some(&doc), None),
            "UUID"
        );
        let mixed_poly = TypeExpr::Reference(ReferenceType::Polymorphic {
            targets: vec!["Post".into(), "Note".into()],
        });
        assert_eq!(
            sql_type_for(&mixed_poly, SqlDialect::Postgres, Some(&doc), None),
            "TEXT"
        );

        // Named compound type -> JSONB; named enum -> TEXT
        let named_compound = TypeExpr::Named("Address".into());
        assert_eq!(
            sql_type_for(&named_compound, SqlDialect::Postgres, Some(&doc), None),
            "JSONB"
        );
        let named_enum = TypeExpr::Named("Status".into());
        assert_eq!(
            sql_type_for(&named_enum, SqlDialect::Postgres, Some(&doc), None),
            "TEXT"
        );

        // Union([Json, Null]) and geo.point are JSON columns and emit valid JSONB literals
        let union_json = TypeExpr::Compound(CompoundType::Union(vec![
            TypeExpr::Primitive(PrimitiveType::Json),
            TypeExpr::Primitive(PrimitiveType::Null),
        ]));
        assert_eq!(
            sql_type_for(&union_json, SqlDialect::Postgres, Some(&doc), None),
            "JSONB"
        );

        let union_mixed = TypeExpr::Compound(CompoundType::Union(vec![
            TypeExpr::Primitive(PrimitiveType::Json),
            TypeExpr::Primitive(PrimitiveType::String(None)),
        ]));
        assert_eq!(
            sql_type_for(&union_mixed, SqlDialect::Postgres, Some(&doc), None),
            "TEXT"
        );

        let geo_pt = TypeExpr::Semantic(SemanticType::new("geo", "point"));
        assert_eq!(
            sql_type_for(&geo_pt, SqlDialect::Postgres, Some(&doc), None),
            "JSONB"
        );

        let mut item = Entity::new("Item");
        item.fields
            .insert("meta".into(), Field::new("meta", union_json));
        item.fields.insert("loc".into(), Field::new("loc", geo_pt));
        doc.entities.insert("Item".into(), item);

        let mut ds = GeneratedDataSet::new();
        let mut ed = EntityData::new("Item", vec!["meta".into(), "loc".into()]);
        let mut row = IndexMap::new();
        row.insert("meta".into(), Value::String("scalar".into()));
        row.insert(
            "loc".into(),
            Value::Tuple(vec![Value::Float(40.7), Value::Float(-74.0)]),
        );
        ed.rows.push(row);
        ds.entities.insert("Item".into(), ed);

        let mut buf = Vec::new();
        SqlWriter::new(SqlDialect::Postgres)
            .write_with_options(&ds, Some(&doc), &mut buf, &WriteOptions::default())
            .unwrap();
        let sql = String::from_utf8(buf).unwrap();
        assert!(sql.contains("\"meta\" JSONB"), "sql:\n{sql}");
        assert!(sql.contains("\"loc\" JSONB"), "sql:\n{sql}");
        assert!(
            sql.contains("('\"scalar\"', '[40.7,-74.0]')"),
            "sql:\n{sql}"
        );
    }

    #[test]
    fn test_sql_dialect_from_str_invalid() {
        for invalid in ["", "oracle", "mssql", "postgres "] {
            let err = invalid.parse::<SqlDialect>().unwrap_err();
            assert!(
                matches!(err, DatjitError::Output(ref msg) if msg.contains("unsupported SQL dialect")),
                "unexpected error for {invalid:?}: {err:?}"
            );
        }
    }

    #[test]
    fn test_belongs_to_self_resolves_pk_sql_type() {
        let mut doc = DdlDocument::new("tree");
        let mut node = Entity::new("Node");
        node.fields.insert(
            "id".into(),
            Field::new("id", TypeExpr::Primitive(PrimitiveType::Uuid))
                .with_decorators(vec![Decorator::Primary]),
        );
        node.fields.insert(
            "parent_id".into(),
            Field::new(
                "parent_id",
                TypeExpr::Reference(ReferenceType::BelongsTo {
                    target: "self".into(),
                    target_field: None,
                    optional: true,
                }),
            ),
        );
        doc.entities.insert("Node".into(), node);

        let mut ds = GeneratedDataSet::new();
        let ed = EntityData::new("Node", vec!["id".into(), "parent_id".into()]);
        ds.entities.insert("Node".into(), ed);

        let mut buf = Vec::new();
        SqlWriter::new(SqlDialect::Postgres)
            .write_with_options(&ds, Some(&doc), &mut buf, &WriteOptions::default())
            .unwrap();
        let sql = String::from_utf8(buf).unwrap();
        assert!(
            sql.contains("\"parent_id\" UUID"),
            "expected BelongsTo(self) to resolve to UUID, got:\n{sql}"
        );
    }

    fn field(name: &str, ty: TypeExpr, decorators: Vec<Decorator>) -> (String, Field) {
        (
            name.to_string(),
            Field::new(name, ty).with_decorators(decorators),
        )
    }

    fn text() -> TypeExpr {
        TypeExpr::Primitive(PrimitiveType::String(None))
    }

    fn entity(name: &str, fields: Vec<(String, Field)>) -> Entity {
        let mut ent = Entity::new(name);
        ent.fields = fields.into_iter().collect();
        ent
    }

    fn index(name: &str, fields: &[&str], unique: bool) -> Index {
        Index {
            name: name.into(),
            fields: fields.iter().map(|f| f.to_string()).collect(),
            unique,
            where_clause: None,
            method: None,
            source: IndexSource::Manual,
        }
    }

    fn document(entities: Vec<Entity>) -> DdlDocument {
        let mut doc = DdlDocument::new("t");
        doc.entities = entities.into_iter().map(|e| (e.name.clone(), e)).collect();
        doc
    }

    /// One row per inner `Vec`, holding the entity's non-internal fields in order.
    fn dataset(doc: &DdlDocument, rows: Vec<(&str, Vec<Vec<Value>>)>) -> GeneratedDataSet {
        let mut ds = GeneratedDataSet::new();
        for (name, rows) in rows {
            let columns: Vec<String> = doc.entities[name]
                .fields
                .values()
                .filter(|f| !f.is_internal())
                .map(|f| f.name.clone())
                .collect();
            let mut data = EntityData::new(name, columns.clone());
            data.rows = rows
                .into_iter()
                .map(|values| columns.iter().cloned().zip(values).collect())
                .collect();
            ds.entities.insert(name.into(), data);
        }
        ds
    }

    fn try_render(
        dialect: SqlDialect,
        doc: &DdlDocument,
        ds: &GeneratedDataSet,
    ) -> Result<String, DatjitError> {
        let mut buf = Vec::new();
        SqlWriter::new(dialect).write_with_options(
            ds,
            Some(doc),
            &mut buf,
            &WriteOptions::default(),
        )?;
        Ok(String::from_utf8(buf).unwrap())
    }

    fn render(dialect: SqlDialect, doc: &DdlDocument, ds: &GeneratedDataSet) -> String {
        try_render(dialect, doc, ds).unwrap()
    }

    /// Decode a MySQL string literal the way its lexer does; `None` if it does not end at
    /// the last quote.
    fn mysql_decode(literal: &str) -> Option<String> {
        let inner = literal.strip_prefix('\'')?.strip_suffix('\'')?;
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => match chars.next()? {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    '0' => out.push('\0'),
                    other => out.push(other),
                },
                '\'' if chars.next() != Some('\'') => return None,
                other => out.push(other),
            }
        }
        Some(out)
    }

    #[test]
    fn test_mysql_literals_escape_backslashes() {
        for raw in [
            r"C:\temp",
            r"it\'s, (SELECT 1)) -- ",
            r"ends\",
            r"\\",
            "Robert'); DROP TABLE x;--",
        ] {
            let literal = escape_sql_string(raw, SqlDialect::Mysql);
            assert_eq!(mysql_decode(&literal).as_deref(), Some(raw), "{literal}");
            for dialect in [SqlDialect::Postgres, SqlDialect::Sqlite] {
                assert_eq!(
                    escape_sql_string(raw, dialect),
                    format!("'{}'", raw.replace('\'', "''"))
                );
            }
        }

        let list = Value::List(vec![
            Value::String("embedded \"double\" quotes".into()),
            Value::String("line\nbreak".into()),
        ]);
        let decoded = mysql_decode(&json_sql_literal(&list, SqlDialect::Mysql)).unwrap();
        assert_eq!(decoded, render_value_json_text(&list));
    }

    #[test]
    fn test_mysql_key_columns_have_bounded_types() {
        let mut ent = entity(
            "A",
            vec![
                field("id", text(), vec![Decorator::Primary]),
                field("code", text(), vec![Decorator::Len(1, 40)]),
                field("name", text(), vec![]),
                field(
                    "raw",
                    TypeExpr::Primitive(PrimitiveType::Bytes(Some(8))),
                    vec![],
                ),
                field("body", text(), vec![]),
                field("meta", TypeExpr::Primitive(PrimitiveType::Json), vec![]),
                field("plain", text(), vec![]),
            ],
        );
        ent.indexes = vec![
            index("by_code", &["code"], true),
            index("by_wide", &["name", "id"], false),
            index("by_raw", &["raw"], false),
            index("by_body", &["body"], true),
            index("by_meta", &["meta"], false),
        ];
        let doc = document(vec![ent]);
        let s = |v: &str| Value::String(v.into());
        let row = vec![
            s("a"),
            s("c"),
            s(&"n".repeat(300)),
            Value::Bytes(vec![1; 8]),
            s(&"b".repeat(4096)),
            Value::Map(vec![]),
            s("p"),
        ];
        let ds = dataset(&doc, vec![("A", vec![row])]);

        let my = render(SqlDialect::Mysql, &doc, &ds);
        for expected in [
            "`id` VARCHAR(255) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin NOT NULL,\n",
            "`code` VARCHAR(40) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin,\n",
            "`name` VARCHAR(300) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin,\n",
            "`raw` VARBINARY(8),\n",
            "`body` TEXT,\n",
            "`plain` TEXT,\n",
            "PRIMARY KEY (`id`)\n",
            "CREATE UNIQUE INDEX `by_code` ON `A` (`code`);",
            "-- datjit: index `by_body` is not UNIQUE",
            "CREATE INDEX `by_body` ON `A` (`body`(768));",
            "-- datjit: index `by_meta` omitted",
        ] {
            assert!(my.contains(expected), "missing {expected:?} in:\n{my}");
        }
        assert!(!my.contains("CREATE INDEX `by_meta`"), "{my}");

        // The other dialects index TEXT directly.
        let pg = render(SqlDialect::Postgres, &doc, &ds);
        assert!(pg.contains("\"id\" TEXT NOT NULL"), "{pg}");
        assert!(pg.contains("CREATE UNIQUE INDEX \"by_body\""), "{pg}");
        assert!(!pg.contains("VARCHAR"), "{pg}");
    }

    #[test]
    fn test_mysql_composite_keys_share_the_key_limit() {
        let names = ["a", "b", "c", "d", "e"];
        let mut ent = entity(
            "A",
            names.iter().map(|n| field(n, text(), vec![])).collect(),
        );
        ent.indexes = vec![index("wide", &names, false)];
        let doc = document(vec![ent]);
        let my = render(SqlDialect::Mysql, &doc, &dataset(&doc, vec![("A", vec![])]));
        // 5 * 153 * 4 = 3060 bytes, within 3072.
        assert_eq!(my.matches("VARCHAR(153)").count(), 5, "{my}");
    }

    #[test]
    fn test_mysql_unsupported_index_method_is_dropped_with_a_note() {
        let mut ent = entity("A", vec![field("n", text(), vec![])]);
        let mut idx = index("by_n", &["n"], false);
        idx.method = Some("gin".into());
        ent.indexes = vec![idx];
        let doc = document(vec![ent]);
        let ds = dataset(&doc, vec![("A", vec![])]);
        let my = render(SqlDialect::Mysql, &doc, &ds);
        assert!(my.contains("CREATE INDEX `by_n` ON `A` (`n`);"), "{my}");
        assert!(
            my.contains("-- datjit: index `by_n`: MySQL has no \"gin\""),
            "{my}"
        );
        assert!(render(SqlDialect::Postgres, &doc, &ds).contains("USING gin"));
    }

    #[test]
    fn test_index_names_are_unique_across_tables() {
        let make = |name: &str| {
            let mut ent = entity(name, vec![field("code", text(), vec![])]);
            ent.indexes = vec![index("by_code", &["code"], false)];
            ent
        };
        let mut c = make("C");
        c.indexes[0].name = "only_c".into();
        let doc = document(vec![make("A"), make("B"), c]);
        let ds = dataset(&doc, vec![("A", vec![]), ("B", vec![]), ("C", vec![])]);
        for dialect in [SqlDialect::Postgres, SqlDialect::Sqlite] {
            let sql = render(dialect, &doc, &ds);
            for expected in ["\"A_by_code\" ON", "\"B_by_code\" ON", "\"only_c\" ON"] {
                assert!(sql.contains(expected), "missing {expected} in:\n{sql}");
            }
        }
        // MySQL scopes index names to the table.
        let my = render(SqlDialect::Mysql, &doc, &ds);
        assert_eq!(my.matches("INDEX `by_code`").count(), 2, "{my}");

        // Writing one entity gives the names of the full output.
        let mut buf = Vec::new();
        let opts = WriteOptions {
            entity_filter: Some("B".into()),
            ..WriteOptions::default()
        };
        SqlWriter::default()
            .write_with_options(&ds, Some(&doc), &mut buf, &opts)
            .unwrap();
        assert!(String::from_utf8(buf).unwrap().contains("\"B_by_code\""));
    }

    #[test]
    fn test_reference_to_json_key_emits_json_literals() {
        let doc = document(vec![
            entity(
                "B",
                vec![field(
                    "id",
                    TypeExpr::Primitive(PrimitiveType::Any),
                    vec![Decorator::Primary],
                )],
            ),
            entity(
                "C",
                vec![field(
                    "b",
                    TypeExpr::Reference(ReferenceType::BelongsTo {
                        target: "B".into(),
                        target_field: None,
                        optional: false,
                    }),
                    vec![],
                )],
            ),
        ]);
        let refer = |v: Value| vec![Value::Ref("B".into(), Box::new(v))];
        let ds = dataset(
            &doc,
            vec![(
                "C",
                vec![refer(Value::Bool(false)), refer(Value::String("v".into()))],
            )],
        );
        let pg = render(SqlDialect::Postgres, &doc, &ds);
        assert!(pg.contains("\"b\" JSONB"), "{pg}");
        assert!(pg.contains("('false'),\n  ('\"v\"');"), "{pg}");
    }

    #[test]
    fn test_render_text_columns_are_text_and_mysql_datetimes_drop_the_zone() {
        let render_text = || {
            vec![Decorator::Render {
                mode: "text".into(),
            }]
        };
        let datetime = || TypeExpr::Primitive(PrimitiveType::DateTime);
        let doc = document(vec![entity(
            "A",
            vec![
                field(
                    "ok",
                    TypeExpr::Primitive(PrimitiveType::Bool),
                    render_text(),
                ),
                field("shown", datetime(), render_text()),
                field("at", datetime(), vec![]),
            ],
        )]);
        let stamp = "2021-04-19T08:52:39Z";
        let ds = dataset(
            &doc,
            vec![(
                "A",
                vec![vec![
                    Value::String("false".into()),
                    Value::String(stamp.into()),
                    Value::DateTime(stamp.into()),
                ]],
            )],
        );
        let my = render(SqlDialect::Mysql, &doc, &ds);
        assert!(
            my.contains("`ok` TEXT,\n  `shown` TEXT,\n  `at` DATETIME\n"),
            "{my}"
        );
        assert!(
            my.contains("('false', '2021-04-19T08:52:39Z', '2021-04-19T08:52:39')"),
            "{my}"
        );
        let pg = render(SqlDialect::Postgres, &doc, &ds);
        assert_eq!(pg.matches(stamp).count(), 2, "{pg}");
    }

    #[test]
    fn test_unwritable_tables_and_colliding_names() {
        let int = || TypeExpr::Primitive(PrimitiveType::Int(None));

        let doc = document(vec![entity(
            "A",
            vec![field(
                "id",
                int(),
                vec![Decorator::Primary, Decorator::Internal],
            )],
        )]);
        let ds = dataset(&doc, vec![("A", vec![vec![], vec![]])]);
        assert_eq!(
            render(SqlDialect::Sqlite, &doc, &ds),
            "-- datjit: table \"A\" omitted: it has no output columns\n"
        );

        let doc = document(vec![entity(
            "A",
            vec![field("id", int(), vec![]), field("Id", int(), vec![])],
        )]);
        let ds = dataset(&doc, vec![("A", vec![])]);
        for dialect in [SqlDialect::Sqlite, SqlDialect::Mysql] {
            let err = try_render(dialect, &doc, &ds).unwrap_err().to_string();
            assert!(err.contains("\"id\" and \"Id\" collide"), "{err}");
        }
        assert!(render(SqlDialect::Postgres, &doc, &ds).contains("\"Id\" BIGINT"));

        let prefix = "x".repeat(63);
        let (a, b) = (format!("{prefix}a"), format!("{prefix}b"));
        let doc = document(vec![entity(
            "A",
            vec![field(&a, int(), vec![]), field(&b, int(), vec![])],
        )]);
        let ds = dataset(&doc, vec![("A", vec![vec![Value::Int(1), Value::Int(2)]])]);
        let pg = render(SqlDialect::Postgres, &doc, &ds);
        for name in [&a, &b] {
            let short = clamp_ident(name, SqlDialect::Postgres);
            assert_eq!(pg.matches(&format!("\"{short}\"")).count(), 3, "{pg}");
        }
        assert!(render(SqlDialect::Sqlite, &doc, &ds).contains(&format!("\"{a}\"")));
    }

    #[test]
    fn test_builder_settings_apply_through_write_with_options() {
        let ds = sample_dataset();
        let run = |opts: &WriteOptions| {
            let mut buf = Vec::new();
            SqlWriter::new(SqlDialect::Sqlite)
                .with_batch_size(1)
                .with_create_tables(false)
                .write_with_options(&ds, None, &mut buf, opts)
                .unwrap();
            String::from_utf8(buf).unwrap()
        };
        let built = run(&WriteOptions::default());
        assert!(!built.contains("CREATE TABLE"), "{built}");
        assert_eq!(built.matches("INSERT INTO").count(), 2, "{built}");

        let overridden = run(&WriteOptions {
            sql_batch_size: 2,
            ..WriteOptions::default()
        });
        assert_eq!(overridden.matches("INSERT INTO").count(), 1);
    }

    #[test]
    fn test_reverse_collections_are_not_columns() {
        let mut posts = field(
            "posts",
            TypeExpr::Reference(ReferenceType::HasMany {
                target: "Post".into(),
                target_field: None,
            }),
            vec![],
        );
        posts.1.inverse_field = Some("user".into());
        let doc = document(vec![entity(
            "User",
            vec![field("id", text(), vec![]), posts],
        )]);
        let row = vec![
            Value::String("u1".into()),
            Value::List(vec![Value::String("p1".into())]),
        ];
        let ds = dataset(&doc, vec![("User", vec![row])]);
        for dialect in [SqlDialect::Postgres, SqlDialect::Mysql, SqlDialect::Sqlite] {
            let sql = render(dialect, &doc, &ds);
            assert!(sql.contains("'u1'"), "{sql}");
            assert!(!sql.contains("posts") && !sql.contains("p1"), "{sql}");
        }

        let mut json = Vec::new();
        crate::JsonWriter::default()
            .write_with_options(&ds, Some(&doc), &mut json, &WriteOptions::default())
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(json["User"][0]["posts"], serde_json::json!(["p1"]));
    }
}
