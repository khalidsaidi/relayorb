//! Request broker for model routing, rate limits and token budgets.

mod a2a;
mod admin;
mod admin_limits;
mod admin_setup;
mod api_docs;
mod audio;
mod balance;
mod batches;
mod cache;
mod cloud;
mod config;
mod conversations;
mod db;
mod extras;
mod files;
mod flux;
mod gemini;
mod guard;
mod health;
mod hidden;
mod http;
mod keys;
mod labels;
pub mod launch;
mod ledger;
mod litellm;
mod live;
mod manage;
mod mcp;
mod media;
mod media_requests;
mod observe;
mod outside;
mod own_key;
mod pass_through;
mod pdf;
mod people;
mod platforms;
mod prices;
mod prompts;
mod provider;
mod providers;
mod realtime;
mod replicate;
mod routing;
mod saml;
mod saved_keys;
mod scim;
mod secrets;
mod similar;
mod specialists;
mod sso;
pub mod start;
mod translate;
mod uploads;
mod upstream;
mod vector_stores;
mod videos;

use std::{
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{ensure, Context, Result};
use clap::{Args, Subcommand};

use config::Config;
use ledger::Ledger;
use manage::{
    CustomerAction, KeyAction, OrganizationAction, TagAction, TeamAction, UserAction, WholeArgs,
    TERMINAL,
};
use prices::{List, Priced};

/// What the gateway calls itself to providers. Some, such as Nous Research, refuse a caller without a name.
pub const USER_AGENT: &str = concat!("relayorb/", env!("CARGO_PKG_VERSION"));

#[derive(Args)]
pub struct Command {
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Serve the OpenAI and Anthropic APIs, on this machine only unless told otherwise
    Serve {
        #[arg(long, env = "RELAYORB_CONFIG", default_value = "relayorb.json")]
        config: PathBuf,
        #[command(flatten)]
        address: Address,
        /// Never fetch the published price list
        #[arg(long)]
        no_price_updates: bool,
    },
    /// The same as `relayorb start`, with the config in this folder
    Quickstart {
        /// Written if it doesn't exist
        #[arg(long, env = "RELAYORB_CONFIG", default_value = "relayorb.json")]
        config: PathBuf,
        #[command(flatten)]
        options: Start,
    },
    /// Show what each route pays, where the price came from and how old it is
    Prices {
        #[command(subcommand)]
        action: Option<PricesAction>,
        #[arg(
            long,
            env = "RELAYORB_CONFIG",
            default_value = "relayorb.json",
            global = true
        )]
        config: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// List the providers a route can name, and which of their keys are set
    Providers,
    /// Save providers' keys encrypted in the ledger, in place of variables. They work at once
    ProviderKey {
        #[command(subcommand)]
        action: Option<manage::ProviderKeyAction>,
        #[arg(
            long,
            env = "RELAYORB_CONFIG",
            default_value = "relayorb.json",
            global = true
        )]
        config: PathBuf,
    },
    /// List guardrails, or try them on a text
    Guardrail {
        #[command(subcommand)]
        action: Option<manage::GuardrailAction>,
        #[arg(
            long,
            env = "RELAYORB_CONFIG",
            default_value = "relayorb.json",
            global = true
        )]
        config: PathBuf,
        #[arg(long, global = true)]
        json: bool,
    },
    /// Connect to each MCP server in the config, and show what it offers
    Mcp {
        /// Only this server, with all of its tools
        name: Option<String>,
        #[arg(long, env = "RELAYORB_CONFIG", default_value = "relayorb.json")]
        config: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Check, add, change or block agents that speak the A2A protocol
    #[command(visible_alias = "agents")]
    Agent {
        #[command(subcommand)]
        action: Option<manage::AgentAction>,
        #[arg(
            long,
            env = "RELAYORB_CONFIG",
            default_value = "relayorb.json",
            global = true
        )]
        config: PathBuf,
        #[arg(long, global = true)]
        json: bool,
    },
    /// Show what a call of an agent led to, with the cost of each step
    Chain {
        /// The chain, or the ID of any request in it [default: list the latest chains]
        id: Option<String>,
        /// How many of the latest chains to list, up to 200
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=200))]
        limit: u32,
        #[arg(long)]
        json: bool,
    },
    /// Send each model the smallest request it takes, and say which ones work
    Check {
        /// Only these routes
        routes: Vec<String>,
        #[arg(long, env = "RELAYORB_CONFIG", default_value = "relayorb.json")]
        config: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Create, change, list or revoke keys while the gateway runs
    Key {
        #[command(subcommand)]
        action: KeyAction,
        #[arg(
            long,
            env = "RELAYORB_CONFIG",
            default_value = "relayorb.json",
            global = true
        )]
        config: PathBuf,
    },
    /// Manage teams, whose keys share the team's limits
    Team {
        #[command(subcommand)]
        action: TeamAction,
        #[arg(
            long,
            env = "RELAYORB_CONFIG",
            default_value = "relayorb.json",
            global = true
        )]
        config: PathBuf,
    },
    /// Manage organizations, whose teams share their limits
    #[command(alias = "org")]
    Organization {
        #[command(subcommand)]
        action: OrganizationAction,
        #[arg(
            long,
            env = "RELAYORB_CONFIG",
            default_value = "relayorb.json",
            global = true
        )]
        config: PathBuf,
    },
    /// Manage users, their roles and their limits
    User {
        #[command(subcommand)]
        action: UserAction,
        #[arg(
            long,
            env = "RELAYORB_CONFIG",
            default_value = "relayorb.json",
            global = true
        )]
        config: PathBuf,
    },
    /// Limit or block the customers that apps name in their requests
    Customer {
        #[command(subcommand)]
        action: CustomerAction,
        #[arg(
            long,
            env = "RELAYORB_CONFIG",
            default_value = "relayorb.json",
            global = true
        )]
        config: PathBuf,
    },
    /// Limit what has a tag, such as a project or a feature
    Tag {
        #[command(subcommand)]
        action: TagAction,
        #[arg(
            long,
            env = "RELAYORB_CONFIG",
            default_value = "relayorb.json",
            global = true
        )]
        config: PathBuf,
    },
    /// Show or change the limits on everything that goes through the gateway
    Limits {
        #[command(flatten)]
        limits: WholeArgs,
        #[arg(long, env = "RELAYORB_CONFIG", default_value = "relayorb.json")]
        config: PathBuf,
    },
    /// Show who changed what, newest first
    Audit {
        #[arg(long, default_value_t = 20)]
        limit: u32,
        #[arg(long)]
        json: bool,
    },
    /// Show app budgets and recent requests
    Usage {
        #[arg(long, env = "RELAYORB_CONFIG", default_value = "relayorb.json")]
        config: PathBuf,
        /// Only this key
        #[arg(long, visible_alias = "key")]
        app: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: u32,
        #[arg(long)]
        json: bool,
        /// Show totals for each day instead, by one of these
        #[arg(long, value_enum)]
        by: Option<ledger::By>,
        /// Split each of those further, such as --by user --split model
        #[arg(long, value_enum, requires = "by")]
        split: Option<ledger::By>,
        /// How many days to show with --by
        #[arg(long, default_value_t = 30, requires = "by")]
        days: u32,
        /// Write the table with --by as CSV for spreadsheets
        #[arg(long, requires = "by", conflicts_with = "json")]
        csv: bool,
    },
    /// Explain the latest recorded request and show outstanding holds in the local ledger
    Diagnose {
        /// Accepted like everywhere else. Only the ledger is read.
        #[arg(long, hide = true)]
        config: Option<PathBuf>,
        /// Inspect requests for this app instead of the most recent app
        #[arg(long, visible_alias = "key")]
        app: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Export one budget or rate denial as a shareable JSON receipt
    ExportDenial {
        /// Export the latest denial for this app
        #[arg(long)]
        app: Option<String>,
        /// Select the request returned in the x-relayorb-request-id response header
        #[arg(long)]
        request_id: Option<String>,
    },
    /// Convert another gateway's setup
    Import {
        #[command(subcommand)]
        from: ImportFrom,
    },
    /// Manage where logs and alerts go, and check that they arrive
    Logging {
        #[command(subcommand)]
        action: LoggingAction,
        #[arg(
            long,
            env = "RELAYORB_CONFIG",
            default_value = "relayorb.json",
            global = true
        )]
        config: PathBuf,
        /// Print JSON
        #[arg(long, global = true)]
        json: bool,
    },
    /// Correct an estimated or unresolved request to the provider's charge in USD micros
    Reconcile {
        request_id: String,
        #[arg(long)]
        cost_micros: i64,
    },
}

#[derive(Subcommand)]
enum ImportFrom {
    /// Turn LiteLLM Proxy's config.yaml into a RelayOrb config, and list what can't be converted
    Litellm(litellm::Import),
}

#[derive(Subcommand)]
enum PricesAction {
    /// Fetch the published price list now. A running gateway uses it within a minute
    Update {
        /// Accept the large changes that were shown before
        #[arg(long)]
        accept: bool,
    },
}

#[derive(Subcommand)]
enum LoggingAction {
    /// Send a sample event and a sample alert to each destination, and say what happened
    Test,
    /// Show the destinations that were added while the gateway runs
    List,
    /// Add or change a destination, which running gateways use within seconds
    Set {
        name: String,
        /// The same JSON as in the config, with a type: opentelemetry, langfuse, tracing, datadog, webhook,
        /// s3, slack, microsoft_teams, pagerduty or email. Use - to read it from standard input
        settings: String,
        /// Only for this team. Repeat it for more
        #[arg(long = "team", value_name = "NAME")]
        teams: Vec<String>,
        /// Only for this key. Repeat it for more
        #[arg(long = "key", value_name = "NAME")]
        keys: Vec<String>,
    },
    /// Remove a destination that was added while the gateway runs
    Remove { name: String },
}

#[derive(Args)]
struct Address {
    /// Listen here instead of the config's address
    #[arg(long)]
    listen: Option<SocketAddr>,
    /// Allow an address that other machines can reach
    #[arg(long)]
    allow_remote: bool,
}

/// Reads dollars exactly, to the microdollar.
pub fn parse_usd(text: &str) -> Result<i64> {
    let digits = text.strip_prefix('$').unwrap_or(text);
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let numeric = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    ensure!(
        !whole.is_empty() && numeric(whole) && numeric(fraction) && fraction.len() <= 6,
        "expected dollars, such as 5 or 2.50"
    );
    whole
        .parse::<i64>()?
        .checked_mul(1_000_000)
        .and_then(|micros| micros.checked_add(format!("{fraction:0<6}").parse().ok()?))
        .context("amount is too large")
}

fn usd(micros: i64) -> String {
    format!("${:.6}", micros as f64 / 1_000_000.0)
}

/// Dollars with as few decimals as say it exactly, but at least two.
fn short_usd(micros: i64) -> String {
    let text = usd(micros);
    let short = text.trim_end_matches('0');
    let decimals = short.len() - text.find('.').unwrap_or(0) - 1;
    format!("{short}{}", "0".repeat(2_usize.saturating_sub(decimals)))
}

fn show_prices(config: &Config, ledger: &Ledger, json: bool) -> Result<()> {
    let config = &live::config(config, ledger)?;
    let priced = Priced::load(config, ledger)?;
    let state = ledger.price_state()?;
    if json {
        let shown = prices::overview(config, &priced, &state);
        println!("{}", serde_json::to_string_pretty(&shown)?);
        return Ok(());
    }
    for (name, route) in &priced.routes {
        let settings = &config.routes[name];
        println!("{name}  {} {}", settings.provider.name(), settings.model);
        let route = match route {
            Ok(route) => route,
            Err(reason) => {
                println!("  Refuses requests: {reason}");
                continue;
            }
        };
        if route.has_no_limits() && settings.prices.is_none() {
            println!("  Free, on your own hardware");
            continue;
        }
        println!("  {}", route.prices.describe());
        if route.context_tokens > 0 {
            println!(
                "  Limits  {} context  {} output",
                route.context_tokens, route.max_output_tokens
            );
        }
        match &route.listing {
            None => println!("  Set by hand in the config"),
            Some(listing) => {
                let age = match listing.age_days {
                    0 => "today".to_owned(),
                    1 => "yesterday".to_owned(),
                    days => format!("{days} days ago"),
                };
                let warning = if listing.stale { "  OUT OF DATE?" } else { "" };
                println!(
                    "  From the price list, checked {age}{warning}  {}",
                    listing.source
                );
            }
        }
        if let Some(warning) = &route.warning {
            println!("  WARNING  {warning}");
        }
    }
    if let Some(error) = &state.error {
        eprintln!("The last refresh failed, so the last good list is in use: {error}");
    }
    Ok(())
}

fn show_diagnosis(db: &Path, request: Option<ledger::RequestRow>, holds: &[ledger::RequestRow]) {
    let Some(request) = request else {
        println!("No request was recorded for this selection.");
        return;
    };
    let mut line = format!("{}  key {}", request.id, request.app);
    if let Some(team) = &request.team {
        line += &format!("  team {team}");
    }
    if let (Some(provider), Some(model)) = (&request.provider, &request.model) {
        line += &format!("  {provider} {model}");
    }
    println!("{line}  {}\n", request.outcome);
    println!("{}", explain_outcome(&request.outcome));
    let receipt = Ledger::admission_receipt(db, None, Some(&request.id))
        .ok()
        .and_then(|receipt| serde_json::from_str::<serde_json::Value>(&receipt).ok());
    if let Some(receipt) = receipt.filter(|_| request.outcome == "over_budget") {
        let amount = |name: &str| {
            let micros = receipt[name].as_str().and_then(|text| text.parse().ok());
            usd(micros.unwrap_or(0))
        };
        println!(
            "  It could cost {}. The {} budget of {} is {}, with {} spent and {} held.",
            amount("required_micros"),
            receipt["period"].as_str().unwrap_or("lifetime"),
            receipt["scope"].as_str().map_or_else(
                || format!("key {}", request.app),
                |scope| scope.replacen(':', " ", 1)
            ),
            amount("budget_micros"),
            amount("spent_micros"),
            amount("held_micros"),
        );
        println!(
            "  Raise the budget, ask for less output with max_tokens, or send a shorter prompt."
        );
    }
    if let Some(status) = request.provider_status {
        println!("  Provider status  {status}");
    }
    if let Some(cost) = request.cost_micros {
        println!("  Cost  {}", usd(cost));
    }
    if !holds.is_empty() {
        let held = holds.iter().filter_map(|hold| hold.reserved_micros).sum();
        println!(
            "  Held now for {} running requests  {}",
            holds.len(),
            usd(held)
        );
    }
}

fn explain_outcome(outcome: &str) -> &str {
    match outcome {
        "tool_error" => "The MCP server ran the tool, and the tool reported a problem to the model.",
        "tool_refused" => "The MCP server refused the call. It cost nothing.",
        "tool_denied" => "RelayOrb rejected the call because the key can't use this tool, or because it doesn't exist.",
        "input_required" => "The MCP server or agent asked the user a question first.",
        "sign_in_required" => "Nobody has signed in to this MCP server or agent for the key yet. The client got a link.",
        "unreachable" => "RelayOrb could not reach the MCP server or agent. Nothing was charged.",
        "task_failed" => "The agent said that it couldn't finish the task. Its answer says why.",
        "task_canceled" => "Someone canceled the agent's task.",
        "task_rejected" => "The agent didn't take the task.",
        "task_open" => "The agent goes on with its task. The most it can cost is held until it says that it's done.",
        "agent_refused" => "The agent didn't take the message. It cost nothing.",
        "agent_blocked" => "RelayOrb rejected the message because an admin blocked the agent.",
        "no_answer" => "The agent ended the connection without an answer. It cost nothing.",
        "chain_limit" => "RelayOrb rejected the request because its chain of calls was as deep or had as many calls as it may. This stops loops. `relayorb gateway chain REQUEST_ID` shows the chain.",
        "invalid_json" => "RelayOrb rejected the request because its body was not valid JSON.",
        "missing_model" => "RelayOrb rejected the request because it lacked a model or route.",
        "agent_denied" => "RelayOrb rejected the message because the key can't use this agent.",
        "route_denied" => "RelayOrb rejected the request because this app cannot use the requested model or route.",
        "unsupported_request" => "RelayOrb rejected the request because a parameter was invalid or unsupported for this route. The client response contains the details.",
        "missing_provider_key" => "RelayOrb rejected the request because the provider's key for this route isn't set.",
        "unpriced_request" => "RelayOrb could not estimate a reliable reservation and rejected the request.",
        "rate_limited" => "RelayOrb rejected the request because the app reached its rolling 60-second request limit.",
        "blocked" => "RelayOrb rejected the request because an admin blocked the customer it is for.",
        "over_budget" => "RelayOrb rejected the request because its required reservation didn't fit what was left of a budget.",
        "provider_rejected" => "The provider rejected the request. RelayOrb released the reservation.",
        "setting_refused" => "The model doesn't take temperature or top_p. RelayOrb sent the request again without it, at no extra cost. The answer's x-relayorb-left-out header names the setting.",
        "provider_error" => "The provider returned an error. RelayOrb accounted for the reported usage.",
        "interrupted" => "The stream ended before completion. RelayOrb accounted for the reported usage.",
        "upstream_error" => "RelayOrb could not connect to the provider. Nothing was charged.",
        "unanswered" => "The provider sent nothing at all, not even after RelayOrb stopped waiting for it. Nothing was charged.",
        "interrupted_estimate" => "The request ended before the provider reported its usage. RelayOrb charged a high estimate. Use reconcile to correct it.",
        "completed_estimate" => "The provider reported no usable usage. RelayOrb charged a high estimate. Use reconcile to correct it.",
        "cached" => "RelayOrb answered from its response cache at no cost.",
        "unresolved" => "This is a batch that the provider hasn't finished. Its reservation is held until RelayOrb settles it to the usage in the results.",
        "pending" => "The request is awaiting settlement and its reservation is held.",
        "batch_file" => "RelayOrb checked a batch file against the budget before it uploaded it. Nothing was charged.",
        "video_failed_estimate" => "The video failed, and the provider didn't say whether it charges for it. RelayOrb charged the most it could cost. Use reconcile to correct it.",
        "video_failed" => "The provider couldn't make the video.",
        "batch_failed" | "batch_cancelled" | "batch_expired" => "The batch ended early. RelayOrb charged the requests that had finished.",
        "completed" => "RelayOrb recorded this request as completed and settled its usage.",
        "over_reservation" => "The estimated charge exceeded the reservation. RelayOrb recorded the reported usage.",
        "unused" => "This held money for a realtime conversation's next answer, which never came. It cost nothing.",
        "imported" => "This is spending from before the switch to RelayOrb.",
        "reconciled" => "The owner reconciled this request and released its reservation.",
        _ => "The ledger contains an outcome this build does not recognize.",
    }
}

/// Resolves when the process is asked to stop, by Ctrl-C or by a service manager.
/// Says whether it was a service manager.
async fn stop_signal() -> bool {
    let interrupt = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = interrupt => return false,
                _ = terminate.recv() => return true,
            }
        }
    }
    let _ = interrupt.await;
    false
}

/// Goes on serving for a moment after a service manager asked it to stop, so that the load
/// balancer in front notices and sends nothing more here.
async fn stopped(server: Arc<http::Gateway>) {
    let is_managed = stop_signal().await;
    server
        .is_stopping
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let usual = if server.ledger.is_shared() { 5 } else { 0 };
    let seconds = server.file.drain_seconds.unwrap_or(usual);
    if is_managed && seconds > 0 {
        eprintln!("Stopping in {seconds} seconds, so that load balancers can look elsewhere");
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs(seconds.into())) => {}
            _ = stop_signal() => {}
        }
    }
}

/// Runs a gateway. `ready` runs once this process owns the ledger and its address, and may
/// print the first key.
async fn serve(
    config: Config,
    db: &Path,
    admin_key: Option<String>,
    ready: impl FnOnce(&Config, &Ledger, SocketAddr) -> Result<()>,
) -> Result<()> {
    secrets::load(config.secrets.as_ref()).await?;
    let ledger = Ledger::open(db)?;
    // PostgreSQL serves several gateways at once, a file only one.
    let lock = (!ledger.is_shared())
        .then(|| {
            fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(db.with_extension("gateway.lock"))
        })
        .transpose()?;
    if let Some(lock) = &lock {
        lock.try_lock()
            .context("another gateway is serving this ledger")?;
    }
    // A model newer than this binary may be on the published list already. The other routes don't
    // wait long for it: the first pass of `keep_prices_current` tries again.
    if Priced::load(&live::config(&config, &ledger)?, &ledger)?
        .unpriced()
        .next()
        .is_some()
        && prices::due(&config, &ledger)?
    {
        let refresh = prices::refresh_unattended(&config, &ledger);
        match tokio::time::timeout(std::time::Duration::from_secs(3), refresh).await {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => eprintln!("Could not refresh prices: {err:#}"),
            Err(_) => eprintln!("The price list is slow to answer. Starting without it."),
        }
    }
    let server = Arc::new(http::Gateway::new(config, ledger.clone(), admin_key)?);
    for (name, reason) in server.priced().unpriced() {
        eprintln!("Route {name} will refuse requests: {reason}");
    }
    for (name, warning) in server.live().price_warnings() {
        eprintln!("Route {name}: {warning}");
    }
    let listener = tokio::net::TcpListener::bind(server.file.listen)
        .await
        .with_context(|| format!("listen on {}", server.file.listen))?;
    ledger.recover()?;
    let address = listener.local_addr()?;
    let _running = (!ledger.is_shared()).then(|| start::Running::note(db, address));
    if server.file.apps.is_empty() && server.admin_key.is_none() && ledger.keys()?.is_empty() {
        eprintln!(
            "No keys exist yet. Create one with: relayorb gateway key create NAME --daily-usd 5"
        );
    }
    let shown = start::reachable(address);
    if shown == address {
        eprintln!("RelayOrb gateway listening at http://{shown}/v1");
    } else {
        eprintln!("RelayOrb gateway listening on {address}, here at http://{shown}/v1");
    }
    if server.admin_key.is_some() {
        eprintln!("Dashboard at http://{shown}/admin");
    }
    ready(&server.config(), &ledger, address)?;
    if !address.ip().is_loopback() {
        eprintln!("Other machines can reach this address over plain HTTP. Put TLS in front of it on untrusted networks.");
    }
    if server.file.scim.is_some() {
        let server = server.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(err) = scim::catch_up(&server.ledger, &server.config()) {
                eprintln!("relayorb gateway: user sync: {err:#}");
            }
        });
    }
    tokio::spawn(server.clone().keep_settings_current());
    tokio::spawn(server.clone().keep_prices_current());
    let signing_in = server.clone();
    tokio::spawn(async move { sso::check(&signing_in).await });
    tokio::spawn(observe::run(server.clone()));
    tokio::spawn(batches::follow(server.clone()));
    tokio::spawn(videos::follow(server.clone()));
    tokio::spawn(a2a::push::run(server.clone()));
    tokio::spawn(health::run(server.clone()));
    tokio::spawn(secrets::follow(server.clone()));
    axum::serve(listener, http::Gateway::shared_router(server.clone()))
        .with_graceful_shutdown(stopped(server.clone()))
        .await?;
    let saved = ledger.flush(std::time::Duration::from_secs(20));
    observe::finish(&server).await;
    saved
}

/// Everything that `relayorb start` and `relayorb gateway quickstart` take.
#[derive(Args)]
#[group(skip)] // The subcommand has the same name, and clap allows a group name once.
pub struct Start {
    #[command(flatten)]
    address: Address,
    /// Daily budget for the first key, in dollars
    #[arg(long, default_value = "20", value_parser = parse_usd)]
    daily_usd: i64,
    /// Never fetch the published price list
    #[arg(long)]
    no_price_updates: bool,
    /// Don't ask providers whether the keys work while setting up
    #[arg(long)]
    no_key_check: bool,
}

/// Sets up what is missing, then serves.
pub async fn start(config: PathBuf, options: Start, background: bool, db: &Path) -> Result<()> {
    let Start {
        address,
        daily_usd,
        no_price_updates,
        no_key_check,
    } = options;
    let mut new = !config.exists();
    if new {
        eprintln!("Looking for provider keys:\n");
        start::set_up(
            &config,
            db,
            !no_price_updates,
            !no_key_check,
            Some(daily_usd),
        )
        .await?;
    } else {
        new = start::make_admin_key(&config)?;
        if start::running_at(db).is_none() {
            start::fill(&config, db, !no_key_check).await?;
        }
    }
    let path = config;
    let mut config = Config::read_with(&path, address.listen, address.allow_remote)?;
    config.price_updates &= !no_price_updates;
    if let (None, Some(running)) = (address.listen, start::running_at(db)) {
        config.listen = running;
    }
    if config.listen.port() != 0 {
        match start::ask(config.listen).await {
            start::Answer::Nothing => {}
            start::Answer::Another => return Err(start::port_taken(config.listen)),
            start::Answer::Gateway => {
                start::explain(&config, config.listen, None, new);
                start::explain_empty(&path, &config, &Ledger::open(db)?);
                eprintln!(
                    "It was running already. Stop it with: {} stop",
                    start::command()
                );
                return Ok(());
            }
        }
    }
    let first = {
        let ledger = Ledger::open(db)?;
        if config.apps.is_empty() && ledger.keys()?.is_empty() {
            let all = live::config(&config, &ledger)?;
            let key = start::new_key(&all, &ledger, "default", daily_usd)?;
            start::remember(&path, &[(start::FIRST_KEY, &key)])?;
            Some(key)
        } else {
            None
        }
    };
    if background {
        let mut flags = Vec::new();
        if address.allow_remote {
            flags.push("--allow-remote");
        }
        if no_price_updates {
            flags.push("--no-price-updates");
        }
        start::in_background(&path, db, config.listen, &flags).await?;
        start::explain(&config, config.listen, first, new);
        start::explain_empty(&path, &config, &Ledger::open(db)?);
        eprintln!(
            "It runs in the background. Stop it with: {} stop",
            start::command()
        );
        return Ok(());
    }
    // A config without an admin key gets one that lasts until the gateway stops.
    let chosen = config::variable(start::ADMIN_KEY);
    let generated = (chosen.is_none() && config.admin_key_env.is_none()).then(keys::generate);
    let shown = generated.clone().map(|key| match start::for_an_agent() {
        true => "not shown to agents. Set admin_key_env in the config to keep one".to_owned(),
        false => format!("{key} (until this gateway stops)"),
    });
    serve(
        config,
        db,
        chosen.or(generated),
        move |config, ledger, address| {
            start::explain(config, address, first, new);
            start::explain_empty(&path, config, ledger);
            if let Some(key) = shown {
                eprintln!(
                    "  Dashboard        http://{}/admin\n  Admin key        {key}\n",
                    start::reachable(address)
                );
            }
            Ok(())
        },
    )
    .await
}

pub async fn run(command: Command, db: PathBuf) -> Result<()> {
    match command.action {
        Action::Serve {
            config,
            address,
            no_price_updates,
        } => {
            let mut config = Config::read_with(&config, address.listen, address.allow_remote)?;
            config.price_updates &= !no_price_updates;
            serve(config, &db, None, |_, _, _| Ok(())).await?;
        }
        Action::Quickstart { config, options } => start(config, options, false, &db).await?,
        Action::Prices {
            action,
            config,
            json,
        } => {
            let config = Config::read(&config)?;
            let ledger = Ledger::open(&db)?;
            if let Some(PricesAction::Update { accept }) = action {
                let before = List::current(&ledger, Some(&config))?;
                let refreshed = prices::refresh(&config, &ledger, accept).await?;
                let changed = List::current(&ledger, Some(&config))?.changes_from(&before);
                eprintln!(
                    "Prices are current with the list of {}: {changed} changed",
                    refreshed.published
                );
                for (title, changes) in [
                    ("Accepted:", refreshed.accepted),
                    (
                        "These changes are more than 3-fold or would turn off a route, so the \
                         higher prices and safer limits count until you check them and run \
                         `relayorb gateway prices update --accept`:",
                        refreshed.waiting,
                    ),
                ] {
                    if !changes.is_empty() {
                        eprintln!("{title}\n  {}", changes.join("\n  "));
                    }
                }
            }
            show_prices(&config, &ledger, json)?;
        }
        Action::Providers => providers::show(),
        Action::Guardrail {
            action,
            config,
            json,
        } => manage::guardrails(action, &config, &db, json).await?,
        Action::Mcp { name, config, json } => {
            let config = Config::read(&config)?;
            secrets::load(config.secrets.as_ref()).await?;
            mcp::check(&config, &Ledger::open(&db)?, name, json).await?;
        }
        Action::Agent {
            action,
            config,
            json,
        } => manage::agents(action, &config, &db, json).await?,
        Action::Chain { id, limit, json } => {
            a2a::admin::show_chains(&Ledger::open(&db)?, id.as_deref(), limit, json)?;
        }
        Action::Check {
            routes,
            config,
            json,
        } => {
            let (config, ledger) = (Config::read(&config)?, Ledger::open(&db)?);
            secrets::load(config.secrets.as_ref()).await?;
            health::check_from_terminal(config, ledger, routes, json).await?;
        }
        Action::Key { action, config } => manage::keys(action, &config, &db)?,
        Action::Team { action, config } => manage::teams(action, &config, &db)?,
        Action::Organization { action, config } => {
            manage::organizations(action, &config, &db)?;
        }
        Action::User { action, config } => manage::users(action, &config, &db)?,
        Action::Customer { action, config } => manage::customers(action, &config, &db)?,
        Action::ProviderKey { action, config } => manage::provider_keys(action, &config, &db)?,
        Action::Tag { action, config } => manage::tags(action, &config, &db)?,
        Action::Limits { limits, config } => manage::whole(limits, &config, &db)?,
        Action::Audit { limit, json } => manage::audit(limit, json, &db)?,
        Action::Usage {
            config,
            app,
            limit,
            json,
            by,
            split,
            days,
            csv,
        } => {
            if by.is_some() {
                let filter = ledger::UsageFilter {
                    days: Some(days),
                    by,
                    split,
                    name: None,
                    format: csv.then_some(ledger::Format::Csv),
                };
                ensure!(app.is_none(), "--by shows all keys; leave --app out");
                return manage::usage(filter, json, &db, &config);
            }
            // Keys and what they spent are in the ledger.
            let config = match config.exists() {
                true => Config::read(&config)?,
                false => serde_json::from_value(serde_json::json!({"routes":{}}))?,
            };
            let ledger = Ledger::open(&db)?;
            let mut summaries = admin::summaries(&config, &ledger, &TERMINAL)?;
            if let Some(app) = &app {
                summaries.retain(|summary| summary.app == *app);
                ensure!(!summaries.is_empty(), "unknown app {app}");
            }
            let budgets = observe::alerts::budgets(&config, &ledger, None)?;
            let shared = |row: &admin::AppSummary| {
                let team = row.settings.team.clone();
                let user = row.settings.user.clone();
                let mut scopes = vec![ledger::Scope::Everything];
                if let (Some(team), Some(user)) = (&team, &user) {
                    scopes.push(ledger::Scope::Member(team.clone(), user.clone()));
                }
                scopes.extend(team.map(ledger::Scope::Team));
                scopes.extend(user.map(ledger::Scope::User));
                let mine = budgets.iter().filter(|one| scopes.contains(&one.scope));
                let left = mine.min_by_key(|one| one.remaining())?;
                let (kind, name) = left.kind_and_name();
                let left = usd(left.remaining().max(0));
                Some(match kind {
                    "gateway" => format!("{left} of the whole gateway"),
                    kind => format!("{left} of {} {name}", kind.replace('_', " ")),
                })
            };
            let requests = ledger.report(app.as_deref(), limit)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &serde_json::json!({"apps":summaries,"requests":requests})
                    )?
                );
            } else {
                for row in summaries {
                    let limits = row.settings.limits();
                    let budgets: String = [
                        ("budget", limits.budget_micros),
                        ("daily budget", limits.daily_budget_micros),
                        ("weekly budget", limits.weekly_budget_micros),
                        ("monthly budget", limits.monthly_budget_micros),
                    ]
                    .into_iter()
                    .filter_map(|(label, budget)| Some(format!("  {label} {}", usd(budget?))))
                    .collect();
                    let team = row.settings.team.as_ref();
                    let team = team.map_or(String::new(), |team| format!("  team {team}"));
                    println!(
                        "{}{team}{budgets}  spent {}  reserved {}  available {}",
                        row.app,
                        usd(row.totals.spent_micros),
                        usd(row.reserved_micros),
                        match row.remaining_micros {
                            Some(left) => usd(left),
                            None => shared(&row).unwrap_or_else(|| "-".to_owned()),
                        }
                    );
                }
                for request in requests {
                    println!(
                        "{}  {} UTC  {}  {}  {}  {}",
                        request.id,
                        crate::show::format_utc(request.started_ms),
                        request.app,
                        request.provider.as_deref().unwrap_or("-"),
                        request.model.as_deref().unwrap_or("-"),
                        request.outcome
                    );
                    for note in request
                        .guardrails
                        .as_ref()
                        .and_then(|notes| notes.as_array())
                        .into_iter()
                        .flatten()
                    {
                        let found = note["found"].as_object().into_iter().flatten();
                        let found: Vec<String> = found
                            .map(|(kind, times)| format!("{times} {kind}"))
                            .collect();
                        println!(
                            "  Guardrail  {} {} {}",
                            note["guardrail"].as_str().unwrap_or_default(),
                            note["action"].as_str().unwrap_or_default(),
                            found.join(", ")
                        );
                    }
                    if let Some(usage) = request.usage {
                        println!(
                            "  Tokens  {} input  {} cache read  {} cache write  {} output",
                            usage.input,
                            usage.cache_read,
                            usage.cache_write.saturating_add(usage.cache_write_1h),
                            usage.output
                        );
                        if usage.web_searches > 0 {
                            println!("  Web searches  {}", usage.web_searches);
                        }
                        if !usage.media.is_empty() {
                            println!("  Media  {}", usage.media);
                        }
                    }
                    if let Some(cost) = request.cost_micros {
                        println!("  Cost  {}", usd(cost));
                    } else if let Some(reserve) = request.reserved_micros {
                        println!("  Reserved  {}", usd(reserve));
                    }
                    if let Some(batch) = request.batch {
                        let kind = if batch.starts_with("video_") {
                            "Video"
                        } else {
                            "Batch"
                        };
                        println!("  {kind}  {batch}");
                    }
                    if let Some(first) = request.retry_of {
                        println!("  Retry of  {first}");
                    }
                    if let Some(provider_id) = request.provider_request_id {
                        println!("  Provider request  {provider_id}");
                    }
                    let who = [("team", &request.team), ("user", &request.user)];
                    let who: Vec<String> = who
                        .into_iter()
                        .filter_map(|(kind, name)| Some(format!("{kind} {}", name.as_ref()?)))
                        .collect();
                    if !who.is_empty() {
                        println!("  For  {}", who.join(", "));
                    }
                }
            }
        }
        Action::Import {
            from: ImportFrom::Litellm(import),
        } => litellm::run(import, &db)?,
        Action::Logging {
            action,
            config,
            json,
        } => manage::logging(action, &config, &db, json).await?,
        Action::Reconcile {
            request_id,
            cost_micros,
        } => {
            Ledger::open(&db)?.reconcile(&TERMINAL, &request_id, cost_micros)?;
            println!("Reconciled {request_id} at {}", usd(cost_micros));
        }
        Action::Diagnose { app, json, .. } => {
            let (request, holds) = Ledger::diagnose(&db, app.as_deref())?;
            if !json {
                show_diagnosis(&db, request, &holds);
                return Ok(());
            }
            let explanation = request
                .as_ref()
                .map(|request| explain_outcome(&request.outcome))
                .unwrap_or("No request was recorded for this selection.");
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "latest_request": request,
                    "explanation": explanation,
                    "current_app_holds": holds,
                }))?
            );
        }
        Action::ExportDenial { app, request_id } => {
            println!(
                "{}",
                Ledger::admission_receipt(&db, app.as_deref(), request_id.as_deref())?
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod health_tests;
#[cfg(test)]
mod hosted_tests;
#[cfg(test)]
mod live_tests;
#[cfg(test)]
mod media_tests;
#[cfg(test)]
mod organization_tests;
#[cfg(test)]
mod own_tests;
#[cfg(test)]
mod people_tests;
#[cfg(test)]
mod price_tests;
#[cfg(test)]
mod providers_tests;
#[cfg(test)]
mod realtime_tests;
#[cfg(test)]
mod request_tests;
#[cfg(test)]
mod routing_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod translate_tests;
#[cfg(test)]
mod vector_store_tests;
#[cfg(test)]
mod video_tests;
