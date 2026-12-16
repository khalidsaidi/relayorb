import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import support  # noqa: E402

RELAYORB = support.relayorb()

SESSION = "\n".join(
    [
        '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18",'
        '"capabilities":{},"clientInfo":{"name":"plugin-test","version":"1"}}}',
        '{"jsonrpc":"2.0","method":"notifications/initialized"}',
        '{"jsonrpc":"2.0","id":2,"method":"tools/list"}',
        '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"add","arguments":{"a":2,"b":3}}}',
        "",
    ]
)


@unittest.skipUnless(RELAYORB, "needs the relayorb CLI")
class RecordExportCheckTest(unittest.TestCase):
    """The record, export and check sequence the mcp-regression-fixture skill prescribes."""

    def setUp(self):
        self.work = tempfile.TemporaryDirectory()
        self.addCleanup(self.work.cleanup)
        self.fixture = str(Path(self.work.name) / "notes-session.json")
        self.server = [sys.executable, str(support.MCP_SERVER)]
        self.env = {**os.environ, "RELAYORB_DB": str(Path(self.work.name) / "recordings.db")}
        self.env.pop("NOTES_MCP_REGRESSION", None)
        recorded = self.relayorb("record", "--name", "notes", "--", *self.server, stdin=SESSION)
        self.assertEqual(recorded.returncode, 0, recorded.stderr)
        self.assertIn("recording session", recorded.stderr)
        exported = self.relayorb("export", "notes", "-o", self.fixture)
        self.assertEqual(exported.returncode, 0, exported.stderr)

    def relayorb(self, *args, stdin=None, **env):
        return subprocess.run(
            [RELAYORB, *args],
            input=stdin,
            capture_output=True,
            text=True,
            check=False,
            env={**self.env, **env},
        )

    def test_unchanged_server_passes(self):
        result = self.relayorb("check", self.fixture, "--", *self.server)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("PASS  tools/list", result.stdout)
        self.assertIn("PASS  tools/call add", result.stdout)
        self.assertIn("2 passed, 0 failed", result.stdout)

    def test_changed_answer_fails_with_the_path(self):
        result = self.relayorb("check", self.fixture, "--", *self.server, NOTES_MCP_REGRESSION="1")
        self.assertEqual(result.returncode, 1)
        self.assertIn("FAIL  tools/call add", result.stdout)
        self.assertIn('~ result.content[0].text: "5" -> "6"', result.stdout)

    def test_ignore_key_skips_a_field(self):
        result = self.relayorb(
            "check", self.fixture, "--ignore-key", "text", "--", *self.server,
            NOTES_MCP_REGRESSION="1",
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_server_that_does_not_start_exits_2(self):
        result = self.relayorb("check", self.fixture, "--", sys.executable, "/nonexistent/server.py")
        self.assertEqual(result.returncode, 2)
        self.assertIn("server did not answer initialize", result.stderr)

    def test_show_lists_the_recorded_calls(self):
        result = self.relayorb("show", "notes")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("tools/call add", result.stdout)


if __name__ == "__main__":
    unittest.main()
