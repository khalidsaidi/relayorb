#!/usr/bin/env python3
"""Builds RelayOrb's model price list from the providers' own pages.

  prices.py update [--summary FILE]   rewrite the committed list where a source changed
  prices.py stamp OUT                 write the committed list to OUT, dating the entries that
                                      still match their source today. OUT ends in v1.json and gets
                                      what gateways before 0.7 can read. Those before 1.4 read v2.json, and all of it goes to v3.json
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
FORMAT = 3

OPENAI = "https://developers.openai.com/api/docs/"
ANTHROPIC = "https://platform.claude.com/docs/en/"
AZURE = "https://prices.azure.com/api/retail/prices"
AWS = "https://pricing.us-east-1.amazonaws.com"
GEMINI_PRICES = "https://cloud.google.com/vertex-ai/generative-ai/pricing"
CLAUDE_ON_GOOGLE = "https://cloud.google.com/model-garden/partner-models/pricing"
GEMINI_MODELS = "https://docs.cloud.google.com/gemini/platform/models/gemini/"
GROQ = "https://console.groq.com/docs/"
OPENROUTER = "https://openrouter.ai/api/v1/models"
TOGETHER = "https://docs.together.ai/docs/serverless/models.md"
FIREWORKS = "https://docs.fireworks.ai/serverless/pricing.md"
XAI = "https://docs.x.ai/developers/"
ZAI = "https://docs.z.ai/guides/"
MINIMAX = "https://platform.minimax.io/docs/"
CLOUDFLARE = "https://developers.cloudflare.com/workers-ai/"
BASETEN = "https://docs.baseten.co/inference/model-apis/overview.md"
STEPFUN = "https://platform.stepfun.ai/docs/en/"
DASHSCOPE = "https://www.alibabacloud.com/help/en/model-studio/"
GEMINI_API = "https://ai.google.dev/gemini-api/docs/"
# Model lists with prices that need no key.
LISTINGS = {
    "aihubmix": "https://aihubmix.com/api/v1/models",
    "cerebras": "https://api.cerebras.ai/public/v1/models",
    "chutes": "https://llm.chutes.ai/v1/models",
    "deepinfra": "https://api.deepinfra.com/v1/openai/models",
    "featherless": "https://api.featherless.ai/v1/models",
    "friendli": "https://api.friendli.ai/serverless/v1/models",
    "huggingface": "https://router.huggingface.co/v1/models",
    "inference_net": "https://api.inference.net/v1/models",
    "jina": "https://api.jina.ai/v1/models",
    "morph": "https://www.morphllm.com/api/models/json?prices=list",
    "nanogpt": "https://nano-gpt.com/api/v1/models?detailed=true",
    "nous": "https://inference-api.nousresearch.com/v1/models",
    "novita": "https://api.novita.ai/v3/openai/models",
    "ovhcloud": "https://oai.endpoints.kepler.ai.cloud.ovh.net/v1/models",
    "poe": "https://api.poe.com/v1/models",
    "publicai": "https://api.publicai.co/v1/models",
    "requesty": "https://router.requesty.ai/v1/models",
    "sambanova": "https://api.sambanova.ai/v1/models",
    "synthetic": "https://api.synthetic.new/openai/v1/models",
    "venice": "https://api.venice.ai/api/v1/models",
    "vercel": "https://ai-gateway.vercel.sh/v1/models",
}
WANDB = "https://wandb.ai/site/pricing/inference/"
WANDB_MODELS = "https://docs.coreweave.com/products/inference/serverless/models.md"
COHERE = "https://cohere.com/pricing"
ASSEMBLYAI = "https://www.assemblyai.com/pricing"
ASSEMBLYAI_MODELS = "https://www.assemblyai.com/docs/sync-stt/getting-started/transcribe-a-short-audio-file.md"
DATABRICKS = "https://www.databricks.com/product/pricing/foundation-model-serving"
DATABRICKS_MODELS = "https://docs.databricks.com/aws/en/machine-learning/foundation-model-apis/supported-models"
DEEPGRAM = "https://deepgram.com/pricing"
DEEPGRAM_VOICES = "https://developers.deepgram.com/reference/text-to-speech/speak-request.md"
ELEVENLABS = "https://elevenlabs.io/pricing/api"
VOYAGE = "https://docs.voyageai.com/docs/"
FAL = "https://fal.ai/models/"
FAL_MODELS = "https://api.fal.ai/v1/models?category=text-to-image&status=active&limit=100"
RECRAFT = "https://www.recraft.ai/docs/api-reference/"
REPLICATE = "https://replicate.com/"
FLUX = "https://bfl.ai/pricing"
WATSONX = "https://www.ibm.com/products/watsonx-ai/pricing"
WATSONX_MODELS = "https://us-south.ml.cloud.ibm.com/ml/v1/foundation_model_specs?version=2025-12-02&limit=200"
COHERE_MODELS = "https://docs.cohere.com/docs/rerank.md"
GOOGLE_RANKING = "https://docs.cloud.google.com/generative-ai-app-builder/docs/ranking"
GOOGLE_RANKING_PRICES = "https://cloud.google.com/generative-ai-app-builder/pricing"
OPENROUTER_RANKING = "https://openrouter.ai/api/v1/rerank/models"
DEEPINFRA_MODELS = "https://api.deepinfra.com/models/list"

# Where a person can check each provider's prices.
SOURCES = {
    "openai": OPENAI + "pricing",
    "anthropic": ANTHROPIC + "about-claude/pricing",
    "azure": "https://azure.microsoft.com/en-us/pricing/details/azure-openai/",
    "bedrock": "https://aws.amazon.com/bedrock/pricing/",
    "vertex": GEMINI_PRICES,
    "groq": GROQ + "models",
    "openrouter": "https://openrouter.ai/models",
    "baseten": "https://www.baseten.co/pricing/",
    "cerebras": LISTINGS["cerebras"],
    "cloudflare": CLOUDFLARE + "platform/pricing/",
    "cohere": COHERE,
    "dashscope": DASHSCOPE + "model-pricing",
    "deepinfra": LISTINGS["deepinfra"],
    "deepseek": "https://api-docs.deepseek.com/quick_start/pricing",
    "fireworks": "https://docs.fireworks.ai/serverless/pricing",
    "friendli": LISTINGS["friendli"],
    "gemini": GEMINI_API + "pricing",
    "huggingface": LISTINGS["huggingface"],
    "inception": "https://docs.inceptionlabs.ai/get-started/models.md",
    "minimax": MINIMAX + "pricing/overview.md",
    "mistral": "https://docs.mistral.ai/getting-started/models/models_overview/",
    "moonshot": "https://platform.kimi.ai/docs/pricing/chat",
    "novita": LISTINGS["novita"],
    "perplexity": "https://docs.perplexity.ai/docs/orchestrator/models.md",
    "sambanova": LISTINGS["sambanova"],
    "stepfun": STEPFUN + "guides/pricing/details",
    "together": "https://docs.together.ai/docs/serverless/models",
    "vercel": LISTINGS["vercel"],
    "aihubmix": LISTINGS["aihubmix"],
    "chutes": LISTINGS["chutes"],
    "featherless": LISTINGS["featherless"],
    "inference_net": LISTINGS["inference_net"],
    "jina": LISTINGS["jina"],
    "morph": LISTINGS["morph"],
    "nanogpt": LISTINGS["nanogpt"],
    "nous": LISTINGS["nous"],
    "ovhcloud": LISTINGS["ovhcloud"],
    "poe": LISTINGS["poe"],
    "publicai": LISTINGS["publicai"],
    "requesty": LISTINGS["requesty"],
    "synthetic": LISTINGS["synthetic"],
    "venice": LISTINGS["venice"],
    "wandb": WANDB,
    "xai": XAI + "models",
    "zai": ZAI + "overview/pricing.md",
    "fal": "https://fal.ai/pricing",
    "recraft": RECRAFT + "pricing",
    "replicate": REPLICATE + "pricing",
    "black_forest_labs": FLUX,
    "watsonx": WATSONX,
    "assemblyai": ASSEMBLYAI,
    "databricks": DATABRICKS,
    "deepgram": DEEPGRAM,
    "elevenlabs": ELEVENLABS,
    "voyage": VOYAGE + "pricing",
}
PUBLISHED = "https://relayorb.com/prices/v3.json"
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
        if error.code in (308, 404):  # Gone, or at another address.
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


def openai_snapshot(name):
    """The dated name that `name` stands for today."""
    dated = re.search(r"^- Default snapshot: `(\S+)`", fetch_optional(f"{OPENAI}models/{name}.md"), re.M)
    return dated[1] if dated else name


def openai_embeddings(page):
    """{model: (the longest input, price)}. A request can carry many inputs of that length."""
    lengths = {}
    for cells in markdown_rows(fetch(OPENAI + "guides/embeddings.md")):
        if cells[0].startswith("text-embedding-") and cells[-1].isdigit():
            lengths[cells[0]] = int(cells[-1])
    found = {}
    for name, price in re.findall(r"^\| Embedding \| (\S+) \| (\$[0-9.]+) \|", page, re.M):
        need(name in lengths, f"no limits for {name}")
        # The dearest counts, should another table list a cheaper one.
        found[name] = (lengths[name], max(micros(price), found.get(name, (0, 0))[1]))
    need("text-embedding-3-small" in found, "OpenAI's embedding prices moved")
    return found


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
    talks = collections.defaultdict(dict)
    for cells in markdown_rows(section[1]):
        if cells[0].startswith("gpt-audio"):
            talks[cells[0]][cells[1]] = [micros(cell) for cell in cells[2:4]]
    for name, kinds in talks.items():
        limits = openai_limits(name)
        need(limits and kinds.keys() >= {"Audio", "Text"}, f"no limits or prices for {name}")
        audio = {f"audio_{way}_micros_per_million": rate for way, rate in zip(("input", "output"), kinds["Audio"])}
        models[name] = media_model(audio, *kinds["Text"], limits)
        models.setdefault(openai_snapshot(name), models[name])
    need(len(models) >= 5, "OpenAI lists too few audio models")
    return models


def openai_realtime(page):
    """Models for conversations over a WebSocket."""
    section = re.search(r"^GPT-Realtime$(.*?)<a id=\"other-audio-models\">", page, re.M | re.S)
    need(section, "OpenAI's realtime prices moved")
    rates = collections.defaultdict(dict)
    for cells in markdown_rows(section[1]):
        if cells[0].startswith("gpt-realtime"):
            rates[cells[0]][cells[1]] = [micros(cell) for cell in cells[2:5]]
    models = {}
    for name, kinds in rates.items():
        limits = openai_limits(name)
        if not limits or not kinds.keys() >= {"Audio", "Text"}:
            continue
        text, audio, image = kinds["Text"], kinds["Audio"], kinds.get("Image")
        media = {"audio_input_micros_per_million": audio[0], "audio_output_micros_per_million": audio[1]}
        if image:
            media = {"image_input_micros_per_million": image[0], **media}
        entry = media_model(media, text[0], text[1], limits)
        # The gateway counts cached text and audio together, so the dearer one is the price.
        entry["prices"]["cache_read_micros_per_million"] = max(text[2], audio[2])
        models[name] = entry
        models.setdefault(openai_snapshot(name), entry)
    need(models, "OpenAI lists no realtime models")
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
    for name in list(models):
        models.setdefault(openai_snapshot(name), models[name])
    for name, (longest, price) in openai_embeddings(page).items():
        embedding(models, name, longest, price)
    # One table holds the models outside the main line.
    for name, *cells in re.findall(
        r"^\| (?:ChatGPT|Codex) \| (\S+) \| (\$[0-9.]+) \| (\$[0-9.]+) \| (\$[0-9.]+) \| - \| - \|", page, re.M
    ):
        about = openai_limits(name)
        if about and name not in models:
            rates = dict(zip(["input", "output", "cache_read"], map(micros, cells)))
            models[name] = model(*about[:2], prices(rates, None, None, fee))
    need(latest, "OpenAI's model pages no longer mark the latest models")
    return {**models, **openai_images(page), **openai_audio(page), **openai_realtime(page)}, latest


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
    longest = openai_embeddings(fetch(OPENAI + "pricing.md"))
    for region, suffix, kinds in [
        ("eastus2", "", {"glbl"}),
        ("eastus2", ":data-zone-us", {"dz", "datazone"}),
        ("swedencentral", ":data-zone-eu", {"dz", "datazone"}),
    ]:
        for name, value in azure_embeddings(region, kinds).items():
            embedding(models, name + suffix, longest[name][0], value)
    need("text-embedding-3-small" in models, "Azure's embedding prices moved")
    return models, []


def azure_embeddings(region, kinds):
    query = f"serviceName eq 'Foundry Models' and armRegionName eq '{region}' and contains(meterName,'embedding')"
    page = json.loads(fetch(AZURE + "?" + urllib.parse.urlencode({"$filter": query})))
    need(not page["NextPageLink"], "Azure lists more embedding prices than one page")
    found = {}
    for item in page["Items"]:
        words = item["meterName"].lower().replace("-", " ")
        parts = re.fullmatch(r"(?:text )?embedding (ada|3 small|3 large) (\w+)(?: new)? tokens", words)
        if not parts or parts[2] not in kinds or item["type"] != "Consumption" or item["currencyCode"] != "USD":
            continue
        unit = {"1K": 1_000, "1M": 1_000_000}[item["unitOfMeasure"]]
        value = round(Decimal(str(item["retailPrice"])) * 1_000_000 * 1_000_000 / unit)
        name = "text-embedding-" + {"ada": "ada-002"}.get(parts[1], parts[1].replace(" ", "-"))
        found[name] = max(value, found.get(name, 0))
    return found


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
    return models | bedrock_rerank(offers, offer), []


def search_price(dollars):
    """A model that only ranks, at a price for each search of up to 100 documents."""
    return {"prices": {"media": {"rerank_micros_per_search": exact(dollars)}}}


def bedrock_rerank(offers, offer):
    """Amazon sells its own model in another list than those of others, and not in us-east-1."""
    regions = json.loads(fetch(AWS + offers["AmazonBedrock"]["currentRegionIndexUrl"]))
    own = json.loads(fetch(AWS + regions["regions"]["us-west-2"]["currentVersionUrl"]))
    models = {}
    for source, name, wanted in [
        (offer, "cohere.rerank-v3-5:0", lambda about: about.get("model") == "Rerank 3.5"),
        (own, "amazon.rerank-v1:0", lambda about: about.get("usagetype", "").endswith("AmazonRerank-v1-searchunits")),
    ]:
        [product] = [product for product in source["products"].values() if wanted(product["attributes"])]
        [term] = source["terms"]["OnDemand"][product["sku"]].values()
        [price] = term["priceDimensions"].values()
        need(price["unit"] == "Search Units", f"Bedrock has a new unit for {name}")
        models[name] = search_price(price["pricePerUnit"]["USD"])
    return models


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
    # The global endpoint has the prices of the Gemini API for these.
    images = gemini_images(fetch(GEMINI_API + "pricing.md.txt"))
    return {**gemini(today), **claude_on_google(), **images, **google_ranking()}, []


def google_ranking():
    """The models that rank texts, which have one price."""
    page = re.sub(r"\s+", " ", re.sub(r"<[^>]+>", " ", fetch(GOOGLE_RANKING_PRICES)))
    price = re.search(r"Rank documents .{0,400}? Ranking \$([0-9.]+) / 1,000 count", page)
    need(price, "Google's price for ranking moved")
    names = set(re.findall(r"semantic-ranker-(?:default|fast)-[0-9]{3}", fetch(GOOGLE_RANKING)))
    need(names, "Google's ranking models moved")
    names |= {"semantic-ranker-default@latest", "semantic-ranker-fast@latest"}
    return {name: search_price(Decimal(price[1]) / 1_000) for name in names}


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


def cohere_rerank():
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
    return models


# Speech, images and embeddings


def words_of(address):
    """The text of a page, with | wherever it had tags."""
    page = re.sub(r"<(script|style).*?</\1>", "", fetch(address), flags=re.S)
    return html.unescape(re.sub(r"(?:\s*<[^>]+>\s*)+", "|", page))


def assemblyai():
    """The model of the API that answers at once. Prompts cost extra there, so gateways refuse them."""
    price = re.search(r"\|Models\|Pay as you go\|(?:Custom\|)?Sync API\|(?:New\|)?[^|]*\|(\$[0-9.]+)\|/hr\|", words_of(ASSEMBLYAI))
    name = re.search(r"^`model` selects the sync speech model\. Set it to `([a-z0-9.-]+)`", fetch(ASSEMBLYAI_MODELS), re.M)
    need(price and name, "AssemblyAI's price or model moved")
    return {name[1]: media_model({"audio_micros_per_hour": micros(price[1])})}, []


# The pages name models differently. Models of OpenAI, Anthropic and Google aren't in this table.
DATABRICKS_NAMES = {
    "Kimi K3.1 Pro": "kimi-k3-1-pro", "Kimi K3.1 Pro Fast": "kimi-k3-1-pro-fast", "Kimi K3": "kimi-k3",
    "GLM-5.3 Flash": "glm-5-3-flash", "DeepSeek V4.1 Flash (1214)": "deepseek-v4-1-flash-1214",
    "DeepSeek V4.1 Flash (1214) Fast": "deepseek-v4-1-flash-1214-fast",
    "DeepSeek V4.1 Flash (1017)": "deepseek-v4-1-flash-1017",
    "DeepSeek V4.1 Flash (1017) Fast": "deepseek-v4-1-flash-1017-fast", "Qwen 3.5 122B": "qwen35-122b-a10b",
    "Llama 4 Maverick": "llama-4-maverick", "Llama 3.3 70B": "meta-llama-3-3-70b-instruct",
    "Qwen 3 80B Instruct": "qwen3-next-80b-a3b-instruct", "GPT-OSS-120B": "gpt-oss-120b",
    "Gemma 3 12B": "gemma-3-12b", "Llama 3.1 8B": "meta-llama-3-1-8b-instruct", "GPT-OSS-20B": "gpt-oss-20b",
    "GTE": "gte-large-en", "BGE Large": "bge-large-en", "Qwen 3 0.6B Embedding": "qwen3-embedding-0-6b",
}

# The page doesn't say these. They are the most that the models themselves can take.
DATABRICKS_CONTEXTS = {"llama-4-maverick": 1_048_576, "qwen3-next-80b-a3b-instruct": 262_144}


def databricks():
    """Prices are in units that cost $0.07 in the usual regions of each cloud. Those with a mark cost a tenth more where
    data stays in one region, and the list has that higher price, so that a budget holds there too."""
    page = words_of(DATABRICKS)
    unit = re.search(r"SKU price is\|\$([0-9.]+) / DBU\|", page)
    rows = re.search(r"\|Pay Per Token \(DBU Per 1M Tokens\)\|Input\|Output\|Cache read\|(.*?)\|Priority Pay Per Token\|", page)
    need(unit and rows, "Databricks' prices moved")
    limits = {}
    for part in words_of(DATABRICKS_MODELS).split("|Model service name|")[1:]:
        name = re.search(r"\|Endpoint name\|:?\|?databricks-([a-z0-9-]+)\|", part)
        said = re.search(
            r"(?:context|window)[^|.]{0,50}? ~?([0-9][0-9,]*)( million|K)? tokens|([0-9][0-9,]*)(K)?[ -]token context"
            r"|([0-9]+)(K) context", part)
        if name:
            context = DATABRICKS_CONTEXTS.get(name[1])
            if said:
                count, scale = [pair for pair in zip(said.groups()[::2], said.groups()[1::2]) if pair[0]][0]
                context = number(count) * {"K": 1_024, " million": 1_048_576, None: 1}[scale]
            output = re.search(r"up to ([0-9,]+)(K)? output tokens", part)
            service = re.match(r":?\|?(system\.ai\.[a-z0-9.-]+)\|", part)
            limits[name[1]] = (context, output and number(output[1]) * (1_024 if output[2] else 1),
                               [f"databricks-{name[1]}"] + ([service[1]] if service else []))
    models = {}
    for title, mark, *cells in re.findall(r"([^|]+?)( ⌖)?\|([0-9.]+)\|([0-9.]+|-)\|([0-9.]+|-)(?:\||$)", rows[1]):
        names = [f"glm-5-{minor}" for minor in "234"] if title == "GLM-5.2, 5.3, 5.4" else [DATABRICKS_NAMES.get(title)]
        rates = [None if cell == "-" else exact(Decimal(cell) * Decimal(unit[1]) * (Decimal("1.1") if mark else 1)) for cell in cells]
        for name in names:
            context, output, called = limits.get(name, (None, None, []))
            # The fast version is the same model, and may be the only one with a size.
            context = context or limits.get(f"{name}-fast", (None,))[0]
            if not context:
                print(f"Databricks: no size for {title}", file=sys.stderr)
                continue
            for one in called:
                if rates[1] is None:
                    embedding(models, one, context, rates[0])
                else:
                    add(models, one, context, output, dict(zip(["input", "output", "cache_read"], rates)))
    need(len(models) >= 12, "Databricks' table of prices or its models moved")
    return models, []


def deepgram():
    """The page has its prices twice, and the one for search engines names each. They are for one language, or `:multilingual`."""
    offers = dict(re.findall(r'"@type":"Offer","name":"([^"]+)","category":"Pay as you go","price":([0-9.]+)', fetch(DEEPGRAM)))
    def price(name, unit):
        found = [value for title, value in offers.items() if title.startswith(name) and title.endswith("Pay as you go")]
        need(len(found) == 1, f"Deepgram's price for {name} moved")
        return exact(found[0], unit)
    models = {}
    for name, kind in {"nova-3": "Monolingual", "nova-3:multilingual": "Multilingual"}.items():
        hour = price(f"Speech-to-text: Nova-3 {kind} (Pre-recorded)", 60)
        models[name] = media_model({"audio_micros_per_hour": hour})
    # A model is a voice, and its name begins with its generation.
    voices = set(re.findall(r"`(aura-[a-z0-9-]+-[a-z]{2})`", fetch(DEEPGRAM_VOICES)))
    rates = {generation: price(f"Text-to-speech: {title}", 1_000) for generation, title in
             {True: "Aura-2", False: "Aura-1"}.items()}
    for voice in voices:
        models[voice] = media_model({"characters_micros_per_million": rates[voice.startswith("aura-2-")]})
    need(len(voices) >= 40, "Deepgram's voices moved")
    return models, []


ELEVENLABS_NAMES = {
    "v4": ["eleven_v4"], "v4 Turbo": ["eleven_v4_turbo"], "v3": ["eleven_v3"],
    "v3 Conversational": ["eleven_v3_conversational"], "v2 Multilingual": ["eleven_multilingual_v2"],
    "Flash / Turbo": ["eleven_flash_v2_5", "eleven_flash_v2", "eleven_turbo_v2_5", "eleven_turbo_v2"],
    "Scribe v3": ["scribe_v3"], "Scribe v2": ["scribe_v2"], "Scribe v2 Medical": ["scribe_v2_medical"],
}


def elevenlabs():
    page = re.sub(r"\s*(?:<[^>]*>\s*)+", "|", re.sub(r"<(script|style).*?</\1>", "", fetch(ELEVENLABS), flags=re.S))
    page = html.unescape(page)
    models = {}
    for title, names in ELEVENLABS_NAMES.items():
        found = re.search(
            rf"\|{re.escape(title)}\|(Text to Speech|Speech to Text)\|(?:New\|)?(\$[0-9.]+)\|Price per (1K characters|hour)\|", page)
        need(found, f"ElevenLabs' price for {title} moved")
        kind = {"1K characters": ("characters_micros_per_million", 1_000), "hour": ("audio_micros_per_hour", 1)}
        unit, scale = kind[found[3]]
        for name in names:
            models[name] = media_model({unit: micros(found[2]) * scale})
    return models, []


# The sizes that clients of OpenAI's ask for, and those of common screens.
IMAGE_SIZES = [
    "512x512", "768x768", "1024x768", "768x1024", "1280x720", "720x1280", "1024x1024", "1536x1024", "1024x1536",
    "1792x1024", "1024x1792", "1920x1080", "1080x1920", "2048x2048",
]


def fal():
    """Models with one price for an image or a megapixel, and with a size that can be asked for. Many others say what they
    cost only in sentences. The models that explain it count started megapixels of 1024x1024."""
    names, cursor = [], ""
    while cursor is not None:
        page = json.loads(fetch(FAL_MODELS + cursor))
        names += [item["endpoint_id"] for item in page["models"]]
        cursor = f"&cursor={urllib.parse.quote(page['next_cursor'])}" if page.get("has_more") else None
    models = {}
    for name, page in zip(names, fetch_all([f"{FAL}{name}/llms.txt" for name in names], optional=True)):
        # These need more than a prompt, or cost more with some files.
        if re.search(r"lora|inpainting|stream|style", name):
            continue
        section = re.search(r"\n## Pricing[^\n]*\n(.*?)\n## ", page or "", re.S)
        rows = section and re.findall(r"^\| (image|megapixel) \| (\$[0-9.]+) \|$", section[1], re.M)
        if not rows or len(re.findall(r"^\|", section[1], re.M)) != 3 or "**`image_size`**" not in page:
            continue
        unit, price = rows[0][0], micros(rows[0][1])
        table = {"any": price}
        if unit == "megapixel":
            table = {}
            for shape in IMAGE_SIZES:
                width, height = map(int, shape.split("x"))
                table[shape] = price * -(-width * height // 1024 ** 2)
        if price:
            models[name] = media_model({"micros_per_image": table})
    need(len(models) >= 30, "fal's pages of models changed")
    return models, []


def recraft():
    page, known = fetch_all([RECRAFT + "pricing.md", RECRAFT + "agents.md"])
    models = {}
    for cells in markdown_rows(page):
        # "V4.1 Pro Vector" is `recraftv4_1_pro_vector`.
        title = re.sub(r"\[([^]]+)\]\([^)]*\)", r"\1", cells[0])
        name = "recraft" + title.lower().replace(".", "_").replace(" ", "_")
        if re.fullmatch(r"V[0-9].*", title) and len(cells) == 3 and re.search(rf"\b{name}\b", known):
            models[name] = media_model({"micros_per_image": {"any": micros(cells[1].replace("\\", ""))}})
    need(len(models) >= 10, "Recraft's price table changed")
    return models, []


def replicate_pages():
    """Yields (name, the page's data) for the models in Replicate's lists of images and language models."""
    names = set()
    for page in fetch_all([f"{REPLICATE}collections/{kind}" for kind in ("text-to-image", "language-models")]):
        names |= set(re.findall(r'href="/([a-z0-9-]+/[A-Za-z0-9_.-]+)"', page))
    names = sorted(name for name in names if not re.search(r"^docs/|lora|upscal|inpaint|controlnet", name))
    decoder = json.JSONDecoder()
    for name, page in zip(names, fetch_all([REPLICATE + name for name in names], optional=True)):
        found = {}
        for field in ("billingConfig", "dereferenced_openapi_schema"):
            for start in re.finditer(f'"{field}": (?={{)', page):
                found[field] = decoder.raw_decode(page, start.end())[0]
                break
        if len(found) == 2:
            yield name, found["billingConfig"], found["dereferenced_openapi_schema"]


# Context and output limits from the cards of the models. Replicate's pages don't say them.
REPLICATE_LIMITS = {
    r"meta/meta-llama-3-.*-instruct": (8_192, 4_096),
    r"ibm-granite/granite-(3\.[1-3]|4\..*)-(2b|8b|h-small)(-instruct)?": (131_072, 8_192),
    r"openai/gpt-oss-.*": (131_072, 32_768),
    r"openai/gpt-4o(-mini)?": (128_000, 16_384),
    r"openai/gpt-4\.1(-mini)?": (1_047_576, 32_768),
    # Their maker charges more for longer prompts, and the page doesn't say what happens then.
    r"openai/gpt-5\.[1-9](-luna|-sol|-terra)?": (200_000, 128_000),
}


def replicate():
    """Models with one price for a token or an image, that need nothing but a prompt."""
    models = {}
    for name, billing, schema in replicate_pages():
        tiers, inputs = billing["current_tiers"], schema["components"]["schemas"].get("Input", {})
        if len(tiers) != 1 or "prompt" not in inputs.get("properties", {}) or set(inputs.get("required", [])) - {"prompt"}:
            continue
        rates = {}
        for row in tiers[0]["prices"]:
            unit = re.fullmatch(r"per (million |thousand |)(input token|output token|output image)s?", row["title"])
            scale = unit and {"million ": 1, "thousand ": 1_000, "": 1_000_000}[unit[1]]
            # Prices of tokens are kept for a million of them, and those of images for one.
            rates[row["metric"]] = unit and (micros(row["price"]) * scale if "token" in unit[2] else micros(row["price"]) * scale // 1_000_000)
        limits = next((limits for pattern, limits in REPLICATE_LIMITS.items() if re.fullmatch(pattern, name)), None)
        if rates.keys() == {"image_output_count"} and rates["image_output_count"]:
            models[name] = media_model({"micros_per_image": {"any": rates["image_output_count"]}})
        elif rates.keys() == {"token_input_count", "token_output_count"} and all(rates.values()) and limits:
            models[name] = model(*limits, prices({"input": rates["token_input_count"], "output": rates["token_output_count"]}))
    need(len(models) >= 25, "Replicate's pages of models changed")
    return models, []


FLUX_MODELS = {
    "FLUX 3 Image": "flux-3-image", "FLUX 3 Image Klein": "flux-3-image-klein", "FLUX.2 [max]": "flux-2-max",
    "FLUX.2 [pro]": "flux-2-pro", "FLUX.2 [flex]": "flux-2-flex", "FLUX.2 [klein] 9B": "flux-2-klein-9b",
    "FLUX.2 [klein] 4B": "flux-2-klein-4b",
}


def black_forest_labs():
    """Models that make an image from a prompt. Their page also has its prices as data, for a megapixel or a size."""
    models = {}
    for data in re.findall(r'<script type="application/ld\+json"[^>]*>(.*?)</script>', fetch(FLUX), re.S):
        for product in json.loads(data).get("@graph", []):
            name = FLUX_MODELS.get(product.get("name"))
            if not name:
                continue
            rows = product["offers"]["priceSpecification"]
            rows = {row["name"]: micros(f"${row['price']}") for row in (rows if isinstance(rows, list) else [rows])}
            table = {}
            for shape in IMAGE_SIZES:
                width, height = map(int, shape.split("x"))
                megapixels = -(-width * height // 1024 ** 2)
                if rows.keys() == {"Per megapixel"}:
                    table[shape] = rows["Per megapixel"] * megapixels
                elif rows.keys() == {"First megapixel", "Additional megapixels"}:
                    table[shape] = rows["First megapixel"] + rows["Additional megapixels"] * (megapixels - 1)
                else:
                    # A size counts as the next one up.
                    most = [("768 × 768 image", 768 ** 2), ("1K image", 1024 ** 2), ("1.5K image", 2 * 1024 ** 2), ("2K image", 4 * 1024 ** 2)]
                    need(rows.keys() >= {tier for tier, _ in most}, f"{name} has other sizes now")
                    table[shape] = next(rows[tier] for tier, pixels in most if width * height <= pixels)
            models[name] = media_model({"micros_per_image": table})
    need(models.keys() == set(FLUX_MODELS.values()), "Black Forest Labs' pages of prices changed")
    return models, []


def watsonx():
    """The models that IBM runs for everyone. The page has their names without the maker, and written a little differently."""
    plain = lambda name: re.sub(r"[^a-z0-9]", "", name.split("/")[-1].lower())
    listed = {}
    row = r"\|([a-z][a-z0-9.-]+)\|(?:New\|)?(?:[A-Z][A-Za-z ]*\|)?USD ([0-9.]+)(?: per 1M tokens input\|USD ([0-9.]+) ?per 1M tokens output| per million tokens)?(?=\|)"
    for name, each, output in re.findall(row, words_of(WATSONX)):
        listed[plain(name)] = (micros("$" + each), micros("$" + (output or each)))
    models = {}
    for item in json.loads(fetch(WATSONX_MODELS))["resources"]:
        does = {kind["id"] for kind in item.get("functions", [])}
        price = listed.get(plain(item["model_id"]))
        context = (item.get("model_limits") or {}).get("max_sequence_length")
        if not price or not context:
            continue
        if "text_chat" in does or "image_chat" in does:
            models[item["model_id"]] = model(context, 16_384, prices({"input": price[0], "output": price[1]}))
        elif "embedding" in does:
            embedding(models, item["model_id"], context, price[0])
    need(len(models) >= 5, "IBM's prices or models changed")
    return models, []


def voyage():
    limits = {}
    for cells in markdown_rows(fetch(VOYAGE + "embeddings.md")):
        context = len(cells) >= 3 and re.fullmatch(r"([0-9]+),?([0-9]{3})", cells[1])
        if context:
            limits[cells[0].strip("`")] = int(context[1] + context[2])
    # "32,000 for `rerank-3` and `rerank-3-lite`, 16,000 for `rerank-2`"
    sizes = re.search(r"number of tokens in any single document cannot exceed (.*)", fetch(VOYAGE + "reranker.md"))
    need(sizes, "Voyage's limits for reranking moved")
    for number_, names in re.findall(r"([0-9]+,000)((?:[ ,]|for|and|`rerank-[^`]+`)+)", sizes[1]):
        for name in re.findall(r"`([^`]+)`", names):
            limits.setdefault(name, int(number_.replace(",", "")))
    models = {}
    for cells in markdown_rows(fetch(VOYAGE + "pricing.md")):
        price = len(cells) >= 3 and re.fullmatch(r"\$[0-9.]+", cells[2])
        for name in re.findall(r"`([^`]+)`", cells[0]) if price else []:
            # The others have endpoints of their own.
            if name in limits:
                embedding(models, name, limits[name], micros(cells[2]))
    need({"voyage-4", "rerank-3"} <= models.keys(), "Voyage's price table changed")
    return models, []


# OpenRouter


# Every rate this script understands. A model with a new one is left out until it is added here.
# The gateway refuses audio on listed prices, so its rates don't matter.
OPENROUTER_RATES = {
    "prompt", "completion", "input_cache_read", "input_cache_write", "input_cache_write_1h",
    "web_search", "overrides", "internal_reasoning", "image", "image_token", "request",
    "audio", "input_audio_cache", "min_prompt_tokens",
    # Nous: the price before a discount.
    "original",
}


def openrouter(url=OPENROUTER):
    """OpenRouter's list, or that of Nous, which has the same form."""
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

    for item in json.loads(fetch(url))["data"]:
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
            # The gateway knows only OpenRouter's own models as free.
            or url != OPENROUTER and not (Decimal(table["prompt"]) and Decimal(table["completion"]))
            or item["id"].endswith(":batch") or "multi-agent" in item["id"] or item["id"].startswith(("~", "perplexity/"))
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
            context, limits.get("max_completion_tokens") or context,
            prices(rates(item["id"], table), long, tiers and tiers[0]["min_prompt_tokens"] - 1,
                   search and int(Decimal(search) * 1_000_000)),
        )
    need(len(models) >= 100, f"{url} lists too few models")
    return models | (openrouter_ranking() if url == OPENROUTER else {}), []


def openrouter_ranking():
    models = {}
    for item in json.loads(fetch(OPENROUTER_RANKING))["data"]:
        table = {kind: Decimal(price) for kind, price in item["pricing"].items() if Decimal(price)}
        if table.keys() == {"request"}:
            models[item["id"]] = search_price(table["request"])
        elif table.keys() == {"prompt"}:
            embedding(models, item["id"], item["context_length"], per_token(table["prompt"]))
    need(models, "OpenRouter lists no models for ranking")
    return models


# Providers that a route names. The first ones publish their prices as JSON, without a key.


def exact(value, scale=1):
    """Dollars as micros, rounded up. Some lists have binary fractions such as 0.0029999998."""
    if value in (None, ""):
        return None
    amount = (Decimal(str(value)) * scale).quantize(Decimal("1e-9"))
    return int((amount * 1_000_000).to_integral_value("ROUND_CEILING"))


def per_token(value):
    return exact(value, 1_000_000)


def size(text, unit=1024):
    """"128K" or "1M" as a number. Contexts round up, because they bound what a prompt can cost.
    Output limits count in thousands, because a provider refuses more than its limit."""
    found = re.search(r"([0-9][0-9.,]*)\s*([KM])?", text, re.I)
    need(found, f"no size in {text}")
    many = {"": 1, "K": unit, "M": unit * unit}[(found[2] or "").upper()]
    return int(Decimal(found[1].replace(",", "")) * many)


def add(models, name, context, output, rates, long=None, above=None):
    """Leaves out models without a price. The list can't show that one is free."""
    # Several models work on one request, and each of them reads and writes.
    if "multi-agent" in name:
        return
    if context and rates.get("input") and rates.get("output"):
        table = prices({rate: value or None for rate, value in rates.items()}, long, above)
        models[name] = model(context, output or context, table)


def embedding(models, name, context, price):
    """An embedding has no output, so the output price never counts. Gateways need one."""
    add(models, name, context, 1, {"input": price, "output": price})


def listing(provider):
    return json.loads(fetch(LISTINGS[provider]))["data"]


def cerebras():
    models = {}
    for item in listing("cerebras"):
        rates = {"input": per_token(item["pricing"]["prompt"]), "output": per_token(item["pricing"]["completion"])}
        limits = item["limits"]
        add(models, item["id"], limits["max_context_length"], limits["max_completion_tokens"], rates)
    need(models, "Cerebras lists no prices")
    return models, []


def openrouter_style(provider):
    """SambaNova and Friendli use OpenRouter's field names."""
    models = {}
    for item in listing(provider):
        table = item["pricing"]
        add(models, item["id"], item["context_length"], item["max_completion_tokens"], {
            "input": per_token(table["prompt"]), "output": per_token(table["completion"]),
            "cache_read": per_token(table.get("input_cache_read")),
        })
    need(models, f"{provider} lists no prices")
    return models, []


def deepinfra():
    models = {}
    for item in listing("deepinfra"):
        about = item["metadata"] or {}
        tags, table = about.get("tags", []), about.get("pricing", {})
        if "chat" in tags:
            add(models, item["id"], about["context_length"], about["max_tokens"], {
                "input": exact(table["input_tokens"]), "output": exact(table["output_tokens"]),
                "cache_read": exact(table.get("cache_read_tokens")),
            })
        elif "embed" in tags:
            embedding(models, item["id"], about["context_length"], exact(table["input_tokens"]))
    need(len(models) >= 40, "DeepInfra lists too few models")
    for item in json.loads(fetch(DEEPINFRA_MODELS)):
        table = item["pricing"]
        if item["type"] == "reranker" and not item["deprecated"] and table["type"] == "input_tokens":
            embedding(models, item["model_name"], item["max_tokens"], exact(table["cents_per_input_token"], 10_000))
    return models, []


def novita():
    models = {}
    fields = {
        "input": "prompt", "output": "completion", "cache_read": "input_cache_read",
        "cache_write": "input_cache_write", "cache_write_1h": "input_cache_write_1h",
    }
    for item in listing("novita"):
        table = item["pricing"]
        # The list has room for one higher tier, and no other price for images.
        if item["is_tiered_billing"] or not set(fields.values()) >= table.keys():
            continue
        rates = {rate: exact(table[of]["price_per_m_decimal"]) for rate, of in fields.items() if of in table}
        add(models, item["id"], item["context_size"], item["max_output_tokens"], rates)
    need(len(models) >= 15, "Novita lists too few models")
    return models, []


def per_token_list(provider, least, output):
    """Lists with OpenRouter's names for the rates. `output` is the field with the output limit."""
    models = {}
    for item in listing(provider):
        table = {name: str(value or 0).lstrip("$") for name, value in (item["pricing"] or {}).items()}
        need(table.pop("currency_unit", "USD") == "USD", f"{provider} has another currency")
        reads = table.get("input_cache_read", table.get("input_cache_reads"))
        writes = table.get("input_cache_write", table.get("input_cache_writes"))
        known = {"prompt", "completion", "input", "output", "request", "image", "input_cache_read", "input_cache_reads", "input_cache_write", "input_cache_writes"}
        kinds = item.get("output_modalities") or item.get("architecture", {}).get("output_modalities") or ["text"]
        if not table or not known >= table.keys() or Decimal(table.get("request", 0)) or Decimal(table.get("image", 0)) > Decimal(table["prompt"]):
            continue
        context = item.get("context_length") or (item.get("context_window") or {}).get("context_length")
        if "-reranker-" in item["id"] and provider == "jina":
            # Its documentation leaves out the first part of the name.
            for name in (item["id"], item["id"].split("/")[-1]):
                embedding(models, name, context, per_token(table["prompt"]))
        elif kinds == ["embeddings"]:
            embedding(models, item["id"], context, per_token(table["prompt"]))
        elif kinds == ["text"]:
            # Their makers charge more for longer prompts, and these lists don't say what happens then.
            if re.search(r"gpt-5\.[4-9]|gpt-6|gemini-.*pro|grok-4", item["id"]):
                context = min(context or 0, 200_000)
            most = item.get(output) or (item.get("context_window") or {}).get(output)
            add(models, item["id"], context, most, {
                "input": per_token(table["prompt"]), "output": per_token(table["completion"]),
                "cache_read": per_token(reads), "cache_write": per_token(writes),
            })
    need(len(models) >= least, f"{provider} lists too few models")
    return models, []


def per_million_list(provider, least):
    """Chutes and Public AI, whose prices are dollars per million tokens."""
    models = {}
    for item in listing(provider):
        table = item["pricing"]
        add(models, item["id"], item.get("context_length"), item.get("max_output_length") or item.get("max_output_tokens"), {
            "input": exact(table.get("prompt", table.get("input"))),
            "output": exact(table.get("completion", table.get("output"))),
            "cache_read": exact(table.get("input_cache_read")),
        })
    need(len(models) >= least, f"{provider} lists too few models")
    return models, []


def aihubmix():
    models = {}
    known = {"input", "output", "cache_read", "cache_write"}
    for item in listing("aihubmix"):
        table = dict(item.get("pricing") or {})
        tiers = table.pop("tiers", [])
        # `auto` and its kind go to a model of AIHubMix's choice. The list has room for one higher tier.
        # Those that search by themselves charge for it.
        if not known >= table.keys() or item["model_id"].startswith("auto") or item["model_id"].endswith("-search") or len(tiers) > 1:
            continue
        name, kinds = item["model_id"], item["types"]
        rates = {rate: exact(value) for rate, value in table.items()}
        long, above = None, None
        if tiers:
            start = tiers[0]["tier"]
            if start["type"] != "context" or not known | {"tier"} >= tiers[0].keys():
                continue
            long, above = {rate: exact(tiers[0].get(rate)) for rate in table}, start["size"]
        if kinds == "embedding":
            embedding(models, name, item["context_length"], rates.get("input"))
        elif kinds == "llm" and item["output_modalities"] == "text" and "chat_completions" in item["endpoints"]:
            add(models, name, item["context_length"], item["max_output"], rates, long, above)
    need(len(models) >= 100, "AIHubMix lists too few models")
    return models, []


def morph():
    models = {}
    for item in listing("morph"):
        text, reply = item["input_modalities"], item["output_modalities"]
        if [kind["type"] for kind in reply] != ["text"] or text[0]["type"] != "text":
            continue
        charges = {part["type"]: part for kind in [*text, *reply] for part in kind.get("pricing", [])}
        known = {"prompt": "input", "completion": "output", "cached_prompt": "cache_read", "cache_write": "cache_write"}
        if not known.keys() >= charges.keys() or any(part["unit"] != "token" for part in charges.values()):
            continue
        context = text[0]["supported_inputs"]["max_context_length"]["value"]
        add(models, item["id"], context, reply[0]["max_length"]["value"],
            {known[name]: per_token(part["cost_usd"]) for name, part in charges.items()})
    need(models, "Morph lists no prices")
    return models, []


def nanogpt():
    """Dollars per million, but the other rates per thousand."""
    models = {}
    names = {
        "input": "inputPer1kTokens", "output": "outputPer1kTokens", "cache_read": "cacheReadInputPer1kTokens",
        "cache_write": "cacheWriteInputPer1kTokens", "cache_write_1h": "cacheWriteInputPer1kTokens1h",
    }
    known = {"prompt", "completion", "currency", "unit", "highContextThresholdTokens"}
    known |= {name + tail for name in names.values() for tail in ("", "Above200k")}
    for item in listing("nanogpt"):
        table = item["pricing"]
        need((table["currency"], table["unit"]) == ("USD", "per_million_tokens"), "NanoGPT has another unit")
        # The list has room for one higher tier. A route of NanoGPT's choice has no fixed price.
        if not known >= table.keys() or item["id"].startswith(("auto-model", "perplexity/", "hyperresearch/")):
            continue
        rates = {rate: exact(table.get(name), 1000) for rate, name in names.items()}
        rates |= {"input": exact(table["prompt"]), "output": exact(table["completion"])}
        above = table.get("highContextThresholdTokens")
        long = {rate: exact(table.get(name + "Above200k"), 1000) for rate, name in names.items()} if above else None
        add(models, item["id"], item["context_length"], item["max_output_tokens"], rates, long, above)
    need(len(models) >= 100, "NanoGPT lists too few models")
    return models, []


def requesty():
    models = {}
    fields = {"input": "input_price", "output": "output_price", "cache_read": "cached_price", "cache_write": "caching_price"}
    for item in listing("requesty"):
        tiers = [{rate: per_token(tier.get(name)) for rate, name in fields.items()} for tier in item["pricing"]]
        starts = [tier["prompt_tokens_threshold"] for tier in item["pricing"]]
        # Perplexity's models search, and charge for it, without being asked to.
        if len(tiers) > 2 or starts[0] or item["supports_image_generation"] or item["id"].startswith("perplexity/"):
            continue
        long = (tiers[1], starts[1]) if len(tiers) == 2 else ()
        add(models, item["id"], item["context_window"], item["max_output_tokens"], tiers[0], *long)
    need(len(models) >= 100, "Requesty lists too few models")
    return models, []


def venice():
    models = {}
    names = {"input": "input", "output": "output", "cache_read": "cache_input", "cache_write": "cache_write", "cache_write_1h": "cache_write_1h"}
    for item in listing("venice"):
        about = item["model_spec"]
        table = about["pricing"]
        if item["type"] != "text" or not {*names.values(), "extended"} >= table.keys():
            continue
        rates, long = (
            {rate: exact(of[name]["usd"]) for rate, name in names.items() if name in of}
            for of in (table, table.get("extended", {}))
        )
        above = table["extended"]["context_token_threshold"] if long else None
        add(models, item["id"], about["availableContextTokens"], about.get("maxCompletionTokens"), rates, long or None, above)
    need(len(models) >= 30, "Venice lists too few models")
    return models, []


def wandb():
    """The prices are under a model's title, and its documentation has the name for the API."""
    page = re.sub(r"\s*(?:<[^>]*>\s*)+", "|", re.sub(r"<(script|style).*?</\1>", "", fetch(WANDB), flags=re.S))
    found = re.findall(r"\|Model\|([^|]+)\|Input tokens\|([^|]+)\|Output tokens\|([^|]+)\|Cache hit\|([^|]+)", page)
    rates = {html.unescape(title).strip(): [micros(value) for value in values] for title, *values in found}
    models = {}
    for cells in markdown_rows(fetch(WANDB_MODELS)):
        if len(cells) >= 4 and cells[0] in rates and cells[1].startswith("`"):
            # "131k" is 131,072 tokens.
            context = size(cells[3], 1024)
            add(models, cells[1].strip("`"), context, context, dict(zip(["input", "output", "cache_read"], rates[cells[0]])))
    need(len(models) >= 10, "Weights & Biases' price page or model list changed")
    return models, []


def huggingface():
    """Only `model:host`, because a model alone goes to a host of Hugging Face's choice."""
    models = {}
    for item in listing("huggingface"):
        for host in item["providers"]:
            table = host.get("pricing") or {}
            if host["status"] != "live" or not {"input", "output", "input_cache_read", "input_cache_write"} >= table.keys():
                continue
            add(models, f"{item['id']}:{host['provider']}", host.get("context_length"), host.get("max_completion_tokens"), {
                "input": exact(table.get("input")), "output": exact(table.get("output")),
                "cache_read": exact(table.get("input_cache_read")), "cache_write": exact(table.get("input_cache_write")),
            })
    need(len(models) >= 100, "Hugging Face lists too few models")
    return models, []


# Faster tiers, regions and searches cost more, but only for requests that ask for them.
VERCEL_RATES = {
    "input", "output", "input_cache_read", "input_cache_write", "input_tiers", "output_tiers",
    "input_cache_read_tiers", "input_cache_write_tiers", "web_search", "maps_search", "regional",
    "service_tiers", "fast", "audio_input_token_cost", "varies_by_provider",
}


def vercel():
    models = {}
    fields = {"input": "input", "output": "output", "cache_read": "input_cache_read", "cache_write": "input_cache_write"}
    for item in listing("vercel"):
        table = item.get("pricing") or {}
        # Perplexity's own models search, and charge for it, without being asked to.
        if (
            table.get("varies_by_provider") or not VERCEL_RATES >= table.keys()
            or item["id"].startswith("perplexity/") or item["id"].endswith("-batch")
            # Several models read the prompt and answer, which no limit on one reply bounds.
            or "multi-agent" in item["id"]
        ):
            continue
        if item["type"] == "embedding":
            embedding(models, item["id"], item["context_window"] or 8_192, per_token(table.get("input")))
        elif item["type"] == "language":
            starts = {tier.get("min", 0) for of in fields.values() for tier in table.get(of + "_tiers", [])} - {0}
            if len(starts) > 1:
                continue
            short = {rate: per_token(table.get(of)) for rate, of in fields.items()}
            long = None
            if starts:
                last = {rate: table.get(of + "_tiers", [{}])[-1].get("cost") for rate, of in fields.items()}
                long = {rate: per_token(cost) if cost else short[rate] for rate, cost in last.items()}
            add(models, item["id"], item["context_window"], item["max_tokens"], short, long, starts and min(starts) - 1)
    need(len(models) >= 100, "Vercel lists too few models")
    return models, []


# The others show their prices in their documentation.


def documentation(provider):
    return fetch(SOURCES[provider])


def last_price(cell):
    """The price now, where a crossed-out one comes first."""
    return micros(cell.split("~~")[-1])


def together():
    models = {}
    for cells in markdown_rows(fetch(TOGETHER)):
        # The table for batches is the same without a cached price.
        if len(cells) == 10 and cells[3].isdecimal():
            rates = dict(zip(["input", "cache_read", "output"], map(micros, cells[4:7])))
            add(models, cells[2], int(cells[3]), None, rates)
    need(len(models) >= 8, "Together's model table moved")
    return models, []


def fireworks():
    rows = {}
    for cells in markdown_rows(fetch(FIREWORKS)):
        found = re.match(r"\[(.+)\]\(https://app\.fireworks\.ai/models/fireworks/([a-z0-9.-]+)\)", cells[0])
        rates = [micros(part) for part in cells[1].split("/")] if len(cells) > 1 else []
        # The first row of a model has the price of a request without options.
        if found and found[2] not in rows and len(rates) == 3:
            need(not re.search(r"\(US\)|(Fast|Flex)$", found[1]), "Fireworks' tiers moved")
            rows[found[2]] = dict(zip(["input", "cache_read", "output"], rates))
    need(len(rows) >= 8, "Fireworks' price table moved")
    models = {}
    for name, page in zip(rows, fetch_all([f"https://fireworks.ai/models/fireworks/{name}" for name in rows], optional=True)):
        context = re.search(r"Context Length(?:<[^>]*>)+([0-9]+k) tokens", re.sub(r"<!--.*?-->", "", page))
        if context:
            add(models, "accounts/fireworks/models/" + name, size(context[1]), None, rows[name])
    need(len(models) >= 8, "Fireworks' model pages changed")
    return models, []


def perplexity():
    page = re.sub(r"^> ", "", documentation("perplexity"), flags=re.M)
    writes = re.search(r"\*\*Cache writes\*\* .*? billed once, at 1\.25 times the input rate, on Anthropic models and on (.*?)\. On `(amazon/[^`]+)`, cache writes are billed at 1\.25", page)
    need(writes, "Perplexity's cache write rates moved")
    written = [name.replace("*", "") for name in re.findall(r"`([^`]+)`", writes[1])] + ["anthropic/", writes[2]]
    models = {}
    for cells in markdown_rows(page):
        name = re.fullmatch(r"`([a-z]+/[^`]+)`", cells[0])
        if not name or len(cells) != 7 or name[1] == "perplexity/auto":
            continue
        tiers = [re.findall(r"([0-9.]+) \(\\?([<>≤≥])([0-9]+)k\)", cell) for cell in cells[4:]]
        short, long, above = [micros("$" + cell) for cell in cells[4:]], None, None
        if any(tiers):
            need(all(len(tier) == 2 and tier[0][1] in "<≤" for tier in tiers), f"new tiers for {name[1]}")
            long = [micros("$" + tier[1][0]) for tier in tiers]
            above = int(tiers[0][0][2]) * 1_000 - (tiers[0][0][1] == "<")
        order = ["input", "output", "cache_read"]
        table = [dict(zip(order, values)) if values else None for values in (short, long)]
        if name[1].startswith(tuple(written)):
            for rates in filter(None, table):
                rates["cache_write"] = rates["input"] * 5 // 4
        add(models, name[1], number(cells[2]), number(cells[3]), *table, above)
    need(len(models) >= 15, "Perplexity's model tables moved")
    return models, []


# xAI's page has one price per model. These are what its answers said that each second cost, on
# 2026-12-27. They go when the page no longer names the model.
XAI_VIDEOS = {
    "grok-imagine-video": ({"480p": 50_000, "720p": 70_000}, 2_000),
    "grok-imagine-video-1.5": ({"480p": 80_000, "720p": 140_000, "1080p": 250_000}, 10_000),
    "grok-imagine-video-1.5-lite": ({"480p": 20_000, "720p": 30_000, "1080p": 140_000}, 10_000),
}


def xai():
    rows = {}
    for cells in markdown_rows(fetch(XAI + "models.md")):
        found = re.fullmatch(r"(grok-[a-z0-9.-]+) \((<|≥) ([0-9]+)k prompt tokens\)", cells[0])
        # Its multi-agent model runs several models for one request.
        if found and "multi-agent" not in found[1]:
            rates = dict(zip(["input", "cache_read", "output"], map(micros, cells[2:])))
            rows.setdefault(found[1], {})[found[2]] = (rates, int(found[3]) * 1_000 - 1)
    need(rows and all(len(tiers) == 2 for tiers in rows.values()), "xAI's price table moved")
    models = {}
    for name, page in zip(rows, fetch_all([f"{XAI}models/{name}.md" for name in rows])):
        context = re.search(r"\*\*Context window:\*\* ([0-9,]+) tokens", page)
        need(context, f"xAI's page for {name} changed")
        aliases = re.search(r"\*\*Aliases:\*\* (.*)", page)
        for name_id in [name, *re.findall(r"`([^`]+)`", aliases[1] if aliases else "")]:
            add(models, name_id, number(context[1]), None, rows[name]["<"][0], *rows[name]["≥"])
    listed = fetch(XAI + "models.md")
    for name, (seconds, picture) in XAI_VIDEOS.items():
        if re.search(rf"\b{re.escape(name)}(?![\w.-])", listed):
            media = {"micros_per_video_second": dict(seconds), "micros_per_video_picture": picture}
            models[name] = media_model(media)
    return models, []


def zai():
    limits = {cells[0]: cells[2] for cells in markdown_rows(fetch(ZAI + "overview/concept-param.md")) if len(cells) == 3}
    rows = {}
    for cells in markdown_rows(re.sub(r"^> ", "", documentation("zai"), flags=re.M)):
        name = cells[0].lower()
        if len(cells) == 5 and limits.get(name, "").isdecimal():
            rows[name] = {"input": micros(cells[1]), "cache_read": micros(cells[2]), "output": micros(cells[4])}
    guides = dict(re.findall(r"\((https://docs\.z\.ai/guides/[a-z]+/(glm-[a-z0-9.-]+)\.md)\)", fetch("https://docs.z.ai/llms.txt")))
    guides = {name: url for url, name in guides.items() if name in rows}
    models = {}
    for name, page in zip(guides, fetch_all(guides.values(), optional=True)):
        context = re.search(r"\b([0-9]+[KM])[ -]token context|Context Length\s*>\s*>\s*([0-9]+[KM])", page, re.I)
        if context:
            add(models, name, size(context[1] or context[2]), int(limits[name]), rows[name])
    need(len(models) >= 3, "Z.ai's price or model pages moved")
    return models, []


def minimax():
    limits = {}
    for table in html_tables(fetch(MINIMAX + "guides/text-models-matrix.md")):
        for row in table:
            most = re.search(r"Max ([0-9]+K)", row[3]) if len(row) == 5 else None
            if most:
                limits[row[0].strip("`")] = (size(row[2]), size(most[1], 1_000))
    models = {}
    for cells in markdown_rows(documentation("minimax")):
        # The list has room for one price, so the one for peak hours.
        name = re.fullmatch(r"\*\*([A-Za-z0-9.-]+)\*\*( \(Peak\))?", cells[0])
        if name and len(cells) == 4 and name[1] in limits:
            rates = dict(zip(["input", "output", "cache_read"], map(last_price, cells[1:])))
            add(models, name[1], *limits[name[1]], rates)
    need(len(models) >= 2, "MiniMax's price table moved")
    return models, []


def cloudflare():
    rows = {}
    for cells in markdown_rows(fetch(CLOUDFLARE + "platform/pricing/index.md")):
        found = dict(
            (kind, micros("$" + price))
            for price, kind in re.findall(r"\$([0-9.]+) per M (input|cached input|output) tokens", cells[1] if len(cells) == 3 else "")
        )
        if cells[0].startswith("@cf/") and "input" in found:
            rows[cells[0]] = found
    models = {}
    pages = fetch_all([f"{CLOUDFLARE}models/{name.split('/')[-1]}/index.md" for name in rows], optional=True)
    for (name, rates), page in zip(rows.items(), pages):
        context = re.search(r"^\| Context Window .*\| ([0-9,]+) tokens \|", page, re.M)
        if not context:
            continue
        if "output" in rates:
            table = {"input": rates["input"], "output": rates["output"], "cache_read": rates.get("cached input")}
            add(models, name, number(context[1]), None, table)
        elif re.search(r"^description:.*embedding|Text Embeddings", page, re.M | re.I):
            embedding(models, name, number(context[1]), rates["input"])
    need(len(models) >= 15, "Cloudflare's price table or model pages moved")
    return models, []


def baseten():
    def same(name):
        return re.sub(r"[ -]", "", name.lower())

    limits = {}
    for cells in markdown_rows(fetch(BASETEN)):
        slug_ = re.fullmatch(r"`([^`]+/[^`]+)`", cells[1]) if len(cells) == 4 else None
        if slug_:
            # Rounded to thousands. One more covers what was cut off.
            limits[same(cells[0])] = (slug_[1], (int(cells[2][:-1]) + 1) * 1_000, size(cells[3], 1_000))
    # Other tables have the same models at the price of training them.
    page = documentation("baseten").partition('aria-label="Token pricing')[2].partition("aria-label=")[0]
    models = {}
    for row in re.findall(r'<div role="rowheader".*?(?=<div role="row"|$)', page, flags=re.S):
        cells = re.findall(r"</span><span[^>]*>([^<]+)</span>", row)[:4]
        if len(cells) == 4 and same(cells[0]) in limits:
            rates = dict(zip(["input", "cache_read", "output"], map(micros, cells[1:])))
            name, context, output = limits[same(cells[0])]
            add(models, name, context, output, rates)
    need(len(models) >= 5, "Baseten's price or model table moved")
    return models, []


def inception():
    models = {}
    for cells in markdown_rows(documentation("inception")):
        name = re.fullmatch(r"\*\*(Mercury [0-9.]+)\*\*", cells[0])
        if name and "v1/chat/completions" in cells[4]:
            rates = dict(zip(["input", "cache_read", "output"], map(last_price, cells[1:4])))
            add(models, slug_id(name[1]), size(cells[5].split(":")[1]), number(cells[6]), rates)
    need(models, "Inception's model table moved")
    return models, []


def slug_id(name):
    return name.lower().replace(" ", "-")


def stepfun():
    text = re.sub(r"<(script|style).*?</\1>", "", fetch(STEPFUN + "guides/models/overview"), flags=re.S)
    text = re.sub(r"\s*\|[|\s]*", "|", html.unescape(re.sub(r"<[^>]+>", "|", text)))
    contexts = {slug_id(name): size(context) for name, context in re.findall(r"\|([^|]+)\|[^|]+\|Max context\|([0-9]+[KM])\|", text)}
    models = {}
    for table in html_tables(documentation("stepfun")):
        if not table or table[0][-3:] != ["Input (cache miss)", "Input (cache hit)", "Output"]:
            continue
        for row in table[1:]:
            if row[0] in contexts and "Off-peak" not in row:
                rates = dict(zip(["input", "cache_read", "output"], map(micros, row[-3:])))
                add(models, row[0], contexts[row[0]], None, rates)
    need(len(models) >= 2, "StepFun's price table or model overview moved")
    return models, []


def moonshot():
    # The tables are in the page's script.
    page = documentation("moonshot")
    contexts = {name.lower(): number(size_) for name, size_ in re.findall(r"All (K[0-9]) series models support a ([0-9,]+)-token context", page)}
    later = re.findall(r"children:`(kimi-[a-z0-9.-]+)`\}\),` isn’t available", page)
    price = r",`(\$[0-9.]+) / MTok`"
    models = {}
    for name, *cells in re.findall(r"children:`(kimi-(?:k[0-9])[a-z0-9.-]*)`\}\)" + price * 5, page):
        rates = dict(zip(["input", "output", "cache_read", "cache_write", "cache_write_1h"], map(micros, cells)))
        if name not in later:
            add(models, name, contexts.get(name[5:7]), None, rates)
    need(models, "Moonshot's price table moved")
    return models, []


def deepseek():
    # Prices are half as high outside peak hours. The list has room for one, so the higher.
    names, limits, rates, kind = [], {}, {}, None
    for row in next(html_tables(documentation("deepseek"))):
        if row[0] == "MODEL":
            names = [re.sub(r" \(\d\)$", "", name) for name in row[1:]]
        if row[0] in ("CONTEXT LENGTH", "MAX OUTPUT"):
            limits[row[0]] = row[1]
        kind = next((cell for cell in row if "TOKENS" in cell), kind)
        if "PEAK" in row:
            rates[kind] = [micros(cell) for cell in row[-len(names):]]
    order = {"cache_read": "1M INPUT TOKENS (CACHE HIT)", "input": "1M INPUT TOKENS (CACHE MISS)", "output": "1M OUTPUT TOKENS"}
    need(names and len(limits) == 2 and set(order.values()) <= rates.keys(), "DeepSeek's price table moved")
    models = {}
    for index, name in enumerate(names):
        table = {rate: rates[of][index] for rate, of in order.items()}
        add(models, name, size(limits["CONTEXT LENGTH"]), size(limits["MAX OUTPUT"], 1_000), table)
    need(models, "DeepSeek lists no prices")
    return models, []


# The models whose `max_completion_tokens` covers the reasoning too, which a budget depends on:
# https://www.alibabacloud.com/help/en/model-studio/qwen-api-via-openai-chat-completions
DASHSCOPE_BOUNDED = re.compile(r"qwen4-|qwen3\.[5-9]-(plus|flash)|qwen3\.[7-9]-max|glm-5|deepseek-v4|kimi-k|MiniMax-M")


def dashscope():
    limits = {}
    for table in html_tables(fetch(DASHSCOPE + "text-generation-model")):
        header = table[0] if table else []
        if header[:2] != ["Model ID", "Context"]:
            continue
        for row in table[1:]:
            # Without a stated output limit, the default one could be more than a model accepts.
            if header[2] == "Maximum output":
                outputs = [size(part, 1_000) for part in re.findall(r"[0-9][0-9,]*k?", row[2], re.I)]
                limits[row[0]] = (size(row[1]), max(outputs))
    # Prices are for Singapore, whose endpoint is the default.
    rows, name = {}, None
    for table in html_tables(documentation("dashscope")):
        header = " ".join(table[0]) if table else ""
        for row in table if "Output unit price" in header else []:
            if len(row) > 2 and row[1] == "International":
                name = row[0].split()[0]
                tiers = []
                if name not in rows:
                    rows[name] = tiers
            elif not row or not re.match(r"[0-9]+K<Token", row[0]):
                name = None
            if name and any("$" in cell for cell in row):
                # A price can show a discount or off-peak hours after the full one.
                found = [micros(cell) for cell in row if "$" in cell]
                start = next((re.match(r"([0-9]+K?)<Token", cell) for cell in row if "<Token" in cell), None)
                tiers.append((size(start[1], 1_000) if start else 0, found[0], max(found[1:], default=None)))
    models = {}
    for name, tiers in rows.items():
        base = next((of for of in (name, re.sub(r"-\d{4}(-\d\d-\d\d)?$", "", name)) if of in limits), None)
        if not base or not DASHSCOPE_BOUNDED.match(name) or len(tiers) > 2:
            continue
        (_, text, reply), *more = tiers
        long = {"input": more[0][1], "output": more[0][2]} if more else None
        add(models, name, *limits[base], {"input": text, "output": reply}, long, more[0][0] if more else None)
    need(len(models) >= 4, "Alibaba Cloud's price or model tables moved")
    return models, []


def page_data(page):
    """The data that a Next.js page carries for its scripts, as one text."""
    parts = re.findall(r'self\.__next_f\.push\(\[1,"((?:[^"\\]|\\.)*)"\]\)', page)
    return "".join(json.loads(f'"{part}"') for part in parts)


def objects(text, start):
    for found in re.finditer(start, text):
        try:
            yield json.JSONDecoder().raw_decode(text, found.start())[0]
        except ValueError:  # Cut by a reference to another part.
            continue


def mistral(today):
    cards = {}
    for card in objects(page_data(documentation("mistral")), r'\{"id":\d+,"slug":"'):
        if card.get("modelIds") and card["status"] != "retired" and (card["retiredAt"] or "9") > today:
            cards[card["slug"]] = card
    models = {}
    # An alias can still be on the card of an older model. The current one counts.
    for card in sorted(cards.values(), key=lambda card: card["status"] != "deprecated"):
        rates = {}
        for price in card["pricing"]:
            rates[{"inputCached": "cache_read"}.get(price["direction"], price["direction"])] = exact(price["priceUsd"])
        if card.get("catalogGroup") == "ocr" and card["pricing"]:
            pages = {price["unit"]: micros(f"${price['priceUsd']}") // 1_000 for price in card["pricing"]}
            media = {"micros_per_page": pages.get("/1000 Pages"),
                     "micros_per_annotated_page": pages.get("/1000 Annotated Pages")}
            if media["micros_per_page"]:
                for name in card["modelIds"]:
                    models[name] = media_model({unit: price for unit, price in media.items() if price})
        if any(price["unit"] != "/M Tokens" for price in card["pricing"]) or not card["contextWindow"]:
            continue
        for name in card["modelIds"]:
            if card["outputs"] == ["embeddings"]:
                embedding(models, name, card["contextWindow"], rates.get("input"))
            elif "text" in card["outputs"]:
                add(models, name, card["contextWindow"], card["maxOutputTokens"], rates)
    need(len(models) >= 10 and "mistral-large-latest" in models, "Mistral's model overview changed")
    return models, []


COHERE_NAMES = {
    "Command R": "command-r-08-2024", "Command R7B": "command-r7b-12-2024",
    "Embed 5 Pro": "embed-v5.0-pro", "Embed 5 Fast": "embed-v5.0-fast",
}


def cohere():
    limits = {}
    for cells in markdown_rows(fetch("https://docs.cohere.com/docs/models.md")):
        name = cells[0].strip("`")
        sizes = [cell for cell in cells[2:] if re.fullmatch(r"[0-9]+k", cell)]
        if sizes:
            limits[name] = (size(sizes[0]), size(sizes[1], 1_000) if len(sizes) > 1 else 1)
    data = page_data(documentation("cohere"))
    rows = {}
    for card in objects(data, r'\{"_key":"[^"]*","_type":"model"'):
        name = COHERE_NAMES.get(card["modelName"])
        if name and card["per"] == "1M tokens":
            for price in card["pricings"]:
                rows[name] = [exact(str(price.get(of) or "").strip("$")) for of in ("inputPrice", "outputPrice")]
    older = re.search(r"Command R\+ 08-2024 pricing is (\$[0-9.]+)/1M tokens for input and (\$[0-9.]+)/1M", data)
    if older:
        rows["command-r-plus-08-2024"] = [micros(older[1]), micros(older[2])]
    models = {}
    for name, (text, reply) in rows.items():
        if name not in limits:
            continue
        if name.startswith("embed"):
            embedding(models, name, limits[name][0], text)
        else:
            add(models, name, *limits[name], {"input": text, "output": reply})
    need(set(COHERE_NAMES.values()) <= models.keys(), "Cohere's prices or model table moved")
    return models | cohere_rerank(), []


def gemini_prices(cell):
    """Yields (first day or "", long, micros) for each price of text in a cell of Google's table."""
    for price, about in re.findall(r"\$([0-9.]+)([^$]*)", cell):
        if "per hour" in about or re.search(r"\(\s*audio|per image|per second", about):
            continue
        since = re.search(r"starting ([A-Z][a-z]+ \d+, \d{4})", about)
        yield since and day(since[1]) or "", bool(re.search(r"> ?200k", about)), micros("$" + price)


def gemini_api(today):
    page = fetch(GEMINI_API + "pricing.md.txt")
    write_day = re.search(r"Starting ([A-Z][a-z]+ \d+, \d{4}), cache writes on all Gemini 4 models cost 1\.25x", page)
    models = {}
    names = {}
    for section in re.split(r"^## ", page, flags=re.M)[1:]:
        found = re.findall(r"\[`(gemini-[a-z0-9.-]+)`\]", section.split("Standard")[0])
        table = next(html_tables(section), None)
        skip = re.search(r"live|image|tts|transcribe|audio|banana|decision|omni|robotics|computer", " ".join(found))
        if found and table and not skip:
            names.update((name, table) for name in found)
    pages = fetch_all([f"{GEMINI_API}models/{name}.md.txt" for name in names], optional=True)
    for (name, table), about in zip(names.items(), pages):
        context = re.search(r"\*\*(?:Input token limit|Context window[^*]*)\*\*\s*([0-9,]+)", about)
        output = re.search(r"\*\*(?:Output token limit|Max output)\*\*\s*([0-9,]+)", about)
        rows = {row[0].split(" (")[0]: row[-1] for row in table if len(row) == 3}
        if "embedding" in name:
            text = rows.get("Text input price") or rows.get("Input price")
            if text and context:
                embedding(models, name, number(context[1]), micros(text))
            continue
        starts = collections.defaultdict(dict)
        kinds = {"Input price": "input", "Output price": "output", "Context caching price": "cache_read"}
        for label, rate in kinds.items():
            for since, long, value in gemini_prices(rows.get(label, "")):
                short = starts[since].get(rate, (value, value))[0]
                starts[since][rate] = (short, value) if long else (value, value)
        for since, rates in starts.items():
            for rate, both in starts[""].items():
                rates.setdefault(rate, both)
            # Its fourth generation includes models without a number in their name.
            if write_day and "input" in rates and re.match(r"gemini-(4|[a-z])", name):
                rates["cache_write"] = tuple(value * 5 // 4 for value in rates["input"])
        timeline = gemini_timeline(starts, write_day and day(write_day[1]), today)
        now = [table for since, table in timeline if since <= today]
        if now and context:
            changes = [{"from": since, "prices": table} for since, table in timeline if since > today]
            most = number(output[1]) if output else 65_536
            models[name] = model(number(context[1]), most, now[-1], changes)
    need(len(models) >= 8, "Google's Gemini API price page changed")
    return models | gemini_images(page), []


def gemini_images(page):
    """The models that make images. A picture's tokens follow from its price."""
    found = {}
    for section in re.split(r"^## ", page, flags=re.M)[1:]:
        names = re.findall(r"\[`(gemini-[a-z0-9.-]*(?:image|banana)[a-z0-9.-]*)`\]", section.split("Standard")[0])
        table = next(html_tables(section), None)
        if not names or not table:
            continue
        rows = {row[0].split(" (")[0]: row[-1] for row in table if len(row) == 3}
        text = re.search(r"\$([0-9.]+) \([^)]*text", rows.get("Input price", ""))
        written = re.search(r"\$([0-9.]+) \(text and thinking\)", rows.get("Output price", ""))
        drawn = re.search(r"\$([0-9.]+) \(images\)", rows.get("Output price", ""))
        each = re.findall(r"\$([0-9.]+) per ([0-9.]+K(?:/[0-9.]+K)*) (?:resolution )?image", rows.get("Output price", ""))
        if not (text and written and drawn and each):
            continue
        tokens = {}
        for price, sizes in each:
            for size in sizes.split("/"):
                # The prices are rounded, and this is the most that a picture may take.
                tokens["512" if size == "0.5K" else size] = round(float(price) / float(drawn[1]) * 1_020_000)
        for name in names:
            about = fetch_optional(f"{GEMINI_API}models/{name}.md.txt")
            context = re.search(r"\*\*Input token limit\*\*\s*([0-9,]+)", about)
            output = re.search(r"\*\*Output token limit\*\*\s*([0-9,]+)", about)
            if context and output:
                rates = prices({"input": micros("$" + text[1]), "output": micros("$" + written[1])})
                rates["media"] = {
                    "image_input_micros_per_million": micros("$" + text[1]),
                    "image_output_micros_per_million": micros("$" + drawn[1]),
                    "image_output_tokens": tokens,
                }
                found[name] = model(number(context[1]), number(output[1]), rates)
    return found


# Commands


def collect(today):
    """Reads every source. Returns the providers that could be read and the errors of the rest."""
    readers = {
        "openai": openai, "anthropic": anthropic, "azure": lambda: azure(today), "bedrock": bedrock,
        "vertex": lambda: vertex(today), "groq": groq, "openrouter": openrouter,
        "baseten": baseten, "cerebras": cerebras, "cloudflare": cloudflare, "cohere": cohere,
        "dashscope": dashscope, "deepinfra": deepinfra, "deepseek": deepseek, "fireworks": fireworks,
        "friendli": lambda: openrouter_style("friendli"), "gemini": lambda: gemini_api(today),
        "huggingface": huggingface, "inception": inception, "minimax": minimax,
        "mistral": lambda: mistral(today), "moonshot": moonshot, "novita": novita,
        "perplexity": perplexity, "sambanova": lambda: openrouter_style("sambanova"),
        "stepfun": stepfun, "together": together, "vercel": vercel, "xai": xai, "zai": zai,
        "aihubmix": aihubmix, "chutes": lambda: per_million_list("chutes", 10),
        "featherless": lambda: per_token_list("featherless", 10, "max_completion_tokens"),
        "inference_net": lambda: per_token_list("inference_net", 20, "max_completion_tokens"),
        "jina": lambda: per_token_list("jina", 5, "max_output_length"), "morph": morph, "nanogpt": nanogpt,
        "nous": lambda: openrouter(LISTINGS["nous"]),
        "ovhcloud": lambda: per_token_list("ovhcloud", 5, "max_completion_tokens"),
        "poe": lambda: per_token_list("poe", 40, "max_output_tokens"),
        "publicai": lambda: per_million_list("publicai", 3), "requesty": requesty,
        "synthetic": lambda: per_token_list("synthetic", 5, "max_output_length"),
        "venice": venice, "wandb": wandb,
        "assemblyai": assemblyai, "databricks": databricks, "deepgram": deepgram, "elevenlabs": elevenlabs, "voyage": voyage,
        "fal": fal, "recraft": recraft, "replicate": replicate, "watsonx": watsonx,
        "black_forest_labs": black_forest_labs,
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


def for_format_2(data):
    """What gateways before 1.4 can read: everything but videos and documents."""
    data = {**copy.deepcopy(data), "format": 2}
    for provider, entry in list(data["providers"].items()):
        entry["models"] = {
            name: listed for name, listed in entry["models"].items()
            if not {"micros_per_video_second", "micros_per_page"} & listed["prices"].get("media", {}).keys()
        }
        if not entry["models"]:
            del data["providers"][provider]
    return data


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
    write(out.with_name("v3.json"), data)
    write(out.with_name("v2.json"), for_format_2(data))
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
