import data from "@/data/providers.json";

export type Provider = {
  name: string;
  title: string;
  /** The variable its key is read from. */
  key: string | null;
  docs: string;
  base_url?: string;
  /** Whether it has these APIs itself. Chat completions work with all of them. */
  responses: boolean;
  embeddings: boolean;
  local?: boolean;
  /** A model for the examples. */
  example: string;
  /** The day it last passed with a real account, or why it hasn't been tried. */
  live?: string;
  live_note?: string;
  not_live?: string;
  notes: string[];
};

export const providers = data as Provider[];

export const getProvider = (name: string) => providers.find(provider => provider.name === name);

/** A route in relayorb.json for the provider's example model. */
export function exampleRoute({ name, example, key, local }: Provider) {
  const route: Record<string, string> = { provider: name, model: example };
  if (name === "azure") {
    route.base_url = "https://YOUR-RESOURCE.openai.azure.com";
    route.price_as = "gpt-6-luna";
    route.key_env = "AZURE_OPENAI_API_KEY";
  } else if (name === "bedrock") {
    route.region = "us-east-1";
  } else if (name === "vertex") {
    route.project = "YOUR-PROJECT";
  } else if (name === "cloudflare") {
    route.base_url = "https://api.cloudflare.com/client/v4/accounts/YOUR_ACCOUNT_ID/ai/v1";
  }
  return { route, needsKey: !local && Boolean(key) };
}
