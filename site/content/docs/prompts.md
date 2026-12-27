---
title: Prompts
description: Keep prompts in the gateway, use them by name with variables, and change their words, model or settings without changing the app.
---
An app can name a prompt that lives in the gateway and send only what differs. Then its words, model and settings can change in one place, and go back if the change was bad.

## Make one {#make}

Open **Prompts** in the dashboard and press **Add prompt**. Write `{{name}}` where a request fills something in. Each change makes a new version, which requests get from then on. Under **Versions** you can read the old ones and go back to one.

Prompts can also be in the config file, for example to review them with your code:

```json
"prompts": {
  "support-reply": {
    "description": "Answers customers",
    "messages": [
      { "role": "system", "content": "You answer customers of {{company}}. Be brief and friendly." }
    ],
    "model": "fast",
    "settings": { "temperature": 0.3, "max_tokens": 400 }
  }
}
```

These have no versions here, because your repository has them.

## Use it {#use}

```sh
curl http://127.0.0.1:8787/v1/chat/completions \
  -H "Authorization: Bearer $RELAYORB_KEY" -H "Content-Type: application/json" \
  -d '{
    "prompt_id": "support-reply",
    "prompt_variables": { "company": "Acme" },
    "messages": [{ "role": "user", "content": "Where is my order?" }]
  }'
```

With the OpenAI SDK, put these fields in `extra_body`. They work in chat completions, responses and messages, so also with Anthropic's SDK. In the Responses API you can write `"prompt": {"id": "support-reply", "variables": {...}}` as well. An ID that isn't in the gateway goes to OpenAI, which keeps prompts too.

| What | Rule |
|---|---|
| Messages | The prompt's come first, then the request's |
| Model | The prompt's if it has one, otherwise the request's. The key must be allowed to use it |
| Settings | The request's if it sets them, otherwise the prompt's |
| `prompt_version` | A number, to stay with one version. Without it, requests get the active one |
| A missing variable | The request is refused and costs nothing |

The answer says which version was used, in a header such as `x-relayorb-prompt: support-reply@3`.

Any key can use any prompt. Only admins and viewers can read them in the dashboard, but someone with a key could ask the model to repeat what it was told, so keep secrets out. Changes are in the [audit log](/docs/teams#audit), and the [API](/docs/api) can do all of this too.
