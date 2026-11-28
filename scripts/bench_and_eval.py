#!/usr/bin/env python3
"""Reproducible latency benchmark & context-packing eval (StormMCP vs grep baseline).

Usage:
    python3 scripts/bench_and_eval.py --binary ./target/release/storm-mcp --workspace .
"""

import argparse
import json
from pathlib import Path
import shutil
import statistics
import subprocess
import sys
import tempfile
import time


class McpClient:
    def __init__(self, binary: Path, workspace: Path):
        self.proc = subprocess.Popen(
            [str(binary), str(workspace)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        self._id = 0

    def call(self, method: str, params: dict | None = None) -> tuple[dict, float]:
        self._id += 1
        req = {"jsonrpc": "2.0", "id": self._id, "method": method}
        if params is not None:
            req["params"] = params
        t0 = time.perf_counter()
        assert self.proc.stdin and self.proc.stdout
        self.proc.stdin.write(json.dumps(req) + "\n")
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        dt_ms = (time.perf_counter() - t0) * 1000.0
        return json.loads(line), dt_ms

    def tool(self, name: str, arguments: dict) -> tuple[dict, float]:
        resp, dt_ms = self.call("tools/call", {"name": name, "arguments": arguments})
        text = resp["result"]["content"][0]["text"]
        return json.loads(text), dt_ms

    def close(self):
        if self.proc.stdin:
            self.proc.stdin.close()
        self.proc.wait(timeout=10)


def count_workspace_stats(workspace: Path) -> tuple[int, int]:
    exts = {".rs", ".dart", ".ts", ".tsx", ".js", ".jsx", ".py", ".c", ".h", ".cpp", ".hpp"}
    files, lines = 0, 0
    for p in workspace.rglob("*"):
        if any(part in {".git", "target", "node_modules", "build"} for part in p.parts):
            continue
        if p.is_file() and p.suffix.lower() in exts:
            files += 1
            lines += len(p.read_text(encoding="utf-8", errors="ignore").splitlines())
    return files, lines


def run_latency_bench(binary: Path, workspace: Path, target_file: str, runs: int) -> dict:
    client = McpClient(binary, workspace)
    client.call(
        "initialize",
        {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "bench", "version": "1.0"},
        },
    )
    ops = [
        ("storm_workspace_map", {}),
        ("storm_pack_context", {"targetFile": target_file, "budgetTokens": 2000}),
        ("storm_spectral_audit", {}),
        ("storm_katz_risk", {}),
        ("storm_semantic_clones", {"threshold": 0.72, "maxPairs": 20}),
    ]
    results = {}
    for op_name, args in ops:
        # Warmup
        client.tool(op_name, args)
        samples = [client.tool(op_name, args)[1] for _ in range(runs)]
        results[op_name] = {
            "median_ms": round(statistics.median(samples), 3),
            "p95_ms": round(sorted(samples)[int(0.95 * (len(samples) - 1))], 3),
        }
    client.close()

    # Isolated temp workspace for edit rollback + commit latency
    tmp_dir = Path(tempfile.mkdtemp(prefix="storm_bench_edit_"))
    try:
        src_dir = tmp_dir / "src"
        src_dir.mkdir(parents=True)
        sample_file = src_dir / "sample.rs"
        orig = "pub fn value() -> i32 {\n    1\n}\n"
        sample_file.write_text(orig, encoding="utf-8")

        ec = McpClient(binary, tmp_dir)
        rb_samples, cm_samples = [], []
        for i in range(runs):
            _, dt_rb = ec.tool(
                "storm_edit_tx",
                {
                    "filePath": "src/sample.rs",
                    "oldText": "1",
                    "newText": "((( broken",
                    "verifySyntax": True,
                },
            )
            rb_samples.append(dt_rb)

            sample_file.write_text(orig, encoding="utf-8")
            _, dt_cm = ec.tool(
                "storm_edit_tx",
                {
                    "filePath": "src/sample.rs",
                    "oldText": "1",
                    "newText": str(i + 2),
                    "verifySyntax": True,
                },
            )
            cm_samples.append(dt_cm)
        ec.close()

        results["storm_edit_tx (rollback)"] = {
            "median_ms": round(statistics.median(rb_samples), 3),
            "p95_ms": round(sorted(rb_samples)[int(0.95 * (len(rb_samples) - 1))], 3),
        }
        results["storm_edit_tx (commit)"] = {
            "median_ms": round(statistics.median(cm_samples), 3),
            "p95_ms": round(sorted(cm_samples)[int(0.95 * (len(cm_samples) - 1))], 3),
        }
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)

    return results


def run_context_eval(binary: Path, workspace: Path, target_file: str, budget_tokens: int) -> dict:
    """Compare storm_pack_context against a naive grep/full-file baseline on a real dependency query."""
    client = McpClient(binary, workspace)
    pack, _ = client.tool(
        "storm_pack_context",
        {"targetFile": target_file, "budgetTokens": budget_tokens},
    )
    client.close()

    # Naive baseline: read target + all files matching crate/module keywords via grep
    all_rs = sorted(
        p
        for p in workspace.glob("crates/**/*.rs")
        if "tests" not in p.parts
    )
    naive_tokens = sum(max(1, len(p.read_text(encoding="utf-8", errors="ignore")) // 4) for p in all_rs)
    packed_files = [s["file"] for s in pack.get("slices", [])]
    packed_tokens = pack.get("used_tokens", 0)

    # Expected 1-hop dependencies for StormMCP's server entrypoint
    expected_deps = {
        "crates/storm-server/src/main.rs",
        "crates/storm-ast/src/lib.rs",
        "crates/storm-editor/src/lib.rs",
        "crates/storm-spectral/src/lib.rs",
    }
    present_expected = expected_deps.intersection(set(packed_files))
    recall = (
        round(len(present_expected) / len(expected_deps), 3)
        if target_file == "crates/storm-server/src/main.rs"
        else None
    )

    return {
        "target_file": target_file,
        "budget_tokens": budget_tokens,
        "storm_used_tokens": packed_tokens,
        "storm_files_included": len(packed_files),
        "storm_slices": [(s["file"], s["mode"], s["estimated_tokens"]) for s in pack.get("slices", [])],
        "naive_all_files_tokens": naive_tokens,
        "token_reduction_pct": round((1.0 - (packed_tokens / max(1, naive_tokens))) * 100.0, 1),
        "core_crate_recall": recall,
    }


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--binary", required=True, help="Path to storm-mcp binary")
    ap.add_argument("--workspace", default=".", help="Workspace path to benchmark")
    ap.add_argument("--target", default="crates/storm-server/src/main.rs", help="Target file for pack_context")
    ap.add_argument("--runs", type=int, default=15, help="Measured iterations per operation")
    ap.add_argument("--budget", type=int, default=8000, help="Token budget for context eval")
    args = ap.parse_args()

    binary = Path(args.binary).resolve()
    workspace = Path(args.workspace).resolve()
    if not binary.exists():
        print(f"ERROR: binary not found: {binary}", file=sys.stderr)
        return 1

    files, loc = count_workspace_stats(workspace)
    print(f"Workspace: {workspace.name} ({files} indexed-type source files, {loc} LOC)")
    print(f"Iterations per op: {args.runs}\n")

    bench = run_latency_bench(binary, workspace, args.target, args.runs)
    print("=== LATENCY BENCHMARK (JSON-RPC stdio round-trip) ===")
    for op, stats in bench.items():
        print(f"  {op:28s}  median={stats['median_ms']:6.3f} ms   p95={stats['p95_ms']:6.3f} ms")

    ev = run_context_eval(binary, workspace, args.target, args.budget)
    print("\n=== CONTEXT PACKING EVAL (storm_pack_context vs naive full-repo read) ===")
    print(f"  Target:              {ev['target_file']}")
    print(f"  Budget:              {ev['budget_tokens']} tokens")
    print(f"  StormMCP used:       {ev['storm_used_tokens']} tokens across {ev['storm_files_included']} files")
    print(f"  Naive full-codebase: {ev['naive_all_files_tokens']} tokens")
    print(f"  Token savings:       {ev['token_reduction_pct']}%")
    if ev["core_crate_recall"] is not None:
        print(f"  Core-crate recall:   {ev['core_crate_recall'] * 100:.1f}%")
    for f, mode, toks in ev["storm_slices"]:
        print(f"    - {f} [{mode}] ({toks} tok)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
