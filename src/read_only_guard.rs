//! Decides whether a statement may run on a read-only session. This is one of two layers: read-only sessions also
//! run with SET SESSION TRANSACTION READ ONLY, which makes the server reject data changes that this lexical check
//! can't see (e.g. a stored function called from a SELECT).

const ALLOWED_FIRST: &[&str] = &["SELECT", "WITH", "SHOW", "DESCRIBE", "DESC", "EXPLAIN", "USE", "TABLE", "VALUES", "HELP"];

/// Statements that only read metadata; their syntax legitimately contains words like CREATE (SHOW CREATE TABLE).
const NO_SCAN: &[&str] = &["SHOW", "DESCRIBE", "DESC", "USE", "HELP"];

const FORBIDDEN: &[&str] =
    &["INSERT", "UPDATE", "DELETE", "REPLACE", "CREATE", "DROP", "ALTER", "TRUNCATE", "RENAME", "GRANT", "REVOKE", "OUTFILE", "DUMPFILE"];

/// These are also names of harmless string/number functions when followed by "(".
const ALSO_FUNCTIONS: &[&str] = &["INSERT", "REPLACE", "TRUNCATE"];

/// Returns `None` when the statement is allowed, otherwise the reason it is rejected. The text is read twice: with
/// backslash escapes in strings, and without them (sql_mode NO_BACKSLASH_ESCAPES, where '\' is a whole string, so
/// "SELECT '\'; SET GLOBAL …" would otherwise hide a second statement). It is allowed only if both readings allow it.
pub fn check(sql: &str) -> Option<String> {
    let s: Vec<char> = sql.chars().collect();
    check_reading(&s, true).or_else(|| check_reading(&s, false))
}

/// Whether the text holds a second statement: anything but whitespace and comments after a ";" outside quotes and
/// comments. Text that gets a prefix (EXPLAIN …) must be one statement, or the rest would simply run.
pub fn has_several_statements(sql: &str) -> bool {
    let s: Vec<char> = sql.chars().collect();
    several_in_reading(&s, true) || several_in_reading(&s, false)
}

/// A word (upper case), "(" or "'" for anything quoted, with the next character after it that isn't whitespace.
struct Token {
    word: String,
    next: char,
}

fn check_reading(s: &[char], backslash_escapes: bool) -> Option<String> {
    // Statement text may contain several statements (e.g. via DELIMITER tricks); each one is checked.
    let mut segments: Vec<Vec<Token>> = vec![vec![]];
    let add = |segments: &mut Vec<Vec<Token>>, word: String, next: char| segments.last_mut().expect("never empty").push(Token { word, next });
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        if is_quote(c) {
            i = skip_quoted(s, i, backslash_escapes);
            add(&mut segments, "'".into(), ' ');
        } else if starts_line_comment(s, i) {
            i = skip_line(s, i);
        } else if starts_block_comment(s, i) {
            if is_executable_comment(s, i) {
                return Some("Executable comments (/*! ... */, MariaDB's /*M! ... */) are not allowed in read-only mode.".into());
            }
            i = skip_block_comment(s, i);
        } else if c == ';' {
            segments.push(vec![]);
            i += 1;
        } else if c == '(' {
            add(&mut segments, "(".into(), ' ');
            i += 1;
        } else if is_word(c) {
            let end = s[i..].iter().position(|c| !is_word(*c)).map_or(s.len(), |n| i + n);
            let next = s[end..].iter().find(|c| !c.is_whitespace()).copied().unwrap_or(' ');
            add(&mut segments, s[i..end].iter().collect::<String>().to_uppercase(), next);
            i = end;
        } else {
            i += 1;
        }
    }

    for tokens in segments.iter().filter(|t| !t.is_empty()) {
        let first = tokens.iter().map(|t| t.word.as_str()).find(|w| *w != "(").unwrap_or("'");
        if !ALLOWED_FIRST.contains(&first) {
            let what = if first == "'" { "This" } else { first };
            return Some(format!("{what} statement is not allowed in read-only mode. Only SELECT, SHOW, DESCRIBE, EXPLAIN and USE can run."));
        }
        if NO_SCAN.contains(&first) {
            continue;
        }
        for (k, t) in tokens.iter().enumerate() {
            let w = t.word.as_str();
            let function = t.next == '(' && ALSO_FUNCTIONS.contains(&w);
            let locking_read = w == "UPDATE" && k > 0 && tokens[k - 1].word == "FOR";
            if FORBIDDEN.contains(&w) && !function && !locking_read {
                return Some(format!("{w} is not allowed in read-only mode."));
            }
        }
    }
    None
}

fn several_in_reading(s: &[char], backslash_escapes: bool) -> bool {
    let mut ended = false;
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        if starts_line_comment(s, i) {
            i = skip_line(s, i);
        } else if starts_block_comment(s, i) && !is_executable_comment(s, i) {
            i = skip_block_comment(s, i);
        } else if c.is_whitespace() {
            i += 1;
        } else if c == ';' {
            ended = true;
            i += 1;
        } else if ended {
            return true;
        } else {
            i = if is_quote(c) { skip_quoted(s, i, backslash_escapes) } else { i + 1 };
        }
    }
    false
}

pub(crate) fn is_quote(c: char) -> bool {
    matches!(c, '\'' | '"' | '`')
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// "#", or "--" followed by whitespace. Only ASCII whitespace counts, as for the server: after "--" and, say, a
/// no-break space it goes on reading SQL.
pub(crate) fn starts_line_comment(s: &[char], i: usize) -> bool {
    s[i] == '#' || (s[i] == '-' && s.get(i + 1) == Some(&'-') && s.get(i + 2).is_none_or(|c| c.is_ascii_whitespace()))
}

pub(crate) fn skip_line(s: &[char], i: usize) -> usize {
    s[i..].iter().position(|c| *c == '\n').map_or(s.len(), |n| i + n)
}

pub(crate) fn starts_block_comment(s: &[char], i: usize) -> bool {
    s[i] == '/' && s.get(i + 1) == Some(&'*')
}

/// "/*!" (MySQL and MariaDB) or "/*M!" (MariaDB): the server runs what is inside.
fn is_executable_comment(s: &[char], i: usize) -> bool {
    match s.get(i + 2) {
        Some('!') => true,
        Some('M' | 'm') => s.get(i + 3) == Some(&'!'),
        _ => false,
    }
}

pub(crate) fn skip_block_comment(s: &[char], i: usize) -> usize {
    s.get(i + 2..).and_then(|rest| rest.windows(2).position(|w| w == ['*', '/'])).map_or(s.len(), |n| i + n + 4)
}

pub(crate) fn skip_quoted(s: &[char], start: usize, backslash_escapes: bool) -> usize {
    let quote = s[start];
    let mut i = start + 1;
    while i < s.len() {
        if s[i] == '\\' && quote != '`' && backslash_escapes {
            i += 2;
        } else if s[i] == quote {
            if s.get(i + 1) != Some(&quote) {
                return i + 1;
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    s.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_read_statements() {
        for sql in [
            "SELECT 1",
            "select * from t where a = 'x'",
            "SELECT REPLACE('a','a','b'), INSERT('abc',1,1,'x'), TRUNCATE(1.55,1)",
            "SHOW CREATE TABLE customers",
            "SHOW TABLES",
            "DESCRIBE customers",
            "DESC customers",
            "EXPLAIN SELECT * FROM customers",
            "(SELECT 1) UNION (SELECT 2)",
            "WITH x AS (SELECT 1 AS a) SELECT * FROM x",
            "TABLE customers",
            "SELECT * FROM t FOR UPDATE",
            "SELECT 'DROP TABLE logs; DELETE FROM x' AS s",
            "-- delete later\nSELECT 1",
            "/* update */ SELECT 2",
            "USE other",
            "SELECT `update` FROM (SELECT 1 AS `update`) t",
            r"SELECT 'it\'s' AS a",    // escaped quote: the other reading sees a word and an open string, nothing to run
            r"SELECT 'C:\path\' AS p", // NO_BACKSLASH_ESCAPES style
            "SELECT 1 /* M! not executable */",
            "SELECT 1 /*+ MAX_EXECUTION_TIME(1000) */",
            "SELECT 1 /*",
            "",
        ] {
            assert_eq!(check(sql), None, "{sql}");
        }
    }

    #[test]
    fn blocks_everything_else() {
        for sql in [
            "UPDATE customers SET name='x'",
            "DELETE FROM logs",
            "INSERT INTO logs VALUES (1)",
            "REPLACE INTO logs VALUES (1)",
            "DROP TABLE logs",
            "CREATE TABLE t2 (id INT)",
            "ALTER TABLE logs ADD c INT",
            "TRUNCATE TABLE logs",
            "RENAME TABLE a TO b",
            "SET SESSION TRANSACTION READ WRITE",
            "SET @a = 1",
            "START TRANSACTION READ WRITE",
            "COMMIT",
            "CALL p(1)",
            "/*!40101 DROP TABLE logs */",
            "SELECT 1; DROP TABLE logs",
            "WITH c AS (SELECT 1) DELETE FROM logs",
            "SELECT * FROM logs INTO OUTFILE '/tmp/x'",
            "EXPLAIN ANALYZE DELETE FROM logs",
            "LOCK TABLES logs READ",
            "GRANT SELECT ON *.* TO 'u'@'%'",
            "DO SLEEP(0)",
            "KILL 1",
            "PREPARE s FROM 'DELETE FROM logs'",
            "((",
            "'x'",
        ] {
            assert!(check(sql).is_some(), "{sql}");
        }
    }

    // Under NO_BACKSLASH_ESCAPES '\' is a whole string, so what follows it is SQL; MariaDB runs /*M! … */ like /*! … */.
    #[test]
    fn blocks_statements_hidden_from_one_reading() {
        for sql in [
            r"SELECT '\'; SET GLOBAL max_connections = 1; -- '",
            "SELECT * FROM t WHERE ('\\'); DELETE FROM t; -- '\n)",
            r#"SELECT "\""; PURGE BINARY LOGS BEFORE NOW(); -- ""#,
            "SELECT 1 /*M! INTO OUTFILE '/tmp/x' */",
            "SELECT 1 /*M!100500 , (SELECT 1) */",
            "SELECT 1 /*m! INTO DUMPFILE '/tmp/x' */",
            "SELECT 1 --\u{a0}; DROP TABLE t",
        ] {
            assert!(check(sql).is_some(), "{sql}");
        }
    }

    #[test]
    fn finds_a_second_statement() {
        for (sql, several) in [
            ("SELECT 1", false),
            ("SELECT 1;", false),
            ("SELECT 1; -- done\n", false),
            ("SELECT ';' AS a, `b;c` FROM t WHERE x = \"; DROP\" /* ; DROP */", false),
            (r"SELECT 'it\'s'", false),
            ("SELECT 1; DROP TABLE logs", true),
            ("SELECT 1;/*!40101 DROP TABLE logs */", true),
            // The data grid's filter: closing the parenthesis to append a statement.
            ("SELECT * FROM t WHERE (1); DELETE FROM t; SELECT (1\n)", true),
            (r"SELECT '\'; DROP TABLE t; -- '", true),
            ("SELECT 1 /*M!; DROP TABLE t */", true),
        ] {
            assert_eq!(has_several_statements(sql), several, "{sql}");
        }
    }
}
