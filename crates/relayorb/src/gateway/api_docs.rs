//! A description of every address that the gateway serves, as OpenAPI at `/openapi.json` and to
//! read at `/admin/api-docs`. Tests compare it with the real routes and settings, so a change in
//! one needs a change in the other.

use std::sync::Arc;

use axum::{response::Response, routing::get, Json, Router};
use serde_json::{json, Map, Value};

use super::{admin::part, http::Gateway};

/// Who may use an address.
#[derive(Clone, Copy, PartialEq)]
enum Who {
    /// No key.
    Anyone,
    /// A key for apps.
    Key,
    /// The admin key, or a signed-in user who sees what their role allows.
    SignedIn,
    /// The admin key, or a user with the role `admin` or `viewer`.
    Viewer,
    /// The admin key, or a user with the role `admin`.
    Admin,
    /// The token of the company's directory.
    Directory,
}

use Who::{Admin, Anyone, Directory, Key, SignedIn, Viewer};

/// The method and path, who may use it, what it does, the schema of the body, and the one of
/// the answer.
type Address = (&'static str, Who, &'static str, &'static str, &'static str);
/// A name, a type and what it means. Types are `string`, `integer`, `number`, `boolean`, `any`, or
/// the name of a schema. `[x]` is a list, `{x}` a map with names, and `?` may be null.
type Field = (&'static str, &'static str, &'static str);

const GROUPS: &[(&str, &str, &[Address])] = &[
    (
        "Keys",
        "Keys for people and apps. A key is shown once, when it's made.",
        &[
            ("GET /admin/api/overview", SignedIn, "Lists keys, models, prices and 30 days of spending, which is what the dashboard shows first", "", "Overview"),
            ("POST /admin/api/keys", SignedIn, "Makes a key. Users make them for themselves, leads for their teams and admins for everyone", "NewKey", "MadeKey"),
            ("PATCH /admin/api/keys/{name}", SignedIn, "Changes a key's settings. Fields that are left out stay as they are, and null clears one", "KeySettings", "Name"),
            ("DELETE /admin/api/keys/{name}", SignedIn, "Revokes a key at once", "", "Name"),
            ("POST /admin/api/keys/{name}/rotate", SignedIn, "Gives a key a new value. The old one stops working at once, and spending goes on counting", "ChosenKey", "MadeKey"),
        ],
    ),
    (
        "Teams and users",
        "Whose keys they are. Limits of a team or user hold for all their keys together.",
        &[
            ("GET /admin/api/me", SignedIn, "Says who is signed in", "", "Me"),
            ("GET /admin/api/teams", SignedIn, "Lists teams with their members and spending", "", "[TeamWithMembers]"),
            ("PUT /admin/api/teams/{name}", SignedIn, "Makes a team, or replaces its settings. Besides admins, those who run its organization may do this", "Team", "Name"),
            ("DELETE /admin/api/teams/{name}", SignedIn, "Removes a team and revokes its keys. Besides admins, those who run its organization may do this", "", "Name"),
            ("PUT /admin/api/teams/{name}/members/{user}", SignedIn, "Adds a user to a team, or changes their role in it. The team's leads may do this too, and those who run its organization, who can also name someone new", "Membership", "Name"),
            ("DELETE /admin/api/teams/{name}/members/{user}", SignedIn, "Takes a user out of a team. The team's leads may do this too", "", "Name"),
            ("GET /admin/api/organizations", SignedIn, "Lists organizations with their teams, admins and spending. Those who run one see theirs", "", "[OrganizationWithTeams]"),
            ("PUT /admin/api/organizations/{name}", Admin, "Makes an organization, or replaces its settings", "Organization", "Name"),
            ("DELETE /admin/api/organizations/{name}", Admin, "Removes an organization that has no teams", "", "Name"),
            ("GET /admin/api/users", SignedIn, "Lists users with their spending", "", "[UserRecord]"),
            ("PUT /admin/api/users/{name}", Admin, "Makes a user, or replaces their settings", "ChangedUser", "Name"),
            ("DELETE /admin/api/users/{name}", Admin, "Removes a user who has no active keys", "", "Name"),
            ("POST /admin/api/users/{name}/link", Admin, "Makes a link that signs the user in to the dashboard once", "", "SignInLink"),
        ],
    ),
    (
        "Limits, usage and audit",
        "Money is in millionths of a dollar: 1000000 is $1.",
        &[
            ("GET /admin/api/limits", Viewer, "Shows the limits on everything together, and those on single models, providers and customers", "", "Whole"),
            ("PUT /admin/api/limits", Admin, "Replaces all of these limits", "WholeLimits", "Name"),
            ("GET /admin/api/budgets", Viewer, "Lists every budget with what is left of it, the fullest first", "", "[Budget]"),
            ("POST /admin/api/reset", Admin, "Makes the spending of a key, user, team or something else with limits start again at 0", "Reset", "Name"),
            ("GET /admin/api/customers", Viewer, "Lists the customers with settings of their own", "", "[CustomerRecord]"),
            ("PUT /admin/api/customers/{name}", Admin, "Sets the limits of a customer, or blocks them", "Customer", "Name"),
            ("DELETE /admin/api/customers/{name}", Admin, "Removes a customer's settings, so that the usual limits count", "", "Name"),
            ("GET /admin/api/tags", Viewer, "Lists the tags with limits", "", "[TagRecord]"),
            ("PUT /admin/api/tags/{name}", Admin, "Sets the limits of a tag", "Tag", "Name"),
            ("DELETE /admin/api/tags/{name}", Admin, "Removes a tag's limits", "", "Name"),
            ("GET /admin/api/usage", SignedIn, "Sums up requests, tokens and costs for each day", "", "[UsageRow]"),
            ("GET /admin/api/performance", SignedIn, "Tells how often each model failed lately, and how long its answers took", "", "[Performance]"),
            ("GET /admin/api/requests", SignedIn, "Lists requests, the latest first", "", "[Request]"),
            ("GET /admin/api/requests/{id}/content", SignedIn, "Shows the prompt and the answer, if logging.keep_content_days keeps them", "", "RequestContent"),
            ("POST /admin/api/requests/{id}/reconcile", Admin, "Records what a request really cost, if the gateway couldn't learn it", "RealCost", "Id"),
            ("GET /admin/api/audit", Viewer, "Lists changes and who made them, the latest first", "", "[Change]"),
        ],
    ),
    (
        "Models",
        "Changes work from the next request on. What is in the config file can only be changed there.",
        &[
            ("GET /admin/api/providers", Admin, "Lists providers, whether their keys are set, and the models with a known price", "", "[ProviderInfo]"),
            ("POST /admin/api/providers/{name}/connect", Admin, "Checks and saves a provider's key, and adds the provider's models. For providers that need only a key", "Connect", "Connected"),
            ("GET /admin/api/provider-keys", Admin, "Lists the providers' keys that were entered here, without the keys themselves", "", "[SavedKey]"),
            ("PUT /admin/api/provider-keys/{name}", Admin, "Saves a provider's key under the name of its variable, such as OPENAI_API_KEY. It is encrypted, never shown again and works at once", "ProviderKey", "Name"),
            ("DELETE /admin/api/provider-keys/{name}", Admin, "Forgets such a key", "", "Name"),
            ("PUT /admin/api/routes/{name}", Admin, "Adds or replaces a model", "Route", "Name"),
            ("DELETE /admin/api/routes/{name}", Admin, "Removes a model", "", "Name"),
            ("PUT /admin/api/pools/{name}", Admin, "Adds or replaces a group of models that share requests", "Pool", "Name"),
            ("DELETE /admin/api/pools/{name}", Admin, "Removes a group", "", "Name"),
            ("PUT /admin/api/model-groups/{name}", Admin, "Adds or replaces a list of models that keys and limits can name", "ModelGroup", "Name"),
            ("DELETE /admin/api/model-groups/{name}", Admin, "Removes such a list", "", "Name"),
            ("GET /admin/api/health", Viewer, "Shows whether each model worked when it was last checked", "", "Checks"),
            ("POST /admin/api/health", Admin, "Checks models now, with a request for one token each", "WhatToCheck", "Checks"),
        ],
    ),
    (
        "Prompts",
        "Prompts that requests name with prompt_id. Each change makes a new version.",
        &[
            ("GET /admin/api/prompts", SignedIn, "Lists the prompts. Admins and viewers see every version", "", "[PromptInfo]"),
            ("PUT /admin/api/prompts/{name}", Admin, "Saves a new version, which requests get from then on", "Prompt", "PromptVersion"),
            ("PUT /admin/api/prompts/{name}/active", Admin, "Makes requests get another version, such as an older one", "ChosenVersion", "PromptVersion"),
            ("DELETE /admin/api/prompts/{name}", Admin, "Removes a prompt with all its versions", "", "Name"),
        ],
    ),
    (
        "MCP servers",
        "Servers behind the gateway's own MCP address.",
        &[
            ("GET /admin/api/mcp", SignedIn, "Lists the servers", "", "McpServers"),
            ("GET /admin/api/mcp/{name}", SignedIn, "Says how a server is doing and which tools it has", "", "any"),
            ("PUT /admin/api/mcp/{name}", Admin, "Adds or replaces a server", "McpServer", "Name"),
            ("DELETE /admin/api/mcp/{name}", Admin, "Removes a server", "", "Name"),
            ("POST /admin/api/mcp/{name}/sign-in", SignedIn, "Makes a link with which the signed-in user signs in to a server", "", "Url"),
            ("DELETE /admin/api/mcp/{name}/sign-in", SignedIn, "Forgets the user's account at a server", "", "Name"),
            ("DELETE /admin/api/mcp/{name}/registration", Admin, "Makes the next sign-in register RelayOrb again at the server's sign-in service", "", "Name"),
        ],
    ),
    (
        "Agents",
        "Agents that speak the A2A protocol, behind the gateway's own addresses.",
        &[
            ("GET /admin/api/agents", SignedIn, "Lists the agents", "", "Agents"),
            ("GET /admin/api/agents/{name}", SignedIn, "Asks an agent for its card, and says how it's doing", "", "AgentState"),
            ("PUT /admin/api/agents/{name}", Admin, "Adds or replaces an agent", "Agent", "Name"),
            ("DELETE /admin/api/agents/{name}", Admin, "Removes an agent", "", "Name"),
            ("PUT /admin/api/agents/{name}/block", Admin, "Refuses every message to an agent, also if it's in the config file", "", "Name"),
            ("DELETE /admin/api/agents/{name}/block", Admin, "Accepts messages to the agent again", "", "Name"),
            ("POST /admin/api/agents/{name}/sign-in", SignedIn, "Makes a link with which the signed-in user signs in to an agent", "", "Url"),
            ("DELETE /admin/api/agents/{name}/sign-in", SignedIn, "Forgets the user's account at an agent", "", "Name"),
            ("DELETE /admin/api/agents/{name}/registration", Admin, "Makes the next sign-in register RelayOrb again at the agent's sign-in service", "", "Name"),
            ("GET /admin/api/chains", SignedIn, "Lists the latest chains: calls of agents with all that they led to", "", "Chains"),
            ("GET /admin/api/chains/{id}", SignedIn, "Shows a chain with the cost of each step. The ID of any request in it works too", "", "ChainWithSteps"),
        ],
    ),
    (
        "Guardrails",
        "Checks on what goes to models and tools, and on what comes back.",
        &[
            ("GET /admin/api/guardrails", SignedIn, "Lists the guardrails, and the kinds of data that they know", "", "Guardrails"),
            ("PUT /admin/api/guardrails/{name}", Admin, "Adds or replaces a guardrail", "Guardrail", "Name"),
            ("DELETE /admin/api/guardrails/{name}", Admin, "Removes a guardrail that nothing names", "", "Name"),
            ("POST /admin/api/guardrails/try", SignedIn, "Shows what guardrails do to a text, without sending it to a model or keeping it", "GuardrailTrial", "GuardrailResult"),
        ],
    ),
    (
        "The gateway",
        "How it is set up, and signing in to the dashboard.",
        &[
            ("GET /admin/api/settings", Viewer, "Shows the database, sign-on, logging and secret managers in use", "", "any"),
            ("PUT /admin/api/logging/destinations/{name}", Admin, "Adds or replaces a place where logs go", "LogDestination", "Name"),
            ("DELETE /admin/api/logging/destinations/{name}", Admin, "Removes such a place", "", "Name"),
            ("POST /admin/api/logging/test", Admin, "Sends a sample to every logging destination", "", "[Trial]"),
            ("GET /admin/api/sign-in", Anyone, "Says how people can sign in", "", "WaysToSignIn"),
            ("POST /admin/api/session", Anyone, "Signs in with a link. For one that an admin made, the answer sets a cookie. For one from `relayorb dashboard`, it has a key to use as the admin key until it expires", "Link", "any"),
            ("DELETE /admin/api/session", Anyone, "Signs out", "", "any"),
            ("GET /openapi.json", Anyone, "This description", "", "any"),
        ],
    ),
    (
        "User sync",
        "SCIM 2.0, with which a company's directory adds users and puts them in teams. Only there if the config has scim.",
        &[
            ("GET /scim/v2/Users", Directory, "Lists the users from the directory, with filter, startIndex and count", "", "any"),
            ("POST /scim/v2/Users", Directory, "Adds a user", "any", "any"),
            ("GET /scim/v2/Users/{id}", Directory, "Shows a user", "", "any"),
            ("PUT /scim/v2/Users/{id}", Directory, "Replaces what the directory says about a user", "any", "any"),
            ("PATCH /scim/v2/Users/{id}", Directory, "Changes a user", "any", "any"),
            ("DELETE /scim/v2/Users/{id}", Directory, "Removes a user", "", ""),
            ("GET /scim/v2/Groups", Directory, "Lists the groups from the directory, with filter, startIndex and count", "", "any"),
            ("POST /scim/v2/Groups", Directory, "Adds a group", "any", "any"),
            ("GET /scim/v2/Groups/{id}", Directory, "Shows a group", "", "any"),
            ("PUT /scim/v2/Groups/{id}", Directory, "Replaces what the directory says about a group", "any", "any"),
            ("PATCH /scim/v2/Groups/{id}", Directory, "Changes a group", "any", ""),
            ("DELETE /scim/v2/Groups/{id}", Directory, "Removes a group", "", ""),
            ("GET /scim/v2/ServiceProviderConfig", Directory, "Says what the gateway supports", "", "any"),
            ("GET /scim/v2/ResourceTypes", Directory, "Says that there are users and groups", "", "any"),
            ("GET /scim/v2/Schemas", Directory, "Lists the fields that RelayOrb keeps", "", "any"),
        ],
    ),
    (
        "Health",
        "For load balancers and monitoring.",
        &[
            ("GET /health/live", Anyone, "Answers for as long as the process runs. /health, /health/liveliness and /health/liveness say the same", "", ""),
            ("GET /health/ready", Anyone, "Answers 200 if the database answers and 503 if not. /health/readiness says the same", "", "Ready"),
            ("GET /health/models", Key, "Lists the key's models, and whether each worked when it was last checked", "", "KeyModels"),
        ],
    ),
    (
        "Models API",
        "What clients use, in the formats of OpenAI, Anthropic and Cohere. Any model works with chat completions, responses and messages. Paths under /v1 also work without it.",
        &[
            ("GET /v1/models/{*id}", Key, "Says what is known about one model", "", "any"),
            ("GET /v1/models", Key, "Lists the models that the key may use, with their limits and prices", "", "any"),
            ("GET /v1/model/info", Key, "The same in the form that some other proxies use", "", "any"),
            ("GET /model/info", Key, "The same as /v1/model/info", "", "any"),
            ("POST /v1/chat/completions", Key, "OpenAI's chat completions", "any", "any"),
            ("POST /v1/responses", Key, "OpenAI's responses", "any", "any"),
            ("POST /v1/responses/compact", Key, "Shortens a conversation with a model of OpenAI's", "any", "any"),
            ("GET /v1/responses/{id}", Key, "Reads a response that the gateway keeps", "", "any"),
            ("DELETE /v1/responses/{id}", Key, "Deletes a response that the gateway keeps", "", "any"),
            ("POST /v1/responses/{id}/cancel", Key, "Stops a response in the background", "", "any"),
            ("GET /v1/responses/{id}/input_items", Key, "Lists what was said up to a response", "", "any"),
            ("POST /v1/responses/input_tokens", Key, "OpenAI's token count, or an estimate for other models", "any", "any"),
            ("POST /v1/messages", Key, "Anthropic's messages", "any", "any"),
            ("POST /v1/messages/count_tokens", Key, "Anthropic's token count", "any", "any"),
            ("POST /v1/completions", Key, "OpenAI's text completions", "any", "any"),
            ("GET /v1/realtime", Key, "OpenAI's realtime conversations, over a WebSocket", "", ""),
            ("GET /v1beta/models", Key, "Lists the models in Gemini's format", "", "any"),
            ("GET /v1beta/models/{*call}", Key, "Describes a model in Gemini's format", "", "any"),
            ("POST /v1beta/models/{*call}", Key, "Gemini's API, such as MODEL:generateContent", "any", "any"),
            ("POST /v1/moderations", Key, "OpenAI's moderations", "any", "any"),
            ("POST /v1/embeddings", Key, "OpenAI's embeddings", "any", "any"),
            ("POST /v1/alpha/search", Key, "OpenAI's web search, as Codex uses it", "any", "any"),
            ("POST /v1/images/generations", Key, "OpenAI's images", "any", "any"),
            ("POST /v1/images/edits", Key, "OpenAI's image edits, as a form or JSON", "any", "any"),
            ("GET /v1/videos", Key, "Lists the key's videos", "", "any"),
            ("POST /v1/videos", Key, "Begins a video, as a form or JSON", "any", "any"),
            ("GET /v1/videos/{id}", Key, "Says how a video is coming along", "", "any"),
            ("DELETE /v1/videos/{id}", Key, "Forgets a finished video", "", "any"),
            ("GET /v1/videos/{id}/content", Key, "Downloads a finished video", "", ""),
            ("POST /v1/audio/speech", Key, "OpenAI's text to speech", "any", ""),
            ("POST /v1/audio/transcriptions", Key, "OpenAI's transcriptions, as a form", "any", "any"),
            ("POST /v1/audio/translations", Key, "OpenAI's translations, as a form", "any", "any"),
            ("POST /v1/rerank", Key, "Cohere's rerank", "any", "any"),
            ("POST /v1/ocr", Key, "Mistral's OCR, which reads PDFs and images", "any", "any"),
            ("POST /v2/rerank", Key, "Cohere's rerank, version 2", "any", "any"),
        ],
    ),
    (
        "Files and batches",
        "Batches cost half with most providers. Their budget is held until they end.",
        &[
            ("GET /v1/files", Key, "Lists the key's files", "", "any"),
            ("POST /v1/files", Key, "Uploads a file for a batch, as a form", "any", "any"),
            ("GET /v1/files/{id}", Key, "Describes a file", "", "any"),
            ("DELETE /v1/files/{id}", Key, "Deletes a file", "", "any"),
            ("GET /v1/files/{id}/content", Key, "Downloads a file", "", ""),
            ("GET /v1/containers/{id}/files", Key, "Lists the files on a machine where OpenAI's models ran code for the key", "", "any"),
            ("GET /v1/containers/{id}/files/{file}", Key, "Describes such a file", "", "any"),
            ("GET /v1/containers/{id}/files/{file}/content", Key, "Downloads such a file", "", ""),
            ("GET /v1/batches", Key, "Lists the key's batches", "", "any"),
            ("POST /v1/batches", Key, "Starts a batch in OpenAI's format", "any", "any"),
            ("GET /v1/batches/{id}", Key, "Describes a batch", "", "any"),
            ("POST /v1/batches/{id}/cancel", Key, "Stops a batch", "", "any"),
            ("GET /v1/messages/batches", Key, "Lists the key's batches in Anthropic's format", "", "any"),
            ("POST /v1/messages/batches", Key, "Starts a batch in Anthropic's format", "any", "any"),
            ("GET /v1/messages/batches/{id}", Key, "Describes a batch", "", "any"),
            ("DELETE /v1/messages/batches/{id}", Key, "Deletes a batch that has ended", "", "any"),
            ("POST /v1/messages/batches/{id}/cancel", Key, "Stops a batch", "", "any"),
            ("GET /v1/messages/batches/{id}/results", Key, "Downloads the results, a line for each request", "", ""),
        ],
    ),
    (
        "Vector stores",
        "OpenAI's vector stores. A key sees only its own.",
        &[
            ("GET /v1/vector_stores", Key, "Lists the key's stores", "", "any"),
            ("POST /v1/vector_stores", Key, "Makes a store", "any", "any"),
            ("GET /v1/vector_stores/{id}", Key, "Describes a store", "", "any"),
            ("POST /v1/vector_stores/{id}", Key, "Changes a store", "any", "any"),
            ("DELETE /v1/vector_stores/{id}", Key, "Deletes a store", "", "any"),
            ("GET /v1/vector_stores/{id}/files", Key, "Lists the files in a store", "", "any"),
            ("POST /v1/vector_stores/{id}/files", Key, "Adds a file", "any", "any"),
            ("POST /v1/vector_stores/{id}/file_batches", Key, "Adds several files", "any", "any"),
            ("POST /v1/vector_stores/{id}/search", Key, "Searches a store", "any", "any"),
            ("GET /v1/vector_stores/{id}/{*rest}", Key, "OpenAI's other addresses for the files in a store", "", "any"),
            ("POST /v1/vector_stores/{id}/{*rest}", Key, "The same for changes, such as files/FILE", "any", "any"),
            ("DELETE /v1/vector_stores/{id}/{*rest}", Key, "Takes a file out of a store", "", "any"),
        ],
    ),
    (
        "Keys, teams and users in another form",
        "For scripts that already manage some other proxies. They need the gateway's admin key. New ones do better with the dashboard's API.",
        &[
            ("POST /key/generate", Admin, "Makes a key", "any", "any"),
            ("POST /key/update", Admin, "Changes a key", "any", "any"),
            ("POST /key/delete", Admin, "Revokes keys", "any", "any"),
            ("POST /key/block", Admin, "Refuses a key for now", "any", "any"),
            ("POST /key/unblock", Admin, "Allows it again", "any", "any"),
            ("GET /key/list", Admin, "Lists the keys, in pages", "", "any"),
            ("POST /team/new", Admin, "Makes a team", "any", "any"),
            ("POST /team/update", Admin, "Changes a team", "any", "any"),
            ("POST /team/delete", Admin, "Removes teams", "any", "any"),
            ("GET /team/list", Admin, "Lists the teams with their members", "", "any"),
            ("POST /team/member_add", Admin, "Puts people in a team", "any", "any"),
            ("POST /team/member_delete", Admin, "Takes someone out of a team", "any", "any"),
            ("POST /user/new", Admin, "Adds a user, with a key unless auto_create_key is false", "any", "any"),
            ("POST /user/update", Admin, "Changes a user", "any", "any"),
            ("POST /user/delete", Admin, "Removes users", "any", "any"),
            ("GET /user/list", Admin, "Lists the users", "", "any"),
        ],
    ),
    (
        "The key itself",
        "What a key can ask about itself.",
        &[
            ("GET /v1/key", Key, "Shows what the key may use, its limits and what is left of them", "", "OwnKey"),
            ("GET /team/info", Key, "What the key's team spent and may spend, in that form", "", "any"),
            ("GET /user/info", Key, "What the key's user spent and may spend, in that form", "", "any"),
            ("GET /spend/logs", Key, "The key's requests in that form, or everyone's with the admin key", "", "any"),
            ("GET /global/spend", Admin, "What everything together has cost, in that form", "", "any"),
            ("GET /key/info", Key, "The same in the form that some other proxies use", "", "any"),
        ],
    ),
    (
        "MCP",
        "The tools of all servers that the key may use, over MCP's streamable HTTP.",
        &[
            ("POST /mcp", Key, "Every server together", "any", "any"),
            ("GET /mcp", Key, "Messages from servers, as a stream", "", ""),
            ("DELETE /mcp", Key, "Ends a session", "", ""),
            ("POST /mcp/{servers}", Key, "Only the named servers, with commas between them. /{servers}/mcp works too", "any", "any"),
            ("GET /mcp-rest/tools/list", Key, "Lists the tools, without the protocol", "", "any"),
            ("POST /v1/search", Key, "Searches the web with the key's first search service", "WebSearch", "any"),
            ("POST /v1/search/{name}", Key, "Searches the web with one of them", "WebSearch", "any"),
            ("POST /mcp-rest/tools/call", Key, "Calls a tool, without the protocol", "ToolCall", "any"),
            ("GET /mcp/{servers}", Key, "Messages from these servers, as a stream", "", ""),
            ("DELETE /mcp/{servers}", Key, "Ends a session", "", ""),
        ],
    ),
    (
        "A2A",
        "Agents that the key may use, over the A2A protocol in versions 1.0 and 0.3.",
        &[
            ("GET /a2a", Key, "Lists the agents with their cards", "", "any"),
            ("GET /v1/agents", Key, "The same list", "", "any"),
            ("GET /a2a/{agent}", Key, "The agent's card, which is also at /a2a/{agent}/.well-known/agent-card.json", "", "any"),
            ("POST /a2a/{agent}", Key, "Every method of the protocol over JSON-RPC. Its plain HTTP addresses, such as /a2a/{agent}/message:send and /a2a/{agent}/tasks/{id}, work too", "any", "any"),
        ],
    ),
];

const QUERIES: &[(&str, &[Field])] = &[
    (
        "GET /admin/api/usage",
        &[
            (
                "days",
                "integer",
                "How many days, today included. 30 if left out",
            ),
            (
                "by",
                "string",
                "What a row stands for: key, team, organization, user, customer, tag, provider or model, which is the default",
            ),
            (
                "split",
                "string",
                "Splits each row further by another of these, such as each user by model",
            ),
            ("name", "string", "Only the rows with this name"),
            ("format", "string", "csv gives a table for spreadsheets"),
        ],
    ),
    (
        "GET /admin/api/performance",
        &[("hours", "integer", "How far back to look. 24 if left out")],
    ),
    (
        "GET /admin/api/requests",
        &[
            ("app", "string", "The name of a key"),
            ("team", "string", "The name of a team"),
            ("user", "string", "The name of a user"),
            (
                "model",
                "string",
                "A model, by its name here or at the provider",
            ),
            ("provider", "string", "A provider's name"),
            ("customer", "string", "A customer of the app"),
            ("tag", "string", "A tag"),
            ("outcome", "string", "Such as completed or over_budget, or several with commas between them"),
            ("guardrail", "string", "Only those in which this guardrail found something, or * for any"),
            ("id", "string", "A request's ID, here or at the provider"),
            ("kind", "string", "tools for calls of MCP tools, agents for those of agents, or models for the others"),
            ("chain", "string", "Only those in this chain"),
            ("since_ms", "integer", "From this moment on, in milliseconds since 1970"),
            ("until_ms", "integer", "Until just before this moment"),
            ("offset", "integer", "How many to skip"),
            ("limit", "integer", "At most 500. 50 if left out"),
        ],
    ),
    (
        "GET /admin/api/chains",
        &[
            ("app", "string", "The name of a key"),
            ("since_ms", "integer", "From this moment on, in milliseconds since 1970"),
            ("offset", "integer", "How many to skip"),
            ("limit", "integer", "At most 200. 50 if left out"),
        ],
    ),
    (
        "GET /mcp-rest/tools/list",
        &[(
            "server_id",
            "string",
            "The name of a server, or several with commas between them. All if left out",
        )],
    ),
    (
        "GET /admin/api/audit",
        &[
            ("before_ms", "integer", "Only changes before this time"),
            ("search", "string", "Words in who did it, what they did or to what"),
            ("limit", "integer", "At most 500. 50 if left out"),
        ],
    ),
];

const LIMITS: &[Field] = &[
    (
        "budget_micros",
        "integer",
        "The most to spend ever, in millionths of a dollar",
    ),
    (
        "daily_budget_micros",
        "integer",
        "The most to spend each day, in UTC",
    ),
    (
        "weekly_budget_micros",
        "integer",
        "The most to spend each week, from Monday",
    ),
    (
        "monthly_budget_micros",
        "integer",
        "The most to spend each calendar month",
    ),
    (
        "requests_per_minute",
        "integer",
        "The most requests that may start in a minute",
    ),
    (
        "tokens_per_minute",
        "integer",
        "The most tokens in a minute, both ways",
    ),
    (
        "parallel_requests",
        "integer",
        "The most requests that may run at once",
    ),
    (
        "tool_calls_per_minute",
        "integer",
        "The most calls of MCP tools in a minute",
    ),
    (
        "temporary_budget",
        "TemporaryBudget?",
        "Raises the budgets for a while",
    ),
];

const TOTALS: &[Field] = &[
    ("spent_micros", "integer", "Spent in total"),
    ("spent_today_micros", "integer", "Spent today, in UTC"),
    ("spent_this_week_micros", "integer", "Spent since Monday"),
    ("spent_this_month_micros", "integer", "Spent this month"),
    (
        "held_micros",
        "integer",
        "Held for running requests until their real cost is known",
    ),
    ("open_requests", "integer", "Requests that are running now"),
];

/// The fields of a schema, whose first part may be shared with others.
const SCHEMAS: &[(&str, &[&[Field]])] = &[
    ("Error", &[&[("error", "ErrorDetail", "")]]),
    (
        "ErrorDetail",
        &[&[(
            "message",
            "string",
            "What is wrong, and what to do about it",
        )]],
    ),
    ("Name", &[&[("name", "string", "")]]),
    ("Id", &[&[("id", "string", "")]]),
    ("Url", &[&[("url", "string", "")]]),
    ("Limits", &[LIMITS]),
    ("WholeLimits", &[WHOLE]),
    (
        "TemporaryBudget",
        &[&[
            ("add_micros", "integer", "Required"),
            ("until_ms", "integer", "In milliseconds since 1970. Required"),
        ]],
    ),
    (
        "Budget",
        &[&[
            ("scope", "string", "Such as key, team or provider"),
            ("name", "string", ""),
            ("period", "string", "daily, weekly, monthly or lifetime"),
            ("budget_micros", "integer", ""),
            ("spent_micros", "integer", ""),
            ("held_micros", "integer", "Held for running requests"),
            ("remaining_micros", "integer", ""),
        ]],
    ),
    (
        "Reset",
        &[&[
            ("kind", "string", "key, user, team, team_member, organization, customer, tag, provider or gateway. Required"),
            ("name", "string", "A member is named TEAM/USER. Not needed for the gateway"),
        ]],
    ),
    ("Customer", &[CUSTOMER]),
    ("CustomerRecord", &[RECORD, CUSTOMER, TOTALS]),
    ("Tag", &[TAG]),
    ("TagRecord", &[RECORD, TAG, TOTALS]),
    ("ModelGroup", &[&[("routes", "[string]", "Models and groups. Required")]]),
    (
        "OwnKey",
        &[
            &[
                ("object", "string", ""),
                ("name", "string", ""),
                ("user", "string?", ""),
                ("team", "string?", ""),
                ("tags", "[string]", ""),
                ("allowed_routes", "[string]", ""),
                ("remaining_micros", "integer?", "The least that any of its budgets has left"),
                ("budgets", "[Budget]", ""),
                ("rate_limits", "[any]", ""),
            ],
            TOTALS,
        ],
    ),
    (
        "ChosenKey",
        &[&[("key", "string?", "The new key, if you want to choose it. RelayOrb makes one if it's left out")]],
    ),
    ("Totals", &[TOTALS]),
    (
        "Whole",
        &[WHOLE, &[("totals", "Totals", "")]],
    ),
    ("KeySettings", &[KEY, LIMITS]),
    (
        "NewKey",
        &[&[
            ("name", "string", "Required"),
            ("settings", "KeySettings", "Required"),
            (
                "expires_ms",
                "integer?",
                "When it stops working, in milliseconds since 1970",
            ),
            ("key", "string?", "The key itself, if clients already have one. RelayOrb makes one if it's left out"),
        ]],
    ),
    (
        "MadeKey",
        &[&[
            ("name", "string", ""),
            ("key", "string", "The key itself, which can't be read again"),
        ]],
    ),
    (
        "KeyInfo",
        &[
            &[
                ("app", "string", "The key's name"),
                (
                    "source",
                    "string",
                    "config if it's in the config file, otherwise key",
                ),
                ("reserved_micros", "integer", "The same as held_micros"),
                (
                    "remaining_micros",
                    "integer?",
                    "What the tightest of its own budgets has left",
                ),
                ("created_ms", "integer?", ""),
                ("expires_ms", "integer?", ""),
                ("revoked_ms", "integer?", ""),
            ],
            KEY,
            LIMITS,
            TOTALS,
        ],
    ),
    (
        "Overview",
        &[&[
            ("version", "string", ""),
            ("now_ms", "integer", ""),
            ("apps", "[KeyInfo]", "The keys"),
            ("daily", "[DailySpend]", ""),
            (
                "whole",
                "Whole?",
                "The limits on everything, for those who may see them",
            ),
            ("routes", "[any]", "The models"),
            ("pools", "{Pool}", ""),
            ("model_groups", "{[string]}", "Lists of models that keys and limits can name"),
            ("managed_model_groups", "[string]", "Those that can be changed here"),
            (
                "managed_pools",
                "[string]",
                "Pools that can be changed here",
            ),
            ("file_pools", "[string]", "Pools in the config file. Changing one here replaces it until the change is removed"),
            ("prices", "any", ""),
            ("warnings", "[string]", ""),
        ]],
    ),
    (
        "DailySpend",
        &[&[
            ("day", "integer", "Days since 1970"),
            ("app", "string", ""),
            ("spent_micros", "integer", ""),
        ]],
    ),
    (
        "Me",
        &[&[
            ("name", "string", ""),
            ("operator", "boolean", "Whether this is the admin key"),
            ("role", "string", "admin, viewer or member"),
            ("teams", "{string}", "The role in each team: lead or member"),
            ("organizations", "[string]", "Those whose teams they manage"),
            ("member_of", "[string]", "The teams they are in themselves, without those of organizations they manage"),
            ("needs_team", "boolean", "Whether each of their keys has to name one of their teams"),
            ("version", "string", ""),
        ]],
    ),
    ("Team", &[&[TEAM_LIMITS], TEAM, GRANTS]),
    ("User", &[USER]),
    ("Organization", &[ORGANIZATION, GRANTS]),
    (
        "OrganizationRecord",
        &[
            &[("name", "string", ""), ("created_ms", "integer", "")],
            ORGANIZATION,
            GRANTS,
            TOTALS,
        ],
    ),
    (
        "OrganizationWithTeams",
        &[&[
            ("organization", "OrganizationRecord", ""),
            ("teams", "[string]", ""),
            ("admins", "[string]", "The users who run it"),
        ]],
    ),
    (
        "ChangedUser",
        &[
            USER,
            &[(
                "was",
                "User",
                "The settings that the change started from. It's refused if they are others now",
            )],
        ],
    ),
    (
        "TeamRecord",
        &[
            &[
                ("name", "string", ""),
                ("created_ms", "integer", ""),
                TEAM_LIMITS,
            ],
            TEAM,
            GRANTS,
            TOTALS,
        ],
    ),
    (
        "UserRecord",
        &[
            &[("name", "string", ""), ("created_ms", "integer", "")],
            USER,
            TOTALS,
        ],
    ),
    (
        "TeamWithMembers",
        &[&[("team", "TeamRecord", ""), ("members", "[Member]", "")]],
    ),
    (
        "Member",
        &[&[("name", "string", ""), ("role", "string", "lead or member")]],
    ),
    ("Membership", &[&[("role", "string", "lead or member")]]),
    (
        "SignInLink",
        &[&[
            ("name", "string", ""),
            ("path", "string", "Put the gateway's address in front"),
        ]],
    ),
    ("Link", &[&[("link", "string", "The secret after #link=")]]),
    (
        "WaysToSignIn",
        &[&[
            ("admin_key", "boolean", ""),
            ("sso", "string?", "The name of the single sign-on"),
        ]],
    ),
    (
        "Performance",
        &[&[
            ("route", "string", "The model's name here"),
            ("provider", "string", ""),
            ("model", "string", "Its name at the provider"),
            ("requests", "integer", "Those that reached the provider"),
            ("failed", "integer", "Those that it refused or didn't answer"),
            ("typical_ms", "integer?", "Half of the answers were complete by then"),
            ("slow_ms", "integer?", "95 of 100 answers were complete by then"),
        ]],
    ),
    (
        "UsageRow",
        &[&[
            ("day", "integer", "Days since 1970"),
            ("date", "string", "The same day, such as 2026-12-26"),
            ("split", "string?", "What `split` asked for"),
            ("name", "string", ""),
            ("requests", "integer", ""),
            ("input_tokens", "integer", ""),
            ("output_tokens", "integer", ""),
            ("spent_micros", "integer", ""),
        ]],
    ),
    (
        "Request",
        &[&[
            (
                "id",
                "string",
                "Also in the answer's x-relayorb-request-id header",
            ),
            ("started_ms", "integer", ""),
            ("took_ms", "integer", "Empty while it runs"),
            ("app", "string", "The key"),
            ("team", "string", ""),
            ("user", "string", ""),
            ("route", "string?", "The model's name here"),
            ("provider", "string?", ""),
            ("model", "string?", "The model's name at the provider"),
            ("outcome", "string", ""),
            ("provider_status", "integer?", ""),
            ("provider_request_id", "string?", ""),
            (
                "reserved_micros",
                "integer?",
                "The most it could cost, which was held",
            ),
            ("cost_micros", "integer?", ""),
            ("usage", "any", "Tokens and other units"),
            (
                "retry_of",
                "string?",
                "The first attempt, if this is another",
            ),
            ("batch", "string", "The batch that this pays for"),
            ("customer", "string", "The customer of the app"),
            ("tags", "[string]", ""),
            ("guardrails", "any", "What guardrails found and did, without the text"),
            ("chain", "string", "The chain of agents' calls that it belongs to"),
            ("parent", "string", "The call of an agent that made it"),
        ]],
    ),
    (
        "RequestContent",
        &[&[
            ("keeps", "boolean", "Whether logging.keep_content_days is set"),
            ("kept", "boolean", "Whether there is any for this request. The rest is missing if not"),
            ("input", "[any]", "Messages with role, content and tool_calls"),
            ("output", "[any]", "The same for the answer"),
            ("truncated", "boolean", "Whether something was left out because it was too long"),
            ("saved_ms", "integer", ""),
            ("expires_ms", "integer", "When it is removed"),
        ]],
    ),
    (
        "LogDestination",
        &[&[
            ("type", "string", "Required. opentelemetry, langfuse, tracing, datadog, webhook, s3, slack, microsoft_teams, pagerduty or email. Each takes the same fields as in the config file"),
            ("only", "LogAudience", "Whose requests it gets. Everyone's if left out"),
            ("except", "LogAudience", ""),
            ("content", "boolean", "Whether with prompts and answers. As the config file says if left out"),
            ("endpoint", "string", "For opentelemetry, or for s3 that isn't Amazon's"),
            ("headers_env", "string", "For opentelemetry, the variable with its headers"),
            ("url", "string", "For langfuse, tracing, webhook and pagerduty"),
            ("service", "string", "For tracing: arize, braintrust, langsmith, mlflow, opik, phoenix, posthog or weave"),
            ("project", "string", "For langfuse, the public key. For tracing, the project's name, or the experiment's ID in MLflow"),
            ("space", "string", "For tracing: Arize's space ID, Opik's workspace or Weave's entity"),
            ("secret_key_env", "string", "For langfuse"),
            ("site", "string", "For datadog"),
            ("api_key_env", "string", "For datadog and tracing"),
            ("ml_app", "string", "For datadog"),
            ("secret_env", "string", "For webhook"),
            ("requests", "boolean", "For webhook"),
            ("alerts", "boolean", "For webhook"),
            ("bucket", "string", "For s3"),
            ("region", "string", "For s3"),
            ("prefix", "string", "For s3"),
            ("access_key_id_env", "string", "For s3"),
            ("secret_access_key_env", "string", "For s3"),
            ("every_seconds", "integer", "For s3"),
            ("webhook_env", "string", "For slack and microsoft_teams, the variable with the address"),
            ("routing_key_env", "string", "For pagerduty"),
            ("server", "string", "For email, such as smtp.example.com:587"),
            ("username", "string", "For email"),
            ("password_env", "string", "For email"),
            ("from", "string", "For email"),
            ("to", "[string]", "For email"),
            ("owners", "boolean", "For email, whether those who have a budget hear about it too"),
        ]],
    ),
    (
        "LogAudience",
        &[&[
            ("teams", "[string]", "Names, which may end in *"),
            ("keys", "[string]", ""),
        ]],
    ),
    ("RealCost", &[&[("cost_micros", "integer", "Required")]]),
    (
        "Change",
        &[&[
            ("id", "string", ""),
            ("at_ms", "integer", ""),
            ("actor", "string", "Who made it"),
            ("action", "string", "Such as key.create"),
            ("target", "string", ""),
            ("detail", "any", "What changed"),
        ]],
    ),
    (
        "ProviderInfo",
        &[&[
            ("name", "string", ""),
            ("title", "string", ""),
            ("key_env", "string?", "The variable with its key"),
            ("ready", "boolean", "Whether that is set"),
            ("connects", "boolean", "Whether a key is all it needs"),
            ("outside", "boolean", "Whether it is set where the gateway runs, and not here"),
            ("models", "[string]", "Models with a known price"),
        ]],
    ),
    (
        "ProviderKey",
        &[&[("value", "string", "The key. Required")]],
    ),
    (
        "Connect",
        &[&[(
            "key",
            "string",
            "The provider's key. Leave it out if it is set where the gateway runs",
        )]],
    ),
    (
        "Connected",
        &[&[
            ("provider", "string", ""),
            ("models", "integer", "How many of its models work now"),
        ]],
    ),
    (
        "SavedKey",
        &[&[
            ("name", "string", "The variable that it stands for"),
            ("readable", "boolean", "False if the admin key has changed since"),
            ("used", "boolean", "False if the variable is also set where the gateway runs"),
        ]],
    ),
    (
        "Route",
        &[&[
            ("provider", "string", "Required"),
            (
                "model",
                "string",
                "The model's name at the provider. Required",
            ),
            (
                "key_env",
                "string",
                "The variable with the key, if it isn't the usual one",
            ),
            (
                "base_url",
                "string",
                "The address, if it isn't the usual one",
            ),
            (
                "allow_http",
                "boolean",
                "Lets the key go there over plain HTTP, also outside a private network",
            ),
            ("region", "string", "For Bedrock and Vertex"),
            ("project", "string", "For Vertex"),
            (
                "retries",
                "integer",
                "How often to try again after a failure",
            ),
            (
                "cooldown_seconds",
                "integer",
                "How long a failing model is tried last",
            ),
            (
                "allowed_failures",
                "integer",
                "Failures within a minute that don't count as failing yet",
            ),
            (
                "timeout_seconds",
                "integer",
                "How long to wait for the answer to begin",
            ),
            ("fallbacks", "[string]", "What to try next if it fails"),
            ("price_as", "string", "The model whose prices apply"),
            ("context_tokens", "integer", ""),
            ("max_output_tokens", "integer", ""),
            (
                "max_web_searches",
                "integer",
                "The most searches in one request",
            ),
            (
                "prices",
                "Prices",
                "Your own prices, instead of the price list's",
            ),
            (
                "cache_prompt",
                "boolean",
                "Asks Claude to cache long prompts",
            ),
            ("max_web_fetches", "integer", "The most pages that Claude may fetch in one request. None unless it's set"),
            ("run_code", "boolean", "Lets models run code on the provider's machines"),
            ("max_file_searches", "integer", "The most searches of vector stores in one request. Any number turns the stores on"),
            ("vector_store_gb", "integer", "How much the vector stores may hold together"),
            ("defaults", "any", "Settings for requests that don't choose their own"),
            ("extra_fields", "[string]", "Fields that clients may send although RelayOrb doesn't know them"),
            ("headers", "{string}", "For the provider. ${NAME} stands for a variable"),
            ("forward_headers", "[string]", "Headers of the client's that go to the provider"),
            ("tags", "[string]", "Which requests this is for, when a pool has more than one route"),
            ("mirror", "Mirror", "Sends a copy of some requests to another model"),
            ("unlisted", "Unlisted", "For a name with *: takes models without a known price too, at this one"),
        ]],
    ),
    (
        "Unlisted",
        &[&[
            ("prices", "Prices", "What such a model costs. Required"),
            ("context_tokens", "integer", "The longest prompt. 200,000 if left out"),
            ("max_output_tokens", "integer", "The longest answer. 32,000 if left out"),
        ]],
    ),
    (
        "Mirror",
        &[&[
            ("route", "string", "Required"),
            ("percent", "integer", "Of how many requests. Required"),
        ]],
    ),
    (
        "Prices",
        &[
            PRICES,
            &[
                ("web_search_micros_per_call", "integer", ""),
                (
                    "long_context",
                    "LongContext",
                    "Other prices for long prompts",
                ),
                ("media", "any", "Prices of images, videos, audio and searches"),
                ("batch", "Prices", "Other prices in batches"),
                ("priority", "Prices", "Other prices for priority processing"),
            ],
        ],
    ),
    (
        "LongContext",
        &[
            PRICES,
            &[("above_input_tokens", "integer", "Where these prices begin")],
        ],
    ),
    (
        "Pool",
        &[&[
            ("routes", "{integer}", "Models and their weights"),
            ("fallbacks", "[string]", "What to try after all of them"),
            ("fallbacks_need_access", "boolean", "Skips fallbacks that a key may not use by itself"),
            ("strategy", "string", "weighted, fastest, cheapest or least_busy"),
            ("session_affinity", "boolean", "Keeps a conversation on one model"),
            ("hard_routes", "[string]", "Models for hard prompts. The others get the easy ones"),
            ("mirror", "Mirror?", "Sends a copy of some requests to another model"),
        ]],
    ),
    (
        "WhatToCheck",
        &[&[("routes", "[string]", "All if left out. A name may end in *")]],
    ),
    (
        "Checks",
        &[&[
            ("routes", "[RouteCheck]", ""),
            (
                "every_seconds",
                "integer?",
                "How often the gateway checks by itself",
            ),
            (
                "daily_budget_micros",
                "integer",
                "The most that checks may spend each day",
            ),
        ]],
    ),
    (
        "RouteCheck",
        &[&[
            ("name", "string", ""),
            ("cooling", "boolean", "Whether it's tried last for now"),
            (
                "working",
                "boolean?",
                "Null if it can't be checked or never was",
            ),
            ("message", "string?", ""),
            ("milliseconds", "integer?", ""),
            ("checked_ms", "integer?", ""),
        ]],
    ),
    (
        "McpServers",
        &[&[
            ("servers", "[any]", ""),
            ("address", "string?", "The gateway's address"),
            ("can_sign_in", "boolean", ""),
        ]],
    ),
    (
        "ToolCall",
        &[&[
            ("name", "string", "Required"),
            ("server_id", "string?", "The server's name. Not needed if it's in front of the tool's name"),
            ("arguments", "any", "What the tool's input schema asks for"),
        ]],
    ),
    (
        "UserToken",
        &[&[
            ("header", "string", "Authorization if left out"),
            ("prefix", "string", "Put in front of the token. Bearer and a space if left out"),
            ("help", "string", "Tells people where they get a token"),
        ]],
    ),
    (
        "WebSearch",
        &[&[
            ("query", "string", ""),
            ("max_results", "integer?", "Up to 10, and 5 if left out"),
            ("search_domain_filter", "[string]?", "Only these domains. With a dash in front, never that one"),
            ("country", "string?", "Two letters, such as US"),
        ]],
    ),
    (
        "McpServer",
        &[&[
            ("type", "string", "http, sse or stdio"),
            ("url", "string", ""),
            ("headers", "{string}", "${NAME} stands for a variable"),
            (
                "command",
                "string",
                "A program instead of an address. Only in the config file",
            ),
            ("args", "[string]", ""),
            ("env", "{string}", ""),
            ("cwd", "string", ""),
            ("shared", "boolean", "Runs one program for all keys"),
            ("description", "string", ""),
            ("openapi", "string", "Where the OpenAPI file of a REST API is. Its operations become the tools"),
            ("search", "string", "A service that searches the web: brave, exa, firecrawl, linkup, perplexity, searxng, serper or tavily"),
            ("key_env", "string", "The variable with the search service's key, if it isn't the usual one"),
            ("user_token", "UserToken", "Each person enters a token of their own"),
            ("oauth", "Oauth", "How to sign in to the server"),
            (
                "forward_headers",
                "[string]",
                "Headers that clients may set",
            ),
            ("allowed_tools", "[string]", "All if left out"),
            ("blocked_tools", "[string]", ""),
            ("everyone", "boolean", "Lets every key use it"),
            ("timeout_seconds", "integer", ""),
            ("call_price_micros", "integer", "What a call costs"),
            ("tool_prices_micros", "{integer}", "Prices of single tools"),
        ]],
    ),
    (
        "Agents",
        &[&[
            ("agents", "[AgentInfo]", ""),
            ("address", "string?", "The gateway's address"),
            ("can_sign_in", "boolean", ""),
            ("handling", "AgentHandling", "What the config says about all agents"),
        ]],
    ),
    (
        "AgentHandling",
        &[&[
            ("max_depth", "integer", "How many agents can be at work for each other in one chain"),
            ("max_calls", "integer", "How many calls one call of an agent can lead to"),
            ("task_hours", "integer", "How long an agent can go on with a task"),
            ("allow_private_webhooks", "boolean", ""),
            ("callers_access", "boolean", "Lets every agent use only what its caller may use too"),
        ]],
    ),
    (
        "AgentInfo",
        &[&[
            ("name", "string", ""),
            ("url", "string?", ""),
            ("sign_in", "string?", "Whose account is used, if it needs one"),
            ("signed_in", "boolean", ""),
            ("takes_token", "boolean", ""),
            ("everyone", "boolean", ""),
            ("blocked", "boolean", ""),
            ("blocked_here", "boolean", "Blocked here rather than in the config file"),
            ("public_card", "boolean", ""),
            ("call_price_micros", "integer?", ""),
            ("token_prices", "AgentPrices?", ""),
            ("max_cost_micros", "integer?", ""),
            ("models", "[string]", ""),
            ("mcp", "[string]", ""),
            ("agents", "[string]", ""),
            ("limits", "Limits", ""),
            ("guardrails", "[string]", ""),
            ("managed", "boolean", "Made here rather than in the config file"),
            ("settings", "Agent?", "Only for admins"),
        ]],
    ),
    (
        "AgentState",
        &[&[
            ("state", "string", "ready, sign_in or failed"),
            ("reason", "string", "Why it can't be used"),
            ("title", "string?", "The name in its card"),
            ("description", "string?", ""),
            ("version", "string?", ""),
            ("provider", "string?", ""),
            ("skills", "[any]", ""),
            ("protocol", "string", "The version of A2A that it speaks"),
            ("binding", "string", "JSONRPC or HTTP+JSON"),
            ("streams", "boolean", ""),
        ]],
    ),
    (
        "Agent",
        &[&[
            ("url", "string", "Where the agent is. Required"),
            ("aliases", "[string]", "Other names under which clients find it"),
            ("card_url", "string", "Where its card is, if not at the usual place"),
            ("card", "any", "Replaces fields of its card, or stands for one that it doesn't have"),
            ("protocol", "string", "1.0 or 0.3, for an agent whose card doesn't say it"),
            ("headers", "{string}", "Sent with every request. ${NAME} stands for a variable"),
            ("forward_headers", "[string]", "Headers that clients may set, as x-a2a-<agent>-<header>"),
            ("oauth", "Oauth", "How to sign in to the agent"),
            ("user_token", "UserToken", "Each person enters a token of their own"),
            ("cloud", "any", "Signs in with the gateway's cloud account. Only in the config file"),
            ("everyone", "boolean", "Lets every key use it"),
            ("public_card", "boolean", "Shows its card without a key"),
            ("blocked", "boolean", "Refuses every message to it"),
            ("timeout_seconds", "integer", "How long it may stay silent"),
            ("limits", "Limits", "For all keys together"),
            ("call_price_micros", "integer", "What a message costs"),
            ("token_prices", "AgentPrices", ""),
            ("guardrails", "[string]", "Optional guardrails that check its messages"),
            ("models", "[string]", "Models that it may use on its caller's budget"),
            ("mcp", "[string]", "MCP servers or tools that it may use on its caller's budget"),
            ("agents", "[string]", "Agents that it may call on its caller's budget"),
            ("callers_access", "boolean", "Lets it use only what its caller may use too"),
            ("max_cost_micros", "integer", "The most that one message may cost with all it leads to"),
            ("max_calls", "integer", "The most calls that one message may lead to"),
        ]],
    ),
    (
        "AgentPrices",
        &[&[
            ("input_micros_per_million", "integer", ""),
            ("output_micros_per_million", "integer", ""),
            ("max_output_tokens", "integer", "What an answer is charged for at most"),
        ]],
    ),
    ("Chains", &[&[("chains", "[Chain]", "The latest first")]]),
    ("Chain", &[CHAIN]),
    (
        "ChainWithSteps",
        &[
            CHAIN,
            &[
                ("steps", "[any]", "Requests, each after the one that led to it, with its depth and total_micros, which is its cost with all that it led to"),
                ("more", "boolean", "Whether the chain has more steps than these"),
            ],
        ],
    ),
    (
        "Oauth",
        &[&[
            ("sign_in", "string", "Whose account is used. Required"),
            ("client_id", "string", ""),
            ("client_secret_env", "string", ""),
            ("scopes", "[string]", ""),
            ("token_url", "string", ""),
            ("authorize_url", "string", ""),
            (
                "names_resource",
                "boolean",
                "Whether requests to the sign-in server name the MCP server",
            ),
        ]],
    ),
    (
        "PromptInfo",
        &[&[
            ("name", "string", ""),
            ("managed", "boolean", "False if it's in the config file"),
            ("active", "integer", "The version that requests get"),
            (
                "variables",
                "[string]",
                "What a request has to send in prompt_variables",
            ),
            ("description", "string?", ""),
            ("model", "string?", ""),
            ("versions", "[SavedPrompt]?", "The oldest first"),
        ]],
    ),
    (
        "Guardrails",
        &[&[
            ("guardrails", "[GuardrailInfo]", ""),
            ("kinds", "any", "By type of guardrail, what it can find"),
        ]],
    ),
    (
        "GuardrailInfo",
        &[&[
            ("name", "string", ""),
            ("type", "string?", ""),
            ("description", "string?", ""),
            ("optional", "boolean", "Runs only for those who name it"),
            ("except", "[string]", "Teams and users that it leaves alone"),
            ("action", "string?", ""),
            ("check", "[string]?", "What it reads"),
            ("managed", "boolean", "Made here rather than in the config file"),
            ("problem", "string?", "Why it can't work"),
            ("recent", "any", "What it did in the last 7 days"),
            ("settings", "Guardrail?", "Only for admins"),
        ]],
    ),
    (
        "Guardrail",
        &[&[
            ("type", "string", "Required. personal_data, secrets, prompt_attacks, words, tools, moderation, presidio, bedrock, lakera, azure_content_safety, model_armor or service"),
            ("description", "string", ""),
            ("optional", "boolean", "Runs only for the keys, teams, users and requests that name it"),
            ("except", "[string]", "Teams and users that it leaves alone, such as team:legal"),
            ("with", "[string]", "Others that run whenever this one does"),
            ("check", "[string]", "prompts, tool_results, answers or tool_calls"),
            ("action", "string", "block, mask, log or off"),
            ("actions", "{string}", "Other actions for certain kinds of data"),
            ("only", "[string]", "Looks for these kinds of data and no others"),
            ("restore", "boolean", "Whether answers get back what was masked in their prompt"),
            ("words", "[string]", ""),
            ("patterns", "{string}", "Regular expressions, by a name of your choice"),
            ("sensitivity", "string", "low, normal or high"),
            ("allowed_tools", "[string]", ""),
            ("blocked_tools", "[string]", ""),
            ("arguments", "any", "By tool and argument, a regular expression that it must match"),
            ("url", "string", "Where the service is"),
            ("key_env", "string", "The variable that holds the service's key"),
            ("headers", "{string}", "${NAME} stands for a variable"),
            ("timeout_seconds", "integer", ""),
            ("if_down", "string", "block or allow, while the service can't answer"),
            ("settings", "any", "Passed to the service as it is"),
            ("model", "string", ""),
            ("thresholds", "any", "How sure moderation has to be, by category, from 0 to 1. For Azure, how severe, from 1 to 7"),
            ("language", "string", ""),
            ("minimum_score", "any", "How sure Presidio has to be, from 0 to 1"),
            ("project", "string", "The project at Lakera or Google"),
            ("guardrail_id", "string", "The ID of a guardrail in Amazon Bedrock, or of a template of Model Armor"),
            ("version", "string", "Its version. DRAFT if left out"),
            ("region", "string", "For Bedrock and Model Armor"),
            ("if_unreadable", "string", "block or allow, for images and files that can't be read"),
        ]],
    ),
    (
        "GuardrailTrial",
        &[&[
            ("text", "string", "Required"),
            ("place", "string", "Required. prompts, tool_results, answers or tool_calls"),
            ("name", "string?", "Only this guardrail. All that run for everyone if left out"),
            ("settings", "Guardrail?", "A guardrail that isn't saved yet"),
        ]],
    ),
    (
        "GuardrailResult",
        &[&[
            ("text", "string", "What the model would get. Missing if it was blocked"),
            ("blocked", "string", "Why it was blocked"),
            ("found", "[any]", ""),
        ]],
    ),
    ("Prompt", &[PROMPT]),
    (
        "SavedPrompt",
        &[
            &[
                ("version", "integer", ""),
                ("created_ms", "integer", ""),
                ("by", "string", ""),
            ],
            PROMPT,
        ],
    ),
    (
        "PromptMessage",
        &[&[
            ("role", "string", "system, user or assistant. Required"),
            (
                "content",
                "string",
                "{{name}} stands for a variable. Required",
            ),
        ]],
    ),
    (
        "PromptVersion",
        &[&[("name", "string", ""), ("version", "integer", "")]],
    ),
    ("ChosenVersion", &[&[("version", "integer", "Required")]]),
    (
        "Trial",
        &[&[
            ("name", "string", ""),
            ("what", "string", ""),
            ("passed", "boolean", ""),
            ("said", "string", "What the destination answered"),
        ]],
    ),
    (
        "Ready",
        &[&[
            ("status", "string", "ready or not ready"),
            ("db", "string", ""),
            ("database", "string", ""),
            ("version", "string", ""),
        ]],
    ),
    ("KeyModels", &[&[("models", "[RouteCheck]", "")]]),
];

const PROMPT: &[Field] = &[
    ("description", "string", ""),
    (
        "messages",
        "[PromptMessage]",
        "They come before the messages of the request. Required",
    ),
    (
        "model",
        "string",
        "Used instead of the model in the request",
    ),
    (
        "settings",
        "{any}",
        "Other fields of a request, such as temperature, for those that it leaves out",
    ),
];
const KEY: &[Field] = &[
    (
        "allowed_routes",
        "[string]",
        "Models that it may use. * means all",
    ),
    (
        "allowed_mcp",
        "[string]?",
        "MCP servers that it may use, or tools as server/tool",
    ),
    ("allowed_agents", "[string]?", "Agents that it may use"),
    (
        "no_budget",
        "boolean",
        "Works without any budget. Only admins can change it",
    ),
    (
        "needs_pass",
        "boolean",
        "Works only with the pass that an agent got with a message. Only admins can change it",
    ),
    (
        "guardrails",
        "[string]",
        "Optional guardrails that check its requests",
    ),
    ("team", "string?", ""),
    ("user", "string?", ""),
    (
        "cache_ttl_seconds",
        "integer",
        "How long the same request gets the same answer",
    ),
    (
        "cache_similarity",
        "number?",
        "From 0.5 to 1. Also answers from the cache if a prompt means nearly the same",
    ),
    PER_MODEL,
    ("tags", "[string]", "What its requests are for"),
    (
        "blocked",
        "boolean",
        "Refuses the key until it's allowed again",
    ),
    ("note", "string", "For people"),
    (
        "metadata",
        "any",
        "For other programs. RelayOrb only keeps it",
    ),
];
const CHAIN: &[Field] = &[
    (
        "chain",
        "string",
        "The ID of its first request, or the key and the name that the client gave it",
    ),
    ("app", "string", "The key"),
    ("started_ms", "integer", ""),
    ("requests", "integer", ""),
    ("running", "integer", ""),
    ("cost_micros", "integer", "What all of it cost so far"),
    (
        "held_micros",
        "integer",
        "The most that what is running can cost",
    ),
    ("trace_id", "string", ""),
    ("agent", "string", "The first agent"),
];
const PER_MODEL: Field = (
    "per_model",
    "{Limits}",
    "Limits on single models, pools or lists of models",
);
const WHOLE: &[Field] = &[
    ("limits", "Limits", ""),
    PER_MODEL,
    (
        "per_provider",
        "{Limits}",
        "Limits on what goes to each provider",
    ),
    (
        "per_customer",
        "Limits",
        "For each customer without limits of their own",
    ),
];
const RECORD: &[Field] = &[("name", "string", ""), ("created_ms", "integer", "")];
const CUSTOMER: &[Field] = &[
    (
        "limits",
        "Limits",
        "These replace the usual limits for customers",
    ),
    (
        "blocked",
        "boolean",
        "Refuses everything that is for this customer",
    ),
    ("note", "string", "For people"),
];
const TAG: &[Field] = &[("limits", "Limits", "For everything with this tag together")];
const TEAM: &[Field] = &[
    PER_MODEL,
    (
        "per_member",
        "Limits",
        "What each user can use of the team's money",
    ),
    ("members", "{Limits}", "Users whose share is another"),
    (
        "organization",
        "string?",
        "The one that it's in, whose limits hold for it as well",
    ),
];
const ORGANIZATION: &[Field] = &[
    ("limits", "Limits", "For all its teams together"),
    PER_MODEL,
    ("disabled", "boolean", "Stops the keys of all its teams"),
    ("note", "string", "For people"),
];
const TEAM_LIMITS: Field = ("limits", "Limits", "For all its keys together");
const GRANTS: &[Field] = &[
    (
        "allowed_routes",
        "[string]",
        "Models that its keys may use. All if left out",
    ),
    (
        "allowed_mcp",
        "[string]?",
        "MCP servers that its keys may use",
    ),
    (
        "allowed_agents",
        "[string]?",
        "Agents that its keys may use",
    ),
    (
        "guardrails",
        "[string]",
        "Optional guardrails that check their requests",
    ),
];
const USER: &[Field] = &[
    ("role", "string", "admin, viewer or member"),
    ("limits", "Limits", "For all their keys together"),
    PER_MODEL,
    (
        "allowed_routes",
        "[string]",
        "Models that their keys may use. All if left out",
    ),
    (
        "allowed_mcp",
        "[string]?",
        "MCP servers that their keys may use",
    ),
    (
        "allowed_agents",
        "[string]?",
        "Agents that their keys may use",
    ),
    (
        "guardrails",
        "[string]",
        "Optional guardrails that check their requests",
    ),
    ("teams", "{string}", "The role in each team: lead or member"),
    ("organizations", "[string]", "Those whose teams they manage"),
    (
        "personal_keys",
        "boolean",
        "Lets someone who is in teams also have keys that count toward none of them",
    ),
    ("disabled", "boolean", "Stops their keys and signs them out"),
];
const PRICES: &[Field] = &[
    ("input_micros_per_million", "integer", "Required"),
    ("output_micros_per_million", "integer", "Required"),
    ("cache_read_micros_per_million", "integer", ""),
    ("cache_write_micros_per_million", "integer", ""),
    ("cache_write_1h_micros_per_million", "integer", ""),
];

fn schema(kind: &str) -> Value {
    if let Some(kind) = kind.strip_suffix('?') {
        return json!({"anyOf":[schema(kind), {"type":"null"}]});
    }
    if let Some(item) = kind.strip_prefix('[') {
        return json!({"type":"array","items":schema(item.strip_suffix(']').unwrap_or(item))});
    }
    if let Some(item) = kind.strip_prefix('{') {
        let item = schema(item.strip_suffix('}').unwrap_or(item));
        return json!({"type":"object","additionalProperties":item});
    }
    match kind {
        "any" => json!({}),
        "string" | "integer" | "boolean" | "number" => json!({"type":kind}),
        name => json!({"$ref":format!("#/components/schemas/{name}")}),
    }
}

fn object(fields: &[&[Field]]) -> Value {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for (name, kind, says) in fields.iter().flat_map(|part| part.iter()) {
        let mut property = schema(kind);
        if let Some(says) = says.strip_suffix("Required") {
            required.push(*name);
            if !says.is_empty() {
                property["description"] = json!(says.trim());
            }
        } else if !says.is_empty() {
            property["description"] = json!(says);
        }
        properties.insert((*name).to_owned(), property);
    }
    let mut object = json!({"type":"object","properties":properties});
    if !required.is_empty() {
        object["required"] = json!(required);
    }
    object
}

fn operation(group: &str, (call, who, says, body, answer): &Address) -> Value {
    let path = call.split(' ').nth(1).unwrap_or_default();
    let mut parameters: Vec<Value> = path
        .split('{')
        .skip(1)
        .filter_map(|rest| rest.split('}').next())
        .map(|name| json!({"name":name,"in":"path","required":true,"schema":{"type":"string"}}))
        .collect();
    let query = QUERIES.iter().find(|(there, _)| there == call);
    for (name, kind, says) in query.map_or(&[][..], |(_, fields)| fields) {
        parameters.push(json!({"name":name,"in":"query","description":says,"schema":schema(kind)}));
    }
    let content = |kind| json!({"application/json":{"schema":schema(kind)}});
    let status = match *call {
        "POST /admin/api/keys" | "POST /admin/api/users/{name}/link" => "201",
        _ => "200",
    };
    let mut responses = json!({});
    responses[status] = json!({"description":"It worked"});
    if !answer.is_empty() {
        responses[status]["content"] = content(answer);
    }
    let failed = match who {
        Key => "The key is wrong, a limit is reached, or the provider refused the request",
        _ => "What is wrong with the request, or why it isn't allowed",
    };
    responses["4XX"] = json!({"description":failed});
    if *who != Key {
        responses["4XX"]["content"] = content("Error");
    }
    let mut operation = json!({
        "tags":[group],
        "summary":says,
        "operationId":call.to_lowercase().replace([' ', '/', '{', '}', '-'], "_"),
        "responses":responses,
    });
    match who {
        Anyone => operation["security"] = json!([]),
        Key => operation["security"] = json!([{"key":[]}]),
        SignedIn => {
            operation["description"] = json!("Users see and change what their role allows.")
        }
        Viewer => operation["description"] = json!("For admins and viewers."),
        Admin => operation["description"] = json!("For admins."),
        Directory => operation["security"] = json!([{"directory":[]}]),
    }
    if !parameters.is_empty() {
        operation["parameters"] = json!(parameters);
    }
    if !body.is_empty() {
        operation["requestBody"] = json!({"required":true,"content":content(body)});
    }
    operation
}

pub fn description() -> Value {
    let mut paths = Map::new();
    let mut tags = Vec::new();
    for (group, about, addresses) in GROUPS {
        tags.push(json!({"name":group,"description":about}));
        for address in *addresses {
            let (method, path) = address.0.split_once(' ').unwrap_or_default();
            let there = paths.entry(path).or_insert_with(|| json!({}));
            there[method.to_lowercase()] = operation(group, address);
        }
    }
    let schemas: Map<String, Value> = SCHEMAS
        .iter()
        .map(|(name, fields)| ((*name).to_owned(), object(fields)))
        .collect();
    json!({
        "openapi":"3.1.0",
        "info":{
            "title":"RelayOrb",
            "version":env!("CARGO_PKG_VERSION"),
            "description":"The addresses of this gateway. Money is in millionths of a dollar: 1000000 is $1. Times are in milliseconds since 1970.",
            "license":{"name":"Apache-2.0","identifier":"Apache-2.0"},
        },
        "servers":[{"url":"/"}],
        "tags":tags,
        "security":[{"admin":[]}],
        "paths":paths,
        "components":{
            "securitySchemes":{
                "admin":{"type":"http","scheme":"bearer","description":"The admin key, from the variable that admin_key_env names"},
                "directory":{"type":"http","scheme":"bearer","description":"The token from the variable that scim.key_env names"},
                "key":{"type":"http","scheme":"bearer","description":"A key for apps, as made with POST /admin/api/keys"},
            },
            "schemas":schemas,
        },
    })
}

pub fn router() -> Router<Arc<Gateway>> {
    Router::new()
        .route("/openapi.json", get(document))
        .route("/admin/api-docs", get(page))
        .route("/admin/api-docs.js", get(script))
}

async fn document() -> Json<Value> {
    Json(description())
}

async fn page() -> Response {
    part(
        "text/html; charset=utf-8",
        include_str!("dashboard/api.html"),
    )
}

async fn script() -> Response {
    part(
        "text/javascript; charset=utf-8",
        include_str!("dashboard/api.js"),
    )
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, fs, path::Path};

    use serde::de::DeserializeOwned;

    use super::*;
    use crate::gateway::{
        a2a::{settings::TokenPrices, Agent},
        config::{App, Limits, LongContext, Pool, Prices, RouteSettings},
        guard::settings::Guardrail,
        mcp::settings::{Server, UserToken},
        people::{Customer, Organization, Tag, Team, User, Whole},
        prompts::Prompt,
        routing_tests::Harness,
    };

    /// Addresses that aren't for programs, and other names of ones that are described.
    const LEFT_OUT: &[&str] = &[
        "GET /admin",
        "GET /admin/dashboard.css",
        "GET /admin/dashboard.js",
        "GET /admin/login",
        "GET /admin/callback",
        "GET saml::PATH",
        "POST saml::PATH",
        "GET /admin/api-docs",
        "GET /admin/api-docs.js",
        "GET /admin/mcp/connect/{secret}",
        "POST /admin/mcp/connect/{secret}",
        "GET /admin/mcp/callback",
        "GET super::oauth::DOCUMENT",
        "POST /{servers}/mcp",
        "GET /{servers}/mcp",
        "DELETE /{servers}/mcp",
        "GET /health",
        "GET /health/liveliness",
        "GET /health/liveness",
        "GET /health/readiness",
        "GET /metrics",
        "DELETE /a2a/{agent}",
    ];

    /// The part of the text up to the bracket that closes the one it begins after.
    fn inside(text: &str) -> &str {
        let mut depth = 1;
        let end = text.find(|letter| {
            depth += match letter {
                '(' => 1,
                ')' => -1,
                _ => 0,
            };
            depth == 0
        });
        &text[..end.unwrap()]
    }

    fn routes_in(folder: &Path, found: &mut BTreeSet<String>) {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if path.is_dir() {
                routes_in(&path, found);
            }
            if !name.ends_with(".rs") || name.ends_with("tests.rs") {
                continue;
            }
            let text = fs::read_to_string(&path).unwrap();
            let text = text.split("#[cfg(test)]\nmod ").next().unwrap();
            // Batches and files are for clients too, and join the others in http.rs.
            let shared = [
                "http.rs",
                "batches.rs",
                "conversations.rs",
                "files.rs",
                "vector_stores.rs",
                "videos.rs",
            ];
            let api = shared.contains(&name.as_str());
            for route in text.split(".route(").skip(1) {
                let Some((path, methods)) = inside(route).split_once(',') else {
                    continue;
                };
                let path = path.trim().trim_matches('"');
                let whole = path.starts_with("/v2") || path == "/metrics";
                let whole = whole || path.starts_with("/v1");
                let api = api || name == "own_key.rs" && path == "/key";
                let start = if api && !whole { "/v1" } else { "" };
                for method in ["get", "post", "put", "patch", "delete"] {
                    let serves = methods
                        .split(|letter: char| !letter.is_ascii_alphanumeric() && letter != '_')
                        .any(|word| word == method);
                    if serves || method == "get" && methods.trim() == "live()" {
                        found.insert(format!("{} {start}{path}", method.to_uppercase()));
                    }
                }
            }
        }
    }

    #[test]
    fn every_address_is_described() {
        let mut real = BTreeSet::new();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/gateway");
        routes_in(&source, &mut real);
        let described: BTreeSet<String> = GROUPS
            .iter()
            .flat_map(|(.., addresses)| addresses.iter().map(|address| address.0.to_owned()))
            .chain(LEFT_OUT.iter().map(|&address| address.to_owned()))
            .collect();
        let missing: Vec<_> = real.difference(&described).collect();
        assert!(missing.is_empty(), "add to api_docs.rs: {missing:#?}");
        let gone: Vec<_> = described.difference(&real).collect();
        assert!(gone.is_empty(), "take out of api_docs.rs: {gone:#?}");
    }

    /// What the settings accept, which serde says when it refuses a field.
    fn accepts<T: DeserializeOwned>() -> BTreeSet<String> {
        let refused = serde_json::from_value::<T>(json!({"no such field":1})).err();
        let refused = refused.unwrap().to_string();
        let names = refused.split_once("expected").unwrap().1;
        let names = names.split('`').skip(1).step_by(2);
        names.map(str::to_owned).collect()
    }

    #[test]
    fn schemas_have_the_fields_of_the_settings() {
        let described = |name: &str| -> BTreeSet<String> {
            let (_, fields) = SCHEMAS.iter().find(|(there, _)| *there == name).unwrap();
            let fields = fields.iter().flat_map(|part| part.iter());
            fields.map(|(field, ..)| (*field).to_owned()).collect()
        };
        let mut key = accepts::<App>();
        assert!(key.remove("key_env"));
        assert_eq!(key, described("KeySettings"));
        assert_eq!(accepts::<Limits>(), described("Limits"));
        assert_eq!(accepts::<Team>(), described("Team"));
        assert_eq!(accepts::<User>(), described("User"));
        assert_eq!(accepts::<Organization>(), described("Organization"));
        assert_eq!(accepts::<Whole>(), described("WholeLimits"));
        assert_eq!(accepts::<Customer>(), described("Customer"));
        assert_eq!(accepts::<Tag>(), described("Tag"));
        assert_eq!(accepts::<RouteSettings>(), described("Route"));
        assert_eq!(accepts::<Pool>(), described("Pool"));
        assert_eq!(accepts::<Prices>(), described("Prices"));
        assert_eq!(accepts::<LongContext>(), described("LongContext"));
        assert_eq!(accepts::<Prompt>(), described("Prompt"));
        assert_eq!(accepts::<Server>(), described("McpServer"));
        assert_eq!(accepts::<Agent>(), described("Agent"));
        assert_eq!(accepts::<TokenPrices>(), described("AgentPrices"));
        assert_eq!(accepts::<UserToken>(), described("UserToken"));
        assert_eq!(accepts::<Guardrail>(), described("Guardrail"));
    }

    /// Fails if a value has a field or a type that its schema doesn't.
    fn check(document: &Value, schema: &Value, value: &Value, place: &str) {
        if let Some(name) = schema["$ref"].as_str() {
            let schema = document.pointer(name.trim_start_matches('#'));
            return check(
                document,
                schema.unwrap_or_else(|| panic!("{name}")),
                value,
                place,
            );
        }
        if let Some(any) = schema["anyOf"].as_array() {
            if !value.is_null() {
                check(document, &any[0], value, place);
            }
            return;
        }
        match schema["type"].as_str() {
            None => {}
            Some("object") => {
                for (name, value) in value.as_object().unwrap_or_else(|| panic!("{place}")) {
                    let known = schema["properties"].get(name);
                    let known = known.or(schema.get("additionalProperties"));
                    let known = known.unwrap_or_else(|| panic!("{place}.{name} isn't described"));
                    check(document, known, value, &format!("{place}.{name}"));
                }
            }
            Some("array") => {
                for value in value.as_array().unwrap_or_else(|| panic!("{place}")) {
                    check(document, &schema["items"], value, &format!("{place}[]"));
                }
            }
            Some("string") => assert!(value.is_string(), "{place}: {value}"),
            Some("boolean") => assert!(value.is_boolean(), "{place}: {value}"),
            Some("number") => assert!(value.is_number(), "{place}: {value}"),
            Some(_) => assert!(value.is_i64() || value.is_u64(), "{place}: {value}"),
        }
    }

    #[tokio::test]
    async fn answers_look_as_described() {
        let gateway = Harness::start(
            json!({"requests_per_minute":100}),
            &[("main", "openai", "good", json!({}))],
        )
        .await;
        let limits = json!({"limits":{"daily_budget_micros":5_000_000}});
        // A key that has a team and a user.
        let mut shared = String::new();
        for (method, path, body) in [
            ("PUT", "teams/ml", limits.clone()),
            (
                "PUT",
                "users/ana",
                json!({"role":"member","teams":{"ml":"lead"}}),
            ),
            (
                "POST",
                "keys",
                json!({"name":"bot","settings":{"allowed_routes":["main"],
                "budget_micros":1000,"team":"ml","user":"ana"}}),
            ),
            ("PUT", "limits", limits.clone()),
            ("PUT", "customers/acme", limits.clone()),
            ("PUT", "tags/night", limits),
            ("PUT", "model-groups/small", json!({"routes":["main"]})),
            (
                "PUT",
                "prompts/greet",
                json!({"messages":[{"role":"user","content":"Hi {{name}}"}]}),
            ),
            ("POST", "health", json!({})),
        ] {
            let (status, answer) = gateway.admin(method, path, body).await;
            assert!(status.is_success(), "{method} {path}: {answer}");
            if path == "keys" {
                answer["key"].as_str().unwrap().clone_into(&mut shared);
            }
        }
        gateway.chat("main").await;

        let client = reqwest::Client::new();
        let page = client.get(format!("{}/openapi.json", gateway.url));
        let document: Value = page.send().await.unwrap().json().await.unwrap();
        let mut checked = 0;
        for (path, methods) in document["paths"].as_object().unwrap() {
            let schema = &methods["get"]["responses"]["200"]["content"]["application/json"];
            let has_own_tests = path == "/mcp" || path.starts_with("/scim");
            if schema.is_null() || path.contains('{') || has_own_tests {
                continue;
            }
            let key = if path.starts_with("/admin")
                || ["/global/spend", "/key/list", "/team/list", "/user/list"]
                    .contains(&path.as_str())
            {
                "admin-key"
            } else if ["/team/info", "/user/info"].contains(&path.as_str()) {
                &shared
            } else {
                "app-key"
            };
            let answer = client.get(format!("{}{path}", gateway.url));
            let answer = answer.bearer_auth(key).send().await.unwrap();
            assert_eq!(answer.status(), 200, "{path}");
            let answer: Value = answer.json().await.unwrap();
            check(&document, &schema["schema"], &answer, path);
            checked += 1;
        }
        assert!(checked >= 15, "{checked}");
    }
}
