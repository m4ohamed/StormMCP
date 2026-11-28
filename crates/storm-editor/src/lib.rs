use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use storm_ast::{find_unique_symbol, parse_source, SyntaxIssue};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxEditResult {
    pub committed: bool,
    pub rolled_back: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx_id: Option<String>,
    pub file: String,
    pub message: String,
    pub syntax_errors: Vec<SyntaxIssue>,
    pub lines_before: usize,
    pub lines_after: usize,
}

#[derive(Debug, Clone)]
pub struct BatchEditItem {
    pub path: PathBuf,
    pub old_text: String,
    pub new_text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchTxResult {
    pub committed: bool,
    pub rolled_back: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx_id: Option<String>,
    pub files_modified: usize,
    pub message: String,
    pub results: Vec<TxEditResult>,
}

#[derive(Debug, Clone)]
pub struct JournalFileSnapshot {
    pub path: PathBuf,
    pub before_content: String,
}

#[derive(Debug, Clone)]
struct JournalEntry {
    tx_id: String,
    tool: String,
    snapshots: Vec<JournalFileSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoResult {
    pub undone: bool,
    pub tx_id: String,
    pub tool: String,
    pub files_restored: usize,
    pub message: String,
}

#[derive(Debug, Default)]
pub struct EditJournal {
    entries: Vec<JournalEntry>,
    next_seq: u64,
}

impl EditJournal {
    const MAX_ENTRIES: usize = 50;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&mut self, tool: impl Into<String>, snapshots: Vec<JournalFileSnapshot>) -> String {
        self.next_seq += 1;
        let tx_id = format!("tx-{:04}", self.next_seq);
        self.entries.push(JournalEntry {
            tx_id: tx_id.clone(),
            tool: tool.into(),
            snapshots,
        });
        if self.entries.len() > Self::MAX_ENTRIES {
            self.entries.remove(0);
        }
        tx_id
    }

    /// Removes a journal entry by `tx_id` once its rollback has fully succeeded.
    pub fn discard(&mut self, tx_id: &str) -> bool {
        if let Some(pos) = self.entries.iter().position(|e| e.tx_id == tx_id) {
            self.entries.remove(pos);
            true
        } else {
            false
        }
    }

    pub fn undo(&mut self, tx_id: Option<&str>) -> UndoResult {
        let idx = match tx_id {
            Some(id) => match self.entries.iter().position(|e| e.tx_id == id) {
                Some(pos) => pos,
                None => {
                    return UndoResult {
                        undone: false,
                        tx_id: id.to_string(),
                        tool: String::new(),
                        files_restored: 0,
                        message: format!("Transaction '{}' not found in edit journal.", id),
                    };
                }
            },
            None => {
                if self.entries.is_empty() {
                    return UndoResult {
                        undone: false,
                        tx_id: String::new(),
                        tool: String::new(),
                        files_restored: 0,
                        message: "Edit journal is empty; nothing to undo.".to_string(),
                    };
                }
                self.entries.len() - 1
            }
        };

        match restore_files(&self.entries[idx].snapshots) {
            Ok(n) => {
                let entry = self.entries.remove(idx);
                UndoResult {
                    undone: true,
                    tx_id: entry.tx_id.clone(),
                    tool: entry.tool.clone(),
                    files_restored: n,
                    message: format!(
                        "Undid transaction '{}' ({}) and restored {} file(s) atomically.",
                        entry.tx_id, entry.tool, n
                    ),
                }
            }
            Err(err) => {
                let entry = &self.entries[idx];
                UndoResult {
                    undone: false,
                    tx_id: entry.tx_id.clone(),
                    tool: entry.tool.clone(),
                    files_restored: 0,
                    message: format!(
                        "Undo failed while restoring files (journal entry '{}' retained): {}",
                        entry.tx_id, err
                    ),
                }
            }
        }
    }
}

/// Attempts to restore every snapshot in reverse order. Never aborts early on the first
/// error so all remaining files are still recovered; returns `Err` listing every failure
/// if any file could not be restored.
pub fn restore_files(snapshots: &[JournalFileSnapshot]) -> Result<usize, String> {
    let mut restored = 0usize;
    let mut failures: Vec<String> = Vec::new();
    for snap in snapshots.iter().rev() {
        match atomic_write_file(&snap.path, snap.before_content.as_bytes()) {
            Ok(()) => restored += 1,
            Err(e) => failures.push(format!("'{}': {}", snap.path.display(), e)),
        }
    }
    if failures.is_empty() {
        Ok(restored)
    } else {
        Err(format!(
            "restored {}/{} file(s); failed to restore {} file(s): {}",
            restored,
            snapshots.len(),
            failures.len(),
            failures.join("; ")
        ))
    }
}

fn error_multiset(issues: &[SyntaxIssue]) -> HashMap<(String, String), usize> {
    let mut map = HashMap::new();
    for iss in issues {
        *map.entry((iss.kind.clone(), iss.snippet.clone()))
            .or_insert(0) += 1;
    }
    map
}

fn find_new_syntax_errors(before: &[SyntaxIssue], after: &[SyntaxIssue]) -> Vec<SyntaxIssue> {
    let mut remaining = error_multiset(before);
    let mut introduced = Vec::new();
    for iss in after {
        let key = (iss.kind.clone(), iss.snippet.clone());
        if let Some(cnt) = remaining.get_mut(&key) {
            if *cnt > 0 {
                *cnt -= 1;
                continue;
            }
        }
        introduced.push(iss.clone());
    }
    introduced
}

fn atomic_write_file(target: &Path, data: &[u8]) -> std::io::Result<()> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("target");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp_path: PathBuf = parent.join(format!(
        ".{}.storm_tmp_{}_{}",
        file_name,
        std::process::id(),
        nanos
    ));

    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        f.write_all(data)?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    if let Err(e) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    Ok(())
}

pub fn apply_transactional_replace(
    path: &Path,
    old_text: &str,
    new_text: &str,
    verify_syntax: bool,
) -> TxEditResult {
    let batch = apply_transactional_batch(
        &[BatchEditItem {
            path: path.to_path_buf(),
            old_text: old_text.to_string(),
            new_text: new_text.to_string(),
        }],
        verify_syntax,
    );
    batch.results.into_iter().next().unwrap_or(TxEditResult {
        committed: false,
        rolled_back: true,
        tx_id: None,
        file: path.display().to_string(),
        message: batch.message,
        syntax_errors: Vec::new(),
        lines_before: 0,
        lines_after: 0,
    })
}

pub fn apply_transactional_batch(
    edits: &[BatchEditItem],
    verify_syntax: bool,
) -> BatchTxResult {
    if edits.is_empty() {
        return BatchTxResult {
            committed: false,
            rolled_back: false,
            tx_id: None,
            files_modified: 0,
            message: "No edits provided in batch.".to_string(),
            results: Vec::new(),
        };
    }

    struct PreparedEdit {
        path: PathBuf,
        original: String,
        candidate: String,
        lines_before: usize,
        lines_after: usize,
    }

    let mut prepared: Vec<PreparedEdit> = Vec::with_capacity(edits.len());
    let mut results: Vec<TxEditResult> = Vec::with_capacity(edits.len());
    let mut any_failed = false;

    for item in edits {
        let file_display = item.path.display().to_string();
        let original = match fs::read_to_string(&item.path) {
            Ok(s) => s,
            Err(e) => {
                any_failed = true;
                results.push(TxEditResult {
                    committed: false,
                    rolled_back: true,
                    tx_id: None,
                    file: file_display,
                    message: format!("Failed to read target file: {}", e),
                    syntax_errors: Vec::new(),
                    lines_before: 0,
                    lines_after: 0,
                });
                continue;
            }
        };

        let lines_before = original.lines().count();
        let match_count = original.matches(&item.old_text).count();
        if match_count == 0 {
            any_failed = true;
            results.push(TxEditResult {
                committed: false,
                rolled_back: true,
                tx_id: None,
                file: file_display,
                message: "Target `oldText` was not found in file.".to_string(),
                syntax_errors: Vec::new(),
                lines_before,
                lines_after: lines_before,
            });
            continue;
        }
        if match_count > 1 {
            any_failed = true;
            results.push(TxEditResult {
                committed: false,
                rolled_back: true,
                tx_id: None,
                file: file_display,
                message: format!(
                    "Ambiguous edit: `oldText` matched {} locations.",
                    match_count
                ),
                syntax_errors: Vec::new(),
                lines_before,
                lines_after: lines_before,
            });
            continue;
        }

        let candidate = original.replacen(&item.old_text, &item.new_text, 1);
        let lines_after = candidate.lines().count();

        if verify_syntax {
            let before_errs = parse_source(&item.path, &original).syntax_errors;
            let after_errs = parse_source(&item.path, &candidate).syntax_errors;
            let newly_introduced = find_new_syntax_errors(&before_errs, &after_errs);
            if !newly_introduced.is_empty() {
                any_failed = true;
                results.push(TxEditResult {
                    committed: false,
                    rolled_back: true,
                    tx_id: None,
                    file: file_display,
                    message: format!(
                        "ATOMIC ROLLBACK: Edit introduced {} new Tree-Sitter syntax error(s). Disk was NOT modified.",
                        newly_introduced.len()
                    ),
                    syntax_errors: newly_introduced,
                    lines_before,
                    lines_after,
                });
                continue;
            }
        }

        prepared.push(PreparedEdit {
            path: item.path.clone(),
            original,
            candidate,
            lines_before,
            lines_after,
        });
        results.push(TxEditResult {
            committed: false,
            rolled_back: false,
            tx_id: None,
            file: file_display,
            message: "Validated in memory.".to_string(),
            syntax_errors: Vec::new(),
            lines_before,
            lines_after,
        });
    }

    if any_failed {
        for r in results.iter_mut() {
            r.committed = false;
            r.rolled_back = true;
        }
        return BatchTxResult {
            committed: false,
            rolled_back: true,
            tx_id: None,
            files_modified: 0,
            message: "ALL-OR-NOTHING ROLLBACK: One or more edits failed validation. Zero files were modified."
                .to_string(),
            results,
        };
    }

    let mut committed_indices: Vec<usize> = Vec::new();
    for (idx, prep) in prepared.iter().enumerate() {
        if let Err(e) = atomic_write_file(&prep.path, prep.candidate.as_bytes()) {
            let mut restored_count = 0usize;
            let mut restore_failures: Vec<String> = Vec::new();
            for &prev_idx in committed_indices.iter().rev() {
                let prev = &prepared[prev_idx];
                match atomic_write_file(&prev.path, prev.original.as_bytes()) {
                    Ok(()) => restored_count += 1,
                    Err(re) => restore_failures.push(format!("'{}': {}", prev.path.display(), re)),
                }
            }
            let fully_rolled_back = restore_failures.is_empty();
            for r in results.iter_mut() {
                r.committed = false;
                r.rolled_back = fully_rolled_back;
            }
            results[idx].message = format!("Atomic disk commit failed: {}", e);
            let message = if fully_rolled_back {
                format!(
                    "ALL-OR-NOTHING ROLLBACK: Disk write failed on '{}'; restored {} previously written file(s).",
                    prep.path.display(),
                    restored_count
                )
            } else {
                format!(
                    "PARTIAL ROLLBACK FAILURE: Disk write failed on '{}'; restored {}/{} previously written file(s), failed to restore: {}",
                    prep.path.display(),
                    restored_count,
                    committed_indices.len(),
                    restore_failures.join("; ")
                )
            };
            return BatchTxResult {
                committed: false,
                rolled_back: fully_rolled_back,
                tx_id: None,
                files_modified: restore_failures.len(),
                message,
                results,
            };
        }
        committed_indices.push(idx);
    }

    for r in results.iter_mut() {
        r.committed = true;
        r.rolled_back = false;
        r.message = "Edit verified by Tree-Sitter AST and committed atomically (temp + fsync + rename)."
            .to_string();
    }

    BatchTxResult {
        committed: true,
        rolled_back: false,
        tx_id: None,
        files_modified: prepared.len(),
        message: format!(
            "All {} file(s) verified by Tree-Sitter AST and committed atomically.",
            prepared.len()
        ),
        results,
    }
}

pub fn apply_symbol_replace(
    path: &Path,
    symbol_name: &str,
    new_source: &str,
    verify_syntax: bool,
) -> TxEditResult {
    let file_display = path.display().to_string();
    let original = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            return TxEditResult {
                committed: false,
                rolled_back: false,
                tx_id: None,
                file: file_display,
                message: format!("Failed to read target file: {}", e),
                syntax_errors: Vec::new(),
                lines_before: 0,
                lines_after: 0,
            };
        }
    };

    let lines_before = original.lines().count();
    let sym = match find_unique_symbol(path, &original, symbol_name) {
        Ok(s) => s,
        Err(e) => {
            return TxEditResult {
                committed: false,
                rolled_back: false,
                tx_id: None,
                file: file_display,
                message: e,
                syntax_errors: Vec::new(),
                lines_before,
                lines_after: lines_before,
            };
        }
    };

    let mut candidate = String::with_capacity(original.len() + new_source.len());
    candidate.push_str(&original[..sym.start_byte]);
    candidate.push_str(new_source);
    candidate.push_str(&original[sym.end_byte..]);
    let lines_after = candidate.lines().count();

    if verify_syntax {
        let before_errs = parse_source(path, &original).syntax_errors;
        let after_errs = parse_source(path, &candidate).syntax_errors;
        let newly_introduced = find_new_syntax_errors(&before_errs, &after_errs);
        if !newly_introduced.is_empty() {
            return TxEditResult {
                committed: false,
                rolled_back: true,
                tx_id: None,
                file: file_display,
                message: format!(
                    "ATOMIC ROLLBACK: Symbol '{}' replacement introduced {} new Tree-Sitter syntax error(s). Disk was NOT modified.",
                    symbol_name,
                    newly_introduced.len()
                ),
                syntax_errors: newly_introduced,
                lines_before,
                lines_after,
            };
        }
    }

    match atomic_write_file(path, candidate.as_bytes()) {
        Ok(()) => TxEditResult {
            committed: true,
            rolled_back: false,
            tx_id: None,
            file: file_display,
            message: format!(
                "Symbol '{}' (L{}-L{}) replaced via Tree-Sitter byte span and committed atomically.",
                symbol_name, sym.start_line, sym.end_line
            ),
            syntax_errors: Vec::new(),
            lines_before,
            lines_after,
        },
        Err(e) => TxEditResult {
            committed: false,
            rolled_back: true,
            tx_id: None,
            file: file_display,
            message: format!("Atomic disk commit failed: {}", e),
            syntax_errors: Vec::new(),
            lines_before,
            lines_after: lines_before,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_rolls_back_all_files_when_second_file_breaks_syntax() {
        let f1 = std::env::temp_dir().join("storm_batch_f1.rs");
        let f2 = std::env::temp_dir().join("storm_batch_f2.rs");
        let orig1 = "pub fn a() -> i32 { 1 }\n";
        let orig2 = "pub fn b() -> i32 { 2 }\n";
        fs::write(&f1, orig1).unwrap();
        fs::write(&f2, orig2).unwrap();

        let batch = apply_transactional_batch(
            &[
                BatchEditItem {
                    path: f1.clone(),
                    old_text: "{ 1 }".into(),
                    new_text: "{ 10 }".into(),
                },
                BatchEditItem {
                    path: f2.clone(),
                    old_text: "{ 2 }".into(),
                    new_text: "{ ;;; {{{ broken".into(),
                },
            ],
            true,
        );
        assert!(!batch.committed);
        assert!(batch.rolled_back);
        assert_eq!(batch.files_modified, 0);
        assert_eq!(fs::read_to_string(&f1).unwrap(), orig1);
        assert_eq!(fs::read_to_string(&f2).unwrap(), orig2);

        let _ = fs::remove_file(&f1);
        let _ = fs::remove_file(&f2);
    }

    #[test]
    fn symbol_replace_updates_exact_ast_span_and_rolls_back_on_error() {
        let f = std::env::temp_dir().join("storm_sym_replace.rs");
        let orig = "pub fn greet() -> &'static str {\n    \"hi\"\n}\n";
        fs::write(&f, orig).unwrap();

        let bad = apply_symbol_replace(&f, "greet", "pub fn greet( { broken", true);
        assert!(!bad.committed);
        assert!(bad.rolled_back);
        assert_eq!(fs::read_to_string(&f).unwrap(), orig);

        let ok = apply_symbol_replace(
            &f,
            "greet",
            "pub fn greet() -> &'static str { \"hello\" }",
            true,
        );
        assert!(ok.committed);
        assert!(fs::read_to_string(&f).unwrap().contains("hello"));

        let _ = fs::remove_file(&f);
    }

    #[test]
    fn journal_records_and_undoes_transactions_atomically() {
        let f = std::env::temp_dir().join("storm_journal_test.rs");
        let orig = "pub fn v() -> i32 { 1 }\n";
        fs::write(&f, orig).unwrap();

        let mut journal = EditJournal::new();
        let tx = journal.record(
            "storm_edit_tx",
            vec![JournalFileSnapshot {
                path: f.clone(),
                before_content: orig.to_string(),
            }],
        );
        fs::write(&f, "pub fn v() -> i32 { 99 }\n").unwrap();

        let undo = journal.undo(Some(&tx));
        assert!(undo.undone);
        assert_eq!(undo.files_restored, 1);
        assert_eq!(fs::read_to_string(&f).unwrap(), orig);

        let empty = journal.undo(None);
        assert!(!empty.undone);

        let _ = fs::remove_file(&f);
    }

    #[test]
    fn journal_retains_entry_when_restore_fails() {
        let missing = std::env::temp_dir()
            .join("storm_nonexistent_dir_v041")
            .join("missing.rs");
        let mut journal = EditJournal::new();
        let tx = journal.record(
            "storm_edit_tx",
            vec![JournalFileSnapshot {
                path: missing,
                before_content: "fn x() {}\n".to_string(),
            }],
        );

        let fail1 = journal.undo(Some(&tx));
        assert!(!fail1.undone);
        assert!(fail1.message.contains("retained"));

        // Entry must still exist in the journal after a failed restore.
        let fail2 = journal.undo(Some(&tx));
        assert!(!fail2.undone);
        assert!(!fail2.message.contains("not found"));
    }

    #[test]
    fn restore_files_attempts_all_snapshots_and_reports_partial_failures() {
        let f1 = std::env::temp_dir().join("storm_fault_inj_restore_1.rs");
        let missing = std::env::temp_dir()
            .join("storm_fault_inj_missing_dir_v060")
            .join("missing.rs");
        let f3 = std::env::temp_dir().join("storm_fault_inj_restore_3.rs");
        fs::write(&f1, "pub fn a() { /* dirty */ }\n").unwrap();
        fs::write(&f3, "pub fn c() { /* dirty */ }\n").unwrap();

        let snapshots = vec![
            JournalFileSnapshot {
                path: f1.clone(),
                before_content: "pub fn a() { /* clean */ }\n".to_string(),
            },
            JournalFileSnapshot {
                path: missing,
                before_content: "pub fn b() {}\n".to_string(),
            },
            JournalFileSnapshot {
                path: f3.clone(),
                before_content: "pub fn c() { /* clean */ }\n".to_string(),
            },
        ];

        let err = restore_files(&snapshots).expect_err("missing directory must fail restore");
        assert!(err.contains("restored 2/3"), "unexpected err: {}", err);
        assert!(err.contains("missing.rs"), "unexpected err: {}", err);
        assert_eq!(
            fs::read_to_string(&f1).unwrap(),
            "pub fn a() { /* clean */ }\n"
        );
        assert_eq!(
            fs::read_to_string(&f3).unwrap(),
            "pub fn c() { /* clean */ }\n"
        );

        let _ = fs::remove_file(&f1);
        let _ = fs::remove_file(&f3);
    }

    #[test]
    fn journal_discard_removes_only_matching_transaction() {
        let mut journal = EditJournal::new();
        let tx1 = journal.record("storm_edit_tx", Vec::new());
        let tx2 = journal.record("storm_edit_tx", Vec::new());

        assert!(journal.discard(&tx1));
        assert!(!journal.discard(&tx1));
        let res = journal.undo(Some(&tx1));
        assert!(!res.undone);
        assert!(res.message.contains("not found"));

        assert!(journal.discard(&tx2));
    }
}
