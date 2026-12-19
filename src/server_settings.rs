//! Host tab › Events (the event scheduler and every database's events) and Variables (where each global value comes
//! from, and changing it with SET GLOBAL / SET PERSIST).

use crate::db::{Conn, qq};
use crate::error::{Error, Result};
use crate::server_info::pairs;
use crate::sqllog::SqlLog;
use crate::values::{ResultSet, quote};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::LazyLock;

// ---- events ----

/// The scheduler state (ON, OFF or DISABLED) and all events. EXECUTE_AT, STARTS and ENDS are in the event's time zone,
/// so the server's current time in that zone comes along (nowThere) for working out the next run.
pub async fn events(c: &mut Conn, log: &SqlLog) -> Result<Value> {
    let scheduler = c.scalar(Some(log), "SELECT @@global.event_scheduler", &[]).await?;
    let sql = "\
SELECT EVENT_SCHEMA AS db, EVENT_NAME AS name, STATUS AS status, EVENT_TYPE AS type, EXECUTE_AT AS executeAt,
       INTERVAL_VALUE AS intervalValue, INTERVAL_FIELD AS intervalField, STARTS AS starts, ENDS AS ends,
       LAST_EXECUTED AS lastExecuted, ON_COMPLETION AS onCompletion, DEFINER AS definer, TIME_ZONE AS timeZone,
       EVENT_COMMENT AS comment, COALESCE(CONVERT_TZ(NOW(), @@session.time_zone, TIME_ZONE), NOW()) AS nowThere
FROM information_schema.EVENTS ORDER BY EVENT_SCHEMA, EVENT_NAME";
    let events = c.rows(Some(log), sql, &[]).await?;
    Ok(json!({ "scheduler": scheduler.map(|s| s.to_uppercase()), "events": events }))
}

/// Starts or stops the scheduler thread. A server started with --event-scheduler=DISABLED refuses.
pub async fn set_scheduler(c: &mut Conn, log: &SqlLog, on: bool) -> Result<()> {
    c.exec(Some(log), if on { "SET GLOBAL event_scheduler = ON" } else { "SET GLOBAL event_scheduler = OFF" }, &[]).await?;
    Ok(())
}

#[derive(Deserialize)]
pub struct EventAction {
    db: String,
    name: String,
    /// "enable", "disable" or "drop".
    action: String,
}

impl EventAction {
    fn statement(&self) -> Result<String> {
        let target = qq(&self.db, &self.name);
        match self.action.as_str() {
            "enable" => Ok(format!("ALTER EVENT {target} ENABLE")),
            "disable" => Ok(format!("ALTER EVENT {target} DISABLE")),
            "drop" => Ok(format!("DROP EVENT {target}")),
            other => Err(Error::api(format!("Unknown event action: {other}"))),
        }
    }

    pub async fn run(&self, c: &mut Conn, log: &SqlLog) -> Result<()> {
        c.exec(Some(log), &self.statement()?, &[]).await?;
        Ok(())
    }
}

// ---- variables ----

/// What the server tells about a variable besides its values.
#[derive(Default)]
struct VariableInfo {
    source: Option<String>,
    default: Option<String>,
    range: Option<String>,
    read_only: bool,
}

/// Every variable with its session and global value, what set the global value ("Set by": default, config file,
/// command line, SET GLOBAL, SET PERSIST …) and, where the server tells, its default (MariaDB) and range.
pub async fn variables(c: &mut Conn, log: &SqlLog) -> Result<ResultSet> {
    let session = c.rows(Some(log), "SHOW SESSION VARIABLES", &[]).await?;
    let global = pairs(c.rows(Some(log), "SHOW GLOBAL VARIABLES", &[]).await?);
    let mut info = variable_info(c).await?;
    let rows = session
        .iter()
        .map(|r| {
            let name = r.str("Variable_name");
            let i = info.remove(&name.to_lowercase()).unwrap_or_default();
            let note = i.read_only.then(|| "read-only".to_string());
            let global = global.0.get(&name).cloned().flatten();
            vec![Some(name), r.opt("Value"), global, i.source, i.default, i.range, note]
        })
        .collect();
    Ok(ResultSet::from_rows(&["Variable", "Session", "Global", "Set by", "Default", "Range", "Note"], rows))
}

/// By variable name in lower case. MariaDB reports this in information_schema.SYSTEM_VARIABLES, MySQL 8 in
/// performance_schema.variables_info; without either (performance_schema off, or no privilege) it stays empty.
async fn variable_info(c: &mut Conn) -> Result<HashMap<String, VariableInfo>> {
    let mariadb = "\
SELECT VARIABLE_NAME AS n, GLOBAL_VALUE_ORIGIN AS src, DEFAULT_VALUE AS def, READ_ONLY AS ro,
       NUMERIC_MIN_VALUE AS mn, NUMERIC_MAX_VALUE AS mx, ENUM_VALUE_LIST AS vals
FROM information_schema.SYSTEM_VARIABLES";
    let mysql = "SELECT VARIABLE_NAME AS n, VARIABLE_SOURCE AS src, MIN_VALUE AS mn, MAX_VALUE AS mx FROM performance_schema.variables_info";
    for (sql, source) in [(mariadb, mariadb_source as fn(&str) -> String), (mysql, mysql_source)] {
        let rows = match c.rows(None, sql, &[]).await {
            Err(e) if e.is_db() => continue,
            r => r?,
        };
        let info = rows.iter().map(|r| {
            let i = VariableInfo {
                source: r.get("src").filter(|s| !s.is_empty()).map(source),
                default: r.opt("def"),
                range: range(&r.str("mn"), &r.str("mx"), &r.str("vals")),
                read_only: r.get("ro") == Some("YES"),
            };
            (r.str("n").to_lowercase(), i)
        });
        return Ok(info.collect());
    }
    Ok(HashMap::new())
}

fn mysql_source(s: &str) -> String {
    match s {
        "COMPILED" => "default",
        "GLOBAL" | "SERVER" | "EXPLICIT" | "EXTRA" | "USER" | "LOGIN" => "config file",
        "COMMAND_LINE" => "command line",
        "PERSISTED" => "SET PERSIST",
        "DYNAMIC" => "SET GLOBAL",
        _ => return s.to_lowercase(),
    }
    .into()
}

fn mariadb_source(s: &str) -> String {
    match s {
        "COMPILE-TIME" => "default",
        "CONFIG" => "config file",
        "COMMAND-LINE" => "command line",
        "SQL" => "SET GLOBAL",
        "AUTO" => "automatic",
        _ => return s.to_lowercase(),
    }
    .into()
}

fn range(min: &str, max: &str, values: &str) -> Option<String> {
    if !values.is_empty() {
        Some(values.replace(',', ", "))
    } else if min.is_empty() || max.is_empty() || (min == "0" && max == "0") {
        None
    } else {
        Some(format!("{min} … {max}"))
    }
}

#[derive(Deserialize)]
pub struct SetVariable {
    name: String,
    /// "global", "persist", "persist_only" or "reset_persist".
    scope: String,
    value: Option<String>,
    /// Sets the variable to its default instead of a value.
    #[serde(default)]
    default: bool,
}

impl SetVariable {
    /// The statement for a change: SET GLOBAL / SET PERSIST / SET PERSIST_ONLY with the value (numbers as they are,
    /// anything else as a string literal, or DEFAULT), or RESET PERSIST to drop a persisted setting.
    fn statement(&self, no_backslash_escapes: bool) -> Result<String> {
        static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*(\.[A-Za-z_][A-Za-z0-9_]*)?$").unwrap());
        static NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^-?[0-9]+(\.[0-9]+)?$").unwrap());
        let name = &self.name;
        if !NAME.is_match(name) {
            return Err(Error::api(format!("Not a variable name: {name}")));
        }
        let scope = match self.scope.as_str() {
            "reset_persist" => return Ok(format!("RESET PERSIST IF EXISTS {name}")),
            "global" => "GLOBAL",
            "persist" => "PERSIST",
            "persist_only" => "PERSIST_ONLY",
            other => return Err(Error::api(format!("Unknown scope: {other}"))),
        };
        let value = match self.value.as_deref().unwrap_or_default() {
            _ if self.default => "DEFAULT".to_string(),
            v if NUMBER.is_match(v) => v.to_string(),
            v => quote(v, no_backslash_escapes),
        };
        Ok(format!("SET {scope} {name} = {value}"))
    }

    pub async fn run(&self, c: &mut Conn, log: &SqlLog) -> Result<()> {
        c.exec(Some(log), &self.statement(c.no_backslash_escapes())?, &[]).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(name: &str, scope: &str, value: Option<&str>, default: bool) -> Result<String> {
        SetVariable { name: name.into(), scope: scope.into(), value: value.map(Into::into), default }.statement(false)
    }

    fn event(db: &str, name: &str, action: &str) -> Result<String> {
        EventAction { db: db.into(), name: name.into(), action: action.into() }.statement()
    }

    #[test]
    fn variable_statements() {
        for (scope, value, default, expected) in [
            ("global", Some("200"), false, "SET GLOBAL max_connections = 200"),
            ("global", Some("-1.5"), false, "SET GLOBAL max_connections = -1.5"),
            ("persist", Some("ON"), false, "SET PERSIST max_connections = 'ON'"),
            ("persist_only", Some("x'y"), false, "SET PERSIST_ONLY max_connections = 'x''y'"),
            ("global", Some("ignored"), true, "SET GLOBAL max_connections = DEFAULT"),
            ("reset_persist", None, false, "RESET PERSIST IF EXISTS max_connections"),
        ] {
            assert_eq!(set("max_connections", scope, value, default).unwrap(), expected);
        }
        // Variables of components have a dot.
        assert_eq!(set("validate_password.length", "global", Some("12"), false).unwrap(), "SET GLOBAL validate_password.length = 12");
    }

    #[test]
    fn only_variable_names_and_known_scopes_are_accepted() {
        for name in ["max_connections = 1; DROP TABLE x", "`a`", "a.b.c", "", "a\n"] {
            assert!(matches!(set(name, "global", Some("1"), false), Err(Error::Api(_))), "{name}");
        }
        assert!(matches!(set("x", "session", Some("1"), false), Err(Error::Api(_))));
    }

    #[test]
    fn event_statements() {
        for (action, expected) in [
            ("enable", "ALTER EVENT `shop`.`nightly` ENABLE"),
            ("disable", "ALTER EVENT `shop`.`nightly` DISABLE"),
            ("drop", "DROP EVENT `shop`.`nightly`"),
        ] {
            assert_eq!(event("shop", "nightly", action).unwrap(), expected);
        }
        assert_eq!(event("a`b", "c", "enable").unwrap(), "ALTER EVENT `a``b`.`c` ENABLE");
        assert!(matches!(event("a", "b", "run"), Err(Error::Api(_))));
    }
}
