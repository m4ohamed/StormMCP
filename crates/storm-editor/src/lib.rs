use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use storm_ast::{find_symbol_resolved, parse_source, SyntaxIssue};

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxEditResult {
    pub committed: bool,
    pub rolled_back: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx_id: Option<String>,
    pub file: String,
    pub message: String,
    pub syntax_errors: Vec<SyntaxIssue>,
    pub lines_before: usize,
    pub lines_after: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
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
    #[serde(default, skip_serializing_if = "is_false")]
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx_id: Option<String>,
    pub files_modified: usize,
    pub message: String,
    pub results: Vec<TxEditResult>,
}

/// Captures the exact pre-transaction state of a file path (including Unix permission
/// bits) so `storm_undo` and semantic rollback reverse edits, creations, deletions,
/// and renames uniformly without stripping executable bits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileState {
    Absent,
    Present {
        content: Vec<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unix_mode: Option<u32>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JournalFileSnapshot {
    pub path: PathBuf,
    pub before: FileState,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub created_dirs: Vec<PathBuf>,
}

impl JournalFileSnapshot {
    pub fn present(path: PathBuf, content: impl Into<Vec<u8>>) -> Self {
        Self {
            path,
            before: FileState::Present {
                content: content.into(),
                unix_mode: None,
            },
            created_dirs: Vec::new(),
        }
    }

    pub fn present_with_mode(
        path: PathBuf,
        content: impl Into<Vec<u8>>,
        unix_mode: Option<u32>,
    ) -> Self {
        Self {
            path,
            before: FileState::Present {
                content: content.into(),
                unix_mode,
            },
            created_dirs: Vec::new(),
        }
    }

    pub fn present_from_disk(path: PathBuf) -> std::io::Result<Self> {
        let content = fs::read(&path)?;
        let unix_mode = read_unix_mode(&path);
        Ok(Self::present_with_mode(path, content, unix_mode))
    }

    pub fn absent(path: PathBuf) -> Self {
        Self {
            path,
            before: FileState::Absent,
            created_dirs: Vec::new(),
        }
    }

    pub fn absent_with_dirs(path: PathBuf, created_dirs: Vec<PathBuf>) -> Self {
        Self {
            path,
            before: FileState::Absent,
            created_dirs,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TxStatus {
    Prepared,
    Committed,
    RollbackRequired,
}

fn default_committed_status() -> TxStatus {
    TxStatus::Committed
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalEntry {
    tx_id: String,
    tool: String,
    #[serde(default = "default_committed_status")]
    status: TxStatus,
    snapshots: Vec<JournalFileSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedJournal {
    next_seq: u64,
    entries: Vec<JournalEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RecoveryReport {
    pub recovered_transactions: usize,
    pub restored_files: usize,
    pub failed_transactions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoResult {
    pub undone: bool,
    pub tx_id: String,
    pub tool: String,
    pub files_restored: usize,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum JournalHealth {
    #[default]
    Healthy,
    RecoveryRequired { failed_transactions: Vec<String> },
    StorageFailure { reason: String },
    Corrupted { reason: String },
}

#[derive(Debug, Default)]
pub struct EditJournal {
    entries: Vec<JournalEntry>,
    next_seq: u64,
    storage_path: Option<PathBuf>,
    pub last_recovery: RecoveryReport,
    health: JournalHealth,
}

fn persistent_journal_base_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("storm-mcp").join("journals");
        }
    }
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        if !local_app.trim().is_empty() {
            return PathBuf::from(local_app).join("storm-mcp").join("journals");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("storm-mcp")
                .join("journals");
        }
    }
    std::env::temp_dir().join("storm-mcp-journals")
}

fn fnv1a_64_path(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x00000100000001b3);
    }
    h
}

impl EditJournal {
    const MAX_ENTRIES: usize = 50;

    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the current health state of this WAL journal.
    pub fn health(&self) -> &JournalHealth {
        &self.health
    }

    /// Returns `true` only when the WAL is `Healthy` and safe for new write transactions.
    pub fn is_write_allowed(&self) -> bool {
        matches!(self.health, JournalHealth::Healthy)
    }

    /// Fail-closed write gate enforced by all mutating journal operations.
    pub fn ensure_write_allowed(&self) -> Result<(), String> {
        match &self.health {
            JournalHealth::Healthy => Ok(()),
            JournalHealth::RecoveryRequired {
                failed_transactions,
            } => Err(format!(
                "WAL RECOVERY REQUIRED: {} unresolved transaction(s): {}. Refusing writes until recovery succeeds.",
                failed_transactions.len(),
                failed_transactions.join("; ")
            )),
            JournalHealth::StorageFailure { reason } => {
                Err(format!("WAL STORAGE FAILURE: {}", reason))
            }
            JournalHealth::Corrupted { reason } => Err(format!("WAL CORRUPTED: {}", reason)),
        }
    }

    /// Returns an error diagnostic if the journal is not `Healthy`.
    pub fn corruption_error(&self) -> Option<&str> {
        match &self.health {
            JournalHealth::Healthy => None,
            JournalHealth::Corrupted { reason } | JournalHealth::StorageFailure { reason } => {
                Some(reason.as_str())
            }
            JournalHealth::RecoveryRequired {
                failed_transactions,
            } => failed_transactions.first().map(|s| s.as_str()),
        }
    }

    /// Returns the on-disk WAL storage path, if this journal is disk-backed.
    pub fn storage_path(&self) -> Option<&Path> {
        self.storage_path.as_deref()
    }

    /// Creates a disk-backed `EditJournal` persisted atomically to `storage_path`.
    /// Automatically runs crash recovery on any incomplete (`Prepared` / `RollbackRequired`)
    /// transactions left behind by an unexpected process crash. If an existing WAL file is
    /// corrupted or unreadable, enters fail-closed mode without overwriting the file.
    pub fn with_storage(storage_path: PathBuf) -> Self {
        let (entries, next_seq, health) = match fs::read(&storage_path) {
            Ok(raw) => match serde_json::from_slice::<PersistedJournal>(&raw) {
                Ok(persisted) => (persisted.entries, persisted.next_seq, JournalHealth::Healthy),
                Err(e) => (
                    Vec::new(),
                    0,
                    JournalHealth::Corrupted {
                        reason: format!(
                            "Corrupted WAL file '{}' ({}). Refusing writes to preserve the corrupted file; inspect or remove it before editing.",
                            storage_path.display(),
                            e
                        ),
                    },
                ),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                (Vec::new(), 0, JournalHealth::Healthy)
            }
            Err(e) => (
                Vec::new(),
                0,
                JournalHealth::StorageFailure {
                    reason: format!(
                        "Unreadable WAL file '{}' ({}). Refusing writes to preserve journal integrity.",
                        storage_path.display(),
                        e
                    ),
                },
            ),
        };

        let mut journal = Self {
            entries,
            next_seq,
            storage_path: Some(storage_path),
            last_recovery: RecoveryReport::default(),
            health,
        };

        if let Err(err) = journal.ensure_write_allowed() {
            eprintln!("[StormMCP] ERROR: {}", err);
            return journal;
        }

        match journal.recover_incomplete() {
            Ok(report) => {
                if report.recovered_transactions > 0 || !report.failed_transactions.is_empty() {
                    eprintln!(
                        "[StormMCP] Startup WAL recovery: recovered {} tx ({} files), {} failed",
                        report.recovered_transactions,
                        report.restored_files,
                        report.failed_transactions.len()
                    );
                }
                journal.last_recovery = report;
            }
            Err(err) => {
                eprintln!("[StormMCP] ERROR: {}", err);
            }
        }
        journal
    }

    /// Creates a per-workspace disk-backed journal stored outside the repository tree
    /// (preferring a persistent user state directory so journals survive OS reboots
    /// without dirtying `git status`, falling back to `temp_dir` if unavailable).
    pub fn for_workspace(workspace_root: &Path) -> Self {
        let canon = fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
        let hash = fnv1a_64_path(canon.to_string_lossy().as_bytes());
        let base_dir = persistent_journal_base_dir();
        let path = base_dir.join(format!("journal_{:016x}.json", hash));
        Self::with_storage(path)
    }

    fn persist(&self) -> Result<(), String> {
        if let JournalHealth::Corrupted { reason } | JournalHealth::StorageFailure { reason } =
            &self.health
        {
            return Err(reason.clone());
        }
        let Some(ref path) = self.storage_path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            if !parent.exists() {
                fs::create_dir_all(parent).map_err(|e| {
                    format!(
                        "failed to create journal directory '{}': {}",
                        parent.display(),
                        e
                    )
                })?;
            }
        }
        let payload = PersistedJournal {
            next_seq: self.next_seq,
            entries: self.entries.clone(),
        };
        let bytes = serde_json::to_vec(&payload)
            .map_err(|e| format!("failed to serialize undo journal: {}", e))?;
        atomic_write_file_with_mode(path, &bytes, None).map_err(|e| {
            format!(
                "failed to persist undo journal '{}': {}",
                path.display(),
                e
            )
        })
    }

    fn refresh_recovery_health(&mut self) {
        if matches!(
            self.health,
            JournalHealth::Corrupted { .. } | JournalHealth::StorageFailure { .. }
        ) {
            return;
        }
        let unresolved: Vec<String> = self
            .entries
            .iter()
            .filter(|e| matches!(e.status, TxStatus::Prepared | TxStatus::RollbackRequired))
            .map(|e| e.tx_id.clone())
            .collect();
        if unresolved.is_empty() {
            self.health = JournalHealth::Healthy;
        } else {
            self.health = JournalHealth::RecoveryRequired {
                failed_transactions: unresolved,
            };
        }
    }

    fn evict_oldest_committed(&mut self) {
        while self.entries.len() > Self::MAX_ENTRIES {
            if let Some(pos) = self
                .entries
                .iter()
                .position(|e| e.status == TxStatus::Committed)
            {
                self.entries.remove(pos);
            } else {
                break;
            }
        }
    }

    /// Write-Ahead Log phase 1: durably persists pre-edit snapshots in `Prepared` state
    /// BEFORE any workspace file is modified. Fails closed if journal health is not `Healthy`
    /// or if the WAL write fails.
    pub fn prepare(
        &mut self,
        tool: impl Into<String>,
        snapshots: Vec<JournalFileSnapshot>,
    ) -> Result<String, String> {
        self.ensure_write_allowed()?;
        self.next_seq += 1;
        let tx_id = format!("tx-{:04}", self.next_seq);
        self.entries.push(JournalEntry {
            tx_id: tx_id.clone(),
            tool: tool.into(),
            status: TxStatus::Prepared,
            snapshots,
        });
        if let Err(e) = self.persist() {
            self.entries.pop();
            self.next_seq -= 1;
            return Err(e);
        }
        Ok(tx_id)
    }

    /// Write-Ahead Log phase 2: marks a prepared transaction `Committed` and flushes the WAL.
    /// Restores in-memory state if persisting the `Committed` transition fails.
    pub fn commit(&mut self, tx_id: &str) -> Result<(), String> {
        self.ensure_write_allowed()?;
        if !self.entries.iter().any(|e| e.tx_id == tx_id) {
            return Err(format!("Transaction '{}' not found in WAL to commit.", tx_id));
        }
        let backup = self.entries.clone();
        if let Some(entry) = self.entries.iter_mut().find(|e| e.tx_id == tx_id) {
            entry.status = TxStatus::Committed;
        }
        self.evict_oldest_committed();
        if let Err(e) = self.persist() {
            self.entries = backup;
            self.refresh_recovery_health();
            if matches!(self.health, JournalHealth::Healthy) {
                self.health = JournalHealth::StorageFailure {
                    reason: format!("WAL COMMIT PERSIST FAILED for '{}': {}", tx_id, e),
                };
            }
            return Err(e);
        }
        Ok(())
    }

    /// Marks an incomplete transaction as `RollbackRequired` so startup recovery or targeted
    /// `storm_undo` can retry restoring pre-edit snapshots, and locks writes via `RecoveryRequired`.
    pub fn mark_rollback_required(&mut self, tx_id: &str) -> Result<(), String> {
        if matches!(
            self.health,
            JournalHealth::Corrupted { .. } | JournalHealth::StorageFailure { .. }
        ) {
            return Err(self.ensure_write_allowed().unwrap_err());
        }
        let Some(pos) = self.entries.iter().position(|e| e.tx_id == tx_id) else {
            return Err(format!(
                "Transaction '{}' not found in WAL to mark rollback required.",
                tx_id
            ));
        };
        self.entries[pos].status = TxStatus::RollbackRequired;
        if let Err(e) = self.persist() {
            // Keep `RollbackRequired` in memory so `undo(Some(tx_id))` / `recover_incomplete()`
            // can still recover the entry once WAL storage is writable again (prevents deadlock).
            self.refresh_recovery_health();
            return Err(e);
        }
        self.refresh_recovery_health();
        Ok(())
    }

    /// Automatically rolls back any `Prepared` or `RollbackRequired` transactions left behind
    /// by a crash or partial rollback failure. Transitions health to `RecoveryRequired` if any
    /// transaction fails to restore, or `StorageFailure` if persisting post-recovery WAL fails.
    pub fn recover_incomplete(&mut self) -> Result<RecoveryReport, String> {
        if matches!(
            self.health,
            JournalHealth::Corrupted { .. } | JournalHealth::StorageFailure { .. }
        ) {
            return Err(self.ensure_write_allowed().unwrap_err());
        }
        let backup = self.entries.clone();
        let mut report = RecoveryReport::default();
        let mut mutated = false;

        for idx in (0..self.entries.len()).rev() {
            if !matches!(
                self.entries[idx].status,
                TxStatus::Prepared | TxStatus::RollbackRequired
            ) {
                continue;
            }
            match restore_files(&self.entries[idx].snapshots) {
                Ok(n) => {
                    self.entries.remove(idx);
                    report.recovered_transactions += 1;
                    report.restored_files += n;
                    mutated = true;
                }
                Err(e) => {
                    let id = self.entries[idx].tx_id.clone();
                    self.entries[idx].status = TxStatus::RollbackRequired;
                    report.failed_transactions.push(format!("{}: {}", id, e));
                    mutated = true;
                }
            }
        }

        if mutated {
            if let Err(e) = self.persist() {
                self.entries = backup;
                let msg = format!(
                    "WAL RECOVERY PERSIST FAILED: recovered {} tx ({} files), {} failed, but failed to persist updated WAL ({}). Refusing writes until WAL storage is writable.",
                    report.recovered_transactions,
                    report.restored_files,
                    report.failed_transactions.len(),
                    e
                );
                self.health = JournalHealth::StorageFailure {
                    reason: msg.clone(),
                };
                return Err(msg);
            }
        }

        if !report.failed_transactions.is_empty() {
            self.health = JournalHealth::RecoveryRequired {
                failed_transactions: report.failed_transactions.clone(),
            };
        } else {
            self.health = JournalHealth::Healthy;
        }
        Ok(report)
    }

    /// Records a committed transaction directly (used in tests and fallback paths).
    /// Fails closed if journal health is not `Healthy` or if persisting the WAL fails.
    pub fn record(
        &mut self,
        tool: impl Into<String>,
        snapshots: Vec<JournalFileSnapshot>,
    ) -> Result<String, String> {
        self.ensure_write_allowed()?;
        let prev_entries = self.entries.clone();
        let prev_seq = self.next_seq;
        self.next_seq += 1;
        let tx_id = format!("tx-{:04}", self.next_seq);
        self.entries.push(JournalEntry {
            tx_id: tx_id.clone(),
            tool: tool.into(),
            status: TxStatus::Committed,
            snapshots,
        });
        self.evict_oldest_committed();
        if let Err(e) = self.persist() {
            self.entries = prev_entries;
            self.next_seq = prev_seq;
            return Err(format!("WAL RECORD FAILED: {}", e));
        }
        Ok(tx_id)
    }

    /// Removes a journal entry by `tx_id` once its rollback has fully succeeded.
    /// Fails closed (restoring the in-memory entry) if persisting the updated WAL fails.
    pub fn discard(&mut self, tx_id: &str) -> Result<bool, String> {
        if matches!(
            self.health,
            JournalHealth::Corrupted { .. } | JournalHealth::StorageFailure { .. }
        ) {
            return Err(self.ensure_write_allowed().unwrap_err());
        }
        if let Some(pos) = self.entries.iter().position(|e| e.tx_id == tx_id) {
            let removed = self.entries.remove(pos);
            if let Err(e) = self.persist() {
                self.entries.insert(pos, removed);
                self.refresh_recovery_health();
                if matches!(self.health, JournalHealth::Healthy) {
                    self.health = JournalHealth::StorageFailure {
                        reason: format!("WAL DISCARD PERSIST FAILED for '{}': {}", tx_id, e),
                    };
                }
                return Err(e);
            }
            self.refresh_recovery_health();
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn undo(&mut self, tx_id: Option<&str>) -> UndoResult {
        if matches!(
            self.health,
            JournalHealth::Corrupted { .. } | JournalHealth::StorageFailure { .. }
        ) {
            return UndoResult {
                undone: false,
                tx_id: tx_id.unwrap_or("").to_string(),
                tool: String::new(),
                files_restored: 0,
                message: self.ensure_write_allowed().unwrap_err(),
            };
        }
        if matches!(self.health, JournalHealth::RecoveryRequired { .. }) && tx_id.is_none() {
            return UndoResult {
                undone: false,
                tx_id: String::new(),
                tool: String::new(),
                files_restored: 0,
                message: self.ensure_write_allowed().unwrap_err(),
            };
        }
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

        if matches!(self.health, JournalHealth::RecoveryRequired { .. })
            && !matches!(
                self.entries[idx].status,
                TxStatus::Prepared | TxStatus::RollbackRequired
            )
        {
            return UndoResult {
                undone: false,
                tx_id: self.entries[idx].tx_id.clone(),
                tool: self.entries[idx].tool.clone(),
                files_restored: 0,
                message: self.ensure_write_allowed().unwrap_err(),
            };
        }

        match restore_files(&self.entries[idx].snapshots) {
            Ok(n) => {
                let mut entry = self.entries.remove(idx);
                if let Err(e) = self.persist() {
                    let tx_id_str = entry.tx_id.clone();
                    let tool_str = entry.tool.clone();
                    entry.status = TxStatus::RollbackRequired;
                    self.entries.insert(idx, entry);
                    self.refresh_recovery_health();
                    return UndoResult {
                        undone: false,
                        tx_id: tx_id_str.clone(),
                        tool: tool_str,
                        files_restored: n,
                        message: format!(
                            "PARTIAL UNDO FAILURE: Restored {} file(s), but failed to persist WAL removal for '{}' ({}). Entry retained in journal.",
                            n, tx_id_str, e
                        ),
                    };
                }
                self.refresh_recovery_health();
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
                self.entries[idx].status = TxStatus::RollbackRequired;
                let tx_id_str = self.entries[idx].tx_id.clone();
                let tool_str = self.entries[idx].tool.clone();
                let persist_note = match self.persist() {
                    Ok(()) => String::new(),
                    Err(pe) => format!(" (WAL persist also failed: {})", pe),
                };
                self.refresh_recovery_health();
                UndoResult {
                    undone: false,
                    tx_id: tx_id_str.clone(),
                    tool: tool_str,
                    files_restored: 0,
                    message: format!(
                        "Undo failed while restoring files (journal entry '{}' retained and marked ROLLBACK_REQUIRED): {}{}",
                        tx_id_str, err, persist_note
                    ),
                }
            }
        }
    }
}

/// Attempts to restore every snapshot in reverse order (handling `Present` writes with
/// original Unix permissions, `Absent` file removals, and cleanup of newly created empty
/// parent directories). Never aborts early on the first error so all remaining files
/// are still recovered; returns `Err` listing every failure if any file could not be restored.
pub fn restore_files(snapshots: &[JournalFileSnapshot]) -> Result<usize, String> {
    let mut restored = 0usize;
    let mut failures: Vec<String> = Vec::new();
    for snap in snapshots.iter().rev() {
        let op = match &snap.before {
            FileState::Present { content, unix_mode } => {
                atomic_write_file_with_mode(&snap.path, content, *unix_mode)
            }
            FileState::Absent => {
                let rm = if snap.path.exists() {
                    fs::remove_file(&snap.path)
                } else {
                    Ok(())
                };
                if rm.is_ok() {
                    for dir in &snap.created_dirs {
                        let _ = fs::remove_dir(dir);
                    }
                }
                rm
            }
        };
        match op {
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

/// Generates a compact unified diff snippet between `before` and `after` for `dryRun` previews.
pub fn generate_unified_diff(file_label: &str, before: &str, after: &str) -> String {
    if before == after {
        return format!("--- a/{}\n+++ b/{}\n(no changes)\n", file_label, file_label);
    }
    let old_lines: Vec<&str> = before.lines().collect();
    let new_lines: Vec<&str> = after.lines().collect();

    let mut prefix = 0usize;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix < old_lines.len().saturating_sub(prefix)
        && suffix < new_lines.len().saturating_sub(prefix)
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let ctx = 2usize;
    let old_start = prefix.saturating_sub(ctx);
    let old_end = (old_lines.len() - suffix + ctx).min(old_lines.len());
    let new_start = prefix.saturating_sub(ctx);
    let new_end = (new_lines.len() - suffix + ctx).min(new_lines.len());

    let mut out = format!(
        "--- a/{}\n+++ b/{}\n@@ -{},{} +{},{} @@\n",
        file_label,
        file_label,
        old_start + 1,
        old_end.saturating_sub(old_start),
        new_start + 1,
        new_end.saturating_sub(new_start)
    );

    let mut emitted = 0usize;
    const MAX_DIFF_LINES: usize = 120;

    for line in &old_lines[old_start..prefix] {
        if emitted < MAX_DIFF_LINES {
            out.push_str(&format!(" {}\n", line));
            emitted += 1;
        }
    }
    for line in &old_lines[prefix..(old_lines.len() - suffix)] {
        if emitted < MAX_DIFF_LINES {
            out.push_str(&format!("-{}\n", line));
            emitted += 1;
        }
    }
    for line in &new_lines[prefix..(new_lines.len() - suffix)] {
        if emitted < MAX_DIFF_LINES {
            out.push_str(&format!("+{}\n", line));
            emitted += 1;
        }
    }
    for line in &new_lines[(new_lines.len() - suffix)..new_end] {
        if emitted < MAX_DIFF_LINES {
            out.push_str(&format!(" {}\n", line));
            emitted += 1;
        }
    }
    if emitted >= MAX_DIFF_LINES {
        out.push_str("... (diff truncated)\n");
    }
    out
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

fn read_unix_mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        fs::metadata(path).ok().map(|m| m.permissions().mode())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

fn apply_unix_mode(path: &Path, mode: Option<u32>) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        if let Some(m) = mode {
            fs::set_permissions(path, fs::Permissions::from_mode(m))?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// Returns newly-to-be-created ancestor directories of `path` ordered deepest-first
/// so `restore_files` can remove empty created directories cleanly on undo.
pub fn collect_missing_parent_dirs(path: &Path) -> Vec<PathBuf> {
    let mut missing = Vec::new();
    let mut cur = path.parent();
    while let Some(dir) = cur {
        if dir.as_os_str().is_empty() || dir.exists() {
            break;
        }
        missing.push(dir.to_path_buf());
        cur = dir.parent();
    }
    missing
}

#[cfg(unix)]
fn sync_parent_dir(parent: &Path) -> std::io::Result<()> {
    let is_ignorable = |kind: std::io::ErrorKind| {
        matches!(
            kind,
            std::io::ErrorKind::InvalidInput
                | std::io::ErrorKind::Unsupported
                | std::io::ErrorKind::PermissionDenied
        )
    };
    match fs::File::open(parent) {
        Ok(dir) => match dir.sync_all() {
            Ok(()) => Ok(()),
            Err(e) if is_ignorable(e.kind()) => Ok(()),
            Err(e) => Err(e),
        },
        Err(e) if is_ignorable(e.kind()) => Ok(()),
        Err(e) => Err(e),
    }
}

fn atomic_write_file(target: &Path, data: &[u8]) -> std::io::Result<()> {
    let existing_mode = read_unix_mode(target);
    atomic_write_file_with_mode(target, data, existing_mode)
}

fn resolve_parent_dir(target: &Path) -> &Path {
    target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn atomic_write_file_with_mode(
    target: &Path,
    data: &[u8],
    unix_mode: Option<u32>,
) -> std::io::Result<()> {
    let parent = resolve_parent_dir(target);
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("target");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path: PathBuf = parent.join(format!(
        ".{}.storm_tmp_{}_{}_{}",
        file_name,
        std::process::id(),
        nanos,
        seq
    ));

    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        f.write_all(data)?;
        f.flush()?;
        f.sync_all()?;
        apply_unix_mode(&tmp_path, unix_mode)?;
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

    #[cfg(unix)]
    {
        sync_parent_dir(parent)?;
    }

    Ok(())
}

pub fn apply_transactional_replace(
    path: &Path,
    old_text: &str,
    new_text: &str,
    verify_syntax: bool,
    dry_run: bool,
) -> TxEditResult {
    let batch = apply_transactional_batch(
        &[BatchEditItem {
            path: path.to_path_buf(),
            old_text: old_text.to_string(),
            new_text: new_text.to_string(),
        }],
        verify_syntax,
        dry_run,
    );
    batch.results.into_iter().next().unwrap_or(TxEditResult {
        committed: false,
        rolled_back: true,
        dry_run,
        tx_id: None,
        file: path.display().to_string(),
        message: batch.message,
        syntax_errors: Vec::new(),
        lines_before: 0,
        lines_after: 0,
        diff: None,
    })
}

fn ambiguous_match_lines_summary(content: &str, needle: &str, max_show: usize) -> String {
    let mut lines: Vec<usize> = Vec::new();
    let mut total = 0usize;
    for (byte_idx, _) in content.match_indices(needle) {
        total += 1;
        if lines.len() < max_show {
            let line_num = content[..byte_idx].bytes().filter(|&b| b == b'\n').count() + 1;
            lines.push(line_num);
        }
    }
    let formatted = lines
        .iter()
        .map(|l| l.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    if total > lines.len() {
        format!("[{}, ... ({} more)]", formatted, total - lines.len())
    } else {
        format!("[{}]", formatted)
    }
}

pub fn apply_transactional_replace_with_options(
    path: &Path,
    old_text: &str,
    new_text: &str,
    replace_all: bool,
    expected_matches: Option<usize>,
    verify_syntax: bool,
    dry_run: bool,
) -> TxEditResult {
    if !replace_all && expected_matches.is_none() {
        return apply_transactional_replace(path, old_text, new_text, verify_syntax, dry_run);
    }

    let file_display = path.display().to_string();
    if old_text.is_empty() {
        return TxEditResult {
            committed: false,
            rolled_back: true,
            dry_run,
            tx_id: None,
            file: file_display,
            message: "Invalid edit: `oldText` must not be empty.".to_string(),
            syntax_errors: Vec::new(),
            lines_before: 0,
            lines_after: 0,
            diff: None,
        };
    }

    let original = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            return TxEditResult {
                committed: false,
                rolled_back: true,
                dry_run,
                tx_id: None,
                file: file_display,
                message: format!("Failed to read target file: {}", e),
                syntax_errors: Vec::new(),
                lines_before: 0,
                lines_after: 0,
                diff: None,
            };
        }
    };

    let lines_before = original.lines().count();
    let match_count = original.matches(old_text).count();
    if match_count == 0 {
        return TxEditResult {
            committed: false,
            rolled_back: true,
            dry_run,
            tx_id: None,
            file: file_display,
            message: "Target `oldText` was not found in file.".to_string(),
            syntax_errors: Vec::new(),
            lines_before,
            lines_after: lines_before,
            diff: None,
        };
    }
    if !replace_all && match_count > 1 {
        let lines_summary = ambiguous_match_lines_summary(&original, old_text, 10);
        return TxEditResult {
            committed: false,
            rolled_back: true,
            dry_run,
            tx_id: None,
            file: file_display,
            message: format!(
                "Ambiguous edit: `oldText` matched {} locations at lines {}. Set `replaceAll: true` to replace all occurrences.",
                match_count, lines_summary
            ),
            syntax_errors: Vec::new(),
            lines_before,
            lines_after: lines_before,
            diff: None,
        };
    }
    if let Some(expected) = expected_matches {
        if match_count != expected {
            return TxEditResult {
                committed: false,
                rolled_back: true,
                dry_run,
                tx_id: None,
                file: file_display,
                message: format!(
                    "ATOMIC ROLLBACK: Expected {} match(es) for `oldText`, found {}. Disk was NOT modified.",
                    expected, match_count
                ),
                syntax_errors: Vec::new(),
                lines_before,
                lines_after: lines_before,
                diff: None,
            };
        }
    }

    let candidate = if replace_all {
        original.replace(old_text, new_text)
    } else {
        original.replacen(old_text, new_text, 1)
    };
    let lines_after = candidate.lines().count();

    if verify_syntax {
        let before_errs = parse_source(path, &original).syntax_errors;
        let after_errs = parse_source(path, &candidate).syntax_errors;
        let newly_introduced = find_new_syntax_errors(&before_errs, &after_errs);
        if !newly_introduced.is_empty() {
            return TxEditResult {
                committed: false,
                rolled_back: true,
                dry_run,
                tx_id: None,
                file: file_display,
                message: format!(
                    "ATOMIC ROLLBACK: Edit introduced {} new Tree-Sitter syntax error(s). Disk was NOT modified.",
                    newly_introduced.len()
                ),
                syntax_errors: newly_introduced,
                lines_before,
                lines_after,
                diff: None,
            };
        }
    }

    if dry_run {
        let diff = generate_unified_diff(&file_display, &original, &candidate);
        return TxEditResult {
            committed: false,
            rolled_back: false,
            dry_run: true,
            tx_id: None,
            file: file_display,
            message: format!(
                "Dry-run validated {} replacement(s). Disk was NOT modified.",
                match_count
            ),
            syntax_errors: Vec::new(),
            lines_before,
            lines_after,
            diff: Some(diff),
        };
    }

    if let Err(e) = atomic_write_file(path, candidate.as_bytes()) {
        return TxEditResult {
            committed: false,
            rolled_back: true,
            dry_run: false,
            tx_id: None,
            file: file_display,
            message: format!("Atomic write failed (zero bytes committed): {}", e),
            syntax_errors: Vec::new(),
            lines_before,
            lines_after: lines_before,
            diff: None,
        };
    }

    TxEditResult {
        committed: true,
        rolled_back: false,
        dry_run: false,
        tx_id: None,
        file: file_display,
        message: format!(
            "Committed atomic edit replacing {} occurrence(s).",
            match_count
        ),
        syntax_errors: Vec::new(),
        lines_before,
        lines_after,
        diff: None,
    }
}

pub fn apply_transactional_batch(
    edits: &[BatchEditItem],
    verify_syntax: bool,
    dry_run: bool,
) -> BatchTxResult {
    if edits.is_empty() {
        return BatchTxResult {
            committed: false,
            rolled_back: false,
            dry_run,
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
    }

    let mut prepared: Vec<PreparedEdit> = Vec::with_capacity(edits.len());
    let mut results: Vec<TxEditResult> = Vec::with_capacity(edits.len());
    let mut seen_paths: HashSet<PathBuf> = HashSet::with_capacity(edits.len());
    let mut any_failed = false;

    for item in edits {
        let file_display = item.path.display().to_string();
        let canonical = fs::canonicalize(&item.path).unwrap_or_else(|_| item.path.clone());
        if !seen_paths.insert(canonical) {
            any_failed = true;
            results.push(TxEditResult {
                committed: false,
                rolled_back: true,
                dry_run,
                tx_id: None,
                file: file_display,
                message: "Duplicate target file path in batch edit; combine edits to the same file into a single entry."
                    .to_string(),
                syntax_errors: Vec::new(),
                lines_before: 0,
                lines_after: 0,
                diff: None,
            });
            continue;
        }
        if item.old_text.is_empty() {
            any_failed = true;
            results.push(TxEditResult {
                committed: false,
                rolled_back: true,
                dry_run,
                tx_id: None,
                file: file_display,
                message: "Invalid edit: `oldText` must not be empty.".to_string(),
                syntax_errors: Vec::new(),
                lines_before: 0,
                lines_after: 0,
                diff: None,
            });
            continue;
        }
        let original = match fs::read_to_string(&item.path) {
            Ok(s) => s,
            Err(e) => {
                any_failed = true;
                results.push(TxEditResult {
                    committed: false,
                    rolled_back: true,
                    dry_run,
                    tx_id: None,
                    file: file_display,
                    message: format!("Failed to read target file: {}", e),
                    syntax_errors: Vec::new(),
                    lines_before: 0,
                    lines_after: 0,
                    diff: None,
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
                dry_run,
                tx_id: None,
                file: file_display,
                message: "Target `oldText` was not found in file.".to_string(),
                syntax_errors: Vec::new(),
                lines_before,
                lines_after: lines_before,
                diff: None,
            });
            continue;
        }
        if match_count > 1 {
            let lines_summary = ambiguous_match_lines_summary(&original, &item.old_text, 10);
            any_failed = true;
            results.push(TxEditResult {
                committed: false,
                rolled_back: true,
                dry_run,
                tx_id: None,
                file: file_display,
                message: format!(
                    "Ambiguous edit: `oldText` matched {} locations at lines {}.",
                    match_count, lines_summary
                ),
                syntax_errors: Vec::new(),
                lines_before,
                lines_after: lines_before,
                diff: None,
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
                    dry_run,
                    tx_id: None,
                    file: file_display,
                    message: format!(
                        "ATOMIC ROLLBACK: Edit introduced {} new Tree-Sitter syntax error(s). Disk was NOT modified.",
                        newly_introduced.len()
                    ),
                    syntax_errors: newly_introduced,
                    lines_before,
                    lines_after,
                    diff: None,
                });
                continue;
            }
        }

        let diff = if dry_run {
            Some(generate_unified_diff(&file_display, &original, &candidate))
        } else {
            None
        };
        prepared.push(PreparedEdit {
            path: item.path.clone(),
            original,
            candidate,
        });
        results.push(TxEditResult {
            committed: false,
            rolled_back: false,
            dry_run,
            tx_id: None,
            file: file_display,
            message: if dry_run {
                "Dry-run validated by Tree-Sitter AST. Disk was NOT modified.".to_string()
            } else {
                "Validated in memory.".to_string()
            },
            syntax_errors: Vec::new(),
            lines_before,
            lines_after,
            diff,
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
            dry_run,
            tx_id: None,
            files_modified: 0,
            message: "ALL-OR-NOTHING ROLLBACK: One or more edits failed validation. Zero files were modified."
                .to_string(),
            results,
        };
    }

    if dry_run {
        return BatchTxResult {
            committed: false,
            rolled_back: false,
            dry_run: true,
            tx_id: None,
            files_modified: 0,
            message: format!(
                "DRY RUN: All {} file(s) passed validation. Zero bytes written to disk.",
                prepared.len()
            ),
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
                dry_run: false,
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
        dry_run: false,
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
    kind_filter: Option<&str>,
    line_hint: Option<usize>,
    dry_run: bool,
) -> TxEditResult {
    let file_display = path.display().to_string();
    let original = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            return TxEditResult {
                committed: false,
                rolled_back: false,
                dry_run,
                tx_id: None,
                file: file_display,
                message: format!("Failed to read target file: {}", e),
                syntax_errors: Vec::new(),
                lines_before: 0,
                lines_after: 0,
                diff: None,
            };
        }
    };

    let lines_before = original.lines().count();
    let sym = match find_symbol_resolved(path, &original, symbol_name, kind_filter, line_hint) {
        Ok(s) => s,
        Err(e) => {
            return TxEditResult {
                committed: false,
                rolled_back: false,
                dry_run,
                tx_id: None,
                file: file_display,
                message: e,
                syntax_errors: Vec::new(),
                lines_before,
                lines_after: lines_before,
                diff: None,
            };
        }
    };

    if sym.start_byte > sym.end_byte {
        return TxEditResult {
            committed: false,
            rolled_back: false,
            dry_run,
            tx_id: None,
            file: file_display,
            message: format!(
                "Invalid inverted symbol byte span [{}..{}] for '{}'.",
                sym.start_byte, sym.end_byte, sym.qualified_name
            ),
            syntax_errors: Vec::new(),
            lines_before,
            lines_after: lines_before,
            diff: None,
        };
    }
    let (Some(prefix), Some(suffix)) = (
        original.get(..sym.start_byte),
        original.get(sym.end_byte..),
    ) else {
        return TxEditResult {
            committed: false,
            rolled_back: false,
            dry_run,
            tx_id: None,
            file: file_display,
            message: format!(
                "Invalid symbol byte span [{}..{}] for '{}' (file length {} bytes or non-UTF-8 boundary).",
                sym.start_byte,
                sym.end_byte,
                sym.qualified_name,
                original.len()
            ),
            syntax_errors: Vec::new(),
            lines_before,
            lines_after: lines_before,
            diff: None,
        };
    };

    let mut candidate = String::with_capacity(prefix.len() + new_source.len() + suffix.len());
    candidate.push_str(prefix);
    candidate.push_str(new_source);
    candidate.push_str(suffix);
    let lines_after = candidate.lines().count();

    if verify_syntax {
        let before_errs = parse_source(path, &original).syntax_errors;
        let after_errs = parse_source(path, &candidate).syntax_errors;
        let newly_introduced = find_new_syntax_errors(&before_errs, &after_errs);
        if !newly_introduced.is_empty() {
            return TxEditResult {
                committed: false,
                rolled_back: true,
                dry_run,
                tx_id: None,
                file: file_display,
                message: format!(
                    "ATOMIC ROLLBACK: Symbol '{}' replacement introduced {} new Tree-Sitter syntax error(s). Disk was NOT modified.",
                    sym.qualified_name,
                    newly_introduced.len()
                ),
                syntax_errors: newly_introduced,
                lines_before,
                lines_after,
                diff: None,
            };
        }
    }

    if dry_run {
        return TxEditResult {
            committed: false,
            rolled_back: false,
            dry_run: true,
            tx_id: None,
            file: file_display.clone(),
            message: format!(
                "DRY RUN: Symbol '{}' (L{}-L{}) validated via Tree-Sitter. Disk was NOT modified.",
                sym.qualified_name, sym.start_line, sym.end_line
            ),
            syntax_errors: Vec::new(),
            lines_before,
            lines_after,
            diff: Some(generate_unified_diff(&file_display, &original, &candidate)),
        };
    }

    match atomic_write_file(path, candidate.as_bytes()) {
        Ok(()) => TxEditResult {
            committed: true,
            rolled_back: false,
            dry_run: false,
            tx_id: None,
            file: file_display,
            message: format!(
                "Symbol '{}' (L{}-L{}) replaced via Tree-Sitter byte span and committed atomically.",
                sym.qualified_name, sym.start_line, sym.end_line
            ),
            syntax_errors: Vec::new(),
            lines_before,
            lines_after,
            diff: None,
        },
        Err(e) => TxEditResult {
            committed: false,
            rolled_back: true,
            dry_run: false,
            tx_id: None,
            file: file_display,
            message: format!("Atomic disk commit failed: {}", e),
            syntax_errors: Vec::new(),
            lines_before,
            lines_after: lines_before,
            diff: None,
        },
    }
}

pub fn apply_create_file(
    path: &Path,
    content: &str,
    overwrite: bool,
    verify_syntax: bool,
    dry_run: bool,
) -> (TxEditResult, Vec<JournalFileSnapshot>) {
    let file_display = path.display().to_string();
    let existed = path.exists();
    if existed && !overwrite {
        return (
            TxEditResult {
                committed: false,
                rolled_back: false,
                dry_run,
                tx_id: None,
                file: file_display,
                message: "File already exists; pass overwrite=true to replace it.".to_string(),
                syntax_errors: Vec::new(),
                lines_before: 0,
                lines_after: 0,
                diff: None,
            },
            Vec::new(),
        );
    }

    let before_str = if existed {
        match fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                return (
                    TxEditResult {
                        committed: false,
                        rolled_back: false,
                        dry_run,
                        tx_id: None,
                        file: file_display,
                        message: format!("Failed to read existing file before overwrite: {}", e),
                        syntax_errors: Vec::new(),
                        lines_before: 0,
                        lines_after: 0,
                        diff: None,
                    },
                    Vec::new(),
                );
            }
        }
    } else {
        String::new()
    };

    let lines_before = before_str.lines().count();
    let lines_after = content.lines().count();

    if verify_syntax {
        let errs = parse_source(path, content).syntax_errors;
        if !errs.is_empty() {
            return (
                TxEditResult {
                    committed: false,
                    rolled_back: true,
                    dry_run,
                    tx_id: None,
                    file: file_display,
                    message: format!(
                        "ATOMIC ROLLBACK: New file contains {} Tree-Sitter syntax error(s). Disk was NOT modified.",
                        errs.len()
                    ),
                    syntax_errors: errs,
                    lines_before,
                    lines_after,
                    diff: None,
                },
                Vec::new(),
            );
        }
    }

    if dry_run {
        return (
            TxEditResult {
                committed: false,
                rolled_back: false,
                dry_run: true,
                tx_id: None,
                file: file_display.clone(),
                message: "DRY RUN: File creation validated. Disk was NOT modified.".to_string(),
                syntax_errors: Vec::new(),
                lines_before,
                lines_after,
                diff: Some(generate_unified_diff(&file_display, &before_str, content)),
            },
            Vec::new(),
        );
    }

    let created_dirs = collect_missing_parent_dirs(path);
    let existing_mode = if existed { read_unix_mode(path) } else { None };
    if let Some(parent) = path.parent() {
        if !parent.exists() {
            if let Err(e) = fs::create_dir_all(parent) {
                return (
                    TxEditResult {
                        committed: false,
                        rolled_back: false,
                        dry_run: false,
                        tx_id: None,
                        file: file_display,
                        message: format!("Failed to create parent directory: {}", e),
                        syntax_errors: Vec::new(),
                        lines_before,
                        lines_after: lines_before,
                        diff: None,
                    },
                    Vec::new(),
                );
            }
        }
    }

    let snapshot = if existed {
        JournalFileSnapshot::present_with_mode(
            path.to_path_buf(),
            before_str.into_bytes(),
            existing_mode,
        )
    } else {
        JournalFileSnapshot::absent_with_dirs(path.to_path_buf(), created_dirs.clone())
    };

    match atomic_write_file(path, content.as_bytes()) {
        Ok(()) => (
            TxEditResult {
                committed: true,
                rolled_back: false,
                dry_run: false,
                tx_id: None,
                file: file_display,
                message: if existed {
                    "Overwrote file atomically (undoable via storm_undo).".to_string()
                } else {
                    "Created file atomically (undoable via storm_undo).".to_string()
                },
                syntax_errors: Vec::new(),
                lines_before,
                lines_after,
                diff: None,
            },
            vec![snapshot],
        ),
        Err(e) => {
            for dir in &created_dirs {
                let _ = fs::remove_dir(dir);
            }
            (
                TxEditResult {
                    committed: false,
                    rolled_back: true,
                    dry_run: false,
                    tx_id: None,
                    file: file_display,
                    message: format!("Atomic file creation failed: {}", e),
                    syntax_errors: Vec::new(),
                    lines_before,
                    lines_after: lines_before,
                    diff: None,
                },
                Vec::new(),
            )
        }
    }
}

pub fn apply_delete_file(path: &Path, dry_run: bool) -> (TxEditResult, Vec<JournalFileSnapshot>) {
    let file_display = path.display().to_string();
    if !path.is_file() {
        return (
            TxEditResult {
                committed: false,
                rolled_back: false,
                dry_run,
                tx_id: None,
                file: file_display,
                message: "Target file does not exist or is not a regular file.".to_string(),
                syntax_errors: Vec::new(),
                lines_before: 0,
                lines_after: 0,
                diff: None,
            },
            Vec::new(),
        );
    }

    let before_mode = read_unix_mode(path);
    let before_bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            return (
                TxEditResult {
                    committed: false,
                    rolled_back: false,
                    dry_run,
                    tx_id: None,
                    file: file_display,
                    message: format!("Failed to snapshot file before deletion: {}", e),
                    syntax_errors: Vec::new(),
                    lines_before: 0,
                    lines_after: 0,
                    diff: None,
                },
                Vec::new(),
            );
        }
    };
    let before_text = String::from_utf8_lossy(&before_bytes);
    let lines_before = before_text.lines().count();

    if dry_run {
        return (
            TxEditResult {
                committed: false,
                rolled_back: false,
                dry_run: true,
                tx_id: None,
                file: file_display.clone(),
                message: "DRY RUN: File deletion validated. Disk was NOT modified.".to_string(),
                syntax_errors: Vec::new(),
                lines_before,
                lines_after: 0,
                diff: Some(generate_unified_diff(&file_display, &before_text, "")),
            },
            Vec::new(),
        );
    }

    match fs::remove_file(path) {
        Ok(()) => (
            TxEditResult {
                committed: true,
                rolled_back: false,
                dry_run: false,
                tx_id: None,
                file: file_display,
                message: "Deleted file atomically (restorable via storm_undo).".to_string(),
                syntax_errors: Vec::new(),
                lines_before,
                lines_after: 0,
                diff: None,
            },
            vec![JournalFileSnapshot::present_with_mode(
                path.to_path_buf(),
                before_bytes,
                before_mode,
            )],
        ),
        Err(e) => (
            TxEditResult {
                committed: false,
                rolled_back: false,
                dry_run: false,
                tx_id: None,
                file: file_display,
                message: format!("Failed to delete file: {}", e),
                syntax_errors: Vec::new(),
                lines_before,
                lines_after: lines_before,
                diff: None,
            },
            Vec::new(),
        ),
    }
}

fn is_cross_device_error(err: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        const EXDEV: i32 = 18;
        err.raw_os_error() == Some(EXDEV)
    }
    #[cfg(windows)]
    {
        const ERROR_NOT_SAME_DEVICE: i32 = 17;
        err.raw_os_error() == Some(ERROR_NOT_SAME_DEVICE)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = err;
        false
    }
}

fn is_same_physical_file(a: &Path, b: &Path) -> bool {
    if let (Ok(ca), Ok(cb)) = (fs::canonicalize(a), fs::canonicalize(b)) {
        if ca == cb {
            return true;
        }
    }
    #[cfg(unix)]
    {
        if let (Ok(ma), Ok(mb)) = (fs::metadata(a), fs::metadata(b)) {
            if ma.dev() == mb.dev() && ma.ino() == mb.ino() {
                return true;
            }
        }
    }
    false
}

pub fn apply_rename_file(
    from: &Path,
    to: &Path,
    overwrite: bool,
    dry_run: bool,
) -> (TxEditResult, Vec<JournalFileSnapshot>) {
    let from_display = from.display().to_string();
    let to_display = to.display().to_string();
    if from == to {
        return (
            TxEditResult {
                committed: false,
                rolled_back: false,
                dry_run,
                tx_id: None,
                file: to_display,
                message: "Source and destination paths are identical.".to_string(),
                syntax_errors: Vec::new(),
                lines_before: 0,
                lines_after: 0,
                diff: None,
            },
            Vec::new(),
        );
    }
    if !from.is_file() {
        return (
            TxEditResult {
                committed: false,
                rolled_back: false,
                dry_run,
                tx_id: None,
                file: from_display,
                message: "Source file does not exist or is not a regular file.".to_string(),
                syntax_errors: Vec::new(),
                lines_before: 0,
                lines_after: 0,
                diff: None,
            },
            Vec::new(),
        );
    }
    let to_existed = to.exists();
    if to_existed && !overwrite {
        return (
            TxEditResult {
                committed: false,
                rolled_back: false,
                dry_run,
                tx_id: None,
                file: to_display,
                message: "Destination file already exists; pass overwrite=true to replace it."
                    .to_string(),
                syntax_errors: Vec::new(),
                lines_before: 0,
                lines_after: 0,
                diff: None,
            },
            Vec::new(),
        );
    }

    let from_mode = read_unix_mode(from);
    let from_bytes = match fs::read(from) {
        Ok(b) => b,
        Err(e) => {
            return (
                TxEditResult {
                    committed: false,
                    rolled_back: false,
                    dry_run,
                    tx_id: None,
                    file: from_display,
                    message: format!("Failed to read source file: {}", e),
                    syntax_errors: Vec::new(),
                    lines_before: 0,
                    lines_after: 0,
                    diff: None,
                },
                Vec::new(),
            );
        }
    };
    let to_before = if to_existed {
        let to_mode = read_unix_mode(to);
        match fs::read(to) {
            Ok(b) => FileState::Present {
                content: b,
                unix_mode: to_mode,
            },
            Err(e) => {
                return (
                    TxEditResult {
                        committed: false,
                        rolled_back: false,
                        dry_run,
                        tx_id: None,
                        file: to_display,
                        message: format!("Failed to snapshot destination file: {}", e),
                        syntax_errors: Vec::new(),
                        lines_before: 0,
                        lines_after: 0,
                        diff: None,
                    },
                    Vec::new(),
                );
            }
        }
    } else {
        FileState::Absent
    };

    let line_count = String::from_utf8_lossy(&from_bytes).lines().count();

    if dry_run {
        return (
            TxEditResult {
                committed: false,
                rolled_back: false,
                dry_run: true,
                tx_id: None,
                file: to_display.clone(),
                message: format!(
                    "DRY RUN: Rename '{}' -> '{}' validated. Disk was NOT modified.",
                    from_display, to_display
                ),
                syntax_errors: Vec::new(),
                lines_before: line_count,
                lines_after: line_count,
                diff: Some(format!("rename from {}\nrename to {}\n", from_display, to_display)),
            },
            Vec::new(),
        );
    }

    let created_dirs = collect_missing_parent_dirs(to);
    if let Some(parent) = to.parent() {
        if !parent.exists() {
            if let Err(e) = fs::create_dir_all(parent) {
                return (
                    TxEditResult {
                        committed: false,
                        rolled_back: false,
                        dry_run: false,
                        tx_id: None,
                        file: to_display,
                        message: format!("Failed to create destination parent directory: {}", e),
                        syntax_errors: Vec::new(),
                        lines_before: line_count,
                        lines_after: line_count,
                        diff: None,
                    },
                    Vec::new(),
                );
            }
        }
    }

    let snapshots = vec![
        JournalFileSnapshot::present_with_mode(from.to_path_buf(), from_bytes.clone(), from_mode),
        JournalFileSnapshot {
            path: to.to_path_buf(),
            before: to_before.clone(),
            created_dirs: created_dirs.clone(),
        },
    ];

    // Prefer native atomic `fs::rename` on the same filesystem (zero dual-file crash window,
    // preserves inode and permissions). Fall back to copy+remove ONLY on EXDEV (cross-device
    // move), and verify source and destination are not the same physical file before removing.
    if let Err(rename_err) = fs::rename(from, to) {
        if !is_cross_device_error(&rename_err) {
            for dir in &created_dirs {
                let _ = fs::remove_dir(dir);
            }
            return (
                TxEditResult {
                    committed: false,
                    rolled_back: true,
                    dry_run: false,
                    tx_id: None,
                    file: to_display.clone(),
                    message: format!(
                        "Failed to rename '{}' to '{}': {}",
                        from_display, to_display, rename_err
                    ),
                    syntax_errors: Vec::new(),
                    lines_before: line_count,
                    lines_after: line_count,
                    diff: None,
                },
                Vec::new(),
            );
        }
        if is_same_physical_file(from, to) {
            for dir in &created_dirs {
                let _ = fs::remove_dir(dir);
            }
            return (
                TxEditResult {
                    committed: false,
                    rolled_back: true,
                    dry_run: false,
                    tx_id: None,
                    file: to_display,
                    message: "Source and destination refer to the same physical file.".to_string(),
                    syntax_errors: Vec::new(),
                    lines_before: line_count,
                    lines_after: line_count,
                    diff: None,
                },
                Vec::new(),
            );
        }

        if let Err(e) = atomic_write_file_with_mode(to, &from_bytes, from_mode) {
            for dir in &created_dirs {
                let _ = fs::remove_dir(dir);
            }
            return (
                TxEditResult {
                    committed: false,
                    rolled_back: true,
                    dry_run: false,
                    tx_id: None,
                    file: to_display,
                    message: format!("Failed to move/write destination file: {}", e),
                    syntax_errors: Vec::new(),
                    lines_before: line_count,
                    lines_after: line_count,
                    diff: None,
                },
                Vec::new(),
            );
        }

        if is_same_physical_file(from, to) {
            return (
                TxEditResult {
                    committed: false,
                    rolled_back: false,
                    dry_run: false,
                    tx_id: None,
                    file: from_display,
                    message: "PARTIAL ROLLBACK FAILURE: Destination resolved to the same physical file as source after cross-device copy; refused to delete source."
                        .to_string(),
                    syntax_errors: Vec::new(),
                    lines_before: line_count,
                    lines_after: line_count,
                    diff: None,
                },
                snapshots,
            );
        }

        if let Err(e) = fs::remove_file(from) {
            let to_snap = JournalFileSnapshot {
                path: to.to_path_buf(),
                before: to_before,
                created_dirs,
            };
            let rb = restore_files(&[to_snap]);
            let fully_rb = rb.is_ok();
            // On partial rollback failure, return full pre-rename snapshots so the caller
            // can record a recoverable `tx_id` in the undo journal.
            let retained_snaps = if fully_rb { Vec::new() } else { snapshots };
            return (
                TxEditResult {
                    committed: false,
                    rolled_back: fully_rb,
                    dry_run: false,
                    tx_id: None,
                    file: from_display,
                    message: match rb {
                        Ok(_) => format!(
                            "ATOMIC ROLLBACK: Failed to remove source after cross-device copy ({}); destination restored.",
                            e
                        ),
                        Err(re) => format!(
                            "PARTIAL ROLLBACK FAILURE: Failed to remove source ({}); destination restore also failed: {}",
                            e, re
                        ),
                    },
                    syntax_errors: Vec::new(),
                    lines_before: line_count,
                    lines_after: line_count,
                    diff: None,
                },
                retained_snaps,
            );
        }
    }

    (
        TxEditResult {
            committed: true,
            rolled_back: false,
            dry_run: false,
            tx_id: None,
            file: to_display.clone(),
            message: format!(
                "Renamed '{}' -> '{}' atomically (undoable via storm_undo).",
                from_display, to_display
            ),
            syntax_errors: Vec::new(),
            lines_before: line_count,
            lines_after: line_count,
            diff: None,
        },
        snapshots,
    )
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
            false,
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

        let bad = apply_symbol_replace(&f, "greet", "pub fn greet( { broken", true, None, None, false);
        assert!(!bad.committed);
        assert!(bad.rolled_back);
        assert_eq!(fs::read_to_string(&f).unwrap(), orig);

        let ok = apply_symbol_replace(
            &f,
            "greet",
            "pub fn greet() -> &'static str { \"hello\" }",
            true,
            None,
            None,
            false,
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
        let tx = journal
            .record(
                "storm_edit_tx",
                vec![JournalFileSnapshot::present(f.clone(), orig.as_bytes())],
            )
            .unwrap();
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
        let tx = journal
            .record(
                "storm_edit_tx",
                vec![JournalFileSnapshot::present(missing, b"fn x() {}\n".to_vec())],
            )
            .unwrap();

        let fail1 = journal.undo(Some(&tx));
        assert!(!fail1.undone);
        assert!(fail1.message.contains("retained"));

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
            JournalFileSnapshot::present(f1.clone(), b"pub fn a() { /* clean */ }\n".to_vec()),
            JournalFileSnapshot::present(missing, b"pub fn b() {}\n".to_vec()),
            JournalFileSnapshot::present(f3.clone(), b"pub fn c() { /* clean */ }\n".to_vec()),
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
        let tx1 = journal.record("storm_edit_tx", Vec::new()).unwrap();
        let tx2 = journal.record("storm_edit_tx", Vec::new()).unwrap();

        assert_eq!(journal.discard(&tx1), Ok(true));
        assert_eq!(journal.discard(&tx1), Ok(false));
        let res = journal.undo(Some(&tx1));
        assert!(!res.undone);
        assert!(res.message.contains("not found"));

        assert_eq!(journal.discard(&tx2), Ok(true));
    }

    #[test]
    fn create_delete_rename_are_fully_undoable_via_file_state_journal() {
        let dir = std::env::temp_dir().join("storm_v070_file_ops_test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let f1 = dir.join("created.rs");
        let f2 = dir.join("renamed.rs");
        let mut journal = EditJournal::new();

        // 1. Create + Undo -> file is removed
        let (cr, cr_snaps) = apply_create_file(&f1, "pub fn created() -> i32 { 1 }\n", false, true, false);
        assert!(cr.committed);
        assert!(f1.exists());
        let tx_create = journal.record("storm_create_file", cr_snaps).unwrap();
        let u1 = journal.undo(Some(&tx_create));
        assert!(u1.undone);
        assert!(!f1.exists(), "undo of create must delete the created file");

        // 2. Re-create, Rename + Undo -> old path restored, new path removed
        let (cr2, _) = apply_create_file(&f1, "pub fn moved() -> i32 { 2 }\n", false, true, false);
        assert!(cr2.committed);
        let (rn, rn_snaps) = apply_rename_file(&f1, &f2, false, false);
        assert!(rn.committed);
        assert!(!f1.exists() && f2.exists());
        let tx_rename = journal.record("storm_rename_file", rn_snaps).unwrap();
        let u2 = journal.undo(Some(&tx_rename));
        assert!(u2.undone);
        assert!(f1.exists() && !f2.exists(), "undo of rename must restore original path");

        // 3. Delete + Undo -> file is restored with exact contents
        let (dl, dl_snaps) = apply_delete_file(&f1, false);
        assert!(dl.committed);
        assert!(!f1.exists());
        let tx_del = journal.record("storm_delete_file", dl_snaps).unwrap();
        let u3 = journal.undo(Some(&tx_del));
        assert!(u3.undone);
        assert_eq!(fs::read_to_string(&f1).unwrap(), "pub fn moved() -> i32 { 2 }\n");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dry_run_previews_unified_diff_without_modifying_disk() {
        let f = std::env::temp_dir().join("storm_v070_dry_run.rs");
        let orig = "pub fn value() -> i32 {\n    10\n}\n";
        fs::write(&f, orig).unwrap();

        let res = apply_transactional_replace(&f, "10", "20", true, true);
        assert!(!res.committed);
        assert!(res.dry_run);
        let diff = res.diff.expect("dry_run must include unified diff");
        assert!(diff.contains("-    10"), "{}", diff);
        assert!(diff.contains("+    20"), "{}", diff);
        assert_eq!(fs::read_to_string(&f).unwrap(), orig);

        let _ = fs::remove_file(&f);
    }

    #[test]
    fn journal_persists_to_disk_and_survives_restart() {
        let dir = std::env::temp_dir().join("storm_v091_wal_persistence");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let wal_path = dir.join("wal.json");
        let target = dir.join("app.rs");
        let orig = "pub fn answer() -> i32 { 42 }\n";
        fs::write(&target, orig).unwrap();

        let tx_id = {
            let mut j1 = EditJournal::with_storage(wal_path.clone());
            let snap = JournalFileSnapshot::present_from_disk(target.clone()).unwrap();
            let id = j1.record("storm_edit_tx", vec![snap]).unwrap();
            fs::write(&target, "pub fn answer() -> i32 { 99 }\n").unwrap();
            id
        }; // j1 dropped -> simulates crash / server restart

        assert!(wal_path.is_file(), "WAL file must be written to disk");
        let mut j2 = EditJournal::with_storage(wal_path.clone());
        let undo = j2.undo(Some(&tx_id));
        assert!(undo.undone, "reloaded journal must undo persisted tx: {}", undo.message);
        assert_eq!(fs::read_to_string(&target).unwrap(), orig);

        // Next transaction sequence must continue after reloaded next_seq (no tx-0001 collision).
        let next_tx = j2.record("storm_edit_tx", Vec::new()).unwrap();
        assert_eq!(next_tx, "tx-0002");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_and_rename_undo_cleans_up_newly_created_parent_directories() {
        let dir = std::env::temp_dir().join("storm_v091_dir_cleanup");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut journal = EditJournal::new();

        // 1. Create file in deep new nested dirs, then undo -> dirs removed
        let deep_file = dir.join("a/b/c/new_mod.rs");
        let (cr, cr_snaps) =
            apply_create_file(&deep_file, "pub fn hi() {}\n", false, true, false);
        assert!(cr.committed);
        assert!(deep_file.is_file());
        let tx_cr = journal.record("storm_create_file", cr_snaps).unwrap();
        let u_cr = journal.undo(Some(&tx_cr));
        assert!(u_cr.undone);
        assert!(!deep_file.exists());
        assert!(!dir.join("a/b/c").exists());
        assert!(!dir.join("a").exists(), "newly created empty parent dirs must be removed on undo");

        // 2. Rename file into new nested dirs, then undo -> file restored & empty dirs removed
        let src_file = dir.join("orig.rs");
        let dst_file = dir.join("moved/sub/dest.rs");
        fs::write(&src_file, "pub fn orig() {}\n").unwrap();
        let (rn, rn_snaps) = apply_rename_file(&src_file, &dst_file, false, false);
        assert!(rn.committed);
        assert!(!src_file.exists() && dst_file.is_file());
        let tx_rn = journal.record("storm_rename_file", rn_snaps).unwrap();
        let u_rn = journal.undo(Some(&tx_rn));
        assert!(u_rn.undone);
        assert!(src_file.is_file());
        assert!(!dst_file.exists());
        assert!(!dir.join("moved").exists(), "newly created empty rename target dirs must be removed on undo");

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn preserves_unix_executable_permissions_across_edit_delete_and_undo() {
        let dir = std::env::temp_dir().join("storm_v091_unix_perms");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("deploy.py");
        let orig = "def run():\n    return 1\n";
        fs::write(&script, orig).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        // Edit preserves 0o755
        let edit_res = apply_transactional_replace(&script, "return 1", "return 2", true, false);
        assert!(edit_res.committed);
        let mode_after_edit = fs::metadata(&script).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode_after_edit, 0o755, "atomic_write_file must preserve +x mode");

        // Delete + undo restores 0o755
        let mut journal = EditJournal::new();
        let (del_res, del_snaps) = apply_delete_file(&script, false);
        assert!(del_res.committed);
        let tx = journal.record("storm_delete_file", del_snaps).unwrap();
        let u = journal.undo(Some(&tx));
        assert!(u.undone);
        let mode_after_undo = fs::metadata(&script).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode_after_undo, 0o755, "storm_undo must restore +x mode");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wal_prepare_fails_closed_when_storage_is_unwritable() {
        let dir = std::env::temp_dir().join("storm_v092_wal_fail_closed");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // Create a regular file where the WAL parent directory would need to be created.
        let blocking_file = dir.join("not_a_dir");
        fs::write(&blocking_file, "blocker").unwrap();
        let impossible_wal = blocking_file.join("wal.json");

        let mut journal = EditJournal::with_storage(impossible_wal);
        let res = journal.prepare(
            "storm_edit_tx",
            vec![JournalFileSnapshot::present(dir.join("a.rs"), b"fn a() {}\n".to_vec())],
        );
        assert!(res.is_err(), "prepare must fail closed when WAL cannot be persisted");
        assert!(
            !journal.undo(None).undone,
            "failed prepare must not leave ghost entries in memory"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_recovery_rolls_back_crashed_prepared_multi_file_batch() {
        let dir = std::env::temp_dir().join("storm_v092_crash_recovery_batch");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let wal_path = dir.join("wal.json");
        let f1 = dir.join("a.rs");
        let f2 = dir.join("b.rs");
        let orig1 = "pub fn a() -> i32 { 1 }\n";
        let orig2 = "pub fn b() -> i32 { 2 }\n";
        fs::write(&f1, orig1).unwrap();
        fs::write(&f2, orig2).unwrap();

        {
            let mut j1 = EditJournal::with_storage(wal_path.clone());
            let s1 = JournalFileSnapshot::present_from_disk(f1.clone()).unwrap();
            let s2 = JournalFileSnapshot::present_from_disk(f2.clone()).unwrap();
            let _tx = j1.prepare("storm_edit_batch", vec![s1, s2]).unwrap();
            // Simulate crash mid-batch: file 1 mutated on disk, file 2 half-written, commit() never called.
            fs::write(&f1, "pub fn a() -> i32 { 999 }\n").unwrap();
            fs::write(&f2, "pub fn b() -> i32 { /* torn */ }\n").unwrap();
        } // j1 dropped -> simulated SIGKILL crash

        let j2 = EditJournal::with_storage(wal_path.clone());
        assert_eq!(j2.last_recovery.recovered_transactions, 1);
        assert_eq!(j2.last_recovery.restored_files, 2);
        assert!(j2.last_recovery.failed_transactions.is_empty());
        assert_eq!(fs::read_to_string(&f1).unwrap(), orig1);
        assert_eq!(fs::read_to_string(&f2).unwrap(), orig2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_recovery_cleans_up_crashed_prepared_create_and_nested_dirs() {
        let dir = std::env::temp_dir().join("storm_v092_crash_recovery_create");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let wal_path = dir.join("wal.json");
        let new_file = dir.join("nested/deep/created.rs");

        {
            let mut j1 = EditJournal::with_storage(wal_path.clone());
            let dirs = collect_missing_parent_dirs(&new_file);
            let snap = JournalFileSnapshot::absent_with_dirs(new_file.clone(), dirs);
            let _tx = j1.prepare("storm_create_file", vec![snap]).unwrap();
            // Simulate crash right after creating dirs and file, before commit().
            fs::create_dir_all(new_file.parent().unwrap()).unwrap();
            fs::write(&new_file, "pub fn partial() {}\n").unwrap();
        }

        let j2 = EditJournal::with_storage(wal_path.clone());
        assert_eq!(j2.last_recovery.recovered_transactions, 1);
        assert!(!new_file.exists());
        assert!(!dir.join("nested").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupted_wal_fails_closed_and_preserves_corrupted_file() {
        let dir = std::env::temp_dir().join("storm_v093_corrupt_wal");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let wal_path = dir.join("wal.json");
        let corrupt_bytes = br#"{ "next_seq": 1, "entries": [ broken json"#;
        fs::write(&wal_path, corrupt_bytes).unwrap();

        let mut journal = EditJournal::with_storage(wal_path.clone());
        assert!(
            journal.corruption_error().is_some(),
            "corrupted WAL must set corruption_error"
        );
        let prep = journal.prepare(
            "storm_edit_tx",
            vec![JournalFileSnapshot::present(dir.join("a.rs"), b"fn a() {}\n".to_vec())],
        );
        assert!(prep.is_err(), "prepare must fail closed on corrupted WAL");
        let undo = journal.undo(None);
        assert!(!undo.undone, "undo must fail closed on corrupted WAL");
        assert_eq!(
            fs::read(&wal_path).unwrap(),
            corrupt_bytes,
            "corrupted WAL file must remain preserved untouched on disk"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_step_undo_survives_restart_in_lifo_order() {
        let dir = std::env::temp_dir().join("storm_v093_multi_restart_undo");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let wal_path = dir.join("wal.json");
        let target = dir.join("lib.rs");
        fs::write(&target, "pub fn v() -> i32 { 1 }\n").unwrap();

        {
            let mut j1 = EditJournal::with_storage(wal_path.clone());
            let s1 = JournalFileSnapshot::present_from_disk(target.clone()).unwrap();
            let tx1 = j1.prepare("storm_edit_tx", vec![s1]).unwrap();
            fs::write(&target, "pub fn v() -> i32 { 2 }\n").unwrap();
            j1.commit(&tx1).unwrap();

            let s2 = JournalFileSnapshot::present_from_disk(target.clone()).unwrap();
            let tx2 = j1.prepare("storm_edit_tx", vec![s2]).unwrap();
            fs::write(&target, "pub fn v() -> i32 { 3 }\n").unwrap();
            j1.commit(&tx2).unwrap();
        } // simulate restart

        let mut j2 = EditJournal::with_storage(wal_path.clone());
        let u2 = j2.undo(None);
        assert!(u2.undone, "{}", u2.message);
        assert_eq!(u2.tx_id, "tx-0002");
        assert_eq!(fs::read_to_string(&target).unwrap(), "pub fn v() -> i32 { 2 }\n");

        let u1 = j2.undo(None);
        assert!(u1.undone, "{}", u1.message);
        assert_eq!(u1.tx_id, "tx-0001");
        assert_eq!(fs::read_to_string(&target).unwrap(), "pub fn v() -> i32 { 1 }\n");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_failure_returns_err_and_keeps_tx_prepared() {
        let dir = std::env::temp_dir().join("storm_v093_commit_fail");
        let _ = fs::remove_dir_all(&dir);
        let wal_dir = dir.join("wal_holder");
        fs::create_dir_all(&wal_dir).unwrap();
        let wal_path = wal_dir.join("wal.json");
        let target = dir.join("a.rs");
        fs::write(&target, "pub fn a() -> i32 { 1 }\n").unwrap();

        let mut journal = EditJournal::with_storage(wal_path);
        let snap = JournalFileSnapshot::present_from_disk(target).unwrap();
        let tx_id = journal.prepare("storm_edit_tx", vec![snap]).unwrap();

        // Replace WAL parent directory with a regular file so commit's persist() fails on all OSes.
        fs::remove_dir_all(&wal_dir).unwrap();
        fs::write(&wal_dir, "blocker").unwrap();

        let err = journal.commit(&tx_id);
        assert!(err.is_err(), "commit must fail when WAL cannot be persisted");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_fails_closed_and_retains_entry_when_wal_persist_fails() {
        let dir = std::env::temp_dir().join("storm_v094_undo_persist_fail");
        let _ = fs::remove_dir_all(&dir);
        let wal_dir = dir.join("wal_holder");
        fs::create_dir_all(&wal_dir).unwrap();
        let wal_path = wal_dir.join("wal.json");
        let target = dir.join("a.rs");
        let orig = "pub fn a() -> i32 { 1 }\n";
        fs::write(&target, orig).unwrap();

        let mut journal = EditJournal::with_storage(wal_path);
        let snap = JournalFileSnapshot::present_from_disk(target.clone()).unwrap();
        let tx_id = journal.prepare("storm_edit_tx", vec![snap]).unwrap();
        fs::write(&target, "pub fn a() -> i32 { 42 }\n").unwrap();
        journal.commit(&tx_id).unwrap();

        // Block WAL directory so persisting undo removal fails.
        fs::remove_dir_all(&wal_dir).unwrap();
        fs::write(&wal_dir, "blocker").unwrap();

        let u = journal.undo(Some(&tx_id));
        assert!(!u.undone, "undo must not report success if WAL persist fails");
        assert_eq!(u.files_restored, 1);
        assert!(u.message.contains("PARTIAL UNDO FAILURE"), "{}", u.message);
        assert_eq!(fs::read_to_string(&target).unwrap(), orig);

        // Restore WAL directory and verify entry was retained and can now complete cleanly.
        fs::remove_file(&wal_dir).unwrap();
        fs::create_dir_all(&wal_dir).unwrap();
        let u2 = journal.undo(Some(&tx_id));
        assert!(u2.undone, "retained entry should undo cleanly once WAL is writable: {}", u2.message);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn discard_fails_closed_and_retains_entry_when_wal_persist_fails() {
        let dir = std::env::temp_dir().join("storm_v094_discard_persist_fail");
        let _ = fs::remove_dir_all(&dir);
        let wal_dir = dir.join("wal_holder");
        fs::create_dir_all(&wal_dir).unwrap();
        let wal_path = wal_dir.join("wal.json");

        let mut journal = EditJournal::with_storage(wal_path);
        let tx_id = journal.prepare("storm_edit_tx", Vec::new()).unwrap();

        fs::remove_dir_all(&wal_dir).unwrap();
        fs::write(&wal_dir, "blocker").unwrap();

        let err = journal.discard(&tx_id);
        assert!(err.is_err(), "discard must return Err when WAL persist fails");

        // Restore WAL dir and verify entry was retained in memory and can now be discarded.
        fs::remove_file(&wal_dir).unwrap();
        fs::create_dir_all(&wal_dir).unwrap();
        assert_eq!(journal.discard(&tx_id), Ok(true));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fault_injection_crash_points_across_wal_lifecycle() {
        let dir = std::env::temp_dir().join("storm_v094_fault_injection_points");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let wal_path = dir.join("wal.json");
        let f1 = dir.join("f1.rs");
        let f2 = dir.join("f2.rs");
        let orig1 = "pub fn one() -> i32 { 1 }\n";
        let orig2 = "pub fn two() -> i32 { 2 }\n";
        fs::write(&f1, orig1).unwrap();
        fs::write(&f2, orig2).unwrap();

        // Point 1: Crash right after prepare() before any workspace file is touched.
        {
            let mut j = EditJournal::with_storage(wal_path.clone());
            let s1 = JournalFileSnapshot::present_from_disk(f1.clone()).unwrap();
            let _tx = j.prepare("storm_edit_tx", vec![s1]).unwrap();
        }
        {
            let j = EditJournal::with_storage(wal_path.clone());
            assert_eq!(j.last_recovery.recovered_transactions, 1);
            assert_eq!(fs::read_to_string(&f1).unwrap(), orig1);
        }

        // Point 2: Crash mid-batch after mutating f1 but before mutating f2.
        {
            let mut j = EditJournal::with_storage(wal_path.clone());
            let s1 = JournalFileSnapshot::present_from_disk(f1.clone()).unwrap();
            let s2 = JournalFileSnapshot::present_from_disk(f2.clone()).unwrap();
            let _tx = j.prepare("storm_edit_batch", vec![s1, s2]).unwrap();
            fs::write(&f1, "pub fn one() -> i32 { 999 }\n").unwrap();
        }
        {
            let j = EditJournal::with_storage(wal_path.clone());
            assert_eq!(j.last_recovery.recovered_transactions, 1);
            assert_eq!(fs::read_to_string(&f1).unwrap(), orig1);
            assert_eq!(fs::read_to_string(&f2).unwrap(), orig2);
        }

        // Point 3: Crash after mutating ALL files in the batch, right before commit().
        {
            let mut j = EditJournal::with_storage(wal_path.clone());
            let s1 = JournalFileSnapshot::present_from_disk(f1.clone()).unwrap();
            let s2 = JournalFileSnapshot::present_from_disk(f2.clone()).unwrap();
            let _tx = j.prepare("storm_edit_batch", vec![s1, s2]).unwrap();
            fs::write(&f1, "pub fn one() -> i32 { 111 }\n").unwrap();
            fs::write(&f2, "pub fn two() -> i32 { 222 }\n").unwrap();
        }
        {
            let j = EditJournal::with_storage(wal_path.clone());
            assert_eq!(j.last_recovery.recovered_transactions, 1);
            assert_eq!(j.last_recovery.restored_files, 2);
            assert_eq!(fs::read_to_string(&f1).unwrap(), orig1);
            assert_eq!(fs::read_to_string(&f2).unwrap(), orig2);
        }

        // Point 4: Crash during recovery when one target parent directory is missing ->
        // transitions to RollbackRequired and retains the transaction for retry.
        let nested_dir = dir.join("vanishing");
        fs::create_dir_all(&nested_dir).unwrap();
        let f3 = nested_dir.join("f3.rs");
        fs::write(&f3, "pub fn three() -> i32 { 3 }\n").unwrap();
        {
            let mut j = EditJournal::with_storage(wal_path.clone());
            let s3 = JournalFileSnapshot::present_from_disk(f3.clone()).unwrap();
            let _tx = j.prepare("storm_edit_tx", vec![s3]).unwrap();
            fs::remove_dir_all(&nested_dir).unwrap();
        }
        {
            let j = EditJournal::with_storage(wal_path.clone());
            assert_eq!(j.last_recovery.recovered_transactions, 0);
            assert_eq!(j.last_recovery.failed_transactions.len(), 1);
        }
        // Once directory exists again, next startup recovers the RollbackRequired tx cleanly.
        fs::create_dir_all(&nested_dir).unwrap();
        {
            let j = EditJournal::with_storage(wal_path.clone());
            assert_eq!(j.last_recovery.recovered_transactions, 1);
            assert!(j.last_recovery.failed_transactions.is_empty());
            assert_eq!(fs::read_to_string(&f3).unwrap(), "pub fn three() -> i32 { 3 }\n");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovery_persist_failure_locks_journal_fail_closed() {
        let dir = std::env::temp_dir().join("storm_v095_recovery_persist_fail");
        let _ = fs::remove_dir_all(&dir);
        let wal_dir = dir.join("wal_holder");
        fs::create_dir_all(&wal_dir).unwrap();
        let wal_path = wal_dir.join("wal.json");
        let target = dir.join("a.rs");
        let orig = "pub fn a() -> i32 { 1 }\n";
        fs::write(&target, orig).unwrap();

        let mut journal = EditJournal::with_storage(wal_path);
        let snap = JournalFileSnapshot::present_from_disk(target.clone()).unwrap();
        let _tx = journal.prepare("storm_edit_tx", vec![snap]).unwrap();
        fs::write(&target, "pub fn a() -> i32 { 999 }\n").unwrap();

        // Block WAL storage so persisting post-recovery cleanup fails.
        fs::remove_dir_all(&wal_dir).unwrap();
        fs::write(&wal_dir, "blocker").unwrap();

        let err = journal
            .recover_incomplete()
            .expect_err("recovery must fail closed when WAL persist fails");
        assert!(err.contains("WAL RECOVERY PERSIST FAILED"), "{}", err);
        assert!(
            journal.corruption_error().is_some(),
            "journal must enter fail-closed locked state after recovery persist failure"
        );
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            orig,
            "target file must still have been restored during recovery"
        );
        let write_attempt = journal.prepare("storm_edit_tx", Vec::new());
        assert!(
            write_attempt.is_err(),
            "new writes must be refused after WAL RECOVERY PERSIST FAILED"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_recovery_locks_writes_across_restarts_until_resolved() {
        let dir = std::env::temp_dir().join("storm_v097_recovery_lock_cycle");
        let _ = fs::remove_dir_all(&dir);
        let nested = dir.join("sub");
        fs::create_dir_all(&nested).unwrap();
        let wal_path = dir.join("wal.json");
        let target = nested.join("app.rs");
        let orig = "pub fn a() -> i32 { 1 }\n";
        fs::write(&target, orig).unwrap();

        // Prepare a transaction, then delete the parent dir to force recovery failure.
        {
            let mut j = EditJournal::with_storage(wal_path.clone());
            let snap = JournalFileSnapshot::present_from_disk(target.clone()).unwrap();
            let _tx = j.prepare("storm_edit_tx", vec![snap]).unwrap();
            fs::remove_dir_all(&nested).unwrap();
        }

        // Restart #1: recovery fails -> JournalHealth::RecoveryRequired locks all writes & normal undo.
        {
            let mut j = EditJournal::with_storage(wal_path.clone());
            assert!(matches!(j.health(), JournalHealth::RecoveryRequired { .. }));
            assert!(!j.is_write_allowed());
            assert!(j.prepare("storm_edit_tx", Vec::new()).is_err());
            assert!(j.record("storm_edit_tx", Vec::new()).is_err());
            assert!(!j.undo(None).undone);
        }

        // Restart #2 (fault still present): lock MUST persist across restarts.
        {
            let mut j = EditJournal::with_storage(wal_path.clone());
            assert!(matches!(j.health(), JournalHealth::RecoveryRequired { .. }));
            assert!(!j.is_write_allowed());
            assert!(j.prepare("storm_edit_tx", Vec::new()).is_err());
        }

        // Fix the underlying fault, then Restart #3: recovery succeeds and unlocks to Healthy!
        fs::create_dir_all(&nested).unwrap();
        {
            let mut j = EditJournal::with_storage(wal_path.clone());
            assert_eq!(j.last_recovery.recovered_transactions, 1);
            assert!(j.last_recovery.failed_transactions.is_empty());
            assert_eq!(j.health(), &JournalHealth::Healthy);
            assert!(j.is_write_allowed());
            assert_eq!(fs::read_to_string(&target).unwrap(), orig);
            let tx_ok = j.prepare("storm_edit_tx", Vec::new()).unwrap();
            j.commit(&tx_ok).unwrap();
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn record_fails_closed_when_wal_unwritable_and_restores_memory() {
        let dir = std::env::temp_dir().join("storm_v097_record_fail_closed");
        let _ = fs::remove_dir_all(&dir);
        let wal_dir = dir.join("wal_holder");
        fs::create_dir_all(&wal_dir).unwrap();
        let wal_path = wal_dir.join("wal.json");

        let mut j = EditJournal::with_storage(wal_path);
        fs::remove_dir_all(&wal_dir).unwrap();
        fs::write(&wal_dir, "not a dir").unwrap();

        let err = j
            .record("storm_edit_tx", Vec::new())
            .expect_err("record must fail closed when WAL persist fails");
        assert!(err.contains("WAL RECORD FAILED"), "{}", err);
        assert!(!j.undo(None).undone);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wal_03_with_storage_treats_non_notfound_read_error_as_storage_failure() {
        let dir = std::env::temp_dir().join("storm_v098_wal03_storage_failure");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Passing a directory path causes fs::read to fail with IsADirectory / PermissionDenied,
        // NOT ErrorKind::NotFound, so the journal must enter StorageFailure fail-closed mode.
        let j = EditJournal::with_storage(dir.clone());
        assert!(
            matches!(j.health(), JournalHealth::StorageFailure { .. }),
            "expected StorageFailure, got {:?}",
            j.health()
        );
        assert!(!j.is_write_allowed());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wal_01_commit_persist_failure_and_partial_undo_restore_lock_health() {
        let dir = std::env::temp_dir().join("storm_v098_wal01_health_transitions");
        let _ = fs::remove_dir_all(&dir);
        let wal_dir = dir.join("wal_holder");
        let sub_dir = dir.join("sub");
        fs::create_dir_all(&wal_dir).unwrap();
        fs::create_dir_all(&sub_dir).unwrap();
        let wal_path = wal_dir.join("wal.json");
        let target = sub_dir.join("a.rs");
        fs::write(&target, "pub fn a() -> i32 { 1 }\n").unwrap();

        let mut j = EditJournal::with_storage(wal_path);
        let snap = JournalFileSnapshot::present_from_disk(target.clone()).unwrap();
        let tx1 = j.prepare("storm_edit_tx", vec![snap]).unwrap();

        // Block WAL so commit() fails persist -> health must no longer be Healthy.
        fs::remove_dir_all(&wal_dir).unwrap();
        fs::write(&wal_dir, "blocker").unwrap();
        assert!(j.commit(&tx1).is_err());
        assert!(
            matches!(
                j.health(),
                JournalHealth::RecoveryRequired { .. } | JournalHealth::StorageFailure { .. }
            ),
            "commit persist failure must lock health: {:?}",
            j.health()
        );
        assert!(!j.is_write_allowed());

        // Restore WAL dir, undo tx1 to return to Healthy, then test partial restore failure in undo().
        fs::remove_file(&wal_dir).unwrap();
        fs::create_dir_all(&wal_dir).unwrap();
        assert!(j.undo(Some(&tx1)).undone);
        assert_eq!(j.health(), &JournalHealth::Healthy);

        let snap2 = JournalFileSnapshot::present_from_disk(target.clone()).unwrap();
        let tx2 = j.prepare("storm_edit_tx", vec![snap2]).unwrap();
        j.commit(&tx2).unwrap();
        fs::remove_dir_all(&sub_dir).unwrap();

        let u_fail = j.undo(Some(&tx2));
        assert!(!u_fail.undone);
        assert!(
            matches!(j.health(), JournalHealth::RecoveryRequired { .. }),
            "partial restore failure in undo must lock health to RecoveryRequired: {:?}",
            j.health()
        );
        assert!(!j.is_write_allowed());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rb_02_batch_rejects_duplicate_paths_and_empty_old_text() {
        let dir = std::env::temp_dir().join("storm_v098_rb02_batch_guards");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.rs");
        fs::write(&f, "pub fn a() -> i32 { 1 }\n").unwrap();

        let dup = apply_transactional_batch(
            &[
                BatchEditItem {
                    path: f.clone(),
                    old_text: "1".to_string(),
                    new_text: "2".to_string(),
                },
                BatchEditItem {
                    path: f.clone(),
                    old_text: "1".to_string(),
                    new_text: "3".to_string(),
                },
            ],
            true,
            false,
        );
        assert!(!dup.committed);
        assert!(dup.results[1].message.contains("Duplicate target file path"));

        let empty_file = dir.join("empty.rs");
        fs::write(&empty_file, "").unwrap();
        let empty_old = apply_transactional_batch(
            &[BatchEditItem {
                path: empty_file.clone(),
                old_text: String::new(),
                new_text: "pub fn x() {}\n".to_string(),
            }],
            false,
            false,
        );
        assert!(!empty_old.committed);
        assert!(empty_old.results[0].message.contains("must not be empty"));
        assert_eq!(fs::read_to_string(&empty_file).unwrap(), "");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wal_01_mark_rollback_required_persist_failure_is_recoverable_and_discard_committed_sets_storage_failure() {
        let dir = std::env::temp_dir().join("storm_v098_wal01_no_deadlock");
        let _ = fs::remove_dir_all(&dir);
        let wal_dir = dir.join("wal_holder");
        fs::create_dir_all(&wal_dir).unwrap();
        let wal_path = wal_dir.join("wal.json");
        let target = dir.join("a.rs");
        let orig = "pub fn a() -> i32 { 1 }\n";
        fs::write(&target, orig).unwrap();

        let mut j = EditJournal::with_storage(wal_path);
        let snap = JournalFileSnapshot::present_from_disk(target.clone()).unwrap();
        let tx1 = j.prepare("storm_edit_tx", vec![snap]).unwrap();
        fs::write(&target, "pub fn a() -> i32 { 2 }\n").unwrap();
        j.commit(&tx1).unwrap();

        // Block WAL so mark_rollback_required() fails to persist.
        fs::remove_dir_all(&wal_dir).unwrap();
        fs::write(&wal_dir, "blocker").unwrap();
        assert!(j.mark_rollback_required(&tx1).is_err());
        assert!(
            matches!(j.health(), JournalHealth::RecoveryRequired { .. }),
            "mark_rollback_required persist failure must lock health to RecoveryRequired: {:?}",
            j.health()
        );
        assert!(!j.is_write_allowed());

        // Restore WAL dir: tx1 must remain RollbackRequired in memory so targeted undo recovers cleanly.
        fs::remove_file(&wal_dir).unwrap();
        fs::create_dir_all(&wal_dir).unwrap();
        let u = j.undo(Some(&tx1));
        assert!(
            u.undone,
            "journal must recover cleanly without deadlocking after mark_rollback_required persist failure: {}",
            u.message
        );
        assert_eq!(j.health(), &JournalHealth::Healthy);
        assert_eq!(fs::read_to_string(&target).unwrap(), orig);

        // Verify discard() persist failure on a Committed transaction transitions to StorageFailure
        // rather than a deadlocked RecoveryRequired state.
        let snap2 = JournalFileSnapshot::present_from_disk(target.clone()).unwrap();
        let tx2 = j.prepare("storm_edit_tx", vec![snap2]).unwrap();
        j.commit(&tx2).unwrap();

        fs::remove_dir_all(&wal_dir).unwrap();
        fs::write(&wal_dir, "blocker").unwrap();
        assert!(j.discard(&tx2).is_err());
        assert!(
            matches!(j.health(), JournalHealth::StorageFailure { .. }),
            "discard persist failure on Committed tx must set StorageFailure: {:?}",
            j.health()
        );
        assert!(!j.is_write_allowed());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fs_01_atomic_write_handles_bare_relative_filename() {
        assert_eq!(Path::new("bare.txt").parent(), Some(Path::new("")));
        assert_eq!(resolve_parent_dir(Path::new("bare.txt")), Path::new("."));
        assert_eq!(resolve_parent_dir(Path::new("a/b.txt")), Path::new("a"));
        assert_eq!(resolve_parent_dir(Path::new("")), Path::new("."));

        let dir = std::env::temp_dir().join("storm_v098_fs01_bare_rel");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("bare.txt");
        atomic_write_file_with_mode(&target, b"hello", None).unwrap();
        atomic_write_file_with_mode(&target, b"world", None).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "world");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ambiguous_edit_reports_matching_line_numbers() {
        let dir = std::env::temp_dir().join("storm_ambiguous_lines_test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("sample.txt");
        fs::write(&target, "alpha\nbeta\ntarget_token\ngamma\ntarget_token\n").unwrap();

        let res = apply_transactional_replace(&target, "target_token", "new", false, false);
        assert!(!res.committed);
        assert!(res.rolled_back);
        assert!(
            res.message.contains("lines [3, 5]"),
            "expected matching line numbers in error message, got: {}",
            res.message
        );

        let res_opt = apply_transactional_replace_with_options(
            &target,
            "target_token",
            "new",
            false,
            Some(1),
            false,
            false,
        );
        assert!(!res_opt.committed);
        assert!(
            res_opt.message.contains("lines [3, 5]"),
            "expected matching line numbers in replace_with_options error, got: {}",
            res_opt.message
        );

        assert_eq!(
            ambiguous_match_lines_summary("x\nx\nx\nx\n", "x", 2),
            "[1, 2, ... (2 more)]"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
