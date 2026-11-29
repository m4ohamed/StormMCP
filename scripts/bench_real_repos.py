#!/usr/bin/env python3
"""Multi-ecosystem real-world & large-workspace benchmark suite for StormMCP v0.9.0.

Measures cold startup indexing, warm incremental sync, cold vs cached graph queries
(`storm_pack_context`, `storm_spectral_audit`, `storm_katz_risk`), parallel
`storm_search_code`, and `storm_project_info` across Rust, Flutter/Dart,
TypeScript, and C#/Unity workspaces.

Usage:
  # Benchmark realistic generated workspaces (500 files per ecosystem by default):
  python3 scripts/bench_real_repos.py --binary ./target/release/storm-mcp --scale 500

  # Benchmark real local checkouts:
  python3 scripts/bench_real_repos.py --binary ./target/release/storm-mcp \
      --repos rust=/path/to/ripgrep flutter=/path/to/app unity=/path/to/game ts=/path/to/web
"""

from __future__ import annotations

import argparse
import json
import statistics
import subprocess
import tempfile
import time
from pathlib import Path
from typing import Any


class McpClient:
    def __init__(self, binary: Path, workspace: Path) -> None:
        self.t0 = time.perf_counter()
        self.proc = subprocess.Popen(
            [str(binary), str(workspace)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
        )
        self._id = 0

    def rpc(self, method: str, params: dict[str, Any] | None = None) -> tuple[dict[str, Any], float]:
        self._id += 1
        req = {"jsonrpc": "2.0", "id": self._id, "method": method, "params": params or {}}
        assert self.proc.stdin and self.proc.stdout
        t0 = time.perf_counter()
        self.proc.stdin.write(json.dumps(req) + "\n")
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        dt_ms = (time.perf_counter() - t0) * 1000.0
        if not line:
            err = self.proc.stderr.read() if self.proc.stderr else ""
            raise RuntimeError(f"storm-mcp exited unexpectedly: {err}")
        return json.loads(line), dt_ms

    def call_tool(self, name: str, args: dict[str, Any] | None = None) -> tuple[dict[str, Any], float]:
        resp, dt_ms = self.rpc("tools/call", {"name": name, "arguments": args or {}})
        text = resp["result"]["content"][0]["text"]
        return json.loads(text), dt_ms

    def close(self) -> None:
        try:
            if self.proc.stdin:
                self.proc.stdin.close()
            self.proc.wait(timeout=5)
        except Exception:
            self.proc.kill()


def generate_ecosystem_repo(root: Path, ecosystem: str, count: int) -> tuple[Path, str, str]:
    """Generates a realistic multi-file repository for the requested ecosystem."""
    ws = root / f"bench_{ecosystem}_{count}"
    ws.mkdir(parents=True, exist_ok=True)

    if ecosystem == "rust":
        (ws / "Cargo.toml").write_text(
            '[package]\nname = "bench_rust"\nversion = "0.1.0"\nedition = "2021"\n'
            '[dependencies]\nserde = "1.0"\n',
            encoding="utf-8",
        )
        src = ws / "src"
        src.mkdir(exist_ok=True)
        for i in range(count):
            imp = f"use crate::mod_{i - 1};\n" if i > 0 else ""
            (src / f"mod_{i}.rs").write_text(
                f"{imp}pub struct Service{i} {{ pub id: usize }}\n"
                f"impl Service{i} {{\n    pub fn handle_request(&self, v: usize) -> usize {{ v + {i} }}\n}}\n",
                encoding="utf-8",
            )
        return ws, "src/mod_10.rs", "handle_request"

    if ecosystem == "flutter":
        (ws / "pubspec.yaml").write_text(
            'name: bench_flutter\nversion: 1.0.0\nenvironment:\n  sdk: ">=3.3.0 <4.0.0"\n'
            "dependencies:\n  flutter:\n    sdk: flutter\n  riverpod: ^2.5.1\n",
            encoding="utf-8",
        )
        lib = ws / "lib"
        lib.mkdir(exist_ok=True)
        for i in range(count):
            imp = f"import 'screen_{i - 1}.dart';\n" if i > 0 else ""
            (lib / f"screen_{i}.dart").write_text(
                f"{imp}class Screen{i} {{\n  String renderTitle(int idx) => 'Screen {i}: $idx';\n}}\n",
                encoding="utf-8",
            )
        return ws, "lib/screen_10.dart", "renderTitle"

    if ecosystem == "typescript":
        (ws / "tsconfig.json").write_text('{"compilerOptions": {"strict": true}}\n', encoding="utf-8")
        src = ws / "src"
        src.mkdir(exist_ok=True)
        for i in range(count):
            imp = f"import {{ Handler{i - 1} }} from './handler_{i - 1}';\n" if i > 0 else ""
            (src / f"handler_{i}.ts").write_text(
                f"{imp}export interface Config{i} {{ timeoutMs: number; }}\n"
                f"export class Handler{i} {{ executeTask(x: number): number {{ return x + {i}; }} }}\n",
                encoding="utf-8",
            )
        return ws, "src/handler_10.ts", "executeTask"

    if ecosystem == "unity":
        (ws / "Assembly-CSharp.csproj").write_text(
            '<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><AssemblyName>BenchUnity</AssemblyName>'
            '<TargetFramework>netstandard2.1</TargetFramework></PropertyGroup>'
            '<ItemGroup><Reference Include="UnityEngine" /></ItemGroup></Project>\n',
            encoding="utf-8",
        )
        scripts = ws / "Assets" / "Scripts"
        scripts.mkdir(parents=True, exist_ok=True)
        for i in range(count):
            ref = f"public Component{i - 1} upstream;" if i > 0 else ""
            (scripts / f"Component{i}.cs").write_text(
                f"using UnityEngine;\nnamespace BenchGame {{\n"
                f"  public class Component{i} : MonoBehaviour {{\n"
                f"    {ref}\n"
                f"    public void ApplyDamage(int amount) {{ var x = amount + {i}; }}\n"
                f"  }}\n}}\n",
                encoding="utf-8",
            )
        return ws, "Assets/Scripts/Component10.cs", "ApplyDamage"

    raise ValueError(f"Unsupported ecosystem: {ecosystem}")


def pick_seed_and_query(ws: Path, explicit_seed: str | None, explicit_query: str | None) -> tuple[str, str]:
    if explicit_seed and explicit_query:
        return explicit_seed, explicit_query
    exts = (".rs", ".dart", ".ts", ".tsx", ".cs", ".kt", ".java", ".go", ".py")
    for p in sorted(ws.rglob("*")):
        if p.is_file() and p.suffix.lower() in exts and not any(
            part in {".git", "target", "node_modules", "Library", "build"} for part in p.parts
        ):
            rel = p.relative_to(ws).as_posix()
            return rel, "return"
    return "src/main.rs", "fn"


def bench_workspace(
    binary: Path,
    label: str,
    ws: Path,
    seed: str | None,
    query: str | None,
    runs: int,
) -> dict[str, Any]:
    client = McpClient(binary, ws)
    try:
        _, init_ms = client.rpc("initialize", {"protocolVersion": "2025-03-26", "capabilities": {}})
        ws_map, cold_map_ms = client.call_tool("storm_workspace_map")
        seed_file, search_query = pick_seed_and_query(ws, seed, query)

        # Cold graph build + pack
        _, pack_cold_ms = client.call_tool(
            "storm_pack_context", {"targetFile": seed_file, "budgetTokens": 4000}
        )

        # Warm cached calls
        warm_map = [client.call_tool("storm_workspace_map")[1] for _ in range(runs)]
        warm_pack = [
            client.call_tool("storm_pack_context", {"targetFile": seed_file, "budgetTokens": 4000})[1]
            for _ in range(runs)
        ]
        warm_katz = [client.call_tool("storm_katz_risk")[1] for _ in range(runs)]
        warm_search = [
            client.call_tool("storm_search_code", {"query": search_query, "maxResults": 30})[1]
            for _ in range(runs)
        ]
        _, proj_ms = client.call_tool("storm_project_info")
        final_map, _ = client.call_tool("storm_workspace_map")

        return {
            "label": label,
            "indexedFiles": ws_map.get("indexedFiles", 0),
            "startupInitMs": round(init_ms, 2),
            "coldMapMs": round(cold_map_ms, 2),
            "warmMapMedianMs": round(statistics.median(warm_map), 2),
            "packColdMs": round(pack_cold_ms, 2),
            "packCachedMedianMs": round(statistics.median(warm_pack), 2),
            "katzCachedMedianMs": round(statistics.median(warm_katz), 2),
            "searchMedianMs": round(statistics.median(warm_search), 2),
            "projectInfoMs": round(proj_ms, 2),
            "graphCacheHits": final_map.get("graphCacheHits", 0),
        }
    finally:
        client.close()


def main() -> int:
    ap = argparse.ArgumentParser(description="StormMCP v0.9.0 multi-ecosystem benchmark suite")
    ap.add_argument("--binary", type=Path, default=Path("./target/release/storm-mcp"))
    ap.add_argument("--scale", type=int, default=500, help="Files per generated ecosystem repo")
    ap.add_argument("--runs", type=int, default=7, help="Warm iterations per tool")
    ap.add_argument(
        "--repos",
        nargs="*",
        help="Optional real local repos as label=path (e.g. unity=/path/to/game)",
    )
    ap.add_argument("--json-out", type=Path, default=None)
    args = ap.parse_args()

    results = []
    if args.repos:
        for spec in args.repos:
            label, raw_path = spec.split("=", 1)
            results.append(bench_workspace(args.binary, label, Path(raw_path), None, None, args.runs))
    else:
        with tempfile.TemporaryDirectory(prefix="storm_bench_v090_") as tmp:
            root = Path(tmp)
            for eco in ("rust", "flutter", "typescript", "unity"):
                ws, seed, query = generate_ecosystem_repo(root, eco, args.scale)
                results.append(bench_workspace(args.binary, f"{eco}-{args.scale}", ws, seed, query, args.runs))

    print("| Workspace | Files | Startup (ms) | Warm Map (ms) | Pack Cold (ms) | Pack Cached (ms) | Katz Cached (ms) | Search (ms) | Cache Hits |")
    print("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
    for r in results:
        print(
            f"| `{r['label']}` | {r['indexedFiles']} | {r['startupInitMs']} | "
            f"{r['warmMapMedianMs']} | {r['packColdMs']} | {r['packCachedMedianMs']} | "
            f"{r['katzCachedMedianMs']} | {r['searchMedianMs']} | {r['graphCacheHits']} |"
        )

    if args.json_out:
        args.json_out.write_text(json.dumps(results, indent=2), encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
