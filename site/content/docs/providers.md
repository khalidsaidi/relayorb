---
title: Providers
description: The 34 providers that RelayOrb knows by name, the variable each key is read from, and how to add any other server with an OpenAI-compatible API.
---
Set a provider's key and run `relayorb start`, or add the provider in the dashboard. Each has a page with its setup, its models and their prices.

{{providers}}

`relayorb gateway providers` prints this list and says which keys are set on your machine.

## Another server {#compatible}

Any server with an OpenAI-compatible or Anthropic-compatible API works with `base_url`. Its models need a price, which can be `0` for your own hardware:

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
