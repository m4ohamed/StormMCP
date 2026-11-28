mod protocol;
mod runner;
mod workspace;

use protocol::{
    err_text, ok_json, prompt_definitions, resource_definitions, tool_definitions, JsonRpcRequest,
    JsonRpcResponse,
};
use runner::run_command_with_timeout;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use storm_ast::parse_source;
use storm_editor::{
    apply_symbol_replace, apply_transactional_batch, apply_transactional_replace, restore_files,
    BatchEditItem, EditJournal, JournalFileSnapshot,
};
use storm_spectral::detect_jl_semantic_clones;
use workspace::WorkspaceIndex;

const MAX_OUTPUT_BYTES: usize = 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VerifyMode {
    None,
    Syntax,
    Check,
}

fn parse_verify_mode(args: &Value) -> Result<VerifyMode, String> {
    if let Some(v) = args.get("verify").and_then(|v| v.as_str()) {
        return match v {
            "none" => Ok(VerifyMode::None),
            "syntax" => Ok(VerifyMode::Syntax),
            "check" => Ok(VerifyMode::Check),
            other => Err(format!(
                "Invalid verify mode '{}'. Expected 'syntax', 'check', or 'none'.",
                other
            )),
        };
    }
    let verify_syntax = args
        .get("verifySyntax")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    Ok(if verify_syntax {
        VerifyMode::Syntax
    } else {
        VerifyMode::None
    })
}

fn preset_command(preset: &str) -> Option<(&'static str, &'static [&'static str])> {
    match preset {
        "cargo_check" => Some(("cargo", &["check", "--message-format=short"])),
        "cargo_test" => Some(("cargo", &["test"])),
        "dart_analyze" => Some(("dart", &["analyze"])),
        "tsc" => Some(("npx", &["tsc", "--noEmit"])),
        "pytest" => Some(("pytest", &["-q"])),
        "dotnet_build" => Some(("dotnet", &["build", "--nologo", "-v", "q"])),
        _ => None,
    }
}

fn detect_check_preset(root: &Path) -> Option<&'static str> {
    if root.join("Cargo.toml").is_file() {
        Some("cargo_check")
    } else if root.join("pubspec.yaml").is_file() {
        Some("dart_analyze")
    } else if root.join("tsconfig.json").is_file() {
        Some("tsc")
    } else if root.join("pyproject.toml").is_file() || root.join("pytest.ini").is_file() {
        Some("pytest")
    } else if has_dotnet_project(root) {
        Some("dotnet_build")
    } else {
        None
    }
}

fn has_dotnet_project(root: &Path) -> bool {
    let Ok(entries) = fs::read_dir(root) else {
        return false;
    };
    entries.flatten().any(|e| {
        e.path()
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.eq_ignore_ascii_case("csproj") || ext.eq_ignore_ascii_case("sln"))
            .unwrap_or(false)
    })
}

fn run_semantic_gate(root: &Path, args: &Value) -> Result<String, String> {
    let preset = match args.get("checkPreset").and_then(|v| v.as_str()) {
        Some(p) => p,
        None => detect_check_preset(root).ok_or_else(|| {
            "verify='check' could not auto-detect a checker preset; pass checkPreset explicitly."
                .to_string()
        })?,
    };
    let Some((prog, cmd_args)) = preset_command(preset) else {
        return Err(format!("Unsupported checkPreset: '{}'", preset));
    };
    let timeout = Duration::from_secs(
        args.get("checkTimeoutSecs")
            .and_then(|v| v.as_u64())
            .unwrap_or(60)
            .clamp(5, 300),
    );
    match run_command_with_timeout(prog, cmd_args, root, timeout) {
        Ok(out) if out.status.success() => Ok(preset.to_string()),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            let detail = if !stderr.trim().is_empty() {
                stderr.trim()
            } else {
                stdout.trim()
            };
            let snippet: String = detail.chars().take(1200).collect();
            Err(format!(
                "SEMANTIC ROLLBACK: '{}' failed (exit {:?}). Files were restored atomically.\n{}",
                preset,
                out.status.code(),
                snippet
            ))
        }
        Err(e) => Err(format!(
            "SEMANTIC ROLLBACK: failed to run '{}': {}. Files were restored atomically.",
            preset, e
        )),
    }
}

fn cap_tool_result(mut result: Value) -> Value {
    if let Some(content) = result.get_mut("content").and_then(|v| v.as_array_mut()) {
        for item in content.iter_mut() {
            if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                if text.len() > MAX_OUTPUT_BYTES {
                    let mut cut = MAX_OUTPUT_BYTES;
                    while cut > 0 && !text.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    item["text"] = Value::String(format!(
                        "{}\n\n...[TRUNCATED at {} / {} bytes. Use storm_pack_context or storm_read_slice to narrow scope.]",
                        &text[..cut],
                        cut,
                        text.len()
                    ));
                }
            }
        }
    }
    result
}

fn handle_tool_call(
    name: &str,
    args: &Value,
    index: &mut WorkspaceIndex,
    journal: &mut EditJournal,
) -> Value {
    match name {
        "storm_workspace_map" => {
            index.sync_incremental();
            let mut langs: BTreeMap<String, usize> = BTreeMap::new();
            let mut total_symbols = 0usize;
            let mut total_errors = 0usize;

            for (_, parsed) in index.files.values() {
                *langs.entry(format!("{:?}", parsed.language)).or_insert(0) += 1;
                total_symbols += parsed.symbols.len();
                total_errors += parsed.syntax_errors.len();
            }

            ok_json(&json!({
                "workspaceRoot": index.root.display().to_string(),
                "indexedFiles": index.files.len(),
                "totalAstSymbols": total_symbols,
                "syntaxErrorCount": total_errors,
                "readErrorCount": index.read_errors.len(),
                "languages": langs
            }))
        }
        "storm_pack_context" => {
            index.sync_incremental();
            let Some(target) = args.get("targetFile").and_then(|v| v.as_str()) else {
                return err_text("Missing required argument: targetFile");
            };
            let budget = args
                .get("budgetTokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(4000)
                .clamp(256, 32_000) as usize;

            let graph = index.build_dependency_graph();
            let items = index.context_items();
            let mut seeds: Vec<String> = vec![target.to_string()];
            if let Some(extra) = args.get("seedFiles").and_then(|v| v.as_array()) {
                for e in extra.iter().filter_map(|v| v.as_str()) {
                    if !seeds.iter().any(|s| s == e) {
                        seeds.push(e.to_string());
                    }
                }
            }
            let report = if let Some(cap) = args.get("hopCap").and_then(|v| v.as_u64()) {
                let first_only = args.get("seedFull").and_then(|v| v.as_str()) != Some("all");
                graph.pack_context_hop1(&seeds, &items, budget, cap as usize, first_only)
            } else if seeds.len() > 1 {
                let first_only = args.get("seedFull").and_then(|v| v.as_str()) != Some("all");
                graph.pack_context_hop1(&seeds, &items, budget, 3, first_only)
            } else {
                graph.pack_context(target, &items, budget)
            };
            ok_json(&report)
        }
        "storm_ast_symbols" => {
            let Some(rel) = args.get("filePath").and_then(|v| v.as_str()) else {
                return err_text("Missing required argument: filePath");
            };
            let abs = match index.resolve_safe(rel) {
                Ok(p) => p,
                Err(e) => return err_text(e),
            };
            match fs::read_to_string(&abs) {
                Ok(code) => ok_json(&parse_source(&abs, &code)),
                Err(e) => err_text(format!("Failed to read '{}': {}", rel, e)),
            }
        }
        "storm_find_symbol" => {
            index.sync_incremental();
            let Some(query) = args.get("query").and_then(|v| v.as_str()) else {
                return err_text("Missing required argument: query");
            };
            let kind_filter = args.get("kind").and_then(|v| v.as_str());
            let q_lower = query.to_ascii_lowercase();
            let mut matches = Vec::new();

            for (rel, (_, parsed)) in &index.files {
                for sym in &parsed.symbols {
                    if let Some(kf) = kind_filter {
                        if sym.kind != kf {
                            continue;
                        }
                    }
                    if sym.name.to_ascii_lowercase().contains(&q_lower) {
                        matches.push(json!({
                            "file": rel,
                            "name": sym.name,
                            "kind": sym.kind,
                            "startLine": sym.start_line,
                            "endLine": sym.end_line,
                            "signature": sym.signature
                        }));
                    }
                }
            }
            matches.truncate(60);
            ok_json(&json!({ "query": query, "count": matches.len(), "matches": matches }))
        }
        "storm_read_slice" => {
            let Some(rel) = args.get("filePath").and_then(|v| v.as_str()) else {
                return err_text("Missing required argument: filePath");
            };
            let start = args
                .get("startLine")
                .and_then(|v| v.as_u64())
                .unwrap_or(1)
                .max(1) as usize;
            let count = args
                .get("lineCount")
                .and_then(|v| v.as_u64())
                .unwrap_or(120)
                .clamp(1, 500) as usize;

            let abs = match index.resolve_safe(rel) {
                Ok(p) => p,
                Err(e) => return err_text(e),
            };
            match fs::read_to_string(&abs) {
                Ok(code) => {
                    let lines: Vec<&str> = code.lines().collect();
                    let total = lines.len();
                    let end = (start + count - 1).min(total);
                    let body = if start <= end {
                        lines[(start - 1)..end]
                            .iter()
                            .enumerate()
                            .map(|(i, l)| format!("{:4} | {}", start + i, l))
                            .collect::<Vec<_>>()
                            .join("\n")
                    } else {
                        String::new()
                    };
                    ok_json(&json!({
                        "file": rel,
                        "startLine": start,
                        "endLine": end,
                        "totalLines": total,
                        "content": body
                    }))
                }
                Err(e) => err_text(format!("Failed to read '{}': {}", rel, e)),
            }
        }
        "storm_edit_tx" => {
            let Some(rel) = args.get("filePath").and_then(|v| v.as_str()) else {
                return err_text("Missing required argument: filePath");
            };
            let Some(old_text) = args.get("oldText").and_then(|v| v.as_str()) else {
                return err_text("Missing required argument: oldText");
            };
            let Some(new_text) = args.get("newText").and_then(|v| v.as_str()) else {
                return err_text("Missing required argument: newText");
            };
            let mode = match parse_verify_mode(args) {
                Ok(m) => m,
                Err(e) => return err_text(e),
            };

            let abs = match index.resolve_safe(rel) {
                Ok(p) => p,
                Err(e) => return err_text(e),
            };
            let before_snapshot = fs::read_to_string(&abs).ok().map(|before_content| {
                vec![JournalFileSnapshot {
                    path: abs.clone(),
                    before_content,
                }]
            });

            let mut res = apply_transactional_replace(
                &abs,
                old_text,
                new_text,
                mode != VerifyMode::None,
            );
            if res.committed {
                if mode == VerifyMode::Check {
                    match run_semantic_gate(&index.root, args) {
                        Ok(preset) => {
                            res.message = format!(
                                "{} Semantic gate '{}' passed.",
                                res.message, preset
                            );
                        }
                        Err(err_msg) => {
                            if let Some(snaps) = before_snapshot.as_ref() {
                                let _ = restore_files(snaps);
                            }
                            res.committed = false;
                            res.rolled_back = true;
                            res.message = err_msg;
                            return json!({
                                "isError": true,
                                "content": [{
                                    "type": "text",
                                    "text": serde_json::to_string_pretty(&res).unwrap_or_else(|_| "{}".to_string())
                                }]
                            });
                        }
                    }
                }
                if let Some(snaps) = before_snapshot {
                    res.tx_id = Some(journal.record("storm_edit_tx", snaps));
                }
                index.sync_incremental();
                ok_json(&res)
            } else {
                json!({
                    "isError": true,
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&res).unwrap_or_else(|_| "{}".to_string())
                    }]
                })
            }
        }
        "storm_edit_symbol" => {
            let Some(rel) = args.get("filePath").and_then(|v| v.as_str()) else {
                return err_text("Missing required argument: filePath");
            };
            let Some(sym_name) = args.get("symbolName").and_then(|v| v.as_str()) else {
                return err_text("Missing required argument: symbolName");
            };
            let Some(new_src) = args.get("newSource").and_then(|v| v.as_str()) else {
                return err_text("Missing required argument: newSource");
            };
            let mode = match parse_verify_mode(args) {
                Ok(m) => m,
                Err(e) => return err_text(e),
            };

            let abs = match index.resolve_safe(rel) {
                Ok(p) => p,
                Err(e) => return err_text(e),
            };
            let before_snapshot = fs::read_to_string(&abs).ok().map(|before_content| {
                vec![JournalFileSnapshot {
                    path: abs.clone(),
                    before_content,
                }]
            });

            let mut res = apply_symbol_replace(
                &abs,
                sym_name,
                new_src,
                mode != VerifyMode::None,
            );
            if res.committed {
                if mode == VerifyMode::Check {
                    match run_semantic_gate(&index.root, args) {
                        Ok(preset) => {
                            res.message = format!(
                                "{} Semantic gate '{}' passed.",
                                res.message, preset
                            );
                        }
                        Err(err_msg) => {
                            if let Some(snaps) = before_snapshot.as_ref() {
                                let _ = restore_files(snaps);
                            }
                            res.committed = false;
                            res.rolled_back = true;
                            res.message = err_msg;
                            return json!({
                                "isError": true,
                                "content": [{
                                    "type": "text",
                                    "text": serde_json::to_string_pretty(&res).unwrap_or_else(|_| "{}".to_string())
                                }]
                            });
                        }
                    }
                }
                if let Some(snaps) = before_snapshot {
                    res.tx_id = Some(journal.record("storm_edit_symbol", snaps));
                }
                index.sync_incremental();
                ok_json(&res)
            } else {
                json!({
                    "isError": true,
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&res).unwrap_or_else(|_| "{}".to_string())
                    }]
                })
            }
        }
        "storm_git_context_pack" => {
            index.sync_incremental();
            let budget = args
                .get("budgetTokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(6000)
                .clamp(256, 32_000) as usize;

            let git_out = match run_command_with_timeout(
                "git",
                &["status", "--porcelain"],
                &index.canonical_root,
                Duration::from_secs(15),
            ) {
                Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).to_string(),
                Ok(o) => {
                    return err_text(format!(
                        "git status failed: {}",
                        String::from_utf8_lossy(&o.stderr)
                    ))
                }
                Err(e) => return err_text(format!("Failed to execute git: {}", e)),
            };

            let mut modified: Vec<String> = Vec::new();
            for line in git_out.lines() {
                if line.len() > 3 {
                    let p = line[3..].trim().replace('\\', "/");
                    if index.files.contains_key(&p) {
                        modified.push(p);
                    }
                }
            }
            if modified.is_empty() {
                return ok_json(&json!({
                    "message": "No modified indexed source files in git working tree.",
                    "modifiedFiles": []
                }));
            }
            let graph = index.build_dependency_graph();
            let items = index.context_items();
            let report = graph.pack_context_multi_seed(&modified, &items, budget);
            ok_json(&report)
        }
        "storm_edit_batch" => {
            let Some(arr) = args.get("edits").and_then(|v| v.as_array()) else {
                return err_text("Missing required argument: edits (array)");
            };
            let mode = match parse_verify_mode(args) {
                Ok(m) => m,
                Err(e) => return err_text(e),
            };

            let mut items = Vec::with_capacity(arr.len());
            let mut snapshots = Vec::with_capacity(arr.len());
            for (i, entry) in arr.iter().enumerate() {
                let Some(rel) = entry.get("filePath").and_then(|v| v.as_str()) else {
                    return err_text(format!("Edit #{} missing filePath", i));
                };
                let Some(old_text) = entry.get("oldText").and_then(|v| v.as_str()) else {
                    return err_text(format!("Edit #{} missing oldText", i));
                };
                let Some(new_text) = entry.get("newText").and_then(|v| v.as_str()) else {
                    return err_text(format!("Edit #{} missing newText", i));
                };
                let abs = match index.resolve_safe(rel) {
                    Ok(p) => p,
                    Err(e) => return err_text(format!("Edit #{} rejected: {}", i, e)),
                };
                if let Ok(before_content) = fs::read_to_string(&abs) {
                    snapshots.push(JournalFileSnapshot {
                        path: abs.clone(),
                        before_content,
                    });
                }
                items.push(BatchEditItem {
                    path: abs,
                    old_text: old_text.to_string(),
                    new_text: new_text.to_string(),
                });
            }

            let mut res = apply_transactional_batch(&items, mode != VerifyMode::None);
            if res.committed {
                if mode == VerifyMode::Check {
                    match run_semantic_gate(&index.root, args) {
                        Ok(preset) => {
                            res.message = format!(
                                "{} Semantic gate '{}' passed.",
                                res.message, preset
                            );
                        }
                        Err(err_msg) => {
                            let _ = restore_files(&snapshots);
                            res.committed = false;
                            res.rolled_back = true;
                            res.files_modified = 0;
                            res.message = err_msg;
                            return json!({
                                "isError": true,
                                "content": [{
                                    "type": "text",
                                    "text": serde_json::to_string_pretty(&res).unwrap_or_else(|_| "{}".to_string())
                                }]
                            });
                        }
                    }
                }
                if !snapshots.is_empty() {
                    res.tx_id = Some(journal.record("storm_edit_batch", snapshots));
                }
                index.sync_incremental();
                ok_json(&res)
            } else {
                json!({
                    "isError": true,
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&res).unwrap_or_else(|_| "{}".to_string())
                    }]
                })
            }
        }
        "storm_undo" => {
            let tx_id = args.get("txId").and_then(|v| v.as_str());
            let res = journal.undo(tx_id);
            if res.undone {
                index.sync_incremental();
                ok_json(&res)
            } else {
                json!({
                    "isError": true,
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&res).unwrap_or_else(|_| "{}".to_string())
                    }]
                })
            }
        }
        "storm_verify_syntax" => {
            if let Some(rel) = args.get("filePath").and_then(|v| v.as_str()) {
                let abs = match index.resolve_safe(rel) {
                    Ok(p) => p,
                    Err(e) => return err_text(e),
                };
                match fs::read_to_string(&abs) {
                    Ok(code) => {
                        let parsed = parse_source(&abs, &code);
                        ok_json(&json!({
                            "file": rel,
                            "valid": parsed.syntax_errors.is_empty(),
                            "errors": parsed.syntax_errors
                        }))
                    }
                    Err(e) => err_text(format!("Failed to read '{}': {}", rel, e)),
                }
            } else {
                index.sync_incremental();
                let mut broken = Vec::new();
                for (rel, (_, parsed)) in &index.files {
                    if !parsed.syntax_errors.is_empty() {
                        broken.push(json!({
                            "file": rel,
                            "errors": parsed.syntax_errors
                        }));
                    }
                }
                ok_json(&json!({
                    "filesChecked": index.files.len(),
                    "valid": broken.is_empty(),
                    "brokenFiles": broken
                }))
            }
        }
        "storm_spectral_audit" => {
            index.sync_incremental();
            let graph = index.build_dependency_graph();
            ok_json(&graph.run_full_audit())
        }
        "storm_katz_risk" => {
            index.sync_incremental();
            let graph = index.build_dependency_graph();
            ok_json(&graph.katz_centrality(100, 1e-7))
        }
        "storm_semantic_clones" => {
            index.sync_incremental();
            let threshold = args
                .get("threshold")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.72)
                .clamp(0.1, 0.99);
            let max_pairs = args
                .get("maxPairs")
                .and_then(|v| v.as_u64())
                .unwrap_or(20)
                .clamp(1, 100) as usize;
            let docs: Vec<(String, String)> = index
                .files
                .iter()
                .filter(|(_, (code, _))| code.len() >= 80)
                .map(|(rel, (code, _))| (rel.clone(), code.clone()))
                .collect();
            ok_json(&detect_jl_semantic_clones(&docs, 64, threshold, max_pairs))
        }
        "storm_run_check" => {
            let Some(preset) = args.get("preset").and_then(|v| v.as_str()) else {
                return err_text("Missing required argument: preset");
            };
            let timeout = Duration::from_secs(
                args.get("timeoutSecs")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(60)
                    .clamp(5, 300),
            );
            let Some((prog, cmd_args)) = preset_command(preset) else {
                return err_text(format!("Unsupported preset: '{}'", preset));
            };
            match run_command_with_timeout(prog, cmd_args, &index.root, timeout) {
                Ok(out) => ok_json(&json!({
                    "preset": preset,
                    "success": out.status.success(),
                    "exitCode": out.status.code(),
                    "stdout": String::from_utf8_lossy(&out.stdout),
                    "stderr": String::from_utf8_lossy(&out.stderr)
                })),
                Err(e) => err_text(format!("Check '{}' failed: {}", preset, e)),
            }
        }
        "storm_set_workspace" => {
            let Some(p) = args.get("path").and_then(|v| v.as_str()) else {
                return err_text("Missing required argument: path");
            };
            let new_root = PathBuf::from(p);
            if !new_root.is_dir() {
                return err_text(format!("Directory does not exist: '{}'", p));
            }
            index.set_root(new_root);
            ok_json(&json!({
                "workspaceRoot": index.root.display().to_string(),
                "indexedFiles": index.files.len()
            }))
        }
        other => err_text(format!("Unknown tool: '{}'", other)),
    }
}

fn main() {
    let root = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    eprintln!(
        "[StormMCP v{}] Indexing workspace: {}",
        env!("CARGO_PKG_VERSION"),
        root.display()
    );
    let mut index = WorkspaceIndex::new(root);
    let mut journal = EditJournal::new();
    eprintln!(
        "[StormMCP v{}] Ready ({} files indexed via native Tree-Sitter)",
        env!("CARGO_PKG_VERSION"),
        index.files.len()
    );

    let stdin = io::stdin();
    let mut stdout = io::stdout();

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let request: JsonRpcRequest = match serde_json::from_str(trimmed) {
            Ok(req) => req,
            Err(e) => {
                let err_resp = JsonRpcResponse {
                    jsonrpc: "2.0",
                    id: Value::Null,
                    result: None,
                    error: Some(json!({ "code": -32700, "message": format!("Parse error: {}", e) })),
                };
                if let Ok(s) = serde_json::to_string(&err_resp) {
                    let _ = writeln!(stdout, "{}", s);
                    let _ = stdout.flush();
                }
                continue;
            }
        };

        let req_id = request.id.unwrap_or(Value::Null);
        let response = match request.method.as_str() {
            "initialize" => Some(JsonRpcResponse {
                jsonrpc: "2.0",
                id: req_id,
                result: Some(json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {
                        "tools": {},
                        "resources": {},
                        "prompts": {}
                    },
                    "serverInfo": {
                        "name": "storm-mcp",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                })),
                error: None,
            }),
            "notifications/initialized" => None,
            "ping" => Some(JsonRpcResponse {
                jsonrpc: "2.0",
                id: req_id,
                result: Some(json!({})),
                error: None,
            }),
            "tools/list" => Some(JsonRpcResponse {
                jsonrpc: "2.0",
                id: req_id,
                result: Some(tool_definitions()),
                error: None,
            }),
            "tools/call" => {
                let tool_name = request
                    .params
                    .as_ref()
                    .and_then(|p| p.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let tool_args = request
                    .params
                    .as_ref()
                    .and_then(|p| p.get("arguments"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let res = handle_tool_call(tool_name, &tool_args, &mut index, &mut journal);
                Some(JsonRpcResponse {
                    jsonrpc: "2.0",
                    id: req_id,
                    result: Some(cap_tool_result(res)),
                    error: None,
                })
            }
            "resources/list" => Some(JsonRpcResponse {
                jsonrpc: "2.0",
                id: req_id,
                result: Some(resource_definitions()),
                error: None,
            }),
            "resources/read" => {
                let uri = request
                    .params
                    .as_ref()
                    .and_then(|p| p.get("uri"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if uri == "storm://workspace/summary" {
                    index.sync_incremental();
                    let summary = json!({
                        "workspaceRoot": index.root.display().to_string(),
                        "indexedFiles": index.files.len(),
                        "readErrorCount": index.read_errors.len()
                    });
                    Some(JsonRpcResponse {
                        jsonrpc: "2.0",
                        id: req_id,
                        result: Some(json!({
                            "contents": [{
                                "uri": uri,
                                "mimeType": "application/json",
                                "text": serde_json::to_string_pretty(&summary).unwrap_or_else(|_| "{}".to_string())
                            }]
                        })),
                        error: None,
                    })
                } else {
                    Some(JsonRpcResponse {
                        jsonrpc: "2.0",
                        id: req_id,
                        result: None,
                        error: Some(json!({ "code": -32002, "message": format!("Unknown resource: {}", uri) })),
                    })
                }
            }
            "prompts/list" => Some(JsonRpcResponse {
                jsonrpc: "2.0",
                id: req_id,
                result: Some(prompt_definitions()),
                error: None,
            }),
            "prompts/get" => {
                let p_name = request
                    .params
                    .as_ref()
                    .and_then(|p| p.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if p_name == "storm_safe_refactor" {
                    let target = request
                        .params
                        .as_ref()
                        .and_then(|p| p.get("arguments"))
                        .and_then(|a| a.get("targetFile"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("src/main.rs");
                    let prompt = format!(
                        "Safely refactor '{}' using StormMCP v{}: (1) call storm_pack_context or storm_git_context_pack, (2) check storm_katz_risk for blast radius, (3) apply edits surgically via storm_edit_symbol or storm_edit_batch with verify='check', and (4) use storm_undo to revert any transaction if needed.",
                        target,
                        env!("CARGO_PKG_VERSION")
                    );
                    Some(JsonRpcResponse {
                        jsonrpc: "2.0",
                        id: req_id,
                        result: Some(json!({
                            "messages": [{
                                "role": "user",
                                "content": { "type": "text", "text": prompt }
                            }]
                        })),
                        error: None,
                    })
                } else {
                    Some(JsonRpcResponse {
                        jsonrpc: "2.0",
                        id: req_id,
                        result: None,
                        error: Some(json!({ "code": -32602, "message": format!("Unknown prompt: {}", p_name) })),
                    })
                }
            }
            unknown => Some(JsonRpcResponse {
                jsonrpc: "2.0",
                id: req_id,
                result: None,
                error: Some(json!({ "code": -32601, "message": format!("Method not found: {}", unknown) })),
            }),
        };

        if let Some(resp) = response {
            if let Ok(serialized) = serde_json::to_string(&resp) {
                let _ = writeln!(stdout, "{}", serialized);
                let _ = stdout.flush();
            }
        }
    }
}
