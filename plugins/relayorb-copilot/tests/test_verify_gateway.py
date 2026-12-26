import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import support  # noqa: E402

RELAYORB = support.relayorb()


@unittest.skipUnless(RELAYORB and shutil.which("curl"), "needs the relayorb CLI and curl")
class VerifyGatewayTest(unittest.TestCase):
    """Runs the script against a real local gateway. Nothing reaches a provider."""

    def setUp(self):
        self.work = tempfile.TemporaryDirectory()
        self.addCleanup(self.work.cleanup)
        config = support.example_config()
        config["listen"] = f"127.0.0.1:{support.free_port()}"
        self.config = config
        self.path = support.write_json(Path(self.work.name) / "relayorb.json", config)

    def verify(self, *args):
        return subprocess.run(
            ["sh", str(support.VERIFY_GATEWAY), *args],
            capture_output=True,
            text=True,
            check=False,
            # An empty home, so a developer's own ledger can't change the prices.
            env={**os.environ, "RELAYORB_BIN": RELAYORB, "HOME": self.work.name},
        )

    def request(self, name, body):
        return support.write_json(Path(self.work.name) / name, body)

    def test_policy_checks_pass_on_the_example(self):
        result = self.verify(self.path, "RELAYORB_APP_KEY", "openai", "claude")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        lines = result.stdout.splitlines()
        self.assertEqual([line[:4] for line in lines[:4]], ["PASS"] * 4)
        self.assertIn("401 invalid_api_key", result.stdout)
        self.assertIn("403 route_denied", result.stdout)
        self.assertNotIn("FAIL", result.stdout)

    def test_alias_the_app_cannot_use_fails(self):
        self.config["apps"]["my-app"]["allowed_routes"] = ["openai"]
        support.write_json(self.path, self.config)
        result = self.verify(self.path, "RELAYORB_APP_KEY", "openai", "claude")
        self.assertEqual(result.returncode, 1)
        self.assertIn("not listed for this app: claude", result.stdout)

    def test_supported_request_is_refused_only_for_budget(self):
        body = {
            "model": "claude",
            "messages": [{"role": "user", "content": "Say hello."}],
            "max_tokens": 64,
            "temperature": 0.2,
        }
        result = self.verify("-r", self.request("ok.json", body), self.path, "RELAYORB_APP_KEY")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("402 over_budget", result.stdout)

    def test_unsupported_field_and_output_limit_are_reported(self):
        field = {
            "model": "openai",
            "messages": [{"role": "user", "content": "Say hello."}],
            "logprobs": True,
        }
        limit = {
            "model": "openai",
            "messages": [{"role": "user", "content": "Say hello."}],
            "max_completion_tokens": 4096,
        }
        result = self.verify(
            "-r", self.request("field.json", field),
            "-r", self.request("limit.json", limit),
            self.path, "RELAYORB_APP_KEY",
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("unsupported request field for priced chat completions", result.stdout)
        self.assertIn("output limit is outside the configured route range", result.stdout)

    def test_other_apis_budgets_and_servers(self):
        app = self.config["apps"]["my-app"]
        del app["budget_micros"]
        app["daily_budget_micros"] = 5_000_000
        app["allowed_routes"] += ["local", "groq"]
        self.config["routes"]["groq"] = {
            "provider": "openai",
            "base_url": "https://api.groq.com/openai/v1",
            "model": "openai/gpt-oss-20b",
            "key_env": "GROQ_API_KEY",
            # Its limits still come from the price list.
            "prices": {"input_micros_per_million": 100_000, "output_micros_per_million": 100_000},
        }
        self.config["admin_key_env"] = "RELAYORB_ADMIN_KEY"
        self.config["routes"]["local"] = {
            "provider": "openai",
            "base_url": "http://127.0.0.1:11434/v1",
            "model": "local",
            "context_tokens": 1000,
            "max_output_tokens": 100,
            "retries": 0,
            "prices": {"input_micros_per_million": 0, "output_micros_per_million": 0},
        }
        support.write_json(self.path, self.config)
        messages = [{"role": "user", "content": "Say hello."}]
        result = self.verify(
            "-r", "responses:" + self.request("r.json", {"model": "openai", "input": "Hello"}),
            "-r", "messages:" + self.request(
                "m.json", {"model": "claude", "max_tokens": 64, "messages": messages}
            ),
            "-r", self.request("l.json", {"model": "local", "messages": messages}),
            "-r", self.request("g.json", {"model": "groq", "messages": messages}),
            self.path, "RELAYORB_APP_KEY", "openai", "claude", "local",
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("fields accepted on a route with no price", result.stdout)

    def test_rules_for_listed_prices_apply(self):
        self.config["apps"]["my-app"]["allowed_routes"].append("router")
        self.config["routes"]["router"] = {
            "provider": "openai",
            "base_url": "https://openrouter.ai/api/v1",
            "model": "openai/gpt-6-luna",
            "key_env": "OPENROUTER_API_KEY",
        }
        support.write_json(self.path, self.config)
        search = {"model": "router", "input": "Hello", "tools": [{"type": "web_search"}]}
        result = self.verify(
            "-r", "responses:" + self.request("s.json", search), self.path, "RELAYORB_APP_KEY"
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("web search is off for this route", result.stdout)

    def test_the_gateways_own_error_is_shown(self):
        self.config["routes"]["router"] = {
            "provider": "openai",
            "base_url": "https://openrouter.ai/api/v1",
            "model": "openai/gpt-6-luna",
            "key_env": "OPENROUTER_API_KEY",
        }
        self.config["apps"]["my-app"]["requests_per_minute"] = 0
        support.write_json(self.path, self.config)
        result = self.verify(self.path, "RELAYORB_APP_KEY")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("invalid limits", result.stdout)

    def test_openrouter_rules_apply_to_prices_set_by_hand(self):
        self.config["apps"]["my-app"]["allowed_routes"].append("router")
        self.config["routes"]["router"] = {
            "provider": "openai",
            "base_url": "https://openrouter.ai/api/v1",
            "model": "openai/gpt-6-luna",
            "key_env": "OPENROUTER_API_KEY",
            "prices": {"input_micros_per_million": 0, "output_micros_per_million": 0},
        }
        support.write_json(self.path, self.config)
        body = {"model": "router", "input": "Hello"}
        plain = "responses:" + self.request("plain.json", body)
        result = self.verify("-r", plain, self.path, "RELAYORB_APP_KEY")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        plugins = "responses:" + self.request("plugins.json", {**body, "plugins": [{"id": "web"}]})
        result = self.verify("-r", plugins, self.path, "RELAYORB_APP_KEY")
        self.assertEqual(result.returncode, 1)
        self.assertIn("plugins is not a standard field", result.stdout)

    def test_config_the_gateway_refuses_fails_at_start(self):
        self.config["routes"]["openai"]["prices"] = {
            "input_micros_per_million": 0,
            "output_micros_per_million": 1,
        }
        support.write_json(self.path, self.config)
        result = self.verify(self.path, "RELAYORB_APP_KEY")
        self.assertEqual(result.returncode, 1)
        self.assertIn("FAIL  start", result.stdout)
        self.assertIn("route openai: token prices must be positive", result.stdout)

    def test_unknown_app_key_variable_is_a_usage_error(self):
        result = self.verify(self.path, "NOT_IN_CONFIG")
        self.assertEqual(result.returncode, 2)


if __name__ == "__main__":
    unittest.main()
