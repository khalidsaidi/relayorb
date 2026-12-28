//! The table of named providers, and the differences between them that decide what is charged.

use serde_json::{json, Value};

use super::{
    config::{Api, CacheWrites, Config, Provider, Route, RouteSettings},
    prices::{today, List},
    provider::{prepare, prepare_for},
    providers::{nearest, NAMED},
};

const CLOUDFLARE: &str = "https://api.cloudflare.com/client/v4/accounts/abc/ai/v1";

fn config(route: &Value) -> anyhow::Result<Config> {
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), json!({"routes":{"r":route}}).to_string())?;
    Config::read(file.path())
}

fn settings(route: &Value) -> RouteSettings {
    config(route).unwrap().routes["r"].clone()
}

fn route(value: Value) -> Route {
    List::shipped().resolve(&settings(&value), today()).unwrap()
}

/// A listed route whose list entry decides everything the config leaves out.
fn listed(provider: &str) -> Value {
    let list: Value = serde_json::from_str(include_str!("prices.json")).unwrap();
    let models = list["providers"][provider]["models"].as_object();
    let models = models.unwrap_or_else(|| panic!("no prices for {provider}"));
    // An embedding model's output limit is a placeholder.
    let chat = |model: &Value| model["max_output_tokens"].as_u64() > Some(1);
    let (model, _) = models.iter().find(|(_, model)| chat(model)).unwrap();
    let mut route = json!({"provider":provider,"model":model});
    match provider {
        "cloudflare" => route["base_url"] = json!(CLOUDFLARE),
        "databricks" => {
            route["base_url"] = json!("https://abc.cloud.databricks.com/ai-gateway/mlflow/v1");
        }
        _ => {}
    }
    route
}

fn chat(extra: Value) -> Value {
    let mut body = json!({"model":"r","messages":[{"role":"user","content":"hi"}]});
    let fields = extra.as_object().unwrap().clone();
    body.as_object_mut().unwrap().extend(fields);
    body
}

#[test]
fn every_provider_makes_a_route_from_its_name_and_a_model() {
    assert!(NAMED.iter().filter(|named| !named.is_local()).count() >= 25);
    assert!(NAMED.windows(2).all(|pair| pair[0].name < pair[1].name));
    // Those with a format of their own have no chat, and platforms have tests of their own.
    for named in NAMED
        .iter()
        .filter(|named| named.format.is_none() && named.platform.is_none())
    {
        let value = if named.is_local() {
            json!({"provider":named.name,"model":"m"})
        } else if ["nebius", "nvidia_nim"].contains(&named.name) {
            // These show their prices to customers only.
            json!({"provider":named.name,"model":"m","context_tokens":8_000,"max_output_tokens":100,
                "prices":{"input_micros_per_million":1,"output_micros_per_million":1}})
        } else {
            listed(named.name)
        };
        let route = route(value.clone());
        assert_eq!(route.key_variable(), named.key, "{}", named.name);
        let priced = value["prices"].is_object() || named.is_local();
        assert_eq!(route.listing.is_some(), !priced, "{}", named.name);
        let base = value["base_url"].as_str().unwrap_or(named.base_url);
        let url = route.endpoint(Api::Chat, false);
        assert_eq!(url, format!("{base}/chat/completions"));
        let scheme = if named.is_local() {
            "http://localhost:"
        } else {
            "https://"
        };
        assert!(url.starts_with(scheme) && named.docs.starts_with("https://"));
        assert_eq!(serde_json::to_value(route.provider).unwrap(), named.name);

        let request = prepare(chat(json!({"stream":true,"max_tokens":50})), &route).unwrap();
        assert_eq!(request.body[named.limit], 50, "{}", named.name);
        let limits = ["max_tokens", "max_completion_tokens"];
        let sent = limits
            .iter()
            .filter(|field| !request.body[**field].is_null());
        assert_eq!(sent.count(), 1);
        assert_eq!(
            request.body["stream_options"].is_null(),
            !named.stream_options
        );
        assert!(request.body["service_tier"].is_null());
        let cost = route.prices.reserve(request.demand).unwrap();
        assert_eq!(cost == 0, named.is_local(), "{}", named.name);
    }
}

#[test]
fn a_name_and_its_address_mean_the_same_route() {
    for (name, base) in [
        ("groq", "https://api.groq.com/openai/v1"),
        ("openrouter", "https://openrouter.ai/api/v1"),
    ] {
        let by_name = listed(name);
        let model = &by_name["model"];
        let by_address = route(json!({"provider":"openai","model":model,"base_url":base}));
        let by_name = route(by_name);
        for (api, body) in [
            (Api::Chat, chat(json!({}))),
            (Api::Chat, chat(json!({"stream":true,"max_tokens":9}))),
            (Api::Responses, json!({"input":"hi"})),
        ] {
            // Its Responses API can't take what coding agents send, which only the name tells.
            if name == "groq" && api == Api::Responses {
                continue;
            }
            assert_eq!(
                by_name.endpoint(api, false),
                by_address.endpoint(api, false)
            );
            let one = prepare_for(api, body.clone(), &by_name).unwrap();
            let two = prepare_for(api, body, &by_address).unwrap();
            assert_eq!(one.body, two.body);
            assert_eq!(
                by_name.prices.reserve(one.demand).unwrap(),
                by_address.prices.reserve(two.demand).unwrap()
            );
        }
    }
}

#[test]
fn reasoning_outside_the_output_limit_reserves_the_whole_context() {
    let output = |route: &Route, extra: Value| {
        let request = prepare(chat(extra), route).unwrap();
        request.demand.output_tokens
    };
    let grok = route(json!({"provider":"xai","model":"grok-4.3"}));
    let limited = json!({"max_tokens":50});
    assert_eq!(output(&grok, limited.clone()), grok.context_tokens);
    let without = json!({"max_tokens":50,"reasoning_effort":"none"});
    assert_eq!(output(&grok, without), 50);
    // The same models through an address instead of a name.
    let prices = json!({"input_micros_per_million":1,"output_micros_per_million":1});
    for (url, model) in [
        ("https://openrouter.ai/api/v1", "x-ai/grok-4.20"),
        ("https://api.x.ai/v1", "some-model"),
        ("https://my-resource.openai.azure.com/openai/v1", "grok-4"),
    ] {
        let by_address = route(json!({"provider":"openai","model":model,"base_url":url,
            "key_env":"K","context_tokens":10_000,"max_output_tokens":100,"prices":prices}));
        assert_eq!(output(&by_address, limited.clone()), 10_000, "{url}");
    }
    let plain = route(json!({"provider":"xai","model":"grok-4.20-0309-non-reasoning"}));
    assert_eq!(output(&plain, limited.clone()), 50);
    let resold = route(json!({"provider":"perplexity","model":"xai/grok-4.5"}));
    assert_eq!(output(&resold, limited.clone()), resold.context_tokens);
    let request = json!({"input":"hi","max_output_tokens":50});
    let request = prepare_for(Api::Responses, request, &resold).unwrap();
    assert_eq!(request.demand.output_tokens, resold.context_tokens);
    // The limit covers the reasoning of the models on the list.
    let qwen = json!({"provider":"dashscope","model":"qwen4-max"});
    assert_eq!(output(&route(qwen.clone()), limited.clone()), 50);
    let mut by_hand = qwen;
    by_hand["prices"] =
        json!({"input_micros_per_million":1_000_000,"output_micros_per_million":1_000_000});
    let by_hand = route(by_hand);
    assert_eq!(output(&by_hand, limited), by_hand.context_tokens);
}

#[test]
fn a_usual_key_stays_with_its_provider() {
    let key = |value: Value| settings(&value).key_variable().map(str::to_owned);
    let route =
        |provider: &str, base: &str| json!({"provider":provider,"model":"m","base_url":base});
    assert_eq!(
        key(json!({"provider":"openai","model":"m"})).as_deref(),
        Some("OPENAI_API_KEY")
    );
    assert_eq!(key(route("openai", "https://example.com/v1")), None);
    assert_eq!(
        key(route("together", "https://api.together.xyz/v1")).as_deref(),
        Some("TOGETHER_API_KEY")
    );
    let elsewhere = route("mistral", "https://example.com/v1");
    let error = config(&elsewhere).err().unwrap();
    assert!(format!("{error:#}").contains("set key_env, because MISTRAL_API_KEY is only sent"));
    let mut own_key = elsewhere;
    own_key["key_env"] = json!("OTHER");
    assert_eq!(key(own_key.clone()).as_deref(), Some("OTHER"));
    // Another server can charge anything.
    let priced = List::shipped().resolve(&settings(&own_key), today());
    assert!(priced
        .err()
        .unwrap()
        .to_string()
        .contains("doesn't cover example.com"));
    assert!(config(&json!({"provider":"cloudflare","model":"m"}))
        .err()
        .is_some_and(|error| format!("{error:#}").contains("ACCOUNT_ID")));
}

#[test]
fn servers_on_the_own_network_need_only_an_address() {
    let server = |more: Value| {
        let mut route =
            json!({"provider":"openai","model":"qwen","base_url":"http://10.0.0.5:8000/v1"});
        for (name, value) in more.as_object().unwrap() {
            route[name] = value.clone();
        }
        route
    };
    let free = json!({"input_micros_per_million":0,"output_micros_per_million":0});
    for more in [
        json!({}),
        json!({"prices":free}),
        json!({"context_tokens":4_000}),
    ] {
        let own = route(server(more.clone()));
        assert!(own.has_no_limits() && own.prices.are_free(), "{more}");
        // The server knows best how long its answers can be.
        let request = prepare(chat(json!({})), &own).unwrap();
        assert!(request.body["max_tokens"].is_null(), "{more}");
    }
    // One that is only passed on from there isn't free.
    let list = List::shipped();
    let (name, _) = (list.models("openai").map(|name| (name, ())))
        .find(|(name, ())| name.starts_with("gpt-6"))
        .unwrap();
    let passed = route(server(json!({"model":name})));
    assert!(passed.prices.output_micros_per_million > 0 && !passed.has_no_limits());
    // With a price, a limit is needed, so there is a usual one.
    let priced = json!({"input_micros_per_million":5,"output_micros_per_million":5});
    let far = json!({"base_url":"https://llm.example.com/v1","prices":priced});
    let far = route(server(far));
    assert_eq!(
        (far.context_tokens, far.max_output_tokens),
        (131_072, 16_384)
    );
    let unknown = server(json!({"base_url":"https://llm.example.com/v1"}));
    let refused = list.resolve(&settings(&unknown), today()).err().unwrap();
    assert!(refused.to_string().contains("doesn't cover"), "{refused}");
}

#[test]
fn local_servers_are_free_and_unlimited() {
    let local =
        route(json!({"provider":"ollama","model":"m","base_url":"http://10.0.0.5:11434/v1"}));
    assert_eq!(local.key_variable(), None);
    assert!(!local.uses_list());
    let request = prepare(chat(json!({})), &local).unwrap();
    assert!(request.body["max_tokens"].is_null());
    let limited = route(json!({"provider":"vllm","model":"m","max_output_tokens":99}));
    let request = prepare(chat(json!({})), &limited).unwrap();
    assert_eq!(request.body["max_tokens"], 99);
    let hosted = json!({"provider":"vllm","model":"m","base_url":"https://api.mistral.ai/v1"});
    assert!(config(&hosted)
        .err()
        .is_some_and(|error| format!("{error:#}").contains("belongs to the provider mistral")));
}

#[test]
fn mistakes_say_what_to_write_instead() {
    let error = |value: Value| {
        let shown = match config(&value) {
            Err(error) => error,
            Ok(config) => List::shipped()
                .resolve(&config.routes["r"], today())
                .err()
                .unwrap(),
        };
        format!("{shown:#}")
    };
    let text = error(json!({"provider":"mistrall","model":"m"}));
    assert!(
        text.contains("column")
            && text.contains("unknown provider \"mistrall\"")
            && text.contains("Did you mean mistral?"),
        "{text}"
    );
    // Any other mistake could be a secret in the wrong place.
    let text = error(json!({"provider":"openai","model":"m","retries":"sk-secret"}));
    assert!(!text.contains("secret"), "{text}");
    let text = error(json!({"provider":"mistral","model":"mistral-large-lates"}));
    assert!(
        text.contains("The list has") && text.contains("mistral-large-latest"),
        "{text}"
    );
    let text = error(
        json!({"provider":"openai","model":"mistral-large-latest","base_url":"https://api.mistral.ai/v1"}),
    );
    assert!(text.contains("set \"provider\":\"mistral\""), "{text}");
    assert_eq!(
        nearest("deep-seek", ["deepseek", "deepinfra", "xai"].into_iter()),
        ["deepseek"]
    );
    assert!(nearest("zzz", ["deepseek", "xai"].into_iter()).is_empty());
}

#[test]
fn a_hosted_provider_is_never_free() {
    for host in [
        "api.openai.com",
        "api.anthropic.com",
        "x.openai.azure.com",
        "eu.openrouter.ai",
        "api.groq.com",
    ] {
        let url = format!("https://{host}/v1");
        let local = json!({"provider":"vllm","base_url":url,"key_env":"K","model":"m"});
        assert!(config(&local).is_err(), "{host}");
    }
    for host in ["notopenai.com", "vllm.example.com", "10.0.0.5"] {
        let url = format!("https://{host}/v1");
        config(&json!({"provider":"vllm","base_url":url,"model":"m"})).unwrap();
    }
}

#[test]
fn a_route_without_an_output_price_writes_nothing() {
    let input_only = route(
        json!({"provider":"openai","base_url":"https://my-server/v1",
        "key_env":"K","model":"m","context_tokens":128_000,
        "prices":{"input_micros_per_million":1_000_000}}),
    );
    for (api, body) in [
        (Api::Chat, chat(json!({}))),
        (Api::Chat, chat(json!({"max_tokens":50}))),
        (Api::Responses, json!({"input":"hi"})),
    ] {
        assert!(prepare_for(api, body, &input_only).is_err());
    }
    prepare_for(Api::Embeddings, json!({"input":"hi"}), &input_only).unwrap();
}

#[test]
fn named_providers_refuse_what_they_would_bill_unseen() {
    let route = route(json!({"provider":"perplexity","model":"anthropic/claude-sonnet-5-6"}));
    let cached = |ttl: Value| {
        let text =
            json!({"type":"text","text":"hi","cache_control":{"type":"ephemeral","ttl":ttl}});
        json!({"model":"r","messages":[{"role":"user","content":[text]}]})
    };
    let request = prepare_for(Api::Chat, cached(json!("5m")), &route).unwrap();
    assert_eq!(request.demand.cache, CacheWrites::FiveMinutes);
    assert!(prepare_for(Api::Chat, cached(json!("1h")), &route).is_err());
    let search = chat(json!({"tools":[{"type":"web_search"}]}));
    assert!(prepare_for(Api::Chat, search, &route).is_err());
    let search = json!({"input":"hi","tools":[{"type":"web_search"}]});
    assert!(prepare_for(Api::Responses, search, &route).is_err());

    let mistral = self::route(json!({"provider":"mistral","model":"mistral-embed"}));
    let embed = |input: Value| prepare_for(Api::Embeddings, json!({"input":input}), &mistral);
    assert!(embed(json!(["a", "b"])).is_ok() && embed(json!([[1, 2], [3]])).is_ok());
    let image = json!({"type":"image_url","image_url":"https://example.com/a.png"});
    assert!(embed(json!([image])).is_err() && embed(json!([[image]])).is_err());
    assert!(embed(image).is_err());
    assert!(prepare_for(Api::Embeddings, json!({}), &mistral).is_err());
    let responses = prepare_for(Api::Responses, json!({"input":"hi"}), &mistral);
    assert!(responses.is_err());
    assert!(matches!(mistral.provider, Provider::Named(_)));
}

#[test]
fn only_model_apis_belong_to_a_cloud() {
    use super::providers::hosted_at;
    for (host, provider) in [
        ("my-resource.openai.azure.com", Some("azure")),
        ("my-hub.services.ai.azure.com", Some("azure")),
        ("bedrock-runtime.us-east-1.amazonaws.com", Some("bedrock")),
        (
            "vpce-0abc.bedrock-runtime.us-east-1.vpce.amazonaws.com",
            Some("bedrock"),
        ),
        ("bedrock-proxy-1.us-east-1.elb.amazonaws.com", None),
        ("us-central1-aiplatform.googleapis.com", Some("vertex")),
        ("generativelanguage.googleapis.com", Some("gemini")),
        ("internal-llm-1.us-east-1.elb.amazonaws.com", None),
        ("vm.westeurope.cloudapp.azure.com", None),
        ("abc.cloud.databricks.com", Some("databricks")),
        ("cloud.databricks.com", None),
    ] {
        assert_eq!(hosted_at(host), provider, "{host}");
    }
}

#[test]
fn the_website_describes_these_providers() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../site/src/data/providers.json"
    );
    // The published crate doesn't have the website.
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let pages: Vec<serde_json::Value> = serde_json::from_str(&text).unwrap();
    let named = |page: &serde_json::Value| page["name"].as_str().unwrap().to_owned();
    let mut listed: Vec<String> = pages.iter().map(named).collect();
    let mut known: Vec<String> = super::providers::all()
        .map(|provider| serde_json::to_value(provider).unwrap())
        .map(|name| name.as_str().unwrap().to_owned())
        .collect();
    listed.sort();
    known.sort();
    assert_eq!(listed, known);
    for named in super::providers::NAMED {
        let page = pages.iter().find(|page| page["name"] == named.name);
        let page = page.unwrap();
        let name = named.name;
        assert_eq!(page["title"], named.title, "{name}");
        assert_eq!(page["key"].as_str(), named.key, "{name}");
        assert_eq!(page["responses"], named.responses, "{name}");
        assert_eq!(page["embeddings"], named.embeddings, "{name}");
        assert_eq!(page["local"].as_bool(), Some(named.is_local()), "{name}");
        let address = page["base_url"].as_str().unwrap_or_default();
        if !named.base_url.is_empty() {
            assert_eq!(address, named.base_url, "{name}");
        }
    }
}
