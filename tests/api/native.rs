//! The native window's requests, without a window.

use crate::support::{TOKEN, TestApp, block_on};
use serde_json::json;

#[test]
fn file_dialogs_need_the_native_window_and_never_take_a_path() {
    block_on(async {
        let app = TestApp::start().await; // --no-browser: no window
        let error = app.post("/native/open", json!({"accept": ".sql", "multiple": false})).await.expect_error();
        assert!(error.contains("native window is not open"), "{error}");
        app.post("/native/save", json!({"ext": ".sql", "text": "x"})).await.expect_error();
        // Files are only handed out by the id of a dialog's answer.
        for id in ["C%3A%5CWindows%5Cwin.ini", "%2Fetc%2Fpasswd"] {
            let r = app.http.get(format!("{}/api/native/file/{id}", app.base)).header("X-Token", TOKEN).send().await.unwrap();
            assert_eq!(r.status(), 404);
        }
    });
}
