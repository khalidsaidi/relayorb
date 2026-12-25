"""Checks what the price script may publish. These tests don't use the network."""

import copy
import io
import json
import pathlib
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from unittest import mock

sys.dont_write_bytecode = True
sys.path.insert(0, str(pathlib.Path(__file__).parent))
import prices


def entry(cost, **extra):
    table = {"input_micros_per_million": cost, "output_micros_per_million": cost * 5}
    return {"context_tokens": 1000, "max_output_tokens": 100, "prices": table, **extra}


class PriceScript(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.folder = pathlib.Path(folder.name)
        self.list = self.folder / "prices.json"
        self.committed = {
            "format": 1,
            "published": "2026-01-01T00:00:00Z",
            "providers": {
                "openai": {
                    "source": prices.SOURCES["openai"],
                    "checked": "2026-01-01",
                    "models": {"a": entry(100), "b": entry(200)},
                    "quickstart": ["a"],
                },
                "groq": {
                    "source": prices.SOURCES["groq"],
                    "checked": "2026-01-01",
                    "models": {"c": entry(300)},
                },
            },
        }
        self.list.write_text(json.dumps(self.committed))
        self.found = {
            "openai": (copy.deepcopy(self.committed["providers"]["openai"]["models"]), ["a"]),
            "groq": ({"c": entry(300)}, []),
        }
        self.errors = {}
        self.today = prices.now().date().isoformat()

    def run_command(self, command, *args):
        with (
            mock.patch.object(prices, "LIST", self.list),
            mock.patch.object(prices, "collect", lambda today: (self.found, self.errors)),
            redirect_stdout(io.StringIO()) as output,
            redirect_stderr(io.StringIO()),
        ):
            return command(*args), output.getvalue().strip()

    def stamp(self):
        out = self.folder / "site/v1.json"
        self.run_command(prices.stamp, out)
        return json.loads(out.read_text())["providers"]

    def test_stamp_dates_matching_prices_and_never_publishes_new_ones(self):
        self.found["openai"][0]["b"] = entry(999)
        self.found["openai"][0]["new"] = entry(1)
        openai = self.stamp()["openai"]
        self.assertEqual(openai["checked"], self.today)
        self.assertNotIn("checked", openai["models"]["a"])
        self.assertEqual(openai["models"]["b"], entry(200, checked="2026-01-01"))
        self.assertNotIn("new", openai["models"])

    def test_stamp_keeps_the_date_of_a_source_it_could_not_read(self):
        del self.found["groq"]
        published = self.stamp()
        self.assertEqual(published["groq"]["checked"], "2026-01-01")
        self.assertEqual(published["openai"]["checked"], self.today)

    def test_update_reports_changes_and_leaves_matching_providers_alone(self):
        self.found["openai"][0]["b"] = entry(999)
        summary = self.folder / "summary.md"
        code, output = self.run_command(prices.update, summary)
        self.assertEqual((code, output), (0, "changed"))
        providers = json.loads(self.list.read_text())["providers"]
        self.assertEqual(providers["openai"]["models"]["b"], entry(999))
        self.assertEqual(providers["groq"], self.committed["providers"]["groq"])
        self.assertIn("`b`", summary.read_text())
        self.assertNotIn("`a`", summary.read_text())

    def test_update_without_changes_does_not_touch_the_file(self):
        before = self.list.read_text()
        self.assertEqual(self.run_command(prices.update, None), (0, "unchanged"))
        self.assertEqual(self.list.read_text(), before)

    def test_an_unreadable_source_keeps_its_prices_and_fails_the_job(self):
        del self.found["groq"]
        self.errors["groq"] = "Changed: the table moved"
        self.found["openai"][0]["b"] = entry(999)
        self.assertEqual(self.run_command(prices.update, None), (1, "changed"))
        providers = json.loads(self.list.read_text())["providers"]
        self.assertEqual(providers["groq"], self.committed["providers"]["groq"])

    def test_an_announced_price_that_arrived_is_not_a_change(self):
        later = entry(200)["prices"]
        listed = entry(100, changes=[{"from": "2027-01-01", "prices": later}])
        self.assertEqual(prices.current(listed, "2026-12-31"), listed)
        self.assertEqual(prices.current(listed, "2027-01-01"), entry(200))

    def test_dollars_become_exact_micros(self):
        self.assertEqual(prices.micros("$0.0055 / MTok"), 5_500)
        self.assertEqual(prices.micros("$1,234.50"), 1_234_500_000)
        self.assertIsNone(prices.micros("N/A"))
        with self.assertRaises(prices.Changed):
            prices.micros("$0.00000001")


if __name__ == "__main__":
    unittest.main()
