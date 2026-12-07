# Security Policy

## Scope & Threat Model

**StormMCP** is a local `stdio` Model Context Protocol (`2025-03-26`) server intended to run as a child process of a local coding agent (such as Claude Code, Cursor, Windsurf, or Gemini CLI) within a single developer workspace. It does **not** open network sockets or accept remote connections.

### Built-In Protections
- **Canonicalized Path Confinement:** All file read/write tools resolve paths through canonicalization and reject `..` traversal, absolute paths outside the workspace root, and symlinks pointing outside the workspace root.
- **VCS Metadata Protection:** File read/write tools reject paths that enter `.git`, `.hg`, `.svn`, or `.jj`, including aliases that resolve through symlinks. Ordinary files such as `.gitignore` and `.gitattributes` remain accessible.
- **All-or-Nothing Transactional Writes:** Candidate edits are verified in memory via Tree-Sitter before touching disk and committed via sibling temp file + `sync_all()` + `fs::rename`.
- **Bounded Subprocess Execution:** `storm_run_check` permits only fixed preset commands (`cargo_check`, `cargo_test`, `dart_analyze`, `tsc`, `pytest`, `dotnet_build`) with strict timeouts and output size caps.

## StormMCP Cloud

The separately deployed `crates/storm-cloud` gateway has a distinct network/OAuth threat model. Configure:
- `OAUTH_ALLOWED_REDIRECT_URIS`: comma-separated, exact-match HTTPS callback URLs. External redirect-based authorization is rejected unless the exact URI is registered; PKCE S256 is required.
- `ALLOWED_ORIGINS`: comma-separated browser origins (scheme + host + optional port only). An empty value disables cross-origin browser access.
- `SESSION_SECRET`: at least 32 bytes. OAuth state is random, short-lived, one-time, and browser-cookie-bound; authorization codes are random, expire after 60 seconds, are single-use, and are exchanged for a separate signed access token.

The Cloud OAuth state, pending-code, and rotating refresh-token stores are in-memory and intended for the current single-instance deployment model. Access tokens expire after one hour; refresh tokens expire after 30 days and are single-use/rotated. Restarting the service invalidates pending authorizations and refresh tokens, so users must authenticate again.

## Reporting a Vulnerability

If you discover a path-confinement bypass, symlink escape, or unintended disk modification, please open a private security advisory on [GitHub](https://github.com/m4ohamed/StormMCP/security/advisories/new) with reproduction steps.
