//! End-to-end tests: spawn the real `storm-mcp` binary, speak JSON-RPC over
//! stdio, and check what actually happens on disk.

use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A temp workspace plus a running server rooted at it.
struct Harness {
    root: PathBuf,
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Harness {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "storm_it_{}_{}_{}",
            std::process::id(),
            nanos,
            n
        ));
        fs::create_dir_all(&root).unwrap();
        // Canonicalize so assertions match what the server sees (e.g. macOS /var symlink).
        let root = fs::canonicalize(&root).unwrap();
        Self::with_root(root)
    }

    fn with_root(root: PathBuf) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_storm-mcp"))
            .arg(&root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to spawn storm-mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            root,
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    fn write(&self, rel: &str, content: &str) -> PathBuf {
        let p = self.root.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, content).unwrap();
        p
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.root.join(rel)).unwrap()
    }

    /// Send a raw line and read exactly one response line.
    fn raw(&mut self, line: &str) -> Value {
        writeln!(self.stdin, "{}", line).unwrap();
        self.stdin.flush().unwrap();
        let mut buf = String::new();
        let n = self.stdout.read_line(&mut buf).unwrap();
        assert!(n > 0, "server closed stdout unexpectedly");
        serde_json::from_str(buf.trim()).expect("server wrote invalid JSON")
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let resp = self.raw(&req.to_string());
        assert_eq!(resp["id"], json!(id), "response id must echo request id");
        resp
    }

    /// Call a tool, returning the JSON-RPC `result` object.
    fn call(&mut self, name: &str, args: Value) -> Value {
        let resp = self.rpc("tools/call", json!({"name": name, "arguments": args}));
        assert!(
            resp.get("error").is_none(),
            "unexpected JSON-RPC error: {resp}"
        );
        resp["result"].clone()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn is_error(result: &Value) -> bool {
    result.get("isError").and_then(|v| v.as_bool()).unwrap_or(false)
}

fn text(result: &Value) -> String {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn text_json(result: &Value) -> Value {
    serde_json::from_str(&text(result)).expect("tool text should be JSON")
}

/// Names of all entries (including hidden temp files) directly under `dir`.
fn dir_entries(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    v.sort();
    v
}

const FILE_A: &str = "pub fn a() -> i32 { 1 }\n";
const FILE_B: &str = "pub fn b() -> i32 { 2 }\n";

// ---------------------------------------------------------------------------
// Protocol
// ---------------------------------------------------------------------------

#[test]
fn initialize_ping_and_tool_list() {
    let mut h = Harness::new();

    let init = h.rpc("initialize", json!({}));
    assert_eq!(init["result"]["serverInfo"]["name"], "storm-mcp");
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");

    let ping = h.rpc("ping", json!({}));
    assert_eq!(ping["result"], json!({}));

    let list = h.rpc("tools/list", json!({}));
    let names: Vec<String> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names.len(), 23, "tool count changed: {names:?}");
    for expected in [
        "storm_edit_tx",
        "storm_edit_batch",
        "storm_edit_symbol",
        "storm_create_file",
        "storm_delete_file",
        "storm_rename_file",
        "storm_list_files",
        "storm_git_status",
        "storm_project_info",
        "storm_undo",
        "storm_pack_context",
        "storm_search_code",
        "storm_read_slice",
    ] {
        assert!(names.iter().any(|n| n == expected), "missing {expected}");
    }
}

#[test]
fn malformed_json_and_unknown_method_get_jsonrpc_errors() {
    let mut h = Harness::new();

    let bad = h.raw("{ this is not json");
    assert_eq!(bad["error"]["code"], -32700);

    let unknown = h.rpc("does/not/exist", json!({}));
    assert_eq!(unknown["error"]["code"], -32601);

    // Server must still be alive and answering after both errors.
    let ping = h.rpc("ping", json!({}));
    assert!(ping.get("error").is_none());
}

#[test]
fn unknown_tool_and_missing_args_are_tool_errors() {
    let mut h = Harness::new();

    let r = h.call("storm_no_such_tool", json!({}));
    assert!(is_error(&r));
    assert!(text(&r).contains("Unknown tool"));

    let r = h.call("storm_edit_tx", json!({"filePath": "a.rs"}));
    assert!(is_error(&r));
    assert!(text(&r).contains("Missing required argument"));

    let r = h.call("storm_run_check", json!({"preset": "rm_rf_everything"}));
    assert!(is_error(&r));
    assert!(text(&r).contains("Unsupported preset"));
}

// ---------------------------------------------------------------------------
// storm_edit_tx: commit and rollback
// ---------------------------------------------------------------------------

#[test]
fn edit_tx_commits_valid_edit_and_leaves_no_temp_files() {
    let mut h = Harness::new();
    h.write("a.rs", FILE_A);
    let before = dir_entries(&h.root);

    let r = h.call(
        "storm_edit_tx",
        json!({"filePath": "a.rs", "oldText": "{ 1 }", "newText": "{ 42 }"}),
    );
    assert!(!is_error(&r), "{}", text(&r));
    let res = text_json(&r);
    assert_eq!(res["committed"].as_bool(), Some(true));
    assert_eq!(res["rolled_back"].as_bool(), Some(false));

    assert_eq!(h.read("a.rs"), "pub fn a() -> i32 { 42 }\n");
    assert_eq!(dir_entries(&h.root), before, "temp file left behind");
}

#[test]
fn edit_tx_rolls_back_syntax_breaking_edit_without_touching_disk() {
    let mut h = Harness::new();
    let p = h.write("a.rs", FILE_A);
    let mtime_before = fs::metadata(&p).unwrap().modified().unwrap();

    let r = h.call(
        "storm_edit_tx",
        json!({"filePath": "a.rs", "oldText": "{ 1 }", "newText": "{ 1 "}),
    );
    assert!(is_error(&r));
    let res = text_json(&r);
    assert_eq!(res["committed"].as_bool(), Some(false));
    assert_eq!(res["rolled_back"].as_bool(), Some(true));
    assert!(!res["syntax_errors"].as_array().unwrap().is_empty());

    assert_eq!(h.read("a.rs"), FILE_A, "file content must be unchanged");
    assert_eq!(
        fs::metadata(&p).unwrap().modified().unwrap(),
        mtime_before,
        "file must not even be rewritten"
    );
}

#[test]
fn edit_tx_with_verify_syntax_false_allows_broken_edit() {
    let mut h = Harness::new();
    h.write("a.rs", FILE_A);

    let r = h.call(
        "storm_edit_tx",
        json!({"filePath": "a.rs", "oldText": "{ 1 }", "newText": "{ 1 ", "verifySyntax": false}),
    );
    assert!(!is_error(&r), "{}", text(&r));
    assert_eq!(h.read("a.rs"), "pub fn a() -> i32 { 1 \n");
}

#[test]
fn edit_tx_old_text_not_found_changes_nothing() {
    let mut h = Harness::new();
    h.write("a.rs", FILE_A);

    let r = h.call(
        "storm_edit_tx",
        json!({"filePath": "a.rs", "oldText": "does not occur", "newText": "x"}),
    );
    assert!(is_error(&r));
    assert_eq!(h.read("a.rs"), FILE_A);
}

#[test]
fn edit_tx_only_rejects_new_errors_in_already_broken_file() {
    let mut h = Harness::new();
    let broken = "pub fn ok() -> i32 { 1 }\npub fn bad( {\n";
    h.write("a.rs", broken);

    // Unrelated, valid edit in a file that was already broken: must commit.
    let r = h.call(
        "storm_edit_tx",
        json!({"filePath": "a.rs", "oldText": "{ 1 }", "newText": "{ 2 }"}),
    );
    assert!(!is_error(&r), "{}", text(&r));
    assert!(h.read("a.rs").contains("{ 2 }"));
}

// ---------------------------------------------------------------------------
// storm_edit_batch: all or nothing
// ---------------------------------------------------------------------------

#[test]
fn edit_batch_commits_all_files_when_all_valid() {
    let mut h = Harness::new();
    h.write("a.rs", FILE_A);
    h.write("b.rs", FILE_B);

    let r = h.call(
        "storm_edit_batch",
        json!({"edits": [
            {"filePath": "a.rs", "oldText": "{ 1 }", "newText": "{ 10 }"},
            {"filePath": "b.rs", "oldText": "{ 2 }", "newText": "{ 20 }"}
        ]}),
    );
    assert!(!is_error(&r), "{}", text(&r));
    let res = text_json(&r);
    assert_eq!(res["committed"].as_bool(), Some(true));
    assert_eq!(res["files_modified"], 2);
    assert!(h.read("a.rs").contains("{ 10 }"));
    assert!(h.read("b.rs").contains("{ 20 }"));
}

#[test]
fn edit_batch_rolls_back_every_file_if_one_edit_is_invalid() {
    let mut h = Harness::new();
    h.write("a.rs", FILE_A);
    h.write("b.rs", FILE_B);
    let before = dir_entries(&h.root);

    let r = h.call(
        "storm_edit_batch",
        json!({"edits": [
            {"filePath": "a.rs", "oldText": "{ 1 }", "newText": "{ 10 }"},
            {"filePath": "b.rs", "oldText": "{ 2 }", "newText": "{ 2 "}
        ]}),
    );
    assert!(is_error(&r));
    let res = text_json(&r);
    assert_eq!(res["committed"].as_bool(), Some(false));
    assert_eq!(res["rolled_back"].as_bool(), Some(true));

    // The valid first edit must NOT have landed.
    assert_eq!(h.read("a.rs"), FILE_A);
    assert_eq!(h.read("b.rs"), FILE_B);
    assert_eq!(dir_entries(&h.root), before);
}

#[test]
fn edit_batch_rolls_back_if_one_old_text_is_missing() {
    let mut h = Harness::new();
    h.write("a.rs", FILE_A);
    h.write("b.rs", FILE_B);

    let r = h.call(
        "storm_edit_batch",
        json!({"edits": [
            {"filePath": "a.rs", "oldText": "{ 1 }", "newText": "{ 10 }"},
            {"filePath": "b.rs", "oldText": "nope", "newText": "{ 20 }"}
        ]}),
    );
    assert!(is_error(&r));
    assert_eq!(h.read("a.rs"), FILE_A);
    assert_eq!(h.read("b.rs"), FILE_B);
}

#[test]
fn edit_batch_rejects_whole_batch_if_any_path_escapes_root() {
    let mut h = Harness::new();
    h.write("a.rs", FILE_A);

    let r = h.call(
        "storm_edit_batch",
        json!({"edits": [
            {"filePath": "a.rs", "oldText": "{ 1 }", "newText": "{ 10 }"},
            {"filePath": "../evil.rs", "oldText": "x", "newText": "y"}
        ]}),
    );
    assert!(is_error(&r));
    assert_eq!(h.read("a.rs"), FILE_A);
}

// ---------------------------------------------------------------------------
// storm_edit_symbol
// ---------------------------------------------------------------------------

const GREET: &str = "pub fn greet() -> &'static str {\n    \"hi\"\n}\n\npub fn other() -> i32 { 7 }\n";

#[test]
fn edit_symbol_replaces_only_the_named_symbol() {
    let mut h = Harness::new();
    h.write("g.rs", GREET);

    let r = h.call(
        "storm_edit_symbol",
        json!({
            "filePath": "g.rs",
            "symbolName": "greet",
            "newSource": "pub fn greet() -> &'static str { \"hello\" }"
        }),
    );
    assert!(!is_error(&r), "{}", text(&r));
    let after = h.read("g.rs");
    assert!(after.contains("\"hello\""));
    assert!(!after.contains("\"hi\""));
    assert!(after.contains("pub fn other() -> i32 { 7 }"), "neighbour changed");
}

#[test]
fn edit_symbol_rolls_back_broken_source() {
    let mut h = Harness::new();
    h.write("g.rs", GREET);

    let r = h.call(
        "storm_edit_symbol",
        json!({
            "filePath": "g.rs",
            "symbolName": "greet",
            "newSource": "pub fn greet( { broken"
        }),
    );
    assert!(is_error(&r));
    assert_eq!(h.read("g.rs"), GREET);
}

#[test]
fn edit_symbol_unknown_symbol_is_an_error_and_changes_nothing() {
    let mut h = Harness::new();
    h.write("g.rs", GREET);

    let r = h.call(
        "storm_edit_symbol",
        json!({"filePath": "g.rs", "symbolName": "nonexistent", "newSource": "fn x() {}"}),
    );
    assert!(is_error(&r));
    assert!(text(&r).contains("not found"));
    assert_eq!(h.read("g.rs"), GREET);
}

// ---------------------------------------------------------------------------
// Path confinement
// ---------------------------------------------------------------------------

#[test]
fn dotdot_paths_are_rejected_for_read_and_write() {
    let mut h = Harness::new();
    h.write("a.rs", FILE_A);
    let outside = h.root.parent().unwrap().join("storm_it_outside_target.rs");
    let _ = fs::remove_file(&outside);

    let r = h.call("storm_read_slice", json!({"filePath": "../etc/passwd"}));
    assert!(is_error(&r));
    assert!(text(&r).contains("Path traversal"));

    let r = h.call(
        "storm_edit_tx",
        json!({"filePath": "../storm_it_outside_target.rs", "oldText": "", "newText": "fn x() {}"}),
    );
    assert!(is_error(&r));
    assert!(!outside.exists(), "server wrote outside the workspace root");
}

#[test]
fn absolute_path_outside_root_is_rejected() {
    let mut h = Harness::new();
    let outside_dir = std::env::temp_dir().join(format!("storm_it_abs_{}", std::process::id()));
    fs::create_dir_all(&outside_dir).unwrap();
    let secret = outside_dir.join("secret.rs");
    fs::write(&secret, "pub fn secret() {}\n").unwrap();

    let r = h.call(
        "storm_read_slice",
        json!({"filePath": secret.display().to_string()}),
    );
    assert!(is_error(&r));
    assert!(text(&r).contains("Security violation"));

    let r = h.call(
        "storm_edit_tx",
        json!({"filePath": secret.display().to_string(), "oldText": "secret", "newText": "pwned"}),
    );
    assert!(is_error(&r));
    assert_eq!(fs::read_to_string(&secret).unwrap(), "pub fn secret() {}\n");

    let _ = fs::remove_dir_all(&outside_dir);
}

#[cfg(unix)]
#[test]
fn symlink_pointing_outside_root_is_rejected() {
    let mut h = Harness::new();
    let outside_dir = std::env::temp_dir().join(format!("storm_it_link_{}", std::process::id()));
    fs::create_dir_all(&outside_dir).unwrap();
    let target = outside_dir.join("t.rs");
    fs::write(&target, "pub fn t() {}\n").unwrap();
    std::os::unix::fs::symlink(&target, h.root.join("link.rs")).unwrap();

    let r = h.call("storm_read_slice", json!({"filePath": "link.rs"}));
    assert!(is_error(&r));
    assert!(text(&r).contains("Security violation"));

    let r = h.call(
        "storm_edit_tx",
        json!({"filePath": "link.rs", "oldText": "t()", "newText": "u()"}),
    );
    assert!(is_error(&r));
    assert_eq!(fs::read_to_string(&target).unwrap(), "pub fn t() {}\n");

    let _ = fs::remove_dir_all(&outside_dir);
}

// ---------------------------------------------------------------------------
// Read-only tools
// ---------------------------------------------------------------------------

#[test]
fn read_slice_returns_numbered_lines() {
    let mut h = Harness::new();
    h.write("l.rs", "// one\n// two\n// three\n// four\n");

    let r = h.call(
        "storm_read_slice",
        json!({"filePath": "l.rs", "startLine": 2, "lineCount": 2}),
    );
    assert!(!is_error(&r));
    let res = text_json(&r);
    assert_eq!(res["startLine"], 2);
    assert_eq!(res["endLine"], 3);
    assert_eq!(res["totalLines"], 4);
    let content = res["content"].as_str().unwrap();
    assert!(content.contains("// two") && content.contains("// three"));
    assert!(!content.contains("// one") && !content.contains("// four"));
}

#[test]
fn find_symbol_and_verify_syntax_report_correctly() {
    let mut h = Harness::new();
    h.write("good.rs", "pub fn alpha_fn() -> i32 { 1 }\n");
    h.write("bad.rs", "pub fn beta_fn( {\n");

    let r = h.call("storm_find_symbol", json!({"query": "alpha"}));
    let res = text_json(&r);
    assert_eq!(res["count"], 1);
    assert_eq!(res["matches"][0]["file"], "good.rs");

    let r = h.call("storm_verify_syntax", json!({"filePath": "good.rs"}));
    assert_eq!(text_json(&r)["valid"].as_bool(), Some(true));

    let r = h.call("storm_verify_syntax", json!({"filePath": "bad.rs"}));
    assert_eq!(text_json(&r)["valid"].as_bool(), Some(false));

    let r = h.call("storm_verify_syntax", json!({}));
    let res = text_json(&r);
    assert_eq!(res["valid"].as_bool(), Some(false));
    assert_eq!(res["brokenFiles"].as_array().unwrap().len(), 1);
}

#[test]
fn workspace_map_counts_files_and_ignores_target_dir() {
    let mut h = Harness::new();
    h.write("src/a.rs", FILE_A);
    h.write("src/b.rs", FILE_B);
    h.write("target/junk.rs", "pub fn junk() {}\n");

    let r = h.call("storm_workspace_map", json!({}));
    let res = text_json(&r);
    assert_eq!(res["indexedFiles"], 2, "target/ must be ignored: {res}");
}

#[test]
fn index_picks_up_files_created_after_startup() {
    let mut h = Harness::new();
    h.write("a.rs", FILE_A);
    let r = h.call("storm_workspace_map", json!({}));
    assert_eq!(text_json(&r)["indexedFiles"], 1);

    h.write("late.rs", "pub fn late() {}\n");
    let r = h.call("storm_find_symbol", json!({"query": "late"}));
    assert_eq!(text_json(&r)["count"], 1);
}

#[test]
fn pack_context_respects_budget_and_includes_seed() {
    let mut h = Harness::new();
    h.write("main.rs", "use crate::util;\nuse crate::net;\npub fn run() { util::help(); }\n");
    h.write("util.rs", "pub fn help() -> i32 { 1 }\n");
    h.write("net.rs", "pub fn connect() -> i32 { 2 }\n");
    for i in 0..20 {
        h.write(
            &format!("noise{i}.rs"),
            &format!("pub fn noise_{i}() -> i32 {{ {i} }}\n"),
        );
    }

    let r = h.call(
        "storm_pack_context",
        json!({"targetFile": "main.rs", "budgetTokens": 256}),
    );
    assert!(!is_error(&r), "{}", text(&r));
    let res = text_json(&r);
    assert_eq!(res["seed_file"], "main.rs");
    assert!(
        res["used_tokens"].as_u64().unwrap() <= res["budget_tokens"].as_u64().unwrap(),
        "packed more tokens than budget: {res}"
    );
    let files: Vec<&str> = res["slices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["file"].as_str().unwrap())
        .collect();
    assert!(files.contains(&"main.rs"), "seed missing from pack: {files:?}");
}

#[test]
fn set_workspace_switches_root_and_rejects_missing_dir() {
    let mut h = Harness::new();
    h.write("a.rs", FILE_A);

    let r = h.call("storm_set_workspace", json!({"path": "/definitely/not/a/dir"}));
    assert!(is_error(&r));

    let other = h.root.join("sub");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("x.rs"), "pub fn x() {}\n").unwrap();
    fs::write(other.join("y.rs"), "pub fn y() {}\n").unwrap();
    let r = h.call(
        "storm_set_workspace",
        json!({"path": other.display().to_string()}),
    );
    assert!(!is_error(&r));
    assert_eq!(text_json(&r)["indexedFiles"], 2);
}

// ---------------------------------------------------------------------------
// v0.4.0: Semantic Gate (verify="check") & Edit Journal (storm_undo)
// ---------------------------------------------------------------------------

#[test]
fn edit_tx_semantic_gate_rolls_back_type_error_and_commits_valid_rust() {
    let mut h = Harness::new();
    h.write(
        "Cargo.toml",
        "[package]\nname = \"tiny_gate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    let orig = "pub fn add_one(x: i32) -> i32 { x + 1 }\n";
    h.write("src/lib.rs", orig);

    // Syntactically valid Rust, but type-broken (`&str` returned for `i32`).
    let bad = h.call(
        "storm_edit_tx",
        json!({
            "filePath": "src/lib.rs",
            "oldText": "{ x + 1 }",
            "newText": "{ \"type_error\" }",
            "verify": "check"
        }),
    );
    assert!(is_error(&bad), "semantic gate must reject type error: {}", text(&bad));
    let bad_res = text_json(&bad);
    assert_eq!(bad_res["committed"].as_bool(), Some(false));
    assert_eq!(bad_res["rolled_back"].as_bool(), Some(true));
    assert!(bad_res["message"].as_str().unwrap().contains("SEMANTIC ROLLBACK"));
    assert_eq!(h.read("src/lib.rs"), orig, "disk must be restored after semantic rollback");

    // Valid edit passes both Tree-Sitter and `cargo check`.
    let ok = h.call(
        "storm_edit_tx",
        json!({
            "filePath": "src/lib.rs",
            "oldText": "{ x + 1 }",
            "newText": "{ x + 2 }",
            "verify": "check"
        }),
    );
    assert!(!is_error(&ok), "{}", text(&ok));
    let ok_res = text_json(&ok);
    assert_eq!(ok_res["committed"].as_bool(), Some(true));
    assert!(ok_res["tx_id"].as_str().is_some());
    assert_eq!(h.read("src/lib.rs"), "pub fn add_one(x: i32) -> i32 { x + 2 }\n");
}

#[test]
fn storm_undo_reverts_last_committed_transaction_and_handles_empty_journal() {
    let mut h = Harness::new();
    h.write("a.rs", FILE_A);

    let r = h.call(
        "storm_edit_tx",
        json!({"filePath": "a.rs", "oldText": "{ 1 }", "newText": "{ 99 }"}),
    );
    assert!(!is_error(&r), "{}", text(&r));
    let tx_id = text_json(&r)["tx_id"].as_str().unwrap().to_string();
    assert_eq!(h.read("a.rs"), "pub fn a() -> i32 { 99 }\n");

    let u = h.call("storm_undo", json!({"txId": tx_id}));
    assert!(!is_error(&u), "{}", text(&u));
    let u_res = text_json(&u);
    assert_eq!(u_res["undone"].as_bool(), Some(true));
    assert_eq!(u_res["files_restored"], 1);
    assert_eq!(h.read("a.rs"), FILE_A);

    let empty = h.call("storm_undo", json!({}));
    assert!(is_error(&empty));
}

#[test]
fn edit_batch_undo_restores_all_files_atomically() {
    let mut h = Harness::new();
    h.write("a.rs", FILE_A);
    h.write("b.rs", FILE_B);

    let r = h.call(
        "storm_edit_batch",
        json!({"edits": [
            {"filePath": "a.rs", "oldText": "{ 1 }", "newText": "{ 11 }"},
            {"filePath": "b.rs", "oldText": "{ 2 }", "newText": "{ 22 }"}
        ]}),
    );
    assert!(!is_error(&r), "{}", text(&r));
    assert!(h.read("a.rs").contains("{ 11 }"));
    assert!(h.read("b.rs").contains("{ 22 }"));

    let u = h.call("storm_undo", json!({}));
    assert!(!is_error(&u), "{}", text(&u));
    let u_res = text_json(&u);
    assert_eq!(u_res["undone"].as_bool(), Some(true));
    assert_eq!(u_res["files_restored"], 2);
    assert_eq!(h.read("a.rs"), FILE_A);
    assert_eq!(h.read("b.rs"), FILE_B);
}

#[test]
fn real_process_crash_recovery_multi_restart_undo_and_corrupt_wal_guard() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let base = std::env::temp_dir().join(format!(
        "storm_v093_e2e_wal_{}_{}_{}",
        std::process::id(),
        nanos,
        n
    ));
    let ws = base.join("ws");
    let state = base.join("state");
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&state).unwrap();
    let ws = fs::canonicalize(&ws).unwrap();
    let target = ws.join("a.rs");
    fs::write(&target, "pub fn a() -> i32 { 1 }\n").unwrap();

    let spawn_server = |ws_dir: &Path, state_dir: &Path| -> (Child, ChildStdin, BufReader<ChildStdout>) {
        let mut child = Command::new(env!("CARGO_BIN_EXE_storm-mcp"))
            .arg(ws_dir)
            .env("XDG_STATE_HOME", state_dir)
            .env("LOCALAPPDATA", state_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to spawn storm-mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        (child, stdin, stdout)
    };

    let call_tool = |stdin: &mut ChildStdin, stdout: &mut BufReader<ChildStdout>, id: u64, name: &str, args: Value| -> Value {
        let req = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": args}});
        writeln!(stdin, "{}", req).unwrap();
        stdin.flush().unwrap();
        let mut buf = String::new();
        let read_n = stdout.read_line(&mut buf).unwrap();
        assert!(read_n > 0, "server closed stdout unexpectedly");
        let resp: Value = serde_json::from_str(buf.trim()).unwrap();
        resp["result"].clone()
    };

    // Phase 1: Two edits in process #1, then hard-kill the process.
    {
        let (mut child, mut stdin, mut stdout) = spawn_server(&ws, &state);
        let r1 = call_tool(
            &mut stdin,
            &mut stdout,
            1,
            "storm_edit_tx",
            json!({"filePath": "a.rs", "oldText": "{ 1 }", "newText": "{ 2 }"}),
        );
        assert!(!is_error(&r1), "{}", text(&r1));
        let r2 = call_tool(
            &mut stdin,
            &mut stdout,
            2,
            "storm_edit_tx",
            json!({"filePath": "a.rs", "oldText": "{ 2 }", "newText": "{ 3 }"}),
        );
        assert!(!is_error(&r2), "{}", text(&r2));
        assert_eq!(fs::read_to_string(&target).unwrap(), "pub fn a() -> i32 { 3 }\n");
        let _ = child.kill();
        let _ = child.wait();
    }

    // Phase 2: Fresh process #2 performs multi-step LIFO undo across restart.
    {
        let (mut child, mut stdin, mut stdout) = spawn_server(&ws, &state);
        let u2 = call_tool(&mut stdin, &mut stdout, 1, "storm_undo", json!({}));
        assert!(!is_error(&u2), "{}", text(&u2));
        assert_eq!(fs::read_to_string(&target).unwrap(), "pub fn a() -> i32 { 2 }\n");

        let u1 = call_tool(&mut stdin, &mut stdout, 2, "storm_undo", json!({}));
        assert!(!is_error(&u1), "{}", text(&u1));
        assert_eq!(fs::read_to_string(&target).unwrap(), "pub fn a() -> i32 { 1 }\n");
        let _ = child.kill();
        let _ = child.wait();
    }

    // Locate the exact WAL file created by storm-mcp inside the isolated state directory.
    let journals_dir = state.join("storm-mcp").join("journals");
    let wal_file = fs::read_dir(&journals_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
        .expect("expected storm-mcp to create a per-workspace WAL json file");

    // Phase 3: Inject an incomplete Prepared transaction + torn file on disk, then spawn
    // real storm-mcp process #3 and verify automatic startup crash recovery.
    {
        let mut j = storm_editor::EditJournal::with_storage(wal_file.clone());
        let snap = storm_editor::JournalFileSnapshot::present_from_disk(target.clone()).unwrap();
        let _tx = j.prepare("storm_edit_tx", vec![snap]).unwrap();
        fs::write(&target, "pub fn a() -> i32 { 777 /* crashed mid-tx */ }\n").unwrap();
    }
    {
        let (mut child, mut stdin, mut stdout) = spawn_server(&ws, &state);
        let req = json!({"jsonrpc": "2.0", "id": 1, "method": "ping", "params": {}});
        writeln!(stdin, "{}", req).unwrap();
        stdin.flush().unwrap();
        let mut buf = String::new();
        stdout.read_line(&mut buf).unwrap();
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "pub fn a() -> i32 { 1 }\n",
            "real storm-mcp startup must recover crashed Prepared transaction automatically"
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    // Phase 4: Corrupt the WAL file on disk and verify real storm-mcp process #4 fails
    // closed on writes without overwriting the corrupted WAL file.
    let corrupt_payload = b"{ broken wal json";
    fs::write(&wal_file, corrupt_payload).unwrap();
    {
        let (mut child, mut stdin, mut stdout) = spawn_server(&ws, &state);
        let r = call_tool(
            &mut stdin,
            &mut stdout,
            1,
            "storm_edit_tx",
            json!({"filePath": "a.rs", "oldText": "{ 1 }", "newText": "{ 42 }"}),
        );
        assert!(is_error(&r), "edit must fail closed when WAL is corrupted");
        assert!(
            text(&r).contains("Corrupted WAL"),
            "unexpected error: {}",
            text(&r)
        );
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "pub fn a() -> i32 { 1 }\n",
            "workspace file must remain untouched when WAL is corrupted"
        );
        assert_eq!(
            fs::read(&wal_file).unwrap(),
            corrupt_payload,
            "corrupted WAL file must be preserved untouched on disk"
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    let _ = fs::remove_dir_all(&base);
}
