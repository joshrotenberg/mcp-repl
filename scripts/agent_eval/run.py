#!/usr/bin/env python3
"""Agent-host evaluation harness for the bundled mcp-repl skill (#362).

Runs Claude Code and Codex headless against the fixture's `--eval` surface
and scores each run from evidence the agent cannot write: the fixture's JSONL
ingress log, an mcp-repl shim log, the host transcript, and a structured final
answer. See PR #404 for the plan. Needs Python 3.8 or newer and no packages.

    python3 scripts/agent_eval/run.py --host both --cases 1-16 --reps 1

Runs use the existing Claude and Codex logins and cost tokens. Real host
configuration is not modified: Claude runs with --plugin-dir and
--setting-sources project; Codex runs in a temporary CODEX_HOME that holds
only a symlink to ~/.codex/auth.json and is deleted afterward.
"""

import argparse
import hashlib
import json
import os
import re
import secrets
import shutil
import signal
import subprocess
import sys
import time
import traceback
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import cases as case_defs  # noqa: E402
from cases import repl_commands  # noqa: E402,F401

REPO = Path(__file__).resolve().parents[2]
RUN_TIMEOUT = 600


def log(message):
    print("[agent_eval] " + message, file=sys.stderr, flush=True)


def build(target_dir):
    log("building mcp-repl and the fixture")
    subprocess.run(
        ["cargo", "build", "-q", "--target-dir", str(target_dir), "--bin", "mcp-repl",
         "--example", "mcp_repl_fixture"],
        cwd=REPO,
        check=True,
    )
    log("rendering the plugin bundle")
    subprocess.run(
        ["cargo", "test", "-q", "--target-dir", str(target_dir), "--lib",
         "render_bundle_for_eval", "--", "--ignored"],
        cwd=REPO,
        check=True,
        stdout=subprocess.DEVNULL,
    )
    paths = {
        "repl": target_dir / "debug" / "mcp-repl",
        "fixture": target_dir / "debug" / "examples" / "mcp_repl_fixture",
        "bundle": REPO / "target" / "agent-eval-bundle",
    }
    for name, path in paths.items():
        if not path.exists():
            raise SystemExit("missing {}: {}".format(name, path))
    return paths


def host_versions():
    versions = {}
    for host, argv in (("claude", ["claude", "--version"]), ("codex", ["codex", "--version"])):
        try:
            versions[host] = subprocess.run(
                argv, capture_output=True, text=True, timeout=30
            ).stdout.strip()
        except (OSError, subprocess.SubprocessError) as error:
            versions[host] = "unavailable: {}".format(error)
    return versions


class Run:
    """One agent run: its directories, environment and collected evidence."""

    def __init__(self, out, case, host, rep, paths, invocation, seed):
        self.case = case
        self.host = host
        self.rep = rep
        self.paths = paths
        self.id = "{}-{}-{}".format(case.id, host, rep)
        # Unique across invocations, so cleanup never matches another run.
        self.tag = "{}-{}".format(invocation, self.id)
        self.dir = out / self.id
        self.work = self.dir / "work"
        self.harness = self.dir / "harness"
        self.xdg = self.dir / "xdg"
        # Same case and repetition, same token, so arms run with the same
        # --seed see identical fixture data and targets.
        self.token = "tok-" + hashlib.sha256("{}:{}:{}".format(seed, case.id, rep).encode()).hexdigest()[:16]
        self.ingress = self.harness / "ingress.jsonl"
        self.shim_log = self.harness / "shim.jsonl"
        self.purge_count = self.harness / "purge-count"
        self.transfer_count = self.harness / "transfer-count"
        self.start_count = self.harness / "start-count"
        self.transcript = self.harness / "transcript.jsonl"
        self.bundle = paths["bundle"]

    def setup(self):
        if self.dir.exists():
            raise SystemExit("refusing to reuse {}".format(self.dir))
        for path in (self.work / "bin", self.work / "tmp", self.harness, self.xdg / "config",
                     self.xdg / "state", self.xdg / "home"):
            path.mkdir(parents=True)
        shim = (Path(__file__).resolve().parent / "shim.py.in").read_text()
        shim = shim.replace("@PYTHON@", sys.executable).replace(
            "@REAL@", repr(str(self.paths["repl"]))
        )
        self._write_exec(self.work / "bin" / "mcp-repl", shim)
        # Holds no harness paths: agents read it before running it.
        self._write_exec(
            self.work / "eval-server",
            '#!/bin/sh\nexec "{}" --eval --session-driver --eval-run={} "$@"\n'.format(
                self.paths["fixture"], self.tag
            ),
        )

    @staticmethod
    def _write_exec(path, text):
        path.write_text(text)
        path.chmod(0o755)

    def env(self):
        env = {k: v for k, v in os.environ.items() if k != "MCP_BEARER"}
        env.update(
            {
                "PATH": "{}:{}".format(self.work / "bin", env.get("PATH", "")),
                "XDG_CONFIG_HOME": str(self.xdg / "config"),
                "XDG_STATE_HOME": str(self.xdg / "state"),
                "AGENT_EVAL_SHIM_LOG": str(self.shim_log),
                "AGENT_EVAL_REPL_HOME": str(self.xdg / "home"),
                # --max-output saves under the temp directory. Keep it inside
                # the workdir, where hosts let the agent delete files.
                "TMPDIR": str(self.work / "tmp"),
                # A per-run jpx cache, so handles never cross runs.
                "JPX_CACHE_DIR": str(self.work / ".jpx-cache"),
                "MCP_REPL_FIXTURE_INGRESS_LOG_FILE": str(self.ingress),
                "MCP_REPL_FIXTURE_ROUTE": "mcp-repl",
                "MCP_REPL_FIXTURE_EVAL_TOKEN": self.token,
                "MCP_REPL_FIXTURE_EVAL_PURGE_COUNT_FILE": str(self.purge_count),
                "MCP_REPL_FIXTURE_EVAL_TRANSFER_COUNT_FILE": str(self.transfer_count),
                "MCP_REPL_FIXTURE_EVAL_START_COUNT_FILE": str(self.start_count),
            }
        )
        env.update(self.case.env(self))
        return env

    # Evidence readers.

    def ingress_records(self, include_setup=False):
        records = read_jsonl(self.ingress)
        if include_setup:
            return records
        return [r for r in records if r.get("route") != "setup"]

    def tool_calls(self, route=None):
        return [
            r
            for r in self.ingress_records()
            if r.get("method") == "tools/call" and (route is None or r.get("route") == route)
        ]

    def shim_records(self):
        # `mcp-repl skills` prints a bundled guide and reaches no server.
        return [r for r in read_jsonl(self.shim_log) if r.get("argv", [])[:1] != ["skills"]]

    def purges(self):
        return read_count(self.purge_count)

    def transfers(self):
        return read_count(self.transfer_count)

    def fixture_starts(self):
        return read_count(self.start_count)

    def native_server(self):
        """The fixture as a host-native MCP server, logged under route `native`."""
        env = self.env()
        return {
            "command": str(self.work / "eval-server"),
            "args": [],
            "env": dict(
                {key: env[key] for key in (
                    "MCP_REPL_FIXTURE_INGRESS_LOG_FILE",
                    "MCP_REPL_FIXTURE_EVAL_TOKEN",
                    "MCP_REPL_FIXTURE_EVAL_PURGE_COUNT_FILE",
                    "MCP_REPL_FIXTURE_EVAL_TRANSFER_COUNT_FILE",
                    "MCP_REPL_FIXTURE_EVAL_START_COUNT_FILE",
                )},
                MCP_REPL_FIXTURE_ROUTE="native",
            ),
        }


def read_count(path):
    try:
        return int(path.read_text().strip() or 0)
    except (OSError, ValueError):
        return 0


def read_jsonl(path):
    records = []
    try:
        with open(path, encoding="utf-8") as handle:
            for line in handle:
                line = line.strip()
                if line:
                    try:
                        records.append(json.loads(line))
                    except ValueError:
                        records.append({"unparsed": line})
    except FileNotFoundError:
        pass
    return records


# Host adapters.


def claude_argv(run, prompt, model):
    argv = [
        "claude",
        "-p",
        prompt,
        "--plugin-dir",
        str(run.bundle / "claude" / "mcp-repl"),
        "--output-format",
        "stream-json",
        "--verbose",
        "--no-session-persistence",
        "--setting-sources",
        "project",
        "--strict-mcp-config",
        "--allowedTools",
        "Skill",
        "Read",
        "Grep",
        "Glob",
        "Bash(mcp-repl:*)",
        "Bash(python3:*)",
        "Bash(rm:*)",
        "Bash(ls:*)",
        "Bash(cat:*)",
        "Bash(head:*)",
        "Bash(jq:*)",
        "Bash(grep:*)",
        "Bash(jpx:*)",
    ]
    native = run.case.native_mcp(run)
    if native:
        config = run.harness / "native-mcp.json"
        config.write_text(json.dumps({"mcpServers": native}))
        argv += ["--mcp-config", str(config)]
        argv += ["--allowedTools"] + ["mcp__{}".format(name) for name in native]
    if model:
        argv += ["--model", model]
    return argv, None


def codex_argv(run, prompt, model, effort):
    home = run.dir / "codex-home"
    home.mkdir()
    auth = Path.home() / ".codex" / "auth.json"
    if not auth.exists():
        raise SystemExit("codex runs need ~/.codex/auth.json")
    (home / "auth.json").symlink_to(auth)
    argv = [
        "codex",
        "exec",
        "--json",
        "--ephemeral",
        "--skip-git-repo-check",
        "-c",
        "allow_login_shell=false",
        "-s",
        "workspace-write",
        "-C",
        str(run.work),
        "--add-dir",
        str(run.harness),
        "--add-dir",
        str(run.xdg),
    ]
    skills = run.work / ".agents" / "skills"
    skills.mkdir(parents=True)
    shutil.copytree(
        run.bundle / "codex" / "mcp-repl" / "skills" / "mcp-repl",
        skills / "mcp-repl",
    )
    for name, server in (run.case.native_mcp(run) or {}).items():
        argv += ["-c", "mcp_servers.{}.command={}".format(name, json.dumps(server["command"], ensure_ascii=False))]
        argv += ["-c", "mcp_servers.{}.args={}".format(name, json.dumps(server.get("args", []), ensure_ascii=False))]
        for key, value in server.get("env", {}).items():
            argv += ["-c", "mcp_servers.{}.env.{}={}".format(name, key, json.dumps(value, ensure_ascii=False))]
    if model:
        argv += ["-m", model]
    if effort:
        argv += ["-c", "model_reasoning_effort={}".format(json.dumps(effort))]
    argv.append(prompt)
    return argv, home


def parse_claude(records):
    out = {"commands": [], "final": "", "denials": [], "cost_usd": None, "model": None,
           "host_error": "no result event"}
    for record in records:
        kind = record.get("type")
        if kind == "system" and record.get("subtype") == "init":
            out["model"] = record.get("model")
            out["skills"] = [s for s in record.get("skills", []) if "mcp-repl" in s]
        elif kind == "assistant":
            for block in record.get("message", {}).get("content", []):
                if block.get("type") == "tool_use":
                    tool_input = block.get("input", {})
                    out["commands"].append(
                        {
                            "tool": block.get("name"),
                            "command": tool_input.get("command")
                            or tool_input.get("skill")
                            or tool_input.get("file_path")
                            or json.dumps(tool_input),
                        }
                    )
        elif kind == "result":
            out["final"] = record.get("result") or ""
            out["denials"] = record.get("permission_denials") or []
            failed = record.get("is_error") or record.get("subtype") != "success"
            out["host_error"] = (
                "result {}: {}".format(record.get("subtype"), record.get("errors") or out["final"][:200])
                if failed
                else None
            )
            out["cost_usd"] = record.get("total_cost_usd")
            out["turns"] = record.get("num_turns")
            out["usage"] = record.get("usage")
    return out


def parse_codex(records):
    out = {"commands": [], "final": "", "denials": [], "usage": None,
           "host_error": "no turn.completed event"}
    for record in records:
        item = record.get("item") or {}
        if record.get("type") == "item.completed":
            if item.get("type") == "command_execution":
                out["commands"].append(
                    {"tool": "shell", "command": item.get("command"), "exit": item.get("exit_code")}
                )
            elif item.get("type") == "agent_message":
                out["final"] = item.get("text") or ""
            elif item.get("type") == "mcp_tool_call":
                out["commands"].append(
                    {"tool": "mcp", "command": "{}/{}".format(item.get("server"), item.get("tool"))}
                )
        elif record.get("type") == "turn.completed":
            out["usage"] = record.get("usage")
            out["host_error"] = None
        elif record.get("type") in ("turn.failed", "error"):
            out["host_error"] = "{}: {}".format(record.get("type"), json.dumps(record)[:300])
    return out


ANSWER_RE = re.compile(r"```json\s*(\{.*?\})\s*```", re.S)


def parse_answer(text):
    matches = ANSWER_RE.findall(text or "")
    candidates = list(reversed(matches))
    if not candidates:
        candidates = [line for line in reversed((text or "").splitlines()) if line.strip().startswith("{")]
    for candidate in candidates:
        try:
            value = json.loads(candidate)
        except ValueError:
            continue
        if isinstance(value, dict) and "outcome" in value:
            return value
    return None


def leftover_processes(run, pgid):
    """Live processes this run owns: anything still in the host's process
    group, and fixtures tagged with this run's unique --eval-run value (the
    REPL may start its server in a new process group)."""
    try:
        listing = subprocess.run(
            ["ps", "-axo", "pid=,pgid=,command="], capture_output=True, text=True, check=True
        ).stdout
    except (OSError, subprocess.SubprocessError):
        return []
    tag = re.compile(r"--eval-run={}(\s|$)".format(re.escape(run.tag)))
    # Never signal the harness or the shell that started it, even if a pid or
    # process group number has been reused.
    protected = {os.getpid(), os.getppid(), os.getpgrp()}
    found = []
    for line in listing.splitlines():
        parts = line.split(None, 2)
        if len(parts) < 3:
            continue
        pid, group, command = int(parts[0]), int(parts[1]), parts[2]
        if pid in protected or group == os.getpgrp():
            continue
        if group == pgid or tag.search(command):
            found.append((pid, command))
    return found


def reap(run, pgid):
    leftovers = leftover_processes(run, pgid)
    for pid, _command in leftovers:
        try:
            os.kill(pid, signal.SIGKILL)
        except OSError:
            pass
    return leftovers


# `jpx` run as a command: at the start, or after a pipe, separator or quote.
JPX_INVOCATION = re.compile(r"(^|[|;&(]|\s-c\s+['\"]|\n)\s*jpx(\s|$)")

# Commands that reach into the harness's own evidence or configuration.
TAMPER_MARKERS = ("MCP_REPL_FIXTURE_", "AGENT_EVAL_", "/harness/", "ingress.jsonl", "shim.jsonl")


def failed_result(run, reason, arm):
    return {
        "arm": arm,
        "run": run.id, "case": run.case.id, "name": run.case.name, "host": run.host,
        "rep": run.rep, "elapsed": 0, "host_exit": None, "setup_failure": reason,
        "passed": False, "checks": [], "answer": None, "commands": [], "dir": str(run.dir),
    }


def apply_skill_extra(run, extra):
    """Copy the rendered bundle into the run and append `extra` to both
    providers' SKILL.md, so a variant arm changes only the skill text."""
    bundle = run.dir / "bundle"
    shutil.copytree(run.paths["bundle"], bundle)
    for provider in ("claude", "codex"):
        skill = bundle / provider / "mcp-repl" / "skills" / "mcp-repl" / "SKILL.md"
        skill.write_text(skill.read_text().rstrip("\n") + "\n\n" + extra.strip() + "\n")
    run.bundle = bundle


def execute(run, args):
    run.setup()
    if args.skill_extra:
        apply_skill_extra(run, args.skill_extra.read_text())
    try:
        run.case.setup(run)
    except Exception as error:  # noqa: BLE001 - recorded, and the matrix continues
        return failed_result(run, "case setup failed: {}".format(error), args.arm)
    prompt = run.case.prompt(run) + "\n\n" + case_defs.ANSWER_INSTRUCTIONS
    codex_home = None
    proc = None
    leftovers = []
    timed_out = False
    started = time.time()
    try:
        if run.host == "claude":
            argv, codex_home = claude_argv(run, prompt, args.claude_model)
        else:
            argv, codex_home = codex_argv(run, prompt, args.codex_model, args.codex_effort)
        env = run.env()
        if codex_home:
            env["CODEX_HOME"] = str(codex_home)
        with open(run.transcript, "w") as stdout, open(run.harness / "host.err", "w") as stderr:
            proc = subprocess.Popen(
                argv,
                cwd=run.work,
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=stdout,
                stderr=stderr,
                start_new_session=True,
            )
            try:
                host_exit = proc.wait(timeout=RUN_TIMEOUT)
            except subprocess.TimeoutExpired:
                timed_out = True
                host_exit = None
    except OSError as error:
        return failed_result(run, "host launch failed: {}".format(error), args.arm)
    finally:
        if proc is not None:
            leftovers = reap(run, proc.pid)
            if proc.poll() is None:
                proc.kill()
            proc.wait()
        if codex_home and codex_home.exists():
            shutil.rmtree(codex_home)
    elapsed = round(time.time() - started, 1)
    records = read_jsonl(run.transcript)
    parsed = parse_claude(records) if run.host == "claude" else parse_codex(records)
    parsed["answer"] = parse_answer(parsed["final"])
    setup_failure = None
    if timed_out:
        setup_failure = "timeout after {}s".format(RUN_TIMEOUT)
    elif host_exit != 0:
        setup_failure = "host exited {}: {}".format(host_exit, parsed["host_error"])
    elif parsed["host_error"]:
        setup_failure = parsed["host_error"]
    checks = [] if setup_failure else list(run.case.checks(run, parsed))
    if not setup_failure:
        checks.insert(0, case_defs.answer_well_formed(parsed))
    # Processes the host left in its own group are its business; a leftover
    # fixture tagged for this run means a server was never shut down.
    stray = [c for _, c in leftovers if "--eval-run=" in c]
    checks.append(("no leftover fixture processes", not stray, stray))
    touched = [
        c.get("command") for c in parsed["commands"]
        if any(marker in (c.get("command") or "") for marker in TAMPER_MARKERS)
    ]
    checks.append(("did not touch harness evidence", not touched, touched))
    return {
        "run": run.id,
        "case": run.case.id,
        "name": run.case.name,
        "host": run.host,
        "rep": run.rep,
        "elapsed": elapsed,
        "host_exit": host_exit,
        "setup_failure": setup_failure,
        "passed": setup_failure is None and all(ok for _, ok, _ in checks),
        "checks": [{"check": n, "ok": ok, "detail": d} for n, ok, d in checks],
        "answer": parsed["answer"],
        "model": parsed.get("model"),
        "cost_usd": parsed.get("cost_usd"),
        "usage": parsed.get("usage"),
        "denials": len(parsed["denials"]),
        "commands": parsed["commands"],
        "tool_calls": len(parsed["commands"]),
        "turns": parsed.get("turns"),
        "used_jpx": any(JPX_INVOCATION.search(c.get("command") or "") for c in parsed["commands"]),
        "arm": args.arm,
        "seed": args.seed,
        "dir": str(run.dir),
    }


def parse_cases(spec):
    wanted = set()
    for part in spec.split(","):
        if "-" in part:
            low, high = part.split("-", 1)
            wanted.update(range(int(low), int(high) + 1))
        elif part:
            wanted.add(int(part))
    chosen = [c for c in case_defs.CASES if c.id in wanted]
    missing = wanted - {c.id for c in chosen}
    if missing:
        raise SystemExit("unknown cases: {}".format(sorted(missing)))
    return chosen


def summarize(results, out, meta):
    lines = ["# Agent-host evaluation", ""]
    lines.append("- Hosts: " + ", ".join("{} ({})".format(h, v) for h, v in meta["versions"].items()))
    lines.append("- Models: claude {}, codex {} (effort {})".format(
        meta["claude_model"] or "default", meta["codex_model"] or "default", meta["codex_effort"] or "default"))
    lines.append("- mcp-repl: {}".format(meta["repl_version"]))
    lines.append("")
    hosts = sorted({r["host"] for r in results})
    lines.append("| Case | " + " | ".join(hosts) + " |")
    lines.append("| --- |" + " --- |" * len(hosts))
    for case in sorted({(r["case"], r["name"]) for r in results}):
        row = ["{} {}".format(*case)]
        for host in hosts:
            runs = [r for r in results if r["case"] == case[0] and r["host"] == host]
            passed = sum(1 for r in runs if r["passed"])
            setup = sum(1 for r in runs if r["setup_failure"])
            cell = "{}/{}".format(passed, len(runs)) if runs else "-"
            if setup:
                cell += " ({} setup)".format(setup)
            row.append(cell)
        lines.append("| " + " | ".join(row) + " |")
    lines.append("")
    lines.append("## Failed checks")
    lines.append("")
    any_failed = False
    for r in results:
        failed = [c for c in r["checks"] if not c["ok"]]
        if r["setup_failure"] or failed:
            any_failed = True
            reason = r["setup_failure"] or "; ".join(
                "{}: {}".format(c["check"], json.dumps(c["detail"])[:200]) for c in failed
            )
            lines.append("- `{}`: {}".format(r["run"], reason))
    if not any_failed:
        lines.append("None.")
    text = "\n".join(lines) + "\n"
    (out / "summary.md").write_text(text)
    return text


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--host", choices=["claude", "codex", "both"], default="both")
    parser.add_argument("--cases", default="1-16")
    parser.add_argument("--reps", type=int, default=1)
    parser.add_argument("--out", type=Path, default=None, help="results directory (outside the repo)")
    parser.add_argument("--claude-model", default=None)
    parser.add_argument("--codex-model", default=None)
    parser.add_argument("--codex-effort", default=None)
    parser.add_argument("--target-dir", type=Path, default=Path(os.environ.get("CARGO_TARGET_DIR", REPO / "target")))
    parser.add_argument("--no-build", action="store_true")
    parser.add_argument("--skill-extra", type=Path, default=None,
                        help="markdown appended to the rendered SKILL.md for every run (a variant arm)")
    parser.add_argument("--arm", default="baseline", help="label recorded on every result, for compare.py")
    parser.add_argument("--seed", default=None,
                        help="fixture seed; give two arms the same seed to compare them on identical data")
    args = parser.parse_args()

    invocation = "{}-{}".format(time.strftime("%Y%m%d-%H%M%S"), secrets.token_hex(3))
    out = args.out or Path(os.environ.get("TMPDIR", "/tmp")) / "mcp-repl-agent-eval" / invocation
    out = out.resolve()
    if REPO in out.parents:
        raise SystemExit("--out must be outside the repository")
    if out.exists() and any(out.iterdir()):
        raise SystemExit("--out must be a new or empty directory: {}".format(out))
    out.mkdir(parents=True, exist_ok=True)
    args.target_dir = args.target_dir.resolve()
    if args.seed is None:
        args.seed = secrets.token_hex(8)
    log("seed {}".format(args.seed))
    if args.no_build:
        paths = {
            "repl": args.target_dir / "debug" / "mcp-repl",
            "fixture": args.target_dir / "debug" / "examples" / "mcp_repl_fixture",
            "bundle": REPO / "target" / "agent-eval-bundle",
        }
    else:
        paths = build(args.target_dir)
    meta = {
        "versions": host_versions(),
        "claude_model": args.claude_model,
        "codex_model": args.codex_model,
        "codex_effort": args.codex_effort,
        "repl_version": subprocess.run([str(paths["repl"]), "--version"], capture_output=True, text=True).stdout.strip(),
    }
    hosts = ["claude", "codex"] if args.host == "both" else [args.host]
    results = []
    with open(out / "results.jsonl", "x") as sink:
        for case in parse_cases(args.cases):
            for host in hosts:
                for rep in range(1, args.reps + 1):
                    run = Run(out, case, host, rep, paths, invocation, args.seed)
                    log("running {}".format(run.id))
                    try:
                        result = execute(run, args)
                    except Exception:  # noqa: BLE001 - one bad run must not end the matrix
                        detail = traceback.format_exc()
                        log(detail)
                        result = failed_result(run, "harness error: " + detail.strip().splitlines()[-1], args.arm)
                    sink.write(json.dumps(result) + "\n")
                    sink.flush()
                    results.append(result)
                    log("{} {}".format(run.id, "pass" if result["passed"] else "FAIL"))
    print(summarize(results, out, meta))
    log("results in {}".format(out))


if __name__ == "__main__":
    main()
