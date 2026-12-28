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
        ranks = [{"id": "b/rank", "context_length": 512, "pricing": {"prompt": "0", "request": "0.001"}}]
        with mock.patch.object(prices, "fetch", lambda url: json.dumps({"data": ranks if "rerank" in url else items})):
            models, _ = prices.openrouter()
        names = [name for name in models if not name.startswith("b/")]
        self.assertEqual(names, ["a/plain", "google/gemini-x"])
        # Gemini's write price there is storage only, on top of the input price.
        gemini = models["google/gemini-x"]["prices"]
        self.assertEqual(gemini["cache_write_micros_per_million"], 1_100_000)
        self.assertEqual(gemini["long_context"]["cache_write_micros_per_million"], 3_100_000)

    def read(self, source, pages, strict=False):
        """What a source makes of these pages. Real pages list more models than a test needs."""
        def fetch(url, *_, **__):
            return next((text for part, text in pages.items() if part in url), "")

        def need(found, message):
            if strict and not found:
                raise ValueError(message)

        with (
            mock.patch.object(prices, "fetch", fetch),
            mock.patch.object(prices, "fetch_all", lambda urls, **_: [fetch(url) for url in urls]),
            mock.patch.object(prices, "need", need),
        ):
            return {name: prices.describe(model) for name, model in source()[0].items()}

    def test_models_that_rank_have_a_price_for_each_search_or_token(self):
        listed = {"data": [
            {"id": "a/by-search", "context_length": 512, "pricing": {"prompt": "0", "request": "0.001"}},
            {"id": "a/by-token", "context_length": 900, "pricing": {"prompt": "0.00000005", "completion": "0"}},
            {"id": "a/by-both", "context_length": 900, "pricing": {"prompt": "0.00000005", "request": "0.001"}},
        ]}
        with mock.patch.object(prices, "fetch", lambda url: json.dumps(listed)):
            models = prices.openrouter_ranking()
        self.assertEqual(models["a/by-search"], prices.search_price("0.001"))
        self.assertEqual(models["a/by-token"]["prices"]["input_micros_per_million"], 50_000)
        self.assertEqual(len(models), 2)

        pages = {
            "/pricing": "<h2>Rank documents</h2> <td>Item</td> <td>Ranking</td> <td>$1.00 / 1,000 count</td>",
            "/ranking": "semantic-ranker-default-005 semantic-ranker-fast-005",
        }
        with mock.patch.object(prices, "fetch", lambda url: next(text for end, text in pages.items() if url.endswith(end))):
            models = prices.google_ranking()
        self.assertEqual(models["semantic-ranker-fast-005"]["prices"]["media"]["rerank_micros_per_search"], 1_000)

    def test_a_page_that_changed_fails_instead_of_emptying_the_list(self):
        page = '{"data":[]}<table><tr><td>New design</td></tr></table>'
        for provider in prices.SOURCES.keys() - {"openai", "anthropic", "azure", "bedrock", "vertex", "groq", "openrouter"}:
            text = '{"data":[]}' if provider in prices.LISTINGS else page
            with (
                self.subTest(provider),
                mock.patch.object(prices, "SOURCES", {provider: "https://example.com"}),
                mock.patch.object(prices, "fetch", lambda *_, **__: text),
                mock.patch.object(prices, "fetch_all", lambda urls, **_: [text for _ in urls]),
                redirect_stderr(io.StringIO()),
            ):
                found, errors = prices.collect(self.today)
                self.assertNotIn(provider, found)
                self.assertIn(provider, errors)

    def test_prices_finer_than_a_micro_round_up(self):
        self.assertEqual(prices.exact(0.0029999998), 3_000)
        self.assertEqual(prices.per_token("0.0000000087"), 8_700)
        self.assertEqual(prices.exact("0.0000015"), 2)
        self.assertIsNone(prices.exact(None))
        self.assertEqual([prices.size("1M"), prices.size("128K"), prices.size("128k", 1000)], [1_048_576, 131_072, 128_000])

    def test_a_gateways_tiers_become_a_long_context_price(self):
        def item(name, **extra):
            pricing = {"input": "0.000001", "output": "0.000002", **extra}
            return {"id": name, "type": "language", "context_window": 1000, "max_tokens": 100, "pricing": pricing}

        tiers = [{"cost": "0.000001", "min": 0, "max": 201}, {"cost": "0.000004", "min": 201}]
        three = [*tiers, {"cost": "0.000009", "min": 501}]
        items = [
            item("tiered", input_tiers=tiers), item("three", input_tiers=three),
            item("varies", varies_by_provider=True), item("unknown", request="0.01"),
            item("perplexity/sonar"), item("anthropic/a-batch"), item("free", input="0", output="0"),
            {"id": "embed", "type": "embedding", "context_window": 0, "pricing": {"input": "0.0000001"}},
        ]
        found = self.read(prices.vercel, {"vercel": json.dumps({"data": items})})
        self.assertEqual(found, {
            "tiered": "$1 / $2 / - / - / -; above 200: $4 / $2 / - / - / -; 1,000 in, 100 out",
            "embed": "$0.1 / $0.1 / - / - / -; 8,192 in, 1 out",
        })

    def test_long_context_tiers_in_documentation(self):
        page = """
| Model | Context | Input | Cached | Output |
| --- | --- | --- | --- | --- |
| grok-9 (< 200k prompt tokens) | 500k | $2 | $0.50 | $6 |
| grok-9 (≥ 200k prompt tokens) | 500k | $4 | $1 | $12 |
| grok-9-multi-agent (< 200k prompt tokens) | 500k | $2 | $0.50 | $6 |
"""
        about = "**Context window:** 500,000 tokens\n**Aliases:** `grok-9-latest`"
        found = self.read(prices.xai, {"models.md": page, "models/grok-9.md": about})
        price = "$2 / $6 / $0.5 / - / -; above 199,999: $4 / $12 / $1 / - / -; 500,000 in, 500,000 out"
        self.assertEqual(found, {"grok-9": price, "grok-9-latest": price})

        page = r"""
> **Cache writes** are billed once, at 1.25 times the input rate, on Anthropic models and on `openai/new-*`. On `amazon/one`, cache writes are billed at 1.25 times.
> | `openai/new-a` | x | 1,000,000 | 128,000 | 1 (≤272k) 2 (\>272k) | 5 (≤272k) 10 (\>272k) | 0.1 (≤272k) 0.2 (\>272k) |
> | `xai/b` | x | 1,000,000 | 128,000 | 1 (\<200k) 2 (≥200k) | 5 (\<200k) 10 (≥200k) | 0.1 (\<200k) 0.2 (≥200k) |
"""
        self.assertEqual(self.read(prices.perplexity, {"perplexity": page}), {
            "openai/new-a": "$1 / $5 / $0.1 / $1.25 / -; above 272,000: $2 / $10 / $0.2 / $2.5 / -; 1,000,000 in, 128,000 out",
            "xai/b": "$1 / $5 / $0.1 / - / -; above 199,999: $2 / $10 / $0.2 / - / -; 1,000,000 in, 128,000 out",
        })

    def test_the_higher_price_counts_when_it_depends_on_the_hour(self):
        page = """<table>
<tr><td colspan="2">MODEL</td><td>flash (1)</td><td>pro</td></tr>
<tr><td colspan="2">CONTEXT LENGTH</td><td colspan="2">1M</td></tr>
<tr><td colspan="2">MAX OUTPUT</td><td colspan="2">MAXIMUM: 384K</td></tr>
<tr><td rowspan="2">1M INPUT TOKENS (CACHE HIT)</td><td>OFF-PEAK</td><td>$0.01</td><td>$0.02</td></tr>
<tr><td>PEAK</td><td>$0.02</td><td>$0.04</td></tr>
<tr><td rowspan="2">1M INPUT TOKENS (CACHE MISS)</td><td>OFF-PEAK</td><td>$0.1</td><td>$0.2</td></tr>
<tr><td>PEAK</td><td>$0.2</td><td>$0.4</td></tr>
<tr><td rowspan="2">1M OUTPUT TOKENS</td><td>OFF-PEAK</td><td>$1</td><td>$2</td></tr>
<tr><td>PEAK</td><td>$2</td><td>$4</td></tr>
</table>"""
        self.assertEqual(self.read(prices.deepseek, {"deepseek": page}), {
            "flash": "$0.2 / $2 / $0.02 / - / -; 1,048,576 in, 384,000 out",
            "pro": "$0.4 / $4 / $0.04 / - / -; 1,048,576 in, 384,000 out",
        })

    def test_prices_for_training_a_model_are_not_its_prices(self):
        def table(label, price):
            cells = "".join(f'<span></span><span class="x">{cell}</span>' for cell in ["GLM 5.3 Fast", price, "$0.10", "$2.00"])
            return f'<div aria-label="{label}"><div role="row"><div role="rowheader">{cells}</div></div></div>'

        found = self.read(prices.baseten, {
            "docs.baseten": "| GLM-5.3 Fast | `zai/GLM-Fast` | 1048k | 131k |",
            "pricing": table("Token pricing ($ per 1M tokens)", "$1.00") + table("Loops token pricing", "$9.00"),
        })
        self.assertEqual(found, {"zai/GLM-Fast": "$1 / $2 / $0.1 / - / -; 1,049,000 in, 131,000 out"})

    def test_only_current_mistral_models_priced_by_token_are_listed(self):
        def card(number, ids, status="active", unit="/M Tokens", retired=None, price=1):
            pricing = [{"direction": "input", "unit": unit, "priceUsd": price}, {"direction": "output", "unit": unit, "priceUsd": 2}]
            return {
                "id": number, "slug": f"m{number}", "modelIds": ids, "status": status, "retiredAt": retired,
                "pricing": pricing, "contextWindow": 1000, "maxOutputTokens": None, "outputs": ["text"],
            }

        cards = [
            card(1, ["new", "latest"]), card(2, ["old", "latest"], "deprecated", price=9),
            card(3, ["gone"], "retired"), card(4, ["past"], retired="2020-01-01"), card(5, ["pages"], unit="/1000 Pages"),
        ]
        text = json.dumps(json.dumps(cards, separators=(",", ":")))[1:-1]
        page = f'<script>self.__next_f.push([1,"{text}"])</script>'
        found = self.read(lambda: prices.mistral(self.today), {"mistral": page})
        new, old = ("$%d / $2 / - / - / -; 1,000 in, 1,000 out" % price for price in (1, 9))
        self.assertEqual(found, {"new": new, "latest": new, "old": old})

    def test_gemini_api_prices_that_change_on_a_date(self):
        page = """Starting January 12, 2099, cache writes on all Gemini 4 models cost 1.25x the input price.
## Gemini 4 Test {#t}
[`gemini-4-test`](/x)
Standard
<table><tr><td>Feature</td><td>Free Tier</td><td>Paid Tier</td></tr>
<tr><td>Input price (text, image)</td><td>Free</td><td>$1.00 through December 31, 2098. $2.00 starting January 1, 2099. $7.00 (audio)</td></tr>
<tr><td>Output price (including thinking tokens)</td><td>Free</td><td>$5.00</td></tr>
<tr><td>Context caching price</td><td>-</td><td>$0.10 $1.00 / 1,000,000 tokens per hour (storage price)</td></tr></table>
## Gemini Live {#l}
[`gemini-4-live`](/x)
Standard
<table><tr><td>Input price</td><td>-</td><td>$1.00</td></tr></table>
"""
        about = "**Input token limit**\n1,048,576\n**Output token limit**\n65,536"
        found = self.read(lambda: prices.gemini_api(self.today), {"pricing.md": page, "models/": about})
        self.assertEqual(found, {
            "gemini-4-test": "$1 / $5 / $0.1 / - / -; 1,048,576 in, 65,536 out; from 2099-01-01: $2 / $5 / $0.1 / - / -"
            "; from 2099-01-12: $2 / $5 / $0.1 / $2.5 / -",
        })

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
        new = json.loads((self.folder / "site/v3.json").read_text())
        self.assertEqual(new["format"], 3)
        self.assertEqual(json.loads((self.folder / "site/v2.json").read_text())["format"], 2)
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


class Listings(unittest.TestCase):
    """Lists that quote the same thing in different units."""

    def read(self, reader, items):
        # Enough other models for the lists that have a least number of them.
        with mock.patch.object(prices, "listing", lambda _: items), mock.patch.object(prices, "need", self.check):
            return reader()[0]

    def check(self, condition, message):
        if "too few" not in message:
            self.assertTrue(condition, message)

    def rates(self, entry):
        table = entry["prices"]
        return [table.get(f"{name}_micros_per_million") for name in prices.RATES[:4]]

    def test_nanogpt_has_two_units(self):
        item = {"id": "a", "context_length": 500_000, "max_output_tokens": 100, "pricing": {
            "currency": "USD", "unit": "per_million_tokens", "prompt": 4, "completion": 20,
            "cacheReadInputPer1kTokens": 0.0004, "highContextThresholdTokens": 272_000,
            "inputPer1kTokensAbove200k": 0.008, "outputPer1kTokensAbove200k": 0.03,
        }}
        fee = {**item, "id": "fee", "pricing": {**item["pricing"], "request": 0.1}}
        found = self.read(prices.nanogpt, [item, fee])
        self.assertEqual(list(found), ["a"])
        self.assertEqual(self.rates(found["a"]), [4_000_000, 20_000_000, 400_000, None])
        long = found["a"]["prices"]["long_context"]
        self.assertEqual((long["above_input_tokens"], long["input_micros_per_million"]), (272_000, 8_000_000))

    def test_prices_per_token(self):
        item = {"id": "a", "context_length": 1000, "max": 100, "pricing": {
            "prompt": "$0.0000014", "completion": "$0.0000044", "request": "0", "image": "0", "input_cache_reads": "$0.00000026",
        }}
        fee = {**item, "id": "fee", "pricing": {**item["pricing"], "request": "0.01"}}
        free = {**item, "id": "free", "pricing": {"prompt": "0", "completion": "0"}}
        image = {**item, "id": "image", "output_modalities": ["image"]}
        found = self.read(lambda: prices.per_token_list("synthetic", 1, "max"), [item, fee, free, image])
        self.assertEqual(list(found), ["a"])
        self.assertEqual(self.rates(found["a"]), [1_400_000, 4_400_000, 260_000, None])

    def test_requesty_and_aihubmix_have_a_higher_tier(self):
        tiers = [{"prompt_tokens_threshold": start, "input_price": 1e-6 * by, "output_price": 5e-6 * by} for start, by in ((0, 1), (200, 2), (400, 3))]
        item = {"context_window": 1000, "max_output_tokens": 100, "supports_image_generation": False}
        found = self.read(prices.requesty, [{**item, "id": "two", "pricing": tiers[:2]}, {**item, "id": "three", "pricing": tiers}])
        self.assertEqual(list(found), ["two"])
        self.assertEqual(found["two"]["prices"]["long_context"]["output_micros_per_million"], 10_000_000)
        higher = {"input": 4, "output": 15, "tier": {"size": 272, "type": "context"}}
        item = {"model_id": "a", "types": "llm", "output_modalities": "text", "endpoints": "chat_completions", "context_length": 1000, "max_output": 100}
        found = self.read(prices.aihubmix, [{**item, "pricing": {"input": 2, "output": 10, "tiers": [higher]}}])
        self.assertEqual(found["a"]["prices"]["long_context"], {
            "above_input_tokens": 272, "input_micros_per_million": 4_000_000, "output_micros_per_million": 15_000_000,
        })


class Specialists(unittest.TestCase):
    """Pages with prices for sound and images."""

    def read(self, reader, pages):
        def fetch(url):
            return next(text for part, text in pages.items() if part in url)
        quiet = lambda condition, message: self.assertTrue(condition or "changed" in message, message)
        with mock.patch.object(prices, "fetch", fetch), mock.patch.object(prices, "need", quiet):
            return reader()[0]

    def test_fal_lists_plain_prices_only(self):
        page = lambda pricing: f"x\n## Pricing (USD)\n\n{pricing}\n\n## API\n- **`image_size`**"
        table = "| Billing unit | List price |\n| --- | --- |\n| {} | $0.025 |"
        names = ["a/mega", "a/image", "a/words", "a/flux-lora"]
        found = self.read(prices.fal, {
            "api.fal.ai": json.dumps({"models": [{"endpoint_id": name} for name in names], "has_more": False}),
            "a/mega": page(table.format("megapixel")), "a/image": page(table.format("image")),
            "a/words": page("$0.03 at 1K and $0.06 at 2K"), "a/flux-lora": page(table.format("image")),
        })
        self.assertEqual(list(found), ["a/mega", "a/image"])
        sizes = found["a/mega"]["prices"]["media"]["micros_per_image"]
        self.assertEqual([sizes[size] for size in ("512x512", "1024x1024", "1536x1024", "2048x2048")], [25_000, 25_000, 50_000, 100_000])
        self.assertEqual(found["a/image"]["prices"]["media"]["micros_per_image"], {"any": 25_000})

    def test_voyage_and_recraft(self):
        found = self.read(prices.voyage, {
            "embeddings.md": "| Model | Context |  |\n| - | - | - |\n| `voyage-4` | 32,000 | x |",
            "reranker.md": "number of tokens in any single document cannot exceed 32,000 for `rerank-3`, `rerank-3-lite` and `rerank-2.5`; and 4,000 for `rerank-lite-1`.",
            "pricing.md": "| M | a | b |\n| - | - | - |\n| `voyage-4`<br />`voyage-context-4` | $0.00006 | $0.06 |\n| `rerank-lite-1`<br />`rerank-3` | $0.00005 | $0.05 |",
        })
        limits = {name: entry["context_tokens"] for name, entry in found.items()}
        self.assertEqual(limits, {"voyage-4": 32_000, "rerank-lite-1": 4_000, "rerank-3": 32_000})
        found = self.read(prices.recraft, {
            "pricing.md": "| Model | Price | API units |\n| - | - | - |\n| [V4.1](https://x) | \\$0.035 | 35 |\n| V4.1 Pro Vector | \\$0.30 | 300 |\n| Vectorization | \\$0.01 | 10 |",
            "agents.md": "`recraftv4_1` and `recraftv4_1_pro_vector`",
        })
        table = {name: entry["prices"]["media"]["micros_per_image"]["any"] for name, entry in found.items()}
        self.assertEqual(table, {"recraftv4_1": 35_000, "recraftv4_1_pro_vector": 300_000})

    def test_replicate_lists_models_with_one_price_for_what_a_prompt_makes(self):
        def page(rows, required=("prompt",)):
            schema = {"components": {"schemas": {"Input": {"properties": {"prompt": {}}, "required": list(required)}}}}
            tiers = [{"prices": [{"metric": metric, "price": price, "title": title} for metric, price, title in rows]}]
            return f'<x>{{"dereferenced_openapi_schema": {json.dumps(schema)}, "billingConfig": {json.dumps({"current_tiers": tiers})}}}</x>'

        image = [("image_output_count", "$3", "per thousand output images")]
        tokens = [("token_input_count", "$2.50", "per million input tokens"), ("token_output_count", "$0.01", "per thousand output tokens")]
        pages = {
            "a/flux": page(image), "a/edit": page(image, ("prompt", "image")), "openai/gpt-4o": page(tokens),
            "a/unknown-size": page(tokens), "a/second": page([("run_time", "$0.001", "per second")]),
        }
        links = "".join(f'<a href="/{name}">' for name in [*pages, "a/flux-lora"])
        with unittest.mock.patch.object(prices, "need", lambda *_: None):
            found = self.read(prices.replicate, {"collections/": links, **pages})
        self.assertEqual(found, {
            "a/flux": {"prices": {"media": {"micros_per_image": {"any": 3_000}}}},
            "openai/gpt-4o": {"context_tokens": 128_000, "max_output_tokens": 16_384, "prices": {
                "input_micros_per_million": 2_500_000, "output_micros_per_million": 10_000_000}},
        })

    def test_flux_costs_by_size(self):
        def product(name, *rows):
            rows = [{"name": label, "price": price} for label, price in rows]
            return {"name": name, "offers": {"priceSpecification": rows if len(rows) > 1 else rows[0]}}

        tiers = [("768 × 768 image", 0.041), ("1K image", 0.048), ("1.5K image", 0.07), ("2K image", 0.1), ("4K image", 0.607)]
        first = [("First megapixel", 0.03), ("Additional megapixels", 0.015)]
        products = [product(name, *first) for name in prices.FLUX_MODELS if name.startswith("FLUX.2") and "flex" not in name]
        products += [product("FLUX.2 [flex]", ("Per megapixel", 0.05)), product("FLUX 3 Image", *tiers), product("FLUX 3 Image Klein", *tiers), product("FLUX Erase", *first)]
        data = json.dumps({"@graph": products})
        found = self.read(prices.black_forest_labs, {"pricing": f'<script type="application/ld+json">{data}</script>'})
        price = lambda name, size: found[name]["prices"]["media"]["micros_per_image"][size]
        sizes = ("768x768", "1024x1024", "1536x1024", "2048x2048")
        self.assertEqual([price("flux-2-pro", size) for size in sizes], [30_000, 30_000, 45_000, 75_000])
        self.assertEqual([price("flux-2-flex", size) for size in sizes], [50_000, 50_000, 100_000, 200_000])
        self.assertEqual([price("flux-3-image", size) for size in sizes], [41_000, 48_000, 70_000, 100_000])

    def test_watsonx_joins_ibms_prices_and_models(self):
        rows = [("granite-4h-small", "<td>IBM</td><td>USD 0.0636 per 1M tokens input</td><td>USD 0.265 per 1M tokens output</td>"),
                ("llama-3-3-70b-instruct", "<td>Meta</td><td>USD 0.7526</td>"), ("gone", "<td>IBM</td><td>Not available</td>"),
                ("slate", "<td>USD 0.106 per million tokens</td>")]
        spec = lambda name, *does: {"model_id": name, "functions": [{"id": kind} for kind in does], "model_limits": {"max_sequence_length": 512}}
        models = [spec("ibm/granite-4-h-small", "text_chat"), spec("meta-llama/llama-3-3-70b-instruct", "text_chat"), spec("ibm/slate", "embedding", "rerank"), spec("ibm/gone", "text_chat")]
        with unittest.mock.patch.object(prices, "need", lambda *_: None):
            found = self.read(prices.watsonx, {
                "pricing": "".join(f"<tr><td>{name}</td>{cells}</tr>" for name, cells in rows),
                "foundation_model_specs": json.dumps({"resources": models}),
            })
        self.assertEqual({name: entry["prices"]["input_micros_per_million"] for name, entry in found.items()}, {
            "ibm/granite-4-h-small": 63_600, "meta-llama/llama-3-3-70b-instruct": 752_600, "ibm/slate": 106_000})
        self.assertEqual(found["ibm/granite-4-h-small"]["prices"]["output_micros_per_million"], 265_000)


if __name__ == "__main__":
    unittest.main()
