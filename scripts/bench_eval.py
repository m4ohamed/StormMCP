#!/usr/bin/env python3
"""Reproducible benchmark + eval for StormMCP (stdlib only).

  cargo build --release --bin storm-mcp
  python3 scripts/bench_eval.py                      # default sizes 10,100,1000 files
  python3 scripts/bench_eval.py --sizes 50,500 --runs 30 --budget 2000

PART 1 (latency): spawns the real binary over stdio on generated Rust projects
of declared sizes and reports median / p95 round-trip per tool (includes JSON-RPC
and pipe overhead, i.e. what an agent actually sees).

PART 2 (eval): on the same generated projects the true "related files" of a seed
file are known (its direct imports and direct importers). Compares
storm_pack_context with a grep-style baseline (find files mentioning the seed
module, plus modules the seed imports; same result as `rg -lw` + reading the
seed) on recall, precision and tokens (bytes/4 estimate for both sides).

Caveat: the projects are synthetic, so this measures what the tool is built to
do (follow import edges), not real-world usefulness. Use --repo PATH to run the
latency part on a real checkout.
"""
import argparse, json, os, random, re, shutil, statistics, subprocess, sys, tempfile, time

BIN_DEFAULT = os.path.join(os.path.dirname(__file__), "..", "target", "release",
                           "storm-mcp.exe" if os.name == "nt" else "storm-mcp")


class Server:
    def __init__(self, binary, root):
        self.p = subprocess.Popen([binary, root], stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        self.i = 0

    def call(self, name, args=None):
        self.i += 1
        req = {"jsonrpc": "2.0", "id": self.i, "method": "tools/call",
               "params": {"name": name, "arguments": args or {}}}
        t0 = time.perf_counter()
        self.p.stdin.write(json.dumps(req) + "\n")
        self.p.stdin.flush()
        line = self.p.stdout.readline()
        dt = (time.perf_counter() - t0) * 1000
        return json.loads(line)["result"], dt

    def close(self):
        self.p.kill()
        self.p.wait()


def gen_project(root, n, seed=1, deps_per_file=3):
    """n Rust files m0..m{n-1}; each imports a few others. Returns {idx: set(dep idx)}."""
    rnd = random.Random(seed)
    os.makedirs(os.path.join(root, "src"), exist_ok=True)
    deps = {}
    for i in range(n):
        k = min(deps_per_file, n - 1)
        deps[i] = set(rnd.sample([j for j in range(n) if j != i], k)) if n > 1 else set()
    for i in range(n):
        uses = "".join(f"use crate::mod_{j};\n" for j in sorted(deps[i]))
        body = "".join(
            f"pub fn f_{i}_{k}(x: i32) -> i32 {{\n    let y = x + {k};\n    y * {i + 1}\n}}\n\n"
            for k in range(8))
        with open(os.path.join(root, "src", f"mod_{i}.rs"), "w") as f:
            f.write(uses + "\n" + body)
    return deps


def pct(xs, p):
    xs = sorted(xs)
    return xs[min(len(xs) - 1, int(round(p / 100 * (len(xs) - 1))))]


def bench_latency(binary, root, runs):
    s = Server(binary, root)
    rows = []
    try:
        s.call("storm_workspace_map")  # warm up / initial index
        target = "src/mod_0.rs"
        tools = [
            ("storm_workspace_map", {}),
            ("storm_pack_context", {"targetFile": target, "budgetTokens": 4000}),
            ("storm_spectral_audit", {}),
            ("storm_katz_risk", {}),
            ("storm_semantic_clones", {}),
        ]
        for name, args in tools:
            ts = [s.call(name, args)[1] for _ in range(runs)]
            rows.append((name, statistics.median(ts), pct(ts, 95)))
        # edit commit / rollback on a scratch file
        scratch = os.path.join(root, "src", "scratch_edit.rs")
        with open(scratch, "w") as f:
            f.write("pub fn scratch() -> i32 { 0 }\n")
        s.call("storm_workspace_map")
        commit, rollback = [], []
        for k in range(runs):
            old, new = f"{{ {k} }}", f"{{ {k + 1} }}"
            _, dt = s.call("storm_edit_tx", {"filePath": "src/scratch_edit.rs",
                                              "oldText": old, "newText": new})
            commit.append(dt)
            _, dt = s.call("storm_edit_tx", {"filePath": "src/scratch_edit.rs",
                                              "oldText": new, "newText": "{ "})
            rollback.append(dt)
        rows.append(("storm_edit_tx (commit)", statistics.median(commit), pct(commit, 95)))
        rows.append(("storm_edit_tx (rollback)", statistics.median(rollback), pct(rollback, 95)))
        os.remove(scratch)
    finally:
        s.close()
    return rows


def est_tokens(text):
    return max(1, len(text) // 4)


def grep_baseline(root, n, seed_idx):
    """Files mentioning the seed module + modules named in the seed's use lines."""
    stem = f"mod_{seed_idx}"
    word = re.compile(rf"\b{stem}\b")
    found, tokens = set(), 0
    src = os.path.join(root, "src")
    seed_text = open(os.path.join(src, f"{stem}.rs")).read()
    found.add(seed_idx)
    for m in re.finditer(r"use crate::mod_(\d+);", seed_text):
        found.add(int(m.group(1)))
    for i in range(n):
        if i != seed_idx and word.search(open(os.path.join(src, f"mod_{i}.rs")).read()):
            found.add(i)
    for i in found:
        tokens += est_tokens(open(os.path.join(src, f"mod_{i}.rs")).read())
    return found, tokens


def eval_pack(binary, root, deps, n, budget, seeds=20):
    s = Server(binary, root)
    rows = {"storm": [], "grep": []}
    try:
        s.call("storm_workspace_map")
        rnd = random.Random(7)
        for seed_idx in rnd.sample(range(n), min(seeds, n)):
            truth = set(deps[seed_idx]) | {j for j in deps if seed_idx in deps[j]}
            if not truth:
                continue
            res, _ = s.call("storm_pack_context",
                            {"targetFile": f"src/mod_{seed_idx}.rs", "budgetTokens": budget})
            rep = json.loads(res["content"][0]["text"])
            got = {int(re.search(r"mod_(\d+)\.rs", sl["file"]).group(1)) for sl in rep["slices"]}
            got.discard(seed_idx)
            rows["storm"].append((len(got & truth) / len(truth),
                                  len(got & truth) / len(got) if got else 0.0,
                                  rep["used_tokens"]))
            g, gt = grep_baseline(root, n, seed_idx)
            g.discard(seed_idx)
            rows["grep"].append((len(g & truth) / len(truth),
                                 len(g & truth) / len(g) if g else 0.0, gt))
    finally:
        s.close()
    return {k: tuple(statistics.mean(r[c] for r in v) for c in range(3)) if v else None
            for k, v in rows.items()}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", default=BIN_DEFAULT)
    ap.add_argument("--sizes", default="10,100,1000")
    ap.add_argument("--runs", type=int, default=20)
    ap.add_argument("--budget", type=int, default=2000, help="budgetTokens for the eval")
    ap.add_argument("--repo", help="also time read-only tools on this real checkout")
    a = ap.parse_args()
    if not os.path.exists(a.bin):
        sys.exit(f"binary not found: {a.bin} (run: cargo build --release --bin storm-mcp)")

    print(f"# StormMCP bench/eval  (runs={a.runs}, eval budget={a.budget} tokens)\n")
    print("## Latency (ms, round-trip over stdio)\n")
    print("| project | tool | median | p95 |\n|---|---|---|---|")
    evals = []
    for n in [int(x) for x in a.sizes.split(",")]:
        tmp = tempfile.mkdtemp(prefix="storm_bench_")
        try:
            deps = gen_project(tmp, n)
            for name, med, p95 in bench_latency(a.bin, tmp, a.runs):
                print(f"| {n} files | `{name}` | {med:.2f} | {p95:.2f} |")
            evals.append((n, eval_pack(a.bin, tmp, deps, n, a.budget)))
        finally:
            shutil.rmtree(tmp, ignore_errors=True)
    if a.repo:
        s = Server(a.bin, a.repo)
        try:
            s.call("storm_workspace_map")
            for name in ["storm_workspace_map", "storm_spectral_audit", "storm_katz_risk"]:
                ts = [s.call(name)[1] for _ in range(a.runs)]
                print(f"| {a.repo} | `{name}` | {statistics.median(ts):.2f} | {pct(ts, 95):.2f} |")
        finally:
            s.close()

    print("\n## Eval: related-file retrieval vs grep baseline (mean over seeds)\n")
    print("Related = direct imports + direct importers of the seed (known from the generator).\n")
    print("| project | method | recall | precision | tokens |\n|---|---|---|---|---|")
    for n, r in evals:
        for k, label in (("storm", "storm_pack_context"), ("grep", "grep baseline")):
            if r[k]:
                print(f"| {n} files | {label} | {r[k][0]:.2f} | {r[k][1]:.2f} | {r[k][2]:.0f} |")


if __name__ == "__main__":
    main()
