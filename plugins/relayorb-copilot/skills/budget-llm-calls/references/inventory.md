# Inventory

Search the repository, excluding dependencies and build output (`node_modules`,
`.venv`, `dist`, `build`). The patterns are for `rg` (ripgrep). Read each hit: a
pattern finds candidates, not answers.

## Client construction, base URL and key

```sh
# OpenAI SDK, Python
rg -n '\b(Async)?OpenAI\(|AzureOpenAI\(|base_url|OPENAI_(API_KEY|BASE_URL)' -g '*.py'
# OpenAI SDK, TypeScript and JavaScript
rg -n 'new (Azure)?OpenAI\(|baseURL|apiKey|OPENAI_(API_KEY|BASE_URL)' -g '*.{ts,tsx,js,mjs}'
# Anthropic SDK, Python
rg -n '\b(Async)?Anthropic\(|ANTHROPIC_(API_KEY|BASE_URL)' -g '*.py'
# Anthropic SDK, TypeScript and JavaScript
rg -n 'new Anthropic\(|ANTHROPIC_(API_KEY|BASE_URL)' -g '*.{ts,tsx,js,mjs}'
```

Both OpenAI SDKs read `OPENAI_API_KEY` and `OPENAI_BASE_URL` from the environment when
the constructor gets no arguments, so a client built as `OpenAI()` is configured in
`.env` files, compose files, CI variables or deployment manifests. Search those too:
`rg -n --hidden 'OPENAI_|ANTHROPIC_' -g '!*.lock' -g '!.git'`.

Record for each client: file and line, how the key reaches it, how the base URL reaches
it, and which service owns it. An `AzureOpenAI` client needs an `azure` route. A base
URL that is not the provider's default needs a route with that `base_url`.

## Call sites, models and output caps

```sh
# Chat completions
rg -n 'chat\.completions\.(create|parse|stream|runTools)'
# Anthropic messages
rg -n 'messages\.(create|stream)\('
# Responses and embeddings
rg -n 'responses\.(create|stream|parse)|embeddings\.create'
# Calls that do not fit
rg -n 'images\.(generate|edit)|audio\.|moderations\.|batches\.'
# Model IDs written at the call site; also follow constants and settings
rg -n "model[\"']?\s*[:=]\s*[\"'][^\"']+[\"']"
# Output caps
rg -n 'max_tokens|max_completion_tokens|maxTokens|maxCompletionTokens'
# Fields and content the gateway may refuse
rg -n 'logprobs|logit_bias|service_tier|metadata|store|function_call|extra_body|input_audio'
```

For each call site record the model ID, the output cap (or "none"), every keyword
argument or body field, whether it streams, and whether any message content is not
text. Note the size of the largest prompt. Follow model IDs and caps that come from configuration to their values. A call
site with no output cap will be given the route's `max_output_tokens`.

## Real concurrency

```sh
# Python: fan-out and pools
rg -n 'asyncio\.gather|TaskGroup|Semaphore\(|ThreadPoolExecutor|ProcessPoolExecutor|max_workers' -g '*.py'
# TypeScript and JavaScript: fan-out and limiters
rg -n 'Promise\.all(Settled)?\(|p-limit|pLimit|p-map|pMap|p-queue|PQueue|concurrency' -g '*.{ts,tsx,js,mjs}'
# Worker and server process counts, in code, Procfile, compose files and start scripts
rg -n --hidden 'celery|dramatiq|gunicorn|uvicorn|--workers|--concurrency|bullmq|new Worker\(|cluster\.fork|pm2|instances' -g '!.git'
```

Work out, per service, the largest number of model requests that can be open
at the same moment:

- A loop that awaits each call: 1.
- A pool, semaphore or limiter: its size.
- A queue worker: worker processes times each worker's concurrency setting.
- A web handler that calls the model: the number of requests the server handles at
  once. For a threaded server that is workers times threads. For an async server
  there is no bound unless the code adds one.
- Unbounded fan-out over a list: the largest list. If nothing in the code limits it,
  ask the developer, or propose a limiter. Do not pick a number yourself.

SDK retries do not raise concurrency; a retry replaces the failed request. Both OpenAI
SDKs retry `429` responses by default, so a rate-limited call can wait and retry
instead of failing at once.

Multiply across services only when they share an app. With one app per service, each
app is sized with its own number.
