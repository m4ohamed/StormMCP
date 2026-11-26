use serde::{Deserialize, Serialize};
use std::path::Path;
use tree_sitter::{Language, Node, Parser};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SupportedLang {
    Rust,
    TypeScript,
    Tsx,
    Python,
    Cpp,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AstSymbol {
    pub name: String,
    pub kind: String,
    pub start_line: usize,
    pub end_line: usize,
    pub signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyntaxIssue {
    pub kind: String,
    pub line: usize,
    pub column: usize,
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedFile {
    pub language: SupportedLang,
    pub symbols: Vec<AstSymbol>,
    pub imports: Vec<String>,
    pub syntax_errors: Vec<SyntaxIssue>,
}

impl SupportedLang {
    pub fn from_path(path: &Path) -> Self {
        match path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref()
        {
            Some("rs") => Self::Rust,
            Some("ts") | Some("mts") | Some("cts") => Self::TypeScript,
            Some("tsx") | Some("jsx") | Some("js") => Self::Tsx,
            Some("py") => Self::Python,
            Some("c") | Some("h") | Some("cc") | Some("cpp") | Some("cxx") | Some("hpp") => {
                Self::Cpp
            }
            _ => Self::Unknown,
        }
    }

    pub fn ts_language(self) -> Option<Language> {
        match self {
            Self::Rust => Some(tree_sitter_rust::LANGUAGE.into()),
            Self::TypeScript => Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
            Self::Tsx => Some(tree_sitter_typescript::LANGUAGE_TSX.into()),
            Self::Python => Some(tree_sitter_python::LANGUAGE.into()),
            Self::Cpp => Some(tree_sitter_cpp::LANGUAGE.into()),
            Self::Unknown => None,
        }
    }
}

/// Parses any supported source file using native Tree-Sitter grammars,
/// extracting AST symbols, compact signatures, imports, and exact syntax errors.
pub fn parse_source(path: &Path, source: &str) -> ParsedFile {
    let lang = SupportedLang::from_path(path);
    let Some(ts_lang) = lang.ts_language() else {
        return ParsedFile {
            language: SupportedLang::Unknown,
            symbols: Vec::new(),
            imports: Vec::new(),
            syntax_errors: Vec::new(),
        };
    };

    let mut parser = Parser::new();
    if parser.set_language(&ts_lang).is_err() {
        return ParsedFile {
            language: lang,
            symbols: Vec::new(),
            imports: Vec::new(),
            syntax_errors: Vec::new(),
        };
    }

    let Some(tree) = parser.parse(source, None) else {
        return ParsedFile {
            language: lang,
            symbols: Vec::new(),
            imports: Vec::new(),
            syntax_errors: Vec::new(),
        };
    };

    let bytes = source.as_bytes();
    let mut symbols = Vec::new();
    let mut imports = Vec::new();
    let mut syntax_errors = Vec::new();

    walk_node(
        tree.root_node(),
        bytes,
        lang,
        &mut symbols,
        &mut imports,
        &mut syntax_errors,
    );

    ParsedFile {
        language: lang,
        symbols,
        imports,
        syntax_errors,
    }
}

/// Renders a high-density signature outline for Token-Budgeted Context Packing.
pub fn render_compact_signatures(parsed: &ParsedFile) -> String {
    let mut out = String::new();
    for imp in parsed.imports.iter().take(15) {
        out.push_str(imp);
        out.push('\n');
    }
    for sym in &parsed.symbols {
        out.push_str(&format!(
            "[L{}-L{}] {} {}\n",
            sym.start_line, sym.end_line, sym.kind, sym.signature
        ));
    }
    out
}

fn walk_node(
    node: Node,
    bytes: &[u8],
    lang: SupportedLang,
    symbols: &mut Vec<AstSymbol>,
    imports: &mut Vec<String>,
    errors: &mut Vec<SyntaxIssue>,
) {
    let kind = node.kind();

    if node.is_error() || node.is_missing() {
        let start = node.start_position();
        let snippet = node
            .utf8_text(bytes)
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(80)
            .collect();
        errors.push(SyntaxIssue {
            kind: if node.is_missing() {
                format!("MISSING {}", kind)
            } else {
                "SYNTAX_ERROR".to_string()
            },
            line: start.row + 1,
            column: start.column + 1,
            snippet,
        });
    }

    let is_import = matches!(
        (lang, kind),
        (SupportedLang::Rust, "use_declaration" | "mod_item")
            | (
                SupportedLang::TypeScript | SupportedLang::Tsx,
                "import_statement"
            )
            | (
                SupportedLang::Python,
                "import_statement" | "import_from_statement"
            )
            | (SupportedLang::Cpp, "preproc_include")
    );
    if is_import {
        if let Ok(text) = node.utf8_text(bytes) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                imports.push(trimmed.to_string());
            }
        }
    }

    let symbol_kind = match (lang, kind) {
        (SupportedLang::Rust, "function_item") => Some("fn"),
        (SupportedLang::Rust, "struct_item") => Some("struct"),
        (SupportedLang::Rust, "enum_item") => Some("enum"),
        (SupportedLang::Rust, "trait_item") => Some("trait"),
        (SupportedLang::Rust, "impl_item") => Some("impl"),
        (SupportedLang::TypeScript | SupportedLang::Tsx, "function_declaration") => Some("fn"),
        (SupportedLang::TypeScript | SupportedLang::Tsx, "class_declaration") => Some("class"),
        (SupportedLang::TypeScript | SupportedLang::Tsx, "interface_declaration") => {
            Some("interface")
        }
        (SupportedLang::TypeScript | SupportedLang::Tsx, "method_definition") => Some("method"),
        (SupportedLang::Python, "function_definition") => Some("def"),
        (SupportedLang::Python, "class_definition") => Some("class"),
        (SupportedLang::Cpp, "function_definition") => Some("fn"),
        (SupportedLang::Cpp, "class_specifier" | "struct_specifier") => Some("class"),
        _ => None,
    };

    if let Some(skind) = symbol_kind {
        let name = extract_symbol_name(node, bytes).unwrap_or_else(|| "<anonymous>".to_string());
        let first_line = node
            .utf8_text(bytes)
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .chars()
            .take(140)
            .collect();
        symbols.push(AstSymbol {
            name,
            kind: skind.to_string(),
            start_line: node.start_position().row + 1,
            end_line: node.end_position().row + 1,
            signature: first_line,
        });
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk_node(child, bytes, lang, symbols, imports, errors);
    }
}

fn extract_symbol_name(node: Node, bytes: &[u8]) -> Option<String> {
    if let Some(name_node) = node.child_by_field_name("name") {
        if let Ok(t) = name_node.utf8_text(bytes) {
            return Some(t.trim().to_string());
        }
    }
    if let Some(type_node) = node.child_by_field_name("type") {
        if let Ok(t) = type_node.utf8_text(bytes) {
            return Some(t.trim().to_string());
        }
    }
    if let Some(decl) = node.child_by_field_name("declarator") {
        if let Ok(t) = decl.utf8_text(bytes) {
            return Some(t.split('(').next().unwrap_or(t).trim().to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rust_symbols_and_detects_syntax_error() {
        let ok_src = "use std::io;\npub struct Engine {}\npub fn run_engine() -> bool { true }\n";
        let parsed = parse_source(Path::new("src/engine.rs"), ok_src);
        assert_eq!(parsed.language, SupportedLang::Rust);
        assert!(parsed.syntax_errors.is_empty());
        assert!(parsed.symbols.iter().any(|s| s.name == "Engine"));
        assert!(parsed.symbols.iter().any(|s| s.name == "run_engine"));

        let bad_src = "pub fn broken( { let x = ; }";
        let bad = parse_source(Path::new("src/bad.rs"), bad_src);
        assert!(!bad.syntax_errors.is_empty());
    }

    #[test]
    fn parses_typescript_and_python() {
        let ts = "import { x } from './y';\nexport interface Config { port: number; }\nexport function start() {}\n";
        let p_ts = parse_source(Path::new("app.ts"), ts);
        assert!(p_ts.syntax_errors.is_empty());
        assert!(p_ts.symbols.iter().any(|s| s.name == "Config"));

        let py = "import os\nclass Agent:\n    def run(self):\n        return 1\n";
        let p_py = parse_source(Path::new("agent.py"), py);
        assert!(p_py.syntax_errors.is_empty());
        assert!(p_py.symbols.iter().any(|s| s.name == "Agent"));
    }
}
