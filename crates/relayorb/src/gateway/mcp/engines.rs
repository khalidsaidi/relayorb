//! Web search services as tools. Each one becomes a server with a single tool, `web_search`, so
//! that permissions, budgets, guardrails and logs are the same as for all other tools.

use anyhow::{Context, Result};
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::upstream::{send_failure, Failure};
use crate::gateway::config;

/// The name of the only tool.
pub const TOOL: &str = "web_search";
/// The most text of one result, in letters. More would fill a model's context.
const LONGEST: usize = 2_000;
const USUAL_RESULTS: u64 = 5;
/// No service takes fewer, and all of these cost the same.
const MOST_RESULTS: u64 = 10;
/// The largest answer that is read.
const LARGEST: usize = 4 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Engine {
    Brave,
    Exa,
    Firecrawl,
    Linkup,
    Perplexity,
    Searxng,
    Serper,
    Tavily,
}

/// What to search for.
#[derive(Debug, Default, PartialEq)]
pub struct Question {
    query: String,
    results: u64,
    only: Vec<String>,
    never: Vec<String>,
    /// Two letters, as in ISO 3166.
    country: Option<String>,
}

impl Question {
    fn read(arguments: &Value) -> Result<Self, String> {
        let query = arguments["query"].as_str().unwrap_or_default().trim();
        if query.is_empty() {
            return Err("query has to say what to search for.".to_owned());
        }
        let list = |name: &str| {
            let all = arguments[name].as_array().into_iter().flatten();
            // Models write addresses here, too.
            let host = |place: &str| {
                let place = place.trim();
                let place = place.split_once("://").map_or(place, |(_, rest)| rest);
                place.trim_end_matches('/').to_owned()
            };
            all.filter_map(Value::as_str)
                .map(host)
                .filter(|place| !place.is_empty() && !place.contains(char::is_whitespace))
                .collect()
        };
        let country = arguments["country"].as_str().map(str::trim);
        let country =
            country.filter(|it| it.len() == 2 && it.bytes().all(|b| b.is_ascii_alphabetic()));
        Ok(Self {
            query: query.to_owned(),
            results: arguments["max_results"]
                .as_u64()
                .unwrap_or(USUAL_RESULTS)
                .clamp(1, MOST_RESULTS),
            only: list("allowed_domains"),
            never: list("blocked_domains"),
            country: country.map(str::to_ascii_uppercase),
        })
    }

    /// For services that know domains only as words in the query.
    fn in_words(&self) -> String {
        let mut words = self.query.clone();
        let only: Vec<String> = self.only.iter().map(|it| format!("site:{it}")).collect();
        match &only[..] {
            [] => {}
            [one] => words += &format!(" {one}"),
            many => words += &format!(" ({})", many.join(" OR ")),
        }
        for domain in &self.never {
            words += &format!(" -site:{domain}");
        }
        words
    }

    /// Whether a page is on one of the domains that were asked for. Services that take them as
    /// words don't always follow them.
    fn wants(&self, url: &str) -> bool {
        let place = url.split_once("://").map_or(url, |(_, rest)| rest);
        let place = place.split(['?', '#']).next().unwrap_or_default();
        let (host, path) = place.split_once('/').unwrap_or((place, ""));
        let host = host
            .split(':')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let is_in = |domain: &String| {
            let (wanted, below) = domain.split_once('/').unwrap_or((domain, ""));
            let wanted = wanted.trim_start_matches("*.").to_ascii_lowercase();
            let same = host == wanted || host.ends_with(&format!(".{wanted}"));
            same && (below.is_empty()
                || path
                    .strip_prefix(below)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/')))
        };
        (self.only.is_empty() || self.only.iter().any(is_in)) && !self.never.iter().any(is_in)
    }
}

/// Fields of a request, without those that say nothing.
fn fields(all: Value) -> Value {
    let Value::Object(all) = all else {
        return all;
    };
    let says = |value: &Value| !value.is_null() && value.as_array().is_none_or(|it| !it.is_empty());
    Value::Object(
        all.into_iter()
            .filter(|(_, value)| says(value))
            .collect::<Map<_, _>>(),
    )
}

fn text(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

impl Engine {
    /// A service by the name that LiteLLM has for it.
    pub fn by_name(name: &str) -> Option<Self> {
        Some(match name {
            "brave" => Self::Brave,
            "exa_ai" => Self::Exa,
            "firecrawl" => Self::Firecrawl,
            "linkup" => Self::Linkup,
            "perplexity" => Self::Perplexity,
            "searxng" => Self::Searxng,
            "serper" => Self::Serper,
            "tavily" => Self::Tavily,
            _ => return None,
        })
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Brave => "Brave Search",
            Self::Exa => "Exa",
            Self::Firecrawl => "Firecrawl",
            Self::Linkup => "Linkup",
            Self::Perplexity => "Perplexity",
            Self::Searxng => "SearXNG",
            Self::Serper => "Serper",
            Self::Tavily => "Tavily",
        }
    }

    /// Where it is. One that people run themselves has no usual place.
    pub fn address(self) -> Option<&'static str> {
        Some(match self {
            Self::Brave => "https://api.search.brave.com/res/v1/web/search",
            Self::Exa => "https://api.exa.ai/search",
            Self::Firecrawl => "https://api.firecrawl.dev/v2/search",
            Self::Linkup => "https://api.linkup.so/v1/search",
            Self::Perplexity => "https://api.perplexity.ai/search",
            Self::Searxng => return None,
            Self::Serper => "https://google.serper.dev/search",
            Self::Tavily => "https://api.tavily.com/search",
        })
    }

    pub fn key_env(self) -> Option<&'static str> {
        Some(match self {
            Self::Brave => "BRAVE_API_KEY",
            Self::Exa => "EXA_API_KEY",
            Self::Firecrawl => "FIRECRAWL_API_KEY",
            Self::Linkup => "LINKUP_API_KEY",
            Self::Perplexity => "PERPLEXITY_API_KEY",
            Self::Searxng => return None,
            Self::Serper => "SERPER_API_KEY",
            Self::Tavily => "TAVILY_API_KEY",
        })
    }

    /// The list price of one search with up to ten results, in millionths of a dollar. Checked on
    /// 2026-12-27 on each service's own pricing page. Plans with a volume cost less.
    pub fn price(self) -> i64 {
        match self {
            Self::Brave | Self::Linkup | Self::Perplexity => 5_000,
            Self::Exa => 7_000,
            Self::Firecrawl => 4_000,
            Self::Searxng => 0,
            Self::Serper => 1_000,
            Self::Tavily => 8_000,
        }
    }

    /// The header for a key.
    pub fn signed(self, key: &str) -> (&'static str, String) {
        match self {
            Self::Brave => ("x-subscription-token", key.to_owned()),
            Self::Exa => ("x-api-key", key.to_owned()),
            Self::Serper => ("x-api-key", key.to_owned()),
            _ => ("authorization", format!("Bearer {key}")),
        }
    }

    fn body(self, asked: &Question) -> Value {
        let Question {
            query,
            results,
            only,
            never,
            country,
        } = asked;
        fields(match self {
            Self::Brave => json!({"q":asked.in_words(),"count":results,"country":country}),
            Self::Exa => json!({"query":query,"numResults":results,"includeDomains":only,
                "excludeDomains":never,"userLocation":country,
                "contents":{"highlights":true}}),
            Self::Firecrawl => json!({"query":query,"limit":results,"includeDomains":only,
                "excludeDomains":never,"country":country}),
            Self::Linkup => json!({"q":query,"depth":"standard","outputType":"searchResults",
                "maxResults":results,"includeDomains":only,"excludeDomains":never}),
            Self::Perplexity => {
                let never = never.iter().map(|domain| format!("-{domain}"));
                // It takes one kind or the other. Those that are never wanted are taken out later.
                let filter: Vec<String> = match only.is_empty() {
                    true => never.collect(),
                    false => only.clone(),
                };
                json!({"query":query,"max_results":results,"search_domain_filter":filter,
                    "country":country})
            }
            Self::Searxng => json!({"q":asked.in_words(),"format":"json"}),
            Self::Serper => json!({"q":asked.in_words(),"num":results,
                "gl":country.as_ref().map(|it| it.to_ascii_lowercase())}),
            Self::Tavily => json!({"query":query,"max_results":results,"include_domains":only,
                "exclude_domains":never,"include_published_date":true}),
        })
    }

    /// The pages in an answer, all in the same form.
    fn read(self, answer: &Value) -> Vec<Value> {
        let (list, title, url, about, date) = match self {
            Self::Brave => ("/web/results", "title", "url", "description", "page_age"),
            Self::Exa => ("/results", "title", "url", "text", "publishedDate"),
            Self::Firecrawl => ("/data/web", "title", "url", "description", "date"),
            Self::Linkup => ("/results", "name", "url", "content", "publishedAt"),
            Self::Perplexity => ("/results", "title", "url", "snippet", "date"),
            Self::Searxng => ("/results", "title", "url", "content", "publishedDate"),
            Self::Serper => ("/organic", "title", "link", "snippet", "date"),
            Self::Tavily => ("/results", "title", "url", "content", "published_date"),
        };
        let found = answer.pointer(list).and_then(Value::as_array);
        let page = |page: &Value| {
            let url = text(&page[url])?;
            let mut said: Vec<String> = text(&page[about]).into_iter().collect();
            for more in ["highlights", "extra_snippets"] {
                said.extend(page[more].as_array().into_iter().flatten().filter_map(text));
            }
            let said: String = said.join("\n").chars().take(LONGEST).collect();
            Some(
                json!({"title":text(&page[title]).unwrap_or_else(|| url.clone()),"url":url,
                "text":said,"date":text(&page[date])}),
            )
        };
        found.into_iter().flatten().filter_map(page).collect()
    }
}

/// A search service that is ready to use.
pub struct Desk {
    pub engine: Engine,
    pub http: reqwest::Client,
    pub url: reqwest::Url,
    pub headers: HeaderMap,
}

fn failed(why: &str) -> Value {
    json!({"content":[{"type":"text","text":why}],"isError":true})
}

impl Desk {
    /// Puts the key where the service wants it. A header from the config comes first.
    pub fn sign(engine: Engine, key_env: Option<&str>, headers: &mut HeaderMap) -> Result<()> {
        let Some(variable) = key_env.or(engine.key_env()) else {
            return Ok(());
        };
        let (name, _) = engine.signed("");
        if headers.contains_key(name) {
            return Ok(());
        }
        let (name, value) = engine.signed(&config::secret(variable)?);
        let mut value = axum::http::HeaderValue::from_str(&value).context("invalid key")?;
        value.set_sensitive(true);
        headers.insert(name, value);
        Ok(())
    }

    pub fn tool() -> Value {
        json!({
            "name": TOOL,
            "title": "Search the web",
            "description": "Searches the web. Returns pages with their address, date and the part \
                that fits. Use it for facts that are recent or that you aren't sure of, and give \
                the addresses of the pages you used.",
            "inputSchema": {"type":"object","properties":{
                "query":{"type":"string","description":"What to search for"},
                "max_results":{"type":"integer","minimum":1,"maximum":MOST_RESULTS,
                    "description":format!("How many pages. {USUAL_RESULTS} if left out")},
                "allowed_domains":{"type":"array","items":{"type":"string"},
                    "description":"Only pages on these domains, such as example.com"},
                "blocked_domains":{"type":"array","items":{"type":"string"},
                    "description":"No pages on these domains"},
                "country":{"type":"string",
                    "description":"Prefers pages for a country, as two letters such as US"},
            },"required":["query"],"additionalProperties":false},
            "annotations": {"readOnlyHint":true,"openWorldHint":true},
        })
    }

    pub async fn search(&self, arguments: &Value) -> Result<Value, Failure> {
        let asked = match Question::read(arguments) {
            Ok(asked) => asked,
            Err(why) => return Ok(failed(&why)),
        };
        let name = self.engine.title();
        let body = self.engine.body(&asked);
        let call = match self.engine {
            Engine::Searxng => self.http.get(self.url.clone()).query(&body),
            _ => self.http.post(self.url.clone()).json(&body),
        };
        let call = call.headers(self.headers.clone());
        let mut answer = call.send().await.map_err(send_failure)?;
        let status = answer.status();
        if status.as_u16() == 401 || status.as_u16() == 402 || status.as_u16() == 403 {
            let why = match (self.engine, status.as_u16()) {
                (Engine::Searxng, _) => {
                    "SearXNG refused the search. Allow json under search.formats in its settings.yml"
                        .to_owned()
                }
                (_, 402) => format!("the account at {name} has no credit left"),
                _ => format!("{name} refused the key"),
            };
            return Err(Failure::Unreachable(why));
        }
        if !status.is_success() {
            // What it says could repeat the request, but never the key, which is in a header.
            let more = match status.as_u16() {
                429 => " Wait a little before the next search.",
                _ => "",
            };
            return Err(Failure::Unreachable(format!(
                "{name} answered with HTTP {}.{more}",
                status.as_u16()
            )));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = answer.chunk().await.map_err(send_failure)? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() > LARGEST {
                return Err(Failure::Unreachable(format!("{name} sent too much")));
            }
        }
        let Ok(answer) = serde_json::from_slice::<Value>(&bytes) else {
            return Err(Failure::Unreachable(format!(
                "{name} sent something other than JSON"
            )));
        };
        let mut found = self.engine.read(&answer);
        found.retain(|page| page["url"].as_str().is_some_and(|url| asked.wants(url)));
        found.truncate(usize::try_from(asked.results).unwrap_or(usize::MAX));
        Ok(json!({"content":[{"type":"text","text":readable(&found)}],
            "structuredContent":{"results":found},"isError":false}))
    }
}

/// The pages as a model reads them.
fn readable(found: &[Value]) -> String {
    if found.is_empty() {
        return "Nothing was found. Try other words.".to_owned();
    }
    let page = |page: &Value| {
        let part = |name: &str| page[name].as_str().unwrap_or_default().to_owned();
        let date = match page["date"].as_str() {
            Some(date) => format!("\nDate: {date}"),
            None => String::new(),
        };
        format!("{}\n{}{date}\n{}", part("title"), part("url"), part("text"))
    };
    let pages: Vec<String> = found.iter().map(page).collect();
    pages.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(more: Value) -> Question {
        let mut arguments = json!({"query":" rust news "});
        for (name, value) in more.as_object().unwrap() {
            arguments[name] = value.clone();
        }
        Question::read(&arguments).unwrap()
    }

    #[test]
    fn each_service_gets_its_own_words() {
        assert!(Question::read(&json!({"query":" "})).is_err());
        let plain = asked(json!({"max_results":500}));
        assert_eq!(
            Engine::Tavily.body(&plain),
            json!({"query":"rust news","max_results":10,"include_published_date":true})
        );
        let more = asked(json!({"allowed_domains":["https://a.com/","b.com/x"],
            "blocked_domains":["c.com"],"country":"de"}));
        assert_eq!(
            Engine::Brave.body(&more),
            json!({
            "q":"rust news (site:a.com OR site:b.com/x) -site:c.com","count":5,"country":"DE"})
        );
        assert_eq!(Engine::Serper.body(&more)["gl"], "de");
        assert_eq!(
            Engine::Exa.body(&more)["includeDomains"],
            json!(["a.com", "b.com/x"])
        );
        assert_eq!(
            Engine::Perplexity.body(&more)["search_domain_filter"],
            json!(["a.com", "b.com/x"])
        );
        assert_eq!(
            Engine::Linkup.body(&more)["excludeDomains"],
            json!(["c.com"])
        );
        assert_eq!(Engine::Firecrawl.body(&more)["limit"], 5);
        assert_eq!(
            Engine::Searxng.body(&plain),
            json!({"q":"rust news","format":"json"})
        );
        for (url, wanted) in [
            ("https://a.com/z", true),
            ("https://www.A.com:8/z", true),
            ("https://nota.com", false),
            ("https://b.com/x/1?q", true),
            ("https://b.com/xy", false),
            ("https://c.com", false),
        ] {
            assert_eq!(more.wants(url), wanted, "{url}");
        }
    }

    #[test]
    fn every_answer_reads_the_same() {
        let page = |title: &str, url: &str, about: &str, date: &str| json!([{title:"T",url:"https://t.example/",about:"Words",date:"2026-12-01"},{title:"no address"}]);
        for (engine, answer) in [
            (
                Engine::Brave,
                json!({"web":{"results":page("title", "url", "description", "page_age")}}),
            ),
            (
                Engine::Firecrawl,
                json!({"data":{"web":page("title", "url", "description", "date")}}),
            ),
            (
                Engine::Linkup,
                json!({"results":page("name", "url", "content", "publishedAt")}),
            ),
            (
                Engine::Perplexity,
                json!({"results":page("title", "url", "snippet", "date")}),
            ),
            (
                Engine::Searxng,
                json!({"results":page("title", "url", "content", "publishedDate")}),
            ),
            (
                Engine::Serper,
                json!({"organic":page("title", "link", "snippet", "date")}),
            ),
            (
                Engine::Tavily,
                json!({"results":page("title", "url", "content", "published_date")}),
            ),
        ] {
            assert_eq!(
                engine.read(&answer),
                [json!({"title":"T","url":"https://t.example/",
                "text":"Words","date":"2026-12-01"})],
                "{engine:?}"
            );
        }
        let exa = json!({"results":[{"url":"https://t.example/","highlights":["One","Two"]}]});
        assert_eq!(Engine::Exa.read(&exa)[0]["text"], "One\nTwo");
        assert_eq!(readable(&[]), "Nothing was found. Try other words.");
    }
}
