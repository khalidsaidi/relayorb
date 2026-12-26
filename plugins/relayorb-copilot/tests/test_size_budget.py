import copy
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import support  # noqa: E402

sys.path.insert(0, str(support.SIZE_BUDGET.parent))
import size_budget  # noqa: E402


def run(*args):
    return subprocess.run(
        [sys.executable, str(support.SIZE_BUDGET), *args],
        capture_output=True,
        text=True,
        check=False,
    )


class ReserveTest(unittest.TestCase):
    def setUp(self):
        self.config = support.priced_config()

    def test_example_routes_hold_the_documented_amounts(self):
        routes = self.config["routes"]
        # 1,000,000 tokens at the 2,500,000 cache-write rate + 1,024 output tokens at 10,000,000.
        self.assertEqual(size_budget.reserve_micros(routes["claude"]), 2_510_240)
        # 1,050,000 tokens at the 250,000 long-context cache-write rate + 1,024 output tokens at 750,000.
        self.assertEqual(size_budget.reserve_micros(routes["openai"]), 263_268)

    def test_highest_input_rate_is_used(self):
        route = copy.deepcopy(self.config["routes"]["claude"])
        route["prices"]["cache_write_micros_per_million"] = 0
        self.assertEqual(size_budget.reserve_micros(route), 2_010_240)

    def test_prompt_size_searches_and_long_context(self):
        route = copy.deepcopy(self.config["routes"]["claude"])
        self.assertEqual(size_budget.reserve_micros(route, 8_000), 35_360)
        # The prompt is read twice, with one search result, and the search costs $0.01.
        self.assertEqual(size_budget.reserve_micros(route, 8_000, 1), 120_480)
        route["prices"]["long_context"] = {
            "above_input_tokens": 10_000,
            "input_micros_per_million": 4_000_000,
            "output_micros_per_million": 15_000_000,
        }
        self.assertEqual(size_budget.reserve_micros(route, 8_000), 65_600)
        self.assertEqual(size_budget.reserve_micros(route, 7_000), 32_860)

    def test_tightest_budget_decides(self):
        app = self.config["apps"]["my-app"]
        app["daily_budget_micros"] = 3_000_000
        usage = {"my-app": {"spent_micros": 1_000_000, "spent_today_micros": 900_000}}
        (report,) = size_budget.size(self.config, {None: 1}, usage)
        self.assertEqual(report["period"], "daily")
        self.assertEqual(report["shortfall_micros"], 410_240)
        del app["budget_micros"], app["daily_budget_micros"]
        with self.assertRaisesRegex(size_budget.ConfigError, "app my-app: set budget_micros"):
            size_budget.size(self.config, {None: 1})

    def test_reserve_rounds_up_to_a_whole_micro(self):
        route = {
            "context_tokens": 1,
            "max_output_tokens": 1,
            "prices": {"input_micros_per_million": 1, "output_micros_per_million": 1},
        }
        self.assertEqual(size_budget.reserve_micros(route), 1)

    def test_second_concurrent_request_on_the_example_budget_is_denied(self):
        (report,) = size_budget.size(self.config, {None: 2})
        self.assertEqual(report["worst_route"], "claude")
        self.assertEqual(report["max_concurrent_now"], 1)
        self.assertEqual(report["required_budget_micros"], 5_020_480)
        self.assertEqual(report["shortfall_micros"], 20_480)
        self.assertFalse(report["fits"])

    def test_single_request_fits_and_reports_headroom(self):
        (report,) = size_budget.size(self.config, {None: 1})
        self.assertTrue(report["fits"])
        self.assertEqual(report["spend_headroom_micros"], 5_000_000 - 2_510_240)

    def test_only_allowed_routes_count(self):
        self.config["apps"]["my-app"]["allowed_routes"] = ["openai"]
        (report,) = size_budget.size(self.config, {None: 18})
        self.assertEqual(report["worst_reserve_micros"], 263_268)
        self.assertEqual(report["max_concurrent_now"], 18)
        self.assertTrue(report["fits"])

    def test_ledger_usage_is_counted(self):
        self.config["apps"]["my-app"]["allowed_routes"] = ["openai"]
        usage = {"my-app": {"spent_micros": 4_000_000, "reserved_micros": 500_000}}
        (report,) = size_budget.size(self.config, {None: 2}, usage)
        self.assertEqual(report["max_concurrent_now"], 1)
        self.assertEqual(report["required_budget_micros"], 4_500_000 + 2 * 263_268)
        self.assertFalse(report["fits"])

    def test_unfilled_price_is_named(self):
        self.config["routes"]["openai"]["prices"]["input_micros_per_million"] = 0
        with self.assertRaisesRegex(size_budget.ConfigError, "route openai: input_micros_per_million"):
            size_budget.size(self.config, {None: 1})

    def test_free_models_need_no_budget(self):
        route = self.config["routes"]["openai"]
        route["base_url"] = "https://openrouter.ai/api/v1"
        route["prices"] = {"input_micros_per_million": 0, "output_micros_per_million": 0}
        self.config["apps"]["my-app"]["allowed_routes"] = ["openai"]
        reports = size_budget.size(self.config, {None: 50})
        self.assertTrue(reports[0]["fits"])
        self.assertIn("any number of", size_budget.render(reports))

    def test_unfilled_context_window_is_named(self):
        self.config["routes"]["claude"]["context_tokens"] = 0
        with self.assertRaisesRegex(size_budget.ConfigError, "route claude: context_tokens"):
            size_budget.size(self.config, {None: 1})


class CommandLineTest(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        # As `relayorb gateway prices --json` prints them.
        fields = ("context_tokens", "max_output_tokens", "prices")
        self.listed = {
            name: {field: route[field] for field in fields}
            for name, route in support.priced_config()["routes"].items()
        }
        self.prices = support.write_json(Path(work.name) / "prices.json", {"routes": self.listed})

    def example(self, *args):
        return run(str(support.EXAMPLE), "--prices", self.prices, *args)

    def test_routes_without_prices_need_the_price_list(self):
        result = run(str(support.EXAMPLE))
        self.assertEqual(result.returncode, 2)
        self.assertIn("pass --prices", result.stderr)
        self.listed["claude"] = {"error": "no known price for anthropic model x"}
        support.write_json(self.prices, {"routes": self.listed})
        result = self.example()
        self.assertEqual(result.returncode, 2)
        self.assertIn("route claude: no known price", result.stderr)

    def test_limits_in_the_config_win_over_an_older_export(self):
        config = json.loads(support.EXAMPLE.read_text())
        self.listed["claude"]["max_output_tokens"] = 1
        config["routes"]["claude"]["max_output_tokens"] = 32_000
        with tempfile.TemporaryDirectory() as work:
            path = support.write_json(Path(work) / "relayorb.json", config)
            support.write_json(self.prices, {"routes": self.listed})
            result = run(path, "--prices", self.prices, "--json")
            config["routes"]["claude"]["max_output_tokens"] = 1
            path = support.write_json(Path(work) / "relayorb.json", config)
            smaller = run(path, "--prices", self.prices, "--json")
        holds = [json.loads(done.stdout)[0]["routes"]["claude"] for done in (result, smaller)]
        self.assertGreater(holds[0], holds[1])

    def test_example_with_three_concurrent_requests_is_too_small(self):
        result = self.example("--app", "my-app=3")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("route claude: holds up to 2510240 micros", result.stdout)
        self.assertIn("needs a budget of at least 7530720 micros", result.stdout)
        self.assertIn("TOO SMALL by 2530720 micros", result.stdout)

    def test_example_with_one_request_fits(self):
        result = self.example()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("OK", result.stdout)

    def test_json_output(self):
        result = self.example("--concurrency", "2", "--json")
        self.assertEqual(result.returncode, 1)
        (report,) = json.loads(result.stdout)
        self.assertEqual(report["routes"], {"openai": 263_268, "claude": 2_510_240})

    def test_usage_file_from_the_gateway(self):
        usage = {
            "apps": [
                {
                    "app": "my-app",
                    "budget_micros": 5_000_000,
                    "spent_micros": 2_489_761,
                    "reserved_micros": 0,
                    "remaining_micros": 2_510_239,
                }
            ],
            "requests": [],
        }
        with tempfile.TemporaryDirectory() as work:
            path = support.write_json(Path(work) / "usage.json", usage)
            result = self.example("--usage", path)
        self.assertEqual(result.returncode, 1)
        self.assertIn("TOO SMALL by 1 micros", result.stdout)

    def test_invalid_input_exits_2(self):
        with tempfile.TemporaryDirectory() as work:
            config = support.priced_config()
            config["routes"]["claude"]["prices"]["output_micros_per_million"] = 0
            path = support.write_json(Path(work) / "relayorb.json", config)
            unfilled = run(path)
            missing = run(str(Path(work) / "absent.json"))
            unknown_app = run(str(support.EXAMPLE), "--app", "other=2")
        self.assertEqual(unfilled.returncode, 2)
        self.assertIn("route claude: output_micros_per_million is not filled in", unfilled.stderr)
        self.assertEqual(missing.returncode, 2)
        self.assertEqual(unknown_app.returncode, 2)


if __name__ == "__main__":
    unittest.main()
