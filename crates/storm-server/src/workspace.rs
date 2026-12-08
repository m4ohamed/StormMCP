use ignore::WalkBuilder;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::{Instant, SystemTime};
use storm_ast::{parse_source, render_compact_signatures, ParsedFile, SupportedLang};
use storm_spectral::{CodeGraph, ContextItemInput};

/// Maximum source-file size admitted to the AST index (4 MiB).
pub(crate) const MAX_INDEXED_SOURCE_FILE_BYTES: u64 = 4 * 1024 * 1024;

pub(crate) const IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    "build",
    "dist",
    ".dart_tool",
    ".gradle",
    "vendor",
    ".venv",
    "__pycache__",
    ".idea",
    ".vscode",
    "Library",
    "Temp",
    "Obj",
    "obj",
    "bin",
    "Logs",
    "UserSettings",
    "MemoryCaptures",
    "Recordings",
];

/// Returns true when any path component names version-control metadata.
fn touches_vcs_metadata(path: &Path) -> bool {
    const PROTECTED: &[&str] = &[".git", ".hg", ".svn", ".jj"];
    path.components().any(|component| match component {
        Component::Normal(segment) => segment
            .to_str()
            .map(|name| PROTECTED.iter().any(|protected| name.eq_ignore_ascii_case(protected)))
            .unwrap_or(false),
        _ => false,
    })
}

/// Returns true if a workspace-relative path looks like a test file across
/// Rust, Dart/Flutter, JS/TS, Python, C/C++, C#/Unity, Go, Java, and Kotlin conventions.
pub fn is_test_path(rel: &str) -> bool {
    let normalized = rel.replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').collect();
    if parts.len() > 1 {
        for dir in &parts[..parts.len() - 1] {
            let lower = dir.to_ascii_lowercase();
            if matches!(lower.as_str(), "test" | "tests" | "__tests__" | "spec" | "specs") {
                return true;
            }
        }
    }
    let file_name = parts.last().copied().unwrap_or("");
    let lower_file = file_name.to_ascii_lowercase();
    if lower_file.starts_with("test_")
        || lower_file.contains(".test.")
        || lower_file.contains(".spec.")
    {
        return true;
    }
    if let Some(stem) = Path::new(file_name).file_stem().and_then(|s| s.to_str()) {
        let lower_stem = stem.to_ascii_lowercase();
        if lower_stem.ends_with("_test")
            || lower_stem.ends_with("_tests")
            || lower_stem.ends_with("_spec")
            || stem.ends_with("Test")
            || stem.ends_with("Tests")
        {
            return true;
        }
    }
    false
}

pub struct WorkspaceIndex {
    pub root: PathBuf,
    pub canonical_root: PathBuf,
    pub files: HashMap<String, (String, ParsedFile)>,
    pub file_stamps: HashMap<String, (SystemTime, u64, u64)>,
    pub read_errors: Vec<String>,
    pub cached_graph: Option<CodeGraph>,
    pub index_generation: u64,
    pub last_index_ms: u64,
    pub last_parsed_files: usize,
    pub graph_cache_hits: u64,
}

enum SyncJobOutcome {
    UnchangedHash {
        rel: String,
        mtime: SystemTime,
        byte_len: u64,
        content_hash: u64,
    },
    Parsed {
        rel: String,
        mtime: SystemTime,
        byte_len: u64,
        content_hash: u64,
        content: String,
        parsed: ParsedFile,
    },
    Error { rel: String, message: String },
}

impl WorkspaceIndex {
    pub fn new(root: PathBuf) -> Self {
        let canonical_root = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        let mut idx = Self {
            root,
            canonical_root,
            files: HashMap::new(),
            file_stamps: HashMap::new(),
            read_errors: Vec::new(),
            cached_graph: None,
            index_generation: 0,
            last_index_ms: 0,
            last_parsed_files: 0,
            graph_cache_hits: 0,
        };
        idx.refresh();
        idx
    }

    pub fn set_root(&mut self, new_root: PathBuf) {
        self.canonical_root = fs::canonicalize(&new_root).unwrap_or_else(|_| new_root.clone());
        self.root = new_root;
        self.refresh();
    }

    pub fn refresh(&mut self) {
        self.files.clear();
        self.file_stamps.clear();
        self.read_errors.clear();
        self.cached_graph = None;
        self.sync_incremental();
    }

    pub fn sync_incremental(&mut self) -> bool {
        let started = Instant::now();
        self.read_errors.clear();
        let mut found = Vec::new();
        collect_files(&self.canonical_root, &mut found, &mut self.read_errors);

        let mut active_rels: HashSet<String> = HashSet::with_capacity(found.len());
        let mut jobs: Vec<(String, PathBuf, SystemTime, u64, Option<u64>)> = Vec::new();
        let mut oversized_files: Vec<(String, u64)> = Vec::new();

        for abs_path in found {
            let rel = self.relative_str(&abs_path);
            active_rels.insert(rel.clone());

            let (mtime, byte_len) = match fs::metadata(&abs_path) {
                Ok(m) => (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()),
                Err(_) => (SystemTime::UNIX_EPOCH, 0),
            };

            if byte_len > MAX_INDEXED_SOURCE_FILE_BYTES {
                oversized_files.push((rel, byte_len));
                continue;
            }

            let prev_stamp = self.file_stamps.get(&rel).copied();
            if let Some((prev_mtime, prev_len, _)) = prev_stamp {
                if prev_mtime == mtime && prev_len == byte_len && self.files.contains_key(&rel) {
                    continue;
                }
            }

            let prev_hash = prev_stamp
                .filter(|_| self.files.contains_key(&rel))
                .map(|(_, _, h)| h);
            jobs.push((rel, abs_path, mtime, byte_len, prev_hash));
        }

        let outcomes: Vec<SyncJobOutcome> = if jobs.len() >= 8 {
            jobs.into_par_iter()
                .map(|(rel, abs_path, mtime, byte_len, prev_hash)| {
                    run_sync_job(rel, abs_path, mtime, byte_len, prev_hash)
                })
                .collect()
        } else {
            jobs.into_iter()
                .map(|(rel, abs_path, mtime, byte_len, prev_hash)| {
                    run_sync_job(rel, abs_path, mtime, byte_len, prev_hash)
                })
                .collect()
        };

        let mut parsed_count = 0usize;
        let mut changed = false;
        for (rel, byte_len) in oversized_files {
            self.read_errors.push(format!(
                "{}: skipped source file ({} bytes exceeds {} byte indexing limit)",
                rel, byte_len, MAX_INDEXED_SOURCE_FILE_BYTES
            ));
            if self.files.remove(&rel).is_some() {
                changed = true;
            }
            self.file_stamps.remove(&rel);
        }
        for outcome in outcomes {
            match outcome {
                SyncJobOutcome::UnchangedHash {
                    rel,
                    mtime,
                    byte_len,
                    content_hash,
                } => {
                    self.file_stamps.insert(rel, (mtime, byte_len, content_hash));
                }
                SyncJobOutcome::Parsed {
                    rel,
                    mtime,
                    byte_len,
                    content_hash,
                    content,
                    parsed,
                } => {
                    self.files.insert(rel.clone(), (content, parsed));
                    self.file_stamps.insert(rel, (mtime, byte_len, content_hash));
                    parsed_count += 1;
                    changed = true;
                }
                SyncJobOutcome::Error { rel, message } => {
                    self.read_errors.push(message);
                    if self.files.remove(&rel).is_some() {
                        changed = true;
                    }
                    self.file_stamps.remove(&rel);
                }
            }
        }
        self.read_errors.sort();

        let prev_len = self.files.len();
        self.files.retain(|rel, _| active_rels.contains(rel));
        self.file_stamps.retain(|rel, _| active_rels.contains(rel));
        if self.files.len() != prev_len {
            changed = true;
        }

        if changed {
            self.cached_graph = None;
            self.index_generation += 1;
        }
        self.last_parsed_files = parsed_count;
        self.last_index_ms = started.elapsed().as_millis() as u64;
        changed
    }

    /// Returns a cached dependency graph for the current workspace generation, building it
    /// lazily once after any file addition, modification, or removal.
    pub fn dependency_graph(&mut self) -> &CodeGraph {
        if self.cached_graph.is_some() {
            self.graph_cache_hits += 1;
        } else {
            let graph = self.build_dependency_graph();
            self.cached_graph = Some(graph);
        }
        self.cached_graph.as_ref().unwrap()
    }

    pub fn relative_str(&self, abs: &Path) -> String {
        abs.strip_prefix(&self.canonical_root)
            .or_else(|_| abs.strip_prefix(&self.root))
            .unwrap_or(abs)
            .to_string_lossy()
            .replace('\\', "/")
    }

    pub fn resolve_safe(&self, input: &str) -> Result<PathBuf, String> {
        if touches_vcs_metadata(&self.canonical_root) {
            return Err("Workspace root is inside protected VCS metadata".to_string());
        }
        let candidate = Path::new(input);
        if touches_vcs_metadata(candidate) {
            return Err(format!("Refusing to access VCS metadata path '{}'", input));
        }
        for comp in candidate.components() {
            if matches!(comp, Component::ParentDir) {
                return Err("Path traversal ('..') is forbidden".to_string());
            }
        }

        let joined = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            self.canonical_root.join(candidate)
        };

        let resolved = if joined.exists() {
            fs::canonicalize(&joined)
                .map_err(|e| format!("Failed to canonicalize '{}': {}", input, e))?
        } else {
            // Walk up to the nearest existing ancestor so new nested directories can be
            // created safely while still preventing symlink escapes outside workspace root.
            let mut ancestor = joined.as_path();
            let mut missing_tail: Vec<&std::ffi::OsStr> = Vec::new();
            while !ancestor.exists() {
                let fname = ancestor
                    .file_name()
                    .ok_or_else(|| format!("Invalid path '{}'", input))?;
                missing_tail.push(fname);
                ancestor = ancestor
                    .parent()
                    .ok_or_else(|| format!("No existing ancestor directory for '{}'", input))?;
            }
            let mut canon = fs::canonicalize(ancestor)
                .map_err(|e| format!("Failed to canonicalize ancestor for '{}': {}", input, e))?;
            if !canon.starts_with(&self.canonical_root) {
                return Err(format!(
                    "Security violation: '{}' resolves outside workspace root '{}'",
                    input,
                    self.canonical_root.display()
                ));
            }
            for seg in missing_tail.into_iter().rev() {
                canon.push(seg);
            }
            canon
        };

        if !resolved.starts_with(&self.canonical_root) {
            return Err(format!(
                "Security violation: '{}' resolves outside workspace root '{}'",
                input,
                self.canonical_root.display()
            ));
        }
        let resolved_relative = resolved
            .strip_prefix(&self.canonical_root)
            .map_err(|_| format!("Security violation: '{}' is outside workspace", input))?;
        if touches_vcs_metadata(resolved_relative) {
            return Err(format!("Refusing to access VCS metadata path '{}'", input));
        }

        Ok(resolved)
    }

    pub fn build_dependency_graph(&self) -> CodeGraph {
        let mut stem_map: HashMap<String, Vec<String>> = HashMap::new();
        let mut csharp_type_map: HashMap<&str, Vec<&str>> = HashMap::new();

        for (rel, (_, parsed)) in &self.files {
            let p = Path::new(rel);
            if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                if !matches!(stem, "mod" | "lib" | "index" | "__init__" | "main") {
                    stem_map
                        .entry(stem.to_ascii_lowercase())
                        .or_default()
                        .push(rel.clone());
                } else if matches!(stem, "lib" | "mod" | "index" | "__init__") {
                    if let Some(alias) = infer_container_module_name(p) {
                        stem_map.entry(alias).or_default().push(rel.clone());
                    }
                }
            }

            if matches!(
                parsed.language,
                SupportedLang::CSharp | SupportedLang::Java | SupportedLang::Kotlin
            ) {
                for sym in &parsed.symbols {
                    if matches!(
                        sym.kind.as_str(),
                        "class" | "interface" | "struct" | "enum" | "record" | "object"
                    ) && sym.name.len() >= 3
                    {
                        let entry = csharp_type_map.entry(sym.name.as_str()).or_default();
                        if !entry.contains(&rel.as_str()) {
                            entry.push(rel.as_str());
                        }
                    }
                }
            }
        }
        // Drop overly ambiguous type names declared in more than 5 files to avoid graph noise.
        csharp_type_map.retain(|_, files| files.len() <= 5);

        let build_targets = |(rel, (content, parsed)): (&String, &(String, ParsedFile))| {
            let mut targets = Vec::new();
            let mut seen = HashSet::new();
            for imp in &parsed.imports {
                for seg in extract_import_segments(imp) {
                    if let Some(candidates) = stem_map.get(&seg) {
                        for cand in candidates {
                            if cand != rel && seen.insert(cand.clone()) {
                                targets.push(cand.clone());
                            }
                        }
                    }
                }
            }

            // C#/Unity, Java, and Kotlin files in the same package/namespace reference sibling
            // types without explicit imports; add lightweight type-reference edges.
            if matches!(
                parsed.language,
                SupportedLang::CSharp | SupportedLang::Java | SupportedLang::Kotlin
            ) && !csharp_type_map.is_empty()
            {
                for ident in scan_csharp_code_identifiers(content) {
                    if let Some(candidates) = csharp_type_map.get(ident) {
                        for &cand in candidates {
                            if cand != rel.as_str() && seen.insert(cand.to_string()) {
                                targets.push(cand.to_string());
                            }
                        }
                    }
                }
            }

            (rel.clone(), targets)
        };

        let adj: HashMap<String, Vec<String>> = if self.files.len() >= 64 {
            self.files.par_iter().map(build_targets).collect()
        } else {
            self.files.iter().map(build_targets).collect()
        };

        CodeGraph::from_adjacency(&adj)
    }

    pub fn context_items(&self) -> HashMap<String, ContextItemInput> {
        self.files
            .iter()
            .map(|(rel, (content, parsed))| {
                (
                    rel.clone(),
                    ContextItemInput {
                        file: rel.clone(),
                        full_content: content.clone(),
                        compact_signatures: render_compact_signatures(parsed),
                    },
                )
            })
            .collect()
    }

    pub fn discover_manifests(&self) -> Vec<crate::manifest::ProjectManifest> {
        crate::manifest::discover_manifests(&self.canonical_root, IGNORED_DIRS)
    }
}

/// Yields ASCII identifiers (`len >= 3`) from C#/Java/Kotlin source code while skipping
/// line comments (`//`), block comments (`/* ... */`), string literals (`"..."`, `@"..."`),
/// and character literals (`'...'`) to prevent spurious type-reference edges.
fn scan_csharp_code_identifiers(src: &str) -> Vec<&str> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut idents = Vec::new();
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];
        // Line comment: // ...
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment: /* ... */
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        // Verbatim string literal: @"..." (escaped quotes are "")
        if b == b'@' && i + 1 < len && bytes[i + 1] == b'"' {
            i += 2;
            while i < len {
                if bytes[i] == b'"' {
                    if i + 1 < len && bytes[i + 1] == b'"' {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Regular string literal: "..."
        if b == b'"' {
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Character literal: '...'
        if b == b'\'' {
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                } else if bytes[i] == b'\'' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Identifier token
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            if i - start >= 3 {
                idents.push(&src[start..i]);
            }
            continue;
        }
        i += 1;
    }

    idents
}

fn run_sync_job(
    rel: String,
    abs_path: PathBuf,
    mtime: SystemTime,
    byte_len: u64,
    prev_hash: Option<u64>,
) -> SyncJobOutcome {
    let read_result = (|| -> Result<String, String> {
        let file = fs::File::open(&abs_path).map_err(|e| e.to_string())?;
        let mut bytes = Vec::with_capacity(byte_len.min(MAX_INDEXED_SOURCE_FILE_BYTES) as usize);
        file.take(MAX_INDEXED_SOURCE_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() as u64 > MAX_INDEXED_SOURCE_FILE_BYTES {
            return Err(format!(
                "source file grew beyond the {} byte indexing limit while being read",
                MAX_INDEXED_SOURCE_FILE_BYTES
            ));
        }
        String::from_utf8(bytes).map_err(|e| format!("source is not valid UTF-8: {}", e))
    })();

    match read_result {
        Ok(content) => {
            let content_hash = fnv1a_64(content.as_bytes());
            if prev_hash == Some(content_hash) {
                return SyncJobOutcome::UnchangedHash {
                    rel,
                    mtime,
                    byte_len,
                    content_hash,
                };
            }
            let parsed = parse_source(&abs_path, &content);
            SyncJobOutcome::Parsed {
                rel,
                mtime,
                byte_len,
                content_hash,
                content,
                parsed,
            }
        }
        Err(e) => SyncJobOutcome::Error {
            rel: rel.clone(),
            message: format!("{}: {}", rel, e),
        },
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x00000100000001b3);
    }
    h
}

fn infer_container_module_name(rel_path: &Path) -> Option<String> {
    let parent = rel_path.parent()?;
    let parent_name = parent.file_name()?.to_str()?;
    let target_name = if parent_name == "src" {
        parent.parent()?.file_name()?.to_str()?
    } else {
        parent_name
    };
    let normalized = target_name.to_ascii_lowercase().replace('-', "_");
    if normalized.len() >= 2 {
        Some(normalized)
    } else {
        None
    }
}

fn extract_import_segments(import_stmt: &str) -> Vec<String> {
    import_stmt
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|s| s.len() >= 2)
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| {
            !matches!(
                s.as_str(),
                "use"
                    | "mod"
                    | "pub"
                    | "crate"
                    | "super"
                    | "self"
                    | "import"
                    | "from"
                    | "as"
                    | "include"
                    | "package"
                    | "dart"
                    | "export"
                    | "require"
                    | "using"
                    | "static"
                    | "global"
            )
        })
        .collect()
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>, errors: &mut Vec<String>) {
    let walker = WalkBuilder::new(dir)
        .hidden(true)
        .follow_links(false)
        .git_ignore(true)
        .git_exclude(true)
        .ignore(true)
        .require_git(false)
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                let name = entry.file_name().to_string_lossy();
                return !IGNORED_DIRS.contains(&name.as_ref()) && !name.starts_with('.');
            }
            true
        })
        .build();

    for entry_res in walker {
        match entry_res {
            Ok(entry) => {
                if entry.depth() == 0 {
                    continue;
                }
                let Some(ft) = entry.file_type() else {
                    continue;
                };
                if ft.is_symlink() || !ft.is_file() {
                    continue;
                }
                let path = entry.into_path();
                if SupportedLang::from_path(&path) != SupportedLang::Unknown {
                    out.push(path);
                }
            }
            Err(e) => {
                errors.push(e.to_string());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_source_files_above_the_index_size_limit() {
        let tmp = std::env::temp_dir().join(format!("storm_ws_size_limit_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let source = tmp.join("large.rs");
        let file = fs::File::create(&source).unwrap();
        file.set_len(MAX_INDEXED_SOURCE_FILE_BYTES + 1).unwrap();

        let index = WorkspaceIndex::new(tmp.clone());
        assert!(!index.files.contains_key("large.rs"));
        assert!(index.read_errors.iter().any(|error| error.contains("exceeds") || error.contains("limit")));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn blocks_absolute_path_outside_workspace() {
        let tmp = std::env::temp_dir().join("storm_ws_security_test_v020");
        let _ = fs::create_dir_all(&tmp);
        let idx = WorkspaceIndex::new(tmp.clone());

        let outside = std::env::temp_dir().join("outside_secret_file.rs");
        assert!(idx.resolve_safe(&outside.display().to_string()).is_err());
        assert!(idx.resolve_safe("../outside.rs").is_err());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn rejects_vcs_metadata_but_allows_gitignore_files() {
        let tmp = std::env::temp_dir().join(format!("storm_ws_vcs_guard_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join(".git")).unwrap();
        fs::create_dir_all(tmp.join("nested/.svn")).unwrap();
        fs::write(tmp.join(".git/config"), "[core]\\n").unwrap();
        fs::write(tmp.join(".gitignore"), "target/\\n").unwrap();
        let idx = WorkspaceIndex::new(tmp.clone());

        for path in [
            ".git",
            ".git/config",
            "nested/.svn/entries",
            ".GIT/config",
            ".jj/repo",
            ".hg/store",
        ] {
            assert!(idx.resolve_safe(path).is_err(), "must reject {path}");
        }
        assert!(idx.resolve_safe(".gitignore").is_ok());
        assert!(idx.resolve_safe(".gitattributes").is_ok());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn rejects_workspace_roots_inside_vcs_metadata() {
        let tmp = std::env::temp_dir().join(format!("storm_ws_vcs_root_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join(".git")).unwrap();
        fs::write(tmp.join(".git/config"), "[core]\\n").unwrap();

        let idx = WorkspaceIndex::new(tmp.join(".git"));
        assert!(idx.resolve_safe("config").is_err());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_aliases_into_vcs_metadata() {
        use std::os::unix::fs::symlink;
        let tmp = std::env::temp_dir().join(format!("storm_ws_vcs_symlink_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join(".git")).unwrap();
        symlink(tmp.join(".git"), tmp.join("metadata-alias")).unwrap();
        let idx = WorkspaceIndex::new(tmp.clone());

        assert!(idx.resolve_safe("metadata-alias/config").is_err());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn resolves_workspace_crate_lib_module_names() {
        let name = infer_container_module_name(Path::new("crates/storm-ast/src/lib.rs"));
        assert_eq!(name.as_deref(), Some("storm_ast"));
    }

    #[test]
    fn builds_dependency_edges_for_commonjs_require_modules() {
        let tmp = std::env::temp_dir().join("storm_ws_cjs_graph_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("lib/router")).unwrap();
        fs::write(
            tmp.join("lib/express.js"),
            "const app = require('./application');\nconst router = require('./router');\n",
        )
        .unwrap();
        fs::write(tmp.join("lib/application.js"), "function init() {}\n").unwrap();
        fs::write(tmp.join("lib/router/index.js"), "function route() {}\n").unwrap();

        let idx = WorkspaceIndex::new(tmp.clone());
        let graph = idx.build_dependency_graph();
        assert!(
            graph.edge_count() >= 2,
            "expected CommonJS require() edges, got {}",
            graph.edge_count()
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ignores_unity_library_dir_and_indexes_csharp_scripts() {
        let tmp = std::env::temp_dir().join("storm_ws_unity_csharp_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("Assets/Scripts")).unwrap();
        fs::create_dir_all(tmp.join("Library/PackageCache")).unwrap();
        fs::write(
            tmp.join("Assets/Scripts/PlayerController.cs"),
            "using UnityEngine;\npublic class PlayerController : MonoBehaviour { void Start() {} }\n",
        )
        .unwrap();
        fs::write(
            tmp.join("Library/PackageCache/Generated.cs"),
            "public class IgnoredCache {}\n",
        )
        .unwrap();

        let idx = WorkspaceIndex::new(tmp.clone());
        assert!(idx.files.contains_key("Assets/Scripts/PlayerController.cs"));
        assert!(!idx.files.contains_key("Library/PackageCache/Generated.cs"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn builds_csharp_type_reference_edges_without_using_directive() {
        let tmp = std::env::temp_dir().join("storm_ws_unity_type_edges_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("Assets/Scripts")).unwrap();
        fs::write(
            tmp.join("Assets/Scripts/PlayerHealth.cs"),
            "public interface IDamageable { void ApplyDamage(int amount); }\npublic class PlayerHealth : IDamageable { public void ApplyDamage(int amount) {} }\n",
        )
        .unwrap();
        fs::write(
            tmp.join("Assets/Scripts/EnemyAI.cs"),
            "public class EnemyAI { public PlayerHealth target; public void Hit(IDamageable d) { d.ApplyDamage(10); } }\n",
        )
        .unwrap();
        fs::write(
            tmp.join("Assets/Scripts/CommentOnly.cs"),
            "// Mentions PlayerHealth and IDamageable only in comments\npublic class CommentOnly { public string Note = \"PlayerHealth\"; }\n",
        )
        .unwrap();

        let idx = WorkspaceIndex::new(tmp.clone());
        let graph = idx.build_dependency_graph();
        let idx_of = |name: &str| graph.nodes.iter().position(|n| n == name).unwrap();

        let enemy = idx_of("Assets/Scripts/EnemyAI.cs");
        let health = idx_of("Assets/Scripts/PlayerHealth.cs");
        let comment_only = idx_of("Assets/Scripts/CommentOnly.cs");

        assert!(
            graph.out_edges[enemy].contains(&health),
            "expected EnemyAI.cs -> PlayerHealth.cs type-reference edge"
        );
        assert!(
            !graph.out_edges[comment_only].contains(&health),
            "comments and strings must not create type-reference edges"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn respects_gitignore_during_workspace_indexing() {
        let tmp = std::env::temp_dir().join("storm_ws_gitignore_v060");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("src")).unwrap();
        fs::create_dir_all(tmp.join("generated")).unwrap();
        fs::write(tmp.join(".gitignore"), "generated/\n*.gen.rs\n").unwrap();
        fs::write(tmp.join("src/app.rs"), "pub fn run() {}\n").unwrap();
        fs::write(tmp.join("src/schema.gen.rs"), "pub fn gen() {}\n").unwrap();
        fs::write(tmp.join("generated/auto.rs"), "pub fn auto() {}\n").unwrap();

        let idx = WorkspaceIndex::new(tmp.clone());
        assert!(idx.files.contains_key("src/app.rs"));
        assert!(!idx.files.contains_key("src/schema.gen.rs"));
        assert!(!idx.files.contains_key("generated/auto.rs"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn detects_test_paths_across_languages() {
        assert!(is_test_path("tests/e2e.rs"));
        assert!(is_test_path("crates/foo/src/bar_test.rs"));
        assert!(is_test_path("src/App.test.tsx"));
        assert!(is_test_path("src/api.spec.ts"));
        assert!(is_test_path("Assets/Tests/PlayerTests.cs"));
        assert!(is_test_path("python/test_client.py"));
        assert!(is_test_path("pkg/server/handler_test.go"));
        assert!(is_test_path("src/test/java/OrderServiceTest.java"));
        assert!(is_test_path("app/src/test/kotlin/UserServiceTest.kt"));

        assert!(!is_test_path("src/main.rs"));
        assert!(!is_test_path("src/contest.rs"));
        assert!(!is_test_path("Assets/Scripts/PlayerController.cs"));
    }

    #[test]
    fn parallel_indexing_caches_dependency_graph_and_invalidates_on_change() {
        let tmp = std::env::temp_dir().join("storm_ws_parallel_cache_v090");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("src")).unwrap();
        for i in 0..72 {
            let body = if i == 0 {
                "pub fn mod_0() -> i32 { 0 }\n".to_string()
            } else {
                format!(
                    "use crate::m{};\npub fn mod_{}() -> i32 {{ {} }}\n",
                    i - 1,
                    i,
                    i
                )
            };
            fs::write(tmp.join(format!("src/m{}.rs", i)), body).unwrap();
        }

        let mut idx = WorkspaceIndex::new(tmp.clone());
        assert_eq!(idx.files.len(), 72);
        assert_eq!(idx.last_parsed_files, 72);
        assert_eq!(idx.index_generation, 1);
        assert!(idx.cached_graph.is_none());

        // First call builds and caches the graph.
        let edge_count_1 = idx.dependency_graph().edge_count();
        assert!(edge_count_1 >= 70);
        assert_eq!(idx.graph_cache_hits, 0);

        // Unchanged sync preserves cached graph; second call hits cache.
        let changed = idx.sync_incremental();
        assert!(!changed);
        assert_eq!(idx.last_parsed_files, 0);
        let edge_count_2 = idx.dependency_graph().edge_count();
        assert_eq!(edge_count_1, edge_count_2);
        assert_eq!(idx.graph_cache_hits, 1);

        // Adding a file invalidates the cached graph and bumps generation.
        fs::write(tmp.join("src/extra.rs"), "pub fn extra() -> i32 { 99 }\n").unwrap();
        let changed_after = idx.sync_incremental();
        assert!(changed_after);
        assert_eq!(idx.index_generation, 2);
        assert!(idx.cached_graph.is_none());

        let _ = fs::remove_dir_all(&tmp);
    }
}
