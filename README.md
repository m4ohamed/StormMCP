# StormMCP (v0.1.1 — Stability First)

**StormMCP** is a clean-slate, modular Rust MCP (`2025-03-26`) server designed from the ground up to give AI coding agents (Claude Code, Gemini CLI, Cursor, Windsurf, Codex) native Tree-Sitter AST intelligence, spectral graph context packing, and atomic transactional editing.

## Architecture (4 Focused Crates)

- `crates/storm-ast` — Native **Tree-Sitter** AST parser (Rust, TypeScript/TSX, Python, C/C++). Zero fragile regex parsers.
- `crates/storm-spectral` — Zero-dependency **Spectral Graph & Matrix Intelligence Engine**:
  - **Token-Budgeted Context Packer**: Personalized PageRank seeded at the target file + Value-Density Knapsack with strict UTF-8 budget truncation (`storm_pack_context`).
  - **Normalized Graph Laplacian Fiedler Vector** ($\lambda_2$) for architectural modularity & bridge-file detection (`storm_spectral_audit`).
  - **Kleinberg HITS** for separating Core Authorities, Orchestrator Hubs, and God-File anomalies.
  - **Convergent Neumann-Series Katz Centrality** with automatic spectral-radius attenuation (`storm_katz_risk`).
  - **Johnson-Lindenstrauss 64-D Random Projection Cosine Matrix** for hidden semantic clone detection (`storm_semantic_clones`).
  - **Shannon Coupling Entropy** & heuristic coupling index.
- `crates/storm-editor` — **Transactional AST-Verified Editor** (`storm_edit_tx`): compares actual Tree-Sitter syntax error signatures before touching disk and commits via temp file + `sync_all()` + atomic `fs::rename`.
- `crates/storm-server` — Clean `stdio` MCP server exposing **12 focused tools** with full MCP annotations, canonicalized symlink-safe path confinement, bounded 1 MiB subprocess timeouts, Resources, and Prompts.

## Build & Test

```bash
cargo test
cargo build --release
```

## Run as an MCP Server

```bash
./target/release/storm-mcp /path/to/your/project
```
