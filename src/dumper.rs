//! Writes a database (or some of its tables) as an SQL script, similar to mysqldump.

use crate::db::{Conn, RowSink, q, qq};
use crate::error::{Error, Result};
use crate::table_meta;
use crate::util;
use crate::values::{ColumnInfo, quote};
use regex::Regex;
use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

/// An INSERT statement ends after this many rows or bytes.
const BATCH_ROWS: usize = 5000;
const BATCH_BYTES: usize = 1_000_000;

#[derive(Debug, Clone, Copy)]
pub struct DumpOptions {
    pub structure: bool,
    pub data: bool,
    pub drop_objects: bool,
    pub create_database: bool,
}

pub struct SqlDumper<'a, W> {
    pub c: &'a mut Conn,
    pub w: &'a mut W,
    pub options: DumpOptions,
    /// What `c` is bound to: cancelled when the script can't be written any more, to end the running query.
    pub stop: CancellationToken,
}

const HEADER: &str = "\
/*!40101 SET @OLD_CHARACTER_SET_CLIENT=@@CHARACTER_SET_CLIENT */;
/*!40101 SET NAMES utf8mb4 */;
/*!40103 SET @OLD_TIME_ZONE=@@TIME_ZONE */;
/*!40103 SET TIME_ZONE='+00:00' */;
/*!40014 SET @OLD_FOREIGN_KEY_CHECKS=@@FOREIGN_KEY_CHECKS, FOREIGN_KEY_CHECKS=0 */;
/*!40101 SET @OLD_SQL_MODE=@@SQL_MODE, SQL_MODE='NO_AUTO_VALUE_ON_ZERO' */;

";

const FOOTER: &str = "\
/*!40103 SET TIME_ZONE=IFNULL(@OLD_TIME_ZONE, 'SYSTEM') */;
/*!40101 SET SQL_MODE=IFNULL(@OLD_SQL_MODE, '') */;
/*!40014 SET FOREIGN_KEY_CHECKS=IFNULL(@OLD_FOREIGN_KEY_CHECKS, 1) */;
/*!40101 SET CHARACTER_SET_CLIENT=@OLD_CHARACTER_SET_CLIENT */;
";

impl<W: AsyncWrite + Unpin + Send> SqlDumper<'_, W> {
    /// Dumps the database, or only the tables and views named in `only`.
    pub async fn run(&mut self, db: &str, only: Option<&HashSet<String>>) -> Result<()> {
        // With the dumped database as default, SHOW CREATE VIEW leaves same-database names unqualified, so the script
        // can be imported into a database with a different name.
        self.c.use_db(db).await?;
        // Dump TIMESTAMPs in UTC; the script sets the same zone before inserting.
        self.c.exec(None, "SET SESSION TIME_ZONE = '+00:00'", &[]).await?;
        let rule = "-- --------------------------------------------------------";
        let head = format!(
            "{rule}\n-- ZawSQL SQL dump\n-- Server version: {}\n-- Database:       {}\n-- Date:           {}\n{rule}\n\n{HEADER}",
            line(self.c.server_version()),
            line(db),
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
        );
        self.put(&head).await?;
        if self.options.create_database {
            self.create_database(db).await?;
        }

        let sql = "SELECT TABLE_NAME AS name, TABLE_TYPE AS type FROM information_schema.TABLES WHERE TABLE_SCHEMA = @p0 ORDER BY TABLE_NAME";
        let objects = self.c.rows(None, sql, &[db.into()]).await?;
        let selected = objects.iter().map(|o| (o.str("name"), o.str("type"))).filter(|(name, _)| only.is_none_or(|o| o.contains(name)));
        let (views, tables): (Vec<_>, Vec<_>) = selected.partition(|(_, kind)| kind.contains("VIEW"));

        for (t, _) in tables {
            if self.options.structure {
                self.put(&format!("-- Structure of table {}\n", line(&q(&t)))).await?;
                if self.options.drop_objects {
                    self.put(&format!("DROP TABLE IF EXISTS {};\n", q(&t))).await?;
                }
                let code = table_meta::show_create(self.c, None, db, "TABLE", &t).await?.unwrap_or_default();
                self.put(&format!("{code};\n\n")).await?;
            }
            if self.options.data {
                self.table_data(db, &t).await?;
            }
        }
        if self.options.structure {
            let mut code = BTreeMap::new();
            for (v, _) in views {
                let create = table_meta::show_create(self.c, None, db, "VIEW", &v).await?.unwrap_or_default();
                code.insert(v, create);
            }
            for v in dependency_order(&code) {
                self.put(&format!("-- Structure of view {}\n", line(&q(v)))).await?;
                if self.options.drop_objects {
                    self.put(&format!("DROP VIEW IF EXISTS {};\n", q(v))).await?;
                }
                self.put(&format!("{};\n\n", code[v])).await?;
            }
            if only.is_none() {
                self.programs(db).await?;
            }
        }
        self.put(FOOTER).await?;
        Ok(self.w.flush().await?)
    }

    async fn put(&mut self, text: &str) -> Result<()> {
        Ok(self.w.write_all(text.as_bytes()).await?)
    }

    async fn create_database(&mut self, db: &str) -> Result<()> {
        static CREATE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?i)^CREATE DATABASE\s+(/\*!32312 IF NOT EXISTS\*/\s*)?").expect("a valid pattern"));
        let name = q(db);
        let rows = self.c.rows(None, &format!("SHOW CREATE DATABASE {name}"), &[]).await?;
        let code = rows.first().and_then(|r| r.opt("Create Database")).unwrap_or_else(|| format!("CREATE DATABASE {name}"));
        let code = CREATE.replace(&code, "CREATE DATABASE IF NOT EXISTS ");
        self.put(&format!("{code};\nUSE {name};\n\n")).await
    }

    /// Procedures, functions, triggers and events. Those that can't be read are named in a comment instead.
    async fn programs(&mut self, db: &str) -> Result<()> {
        let mut programs = vec![];
        for (kind, sql) in [
            (
                "PROCEDURE",
                "SELECT ROUTINE_NAME FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = @p0 AND ROUTINE_TYPE = 'PROCEDURE' ORDER BY ROUTINE_NAME",
            ),
            (
                "FUNCTION",
                "SELECT ROUTINE_NAME FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = @p0 AND ROUTINE_TYPE = 'FUNCTION' ORDER BY ROUTINE_NAME",
            ),
            ("TRIGGER", "SELECT TRIGGER_NAME FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = @p0 ORDER BY TRIGGER_NAME"),
            ("EVENT", "SELECT EVENT_NAME FROM information_schema.EVENTS WHERE EVENT_SCHEMA = @p0 ORDER BY EVENT_NAME"),
        ] {
            match self.c.column(None, sql, &[db.into()]).await {
                Ok(names) => programs.extend(names.into_iter().map(|n| (kind, n))),
                Err(Error::Db { message, .. }) => self.put(&format!("-- Skipped {}s: {}\n", kind.to_lowercase(), line(&message))).await?,
                Err(e) => return Err(e),
            }
        }
        if programs.is_empty() {
            return Ok(());
        }
        self.put("DELIMITER ;;\n\n").await?;
        for (kind, name) in programs {
            let quoted = q(&name);
            let title = format!("{} {}", kind.to_lowercase(), line(&quoted));
            match table_meta::show_create(self.c, None, db, kind, &name).await {
                Ok(Some(code)) => {
                    let drop = if self.options.drop_objects { format!("DROP {kind} IF EXISTS {quoted};;\n") } else { String::new() };
                    self.put(&format!("-- {title}\n{drop}{code};;\n\n")).await?;
                }
                Ok(None) => {}
                Err(Error::Db { message, .. }) => self.put(&format!("-- Skipped {title}: {}\n\n", line(&message))).await?,
                Err(e) => return Err(e),
            }
        }
        self.put("DELIMITER ;\n\n").await
    }

    async fn table_data(&mut self, db: &str, table: &str) -> Result<()> {
        let meta = table_meta::load(self.c, None, db, table).await?;
        let columns: Vec<String> = meta.columns.iter().filter(|c| !c.is_generated).map(|c| q(&c.name)).collect();
        if columns.is_empty() {
            return Ok(());
        }
        let columns = columns.join(", ");
        let mut sink = TableData {
            w: self.w,
            stop: &self.stop,
            failed: None,
            title: format!("-- Data of table {}\n", line(&q(table))),
            head: format!("INSERT INTO {} ({columns}) VALUES\n\t", q(table)),
            columns: vec![],
            sql: String::new(),
            batch: 0,
            total: 0,
        };
        let limit = self.c.timeout.take(); // a large table can take long
        let read = self.c.stream(None, &format!("SELECT {columns} FROM {}", qq(db, table)), &mut sink).await;
        self.c.timeout = limit;
        if let Some(e) = sink.failed {
            return Err(e);
        }
        read?;
        sink.end_batch().await?;
        let total = sink.total;
        self.put(&format!("-- {total} rows\n\n")).await
    }
}

/// Writes a table's rows as INSERT statements.
struct TableData<'a, W> {
    w: &'a mut W,
    stop: &'a CancellationToken,
    /// Why the script can't be written any more (the download was stopped, the disk is full). `stop` then makes the
    /// connection end the query; rows arriving until it has are dropped.
    failed: Option<Error>,
    title: String,
    head: String,
    columns: Vec<ColumnInfo>,
    /// The INSERT statement being put together, with `batch` rows so far.
    sql: String,
    batch: usize,
    total: u64,
}

impl<W: AsyncWrite + Unpin + Send> TableData<'_, W> {
    async fn end_batch(&mut self) -> Result<()> {
        if self.batch > 0 {
            self.sql.push_str(";\n");
            self.w.write_all(self.sql.as_bytes()).await?;
            self.sql.clear();
            self.batch = 0;
        }
        Ok(())
    }

    fn check(&mut self, written: Result<()>) {
        if let Err(e) = written {
            self.failed = Some(e);
            self.stop.cancel();
        }
    }
}

impl<W: AsyncWrite + Unpin + Send> RowSink for TableData<'_, W> {
    async fn columns(&mut self, columns: &[ColumnInfo]) -> Result<()> {
        self.columns = columns.to_vec();
        let written = self.w.write_all(self.title.as_bytes()).await;
        self.check(written.map_err(Error::from));
        Ok(())
    }

    async fn row(&mut self, row: Vec<Option<Vec<u8>>>) -> Result<()> {
        if self.failed.is_some() {
            return Ok(());
        }
        self.sql.push_str(if self.batch == 0 { &self.head } else { ",\n\t" });
        for (i, (value, column)) in row.into_iter().zip(&self.columns).enumerate() {
            self.sql.push_str(if i == 0 { "(" } else { ", " });
            self.sql.push_str(&literal(column, value));
        }
        self.sql.push(')');
        self.batch += 1;
        self.total += 1;
        if self.sql.len() > BATCH_BYTES || self.batch >= BATCH_ROWS {
            let written = self.end_batch().await;
            self.check(written);
        }
        Ok(())
    }
}

/// A value as a literal for the script, whose SQL_MODE has backslash escapes.
fn literal(column: &ColumnInfo, value: Option<Vec<u8>>) -> String {
    match value {
        None => "NULL".into(),
        Some(v) if column.is_bytes() && v.is_empty() => "''".into(),
        Some(v) if column.is_bytes() => format!("0x{}", util::hex_upper(&v)),
        Some(v) if matches!(column.kind, "int" | "real") => column.format(v),
        Some(v) => quote(&column.format(v), false),
    }
}

/// Text for a "-- " comment line. A quoted name may contain a line break, and whatever followed it would run as SQL
/// when the script is imported.
pub fn line(s: &str) -> String {
    s.replace("\r\n", " ").replace(['\r', '\n', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}'], " ")
}

/// Views (by name, with their code) in an order that imports: one that selects from another view comes after it (by
/// name, otherwise alphabetical). A view's code names the others quoted (`v`); a column of the same name only adds an
/// unneeded constraint, and a cycle is broken where it is found.
pub fn dependency_order(views: &BTreeMap<String, String>) -> Vec<&str> {
    fn visit<'a>(v: &'a str, views: &'a BTreeMap<String, String>, seen: &mut HashSet<&'a str>, order: &mut Vec<&'a str>) {
        if !seen.insert(v) {
            return;
        }
        for other in views.keys() {
            if other != v && views[v].contains(&q(other)) {
                visit(other, views, seen, order);
            }
        }
        order.push(v);
    }
    let (mut seen, mut order) = (HashSet::new(), vec![]);
    for v in views.keys() {
        visit(v, views, &mut seen, &mut order);
    }
    order
}

#[cfg(test)]
mod tests {
    use super::*;
    use mysql_async::Column;
    use mysql_async::consts::ColumnType::{self, *};

    fn views<const N: usize>(v: [(&str, &str); N]) -> BTreeMap<String, String> {
        v.map(|(name, code)| (name.to_string(), code.to_string())).into()
    }

    #[test]
    fn views_come_after_the_views_they_select_from() {
        let views = views([
            ("a_summary", "CREATE VIEW `a_summary` AS select `b_base`.`id` AS `id` from `b_base`"),
            ("b_base", "CREATE VIEW `b_base` AS select `c_raw`.`id` AS `id` from `c_raw`"),
            ("c_raw", "CREATE VIEW `c_raw` AS select `t`.`id` AS `id` from `t`"),
            ("d_alone", "CREATE VIEW `d_alone` AS select 1 AS `x`"),
        ]);
        assert_eq!(dependency_order(&views), ["c_raw", "b_base", "a_summary", "d_alone"]);
    }

    #[test]
    fn a_cycle_still_lists_every_view_once() {
        // Only possible through same-named columns, but the order must still be complete.
        let views = views([("x", "CREATE VIEW `x` AS select `y`.`a` AS `y` from `y`"), ("y", "CREATE VIEW `y` AS select 1 AS `x`")]);
        let mut order = dependency_order(&views);
        order.sort();
        assert_eq!(order, ["x", "y"]);
    }

    #[test]
    fn names_in_comment_lines_cannot_start_a_new_line() {
        // `t\nDROP DATABASE prod; -- ` is a valid table name; in a "-- " comment it would run when the script is imported.
        assert_eq!(line("`t\nDROP DATABASE prod; -- `"), "`t DROP DATABASE prod; -- `");
        assert_eq!(line("a\r\nb\rc"), "a b c");
        assert_eq!(line(""), "");
    }

    #[test]
    fn literals_fit_the_column() {
        let lit = |t: ColumnType, charset, v: &[u8]| literal(&ColumnInfo::from_column(&Column::new(t).with_character_set(charset)), Some(v.to_vec()));
        assert_eq!(lit(MYSQL_TYPE_BLOB, 63, b"\x00\xff"), "0x00FF");
        assert_eq!(lit(MYSQL_TYPE_BLOB, 63, b""), "''");
        assert_eq!(lit(MYSQL_TYPE_BLOB, 45, b"it's\n"), r"'it''s\n'");
        assert_eq!(lit(MYSQL_TYPE_BIT, 63, b"\x01\x00"), "256");
        assert_eq!(lit(MYSQL_TYPE_LONG, 63, b"00042"), "42");
        assert_eq!(lit(MYSQL_TYPE_DOUBLE, 63, b"1e20"), "1E+20");
        assert_eq!(lit(MYSQL_TYPE_NEWDECIMAL, 63, b"1234567890123456789012345678901234.50"), "1234567890123456789012345678901234.50");
        assert_eq!(lit(MYSQL_TYPE_DATETIME, 63, b"2024-01-02 03:04:05.500000"), "'2024-01-02 03:04:05.5'");
    }
}
