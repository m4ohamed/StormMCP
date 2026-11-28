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

    json!({
        "tools": [
            {
                "name": "storm_workspace_map",
                "annotations": ro_local,
                "description": "Compact overview of indexed files, detected languages (Rust, Dart, TS/TSX, JS, Python, C/C++), symbol counts, read errors, and syntax health across the workspace.",
                "inputSchema": { "type": "object", "properties": {} }
            },
            {
                "name": "storm_pack_context",
                "annotations": ro_local,
                "description": "Token-Budgeted Context Packer: runs Personalized PageRank seeded at a target file and solves a value-density Knapsack to pack the target file + highest-relevance neighbor AST signatures strictly within `budgetTokens`.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "targetFile": { "type": "string", "description": "Workspace-relative path to the file you are about to edit or understand" },
                        "budgetTokens": { "type": "integer", "description": "Maximum estimated token budget (default: 4000)" }
                    },
                    "required": ["targetFile"]
                }
            },
            {
                "name": "storm_ast_symbols",
                "annotations": ro_local,
                "description": "Extracts native Tree-Sitter AST symbols, signatures, line ranges, byte spans, imports, and syntax errors for a file.",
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
                "description": "Searches native Tree-Sitter AST symbols across all indexed files by substring or exact name.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Symbol name or substring to match" },
                        "kind": { "type": "string", "description": "Optional kind filter (fn, struct, enum, trait, impl, class, mixin, extension, interface, method, def)" }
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
                "description": "Transactional AST-Verified Single-File Editor: validates unique match, compares Tree-Sitter syntax error signatures BEFORE writing, and commits atomically via temp file + fsync + rename.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "filePath": { "type": "string" },
                        "oldText": { "type": "string", "description": "Exact unique snippet to replace" },
                        "newText": { "type": "string", "description": "Replacement snippet" },
                        "verifySyntax": { "type": "boolean", "description": "Enforce Tree-Sitter AST rollback guard (default: true)" }
                    },
                    "required": ["filePath", "oldText", "newText"]
                }
            },
            {
                "name": "storm_edit_symbol",
                "annotations": write_tx,
                "description": "Surgical AST Symbol Editor: replaces a unique function, struct, class, or impl block by symbol name using exact Tree-Sitter byte spans — no fragile oldText copy-paste — with atomic fsync+rename and automatic syntax rollback.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "filePath": { "type": "string" },
                        "symbolName": { "type": "string", "description": "Exact symbol name to replace" },
                        "newSource": { "type": "string", "description": "Complete replacement source for that symbol" },
                        "verifySyntax": { "type": "boolean", "description": "Enforce Tree-Sitter AST rollback guard (default: true)" }
                    },
                    "required": ["filePath", "symbolName", "newSource"]
                }
            },
            {
                "name": "storm_git_context_pack",
                "annotations": ro_local,
                "description": "Git-Aware Multi-Seed Context Packer: inspects `git status --porcelain` for modified source files, seeds Personalized PageRank across all changed files, and packs the optimal PR/debug context strictly within `budgetTokens`.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "budgetTokens": { "type": "integer", "description": "Maximum token budget (default: 6000)" }
                    }
                }
            },
            {
                "name": "storm_edit_batch",
                "annotations": write_tx,
                "description": "All-or-Nothing Multi-File Atomic Editor: validates all edits and Tree-Sitter AST syntax across every file in memory BEFORE writing; rolls back ALL files if any single edit fails.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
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
                        "verifySyntax": { "type": "boolean", "description": "Enforce Tree-Sitter AST All-or-Nothing guard (default: true)" }
                    },
                    "required": ["edits"]
                }
            },
            {
                "name": "storm_verify_syntax",
                "annotations": ro_local,
                "description": "Runs native Tree-Sitter AST syntax validation on a single file or the entire workspace.",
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
                "description": "Detects hidden semantic code clones using Johnson-Lindenstrauss 64-D Rademacher Random Projections, TF-IDF weighting, and a Gram cosine similarity matrix.",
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
                "annotations": ro_local,
                "description": "Runs a timeout-guarded compiler or linter check (`cargo`, `dart`, `tsc`, `pytest`) with 1 MiB output bounds.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "preset": { "type": "string", "enum": ["cargo_check", "cargo_test", "dart_analyze", "tsc", "pytest"] },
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
                "description": "Pack optimal context with Personalized PageRank, check Katz blast risk, apply atomic symbol/multi-file AST edits, and verify with compiler checks.",
                "arguments": [
                    { "name": "targetFile", "description": "Target file to refactor", "required": true }
                ]
            }
        ]
    })
}
