#!/usr/bin/env python3
"""Uses the dashboard in a real browser, as an admin and as a team member.

    pip install playwright axe-playwright-python && playwright install chromium
    cargo build && python3 tests/dashboard/test_dashboard.py

Starts its own gateway in front of a fake provider. Nothing leaves the machine.
"""

import http.server
import json
import os
import pathlib
import re
import socket
import subprocess
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request

from axe_playwright_python.sync_playwright import Axe
from playwright.sync_api import expect, sync_playwright

ROOT = pathlib.Path(__file__).resolve().parents[2]
RELAYORB = os.environ.get("RELAYORB_BIN", str(ROOT / "target/debug/relayorb"))
ADMIN_KEY = "a-key-for-tests-only-0123456789abcdef"


class Provider(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        self.rfile.read(int(self.headers["content-length"]))
        answer = {"id": "1", "object": "chat.completion", "created": 1, "model": "m",
                  "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": "Hello"}}],
                  "usage": {"prompt_tokens": 1000, "completion_tokens": 500, "total_tokens": 1500}}
        body = json.dumps(answer).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


def free_port():
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


class Dashboard(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.folder = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.folder.cleanup)
        provider = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider)
        threading.Thread(target=provider.serve_forever, daemon=True).start()
        cls.addClassCleanup(provider.shutdown)
        cls.provider = f"http://127.0.0.1:{provider.server_port}/v1"
        cls.url = f"http://127.0.0.1:{free_port()}"
        route = {"provider": "openai", "model": "small", "key_env": "PROVIDER", "base_url": cls.provider,
                 "context_tokens": 100000, "max_output_tokens": 1000,
                 "prices": {"input_micros_per_million": 1000000, "output_micros_per_million": 2000000}}
        config = pathlib.Path(cls.folder.name, "relayorb.json")
        config.write_text(json.dumps({
            "listen": cls.url.removeprefix("http://"), "admin_key_env": "ADMIN", "price_updates": False,
            "routes": {"small": route, "large": {**route, "model": "large"}},
        }))
        env = {**os.environ, "PROVIDER": "provider-key", "ADMIN": ADMIN_KEY, "RELAYORB_ROUTE_EXTRA": "other-key"}
        gateway = subprocess.Popen(
            [RELAYORB, "--db", str(config.with_name("test.db")), "gateway", "serve", "--config", str(config)], env=env)
        cls.addClassCleanup(gateway.wait)
        cls.addClassCleanup(gateway.terminate)
        for _ in range(100):
            try:
                urllib.request.urlopen(cls.url + "/health")
                break
            except OSError:
                time.sleep(0.1)
        playwright = sync_playwright().start()
        cls.addClassCleanup(playwright.stop)
        cls.browser = playwright.chromium.launch()
        cls.addClassCleanup(cls.browser.close)

    def open(self, **options):
        context = self.browser.new_context(**options)
        self.addCleanup(context.close)
        page = context.new_page()
        page.set_default_timeout(10000)
        self.errors = []
        page.on("pageerror", lambda error: self.errors.append(str(error)))
        page.on("console", lambda line: line.type == "error" and "status of 4" not in line.text and self.errors.append(line.text))
        return page

    def tearDown(self):
        self.assertEqual(self.errors, [])

    def sign_in(self, page):
        page.goto(self.url + "/admin")
        page.get_by_label("Admin key").fill(ADMIN_KEY)
        page.get_by_role("button", name="Sign in").click()
        expect(page.get_by_role("link", name="Overview")).to_be_visible()

    def go(self, page, name):
        page.get_by_role("link", name=name, exact=True).click()
        expect(page.get_by_role("heading", level=1, name=name)).to_be_visible()

    def ask(self, key, model="small"):
        body = {"model": model, "messages": [{"role": "user", "content": "Hi"}]}
        request = urllib.request.Request(
            self.url + "/v1/chat/completions", json.dumps(body).encode(),
            {"authorization": "Bearer " + key, "content-type": "application/json"})
        try:
            return urllib.request.urlopen(request).status
        except urllib.error.HTTPError as error:
            return error.code

    def make_key(self, page, name, **choices):
        self.go(page, "Keys")
        page.get_by_role("button", name="New key").click()
        form = page.get_by_role("dialog")
        form.get_by_label("Name").fill(name)
        for label, value in choices.items():
            form.get_by_label(label).select_option(value)
        form.get_by_role("button", name="Make key").click()
        key = page.locator("dialog pre").first
        expect(key).to_contain_text("rk-")
        secret = key.text_content()
        page.get_by_role("button", name="Done").click()
        return secret

    def test_keys_from_making_to_revoking(self):
        page = self.open()
        self.sign_in(page)
        key = self.make_key(page, "first")
        self.assertEqual(self.ask(key), 200)
        row = page.get_by_role("row", name=re.compile("first"))
        page.reload()
        expect(row).to_contain_text("$0.002 of $5.00 today")
        # A change touches only what was changed.
        row.get_by_role("button", name="Edit").click()
        form = page.get_by_role("dialog")
        expect(form.get_by_label("Each day")).to_have_value("5")
        form.get_by_label("Each month").fill("90")
        form.get_by_label("Only these").check()
        form.get_by_label("large").check()
        form.get_by_role("button", name="Save changes").click()
        expect(row).to_contain_text("of $90.00 this month")
        expect(row).to_contain_text("60 requests a minute")
        self.assertEqual(self.ask(key), 403)
        self.assertEqual(self.ask(key, "large"), 200)
        row.get_by_role("button", name="New secret").click()
        page.get_by_role("button", name="Make new secret").click()
        expect(page.locator("dialog pre").first).to_contain_text("rk-")
        new = page.locator("dialog pre").first.text_content()
        page.get_by_text("How to use it").click()
        expect(page.locator("dialog")).to_contain_text("ANTHROPIC_AUTH_TOKEN=" + new)
        page.get_by_role("button", name="Done").click()
        self.assertEqual((self.ask(key, "large"), self.ask(new, "large")), (401, 200))
        row.get_by_role("button", name="Revoke").click()
        page.get_by_role("button", name="Revoke key").click()
        expect(row).to_contain_text("Revoked")
        self.assertEqual(self.ask(new, "large"), 401)
        # The refusal names the model that was asked for.
        self.go(page, "Requests")
        page.get_by_label("Result").select_option("route_denied")
        expect(page.get_by_role("row", name=re.compile("first small Refused, model not allowed"))).to_be_visible()

    def test_a_member_sees_and_changes_only_what_is_theirs(self):
        page = self.open()
        self.sign_in(page)
        self.go(page, "Teams")
        page.get_by_role("button", name="New team").click()
        form = page.get_by_role("dialog")
        form.get_by_label("Name").fill("growth")
        form.get_by_label("Each month").fill("100")
        form.get_by_role("button", name="Add team").click()
        expect(page.get_by_role("row", name=re.compile("growth"))).to_contain_text("of $100.00 this month")
        self.go(page, "Users")
        page.get_by_role("button", name="Add user").click()
        form = page.get_by_role("dialog")
        form.get_by_label("Email address").fill("Ana@example.com")
        form.get_by_label("Each day").fill("3")
        form.get_by_role("button", name="Add user").click()
        link = page.locator("dialog pre").first
        expect(link).to_contain_text("/admin#link=")
        link = link.text_content()
        page.get_by_role("button", name="Done").click()
        self.go(page, "Teams")
        page.get_by_role("button", name="Members").click()
        page.get_by_label("Person").fill("nobody@example.com")
        page.get_by_role("button", name="Add to team").click()
        expect(page.locator("dialog [role=alert]")).to_be_visible()
        page.get_by_label("Person").fill("ana@example.com")
        page.get_by_role("button", name="Add to team").click()
        expect(page.locator("dialog")).to_contain_text("ana@example.com")
        page.get_by_role("button", name="Done").click()
        self.make_key(page, "not-anas")

        ana = self.open()
        ana.goto(link)
        expect(ana.get_by_role("link", name="Overview")).to_be_visible()
        expect(ana.locator("#who")).to_have_text("ana@example.com")
        self.assertNotIn("link=", ana.url)
        expect(ana.get_by_role("link", name="Audit log")).to_have_count(0)
        key = self.make_key(ana, "anas-key", Team="growth")
        self.assertEqual(self.ask(key), 200)
        expect(ana.get_by_role("row", name=re.compile("anas-key"))).to_be_visible()
        expect(ana.get_by_role("row", name=re.compile("not-anas"))).to_have_count(0)
        self.go(ana, "Models")
        expect(ana.get_by_role("button", name="Add model")).to_have_count(0)
        ana.reload()
        expect(ana.locator("#who")).to_have_text("ana@example.com")
        ana.get_by_role("button", name="Sign out").click()
        expect(ana.get_by_role("heading", name="Sign in to RelayOrb")).to_be_visible()
        ana.goto(self.url + "/admin")
        ana.goto(link)
        expect(ana.get_by_role("alert")).to_be_visible()

    def test_models_groups_limits_and_the_audit_log(self):
        page = self.open()
        self.sign_in(page)
        key = self.make_key(page, "models")
        self.go(page, "Models")
        page.get_by_role("button", name="Add model").click()
        form = page.get_by_role("dialog")
        form.get_by_label("Provider", exact=True).select_option("openai")
        form.get_by_label("Model", exact=True).fill("extra-model")
        form.get_by_label("Name for clients").fill("extra")
        form.get_by_role("button", name="Add model").click()
        expect(form.get_by_role("alert")).to_contain_text("extra-model")
        form.get_by_text("More settings").click()
        form.get_by_label("Variable with the key").fill("RELAYORB_ROUTE_EXTRA")
        form.get_by_label("Address").fill(self.provider)
        form.get_by_label("Longest prompt").fill("100000")
        form.get_by_label("Longest answer").fill("1000")
        form.get_by_label("Price in").fill("1")
        form.get_by_label("Price out").fill("2")
        form.get_by_role("button", name="Add model").click()
        expect(page.get_by_role("row", name=re.compile("^extra "))).to_contain_text("$2.00")
        self.assertEqual(self.ask(key, "extra"), 200)
        page.get_by_role("button", name="New group").click()
        form = page.get_by_role("dialog")
        form.get_by_label("Name").fill("mixed")
        share = form.get_by_role("group", name="Share of requests")
        share.get_by_label("Add a model").fill("nothing-like-it")
        share.get_by_role("button", name="Add").click()
        expect(share.get_by_role("button", name=re.compile("^Remove"))).to_have_count(0)
        share.get_by_label("Add a model").fill("extra")
        share.get_by_role("button", name="Add").click()
        share.get_by_label("extra", exact=True).fill("2")
        form.get_by_role("button", name="Add group").click()
        expect(page.get_by_role("row", name=re.compile("^mixed "))).to_contain_text("extra, 2")
        self.assertEqual(self.ask(key, "mixed"), 200)
        # A model on a server of one's own needs no key, and editing keeps its prices.
        page.get_by_role("row", name=re.compile("^extra ")).get_by_role("button", name="Edit").click()
        form = page.get_by_role("dialog")
        expect(form.get_by_label("Price in")).to_have_value("1")
        form.get_by_label("Variable with the key").fill("")
        form.get_by_label("Retries").fill("2")
        form.get_by_role("button", name="Save changes").click()
        expect(page.get_by_role("row", name=re.compile("^extra "))).to_contain_text("$2.00")
        self.assertEqual(self.ask(key, "extra"), 200)
        page.get_by_role("row", name=re.compile("^extra ")).get_by_role("button", name="Remove").click()
        page.get_by_role("dialog").get_by_role("button", name="Remove").click()
        expect(page.get_by_role("dialog").get_by_role("alert")).to_contain_text("mixed uses extra")
        page.get_by_role("button", name="Cancel").click()

        self.go(page, "Settings")
        page.get_by_role("button", name="Change limits").click()
        page.get_by_role("dialog").get_by_label("Each month").fill("500")
        page.get_by_role("button", name="Save limits").click()
        expect(page.get_by_text("of $500.00 this month")).to_be_visible()
        self.go(page, "Audit log")
        expect(page.get_by_role("row", name=re.compile("changed the limits on the whole gateway"))).to_be_visible()
        expect(page.get_by_role("row", name=re.compile("added group mixed"))).to_be_visible()
        self.go(page, "Usage")
        page.get_by_label("Split by").select_option("key")
        expect(page.get_by_role("cell", name="models")).to_be_visible()

    def check(self, page, name):
        found = [f"{rule['id']}: {node['html'][:120]}" for rule in Axe().run(page).response["violations"] for node in rule["nodes"]]
        self.assertEqual(found, [], f"{name} isn't accessible")

    def test_the_keyboard_is_enough(self):
        page = self.open()
        page.goto(self.url + "/admin")
        page.get_by_label("Admin key").press_sequentially(ADMIN_KEY)
        page.keyboard.press("Enter")
        expect(page.locator("#view h1")).to_be_visible()
        page.goto(self.url + "/admin#/keys")
        page.get_by_role("button", name="New key").focus()
        page.keyboard.press("Enter")
        expect(page.get_by_role("dialog").get_by_label("Name")).to_be_focused()
        self.check(page, "New key")
        page.keyboard.press("Escape")
        expect(page.get_by_role("dialog")).to_have_count(0)
        expect(page.get_by_role("button", name="New key")).to_be_focused()

    def test_every_page_fits_a_phone_in_both_themes(self):
        for theme in ("light", "dark"):
            page = self.open(viewport={"width": 360, "height": 740}, color_scheme=theme)
            page.goto(self.url + "/admin")
            self.check(page, "Sign in")
            page.get_by_label("Admin key").fill("wrong")
            page.get_by_role("button", name="Sign in").click()
            expect(page.get_by_role("alert")).to_contain_text("isn't right")
            page.get_by_label("Admin key").fill(ADMIN_KEY)
            page.get_by_role("button", name="Sign in").click()
            expect(page.locator("#view h1")).to_be_visible()
            for name in ("Usage", "Requests", "Keys", "Teams", "Users", "Models", "Settings", "Audit log"):
                page.get_by_role("button", name="Menu").click()
                self.go(page, name)
                over = page.evaluate("document.documentElement.scrollWidth - innerWidth")
                self.assertLessEqual(over, 0, f"{name} scrolls sideways")
                self.check(page, f"{name} ({theme})")


if __name__ == "__main__":
    unittest.main(verbosity=2)
