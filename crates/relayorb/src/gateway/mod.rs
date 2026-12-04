//! Local request broker for model routing, rate limits and token budgets.

mod config;
mod http;
mod ledger;
mod provider;

use std::{fs, path::PathBuf};

use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use serde::Serialize;

use config::Config;
use ledger::{Ledger, Totals};

#[derive(Args)]
pub struct Command {
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Serve OpenAI-compatible chat completions on a local address
    Serve {
        #[arg(long, default_value = "relayorb.json")]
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
    /// Settle an unresolved request using the provider's charge in USD micros
    Reconcile {
        request_id: String,
        #[arg(long)]
        cost_micros: i64,
    },
}

#[derive(Serialize)]
struct AppUsage<'a> {
    app: &'a str,
    budget_micros: i64,
    spent_micros: i64,
    reserved_micros: i64,
    remaining_micros: i64,
}

fn usd(micros: i64) -> String {
    format!("${:.6}", micros as f64 / 1_000_000.0)
}

pub async fn run(command: Command, db: PathBuf) -> Result<()> {
    match command.action {
        Action::Serve { config } => {
            let config = Config::read(&config)?;
            let listen = config.listen;
            let ledger = Ledger::open(&db)?;
            let lock = fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(db.with_extension("gateway.lock"))?;
            lock.try_lock()
                .context("another gateway is serving this ledger")?;
            let server = http::Gateway::new(config, ledger.clone())?;
            let listener = tokio::net::TcpListener::bind(listen).await?;
            ledger.recover()?;
            eprintln!(
                "RelayOrb gateway listening at http://{}/v1",
                listener.local_addr()?
            );
            axum::serve(listener, server.router())
                .with_graceful_shutdown(async {
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await?;
        }
        Action::Usage {
            config,
            app,
            limit,
            json,
        } => {
            let config = Config::read(&config)?;
            if let Some(app) = &app {
                anyhow::ensure!(config.apps.contains_key(app), "unknown app {app}");
            }
            let ledger = Ledger::open(&db)?;
            let mut summaries = Vec::new();
            for (name, settings) in &config.apps {
                if app.as_ref().is_some_and(|app| app != name) {
                    continue;
                }
                let Totals {
                    spent_micros,
                    held_micros,
                } = ledger.totals(name)?;
                summaries.push(AppUsage {
                    app: name,
                    budget_micros: settings.budget_micros,
                    spent_micros,
                    reserved_micros: held_micros,
                    remaining_micros: settings
                        .budget_micros
                        .saturating_sub(spent_micros)
                        .saturating_sub(held_micros)
                        .max(0),
                });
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
                    println!(
                        "{}  budget {}  estimated spend {}  reserved {}  available {}",
                        row.app,
                        usd(row.budget_micros),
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
                            usage.input, usage.cache_read, usage.cache_write, usage.output
                        );
                    }
                    if let Some(cost) = request.cost_micros {
                        println!("  Cost  {}", usd(cost));
                    } else if let Some(reserve) = request.reserved_micros {
                        println!("  Reserved  {}", usd(reserve));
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
    }
    Ok(())
}

#[cfg(test)]
mod tests;
