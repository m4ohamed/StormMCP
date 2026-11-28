#!/usr/bin/env python3
"""Real-world Git-History Eval: StormMCP `storm_pack_context` vs grep baseline.

Extracts up to N real multi-file commits from a git repository's history.
For each commit touching 2..=8 existing source files, uses the first file as
the seed and measures whether `storm_pack_context` retrieves the other files
that were actually edited together in that commit.

Usage:
    python3 scripts/git_history_eval.py --bin ./target/release/storm-mcp --repo /path/to/repo --commits 50 --budget 4000
"""

import argparse
import json
from pathlib import Path
import re
import statistics
import subprocess
import sys

SOURCE_EXTS = {".rs", ".dart", ".ts", ".tsx", ".js", ".jsx", ".py", ".c", ".h", ".cpp", ".hpp"}


class McpClient:
    def __init__(self, binary: Path, root: Path):
        self.p = subprocess.Popen(
            [str(binary), str(root)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
        )
        self._id = 0

    def tool(self, name: str, args: dict | None = None) -> dict:
        self._id += 1
        req = {
            "jsonrpc": "2.0",
            "id": self._id,
            "method": "tools/call",
            "params": {"name": name, "arguments": args or {}},
        }
        assert self.p.stdin and self.p.stdout
        self.p.stdin.write(json.dumps(req) + "\n")
        self.p.stdin.flush()
        line = self.p.stdout.readline()
        resp = json.loads(line)
        return json.loads(resp["result"]["content"][0]["text"])

    def close(self):
        self.p.kill()
        self.p.wait()


def extract_multifile_commits(repo: Path, max_commits: int) -> list[tuple[str, list[str]]]:
    out = subprocess.check_output(
        ["git", "-C", str(repo), "log", "--no-merges", "--name-only", "--pretty=format:COMMIT:%H", "-n", "400"],
        text=True,
        errors="ignore",
    )
    commits: list[tuple[str, list[str]]] = []
    cur_sha: str | None = None
    cur_files: list[str] = []

    def flush():
        if not cur_sha:
            return
        valid = []
        seen = set()
        for f in cur_files:
            rel = f.strip().replace("\\", "/")
            if not rel or rel in seen:
                continue
            p = repo / rel
            if p.is_file() and p.suffix.lower() in SOURCE_EXTS:
                if not any(part in {"tests", "benches", "examples", "target"} for part in p.parts):
                    valid.append(rel)
                    seen.add(rel)
        if 2 <= len(valid) <= 8:
            commits.append((cur_sha, valid))

    for line in out.splitlines():
        if line.startswith("COMMIT:"):
            flush()
            cur_sha = line[len("COMMIT:"):].strip()
            cur_files = []
        elif line.strip():
            cur_files.append(line.strip())
    flush()
    return commits[:max_commits]


def est_tokens(text: str) -> int:
    return max(1, len(text) // 4)


def grep_baseline(repo: Path, all_files: list[str], seed_rel: str, budget: int) -> tuple[set[str], int]:
    """Files mentioning the seed file stem, bounded by the same token budget."""
    stem = Path(seed_rel).stem
    if stem in {"lib", "mod", "main", "index"} and len(Path(seed_rel).parts) >= 2:
        stem = Path(seed_rel).parts[-2].replace("-", "_")
    word = re.compile(rf"\b{re.escape(stem)}\b")

    seed_text = (repo / seed_rel).read_text(encoding="utf-8", errors="ignore")
    used = min(budget, est_tokens(seed_text))
    found: set[str] = set()

    for rel in all_files:
        if rel == seed_rel:
            continue
        txt = (repo / rel).read_text(encoding="utf-8", errors="ignore")
        if word.search(txt):
            toks = est_tokens(txt)
            if used + toks <= budget:
                found.add(rel)
                used += toks
    return found, used


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True, help="Path to storm-mcp binary")
    ap.add_argument("--repo", required=True, help="Path to git repository")
    ap.add_argument("--commits", type=int, default=50, help="Max multi-file commits to evaluate")
    ap.add_argument("--budget", type=int, default=4000, help="Token budget per query")
    args = ap.parse_args()

    binary = Path(args.bin).resolve()
    repo = Path(args.repo).resolve()
    commits = extract_multifile_commits(repo, args.commits)
    if not commits:
        print("No qualifying multi-file commits found.", file=sys.stderr)
        return 1

    all_files = sorted(
        str(p.relative_to(repo)).replace("\\", "/")
        for p in repo.rglob("*")
        if p.is_file()
        and p.suffix.lower() in SOURCE_EXTS
        and not any(part in {".git", "target", "node_modules", "build"} for part in p.parts)
    )

    client = McpClient(binary, repo)
    ws_map = client.tool("storm_workspace_map")

    storm_rows = []
    grep_rows = []
    try:
        for _sha, files in commits:
            seed = files[0]
            truth = set(files[1:])

            rep = client.tool("storm_pack_context", {"targetFile": seed, "budgetTokens": args.budget})
            got = {sl["file"] for sl in rep.get("slices", []) if sl["file"] != seed}
            hits = len(got & truth)
            s_rec = hits / len(truth)
            s_prec = hits / len(got) if got else 0.0
            s_hit = 1.0 if hits > 0 else 0.0
            storm_rows.append((s_rec, s_prec, s_hit, rep.get("used_tokens", 0)))

            g_got, g_toks = grep_baseline(repo, all_files, seed, args.budget)
            g_hits = len(g_got & truth)
            g_rec = g_hits / len(truth)
            g_prec = g_hits / len(g_got) if g_got else 0.0
            g_hit = 1.0 if g_hits > 0 else 0.0
            grep_rows.append((g_rec, g_prec, g_hit, g_toks))
    finally:
        client.close()

    def summarize(rows):
        rec = statistics.mean(r[0] for r in rows)
        prec = statistics.mean(r[1] for r in rows)
        hit = statistics.mean(r[2] for r in rows)
        toks = statistics.mean(r[3] for r in rows)
        f1 = (2 * rec * prec / (rec + prec)) if (rec + prec) > 0 else 0.0
        return rec, prec, f1, hit, toks

    s_rec, s_prec, s_f1, s_hit, s_toks = summarize(storm_rows)
    g_rec, g_prec, g_f1, g_hit, g_toks = summarize(grep_rows)

    print(f"# Real Git-History Eval: {repo.name}")
    print(f"- Indexed files: {ws_map.get('indexedFiles')} | Evaluated commits: {len(commits)} | Budget: {args.budget} tokens\n")
    print("| Method | Recall | Precision | F1 | Commit Hit-Rate | Mean Tokens |")
    print("| --- | --- | --- | --- | --- | --- |")
    print(f"| `storm_pack_context` | {s_rec:.3f} | {s_prec:.3f} | {s_f1:.3f} | {s_hit*100:.1f}% | {s_toks:.0f} |")
    print(f"| `grep` baseline | {g_rec:.3f} | {g_prec:.3f} | {g_f1:.3f} | {g_hit*100:.1f}% | {g_toks:.0f} |")
    return 0


if __name__ == "__main__":
    sys.exit(main())
