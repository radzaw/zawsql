//! A table's columns, indexes, foreign keys and partitions, read from the server.

use crate::db::{Conn, qq};
use crate::error::{Error, Result};
use crate::sqllog::SqlLog;
use crate::util::contains_ignore_case;
use regex::Regex;
use serde::Serialize;
use std::sync::LazyLock;

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnMeta {
    pub name: String,
    /// The full type ("int(10) unsigned").
    #[serde(rename = "type")]
    pub type_name: String,
    pub collation: Option<String>,
    pub nullable: bool,
    pub key: Option<String>,
    pub default: Option<String>,
    pub extra: Option<String>,
    pub comment: Option<String>,
    pub is_generated: bool,
    pub is_auto_increment: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexColumn {
    pub name: Option<String>,
    pub sub_part: Option<String>,
    pub expression: Option<String>,
    pub desc: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct IndexMeta {
    pub name: String,
    /// "PRIMARY", "UNIQUE", "KEY", "FULLTEXT" or "SPATIAL".
    #[serde(rename = "type")]
    pub kind: String,
    pub columns: Vec<IndexColumn>,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForeignKeyMeta {
    pub name: String,
    pub columns: Vec<String>,
    pub ref_db: String,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
    pub on_update: Option<String>,
    pub on_delete: Option<String>,
}

/// A foreign key of another table pointing at the one asked about: `columns` in `db`.`table` reference `ref_columns` here.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferencingKeyMeta {
    pub name: String,
    pub db: String,
    pub table: String,
    pub columns: Vec<String>,
    pub ref_columns: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PartitionMeta {
    pub name: String,
    /// VALUES LESS THAN / VALUES IN content as reported by information_schema (null for HASH/KEY).
    pub description: Option<String>,
    pub comment: Option<String>,
    pub rows: Option<i64>,
    pub size: Option<i64>,
    pub subpartitions: u32,
    /// Subpartition names in order (empty when not subpartitioned); the server names them "<partition>sp<n>" unless
    /// told otherwise.
    pub sub_names: Vec<String>,
    /// Each subpartition's comment; one without its own comment reports the partition's.
    pub sub_comments: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PartitioningMeta {
    pub method: String,
    pub expression: String,
    pub sub_method: Option<String>,
    pub sub_expression: Option<String>,
    pub partitions: Vec<PartitionMeta>,
}

#[derive(Debug, Clone, Default)]
pub struct TableMeta {
    pub columns: Vec<ColumnMeta>,
    pub indexes: Vec<IndexMeta>,
    /// Columns identifying a row for UPDATE/DELETE: primary key, else a NOT NULL unique key.
    pub key_columns: Vec<String>,
    /// "primary", "unique" or "none".
    pub key_source: &'static str,
    pub is_view: bool,
    pub estimated_rows: Option<i64>,
}

pub async fn load(c: &mut Conn, log: Option<&SqlLog>, db: &str, table: &str) -> Result<TableMeta> {
    let found = c
        .rows(
            log,
            "SELECT TABLE_TYPE AS t, TABLE_ROWS AS r FROM information_schema.TABLES WHERE TABLE_SCHEMA = @p0 AND TABLE_NAME = @p1",
            &[db.into(), table.into()],
        )
        .await?;
    let t = found.first().ok_or_else(|| Error::api(format!("Table {db}.{table} was not found.")))?;
    let mut info =
        TableMeta { is_view: contains_ignore_case(&t.str("t"), "view"), estimated_rows: t.num("r"), key_source: "none", ..Default::default() };

    static GENERATED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(VIRTUAL|STORED|PERSISTENT)\b").unwrap());
    for r in c.rows(log, &format!("SHOW FULL COLUMNS FROM {}", qq(db, table)), &[]).await? {
        let extra = r.opt("Extra");
        info.columns.push(ColumnMeta {
            name: r.str("Field"),
            type_name: r.str("Type"),
            collation: r.opt("Collation"),
            nullable: r.get("Null") == Some("YES"),
            key: r.opt("Key"),
            default: r.opt("Default"),
            comment: r.opt("Comment"),
            is_generated: extra.as_deref().is_some_and(|e| GENERATED.is_match(e)),
            is_auto_increment: extra.as_deref().is_some_and(|e| contains_ignore_case(e, "auto_increment")),
            extra,
        });
    }

    if !info.is_view {
        info.indexes = load_indexes(c, log, db, table).await?;
        let not_null = |name: &str| info.columns.iter().any(|c| c.name == name && !c.nullable);
        let identifies =
            |i: &&IndexMeta| i.kind == "UNIQUE" && i.columns.iter().all(|c| c.sub_part.is_none() && c.name.as_deref().is_some_and(not_null));
        let key = info.indexes.iter().find(|i| i.kind == "PRIMARY").or_else(|| info.indexes.iter().find(identifies));
        if let Some(key) = key
            && let Some(names) = key.columns.iter().map(|c| c.name.clone()).collect::<Option<Vec<_>>>()
        {
            info.key_columns = names;
            info.key_source = if key.kind == "PRIMARY" { "primary" } else { "unique" };
        }
    }
    Ok(info)
}

pub async fn load_indexes(c: &mut Conn, log: Option<&SqlLog>, db: &str, table: &str) -> Result<Vec<IndexMeta>> {
    let mut list: Vec<IndexMeta> = vec![];
    for r in c.rows(log, &format!("SHOW INDEX FROM {}", qq(db, table)), &[]).await? {
        let name = r.str("Key_name");
        let column = IndexColumn {
            name: r.opt("Column_name"),
            sub_part: r.opt("Sub_part"),
            expression: r.opt("Expression"),
            desc: r.get("Collation") == Some("D"),
        };
        if let Some(i) = list.iter_mut().find(|i| i.name == name) {
            i.columns.push(column);
            continue;
        }
        let index_type = r.str("Index_type");
        let kind = match index_type.as_str() {
            _ if name == "PRIMARY" => "PRIMARY",
            "FULLTEXT" | "SPATIAL" => &index_type,
            _ if r.get("Non_unique") == Some("0") => "UNIQUE",
            _ => "KEY",
        };
        list.push(IndexMeta { kind: kind.to_string(), name, columns: vec![column], comment: r.opt("Index_comment") });
    }
    Ok(list)
}

pub async fn load_foreign_keys(c: &mut Conn, log: Option<&SqlLog>, db: &str, table: &str) -> Result<Vec<ForeignKeyMeta>> {
    let sql = "\
SELECT k.CONSTRAINT_NAME AS name, k.COLUMN_NAME AS col, k.REFERENCED_TABLE_SCHEMA AS refDb,
       k.REFERENCED_TABLE_NAME AS refTable, k.REFERENCED_COLUMN_NAME AS refCol,
       r.UPDATE_RULE AS onUpdate, r.DELETE_RULE AS onDelete
FROM information_schema.KEY_COLUMN_USAGE k
JOIN information_schema.REFERENTIAL_CONSTRAINTS r
  ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME AND r.TABLE_NAME = k.TABLE_NAME
WHERE k.TABLE_SCHEMA = @p0 AND k.TABLE_NAME = @p1 AND k.REFERENCED_TABLE_NAME IS NOT NULL
ORDER BY k.CONSTRAINT_NAME, k.ORDINAL_POSITION";
    let mut list: Vec<ForeignKeyMeta> = vec![];
    for r in c.rows(log, sql, &[db.into(), table.into()]).await? {
        let name = r.str("name");
        let i = list.iter().position(|f| f.name == name).unwrap_or_else(|| {
            list.push(ForeignKeyMeta {
                name,
                columns: vec![],
                ref_db: r.opt("refDb").unwrap_or_else(|| db.to_string()),
                ref_table: r.str("refTable"),
                ref_columns: vec![],
                on_update: r.opt("onUpdate"),
                on_delete: r.opt("onDelete"),
            });
            list.len() - 1
        });
        list[i].columns.push(r.str("col"));
        list[i].ref_columns.push(r.str("refCol"));
    }
    Ok(list)
}

/// Foreign keys of other tables (in any database, and this table itself) that point at this table.
pub async fn load_referencing_keys(c: &mut Conn, log: Option<&SqlLog>, db: &str, table: &str) -> Result<Vec<ReferencingKeyMeta>> {
    let sql = "\
SELECT CONSTRAINT_NAME AS name, TABLE_SCHEMA AS db, TABLE_NAME AS tbl, COLUMN_NAME AS col, REFERENCED_COLUMN_NAME AS refCol
FROM information_schema.KEY_COLUMN_USAGE
WHERE REFERENCED_TABLE_SCHEMA = @p0 AND REFERENCED_TABLE_NAME = @p1
ORDER BY TABLE_SCHEMA, TABLE_NAME, CONSTRAINT_NAME, ORDINAL_POSITION";
    let mut list: Vec<ReferencingKeyMeta> = vec![];
    for r in c.rows(log, sql, &[db.into(), table.into()]).await? {
        let (name, from_db, from_table) = (r.str("name"), r.opt("db").unwrap_or_else(|| db.to_string()), r.str("tbl"));
        let i = list.iter().position(|f| f.name == name && f.db == from_db && f.table == from_table).unwrap_or_else(|| {
            list.push(ReferencingKeyMeta { name, db: from_db, table: from_table, columns: vec![], ref_columns: vec![] });
            list.len() - 1
        });
        list[i].columns.push(r.str("col"));
        list[i].ref_columns.push(r.str("refCol"));
    }
    Ok(list)
}

/// Partitioning of a table, or `None` when it isn't partitioned.
pub async fn load_partitions(c: &mut Conn, log: Option<&SqlLog>, db: &str, table: &str) -> Result<Option<PartitioningMeta>> {
    let sql = "\
SELECT PARTITION_NAME AS name, SUBPARTITION_NAME AS sub, PARTITION_METHOD AS method, SUBPARTITION_METHOD AS subMethod,
       PARTITION_EXPRESSION AS expr, SUBPARTITION_EXPRESSION AS subExpr, PARTITION_DESCRIPTION AS descr,
       TABLE_ROWS AS `rows`, DATA_LENGTH + INDEX_LENGTH AS size, PARTITION_COMMENT AS comment
FROM information_schema.PARTITIONS
WHERE TABLE_SCHEMA = @p0 AND TABLE_NAME = @p1 AND PARTITION_NAME IS NOT NULL
ORDER BY PARTITION_ORDINAL_POSITION, SUBPARTITION_ORDINAL_POSITION";
    let rows = c.rows(log, sql, &[db.into(), table.into()]).await?;
    let Some(first) = rows.first() else { return Ok(None) };
    let mut partitions: Vec<PartitionMeta> = vec![];
    for r in &rows {
        let name = r.str("name");
        if partitions.last().is_none_or(|p| p.name != name) {
            partitions.push(PartitionMeta { name, description: r.opt("descr"), comment: r.opt("comment"), ..Default::default() });
        }
        let p = partitions.last_mut().expect("one was just added");
        if let Some(n) = r.num::<i64>("rows") {
            p.rows = Some(p.rows.unwrap_or(0) + n);
        }
        if let Some(n) = r.num::<i64>("size") {
            p.size = Some(p.size.unwrap_or(0) + n);
        }
        if let Some(sub) = r.opt("sub") {
            p.subpartitions += 1;
            p.sub_names.push(sub);
            p.sub_comments.push(r.str("comment"));
        }
    }
    Ok(Some(PartitioningMeta {
        method: first.str("method"),
        expression: first.str("expr"),
        sub_method: first.opt("subMethod"),
        sub_expression: first.opt("subExpr"),
        partitions,
    }))
}

/// The CREATE statement of a TABLE, VIEW, PROCEDURE, FUNCTION, TRIGGER or EVENT (the type in any case); `None` when
/// the server doesn't show it (missing privileges).
pub async fn show_create(c: &mut Conn, log: Option<&SqlLog>, db: &str, object_type: &str, name: &str) -> Result<Option<String>> {
    let object_type = object_type.to_uppercase();
    if !["TABLE", "VIEW", "PROCEDURE", "FUNCTION", "TRIGGER", "EVENT"].contains(&object_type.as_str()) {
        return Err(Error::api(format!("Invalid object type: {object_type}")));
    }
    let rows = c.rows(log, &format!("SHOW CREATE {object_type} {}", qq(db, name)), &[]).await?;
    let Some(row) = rows.into_iter().next() else { return Ok(None) };
    let is_code = |k: &str| k.to_lowercase().starts_with("create ") || k == "SQL Original Statement";
    Ok(row.0.into_iter().find(|(k, _)| is_code(k)).and_then(|(_, v)| v))
}
