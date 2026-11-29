use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestDep {
    pub name: String,
    pub spec: String,
    pub is_local: bool,
    pub is_dev: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectManifest {
    pub kind: String,
    pub path: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sdk_or_edition: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub workspace_members: Vec<String>,
    pub dependencies: Vec<ManifestDep>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSummary {
    pub kind: String,
    pub path: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sdk_or_edition: Option<String>,
    pub dependency_count: usize,
    pub local_dependency_count: usize,
}

impl ProjectManifest {
    pub fn summary(&self) -> ProjectSummary {
        let local_dependency_count = self.dependencies.iter().filter(|d| d.is_local).count();
        ProjectSummary {
            kind: self.kind.clone(),
            path: self.path.clone(),
            name: self.name.clone(),
            version: self.version.clone(),
            sdk_or_edition: self.sdk_or_edition.clone(),
            dependency_count: self.dependencies.len(),
            local_dependency_count,
        }
    }
}

pub fn discover_manifests(
    canonical_root: &Path,
    ignored_dirs: &'static [&'static str],
) -> Vec<ProjectManifest> {
    let mut manifests = Vec::new();
    let walker = WalkBuilder::new(canonical_root)
        .hidden(true)
        .follow_links(false)
        .git_ignore(true)
        .git_exclude(true)
        .ignore(true)
        .require_git(false)
        .filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                let name = entry.file_name().to_string_lossy();
                return !ignored_dirs.contains(&name.as_ref()) && !name.starts_with('.');
            }
            true
        })
        .build();

    for entry in walker.flatten() {
        if entry.depth() == 0 {
            continue;
        }
        let Some(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_file() {
            continue;
        }
        let path = entry.path();
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());

        let is_cargo = file_name == "Cargo.toml";
        let is_pubspec = file_name == "pubspec.yaml";
        let is_csproj = ext.as_deref() == Some("csproj");
        if !(is_cargo || is_pubspec || is_csproj) {
            continue;
        }

        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        let rel = path
            .strip_prefix(canonical_root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");

        let parsed = if is_cargo {
            parse_cargo_toml(&rel, &content)
        } else if is_pubspec {
            parse_pubspec_yaml(&rel, &content)
        } else {
            parse_csproj(&rel, &content)
        };
        manifests.push(parsed);
    }

    manifests.sort_by(|a, b| a.path.cmp(&b.path));
    manifests
}

pub fn parse_cargo_toml(rel_path: &str, content: &str) -> ProjectManifest {
    let mut name = String::new();
    let mut version = None;
    let mut edition = None;
    let mut rust_version = None;
    let mut workspace_members = Vec::new();
    let mut dependencies: Vec<ManifestDep> = Vec::new();

    let mut section = String::new();
    let mut in_members_array = false;
    let mut subtable_dep_idx: Option<usize> = None;

    for raw_line in content.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }

        if in_members_array {
            for item in extract_quoted_strings(line) {
                if !item.is_empty() {
                    workspace_members.push(item);
                }
            }
            if line.contains(']') {
                in_members_array = false;
            }
            continue;
        }

        if line.starts_with('[') && line.ends_with(']') && !line.starts_with("[[") {
            section = line[1..line.len() - 1].trim().to_string();
            subtable_dep_idx = None;

            if let Some((dep_name, is_dev)) = parse_cargo_dep_subtable(&section) {
                dependencies.push(ManifestDep {
                    name: dep_name,
                    spec: String::new(),
                    is_local: false,
                    is_dev,
                });
                subtable_dep_idx = Some(dependencies.len() - 1);
            }
            continue;
        }

        let Some((k_raw, v_raw)) = line.split_once('=') else {
            continue;
        };
        let key = k_raw.trim();
        let val = v_raw.trim();

        if let Some(idx) = subtable_dep_idx {
            let dep = &mut dependencies[idx];
            match key {
                "path" => {
                    dep.is_local = true;
                    let p = unquote(val);
                    dep.spec = if dep.spec.is_empty() {
                        format!("path:{}", p)
                    } else {
                        format!("{}, path:{}", dep.spec, p)
                    };
                }
                "version" => {
                    let v = unquote(val);
                    dep.spec = if dep.spec.is_empty() {
                        v
                    } else {
                        format!("{}, {}", v, dep.spec)
                    };
                }
                "workspace" if val == "true" => {
                    if dep.spec.is_empty() {
                        dep.spec = "workspace".to_string();
                    }
                }
                _ => {}
            }
            continue;
        }

        match section.as_str() {
            "package" => match key {
                "name" => name = unquote(val),
                "version" => version = Some(unquote(val)),
                "version.workspace" if val == "true" && version.is_none() => {
                    version = Some("workspace".to_string());
                }
                "edition" => edition = Some(unquote(val)),
                "rust-version" => rust_version = Some(unquote(val)),
                _ => {}
            },
            "workspace.package" => match key {
                "version" if version.is_none() => version = Some(unquote(val)),
                "edition" if edition.is_none() => edition = Some(unquote(val)),
                "rust-version" if rust_version.is_none() => rust_version = Some(unquote(val)),
                _ => {}
            },
            "workspace" => {
                if key == "members" {
                    for item in extract_quoted_strings(val) {
                        if !item.is_empty() {
                            workspace_members.push(item);
                        }
                    }
                    if val.contains('[') && !val.contains(']') {
                        in_members_array = true;
                    }
                }
            }
            "dependencies"
            | "dev-dependencies"
            | "build-dependencies"
            | "workspace.dependencies" => {
                let is_dev = section == "dev-dependencies" || section == "build-dependencies";
                let dep_name = key
                    .strip_suffix(".workspace")
                    .unwrap_or(key)
                    .trim_matches('"')
                    .to_string();
                let is_local = val.contains("path =") || val.contains("path=");
                let spec = if key.ends_with(".workspace") {
                    "workspace".to_string()
                } else {
                    summarize_toml_dep_value(val)
                };
                dependencies.push(ManifestDep {
                    name: dep_name,
                    spec,
                    is_local,
                    is_dev,
                });
            }
            _ => {}
        }
    }

    if name.is_empty() {
        name = if !workspace_members.is_empty() {
            "cargo-workspace".to_string()
        } else {
            Path::new(rel_path)
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("cargo-crate")
                .to_string()
        };
    }

    let sdk_or_edition = match (edition, rust_version) {
        (Some(ed), Some(msrv)) => Some(format!("edition {} (MSRV {})", ed, msrv)),
        (Some(ed), None) => Some(format!("edition {}", ed)),
        (None, Some(msrv)) => Some(format!("MSRV {}", msrv)),
        (None, None) => None,
    };

    ProjectManifest {
        kind: "cargo".to_string(),
        path: rel_path.to_string(),
        name,
        version,
        sdk_or_edition,
        workspace_members,
        dependencies,
    }
}

pub fn parse_csproj(rel_path: &str, content: &str) -> ProjectManifest {
    let assembly_name = extract_xml_tag_text(content, "AssemblyName")
        .or_else(|| extract_xml_tag_text(content, "RootNamespace"))
        .unwrap_or_else(|| {
            Path::new(rel_path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("dotnet-project")
                .to_string()
        });
    let version = extract_xml_tag_text(content, "Version");
    let sdk_or_edition = extract_xml_tag_text(content, "TargetFramework")
        .or_else(|| extract_xml_tag_text(content, "TargetFrameworks"))
        .or_else(|| extract_xml_tag_text(content, "TargetFrameworkVersion"));

    let mut dependencies = Vec::new();
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.contains("<PackageReference") {
            if let Some(inc) = extract_xml_attr(line, "Include") {
                let ver = extract_xml_attr(line, "Version").unwrap_or_else(|| "*".to_string());
                dependencies.push(ManifestDep {
                    name: inc,
                    spec: ver,
                    is_local: false,
                    is_dev: false,
                });
            }
        } else if line.contains("<ProjectReference") {
            if let Some(inc) = extract_xml_attr(line, "Include") {
                let dep_name = Path::new(&inc.replace('\\', "/"))
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&inc)
                    .to_string();
                dependencies.push(ManifestDep {
                    name: dep_name,
                    spec: inc.replace('\\', "/"),
                    is_local: true,
                    is_dev: false,
                });
            }
        } else if line.contains("<Reference ") && !line.contains("<ReferenceOutputAssembly") {
            if let Some(inc) = extract_xml_attr(line, "Include") {
                let short = inc.split(',').next().unwrap_or(&inc).trim().to_string();
                if !short.is_empty() {
                    dependencies.push(ManifestDep {
                        name: short,
                        spec: "assembly".to_string(),
                        is_local: false,
                        is_dev: false,
                    });
                }
            }
        }
    }

    ProjectManifest {
        kind: "csproj".to_string(),
        path: rel_path.to_string(),
        name: assembly_name,
        version,
        sdk_or_edition,
        workspace_members: Vec::new(),
        dependencies,
    }
}

pub fn parse_pubspec_yaml(rel_path: &str, content: &str) -> ProjectManifest {
    let mut name = String::new();
    let mut version = None;
    let mut sdk = None;
    let mut dependencies: Vec<ManifestDep> = Vec::new();

    let mut section = String::new();
    let mut last_dep_idx: Option<usize> = None;

    for raw_line in content.lines() {
        let stripped = strip_yaml_comment(raw_line);
        let trimmed = stripped.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = stripped.len() - stripped.trim_start().len();

        if indent == 0 {
            last_dep_idx = None;
            if let Some((k, v)) = trimmed.split_once(':') {
                let key = k.trim();
                let val = v.trim();
                section = key.to_string();
                match key {
                    "name" if !val.is_empty() => name = unquote(val),
                    "version" if !val.is_empty() => version = Some(unquote(val)),
                    _ => {}
                }
            }
            continue;
        }

        if section == "environment" && indent <= 4 {
            if let Some((k, v)) = trimmed.split_once(':') {
                if k.trim() == "sdk" && !v.trim().is_empty() {
                    sdk = Some(format!("dart {}", unquote(v.trim())));
                }
            }
            continue;
        }

        if section == "dependencies" || section == "dev_dependencies" {
            let is_dev = section == "dev_dependencies";
            if indent == 2 {
                if let Some((k, v)) = trimmed.split_once(':') {
                    let dep_name = k.trim().to_string();
                    let val = v.trim();
                    let spec = if val.is_empty() {
                        String::new()
                    } else {
                        unquote(val)
                    };
                    dependencies.push(ManifestDep {
                        name: dep_name,
                        spec,
                        is_local: false,
                        is_dev,
                    });
                    last_dep_idx = Some(dependencies.len() - 1);
                }
            } else if indent >= 4 {
                if let Some(idx) = last_dep_idx {
                    if let Some((k, v)) = trimmed.split_once(':') {
                        let key = k.trim();
                        let val = unquote(v.trim());
                        let dep = &mut dependencies[idx];
                        if key == "path" {
                            dep.is_local = true;
                            dep.spec = format!("path:{}", val);
                        } else if key == "sdk" && dep.spec.is_empty() {
                            dep.spec = format!("sdk:{}", val);
                        } else if key == "git" && dep.spec.is_empty() {
                            dep.spec = "git".to_string();
                        }
                    }
                }
            }
        }
    }

    if name.is_empty() {
        name = "dart-package".to_string();
    }

    ProjectManifest {
        kind: "pubspec".to_string(),
        path: rel_path.to_string(),
        name,
        version,
        sdk_or_edition: sdk,
        workspace_members: Vec::new(),
        dependencies,
    }
}

fn parse_cargo_dep_subtable(section: &str) -> Option<(String, bool)> {
    if let Some(rest) = section.strip_prefix("dependencies.") {
        return Some((rest.trim_matches('"').to_string(), false));
    }
    if let Some(rest) = section.strip_prefix("dev-dependencies.") {
        return Some((rest.trim_matches('"').to_string(), true));
    }
    if let Some(rest) = section.strip_prefix("build-dependencies.") {
        return Some((rest.trim_matches('"').to_string(), true));
    }
    None
}

fn summarize_toml_dep_value(val: &str) -> String {
    let trimmed = val.trim();
    if trimmed.starts_with('"') || trimmed.starts_with('\'') {
        return unquote(trimmed);
    }
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut parts = Vec::new();
        for item in inner.split(',') {
            if let Some((k, v)) = item.split_once('=') {
                let kk = k.trim();
                let vv = unquote(v.trim());
                if matches!(kk, "version" | "path" | "git") {
                    if kk == "version" {
                        parts.push(vv);
                    } else {
                        parts.push(format!("{}:{}", kk, vv));
                    }
                } else if kk == "workspace" && vv == "true" {
                    parts.push("workspace".to_string());
                }
            }
        }
        if !parts.is_empty() {
            return parts.join(", ");
        }
    }
    trimmed.to_string()
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (i, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && in_double {
            escaped = true;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
        } else if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '#' && !in_double && !in_single {
            return &line[..i];
        }
    }
    line
}

fn strip_yaml_comment(line: &str) -> &str {
    strip_toml_comment(line)
}

fn unquote(raw: &str) -> String {
    raw.trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .to_string()
}

fn extract_quoted_strings(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '"' || c == '\'' {
            let quote = c;
            let mut buf = String::new();
            for ch in chars.by_ref() {
                if ch == quote {
                    break;
                }
                buf.push(ch);
            }
            out.push(buf);
        }
    }
    out
}

fn extract_xml_tag_text(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    let val = xml[start..end].trim();
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

fn extract_xml_attr(line: &str, attr: &str) -> Option<String> {
    let needle = format!("{}=\"", attr);
    let start = line.find(&needle)? + needle.len();
    let end = line[start..].find('"')? + start;
    let val = line[start..end].trim();
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cargo_workspace_and_crate_manifests() {
        let ws = r#"
[workspace]
members = [
    "crates/storm-ast",
    "crates/storm-server",
]

[workspace.package]
version = "0.8.0"
edition = "2021"
rust-version = "1.80"

[workspace.dependencies]
serde = { version = "1.0", features = ["derive"] }
"#;
        let parsed_ws = parse_cargo_toml("Cargo.toml", ws);
        assert_eq!(parsed_ws.kind, "cargo");
        assert_eq!(parsed_ws.version.as_deref(), Some("0.8.0"));
        assert_eq!(
            parsed_ws.sdk_or_edition.as_deref(),
            Some("edition 2021 (MSRV 1.80)")
        );
        assert_eq!(
            parsed_ws.workspace_members,
            vec!["crates/storm-ast", "crates/storm-server"]
        );
        assert!(parsed_ws
            .dependencies
            .iter()
            .any(|d| d.name == "serde" && d.spec == "1.0" && !d.is_local));

        let crate_toml = r#"
[package]
name = "storm-server"
version.workspace = true

[dependencies]
serde.workspace = true
storm-ast = { version = "0.8.0", path = "../storm-ast" }

[dev-dependencies]
tempfile = "3"
"#;
        let parsed_crate = parse_cargo_toml("crates/storm-server/Cargo.toml", crate_toml);
        assert_eq!(parsed_crate.name, "storm-server");
        assert_eq!(parsed_crate.version.as_deref(), Some("workspace"));
        assert!(parsed_crate
            .dependencies
            .iter()
            .any(|d| d.name == "storm-ast" && d.is_local && !d.is_dev));
        assert!(parsed_crate
            .dependencies
            .iter()
            .any(|d| d.name == "tempfile" && d.is_dev));
    }

    #[test]
    fn parses_unity_and_dotnet_csproj_manifest() {
        let csproj = r#"
<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <AssemblyName>MyUnityGame</AssemblyName>
    <TargetFramework>net8.0</TargetFramework>
    <Version>1.2.0</Version>
  </PropertyGroup>
  <ItemGroup>
    <PackageReference Include="Newtonsoft.Json" Version="13.0.3" />
    <ProjectReference Include="..\MyGame.Core\MyGame.Core.csproj" />
    <Reference Include="UnityEngine, Version=0.0.0.0" />
  </ItemGroup>
</Project>
"#;
        let parsed = parse_csproj("MyUnityGame.csproj", csproj);
        assert_eq!(parsed.kind, "csproj");
        assert_eq!(parsed.name, "MyUnityGame");
        assert_eq!(parsed.version.as_deref(), Some("1.2.0"));
        assert_eq!(parsed.sdk_or_edition.as_deref(), Some("net8.0"));
        assert!(parsed
            .dependencies
            .iter()
            .any(|d| d.name == "Newtonsoft.Json" && d.spec == "13.0.3" && !d.is_local));
        assert!(parsed
            .dependencies
            .iter()
            .any(|d| d.name == "MyGame.Core" && d.is_local));
        assert!(parsed
            .dependencies
            .iter()
            .any(|d| d.name == "UnityEngine" && d.spec == "assembly"));
    }

    #[test]
    fn parses_flutter_pubspec_yaml_manifest() {
        let pubspec = r#"
name: sad_attendance
version: 2.1.0+5

environment:
  sdk: ">=3.3.0 <4.0.0"

dependencies:
  flutter:
    sdk: flutter
  riverpod: ^2.5.1
  shared_models:
    path: ../shared_models

dev_dependencies:
  flutter_test:
    sdk: flutter
"#;
        let parsed = parse_pubspec_yaml("pubspec.yaml", pubspec);
        assert_eq!(parsed.kind, "pubspec");
        assert_eq!(parsed.name, "sad_attendance");
        assert_eq!(parsed.version.as_deref(), Some("2.1.0+5"));
        assert_eq!(
            parsed.sdk_or_edition.as_deref(),
            Some("dart >=3.3.0 <4.0.0")
        );
        assert!(parsed
            .dependencies
            .iter()
            .any(|d| d.name == "riverpod" && d.spec == "^2.5.1" && !d.is_dev));
        assert!(parsed
            .dependencies
            .iter()
            .any(|d| d.name == "shared_models" && d.is_local && !d.is_dev));
        assert!(parsed
            .dependencies
            .iter()
            .any(|d| d.name == "flutter_test" && d.is_dev));
    }
}
