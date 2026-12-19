//! Manual-commit mode for query tabs: each such tab gets its own connection with autocommit off, so its changes stay
//! in a transaction until it commits or rolls back, without affecting other tabs. The effect of every statement is
//! tracked (changes, COMMIT/ROLLBACK typed in the editor, statements that commit implicitly) so the UI can show what
//! is open. Closing the connection, or losing it, makes the server roll the transaction back.

use crate::connections::{DbSession, OpenTx, SlotGuard, TabConnection};
use crate::error::{Error, Result};
use crate::read_only_guard::{is_quote, skip_block_comment, skip_line, skip_quoted, starts_block_comment, starts_line_comment};
use crate::sqllog::SqlLog;
use crate::util::plural;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// What a statement does to the transaction of a manual-commit connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxEffect {
    /// Reads only (SELECT, SHOW, SET …): nothing to commit.
    Read,
    /// Changes data or takes locks (INSERT, UPDATE, SELECT … FOR UPDATE, CALL …): part of the open transaction.
    Change,
    Commit,
    Rollback,
    /// START TRANSACTION / BEGIN: commits what is open, then starts anew.
    Begin,
    /// DDL, GRANT, LOCK TABLES …: the server commits the open transaction before running it.
    ImplicitCommit,
    /// SET autocommit = …: would take the connection out of manual-commit mode.
    Autocommit,
}

/// How many words of a statement are looked at.
const MAX_WORDS: usize = 400;

/// First words of statements that commit the open transaction (MySQL "Statements That Cause an Implicit Commit").
fn commits(first: &str) -> bool {
    match first {
        "ALTER" | "CREATE" | "DROP" | "RENAME" | "TRUNCATE" | "GRANT" | "REVOKE" | "INSTALL" | "UNINSTALL" => true,
        "ANALYZE" | "CHECK" | "OPTIMIZE" | "REPAIR" | "CACHE" | "FLUSH" | "RESET" | "LOAD" | "LOCK" | "UNLOCK" => true,
        "START" => true, // START REPLICA / SLAVE
        _ => false,
    }
}

/// First words of statements that only read, unless they take locks.
fn reads(first: &str) -> bool {
    matches!(
        first,
        "SELECT"
            | "WITH"
            | "TABLE"
            | "VALUES"
            | "("
            | "SHOW"
            | "DESCRIBE"
            | "DESC"
            | "EXPLAIN"
            | "HELP"
            | "USE"
            | "DO"
            | "SAVEPOINT"
            | "RELEASE"
            | "PREPARE"
            | "DEALLOCATE"
            | "KILL"
    )
}

/// The words of a statement outside strings, quoted names and comments, upper-cased ("(" and "=" are words of their
/// own, "'" stands for anything quoted).
fn words(sql: &str, max: usize) -> Vec<String> {
    let s: Vec<char> = sql.chars().collect();
    let starts_word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$' | '@');
    let mut words = vec![];
    let mut i = 0;
    while i < s.len() && words.len() < max {
        let c = s[i];
        if is_quote(c) {
            i = skip_quoted(&s, i, true);
            words.push("'".to_string());
        } else if starts_line_comment(&s, i) {
            i = skip_line(&s, i);
        } else if starts_block_comment(&s, i) {
            if s.get(i + 2) == Some(&'!') {
                // Executable comment: its content is code ("/*!40101 SET … */").
                i += 3;
                while s.get(i).is_some_and(char::is_ascii_digit) {
                    i += 1;
                }
            } else {
                i = skip_block_comment(&s, i);
            }
        } else if starts_word(c) {
            let len = s[i..].iter().take_while(|c| starts_word(**c) || **c == '.').count();
            words.push(s[i..i + len].iter().collect::<String>().to_uppercase());
            i += len;
        } else {
            if matches!(c, '(' | '=') {
                words.push(c.to_string());
            }
            i += 1;
        }
    }
    words
}

/// What the statement does to the open transaction (decided from its words, like the server's parser would).
pub fn classify(sql: &str) -> TxEffect {
    let words = words(sql, MAX_WORDS);
    let at = |k: usize| words.get(k).map_or("", String::as_str);
    let first = at(0);
    match first {
        "" => return TxEffect::Read,
        "COMMIT" => return TxEffect::Commit,
        "ROLLBACK" if at(1) == "TO" || (at(1) == "WORK" && at(2) == "TO") => return TxEffect::Read,
        "ROLLBACK" => return TxEffect::Rollback,
        "BEGIN" if matches!(at(1), "" | "WORK") => return TxEffect::Begin,
        "BEGIN" => return TxEffect::Change, // BEGIN NOT ATOMIC is a compound statement
        "START" if at(1) == "TRANSACTION" => return TxEffect::Begin,
        "SET" => {
            let autocommit = |w: &[String]| matches!(w[0].as_str(), "AUTOCOMMIT" | "@@AUTOCOMMIT" | "@@SESSION.AUTOCOMMIT") && w[1] == "=";
            return if words.windows(2).any(autocommit) {
                TxEffect::Autocommit
            } else if at(1) == "PASSWORD" {
                TxEffect::ImplicitCommit
            } else {
                TxEffect::Read
            };
        }
        "CREATE" | "DROP" if at(1) == "TEMPORARY" => return TxEffect::Change, // temporary tables don't commit
        "LOAD" if matches!(at(1), "DATA" | "XML") => return TxEffect::Change, // only LOAD INDEX commits
        "LOCK" | "UNLOCK" if at(1) == "INSTANCE" => return TxEffect::Read,
        _ if commits(first) => return TxEffect::ImplicitCommit,
        _ if !reads(first) => return TxEffect::Change, // INSERT, UPDATE, DELETE, REPLACE, CALL, HANDLER, XA …
        _ => {}
    }
    // Locking reads hold row locks until the transaction ends; WITH … UPDATE/DELETE changes data.
    let changes = |k: usize| match at(k) {
        "FOR" => matches!(at(k + 1), "UPDATE" | "SHARE"),
        "LOCK" => at(k + 1) == "IN" && at(k + 2) == "SHARE",
        "INSERT" | "UPDATE" | "DELETE" | "REPLACE" => first == "WITH" && at(k + 1) != "(",
        _ => false,
    };
    if (1..words.len()).any(changes) { TxEffect::Change } else { TxEffect::Read }
}

/// "2 changes".
pub fn count_changes(n: u32) -> String {
    format!("{n} change{}", plural(n))
}

/// Applies a statement that ran; returns a note for the user when it ended or reset the transaction.
pub fn apply(tx: &OpenTx, sql: &str, effect: TxEffect) -> Option<String> {
    match effect {
        TxEffect::Read | TxEffect::Autocommit => return None,
        TxEffect::Change => {
            tx.changed();
            return None;
        }
        _ => {}
    }
    let had = tx.changes();
    tx.reset();
    if had == 0 {
        return None;
    }
    let pending = count_changes(had);
    Some(match effect {
        TxEffect::Commit => format!("COMMIT made the open transaction ({pending}) permanent."),
        TxEffect::Rollback => format!("ROLLBACK undid the open transaction ({pending})."),
        TxEffect::Begin => format!("START TRANSACTION first committed the open transaction ({pending})."),
        _ => {
            let verb = words(sql, 2).join(" ");
            format!("{verb} committed the open transaction ({pending}) – the server does that before this kind of statement.")
        }
    })
}

/// Opens the tab's own connection (autocommit off) if it hasn't one yet.
pub async fn start(
    s: &DbSession,
    tab: &str,
    database: Option<&str>,
    page: Option<String>,
    log: &SqlLog,
    ct: &CancellationToken,
) -> Result<Arc<TabConnection>> {
    if let Some(existing) = s.tab(tab) {
        return Ok(existing);
    }
    s.ensure_tunnel(log).await?;
    let mut c = s.open_main(log, ct).await?;
    if let Some(db) = database.filter(|d| !d.is_empty()) {
        c.use_db(db).await?;
    }
    c.exec(Some(log), "SET autocommit = 0", &[]).await?;
    log.add(format!("/* Manual commit: this tab has its own connection (Thread-ID: {}); changes stay uncommitted until Commit. */", c.thread_id()));
    let t = Arc::new(TabConnection::new(c, page));
    match s.add_tab(tab, t.clone()) {
        Ok(()) => Ok(t),
        Err(existing) => {
            t.slot.close().await;
            Ok(existing)
        }
    }
}

/// The tab's connection for this request alone, ready to use. If the server dropped it (wait_timeout, restart), a new
/// one is opened and the user is told what was lost instead of running anything on it.
pub async fn acquire(s: &DbSession, t: &TabConnection, log: &SqlLog, ct: &CancellationToken) -> Result<SlotGuard> {
    let mut c = t.acquire().await?;
    s.ensure_tunnel(log).await?;
    c.bind(ct.clone());
    if c.ping().await {
        return Ok(c);
    }
    let mut fresh = s.open_main(log, ct).await?;
    if let Some(db) = c.database() {
        fresh.use_db(db).await?;
    }
    fresh.exec(Some(log), "SET autocommit = 0", &[]).await?;
    log.add(format!("/* The tab's connection was lost and has been reopened (Thread-ID: {}). */", fresh.thread_id()));
    t.slot.replace(&mut c, fresh);
    let lost = t.tx.changes();
    t.tx.reset();
    if lost > 0 {
        return Err(Error::api(format!(
            "This tab's connection to the server was lost, so the server rolled back its open transaction ({}). Nothing was run; run the statements again.",
            count_changes(lost)
        )));
    }
    Ok(c)
}

/// COMMIT or ROLLBACK the tab's open transaction.
pub async fn finish(s: &DbSession, tab: &str, commit: bool, log: &SqlLog, ct: &CancellationToken) -> Result<Value> {
    let t = s.tab(tab).ok_or_else(|| Error::api("This tab is not in manual-commit mode."))?;
    let mut c = acquire(s, &t, log, ct).await?;
    let changes = t.tx.changes();
    c.exec(Some(log), if commit { "COMMIT" } else { "ROLLBACK" }, &[]).await?;
    t.tx.reset();
    Ok(json!({ "done": if commit { "commit" } else { "rollback" }, "changes": changes, "transaction": t.state() }))
}

/// Leaves manual-commit mode: commits or rolls back what is open (`then`), then closes the tab's connection.
pub async fn close(s: &DbSession, tab: &str, then: Option<&str>, log: &SqlLog, ct: &CancellationToken) -> Result<Value> {
    let manual_off = json!({ "manual": false });
    let Some(t) = s.tab(tab) else { return Ok(manual_off) };
    let mut c = t.acquire().await?;
    c.bind(ct.clone());
    if t.tx.changes() > 0 {
        let end = match then {
            Some("commit") => "COMMIT",
            Some("rollback") => "ROLLBACK",
            _ => return Err(Error::api("The tab has an open transaction; commit or roll it back first.")),
        };
        if c.is_open() {
            c.exec(Some(log), end, &[]).await?;
        }
    }
    s.remove_tab(tab);
    drop(c);
    t.slot.close().await;
    log.add("/* Auto-commit: the tab uses the session's connection again. */");
    Ok(manual_off)
}

#[cfg(test)]
mod tests {
    use super::*;
    use TxEffect::*;

    #[test]
    fn statements_are_classified() {
        for (sql, expected) in [
            ("SELECT * FROM t", Read),
            ("  (SELECT 1) UNION (SELECT 2)", Read),
            ("SHOW TABLES", Read),
            ("SET @a = 1", Read),
            ("SAVEPOINT s1", Read),
            ("ROLLBACK TO SAVEPOINT s1", Read),
            ("ROLLBACK WORK TO s1", Read),
            ("SELECT * FROM t WHERE id = 1 FOR UPDATE", Change),
            ("SELECT * FROM t FOR SHARE", Change),
            ("SELECT * FROM t LOCK IN SHARE MODE", Change),
            ("SELECT 'for update' FROM t -- for update", Read),
            ("INSERT INTO t VALUES (1)", Change),
            ("update t set a = 1", Change),
            ("WITH x AS (SELECT 1) UPDATE t JOIN x SET t.a = 1", Change),
            ("WITH x AS (SELECT INSERT('abc', 1, 1, 'z')) SELECT * FROM x", Read),
            ("CALL refresh_totals()", Change),
            ("LOAD DATA LOCAL INFILE 'a.csv' INTO TABLE t", Change),
            ("CREATE TEMPORARY TABLE tmp (a INT)", Change),
            ("DROP TEMPORARY TABLE tmp", Change),
            ("COMMIT", Commit),
            ("commit work", Commit),
            ("ROLLBACK", Rollback),
            ("START TRANSACTION", Begin),
            ("BEGIN", Begin),
            ("BEGIN NOT ATOMIC SELECT 1; END", Change),
            ("CREATE TABLE t2 (a INT)", ImplicitCommit),
            ("ALTER TABLE t ADD b INT", ImplicitCommit),
            ("TRUNCATE TABLE t", ImplicitCommit),
            ("GRANT SELECT ON db.* TO 'u'@'%'", ImplicitCommit),
            ("LOCK TABLES t WRITE", ImplicitCommit),
            ("START REPLICA", ImplicitCommit),
            ("SET PASSWORD = 'x'", ImplicitCommit),
            ("ANALYZE TABLE t", ImplicitCommit),
            ("/*!40000 ALTER TABLE t DISABLE KEYS */", ImplicitCommit),
            ("SET autocommit = 1", Autocommit),
            ("SET SESSION autocommit=1", Autocommit),
            ("SET @@autocommit = 0", Autocommit),
            ("SET @autocommit_backup = 1", Read),
            ("", Read),
            ("/* unfinished", Read),
            ("'\\", Change),
            ("SELECT 'é\\'' , `a``b` FOR UPDATE", Change),
        ] {
            assert_eq!(classify(sql), expected, "{sql}");
        }
    }

    #[test]
    fn changes_are_counted_until_the_transaction_ends() {
        let tx = OpenTx::default();
        assert_eq!(apply(&tx, "SELECT 1", Read), None);
        assert_eq!((tx.changes(), tx.since()), (0, None));
        apply(&tx, "INSERT INTO t VALUES (1)", Change);
        apply(&tx, "UPDATE t SET a = 2", Change);
        assert_eq!(tx.changes(), 2);
        assert!(tx.since().is_some());
        assert_eq!(
            apply(&tx, "create table x (a int)", ImplicitCommit).unwrap(),
            "CREATE TABLE committed the open transaction (2 changes) – the server does that before this kind of statement."
        );
        assert_eq!((tx.changes(), tx.since()), (0, None));
        assert_eq!(apply(&tx, "COMMIT", Commit), None); // nothing was open
        apply(&tx, "DELETE FROM t", Change);
        assert_eq!(apply(&tx, "ROLLBACK", Rollback).unwrap(), "ROLLBACK undid the open transaction (1 change).");
        apply(&tx, "DELETE FROM t", Change);
        assert_eq!(apply(&tx, "START TRANSACTION", Begin).unwrap(), "START TRANSACTION first committed the open transaction (1 change).");
    }
}
