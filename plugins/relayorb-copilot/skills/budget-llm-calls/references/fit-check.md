# Fit check

These rules come from the gateway's request handling in RelayOrb 1.2.2
(`crates/relayorb/src/gateway/provider.rs`, `http.rs` and `config.rs`). A call site fits
only if every rule for its endpoint holds. The gateway rejects a request that breaks a
rule with `400 unsupported_request`, before anything is sent to a provider.

## The endpoint

| Call | Serves |
|---|---|
| `POST /v1/chat/completions`, `/v1/responses`, `/v1/messages`, `/v1/messages/count_tokens` | Every text model of every provider. RelayOrb translates when the provider speaks another API |
| `POST /v1/completions` | Every text model |
| `POST /v1beta/models/MODEL:generateContent` and its streaming form | Gemini's API, on every text model |
| `POST /v1/moderations` | OpenAI's moderation, which is free |
| `POST /v1/embeddings` | Providers with an embeddings API |
| `POST /v1/images/generations`, `/v1/images/edits`, `/v1/audio/speech`, `/v1/audio/transcriptions`, `/v1/audio/translations` | Models with a media price, mostly from OpenAI, Azure, Gemini, Groq and xAI |
| `POST /v1/rerank`, `/v2/rerank` | Cohere |
| `/v1/files`, `/v1/batches`, `/v1/messages/batches` | OpenAI, Azure, Groq and Anthropic batches |

Vector stores and `/v1/realtime` are in beta and work only on OpenAI, and realtime on Azure too.
Fine-tuning, assistants and video do not fit. The
[provider pages](https://relayorb.com/docs/providers) say what each of the 34 providers has.
A `base_url` on an `openai` or `anthropic` route reaches any other compatible server, with
prices set by hand.

## What cannot be priced

On every endpoint, the gateway refuses hosted tools other than web search and file search,
prompts stored at OpenAI, fast mode, regional inference, background responses and server-side compaction. `service_tier`
works where the tier's price is known, and OpenAI is asked for its default tier elsewhere. Web search is limited to the route's `max_web_searches`, 3 by default.

These need the original provider: Anthropic's web search tool, PDFs in Messages and
`container` need a Claude model.

## Chat completions

Allowed top-level fields:

`model`, `messages`, `stream`, `stream_options`, `max_tokens`, `max_completion_tokens`,
`temperature`, `top_p`, `stop`, `tools`, `tool_choice`, `parallel_tool_calls`, `n`,
`response_format`, `reasoning_effort`, `verbosity`, `frequency_penalty`, `presence_penalty`,
`seed`, `logit_bias`, `logprobs`, `top_logprobs`, `user`, `metadata`, `store`,
`service_tier`, `prediction`, `prompt_cache_key`, `safety_identifier`

Any other field is refused with "this gateway doesn't support FIELD in chat completions".
Common ones are `modalities`, `audio`, `functions` and `function_call`. A route's
`extra_fields` lets through fields that only its provider knows. `metadata`, `store`,
`service_tier`, `prediction` and OpenAI's cache and safety identifiers only go to OpenAI and
Azure. Claude has no `seed`, `logit_bias` or penalties, so they are left out there.
`scripts/verify_gateway.sh -r` shows whether a body passes.

| Field | Rule | Message when broken |
|---|---|---|
| `n` | From 1 to 128, and only 1 on Claude routes. Each answer holds the whole output cap | "n must be from 1 to 128"; "Claude gives one answer to a request" |
| `max_tokens`, `max_completion_tokens` | At most one of the two, from 1. One above the route's `max_output_tokens` is lowered to it. When both are absent the route's cap is used, or less when the prompt is long | "send only one output limit"; "the output limit must be a positive number of tokens" |
| `stream_options` | Only with `"stream": true`, and only the key `include_usage` | "unsupported stream options" |
| `tools` | Every tool has `"type": "function"` and a function name | "only client-side function tools are supported" |
| `response_format` | On Claude routes, only `json_schema` | "Claude routes support response_format with a json_schema" |
| `logprobs` | Not on Claude routes | "Claude has no logprobs. Leave logprobs out" |
| User images | `image_url` parts with a base64 data URL, or an `https` URL where the next section allows it | "only text and image content is supported" |
| Other content | Text only. `null` only on an assistant message with `tool_calls` | "only text message content is supported"; "message content is required" |
| Message `name` | Not on Claude routes | "named messages are unsupported on Claude routes" |
| System messages | On Claude routes, before the conversation | "Claude requires system messages before the conversation" |

## Routes that take their prices from the list

These requests are refused unless the route sets its own `prices`:

| Request | Message starts with |
|---|---|
| Audio or video inside a chat | "the price list has no audio or video prices" |
| Links to files, and on some providers to images, whose size can't be known | "on a route with listed prices, send" |

On Responses and Messages, a route with a `base_url` and listed prices takes only the fields of
the official API, and so does every route to OpenRouter. Others are refused with "is not a
standard field, and this gateway can't tell what it costs". `service_tier` is dropped there. On OpenRouter routes with
listed prices, the gateway sets `provider.max_price`, so OpenRouter answers with an error when no
host serves the model at the listed price.

## Reaching the gateway

`listen` is a loopback address unless `allow_remote` is true. By default the application
must share a network namespace with the gateway:

- Same machine, no containers: fits.
- Application in a container: run the gateway as a container on the same network, from
  `ghcr.io/khalidsaidi/relayorb`, or use host networking on Linux. Ask the developer
  before setting `allow_remote`.
- Serverless functions, edge runtimes and browsers: do not fit a loopback gateway.

Only one gateway can serve a SQLite ledger at a time, so several application processes
share one gateway, each service with its own app key. Several gateways can share a
PostgreSQL ledger with `--db`.

## What the budget means

Settle these with the developer before step 3:

- `budget_micros` is a lifetime total for the app name in the ledger
  (`~/.relayorb/gateway.db`). `daily_budget_micros`, `weekly_budget_micros` and `monthly_budget_micros` start
  again each UTC day, week and month. A request must fit every budget that is set.
- Every in-flight request holds the cost of its prompt at one token per byte, plus its
  whole output cap. See [config and sizing](config-and-sizing.md).
- The gateway reads the config file at startup. Keys made with `relayorb gateway key
  create` change without a restart.
