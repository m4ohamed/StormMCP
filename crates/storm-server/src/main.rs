#![recursion_limit = "256"]

mod manifest;
mod protocol;
mod runner;
mod workspace;

use ignore::WalkBuilder;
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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use storm_ast::parse_source;
use storm_editor::{
    apply_create_file, apply_delete_file, apply_rename_file, apply_symbol_replace,
    apply_transactional_batch, apply_transactional_replace_with_options, collect_missing_parent_dirs,
    restore_files, BatchEditItem, BatchTxResult, EditJournal, JournalFileSnapshot, JournalHealth,
    TxEditResult,
};
use storm_spectral::{detect_jl_semantic_clones, estimate_tokens};
use workspace::{is_test_path, ExplicitFileError, WorkspaceIndex};

const MAX_OUTPUT_BYTES: usize = 60_000;
const BATCH_REPAIR_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_BATCH_PLAN_EDITS: usize = 256;
const MAX_BATCH_PLAN_BYTES: usize = 2_000_000;
static BATCH_REPAIR_PLANS: OnceLock<Mutex<BTreeMap<String, BatchRepairPlan>>> = OnceLock::new();
static NEXT_BATCH_PLAN_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
struct BatchRepairPlan {
    edits: Vec<Value>,
    file_hashes: BTreeMap<PathBuf, u64>,
    verify_syntax: bool,
    created_at: Instant,
}

fn batch_plan_store() -> &'static Mutex<BTreeMap<String, BatchRepairPlan>> {
    BATCH_REPAIR_PLANS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn content_fingerprint(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn batch_plan_files_unchanged(plan: &BatchRepairPlan) -> Result<(), String> {
    for (path, expected) in &plan.file_hashes {
        let bytes = fs::read(path).map_err(|e| {
            format!(
                "Cannot re-read '{}' before batch repair/commit: {}",
                path.display(),
                e
            )
        })?;
        if content_fingerprint(&bytes) != *expected {
            return Err(format!("STALE BATCH PLAN: '{}' changed after preview. Create a new preview; the saved plan was not applied.", path.display()));
        }
    }
    Ok(())
}

fn prune_batch_repair_plans(plans: &mut BTreeMap<String, BatchRepairPlan>) {
    plans.retain(|_, plan| plan.created_at.elapsed() <= BATCH_REPAIR_TTL);
    while plans.len() > 32 {
        let oldest = plans
            .iter()
            .min_by_key(|(_, plan)| plan.created_at)
            .map(|(id, _)| id.clone());
        if let Some(id) = oldest {
            plans.remove(&id);
        } else {
            break;
        }
    }
}
fn compact_batch_preview(result: &BatchTxResult, include_diff: bool) -> Value {
    let failed_operations: Vec<Value> = result
        .results
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            !item
                .message
                .starts_with("Dry-run validated by Tree-Sitter AST.")
        })
        .map(|(operation_id, item)| {
            json!({
                "operationId": operation_id,
                "file": item.file,
                "message": item.message,
                "syntaxErrors": item.syntax_errors
            })
        })
        .collect();
    let summary = json!({
        "valid": !result.rolled_back,
        "operationCount": result.results.len(),
        "failedOperations": failed_operations,
        "filesModified": 0,
        "message": result.message
    });
    if include_diff {
        json!({ "summary": summary, "diffPreview": result })
    } else {
        summary
    }
}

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
        !self.committed && !self.rolled_back && self.message.contains("PARTIAL ROLLBACK FAILURE")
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
        !self.committed && !self.rolled_back && self.message.contains("PARTIAL ROLLBACK FAILURE")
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

fn wal_health_label(health: &JournalHealth) -> &'static str {
    match health {
        JournalHealth::Healthy => "healthy",
        JournalHealth::RecoveryRequired { .. } => "recovery_required",
        JournalHealth::StorageFailure { .. } => "storage_failure",
        JournalHealth::Corrupted { .. } => "corrupted",
    }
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

#[allow(clippy::too_many_arguments)]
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
                index.invalidate_paths(snapshots.iter().map(|s| s.path.as_path()));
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
                index.invalidate_paths(snapshots.iter().map(|s| s.path.as_path()));
                index.sync_incremental();
                return err_json(&res);
            }
        }
    }

    if let Some(id) = recorded_tx_id {
        if let Err(commit_err) = journal.commit(&id) {
            match restore_files(&snapshots) {
                Ok(_) => match journal.discard(&id) {
                    Ok(_) => {
                        res.mark_semantic_rollback(
                            format!("WAL COMMIT FAILED (rolled back atomically): {}", commit_err),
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
                },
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
            index.invalidate_paths(snapshots.iter().map(|s| s.path.as_path()));
            index.sync_incremental();
            return err_json(&res);
        }
        res.set_tx_id(id);
    }
    index.invalidate_paths(snapshots.iter().map(|s| s.path.as_path()));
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
        "flutter_analyze" => Some((
            "flutter",
            &["analyze", "--no-fatal-infos", "--no-fatal-warnings"],
        )),
        "dart_analyze" => Some(("dart", &["analyze"])),
        "tsc" => Some(("npx", &["tsc", "--noEmit"])),
        "pytest" => Some(("pytest", &["-q"])),
        "dotnet_build" => Some(("dotnet", &["build", "--nologo", "-v", "q"])),
        "go_vet" => Some(("go", &["vet", "./..."])),
        "go_test" => Some(("go", &["test", "./..."])),
        "mvn_compile" => Some(("mvn", &["-q", "test-compile"])),
        "gradle_compile" => Some(("gradle", &["compileKotlin"])),
        "python_compile" => Some(("python3", &["-m", "compileall", "-q", "."])),
        "python_unittest" => Some(("python3", &["-m", "unittest"])),
        _ => None,
    }
}

fn run_javac_check(root: &Path, timeout: Duration) -> std::io::Result<std::process::Output> {
    let mut java_files: Vec<String> = Vec::new();
    let mut builder = WalkBuilder::new(root);
    builder
        .standard_filters(true)
        .hidden(true)
        .filter_entry(|entry| {
            let name = entry.file_name().to_str().unwrap_or("");
            name != ".git" && name != "target" && name != "build" && name != "out"
        });
    for entry_res in builder.build() {
        let Ok(entry) = entry_res else { continue };
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let path = entry.path();
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("java"))
        {
            let rel = path.strip_prefix(root).unwrap_or(path);
            java_files.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    if java_files.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "No .java source files found in workspace.",
        ));
    }
    java_files.sort();
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_out = std::env::temp_dir().join(format!("storm_javac_{}_{}", std::process::id(), ts));
    fs::create_dir_all(&tmp_out)?;
    let mut args: Vec<String> = vec![
        "-proc:none".to_string(),
        "-d".to_string(),
        tmp_out.to_string_lossy().into_owned(),
    ];
    args.extend(java_files);
    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let res = run_command_with_timeout("javac", &arg_refs, root, timeout);
    let _ = fs::remove_dir_all(&tmp_out);
    res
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

const UNITY_MISSING_CSPROJ_HINT: &str = "Unity project detected (Assets/ + ProjectSettings/) without generated .csproj/.sln files. Regenerate project files in Unity Editor (Edit > Preferences > External Tools > Regenerate project files) to enable dotnet_build semantic checks; until then, use verify='syntax' (Tree-Sitter AST only; verify C# using directives manually).";

fn has_dotnet_project(root: &Path) -> bool {
    let Ok(entries) = fs::read_dir(root) else {
        return false;
    };
    entries.flatten().any(|e| {
        e.path()
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("csproj") || ext.eq_ignore_ascii_case("sln")
            })
    })
}

fn is_unity_project_without_csproj(root: &Path) -> bool {
    if has_dotnet_project(root) {
        return false;
    }
    if root.join("Assets").is_dir() && root.join("ProjectSettings").is_dir() {
        return true;
    }
    root.file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case("Assets"))
        && root
            .parent()
            .is_some_and(|p| p.join("ProjectSettings").is_dir() && !has_dotnet_project(p))
}

fn run_semantic_gate(root: &Path, args: &Value) -> Result<String, String> {
    let preset = match args.get("checkPreset").and_then(|v| v.as_str()) {
        Some(p) => p,
        None => detect_check_preset(root).ok_or_else(|| {
            if is_unity_project_without_csproj(root) {
                UNITY_MISSING_CSPROJ_HINT.to_string()
            } else {
                "verify='check' could not auto-detect a checker preset; pass checkPreset explicitly."
                    .to_string()
            }
        })?,
    };
    if preset == "dotnet_build" && is_unity_project_without_csproj(root) {
        return Err(UNITY_MISSING_CSPROJ_HINT.to_string());
    }
    let timeout = Duration::from_secs(
        args.get("checkTimeoutSecs")
            .and_then(|v| v.as_u64())
            .unwrap_or(60)
            .clamp(5, 300),
    );
    let run_res = if preset == "javac" {
        run_javac_check(root, timeout)
    } else {
        let Some((prog, cmd_args)) = preset_command(preset) else {
            return Err(format!("Unsupported checkPreset: '{}'", preset));
        };
        run_command_with_timeout(prog, cmd_args, root, timeout)
    };
    match run_res {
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

type SearchHit = (usize, usize, String, Option<String>);

fn scan_file_matches<'a>(
    rel: &'a str,
    content: &str,
    re: &regex::Regex,
    context_lines: usize,
) -> Option<(&'a str, Vec<SearchHit>)> {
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

    let mut per_file_hits: Vec<(String, Vec<SearchHit>)> = if file_keys.len() >= 64 {
        file_keys
            .par_iter()
            .copied()
            .filter_map(|rel| {
                let (content, _) = index.files.get(rel)?;
                scan_file_matches(rel, content, &re, context_lines)
                    .map(|(r, h)| (r.to_string(), h))
            })
            .collect()
    } else {
        file_keys
            .iter()
            .copied()
            .filter_map(|rel| {
                let (content, _) = index.files.get(rel)?;
                scan_file_matches(rel, content, &re, context_lines)
                    .map(|(r, h)| (r.to_string(), h))
            })
            .collect()
    };

    // Also scan .gitignore-filtered non-AST text files (e.g. .html, .css, .json, .xml, .md)
    // when explicit `extensions` are requested and aren't fully covered by AST index.
    if !extensions.is_empty() {
        let mut extra_rels: Vec<(String, PathBuf)> = Vec::new();
        let mut builder = WalkBuilder::new(&index.canonical_root);
        builder
            .standard_filters(true)
            .hidden(true)
            .filter_entry(|entry| entry.file_name().to_str() != Some(".git"));
        for entry_res in builder.build() {
            let Ok(entry) = entry_res else { continue };
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                continue;
            }
            let abs = entry.path();
            let ext = abs
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if !extensions.iter().any(|wanted| wanted == &ext) {
                continue;
            }
            let rel = abs
                .strip_prefix(&index.canonical_root)
                .or_else(|_| abs.strip_prefix(&index.root))
                .unwrap_or(abs)
                .to_string_lossy()
                .replace('\\', "/");
            if index.files.contains_key(&rel) {
                continue;
            }
            if exclude_tests && is_test_path(&rel) {
                continue;
            }
            if !include_filters.is_empty()
                && !include_filters.iter().any(|inc| rel.contains(inc.as_str()))
            {
                continue;
            }
            if exclude_filters.iter().any(|exc| rel.contains(exc.as_str())) {
                continue;
            }
            extra_rels.push((rel, abs.to_path_buf()));
        }
        if !extra_rels.is_empty() {
            const MAX_UNINDEXED_FILE_BYTES: u64 = 2 * 1024 * 1024;
            extra_rels.sort_by(|(a, _), (b, _)| {
                is_test_path(a)
                    .cmp(&is_test_path(b))
                    .then_with(|| a.matches('/').count().cmp(&b.matches('/').count()))
                    .then_with(|| a.cmp(b))
            });
            for (rel, abs) in extra_rels {
                let Ok(meta) = fs::metadata(&abs) else {
                    continue;
                };
                if meta.len() > MAX_UNINDEXED_FILE_BYTES {
                    continue;
                }
                let Ok(bytes) = fs::read(&abs) else {
                    continue;
                };
                if bytes.contains(&0) {
                    continue;
                }
                let Ok(content) = String::from_utf8(bytes) else {
                    continue;
                };
                if let Some((_, hits)) = scan_file_matches(&rel, &content, &re, context_lines) {
                    per_file_hits.push((rel, hits));
                }
            }
        }
    }

    let mut matches = Vec::new();
    let mut matched_files: HashSet<String> = HashSet::new();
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
            let mut entry_tokens = estimate_tokens(&rel) + estimate_tokens(&snippet) + 12;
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
            matched_files.insert(rel.clone());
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

fn handle_list_files(args: &Value, index: &WorkspaceIndex) -> Value {
    let dir_arg = args
        .get("dir")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .unwrap_or("");
    let target_dir = if dir_arg.is_empty() || dir_arg == "." {
        index.canonical_root.clone()
    } else {
        match index.resolve_safe(dir_arg) {
            Ok(p) => p,
            Err(e) => return err_text(e),
        }
    };
    if !target_dir.is_dir() {
        return err_text(format!("Directory does not exist: '{}'", dir_arg));
    }

    let extensions: Vec<String> = parse_string_array(args, "extensions")
        .into_iter()
        .map(|e| e.trim_start_matches('.').to_ascii_lowercase())
        .collect();
    let max_depth = args
        .get("maxDepth")
        .and_then(|v| v.as_u64())
        .map(|d| d.clamp(1, 20) as usize);
    let max_entries = args
        .get("maxEntries")
        .and_then(|v| v.as_u64())
        .unwrap_or(200)
        .clamp(1, 1000) as usize;
    let include_hidden = args
        .get("includeHidden")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let mut builder = WalkBuilder::new(&target_dir);
    builder
        .standard_filters(true)
        .hidden(!include_hidden)
        .filter_entry(|entry| entry.file_name().to_str() != Some(".git"));
    if let Some(depth) = max_depth {
        builder.max_depth(Some(depth));
    }

    let mut files = Vec::new();
    for entry_res in builder.build() {
        let Ok(entry) = entry_res else { continue };
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let abs = entry.path();
        let rel = abs
            .strip_prefix(&index.canonical_root)
            .or_else(|_| abs.strip_prefix(&index.root))
            .unwrap_or(abs)
            .to_string_lossy()
            .replace('\\', "/");
        if !extensions.is_empty() {
            let ext = abs
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if !extensions.iter().any(|wanted| wanted == &ext) {
                continue;
            }
        }
        files.push(rel);
    }

    files.sort();
    let total_files = files.len();
    let truncated = total_files > max_entries;
    if truncated {
        files.truncate(max_entries);
    }

    ok_json(&json!({
        "dir": if dir_arg.is_empty() { "." } else { dir_arg },
        "totalFiles": total_files,
        "returnedFiles": files.len(),
        "truncated": truncated,
        "files": files
    }))
}

fn handle_git_status(args: &Value, index: &WorkspaceIndex) -> Value {
    let prefix = args
        .get("pathPrefix")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().replace('\\', "/"))
        .map(|s| {
            s.trim_start_matches("./")
                .trim_start_matches('/')
                .to_string()
        })
        .filter(|s| !s.is_empty());

    let git_out = match run_command_with_timeout(
        "git",
        &["status", "--porcelain", "-uall"],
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

    let mut staged = Vec::new();
    let mut modified = Vec::new();
    let mut untracked = Vec::new();
    let mut deleted = Vec::new();
    let mut renamed = Vec::new();
    let mut entries = Vec::new();

    for line in git_out.lines() {
        if line.len() < 4 {
            continue;
        }
        let xy = &line[..2];
        let raw_path = line[3..].trim().trim_matches('"').replace('\\', "/");
        if let Some(ref pfx) = prefix {
            let matches_pfx = raw_path.starts_with(pfx.as_str())
                || raw_path
                    .split(" -> ")
                    .any(|part| part.trim().trim_matches('"').starts_with(pfx.as_str()));
            if !matches_pfx {
                continue;
            }
        }

        let bytes = xy.as_bytes();
        let x = bytes[0];
        let y = bytes[1];
        if xy == "??" {
            untracked.push(raw_path.clone());
        } else {
            if x == b'R' || y == b'R' {
                renamed.push(raw_path.clone());
            }
            if x == b'D' || y == b'D' {
                deleted.push(raw_path.clone());
            }
            if x != b' ' && x != b'?' {
                staged.push(raw_path.clone());
            }
            if y != b' ' && y != b'?' {
                modified.push(raw_path.clone());
            }
        }
        entries.push(json!({ "status": xy, "path": raw_path }));
    }

    ok_json(&json!({
        "clean": entries.is_empty(),
        "totalChanged": entries.len(),
        "staged": staged,
        "modified": modified,
        "untracked": untracked,
        "deleted": deleted,
        "renamed": renamed,
        "entries": entries
    }))
}

fn validate_xml_well_formed(source: &str, require_plist_root: bool) -> Vec<Value> {
    let mut errors = Vec::new();
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut col = 1usize;
    let mut stack: Vec<(String, usize, usize)> = Vec::new();
    let mut root_tag: Option<String> = None;
    let mut root_count = 0usize;

    let advance = |idx: &mut usize, ln: &mut usize, cl: &mut usize, count: usize| {
        for _ in 0..count {
            if *idx < bytes.len() {
                if bytes[*idx] == b'\n' {
                    *ln += 1;
                    *cl = 1;
                } else {
                    *cl += 1;
                }
                *idx += 1;
            }
        }
    };

    while i < len {
        if bytes[i] != b'<' {
            advance(&mut i, &mut line, &mut col, 1);
            continue;
        }
        let start_line = line;
        let start_col = col;
        let rest = &source[i..];

        if let Some(after_open) = rest.strip_prefix("<!--") {
            if let Some(end_off) = after_open.find("-->") {
                advance(&mut i, &mut line, &mut col, 4 + end_off + 3);
                continue;
            } else {
                errors.push(json!({
                    "kind": "XML_UNCLOSED_COMMENT",
                    "line": start_line,
                    "column": start_col,
                    "snippet": "Unclosed XML comment '<!--'"
                }));
                break;
            }
        }
        if let Some(after_open) = rest.strip_prefix("<![CDATA[") {
            if let Some(end_off) = after_open.find("]]>") {
                advance(&mut i, &mut line, &mut col, 9 + end_off + 3);
                continue;
            } else {
                errors.push(json!({
                    "kind": "XML_UNCLOSED_CDATA",
                    "line": start_line,
                    "column": start_col,
                    "snippet": "Unclosed CDATA section"
                }));
                break;
            }
        }
        if let Some(after_open) = rest.strip_prefix("<?") {
            if let Some(end_off) = after_open.find("?>") {
                advance(&mut i, &mut line, &mut col, 2 + end_off + 2);
                continue;
            } else {
                errors.push(json!({
                    "kind": "XML_UNCLOSED_PI",
                    "line": start_line,
                    "column": start_col,
                    "snippet": "Unclosed XML processing instruction '<?'"
                }));
                break;
            }
        }
        if rest.starts_with("<!") {
            advance(&mut i, &mut line, &mut col, 2);
            let mut bracket_depth = 0usize;
            let mut quote: Option<u8> = None;
            let mut closed = false;
            while i < len {
                let b = bytes[i];
                if let Some(q) = quote {
                    if b == q {
                        quote = None;
                    }
                } else {
                    match b {
                        b'"' | b'\'' => quote = Some(b),
                        b'[' => bracket_depth += 1,
                        b']' => bracket_depth = bracket_depth.saturating_sub(1),
                        b'>' if bracket_depth == 0 => {
                            advance(&mut i, &mut line, &mut col, 1);
                            closed = true;
                            break;
                        }
                        _ => {}
                    }
                }
                advance(&mut i, &mut line, &mut col, 1);
            }
            if !closed {
                errors.push(json!({
                    "kind": "XML_UNCLOSED_DECL",
                    "line": start_line,
                    "column": start_col,
                    "snippet": "Unclosed XML declaration '<!...'"
                }));
                break;
            }
            continue;
        }
        if rest.starts_with("</") {
            advance(&mut i, &mut line, &mut col, 2);
            let name_start = i;
            while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                advance(&mut i, &mut line, &mut col, 1);
            }
            let close_name = &source[name_start..i];
            while i < len && bytes[i].is_ascii_whitespace() {
                advance(&mut i, &mut line, &mut col, 1);
            }
            if i >= len || bytes[i] != b'>' {
                errors.push(json!({
                    "kind": "XML_MALFORMED_CLOSING_TAG",
                    "line": start_line,
                    "column": start_col,
                    "snippet": format!("Malformed closing tag '</{}'", close_name)
                }));
                break;
            }
            advance(&mut i, &mut line, &mut col, 1);
            match stack.pop() {
                Some((open_name, _, _)) if open_name == close_name => {}
                Some((open_name, open_line, _)) => {
                    errors.push(json!({
                        "kind": "XML_MISMATCHED_TAG",
                        "line": start_line,
                        "column": start_col,
                        "snippet": format!(
                            "Closing tag '</{}>' does not match '<{}>' opened at line {}",
                            close_name, open_name, open_line
                        )
                    }));
                }
                None => {
                    errors.push(json!({
                        "kind": "XML_UNEXPECTED_CLOSING_TAG",
                        "line": start_line,
                        "column": start_col,
                        "snippet": format!("Unexpected closing tag '</{}>' with no matching open tag", close_name)
                    }));
                }
            }
            continue;
        }

        advance(&mut i, &mut line, &mut col, 1);
        let name_start = i;
        while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' && bytes[i] != b'/' {
            advance(&mut i, &mut line, &mut col, 1);
        }
        let tag_name = &source[name_start..i];
        if tag_name.is_empty() {
            errors.push(json!({
                "kind": "XML_EMPTY_TAG_NAME",
                "line": start_line,
                "column": start_col,
                "snippet": "Expected XML tag name after '<'"
            }));
            continue;
        }

        let mut quote: Option<u8> = None;
        let mut self_closing = false;
        let mut tag_closed = false;
        while i < len {
            let b = bytes[i];
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                }
                advance(&mut i, &mut line, &mut col, 1);
            } else if b == b'"' || b == b'\'' {
                quote = Some(b);
                advance(&mut i, &mut line, &mut col, 1);
            } else if b == b'/' && i + 1 < len && bytes[i + 1] == b'>' {
                self_closing = true;
                tag_closed = true;
                advance(&mut i, &mut line, &mut col, 2);
                break;
            } else if b == b'>' {
                tag_closed = true;
                advance(&mut i, &mut line, &mut col, 1);
                break;
            } else if b == b'<' {
                errors.push(json!({
                    "kind": "XML_UNCLOSED_TAG",
                    "line": start_line,
                    "column": start_col,
                    "snippet": format!("Unclosed tag '<{}' before nested '<'", tag_name)
                }));
                break;
            } else {
                advance(&mut i, &mut line, &mut col, 1);
            }
        }

        if quote.is_some() {
            errors.push(json!({
                "kind": "XML_UNCLOSED_ATTR_QUOTE",
                "line": start_line,
                "column": start_col,
                "snippet": format!("Unclosed attribute quote inside '<{}'", tag_name)
            }));
            break;
        }
        if !tag_closed {
            errors.push(json!({
                "kind": "XML_UNCLOSED_TAG",
                "line": start_line,
                "column": start_col,
                "snippet": format!("Unclosed opening tag '<{}'", tag_name)
            }));
            break;
        }

        if stack.is_empty() {
            root_count += 1;
            if root_tag.is_none() {
                root_tag = Some(tag_name.to_string());
            }
        }
        if !self_closing {
            stack.push((tag_name.to_string(), start_line, start_col));
        }
    }

    for (unclosed, uline, ucol) in stack.into_iter().rev() {
        errors.push(json!({
            "kind": "XML_UNCLOSED_TAG",
            "line": uline,
            "column": ucol,
            "snippet": format!("Unclosed XML element '<{}>'", unclosed)
        }));
    }

    if errors.is_empty() {
        if root_count == 0 {
            errors.push(json!({
                "kind": "XML_MISSING_ROOT",
                "line": 1,
                "column": 1,
                "snippet": "XML document has no root element"
            }));
        } else if root_count > 1 {
            errors.push(json!({
                "kind": "XML_MULTIPLE_ROOTS",
                "line": 1,
                "column": 1,
                "snippet": format!("XML document has {} root elements (expected 1)", root_count)
            }));
        } else if require_plist_root && root_tag.as_deref() != Some("plist") {
            errors.push(json!({
                "kind": "PLIST_INVALID_ROOT",
                "line": 1,
                "column": 1,
                "snippet": format!(
                    "Expected root element '<plist>', found '<{}>'",
                    root_tag.as_deref().unwrap_or("")
                )
            }));
        }
    }
    errors
}

fn get_file_path_arg(args: &Value) -> Option<&str> {
    args.get("filePath")
        .or_else(|| args.get("path"))
        .and_then(|v| v.as_str())
}

fn validate_css_syntax(source: &str) -> Vec<Value> {
    let mut errors: Vec<Value> = Vec::new();
    let bytes = source.as_bytes();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut col = 1usize;
    let mut stack: Vec<(char, usize, usize)> = Vec::new();

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            let start_line = line;
            let start_col = col;
            i += 2;
            col += 2;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    i += 2;
                    col += 2;
                    closed = true;
                    break;
                }
                if bytes[i] == b'\n' {
                    line += 1;
                    col = 1;
                } else {
                    col += 1;
                }
                i += 1;
            }
            if !closed {
                errors.push(json!({
                    "kind": "CSS_UNCLOSED_COMMENT",
                    "line": start_line,
                    "column": start_col,
                    "snippet": "Unclosed CSS comment '/*'"
                }));
            }
            continue;
        }
        if b == b'"' || b == b'\'' {
            let quote = b;
            let start_line = line;
            let start_col = col;
            i += 1;
            col += 1;
            let mut closed = false;
            while i < bytes.len() {
                let c = bytes[i];
                if c == b'\\' && i + 1 < bytes.len() {
                    if bytes[i + 1] == b'\n' {
                        line += 1;
                        col = 1;
                    } else {
                        col += 2;
                    }
                    i += 2;
                    continue;
                }
                if c == quote {
                    i += 1;
                    col += 1;
                    closed = true;
                    break;
                }
                if c == b'\n' {
                    break;
                }
                col += 1;
                i += 1;
            }
            if !closed {
                errors.push(json!({
                    "kind": "CSS_UNCLOSED_STRING",
                    "line": start_line,
                    "column": start_col,
                    "snippet": format!("Unclosed CSS string literal starting with {}", quote as char)
                }));
            }
            continue;
        }
        match b {
            b'{' | b'(' => stack.push((b as char, line, col)),
            b'}' | b')' => {
                let expected = if b == b'}' { '{' } else { '(' };
                match stack.last().copied() {
                    Some((open, _, _)) if open == expected => {
                        stack.pop();
                    }
                    Some((open, open_line, open_col)) => {
                        errors.push(json!({
                            "kind": "CSS_MISMATCHED_DELIMITER",
                            "line": line,
                            "column": col,
                            "snippet": format!("Unexpected '{}' (open '{}' at {}:{})", b as char, open, open_line, open_col)
                        }));
                    }
                    None => {
                        errors.push(json!({
                            "kind": "CSS_UNMATCHED_CLOSER",
                            "line": line,
                            "column": col,
                            "snippet": format!("Unmatched closing '{}'", b as char)
                        }));
                    }
                }
            }
            _ => {}
        }
        if b == b'\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
        i += 1;
    }

    for (open, open_line, open_col) in stack {
        errors.push(json!({
            "kind": "CSS_UNCLOSED_DELIMITER",
            "line": open_line,
            "column": open_col,
            "snippet": format!("Unclosed '{}'", open)
        }));
    }
    errors
}

fn is_html_void_tag(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn html_attr_has_src(attrs: &str) -> bool {
    let lower = attrs.to_ascii_lowercase();
    lower.split_whitespace().any(|tok| {
        tok == "src"
            || tok.starts_with("src=")
            || tok.contains(" src=")
            || tok.starts_with("src\"")
    })
}

fn html_script_is_js(attrs: &str) -> bool {
    let lower = attrs.to_ascii_lowercase();
    let Some(idx) = lower.find("type=") else {
        return true;
    };
    let rest = lower[idx + 5..].trim_start();
    let val = if let Some(stripped) = rest.strip_prefix('"') {
        stripped.split('"').next().unwrap_or("")
    } else if let Some(stripped) = rest.strip_prefix('\'') {
        stripped.split('\'').next().unwrap_or("")
    } else {
        rest.split_whitespace().next().unwrap_or("")
    };
    val.is_empty()
        || val.contains("javascript")
        || val.contains("ecmascript")
        || val == "module"
}

fn line_at_byte(source: &str, byte_idx: usize) -> usize {
    source[..byte_idx.min(source.len())]
        .bytes()
        .filter(|&b| b == b'\n')
        .count()
        + 1
}

fn validate_html_syntax(source: &str) -> Vec<Value> {
    let mut errors: Vec<Value> = Vec::new();
    let mut stack: Vec<(String, usize)> = Vec::new();
    let mut i = 0usize;
    let bytes = source.as_bytes();

    while i < bytes.len() {
        let Some(rel_lt) = source[i..].find('<') else {
            break;
        };
        let lt = i + rel_lt;
        let line = line_at_byte(source, lt);
        let rest = &source[lt..];

        if let Some(after_open) = rest.strip_prefix("<!--") {
            if let Some(end_rel) = after_open.find("-->") {
                i = lt + 4 + end_rel + 3;
                continue;
            } else {
                errors.push(json!({
                    "kind": "HTML_UNCLOSED_COMMENT",
                    "line": line,
                    "column": 1,
                    "snippet": "Unclosed HTML comment '<!--'"
                }));
                break;
            }
        }
        if rest.starts_with("<!") || rest.starts_with("<?") {
            if let Some(gt_rel) = rest.find('>') {
                i = lt + gt_rel + 1;
                continue;
            } else {
                errors.push(json!({
                    "kind": "HTML_UNCLOSED_DECLARATION",
                    "line": line,
                    "column": 1,
                    "snippet": "Unclosed HTML declaration/processing instruction"
                }));
                break;
            }
        }

        // Find closing '>' respecting quoted attribute values
        let mut gt = None;
        let mut quote: Option<u8> = None;
        let mut j = lt + 1;
        while j < bytes.len() {
            let b = bytes[j];
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                }
            } else if b == b'"' || b == b'\'' {
                quote = Some(b);
            } else if b == b'>' {
                gt = Some(j);
                break;
            }
            j += 1;
        }
        let Some(gt_idx) = gt else {
            errors.push(json!({
                "kind": "HTML_UNCLOSED_TAG",
                "line": line,
                "column": 1,
                "snippet": "Unclosed HTML tag '<'"
            }));
            break;
        };

        let inner = source[lt + 1..gt_idx].trim();
        i = gt_idx + 1;
        if inner.is_empty() {
            continue;
        }

        if let Some(close_rest) = inner.strip_prefix('/') {
            let tag = close_rest
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if tag.is_empty() || is_html_void_tag(&tag) {
                continue;
            }
            if let Some(pos) = stack.iter().rposition(|(t, _)| t == &tag) {
                let unclosed = stack.split_off(pos + 1);
                for (ut, ul) in unclosed {
                    errors.push(json!({
                        "kind": "HTML_UNCLOSED_ELEMENT",
                        "line": ul,
                        "column": 1,
                        "snippet": format!("Unclosed HTML element '<{}>' before '</{}>'", ut, tag)
                    }));
                }
                stack.pop();
            } else {
                errors.push(json!({
                    "kind": "HTML_UNMATCHED_CLOSING_TAG",
                    "line": line,
                    "column": 1,
                    "snippet": format!("Unmatched closing tag '</{}>'", tag)
                }));
            }
            continue;
        }

        let self_closing = inner.ends_with('/');
        let inner_trimmed = if self_closing {
            inner[..inner.len() - 1].trim_end()
        } else {
            inner
        };
        let mut split_idx = inner_trimmed.len();
        for (k, ch) in inner_trimmed.char_indices() {
            if ch.is_ascii_whitespace() {
                split_idx = k;
                break;
            }
        }
        let tag = inner_trimmed[..split_idx].to_ascii_lowercase();
        let attrs = inner_trimmed[split_idx..].trim();
        if tag.is_empty() || !tag.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b':') {
            continue;
        }

        if !self_closing && (tag == "script" || tag == "style") {
            let close_needle = format!("</{}", tag);
            let body_start = i;
            let body_start_line = line_at_byte(source, body_start);
            let lower_tail = source[body_start..].to_ascii_lowercase();
            let Some(end_rel) = lower_tail.find(&close_needle) else {
                errors.push(json!({
                    "kind": "HTML_UNCLOSED_ELEMENT",
                    "line": line,
                    "column": 1,
                    "snippet": format!("Unclosed '<{}>' block", tag)
                }));
                break;
            };
            let body = &source[body_start..body_start + end_rel];
            let after_close_rel = source[body_start + end_rel..].find('>');
            i = match after_close_rel {
                Some(gt_rel) => body_start + end_rel + gt_rel + 1,
                None => source.len(),
            };

            if tag == "script" && !body.trim().is_empty() && !html_attr_has_src(attrs) && html_script_is_js(attrs) {
                let parsed = storm_ast::parse_source(Path::new("inline.js"), body);
                for err in parsed.syntax_errors {
                    let mapped_line = body_start_line + err.line.saturating_sub(1);
                    errors.push(json!({
                        "kind": "HTML_INLINE_JS_SYNTAX_ERROR",
                        "line": mapped_line,
                        "column": err.column,
                        "snippet": err.snippet
                    }));
                }
            } else if tag == "style" && !body.trim().is_empty() {
                for mut err in validate_css_syntax(body) {
                    if let Some(obj) = err.as_object_mut() {
                        if let Some(l) = obj.get("line").and_then(|v| v.as_u64()) {
                            obj.insert("line".to_string(), json!(body_start_line as u64 + l.saturating_sub(1)));
                        }
                        obj.insert("kind".to_string(), json!("HTML_INLINE_CSS_SYNTAX_ERROR"));
                    }
                    errors.push(err);
                }
            }
            continue;
        }

        if !self_closing && !is_html_void_tag(&tag) {
            stack.push((tag, line));
        }
    }

    for (tag, line) in stack {
        errors.push(json!({
            "kind": "HTML_UNCLOSED_ELEMENT",
            "line": line,
            "column": 1,
            "snippet": format!("Unclosed HTML element '<{}>'", tag)
        }));
    }

    errors
}

fn verify_structured_syntax(path: &Path, code: &str) -> Option<(&'static str, Vec<Value>)> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())?;
    match ext.as_str() {
        "json" | "arb" => match serde_json::from_str::<Value>(code) {
            Ok(_) => Some(("json", Vec::new())),
            Err(e) => Some((
                "json",
                vec![json!({
                    "kind": "JSON_SYNTAX_ERROR",
                    "line": e.line(),
                    "column": e.column(),
                    "snippet": e.to_string()
                })],
            )),
        },
        "plist" => Some(("plist", validate_xml_well_formed(code, true))),
        "xml" | "csproj" | "svg" | "xaml" | "xcscheme" | "entitlements" => {
            Some(("xml", validate_xml_well_formed(code, false)))
        }
        "html" | "htm" => Some(("html", validate_html_syntax(code))),
        "css" => Some(("css", validate_css_syntax(code))),
        _ => None,
    }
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
        "storm_list_files" => handle_list_files(args, index),
        "storm_git_status" => handle_git_status(args, index),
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

            let mut extra_raw_seeds: Vec<String> = Vec::new();
            if let Some(extra) = args.get("seedFiles").and_then(|v| v.as_array()) {
                for e in extra.iter().filter_map(|v| v.as_str()) {
                    if e != target && !extra_raw_seeds.iter().any(|s| s == e) {
                        extra_raw_seeds.push(e.to_string());
                    }
                }
            }

            let mut batch_inputs: Vec<&str> = Vec::with_capacity(1 + extra_raw_seeds.len());
            batch_inputs.push(target);
            for s in &extra_raw_seeds {
                batch_inputs.push(s.as_str());
            }
            let mut admitted = index.admit_explicit_files_batch(&batch_inputs).into_iter();
            let target_norm = match admitted.next() {
                Some(Ok(norm)) => norm,
                Some(Err(ExplicitFileError::Security(msg)))
                | Some(Err(ExplicitFileError::Ineligible(msg))) => {
                    return err_text(msg);
                }
                None => return err_text("Missing required argument: targetFile"),
            };

            let mut seeds: Vec<String> = Vec::with_capacity(1 + extra_raw_seeds.len());
            seeds.push(target_norm);
            let mut omitted_seeds: Vec<Value> = Vec::new();
            for (raw_seed, res) in extra_raw_seeds.iter().zip(admitted) {
                match res {
                    Ok(norm) => {
                        if !seeds.iter().any(|s| s == &norm) {
                            seeds.push(norm);
                        }
                    }
                    Err(ExplicitFileError::Security(msg)) => return err_text(msg),
                    Err(ExplicitFileError::Ineligible(msg)) => {
                        omitted_seeds.push(json!({ "file": raw_seed, "reason": msg }));
                    }
                }
            }

            let mut items = index.context_items();
            if exclude_tests {
                items.retain(|rel, _| seeds.iter().any(|s| s == rel) || !is_test_path(rel));
            }
            let effective_target = seeds[0].as_str();
            let graph = index.dependency_graph();
            let report = if let Some(cap) = args.get("hopCap").and_then(|v| v.as_u64()) {
                let first_only = args.get("seedFull").and_then(|v| v.as_str()) != Some("all");
                graph.pack_context_hop1(&seeds, &items, budget, cap as usize, first_only)
            } else if seeds.len() > 1 {
                let first_only = args.get("seedFull").and_then(|v| v.as_str()) != Some("all");
                graph.pack_context_hop1(&seeds, &items, budget, 3, first_only)
            } else {
                graph.pack_context(effective_target, &items, budget)
            };

            let included: HashSet<&str> = report.slices.iter().map(|s| s.file.as_str()).collect();
            for sf in &seeds {
                if !included.contains(sf.as_str()) {
                    omitted_seeds.push(json!({
                        "file": sf,
                        "reason": "Omitted because token budget was exhausted before this seed could be included"
                    }));
                }
            }

            if omitted_seeds.is_empty() {
                ok_json(&report)
            } else {
                let mut val = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("omittedSeeds".to_string(), json!(omitted_seeds));
                }
                ok_json(&val)
            }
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
            let Some(rel) = get_file_path_arg(args) else {
                return err_text("Missing required argument: filePath");
            };
            let Some(old_text) = args.get("oldText").and_then(|v| v.as_str()) else {
                return err_text("Missing required argument: oldText");
            };
            let Some(new_text) = args.get("newText").and_then(|v| v.as_str()) else {
                return err_text("Missing required argument: newText");
            };
            let replace_all = args
                .get("replaceAll")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let expected_matches = match args.get("expectedMatches") {
                None | Some(Value::Null) => None,
                Some(v) => match v.as_u64() {
                    Some(n) if n > 0 => Some(n as usize),
                    _ => return err_text("Invalid argument: expectedMatches must be a positive integer"),
                },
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

            let prepared_tx_id = match prepare_wal_tx("storm_edit_tx", dry_run, &snapshots, journal)
            {
                Ok(id) => id,
                Err(err_val) => return err_val,
            };
            let res = apply_transactional_replace_with_options(
                &abs,
                old_text,
                new_text,
                replace_all,
                expected_matches,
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
            let Some(rel) = get_file_path_arg(args) else {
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
            if mode != VerifyMode::None {
                if let Some((fmt, errs)) = verify_structured_syntax(&abs, content) {
                    if !errs.is_empty() {
                        return err_json(&json!({
                            "committed": false,
                            "rolled_back": true,
                            "dry_run": dry_run,
                            "tx_id": null,
                            "file": rel,
                            "message": format!(
                                "ATOMIC ROLLBACK: {} syntax validation found {} error(s). Disk was NOT modified.",
                                fmt.to_ascii_uppercase(),
                                errs.len()
                            ),
                            "syntax_errors": errs,
                            "lines_before": 0,
                            "lines_after": content.lines().count()
                        }));
                    }
                }
            }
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
            let hop_cap = args.get("hopCap").and_then(|v| v.as_u64()).unwrap_or(3) as usize;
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

            let raw_modified: Vec<String> = git_out
                .lines()
                .filter(|line| line.len() > 3)
                .map(|line| line[3..].trim().replace('\\', "/"))
                .collect();
            let mod_refs: Vec<&str> = raw_modified.iter().map(|s| s.as_str()).collect();
            let mut modified: Vec<String> = Vec::new();
            for norm in index
                .admit_explicit_files_batch(&mod_refs)
                .into_iter()
                .flatten()
            {
                if !modified.contains(&norm) {
                    modified.push(norm);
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
            let action = args
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("commit");
            let plan_id = args
                .get("planId")
                .and_then(|v| v.as_str())
                .map(str::to_owned);

            if action == "repair" {
                let Some(id) = plan_id.as_deref() else {
                    return err_text("repair requires planId");
                };
                let Some(operation_id) = args.get("operationId").and_then(Value::as_u64) else {
                    return err_text("repair requires numeric operationId (zero-based)");
                };
                let Ok(op_index) = usize::try_from(operation_id) else {
                    return err_text("operationId is too large for this platform");
                };
                let replacement_new_text = args.get("newText").and_then(|v| v.as_str());
                let replacement_old_text = args.get("oldText").and_then(|v| v.as_str());
                let replacement_file_path = args.get("filePath").and_then(|v| v.as_str());
                if replacement_new_text.is_none()
                    && replacement_old_text.is_none()
                    && replacement_file_path.is_none()
                {
                    return err_text(
                        "repair requires at least one of newText, oldText, or filePath",
                    );
                }
                let mut plans = match batch_plan_store().lock() {
                    Ok(guard) => guard,
                    Err(_) => {
                        return err_text("Batch repair plan store is unavailable (lock poisoned)")
                    }
                };
                prune_batch_repair_plans(&mut plans);
                let Some(plan) = plans.get_mut(id) else {
                    return err_text("Unknown or expired planId; create a new preview");
                };
                if let Err(e) = batch_plan_files_unchanged(plan) {
                    plans.remove(id);
                    return err_text(e);
                }
                if plan.edits.get(op_index).is_none() {
                    return err_text("operationId is outside this plan");
                }
                if let Some(file_path) = replacement_file_path {
                    let resolved = match index.resolve_safe(file_path) {
                        Ok(path) => path,
                        Err(e) => return err_text(format!("Repaired filePath rejected: {}", e)),
                    };
                    if let Err(e) = fs::read(&resolved) {
                        return err_text(format!("Cannot read repaired target: {}", e));
                    }
                }
                if let Some(old_text) = replacement_old_text {
                    if let Some(edit) = plan.edits.get_mut(op_index) {
                        edit["oldText"] = Value::String(old_text.to_string());
                    }
                }
                if let Some(file_path) = replacement_file_path {
                    if let Some(edit) = plan.edits.get_mut(op_index) {
                        edit["filePath"] = Value::String(file_path.to_string());
                    }
                }
                if let Some(new_text) = replacement_new_text {
                    if let Some(edit) = plan.edits.get_mut(op_index) {
                        edit["newText"] = Value::String(new_text.to_string());
                    }
                }

                let mut repair_items = Vec::with_capacity(plan.edits.len());
                let mut refreshed_hashes = BTreeMap::new();
                for (i, entry) in plan.edits.iter().enumerate() {
                    let Some(rel) = entry.get("filePath").and_then(Value::as_str) else {
                        return err_text(format!("Plan operation #{} has no filePath", i));
                    };
                    let Some(old_text) = entry.get("oldText").and_then(Value::as_str) else {
                        return err_text(format!("Plan operation #{} has no oldText", i));
                    };
                    let Some(new_text) = entry.get("newText").and_then(Value::as_str) else {
                        return err_text(format!("Plan operation #{} has no newText", i));
                    };
                    let path = match index.resolve_safe(rel) {
                        Ok(path) => path,
                        Err(e) => {
                            return err_text(format!("Plan operation #{} path rejected: {}", i, e))
                        }
                    };
                    let bytes = match fs::read(&path) {
                        Ok(bytes) => bytes,
                        Err(e) => {
                            return err_text(format!(
                                "Plan operation #{} cannot read '{}': {}",
                                i, rel, e
                            ))
                        }
                    };
                    refreshed_hashes.insert(path.clone(), content_fingerprint(&bytes));
                    repair_items.push(BatchEditItem {
                        path,
                        old_text: old_text.to_string(),
                        new_text: new_text.to_string(),
                    });
                }
                plan.file_hashes = refreshed_hashes;
                let validation = apply_transactional_batch(&repair_items, plan.verify_syntax, true);
                return ok_json(&json!({
                    "planId": id,
                    "operationId": op_index,
                    "message": "Only the selected operation was repaired. The complete saved batch has been revalidated in memory; no workspace files were modified.",
                    "preview": compact_batch_preview(&validation, false),
                    "operationCount": plan.edits.len()
                }));
            }

            let edits_value = if action == "commit" {
                if let Some(id) = plan_id.as_deref() {
                    let mut plans = match batch_plan_store().lock() {
                        Ok(guard) => guard,
                        Err(_) => {
                            return err_text(
                                "Batch repair plan store is unavailable (lock poisoned)",
                            )
                        }
                    };
                    prune_batch_repair_plans(&mut plans);
                    let Some(plan) = plans.get(id) else {
                        return err_text("Unknown or expired planId; create a new preview");
                    };
                    if let Err(e) = batch_plan_files_unchanged(plan) {
                        plans.remove(id);
                        return err_text(e);
                    }
                    Value::Array(plan.edits.clone())
                } else {
                    args.get("edits").cloned().unwrap_or(Value::Null)
                }
            } else {
                args.get("edits").cloned().unwrap_or(Value::Null)
            };

            let Some(arr) = edits_value.as_array() else {
                return err_text("Missing required argument: edits (array), or planId for commit");
            };
            if arr.is_empty() {
                return err_text("Batch edits cannot be empty");
            }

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
            let mut plan_hashes = BTreeMap::new();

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
                let bytes = match fs::read(&abs) {
                    Ok(b) => b,
                    Err(e) => return err_text(format!("Edit #{} cannot read '{}': {}", i, rel, e)),
                };
                plan_hashes.insert(abs.clone(), content_fingerprint(&bytes));
                let snap = match JournalFileSnapshot::present_from_disk(abs.clone()) {
                    Ok(s) => s,
                    Err(e) => return err_text(format!(
                        "WAL SNAPSHOT FAILED (zero workspace files modified): Edit #{} '{}': {}",
                        i, rel, e
                    )),
                };
                snapshots.push(snap);
                items.push(BatchEditItem {
                    path: abs,
                    old_text: old_text.to_string(),
                    new_text: new_text.to_string(),
                });
            }

            if action == "preview" {
                if arr.len() > MAX_BATCH_PLAN_EDITS {
                    return err_text(format!(
                        "Batch plan exceeds the {}-operation limit",
                        MAX_BATCH_PLAN_EDITS
                    ));
                }
                let plan_bytes = serde_json::to_vec(arr)
                    .map(|bytes| bytes.len())
                    .unwrap_or(usize::MAX);
                if plan_bytes > MAX_BATCH_PLAN_BYTES {
                    return err_text(format!(
                        "Batch plan exceeds the {}-byte storage limit",
                        MAX_BATCH_PLAN_BYTES
                    ));
                }
                let preview = apply_transactional_batch(&items, mode != VerifyMode::None, true);
                let compact_preview = compact_batch_preview(
                    &preview,
                    args.get("includeDiff")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                );
                let id = format!(
                    "batch-plan-{:016x}",
                    NEXT_BATCH_PLAN_ID.fetch_add(1, Ordering::Relaxed)
                );
                let plan = BatchRepairPlan {
                    edits: arr.clone(),
                    file_hashes: plan_hashes,
                    verify_syntax: mode != VerifyMode::None,
                    created_at: Instant::now(),
                };
                let mut plans = match batch_plan_store().lock() {
                    Ok(guard) => guard,
                    Err(_) => {
                        return err_text("Batch repair plan store is unavailable (lock poisoned)")
                    }
                };
                prune_batch_repair_plans(&mut plans);
                plans.insert(id.clone(), plan);
                prune_batch_repair_plans(&mut plans);
                return ok_json(&json!({
                    "planId": id,
                    "expiresInSecs": BATCH_REPAIR_TTL.as_secs(),
                    "preview": compact_preview,
                    "repairInstructions": "If validation fails, call storm_edit_batch with action='repair', this planId, zero-based operationId, and only the corrected fields (newText, oldText, and/or filePath). Then commit using action='commit' and planId."
                }));
            }

            if action != "commit" {
                return err_text("action must be one of: preview, repair, commit");
            }
            if let Some(id) = plan_id.as_deref() {
                if let Ok(mut plans) = batch_plan_store().lock() {
                    if let Some(plan) = plans.get(id) {
                        if let Err(e) = batch_plan_files_unchanged(plan) {
                            plans.remove(id);
                            return err_text(e);
                        }
                    }
                }
            }

            let prepared_tx_id =
                match prepare_wal_tx("storm_edit_batch", dry_run, &snapshots, journal) {
                    Ok(id) => id,
                    Err(err_val) => return err_val,
                };
            let res = apply_transactional_batch(&items, mode != VerifyMode::None, dry_run);
            let output = finalize_edit_tx(
                "storm_edit_batch",
                res,
                mode,
                args,
                snapshots,
                prepared_tx_id,
                index,
                journal,
            );
            if let Some(id) = plan_id {
                if !dry_run
                    && !output
                        .get("isError")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                {
                    if let Ok(mut plans) = batch_plan_store().lock() {
                        plans.remove(&id);
                    }
                }
            }
            output
        }
        "storm_undo" => {
            let tx_id = args.get("txId").and_then(|v| v.as_str());
            let res = journal.undo(tx_id);
            if res.undone {
                index.invalidate_all_stamps();
                index.sync_incremental();
                ok_json(&res)
            } else {
                err_json(&res)
            }
        }
        "storm_verify_syntax" => {
            if let Some(rel) = get_file_path_arg(args) {
                let abs = match index.resolve_safe(rel) {
                    Ok(p) => p,
                    Err(e) => return err_text(e),
                };
                match fs::read_to_string(&abs) {
                    Ok(code) => {
                        if let Some((fmt, errs)) = verify_structured_syntax(&abs, &code) {
                            ok_json(&json!({
                                "file": rel,
                                "format": fmt,
                                "valid": errs.is_empty(),
                                "errors": errs
                            }))
                        } else {
                            let parsed = parse_source(&abs, &code);
                            ok_json(&json!({
                                "file": rel,
                                "format": "tree-sitter",
                                "valid": parsed.syntax_errors.is_empty(),
                                "errors": parsed.syntax_errors
                            }))
                        }
                    }
                    Err(e) => err_text(format!("Failed to read '{}': {}", rel, e)),
                }
            } else {
                index.sync_incremental();
                let mut files_checked = index.files.len();
                let mut broken = Vec::new();
                for (rel, (_, parsed)) in &index.files {
                    if !parsed.syntax_errors.is_empty() {
                        broken.push(json!({
                            "file": rel,
                            "errors": parsed.syntax_errors
                        }));
                    }
                }
                let mut builder = WalkBuilder::new(&index.canonical_root);
                builder
                    .standard_filters(true)
                    .hidden(true)
                    .filter_entry(|entry| entry.file_name().to_str() != Some(".git"));
                for entry_res in builder.build() {
                    let Ok(entry) = entry_res else { continue };
                    if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                        continue;
                    }
                    let abs = entry.path();
                    let ext = abs
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|s| s.to_ascii_lowercase());
                    let Some(ext_str) = ext else { continue };
                    if !matches!(
                        ext_str.as_str(),
                        "json"
                            | "arb"
                            | "plist"
                            | "xml"
                            | "csproj"
                            | "svg"
                            | "xaml"
                            | "xcscheme"
                            | "entitlements"
                            | "html"
                            | "htm"
                            | "css"
                    ) {
                        continue;
                    }
                    let rel = abs
                        .strip_prefix(&index.canonical_root)
                        .or_else(|_| abs.strip_prefix(&index.root))
                        .unwrap_or(abs)
                        .to_string_lossy()
                        .replace('\\', "/");
                    let Ok(code) = fs::read_to_string(abs) else {
                        continue;
                    };
                    if let Some((fmt, errs)) = verify_structured_syntax(abs, &code) {
                        files_checked += 1;
                        if !errs.is_empty() {
                            broken.push(json!({
                                "file": rel,
                                "format": fmt,
                                "errors": errs
                            }));
                        }
                    }
                }
                ok_json(&json!({
                    "filesChecked": files_checked,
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
            if preset == "dotnet_build" && is_unity_project_without_csproj(&index.root) {
                return err_text(UNITY_MISSING_CSPROJ_HINT);
            }
            let run_res = if preset == "javac" {
                run_javac_check(&index.root, timeout)
            } else {
                let Some((prog, cmd_args)) = preset_command(preset) else {
                    return err_text(format!("Unsupported preset: '{}'", preset));
                };
                run_command_with_timeout(prog, cmd_args, &index.root, timeout)
            };
            match run_res {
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
            if let Ok(mut plans) = batch_plan_store().lock() {
                plans.clear();
            }
            *journal = EditJournal::for_workspace(&index.canonical_root);
            let wal_error = journal.ensure_write_allowed().err();
            let wal_locked = wal_error.is_some();
            if let Some(ref err) = wal_error {
                eprintln!(
                    "[StormMCP v{}] WAL LOCKED after workspace switch to '{}': {}",
                    env!("CARGO_PKG_VERSION"),
                    index.root.display(),
                    err
                );
            }
            ok_json(&json!({
                "workspaceRoot": index.root.display().to_string(),
                "indexedFiles": index.files.len(),
                "walHealth": wal_health_label(journal.health()),
                "walLocked": wal_locked,
                "walError": wal_error
            }))
        }
        other => err_text(format!("Unknown tool: '{}'", other)),
    }
}

fn resolve_startup_root(arg: Option<String>, cwd: PathBuf) -> PathBuf {
    let Some(raw) = arg else {
        return cwd;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || (trimmed.contains("${") && trimmed.contains('}')) {
        eprintln!(
            "[StormMCP] Ignoring unexpanded workspace placeholder '{}'; falling back to cwd: {}",
            trimmed,
            cwd.display()
        );
        return cwd;
    }
    let candidate = PathBuf::from(trimmed);
    if candidate.is_dir() {
        candidate
    } else {
        eprintln!(
            "[StormMCP] Startup path '{}' does not exist; falling back to cwd: {}",
            trimmed,
            cwd.display()
        );
        cwd
    }
}

fn main() {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let root = resolve_startup_root(std::env::args().nth(1), cwd);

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
                    error: Some(
                        json!({ "code": -32700, "message": format!("Parse error: {}", e) }),
                    ),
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
    let req_id = request.id?;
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
                    error: Some(
                        json!({ "code": -32002, "message": format!("Unknown resource: {}", uri) }),
                    ),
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
                    error: Some(
                        json!({ "code": -32602, "message": format!("Unknown prompt: {}", p_name) }),
                    ),
                })
            }
        }
        unknown => Some(JsonRpcResponse {
            jsonrpc: "2.0",
            id: req_id,
            result: None,
            error: Some(
                json!({ "code": -32601, "message": format!("Method not found: {}", unknown) }),
            ),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_repair_plan_rejects_files_changed_after_preview() {
        let tmp = std::env::temp_dir().join("storm_batch_plan_stale_guard");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let target = tmp.join("target.rs");
        fs::write(&target, "before").unwrap();
        let plan = BatchRepairPlan {
            edits: vec![
                json!({ "filePath": "target.rs", "oldText": "before", "newText": "after" }),
            ],
            file_hashes: [(target.clone(), content_fingerprint(b"before"))]
                .into_iter()
                .collect(),
            verify_syntax: true,
            created_at: Instant::now(),
        };
        assert!(batch_plan_files_unchanged(&plan).is_ok());
        fs::write(&target, "external change").unwrap();
        let error = batch_plan_files_unchanged(&plan).unwrap_err();
        assert!(error.contains("STALE BATCH PLAN"));
        assert_eq!(fs::read_to_string(&target).unwrap(), "external change");
        let _ = fs::remove_dir_all(&tmp);
    }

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
    fn storm_pack_context_admits_src_bin_and_build_seeds_with_clear_omissions() {
        let tmp = std::env::temp_dir().join("storm_pack_src_bin_build_seeds");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("src/bin/bat")).unwrap();
        fs::create_dir_all(tmp.join("build")).unwrap();
        fs::create_dir_all(tmp.join("tests")).unwrap();

        fs::write(tmp.join(".gitignore"), "build/ignored.rs\n").unwrap();
        fs::write(tmp.join("src/lib.rs"), "pub fn shared_api() -> i32 { 7 }\n").unwrap();
        fs::write(
            tmp.join("src/bin/bat/main.rs"),
            "use crate::shared_api;\nfn main() { let _ = shared_api(); }\n",
        )
        .unwrap();
        fs::write(
            tmp.join("src/bin/bat/app.rs"),
            "pub fn run_app() -> i32 { 10 }\n",
        )
        .unwrap();
        fs::write(
            tmp.join("build/syntax_mapping.rs"),
            "pub fn generated_map() -> u32 { 42 }\n",
        )
        .unwrap();
        fs::write(tmp.join("build/ignored.rs"), "pub fn secret_gen() {}\n").unwrap();
        fs::write(
            tmp.join("tests/integration_tests.rs"),
            "use crate::shared_api;\n#[test] fn t() { assert_eq!(shared_api(), 7); }\n",
        )
        .unwrap();

        let mut index = WorkspaceIndex::new(tmp.clone());
        let mut journal = EditJournal::new();

        // 1. Single seed inside src/bin/
        let single_res = handle_tool_call(
            "storm_pack_context",
            &json!({
                "targetFile": "src/bin/bat/main.rs",
                "budgetTokens": 2000
            }),
            &mut index,
            &mut journal,
        );
        let single_v: Value =
            serde_json::from_str(single_res["content"][0]["text"].as_str().unwrap()).unwrap();
        let single_files: Vec<&str> = single_v["slices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["file"].as_str().unwrap())
            .collect();
        assert!(single_files.contains(&"src/bin/bat/main.rs"));

        // 2. Multi-seed combining src/bin/ and build/, with excludeTests and hopCap
        for budget in [2000u64, 4000, 8000] {
            for hop_cap in [0u64, 1, 3] {
                let res = handle_tool_call(
                    "storm_pack_context",
                    &json!({
                        "targetFile": "build/syntax_mapping.rs",
                        "seedFiles": ["src/bin/bat/main.rs", "src/bin/bat/app.rs"],
                        "budgetTokens": budget,
                        "hopCap": hop_cap,
                        "excludeTests": true
                    }),
                    &mut index,
                    &mut journal,
                );
                let v: Value =
                    serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap();
                let files: Vec<&str> = v["slices"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|s| s["file"].as_str().unwrap())
                    .collect();
                assert!(files.contains(&"build/syntax_mapping.rs"));
                assert!(files.contains(&"src/bin/bat/main.rs"));
                assert!(files.contains(&"src/bin/bat/app.rs"));
                assert!(!files.contains(&"tests/integration_tests.rs"));
            }
        }

        // 3. Missing and gitignored seeds report explicit omission reasons instead of silent drop.
        let omitted_res = handle_tool_call(
            "storm_pack_context",
            &json!({
                "targetFile": "src/bin/bat/main.rs",
                "seedFiles": ["build/missing.rs", "build/ignored.rs"],
                "budgetTokens": 2000,
                "hopCap": 1
            }),
            &mut index,
            &mut journal,
        );
        let omitted_v: Value =
            serde_json::from_str(omitted_res["content"][0]["text"].as_str().unwrap()).unwrap();
        let omissions = omitted_v["omittedSeeds"].as_array().unwrap();
        assert_eq!(omissions.len(), 2);

        // 4. Budget too small to fit all explicit seeds reports omittedSeeds cleanly.
        let mut big_seeds = Vec::new();
        for i in 0..40 {
            let rel = format!("src/bin/bat/extra_{}.rs", i);
            let body = format!(
                "pub fn extra_seed_with_a_fairly_long_descriptive_name_{}(alpha: usize, beta: usize, gamma: usize) -> usize {{ alpha + beta + gamma }}\n",
                i
            );
            fs::write(tmp.join(&rel), body).unwrap();
            big_seeds.push(rel);
        }
        index.sync_incremental();
        let tight_res = handle_tool_call(
            "storm_pack_context",
            &json!({
                "targetFile": "src/bin/bat/main.rs",
                "seedFiles": big_seeds,
                "budgetTokens": 256,
                "hopCap": 0
            }),
            &mut index,
            &mut journal,
        );
        let tight_v: Value =
            serde_json::from_str(tight_res["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(tight_v["used_tokens"].as_u64().unwrap() <= 256);
        assert!(!tight_v["omittedSeeds"].as_array().unwrap().is_empty());

        // 5. Path traversal is still rejected as a tool error.
        let trav = handle_tool_call(
            "storm_pack_context",
            &json!({
                "targetFile": "../outside.rs",
                "budgetTokens": 2000
            }),
            &mut index,
            &mut journal,
        );
        assert_eq!(trav["isError"], true);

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
        assert_eq!(
            cargo_body["manifests"][0]["name"].as_str(),
            Some("demo_app")
        );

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
        assert!(
            u.undone,
            "expected retained tx_id to undo cleanly: {}",
            u.message
        );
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
        let tx_id = journal
            .prepare("storm_edit_tx", vec![snap.clone()])
            .unwrap();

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

    #[test]
    fn storm_list_files_lists_non_ast_files_with_extension_and_dir_filters() {
        let tmp = std::env::temp_dir().join("storm_v098_list_files_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("supabase/migrations")).unwrap();
        fs::create_dir_all(tmp.join("ios/Runner")).unwrap();
        fs::write(
            tmp.join("supabase/migrations/20261129_init.sql"),
            "SELECT 1;\n",
        )
        .unwrap();
        fs::write(
            tmp.join("supabase/migrations/20261201_rls.sql"),
            "SELECT 2;\n",
        )
        .unwrap();
        fs::write(tmp.join("supabase/migrations/README.md"), "# notes\n").unwrap();
        fs::write(
            tmp.join("ios/Runner/Info.plist"),
            "<plist><dict/></plist>\n",
        )
        .unwrap();

        let mut index = WorkspaceIndex::new(tmp.clone());
        let mut journal = EditJournal::new();

        let res = handle_tool_call(
            "storm_list_files",
            &json!({
                "dir": "supabase/migrations",
                "extensions": ["sql"]
            }),
            &mut index,
            &mut journal,
        );
        assert!(res.get("isError").is_none());
        let body: Value =
            serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["totalFiles"], 2);
        assert_eq!(body["truncated"], false);
        assert_eq!(
            body["files"],
            json!([
                "supabase/migrations/20261129_init.sql",
                "supabase/migrations/20261201_rls.sql"
            ])
        );

        let capped = handle_tool_call(
            "storm_list_files",
            &json!({ "maxEntries": 1 }),
            &mut index,
            &mut journal,
        );
        let capped_body: Value =
            serde_json::from_str(capped["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(capped_body["returnedFiles"], 1);
        assert_eq!(capped_body["truncated"], true);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn storm_verify_syntax_validates_json_arb_xml_and_plist_files() {
        let tmp = std::env::temp_dir().join("storm_v098_structured_syntax_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("ios/Runner")).unwrap();
        fs::write(
            tmp.join("ios/Runner/Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>mafqud</string>
    <true/>
</dict>
</plist>
"#,
        )
        .unwrap();
        fs::write(
            tmp.join("ios/Runner/Broken.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>mafqud</array>
</dict>
</plist>
"#,
        )
        .unwrap();
        fs::write(
            tmp.join("app_en.arb"),
            r#"{"@@locale": "en", "hello": "Hi"}"#,
        )
        .unwrap();
        fs::write(tmp.join("broken.json"), r#"{"a": 1, }"#).unwrap();

        let mut index = WorkspaceIndex::new(tmp.clone());
        let mut journal = EditJournal::new();

        let ok_plist = handle_tool_call(
            "storm_verify_syntax",
            &json!({ "filePath": "ios/Runner/Info.plist" }),
            &mut index,
            &mut journal,
        );
        let ok_body: Value =
            serde_json::from_str(ok_plist["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(ok_body["format"], "plist");
        assert_eq!(ok_body["valid"], true);

        let bad_plist = handle_tool_call(
            "storm_verify_syntax",
            &json!({ "filePath": "ios/Runner/Broken.plist" }),
            &mut index,
            &mut journal,
        );
        let bad_body: Value =
            serde_json::from_str(bad_plist["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(bad_body["format"], "plist");
        assert_eq!(bad_body["valid"], false);
        assert!(!bad_body["errors"].as_array().unwrap().is_empty());

        let ok_arb = handle_tool_call(
            "storm_verify_syntax",
            &json!({ "filePath": "app_en.arb" }),
            &mut index,
            &mut journal,
        );
        let arb_body: Value =
            serde_json::from_str(ok_arb["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(arb_body["format"], "json");
        assert_eq!(arb_body["valid"], true);

        let bad_json = handle_tool_call(
            "storm_verify_syntax",
            &json!({ "filePath": "broken.json" }),
            &mut index,
            &mut journal,
        );
        let json_body: Value =
            serde_json::from_str(bad_json["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(json_body["format"], "json");
        assert_eq!(json_body["valid"], false);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn storm_git_status_reports_untracked_and_filtered_paths() {
        let tmp = std::env::temp_dir().join("storm_v098_git_status_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("ios")).unwrap();
        fs::create_dir_all(tmp.join("lib")).unwrap();
        let Ok(init_out) =
            run_command_with_timeout("git", &["init"], &tmp, Duration::from_secs(10))
        else {
            let _ = fs::remove_dir_all(&tmp);
            return;
        };
        if !init_out.status.success() {
            let _ = fs::remove_dir_all(&tmp);
            return;
        }
        fs::write(tmp.join("ios/Info.plist"), "<plist><dict/></plist>\n").unwrap();
        fs::write(tmp.join("lib/app.dart"), "void main() {}\n").unwrap();

        let mut index = WorkspaceIndex::new(tmp.clone());
        let mut journal = EditJournal::new();

        let res = handle_tool_call(
            "storm_git_status",
            &json!({ "pathPrefix": "ios/" }),
            &mut index,
            &mut journal,
        );
        assert!(res.get("isError").is_none());
        let body: Value =
            serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["clean"], false);
        assert_eq!(body["totalChanged"], 1);
        assert_eq!(body["untracked"], json!(["ios/Info.plist"]));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn resolve_startup_root_ignores_unexpanded_placeholders_and_missing_dirs() {
        let tmp = std::env::temp_dir().join("storm_v099_startup_root_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        assert_eq!(
            resolve_startup_root(Some("${workspaceFolder}".to_string()), tmp.clone()),
            tmp
        );
        assert_eq!(
            resolve_startup_root(Some("/nonexistent_storm_dir_v099".to_string()), tmp.clone()),
            tmp
        );
        assert_eq!(
            resolve_startup_root(Some(tmp.to_string_lossy().to_string()), PathBuf::from(".")),
            tmp
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn unity_project_without_csproj_returns_actionable_check_hint() {
        let tmp = std::env::temp_dir().join("storm_v099_unity_hint_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("Assets/Scripts")).unwrap();
        fs::create_dir_all(tmp.join("ProjectSettings")).unwrap();

        assert!(is_unity_project_without_csproj(&tmp));
        assert!(is_unity_project_without_csproj(&tmp.join("Assets")));

        let mut index = WorkspaceIndex::new(tmp.clone());
        let mut journal = EditJournal::new();
        let resp = handle_tool_call(
            "storm_run_check",
            &json!({ "preset": "dotnet_build" }),
            &mut index,
            &mut journal,
        );
        assert_eq!(resp.get("isError").and_then(|v| v.as_bool()), Some(true));
        let text = resp["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("Unity project detected"), "{}", text);

        // Once a .csproj exists, it is no longer missing csproj.
        fs::write(tmp.join("Assembly-CSharp.csproj"), "<Project />").unwrap();
        assert!(!is_unity_project_without_csproj(&tmp));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn storm_set_workspace_reports_wal_health_and_locked_journal_blocks_all_write_tools() {
        let tmp = std::env::temp_dir().join("storm_v099_wal_matrix_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("src")).unwrap();
        let file_a = tmp.join("src/lib.rs");
        fs::write(&file_a, "pub fn alpha() -> i32 { 1 }\n").unwrap();

        let mut index = WorkspaceIndex::new(tmp.clone());
        let mut journal = EditJournal::new();

        // 1. storm_set_workspace reports healthy WAL observability fields.
        let sw = handle_tool_call(
            "storm_set_workspace",
            &json!({ "path": tmp.to_string_lossy().to_string() }),
            &mut index,
            &mut journal,
        );
        assert!(sw.get("isError").is_none());
        let sw_body: Value =
            serde_json::from_str(sw["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(sw_body["walHealth"].as_str(), Some("healthy"));
        assert_eq!(sw_body["walLocked"].as_bool(), Some(false));
        assert!(sw_body["walError"].is_null());

        // 2. Corrupted WAL locks ALL 6 write tools regardless of tool type.
        let corrupt_wal = tmp.join("corrupted_wal.json");
        fs::write(&corrupt_wal, "{ not valid json").unwrap();
        let mut locked_journal = EditJournal::with_storage(corrupt_wal);
        assert_eq!(wal_health_label(locked_journal.health()), "corrupted");
        assert!(!locked_journal.is_write_allowed());

        let write_calls: Vec<(&str, Value)> = vec![
            (
                "storm_edit_tx",
                json!({ "filePath": "src/lib.rs", "oldText": "1", "newText": "2" }),
            ),
            (
                "storm_edit_symbol",
                json!({
                    "filePath": "src/lib.rs",
                    "symbolName": "alpha",
                    "newCode": "pub fn alpha() -> i32 { 2 }"
                }),
            ),
            (
                "storm_edit_batch",
                json!({
                    "edits": [{ "filePath": "src/lib.rs", "oldText": "1", "newText": "2" }]
                }),
            ),
            (
                "storm_create_file",
                json!({ "filePath": "src/new.rs", "content": "pub fn beta() {}\n" }),
            ),
            ("storm_delete_file", json!({ "filePath": "src/lib.rs" })),
            (
                "storm_rename_file",
                json!({ "fromPath": "src/lib.rs", "toPath": "src/moved.rs" }),
            ),
        ];

        for (tool_name, args) in write_calls {
            let resp = handle_tool_call(tool_name, &args, &mut index, &mut locked_journal);
            assert_eq!(
                resp.get("isError").and_then(|v| v.as_bool()),
                Some(true),
                "{} must fail closed when WAL is corrupted",
                tool_name
            );
        }
        // Original file must remain completely untouched.
        assert_eq!(
            fs::read_to_string(&file_a).unwrap(),
            "pub fn alpha() -> i32 { 1 }\n"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn storm_search_code_reflects_edits_creates_renames_deletes_and_failed_writes_in_same_session()
    {
        let tmp = std::env::temp_dir().join("storm_search_sync_9step");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("src")).unwrap();
        fs::write(
            tmp.join("Cargo.toml"),
            "[package]\nname = \"search_sync_demo\"\nversion = \"0.9.9\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            tmp.join("src/lib.rs"),
            "pub fn version_tag() -> &'static str { \"0.9.9\" }\npub fn stable_fn() -> i32 { 10 }\n",
        )
        .unwrap();

        let mut index = WorkspaceIndex::new(tmp.clone());
        let mut journal = EditJournal::with_storage(tmp.join(".storm-wal.json"));

        let search = |idx: &mut WorkspaceIndex, j: &mut EditJournal, q: &str| -> Vec<String> {
            let resp = handle_tool_call("storm_search_code", &json!({ "query": q }), idx, j);
            let body: Value =
                serde_json::from_str(resp["content"][0]["text"].as_str().unwrap()).unwrap();
            body["matches"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["file"].as_str().unwrap().to_string())
                .collect()
        };

        // 1. Initial search finds "0.9.9"
        let m1 = search(&mut index, &mut journal, "0.9.9");
        assert!(
            m1.contains(&"src/lib.rs".to_string()),
            "Step 1 failed: {:?}",
            m1
        );

        // 2. Same-length storm_edit_tx ("0.9.9" -> "1.0.0", both 5 bytes, same mtime tick)
        let edit_resp = handle_tool_call(
            "storm_edit_tx",
            &json!({
                "filePath": "src/lib.rs",
                "oldText": "\"0.9.9\"",
                "newText": "\"1.0.0\"",
                "verify": "syntax"
            }),
            &mut index,
            &mut journal,
        );
        assert_ne!(
            edit_resp.get("isError").and_then(|v| v.as_bool()),
            Some(true)
        );

        // 3. Immediate search finds "1.0.0" and no longer finds "0.9.9"
        let m3_new = search(&mut index, &mut journal, "1.0.0");
        let m3_old = search(&mut index, &mut journal, "0.9.9");
        assert!(
            m3_new.contains(&"src/lib.rs".to_string()),
            "Step 3 new failed: {:?}",
            m3_new
        );
        assert!(m3_old.is_empty(), "Step 3 old must be empty: {:?}", m3_old);

        // 4. storm_create_file -> immediate search finds new symbol
        let create_resp = handle_tool_call(
            "storm_create_file",
            &json!({
                "filePath": "src/extra.rs",
                "content": "pub fn freshly_created_marker() -> i32 { 77 }\n",
                "verify": "syntax"
            }),
            &mut index,
            &mut journal,
        );
        assert_ne!(
            create_resp.get("isError").and_then(|v| v.as_bool()),
            Some(true)
        );
        let m4 = search(&mut index, &mut journal, "freshly_created_marker");
        assert_eq!(m4, vec!["src/extra.rs".to_string()]);

        // 5. storm_rename_file -> old path disappears, new path appears
        let rename_resp = handle_tool_call(
            "storm_rename_file",
            &json!({
                "fromPath": "src/extra.rs",
                "toPath": "src/renamed.rs",
                "verify": "syntax"
            }),
            &mut index,
            &mut journal,
        );
        assert_ne!(
            rename_resp.get("isError").and_then(|v| v.as_bool()),
            Some(true)
        );
        let m5 = search(&mut index, &mut journal, "freshly_created_marker");
        assert_eq!(m5, vec!["src/renamed.rs".to_string()]);

        // 6. storm_delete_file -> deleted path disappears
        let del_resp = handle_tool_call(
            "storm_delete_file",
            &json!({ "filePath": "src/renamed.rs", "verify": "syntax" }),
            &mut index,
            &mut journal,
        );
        assert_ne!(
            del_resp.get("isError").and_then(|v| v.as_bool()),
            Some(true)
        );
        let m6 = search(&mut index, &mut journal, "freshly_created_marker");
        assert!(m6.is_empty(), "Step 6 deleted file still indexed: {:?}", m6);

        // 7. storm_edit_symbol -> new symbol body appears, old disappears
        let sym_resp = handle_tool_call(
            "storm_edit_symbol",
            &json!({
                "filePath": "src/lib.rs",
                "symbolName": "stable_fn",
                "newSource": "pub fn stable_fn() -> i32 { 999 }",
                "verify": "syntax"
            }),
            &mut index,
            &mut journal,
        );
        assert_ne!(
            sym_resp.get("isError").and_then(|v| v.as_bool()),
            Some(true)
        );
        let m7 = search(&mut index, &mut journal, "999");
        assert_eq!(m7, vec!["src/lib.rs".to_string()]);

        // 8. Failed write (verify: "check" rollback on type error) -> index reflects clean rolled-back state
        let fail_resp = handle_tool_call(
            "storm_edit_tx",
            &json!({
                "filePath": "src/lib.rs",
                "oldText": "pub fn stable_fn() -> i32 { 999 }",
                "newText": "pub fn stable_fn() -> i32 { \"broken_type_marker\" }",
                "verify": "check"
            }),
            &mut index,
            &mut journal,
        );
        assert_eq!(
            fail_resp.get("isError").and_then(|v| v.as_bool()),
            Some(true)
        );
        let m8_broken = search(&mut index, &mut journal, "broken_type_marker");
        let m8_clean = search(&mut index, &mut journal, "999");
        assert!(
            m8_broken.is_empty(),
            "Step 8 failed write leaked into index: {:?}",
            m8_broken
        );
        assert_eq!(m8_clean, vec!["src/lib.rs".to_string()]);

        // 9. storm_undo -> search reflects undone state (reverts step 7 back to 10)
        let undo_resp = handle_tool_call("storm_undo", &json!({}), &mut index, &mut journal);
        assert_ne!(
            undo_resp.get("isError").and_then(|v| v.as_bool()),
            Some(true)
        );
        let m9_old = search(&mut index, &mut journal, "999");
        let m9_restored = search(&mut index, &mut journal, "10");
        assert!(
            m9_old.is_empty(),
            "Step 9 undo failed to clear 999: {:?}",
            m9_old
        );
        assert_eq!(m9_restored, vec!["src/lib.rs".to_string()]);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn storm_pack_context_enforces_mandatory_target_file_and_routes_on_valid_seed_count() {
        let tmp = std::env::temp_dir().join("storm_target_file_policy");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("src")).unwrap();
        fs::write(tmp.join("src/a.rs"), "pub fn alpha_fn() -> i32 { 1 }\n").unwrap();
        fs::write(tmp.join("src/b.rs"), "pub fn beta_fn() -> i32 { 2 }\n").unwrap();

        let mut index = WorkspaceIndex::new(tmp.clone());
        let mut journal = EditJournal::new();

        // 1. Single valid targetFile -> uses single-seed pack_context (no omittedSeeds)
        let r1 = handle_tool_call(
            "storm_pack_context",
            &json!({ "targetFile": "src/a.rs", "budgetTokens": 2000 }),
            &mut index,
            &mut journal,
        );
        assert_ne!(r1.get("isError").and_then(|v| v.as_bool()), Some(true));
        let b1: Value = serde_json::from_str(r1["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(b1.get("omittedSeeds").is_none());
        assert_eq!(b1["slices"][0]["file"].as_str(), Some("src/a.rs"));

        // 2. Valid targetFile + ineligible extra seed -> drops extra in omittedSeeds, routes via single-seed pack_context (seeds.len() == 1)
        let r2 = handle_tool_call(
            "storm_pack_context",
            &json!({
                "targetFile": "src/a.rs",
                "seedFiles": ["src/missing.rs"],
                "budgetTokens": 2000
            }),
            &mut index,
            &mut journal,
        );
        assert_ne!(r2.get("isError").and_then(|v| v.as_bool()), Some(true));
        let b2: Value = serde_json::from_str(r2["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(b2["slices"][0]["file"].as_str(), Some("src/a.rs"));
        assert_eq!(
            b2["omittedSeeds"][0]["file"].as_str(),
            Some("src/missing.rs")
        );

        // 3. Ineligible targetFile with valid extra seed -> MUST return explicit error, never silently fall back to extra seed
        let r3 = handle_tool_call(
            "storm_pack_context",
            &json!({
                "targetFile": "src/missing.rs",
                "seedFiles": ["src/b.rs"],
                "budgetTokens": 2000
            }),
            &mut index,
            &mut journal,
        );
        assert_eq!(r3.get("isError").and_then(|v| v.as_bool()), Some(true));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn storm_search_code_and_excluded_build_dir_sync_policy() {
        let tmp = std::env::temp_dir().join("storm_build_dir_sync_policy");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("src")).unwrap();
        fs::create_dir_all(tmp.join("build")).unwrap();
        fs::write(
            tmp.join("src/moved_src.rs"),
            "pub fn moved_symbol() -> i32 { 42 }\n",
        )
        .unwrap();

        let mut index = WorkspaceIndex::new(tmp.clone());
        let mut journal = EditJournal::with_storage(tmp.join(".storm-wal.json"));

        let search = |idx: &mut WorkspaceIndex, j: &mut EditJournal, q: &str| -> Vec<String> {
            let resp = handle_tool_call("storm_search_code", &json!({ "query": q }), idx, j);
            let body: Value =
                serde_json::from_str(resp["content"][0]["text"].as_str().unwrap()).unwrap();
            body["matches"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["file"].as_str().unwrap().to_string())
                .collect()
        };

        // 1. Creating a file inside build/ does NOT open build/ to general discovery
        let c_resp = handle_tool_call(
            "storm_create_file",
            &json!({
                "filePath": "build/gen_only.rs",
                "content": "pub fn build_gen_secret() -> i32 { 11 }\n",
                "verify": "syntax"
            }),
            &mut index,
            &mut journal,
        );
        assert_ne!(c_resp.get("isError").and_then(|v| v.as_bool()), Some(true));
        assert!(search(&mut index, &mut journal, "build_gen_secret").is_empty());

        // 2. Renaming src/moved_src.rs -> build/moved_src.rs removes old path from general search without opening build/
        let r_resp = handle_tool_call(
            "storm_rename_file",
            &json!({
                "fromPath": "src/moved_src.rs",
                "toPath": "build/moved_src.rs",
                "verify": "syntax"
            }),
            &mut index,
            &mut journal,
        );
        assert_ne!(r_resp.get("isError").and_then(|v| v.as_bool()), Some(true));
        assert!(search(&mut index, &mut journal, "moved_symbol").is_empty());

        // 3. Explicitly admitting build/moved_src.rs via storm_pack_context indexes it;
        //    subsequent edit & delete stay synchronized in storm_search_code without opening build/gen_only.rs
        let p_resp = handle_tool_call(
            "storm_pack_context",
            &json!({ "targetFile": "build/moved_src.rs", "budgetTokens": 2000 }),
            &mut index,
            &mut journal,
        );
        assert_ne!(p_resp.get("isError").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(
            search(&mut index, &mut journal, "moved_symbol"),
            vec!["build/moved_src.rs".to_string()]
        );
        assert!(search(&mut index, &mut journal, "build_gen_secret").is_empty());

        let e_resp = handle_tool_call(
            "storm_edit_tx",
            &json!({
                "filePath": "build/moved_src.rs",
                "oldText": "moved_symbol",
                "newText": "edited_b_sym",
                "verify": "syntax"
            }),
            &mut index,
            &mut journal,
        );
        assert_ne!(e_resp.get("isError").and_then(|v| v.as_bool()), Some(true));
        assert!(search(&mut index, &mut journal, "moved_symbol").is_empty());
        assert_eq!(
            search(&mut index, &mut journal, "edited_b_sym"),
            vec!["build/moved_src.rs".to_string()]
        );

        let d_resp = handle_tool_call(
            "storm_delete_file",
            &json!({ "filePath": "build/moved_src.rs", "verify": "syntax" }),
            &mut index,
            &mut journal,
        );
        assert_ne!(d_resp.get("isError").and_then(|v| v.as_bool()), Some(true));
        assert!(search(&mut index, &mut journal, "edited_b_sym").is_empty());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn storm_edit_tx_supports_replace_all_expected_matches_and_path_alias() {
        let tmp = std::env::temp_dir().join("storm_edit_tx_replace_all_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let mut index = WorkspaceIndex::new(tmp.clone());
        let mut journal = EditJournal::new();

        let create_resp = handle_tool_call(
            "storm_create_file",
            &json!({
                "path": "client/host.html",
                "content": "<html><body><div class=\"off\">a</div><div class=\"off\">b</div></body></html>\n",
                "verify": "none"
            }),
            &mut index,
            &mut journal,
        );
        assert_ne!(
            create_resp.get("isError").and_then(|v| v.as_bool()),
            Some(true)
        );

        let mismatch = handle_tool_call(
            "storm_edit_tx",
            &json!({
                "path": "client/host.html",
                "oldText": "class=\"off\"",
                "newText": "class=\"on\"",
                "replaceAll": true,
                "expectedMatches": 3,
                "verify": "none"
            }),
            &mut index,
            &mut journal,
        );
        assert_eq!(mismatch.get("isError").and_then(|v| v.as_bool()), Some(true));
        let unchanged = fs::read_to_string(tmp.join("client/host.html")).unwrap();
        assert_eq!(unchanged.matches("class=\"off\"").count(), 2);

        let ok = handle_tool_call(
            "storm_edit_tx",
            &json!({
                "path": "client/host.html",
                "oldText": "class=\"off\"",
                "newText": "class=\"on\"",
                "replaceAll": true,
                "expectedMatches": 2,
                "verify": "none"
            }),
            &mut index,
            &mut journal,
        );
        assert_ne!(ok.get("isError").and_then(|v| v.as_bool()), Some(true));
        let updated = fs::read_to_string(tmp.join("client/host.html")).unwrap();
        assert_eq!(updated.matches("class=\"on\"").count(), 2);
        assert_eq!(updated.matches("class=\"off\"").count(), 0);

        // storm_search_code must also find matches in .html files when extensions=['html'].
        let search_res = handle_search_code(
            &json!({
                "query": "class=\"on\"",
                "extensions": ["html"]
            }),
            &mut index,
        );
        let search_text = search_res["content"][0]["text"].as_str().unwrap_or("");
        let search_json: Value = serde_json::from_str(search_text).unwrap();
        assert_eq!(search_json["totalMatches"], 1);
        assert_eq!(search_json["filesMatched"], 1);
        assert_eq!(search_json["matches"][0]["file"], "client/host.html");

        // javac and python_compile/python_unittest presets must be supported.
        assert_eq!(
            preset_command("python_compile"),
            Some(("python3", &["-m", "compileall", "-q", "."][..]))
        );
        assert_eq!(
            preset_command("python_unittest"),
            Some(("python3", &["-m", "unittest"][..]))
        );
        let javac_empty = run_javac_check(&tmp, Duration::from_secs(10));
        assert!(javac_empty.is_err());
        assert!(javac_empty.unwrap_err().to_string().contains("No .java source files"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn storm_verify_syntax_validates_html_inline_js_and_css() {
        let tmp = std::env::temp_dir().join("storm_verify_html_css_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        fs::write(
            tmp.join("ok.html"),
            "<!DOCTYPE html><html><head><style>body { color: red; }</style></head><body><br><script>const x = 1 + 2;</script></body></html>\n",
        )
        .unwrap();
        fs::write(
            tmp.join("bad_js.html"),
            "<html><body><script>\nfunction broken( {\n</script></body></html>\n",
        )
        .unwrap();
        fs::write(tmp.join("ok.css"), "/* c */ .a { color: #fff; }\n").unwrap();
        fs::write(tmp.join("bad.css"), ".a { color: #fff;\n").unwrap();

        let mut index = WorkspaceIndex::new(tmp.clone());
        let mut journal = EditJournal::new();

        let ok_html = handle_tool_call(
            "storm_verify_syntax",
            &json!({ "filePath": "ok.html" }),
            &mut index,
            &mut journal,
        );
        let ok_html_body: Value =
            serde_json::from_str(ok_html["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(ok_html_body["format"], "html");
        assert_eq!(ok_html_body["valid"], true);
        assert_eq!(ok_html_body["errors"].as_array().unwrap().len(), 0);

        let bad_js = handle_tool_call(
            "storm_verify_syntax",
            &json!({ "filePath": "bad_js.html" }),
            &mut index,
            &mut journal,
        );
        let bad_js_body: Value =
            serde_json::from_str(bad_js["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(bad_js_body["format"], "html");
        assert_eq!(bad_js_body["valid"], false);
        assert!(!bad_js_body["errors"].as_array().unwrap().is_empty());

        let ok_css = handle_tool_call(
            "storm_verify_syntax",
            &json!({ "filePath": "ok.css" }),
            &mut index,
            &mut journal,
        );
        let ok_css_body: Value =
            serde_json::from_str(ok_css["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(ok_css_body["format"], "css");
        assert_eq!(ok_css_body["valid"], true);
        assert_eq!(ok_css_body["errors"].as_array().unwrap().len(), 0);

        let bad_css = handle_tool_call(
            "storm_verify_syntax",
            &json!({ "filePath": "bad.css" }),
            &mut index,
            &mut journal,
        );
        let bad_css_body: Value =
            serde_json::from_str(bad_css["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(bad_css_body["format"], "css");
        assert_eq!(bad_css_body["valid"], false);
        assert!(!bad_css_body["errors"].as_array().unwrap().is_empty());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn storm_create_file_and_workspace_verify_syntax_catch_broken_html_css() {
        let tmp = std::env::temp_dir().join("storm_structured_syntax_gates_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let mut index = WorkspaceIndex::new(tmp.clone());
        let mut journal = EditJournal::new();

        // 1. storm_create_file rejects broken HTML without writing to disk
        let bad_html_create = handle_tool_call(
            "storm_create_file",
            &json!({
                "path": "bad.html",
                "content": "<html><body><script>function broken( {</script></body></html>",
                "verify": "syntax"
            }),
            &mut index,
            &mut journal,
        );
        assert_eq!(
            bad_html_create.get("isError").and_then(|v| v.as_bool()),
            Some(true)
        );
        assert!(!tmp.join("bad.html").exists());

        // 2. storm_create_file rejects broken CSS without writing to disk
        let bad_css_create = handle_tool_call(
            "storm_create_file",
            &json!({
                "path": "bad.css",
                "content": ".a { color: red;\n",
                "verify": "syntax"
            }),
            &mut index,
            &mut journal,
        );
        assert_eq!(
            bad_css_create.get("isError").and_then(|v| v.as_bool()),
            Some(true)
        );
        assert!(!tmp.join("bad.css").exists());

        // 3. Write broken HTML & CSS directly, verify single-file `path` alias works
        fs::write(
            tmp.join("bad.html"),
            "<html><body><script>function broken( {</script></body></html>\n",
        )
        .unwrap();
        fs::write(tmp.join("bad.css"), ".a { color: red;\n").unwrap();

        let alias_resp = handle_tool_call(
            "storm_verify_syntax",
            &json!({ "path": "bad.html" }),
            &mut index,
            &mut journal,
        );
        let alias_body: Value =
            serde_json::from_str(alias_resp["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(alias_body["file"], "bad.html");
        assert_eq!(alias_body["format"], "html");
        assert_eq!(alias_body["valid"], false);
        assert!(!alias_body["errors"].as_array().unwrap().is_empty());

        // 4. Workspace-wide storm_verify_syntax counts HTML/CSS and flags both as broken
        let ws_resp = handle_tool_call("storm_verify_syntax", &json!({}), &mut index, &mut journal);
        let ws_body: Value =
            serde_json::from_str(ws_resp["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(ws_body["filesChecked"], 2);
        assert_eq!(ws_body["valid"], false);
        assert_eq!(ws_body["brokenFiles"].as_array().unwrap().len(), 2);

        let _ = fs::remove_dir_all(&tmp);
    }
}
