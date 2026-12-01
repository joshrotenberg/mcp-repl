#!/usr/bin/env python3
"""Compare agent-eval arms side by side.

    python3 scripts/agent_eval/compare.py RESULTS_DIR [RESULTS_DIR ...]

Each directory holds a results.jsonl from run.py. Runs are grouped by arm (the
`--arm` label), case and host. Input tokens count everything the model read:
for Claude, input plus cache reads and cache writes; for Codex, its reported
input tokens, which include cached ones. Medians are over passing runs only,
so an arm cannot look cheaper by giving up early; a missing usage figure is
counted in the "no usage" column rather than dropped silently. Turns are
Claude's own count; Codex reports no per-round figure, so compare tool calls
across hosts.
"""

import json
import statistics
import sys
from pathlib import Path


def input_tokens(result):
    usage = result.get("usage") or {}
    if result.get("host") == "claude":
        keys = ("input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens")
        return sum(usage.get(k) or 0 for k in keys) or None
    return usage.get("input_tokens")


def median(values):
    values = [v for v in values if v is not None]
    return statistics.median(values) if values else None


def fmt(value, digits=0):
    if value is None:
        return "-"
    if digits:
        return "{:.{}f}".format(value, digits)
    return "{:,}".format(int(round(value)))


def load(paths):
    results = []
    for path in paths:
        path = Path(path)
        source = path / "results.jsonl" if path.is_dir() else path
        with open(source, encoding="utf-8") as handle:
            results.extend(json.loads(line) for line in handle if line.strip())
    return results


def main():
    if len(sys.argv) < 2:
        raise SystemExit(__doc__)
    results = load(sys.argv[1:])
    groups = {}
    for r in results:
        groups.setdefault((r["case"], r.get("name", ""), r["host"], r.get("arm", "baseline")), []).append(r)
    lines = [
        "Medians over passing runs.",
        "",
        "| Case | Host | Arm | Pass | Input tokens | Turns (Claude) | Tool calls | Cost (USD) | Used jpx | No usage |",
        "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |",
    ]
    for (case, name, host, arm), runs in sorted(groups.items()):
        passed = [r for r in runs if r.get("passed")]
        lines.append("| {} {} | {} | {} | {}/{} | {} | {} | {} | {} | {}/{} | {} |".format(
            case, name, host, arm,
            len(passed), len(runs),
            fmt(median(input_tokens(r) for r in passed)),
            fmt(median(r.get("turns") for r in passed)),
            fmt(median(r.get("tool_calls") for r in passed)),
            fmt(median(r.get("cost_usd") for r in passed), 3),
            sum(1 for r in runs if r.get("used_jpx")), len(runs),
            sum(1 for r in passed if input_tokens(r) is None),
        ))
    print("\n".join(lines))


if __name__ == "__main__":
    main()
