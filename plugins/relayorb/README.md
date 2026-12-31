# RelayOrb

RelayOrb is one free, self-hosted gateway for all your AI models, MCP tools and A2A agents. This plugin helps you set it up for Claude Code, Codex or your own apps, manage keys, teams and budgets, share MCP tools and A2A agents, import an existing setup, and find out why a request was refused. It can also generate a configuration for one app with the routes, request rate and spending budget you choose. It calculates how much a request would reserve and compares it with the app’s remaining budget.

## Install

1. Install RelayOrb on your computer. This needs [Node.js](https://nodejs.org). Without it, use a download from the [release page](https://github.com/khalidsaidi/relayorb/releases/tag/v1.7.0).

   ```sh
   npm install -g @khalidsaidi/relayorb@1.7.0
   ```

2. Say **set up RelayOrb**. After your yes, it starts, its dashboard opens in your browser, and you paste a provider key there. The key never goes through the chat.

## Also

You can also ask Claude to generate a two-route RelayOrb configuration for a support bot with a total budget of five dollars. The plugin also explains how to inspect gateway usage and set up local MCP recording or replay.

The hosted tools use a generic app name and selected configuration settings. The gateway itself runs on your machine. Keep keys, model prompts and recordings in your local environment. [Setup guide](https://relayorb.com/docs) · [Privacy policy](https://relayorb.com/privacy)
