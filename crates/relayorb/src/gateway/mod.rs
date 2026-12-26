//! Request broker for model routing, rate limits and token budgets.

mod admin;
mod audio;
mod balance;
mod batches;
mod cache;
mod cloud;
mod config;
mod db;
mod files;
mod http;
mod keys;
mod ledger;
mod media;
mod media_requests;
mod prices;
mod provider;
mod quickstart;
mod uploads;
mod upstream;

use std::{
    env, fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{bail, ensure, Context, Result};
use clap::{Args, Subcommand};

use config::{App, Config};
use ledger::Ledger;
use prices::{List, Priced};

#[derive(Args)]
pub struct Command {
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Serve the OpenAI and Anthropic APIs, on this machine only unless told otherwise
    Serve {
        #[arg(long, default_value = "relayorb.json")]
        config: PathBuf,
        #[command(flatten)]
        address: Address,
        /// Never fetch the published price list
        #[arg(long)]
        no_price_updates: bool,
    },
    /// Set up routes and a first key from OPENAI_API_KEY and ANTHROPIC_API_KEY, then serve
    Quickstart {
        /// Written if it doesn't exist
        #[arg(long, default_value = "relayorb.json")]
        config: PathBuf,
        #[command(flatten)]
        address: Address,
        /// Daily budget for the first key, in dollars
        #[arg(long, default_value = "20", value_parser = parse_usd)]
        daily_usd: i64,
        /// Never fetch the published price list
        #[arg(long)]
        no_price_updates: bool,
    },
    /// Show what each route pays, where the price came from and how old it is
    Prices {
        #[command(subcommand)]
        action: Option<PricesAction>,
        #[arg(long, default_value = "relayorb.json", global = true)]
        config: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Create, change, list or revoke keys while the gateway runs
    Key {
        #[command(subcommand)]
        action: KeyAction,
        #[arg(long, default_value = "relayorb.json", global = true)]
        config: PathBuf,
    },
    /// Show app budgets and recent requests
    Usage {
        #[arg(long, default_value = "relayorb.json")]
        config: PathBuf,
        #[arg(long)]
        app: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: u32,
        #[arg(long)]
        json: bool,
    },
    /// Explain the latest recorded request and show outstanding holds in the local ledger
    Diagnose {
        /// Inspect requests for this app instead of the most recent app
        #[arg(long)]
        app: Option<String>,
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
    /// Correct an estimated or unresolved request to the provider's charge in USD micros
    Reconcile {
        request_id: String,
        #[arg(long)]
        cost_micros: i64,
    },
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

#[derive(Args)]
struct Address {
    /// Listen here instead of the config's address
    #[arg(long)]
    listen: Option<SocketAddr>,
    /// Allow an address that other machines can reach
    #[arg(long)]
    allow_remote: bool,
}

#[derive(Subcommand)]
enum KeyAction {
    /// Create a key and print it once
    Create {
        name: String,
        #[command(flatten)]
        limits: Limits,
        /// Stop accepting the key after this many days
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=36_500))]
        expires_days: Option<u32>,
    },
    /// Change some of a key's limits, effective on its next request
    Update {
        name: String,
        #[command(flatten)]
        limits: Limits,
    },
    /// Stop accepting a key
    Revoke { name: String },
    /// Show every key with its limits and spending
    List,
}

#[derive(Args)]
struct Limits {
    /// Route or pool the key may use (repeatable) [default when creating: all of them]
    #[arg(long = "route", value_name = "ROUTE")]
    routes: Vec<String>,
    /// Requests allowed in any 60 seconds [default when creating: 60]
    #[arg(long)]
    rpm: Option<u32>,
    /// Lifetime budget in dollars; 0 removes it
    #[arg(long, value_parser = parse_usd)]
    budget_usd: Option<i64>,
    /// Budget for each UTC day in dollars; 0 removes it
    #[arg(long, value_parser = parse_usd)]
    daily_usd: Option<i64>,
    /// Budget for each UTC month in dollars; 0 removes it
    #[arg(long, value_parser = parse_usd)]
    monthly_usd: Option<i64>,
    /// Answer repeated identical requests from memory for this many seconds; 0 turns it off
    #[arg(long)]
    cache_ttl: Option<u32>,
}

impl Limits {
    fn apply(self, app: &mut App) {
        if !self.routes.is_empty() {
            app.allowed_routes = self.routes;
        }
        app.requests_per_minute = self.rpm.unwrap_or(app.requests_per_minute);
        app.cache_ttl_seconds = self.cache_ttl.unwrap_or(app.cache_ttl_seconds);
        for (new, budget) in [
            (self.budget_usd, &mut app.budget_micros),
            (self.daily_usd, &mut app.daily_budget_micros),
            (self.monthly_usd, &mut app.monthly_budget_micros),
        ] {
            if let Some(micros) = new {
                *budget = (micros > 0).then_some(micros);
            }
        }
    }
}

/// Reads dollars exactly, to the microdollar.
fn parse_usd(text: &str) -> Result<i64> {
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

fn all_routes(config: &Config) -> Vec<String> {
    config
        .pools
        .keys()
        .chain(config.routes.keys())
        .cloned()
        .collect()
}

fn usd(micros: i64) -> String {
    format!("${:.6}", micros as f64 / 1_000_000.0)
}

fn show_prices(config: &Config, ledger: &Ledger, json: bool) -> Result<()> {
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

fn explain_outcome(outcome: &str) -> &str {
    match outcome {
        "invalid_json" => "RelayOrb rejected the request because its body was not valid JSON.",
        "missing_model" => "RelayOrb rejected the request because it lacked a model or route.",
        "route_denied" => "RelayOrb rejected the request because this app cannot use the requested model or route.",
        "unsupported_request" => "RelayOrb rejected the request because a parameter was invalid or unsupported for this route. The client response contains the details.",
        "unpriced_request" => "RelayOrb could not estimate a reliable reservation and rejected the request.",
        "rate_limited" => "RelayOrb rejected the request because the app reached its rolling 60-second request limit.",
        "over_budget" => "RelayOrb rejected the request because its required reservation exceeded the app's available budget at admission.",
        "provider_rejected" => "The provider rejected the request. RelayOrb released the reservation.",
        "provider_error" => "The provider returned an error. RelayOrb accounted for the reported usage.",
        "interrupted" => "The stream ended before completion. RelayOrb accounted for the reported usage.",
        "upstream_error" => "RelayOrb could not connect to the provider. Nothing was charged.",
        "interrupted_estimate" => "The request ended before the provider reported its usage. RelayOrb charged a high estimate. Use reconcile to correct it.",
        "completed_estimate" => "The provider reported no usable usage. RelayOrb charged a high estimate. Use reconcile to correct it.",
        "cached" => "RelayOrb answered from its response cache at no cost.",
        "unresolved" => "This is a batch that the provider hasn't finished. Its reservation is held until RelayOrb settles it to the usage in the results.",
        "pending" => "The request is awaiting settlement and its reservation is held.",
        "batch_file" => "RelayOrb checked a batch file against the budget before it uploaded it. Nothing was charged.",
        "batch_failed" | "batch_cancelled" | "batch_expired" => "The batch ended early. RelayOrb charged the requests that had finished.",
        "completed" => "RelayOrb recorded this request as completed and settled its usage.",
        "over_reservation" => "The estimated charge exceeded the reservation. RelayOrb recorded the reported usage.",
        "reconciled" => "The owner reconciled this request and released its reservation.",
        _ => "The ledger contains an outcome this build does not recognize.",
    }
}

/// Resolves when the process is asked to stop, by Ctrl-C or by a service manager.
async fn stop_signal() {
    let interrupt = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = interrupt => {}
                _ = terminate.recv() => {}
            }
            return;
        }
    }
    let _ = interrupt.await;
}

/// Runs a gateway. `ready` runs once this process owns the ledger and its address, and may
/// print the first key.
async fn serve(
    config: Config,
    db: &Path,
    admin_key: Option<String>,
    ready: impl FnOnce(&Config, &Ledger, SocketAddr) -> Result<()>,
) -> Result<()> {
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
    if Priced::load(&config, &ledger)?.unpriced().next().is_some() && prices::due(&config, &ledger)?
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
    for (name, route) in &server.priced().routes {
        if let Some(warning) = route.as_ref().ok().and_then(|route| route.warning.as_ref()) {
            eprintln!("Route {name}: {warning}");
        }
    }
    let listener = tokio::net::TcpListener::bind(server.config.listen)
        .await
        .with_context(|| format!("listen on {}", server.config.listen))?;
    ledger.recover()?;
    let address = listener.local_addr()?;
    if server.config.apps.is_empty() && server.admin_key.is_none() && ledger.keys()?.is_empty() {
        eprintln!(
            "No keys exist yet. Create one with: relayorb gateway key create NAME --daily-usd 5"
        );
    }
    ready(&server.config, &ledger, address)?;
    // An address that means "every interface" isn't one a browser can open.
    let shown = if address.ip().is_unspecified() {
        SocketAddr::from(([127, 0, 0, 1], address.port()))
    } else {
        address
    };
    eprintln!("RelayOrb gateway listening at http://{shown}/v1");
    if server.admin_key.is_some() {
        eprintln!("Dashboard at http://{shown}/admin");
    }
    if !address.ip().is_loopback() {
        eprintln!("Other machines can reach this address over plain HTTP. Put TLS in front of it on untrusted networks.");
    }
    tokio::spawn(server.clone().keep_prices_current());
    tokio::spawn(batches::follow(server.clone()));
    axum::serve(listener, http::Gateway::shared_router(server))
        .with_graceful_shutdown(stop_signal())
        .await?;
    ledger.flush(std::time::Duration::from_secs(20))
}

fn first_key(config: &Config, ledger: &Ledger, daily: i64, address: SocketAddr) -> Result<()> {
    if !config.apps.is_empty() || !ledger.keys()?.is_empty() {
        return Ok(());
    }
    let app = App {
        allowed_routes: all_routes(config),
        requests_per_minute: 120,
        daily_budget_micros: Some(daily),
        ..App::default()
    };
    let key = admin::create_key(config, ledger, "default", &app, None)?;
    let port = address.port();
    eprintln!(
        "\nYour key, shown only this once (${} a day):\n\n  {key}\n\n\
         Claude Code:\n  ANTHROPIC_BASE_URL=http://127.0.0.1:{port} ANTHROPIC_AUTH_TOKEN={key} claude\n\n\
         Codex:\n  CODEX_API_KEY={key} codex exec -c 'openai_base_url=\"http://127.0.0.1:{port}/v1\"' \"your task\"\n\n\
         OpenAI SDKs:\n  OPENAI_BASE_URL=http://127.0.0.1:{port}/v1 OPENAI_API_KEY={key}\n",
        daily as f64 / 1_000_000.0
    );
    Ok(())
}

fn change_keys(action: KeyAction, config: &Path, db: &Path) -> Result<()> {
    let ledger = Ledger::open(db)?;
    match action {
        KeyAction::Create {
            name,
            limits,
            expires_days,
        } => {
            let config = Config::read(config)?;
            let mut app = App {
                allowed_routes: all_routes(&config),
                requests_per_minute: 60,
                ..App::default()
            };
            limits.apply(&mut app);
            let expires =
                expires_days.map(|days| crate::store::now_ms() + i64::from(days) * 86_400_000);
            let key = admin::create_key(&config, &ledger, &name, &app, expires)?;
            eprintln!("Created {name}. The key is shown only this once:");
            println!("{key}");
        }
        KeyAction::Update { name, limits } => {
            let config = Config::read(config)?;
            let Some(record) = ledger.keys()?.into_iter().find(|key| key.name == name) else {
                bail!("no key named {name}");
            };
            let mut app = record.settings;
            limits.apply(&mut app);
            admin::update_key(&config, &ledger, &name, &app)?;
            println!("Updated {name}");
        }
        KeyAction::Revoke { name } => {
            ledger.revoke_key(&name)?;
            println!("Revoked {name}");
        }
        KeyAction::List => {
            for key in ledger.keys()? {
                let totals = ledger.totals(&key.name)?;
                let state = match (key.revoked_ms, key.expires_ms) {
                    (Some(_), _) => "revoked".to_owned(),
                    (None, Some(expires)) if expires <= crate::store::now_ms() => {
                        "expired".to_owned()
                    }
                    (None, Some(expires)) => {
                        format!("active until {} UTC", crate::show::format_utc(expires))
                    }
                    (None, None) => "active".to_owned(),
                };
                println!(
                    "{}  {state}  {} rpm  routes {}",
                    key.name,
                    key.settings.requests_per_minute,
                    key.settings.allowed_routes.join(",")
                );
                for (period, budget, spent) in totals.budgets(&key.settings.limits()) {
                    println!("  {period}  {} of {}", usd(spent), usd(budget));
                }
            }
        }
    }
    Ok(())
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
        Action::Quickstart {
            config,
            address,
            daily_usd,
            no_price_updates,
        } => {
            if !config.exists() {
                quickstart::write(&config, &db, !no_price_updates).await?;
            }
            let mut config = Config::read_with(&config, address.listen, address.allow_remote)?;
            config.price_updates &= !no_price_updates;
            // Without a chosen admin key, make one that lasts until the gateway stops.
            let chosen = env::var("RELAYORB_ADMIN_KEY")
                .ok()
                .filter(|key| !key.is_empty());
            let generated =
                (chosen.is_none() && config.admin_key_env.is_none()).then(keys::generate);
            let shown = generated.clone();
            serve(
                config,
                &db,
                chosen.or(generated),
                |config, ledger, address| {
                    first_key(config, ledger, daily_usd, address)?;
                    if let Some(key) = shown {
                        eprintln!(
                            "Admin key for the dashboard until this gateway stops:\n\n  {key}\n"
                        );
                    }
                    Ok(())
                },
            )
            .await?;
        }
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
        Action::Key { action, config } => change_keys(action, &config, &db)?,
        Action::Usage {
            config,
            app,
            limit,
            json,
        } => {
            let config = Config::read(&config)?;
            let ledger = Ledger::open(&db)?;
            let mut summaries = admin::summaries(&config, &ledger)?;
            if let Some(app) = &app {
                summaries.retain(|summary| summary.app == *app);
                ensure!(!summaries.is_empty(), "unknown app {app}");
            }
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
                    let budgets: String = [
                        ("budget", row.budget_micros),
                        ("daily budget", row.daily_budget_micros),
                        ("monthly budget", row.monthly_budget_micros),
                    ]
                    .into_iter()
                    .filter_map(|(label, budget)| Some(format!("  {label} {}", usd(budget?))))
                    .collect();
                    println!(
                        "{}{budgets}  estimated spend {}  reserved {}  available {}",
                        row.app,
                        usd(row.spent_micros),
                        usd(row.reserved_micros),
                        usd(row.remaining_micros)
                    );
                }
                for request in requests {
                    println!(
                        "{}  {}  {}  {}  {}",
                        request.id,
                        request.app,
                        request.provider.as_deref().unwrap_or("-"),
                        request.model.as_deref().unwrap_or("-"),
                        request.outcome
                    );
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
                        println!("  Batch  {batch}");
                    }
                    if let Some(first) = request.retry_of {
                        println!("  Retry of  {first}");
                    }
                    if let Some(provider_id) = request.provider_request_id {
                        println!("  Provider request  {provider_id}");
                    }
                }
            }
        }
        Action::Reconcile {
            request_id,
            cost_micros,
        } => {
            Ledger::open(&db)?.reconcile(&request_id, cost_micros)?;
            println!("Reconciled {request_id} at {}", usd(cost_micros));
        }
        Action::Diagnose { app } => {
            let (request, holds) = Ledger::diagnose(&db, app.as_deref())?;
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
mod media_tests;
#[cfg(test)]
mod price_tests;
#[cfg(test)]
mod routing_tests;
#[cfg(test)]
mod tests;
