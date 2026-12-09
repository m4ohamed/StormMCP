# Changelog

All notable changes to **StormMCP** are documented in this file.

## [1.0.0] - 2026-12-09

### Security
- **VCS metadata confinement:** All workspace file tools now reject `.git`, `.hg`, `.svn`, and `.jj` paths, including symlink aliases into those directories, while retaining access to ordinary files such as `.gitignore`.
- **Cloud Git credential isolation:** GitHub Installation Tokens are passed to Git through process-scoped HTTP extra-header configuration; clone and push URLs remain credential-free, preventing token persistence in `.git/config` and command arguments.
- **OAuth hardening:** Added exact HTTPS redirect URI allowlisting, browser-bound one-time OAuth state, 60-second single-use authorization codes, PKCE S256 verification, one-hour access tokens with rotating 30-day refresh tokens, no-store token responses, and configurable restrictive CORS origins. `SESSION_SECRET` now requires at least 32 bytes.
- **Cloud CI coverage:** Added independent `storm-cloud` test, Clippy, and release-build checks; publishing the release is gated on both local and cloud jobs.

### Added
- **Incremental atomic batch repair (storm_edit_batch):** Added process-local preview / repair / commit plan flow. A rejected operation can be corrected by zero-based operationId without resending the full edit array; optional oldText and filePath corrections are supported. The complete plan is revalidated before the existing WAL-backed all-or-nothing commit. Preview/repair diagnostics are compact by default; full diffs are opt-in via includeDiff.
- **Stale-plan protection and bounds:** Plans expire after 10 minutes, are capped by count, operation count, and serialized size, and are invalidated when target file fingerprints change or the workspace is switched. Added end-to-end repair/commit coverage and a stale-file fingerprint regression test.
- **Explicit seeds under ignored directories (storm_pack_context):** Explicitly requested seed files inside ignored or build directories are now admitted instead of silently dropped, and every omitted seed is reported with a reason in a new `omittedSeeds` array. The search index now resyncs after writes.


## [0.9.9] - 2026-12-04

### Fixed
- **Unity ShaderLab (`.shader`) false-positive syntax warnings**: Pure ShaderLab `.shader` files without embedded `HLSLPROGRAM`/`CGPROGRAM` blocks no longer fall through to raw `tree-sitter-hlsl` parsing, and block markers with trailing comments (e.g. `CGPROGRAM // pass`) are now matched cleanly.
- **Unexpanded `${workspaceFolder}` startup placeholder**: `storm-mcp` now ignores unexpanded `${...}` CLI placeholders or nonexistent startup paths and falls back cleanly to the current working directory.

### Improved
- **WAL observability in `storm_set_workspace`**: Returns `walHealth` (`healthy` / `recovery_required` / `storage_failure` / `corrupted`), `walLocked`, and `walError` when switching workspaces, backed by a regression test verifying all 6 write tools fail closed when the WAL is locked.
- **Unity `.csproj` diagnostic hint**: `storm_run_check` (`dotnet_build`) and `verify: "check"` now detect Unity projects (`Assets/` + `ProjectSettings/`) missing generated `.csproj`/`.sln` files and return an actionable hint explaining how to regenerate project files in Unity Editor.

## [0.9.8] - 2026-12-02
- **Workspace File Discovery (`storm_list_files` — 22nd MCP Tool):** Added `.gitignore`-aware, workspace-confined file listing with `dir`, `extensions`, `maxDepth`, `maxEntries`, and `includeHidden` filters sorted deterministically—enabling agents to discover non-AST files such as `supabase/migrations/*.sql`, `.plist`, `.xml`, `.json`, and `.yaml` without leaving StormMCP.
- **Read-Only Git Status (`storm_git_status` — 23rd MCP Tool):** Added a safe, read-only `git status --porcelain` tool returning categorized `staged`, `modified`, `untracked`, `deleted`, and `renamed` paths with optional `pathPrefix` scoping so agents can verify edit boundaries cleanly.
- **Structured Config Syntax Validation (`storm_verify_syntax`):** Extended `storm_verify_syntax` beyond the 11 Tree-Sitter languages to validate **JSON / `.arb`** files via `serde_json` and **XML / `.plist` / `.csproj` / `.svg` / `.xaml` / `.entitlements`** files (including `<plist>` root checks for `Info.plist`) with exact line/column diagnostics.

## [0.9.7] - 2026-11-30
- **Unified `JournalHealth` State Machine & Write Gate (`storm-editor`, `storm-server`):** Added `JournalHealth::{Healthy, RecoveryRequired, StorageFailure, Corrupted}` with `health()`, `is_write_allowed()`, and `ensure_write_allowed()` enforced directly inside `EditJournal`. Any unresolved `RollbackRequired` transaction left after `recover_incomplete()` now locks the workspace in `JournalHealth::RecoveryRequired` across restarts, blocking new `prepare()`, `record()`, and normal `undo(None)` calls until recovery succeeds and transitions health back to `Healthy`.
- **Zero-Silent-Failure `record()` & Explicit `flush()` (`storm-editor`, `storm-server`):** Upgraded `EditJournal::record()` to return `Result<String, String>` (enforcing `ensure_write_allowed()` and rolling back in-memory state if `persist()` fails) and added an explicit `f.flush()?` before `f.sync_all()?` in `atomic_write_file_with_mode()`.
- **Full Lock/Restart/Recovery Tests (`storm-editor`):** Added unit tests verifying that `RecoveryRequired` persists across multiple restarts while a fault remains, refuses writes and normal undo, automatically unlocks to `Healthy` once the fault is resolved, and that `record()` fails closed when WAL storage is unwritable.

## [0.9.6] - 2026-11-30
- **Flutter Semantic Gate Preset (`flutter_analyze` — `storm-server`):** Added the `flutter_analyze` preset (`flutter analyze --no-fatal-infos --no-fatal-warnings`) to `preset_command()` and all MCP tool schemas (`protocol.rs`), and upgraded `detect_check_preset()` to automatically select `flutter_analyze` when `pubspec.yaml` declares `sdk: flutter` (falling back to `dart_analyze` for pure Dart packages). Covered by a new unit test.

## [0.9.5] - 2026-11-30
- **Fail-Closed Startup WAL Recovery (`storm-editor`, `storm-server`):** Upgraded `EditJournal::recover_incomplete()` to return `Result<RecoveryReport, String>`. If persisting the updated WAL fails after restoring files, `EditJournal` restores its in-memory entries for retry and locks the workspace fail-closed (`WAL RECOVERY PERSIST FAILED`), refusing all subsequent writes until WAL storage is writable. `storm-server` now checks `journal.corruption_error()` at startup instead of reporting normal write-ready status.
- **Consistent `mark_rollback_required()` & Complete 4-Point Fault Injection (`storm-editor`):** Hardened `mark_rollback_required()` to restore previous status if `persist()` fails, added the 4th explicit crash point (post-batch mutation before `commit()`) directly inside `fault_injection_crash_points_across_wal_lifecycle`, and added `recovery_persist_failure_locks_journal_fail_closed`.
- **Durability Documentation (`README.md`):** Explicitly documented multi-file rollback semantics (best-effort full restoration with partial-failure `tx_id` retention vs hardware multi-file atomicity).

## [0.9.4] - 2026-11-29
- **Zero Silent WAL Failures in `undo()` and `discard()` (`storm-editor`, `storm-server`):** Upgraded `EditJournal::discard()` to return `Result<bool, String>` (restoring in-memory state if `persist()` fails) and hardened `EditJournal::undo()` so if restoring files succeeds but persisting WAL removal fails, the entry is retained in memory and `undo()` returns `undone: false` with an explicit `PARTIAL UNDO FAILURE` diagnostic instead of falsely reporting success. Updated `finalize_edit_tx` to surface WAL cleanup failures and retain `tx_id` rather than claiming a clean rollback.
- **Explicit Unix Directory `fsync` Error Handling (`storm-editor`):** Replaced silent `let _ = dir.sync_all()` with `sync_parent_dir()`, propagating real I/O errors while gracefully tolerating `InvalidInput`/`Unsupported`/`PermissionDenied` on filesystems that do not support directory `fsync`.
- **Multi-Point Crash Fault-Injection Tests & Durability Docs (`storm-editor`, `storm-server`, `README.md`):** Added unit tests covering `undo()`/`discard()` WAL persist failures and 4 distinct crash points across the WAL lifecycle (post-prepare before mutation, mid-batch after file 1, post-batch before commit, and partial recovery failure transitioning to `RollbackRequired`), plus a dedicated **Durability Guarantees & Limits** section in `README.md`.

## [0.9.3] - 2026-11-29
- **Fail-Closed WAL `commit()` (`storm-editor`, `storm-server`):** Hardened `finalize_edit_tx` so if persisting `TxStatus::Committed` to disk fails, StormMCP immediately rolls back all modified workspace files via `restore_files()` and returns an explicit error (never reporting success while leaving a `Prepared` entry that a future restart would revert). `EditJournal::commit()` also rolls back in-memory state if `persist()` fails.
- **Corrupted WAL Protection (`storm-editor`):** `EditJournal::with_storage()` no longer silently resets a corrupted or unreadable WAL file to empty. Instead, it records `corrupted_error`, preserves the corrupted WAL file untouched on disk, and fails closed on all write and undo operations until inspected or cleared.
- **Unix Directory `fsync` & Real-Process Crash-Recovery E2E Tests (`storm-editor`, `storm-server`):** Added parent-directory `fsync` after `fs::rename` on Unix for power-loss durability, unit tests for corrupt-WAL preservation, `commit()` failure rollback, and multi-step post-restart LIFO undo, plus a real-subprocess E2E test in `mcp_integration.rs` verifying hard-kill multi-restart undo, real-binary startup recovery of `Prepared` WAL entries, and corrupt-WAL write refusal.

## [0.9.2] - 2026-11-29
- **True Write-Ahead Crash-Recovery WAL (`storm-editor`, `storm-server`):** Upgraded `EditJournal` from post-commit persistence to a strict write-ahead state machine (`TxStatus::Prepared`, `TxStatus::Committed`, `TxStatus::RollbackRequired`) with fallible `persist() -> Result<(), String>`. All 6 write tools (`storm_edit_tx`, `storm_edit_symbol`, `storm_edit_batch`, `storm_create_file`, `storm_delete_file`, `storm_rename_file`) now call `journal.prepare()` and durably flush pre-edit snapshots **before** touching any workspace file, aborting fail-closed if the WAL write fails.
- **Automatic Startup Crash Recovery (`EditJournal::recover_incomplete`):** Opening a workspace journal via `EditJournal::with_storage` / `EditJournal::for_workspace` now automatically detects any `Prepared` or `RollbackRequired` transactions left behind by a mid-transaction crash, restores all pre-edit file states (including Unix permissions and cleanup of newly created empty directories), and reports recovery counts.
- **Crash- & Fault-Injection Tests:** Added unit tests proving fail-closed WAL prepare on unwritable storage, automatic startup recovery of a crashed multi-file `Prepared` batch, and automatic cleanup of a crashed `Prepared` nested-directory file creation.

## [0.9.1] - 2026-11-29
- **Persistent Disk-Backed `EditJournal` WAL (`storm-editor`, `storm-server`):** Upgraded `EditJournal` to persist transactions atomically to a per-workspace JSON WAL (`EditJournal::with_storage` / `EditJournal::for_workspace`, stored outside the repo under `temp_dir/storm-mcp-journals/` so `git status` stays clean) and reload automatically on restart without losing `storm_undo` history or colliding `tx_id`s.
- **True Atomic `fs::rename` & Partial-Rollback Snapshot Retention (`storm-editor`, `storm-server`):** Upgraded `apply_rename_file` to use native OS `fs::rename` first (atomic on the same filesystem, zero dual-file crash window) with a cross-device fallback that returns full pre-edit `snapshots` on partial rollback failure so `finalize_edit_tx` retains a recoverable `tx_id` for `storm_undo`.
- **Unix Permission Preservation & Created-Directory Cleanup (`storm-editor`, `storm-server`):** Extended `FileState::Present` and `atomic_write_file` to capture and restore Unix file permissions (`mode`, preserving `+x` on executable scripts across edits, deletes, and `storm_undo`), and tracked newly created parent directories (`created_dirs`) in `JournalFileSnapshot` so undoing `storm_create_file` or `storm_rename_file` removes empty newly created directories cleanly.

## [0.9.0] - 2026-11-29
- **Parallel AST Indexing & Graph Construction (`rayon` — `storm-server`):** Upgraded `WorkspaceIndex::sync_incremental()` and `build_dependency_graph()` to parse changed files and compute cross-file dependency edges in parallel across CPU cores via `rayon` (`1.10`, MSRV `1.80`), with deterministic error sorting and zero-lock merging.
- **Generation-Cached Dependency Graph (`storm-server`):** Added `WorkspaceIndex::dependency_graph()` with automatic invalidation on file additions, modifications, or removals (`indexGeneration`, `lastIndexMs`, `lastParsedFiles`, `graphCached`, `graphCacheHits` exposed in `storm_workspace_map`), eliminating redundant graph rebuilds across repeated `storm_pack_context`, `storm_git_context_pack`, `storm_spectral_audit`, and `storm_katz_risk` calls.
- **Parallel Deterministic Code Search (`storm_search_code`):** Accelerated regex and literal searches across workspaces with 64+ files using Rayon parallel scanning while preserving deterministic path-ranked output and strict `budgetTokens`/`maxResults` caps.
- **Multi-Ecosystem Large-Workspace Benchmark Suite (`scripts/bench_real_repos.py`):** Added a reproducible JSON-RPC stdio benchmark runner targeting Rust, Flutter/Dart, TypeScript, and C#/Unity repositories (supporting both real local checkouts via `--repos name=path` and realistic 500–5,000-file generated suites).

## [0.8.0] - 2026-11-28
- **Expanded Language Support (11 Languages Total — `storm-ast`, `storm-server`):** Added native Tree-Sitter AST parsing for **Kotlin** (`.kt`, `.kts` via `tree-sitter-kotlin-ng`), **Java** (`.java` via `tree-sitter-java`), **Go** (`.go` via `tree-sitter-go` with receiver-qualified method paths like `Server.Start`), and **HLSL / Unity Shaders** (`.hlsl`, `.hlsli`, `.cginc`, `.shader`, `.compute`, `.usf`, `.ush` via `tree-sitter-hlsl`, including embedded `HLSLPROGRAM`/`CGPROGRAM` block extraction with exact line and byte offsets for Unity ShaderLab `.shader` files).
- **Project Manifest Intelligence (`storm_project_info` — 21 MCP Tools):** Added zero-dependency parsers for `Cargo.toml` (workspace members, crate versions, MSRV/edition, local/external deps), `.csproj` (AssemblyName, TargetFramework, PackageReference, ProjectReference, Reference), and `pubspec.yaml` (Dart/Flutter SDK constraints, dependencies, dev_dependencies, local path deps). Exposed full manifest data via `storm_project_info` and compact project summaries inside `storm_workspace_map`.
- **Cross-Language Graph & Semantic Gate Upgrades:** Extended same-package/namespace type-reference graph edges to Java and Kotlin alongside C#/Unity, ignored `.gradle` and `vendor` directories by default, and added `go_vet`, `go_test`, `mvn_compile`, and `gradle_compile` presets with automatic `go.mod`/`pom.xml`/`build.gradle(.kts)` detection for `verify: "check"` and `storm_run_check`.

## [0.7.0] - 2026-11-28
- **`FileState` Undo Journal (`storm-editor`):** Upgraded `JournalFileSnapshot` from string-only content to `FileState::Absent | FileState::Present { content }` so `storm_undo` and semantic rollbacks reverse edits, creations, deletions, and renames uniformly.
- **Transactional File Operations (`storm_create_file`, `storm_delete_file`, `storm_rename_file` — 20 MCP Tools):** Added atomic, workspace-confined file creation (supporting new nested directories), deletion, and renaming with optional `verify: "check"` compiler rollback gates and full `storm_undo` support.
- **Qualified Symbol Paths & Overload Disambiguation (`storm-ast`, `storm-server`):** Added `AstSymbol.qualified_name` (`PlayerController.Update`, `MyNamespace.PlayerController.Update`, `MyStruct::run`) and `find_symbol_resolved` with optional `symbolKind` and `lineHint` parameters on `storm_edit_symbol`.
- **`dryRun` Unified Diff Preview Across All Write Tools:** Added `dryRun: true` support to `storm_edit_tx`, `storm_edit_symbol`, `storm_edit_batch`, `storm_create_file`, `storm_delete_file`, and `storm_rename_file` to validate and return compact unified diffs without touching disk or recording journal entries.

## [0.6.0] - 2026-11-28
- **Reliability Gate (`storm-editor`, `storm-server`):** Eliminated all silent rollback failures in `restore_files`, `apply_transactional_batch`, and `finalize_edit_tx`; recorded transactions in `EditJournal` **before** running `verify: "check"` (discarding only on 100% rollback, retaining `tx_id` for `storm_undo` on partial failure); upgraded `runner.rs` to terminate the entire child process tree on timeout (`process_group(0)` + `kill -9 -pid` on Unix, `taskkill /T /F` on Windows); added 4 fault-injection tests.
- **Release Integrity (`npm`):** Pinned `npm/bin/storm-mcp.js` downloads to `releases/download/v${VERSION}` instead of floating `latest` and enforced `SHA-256` verification against `SHA256SUMS.txt`.
- **Smart Code Search (`storm_search_code`, 17th MCP Tool):** Added linear-time ReDoS-safe Rust `regex` + literal search over `.gitignore`-filtered workspace files (zero shell execution) with `extensions`, `include`, `exclude`, `excludeTests`, `contextLines`, `maxResults`, and strict `budgetTokens` caps.
- **`.gitignore`-Aware Indexing (`storm-server`):** Upgraded workspace traversal to `ignore::WalkBuilder` so `.gitignore` and `.ignore` rules are respected automatically during indexing and search.
- **Multiline Structural AST Signatures (`storm-ast`):** Upgraded `AstSymbol.signature` to extract complete multiline declaration headers (generics, `where` clauses, parameters, return types, base classes/interfaces) up to the body without leaking implementation code.
- **Test Filtering (`excludeTests`):** Added `excludeTests` option to `storm_pack_context`, `storm_git_context_pack`, and `storm_search_code` to keep test files out of neighbour slices while preserving explicitly requested seeds.

## [0.5.0] - 2026-11-28
- **Unity / C# Type-Reference Graph Edges (`storm-server`):** Added lightweight type-reference edge extraction for C#/Unity scripts sharing the same or global namespace without explicit `using` directives, matching declared `class`/`interface`/`struct`/`enum`/`record` identifiers while skipping comments and string/char literals (covered by a new unit test).
- **1-Hop Git Context Packing (`storm-server`):** Upgraded `storm_git_context_pack` from PPR multi-seed to `pack_context_hop1` with fair-share seed budgeting and optional `hopCap` (default `3`) and `seedFull` (`"first"` default or `"all"`) parameters.
- **Unified Transactional Edit Gate (`storm-server`):** Consolidated `verify: "check"`, semantic rollback, `EditJournal` recording, and incremental re-indexing across `storm_edit_tx`, `storm_edit_symbol`, and `storm_edit_batch` into a single `CommitOutcome` + `finalize_edit_tx` pipeline.
- **Modularized `storm-spectral` Crate:** Split the 1,267-line `crates/storm-spectral/src/lib.rs` into focused submodules (`graph.rs`, `packer.rs`, `spectral.rs`, `clones.rs`, `math.rs`, and `lib.rs`) while preserving the full public API.

## [0.4.3] - 2026-11-28
- **Unity / C# Native AST Support (`storm-ast`):** Added `tree-sitter-c-sharp` (`0.23`) grammar support for `.cs` files, extracting `class`, `struct`, `interface`, `enum`, `record`, `method`, `constructor`, `property`, and `using` directives with full syntax-error verification.
- **Unity Workspace Filtering (`storm-server`):** Automatically ignores Unity auto-generated/cache directories (`Library`, `Temp`, `Obj`/`obj`, `bin`, `Logs`, `UserSettings`, `MemoryCaptures`, `Recordings`) during indexing.
- **`.NET` / Unity Semantic Gate (`storm-server`):** Added `dotnet_build` preset (`dotnet build --nologo -v q`) with automatic `.csproj`/`.sln` detection for `verify: "check"` and `storm_run_check`.
- **53 Total Workspace Tests:** Added unit tests for Unity C# `MonoBehaviour` AST parsing/syntax rollback and Unity `Library/` directory filtering.

## [0.4.2] - 2026-11-28
- **Rust Inline `mod` AST Fix (`storm-ast`):** Only external module declarations (`mod foo;` with no body) are treated as imports; inline modules (`mod tests { ... }`) are no longer dumped verbatim into `compact_signatures` or dependency edges, eliminating up to 86% signature bloat on Rust files with inline test modules.
- **CommonJS & Dynamic Import Edges (`storm-ast`, `storm-server`):** Extracted `require('...')`, dynamic `import('...')`, and `export ... from '...'` for JavaScript/TypeScript dependency graphs.
- **Multi-Seed 1-Hop Context Packing (`storm-spectral`, `storm-server`):** Exposed optional `seedFiles`, `hopCap`, and `seedFull` parameters on `storm_pack_context` (defaulting to 1-hop `hopCap = 3` when `seedFiles` is provided) with two-pass fair-share seed truncation (`pack_context_hop1`) so oversized seeds never drop or starve sibling seeds.
- **51 Total Workspace Tests:** Added unit tests for Rust inline `mod` vs declaration, CommonJS `require()` edges, oversized seed truncation, and fair-share multi-seed budget splitting.

## [0.4.1] - 2026-11-28
- **Safe `EditJournal::undo` (`storm-editor`):** Journal entries are now retained if `restore_files` fails mid-restore and removed only after all snapshots succeed, covered by a new unit test (45 total workspace tests).
- **Hardened Incremental Sync (`storm-server`):** Upgraded file change detection from `mtime` alone to `(mtime, byte_len, fnv1a_64)` so same-second edits are detected reliably while avoiding redundant AST reparses when content is unchanged.
- **One-Line Distribution Readiness:** Added full `crates.io` package metadata (`description`, `repository`, `homepage`, `keywords`, `categories`, versioned internal dependencies) and a zero-dependency `npm/` (`npx storm-mcp`) launcher shim that downloads and caches the prebuilt binary from GitHub Releases.

## [0.4.0] - 2026-11-28
- **Semantic Rollback Gate (`verify: "syntax" | "check" | "none"`):** `storm_edit_tx`, `storm_edit_symbol`, and `storm_edit_batch` now support `verify: "check"` (with auto-detected or explicit `checkPreset`: `cargo_check`, `cargo_test`, `dart_analyze`, `tsc`, `pytest`). If compilation/type-checking fails, all modified files are atomically restored to their pre-edit state and compiler diagnostics are returned to the agent.
- **Session Edit Journal & `storm_undo` (16 MCP tools):** Every committed edit transaction records a `tx_id` (`tx-0001`, ...) and pre-edit file snapshots; `storm_undo` atomically reverts the latest transaction or a specific `txId`.
- **Real Git-History Eval (`scripts/git_history_eval.py`):** Evaluates `storm_pack_context` vs a budget-matched `grep` baseline on real multi-file git commits (initial run on `BurntSushi/ripgrep`: 9x recall and 3x commit hit-rate vs grep at equal 4k token budget).
- **44 Total Workspace Tests:** Added 1 journal unit test in `storm-editor` and 3 E2E JSON-RPC tests in `mcp_integration.rs` covering semantic type-error rollback, `storm_undo`, and multi-file batch undo.

## [0.3.2] - 2026-11-28
- **Spectral Context Packing Precision (`storm-spectral`):** Added an adaptive `min_relevance` cutoff (`max(max_neighbor_score * 0.15, 1e-4)`) in `pack_context_multi_seed` so disconnected and distant low-relevance noise files are excluded instead of filling the remaining token budget.
- **Expanded E2E Test Suite (`storm-server`):** Added 24 end-to-end JSON-RPC `stdio` integration tests in `crates/storm-server/tests/mcp_integration.rs` verifying mtime preservation on rollback, zero leftover temp files, symlink/absolute-path escape rejection, malformed JSON recovery, incremental late-file indexing, and workspace switching (40 total workspace tests).
- **Scaling Benchmark & Grep Baseline (`scripts/bench_eval.py`):** Added 10 / 100 / 1,000-file synthetic scaling latency benchmarks and a direct grep-baseline retrieval comparison.
- **Repository Hygiene:** Added `CHANGELOG.md`, `SECURITY.md`, CI/License/MSRV badges in `README.md`, and `rust-version = "1.80"` MSRV in `Cargo.toml`.

## [0.3.1] - 2026-11-28
- Added 6 end-to-end JSON-RPC `stdio` integration tests in `crates/storm-server/tests/mcp_e2e.rs`.
- Added reproducible benchmark & eval script (`scripts/bench_and_eval.py`) and MIT `LICENSE`.
- Synced `README.md` to 15 tools, documented the Two-Tier Safety Model, and wired `env!("CARGO_PKG_VERSION")` into `storm-server`.

## [0.3.0] - 2026-11-28
- Upgraded `tree-sitter` to `0.26` for ABI 15 compatibility with `tree-sitter-dart 0.2`.
- Added `storm_edit_symbol` (AST byte-span replacement) and `storm_git_context_pack` (multi-seed git-diff context packing), reaching 15 MCP tools.
- Fixed C++ function naming (`declarator` before `type`) and deduplicated Dart methods/imports in `storm-ast`; added `scripts/pre_push_verify.py`.

## [0.2.0] - 2026-11-28
- Added native Dart & JavaScript Tree-Sitter grammars, All-or-Nothing `storm_edit_batch`, incremental `mtime` auto-sync, and Cargo crate-name graph resolution.
