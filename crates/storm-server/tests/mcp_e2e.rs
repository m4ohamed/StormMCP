use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn make_temp_workspace(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "storm_mcp_e2e_{}_{}",
        name,
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src")).expect("create temp workspace src dir");
    dir
}

fn run_mcp_session(workspace: &Path, requests: &[Value]) -> Vec<Value> {
    let bin = env!("CARGO_BIN_EXE_storm-mcp");
    let mut child = Command::new(bin)
        .arg(workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn storm-mcp binary");

    if let Some(mut stdin) = child.stdin.take() {
        for req in requests {
            let line = serde_json::to_string(req).expect("serialize JSON-RPC request");
            writeln!(stdin, "{}", line).expect("write JSON-RPC line");
        }
    }

    let output = child.wait_with_output().expect("wait for storm-mcp");
    assert!(
        output.status.success(),
        "storm-mcp exited with non-zero status {:?}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).expect("valid JSON-RPC response line"))
        .collect()
}

fn tool_call_req(id: u64, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": arguments
        }
    })
}

fn parse_tool_payload(resp: &Value) -> Value {
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("tool response content[0].text");
    serde_json::from_str(text).expect("tool payload should be valid JSON")
}

#[test]
fn e2e_initialize_tools_resources_prompts_and_error_handling() {
    let ws = make_temp_workspace("protocol");
    fs::write(ws.join("src/lib.rs"), "pub fn ping_ok() -> bool { true }\n").unwrap();

    let responses = run_mcp_session(
        &ws,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": { "name": "e2e", "version": "1.0" }
                }
            }),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }),
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }),
            json!({ "jsonrpc": "2.0", "id": 4, "method": "resources/list" }),
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "resources/read",
                "params": { "uri": "storm://workspace/summary" }
            }),
            json!({ "jsonrpc": "2.0", "id": 6, "method": "prompts/list" }),
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "prompts/get",
                "params": {
                    "name": "storm_safe_refactor",
                    "arguments": { "targetFile": "src/lib.rs" }
                }
            }),
            json!({ "jsonrpc": "2.0", "id": 8, "method": "unknown/method" }),
        ],
    );

    assert_eq!(responses.len(), 8);
    assert_eq!(responses[0]["result"]["protocolVersion"].as_str(), Some("2025-03-26"));
    assert_eq!(
        responses[0]["result"]["serverInfo"]["version"].as_str(),
        Some(env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(responses[1]["id"].as_i64(), Some(2));
    assert_eq!(responses[2]["result"]["tools"].as_array().unwrap().len(), 23);
    assert!(!responses[3]["result"]["resources"].as_array().unwrap().is_empty());
    assert!(responses[4]["result"]["contents"][0]["text"]
        .as_str()
        .unwrap()
        .contains("indexedFiles"));
    assert!(!responses[5]["result"]["prompts"].as_array().unwrap().is_empty());
    assert!(responses[6]["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap()
        .contains("src/lib.rs"));
    assert_eq!(responses[7]["error"]["code"].as_i64(), Some(-32601));

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn e2e_file_tools_cannot_read_or_mutate_vcs_metadata() {
    let ws = make_temp_workspace("vcs_metadata");
    fs::create_dir_all(ws.join(".git")).unwrap();
    fs::write(ws.join(".git/config"), "[core]\\nrepositoryformatversion = 0\\n").unwrap();
    fs::write(ws.join(".git/HEAD"), "ref: refs/heads/main\\n").unwrap();
    fs::write(ws.join(".gitignore"), "target/\\n").unwrap();

    let responses = run_mcp_session(
        &ws,
        &[
            tool_call_req(1, "storm_read_slice", json!({
                "filePath": ".git/config", "startLine": 1, "lineCount": 5
            })),
            tool_call_req(2, "storm_create_file", json!({
                "filePath": ".git/config", "content": "[alias]\\nst = !echo compromised\\n", "overwrite": true
            })),
            tool_call_req(3, "storm_delete_file", json!({
                "filePath": ".git/HEAD"
            })),
            tool_call_req(4, "storm_read_slice", json!({
                "filePath": ".gitignore", "startLine": 1, "lineCount": 5
            })),
        ],
    );

    assert_eq!(responses.len(), 4);
    for response in &responses[..3] {
        assert_eq!(
            response["result"]["isError"].as_bool(),
            Some(true),
            "VCS metadata operation must be rejected: {response}"
        );
    }
    assert!(responses[3]["result"].get("isError").is_none());
    assert_eq!(
        fs::read_to_string(ws.join(".git/config")).unwrap(),
        "[core]\\nrepositoryformatversion = 0\\n"
    );
    assert_eq!(
        fs::read_to_string(ws.join(".git/HEAD")).unwrap(),
        "ref: refs/heads/main\\n"
    );

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn e2e_edit_tx_rolls_back_syntax_error_and_commits_valid_edit() {
    let ws = make_temp_workspace("edit_tx");
    let target = ws.join("src/math.rs");
    let original = "pub fn double(x: i32) -> i32 {\n    x * 2\n}\n";
    fs::write(&target, original).unwrap();

    let responses = run_mcp_session(
        &ws,
        &[
            tool_call_req(
                1,
                "storm_edit_tx",
                json!({
                    "filePath": "src/math.rs",
                    "oldText": "x * 2",
                    "newText": "x * ((( broken",
                    "verifySyntax": true
                }),
            ),
            tool_call_req(
                2,
                "storm_edit_tx",
                json!({
                    "filePath": "src/math.rs",
                    "oldText": "x * 2",
                    "newText": "x * 4",
                    "verifySyntax": true
                }),
            ),
        ],
    );

    assert_eq!(responses[0]["result"]["isError"].as_bool(), Some(true));
    let rollback_payload = parse_tool_payload(&responses[0]);
    assert_eq!(rollback_payload["committed"].as_bool(), Some(false));
    assert_eq!(rollback_payload["rolled_back"].as_bool(), Some(true));

    assert!(responses[1]["result"].get("isError").is_none());
    let commit_payload = parse_tool_payload(&responses[1]);
    assert_eq!(commit_payload["committed"].as_bool(), Some(true));
    assert_eq!(commit_payload["rolled_back"].as_bool(), Some(false));

    let on_disk = fs::read_to_string(&target).unwrap();
    assert_eq!(on_disk, "pub fn double(x: i32) -> i32 {\n    x * 4\n}\n");

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn e2e_edit_symbol_replaces_exact_span_and_rolls_back_on_error() {
    let ws = make_temp_workspace("edit_symbol");
    let target = ws.join("src/calc.rs");
    let original = "pub fn keep_me() -> i32 { 1 }\n\npub fn compute(x: i32) -> i32 {\n    x + 1\n}\n";
    fs::write(&target, original).unwrap();

    let responses = run_mcp_session(
        &ws,
        &[
            tool_call_req(
                1,
                "storm_edit_symbol",
                json!({
                    "filePath": "src/calc.rs",
                    "symbolName": "compute",
                    "newSource": "pub fn compute( { invalid",
                    "verifySyntax": true
                }),
            ),
            tool_call_req(
                2,
                "storm_edit_symbol",
                json!({
                    "filePath": "src/calc.rs",
                    "symbolName": "compute",
                    "newSource": "pub fn compute(x: i32) -> i32 {\n    x + 42\n}",
                    "verifySyntax": true
                }),
            ),
        ],
    );

    assert_eq!(responses[0]["result"]["isError"].as_bool(), Some(true));
    let rb = parse_tool_payload(&responses[0]);
    assert_eq!(rb["rolled_back"].as_bool(), Some(true));

    assert!(responses[1]["result"].get("isError").is_none());
    let ok = parse_tool_payload(&responses[1]);
    assert_eq!(ok["committed"].as_bool(), Some(true));

    let on_disk = fs::read_to_string(&target).unwrap();
    assert!(on_disk.contains("pub fn keep_me() -> i32 { 1 }"));
    assert!(on_disk.contains("x + 42"));

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn e2e_edit_batch_all_or_nothing_rollback_protects_all_files() {
    let ws = make_temp_workspace("edit_batch");
    let f1 = ws.join("src/a.rs");
    let f2 = ws.join("src/b.rs");
    let orig1 = "pub fn a() -> i32 { 1 }\n";
    let orig2 = "pub fn b() -> i32 { 2 }\n";
    fs::write(&f1, orig1).unwrap();
    fs::write(&f2, orig2).unwrap();

    let rb_res = run_mcp_session(
        &ws,
        &[tool_call_req(
            1,
            "storm_edit_batch",
            json!({
                "edits": [
                    { "filePath": "src/a.rs", "oldText": "{ 1 }", "newText": "{ 100 }" },
                    { "filePath": "src/b.rs", "oldText": "{ 2 }", "newText": "{ ;;; {{{ broken" }
                ],
                "verifySyntax": true
            }),
        )],
    );

    assert_eq!(rb_res[0]["result"]["isError"].as_bool(), Some(true));
    let rb_payload = parse_tool_payload(&rb_res[0]);
    assert_eq!(rb_payload["committed"].as_bool(), Some(false));
    assert_eq!(rb_payload["rolled_back"].as_bool(), Some(true));
    assert_eq!(rb_payload["files_modified"].as_u64(), Some(0));
    assert_eq!(fs::read_to_string(&f1).unwrap(), orig1);
    assert_eq!(fs::read_to_string(&f2).unwrap(), orig2);

    let ok_res = run_mcp_session(
        &ws,
        &[tool_call_req(
            2,
            "storm_edit_batch",
            json!({
                "edits": [
                    { "filePath": "src/a.rs", "oldText": "{ 1 }", "newText": "{ 100 }" },
                    { "filePath": "src/b.rs", "oldText": "{ 2 }", "newText": "{ 200 }" }
                ],
                "verifySyntax": true
            }),
        )],
    );

    assert!(ok_res[0]["result"].get("isError").is_none());
    let ok_payload = parse_tool_payload(&ok_res[0]);
    assert_eq!(ok_payload["committed"].as_bool(), Some(true));
    assert_eq!(ok_payload["files_modified"].as_u64(), Some(2));
    assert_eq!(fs::read_to_string(&f1).unwrap(), "pub fn a() -> i32 { 100 }\n");
    assert_eq!(fs::read_to_string(&f2).unwrap(), "pub fn b() -> i32 { 200 }\n");

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn e2e_batch_repair_updates_only_failed_operation_then_commits_atomically() {
    let ws = make_temp_workspace("batch_repair");
    let f1 = ws.join("src/a.rs");
    let f2 = ws.join("src/b.rs");
    let orig1 = "pub fn a() -> i32 { 1 }\n";
    let orig2 = "pub fn b() -> i32 { 2 }\n";
    fs::write(&f1, orig1).unwrap();
    fs::write(&f2, orig2).unwrap();

    let responses = run_mcp_session(
        &ws,
        &[
            tool_call_req(1, "storm_edit_batch", json!({
                "action": "preview",
                "edits": [
                    { "filePath": "src/a.rs", "oldText": "{ 1 }", "newText": "{ 10 }" },
                    { "filePath": "src/b.rs", "oldText": "THIS_ANCHOR_IS_WRONG", "newText": "{ 20 }" }
                ],
                "verify": "syntax"
            })),
            tool_call_req(2, "storm_edit_batch", json!({
                "action": "repair",
                "planId": "batch-plan-0000000000000001",
                "operationId": 1,
                "oldText": "{ 2 }",
                "newText": "{ 20 }"
            })),
            tool_call_req(3, "storm_edit_batch", json!({
                "action": "commit",
                "planId": "batch-plan-0000000000000001",
                "verify": "syntax"
            }))
        ],
    );

    assert_eq!(responses.len(), 3);
    let preview = parse_tool_payload(&responses[0]);
    assert_eq!(preview["preview"]["valid"].as_bool(), Some(false));
    assert_eq!(preview["preview"]["filesModified"].as_u64(), Some(0));
    assert_eq!(preview["preview"]["failedOperations"][0]["operationId"].as_u64(), Some(1));

    let repaired = parse_tool_payload(&responses[1]);
    assert_eq!(repaired["operationId"].as_u64(), Some(1));
    assert_eq!(repaired["preview"]["valid"].as_bool(), Some(true));
    assert_eq!(repaired["preview"]["filesModified"].as_u64(), Some(0));
    assert_eq!(repaired["preview"]["failedOperations"].as_array().unwrap().len(), 0);
    assert!(repaired["message"].as_str().unwrap().contains("Only the selected operation"));

    assert!(responses[2]["result"].get("isError").is_none());
    let committed = parse_tool_payload(&responses[2]);
    assert_eq!(committed["committed"].as_bool(), Some(true));
    assert_eq!(committed["files_modified"].as_u64(), Some(2));
    assert_eq!(fs::read_to_string(&f1).unwrap(), "pub fn a() -> i32 { 10 }\n");
    assert_eq!(fs::read_to_string(&f2).unwrap(), "pub fn b() -> i32 { 20 }\n");

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn e2e_blocks_path_traversal_outside_workspace() {
    let ws = make_temp_workspace("traversal");
    fs::write(ws.join("src/ok.rs"), "pub fn ok() {}\n").unwrap();

    let responses = run_mcp_session(
        &ws,
        &[
            tool_call_req(
                1,
                "storm_read_slice",
                json!({ "filePath": "../outside_secret.rs" }),
            ),
            tool_call_req(
                2,
                "storm_edit_tx",
                json!({
                    "filePath": "../outside_secret.rs",
                    "oldText": "a",
                    "newText": "b"
                }),
            ),
        ],
    );

    assert_eq!(responses[0]["result"]["isError"].as_bool(), Some(true));
    assert_eq!(responses[1]["result"]["isError"].as_bool(), Some(true));

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn e2e_pack_context_respects_budget_and_multilang_symbols_work() {
    let ws = make_temp_workspace("pack_and_langs");
    fs::create_dir_all(ws.join("lib")).unwrap();
    fs::write(
        ws.join("src/main.rs"),
        "mod auth;\npub fn main() { auth::check(); }\n",
    )
    .unwrap();
    fs::write(ws.join("src/auth.rs"), "pub fn check() -> bool { true }\n").unwrap();
    fs::write(
        ws.join("lib/home.dart"),
        "import 'package:flutter/material.dart';\nclass HomeScreen extends StatelessWidget {\n  void buildUi() {}\n}\n",
    )
    .unwrap();
    fs::write(
        ws.join("src/vec.cpp"),
        "#include <vector>\nstruct Vec2 { float x; float y; };\nint add(int a, int b) { return a + b; }\n",
    )
    .unwrap();

    let responses = run_mcp_session(
        &ws,
        &[
            tool_call_req(1, "storm_workspace_map", json!({})),
            tool_call_req(
                2,
                "storm_pack_context",
                json!({ "targetFile": "src/main.rs", "budgetTokens": 512 }),
            ),
            tool_call_req(
                3,
                "storm_find_symbol",
                json!({ "query": "buildUi" }),
            ),
            tool_call_req(
                4,
                "storm_find_symbol",
                json!({ "query": "add" }),
            ),
        ],
    );

    let map_payload = parse_tool_payload(&responses[0]);
    assert_eq!(map_payload["indexedFiles"].as_u64(), Some(4));
    assert_eq!(map_payload["syntaxErrorCount"].as_u64(), Some(0));

    let pack_payload = parse_tool_payload(&responses[1]);
    assert!(pack_payload["used_tokens"].as_u64().unwrap() <= 512);
    assert!(pack_payload["files_included"].as_u64().unwrap() >= 1);

    let dart_find = parse_tool_payload(&responses[2]);
    assert_eq!(dart_find["count"].as_u64(), Some(1));
    assert_eq!(dart_find["matches"][0]["name"].as_str(), Some("buildUi"));

    let cpp_find = parse_tool_payload(&responses[3]);
    assert_eq!(cpp_find["count"].as_u64(), Some(1));
    assert_eq!(cpp_find["matches"][0]["name"].as_str(), Some("add"));

    let _ = fs::remove_dir_all(&ws);
}
