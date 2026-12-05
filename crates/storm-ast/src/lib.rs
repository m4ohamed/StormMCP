use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::path::Path;
use tree_sitter::{Language, Node, Parser};

const MAX_AST_WALK_DEPTH: usize = 256;

thread_local! {
    static THREAD_PARSER: RefCell<Parser> = RefCell::new(Parser::new());
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SupportedLang {
    Rust,
    Dart,
    TypeScript,
    Tsx,
    JavaScript,
    Python,
    Cpp,
    CSharp,
    Kotlin,
    Java,
    Go,
    Hlsl,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AstSymbol {
    pub name: String,
    pub qualified_name: String,
    pub kind: String,
    pub start_line: usize,
    pub end_line: usize,
    pub start_byte: usize,
    pub end_byte: usize,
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
            Some("dart") => Self::Dart,
            Some("ts") | Some("mts") | Some("cts") => Self::TypeScript,
            Some("tsx") => Self::Tsx,
            Some("js") | Some("mjs") | Some("cjs") | Some("jsx") => Self::JavaScript,
            Some("py") => Self::Python,
            Some("c") | Some("h") | Some("cc") | Some("cpp") | Some("cxx") | Some("hpp") => {
                Self::Cpp
            }
            Some("cs") => Self::CSharp,
            Some("kt") | Some("kts") => Self::Kotlin,
            Some("java") => Self::Java,
            Some("go") => Self::Go,
            Some("hlsl")
            | Some("hlsli")
            | Some("cginc")
            | Some("shader")
            | Some("compute")
            | Some("usf")
            | Some("ush") => Self::Hlsl,
            _ => Self::Unknown,
        }
    }

    pub fn ts_language(self) -> Option<Language> {
        match self {
            Self::Rust => Some(tree_sitter_rust::LANGUAGE.into()),
            Self::Dart => Some(tree_sitter_dart::LANGUAGE.into()),
            Self::TypeScript => Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
            Self::Tsx => Some(tree_sitter_typescript::LANGUAGE_TSX.into()),
            Self::JavaScript => Some(tree_sitter_javascript::LANGUAGE.into()),
            Self::Python => Some(tree_sitter_python::LANGUAGE.into()),
            Self::Cpp => Some(tree_sitter_cpp::LANGUAGE.into()),
            Self::CSharp => Some(tree_sitter_c_sharp::LANGUAGE.into()),
            Self::Kotlin => Some(tree_sitter_kotlin_ng::LANGUAGE.into()),
            Self::Java => Some(tree_sitter_java::LANGUAGE.into()),
            Self::Go => Some(tree_sitter_go::LANGUAGE.into()),
            Self::Hlsl => Some(tree_sitter_hlsl::LANGUAGE_HLSL.into()),
            Self::Unknown => None,
        }
    }

    fn scope_separator(self) -> &'static str {
        match self {
            Self::Rust | Self::Cpp | Self::Hlsl => "::",
            _ => ".",
        }
    }
}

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

    THREAD_PARSER.with(|cell| {
        let mut parser = cell.borrow_mut();
        parser.reset();
        if let Err(err) = parser.set_language(&ts_lang) {
            return ParsedFile {
                language: lang,
                symbols: Vec::new(),
                imports: Vec::new(),
                syntax_errors: vec![SyntaxIssue {
                    kind: "LANGUAGE_ABI_ERROR".to_string(),
                    line: 1,
                    column: 1,
                    snippet: err.to_string(),
                }],
            };
        }

        // Unity `.shader` (ShaderLab) files embed HLSL/CG code inside HLSLPROGRAM/CGPROGRAM
        // blocks. Parse each embedded block with accurate line and byte offsets so outer
        // ShaderLab directives do not produce false HLSL syntax errors.
        if lang == SupportedLang::Hlsl
            && path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("shader"))
                .unwrap_or(false)
        {
            let blocks = extract_shaderlab_hlsl_blocks(source);
            if !blocks.is_empty() {
                let mut symbols = Vec::new();
                let mut imports = Vec::new();
                let mut syntax_errors = Vec::new();
                for (byte_offset, line_offset, slice) in blocks {
                    if let Some(tree) = parser.parse(slice, None) {
                        let mut scope_stack = Vec::new();
                        let mut block_syms = Vec::new();
                        let mut block_errs = Vec::new();
                        walk_node(
                            tree.root_node(),
                            slice.as_bytes(),
                            lang,
                            &mut scope_stack,
                            &mut block_syms,
                            &mut imports,
                            &mut block_errs,
                            0,
                        );
                        for mut sym in block_syms {
                            sym.start_line += line_offset;
                            sym.end_line += line_offset;
                            sym.start_byte += byte_offset;
                            sym.end_byte += byte_offset;
                            symbols.push(sym);
                        }
                        for mut err in block_errs {
                            err.line += line_offset;
                            syntax_errors.push(err);
                        }
                    }
                }
                return ParsedFile {
                    language: lang,
                    symbols,
                    imports,
                    syntax_errors,
                };
            }
            if is_shaderlab_document(source) {
                return ParsedFile {
                    language: lang,
                    symbols: Vec::new(),
                    imports: Vec::new(),
                    syntax_errors: Vec::new(),
                };
            }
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
        let mut scope_stack = Vec::new();

        walk_node(
            tree.root_node(),
            bytes,
            lang,
            &mut scope_stack,
            &mut symbols,
            &mut imports,
            &mut syntax_errors,
            0,
        );

        ParsedFile {
            language: lang,
            symbols,
            imports,
            syntax_errors,
        }
    })
}

fn starts_with_shaderlab_marker(trimmed: &str, marker: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix(marker) else {
        return false;
    };
    rest.is_empty()
        || rest.starts_with(char::is_whitespace)
        || rest.starts_with("//")
        || rest.starts_with("/*")
}

fn is_shaderlab_document(source: &str) -> bool {
    source.lines().any(|line| {
        let t = line.trim();
        t.starts_with("Shader \"")
            || starts_with_shaderlab_marker(t, "SubShader")
            || starts_with_shaderlab_marker(t, "Properties")
            || starts_with_shaderlab_marker(t, "Fallback")
            || starts_with_shaderlab_marker(t, "CustomEditor")
            || starts_with_shaderlab_marker(t, "GLSLPROGRAM")
    })
}

/// Extracts `(byte_offset, zero_based_line_offset, slice)` for embedded HLSL/CG blocks
/// inside Unity ShaderLab `.shader` files (`HLSLPROGRAM`..`ENDHLSL`, `HLSLINCLUDE`..`ENDHLSL`,
/// `CGPROGRAM`..`ENDCG`, `CGINCLUDE`..`ENDCG`).
fn extract_shaderlab_hlsl_blocks(source: &str) -> Vec<(usize, usize, &str)> {
    let mut blocks = Vec::new();
    let mut offset = 0usize;
    let mut active_start: Option<(usize, usize, &'static str)> = None;

    for (line_idx, raw_line) in source.split_inclusive('\n').enumerate() {
        let trimmed = raw_line.trim();
        let next_offset = offset + raw_line.len();
        if let Some((start_byte, start_line, end_marker)) = active_start {
            if starts_with_shaderlab_marker(trimmed, end_marker) {
                if offset > start_byte {
                    blocks.push((start_byte, start_line, &source[start_byte..offset]));
                }
                active_start = None;
            }
        } else if starts_with_shaderlab_marker(trimmed, "HLSLPROGRAM")
            || starts_with_shaderlab_marker(trimmed, "HLSLINCLUDE")
        {
            active_start = Some((next_offset, line_idx + 1, "ENDHLSL"));
        } else if starts_with_shaderlab_marker(trimmed, "CGPROGRAM")
            || starts_with_shaderlab_marker(trimmed, "CGINCLUDE")
        {
            active_start = Some((next_offset, line_idx + 1, "ENDCG"));
        }
        offset = next_offset;
    }

    blocks
}

pub fn find_unique_symbol(
    path: &Path,
    source: &str,
    symbol_name: &str,
) -> Result<AstSymbol, String> {
    find_symbol_resolved(path, source, symbol_name, None, None)
}

/// Resolves a symbol by plain name or qualified path (`Class.Method`, `Namespace.Class.Method`,
/// `MyStruct::method`), optionally disambiguating overloads or duplicates via `kind_filter`
/// and 1-indexed `line_hint`.
pub fn find_symbol_resolved(
    path: &Path,
    source: &str,
    symbol_name: &str,
    kind_filter: Option<&str>,
    line_hint: Option<usize>,
) -> Result<AstSymbol, String> {
    let parsed = parse_source(path, source);
    let query_norm = normalize_qualified_path(symbol_name);
    let is_qualified_query = query_norm.contains('.');

    let base_candidates: Vec<AstSymbol> = parsed
        .symbols
        .into_iter()
        .filter(|s| kind_filter.map(|k| s.kind == k).unwrap_or(true))
        .collect();

    let mut matches: Vec<AstSymbol> = if is_qualified_query {
        let exact: Vec<AstSymbol> = base_candidates
            .iter()
            .filter(|s| normalize_qualified_path(&s.qualified_name) == query_norm)
            .cloned()
            .collect();
        if !exact.is_empty() {
            exact
        } else {
            let suffix = format!(".{}", query_norm);
            base_candidates
                .into_iter()
                .filter(|s| normalize_qualified_path(&s.qualified_name).ends_with(&suffix))
                .collect()
        }
    } else {
        base_candidates
            .into_iter()
            .filter(|s| s.name == symbol_name)
            .collect()
    };

    if matches.len() > 1 {
        if let Some(hint) = line_hint {
            let containing: Vec<AstSymbol> = matches
                .iter()
                .filter(|s| hint >= s.start_line && hint <= s.end_line)
                .cloned()
                .collect();
            if containing.len() == 1 {
                matches = containing;
            } else {
                let near: Vec<AstSymbol> = matches
                    .iter()
                    .filter(|s| s.start_line.abs_diff(hint) <= 2)
                    .cloned()
                    .collect();
                if near.len() == 1 {
                    matches = near;
                }
            }
        }
    }

    match matches.len() {
        0 => Err(format!(
            "Symbol '{}' not found in '{}'",
            symbol_name,
            path.display()
        )),
        1 => Ok(matches.into_iter().next().unwrap()),
        n => {
            let hints: Vec<String> = matches
                .iter()
                .take(5)
                .map(|s| format!("{} ({} L{})", s.qualified_name, s.kind, s.start_line))
                .collect();
            Err(format!(
                "Ambiguous symbol '{}': matched {} declarations in '{}' [{}]. Pass a qualified path (e.g. 'Class.Method' or 'Struct::fn'), 'symbolKind', or 'lineHint'.",
                symbol_name,
                n,
                path.display(),
                hints.join(", ")
            ))
        }
    }
}

fn normalize_qualified_path(raw: &str) -> String {
    raw.trim().replace("::", ".")
}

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

fn scope_container_name(node: Node, bytes: &[u8], lang: SupportedLang) -> Option<String> {
    let kind = node.kind();
    let is_container = match (lang, kind) {
        (SupportedLang::Rust, "mod_item") => node.child_by_field_name("body").is_some(),
        (
            SupportedLang::Rust,
            "struct_item" | "enum_item" | "trait_item" | "impl_item",
        ) => true,
        (
            SupportedLang::CSharp,
            "namespace_declaration"
            | "file_scoped_namespace_declaration"
            | "class_declaration"
            | "struct_declaration"
            | "interface_declaration"
            | "record_declaration"
            | "enum_declaration",
        ) => true,
        (
            SupportedLang::Dart,
            "class_definition"
            | "class_declaration"
            | "mixin_declaration"
            | "extension_declaration",
        ) => true,
        (
            SupportedLang::TypeScript | SupportedLang::Tsx | SupportedLang::JavaScript,
            "class_declaration" | "interface_declaration",
        ) => true,
        (SupportedLang::Python, "class_definition") => true,
        (
            SupportedLang::Cpp,
            "namespace_definition" | "class_specifier" | "struct_specifier",
        ) => true,
        (
            SupportedLang::Kotlin,
            "class_declaration" | "object_declaration" | "companion_object",
        ) => true,
        (
            SupportedLang::Java,
            "class_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "record_declaration"
            | "annotation_type_declaration",
        ) => true,
        (
            SupportedLang::Hlsl,
            "namespace_definition" | "class_specifier" | "struct_specifier" | "cbuffer_specifier",
        ) => true,
        _ => false,
    };
    if !is_container {
        return None;
    }
    if lang == SupportedLang::Kotlin && kind == "companion_object" {
        return Some(
            extract_symbol_name(node, bytes)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Companion".to_string()),
        );
    }
    let raw = extract_symbol_name(node, bytes)?;
    // Strip generic parameters (e.g. `MyStruct<T>` -> `MyStruct`) for clean qualified paths.
    let cleaned = raw.split('<').next().unwrap_or(&raw).trim();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.to_string())
    }
}

fn extract_go_receiver_type(node: Node, bytes: &[u8]) -> Option<String> {
    let recv = node.child_by_field_name("receiver")?;
    find_first_type_identifier(recv, bytes, 4)
}

fn find_first_type_identifier(node: Node, bytes: &[u8], depth: usize) -> Option<String> {
    if node.kind() == "type_identifier" {
        if let Ok(t) = node.utf8_text(bytes) {
            let trimmed = t.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    if depth == 0 {
        return None;
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if let Some(found) = find_first_type_identifier(child, bytes, depth - 1) {
            return Some(found);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn walk_node(
    node: Node,
    bytes: &[u8],
    lang: SupportedLang,
    scope_stack: &mut Vec<String>,
    symbols: &mut Vec<AstSymbol>,
    imports: &mut Vec<String>,
    errors: &mut Vec<SyntaxIssue>,
    depth: usize,
) {
    if depth >= MAX_AST_WALK_DEPTH {
        return;
    }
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

    // A Rust `mod_item` refers to another file only in its declaration form (`mod foo;`).
    // An inline module (`mod tests { ... }`) has a body: its text is not an import, and
    // dumping it here inflates compact signatures and fabricates dependency-graph edges.
    let is_rust_mod_decl = lang == SupportedLang::Rust
        && kind == "mod_item"
        && node.child_by_field_name("body").is_none();

    let is_import = is_rust_mod_decl
        || matches!(
            (lang, kind),
            (SupportedLang::Rust, "use_declaration")
                | (SupportedLang::Dart, "import_or_export" | "part_directive")
                | (
                    SupportedLang::TypeScript | SupportedLang::Tsx | SupportedLang::JavaScript,
                    "import_statement"
                )
                | (
                    SupportedLang::Python,
                    "import_statement" | "import_from_statement"
                )
                | (SupportedLang::Cpp, "preproc_include")
                | (SupportedLang::CSharp, "using_directive")
                | (SupportedLang::Kotlin, "import" | "import_header")
                | (SupportedLang::Java, "import_declaration")
                | (SupportedLang::Go, "import_spec")
                | (SupportedLang::Hlsl, "preproc_include")
        )
        || is_js_dynamic_or_cjs_import(node, bytes, lang);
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
        (SupportedLang::Dart, "class_definition" | "class_declaration") => Some("class"),
        (SupportedLang::Dart, "mixin_declaration") => Some("mixin"),
        (SupportedLang::Dart, "enum_declaration") => Some("enum"),
        (SupportedLang::Dart, "extension_declaration") => Some("extension"),
        (SupportedLang::Dart, "function_signature") => Some("fn"),
        (
            SupportedLang::TypeScript | SupportedLang::Tsx | SupportedLang::JavaScript,
            "function_declaration",
        ) => Some("fn"),
        (
            SupportedLang::TypeScript | SupportedLang::Tsx | SupportedLang::JavaScript,
            "class_declaration",
        ) => Some("class"),
        (SupportedLang::TypeScript | SupportedLang::Tsx, "interface_declaration") => {
            Some("interface")
        }
        (
            SupportedLang::TypeScript | SupportedLang::Tsx | SupportedLang::JavaScript,
            "method_definition",
        ) => Some("method"),
        (SupportedLang::Python, "function_definition") => Some("def"),
        (SupportedLang::Python, "class_definition") => Some("class"),
        (SupportedLang::Cpp, "function_definition") => Some("fn"),
        (SupportedLang::Cpp, "class_specifier" | "struct_specifier") => Some("class"),
        (SupportedLang::CSharp, "class_declaration") => Some("class"),
        (SupportedLang::CSharp, "struct_declaration") => Some("struct"),
        (SupportedLang::CSharp, "interface_declaration") => Some("interface"),
        (SupportedLang::CSharp, "enum_declaration") => Some("enum"),
        (SupportedLang::CSharp, "record_declaration") => Some("record"),
        (
            SupportedLang::CSharp,
            "method_declaration" | "constructor_declaration",
        ) => Some("method"),
        (SupportedLang::CSharp, "property_declaration") => Some("property"),
        (SupportedLang::Kotlin, "class_declaration") => Some("class"),
        (SupportedLang::Kotlin, "object_declaration") => Some("object"),
        (SupportedLang::Kotlin, "function_declaration") => Some("fn"),
        (SupportedLang::Java, "class_declaration") => Some("class"),
        (SupportedLang::Java, "interface_declaration") => Some("interface"),
        (SupportedLang::Java, "enum_declaration") => Some("enum"),
        (SupportedLang::Java, "record_declaration") => Some("record"),
        (SupportedLang::Java, "annotation_type_declaration") => Some("annotation"),
        (
            SupportedLang::Java,
            "method_declaration" | "constructor_declaration" | "compact_constructor_declaration",
        ) => Some("method"),
        (SupportedLang::Go, "function_declaration") => Some("fn"),
        (SupportedLang::Go, "method_declaration") => Some("method"),
        (SupportedLang::Go, "type_spec") => match node.child_by_field_name("type").map(|n| n.kind()) {
            Some("struct_type") => Some("struct"),
            Some("interface_type") => Some("interface"),
            _ => Some("type"),
        },
        (SupportedLang::Hlsl, "function_definition") => Some("fn"),
        (SupportedLang::Hlsl, "struct_specifier" | "class_specifier") => Some("struct"),
        (SupportedLang::Hlsl, "cbuffer_specifier") => Some("cbuffer"),
        (SupportedLang::Hlsl, "enum_specifier") => Some("enum"),
        _ => None,
    };

    if let Some(skind) = symbol_kind {
        let name = extract_symbol_name(node, bytes).unwrap_or_else(|| "<anonymous>".to_string());
        let sep = lang.scope_separator();
        let qualified_name = if lang == SupportedLang::Go && kind == "method_declaration" {
            if let Some(recv_ty) = extract_go_receiver_type(node, bytes) {
                format!("{}{}{}", recv_ty, sep, name)
            } else {
                name.clone()
            }
        } else if scope_stack.is_empty() {
            name.clone()
        } else {
            format!("{}{}{}", scope_stack.join(sep), sep, name)
        };
        let signature = extract_structural_signature(node, bytes);
        let (end_line, end_byte) = if lang == SupportedLang::Dart && kind == "function_signature" {
            let body_node = node
                .next_named_sibling()
                .filter(|s| s.kind() == "function_body")
                .or_else(|| {
                    node.parent()
                        .filter(|p| p.kind() == "method_signature")
                        .and_then(|p| p.next_named_sibling())
                        .filter(|s| s.kind() == "function_body")
                });
            match body_node {
                Some(body) => (body.end_position().row + 1, body.end_byte()),
                None => (node.end_position().row + 1, node.end_byte()),
            }
        } else {
            (node.end_position().row + 1, node.end_byte())
        };
        symbols.push(AstSymbol {
            name,
            qualified_name,
            kind: skind.to_string(),
            start_line: node.start_position().row + 1,
            end_line,
            start_byte: node.start_byte(),
            end_byte,
            signature,
        });
    }

    let pushed_scope = scope_container_name(node, bytes, lang);
    if let Some(ref scope) = pushed_scope {
        scope_stack.push(scope.clone());
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk_node(
            child,
            bytes,
            lang,
            scope_stack,
            symbols,
            imports,
            errors,
            depth + 1,
        );
    }

    if pushed_scope.is_some() {
        scope_stack.pop();
    }
}

/// Extracts the full structural declaration header from the AST node (spanning multiple
/// lines when generics, `where` clauses, parameters, or base interfaces wrap), stopping
/// strictly before the implementation body and normalizing whitespace to a compact single line.
fn extract_structural_signature(node: Node, bytes: &[u8]) -> String {
    let start = node.start_byte();
    let mut header_end = node.end_byte();

    if let Some(body) = node.child_by_field_name("body") {
        if body.start_byte() > start {
            header_end = body.start_byte();
        }
    } else {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if matches!(
                child.kind(),
                "block"
                    | "declaration_list"
                    | "class_body"
                    | "interface_body"
                    | "enum_body"
                    | "enum_class_body"
                    | "constructor_body"
                    | "annotation_type_body"
                    | "field_declaration_list"
                    | "enum_variant_list"
                    | "compound_statement"
                    | "function_body"
                    | "statement_block"
                    | "accessor_list"
                    | "suite"
            ) && child.start_byte() > start
            {
                header_end = child.start_byte();
                break;
            }
        }
    }

    let raw = std::str::from_utf8(&bytes[start..header_end]).unwrap_or("");
    let trimmed = if header_end == node.end_byte() {
        // Fallback when grammar has no explicit body child: stop before `{` if present.
        raw.split('{').next().unwrap_or(raw)
    } else {
        raw
    };

    let collapsed = trimmed
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let cleaned = collapsed.trim_end_matches('{').trim();
    cleaned.chars().take(260).collect()
}

fn is_js_dynamic_or_cjs_import(node: Node, bytes: &[u8], lang: SupportedLang) -> bool {
    if !matches!(
        lang,
        SupportedLang::JavaScript | SupportedLang::TypeScript | SupportedLang::Tsx
    ) {
        return false;
    }
    match node.kind() {
        "export_statement" => node.child_by_field_name("source").is_some(),
        "call_expression" => {
            let Some(func) = node.child_by_field_name("function") else {
                return false;
            };
            let func_text = func.utf8_text(bytes).unwrap_or("").trim();
            if !matches!(func_text, "require" | "import") {
                return false;
            }
            let Some(args) = node.child_by_field_name("arguments") else {
                return false;
            };
            matches!(
                args.named_child(0).map(|n| n.kind()),
                Some("string" | "template_string")
            )
        }
        _ => false,
    }
}

fn find_first_identifier(node: Node, bytes: &[u8], depth: usize) -> Option<String> {
    if matches!(
        node.kind(),
        "identifier" | "type_identifier" | "simple_identifier" | "field_identifier"
    ) {
        if let Ok(t) = node.utf8_text(bytes) {
            let trimmed = t.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    if depth == 0 {
        return None;
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if let Some(found) = find_first_identifier(child, bytes, depth - 1) {
            return Some(found);
        }
    }
    None
}

fn extract_symbol_name(node: Node, bytes: &[u8]) -> Option<String> {
    if let Some(name_node) = node.child_by_field_name("name") {
        if let Ok(t) = name_node.utf8_text(bytes) {
            return Some(t.trim().to_string());
        }
    }
    if let Some(decl) = node.child_by_field_name("declarator") {
        if let Ok(t) = decl.utf8_text(bytes) {
            let cleaned = t
                .split('(')
                .next()
                .unwrap_or(t)
                .trim()
                .trim_start_matches(['*', '&'])
                .trim();
            if !cleaned.is_empty() {
                return Some(cleaned.to_string());
            }
        }
    }
    if let Some(type_node) = node.child_by_field_name("type") {
        if let Ok(t) = type_node.utf8_text(bytes) {
            return Some(t.trim().to_string());
        }
    }
    find_first_identifier(node, bytes, 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rust_symbols_and_locates_byte_span() {
        let ok_src = "use std::io;\npub struct Engine {}\npub fn run_engine() -> bool { true }\n";
        let sym = find_unique_symbol(Path::new("src/engine.rs"), ok_src, "run_engine").unwrap();
        assert_eq!(
            &ok_src[sym.start_byte..sym.end_byte],
            "pub fn run_engine() -> bool { true }"
        );

        let bad_src = "pub fn broken( { let x = ; }";
        let bad = parse_source(Path::new("src/bad.rs"), bad_src);
        assert!(!bad.syntax_errors.is_empty());
    }

    #[test]
    fn parses_dart_and_javascript_independently() {
        let dart = "import 'package:flutter/material.dart';\nclass HomeScreen extends StatelessWidget {\n  void buildUi() {}\n}\n";
        let p_dart = parse_source(Path::new("lib/home_screen.dart"), dart);
        assert_eq!(p_dart.language, SupportedLang::Dart);
        assert!(p_dart.syntax_errors.is_empty());
        assert_eq!(p_dart.imports.len(), 1);
        assert!(p_dart.imports[0].contains("package:flutter/material.dart"));
        assert!(p_dart
            .symbols
            .iter()
            .any(|s| s.name == "HomeScreen" && s.kind == "class"));
        assert_eq!(
            p_dart
                .symbols
                .iter()
                .filter(|s| s.name == "buildUi")
                .count(),
            1
        );

        let js =
            "import { helper } from './helper.js';\nexport class Service { run() { return 1; } }\n";
        let p_js = parse_source(Path::new("src/service.js"), js);
        assert_eq!(p_js.language, SupportedLang::JavaScript);
        assert!(p_js.syntax_errors.is_empty());
        assert!(p_js.symbols.iter().any(|s| s.name == "Service"));
    }

    #[test]
    fn parses_cpp_struct_and_function_names_without_return_type_collision() {
        let cpp = "#include <vector>\nstruct Vec2 { float x; float y; };\nint add(int a, int b) { return a + b; }\n";
        let p_cpp = parse_source(Path::new("src/math.cpp"), cpp);
        assert_eq!(p_cpp.language, SupportedLang::Cpp);
        assert!(p_cpp.syntax_errors.is_empty());
        assert_eq!(p_cpp.imports.len(), 1);
        assert!(p_cpp
            .symbols
            .iter()
            .any(|s| s.name == "Vec2" && s.kind == "class"));
        assert!(p_cpp
            .symbols
            .iter()
            .any(|s| s.name == "add" && s.kind == "fn"));
        assert!(!p_cpp.symbols.iter().any(|s| s.name == "int"));
    }

    #[test]
    fn rust_inline_mod_is_not_an_import_but_a_declaration_is() {
        let src = "mod decl_only;\nmod tests {\n    use super::*;\n    fn helper() {}\n}\n";
        let parsed = parse_source(Path::new("src/lib.rs"), src);
        assert!(parsed.imports.iter().any(|i| i.trim() == "mod decl_only;"));
        assert!(!parsed.imports.iter().any(|i| i.contains("mod tests")));
        assert!(!parsed.imports.iter().any(|i| i.contains("helper")));
    }

    #[test]
    fn parses_commonjs_require_dynamic_import_and_reexport_in_js() {
        let js = r#"
const router = require('./router');
const utils = require('../utils.js');
const ignored = require(dynamicPath);
const other = customCall('./not-an-import');
export { handle } from './handler';
async function load() { return import('./lazy.mjs'); }
"#;
        let parsed = parse_source(Path::new("lib/app.js"), js);
        assert_eq!(parsed.language, SupportedLang::JavaScript);
        assert!(parsed.syntax_errors.is_empty());
        assert!(parsed
            .imports
            .iter()
            .any(|i| i.contains("require('./router')")));
        assert!(parsed
            .imports
            .iter()
            .any(|i| i.contains("require('../utils.js')")));
        assert!(parsed
            .imports
            .iter()
            .any(|i| i.contains("export { handle } from './handler'")));
        assert!(parsed
            .imports
            .iter()
            .any(|i| i.contains("import('./lazy.mjs')")));
        assert!(!parsed.imports.iter().any(|i| i.contains("dynamicPath")));
        assert!(!parsed.imports.iter().any(|i| i.contains("customCall")));
    }

    #[test]
    fn parses_unity_csharp_monobehaviour_symbols_and_usings() {
        let cs = r#"
using UnityEngine;
using MyGame.Combat;

namespace MyGame.Player {
    public class PlayerController : MonoBehaviour {
        public int Health { get; private set; }
        public void TakeDamage(int amount) { Health -= amount; }
    }
    public interface IDamageable {
        void TakeDamage(int amount);
    }
}
"#;
        let parsed = parse_source(Path::new("Assets/Scripts/PlayerController.cs"), cs);
        assert_eq!(parsed.language, SupportedLang::CSharp);
        assert!(parsed.syntax_errors.is_empty());
        assert!(parsed.imports.iter().any(|i| i.contains("UnityEngine")));
        assert!(parsed.imports.iter().any(|i| i.contains("MyGame.Combat")));
        assert!(parsed
            .symbols
            .iter()
            .any(|s| s.name == "PlayerController" && s.kind == "class"));
        assert!(parsed
            .symbols
            .iter()
            .any(|s| s.name == "IDamageable" && s.kind == "interface"));
        assert!(parsed
            .symbols
            .iter()
            .any(|s| s.name == "TakeDamage" && s.kind == "method"));
        assert!(parsed
            .symbols
            .iter()
            .any(|s| s.name == "Health" && s.kind == "property"));

        let bad_cs = "public class Broken { public void Oops( { }";
        let bad = parse_source(Path::new("Assets/Scripts/Broken.cs"), bad_cs);
        assert!(!bad.syntax_errors.is_empty());
    }

    #[test]
    fn extracts_multiline_structural_signatures_without_body() {
        let rust_src = r#"
pub fn compute<T>(
    input: &T,
    limit: usize,
) -> Result<usize, String>
where
    T: Clone + Send,
{
    let secret_body_token = 42;
    Ok(limit + secret_body_token)
}
"#;
        let p_rs = parse_source(Path::new("src/compute.rs"), rust_src);
        let rs_sym = p_rs.symbols.iter().find(|s| s.name == "compute").unwrap();
        assert!(rs_sym.signature.contains("limit: usize"), "{}", rs_sym.signature);
        assert!(
            rs_sym.signature.contains("Result<usize, String>"),
            "{}",
            rs_sym.signature
        );
        assert!(rs_sym.signature.contains("T: Clone + Send"), "{}", rs_sym.signature);
        assert!(
            !rs_sym.signature.contains("secret_body_token"),
            "body leaked into signature: {}",
            rs_sym.signature
        );

        let cs_src = r#"
public class PlayerController :
    MonoBehaviour,
    IDamageable
{
    public void Apply(
        int damage,
        string source
    ) {
        var hidden_impl = damage * 2;
    }
}
"#;
        let p_cs = parse_source(Path::new("Assets/Scripts/Player.cs"), cs_src);
        let cls = p_cs
            .symbols
            .iter()
            .find(|s| s.name == "PlayerController")
            .unwrap();
        assert!(cls.signature.contains("MonoBehaviour"), "{}", cls.signature);
        assert!(cls.signature.contains("IDamageable"), "{}", cls.signature);
        assert!(!cls.signature.contains("hidden_impl"), "{}", cls.signature);

        let m = p_cs.symbols.iter().find(|s| s.name == "Apply").unwrap();
        assert!(m.signature.contains("string source"), "{}", m.signature);
        assert!(!m.signature.contains("hidden_impl"), "{}", m.signature);

        let py_src = "def score(\n    alpha: float,\n    beta: float,\n) -> float:\n    body_only = alpha + beta\n    return body_only\n";
        let p_py = parse_source(Path::new("ml/score.py"), py_src);
        let py_sym = p_py.symbols.iter().find(|s| s.name == "score").unwrap();
        assert!(py_sym.signature.contains("beta: float"), "{}", py_sym.signature);
        assert!(py_sym.signature.contains("-> float"), "{}", py_sym.signature);
        assert!(!py_sym.signature.contains("body_only"), "{}", py_sym.signature);
    }

    #[test]
    fn resolves_qualified_symbol_paths_and_csharp_overloads_via_line_hint() {
        let cs = r#"
namespace MyGame {
    public class PlayerController {
        public void Update() { int a = 1; }
        public void TakeDamage(int amount) { int x = amount; }
        public void TakeDamage(float amount) { float y = amount; }
    }
    public class EnemyController {
        public void Update() { int b = 2; }
    }
}
"#;
        let path = Path::new("Assets/Scripts/Controllers.cs");
        // Plain `Update` is ambiguous across PlayerController and EnemyController.
        assert!(find_unique_symbol(path, cs, "Update").is_err());

        // Qualified path resolves uniquely (both short and full namespace form).
        let player_upd =
            find_symbol_resolved(path, cs, "PlayerController.Update", None, None).unwrap();
        assert_eq!(player_upd.qualified_name, "MyGame.PlayerController.Update");
        assert!(cs[player_upd.start_byte..player_upd.end_byte].contains("int a = 1"));

        let enemy_upd =
            find_symbol_resolved(path, cs, "MyGame.EnemyController.Update", None, None).unwrap();
        assert!(cs[enemy_upd.start_byte..enemy_upd.end_byte].contains("int b = 2"));

        // Overloaded C# methods disambiguated by `line_hint`.
        let float_overload =
            find_symbol_resolved(path, cs, "PlayerController.TakeDamage", Some("method"), Some(6))
                .unwrap();
        assert!(cs[float_overload.start_byte..float_overload.end_byte].contains("float amount"));

        // Rust `Struct::method` qualified path.
        let rs = "pub struct Alpha;\nimpl Alpha {\n    pub fn run(&self) -> i32 { 1 }\n}\npub struct Beta;\nimpl Beta {\n    pub fn run(&self) -> i32 { 2 }\n}\n";
        let beta_run =
            find_symbol_resolved(Path::new("src/lib.rs"), rs, "Beta::run", None, None).unwrap();
        assert_eq!(beta_run.qualified_name, "Beta::run");
        assert!(rs[beta_run.start_byte..beta_run.end_byte].contains("{ 2 }"));
    }

    #[test]
    fn parses_kotlin_java_go_and_unity_hlsl_shaders() {
        // Kotlin
        let kt = r#"
package com.example.app
import kotlinx.coroutines.launch

class UserService {
    fun fetchUser(id: String): String {
        return id
    }
}

object AppConfig {
    fun env(): String = "prod"
}
"#;
        let p_kt = parse_source(Path::new("app/src/main/kotlin/UserService.kt"), kt);
        assert_eq!(p_kt.language, SupportedLang::Kotlin);
        assert!(p_kt.syntax_errors.is_empty(), "{:?}", p_kt.syntax_errors);
        assert!(p_kt.imports.iter().any(|i| i.contains("kotlinx.coroutines.launch")));
        assert!(p_kt
            .symbols
            .iter()
            .any(|s| s.name == "UserService" && s.kind == "class"));
        assert!(p_kt
            .symbols
            .iter()
            .any(|s| s.qualified_name == "UserService.fetchUser" && s.kind == "fn"));
        assert!(p_kt
            .symbols
            .iter()
            .any(|s| s.qualified_name == "AppConfig.env" && s.kind == "fn"));

        // Java
        let java = r#"
package com.example.app;
import java.util.List;

public class OrderService {
    public List<String> listOrders(int limit) {
        return List.of();
    }
}
public interface Payable {
    void pay(int amount);
}
"#;
        let p_java = parse_source(Path::new("src/main/java/OrderService.java"), java);
        assert_eq!(p_java.language, SupportedLang::Java);
        assert!(p_java.syntax_errors.is_empty(), "{:?}", p_java.syntax_errors);
        assert!(p_java.imports.iter().any(|i| i.contains("java.util.List")));
        assert!(p_java
            .symbols
            .iter()
            .any(|s| s.qualified_name == "OrderService.listOrders" && s.kind == "method"));
        assert!(p_java
            .symbols
            .iter()
            .any(|s| s.name == "Payable" && s.kind == "interface"));

        // Go (including receiver-qualified method path)
        let go = r#"
package server

import (
    "context"
    "net/http"
)

type Server struct {
    Addr string
}

type Handler interface {
    Serve(ctx context.Context) error
}

func NewServer(addr string) *Server {
    return &Server{Addr: addr}
}

func (s *Server) Start() error {
    return http.ListenAndServe(s.Addr, nil)
}
"#;
        let p_go = parse_source(Path::new("pkg/server/server.go"), go);
        assert_eq!(p_go.language, SupportedLang::Go);
        assert!(p_go.syntax_errors.is_empty(), "{:?}", p_go.syntax_errors);
        assert_eq!(p_go.imports.len(), 2);
        assert!(p_go
            .symbols
            .iter()
            .any(|s| s.name == "Server" && s.kind == "struct"));
        assert!(p_go
            .symbols
            .iter()
            .any(|s| s.name == "Handler" && s.kind == "interface"));
        assert!(p_go
            .symbols
            .iter()
            .any(|s| s.name == "NewServer" && s.kind == "fn"));
        assert!(p_go
            .symbols
            .iter()
            .any(|s| s.qualified_name == "Server.Start" && s.kind == "method"));

        // Unity ShaderLab `.shader` with embedded HLSLPROGRAM block
        let shader = r#"Shader "Custom/SimpleLit" {
    Properties {
        _BaseColor ("Color", Color) = (1,1,1,1)
    }
    SubShader {
        Pass {
            HLSLPROGRAM
            #include "Packages/com.unity.render-pipelines.universal/ShaderLibrary/Core.hlsl"
            struct Attributes {
                float4 positionOS : POSITION;
            };
            float4 VertMain(Attributes input) : SV_POSITION {
                return input.positionOS;
            }
            ENDHLSL
        }
    }
}
"#;
        let p_sh = parse_source(Path::new("Assets/Shaders/SimpleLit.shader"), shader);
        assert_eq!(p_sh.language, SupportedLang::Hlsl);
        assert!(p_sh.syntax_errors.is_empty(), "{:?}", p_sh.syntax_errors);
        assert!(p_sh.imports.iter().any(|i| i.contains("Core.hlsl")));
        let vert = p_sh
            .symbols
            .iter()
            .find(|s| s.name == "VertMain" && s.kind == "fn")
            .unwrap();
        assert_eq!(vert.start_line, 12);
        assert!(shader[vert.start_byte..vert.end_byte].contains("return input.positionOS;"));
    }

    #[test]
    fn dart_function_signature_span_includes_sibling_function_body() {
        let dart = "int add(int a, int b) {\n  return a + b;\n}\n\nclass Counter {\n  int increment(int x) {\n    return x + 1;\n  }\n}\n";
        let top_fn = find_unique_symbol(Path::new("lib/counter.dart"), dart, "add")
            .expect("should resolve top-level Dart function");
        let top_slice = &dart[top_fn.start_byte..top_fn.end_byte];
        assert!(
            top_slice.contains("return a + b;") && top_slice.trim_end().ends_with('}'),
            "Top-level Dart function span must include function_body, got: {:?}",
            top_slice
        );

        let method = find_unique_symbol(Path::new("lib/counter.dart"), dart, "Counter.increment")
            .expect("should resolve Dart class method");
        let method_slice = &dart[method.start_byte..method.end_byte];
        assert!(
            method_slice.contains("return x + 1;") && method_slice.trim_end().ends_with('}'),
            "Dart class method span must include function_body, got: {:?}",
            method_slice
        );
    }

    #[test]
    fn walk_node_handles_deeply_nested_ast_without_stack_overflow() {
        let mut src = String::from("fn deep() -> i32 { ");
        for _ in 0..400 {
            src.push('(');
        }
        src.push('1');
        for _ in 0..400 {
            src.push(')');
        }
        src.push_str(" }\n");
        let parsed = parse_source(Path::new("src/deep.rs"), &src);
        assert_eq!(parsed.language, SupportedLang::Rust);
        assert!(parsed.symbols.iter().any(|s| s.name == "deep"));
    }

    #[test]
    fn shaderlab_without_hlsl_blocks_and_commented_markers_have_no_false_errors() {
        let pure_shaderlab = r#"Shader "Custom/FallbackOnly" {
    Properties {
        _MainTex ("Texture", 2D) = "white" {}
    }
    SubShader {
        UsePass "Universal Render Pipeline/Lit/ForwardLit"
    }
    Fallback "Diffuse"
}
"#;
        let p_pure = parse_source(Path::new("Assets/Shaders/FallbackOnly.shader"), pure_shaderlab);
        assert_eq!(p_pure.language, SupportedLang::Hlsl);
        assert!(p_pure.syntax_errors.is_empty(), "{:?}", p_pure.syntax_errors);

        let commented_blocks = r#"Shader "Custom/CommentedMarkers" {
    SubShader {
        Pass {
            CGPROGRAM // vertex + fragment
            float4 FragMain() : SV_Target {
                return float4(1.0, 1.0, 1.0, 1.0);
            }
            ENDCG // end pass
        }
    }
}
"#;
        let p_comm = parse_source(
            Path::new("Assets/Shaders/CommentedMarkers.shader"),
            commented_blocks,
        );
        assert!(p_comm.syntax_errors.is_empty(), "{:?}", p_comm.syntax_errors);
        assert!(p_comm.symbols.iter().any(|s| s.name == "FragMain" && s.kind == "fn"));
    }
}
