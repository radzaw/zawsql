//! Importing CSV and Excel files into tables.

use crate::support::{Reply, TOKEN, TestApp, TestDb, block_on, with_db};
use crate::xlsx::{Cell::*, workbook};
use encoding_rs::WINDOWS_1250;
use serde_json::{Value, json};

async fn try_upload(app: &TestApp, name: &str, bytes: &[u8]) -> Reply {
    let url = format!("{}/api/import/upload?name={name}", app.base);
    let req = app.http.post(url).header("X-Token", TOKEN).body(bytes.to_vec());
    Reply(req.send().await.unwrap().json().await.unwrap())
}

async fn upload(app: &TestApp, name: &str, bytes: &[u8]) -> String {
    try_upload(app, name, bytes).await.expect()["id"].as_str().unwrap().to_string()
}

async fn start_job(t: &TestDb, start: Value) -> String {
    t.post("/import/start", start).await.expect()["jobId"].as_str().unwrap().to_string()
}

async fn step(t: &TestDb, job: &str, rows: u32) -> Reply {
    t.post("/import/step", json!({"jobId": job, "rows": rows})).await
}

/// Runs an import to the end in small steps; returns the last step, every error and the log.
async fn run_import(t: &TestDb, start: Value) -> (Value, Vec<Value>, Vec<String>) {
    let s = t.post("/import/start", start).await;
    let mut log: Vec<String> = s.log().into_iter().map(String::from).collect();
    let job = s.expect()["jobId"].as_str().unwrap().to_string();
    let mut errors = vec![];
    for _ in 0..100 {
        let r = step(t, &job, 2).await;
        log.extend(r.log().into_iter().map(String::from));
        let r = r.expect();
        errors.extend(r["errors"].as_array().unwrap().clone());
        if r["done"] == true {
            return (r, errors, log);
        }
    }
    panic!("the import did not finish");
}

fn table(name: &str) -> String {
    format!("{name}_{}", &zawsql::util::new_id()[..6])
}

/// The columns a preview suggests, as the columns of a new table, and the mapping to them.
fn new_columns(preview: &Value) -> (Value, Value) {
    let columns = preview["columns"].as_array().unwrap();
    let create = columns.iter().map(|c| json!({"name": c["name"], "type": c["type"]})).collect();
    let mapping = columns.iter().enumerate().map(|(i, c)| json!({"source": i, "column": c["name"]})).collect();
    (create, mapping)
}

#[test]
fn csv_in_windows_1250_with_decimal_commas_and_dates_creates_a_table() {
    with_db(async |t| {
        let csv = "id;name;price;born;note\r\n1;Zażółć;12,50;31.12.1990;\r\n2;\"Gęślą; \"\"jaźń\"\"\nline 2\";3;01.02.2001;\\N\r\n3;Ann;1 000,25;15.06.1985;x\r\n";
        let file = upload(&t.app, "people.csv", &WINDOWS_1250.encode(csv).0).await;
        let source = json!({"encoding": "windows-1250", "delimiter": "", "quote": "\"", "header": true, "skipRows": 0});
        let p = t.app.post("/import/preview", json!({"fileId": file, "source": source, "decimalComma": true})).await.expect();
        assert_eq!((&p["totalRows"], &p["suggestedDateOrder"]), (&json!(3), &json!("DMY")));
        let (create, mapping) = new_columns(&p);
        assert_eq!(create[2]["type"], "DECIMAL(6,2)");

        let table = table("people");
        let start = json!({"fileId": file, "source": source, "db": t.db, "table": table, "create": create, "mapping": mapping,
                           "decimalComma": true, "dateOrder": "DMY"});
        let (last, errors, log) = run_import(t, start).await;
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!((&last["processed"], &last["affected"]), (&json!(3), &json!(3)));
        assert!(log.iter().any(|l| l.starts_with("CREATE TABLE")));
        assert!(log.contains(&format!("/* Importing 3 rows from people.csv into {}.{table} */", t.db)), "{log:?}");
        assert_eq!(log.last().unwrap(), "/* Import finished: 3 rows read, 3 affected, 0 errors, 0 warnings */");
        let name = t.scalar(&format!("SELECT name FROM `{table}` WHERE id = 2")).await;
        assert_eq!(name.as_deref(), Some("Gęślą; \"jaźń\"\nline 2"));
        let row = t.scalar(&format!("SELECT CONCAT(price, '|', born) FROM `{table}` WHERE id = 3")).await;
        assert_eq!(row.as_deref(), Some("1000.25|1985-06-15"));
        // \N is NULL; an empty cell in a text column is an empty string ("Empty cells: auto").
        let notes = t.scalar(&format!("SELECT CONCAT(SUM(note IS NULL), '/', SUM(note = '')) FROM `{table}`")).await;
        assert_eq!(notes.as_deref(), Some("1/1"));
        let data_type = format!(
            "SELECT DATA_TYPE FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{table}' AND COLUMN_NAME = 'id'"
        );
        assert_eq!(t.scalar(&data_type).await.as_deref(), Some("int"));
    });
}

#[test]
fn duplicate_keys_error_skip_replace_or_update() {
    with_db(async |t| {
        let table = table("stock");
        t.exec_root(&format!("CREATE TABLE `{table}` (sku VARCHAR(10) PRIMARY KEY, qty INT NOT NULL, note VARCHAR(20) DEFAULT 'old')")).await;
        t.exec_root(&format!("INSERT INTO `{table}` VALUES ('A', 1, 'keep'), ('B', 2, 'keep')")).await;
        let file = upload(&t.app, "stock.csv", b"sku,qty\nA,10\nC,30\nB,20\n").await;
        let start = |mode: &str, stop: bool| {
            json!({"fileId": file, "source": {"header": true}, "db": t.db, "table": table, "mode": mode, "stopOnError": stop,
                   "mapping": [{"source": 0, "column": "sku"}, {"source": 1, "column": "qty"}]})
        };
        let quantities = format!("SELECT GROUP_CONCAT(qty ORDER BY sku) FROM `{table}`");
        let with_notes = format!("SELECT GROUP_CONCAT(CONCAT(qty, ':', note) ORDER BY sku) FROM `{table}`");

        // Plain INSERT, continue on errors: duplicates are reported with their row number in the file.
        let (last, errors, _) = run_import(t, start("insert", false)).await;
        assert_eq!(last["errorCount"], 2);
        assert_eq!((&errors[0]["row"], &errors[1]["row"]), (&json!(2), &json!(4)));
        assert_eq!(errors[0]["code"], 1062);
        assert!(errors[0]["message"].as_str().unwrap().contains("Duplicate"));
        assert_eq!(t.scalar(&quantities).await.as_deref(), Some("1,2,30"));

        t.exec_root(&format!("DELETE FROM `{table}` WHERE sku = 'C'")).await;
        let (last, errors, _) = run_import(t, start("ignore", true)).await;
        assert_eq!((errors.len(), &last["affected"]), (0, &json!(1)));
        assert_eq!(t.scalar(&quantities).await.as_deref(), Some("1,2,30"));

        let (_, errors, _) = run_import(t, start("update", true)).await;
        assert!(errors.is_empty());
        assert_eq!(t.scalar(&with_notes).await.as_deref(), Some("10:keep,20:keep,30:old"));

        let (_, errors, _) = run_import(t, start("replace", true)).await;
        assert!(errors.is_empty());
        assert_eq!(t.scalar(&with_notes).await.as_deref(), Some("10:old,20:old,30:old")); // REPLACE re-creates rows
    });
}

#[test]
fn stop_on_error_keeps_earlier_rows_unless_all_or_nothing() {
    with_db(async |t| {
        let table = table("nums");
        t.exec_root(&format!("CREATE TABLE `{table}` (id INT PRIMARY KEY, v INT NOT NULL)")).await;
        let mut csv = String::from("id,v\n");
        for i in 1..=1200 {
            csv += &if i == 900 { format!("{i},\n") } else { format!("{i},{i}\n") }; // row 901: v NULL → error
        }
        let file = upload(&t.app, "nums.csv", csv.as_bytes()).await;
        let start = |transaction: bool| {
            json!({"fileId": file, "source": {"header": true}, "db": t.db, "table": table, "stopOnError": true,
                   "transaction": transaction, "truncate": transaction,
                   "mapping": [{"source": 0, "column": "id"}, {"source": 1, "column": "v"}]})
        };
        let count = format!("SELECT COUNT(*) FROM `{table}`");

        let job = start_job(t, start(false)).await;
        let r = step(t, &job, 5000).await.expect();
        assert_eq!((&r["failed"], &r["errors"][0]["row"]), (&json!(true), &json!(901)));
        assert_eq!(t.scalar(&count).await.as_deref(), Some("899"));

        let s = t.post("/import/start", start(true)).await;
        assert!(s.log().iter().any(|l| l.starts_with("DELETE FROM"))); // inside the transaction, not TRUNCATE
        let job = s.expect()["jobId"].as_str().unwrap().to_string();
        let r = step(t, &job, 5000).await;
        assert!(r.log().contains(&"ROLLBACK"));
        assert_eq!(r.expect()["rolledBack"], true);
        assert_eq!(t.scalar(&count).await.as_deref(), Some("899")); // untouched, delete rolled back too

        // Cancelling an all-or-nothing import rolls it back.
        let job = start_job(t, start(true)).await;
        step(t, &job, 100).await.expect();
        let cancelled = t.post("/import/cancel", json!({"jobId": job})).await;
        assert_eq!(cancelled.log(), ["/* Import cancelled */"]);
        cancelled.expect();
        assert_eq!(t.scalar(&count).await.as_deref(), Some("899"));
        assert!(step(t, &job, 100).await.expect_error().contains("no longer running"));
    });
}

#[test]
fn xlsx_import_dry_run_and_read_only_sessions() {
    with_db(async |t| {
        let book = workbook(&[(
            "Orders",
            &[
                &[Text("order no"), Text("placed"), Text("total"), Text("paid")],
                &[Num("1001"), Date("2024-05-06 10:15:00"), Num("99.95"), Bool(true)],
                &[Num("1002"), Date("2024-05-07"), Num("5"), Bool(false)],
            ],
        )]);
        let file = upload(&t.app, "orders.xlsx", &book).await;
        let p = t.app.post("/import/preview", json!({"fileId": file, "source": {"header": true}})).await.expect();
        assert_eq!(p["sheets"], json!(["Orders"]));
        let (create, mapping) = new_columns(&p);
        let columns = json!([
            {"name": "order no", "type": "INT"},
            {"name": "placed", "type": "DATETIME"},
            {"name": "total", "type": "DECIMAL(4,2)"},
            {"name": "paid", "type": "TINYINT(1)"},
        ]);
        assert_eq!(create, columns);

        let table = table("orders_x");
        let mut start = json!({"fileId": file, "source": {"header": true}, "db": t.db, "table": table, "create": create,
                               "mapping": mapping, "dryRun": true});
        let dry = t.post("/import/start", start.clone()).await.expect();
        assert!(dry["createSql"].as_str().unwrap().starts_with("CREATE TABLE"));
        assert!(dry["insertSql"].as_str().unwrap().contains("('1001', '2024-05-06 10:15:00', '99.95', '1')"));
        let exists = format!("SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{table}'");
        assert_eq!(t.scalar(&exists).await, None);

        let read_only = t.connect(&t.save_session(json!({"name": "RO import", "readOnly": true})).await).await;
        let refused = t.app.post(&format!("/s/{read_only}/import/start"), start.clone()).await;
        assert!(refused.expect_error().contains("read-only"));

        start["dryRun"] = json!(false);
        let (last, errors, _) = run_import(t, start).await;
        assert_eq!((errors.len(), &last["processed"]), (0, &json!(2)));
        let row = format!("SELECT CONCAT_WS('|', `order no`, placed, total, paid) FROM `{table}` ORDER BY 1 LIMIT 1");
        assert_eq!(t.scalar(&row).await.as_deref(), Some("1001|2024-05-06 10:15:00|99.95|1"));
        t.app.call("DELETE", &format!("/import/{file}"), None).await.expect();
        assert!(t.app.post("/import/preview", json!({"fileId": file})).await.expect_error().contains("gone"));
    });
}

#[test]
fn concurrent_steps_do_not_interleave_and_warnings_are_reported() {
    with_db(async |t| {
        let table = table("warn");
        t.exec_root(&format!("CREATE TABLE `{table}` (id INT PRIMARY KEY, v VARCHAR(3))")).await;
        let csv: String = (1..=30_000).map(|i| format!("{i},{}\n", if i == 1 { "longer" } else { "x" })).collect();
        let file = upload(&t.app, "warn.csv", csv.as_bytes()).await;
        let start = json!({"fileId": file, "source": {"header": false}, "db": t.db, "table": table, "mode": "ignore", "transaction": true,
                           "mapping": [{"source": 0, "column": "ID"}, {"source": 1, "column": "v"}]});
        let job = start_job(t, start).await;
        let first = step(t, &job, 500).await.expect();
        assert_eq!((&first["warnings"], &first["warningSamples"][0]["row"]), (&json!(1), &json!(1)));
        assert_eq!(first["warningSamples"][0]["code"], "1265");
        let (a, b) = tokio::join!(step(t, &job, 100_000), step(t, &job, 100_000));
        let (ok, busy) = if a.ok() { (a, b) } else { (b, a) };
        assert_eq!(busy.expect_error(), "The import is busy.");
        assert_eq!(ok.expect()["processed"], 30_000);
        assert_eq!(t.scalar(&format!("SELECT COUNT(*) FROM `{table}`")).await.as_deref(), Some("30000"));
    });
}

#[test]
fn uploads_may_be_larger_than_other_requests_but_not_any_file() {
    block_on(async {
        let app = TestApp::start().await;
        let big = vec![b'x'; 257 << 20];
        let f = try_upload(&app, "big.csv", &big).await.expect();
        assert_eq!((&f["size"], &f["kind"], &f["encodings"][0]), (&json!(257 << 20), &json!("csv"), &json!("utf-8")));
        assert!(try_upload(&app, "old.xls", b"\xd0\xcf\x11\xe0").await.expect_error().contains("Old Excel .xls files"));
        assert!(try_upload(&app, "x.zip", b"PK\x03\x04").await.expect_error().contains("ZIP archive"));
        assert!(app.post("/import/preview", json!({"fileId": "nope"})).await.expect_error().contains("choose it again"));
    });
}
