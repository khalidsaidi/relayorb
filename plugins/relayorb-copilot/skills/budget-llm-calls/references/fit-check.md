# Fit check

These rules come from the gateway's request handling in RelayOrb 0.4.0
(`crates/relayorb/src/gateway/provider.rs`, `http.rs` and `config.rs`). A call site fits
only if every rule holds. The gateway rejects a request that breaks a rule with
`400 unsupported_request` and the message shown, before anything is sent to a provider.

## The endpoint

| Rule | What does not fit |
|---|---|
| The call is a chat completion: `POST /v1/chat/completions` | The OpenAI Responses API, embeddings, images, audio, files, batches, fine-tuning, moderation, assistants |
| The upstream is `api.openai.com` or `api.anthropic.com` | Azure OpenAI, Bedrock, Vertex AI, OpenRouter, a local model server, any other base URL |
| The request body is at most 2 MiB | Larger bodies |

A call made with an Anthropic SDK (`messages.create`) posts to `/v1/messages`, which the
gateway does not serve. It fits only after it is rewritten as a chat completion on an
OpenAI-compatible client pointed at an Anthropic route. That is a code change in the
developer's application, so ask before making it. On such a route the gateway converts
the request and returns the answer in chat completion form.

## Request fields

Allowed top-level fields, and no others:

`model`, `messages`, `stream`, `stream_options`, `max_tokens`, `max_completion_tokens`,
`temperature`, `top_p`, `stop`, `tools`, `tool_choice`, `parallel_tool_calls`, `n`

Any other field is refused with "unsupported request field for priced chat completions".
Fields that commonly appear in application code and are refused: `response_format`,
`seed`, `logprobs`, `top_logprobs`, `logit_bias`, `frequency_penalty`,
`presence_penalty`, `reasoning_effort`, `service_tier`, `metadata`, `store`, `user`,
`prediction`, `modalities`, `audio`, `functions`, `function_call`. SDK helpers that add
`response_format`, such as structured-output `parse` helpers, are refused for the same
reason. Wrapper libraries may add fields of their own; the request check in
`scripts/verify_gateway.sh -r` shows whether a body passes.

| Field | Rule | Message when broken |
|---|---|---|
| `n` | Absent, `null` or `1` | "only one completion is supported" |
| `max_tokens`, `max_completion_tokens` | At most one of the two; from 1 to the route's `max_output_tokens`. When both are absent the route's cap is used | "send only one output limit"; "output limit is outside the configured route range" |
| `stream_options` | Only with `"stream": true`, and only the key `include_usage` | "unsupported stream options" |
| `tools` | Every tool has `"type": "function"` and a function name | "only client-side function tools are supported" |
| `temperature`, `top_p` | Numbers | "invalid sampling setting" |

## Messages

| Rule | Message when broken |
|---|---|
| `messages` is a non-empty array | "messages must be a nonempty array" |
| Message fields are only `role`, `content`, `name`, `tool_calls`, `tool_call_id` | "unsupported message field" |
| `role` is `system`, `developer`, `user`, `assistant` or `tool` | "unsupported message role" |
| `content` is a string, or an array of `{"type": "text"}` parts. Images, audio and files do not fit | "only text message content is supported" |
| `content` may be `null` only on an assistant message that has `tool_calls` | "message content is required" |
| On an Anthropic route, no message has `name` | "named messages are unsupported on Claude routes" |
| On an Anthropic route, system and developer messages come before the conversation | "Claude requires system messages before the conversation" |

## Reaching the gateway

`listen` must be a loopback address; the gateway exits with "listen must be a local
loopback address" otherwise. The application must therefore share a network namespace
with the gateway:

- Same machine, no containers: fits.
- Application in a container, gateway on the host: does not fit, because the container's
  `127.0.0.1` is the container itself. It fits only with host networking on Linux, or
  with the gateway running inside the same container or network namespace.
- Application deployed to serverless functions, edge runtimes or a browser: does not fit.

Only one gateway can serve a ledger file at a time, so several application processes on
one machine share one gateway, each service with its own app key.

## What the budget means

Decide these with the developer before step 3, because they surprise people:

- A budget is a lifetime total for the app name in the ledger
  (`~/.relayorb/gateway.db`). It does not reset each day or month. To extend it, raise
  `budget_micros` and restart the gateway.
- Every in-flight request holds the cost of a full context window, not of its prompt.
  On a model with a large window this is dollars per request. See
  [config and sizing](config-and-sizing.md).
- The gateway reads the config once, at startup.
