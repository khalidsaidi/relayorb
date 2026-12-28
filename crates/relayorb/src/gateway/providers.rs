//! Providers that need nothing in a config but their name. All but a few speak OpenAI's format.

use serde::{de::Error, Deserialize, Deserializer, Serialize, Serializer};

use super::{config::Provider, platforms::Platform, specialists::Format};

/// What sets a provider apart. Each fact comes from its own API reference, or from its own replies
/// in December 2026.
#[derive(Debug, PartialEq, Eq)]
pub struct Named {
    pub name: &'static str,
    pub title: &'static str,
    /// Empty when the address differs for each account, which then sets `base_url`.
    pub base_url: &'static str,
    /// Hosts with the same keys and prices, other than the one in `base_url`.
    pub other_hosts: &'static [&'static str],
    /// The variable the provider's own documentation uses. A local server has none.
    pub key: Option<&'static str>,
    /// The field for the output limit. DeepSeek ignores `max_completion_tokens`, and on Alibaba
    /// Cloud `max_tokens` leaves out the reasoning, so the wrong one lets a budget be overspent.
    pub limit: &'static str,
    /// Whether it accepts `stream_options`. The ones that don't always end a stream with usage.
    pub stream_options: bool,
    pub responses: bool,
    pub embeddings: bool,
    /// Set when it doesn't speak OpenAI's format, and offers only some of the endpoints.
    pub format: Option<Format>,
    /// Set when its requests differ a little, or its way to sign in does.
    pub platform: Option<Platform>,
    pub docs: &'static str,
}

const HOSTED: Named = Named {
    name: "",
    title: "",
    base_url: "",
    other_hosts: &[],
    key: None,
    limit: "max_tokens",
    stream_options: true,
    responses: false,
    embeddings: false,
    format: None,
    platform: None,
    docs: "",
};

/// Runs on your own hardware, so it costs nothing and needs no key.
const LOCAL: Named = Named {
    responses: true,
    embeddings: true,
    ..HOSTED
};

/// The context of a local server that sets none. It bounds nothing that costs money.
pub const LOCAL_CONTEXT: u32 = 1_048_576;

pub static NAMED: &[Named] = &[
    Named {
        name: "aihubmix",
        title: "AIHubMix",
        base_url: "https://aihubmix.com/v1",
        key: Some("AIHUBMIX_API_KEY"),
        embeddings: true,
        docs: "https://docs.aihubmix.com",
        ..HOSTED
    },
    Named {
        name: "assemblyai",
        title: "AssemblyAI",
        base_url: "https://sync.assemblyai.com/v1",
        other_hosts: &["sync.us.assemblyai.com", "sync.eu.assemblyai.com"],
        key: Some("ASSEMBLYAI_API_KEY"),
        format: Some(Format::Assemblyai),
        docs: "https://www.assemblyai.com/docs/sync-stt/getting-started/quickstart",
        ..HOSTED
    },
    Named {
        name: "baseten",
        title: "Baseten",
        base_url: "https://inference.baseten.co/v1",
        key: Some("BASETEN_API_KEY"),
        docs: "https://docs.baseten.co/development/model-apis/overview",
        ..HOSTED
    },
    Named {
        name: "black_forest_labs",
        title: "Black Forest Labs",
        base_url: "https://api.bfl.ai/v1",
        other_hosts: &["*.bfl.ai"],
        key: Some("BFL_API_KEY"),
        platform: Some(Platform::Flux),
        docs: "https://docs.bfl.ai",
        ..HOSTED
    },
    Named {
        name: "cerebras",
        title: "Cerebras",
        base_url: "https://api.cerebras.ai/v1",
        key: Some("CEREBRAS_API_KEY"),
        limit: "max_completion_tokens",
        docs: "https://inference-docs.cerebras.ai/api-reference/chat-completions",
        ..HOSTED
    },
    Named {
        name: "chutes",
        title: "Chutes",
        base_url: "https://llm.chutes.ai/v1",
        key: Some("CHUTES_API_KEY"),
        docs: "https://chutes.ai/docs/examples/llm-chat",
        ..HOSTED
    },
    Named {
        name: "cloudflare",
        title: "Cloudflare Workers AI",
        other_hosts: &["api.cloudflare.com"],
        key: Some("CLOUDFLARE_API_TOKEN"),
        embeddings: true,
        docs: "https://developers.cloudflare.com/workers-ai/configuration/open-ai-compatibility/",
        ..HOSTED
    },
    Named {
        name: "cohere",
        title: "Cohere",
        base_url: "https://api.cohere.ai/compatibility/v1",
        other_hosts: &["api.cohere.com"],
        key: Some("COHERE_API_KEY"),
        embeddings: true,
        docs: "https://docs.cohere.com/docs/compatibility-api",
        ..HOSTED
    },
    Named {
        name: "dashscope",
        title: "Alibaba Cloud Model Studio",
        base_url: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
        key: Some("DASHSCOPE_API_KEY"),
        limit: "max_completion_tokens",
        embeddings: true,
        docs:
            "https://www.alibabacloud.com/help/en/model-studio/qwen-api-via-openai-chat-completions",
        ..HOSTED
    },
    Named {
        name: "databricks",
        title: "Databricks",
        other_hosts: &[
            "*.cloud.databricks.com",
            "*.azuredatabricks.net",
            "*.gcp.databricks.com",
        ],
        key: Some("DATABRICKS_TOKEN"),
        embeddings: true,
        docs: "https://docs.databricks.com/aws/en/machine-learning/model-serving/score-foundation-models",
        ..HOSTED
    },
    Named {
        name: "deepgram",
        title: "Deepgram",
        base_url: "https://api.deepgram.com/v1",
        key: Some("DEEPGRAM_API_KEY"),
        format: Some(Format::Deepgram),
        docs: "https://developers.deepgram.com/reference/deepgram-api-overview",
        ..HOSTED
    },
    Named {
        name: "deepinfra",
        title: "DeepInfra",
        base_url: "https://api.deepinfra.com/v1/openai",
        key: Some("DEEPINFRA_API_KEY"),
        embeddings: true,
        docs: "https://deepinfra.com/docs/openai_api",
        ..HOSTED
    },
    Named {
        name: "deepseek",
        title: "DeepSeek",
        base_url: "https://api.deepseek.com/v1",
        key: Some("DEEPSEEK_API_KEY"),
        responses: true,
        docs: "https://api-docs.deepseek.com",
        ..HOSTED
    },
    Named {
        name: "elevenlabs",
        title: "ElevenLabs",
        base_url: "https://api.elevenlabs.io/v1",
        key: Some("ELEVENLABS_API_KEY"),
        format: Some(Format::Elevenlabs),
        docs: "https://elevenlabs.io/docs/api-reference/introduction",
        ..HOSTED
    },
    Named {
        name: "fal",
        title: "fal",
        base_url: "https://fal.run",
        key: Some("FAL_KEY"),
        format: Some(Format::Fal),
        docs: "https://fal.ai/docs",
        ..HOSTED
    },
    Named {
        name: "featherless",
        title: "Featherless",
        base_url: "https://api.featherless.ai/v1",
        key: Some("FEATHERLESS_API_KEY"),
        docs: "https://featherless.ai/docs/quickstart-guide",
        ..HOSTED
    },
    Named {
        name: "fireworks",
        title: "Fireworks AI",
        base_url: "https://api.fireworks.ai/inference/v1",
        key: Some("FIREWORKS_API_KEY"),
        responses: true,
        embeddings: true,
        docs: "https://docs.fireworks.ai/tools-sdks/openai-compatibility",
        ..HOSTED
    },
    Named {
        name: "friendli",
        title: "Friendli",
        base_url: "https://api.friendli.ai/serverless/v1",
        key: Some("FRIENDLIAI_API_KEY"),
        docs: "https://friendli.ai/docs/guides/serverless_endpoints/openai-compatibility",
        ..HOSTED
    },
    Named {
        name: "gemini",
        title: "Google Gemini API",
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        key: Some("GEMINI_API_KEY"),
        embeddings: true,
        docs: "https://ai.google.dev/gemini-api/docs/openai",
        ..HOSTED
    },
    Named {
        name: "groq",
        title: "Groq",
        base_url: "https://api.groq.com/openai/v1",
        key: Some("GROQ_API_KEY"),
        // It refuses the tools and fields that Codex sends, which chat completions can carry.
        responses: false,
        embeddings: true,
        docs: "https://console.groq.com/docs/openai",
        ..HOSTED
    },
    Named {
        name: "huggingface",
        title: "Hugging Face Inference Providers",
        base_url: "https://router.huggingface.co/v1",
        key: Some("HF_TOKEN"),
        docs: "https://huggingface.co/docs/inference-providers",
        ..HOSTED
    },
    Named {
        name: "inception",
        title: "Inception",
        base_url: "https://api.inceptionlabs.ai/v1",
        key: Some("INCEPTION_API_KEY"),
        limit: "max_completion_tokens",
        docs: "https://docs.inceptionlabs.ai",
        ..HOSTED
    },
    Named {
        name: "inference_net",
        title: "Inference.net",
        base_url: "https://api.inference.net/v1",
        key: Some("INFERENCE_NET_API_KEY"),
        embeddings: true,
        docs: "https://docs.inference.net",
        ..HOSTED
    },
    Named {
        name: "jina",
        title: "Jina AI",
        base_url: "https://api.jina.ai/v1",
        key: Some("JINA_API_KEY"),
        embeddings: true,
        docs: "https://docs.jina.ai",
        ..HOSTED
    },
    Named {
        name: "llama_cpp",
        title: "llama.cpp",
        base_url: "http://localhost:8080/v1",
        docs: "https://github.com/ggml-org/llama.cpp/tree/master/tools/server",
        ..LOCAL
    },
    Named {
        name: "lm_studio",
        title: "LM Studio",
        base_url: "http://localhost:1234/v1",
        docs: "https://lmstudio.ai/docs/developer/openai-compat",
        ..LOCAL
    },
    Named {
        name: "minimax",
        title: "MiniMax",
        base_url: "https://api.minimax.io/v1",
        key: Some("MINIMAX_API_KEY"),
        limit: "max_completion_tokens",
        docs: "https://platform.minimax.io/docs/api-reference/text-openai-api",
        ..HOSTED
    },
    Named {
        name: "mistral",
        title: "Mistral",
        base_url: "https://api.mistral.ai/v1",
        key: Some("MISTRAL_API_KEY"),
        stream_options: false,
        embeddings: true,
        docs: "https://docs.mistral.ai/api",
        ..HOSTED
    },
    Named {
        name: "moonshot",
        title: "Moonshot AI (Kimi)",
        base_url: "https://api.moonshot.ai/v1",
        key: Some("MOONSHOT_API_KEY"),
        limit: "max_completion_tokens",
        docs: "https://platform.kimi.ai/docs/api/chat",
        ..HOSTED
    },
    Named {
        name: "morph",
        title: "Morph",
        base_url: "https://api.morphllm.com/v1",
        key: Some("MORPH_API_KEY"),
        docs: "https://docs.morphllm.com",
        ..HOSTED
    },
    Named {
        name: "nanogpt",
        title: "NanoGPT",
        base_url: "https://nano-gpt.com/api/v1",
        key: Some("NANOGPT_API_KEY"),
        embeddings: true,
        docs: "https://docs.nano-gpt.com",
        ..HOSTED
    },
    Named {
        name: "nebius",
        title: "Nebius Token Factory",
        base_url: "https://api.tokenfactory.nebius.com/v1",
        other_hosts: &["*.tokenfactory.nebius.com", "api.studio.nebius.ai"],
        key: Some("NEBIUS_API_KEY"),
        embeddings: true,
        docs: "https://docs.tokenfactory.nebius.com",
        ..HOSTED
    },
    Named {
        name: "nous",
        title: "Nous Research",
        base_url: "https://inference-api.nousresearch.com/v1",
        key: Some("NOUS_API_KEY"),
        docs: "https://portal.nousresearch.com/api-docs",
        ..HOSTED
    },
    Named {
        name: "novita",
        title: "Novita AI",
        base_url: "https://api.novita.ai/openai/v1",
        key: Some("NOVITA_API_KEY"),
        docs: "https://novita.ai/docs/api-reference/model-apis-llm-create-chat-completion",
        ..HOSTED
    },
    Named {
        name: "nvidia_nim",
        title: "NVIDIA NIM",
        base_url: "https://integrate.api.nvidia.com/v1",
        key: Some("NVIDIA_API_KEY"),
        embeddings: true,
        docs: "https://docs.api.nvidia.com/nim/reference/llm-apis",
        ..HOSTED
    },
    Named {
        name: "ollama",
        title: "Ollama",
        base_url: "http://localhost:11434/v1",
        docs: "https://docs.ollama.com/api/openai-compatibility",
        ..LOCAL
    },
    Named {
        name: "openrouter",
        title: "OpenRouter",
        base_url: "https://openrouter.ai/api/v1",
        key: Some("OPENROUTER_API_KEY"),
        responses: true,
        embeddings: true,
        docs: "https://openrouter.ai/docs/api-reference/overview",
        ..HOSTED
    },
    Named {
        name: "ovhcloud",
        title: "OVHcloud AI Endpoints",
        base_url: "https://oai.endpoints.kepler.ai.cloud.ovh.net/v1",
        key: Some("OVH_AI_ENDPOINTS_ACCESS_TOKEN"),
        embeddings: true,
        docs: "https://endpoints.ai.cloud.ovh.net",
        ..HOSTED
    },
    Named {
        name: "perplexity",
        title: "Perplexity",
        base_url: "https://api.perplexity.ai/orchestrator/v1",
        key: Some("PERPLEXITY_API_KEY"),
        limit: "max_completion_tokens",
        responses: true,
        docs: "https://docs.perplexity.ai/docs/orchestrator/models",
        ..HOSTED
    },
    Named {
        name: "poe",
        title: "Poe",
        base_url: "https://api.poe.com/v1",
        key: Some("POE_API_KEY"),
        docs: "https://creator.poe.com/docs/external-applications/openai-compatible-api",
        ..HOSTED
    },
    Named {
        name: "publicai",
        title: "Public AI",
        base_url: "https://api.publicai.co/v1",
        key: Some("PUBLICAI_API_KEY"),
        docs: "https://platform.publicai.co/docs",
        ..HOSTED
    },
    Named {
        name: "recraft",
        title: "Recraft",
        base_url: "https://external.api.recraft.ai/v1",
        key: Some("RECRAFT_API_TOKEN"),
        format: Some(Format::Recraft),
        docs: "https://www.recraft.ai/docs",
        ..HOSTED
    },
    Named {
        name: "replicate",
        title: "Replicate",
        base_url: "https://api.replicate.com/v1",
        key: Some("REPLICATE_API_TOKEN"),
        stream_options: false,
        platform: Some(Platform::Replicate),
        docs: "https://replicate.com/docs/reference/http",
        ..HOSTED
    },
    Named {
        name: "requesty",
        title: "Requesty",
        base_url: "https://router.requesty.ai/v1",
        key: Some("REQUESTY_API_KEY"),
        embeddings: true,
        docs: "https://docs.requesty.ai",
        ..HOSTED
    },
    Named {
        name: "sagemaker",
        title: "Amazon SageMaker",
        embeddings: true,
        platform: Some(Platform::Sagemaker),
        docs: "https://docs.aws.amazon.com/sagemaker/latest/dg/realtime-endpoints-test-endpoints.html",
        ..HOSTED
    },
    Named {
        name: "sambanova",
        title: "SambaNova",
        base_url: "https://api.sambanova.ai/v1",
        key: Some("SAMBANOVA_API_KEY"),
        docs: "https://docs.sambanova.ai",
        ..HOSTED
    },
    Named {
        name: "stepfun",
        title: "StepFun",
        base_url: "https://api.stepfun.ai/v1",
        key: Some("STEP_API_KEY"),
        docs: "https://platform.stepfun.ai/docs/en/api-reference/chat/chat-completion-create",
        ..HOSTED
    },
    Named {
        name: "synthetic",
        title: "Synthetic",
        base_url: "https://api.synthetic.new/openai/v1",
        key: Some("SYNTHETIC_API_KEY"),
        embeddings: true,
        docs: "https://dev.synthetic.new/docs/openai/chat-completions",
        ..HOSTED
    },
    Named {
        name: "together",
        title: "Together AI",
        base_url: "https://api.together.ai/v1",
        other_hosts: &["api.together.xyz"],
        key: Some("TOGETHER_API_KEY"),
        embeddings: true,
        docs: "https://docs.together.ai/docs/openai-api-compatibility",
        ..HOSTED
    },
    Named {
        name: "venice",
        title: "Venice",
        base_url: "https://api.venice.ai/api/v1",
        key: Some("VENICE_API_KEY"),
        embeddings: true,
        docs: "https://docs.venice.ai",
        ..HOSTED
    },
    Named {
        name: "vercel",
        title: "Vercel AI Gateway",
        base_url: "https://ai-gateway.vercel.sh/v1",
        key: Some("AI_GATEWAY_API_KEY"),
        responses: true,
        embeddings: true,
        docs: "https://vercel.com/docs/ai-gateway/sdks-and-apis/openai-chat-completions",
        ..HOSTED
    },
    Named {
        name: "vllm",
        title: "vLLM",
        base_url: "http://localhost:8000/v1",
        docs: "https://docs.vllm.ai/en/latest/serving/openai_compatible_server.html",
        ..LOCAL
    },
    Named {
        name: "voyage",
        title: "Voyage AI",
        base_url: "https://api.voyageai.com/v1",
        key: Some("VOYAGE_API_KEY"),
        embeddings: true,
        format: Some(Format::Voyage),
        docs: "https://docs.voyageai.com/docs/introduction",
        ..HOSTED
    },
    Named {
        name: "wandb",
        title: "Weights & Biases Inference",
        base_url: "https://api.inference.wandb.ai/v1",
        key: Some("WANDB_API_KEY"),
        docs: "https://docs.coreweave.com/products/inference/serverless/models.md",
        ..HOSTED
    },
    Named {
        name: "watsonx",
        title: "IBM watsonx.ai",
        base_url: "https://us-south.ml.cloud.ibm.com/ml/v1",
        other_hosts: &["*.ml.cloud.ibm.com", "ap-south-1.aws.wxai.ibm.com"],
        key: Some("WATSONX_API_KEY"),
        limit: "max_completion_tokens",
        stream_options: false,
        embeddings: true,
        platform: Some(Platform::Watsonx),
        docs: "https://cloud.ibm.com/apidocs/watsonx-ai",
        ..HOSTED
    },
    Named {
        name: "xai",
        title: "xAI",
        base_url: "https://api.x.ai/v1",
        other_hosts: &["api.grok.com"],
        key: Some("XAI_API_KEY"),
        limit: "max_completion_tokens",
        docs: "https://docs.x.ai/developers/models",
        ..HOSTED
    },
    Named {
        name: "zai",
        title: "Z.ai",
        base_url: "https://api.z.ai/api/paas/v4",
        key: Some("ZAI_API_KEY"),
        docs: "https://docs.z.ai/api-reference/llm/chat-completion",
        ..HOSTED
    },
];

/// The providers with code of their own, with what they need besides a model.
const NATIVE: [(Provider, &str, &str); 5] = [
    (Provider::Openai, "OpenAI", "OPENAI_API_KEY"),
    (Provider::Anthropic, "Anthropic", "ANTHROPIC_API_KEY"),
    (Provider::Azure, "Azure OpenAI", ""),
    (Provider::Bedrock, "Amazon Bedrock", "AWS_ACCESS_KEY_ID"),
    (
        Provider::Vertex,
        "Google Cloud Vertex AI",
        "GOOGLE_APPLICATION_CREDENTIALS",
    ),
];

impl Named {
    pub fn is_local(&self) -> bool {
        // Amazon SageMaker takes signatures instead of a key.
        self.key.is_none() && self.platform.is_none()
    }

    pub fn has_host(&self, host: &str) -> bool {
        // A star stands for the part that each account has for itself.
        self.other_hosts
            .iter()
            .any(|known| match known.strip_prefix('*') {
                Some(end) => host.len() > end.len() && host.ends_with(end),
                None => *known == host,
            })
            || reqwest::Url::parse(self.base_url).is_ok_and(|url| url.host_str() == Some(host))
    }
}

/// The name of any hosted provider, native ones too, that has this host or the one above it.
pub fn hosted_at(host: &str) -> Option<&'static str> {
    const NATIVE_HOSTS: [(&str, &str); 9] = [
        ("openai.com", "openai"),
        ("anthropic.com", "anthropic"),
        ("claude.com", "anthropic"),
        ("openai.azure.com", "azure"),
        ("openai.azure.us", "azure"),
        ("ai.azure.com", "azure"),
        ("cognitiveservices.azure.com", "azure"),
        ("cognitiveservices.azure.us", "azure"),
        ("googleapis.com", "vertex"),
    ];
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let above = |domain: &str| {
        host.strip_suffix(domain)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    };
    let named = host
        .match_indices('.')
        .map(|(at, _)| &host[at + 1..])
        .chain([host.as_str()])
        .find_map(at_host);
    named.map(|named| named.name).or_else(|| {
        let native = NATIVE_HOSTS.iter().find(|(domain, _)| above(domain));
        // Any server of a customer's own can be under this domain too.
        let is_bedrock = above("amazonaws.com")
            && !above("elb.amazonaws.com")
            && host.split('.').any(|label| {
                [
                    "bedrock",
                    "bedrock-mantle",
                    "bedrock-runtime",
                    "bedrock-runtime-fips",
                ]
                .contains(&label)
            });
        native
            .map(|(_, name)| *name)
            .or(is_bedrock.then_some("bedrock"))
    })
}

/// The hosted provider that has this host.
pub fn at_host(host: &str) -> Option<&'static Named> {
    NAMED
        .iter()
        .find(|named| !named.is_local() && named.has_host(host))
}

pub fn all() -> impl Iterator<Item = Provider> {
    let native = NATIVE.iter().map(|(provider, ..)| *provider);
    native.chain(NAMED.iter().map(Provider::Named))
}

impl Provider {
    pub fn title(self) -> &'static str {
        match self {
            Self::Named(named) => named.title,
            native => NATIVE
                .iter()
                .find(|(provider, ..)| *provider == native)
                .map_or("", |(_, title, _)| title),
        }
    }

    /// The variable that holds the key for the provider's own servers, when a route names none.
    pub fn usual_key(self) -> Option<&'static str> {
        match self {
            Self::Openai => Some("OPENAI_API_KEY"),
            Self::Anthropic => Some("ANTHROPIC_API_KEY"),
            Self::Azure | Self::Bedrock | Self::Vertex => None,
            Self::Named(named) => named.key,
        }
    }
}

pub const UNKNOWN: &str = "unknown provider";

impl<'de> Deserialize<'de> for Provider {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        all()
            .find(|provider| provider.name() == name)
            .ok_or_else(|| {
                let near = nearest(&name, all().map(Provider::name));
                let hint = if near.is_empty() {
                    String::new()
                } else {
                    format!("Did you mean {}? ", near.join(" or "))
                };
                D::Error::custom(format!(
                    "{UNKNOWN} {name:?}. {hint}`relayorb gateway providers` lists them all. For \
                     any other server that speaks OpenAI's format, use openai with a base_url"
                ))
            })
    }
}

impl Serialize for Provider {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

/// Up to three names that look like `name`, the closest first.
pub fn nearest<'a>(name: &str, names: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let name = name.to_ascii_lowercase();
    let mut close: Vec<(usize, &str)> = names
        .filter_map(|other| {
            let lower = other.to_ascii_lowercase();
            let part = name.len() >= 3 && (lower.contains(&name) || name.contains(&lower));
            let edits = edits(&name, &lower);
            (part || edits * 3 <= name.len().max(lower.len())).then_some((edits, other))
        })
        .collect();
    close.sort();
    close.into_iter().take(3).map(|(_, other)| other).collect()
}

/// How many single-character changes turn one name into the other.
fn edits(from: &str, to: &str) -> usize {
    let mut row: Vec<usize> = (0..=to.len()).collect();
    for (i, a) in from.bytes().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, b) in to.bytes().enumerate() {
            let replaced = diagonal + usize::from(a != b);
            diagonal = row[j + 1];
            row[j + 1] = replaced.min(row[j] + 1).min(diagonal + 1);
        }
    }
    row[to.len()]
}

/// Prints every provider with its key variable and whether that is set.
pub fn show() {
    let set = |variable: &str| super::config::variable(variable).is_some();
    let line = |name: &str, title: &str, key: &str, state: &str| {
        println!("{name:<12} {title:<33} {key:<31} {state}");
    };
    line("PROVIDER", "", "KEY VARIABLE", "");
    let state = |variable: &str| if set(variable) { "set" } else { "-" };
    for (provider, title, variable) in NATIVE {
        if variable.is_empty() {
            line(
                provider.name(),
                title,
                "key_env and base_url",
                "in the config",
            );
        } else {
            line(provider.name(), title, variable, state(variable));
        }
    }
    for named in NAMED {
        match named.key {
            Some(variable) => line(named.name, named.title, variable, state(variable)),
            None => line(named.name, named.title, named.base_url, "local, free"),
        }
    }
    println!("\nA route needs only a provider and a model: {{\"provider\":\"mistral\",\"model\":\"mistral-large-latest\"}}");
}
