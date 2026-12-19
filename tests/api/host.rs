//! The HTTP layer itself, saved sessions and connecting.

use crate::support::{TOKEN, TestApp, block_on, with_db};
use serde_json::json;

#[test]
fn api_requires_the_token_but_static_files_do_not() {
    block_on(async {
        let app = TestApp::start().await;
        let anon = reqwest::Client::new();
        let get = async |path: &str| anon.get(format!("{}{path}", app.base)).send().await.unwrap();
        assert_eq!(get("/api/sessions").await.status(), 401);
        assert_eq!(get("/api/sessions?token=wrong-token-123456").await.status(), 401);
        assert_eq!(get(&format!("/api/sessions?token={TOKEN}")).await.status(), 200);
        assert_eq!(get("/no-such-file.js").await.status(), 404);
        let index = get("/").await;
        let etag = index.headers()["etag"].clone();
        assert_eq!(index.headers()["cache-control"], "no-cache");
        assert!(index.text().await.unwrap().contains("<title>ZawSQL</title>"));
        assert!(get("/js/grid.js").await.text().await.unwrap().contains("export class Grid"));
        let again = anon.get(&app.base).header("If-None-Match", etag).send().await.unwrap();
        assert_eq!(again.status(), 304);
    });
}

#[test]
fn a_one_time_code_gives_out_the_token_once() {
    block_on(async {
        let app = TestApp::start().await;
        let boot = async |code: &str| app.http.post(format!("{}/boot", app.base)).header("X-Boot", code).send().await.unwrap();
        let url = app.app.launch_url(true);
        assert!(!url.contains(TOKEN));
        let code = url.split("#boot=").nth(1).unwrap();
        let first = boot(code).await;
        assert_eq!(first.status(), 200);
        assert!(first.text().await.unwrap().contains(TOKEN));
        assert_eq!(boot(code).await.status(), 401); // used up
        assert_eq!(boot("0123456789abcdef0123456789abcdef").await.status(), 401);
        assert_eq!(boot("").await.status(), 401);
    });
}

#[test]
fn sessions_crud_and_state_roundtrip() {
    block_on(async {
        let app = TestApp::start().await;
        let saved = app.post("/sessions", json!({"name": "Prod", "host": "db", "password": "x", "production": true})).await.expect();
        assert!(saved["hasPassword"] == true && saved["production"] == true);
        let list = app.get("/sessions").await.expect();
        assert_eq!((list.as_array().unwrap().len(), &list[0]["name"], &list[0]["password"]), (1, &json!("Prod"), &json!(null)));
        app.call("DELETE", &format!("/sessions/{}", saved["id"].as_str().unwrap()), None).await.expect();
        assert_eq!(app.get("/sessions").await.expect(), json!([]));
        app.call("PUT", "/state", Some(json!({"prefs": {"theme": "dark", "uiZoom": 120}}))).await.expect();
        assert_eq!(app.get("/state").await.expect()["prefs"]["theme"], "dark");
        assert!(app.app.launch_url(false).ends_with("&theme=dark"));
        assert_eq!(app.app.saved_zoom(), 120);
    });
}

#[test]
fn library_roundtrips_and_refuses_bad_or_outdated_documents() {
    block_on(async {
        let app = TestApp::start().await;
        assert_eq!(app.get("/library").await.expect(), json!(null)); // nothing saved yet
        let lib = |rev: i64| json!({"revision": rev, "queries": [{"name": "Report"}], "snippets": []});
        assert_eq!(app.call("PUT", "/library", Some(lib(0))).await.expect()["revision"], 1);
        assert_eq!(app.call("PUT", "/library", Some(lib(0))).await.code(), Some(9002));
        assert!(app.call("PUT", "/library", Some(json!({"queries": 1}))).await.expect_error().contains("queries"));
        assert_eq!(app.get("/library").await.expect()["queries"][0]["name"], "Report");
    });
}

#[test]
fn unknown_session_and_failed_connection_report_errors() {
    block_on(async {
        let app = TestApp::start().await;
        assert!(app.get("/s/nope/databases").await.expect_error().contains("not connected"));
        let r = app.post("/connect", json!({"profile": {"host": "127.0.0.1", "port": 1, "connectTimeout": 2}})).await;
        assert_eq!(r.code(), Some(1042), "{}", r.error());
    });
}

#[test]
fn connects_and_lists_databases() {
    with_db(async |t| {
        let info = t.get("/info").await.expect();
        assert_eq!((info["version"].as_str(), info["isMariaDb"].as_bool()), (Some(t.version.as_str()), Some(t.is_mariadb)));
        let dbs = t.get("/databases").await.expect();
        assert!(dbs.as_array().unwrap().contains(&json!(t.db)));
        let id = t.save_session(json!({"name": "filtered", "databases": format!("{}; nope", t.db.to_uppercase())})).await;
        let sid = t.connect(&id).await;
        assert_eq!(t.app.get(&format!("/s/{sid}/databases")).await.expect(), json!([t.db]));
        t.app.post(&format!("/s/{sid}/disconnect"), json!({})).await.expect();
        assert!(!t.app.get(&format!("/s/{sid}/databases")).await.ok());
    });
}
