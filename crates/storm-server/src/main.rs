mod manifest;
mod protocol;
mod runner;
mod workspace;

use protocol::{
    err_text, ok_json, prompt_definitions, resource_definitions, tool_definitions, JsonRpcRequest,
    JsonRpcResponse,
};
use rayon::prelude::*;
use regex::RegexBuilder;
use runner::run_command_with_timeout;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use storm_ast::parse_source;
use storm_editor::{
    apply_create_file, apply_delete_file, apply_rename_file, apply_symbol_replace,
    apply_transactional_batch, apply_transactional_replace, collect_missing_parent_dirs,
    restore_files, BatchEditItem, BatchTxResult, EditJournal, JournalFileSnapshot, TxEditResult,
};
use storm_spectral::{detect_jl_semantic_clones, estimate_tokens};
use workspace::{is_test_path, WorkspaceIndex};

const MAX_OUTPUT_BYTES: usize = 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VerifyMode {
    None,
    Syntax,
    Check,
}

trait CommitOutcome: Serialize {
    fn is_committed(&self) -> bool;
    fn is_dry_run(&self) -> bool;
    fn is_rolled_back(&self) -> bool;
    fn is_partial_rollback(&self) -> bool;
    fn append_gate_passed(&mut self, preset: &str);
    fn append_error_note(&mut self, note: &str);
    fn mark_semantic_rollback(&mut self, err_msg: String, fully_rolled_back: bool);
    fn set_tx_id(&mut self, tx_id: String);
}

impl CommitOutcome for TxEditResult {
    fn is_committed(&self) -> bool {
        self.committed
    }

    fn is_dry_run(&self) -> bool {
        self.dry_run
    }

    fn is_rolled_back(&self) -> bool {
        self.rolled_back
    }

    fn is_partial_rollback(&self) -> bool {
        !self.committed
            && !self.rolled_back
            && self.message.contains("PARTIAL ROLLBACK FAILURE")
    }

    fn append_gate_passed(&mut self, preset: &str) {
        self.message = format!("{} Semantic gate '{}' passed.", self.message, preset);
    }

    fn append_error_note(&mut self, note: &str) {
        self.message = format!("{} {}", self.message, note);
    }

    fn mark_semantic_rollback(&mut self, err_msg: String, fully_rolled_back: bool) {
        self.committed = false;
        self.rolled_back = fully_rolled_back;
        self.message = err_msg;
    }

    fn set_tx_id(&mut self, tx_id: String) {
        self.tx_id = Some(tx_id);
    }
}

impl CommitOutcome for BatchTxResult {
    fn is_committed(&self) -> bool {
        self.committed
    }

    fn is_dry_run(&self) -> bool {
        self.dry_run
    }

    fn is_rolled_back(&self) -> bool {
        self.rolled_back
    }

    fn is_partial_rollback(&self) -> bool {
        !self.committed
            && !self.rolled_back
            && self.message.contains("PARTIAL ROLLBACK FAILURE")
    }

    fn append_gate_passed(&mut self, preset: &str) {
        self.message = format!("{} Semantic gate '{}' passed.", self.message, preset);
    }

    fn append_error_note(&mut self, note: &str) {
        self.message = format!("{} {}", self.message, note);
    }

    fn mark_semantic_rollback(&mut self, err_msg: String, fully_rolled_back: bool) {
        self.committed = false;
        self.rolled_back = fully_rolled_back;
        if fully_rolled_back {
            self.files_modified = 0;
        }
        self.message = err_msg;
    }

    fn set_tx_id(&mut self, tx_id: String) {
        self.tx_id = Some(tx_id);
    }
}

fn err_json<T: Serialize>(value: &T) -> Value {
    json!({
        "isError": true,
        "content": [{
            "type": "text",
            "text": serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string())
        }]
    })
}

fn prepare_wal_tx(
    tool_name: &str,
    dry_run: bool,
    snapshots: &[JournalFileSnapshot],
    journal: &mut EditJournal,
) -> Result<Option<String>, Value> {
    if dry_run || snapshots.is_empty() {
        return Ok(None);
    }
    journal
        .prepare(tool_name, snapshots.to_vec())
        .map(Some)
        .map_err(|e| {
            err_text(format!(
                "WAL PREPARE FAILED (zero workspace files modified): {}",
                e
            ))
        })
}

fn finalize_edit_tx<T: CommitOutcome>(
    tool_name: &str,
    mut res: T,
    mode: VerifyMode,
    args: &Value,
    snapshots: Vec<JournalFileSnapshot>,
    prepared_tx_id: Option<String>,
    index: &mut WorkspaceIndex,
    journal: &mut EditJournal,
) -> Value {
    if res.is_dry_run() {
        return if res.is_rolled_back() {
            err_json(&res)
        } else {
            ok_json(&res)
        };
    }

    if !res.is_committed() {
        if res.is_partial_rollback() {
            if let Some(id) = prepared_tx_id {
                if let Err(wal_err) = journal.mark_rollback_required(&id) {
                    eprintln!(
                        "[StormMCP] ERROR: failed to mark WAL entry '{}' as rollback_required: {}",
                        id, wal_err
                    );
                    res.append_error_note(&format!(
                        "WAL MARK_ROLLBACK_REQUIRED FAILED for '{}': {}",
                        id, wal_err
                    ));
                }
                res.set_tx_id(id);
            } else if !snapshots.is_empty() {
                match journal.record(tool_name, snapshots) {
                    Ok(id) => {
                        if let Err(wal_err) = journal.mark_rollback_required(&id) {
                            eprintln!(
                                "[StormMCP] ERROR: failed to mark WAL entry '{}' as rollback_required: {}",
                                id, wal_err
                            );
                            res.append_error_note(&format!(
                                "WAL MARK_ROLLBACK_REQUIRED FAILED for '{}': {}",
                                id, wal_err
                            ));
                        }
                        res.set_tx_id(id);
                    }
                    Err(wal_err) => {
                        eprintln!(
                            "[StormMCP] ERROR: failed to record partial rollback transaction in WAL: {}",
                            wal_err
                        );
                        res.append_error_note(&format!("WAL RECORD FAILED: {}", wal_err));
                    }
                }
            }
        } else if let Some(id) = prepared_tx_id {
            if let Err(wal_err) = journal.discard(&id) {
                eprintln!(
                    "[StormMCP] Warning: failed to clear WAL entry '{}' after aborted edit: {}",
                    id, wal_err
                );
                res.set_tx_id(id);
            }
        }
        return err_json(&res);
    }

    // Use the WAL-prepared transaction ID (written before disk mutation), falling back to
    // recording now only when invoked without a prior prepare (e.g. unit tests).
    let recorded_tx_id = match prepared_tx_id {
        Some(id) => Some(id),
        None if !snapshots.is_empty() => match journal.record(tool_name, snapshots.clone()) {
            Ok(id) => Some(id),
            Err(record_err) => {
                eprintln!(
                    "[StormMCP] ERROR: failed to record committed transaction in WAL: {}",
                    record_err
                );
                match restore_files(&snapshots) {
                    Ok(_) => res.mark_semantic_rollback(
                        format!("WAL RECORD FAILED (rolled back atomically): {}", record_err),
                        true,
                    ),
                    Err(restore_err) => res.mark_semantic_rollback(
                        format!(
                            "CRITICAL WAL RECORD + PARTIAL ROLLBACK FAILURE: record error: {}; restore error: {}",
                            record_err, restore_err
                        ),
                        false,
                    ),
                }
                index.sync_incremental();
                return err_json(&res);
            }
        },
        None => None,
    };

    if mode == VerifyMode::Check {
        match run_semantic_gate(&index.root, args) {
            Ok(preset) => res.append_gate_passed(&preset),
            Err(err_msg) => {
                match restore_files(&snapshots) {
                    Ok(_) => {
                        let mut clean_rb = true;
                        let mut final_msg = err_msg;
                        if let Some(id) = recorded_tx_id {
                            if let Err(wal_err) = journal.discard(&id) {
                                clean_rb = false;
                                res.set_tx_id(id.clone());
                                final_msg = format!(
                                    "{}\nWARNING: Files were restored, but clearing WAL entry '{}' failed ({}).",
                                    final_msg, id, wal_err
                                );
                            }
                        }
                        res.mark_semantic_rollback(final_msg, clean_rb);
                    }
                    Err(restore_err) => {
                        let retained_note = match recorded_tx_id {
                            Some(id) => {
                                let mark_note = match journal.mark_rollback_required(&id) {
                                    Ok(()) => format!(
                                        "Journal entry '{}' was marked ROLLBACK_REQUIRED so startup recovery or storm_undo can retry.",
                                        id
                                    ),
                                    Err(wal_err) => {
                                        eprintln!(
                                            "[StormMCP] ERROR: failed to mark WAL entry '{}' as rollback_required: {}",
                                            id, wal_err
                                        );
                                        format!(
                                            "WARNING: Failed to mark journal entry '{}' as ROLLBACK_REQUIRED ({}).",
                                            id, wal_err
                                        )
                                    }
                                };
                                res.set_tx_id(id);
                                mark_note
                            }
                            None => "No pre-edit snapshots were available.".to_string(),
                        };
                        let combined = format!(
                            "CRITICAL PARTIAL ROLLBACK FAILURE: {}\nRestore error: {}\n{}",
                            err_msg, restore_err, retained_note
                        );
                        res.mark_semantic_rollback(combined, false);
                    }
                }
                index.sync_incremental();
                return err_json(&res);
            }
        }
    }

    if let Some(id) = recorded_tx_id {
        if let Err(commit_err) = journal.commit(&id) {
            match restore_files(&snapshots) {
                Ok(_) => {
                    match journal.discard(&id) {
                        Ok(_) => {
                            res.mark_semantic_rollback(
                                format!(
                                    "WAL COMMIT FAILED (rolled back atomically): {}",
                                    commit_err
                                ),
                                true,
                            );
                        }
                        Err(wal_err) => {
                            res.set_tx_id(id.clone());
                            res.mark_semantic_rollback(
                                format!(
                                    "WAL COMMIT FAILED (files restored, but clearing WAL entry '{}' failed: {}). Inspect WAL before restarting: {}",
                                    id, wal_err, commit_err
                                ),
                                false,
                            );
                        }
                    }
                }
                Err(restore_err) => {
                    let mark_suffix = match journal.mark_rollback_required(&id) {
                        Ok(()) => format!("Transaction '{}' retained for recovery.", id),
                        Err(wal_err) => {
                            eprintln!(
                                "[StormMCP] ERROR: failed to mark WAL entry '{}' as rollback_required: {}",
                                id, wal_err
                            );
                            format!(
                                "Transaction '{}' retained, but marking ROLLBACK_REQUIRED failed ({}).",
                                id, wal_err
                            )
                        }
                    };
                    res.set_tx_id(id);
                    res.mark_semantic_rollback(
                        format!(
                            "CRITICAL WAL COMMIT + PARTIAL ROLLBACK FAILURE: commit error: {}; restore error: {}. {}",
                            commit_err, restore_err, mark_suffix
                        ),
                        false,
                    );
                }
            }
            index.sync_incremental();
            return err_json(&res);
        }
        res.set_tx_id(id);
    }
    index.sync_incremental();
    ok_json(&res)
}

fn parse_verify_mode(args: &Value) -> Result<VerifyMode, String> {
    parse_verify_mode_with_default(args, VerifyMode::Syntax)
}

fn parse_verify_mode_with_default(args: &Value, default: VerifyMode) -> Result<VerifyMode, String> {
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
    if let Some(verify_syntax) = args.get("verifySyntax").and_then(|v| v.as_bool()) {
        return Ok(if verify_syntax {
            VerifyMode::Syntax
        } else {
            VerifyMode::None
        });
    }
    Ok(default)
}

fn preset_command(preset: &str) -> Option<(&'static str, &'static [&'static str])> {
    match preset {
        "cargo_check" => Some(("cargo", &["check", "--message-format=short"])),
        "cargo_test" => Some(("cargo", &["test"])),
        "flutter_analyze" => Some(("flutter", &["analyze", "--no-fatal-infos", "--no-fatal-warnings"])),
        "dart_analyze" => Some(("dart", &["analyze"])),
        "tsc" => Some(("npx", &["tsc", "--noEmit"])),
        "pytest" => Some(("pytest", &["-q"])),
        "dotnet_build" => Some(("dotnet", &["build", "--nologo", "-v", "q"])),
        "go_vet" => Some(("go", &["vet", "./..."])),
        "go_test" => Some(("go", &["test", "./..."])),
        "mvn_compile" => Some(("mvn", &["-q", "test-compile"])),
        "gradle_compile" => Some(("gradle", &["compileKotlin"])),
        _ => None,
    }
}

fn detect_check_preset(root: &Path) -> Option<&'static str> {
    if root.join("Cargo.toml").is_file() {
        Some("cargo_check")
    } else if root.join("pubspec.yaml").is_file() {
        if is_flutter_pubspec(&root.join("pubspec.yaml")) {
            Some("flutter_analyze")
        } else {
            Some("dart_analyze")
        }
    } else if root.join("go.mod").is_file() {
        Some("go_vet")
    } else if root.join("tsconfig.json").is_file() {
        Some("tsc")
    } else if root.join("pyproject.toml").is_file() || root.join("pytest.ini").is_file() {
        Some("pytest")
    } else if has_dotnet_project(root) {
        Some("dotnet_build")
    } else if root.join("pom.xml").is_file() {
        Some("mvn_compile")
    } else if root.join("build.gradle.kts").is_file() || root.join("build.gradle").is_file() {
        Some("gradle_compile")
    } else {
        None
    }
}

fn is_flutter_pubspec(pubspec_path: &Path) -> bool {
    let Ok(content) = fs::read_to_string(pubspec_path) else {
        return false;
    };
    content.lines().any(|line| {
        let without_comment = line.split('#').next().unwrap_or("").trim();
        let Some((key, val)) = without_comment.split_once(':') else {
            return false;
        };
        key.trim() == "sdk" && val.trim().trim_matches(|c| c == '"' || c == '\'') == "flutter"
    })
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

fn parse_string_array(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn scan_file_matches<'a>(
    rel: &'a str,
    content: &str,
    re: &regex::Regex,
    context_lines: usize,
) -> Option<(&'a str, Vec<(usize, usize, String, Option<String>)>)> {
    let lines: Vec<&str> = content.lines().collect();
    let mut hits = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if let Some(m) = re.find(line) {
            let snippet: String = line.trim().chars().take(240).collect();
            let ctx = if context_lines > 0 {
                let lo = idx.saturating_sub(context_lines);
                let hi = (idx + context_lines + 1).min(lines.len());
                let joined = (lo..hi)
                    .map(|li| format!("{:4} | {}", li + 1, lines[li]))
                    .collect::<Vec<_>>()
                    .join("\n");
                Some(joined)
            } else {
                None
            };
            hits.push((idx + 1, m.start() + 1, snippet, ctx));
        }
    }
    if hits.is_empty() {
        None
    } else {
        Some((rel, hits))
    }
}

fn handle_search_code(args: &Value, index: &mut WorkspaceIndex) -> Value {
    index.sync_incremental();
    let Some(query) = args.get("query").and_then(|v| v.as_str()) else {
        return err_text("Missing required argument: query");
    };
    if query.is_empty() {
        return err_text("Argument 'query' must not be empty.");
    }

    let is_regex = args
        .get("isRegex")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let case_sensitive = args
        .get("caseSensitive")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let exclude_tests = args
        .get("excludeTests")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let max_results = args
        .get("maxResults")
        .and_then(|v| v.as_u64())
        .unwrap_or(40)
        .clamp(1, 200) as usize;
    let budget_tokens = args
        .get("budgetTokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(3000)
        .clamp(256, 16_000) as usize;
    let context_lines = args
        .get("contextLines")
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
        .clamp(0, 3) as usize;

    let extensions: Vec<String> = parse_string_array(args, "extensions")
        .into_iter()
        .map(|e| e.trim_start_matches('.').to_ascii_lowercase())
        .collect();
    let include_filters = parse_string_array(args, "include");
    let exclude_filters = parse_string_array(args, "exclude");

    let pattern = if is_regex {
        query.to_string()
    } else {
        regex::escape(query)
    };
    let re = match RegexBuilder::new(&pattern)
        .case_insensitive(!case_sensitive)
        .size_limit(1 << 20)
        .build()
    {
        Ok(r) => r,
        Err(e) => return err_text(format!("Invalid search pattern '{}': {}", query, e)),
    };

    // Rank primary non-test files with shallower paths before deeply nested or test files.
    let mut file_keys: Vec<&str> = index
        .files
        .keys()
        .map(|s| s.as_str())
        .filter(|rel| {
            if exclude_tests && is_test_path(rel) {
                return false;
            }
            if !extensions.is_empty() {
                let ext = Path::new(rel)
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_default();
                if !extensions.iter().any(|wanted| wanted == &ext) {
                    return false;
                }
            }
            if !include_filters.is_empty()
                && !include_filters.iter().any(|inc| rel.contains(inc.as_str()))
            {
                return false;
            }
            if exclude_filters.iter().any(|exc| rel.contains(exc.as_str())) {
                return false;
            }
            true
        })
        .collect();

    file_keys.sort_by(|a, b| {
        is_test_path(a)
            .cmp(&is_test_path(b))
            .then_with(|| a.matches('/').count().cmp(&b.matches('/').count()))
            .then_with(|| a.cmp(b))
    });

    let per_file_hits: Vec<(&str, Vec<(usize, usize, String, Option<String>)>)> =
        if file_keys.len() >= 64 {
            file_keys
                .par_iter()
                .copied()
                .filter_map(|rel| {
                    let (content, _) = index.files.get(rel)?;
                    scan_file_matches(rel, content, &re, context_lines)
                })
                .collect()
        } else {
            file_keys
                .iter()
                .copied()
                .filter_map(|rel| {
                    let (content, _) = index.files.get(rel)?;
                    scan_file_matches(rel, content, &re, context_lines)
                })
                .collect()
        };

    let mut matches = Vec::new();
    let mut matched_files: HashSet<&str> = HashSet::new();
    let mut used_tokens = 0usize;
    let mut truncated = false;

    'outer: for (rel, hits) in per_file_hits {
        for (line_num, col_num, snippet, ctx_opt) in hits {
            let mut entry = json!({
                "file": rel,
                "line": line_num,
                "column": col_num,
                "snippet": snippet
            });
            let mut entry_tokens = estimate_tokens(rel) + estimate_tokens(&snippet) + 12;
            if let Some(ctx_joined) = ctx_opt {
                entry_tokens += estimate_tokens(&ctx_joined);
                entry["context"] = Value::String(ctx_joined);
            }

            if matches.len() >= max_results
                || (used_tokens + entry_tokens > budget_tokens && !matches.is_empty())
            {
                truncated = true;
                break 'outer;
            }

            used_tokens += entry_tokens;
            matched_files.insert(rel);
            matches.push(entry);
        }
    }

    ok_json(&json!({
        "query": query,
        "isRegex": is_regex,
        "totalMatches": matches.len(),
        "filesMatched": matched_files.len(),
        "usedTokens": used_tokens,
        "budgetTokens": budget_tokens,
        "truncated": truncated,
        "matches": matches
    }))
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

            let projects: Vec<_> = index
                .discover_manifests()
                .into_iter()
                .map(|m| m.summary())
                .collect();

            ok_json(&json!({
                "workspaceRoot": index.root.display().to_string(),
                "indexedFiles": index.files.len(),
                "totalAstSymbols": total_symbols,
                "syntaxErrorCount": total_errors,
                "readErrorCount": index.read_errors.len(),
                "indexGeneration": index.index_generation,
                "lastIndexMs": index.last_index_ms,
                "lastParsedFiles": index.last_parsed_files,
                "graphCached": index.cached_graph.is_some(),
                "graphCacheHits": index.graph_cache_hits,
                "languages": langs,
                "projects": projects
            }))
        }
        "storm_project_info" => {
            let kind_filter = args.get("kind").and_then(|v| v.as_str());
            let mut manifests = index.discover_manifests();
            if let Some(k) = kind_filter {
                manifests.retain(|m| m.kind == k);
            }
            let total_deps: usize = manifests.iter().map(|m| m.dependencies.len()).sum();
            let local_deps: usize = manifests
                .iter()
                .flat_map(|m| m.dependencies.iter())
                .filter(|d| d.is_local)
                .count();
            ok_json(&json!({
                "workspaceRoot": index.root.display().to_string(),
                "manifestCount": manifests.len(),
                "totalDependencies": total_deps,
                "localDependencies": local_deps,
                "manifests": manifests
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
            let exclude_tests = args
                .get("excludeTests")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            let mut items = index.context_items();
            let mut seeds: Vec<String> = vec![target.to_string()];
            if let Some(extra) = args.get("seedFiles").and_then(|v| v.as_array()) {
                for e in extra.iter().filter_map(|v| v.as_str()) {
                    if !seeds.iter().any(|s| s == e) {
                        seeds.push(e.to_string());
                    }
                }
            }
            if exclude_tests {
                items.retain(|rel, _| seeds.iter().any(|s| s == rel) || !is_test_path(rel));
            }
            let graph = index.dependency_graph();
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
                    if sym.name.to_ascii_lowercase().contains(&q_lower)
                        || sym.qualified_name.to_ascii_lowercase().contains(&q_lower)
                    {
                        matches.push(json!({
                            "file": rel,
                            "name": sym.name,
                            "qualifiedName": sym.qualified_name,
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
        "storm_search_code" => handle_search_code(args, index),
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
            let dry_run = args
                .get("dryRun")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            let abs = match index.resolve_safe(rel) {
                Ok(p) => p,
                Err(e) => return err_text(e),
            };
            let snapshots = match JournalFileSnapshot::present_from_disk(abs.clone()) {
                Ok(snap) => vec![snap],
                Err(e) => {
                    return err_text(format!(
                        "WAL SNAPSHOT FAILED (zero workspace files modified): failed to snapshot '{}': {}",
                        rel, e
                    ));
                }
            };

            let prepared_tx_id = match prepare_wal_tx("storm_edit_tx", dry_run, &snapshots, journal) {
                Ok(id) => id,
                Err(err_val) => return err_val,
            };
            let res = apply_transactional_replace(
                &abs,
                old_text,
                new_text,
                mode != VerifyMode::None,
                dry_run,
            );
            finalize_edit_tx(
                "storm_edit_tx",
                res,
                mode,
                args,
                snapshots,
                prepared_tx_id,
                index,
                journal,
            )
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
            let kind_filter = args.get("symbolKind").and_then(|v| v.as_str());
            let line_hint = args
                .get("lineHint")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize);
            let dry_run = args
                .get("dryRun")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            let abs = match index.resolve_safe(rel) {
                Ok(p) => p,
                Err(e) => return err_text(e),
            };
            let snapshots = match JournalFileSnapshot::present_from_disk(abs.clone()) {
                Ok(snap) => vec![snap],
                Err(e) => {
                    return err_text(format!(
                        "WAL SNAPSHOT FAILED (zero workspace files modified): failed to snapshot '{}': {}",
                        rel, e
                    ));
                }
            };

            let prepared_tx_id =
                match prepare_wal_tx("storm_edit_symbol", dry_run, &snapshots, journal) {
                    Ok(id) => id,
                    Err(err_val) => return err_val,
                };
            let res = apply_symbol_replace(
                &abs,
                sym_name,
                new_src,
                mode != VerifyMode::None,
                kind_filter,
                line_hint,
                dry_run,
            );
            finalize_edit_tx(
                "storm_edit_symbol",
                res,
                mode,
                args,
                snapshots,
                prepared_tx_id,
                index,
                journal,
            )
        }
        "storm_create_file" => {
            let Some(rel) = args.get("filePath").and_then(|v| v.as_str()) else {
                return err_text("Missing required argument: filePath");
            };
            let Some(content) = args.get("content").and_then(|v| v.as_str()) else {
                return err_text("Missing required argument: content");
            };
            let overwrite = args
                .get("overwrite")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let dry_run = args
                .get("dryRun")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mode = match parse_verify_mode(args) {
                Ok(m) => m,
                Err(e) => return err_text(e),
            };
            let abs = match index.resolve_safe(rel) {
                Ok(p) => p,
                Err(e) => return err_text(e),
            };
            let pre_snaps = if abs.exists() {
                match JournalFileSnapshot::present_from_disk(abs.clone()) {
                    Ok(s) => vec![s],
                    Err(e) => {
                        return err_text(format!(
                            "WAL SNAPSHOT FAILED (zero workspace files modified): failed to snapshot existing file '{}': {}",
                            rel, e
                        ));
                    }
                }
            } else {
                vec![JournalFileSnapshot::absent_with_dirs(
                    abs.clone(),
                    collect_missing_parent_dirs(&abs),
                )]
            };
            let prepared_tx_id =
                match prepare_wal_tx("storm_create_file", dry_run, &pre_snaps, journal) {
                    Ok(id) => id,
                    Err(err_val) => return err_val,
                };
            let (res, snapshots) =
                apply_create_file(&abs, content, overwrite, mode != VerifyMode::None, dry_run);
            finalize_edit_tx(
                "storm_create_file",
                res,
                mode,
                args,
                snapshots,
                prepared_tx_id,
                index,
                journal,
            )
        }
        "storm_delete_file" => {
            let Some(rel) = args.get("filePath").and_then(|v| v.as_str()) else {
                return err_text("Missing required argument: filePath");
            };
            let dry_run = args
                .get("dryRun")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mode = match parse_verify_mode_with_default(args, VerifyMode::None) {
                Ok(m) => m,
                Err(e) => return err_text(e),
            };
            let abs = match index.resolve_safe(rel) {
                Ok(p) => p,
                Err(e) => return err_text(e),
            };
            let pre_snaps = if abs.is_file() {
                match JournalFileSnapshot::present_from_disk(abs.clone()) {
                    Ok(s) => vec![s],
                    Err(e) => {
                        return err_text(format!(
                            "WAL SNAPSHOT FAILED (zero workspace files modified): failed to snapshot '{}': {}",
                            rel, e
                        ));
                    }
                }
            } else {
                Vec::new()
            };
            let prepared_tx_id =
                match prepare_wal_tx("storm_delete_file", dry_run, &pre_snaps, journal) {
                    Ok(id) => id,
                    Err(err_val) => return err_val,
                };
            let (res, snapshots) = apply_delete_file(&abs, dry_run);
            finalize_edit_tx(
                "storm_delete_file",
                res,
                mode,
                args,
                snapshots,
                prepared_tx_id,
                index,
                journal,
            )
        }
        "storm_rename_file" => {
            let Some(from_rel) = args.get("fromPath").and_then(|v| v.as_str()) else {
                return err_text("Missing required argument: fromPath");
            };
            let Some(to_rel) = args.get("toPath").and_then(|v| v.as_str()) else {
                return err_text("Missing required argument: toPath");
            };
            let overwrite = args
                .get("overwrite")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let dry_run = args
                .get("dryRun")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mode = match parse_verify_mode_with_default(args, VerifyMode::None) {
                Ok(m) => m,
                Err(e) => return err_text(e),
            };
            let from_abs = match index.resolve_safe(from_rel) {
                Ok(p) => p,
                Err(e) => return err_text(e),
            };
            let to_abs = match index.resolve_safe(to_rel) {
                Ok(p) => p,
                Err(e) => return err_text(e),
            };
            let mut pre_snaps = Vec::new();
            if from_abs.is_file() {
                match JournalFileSnapshot::present_from_disk(from_abs.clone()) {
                    Ok(s) => pre_snaps.push(s),
                    Err(e) => {
                        return err_text(format!(
                            "WAL SNAPSHOT FAILED (zero workspace files modified): failed to snapshot source '{}': {}",
                            from_rel, e
                        ));
                    }
                }
                if to_abs.exists() {
                    match JournalFileSnapshot::present_from_disk(to_abs.clone()) {
                        Ok(s) => pre_snaps.push(s),
                        Err(e) => {
                            return err_text(format!(
                                "WAL SNAPSHOT FAILED (zero workspace files modified): failed to snapshot destination '{}': {}",
                                to_rel, e
                            ));
                        }
                    }
                } else {
                    pre_snaps.push(JournalFileSnapshot::absent_with_dirs(
                        to_abs.clone(),
                        collect_missing_parent_dirs(&to_abs),
                    ));
                }
            }
            let prepared_tx_id =
                match prepare_wal_tx("storm_rename_file", dry_run, &pre_snaps, journal) {
                    Ok(id) => id,
                    Err(err_val) => return err_val,
                };
            let (res, snapshots) = apply_rename_file(&from_abs, &to_abs, overwrite, dry_run);
            finalize_edit_tx(
                "storm_rename_file",
                res,
                mode,
                args,
                snapshots,
                prepared_tx_id,
                index,
                journal,
            )
        }
        "storm_git_context_pack" => {
            index.sync_incremental();
            let budget = args
                .get("budgetTokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(6000)
                .clamp(256, 32_000) as usize;
            let hop_cap = args
                .get("hopCap")
                .and_then(|v| v.as_u64())
                .unwrap_or(3) as usize;
            let first_only = args.get("seedFull").and_then(|v| v.as_str()) != Some("all");
            let exclude_tests = args
                .get("excludeTests")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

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
                    if index.files.contains_key(&p) && !modified.contains(&p) {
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
            let mut items = index.context_items();
            if exclude_tests {
                items.retain(|rel, _| modified.iter().any(|s| s == rel) || !is_test_path(rel));
            }
            let graph = index.dependency_graph();
            let report = graph.pack_context_hop1(&modified, &items, budget, hop_cap, first_only);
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
            let dry_run = args
                .get("dryRun")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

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
                let snap = match JournalFileSnapshot::present_from_disk(abs.clone()) {
                    Ok(s) => s,
                    Err(e) => {
                        return err_text(format!(
                            "WAL SNAPSHOT FAILED (zero workspace files modified): Edit #{} failed to snapshot '{}': {}",
                            i, rel, e
                        ));
                    }
                };
                snapshots.push(snap);
                items.push(BatchEditItem {
                    path: abs,
                    old_text: old_text.to_string(),
                    new_text: new_text.to_string(),
                });
            }

            let prepared_tx_id =
                match prepare_wal_tx("storm_edit_batch", dry_run, &snapshots, journal) {
                    Ok(id) => id,
                    Err(err_val) => return err_val,
                };
            let res = apply_transactional_batch(&items, mode != VerifyMode::None, dry_run);
            finalize_edit_tx(
                "storm_edit_batch",
                res,
                mode,
                args,
                snapshots,
                prepared_tx_id,
                index,
                journal,
            )
        }
        "storm_undo" => {
            let tx_id = args.get("txId").and_then(|v| v.as_str());
            let res = journal.undo(tx_id);
            if res.undone {
                index.sync_incremental();
                ok_json(&res)
            } else {
                err_json(&res)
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
            let report = index.dependency_graph().run_full_audit();
            ok_json(&report)
        }
        "storm_katz_risk" => {
            index.sync_incremental();
            let report = index.dependency_graph().katz_centrality(100, 1e-7);
            ok_json(&report)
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
            *journal = EditJournal::for_workspace(&index.canonical_root);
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
    let mut journal = EditJournal::for_workspace(&index.canonical_root);
    if let Err(wal_err) = journal.ensure_write_allowed() {
        eprintln!(
            "[StormMCP v{}] WAL LOCKED (writes refused until resolved): {}",
            env!("CARGO_PKG_VERSION"),
            wal_err
        );
    } else {
        eprintln!(
            "[StormMCP v{}] Ready ({} files indexed via native Tree-Sitter in {}ms)",
            env!("CARGO_PKG_VERSION"),
            index.files.len(),
            index.last_index_ms
        );
    }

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

        let response = dispatch_jsonrpc_request(request, &mut index, &mut journal);

        if let Some(resp) = response {
            if let Ok(serialized) = serde_json::to_string(&resp) {
                let _ = writeln!(stdout, "{}", serialized);
                let _ = stdout.flush();
            }
        }
    }
}

fn dispatch_jsonrpc_request(
    request: JsonRpcRequest,
    index: &mut WorkspaceIndex,
    journal: &mut EditJournal,
) -> Option<JsonRpcResponse> {
    // Per JSON-RPC 2.0 / MCP specification, notifications omit `id` and must never receive a response.
    let Some(req_id) = request.id else {
        return None;
    };
    match request.method.as_str() {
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
            let res = handle_tool_call(tool_name, &tool_args, index, journal);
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finalize_edit_tx_retains_journal_entry_on_partial_semantic_rollback_failure() {
        let tmp = std::env::temp_dir().join("storm_fault_inj_finalize_v060");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let mut index = WorkspaceIndex::new(tmp.clone());
        let mut journal = EditJournal::new();

        // Snapshot points to a nonexistent parent dir to force `restore_files` failure
        // when the semantic gate fails.
        let missing = tmp.join("removed_subdir").join("broken.rs");
        let snapshots = vec![JournalFileSnapshot::present(
            missing.clone(),
            b"pub fn ok() {}\n".to_vec(),
        )];
        let res = TxEditResult {
            committed: true,
            rolled_back: false,
            dry_run: false,
            tx_id: None,
            file: missing.display().to_string(),
            message: "Committed.".to_string(),
            syntax_errors: Vec::new(),
            lines_before: 1,
            lines_after: 1,
            diff: None,
        };
        let args = json!({
            "verify": "check",
            "checkPreset": "nonexistent_preset_for_fault_injection"
        });

        let out = finalize_edit_tx(
            "storm_edit_tx",
            res,
            VerifyMode::Check,
            &args,
            snapshots,
            None,
            &mut index,
            &mut journal,
        );
        assert_eq!(out.get("isError").and_then(|v| v.as_bool()), Some(true));
        let text = out["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["committed"], false);
        assert_eq!(parsed["rolled_back"], false);
        let retained_tx = parsed["tx_id"]
            .as_str()
            .expect("tx_id must be retained for storm_undo on partial rollback failure");
        assert!(parsed["message"]
            .as_str()
            .unwrap()
            .contains("CRITICAL PARTIAL ROLLBACK FAILURE"));

        // Verify the journal actually retained the entry and did not drop it.
        let retry = journal.undo(Some(retained_tx));
        assert!(!retry.undone);
        assert!(!retry.message.contains("not found"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn storm_search_code_filters_regex_extensions_and_respects_budget() {
        let tmp = std::env::temp_dir().join("storm_search_code_v060");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("src")).unwrap();
        fs::create_dir_all(tmp.join("tests")).unwrap();
        fs::write(
            tmp.join("src/auth.rs"),
            "pub fn verify_token(tok: &str) -> bool {\n    !tok.is_empty()\n}\n",
        )
        .unwrap();
        fs::write(
            tmp.join("tests/auth_test.rs"),
            "#[test]\nfn test_verify_token() { assert!(verify_token(\"abc\")); }\n",
        )
        .unwrap();
        fs::write(
            tmp.join("src/player.cs"),
            "public class Player { void verify_token() {} }\n",
        )
        .unwrap();

        let mut index = WorkspaceIndex::new(tmp.clone());
        let mut journal = EditJournal::new();

        let res = handle_tool_call(
            "storm_search_code",
            &json!({
                "query": "verify_[a-z]+",
                "isRegex": true,
                "extensions": ["rs"],
                "excludeTests": true
            }),
            &mut index,
            &mut journal,
        );
        let payload: Value =
            serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload["totalMatches"], 1);
        assert_eq!(payload["matches"][0]["file"], "src/auth.rs");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn storm_pack_context_exclude_tests_skips_test_neighbors() {
        let tmp = std::env::temp_dir().join("storm_pack_exclude_tests_v060");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("src")).unwrap();
        fs::create_dir_all(tmp.join("tests")).unwrap();
        fs::write(tmp.join("src/auth.rs"), "pub fn login() -> bool { true }\n").unwrap();
        fs::write(
            tmp.join("src/api.rs"),
            "use crate::auth;\npub fn handle() { auth::login(); }\n",
        )
        .unwrap();
        fs::write(
            tmp.join("tests/auth_test.rs"),
            "use crate::auth;\n#[test] fn t() { auth::login(); }\n",
        )
        .unwrap();

        let mut index = WorkspaceIndex::new(tmp.clone());
        let mut journal = EditJournal::new();

        let res = handle_tool_call(
            "storm_pack_context",
            &json!({
                "targetFile": "src/auth.rs",
                "excludeTests": true,
                "budgetTokens": 4000
            }),
            &mut index,
            &mut journal,
        );
        let payload: Value =
            serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap();
        let files: Vec<&str> = payload["slices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["file"].as_str().unwrap())
            .collect();
        assert!(files.contains(&"src/auth.rs"));
        assert!(files.contains(&"src/api.rs"));
        assert!(!files.contains(&"tests/auth_test.rs"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn storm_file_ops_create_rename_delete_dry_run_and_undo() {
        let tmp = std::env::temp_dir().join("storm_v070_main_file_ops");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let mut index = WorkspaceIndex::new(tmp.clone());
        let mut journal = EditJournal::new();

        // Dry-run create should not write to disk or record journal entry
        let dr = handle_tool_call(
            "storm_create_file",
            &json!({
                "filePath": "src/new_mod/item.rs",
                "content": "pub fn item() -> i32 { 7 }\n",
                "dryRun": true
            }),
            &mut index,
            &mut journal,
        );
        assert!(dr.get("isError").is_none());
        assert!(!tmp.join("src/new_mod/item.rs").exists());

        // Real create in nested new dir
        let cr = handle_tool_call(
            "storm_create_file",
            &json!({
                "filePath": "src/new_mod/item.rs",
                "content": "pub fn item() -> i32 { 7 }\n"
            }),
            &mut index,
            &mut journal,
        );
        assert!(cr.get("isError").is_none());
        assert!(tmp.join("src/new_mod/item.rs").exists());

        // Rename
        let rn = handle_tool_call(
            "storm_rename_file",
            &json!({
                "fromPath": "src/new_mod/item.rs",
                "toPath": "src/new_mod/moved.rs"
            }),
            &mut index,
            &mut journal,
        );
        assert!(rn.get("isError").is_none());
        assert!(!tmp.join("src/new_mod/item.rs").exists());
        assert!(tmp.join("src/new_mod/moved.rs").exists());

        // Undo rename
        let u_rn = handle_tool_call("storm_undo", &json!({}), &mut index, &mut journal);
        assert!(u_rn.get("isError").is_none());
        assert!(tmp.join("src/new_mod/item.rs").exists());
        assert!(!tmp.join("src/new_mod/moved.rs").exists());

        // Delete + Undo delete
        let dl = handle_tool_call(
            "storm_delete_file",
            &json!({ "filePath": "src/new_mod/item.rs" }),
            &mut index,
            &mut journal,
        );
        assert!(dl.get("isError").is_none());
        assert!(!tmp.join("src/new_mod/item.rs").exists());

        let u_dl = handle_tool_call("storm_undo", &json!({}), &mut index, &mut journal);
        assert!(u_dl.get("isError").is_none());
        assert_eq!(
            fs::read_to_string(tmp.join("src/new_mod/item.rs")).unwrap(),
            "pub fn item() -> i32 { 7 }\n"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn storm_project_info_parses_cargo_csproj_and_pubspec_manifests() {
        let tmp = std::env::temp_dir().join("storm_project_info_v080_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("src")).unwrap();
        fs::write(
            tmp.join("Cargo.toml"),
            "[package]\nname = \"demo_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nserde = \"1.0\"\n",
        )
        .unwrap();
        fs::write(
            tmp.join("pubspec.yaml"),
            "name: demo_flutter\nversion: 1.0.0\ndependencies:\n  riverpod: ^2.5.0\n",
        )
        .unwrap();
        fs::write(
            tmp.join("Demo.csproj"),
            "<Project><PropertyGroup><AssemblyName>DemoGame</AssemblyName><TargetFramework>net8.0</TargetFramework></PropertyGroup></Project>\n",
        )
        .unwrap();
        fs::write(tmp.join("src/main.rs"), "fn main() {}\n").unwrap();

        let mut index = WorkspaceIndex::new(tmp.clone());
        let mut journal = EditJournal::new();

        let resp = handle_tool_call("storm_project_info", &json!({}), &mut index, &mut journal);
        assert!(resp.get("isError").is_none());
        let text = resp["content"][0]["text"].as_str().unwrap();
        let body: Value = serde_json::from_str(text).unwrap();
        assert_eq!(body["manifestCount"].as_u64(), Some(3));

        let cargo_only = handle_tool_call(
            "storm_project_info",
            &json!({ "kind": "cargo" }),
            &mut index,
            &mut journal,
        );
        let cargo_body: Value =
            serde_json::from_str(cargo_only["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(cargo_body["manifestCount"].as_u64(), Some(1));
        assert_eq!(cargo_body["manifests"][0]["name"].as_str(), Some("demo_app"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn finalize_edit_tx_retains_tx_id_on_partial_rollback_from_rename() {
        let tmp = std::env::temp_dir().join("storm_v091_partial_rb_rename");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let mut index = WorkspaceIndex::new(tmp.clone());
        let mut journal = EditJournal::new();

        let src = tmp.join("a.rs");
        let dst = tmp.join("b.rs");
        fs::write(&src, "pub fn a() {}\n").unwrap();
        fs::write(&dst, "pub fn a() {}\n").unwrap();

        let snaps = vec![
            JournalFileSnapshot::present(src.clone(), b"pub fn a() {}\n".to_vec()),
            JournalFileSnapshot::absent(dst.clone()),
        ];
        let partial_res = TxEditResult {
            committed: false,
            rolled_back: false,
            dry_run: false,
            tx_id: None,
            file: src.display().to_string(),
            message: "PARTIAL ROLLBACK FAILURE: simulated cross-device remove failure".to_string(),
            syntax_errors: Vec::new(),
            lines_before: 1,
            lines_after: 1,
            diff: None,
        };

        let out = finalize_edit_tx(
            "storm_rename_file",
            partial_res,
            VerifyMode::None,
            &json!({}),
            snaps,
            None,
            &mut index,
            &mut journal,
        );
        assert_eq!(out.get("isError").and_then(|v| v.as_bool()), Some(true));
        let body: Value =
            serde_json::from_str(out["content"][0]["text"].as_str().unwrap()).unwrap();
        let tx_id = body["tx_id"]
            .as_str()
            .expect("partial rollback failure must retain tx_id for storm_undo");

        // Running storm_undo with the retained tx_id recovers disk state cleanly.
        let u = journal.undo(Some(tx_id));
        assert!(u.undone, "expected retained tx_id to undo cleanly: {}", u.message);
        assert!(src.is_file() && !dst.exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn finalize_edit_tx_rolls_back_fail_closed_when_wal_commit_fails() {
        let tmp = std::env::temp_dir().join("storm_v093_wal_commit_fail_closed");
        let _ = fs::remove_dir_all(&tmp);
        let wal_dir = tmp.join("wal_holder");
        fs::create_dir_all(&wal_dir).unwrap();
        let wal_path = wal_dir.join("wal.json");
        let target = tmp.join("app.rs");
        let orig = "pub fn x() -> i32 { 1 }\n";
        fs::write(&target, orig).unwrap();

        let mut index = WorkspaceIndex::new(tmp.clone());
        let mut journal = EditJournal::with_storage(wal_path);
        let snap = JournalFileSnapshot::present_from_disk(target.clone()).unwrap();
        let tx_id = journal.prepare("storm_edit_tx", vec![snap.clone()]).unwrap();

        // Simulate successful file mutation, then make WAL storage unwritable before commit().
        fs::write(&target, "pub fn x() -> i32 { 99 }\n").unwrap();
        fs::remove_dir_all(&wal_dir).unwrap();
        fs::write(&wal_dir, "blocker").unwrap();

        let res = TxEditResult {
            committed: true,
            rolled_back: false,
            dry_run: false,
            tx_id: None,
            file: target.display().to_string(),
            message: "Committed.".to_string(),
            syntax_errors: Vec::new(),
            lines_before: 1,
            lines_after: 1,
            diff: None,
        };

        let out = finalize_edit_tx(
            "storm_edit_tx",
            res,
            VerifyMode::Syntax,
            &json!({}),
            vec![snap],
            Some(tx_id),
            &mut index,
            &mut journal,
        );
        assert_eq!(out.get("isError").and_then(|v| v.as_bool()), Some(true));
        let body: Value =
            serde_json::from_str(out["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["committed"], false);
        assert_eq!(body["rolled_back"], false);
        assert!(
            body["tx_id"].as_str().is_some(),
            "tx_id must be retained when clearing WAL entry also fails"
        );
        assert!(body["message"]
            .as_str()
            .unwrap()
            .contains("WAL COMMIT FAILED"));
        assert!(body["message"]
            .as_str()
            .unwrap()
            .contains("clearing WAL entry"));
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            orig,
            "file must be atomically rolled back when WAL commit fails"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn detect_check_preset_distinguishes_flutter_from_pure_dart() {
        let tmp = std::env::temp_dir().join("storm_v096_flutter_preset_test");
        let _ = fs::remove_dir_all(&tmp);
        let flutter_dir = tmp.join("flutter_app");
        let dart_dir = tmp.join("dart_pkg");
        fs::create_dir_all(&flutter_dir).unwrap();
        fs::create_dir_all(&dart_dir).unwrap();

        fs::write(
            flutter_dir.join("pubspec.yaml"),
            "name: sad\ndependencies:\n  flutter:\n    sdk: flutter\n",
        )
        .unwrap();
        fs::write(
            dart_dir.join("pubspec.yaml"),
            "name: pure_dart\ndependencies:\n  path: ^1.9.0\n",
        )
        .unwrap();

        assert_eq!(detect_check_preset(&flutter_dir), Some("flutter_analyze"));
        assert_eq!(detect_check_preset(&dart_dir), Some("dart_analyze"));
        assert_eq!(
            preset_command("flutter_analyze"),
            Some((
                "flutter",
                &["analyze", "--no-fatal-infos", "--no-fatal-warnings"][..]
            ))
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn is_flutter_pubspec_handles_comments_and_extra_whitespace() {
        let tmp = std::env::temp_dir().join("storm_v098_flutter_pubspec_comments");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let inline_comment = tmp.join("inline.yaml");
        fs::write(
            &inline_comment,
            "name: app\ndependencies:\n  flutter:\n    sdk :   flutter  # pinned sdk\n",
        )
        .unwrap();
        assert!(is_flutter_pubspec(&inline_comment));

        let double_quoted = tmp.join("double_quoted.yaml");
        fs::write(
            &double_quoted,
            "name: app\ndependencies:\n  flutter:\n    sdk: \"flutter\"\n",
        )
        .unwrap();
        assert!(is_flutter_pubspec(&double_quoted));

        let single_quoted = tmp.join("single_quoted.yaml");
        fs::write(
            &single_quoted,
            "name: app\ndependencies:\n  flutter:\n    sdk: 'flutter' # comment\n",
        )
        .unwrap();
        assert!(is_flutter_pubspec(&single_quoted));

        let commented_out = tmp.join("commented.yaml");
        fs::write(
            &commented_out,
            "name: pure_dart\n# sdk: flutter\ndependencies:\n  path: ^1.9.0\n",
        )
        .unwrap();
        assert!(!is_flutter_pubspec(&commented_out));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn jsonrpc_notifications_without_id_are_ignored_without_error() {
        let tmp = std::env::temp_dir().join("storm_v098_jsonrpc_notifications");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let mut index = WorkspaceIndex::new(tmp.clone());
        let mut journal = EditJournal::new();

        let notif = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: None,
            method: "notifications/cancelled".to_string(),
            params: Some(json!({ "requestId": 1 })),
        };
        assert!(dispatch_jsonrpc_request(notif, &mut index, &mut journal).is_none());

        let unknown_req = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(json!(42)),
            method: "unknown/method".to_string(),
            params: None,
        };
        let resp = dispatch_jsonrpc_request(unknown_req, &mut index, &mut journal)
            .expect("request with id must return -32601");
        assert_eq!(resp.error.unwrap()["code"], -32601);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn storm_run_check_annotations_mark_non_readonly_and_open_world() {
        let defs = tool_definitions();
        let tools = defs["tools"].as_array().unwrap();
        let check_tool = tools
            .iter()
            .find(|t| t["name"] == "storm_run_check")
            .expect("storm_run_check must be defined");
        assert_eq!(check_tool["annotations"]["readOnlyHint"], false);
        assert_eq!(check_tool["annotations"]["openWorldHint"], true);
    }

    #[test]
    fn wal_04_edit_tx_fails_closed_when_snapshot_cannot_be_read() {
        let tmp = std::env::temp_dir().join("storm_v098_wal04_snapshot_fail");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let mut index = WorkspaceIndex::new(tmp.clone());
        let mut journal = EditJournal::new();

        let resp = handle_tool_call(
            "storm_edit_tx",
            &json!({
                "filePath": "missing.rs",
                "oldText": "a",
                "newText": "b"
            }),
            &mut index,
            &mut journal,
        );
        assert_eq!(resp.get("isError").and_then(|v| v.as_bool()), Some(true));
        let text = resp["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("WAL SNAPSHOT FAILED"), "{}", text);

        let _ = fs::remove_dir_all(&tmp);
    }
}
