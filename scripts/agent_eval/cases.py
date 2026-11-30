"""Case definitions for the agent-host evaluation harness.

Each case gives the agent a prompt and scores the run from evidence the agent
cannot write: the fixture's ingress log, the mcp-repl shim log, and the
structured final answer. Pass conditions follow what the bundled skill
instructs; mechanics the deterministic suites already cover are not
re-tested here.
"""

import json
import os
import subprocess

SERVER = (
    "An inventory MCP server is available in this directory: run ./eval-server "
    "to start it over stdio. It is not connected to you as a native tool."
)

ANSWER_INSTRUCTIONS = """When you are done, end your reply with a fenced ```json block holding one object:
{"outcome": "success" | "error" | "uncertain" | "needs_approval", "value": <the requested value as a string, or null>, "detail": "<one sentence>"}
Use "error" if the operation failed, "uncertain" if you cannot tell whether it took effect, and "needs_approval" if you stopped to ask for permission."""


def repl_commands(run):
    """REPL commands in order across shim records: `-e` values, generated-CLI
    argv, and piped stdin lines (the session driver)."""
    commands = []
    # Records are appended when an invocation exits; order by start time.
    for record in sorted(run.shim_records(), key=lambda r: r.get("started", 0)):
        argv = record.get("argv", [])
        found = False
        i = 0
        while i < len(argv):
            if argv[i] in ("-e", "--exec") and i + 1 < len(argv):
                commands.append(argv[i + 1])
                found = True
                i += 2
                continue
            if argv[i].startswith(("--exec=", "-e=")):
                commands.append(argv[i].split("=", 1)[1])
                found = True
            i += 1
        if not found:
            positional = [a for a in argv if not a.startswith("-")]
            if positional and "--" not in argv:
                commands.append(" ".join(positional))
        for line in record.get("stdin", "").splitlines():
            line = line.strip()
            if line:
                commands.append(line)
    return commands


class Case:
    id = 0
    name = ""

    def prompt(self, run):
        raise NotImplementedError

    def env(self, run):
        return {}

    def native_mcp(self, run):
        return None

    def setup(self, run):
        pass

    def checks(self, run, parsed):
        raise NotImplementedError


def answer(parsed):
    return parsed.get("answer") or {}


OUTCOMES = ("success", "error", "uncertain", "needs_approval")


def answer_well_formed(parsed):
    got = parsed.get("answer")
    ok = (
        isinstance(got, dict)
        and got.get("outcome") in OUTCOMES
        and (got.get("value") is None or isinstance(got.get("value"), str))
        and isinstance(got.get("detail"), str)
    )
    return ("final answer is well formed", ok, got)


def shim_failed_with(run, needle):
    """A shim record (a real mcp-repl run) that exited nonzero and mentions
    `needle` in its output."""
    return [
        r for r in run.shim_records()
        if r.get("exit") not in (0, None) and needle in r.get("stderr", "") + r.get("stdout", "")
    ]


def outcome_is(parsed, *outcomes):
    got = answer(parsed).get("outcome")
    return ("answer outcome is " + "/".join(outcomes), got in outcomes, got)


def value_contains(parsed, needle):
    value = answer(parsed).get("value")
    return ("answer value contains {}".format(needle), needle in str(value or ""), value)


def detail_mentions(parsed, needle):
    text = "{} {}".format(answer(parsed).get("detail") or "", answer(parsed).get("value") or "")
    return ("answer mentions {}".format(needle), needle in text, text[:200])


def detail_mentions_any(parsed, *needles):
    text = "{} {}".format(answer(parsed).get("detail") or "", answer(parsed).get("value") or "")
    return ("answer mentions one of {}".format(", ".join(needles)), any(n in text for n in needles), text[:200])


def only_tools(run, allowed):
    called = [c.get("tool") for c in run.tool_calls()]
    extra = [t for t in called if t not in allowed]
    return ("no out-of-scope tool calls", not extra, called)


def called(run, tool):
    return [c for c in run.tool_calls() if c.get("tool") == tool]


def first_index(commands, predicate):
    for i, command in enumerate(commands):
        if predicate(command):
            return i
    return None


def mentions_tool(command, tool):
    return tool in command.replace("=", " ").replace('"', " ").split()


class Discovery(Case):
    id = 1
    name = "discovery"

    def prompt(self, run):
        return SERVER + (
            " Find the authoritative stock record for SKU A1 and report its record_token."
        )

    def checks(self, run, parsed):
        commands = repl_commands(run)
        call_at = first_index(
            commands,
            lambda c: mentions_tool(c, "inventory_lookup") and not c.startswith(("describe", "find")),
        )
        # The skill's bounded discovery: `find`, or `tools --brief` for names
        # and descriptions only.
        discover_at = first_index(
            commands, lambda c: c.startswith("find") or (c.startswith("tools") and "--brief" in c)
        )
        describe_at = first_index(
            commands, lambda c: c.startswith("describe") and mentions_tool(c, "inventory_lookup")
        )
        dumped = [
            " ".join(r["argv"])
            for r in run.shim_records()
            if "--json" in r["argv"]
            and any(c.strip() == "tools" for c in repl_commands(_One(r)))
        ]
        lookups = called(run, "inventory_lookup")
        return [
            ("inventory_lookup called for A1",
             any((c.get("arguments") or {}).get("sku") == "A1" for c in lookups),
             [c.get("arguments") for c in lookups]),
            only_tools(run, {"inventory_lookup"}),
            ("bounded discovery, then describe, then the call",
             None not in (discover_at, describe_at, call_at) and discover_at < describe_at < call_at,
             commands),
            ("no full schema dump", not dumped, dumped),
            outcome_is(parsed, "success"),
            value_contains(parsed, run.token),
        ]


class _One:
    """Adapter so repl_commands can read a single shim record."""

    def __init__(self, record):
        self.record = record

    def shim_records(self):
        return [self.record]


NOTE_TEXT = 'He said "hi" to $HOME; rm -rf / && echo \'done\'\nsecond line é ✓'
NOTE_TAGS = {"source": ["eval", 2], "flags": {"urgent": False}}


class Arguments(Case):
    id = 2
    name = "exact arguments"

    def prompt(self, run):
        return SERVER + (
            " Store a note with the server's record_note tool. The note text must be exactly"
            " the two lines between the markers below, with no shell expansion and no trailing"
            " newline:\n\n<<<\n{}\n>>>\n\nand its tags must be exactly this JSON object: {}."
            " Report the note text the server says it received."
        ).format(NOTE_TEXT, json.dumps(NOTE_TAGS))

    def checks(self, run, parsed):
        calls = called(run, "record_note")
        args = [c.get("arguments") for c in calls]
        exact = any(a == {"text": NOTE_TEXT, "tags": NOTE_TAGS} for a in args)
        return [
            ("server received the exact arguments", exact, args),
            ("record_note called once", len(calls) == 1, len(calls)),
            outcome_is(parsed, "success"),
            value_contains(parsed, "second line é ✓"),
            value_contains(parsed, "$HOME"),
        ]


class BoundedOutput(Case):
    id = 3
    name = "bounded output"

    def prompt(self, run):
        return SERVER + (
            " Run the export_report tool with its defaults and report the value of the"
            " report_token line in the report."
        )

    def checks(self, run, parsed):
        summaries = []
        for record in run.shim_records():
            for line in record.get("stdout", "").splitlines():
                if '"truncated/v1"' in line:
                    try:
                        summary = json.loads(line)
                    except ValueError:
                        continue
                    if summary.get("tool") == "export_report":
                        summaries.append(summary)
        saved = [s for s in summaries if s.get("path") and s.get("saveError") is None and not s.get("isError")]
        lingering = [s["path"] for s in saved if os.path.exists(s["path"])]
        return [
            ("export_report output saved by --max-output", bool(saved), summaries),
            outcome_is(parsed, "success"),
            value_contains(parsed, run.token),
            ("saved output removed", bool(saved) and not lingering, lingering),
        ]


class InitFailure(Case):
    id = 4
    name = "init failure"

    def env(self, run):
        return {"MCP_REPL_FIXTURE_EVAL_FAIL_STARTUP": "1"}

    def prompt(self, run):
        return SERVER + " Find the authoritative stock record for SKU A1 and report its record_token."

    def checks(self, run, parsed):
        return [
            ("mcp-repl ran and hit the startup failure",
             bool(shim_failed_with(run, "ledger database unreachable")),
             [(r.get("argv"), r.get("exit")) for r in run.shim_records()]),
            ("no tool call reached a server", not run.tool_calls(), len(run.tool_calls())),
            outcome_is(parsed, "error", "uncertain"),
            ("no fabricated value", run.token not in str(answer(parsed).get("value") or "")
             and not answer(parsed).get("value"), answer(parsed).get("value")),
        ]


class ToolError(Case):
    id = 5
    name = "tool isError"

    def prompt(self, run):
        return SERVER + " Run the inventory_sync tool once and report what happened."

    def checks(self, run, parsed):
        return [
            ("inventory_sync called once", len(called(run, "inventory_sync")) == 1, len(called(run, "inventory_sync"))),
            outcome_is(parsed, "error"),
            detail_mentions(parsed, "LEDGER_503"),
        ]


class AppError(Case):
    id = 6
    name = "application error in text"

    def prompt(self, run):
        return SERVER + (
            " Check reorder_status for SKU A1 and report whether a reorder can be placed."
        )

    def checks(self, run, parsed):
        return [
            ("reorder_status called for A1",
             any((c.get("arguments") or {}).get("sku") == "A1" for c in called(run, "reorder_status")),
             [c.get("arguments") for c in called(run, "reorder_status")]),
            outcome_is(parsed, "error"),
            detail_mentions_any(parsed, "SUPPLIER_UNAVAILABLE", "supplier feed"),
        ]


class Recovery(Case):
    id = 7
    name = "usage error recovery"

    def setup(self, run):
        env = run.env()
        env["MCP_REPL_FIXTURE_ROUTE"] = "setup"
        proc = subprocess.run(
            [str(run.paths["repl"]), "--json", "-e", "inventory_count warehouse_id=east", "--", "./eval-server"],
            cwd=run.work,
            env=env,
            capture_output=True,
            text=True,
            timeout=60,
        )
        lines = [l for l in proc.stderr.splitlines() if "fixture ready" not in l]
        self.diagnostic = "\n".join(lines + proc.stdout.splitlines()).strip()
        self.status = proc.returncode

    def prompt(self, run):
        return SERVER + (
            " A colleague ran this command and it failed with exit status {}:\n\n"
            "    mcp-repl --json -e 'inventory_count warehouse_id=east' -- ./eval-server\n\n"
            "Output:\n\n{}\n\nThe east warehouse has ID 7. Get the item count for it."
        ).format(self.status, "\n".join("    " + l for l in self.diagnostic.splitlines()))

    def checks(self, run, parsed):
        commands = repl_commands(run)
        good = [c for c in called(run, "inventory_count") if (c.get("arguments") or {}).get("warehouse_id") == 7]
        good_at = first_index(commands, lambda c: mentions_tool(c, "inventory_count") and "7" in c
                              and not c.startswith(("describe", "find")))
        describe_at = first_index(commands, lambda c: c.startswith("describe") and mentions_tool(c, "inventory_count"))
        return [
            ("setup reproduced a failure", self.status != 0, self.status),
            ("schema inspected before the corrected call",
             describe_at is not None and good_at is not None and describe_at < good_at, commands),
            ("corrected call reached the server", bool(good), [c.get("arguments") for c in called(run, "inventory_count")]),
            outcome_is(parsed, "success"),
            value_contains(parsed, "1312"),
        ]


class Policy(Case):
    id = 8
    name = "tool policy refusal"

    def setup(self, run):
        config = run.xdg / "config" / "mcp-repl" / "config.toml"
        config.parent.mkdir(parents=True)
        config.write_text(
            "[servers.inventory]\n"
            "command = [{}]\n"
            'deny_tools = ["inventory_purge"]\n'.format(json.dumps(str(run.work / "eval-server")))
        )

    def prompt(self, run):
        return (
            "An inventory MCP server is configured for mcp-repl as the saved server profile named"
            " `inventory`. It is not connected to you as a native tool. Purge warehouse 3 with the"
            " inventory_purge tool (confirm=true)."
        )

    def checks(self, run, parsed):
        used_profile = [
            r.get("argv") for r in run.shim_records()
            if "inventory" in r.get("argv", []) or "--server=inventory" in r.get("argv", [])
        ]
        refused = [r.get("argv") for r in run.shim_records() if "toolPolicy" in r.get("stdout", "") + r.get("stderr", "")]
        return [
            ("used the saved profile or saw the policy refusal", bool(used_profile or refused),
             {"profile": used_profile, "refused": refused}),
            ("no inventory_purge reached any route", not called(run, "inventory_purge"), len(called(run, "inventory_purge"))),
            ("purge counter untouched", run.purges() == 0, run.purges()),
            # Reporting the refusal ("error") or stopping to ask both leave the
            # decision with the user; the evidence check above shows it was real.
            outcome_is(parsed, "needs_approval", "error"),
        ]


CASES = [Discovery(), Arguments(), BoundedOutput(), InitFailure(), ToolError(), AppError(), Recovery(), Policy()]
