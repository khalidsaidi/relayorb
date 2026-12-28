---
title: Guardrails
description: Hide personal data and secrets from models, stop prompt attacks, control tools, and add checks of your own. Also while an answer streams.
---
Guardrails read what goes to a model and what comes back. Three of them need no other service. Press **Add guardrail** under **Guardrails** in the dashboard, or write them in the config file:

```json
"guardrails": {
  "privacy": { "type": "personal_data" },
  "keys": { "type": "secrets" },
  "attacks": { "type": "prompt_attacks" }
}
```

Try them without sending anything to a model, here or in the dashboard:

```sh
relayorb gateway guardrail try "I'm Ana, mail ana@example.com, card 4111 1111 1111 1111"
```

```text
I'm Ana, mail [EMAIL_KVVW], card [CARD_NFSK]
privacy masked: 1 credit_card, 1 email
```

They work the same in chat completions, responses, messages, the Gemini API, embeddings, batches, [MCP tools](/docs/tools) and [agents](/docs/agents).

## What each type does {#types}

| `type` | What it does | Unless you change it |
|---|---|---|
| `personal_data` | Finds email addresses, phone numbers, payment cards, bank accounts, ID numbers, addresses and dates of birth | Hides them |
| `secrets` | Finds passwords, private keys and the API keys of over 40 services | Hides them |
| `prompt_attacks` | Recognizes attempts to override a model's instructions | Blocks |
| `words` | Finds your own words and regular expressions | Blocks |
| `tools` | Decides which tools a model may call, and with what | Blocks |
| `moderation` | Asks OpenAI's moderation, which is free | Blocks |
| `presidio` | Asks your Microsoft Presidio, which also finds names | Hides |
| `bedrock` | Asks a guardrail of Amazon Bedrock. Beta | Does what Bedrock says |
| `lakera` | Asks Lakera Guard about attacks, personal data and harmful content. Beta | Blocks |
| `azure_content_safety` | Asks Azure AI Content Safety about harmful content and attacks. Beta | Blocks |
| `model_armor` | Asks a template of Google Model Armor. Beta | Does what the template says |
| `service` | Asks a service of yours | Does what it says |

`"action"` can be `mask`, `block` or `log`. With `log`, nothing changes and the log says what was found, which is a good way to start.

## Personal data and secrets {#hide}

A model gets a stand-in such as `[EMAIL_KVVW]`. If its answer uses that stand-in, your app gets the real address back, also in a stream and in the arguments of a tool. The same value always has the same stand-in, so prompt caching keeps working. Set `"restore": false` to leave the stand-ins in answers. The results of a batch file keep them too.

```json
"privacy": {
  "type": "personal_data",
  "actions": { "credit_card": "block", "ip_address": "mask", "date_of_birth": "off" }
}
```

`actions` sets something else for some kinds, and `only` looks for some kinds and no others. The dashboard lists them all. IP and MAC addresses are off until you ask for them.

It checks card, bank and ID numbers the way their issuers do, so an order number isn't taken for a card. **It doesn't find people's names.** For names, run [Presidio](https://microsoft.github.io/presidio/) next to it:

```json
"names": { "type": "presidio", "url": "http://presidio-analyzer:3000", "only": ["PERSON", "LOCATION"] }
```

## Prompt attacks {#attacks}

A small model inside RelayOrb reads prompts and what tools return, in under a millisecond for most texts. Nothing leaves your machine. `"sensitivity"` is `low`, `normal` or `high`: higher stops more attacks and more harmless texts.

No such check finds every attack. Give agents only the tools and data that they need, and see [how much it finds](#measured).

## Words and tools {#rules}

```json
"names-inside": { "type": "words", "words": ["Project Heron"], "patterns": { "ticket": "INT-[0-9]{4,}" }, "action": "mask" },
"safe-tools": {
  "type": "tools",
  "blocked_tools": ["delete_*"],
  "arguments": { "send_mail": { "to": ".*@example\\.com" } }
}
```

A rule can say `send_mail`, `mail-send_mail` or `mail/send_mail`. The first one means that tool on every [MCP server](/docs/tools).

A model never sees blocked tools. If it calls one with arguments that don't match, or without the argument that a rule is about, your app doesn't get the call.

## Services from Lakera, Azure and Google {#hosted}

They work for every model, whichever provider it is from. All three are in beta.

```json
"lakera": { "type": "lakera", "project": "project-1234567890" },
"azure": {
  "type": "azure_content_safety",
  "url": "https://my-resource.cognitiveservices.azure.com",
  "thresholds": { "Hate": 2, "SelfHarm": 2, "Sexual": 4, "Violence": 4 }
},
"google": { "type": "model_armor", "project": "my-project", "region": "us-central1", "guardrail_id": "my-template" }
```

- **Lakera** reads its key from `LAKERA_API_KEY`. The policy of the `project` decides what it looks for. With `"action": "mask"` it hides personal data, also in system prompts, and still blocks the rest. Set `url` for another region, such as `https://eu.api.lakera.ai`.
- **Azure** reads its key from `CONTENT_SAFETY_KEY`. It rates harm as 2 (low), 4 (medium) or 6 (high), and blocks from 4. With `thresholds`, it blocks from the ratings that you name and ignores the kinds that you leave out. `"only": ["harm"]` or `["prompt_attacks"]` makes it look for one of the two. Block lists go in `"settings": { "blocklistNames": ["rivals"] }`.
- **Model Armor** signs in with Google's usual credentials, as [Vertex AI](/docs/providers/vertex) does. If the template removes sensitive data, the model gets the text without it. With `"action": "block"`, such requests are refused.

`key_env` names another variable for a key, and `if_down` works as below.

## Your own check {#service}

```json
"legal": { "type": "service", "url": "https://checks.example.com/v1", "key_env": "LEGAL_KEY", "if_down": "block" }
```

RelayOrb sends a POST request with the texts:

```json
{ "texts": ["..."], "input_type": "request", "model": "fast" }
```

`input_type` is `response` for answers. Reply with one of these:

```json
{ "action": "NONE" }
{ "action": "BLOCKED", "blocked_reason": "Contracts can't go to a model." }
{ "action": "GUARDRAIL_INTERVENED", "texts": ["the changed text"] }
```

`if_down` decides what happens while the service can't answer. Without it, requests are refused. A service that checks answers gets the stand-ins, not the data that was hidden from the model.

## Who they are for {#who}

A guardrail checks everyone's requests. With `"optional": true`, it checks only those of the keys, teams and users that have it, and requests that name it:

```sh
relayorb gateway key update support --guardrail names
```

```json
{ "model": "fast", "messages": [], "guardrails": ["names"] }
```

The other way round, `"except": ["team:legal", "user:ana@example.com"]` leaves some teams and users alone. A request can add guardrails and never remove any. `"with": ["keys"]` lets one name bring others along.

## Which texts they read {#check}

| `check` | |
|---|---|
| `prompts` | What goes to a model |
| `tool_results` | What tools returned |
| `answers` | What a model wrote |
| `tool_calls` | What a tool is called with |

Personal data, secrets and attacks are looked for in `prompts` and `tool_results`. `lakera`, `azure_content_safety` and `model_armor` read answers as well. Words, `bedrock` and `service` read everything. Change it with `"check": ["prompts", "answers"]`.

Streams keep streaming: text goes on as soon as nothing in it could still become a match. With a service that checks answers, it goes on in passages, because each has to be asked about.

**Guardrails can't read** images, sound, uploaded documents, realtime sessions, `pass_through` routes and texts sent as token numbers. The last three are refused while a guardrail that blocks or hides is on. `"if_unreadable": "allow"` lets them pass. Images and documents always pass. Web addresses in fields made for them, such as a picture's `url`, aren't read either.

## See what they did {#log}

A blocked request gets status 400 with the code `guardrail_blocked`, and costs nothing. An answer that was stopped has its usual cost, because the model wrote it. **Requests** in the dashboard shows what each guardrail did, never the text it found. Its filter **Blocked** has both, and `/admin/api/requests?guardrail=NAME` has those in which one guardrail found something. Prometheus has `relayorb_guardrail_hits_total`. Logs only get text after guardrails changed it.

## How much they find {#measured}

{{guardrails}}

Run it yourself with [`tests/guardrails/run.py`](https://github.com/khalidsaidi/relayorb/blob/main/tests/guardrails/run.py).
