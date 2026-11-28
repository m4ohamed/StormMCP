# Security Policy

## Scope & Threat Model

**StormMCP** is a local `stdio` Model Context Protocol (`2025-03-26`) server intended to run as a child process of a local coding agent (such as Claude Code, Cursor, Windsurf, or Gemini CLI) within a single developer workspace. It does **not** open network sockets or accept remote connections.

### Built-In Protections
- **Canonicalized Path Confinement:** All file read/write tools resolve paths through canonicalization and reject `..` traversal, absolute paths outside the workspace root, and symlinks pointing outside the workspace root.
- **All-or-Nothing Transactional Writes:** Candidate edits are verified in memory via Tree-Sitter before touching disk and committed via sibling temp file + `sync_all()` + `fs::rename`.
- **Bounded Subprocess Execution:** `storm_run_check` permits only fixed preset commands (`cargo_check`, `cargo_test`, `dart_analyze`, `tsc`, `pytest`, `dotnet_build`) with strict timeouts and output size caps.

## Reporting a Vulnerability

If you discover a path-confinement bypass, symlink escape, or unintended disk modification, please open a private security advisory on [GitHub](https://github.com/m4ohamed/StormMCP/security/advisories/new) with reproduction steps.
