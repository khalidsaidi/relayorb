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
import pty
import re
import select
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
        self.reply(answer)

    def do_GET(self):
        """A REST API with one operation, which tells callers what token they sent."""
        if self.path == "/v1/openapi.json":
            answer = {"openapi": "3.0.0", "info": {"title": "Notes", "version": "1"}, "paths": {"/me": {"get": {
                "operationId": "who_am_i", "summary": "Says who asks", "responses": {"200": {"description": "You"}}}}}}
        else:
            answer = {"token": self.headers["authorization"]}
        self.reply(answer)

    def reply(self, answer):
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

    def ask(self, key, model="small", **more):
        body = {"model": model, "messages": [{"role": "user", "content": "Hi"}], **more}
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
        page.get_by_label("Result").select_option(label="Refused for lack of access")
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
        expect(page.locator("dialog[open]")).to_contain_text("ana@example.com")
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
        page.get_by_role("row", name=re.compile("^mixed ")).get_by_role("button", name="Edit").click()
        form = page.get_by_role("dialog")
        form.get_by_label("Which one to choose").select_option("cheapest")
        form.get_by_label("Keep each conversation on one model").check()
        form.get_by_text("More settings").click()
        form.get_by_label("Send a copy to").select_option(index=1)
        form.get_by_label("Of how many requests").fill("5")
        form.get_by_role("button", name="Save changes").click()
        mixed = page.get_by_role("row", name=re.compile("^mixed "))
        expect(mixed).to_contain_text("The cheapest for the request")
        expect(mixed).to_contain_text("Copies 5%")
        self.assertEqual(self.ask(key, "mixed"), 200)
        mixed.get_by_role("button", name="Edit").click()
        form = page.get_by_role("dialog")
        expect(form.get_by_label("Which one to choose")).to_have_value("cheapest")
        expect(form.get_by_label("Keep each conversation on one model")).to_be_checked()
        form.get_by_label("Send a copy to").select_option("")
        form.get_by_role("button", name="Save changes").click()
        expect(mixed).not_to_contain_text("Copies")
        # A model on a server of one's own needs no key, and editing keeps its prices.
        page.get_by_role("row", name=re.compile("^extra ")).get_by_role("button", name="Edit").click()
        form = page.get_by_role("dialog")
        expect(form.get_by_label("Price in")).to_have_value("1")
        form.get_by_label("Variable with the key").fill("")
        form.get_by_label("Retries").fill("2")
        form.get_by_label("Tags").fill("eu, fast")
        form.get_by_label("Temperature").fill("0.3")
        form.get_by_label("System prompt").fill("Be brief.")
        form.get_by_label("Headers for the provider").fill("X-Team: red")
        form.get_by_role("button", name="Save changes").click()
        expect(form).to_have_count(0)
        page.reload()
        expect(page.get_by_role("row", name=re.compile("^extra "))).to_contain_text("$2.00")
        self.assertEqual(self.ask(key, "extra"), 200)
        page.get_by_role("row", name=re.compile("^extra ")).get_by_role("button", name="Edit").click()
        form = page.get_by_role("dialog")
        for label, value in {"Tags": "eu, fast", "Temperature": "0.3", "System prompt": "Be brief.", "Headers for the provider": "X-Team: ********"}.items():
            expect(form.get_by_label(label)).to_have_value(value)
        form.get_by_role("button", name="Cancel").click()
        page.get_by_role("row", name=re.compile("^extra ")).get_by_role("button", name="Remove").click()
        page.get_by_role("dialog").get_by_role("button", name="Remove").click()
        expect(page.get_by_role("dialog").get_by_role("alert")).to_contain_text("mixed uses extra")
        page.get_by_role("button", name="Cancel").click()

        # A model of the config file can be changed here, and put back.
        large = page.get_by_role("row", name=re.compile("^large "))
        expect(large).to_contain_text("In the config file")
        large.get_by_role("button", name="Edit").click()
        page.get_by_role("dialog").get_by_label("Price out").fill("77")
        page.get_by_role("dialog").get_by_role("button", name="Save changes").click()
        expect(large).to_contain_text("$77.00")
        expect(large).to_contain_text("Changed here")
        self.assertEqual(self.ask(key, "large"), 200)
        large.get_by_role("button", name="Put back").click()
        page.get_by_role("dialog").get_by_role("button", name="Put back").click()
        expect(large).not_to_contain_text("$77.00")
        expect(large).to_contain_text("In the config file")
        # A server on one's own network needs only an address.
        page.get_by_role("button", name="Add model").click()
        form = page.get_by_role("dialog")
        form.get_by_label("Provider", exact=True).select_option("openai")
        form.get_by_label("Model", exact=True).fill("home-model")
        form.get_by_text("More settings").click()
        form.get_by_label("Address").fill(self.provider)
        form.get_by_role("button", name="Add model").click()
        expect(page.get_by_role("row", name=re.compile("^home-model "))).to_contain_text("Free, on your network")
        self.assertEqual(self.ask(key, "home-model"), 200)

        self.go(page, "Settings")
        page.get_by_role("button", name="Change limits").click()
        page.get_by_role("dialog").get_by_label("Each month").fill("500")
        page.get_by_role("button", name="Save limits").click()
        expect(page.get_by_text("of $500.00 this month")).to_be_visible()
        self.go(page, "Audit log")
        expect(page.get_by_role("row", name=re.compile("changed the limits on the whole gateway"))).to_be_visible()
        expect(page.get_by_role("row", name=re.compile("added group mixed"))).to_be_visible()
        self.go(page, "Usage")
        page.get_by_label("Show by").select_option("key")
        expect(page.get_by_role("cell", name="models")).to_be_visible()

    def test_prompts_have_versions(self):
        page = self.open()
        self.sign_in(page)
        key = self.make_key(page, "prompts")
        self.go(page, "Prompts")
        page.get_by_role("button", name="Add prompt").click()
        form = page.get_by_role("dialog")
        form.get_by_label("Name").fill("greeting")
        form.get_by_label("Text").fill("Greet {{who}}.")
        form.get_by_role("button", name="Add message").click()
        form.get_by_label("Text").nth(1).fill("Hello")
        self.check(page, "Add prompt")
        form.get_by_role("button", name="Add prompt").click()
        row = page.get_by_role("row", name=re.compile("^greeting "))
        expect(row).to_contain_text("who")
        self.assertEqual(self.ask(key, prompt_id="greeting", prompt_variables={"who": "Ana"}), 200)
        self.assertEqual(self.ask(key, prompt_id="greeting"), 400)
        row.get_by_role("button", name="Edit").click()
        form = page.get_by_role("dialog")
        expect(form.get_by_label("Text").nth(1)).to_have_value("Hello")
        form.get_by_label("Text").first.fill("Greet everyone.")
        form.get_by_role("button", name="Save new version").click()
        expect(row).not_to_contain_text("who")
        self.assertEqual(self.ask(key, prompt_id="greeting"), 200)
        row.get_by_role("button", name="Versions").click()
        page.get_by_text(re.compile("^Version 1,")).click()
        self.check(page, "Versions")
        page.get_by_role("button", name="Use this version").click()
        expect(row).to_contain_text("who")
        row.get_by_role("button", name="Use it").click()
        expect(page.get_by_role("dialog").locator("pre").first).to_contain_text('"prompt_id": "greeting"')
        page.get_by_role("button", name="Done").click()
        self.go(page, "Audit log")
        expect(page.get_by_role("row", name=re.compile("went to another version of prompt greeting"))).to_be_visible()

    def test_models_can_be_checked(self):
        page = self.open()
        self.sign_in(page)
        self.go(page, "Models")
        page.get_by_role("button", name="Check models").click()
        expect(page.get_by_role("row", name=re.compile("^small "))).to_contain_text("Works")

    def test_people_enter_tokens_for_a_rest_api(self):
        page = self.open()
        self.sign_in(page)
        self.go(page, "MCP servers")
        page.get_by_role("button", name="Add server").click()
        form = page.get_by_role("dialog")
        form.get_by_label("Name").fill("notes")
        form.get_by_label("Address", exact=True).fill(self.provider)
        expect(form.get_by_label("Address of the OpenAPI file")).to_be_hidden()
        form.get_by_label("What is there").select_option("openapi")
        form.get_by_label("Address of the OpenAPI file").fill(self.provider + "/openapi.json")
        form.get_by_label("Sign-in", exact=True).select_option("token")
        form.get_by_label("Where people get one").fill("Ask Bo")
        form.get_by_label("Every key can use it").check()
        self.check(page, "Add MCP server")
        form.get_by_role("button", name="Add server").click()
        row = page.get_by_role("row", name=re.compile("^notes"))
        expect(row).to_contain_text("Everyone with their own token")
        row.get_by_role("button", name="Edit").click()
        expect(form.get_by_label("What is there")).to_have_value("openapi")
        expect(form.get_by_label("Where people get one")).to_have_value("Ask Bo")
        page.keyboard.press("Escape")

        admin = lambda method, path, body: json.load(urllib.request.urlopen(urllib.request.Request(
            self.url + "/admin/api/" + path, json.dumps(body).encode(),
            {"authorization": "Bearer " + ADMIN_KEY, "content-type": "application/json"}, method=method)))
        admin("PUT", "users/cy", {"role": "member"})
        key = admin("POST", "keys", {"name": "cy-1", "settings": {"allowed_routes": ["*"], "user": "cy", "daily_budget_micros": 1000000}})["key"]
        cy = self.open()
        cy.goto(self.url + admin("POST", "users/cy/link", {})["path"])
        self.go(cy, "MCP servers")
        row = cy.get_by_role("row", name=re.compile("^notes"))
        with cy.expect_popup() as popup:
            row.get_by_role("button", name="Enter token").click()
        entry = popup.value
        expect(entry.get_by_text("Ask Bo")).to_be_visible()
        self.check(entry, "Your token")
        entry.get_by_label("Token").fill("cys-own-token")
        entry.get_by_role("button", name="Save").click()
        expect(entry.get_by_role("button", name="Save")).to_have_count(0)
        cy.reload()
        expect(row).to_contain_text("RelayOrb has yours")
        expect(row).to_contain_text("1 tool")
        call = urllib.request.Request(
            self.url + "/mcp-rest/tools/call", json.dumps({"name": "notes-who_am_i"}).encode(),
            {"authorization": "Bearer " + key, "content-type": "application/json"})
        self.assertIn("Bearer cys-own-token", urllib.request.urlopen(call).read().decode())
        row.get_by_role("button", name="Forget token").click()
        cy.get_by_role("dialog").get_by_role("button", name="Forget token").click()
        expect(row.get_by_role("button", name="Enter token")).to_be_visible()
        with self.assertRaises(urllib.error.HTTPError) as refused:
            urllib.request.urlopen(call)
        self.assertEqual(refused.exception.code, 401)

    def test_a_typed_token_is_never_shown_again(self):
        page = self.open()
        self.sign_in(page)
        self.go(page, "MCP servers")
        page.get_by_role("button", name="Add server").click()
        form = page.get_by_role("dialog")
        form.get_by_label("Name").fill("shared")
        form.get_by_label("Address", exact=True).fill(self.provider)
        form.get_by_label("What is there").select_option("openapi")
        form.get_by_label("Address of the OpenAPI file").fill(self.provider + "/openapi.json")
        form.get_by_label("Headers", exact=True).fill("Authorization: Bearer typed-token")
        form.get_by_role("button", name="Add server").click()
        row = page.get_by_role("row", name=re.compile("^shared"))
        expect(row).to_contain_text("1 tool")

        # Saving the form again keeps the token that it doesn't show.
        row.get_by_role("button", name="Edit").click()
        expect(form.get_by_label("Headers", exact=True)).to_have_value("Authorization: ********")
        form.get_by_label("What it's for").fill("Notes of the team")
        form.get_by_role("button", name="Save changes").click()
        expect(row).to_contain_text("Notes of the team")

        # Tools are ticked, not typed.
        self.go(page, "Teams")
        page.get_by_role("button", name="New team").click()
        form.get_by_label("Name").fill("readers")
        form.get_by_label("Each month").fill("5")
        tools = form.get_by_role("group", name="MCP tools")
        tools.get_by_label("Only these").check()
        box = tools.locator(".row", has=page.get_by_label("shared", exact=True))
        box.get_by_text("Choose from its tools").click()
        # Nothing is granted before it's ticked.
        expect(box.get_by_label("who_am_i")).not_to_be_checked()
        # The whole server includes each of its tools.
        tools.get_by_label("shared", exact=True).check()
        expect(box.get_by_label("who_am_i")).to_be_checked()
        tools.get_by_label("shared", exact=True).uncheck()
        expect(box.get_by_label("who_am_i")).not_to_be_checked()
        box.get_by_label("who_am_i").check()
        expect(tools.get_by_label("shared", exact=True)).to_be_checked()
        expect(box.get_by_label("Tools of shared")).to_have_value("who_am_i")
        self.check(page, "New team")
        form.get_by_role("button", name=re.compile("team$")).click()
        expect(page.get_by_role("row", name=re.compile("^readers"))).to_be_visible()

        ask = lambda path, method="GET", body=None: urllib.request.urlopen(urllib.request.Request(
            self.url + path, json.dumps(body).encode() if body else None,
            {"authorization": "Bearer " + ADMIN_KEY, "content-type": "application/json"}, method=method)).read().decode()
        settings = {"allowed_routes": ["*"], "team": "readers", "daily_budget_micros": 1000000}
        key = json.loads(ask("/admin/api/keys", "POST", {"name": "reader", "settings": settings}))["key"]
        call = urllib.request.Request(
            self.url + "/mcp-rest/tools/call", json.dumps({"name": "shared-who_am_i"}).encode(),
            {"authorization": "Bearer " + key, "content-type": "application/json"})
        self.assertIn("Bearer typed-token", urllib.request.urlopen(call).read().decode())
        for place in ["audit", "mcp"]:
            answer = ask("/admin/api/" + place)
            self.assertNotIn("typed-token", answer)
            self.assertNotIn("sealed:", answer)
        for file in pathlib.Path(self.folder.name).iterdir():
            self.assertNotIn(b"typed-token", file.read_bytes(), file)

        # The log says who called what, and can be saved.
        self.go(page, "Requests")
        page.get_by_label("What").select_option("tools")
        page.get_by_label("Team").select_option("readers")
        expect(page.get_by_role("row", name=re.compile("shared.who_am_i"))).to_contain_text("Team readers")
        with page.expect_download() as saved:
            page.get_by_role("button", name="Download CSV").click()
        lines = pathlib.Path(saved.value.path()).read_text().splitlines()
        self.assertIn("shared/who_am_i", lines[1])
        self.check(page, "Requests")
        for place in ["teams/readers", "mcp/shared"]:
            ask("/admin/api/" + place, "DELETE")

    def test_the_api_describes_itself(self):
        page = self.open()
        self.sign_in(page)
        self.go(page, "Settings")
        page.get_by_role("link", name="Do all this from a program").click()
        expect(page.get_by_role("heading", level=2, name="Teams and users", exact=True)).to_be_visible()
        page.get_by_label("Find an address").fill("post keys")
        expect(page.get_by_role("heading", level=2, name="Teams and users", exact=True)).to_be_hidden()
        page.locator("summary", has_text="Makes a key.").click()
        expect(page.locator("pre:visible")).to_contain_text('"daily_budget_micros": 5000000')
        self.check(page, "API")

    def test_limits_on_a_model_a_block_and_a_customer(self):
        page = self.open()
        self.sign_in(page)
        key = self.make_key(page, "narrow")
        row = page.get_by_role("row", name=re.compile("^narrow"))
        row.get_by_role("button", name="Edit").click()
        form = page.get_by_role("dialog")
        form.get_by_text("Limits on single models").click()
        form.get_by_label("Model", exact=True).fill("small")
        form.get_by_role("button", name="Add", exact=True).click()
        self.check(page, "The form of a key")
        form.get_by_role("group", name="small").get_by_label("Requests a minute").fill("1")
        form.get_by_role("button", name="Save changes").click()
        expect(row).to_contain_text("small")
        self.assertEqual([self.ask(key), self.ask(key), self.ask(key, "large")], [200, 429, 200])
        row.get_by_role("button", name="Block").click()
        expect(row.get_by_role("button", name="Allow again")).to_be_visible()
        self.assertEqual(self.ask(key, "large"), 401)
        row.get_by_role("button", name="Allow again").click()
        expect(row.get_by_role("button", name="Block")).to_be_visible()
        self.assertEqual(self.ask(key, "large"), 200)
        self.go(page, "Customers")
        page.get_by_role("button", name="Add customer").click()
        form = page.get_by_role("dialog")
        form.get_by_label("Name").fill("acme")
        form.get_by_label("Each day").fill("7")
        form.get_by_role("button", name="Save limits").click()
        expect(page.get_by_role("row", name=re.compile("^acme"))).to_contain_text("of $7.00 today")
        self.check(page, "Customers")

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
            for name in ("Usage", "Requests", "Keys", "Teams", "Users", "Models", "Prompts", "Settings", "Audit log"):
                page.get_by_role("button", name="Menu").click()
                self.go(page, name)
                over = page.evaluate("document.documentElement.scrollWidth - innerWidth")
                self.assertLessEqual(over, 0, f"{name} scrolls sideways")
                self.check(page, f"{name} ({theme})")


class FirstUse(unittest.TestCase):
    """Someone who has just installed RelayOrb and has no provider key on the machine."""

    def setUp(self):
        self.folder = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.addCleanup(self.folder.cleanup)
        home = self.home = pathlib.Path(self.folder.name)
        tools = home / "bin"
        tools.mkdir()
        (tools / "claude").write_text('#!/bin/sh\necho "claude runs with $*"\n')
        (tools / "claude").chmod(0o755)
        # CLAUDECODE says that an agent runs the commands, so they show no secrets.
        # Through a proxy that isn't there, no provider can be asked whether a key works.
        self.env = {"PATH": f"{tools}:/usr/bin:/bin", "HOME": str(home), "CLAUDECODE": "1", "HTTPS_PROXY": "http://127.0.0.1:9"}
        self.address = f"127.0.0.1:{free_port()}"
        self.addCleanup(self.run_it, "stop")

    def run_it(self, *words, **env):
        return subprocess.run([RELAYORB, *words], env={**self.env, **env}, cwd=self.home, stdin=subprocess.DEVNULL,
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=60)

    def start(self, **env):
        started = self.run_it("start", "--background", "--listen", self.address, "--no-price-updates", "--no-key-check", **env)
        self.assertEqual(started.returncode, 0, started.stdout)
        self.assertNotIn("rk-", started.stdout)
        return started.stdout

    def link(self, **env):
        said = self.run_it("dashboard", "--no-open", **env).stdout
        return re.search(r"http://\S+#link=\S+", said)[0]

    def test_a_key_that_is_set_later_is_found(self):
        self.assertIn("no models yet", self.start())
        self.run_it("stop")
        self.assertNotIn("no models yet", self.start(ANTHROPIC_API_KEY="sk-ant-for-tests"))
        routes = json.loads((self.home / ".relayorb/relayorb.json").read_text())["routes"]
        self.assertEqual(list(routes), ["claude-*"])

    def test_a_config_of_ones_own_stays_as_it_is(self):
        folder = self.home / ".relayorb"
        folder.mkdir()
        config = folder / "relayorb.json"
        server = {"admin_key_env": "RELAYORB_ADMIN_KEY", "mcp_servers": {"notes": {"url": "http://127.0.0.1:9/mcp"}}}
        pattern = {"admin_key_env": "RELAYORB_ADMIN_KEY", "routes": {"nebius/*": {"provider": "nebius", "model": "*"}}}
        for own in (server, pattern):
            config.write_text(json.dumps(own))
            self.start(ANTHROPIC_API_KEY="sk-ant-for-tests", NEBIUS_API_KEY="for-tests")
            self.run_it("stop")
            self.assertEqual(json.loads(config.read_text()), own)

    def test_the_browser_gets_the_link_and_the_output_does_not(self):
        self.start()
        opener = self.home / "bin/xdg-open"
        opener.write_text("""#!/usr/bin/env python3
import json, os, re, sys, urllib.request
page = open(sys.argv[1]).read()
base, link = re.search(r"url=(http://[^/]+)/admin#link=([\\w-]+)", page).groups()
assert os.stat(sys.argv[1]).st_mode & 0o777 == 0o600
urllib.request.urlopen(base + "/admin/api/session", json.dumps({"link": link}).encode())
""")
        opener.chmod(0o755)
        opened = self.run_it("dashboard", DISPLAY=":0").stdout
        self.assertIn("open in your browser", opened)
        self.assertNotIn("#link=", opened)
        self.assertEqual(list(self.home.glob("*.html")), [])
        opener.write_text("#!/bin/sh\nexit 1\n")
        self.assertIn("#link=", self.run_it("dashboard", DISPLAY=":0").stdout)

    def test_a_script_without_a_model_leaves_nothing_behind(self):
        self.run_it("start", "--help")
        said = self.run_it("claude", "-p", "hello")
        self.assertNotEqual(said.returncode, 0)
        self.assertIn("needs a chat model", said.stdout)
        self.assertNotIn("#link=", said.stdout)
        self.assertIn("No gateway is running", self.run_it("stop").stdout)

    def test_from_no_key_to_a_running_tool(self):
        self.assertIn("relayorb dashboard", self.start())
        self.run_it("stop")
        config = self.home / ".relayorb/relayorb.json"
        config.write_text(json.dumps({**json.loads(config.read_text()), "listen": self.address}))
        # The key is set where the gateway runs, so that nothing is asked of the provider here.
        link = self.link(ANTHROPIC_API_KEY="sk-ant-for-tests")
        # `relayorb claude` waits for a provider, and then starts by itself.
        ours, its = pty.openpty()
        self.addCleanup(os.close, ours)
        waiting = subprocess.Popen([RELAYORB, "claude", "hello"], env=self.env, cwd=self.home, stdin=its, stdout=its, stderr=its)
        os.close(its)
        self.addCleanup(waiting.wait)
        self.addCleanup(waiting.kill)

        with sync_playwright() as playwright:
            browser = playwright.chromium.launch()
            page = browser.new_page()
            page.set_default_timeout(10000)
            page.goto(link)
            expect(page.get_by_role("heading", name="Connect a provider to start")).to_be_visible()
            self.assertEqual([rule["id"] for rule in Axe().run(page).response["violations"]], [])
            # The start of a key says whose it is.
            page.get_by_label("API key").fill("sk-or-something")
            expect(page.get_by_label("Provider", exact=True)).to_have_value("openrouter")
            page.get_by_label("API key").fill("")
            page.get_by_label("Provider", exact=True).select_option("anthropic")
            self.assertIsNone(waiting.poll())
            page.get_by_role("button", name="Connect", exact=True).click()
            expect(page.get_by_text("relayorb claude --daily-usd 10")).to_be_visible()
            page.get_by_role("link", name="Models").click()
            expect(page.get_by_text("claude-*")).to_be_visible()
            page.reload()
            expect(page.get_by_text("Signed in as admin")).to_be_visible()
            page.get_by_role("button", name="Sign out").click()
            expect(page.get_by_label("Admin key")).to_be_visible()
            page.goto(link)
            page.reload()
            expect(page.get_by_label("Admin key")).to_be_visible()
            browser.close()

        said = b""
        while b"claude runs with" not in said:
            self.assertTrue(select.select([ours], [], [], 20)[0], said)
            said += os.read(ours, 4096)
        self.assertIn(b"hello", said)


if __name__ == "__main__":
    unittest.main(verbosity=2)
