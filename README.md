# StormMCP (`v0.3.1`)

**StormMCP** is a clean-slate Rust MCP (`2025-03-26`) server that gives AI coding agents (Claude Code, Gemini CLI, Cursor, Windsurf, Codex) native **Tree-Sitter AST** parsing across 6 languages, **Spectral Graph & Budget-Bounded Context Packing**, and **All-or-Nothing Atomic Transactional Editing**.

## Two-Tier Safety Model

StormMCP separates fast syntax safety from compiler/type-level verification:

1. **Tier 1 — Sub-millisecond Tree-Sitter AST Guard (built into all edit tools):** `storm_edit_tx`, `storm_edit_batch`, and `storm_edit_symbol` parse the candidate edit in memory and compare syntax-error multisets before touching disk. Any newly introduced syntax error triggers an automatic atomic rollback (0 bytes modified). Valid edits commit via sibling temp file + `sync_all()` + `fs::rename`.
2. **Tier 2 — Compiler & Type-Checker Gate (`storm_run_check`):** Tree-Sitter verifies syntax, not types or semantics. After editing, agents should run `storm_run_check` (`cargo_check`, `cargo_test`, `dart_analyze`, `tsc`, or `pytest`) to verify compilation and tests with bounded timeouts and output caps.

## Reproducible Benchmarks & Context Eval

All numbers below are reproducible on any machine via [`scripts/bench_and_eval.py`](scripts/bench_and_eval.py):

```bash
cargo build --release --bin storm-mcp
python3 scripts/bench_and_eval.py --binary ./target/release/storm-mcp --workspace . --runs 15 --budget 8000
```

Measured on the `StormMCP` workspace itself (**10 indexed source files, 3,886 LOC**, Linux x86_64, 15 iterations per tool over live JSON-RPC `stdio`):

| Operation | Median | p95 | Scope / Behavior |
| --- | --- | --- | --- |
| `storm_workspace_map` | **0.076 ms** | 0.124 ms | Incremental `mtime` sync + AST symbol summary |
| `storm_pack_context` | **0.259 ms** | 0.279 ms | Personalized PageRank + Knapsack bounded by `budgetTokens` |
| `storm_spectral_audit` | **0.217 ms** | 0.231 ms | Fiedler Laplacian ($\lambda_2$), PageRank, HITS, Shannon Entropy |
| `storm_katz_risk` | **0.169 ms** | 0.176 ms | Convergent Neumann-series Katz blast-radius scores |
| `storm_semantic_clones` | **2.390 ms** | 2.438 ms | 64-D Johnson-Lindenstrauss random projection cosine similarity |
| `storm_edit_tx` (rollback) | **0.038 ms** | 0.086 ms | Rejects syntax-breaking edit in memory; 0 bytes touched |
| `storm_edit_tx` (commit) | **0.066 ms** | 0.092 ms | Atomic `temp + fsync + rename` commit on temp Rust file |

**Context Packing Eval (`crates/storm-server/src/main.rs`, `budgetTokens = 8000`):**
- **StormMCP `storm_pack_context`:** `7,991` tokens across 6 files (full `main.rs` + compact AST signatures of 5 neighbors) vs `26,910` tokens for reading all crate sources (**70.3% token reduction**, **50.0% core-crate recall** within the 8k budget).
- *Note:* The dependency graph is built from import/module-path heuristics (including Cargo workspace crate resolution), not full compiler type resolution.

## Architecture (4 Workspace Crates)

- `crates/storm-ast` — Native **Tree-Sitter** (`0.26`) AST parser supporting **Rust, Dart/Flutter, TypeScript/TSX, JavaScript/JSX, Python, and C/C++** with exact `start_byte`/`end_byte` spans and unique symbol lookup.
- `crates/storm-spectral` — Zero-dependency graph & matrix engine (`pack_context`, `pack_context_multi_seed`, `personalized_pagerank_multi`, `hits`, `fiedler_spectral_partition`, `katz_centrality`, `detect_jl_semantic_clones`, `shannon_coupling_entropy`).
- `crates/storm-editor` — All-or-Nothing transactional editor (`storm_edit_tx`, `storm_edit_batch`, `storm_edit_symbol`) with Tree-Sitter error diffing and atomic disk commits.
- `crates/storm-server` — MCP `2025-03-26` `stdio` server exposing **15 tools**, canonicalized symlink-safe path confinement, incremental `mtime` auto-sync, bounded subprocess runner, Resources, Prompts, and end-to-end JSON-RPC integration tests (`crates/storm-server/tests/mcp_e2e.rs`).

## 15 MCP Tools

| Category | Tools |
| --- | --- |
| **Navigation & AST** | `storm_workspace_map`, `storm_ast_symbols`, `storm_find_symbol`, `storm_read_slice`, `storm_set_workspace` |
| **Context Packing** | `storm_pack_context`, `storm_git_context_pack` |
| **Atomic Editing & Verification** | `storm_edit_tx`, `storm_edit_symbol`, `storm_edit_batch`, `storm_verify_syntax`, `storm_run_check` |
| **Graph & Code Audits** | `storm_spectral_audit`, `storm_katz_risk`, `storm_semantic_clones` |

## Quick Setup

Download the pre-built binary from [Releases (`latest`)](https://github.com/m4ohamed/StormMCP/releases/latest) or build from source:

```bash
cargo test --workspace
cargo build --release --bin storm-mcp
```

### Claude Code / Cursor / Gemini CLI (`mcpServers`)

```json
{
  "mcpServers": {
    "storm-mcp": {
      "command": "/path/to/storm-mcp",
      "args": ["/path/to/your/project"]
    }
  }
}
```

## License

[MIT](LICENSE)
