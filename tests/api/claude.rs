//! Writing and explaining SQL with Claude Code, with a script in its place.
#![cfg(unix)]

use crate::support::{TestApp, TestDb, block_on, with_db};
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

/// A program that answers like `claude -p --output-format json` and keeps the prompt it got.
struct FakeClaude(PathBuf);

impl FakeClaude {
    fn new(t: Option<&TestDb>) -> Self {
        let dir = std::env::temp_dir().join(format!("zawsql-test-claude-{}", t.map_or("app", |t| t.suffix())));
        std::fs::create_dir_all(&dir).unwrap();
        let script = format!(
            r#"#!/bin/sh
if [ "$1" = --version ]; then echo "9.9.9 (Claude Code)"; exit; fi
cat > '{0}/prompt'
echo "$*" > '{0}/args'
printf "%s\n" '{{"type":"result","is_error":false,"result":"Try:\n```sql\nSELECT 1;\n```","total_cost_usd":0.5,"duration_ms":12}}'
"#,
            dir.display()
        );
        std::fs::write(dir.join("script"), script).unwrap();
        // Copied by another process: a file this one has just written may count as busy while other tests start programs.
        assert!(std::process::Command::new("cp").arg(dir.join("script")).arg(dir.join("claude")).status().unwrap().success());
        std::fs::set_permissions(dir.join("claude"), std::fs::Permissions::from_mode(0o700)).unwrap();
        FakeClaude(dir)
    }
    fn path(&self) -> String {
        self.0.join("claude").to_str().unwrap().to_string()
    }
    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.0.join(name)).unwrap()
    }
}

impl Drop for FakeClaude {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn status_reports_the_version_or_that_it_is_missing() {
    block_on(async {
        let app = TestApp::start().await;
        let fake = FakeClaude::new(None);
        let found = app.get(&format!("/claude/status?path={}", fake.path())).await.expect();
        assert_eq!(found, json!({"found": true, "path": fake.path(), "version": "9.9.9 (Claude Code)", "error": null}));
        let missing = app.get("/claude/status?path=/no/such/claude").await.expect();
        assert_eq!(missing, json!({"found": false, "path": null, "version": null}));
    });
}

#[test]
fn sql_is_written_with_the_schema_and_the_editors_text() {
    with_db(async |t| {
        let fake = FakeClaude::new(Some(t));
        let ask = json!({"prompt": "list orders", "database": t.db, "sql": "SELECT 0", "model": "sonnet", "claudePath": fake.path()});
        let r = t.post("/claude/sql", ask).await;
        assert_eq!(r.log(), [format!("/* Asking Claude Code for SQL with the schema of {} (5 tables) and the editor's SQL */", t.db)]);
        assert_eq!(r.expect(), json!({"sql": "SELECT 1;", "answer": "Try:\n```sql\nSELECT 1;\n```", "costUsd": 0.5, "durationMs": 12}));
        assert_eq!(fake.read("args"), "-p --output-format json --tools  --model sonnet\n");
        let prompt = fake.read("prompt");
        for part in [&t.version, "customer_id int", " → customers.id", "view v_orders(", "```sql\nSELECT 0\n```", "Request:\nlist orders\n"] {
            assert!(prompt.contains(part), "{part} in {prompt}");
        }
        assert!(t.post("/claude/sql", json!({"prompt": " "})).await.expect_error().contains("Describe the query"));
        let bad_model = json!({"prompt": "x", "model": "a b", "claudePath": fake.path()});
        assert!(t.post("/claude/sql", bad_model).await.expect_error().contains("model name"));
        let no_program = json!({"prompt": "x", "schema": false, "claudePath": "/no/claude"});
        assert!(t.post("/claude/sql", no_program).await.expect_error().contains("wasn't found at \"/no/claude\""));
    });
}

#[test]
fn errors_and_plans_are_explained() {
    with_db(async |t| {
        let fake = FakeClaude::new(Some(t));
        let error = json!({"kind": "error", "sql": "SELECT nam FROM customers", "database": t.db, "error": "Unknown column", "errorCode": "1054",
                           "claudePath": fake.path()});
        let r = t.post("/claude/explain", error).await;
        assert_eq!(r.log(), [format!("/* Asking Claude Code to explain the error with the schema of {} */", t.db)]);
        assert_eq!(r.expect()["sql"], "SELECT 1;");
        assert!(fake.read("prompt").contains("error 1054: Unknown column"));

        let tables = json!([{"db": t.db, "table": "orders"}, {"db": null, "table": "ORDERS"}, {"table": "<derived2>"}, {"table": "customers"}]);
        let plan = json!({"kind": "plan", "sql": "SELECT 1", "database": t.db, "planJson": "{}", "tables": tables, "claudePath": fake.path()});
        let r = t.post("/claude/explain", plan).await;
        assert_eq!(r.log(), ["/* Asking Claude Code to explain the plan with the definitions of 2 tables */"]);
        r.expect();
        let prompt = fake.read("prompt");
        assert!(prompt.contains(&format!("Definition of {}.orders:", t.db)) && prompt.contains("CREATE TABLE `customers`"));
        assert!(t.post("/claude/explain", json!({"kind": "x", "sql": "y"})).await.expect_error().contains("Unknown kind"));
        assert!(t.post("/claude/explain", json!({"kind": "plan"})).await.expect_error().contains("no statement"));
    });
}
