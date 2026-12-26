# Fit check

These rules come from the gateway's request handling in RelayOrb 0.6.0
(`crates/relayorb/src/gateway/provider.rs`, `http.rs` and `config.rs`). A call site fits
only if every rule for its endpoint holds. The gateway rejects a request that breaks a
rule with `400 unsupported_request`, before anything is sent to a provider.

## The endpoint

| Call | Routes that serve it |
|---|---|
| `POST /v1/chat/completions` | Every provider |
| `POST /v1/responses` | `openai` and `azure` |
| `POST /v1/embeddings` | `openai`, `azure` and compatible servers |
| `POST /v1/messages`, `/v1/messages/count_tokens` | `anthropic`, and Claude on `bedrock` and `vertex` |

Images, audio, files, batches, fine-tuning, moderation, assistants and realtime calls do
not fit. A body may be at most 32 MiB.

Providers are `openai`, `anthropic`, `azure`, `bedrock` and `vertex`. A `base_url` on an
`openai` or `anthropic` route reaches any compatible server, such as OpenRouter, Groq,
vLLM or Ollama.

## What cannot be priced

On every endpoint, the gateway refuses hosted tools other than web search, stored prompts, fast
mode and priority tiers, regional inference, background responses and server-side compaction. Web
search is limited to the route's `max_web_searches`, 3 by default.

## Chat completions

Allowed top-level fields, and no others:

`model`, `messages`, `stream`, `stream_options`, `max_tokens`, `max_completion_tokens`,
`temperature`, `top_p`, `stop`, `tools`, `tool_choice`, `parallel_tool_calls`, `n`,
`response_format`, `reasoning_effort`, `frequency_penalty`, `presence_penalty`, `seed`,
`user`

Any other field is refused with "unsupported request field for priced chat completions".
Common ones are `logprobs`, `top_logprobs`, `logit_bias`, `service_tier`, `metadata`,
`store`, `prediction`, `modalities`, `audio`, `functions` and `function_call`. Wrapper
libraries may add fields of their own; `scripts/verify_gateway.sh -r` shows whether a body
passes.

| Field | Rule | Message when broken |
|---|---|---|
| `n` | Absent, `null` or `1` | "only one completion is supported" |
| `max_tokens`, `max_completion_tokens` | At most one of the two; from 1 to the route's `max_output_tokens`. When both are absent the route's cap is used, or less when the prompt is long | "send only one output limit"; "output limit is outside the configured route range" |
| `stream_options` | Only with `"stream": true`, and only the key `include_usage` | "unsupported stream options" |
| `tools` | Every tool has `"type": "function"` and a function name | "only client-side function tools are supported" |
| `response_format` | On Claude routes, only `json_schema` | "Claude routes support response_format with a json_schema" |
| User images | `image_url` parts with a base64 data URL, or an `https` URL where the next section allows it | "only text and image content is supported" |
| Other content | Text only. `null` only on an assistant message with `tool_calls` | "only text message content is supported"; "message content is required" |
| Message `name` | Not on Claude routes | "named messages are unsupported on Claude routes" |
| System messages | On Claude routes, before the conversation | "Claude requires system messages before the conversation" |

## Routes that take their prices from the list

The list has text prices, so these requests are refused unless the route sets its own `prices`:

| Request | Routes | Message |
|---|---|---|
| Audio or video | All | "the price list has no audio or video prices" |
| `https` links to images or files | OpenRouter, Groq and Gemini | "on a route with listed prices, send images and documents as data URLs", or "send images as data URLs" on OpenRouter |
| PDFs, also as data URLs | OpenRouter | "on a route with listed prices, send images as data URLs" |
| Embeddings | All | "no known price" with `unpriced_request`, because the list has no embedding models |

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

Only one gateway can serve a ledger file at a time, so several application processes
share one gateway, each service with its own app key.

## What the budget means

Settle these with the developer before step 3:

- `budget_micros` is a lifetime total for the app name in the ledger
  (`~/.relayorb/gateway.db`). `daily_budget_micros`, `weekly_budget_micros` and `monthly_budget_micros` start
  again each UTC day, week and month. A request must fit every budget that is set.
- Every in-flight request holds the cost of its prompt at one token per byte, plus its
  whole output cap. See [config and sizing](config-and-sizing.md).
- The gateway reads the config once, at startup. Keys made with `relayorb gateway key
  create` change without a restart.
