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
            "format": prices.FORMAT,
            "published": "2026-01-01T00:00:00Z",
            "revised": "2026-01-01T00:00:00Z",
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
        self.published = {}
        self.today = prices.now().date().isoformat()

    def run_command(self, command, *args):
        with (
            mock.patch.object(prices, "LIST", self.list),
            mock.patch.object(
                prices, "live",
                lambda: self.published and {"revised": "2026-02-02T00:00:00Z", "providers": self.published},
            ),
            mock.patch.object(prices, "collect", lambda today: (self.found, self.errors)),
            redirect_stdout(io.StringIO()) as output,
            redirect_stderr(io.StringIO()),
        ):
            return command(*args), output.getvalue().strip()

    def stamp(self):
        out = self.folder / "site/v1.json"
        self.run_command(prices.stamp, out)
        stamped = json.loads(out.read_text())
        self.revised = stamped["revised"]
        self.assertGreater(stamped["published"], self.committed["published"])
        return stamped["providers"]

    def test_stamp_dates_matching_prices_and_never_publishes_new_ones(self):
        self.found["openai"][0]["b"] = entry(999)
        self.found["openai"][0]["new"] = entry(1)
        openai = self.stamp()["openai"]
        self.assertEqual(openai["checked"], self.today)
        self.assertNotIn("checked", openai["models"]["a"])
        self.assertEqual(openai["models"]["b"], entry(200, checked="2026-01-01"))
        self.assertNotIn("new", openai["models"])

    def test_a_list_that_differs_from_the_published_one_is_a_revision(self):
        self.stamp()
        self.assertEqual(self.revised[:10], self.today)
        self.published = copy.deepcopy(self.committed["providers"])
        self.published["groq"]["checked"] = "2026-02-02"
        self.stamp()
        self.assertEqual(self.revised, "2026-02-02T00:00:00Z")
        # Such as when a wrong price is taken back.
        self.published["groq"]["models"]["c"] = entry(1)
        self.stamp()
        self.assertEqual(self.revised[:10], self.today)

    def test_stamp_keeps_the_date_of_a_source_it_could_not_read(self):
        del self.found["groq"]
        published = self.stamp()
        self.assertEqual(published["groq"]["checked"], "2026-01-01")
        self.assertEqual(published["openai"]["checked"], self.today)

    def test_stamp_keeps_the_published_date_of_prices_it_cannot_confirm(self):
        self.published = copy.deepcopy(self.committed["providers"])
        self.published["groq"]["checked"] = "2026-03-01"
        self.published["openai"]["checked"] = "2026-03-01"
        del self.found["groq"]
        self.found["openai"][0]["b"] = entry(999)
        stamped = self.stamp()
        self.assertEqual(stamped["groq"]["checked"], "2026-03-01")
        self.assertEqual(stamped["openai"]["models"]["b"]["checked"], "2026-03-01")
        # A date for a different price says nothing about this one.
        self.published["groq"]["models"]["c"] = entry(1)
        self.assertEqual(self.stamp()["groq"]["checked"], "2026-01-01")

    def test_gemini_periods_and_the_cache_write_date_make_one_timeline(self):
        def table(cost):
            return {"input": (cost, cost), "output": (cost, cost), "cache_write": (7, 7)}

        starts = {"": table(1), "2027-02-01": table(2)}
        timeline = prices.gemini_timeline(starts, "2027-01-12", "2026-12-25")
        seen = [(day, t["input_micros_per_million"], "cache_write_micros_per_million" in t) for day, t in timeline]
        self.assertEqual(seen, [("", 1, False), ("2027-01-12", 1, True), ("2027-02-01", 2, True)])
        starts["2027-01-12"] = starts.pop("2027-02-01")
        timeline = prices.gemini_timeline(starts, "2027-01-12", "2026-12-25")
        self.assertEqual([day for day, _ in timeline], ["", "2027-01-12"])
        timeline = prices.gemini_timeline(starts, "2027-01-12", "2027-01-12")
        self.assertEqual([day for day, _ in timeline], ["", "2027-01-12"])

    def test_an_azure_promotion_ends_at_the_price_of_openai(self):
        always, promotion = ("2026-01-01", "9999-12-31"), ("2026-09-01", "2026-12-31")
        meters = {
            ("m", "global", "short"): {"input": [(*promotion, 400)], "output": [(*promotion, 2000)]},
            ("m", "zone", "short"): {"input": [(*promotion, 440)], "output": [(*promotion, 2200)]},
            ("n", "global", "short"): {
                "input": [("2026-01-01", "2026-12-31", 5), ("2027-01-01", "9999-12-31", 3)],
                "output": [(*always, 9)],
            },
        }
        official = {"m": {"prices": {"input_micros_per_million": 500, "output_micros_per_million": 3000}}}

        def rates(name, area, today="2026-12-26"):
            timeline = prices.azure_timeline(meters, name, area, official, today)
            return [(first, *list(table.values())[:2]) for first, table in timeline]

        self.assertEqual(rates("m", "global"), [("2026-12-26", 400, 2000), ("2027-01-01", 500, 3000)])
        self.assertEqual(rates("m", "zone"), [("2026-12-26", 440, 2200), ("2027-01-01", 550, 3300)])
        # Azure's own next price counts when there is one.
        self.assertEqual(rates("n", "global"), [("2026-12-26", 5, 9), ("2027-01-01", 3, 9)])
        self.assertEqual(rates("m", "global", "2027-01-01"), [])

    def test_a_model_whose_promotion_just_ended_stays_until_its_source_catches_up(self):
        for days, stays in [(3, True), (40, False)]:
            began = (prices.now().date() - prices.datetime.timedelta(days=days)).isoformat()
            promoted = entry(300, changes=[{"from": began, "prices": entry(500)["prices"]}])
            self.committed["providers"]["groq"]["models"]["p"] = promoted
            self.list.write_text(json.dumps(self.committed))
            _, output = self.run_command(prices.update, None)
            self.assertEqual(output, "unchanged" if stays else "changed")
            models = json.loads(self.list.read_text())["providers"]["groq"]["models"]
            self.assertEqual("p" in models, stays)

    def test_openrouter_models_one_price_cannot_describe_are_left_out(self):
        def listed(name, **pricing):
            return {
                "id": name, "context_length": 1000, "top_provider": {"max_completion_tokens": 100},
                "architecture": {"output_modalities": ["text"]},
                "pricing": {"prompt": "0.000001", "completion": "0.000002", **pricing},
            }

        items = [
            listed("a/plain", image="0.000001"), listed("a/pictures", image_token="0.000002"),
            listed("a/thinker", internal_reasoning="0.000003"), listed("a/fee", request="0.01"),
            listed("a/novel", new_rate="0.01"), listed("perplexity/sonar", web_search="0.005"),
            *(listed(f"a/tier-{name}", overrides=[{"min_prompt_tokens": 201, name: "0.05"}])
              for name in ("request", "image", "utc_hours", "new_rate")),
            listed("google/gemini-x", input_cache_write="0.0000001", overrides=[
                {"min_prompt_tokens": 201, "prompt": "0.000003", "completion": "0.000004"},
            ]),
            # The script expects a long list.
            *(listed(f"b/{number}") for number in range(100)),
        ]
        with mock.patch.object(prices, "fetch", lambda url: json.dumps({"data": items})):
            models, _ = prices.openrouter()
        names = [name for name in models if not name.startswith("b/")]
        self.assertEqual(names, ["a/plain", "google/gemini-x"])
        # Gemini's write price there is storage only, on top of the input price.
        gemini = models["google/gemini-x"]["prices"]
        self.assertEqual(gemini["cache_write_micros_per_million"], 1_100_000)
        self.assertEqual(gemini["long_context"]["cache_write_micros_per_million"], 3_100_000)

    def test_the_published_dates_are_not_dropped_when_they_cannot_be_read(self):
        def failing(error):
            return mock.patch.object(prices, "fetch", side_effect=error)

        with failing(prices.urllib.error.HTTPError("u", 404, "missing", None, None)):
            self.assertEqual(prices.live(), {})
        with failing(TimeoutError()), self.assertRaises(TimeoutError):
            prices.live()

    def test_a_lost_connection_is_retried(self):
        whole = mock.MagicMock()
        whole.__enter__.return_value.read.return_value = b"page"
        dated = {"Retry-After": "Fri, 25 Dec 2026 23:59:59 GMT"}
        busy = prices.urllib.error.HTTPError("u", 503, "busy", dated, None)
        replies = [prices.http.client.IncompleteRead(b"pa"), busy, whole]
        with (
            mock.patch.object(prices.time, "sleep"),
            mock.patch.object(prices.urllib.request, "urlopen", side_effect=replies),
        ):
            self.assertEqual(prices.fetch("https://cut.example/a"), "page")

    def test_a_site_that_is_down_is_tried_once_for_all_its_pages(self):
        with (
            mock.patch.object(prices, "_down", {}),
            mock.patch.object(prices.time, "sleep"),
            mock.patch.object(prices.urllib.request, "urlopen", side_effect=TimeoutError) as urlopen,
        ):
            for page in ("a", "b", "c"):
                with self.assertRaises(OSError):
                    prices.fetch("https://down.example/" + page)
        self.assertEqual(urlopen.call_count, 3)

    def test_update_reports_changes_and_leaves_matching_providers_alone(self):
        self.found["openai"][0]["b"] = entry(999)
        summary = self.folder / "summary.md"
        code, output = self.run_command(prices.update, summary)
        self.assertEqual((code, output), (0, "changed"))
        updated = json.loads(self.list.read_text())
        self.assertGreater(updated["revised"], self.committed["revised"])
        providers = updated["providers"]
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

    def test_changes_that_wait_for_review_survive_an_unreadable_source(self):
        waiting = copy.deepcopy(self.committed)
        waiting["providers"]["groq"]["models"]["c"] = entry(777)
        waiting["providers"]["openai"]["models"]["b"] = entry(555)
        pending, summary = self.folder / "pending.json", self.folder / "summary.md"
        pending.write_text(json.dumps(waiting))
        base = self.folder / "base.json"
        base.write_text(json.dumps(self.committed))
        del self.found["groq"]
        self.errors["groq"] = "Changed: the table moved"
        self.found["openai"][0]["b"] = entry(999)
        self.assertEqual(self.run_command(prices.update, summary, [pending, base]), (1, "changed"))
        providers = json.loads(self.list.read_text())["providers"]
        self.assertEqual(providers["groq"], waiting["providers"]["groq"])
        self.assertEqual(providers["openai"]["models"]["b"], entry(999))
        self.assertIn("From an earlier run", summary.read_text())
        self.assertIn("`c`", summary.read_text())

        # A correction on main is newer than the pending list.
        fixed = copy.deepcopy(self.committed)
        fixed["providers"]["groq"]["models"]["c"] = entry(888)
        self.list.write_text(json.dumps(fixed))
        self.run_command(prices.update, summary, [pending, base])
        providers = json.loads(self.list.read_text())["providers"]
        self.assertEqual(providers["groq"], fixed["providers"]["groq"])

    def test_an_announced_price_that_arrived_is_not_a_change(self):
        later = entry(200)["prices"]
        listed = entry(100, changes=[{"from": "2027-01-01", "prices": later}])
        self.assertEqual(prices.current(listed, "2026-12-31"), listed)
        self.assertEqual(prices.current(listed, "2027-01-01"), entry(200))

    def test_older_gateways_get_only_what_they_can_read(self):
        models = self.committed["providers"]["openai"]["models"]
        models["a"]["prices"]["batch"] = {"input_micros_per_million": 50, "output_micros_per_million": 250}
        models["a"]["changes"] = [{"from": "2999-01-01", "prices": copy.deepcopy(models["a"]["prices"])}]
        models["speech"] = prices.media_model({"characters_micros_per_million": 5})
        reranker = {"context_tokens": 9, "prices": {"input_micros_per_million": 5}}
        self.committed["providers"]["cohere"] = {
            "source": prices.SOURCES["cohere"], "checked": "2026-01-01", "models": {"r": reranker},
        }
        self.list.write_text(json.dumps(self.committed))
        old = self.stamp()
        self.assertEqual(old.keys(), {"openai", "groq"})
        self.assertEqual(old["openai"]["models"].keys(), {"a", "b"})
        self.assertNotIn("batch", json.dumps(old))
        new = json.loads((self.folder / "site/v2.json").read_text())
        self.assertEqual(new["format"], 2)
        self.assertEqual(json.loads((self.folder / "site/v1.json").read_text())["format"], 1)
        self.assertIn("batch", new["providers"]["openai"]["models"]["a"]["prices"])
        self.assertEqual(new["providers"]["cohere"]["models"]["r"], reranker)

    def test_a_batch_costs_half_of_all_token_prices(self):
        rates = {"input": 100, "output": 501}
        table = prices.prices(rates, {"input": 200, "output": 900}, 1000, 10_000)
        half = prices.halved(table)
        self.assertEqual(half["output_micros_per_million"], 251)
        self.assertEqual(half["web_search_micros_per_call"], 10_000)
        self.assertEqual(half["long_context"], {
            "above_input_tokens": 1000, "input_micros_per_million": 100, "output_micros_per_million": 450,
        })

    def test_image_prices_come_with_the_tokens_of_each_quality(self):
        def table(image, output, text):
            return f"""| gpt-image-9-flare | Image | {image} | {output} | - |
| gpt-image-9-flare | Text | {text} | - | - |
| gpt-image-8 | Image | {image} | {output} | - |
"""
        page = "Images\n" + table("$8.00", "$30.00", "$5.00") + "\nBatch\n" + table("$4.00", "$15.00", "$2.50") + '<a id="audio">'
        guide = "| GPT-Image-9 | low | 1,196 tokens · $0.005 | 158 tokens |"
        with mock.patch.object(prices, "fetch", lambda url: guide):
            models = prices.openai_images(page)
        self.assertEqual(models.keys(), {"gpt-image-9-flare"})
        found = models["gpt-image-9-flare"]["prices"]
        self.assertEqual(found["input_micros_per_million"], 5_000_000)
        self.assertEqual(found["media"]["image_output_tokens"], {"low": 1196})
        self.assertEqual(found["batch"]["media"]["image_output_micros_per_million"], 15_000_000)

    def test_dollars_become_exact_micros(self):
        self.assertEqual(prices.micros("$0.0055 / MTok"), 5_500)
        self.assertEqual(prices.micros("$1,234.50"), 1_234_500_000)
        self.assertIsNone(prices.micros("N/A"))
        with self.assertRaises(prices.Changed):
            prices.micros("$0.00000001")


if __name__ == "__main__":
    unittest.main()
