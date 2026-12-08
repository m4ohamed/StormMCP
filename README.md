# StormMCP (`v0.9.9`)

[![CI & Release](https://github.com/m4ohamed/StormMCP/actions/workflows/ci.yml/badge.svg)](https://github.com/m4ohamed/StormMCP/actions/workflows/ci.yml) [![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE) [![MSRV: 1.80](https://img.shields.io/badge/MSRV-1.80-orange.svg)](Cargo.toml)

**StormMCP** is a clean-slate Rust MCP (`2025-03-26`) server that gives AI coding agents (Claude Code, Gemini CLI, Cursor, Windsurf, Codex) native **Tree-Sitter AST** parsing across 11 languages (Rust, Dart/Flutter, TypeScript/TSX, JavaScript/JSX, Python, C/C++, C#/Unity, Kotlin, Java, Go, and HLSL/Unity Shaders), **Spectral Graph & Budget-Bounded Context Packing**, and **All-or-Nothing Atomic Transactional Editing**.

## Two-Tier Safety Model

StormMCP separates fast syntax safety from compiler/type-level verification:

1. **Tier 1 — Sub-millisecond Tree-Sitter AST Guard (built into all edit tools):** `storm_edit_tx`, `storm_edit_batch`, and `storm_edit_symbol` parse the candidate edit in memory and compare syntax-error multisets before touching disk. Any newly introduced syntax error triggers an automatic atomic rollback (0 bytes modified). Valid edits commit via sibling temp file + `sync_all()` + `fs::rename` while preserving Unix file permissions.
2. **Tier 2 — Automatic Semantic Rollback Gate (`verify: "check"` & disk-backed `storm_undo`):** Pass `verify: "check"` to `storm_edit_tx`, `storm_edit_symbol`, or `storm_edit_batch` to run the auto-detected compiler/type-checker (`cargo check`, `dart analyze`, `tsc`, `pytest`, `dotnet build`, `go vet`, `mvn`, `gradle`) with a bounded timeout and **automatically roll back all modified files** if compilation fails. Every committed edit also receives a disk-persisted `tx_id` that survives restarts and can be reverted atomically via `storm_undo`.

### Incremental repair for multi-file batches

For large edits, use a repair plan so a rejected operation does not require resending every edit:

1. Call `storm_edit_batch` with `action: "preview"` and the full `edits` array. It validates in memory, writes nothing, and returns a short-lived `planId`.
2. If one operation is wrong, call the same tool with `action: "repair"`, `planId`, its zero-based `operationId`, and the corrected `newText`. You may also correct `oldText` and `filePath`. The complete plan is revalidated in memory after each repair.
3. Call with `action: "commit"`, `planId`, and the desired `verify` mode. StormMCP rechecks the saved file fingerprints, creates normal WAL snapshots, and sends the complete plan through the existing all-or-nothing batch commit path.

Preview and repair responses return compact failure diagnostics by default; pass `includeDiff: true` on preview only when full unified diffs are needed. Plans are process-local, expire after 10 minutes, are capped at 32 stored plans / 256 operations / 2 MB per plan, and are cleared when the active workspace changes. A process restart discards pending plans; no plan is ever partially committed. If a target file changes after preview, the plan is rejected and must be previewed again. The fingerprint check protects against stale plans but is not an OS-level compare-and-swap against an external process racing between the final check and file replacement; avoid concurrent external writers during commit.

## Durability Guarantees & Limits

- **What StormMCP guarantees:** All 6 write tools (`storm_edit_tx`, `storm_edit_symbol`, `storm_edit_batch`, `storm_create_file`, `storm_delete_file`, `storm_rename_file`) write pre-edit snapshots to a per-workspace Write-Ahead Log (`Prepared`) before touching workspace files, fail closed if WAL preparation or commit fails, preserve corrupted WAL files without overwriting them, and automatically roll back incomplete transactions on startup. Neither `undo()` nor rollback `discard()` reports clean success if updating the on-disk WAL fails.
- **Multi-file rollback semantics:** `restore_files()` uses best-effort full restoration with partial-failure retention—if restoring one file in a multi-file batch fails, it continues restoring all remaining files and retains `tx_id` (`RollbackRequired`) for manual/startup retry rather than claiming hardware-level multi-file atomicity.
- **What depends on OS/filesystem:** Atomic replacement relies on sibling temp file + `sync_all()` + `fs::rename` + parent-directory `fsync` on Unix (real I/O errors propagate; `InvalidInput`/`Unsupported`/`PermissionDenied` on virtual filesystems such as `tmpfs`/`overlayfs` degrade gracefully). Cross-device renames fall back to copy+remove with snapshot retention. Hardware/controller write-cache lies or sudden kernel/disk corruption outside standard POSIX/Win32 semantics cannot be guaranteed by userspace software alone.

## Reproducible Benchmarks & Context Eval

All numbers below are reproducible on any machine via [`scripts/bench_and_eval.py`](scripts/bench_and_eval.py) and the multi-ecosystem large-workspace runner [`scripts/bench_real_repos.py`](scripts/bench_real_repos.py):

```bash
cargo build --release --bin storm-mcp
python3 scripts/bench_and_eval.py --binary ./target/release/storm-mcp --workspace . --runs 15 --budget 8000
python3 scripts/bench_real_repos.py --binary ./target/release/storm-mcp --scale 500
```

Measured on the `StormMCP` workspace itself (**10 indexed source files, 3,886 LOC**, Linux x86_64, 15 iterations per tool over live JSON-RPC `stdio`):

| Operation | Median | p95 | Scope / Behavior |
| --- | --- | --- | --- |
| `storm_workspace_map` | **0.076 ms** | 0.124 ms | Incremental `mtime` sync + AST symbol summary |
| `storm_pack_context` | **0.259 ms** | 0.279 ms | Personalized PageRank + Knapsack bounded by `budgetTokens` |
| `storm_spectral_audit` | **0.217 ms** | 0.231 ms | Fiedler Laplacian ($\lambda_2$), PageRank, HITS, Shannon Entropy |
| `storm_katz_risk` | **0.169 ms** | 0.176 ms | Convergent Neumann-series Katz blast-radius scores |
| `storm_semantic_clones` | **2.390 ms** | 2.438 ms | 64-D Johnson-Lindenstrauss cosine similarity; capped at 250,000 candidate pairs (`truncated` reports partial scans) |
| `storm_edit_tx` (rollback) | **0.038 ms** | 0.086 ms | Rejects syntax-breaking edit in memory; 0 bytes touched |
| `storm_edit_tx` (commit) | **0.066 ms** | 0.092 ms | Atomic `temp + fsync + rename` commit on temp Rust file |

**Context Packing Eval (`crates/storm-server/src/main.rs`, `budgetTokens = 8000`):**
- **StormMCP `storm_pack_context`:** `7,991` tokens across 6 files (full `main.rs` + compact AST signatures of 5 neighbors) vs `26,910` tokens for reading all crate sources (**70.3% token reduction**, **50.0% core-crate recall** within the 8k budget).
- *Note:* The dependency graph is built from import/module-path heuristics (including Cargo workspace crate resolution), not full compiler type resolution.

### Scaling benchmark and grep baseline

[`scripts/bench_eval.py`](scripts/bench_eval.py) complements the script above: it times each tool on generated Rust
projects of 10, 100 and 1000 files, so you can see how latency grows with project size. Round-trip times over stdio,
medians of 10 runs, single run on a 1-core Linux container:

```bash
python3 scripts/bench_eval.py            # add --repo PATH to time a real checkout
```

| Tool | 10 files | 100 files | 1000 files |
| --- | --- | --- | --- |
| `storm_workspace_map` | 0.02 ms | 0.09 ms | 0.92 ms |
| `storm_pack_context` | 0.06 ms | 0.46 ms | 5.3 ms |
| `storm_spectral_audit` | 0.06 ms | 0.43 ms | 4.9 ms |
| `storm_katz_risk` | 0.04 ms | 0.24 ms | 2.7 ms |
| `storm_semantic_clones` | 0.10 ms | 1.1 ms | 29 ms |
| `storm_edit_tx` (commit) | 0.20 ms | 0.31 ms | 1.3 ms |
| `storm_edit_tx` (rollback) | 0.05 ms | 0.05 ms | 0.10 ms |

Latency grows with project size, so "sub-millisecond" only holds for small projects.

The same script compares `storm_pack_context` with a grep-style baseline on synthetic projects where the related files
are known. Both find every related file (recall 1.00); `storm_pack_context` previously filled its remaining budget with low-relevance files; `v0.3.2` adds an adaptive `min_relevance` cutoff (`max(0.15 * max_neighbor_score, 1e-4)`) to drop disconnected and distant noise files. A comparison on real codebases is still open work.

## Architecture (4 Workspace Crates)

- `crates/storm-ast` — Native **Tree-Sitter** (`0.26`) AST parser supporting **Rust, Dart/Flutter, TypeScript/TSX, JavaScript/JSX, Python, C/C++, C#/Unity, Kotlin, Java, Go, and HLSL/Unity Shaders** with exact `start_byte`/`end_byte` spans and unique symbol lookup.
- `crates/storm-spectral` — Zero-dependency graph & matrix engine (`pack_context`, `pack_context_multi_seed`, `pack_context_hop1`, `personalized_pagerank_multi`, `hits`, `fiedler_spectral_partition`, `katz_centrality`, `detect_jl_semantic_clones`, `shannon_coupling_entropy`).
- `crates/storm-editor` — All-or-Nothing transactional editor (`storm_edit_tx`, `storm_edit_batch`, `storm_edit_symbol`, `storm_create_file`, `storm_delete_file`, `storm_rename_file`) with Tree-Sitter error diffing, disk-backed WAL `EditJournal` (`storm_undo`), Unix permission preservation, and atomic disk commits.
- `crates/storm-server` — MCP `2025-03-26` `stdio` server exposing **23 tools**, manifest intelligence (`Cargo.toml`, `.csproj`, `pubspec.yaml`), canonicalized symlink-safe path confinement, parallel `rayon` AST indexing, generation-cached dependency graph, incremental `(mtime, size, hash)` auto-sync, bounded subprocess runner, Resources, Prompts, and end-to-end JSON-RPC integration tests (`crates/storm-server/tests/mcp_e2e.rs` and `crates/storm-server/tests/mcp_integration.rs`).

## 23 MCP Tools

| Category | Tools |
| --- | --- |
| **Navigation, AST & Manifests** | `storm_workspace_map`, `storm_list_files`, `storm_git_status`, `storm_project_info`, `storm_ast_symbols`, `storm_find_symbol`, `storm_search_code`, `storm_read_slice`, `storm_set_workspace` |
| **Context Packing** | `storm_pack_context`, `storm_git_context_pack` |
| **Atomic Editing & Verification** | `storm_edit_tx`, `storm_edit_symbol`, `storm_edit_batch`, `storm_create_file`, `storm_delete_file`, `storm_rename_file`, `storm_undo`, `storm_verify_syntax`, `storm_run_check` |
| **Graph & Code Audits** | `storm_spectral_audit`, `storm_katz_risk`, `storm_semantic_clones` |

## Quick Setup

**Option 1 — One-line via `npx` (auto-downloads & caches prebuilt Linux/Windows binary):**

```json
{
  "mcpServers": {
    "storm-mcp": {
      "command": "npx",
      "args": ["-y", "storm-mcp", "/path/to/your/project"]
    }
  }
}
```

**Option 2 — Install with Cargo:**

```bash
cargo install --git https://github.com/m4ohamed/StormMCP storm-server
```

**Option 3 — Prebuilt Binary or Build from Source:**
Download from [Releases (`latest`)](https://github.com/m4ohamed/StormMCP/releases/latest) or run:

```bash
cargo test --workspace
cargo build --release --bin storm-mcp
```

## Project Docs

- [Changelog](CHANGELOG.md)
- [Security Policy](SECURITY.md)
- [License (MIT)](LICENSE)
