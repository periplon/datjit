use std::collections::HashSet;
use std::fmt;
use std::io::Write;

use datjit_core::error::DatjitError;
use datjit_core::model::{DdlDocument, Entity, Index, IndexSource};
use datjit_core::ports::generator::{EntityData, GeneratedDataSet};
use datjit_core::ports::{OutputWriter, SqlIndexMode, WriteOptions};
use datjit_core::types::{CompoundType, PrimitiveType, ReferenceType, TypeExpr};
use datjit_core::value::Value;
use indexmap::IndexMap;

use crate::encode::{
    hex_encode, render_value_json_text, resolve_entity_order, resolve_field_order,
};

/// Maximum depth when recursively resolving SQL types across entity references.
const MAX_REF_TYPE_DEPTH: usize = 8;

/// SQL dialect for output generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
        let batch_size = if opts.sql_batch_size == 0 {
            self.batch_size.max(1)
        } else {
            opts.sql_batch_size
        };
        let cfg = SqlEmitConfig {
            dialect,
            batch_size,
            create_tables: opts.sql_create_tables,
            sql_indexes: opts.sql_indexes,
        };

        let order = resolve_entity_order(data, doc, opts.entity_filter.as_deref())?;
        for (idx, entity_name) in order.iter().enumerate() {
            if idx > 0 {
                dest.write_all(b"\n")
                    .map_err(|e| DatjitError::Output(e.to_string()))?;
            }
            if let Some(entity_data) = data.entities.get(*entity_name) {
                let entity_schema = doc.and_then(|d| d.entities.get(*entity_name));
                let columns = resolve_field_order(entity_data, doc, entity_name);
                write_entity_sql(
                    entity_name,
                    entity_data,
                    entity_schema,
                    doc,
                    &columns,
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

fn write_entity_sql(
    entity_name: &str,
    entity_data: &EntityData,
    entity_schema: Option<&Entity>,
    doc: Option<&DdlDocument>,
    columns: &[&str],
    cfg: &SqlEmitConfig,
    dest: &mut dyn Write,
) -> Result<(), DatjitError> {
    let table_name = quote_identifier(entity_name, cfg.dialect);

    if cfg.create_tables {
        let spec = CreateTableSpec {
            table_name: &table_name,
            entity_name,
            entity_data,
            entity_schema,
            doc,
            columns,
            dialect: cfg.dialect,
        };
        write_create_table(&spec, dest)?;
    }

    if let Some(ent) = entity_schema {
        write_indexes(ent, entity_name, cfg.dialect, cfg.sql_indexes, dest)?;
    }

    if entity_data.rows.is_empty() {
        return Ok(());
    }

    let json_cols: HashSet<&str> = match entity_schema {
        Some(ent) => columns
            .iter()
            .copied()
            .filter(|col| {
                ent.fields
                    .get(*col)
                    .is_some_and(|f| is_json_column(&f.type_expr, doc))
            })
            .collect(),
        None => HashSet::new(),
    };

    for chunk in entity_data.rows.chunks(cfg.batch_size) {
        write_insert_batch(&table_name, columns, chunk, &json_cols, cfg.dialect, dest)?;
    }

    Ok(())
}

struct CreateTableSpec<'a> {
    table_name: &'a str,
    entity_name: &'a str,
    entity_data: &'a EntityData,
    entity_schema: Option<&'a Entity>,
    doc: Option<&'a DdlDocument>,
    columns: &'a [&'a str],
    dialect: SqlDialect,
}

fn write_create_table(spec: &CreateTableSpec<'_>, dest: &mut dyn Write) -> Result<(), DatjitError> {
    write_str(dest, &format!("CREATE TABLE {} (\n", spec.table_name))?;

    for (i, &col) in spec.columns.iter().enumerate() {
        let sql_type = match spec.entity_schema.and_then(|ent| ent.fields.get(col)) {
            Some(field) => sql_type_for(
                &field.type_expr,
                spec.dialect,
                spec.doc,
                Some(spec.entity_name),
            ),
            None => infer_sql_type(col, spec.entity_data, spec.dialect),
        };
        let col_name = quote_identifier(col, spec.dialect);
        let separator = if i + 1 < spec.columns.len() { "," } else { "" };
        write_str(dest, &format!("  {col_name} {sql_type}{separator}\n"))?;
    }

    write_str(dest, ");\n")?;
    Ok(())
}

/// Emit `CREATE [UNIQUE ]INDEX` statements for `entity` according to `mode` and `dialect`.
fn write_indexes(
    entity: &Entity,
    table_name: &str,
    dialect: SqlDialect,
    mode: SqlIndexMode,
    dest: &mut dyn Write,
) -> Result<(), DatjitError> {
    if mode == SqlIndexMode::None {
        return Ok(());
    }

    let table_q = quote_identifier(table_name, dialect);
    for idx in &entity.indexes {
        if mode == SqlIndexMode::Manual && idx.source != IndexSource::Manual {
            continue;
        }
        if idx.fields.is_empty() {
            continue;
        }
        let stmt = format_create_index(idx, &table_q, dialect);
        write_str(dest, &stmt)?;
    }
    Ok(())
}

fn format_create_index(idx: &Index, table_q: &str, dialect: SqlDialect) -> String {
    let clamped = clamp_ident(&idx.name, dialect);
    let name_q = quote_identifier(&clamped, dialect);
    let cols: Vec<String> = idx
        .fields
        .iter()
        .map(|f| quote_identifier(f, dialect))
        .collect();
    let col_list = cols.join(", ");
    let unique = if idx.unique { "UNIQUE " } else { "" };
    let method = idx
        .method
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty());
    let where_clause = idx
        .where_clause
        .as_deref()
        .map(str::trim)
        .filter(|w| !w.is_empty());

    let mut stmt = String::new();
    stmt.push_str("CREATE ");
    stmt.push_str(unique);
    stmt.push_str("INDEX ");
    stmt.push_str(&name_q);

    match dialect {
        SqlDialect::Mysql => {
            // MySQL: USING precedes ON; partial WHERE clauses are unsupported and omitted.
            if let Some(m) = method {
                stmt.push_str(" USING ");
                stmt.push_str(m);
            }
            stmt.push_str(&format!(" ON {table_q} ({col_list})"));
        }
        SqlDialect::Postgres => {
            stmt.push_str(&format!(" ON {table_q}"));
            if let Some(m) = method {
                stmt.push_str(" USING ");
                stmt.push_str(m);
            }
            stmt.push_str(&format!(" ({col_list})"));
            if let Some(w) = where_clause {
                stmt.push_str(" WHERE ");
                stmt.push_str(w);
            }
        }
        SqlDialect::Sqlite => {
            // SQLite: USING index method is unsupported and omitted; partial WHERE is kept.
            stmt.push_str(&format!(" ON {table_q} ({col_list})"));
            if let Some(w) = where_clause {
                stmt.push_str(" WHERE ");
                stmt.push_str(w);
            }
        }
    }
    stmt.push_str(";\n");
    stmt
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
    table_name: &str,
    columns: &[&str],
    rows: &[IndexMap<String, Value>],
    json_cols: &HashSet<&str>,
    dialect: SqlDialect,
    dest: &mut dyn Write,
) -> Result<(), DatjitError> {
    let col_names: Vec<String> = columns
        .iter()
        .map(|c| quote_identifier(c, dialect))
        .collect();
    let col_list = col_names.join(", ");

    write_str(
        dest,
        &format!("INSERT INTO {table_name} ({col_list}) VALUES\n"),
    )?;

    for (row_idx, row) in rows.iter().enumerate() {
        let values: Vec<String> = columns
            .iter()
            .map(|&col| match row.get(col) {
                None => "NULL".to_string(),
                Some(v) if json_cols.contains(col) => json_sql_literal(v),
                Some(v) => value_to_sql(v, dialect),
            })
            .collect();

        let separator = if row_idx + 1 < rows.len() { "," } else { ";" };
        write_str(dest, &format!("  ({}){separator}\n", values.join(", ")))?;
    }

    Ok(())
}

/// Report whether a column's declared [`TypeExpr`] maps to a JSON/JSONB column,
/// requiring all non-null literals (including scalar leaves) to be valid JSON text.
pub fn is_json_column(ty: &TypeExpr, doc: Option<&DdlDocument>) -> bool {
    match ty {
        TypeExpr::Compound(CompoundType::Nullable(inner)) => is_json_column(inner, doc),
        TypeExpr::Primitive(PrimitiveType::Json | PrimitiveType::Any) => true,
        TypeExpr::Compound(
            CompoundType::List(_) | CompoundType::Map(_, _) | CompoundType::Tuple(_),
        ) => true,
        TypeExpr::Compound(CompoundType::Union(members)) => {
            let non_null: Vec<&TypeExpr> = members
                .iter()
                .filter(|m| !matches!(m, TypeExpr::Primitive(PrimitiveType::Null)))
                .collect();
            !non_null.is_empty() && non_null.iter().all(|m| is_json_column(m, doc))
        }
        TypeExpr::Semantic(st) if st.full_name() == "geo.point" => true,
        TypeExpr::Named(name) => doc.is_some_and(|d| d.types.contains_key(name)),
        TypeExpr::Reference(ReferenceType::HasMany { .. } | ReferenceType::ManyToMany { .. }) => {
            true
        }
        _ => false,
    }
}

/// Format a value destined for a JSON/JSONB SQL column.
///
/// `Null` stays SQL `NULL`; any other value (including scalar leaves like strings,
/// ints, or bools) is rendered as valid compact JSON inside a single-quoted SQL literal.
pub fn json_sql_literal(value: &Value) -> String {
    match value.unwrap_ref() {
        Value::Null => "NULL".to_string(),
        other => escape_sql_string(&render_value_json_text(other)),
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
                n.to_string()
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
        | Value::Uuid(s) => escape_sql_string(s),
        Value::Bytes(b) => {
            let hex = hex_encode(b);
            match dialect {
                SqlDialect::Postgres => format!("'\\x{hex}'"),
                SqlDialect::Mysql | SqlDialect::Sqlite => format!("X'{hex}'"),
            }
        }
        Value::List(_) | Value::Map(_) | Value::Tuple(_) => {
            escape_sql_string(&render_value_json_text(value))
        }
        Value::Ref(_entity, pk) => value_to_sql(pk, dialect),
    }
}

fn escape_sql_string(s: &str) -> String {
    let escaped = s.replace('\'', "''");
    format!("'{escaped}'")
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

/// Map a schema [`TypeExpr`] to the target SQL column type for `dialect`.
///
/// Resolves [`ReferenceType`] targets recursively through `doc` (supporting both
/// primary keys and alternate-key columns `->Entity.col`).
pub fn sql_type_for(
    ty: &TypeExpr,
    dialect: SqlDialect,
    doc: Option<&DdlDocument>,
    current_entity: Option<&str>,
) -> String {
    sql_type_for_inner(ty, dialect, doc, current_entity, 0)
}

fn sql_type_for_inner(
    ty: &TypeExpr,
    dialect: SqlDialect,
    doc: Option<&DdlDocument>,
    current_entity: Option<&str>,
    depth: usize,
) -> String {
    if depth >= MAX_REF_TYPE_DEPTH {
        return "TEXT".to_string();
    }

    match ty {
        TypeExpr::Compound(CompoundType::Nullable(inner)) => {
            sql_type_for_inner(inner, dialect, doc, current_entity, depth + 1)
        }
        TypeExpr::Primitive(prim) => primitive_sql_type(prim, dialect),
        TypeExpr::Compound(
            CompoundType::List(_) | CompoundType::Map(_, _) | CompoundType::Tuple(_),
        ) => json_sql_type(dialect).to_string(),
        TypeExpr::Compound(CompoundType::Union(members)) => {
            let mut resolved: Option<String> = None;
            for member in members {
                if matches!(member, TypeExpr::Primitive(PrimitiveType::Null)) {
                    continue;
                }
                let t = sql_type_for_inner(member, dialect, doc, current_entity, depth + 1);
                match &resolved {
                    None => resolved = Some(t),
                    Some(prev) if prev == &t => {}
                    Some(_) => return "TEXT".to_string(),
                }
            }
            resolved.unwrap_or_else(|| "TEXT".to_string())
        }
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
            if doc.is_some_and(|d| d.types.contains_key(name)) {
                json_sql_type(dialect).to_string()
            } else {
                "TEXT".to_string()
            }
        }
        TypeExpr::Reference(ref_ty) => {
            resolve_reference_sql_type(ref_ty, dialect, doc, current_entity, depth)
        }
    }
}

fn resolve_reference_sql_type(
    ref_ty: &ReferenceType,
    dialect: SqlDialect,
    doc: Option<&DdlDocument>,
    current_entity: Option<&str>,
    depth: usize,
) -> String {
    match ref_ty {
        ReferenceType::BelongsTo {
            target,
            target_field,
            ..
        } => {
            let resolved_target = if target == "self" {
                current_entity
            } else {
                Some(target.as_str())
            };
            if let (Some(d), Some(target_name)) = (doc, resolved_target) {
                if let Some(target_ent) = d.entities.get(target_name) {
                    let col = match target_field.as_deref() {
                        Some(name) => target_ent.fields.get(name),
                        None => target_ent.primary_key(),
                    };
                    if let Some(field) = col {
                        return sql_type_for_inner(
                            &field.type_expr,
                            dialect,
                            Some(d),
                            Some(target_name),
                            depth + 1,
                        );
                    }
                }
            }
            "TEXT".to_string()
        }
        ReferenceType::SelfRef { target_field, .. } => {
            if let (Some(d), Some(ent_name)) = (doc, current_entity) {
                if let Some(ent) = d.entities.get(ent_name) {
                    let col = match target_field.as_deref() {
                        Some(name) => ent.fields.get(name),
                        None => ent.primary_key(),
                    };
                    if let Some(field) = col {
                        return sql_type_for_inner(
                            &field.type_expr,
                            dialect,
                            Some(d),
                            Some(ent_name),
                            depth + 1,
                        );
                    }
                }
            }
            "TEXT".to_string()
        }
        ReferenceType::HasMany { .. } | ReferenceType::ManyToMany { .. } => {
            json_sql_type(dialect).to_string()
        }
        ReferenceType::Polymorphic { targets } => {
            if let Some(d) = doc {
                let mut resolved: Option<String> = None;
                for target in targets {
                    let t = if let Some(ent) = d.entities.get(target) {
                        if let Some(pk) = ent.primary_key() {
                            sql_type_for_inner(
                                &pk.type_expr,
                                dialect,
                                Some(d),
                                Some(target),
                                depth + 1,
                            )
                        } else {
                            "TEXT".to_string()
                        }
                    } else {
                        "TEXT".to_string()
                    };
                    match &resolved {
                        None => resolved = Some(t),
                        Some(prev) if prev == &t => {}
                        Some(_) => return "TEXT".to_string(),
                    }
                }
                if let Some(t) = resolved {
                    return t;
                }
            }
            "TEXT".to_string()
        }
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

        // MySQL: USING precedes ON, WHERE omitted!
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
            my.contains("CREATE UNIQUE INDEX `idx_user_email` USING btree ON `User` (`email`);"),
            "my:\n{my}"
        );
        assert!(!my.contains("WHERE"));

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
        assert!(is_json_column(&named_compound, Some(&doc)));
        let named_enum = TypeExpr::Named("Status".into());
        assert_eq!(
            sql_type_for(&named_enum, SqlDialect::Postgres, Some(&doc), None),
            "TEXT"
        );
        assert!(!is_json_column(&named_enum, Some(&doc)));

        // Union([Json, Null]) and geo.point are JSON columns and emit valid JSONB literals
        let union_json = TypeExpr::Compound(CompoundType::Union(vec![
            TypeExpr::Primitive(PrimitiveType::Json),
            TypeExpr::Primitive(PrimitiveType::Null),
        ]));
        assert_eq!(
            sql_type_for(&union_json, SqlDialect::Postgres, Some(&doc), None),
            "JSONB"
        );
        assert!(is_json_column(&union_json, Some(&doc)));

        let union_mixed = TypeExpr::Compound(CompoundType::Union(vec![
            TypeExpr::Primitive(PrimitiveType::Json),
            TypeExpr::Primitive(PrimitiveType::String(None)),
        ]));
        assert!(!is_json_column(&union_mixed, Some(&doc)));

        let geo_pt = TypeExpr::Semantic(SemanticType::new("geo", "point"));
        assert_eq!(
            sql_type_for(&geo_pt, SqlDialect::Postgres, Some(&doc), None),
            "JSONB"
        );
        assert!(is_json_column(&geo_pt, Some(&doc)));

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
}
