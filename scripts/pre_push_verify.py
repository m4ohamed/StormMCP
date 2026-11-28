#!/usr/bin/env python3
"""Local pre-push AST & manifest verification for StormMCP."""

from pathlib import Path
import sys
import tomllib
from tree_sitter_language_pack import get_parser


ROOT = Path(__file__).resolve().parent.parent


def walk_errors(node, out):
    if node.is_error or node.is_missing:
        out.append((node.type, node.start_point[0] + 1, node.start_point[1] + 1))
    for child in node.children:
        walk_errors(child, out)


def extract_symbol_name(node, src: bytes) -> str | None:
    for field in ("name",):
        c = node.child_by_field_name(field)
        if c is not None:
            return src[c.start_byte : c.end_byte].decode("utf-8", "ignore").strip()
    decl = node.child_by_field_name("declarator")
    if decl is not None:
        raw = src[decl.start_byte : decl.end_byte].decode("utf-8", "ignore")
        cleaned = raw.split("(")[0].strip().lstrip("*&").strip()
        if cleaned:
            return cleaned
    ty = node.child_by_field_name("type")
    if ty is not None:
        return src[ty.start_byte : ty.end_byte].decode("utf-8", "ignore").strip()

    def first_id(n, depth):
        if n.type in ("identifier", "type_identifier"):
            t = src[n.start_byte : n.end_byte].decode("utf-8", "ignore").strip()
            if t:
                return t
        if depth == 0:
            return None
        for ch in n.named_children:
            hit = first_id(ch, depth - 1)
            if hit:
                return hit
        return None

    return first_id(node, 2)


def verify_rust_sources() -> list[str]:
    failures = []
    parser = get_parser("rust")
    rs_files = sorted(ROOT.glob("crates/**/*.rs"))
    assert rs_files, "No Rust source files found under crates/"
    for path in rs_files:
        src = path.read_bytes()
        tree = parser.parse(src)
        errs = []
        walk_errors(tree.root_node, errs)
        if errs:
            failures.append(f"{path.relative_to(ROOT)}: {len(errs)} syntax errors -> {errs[:3]}")
    print(f"[OK] Checked {len(rs_files)} Rust files: {len(failures)} syntax failures")
    return failures


def verify_manifests() -> list[str]:
    failures = []
    ws_toml = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    deps = ws_toml.get("workspace", {}).get("dependencies", {})
    ts_ver = str(deps.get("tree-sitter", ""))
    dart_ver = str(deps.get("tree-sitter-dart", ""))
    if dart_ver.startswith("0.2") and ts_ver.startswith("0.24"):
        failures.append("Incompatible ABI: tree-sitter-dart 0.2 requires tree-sitter >= 0.25/0.26")
    for member in ws_toml.get("workspace", {}).get("members", []):
        m_path = ROOT / member / "Cargo.toml"
        if not m_path.exists():
            failures.append(f"Missing workspace member manifest: {member}")
        else:
            tomllib.loads(m_path.read_text(encoding="utf-8"))
    print(f"[OK] Verified workspace & member Cargo.toml manifests (tree-sitter={ts_ver}, dart={dart_ver})")
    return failures


def verify_six_languages() -> list[str]:
    failures = []
    samples = {
        "rust": (
            b"use std::io;\npub struct Engine {}\npub fn run_engine() -> bool { true }\n",
            {"use_declaration", "mod_item"},
            {"function_item", "struct_item", "enum_item", "trait_item", "impl_item"},
            {"Engine", "run_engine"},
            1,
        ),
        "dart": (
            b"import 'package:flutter/material.dart';\nclass HomeScreen extends StatelessWidget {\n  void buildUi() {}\n}\n",
            {"import_or_export", "part_directive"},
            {"class_definition", "class_declaration", "function_signature"},
            {"HomeScreen", "buildUi"},
            1,
        ),
        "typescript": (
            b"import { x } from './x';\nexport interface Cfg { a: number }\nexport class App { run() {} }\n",
            {"import_statement"},
            {"function_declaration", "class_declaration", "interface_declaration", "method_definition"},
            {"Cfg", "App", "run"},
            1,
        ),
        "javascript": (
            b"import { helper } from './helper.js';\nexport class Service { run() { return 1; } }\n",
            {"import_statement"},
            {"function_declaration", "class_declaration", "method_definition"},
            {"Service", "run"},
            1,
        ),
        "python": (
            b"import os\nclass Worker:\n    def execute(self):\n        return 1\n",
            {"import_statement", "import_from_statement"},
            {"function_definition", "class_definition"},
            {"Worker", "execute"},
            1,
        ),
        "cpp": (
            b"#include <vector>\nstruct Vec2 { float x; float y; };\nint add(int a, int b) { return a + b; }\n",
            {"preproc_include"},
            {"function_definition", "class_specifier", "struct_specifier"},
            {"Vec2", "add"},
            1,
        ),
    }

    for lang, (src, imp_kinds, sym_kinds, expected_syms, expected_imps) in samples.items():
        parser = get_parser(lang)
        tree = parser.parse(src)
        errs, imps, syms = [], [], []
        walk_errors(tree.root_node, errs)

        def collect(n):
            if n.type in imp_kinds:
                imps.append(src[n.start_byte : n.end_byte].decode("utf-8", "ignore").strip())
            if n.type in sym_kinds:
                syms.append(extract_symbol_name(n, src))
            for ch in n.children:
                collect(ch)

        collect(tree.root_node)
        if errs:
            failures.append(f"[{lang}] unexpected syntax errors: {errs}")
        if len(imps) != expected_imps:
            failures.append(f"[{lang}] expected {expected_imps} import(s), got {len(imps)}: {imps}")
        if not expected_syms.issubset(set(syms)):
            failures.append(f"[{lang}] missing symbols: expected {expected_syms}, got {syms}")
        if len(syms) != len(set(syms)):
            failures.append(f"[{lang}] duplicate symbols detected: {syms}")

    print(f"[OK] Verified Tree-Sitter symbol & import extraction across {len(samples)} languages")
    return failures


def main() -> int:
    failures = []
    failures.extend(verify_rust_sources())
    failures.extend(verify_manifests())
    failures.extend(verify_six_languages())
    if failures:
        print("\nPRE-PUSH VERIFICATION FAILED:")
        for f in failures:
            print("  -", f)
        return 1
    print("\nALL PRE-PUSH CHECKS PASSED.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
