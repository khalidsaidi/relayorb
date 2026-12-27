//! One address for all MCP servers: `/mcp` for everything a key may use, and `/mcp/<server>` for
//! one of them.

mod calls;
pub mod engines;
#[cfg(test)]
mod extras_tests;
mod hub;
pub mod oauth;
mod openapi;
mod pages;
pub mod rounds;
mod search;
mod serve;
pub mod settings;
#[cfg(test)]
mod tests;
mod upstream;
pub mod vault;
pub mod wire;

use std::sync::Arc;

use anyhow::{ensure, Result};
use serde_json::Value;

use super::{
    config::{self, Config},
    ledger::Ledger,
    live,
};
pub use hub::{lock, Hub};
pub use pages::{invite, register_again, AGENT};
pub use serve::{is_from_elsewhere, router, with_own_key};
pub use upstream::{send_failure, set_headers, Failure};

/// A server's address without anything that could be a secret.
pub fn address(url: &str) -> String {
    let Ok(mut url) = reqwest::Url::parse(url) else {
        return String::new();
    };
    url.set_query(url.query().map(|_| "…"));
    url.to_string()
}

/// Shows how each server is doing. Fails if one can't be used.
pub async fn check(
    config: &Config,
    ledger: &Ledger,
    only: Option<String>,
    json: bool,
) -> Result<()> {
    let config = live::config(config, ledger)?;
    if let Some(name) = &only {
        ensure!(
            config.mcp_servers.contains_key(name),
            "no MCP server is named {name}"
        );
    }
    let admin_key = match &config.admin_key_env {
        Some(variable) => Some(config::secret(variable)?),
        None => None,
    };
    let hub = Arc::new(Hub::new(admin_key.as_deref())?);
    let asked = config
        .mcp_servers
        .iter()
        .filter(|(name, _)| only.as_ref().is_none_or(|only| only == *name))
        .map(|(name, server)| {
            let hub = &hub;
            async move { (name, hub.state(ledger, name, server, String::new()).await) }
        });
    let states = futures_util::future::join_all(asked).await;
    let failed = states
        .iter()
        .filter(|(_, state)| state["state"] == "failed")
        .count();
    if json {
        let all: serde_json::Map<String, Value> = states
            .into_iter()
            .map(|(name, state)| (name.clone(), state))
            .collect();
        println!("{}", serde_json::to_string_pretty(&all)?);
    } else {
        if states.is_empty() {
            println!("The config has no mcp_servers.");
        }
        for (name, state) in &states {
            let tools: Vec<&str> = state["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|tool| tool["offered"] == true)
                .filter_map(|tool| tool["name"].as_str())
                .collect();
            match state["state"].as_str() {
                Some("ready") => println!("{name}  ready, {} tools", tools.len()),
                Some("sign_in") => println!("{name}  ready once someone signs in"),
                _ => println!("{name}  FAILED  {}", state["reason"].as_str().unwrap_or("")),
            }
            if only.is_some() {
                for tool in tools {
                    println!("  {tool}");
                }
            } else if !tools.is_empty() {
                println!("  {}", tools.join("  "));
            }
        }
    }
    ensure!(failed == 0, "{failed} of the MCP servers can't be used");
    Ok(())
}
