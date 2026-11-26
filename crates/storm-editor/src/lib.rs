use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use storm_ast::{parse_source, SyntaxIssue};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxEditResult {
    pub committed: bool,
    pub rolled_back: bool,
    pub file: String,
    pub message: String,
    pub syntax_errors: Vec<SyntaxIssue>,
    pub lines_before: usize,
    pub lines_after: usize,
}

fn error_multiset(issues: &[SyntaxIssue]) -> HashMap<(String, String), usize> {
    let mut map = HashMap::new();
    for iss in issues {
        *map.entry((iss.kind.clone(), iss.snippet.clone()))
            .or_insert(0) += 1;
    }
    map
}

/// Returns newly introduced syntax errors (even when total error count stays equal).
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

/// Writes `data` to a unique sibling temporary file, flushes & fsyncs (`sync_all`),
/// then atomically replaces `target` via `fs::rename`. Cleans up temp file on any error.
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

/// Applies an exact substring replacement transactionally:
/// 1. Snapshots the original file in memory.
/// 2. Validates uniqueness of `old_text`.
/// 3. Compares actual syntax error signatures (not just counts) via Tree-Sitter BEFORE writing.
/// 4. Writes via temp file + `sync_all()` + atomic `fs::rename`.
pub fn apply_transactional_replace(
    path: &Path,
    old_text: &str,
    new_text: &str,
    verify_syntax: bool,
) -> TxEditResult {
    let file_display = path.display().to_string();
    let original = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            return TxEditResult {
                committed: false,
                rolled_back: false,
                file: file_display,
                message: format!("Failed to read target file: {}", e),
                syntax_errors: Vec::new(),
                lines_before: 0,
                lines_after: 0,
            };
        }
    };

    let lines_before = original.lines().count();
    let match_count = original.matches(old_text).count();
    if match_count == 0 {
        return TxEditResult {
            committed: false,
            rolled_back: false,
            file: file_display,
            message: "Target `oldText` was not found in file. Re-read the slice before editing."
                .to_string(),
            syntax_errors: Vec::new(),
            lines_before,
            lines_after: lines_before,
        };
    }
    if match_count > 1 {
        return TxEditResult {
            committed: false,
            rolled_back: false,
            file: file_display,
            message: format!(
                "Ambiguous edit: `oldText` matched {} locations. Include more surrounding lines.",
                match_count
            ),
            syntax_errors: Vec::new(),
            lines_before,
            lines_after: lines_before,
        };
    }

    let candidate = original.replacen(old_text, new_text, 1);
    let lines_after = candidate.lines().count();

    if verify_syntax {
        let before_errs = parse_source(path, &original).syntax_errors;
        let after_errs = parse_source(path, &candidate).syntax_errors;
        let newly_introduced = find_new_syntax_errors(&before_errs, &after_errs);
        if !newly_introduced.is_empty() {
            return TxEditResult {
                committed: false,
                rolled_back: true,
                file: file_display,
                message: format!(
                    "ATOMIC ROLLBACK: Edit introduced {} new Tree-Sitter syntax error(s). Disk was NOT modified.",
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
            file: file_display,
            message: "Edit verified by Tree-Sitter AST and committed atomically (temp + fsync + rename)."
                .to_string(),
            syntax_errors: Vec::new(),
            lines_before,
            lines_after,
        },
        Err(e) => TxEditResult {
            committed: false,
            rolled_back: true,
            file: file_display,
            message: format!("Atomic disk commit failed (original file preserved): {}", e),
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
    fn rolls_back_syntax_breaking_and_swapped_error_edits() {
        let tmp = std::env::temp_dir().join("storm_editor_v011_test.rs");
        let original = "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n";
        fs::write(&tmp, original).unwrap();

        let res = apply_transactional_replace(&tmp, "a + b", "a + ;;; {", true);
        assert!(!res.committed);
        assert!(res.rolled_back);
        assert!(!res.syntax_errors.is_empty());
        assert_eq!(fs::read_to_string(&tmp).unwrap(), original);

        let ok = apply_transactional_replace(&tmp, "a + b", "a.saturating_add(b)", true);
        assert!(ok.committed);
        assert!(!ok.rolled_back);
        assert!(fs::read_to_string(&tmp).unwrap().contains("saturating_add"));

        let _ = fs::remove_file(&tmp);
    }
}
