#!/usr/bin/env python3
"""Builds RelayOrb's model price list from the providers' own pages.

  prices.py update [--summary FILE]   rewrite the committed list where a source changed
  prices.py stamp OUT                 write the committed list to OUT, dating the entries that
                                      still match their source today. OUT ends in v1.json and gets
                                      what gateways before 0.7 can read. All of it goes to v2.json
                                      in the same folder.

Neither command publishes a price that isn't in the committed list. Uses only the standard library.
"""

import argparse
import collections
import copy
import datetime
import html
import http.client
import json
import pathlib
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from decimal import Decimal

LIST = pathlib.Path(__file__).parent.parent / "crates/relayorb/src/gateway/prices.json"
FORMAT = 2

OPENAI = "https://developers.openai.com/api/docs/"
ANTHROPIC = "https://platform.claude.com/docs/en/"
AZURE = "https://prices.azure.com/api/retail/prices"
AWS = "https://pricing.us-east-1.amazonaws.com"
GEMINI_PRICES = "https://cloud.google.com/vertex-ai/generative-ai/pricing"
CLAUDE_ON_GOOGLE = "https://cloud.google.com/model-garden/partner-models/pricing"
GEMINI_MODELS = "https://docs.cloud.google.com/gemini/platform/models/gemini/"
GROQ = "https://console.groq.com/docs/"
OPENROUTER = "https://openrouter.ai/api/v1/models"
COHERE = "https://cohere.com/pricing"
COHERE_MODELS = "https://docs.cohere.com/docs/rerank.md"

# Where a person can check each provider's prices.
SOURCES = {
    "openai": OPENAI + "pricing",
    "anthropic": ANTHROPIC + "about-claude/pricing",
    "azure": "https://azure.microsoft.com/en-us/pricing/details/azure-openai/",
    "bedrock": "https://aws.amazon.com/bedrock/pricing/",
    "vertex": GEMINI_PRICES,
    "groq": GROQ + "models",
    "openrouter": "https://openrouter.ai/models",
    "cohere": COHERE,
}
PUBLISHED = "https://relayorb.com/prices/v2.json"
WEB_SEARCH = "web_search_micros_per_call"
MONTHS = "January February March April May June July August September October November December".split()


class Changed(Exception):
    """A source no longer looks the way this script expects."""


def need(condition, message):
    if not condition:
        raise Changed(message)


# The workflows that run this stop after 20 minutes.
TIME_LIMIT = 600
_started = time.monotonic()
_pages = {}
_down = {}


def fetch(url):
    """The page's text. A site that keeps failing is given up on, for its other pages too."""
    host = urllib.parse.urlsplit(url).netloc
    for attempt in range(6):
        if url in _pages:
            return _pages[url]
        if host in _down:
            raise ConnectionError(f"{host} is unavailable: {_down[host]}")
        left = TIME_LIMIT - (time.monotonic() - _started)
        need(left > 0, "out of time")
        try:
            request = urllib.request.Request(url, headers={"User-Agent": "relayorb-prices"})
            with urllib.request.urlopen(request, timeout=min(45, left)) as reply:
                _pages[url] = reply.read().decode()
            continue
        except urllib.error.HTTPError as error:
            if error.code not in (429, 500, 502, 503, 504):
                raise
            failure = error
            after = error.headers.get("Retry-After") or ""  # Seconds, or a date.
            wait = min(60, int(after) if after.isdecimal() else 5 * 2**attempt)
        except (OSError, http.client.HTTPException) as error:  # Timeouts and lost connections.
            failure = error
            wait = 5 * 2**attempt
        # Rate limits pass, so they get more tries than a site that is down.
        tries = 6 if getattr(failure, "code", 0) == 429 else 3
        if attempt + 1 >= tries or wait > left:
            _down[host] = failure
            raise failure
        time.sleep(wait)
    return _pages[url]


def fetch_optional(url):
    try:
        return fetch(url)
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return ""
        raise


def fetch_all(urls, optional=False):
    with ThreadPoolExecutor(8) as pool:
        return list(pool.map(fetch_optional if optional else fetch, urls))


def number(text):
    return int(text.replace(",", ""))


def micros(text):
    """Dollars per million tokens as micros per million. None for a blank or a dash."""
    found = re.search(r"\$\s*([0-9][0-9,]*(?:\.[0-9]+)?)", text or "")
    if not found:
        return None
    value = Decimal(found[1].replace(",", "")) * 1_000_000
    need(value == value.to_integral_value(), f"{text} is finer than a micro")
    return int(value)


RATES = ["input", "output", "cache_read", "cache_write", "cache_write_1h"]
# Older Claude models have no listed one-hour write price. The gateway then charges twice the
# input price, the multiple Anthropic publishes.
CLAUDE_RATES = set(RATES[:4])


def prices(rates, long=None, above=None, web_search=None):
    """`rates` and `long` map names in RATES to micros per million tokens."""

    def table(values):
        return {
            f"{name}_micros_per_million": values[name]
            for name in RATES
            if values.get(name) is not None
        }

    need(rates.get("input") is not None and rates.get("output") is not None, "a price is missing")
    result = table(rates)
    if web_search is not None:
        result[WEB_SEARCH] = web_search
    if long and any(long.get(name) != rates.get(name) for name in RATES):
        need(long.get("input") is not None and long.get("output") is not None, "a long price is missing")
        result["long_context"] = {"above_input_tokens": above, **table(long)}
    return result


def model(context, output, price_table, changes=None):
    entry = {
        "context_tokens": context,
        "max_output_tokens": min(output, context),
        "prices": price_table,
    }
    if changes:
        entry["changes"] = changes
    return entry


def markdown_rows(text):
    for line in text.splitlines():
        if line.startswith("|"):
            yield [cell.strip() for cell in re.split(r"(?<!\\)\|", line.strip().strip("|"))]


def html_tables(text):
    text = re.sub(r"<(script|style).*?</\1>", "", text, flags=re.S)

    def clean(cell):
        return re.sub(r"\s+", " ", html.unescape(re.sub(r"<[^>]+>", " ", cell))).strip()

    for table in re.findall(r"<table.*?</table>", text, flags=re.S):
        yield [
            [clean(cell) for cell in re.findall(r"<t[hd][^>]*>(.*?)</t[hd]>", row, flags=re.S)]
            for row in re.findall(r"<tr.*?</tr>", table, flags=re.S)
        ]


# OpenAI


def openai_limits(name):
    """(context, output, whether OpenAI calls it a latest model), or None without a page."""
    page = fetch_optional(f"{OPENAI}models/{name}.md")
    context = re.search(r"^- ([0-9,]+) context window", page, re.M)
    output = re.search(r"^- ([0-9,]+) max output tokens", page, re.M)
    if not context or not output:
        return None
    return number(context[1]), number(output[1]), bool(re.search(r"^\*\*Latest\*\*", page, re.M))


def openai_rates(table):
    """{model: (prices, long-context prices or None)}"""
    rates = {}
    order = ["input", "output", "cache_read", "cache_write", "cache_write_1h"]
    for cells in markdown_rows(table):
        name = cells[0].split(" (")[0]
        values = [micros(cell) for cell in cells[1:]]
        if not name.startswith(("gpt-", "o")) or values[0] is None:
            continue
        need(len(values) in (3, 10), "OpenAI's table has new columns")
        long = dict(zip(order, values[5:])) if len(values) == 10 else None
        rates[name] = (dict(zip(order, values[:5])), long)
    return rates


def media_model(media, text=None, output=None, limits=None, batch=None):
    """An entry for a model that is priced by more than text tokens. All values are micros."""
    table = {}
    if text is not None:
        table["input_micros_per_million"] = text
    if output is not None:
        table["output_micros_per_million"] = output
    if media:
        table["media"] = media
    if batch:
        table["batch"] = batch
    entry = {"prices": table}
    if limits:
        entry = {"context_tokens": limits[0], "max_output_tokens": limits[1], **entry}
    return entry


def openai_images(page):
    """The GPT Image models whose guide lists the output tokens of each quality."""
    section = re.search(r"^Images$(.*?)<a id=\"audio\">", page, re.M | re.S)
    need(section, "OpenAI's image prices moved")
    standard, _, batch = section[1].partition("\nBatch\n")
    sizes = collections.defaultdict(dict)
    for cells in markdown_rows(fetch(OPENAI + "guides/image-generation.md")):
        tokens = len(cells) == 4 and re.match(r"([0-9,]+) tokens", cells[2])
        if tokens and cells[0].startswith("GPT-Image-"):
            sizes[cells[0].lower()][cells[1]] = number(tokens[1])

    def tables(text):
        rates = collections.defaultdict(dict)
        for cells in markdown_rows(text):
            if cells[0].startswith("gpt-image-"):
                rates[cells[0]][cells[1]] = (micros(cells[2]), micros(cells[3]))
        for name, rate in rates.items():
            tokens = sizes.get(re.sub("-(sunburst|flare)$", "", name))
            if tokens and rate.keys() == {"Image", "Text"}:
                yield name, rate["Text"][0], {
                    "image_input_micros_per_million": rate["Image"][0],
                    "image_output_micros_per_million": rate["Image"][1],
                    "image_output_tokens": tokens,
                }

    half = {name: media_model(media, text)["prices"] for name, text, media in tables(batch)}
    models = {name: media_model(media, text, batch=half.get(name)) for name, text, media in tables(standard)}
    need(models, "OpenAI lists no image models")
    return models


def openai_audio(page):
    """Transcription and speech."""
    section = re.search(r"^Speech and transcription$(.*?)<a id=\"audio-perception\">", page, re.M | re.S)
    need(section, "OpenAI's audio prices moved")
    models = {}
    speech = collections.defaultdict(dict)
    for cells in markdown_rows(section[1]):
        if len(cells) == 6 and cells[1].startswith("Transcription"):
            name = {"Whisper": "whisper-1"}.get(cells[0], cells[0])
            audio, text, output = map(micros, cells[2:5])
            minute = re.fullmatch(r"(\$[0-9.]+) / minute", cells[5])
            if audio is not None:
                limits = openai_limits(name)
                need(limits, f"no limits for {name}")
                models[name] = media_model({"audio_input_micros_per_million": audio}, text, output, limits)
            elif minute:
                models[name] = media_model({"audio_micros_per_hour": micros(minute[1]) * 60})
        elif len(cells) == 5 and "tts" in cells[0]:
            speech[cells[0]][cells[1]] = cells[2:4]
    for name, rates in speech.items():
        text = rates["Text"][0]
        if text.endswith("/ 1M characters"):
            models[name] = media_model({"characters_micros_per_million": micros(text)})
        else:
            models[name] = media_model({"audio_output_micros_per_million": micros(rates["Audio"][1])}, micros(text))
    need(len(models) >= 5, "OpenAI lists too few audio models")
    return models


def openai():
    page = fetch(OPENAI + "pricing.md")
    need("up to 272,000 input tokens" in page, "OpenAI's long-context threshold moved")
    standard = re.search(r"### Standard pricing data(.*?)### Fast pricing data", page, re.S)
    need(standard, "OpenAI's standard table moved")
    search = re.search(r"\| Web search \(incl[^|]*\| \$([0-9.]+) / 1k calls", page)
    need(search, "OpenAI's web search fee moved")
    fee = int(Decimal(search[1]) * 1000)
    batch = re.search(r"#### Batch\n(.*?)#### Flex", page, re.S)
    need(batch, "OpenAI's batch table moved")
    in_batch = openai_rates(batch[1])
    rows = {}
    for name, (short, long) in openai_rates(standard[1]).items():
        rows[name] = prices(short, long, 272_000, fee)
        if name in in_batch:
            half, half_long = in_batch[name]
            # Some rows leave out the long prices of a batch. The usual ones are the most it can be.
            if long and half_long["input"] is None:
                half_long = long
            rows[name]["batch"] = prices(half, half_long, 272_000, fee)
    need(len(rows) >= 10, "OpenAI lists too few models")
    limits = dict(zip(rows, ThreadPoolExecutor(8).map(openai_limits, rows)))
    models = {name: model(*limits[name][:2], rows[name]) for name in rows if limits[name]}
    latest = [name for name in models if limits[name][2]]
    need(latest, "OpenAI's model pages no longer mark the latest models")
    return {**models, **openai_images(page), **openai_audio(page)}, latest


# Anthropic


def slug(name):
    return re.sub(r"[ .]", "-", name.strip().lower())


def claude_limits():
    page = fetch(ANTHROPIC + "about-claude/models/overview.md")
    limits = {}
    size = {"K": 1_000, "M": 1_000_000}
    for cells in markdown_rows(page):
        found = re.match(r"\[?(Claude [A-Z][a-z]+ [0-9.]+)", cells[0])
        sizes = [re.fullmatch(r"([0-9]+)([KM]) tokens", cell) for cell in cells[1:3]]
        if found and all(sizes):
            limits[found[1]] = [int(size_[1]) * size[size_[2]] for size_ in sizes]
    need(len(limits) >= 5, "Anthropic's model table moved")
    header = re.search(r"^\| Feature \|(.*)\|$", page, re.M)
    need(header, "Anthropic's lineup moved")
    return limits, [slug(name) for name in header[1].split("|")]


def claude_ids(page, pattern):
    """Maps a model name to its ID in a platform's own table."""
    ids = {}
    for cells in markdown_rows(fetch(ANTHROPIC + page)):
        name = re.match(r"(Claude [A-Z][a-z]+ [0-9.]+)", cells[0])
        found = len(cells) > 1 and re.search(pattern, cells[1])
        if name and found:
            ids[name[1]] = found[1]
    need(len(ids) >= 5, f"the model IDs moved in {page}")
    return ids


GOOGLE_IDS = ("build-with-claude/claude-models-on-google-cloud/google-managed.md", r"`(claude-[a-z0-9@-]+)`")
BEDROCK_IDS = ("build-with-claude/claude-on-amazon-bedrock-legacy.md", r"`(anthropic\.claude-[a-z0-9.:-]+)`")


def anthropic_tables():
    page = fetch(ANTHROPIC + "about-claude/pricing.md")
    order = ["input", "cache_write", "cache_write_1h", "cache_read", "output"]
    short, long = {}, {}
    for cells in markdown_rows(page):
        name = re.match(r"(Claude [A-Z][a-z]+ [0-9.]+)", cells[0])
        if not name or len(cells) != 6:
            continue
        rates = dict(zip(order, map(micros, cells[1:])))
        over = re.search(r"prompts over ([0-9,]+) tokens", cells[0])
        if over:
            long[name[1]] = (number(over[1]), rates)
        else:
            short[name[1]] = (rates, "retired" in cells[0])
    need(len(short) >= 5, "Anthropic's price table moved")
    fee = re.search(r"web search costs \*\*\$([0-9.]+) USD per 1,000 searches\*\*", page)
    need(fee, "Anthropic's web search fee moved")
    return short, long, int(Decimal(fee[1]) * 1000)


def halved(table):
    """The prices of a batch, which are half of all token prices."""
    return {
        name: halved(value) if name == "long_context"
        else (value + 1) // 2 if name.endswith("_per_million")
        else value
        for name, value in table.items()
    }


def check_claude_batches(tables):
    """Fails unless the batch prices on Anthropic's page are half of `tables`."""
    page = fetch(ANTHROPIC + "about-claude/pricing.md")
    section = re.search(r"^### Batch processing$(.*?)^### ", page, re.M | re.S)
    need(section, "Anthropic's batch table moved")
    seen = 0
    for cells in markdown_rows(section[1]):
        name = re.match(r"(Claude [A-Z][a-z]+ [0-9.]+)", cells[0])
        if len(cells) != 3 or not name or name[1] not in tables or not cells[1].startswith("$"):
            continue
        table = tables[name[1]]["batch"]
        table = table["long_context"] if "prompts over" in cells[0] else table
        listed = [table["input_micros_per_million"], table["output_micros_per_million"]]
        need(listed == [micros(cell) for cell in cells[1:]], f"the batch price of {name[1]} isn't half")
        seen += 1
    need(seen >= len(tables), "Anthropic's batch table moved")


def anthropic():
    short, long, fee = anthropic_tables()
    limits, lineup = claude_limits()
    dated = claude_ids(*GOOGLE_IDS)
    models, tables = {}, {}
    for name, (rates, retired) in short.items():
        if retired:
            continue
        need(name in limits, f"no limits for {name}")
        above, high = long.get(name, (None, None))
        table = prices(rates, high, above, fee)
        table["batch"] = halved(table)
        tables[name] = table
        entry = model(*limits[name], table)
        for name_id in {slug(name), dated.get(name, slug(name)).replace("@", "-")}:
            models[name_id] = entry
    check_claude_batches(tables)
    lineup = [name for name in lineup if name in models]
    need(lineup, "Anthropic's lineup has no prices")
    return models, lineup


# Azure OpenAI

AZURE_NAME = re.compile(
    r"^(?:gpt ?)?(?P<version>4o|4\.1|5(?:\.?\d)?|6(?:\.?\d)?)"
    r"(?P<kind>(?: ?(?:astra|sol|terra|luna|mini|nano|pro|codex|max))*)"
    r"(?: 0806| 0718)? (?:(?P<length>long|lo|short|sh)co )?"
    r"(?P<rate>cd ?wr ?12(?:hr?)?|cd wr|cd inp|cchd inpt|cached inp|inpt?|opt|outpt?)"
    r"(?: std)? (?P<area>gl|glbl|dz|dzone|data zone)(?: 1m)? tokens$"
)


def azure_meters(region):
    """The meters of each price: {(name, area, length): {rate: [(first day, last day, micros)]}}."""
    meters = collections.defaultdict(lambda: collections.defaultdict(list))
    query = f"serviceName eq 'Foundry Models' and armRegionName eq '{region}' and contains(productName,'Azure OpenAI')"
    url = AZURE + "?" + urllib.parse.urlencode({"$filter": query})
    while url:
        page = json.loads(fetch(url))
        url = page["NextPageLink"]
        for item in page["Items"]:
            found = AZURE_NAME.match(item["meterName"].lower().replace("-", " "))
            if not found or item["type"] != "Consumption" or item["currencyCode"] != "USD":
                continue
            unit = {"1K": 1_000, "1M": 1_000_000}.get(item["unitOfMeasure"])
            need(unit, f"Azure has a new unit for {item['meterName']}")
            value = round(Decimal(str(item["retailPrice"])) * 1_000_000 * 1_000_000 / unit)
            version = found["version"]
            if re.fullmatch(r"[56]\d", version):
                version = f"{version[0]}.{version[1]}"
            kind = "-".join(re.findall(r"[a-z]+", found["kind"]))
            name = f"gpt-{version}" + (f"-{kind}" if kind else "")
            text = found["rate"].replace(" ", "")
            rate = (
                "cache_write_1h" if "wr12" in text
                else "cache_write" if "wr" in text
                else "cache_read" if text.startswith("c")
                else "input" if text.startswith("i")
                else "output"
            )
            length = "long" if (found["length"] or "").startswith("lo") else "short"
            area = "global" if found["area"].startswith("gl") else "zone"
            first, last = item["effectiveStartDate"][:10], (item.get("effectiveEndDate") or "9999-12-31")[:10]
            meters[(name, area, length)][rate].append((first, last, value))
    return meters


def azure_timeline(meters, name, area, official, today):
    """[(first day, prices)] from today on. When a price ends and Azure lists no other, OpenAI's own
    price follows, which Azure charges for every model without a promotion."""
    slots = {(at, length): meters.get((name, at, length), {}) for at in ("global", area) for length in ("short", "long")}
    ends = [meter for slot in slots.values() for all_of in slot.values() for meter in all_of]
    after = lambda last: (datetime.date.fromisoformat(last) + datetime.timedelta(days=1)).isoformat()
    days = {today} | {first for first, _, _ in ends} | {after(last) for _, last, _ in ends if last < "9999"}

    def rate(at, length, name_of, first):
        # Two meters for one rate happen while a price changes over. The higher one counts.
        return max((value for start, end, value in slots[(at, length)].get(name_of, []) if start <= first <= end), default=None)

    timeline = []
    for first in sorted(day for day in days if day >= today):
        tables = []
        for length in ("short", "long"):
            table = {}
            for name_of in slots[(area, length)]:
                value, before = rate(area, length, name_of, first), rate(area, length, name_of, today)
                if value is None and before is not None:
                    need(name in official, f"Azure's price for {name} ends, and OpenAI has none")
                    own = official[name]["prices"]
                    own = (own.get("long_context") or own) if length == "long" else own
                    listed = own.get(f"{name_of}_micros_per_million", 0)
                    # Data zones cost more than the global price by a fixed share.
                    share = Decimal(before) / (rate("global", length, name_of, today) or before)
                    value = max(before, round(listed * share))
                if value is not None:
                    table[name_of] = value
            tables.append(table)
        short, long = tables
        if not {"input", "output"} <= short.keys() or (long and not {"input", "output"} <= long.keys()):
            continue
        table = prices(short, long, 272_000)
        if not timeline or timeline[-1][1] != table:
            timeline.append((first, table))
    return timeline


def azure(today):
    # A data zone costs more in the EU than in the US. Global prices are the same everywhere.
    united_states, europe = azure_meters("eastus2"), azure_meters("swedencentral")
    official, _ = openai()
    names = sorted({name for name, _, _ in united_states})
    need(len(names) >= 5, "Azure's meter names changed")
    limits = dict(zip(names, ThreadPoolExecutor(8).map(openai_limits, names)))
    models = {}
    for name in names:
        if not limits[name]:
            continue
        for suffix, meters, area in [
            ("", united_states, "global"),
            (":data-zone-us", united_states, "zone"),
            (":data-zone-eu", europe, "zone"),
        ]:
            timeline = azure_timeline(meters, name, area, official, today)
            if timeline and timeline[0][0] == today:
                changes = [{"from": first, "prices": table} for first, table in timeline[1:]]
                models[name + suffix] = model(*limits[name][:2], timeline[0][1], changes)
    return models, []


# Amazon Bedrock

BEDROCK_USAGE = [
    re.compile(
        r"_(?P<rate>input|output|cache_read|cache_write)_tokens(?P<hour>_1h)?(?P<long>_long_ctx)?"
        r"(?P<area>_global)?_standard-Units$"
    ),
    re.compile(
        r"_(?P<rate>Input|Output|CacheReadInput|CacheWriteInput|CacheWrite1hInput)TokenCount"
        r"(?P<area>_Global)?-Units$"
    ),
]


def bedrock():
    offers = json.loads(fetch(AWS + "/offers/v1.0/aws/index.json"))["offers"]
    regions = json.loads(fetch(AWS + offers["AmazonBedrockFoundationModels"]["currentRegionIndexUrl"]))
    # Prices are the same in every commercial region. GovCloud costs more and isn't listed.
    offer = json.loads(fetch(AWS + regions["regions"]["us-east-1"]["currentVersionUrl"]))
    ids, (limits, _) = claude_ids(*BEDROCK_IDS), claude_limits()
    _, long_tables, _ = anthropic_tables()
    rates = collections.defaultdict(dict)
    for product in offer["products"].values():
        attributes = product["attributes"]
        name = attributes.get("model", "")
        found = next(filter(None, (p.search(attributes["usagetype"]) for p in BEDROCK_USAGE)), None)
        if name not in ids or not found:
            continue
        parts = found.groupdict()
        rate = {
            "Input": "input", "Output": "output", "CacheReadInput": "cache_read",
            "CacheWriteInput": "cache_write", "CacheWrite1hInput": "cache_write_1h",
        }.get(parts["rate"], parts["rate"] + (parts.get("hour") or ""))
        [term] = offer["terms"]["OnDemand"][product["sku"]].values()
        [price] = term["priceDimensions"].values()
        need(price["unit"] == "1M tokens", f"Bedrock has a new unit for {name}")
        value = int(Decimal(price["pricePerUnit"]["USD"]) * 1_000_000)
        rates[(name, bool(parts["area"]), bool(parts.get("long")))][rate] = value
    models = {}
    for name, name_id in ids.items():
        for everywhere, suffix in [(True, ""), (False, ":regional")]:
            short, long = rates.get((name, everywhere, False)), rates.get((name, everywhere, True))
            if not short or name not in limits:
                continue
            need(CLAUDE_RATES <= set(short), f"Bedrock's prices for {name} are incomplete")
            above = long_tables[name][0] if long else None
            models[name_id + suffix] = model(*limits[name], prices(short, long, above))
    need(len(models) >= 10, "Bedrock's price file changed")
    return models, []


# Google Cloud


def day(text):
    month, date, year = re.fullmatch(r"([A-Z][a-z]+) (\d+), (\d{4})", text).groups()
    return f"{year}-{MONTHS.index(month) + 1:02}-{int(date):02}"


def filled(table):
    """Rows with a blank cell filled from the row above, as the page's merged cells read."""
    last = ["", ""]
    for row in table[1:]:
        if len(row) == len(table[0]):
            last = [row[0] or last[0], row[1] if row[0] or row[1] else last[1]]
            yield last + row[2:]


def gemini_rows():
    """Yields (name, first day or None, last day or None, area, rate, short, long, cached, long cached)."""
    tables = list(html_tables(fetch(GEMINI_PRICES)))
    kinds = {
        "Price (/1M tokens)": "new",
        "Price (/1M tokens) <= 200K input tokens": "mid",
        "Token Price <= 200K tokens": "old",
    }
    seen = set()
    for table in tables:
        header = table[0] if table else []
        price_column = next((i for i, cell in enumerate(header) if cell in kinds), None)
        kind = kinds.get(header[price_column]) if price_column else None
        # The faster and batch tiers repeat the first table's header, below it.
        if not kind or kind in seen or (kind == "new" and "Cache write" not in header[-1]):
            continue
        seen.add(kind)
        for row in filled(table):
            title, what = row[0], row[1].lower()
            area = row[2].strip(" *").lower() if price_column == 3 else "any"
            if "text" not in what or not what.startswith(("input", "text output")):
                continue
            since = re.search(r"starting ([A-Z][a-z]+ \d+, \d{4})", title, re.I)
            until = re.search(r"through ([A-Z][a-z]+ \d+, \d{4})", title, re.I)
            values = row[price_column:]
            if kind == "new":
                values = [values[0], values[0], values[1], values[1], values[2]]
            else:
                values = values[:4] + [""]
            bare = re.sub(r"\(starting[^)]*\)|\*? *(?:starting|through) [A-Z][a-z]+ \d+, \d{4}", "", title, flags=re.I)
            for name in bare.split(","):
                name = name.strip(" *")
                if name:
                    yield (name, since and day(since[1]), until and day(until[1]), area,
                           "output" if "output" in what else "input", values)
    need(seen == set(kinds.values()), "Google's price tables moved")


def gemini_page(name):
    """(ID, context, output) from the model's page."""
    page = fetch_optional(GEMINI_MODELS + slug(re.sub(r"^Gemini | Preview$", "", name)))
    text = re.sub(r"<(script|style).*?</\1>", "", page, flags=re.S)
    text = re.sub(r"\s*\|[|\s]*", "|", html.unescape(re.sub(r"<[^>]+>", "|", text)))
    found = re.search(r"\|Model ID\|(gemini-[a-z0-9.-]+)\|", text)
    context = re.search(r"\|(?:Context window|Maximum input tokens)\|([0-9,]+)", text)
    output = re.search(r"\|Maximum output tokens\|([0-9,]+)", text)
    if not (found and context and output):
        return None
    # Longer answers of newer models take several requests in Google's own API. One chat response
    # ends at this limit.
    response = re.search(r"segment generates up to ([0-9,]+) output tokens", text.replace("|", " "))
    most = number(response[1]) if response else 65_536
    return found[1], number(context[1]), min(number(output[1]), most)


def gemini_timeline(starts, write_day, today):
    """[(first day, prices)] in order, from the tables that start on each day. Google charges for
    cache writes from `write_day` on."""
    starts = {since: table for since, table in starts.items() if {"input", "output"} <= table.keys()}
    days = set(starts)
    later = write_day if write_day and write_day > today else None
    if starts and later and any(table.get("cache_write", (None,))[0] for table in starts.values()):
        days.add(later)
    timeline = []
    for first in sorted(days):
        since = max((since for since in starts if since <= first), default=None)
        if since is None:
            continue
        pair = [{rate: both[i] for rate, both in starts[since].items()} for i in (0, 1)]
        if later and first < later:
            pair = [{**rates, "cache_write": None} for rates in pair]
        table = prices(*pair, 200_000)
        if not timeline or timeline[-1][1] != table:
            timeline.append((first, table))
    return timeline


def gemini(today):
    page = fetch(GEMINI_PRICES)
    write_day = re.search(r"Pricing for cache write effective ([A-Z][a-z]+ \d+, \d{4})", page)
    periods = collections.defaultdict(lambda: collections.defaultdict(dict))
    for name, since, until, area, rate, values in gemini_rows():
        if re.search("Live|Image|Computer|Cyber Permissive|Banana|TTS", name):
            continue
        short, long, cached, long_cached, write = map(micros, values)
        if short is None or (until and until < today):
            continue
        table = periods[(name, area)][since or ""]
        table[rate] = (short, short if long is None else long)
        if rate == "input":
            table["cache_read"] = (cached, cached if long_cached is None else long_cached)
            table["cache_write"] = (write, write)
    names = sorted({name for name, _ in periods})
    pages = dict(zip(names, ThreadPoolExecutor(8).map(gemini_page, names)))
    models = {}
    for (name, area), starts in periods.items():
        if not pages[name]:
            continue
        name_id, context, output = pages[name]
        timeline = gemini_timeline(starts, write_day and day(write_day[1]), today)
        if not timeline:
            continue
        now = [table for since, table in timeline if since <= today]
        if not now:
            continue  # Announced, with no price yet.
        changes = [{"from": since, "prices": table} for since, table in timeline if since > today]
        entry = model(context, output, now[-1], changes)
        if area in ("global", "any"):
            models[name_id] = entry
        if area in ("non-global", "any"):
            models[name_id + ":regional"] = entry
    need(len(models) >= 10, "Google lists too few Gemini models")
    return models


def claude_on_google():
    ids, (limits, _) = claude_ids(*GOOGLE_IDS), claude_limits()
    names = {
        "input": "input", "output": "output", "5m cache write": "cache_write",
        "1h cache write": "cache_write_1h", "cache hit": "cache_read",
    }
    # The first table is the global endpoint. Every other table is a region or multi-region, and
    # those all cost the same.
    seen = {"": collections.defaultdict(collections.Counter), ":regional": collections.defaultdict(collections.Counter)}
    suffix = ""
    for table in html_tables(fetch(CLAUDE_ON_GOOGLE)):
        if not any("Claude" in row[0] for row in table if row):
            continue
        for row in filled(table):
            rate = names.get(row[1].lower())
            name = "Claude " + re.sub(r"\(.*?\)|Claude", "", row[0]).strip()
            low, high, *haiku = [micros(cell) for cell in row[2:]]
            above = 200_000
            if low is None and haiku:
                (low, high), above = haiku, 100_000
            if rate and low is not None and name in ids and name in limits:
                seen[suffix][name][(rate, low, low if high is None else high, above)] += 1
        suffix = ":regional"
    found = {}
    for suffix, models in seen.items():
        for name, cells in models.items():
            short, long = {}, {}
            # The page mislabels a few rows and leaves some out, so take the value that most of
            # its tables agree on, or the higher one on a tie.
            for (rate, low, high, above), _ in sorted(cells.items(), key=lambda cell: (cell[1], cell[0])):
                short[rate], long[rate] = low, high
            need(CLAUDE_RATES <= set(short), f"Google's prices for {name} are incomplete")
            found[ids[name] + suffix] = model(*limits[name], prices(short, long, above))
    need(len(found) >= 10, "Google's Claude price tables moved")
    return found


def vertex(today):
    return {**gemini(today), **claude_on_google()}, []


# Groq


def groq():
    names, in_batch = {}, groq_batches()
    for cells in markdown_rows(fetch(GROQ + "models.md")):
        found = re.search(r"\]\(/docs/model/([^)]+)\)", cells[0])
        if found and len(cells) == 7:
            rates = re.fullmatch(r"(\$[0-9.]+) input(\$[0-9.]+) output", cells[2])
            if rates:
                names[found[1]] = (rates, number(cells[4]), number(cells[5]))
    need(names, "Groq's model table moved")
    models = {}
    for name, page in zip(names, fetch_all([f"{GROQ}model/{name}.md" for name in names])):
        rates, context, output = names[name]
        cached = re.search(r"^Cached Input\s+(\$[0-9.]+)", page, re.M)
        table = prices({
            "input": micros(rates[1]), "output": micros(rates[2]),
            "cache_read": cached and micros(cached[1]),
        })
        if name in in_batch:
            # Cached tokens cost as much as others in a batch.
            table["batch"] = halved(prices({"input": micros(rates[1]), "output": micros(rates[2])}))
        models[name] = model(context, output, table)
    return {**models, **groq_audio()}, []


def groq_batches():
    """The models that Groq runs in batches, at half the price."""
    page = fetch(GROQ + "batch.md")
    need("Pricing is at a 50% cost discount" in page, "Groq's batch discount changed")
    names = {cells[0] for cells in markdown_rows(page) if len(cells) == 2 and "/docs/model/" in cells[1]}
    need(names, "Groq's batch models moved")
    return names


def groq_audio():
    billed = re.search(r"^Minimum Billed Length\s+([0-9]+) seconds", fetch(GROQ + "speech-to-text.md"), re.M)
    need(billed, "Groq's shortest billed audio moved")
    models = {}
    for cells in markdown_rows(fetch(GROQ + "models.md")):
        found = re.search(r"\]\(/docs/model/([^)]+)\)", cells[0])
        price = found and re.fullmatch(r"(\$[0-9.]+) per (hour|1M characters)", cells[2])
        if not price:
            continue
        if price[2] == "hour":
            media = {"audio_micros_per_hour": micros(price[1]), "minimum_audio_seconds": int(billed[1])}
        else:
            media = {"characters_micros_per_million": micros(price[1])}
        models[found[1]] = media_model(media)
    need(len(models) >= 2, "Groq lists too few audio models")
    return models


# Cohere


def cohere():
    """Rerank 5. Cohere publishes no prices for its earlier rerank models."""
    page = fetch(COHERE).replace('\\"', '"')
    context = {
        cells[0].strip("`"): int(cells[3][:-1]) * 1024
        for cells in markdown_rows(fetch(COHERE_MODELS))
        if len(cells) >= 4 and cells[0].startswith("`rerank-") and re.fullmatch("[0-9]+k", cells[3])
    }
    models = {}
    for kind in ("Pro", "Fast"):
        name = f"rerank-v5.0-{kind.lower()}"
        block = re.search(rf'"modelName":"Rerank 5 {kind}","per":"1M tokens"(.*?)"_type":"model"', page, re.S)
        price = block and re.search(r'"inputPrice":"?\$?([0-9.]+)', block[1])
        need(price and name in context, f"Cohere's price for {name} moved")
        models[name] = {"context_tokens": context[name], "prices": {"input_micros_per_million": micros("$" + price[1])}}
    return models, []


# OpenRouter


# Every rate this script understands. A model with a new one is left out until it is added here.
# The gateway refuses audio on listed prices, so its rates don't matter.
OPENROUTER_RATES = {
    "prompt", "completion", "input_cache_read", "input_cache_write", "input_cache_write_1h",
    "web_search", "overrides", "internal_reasoning", "image", "image_token", "request",
    "audio", "input_audio_cache", "min_prompt_tokens",
}


def openrouter():
    models = {}
    fields = {
        "input": "prompt", "output": "completion", "cache_read": "input_cache_read",
        "cache_write": "input_cache_write", "cache_write_1h": "input_cache_write_1h",
    }

    def rates(name, source):
        table = {}
        for rate, field in fields.items():
            if source.get(field) is not None:
                # OpenRouter quotes dollars per token. Round finer prices up.
                value = Decimal(source[field]) * 1_000_000 * 1_000_000
                table[rate] = int(value.to_integral_value("ROUND_CEILING"))
        # For Gemini, OpenRouter's write price is only the storage. The input price comes on top:
        # https://openrouter.ai/docs/guides/best-practices/prompt-caching
        if name.startswith("google/gemini") and table.get("cache_write"):
            table["cache_write"] += table["input"]
        return table

    for item in json.loads(fetch(OPENROUTER))["data"]:
        table, limits = item["pricing"], item["top_provider"]
        tiers = table.get("overrides", [])
        # Leave out batch prices, moving aliases, routers, fees per request and prices that
        # change with the time of day: one listed price can't describe them. Perplexity's models
        # search, and charge for it, without being asked to.
        def unclear(rates):
            """Whether these rates have a charge that the list can't show."""
            text, reply = Decimal(rates["prompt"]), Decimal(rates["completion"])
            return (
                text < 0 or reply < 0 or Decimal(rates.get("request") or 0) > 0
                or Decimal(rates.get("internal_reasoning") or 0) > reply
                or any(Decimal(rates.get(kind) or 0) > text for kind in ("image", "image_token"))
                or not OPENROUTER_RATES.issuperset(name for name in rates if rates[name])
            )

        if (
            item["architecture"]["output_modalities"] != ["text"]
            or item["id"].endswith(":batch") or item["id"].startswith(("~", "perplexity/"))
            or len(tiers) > 1 or any("min_prompt_tokens" not in tier for tier in tiers)
            or any(unclear({**table, **tier}) for tier in [{}, *tiers])
        ):
            continue
        context = item["context_length"]
        if not context:
            continue
        long = rates(item["id"], {**table, **tiers[0]}) if tiers else None
        search = table.get("web_search")
        models[item["id"]] = model(
            context, limits["max_completion_tokens"] or context,
            prices(rates(item["id"], table), long, tiers and tiers[0]["min_prompt_tokens"] - 1,
                   search and int(Decimal(search) * 1_000_000)),
        )
    need(len(models) >= 100, "OpenRouter lists too few models")
    return models, []


# Commands


def collect(today):
    """Reads every source. Returns the providers that could be read and the errors of the rest."""
    readers = {
        "openai": openai, "anthropic": anthropic, "azure": lambda: azure(today), "bedrock": bedrock,
        "vertex": lambda: vertex(today), "groq": groq, "openrouter": openrouter,
        "cohere": cohere,
    }
    found, errors = {}, {}
    for provider, reader in readers.items():
        try:
            models, start = reader()
            found[provider] = (dict(sorted(models.items())), start)
        except Exception as error:  # One changed page must not hide the others' changes.
            errors[provider] = f"{type(error).__name__}: {error}"
            print(f"{provider}: {errors[provider]}", file=sys.stderr)
        else:
            print(f"{provider}: {len(models)} models", file=sys.stderr)
    return found, errors


def now():
    return datetime.datetime.now(datetime.timezone.utc)


def write(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(data, indent=1) + "\n")


def current(entry, today):
    """The entry as it stands today, so a change that was announced and arrived isn't a change."""
    changes = entry.get("changes", [])
    due = [change["prices"] for change in changes if change["from"] <= today]
    later = [change for change in changes if change["from"] > today]
    result = {key: value for key, value in entry.items() if key not in ("changes", "checked")}
    if due:
        result["prices"] = due[-1]
    if later:
        result["changes"] = later
    return result


def just_changed(entry, today):
    """Whether an announced price started in the last month. When a promotion ends, its source can
    take a while to show the next price, and until then the announced one is the best known."""
    month_ago = (datetime.date.fromisoformat(today) - datetime.timedelta(days=30)).isoformat()
    return any(month_ago <= change["from"] <= today for change in entry.get("changes", []))


def dollars(table, name):
    value = table.get(f"{name}_micros_per_million")
    return "-" if value is None else f"${value / 1_000_000:g}"


def describe(entry):
    table = entry["prices"]
    text = " / ".join(dollars(table, name) for name in RATES)
    if "long_context" in table:
        long = table["long_context"]
        text += f"; above {long['above_input_tokens']:,}: " + " / ".join(dollars(long, name) for name in RATES)
    if WEB_SEARCH in table:
        text += f"; search ${table[WEB_SEARCH] / 1_000_000:g}"
    for name, value in table.get("media", {}).items():
        text += f"; {name.replace('_', ' ')} {value}"
    if "batch" in table:
        text += f"; batch: {describe({'prices': table['batch']})}"
    if "context_tokens" in entry:
        text += f"; {entry['context_tokens']:,} in"
    if "max_output_tokens" in entry:
        text += f", {entry['max_output_tokens']:,} out"
    for change in entry.get("changes", []):
        text += f"; from {change['from']}: " + " / ".join(dollars(change["prices"], name) for name in RATES)
    return text


def carried(name, main, pending, base):
    """The provider as in `main`, with the changes that `pending` made to it since `base`."""
    ours, theirs, start = ((of["providers"].get(name) or {}) for of in (main, pending, base))
    merged = {**theirs, **ours}
    models = dict(ours.get("models", {}))
    for model in models.keys() | theirs.get("models", {}).keys():
        was, now, here = (of.get("models", {}).get(model) for of in (start, theirs, ours))
        if now != was and here == was:
            # A change on main is newer than the pending one.
            models.pop(model, None)
            if now:
                models[model] = now
            merged["checked"] = theirs["checked"]
    if theirs.get("quickstart") != start.get("quickstart") == ours.get("quickstart"):
        merged["quickstart"] = theirs.get("quickstart", [])
    return {**merged, "models": models} if models else None


def update(summary, pending=None):
    """`pending` is a list that waits for review and the one it started from. Its changes to a
    provider that can't be read today stay in the new one."""
    today = now().date().isoformat()
    old = json.loads(LIST.read_text()) if LIST.exists() else {"providers": {}}
    waiting = [json.loads(pathlib.Path(path).read_text()) for path in pending or []]
    found, errors = collect(today)
    providers, lines = {}, []
    for provider, source in SOURCES.items():
        before = old["providers"].get(provider)
        note = ""
        if provider in found:
            models, start = dict(found[provider][0]), found[provider][1]
            entry = {"source": source, "checked": today, "models": models}
            if start:
                entry["quickstart"] = start
        elif waiting and (entry := carried(provider, old, *waiting)):
            models = {name: current(of, today) for name, of in entry["models"].items()}
            start = entry.get("quickstart", [])
            note = "\nFrom an earlier run, because the source couldn't be read today.\n"
        else:
            if before:
                providers[provider] = before
            continue
        was = before["models"] if before else {}
        changed = []
        for name in sorted(was.keys() | models.keys()):
            if name not in models and just_changed(was[name], today):
                models[name] = was[name]
            elif name not in models:
                changed.append(f"| `{name}` | {describe(was[name])} | removed |")
            elif name not in was:
                changed.append(f"| `{name}` | new | {describe(models[name])} |")
            elif current(was[name], today) != models[name]:
                changed.append(f"| `{name}` | {describe(was[name])} | {describe(models[name])} |")
        if before and before.get("quickstart", []) != start:
            changed.append(f"| quickstart | {', '.join(before.get('quickstart', []))} | {', '.join(start)} |")
        if changed or not before:
            lines += [f"\n### {provider} ([source]({source}))\n{note}", "| Model | Listed | Official |", "| --- | --- | --- |", *changed]
            providers[provider] = entry
        else:
            providers[provider] = before
    changed = bool(lines)
    if changed:
        moment = now().strftime("%Y-%m-%dT%H:%M:%SZ")
        write(LIST, {"format": FORMAT, "published": moment, "revised": moment, "providers": providers})
    if summary:
        text = "Prices are dollars per million tokens: input / output / cache read / cache write / one-hour cache write.\n"
        text += "\n".join(lines)
        if errors:
            text += "\n\n### Not checked\n\n" + "\n".join(f"- {name}: `{error}`" for name, error in errors.items())
        # GitHub limits a pull request description to 65,536 characters.
        pathlib.Path(summary).write_text(text if len(text) < 60_000 else text[:60_000] + "\n\nThe rest is in the diff.")
    print("changed" if changed else "unchanged")
    return 1 if errors else 0


def live():
    """The list that is published now, for the dates its prices were confirmed.
    If it can't be downloaded, this fails and the site keeps it, because those dates would be lost."""
    try:
        page = fetch(PUBLISHED)
    except urllib.error.HTTPError as error:
        if error.code != 404:
            raise
        return {}
    try:
        data = json.loads(page)
        data["providers"], data["revised"]
        return data
    except (ValueError, KeyError) as error:
        print(f"{PUBLISHED}: {error}", file=sys.stderr)
        return {}


def content(providers):
    """Everything in a list except its dates."""
    def undated(entry):
        return {field: value for field, value in entry.items() if field != "checked"}

    return {
        name: {**undated(entry), "models": {model: undated(of) for model, of in entry["models"].items()}}
        for name, entry in providers.items()
    }


def for_format_1(data):
    """What gateways before 0.7 can read: text models, without the prices of batches."""
    data = {**copy.deepcopy(data), "format": 1}
    for provider, entry in list(data["providers"].items()):
        models = {}
        for name, listed in entry["models"].items():
            for table in [listed["prices"], *(change["prices"] for change in listed.get("changes", []))]:
                table.pop("batch", None)
            if "media" not in listed["prices"] and "max_output_tokens" in listed:
                models[name] = listed
        entry["models"] = models
        if not models:
            del data["providers"][provider]
    return data


def stamp(out):
    out = pathlib.Path(out)
    need(out.name == "v1.json", "OUT must end in v1.json")
    moment = now().strftime("%Y-%m-%dT%H:%M:%SZ")
    today = moment[:10]
    data = json.loads(LIST.read_text())
    last = live()
    published = last.get("providers", {})
    # Gateways keep the list that was revised last. Undoing a change is a revision too, and so is
    # any list when the last one is unknown, because an earlier date would make them ignore it.
    same = content(published) == content(data["providers"])
    data["revised"] = last["revised"] if same else moment
    found, _ = collect(today)
    for provider, entry in data["providers"].items():
        models, _ = found.get(provider, ({}, []))
        before = published.get(provider, {"checked": "", "models": {}})
        dates = {}
        for name, listed in entry["models"].items():
            now_listed = current(listed, today)
            dates[name] = listed.pop("checked", entry["checked"])
            was = before["models"].get(name)
            if models.get(name) == now_listed:
                dates[name] = today
            elif was and current(was, today) == now_listed:
                dates[name] = max(dates[name], was.get("checked", before["checked"]))
        entry["checked"] = max(dates.values())
        for name, date in dates.items():
            if date != entry["checked"]:
                entry["models"][name]["checked"] = date
    data["published"] = moment
    write(out.with_name("v2.json"), data)
    write(out, for_format_1(data))
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    compare = commands.add_parser("update")
    compare.add_argument("--summary")
    compare.add_argument(
        "--pending", nargs=2, metavar=("LIST", "BASE"),
        help="a list with changes that wait for review, and the list they started from",
    )
    commands.add_parser("stamp").add_argument("out")
    args = parser.parse_args()
    return update(args.summary, args.pending) if args.command == "update" else stamp(args.out)


if __name__ == "__main__":
    sys.exit(main())
