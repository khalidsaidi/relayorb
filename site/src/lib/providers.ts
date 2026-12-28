import data from "@/data/providers.json";

export type Provider = {
  name: string;
  title: string;
  /** The variable its key is read from. */
  key: string | null;
  docs: string;
  base_url?: string;
  /** Whether it has these APIs itself. Chat completions work with all that have no `only`. */
  responses: boolean;
  embeddings: boolean;
  local?: boolean;
  /** What it offers, if that isn't chat, and the request to show. */
  only?: string[];
  ask?: "embedding" | "image" | "speech" | "transcription";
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

/** A first request to a provider that has no chat. */
export function exampleRequest(kind: Provider["ask"], model: string) {
  const [path, body] = {
    embedding: ["embeddings", { model, input: "Hello" }],
    image: ["images/generations", { model, prompt: "A lighthouse at dawn" }],
    speech: ["audio/speech", { model, input: "Hello", voice: "alloy" }],
    transcription: ["audio/transcriptions", null],
  }[kind ?? "embedding"] as [string, object | null];
  const data = body
    ? `  -H "Content-Type: application/json" \\\n  -d '${JSON.stringify(body)}'${kind === "speech" ? " -o hello.mp3" : ""}`
    : `  -F model=${model} -F file=@recording.mp3`;
  return `curl http://127.0.0.1:8787/v1/${path} \\\n  -H "Authorization: Bearer $RELAYORB_KEY" \\\n${data}`;
}

/** A route in relayorb.json for the provider's example model. */
export function exampleRoute({ name, example, key, local }: Provider) {
  const route: Record<string, unknown> = { provider: name, model: example };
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
  } else if (name === "databricks") {
    route.base_url = "https://YOUR_WORKSPACE/ai-gateway/mlflow/v1";
  } else if (name === "watsonx") {
    route.project = "YOUR-PROJECT-ID";
  } else if (name === "sagemaker") {
    route.region = "us-east-1";
  }
  if (["nebius", "nvidia_nim", "sagemaker"].includes(name)) {
    // Their prices aren't public, or are by the hour.
    Object.assign(route, { context_tokens: 128_000, max_output_tokens: 8_000, prices: { input_micros_per_million: 150_000, output_micros_per_million: 600_000 } });
  }
  return { route, needsKey: !local && Boolean(key) };
}
