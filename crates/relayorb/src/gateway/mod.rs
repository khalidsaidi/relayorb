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
    /// Serve OpenAI chat completions and Anthropic messages on a local address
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
        "interrupted_estimate" => "The Claude stream ended early. RelayOrb charged the reported input and a high estimate of the output received.",
        "unresolved" => "RelayOrb could not settle the request. Its reservation remains held until reconciliation.",
        "pending" => "The request is awaiting settlement and its reservation is held.",
        "completed" => "RelayOrb recorded this request as completed and settled its usage.",
        "over_reservation" => "The estimated charge exceeded the reservation. RelayOrb recorded the reported usage.",
        "reconciled" => "The owner reconciled this request and released its reservation.",
        _ => "The ledger contains an outcome this build does not recognize.",
    }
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
                            usage.input,
                            usage.cache_read,
                            usage.cache_write.saturating_add(usage.cache_write_1h),
                            usage.output
                        );
                    }
                    if let Some(cost) = request.cost_micros {
                        println!("  Cost  {}", usd(cost));
                    } else if let Some(reserve) = request.reserved_micros {
                        println!("  Reserved  {}", usd(reserve));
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
mod routing_tests;
#[cfg(test)]
mod tests;
