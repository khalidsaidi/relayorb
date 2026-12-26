---
title: Clients and APIs
description: Which APIs RelayOrb serves, how Claude Code, Codex and the OpenAI and Anthropic SDKs use any model, and what is refused.
---
RelayOrb serves the OpenAI and the Anthropic APIs on the same address. A client can use any model through the API it already speaks. RelayOrb translates when the provider speaks another one.

| Endpoint | For |
|---|---|
| `/v1/chat/completions` | OpenAI SDKs and most tools, with every text model |
| `/v1/responses` | Codex and OpenAI SDKs, with every text model |
| `/v1/messages`, `/v1/messages/count_tokens` | Claude Code and Anthropic SDKs, with every text model |
| `/v1/embeddings` | Embedding models |
| `/v1/images/generations`, `/v1/images/edits` | Making and changing images |
| `/v1/audio/speech` | Text to speech |
| `/v1/audio/transcriptions`, `/v1/audio/translations` | Speech to text |
| `/v1/rerank`, `/v2/rerank` | Cohere's reranking API |
| `/v1/files`, `/v1/batches` | OpenAI's batch API |
| `/v1/messages/batches` | Anthropic's batch API |
| `/v1/models` | The models the key may use |

Send the key as `Authorization: Bearer` or `x-api-key`. Base URLs are `http://127.0.0.1:8787/v1` for OpenAI SDKs and `http://127.0.0.1:8787` for Anthropic SDKs.

## Model names {#models}

After `relayorb start`, OpenAI and Anthropic models have their usual names, such as `gpt-6-luna` and `claude-haiku-5-5`. Models from other providers have the provider in front, such as `groq/openai/gpt-oss-120b`. You can add [names of your own](/docs/configuration).

## Claude Code by hand {#claude-code}

`relayorb claude` does this for you. To set it up yourself, for example on another machine:

```sh
ANTHROPIC_BASE_URL=http://127.0.0.1:8787 ANTHROPIC_AUTH_TOKEN=YOUR_RELAYORB_KEY claude
```

If your Claude Code settings file sets another address or key, that one wins. `relayorb claude` handles this without changing the file.

## Claude Code and Codex on other models {#any-model}

Claude Code works on models from OpenAI, Google, DeepSeek, xAI and others, and Codex works on Claude and others. Some things only exist at the original provider:

- **Claude Code's web search** needs a Claude model. Elsewhere, start it with `--disallowedTools WebSearch`.
- **PDFs** in user messages, uploaded files, containers and hosted MCP servers of the Messages API are refused on other providers.
- **Stored conversations** of the Responses API (`previous_response_id`, `conversation`, `background`) are refused everywhere, because their cost can't be known.
- **Token counts** for models outside Anthropic are high estimates.
- A small rate limit can stop an agent. Groq's free 8,000 tokens a minute isn't enough for Claude Code.

## Settings that a model doesn't take {#left-out}

A field that a provider doesn't have is left out when that is harmless, such as `top_k`, `cache_control`, `seed`, `logit_bias` and the penalties on Claude, or `temperature` and `top_p` on the models that refuse them: Claude 4.7 and later, and OpenAI's reasoning models at some efforts. The answer's `x-relayorb-left-out` header names `temperature` and other settings that were left out. When a model turns out to refuse one, the usage list has two requests: `setting_refused`, which cost nothing, and the one that was answered. Anything that would change the answer or its price is refused with a message that says what to change.

## Images, speech and other media {#media}

These use the same SDK calls as with OpenAI. Each is priced by what the provider charges for: tokens, images, characters, seconds or searches.

```python
image = client.images.generate(model="gpt-image-2", prompt="A lighthouse at dawn")
speech = client.audio.speech.create(model="gpt-4o-mini-tts", voice="alloy", input="Hello.")
text = client.audio.transcriptions.create(model="gpt-4o-transcribe", file=open("call.mp3", "rb"))
```

Limits: 25 MB of audio, 50 MB of images. A streamed image request makes one image. Links to audio files are refused, because their length can't be known in advance.

## Batches {#batches}

Upload a file with purpose `batch`, then create the batch, as with OpenAI. RelayOrb reads the file, reserves the most the whole batch could cost, and settles when it is done. Batch prices apply when the provider has them.

A file may have 50,000 lines and 200 MB, all for one model and one endpoint. Anthropic batches may have 100,000 requests and 128 MB. OpenAI, Groq and Anthropic batches are tested live. Azure batches are not.

## What is refused {#refused}

RelayOrb refuses what it can't price, so nothing runs outside a budget: models without a known price, hosted tools other than web search, stored prompts, fast mode, and server-side compaction. Web search is limited to 3 searches a request, which `max_web_searches` on a route changes.

## Cache {#cache}

`relayorb gateway key create reports --cache-ttl 600` answers a repeated identical request from memory for 10 minutes, at no cost. It is off by default, separate for each key, and never written to disk. Such answers carry the header `x-relayorb-cache: hit`.
