# StormMCP (`v0.2.0`)

**StormMCP** is a clean-slate, sub-millisecond Rust MCP (`2025-03-26`) server engineered to give AI coding agents (Claude Code, Gemini CLI, Cursor, Windsurf, Codex) native **Tree-Sitter AST** parsing, **Spectral Graph & Matrix Context Packing**, and **All-or-Nothing Atomic Transactional Editing**.

## Live Verified Benchmarks (`storm-mcp-linux-x86_64`)

| Operation | Latency | Verified Behavior |
| --- | --- | --- |
| `storm_workspace_map` | **0.06 ms** | Native Tree-Sitter symbol indexing with automatic `mtime` incremental sync |
| `storm_pack_context` | **0.19 ms** | Personalized PageRank + Value-Density Knapsack strictly bounded by `budgetTokens` |
| `storm_spectral_audit` | **0.15 ms** | Normalized Graph Laplacian Fiedler Vector ($\lambda_2$), PageRank, HITS, Shannon Entropy |
| `storm_katz_risk` | **0.09 ms** | Convergent Neumann-Series Katz Blast-Radius Matrix with spectral-radius attenuation |
| `storm_semantic_clones` | **1.56 ms** | Johnson-Lindenstrauss 64-D Random Projection Cosine Similarity Matrix |
| `storm_edit_tx` (Rollback) | **1.17 ms** | Rejects syntax-breaking edits before disk write; 0 bytes modified on rollback |
| `storm_edit_tx` (Commit) | **5.08 ms** | Atomic `temp + fsync + rename` write after Tree-Sitter syntax verification |

## Architecture (4 Focused Crates)

- `crates/storm-ast` — Native **Tree-Sitter** AST parser supporting **Rust, Dart/Flutter, TypeScript/TSX, JavaScript/JSX, Python, and C/C++**.
- `crates/storm-spectral` — Zero-dependency **Spectral Graph & Matrix Intelligence Engine** (`pack_context`, `pagerank`, `hits`, `fiedler_spectral_partition`, `katz_centrality`, `detect_jl_semantic_clones`, `shannon_coupling_entropy`).
- `crates/storm-editor` — **All-or-Nothing Transactional AST Editor** (`storm_edit_tx` + `storm_edit_batch`): verifies Tree-Sitter syntax error signatures in memory across all files before touching disk, then commits atomically via sibling temp file + `sync_all()` + `fs::rename`.
- `crates/storm-server` — Clean `stdio` MCP `2025-03-26` server exposing **13 focused tools** with full safety annotations, canonicalized symlink-safe path confinement, incremental `mtime` auto-sync, bounded 1 MiB subprocess timeouts, Resources, and Prompts.

## Quick Setup (Copy-Paste)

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
