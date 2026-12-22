use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Deserialize)]
pub struct JsonRpcRequest {
    #[allow(dead_code)]
    pub jsonrpc: String,
    pub id: Option<Value>,
    pub method: String,
    pub params: Option<Value>,
}

#[derive(Debug, Serialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: &'static str,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Value>,
}

pub fn ok_text(text: String) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }]
    })
}

pub fn ok_json<T: Serialize>(value: &T) -> Value {
    let text = serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string());
    ok_text(text)
}

pub fn err_text(msg: impl Into<String>) -> Value {
    json!({
        "isError": true,
        "content": [{ "type": "text", "text": msg.into() }]
    })
}

pub fn tool_definitions() -> Value {
    let ro_local = json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": false
    });
    let write_tx = json!({
        "readOnlyHint": false,
        "destructiveHint": true,
        "idempotentHint": false,
        "openWorldHint": false
    });
    let state_safe = json!({
        "readOnlyHint": false,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": false
    });
    let exec_check = json!({
        "readOnlyHint": false,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": true
    });

    json!({
        "tools": [
            {
                "name": "storm_workspace_map",
                "annotations": ro_local,
                "description": "Compact overview of indexed files (respecting .gitignore), detected languages (Rust, Dart, TS/TSX, JS, Python, C/C++, C#/Unity, Kotlin, Java, Go, HLSL/Shaders), detected project manifests (Cargo.toml, .csproj, pubspec.yaml), symbol counts, read errors, and syntax health across the workspace.",
                "inputSchema": { "type": "object", "properties": {} }
            },
            {
                "name": "storm_list_files",
                "annotations": ro_local,
                "description": "Lists workspace files (including non-AST files such as .sql migrations, .plist, .xml, .json, .yaml, assets) respecting .gitignore and workspace path confinement, sorted deterministically.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "dir": { "type": "string", "description": "Optional workspace-relative subdirectory to list (default: workspace root)" },
                        "extensions": { "type": "array", "items": { "type": "string" }, "description": "Optional file extensions to include (e.g. ['sql', 'plist', 'yaml'])" },
                        "maxDepth": { "type": "integer", "description": "Optional maximum directory depth (1..20)" },
                        "maxEntries": { "type": "integer", "description": "Maximum file paths to return (default: 200, max: 1000)" },
                        "includeHidden": { "type": "boolean", "description": "Include dotfiles/hidden directories except .git (default: false)" }
                    }
                }
            },
            {
                "name": "storm_git_status",
                "annotations": ro_local,
                "description": "Read-only Git working tree status: runs `git status --porcelain -uall` in the workspace root and returns categorized staged, modified, untracked, deleted, and renamed paths.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "pathPrefix": { "type": "string", "description": "Optional workspace-relative path prefix filter (e.g. 'lib/' or 'ios/')" }
                    }
                }
            },
            {
                "name": "storm_project_info",
                "annotations": ro_local,
                "description": "Parses project manifests across the workspace (Cargo.toml, .csproj, pubspec.yaml) to report package names, versions, SDK/edition targets, workspace members, and local/external dependencies.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "kind": { "type": "string", "enum": ["cargo", "csproj", "pubspec"], "description": "Optional manifest kind filter" }
                    }
                }
            },
            {
                "name": "storm_pack_context",
                "annotations": ro_local,
                "description": "Token-Budgeted Context Packer: runs Personalized PageRank (or 1-hop fair-share packing when `seedFiles`/`hopCap` is given) strictly within `budgetTokens`, with optional `excludeTests` filtering.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "targetFile": { "type": "string", "description": "Workspace-relative path to the file you are about to edit or understand" },
                        "budgetTokens": { "type": "integer", "description": "Maximum estimated token budget (default: 4000)" },
                        "seedFiles": { "type": "array", "items": { "type": "string" }, "description": "Optional extra seed files appended after targetFile" },
                        "hopCap": { "type": "integer", "description": "Max direct 1-hop import-edge neighbours to pack as signatures (default: 3 when seedFiles is provided; set 0 for seeds only; single-seed calls without hopCap use PageRank)" },
                        "seedFull": { "type": "string", "description": "With hopCap: 'first' (default, only first seed full, rest signatures) or 'all'" },
                        "excludeTests": { "type": "boolean", "description": "Exclude test files from packed neighbour slices (explicit targetFile/seedFiles are always kept; default: false)" }
                    },
                    "required": ["targetFile"]
                }
            },
            {
                "name": "storm_ast_symbols",
                "annotations": ro_local,
                "description": "Extracts native Tree-Sitter AST symbols, qualified symbol paths, multiline structural signatures, line ranges, byte spans, imports, and syntax errors for a file.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "filePath": { "type": "string", "description": "Workspace-relative path to the source file" }
                    },
                    "required": ["filePath"]
                }
            },
            {
                "name": "storm_find_symbol",
                "annotations": ro_local,
                "description": "Searches native Tree-Sitter AST symbols across all indexed files by substring, plain name, or qualified path.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Symbol name, qualified path, or substring to match" },
                        "kind": { "type": "string", "description": "Optional kind filter (fn, struct, enum, trait, impl, class, mixin, extension, interface, method, def, property, record, object, annotation, type, cbuffer)" }
                    },
                    "required": ["query"]
                }
            },
            {
                "name": "storm_search_code",
                "annotations": ro_local,
                "description": "Token-Budgeted Linear-Time Code Search: searches .gitignore-filtered workspace files using literal text or ReDoS-safe Rust regex (zero shell execution), with extension/include/exclude/excludeTests filters and strict `budgetTokens` + `maxResults` caps.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Literal text or regular expression pattern to search for" },
                        "isRegex": { "type": "boolean", "description": "Treat `query` as a Rust regex (default: false = literal text)" },
                        "caseSensitive": { "type": "boolean", "description": "Case-sensitive matching (default: false)" },
                        "extensions": { "type": "array", "items": { "type": "string" }, "description": "Optional file extensions to include (e.g. ['rs', 'cs'])" },
                        "include": { "type": "array", "items": { "type": "string" }, "description": "Optional path substrings/prefixes that must match" },
                        "exclude": { "type": "array", "items": { "type": "string" }, "description": "Optional path substrings/prefixes to exclude" },
                        "excludeTests": { "type": "boolean", "description": "Exclude test files from search results (default: false)" },
                        "maxResults": { "type": "integer", "description": "Maximum matching lines to return (default: 40, max: 200)" },
                        "budgetTokens": { "type": "integer", "description": "Maximum estimated token budget for returned matches (default: 3000, max: 16000)" },
                        "contextLines": { "type": "integer", "description": "Optional surrounding context lines before/after each match (0..3, default: 0)" }
                    },
                    "required": ["query"]
                }
            },
            {
                "name": "storm_read_slice",
                "annotations": ro_local,
                "description": "Reads an exact 1-indexed line range from a file without flooding context.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "filePath": { "type": "string" },
                        "startLine": { "type": "integer", "description": "1-indexed start line (default: 1)" },
                        "lineCount": { "type": "integer", "description": "Number of lines to read (default: 120)" }
                    },
                    "required": ["filePath"]
                }
            },
            {
                "name": "storm_edit_tx",
                "annotations": write_tx,
                "description": "Transactional AST & Compiler-Gated Single-File Editor: supports `verify` (`syntax`, `check`, or `none`), `dryRun` unified-diff preview, records an undoable `tx_id`, and rolls back atomically on syntax or compiler failure.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "filePath": { "type": "string", "description": "Workspace-relative target file path (`path` also accepted as an alias)" },
                        "oldText": { "type": "string", "description": "Exact snippet to replace (must be unique unless `replaceAll: true`)" },
                        "newText": { "type": "string", "description": "Replacement snippet" },
                        "replaceAll": { "type": "boolean", "description": "Replace all occurrences of `oldText` atomically instead of requiring uniqueness (default: false)" },
                        "expectedMatches": { "type": "integer", "description": "Optional exact expected match count; rolls back if actual count differs" },
                        "verify": { "type": "string", "enum": ["syntax", "check", "none"], "description": "Verification gate: 'syntax' (Tree-Sitter AST, default), 'check' (AST + compiler/type-checker rollback gate), or 'none'" },
                        "checkPreset": { "type": "string", "enum": ["cargo_check", "cargo_test", "flutter_analyze", "dart_analyze", "tsc", "pytest", "dotnet_build", "go_vet", "go_test", "mvn_compile", "gradle_compile", "javac", "python_compile", "python_unittest"], "description": "Optional checker preset when verify='check' (auto-detected if omitted)" },
                        "checkTimeoutSecs": { "type": "integer", "description": "Optional timeout in seconds for verify='check' (default: 60)" },
                        "verifySyntax": { "type": "boolean", "description": "Legacy boolean alias for verify='syntax'/'none' (default: true)" },
                        "dryRun": { "type": "boolean", "description": "Validate and return a unified diff preview without writing to disk or recording an undo entry (default: false)" }
                    },
                    "required": ["filePath", "oldText", "newText"]
                }
            },
            {
                "name": "storm_edit_symbol",
                "annotations": write_tx,
                "description": "Surgical AST Symbol Editor: replaces a symbol by plain name or qualified path (`Class.Method`, `Struct::fn`) with optional `symbolKind`/`lineHint` overload disambiguation, `dryRun` diff preview, `verify='check'` rollback gate, and undoable `tx_id`.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "filePath": { "type": "string" },
                        "symbolName": { "type": "string", "description": "Exact symbol name or qualified path (e.g. 'PlayerController.Update', 'MyStruct::run')" },
                        "newSource": { "type": "string", "description": "Complete replacement source for that symbol" },
                        "symbolKind": { "type": "string", "description": "Optional kind filter to disambiguate duplicate names (e.g. 'method', 'fn', 'class')" },
                        "lineHint": { "type": "integer", "description": "Optional 1-indexed line number to disambiguate overloaded methods" },
                        "verify": { "type": "string", "enum": ["syntax", "check", "none"], "description": "Verification gate: 'syntax' (default), 'check' (AST + compiler rollback gate), or 'none'" },
                        "checkPreset": { "type": "string", "enum": ["cargo_check", "cargo_test", "flutter_analyze", "dart_analyze", "tsc", "pytest", "dotnet_build", "go_vet", "go_test", "mvn_compile", "gradle_compile", "javac", "python_compile", "python_unittest"], "description": "Optional checker preset when verify='check' (auto-detected if omitted)" },
                        "checkTimeoutSecs": { "type": "integer", "description": "Optional timeout in seconds for verify='check' (default: 60)" },
                        "verifySyntax": { "type": "boolean", "description": "Legacy boolean alias for verify='syntax'/'none' (default: true)" },
                        "dryRun": { "type": "boolean", "description": "Validate and return a unified diff preview without writing to disk (default: false)" }
                    },
                    "required": ["filePath", "symbolName", "newSource"]
                }
            },
            {
                "name": "storm_create_file",
                "annotations": write_tx,
                "description": "Transactional File Creator: creates a new file (and any missing parent directories within workspace root) with Tree-Sitter AST check, optional `verify='check'` gate, `dryRun` preview, and full `storm_undo` support (undo deletes the created file).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "filePath": { "type": "string", "description": "Workspace-relative path for the new file (`path` also accepted as an alias)" },
                        "content": { "type": "string", "description": "Full text content to write" },
                        "overwrite": { "type": "boolean", "description": "Allow replacing an existing file (default: false)" },
                        "verify": { "type": "string", "enum": ["syntax", "check", "none"], "description": "Verification gate: 'syntax' (default), 'check', or 'none'" },
                        "checkPreset": { "type": "string", "enum": ["cargo_check", "cargo_test", "flutter_analyze", "dart_analyze", "tsc", "pytest", "dotnet_build", "go_vet", "go_test", "mvn_compile", "gradle_compile", "javac", "python_compile", "python_unittest"] },
                        "checkTimeoutSecs": { "type": "integer" },
                        "dryRun": { "type": "boolean", "description": "Validate and return a unified diff preview without creating the file (default: false)" }
                    },
                    "required": ["filePath", "content"]
                }
            },
            {
                "name": "storm_delete_file",
                "annotations": write_tx,
                "description": "Transactional File Deleter: snapshots file contents into the session journal before deleting, supports optional `verify='check'` rollback gate, `dryRun` preview, and full `storm_undo` restoration.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "filePath": { "type": "string", "description": "Workspace-relative path of the file to delete" },
                        "verify": { "type": "string", "enum": ["syntax", "check", "none"], "description": "Verification gate ('none' default for delete; pass 'check' to run compiler gate and restore on failure)" },
                        "checkPreset": { "type": "string", "enum": ["cargo_check", "cargo_test", "flutter_analyze", "dart_analyze", "tsc", "pytest", "dotnet_build", "go_vet", "go_test", "mvn_compile", "gradle_compile", "javac", "python_compile", "python_unittest"] },
                        "checkTimeoutSecs": { "type": "integer" },
                        "dryRun": { "type": "boolean", "description": "Preview deletion diff without removing the file (default: false)" }
                    },
                    "required": ["filePath"]
                }
            },
            {
                "name": "storm_rename_file",
                "annotations": write_tx,
                "description": "Transactional File Renamer/Mover: moves a file within the workspace root atomically, supports optional `verify='check'` rollback gate, `dryRun` preview, and full `storm_undo` restoration of the original path.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "fromPath": { "type": "string", "description": "Workspace-relative source file path" },
                        "toPath": { "type": "string", "description": "Workspace-relative destination file path" },
                        "overwrite": { "type": "boolean", "description": "Allow replacing an existing destination file (default: false)" },
                        "verify": { "type": "string", "enum": ["syntax", "check", "none"], "description": "Verification gate ('none' default for rename; pass 'check' to run compiler gate and revert on failure)" },
                        "checkPreset": { "type": "string", "enum": ["cargo_check", "cargo_test", "flutter_analyze", "dart_analyze", "tsc", "pytest", "dotnet_build", "go_vet", "go_test", "mvn_compile", "gradle_compile", "javac", "python_compile", "python_unittest"] },
                        "checkTimeoutSecs": { "type": "integer" },
                        "dryRun": { "type": "boolean", "description": "Validate and preview rename without touching disk (default: false)" }
                    },
                    "required": ["fromPath", "toPath"]
                }
            },
            {
                "name": "storm_git_context_pack",
                "annotations": ro_local,
                "description": "Git-Aware Multi-Seed Context Packer: inspects `git status --porcelain` for modified source files and packs them with fair-share seed budgeting plus direct 1-hop dependency neighbours (`hopCap=3` default) strictly within `budgetTokens`.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "budgetTokens": { "type": "integer", "description": "Maximum token budget (default: 6000)" },
                        "hopCap": { "type": "integer", "description": "Max direct 1-hop dependency neighbours to pack as signatures (default: 3; set 0 for modified files only)" },
                        "seedFull": { "type": "string", "description": "Seed rendering mode: 'first' (default, first modified file full, rest signatures) or 'all'" },
                        "excludeTests": { "type": "boolean", "description": "Exclude test files from packed neighbour slices (modified files are always kept; default: false)" }
                    }
                }
            },
            {
                "name": "storm_edit_batch",
                "annotations": write_tx,
                "description": "All-or-Nothing Multi-File Atomic Editor with incremental repair plans. Use action=preview to create a short-lived plan, action=repair to replace one zero-based operation, and action=commit with planId to revalidate and atomically apply the complete batch. Plans are invalidated if any target file changes.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["preview", "repair", "commit"], "description": "preview stores an in-memory repair plan; repair replaces one operation; commit revalidates and applies the entire batch (default: commit)" },
                        "planId": { "type": "string", "description": "Plan identifier returned by preview; required for repair and plan-based commit" },
                        "includeDiff": { "type": "boolean", "description": "Include full unified diffs in preview output (default: false; omitted to minimize model context)" },
                        "operationId": { "type": "integer", "minimum": 0, "description": "Zero-based operation index to repair" },
                        "newText": { "type": "string", "description": "Optional replacement text; action=repair requires at least one of newText, oldText, or filePath" },
                        "oldText": { "type": "string", "description": "Optional corrected oldText anchor for the selected operation; used with action=repair" },
                        "filePath": { "type": "string", "description": "Optional corrected workspace-relative target path for the selected operation; used with action=repair" },
                        "edits": {
                            "type": "array",
                            "description": "Ordered list of atomic file edits to commit together",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "filePath": { "type": "string" },
                                    "oldText": { "type": "string" },
                                    "newText": { "type": "string" }
                                },
                                "required": ["filePath", "oldText", "newText"]
                            }
                        },
                        "verify": { "type": "string", "enum": ["syntax", "check", "none"], "description": "Verification gate: 'syntax' (default), 'check' (AST + compiler rollback gate), or 'none'" },
                        "checkPreset": { "type": "string", "enum": ["cargo_check", "cargo_test", "flutter_analyze", "dart_analyze", "tsc", "pytest", "dotnet_build", "go_vet", "go_test", "mvn_compile", "gradle_compile", "javac", "python_compile", "python_unittest"], "description": "Optional checker preset when verify='check' (auto-detected if omitted)" },
                        "checkTimeoutSecs": { "type": "integer", "description": "Optional timeout in seconds for verify='check' (default: 60)" },
                        "verifySyntax": { "type": "boolean", "description": "Legacy boolean alias for verify='syntax'/'none' (default: true)" },
                        "dryRun": { "type": "boolean", "description": "Validate all edits and return unified diffs without writing to disk (default: false)" }
                    },
                }
            },
            {
                "name": "storm_undo",
                "annotations": write_tx,
                "description": "Atomically reverts the latest committed edit, create, delete, rename, or batch transaction (or a specific `txId`) from the session edit journal.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "txId": { "type": "string", "description": "Optional transaction ID (e.g. 'tx-0001'); omits to undo the most recent committed transaction" }
                    }
                }
            },
            {
                "name": "storm_verify_syntax",
                "annotations": ro_local,
                "description": "Runs native Tree-Sitter AST syntax validation (11 programming languages) plus structural validation for JSON/ARB, XML/Plist config files (Info.plist, AndroidManifest.xml, .csproj), CSS, and HTML (including inline `<script>` JS via Tree-Sitter and inline `<style>` CSS) on a single file or the entire workspace.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "filePath": { "type": "string", "description": "Optional single file path; omit to validate the entire workspace" }
                    }
                }
            },
            {
                "name": "storm_spectral_audit",
                "annotations": ro_local,
                "description": "Runs Spectral Graph Theory audit: Normalized Graph Laplacian Fiedler Vector (lambda_2), PageRank pillars, Kleinberg HITS (Hubs, Authorities, God-File anomalies), and Shannon Coupling Entropy.",
                "inputSchema": { "type": "object", "properties": {} }
            },
            {
                "name": "storm_katz_risk",
                "annotations": ro_local,
                "description": "Computes cascading multi-hop blast-radius risk using convergent Neumann-series Katz Centrality with automatic spectral-radius attenuation.",
                "inputSchema": { "type": "object", "properties": {} }
            },
            {
                "name": "storm_semantic_clones",
                "annotations": ro_local,
                "description": "Detects hidden semantic code clones using Johnson-Lindenstrauss 64-D Rademacher Random Projections and TF-IDF cosine similarity. Pairwise work is capped at 250,000 comparisons; the report exposes comparisons_evaluated and truncated so callers can detect partial analysis.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "threshold": { "type": "number", "description": "Cosine similarity threshold in [0.1, 0.99] (default: 0.72)" },
                        "maxPairs": { "type": "integer", "description": "Maximum clone pairs to return (default: 20)" }
                    }
                }
            },
            {
                "name": "storm_run_check",
                "annotations": exec_check,
                "description": "Runs a timeout-guarded compiler or linter check (`cargo`, `flutter`, `dart`, `tsc`, `pytest`, `dotnet`, `go`, `mvn`, `gradle`, `javac`, `python_compile`, `python_unittest`) with 1 MiB output bounds.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "preset": { "type": "string", "enum": ["cargo_check", "cargo_test", "flutter_analyze", "dart_analyze", "tsc", "pytest", "dotnet_build", "go_vet", "go_test", "mvn_compile", "gradle_compile", "javac", "python_compile", "python_unittest"] },
                        "timeoutSecs": { "type": "integer", "description": "Hard wall-clock timeout in seconds (default: 60)" }
                    },
                    "required": ["preset"]
                }
            },
            {
                "name": "storm_set_workspace",
                "annotations": state_safe,
                "description": "Switches the active workspace root directory and refreshes the Tree-Sitter AST index.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Absolute path to the new workspace root" }
                    },
                    "required": ["path"]
                }
            }
        ]
    })
}

pub fn resource_definitions() -> Value {
    json!({
        "resources": [
            {
                "uri": "storm://workspace/summary",
                "name": "StormMCP Workspace Summary",
                "description": "Live indexed file count, language breakdown, and active workspace root",
                "mimeType": "application/json"
            }
        ]
    })
}

pub fn prompt_definitions() -> Value {
    json!({
        "prompts": [
            {
                "name": "storm_safe_refactor",
                "description": "Pack optimal context with Personalized PageRank, check Katz blast risk, apply atomic symbol/multi-file edits with verify='check', and undo safely if needed.",
                "arguments": [
                    { "name": "targetFile", "description": "Target file to refactor", "required": true }
                ]
            }
        ]
    })
}
