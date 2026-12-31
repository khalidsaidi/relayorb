---
title: Providers
description: The 62 providers that RelayOrb knows by name, the variable each key is read from, and how to add any other server with an OpenAI-compatible API.
---
Set a provider's key and run `relayorb start`, or use **Models**, **Connect a provider** in the dashboard. Each has a page with its setup, its models and their prices.

{{providers}}

`relayorb gateway providers` prints this list and says which keys are set on your machine.

## Keys without a restart {#keys}

A provider's key usually comes from a variable. You can also enter it in the dashboard under **Provider keys**, or in a terminal, which asks for it:

```sh
relayorb gateway provider-key set OPENAI_API_KEY
```

The gateway uses it within a second. It's stored encrypted with the admin key, so a new admin key means entering it again. Nobody can read it back. A variable that is set where the gateway runs wins. `list` shows the names, and `remove` forgets one. For a route with a key of its own, choose a name that starts with `RELAYORB_ROUTE_`.

## Another server {#compatible}

Any server with an OpenAI-compatible or Anthropic-compatible API works with `base_url`. One on your own machine or network, such as vLLM or llama.cpp, needs only its address. It's free, and the server decides how long prompts and answers can be:

```json title="relayorb.json"
"routes": {
  "home": { "provider": "openai", "base_url": "http://10.0.0.5:8000/v1", "model": "qwen" }
}
```

If the model has the name of one of OpenAI's or Anthropic's, it probably goes on to them from there, so it has their price. Set `prices` if that isn't so.

Models on a server elsewhere need a price, so that budgets hold. Without `context_tokens` and `max_output_tokens`, 131,072 tokens in and 16,384 out are assumed:

```json title="relayorb.json"
"routes": {
  "internal": {
    "provider": "openai",
    "base_url": "https://models.example.com/v1",
    "model": "our-model",
    "key_env": "OUR_MODEL_KEY",
    "context_tokens": 128000,
    "max_output_tokens": 8000,
    "prices": { "input_micros_per_million": 500000, "output_micros_per_million": 1500000 }
  }
}
```

A key is only ever sent to the provider it belongs to. A provider's usual variable, such as `OPENAI_API_KEY`, isn't used for another `base_url` unless you name it in `key_env`.
