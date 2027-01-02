//! Activity-log text is cut to a fixed length; a multi-byte character on the
//! cut must not panic.

use serde_json::json;

use infigraph_mcp::tools::helpers::log_activity;
use infigraph_mcp::tools::session::append_activity_log;

#[test]
fn activity_log_cuts_long_args_at_char_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_str().unwrap();

    // 2-byte chars after "a": byte 120 falls inside one.
    let query = format!("a{}", "é".repeat(100));
    log_activity("search", &json!({"path": path, "query": query}));

    // The stored arg is cut at byte 119, and the preview of `{"query":"a…`
    // is cut again at byte 80, which also falls inside a character.
    let mut out = String::new();
    append_activity_log(&mut out, path);
    assert!(
        out.contains(&format!("{{\"query\":\"a{}\n", "é".repeat(34))),
        "{out}"
    );
}
