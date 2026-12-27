//! What the dashboard and the command line show about agents and chains, and what they can change.

use std::{collections::BTreeMap, sync::Arc};

use anyhow::{ensure, Result};
use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
    Extension, Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{
    store::{self, Whole},
    upstream::{account_name, Contact},
    Agent, Hub,
};
use crate::gateway::{
    admin::{change, failure, read},
    admin_setup::{owner, put_addition, remove_addition, shown},
    config::{dollars, Config},
    http::{database, Gateway},
    ledger::{Ledger, RequestRow},
    live::{self, Addition, Stop},
    mcp::{self, Failure},
    people::Actor,
};

/// How many chains a page shows unless it asks for another number, and at most.
const USUAL_PAGE: u32 = 50;
const LARGEST_PAGE: u32 = 200;

pub fn router() -> Router<Arc<Gateway>> {
    Router::new()
        .route("/admin/api/agents", get(agents))
        .route(
            "/admin/api/agents/{name}",
            get(agent).put(put_agent).delete(remove_agent),
        )
        .route("/admin/api/agents/{name}/block", put(block).delete(allow))
        .route(
            "/admin/api/agents/{name}/sign-in",
            post(sign_in).delete(sign_out),
        )
        .route(
            "/admin/api/agents/{name}/registration",
            delete(register_again),
        )
        .route("/admin/api/chains", get(chains))
        .route("/admin/api/chains/{id}", get(one_chain))
}

/// The agents that an actor's keys may use, or all of them for those who see everything.
fn visible(state: &Gateway, actor: &Actor) -> Result<BTreeMap<String, Agent>> {
    let config = state.config();
    let access = match actor.user().filter(|_| !actor.sees_everything()) {
        Some(user) => Some(state.ledger.access_of(user)?),
        None => None,
    };
    let sees = |name: &str, agent: &Agent| {
        let mut all = access.iter().flatten();
        access.is_none() || all.any(|(_, agents)| agent.is_open_to(name, agents))
    };
    Ok(config
        .agents
        .iter()
        .filter(|(name, agent)| sees(name, agent))
        .map(|(name, agent)| (name.clone(), agent.clone()))
        .collect())
}

/// The agents, without asking them anything.
async fn agents(State(state): State<Arc<Gateway>>, Extension(actor): Extension<Actor>) -> Response {
    read(move || {
        let agents = visible(&state, &actor)?;
        let signed_in = mcp::oauth::signed_in(&state.ledger, &owner(&actor))?;
        let live = state.live();
        let all_of_it = actor.sees_everything();
        let all: Vec<Value> = agents
            .iter()
            .map(|(name, agent)| {
                let managed = !state.file.agents.contains_key(name);
                json!({
                    "name": name,
                    "url": all_of_it.then(|| mcp::address(&agent.url)),
                    "sign_in": agent.oauth.as_ref().map(|oauth| oauth.sign_in),
                    "signed_in": signed_in.contains(&account_name(name)),
                    "takes_token": agent.user_token.is_some(),
                    "everyone": agent.everyone,
                    "blocked": agent.blocked,
                    // One that the config file blocks can't be allowed here.
                    "blocked_here": live.managed.stopped_agents.contains(name),
                    "public_card": agent.public_card,
                    "call_price_micros": agent.call_price_micros,
                    "token_prices": agent.token_prices,
                    "max_cost_micros": agent.max_cost_micros,
                    "models": agent.models,
                    "mcp": agent.mcp,
                    "agents": agent.agents,
                    "limits": agent.limits,
                    "guardrails": agent.guardrails,
                    "managed": managed,
                    "settings": (managed && actor.is_admin()).then(|| {
                        // Whether it's blocked is kept apart from its settings.
                        shown(live.managed.agents.get(name).unwrap_or(agent))
                    }),
                })
            })
            .collect();
        let handling = live.config.a2a.clone().unwrap_or_default();
        Ok(json!({
            "agents": all,
            "address": live.config.address(),
            "can_sign_in": actor.user().is_some(),
            "handling": handling,
        }))
    })
    .await
}

/// How an agent is doing: its card, or why there is none.
async fn state_of(contact: Contact<'_>) -> Value {
    let looked = async {
        let card = contact.card().await?;
        // Anyone may read most cards, so this asks for a task that isn't there.
        let nothing = json!({"id":"00000000-0000-0000-0000-000000000000"});
        let asked = contact.ask(&card, super::wire::Method::Get, nothing);
        match tokio::time::timeout(std::time::Duration::from_secs(10), asked).await {
            // Clients may bring what it asks for.
            Ok(Err(failure @ Failure::SignIn(_))) if contact.agent.forward_headers.is_empty() => {
                Err(failure)
            }
            _ => Ok(card),
        }
    };
    match looked.await {
        Ok(card) => json!({
            "state": "ready",
            "title": card.raw["name"],
            "description": card.raw["description"],
            "version": card.raw["version"],
            "provider": card.raw["provider"]["organization"],
            "skills": card.raw["skills"],
            "protocol": card.interface.version.as_str(),
            "binding": if card.interface.rest { "HTTP+JSON" } else { "JSONRPC" },
            "streams": card.streams,
        }),
        Err(failure) => {
            let person = matches!(failure, Failure::SignIn(_)) && contact.agent.has_user_sign_in();
            json!({
                "state": if person { "sign_in" } else { "failed" },
                "reason": failure.to_string(),
                "skills": [],
            })
        }
    }
}

async fn agent(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    let (reading, asking) = (state.clone(), actor.clone());
    let found = database(move || {
        let agent = visible(&reading, &asking)?.remove(&name);
        Ok(agent.map(|agent| (name, agent)))
    });
    let (name, agent) = match found.await {
        Ok(Some(found)) => found,
        Ok(None) => return failure(StatusCode::NOT_FOUND, "There is no such agent."),
        Err(err) => return failure(StatusCode::INTERNAL_SERVER_ERROR, &format!("{err:#}")),
    };
    let owner = match agent.has_user_sign_in() {
        true => owner(&actor),
        false => String::new(),
    };
    let contact = Contact {
        hub: &state.a2a,
        accounts: &state.mcp,
        ledger: &state.ledger,
        name: &name,
        agent: &agent,
        owner,
        headers: HeaderMap::new(),
    };
    Json(state_of(contact).await).into_response()
}

async fn put_agent(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    state.a2a.forget(&name);
    put_addition::<Agent>(state, actor, name, body).await
}

async fn remove_agent(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    remove_addition(state, actor, Agent::KIND, name).await
}

/// Refuses every message to an agent, whether it's from the config file or the dashboard.
async fn block(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    put_addition::<Stop>(state, actor, name, Bytes::from_static(b"{}")).await
}

async fn allow(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    remove_addition(state, actor, Stop::KIND, name).await
}

/// Makes a link with which whoever is signed in to the dashboard signs in to an agent.
async fn sign_in(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response {
    if actor.user().is_none() {
        return failure(
            StatusCode::BAD_REQUEST,
            "Sign in to the dashboard as a user first. The admin key belongs to nobody.",
        );
    }
    match mcp::invite(&state, &headers, &account_name(&name), &owner(&actor)).await {
        Ok(url) => Json(json!({"url":url})).into_response(),
        Err(err) => failure(StatusCode::BAD_REQUEST, &format!("{err:#}")),
    }
}

async fn sign_out(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    change(StatusCode::OK, move || {
        let (owner, account) = (owner(&actor), account_name(&name));
        mcp::oauth::sign_out(&state.ledger, &account, &owner)?;
        state.mcp.forget(&account, &owner);
        state.a2a.forget(&name);
        Ok(json!({"name":name}))
    })
    .await
}

/// Registers anew with a sign-in server that has forgotten the gateway.
async fn register_again(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !actor.is_admin() {
        return crate::gateway::admin::forbidden();
    }
    match mcp::register_again(&state, &headers, &account_name(&name)).await {
        Ok(_) => Json(json!({"name":name})).into_response(),
        Err(err) => failure(StatusCode::BAD_REQUEST, &format!("{err:#}")),
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ChainFilter {
    pub app: Option<String>,
    pub since_ms: Option<i64>,
    pub offset: Option<u32>,
    pub limit: Option<u32>,
}

async fn chains(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Query(mut filter): Query<ChainFilter>,
) -> Response {
    filter.limit = Some(filter.limit.unwrap_or(USUAL_PAGE).min(LARGEST_PAGE));
    read(move || {
        let chains = (state.ledger).read(move |db| store::chains(db, &actor, &filter))?;
        Ok(json!({"chains":chains}))
    })
    .await
}

async fn one_chain(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> Response {
    let found = database(move || find_chain(&state.ledger, &actor, &id));
    match found.await {
        Ok(Some(chain)) => Json(chain).into_response(),
        Ok(None) => failure(StatusCode::NOT_FOUND, "There is no such chain."),
        Err(err) => failure(StatusCode::INTERNAL_SERVER_ERROR, &format!("{err:#}")),
    }
}

/// The chain with this name, or the one that a request with this ID belongs to.
fn find_chain(ledger: &Ledger, actor: &Actor, id: &str) -> Result<Option<Value>> {
    let (actor, id) = (actor.clone(), id.to_owned());
    ledger.read(move |db| {
        let Some((whole, steps)) = store::chain(db, &actor, &id)? else {
            return Ok(None);
        };
        Ok(Some(tree(&whole, &steps)))
    })
}

/// A chain with its steps in the order in which they were made, each below what led to it.
fn tree(whole: &Whole, steps: &[RequestRow]) -> Value {
    let ids: std::collections::HashSet<&str> = steps.iter().map(|step| step.id.as_str()).collect();
    let mut below: BTreeMap<Option<&str>, Vec<&RequestRow>> = BTreeMap::new();
    for step in steps {
        // Whoever may see only a part of a chain sees that part from its first step on.
        let parent = step.parent.as_deref().filter(|parent| ids.contains(parent));
        below.entry(parent).or_default().push(step);
    }
    // What each step cost with everything that it led to. Steps come after what led to them.
    let mut totals: BTreeMap<&str, i64> = BTreeMap::new();
    for step in steps.iter().rev() {
        let all = totals.entry(&step.id).or_default();
        *all += step.cost_micros.unwrap_or(0);
        let all = *all;
        if let Some(parent) = step.parent.as_deref().filter(|parent| ids.contains(parent)) {
            *totals.entry(parent).or_default() += all;
        }
    }
    let mut shown = Vec::new();
    let mut waiting: Vec<(usize, &RequestRow)> = Vec::new();
    let push = |waiting: &mut Vec<_>, depth: usize, id: Option<&str>| {
        for step in below.get(&id).into_iter().flatten().rev() {
            waiting.push((depth, *step));
        }
    };
    push(&mut waiting, 0, None);
    while let Some((depth, step)) = waiting.pop() {
        let mut it = json!(step);
        it["depth"] = depth.into();
        it["total_micros"] = totals.get(step.id.as_str()).copied().into();
        shown.push(it);
        push(&mut waiting, depth + 1, Some(&step.id));
    }
    let mut all = json!(whole);
    all["steps"] = shown.into();
    all["more"] = (whole.requests > steps.len() as u64).into();
    all
}

/// Connects to each agent, and shows what it says about itself. Fails if one can't be used.
pub async fn check(
    config: &Config,
    ledger: &Ledger,
    only: Option<String>,
    json: bool,
) -> Result<()> {
    let config = live::config(config, ledger)?;
    if let Some(name) = &only {
        ensure!(config.agents.contains_key(name), "no agent is named {name}");
    }
    let admin_key = match &config.admin_key_env {
        // Without it, only sign-ins that it protects can't be read.
        Some(variable) => crate::gateway::config::secret(variable).ok(),
        None => None,
    };
    let (hub, accounts) = (Hub::default(), mcp::Hub::new(admin_key.as_deref())?);
    let asked = config
        .agents
        .iter()
        .filter(|(name, _)| only.as_ref().is_none_or(|only| only == *name))
        .map(|(name, agent)| {
            let contact = Contact {
                hub: &hub,
                accounts: &accounts,
                ledger,
                name,
                agent,
                owner: String::new(),
                headers: HeaderMap::new(),
            };
            async move { (name, agent, state_of(contact).await) }
        });
    let states = futures_util::future::join_all(asked).await;
    let failed = states
        .iter()
        .filter(|(.., state)| state["state"] == "failed")
        .count();
    if json {
        let all: serde_json::Map<String, Value> = states
            .into_iter()
            .map(|(name, agent, mut state)| {
                state["blocked"] = agent.blocked.into();
                (name.clone(), state)
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&all)?);
        ensure!(failed == 0, "{failed} of the agents can't be used");
        return Ok(());
    }
    if states.is_empty() {
        println!("There are no agents. Add one with: relayorb gateway agent set NAME --url URL");
    }
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    for (name, agent, state) in &states {
        let blocked = if agent.blocked { "  BLOCKED" } else { "" };
        match state["state"].as_str() {
            Some("ready") => println!(
                "{name}  ready, A2A {} over {}{blocked}",
                text(&state["protocol"]),
                text(&state["binding"])
            ),
            Some("sign_in") => println!("{name}  ready once someone signs in{blocked}"),
            _ => println!("{name}  FAILED  {}{blocked}", text(&state["reason"])),
        }
        let about = text(&state["description"]);
        if !about.is_empty() {
            println!("  {}", about.replace('\n', "\n  "));
        }
        for skill in state["skills"].as_array().into_iter().flatten() {
            println!("  skill  {}", text(&skill["name"]));
        }
        for (what, list) in [
            ("models", &agent.models),
            ("MCP", &agent.mcp),
            ("agents", &agent.agents),
        ] {
            if !list.is_empty() {
                println!("  may use {what}  {}", list.join(", "));
            }
        }
        if agent.callers_access || config.a2a.as_ref().is_some_and(|all| all.callers_access) {
            println!("  of that, only what its caller may use too");
        }
        if let Some(price) = agent.call_price_micros {
            println!("  {} for each message", dollars(price));
        }
        if let Some(most) = agent.max_cost_micros {
            println!(
                "  at most {} for a message with all it leads to",
                dollars(most)
            );
        }
    }
    ensure!(failed == 0, "{failed} of the agents can't be used");
    Ok(())
}

/// Shows one chain as a tree, or the latest ones.
pub fn show_chains(ledger: &Ledger, id: Option<&str>, limit: u32, json: bool) -> Result<()> {
    let actor = crate::gateway::manage::TERMINAL;
    let Some(id) = id else {
        let filter = ChainFilter {
            limit: Some(limit),
            ..ChainFilter::default()
        };
        let chains = ledger.read(move |db| store::chains(db, &actor, &filter))?;
        if json {
            println!("{}", serde_json::to_string_pretty(&chains)?);
            return Ok(());
        }
        if chains.is_empty() {
            println!("No agent has been called yet.");
        }
        for it in chains {
            println!(
                "{}  key {}  {} requests  {}{}",
                it.chain,
                it.app,
                it.requests,
                dollars(it.cost_micros),
                if it.running > 0 { "  running" } else { "" }
            );
        }
        return Ok(());
    };
    let Some(chain) = find_chain(ledger, &actor, id)? else {
        anyhow::bail!("no chain or request is named {id}");
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&chain)?);
        return Ok(());
    }
    let amount = |value: &Value| dollars(value.as_i64().unwrap_or(0));
    let text = |value: &Value| value.as_str().unwrap_or("–").to_owned();
    println!(
        "{}  key {}  {} requests  {}",
        text(&chain["chain"]),
        text(&chain["app"]),
        chain["requests"],
        amount(&chain["cost_micros"])
    );
    if chain["held_micros"].as_i64() > Some(0) {
        println!(
            "  {} more is held for what is running",
            amount(&chain["held_micros"])
        );
    }
    println!("  trace {}\n", text(&chain["trace_id"]));
    for step in chain["steps"].as_array().into_iter().flatten() {
        let deep = "  ".repeat(usize::try_from(step["depth"].as_u64().unwrap_or(0))?);
        let kind = match step["provider"].as_str() {
            Some("a2a") => "agent ",
            Some("mcp") => "tool ",
            _ => "",
        };
        let name = match (step["provider"].as_str(), &step["route"]) {
            (Some("a2a" | "mcp"), _) | (_, Value::Null) => text(&step["model"]),
            (_, route) => text(route),
        };
        let mut line = format!("{deep}{kind}{name}  {}", text(&step["outcome"]));
        line += &format!("  {}", amount(&step["cost_micros"]));
        if step["total_micros"] != step["cost_micros"] && step["total_micros"] != 0 {
            line += &format!("  (with all below it {})", amount(&step["total_micros"]));
        }
        if let Some(took) = step["took_ms"].as_i64() {
            #[allow(clippy::cast_precision_loss)]
            let seconds = took as f64 / 1_000.0;
            line += &format!("  {seconds:.1} s");
        }
        println!("{line}");
    }
    if chain["more"] == true {
        println!("… and more");
    }
    Ok(())
}
