---
title: Clients and APIs
description: Which APIs RelayOrb serves, how Claude Code, Codex and the OpenAI and Anthropic SDKs use any model, and what is refused.
---
RelayOrb serves the OpenAI, Anthropic and Gemini APIs on the same address. A client can use any model through the API it already speaks. RelayOrb translates when the provider speaks another one.

| Endpoint | For |
|---|---|
| `/v1/chat/completions` | OpenAI SDKs and most tools, with every text model |
| `/v1/responses` | Codex and OpenAI SDKs, with every text model |
| `/v1/messages`, `/v1/messages/count_tokens` | Claude Code and Anthropic SDKs, with every text model |
| `/v1/completions` | Older tools that send a text, with every text model |
| `/v1beta/models/…:generateContent`, `:streamGenerateContent`, `:countTokens` | Gemini CLI and Google's SDKs, with every text model |
| `/v1/realtime` | [Voice conversations](#realtime) over a WebSocket, with OpenAI and Azure |
| `/v1/embeddings` | Embedding models |
| `/v1/moderations` | OpenAI's check of a text, which is free |
| `/v1/vector_stores` | [Vector stores](#vector-stores) for file search |
| `/v1/images/generations`, `/v1/images/edits` | Making and changing images |
| `/v1/videos` | [Making videos](#videos) |
| `/v1/audio/speech` | Text to speech |
| `/v1/audio/transcriptions`, `/v1/audio/translations` | Speech to text |
| `/v1/rerank`, `/v2/rerank` | Cohere's reranking API |
| `/v1/search` | [Web search](/docs/tools#web) without a model |
| `/v1/files`, `/v1/batches` | OpenAI's batch API |
| `/v1/messages/batches` | Anthropic's batch API |
| `/v1/models` | The models the key may use, with their limits and prices. `/v1/models/MODEL` has one of them, and `/v1/model/info` has all in dollars per token |

Send the key as `Authorization: Bearer`, `x-api-key`, `api-key` or `x-goog-api-key`. Base URLs are `http://127.0.0.1:8787/v1` for OpenAI SDKs and `http://127.0.0.1:8787` for Anthropic SDKs.

## Speech, images and embeddings {#media}

The endpoints for these are OpenAI's, whichever provider answers. OpenAI's SDKs work with all of them:

| For | Providers |
|---|---|
| Images | OpenAI, Azure, [fal](/docs/providers/fal), [Recraft](/docs/providers/recraft), [Replicate](/docs/providers/replicate), [Black Forest Labs](/docs/providers/black_forest_labs). Google's image models on Gemini and Vertex AI are in beta |
| [Videos](#videos) | [xAI](/docs/providers/xai), [fal](/docs/providers/fal), [Google](/docs/providers/gemini) |
| Text to speech | OpenAI, Azure, [ElevenLabs](/docs/providers/elevenlabs), [Deepgram](/docs/providers/deepgram), [Groq](/docs/providers/groq) |
| Transcription, also as SRT and VTT subtitles (not with Groq) | OpenAI, Azure, [Deepgram](/docs/providers/deepgram), [ElevenLabs](/docs/providers/elevenlabs), [AssemblyAI](/docs/providers/assemblyai), [Groq](/docs/providers/groq) |
| Embeddings | OpenAI, Azure, [Voyage AI](/docs/providers/voyage), [Cohere](/docs/providers/cohere), [Mistral](/docs/providers/mistral), [watsonx.ai](/docs/providers/watsonx) and [others](/docs/providers) |
| [Reading documents](#ocr) (beta) | [Mistral](/docs/providers/mistral) |
| [Reranking](#rerank) | [Voyage AI](/docs/providers/voyage), [Cohere](/docs/providers/cohere), [watsonx.ai](/docs/providers/watsonx). Amazon Bedrock, Google Cloud, [OpenRouter](/docs/providers/openrouter), [Jina](/docs/providers/jina) and [DeepInfra](/docs/providers/deepinfra) are in beta |

A request for something that a provider can't do is refused with the reason, or goes to the route's fallback.

### Reranking {#rerank}

`/v1/rerank` and `/v2/rerank` take Cohere's requests for every provider, with `query`, `documents`, `top_n` and `return_documents`:

```sh
curl http://127.0.0.1:8787/v1/rerank \
  -H "Authorization: Bearer $RELAYORB_KEY" -H "Content-Type: application/json" \
  -d '{"model":"rerank","query":"capital of Italy","documents":["Paris","Rome"],"top_n":1}'
```

For Bedrock and Google Cloud, name the model in a route, with the credentials that your other models there use. Only Bedrock's API keys don't work here, because Amazon doesn't take them for reranking, so leave `key_env` out and use AWS credentials:

```json
{
  "routes": {
    "rerank": {"provider": "bedrock", "region": "us-east-1", "model": "cohere.rerank-v3-5:0"},
    "rerank-google": {"provider": "vertex", "project": "my-project", "model": "semantic-ranker-default-005"}
  }
}
```

These two charge for each search of up to 100 documents. Bedrock doesn't say how many it billed, and counts long documents several times, so its cost here is an estimate from the length of the texts. It is marked as one, and you can [correct it](/docs/budgets#usage).

### PDFs and scans as text {#ocr}

`/v1/ocr` takes the requests of Mistral's OCR and answers with the text of each page as Markdown:

```sh
curl http://127.0.0.1:8787/v1/ocr \
  -H "Authorization: Bearer $RELAYORB_KEY" -H "Content-Type: application/json" \
  -d '{"model":"mistral/mistral-ocr-latest","pages":"0-4",
       "document":{"type":"document_url","document_url":"https://example.com/report.pdf"}}'
```

A document can also be inside the request, as `data:application/pdf;base64,...`. The price is for each page. Until the answer says how many there were, the budget holds the `pages` that you name, or 1,000 if you name none. So name them when a budget is small. A PNG, JPEG or WebP image counts as one page. It's in beta: the format is Mistral's, but we have not run it with a paid account yet.

## Model names {#models}

After `relayorb start`, OpenAI and Anthropic models have their usual names, such as `gpt-6-luna` and `claude-haiku-5-5`. Models from other providers have the provider in front, such as `groq/openai/gpt-oss-120b`. You can add [names of your own](/docs/configuration).

## Claude Code and Codex with a gateway elsewhere {#elsewhere}

```sh
export RELAYORB_KEY=YOUR_RELAYORB_KEY
relayorb claude --gateway https://ai.example.com
relayorb codex --gateway https://ai.example.com
```

If the gateway has no Claude or OpenAI models, they use the most capable one that your key allows. `--model NAME` chooses another.

## Claude Code by hand {#claude-code}

`relayorb claude` does this for you. To set it up yourself:

```sh
ANTHROPIC_BASE_URL=http://127.0.0.1:8787 ANTHROPIC_AUTH_TOKEN=YOUR_RELAYORB_KEY claude
```

If your Claude Code settings file sets another address or key, that one wins. `relayorb claude` handles this without changing the file.

## OpenCode {#opencode}

Put this into `opencode.json` in your project or `~/.config/opencode`, with the models that you want to choose from:

```json title="opencode.json"
{
  "$schema": "https://opencode.ai/config.json",
  "provider": {
    "relayorb": {
      "npm": "@ai-sdk/openai-compatible",
      "name": "RelayOrb",
      "options": { "baseURL": "http://127.0.0.1:8787/v1", "apiKey": "{env:RELAYORB_KEY}" },
      "models": { "gpt-6-luna": {}, "claude-haiku-5-5": {} }
    }
  }
}
```

```sh
RELAYORB_KEY=YOUR_RELAYORB_KEY opencode -m relayorb/claude-haiku-5-5
```

Tested with OpenCode 1.19 on OpenAI and Claude models, with tools.

## Editors and chat apps {#editors}

These take any server with OpenAI's API. The steps are from each tool's documentation:

| Tool | Where | What to enter |
|---|---|---|
| Copilot in VS Code | **Chat: Manage Language Models**, **Add Models**, **Custom Endpoint** | Your key, **Chat Completions**, and in the file that opens a model with `"url": "http://127.0.0.1:8787/v1/chat/completions"` and `"toolCalling": true`. Suggestions while you type still come from Copilot |
| Copilot CLI | `~/.copilot/providers.json` | A provider with `"type": "openai"`, `"baseUrl": "http://127.0.0.1:8787/v1"` and your key, and the models by name |
| Zed | **agent: open settings**, **Add Provider**, OpenAI-compatible | `http://127.0.0.1:8787/v1`, your key and the model names |
| Cline | The gear icon, **OpenAI Compatible** | Base URL `http://127.0.0.1:8787/v1`, your key and a model |
| Open WebUI | **Settings**, **Connections**, **+** | `http://127.0.0.1:8787/v1` and your key. From Docker, use `host.docker.internal` in place of `127.0.0.1` |
| Claude Desktop | **Help**, **Troubleshooting**, **Enable Developer Mode**, then **Developer**, **Configure Third-Party Inference** | `http://127.0.0.1:8787` and your key |

## Gemini CLI and Google's SDKs {#gemini}

Gemini CLI asks for Google's own sign-in until its `~/.gemini/settings.json` says otherwise:

```json
{ "security": { "auth": { "selectedType": "gemini-api-key" } } }
```

```sh
GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:8787 GEMINI_API_KEY=YOUR_RELAYORB_KEY gemini -m claude-haiku-5-5
```

```python
client = genai.Client(api_key="YOUR_RELAYORB_KEY",
                      http_options={"base_url": "http://127.0.0.1:8787"})
```

Any text model works, with tools, images and streaming. Google Search, code execution and cached contents of the Gemini API are refused.

## Claude Code and Codex on other models {#any-model}

Claude Code works on models from OpenAI, Google, DeepSeek, xAI and others, and Codex works on Claude and others. Some things only exist at the original provider:

- **Claude Code's web search** needs a Claude model or a [search service](/docs/tools#web). Without either, start it with `--disallowedTools WebSearch`.
- **PDFs** inside a message work on Claude, OpenAI and Gemini models, in the format of any of their APIs. Other models refuse them.
- **Uploaded files**, containers and hosted MCP servers of the Messages API are refused on other providers.
- **Codex's web search** works on OpenAI. A search can read a lot, so RelayOrb reserves a full context window for it. When the budget is too short for that, it's left out of the request, and everything else works. Other models search with a [search service](/docs/tools#web), or go without.
- **Stored conversations** of the Responses API (`previous_response_id`) work on OpenAI and Azure, and on every other model once an admin [turns them on](#stored). RelayOrb can't see how long those at OpenAI are, so it reserves a full context window for them. `conversation` works only on OpenAI and Azure.
- **Token counts** for models outside Anthropic are high estimates.
- A small rate limit can stop an agent. Groq's free 8,000 tokens a minute isn't enough for Claude Code.

## Stored conversations {#stored}

With this in the config, `previous_response_id` works on Claude and every other text model:

```json
"stored_responses": { "days": 30 }
```

RelayOrb then keeps what is said, so that a client can send only what is new. It's off by default, because the texts are saved unencrypted in RelayOrb's database, as clients send and get them. Only the key that made a response can go on from it, read it with `GET /v1/responses/ID` and `/input_items`, or delete it. A request with `"store": false` leaves nothing behind. Each answer keeps the ones before it for as long as itself.

The model reads the whole conversation again each time, and that costs what it would if the client had sent it. Responses that OpenAI or Azure keep stay there.

`"background": true` works with the same setting, on every text model. The request returns at once, `GET /v1/responses/ID` says when it's done, and `POST /v1/responses/ID/cancel` stops it. If the gateway stops in the meantime, the response is marked as failed after a minute.

## Reasoning {#reasoning}

`reasoning_effort` works on every model that reasons. Chat answers have a summary of Claude's reasoning in `reasoning_content`, also in streams, and `usage.completion_tokens_details.reasoning_tokens` says how much there was.

## Settings that a model doesn't take {#left-out}

A field that a provider doesn't have is left out when that is harmless, such as `top_k`, `cache_control`, `seed`, `logit_bias` and the penalties on Claude, or `temperature` and `top_p` on the models that refuse them: Claude 4.7 and later, and OpenAI's reasoning models at some efforts. The answer's `x-relayorb-left-out` header names `temperature` and other settings that were left out. When a model turns out to refuse one, the usage list has two requests: `setting_refused`, which cost nothing, and the one that was answered. Anything that would change the answer or its price is refused with a message that says what to change.

## Settings that change the cost {#cost-settings}

- **`n`** reserves that many answers. Claude makes only one.
- **`service_tier`** can be `flex` or `priority` where the price is known. Elsewhere OpenAI is asked for its default tier. If OpenAI answers in another tier, that one's price counts.
- **`prediction`** reserves the model's whole output, because rejected predictions cost as much as answers.
- **`fallbacks`** in a request, a list of models, replaces those of the route. The key must be allowed to use them.

## What an answer cost {#cost}

The header `x-relayorb-cost-micros` has the cost in millionths of a dollar, over all attempts, with the tools and searches that RelayOrb ran for it. A stream can't have it in its headers, so a comment comes before the last event:

```txt
: x-relayorb-cost-micros: 1520
```

Google's SDKs can't read comments, so streams of the Gemini API have none. With `stream_options: {"include_usage": true}`, chat streams also have `usage.cost` in dollars. Copies for a [mirror](/docs/configuration#routing) have a row of their own in the usage list.

## Images, speech and other media {#media}

These use the same SDK calls as with OpenAI. Each is priced by what the provider charges for: tokens, images, characters, seconds or searches.

```python
image = client.images.generate(model="gpt-image-2", prompt="A lighthouse at dawn")
speech = client.audio.speech.create(model="gpt-4o-mini-tts", voice="alloy", input="Hello.")
text = client.audio.transcriptions.create(model="gpt-4o-transcribe", file=open("call.mp3", "rb"))
```

Chat can hear and speak too, with a model such as `gpt-audio`: send `input_audio` parts, and `modalities: ["text", "audio"]` for a spoken answer, also as a stream. Audio has its own price and counts against the budget by its length. Guardrails read text and not sound, so a key whose answers they check gets no spoken answers.

Limits: 25 MB of audio, 50 MB of images. A streamed image request makes one image. Links to audio files are refused, because their length can't be known in advance.

## Videos {#videos}

`/v1/videos` is OpenAI's API for videos. OpenAI turned its own video models off, and here the same SDK calls work with those of xAI, fal and Google:

```python
video = client.videos.create_and_poll(
    model="xai/grok-imagine-video-1.5", prompt="A lighthouse at dawn", seconds="4", size="1280x720"
)
client.videos.download_content(video.id).write_to_file("lighthouse.mp4")
```

| Field | Meaning |
|---|---|
| `seconds` | How long it is. 4 if you leave it out |
| `size` | Such as `1280x720`, `720x1280` or `1920x1080`. You can send `resolution` and `aspect_ratio` instead, such as `720p` and `9:16` |
| `input_reference` | A picture to begin with, as a file or as `{"image_url": "https://…"}` |

- The price of the whole video is held from the budget until it's done, also when the gateway restarts in between. A video that fails is free, unless the provider charges for it.
- Download it soon. Providers keep videos only for a while, and `/content` gets them from there.
- Only the key that began a video can see it. The prompt isn't kept.
- Google also charges for the prompt and for what the model thinks. If the route has prices for input and output, those count too.
- fal and Google are beta: they're tested against stand-ins, not with paid accounts. A model that isn't in the [price list](/prices) needs `micros_per_video_second` on its route, by resolution or as `any`:

```json
"kling": {
  "provider": "fal",
  "model": "fal-ai/kling-video/v3/standard/text-to-video",
  "prices": { "media": { "micros_per_video_second": { "any": 126000 } } }
}
```

## Voice conversations {#realtime}

`/v1/realtime?model=gpt-realtime-2.1` works like OpenAI's own, also from browsers with the `openai-insecure-api-key.` protocol. This part is beta: it is tested against a stand-in for OpenAI, not with a paid account.

RelayOrb always holds the most that the next answer can cost, a full context and a full answer, because the model may speak at any moment. For `gpt-realtime-2.1` that is over $6, so set `context_tokens` and `max_output_tokens` on the route to hold less. Each answer is settled when it ends. When the budget can't cover another, the last one finishes, the client gets an error with the code `over_budget`, and the connection closes.

With `context_tokens` on the route, OpenAI drops the oldest messages beyond three quarters of it. The rest is for instructions and tools. Transcripts of what the user says are refused, because they run another model. Calls over WebRTC and SIP don't go through RelayOrb.

## Vector stores and file search {#vector-stores}

Set `max_file_searches` on an OpenAI or Azure route to turn them on. Then upload files with purpose `assistants`, put them in a store, and give models the `file_search` tool, as with OpenAI. A key sees only its own files and stores.

Each search by a model costs $0.0025 and counts toward the budget. OpenAI also charges $0.10 a day for each GB stored after the first. Budgets don't include that. Instead, all stores of the account that were made through RelayOrb stay within 1 GB, which is free if nothing else is stored there. `vector_store_gb` raises it. A new file counts as eight times its size until its store was read after processing.

This part is beta: it is tested against a stand-in for OpenAI.

## Web fetch and code {#hosted-tools}

Claude can read web pages, and Claude and OpenAI models can run code on their provider's machines. Turn that on for a route:

```json
"claude": { "provider": "anthropic", "model": "claude-sonnet-5-6", "max_web_fetches": 5, "run_code": true }
```

- **Web fetch** is Anthropic's `web_fetch` tool. It costs only tokens. A request may fetch as many pages as `max_web_fetches` says, and reads 20,000 tokens of each unless it sets `max_content_tokens`. That limit doesn't count for PDFs, so a long PDF can cost more than was held. The budget is charged all of it.
- **Code** is Anthropic's `code_execution` tool and OpenAI's `code_interpreter`. OpenAI takes $0.03 for a machine with 1 GB for 20 minutes, and more with a larger `memory_limit`. Anthropic takes $0.05 an hour, for at least 5 minutes. RelayOrb charges this once for each machine and period, and doesn't subtract the free hours of an Anthropic account. Code is free in requests with one of Anthropic's newer web tools.
- Before a request with code runs, RelayOrb holds enough for 10 steps, which can be a dollar or more with large models. What isn't used comes back when it ends.
- Files that code makes are at `/v1/containers/ID/files` for OpenAI, and at `/v1/files/ID/content` for Claude. Only the key whose request made them can download them. Guardrails check them like files that clients send.
- Files for OpenAI's code go to `/v1/files` with purpose `assistants`. Claude's `container_upload`, skills, and both tools in batches are refused.

## Batches {#batches}

Upload a file with purpose `batch`, then create the batch, as with OpenAI. RelayOrb reads the file, reserves the most the whole batch could cost, and settles when it is done. Batch prices apply when the provider has them.

A batch counts for the [customer](/docs/budgets#customers) and all the [tags](/docs/budgets#tags) that its requests name, up to 20 tags. Once customers have limits, send a batch for each customer: one for several is refused. Tags [choose the route](/docs/configuration#tags) as for other requests, and all requests of a batch must suit the same one.

A file may have 50,000 lines and 200 MB, all for one model and one endpoint. Anthropic batches may have 100,000 requests and 128 MB. OpenAI, Groq and Anthropic batches are tested live. Azure batches are not.

## What is refused {#refused}

RelayOrb refuses what it can't price, so nothing runs outside a budget: models without a known price, hosted tools other than web search, file search and [those that the owner turned on](#hosted-tools), stored prompts, fast mode, and OpenAI's compaction within a response. Web search is limited to 3 searches a request, which `max_web_searches` on a route changes.

## Cache {#cache}

RelayOrb can answer a repeated request without calling the model again. See [cache](/docs/cache).
