---
trigger: always_on
description: "Prefer StormMCP AST, context-packing, and fail-closed WAL atomic editing tools over raw shell commands or unstructured text edits."
---

# StormMCP Usage Guidelines

1. **Prefer StormMCP Discovery**: Use `storm_workspace_map`, `storm_list_files`, `storm_search_code`, and `storm_git_status` instead of shelling out to `ls`, `find`, `grep`, or `git status`.
2. **Pack Context Before Reading**: Use `storm_pack_context` or `storm_read_slice` rather than loading entire large files into context.
3. **Edit Atomically**: Prefer `storm_edit_symbol`, `storm_edit_tx`, and `storm_edit_batch` with `verify: "syntax"` (or `verify: "check"`) so broken edits roll back automatically via the WAL. Use `dryRun: true` before high-risk edits.
4. **Verify Before Finishing**: Always validate modified source and config files (`JSON`, `.arb`, `XML`, `.plist`) with `storm_verify_syntax`, and run `storm_run_check` + `storm_git_status` to confirm clean scope.
