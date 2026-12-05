---
name: storm-mcp
description: Use StormMCP's 23 native Rust MCP tools for Tree-Sitter AST navigation across 11 languages, .gitignore-aware file listing, read-only Git status, token-budgeted 1-hop context packing, Spectral/Katz architecture audits, fail-closed WAL atomic editing with dryRun and undo, and syntax/config validation (including JSON, .arb, XML, and .plist). Use for multi-file codebase exploration, auditing, refactoring, or safe surgical edits. Don't use for non-code binary file manipulation or git push/commit operations.
---

# StormMCP Workflow (`v0.9.9` — 23 Tools)

StormMCP provides sub-millisecond Tree-Sitter AST intelligence across 11 languages (Rust, Dart/Flutter, TypeScript/TSX, JavaScript/JSX, Python, C/C++, C#/Unity, Kotlin, Java, Go, and HLSL/ShaderLab), backed by a fail-closed Write-Ahead Log (WAL) with `JournalHealth` protection and `storm_undo`.

## 1. Map, Discover & Inspect
- Call `storm_workspace_map` first to inspect indexed files, languages, syntax errors, and project manifests (`Cargo.toml`, `pubspec.yaml`, `.csproj`).
- Call `storm_project_info` for parsed manifest metadata.
- Use `storm_list_files` to list workspace files (`.gitignore`-aware, including `.sql`, `.plist`, `.arb`, `.yaml`, etc., with `dir`, `extensions`, `maxDepth`, `maxEntries`).
- Use `storm_git_status` (read-only `git status --porcelain -uall`, optional `pathPrefix`) to verify changed and untracked files before and after edits.
- Use `storm_search_code` (ReDoS-safe regex/literal search), `storm_ast_symbols`, `storm_find_symbol`, and `storm_read_slice` instead of reading whole files.

## 2. Pack Optimal Context
- Call `storm_pack_context(targetFile, budgetTokens, seedFiles?, hopCap?, seedFull?, excludeTests?)` to gather high-signal 1-hop AST context within a token budget.
- Call `storm_git_context_pack` to pack context around currently modified Git files.

## 3. Audit Architecture & Blast Radius
- Run `storm_katz_risk` before refactoring high-impact files to measure blast radius.
- Run `storm_spectral_audit` to detect God-Files (HITS), PageRank pillars, Fiedler modularity partitions, and Shannon coupling entropy.
- Run `storm_semantic_clones` to find structural code duplicates via 64-D Johnson-Lindenstrauss embeddings.

## 4. Edit Atomically with Two-Tier Safety
- Prefer `storm_edit_symbol` (supports qualified names like `Class.method` or `Struct::fn`, plus `symbolKind` and `lineHint`), `storm_edit_tx`, or `storm_edit_batch` for multi-file atomic transactions.
- Use `storm_create_file`, `storm_delete_file`, and `storm_rename_file` for transactional filesystem changes.
- Pass `dryRun: true` on risky refactors to preview unified diffs before committing.
- Set `verify: "syntax"` (Tier 1 sub-ms rollback) or `verify: "check"` (Tier 2 compiler/analyzer rollback via `cargo_check`, `flutter_analyze`, `dart_analyze`, `tsc`, `pytest`, `dotnet_build`, `go_vet`, etc.).
- Call `storm_undo(txId?)` to revert any committed transaction cleanly.

## 5. Final Verification Gate
- Run `storm_verify_syntax(filePath)` on edited source files AND structured config files (`JSON`, `.arb`, `XML`, `.plist`, `.csproj`, `.svg`, `.xaml`, `.xcscheme`, `.entitlements`).
- Run `storm_run_check(preset?, timeoutSecs?)` to verify compiler/analyzer health before concluding.
