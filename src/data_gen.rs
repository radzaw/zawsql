//! What the test data generator needs to know about a table: its columns and unique keys, a sample of the key values
//! each foreign key can point at (so generated rows reference existing parents), and the current maximum of integer key
//! columns without AUTO_INCREMENT (so generated keys continue after it). The rows themselves are generated in the UI
//! and inserted with ordinary INSERT statements.

use crate::db::{Conn, q, qq};
use crate::error::{Error, Result};
use crate::table_meta::{self, ColumnMeta, ForeignKeyMeta, IndexMeta};
use indexmap::IndexMap;
use serde::Serialize;

/// Distinct parent keys read per foreign key; generated rows pick from these.
const MAX_SAMPLE: usize = 5000;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Info {
    columns: Vec<ColumnMeta>,
    indexes: Vec<IndexMeta>,
    foreign_keys: Vec<ForeignKeyMeta>,
    samples: Vec<Sample>,
    maxima: IndexMap<String, Option<String>>,
    estimated_rows: Option<i64>,
}

/// Key values a foreign key can point at.
#[derive(Serialize)]
struct Sample {
    name: String,
    rows: Vec<Vec<Option<String>>>,
    kinds: Vec<&'static str>,
    error: Option<String>,
}

pub async fn info(c: &mut Conn, db: &str, table: &str) -> Result<Info> {
    let m = table_meta::load(c, None, db, table).await?;
    if m.is_view {
        return Err(Error::api("Test data can only be generated for tables, not views."));
    }
    let foreign_keys = table_meta::load_foreign_keys(c, None, db, table).await?;

    let mut samples = vec![];
    for fk in &foreign_keys {
        let cols: Vec<String> = fk.ref_columns.iter().map(|c| q(c)).collect();
        let sql = format!(
            "SELECT DISTINCT {} FROM {} WHERE {} IS NOT NULL LIMIT {MAX_SAMPLE}",
            cols.join(", "),
            qq(&fk.ref_db, &fk.ref_table),
            cols.join(" IS NOT NULL AND ")
        );
        let name = fk.name.clone();
        samples.push(match c.query(None, &sql, &[]).await {
            Ok(rs) => Sample { name, kinds: rs.columns.iter().map(|c| c.kind).collect(), rows: rs.rows, error: None },
            // No SELECT privilege on the parent, say: those columns get no values, and the dialog says why.
            Err(Error::Db { message, .. }) => Sample { name, rows: vec![], kinds: vec![], error: Some(message) },
            Err(e) => return Err(e),
        });
    }

    // Integer key columns filled by the generator rather than AUTO_INCREMENT continue after the current maximum.
    let unique = m.indexes.iter().filter(|i| matches!(i.kind.as_str(), "PRIMARY" | "UNIQUE"));
    let key_columns: Vec<&String> = unique.flat_map(|i| &i.columns).filter_map(|c| c.name.as_ref()).collect();
    let mut maxima = IndexMap::new();
    for col in m.columns.iter().filter(|c| key_columns.contains(&&c.name) && !c.is_auto_increment && is_integer(&c.type_name)) {
        let max = c.scalar(None, &format!("SELECT MAX({}) FROM {}", q(&col.name), qq(db, table)), &[]).await?;
        maxima.insert(col.name.clone(), max);
    }

    Ok(Info { columns: m.columns, indexes: m.indexes, foreign_keys, samples, maxima, estimated_rows: m.estimated_rows })
}

fn is_integer(type_name: &str) -> bool {
    let t = type_name.to_lowercase();
    ["int", "bigint", "smallint", "mediumint", "tinyint"].iter().any(|i| t.starts_with(i))
}
