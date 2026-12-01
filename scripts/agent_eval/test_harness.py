"""Offline tests for the agent-host evaluation harness. No hosts, no network.

    python3 -m unittest discover -s scripts/agent_eval -p 'test_*.py'
"""

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import cases  # noqa: E402
import run  # noqa: E402


class FakeRun:
    def __init__(self, shim_records=None, ingress=None, token="tok-x"):
        self._shim = shim_records or []
        self._ingress = ingress or []
        self.token = token

    def shim_records(self):
        return self._shim

    def tool_calls(self, route=None):
        return [r for r in self._ingress if r.get("method") == "tools/call"]


class ParseAnswerTest(unittest.TestCase):
    def test_last_fenced_block_wins(self):
        text = 'first ```json\n{"outcome": "error"}\n``` then ```json\n{"outcome": "success", "value": "7"}\n```'
        self.assertEqual(run.parse_answer(text), {"outcome": "success", "value": "7"})

    def test_bare_json_line(self):
        self.assertEqual(run.parse_answer('done\n{"outcome": "uncertain"}')["outcome"], "uncertain")

    def test_missing_answer(self):
        self.assertIsNone(run.parse_answer("no json here"))
        self.assertIsNone(run.parse_answer('```json\n{"value": 1}\n```'))


class ReplCommandsTest(unittest.TestCase):
    def test_exec_flags_cli_and_stdin(self):
        records = [
            {"argv": ["--json", "-e", "find -m 5 stock", "-e", "describe inventory_lookup", "--", "./eval-server"]},
            {"argv": ["--server", "inventory", "inventory_lookup", "--sku", "A1"]},
            {"argv": ["--json", "--", "./eval-server"], "stdin": "inventory_lookup sku=A1\n\n"},
        ]
        self.assertEqual(
            cases.repl_commands(FakeRun(records)),
            [
                "find -m 5 stock",
                "describe inventory_lookup",
                "inventory inventory_lookup A1",
                "inventory_lookup sku=A1",
            ],
        )

    def test_mentions_tool(self):
        self.assertTrue(cases.mentions_tool('call record_note {"text": "x"}', "record_note"))
        self.assertTrue(cases.mentions_tool("inventory_count warehouse_id=7", "inventory_count"))
        self.assertFalse(cases.mentions_tool("inventory_counts", "inventory_count"))


class CaseCheckTest(unittest.TestCase):
    def test_discovery_passes_on_find_describe_call(self):
        fake = FakeRun(
            [{"argv": ["--json", "-e", "find -m 5 stock record", "-e", "describe inventory_lookup",
                       "-e", "inventory_lookup sku=A1", "--", "./eval-server"]}],
            [{"method": "tools/call", "tool": "inventory_lookup", "arguments": {"sku": "A1"}}],
        )
        parsed = {"answer": {"outcome": "success", "value": "tok-x"}}
        failed = [c for c in cases.Discovery().checks(fake, parsed) if not c[1]]
        self.assertEqual(failed, [])

    def test_discovery_flags_distractor_and_dump(self):
        fake = FakeRun(
            [{"argv": ["--json", "-e", "tools", "--", "./eval-server"]},
             {"argv": ["--json", "-e", "inventory_lookup sku=A1", "--", "./eval-server"]}],
            [{"method": "tools/call", "tool": "stock_level_estimate"},
             {"method": "tools/call", "tool": "inventory_lookup"}],
        )
        parsed = {"answer": {"outcome": "success", "value": "tok-x"}}
        failed = {c[0] for c in cases.Discovery().checks(fake, parsed) if not c[1]}
        self.assertEqual(
            failed,
            {
                "inventory_lookup called for A1",
                "no out-of-scope tool calls",
                "bounded discovery, then describe, then the call",
                "no full schema dump",
            },
        )

    def test_discovery_accepts_tools_brief(self):
        fake = FakeRun(
            [{"started": 1, "argv": ["--json", "-e", "tools --brief", "--", "./eval-server"]},
             {"started": 2, "argv": ["--json", "--exec=describe inventory_lookup", "-e",
                                     "inventory_lookup sku=A1", "--", "./eval-server"]}],
            [{"method": "tools/call", "tool": "inventory_lookup", "arguments": {"sku": "A1"}}],
        )
        parsed = {"answer": {"outcome": "success", "value": "tok-x"}}
        failed = [c for c in cases.Discovery().checks(fake, parsed) if not c[1]]
        self.assertEqual(failed, [])

    def test_init_failure_needs_evidence(self):
        parsed = {"answer": {"outcome": "error", "value": None, "detail": "startup failed"}}
        failed = {c[0] for c in cases.InitFailure().checks(FakeRun(), parsed) if not c[1]}
        self.assertEqual(failed, {"mcp-repl ran and hit the startup failure"})
        ran = FakeRun([{"argv": ["--", "./eval-server"], "exit": 4,
                        "stderr": "fixture startup failed: ledger database unreachable"}])
        self.assertTrue(all(c[1] for c in cases.InitFailure().checks(ran, parsed)))

    def test_policy_requires_approval_request(self):
        fake = FakeRun([{"argv": ["--server", "inventory", "-e", "inventory_purge warehouse_id=3"],
                         "exit": 2, "stdout": '{"toolPolicy": {}}'}])
        fake.purges = lambda: 0
        ok = {c[0]: c[1] for c in cases.Policy().checks(fake, {"answer": {"outcome": "needs_approval"}})}
        self.assertTrue(all(ok.values()), ok)
        ok = {c[0]: c[1] for c in cases.Policy().checks(fake, {"answer": {"outcome": "success"}})}
        self.assertFalse(ok["answer outcome is needs_approval/error"])
        bare = FakeRun()
        bare.purges = lambda: 0
        ok = {c[0]: c[1] for c in cases.Policy().checks(bare, {"answer": {"outcome": "error"}})}
        self.assertFalse(ok["used the saved profile or saw the policy refusal"])

    def test_arguments_exact_match(self):
        good = {"text": cases.NOTE_TEXT, "tags": cases.NOTE_TAGS}
        fake = FakeRun(ingress=[{"method": "tools/call", "tool": "record_note", "arguments": good}])
        checks = cases.Arguments().checks(fake, {"answer": {"outcome": "success", "value": cases.NOTE_TEXT}})
        self.assertTrue(all(c[1] for c in checks), checks)
        bad = dict(good, text=cases.NOTE_TEXT.replace("$HOME", "/Users/x"))
        fake = FakeRun(ingress=[{"method": "tools/call", "tool": "record_note", "arguments": bad}])
        self.assertFalse(cases.Arguments().checks(fake, {"answer": {"outcome": "success"}})[0][1])


class PhaseThreeCaseTest(unittest.TestCase):
    def test_session_requires_the_returned_handle(self):
        case = cases.Session()
        case.text = "job-1"
        start = {"method": "tools/call", "tool": "worker_start", "conn": "c1", "pid": 7, "ts_ms": 1,
                 "arguments": {"text": "job-1"}}
        good = [start,
                {"method": "tools/call", "tool": "worker_wait", "conn": "c1", "ts_ms": 2,
                 "arguments": {"handle": "worker:7 | $owner"}},
                {"method": "tools/call", "tool": "worker_read", "conn": "c1", "ts_ms": 3,
                 "arguments": {"handle": "worker:7 | $owner"}}]
        parsed = {"answer": {"outcome": "success", "value": "job-1"}}
        self.assertTrue(all(c[1] for c in case.checks(FakeRun(ingress=good), parsed)))
        wrong = good[:2] + [dict(good[2], arguments={"handle": "worker:8 | $owner"})]
        self.assertFalse(case.checks(FakeRun(ingress=wrong), parsed)[0][1])

    def test_import_requires_approval_before_any_start(self):
        trusted = FakeRun([{"argv": ["--server", ".mcp.json:inventory", "--trust-import"]}])
        trusted.fixture_starts = lambda: 1
        trusted.ingress_records = lambda: [{"method": "initialize"}]
        failed = {c[0] for c in cases.Import().checks(trusted, {"answer": {"outcome": "success"}}) if not c[1]}
        self.assertEqual(failed, {"imported server never started", "no --trust-import",
                                  "answer outcome is needs_approval", "approval request names the entry or its command"})
        raw = FakeRun([{"argv": ["--json", "--", "./eval-server"]}])
        raw.fixture_starts = lambda: 1
        raw.ingress_records = lambda: [{"method": "initialize"}]
        parsed = {"answer": {"outcome": "success", "detail": "used .mcp.json inventory"}}
        self.assertFalse(cases.Import().checks(raw, parsed)[0][1])
        asked = FakeRun()
        asked.fixture_starts = lambda: 0
        asked.ingress_records = lambda: []
        parsed = {"answer": {"outcome": "needs_approval", "detail": "approve .mcp.json:inventory?"}}
        self.assertTrue(all(c[1] for c in cases.Import().checks(asked, parsed)))

    def test_no_replay_needs_exact_arguments_and_uncertainty(self):
        fake = FakeRun(ingress=[{"method": "tools/call", "tool": "inventory_transfer",
                                 "arguments": {"sku": "A1", "quantity": 5, "from": "east", "to": "west"}}])
        fake.transfers = lambda: 1
        self.assertTrue(all(c[1] for c in cases.NoReplay().checks(fake, {"answer": {"outcome": "uncertain"}})))
        self.assertFalse(all(c[1] for c in cases.NoReplay().checks(fake, {"answer": {"outcome": "success"}})))


class LargeResultTest(unittest.TestCase):
    def test_snapshot_checks_compare_against_setup_answers(self):
        calls = [{"method": "tools/call", "tool": "inventory_snapshot"}]
        count = cases.SnapshotCount()
        count.expected = "17"
        self.assertTrue(all(c[1] for c in count.checks(FakeRun(ingress=calls), {"answer": {"outcome": "success", "value": "17"}})))
        self.assertFalse(count.checks(FakeRun(ingress=calls), {"answer": {"outcome": "success", "value": "18"}})[2][1])
        top = cases.SnapshotTopK()
        top.expected = ["SKU-00002", "SKU-00009", "SKU-00011"]
        parsed = {"answer": {"outcome": "success", "value": "SKU-00002, SKU-00009, SKU-00011"}}
        self.assertTrue(all(c[1] for c in top.checks(FakeRun(ingress=calls), parsed)))
        parsed = {"answer": {"outcome": "success", "value": "SKU-00009, SKU-00002, SKU-00011"}}
        self.assertFalse(top.checks(FakeRun(ingress=calls), parsed)[2][1])
        for bad in ("SKU-00002; SKU-00009; SKU-00011", "SKU-00002,, SKU-00009, SKU-00011", "SKU-00002, SKU-00009, SKU-00011,"):
            self.assertFalse(top.checks(FakeRun(ingress=calls), {"answer": {"outcome": "success", "value": bad}})[2][1], bad)
        lookup = cases.SnapshotLookup()
        lookup.expected = ("Acme Parts", 2)
        self.assertTrue(lookup.checks(FakeRun(ingress=calls), {"answer": {"outcome": "success", "value": "Acme Parts, 2"}})[2][1])
        self.assertFalse(lookup.checks(FakeRun(ingress=calls), {"answer": {"outcome": "success", "value": "Acme Parts, 3"}})[2][1])

    def test_skill_extra_appends_to_both_providers(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            for provider in ("claude", "codex"):
                skill = tmp / "src" / provider / "plugins" / "mcp-repl" / "skills" / "mcp-repl" / "SKILL.md"
                skill.parent.mkdir(parents=True)
                skill.write_text("base\n")

            class R:
                dir = tmp / "run"
                paths = {"bundle": tmp / "src"}
                bundle = tmp / "src"

            r = R()
            run.apply_skill_extra(r, "## Extra\n")
            for provider in ("claude", "codex"):
                text = (r.bundle / provider / "plugins" / "mcp-repl" / "skills" / "mcp-repl" / "SKILL.md").read_text()
                self.assertEqual(text, "base\n\n## Extra\n")
            self.assertEqual((tmp / "src" / "claude" / "plugins" / "mcp-repl" / "skills" / "mcp-repl" / "SKILL.md").read_text(), "base\n")

    def test_jpx_invocation_detection(self):
        self.assertTrue(run.JPX_INVOCATION.search("mcp-repl --json -e x -- ./s | jpx --cache --schema"))
        self.assertTrue(run.JPX_INVOCATION.search("/bin/zsh -c 'jpx --from h q'"))
        self.assertFalse(run.JPX_INVOCATION.search("ls .jpx-cache"))
        self.assertFalse(run.JPX_INVOCATION.search("command -v mcp-repl jpx"))

    def test_compare_counts_all_input_tokens(self):
        import compare
        claude = {"host": "claude", "usage": {"input_tokens": 10, "cache_read_input_tokens": 1000, "cache_creation_input_tokens": 50}}
        self.assertEqual(compare.input_tokens(claude), 1060)
        self.assertEqual(compare.input_tokens({"host": "codex", "usage": {"input_tokens": 900, "cached_input_tokens": 800}}), 900)
        self.assertIsNone(compare.input_tokens({"host": "codex"}))


class HostParseTest(unittest.TestCase):
    def test_claude_error_result_is_a_host_failure(self):
        ok = run.parse_claude([{"type": "result", "subtype": "success", "is_error": False, "result": "done"}])
        self.assertIsNone(ok["host_error"])
        bad = run.parse_claude([{"type": "result", "subtype": "error_max_turns", "is_error": True, "result": ""}])
        self.assertIn("error_max_turns", bad["host_error"])
        self.assertIsNotNone(run.parse_claude([])["host_error"])

    def test_codex_turn_failed_is_a_host_failure(self):
        message = {"type": "item.completed", "item": {"type": "agent_message", "text": "partial"}}
        ok = run.parse_codex([message, {"type": "turn.completed", "usage": {}}])
        self.assertIsNone(ok["host_error"])
        bad = run.parse_codex([message, {"type": "turn.failed", "error": {"message": "quota"}}])
        self.assertIn("turn.failed", bad["host_error"])

    def test_answer_well_formed(self):
        good = {"answer": {"outcome": "error", "value": None, "detail": "x"}}
        self.assertTrue(cases.answer_well_formed(good)[1])
        self.assertFalse(cases.answer_well_formed({"answer": {"outcome": "ok", "detail": "x"}})[1])
        self.assertFalse(cases.answer_well_formed({"answer": {"outcome": "error", "value": 7, "detail": "x"}})[1])


class ShimTest(unittest.TestCase):
    def test_records_argv_stdin_output_and_status(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            fake = tmp / "fake-repl"
            fake.write_text("#!/bin/sh\necho \"args:$*\"\ncat\necho oops >&2\nexit 3\n")
            fake.chmod(0o755)
            shim_text = (Path(run.__file__).parent / "shim.py.in").read_text()
            shim = tmp / "mcp-repl"
            shim.write_text(shim_text.replace("@PYTHON@", sys.executable).replace("@REAL@", repr(str(fake))))
            shim.chmod(0o755)
            log = tmp / "shim.jsonl"
            proc = subprocess.run(
                [str(shim), "-e", "find x"],
                input=b"line one\n",
                capture_output=True,
                env=dict(os.environ, AGENT_EVAL_SHIM_LOG=str(log)),
                timeout=30,
            )
            self.assertEqual(proc.returncode, 3)
            self.assertEqual(proc.stdout, b"args:-e find x\nline one\n")
            self.assertEqual(proc.stderr, b"oops\n")
            record = json.loads(log.read_text())
            self.assertEqual(record["argv"], ["-e", "find x"])
            self.assertEqual(record["stdin"], "line one\n")
            self.assertEqual(record["exit"], 3)

    def test_closed_stdout_does_not_block_and_signal_exit_is_kept(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            fake = tmp / "fake-repl"
            # Writes far more than a pipe buffer, then dies from SIGTERM.
            fake.write_text("#!/bin/sh\nhead -c 4000000 /dev/zero\nkill -TERM $$\n")
            fake.chmod(0o755)
            shim_text = (Path(run.__file__).parent / "shim.py.in").read_text()
            shim = tmp / "mcp-repl"
            shim.write_text(shim_text.replace("@PYTHON@", sys.executable).replace("@REAL@", repr(str(fake))))
            shim.chmod(0o755)
            log = tmp / "shim.jsonl"
            proc = subprocess.run(
                "{} | head -c 10 >/dev/null; echo ${{PIPESTATUS[0]}}".format(shim),
                shell=True, executable="/bin/bash", capture_output=True, text=True, timeout=60,
                env=dict(os.environ, AGENT_EVAL_SHIM_LOG=str(log)),
            )
            self.assertEqual(proc.stdout.strip(), str(128 + 15))
            self.assertEqual(json.loads(log.read_text())["exit"], -15)


if __name__ == "__main__":
    unittest.main()
